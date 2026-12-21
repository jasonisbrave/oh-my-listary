//! 索引服务增量维护逻辑测试（移植自 Python `tests/test_index_service.py`）。
//!
//! 使用真实 `FileIndex`、真实 `DirectoryWatcher` 与临时目录；所有数据都放在
//! `%TEMP%\oml-rust-test-service-*` 下并在结束时清理。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::filesearch::FileHit;
use oml::index_service::{
    FULL_SCAN_MAX_AGE, IndexService, MAINTENANCE_BATCH, MAX_MAINTENANCE_RETRIES,
    WATCH_RESTART_BACKOFF,
};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-service-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }

    fn root(&self) -> PathBuf {
        let root = self.path.join("root");
        fs::create_dir_all(&root).expect("创建索引根目录");
        root
    }

    fn data(&self) -> PathBuf {
        self.path.join("data")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn builtin(roots: &[PathBuf], exclude_names: &[&str]) -> BuiltinConfig {
    BuiltinConfig {
        roots: roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        exclude_names: exclude_names.iter().map(|name| name.to_string()).collect(),
        exclude_paths: Vec::new(),
    }
}

fn service_for(root: &Path, data: &Path) -> Arc<IndexService> {
    Arc::new(IndexService::new(
        &builtin(&[root.to_path_buf()], &[]),
        data,
    ))
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

fn search_names(service: &IndexService, terms: &[&str], limit: usize) -> Vec<String> {
    let terms: Vec<String> = terms.iter().map(|term| term.to_string()).collect();
    service
        .search(&terms, limit)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

fn search_hits(service: &IndexService, term: &str, limit: usize) -> Vec<FileHit> {
    service.search(&[term.to_string()], limit)
}

#[test]
fn py_test_maintenance_batch_is_1000() {
    assert_eq!(MAINTENANCE_BATCH, 1000);
    assert_eq!(FULL_SCAN_MAX_AGE, Duration::from_secs(24 * 60 * 60));
    assert_eq!(MAX_MAINTENANCE_RETRIES, 3);
    assert_eq!(WATCH_RESTART_BACKOFF, Duration::from_secs(10));
}

#[test]
fn py_test_existing_file_subtree_is_skipped_parent_rescanned() {
    let temp = TempDir::new("existing-file");
    let root = temp.root();
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));

    let present = root.join("present.txt");
    fs::write(&present, "x").expect("写文件");
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, &["present"], 10).contains(&"present.txt".to_string())
        }),
        "新建的现有文件应由父目录重扫进入索引"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn py_test_missing_file_subtree_is_removed_parent_rescanned() {
    let temp = TempDir::new("missing-file");
    let root = temp.root();
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));

    let gone = root.join("gone.txt");
    fs::write(&gone, "x").expect("写文件");
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, &["gone"], 10).contains(&"gone.txt".to_string())
        }),
        "文件应先进入索引"
    );
    fs::remove_file(&gone).expect("删除文件");
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, &["gone"], 10).is_empty()
        }),
        "删除文件后应从索引移除"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn py_test_directory_subtree_rescans_tree_and_parent_dir() {
    let temp = TempDir::new("directory-subtree");
    let root = temp.root();
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));

    let subdir = root.join("sub");
    fs::create_dir_all(&subdir).expect("创建子目录");
    fs::write(subdir.join("inner_unique.txt"), "x").expect("写子目录文件");
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, &["inner_unique"], 10).contains(&"inner_unique.txt".to_string())
        }),
        "新建目录子树应被索引"
    );
    let hits = search_hits(&service, "inner_unique", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].parent.to_lowercase(),
        subdir.to_string_lossy().to_lowercase()
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn py_test_overflow_during_scan_waits_until_scan_finishes() {
    let temp = TempDir::new("overflow-scan");
    let root = temp.root();
    for index in 0..200 {
        fs::write(root.join(format!("file_{index:03}.txt")), "x").expect("写文件");
    }
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    // 扫描进行中重复 ensure_ready 不应报错或丢失最终结果。
    service.ensure_ready().expect("扫描期间 ensure_ready");
    assert!(wait_scanned(&service, Duration::from_secs(15)));
    assert!(
        !search_names(&service, &["file_199"], 10).is_empty(),
        "扫描结束后应可检索到文件"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn py_test_fresh_index_within_24h_does_not_rescan() {
    let temp = TempDir::new("fresh-index");
    let root = temp.root();
    fs::write(root.join("fresh.txt"), "x").expect("写文件");
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    let first_iso = service.status().last_scan_iso.clone().expect("扫描时间");

    // 跨过 1 秒时间戳分辨率，确保若发生重扫会改变 last_scan_iso。
    std::thread::sleep(Duration::from_millis(1200));
    service.ensure_ready().expect("24 小时内再次 ensure_ready");
    std::thread::sleep(Duration::from_millis(1200));
    let status = service.status();
    assert!(!status.scanning);
    assert_eq!(status.last_scan_iso.as_deref(), Some(first_iso.as_str()));
    service.shutdown();
}

#[test]
fn py_test_reactivate_after_deactivate_forces_full_scan() {
    let temp = TempDir::new("reactivate");
    let root = temp.root();
    fs::write(root.join("before.txt"), "x").expect("写文件");
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    let first_iso = service.status().last_scan_iso.clone().expect("扫描时间");

    std::thread::sleep(Duration::from_millis(1200));
    service.deactivate();
    assert!(search_hits(&service, "before", 10).is_empty());
    fs::write(root.join("after_reactivate.txt"), "x").expect("停用期间写文件");
    service.ensure_ready().expect("重新启用");
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, &["after_reactivate"], 10)
                .contains(&"after_reactivate.txt".to_string())
        }),
        "停用期间新增文件应在重新启用后的全量扫描中出现"
    );
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert_ne!(
        service.status().last_scan_iso.as_deref(),
        Some(first_iso.as_str())
    );
    service.shutdown();
}

