//! 最近使用应用跟踪：通过 `SetWinEventHook` 监听前台窗口变化并维护内存记录表。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_FOREGROUND, GetMessageW, GetWindowThreadProcessId, MSG,
    PM_NOREMOVE, PeekMessageW, PostThreadMessageW, TranslateMessage, WINEVENT_OUTOFCONTEXT,
    WM_QUIT,
};
use windows::core::PWSTR;

use crate::config::{self, RecencyEntry};
use crate::win::error::WinError;

/// 写回 `state.json` 的最小间隔。
pub const WRITE_INTERVAL: Duration = Duration::from_secs(5);
/// pid → exe 名缓存上限。
pub const PID_CACHE_LIMIT: usize = 256;
/// pid → exe 名缓存有效期：超过 1 小时后重新解析，避免 PID 复用导致记错应用。
pub const PID_CACHE_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone)]
struct CachedExe {
    name: String,
    resolved_at: Instant,
}

#[derive(Debug, Default)]
struct PidCache {
    entries: HashMap<u32, CachedExe>,
}

impl PidCache {
    fn get(&mut self, pid: u32, now: Instant) -> Option<String> {
        match self.entries.get(&pid) {
            Some(entry) if now.saturating_duration_since(entry.resolved_at) <= PID_CACHE_TTL => {
                Some(entry.name.clone())
            }
            Some(_) => {
                self.entries.remove(&pid);
                None
            }
            None => None,
        }
    }

