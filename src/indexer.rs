//! 自建文件索引（indexer lane 实现）。
//!
//! 契约见 `docs/rust-design.md` §5「Pass 2 契约」；语义对照 `oml/indexer.py`。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceExW, GetDriveTypeW,
    GetFileInformationByHandle, GetLogicalDriveStringsW, OPEN_EXISTING,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::core::PCWSTR;

use crate::filesearch::{FileHit, rank_file_hits};

pub const SCHEMA_VERSION: i32 = 3;
pub const INDEX_FILENAME: &str = "index.sqlite3";
pub const CANDIDATE_FACTOR: usize = 20;
pub const CANDIDATE_CAP: usize = 2000;
/// 单次 [`FileIndex::run_maintenance`] 中一个 `RescanTree` 最多枚举的目录数（不含被排除目录）。
pub const BATCH_TREE_DIR_LIMIT: usize = 200;
/// 检索 (b)(c) 补充层的合计时间预算；超出后丢弃当前层已收集的部分行，只返回更早层结果。
pub const SEARCH_SUPPLEMENT_BUDGET: Duration = Duration::from_millis(150);
/// 进度回调每隔多少条 SQLite 虚拟机指令检查一次截止时间。
const SEARCH_PROGRESS_STEPS: i32 = 1000;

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

/// schema v3：目录表（每个目录一行）与条目表（只存 `dir_id + name`，路径由 dirs 拼接）。
///
/// `dirs.mtime` 记录该目录**上次枚举内容时**观察到的目录 mtime（FILETIME 原值）；
/// 值为 [`PENDING_MTIME`]（-1）表示目录行已建立但内容尚未枚举（剪枝扫描会因此重新枚举它）。
/// `dirs.file_id` / `dirs.created` 用于在同一父目录下识别目录改名/移动（保持 dirs.id 不变）。
const CREATE_DIRS_SQL: &str = "CREATE TABLE IF NOT EXISTS dirs (\
id INTEGER PRIMARY KEY, \
path TEXT NOT NULL UNIQUE COLLATE NOCASE, \
parent_id INTEGER REFERENCES dirs(id), \
name TEXT NOT NULL, \
mtime INTEGER NOT NULL DEFAULT -1, \
created INTEGER NOT NULL DEFAULT 0, \
file_id TEXT NOT NULL DEFAULT '')";
const CREATE_DIRS_PARENT_NAME_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_dirs_parent_name ON dirs(parent_id, name COLLATE NOCASE)";
const CREATE_DIRS_FILE_ID_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_dirs_file_id ON dirs(file_id, created)";
const CREATE_ENTRIES_SQL: &str = "CREATE TABLE IF NOT EXISTS entries (\
id INTEGER PRIMARY KEY, \
dir_id INTEGER NOT NULL REFERENCES dirs(id), \
name TEXT NOT NULL, \
is_dir INTEGER NOT NULL, \
bucket TEXT NOT NULL, \
name_cf TEXT NOT NULL, \
scan_id INTEGER NOT NULL DEFAULT 0)";
const CREATE_ENTRIES_DIR_NAME_INDEX_SQL: &str = "CREATE UNIQUE INDEX IF NOT EXISTS idx_entries_dir_name ON entries(dir_id, name COLLATE NOCASE)";
const CREATE_NAME_CF_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_entries_name_cf ON entries(name_cf)";
const CREATE_BUCKET_NAME_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_entries_bucket_name ON entries(bucket, name_cf)";
const CREATE_META_SQL: &str =
    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)";

/// 目录内容尚未枚举的占位 mtime。
const PENDING_MTIME: i64 = -1;
/// 大子树删除时每批删除的行数（批间释放状态锁）。
const DELETE_BATCH_ROWS: usize = 5_000;
/// 行数不超过该阈值的子树删除仍在单个事务里完成，保持整批原子性。
const DELETE_SINGLE_TX_ROWS: usize = 5_000;
/// 扫描期间 `wal_autocheckpoint` 的取值；扫描结束恢复默认值 1000。
const WAL_AUTOCHECKPOINT_DEFAULT: i64 = 1000;
/// 条目计数的 meta 键。
const META_COUNT_ENTRIES: &str = "count_entries";
const META_COUNT_DIRS: &str = "count_dirs";
const META_COUNT_FILES: &str = "count_files";
/// 迁移/打开时需要补做 VACUUM 的持久化标记；成功回收空间后删除。
const META_VACUUM_PENDING: &str = "vacuum_pending";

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

/// 把目录路径与直接子项名字拼成完整路径（盘符根/UNC 根已带尾随反斜杠时不重复加）。
fn join_child(parent: &str, name: &str) -> String {
    if parent.ends_with('\\') || parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}\\{name}")
    }
}

/// 取目录的卷内文件 ID（`卷序列号:文件索引`）；失败时返回空串（不参与改名识别）。
fn file_id_of(path: &str) -> String {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: 只查询句柄信息；句柄在使用后立即关闭，缓冲区长度与文档一致。
    unsafe {
        let Ok(handle) = CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        ) else {
            return String::new();
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let result = GetFileInformationByHandle(handle, &mut info);
        let _ = CloseHandle(handle);
        if result.is_err() {
            return String::new();
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        format!("{:08x}:{:016x}", info.dwVolumeSerialNumber, index)
    }
}

/// 读取目录自身元数据（只取 symlink_metadata 里已有的 mtime / creation_time）；
/// `file_id` 由写库阶段在确实需要时再按路径查询，避免每个目录都多一次开句柄系统调用。
/// 失败返回 `None`。
fn read_dir_meta(path: &str) -> Option<DirMeta> {
    use std::os::windows::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    Some(DirMeta {
        mtime: metadata.last_write_time() as i64,
        created: metadata.creation_time() as i64,
        file_id: file_id_of(path),
    })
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Counts {
    entries: i64,
    dirs: i64,
    files: i64,
}

/// 目录自身元数据：mtime / creation_time（FILETIME 原值）。卷内文件 ID 不在枚举阶段查询，
/// 写库时只在新建/替换/改名识别等确实需要时按路径补查。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct DirMeta {
    mtime: i64,
    created: i64,
    /// 枚举阶段未查询时为空，写库时按需补查。
    file_id: String,
}

impl DirMeta {
    fn pending() -> Self {
        Self {
            mtime: PENDING_MTIME,
            created: 0,
            file_id: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct EntryRow {
    name: String,
    is_dir: i64,
    bucket: String,
    name_cf: String,
    /// 仅目录行有意义：枚举父目录时观察到的子目录元数据。
    dir_meta: DirMeta,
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
    /// 检索 (b)(c) 补充层的时间预算（纳秒），默认 [`SEARCH_SUPPLEMENT_BUDGET`]。
    search_supplement_budget_nanos: AtomicU64,
    /// 实例级测试钩子：目录枚举入口调用，避免并行测试共享全局钩子互相覆盖。
    enum_test_hook: Mutex<Option<IndexTestHook>>,
    /// 实例级测试钩子：分批删除每批提交并释放状态锁后调用。
    delete_batch_hook: Mutex<Option<IndexTestHook>>,
    /// 实例级测试钩子：分批删除每批计数之后、执行 DELETE 之前调用。
    delete_before_statement_hook: Mutex<Option<IndexConnTestHook>>,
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
    /// 单个精确路径的增量同步：文件按 `(dir_id, name)` upsert，消失则删同名行，
    /// 目录则按子树重扫语义枚举。父目录行未知时不计入 `done`，而是记入
    /// [`MaintOutcome::fallback`] 供服务层回退为父目录重扫。
    SyncEntry(String),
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
    /// `SyncEntry` 执行时发现父目录行未知、需要调用方回退为父目录重扫的路径（本次没改库）
    pub fallback: Vec<String>,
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

/// 测试钩子：分批删除（`delete_subtree_batched`）每批提交并释放状态锁后调用，
/// 用于观测批间让出；默认 `None` 时零开销。
#[doc(hidden)]
pub static DELETE_BATCH_HOOK: Mutex<Option<IndexTestHook>> = Mutex::new(None);

/// 测试钩子：分批删除每批计数之后、执行 DELETE 之前调用，可拿到当前事务连接。
/// 用于确定性回归「统计与删除两次求值之间行集变化」的计数一致性；默认 `None` 时零开销。
#[doc(hidden)]
pub type IndexConnTestHook = Arc<dyn Fn(&Connection) + Send + Sync>;

#[doc(hidden)]
pub static DELETE_BEFORE_STATEMENT_HOOK: Mutex<Option<IndexConnTestHook>> = Mutex::new(None);

/// 迁移阶段测试钩子：拿到连接并返回 `Err` 时中止当前步骤（提交前失败会回滚）。
#[doc(hidden)]
pub type MigrationConnHook = Arc<dyn Fn(&Connection) -> Result<(), String> + Send + Sync>;

/// `FileIndex::open_with_test_hooks` 的实例级迁移钩子（仅测试使用，默认全部 `None`）。
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct MigrationTestHooks {
    /// 迁移建表并写入标记之后、事务提交之前调用；返回 `Err` 触发回滚。
    pub before_commit: Option<MigrationConnHook>,
    /// 覆盖 VACUUM 步骤；返回 `Err` 模拟 VACUUM 失败（`None` 时执行真实 `VACUUM`）。
    pub vacuum: Option<MigrationConnHook>,
    /// 覆盖磁盘可用空间预检读数（字节）。
    pub available_bytes: Option<u64>,
}

fn run_conn_test_hook(hook: &Mutex<Option<IndexConnTestHook>>, conn: &Connection) {
    let callback = hook
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(callback) = callback {
        callback(conn);
    }
}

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
        Self::open_inner(
            data_dir,
            roots,
            exclude_names,
            exclude_paths,
            &MigrationTestHooks::default(),
        )
    }

    /// 测试入口：与 [`FileIndex::open`] 相同，但可注入迁移/VACUUM/空间预检钩子。
    #[doc(hidden)]
    pub fn open_with_test_hooks(
        data_dir: &Path,
        roots: Option<&[String]>,
        exclude_names: &[String],
        exclude_paths: &[String],
        hooks: MigrationTestHooks,
    ) -> Result<FileIndex, IndexError> {
        Self::open_inner(data_dir, roots, exclude_names, exclude_paths, &hooks)
    }

    fn open_inner(
        data_dir: &Path,
        roots: Option<&[String]>,
        exclude_names: &[String],
        exclude_paths: &[String],
        migration_hooks: &MigrationTestHooks,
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
            enum_test_hook: Mutex::new(None),
            delete_batch_hook: Mutex::new(None),
            delete_before_statement_hook: Mutex::new(None),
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
            search_supplement_budget_nanos: AtomicU64::new(
                u64::try_from(SEARCH_SUPPLEMENT_BUDGET.as_nanos()).unwrap_or(u64::MAX),
            ),
        });

        fs::create_dir_all(data_dir).map_err(|error| IndexError::Open(error.to_string()))?;
        let db_path = data_dir.join(INDEX_FILENAME);
        let conn =
            Connection::open(&db_path).map_err(|error| IndexError::Open(error.to_string()))?;
        conn.busy_timeout(Duration::from_secs(30))
            .map_err(sqlite_error)?;
        initialize_schema(&conn, &db_path, migration_hooks)?;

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
            // 扫描期间关闭自动 checkpoint：WAL 在扫描结束时统一 TRUNCATE 回主库。
            let _ = conn.execute_batch("PRAGMA wal_autocheckpoint = 0");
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
                scan_worker_entry(
                    shared,
                    scan_id,
                    progress,
                    worker_stop,
                    worker_signal,
                    rebuild,
                );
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
                if let Some(conn) = state.conn.as_ref() {
                    restore_wal_after_scan(conn);
                }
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
    ///
    /// 注意：v2 → v3（或任何版本不匹配）打开旧库会走「丢弃重建」，整个库连同 `meta` 一起
    /// 重建，该标记随之丢失；这是可接受的——新库必然要完整扫描一次，标记本身不再必要。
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
                collect_directory(&self.shared, &directory, Some(&stop), None, true)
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
        let self_meta = collected.self_meta.unwrap_or_else(DirMeta::pending);
        let is_root = is_configured_root(&self.shared, &directory);
        let item = PendingScanDir {
            directory,
            self_meta,
            rows: new_rows,
            new_dirs,
            root_row: None,
            is_root,
        };
        let mut counts = state.counts.clone();
        {
            let conn = state.conn.as_ref().expect("连接已检查");
            Self::apply_rescan_delta(conn, &self.shared, &item, scan_id, &mut counts)
                .map_err(sqlite_error)?;
        }
        state.counts = counts;
        Ok(new_count as usize)
    }

    /// 在已持有状态锁与连接的前提下，把 `item` 目录的直接子项按差量写入数据库，
    /// 并在同一事务里写入更新后的条目计数（meta）。
    fn apply_rescan_delta(
        conn: &Connection,
        shared: &Shared,
        item: &PendingScanDir,
        scan_id: i64,
        counts: &mut Counts,
    ) -> rusqlite::Result<()> {
        let tx = conn.unchecked_transaction()?;
        let (old_count, old_dirs, _changed) = apply_rescan_delta_in_tx(&tx, shared, item, scan_id)?;
        let new_count = item.rows.len() as i64;
        let new_dirs = item.new_dirs;
        counts.entries = (counts.entries + new_count - old_count).max(0);
        counts.dirs = (counts.dirs + new_dirs - old_dirs).max(0);
        counts.files = (counts.files + (new_count - new_dirs) - (old_count - old_dirs)).max(0);
        write_counts_meta(&tx, counts)?;
        tx.commit()?;
        Ok(())
    }
}

/// 待写缓冲中的一个目录及其枚举结果；`root_row` 仅保留给 `rescan_tree` 的子树根行。
struct PendingScanDir {
    directory: String,
    self_meta: DirMeta,
    rows: Vec<EntryRow>,
    new_dirs: i64,
    root_row: Option<EntryRow>,
    is_root: bool,
}

/// 删除一个目录子树在 dirs 中的行及其下全部 entries 行（不含父目录里指向该目录自身的
/// entries 行）。返回被删除的（entries 行数, 其中 is_dir=1 的行数）。
fn remove_dir_subtree_rows_in_tx(
    conn: &Connection,
    directory: &str,
) -> rusqlite::Result<(i64, i64)> {
    let Some(root_id) = dir_id_by_path(conn, directory)? else {
        return Ok((0, 0));
    };
    let (prefix, upper) = strict_descendant_bounds(directory);
    let (count, dirs) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0) \
         FROM entries WHERE dir_id IN (SELECT id FROM dirs WHERE id=?1 OR (path >= ?2 AND path < ?3))",
        params![root_id, prefix, upper],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    conn.execute(
        "DELETE FROM entries WHERE dir_id IN (SELECT id FROM dirs WHERE id=?1 OR (path >= ?2 AND path < ?3))",
        params![root_id, prefix, upper],
    )?;
    conn.execute(
        "DELETE FROM dirs WHERE id=?1 OR (path >= ?2 AND path < ?3)",
        params![root_id, prefix, upper],
    )?;
    Ok((count, dirs))
}

