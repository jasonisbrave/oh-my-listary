//! 自建文件索引（indexer lane 实现）。
//!
//! 契约见 `docs/rust-design.md` §5「Pass 2 契约」；语义对照 `oml/indexer.py`。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDriveStringsW};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::core::PCWSTR;

use crate::filesearch::{FileHit, rank_file_hits};

pub const SCHEMA_VERSION: i32 = 2;
pub const INDEX_FILENAME: &str = "index.sqlite3";
pub const CANDIDATE_FACTOR: usize = 20;
pub const CANDIDATE_CAP: usize = 2000;
/// 单次 [`FileIndex::run_maintenance`] 中一个 `RescanTree` 最多枚举的目录数（不含被排除目录）。
pub const BATCH_TREE_DIR_LIMIT: usize = 200;

/// 重启扫描时等待旧线程退出的上限（与 Python 的 `START_JOIN_TIMEOUT` 一致）。
const START_JOIN_TIMEOUT: Duration = Duration::from_millis(200);
/// `close(None)` 的默认等待时间（与 Python 的 `DEFAULT_CLOSE_TIMEOUT` 一致）。
const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// 全量扫描/子树重扫攒批提交时，待写缓冲内累计的行数阈值（单位：`EntryRow` 行数，含子树根行）。
const SCAN_FLUSH_ROWS: usize = 50_000;
/// 全量扫描/子树重扫攒批提交时，待写缓冲内的目录数阈值（单位：目录个数）。
const SCAN_FLUSH_DIRS: usize = 256;
/// 批量维护锁外准备阶段累计的行数阈值（单位：`EntryRow` 行数，含子树根行）。
///
/// 超过该值就先按一个事务写完已准备的部分，再继续准备剩余操作，避免一次批处理
/// 把整个大目录树的枚举结果长期留在内存里；常规批量仍是一轮一个事务。
const MAINTENANCE_PREPARE_ROWS: usize = 500_000;
/// Windows `FILE_ATTRIBUTE_REPARSE_POINT`。
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// Windows `DRIVE_FIXED`。
const DRIVE_FIXED: u32 = 3;

const CREATE_ENTRIES_SQL: &str = "CREATE TABLE IF NOT EXISTS entries (\
path TEXT PRIMARY KEY, \
name TEXT NOT NULL, \
parent TEXT NOT NULL, \
is_dir INTEGER NOT NULL, \
bucket TEXT NOT NULL, \
name_cf TEXT NOT NULL, \
scan_id INTEGER NOT NULL DEFAULT 0)";
const CREATE_NAME_CF_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_entries_name_cf ON entries(name_cf)";
const CREATE_BUCKET_NAME_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_entries_bucket_name ON entries(bucket, name_cf)";
const CREATE_PARENT_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_entries_parent ON entries(parent)";
const CREATE_META_SQL: &str =
    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexError {
    Open(String),
    Sqlite(String),
    Rescan {
        path: String,
        message: String,
    },
    Closed,
    /// 全量扫描进行中：维护入口拒绝执行，什么都不写。
    Scanning,
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IndexError::Open(message) => write!(f, "打开索引失败：{message}"),
            IndexError::Sqlite(message) => write!(f, "索引数据库错误：{message}"),
            IndexError::Rescan { path, message } => {
                write!(f, "重扫目录失败：{path}（{message}）")
            }
            IndexError::Closed => write!(f, "索引已关闭"),
            IndexError::Scanning => write!(f, "全量扫描进行中，本次维护未执行"),
        }
    }
}

impl std::error::Error for IndexError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub entries: i64,
    pub dirs: i64,
    pub files: i64,
    pub scanning: bool,
    pub last_scan_iso: Option<String>,
    pub errors: i64,
    pub last_scan_errors: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanProgress {
    pub entries: u64,
    pub dirs: u64,
    pub files: u64,
    pub errors: u64,
}

/// 扫描进度回调：在扫描线程上调用，不得阻塞。
pub type ScanProgressCallback = Arc<dyn Fn(ScanProgress) + Send + Sync>;

pub fn is_reparse_point(st_file_attributes: u32) -> bool {
    st_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub fn default_roots() -> Vec<String> {
    let mut roots = Vec::new();
    let mut buffer = Vec::new();
    // SAFETY: 与 Win32 文档一致：第一次查询所需缓冲区长度，第二次填充 UTF-16 缓冲区。
    unsafe {
        let needed = GetLogicalDriveStringsW(None);
        if needed == 0 {
            return roots;
        }
        buffer.resize(needed as usize + 1, 0);
        let written = GetLogicalDriveStringsW(Some(&mut buffer)) as usize;
        for chunk in buffer[..written].split(|unit| *unit == 0) {
            if chunk.is_empty() {
                continue;
            }
            let drive = String::from_utf16_lossy(chunk);
            let wide: Vec<u16> = drive.encode_utf16().chain(std::iter::once(0)).collect();
            if GetDriveTypeW(PCWSTR(wide.as_ptr())) == DRIVE_FIXED {
                roots.push(drive);
            }
        }
    }
    roots
}

fn sqlite_error(error: rusqlite::Error) -> IndexError {
    IndexError::Sqlite(error.to_string())
}

fn normalize_text_without_trim(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
            )
        })
        .collect()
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

/// 展开环境变量/用户目录，转绝对路径并规范化（对应 Python `_expand_path`）。
fn expand_path(path: &str) -> String {
    let expanded = expand_user(&expand_environment_variables(path));
    absolute_path(&expanded)
}

/// 用于排除规则比较的规范化路径键（对应 Python `_path_key`）。
fn path_key(path: &str) -> String {
    expand_path(path).replace('/', "\\").to_lowercase()
}

/// 配置根范围比较用的路径键：在 [`path_key`] 基础上按 [`dirname`] 的口径统一尾随
/// 反斜杠（盘符根与 UNC 共享根保留尾随反斜杠，其余去掉）。
fn scope_key(path: &str) -> String {
    let key = path_key(path);
    let trimmed = key.trim_end_matches('\\');
    if trimmed.is_empty() {
        return key;
    }
    if is_drive_root(trimmed) || is_unc_share_root(trimmed) {
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    }
}

/// `path` 是否等于某个配置根或位于其下（比较前按 [`scope_key`] 规范化）。
fn path_within_roots(roots: &[String], path: &str) -> bool {
    let key = scope_key(path);
    roots.iter().any(|root| path_within(&key, &scope_key(root)))
}

fn path_within(path_key: &str, base_key: &str) -> bool {
    if path_key == base_key {
        return true;
    }
    let prefix = if base_key.ends_with('\\') || base_key.ends_with('/') {
        base_key.to_string()
    } else {
        format!("{base_key}\\")
    };
    path_key.starts_with(&prefix)
}

fn subtree_bounds(directory: &str) -> (String, String, String) {
    let directory = absolute_path(directory);
    let prefix = if directory.ends_with('\\') {
        directory.clone()
    } else {
        format!("{directory}\\")
    };
    let upper = format!("{prefix}\u{10ffff}");
    (directory, prefix, upper)
}

/// 严格后代（不含 `directory` 本身）的路径范围上界。
fn strict_descendant_bounds(directory: &str) -> (String, String) {
    let prefix = if directory.ends_with('\\') {
        directory.to_string()
    } else {
        format!("{directory}\\")
    };
    let upper = format!("{prefix}\u{10ffff}");
    (prefix, upper)
}

fn like_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '%' => out.push_str("\\%"),
            '_' => out.push_str("\\_"),
            other => out.push(other),
        }
    }
    out
}

fn is_unc_share_root(path: &str) -> bool {
    let mut components = Path::new(path).components();
    matches!(
        (components.next(), components.next(), components.next()),
        (
            Some(Component::Prefix(prefix)),
            Some(Component::RootDir),
            None
        ) if matches!(
            prefix.kind(),
            std::path::Prefix::UNC(_, _) | std::path::Prefix::VerbatimUNC(_, _)
        )
    )
}

fn is_drive_root(path: &str) -> bool {
    path.len() == 2 && path.as_bytes().get(1) == Some(&b':')
}

fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    if is_drive_root(trimmed) || is_unc_share_root(trimmed) {
        return format!("{trimmed}\\");
    }
    match trimmed.rfind(['\\', '/']) {
        Some(0) => trimmed[..1].to_string(),
        Some(index) => {
            let parent = &trimmed[..index];
            if is_drive_root(parent) || is_unc_share_root(parent) {
                format!("{parent}\\")
            } else {
                parent.to_string()
            }
        }
        None => String::new(),
    }
}

fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    trimmed.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

fn first_char(text: &str) -> String {
    text.chars()
        .next()
        .map(|c| c.to_string())
        .unwrap_or_default()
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

/// 返回与 Python `datetime.now().astimezone().isoformat(timespec="seconds")` 同形的本地时间。
fn local_iso_now() -> String {
    // SAFETY: GetLocalTime 无参数，返回当前本地 SYSTEMTIME。
    let local = unsafe { GetLocalTime() };
    let year = i64::from(local.wYear);
    let month = i64::from(local.wMonth);
    let day = i64::from(local.wDay);
    let hour = i64::from(local.wHour);
    let minute = i64::from(local.wMinute);
    let second = i64::from(local.wSecond);

    let local_pseudo_unix =
        days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60 + second;
    let utc_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let offset_minutes = (((local_pseudo_unix - utc_seconds) as f64) / 60.0).round() as i64;
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let absolute_minutes = offset_minutes.abs();
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{sign}{:02}:{:02}",
        absolute_minutes / 60,
        absolute_minutes % 60
    )
}

#[derive(Debug, Clone, Default)]
struct Counts {
    entries: i64,
    dirs: i64,
    files: i64,
}

#[derive(Debug, Clone)]
struct EntryRow {
    path: String,
    name: String,
    parent: String,
    is_dir: i64,
    bucket: String,
    name_cf: String,
}

struct ScanSignal {
    done: Mutex<bool>,
    changed: Condvar,
}

impl ScanSignal {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    fn finish(&self) {
        let mut done = self.done.lock().unwrap_or_else(|error| error.into_inner());
        *done = true;
        self.changed.notify_all();
    }

    fn is_done(&self) -> bool {
        *self.done.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn wait_done(&self, timeout: Option<Duration>) -> bool {
        let mut done = self.done.lock().unwrap_or_else(|error| error.into_inner());
        match timeout {
            None => {
                while !*done {
                    done = self
                        .changed
                        .wait(done)
                        .unwrap_or_else(|error| error.into_inner());
                }
                true
            }
            Some(limit) => {
                let deadline = Instant::now() + limit;
                while !*done {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let (guard, _) = self
                        .changed
                        .wait_timeout(done, remaining)
                        .unwrap_or_else(|error| error.into_inner());
                    done = guard;
                }
                true
            }
        }
    }
}

struct ThreadSlot {
    signal: Arc<ScanSignal>,
    handle: Option<JoinHandle<()>>,
}

struct State {
    conn: Option<Connection>,
    stop: Arc<AtomicBool>,
    scanning: bool,
    errors: i64,
    last_scan_errors: i64,
    last_scan_iso: Option<String>,
    latest_scan_id: i64,
    /// 最近一次成功完成的全量扫描号；没有完成过为 0。
    completed_scan_id: i64,
    counts: Counts,
    latest_signal: Option<Arc<ScanSignal>>,
    threads: Vec<ThreadSlot>,
}

struct Shared {
    roots: Vec<String>,
    exclude_names: HashSet<String>,
    exclude_paths: Vec<String>,
    state: Mutex<State>,
    /// 当前扫描的取消标志镜像，供 `cancel_scan` 在状态锁被批处理持有期间无锁置位。
    stop: Mutex<Arc<AtomicBool>>,
}

impl Shared {
    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn is_excluded_path(&self, path_key: &str) -> bool {
        self.exclude_paths
            .iter()
            .any(|base| path_within(path_key, base))
    }

