//! 索引服务真实文件系统冒烟测试。
//!
//! 所有根本目录与索引数据都位于 `%TEMP%\oml-rust-test-service-*`，不触碰真实磁盘根目录。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::IndexService;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-service-{}-smoke-{}-{}",
            std::process::id(),
            tag,
            id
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

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F) -> Option<Duration> {
    let started = Instant::now();
    loop {
        if predicate() {
            return Some(started.elapsed());
        }
        if started.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn search_names(service: &IndexService, term: &str, limit: usize) -> Vec<String> {
    service
        .search(&[term.to_string()], limit)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
    .is_some()
}

fn make_service(root: &Path, data: &Path, excludes: &[&str]) -> Arc<IndexService> {
    Arc::new(IndexService::new(
        &builtin(&[root.to_path_buf()], excludes),
        data,
    ))
}

#[test]
fn smoke_start_activate_ensure_ready_search_finds_existing_file() {
    let temp = TempDir::new("basic");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("root");
    fs::write(root.join("needle.txt"), "x").expect("写文件");

    let service = make_service(&root, &temp.path.join("data"), &[]);
    service.start().expect("start");
    service.activate().expect("activate");
    service.ensure_ready().expect("ensure_ready");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, "needle", 10).contains(&"needle.txt".to_string())
        })
        .is_some()
    );
    service.shutdown();
}

#[test]
fn smoke_live_create_delete_and_directory_rename() {
    let temp = TempDir::new("live");
    let root = temp.path.join("root");
    fs::create_dir_all(root.join("src").join("oldname")).expect("创建目录");
    fs::write(root.join("src").join("oldname").join("target.txt"), "x").expect("写文件");

    let service = make_service(&root, &temp.path.join("data"), &[]);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            !search_names(&service, "target", 10).is_empty()
        })
        .is_some()
    );

    // 1) 新建文件后最多 5 秒能搜到
    let fresh = root.join("src").join("fresh_unique_7f3a.txt");
    fs::write(&fresh, "new").expect("写新建文件");
    let created = wait_until(Duration::from_secs(5), || {
        search_names(&service, "fresh_unique_7f3a", 10)
            .contains(&"fresh_unique_7f3a.txt".to_string())
    });
    assert!(created.is_some(), "新建文件应在 5 秒内可搜到");

    // 2) 删除后最多 5 秒搜不到
    fs::remove_file(&fresh).expect("删除文件");
    let removed = wait_until(Duration::from_secs(5), || {
        search_names(&service, "fresh_unique_7f3a", 10).is_empty()
    });
    assert!(removed.is_some(), "删除的文件应在 5 秒内从索引消失");

    // 3) 重命名目录后旧路径搜不到、新路径搜到
    let old_dir = root.join("src").join("oldname");
    let new_dir = root.join("src").join("newname_5c9b");
    fs::rename(&old_dir, &new_dir).expect("重命名目录");
    let renamed = wait_until(Duration::from_secs(5), || {
        if !search_names(&service, "oldname", 10).is_empty() {
            return false;
        }
        let hits = service.search(&["target".to_string()], 10);
        !hits.is_empty()
            && hits.iter().all(|hit| {
                hit.parent
                    .to_lowercase()
                    .starts_with(&new_dir.to_string_lossy().to_lowercase())
            })
            && search_names(&service, "newname_5c9b", 10).contains(&"newname_5c9b".to_string())
    });
    assert!(renamed.is_some(), "目录重命名应在 5 秒内同步到索引");
    service.shutdown();
}

#[test]
fn smoke_excluded_directory_changes_are_ignored() {
    let temp = TempDir::new("exclude");
    let root = temp.path.join("root");
    fs::create_dir_all(root.join("excluded")).expect("创建排除目录");
    fs::write(root.join("excluded").join("inside.txt"), "x").expect("写排除目录文件");
    fs::write(root.join("normal.txt"), "x").expect("写普通文件");

    let service = make_service(&root, &temp.path.join("data"), &["excluded"]);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, "normal", 10).contains(&"normal.txt".to_string())
        })
        .is_some()
    );
    assert!(search_names(&service, "inside", 10).is_empty());
    let entries_before = service.status().entries;

    fs::write(root.join("excluded").join("should_not_index_4d2e.txt"), "x")
        .expect("写排除目录新文件");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(search_names(&service, "should_not_index_4d2e", 10).is_empty());
    assert_eq!(service.status().entries, entries_before);
    service.shutdown();
}

#[test]
fn smoke_rebuild_keeps_entries_and_reconfigure_switches_roots() {
    let temp = TempDir::new("reconfigure");
    let root1 = temp.path.join("root1");
    let root2 = temp.path.join("root2");
    fs::create_dir_all(&root1).expect("root1");
    fs::create_dir_all(&root2).expect("root2");
    fs::write(root1.join("old_unique.txt"), "x").expect("写旧根文件");
    fs::write(root2.join("new_unique.txt"), "x").expect("写新根文件");

    let data = temp.path.join("data");
    let service = make_service(&root1, &data, &[]);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, "old_unique", 10).contains(&"old_unique.txt".to_string())
        })
        .is_some()
    );
    let entries = service.status().entries;

    service.rebuild().expect("rebuild");
    assert!(
        wait_until(Duration::from_secs(10), || {
            !service.status().scanning && service.status().entries == entries
        })
        .is_some(),
        "rebuild 后条目数应保持不变"
    );

    service
        .reconfigure(&builtin(std::slice::from_ref(&root2), &[]))
        .expect("reconfigure");
    assert!(
        wait_until(Duration::from_secs(10), || {
            search_names(&service, "new_unique", 10).contains(&"new_unique.txt".to_string())
                && search_names(&service, "old_unique", 10).is_empty()
        })
        .is_some(),
        "reconfigure 后应只索引新根目录"
    );

    // 旧根目录的变化不再影响索引。
    fs::write(root1.join("after_switch.txt"), "x").expect("写旧根新文件");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(search_names(&service, "after_switch", 10).is_empty());
    service.shutdown();
}

#[test]
fn smoke_shutdown_within_five_seconds_and_stops_watching() {
    let temp = TempDir::new("shutdown");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("root");
    for index in 0..50 {
        fs::write(root.join(format!("shutdown_{index:02}.txt")), "x").expect("写文件");
    }
    let service = make_service(&root, &temp.path.join("data"), &[]);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));

    let started = Instant::now();
    service.shutdown();
    let elapsed = started.elapsed();
    assert!(
        elapsed <= Duration::from_secs(5),
        "shutdown 应在 5 秒内返回，实际 {elapsed:?}"
    );
    let status = service.status();
    assert!(!status.watching, "shutdown 后不应仍有活跃监听");
    assert!(!status.active);
    assert_eq!(status.entries, 0);

    // 再次 shutdown 应幂等且快速。
    let again = Instant::now();
    service.shutdown();
    assert!(again.elapsed() <= Duration::from_secs(1));
    assert!(!service.status().watching);
}

#[test]
fn smoke_deactivate_makes_search_empty() {
    let temp = TempDir::new("deactivate");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("root");
    fs::write(root.join("needle.txt"), "x").expect("写文件");
    let service = make_service(&root, &temp.path.join("data"), &[]);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, "needle", 10).contains(&"needle.txt".to_string())
        })
        .is_some()
    );

    service.deactivate();
    assert!(service.search(&["needle".to_string()], 10).is_empty());
    assert!(service.search(&["needle".to_string()], 10).is_empty());
    let status = service.status();
    assert!(!status.active);
    assert!(!status.watching);
    service.shutdown();
}