/// 在事务内按差量写入一个目录的直接子项（v3：dirs + entries）。
///
/// 返回 `(旧子项数, 旧目录数, 需要继续枚举的子目录路径)`：后者是本次登记后仍为
/// “未枚举/内容已变化”的子目录（mtime 与观察值不一致），供剪枝扫描递归。
fn apply_rescan_delta_in_tx(
    conn: &Connection,
    shared: &Shared,
    item: &PendingScanDir,
    scan_id: i64,
) -> rusqlite::Result<(i64, i64, Vec<String>)> {
    let directory = item.directory.as_str();
    let dir_id = upsert_self_dir_in_tx(conn, shared, directory, &item.self_meta, item.is_root)?;
    let mut existing: HashMap<String, (i64, String, bool)> = HashMap::new();
    {
        let mut statement =
            conn.prepare("SELECT id, name, name_cf, is_dir FROM entries WHERE dir_id=?1")?;
        let rows = statement.query_map(params![dir_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? != 0,
            ))
        })?;
        for row in rows {
            let (id, name, name_cf, is_dir) = row?;
            existing.insert(name_cf, (id, name, is_dir));
        }
    }
    let mut old_count = existing.len() as i64;
    let mut old_dirs = existing.values().filter(|(_, _, is_dir)| *is_dir).count() as i64;
    let mut changed_children: Vec<String> = Vec::new();
    let check_child =
        |conn: &Connection, row: &EntryRow, changed: &mut Vec<String>| -> rusqlite::Result<()> {
            let (_child_id, child_path, stored_mtime) =
                ensure_child_dir_in_tx(conn, dir_id, directory, row)?;
            if stored_mtime != row.dir_meta.mtime {
                changed.push(child_path);
            }
            Ok(())
        };
    for row in &item.rows {
        match existing.remove(&row.name_cf) {
            None => {
                if row.is_dir != 0 {
                    check_child(conn, row, &mut changed_children)?;
                }
                conn.prepare_cached(
                    "INSERT OR REPLACE INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![dir_id, row.name, row.is_dir, row.bucket, row.name_cf, scan_id])?;
            }
            Some((entry_id, old_name, old_is_dir)) => {
                let now_dir = row.is_dir != 0;
                if old_is_dir == now_dir {
                    if old_name != row.name {
                        conn.prepare_cached("UPDATE entries SET name=?1 WHERE id=?2")?
                            .execute(params![row.name, entry_id])?;
                    }
                    if now_dir {
                        check_child(conn, row, &mut changed_children)?;
                    }
                } else {
                    if old_is_dir {
                        let old_path = join_child(directory, &old_name);
                        let (count, dirs) = remove_dir_subtree_rows_in_tx(conn, &old_path)?;
                        old_count += count;
                        old_dirs += dirs;
                    } else {
                        check_child(conn, row, &mut changed_children)?;
                    }
                    conn.prepare_cached("UPDATE entries SET is_dir=?1, name=?2 WHERE id=?3")?
                        .execute(params![row.is_dir, row.name, entry_id])?;
                }
            }
        }
    }
    for (_key, (entry_id, old_name, was_dir)) in existing {
        if was_dir {
            let old_path = join_child(directory, &old_name);
            let (count, dirs) = remove_dir_subtree_rows_in_tx(conn, &old_path)?;
            old_count += count;
            old_dirs += dirs;
        }
        conn.prepare_cached("DELETE FROM entries WHERE id=?1")?
            .execute(params![entry_id])?;
    }
    Ok((old_count, old_dirs, changed_children))
}

/// 在一个事务里写完缓冲中的全部目录，提交成功后一次性更新内存计数。
///
/// 条目计数有变化时在同一事务里写入 meta。`changed_out` 非空时收集需要继续枚举的子目录路径。
fn flush_pending_scan_dirs(
    conn: &Connection,
    shared: &Shared,
    scan_id: i64,
    pending: &mut Vec<PendingScanDir>,
    counts: &mut Counts,
    changed_out: Option<&mut Vec<String>>,
) -> rusqlite::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let mut next_counts = counts.clone();
    let mut changed: Vec<String> = Vec::new();
    let tx = conn.unchecked_transaction()?;
    for item in pending.iter() {
        let (root_entries_delta, root_dirs_delta) = if let Some(row) = item.root_row.as_ref() {
            apply_root_row_delta_in_tx(&tx, shared, &item.directory, row, scan_id)?
        } else {
            (0, 0)
        };
        let new_count = item.rows.len() as i64;
        let new_dirs = item.new_dirs;
        let (old_count, old_dirs, child_changed) =
            apply_rescan_delta_in_tx(&tx, shared, item, scan_id)?;
        if changed_out.is_some() {
            changed.extend(child_changed);
        }
        next_counts.entries =
            (next_counts.entries + root_entries_delta + new_count - old_count).max(0);
        next_counts.dirs = (next_counts.dirs + root_dirs_delta + new_dirs - old_dirs).max(0);
        next_counts.files =
            (next_counts.files + (root_entries_delta - root_dirs_delta) + (new_count - new_dirs)
                - (old_count - old_dirs))
                .max(0);
    }
    if next_counts != *counts {
        write_counts_meta(&tx, &next_counts)?;
    }
    tx.commit()?;
    // 扫描期间 wal_autocheckpoint=0：每批提交后做一次 PASSIVE 检查点（不等待读事务，
    // 不阻塞扫描线程），把 WAL 峰值限制在单批写入量附近。
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    pending.clear();
    *counts = next_counts;
    if let Some(out) = changed_out {
        out.extend(changed);
    }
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
        flush_pending_scan_dirs(conn, shared, scan_id, pending, &mut counts, None)
            .map_err(sqlite_error)?;
    }
    state.counts = counts;
    *pending_rows = 0;
    Ok(())
}

