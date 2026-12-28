//! 自建索引服务：扫描、watcher、维护线程的协调（index-service lane 实现）。
//!
//! 契约见 `docs/rust-design.md` §5「Pass 2 契约」；语义对照 `oml/index_service.py`。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::config::BuiltinConfig;
use crate::filesearch::FileHit;
use crate::indexer::{FileIndex, MaintOp, ScanProgress, ScanProgressCallback, default_roots};
use crate::watcher::{
    ChangeBatch, ChangeCallback, ChangeCoalescer, DirectoryWatcher, ErrorCallback,
    MAX_ABANDONED_RESOURCES, OverflowCallback, PathPredicate, abandoned_count, reclaim_abandoned,
};

pub const FULL_SCAN_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const MAINTENANCE_BATCH: usize = 1000;
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
pub const MAX_MAINTENANCE_RETRIES: usize = 3;
pub const WATCH_RESTART_BACKOFF: Duration = Duration::from_secs(10);
/// 同一目录两次成功重扫之间的最小间隔（`process_changes` 中的目录重扫限频）。
pub const MIN_RESCAN_INTERVAL: Duration = Duration::from_secs(5);
/// 「上次成功重扫时间」表超过该大小时清理其中已过期的条目。
const MAX_TRACKED_RESCAN_DIRS: usize = 4096;

/// 目录监听读缓冲区大小：1 MiB，降低输出风暴期间的溢出与整根重扫频率。
const WATCH_BUFFER_SIZE: usize = 1024 * 1024;
/// Python `ChangeCoalescer` 默认最大待处理项数。
const COALESCE_MAX_PENDING: usize = 50_000;
const WATCHER_STOP_TIMEOUT: Duration = Duration::from_secs(1);
const MAINTENANCE_JOIN_TIMEOUT: Duration = Duration::from_secs(3);
/// 全量扫描前等待存活监听武装的上限；超过后照常扫描。
const WATCH_ARM_GRACE: Duration = Duration::from_secs(5);
/// 批量维护连续失败多少次后放弃本批并安排一次全量扫描补齐。
const MAX_CONSECUTIVE_BATCH_FAILURES: u32 = 3;
/// 全量扫描启动失败后，再次尝试启动前的退避时间。
const SCAN_START_RETRY_BACKOFF: Duration = Duration::from_secs(10);
/// 全量扫描启动失败日志的节流间隔：第 1 次失败和之后每第 6 次失败各写一条。
const SCAN_START_FAILURE_LOG_EVERY: u32 = 6;

/// 扫描请求连续得不到满足时，重试退避逐次翻倍的上限（10 秒起翻 6 次 = 640 秒，封顶 10 分钟）。
const SCAN_RETRY_BACKOFF_MAX: Duration = Duration::from_secs(600);
const SCAN_WAIT_TIMEOUT: Duration = Duration::from_secs(1);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// `watcher_failed_roots` 列表上限。
const MAX_WATCHER_FAILED_ROOTS: usize = 32;
/// 停止（停用 / 重配 / 关闭）时冲刷合并队列的预算。
const STOP_FLUSH_BUDGET: Duration = Duration::from_secs(1);
/// 状态文件的最小写入间隔：维护线程用脏标记合并写入，至多每秒一次。
const STATUS_WRITE_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// 在途打开被停止/重配操作作废时返回的错误。
const OPEN_INVALIDATED: &str = "配置已变化，本次打开作废";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceStatus {
    pub entries: i64,
    pub dirs: i64,
    pub files: i64,
    pub scanning: bool,
    pub watching: bool,
    pub active: bool,
    pub last_scan_iso: Option<String>,
    pub errors: i64,
    /// 目录监听已降级（被弃资源达到上限，不再自动重启监听），需重启应用恢复。
    pub watch_degraded: bool,
    /// 当前启动失败的监听根目录（有上限，按首次失败时间先后排序）。
    pub watcher_failed_roots: Vec<String>,
    /// 最近一次完整扫描（全量 / 重建 / 强制补偿）的结果摘要。
    pub last_scan: Option<ScanSummary>,
}

/// 一次完整扫描（全量 / 重建 / 强制补偿）结束时的结果摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanSummary {
    /// 完成时间（本地时间，ISO 8601，秒精度）。
    pub finished_iso: String,
    /// 是否为用户在设置窗口发起的重建。
    pub rebuild: bool,
    /// 是否正常完成（未被取消、未因索引关闭而中止）；有个别目录读不到仍算完成。
    pub ok: bool,
    /// 本次扫描记录的错误数（无法读取的目录数等）。
    pub errors: i64,
    /// 最近一条错误的简短描述，供设置窗口展示。
    pub last_error: Option<String>,
}

/// 扫描结束回调：在扫描线程上调用，不得阻塞。
pub type ScanFinishedHook = Arc<dyn Fn(ScanSummary) + Send + Sync>;

/// 常驻实例写入数据目录的状态文件名，供 `oml.exe status` 读取实时索引状态。
pub const STATUS_FILENAME: &str = "index-status.json";

impl ServiceStatus {
    /// 状态文件路径：`<数据目录>/index-status.json`。
    pub fn status_file_path(data_dir: &Path) -> PathBuf {
        data_dir.join(STATUS_FILENAME)
    }

    /// 序列化为状态文件使用的 JSON（手工拼装，不引入 `serde` 派生）。
    pub fn to_json(&self) -> String {
        serde_json::to_string(&serde_json::json!({
            "entries": self.entries,
            "dirs": self.dirs,
            "files": self.files,
            "scanning": self.scanning,
            "watching": self.watching,
            "active": self.active,
            "last_scan_iso": self.last_scan_iso,
            "errors": self.errors,
            "watch_degraded": self.watch_degraded,
            "watcher_failed_roots": self.watcher_failed_roots,
            "last_scan": self.last_scan.as_ref().map(|summary| serde_json::json!({
                "finished_iso": summary.finished_iso,
                "rebuild": summary.rebuild,
                "ok": summary.ok,
                "errors": summary.errors,
                "last_error": summary.last_error,
            })),
        }))
        .unwrap_or_else(|error| format!("{{\"error\":\"{error}\"}}"))
    }

    /// 从状态文件内容还原：基础字段缺失、或任一存在的字段类型不符时返回 `None`；
    /// `watch_degraded`、`watcher_failed_roots`、`last_scan` 缺省时取默认值。
    pub fn from_json(text: &str) -> Option<ServiceStatus> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let object = value.as_object()?;
        let mut status = ServiceStatus {
            entries: object.get("entries")?.as_i64()?,
            dirs: object.get("dirs")?.as_i64()?,
            files: object.get("files")?.as_i64()?,
            scanning: object.get("scanning")?.as_bool()?,
            watching: object.get("watching")?.as_bool()?,
            active: object.get("active")?.as_bool()?,
            last_scan_iso: match object.get("last_scan_iso") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(text)) => Some(text.clone()),
                Some(_) => return None,
            },
            errors: object.get("errors")?.as_i64()?,
            watch_degraded: object
                .get("watch_degraded")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            watcher_failed_roots: object
                .get("watcher_failed_roots")
                .and_then(serde_json::Value::as_array)
                .map(|roots| {
                    roots
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            last_scan: None,
        };
        match object.get("last_scan") {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::Object(summary)) => {
                status.last_scan = Some(ScanSummary {
                    finished_iso: summary.get("finished_iso")?.as_str()?.to_string(),
                    rebuild: summary.get("rebuild")?.as_bool()?,
                    ok: summary.get("ok")?.as_bool()?,
                    errors: summary.get("errors")?.as_i64()?,
                    last_error: match summary.get("last_error") {
                        None | Some(serde_json::Value::Null) => None,
                        Some(serde_json::Value::String(text)) => Some(text.clone()),
                        Some(_) => return None,
                    },
                });
            }
            Some(_) => return None,
        }
        Some(status)
    }
}

/// 当前打开的索引及其解析后的根目录列表。
struct IndexHandle {
    index: FileIndex,
    roots: Vec<String>,
}

/// 仅供测试：索引句柄的身份令牌，用于模拟被分离的旧维护轮次持有的旧句柄。
#[doc(hidden)]
#[derive(Clone)]
pub struct HandleToken(Arc<IndexHandle>);

/// 强制 / 补偿全量扫描的登记信息（扫描号令牌）。
///
/// 登记时（`start_scan` 紧前）记下基准扫描号 `before`、当时捕获的代次与句柄，
/// 以及一个单调递增的请求序号 `seq`。确认时四条同时成立才清除标志：
/// 代次仍是当前代次、句柄仍是当前句柄、该句柄的扫描已结束、`completed_scan_id() > before`；
/// 二次加锁复核时还要核对当前登记的请求序号仍是同一个 `seq`。
///
/// 为什么 `before` 足以定位「这次启动」：`start_scan` 成功时新扫描号一定大于 `before`
/// （扫描号只在启动时递增，`completed_scan_id` 不会超过已分配的最大扫描号），
/// 所以「这次扫描或取代它的更新扫描」成功完成后 `completed_scan_id > before` 必然成立；
/// 被取消、被取代或出错的扫描不推进 `completed_scan_id`，条件不成立，标志保留并走
/// 启动失败 / 扫描未完成的退避重试。
///
/// 丢弃维护批后的补偿请求把 `before` 定为丢弃时的 `latest_scan_id()`：当时已在跑的扫描
/// （扫描号 ≤ 该值）不可能包含「它枚举之后才发生、又随该批被丢弃」的变化，因此只有丢弃
/// 之后才启动的扫描成功完成才清标志。
///
/// 已知可接受的交错（只出现在 `rebuild`：同一句柄、同一份配置）：旧扫描 S1 在读到 `before`
/// 之后、被 `start_scan` 取消之前成功完成时，`completed_scan_id` 变成 S1 的扫描号（> `before`），
/// 之后新扫描 S2 即使失败，标志也会被当作「请求成立」清掉。此时 S1 与本次请求同句柄同配置、
/// 且在请求登记之后完成，效果等同，故接受。`reconfigure` / 停用后重新启用都会换句柄或代次，
/// 不会出现这类交错。
///
/// 连接已关闭时 `completed_scan_id()` 返回 0，`0 > before` 不成立；句柄同一性检查也会先挡掉
/// 已关闭的旧句柄，因此不会误清当前标志。
#[derive(Clone)]
struct ScanRequest {
    /// 登记时（`start_scan` 紧前）读到的「已完成扫描号」基准（或丢弃时的 `latest_scan_id()`）。
    before: i64,
    /// 登记时调用方捕获的代次。
    generation: u64,
    /// 登记时的索引句柄；确认时要求它仍是当前句柄。
    handle: Arc<IndexHandle>,
    /// 请求序号：每次登记从 `State::scan_request_seq` 取新值，确认时复核请求未被替换。
    seq: u64,
}

struct WatcherEntry {
    root: String,
    watcher: DirectoryWatcher,
    /// 监听启动时间，用于全量扫描前等待武装的 5 秒兜底。
    started_at: Instant,
}

struct State {
    builtin: BuiltinConfig,
    /// 每次 reconfigure / deactivate / shutdown 递增，用于作废在途打开与启动步骤。
    generation: u64,
    started: bool,
    active: bool,
    stopping: bool,
    watch_degraded: bool,
    /// 最近一次完整扫描（全量 / 重建 / 强制补偿）的结果摘要，扫描结束时更新。
    last_scan: Option<ScanSummary>,
    index: Option<Arc<IndexHandle>>,
    /// 生命周期纪元：每次 `ensure_ready` 进入（含启用、重建触发的准备）以及停用、
    /// 重配、关闭时递增；用于作废排队中、已捕获旧纪元的自动停用任务。
    lifecycle_epoch: u64,
    force_full_scan: bool,
    /// 连续失败丢弃批次后，需要在扫描结束后再触发一次全量扫描。
    retry_full_scan_after_discard: bool,
    /// 强制 / 补偿扫描的令牌：登记时（`start_scan` 紧前）读到的「已完成扫描号」基准。
    ///
    /// 四条同时成立才清除强制/补偿标志：登记代次仍是当前代次、登记句柄仍是当前句柄、
    /// 该句柄的扫描已结束、`completed_scan_id()` 越过基准。被取消、被取代或出错的扫描
    /// 不推进扫描号，标志保留；不用时间字符串，避免「同一秒内完成」时标志滞留。
    full_scan_request: Option<ScanRequest>,
    /// 扫描请求序号：每次登记 `full_scan_request` 取一个新值，确认时复核请求未被替换。
    scan_request_seq: u64,
    /// 全量扫描启动失败 / 扫描没跑完后的退避截止时间；退避期内不再尝试启动。
    scan_start_retry_at: Option<Instant>,
    /// 全量扫描启动失败 / 扫描没跑完后的退避时长；默认 `SCAN_START_RETRY_BACKOFF`，测试可注入。
    scan_start_retry_backoff: Duration,
    /// 连续启动全量扫描失败次数；成功启动后清零，用于节流失败日志。
    scan_start_failures: u32,
    /// 扫描请求连续得不到满足的次数（启动失败、扫描没跑完都算），成功完成一次才清零。
    /// 退避时长随它翻倍：索引库持续出错时不会固定每 10 秒扫一遍盘。
    scan_retry_streak: u32,
    watch_errors: i64,
    maintenance_errors: i64,
    /// 服务层调用 `FileIndex::run_maintenance` 的次数（仅供测试统计批提交）。
    maintenance_batches: u64,
    /// 批量维护连续失败次数；成功一次或丢弃后清零。
    consecutive_batch_failures: u32,
    /// 全量扫描进行中暂缓的路径重扫：元素为（代次，路径），扫描结束后只处理当前代次的项。
    pending_post_scan_rescans: Vec<(u64, String)>,
    /// 测试注入：接下来多少次批量维护直接失败；0 表示真实执行。
    batch_maintenance_failures: usize,
    retry_counts: HashMap<String, usize>,
    /// 配置根目录整树重扫的失败计数，与普通目录重试分开，避免普通目录成功重扫清零它。
    root_retry_counts: HashMap<String, usize>,
    /// 各目录上一次成功重扫完成的时间，键为 `retry_key(path)`。
    last_rescan_success: HashMap<String, Instant>,
    /// 因限频被跳过的目录：键为 `retry_key(path)`，值为（原始路径，到期时间）。
    deferred_rescans: HashMap<String, (String, Instant)>,
    /// 实际生效的最小重扫间隔；默认 `MIN_RESCAN_INTERVAL`，测试可注入。
    min_rescan_interval: Duration,
    /// 目录监听读缓冲区大小；默认 `WATCH_BUFFER_SIZE`，测试可注入。
    watch_buffer_size: usize,
    /// 测试注入：接下来还要失败的根目录重扫次数；0 表示按真实路径执行。
    root_rescan_failures: usize,
    /// 根目录重扫尝试次数（仅供测试统计重试次数）。
    root_rescan_attempts: u64,
    /// 根目录重扫失败后重新入队的次数（仅供测试确认入队确实发生）。
    root_retry_requeues: u64,
    watch_restart_times: HashMap<String, Instant>,
    watchers: Vec<WatcherEntry>,
    /// 当前启动失败的监听根目录（按首次失败时间排序，最多 [`MAX_WATCHER_FAILED_ROOTS`] 条）。
    watcher_failed_roots: Vec<String>,
    /// 已为哪次连续失败写过日志的根目录键（恢复成功后移除，同一路径连续失败只记一次日志）。
    watcher_fail_logged: HashSet<String>,
    /// 监听重启退避时长；默认 [`WATCH_RESTART_BACKOFF`]，测试可注入。
    watch_restart_backoff: Duration,
    /// 状态文件脏标记：状态有意义变化后由维护线程合并写入。
    status_dirty: bool,
    /// 上次写入状态文件的时间，把写入频率限制在至多每秒一次。
    last_status_write: Option<Instant>,
    /// 服务层成功启动完整扫描的次数（仅供测试统计退避期内是否重试）。
    scan_start_count: u64,
    /// 因退避未到期而跳过扫描启动的次数（仅供测试确认退避确实拦下过尝试）。
    scan_backoff_blocked: u64,
    /// 维护路径成功执行的目录重扫次数（仅供测试精确断言延后重扫是否执行）。
    rescan_count: u64,
    coalescer: Option<Arc<ChangeCoalescer>>,
    maintenance_thread: Option<JoinHandle<()>>,
    maintenance_stop: Option<Arc<MaintenanceToken>>,
    /// 测试接缝：停用标记完成之后、真正停止运行时调用，用于把一次停用拉长。
    deactivate_test_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 测试接缝：`activate` 进入时、获取生命周期锁之前调用，用于确认启用线程已到达并等待锁。
    activate_entered_test_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 测试接缝：维护线程取走变更批之后、处理之前调用，用于确定性地模拟取批后换代或线程被分离。
    maintenance_batch_taken_test_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 测试接缝：扫描最终回调确认扫描号之后、复核代次之前调用，用于确定性地拉长旧代次回调。
    scan_finished_test_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 测试接缝：`search` 返回结果之后、返回给调用方之前调用，用于模拟搜索期间服务被停用。
    search_after_test_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 完整扫描结束回调（应用层据此通知设置窗口刷新），由 [`IndexService::set_scan_finished_hook`] 设置。
    scan_finished_hook: Option<ScanFinishedHook>,
    /// 测试注入：全量扫描最大年龄；`None` 使用 [`FULL_SCAN_MAX_AGE`]。
    full_scan_max_age_for_test: Option<Duration>,
}