    fn is_path_excluded(&self, path: &str) -> bool {
        if self.is_excluded_path(&path_key(path)) {
            return true;
        }
        let normalized = expand_path(path);
        for part in normalized.replace('/', "\\").split('\\') {
            if part.is_empty() || (part.chars().count() == 2 && part.ends_with(':')) {
                continue;
            }
            let name_key = normalize_text_without_trim(part).trim().to_lowercase();
            if !name_key.is_empty() && self.exclude_names.contains(&name_key) {
                return true;
            }
        }
        false
    }
}

/// 一次批量维护里的一条操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintOp {
    /// 目录还在：对目录内容做差量重扫；目录已不存在：删掉它下面的行
    RescanDir(String),
    /// 删掉这个路径（含它下面的所有行）
    RemoveSubtree(String),
    /// 重扫整棵子树；路径不在任何配置根范围内（不等于也不是某配置根的子路径）时为
    /// 空操作：不枚举、不写根行、不删任何行，仍计入 [`MaintOutcome::done`]
    RescanTree(String),
}

/// 批量维护的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintOutcome {
    /// 处理成功的路径，顺序与入参一致
    pub done: Vec<String>,
    /// 枚举失败等原因没处理成的路径（它的行保持原样）
    pub failed: Vec<String>,
    /// 子树太大、留给调用方单独处理的路径（本次没改它的行）
    pub deferred: Vec<String>,
}

pub struct FileIndex {
    shared: Arc<Shared>,
}

/// 测试钩子类型（`#[doc(hidden)]`，仅 `tests/index_gate_*.rs` 使用）。
#[doc(hidden)]
pub type IndexTestHook = Arc<dyn Fn() + Send + Sync>;

/// 测试钩子：在 `FileIndex::open` 入口调用，默认 `None` 时零开销。
#[doc(hidden)]
pub static OPEN_HOOK: Mutex<Option<IndexTestHook>> = Mutex::new(None);

/// 测试钩子：在 `collect_directory` 入口调用，默认 `None` 时零开销。
#[doc(hidden)]
pub static ENUM_HOOK: Mutex<Option<IndexTestHook>> = Mutex::new(None);

/// 测试钩子：全量扫描清理候选算完、删除前调用，默认 `None` 时零开销。
#[doc(hidden)]
pub static CLEANUP_HOOK: Mutex<Option<IndexTestHook>> = Mutex::new(None);

fn run_test_hook(hook: &Mutex<Option<IndexTestHook>>) {
    let callback = hook
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(callback) = callback {
        callback();
    }
}

impl FileIndex {
    pub fn open(
        data_dir: &Path,
        roots: Option<&[String]>,
        exclude_names: &[String],
        exclude_paths: &[String],
    ) -> Result<FileIndex, IndexError> {
        run_test_hook(&OPEN_HOOK);
        let resolved_roots: Vec<String> = match roots {
            Some(items) if !items.is_empty() => items
                .iter()
                .filter(|root| !root.trim().is_empty())
                .map(|root| expand_path(root))
                .collect(),
            _ => default_roots(),
        };
        let resolved_exclude_names: HashSet<String> = exclude_names
            .iter()
            .filter(|name| !name.trim().is_empty())
            .map(|name| normalize_text_without_trim(name).trim().to_lowercase())
            .collect();
        let resolved_exclude_paths: Vec<String> = exclude_paths
            .iter()
            .filter(|path| !path.trim().is_empty())
            .map(|path| path_key(path))
            .collect();

        let initial_stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            roots: resolved_roots,
            exclude_names: resolved_exclude_names,
            exclude_paths: resolved_exclude_paths,
            state: Mutex::new(State {
                conn: None,
                stop: Arc::clone(&initial_stop),
                scanning: false,
                errors: 0,
                last_scan_errors: 0,
                last_scan_iso: None,
                latest_scan_id: 0,
                completed_scan_id: 0,
                counts: Counts::default(),
                latest_signal: None,
                threads: Vec::new(),
            }),
            stop: Mutex::new(initial_stop),
        });

        fs::create_dir_all(data_dir).map_err(|error| IndexError::Open(error.to_string()))?;
        let db_path = data_dir.join(INDEX_FILENAME);
        let conn =
            Connection::open(&db_path).map_err(|error| IndexError::Open(error.to_string()))?;
        conn.busy_timeout(Duration::from_secs(30))
            .map_err(sqlite_error)?;
        initialize_schema(&conn).map_err(sqlite_error)?;

        let errors = read_meta(&conn, "last_errors")
            .map_err(sqlite_error)?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let last_scan_errors = read_meta(&conn, "last_scan_errors")
            .map_err(sqlite_error)?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let latest_scan_id = read_meta(&conn, "scan_id")
            .map_err(sqlite_error)?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let last_scan_iso = read_meta(&conn, "last_scan_iso").map_err(sqlite_error)?;

        {
            let mut state = shared.lock_state();
            state.conn = Some(conn);
            state.errors = errors;
            state.last_scan_errors = last_scan_errors;
            state.latest_scan_id = latest_scan_id;
            // 库里有完成时间就认为最近一次扫描已完成；服务层重新启用时总会再强制扫描。
            state.completed_scan_id = if last_scan_iso.is_some() {
                latest_scan_id
            } else {
                0
            };
            state.last_scan_iso = last_scan_iso;
            refresh_counts_locked(&mut state).map_err(sqlite_error)?;
        }

        Ok(FileIndex { shared })
    }

    pub fn start_scan(
        &self,
        rebuild: bool,
        progress: Option<ScanProgressCallback>,
    ) -> Result<(), IndexError> {
        let _ = rebuild;
        let old_signal = {
            let state = self.shared.lock_state();
            if state.conn.is_none() {
                return Err(IndexError::Closed);
            }
            let old = state.latest_signal.clone();
            if old.as_ref().is_some_and(|signal| !signal.is_done()) {
                state.stop.store(true, Ordering::SeqCst);
            }
            old
        };
        if let Some(signal) = old_signal
            && !signal.is_done()
        {
            signal.wait_done(Some(START_JOIN_TIMEOUT));
        }

        let mut state = self.shared.lock_state();
        if state.conn.is_none() {
            return Err(IndexError::Closed);
        }
        state.latest_scan_id += 1;
        let scan_id = state.latest_scan_id;
        {
            let conn = state.conn.as_ref().expect("连接已检查");
            conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('scan_id', ?1)",
                params![scan_id.to_string()],
            )
            .map_err(sqlite_error)?;
        }
        let stop = Arc::new(AtomicBool::new(false));
        state.stop = Arc::clone(&stop);
        *self
            .shared
            .stop
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Arc::clone(&stop);
        state.scanning = true;
        state.errors = 0;
        let signal = Arc::new(ScanSignal::new());
        state.latest_signal = Some(Arc::clone(&signal));
        reap_finished_threads(&mut state);

        let shared = Arc::clone(&self.shared);
        let worker_signal = Arc::clone(&signal);
        let worker_stop = Arc::clone(&stop);
        let spawned = thread::Builder::new()
            .name("oml-index-scan".to_string())
            .spawn(move || {
                scan_worker_entry(shared, scan_id, progress, worker_stop, worker_signal);
            });
        match spawned {
            Ok(handle) => {
                state.threads.push(ThreadSlot {
                    signal,
                    handle: Some(handle),
                });
                Ok(())
            }
            Err(error) => {
                state.scanning = false;
                signal.finish();
                Err(IndexError::Sqlite(format!("启动扫描线程失败：{error}")))
            }
        }
    }

    pub fn cancel_scan(&self) {
        let stop = self
            .shared
            .stop
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        stop.store(true, Ordering::SeqCst);
    }

    pub fn wait_idle(&self, timeout: Option<Duration>) -> bool {
        let signal = self.shared.lock_state().latest_signal.clone();
        if let Some(signal) = signal
            && !signal.wait_done(timeout)
        {
            return false;
        }
        !self.shared.lock_state().scanning
    }

    pub fn is_path_excluded(&self, path: &str) -> bool {
        self.shared.is_path_excluded(path)
    }

    pub fn stats(&self) -> IndexStats {
        let state = self.shared.lock_state();
        if state.conn.is_none() {
            return IndexStats::default();
        }
        IndexStats {
            entries: state.counts.entries,
            dirs: state.counts.dirs,
            files: state.counts.files,
            scanning: state.scanning,
            last_scan_iso: state.last_scan_iso.clone(),
            errors: state.errors,
            last_scan_errors: state.last_scan_errors,
        }
    }

    /// 最近一次**成功完成**的全量扫描号；没有完成过（或连接已关闭）时为 0。
    ///
    /// 扫描号在每次启动全量扫描时递增。服务层记下「启动之后」的扫描号，
    /// `completed_scan_id() >= 那个号` 就表示那次扫描或取代它的更新扫描已经成功完成；
    /// 被取消、被取代或出错的扫描不会推进它。
    pub fn completed_scan_id(&self) -> i64 {
        let state = self.shared.lock_state();
        if state.conn.is_none() {
            return 0;
        }
        state.completed_scan_id
    }

    /// 最近一次**分配**的全量扫描号（包括还没完成、已取消、出错的）；连接已关闭时为 0。
    ///
    /// 服务层用它给「维护批次被丢弃后的补扫」定下界：只有在这次丢弃**之后**才启动的扫描
    /// 才可能包含被丢弃的变化，所以补偿要等 `completed_scan_id()` 越过这里读到的号。
    pub fn latest_scan_id(&self) -> i64 {
        let state = self.shared.lock_state();
        if state.conn.is_none() {
            return 0;
        }
        state.latest_scan_id
    }

    /// 测试接缝：自数据库连接打开以来累计的 SQLite 行改动数（`total_changes()`）。
    #[doc(hidden)]
    pub fn total_changes(&self) -> u64 {
        let state = self.shared.lock_state();
        state
            .conn
            .as_ref()
            .map(|conn| conn.total_changes())
            .unwrap_or(0)
    }

    /// 设置持久化的「需要扫描」标记（`meta.scan_requested`）：停用或退出时若还有未落盘的
    /// 变化，服务层置位；下次打开后 [`FileIndex::scan_requested`] 为真，服务层据此发起一次
    /// 非强制扫描并在完成后清除。索引已关闭时返回 [`IndexError::Closed`]。
    pub fn set_scan_requested(&self, requested: bool) -> Result<(), IndexError> {
        let state = self.shared.lock_state();
        let conn = state.conn.as_ref().ok_or(IndexError::Closed)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('scan_requested', ?1)",
            params![if requested { "1" } else { "0" }],
        )
        .map_err(sqlite_error)?;
        Ok(())
    }

    /// 读取持久化的「需要扫描」标记；索引已关闭时返回 `false`。
    pub fn scan_requested(&self) -> bool {
        let state = self.shared.lock_state();
        let Some(conn) = state.conn.as_ref() else {
            return false;
        };
        matches!(read_meta(conn, "scan_requested"), Ok(Some(ref value)) if value == "1")
    }

    /// 重扫单个目录，使其直接子项与磁盘一致，返回重扫后的直接子项数。
    ///
    /// 锁内只写差异（不整批删除再整批插入）：
    /// - 新增路径插入（带当前扫描号）；消失路径删除；`is_dir` 变化的行原地更新；
    /// - 其余行的 `rowid`、字段与 `scan_id` 保持不变，不做逐行盖扫描号。
    ///
    /// 不变量：
    /// - 重扫完成后，`parent` 等于该目录的行恰好等于本次枚举到的子项，逐字段相同；
    ///   新插入行带当前扫描号，未变化行的扫描号保留原值；
    /// - 子项没有变化时不产生任何页写入（行的 `rowid` 不变；整批删除再插入会改变 `rowid`）；
    /// - 目录枚举仍在锁外；数据库读写都在 `lock_state()` 下；不引入重入；
    /// - 全量扫描进行中入口直接返回 [`IndexError::Scanning`]；枚举完成后若扫描代次已变化
    ///   （只可能是新启动的全量扫描）也返回 [`IndexError::Scanning`]，同代取消仍返回
    ///   [`IndexError::Rescan`]。
    pub fn rescan_dir(&self, path: &str) -> Result<usize, IndexError> {
        let directory = expand_path(path);
        let (scan_id, stop) = {
            let state = self.shared.lock_state();
            if state.conn.is_none() {
                return Err(IndexError::Closed);
            }
            if state.scanning {
                return Err(IndexError::Scanning);
            }
            (state.latest_scan_id, Arc::clone(&state.stop))
        };
        let collected =
            if self.shared.is_path_excluded(&directory) || !Path::new(&directory).is_dir() {
                Collected::default()
            } else {
                collect_directory(&self.shared, &directory, Some(&stop))
            };
        let mut state = self.shared.lock_state();
        if state.conn.is_none() {
            return Err(IndexError::Closed);
        }
        if state.latest_scan_id != scan_id {
            return Err(IndexError::Scanning);
        }
        if stop.load(Ordering::SeqCst) || collected.cancelled {
            return Err(IndexError::Rescan {
                path: directory,
                message: "目录枚举未完成或已取消，已保留旧索引".to_string(),
            });
        }
        if !collected.completed {
            return Err(IndexError::Rescan {
                path: directory,
                message: "目录枚举未完成，已保留旧索引".to_string(),
            });
        }
        let new_rows = collected.rows;
        let new_count = new_rows.len() as i64;
        let new_dirs = collected.dirs_inc;
        let (old_count, old_dirs) = {
            let conn = state.conn.as_ref().expect("连接已检查");
            Self::apply_rescan_delta(conn, &directory, &new_rows, scan_id).map_err(sqlite_error)?
        };
        state.counts.entries += new_count - old_count;
        state.counts.dirs += new_dirs - old_dirs;
        state.counts.files += (new_count - new_dirs) - (old_count - old_dirs);
        Ok(new_count as usize)
    }

    /// 在已持有状态锁与连接的前提下，把 `directory` 的直接子项按差量写入数据库。
    ///
    /// 返回改造前由 `COUNT/SUM` 得到的（旧子项数, 旧目录数），供调用方复用原有计数公式。
    fn apply_rescan_delta(
        conn: &Connection,
        directory: &str,
        new_rows: &[EntryRow],
        scan_id: i64,
    ) -> rusqlite::Result<(i64, i64)> {
        let tx = conn.unchecked_transaction()?;
        let result = Self::apply_rescan_delta_in_tx(&tx, directory, new_rows, scan_id)?;
        tx.commit()?;
        Ok(result)
    }

    /// 在调用方已开启的事务内按差量写入一个目录的直接子项。
    fn apply_rescan_delta_in_tx(
        conn: &Connection,
        directory: &str,
        new_rows: &[EntryRow],
        scan_id: i64,
    ) -> rusqlite::Result<(i64, i64)> {
        let mut existing: HashMap<String, bool> = HashMap::new();
        {
            let mut statement = conn.prepare("SELECT path, is_dir FROM entries WHERE parent=?1")?;
            let rows = statement.query_map(params![directory], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
            })?;
            for row in rows {
                let (path, is_dir) = row?;
                existing.insert(path, is_dir);
            }
        }
        let mut old_count = existing.len() as i64;
        let mut old_dirs = existing.values().filter(|is_dir| **is_dir).count() as i64;

        let mut to_insert: Vec<EntryRow> = Vec::new();
        let mut to_flip: Vec<(String, i64)> = Vec::new();
        let mut dirs_losing_old_rows: Vec<String> = Vec::new();
        for row in new_rows {
            match existing.remove(&row.path) {
                None => to_insert.push(row.clone()),
                Some(is_dir) if is_dir == (row.is_dir != 0) => {}
                Some(was_dir) => {
                    if was_dir {
                        dirs_losing_old_rows.push(row.path.clone());
                    }
                    to_flip.push((row.path.clone(), row.is_dir));
                }
            }
        }
        let to_delete: Vec<(String, bool)> = existing.into_iter().collect();
        for (path, was_dir) in &to_delete {
            if *was_dir {
                dirs_losing_old_rows.push(path.clone());
            }
        }

        // 旧值是目录的行被删除或从目录变成文件时，严格后代一并删除，避免提前退出
        // （取消等）留下孤儿行；计数按实际删除的后代行调整。
        for directory in &dirs_losing_old_rows {
            let (prefix, upper) = strict_descendant_bounds(directory);
            let (desc_count, desc_dirs) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0) \
                 FROM entries WHERE path >= ?1 AND path < ?2",
                params![prefix, upper],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?;
            conn.execute(
                "DELETE FROM entries WHERE path >= ?1 AND path < ?2",
                params![prefix, upper],
            )?;
            old_count += desc_count;
            old_dirs += desc_dirs;
        }

        for (path, _) in &to_delete {
            conn.execute("DELETE FROM entries WHERE path=?1", params![path])?;
        }
        for (path, is_dir) in &to_flip {
            conn.execute(
                "UPDATE entries SET is_dir=?1 WHERE path=?2",
                params![is_dir, path],
            )?;
        }
        if !to_insert.is_empty() {
            insert_entries(conn, &to_insert, scan_id)?;
        }
        Ok((old_count, old_dirs))
    }
}