impl FileIndex {
    pub fn remove_subtree(&self, path: &str) -> Result<(usize, usize), IndexError> {
        let directory = expand_path(path);
        // 大树按批删除并在批间释放状态锁（见 delete_subtree_batched）。
        let (old_count, old_dirs) = delete_subtree_batched(&self.shared, &directory, None, None)?;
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
        let (old_count, old_dirs) =
            delete_subtree_batched(&self.shared, &directory, Some(scan_id), None)?;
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
        let root_is_configured = configured_roots.contains(&root_key);
        let mut root_row: Option<EntryRow> = None;
        if !root_is_configured {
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
                root_row = Some(EntryRow {
                    name,
                    is_dir: 1,
                    bucket: first_char(&name_key),
                    name_cf: name_key,
                    dir_meta: DirMeta::pending(),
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
            let collected = collect_directory(&self.shared, &directory, Some(&stop), None, true);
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
            let self_meta = collected.self_meta.unwrap_or_else(DirMeta::pending);
            let is_root = root_is_configured && directory == root_path;
            pending.push(PendingScanDir {
                directory,
                self_meta,
                rows: collected.rows,
                new_dirs,
                root_row: root_for_dir,
                is_root,
            });
            if pending_rows >= SCAN_FLUSH_ROWS || pending.len() >= SCAN_FLUSH_DIRS {
                flush_rescan_pending(&self.shared, scan_id, &mut pending, &mut pending_rows)?;
            }
            stack.extend(collected.subdirs.into_iter().map(|(path, _)| path));
        }
        flush_rescan_pending(&self.shared, scan_id, &mut pending, &mut pending_rows)?;

        let (directory, _, upper) = subtree_bounds(&root_path);
        let Some((deleted_count, deleted_dirs)) = cleanup_in_scope(
            &self.shared,
            Some(&root_path),
            Some((directory.as_str(), upper.as_str())),
            scan_id,
            &stop,
        )?
        else {
            return Err(self.superseded_or_rescan_error(
                scan_id,
                &root_path,
                "目录枚举未完成或已取消，已保留未处理部分旧索引",
            ));
        };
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
    ///
    /// 返回 `path` 在 dirs 表中是否已有行（供服务层判断 `SyncEntry` 的前置条件）。
    pub fn has_dir(&self, path: &str) -> bool {
        let directory = expand_path(path);
        let state = self.shared.lock_state();
        let Some(conn) = state.conn.as_ref() else {
            return false;
        };
        dir_id_by_path(conn, &directory).ok().flatten().is_some()
    }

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
                    collect_directory(&self.shared, &directory, Some(stop), None, true)
                };
                if collected.cancelled || stop.load(Ordering::SeqCst) {
                    return Err(batch_cancelled(path));
                }
                if !collected.completed {
                    return Ok(PreparedOp::RescanDirFailed { path: path.clone() });
                }
                let is_root = is_configured_root(&self.shared, &directory);
                Ok(PreparedOp::RescanDirDelta {
                    path: path.clone(),
                    directory,
                    self_meta: collected.self_meta.unwrap_or_else(DirMeta::pending),
                    is_root,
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
            MaintOp::SyncEntry(path) => {
                let target = expand_path(path);
                let parent = dirname(&target);
                let name = basename(&target);
                let name_cf = normalize_text_without_trim(&name).to_lowercase();
                let absent = |path: &str, parent: String, name_cf: String| {
                    Ok(PreparedOp::SyncEntryAbsent {
                        path: path.to_string(),
                        parent,
                        name_cf,
                    })
                };
                match fs::symlink_metadata(&target) {
                    Err(_) => absent(path, parent, name_cf),
                    Ok(metadata) => {
                        use std::os::windows::fs::MetadataExt;
                        if metadata.file_type().is_symlink()
                            || self.shared.is_path_excluded(&target)
                            || name.is_empty()
                        {
                            return absent(path, parent, name_cf);
                        }
                        if metadata.is_dir() {
                            if is_reparse_point(metadata.file_attributes()) {
                                return absent(path, parent, name_cf);
                            }
                            let mut tree = prepare_tree_op(&self.shared, path, &target, stop)?;
                            tree.clear_subtree = true;
                            Ok(PreparedOp::Tree(tree))
                        } else if metadata.is_file() {
                            Ok(PreparedOp::SyncEntryFile {
                                path: path.clone(),
                                parent,
                                name,
                                bucket: first_char(&name_cf),
                                name_cf,
                            })
                        } else {
                            absent(path, parent, name_cf)
                        }
                    }
                }
            }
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
                        self_meta,
                        is_root,
                        rows,
                        new_dirs,
                    } => {
                        let new_count = rows.len() as i64;
                        let item = PendingScanDir {
                            directory,
                            self_meta,
                            rows,
                            new_dirs,
                            root_row: None,
                            is_root,
                        };
                        let (old_count, old_dirs, _changed) =
                            apply_rescan_delta_in_tx(&tx, &self.shared, &item, scan_id)
                                .map_err(sqlite_error)?;
                        counts.entries += new_count - old_count;
                        counts.dirs += new_dirs - old_dirs;
                        counts.files += (new_count - new_dirs) - (old_count - old_dirs);
                        outcome.done.push(path);
                    }
                    PreparedOp::RescanDirFailed { path } => outcome.failed.push(path),
                    PreparedOp::SyncEntryAbsent {
                        path,
                        parent,
                        name_cf,
                    } => {
                        let Some(parent_id) = dir_id_by_path(&tx, &parent).map_err(sqlite_error)?
                        else {
                            outcome.fallback.push(path);
                            continue;
                        };
                        let rows: Vec<(i64, String, bool)> = {
                            let mut stmt = tx
                                .prepare(
                                    "SELECT id, name, is_dir FROM entries \
                                     WHERE dir_id=?1 AND name_cf=?2 ORDER BY id",
                                )
                                .map_err(sqlite_error)?;
                            let mapped = stmt
                                .query_map(params![parent_id, name_cf], |row| {
                                    Ok((
                                        row.get::<_, i64>(0)?,
                                        row.get::<_, String>(1)?,
                                        row.get::<_, i64>(2)? != 0,
                                    ))
                                })
                                .map_err(sqlite_error)?;
                            mapped
                                .collect::<rusqlite::Result<Vec<_>>>()
                                .map_err(sqlite_error)?
                        };
                        for (entry_id, old_name, was_dir) in rows {
                            if was_dir {
                                let old_path = join_child(&parent, &old_name);
                                let (count, dirs) = remove_dir_subtree_rows_in_tx(&tx, &old_path)
                                    .map_err(sqlite_error)?;
                                subtract_counts(&mut counts, count, dirs);
                            }
                            tx.execute("DELETE FROM entries WHERE id=?1", params![entry_id])
                                .map_err(sqlite_error)?;
                            counts.entries = (counts.entries - 1).max(0);
                            if was_dir {
                                counts.dirs = (counts.dirs - 1).max(0);
                            } else {
                                counts.files = (counts.files - 1).max(0);
                            }
                        }
                        outcome.done.push(path);
                    }
                    PreparedOp::SyncEntryFile {
                        path,
                        parent,
                        name,
                        bucket,
                        name_cf,
                    } => {
                        let Some(parent_id) = dir_id_by_path(&tx, &parent).map_err(sqlite_error)?
                        else {
                            outcome.fallback.push(path);
                            continue;
                        };
                        let rows: Vec<(i64, String, bool)> = {
                            let mut stmt = tx
                                .prepare(
                                    "SELECT id, name, is_dir FROM entries \
                                     WHERE dir_id=?1 AND name_cf=?2 ORDER BY id",
                                )
                                .map_err(sqlite_error)?;
                            let mapped = stmt
                                .query_map(params![parent_id, name_cf], |row| {
                                    Ok((
                                        row.get::<_, i64>(0)?,
                                        row.get::<_, String>(1)?,
                                        row.get::<_, i64>(2)? != 0,
                                    ))
                                })
                                .map_err(sqlite_error)?;
                            mapped
                                .collect::<rusqlite::Result<Vec<_>>>()
                                .map_err(sqlite_error)?
                        };
                        let mut rows = rows.into_iter();
                        if let Some((entry_id, old_name, was_dir)) = rows.next() {
                            if was_dir {
                                let old_path = join_child(&parent, &old_name);
                                let (count, dirs) = remove_dir_subtree_rows_in_tx(&tx, &old_path)
                                    .map_err(sqlite_error)?;
                                subtract_counts(&mut counts, count, dirs);
                                counts.dirs = (counts.dirs - 1).max(0);
                                counts.files += 1;
                            }
                            tx.execute(
                                "UPDATE entries SET name=?1, is_dir=0, bucket=?2, name_cf=?3, scan_id=?4 \
                                 WHERE id=?5",
                                params![name, bucket, name_cf, scan_id, entry_id],
                            )
                            .map_err(sqlite_error)?;
                            // 同名残留的重复行（大小写不同）一并清理。
                            for (dup_id, dup_name, dup_dir) in rows {
                                if dup_dir {
                                    let old_path = join_child(&parent, &dup_name);
                                    let (count, dirs) =
                                        remove_dir_subtree_rows_in_tx(&tx, &old_path)
                                            .map_err(sqlite_error)?;
                                    subtract_counts(&mut counts, count, dirs);
                                }
                                tx.execute("DELETE FROM entries WHERE id=?1", params![dup_id])
                                    .map_err(sqlite_error)?;
                                counts.entries = (counts.entries - 1).max(0);
                                if dup_dir {
                                    counts.dirs = (counts.dirs - 1).max(0);
                                } else {
                                    counts.files = (counts.files - 1).max(0);
                                }
                            }
                        } else {
                            tx.execute(
                                "INSERT INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
                                 VALUES (?1, ?2, 0, ?3, ?4, ?5)",
                                params![parent_id, name, bucket, name_cf, scan_id],
                            )
                            .map_err(sqlite_error)?;
                            counts.entries += 1;
                            counts.files += 1;
                        }
                        outcome.done.push(path);
                    }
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
                            if tree.clear_subtree {
                                let (old_count, old_dirs) =
                                    remove_dir_subtree_rows_in_tx(&tx, &tree.root_path)
                                        .map_err(sqlite_error)?;
                                subtract_counts(&mut counts, old_count, old_dirs);
                            }
                            for item in &dirs {
                                let (root_entries_delta, root_dirs_delta) =
                                    if let Some(row) = item.root_row.as_ref() {
                                        apply_root_row_delta_in_tx(
                                            &tx,
                                            &self.shared,
                                            &tree.root_path,
                                            row,
                                            scan_id,
                                        )
                                        .map_err(sqlite_error)?
                                    } else {
                                        (0, 0)
                                    };
                                let new_count = item.rows.len() as i64;
                                let new_dirs = item.new_dirs;
                                let (old_count, old_dirs, _changed) =
                                    apply_rescan_delta_in_tx(&tx, &self.shared, item, scan_id)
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
                            let base_roots = cleanup_base_roots(&self.shared, Some(lower.as_str()));
                            let Some(invalid) = collect_invalid_top_dirs_conn(
                                &tx,
                                &base_roots,
                                Some((lower.as_str(), upper.as_str())),
                                stop,
                            )
                            .map_err(sqlite_error)?
                            else {
                                return Err(batch_cancelled(&tree.path));
                            };
                            let mut deleted_count = 0i64;
                            let mut deleted_dirs = 0i64;
                            for path in invalid {
                                let (count, dirs) =
                                    remove_subtree_in_tx(&tx, &path).map_err(sqlite_error)?;
                                deleted_count += count;
                                deleted_dirs += dirs;
                            }
                            subtract_counts(&mut counts, deleted_count, deleted_dirs);
                            // v3：补扫父目录中落在范围内的同前缀兄弟失效条目（见 cleanup_sibling_entries_conn）。
                            let (sibling_entries, sibling_dirs) = cleanup_sibling_entries_conn(
                                &tx,
                                &dirname(lower.as_str()),
                                &base_roots,
                                lower.as_str(),
                                upper.as_str(),
                            )
                            .map_err(sqlite_error)?;
                            deleted_count += sibling_entries;
                            deleted_dirs += sibling_dirs;
                            subtract_counts(&mut counts, sibling_entries, sibling_dirs);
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
            write_counts_meta(&tx, &counts).map_err(sqlite_error)?;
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

        // 候选分三层：先 (a) 名称前缀（走 name_cf 索引，按名字长度取最短，与排序偏好一致），
        // 再 (b) 名称包含（表扫描），最后 (c) 目录路径包含（dirs 表只有目录行）。
        // 每层受剩余额度约束，总数不超过 CANDIDATE_CAP；(a) 层优先占满，不会因分层被丢弃。
        let candidate_limit = limit.saturating_mul(CANDIDATE_FACTOR).min(CANDIDATE_CAP);
        let state = self.shared.lock_state();
        let mut hits: Vec<FileHit> = Vec::new();
        {
            let Some(conn) = state.conn.as_ref() else {
                return Vec::new();
            };
            let mut seen: HashSet<(String, String)> = HashSet::new();
            let collect = |layer: rusqlite::Result<Vec<FileHit>>,
                           hits: &mut Vec<FileHit>,
                           seen: &mut HashSet<(String, String)>|
             -> bool {
                match layer {
                    Ok(rows) => {
                        for hit in rows {
                            if hits.len() >= candidate_limit {
                                break;
                            }
                            if seen.insert((hit.parent.clone(), hit.name.clone())) {
                                hits.push(hit);
                            }
                        }
                        true
                    }
                    Err(error) => {
                        crate::logging::error(&format!("文件索引检索失败：{error}"));
                        false
                    }
                }
            };
            let a_budget = candidate_limit;
            if !collect(
                search_name_prefix(conn, &clean_terms, a_budget),
                &mut hits,
                &mut seen,
            ) {
                return Vec::new();
            }
            // (b)(c) 是表扫描层：共用一份时间预算，超时由 SQLite 进度回调中断当前查询，
            // 丢弃该层已收集的部分行（表扫描顺序无意义，半截结果会污染排序），只保留更早层结果。
            let budget_nanos = self
                .shared
                .search_supplement_budget_nanos
                .load(Ordering::Relaxed);
            let supplement_budget = Duration::from_nanos(budget_nanos);
            let deadline =
                (!supplement_budget.is_zero()).then(|| Instant::now() + supplement_budget);
            let mut interrupted = false;
            let b_budget = candidate_limit.saturating_sub(hits.len());
            // 只有 (a) 层不足以填满结果上限时才补 (b)(c)；(a) 层已足够时无需为补充层做全表扫描。
            if hits.len() < limit && b_budget > 0 && !supplement_budget.is_zero() {
                match run_with_deadline(conn, deadline, || {
                    search_name_contains(conn, &clean_terms, b_budget)
                }) {
                    Ok(rows) => {
                        append_layer(rows, &mut hits, &mut seen, candidate_limit);
                    }
                    Err(error) if is_interrupted(&error) => interrupted = true,
                    Err(error) => {
                        crate::logging::error(&format!("文件索引检索失败：{error}"));
                        return Vec::new();
                    }
                }
            }
            let c_budget = candidate_limit.saturating_sub(hits.len());
            if !interrupted && hits.len() < limit && c_budget > 0 && !supplement_budget.is_zero() {
                match run_with_deadline(conn, deadline, || {
                    search_path_contains(conn, &clean_terms, c_budget)
                }) {
                    Ok(rows) => {
                        append_layer(rows, &mut hits, &mut seen, candidate_limit);
                    }
                    Err(error) if is_interrupted(&error) => {}
                    Err(error) => {
                        crate::logging::error(&format!("文件索引检索失败：{error}"));
                        return Vec::new();
                    }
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

    /// 测试接缝：设置检索 (b)(c) 补充层的时间预算；`Duration::ZERO` 时完全跳过补充层。
    #[doc(hidden)]
    pub fn set_search_supplement_budget_for_test(&self, budget: Duration) {
        self.shared.search_supplement_budget_nanos.store(
            u64::try_from(budget.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// 测试接缝：安装本索引实例的目录枚举钩子（替代共享全局 `ENUM_HOOK`）。
    #[doc(hidden)]
    pub fn set_enum_hook_for_test(&self, hook: Option<IndexTestHook>) {
        *self
            .shared
            .enum_test_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// 测试接缝：安装本索引实例的分批删除批间钩子（替代共享全局 `DELETE_BATCH_HOOK`）。
    #[doc(hidden)]
    pub fn set_delete_batch_hook_for_test(&self, hook: Option<IndexTestHook>) {
        *self
            .shared
            .delete_batch_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// 测试接缝：安装本索引实例的「计数后、删除前」连接钩子。
    #[doc(hidden)]
    pub fn set_delete_before_statement_hook_for_test(&self, hook: Option<IndexConnTestHook>) {
        *self
            .shared
            .delete_before_statement_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    /// 测试接缝：读取索引连接当前的 `PRAGMA wal_autocheckpoint`。
    #[doc(hidden)]
    pub fn wal_autocheckpoint_for_test(&self) -> Option<i64> {
        let state = self.shared.lock_state();
        let conn = state.conn.as_ref()?;
        conn.query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))
            .ok()
    }

    /// 测试接缝：在同一把状态锁下读取扫描中标志与 PRAGMA wal_autocheckpoint，
    /// 仅当索引正处于扫描中时返回其值，避免分两次加锁读取造成的竞态。
    #[doc(hidden)]
    pub fn scanning_wal_autocheckpoint_for_test(&self) -> Option<i64> {
        let state = self.shared.lock_state();
        if !state.scanning {
            return None;
        }
        let conn = state.conn.as_ref()?;
        conn.query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))
            .ok()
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

/// 把一层检索结果去重后追加到候选集，不超过 `candidate_limit`。
fn append_layer(
    rows: Vec<FileHit>,
    hits: &mut Vec<FileHit>,
    seen: &mut HashSet<(String, String)>,
    candidate_limit: usize,
) {
    for hit in rows {
        if hits.len() >= candidate_limit {
            break;
        }
        if seen.insert((hit.parent.clone(), hit.name.clone())) {
            hits.push(hit);
        }
    }
}

/// SQLite 进度回调：到达截止时间返回非 0 中断当前查询。
extern "C" fn search_deadline_callback(data: *mut std::ffi::c_void) -> std::os::raw::c_int {
    if data.is_null() {
        return 0;
    }
    // SAFETY: data 指向 run_with_deadline 栈上的 Instant，回调只在查询期间由 SQLite 同步调用。
    let deadline = unsafe { &*(data as *const Instant) };
    i32::from(Instant::now() >= *deadline)
}

/// 给一次查询装上截止时间进度回调，查询返回（或提前返回错误）时清除。
fn run_with_deadline<T>(
    conn: &Connection,
    deadline: Option<Instant>,
    query: impl FnOnce() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let Some(deadline) = deadline else {
        return query();
    };
    struct ResetProgress<'a>(&'a Connection);
    impl Drop for ResetProgress<'_> {
        fn drop(&mut self) {
            // SAFETY: 清除本连接上的进度回调（句柄来自存活的连接）。
            unsafe {
                rusqlite::ffi::sqlite3_progress_handler(
                    self.0.handle(),
                    0,
                    None,
                    std::ptr::null_mut(),
                );
            }
        }
    }
    // SAFETY: deadline 在本函数栈上存活到查询返回，回调同步读取；句柄来自存活的连接。
    unsafe {
        rusqlite::ffi::sqlite3_progress_handler(
            conn.handle(),
            SEARCH_PROGRESS_STEPS,
            Some(search_deadline_callback),
            (&deadline as *const Instant).cast_mut().cast(),
        );
    }
    let _reset = ResetProgress(conn);
    query()
}

fn is_interrupted(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(err, _)
            if err.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

/// 名字前缀范围的上界：把最后一个可递增字符加一；全为最大码点时返回 `None`。
fn next_prefix(term: &str) -> Option<String> {
    let mut chars: Vec<char> = term.chars().collect();
    while let Some(last) = chars.pop() {
        if let Some(next) = char::from_u32(u32::from(last) + 1) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// 检索层 (a)：名称前缀（首词前缀走 `name_cf` 索引，其余词包含），按名字长度升序取最短。
fn search_name_prefix(
    conn: &Connection,
    terms: &[String],
    budget: usize,
) -> rusqlite::Result<Vec<FileHit>> {
    let Some((first, rest)) = terms.split_first() else {
        return Ok(Vec::new());
    };
    if budget == 0 {
        return Ok(Vec::new());
    }
    let mut sql = String::from(
        "SELECT e.name, d.path, e.is_dir FROM entries e JOIN dirs d ON d.id = e.dir_id \
         WHERE e.name_cf >= ?1",
    );
    let mut values: Vec<Value> = vec![Value::Text(first.clone())];
    let mut index = 2;
    if let Some(upper) = next_prefix(first) {
        sql.push_str(&format!(" AND e.name_cf < ?{index}"));
        values.push(Value::Text(upper));
        index += 1;
    }
    for term in rest {
        sql.push_str(&format!(" AND e.name_cf LIKE ?{index} ESCAPE '\\'"));
        values.push(Value::Text(format!("%{}%", like_escape(term))));
        index += 1;
    }
    sql.push_str(&format!(
        " ORDER BY length(e.name) ASC, e.name_cf ASC, d.path COLLATE NOCASE ASC LIMIT ?{index}"
    ));
    values.push(Value::Integer(i64::try_from(budget).unwrap_or(i64::MAX)));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        Ok(FileHit {
            name: row.get(0)?,
            parent: row.get(1)?,
            is_dir: row.get::<_, i64>(2)? != 0,
            is_drive: false,
        })
    })?;
    rows.collect()
}

/// 检索层 (b)：名称包含全部词（`name_cf LIKE`）。
fn search_name_contains(
    conn: &Connection,
    terms: &[String],
    budget: usize,
) -> rusqlite::Result<Vec<FileHit>> {
    if budget == 0 || terms.is_empty() {
        return Ok(Vec::new());
    }
    let clauses = vec!["e.name_cf LIKE ? ESCAPE '\\'"; terms.len()].join(" AND ");
    let sql = format!(
        "SELECT e.name, d.path, e.is_dir FROM entries e JOIN dirs d ON d.id = e.dir_id \
         WHERE {clauses} LIMIT ?"
    );
    let mut values: Vec<Value> = terms
        .iter()
        .map(|term| Value::Text(format!("%{}%", like_escape(term))))
        .collect();
    values.push(Value::Integer(i64::try_from(budget).unwrap_or(i64::MAX)));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        Ok(FileHit {
            name: row.get(0)?,
            parent: row.get(1)?,
            is_dir: row.get::<_, i64>(2)? != 0,
            is_drive: false,
        })
    })?;
    rows.collect()
}

/// 检索层 (c)：目录路径包含全部词（只扫 `dirs.path`，行数为目录数量级）。
fn search_path_contains(
    conn: &Connection,
    terms: &[String],
    budget: usize,
) -> rusqlite::Result<Vec<FileHit>> {
    if budget == 0 || terms.is_empty() {
        return Ok(Vec::new());
    }
    let clauses = vec!["d.path LIKE ? ESCAPE '\\'"; terms.len()].join(" AND ");
    let sql = format!(
        "SELECT e.name, d.path, e.is_dir FROM dirs d CROSS JOIN entries e ON e.dir_id = d.id \
         WHERE {clauses} LIMIT ?"
    );
    let mut values: Vec<Value> = terms
        .iter()
        .map(|term| Value::Text(format!("%{}%", like_escape(term))))
        .collect();
    values.push(Value::Integer(i64::try_from(budget).unwrap_or(i64::MAX)));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        Ok(FileHit {
            name: row.get(0)?,
            parent: row.get(1)?,
            is_dir: row.get::<_, i64>(2)? != 0,
            is_drive: false,
        })
    })?;
    rows.collect()
}

fn initialize_schema(
    conn: &Connection,
    db_path: &Path,
    hooks: &MigrationTestHooks,
) -> Result<(), IndexError> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sqlite_error)?;
    let migrating_legacy = version != i64::from(SCHEMA_VERSION) && version != 0;
    if migrating_legacy {
        let db_size = fs::metadata(db_path).map(|meta| meta.len()).unwrap_or(0);
        let required = db_size / 10;
        let available = match hooks.available_bytes {
            Some(bytes) => bytes,
            None => disk_available_bytes(db_path).unwrap_or(u64::MAX),
        };
        if available < required {
            return Err(IndexError::Open(format!(
                "磁盘空间不足，无法升级索引库：至少需要 {required} 字节可用空间，当前仅 {available} 字节"
            )));
        }
    }
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .map_err(sqlite_error)?;
    if version != i64::from(SCHEMA_VERSION) {
        let legacy = version != 0;
        // 丢弃旧表、建 v3 表、写 user_version 与待 VACUUM 标记放在同一事务：
        // 提交前任一步失败都回滚为完整旧库，下次打开重试迁移。
        let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
        tx.execute_batch(
            "DROP TABLE IF EXISTS entries; DROP TABLE IF EXISTS dirs; DROP TABLE IF EXISTS meta;",
        )
        .map_err(sqlite_error)?;
        create_schema(&tx).map_err(sqlite_error)?;
        tx.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))
            .map_err(sqlite_error)?;
        if legacy {
            write_meta(&tx, META_VACUUM_PENDING, "1").map_err(sqlite_error)?;
        }
        if let Some(hook) = &hooks.before_commit
            && let Err(message) = hook(&tx)
        {
            return Err(IndexError::Sqlite(format!(
                "索引库迁移提交前失败：{message}"
            )));
        }
        tx.commit().map_err(sqlite_error)?;
        if legacy {
            try_vacuum_index(conn, hooks, "升级");
        }
    } else {
        create_schema(conn).map_err(sqlite_error)?;
        let pending = read_meta(conn, META_VACUUM_PENDING).map_err(sqlite_error)?;
        if pending.as_deref() == Some("1") {
            try_vacuum_index(conn, hooks, "补做");
        }
    }
    Ok(())
}

/// 执行或注入 VACUUM：成功清除待回收标记，失败只记 warn 并保留标记供下次打开重试。
fn try_vacuum_index(conn: &Connection, hooks: &MigrationTestHooks, phase: &str) {
    let result = match &hooks.vacuum {
        Some(hook) => hook(conn),
        None => conn
            .execute_batch("VACUUM")
            .map_err(|error| error.to_string()),
    };
    match result {
        Ok(()) => {
            if let Err(error) = conn.execute(
                "DELETE FROM meta WHERE key=?1",
                params![META_VACUUM_PENDING],
            ) {
                crate::logging::warn(&format!(
                    "索引库{phase} VACUUM 成功但清除待回收标记失败：{error}"
                ));
            }
        }
        Err(error) => crate::logging::warn(&format!(
            "索引库{phase} VACUUM 失败，将在下次打开时重试：{error}"
        )),
    }
}

/// 查询数据库文件所在卷的可用空间（字节）；查询失败返回 `None`。
fn disk_available_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available: u64 = 0;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) }
        .ok()
        .map(|()| available)
}

