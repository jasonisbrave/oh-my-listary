//! 目录变化监听与批量合并。
//!
//! 契约见 `docs/rust-design.md` §5.1；语义对照 `oml/watcher.py`。

use std::any::Any;
use std::cell::UnsafeCell;
use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::core::PCWSTR;

use crate::logging;
use crate::win::error::WinError;
use crate::win::handle::OwnedHandle;

/// 只监听文件名与目录名变化（新增、删除、改名），不监听内容写入等其它事件。
const WATCH_FLAGS: FILE_NOTIFY_CHANGE =
    FILE_NOTIFY_CHANGE(FILE_NOTIFY_CHANGE_FILE_NAME.0 | FILE_NOTIFY_CHANGE_DIR_NAME.0);

/// 解析 ReadDirectoryChangesW 的缓冲区：返回 (动作, 相对路径)；非法条目跳过。
pub fn parse_changes(data: &[u8]) -> Vec<(u32, String)> {
    let mut changes = Vec::new();
    if data.is_empty() {
        return changes;
    }
    let size = data.len();
    let mut offset: usize = 0;
    while offset.saturating_add(12) <= size {
        let next_offset = u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let action = u32::from_le_bytes([
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ]);
        let name_len = u32::from_le_bytes([
            data[offset + 8],
            data[offset + 9],
            data[offset + 10],
            data[offset + 11],
        ]) as usize;
        let start = offset + 12;
        let Some(end) = start.checked_add(name_len) else {
            break;
        };
        if end > size {
            break;
        }
        let text = decode_utf16_lenient(&data[start..end]);
        changes.push((action, text.trim_end_matches('\0').to_string()));
        if next_offset == 0 {
            break;
        }
        if next_offset < 12 || offset.saturating_add(next_offset) >= size {
            break;
        }
        offset += next_offset;
    }
    changes
}

/// 按 UTF-16LE 宽松解码：奇数尾字节或非法代理项转为替换字符，不返回错误。
fn decode_utf16_lenient(raw: &[u8]) -> String {
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let mut text = String::from_utf16_lossy(&units);
    if raw.len() % 2 == 1 {
        text.push('\u{FFFD}');
    }
    text
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeBatch {
    pub dirs: Vec<String>,
    pub subtrees: Vec<String>,
    /// 发生溢出的根目录（按首次出现顺序去重）。
    pub overflow_roots: Vec<String>,
    /// 溢出来源未知（如队列满）：调用方应视为全部根目录溢出。
    pub overflow_all: bool,
}

/// 排除判定回调（入参为归一化后的绝对路径）。
///
/// 约束：`ChangeCoalescer::add` 在获取内部锁之前调用该回调；回调内不得反向调用同一个
/// `ChangeCoalescer` 的任何方法（内部锁不支持重入），也不得阻塞。
pub type PathPredicate = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// 保持插入顺序的去重集合。
#[derive(Default)]
struct OrderedSet {
    order: VecDeque<String>,
    index: HashSet<String>,
}

impl OrderedSet {
    fn insert(&mut self, value: String) {
        if self.index.insert(value.clone()) {
            self.order.push_back(value);
        }
    }

    fn len(&self) -> usize {
        self.order.len()
    }

    fn clear(&mut self) {
        self.order.clear();
        self.index.clear();
    }

    fn take_front(&mut self) -> Option<String> {
        let value = self.order.pop_front()?;
        self.index.remove(&value);
        Some(value)
    }

    fn drain_all(&mut self) -> Vec<String> {
        self.index.clear();
        self.order.drain(..).collect()
    }

    fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.order.retain(|value| keep(value));
        self.index = self.order.iter().cloned().collect();
    }
}

struct Pending {
    dirs: OrderedSet,
    subtrees: OrderedSet,
    overflow_roots: OrderedSet,
    overflow_all: bool,
}

impl Pending {
    fn overflowed(&self) -> bool {
        self.overflow_all || self.overflow_roots.len() > 0
    }
}

/// 跨线程合并目录变化通知。
///
/// 内部用一把 `Mutex` 保护待处理集合；`PathPredicate` 在加锁前调用，并且不得在其内部
/// 反向调用本实例（见 [`PathPredicate`]）。
pub struct ChangeCoalescer {
    root: Option<String>,
    is_excluded: Option<PathPredicate>,
    max_pending: usize,
    pending: Mutex<Pending>,
}