/// 待写缓冲中的一个目录及其枚举结果；`root_row` 仅保留给 `rescan_tree` 的子树根行。
struct PendingScanDir {
    directory: String,
    rows: Vec<EntryRow>,
    new_dirs: i64,
    root_row: Option<EntryRow>,
}

/// 在一个事务里写完缓冲中的全部目录，提交成功后一次性更新内存计数。
///
/// 返回值/计数保持与逐目录调用 `apply_rescan_delta_in_tx`（以及根行差量）一致；
/// 提交失败时不会修改 `counts`，缓冲会被调用方放弃并由整次扫描报错。
fn flush_pending_scan_dirs(
    conn: &Connection,
    scan_id: i64,
    pending: &mut Vec<PendingScanDir>,
    counts: &mut Counts,
) -> rusqlite::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let mut next_counts = counts.clone();
    let tx = conn.unchecked_transaction()?;
    for item in pending.iter() {
        let (root_entries_delta, root_dirs_delta) = if let Some(row) = item.root_row.as_ref() {
            apply_root_row_delta_in_tx(&tx, row, scan_id)?
        } else {
            (0, 0)
        };
        let new_count = item.rows.len() as i64;
        let new_dirs = item.new_dirs;
        let (old_count, old_dirs) =
            FileIndex::apply_rescan_delta_in_tx(&tx, &item.directory, &item.rows, scan_id)?;
        next_counts.entries =
            (next_counts.entries + root_entries_delta + new_count - old_count).max(0);
        next_counts.dirs = (next_counts.dirs + root_dirs_delta + new_dirs - old_dirs).max(0);
        next_counts.files =
            (next_counts.files + (root_entries_delta - root_dirs_delta) + (new_count - new_dirs)
                - (old_count - old_dirs))
                .max(0);
    }
    tx.commit()?;
    pending.clear();
    *counts = next_counts;
    Ok(())
}

/// 把 `rescan_tree` 缓冲的目录在一个事务里提交；取消退出前也用它保住已枚举完的部分。
fn flush_rescan_pending(
    shared: &Shared,
    scan_id: i64,
    pending: &mut Vec<PendingScanDir>,
    pending_rows: &mut usize,
) -> Result<(), IndexError> {
    if pending.is_empty() {
        *pending_rows = 0;
        return Ok(());
    }
    let mut state = shared.lock_state();
    if state.latest_scan_id != scan_id {
        pending.clear();
        *pending_rows = 0;
        return Ok(());
    }
    if state.conn.is_none() {
        pending.clear();
        *pending_rows = 0;
        return Err(IndexError::Closed);
    }
    let mut counts = state.counts.clone();
    {
        let conn = state.conn.as_ref().expect("连接已检查");
        flush_pending_scan_dirs(conn, scan_id, pending, &mut counts).map_err(sqlite_error)?;
    }
    state.counts = counts;
    *pending_rows = 0;
    Ok(())
}

impl FileIndex {
    pub fn remove_subtree(&self, path: &str) -> Result<(usize, usize), IndexError> {
        let directory = expand_path(path);
        let mut state = self.shared.lock_state();
        let conn = state.conn.as_ref().ok_or(IndexError::Closed)?;
        let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
        let (old_count, old_dirs) = remove_subtree_in_tx(&tx, &directory).map_err(sqlite_error)?;
        tx.commit().map_err(sqlite_error)?;
        state.counts.entries = (state.counts.entries - old_count).max(0);
        state.counts.dirs = (state.counts.dirs - old_dirs).max(0);
        state.counts.files = (state.counts.files - (old_count - old_dirs)).max(0);
        Ok((old_count as usize, old_dirs as usize))
    }

    /// 在入口处已捕获扫描代次的前提下删除子树：若期间开始了新的全量扫描（扫描中或扫描号变化），
    /// 返回 [`IndexError::Scanning`] 且不写库。
    fn remove_subtree_for_scan(
        &self,
        path: &str,
        scan_id: i64,
    ) -> Result<(usize, usize), IndexError> {
        let directory = expand_path(path);
        let mut state = self.shared.lock_state();
        if state.conn.is_none() {
            return Err(IndexError::Closed);
        }
        if state.scanning || state.latest_scan_id != scan_id {
            return Err(IndexError::Scanning);
        }
        let (old_count, old_dirs) = {
            let conn = state.conn.as_ref().expect("连接已检查");
            let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
            let (old_count, old_dirs) =
                remove_subtree_in_tx(&tx, &directory).map_err(sqlite_error)?;
            tx.commit().map_err(sqlite_error)?;
            (old_count, old_dirs)
        };
        state.counts.entries = (state.counts.entries - old_count).max(0);
        state.counts.dirs = (state.counts.dirs - old_dirs).max(0);
        state.counts.files = (state.counts.files - (old_count - old_dirs)).max(0);
        Ok((old_count as usize, old_dirs as usize))
    }

    /// 扫描代次已被新启动的全量扫描取代时返回 [`IndexError::Scanning`]，否则保留原来的
    /// 取消/失败错误。
    fn superseded_or_rescan_error(&self, scan_id: i64, path: &str, message: &str) -> IndexError {
        let superseded = {
            let state = self.shared.lock_state();
            state.latest_scan_id != scan_id
        };
        if superseded {
            IndexError::Scanning
        } else {
            IndexError::Rescan {
                path: path.to_string(),
                message: message.to_string(),
            }
        }
    }