struct Inner {
    data_dir: PathBuf,
    /// 串行化生命周期操作（启用 / 停用 / 重配 / 重建 / 关闭）。锁序：最外层，先于
    /// `open_lock` / `watchers_op` / `scan_op` / 状态锁 / 合并器；维护、扫描、监听线程不获取它。
    lifecycle_op: Mutex<()>,
    /// 串行化打开索引（磁盘 IO 不在状态锁内进行）。
    open_lock: Mutex<()>,
    /// 串行化 watcher 对账，避免 ensure/rebuild/stop 互相覆盖监听列表。
    watchers_op: Mutex<()>,
    /// 串行化全量扫描启动。
    scan_op: Mutex<()>,
    state: Mutex<State>,
}

impl Inner {
    fn lock_state(&self) -> MutexGuard<'_, State> {
        lock_mutex(&self.state)
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 一轮维护轮次开头捕获的上下文：句柄、代次与合并器。整轮只用这三个值，不再重新读当前状态。
struct Round {
    handle: Arc<IndexHandle>,
    generation: u64,
    /// 轮次开头捕获的合并器；`None` 表示当时监听还没建立（本 tick 只负责启动监听）。
    coalescer: Option<Arc<ChangeCoalescer>>,
}

impl Round {
    /// 本轮是否仍对应当前代次 / 当前句柄 / 当前合并器（调用方必须持有状态锁）。
    fn is_live(&self, state: &State) -> bool {
        let Some(coalescer) = &self.coalescer else {
            return false;
        };
        !state.stopping
            && state.active
            && state.generation == self.generation
            && state
                .index
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &self.handle))
            && state
                .coalescer
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, coalescer))
    }

    fn is_live_now(&self, inner: &Arc<Inner>) -> bool {
        self.is_live(&inner.lock_state())
    }
}

/// 扫描请求连续第 `streak` 次得不到满足时的重试退避：基数逐次翻倍，封顶 [`SCAN_RETRY_BACKOFF_MAX`]。
/// `streak` 为 0 时按 1 计。
fn scan_retry_backoff(base: Duration, streak: u32) -> Duration {
    let doublings = streak.max(1).saturating_sub(1).min(16);
    base.checked_mul(1_u32 << doublings)
        .unwrap_or(SCAN_RETRY_BACKOFF_MAX)
        .min(SCAN_RETRY_BACKOFF_MAX)
}

/// 取一个新扫描请求序号；调用方必须持有状态锁。
fn next_scan_request_seq(state: &mut State) -> u64 {
    state.scan_request_seq = state.scan_request_seq.wrapping_add(1);
    state.scan_request_seq
}

/// 维护线程的关闭/完成信号（替代 Python `threading.Event` + `join(timeout)`）。
struct MaintenanceState {
    stop: bool,
    finished: bool,
}

struct MaintenanceToken {
    state: Mutex<MaintenanceState>,
    cv: Condvar,
}

impl MaintenanceToken {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MaintenanceState {
                stop: false,
                finished: false,
            }),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, MaintenanceState> {
        lock_mutex(&self.state)
    }

    fn notify_stop(&self) {
        let mut state = self.lock();
        state.stop = true;
        self.cv.notify_all();
    }

    fn is_stopped(&self) -> bool {
        self.lock().stop
    }

    /// 最多等待 `timeout`；被要求停止时立即返回 `true`。
    fn wait_interval(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.stop {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }

    fn finish(&self) {
        let mut state = self.lock();
        state.finished = true;
        self.cv.notify_all();
    }

    fn wait_finished(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.finished {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }
}

struct FinishOnDrop(Arc<MaintenanceToken>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// 内部 Arc，所有方法取 `&self`，可跨线程共享。
pub struct IndexService {
    inner: Arc<Inner>,
}

impl fmt::Debug for IndexService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexService")
            .field("data_dir", &self.inner.data_dir)
            .finish()
    }
}

fn deactivate_locked(state: &mut State) {
    state.lifecycle_epoch = state.lifecycle_epoch.wrapping_add(1);
    state.generation = state.generation.wrapping_add(1);
    state.stopping = true;
    state.active = false;
    // 停用期间监听停止，此间的变化无人记录：在索引里持久化「需要补扫」标记（失败只记日志），
    // 下次启用打开索引时做一次剪枝扫描补上，不再强制全量扫描。
    state.force_full_scan = false;
    mark_scan_requested_locked(state);
    state.retry_full_scan_after_discard = false;
    state.full_scan_request = None;
    state.scan_start_retry_at = None;
    state.scan_start_failures = 0;
    state.scan_retry_streak = 0;
    // 停用后监听降级状态复位；重新启用时按当时的被弃资源数重新判定。
    state.watch_degraded = false;
    // 重新启用时会做剪枝补扫，限频、重试与延后状态不再需要。
    state.retry_counts.clear();
    state.root_retry_counts.clear();
    state.last_rescan_success.clear();
    state.deferred_rescans.clear();
    state.pending_post_scan_rescans.clear();
    state.consecutive_batch_failures = 0;
}

/// 丢弃补偿：已出队但可能未落库的变更批统一补写「待补扫」标记，下次启动补一次剪枝扫描。
/// 优先写到当前索引；当前索引已关闭 / 置空时退回调用方持有的旧索引。调用方可持有状态锁。
fn compensate_discarded_batch_locked(state: &State, fallback: Option<&FileIndex>, reason: &str) {
    if state.index.is_some() {
        mark_scan_requested_locked(state);
        return;
    }
    if let Some(index) = fallback
        && let Err(err) = index.set_scan_requested(true)
    {
        crate::logging::warn(&format!("写入待补扫标记失败（{reason}）：{err}"));
    }
}

/// 在索引里持久化「需要补扫」标记；失败只记日志。调用方可持有状态锁。
fn mark_scan_requested_locked(state: &State) {
    if let Some(handle) = &state.index
        && let Err(err) = handle.index.set_scan_requested(true)
    {
        crate::logging::warn(&format!("写入待补扫标记失败：{err}"));
    }
}

impl IndexService {
    pub fn new(builtin: &BuiltinConfig, data_dir: &Path) -> IndexService {
        let normalized = normalize_builtin(builtin);
        let data_text = data_dir.to_string_lossy();
        let data_dir = PathBuf::from(expand_path(&data_text));
        let state = State {
            builtin: normalized,
            generation: 0,
            started: false,
            active: false,
            stopping: false,
            watch_degraded: false,
            last_scan: None,
            index: None,
            lifecycle_epoch: 0,
            force_full_scan: false,
            retry_full_scan_after_discard: false,
            full_scan_request: None,
            scan_request_seq: 0,
            scan_start_retry_at: None,
            scan_start_retry_backoff: SCAN_START_RETRY_BACKOFF,
            scan_start_failures: 0,
            scan_retry_streak: 0,
            watch_errors: 0,
            maintenance_errors: 0,
            maintenance_batches: 0,
            consecutive_batch_failures: 0,
            pending_post_scan_rescans: Vec::new(),
            batch_maintenance_failures: 0,
            retry_counts: HashMap::new(),
            root_retry_counts: HashMap::new(),
            last_rescan_success: HashMap::new(),
            deferred_rescans: HashMap::new(),
            min_rescan_interval: MIN_RESCAN_INTERVAL,
            watch_buffer_size: WATCH_BUFFER_SIZE,
            root_rescan_failures: 0,
            root_rescan_attempts: 0,
            root_retry_requeues: 0,
            watch_restart_times: HashMap::new(),
            watchers: Vec::new(),
            watcher_failed_roots: Vec::new(),
            watcher_fail_logged: HashSet::new(),
            watch_restart_backoff: WATCH_RESTART_BACKOFF,
            status_dirty: false,
            last_status_write: None,
            scan_start_count: 0,
            scan_backoff_blocked: 0,
            rescan_count: 0,
            coalescer: None,
            maintenance_thread: None,
            maintenance_stop: None,
            deactivate_test_hook: None,
            activate_entered_test_hook: None,
            maintenance_batch_taken_test_hook: None,
            scan_finished_test_hook: None,
            search_after_test_hook: None,
            scan_finished_hook: None,
            full_scan_max_age_for_test: None,
        };
        IndexService {
            inner: Arc::new(Inner {
                data_dir,
                lifecycle_op: Mutex::new(()),
                open_lock: Mutex::new(()),
                watchers_op: Mutex::new(()),
                scan_op: Mutex::new(()),
                state: Mutex::new(state),
            }),
        }
    }

    pub fn start(&self) -> Result<(), String> {
        self.ensure_open().map(|_| ())
    }

    /// 测试注入：调整同一目录的最小重扫间隔，默认 `MIN_RESCAN_INTERVAL`。
    ///
    /// 只在 `start()` 之前（索引尚未打开时）调用有效；`start()` 之后再调用返回 `Err`。
    #[doc(hidden)]
    pub fn set_min_rescan_interval(&self, interval: Duration) -> Result<(), String> {
        let mut state = self.inner.lock_state();
        if state.started {
            return Err("索引服务已启动，不能修改最小重扫间隔".to_string());
        }
        state.min_rescan_interval = interval;
        Ok(())
    }

    /// 测试注入：调整目录监听的读缓冲区大小，默认 `WATCH_BUFFER_SIZE`。
    ///
    /// 只在 `start()` 之前（索引尚未打开时）调用有效；`start()` 之后再调用返回 `Err`。
    #[doc(hidden)]
    pub fn set_watch_buffer_size(&self, size: usize) -> Result<(), String> {
        let mut state = self.inner.lock_state();
        if state.started {
            return Err("索引服务已启动，不能修改监听缓冲区大小".to_string());
        }
        state.watch_buffer_size = size;
        Ok(())
    }

    /// 仅供测试统计服务层发出的批量维护调用次数。
    #[doc(hidden)]
    pub fn maintenance_batches(&self) -> u64 {
        self.inner.lock_state().maintenance_batches
    }

    /// 仅供测试统计维护路径成功执行的目录重扫次数。
    #[doc(hidden)]
    pub fn rescan_count_for_test(&self) -> u64 {
        self.inner.lock_state().rescan_count
    }

    /// 仅供测试读取当前索引句柄的待补扫标记（无索引时为 `false`）。
    #[doc(hidden)]
    pub fn scan_requested_for_test(&self) -> bool {
        let handle = self.inner.lock_state().index.clone();
        handle.is_some_and(|handle| handle.index.scan_requested())
    }

    /// 仅供测试统计服务层成功启动完整扫描的次数。
    #[doc(hidden)]
    pub fn scan_start_count(&self) -> u64 {
        self.inner.lock_state().scan_start_count
    }

    /// 仅供测试统计因退避未到期而跳过扫描启动的次数。
    #[doc(hidden)]
    pub fn scan_backoff_blocked(&self) -> u64 {
        self.inner.lock_state().scan_backoff_blocked
    }

    /// 测试注入：监听重启退避时长（默认 `WATCH_RESTART_BACKOFF`）。
    #[doc(hidden)]
    pub fn set_watch_restart_backoff_for_test(&self, backoff: Duration) {
        self.inner.lock_state().watch_restart_backoff = backoff;
    }

    /// 仅供测试统计当前已武装的监听数量。
    #[doc(hidden)]
    pub fn armed_watcher_count(&self) -> usize {
        let state = self.inner.lock_state();
        state
            .watchers
            .iter()
            .filter(|entry| entry.watcher.is_alive() && entry.watcher.is_armed())
            .count()
    }

    /// 仅供测试注入根目录重扫失败次数。
    #[doc(hidden)]
    pub fn set_root_rescan_failures_for_test(&self, failures: usize) {
        self.inner.lock_state().root_rescan_failures = failures;
    }

    /// 仅供测试统计根目录重扫尝试次数。
    #[doc(hidden)]
    pub fn root_rescan_attempts(&self) -> u64 {
        self.inner.lock_state().root_rescan_attempts
    }

    /// 仅供测试统计根目录重扫失败后重新入队的次数。
    #[doc(hidden)]
    pub fn root_retry_requeues(&self) -> u64 {
        self.inner.lock_state().root_retry_requeues
    }