impl ChangeCoalescer {
    pub fn new(
        root: Option<&str>,
        is_excluded: Option<PathPredicate>,
        max_pending: usize,
    ) -> ChangeCoalescer {
        let root = root.filter(|value| !value.is_empty()).map(absolute_path);
        ChangeCoalescer {
            root,
            is_excluded,
            max_pending: max_pending.max(1),
            pending: Mutex::new(Pending {
                dirs: OrderedSet::default(),
                subtrees: OrderedSet::default(),
                overflow_roots: OrderedSet::default(),
                overflow_all: false,
            }),
        }
    }

    pub fn overflowed(&self) -> bool {
        lock(&self.pending).overflowed()
    }

    pub fn pending_count(&self) -> usize {
        let pending = lock(&self.pending);
        pending.dirs.len() + pending.subtrees.len()
    }

    /// 记录一次溢出，并只丢弃位于 `root` 之下的待处理项。`root` 是发生溢出的根目录。
    pub fn mark_overflow(&self, root: &str) {
        let root = absolute_path(root);
        let mut pending = lock(&self.pending);
        pending.overflow_roots.insert(root.clone());
        pending.dirs.retain(|path| !is_under_root(&root, path));
        pending.subtrees.retain(|path| !is_under_root(&root, path));
    }

    pub fn add(&self, path: &str) {
        if path.is_empty() {
            return;
        }
        let absolute = self.normalize(path);
        if let Some(is_excluded) = &self.is_excluded
            && is_excluded(&absolute)
        {
            return;
        }
        let parent = parent_dir(&absolute);
        let mut pending = lock(&self.pending);
        // `overflow_all` 表示所有根的待处理变化都会被整轮重扫覆盖，可安全丢弃新事件；
        // 单根溢出只覆盖该根，其它根的新事件必须保留到下一批，避免丢失更新。
        if pending.overflow_all {
            return;
        }
        if let Some(parent) = parent {
            pending.dirs.insert(parent);
        }
        pending.subtrees.insert(absolute);
        if pending.dirs.len() + pending.subtrees.len() > self.max_pending {
            pending.overflow_all = true;
            pending.dirs.clear();
            pending.subtrees.clear();
        }
    }

    /// 只把路径放回待重扫子树集合（不登记父目录），用于根目录重试等需要整树重扫的路径。
    pub fn add_subtree(&self, path: &str) {
        if path.is_empty() {
            return;
        }
        let absolute = self.normalize(path);
        if let Some(is_excluded) = &self.is_excluded
            && is_excluded(&absolute)
        {
            return;
        }
        let mut pending = lock(&self.pending);
        if pending.overflow_all {
            return;
        }
        pending.subtrees.insert(absolute);
        if pending.dirs.len() + pending.subtrees.len() > self.max_pending {
            pending.overflow_all = true;
            pending.dirs.clear();
            pending.subtrees.clear();
        }
    }

    /// 只把目录放回待重扫集合（不登记子树），用于整批维护失败后原样放回目录项。
    pub fn add_dir(&self, path: &str) {
        if path.is_empty() {
            return;
        }
        let absolute = self.normalize(path);
        if let Some(is_excluded) = &self.is_excluded
            && is_excluded(&absolute)
        {
            return;
        }
        let mut pending = lock(&self.pending);
        if pending.overflow_all {
            return;
        }
        pending.dirs.insert(absolute);
        if pending.dirs.len() + pending.subtrees.len() > self.max_pending {
            pending.overflow_all = true;
            pending.dirs.clear();
            pending.subtrees.clear();
        }
    }

    pub fn take_batch(&self, max_dirs: usize) -> ChangeBatch {
        let limit = max_dirs.max(1);
        let mut pending = lock(&self.pending);
        if pending.overflowed() {
            let overflow_roots = pending.overflow_roots.drain_all();
            let overflow_all = pending.overflow_all;
            pending.overflow_all = false;
            // 保留溢出后新登记的 dirs / subtrees，留给下一批处理。
            return ChangeBatch {
                dirs: Vec::new(),
                subtrees: Vec::new(),
                overflow_roots,
                overflow_all,
            };
        }
        let mut dirs = Vec::new();
        while dirs.len() < limit {
            match pending.dirs.take_front() {
                Some(dir) => dirs.push(dir),
                None => break,
            }
        }
        let mut subtrees = Vec::new();
        while subtrees.len() < limit {
            match pending.subtrees.take_front() {
                Some(subtree) => subtrees.push(subtree),
                None => break,
            }
        }
        ChangeBatch {
            dirs,
            subtrees,
            overflow_roots: Vec::new(),
            overflow_all: false,
        }
    }

