use oml::settings_form::{merge_settings, validate_settings_input};
use serde_json::{Map, Value, json};

fn raw() -> Value {
    json!({
        "hotkey": "ctrl+k", "double_ctrl_ms": "250", "width": "600",
        "font_size": "14", "max_results": "12", "double_ctrl": true,
        "show_process": true, "topmost": false, "remember_recent": true
    })
}

fn changed(patch: Value) -> Value {
    let mut value = raw().as_object().unwrap().clone();
    value.extend(patch.as_object().unwrap().clone());
    Value::Object(value)
}

fn error(raw: Value, key: &str) -> String {
    validate_settings_input(&raw).expect_err("应校验失败")[key].clone()
}

#[test]
fn py_test_valid_input_maps_to_patch() {
    let out = validate_settings_input(&raw()).unwrap();
    assert_eq!(
        out,
        json!({"hotkey": "ctrl+k", "double_ctrl_ms": 250, "width": 600,
        "font_size": 14, "max_results": 12, "double_ctrl": true,
        "show_process": true, "topmost": false, "remember_recent": true})
    );
}

#[test]
fn remember_recent_maps_to_boolean_patch() {
    let enabled = validate_settings_input(&changed(json!({}))).unwrap();
    assert_eq!(enabled.get("remember_recent"), Some(&Value::Bool(true)));
    let disabled = validate_settings_input(&changed(json!({"remember_recent": false}))).unwrap();
    assert_eq!(disabled.get("remember_recent"), Some(&Value::Bool(false)));
}

#[test]
fn py_test_invalid_hotkey_is_rejected() {
    assert_eq!(
        error(changed(json!({"hotkey": "Alt"})), "hotkey"),
        "热键组合无效：热键缺少非修饰键：Alt"
    );
}

#[test]
fn py_validate_hotkey_empty() {
    assert_eq!(
        error(changed(json!({"hotkey": "   "})), "hotkey"),
        "热键组合无效：热键规格为空"
    );
}

#[test]
fn py_test_ranges_and_integer_errors() {
    assert_eq!(
        error(changed(json!({"double_ctrl_ms": 99})), "double_ctrl_ms"),
        "双击间隔（毫秒）必须在 100–1000 之间"
    );
    assert_eq!(
        error(changed(json!({"double_ctrl_ms": "x"})), "double_ctrl_ms"),
        "双击间隔（毫秒）必须是 100–1000 的整数"
    );
    assert!(validate_settings_input(&changed(json!({"double_ctrl_ms": "1000"}))).is_ok());
}

#[test]
fn py_validate_panel_width() {
    assert_eq!(
        error(changed(json!({"width": 399})), "width"),
        "面板宽度必须在 400–1600 之间"
    );
    assert_eq!(
        error(changed(json!({"width": 1601})), "width"),
        "面板宽度必须在 400–1600 之间"
    );
    assert!(validate_settings_input(&changed(json!({"width": 400}))).is_ok());
}

#[test]
fn py_validate_font_size() {
    assert_eq!(
        error(changed(json!({"font_size": 7})), "font_size"),
        "字体大小必须在 8–32 之间"
    );
    assert_eq!(
        error(changed(json!({"font_size": 33})), "font_size"),
        "字体大小必须在 8–32 之间"
    );
    assert_eq!(
        error(changed(json!({"font_size": "12.5"})), "font_size"),
        "字体大小必须是 8–32 的整数"
    );
}

#[test]
fn py_validate_max_results() {
    assert_eq!(
        error(changed(json!({"max_results": 2})), "max_results"),
        "最多结果数必须在 3–50 之间"
    );
    assert_eq!(
        error(changed(json!({"max_results": 51})), "max_results"),
        "最多结果数必须在 3–50 之间"
    );
    assert_eq!(
        error(changed(json!({"max_results": true})), "max_results"),
        "最多结果数必须是 3–50 的整数"
    );
}

