//! Palette 窗口生命周期测试（PALETTE lane）；不抢前台。

use std::sync::Arc;

use oml::config::Config;
use oml::filesearch::{Backend, FileHit, FileResults, FileSearchWorker, ScoredFile};
use oml::ui::Palette;

#[test]
fn new_starts_hidden_and_stale_file_results_are_ignored() {
    let config = Config::default();
    let worker = Arc::new(FileSearchWorker::new(0));
    let mut palette = Palette::new(0, &config, worker).expect("创建隐藏面板窗口");
    assert!(!palette.is_visible());

    let stale = FileResults {
        seq: u64::MAX,
        hits: vec![ScoredFile {
            hit: FileHit {
                name: "stale.txt".to_string(),
                parent: r"C:\tmp".to_string(),
                is_dir: false,
                is_drive: false,
            },
            score: 100,
            name_hits: vec![0],
        }],
        backend: Some(Backend::Everything),
        status: "过期结果".to_string(),
    };
    palette.on_file_results(stale);
    assert!(!palette.is_visible());

    palette.destroy();
}

#[test]
fn applying_settings_updates_worker_and_theme_without_showing() {
    let config = Config::default();
    let worker = Arc::new(FileSearchWorker::new(0));
    let mut palette = Palette::new(0, &config, worker).expect("创建隐藏面板窗口");
    let next_worker = Arc::new(FileSearchWorker::new(0));
    palette.apply_settings(&config, next_worker);
    assert!(!palette.is_visible());
    palette.destroy();
}

#[test]
#[ignore = "会抢前台：真实 show/hide/toggle 交互"]
fn show_hide_toggle_roundtrip() {
    let config = Config::default();
    let worker = Arc::new(FileSearchWorker::new(0));
    let mut palette = Palette::new(0, &config, worker).expect("创建隐藏面板窗口");
    palette.show(&config);
    assert!(palette.is_visible());
    palette.hide();
    assert!(!palette.is_visible());
    palette.toggle(&config);
    assert!(palette.is_visible());
    palette.toggle(&config);
    assert!(!palette.is_visible());
    palette.destroy();
}