    /// 维护入口专用：准备/取消阶段捕获的 `Rescan` 错误若发生在扫描代次已被新全量扫描
    /// 取代之后，改写为 [`IndexError::Scanning`]；其他错误保持原样。
    fn maint_error_if_superseded(&self, scan_id: i64, error: IndexError) -> IndexError {
        if matches!(error, IndexError::Rescan { .. }) {
            let superseded = {
                let state = self.shared.lock_state();
                state.latest_scan_id != scan_id
            };
            if superseded {
                return IndexError::Scanning;
            }
        }
        error
    }

    /// 重扫一棵子树：枚举在锁外，按组在锁内提交差量，结束后清理该子树的失效行。
    ///
    /// 完成的目录先攒入待写缓冲；缓冲内行数达到 [`SCAN_FLUSH_ROWS`] 或目录数达到
    /// [`SCAN_FLUSH_DIRS`]（或枚举结束/取消退出）时，用一个事务把缓冲中的目录逐个
    /// [`Self::apply_rescan_delta_in_tx`] 写完并更新 `state.counts`。同代取消（stop 置位）
    /// 时先提交已枚举完的缓冲再退出，枚举到一半的目录丢弃；子树根自己的行不存在时插入，
    /// 存在且各字段相同就不写。失败目录的行保留；排除路径与 reparse point 根仍交给
    /// `remove_subtree`。全量扫描进行中入口直接返回 [`IndexError::Scanning`]；枚举或清理
    /// 阶段发现扫描代次已变化（只可能是新启动的全量扫描）也返回 [`IndexError::Scanning`]
    /// 且不再写入，同代取消仍返回 [`IndexError::Rescan`]。返回值仍是与改造前相同口径的
    /// “本次枚举到的新增/有效行数”（成功完成目录的直接子项行 + 子树根行，减去失败目录
    /// 自身的行）。
    ///
    /// `path` 不在任何配置根范围内（既不等于某个配置根，也不在它下面；比较用
    /// [`path_key`] 规范化，UNC 共享根的尾随反斜杠与 [`dirname`] 口径一致）时为空操作：
    /// 不枚举、不写根行、不删任何行，返回 `Ok(0)`。
    pub fn rescan_tree(&self, path: &str) -> Result<usize, IndexError> {
        let root_path = expand_path(path);
        let (scan_id, stop) = {
            let state = self.shared.lock_state();
            if state.conn.is_none() {
                return Err(IndexError::Closed);
            }
            if state.scanning {
                return Err(IndexError::Scanning);
            }
            (state.latest_scan_id, Arc::clone(&state.stop))
        };
        if !path_within_roots(&self.shared.roots, &root_path) {
            return Ok(0);
        }
        if self.shared.is_path_excluded(&root_path) || !Path::new(&root_path).is_dir() {
            self.remove_subtree_for_scan(&root_path, scan_id)?;
            return Ok(0);
        }

        let root_key = scope_key(&root_path);
        let configured_roots: HashSet<String> = self
            .shared
            .roots
            .iter()
            .map(|root| scope_key(root))
            .collect();
        let mut root_row: Option<EntryRow> = None;
        if !configured_roots.contains(&root_key) {
            let metadata = fs::symlink_metadata(&root_path).map_err(|_| {
                self.superseded_or_rescan_error(
                    scan_id,
                    &root_path,
                    "无法读取子树根目录信息，已保留旧索引",
                )
            })?;
            use std::os::windows::fs::MetadataExt;
            if is_reparse_point(metadata.file_attributes()) {
                self.remove_subtree_for_scan(&root_path, scan_id)?;
                return Ok(0);
            }
            let name = basename(&root_path);
            let name_key = normalize_text_without_trim(&name).to_lowercase();
            if !name.is_empty() && !self.shared.exclude_names.contains(&name_key) {
                let parent = dirname(&root_path);
                root_row = Some(EntryRow {
                    path: root_path.clone(),
                    name,
                    parent,
                    is_dir: 1,
                    bucket: first_char(&name_key),
                    name_cf: name_key,
                });
            }
        }
        let root_row_returned = i64::from(root_row.is_some());

        let mut failed_dirs: Vec<String> = Vec::new();
        let mut errors_found: i64 = 0;
        let mut enumerated_rows: i64 = 0;
        let mut pending: Vec<PendingScanDir> = Vec::new();
        let mut pending_rows: usize = 0;
        let mut stack = vec![root_path.clone()];
        while let Some(directory) = stack.pop() {
            if self.shared.is_excluded_path(&path_key(&directory)) {
                continue;
            }
            let collected = collect_directory(&self.shared, &directory, Some(&stop));
            errors_found += collected.errors;
            if collected.cancelled || stop.load(Ordering::SeqCst) {
                flush_rescan_pending(&self.shared, scan_id, &mut pending, &mut pending_rows)?;
                let message = if directory == root_path {
                    "目录枚举未完成，已保留旧索引"
                } else {
                    "目录枚举未完成或已取消，已保留未处理部分旧索引"
                };
                return Err(self.superseded_or_rescan_error(scan_id, &root_path, message));
            }
            if !collected.completed {
                if directory == root_path {
                    return Err(IndexError::Rescan {
                        path: root_path,
                        message: "目录枚举未完成，已保留旧索引".to_string(),
                    });
                }
                failed_dirs.push(directory);
                continue;
            }

            let allowed = {
                let state = self.shared.lock_state();
                if state.conn.is_none() {
                    return Err(IndexError::Closed);
                }
                state.latest_scan_id == scan_id && !stop.load(Ordering::SeqCst)
            };
            if !allowed {
                flush_rescan_pending(&self.shared, scan_id, &mut pending, &mut pending_rows)?;
                return Err(self.superseded_or_rescan_error(
                    scan_id,
                    &root_path,
                    "目录枚举未完成或已取消，已保留未处理部分旧索引",
                ));
            }
            let new_count = collected.rows.len() as i64;
            let new_dirs = collected.dirs_inc;
            let root_for_dir = if directory == root_path {
                root_row.take()
            } else {
                None
            };
            pending_rows += collected.rows.len() + usize::from(root_for_dir.is_some());
            enumerated_rows += new_count;
            pending.push(PendingScanDir {
                directory,
                rows: collected.rows,
                new_dirs,
                root_row: root_for_dir,
            });
            if pending_rows >= SCAN_FLUSH_ROWS || pending.len() >= SCAN_FLUSH_DIRS {
                flush_rescan_pending(&self.shared, scan_id, &mut pending, &mut pending_rows)?;
            }
            stack.extend(collected.subdirs);
        }
        flush_rescan_pending(&self.shared, scan_id, &mut pending, &mut pending_rows)?;

        let (directory, _, upper) = subtree_bounds(&root_path);
        let invalid = match collect_invalid_paths(
            &self.shared,
            Some((directory.as_str(), upper.as_str())),
            Some(&directory),
            scan_id,
            &stop,
        )? {
            Some(paths) => paths,
            None => {
                return Err(self.superseded_or_rescan_error(
                    scan_id,
                    &root_path,
                    "目录枚举未完成或已取消，已保留未处理部分旧索引",
                ));
            }
        };
        let mut deleted_count = 0i64;
        let mut deleted_dirs = 0i64;
        let mut state = self.shared.lock_state();
        if state.conn.is_none() {
            return Err(IndexError::Closed);
        }
        if state.latest_scan_id != scan_id {
            return Err(IndexError::Scanning);
        }
        if stop.load(Ordering::SeqCst) {
            return Err(IndexError::Rescan {
                path: root_path,
                message: "目录枚举未完成或已取消，已保留未处理部分旧索引".to_string(),
            });
        }
        if !invalid.is_empty() {
            let conn = state.conn.as_ref().expect("连接已检查");
            let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
            let (count, dirs) = delete_invalid_candidates_in_tx(
                &tx,
                &self.shared,
                Some(directory.as_str()),
                &invalid,
            )
            .map_err(sqlite_error)?;
            tx.commit().map_err(sqlite_error)?;
            deleted_count = count;
            deleted_dirs = dirs;
        }
        state.counts.entries = (state.counts.entries - deleted_count).max(0);
        state.counts.dirs = (state.counts.dirs - deleted_dirs).max(0);
        state.counts.files = (state.counts.files - (deleted_count - deleted_dirs)).max(0);
        if !failed_dirs.is_empty() || errors_found > 0 {
            state.errors += errors_found.max(1);
        }
        drop(state);
        if deleted_count > 0 {
            crate::logging::info(&format!(
                "索引清理：子树 {} 删除 {deleted_count} 条失效行（其中目录 {deleted_dirs} 个）",
                root_path
            ));
        }
        let inserted_count = enumerated_rows + root_row_returned - failed_dirs.len() as i64;
        Ok(inserted_count.max(0) as usize)
    }

    /// 批量执行维护操作：文件系统枚举在状态锁外完成，锁内只读旧行、写差异并提交。
    ///
    /// - `ops` 为空时直接返回，不开事务、不写库；
    /// - 所有文件系统访问（`Path::is_dir`、`collect_directory`、子树遍历、`symlink_metadata`）
    ///   都在状态锁外完成，搜索等读请求只在写事务期间等待；锁内只读旧行、写差异、提交；
    /// - 常规情况下整批一个事务；准备阶段累计行数达到 [`MAINTENANCE_PREPARE_ROWS`] 时，
    ///   先把已准备的部分按锁内流程写完提交，再继续准备剩下的操作（极端大的批退化成少数
    ///   几个事务）；`RescanTree` 的准备量仍受 [`BATCH_TREE_DIR_LIMIT`] 个目录约束；
    /// - 成功操作进入 `done`（顺序与入参一致），枚举失败的进 `failed` 且行保持原样，
    ///   超限子树进 `deferred` 且本次不改它的行；
    /// - 全量扫描进行中（`state.scanning`）时入口直接返回 [`IndexError::Scanning`]，不读
    ///   文件系统、不写库；准备完成、进入写库前若发现扫描代次已变化（只可能是新启动的
    ///   全量扫描），同样返回 [`IndexError::Scanning`] 且不写入该批；服务层保证全量扫描
    ///   期间不调用维护入口、扫描结束后重试；
    /// - 同代扫描的取消：准备阶段遇到 `stop` 置位立即返回取消错误（未达到行数上限时一行
    ///   都没写；已因行数上限提交的批次保留）；锁内复查到 `stop` 时当前批次整批回滚；
    ///   若复查发现扫描号已变化则按上一条返回 [`IndexError::Scanning`]；
    /// - 准备与写库之间到达的文件系统变更由目录监听触发的下一批维护补上，和
    ///   [`FileIndex::rescan_dir`] 把枚举放在锁外的论证一样。
    pub fn run_maintenance(&self, ops: &[MaintOp]) -> Result<MaintOutcome, IndexError> {
        let mut outcome = MaintOutcome::default();
        let (scan_id, stop) = {
            let state = self.shared.lock_state();
            if state.conn.is_none() {
                return Err(IndexError::Closed);
            }
            if state.scanning {
                return Err(IndexError::Scanning);
            }
            (state.latest_scan_id, Arc::clone(&state.stop))
        };
        if ops.is_empty() {
            return Ok(outcome);
        }

        let mut prepared: Vec<PreparedOp> = Vec::with_capacity(ops.len());
        let mut prepared_rows: usize = 0;
        for op in ops {
            if stop.load(Ordering::SeqCst) {
                let error = batch_cancelled(maint_op_path(op));
                return Err(self.maint_error_if_superseded(scan_id, error));
            }
            let item = match self.prepare_maint_op(op, &stop) {
                Ok(item) => item,
                Err(error) => return Err(self.maint_error_if_superseded(scan_id, error)),
            };
            prepared_rows += item.prepared_rows();
            prepared.push(item);
            if prepared_rows >= MAINTENANCE_PREPARE_ROWS {
                self.write_prepared_ops(scan_id, &stop, &mut prepared, &mut outcome)?;
                prepared_rows = 0;
            }
        }
        self.write_prepared_ops(scan_id, &stop, &mut prepared, &mut outcome)?;
        Ok(outcome)
    }