    fn normalize(&self, path: &str) -> String {
        let combined = match &self.root {
            Some(root) if !is_abs(path) => join_root(root, path),
            _ => path.to_string(),
        };
        absolute_path(&combined)
    }
}

pub type ChangeCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type OverflowCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type ErrorCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// 被弃资源上限：达到后服务层不再自动重启监听，避免错误路径无限积累。
pub const MAX_ABANDONED_RESOURCES: usize = 32;

/// 未能在停止时确认完成的资源：保留到静态列表，避免内核写入已释放内存。
/// 每次 watcher 停止或维护线程轮询时用零超时复查事件，完成后即取回并释放。
struct AbandonedResources {
    dir_handle: isize,
    event: isize,
    io: Arc<IoBlock>,
}

static ABANDONED_RESOURCES: Mutex<Vec<AbandonedResources>> = Mutex::new(Vec::new());

/// 当前保留的被弃资源数量，供服务层判断是否降级停止自动重启监听。
pub fn abandoned_count() -> usize {
    lock(&ABANDONED_RESOURCES).len()
}

/// 回收已完成的被弃资源：只释放事件已置位（内核不再写内存）的条目。
/// 返回本次释放的数量。
pub fn reclaim_abandoned() -> usize {
    let mut list = lock(&ABANDONED_RESOURCES);
    let mut kept = Vec::with_capacity(list.len());
    let mut released = 0;
    for resource in list.drain(..) {
        let event = HANDLE(resource.event as *mut c_void);
        // SAFETY: event 是列表持有的有效事件句柄；0 超时只查询是否已完成。
        let completed = (unsafe { WaitForSingleObject(event, 0) }) == WAIT_OBJECT_0;
        if completed {
            let AbandonedResources {
                dir_handle,
                event: event_raw,
                io,
            } = resource;
            // SAFETY: 内核已确认不再写入该 I/O，关闭句柄并释放缓冲区是安全的。
            let _ = OwnedHandle::new(dir_handle);
            let _ = OwnedHandle::new(event_raw);
            drop(io);
            released += 1;
        } else {
            kept.push(resource);
        }
    }
    *list = kept;
    released
}

/// 测试辅助：向被弃列表注入一个可触发/保持挂起的合成资源。
#[doc(hidden)]
pub fn test_abandon_resource(signaled: bool) {
    // SAFETY: 无名字、无安全属性；有效句柄立即交由 OwnedHandle 管理。
    let event = unsafe { CreateEventW::<PCWSTR>(None, false, false, PCWSTR::null()) }
        .expect("创建测试事件句柄");
    let event = OwnedHandle::new(event.0 as isize).expect("接管测试事件句柄");
    // SAFETY: 同上，第二个事件句柄充当目录句柄。
    let dir = unsafe { CreateEventW::<PCWSTR>(None, false, false, PCWSTR::null()) }
        .expect("创建测试目录句柄");
    let dir = OwnedHandle::new(dir.0 as isize).expect("接管测试目录句柄");
    let dir_raw = dir.into_raw();
    let event_raw = event.into_raw();
    if signaled {
        // SAFETY: event_raw 是有效事件句柄。
        let _ = unsafe { SetEvent(HANDLE(event_raw as *mut c_void)) };
    }
    let io = Arc::new(IoBlock::new(HANDLE(event_raw as *mut c_void), 16));
    lock(&ABANDONED_RESOURCES).push(AbandonedResources {
        dir_handle: dir_raw,
        event: event_raw,
        io,
    });
}

/// 测试辅助：把当前列表里的被弃事件全部置为完成，模拟挂起读取延迟完成。
#[doc(hidden)]
pub fn test_signal_all_abandoned() {
    let list = lock(&ABANDONED_RESOURCES);
    for resource in list.iter() {
        // SAFETY: event 是列表持有的有效事件句柄。
        let _ = unsafe { SetEvent(HANDLE(resource.event as *mut c_void)) };
    }
}

