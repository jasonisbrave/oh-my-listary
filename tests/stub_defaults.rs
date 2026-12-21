//! 骨架阶段的安全默认行为测试。
//!
//! 这些断言只覆盖在真实实现落地后仍应成立的不变量（默认值、空状态、无效输入等），
//! 不绑定桩的空操作细节，避免阻塞后续 lane。

use oml::config::Config;
use oml::filesearch::{FileSearchWorker, select_backend};
use oml::hotkey::{DoubleCtrlDetector, HotkeyOptions, parse_hotkey};
use oml::search::normalize_text;
use oml::ui::layout::{Layout, layout, preferred_height, row_at};
use oml::ui::model::PaletteModel;
use oml::ui::theme::Theme;

fn default_value<T: Default>() -> T {
    T::default()
}

#[test]
fn config_defaults_match_python_defaults() {
    let config = Config::default();
    assert_eq!(config.hotkey, "ctrl+g");
    assert!(config.double_ctrl);
    assert_eq!(config.double_ctrl_ms, 350);
    assert_eq!(config.max_results, 12);
    assert_eq!(config.width, 720);
    assert_eq!(config.font_size, 14);
    assert!(config.show_process);
    assert!(config.topmost);
    assert_eq!(config.theme, "dark");

    assert_eq!(config.file_search.mode, "auto");
    assert_eq!(config.file_search.max_results, 8);
    assert!(config.file_search.builtin.roots.is_empty());
    assert_eq!(
        config.file_search.builtin.exclude_names,
        vec![
            "$recycle.bin",
            "system volume information",
            "node_modules",
            ".git",
            "__pycache__"
        ]
    );
    assert_eq!(config.file_search.builtin.exclude_paths, vec!["%WINDIR%"]);
}

#[test]
fn config_from_empty_json_falls_back_to_defaults() {
    let value = serde_json::json!({});
    assert_eq!(Config::from_json_value(&value), Config::default());
}

#[test]
fn palette_model_starts_empty() {
    let model = PaletteModel::default();
    assert_eq!(model, PaletteModel::new());
    assert!(model.query.is_empty());
    assert!(model.entries.is_empty());
    assert_eq!(model.selected, 0);
    assert_eq!(model.window_count, 0);
    assert!(model.status.is_empty());
    assert!(model.notice.is_none());
    assert!(!model.file_pending);
    assert!(model.file_backend.is_none());
    assert!(model.current().is_none());
}

#[test]
fn layout_computes_empty_state() {
    let empty_layout = Layout::default();
    assert!(empty_layout.rows.is_empty());
    assert_eq!(empty_layout.content_height, 0);
    assert_eq!(row_at(&empty_layout, 0, 0), None);
    let model = PaletteModel::default();
    let theme: Theme = default_value();
    let computed = layout(600, 400, &model, &theme);
    assert_eq!(computed.rows.len(), 1);
    assert_eq!(computed.rows[0].rect.height(), 40);
    assert_eq!(computed.content_height, 136);
    assert_eq!(computed.max_first_row, 0);
    assert_eq!(preferred_height(600, &model, &theme, 400), 136);
}

#[test]
fn select_backend_returns_none_when_nothing_available() {
    assert_eq!(select_backend("auto", false, false), None);
    assert_eq!(select_backend("everything", false, false), None);
    assert_eq!(select_backend("builtin", false, false), None);
}

#[test]
fn parse_hotkey_rejects_empty_input() {
    assert!(parse_hotkey("").is_err());
}

#[test]
fn double_ctrl_detector_ignores_non_ctrl_keys() {
    let mut detector = DoubleCtrlDetector::new(350);
    detector.reset();
    assert!(!detector.feed(0x41, true, 1));
    assert!(!detector.feed(0x41, false, 2));
}

#[test]
fn hotkey_options_default_is_disabled() {
    let options = HotkeyOptions::default();
    assert_eq!(options.hotkey, None);
    assert!(!options.double_ctrl);
    assert_eq!(options.double_ctrl_ms, 350);
}

#[test]
fn normalize_text_trims_and_strips_zero_width_characters() {
    assert_eq!(
        normalize_text("  a\u{200B}b\u{200C}c\u{200D}d\u{2060}e\u{FEFF}f \t"),
        "abcdef"
    );
    assert_eq!(normalize_text(""), "");
}

#[test]
fn file_search_worker_lifecycle_does_not_panic() {
    let worker = FileSearchWorker::new(0);
    worker.submit(1, "test", "auto", 8);
    worker.stop();
}

#[test]
fn logging_before_init_is_silent() {
    oml::logging::info("info");
    oml::logging::warn("warn");
    oml::logging::error("error");
    assert!(oml::logging::log_path().is_none());
}

fn panics(f: impl FnOnce() + std::panic::UnwindSafe) -> bool {
    std::panic::catch_unwind(f).is_err()
}