    fn insert(&mut self, pid: u32, name: String, now: Instant) {
        self.entries.insert(
            pid,
            CachedExe {
                name,
                resolved_at: now,
            },
        );
        while self.entries.len() > PID_CACHE_LIMIT {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by(|(pid_a, a), (pid_b, b)| {
                    a.resolved_at
                        .cmp(&b.resolved_at)
                        .then_with(|| pid_a.cmp(pid_b))
                })
                .map(|(pid, _)| *pid)
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

/// 最近使用记录的内存表，带未落盘增量、脏标记与写回节流时间。
#[derive(Debug, Clone)]
pub struct RecencyTable {
    entries: HashMap<String, RecencyEntry>,
    /// 自上次成功写回以来新增的增量；写回成功前不清零。
    pending: HashMap<String, RecencyEntry>,
    dirty: bool,
    last_write: Option<Instant>,
}

impl RecencyTable {
    pub fn new(entries: HashMap<String, RecencyEntry>) -> Self {
        Self {
            entries,
            pending: HashMap::new(),
            dirty: false,
            last_write: None,
        }
    }

    /// 记录一次前台激活；键按小写 exe 文件名归一化，空键忽略。
    pub fn record(&mut self, exe: &str, now_ms: u64) -> bool {
        let Some(key) = config::normalize_recency_key(exe) else {
            return false;
        };
        let entry = self.entries.entry(key.clone()).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.last = now_ms;
        let pending = self.pending.entry(key).or_default();
        pending.count = pending.count.saturating_add(1);
        pending.last = now_ms;
        config::cap_recency_entries(&mut self.entries);
        self.pending.retain(|key, _| self.entries.contains_key(key));
        self.dirty = true;
        true
    }

    pub fn snapshot(&self) -> HashMap<String, RecencyEntry> {
        self.entries.clone()
    }

    pub fn pending_snapshot(&self) -> HashMap<String, RecencyEntry> {
        self.pending.clone()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// 是否已到下一次允许写回的时间：有脏数据且从未写回或距上次写回不小于 `interval`。
    pub fn is_due(&self, now: Instant, interval: Duration) -> bool {
        self.dirty
            && self
                .last_write
                .is_none_or(|last| now.saturating_duration_since(last) >= interval)
    }

    /// 标记一次写回成功并记录时间（清除待写回增量）。
    pub fn mark_written(&mut self, now: Instant) {
        self.dirty = false;
        self.pending.clear();
        self.last_write = Some(now);
    }

    /// 取出本批待写回增量并标记为尝试写回（清除脏标记、记录节流时间）。
    ///
    /// 返回的增量在保存成功后才可丢弃；保存失败时必须用 [`Self::restore_pending_batch`]
    /// 合并回表，期间新产生的记录留在 `pending` 中不会被覆盖。
    pub fn take_pending_batch(&mut self, now: Instant) -> Option<HashMap<String, RecencyEntry>> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        self.last_write = Some(now);
        let batch = std::mem::take(&mut self.pending);
        if batch.is_empty() { None } else { Some(batch) }
    }

    /// 把保存失败的增量合并回 `pending`，并重新标记为脏以便下次节流写回或退出前重试。
    pub fn restore_pending_batch(&mut self, batch: HashMap<String, RecencyEntry>) {
        for (key, entry) in batch {
            let pending = self.pending.entry(key).or_default();
            pending.count = pending.count.saturating_add(entry.count);
            pending.last = pending.last.max(entry.last);
        }
        self.dirty = true;
    }

    /// 取出待写回的完整快照并清除脏标记（旧接口，保留供兼容测试使用）。
    pub fn take_dirty_snapshot(&mut self) -> Option<HashMap<String, RecencyEntry>> {
        if self.dirty {
            self.dirty = false;
            self.pending.clear();
            Some(self.snapshot())
        } else {
            None
        }
    }
}

static ACTIVE_TABLE: OnceLock<Mutex<Option<Arc<Mutex<RecencyTable>>>>> = OnceLock::new();

fn active_slot() -> &'static Mutex<Option<Arc<Mutex<RecencyTable>>>> {
    ACTIVE_TABLE.get_or_init(|| Mutex::new(None))
}

fn set_active_table(table: Arc<Mutex<RecencyTable>>) {
    let mut slot = active_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(table);
}

fn clear_active_table(table: &Arc<Mutex<RecencyTable>>) {
    let mut slot = active_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(active, table))
    {
        *slot = None;
    }
}

/// 当前活跃跟踪器的内存表；未启动跟踪器时为 `None`。
pub fn tracker() -> Option<Arc<Mutex<RecencyTable>>> {
    active_slot().lock().ok().and_then(|slot| slot.clone())
}

/// 当前内存记录表快照；未启动跟踪器时为空。
pub fn current() -> HashMap<String, RecencyEntry> {
    tracker()
        .map(|table| {
            table
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .snapshot()
        })
        .unwrap_or_default()
}

/// 记录一次应用使用：跟踪器运行时只更新活动表（由跟踪器统一节流写回），
/// 跟踪器未运行时才走磁盘读—改—写路径。
///
/// 返回 `Err` 表示本次写入（或触发的节流写回）失败，增量仍保留在内存表中等待下次重试；
/// 调用方应记录日志或向 CLI 用户提示。
pub fn record_use(exe: &str) -> std::io::Result<()> {
    if let Some(table) = tracker() {
        record_and_maybe_persist(&table, exe, config::now_unix_ms())
    } else {
        config::record_app_use(exe)
    }
}

/// 立即把活动表中尚未写回的增量合并写回磁盘；无脏数据或跟踪器未运行时直接返回。
///
/// 保存失败时把本批增量合并回内存表并重新标脏，返回错误供调用方重试或提示。
pub fn flush_now() -> std::io::Result<()> {
    flush_now_with(config::save_recency)
}

/// 同 [`flush_now`]，但由调用方注入保存函数（供测试注入失败，不引入全局钩子）。
pub fn flush_now_with<F>(save: F) -> std::io::Result<()>
where
    F: FnOnce(&HashMap<String, RecencyEntry>) -> std::io::Result<()>,
{
    let Some(table) = tracker() else {
        return Ok(());
    };
    let batch = {
        let mut table = table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.take_pending_batch(Instant::now())
    };
    let Some(batch) = batch else {
        return Ok(());
    };
    match save(&batch) {
        Ok(()) => Ok(()),
        Err(err) => {
            let mut table = table
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            table.restore_pending_batch(batch);
            Err(err)
        }
    }
}

fn record_and_maybe_persist(
    table: &Arc<Mutex<RecencyTable>>,
    exe: &str,
    now_ms: u64,
) -> std::io::Result<()> {
    let batch = {
        let mut table = table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !table.record(exe, now_ms) {
            return Ok(());
        }
        let now = Instant::now();
        if table.is_due(now, WRITE_INTERVAL) {
            table.take_pending_batch(now)
        } else {
            None
        }
    };
    let Some(batch) = batch else {
        return Ok(());
    };
    match config::save_recency(&batch) {
        Ok(()) => Ok(()),
        Err(err) => {
            let mut table = table
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            table.restore_pending_batch(batch);
            Err(err)
        }
    }
}

struct LifecycleState {
    busy: bool,
    enabled: bool,
    tracker: Option<RecencyTracker>,
}

static LIFECYCLE: OnceLock<(Mutex<LifecycleState>, Condvar)> = OnceLock::new();

fn lifecycle() -> &'static (Mutex<LifecycleState>, Condvar) {
    LIFECYCLE.get_or_init(|| {
        (
            Mutex::new(LifecycleState {
                busy: false,
                enabled: false,
                tracker: None,
            }),
            Condvar::new(),
        )
    })
}