fn create_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(CREATE_DIRS_SQL)?;
    conn.execute_batch(CREATE_DIRS_PARENT_NAME_INDEX_SQL)?;
    conn.execute_batch(CREATE_DIRS_FILE_ID_INDEX_SQL)?;
    conn.execute_batch(CREATE_ENTRIES_SQL)?;
    conn.execute_batch(CREATE_ENTRIES_DIR_NAME_INDEX_SQL)?;
    conn.execute_batch(CREATE_NAME_CF_INDEX_SQL)?;
    conn.execute_batch(CREATE_BUCKET_NAME_INDEX_SQL)?;
    conn.execute_batch(CREATE_META_SQL)?;
    Ok(())
}

fn read_meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", params![key], |row| {
        row.get::<_, String>(0)
    })
    .optional()
}

fn write_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

/// 把条目计数写入 meta（与业务写入在同一事务内调用）。
fn write_counts_meta(conn: &Connection, counts: &Counts) -> rusqlite::Result<()> {
    for (key, value) in [
        (META_COUNT_ENTRIES, counts.entries),
        (META_COUNT_DIRS, counts.dirs),
        (META_COUNT_FILES, counts.files),
    ] {
        write_meta(conn, key, &value.to_string())?;
    }
    Ok(())
}

fn read_counts_meta(conn: &Connection) -> rusqlite::Result<Counts> {
    let read = |key: &str| -> rusqlite::Result<i64> {
        Ok(read_meta(conn, key)?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0))
    };
    Ok(Counts {
        entries: read(META_COUNT_ENTRIES)?,
        dirs: read(META_COUNT_DIRS)?,
        files: read(META_COUNT_FILES)?,
    })
}

