//! 设置表单校验：与 `oml/settings_form.py` 行为对齐。
//! 输入是表单原始值，输出是局部补丁，与配置默认值合并后可直接落盘。

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::hotkey::parse_hotkey;

/// 数值字段的合法范围（闭区间），顺序与 Python 一致。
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
pub const BOOL_FIELDS: [&str; 4] = ["double_ctrl", "show_process", "topmost", "remember_recent"];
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
pub const FILE_SEARCH_MODES: &[&str] = &["auto", "everything", "builtin"];
pub const DOUBLE_MODIFIER_LABEL: &str = "双击修饰键";
pub const DOUBLE_MODIFIERS: &[&str] = &["ctrl", "alt", "shift"];
pub const FILE_SEARCH_MAX_RANGE: (i64, i64) = (3, 30);
pub const FILE_SEARCH_BUILTIN_DEFAULTS: &[(&str, &[&str])] = &[
    ("roots", &[]),
    (
        "exclude_names",
        &[
            "$recycle.bin",
            "system volume information",
            "node_modules",
            ".git",
            "__pycache__",
        ],
    ),
    ("exclude_paths", &["%WINDIR%"]),
];

/// 字段错误：键与 Python 表单一致，值直接显示在字段下方。
pub type FieldErrors = BTreeMap<String, String>;

