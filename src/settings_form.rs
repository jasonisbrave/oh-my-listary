//! 设置表单的纯逻辑校验与合并（settings-form lane 实现；移植 `oml/settings_form.py`）。

use std::collections::BTreeMap;

/// 字段名 → 中文错误。
pub type FieldErrors = BTreeMap<String, String>;

/// 校验表单原始输入：Ok(配置补丁 JSON 对象) 或 Err(字段错误表)。输入/输出的 JSON 形状与 Python 版一致。
pub fn validate_settings_input(raw: &serde_json::Value) -> Result<serde_json::Value, FieldErrors> {
    let _ = raw;
    todo!("Pass 2 未实现：settings_form::validate_settings_input")
}

/// 把补丁合并进当前配置（浅合并，file_search 整体替换），返回新对象。
pub fn merge_settings(current: &serde_json::Value, patch: &serde_json::Value) -> serde_json::Value {
    let _ = (current, patch);
    todo!("Pass 2 未实现：settings_form::merge_settings")
}

pub const RANGES: [(&str, i64, i64); 4] = [
    ("double_ctrl_ms", 100, 1000),
    ("width", 400, 1600),
    ("font_size", 8, 32),
    ("max_results", 3, 50),
];

pub const LABELS: [(&str, &str); 4] = [
    ("double_ctrl_ms", "双击间隔（毫秒）"),
    ("width", "面板宽度"),
    ("font_size", "字体大小"),
    ("max_results", "最多结果数"),
];

pub const BOOL_FIELDS: [&str; 3] = ["double_ctrl", "show_process", "topmost"];

pub const FILE_SEARCH_MODE_LABEL: &str = "文件搜索模式";
pub const FILE_SEARCH_MAX_LABEL: &str = "文件搜索最多显示条数";

pub const BUILTIN_LIST_LABELS: [(&str, &str); 3] = [
    ("roots", "索引根目录"),
    ("exclude_names", "排除目录名"),
    ("exclude_paths", "排除路径"),
];

pub const BUILTIN_RAW_KEYS: [(&str, &str); 3] = [
    ("roots", "file_search_roots"),
    ("exclude_names", "file_search_exclude_names"),
    ("exclude_paths", "file_search_exclude_paths"),
];
