//! 配置与运行状态读写（INPUT lane 实现）。

use std::collections::HashMap;
use std::path::PathBuf;

use crate::messages::CONTROL_TITLE;

/// 内置文件搜索配置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltinConfig {
    pub roots: Vec<String>,
    pub exclude_names: Vec<String>,
    pub exclude_paths: Vec<String>,
}

/// 文件搜索配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSearchConfig {
    /// `"auto"`、`"everything"` 或 `"builtin"`。
    pub mode: String,
    /// 面板最多展示的结果数。
    pub max_results: usize,
    pub builtin: BuiltinConfig,
}

impl Default for FileSearchConfig {
    fn default() -> Self {
        Self {
            mode: "auto".to_string(),
            max_results: 8,
            builtin: BuiltinConfig {
                roots: Vec::new(),
                exclude_names: vec![
                    "$recycle.bin".to_string(),
                    "system volume information".to_string(),
                    "node_modules".to_string(),
                    ".git".to_string(),
                    "__pycache__".to_string(),
                ],
                exclude_paths: vec!["%WINDIR%".to_string()],
            },
        }
    }
}

/// 用户配置，对应 `%APPDATA%\oh-my-listary\config.json`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub hotkey: String,
    pub double_ctrl: bool,
    pub double_ctrl_ms: u32,
    pub max_results: usize,
    pub width: i32,
    pub font_size: i32,
    pub show_process: bool,
    pub topmost: bool,
    pub theme: String,
    pub file_search: FileSearchConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "ctrl+g".to_string(),
            double_ctrl: true,
            double_ctrl_ms: 350,
            max_results: 12,
            width: 720,
            font_size: 14,
            show_process: true,
            topmost: true,
            theme: "dark".to_string(),
            file_search: FileSearchConfig::default(),
        }
    }
}

impl Config {
    /// 从数据目录读取配置；不存在或损坏时回退默认值（桩：直接回退默认值）。
    pub fn load() -> Self {
        Self::default()
    }

    /// 将配置写入数据目录。
    pub fn save(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "未实现：config",
        ))
    }

    /// 从 JSON 值解析并规范化配置（桩：返回默认配置）。
    pub fn from_json_value(_value: &serde_json::Value) -> Self {
        Self::default()
    }

    /// 序列化为 JSON 值（桩：返回空对象）。
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::Value::Object(serde_json::Map::new())
    }
}

/// 数据目录：优先 `OML_DATA_DIR`，否则 `%APPDATA%\oh-my-listary`。
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("OML_DATA_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(appdata) = std::env::var_os("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("oh-my-listary");
    }
    PathBuf::from(".")
}

/// 配置文件路径（`<data_dir>/config.json`）。
pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

/// 状态文件路径（`<data_dir>/state.json`）。
pub fn state_path() -> PathBuf {
    data_dir().join("state.json")
}

/// 单实例互斥体与窗口类名。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceIdentity {
    pub mutex_name: String,
    pub window_class: String,
    pub window_title: String,
}

/// 返回单实例标识（桩：默认名称；真实实现按数据目录区分隔离后缀）。
pub fn instance_identity() -> InstanceIdentity {
    InstanceIdentity {
        mutex_name: "Local\\oh-my-listary".to_string(),
        window_class: "omlTrayWindow".to_string(),
        window_title: CONTROL_TITLE.to_string(),
    }
}

/// 使用频次状态，对应 `state.json`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppState {
    /// 窗口/路径键到最近使用次数/时间戳的映射。
    pub recency: HashMap<String, u32>,
}

/// 读取状态；不存在或损坏时返回默认值（桩：返回默认值）。
pub fn load_state() -> AppState {
    AppState::default()
}

/// 记录一次使用并持久化状态。
pub fn record_use(_key: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "未实现：config",
    ))
}