    /// 测试接缝：`search` 返回结果之后、返回给调用方之前调用。
    #[doc(hidden)]
    pub fn set_search_after_test_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.inner.lock_state().search_after_test_hook = hook;
    }

    /// 测试接缝：扫描最终回调确认扫描号之后、复核代次之前调用。
    #[doc(hidden)]
    pub fn set_scan_finished_test_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.inner.lock_state().scan_finished_test_hook = hook;
    }

    /// 测试接缝：维护线程取走变更批之后、处理之前调用。
    #[doc(hidden)]
    pub fn set_maintenance_batch_taken_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.inner.lock_state().maintenance_batch_taken_test_hook = hook;
    }

    /// 测试注入：接下来多少次批量维护直接失败。
    #[doc(hidden)]
    pub fn set_batch_maintenance_failures_for_test(&self, failures: usize) {
        self.inner.lock_state().batch_maintenance_failures = failures;
    }

    /// 仅供测试读取批量维护连续失败计数。
    #[doc(hidden)]
    pub fn consecutive_batch_failures(&self) -> u32 {
        self.inner.lock_state().consecutive_batch_failures
    }

    /// 仅供测试读取等待扫描结束后重扫的路径（只返回当前代次的项）。
    #[doc(hidden)]
    pub fn pending_post_scan_rescans(&self) -> Vec<String> {
        let state = self.inner.lock_state();
        let generation = state.generation;
        state
            .pending_post_scan_rescans
            .iter()
            .filter(|(queued, _)| *queued == generation)
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// 仅供测试：按指定代次调用扫描结束后重扫的入队路径，用于验证代次过滤。
    #[doc(hidden)]
    pub fn requeue_post_scan_rescan_for_test(&self, generation: u64, path: &str) {
        queue_pending_post_scan_rescan(&self.inner, generation, path);
    }

    /// 仅供测试：直接向合并器注入一次指定根的缓冲区溢出事件，
    /// 走与真实监听溢出相同的服务层处理路径，避免依赖真实缓冲区调度时序。
    #[doc(hidden)]
    pub fn inject_overflow_for_test(&self, root: &str) -> Result<(), String> {
        let coalescer = self.inner.lock_state().coalescer.clone();
        let coalescer = coalescer.ok_or_else(|| "合并器尚未启动，不能注入溢出事件".to_string())?;
        coalescer.mark_overflow(root);
        Ok(())
    }

    /// 仅供测试读取某路径当前的重试计数。
    #[doc(hidden)]
    pub fn maintenance_retry_count(&self, path: &str) -> usize {
        let key = retry_key(path);
        self.inner
            .lock_state()
            .retry_counts
            .get(&key)
            .copied()
            .unwrap_or(0)
    }

    /// 仅供测试读取某配置根目录当前的重试计数。
    #[doc(hidden)]
    pub fn root_retry_count(&self, path: &str) -> usize {
        let key = retry_key(path);
        self.inner
            .lock_state()
            .root_retry_counts
            .get(&key)
            .copied()
            .unwrap_or(0)
    }

    /// 仅供测试读取当前代次（停用 / 重配 / 关闭时递增）。
    #[doc(hidden)]
    pub fn generation(&self) -> u64 {
        self.inner.lock_state().generation
    }

    /// 仅供测试：捕获当前索引句柄的身份令牌，模拟被分离的旧维护轮次持有的旧句柄。
    #[doc(hidden)]
    pub fn capture_handle_token(&self) -> Option<HandleToken> {
        self.inner.lock_state().index.clone().map(HandleToken)
    }

    /// 仅供测试：用调用方捕获的句柄令牌与代次驱动一次补扫标志确认，
    /// 与旧维护轮次在 `process_changes` 里走的是同一条路径。
    #[doc(hidden)]
    pub fn reconcile_full_scan_request_for_test(&self, token: &HandleToken, generation: u64) {
        reconcile_full_scan_request(&self.inner, &token.0, generation);
    }

    /// 仅供测试读取当前句柄最近一次**成功完成**的全量扫描号（没有完成过为 0）。
    #[doc(hidden)]
    pub fn completed_scan_id(&self) -> i64 {
        let handle = self.inner.lock_state().index.clone();
        handle.map_or(0, |handle| handle.index.completed_scan_id())
    }

    /// 仅供测试读取是否仍有强制或补偿全量扫描待完成。
    #[doc(hidden)]
    pub fn force_full_scan(&self) -> bool {
        let state = self.inner.lock_state();
        state.force_full_scan || state.full_scan_request.is_some()
    }

    /// 测试注入：全量扫描启动失败 / 扫描没跑完后的退避时长（默认 `SCAN_START_RETRY_BACKOFF`）。
    #[doc(hidden)]
    pub fn set_scan_start_retry_backoff_for_test(&self, backoff: Duration) {
        self.inner.lock_state().scan_start_retry_backoff = backoff;
    }

    /// 测试注入：停用标记完成之后、真正停止运行之前调用的钩子，用于把一次停用拉长。
    #[doc(hidden)]
    pub fn set_deactivate_hook_for_test(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.inner.lock_state().deactivate_test_hook = hook;
    }

    /// 测试注入：`activate` 获取生命周期锁之前调用的钩子，用于确认启用线程已到达。
    #[doc(hidden)]
    pub fn set_activate_entered_hook_for_test(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.inner.lock_state().activate_entered_test_hook = hook;
    }

    /// 设置完整扫描（全量 / 重建 / 强制补偿）结束回调；传 `None` 取消。
    ///
    /// 回调在扫描线程上调用，不得阻塞；停用、重配导致索引关闭时不会回调。
    pub fn set_scan_finished_hook(&self, hook: Option<ScanFinishedHook>) {
        self.inner.lock_state().scan_finished_hook = hook;
    }

    /// 测试注入：全量扫描最大年龄；`None` 恢复默认 [`FULL_SCAN_MAX_AGE`]。
    #[doc(hidden)]
    pub fn set_full_scan_max_age_for_test(&self, max_age: Option<Duration>) {
        self.inner.lock_state().full_scan_max_age_for_test = max_age;
    }

    /// 仅供测试：当前代次合并器里尚未取走的待处理路径数。
    #[doc(hidden)]
    pub fn coalescer_pending_count(&self) -> usize {
        let coalescer = self.inner.lock_state().coalescer.clone();
        coalescer.map_or(0, |coalescer| coalescer.pending_count())
    }

    /// 返回当前生命周期纪元，供后台自动停用线程做比较。
    pub fn lifecycle_epoch(&self) -> u64 {
        self.inner.lock_state().lifecycle_epoch
    }

    /// 仅当纪元未变化时执行停用；返回是否真的停用。持有生命周期锁，期间的 `activate`
    /// 会等停用完整结束后再执行，最终状态以 `activate` 为准。
    pub fn deactivate_if_unchanged(&self, epoch: u64) -> bool {
        let _lifecycle = lock_mutex(&self.inner.lifecycle_op);
        self.deactivate_if_unchanged_impl(epoch)
    }

    fn deactivate_if_unchanged_impl(&self, epoch: u64) -> bool {
        {
            let mut state = self.inner.lock_state();
            if state.lifecycle_epoch != epoch {
                return false;
            }
            deactivate_locked(&mut state);
        }
        self.run_deactivate_hook();
        self.stop_runtime(false, true);
        let mut state = self.inner.lock_state();
        state.stopping = false;
        crate::logging::info("自建索引已停用（Everything 已连续可用）");
        drop(state);
        write_status_file_now(&self.inner);
        true
    }

    pub fn activate(&self) -> Result<(), String> {
        let hook = self.inner.lock_state().activate_entered_test_hook.clone();
        if let Some(hook) = hook {
            hook();
        }
        let _lifecycle = lock_mutex(&self.inner.lifecycle_op);
        self.activate_impl()
    }

    fn activate_impl(&self) -> Result<(), String> {
        {
            let mut state = self.inner.lock_state();
            state.active = true;
            state.lifecycle_epoch = state.lifecycle_epoch.wrapping_add(1);
        }
        let result = self
            .ensure_ready_impl()
            .inspect(|_| crate::logging::info("自建索引已启用"));
        write_status_file_now(&self.inner);
        result
    }

    pub fn deactivate(&self) {
        let _lifecycle = lock_mutex(&self.inner.lifecycle_op);
        self.deactivate_impl();
    }

    fn deactivate_impl(&self) {
        {
            let mut state = self.inner.lock_state();
            deactivate_locked(&mut state);
        }
        self.run_deactivate_hook();
        self.stop_runtime(false, true);
        let mut state = self.inner.lock_state();
        state.stopping = false;
        crate::logging::info("自建索引已停用");
        drop(state);
        write_status_file_now(&self.inner);
    }

    fn run_deactivate_hook(&self) {
        let hook = self.inner.lock_state().deactivate_test_hook.clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn ensure_ready(&self) -> Result<(), String> {
        // 打开阶段不持生命周期锁：在途的打开可能长时间阻塞在磁盘上，必须能被
        // shutdown / deactivate / reconfigure 立即作废（`tests/index_gate_service.rs`
        // 的 B1 门禁要求它们不被在途打开阻塞）。打开成功后再取生命周期锁做后续步骤，
        // 与 activate / deactivate / reconfigure 串行。
        let (handle, generation) = self.ensure_open_stage()?;
        let _lifecycle = lock_mutex(&self.inner.lifecycle_op);
        self.ensure_ready_after_open(handle, generation)
    }

    fn ensure_ready_impl(&self) -> Result<(), String> {
        let (handle, generation) = self.ensure_open_stage()?;
        self.ensure_ready_after_open(handle, generation)
    }

    /// 打开阶段：置 `active`、推进纪元、打开索引（可能长时间阻塞）。调用方负责在
    /// 需要串行的路径上持有生命周期锁；公开的 `ensure_ready` 故意不持锁调用它。
    fn ensure_open_stage(&self) -> Result<(Arc<IndexHandle>, u64), String> {
        let generation = {
            let mut state = self.inner.lock_state();
            if state.stopping {
                return Err(OPEN_INVALIDATED.to_string());
            }
            // 每次进入都推进生命周期纪元：即使索引一直处于 active（auto 模式下
            // 自建索引常驻），也要作废排队中、已捕获旧纪元的自动停用任务。
            state.active = true;
            state.lifecycle_epoch = state.lifecycle_epoch.wrapping_add(1);
            state.generation
        };
        let handle = self.ensure_open_for(generation)?;
        Ok((handle, generation))
    }

    fn ensure_ready_after_open(
        &self,
        handle: Arc<IndexHandle>,
        generation: u64,
    ) -> Result<(), String> {
        // 首次启动必须先启动并武装监听，再决定是否启动全量扫描：
        // 否则扫描完成后到监听建立之间的变更会永久丢失。
        let restart_failures = ensure_watchers(&self.inner, &handle, generation);
        if !restart_failures.is_empty() {
            let coalescer = {
                let state = self.inner.lock_state();
                state.coalescer.clone()
            };
            for (root, err) in restart_failures {
                if handle.index.stats().scanning {
                    queue_pending_post_scan_rescan(&self.inner, generation, &root);
                } else if let Some(coalescer) = &coalescer {
                    handle_root_maintenance_failure_for_generation(
                        &self.inner,
                        generation,
                        coalescer,
                        &root,
                        "监听重启后重扫根目录失败",
                        &err,
                    );
                }
            }
        }
        self.ensure_initial_scan(&handle, generation);
        self.ensure_maintenance(generation)?;
        let state = self.inner.lock_state();
        if state.generation != generation || state.stopping {
            return Err(OPEN_INVALIDATED.to_string());
        }
        Ok(())
    }

    pub fn rebuild(&self) -> Result<(), String> {
        let _lifecycle = lock_mutex(&self.inner.lifecycle_op);
        self.rebuild_impl()
    }

    fn rebuild_impl(&self) -> Result<(), String> {
        {
            let mut state = self.inner.lock_state();
            state.lifecycle_epoch = state.lifecycle_epoch.wrapping_add(1);
        }
        self.ensure_ready_impl()?;
        let (handle, generation) = {
            let state = self.inner.lock_state();
            (state.index.clone(), state.generation)
        };
        let Some(handle) = handle else {
            return Ok(());
        };
        let before = {
            let _scan = lock_mutex(&self.inner.scan_op);
            let valid = {
                let state = self.inner.lock_state();
                state.generation == generation
                    && !state.stopping
                    && state
                        .index
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &handle))
            };
            if !valid {
                return Err(OPEN_INVALIDATED.to_string());
            }
            // 基准必须在 `start_scan` 紧前一行读取（且仍持有 `scan_op`）：扫描号每次启动递增，
            // `completed_scan_id()` 不会超过已分配的最大扫描号，所以本次启动的扫描（或取代它
            // 的更新扫描）成功完成后必然越过该基准；被取消 / 被取代 / 出错的扫描不推进它。
            let before = handle.index.completed_scan_id();
            let scan_id = handle.index.latest_scan_id() + 1;
            let progress = make_scan_progress_callback(
                Arc::clone(&self.inner),
                Arc::clone(&handle),
                generation,
                true,
                scan_id,
            );
            handle
                .index
                .start_scan(true, Some(progress))
                .map_err(|err| err.to_string())?;
            {
                let mut state = self.inner.lock_state();
                state.scan_start_count = state.scan_start_count.saturating_add(1);
                state.status_dirty = true;
            }
            before
        };
        let mut state = self.inner.lock_state();
        if state.generation == generation && !state.stopping {
            // 与启动在同一把状态锁内登记，登记完成前不会有维护轮次看到半成品请求。
            let seq = next_scan_request_seq(&mut state);
            state.full_scan_request = Some(ScanRequest {
                before,
                generation,
                handle: Arc::clone(&handle),
                seq,
            });
            // 重建发起的扫描若被取消 / 失败 / 没跑完，靠这个强制标志让下一轮重新启动扫描。
            state.force_full_scan = true;
            state.scan_start_retry_at = None;
            state.scan_start_failures = 0;
            state.scan_retry_streak = 0;
            state.retry_counts.clear();
            state.root_retry_counts.clear();
            state.last_rescan_success.clear();
            state.deferred_rescans.clear();
        }
        Ok(())
    }

    pub fn reconfigure(&self, builtin: &BuiltinConfig) -> Result<(), String> {
        let _lifecycle = lock_mutex(&self.inner.lifecycle_op);
        self.reconfigure_impl(builtin)
    }

    fn reconfigure_impl(&self, builtin: &BuiltinConfig) -> Result<(), String> {
        let normalized = normalize_builtin(builtin);
        let (was_started, was_active) = {
            let mut state = self.inner.lock_state();
            state.lifecycle_epoch = state.lifecycle_epoch.wrapping_add(1);
            if normalized == state.builtin {
                return Ok(());
            }
            state.generation = state.generation.wrapping_add(1);
            state.builtin = normalized;
            let flags = (state.started, state.active);
            if flags.0 || flags.1 {
                state.stopping = true;
            } else {
                // 未启动 / 未激活时提前返回分支不会走到下面的重置块，这里先清空队列。
                state.pending_post_scan_rescans.clear();
            }
            flags
        };
        if !was_started && !was_active {
            return Ok(());
        }
        self.stop_runtime(true, true);
        {
            let mut state = self.inner.lock_state();
            state.retry_full_scan_after_discard = false;
            state.full_scan_request = None;
            state.scan_start_retry_at = None;
            state.scan_start_failures = 0;
            state.scan_retry_streak = 0;
            state.started = false;
            state.index = None;
            state.stopping = false;
            state.watch_degraded = false;
            state.watcher_failed_roots.clear();
            state.watcher_fail_logged.clear();
            state.status_dirty = true;
            state.retry_counts.clear();
            state.root_retry_counts.clear();
            state.last_rescan_success.clear();
            state.deferred_rescans.clear();
            state.pending_post_scan_rescans.clear();
            state.consecutive_batch_failures = 0;
        }
        self.start()?;
        if was_active {
            self.activate_impl()?;
        }
        Ok(())
    }

    pub fn search(&self, terms: &[String], limit: usize) -> Vec<FileHit> {
        let handle = {
            let state = self.inner.lock_state();
            if !state.active {
                if state.started || state.index.is_some() {
                    return Vec::new();
                }
                None
            } else {
                state.index.clone()
            }
        };
        let handle = match handle {
            Some(handle) => handle,
            None => {
                if let Err(err) = self.ensure_ready() {
                    crate::logging::error(&format!("初始化文件索引失败：{err}"));
                    return Vec::new();
                }
                let state = self.inner.lock_state();
                if !state.active {
                    return Vec::new();
                }
                match state.index.clone() {
                    Some(handle) => handle,
                    None => return Vec::new(),
                }
            }
        };
        {
            let state = self.inner.lock_state();
            if !state.active {
                return Vec::new();
            }
        }
        let results = handle.index.search(terms, limit);
        let hook = self.inner.lock_state().search_after_test_hook.clone();
        if let Some(hook) = hook {
            hook();
        }
        results
    }

    pub fn status(&self) -> ServiceStatus {
        current_status(&self.inner)
    }

    pub fn shutdown(&self) {
        let _lifecycle = lock_mutex(&self.inner.lifecycle_op);
        self.shutdown_impl();
    }

    fn shutdown_impl(&self) {
        {
            let mut state = self.inner.lock_state();
            state.lifecycle_epoch = state.lifecycle_epoch.wrapping_add(1);
            state.generation = state.generation.wrapping_add(1);
            state.stopping = true;
            state.active = false;
            state.started = false;
            state.force_full_scan = false;
            state.retry_full_scan_after_discard = false;
            state.full_scan_request = None;
            state.scan_start_retry_at = None;
            state.scan_start_failures = 0;
            state.scan_retry_streak = 0;
            state.pending_post_scan_rescans.clear();
            state.consecutive_batch_failures = 0;
        }
        self.stop_runtime(true, false);
        {
            let mut state = self.inner.lock_state();
            state.index = None;
            state.watch_errors = 0;
            state.maintenance_errors = 0;
            state.watch_degraded = false;
            state.watcher_failed_roots.clear();
            state.watcher_fail_logged.clear();
            state.status_dirty = false;
            state.last_status_write = None;
            state.retry_counts.clear();
            state.root_retry_counts.clear();
            state.last_rescan_success.clear();
            state.deferred_rescans.clear();
            state.pending_post_scan_rescans.clear();
            state.watch_restart_times.clear();
            state.stopping = false;
        }
        let status_path = ServiceStatus::status_file_path(&self.inner.data_dir);
        if let Err(err) = fs::remove_file(&status_path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            crate::logging::warn(&format!("删除索引状态文件失败：{err}"));
        }
    }

    fn ensure_open(&self) -> Result<Arc<IndexHandle>, String> {
        let generation = {
            let state = self.inner.lock_state();
            state.generation
        };
        self.ensure_open_for(generation)
    }

    fn ensure_open_for(&self, generation: u64) -> Result<Arc<IndexHandle>, String> {
        let _open = lock_mutex(&self.inner.open_lock);
        let builtin = {
            let state = self.inner.lock_state();
            if state.generation != generation || state.stopping {
                return Err(OPEN_INVALIDATED.to_string());
            }
            if let Some(handle) = &state.index {
                return Ok(Arc::clone(handle));
            }
            state.builtin.clone()
        };
        let roots = resolve_roots(&builtin);
        let roots_arg: Option<&[String]> = if builtin.roots.is_empty() {
            None
        } else {
            Some(&builtin.roots)
        };
        let index = FileIndex::open(
            &self.inner.data_dir,
            roots_arg,
            &builtin.exclude_names,
            &builtin.exclude_paths,
        )
        .map_err(|err| {
            let message = err.to_string();
            crate::logging::error(&format!("打开文件索引失败：{message}"));
            message
        })?;
        let handle = Arc::new(IndexHandle { index, roots });
        let mut state = self.inner.lock_state();
        if state.generation != generation || state.stopping {
            drop(state);
            let _ = handle.index.close(Some(CLOSE_TIMEOUT));
            return Err(OPEN_INVALIDATED.to_string());
        }
        if let Some(existing) = &state.index {
            let existing = Arc::clone(existing);
            drop(state);
            let _ = handle.index.close(Some(CLOSE_TIMEOUT));
            return Ok(existing);
        }
        state.index = Some(Arc::clone(&handle));
        state.started = true;
        Ok(handle)
    }

    fn ensure_initial_scan(&self, handle: &Arc<IndexHandle>, generation: u64) {
        ensure_initial_scan_for(&self.inner, handle, generation);
    }

    fn ensure_maintenance(&self, generation: u64) -> Result<(), String> {
        let mut state = self.inner.lock_state();
        if !state.started || state.stopping || state.generation != generation {
            return Ok(());
        }
        if state
            .maintenance_thread
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
            && state.maintenance_stop.is_some()
        {
            return Ok(());
        }
        state.maintenance_thread = None;
        state.maintenance_stop = None;
        let token = MaintenanceToken::new();
        let thread_token = Arc::clone(&token);
        let inner = Arc::clone(&self.inner);
        let spawned = thread::Builder::new()
            .name("oml-index-maintenance".to_string())
            .spawn(move || {
                let _finish = FinishOnDrop(Arc::clone(&thread_token));
                maintenance_loop(inner, thread_token);
            });
        match spawned {
            Ok(handle) => {
                state.maintenance_stop = Some(token);
                state.maintenance_thread = Some(handle);
                Ok(())
            }
            Err(err) => {
                let message = format!("创建索引维护线程失败：{err}");
                crate::logging::error(&message);
                Err(message)
            }
        }
    }

    fn stop_runtime(&self, close_index: bool, mark_scan_requested: bool) {
        // 先停维护线程，再停监听并冲刷待处理变更，最后取消扫描并关闭索引。
        let (maintenance, token, index) = {
            let mut state = self.inner.lock_state();
            state.stopping = true;
            state.watch_restart_times.clear();
            let index = if close_index {
                state.index.take()
            } else {
                state.index.clone()
            };
            (
                state.maintenance_thread.take(),
                state.maintenance_stop.take(),
                index,
            )
        };
        let mut maintenance_lost_batch = false;
        if let Some(token) = &token {
            token.notify_stop();
        }
        if let Some(token) = &token {
            let finished = match maintenance.as_ref() {
                Some(_) => token.wait_finished(MAINTENANCE_JOIN_TIMEOUT),
                None => true,
            };
            match maintenance {
                Some(handle) if finished => {
                    if handle.join().is_err() {
                        maintenance_lost_batch = true;
                        crate::logging::error("索引维护线程异常退出");
                    }
                }
                Some(_) => {
                    maintenance_lost_batch = true;
                    crate::logging::warn("索引维护线程未在 3 秒内退出，已分离");
                }
                None => {}
            }
        }

        let coalescer = {
            let _op = lock_mutex(&self.inner.watchers_op);
            let (watchers, coalescer) = {
                let mut state = self.inner.lock_state();
                state.watch_restart_times.clear();
                (std::mem::take(&mut state.watchers), state.coalescer.take())
            };
            for entry in watchers {
                entry.watcher.stop(WATCHER_STOP_TIMEOUT);
            }
            coalescer
        };
        if let Some(handle) = &index {
            // 停止时把合并队列里待处理的变更在预算内沿维护路径冲刷进索引；
            // 冲刷不完的（超预算、失败、扫描进行中、有溢出）写待补扫标记，下次启动补一次剪枝扫描。
            let flushed = match &coalescer {
                Some(coalescer) => {
                    flush_pending_changes(&self.inner, handle, coalescer, STOP_FLUSH_BUDGET)
                }
                None => true,
            };
            if mark_scan_requested || maintenance_lost_batch || !flushed {
                let state = self.inner.lock_state();
                compensate_discarded_batch_locked(
                    &state,
                    Some(&handle.index),
                    "停止运行时已出队的变更批可能未落库",
                );
            }
        }
        if let Some(handle) = index {
            handle.index.cancel_scan();
            let _ = handle.index.wait_idle(Some(SCAN_WAIT_TIMEOUT));
            if close_index {
                let _ = handle.index.close(Some(CLOSE_TIMEOUT));
            }
        }
    }
}

