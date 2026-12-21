//! 门禁修复测试（S2）：被放弃资源的延迟回收与上限降级。
//!
//! 本文件中的测试共享进程级 `ABANDONED_RESOURCES`，用全局 `TEST_LOCK` 串行化，结束时清理资源与临时目录。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::IndexService;
use oml::watcher::{
    MAX_ABANDONED_RESOURCES, abandoned_count, reclaim_abandoned, test_abandon_resource,
    test_signal_all_abandoned,
};

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-gate-watcher-{}-{}-{}",
            std::process::id(),
            tag,
            sequence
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

fn lock_tests() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

/// 清理全局被放弃资源：唤醒全部并回收，保证测试之间互不影响。
struct WatcherGuard;

impl WatcherGuard {
    fn clean() -> Self {
        drain_abandoned();
        WatcherGuard
    }
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        drain_abandoned();
    }
}

fn drain_abandoned() {
    test_signal_all_abandoned();
    for _ in 0..MAX_ABANDONED_RESOURCES + 1 {
        if reclaim_abandoned() == 0 {
            break;
        }
    }
    test_signal_all_abandoned();
    let _ = reclaim_abandoned();
}

fn builtin(roots: &[PathBuf]) -> BuiltinConfig {
    BuiltinConfig {
        roots: roots
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        exclude_names: Vec::new(),
        exclude_paths: Vec::new(),
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F) -> bool {
    let started = Instant::now();
    loop {
        if predicate() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_scanned(service: &IndexService) -> bool {
    wait_until(Duration::from_secs(10), || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

fn setup(tag: &str) -> (TempDir, PathBuf, PathBuf) {
    let temp = TempDir::new(tag);
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("创建根目录");
    fs::write(root.join("needle.txt"), "x").expect("写文件");
    let data = temp.path.join("data");
    (temp, root, data)
}

#[test]
fn s2_signaled_abandoned_resource_is_reclaimed_on_watcher_stop() {
    let _lock = lock_tests();
    let _guard = WatcherGuard::clean();
    let (_temp, root, data) = setup("reclaim");
    let service = IndexService::new(&builtin(std::slice::from_ref(&root)), &data);
    service.activate().expect("activate");
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应启动"
    );

    test_abandon_resource(false);
    assert_eq!(abandoned_count(), 1);

    // 尚未完成时不会被回收。
    assert_eq!(reclaim_abandoned(), 0);
    assert_eq!(abandoned_count(), 1);

    // 延迟完成的 IO 被唤醒后，下一次 watcher 停止时回收。
    test_signal_all_abandoned();
    service.deactivate();
    assert_eq!(abandoned_count(), 0, "已完成的被放弃资源应在停止监听时回收");
    service.shutdown();
}

#[test]
fn s2_permanent_pending_resources_degrade_watchers_without_unbounded_growth() {
    let _lock = lock_tests();
    let _guard = WatcherGuard::clean();
    let (_temp, root, data) = setup("degrade");
    let service = IndexService::new(&builtin(std::slice::from_ref(&root)), &data);

    for _ in 0..MAX_ABANDONED_RESOURCES {
        test_abandon_resource(false);
    }
    assert_eq!(abandoned_count(), MAX_ABANDONED_RESOURCES);

    service.activate().expect("达到上限时仍应能启用索引");
    assert!(wait_scanned(&service), "索引扫描仍应完成");
    let status = service.status();
    assert!(status.active);
    assert!(!status.watching, "被放弃资源达到上限后不再自动启动监听");
    let errors_after_first = status.errors;

    let names: Vec<String> = service
        .search(&["needle".to_string()], 10)
        .into_iter()
        .map(|hit| hit.name)
        .collect();
    assert!(names.iter().any(|name| name == "needle.txt"));

    for _ in 0..3 {
        service.deactivate();
        service.activate().expect("降级状态下重新启用仍应成功");
        assert!(wait_scanned(&service));
        let status = service.status();
        assert!(status.active);
        assert!(!status.watching, "降级后不得自动重启监听");
        assert_eq!(
            status.errors, errors_after_first,
            "降级后错误数不应继续增长"
        );
        assert_eq!(
            abandoned_count(),
            MAX_ABANDONED_RESOURCES,
            "被放弃资源数量不得超过上限"
        );
    }

    // 清理后全部回收，服务端不再遗留资源。
    service.shutdown();
    drain_abandoned();
    assert_eq!(abandoned_count(), 0, "清理后应全部回收");
}
