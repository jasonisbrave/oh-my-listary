//! `set_enabled` 运行中切换测试：不依赖真实前台事件，验证停止清空与重新启用。

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use oml::config::{RecencyEntry, state_path};
use oml::recency::{current, set_enabled, tracker};
use oml::search::{rank_windows, rank_windows_with_recency};
use oml::win::window::WindowItem;

struct TempDataDir {
    old: Option<OsString>,
    root: PathBuf,
}

impl TempDataDir {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            env::temp_dir().join(format!("oml-recency-toggle-{}-{stamp}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建测试临时目录失败");
        let old = env::var_os("OML_DATA_DIR");
        // SAFETY: 本文件仅有一个用例，结束前恢复环境变量。
        unsafe { env::set_var("OML_DATA_DIR", &root) };
        Self { old, root }
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        // SAFETY: 同 TempDataDir::new。
        unsafe {
            match &self.old {
                Some(value) => env::set_var("OML_DATA_DIR", value),
                None => env::remove_var("OML_DATA_DIR"),
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct DisableOnDrop;

impl Drop for DisableOnDrop {
    fn drop(&mut self) {
        let _ = set_enabled(false);
    }
}

fn window(hwnd: isize, title: &str, exe: &str) -> WindowItem {
    WindowItem {
        hwnd,
        title: title.to_string(),
        class_name: "TestClass".to_string(),
        pid: 100 + hwnd as u32,
        exe_path: format!(r"C:\apps\{exe}"),
        exe_name: exe.to_string(),
        aumid: None,
    }
}

#[test]
fn set_enabled_toggles_tracker_and_clears_recency_for_ranking() {
    let _data = TempDataDir::new();
    let _cleanup = DisableOnDrop;
    set_enabled(false).expect("停用失败");
    assert!(current().is_empty());

    let now_ms = oml::config::now_unix_ms();
    let state = serde_json::json!({
        "recency": {
            "chrome.exe": { "count": 100, "last": now_ms }
        }
    });
    let path = state_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建目录失败");
    }
    fs::write(&path, serde_json::to_vec(&state).expect("序列化失败")).expect("写入失败");

    set_enabled(true).expect("启用失败");
    let first = tracker().expect("启用后应运行跟踪器");
    let loaded = current();
    assert_eq!(
        loaded.get("chrome.exe"),
        Some(&RecencyEntry {
            count: 100,
            last: now_ms
        })
    );

    set_enabled(false).expect("停用失败");
    assert!(tracker().is_none());
    assert!(current().is_empty());

    let items = vec![
        window(1, "Alpha", "alpha.exe"),
        window(2, "Chrome", "chrome.exe"),
    ];
    // 有数据时 chrome.exe 应排前；停用后内存表清空，空查询退回标题序。
    let ranked_with_data = rank_windows_with_recency("", &items, 10, &loaded, now_ms);
    let titles_with_data: Vec<&str> = ranked_with_data
        .iter()
        .map(|(item, _)| item.title.as_str())
        .collect();
    assert_eq!(titles_with_data, vec!["Chrome", "Alpha"]);
    let empty = current();
    assert!(empty.is_empty());
    let ranked = rank_windows_with_recency("", &items, 10, &empty, now_ms);
    let titles: Vec<&str> = ranked.iter().map(|(item, _)| item.title.as_str()).collect();
    assert_eq!(titles, vec!["Alpha", "Chrome"]);
    assert_eq!(
        titles,
        rank_windows("", &items, 10)
            .iter()
            .map(|(item, _)| item.title.as_str())
            .collect::<Vec<_>>()
    );

    set_enabled(true).expect("启用失败");
    let second = tracker().expect("重新启用后应运行跟踪器");
    assert!(!Arc::ptr_eq(&first, &second));
    set_enabled(false).expect("停用失败");
    assert!(current().is_empty());
}