/// 打开索引时从 meta 读取条目计数（不再 `COUNT(*)` 全表）。
fn refresh_counts_locked(state: &mut State) -> rusqlite::Result<()> {
    let Some(conn) = state.conn.as_ref() else {
        return Ok(());
    };
    state.counts = read_counts_meta(conn)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// v3 目录表（dirs）辅助
// ---------------------------------------------------------------------------

/// 按路径（NOCASE）取目录行 `(id, mtime)`。
fn dir_row_by_path(conn: &Connection, path: &str) -> rusqlite::Result<Option<(i64, i64)>> {
    conn.query_row(
        "SELECT id, mtime FROM dirs WHERE path=?1",
        params![path],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )
    .optional()
}

/// 单块目录行的 stat 分类：返回 `(mtime 变化或待定, stat 失败或已不是目录)`。
fn classify_dirs_chunk(rows: &[(String, i64)]) -> (Vec<String>, Vec<String>) {
    use std::os::windows::fs::MetadataExt;
    let mut changed = Vec::new();
    let mut failed = Vec::new();
    for (path, stored_mtime) in rows {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                let mtime = metadata.last_write_time() as i64;
                if *stored_mtime == PENDING_MTIME || mtime != *stored_mtime {
                    changed.push(path.clone());
                }
            }
            _ => failed.push(path.clone()),
        }
    }
    (changed, failed)
}

/// 剪枝扫描的初始工作集：配置根 + 库中位于配置根范围内、磁盘 mtime 与记录不一致的
/// 已知目录；stat 失败（含已删除、已不是目录）的目录单独返回。目录行按 id 游标分批读取，
/// stat 在锁外分块并行执行。返回 `None` 表示连接已关闭或扫描已被取代。
fn collect_known_dir_paths(shared: &Shared, scan_id: i64) -> Option<(Vec<String>, Vec<String>)> {
    let mut rows: Vec<(String, i64)> = Vec::new();
    let mut last_id: i64 = 0;
    loop {
        let batch = {
            let state = shared.lock_state();
            if state.conn.is_none() || state.latest_scan_id != scan_id {
                return None;
            }
            let conn = state.conn.as_ref()?;
            let mut stmt = conn
                .prepare("SELECT id, path, mtime FROM dirs WHERE id > ?1 ORDER BY id LIMIT 4096")
                .ok()?;
            let collected: rusqlite::Result<Vec<(i64, String, i64)>> = stmt
                .query_map(params![last_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .and_then(|iter| iter.collect());
            collected.ok()?
        };
        if batch.is_empty() {
            break;
        }
        for (id, path, mtime) in batch {
            last_id = id;
            if path_within_roots(&shared.roots, &path) {
                rows.push((path, mtime));
            }
        }
    }
    let mut changed = Vec::new();
    let mut failed = Vec::new();
    if !rows.is_empty() {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 16);
        let chunk_size = rows.len().div_ceil(threads).max(1);
        let results: Vec<(Vec<String>, Vec<String>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = rows
                .chunks(chunk_size)
                .map(|chunk| scope.spawn(move || classify_dirs_chunk(chunk)))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap_or_default())
                .collect()
        });
        for (mut chunk_changed, mut chunk_failed) in results {
            changed.append(&mut chunk_changed);
            failed.append(&mut chunk_failed);
        }
    }
    let mut worklist: Vec<String> = shared.roots.clone();
    worklist.extend(changed);
    worklist.sort();
    worklist.dedup();
    failed.sort();
    failed.dedup();
    Some((worklist, failed))
}

fn dir_id_by_path(conn: &Connection, path: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT id FROM dirs WHERE path=?1", params![path], |row| {
        row.get::<_, i64>(0)
    })
    .optional()
}

fn is_configured_root(shared: &Shared, path: &str) -> bool {
    let key = scope_key(path);
    shared.roots.iter().any(|root| scope_key(root) == key)
}

/// 把 `old_path` 子树下（不含 `exclude_id` 行本身）的 dirs.path 前缀替换为 `new_path`。
fn rename_dir_subtree_paths(
    conn: &Connection,
    old_path: &str,
    new_path: &str,
    exclude_id: i64,
) -> rusqlite::Result<()> {
    let (prefix, upper) = strict_descendant_bounds(old_path);
    let old_len = old_path.chars().count() as i64;
    conn.execute(
        "UPDATE dirs SET path = ?1 || substr(path, ?2) \
         WHERE path >= ?3 AND path < ?4 AND id <> ?5",
        params![new_path, old_len + 1, prefix, upper, exclude_id],
    )?;
    Ok(())
}

/// 确保 `path`（及其缺失的祖先，直到已存在的行或配置根）在 dirs 中有行；
/// 缺失的中间行 `mtime = PENDING_MTIME`（剪枝扫描会补枚举）。返回 `path` 的 dirs.id。
fn ensure_dir_chain(conn: &Connection, shared: &Shared, path: &str) -> rusqlite::Result<i64> {
    if let Some(id) = dir_id_by_path(conn, path)? {
        return Ok(id);
    }
    let mut chain: Vec<String> = Vec::new();
    let mut current = path.to_string();
    let base_id = loop {
        if let Some(id) = dir_id_by_path(conn, &current)? {
            break id;
        }
        if is_configured_root(shared, &current) || current.is_empty() {
            let name = basename(&current);
            conn.execute(
                "INSERT INTO dirs (path, parent_id, name, mtime) VALUES (?1, NULL, ?2, ?3)",
                params![current, name, PENDING_MTIME],
            )?;
            break conn.last_insert_rowid();
        }
        let parent = dirname(&current);
        if parent == current || parent.is_empty() {
            let name = basename(&current);
            conn.execute(
                "INSERT INTO dirs (path, parent_id, name, mtime) VALUES (?1, NULL, ?2, ?3)",
                params![current, name, PENDING_MTIME],
            )?;
            break conn.last_insert_rowid();
        }
        chain.push(current);
        current = parent;
    };
    let mut parent_id = base_id;
    for missing in chain.iter().rev() {
        let name = basename(missing);
        conn.execute(
            "INSERT INTO dirs (path, parent_id, name, mtime) VALUES (?1, ?2, ?3, ?4)",
            params![missing, parent_id, name, PENDING_MTIME],
        )?;
        parent_id = conn.last_insert_rowid();
    }
    Ok(parent_id)
}

/// 目录自身被枚举时登记它的 dirs 行：按路径命中则更新元数据（含 mtime，表示内容已枚举）；
/// 未命中则先按 `file_id + created` 识别改名/移动（只改 dirs 行），否则新建。
fn upsert_self_dir_in_tx(
    conn: &Connection,
    shared: &Shared,
    path: &str,
    meta: &DirMeta,
    is_root: bool,
) -> rusqlite::Result<i64> {
    let existing = conn
        .query_row(
            "SELECT id, mtime, created, file_id FROM dirs WHERE path=?1",
            params![path],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, mtime, created, file_id)) = existing {
        if mtime != meta.mtime || created != meta.created {
            let file_id = if created != meta.created || file_id.is_empty() {
                resolved_file_id(meta, path)
            } else {
                file_id
            };
            conn.execute(
                "UPDATE dirs SET mtime=?1, created=?2, file_id=?3 WHERE id=?4",
                params![meta.mtime, meta.created, file_id, id],
            )?;
        }
        return Ok(id);
    }
    let file_id = resolved_file_id(meta, path);
    if !file_id.is_empty() {
        let adopted = conn
            .query_row(
                "SELECT id, path, mtime FROM dirs WHERE file_id=?1 AND created=?2 LIMIT 1",
                params![file_id, meta.created],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, old_path, _old_mtime)) = adopted
            && old_path != path
        {
            rename_dir_subtree_paths(conn, &old_path, path, id)?;
            let parent_id = if is_root {
                None
            } else {
                Some(ensure_dir_chain(conn, shared, &dirname(path))?)
            };
            let name = basename(path);
            conn.execute(
                "UPDATE dirs SET path=?1, parent_id=?2, name=?3, mtime=?4, created=?5, file_id=?6 \
                 WHERE id=?7",
                params![path, parent_id, name, meta.mtime, meta.created, file_id, id],
            )?;
            return Ok(id);
        }
    }
    let parent_id = if is_root {
        None
    } else {
        Some(ensure_dir_chain(conn, shared, &dirname(path))?)
    };
    let name = basename(path);
    conn.execute(
        "INSERT INTO dirs (path, parent_id, name, mtime, created, file_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![path, parent_id, name, meta.mtime, meta.created, file_id],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 目录元数据里的 file_id 缺失时（全量扫描枚举阶段不查询）按路径补查。
fn resolved_file_id(meta: &DirMeta, path: &str) -> String {
    if meta.file_id.is_empty() {
        file_id_of(path)
    } else {
        meta.file_id.clone()
    }
}

/// 父目录枚举到一个子目录时登记它的 dirs 行。
///
/// 返回 `(dirs.id, 子目录完整路径, 登记前记录的 mtime)`：调用方比较“登记前 mtime”与
/// 本次观察到的子目录 mtime，不一致（或为 [`PENDING_MTIME`]）就说明该子目录内容需要枚举。
/// 已有行只更新路径/父/名/created/file_id，**不更新 mtime**（mtime 只由该目录自身枚举时写入）。
fn ensure_child_dir_in_tx(
    conn: &Connection,
    parent_id: i64,
    parent_path: &str,
    row: &EntryRow,
) -> rusqlite::Result<(i64, String, i64)> {
    let path = join_child(parent_path, &row.name);
    let meta = &row.dir_meta;
    // 1) (parent_id, name COLLATE NOCASE)
    let by_name = conn
        .query_row(
            "SELECT id, path, mtime, created, file_id, name FROM dirs \
             WHERE parent_id=?1 AND name=?2 COLLATE NOCASE",
            params![parent_id, row.name],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, old_path, old_mtime, old_created, old_file_id, old_name)) = by_name {
        let replaced = old_created != meta.created
            || (!meta.file_id.is_empty() && old_file_id != meta.file_id);
        let effective_mtime = if replaced { PENDING_MTIME } else { old_mtime };
        if old_path != path || old_name != row.name {
            if old_path != path {
                rename_dir_subtree_paths(conn, &old_path, &path, id)?;
            }
            conn.execute(
                "UPDATE dirs SET path=?1, name=?2 WHERE id=?3",
                params![path, row.name, id],
            )?;
        }
        if replaced {
            let file_id = resolved_file_id(meta, &path);
            conn.execute(
                "UPDATE dirs SET mtime=?1, created=?2, file_id=?3 WHERE id=?4",
                params![PENDING_MTIME, meta.created, file_id, id],
            )?;
        }
        return Ok((id, path, effective_mtime));
    }
    // 2) 按路径（NOCASE）：目录被移动到这里（换了父目录）或大小写变化
    let by_path = conn
        .query_row(
            "SELECT id, parent_id, mtime, created, file_id, path FROM dirs WHERE path=?1",
            params![path],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, old_parent, old_mtime, old_created, old_file_id, old_path)) = by_path {
        let replaced = old_created != meta.created
            || (!meta.file_id.is_empty() && old_file_id != meta.file_id);
        let effective_mtime = if replaced { PENDING_MTIME } else { old_mtime };
        if old_path != path {
            rename_dir_subtree_paths(conn, &old_path, &path, id)?;
        }
        conn.execute(
            "UPDATE dirs SET path=?1, parent_id=?2, name=?3 WHERE id=?4",
            params![path, parent_id, row.name, id],
        )?;
        if replaced || old_parent != Some(parent_id) {
            let file_id = if replaced {
                resolved_file_id(meta, &path)
            } else if meta.file_id.is_empty() {
                old_file_id
            } else {
                meta.file_id.clone()
            };
            conn.execute(
                "UPDATE dirs SET mtime=?1, created=?2, file_id=?3 WHERE id=?4",
                params![effective_mtime, meta.created, file_id, id],
            )?;
        }
        return Ok((id, path, effective_mtime));
    }
    // 3) 按 file_id + created 识别同一父目录下的改名
    let file_id = resolved_file_id(meta, &path);
    if !file_id.is_empty() {
        let adopted = conn
            .query_row(
                "SELECT id, path, mtime FROM dirs WHERE file_id=?1 AND created=?2 LIMIT 1",
                params![file_id, meta.created],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, old_path, old_mtime)) = adopted {
            if old_path != path {
                rename_dir_subtree_paths(conn, &old_path, &path, id)?;
            }
            conn.execute(
                "UPDATE dirs SET path=?1, parent_id=?2, name=?3 WHERE id=?4",
                params![path, parent_id, row.name, id],
            )?;
            return Ok((id, path, old_mtime));
        }
    }
    // 4) 新目录：mtime 置 PENDING（内容尚未枚举）
    conn.execute(
        "INSERT INTO dirs (path, parent_id, name, mtime, created, file_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            path,
            parent_id,
            row.name,
            PENDING_MTIME,
            meta.created,
            file_id
        ],
    )?;
    Ok((conn.last_insert_rowid(), path, PENDING_MTIME))
}