#[test]
fn py_test_invalid_max_results_rejected() {
    assert_eq!(
        error(
            changed(json!({"file_search_max_results": 2})),
            "file_search_max_results"
        ),
        "文件搜索最多显示条数必须在 3–30 之间"
    );
    assert_eq!(
        error(
            changed(json!({"file_search_max_results": 31})),
            "file_search_max_results"
        ),
        "文件搜索最多显示条数必须在 3–30 之间"
    );
    let out = validate_settings_input(&changed(json!({"file_search_max_results": "30"}))).unwrap();
    assert_eq!(out["file_search"]["max_results"], 30);
}

#[test]
fn py_validate_booleans() {
    let out = validate_settings_input(&changed(
        json!({"double_ctrl": false, "topmost": true, "show_process": false}),
    ))
    .unwrap();
    assert_eq!(out["double_ctrl"], false);
    assert_eq!(out["topmost"], true);
    assert_eq!(out["show_process"], false);
}

#[test]
fn py_validate_booleans_python_truthy() {
    let out = validate_settings_input(&changed(
        json!({"double_ctrl": 1, "topmost": [], "show_process": "false"}),
    ))
    .unwrap();
    assert_eq!(out["double_ctrl"], true);
    assert_eq!(out["topmost"], false);
    assert_eq!(out["show_process"], true);
}

#[test]
fn py_test_invalid_mode_rejected() {
    for mode in ["auto", "everything", "builtin"] {
        let out = validate_settings_input(&changed(json!({"file_search_mode": mode}))).unwrap();
        assert_eq!(out["file_search"]["mode"], mode);
    }
    assert_eq!(
        error(
            changed(json!({"file_search_mode": "other"})),
            "file_search_mode"
        ),
        "文件搜索模式无效，可选值：auto / everything / builtin"
    );
}

#[test]
fn py_test_builtin_fields_validate_and_map_to_patch() {
    let out = validate_settings_input(&changed(json!({
        "file_search_roots": [" D:\\Docs ", "", "D:\\Code"],
        "file_search_exclude_names": [" target ", "", ".git"],
        "file_search_exclude_paths": [" C:\\Temp ", ""]
    })))
    .unwrap();
    assert_eq!(
        out["file_search"]["builtin"],
        json!({
            "roots": ["D:\\Docs", "D:\\Code"],
            "exclude_names": ["target", ".git"],
            "exclude_paths": ["C:\\Temp"]
        })
    );
}

#[test]
fn py_test_valid_file_search_fields_map_to_patch() {
    let out = validate_settings_input(&changed(
        json!({"file_search_mode": "everything", "file_search_max_results": 12}),
    ))
    .unwrap();
    assert_eq!(
        out["file_search"],
        json!({"mode": "everything", "max_results": 12})
    );
}

#[test]
fn py_test_builtin_nested_form_supported() {
    let out = validate_settings_input(&changed(
        json!({"file_search_builtin": {"roots": ["D:\\"]}}),
    ))
    .unwrap();
    assert_eq!(out["file_search"]["builtin"]["roots"], json!(["D:\\"]));
    assert_eq!(
        out["file_search"]["builtin"]["exclude_names"],
        json!([
            "$recycle.bin",
            "system volume information",
            "node_modules",
            ".git",
            "__pycache__"
        ])
    );
    assert_eq!(
        error(
            changed(json!({"file_search_builtin": {"roots": "D:\\"}})),
            "file_search_builtin.roots"
        ),
        "索引根目录必须是字符串列表"
    );
}

#[test]
fn py_validate_flat_lists_override_nested() {
    let out = validate_settings_input(&changed(json!({
        "file_search_builtin": {"roots": ["D:\\nested"]},
        "file_search_roots": ["D:\\flat"]
    })))
    .unwrap();
    assert_eq!(out["file_search"]["builtin"]["roots"], json!(["D:\\flat"]));
}

#[test]
fn py_test_builtin_invalid_values_rejected() {
    assert_eq!(
        error(
            changed(json!({"file_search_roots": "D:\\"})),
            "file_search_roots"
        ),
        "索引根目录必须是字符串列表"
    );
    assert_eq!(
        error(
            changed(json!({"file_search_exclude_names": 1})),
            "file_search_exclude_names"
        ),
        "排除目录名必须是字符串列表"
    );
    assert_eq!(
        error(
            changed(json!({"file_search_exclude_paths": {}})),
            "file_search_exclude_paths"
        ),
        "排除路径必须是字符串列表"
    );
}