/// 运行中启用/停用最近使用跟踪器；重复调用幂等。
///
/// `true` 时若未运行则启动，只有工作线程已安装钩子并进入消息循环（`ready` 成功）才视为
/// 启用成功；失败时返回错误且生命周期保持未启用，可再次调用重试。`false` 时若运行则停止
/// 并最终写回，随后清空内存表快照，使 [`current`] 返回空表。启动/停止（含 join）均在锁外
/// 执行，并发调用通过条件变量串行化，不会阻塞 [`current`]/[`tracker`]。
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    set_enabled_with(enabled, RecencyTracker::start)
}

fn set_enabled_with<F>(enabled: bool, start: F) -> Result<(), String>
where
    F: FnOnce() -> Result<RecencyTracker, String>,
{
    let (lock, ready) = lifecycle();
    let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while state.busy {
        state = ready
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    if enabled {
        if state.enabled && state.tracker.is_some() {
            return Ok(());
        }
    } else if !state.enabled && state.tracker.is_none() {
        return Ok(());
    }
    state.busy = true;
    if enabled {
        drop(state);
        let started = start();
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match started {
            Ok(mut tracker) => {
                if tracker.is_finished() {
                    // 线程在就绪后立即退出：在锁外清理句柄，保持未启用状态并允许重试。
                    drop(state);
                    if let Err(err) = tracker.stop() {
                        crate::logging::warn(&format!("写回最近使用记录失败：{err}"));
                    }
                    let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.tracker = None;
                    state.enabled = false;
                    state.busy = false;
                    ready.notify_all();
                    return Err("最近使用跟踪线程在启动后立即退出".to_string());
                }
                state.tracker = Some(tracker);
                state.enabled = true;
                state.busy = false;
                ready.notify_all();
                Ok(())
            }
            Err(err) => {
                state.tracker = None;
                state.enabled = false;
                state.busy = false;
                ready.notify_all();
                Err(err)
            }
        }
    } else {
        let mut tracker = state.tracker.take();
        state.enabled = false;
        if let Some(tracker) = tracker.as_ref() {
            // 先清空活跃表，确保停止过程中 current() 立即返回空表。
            clear_active_table(&tracker.table);
        }
        drop(state);
        let stop_result = tracker.as_mut().map(|tracker| tracker.stop());
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.busy = false;
        ready.notify_all();
        match stop_result {
            Some(Err(err)) => Err(format!("写回最近使用记录失败：{err}")),
            _ => Ok(()),
        }
    }
}

/// 前台窗口跟踪器句柄；`Drop` 时会停止线程并最终写回。
pub struct RecencyTracker {
    table: Arc<Mutex<RecencyTable>>,
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl RecencyTracker {
    /// 启动专用跟踪线程并安装 `EVENT_SYSTEM_FOREGROUND` 钩子。
    ///
    /// 只有线程已安装钩子并进入消息循环后才返回 `Ok`；线程创建或钩子安装失败返回 `Err`，
    /// 由调用方记录日志，不会 panic。
    pub fn start() -> Result<Self, String> {
        let initial = config::load_state().recency;
        let table = Arc::new(Mutex::new(RecencyTable::new(initial)));
        let thread_table = Arc::clone(&table);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let join = thread::Builder::new()
            .name("oml-recency".to_string())
            .spawn(move || tracker_thread(thread_table, ready_tx))
            .map_err(|err| format!("创建最近使用跟踪线程失败：{err}"))?;
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                table,
                thread_id,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(format!("最近使用跟踪器启动失败：{err}"))
            }
            Err(_) => {
                let _ = join.join();
                Err("最近使用跟踪线程在就绪前退出".to_string())
            }
        }
    }

    fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// 脱离工作线程句柄（由工作线程自身清理生命周期时使用），避免 `Drop` 时 join 当前线程。
    fn detach_thread(&mut self) {
        self.thread_id = 0;
        self.join.take();
    }

    /// 停止跟踪线程并最终写回未持久化的增量；可重复调用。
    ///
    /// 最终写回失败时会把增量合并回内存表并返回错误，调用方可记录日志或提示。
    pub fn stop(&mut self) -> std::io::Result<()> {
        if self.thread_id != 0 {
            // SAFETY: thread_id 由工作线程在建立消息队列后发布；线程仍存活时投递 WM_QUIT 有效。
            if let Err(err) =
                unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
            {
                crate::logging::warn(&format!("停止最近使用跟踪线程失败：{err}"));
            }
            self.thread_id = 0;
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let result = {
            let mut table = self
                .table
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match table.take_pending_batch(Instant::now()) {
                Some(batch) => match config::save_recency(&batch) {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        table.restore_pending_batch(batch);
                        Err(err)
                    }
                },
                None => Ok(()),
            }
        };
        clear_active_table(&self.table);
        result
    }
}