/// overlapped 读使用的 OVERLAPPED 与缓冲区。
///
/// 地址在整个监听期间保持稳定（固定在 `Arc` 中）；内容由监听线程或 `start()` 调用线程
/// 串行读写（两者通过 `state` 锁和参数初始化交接，不会并发访问）。
/// `stop` 仅取 OVERLAPPED 地址交给 `CancelIoEx`，不解引用内容。
struct IoBlock {
    overlapped: UnsafeCell<OVERLAPPED>,
    buffer: UnsafeCell<Vec<u8>>,
}

// SAFETY: 只有发出/读取 I/O 的线程会访问 OVERLAPPED 与缓冲区的值；`Arc<IoBlock>` 被移到静态列表时
// 也只保留内存不访问内容。
unsafe impl Send for IoBlock {}
// SAFETY: 发起/读取 I/O 串行进行（启动时由 start 发起第一次，之后由监听线程发起）；
// 停止线程只通过 `overlapped_ptr` 取地址用于 `CancelIoEx`，不创建对内部数据的引用。
// 未决 I/O 期间由内核独占写入，Rust 侧不访问。
unsafe impl Sync for IoBlock {}

impl IoBlock {
    fn new(event: HANDLE, buffer_size: usize) -> IoBlock {
        let overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        IoBlock {
            overlapped: UnsafeCell::new(overlapped),
            buffer: UnsafeCell::new(vec![0u8; buffer_size]),
        }
    }

    fn overlapped_ptr(&self) -> *mut OVERLAPPED {
        self.overlapped.get()
    }

    /// 发起下一次读取前清空 OVERLAPPED 除 `hEvent` 外的字段。
    fn reset_overlapped(&self) {
        // SAFETY: 只在无在途 I/O 时由 start 或监听线程调用；OVERLAPPED 地址稳定，hEvent 是有效句柄。
        unsafe {
            let overlapped = self.overlapped.get();
            let event = (*overlapped).hEvent;
            *overlapped = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
        }
    }

    fn buffer_ptr(&self) -> *mut c_void {
        // SAFETY: 缓冲区在 Arc 存续期间地址稳定；此处只取原始指针，不创建长期引用。
        unsafe { (*self.buffer.get()).as_mut_ptr().cast::<c_void>() }
    }

    fn with_bytes<R>(&self, count: usize, f: impl FnOnce(&[u8]) -> R) -> R {
        // SAFETY: 调用方只在 overlapped 读完成后调用，此时内核不再写入缓冲区。
        let buffer = unsafe { &*self.buffer.get() };
        let end = count.min(buffer.len());
        f(&buffer[..end])
    }
}

struct Resources {
    dir_handle: OwnedHandle,
    event: OwnedHandle,
    io: Arc<IoBlock>,
}

struct RunState {
    resources: Option<Resources>,
    thread: Option<JoinHandle<()>>,
    finished: bool,
    /// 是否已经发出第一次尚未完成的目录读取（已武装，不会丢失之后的变化）。
    armed: bool,
}

/// `start()` 同步发出的第一次读取的结果。
#[derive(Clone, Copy)]
enum InitialRead {
    Pending,
    Overflow,
}

/// 发起或同步尝试发起一次目录读取的结果。
enum ReadStart {
    Pending,
    Overflow,
    Failed(String),
}

struct WatcherInner {
    root: String,
    on_change: ChangeCallback,
    is_excluded: Option<PathPredicate>,
    on_overflow: Option<OverflowCallback>,
    on_error: Option<ErrorCallback>,
    buffer_size: usize,
    stop_flag: AtomicBool,
    state: Mutex<RunState>,
    finished: Condvar,
}

impl WatcherInner {
    fn report_error(&self, message: &str) {
        logging::error(message);
        if let Some(callback) = &self.on_error
            && let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(message)))
        {
            logging::error(&format!(
                "目录监听错误回调发生 panic：{}（{}）",
                self.root,
                panic_message(payload.as_ref())
            ));
        }
    }

    fn notify_overflow(&self) {
        let Some(callback) = &self.on_overflow else {
            return;
        };
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(&self.root)))
        {
            logging::error(&format!(
                "目录监听溢出回调发生 panic：{}（{}）",
                self.root,
                panic_message(payload.as_ref())
            ));
        }
    }

    fn notify_change(&self, relative: &str) {
        let callback = &self.on_change;
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(relative)))
        {
            logging::error(&format!(
                "目录变化回调发生 panic：{}（{}）：{}",
                self.root,
                relative,
                panic_message(payload.as_ref())
            ));
        }
    }
}