fn maint_op_path(op: &MaintOp) -> &str {
    match op {
        MaintOp::RescanDir(path)
        | MaintOp::RemoveSubtree(path)
        | MaintOp::RescanTree(path)
        | MaintOp::SyncEntry(path) => path,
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
        self_meta: DirMeta,
        is_root: bool,
        rows: Vec<EntryRow>,
        new_dirs: i64,
    },
    /// 目录枚举失败：保留旧行，计入 `failed`
    RescanDirFailed { path: String },
    /// 精确路径已不存在（或不应收录）：删除父目录下同名 entries 行及目录子树
    SyncEntryAbsent {
        path: String,
        parent: String,
        name_cf: String,
    },
    /// 精确路径是普通文件：按 `(dir_id, name)` upsert
    SyncEntryFile {
        path: String,
        parent: String,
        name: String,
        bucket: String,
        name_cf: String,
    },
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
            | PreparedOp::SyncEntryAbsent { path, .. }
            | PreparedOp::SyncEntryFile { path, .. }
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
    /// 为真时先在事务里删掉根路径已有的整棵子树行再按枚举结果重建（`SyncEntry` 目录）。
    clear_subtree: bool,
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
        clear_subtree: false,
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
            root_row = Some(EntryRow {
                name,
                is_dir: 1,
                bucket: first_char(&name_key),
                name_cf: name_key,
                dir_meta: DirMeta::pending(),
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
        let collected = collect_directory(shared, &directory, Some(stop), None, true);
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
            self_meta: collected.self_meta.unwrap_or_else(DirMeta::pending),
            rows: collected.rows,
            new_dirs: collected.dirs_inc,
            root_row: root_for_dir,
            is_root: false,
        });
        stack.extend(collected.subdirs.into_iter().map(|(path, _)| path));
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

fn path_in_any_base(base_roots: &[String], path: &str) -> bool {
    let key = scope_key(path);
    base_roots
        .iter()
        .any(|root| path_within(&key, &scope_key(root)))
}

/// 清理时视为有效的根：配置根里命中排除规则的根不算有效根，`extra_root` 总是有效。
fn cleanup_base_roots(shared: &Shared, extra_root: Option<&str>) -> Vec<String> {
    let mut base_roots: Vec<String> = shared
        .roots
        .iter()
        .filter(|root| !shared.is_excluded_path(&path_key(root.as_str())))
        .cloned()
        .collect();
    if let Some(root) = extra_root {
        base_roots.push(root.to_string());
    }
    base_roots
}

/// 按 path 顺序分批扫描 dirs，找出父链已断开的最上层失效目录路径。
///
/// 有效性：路径落在某个有效根（配置根去掉命中排除规则的根，加 `extra_root`）范围内。
/// `range` 为 `Some((lower, upper))` 时只扫描该路径范围（子树重扫收尾）。
/// 扫描代次变化或取消时返回 `Ok(None)`。
fn collect_invalid_top_dirs(
    shared: &Shared,
    extra_root: Option<&str>,
    range: Option<(&str, &str)>,
    scan_id: i64,
    stop: &AtomicBool,
) -> Result<Option<Vec<String>>, IndexError> {
    let base_roots = cleanup_base_roots(shared, extra_root);
    let mut invalid: Vec<String> = Vec::new();
    let mut cursor = String::new();
    loop {
        let batch: Vec<DirCandidate> = {
            let state = shared.lock_state();
            if state.latest_scan_id != scan_id || stop.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let Some(conn) = state.conn.as_ref() else {
                return Err(IndexError::Closed);
            };
            fetch_invalid_batch(conn, range, &cursor).map_err(sqlite_error)?
        };
        if batch.is_empty() {
            break;
        }
        classify_invalid_batch(&base_roots, batch, &mut cursor, &mut invalid);
    }
    Ok(Some(invalid))
}

/// 清理候选目录：路径、parent_id、父目录行是否存在（LEFT JOIN 得到），以及父目录中
/// 指向它的 entries 条目是否存在（孤儿目录行的父条目被删除后应判无效）。
struct DirCandidate {
    path: String,
    parent_id: Option<i64>,
    parent_path: Option<String>,
    parent_entry_id: Option<i64>,
}

/// 候选目录在 v3 下是否有效：路径落在有效根内，且父链完整——配置根本身
/// （`parent_id IS NULL` 且路径等于某个有效根）或 `parent_id` 指向存在、路径为
/// `dirname(path)` 的父目录行，且父目录中存在同名的目录条目。
fn dir_candidate_valid(base_roots: &[String], candidate: &DirCandidate) -> bool {
    if !path_in_any_base(base_roots, &candidate.path) {
        return false;
    }
    match candidate.parent_id {
        None => base_roots
            .iter()
            .any(|root| scope_key(root) == scope_key(&candidate.path)),
        Some(_) => {
            candidate.parent_entry_id.is_some()
                && candidate
                    .parent_path
                    .as_deref()
                    .is_some_and(|parent| scope_key(parent) == scope_key(&dirname(&candidate.path)))
        }
    }
}

/// 按 `path` 游标取下一批清理候选（含父目录行与父条目信息）。
fn fetch_invalid_batch(
    conn: &Connection,
    range: Option<(&str, &str)>,
    cursor: &str,
) -> rusqlite::Result<Vec<DirCandidate>> {
    const BATCH_SIZE: i64 = 20_000;
    let map_row = |row: &rusqlite::Row<'_>| {
        Ok(DirCandidate {
            path: row.get(0)?,
            parent_id: row.get(1)?,
            parent_path: row.get(2)?,
            parent_entry_id: row.get(3)?,
        })
    };
    let mut rows: Vec<DirCandidate> = Vec::new();
    match range {
        Some((lower, upper)) => {
            let mut statement = conn.prepare(
                "SELECT d.path, d.parent_id, p.path, pe.id FROM dirs d \
                 LEFT JOIN dirs p ON p.id = d.parent_id \
                 LEFT JOIN entries pe ON pe.dir_id = d.parent_id AND pe.name = d.name COLLATE NOCASE AND pe.is_dir = 1 \
                 WHERE d.path >= ?1 AND d.path < ?2 AND d.path > ?3 \
                 ORDER BY d.path LIMIT ?4",
            )?;
            let mapped = statement.query_map(params![lower, upper, cursor, BATCH_SIZE], map_row)?;
            for row in mapped {
                rows.push(row?);
            }
        }
        None => {
            let mut statement = conn.prepare(
                "SELECT d.path, d.parent_id, p.path, pe.id FROM dirs d \
                 LEFT JOIN dirs p ON p.id = d.parent_id \
                 LEFT JOIN entries pe ON pe.dir_id = d.parent_id AND pe.name = d.name COLLATE NOCASE AND pe.is_dir = 1 \
                 WHERE d.path > ?1 ORDER BY d.path LIMIT ?2",
            )?;
            let mapped = statement.query_map(params![cursor, BATCH_SIZE], map_row)?;
            for row in mapped {
                rows.push(row?);
            }
        }
    }
    Ok(rows)
}

/// 从一批按 `path` 升序的候选目录中挑出失效的最上层目录（自身无效且父路径落在有效根内）。
fn classify_invalid_batch(
    base_roots: &[String],
    batch: Vec<DirCandidate>,
    cursor: &mut String,
    invalid: &mut Vec<String>,
) {
    for candidate in batch {
        cursor.clone_from(&candidate.path);
        if dir_candidate_valid(base_roots, &candidate) {
            continue;
        }
        invalid.push(candidate.path);
    }
}

/// 在给定连接/事务内（不取状态锁）找失效的最上层目录，供批量维护事务内收尾使用。
fn collect_invalid_top_dirs_conn(
    conn: &Connection,
    base_roots: &[String],
    range: Option<(&str, &str)>,
    stop: &AtomicBool,
) -> rusqlite::Result<Option<Vec<String>>> {
    let mut invalid: Vec<String> = Vec::new();
    let mut cursor = String::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let batch = fetch_invalid_batch(conn, range, &cursor)?;
        if batch.is_empty() {
            break;
        }
        classify_invalid_batch(base_roots, batch, &mut cursor, &mut invalid);
    }
    Ok(Some(invalid))
}