#[test]
fn pass2_contract_constants_match_python() {
    use std::time::Duration;

    use oml::index_service::{
        FULL_SCAN_MAX_AGE, MAINTENANCE_BATCH, MAINTENANCE_INTERVAL, MAX_MAINTENANCE_RETRIES,
        WATCH_RESTART_BACKOFF,
    };
    use oml::indexer::{CANDIDATE_CAP, CANDIDATE_FACTOR, INDEX_FILENAME, SCHEMA_VERSION};
    use oml::messages::WM_APP_PROBE_RESULT;
    use oml::settings_form::{
        BOOL_FIELDS, BUILTIN_LIST_LABELS, BUILTIN_RAW_KEYS, FILE_SEARCH_MAX_LABEL,
        FILE_SEARCH_MODE_LABEL, LABELS, RANGES,
    };

    assert_eq!(SCHEMA_VERSION, 2);
    assert_eq!(INDEX_FILENAME, "index.sqlite3");
    assert_eq!(CANDIDATE_FACTOR, 20);
    assert_eq!(CANDIDATE_CAP, 2000);

    assert_eq!(FULL_SCAN_MAX_AGE, Duration::from_secs(24 * 60 * 60));
    assert_eq!(MAINTENANCE_BATCH, 1000);
    assert_eq!(MAINTENANCE_INTERVAL, Duration::from_secs(1));
    assert_eq!(MAX_MAINTENANCE_RETRIES, 3);
    assert_eq!(WATCH_RESTART_BACKOFF, Duration::from_secs(10));

    assert_eq!(
        RANGES,
        [
            ("double_ctrl_ms", 100, 1000),
            ("width", 400, 1600),
            ("font_size", 8, 32),
            ("max_results", 3, 50),
        ]
    );
    assert_eq!(
        LABELS,
        [
            ("double_ctrl_ms", "双击间隔（毫秒）"),
            ("width", "面板宽度"),
            ("font_size", "字体大小"),
            ("max_results", "最多结果数"),
        ]
    );
    assert_eq!(BOOL_FIELDS, ["double_ctrl", "show_process", "topmost"]);
    assert_eq!(FILE_SEARCH_MODE_LABEL, "文件搜索模式");
    assert_eq!(FILE_SEARCH_MAX_LABEL, "文件搜索最多显示条数");
    assert_eq!(
        BUILTIN_LIST_LABELS,
        [
            ("roots", "索引根目录"),
            ("exclude_names", "排除目录名"),
            ("exclude_paths", "排除路径"),
        ]
    );
    assert_eq!(
        BUILTIN_RAW_KEYS,
        [
            ("roots", "file_search_roots"),
            ("exclude_names", "file_search_exclude_names"),
            ("exclude_paths", "file_search_exclude_paths"),
        ]
    );

    assert_eq!(
        WM_APP_PROBE_RESULT,
        windows::Win32::UI::WindowsAndMessaging::WM_APP + 13
    );
}

#[test]
fn pass2_stubs_fail_per_contract() {
    use oml::indexer::IndexError;

    // indexer.rs
    assert!(panics(|| {
        let _ = oml::indexer::is_reparse_point(0);
    }));
    assert!(panics(|| {
        let _ = oml::indexer::default_roots();
    }));
    let err = oml::indexer::FileIndex::open(std::path::Path::new("unused"), None, &[], &[])
        .err()
        .expect("桩应返回 Err");
    assert!(matches!(&err, IndexError::Open(msg) if msg.contains("Pass 2 未实现")));
    assert_eq!(IndexError::Closed.to_string(), "索引已关闭");
    assert!(
        IndexError::Sqlite("x".into())
            .to_string()
            .contains("索引数据库错误")
    );

    // watcher.rs（真实行为由 tests/watcher_logic.rs 与 tests/watcher_live.rs 覆盖）
    assert!(oml::watcher::parse_changes(&[]).is_empty());
    assert_eq!(
        oml::watcher::ChangeCoalescer::new(None, None, 10).pending_count(),
        0
    );
    let missing_root = std::env::temp_dir()
        .join(format!(
            "oml-rust-test-watcher-missing-{}",
            std::process::id()
        ))
        .to_string_lossy()
        .into_owned();
    let watcher_err = oml::watcher::DirectoryWatcher::new(
        &missing_root,
        std::sync::Arc::new(|_: &str| {}),
        None,
        None,
        None,
        1024,
    )
    .err()
    .expect("不存在的目录应返回 Err");
    assert!(watcher_err.contains("无法监听目录"));

    // index_service.rs
    assert!(panics(|| {
        let _ = oml::index_service::IndexService::new(
            &oml::config::BuiltinConfig::default(),
            std::path::Path::new("unused"),
        );
    }));

    // settings_form.rs
    assert!(panics(|| {
        let _ = oml::settings_form::validate_settings_input(&serde_json::json!({}));
    }));
    assert!(panics(|| {
        let _ = oml::settings_form::merge_settings(&serde_json::json!({}), &serde_json::json!({}));
    }));

    // ui/settings.rs
    let dialog_err = oml::ui::settings::SettingsDialog::open(
        0,
        &oml::config::Config::default(),
        oml::ui::settings::SettingsHooks {
            save: std::sync::Arc::new(|_| Ok(())),
            rebuild_index: std::sync::Arc::new(|| {}),
            index_status: std::sync::Arc::new(String::new),
        },
    )
    .err()
    .expect("桩应返回 Err");
    assert!(dialog_err.contains("Pass 2 未实现"));

    // cli.rs / launcher.rs（真实行为；不调用 launch_detached 以免拉起真实进程）
    assert!(oml::cli::usage().contains("usage: oml"));
    assert_eq!(oml::cli::run(&["--help".to_string()]), 0);
    let missing =
        oml::launcher::resolve_launcher_path(std::path::Path::new("D:\\nonexistent-dir\\oml.exe"))
            .expect_err("目录中没有 omlw.exe 应返回 Err");
    assert!(missing.contains("omlw.exe"));
}

#[test]
fn pass2_incremental_apis_do_not_panic() {
    let mut painter = oml::ui::paint::Painter::new(96);
    painter.set_show_process(true);
    let worker = FileSearchWorker::new(0);
    worker.set_index_service(None);
    worker.stop();
}
