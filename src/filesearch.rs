//! 文件搜索后端选择、线程调度与结果投递（FILES lane 实现）。

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::everything::{EverythingClient, format_status};
use crate::index_service::IndexService;
use crate::messages::WM_APP_FILE_RESULT;
use crate::search::normalize_text;
use crate::win::msg::{WM_APP_INDEX_SWITCHED, post_message};

/// 搜索请求防抖窗口。
const DEBOUNCE: Duration = Duration::from_millis(150);

/// 自动停用自建索引所需的连续 Everything 成功服务次数。
const AUTO_DEACTIVATE_STREAK: u32 = 2;

/// 自动启用自建索引后，距上一次自动切换至少这么久才允许自动停用（秒），
/// 避免 Everything 重建数据库时短暂不可用造成来回切换。
///
/// 冷却只约束「自动停用」方向；Everything 不可用时立即回落自建索引，不受此限制。
const AUTO_SWITCH_COOLDOWN_SECS: u64 = 10;

/// 判定本次由 Everything 服务的请求之后是否应停用自建索引。
///
/// 仅 `auto` 模式生效；需要连续 2 次请求由 Everything 成功服务（查询无错误，空结果也算成功）、
/// 距上一次自动切换至少 10 秒，且自建索引当前处于启用状态。
/// `builtin` / `everything` 模式永不自动切换。
pub fn should_deactivate_builtin(
    mode: &str,
    everything_ok: bool,
    builtin_active: bool,
    consecutive_everything: u32,
    seconds_since_last_switch: u64,
) -> bool {
    mode.eq_ignore_ascii_case("auto")
        && everything_ok
        && builtin_active
        && consecutive_everything >= AUTO_DEACTIVATE_STREAK
        && seconds_since_last_switch >= AUTO_SWITCH_COOLDOWN_SECS
}

/// 单条文件系统命中。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileHit {
    pub name: String,
    pub parent: String,
    pub is_dir: bool,
    pub is_drive: bool,
}

/// 带分数的文件命中。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScoredFile {
    pub hit: FileHit,
    pub score: i32,
    pub name_hits: Vec<usize>,
}

/// 一次文件搜索的结果批次。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileResults {
    pub seq: u64,
    pub hits: Vec<ScoredFile>,
    pub backend: Option<Backend>,
    pub status: String,
}

/// 文件搜索后端标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Everything,
    Builtin,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Everything => write!(f, "everything"),
            Self::Builtin => write!(f, "builtin"),
        }
    }
}

/// 文件搜索后端统一接口。
pub trait FileSearch: Send {
    /// 返回当前使用的后端；不可用时返回 `None`。
    fn backend(&self) -> Option<Backend>;

    /// 返回用于状态栏展示的后端状态文本。
    fn status_text(&self) -> String;

    /// 同步执行搜索，最多返回 `max_results` 条。
    fn search(&self, query: &str, max_results: usize) -> Vec<FileHit>;
}

/// Everything 查询超时并重试一次后仍失败、且没有可用自建索引时的状态文案。
pub const EVERYTHING_TIMEOUT_RETRIED_STATUS: &str =
    "Everything 查询超时（已重试），请确认 Everything 正在运行";
/// Everything 查询超时并重试一次后仍失败、本次回退到自建索引时的提示文案。
pub const EVERYTHING_TIMEOUT_FALLBACK_NOTICE: &str = "Everything 查询超时，已改用自建索引";
/// Everything 查询超时回退自建索引、且索引仍在扫描（结果可能不完整）时的提示文案。
pub const EVERYTHING_TIMEOUT_FALLBACK_SCANNING_NOTICE: &str =
    "Everything 查询超时，已改用自建索引（索引扫描中，结果可能不完整）";

/// Everything 客户端接缝：供工作线程测试注入可控的可用性与搜索结果。
#[doc(hidden)]
pub trait EverythingOps: Send {
    /// 当前 Everything 是否可用。
    fn is_available(&self) -> bool;

    /// 用于界面状态栏的 Everything 状态文字。
    fn status_text(&self) -> String;

    /// 执行 Everything 查询，失败返回错误文本。
    fn search(&self, query: &str, max_results: u32) -> Result<Vec<FileHit>, String>;