    /// 锁外准备一个维护操作：完成它需要的全部文件系统访问，产出锁内写库要用的差异。
    fn prepare_maint_op(&self, op: &MaintOp, stop: &AtomicBool) -> Result<PreparedOp, IndexError> {
        match op {
            MaintOp::RescanDir(path) => {
                let directory = expand_path(path);
                if !Path::new(&directory).is_dir() {
                    return Ok(PreparedOp::RescanDirRemove {
                        path: path.clone(),
                        directory,
                    });
                }
                let collected = if self.shared.is_path_excluded(&directory) {
                    Collected::default()
                } else {
                    collect_directory(&self.shared, &directory, Some(stop))
                };
                if collected.cancelled || stop.load(Ordering::SeqCst) {
                    return Err(batch_cancelled(path));
                }
                if !collected.completed {
                    return Ok(PreparedOp::RescanDirFailed { path: path.clone() });
                }
                Ok(PreparedOp::RescanDirDelta {
                    path: path.clone(),
                    directory,
                    new_dirs: collected.dirs_inc,
                    rows: collected.rows,
                })
            }
            MaintOp::RemoveSubtree(path) => Ok(PreparedOp::RemoveSubtree {
                path: path.clone(),
                directory: expand_path(path),
            }),
            MaintOp::RescanTree(path) => Ok(PreparedOp::Tree(prepare_tree_op(
                &self.shared,
                path,
                &expand_path(path),
                stop,
            )?)),
        }
    }

    /// 锁内写库：复查连接、扫描号与 `stop` 后，在一个事务里逐个应用已准备好的操作。
    ///
    /// 复查失败或提交失败时当前批次整批回滚，`state.counts` / `state.errors` 只在提交
    /// 成功后更新；批量过大被拆成多次提交时，此前已提交的批次保留。
    fn write_prepared_ops(
        &self,
        scan_id: i64,
        stop: &AtomicBool,
        prepared: &mut Vec<PreparedOp>,
        outcome: &mut MaintOutcome,
    ) -> Result<(), IndexError> {
        if prepared.is_empty() {
            return Ok(());
        }
        let mut state = self.shared.lock_state();
        if state.conn.is_none() {
            prepared.clear();
            return Err(IndexError::Closed);
        }
        if state.scanning || state.latest_scan_id != scan_id {
            prepared.clear();
            return Err(IndexError::Scanning);
        }
        if stop.load(Ordering::SeqCst) {
            let cancelled_path = prepared[0].path().to_string();
            prepared.clear();
            return Err(batch_cancelled(&cancelled_path));
        }
        let mut counts = state.counts.clone();
        let mut errors_delta = 0i64;
        let mut logs: Vec<String> = Vec::new();
        {
            let conn = state.conn.as_ref().expect("连接已检查");
            let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
            for item in prepared.drain(..) {
                match item {
                    PreparedOp::RescanDirRemove { path, directory } => {
                        let (old_count, old_dirs) =
                            remove_subtree_in_tx(&tx, &directory).map_err(sqlite_error)?;
                        subtract_counts(&mut counts, old_count, old_dirs);
                        outcome.done.push(path);
                    }
                    PreparedOp::RescanDirDelta {
                        path,
                        directory,
                        rows,
                        new_dirs,
                    } => {
                        let new_count = rows.len() as i64;
                        let (old_count, old_dirs) =
                            Self::apply_rescan_delta_in_tx(&tx, &directory, &rows, scan_id)
                                .map_err(sqlite_error)?;
                        counts.entries += new_count - old_count;
                        counts.dirs += new_dirs - old_dirs;
                        counts.files += (new_count - new_dirs) - (old_count - old_dirs);
                        outcome.done.push(path);
                    }
                    PreparedOp::RescanDirFailed { path } => outcome.failed.push(path),
                    PreparedOp::RemoveSubtree { path, directory } => {
                        let (old_count, old_dirs) =
                            remove_subtree_in_tx(&tx, &directory).map_err(sqlite_error)?;
                        subtract_counts(&mut counts, old_count, old_dirs);
                        outcome.done.push(path);
                    }
                    PreparedOp::Tree(tree) => match tree.kind {
                        PreparedTreeKind::RemoveSubtree => {
                            let (old_count, old_dirs) =
                                remove_subtree_in_tx(&tx, &tree.root_path).map_err(sqlite_error)?;
                            subtract_counts(&mut counts, old_count, old_dirs);
                            outcome.done.push(tree.path);
                        }
                        PreparedTreeKind::Failed => outcome.failed.push(tree.path),
                        PreparedTreeKind::Deferred => outcome.deferred.push(tree.path),
                        PreparedTreeKind::OutOfScope => outcome.done.push(tree.path),
                        PreparedTreeKind::Rescan {
                            dirs,
                            lower,
                            upper,
                            errors_delta: op_errors,
                        } => {
                            for item in &dirs {
                                let (root_entries_delta, root_dirs_delta) =
                                    if let Some(row) = item.root_row.as_ref() {
                                        apply_root_row_delta_in_tx(&tx, row, scan_id)
                                            .map_err(sqlite_error)?
                                    } else {
                                        (0, 0)
                                    };
                                let new_count = item.rows.len() as i64;
                                let new_dirs = item.new_dirs;
                                let (old_count, old_dirs) = Self::apply_rescan_delta_in_tx(
                                    &tx,
                                    &item.directory,
                                    &item.rows,
                                    scan_id,
                                )
                                .map_err(sqlite_error)?;
                                counts.entries = (counts.entries + root_entries_delta + new_count
                                    - old_count)
                                    .max(0);
                                counts.dirs =
                                    (counts.dirs + root_dirs_delta + new_dirs - old_dirs).max(0);
                                counts.files = (counts.files
                                    + (root_entries_delta - root_dirs_delta)
                                    + (new_count - new_dirs)
                                    - (old_count - old_dirs))
                                    .max(0);
                            }
                            let invalid = match collect_invalid_paths_with_fetcher(
                                &self.shared,
                                Some(lower.as_str()),
                                |cursor| {
                                    if stop.load(Ordering::SeqCst) {
                                        return Ok(None);
                                    }
                                    fetch_entries_batch(
                                        &tx,
                                        Some((lower.as_str(), upper.as_str())),
                                        cursor,
                                    )
                                    .map(Some)
                                    .map_err(sqlite_error)
                                },
                            )? {
                                Some(paths) => paths,
                                None => return Err(batch_cancelled(&tree.path)),
                            };
                            let (deleted_count, deleted_dirs) = delete_invalid_candidates_in_tx(
                                &tx,
                                &self.shared,
                                Some(lower.as_str()),
                                &invalid,
                            )
                            .map_err(sqlite_error)?;
                            subtract_counts(&mut counts, deleted_count, deleted_dirs);
                            errors_delta += op_errors;
                            if deleted_count > 0 {
                                logs.push(format!(
                                    "索引清理：子树 {} 删除 {deleted_count} 条失效行（其中目录 {deleted_dirs} 个）",
                                    tree.root_path
                                ));
                            }
                            outcome.done.push(tree.path);
                        }
                    },
                }
            }
            if state.scanning || state.latest_scan_id != scan_id {
                return Err(IndexError::Scanning);
            }
            if stop.load(Ordering::SeqCst) {
                return Err(batch_cancelled("批量维护"));
            }
            tx.commit().map_err(sqlite_error)?;
        }
        state.counts = counts;
        state.errors += errors_delta;
        drop(state);
        for message in logs {
            crate::logging::info(&message);
        }
        Ok(())
    }

    pub fn search(&self, terms: &[String], limit: usize) -> Vec<FileHit> {
        if limit == 0 {
            return Vec::new();
        }
        let clean_terms: Vec<String> = terms
            .iter()
            .map(|term| normalize_text_without_trim(term).trim().to_lowercase())
            .filter(|term| !term.is_empty())
            .collect();
        if clean_terms.is_empty() {
            return Vec::new();
        }

        let clauses = vec!["name_cf LIKE ? ESCAPE '\\'"; clean_terms.len()].join(" AND ");
        let candidate_limit = limit.saturating_mul(CANDIDATE_FACTOR).min(CANDIDATE_CAP);
        let sql = format!("SELECT path, name, parent, is_dir FROM entries WHERE {clauses} LIMIT ?");
        let mut query_params: Vec<Value> = clean_terms
            .iter()
            .map(|term| Value::Text(format!("%{}%", like_escape(term))))
            .collect();
        query_params.push(Value::Integer(
            i64::try_from(candidate_limit).unwrap_or(i64::MAX),
        ));

        let state = self.shared.lock_state();
        let mut hits = Vec::new();
        {
            let Some(conn) = state.conn.as_ref() else {
                return Vec::new();
            };
            let mut statement = match conn.prepare(&sql) {
                Ok(statement) => statement,
                Err(error) => {
                    crate::logging::error(&format!("文件索引检索准备失败：{error}"));
                    return Vec::new();
                }
            };
            let rows = statement.query_map(params_from_iter(query_params.iter()), |row| {
                Ok(FileHit {
                    name: row.get(1)?,
                    parent: row.get(2)?,
                    is_dir: row.get::<_, i64>(3)? != 0,
                    is_drive: false,
                })
            });
            match rows {
                Ok(iter) => {
                    for row in iter {
                        match row {
                            Ok(hit) => hits.push(hit),
                            Err(error) => {
                                crate::logging::error(&format!("文件索引检索读取失败：{error}"));
                                return Vec::new();
                            }
                        }
                    }
                }
                Err(error) => {
                    crate::logging::error(&format!("文件索引检索失败：{error}"));
                    return Vec::new();
                }
            }
        }
        drop(state);

        let query = clean_terms.join(" ");
        rank_file_hits(&query, &hits, limit)
            .into_iter()
            .map(|scored| scored.hit)
            .collect()
    }

    pub fn close(&self, timeout: Option<Duration>) -> bool {
        let wait = timeout.unwrap_or(DEFAULT_CLOSE_TIMEOUT);
        let deadline = Instant::now() + wait;
        self.cancel_scan();
        let signals: Vec<Arc<ScanSignal>> = {
            let state = self.shared.lock_state();
            let mut signals: Vec<Arc<ScanSignal>> = state
                .threads
                .iter()
                .map(|slot| Arc::clone(&slot.signal))
                .collect();
            if let Some(latest) = &state.latest_signal
                && !signals.iter().any(|signal| Arc::ptr_eq(signal, latest))
            {
                signals.push(Arc::clone(latest));
            }
            signals
        };
        for signal in &signals {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            signal.wait_done(Some(remaining));
        }
        let alive = signals.iter().any(|signal| !signal.is_done());
        let mut state = self.shared.lock_state();
        let conn = state.conn.take();
        state.scanning = false;
        if let Some(conn) = conn {
            let _ = conn.close();
        }
        reap_finished_threads(&mut state);
        !alive
    }
}

