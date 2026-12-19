//! 文件搜索后端选择、线程调度与结果投递（FILES lane 实现）。

use std::fmt;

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
/// R0 桩为无状态句柄；`submit(seq, query)` 在防抖 150ms 后发起搜索，
/// 结果以 `WM_APP_FILE_RESULT` 投递到 `notify_hwnd`（控制窗口）；
/// 投递成功才把 `FileResults` 所有权转移给接收方，失败由发送方释放。
/// `stop()` 发送停止信号并 join 工作线程。
#[derive(Debug)]
pub struct FileSearchWorker;

impl FileSearchWorker {
    /// 创建工作线程句柄并记录结果通知窗口（桩：不启动线程）。
    pub fn new(_notify_hwnd: isize) -> Self {
        Self
    }

    /// 提交一次搜索请求；每次提交都把防抖截止时间推后 150ms，只执行最新的一条。
    /// `mode` / `max_results` 来自 `Config::file_search`；结果按 `seq` 与当前查询匹配。
    pub fn submit(&self, _seq: u64, _query: &str, _mode: &str, _max_results: usize) {}

    /// 停止工作线程并释放资源：发送停止信号 + join。可重复调用。
    pub fn stop(&self) {}
}

/// 按配置模式与本机可用后端选择实际后端；均不可用时返回 `None`。
pub fn select_backend(
    _mode: &str,
    _everything_available: bool,
    _builtin_available: bool,
) -> Option<Backend> {
    None
}