    /// 超时后重试一次（使用放宽后的超时阈值）；默认复用 `search`。
    fn retry_search(&self, query: &str, max_results: u32) -> Result<Vec<FileHit>, String> {
        self.search(query, max_results)
    }
}

impl EverythingOps for EverythingClient {
    fn is_available(&self) -> bool {
        EverythingClient::is_available(self)
    }

    fn status_text(&self) -> String {
        <EverythingClient as FileSearch>::status_text(self)
    }

    fn search(&self, query: &str, max_results: u32) -> Result<Vec<FileHit>, String> {
        EverythingClient::search_once(
            self,
            query,
            max_results,
            crate::everything::SEARCH_TIMEOUT_MS,
        )
        .map_err(|err| err.to_string())
    }

    fn retry_search(&self, query: &str, max_results: u32) -> Result<Vec<FileHit>, String> {
        EverythingClient::search_once(
            self,
            query,
            max_results,
            crate::everything::SEARCH_RETRY_TIMEOUT_MS,
        )
        .map_err(|err| err.to_string())
    }
}

/// 文件搜索工作线程句柄。可跨线程共享（`Arc<FileSearchWorker>`）。
///
/// `submit(seq, query, mode, max_results)` 在防抖 150ms 后发起搜索，
/// 结果以 `WM_APP_FILE_RESULT` 投递到 `notify_hwnd`（控制窗口）；
/// 投递成功才把 `FileResults` 所有权转移给接收方，失败由发送方释放。
/// `stop()` 发送停止信号并 join 工作线程。
#[derive(Debug)]
pub struct FileSearchWorker {
    tx: Sender<Command>,
    #[allow(dead_code)]
    state: Arc<Mutex<WorkerState>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Debug)]
struct Request {
    seq: u64,
    query: String,
    mode: String,
    max_results: usize,
}

#[derive(Debug)]
enum Command {
    Submit(Request),
    Stop,
}

#[allow(dead_code)]
#[derive(Debug, Default)]
struct WorkerState {
    backend: Option<Backend>,
    status_text: String,
    index_service: Option<Arc<IndexService>>,
    /// 工作线程最近一次处理的请求模式，供后台自动停用线程复核。
    latest_mode: String,
    /// 测试注入：自动停用线程在复核模式前等待的闸门（true 才继续）；正常为 None。
    auto_deactivate_gate: Option<Arc<AtomicBool>>,
}

impl FileSearchWorker {
    /// 创建工作线程句柄并记录结果通知窗口。
    pub fn new(notify_hwnd: isize) -> Self {
        Self::spawn(notify_hwnd, Box::new(EverythingClient::new()))
    }

    /// 使用注入的 Everything 客户端创建工作线程（测试接缝）。
    #[doc(hidden)]
    pub fn new_with_everything(notify_hwnd: isize, everything: Box<dyn EverythingOps>) -> Self {
        Self::spawn(notify_hwnd, everything)
    }

    fn spawn(notify_hwnd: isize, everything: Box<dyn EverythingOps>) -> Self {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(WorkerState::default()));
        let thread_state = Arc::clone(&state);
        let spawned = std::thread::Builder::new()
            .name("oml-file-search".to_string())
            .spawn(move || worker_loop(notify_hwnd, rx, thread_state, everything));
        let thread = match spawned {
            Ok(handle) => Some(handle),
            Err(err) => {
                crate::logging::error(&format!("创建文件搜索线程失败：{err}"));
                None
            }
        };
        Self {
            tx,
            state,
            thread: Mutex::new(thread),
        }
    }

    /// 提交一次搜索请求；每次提交都把防抖截止时间推后 150ms，只执行最新的一条。
    /// `mode` / `max_results` 来自 `Config::file_search`；结果按 `seq` 与当前查询匹配。
    pub fn submit(&self, seq: u64, query: &str, mode: &str, max_results: usize) {
        let request = Request {
            seq,
            query: query.to_string(),
            mode: mode.to_string(),
            max_results,
        };
        let _ = self.tx.send(Command::Submit(request));
    }

    /// 设置自建索引服务：传入即视自建后端可用（即使仍在扫描）；None 取消。
    pub fn set_index_service(&self, service: Option<Arc<crate::index_service::IndexService>>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.index_service = service;
    }

    /// 测试注入：自动停用线程在复核模式前先等待 `gate` 变为 true（None 取消注入）。
    #[doc(hidden)]
    pub fn set_auto_deactivate_gate_for_test(&self, gate: Option<Arc<AtomicBool>>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.auto_deactivate_gate = gate;
    }

    /// 停止工作线程并释放资源：发送停止信号 + join。可重复调用。
    pub fn stop(&self) {
        let mut guard = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = self.tx.send(Command::Stop);
        if let Some(handle) = guard.take()
            && handle.join().is_err()
        {
            crate::logging::error("文件搜索线程异常退出");
        }
    }
}