impl Drop for FileIndex {
    fn drop(&mut self) {
        let _ = self.close(Some(Duration::from_secs(3)));
    }
}

fn initialize_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != i64::from(SCHEMA_VERSION) {
        conn.execute_batch("DROP TABLE IF EXISTS entries; DROP TABLE IF EXISTS meta;")?;
        create_schema(conn)?;
        conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))?;
    } else {
        create_schema(conn)?;
    }
    Ok(())
}

fn create_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(CREATE_ENTRIES_SQL)?;
    conn.execute_batch(CREATE_NAME_CF_INDEX_SQL)?;
    conn.execute_batch(CREATE_BUCKET_NAME_INDEX_SQL)?;
    conn.execute_batch(CREATE_PARENT_INDEX_SQL)?;
    conn.execute_batch(CREATE_META_SQL)?;
    Ok(())
}

fn read_meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", params![key], |row| {
        row.get::<_, String>(0)
    })
    .optional()
}

fn refresh_counts_locked(state: &mut State) -> rusqlite::Result<()> {
    let Some(conn) = state.conn.as_ref() else {
        return Ok(());
    };
    let counts = conn.query_row(
        "SELECT COUNT(*), \
COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0), \
COALESCE(SUM(CASE WHEN is_dir=0 THEN 1 ELSE 0 END), 0) \
FROM entries",
        [],
        |row| {
            Ok(Counts {
                entries: row.get(0)?,
                dirs: row.get(1)?,
                files: row.get(2)?,
            })
        },
    )?;
    state.counts = counts;
    Ok(())
}

fn maint_op_path(op: &MaintOp) -> &str {
    match op {
        MaintOp::RescanDir(path) | MaintOp::RemoveSubtree(path) | MaintOp::RescanTree(path) => path,
    }
}

fn batch_cancelled(path: &str) -> IndexError {
    IndexError::Rescan {
        path: path.to_string(),
        message: "批量维护已取消或扫描代次已变化，整批已回滚".to_string(),
    }
}

/// 一个已在锁外准备好、待锁内写入的维护操作。
enum PreparedOp {
    /// 目录已不存在：删除它整棵子树的旧行
    RescanDirRemove { path: String, directory: String },
    /// 目录存在：按差量写入它的直接子项
    RescanDirDelta {
        path: String,
        directory: String,
        rows: Vec<EntryRow>,
        new_dirs: i64,
    },
    /// 目录枚举失败：保留旧行，计入 `failed`
    RescanDirFailed { path: String },
    /// 删除一个路径及其子树
    RemoveSubtree { path: String, directory: String },
    /// 已准备好的子树操作
    Tree(PreparedTree),
}

impl PreparedOp {
    /// 该操作在入参里的原始路径（用于取消错误提示）。
    fn path(&self) -> &str {
        match self {
            PreparedOp::RescanDirRemove { path, .. }
            | PreparedOp::RescanDirDelta { path, .. }
            | PreparedOp::RescanDirFailed { path }
            | PreparedOp::RemoveSubtree { path, .. } => path,
            PreparedOp::Tree(tree) => &tree.path,
        }
    }

    /// 该操作在准备阶段占用的 `EntryRow` 行数，用于 [`MAINTENANCE_PREPARE_ROWS`] 上限。
    fn prepared_rows(&self) -> usize {
        match self {
            PreparedOp::RescanDirDelta { rows, .. } => rows.len(),
            PreparedOp::Tree(PreparedTree {
                kind: PreparedTreeKind::Rescan { dirs, .. },
                ..
            }) => dirs
                .iter()
                .map(|item| item.rows.len() + usize::from(item.root_row.is_some()))
                .sum(),
            _ => 0,
        }
    }
}

/// 已准备好的子树操作。
struct PreparedTree {
    path: String,
    root_path: String,
    kind: PreparedTreeKind,
}

enum PreparedTreeKind {
    /// 根路径被排除、不存在或为 reparse point：删除该子树旧行
    RemoveSubtree,
    /// 根目录枚举失败：保留旧行
    Failed,
    /// 超过 [`BATCH_TREE_DIR_LIMIT`]：延期处理，本次不改它的行
    Deferred,
    /// 不在任何配置根范围内：空操作（不枚举、不写根行、不删行），计入 `done`
    OutOfScope,
    /// 枚举完成：按目录写差量，并按路径范围清理失效行
    Rescan {
        dirs: Vec<PendingScanDir>,
        /// 失效行清理的路径范围 `(lower, upper)`，来自 [`subtree_bounds`]
        lower: String,
        upper: String,
        errors_delta: i64,
    },
}

fn subtract_counts(counts: &mut Counts, old_count: i64, old_dirs: i64) {
    counts.entries = (counts.entries - old_count).max(0);
    counts.dirs = (counts.dirs - old_dirs).max(0);
    counts.files = (counts.files - (old_count - old_dirs)).max(0);
}

/// 锁外准备一个 `RescanTree`：完成整棵子树的文件系统枚举（仍受 [`BATCH_TREE_DIR_LIMIT`]
/// 约束），产出锁内写库所需的各目录行、根自身的行与路径范围。
///
/// 归类与改造前一致：根被排除/不是目录/是 reparse point → `RemoveSubtree`；根枚举失败
/// → `Failed`；目录数达到上限 → `Deferred`（这两类本次不改它的行）；其余进 `Rescan`。
/// 失败目录保留旧行的语义不变；失效行判定需要看到本次差量写入后的库状态，仍留在锁内
/// 事务里按原逻辑计算。
fn prepare_tree_op(
    shared: &Shared,
    path: &str,
    root_path: &str,
    stop: &AtomicBool,
) -> Result<PreparedTree, IndexError> {
    let mut prepared = PreparedTree {
        path: path.to_string(),
        root_path: root_path.to_string(),
        kind: PreparedTreeKind::Failed,
    };
    if !path_within_roots(&shared.roots, root_path) {
        prepared.kind = PreparedTreeKind::OutOfScope;
        return Ok(prepared);
    }
    if shared.is_path_excluded(root_path) || !Path::new(root_path).is_dir() {
        prepared.kind = PreparedTreeKind::RemoveSubtree;
        return Ok(prepared);
    }

    let root_key = scope_key(root_path);
    let configured_roots: HashSet<String> =
        shared.roots.iter().map(|root| scope_key(root)).collect();
    let mut root_row: Option<EntryRow> = None;
    if !configured_roots.contains(&root_key) {
        let Ok(metadata) = fs::symlink_metadata(root_path) else {
            return Ok(prepared);
        };
        use std::os::windows::fs::MetadataExt;
        if is_reparse_point(metadata.file_attributes()) {
            prepared.kind = PreparedTreeKind::RemoveSubtree;
            return Ok(prepared);
        }
        let name = basename(root_path);
        let name_key = normalize_text_without_trim(&name).to_lowercase();
        if !name.is_empty() && !shared.exclude_names.contains(&name_key) {
            let parent = dirname(root_path);
            root_row = Some(EntryRow {
                path: root_path.to_string(),
                name,
                parent,
                is_dir: 1,
                bucket: first_char(&name_key),
                name_cf: name_key,
            });
        }
    }

    let mut failed_dirs: Vec<String> = Vec::new();
    let mut errors_found: i64 = 0;
    let mut directories_enumerated = 0usize;
    let mut dirs: Vec<PendingScanDir> = Vec::new();
    let mut stack = vec![root_path.to_string()];
    while let Some(directory) = stack.pop() {
        if shared.is_excluded_path(&path_key(&directory)) {
            continue;
        }
        if directories_enumerated >= BATCH_TREE_DIR_LIMIT {
            prepared.kind = PreparedTreeKind::Deferred;
            return Ok(prepared);
        }
        if stop.load(Ordering::SeqCst) {
            return Err(batch_cancelled(root_path));
        }
        directories_enumerated += 1;
        let collected = collect_directory(shared, &directory, Some(stop));
        errors_found += collected.errors;
        if collected.cancelled || stop.load(Ordering::SeqCst) {
            return Err(batch_cancelled(root_path));
        }
        if !collected.completed {
            if directory == root_path {
                return Ok(prepared);
            }
            failed_dirs.push(directory);
            continue;
        }
        let root_for_dir = if directory == root_path {
            root_row.take()
        } else {
            None
        };
        dirs.push(PendingScanDir {
            directory,
            rows: collected.rows,
            new_dirs: collected.dirs_inc,
            root_row: root_for_dir,
        });
        stack.extend(collected.subdirs);
    }

    let errors_delta = if !failed_dirs.is_empty() || errors_found > 0 {
        errors_found.max(1)
    } else {
        0
    };
    let (lower, _, upper) = subtree_bounds(root_path);
    prepared.kind = PreparedTreeKind::Rescan {
        dirs,
        lower,
        upper,
        errors_delta,
    };
    Ok(prepared)
}

/// 按 path 顺序分批扫描 `entries`，找出父目录不存在的失效行。
///
/// 用法：`range` 为 `None` 时扫描全表（全量扫描收尾）；为 `Some((lower, upper))`
/// 时只扫描 `path >= lower && path < upper`（子树重扫收尾），并把 `extra_root`
/// 当作有效的顶层目录。`shared.roots` 中的配置根目录始终视为有效父目录。
///
/// 每批在短锁内查询 20000 行，锁外推进“当前仍有效的目录”栈，避免长时间持有状态锁。
/// 栈顶保留尚未越过上界（`目录\` + U+10FFFF）的目录；由于目录路径不带结尾反斜杠，
/// 同父目录下的 `dir.txt` 这类以目录名为前缀的兄弟文件会排在 `dir\...` 之前且仍在
/// 目录上界内，所以出栈只看是否越过上界。判断某行父目录是否有效时必须在当前栈中
/// 查找（而不是只看栈顶）：上述兄弟文件的父目录是栈中更上层的目录。
/// 扫描代次变化或取消时返回 `Ok(None)`，由调用方放弃清理。
fn collect_invalid_paths(
    shared: &Shared,
    range: Option<(&str, &str)>,
    extra_root: Option<&str>,
    scan_id: i64,
    stop: &AtomicBool,
) -> Result<Option<Vec<(String, bool)>>, IndexError> {
    collect_invalid_paths_with_fetcher(shared, extra_root, |cursor| {
        let state = shared.lock_state();
        if state.latest_scan_id != scan_id || stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let Some(conn) = state.conn.as_ref() else {
            return Err(IndexError::Closed);
        };
        fetch_entries_batch(conn, range, cursor)
            .map(Some)
            .map_err(sqlite_error)
    })
}

