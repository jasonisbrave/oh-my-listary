//! 跨模块契约回归：`ServiceStatus` 状态文件序列化，以及 `FileIndex` 的持久化
//! 「需要扫描」标记。两处都被多个模块依赖（`app.rs` / `cli.rs` / `index_service.rs`），
//! 字段或语义变化必须在这里显式体现。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use oml::index_service::{STATUS_FILENAME, ScanSummary, ServiceStatus};
use oml::indexer::FileIndex;

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-status-contract-{tag}-{}-{sequence}",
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

#[test]
fn status_json_round_trips_every_field() {
    let mut status = ServiceStatus {
        entries: 10,
        dirs: 3,
        files: 7,
        scanning: false,
        watching: true,
        active: true,
        last_scan_iso: Some("2026-12-28T11:00:00+08:00".to_string()),
        errors: 2,
        watch_degraded: true,
        watcher_failed_roots: vec!["D:\\missing".to_string()],
        last_scan: Some(ScanSummary {
            finished_iso: "2026-12-28T11:00:00+08:00".to_string(),
            rebuild: true,
            ok: true,
            errors: 2,
            last_error: Some("无法读取 D:\\missing".to_string()),
        }),
    };
    let parsed = ServiceStatus::from_json(&status.to_json()).expect("应能还原");
    assert_eq!(parsed, status);

    status.last_scan = None;
    status.last_scan_iso = None;
    status.watcher_failed_roots.clear();
    let parsed = ServiceStatus::from_json(&status.to_json()).expect("应能还原空字段");
    assert_eq!(parsed, status);
    assert!(status.to_json().contains("\"last_scan\":null"));
}

#[test]
fn status_json_tolerates_missing_optional_fields_and_rejects_garbage() {
    // 旧版本写入的状态文件没有新增字段：基础字段齐全就应能读取，新增字段取默认值。
    let legacy = r#"{"entries":1,"dirs":1,"files":0,"scanning":false,"watching":true,
        "active":true,"last_scan_iso":null,"errors":0}"#;
    let parsed = ServiceStatus::from_json(legacy).expect("旧格式应可读");
    assert_eq!(parsed.entries, 1);
    assert!(!parsed.watch_degraded);
    assert!(parsed.watcher_failed_roots.is_empty());
    assert!(parsed.last_scan.is_none());

    assert!(ServiceStatus::from_json("not json").is_none());
    assert!(ServiceStatus::from_json("[]").is_none());
    assert!(ServiceStatus::from_json(r#"{"entries":1}"#).is_none());
    assert!(
        ServiceStatus::from_json(
            r#"{"entries":1,"dirs":1,"files":0,"scanning":false,"watching":true,"active":true,
            "last_scan_iso":null,"errors":0,"last_scan":{"ok":"yes"}}"#
        )
        .is_none(),
        "last_scan 字段类型不符应拒绝而不是静默丢弃"
    );
}

#[test]
fn status_file_path_is_inside_data_dir() {
    let dir = TempDir::new("path");
    let path = ServiceStatus::status_file_path(&dir.path);
    assert_eq!(path, dir.path.join(STATUS_FILENAME));
    assert_eq!(
        path.file_name().and_then(|n| n.to_str()),
        Some("index-status.json")
    );
}

#[test]
fn scan_requested_flag_persists_across_reopen_and_defaults_to_false() {
    let dir = TempDir::new("flag");
    let data_dir = dir.path.clone();
    let roots = vec![dir.path.to_string_lossy().to_string()];
    {
        let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("打开索引");
        assert!(!index.scan_requested(), "新索引默认不需要扫描");
        index.set_scan_requested(true).expect("置位");
        assert!(index.scan_requested());
        index.close(Some(Duration::from_secs(3)));
    }
    {
        let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("重新打开索引");
        assert!(index.scan_requested(), "标记应跨打开持久化");
        index.set_scan_requested(false).expect("清除");
        assert!(!index.scan_requested());
        index.close(Some(Duration::from_secs(3)));
    }
    {
        let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("再次打开索引");
        assert!(!index.scan_requested(), "清除后应保持为假");
        index.close(Some(Duration::from_secs(3)));
    }
}

#[test]
fn scan_requested_on_closed_index_is_safe() {
    let dir = TempDir::new("closed");
    let roots = vec![dir.path.to_string_lossy().to_string()];
    let index = FileIndex::open(&dir.path, Some(&roots), &[], &[]).expect("打开索引");
    index.close(Some(Duration::from_secs(3)));
    assert!(!index.scan_requested(), "已关闭索引读取返回 false");
    assert!(
        index.set_scan_requested(true).is_err(),
        "已关闭索引写入返回错误"
    );
}