/// 单个根目录的后台监听器（overlapped `ReadDirectoryChangesW`）。
///
/// 回调都在监听线程上执行：回调内不要阻塞，也不要同步调用本监听器的 `stop` / `Drop`
/// （线程等待自身退出会拖到超时）；回调 panic 会被隔离并记日志。
pub struct DirectoryWatcher {
    inner: Arc<WatcherInner>,
}

impl DirectoryWatcher {
    pub fn new(
        root: &str,
        on_change: ChangeCallback,
        is_excluded: Option<PathPredicate>,
        on_overflow: Option<OverflowCallback>,
        on_error: Option<ErrorCallback>,
        buffer_size: usize,
    ) -> Result<DirectoryWatcher, String> {
        let root = absolute_path(root);
        let buffer_size = buffer_size.max(1024);
        let resources = open_resources(&root, buffer_size)?;
        Ok(DirectoryWatcher {
            inner: Arc::new(WatcherInner {
                root,
                on_change,
                is_excluded,
                on_overflow,
                on_error,
                buffer_size,
                stop_flag: AtomicBool::new(false),
                state: Mutex::new(RunState {
                    resources: Some(resources),
                    thread: None,
                    finished: true,
                    armed: false,
                }),
                finished: Condvar::new(),
            }),
        })
    }

    pub fn start(&self) -> Result<(), String> {
        let inner = &self.inner;
        let mut state = lock(&inner.state);
        if !state.finished
            && state
                .thread
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
        {
            return Ok(());
        }
        if let Some(previous) = state.thread.take() {
            drop(state);
            let _ = previous.join();
            state = lock(&inner.state);
        }
        inner.stop_flag.store(false, Ordering::SeqCst);
        state.armed = false;
        if state.resources.is_none() {
            let resources = open_resources(&inner.root, inner.buffer_size)?;
            state.resources = Some(resources);
        }
        let (dir_handle, io) = {
            let resources = state.resources.as_ref().expect("监听资源已检查");
            (
                HANDLE(resources.dir_handle.raw() as *mut c_void),
                Arc::clone(&resources.io),
            )
        };
        let buffer_len = u32::try_from(inner.buffer_size).unwrap_or(u32::MAX);
        // 在启动线程上同步发出第一次读取，使 `start()` 返回时监听已经武装。
        let initial = match issue_read(dir_handle, &io, buffer_len) {
            ReadStart::Pending => {
                state.armed = true;
                InitialRead::Pending
            }
            ReadStart::Overflow => InitialRead::Overflow,
            ReadStart::Failed(detail) => {
                state.finished = true;
                drop(state);
                inner.report_error(&format!("监听目录失败：{}（{detail}）", inner.root));
                finalize_resources(inner, false);
                return Err(detail);
            }
        };
        state.finished = false;
        let thread_inner = Arc::clone(inner);
        let spawned = thread::Builder::new()
            .name("oml-dir-watch".to_string())
            .spawn(move || run_watch(thread_inner, initial));
        match spawned {
            Ok(handle) => {
                state.thread = Some(handle);
                Ok(())
            }
            Err(err) => {
                state.finished = true;
                state.armed = false;
                drop(state);
                finalize_resources(inner, matches!(initial, InitialRead::Pending));
                Err(format!("启动监听线程失败：{err}"))
            }
        }
    }

    /// 监听线程存活并且已经发出第一次尚未完成的目录读取。
    pub fn is_armed(&self) -> bool {
        if self.inner.stop_flag.load(Ordering::SeqCst) {
            return false;
        }
        let state = lock(&self.inner.state);
        state.armed
            && !state.finished
            && state
                .thread
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
    }

    pub fn is_alive(&self) -> bool {
        if self.inner.stop_flag.load(Ordering::SeqCst) {
            return false;
        }
        let state = lock(&self.inner.state);
        !state.finished
            && state
                .thread
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
    }