impl Drop for IndexService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn maintenance_loop(inner: Arc<Inner>, token: Arc<MaintenanceToken>) {
    let mut last_status_json: Option<String> = None;
    while !token.wait_interval(MAINTENANCE_INTERVAL) {
        if token.is_stopped() {
            break;
        }
        reclaim_abandoned();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            process_changes(&inner);
        }));
        if result.is_err() {
            crate::logging::error("索引维护轮次异常");
        }
        let status_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            maybe_write_status_file(&inner, &mut last_status_json);
        }));
        if status_result.is_err() {
            crate::logging::error("写入索引状态文件时异常");
        }
    }
}

fn ensure_initial_scan_for(inner: &Arc<Inner>, handle: &Arc<IndexHandle>, generation: u64) {
    let _scan = lock_mutex(&inner.scan_op);
    let (force, max_age) = {
        let state = inner.lock_state();
        if state.generation != generation
            || state.stopping
            || !state.started
            || !state
                .index
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            return;
        }
        if state
            .scan_start_retry_at
            .is_some_and(|retry_at| Instant::now() < retry_at)
        {
            // 上次启动失败后的退避期未到，本轮不再尝试。
            drop(state);
            let mut state = inner.lock_state();
            if state.generation == generation && !state.stopping {
                state.scan_backoff_blocked = state.scan_backoff_blocked.saturating_add(1);
            }
            return;
        }
        (state.force_full_scan, state.full_scan_max_age_for_test)
    };
    let stats = handle.index.stats();
    let scan_requested = handle.index.scan_requested();
    let too_old = scan_too_old(
        stats.last_scan_iso.as_deref(),
        max_age.unwrap_or(FULL_SCAN_MAX_AGE),
    );
    // 重建 / 强制补偿 / 24 小时刷新做全量枚举；停用期间留下的待补扫标记只做剪枝扫描。
    let rebuild = force || too_old;
    let need_scan = rebuild || scan_requested;
    if !need_scan || stats.scanning {
        // 正在跑的扫描足够新，不排队重扫；需要重扫时等下一轮判断。
        return;
    }
    if !wait_watchers_ready_for_initial_scan(inner, generation) {
        // 有监听线程活着但尚未武装；等待武装或宽限期满后再决定。
        return;
    }
    // 基准必须在 `start_scan` 紧前一行读取（全程持有 `scan_op`）：扫描号每次启动递增，
    // `completed_scan_id()` 不会超过已分配的最大扫描号，因此本次启动的扫描（或取代它的
    // 更新扫描）成功完成后必然越过该基准；被取消 / 被取代 / 出错的扫描不推进它。
    let before = handle.index.completed_scan_id();
    let scan_id = handle.index.latest_scan_id() + 1;
    let progress = make_scan_progress_callback(
        Arc::clone(inner),
        Arc::clone(handle),
        generation,
        rebuild,
        scan_id,
    );
    match handle.index.start_scan(rebuild, Some(progress)) {
        Ok(()) => {
            let reason = if force {
                "需要补齐：配置变更、重新启用或上一批维护失败"
            } else if too_old {
                "上次全量扫描已超过 24 小时"
            } else {
                "存在待补扫标记"
            };
            crate::logging::info(&format!("自建索引开始全量扫描（{reason}）"));
            let mut state = inner.lock_state();
            if state.generation == generation && !state.stopping {
                state.scan_start_count = state.scan_start_count.saturating_add(1);
                state.status_dirty = true;
                // 强制 / 补偿标志保留到扫描真正完成（`completed_scan_id` 越过基准）后再清。
                let seq = next_scan_request_seq(&mut state);
                state.full_scan_request = Some(ScanRequest {
                    before,
                    generation,
                    handle: Arc::clone(handle),
                    seq,
                });
                state.scan_start_retry_at = None;
                state.scan_start_failures = 0;
                state.retry_counts.clear();
                state.root_retry_counts.clear();
                state.last_rescan_success.clear();
                state.deferred_rescans.clear();
            }
        }
        Err(err) => {
            let mut state = inner.lock_state();
            let mut log_failures = None;
            if state.generation == generation && !state.stopping {
                state.force_full_scan = true;
                state.scan_start_failures = state.scan_start_failures.saturating_add(1);
                state.scan_retry_streak = state.scan_retry_streak.saturating_add(1);
                let backoff =
                    scan_retry_backoff(state.scan_start_retry_backoff, state.scan_retry_streak);
                state.scan_start_retry_at = Some(Instant::now() + backoff);
                let failures = state.scan_start_failures;
                if failures == 1 || failures.is_multiple_of(SCAN_START_FAILURE_LOG_EVERY) {
                    log_failures = Some(failures);
                }
            }
            drop(state);
            if let Some(failures) = log_failures {
                crate::logging::warn(&format!("启动全量扫描失败：{err}（连续第 {failures} 次）"));
            }
        }
    }
}

fn queue_pending_post_scan_rescan(inner: &Arc<Inner>, generation: u64, path: &str) {
    let mut state = inner.lock_state();
    // 旧代次、已停用或正在停止时的入队一律丢弃，避免旧维护轮次把旧路径放回去。
    if generation != state.generation || !state.active || state.stopping {
        return;
    }
    push_pending_post_scan_rescan_locked(&mut state, generation, path);
}

/// 按代次写入扫描结束后的重扫队列；调用方必须持有状态锁，且已确认代次仍有效。
fn push_pending_post_scan_rescan_locked(state: &mut State, generation: u64, path: &str) {
    let key = retry_key(path);
    state
        .pending_post_scan_rescans
        .retain(|(queued, _)| *queued == generation);
    if !state
        .pending_post_scan_rescans
        .iter()
        .any(|(_, queued)| retry_key(queued) == key)
    {
        state
            .pending_post_scan_rescans
            .push((generation, path.to_string()));
    }
}

