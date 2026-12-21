//! 文件搜索后端选择、线程调度与结果投递（FILES lane 实现）。

use std::fmt;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::everything::{EverythingClient, format_status};
use crate::index_service::IndexService;
use crate::messages::WM_APP_FILE_RESULT;
use crate::search::normalize_text;
use crate::win::msg::post_message;

/// 搜索请求防抖窗口。
const DEBOUNCE: Duration = Duration::from_millis(150);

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
}

impl FileSearchWorker {
    /// 创建工作线程句柄并记录结果通知窗口。
    pub fn new(notify_hwnd: isize) -> Self {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(WorkerState::default()));
        let thread_state = Arc::clone(&state);
        let spawned = std::thread::Builder::new()
            .name("oml-file-search".to_string())
            .spawn(move || worker_loop(notify_hwnd, rx, thread_state));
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

fn worker_loop(notify_hwnd: isize, rx: Receiver<Command>, state: Arc<Mutex<WorkerState>>) {
    let client = EverythingClient::new();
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

        let service = {
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.index_service.clone()
        };
        let results = execute(&client, &latest, service.as_deref());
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
    }
}

fn execute(
    client: &EverythingClient,
    request: &Request,
    index_service: Option<&IndexService>,
) -> FileResults {
    let everything_available = client.is_available();
    let builtin_available = index_service.is_some();
    let backend = select_backend(&request.mode, everything_available, builtin_available);
    let Some(backend) = backend else {
        let status = if request.mode.eq_ignore_ascii_case("everything") {
            format_status(false, None)
        } else {
            "文件索引不可用：Everything 未运行且自建索引未启用".to_string()
        };
        return FileResults {
            seq: request.seq,
            hits: Vec::new(),
            backend: None,
            status,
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
                return FileResults {
                    seq: request.seq,
                    hits: Vec::new(),
                    backend: Some(Backend::Everything),
                    status,
                };
            }
            let candidate_limit = request.max_results.saturating_mul(4).max(64);
            let candidate_limit = u32::try_from(candidate_limit).unwrap_or(u32::MAX);
            match EverythingClient::search(client, &request.query, candidate_limit) {
                Ok(candidates) => {
                    let hits = rank_file_hits(&request.query, &candidates, request.max_results);
                    FileResults {
                        seq: request.seq,
                        hits,
                        backend: Some(Backend::Everything),
                        status,
                    }
                }
                Err(err) => {
                    crate::logging::error(&format!("文件搜索失败：{err}"));
                    FileResults {
                        seq: request.seq,
                        hits: Vec::new(),
                        backend: Some(Backend::Everything),
                        status: err.to_string(),
                    }
                }
            }
        }
        Backend::Builtin => {
            let Some(service) = index_service else {
                return FileResults {
                    seq: request.seq,
                    hits: Vec::new(),
                    backend: None,
                    status: "文件索引不可用：自建索引未启用".to_string(),
                };
            };
            if let Err(err) = service.ensure_ready() {
                crate::logging::error(&format!("启用文件索引失败：{err}"));
                return FileResults {
                    seq: request.seq,
                    hits: Vec::new(),
                    backend: Some(Backend::Builtin),
                    status: err,
                };
            }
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
            FileResults {
                seq: request.seq,
                hits,
                backend: Some(Backend::Builtin),
                status,
            }
        }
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
