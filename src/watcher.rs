//! 目录变化监听与批量合并。
//!
//! 契约见 `docs/rust-design.md` §5.1；语义对照 `oml/watcher.py`。
//!
//! 每个目录句柄同时挂起两个 overlapped `ReadDirectoryChangesW` 读取（双缓冲）：
//! 一个槽位完成时先复制出已完成的字节，立刻在该槽位补发下一次读取，再解析复制出的
//! 缓冲并回调，避免单缓冲在“完成通知到重新挂读”之间的空档丢事件。两个槽位各有一份
//! `buffer_size` 大小的缓冲区（沿用调用方传入的 `watch_buffer_size` 配置，默认 1 MiB，
//! 见 `src/index_service.rs`），因此每个根目录的监听缓冲区内存约为配置值的两倍。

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
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::PCWSTR;

use crate::logging;
use crate::win::error::WinError;
use crate::win::handle::OwnedHandle;

/// 只监听文件名与目录名变化（新增、删除、改名），不监听内容写入等其它事件。
const WATCH_FLAGS: FILE_NOTIFY_CHANGE =
    FILE_NOTIFY_CHANGE(FILE_NOTIFY_CHANGE_FILE_NAME.0 | FILE_NOTIFY_CHANGE_DIR_NAME.0);

/// `ReadDirectoryChangesW` 的 `FILE_NOTIFY_INFORMATION::Action` 取值。
pub const FILE_ACTION_ADDED: u32 = 1;
pub const FILE_ACTION_REMOVED: u32 = 2;
pub const FILE_ACTION_MODIFIED: u32 = 3;
pub const FILE_ACTION_RENAMED_OLD_NAME: u32 = 4;
pub const FILE_ACTION_RENAMED_NEW_NAME: u32 = 5;

/// 解析后的目录变化事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeEvent {
    Added(String),
    Removed(String),
    Modified(String),
    /// `FILE_ACTION_RENAMED_OLD_NAME` 紧接 `FILE_ACTION_RENAMED_NEW_NAME` 配对成功。
    Renamed {
        from: String,
        to: String,
    },
    /// 未配对（如跨缓冲区拆开）或未知动作，按原路径交给调用方回退处理。
    Other {
        action: u32,
        path: String,
    },
}

/// 解析 ReadDirectoryChangesW 的缓冲区：返回 (动作, 相对路径)；非法条目跳过。
pub fn parse_changes(data: &[u8]) -> Vec<(u32, String)> {
    parse_records(data)
}

/// 解析缓冲区并把相邻的改名旧名/新名记录配对为 [`ChangeEvent::Renamed`]。
pub fn parse_events(data: &[u8]) -> Vec<ChangeEvent> {
    let records = parse_records(data);
    let mut events = Vec::with_capacity(records.len());
    let mut index = 0;
    while index < records.len() {
        let (action, path) = &records[index];
        match *action {
            FILE_ACTION_ADDED => events.push(ChangeEvent::Added(path.clone())),
            FILE_ACTION_REMOVED => events.push(ChangeEvent::Removed(path.clone())),
            FILE_ACTION_MODIFIED => events.push(ChangeEvent::Modified(path.clone())),
            FILE_ACTION_RENAMED_OLD_NAME => {
                if let Some((next_action, next_path)) = records.get(index + 1)
                    && *next_action == FILE_ACTION_RENAMED_NEW_NAME
                {
                    events.push(ChangeEvent::Renamed {
                        from: path.clone(),
                        to: next_path.clone(),
                    });
                    index += 2;
                    continue;
                }
                events.push(ChangeEvent::Other {
                    action: *action,
                    path: path.clone(),
                });
            }
            _ => events.push(ChangeEvent::Other {
                action: *action,
                path: path.clone(),
            }),
        }
        index += 1;
    }
    events
}

