//! 服务层批量维护（每 tick 一次 `run_maintenance`）的验收测试。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::{IndexService, requeue_failed_batch};
use oml::watcher::{ChangeBatch, ChangeCoalescer};

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-batch-service-{}-{}-{}",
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

fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn builtin(root: &Path) -> BuiltinConfig {
    BuiltinConfig {
        roots: vec![root.to_string_lossy().into_owned()],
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

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

fn search_names(service: &IndexService, term: &str, limit: usize) -> HashSet<String> {
    service
        .search(&[term.to_string()], limit)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

#[test]
fn requeue_failed_batch_preserves_dirs_and_subtrees() {
    let _lock = lock_tests();
    let coalescer = ChangeCoalescer::new(None, None, 100);
    coalescer.add(r"C:\oml-requeue\a\one.txt");
    coalescer.add(r"C:\oml-requeue\b\two.txt");
    let batch = coalescer.take_batch(100);
    assert_eq!(batch.dirs.len(), 2);
    assert_eq!(batch.subtrees.len(), 2);

    requeue_failed_batch(&coalescer, &batch);
    let again = coalescer.take_batch(100);
    assert_eq!(again.dirs, batch.dirs, "目录项应原样放回并保持顺序");
    assert_eq!(again.subtrees, batch.subtrees, "子树项应原样放回并保持顺序");

    // 目录项与子树项分别放回后，不应把目录项变成子树或反之。
    let mut direct = ChangeBatch::default();
    direct.dirs.push(r"C:\oml-requeue\c".to_string());
    requeue_failed_batch(&coalescer, &direct);
    let taken = coalescer.take_batch(100);
    assert_eq!(taken.dirs, direct.dirs);
    assert!(taken.subtrees.is_empty());
}

#[test]
fn burst_changes_are_committed_in_a_small_number_of_batches() {
    let _lock = lock_tests();
    let temp = TempDir::new("burst");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("创建根目录");
    for index in 0..30 {
        fs::write(root.join(format!("bdeleted_{index:03}.txt")), "x").expect("写删除基线文件");
        fs::write(root.join(format!("bold_{index:03}.txt")), "x").expect("写改名基线文件");
    }
    let data = temp.path.join("data");
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(20)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应武装"
    );
    assert!(
        search_names(&service, "bdeleted", 100).contains("bdeleted_000.txt"),
        "删除基线文件应先被索引"
    );
    let batches_before = service.maintenance_batches();

    let mut expected = HashSet::new();
    for dir_index in 0..150 {
        let directory = root.join(format!("d{dir_index:03}"));
        fs::create_dir_all(&directory).expect("创建子目录");
        for file_index in 0..2 {
            let name = format!("batchburst_new_{dir_index:03}_{file_index}.txt");
            fs::write(directory.join(&name), "x").expect("写新文件");
            expected.insert(name);
        }
    }
    for index in 0..30 {
        fs::remove_file(root.join(format!("bdeleted_{index:03}.txt"))).expect("删除基线文件");
        let old_name = format!("bold_{index:03}.txt");
        let new_name = format!("batchburst_ren_{index:03}.txt");
        fs::rename(root.join(old_name), root.join(&new_name)).expect("改名基线文件");
        expected.insert(new_name);
    }

    let settled = wait_until(Duration::from_secs(30), || {
        let found = search_names(&service, "batchburst", 1000);
        expected.iter().all(|name| found.contains(name))
            && search_names(&service, "bdeleted", 100).is_empty()
            && search_names(&service, "bold_", 100).is_empty()
    });
    if !settled {
        let found = search_names(&service, "batchburst", 1000);
        let missing: Vec<&String> = expected
            .iter()
            .filter(|name| !found.contains(*name))
            .collect();
        panic!(
            "突发变更未全部稳定索引：期望 {} 个，实际 {} 个，缺失示例 {:?}",
            expected.len(),
            found.len(),
            missing.iter().take(5).collect::<Vec<_>>()
        );
    }
    let found = search_names(&service, "batchburst", 1000);
    assert_eq!(found.len(), expected.len());

    thread::sleep(Duration::from_millis(1200));
    let batches_after = service.maintenance_batches();
    let delta = batches_after - batches_before;
    assert!(
        (1..=5).contains(&delta),
        "一轮突发应只产生少量批量维护调用，实际增加 {delta} 次"
    );
    service.shutdown();
}

#[test]
fn deferred_large_subtree_is_rescanned_after_batch() {
    let _lock = lock_tests();
    let temp = TempDir::new("deferred-tree");
    let root = temp.path.join("root");
    let big = root.join("big");
    fs::create_dir_all(&big).expect("创建大树目录");
    const DIRS: usize = 205;
    for index in 0..DIRS {
        let directory = big.join(format!("sub{index:03}"));
        fs::create_dir_all(&directory).expect("创建子目录");
        fs::write(directory.join(format!("bigsub_{index:03}.txt")), "x").expect("写文件");
    }
    let data = temp.path.join("data");
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(20)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应武装"
    );

    let moved = root.join("big_moved");
    fs::rename(&big, &moved).expect("改名大树目录");
    let expected_parent = "big_moved";
    let settled = wait_until(Duration::from_secs(30), || {
        let hits = service.search(&["bigsub".to_string()], 400);
        hits.len() == DIRS
            && hits
                .iter()
                .all(|hit| hit.parent.to_lowercase().contains(expected_parent))
    });
    if !settled {
        let hits = service.search(&["bigsub".to_string()], 400);
        panic!(
            "超过 200 目录的延期子树最终应被正确索引：期望 {DIRS} 个，实际 {} 个，父目录示例 {:?}",
            hits.len(),
            hits.iter()
                .take(3)
                .map(|hit| &hit.parent)
                .collect::<Vec<_>>()
        );
    }
    service.shutdown();
}
