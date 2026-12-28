//! 配置/状态持久化、数据目录与实例身份测试（移植 tests/test_config.py 并补充契约用例）。
//!
//! 环境变量是进程级状态：本文件所有涉及 `OML_DATA_DIR` 的用例都持有同一把全局锁，
//! 并在结束时恢复原来的环境变量、删除临时目录。

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};

use oml::config::{
    AppState, Config, RecencyEntry, config_path, data_dir, instance_identity, load_state,
    record_app_use, state_path,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());
static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    _guard: MutexGuard<'static, ()>,
    root: PathBuf,
    old_oml: Option<OsString>,
    old_appdata: Option<OsString>,
    old_userprofile: Option<OsString>,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_oml = env::var_os("OML_DATA_DIR");
        let old_appdata = env::var_os("APPDATA");
        let old_userprofile = env::var_os("USERPROFILE");
        let root = env::temp_dir().join(format!(
            "oml-rust-test-{}-{}-{}",
            std::process::id(),
            DIR_COUNTER.fetch_add(1, Ordering::Relaxed),
            name
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建测试临时目录失败");
        Self {
            _guard: guard,
            root,
            old_oml,
            old_appdata,
            old_userprofile,
        }
    }

    fn set_raw(name: &str, value: Option<&OsStr>) {
        // SAFETY: 本文件所有读写环境变量的用例均持有 ENV_LOCK，串行执行；TestEnv::drop 会还原。
        unsafe {
            match value {
                Some(value) => env::set_var(name, value),
                None => env::remove_var(name),
            }
        }
    }

    fn set_oml(&self, value: Option<&OsStr>) {
        Self::set_raw("OML_DATA_DIR", value);
    }

    fn set_oml_path(&self, path: &Path) {
        self.set_oml(Some(path.as_os_str()));
    }

    fn set_appdata(&self, value: Option<&OsStr>) {
        Self::set_raw("APPDATA", value);
    }

    fn set_userprofile(&self, value: Option<&OsStr>) {
        Self::set_raw("USERPROFILE", value);
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        Self::set_raw("OML_DATA_DIR", self.old_oml.as_deref());
        Self::set_raw("APPDATA", self.old_appdata.as_deref());
        Self::set_raw("USERPROFILE", self.old_userprofile.as_deref());
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_config(root: &Path, value: &Value) {
    let _ = root;
    fs::write(
        config_path(),
        serde_json::to_vec(value).expect("序列化测试配置失败"),
    )
    .expect("写入测试配置失败");
}

// ---------- 移植 tests/test_config.py ----------

#[test]
fn py_oml_data_dir_overrides_app_dir() {
    let env = TestEnv::new("override");
    env.set_oml_path(&env.root);
    let fake_appdata = env.root.join("fake_appdata");
    env.set_appdata(Some(fake_appdata.as_os_str()));

    assert_eq!(data_dir(), env.root);
    assert_eq!(config_path(), env.root.join("config.json"));
    assert_eq!(state_path(), env.root.join("state.json"));
}

#[test]
fn py_oml_data_dir_expands_env_vars_and_user() {
    let env = TestEnv::new("expand");
    env.set_appdata(Some(env.root.as_os_str()));

    let sep = std::path::MAIN_SEPARATOR;
    let raw_env = format!("%APPDATA%{sep}oml-test-dir");
    env.set_oml(Some(OsStr::new(&raw_env)));
    assert_eq!(data_dir(), env.root.join("oml-test-dir"));

    env.set_userprofile(Some(env.root.as_os_str()));
    let raw_home = format!("~{sep}oml-home-test");
    env.set_oml(Some(OsStr::new(&raw_home)));
    assert_eq!(data_dir(), env.root.join("oml-home-test"));
}

#[test]
fn py_default_used_when_override_empty() {
    let env = TestEnv::new("empty-override");
    env.set_appdata(Some(env.root.as_os_str()));

    env.set_oml(None);
    assert_eq!(data_dir(), env.root.join("oh-my-listary"));

    env.set_oml(Some(OsStr::new("")));
    assert_eq!(data_dir(), env.root.join("oh-my-listary"));
}

#[test]
fn py_template_and_recency_in_temp_dir() {
    let env = TestEnv::new("template-recency");
    env.set_oml_path(&env.root);

    assert!(!config_path().exists());
    assert_eq!(Config::load(), Config::default());
    assert_eq!(load_state(), AppState::default());

    Config::default().save().expect("保存默认配置失败");
    assert!(config_path().exists());
    let data: Value =
        serde_json::from_str(&fs::read_to_string(config_path()).expect("读取配置失败"))
            .expect("解析配置 JSON 失败");
    assert_eq!(data.get("hotkey").and_then(Value::as_str), Some("ctrl+g"));

    assert_eq!(Config::load(), Config::default());
    assert_eq!(load_state(), AppState::default());

    record_app_use("msedge.exe").expect("记录使用失败");
    record_app_use("msedge.exe").expect("记录使用失败");
    record_app_use("notepad.exe").expect("记录使用失败");
    let state = load_state();
    assert_eq!(state.recency.len(), 2);
    let edge = state.recency.get("msedge.exe").copied().unwrap_or_default();
    assert_eq!(edge.count, 2);
    assert!(edge.last > 0);
    let notepad = state
        .recency
        .get("notepad.exe")
        .copied()
        .unwrap_or_default();
    assert_eq!(notepad.count, 1);
    assert!(notepad.last > 0);
    assert!(state_path().exists());
}

#[test]
fn py_load_config_reads_custom_values_from_override_dir() {
    let env = TestEnv::new("custom-values");
    env.set_oml_path(&env.root);

    fs::write(
        config_path(),
        r#"{"hotkey":"ctrl+alt+f9","double_ctrl":false,"unknown":1}"#,
    )
    .expect("写入配置失败");
    let loaded = Config::load();
    assert_eq!(loaded.hotkey, "ctrl+alt+f9");
    assert!(!loaded.double_ctrl);
    assert_eq!(loaded.double_ctrl_ms, Config::default().double_ctrl_ms);
    assert!(loaded.to_json_value().get("unknown").is_none());
}

#[test]
fn py_load_config_normalizes_bad_values() {
    let env = TestEnv::new("bad-values");
    env.set_oml_path(&env.root);
    write_config(
        &env.root,
        &json!({
            "width": "wide",
            "height": 100000,
            "font_size": true,
            "max_results": -20,
            "double_ctrl_ms": "fast",
            "double_ctrl": "maybe",
            "show_process": 1,
            "topmost": "false",
            "hotkey": 123,
        }),
    );

    let loaded = Config::load();
    let defaults = Config::default();
    assert_eq!(loaded.width, defaults.width);
    assert_eq!(loaded.font_size, defaults.font_size);
    assert_eq!(loaded.max_results, 3);
    assert_eq!(loaded.double_ctrl_ms, defaults.double_ctrl_ms);
    assert!(loaded.double_ctrl);
    assert!(loaded.show_process);
    assert!(!loaded.topmost);
    assert_eq!(loaded.hotkey, defaults.hotkey);
}

#[test]
fn py_load_config_clamps_numeric_ranges_and_parses_numeric_strings() {
    let width = |value: Value| Config::from_json_value(&json!({ "width": value })).width;
    assert_eq!(width(json!("820")), 820);
    assert_eq!(width(json!(-50)), 400);
    assert_eq!(width(json!(99999)), 1600);

    let font_size =
        |value: Value| Config::from_json_value(&json!({ "font_size": value })).font_size;
    assert_eq!(font_size(json!(true)), 14);
    assert_eq!(font_size(json!(14.0)), 14);
    assert_eq!(font_size(json!("14.5")), 14);

    assert!(Config::from_json_value(&json!({ "double_ctrl": "on" })).double_ctrl);
    assert!(!Config::from_json_value(&json!({ "show_process": 0 })).show_process);
    assert!(!Config::from_json_value(&json!({ "double_ctrl": "off" })).double_ctrl);

    assert_eq!(
        Config::from_json_value(&json!({ "hotkey": "  " })).hotkey,
        ""
    );
    assert_eq!(
        Config::from_json_value(&json!({ "hotkey": " ctrl+k " })).hotkey,
        "ctrl+k"
    );
}

#[test]
fn py_load_recency_rejects_bad_structures_and_values() {
    let env = TestEnv::new("bad-recency");
    env.set_oml_path(&env.root);

    for raw in [
        "[]",
        "1",
        "null",
        r#""x""#,
        r#"{"recency": []}"#,
        r#"{"recency": "bad"}"#,
    ] {
        fs::write(state_path(), raw).expect("写入状态失败");
        assert_eq!(load_state(), AppState::default(), "原始内容: {raw}");
    }

    fs::write(
        state_path(),
        serde_json::to_vec(&json!({
            "recency": {
                "good": 3,
                "text": "x",
                "list": [],
                "bool": true,
                "none": null,
            }
        }))
        .expect("序列化状态失败"),
    )
    .expect("写入状态失败");
    let state = load_state();
    assert_eq!(state.recency.len(), 1);
    assert_eq!(
        state.recency.get("good"),
        Some(&RecencyEntry { count: 3, last: 0 })
    );
}

// ---------- 本 lane 契约补充用例 ----------

#[test]
fn py_data_dir_does_not_create_missing_directory() {
    let env = TestEnv::new("no-create");
    let missing = env.root.join("missing").join("dir");
    env.set_oml_path(&missing);
    assert_eq!(data_dir(), missing);
    assert!(!missing.exists());
}

#[test]
fn rust_save_preserves_unknown_keys() {
    let env = TestEnv::new("preserve-unknown");
    env.set_oml_path(&env.root);
    fs::write(
        config_path(),
        serde_json::to_vec(&json!({
            "hotkey": "ctrl+k",
            "width": 900,
            "height": 100000,
            "unknown_root": { "keep": [1, 2, 3] },
            "file_search": {
                "mode": "builtin",
                "max_results": 12,
                "unknown_fs": "keep-fs",
                "builtin": {
                    "roots": ["D:\\data"],
                    "unknown_builtin": true
                }
            }
        }))
        .expect("序列化测试配置失败"),
    )
    .expect("写入测试配置失败");

    let loaded = Config::load();
    assert_eq!(loaded.hotkey, "ctrl+k");
    assert_eq!(loaded.width, 900);
    assert_eq!(loaded.file_search.mode, "builtin");
    assert_eq!(loaded.file_search.max_results, 12);
    assert_eq!(loaded.file_search.builtin.roots, vec!["D:\\data"]);
    loaded.save().expect("保存配置失败");

    let saved: Value =
        serde_json::from_str(&fs::read_to_string(config_path()).expect("读取保存后的配置失败"))
            .expect("解析保存后的配置失败");
    assert_eq!(saved["unknown_root"]["keep"], json!([1, 2, 3]));
    assert_eq!(saved["height"], 100000);
    assert_eq!(saved["file_search"]["unknown_fs"], "keep-fs");
    assert_eq!(saved["file_search"]["builtin"]["unknown_builtin"], true);
    assert_eq!(saved["hotkey"], "ctrl+k");
    assert_eq!(saved["width"], 900);
    assert_eq!(saved["file_search"]["mode"], "builtin");
    assert_eq!(saved["file_search"]["max_results"], 12);
    assert_eq!(
        saved["file_search"]["builtin"]["roots"],
        json!(["D:\\data"])
    );
    assert_eq!(
        saved["file_search"]["builtin"]["exclude_names"],
        json!([
            "$recycle.bin",
            "system volume information",
            "node_modules",
            ".git",
            "__pycache__"
        ])
    );
}

#[test]
fn rust_invalid_json_falls_back_to_defaults() {
    let env = TestEnv::new("invalid-json");
    env.set_oml_path(&env.root);
    fs::write(config_path(), "{not valid json").expect("写入非法 JSON 失败");
    assert_eq!(Config::load(), Config::default());
}

#[test]
fn rust_save_leaves_no_temp_files() {
    let env = TestEnv::new("no-temp-files");
    env.set_oml_path(&env.root);
    Config::default().save().expect("保存失败");

    let names: Vec<String> = fs::read_dir(&env.root)
        .expect("读取目录失败")
        .map(|entry| {
            entry
                .expect("目录项")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names, vec!["config.json".to_string()]);

    // 目标被同名目录占据：rename 失败后留给清理的临时文件也必须删除。
    let conflict = env.root.join("conflict");
    fs::create_dir_all(&conflict).expect("创建冲突目录失败");
    env.set_oml_path(&conflict);
    fs::create_dir(config_path()).expect("创建同名目录失败");
    assert!(Config::default().save().is_err());
    let entries: Vec<String> = fs::read_dir(&conflict)
        .expect("读取目录失败")
        .map(|entry| {
            entry
                .expect("目录项")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(entries, vec!["config.json".to_string()]);
}

#[test]
fn rust_instance_identity_normalizes_dot_and_distinguishes_dirs() {
    let env = TestEnv::new("identity");
    env.set_oml_path(&env.root);
    let first = instance_identity();
    assert!(first.mutex_name.starts_with(r"Local\oh-my-listary-"));
    let suffix = &first.mutex_name[r"Local\oh-my-listary-".len()..];
    assert_eq!(suffix.len(), 16);
    assert!(
        suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(first.window_class, format!("omlTrayWindow-{suffix}"));
    assert_eq!(first.window_title, format!("oh-my-listary-tray-{suffix}"));

    let with_dot = env.root.join(".");
    env.set_oml_path(&with_dot);
    assert_eq!(instance_identity(), first, "dir 与 dir\\. 身份应相同");

    env.set_oml_path(&env.root.join("other"));
    let second = instance_identity();
    assert_ne!(second, first, "不同数据目录身份应不同");
}

#[test]
fn rust_record_use_increments_and_preserves_unknown_keys() {
    let env = TestEnv::new("record-use");
    env.set_oml_path(&env.root);
    fs::write(
        state_path(),
        serde_json::to_vec(&json!({
            "recency": { "other": 5 },
            "unknown_top": { "a": 1 },
            "note": "keep"
        }))
        .expect("序列化状态失败"),
    )
    .expect("写入状态失败");

    record_app_use("K").expect("记录使用失败");
    record_app_use("k").expect("记录使用失败");

    let state = load_state();
    assert_eq!(state.recency.get("k").map(|entry| entry.count), Some(2));
    assert_eq!(state.recency.get("other").map(|entry| entry.count), Some(5));
    assert_eq!(state.recency.len(), 2);

    let saved: Value =
        serde_json::from_str(&fs::read_to_string(state_path()).expect("读取状态失败"))
            .expect("解析状态失败");
    assert_eq!(saved["recency"]["k"]["count"], 2);
    assert!(saved["recency"]["k"]["last"].as_u64().unwrap_or(0) > 0);
    assert_eq!(saved["recency"]["other"]["count"], 5);
    assert_eq!(saved["recency"]["other"]["last"], 0);
    assert_eq!(saved["unknown_top"]["a"], 1);
    assert_eq!(saved["note"], "keep");
}

#[test]
fn rust_invalid_hotkey_string_is_preserved_without_fallback() {
    let loaded = Config::from_json_value(&json!({ "hotkey": "ctrl+bogus" }));
    assert_eq!(
        loaded.hotkey, "ctrl+bogus",
        "非法热键字符串不得静默回落默认值"
    );

    let missing = Config::from_json_value(&json!({}));
    assert_eq!(missing.hotkey, "ctrl+g");

    let non_string = Config::from_json_value(&json!({ "hotkey": 123 }));
    assert_eq!(non_string.hotkey, "ctrl+g");
}

#[test]
fn double_modifier_defaults_fallbacks_and_roundtrip() {
    use oml::hotkey::DoubleModifier;

    let defaults = Config::default();
    assert_eq!(defaults.double_modifier, "ctrl");

    let missing = Config::from_json_value(&json!({}));
    assert_eq!(missing.double_modifier, "ctrl");

    let legacy = Config::from_json_value(&json!({ "hotkey": "ctrl+k", "double_ctrl": false }));
    assert_eq!(legacy.double_modifier, "ctrl", "旧配置无该字段时为 ctrl");
    assert!(!legacy.double_ctrl);

    let alt = Config::from_json_value(&json!({ "double_modifier": " ALT " }));
    assert_eq!(alt.double_modifier, "alt");
    assert_eq!(alt.to_json_value()["double_modifier"], "alt");
    assert_eq!(Config::from_json_value(&alt.to_json_value()), alt);

    let shift = Config::from_json_value(&json!({ "double_modifier": "shift" }));
    assert_eq!(shift.double_modifier, "shift");

    for value in [
        json!("win"),
        json!("WIN"),
        json!("meta"),
        json!(1),
        json!(true),
    ] {
        let config = Config::from_json_value(&json!({ "double_modifier": value }));
        assert_eq!(config.double_modifier, "ctrl", "非法值 {value} 应回落 ctrl");
    }

    let (options, error) = oml::app::hotkey_options(&alt);
    assert_eq!(error, None);
    assert_eq!(options.double_modifier, DoubleModifier::Alt);
    let (options, _) = oml::app::hotkey_options(&Config::from_json_value(&json!({})));
    assert_eq!(options.double_modifier, DoubleModifier::Ctrl);
}

#[test]
fn rust_hotkey_options_rules() {
    use oml::app::hotkey_options;

    let blank = Config::from_json_value(&json!({ "hotkey": "   ", "double_ctrl": true }));
    let (options, error) = hotkey_options(&blank);
    assert_eq!(options.hotkey, None, "显式空白配置不注册全局热键");
    assert_eq!(error, None);
    assert!(options.double_ctrl, "空白热键仍应保留双击 Ctrl 设置");

    let missing = Config::from_json_value(&json!({}));
    assert_eq!(missing.hotkey, "ctrl+g");
    let (options, error) = hotkey_options(&missing);
    assert_eq!(
        options.hotkey,
        Some((0x4002, u32::from(b'G'))),
        "缺失配置使用 ctrl+g"
    );
    assert_eq!(error, None);

    let invalid = Config::from_json_value(&json!({ "hotkey": "ctrl+bogus" }));
    let (options, error) = hotkey_options(&invalid);
    assert_eq!(options.hotkey, None, "非法热键不注册");
    let message = error.expect("非法热键应返回错误文本");
    assert!(
        message.contains("ctrl+bogus"),
        "错误文本应包含原值：{message}"
    );
    assert!(
        message.contains("bogus"),
        "错误文本应包含解析原因：{message}"
    );
}

#[test]
fn py_test_failed_replace_leaves_original_and_cleans_temp() {
    // 移植 tests/test_settings.py:97 同名用例（原用例在 Python test_settings.py）：
    // 替换失败时保留原文件、不留临时文件。
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    let env = TestEnv::new("failed-replace");
    env.set_oml_path(&env.root);
    let original = r#"{"hotkey":"ctrl+g","width":720}"#;
    fs::write(config_path(), original).expect("写入原配置失败");

    // 以只允许读共享的方式持有目标文件，使 rename 替换目标时触发共享冲突而失败。
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ，不允许删除/替换
        .open(config_path())
        .expect("打开原配置失败");
    let result = Config::default().save();
    drop(lock);
    assert!(result.is_err(), "替换失败时 save 应返回 Err");

    assert_eq!(
        fs::read_to_string(config_path()).expect("读取原配置失败"),
        original,
        "替换失败后应保留原文件内容"
    );
    let entries: Vec<String> = fs::read_dir(&env.root)
        .expect("读取目录失败")
        .map(|entry| {
            entry
                .expect("目录项")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        entries,
        vec!["config.json".to_string()],
        "替换失败后不应留下临时文件"
    );
}
