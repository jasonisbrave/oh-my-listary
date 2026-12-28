//! 门禁修复测试（B2）：`FileIndex::rescan_dir` / `rescan_tree` 遍历期间不持状态锁。
//!
//! 本文件中的测试共享进程级 `ENUM_HOOK`，用全局 `TEST_LOCK` 串行化，结束时清理钩子与临时目录。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use oml::indexer::{ENUM_HOOK, FileIndex, INDEX_FILENAME, IndexError, IndexTestHook};
use rusqlite::Connection;

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-gate-indexer-{}-{}-{}",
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

fn clear_hooks() {
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

struct GateGuard;

impl GateGuard {
    fn clear() -> Self {
        clear_hooks();
        GateGuard
    }
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        clear_hooks();
    }
}

fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn install_blocking_enum() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let first = Arc::new(AtomicBool::new(true));
    let hook: IndexTestHook = Arc::new(move || {
        if first.swap(false, Ordering::SeqCst) {
            let _ = entered_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(10));
        }
    });
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);
    (entered_rx, release_tx)
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    data: PathBuf,
    index: Arc<FileIndex>,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let temp = TempDir::new(tag);
        let root = temp.path.join("root");
        fs::create_dir_all(root.join("sub")).expect("创建根目录");
        fs::write(root.join("alpha.txt"), "x").expect("写 alpha");
        fs::write(root.join("beta.txt"), "x").expect("写 beta");
        fs::write(root.join("sub").join("gamma.txt"), "x").expect("写 gamma");
        let data = temp.path.join("data");
        let roots = vec![path_string(&root)];
        let index = Arc::new(FileIndex::open(&data, Some(&roots), &[], &[]).expect("打开索引"));
        index.start_scan(false, None).expect("全量扫描");
        assert!(
            index.wait_idle(Some(Duration::from_secs(5))),
            "初始扫描应完成"
        );
        Self {
            _temp: temp,
            root,
            data,
            index,
        }
    }

    fn snapshot(&self) -> Vec<(String, String, String, i64)> {
        let conn = Connection::open(self.data.join(INDEX_FILENAME)).expect("打开数据库");
        let mut statement = conn
            .prepare(
                "SELECT CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name \
                 ELSE d.path || '\\' || e.name END AS path, e.name, d.path, e.is_dir \
                 FROM entries e JOIN dirs d ON d.id = e.dir_id ORDER BY path",
            )
            .expect("准备查询");
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .expect("查询")
            .map(|row| row.expect("行"))
            .collect()
    }
}

#[test]
fn b2_rescan_dir_holds_no_lock_during_enumeration_and_cancel_preserves_rows() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let fixture = Fixture::new("rescan-cancel");
    let before = fixture.snapshot();
    assert!(!before.is_empty(), "初始索引应有行");

    let (entered_rx, release_tx) = install_blocking_enum();
    let worker = Arc::clone(&fixture.index);
    let target = path_string(&fixture.root);
    let handle = thread::spawn(move || worker.rescan_dir(&target));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("枚举钩子应被调用");

    let started = Instant::now();
    fixture.index.cancel_scan();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "cancel_scan 不应被枚举阻塞，实际 {:?}",
        started.elapsed()
    );

    let started = Instant::now();
    let hits = fixture.index.search(&["alpha".to_string()], 10);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "search 不应被枚举阻塞，实际 {:?}",
        started.elapsed()
    );
    assert!(
        hits.iter().any(|hit| hit.name == "alpha.txt"),
        "枚举期间检索仍应看到旧行"
    );

    let started = Instant::now();
    let stats = fixture.index.stats();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "stats 不应被枚举阻塞，实际 {:?}",
        started.elapsed()
    );
    assert!(stats.entries > 0);

    release_tx.send(()).expect("释放枚举钩子");
    let result = handle.join().expect("重扫线程不应 panic");
    assert!(
        matches!(result, Err(IndexError::Rescan { .. })),
        "取消后应报告未完成，实际 {result:?}"
    );
    assert_eq!(fixture.snapshot(), before, "取消后旧行应完整保留");
}

#[test]
fn b2_close_during_rescan_dir_returns_fast_and_late_enumeration_does_not_write() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let fixture = Fixture::new("rescan-close");
    let before = fixture.snapshot();
    assert!(!before.is_empty());

    let (entered_rx, release_tx) = install_blocking_enum();
    let worker = Arc::clone(&fixture.index);
    let target = path_string(&fixture.root);
    let handle = thread::spawn(move || worker.rescan_dir(&target));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("枚举钩子应被调用");

    let started = Instant::now();
    let closed = fixture.index.close(Some(Duration::from_millis(500)));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "close 不应被枚举阻塞，实际 {:?}",
        started.elapsed()
    );
    assert!(closed, "无在途扫描时 close 应在超时内完成");

    release_tx.send(()).expect("释放枚举钩子");
    let result = handle.join().expect("重扫线程不应 panic");
    assert!(
        matches!(result, Err(IndexError::Closed)),
        "连接已关闭时重扫应返回 Closed，实际 {result:?}"
    );
    assert_eq!(
        fixture.snapshot(),
        before,
        "关闭后不得向数据库写入，旧行应完整保留"
    );
}

#[test]
fn b2_rescan_dir_enumeration_failure_preserves_rows() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let fixture = Fixture::new("rescan-failure");
    let before = fixture.snapshot();
    assert!(!before.is_empty());

    let (entered_rx, release_tx) = install_blocking_enum();
    let worker = Arc::clone(&fixture.index);
    let target = path_string(&fixture.root);
    let handle = thread::spawn(move || worker.rescan_dir(&target));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("枚举钩子应被调用");

    fs::remove_dir_all(&fixture.root).expect("删除待枚举目录");
    release_tx.send(()).expect("释放枚举钩子");
    let result = handle.join().expect("重扫线程不应 panic");
    assert!(
        matches!(result, Err(IndexError::Rescan { .. })),
        "枚举失败应返回 Rescan 错误，实际 {result:?}"
    );
    assert_eq!(fixture.snapshot(), before, "枚举失败后旧行应完整保留");
}

#[test]
fn b2_rescan_tree_holds_no_lock_and_cancel_preserves_rows() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let fixture = Fixture::new("rescan-tree-cancel");
    let before = fixture.snapshot();
    assert!(!before.is_empty());

    let (entered_rx, release_tx) = install_blocking_enum();
    let worker = Arc::clone(&fixture.index);
    let target = path_string(&fixture.root);
    let handle = thread::spawn(move || worker.rescan_tree(&target));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("枚举钩子应被调用");

    let started = Instant::now();
    let _ = fixture.index.stats();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "rescan_tree 枚举期间 stats 不应被阻塞"
    );
    let started = Instant::now();
    fixture.index.cancel_scan();
    assert!(started.elapsed() < Duration::from_secs(1));
    let started = Instant::now();
    let _ = fixture.index.search(&["beta".to_string()], 10);
    assert!(started.elapsed() < Duration::from_secs(1));

    release_tx.send(()).expect("释放枚举钩子");
    let result = handle.join().expect("子树重扫线程不应 panic");
    assert!(
        matches!(result, Err(IndexError::Rescan { .. })),
        "取消后应报告未完成，实际 {result:?}"
    );
    assert_eq!(fixture.snapshot(), before, "取消后旧行应完整保留");
}