/// 分批删除一个目录子树（路径含自身，连同父目录里指向它的 entries 行），批间释放状态锁。
///
/// 行数不超过 [`DELETE_SINGLE_TX_ROWS`] 时在单个事务里完成；更大的子树按
/// [`DELETE_BATCH_ROWS`] 分批提交，每批之后释放状态锁让搜索/重扫继续。`scan_id` 为
/// `Some` 时每批都复查扫描代次与 `stop`（代次变化返回 [`IndexError::Scanning`]，
/// 取消返回 `Rescan`）；返回累计删除的 `(entries 行数, 其中目录数)`。
fn delete_subtree_batched(
    shared: &Shared,
    directory: &str,
    scan_id: Option<i64>,
    stop: Option<&AtomicBool>,
) -> Result<(i64, i64), IndexError> {
    let check = |state: &State| -> Result<(), IndexError> {
        if state.conn.is_none() {
            return Err(IndexError::Closed);
        }
        if let Some(expected) = scan_id {
            // 全量扫描自己的收尾清理在扫描进行中（`scanning == true`）也会走这里，
            // 只要扫描代次未变即允许；代次变化说明已有新扫描取代当前操作。
            if state.latest_scan_id != expected {
                return Err(IndexError::Scanning);
            }
            if stop.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                return Err(IndexError::Rescan {
                    path: directory.to_string(),
                    message: "目录枚举未完成或已取消，已保留未处理部分旧索引".to_string(),
                });
            }
        }
        Ok(())
    };
    // 先估算规模：小树单事务完成，保持调用方的整批原子性。
    let small = {
        let state = shared.lock_state();
        check(&state)?;
        let conn = state.conn.as_ref().expect("连接已检查");
        let (prefix, upper) = strict_descendant_bounds(directory);
        let (entries, dirs): (i64, i64) = conn
            .query_row(
                "SELECT \
                 (SELECT COUNT(*) FROM entries WHERE dir_id IN (SELECT id FROM dirs WHERE path=?1 OR (path >= ?2 AND path < ?3))) + \
                 (SELECT COUNT(*) FROM dirs WHERE path=?1 OR (path >= ?2 AND path < ?3)) + 1, 0",
                params![directory, prefix, upper],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(sqlite_error)?;
        entries as usize <= DELETE_SINGLE_TX_ROWS && dirs == 0
    };
    if small {
        let mut state = shared.lock_state();
        check(&state)?;
        let mut counts = state.counts.clone();
        let result = {
            let conn = state.conn.as_ref().expect("连接已检查");
            let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
            let (entries, dirs) = remove_subtree_in_tx(&tx, directory).map_err(sqlite_error)?;
            subtract_counts(&mut counts, entries, dirs);
            write_counts_meta(&tx, &counts).map_err(sqlite_error)?;
            tx.commit().map_err(sqlite_error)?;
            (entries, dirs)
        };
        state.counts = counts;
        return Ok(result);
    }
    let (prefix, upper) = strict_descendant_bounds(directory);
    let mut total_entries = 0i64;
    let mut total_dirs = 0i64;
    let mut parent_entry_done = false;
    loop {
        let mut state = shared.lock_state();
        check(&state)?;
        let mut counts = state.counts.clone();
        let mut batch_entries = 0i64;
        let mut batch_dirs = 0i64;
        let more: bool;
        {
            let conn = state.conn.as_ref().expect("连接已检查");
            let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
            if !parent_entry_done {
                parent_entry_done = true;
                let parent_path = dirname(directory);
                let name = basename(directory);
                if !name.is_empty()
                    && let Some(parent_id) =
                        dir_id_by_path(&tx, &parent_path).map_err(sqlite_error)?
                {
                    let mut statement = tx
                        .prepare(
                            "DELETE FROM entries WHERE dir_id=?1 AND name=?2 COLLATE NOCASE \
                             RETURNING is_dir",
                        )
                        .map_err(sqlite_error)?;
                    let mut rows = statement
                        .query(params![parent_id, name])
                        .map_err(sqlite_error)?;
                    while let Some(row) = rows.next().map_err(sqlite_error)? {
                        let is_dir: i64 = row.get(0).map_err(sqlite_error)?;
                        batch_entries += 1;
                        if is_dir != 0 {
                            batch_dirs += 1;
                        }
                    }
                }
            }
            let batch = DELETE_BATCH_ROWS as i64;
            run_conn_test_hook(&DELETE_BEFORE_STATEMENT_HOOK, &tx);
            run_conn_test_hook(&shared.delete_before_statement_hook, &tx);
            let mut batch_rows = 0i64;
            {
                let mut statement = tx
                    .prepare(
                        "DELETE FROM entries WHERE rowid IN (\
                         SELECT id FROM entries WHERE dir_id IN \
                         (SELECT id FROM dirs WHERE path=?1 OR (path >= ?2 AND path < ?3)) LIMIT ?4) \
                         RETURNING is_dir",
                    )
                    .map_err(sqlite_error)?;
                let mut rows = statement
                    .query(params![directory, prefix, upper, batch])
                    .map_err(sqlite_error)?;
                while let Some(row) = rows.next().map_err(sqlite_error)? {
                    let is_dir: i64 = row.get(0).map_err(sqlite_error)?;
                    batch_rows += 1;
                    batch_entries += 1;
                    if is_dir != 0 {
                        batch_dirs += 1;
                    }
                }
            }
            if batch_rows > 0 {
                more = batch_rows >= batch;
            } else {
                let deleted = tx
                    .execute(
                        "DELETE FROM dirs WHERE id IN (\
                         SELECT id FROM dirs WHERE path=?1 OR (path >= ?2 AND path < ?3) LIMIT ?4)",
                        params![directory, prefix, upper, batch],
                    )
                    .map_err(sqlite_error)?;
                more = deleted as i64 >= batch;
            }
            if batch_entries > 0 {
                subtract_counts(&mut counts, batch_entries, batch_dirs);
                write_counts_meta(&tx, &counts).map_err(sqlite_error)?;
            }
            tx.commit().map_err(sqlite_error)?;
        }
        if batch_entries > 0 {
            state.counts = counts;
            total_entries += batch_entries;
            total_dirs += batch_dirs;
        }
        drop(state);
        run_test_hook(&DELETE_BATCH_HOOK);
        run_test_hook(&shared.delete_batch_hook);
        if !more {
            // 目录行可能还有剩余：继续下一轮直到 entries 与 dirs 都删完。
            let (has_rows, _) = {
                let state = shared.lock_state();
                check(&state)?;
                let conn = state.conn.as_ref().expect("连接已检查");
                let dirs_left: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM dirs WHERE path=?1 OR (path >= ?2 AND path < ?3)",
                        params![directory, prefix, upper],
                        |row| row.get(0),
                    )
                    .map_err(sqlite_error)?;
                (dirs_left > 0, ())
            };
            if !has_rows {
                break;
            }
        }
        thread::yield_now();
    }
    Ok((total_entries, total_dirs))
}

/// 清理范围内失效目录（见 [`collect_invalid_top_dirs`]）及其子树，分批删除并让出锁。
/// 返回 `(entries 删除数, 其中目录数)`；扫描代次变化或取消时返回 `Ok(None)`。
fn cleanup_in_scope(
    shared: &Shared,
    extra_root: Option<&str>,
    range: Option<(&str, &str)>,
    scan_id: i64,
    stop: &AtomicBool,
) -> Result<Option<(i64, i64)>, IndexError> {
    let Some(invalid) = collect_invalid_top_dirs(shared, extra_root, range, scan_id, stop)? else {
        return Ok(None);
    };
    run_test_hook(&CLEANUP_HOOK);
    let base_roots = cleanup_base_roots(shared, extra_root);
    let mut total_entries = 0i64;
    let mut total_dirs = 0i64;
    for path in invalid {
        // 事务前复核：候选仍存在且父链仍断开才删除（钩子/并发维护可能已修复它）。
        let still_invalid = {
            let state = shared.lock_state();
            if state.latest_scan_id != scan_id || stop.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let Some(conn) = state.conn.as_ref() else {
                return Err(IndexError::Closed);
            };
            let candidate = conn
                .query_row(
                    "SELECT d.path, d.parent_id, p.path, pe.id FROM dirs d \
                     LEFT JOIN dirs p ON p.id = d.parent_id \
                     LEFT JOIN entries pe ON pe.dir_id = d.parent_id AND pe.name = d.name COLLATE NOCASE AND pe.is_dir = 1 \
                     WHERE d.path = ?1",
                    params![path],
                    |row| {
                        Ok(DirCandidate {
                            path: row.get(0)?,
                            parent_id: row.get(1)?,
                            parent_path: row.get(2)?,
                            parent_entry_id: row.get(3)?,
                        })
                    },
                )
                .optional()
                .map_err(sqlite_error)?;
            candidate.is_some_and(|candidate| !dir_candidate_valid(&base_roots, &candidate))
        };
        if !still_invalid {
            continue;
        }
        match delete_subtree_batched(shared, &path, Some(scan_id), Some(stop)) {
            Ok((entries, dirs)) => {
                total_entries += entries;
                total_dirs += dirs;
            }
            Err(IndexError::Scanning) => return Ok(None),
            Err(IndexError::Rescan { .. }) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    // v3：entries 不再存完整路径，范围清理只扫到 `dirs.path` 落在范围内的目录；
    // 子树根同前缀的兄弟条目（如 `temp\r.txt`，v2 时 path 字符串落在 [root, upper)）
    // 挂在范围外的父目录行下，这里补扫父目录中落在范围内的失效条目。
    if let Some((lower, upper)) = range {
        let (entries, dirs) =
            cleanup_sibling_entries_in_range(shared, &base_roots, lower, upper, scan_id, stop)?;
        total_entries += entries;
        total_dirs += dirs;
    }
    Ok(Some((total_entries, total_dirs)))
}

/// 删除父目录中完整路径落在 `[lower, upper)` 内且不属于任何有效根的 entries 条目。
/// 返回删除的 `(entries 行数, 其中目录条目数)`。
fn cleanup_sibling_entries_in_range(
    shared: &Shared,
    base_roots: &[String],
    lower: &str,
    upper: &str,
    scan_id: i64,
    stop: &AtomicBool,
) -> Result<(i64, i64), IndexError> {
    let parent = dirname(lower);
    let mut state = shared.lock_state();
    if state.latest_scan_id != scan_id || stop.load(Ordering::SeqCst) {
        return Ok((0, 0));
    }
    if state.conn.is_none() {
        return Err(IndexError::Closed);
    }
    let mut counts = state.counts.clone();
    let result = {
        let conn = state.conn.as_ref().expect("连接已检查");
        let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
        let (entries, dirs) = cleanup_sibling_entries_conn(&tx, &parent, base_roots, lower, upper)
            .map_err(sqlite_error)?;
        if entries > 0 {
            subtract_counts(&mut counts, entries, dirs);
            write_counts_meta(&tx, &counts).map_err(sqlite_error)?;
            tx.commit().map_err(sqlite_error)?;
        }
        (entries, dirs)
    };
    state.counts = counts;
    Ok(result)
}

/// 在给定连接/事务内删除父目录 `parent` 中完整路径落在 `[lower, upper)` 内且不属于
/// 任何有效根的 entries 条目。返回 `(entries 行数, 其中目录条目数)`。
fn cleanup_sibling_entries_conn(
    conn: &Connection,
    parent: &str,
    base_roots: &[String],
    lower: &str,
    upper: &str,
) -> rusqlite::Result<(i64, i64)> {
    let doomed: Vec<(i64, i64)> = {
        let mut statement = conn.prepare(
            "SELECT e.id, e.is_dir, \
             CASE WHEN substr(d.path,-1)='\\' THEN d.path || e.name ELSE d.path || '\\' || e.name END \
             FROM entries e JOIN dirs d ON d.id = e.dir_id WHERE d.path = ?1",
        )?;
        let mapped = statement.query_map(params![parent], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut doomed = Vec::new();
        for row in mapped {
            let (id, is_dir, full) = row?;
            if full.as_str() >= lower
                && full.as_str() < upper
                && !path_in_any_base(base_roots, &full)
            {
                doomed.push((id, is_dir));
            }
        }
        doomed
    };
    let mut entries = 0i64;
    let mut dirs = 0i64;
    for (id, is_dir) in &doomed {
        conn.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
        entries += 1;
        dirs += *is_dir;
    }
    Ok((entries, dirs))
}

/// 在已有事务内删除一个路径及其子树（含父目录里指向它自身的 entries 行），
/// 返回被删除的（总行数, 目录行数）。
fn remove_subtree_in_tx(conn: &Connection, directory: &str) -> rusqlite::Result<(i64, i64)> {
    let mut total = 0i64;
    let mut total_dirs = 0i64;
    let parent_path = dirname(directory);
    let name = basename(directory);
    if !name.is_empty()
        && let Some(parent_id) = dir_id_by_path(conn, &parent_path)?
    {
        let (count, dirs) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END),0) \
             FROM entries WHERE dir_id=?1 AND name=?2 COLLATE NOCASE",
            params![parent_id, name],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        conn.execute(
            "DELETE FROM entries WHERE dir_id=?1 AND name=?2 COLLATE NOCASE",
            params![parent_id, name],
        )?;
        total += count;
        total_dirs += dirs;
    }
    let (count, dirs) = remove_dir_subtree_rows_in_tx(conn, directory)?;
    total += count;
    total_dirs += dirs;
    Ok((total, total_dirs))
}

/// 在已有事务内只为子树根自己的行写差异：不存在则插入，存在且各字段相同则不写，
/// 不同则原地更新（不补盖 `scan_id`）。返回 `(entries 增量, dirs 增量)`。
///
/// v3 里根行挂在父目录的 dirs 行下：父目录缺失时沿配置根补齐 dirs 行（`mtime=-1`）。
fn apply_root_row_delta_in_tx(
    conn: &Connection,
    shared: &Shared,
    root_path: &str,
    row: &EntryRow,
    scan_id: i64,
) -> rusqlite::Result<(i64, i64)> {
    let parent_path = dirname(root_path);
    let parent_id = ensure_dir_chain(conn, shared, &parent_path)?;
    let existing = conn
        .query_row(
            "SELECT id, name, is_dir, bucket, name_cf FROM entries \
             WHERE dir_id=?1 AND name=?2 COLLATE NOCASE",
            params![parent_id, row.name],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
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
            let (_child_id, _path, _mtime) =
                ensure_child_dir_in_tx(conn, parent_id, &parent_path, row)?;
            conn.execute(
                "INSERT OR REPLACE INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    parent_id,
                    row.name,
                    row.is_dir,
                    row.bucket,
                    row.name_cf,
                    scan_id
                ],
            )?;
            (1, i64::from(row.is_dir != 0))
        }
        Some((id, name, is_dir, bucket, name_cf))
            if name == row.name
                && is_dir == row.is_dir
                && bucket == row.bucket
                && name_cf == row.name_cf =>
        {
            let _ = id;
            (0, 0)
        }
        Some((id, _, is_dir, _, _)) => {
            conn.execute(
                "UPDATE entries SET name=?1, is_dir=?2, bucket=?3, name_cf=?4 WHERE id=?5",
                params![row.name, row.is_dir, row.bucket, row.name_cf, id],
            )?;
            (0, i64::from(row.is_dir != 0) - i64::from(is_dir != 0))
        }
    };
    Ok(delta)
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
    let Some((deleted_count, deleted_dirs)) = cleanup_in_scope(shared, None, None, scan_id, stop)?
    else {
        return Ok(None);
    };
    let finished = local_iso_now();
    {
        let mut state = shared.lock_state();
        if state.conn.is_none() {
            return Err(IndexError::Closed);
        }
        if state.latest_scan_id != scan_id || stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        {
            let conn = state.conn.as_ref().expect("连接已检查");
            let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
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
        }
        state.errors = errors;
        state.last_scan_errors = failed_dirs.len() as i64;
        state.last_scan_iso = Some(finished.clone());
        state.completed_scan_id = scan_id;
        // 完整扫描成功结束后用一次 COUNT 核对持久化计数（维护路径不做全表 COUNT）。
        let actual = {
            let conn = state.conn.as_ref().expect("连接已检查");
            conn.query_row(
                "SELECT COUNT(*), \
                 COALESCE(SUM(is_dir != 0), 0), \
                 COALESCE(SUM(is_dir = 0), 0) FROM entries",
                [],
                |row| {
                    Ok(Counts {
                        entries: row.get(0)?,
                        dirs: row.get(1)?,
                        files: row.get(2)?,
                    })
                },
            )
            .map_err(sqlite_error)?
        };
        if actual != state.counts {
            {
                let conn = state.conn.as_ref().expect("连接已检查");
                let tx = conn.unchecked_transaction().map_err(sqlite_error)?;
                write_counts_meta(&tx, &actual).map_err(sqlite_error)?;
                tx.commit().map_err(sqlite_error)?;
            }
            crate::logging::info(&format!(
                "索引计数对账修正：entries {}→{}，dirs {}→{}，files {}→{}",
                state.counts.entries,
                actual.entries,
                state.counts.dirs,
                actual.dirs,
                state.counts.files,
                actual.files
            ));
            state.counts = actual;
        }
    }
    if deleted_count > 0 {
        crate::logging::info(&format!(
            "索引清理：全量扫描删除 {deleted_count} 条失效行（其中目录 {deleted_dirs} 个）"
        ));
    }
    Ok(Some(finished))
}

