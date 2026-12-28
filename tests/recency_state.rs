//! `state.json` 治理测试：旧格式兼容、聚合、上限淘汰、开关与配置回落。

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};

use oml::config::{
    AppState, Config, MAX_RECENCY_ENTRIES, RecencyEntry, config_path, load_state, record_app_use,
    save_recency, state_path,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());
static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    _guard: MutexGuard<'static, ()>,
    root: PathBuf,
    old_oml: Option<OsString>,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_oml = env::var_os("OML_DATA_DIR");
        let root = env::temp_dir().join(format!(
            "oml-recency-state-{}-{}-{}",
            std::process::id(),
            DIR_COUNTER.fetch_add(1, Ordering::Relaxed),
            name
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建测试临时目录失败");
        // SAFETY: 本文件所有用例持有 ENV_LOCK 串行执行，Drop 时恢复。
        unsafe { env::set_var("OML_DATA_DIR", &root) };
        Self {
            _guard: guard,
            root,
            old_oml,
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        // SAFETY: 同 TestEnv::new。
        unsafe {
            match &self.old_oml {
                Some(value) => env::set_var("OML_DATA_DIR", value),
                None => env::remove_var("OML_DATA_DIR"),
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建目录失败");
    }
    fs::write(path, serde_json::to_vec(value).expect("序列化失败")).expect("写入失败");
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("读取失败")).expect("解析失败")
}

#[test]
fn reads_legacy_count_format_and_new_object_format() {
    let env = TestEnv::new("legacy");
    write_json(
        &state_path(),
        &json!({
            "recency": {
                "chrome.exe": 3,
                "Notepad.EXE": 1,
                "msedge.exe": {"count": 7, "last": 123456789}
            }
        }),
    );
    let state = load_state();
    assert_eq!(
        state.recency.get("chrome.exe"),
        Some(&RecencyEntry { count: 3, last: 0 })
    );
    assert_eq!(
        state.recency.get("notepad.exe"),
        Some(&RecencyEntry { count: 1, last: 0 })
    );
    assert_eq!(
        state.recency.get("msedge.exe"),
        Some(&RecencyEntry {
            count: 7,
            last: 123456789
        })
    );
    assert!(!env.root.join("unused").exists());
}

#[test]
fn aggregates_title_keys_and_drops_titles_on_write() {
    let _env = TestEnv::new("aggregate");
    write_json(
        &state_path(),
        &json!({
            "recency": {
                "chrome.exe|第一页": 2,
                "Chrome.EXE|Second": 3,
                "c:\\browser\\chrome.exe|Path key": 4,
                "notepad.exe|Notes": 1
            },
            "unknown_top": {"keep": true},
            "note": "保持"
        }),
    );
    let state = load_state();
    assert_eq_state_entry(&state, "chrome.exe", 9, 0);
    assert_eq_state_entry(&state, "notepad.exe", 1, 0);

    record_app_use("chrome.exe").expect("记录使用失败");
    let saved = read_json(&state_path());
    let recency = saved["recency"].as_object().expect("recency 应为对象");
    assert_eq!(recency.len(), 2);
    assert!(recency.keys().all(|key| !key.contains('|')));
    assert_eq!(recency["chrome.exe"]["count"], 10);
    assert!(recency["chrome.exe"]["last"].as_u64().unwrap_or(0) > 0);
    assert_eq!(recency["notepad.exe"]["count"], 1);
    assert_eq!(recency["notepad.exe"]["last"], 0);
    assert_eq!(saved["unknown_top"]["keep"], true);
    assert_eq!(saved["note"], "保持");
}

fn assert_eq_state_entry(state: &AppState, key: &str, count: u32, last: u64) {
    assert_eq!(state.recency.get(key), Some(&RecencyEntry { count, last }));
}

#[test]
fn preserves_unknown_top_level_keys_for_both_write_paths() {
    let _env = TestEnv::new("unknown");
    write_json(
        &state_path(),
        &json!({"recency": {"old.exe|T": 1}, "extra": [1, 2, 3], "flag": false}),
    );
    record_app_use("foo.exe").expect("记录失败");
    let saved = read_json(&state_path());
    assert_eq!(saved["extra"], json!([1, 2, 3]));
    assert_eq!(saved["flag"], false);
    assert!(saved["recency"].get("old.exe|T").is_none());
    assert_eq!(saved["recency"]["old.exe"]["count"], 1);
    assert_eq!(saved["recency"]["foo.exe"]["count"], 1);

    let mut entries = HashMap::new();
    entries.insert(
        "bar.exe".to_string(),
        RecencyEntry {
            count: 4,
            last: 999,
        },
    );
    save_recency(&entries).expect("写回失败");
    let saved = read_json(&state_path());
    assert_eq!(saved["extra"], json!([1, 2, 3]));
    assert_eq!(saved["flag"], false);
    assert_eq!(saved["recency"]["bar.exe"]["count"], 4);
    assert_eq!(saved["recency"]["bar.exe"]["last"], 999);
    // 写回会合并磁盘已有记录，不会抹掉 foo.exe。
    assert_eq!(saved["recency"]["foo.exe"]["count"], 1);
}

#[test]
fn caps_entries_and_evicts_smallest_last_then_count() {
    let _env = TestEnv::new("cap");
    let mut recency = serde_json::Map::new();
    // 258 条：最小的两条是 (last=1,count=1) 与 (last=2,count=5)。
    for i in 0..MAX_RECENCY_ENTRIES + 2 {
        let last = (i as u64) + 1;
        let count = if i == 0 { 1 } else { 5 };
        recency.insert(
            format!("app{i:03}.exe"),
            json!({"count": count, "last": last}),
        );
    }
    write_json(&state_path(), &json!({"recency": recency}));
    let state = load_state();
    assert_eq!(state.recency.len(), MAX_RECENCY_ENTRIES);
    assert!(!state.recency.contains_key("app000.exe"));
    assert!(!state.recency.contains_key("app001.exe"));
    assert!(state.recency.contains_key("app002.exe"));

    // 写入路径也执行上限：再加一个新应用应淘汰当前 (last, count) 最小者。
    record_app_use("new.exe").expect("记录失败");
    let state = load_state();
    assert_eq!(state.recency.len(), MAX_RECENCY_ENTRIES);
    assert!(state.recency.contains_key("new.exe"));
    assert!(!state.recency.contains_key("app002.exe"));

    // save_recency 同样淘汰最小的两条；并列时按字典序稳定淘汰。
    let _ = fs::remove_file(state_path());
    let mut entries = HashMap::new();
    for i in 0..MAX_RECENCY_ENTRIES + 2 {
        entries.insert(
            format!("bulk{i:03}.exe"),
            RecencyEntry {
                count: 1,
                last: i as u64,
            },
        );
    }
    save_recency(&entries).expect("写回失败");
    let state = load_state();
    assert_eq!(state.recency.len(), MAX_RECENCY_ENTRIES);
    assert!(!state.recency.contains_key("bulk000.exe"));
    assert!(!state.recency.contains_key("bulk001.exe"));
    assert!(state.recency.contains_key("bulk002.exe"));
}

#[test]
fn remember_recent_false_neither_writes_nor_deletes() {
    let _env = TestEnv::new("disabled");
    write_json(&config_path(), &json!({"remember_recent": false}));
    let original = serde_json::to_vec_pretty(&json!({
        "recency": {"chrome.exe": {"count": 5, "last": 42}, "chrome.exe|旧标题": 2},
        "keep": "yes"
    }))
    .expect("序列化失败");
    fs::write(state_path(), &original).expect("写入状态失败");

    record_app_use("chrome.exe").expect("记录使用应静默跳过");
    let mut entries = HashMap::new();
    entries.insert(
        "chrome.exe".to_string(),
        RecencyEntry {
            count: 99,
            last: 100,
        },
    );
    save_recency(&entries).expect("写回应静默跳过");
    assert_eq!(fs::read(state_path()).expect("读取失败"), original);

    // 读取本身仍返回已有数据，只是不写不删。
    let state = load_state();
    assert_eq_state_entry(&state, "chrome.exe", 7, 42);
}

#[test]
fn remember_recent_defaults_and_validation() {
    assert!(Config::default().remember_recent);
    assert!(Config::load().remember_recent);
    assert!(Config::from_json_value(&json!({})).remember_recent);
    for value in [
        json!(false),
        json!(0),
        json!("false"),
        json!("off"),
        json!("no"),
    ] {
        assert!(
            !Config::from_json_value(&json!({"remember_recent": value})).remember_recent,
            "应回落为 false: {value}"
        );
    }
    for value in [
        json!(true),
        json!(1),
        json!("true"),
        json!("on"),
        json!("yes"),
        json!("maybe"),
        json!(2),
        json!(null),
        json!([]),
    ] {
        assert!(
            Config::from_json_value(&json!({"remember_recent": value})).remember_recent,
            "应回落为默认 true: {value}"
        );
    }
}

#[test]
fn save_when_enabled_persists_and_records_timestamp() {
    let _env = TestEnv::new("enabled");
    write_json(&config_path(), &json!({"remember_recent": true}));
    record_app_use("C:\\Program Files\\App\\App.EXE|标题").expect("记录失败");
    let state = load_state();
    let entry = state.recency.get("app.exe").expect("应按 exe 名记录");
    assert_eq!(entry.count, 1);
    assert!(entry.last > 0);
}