/// 按 `path` 游标取下一批 `(path, parent, is_dir)` 行。
fn fetch_entries_batch(
    conn: &Connection,
    range: Option<(&str, &str)>,
    cursor: &str,
) -> rusqlite::Result<Vec<(String, String, bool)>> {
    const BATCH_SIZE: i64 = 20_000;
    match range {
        Some((lower, upper)) => {
            let mut statement = conn.prepare(
                "SELECT path, parent, is_dir FROM entries \
                 WHERE path >= ?1 AND path < ?2 AND path > ?3 \
                 ORDER BY path LIMIT ?4",
            )?;
            let rows = statement.query_map(params![lower, upper, cursor, BATCH_SIZE], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                ))
            })?;
            rows.collect()
        }
        None => {
            let mut statement = conn.prepare(
                "SELECT path, parent, is_dir FROM entries \
                 WHERE path > ?1 ORDER BY path LIMIT ?2",
            )?;
            let rows = statement.query_map(params![cursor, BATCH_SIZE], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                ))
            })?;
            rows.collect()
        }
    }
}

/// 清理时视为有效的根集合：配置根里命中排除规则的根不算有效根，`extra_root` 总是有效。
fn cleanup_base_roots<'a>(shared: &'a Shared, extra_root: Option<&'a str>) -> HashSet<&'a str> {
    let mut base_roots: HashSet<&str> = shared
        .roots
        .iter()
        .filter(|root| !shared.is_excluded_path(&path_key(root.as_str())))
        .map(String::as_str)
        .collect();
    if let Some(root) = extra_root {
        base_roots.insert(root);
    }
    base_roots
}

/// 用调用方提供的取批函数寻找失效行；取批返回 `Ok(None)` 表示取消。
fn collect_invalid_paths_with_fetcher(
    shared: &Shared,
    extra_root: Option<&str>,
    mut fetch: impl FnMut(&str) -> Result<Option<Vec<(String, String, bool)>>, IndexError>,
) -> Result<Option<Vec<(String, bool)>>, IndexError> {
    let base_roots = cleanup_base_roots(shared, extra_root);

    let mut stack: Vec<(String, String)> = Vec::new();
    let mut cursor = String::new();
    let mut invalid: Vec<(String, bool)> = Vec::new();
    loop {
        let Some(batch) = fetch(&cursor)? else {
            return Ok(None);
        };
        if batch.is_empty() {
            break;
        }
        for (path, parent, is_dir) in batch {
            cursor.clone_from(&path);
            while let Some((_, upper)) = stack.last() {
                if path.as_str() >= upper.as_str() {
                    stack.pop();
                } else {
                    break;
                }
            }
            let is_scope_root = extra_root.is_some_and(|root| path == root);
            let parent_valid = is_scope_root
                || base_roots.contains(parent.as_str())
                || stack
                    .iter()
                    .rev()
                    .any(|(directory, _)| directory.as_str() == parent.as_str());
            if parent_valid {
                if is_dir {
                    let (_, _, upper) = subtree_bounds(&path);
                    stack.push((path, upper));
                }
            } else {
                invalid.push((path, is_dir));
            }
        }
    }
    Ok(Some(invalid))
}

/// 在事务内重新核对清理候选：行仍存在且父链确实断开才删除，返回实际删除的
/// （总行数, 目录行数）。父链有效性同样按“配置根（排除命中排除规则的根）或子树根本身”
/// 判定，指向目录行时沿 `parent` 递归并记忆化。
fn delete_invalid_candidates_in_tx(
    conn: &Connection,
    shared: &Shared,
    extra_root: Option<&str>,
    candidates: &[(String, bool)],
) -> rusqlite::Result<(i64, i64)> {
    let base_roots = cleanup_base_roots(shared, extra_root);
    let mut select = conn.prepare("SELECT parent, is_dir FROM entries WHERE path=?1")?;
    let mut delete = conn.prepare("DELETE FROM entries WHERE path=?1")?;
    let mut valid_dirs: HashMap<String, bool> = HashMap::new();
    let mut deleted_count = 0i64;
    let mut deleted_dirs = 0i64;
    for (path, _) in candidates {
        let Some((parent, is_dir)) = fetch_entry_parent_is_dir(&mut select, path)? else {
            continue;
        };
        let valid = extra_root.is_some_and(|root| path == root)
            || base_roots.contains(parent.as_str())
            || valid_dir_parent_chain(
                &mut select,
                &base_roots,
                extra_root,
                &parent,
                &mut valid_dirs,
            )?;
        if valid {
            continue;
        }
        if delete.execute(params![path])? > 0 {
            deleted_count += 1;
            if is_dir {
                deleted_dirs += 1;
            }
        }
    }
    Ok((deleted_count, deleted_dirs))
}

fn fetch_entry_parent_is_dir(
    statement: &mut rusqlite::Statement<'_>,
    path: &str,
) -> rusqlite::Result<Option<(String, bool)>> {
    statement
        .query_row(params![path], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
        })
        .optional()
}

/// 判断目录行 `path` 是否存在且父链最终能落到有效根（`extra_root` 或 `base_roots`）。
fn valid_dir_parent_chain(
    statement: &mut rusqlite::Statement<'_>,
    base_roots: &HashSet<&str>,
    extra_root: Option<&str>,
    path: &str,
    memo: &mut HashMap<String, bool>,
) -> rusqlite::Result<bool> {
    if let Some(cached) = memo.get(path) {
        return Ok(*cached);
    }
    let mut chain: Vec<String> = Vec::new();
    let mut current = path.to_string();
    let result = loop {
        if let Some(cached) = memo.get(&current) {
            break *cached;
        }
        if chain.iter().any(|item| item == &current) {
            break false;
        }
        let Some((parent, is_dir)) = fetch_entry_parent_is_dir(statement, &current)? else {
            break false;
        };
        if !is_dir {
            break false;
        }
        if extra_root.is_some_and(|root| current == root) {
            break true;
        }
        if base_roots.contains(parent.as_str()) {
            break true;
        }
        if parent == current {
            break false;
        }
        chain.push(current);
        current = parent;
    };
    for item in chain {
        memo.insert(item, result);
    }
    memo.insert(path.to_string(), result);
    Ok(result)
}

/// 在已有事务内删除一个路径及其子树，返回被删除的（总行数, 目录行数）。
fn remove_subtree_in_tx(conn: &Connection, directory: &str) -> rusqlite::Result<(i64, i64)> {
    let (prefix, upper) = strict_descendant_bounds(directory);
    let (old_count, old_dirs) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0) FROM entries WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![directory, prefix, upper],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    conn.execute(
        "DELETE FROM entries WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![directory, prefix, upper],
    )?;
    Ok((old_count, old_dirs))
}

/// 在已有事务内只为子树根自己的行写差异：不存在则插入，存在且各字段相同则不写，
/// 不同则原地更新（不补盖 `scan_id`）。返回 `(entries 增量, dirs 增量)`。
fn apply_root_row_delta_in_tx(
    conn: &Connection,
    row: &EntryRow,
    scan_id: i64,
) -> rusqlite::Result<(i64, i64)> {
    let existing = conn
        .query_row(
            "SELECT name, parent, is_dir, bucket, name_cf FROM entries WHERE path=?1",
            params![row.path],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    let delta = match existing {
        None => {
            insert_entries(conn, std::slice::from_ref(row), scan_id)?;
            (1, i64::from(row.is_dir != 0))
        }
        Some((name, parent, is_dir, bucket, name_cf))
            if name == row.name
                && parent == row.parent
                && is_dir == row.is_dir
                && bucket == row.bucket
                && name_cf == row.name_cf =>
        {
            (0, 0)
        }
        Some((_, _, is_dir, _, _)) => {
            conn.execute(
                "UPDATE entries SET name=?1, parent=?2, is_dir=?3, bucket=?4, name_cf=?5 \
                 WHERE path=?6",
                params![
                    row.name,
                    row.parent,
                    row.is_dir,
                    row.bucket,
                    row.name_cf,
                    row.path
                ],
            )?;
            (0, i64::from(row.is_dir != 0) - i64::from(is_dir != 0))
        }
    };
    Ok(delta)
}

fn insert_entries(conn: &Connection, rows: &[EntryRow], scan_id: i64) -> rusqlite::Result<()> {
    let mut statement = conn.prepare(
        "INSERT OR REPLACE INTO entries (path, name, parent, is_dir, bucket, name_cf, scan_id) \
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for row in rows {
        statement.execute(params![
            row.path,
            row.name,
            row.parent,
            row.is_dir,
            row.bucket,
            row.name_cf,
            scan_id
        ])?;
    }
    Ok(())
}

/// 全量扫描收尾：按“父目录必须存在（或是配置根目录）”清理失效行，再写 meta。
///
/// 清理候选读取在锁外分批进行；删除前在事务里重新核对每个候选（行仍存在、父链确实
/// 断开），并按实际删除的行数更新 `state.counts`。删除与 meta 更新在一个短事务里完成，
/// 随后在同一个状态锁临界区内刷新 `state.counts`。扫描代次变化或取消时返回 `Ok(None)`。
fn finish_full_scan(
    shared: &Shared,
    scan_id: i64,
    failed_dirs: &[String],
    errors: i64,
    stop: &AtomicBool,
) -> Result<Option<String>, IndexError> {
    let Some(invalid) = collect_invalid_paths(shared, None, None, scan_id, stop)? else {
        return Ok(None);
    };
    run_test_hook(&CLEANUP_HOOK);
    let finished = local_iso_now();
    let (deleted_count, deleted_dirs) = {
        let mut state = shared.lock_state();
        if state.conn.is_none() {
            return Err(IndexError::Closed);
        }
        if state.latest_scan_id != scan_id || stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let (deleted_count, deleted_dirs) = {
            let conn = state.conn.as_ref().expect("连接已检查");
            let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
            let (count, dirs) = delete_invalid_candidates_in_tx(&tx, shared, None, &invalid)
                .map_err(sqlite_error)?;
            for (key, value) in [
                ("last_scan_iso", finished.clone()),
                ("last_errors", errors.to_string()),
                ("last_scan_errors", failed_dirs.len().to_string()),
            ] {
                tx.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    params![key, value],
                )
                .map_err(sqlite_error)?;
            }
            tx.commit().map_err(sqlite_error)?;
            (count, dirs)
        };
        state.errors = errors;
        state.last_scan_errors = failed_dirs.len() as i64;
        state.last_scan_iso = Some(finished.clone());
        state.completed_scan_id = scan_id;
        state.counts.entries = (state.counts.entries - deleted_count).max(0);
        state.counts.dirs = (state.counts.dirs - deleted_dirs).max(0);
        state.counts.files = (state.counts.files - (deleted_count - deleted_dirs)).max(0);
        (deleted_count, deleted_dirs)
    };
    if deleted_count > 0 {
        crate::logging::info(&format!(
            "索引清理：全量扫描删除 {deleted_count} 条失效行（其中目录 {deleted_dirs} 个）"
        ));
    }
    Ok(Some(finished))
}

struct Collected {
    rows: Vec<EntryRow>,
    subdirs: Vec<String>,
    dirs_inc: i64,
    files_inc: i64,
    errors: i64,
    completed: bool,
    cancelled: bool,
}

impl Default for Collected {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            subdirs: Vec::new(),
            dirs_inc: 0,
            files_inc: 0,
            errors: 0,
            completed: true,
            cancelled: false,
        }
    }
}