impl Drop for FileSearchWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 拆词：规范化文本（去首尾空白与零宽字符）后按空白切分。
pub fn split_terms(query: &str) -> Vec<String> {
    normalize_text(query)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// 对候选命中逐词打分（所有词都必须命中），排序并截断到 `limit`。
///
/// `name_hits` 为名字规范化（`normalize_text` + 小写）文本中的字符下标，按升序去重。
pub fn rank_file_hits(query: &str, hits: &[FileHit], limit: usize) -> Vec<ScoredFile> {
    let terms: Vec<String> = split_terms(query)
        .iter()
        .map(|term| normalize_text(term).to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() || limit == 0 {
        return Vec::new();
    }

    struct Ranked {
        scored: ScoredFile,
        name_len: usize,
        name_cf: String,
        path_cf: String,
    }

    let mut ranked: Vec<Ranked> = Vec::new();
    for hit in hits {
        let name_norm = normalize_text(&hit.name).to_lowercase();
        let parent_norm = normalize_text(&hit.parent).to_lowercase();
        let name_chars: Vec<char> = name_norm.chars().collect();
        let mut total = 0i32;
        let mut all_matched = true;
        let mut name_hits: Vec<usize> = Vec::new();
        for term in &terms {
            let Some(score) = score_file_term(term, &name_norm, &parent_norm) else {
                all_matched = false;
                break;
            };
            total += score;
            collect_name_hits(&name_chars, term, &mut name_hits);
        }
        if !all_matched {
            continue;
        }
        name_hits.sort_unstable();
        name_hits.dedup();
        ranked.push(Ranked {
            scored: ScoredFile {
                hit: hit.clone(),
                score: total,
                name_hits,
            },
            name_len: hit.name.chars().count(),
            name_cf: hit.name.to_lowercase(),
            path_cf: full_path_lower(hit),
        });
    }

    ranked.sort_by(|a, b| {
        b.scored
            .score
            .cmp(&a.scored.score)
            .then_with(|| a.scored.hit.is_dir.cmp(&b.scored.hit.is_dir))
            .then_with(|| a.name_len.cmp(&b.name_len))
            .then_with(|| a.name_cf.cmp(&b.name_cf))
            .then_with(|| a.path_cf.cmp(&b.path_cf))
    });
    ranked.truncate(limit);
    ranked.into_iter().map(|entry| entry.scored).collect()
}

/// 按配置模式与本机可用后端选择实际后端；均不可用时返回 `None`。
/// 模式比较不区分大小写；未识别的模式按 `auto` 处理。
pub fn select_backend(
    mode: &str,
    everything_available: bool,
    builtin_available: bool,
) -> Option<Backend> {
    match mode.to_ascii_lowercase().as_str() {
        "everything" => everything_available.then_some(Backend::Everything),
        "builtin" => builtin_available.then_some(Backend::Builtin),
        _ => {
            if everything_available {
                Some(Backend::Everything)
            } else if builtin_available {
                Some(Backend::Builtin)
            } else {
                None
            }
        }
    }
}

fn score_file_term(term: &str, name_l: &str, parent_l: &str) -> Option<i32> {
    let mut best: Option<i32> = None;
    if name_l.contains(term) {
        let mut score = 1000;
        if name_l.starts_with(term) {
            score += 300;
        }
        best = Some(score);
    }
    if parent_l.contains(term) {
        let path_score = 300;
        if best.is_none_or(|current| path_score > current) {
            best = Some(path_score);
        }
    }
    best
}

fn collect_name_hits(name_chars: &[char], term: &str, hits: &mut Vec<usize>) {
    let term_chars: Vec<char> = term.chars().collect();
    if term_chars.is_empty() || term_chars.len() > name_chars.len() {
        return;
    }
    for (start, window) in name_chars.windows(term_chars.len()).enumerate() {
        if window == term_chars.as_slice() {
            hits.extend(start..start + term_chars.len());
        }
    }
}

fn full_path_lower(hit: &FileHit) -> String {
    let path = if hit.parent.is_empty() {
        hit.name.clone()
    } else if hit.parent.ends_with('\\') || hit.parent.ends_with('/') {
        format!("{}{}", hit.parent, hit.name)
    } else {
        format!("{}\\{}", hit.parent, hit.name)
    };
    path.to_lowercase()
}

fn worker_loop(
    notify_hwnd: isize,
    rx: Receiver<Command>,
    state: Arc<Mutex<WorkerState>>,
    client: Box<dyn EverythingOps>,
) {
    let mut everything_streak: u32 = 0;
    let mut last_auto_switch: Option<Instant> = None;
    'outer: while let Ok(Command::Submit(mut latest)) = rx.recv() {
        let mut deadline = Instant::now() + DEBOUNCE;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if remaining.is_zero() {
                break;
            }
            match rx.recv_timeout(remaining) {
                Ok(Command::Submit(request)) => {
                    latest = request;
                    deadline = Instant::now() + DEBOUNCE;
                }
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => break 'outer,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }

        let (service, request_epoch) = {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.latest_mode.clone_from(&latest.mode);
            let service = guard.index_service.clone();
            // 执行本次查询之前先记下生命周期纪元：查询期间只要有人启用、重配或重建过索引
            // （Everything 掉线后回落、控制窗口收到探测结果后启用、用户手动启用），纪元就会变，
            // 基于这次查询的自动停用任务必须作废。不能等查询结束再取——那时取到的可能已是
            // 激活之后的新纪元，会停掉刚启用的索引。
            let request_epoch = service.as_ref().map(|service| service.lifecycle_epoch());
            (service, request_epoch)
        };
        let outcome = execute(client.as_ref(), &latest, service.as_deref());
        let now = Instant::now();
        let everything_ok = outcome.everything_ok;
        // 只有 Everything 查询真正成功（无错误）才累计；出错、回落自建索引、无后端都清零。
        if everything_ok {
            everything_streak = everything_streak.saturating_add(1);
        } else {
            everything_streak = 0;
        }
        let builtin_activated = outcome.builtin_activated;
        if builtin_activated {
            last_auto_switch = Some(now);
        }
        let results = outcome.results;
        {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.backend = results.backend;
            guard.status_text.clone_from(&results.status);
        }
        let raw = Box::into_raw(Box::new(results));
        if !post_message(notify_hwnd, WM_APP_FILE_RESULT, 0, raw as isize) {
            // SAFETY: 投递失败，所有权尚未转移给接收方，立即回收避免泄漏。
            drop(unsafe { Box::from_raw(raw) });
            crate::logging::error("投递文件搜索结果失败：PostMessageW 返回失败");
        }

        // 先把结果投递给界面，再决定是否在后台停用自建索引。
        if builtin_activated {
            // 自动启用自建索引后同样通知控制窗口刷新托盘提示。
            let _ = post_message(notify_hwnd, WM_APP_INDEX_SWITCHED, 0, 0);
        }
        let elapsed = last_auto_switch.map_or(u64::MAX, |switched| {
            now.saturating_duration_since(switched).as_secs()
        });
        let builtin_active = service
            .as_ref()
            .is_some_and(|index_service| index_service.status().active);
        if should_deactivate_builtin(
            &latest.mode,
            everything_ok,
            builtin_active,
            everything_streak,
            elapsed,
        ) && let Some(index_service) = service.clone()
        {
            last_auto_switch = Some(now);
            everything_streak = 0;
            // 用请求开始前记下的生命周期纪元：查询期间或之后只要有人启用、重配或重建过索引
            // （回落自建索引、控制窗口启用、用户手动启用、改配置），这个任务就作废，
            // 不能停掉刚启用的索引。拿不到快照时用一个不可能相等的值，让条件停用必然落空。
            let epoch = request_epoch.unwrap_or(u64::MAX);
            let mode_state = Arc::clone(&state);
            let gate = {
                let guard = mode_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.auto_deactivate_gate.clone()
            };
            let spawned = std::thread::Builder::new()
                .name("oml-auto-deactivate".to_string())
                .spawn(move || {
                    if let Some(gate) = gate {
                        while !gate.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                    // 停用前复核：用户可能已把模式切走，旧任务不能停用刚启用的自建索引。
                    let still_auto = {
                        let guard = mode_state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.latest_mode.eq_ignore_ascii_case("auto")
                    };
                    if !still_auto {
                        crate::logging::info("模式已不是 auto，跳过自动停用自建索引");
                        return;
                    }
                    if index_service.deactivate_if_unchanged(epoch) {
                        // 停用完成后再通知控制窗口刷新托盘提示。
                        let _ = post_message(notify_hwnd, WM_APP_INDEX_SWITCHED, 0, 0);
                    } else {
                        crate::logging::info("自建索引状态已变化，跳过自动停用");
                    }
                });
            match spawned {
                Ok(_) => {
                    crate::logging::info("Everything 已连续可用，自动停用自建索引");
                }
                Err(err) => {
                    crate::logging::error(&format!("创建自动停用索引线程失败：{err}"));
                }
            }
        }
    }
}

struct ExecuteOutcome {
    results: FileResults,
    builtin_activated: bool,
    /// 本次请求是否由 Everything 成功服务（查询无错误；空结果也算成功）。
    everything_ok: bool,
}

fn execute(
    client: &dyn EverythingOps,
    request: &Request,
    index_service: Option<&IndexService>,
) -> ExecuteOutcome {
    let everything_available = client.is_available();
    let builtin_configured = index_service.is_some();
    let builtin_active = index_service.is_some_and(|service| service.status().active);
    let auto_mode = request.mode.eq_ignore_ascii_case("auto");
    // Everything 不可用时立即回落自建索引，冷却不约束这个方向。
    let backend = select_backend(&request.mode, everything_available, builtin_configured);
    let Some(backend) = backend else {
        let status = if request.mode.eq_ignore_ascii_case("everything") {
            format_status(false, None)
        } else if everything_available {
            "文件索引不可用：未配置自建索引".to_string()
        } else {
            "文件索引不可用：Everything 未运行且未配置自建索引".to_string()
        };
        return ExecuteOutcome {
            results: FileResults {
                seq: request.seq,
                hits: Vec::new(),
                backend: None,
                status,
            },
            builtin_activated: false,
            everything_ok: false,
        };
    };
    let terms = split_terms(&request.query);
    match backend {
        Backend::Everything => {
            let status = if everything_available {
                client.status_text()
            } else {
                format_status(false, None)
            };
            if terms.is_empty() {
                return ExecuteOutcome {
                    results: FileResults {
                        seq: request.seq,
                        hits: Vec::new(),
                        backend: Some(Backend::Everything),
                        status,
                    },
                    builtin_activated: false,
                    everything_ok: true,
                };
            }
            let candidate_limit = request.max_results.saturating_mul(4).max(64);
            let candidate_limit = u32::try_from(candidate_limit).unwrap_or(u32::MAX);
            let search_result = match client.search(&request.query, candidate_limit) {
                Err(err) if is_everything_timeout(&err) => {
                    crate::logging::warn(&format!("Everything 查询超时，重试一次：{err}"));
                    client.retry_search(&request.query, candidate_limit)
                }
                other => other,
            };
            let (results, everything_ok) = match search_result {
                Ok(candidates) => {
                    let hits = rank_file_hits(&request.query, &candidates, request.max_results);
                    (
                        FileResults {
                            seq: request.seq,
                            hits,
                            backend: Some(Backend::Everything),
                            status,
                        },
                        true,
                    )
                }
                Err(err) => {
                    crate::logging::error(&format!("文件搜索失败：{err}"));
                    if is_everything_timeout(&err)
                        && let Some(results) =
                            timeout_builtin_fallback(request, &terms, index_service)
                    {
                        (results, false)
                    } else if is_everything_timeout(&err) {
                        (
                            FileResults {
                                seq: request.seq,
                                hits: Vec::new(),
                                backend: Some(Backend::Everything),
                                status: EVERYTHING_TIMEOUT_RETRIED_STATUS.to_string(),
                            },
                            false,
                        )
                    } else {
                        (
                            FileResults {
                                seq: request.seq,
                                hits: Vec::new(),
                                backend: Some(Backend::Everything),
                                status: err,
                            },
                            false,
                        )
                    }
                }
            };
            ExecuteOutcome {
                results,
                builtin_activated: false,
                everything_ok,
            }
        }
        Backend::Builtin => {
            let Some(service) = index_service else {
                return ExecuteOutcome {
                    results: FileResults {
                        seq: request.seq,
                        hits: Vec::new(),
                        backend: None,
                        status: "文件索引不可用：未配置自建索引".to_string(),
                    },
                    builtin_activated: false,
                    everything_ok: false,
                };
            };
            if let Err(err) = service.ensure_ready() {
                crate::logging::error(&format!("启用文件索引失败：{err}"));
                return ExecuteOutcome {
                    results: FileResults {
                        seq: request.seq,
                        hits: Vec::new(),
                        backend: Some(Backend::Builtin),
                        status: err,
                    },
                    builtin_activated: false,
                    everything_ok: false,
                };
            }
            let builtin_activated = auto_mode && !builtin_active;
            let candidates = if terms.is_empty() {
                Vec::new()
            } else {
                service.search(&terms, request.max_results)
            };
            let hits = if candidates.is_empty() {
                Vec::new()
            } else {
                rank_file_hits(&request.query, &candidates, request.max_results)
            };
            let status = builtin_status_text(&service.status());
            ExecuteOutcome {
                results: FileResults {
                    seq: request.seq,
                    hits,
                    backend: Some(Backend::Builtin),
                    status,
                },
                builtin_activated,
                everything_ok: false,
            }
        }
    }
}

fn is_everything_timeout(err: &str) -> bool {
    err == crate::everything::TIMEOUT_ERROR_MESSAGE
}

/// 超时重试仍失败后的当次回退：只在自建索引已启用时使用，不激活、不改变模式。
fn timeout_builtin_fallback(
    request: &Request,
    terms: &[String],
    index_service: Option<&IndexService>,
) -> Option<FileResults> {
    let service = index_service?;
    let status = service.status();
    if !status.active {
        return None;
    }
    if let Err(err) = service.ensure_ready() {
        crate::logging::error(&format!("启用文件索引失败：{err}"));
        return None;
    }
    let candidates = if terms.is_empty() {
        Vec::new()
    } else {
        service.search(terms, request.max_results)
    };
    // 搜索期间服务可能被停用 / 索引被关闭：返回前复核 active，失活则按超时不可用路径回退，
    // 不发布带 Builtin 标记的自建索引结果。
    let status = service.status();
    if !status.active {
        return None;
    }
    let hits = if candidates.is_empty() {
        Vec::new()
    } else {
        rank_file_hits(&request.query, &candidates, request.max_results)
    };
    Some(FileResults {
        seq: request.seq,
        hits,
        backend: Some(Backend::Builtin),
        status: timeout_fallback_notice(status.scanning).to_string(),
    })
}

/// 测试入口：直接走 Everything 超时回退路径，便于注入停用时机做确定性回归。
#[doc(hidden)]
pub fn timeout_fallback_for_test(
    seq: u64,
    query: &str,
    terms: &[String],
    max_results: usize,
    index_service: Option<&IndexService>,
) -> Option<FileResults> {
    let request = Request {
        seq,
        query: query.to_string(),
        mode: "auto".to_string(),
        max_results,
    };
    timeout_builtin_fallback(&request, terms, index_service)
}

/// 超时回退自建索引时的提示文案；索引仍在扫描时结果可能不完整，需要一并说明。
#[doc(hidden)]
pub fn timeout_fallback_notice(scanning: bool) -> &'static str {
    if scanning {
        EVERYTHING_TIMEOUT_FALLBACK_SCANNING_NOTICE
    } else {
        EVERYTHING_TIMEOUT_FALLBACK_NOTICE
    }
}

fn builtin_status_text(status: &crate::index_service::ServiceStatus) -> String {
    if status.scanning {
        format!(
            "文件索引：扫描中 {} 项",
            format_count(status.entries.max(0))
        )
    } else {
        format!("文件索引：{} 项", format_count(status.entries.max(0)))
    }
}

fn format_count(count: i64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    let remainder = digits.len() % 3;
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (index % 3 == remainder) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