/// 只取走「条目代次 == 本轮代次」的条目；其他代次的条目原样留着。
/// 取之前先在本轮是否仍存活的同一把状态锁内复核；不存活则什么都不取。
fn take_pending_post_scan_rescans(inner: &Arc<Inner>, round: &Round) -> Vec<(u64, String)> {
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return Vec::new();
    }
    let generation = round.generation;
    let mut taken = Vec::new();
    state.pending_post_scan_rescans.retain(|(queued, path)| {
        if *queued == generation {
            taken.push((*queued, path.clone()));
            false
        } else {
            true
        }
    });
    taken
}

fn process_pending_post_scan_rescans(inner: &Arc<Inner>, round: &Round) {
    let handle = &round.handle;
    let coalescer = round
        .coalescer
        .as_ref()
        .expect("调用方已确认本轮持有合并器");
    let pending = take_pending_post_scan_rescans(inner, round);
    let mut queued_back = Vec::new();
    let mut pending_iter = pending.into_iter();
    while let Some((generation, path)) = pending_iter.next() {
        // 逐项处理前先确认本轮仍对应当前代次 / 句柄 / 合并器。
        if !round.is_live_now(inner) {
            // 已换代：尚未处理的条目原样放回；不再继续消费。
            queued_back.push((generation, path));
            queued_back.extend(pending_iter);
            break;
        }
        if handle.index.stats().scanning {
            queued_back.push((generation, path));
            continue;
        }
        let is_root = is_configured_root(handle, &path);
        let result = if is_root {
            rescan_root_once(inner, handle, round.generation, &path).map(|_| ())
        } else {
            handle
                .index
                .rescan_tree(&path)
                .map(|_| ())
                .map_err(|err| err.to_string())
        };
        match result {
            Ok(()) => {
                if is_root {
                    clear_root_retry_for_round(inner, round, &path);
                } else {
                    clear_retry_for_round(inner, round, &path);
                }
            }
            Err(err) => {
                if handle.index.stats().scanning {
                    queued_back.push((generation, path));
                } else if is_root {
                    handle_root_maintenance_failure_for_round(
                        inner,
                        round,
                        coalescer,
                        &path,
                        "扫描结束后重扫根目录失败",
                        &err,
                    );
                } else {
                    handle_maintenance_failure_for_round(inner, round, coalescer, &path);
                }
            }
        }
    }
    if !queued_back.is_empty() {
        let mut state = inner.lock_state();
        // 只在本轮仍存活时放回；否则这些条目属于旧代次，已无人认领，直接丢弃。
        if round.is_live(&state) {
            for (generation, path) in queued_back {
                push_pending_post_scan_rescan_locked(&mut state, generation, &path);
            }
        }
    }
}

/// 强制 / 补偿扫描的完成确认：四条同时成立才清除 `force_full_scan`、
/// `retry_full_scan_after_discard` 与 `full_scan_request`——
/// ① 调用方捕获的代次仍是当前代次；② 调用方持有的句柄仍是当前句柄；
/// ③ 该句柄的扫描已结束（`stats().scanning == false`）；
/// ④ 该句柄 `completed_scan_id()` 越过登记基准 `before`。
///
/// 前三条规定「看的是哪一次扫描」：被分离的旧维护轮次带着旧句柄 / 旧代次进入时直接返回，
/// 不会读到（更不会误清）新句柄的登记。第四条区分「成功完成」与「取消 / 被取代 / 出错」：
/// 后三者不推进扫描号，标志保留；第一次看到「扫描已结束但没成功完成」时按退避时长
/// （默认 `SCAN_START_RETRY_BACKOFF`，测试可注入）安排重试，之后由 `ensure_initial_scan_for` 重试。
/// 两次加锁（退避分支与成功分支）都复核「当前登记的请求序号仍是本次读到的 `seq`」，
/// 以及代次与当前句柄——读取扫描状态期间请求可能已被新登记替换。
fn reconcile_full_scan_request(inner: &Arc<Inner>, handle: &Arc<IndexHandle>, generation: u64) {
    let request = {
        let state = inner.lock_state();
        if state.generation != generation {
            return;
        }
        let Some(request) = state.full_scan_request.clone() else {
            return;
        };
        if request.generation != generation || !Arc::ptr_eq(&request.handle, handle) {
            return;
        }
        if !state
            .index
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            return;
        }
        request
    };
    // 扫描状态只通过调用方捕获、且已确认是当前句柄的那个句柄读取。
    if handle.index.stats().scanning {
        return;
    }
    if handle.index.completed_scan_id() <= request.before {
        // 扫描已经结束却没有成功完成（出错，或被取代后没有后继）：标志保留，之后由
        // `ensure_initial_scan_for` 重新启动。重试同样要退避——否则索引库持续出错时，
        // 每一轮维护都会重新扫一遍盘。`scan_start_retry_at` 在各重置点清空，扫描成功启动时也清空。
        // 退避随连续次数翻倍（`scan_retry_streak`，成功完成才清零），持续出错时最长 10 分钟一次。
        let mut retry_log: Option<(u32, Duration)> = None;
        let mut state = inner.lock_state();
        if state.generation == generation
            && state.scan_start_retry_at.is_none()
            && state
                .full_scan_request
                .as_ref()
                .is_some_and(|current| current.seq == request.seq)
        {
            state.scan_retry_streak = state.scan_retry_streak.saturating_add(1);
            let streak = state.scan_retry_streak;
            let backoff = scan_retry_backoff(state.scan_start_retry_backoff, streak);
            if streak == 1 || streak.is_multiple_of(SCAN_START_FAILURE_LOG_EVERY) {
                retry_log = Some((streak, backoff));
            }
            state.scan_start_retry_at = Some(Instant::now() + backoff);
        }
        if let Some((streak, backoff)) = retry_log {
            crate::logging::warn(&format!(
                "全量扫描没有成功完成，{} 秒后重试（连续第 {streak} 次）",
                backoff.as_secs()
            ));
        }
        return;
    }
    let mut state = inner.lock_state();
    // 读取扫描状态期间可能已换代次 / 换句柄 / 登记了新请求，逐项复核后再清。
    if state.generation != generation
        || !state
            .index
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, handle))
    {
        return;
    }
    let Some(current) = state.full_scan_request.as_ref() else {
        return;
    };
    if current.seq != request.seq
        || current.before != request.before
        || current.generation != request.generation
        || !Arc::ptr_eq(&current.handle, &request.handle)
    {
        return;
    }
    state.scan_retry_streak = 0;
    state.force_full_scan = false;
    state.retry_full_scan_after_discard = false;
    state.full_scan_request = None;
}

fn current_status(inner: &Arc<Inner>) -> ServiceStatus {
    let (index, watching, active, base_errors, watch_degraded, last_scan, failed_roots) = {
        let state = inner.lock_state();
        let watching = state.watchers.iter().any(|entry| entry.watcher.is_armed());
        let errors = state.watch_errors.saturating_add(state.maintenance_errors);
        (
            state.index.clone(),
            watching,
            state.active,
            errors,
            state.watch_degraded,
            state.last_scan.clone(),
            state.watcher_failed_roots.clone(),
        )
    };
    let Some(handle) = index else {
        return ServiceStatus {
            active,
            watching: false,
            errors: base_errors,
            watch_degraded,
            watcher_failed_roots: failed_roots,
            last_scan,
            ..Default::default()
        };
    };
    let stats = handle.index.stats();
    ServiceStatus {
        entries: stats.entries,
        dirs: stats.dirs,
        files: stats.files,
        scanning: stats.scanning,
        watching,
        active,
        last_scan_iso: stats.last_scan_iso,
        errors: stats.errors.saturating_add(base_errors),
        watch_degraded,
        watcher_failed_roots: failed_roots,
        last_scan,
    }
}

/// 原子写入状态文件：先写同目录临时文件，再重命名覆盖；并发读者只会看到完整的旧文件或新文件。
fn write_status_file_atomic(path: &Path, json: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, json.as_bytes())?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// 立即写入当前状态文件（激活 / 停用等没有维护线程在跑的时刻使用），忽略最小写入间隔。
fn write_status_file_now(inner: &Arc<Inner>) {
    let json = current_status(inner).to_json();
    let path = ServiceStatus::status_file_path(&inner.data_dir);
    match write_status_file_atomic(&path, &json) {
        Ok(()) => {
            let mut state = inner.lock_state();
            state.status_dirty = false;
            state.last_status_write = Some(Instant::now());
        }
        Err(err) => {
            crate::logging::warn(&format!("写入索引状态文件失败：{err}"));
        }
    }
}

/// 维护线程合并写状态文件：有脏标记或内容变化、且距上次写入至少 1 秒时才写。
fn maybe_write_status_file(inner: &Arc<Inner>, last_json: &mut Option<String>) {
    let (dirty, due) = {
        let state = inner.lock_state();
        let due = state
            .last_status_write
            .is_none_or(|at| at.elapsed() >= STATUS_WRITE_MIN_INTERVAL);
        (state.status_dirty, due)
    };
    let json = current_status(inner).to_json();
    let changed = last_json.as_deref() != Some(json.as_str());
    if !dirty && !changed {
        return;
    }
    if !due {
        return;
    }
    let path = ServiceStatus::status_file_path(&inner.data_dir);
    match write_status_file_atomic(&path, &json) {
        Ok(()) => {
            *last_json = Some(json);
            let mut state = inner.lock_state();
            state.status_dirty = false;
            state.last_status_write = Some(Instant::now());
        }
        Err(err) => {
            crate::logging::warn(&format!("写入索引状态文件失败：{err}"));
            let mut state = inner.lock_state();
            state.last_status_write = Some(Instant::now());
        }
    }
}