    pub fn stop(&self, timeout: Duration) {
        let inner = &self.inner;
        inner.stop_flag.store(true, Ordering::SeqCst);
        {
            let state = lock(&inner.state);
            if let Some(resources) = state.resources.as_ref() {
                let handle = HANDLE(resources.dir_handle.raw() as *mut c_void);
                let overlapped = resources.io.overlapped_ptr();
                // SAFETY: 持有 state 锁期间资源不会被监听线程取走释放，句柄与 OVERLAPPED 有效；
                // CancelIoEx 仅取消挂起 I/O，不解引用缓冲区。
                let _ = unsafe { CancelIoEx(handle, Some(overlapped)) };
            }
        }
        let started = Instant::now();
        let mut state = lock(&inner.state);
        while !thread_done(&state) {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = match inner.finished.wait_timeout(state, remaining) {
                Ok(result) => result,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = guard;
        }
        if thread_done(&state)
            && let Some(handle) = state.thread.take()
        {
            drop(state);
            let _ = handle.join();
        }
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        self.stop(Duration::from_secs(3));
    }
}

fn thread_done(state: &RunState) -> bool {
    state.finished
        || state
            .thread
            .as_ref()
            .is_none_or(|handle| handle.is_finished())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn is_abs(path: &str) -> bool {
    Path::new(path).is_absolute()
}

fn join_root(root: &str, path: &str) -> String {
    let relative = Path::new(path);
    if relative.has_root()
        && let Some(drive) = root.get(..2).filter(|prefix| prefix.ends_with(':'))
    {
        return format!("{drive}{path}");
    }
    Path::new(root)
        .join(relative)
        .to_string_lossy()
        .into_owned()
}

fn absolute_path(path: &str) -> String {
    match std::path::absolute(Path::new(path)) {
        Ok(absolute) => absolute.to_string_lossy().into_owned(),
        Err(_) => path.to_string(),
    }
}

/// `path` 是否等于 `root` 或位于 `root` 之下（Windows 语义：不区分大小写，分隔符统一为 `\`）。
fn is_under_root(root: &str, path: &str) -> bool {
    let root = root.replace('/', "\\").to_lowercase();
    // 去掉根末尾的分隔符，避免路径恰等于不带分隔符的根时无法匹配。
    let root = root.trim_end_matches('\\');
    let path = path.replace('/', "\\").to_lowercase();
    let Some(rest) = path.strip_prefix(root) else {
        return false;
    };
    rest.is_empty() || rest.starts_with('\\')
}

fn parent_dir(absolute: &str) -> Option<String> {
    let path = Path::new(absolute);
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            Some(parent.to_string_lossy().into_owned())
        }
        _ if path.has_root() => Some(absolute.to_string()),
        _ => None,
    }
}

fn open_resources(root: &str, buffer_size: usize) -> Result<Resources, String> {
    // SAFETY: 事件无名字、无安全属性；返回的有效句柄立即交给 OwnedHandle 管理。
    let event = unsafe { CreateEventW::<PCWSTR>(None, false, false, PCWSTR::null()) }
        .map_err(|err| format!("创建监听事件失败：{}", WinError::from_core(&err)))?;
    let event =
        OwnedHandle::new(event.0 as isize).map_err(|err| format!("创建监听事件失败：{err}"))?;
    let wide_root = to_wide(root);
    // SAFETY: wide_root 以 NUL 结尾且在调用期间存活；目录句柄带 BACKUP_SEMANTICS 与
    // OVERLAPPED，共享读写删除；返回句柄立即由 OwnedHandle 接管。
    let dir = unsafe {
        CreateFileW(
            PCWSTR(wide_root.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|err| format!("无法监听目录：{root}（{}）", WinError::from_core(&err)))?;
    let dir_handle =
        OwnedHandle::new(dir.0 as isize).map_err(|err| format!("无法监听目录：{root}（{err}）"))?;
    let event_handle = HANDLE(event.raw() as *mut c_void);
    let io = Arc::new(IoBlock::new(event_handle, buffer_size));
    Ok(Resources {
        dir_handle,
        event,
        io,
    })
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.as_str()
    } else {
        "未知 panic"
    }
}

fn run_watch(inner: Arc<WatcherInner>, initial: InitialRead) {
    let read_pending = AtomicBool::new(matches!(initial, InitialRead::Pending));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_loop(&inner, &read_pending, initial);
    }));
    if let Err(payload) = outcome
        && !inner.stop_flag.load(Ordering::SeqCst)
    {
        inner.report_error(&format!(
            "监听目录异常：{}（{}）",
            inner.root,
            panic_message(payload.as_ref())
        ));
    }
    finalize_resources(&inner, read_pending.load(Ordering::SeqCst));
    let mut state = lock(&inner.state);
    state.finished = true;
    state.armed = false;
    inner.finished.notify_all();
}