impl Drop for RecencyTracker {
    fn drop(&mut self) {
        if let Err(err) = self.stop() {
            crate::logging::warn(&format!("写回最近使用记录失败：{err}"));
        }
    }
}

thread_local! {
    static PID_CACHE: RefCell<PidCache> = RefCell::new(PidCache::default());
}

fn tracker_thread(table: Arc<Mutex<RecencyTable>>, ready: mpsc::Sender<Result<u32, String>>) {
    // SAFETY: GetCurrentThreadId 无参数且对任意线程安全。
    let thread_id = unsafe { GetCurrentThreadId() };
    // 先强制创建本线程的消息队列，保证主线程随后 PostThreadMessageW(WM_QUIT) 不会失败。
    let mut peek = MSG::default();
    // SAFETY: peek 是有效可写 MSG，PM_NOREMOVE 不取走消息。
    let _ = unsafe { PeekMessageW(&mut peek, None, 0, 0, PM_NOREMOVE) };

    // SAFETY: 回调是符合 WINEVENTPROC 签名的 extern "system" 函数；hmod 为 None 配合
    // WINEVENT_OUTOFCONTEXT 使用，回调在本线程的消息循环中分派。
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if hook.0.is_null() {
        let err = WinError::last();
        let _ = ready.send(Err(format!("{err}")));
        return;
    }
    set_active_table(Arc::clone(&table));
    let _ = ready.send(Ok(thread_id));

    let mut msg = MSG::default();
    loop {
        // SAFETY: msg 是有效可写 MSG；GetMessageW 返回 0 为 WM_QUIT，-1 为错误。
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 <= 0 {
            if result.0 < 0 {
                let err = WinError::last();
                crate::logging::warn(&format!("最近使用跟踪线程消息循环失败：{err}"));
            }
            break;
        }
        // SAFETY: msg 由 GetMessageW 填充，在本轮内有效。
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // SAFETY: hook 由本线程安装且仍然有效。
    let _ = unsafe { UnhookWinEvent(hook) };
    finalize_worker(&table);
    drop(table);
}

/// 工作线程退出时的清理：若它仍是当前活动跟踪器（意外退出），脱离并最终写回，
/// 清空生命周期状态以便下一次 `set_enabled(true)` 重建；正常 `stop()` 路径下
/// 生命周期已先取走句柄，这里只负责清空活跃表。
fn finalize_worker(table: &Arc<Mutex<RecencyTable>>) {
    let detached = {
        let (lock, ready) = lifecycle();
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state
            .tracker
            .as_ref()
            .is_some_and(|tracker| Arc::ptr_eq(&tracker.table, table))
        {
            let mut tracker = state.tracker.take().expect("上面已确认 tracker 存在");
            tracker.detach_thread();
            state.enabled = false;
            ready.notify_all();
            Some(tracker)
        } else {
            None
        }
    };
    match detached {
        Some(mut tracker) => {
            if let Err(err) = tracker.stop() {
                crate::logging::warn(&format!("写回最近使用记录失败：{err}"));
            }
        }
        None => clear_active_table(table),
    }
}

fn process_exe_name(pid: u32) -> Option<String> {
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    let cached = PID_CACHE.with(|cache| cache.borrow_mut().get(pid, Instant::now()));
    if let Some(name) = cached {
        return Some(name);
    }
    // SAFETY: OpenProcess 只接收标量参数；成功返回拥有的进程句柄，失败返回 Err。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = vec![0u16; 32768];
    let mut size = buffer.len() as u32;
    // SAFETY: handle 是本函数拥有的有效句柄；buffer 可写且长度等于初始 size。
    let queried = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
    };
    // SAFETY: handle 由 OpenProcess 返回且尚未关闭。
    let _ = unsafe { CloseHandle(handle) };
    queried.ok()?;
    let path = String::from_utf16_lossy(&buffer[..(size as usize).min(buffer.len())]);
    let file_name = path.rsplit(['\\', '/']).next().unwrap_or("").trim();
    if file_name.is_empty() {
        return None;
    }
    let normalized = file_name.to_lowercase();
    let resolved_at = Instant::now();
    PID_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(pid, normalized.clone(), resolved_at)
    });
    Some(normalized)
}

