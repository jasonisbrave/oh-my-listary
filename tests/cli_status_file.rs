//! `oml.exe status` 读取数据目录 `index-status.json` 的测试（#14）。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use oml::cli::{CliOps, RealCliOps, index_status_output_for};
use oml::config::Config;
use oml::index_service::{ScanSummary, ServiceStatus};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-cli-status-{tag}-{}-{sequence}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn config_for(mode: &str, root: &str) -> Config {
    let mut config = Config::default();
    config.file_search.mode = mode.to_string();
    config.file_search.builtin.roots = vec![root.to_string()];
    config
}

fn base_status() -> ServiceStatus {
    ServiceStatus {
        entries: 42,
        dirs: 3,
        files: 39,
        scanning: false,
        watching: true,
        active: true,
        last_scan_iso: Some("2026-12-28T10:30:00+08:00".to_string()),
        errors: 0,
        watch_degraded: false,
        watcher_failed_roots: Vec::new(),
        last_scan: None,
    }
}

fn write_status(dir: &TempDir, status: &ServiceStatus) {
    fs::write(ServiceStatus::status_file_path(&dir.path), status.to_json())
        .expect("写 index-status.json");
}

#[test]
fn status_file_active_reports_index_watcher_and_last_scan() {
    let dir = TempDir::new("active");
    let mut status = base_status();
    status.last_scan = Some(ScanSummary {
        finished_iso: "2026-12-28T10:30:00+08:00".to_string(),
        rebuild: false,
        ok: true,
        errors: 0,
        last_error: None,
    });
    write_status(&dir, &status);
    let config = config_for("auto", r"D:\root");
    assert_eq!(
        index_status_output_for(&dir.path, &config),
        "自建索引启用中\n目录监听：正常\n上次扫描：2026-12-28T10:30:00+08:00 成功，0 个错误"
    );
}

#[test]
fn status_file_scanning_degraded_and_failed_scan() {
    let dir = TempDir::new("degraded");
    let mut status = base_status();
    status.scanning = true;
    status.watch_degraded = true;
    status.watcher_failed_roots = vec![r"D:\a".to_string(), r"D:\b".to_string()];
    status.last_scan = Some(ScanSummary {
        finished_iso: "2026-12-28T11:05:00+08:00".to_string(),
        rebuild: true,
        ok: false,
        errors: 3,
        last_error: Some(r"无法读取 D:\a".to_string()),
    });
    write_status(&dir, &status);
    let config = config_for("auto", r"D:\root");
    assert_eq!(
        index_status_output_for(&dir.path, &config),
        "自建索引扫描中\n目录监听：已暂停\n上次扫描：2026-12-28T11:05:00+08:00 失败，3 个错误"
    );
}

#[test]
fn status_file_inactive_everything_mode_and_failed_watcher_roots() {
    let dir = TempDir::new("failed-roots");
    let mut status = base_status();
    status.active = false;
    status.watching = false;
    status.entries = 0;
    status.files = 0;
    status.dirs = 0;
    status.last_scan_iso = None;
    status.watcher_failed_roots = vec![r"D:\missing".to_string()];
    write_status(&dir, &status);
    let config = config_for("everything", r"D:\root");
    assert_eq!(
        index_status_output_for(&dir.path, &config),
        "自建索引已停用（仅使用 Everything）\n目录监听：1 个目录监听启动失败"
    );
}

#[test]
fn missing_status_file_falls_back_to_inferred_output() {
    let dir = TempDir::new("missing");
    let config = config_for("builtin", r"D:\root");
    assert_eq!(
        index_status_output_for(&dir.path, &config),
        "（缓存状态不可用，以下为推断）\n自建索引启用中"
    );
}

#[test]
fn corrupt_status_file_falls_back_to_inferred_output() {
    let dir = TempDir::new("corrupt");
    fs::write(ServiceStatus::status_file_path(&dir.path), "not valid json")
        .expect("写损坏的状态文件");
    let config = config_for("everything", r"D:\root");
    assert_eq!(
        index_status_output_for(&dir.path, &config),
        "（缓存状态不可用，以下为推断）\n自建索引已停用（仅使用 Everything）"
    );
}

#[test]
fn real_cli_status_line_reads_oml_data_dir_status_file() {
    let dir = TempDir::new("oml-data-dir");
    let previous = std::env::var_os("OML_DATA_DIR");
    // SAFETY: 本测试文件只有此用例读写 OML_DATA_DIR，且结束时恢复原值。
    unsafe { std::env::set_var("OML_DATA_DIR", &dir.path) };
    let config = config_for("everything", r"D:\root");
    config.save().expect("写 config.json");
    let mut status = base_status();
    status.last_scan = Some(ScanSummary {
        finished_iso: "2026-12-28T12:00:00+08:00".to_string(),
        rebuild: false,
        ok: true,
        errors: 1,
        last_error: None,
    });
    write_status(&dir, &status);
    let line = RealCliOps::new().index_status_line();
    match previous {
        // SAFETY: 同上，恢复进入前的环境变量值。
        Some(value) => unsafe { std::env::set_var("OML_DATA_DIR", value) },
        // SAFETY: 同上，进入前未设置时清除。
        None => unsafe { std::env::remove_var("OML_DATA_DIR") },
    }
    assert_eq!(
        line.as_deref(),
        Some("自建索引启用中\n目录监听：正常\n上次扫描：2026-12-28T12:00:00+08:00 成功，1 个错误")
    );
}