/// 校验原始输入并生成配置补丁；未出现文件搜索字段时不改变补丁结构。
pub fn validate_settings_input(raw: &Value) -> Result<Value, FieldErrors> {
    let empty = Map::new();
    let raw = raw.as_object().unwrap_or(&empty);
    let mut errors = FieldErrors::new();
    let mut patch = Map::new();

    let hotkey = raw
        .get("hotkey")
        .map(python_string)
        .unwrap_or_default()
        .trim()
        .to_owned();
    match parse_hotkey(&hotkey) {
        Ok(_) => {
            patch.insert("hotkey".into(), Value::String(hotkey));
        }
        Err(reason) => {
            errors.insert("hotkey".into(), format!("热键组合无效：{reason}"));
        }
    }

    for (name, low, high) in RANGES {
        match raw.get(name).and_then(python_int) {
            Some(number) if (low..=high).contains(&number) => {
                patch.insert(name.into(), Value::from(number));
            }
            Some(_) => {
                errors.insert(
                    name.into(),
                    format!("{}必须在 {low}–{high} 之间", label(name)),
                );
            }
            None => {
                errors.insert(
                    name.into(),
                    format!("{}必须是 {low}–{high} 的整数", label(name)),
                );
            }
        }
    }

    for name in BOOL_FIELDS {
        let value = raw.get(name).is_some_and(python_truthy);
        patch.insert(name.into(), Value::Bool(value));
    }

    if let Some(value) = raw.get("double_modifier") {
        let modifier = python_string(value).trim().to_ascii_lowercase();
        if DOUBLE_MODIFIERS.contains(&modifier.as_str()) {
            patch.insert("double_modifier".into(), Value::String(modifier));
        } else {
            errors.insert(
                "double_modifier".into(),
                format!("{DOUBLE_MODIFIER_LABEL}无效，可选值：ctrl / alt / shift"),
            );
        }
    }

    let has_file_search = raw.contains_key("file_search_mode")
        || raw.contains_key("file_search_max_results")
        || raw.contains_key("file_search_builtin")
        || BUILTIN_RAW_KEYS
            .iter()
            .any(|(_, key)| raw.contains_key(*key));
    if !has_file_search {
        return if errors.is_empty() {
            Ok(Value::Object(patch))
        } else {
            Err(errors)
        };
    }

    let mode = raw
        .get("file_search_mode")
        .map(python_string)
        .unwrap_or_else(|| "auto".into())
        .trim()
        .to_owned();
    if FILE_SEARCH_MODES.contains(&mode.as_str()) {
        // 合法值在文件补丁汇总时写入。
    } else {
        errors.insert(
            "file_search_mode".into(),
            format!("{FILE_SEARCH_MODE_LABEL}无效，可选值：auto / everything / builtin"),
        );
    }

    let raw_max = raw
        .get("file_search_max_results")
        .cloned()
        .unwrap_or_else(|| Value::String("8".into()));
    let max_results = python_int(&raw_max);
    match max_results {
        Some(number) if (FILE_SEARCH_MAX_RANGE.0..=FILE_SEARCH_MAX_RANGE.1).contains(&number) => {}
        Some(_) => {
            errors.insert(
                "file_search_max_results".into(),
                format!(
                    "{FILE_SEARCH_MAX_LABEL}必须在 {}–{} 之间",
                    FILE_SEARCH_MAX_RANGE.0, FILE_SEARCH_MAX_RANGE.1
                ),
            );
        }
        None => {
            errors.insert(
                "file_search_max_results".into(),
                format!(
                    "{FILE_SEARCH_MAX_LABEL}必须是 {}–{} 的整数",
                    FILE_SEARCH_MAX_RANGE.0, FILE_SEARCH_MAX_RANGE.1
                ),
            );
        }
    }

    let mut sources: Vec<(&str, String, &Value)> = Vec::new();
    if let Some(nested) = raw.get("file_search_builtin") {
        if let Some(nested) = nested.as_object() {
            for (field, _) in BUILTIN_LIST_LABELS {
                if let Some(value) = nested.get(field) {
                    sources.push((field, format!("file_search_builtin.{field}"), value));
                }
            }
        } else {
            errors.insert(
                "file_search_builtin".into(),
                "自建索引配置必须是字段字典".into(),
            );
        }
    }
    for (field, raw_key) in BUILTIN_RAW_KEYS {
        if let Some(value) = raw.get(raw_key) {
            sources.push((field, raw_key.into(), value));
        }
    }

    let mut builtin_patch = (!sources.is_empty()).then(|| {
        let mut values = Map::new();
        for &(field, defaults) in FILE_SEARCH_BUILTIN_DEFAULTS {
            values.insert(
                field.into(),
                Value::Array(
                    defaults
                        .iter()
                        .map(|value| Value::String((*value).into()))
                        .collect(),
                ),
            );
        }
        values
    });
    for (field, error_key, value) in sources {
        match string_list(value) {
            Some(cleaned) => {
                if let Some(builtin) = builtin_patch.as_mut() {
                    builtin.insert(field.into(), Value::Array(cleaned));
                }
            }
            None => {
                errors.insert(error_key, format!("{}必须是字符串列表", label(field)));
            }
        }
    }

    if errors.is_empty() {
        let mut file_patch = Map::new();
        file_patch.insert("mode".into(), Value::String(mode));
        file_patch.insert(
            "max_results".into(),
            Value::from(max_results.expect("无错误时最多条数已校验")),
        );
        if let Some(builtin) = builtin_patch {
            file_patch.insert("builtin".into(), Value::Object(builtin));
        }
        patch.insert("file_search".into(), Value::Object(file_patch));
        Ok(Value::Object(patch))
    } else {
        Err(errors)
    }
}

/// 把补丁浅合并进配置，`file_search` 自然按整体替换；入参不被修改。
pub fn merge_settings(current: &Value, patch: &Value) -> Value {
    let mut merged = current.as_object().cloned().unwrap_or_default();
    if let Some(patch) = patch.as_object() {
        merged.extend(patch.clone());
    }
    Value::Object(merged)
}

fn label(name: &str) -> &'static str {
    LABELS
        .iter()
        .chain(BUILTIN_LIST_LABELS.iter())
        .find_map(|(key, label)| (*key == name).then_some(*label))
        .expect("仅使用已知字段名")
}

fn python_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        _ => value.to_string(),
    }
}

fn python_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(_) | Value::Null => None,
        Value::String(value) => value.trim().parse::<i64>().ok(),
        Value::Number(number) => number
            .as_f64()
            .filter(|number| number.is_finite())
            .map(|number| number.trunc() as i64),
        _ => None,
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn string_list(value: &Value) -> Option<Vec<Value>> {
    let items = value.as_array()?;
    if !items.iter().all(Value::is_string) {
        return None;
    }
    Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| Value::String(item.into()))
            .collect(),
    )
}