#[test]
fn py_validate_collects_errors() {
    let errors =
        validate_settings_input(&changed(json!({"hotkey": "Ctrl", "font_size": 100}))).unwrap_err();
    assert_eq!(errors.len(), 2);
    assert_eq!(errors["hotkey"], "热键组合无效：热键缺少非修饰键：Ctrl");
    assert_eq!(errors["font_size"], "字体大小必须在 8–32 之间");
}

#[test]
fn py_test_absent_keys_keep_patch_shape() {
    let out = validate_settings_input(&raw()).unwrap();
    assert!(!out.as_object().unwrap().contains_key("file_search"));
    let out = validate_settings_input(&changed(json!({"file_search_mode": "builtin"}))).unwrap();
    assert_eq!(
        out["file_search"],
        json!({"mode": "builtin", "max_results": 8})
    );
}

#[test]
fn py_test_both_fields_invalid_reports_both() {
    let errors = validate_settings_input(&changed(json!({
        "file_search_mode": "invalid", "file_search_max_results": 0
    })))
    .unwrap_err();
    assert_eq!(errors.len(), 2);
    assert_eq!(
        errors["file_search_mode"],
        "文件搜索模式无效，可选值：auto / everything / builtin"
    );
    assert_eq!(
        errors["file_search_max_results"],
        "文件搜索最多显示条数必须在 3–30 之间"
    );
}

#[test]
fn double_modifier_validation_and_optional_patch() {
    let out = validate_settings_input(&raw()).unwrap();
    assert!(
        out.get("double_modifier").is_none(),
        "旧表单未提交该字段时不得写入补丁"
    );

    for (input, expected) in [(" ALT ", "alt"), ("shift", "shift"), ("Ctrl", "ctrl")] {
        let mut form = raw();
        form["double_modifier"] = json!(input);
        let out = validate_settings_input(&form).unwrap();
        assert_eq!(out["double_modifier"], expected);
    }

    let mut form = raw();
    form["double_modifier"] = json!("win");
    let message = validate_settings_input(&form).unwrap_err()["double_modifier"].clone();
    assert!(message.contains("双击修饰键无效"), "{message}");
    assert!(message.contains("ctrl / alt / shift"), "{message}");

    let mut form = raw();
    form["double_modifier"] = json!(2);
    let message = validate_settings_input(&form).unwrap_err()["double_modifier"].clone();
    assert!(message.contains("双击修饰键无效"), "{message}");

    let mut form = raw();
    form["double_modifier"] = json!("alt");
    let patch = validate_settings_input(&form).unwrap();
    let merged = merge_settings(&json!({"theme": "dark", "unknown": 1}), &patch);
    assert_eq!(merged["double_modifier"], "alt");
    assert_eq!(merged["unknown"], 1);
}

#[test]
fn py_merge_shallow() {
    let merged = merge_settings(
        &json!({"hotkey": "ctrl+k", "theme": "dark", "panel_width": 700}),
        &json!({"theme": "light"}),
    );
    assert_eq!(
        merged,
        json!({"hotkey": "ctrl+k", "theme": "light", "panel_width": 700})
    );
}

#[test]
fn py_test_preserves_other_keys_and_replaces_file() {
    let merged = merge_settings(
        &json!({"file_search": {"mode": "auto", "max_results": 20, "builtin": {"roots": ["D:\\"]}}}),
        &json!({"file_search": {"mode": "everything"}}),
    );
    assert_eq!(merged["file_search"], json!({"mode": "everything"}));
}

#[test]
fn py_test_merge_does_not_mutate_and_keeps_other_keys() {
    let current = json!({"theme": "dark", "width": 600});
    let patch = json!({"theme": "light"});
    let merged = merge_settings(&current, &patch);
    assert_eq!(current, json!({"theme": "dark", "width": 600}));
    assert_eq!(patch, json!({"theme": "light"}));
    assert_eq!(merged, json!({"theme": "light", "width": 600}));
}

#[test]
fn non_object_input_uses_empty_form() {
    let errors = validate_settings_input(&Value::Null).unwrap_err();
    assert!(errors.contains_key("hotkey"));
    assert_eq!(Map::new().len(), 0);
}