fn process_changes(inner: &Arc<Inner>) {
    // 在同一次状态锁临界区内捕获本轮要用的句柄、代次与合并器；整轮不再重新读当前状态。
    let round = {
        let state = inner.lock_state();
        if !state.active || state.stopping {
            return;
        }
        let Some(handle) = state.index.clone() else {
            return;
        };
        Round {
            handle,
            generation: state.generation,
            coalescer: state.coalescer.clone(),
        }
    };
    let handle = &round.handle;
    let generation = round.generation;
    reconcile_full_scan_request(inner, handle, generation);
    // 有未完成的补扫请求（连续失败丢弃、rebuild 没跑完等）且当前不在扫描：触发一次全量扫描。
    // 退避期内 `ensure_initial_scan_for` 会直接返回，不会变成每秒扫盘。
    let retry_full_scan = inner.lock_state().full_scan_request.is_some();
    if retry_full_scan && !handle.index.stats().scanning {
        ensure_initial_scan_for(inner, handle, generation);
    }
    let restart_failures = ensure_watchers(inner, handle, generation);
    // 全量扫描进行中不取批、不写索引：队列与溢出标记原样留给扫描结束后的轮次。
    if handle.index.stats().scanning {
        for (root, _err) in restart_failures {
            queue_pending_post_scan_rescan(inner, generation, &root);
        }
        return;
    }
    let Some(coalescer) = round.coalescer.as_ref() else {
        for (root, _err) in restart_failures {
            queue_pending_post_scan_rescan(inner, generation, &root);
        }
        return;
    };
    if handle.index.stats().scanning {
        for (root, _err) in restart_failures {
            queue_pending_post_scan_rescan(inner, generation, &root);
        }
        return;
    }
    // 取批与存活复核在同一次状态锁临界区内完成：被分离的旧轮次发现本轮已不存活时
    // 直接结束，不会取走（更不会丢弃）新代次合并器里的事件。
    let Some(batch) = take_batch_for_round(inner, &round) else {
        return;
    };
    let batch_taken_hook = inner.lock_state().maintenance_batch_taken_test_hook.clone();
    if let Some(hook) = batch_taken_hook {
        hook();
    }
    // 监听重启后的根重扫失败留到下一轮重试：先取走本 tick 的批，再放回重试队列。
    for (root, err) in restart_failures {
        if handle.index.stats().scanning {
            queue_pending_post_scan_rescan(inner, generation, &root);
        } else {
            handle_root_maintenance_failure_for_round(
                inner,
                &round,
                coalescer,
                &root,
                "监听重启后重扫根目录失败",
                &err,
            );
        }
    }
    let overflow_roots: Vec<String> = if batch.overflow_all {
        handle.roots.clone()
    } else {
        batch.overflow_roots.clone()
    };
    // 先取走本 tick 的变更批，再取已到期的延后重扫；这些操作全部合成一次批量维护。
    let batch_dir_keys: HashSet<String> = batch.dirs.iter().map(|path| retry_key(path)).collect();
    let due_paths = take_due_rescan_paths(inner, &round, &batch_dir_keys);

    let mut ops: Vec<MaintOp> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut dir_op_keys: HashSet<String> = HashSet::new();

    for path in &batch.subtrees {
        if handle.index.is_path_excluded(path) {
            if is_configured_root(handle, path) {
                clear_root_retry_for_round(inner, &round, path);
            } else {
                clear_retry_for_round(inner, &round, path);
            }
            continue;
        }
        let target = Path::new(path);
        let op = if target.is_dir() {
            if is_configured_root(handle, path)
                && let Some(err) = take_injected_root_rescan_failure(inner)
            {
                // 测试注入的根目录重扫失败：与原重试路径一致，不发起本次操作。
                seen.insert(retry_key(path));
                handle_root_maintenance_failure_for_round(
                    inner,
                    &round,
                    coalescer,
                    path,
                    "根目录维护重扫失败",
                    &err,
                );
                continue;
            }
            Some(MaintOp::RescanTree(path.clone()))
        } else if !target.exists() {
            Some(MaintOp::RemoveSubtree(path.clone()))
        } else {
            // 存在但不是目录的文件：父目录已在 batch.dirs 中重扫，跳过。
            None
        };
        if let Some(op) = op
            && seen.insert(retry_key(path))
        {
            ops.push(op);
        }
    }
    for path in &due_paths {
        queue_directory_op(inner, &round, path, &mut ops, &mut seen, &mut dir_op_keys);
    }
    for path in &batch.entries {
        match classify_entry(handle, path) {
            None => clear_retry_for_round(inner, &round, path),
            Some(EntryPlan::Sync(target)) => {
                if seen.insert(retry_key(path)) {
                    ops.push(MaintOp::SyncEntry(target));
                }
            }
            Some(EntryPlan::RescanTree(target)) => {
                if seen.insert(retry_key(path)) {
                    ops.push(MaintOp::RescanTree(target));
                }
            }
            Some(EntryPlan::FallbackDir(parent)) => {
                queue_directory_op(
                    inner,
                    &round,
                    &parent,
                    &mut ops,
                    &mut seen,
                    &mut dir_op_keys,
                );
            }
        }
    }
    for directory in &batch.dirs {
        queue_directory_op(
            inner,
            &round,
            directory,
            &mut ops,
            &mut seen,
            &mut dir_op_keys,
        );
    }

    if !ops.is_empty() {
        {
            let mut state = inner.lock_state();
            state.maintenance_batches = state.maintenance_batches.saturating_add(1);
        }
        let injected_failure = {
            let mut state = inner.lock_state();
            if state.batch_maintenance_failures > 0 {
                state.batch_maintenance_failures -= 1;
                true
            } else {
                false
            }
        };
        let result = if injected_failure {
            Err("测试注入的批量维护失败".to_string())
        } else {
            handle
                .index
                .run_maintenance(&ops)
                .map_err(|err| err.to_string())
        };
        let mut full_scan_after_discard = false;
        match result {
            Ok(outcome) => {
                reset_consecutive_failures_for_round(inner, &round);
                for path in &outcome.done {
                    if dir_op_keys.contains(&retry_key(path)) {
                        record_rescan_success_for_round(inner, &round, path);
                    } else if is_configured_root(handle, path) {
                        clear_root_retry_for_round(inner, &round, path);
                    } else {
                        clear_retry_for_round(inner, &round, path);
                    }
                }
                for path in &outcome.failed {
                    if is_configured_root(handle, path) {
                        handle_root_maintenance_failure_for_round(
                            inner,
                            &round,
                            coalescer,
                            path,
                            "根目录维护重扫失败",
                            "索引层返回失败",
                        );
                    } else {
                        handle_maintenance_failure_for_round(inner, &round, coalescer, path);
                    }
                }
                for path in &outcome.deferred {
                    if handle.index.stats().scanning {
                        queue_pending_post_scan_rescan(inner, generation, path);
                        continue;
                    }
                    match handle.index.rescan_tree(path) {
                        Ok(_) => {
                            if is_configured_root(handle, path) {
                                clear_root_retry_for_round(inner, &round, path);
                            } else {
                                clear_retry_for_round(inner, &round, path);
                            }
                        }
                        Err(err) => {
                            if handle.index.stats().scanning {
                                queue_pending_post_scan_rescan(inner, generation, path);
                            } else if is_configured_root(handle, path) {
                                handle_root_maintenance_failure_for_round(
                                    inner,
                                    &round,
                                    coalescer,
                                    path,
                                    "延后根目录重扫失败",
                                    &err.to_string(),
                                );
                            } else {
                                handle_maintenance_failure_for_round(
                                    inner, &round, coalescer, path,
                                );
                            }
                        }
                    }
                }
                if !outcome.fallback.is_empty() {
                    let mut fb_ops: Vec<MaintOp> = Vec::new();
                    let mut fb_seen: HashSet<String> = HashSet::new();
                    let mut fb_keys: HashSet<String> = HashSet::new();
                    for path in &outcome.fallback {
                        clear_retry_for_round(inner, &round, path);
                        if let Some(parent) = entry_parent(path) {
                            queue_directory_op(
                                inner,
                                &round,
                                &parent,
                                &mut fb_ops,
                                &mut fb_seen,
                                &mut fb_keys,
                            );
                        }
                    }
                    if !fb_ops.is_empty() {
                        match handle.index.run_maintenance(&fb_ops) {
                            Ok(fb) => {
                                for path in &fb.done {
                                    if fb_keys.contains(&retry_key(path)) {
                                        record_rescan_success_for_round(inner, &round, path);
                                    } else {
                                        clear_retry_for_round(inner, &round, path);
                                    }
                                }
                                for path in &fb.failed {
                                    handle_maintenance_failure_for_round(
                                        inner, &round, coalescer, path,
                                    );
                                }
                                for path in &fb.fallback {
                                    if let Some(parent) = entry_parent(path) {
                                        coalescer.add_dir(&parent);
                                    }
                                }
                            }
                            Err(_) => {
                                for path in &outcome.fallback {
                                    if let Some(parent) = entry_parent(path) {
                                        coalescer.add_dir(&parent);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                let live = round.is_live_now(inner);
                if live && handle.index.stats().scanning {
                    // 扫描开始导致的失败：原样放回，不记连续失败与路径重试，也不写 warn。
                    requeue_failed_batch(coalescer, &batch);
                    let due_batch = ChangeBatch {
                        dirs: due_paths.clone(),
                        ..Default::default()
                    };
                    requeue_failed_batch(coalescer, &due_batch);
                    for root in &overflow_roots {
                        coalescer.mark_overflow(root);
                    }
                } else if live {
                    let failures = bump_consecutive_failures_for_round(inner, &round);
                    if failures <= MAX_CONSECUTIVE_BATCH_FAILURES {
                        requeue_failed_batch(coalescer, &batch);
                        let due_batch = ChangeBatch {
                            dirs: due_paths.clone(),
                            ..Default::default()
                        };
                        requeue_failed_batch(coalescer, &due_batch);
                        crate::logging::warn(&format!("维护批处理失败，已放回待处理队列：{err}"));
                    } else {
                        // 丢弃该批：同一把状态锁内清连续失败计数、置强制标志，并登记一个
                        // 「丢弃时的扫描号」下界的补扫请求——当时已在跑的扫描（扫描号 ≤
                        // `latest_scan_id()`）不可能包含它枚举之后才发生、又随该批被丢弃的
                        // 变化，所以不能让它清掉补偿；只有丢弃之后才启动的扫描成功完成才清。
                        let registered = {
                            let mut state = inner.lock_state();
                            if round.is_live(&state) {
                                state.consecutive_batch_failures = 0;
                                state.force_full_scan = true;
                                state.retry_full_scan_after_discard = true;
                                state.maintenance_errors =
                                    state.maintenance_errors.saturating_add(1);
                                let seq = next_scan_request_seq(&mut state);
                                state.full_scan_request = Some(ScanRequest {
                                    before: handle.index.latest_scan_id(),
                                    generation,
                                    handle: Arc::clone(handle),
                                    seq,
                                });
                                true
                            } else {
                                false
                            }
                        };
                        if registered {
                            crate::logging::error(&format!(
                                "维护批处理连续失败 {failures} 次，已丢弃该批，安排一次全量扫描补齐（目录 {} 个，子树 {} 个）：{err}",
                                batch.dirs.len() + due_paths.len(),
                                batch.subtrees.len()
                            ));
                            full_scan_after_discard = true;
                        }
                    }
                } else {
                    // 取批之后才失效（处理到一半被 reconfigure / deactivate 换代）：批保持丢弃。
                    // 批已出队、可能未落库，统一补写待补扫标记，避免这段变化丢失；
                    // 不改任何按代次生效的状态（连续失败计数等）。
                    let state = inner.lock_state();
                    compensate_discarded_batch_locked(
                        &state,
                        Some(&handle.index),
                        "代次失效丢弃已出队变更批",
                    );
                }
            }
        }
        if full_scan_after_discard {
            ensure_initial_scan_for(inner, handle, generation);
        }
    }
    process_pending_post_scan_rescans(inner, &round);
    for root in overflow_roots {
        crate::logging::warn(&format!("监听缓冲区溢出，重扫根目录：{root}"));
        if handle.index.stats().scanning {
            queue_pending_post_scan_rescan(inner, generation, &root);
            continue;
        }
        match rescan_root_once(inner, handle, generation, &root) {
            Ok(_) => {}
            Err(err) => {
                if handle.index.stats().scanning {
                    queue_pending_post_scan_rescan(inner, generation, &root);
                } else {
                    handle_root_maintenance_failure_for_round(
                        inner,
                        &round,
                        coalescer,
                        &root,
                        "监听溢出后重扫根目录失败",
                        &err,
                    );
                }
            }
        }
    }
}

/// 整批维护失败时把批里的目录与子树原样放回合并队列（不计入路径重试次数）。
#[doc(hidden)]
pub fn requeue_failed_batch(coalescer: &ChangeCoalescer, batch: &ChangeBatch) {
    for directory in &batch.dirs {
        coalescer.add_dir(directory);
    }
    for subtree in &batch.subtrees {
        coalescer.add_subtree(subtree);
    }
    for entry in &batch.entries {
        coalescer.add(entry);
    }
}

/// 停止时在预算内把合并队列里待处理的变更沿维护路径冲刷进索引；全部处理完返回 `true`。
/// 超预算、扫描进行中、批处理失败、批里有溢出或未完成项都返回 `false`
/// （调用方据此在索引里写待补扫标记）。
fn flush_pending_changes(
    inner: &Arc<Inner>,
    handle: &Arc<IndexHandle>,
    coalescer: &Arc<ChangeCoalescer>,
    budget: Duration,
) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if handle.index.stats().scanning {
            return false;
        }
        // 不能只看 `pending_count()`：溢出标记不计入其中，只取一批才能发现待处理的溢出。
        let batch = coalescer.take_batch(MAINTENANCE_BATCH);
        let overflow = batch.overflow_all || !batch.overflow_roots.is_empty();
        let has_paths =
            !batch.dirs.is_empty() || !batch.subtrees.is_empty() || !batch.entries.is_empty();
        if !has_paths && !overflow {
            return true;
        }
        if Instant::now() >= deadline {
            requeue_failed_batch(coalescer, &batch);
            return false;
        }
        let injected_failure = {
            let mut state = inner.lock_state();
            if state.batch_maintenance_failures > 0 {
                state.batch_maintenance_failures -= 1;
                true
            } else {
                false
            }
        };
        if injected_failure {
            requeue_failed_batch(coalescer, &batch);
            return false;
        }
        let mut ops: Vec<MaintOp> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for path in &batch.subtrees {
            if handle.index.is_path_excluded(path) || !seen.insert(retry_key(path)) {
                continue;
            }
            let op = if Path::new(path).is_dir() {
                MaintOp::RescanTree(path.clone())
            } else {
                MaintOp::RemoveSubtree(path.clone())
            };
            ops.push(op);
        }
        for path in &batch.dirs {
            if handle.index.is_path_excluded(path) || !seen.insert(retry_key(path)) {
                continue;
            }
            let op = if Path::new(path).is_dir() {
                MaintOp::RescanDir(path.clone())
            } else {
                MaintOp::RemoveSubtree(path.clone())
            };
            ops.push(op);
        }
        for path in &batch.entries {
            match classify_entry(handle, path) {
                None => {}
                Some(EntryPlan::Sync(target)) => {
                    if seen.insert(retry_key(path)) {
                        ops.push(MaintOp::SyncEntry(target));
                    }
                }
                Some(EntryPlan::RescanTree(target)) => {
                    if seen.insert(retry_key(path)) {
                        ops.push(MaintOp::RescanTree(target));
                    }
                }
                Some(EntryPlan::FallbackDir(parent)) if seen.insert(retry_key(&parent)) => {
                    let op = if Path::new(&parent).is_dir() {
                        MaintOp::RescanDir(parent)
                    } else {
                        MaintOp::RemoveSubtree(parent)
                    };
                    ops.push(op);
                }
                Some(EntryPlan::FallbackDir(_)) => {}
            }
        }
        if !ops.is_empty() {
            match handle.index.run_maintenance(&ops) {
                Ok(outcome) => {
                    if !outcome.failed.is_empty()
                        || !outcome.deferred.is_empty()
                        || !outcome.fallback.is_empty()
                    {
                        requeue_failed_batch(coalescer, &batch);
                        return false;
                    }
                }
                Err(err) => {
                    crate::logging::warn(&format!("停止前冲刷待处理变更失败：{err}"));
                    requeue_failed_batch(coalescer, &batch);
                    return false;
                }
            }
        }
        if overflow {
            return false;
        }
    }
}

/// 构造完整扫描的进度回调：扫描线程正常结束时（`completed_scan_id` 推进到本次扫描号）
/// 清除待补扫标记、记录 `last_scan` 并调用 `scan_finished_hook`。
/// 被取消、被取代或因索引关闭中止的扫描不会调用最终回调，也就不会触发 hook。
fn make_scan_progress_callback(
    inner: Arc<Inner>,
    handle: Arc<IndexHandle>,
    generation: u64,
    rebuild: bool,
    scan_id: i64,
) -> ScanProgressCallback {
    let reported = Arc::new(AtomicBool::new(false));
    Arc::new(move |_progress: ScanProgress| {
        if handle.index.completed_scan_id() < scan_id {
            return;
        }
        if reported.swap(true, Ordering::SeqCst) {
            return;
        }
        let test_hook = inner.lock_state().scan_finished_test_hook.clone();
        if let Some(test_hook) = test_hook {
            test_hook();
        }
        let (summary, hook) = {
            let mut state = inner.lock_state();
            // 旧代次、已停用或正在停止：这次扫描的结果已不属于当前服务，不得清除
            // 新代次写入的待补扫标记，也不得触发最终回调。
            if state.generation != generation
                || state.stopping
                || !state.active
                || !state
                    .index
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &handle))
            {
                return;
            }
            if let Err(err) = handle.index.set_scan_requested(false) {
                crate::logging::warn(&format!("清除待补扫标记失败：{err}"));
            }
            let errors = handle.index.stats().last_scan_errors;
            let summary = ScanSummary {
                finished_iso: local_iso_now(),
                rebuild,
                ok: true,
                errors,
                last_error: if errors > 0 {
                    Some(format!("{errors} 个目录无法读取"))
                } else {
                    None
                },
            };
            state.last_scan = Some(summary.clone());
            state.status_dirty = true;
            (summary, state.scan_finished_hook.clone())
        };
        if let Some(hook) = hook {
            hook(summary);
        }
    })
}

/// 记录一次监听根目录启动失败：同一路径连续失败只写一条日志；列表按首次失败时间排序、上限 32 条。
/// 调用时不得持有状态锁。
fn record_watcher_failure(inner: &Arc<Inner>, root: &str, message: &str) {
    let key = path_key(root);
    let first = {
        let mut state = inner.lock_state();
        let first = state.watcher_fail_logged.insert(key.clone());
        if !state
            .watcher_failed_roots
            .iter()
            .any(|existing| path_key(existing) == key)
        {
            if state.watcher_failed_roots.len() >= MAX_WATCHER_FAILED_ROOTS {
                state.watcher_failed_roots.remove(0);
            }
            state.watcher_failed_roots.push(root.to_string());
            state.status_dirty = true;
        }
        first
    };
    if first {
        crate::logging::error(message);
    }
}

/// 某个监听根目录启动成功后从失败列表中移除，并允许下次失败重新记日志。
fn clear_watcher_failure(inner: &Arc<Inner>, root: &str) {
    let key = path_key(root);
    let mut state = inner.lock_state();
    state.watcher_fail_logged.remove(&key);
    let before = state.watcher_failed_roots.len();
    state
        .watcher_failed_roots
        .retain(|existing| path_key(existing) != key);
    if state.watcher_failed_roots.len() != before {
        state.status_dirty = true;
    }
}

/// 精确条目路径的分类结果。
enum EntryPlan {
    /// 文件/目录/消失：交给索引层 `SyncEntry` 增量同步
    Sync(String),
    /// 配置根目录：整树重扫
    RescanTree(String),
    /// 需要回退到父目录重扫（父目录行未知、文件名含 `~` 等）
    FallbackDir(String),
}

fn entry_parent(path: &str) -> Option<String> {
    Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
}

/// 按磁盘 stat 对 watcher 记录的精确路径分类（不依赖事件种类与顺序）。
fn classify_entry(handle: &IndexHandle, path: &str) -> Option<EntryPlan> {
    if handle.index.is_path_excluded(path) {
        return None;
    }
    let parent = entry_parent(path);
    let has_parent = parent.as_deref().is_some_and(|p| handle.index.has_dir(p));
    let name = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let fallback = |parent: &Option<String>| match parent {
        Some(p) => EntryPlan::FallbackDir(p.clone()),
        None => EntryPlan::Sync(path.to_string()),
    };
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if has_parent {
                Some(EntryPlan::Sync(path.to_string()))
            } else {
                Some(fallback(&parent))
            }
        }
        Ok(meta) if meta.is_dir() => {
            if is_configured_root(handle, path) {
                Some(EntryPlan::RescanTree(path.to_string()))
            } else if has_parent {
                Some(EntryPlan::Sync(path.to_string()))
            } else {
                Some(fallback(&parent))
            }
        }
        Ok(meta) if meta.is_file() => {
            if has_parent && !name.contains('~') {
                Some(EntryPlan::Sync(path.to_string()))
            } else {
                Some(fallback(&parent))
            }
        }
        _ => {
            if has_parent {
                Some(EntryPlan::Sync(path.to_string()))
            } else {
                Some(fallback(&parent))
            }
        }
    }
}