fn collect_directory(shared: &Shared, directory: &str, stop: Option<&AtomicBool>) -> Collected {
    run_test_hook(&ENUM_HOOK);
    let mut collected = Collected::default();
    let iterator = match fs::read_dir(directory) {
        Ok(iterator) => iterator,
        Err(_) => {
            collected.errors += 1;
            collected.completed = false;
            return collected;
        }
    };
    use std::os::windows::fs::MetadataExt;
    for item in iterator {
        if stop.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            collected.completed = false;
            collected.cancelled = true;
            break;
        }
        let entry = match item {
            Ok(entry) => entry,
            Err(_) => {
                collected.errors += 1;
                collected.completed = false;
                break;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let name_key = normalize_text_without_trim(&name).to_lowercase();
        let entry_path = entry.path().to_string_lossy().into_owned();
        if shared.is_excluded_path(&path_key(&entry_path)) {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => {
                collected.errors += 1;
                continue;
            }
        };
        if file_type.is_symlink() {
            // 符号链接文件不收录，链接目录不进入。
            continue;
        }
        if file_type.is_dir() {
            if shared.exclude_names.contains(&name_key) {
                // 目录名命中排除规则：整棵子树不进。
                continue;
            }
            let attributes = match entry.metadata() {
                Ok(metadata) => metadata.file_attributes(),
                Err(_) => {
                    collected.errors += 1;
                    continue;
                }
            };
            if is_reparse_point(attributes) {
                // junction / 卷挂载点等不进入，避免循环和重复索引。
                continue;
            }
            let parent = dirname(&entry_path);
            let bucket = first_char(&name_key);
            collected.rows.push(EntryRow {
                path: entry_path.clone(),
                name,
                parent,
                is_dir: 1,
                bucket,
                name_cf: name_key,
            });
            collected.subdirs.push(entry_path);
            collected.dirs_inc += 1;
        } else if file_type.is_file() {
            let parent = dirname(&entry_path);
            let bucket = first_char(&name_key);
            collected.rows.push(EntryRow {
                path: entry_path,
                name,
                parent,
                is_dir: 0,
                bucket,
                name_cf: name_key,
            });
            collected.files_inc += 1;
        }
    }
    collected
}

fn reap_finished_threads(state: &mut State) {
    let mut kept = Vec::new();
    for mut slot in state.threads.drain(..) {
        if slot.signal.is_done() {
            if let Some(handle) = slot.handle.take() {
                let _ = handle.join();
            }
        } else {
            kept.push(slot);
        }
    }
    state.threads = kept;
}

fn scan_worker_entry(
    shared: Arc<Shared>,
    scan_id: i64,
    progress: Option<ScanProgressCallback>,
    stop: Arc<AtomicBool>,
    signal: Arc<ScanSignal>,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scan_worker(&shared, scan_id, progress.as_deref(), &stop)
    }));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(errors_before_failure)) => {
            let mut state = shared.lock_state();
            if scan_id == state.latest_scan_id {
                state.errors = errors_before_failure + 1;
                if state.conn.is_some() {
                    let _ = refresh_counts_locked(&mut state);
                }
            }
        }
        Err(_) => {
            let mut state = shared.lock_state();
            if scan_id == state.latest_scan_id {
                state.errors += 1;
                if state.conn.is_some() {
                    let _ = refresh_counts_locked(&mut state);
                }
            }
        }
    }
    {
        let mut state = shared.lock_state();
        if scan_id == state.latest_scan_id {
            state.scanning = false;
        }
    }
    signal.finish();
}

/// 把 `scan_worker` 缓冲的目录在一个事务里提交，并在提交后更新 `state.counts`。
/// 连接已关闭时丢弃缓冲并返回成功，由调用方按原有取消路径收尾。
fn flush_scan_pending(
    shared: &Shared,
    scan_id: i64,
    pending: &mut Vec<PendingScanDir>,
    pending_rows: &mut usize,
    errors: i64,
) -> Result<(), i64> {
    if pending.is_empty() {
        *pending_rows = 0;
        return Ok(());
    }
    let mut state = shared.lock_state();
    if state.latest_scan_id != scan_id {
        pending.clear();
        *pending_rows = 0;
        return Ok(());
    }
    state.errors = errors;
    if state.conn.is_none() {
        pending.clear();
        *pending_rows = 0;
        return Ok(());
    }
    let mut counts = state.counts.clone();
    {
        let conn = state.conn.as_ref().expect("连接已检查");
        if flush_pending_scan_dirs(conn, scan_id, pending, &mut counts).is_err() {
            return Err(errors);
        }
    }
    state.counts = counts;
    *pending_rows = 0;
    Ok(())
}

fn scan_worker(
    shared: &Shared,
    scan_id: i64,
    progress: Option<&(dyn Fn(ScanProgress) + Send + Sync)>,
    stop: &AtomicBool,
) -> Result<(), i64> {
    let started = std::time::Instant::now();
    let mut dirs_count: i64 = 0;
    let mut files_count: i64 = 0;
    let mut errors: i64 = 0;
    let mut cancelled = false;
    let mut failed_dirs: Vec<String> = Vec::new();
    let mut pending: Vec<PendingScanDir> = Vec::new();
    let mut pending_rows: usize = 0;

    let mut stack: Vec<String> = shared.roots.iter().rev().cloned().collect();
    while !stack.is_empty() && !stop.load(Ordering::SeqCst) {
        let directory = stack.pop().expect("栈非空");
        if shared.is_excluded_path(&path_key(&directory)) {
            continue;
        }
        let collected = collect_directory(shared, &directory, Some(stop));
        dirs_count += collected.dirs_inc;
        files_count += collected.files_inc;
        errors += collected.errors;
        if collected.cancelled || stop.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        if collected.completed {
            let allowed = {
                let state = shared.lock_state();
                state.conn.as_ref().is_some() && scan_id == state.latest_scan_id
            };
            if !allowed {
                cancelled = true;
                break;
            }
            let new_dirs = collected.dirs_inc;
            pending_rows += collected.rows.len();
            pending.push(PendingScanDir {
                directory,
                rows: collected.rows,
                new_dirs,
                root_row: None,
            });
            if pending_rows >= SCAN_FLUSH_ROWS || pending.len() >= SCAN_FLUSH_DIRS {
                flush_scan_pending(shared, scan_id, &mut pending, &mut pending_rows, errors)?;
            }
        } else {
            failed_dirs.push(directory);
            let mut state = shared.lock_state();
            if scan_id == state.latest_scan_id {
                state.errors = errors;
            }
        }
        stack.extend(collected.subdirs);
        if let Some(callback) = progress {
            callback(ScanProgress {
                entries: (dirs_count + files_count) as u64,
                dirs: dirs_count as u64,
                files: files_count as u64,
                errors: errors as u64,
            });
        }
    }
    if stop.load(Ordering::SeqCst) {
        cancelled = true;
    }
    flush_scan_pending(shared, scan_id, &mut pending, &mut pending_rows, errors)?;

    let can_finish = {
        let mut state = shared.lock_state();
        let latest = scan_id == state.latest_scan_id;
        if latest {
            state.errors = errors;
        }
        state.conn.is_some() && !cancelled && !stop.load(Ordering::SeqCst) && latest
    };
    let finished_iso = if can_finish {
        match finish_full_scan(shared, scan_id, &failed_dirs, errors, stop) {
            Ok(Some(finished)) => {
                crate::logging::info(&format!(
                    "自建索引全量扫描完成：用时 {} 秒，条目 {}（目录 {} / 文件 {}），读不了的目录 {} 个",
                    started.elapsed().as_secs(),
                    dirs_count + files_count,
                    dirs_count,
                    files_count,
                    failed_dirs.len()
                ));
                Some(finished)
            }
            Ok(None) => None,
            Err(_) => return Err(errors),
        }
    } else {
        crate::logging::info("自建索引全量扫描没有跑完（配置变更、停用或退出），已扫到的部分保留");
        None
    };

    if finished_iso.is_some()
        && let Some(callback) = progress
    {
        callback(ScanProgress {
            entries: (dirs_count + files_count) as u64,
            dirs: dirs_count as u64,
            files: files_count as u64,
            errors: errors as u64,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unc_share_root_trailing_backslash_is_unified() {
        let plain = r"\\server\share";
        let trailing = r"\\server\share\";
        assert_eq!(absolute_path(plain), trailing);
        assert_eq!(absolute_path(trailing), trailing);
        // 直接子项的 parent 必须与配置根（带或不带尾随反斜杠）归一化后完全一致。
        assert_eq!(dirname(r"\\server\share\file.txt"), trailing);
        assert_eq!(dirname(r"\\server\share\file.txt"), absolute_path(plain));
        assert_eq!(
            dirname(r"\\server\share\dir\file.txt"),
            r"\\server\share\dir"
        );
        assert_eq!(dirname(r"\\server\share\dir"), trailing);
        assert_eq!(dirname(plain), trailing);
        // 盘符根行为不变。
        assert_eq!(dirname(r"C:\file.txt"), r"C:\");
        assert_eq!(dirname(r"C:\dir\file.txt"), r"C:\dir");
        assert_eq!(absolute_path(r"C:\"), r"C:\");
        // 排除路径的前缀比较同样把两种写法视为同一根。
        assert!(path_within(
            &path_key(r"\\server\share\dir\file.txt"),
            &path_key(trailing)
        ));
        assert!(path_within(
            &path_key(r"\\server\share\dir\file.txt"),
            &path_key(plain)
        ));
        assert!(!path_within(
            &path_key(r"\\server\share\file.txt"),
            &path_key(r"\\server\share\dir")
        ));
    }

    #[test]
    fn scope_key_normalizes_roots_and_trailing_separators() {
        // 盘符根：几种写法归一。
        assert_eq!(scope_key(r"C:\"), r"c:\");
        assert_eq!(scope_key("c:"), r"c:\");
        assert_eq!(scope_key("C:/"), r"c:\");
        // UNC 共享根：带不带尾随反斜杠都归一。
        assert_eq!(scope_key(r"\\server\share"), r"\\server\share\");
        assert_eq!(scope_key(r"\\server\share\"), r"\\server\share\");
        // 普通路径去掉尾随反斜杠；正斜杠与大小写归一。
        assert_eq!(scope_key(r"C:\Root\"), r"c:\root");
        assert_eq!(scope_key("c:/root/"), r"c:\root");
        assert_eq!(scope_key(r"\\server\share\dir\"), r"\\server\share\dir");
    }

    #[test]
    fn path_within_roots_covers_root_itself_children_and_prefix_siblings() {
        let roots = |value: &str| vec![value.to_string()];
        assert!(path_within_roots(&roots(r"C:\Root"), r"C:\Root\"));
        assert!(path_within_roots(&roots(r"C:\Root\"), r"C:\Root\a\b.txt"));
        assert!(path_within_roots(&roots("c:/root"), r"C:\ROOT\A"));
        // 是配置根的前缀但不是它：范围外。
        assert!(!path_within_roots(&roots(r"C:\root"), r"C:\r"));
        assert!(!path_within_roots(&roots(r"C:\r"), r"C:\ro\file.txt"));
        assert!(!path_within_roots(&roots(r"C:\Root"), r"C:\Root2\file.txt"));
        // 盘符根与 UNC 根。
        assert!(path_within_roots(&roots(r"C:\"), r"C:\Windows\win.ini"));
        assert!(!path_within_roots(&roots("c:"), r"D:\x"));
        assert!(path_within_roots(
            &roots(r"\\server\share"),
            r"\\server\share\dir\f.txt"
        ));
        assert!(path_within_roots(
            &roots(r"\\server\share\"),
            r"\\server\share\f.txt"
        ));
        assert!(!path_within_roots(
            &roots(r"\\server\share"),
            r"\\server\share2\f.txt"
        ));
        assert!(!path_within_roots(&roots(r"\\server\share"), r"D:\f.txt"));
    }
}
