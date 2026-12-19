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