struct Collected {
    rows: Vec<EntryRow>,
    subdirs: Vec<(String, DirMeta)>,
    dirs_inc: i64,
    files_inc: i64,
    errors: i64,
    completed: bool,
    cancelled: bool,
    self_meta: Option<DirMeta>,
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
            self_meta: None,
        }
    }
}

/// 名字比较键：去掉零宽字符后转小写（与 `normalize_text_without_trim(...).to_lowercase()` 等价）。
fn name_cf_key(name: &str) -> String {
    if name.chars().any(|c| {
        matches!(
            c,
            '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
        )
    }) {
        normalize_text_without_trim(name).to_lowercase()
    } else {
        name.to_lowercase()
    }
}

fn collect_directory(
    shared: &Shared,
    directory: &str,
    stop: Option<&AtomicBool>,
    observed_meta: Option<DirMeta>,
    with_file_id: bool,
) -> Collected {
    run_test_hook(&ENUM_HOOK);
    run_test_hook(&shared.enum_test_hook);
    let mut collected = Collected::default();
    let iterator = match fs::read_dir(directory) {
        Ok(iterator) => iterator,
        Err(_) => {
            collected.errors += 1;
            collected.completed = false;
            return collected;
        }
    };
    // 父目录枚举时已从目录项缓存里拿到的元数据可以直接作为自身元数据（保守取更早的 mtime，
    // 内容在枚举期间变化只会让下次扫描再枚举一次）；没有才 stat 一次。
    collected.self_meta = match observed_meta {
        Some(meta) => Some(meta),
        None => read_dir_meta(directory),
    };
    use std::os::windows::fs::MetadataExt;
    // 排除路径比较键按父目录算一次，子项直接拼名字，避免每个条目都做一次 expand_path。
    let directory_key = if shared.exclude_paths.is_empty() {
        String::new()
    } else {
        path_key(directory)
    };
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
        let name_key = name_cf_key(&name);
        if !directory_key.is_empty() {
            let child_key = if directory_key.ends_with('\\') {
                format!("{directory_key}{name_key}")
            } else {
                format!("{directory_key}\\{name_key}")
            };
            if shared.is_excluded_path(&child_key) {
                continue;
            }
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
            // 目录元数据统一用 symlink_metadata（与增量扫描 classify_dirs_chunk / read_dir_meta 同源），
            // 避免 DirEntry::metadata 的目录项缓存时间戳与 stat 不一致导致无变化扫描误判；file_id 仍按需懒查。
            let entry_path = join_child(directory, &name);
            let metadata = match fs::symlink_metadata(&entry_path) {
                Ok(metadata) => metadata,
                Err(_) => {
                    collected.errors += 1;
                    continue;
                }
            };
            if is_reparse_point(metadata.file_attributes()) {
                // junction / 卷挂载点等不进入，避免循环和重复索引。
                continue;
            }
            let dir_meta = DirMeta {
                mtime: metadata.last_write_time() as i64,
                created: metadata.creation_time() as i64,
                file_id: if with_file_id {
                    file_id_of(&entry_path)
                } else {
                    String::new()
                },
            };
            let bucket = first_char(&name_key);
            collected.rows.push(EntryRow {
                name,
                is_dir: 1,
                bucket,
                name_cf: name_key,
                dir_meta: dir_meta.clone(),
            });
            collected.subdirs.push((entry_path, dir_meta));
            collected.dirs_inc += 1;
        } else if file_type.is_file() {
            let bucket = first_char(&name_key);
            collected.rows.push(EntryRow {
                name,
                is_dir: 0,
                bucket,
                name_cf: name_key,
                dir_meta: DirMeta::pending(),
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
    rebuild: bool,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scan_worker(&shared, scan_id, progress.as_deref(), &stop, rebuild)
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
        if let Some(conn) = state.conn.as_ref() {
            restore_wal_after_scan(conn);
        }
    }
    signal.finish();
}

/// 扫描结束后恢复自动 checkpoint，并把扫描期间堆积的 WAL 截断回主库文件。
fn restore_wal_after_scan(conn: &Connection) {
    let _ = conn.execute_batch(&format!(
        "PRAGMA wal_autocheckpoint = {WAL_AUTOCHECKPOINT_DEFAULT}"
    ));
    // 检查点在持有状态锁时执行：用零忙等避免有长读快照（或外部连接）时阻塞
    // 其他索引操作；截断失败就留待下一次 checkpoint。
    let _ = conn.busy_timeout(std::time::Duration::ZERO);
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    let _ = conn.busy_timeout(std::time::Duration::from_secs(30));
}

/// 把 `scan_worker` 缓冲的目录在一个事务里提交，并在提交后更新 `state.counts`。
/// 连接已关闭时丢弃缓冲并返回成功，由调用方按原有取消路径收尾。
fn flush_scan_pending(
    shared: &Shared,
    scan_id: i64,
    pending: &mut Vec<PendingScanDir>,
    pending_rows: &mut usize,
    errors: i64,
    changed_out: Option<&mut Vec<String>>,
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
        if flush_pending_scan_dirs(conn, shared, scan_id, pending, &mut counts, changed_out)
            .is_err()
        {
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
    rebuild: bool,
) -> Result<(), i64> {
    let started = std::time::Instant::now();
    let mut dirs_count: i64 = 0;
    let mut files_count: i64 = 0;
    let mut errors: i64 = 0;
    let mut cancelled = false;
    let mut failed_dirs: Vec<String> = Vec::new();
    let mut pending: Vec<PendingScanDir> = Vec::new();
    let mut pending_rows: usize = 0;

    if rebuild {
        // rebuild = true：全量枚举所有根目录（原有行为）。
        // 栈里带上父目录枚举时观察到的元数据，子目录自身枚举时不必再 stat/file_id。
        let mut stack: Vec<(String, Option<DirMeta>)> = shared
            .roots
            .iter()
            .rev()
            .map(|root| (root.clone(), None))
            .collect();
        while !stack.is_empty() && !stop.load(Ordering::SeqCst) {
            let (directory, observed_meta) = stack.pop().expect("栈非空");
            if shared.is_excluded_path(&path_key(&directory)) {
                continue;
            }
            let collected = collect_directory(shared, &directory, Some(stop), observed_meta, false);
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
                let is_root = is_configured_root(shared, &directory);
                pending_rows += collected.rows.len();
                pending.push(PendingScanDir {
                    directory,
                    self_meta: collected.self_meta.unwrap_or_else(DirMeta::pending),
                    rows: collected.rows,
                    new_dirs,
                    root_row: None,
                    is_root,
                });
                stack.extend(
                    collected
                        .subdirs
                        .into_iter()
                        .map(|(path, meta)| (path, Some(meta))),
                );
                if pending_rows >= SCAN_FLUSH_ROWS || pending.len() >= SCAN_FLUSH_DIRS {
                    flush_scan_pending(
                        shared,
                        scan_id,
                        &mut pending,
                        &mut pending_rows,
                        errors,
                        None,
                    )?;
                }
            } else {
                failed_dirs.push(directory);
                let mut state = shared.lock_state();
                if scan_id == state.latest_scan_id {
                    state.errors = errors;
                }
            }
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
        flush_scan_pending(
            shared,
            scan_id,
            &mut pending,
            &mut pending_rows,
            errors,
            None,
        )?;
    } else {
        // rebuild = false：目录 mtime 剪枝扫描。初始工作集 = 配置根 + 库中所有 mtime 与磁盘
        // 不一致的目录行（stat 在锁外分块并行完成）；stat 失败或已不是目录的计入错误并保留
        // 旧行。只枚举变化/新增的目录，未变化目录不产生任何写入。库为空时自然退化为全量。
        let (mut worklist, pre_failed) = match collect_known_dir_paths(shared, scan_id) {
            Some(result) => result,
            None => {
                cancelled = true;
                (Vec::new(), Vec::new())
            }
        };
        if !pre_failed.is_empty() {
            errors += pre_failed.len() as i64;
            failed_dirs.extend(pre_failed);
            let mut state = shared.lock_state();
            if scan_id == state.latest_scan_id {
                state.errors = errors;
            }
        }
        let mut visited: HashSet<String> = HashSet::new();
        let mut cursor = 0usize;
        while cursor < worklist.len() && !stop.load(Ordering::SeqCst) {
            let directory = worklist[cursor].clone();
            cursor += 1;
            if shared.is_excluded_path(&path_key(&directory)) {
                continue;
            }
            if !visited.insert(path_key(&directory)) {
                continue;
            }
            let is_root = is_configured_root(shared, &directory);
            let row_mtime = {
                let state = shared.lock_state();
                if state.conn.is_none() || scan_id != state.latest_scan_id {
                    cancelled = true;
                    break;
                }
                let conn = state.conn.as_ref().expect("连接已检查");
                match dir_row_by_path(conn, &directory) {
                    Ok(row) => row.map(|(_, mtime)| mtime),
                    Err(_) => None,
                }
            };
            let Some(disk_meta) = read_dir_meta(&directory) else {
                errors += 1;
                failed_dirs.push(directory);
                let mut state = shared.lock_state();
                if scan_id == state.latest_scan_id {
                    state.errors = errors;
                }
                continue;
            };
            match row_mtime {
                Some(mtime) if mtime != PENDING_MTIME && mtime == disk_meta.mtime => continue,
                None if !is_root => continue,
                _ => {}
            }
            let collected = collect_directory(shared, &directory, Some(stop), None, true);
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
                    self_meta: collected.self_meta.unwrap_or_else(DirMeta::pending),
                    rows: collected.rows,
                    new_dirs,
                    root_row: None,
                    is_root,
                });
                let at_end = cursor == worklist.len();
                if pending_rows >= SCAN_FLUSH_ROWS
                    || pending.len() >= SCAN_FLUSH_DIRS
                    || (at_end && !pending.is_empty())
                {
                    let mut changed: Vec<String> = Vec::new();
                    flush_scan_pending(
                        shared,
                        scan_id,
                        &mut pending,
                        &mut pending_rows,
                        errors,
                        Some(&mut changed),
                    )?;
                    worklist.extend(changed);
                }
            } else {
                failed_dirs.push(directory);
                let mut state = shared.lock_state();
                if scan_id == state.latest_scan_id {
                    state.errors = errors;
                }
            }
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
        if !pending.is_empty() {
            let mut changed: Vec<String> = Vec::new();
            flush_scan_pending(
                shared,
                scan_id,
                &mut pending,
                &mut pending_rows,
                errors,
                Some(&mut changed),
            )?;
        }
    }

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