unsafe extern "system" fn foreground_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_thread: u32,
    _time: u32,
) {
    if hwnd.0.is_null() {
        return;
    }
    let mut pid = 0u32;
    // SAFETY: pid 是本函数栈上的有效输出变量；hwnd 由系统传入。
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == std::process::id() {
        return;
    }
    let Some(exe) = process_exe_name(pid) else {
        return;
    };
    let Some(table) = tracker() else {
        return;
    };
    let now_ms = config::now_unix_ms();
    if let Err(err) = record_and_maybe_persist(&table, &exe, now_ms) {
        crate::logging::warn(&format!("写回最近使用记录失败：{err}"));
    }
}

/// 用于测试：把 `exe` 归一化后的键写入给定表（仅暴露必要常量与类型时避免死代码）。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_RECENCY_ENTRIES;
    use std::env;
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static ENABLE_LOCK: Mutex<()> = Mutex::new(());
    static ENV_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempEnv {
        old: Option<OsString>,
        root: PathBuf,
    }

    impl TempEnv {
        fn new(name: &str) -> Self {
            let root = env::temp_dir().join(format!(
                "oml-recency-unit-{}-{}-{name}",
                std::process::id(),
                ENV_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("创建测试临时目录失败");
            let old = env::var_os("OML_DATA_DIR");
            // SAFETY: set_enabled 相关测试持有 ENABLE_LOCK 串行执行，Drop 时恢复。
            unsafe { env::set_var("OML_DATA_DIR", &root) };
            Self { old, root }
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            // SAFETY: 同 TempEnv::new。
            unsafe {
                match &self.old {
                    Some(value) => env::set_var("OML_DATA_DIR", value),
                    None => env::remove_var("OML_DATA_DIR"),
                }
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct DisableOnDrop;

    impl Drop for DisableOnDrop {
        fn drop(&mut self) {
            let _ = set_enabled(false);
        }
    }

    fn entry(count: u32, last: u64) -> RecencyEntry {
        RecencyEntry { count, last }
    }

    #[test]
    fn record_normalizes_key_and_updates_entry() {
        let mut table = RecencyTable::new(HashMap::new());
        assert!(table.record("C:\\Program Files\\Chrome.EXE|标题", 100));
        assert!(table.record("chrome.exe", 250));
        assert!(!table.record("   ", 300));
        let snapshot = table.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot.get("chrome.exe"), Some(&entry(2, 250)));
        assert!(table.is_dirty());
    }

    #[test]
    fn record_saturates_count() {
        let mut initial = HashMap::new();
        initial.insert("app.exe".to_string(), entry(u32::MAX, 1));
        let mut table = RecencyTable::new(initial);
        assert!(table.record("app.exe", 42));
        assert_eq!(table.snapshot().get("app.exe"), Some(&entry(u32::MAX, 42)));
    }

    #[test]
    fn record_evicts_smallest_last_then_count() {
        let mut initial = HashMap::new();
        for i in 0..MAX_RECENCY_ENTRIES - 2 {
            initial.insert(format!("old{i:03}.exe"), entry(1, (i as u64) + 10));
        }
        initial.insert("tie_low_count.exe".to_string(), entry(1, 5));
        initial.insert("tie_high_count.exe".to_string(), entry(2, 5));
        // 初始恰为上限；record 新应用后按 (last, count) 淘汰 tie_low_count。
        let mut table = RecencyTable::new(initial);
        assert!(table.record("new.exe", 999));
        let snapshot = table.snapshot();
        assert_eq!(snapshot.len(), MAX_RECENCY_ENTRIES);
        assert!(snapshot.contains_key("new.exe"));
        assert!(snapshot.contains_key("tie_high_count.exe"));
        assert!(!snapshot.contains_key("tie_low_count.exe"));
    }

    #[test]
    fn pending_batch_tracks_increments_and_restores_on_failure() {
        let mut table = RecencyTable::new(HashMap::new());
        assert!(table.record("chrome.exe", 10));
        assert!(table.record("chrome.exe", 20));
        assert_eq!(
            table.pending_snapshot().get("chrome.exe"),
            Some(&entry(2, 20))
        );

        let now = Instant::now();
        let batch = table.take_pending_batch(now).expect("应有待写回批次");
        assert_eq!(batch.get("chrome.exe"), Some(&entry(2, 20)));
        assert!(!table.is_dirty());

        // 保存进行期间产生的新记录不进入旧批次。
        assert!(table.record("chrome.exe", 30));
        assert_eq!(
            table.pending_snapshot().get("chrome.exe"),
            Some(&entry(1, 30))
        );

        // 保存失败：旧批次合并回 pending，新记录不丢失。
        table.restore_pending_batch(batch);
        assert!(table.is_dirty());
        assert_eq!(
            table.pending_snapshot().get("chrome.exe"),
            Some(&entry(3, 30))
        );

        let batch = table
            .take_pending_batch(now)
            .expect("重试应取出合并后的批次");
        assert_eq!(batch.get("chrome.exe"), Some(&entry(3, 30)));
        assert!(!table.is_dirty());
        assert!(table.take_pending_batch(now).is_none());
    }

    #[test]
    fn write_throttle_uses_injected_time() {
        let base = Instant::now();
        let mut table = RecencyTable::new(HashMap::new());
        assert!(!table.is_due(base, WRITE_INTERVAL));

        assert!(table.record("a.exe", 1));
        assert!(table.is_due(base, WRITE_INTERVAL));
        table.mark_written(base);
        assert!(!table.is_dirty());
        assert!(!table.is_due(base, WRITE_INTERVAL));

        assert!(table.record("a.exe", 2));
        assert!(!table.is_due(base + Duration::from_millis(4999), WRITE_INTERVAL));
        assert!(table.is_due(base + WRITE_INTERVAL, WRITE_INTERVAL));
        table.mark_written(base + WRITE_INTERVAL);
        assert!(!table.is_dirty());

        assert!(table.record("b.exe", 3));
        assert!(!table.is_due(base + Duration::from_secs(6), WRITE_INTERVAL));
        assert!(table.is_due(base + Duration::from_secs(10), WRITE_INTERVAL));
        let pending = table.take_dirty_snapshot();
        assert!(pending.is_some());
        assert!(!table.is_dirty());
        assert!(table.take_dirty_snapshot().is_none());
    }

    #[test]
    fn pid_cache_expires_after_one_hour_and_re_resolves() {
        let mut cache = PidCache::default();
        let t0 = Instant::now();
        cache.insert(7, "old.exe".to_string(), t0);
        assert_eq!(
            cache.get(7, t0 + PID_CACHE_TTL),
            Some("old.exe".to_string())
        );
        assert_eq!(
            cache.get(7, t0 + PID_CACHE_TTL + Duration::from_millis(1)),
            None,
            "超过 1 小时应过期并重新解析"
        );
        cache.insert(
            7,
            "new.exe".to_string(),
            t0 + PID_CACHE_TTL + Duration::from_millis(2),
        );
        assert_eq!(
            cache.get(7, t0 + PID_CACHE_TTL + Duration::from_millis(3)),
            Some("new.exe".to_string())
        );
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn pid_cache_evicts_oldest_beyond_limit() {
        let mut cache = PidCache::default();
        let t0 = Instant::now();
        for i in 0..PID_CACHE_LIMIT as u32 {
            cache.insert(i, format!("p{i}.exe"), t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(cache.entries.len(), PID_CACHE_LIMIT);
        let later = t0 + Duration::from_secs(100);
        cache.insert(PID_CACHE_LIMIT as u32, "new.exe".to_string(), later);
        assert_eq!(cache.entries.len(), PID_CACHE_LIMIT);
        assert!(cache.get(0, later).is_none(), "最早解析的条目应被淘汰");
        assert_eq!(
            cache.get(PID_CACHE_LIMIT as u32, later),
            Some("new.exe".to_string())
        );
    }

    #[test]
    fn hook_callback_signature_is_valid() {
        // 编译期确认回调可转换为 WINEVENTPROC。
        let _proc: unsafe extern "system" fn(HWINEVENTHOOK, u32, HWND, i32, i32, u32, u32) =
            foreground_event_proc;
    }

    #[test]
    fn set_enabled_is_idempotent_and_clears_current() {
        let _guard = ENABLE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = TempEnv::new("idempotent");
        let _cleanup = DisableOnDrop;
        set_enabled(false).expect("停用失败");
        assert!(tracker().is_none());
        assert!(current().is_empty());

        set_enabled(true).expect("启用失败");
        let first = tracker().expect("启用后应存在跟踪器");
        set_enabled(true).expect("重复启用应成功");
        let second = tracker().expect("重复启用不应停止跟踪器");
        assert!(Arc::ptr_eq(&first, &second));

        set_enabled(false).expect("停用失败");
        assert!(tracker().is_none());
        assert!(current().is_empty());
        set_enabled(false).expect("重复停用应成功");
        assert!(tracker().is_none());
        assert!(current().is_empty());
    }

    #[test]
    fn current_is_safe_during_set_enabled() {
        let _guard = ENABLE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = TempEnv::new("concurrent");
        let _cleanup = DisableOnDrop;
        set_enabled(false).expect("停用失败");

        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let snapshot = current();
                        let _ = snapshot.len();
                    }
                })
            })
            .collect();
        for _ in 0..4 {
            set_enabled(true).expect("启用失败");
            thread::sleep(Duration::from_millis(5));
            set_enabled(false).expect("停用失败");
            assert!(current().is_empty());
        }
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            let _ = reader.join();
        }
        assert!(tracker().is_none());
        assert!(current().is_empty());
    }

    #[test]
    fn set_enabled_failure_keeps_disabled_and_allows_retry() {
        let _guard = ENABLE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = TempEnv::new("start-failure");
        let _cleanup = DisableOnDrop;
        let _ = set_enabled(false);

        let err = set_enabled_with(true, || Err("注入钩子安装失败".to_string()))
            .expect_err("注入启动失败应返回错误");
        assert!(err.contains("注入钩子安装失败"));
        assert!(tracker().is_none());
        assert!(current().is_empty());
        {
            let (lock, _) = lifecycle();
            let state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(!state.enabled);
            assert!(state.tracker.is_none());
            assert!(!state.busy);
        }

        set_enabled(true).expect("启动失败后再次启用应可重试成功");
        assert!(tracker().is_some());
        set_enabled(false).expect("停用失败");
        assert!(tracker().is_none());
        assert!(current().is_empty());
    }

    #[test]
    fn unexpected_worker_exit_clears_state_and_allows_restart() {
        let _guard = ENABLE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = TempEnv::new("worker-exit");
        let _cleanup = DisableOnDrop;
        let _ = set_enabled(false);

        set_enabled(true).expect("启用失败");
        let first = tracker().expect("启用后应存在跟踪器");
        let thread_id = {
            let (lock, _) = lifecycle();
            let state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .tracker
                .as_ref()
                .expect("生命周期中应保存跟踪器")
                .thread_id
        };
        assert_ne!(thread_id, 0);
        // SAFETY: thread_id 属于刚启动且已建立消息队列的工作线程。
        unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
            .expect("投递 WM_QUIT 失败");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let cleared = tracker().is_none() && {
                let (lock, _) = lifecycle();
                let state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                !state.enabled && state.tracker.is_none()
            };
            if cleared {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "工作线程意外退出后未清理生命周期状态"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(current().is_empty());

        set_enabled(true).expect("工作线程意外退出后应可重建");
        let second = tracker().expect("重建后应存在跟踪器");
        assert!(!Arc::ptr_eq(&first, &second));
        set_enabled(false).expect("停用失败");
        assert!(tracker().is_none());
        assert!(current().is_empty());
    }
}