/// 把一个目录类操作加入本 tick 的批量维护列表（经排除与限频判断、按路径去重）。
/// 按代次生效的状态只在 `Round::is_live` 复核通过的同一把状态锁内修改。
fn queue_directory_op(
    inner: &Arc<Inner>,
    round: &Round,
    path: &str,
    ops: &mut Vec<MaintOp>,
    seen: &mut HashSet<String>,
    dir_op_keys: &mut HashSet<String>,
) {
    let handle = &round.handle;
    if handle.index.is_path_excluded(path) {
        clear_retry_for_round(inner, round, path);
        clear_deferred_for_round(inner, round, path);
        return;
    }
    if defer_rescan_if_throttled_for_round(inner, round, path) {
        return;
    }
    let key = retry_key(path);
    if !seen.insert(key.clone()) {
        return;
    }
    let op = if Path::new(path).is_dir() {
        MaintOp::RescanDir(path.to_string())
    } else {
        MaintOp::RemoveSubtree(path.to_string())
    };
    ops.push(op);
    dir_op_keys.insert(key);
}

/// 取走到期的延后重扫项；调用时不得持有状态锁。
///
/// `skip_keys` 是本 tick 变更批 `batch.dirs` 的键：这些目录留给批处理按到期分支立即重扫，
/// 这里不提前处理，避免批处理后再次被登记延后。
fn take_due_rescan_paths(
    inner: &Arc<Inner>,
    round: &Round,
    skip_keys: &HashSet<String>,
) -> Vec<String> {
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return Vec::new();
    }
    let now = Instant::now();
    let expired: Vec<String> = state
        .deferred_rescans
        .iter()
        .filter(|(key, (_, due))| *due <= now && !skip_keys.contains(*key))
        .map(|(key, _)| key.clone())
        .collect();
    expired
        .into_iter()
        .filter_map(|key| state.deferred_rescans.remove(&key).map(|(path, _)| path))
        .collect()
}

/// 距上次成功重扫不足最小间隔时登记为延后并返回 `true`；否则清除延后标记并返回 `false`。
/// 本轮已失效时返回 `true`（跳过本次操作，不改任何状态）。
fn defer_rescan_if_throttled_for_round(inner: &Arc<Inner>, round: &Round, path: &str) -> bool {
    let key = retry_key(path);
    let now = Instant::now();
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return true;
    }
    let interval = state.min_rescan_interval;
    let Some(last) = state.last_rescan_success.get(&key).copied() else {
        state.deferred_rescans.remove(&key);
        return false;
    };
    let due = last + interval;
    if now < due {
        state.deferred_rescans.insert(key, (path.to_string(), due));
        true
    } else {
        state.deferred_rescans.remove(&key);
        false
    }
}

/// 记录一次成功重扫并清除该路径的重试/延后状态；调用时不得持有状态锁。
fn record_rescan_success_for_round(inner: &Arc<Inner>, round: &Round, path: &str) {
    let key = retry_key(path);
    let now = Instant::now();
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return;
    }
    state.retry_counts.remove(&key);
    state.deferred_rescans.remove(&key);
    state.last_rescan_success.insert(key, now);
    state.rescan_count = state.rescan_count.saturating_add(1);
    if state.last_rescan_success.len() > MAX_TRACKED_RESCAN_DIRS {
        let interval = state.min_rescan_interval;
        state
            .last_rescan_success
            .retain(|_, last| now.saturating_duration_since(*last) < interval);
    }
}

fn clear_deferred_for_round(inner: &Arc<Inner>, round: &Round, path: &str) {
    let key = retry_key(path);
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return;
    }
    state.deferred_rescans.remove(&key);
}

fn clear_retry_for_round(inner: &Arc<Inner>, round: &Round, path: &str) {
    let key = retry_key(path);
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return;
    }
    state.retry_counts.remove(&key);
}

/// 清除配置根目录整树重扫的重试计数；普通目录重扫成功不应调用它。
fn clear_root_retry_for_round(inner: &Arc<Inner>, round: &Round, path: &str) {
    let key = retry_key(path);
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return;
    }
    state.root_retry_counts.remove(&key);
}

fn clear_root_retry_for_generation(inner: &Arc<Inner>, generation: u64, path: &str) {
    let key = retry_key(path);
    let mut state = inner.lock_state();
    if state.generation != generation || !state.active || state.stopping {
        return;
    }
    state.root_retry_counts.remove(&key);
}

/// 连续失败计数清零（本轮存活才改）。
fn reset_consecutive_failures_for_round(inner: &Arc<Inner>, round: &Round) {
    let mut state = inner.lock_state();
    if round.is_live(&state) {
        state.consecutive_batch_failures = 0;
    }
}

/// 连续失败计数加一并返回新值；本轮已失效时返回大于上限的值（调用方按丢弃处理，但不再改状态）。
fn bump_consecutive_failures_for_round(inner: &Arc<Inner>, round: &Round) -> u32 {
    let mut state = inner.lock_state();
    if !round.is_live(&state) {
        return MAX_CONSECUTIVE_BATCH_FAILURES.saturating_add(1);
    }
    state.consecutive_batch_failures = state.consecutive_batch_failures.saturating_add(1);
    state.consecutive_batch_failures
}

/// 取批：与存活复核在同一次状态锁临界区内完成；本轮已不存活返回 `None`，不碰合并器。
fn take_batch_for_round(inner: &Arc<Inner>, round: &Round) -> Option<ChangeBatch> {
    let state = inner.lock_state();
    if !round.is_live(&state) {
        return None;
    }
    let coalescer = round
        .coalescer
        .as_ref()
        .expect("is_live 已确认本轮持有合并器");
    Some(coalescer.take_batch(MAINTENANCE_BATCH))
}

fn handle_maintenance_failure_for_round(
    inner: &Arc<Inner>,
    round: &Round,
    coalescer: &Arc<ChangeCoalescer>,
    path: &str,
) {
    let key = retry_key(path);
    let requeue = {
        let mut state = inner.lock_state();
        if !round.is_live(&state) {
            return;
        }
        let count = state.retry_counts.get(&key).copied().unwrap_or(0);
        if count < MAX_MAINTENANCE_RETRIES {
            state.retry_counts.insert(key, count + 1);
            true
        } else {
            state.retry_counts.remove(&key);
            state.maintenance_errors = state.maintenance_errors.saturating_add(1);
            false
        }
    };
    if requeue {
        coalescer.add(path);
    }
}

fn is_configured_root(handle: &IndexHandle, path: &str) -> bool {
    let key = retry_key(path);
    handle.roots.iter().any(|root| retry_key(root) == key)
}

/// 测试注入的根目录重扫失败：递增尝试计数，若还剩注入次数则消费一次并返回错误。
fn take_injected_root_rescan_failure(inner: &Arc<Inner>) -> Option<String> {
    let mut state = inner.lock_state();
    state.root_rescan_attempts = state.root_rescan_attempts.saturating_add(1);
    if state.root_rescan_failures > 0 {
        state.root_rescan_failures -= 1;
        Some("测试注入的根目录重扫失败".to_string())
    } else {
        None
    }
}

/// 对单个配置根目录执行一次整树重扫（带测试失败注入接缝）。
fn rescan_root_once(
    inner: &Arc<Inner>,
    handle: &IndexHandle,
    generation: u64,
    root: &str,
) -> Result<usize, String> {
    if let Some(err) = take_injected_root_rescan_failure(inner) {
        return Err(err);
    }
    let count = handle
        .index
        .rescan_tree(root)
        .map_err(|err| err.to_string())?;
    clear_root_retry_for_generation(inner, generation, root);
    Ok(count)
}

/// 配置根目录重扫失败：使用独立的根目录重试计数，按子树重新入队，
/// 避免把根目录的父目录（可能不在索引根列表内）一起纳入重扫。
/// 按代次生效的状态只在 `Round::is_live` 复核通过的同一把状态锁内修改。
fn handle_root_maintenance_failure_for_round(
    inner: &Arc<Inner>,
    round: &Round,
    coalescer: &Arc<ChangeCoalescer>,
    path: &str,
    reason: &str,
    error: &str,
) {
    let key = retry_key(path);
    let (requeue, attempt) = {
        let mut state = inner.lock_state();
        if !round.is_live(&state) {
            return;
        }
        let count = state.root_retry_counts.get(&key).copied().unwrap_or(0);
        if count < MAX_MAINTENANCE_RETRIES {
            let next = count + 1;
            state.root_retry_counts.insert(key, next);
            state.root_retry_requeues = state.root_retry_requeues.saturating_add(1);
            (true, next)
        } else {
            state.root_retry_counts.remove(&key);
            state.maintenance_errors = state.maintenance_errors.saturating_add(1);
            (false, count)
        }
    };
    if requeue {
        coalescer.add_subtree(path);
        crate::logging::warn(&format!(
            "{reason}，已重新排队重试（重试 {attempt}/{MAX_MAINTENANCE_RETRIES}）：{path}（{error}）"
        ));
    } else {
        crate::logging::warn(&format!(
            "{reason}，已达重试上限 {MAX_MAINTENANCE_RETRIES}，放弃重试：{path}（{error}）"
        ));
    }
}

/// 与 `handle_root_maintenance_failure_for_round` 相同，但按代次校验
/// （`ensure_ready` 路径没有维护轮次的 `Round`）。
fn handle_root_maintenance_failure_for_generation(
    inner: &Arc<Inner>,
    generation: u64,
    coalescer: &Arc<ChangeCoalescer>,
    path: &str,
    reason: &str,
    error: &str,
) {
    let key = retry_key(path);
    let (requeue, attempt) = {
        let mut state = inner.lock_state();
        if state.generation != generation || !state.active || state.stopping {
            return;
        }
        let count = state.root_retry_counts.get(&key).copied().unwrap_or(0);
        if count < MAX_MAINTENANCE_RETRIES {
            let next = count + 1;
            state.root_retry_counts.insert(key, next);
            state.root_retry_requeues = state.root_retry_requeues.saturating_add(1);
            (true, next)
        } else {
            state.root_retry_counts.remove(&key);
            state.maintenance_errors = state.maintenance_errors.saturating_add(1);
            (false, count)
        }
    };
    if requeue {
        coalescer.add_subtree(path);
        crate::logging::warn(&format!(
            "{reason}，已重新排队重试（重试 {attempt}/{MAX_MAINTENANCE_RETRIES}）：{path}（{error}）"
        ));
    } else {
        crate::logging::warn(&format!(
            "{reason}，已达重试上限 {MAX_MAINTENANCE_RETRIES}，放弃重试：{path}（{error}）"
        ));
    }
}

/// 被弃资源达到上限时降级：不再自动重启监听，只记一次 error。
fn watcher_capacity_available(inner: &Arc<Inner>) -> bool {
    if abandoned_count() < MAX_ABANDONED_RESOURCES {
        let mut state = inner.lock_state();
        if state.watch_degraded {
            state.watch_degraded = false;
            state.status_dirty = true;
        }
        return true;
    }
    let should_log = {
        let mut state = inner.lock_state();
        if state.watch_degraded {
            false
        } else {
            state.watch_degraded = true;
            state.status_dirty = true;
            true
        }
    };
    if should_log {
        crate::logging::error(&format!(
            "被弃目录监听资源达到上限（{MAX_ABANDONED_RESOURCES}），不再自动重启监听"
        ));
    }
    false
}

/// 全量扫描前检查：活着但尚未武装的监听必须已武装，或已超过 5 秒兜底。
fn watchers_ready_for_initial_scan(inner: &Arc<Inner>, generation: u64) -> bool {
    let state = inner.lock_state();
    if state.generation != generation || state.stopping {
        return false;
    }
    let now = Instant::now();
    state.watchers.iter().all(|entry| {
        entry.watcher.is_armed()
            || !entry.watcher.is_alive()
            || now.saturating_duration_since(entry.started_at) >= WATCH_ARM_GRACE
    })
}