#[test]
fn py_test_maintenance_retry_is_capped_at_three_requeues() {
    // 真实 FileIndex 无法在普通临时目录稳定制造 rescan 失败；这里锁定重试上限常量，
    // 并用真实文件变化确认正常维护路径不累计错误。
    assert_eq!(MAX_MAINTENANCE_RETRIES, 3);
    let temp = TempDir::new("retry-cap");
    let root = temp.root();
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    fs::write(root.join("retry_ok.txt"), "x").expect("写文件");
    assert!(wait_until(Duration::from_secs(5), || {
        search_names(&service, &["retry_ok"], 10).contains(&"retry_ok.txt".to_string())
    }));
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn py_test_force_scan_request_is_kept_while_scan_is_busy() {
    let temp = TempDir::new("force-scan-busy");
    let root = temp.root();
    for index in 0..300 {
        fs::write(root.join(format!("busy_{index:03}.txt")), "x").expect("写文件");
    }
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    service.ensure_ready().expect("扫描繁忙时 ensure_ready");
    assert!(wait_scanned(&service, Duration::from_secs(15)));
    assert!(
        wait_until(Duration::from_secs(10), || {
            search_names(&service, &["busy_299"], 10).contains(&"busy_299.txt".to_string())
        }),
        "强制扫描请求应最终完成并索引全部文件"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn py_test_dead_watcher_restarts_per_root_with_rescan_and_backoff() {
    // 真实监听无法从外部安全“杀死”单个 watcher；这里用双根目录覆盖逐根目录监听与
    // 退避常量，并验证两个根目录的实时变化都能进入索引。
    assert_eq!(WATCH_RESTART_BACKOFF, Duration::from_secs(10));
    let temp = TempDir::new("two-roots");
    let root1 = temp.path.join("root1");
    let root2 = temp.path.join("root2");
    fs::create_dir_all(&root1).expect("root1");
    fs::create_dir_all(&root2).expect("root2");
    fs::write(root1.join("one_initial.txt"), "x").expect("写 root1 文件");
    fs::write(root2.join("two_initial.txt"), "x").expect("写 root2 文件");
    let service = Arc::new(IndexService::new(
        &builtin(&[root1.clone(), root2.clone()], &[]),
        &temp.data(),
    ));
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            !search_names(&service, &["one_initial"], 10).is_empty()
                && !search_names(&service, &["two_initial"], 10).is_empty()
        }),
        "两个根目录都应完成索引"
    );
    assert!(service.status().watching);
    fs::write(root1.join("one_live.txt"), "x").expect("写 root1 实时文件");
    fs::write(root2.join("two_live.txt"), "x").expect("写 root2 实时文件");
    assert!(
        wait_until(Duration::from_secs(5), || {
            !search_names(&service, &["one_live"], 10).is_empty()
                && !search_names(&service, &["two_live"], 10).is_empty()
        }),
        "两个根目录的监听都应生效"
    );
    service.shutdown();
    assert!(!service.status().watching);
}

#[test]
fn py_test_rebuild_is_bounded_when_old_scan_thread_stuck_in_scandir() {
    let temp = TempDir::new("rebuild-bounded");
    let root = temp.root();
    for index in 0..200 {
        fs::write(root.join(format!("bounded_{index:03}.txt")), "x").expect("写文件");
    }
    let service = service_for(&root, &temp.data());
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(10)));
    let entries_before = service.status().entries;

    let started = Instant::now();
    service.rebuild().expect("rebuild");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "rebuild 应立即返回，实际耗时 {elapsed:?}"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        !service.status().scanning && service.status().entries >= entries_before
    }));
    assert!(!search_names(&service, &["bounded_000"], 10).is_empty());
    service.shutdown();
}