/// 逐条解析 `FILE_NOTIFY_INFORMATION` 链：越界、长度不足或 `NextEntryOffset`
/// 非法的条目停止解析，保留此前已解析的完整记录。
fn parse_records(data: &[u8]) -> Vec<(u32, String)> {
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

/// 单批精确条目路径的上限；与目录批大小独立，保证 50_000 条积压可在数轮内排空。
pub const ENTRY_BATCH_SIZE: usize = 2000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeBatch {
    pub dirs: Vec<String>,
    pub subtrees: Vec<String>,
    /// `add` 记录的精确文件/目录路径（未分类），由服务层按磁盘 stat 决定增量同步或回退目录重扫。
    pub entries: Vec<String>,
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
    entries: OrderedSet,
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
                entries: OrderedSet::default(),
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
        pending.dirs.len() + pending.subtrees.len() + pending.entries.len()
    }

    /// 记录一次溢出，并只丢弃位于 `root` 之下的待处理项。`root` 是发生溢出的根目录。
    pub fn mark_overflow(&self, root: &str) {
        let root = absolute_path(root);
        let mut pending = lock(&self.pending);
        pending.overflow_roots.insert(root.clone());
        pending.dirs.retain(|path| !is_under_root(&root, path));
        pending.subtrees.retain(|path| !is_under_root(&root, path));
        pending.entries.retain(|path| !is_under_root(&root, path));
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
        let mut pending = lock(&self.pending);
        // `overflow_all` 表示所有根的待处理变化都会被整轮重扫覆盖，可安全丢弃新事件；
        // 单根溢出只覆盖该根，其它根的新事件必须保留到下一批，避免丢失更新。
        if pending.overflow_all {
            return;
        }
        pending.entries.insert(absolute);
        if pending.dirs.len() + pending.subtrees.len() + pending.entries.len() > self.max_pending {
            pending.overflow_all = true;
            pending.dirs.clear();
            pending.subtrees.clear();
            pending.entries.clear();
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
        if pending.dirs.len() + pending.subtrees.len() + pending.entries.len() > self.max_pending {
            pending.overflow_all = true;
            pending.dirs.clear();
            pending.subtrees.clear();
            pending.entries.clear();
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
        if pending.dirs.len() + pending.subtrees.len() + pending.entries.len() > self.max_pending {
            pending.overflow_all = true;
            pending.dirs.clear();
            pending.subtrees.clear();
            pending.entries.clear();
        }
    }

    pub fn take_batch(&self, max_dirs: usize) -> ChangeBatch {
        let limit = max_dirs.max(1);
        let mut pending = lock(&self.pending);
        if pending.overflowed() {
            let overflow_roots = pending.overflow_roots.drain_all();
            let overflow_all = pending.overflow_all;
            pending.overflow_all = false;
            // 保留溢出后新登记的 dirs / subtrees / entries，留给下一批处理。
            return ChangeBatch {
                dirs: Vec::new(),
                subtrees: Vec::new(),
                entries: Vec::new(),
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
        let mut entries = Vec::new();
        while entries.len() < ENTRY_BATCH_SIZE {
            match pending.entries.take_front() {
                Some(entry) => entries.push(entry),
                None => break,
            }
        }
        ChangeBatch {
            dirs,
            subtrees,
            entries,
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
    events: [isize; 2],
    /// 哪些槽位当时仍有在途读；只有这些槽位的事件置位后才算内核不再写内存。
    pending: [bool; 2],
    io: Arc<IoBuffers>,
}

static ABANDONED_RESOURCES: Mutex<Vec<AbandonedResources>> = Mutex::new(Vec::new());

/// 当前保留的被弃资源数量，供服务层判断是否降级停止自动重启监听。
pub fn abandoned_count() -> usize {
    lock(&ABANDONED_RESOURCES).len()
}

/// 回收已完成的被弃资源：只释放仍在途的槽位事件全部已置位（内核不再写内存）的条目。
/// 返回本次释放的数量。
pub fn reclaim_abandoned() -> usize {
    let mut list = lock(&ABANDONED_RESOURCES);
    let mut kept = Vec::with_capacity(list.len());
    let mut released = 0;
    for resource in list.drain(..) {
        let completed = resource
            .events
            .iter()
            .zip(resource.pending.iter())
            .filter(|(_, pending)| **pending)
            .all(|(&raw, _)| {
                let event = HANDLE(raw as *mut c_void);
                // SAFETY: event 是列表持有的有效事件句柄；0 超时只查询是否已完成。
                (unsafe { WaitForSingleObject(event, 0) }) == WAIT_OBJECT_0
            });
        if completed {
            let AbandonedResources {
                dir_handle,
                events,
                pending: _,
                io,
            } = resource;
            // SAFETY: 内核已确认不再写入该 I/O，关闭句柄并释放缓冲区是安全的。
            let _ = OwnedHandle::new(dir_handle);
            for raw in events {
                let _ = OwnedHandle::new(raw);
            }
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
    let make_event = || {
        // SAFETY: 无名字、无安全属性；有效句柄立即交由 OwnedHandle 管理。
        let event = unsafe { CreateEventW::<PCWSTR>(None, false, false, PCWSTR::null()) }
            .expect("创建测试事件句柄");
        OwnedHandle::new(event.0 as isize).expect("接管测试事件句柄")
    };
    let event0 = make_event();
    let event1 = make_event();
    let dir = make_event();
    let dir_raw = dir.into_raw();
    let events = [event0.into_raw(), event1.into_raw()];
    if signaled {
        for raw in events {
            // SAFETY: raw 是有效事件句柄。
            let _ = unsafe { SetEvent(HANDLE(raw as *mut c_void)) };
        }
    }
    let io = Arc::new(IoBuffers::new(
        [
            HANDLE(events[0] as *mut c_void),
            HANDLE(events[1] as *mut c_void),
        ],
        16,
    ));
    lock(&ABANDONED_RESOURCES).push(AbandonedResources {
        dir_handle: dir_raw,
        events,
        pending: [true, true],
        io,
    });
}

/// 测试辅助：把当前列表里的被弃事件全部置为完成，模拟挂起读取延迟完成。
#[doc(hidden)]
pub fn test_signal_all_abandoned() {
    let list = lock(&ABANDONED_RESOURCES);
    for resource in list.iter() {
        for raw in resource.events {
            // SAFETY: raw 是列表持有的有效事件句柄。
            let _ = unsafe { SetEvent(HANDLE(raw as *mut c_void)) };
        }
    }
}

/// 一个 overlapped 读槽位使用的 OVERLAPPED 与缓冲区。
///
/// 地址在整个监听期间保持稳定（固定在 `Arc<IoBuffers>` 中）；每个槽位同一时刻至多
/// 有一个在途读取，由监听线程（或 `start()` 调用线程在交接前）串行发起/读取。
/// `stop` 仅取 OVERLAPPED 地址交给 `CancelIoEx`，不解引用内容。
struct IoSlot {
    overlapped: UnsafeCell<OVERLAPPED>,
    buffer: UnsafeCell<Vec<u8>>,
}

// SAFETY: 只有发出/读取 I/O 的线程会访问 OVERLAPPED 与缓冲区的值；`Arc<IoBuffers>` 被移到
// 静态列表时也只保留内存不访问内容。
unsafe impl Send for IoSlot {}
// SAFETY: 同一槽位发起/读取 I/O 串行进行（启动时由 start 发起第一次，之后由监听线程发起）；
// 停止线程只通过 `overlapped_ptr` 取地址用于 `CancelIoEx`，不创建对内部数据的引用。
// 未决 I/O 期间由内核独占写入，Rust 侧不访问。
unsafe impl Sync for IoSlot {}

impl IoSlot {
    fn new(event: HANDLE, buffer_size: usize) -> IoSlot {
        let overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        IoSlot {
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

    /// 复制出已完成的字节，之后可以立即在同一个槽位重新挂读而不覆盖解析中的数据。
    fn copy_bytes(&self, count: usize) -> Vec<u8> {
        // SAFETY: 调用方只在 overlapped 读完成后调用，此时内核不再写入缓冲区。
        let buffer = unsafe { &*self.buffer.get() };
        let end = count.min(buffer.len());
        buffer[..end].to_vec()
    }
}

/// 双缓冲槽位集合：每个槽位各自持有 OVERLAPPED 与缓冲区，共享同一个目录句柄。
struct IoBuffers {
    slots: [IoSlot; 2],
}

// SAFETY: 两个槽位各自只被持有它的线程串行访问；静态列表只保留内存不访问内容。
unsafe impl Send for IoBuffers {}
// SAFETY: 同 `IoSlot`。
unsafe impl Sync for IoBuffers {}

impl IoBuffers {
    fn new(events: [HANDLE; 2], buffer_size: usize) -> IoBuffers {
        IoBuffers {
            slots: [
                IoSlot::new(events[0], buffer_size),
                IoSlot::new(events[1], buffer_size),
            ],
        }
    }

    fn slot(&self, index: usize) -> &IoSlot {
        &self.slots[index]
    }
}

struct Resources {
    dir_handle: OwnedHandle,
    events: [OwnedHandle; 2],
    io: Arc<IoBuffers>,
}

struct RunState {
    resources: Option<Resources>,
    thread: Option<JoinHandle<()>>,
    finished: bool,
    /// 是否已经发出尚未完成的目录读取（已武装，不会丢失之后的变化）。
    armed: bool,
}

/// 单个槽位在 `start()` 同步发起第一次读取后的状态（失败已在 `start()` 处理）。
#[derive(Clone, Copy)]
enum SlotInit {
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
        // 在启动线程上同步为两个槽位各发出一次读取，使 `start()` 返回时监听已经武装。
        let mut initial = [SlotInit::Overflow; 2];
        let mut pending_mask = [false; 2];
        let mut failed: Option<String> = None;
        for (index, slot_init) in initial.iter_mut().enumerate() {
            match issue_read(dir_handle, io.slot(index), buffer_len) {
                ReadStart::Pending => {
                    *slot_init = SlotInit::Pending;
                    pending_mask[index] = true;
                }
                ReadStart::Overflow => *slot_init = SlotInit::Overflow,
                ReadStart::Failed(detail) => {
                    failed = Some(detail);
                    break;
                }
            }
        }
        if let Some(detail) = failed {
            state.finished = true;
            drop(state);
            inner.report_error(&format!("监听目录失败：{}（{detail}）", inner.root));
            finalize_resources(inner, pending_mask);
            return Err(detail);
        }
        state.armed = pending_mask[0] || pending_mask[1];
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
                finalize_resources(inner, pending_mask);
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
                for index in 0..2 {
                    let overlapped = resources.io.slot(index).overlapped_ptr();
                    // SAFETY: 持有 state 锁期间资源不会被监听线程取走释放，句柄与 OVERLAPPED 有效；
                    // CancelIoEx 仅取消挂起 I/O，不解引用缓冲区。
                    let _ = unsafe { CancelIoEx(handle, Some(overlapped)) };
                }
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

/// 把监听回调给出的相对路径拼到监听根目录下；已经是绝对路径时原样返回。
pub fn resolve_change_path(root: &str, relative: &str) -> String {
    if is_abs(relative) {
        relative.to_string()
    } else {
        join_root(root, relative)
    }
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

fn create_watch_event() -> Result<OwnedHandle, String> {
    // SAFETY: 事件无名字、无安全属性；返回的有效句柄立即交给 OwnedHandle 管理。
    let event = unsafe { CreateEventW::<PCWSTR>(None, false, false, PCWSTR::null()) }
        .map_err(|err| format!("创建监听事件失败：{}", WinError::from_core(&err)))?;
    OwnedHandle::new(event.0 as isize).map_err(|err| format!("创建监听事件失败：{err}"))
}

fn open_resources(root: &str, buffer_size: usize) -> Result<Resources, String> {
    let event0 = create_watch_event()?;
    let event1 = create_watch_event()?;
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
    let event_handles = [
        HANDLE(event0.raw() as *mut c_void),
        HANDLE(event1.raw() as *mut c_void),
    ];
    let io = Arc::new(IoBuffers::new(event_handles, buffer_size));
    Ok(Resources {
        dir_handle,
        events: [event0, event1],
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

fn run_watch(inner: Arc<WatcherInner>, initial: [SlotInit; 2]) {
    let read_pending = [
        AtomicBool::new(matches!(initial[0], SlotInit::Pending)),
        AtomicBool::new(matches!(initial[1], SlotInit::Pending)),
    ];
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
    finalize_resources(
        &inner,
        [
            read_pending[0].load(Ordering::SeqCst),
            read_pending[1].load(Ordering::SeqCst),
        ],
    );
    let mut state = lock(&inner.state);
    state.finished = true;
    state.armed = false;
    inner.finished.notify_all();
}

/// 发起一次 overlapped 目录读取。调用方保证该槽位此时没有在途读取。
fn issue_read(handle: HANDLE, io: &IoSlot, buffer_len: u32) -> ReadStart {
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

fn run_loop(inner: &WatcherInner, read_pending: &[AtomicBool; 2], initial: [SlotInit; 2]) {
    let (handle, events, io) = {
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
            [
                HANDLE(resources.events[0].raw() as *mut c_void),
                HANDLE(resources.events[1].raw() as *mut c_void),
            ],
            Arc::clone(&resources.io),
        )
    };
    let buffer_len = u32::try_from(inner.buffer_size).unwrap_or(u32::MAX);
    let mut pending = [
        matches!(initial[0], SlotInit::Pending),
        matches!(initial[1], SlotInit::Pending),
    ];
    let mut initial_overflow = [
        matches!(initial[0], SlotInit::Overflow),
        matches!(initial[1], SlotInit::Overflow),
    ];
    while !inner.stop_flag.load(Ordering::SeqCst) {
        for flag in &mut initial_overflow {
            if *flag {
                *flag = false;
                inner.notify_overflow();
            }
        }
        // 给没有在途读取的槽位补发读取。
        for index in 0..2 {
            if pending[index] {
                continue;
            }
            match issue_read(handle, io.slot(index), buffer_len) {
                ReadStart::Pending => {
                    pending[index] = true;
                    read_pending[index].store(true, Ordering::SeqCst);
                }
                ReadStart::Overflow => inner.notify_overflow(),
                ReadStart::Failed(detail) => {
                    if !inner.stop_flag.load(Ordering::SeqCst) {
                        inner.report_error(&format!("监听目录失败：{}（{detail}）", inner.root));
                    }
                    return;
                }
            }
        }
        let mut wait_handles = events;
        let mut wait_slots = [0usize; 2];
        let mut wait_count = 0;
        for index in 0..2 {
            if pending[index] {
                wait_handles[wait_count] = events[index];
                wait_slots[wait_count] = index;
                wait_count += 1;
            }
        }
        if wait_count == 0 {
            // 两个槽位都立即返回溢出（没有在途读）：让出时间片后重试，避免忙等。
            thread::yield_now();
            continue;
        }
        {
            let mut state = lock(&inner.state);
            state.armed = true;
        }
        // SAFETY: 事件句柄在监听线程收尾前有效；200ms 超时只轮询停止标志。
        let wait = unsafe { WaitForMultipleObjects(&wait_handles[..wait_count], false, 200) };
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
        let signaled = wait.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        if signaled >= wait_count {
            if !inner.stop_flag.load(Ordering::SeqCst) {
                inner.report_error(&format!(
                    "监听目录失败：{}（等待目录变化事件失败：{}）",
                    inner.root,
                    WinError::last()
                ));
            }
            return;
        }
        let slot_index = wait_slots[signaled];
        let slot = io.slot(slot_index);
        let mut transferred: u32 = 0;
        // SAFETY: 事件已置位表明本次 overlapped 读完成；读取结果不阻塞。
        let result =
            unsafe { GetOverlappedResult(handle, slot.overlapped_ptr(), &mut transferred, false) };
        pending[slot_index] = false;
        read_pending[slot_index].store(false, Ordering::SeqCst);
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
        // 先复制出完成数据，再立刻在同一个槽位补发下一次读取（另一槽位的读取仍在途，
        // 因此处理复制数据期间不会出现没有挂起读取的空档），最后解析并回调。
        let data = slot.copy_bytes(count);
        let mut reissue_error: Option<String> = None;
        match issue_read(handle, slot, buffer_len) {
            ReadStart::Pending => {
                pending[slot_index] = true;
                read_pending[slot_index].store(true, Ordering::SeqCst);
            }
            ReadStart::Overflow => inner.notify_overflow(),
            ReadStart::Failed(detail) => reissue_error = Some(detail),
        }
        dispatch_changes(inner, &data);
        if let Some(detail) = reissue_error {
            if !inner.stop_flag.load(Ordering::SeqCst) {
                inner.report_error(&format!("监听目录失败：{}（{detail}）", inner.root));
            }
            return;
        }
    }
}

/// 解析一批变化并逐个回调：改名事件配对后仍按旧名、新名各回调一次，
/// 保持目录级重扫行为（两个父目录都会重扫）。
fn dispatch_changes(inner: &WatcherInner, data: &[u8]) {
    for event in parse_events(data) {
        match event {
            ChangeEvent::Renamed { from, to } => {
                notify_relative(inner, &from);
                notify_relative(inner, &to);
            }
            ChangeEvent::Added(path) | ChangeEvent::Removed(path) | ChangeEvent::Modified(path) => {
                notify_relative(inner, &path)
            }
            ChangeEvent::Other { path, .. } => notify_relative(inner, &path),
        }
    }
}

fn notify_relative(inner: &WatcherInner, relative: &str) {
    if relative.is_empty() {
        return;
    }
    let absolute = resolve_change_path(&inner.root, relative);
    if let Some(is_excluded) = &inner.is_excluded
        && is_excluded(&absolute)
    {
        return;
    }
    inner.notify_change(relative);
}

fn error_code_text(code: Option<u32>, err: &windows::core::Error) -> String {
    match code {
        Some(code) => code.to_string(),
        None => WinError::from_core(err).to_string(),
    }
}

fn finalize_resources(inner: &WatcherInner, read_pending: [bool; 2]) {
    let _ = reclaim_abandoned();
    let held = {
        let mut state = lock(&inner.state);
        state.resources.take()
    };
    let Some(resources) = held else {
        return;
    };
    let handle = HANDLE(resources.dir_handle.raw() as *mut c_void);
    let events = [
        HANDLE(resources.events[0].raw() as *mut c_void),
        HANDLE(resources.events[1].raw() as *mut c_void),
    ];
    for index in 0..2 {
        let overlapped = resources.io.slot(index).overlapped_ptr();
        // SAFETY: 资源刚从 state 取出，监听线程独占所有权；句柄与 OVERLAPPED 有效。
        let _ = unsafe { CancelIoEx(handle, Some(overlapped)) };
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut completed = true;
    for index in 0..2 {
        if !read_pending[index] {
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait_ms = u32::try_from(remaining.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: events[index] 有效且尚未关闭；等待取消完成，确认内核不再写内存。
        let signaled = unsafe { WaitForSingleObject(events[index], wait_ms) } == WAIT_OBJECT_0;
        if !signaled {
            completed = false;
        }
    }
    if completed {
        drop(resources);
    } else {
        let Resources {
            dir_handle,
            events: held_events,
            io,
        } = resources;
        let dir_raw = dir_handle.into_raw();
        let event_raw = held_events.map(|event| event.into_raw());
        let mut list = lock(&ABANDONED_RESOURCES);
        list.push(AbandonedResources {
            dir_handle: dir_raw,
            events: event_raw,
            pending: read_pending,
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