/// 发起一次 overlapped 目录读取。调用方保证此时没有在途读取。
fn issue_read(handle: HANDLE, io: &IoBlock, buffer_len: u32) -> ReadStart {
    io.reset_overlapped();
    let overlapped = io.overlapped_ptr();
    let mut bytes_returned: u32 = 0;
    // SAFETY: handle/event 在监听线程收尾前有效；OVERLAPPED 与缓冲区地址在 Arc 存续期间
    // 稳定；请求异步读取并允许内核写入上述内存。
    let read_result = unsafe {
        ReadDirectoryChangesW(
            handle,
            io.buffer_ptr(),
            buffer_len,
            true,
            WATCH_FLAGS,
            Some(&mut bytes_returned),
            Some(overlapped),
            None,
        )
    };
    match read_result {
        Ok(()) => ReadStart::Pending,
        Err(err) => {
            let code = WinError::from_core(&err).win32_code();
            if code == Some(ERROR_IO_PENDING.0) {
                ReadStart::Pending
            } else if code == Some(ERROR_NOTIFY_ENUM_DIR.0) {
                ReadStart::Overflow
            } else {
                ReadStart::Failed(format!("错误 {}", error_code_text(code, &err)))
            }
        }
    }
}

fn run_loop(inner: &WatcherInner, read_pending: &AtomicBool, initial: InitialRead) {
    let (handle, event, io) = {
        let state = lock(&inner.state);
        let Some(resources) = state.resources.as_ref() else {
            drop(state);
            if !inner.stop_flag.load(Ordering::SeqCst) {
                inner.report_error(&format!("监听目录失败：{}（监听资源缺失）", inner.root));
            }
            return;
        };
        (
            HANDLE(resources.dir_handle.raw() as *mut c_void),
            HANDLE(resources.event.raw() as *mut c_void),
            Arc::clone(&resources.io),
        )
    };
    let buffer_len = u32::try_from(inner.buffer_size).unwrap_or(u32::MAX);
    let overlapped = io.overlapped_ptr();
    let mut have_pending = matches!(initial, InitialRead::Pending);
    let mut initial_overflow = matches!(initial, InitialRead::Overflow);
    while !inner.stop_flag.load(Ordering::SeqCst) {
        if have_pending {
            // 第一次读取由 `start()` 同步发出，随后由本线程沿用。
        } else if initial_overflow {
            initial_overflow = false;
            inner.notify_overflow();
            continue;
        } else {
            match issue_read(handle, &io, buffer_len) {
                ReadStart::Pending => {
                    read_pending.store(true, Ordering::SeqCst);
                }
                ReadStart::Overflow => {
                    inner.notify_overflow();
                    continue;
                }
                ReadStart::Failed(detail) => {
                    if !inner.stop_flag.load(Ordering::SeqCst) {
                        inner.report_error(&format!("监听目录失败：{}（{detail}）", inner.root));
                    }
                    return;
                }
            }
        }
        have_pending = false;
        {
            let mut state = lock(&inner.state);
            state.armed = true;
        }
        let mut completed = false;
        while !completed && !inner.stop_flag.load(Ordering::SeqCst) {
            // SAFETY: event 是有效事件句柄；200ms 超时只轮询停止标志。
            let wait = unsafe { WaitForSingleObject(event, 200) };
            if wait == WAIT_OBJECT_0 {
                completed = true;
                break;
            }
            if wait == WAIT_TIMEOUT {
                // Windows 在根目录被改名后仍保持句柄有效，挂起的读取可能永远不完成；
                // 同时根路径也已消失。轮询确认路径仍存在，否则上报错误并退出（由上层重启）。
                if !Path::new(&inner.root).exists() {
                    if !inner.stop_flag.load(Ordering::SeqCst) {
                        inner.report_error(&format!(
                            "监听目录失败：{}（目录已被删除或重命名）",
                            inner.root
                        ));
                    }
                    return;
                }
                continue;
            }
            if !inner.stop_flag.load(Ordering::SeqCst) {
                inner.report_error(&format!(
                    "监听目录失败：{}（等待目录变化事件失败：{}）",
                    inner.root,
                    WinError::last()
                ));
            }
            return;
        }
        if !completed {
            // 尚未观察到完成就收到停止请求：保留 read_pending，由收尾取消并等待。
            break;
        }
        let mut transferred: u32 = 0;
        // SAFETY: 事件已置位表明本次 overlapped 读完成；读取结果不阻塞。
        let result = unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, false) };
        read_pending.store(false, Ordering::SeqCst);
        if inner.stop_flag.load(Ordering::SeqCst) {
            break;
        }
        if let Err(err) = result {
            let code = WinError::from_core(&err).win32_code();
            if code == Some(ERROR_NOTIFY_ENUM_DIR.0) {
                inner.notify_overflow();
                continue;
            }
            if !inner.stop_flag.load(Ordering::SeqCst) {
                inner.report_error(&format!(
                    "监听目录失败：{}（错误 {}）",
                    inner.root,
                    error_code_text(code, &err)
                ));
            }
            return;
        }
        let count = transferred as usize;
        if count == 0 {
            inner.notify_overflow();
            continue;
        }
        let changes = io.with_bytes(count, parse_changes);
        for (_action, relative) in changes {
            if relative.is_empty() {
                continue;
            }
            let absolute = if is_abs(&relative) {
                relative.clone()
            } else {
                join_root(&inner.root, &relative)
            };
            if let Some(is_excluded) = &inner.is_excluded
                && is_excluded(&absolute)
            {
                continue;
            }
            inner.notify_change(&relative);
        }
    }
}