/// 等待监听武装，最多等到宽限期 `WATCH_ARM_GRACE`；代际失效时返回 `false`。
fn wait_watchers_ready_for_initial_scan(inner: &Arc<Inner>, generation: u64) -> bool {
    let deadline = Instant::now() + WATCH_ARM_GRACE;
    loop {
        if watchers_ready_for_initial_scan(inner, generation) {
            return true;
        }
        {
            let state = inner.lock_state();
            if state.generation != generation || state.stopping {
                return false;
            }
        }
        if Instant::now() >= deadline {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn ensure_watchers(
    inner: &Arc<Inner>,
    handle: &Arc<IndexHandle>,
    generation: u64,
) -> Vec<(String, String)> {
    let op_guard = lock_mutex(&inner.watchers_op);
    if !watcher_capacity_available(inner) {
        return Vec::new();
    }
    let need_full = {
        let state = inner.lock_state();
        if !state.started
            || state.stopping
            || state.generation != generation
            || !state
                .index
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            return Vec::new();
        }
        state.coalescer.is_none()
    };
    if need_full {
        start_watchers_full(inner, handle, generation);
        return Vec::new();
    }

    let now = Instant::now();
    let mut to_stop: Vec<WatcherEntry> = Vec::new();
    let mut create_roots: Vec<String> = Vec::new();
    let mut slots: Vec<Option<WatcherEntry>> = std::iter::repeat_with(|| None)
        .take(handle.roots.len())
        .collect();
    let coalescer;
    {
        let mut state = inner.lock_state();
        if !state.started
            || state.stopping
            || state.generation != generation
            || !state
                .index
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            return Vec::new();
        }
        let Some(coal) = state.coalescer.clone() else {
            drop(state);
            start_watchers_full(inner, handle, generation);
            return Vec::new();
        };
        coalescer = coal;
        let existing = std::mem::take(&mut state.watchers);
        let root_keys: HashSet<String> = handle.roots.iter().map(|root| path_key(root)).collect();
        let mut alive_by_key: HashMap<String, WatcherEntry> = HashMap::new();
        for entry in existing {
            let key = path_key(&entry.root);
            if !root_keys.contains(&key) || !entry.watcher.is_alive() {
                to_stop.push(entry);
                continue;
            }
            match alive_by_key.entry(key) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(entry);
                }
                std::collections::hash_map::Entry::Occupied(_) => to_stop.push(entry),
            }
        }
        for (index, root) in handle.roots.iter().enumerate() {
            let key = path_key(root);
            if let Some(entry) = alive_by_key.remove(&key) {
                slots[index] = Some(entry);
                continue;
            }
            let backoff = state.watch_restart_backoff;
            let blocked = state
                .watch_restart_times
                .get(&key)
                .is_some_and(|last| now.duration_since(*last) < backoff);
            if blocked {
                continue;
            }
            state.watch_restart_times.insert(key, now);
            create_roots.push(root.clone());
        }
        for (_, entry) in alive_by_key {
            to_stop.push(entry);
        }
    }

    for entry in to_stop {
        entry.watcher.stop(WATCHER_STOP_TIMEOUT);
    }

    let mut created: Vec<WatcherEntry> = Vec::new();
    let mut restart_roots: Vec<String> = Vec::new();
    for root in &create_roots {
        match make_watcher(inner, handle, root, &coalescer) {
            Ok(watcher) => match watcher.start() {
                Ok(()) => {
                    clear_watcher_failure(inner, root);
                    created.push(WatcherEntry {
                        root: root.clone(),
                        watcher,
                        started_at: Instant::now(),
                    });
                    restart_roots.push(root.clone());
                }
                Err(err) => {
                    record_watcher_failure(
                        inner,
                        root,
                        &format!("启动目录监听失败：{root}（{err}）"),
                    );
                    watcher.stop(WATCHER_STOP_TIMEOUT);
                }
            },
            Err(err) => {
                record_watcher_failure(inner, root, &format!("创建目录监听失败：{root}（{err}）"));
            }
        }
    }

    let mut created_by_key: HashMap<String, WatcherEntry> = created
        .into_iter()
        .map(|entry| (path_key(&entry.root), entry))
        .collect();
    for (index, root) in handle.roots.iter().enumerate() {
        if slots[index].is_none()
            && let Some(entry) = created_by_key.remove(&path_key(root))
        {
            slots[index] = Some(entry);
        }
    }
    let mut to_stop_after: Vec<WatcherEntry> = created_by_key.into_values().collect();
    {
        let mut state = inner.lock_state();
        let valid = state.started
            && !state.stopping
            && state.generation == generation
            && state
                .index
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, handle))
            && state
                .coalescer
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &coalescer));
        if valid {
            state.watchers = slots.into_iter().flatten().collect();
        } else {
            to_stop_after.extend(slots.into_iter().flatten());
        }
    }
    drop(op_guard);
    for entry in to_stop_after {
        entry.watcher.stop(WATCHER_STOP_TIMEOUT);
    }
    let mut failures = Vec::new();
    for root in restart_roots {
        if handle.index.stats().scanning {
            queue_pending_post_scan_rescan(inner, generation, &root);
            continue;
        }
        match rescan_root_once(inner, handle, generation, &root) {
            Ok(_) => {}
            Err(err) => {
                if handle.index.stats().scanning {
                    queue_pending_post_scan_rescan(inner, generation, &root);
                } else {
                    failures.push((root, err));
                }
            }
        }
    }
    failures
}

/// 调用方必须持有 `watchers_op`。新建合并队列并启动全部根目录监听。
fn start_watchers_full(inner: &Arc<Inner>, handle: &Arc<IndexHandle>, generation: u64) {
    if !watcher_capacity_available(inner) {
        return;
    }
    let exclude_handle = Arc::clone(handle);
    let predicate: PathPredicate =
        Arc::new(move |path: &str| exclude_handle.index.is_path_excluded(path));
    let coalescer = Arc::new(ChangeCoalescer::new(
        None,
        Some(predicate),
        COALESCE_MAX_PENDING,
    ));
    let old_watchers;
    {
        let mut state = inner.lock_state();
        if !state.started
            || state.stopping
            || state.generation != generation
            || !state
                .index
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            return;
        }
        old_watchers = std::mem::take(&mut state.watchers);
        state.watch_restart_times.clear();
        state.coalescer = Some(Arc::clone(&coalescer));
    }
    for entry in old_watchers {
        entry.watcher.stop(WATCHER_STOP_TIMEOUT);
    }
    let mut created = Vec::new();
    for root in &handle.roots {
        match make_watcher(inner, handle, root, &coalescer) {
            Ok(watcher) => match watcher.start() {
                Ok(()) => {
                    clear_watcher_failure(inner, root);
                    created.push(WatcherEntry {
                        root: root.clone(),
                        watcher,
                        started_at: Instant::now(),
                    });
                }
                Err(err) => {
                    record_watcher_failure(
                        inner,
                        root,
                        &format!("启动目录监听失败：{root}（{err}）"),
                    );
                    watcher.stop(WATCHER_STOP_TIMEOUT);
                }
            },
            Err(err) => {
                record_watcher_failure(inner, root, &format!("创建目录监听失败：{root}（{err}）"));
            }
        }
    }
    let mut to_stop_after = Vec::new();
    {
        let mut state = inner.lock_state();
        let valid = state.started
            && !state.stopping
            && state.generation == generation
            && state
                .index
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, handle))
            && state
                .coalescer
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &coalescer));
        if valid {
            state.watchers = created;
        } else {
            to_stop_after = created;
        }
    }
    for entry in to_stop_after {
        entry.watcher.stop(WATCHER_STOP_TIMEOUT);
    }
}

fn make_watcher(
    inner: &Arc<Inner>,
    handle: &Arc<IndexHandle>,
    root: &str,
    coalescer: &Arc<ChangeCoalescer>,
) -> Result<DirectoryWatcher, String> {
    let base = root.to_string();
    let change_coalescer = Arc::clone(coalescer);
    let on_change: ChangeCallback = Arc::new(move |relative: &str| {
        if relative.is_empty() {
            return;
        }
        let path = if Path::new(relative).is_absolute() {
            relative.to_string()
        } else {
            Path::new(&base)
                .join(relative)
                .to_string_lossy()
                .into_owned()
        };
        change_coalescer.add(&path);
    });

    let exclude_handle = Arc::clone(handle);
    let is_excluded: Option<PathPredicate> = Some(Arc::new(move |path: &str| {
        exclude_handle.index.is_path_excluded(path)
    }));

    let overflow_coalescer = Arc::clone(coalescer);
    let overflow_root = root.to_string();
    let on_overflow: OverflowCallback =
        Arc::new(move |_root: &str| overflow_coalescer.mark_overflow(&overflow_root));

    let error_inner = Arc::clone(inner);
    let on_error: ErrorCallback = Arc::new(move |_message: &str| {
        let mut state = error_inner.lock_state();
        state.watch_errors = state.watch_errors.saturating_add(1);
    });

    let buffer_size = {
        let state = inner.lock_state();
        state.watch_buffer_size
    };
    DirectoryWatcher::new(
        root,
        on_change,
        is_excluded,
        Some(on_overflow),
        Some(on_error),
        buffer_size,
    )
}

fn normalize_builtin(builtin: &BuiltinConfig) -> BuiltinConfig {
    fn clean(items: &[String]) -> Vec<String> {
        items
            .iter()
            .map(|item| item.trim())
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect()
    }
    BuiltinConfig {
        roots: clean(&builtin.roots),
        exclude_names: clean(&builtin.exclude_names),
        exclude_paths: clean(&builtin.exclude_paths),
    }
}

fn resolve_roots(builtin: &BuiltinConfig) -> Vec<String> {
    if builtin.roots.is_empty() {
        default_roots()
    } else {
        builtin
            .roots
            .iter()
            .filter(|root| !root.trim().is_empty())
            .map(|root| expand_path(root))
            .collect()
    }
}

fn retry_key(path: &str) -> String {
    absolute_path(path).replace('/', "\\").to_lowercase()
}

fn scan_too_old(last_scan_iso: Option<&str>, max_age: Duration) -> bool {
    let Some(text) = last_scan_iso else {
        return true;
    };
    if text.trim().is_empty() {
        return true;
    }
    let Some((then_naive, offset_secs)) = parse_iso_timestamp(text) else {
        return true;
    };
    let now_utc = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let (now, then) = match offset_secs {
        Some(offset) => (now_utc, then_naive - offset),
        None => {
            let local_now = local_naive_now_seconds();
            (local_now, then_naive)
        }
    };
    let age = now - then;
    age > max_age.as_secs() as i64
}

/// 解析 `YYYY-MM-DD[T ]HH:MM:SS[.fff][Z|±HH:MM]`，返回本地朴素秒数与可选时区偏移。
fn parse_iso_timestamp(text: &str) -> Option<(i64, Option<i64>)> {
    let text = text.trim();
    let separator = text.find(['T', 't', ' '])?;
    let date = &text[..separator];
    let rest = &text[separator + 1..];
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if rest.len() < 8 {
        return None;
    }
    let time = &rest[..8];
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut suffix = &rest[8..];
    if let Some(without_dot) = suffix.strip_prefix('.') {
        let digits = without_dot
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        suffix = &without_dot[digits..];
    }
    let offset_secs = if suffix.is_empty() {
        None
    } else if suffix.eq_ignore_ascii_case("z") {
        Some(0)
    } else {
        let sign = match suffix.as_bytes()[0] {
            b'+' => 1i64,
            b'-' => -1i64,
            _ => return None,
        };
        let body = &suffix[1..];
        let (offset_hour, offset_minute) = if let Some((h, m)) = body.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if body.len() == 4 {
            (
                body[..2].parse::<i64>().ok()?,
                body[2..].parse::<i64>().ok()?,
            )
        } else if body.len() == 2 {
            (body.parse::<i64>().ok()?, 0)
        } else {
            return None;
        };
        if offset_hour > 23 || offset_minute > 59 {
            return None;
        }
        Some(sign * (offset_hour * 3600 + offset_minute * 60))
    };
    let days = days_from_civil(year, month, day);
    let naive = days * 86400 + hour * 3600 + minute * 60 + second;
    Some((naive, offset_secs))
}

/// 当前本地时间 ISO 8601（秒精度），如 `2026-12-28T11:30:00`。
fn local_iso_now() -> String {
    // SAFETY: GetLocalTime 无参数，返回当前本地 SYSTEMTIME。
    let local = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    )
}

fn local_naive_now_seconds() -> i64 {
    // SAFETY: GetLocalTime 无参数，返回当前本地 SYSTEMTIME。
    let local = unsafe { GetLocalTime() };
    let days = days_from_civil(
        i64::from(local.wYear),
        i64::from(local.wMonth),
        i64::from(local.wDay),
    );
    days * 86400
        + i64::from(local.wHour) * 3600
        + i64::from(local.wMinute) * 60
        + i64::from(local.wSecond)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146097 + day_of_era - 719468
}

fn expand_environment_variables(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '%' {
            if let Some(relative_end) = chars[index + 1..].iter().position(|c| *c == '%') {
                let end = index + 1 + relative_end;
                let name: String = chars[index + 1..end].iter().collect();
                if !name.is_empty()
                    && let Ok(value) = std::env::var(&name)
                {
                    out.push_str(&value);
                    index = end + 1;
                    continue;
                }
            }
        } else if chars[index] == '$' {
            let mut end = index + 1;
            let mut name = String::new();
            if end < chars.len() && chars[end] == '{' {
                let start = end + 1;
                if let Some(close) = chars[start..].iter().position(|c| *c == '}') {
                    name = chars[start..start + close].iter().collect();
                    end = start + close + 1;
                }
            } else if end < chars.len() && (chars[end].is_ascii_alphabetic() || chars[end] == '_') {
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    name.push(chars[end]);
                    end += 1;
                }
            }
            if !name.is_empty()
                && let Ok(value) = std::env::var(&name)
            {
                out.push_str(&value);
                index = end;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn expand_user(path: &str) -> String {
    if (path == "~" || path.starts_with("~\\") || path.starts_with("~/"))
        && let Ok(profile) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
    {
        return format!("{}{}", profile, &path[1..]);
    }
    path.to_string()
}

fn absolute_path(text: &str) -> String {
    let path = Path::new(text);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::Normal(part) => normalized.push(part),
        }
    }
    let mut result = normalized.to_string_lossy().into_owned();
    if result.len() == 2 && result.as_bytes().get(1) == Some(&b':') {
        result.push('\\');
    }
    result
}

fn expand_path(path: &str) -> String {
    let expanded = expand_user(&expand_environment_variables(path));
    absolute_path(&expanded)
}

fn path_key(path: &str) -> String {
    expand_path(path).replace('/', "\\").to_lowercase()
}

#[cfg(test)]
mod scan_retry_tests {
    use super::{SCAN_RETRY_BACKOFF_MAX, scan_retry_backoff};
    use std::time::Duration;

    #[test]
    fn backoff_doubles_then_caps() {
        let base = Duration::from_secs(10);
        let expected = [10, 10, 20, 40, 80, 160, 320, 600, 600];
        for (streak, seconds) in expected.into_iter().enumerate() {
            assert_eq!(
                scan_retry_backoff(base, streak as u32),
                Duration::from_secs(seconds),
                "streak={streak}"
            );
        }
        assert_eq!(scan_retry_backoff(base, u32::MAX), SCAN_RETRY_BACKOFF_MAX);
    }

    #[test]
    fn backoff_keeps_sub_second_base() {
        let base = Duration::from_millis(200);
        assert_eq!(scan_retry_backoff(base, 1), Duration::from_millis(200));
        assert_eq!(scan_retry_backoff(base, 3), Duration::from_millis(800));
        assert_eq!(
            scan_retry_backoff(Duration::from_secs(1200), 1),
            SCAN_RETRY_BACKOFF_MAX
        );
    }
}