fn error_code_text(code: Option<u32>, err: &windows::core::Error) -> String {
    match code {
        Some(code) => code.to_string(),
        None => WinError::from_core(err).to_string(),
    }
}

fn finalize_resources(inner: &WatcherInner, read_pending: bool) {
    let _ = reclaim_abandoned();
    let held = {
        let mut state = lock(&inner.state);
        state.resources.take()
    };
    let Some(resources) = held else {
        return;
    };
    let handle = HANDLE(resources.dir_handle.raw() as *mut c_void);
    let event = HANDLE(resources.event.raw() as *mut c_void);
    let overlapped = resources.io.overlapped_ptr();
    // SAFETY: 资源刚从 state 取出，监听线程独占所有权；句柄与 OVERLAPPED 有效。
    let _ = unsafe { CancelIoEx(handle, Some(overlapped)) };
    let completed = if read_pending {
        // SAFETY: event 有效且尚未关闭；等待取消完成最多 2 秒，确认内核不再写内存。
        (unsafe { WaitForSingleObject(event, 2000) }) == WAIT_OBJECT_0
    } else {
        true
    };
    if completed {
        drop(resources);
    } else {
        let Resources {
            dir_handle,
            event: held_event,
            io,
        } = resources;
        let dir_raw = dir_handle.into_raw();
        let event_raw = held_event.into_raw();
        let mut list = lock(&ABANDONED_RESOURCES);
        list.push(AbandonedResources {
            dir_handle: dir_raw,
            event: event_raw,
            io,
        });
        let count = list.len();
        drop(list);
        logging::warn(&format!(
            "停止目录监听时等待挂起的目录读取超时，句柄与缓冲区已保留不释放（当前 {count} 个，上限 {MAX_ABANDONED_RESOURCES}）"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Python `tests/test_watcher.py::WatchFlagsTests`：只监听文件名与目录名变化。
    #[test]
    fn py_watch_flags_only_name_changes() {
        let expected =
            FILE_NOTIFY_CHANGE(FILE_NOTIFY_CHANGE_FILE_NAME.0 | FILE_NOTIFY_CHANGE_DIR_NAME.0);
        assert_eq!(WATCH_FLAGS, expected);
        for (name, bit) in [
            (
                "FILE_NOTIFY_CHANGE_ATTRIBUTES",
                windows::Win32::Storage::FileSystem::FILE_NOTIFY_CHANGE_ATTRIBUTES,
            ),
            (
                "FILE_NOTIFY_CHANGE_SIZE",
                windows::Win32::Storage::FileSystem::FILE_NOTIFY_CHANGE_SIZE,
            ),
            (
                "FILE_NOTIFY_CHANGE_LAST_WRITE",
                windows::Win32::Storage::FileSystem::FILE_NOTIFY_CHANGE_LAST_WRITE,
            ),
            (
                "FILE_NOTIFY_CHANGE_CREATION",
                windows::Win32::Storage::FileSystem::FILE_NOTIFY_CHANGE_CREATION,
            ),
        ] {
            assert_eq!(WATCH_FLAGS.0 & bit.0, 0, "{name}");
        }
    }
}
