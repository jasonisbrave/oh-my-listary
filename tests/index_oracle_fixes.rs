//! Oracle 复核五处一致性修正的回归测试。
//!
//! 覆盖：
//! - 旧扫描缓冲（全量 / `rescan_tree`）被新扫描取代后丢弃，不写回旧行、不覆盖新扫描状态；
//! - `rescan_tree` / `rescan_dir` 同代取消时仍提交已枚举完的目录；
//! - 目录差量删除旧目录（或目录变文件）时连同严格后代一起删除；
//! - 配置根命中排除规则后，全量扫描清掉其旧行；
//! - 全量扫描清理在事务内重新核对候选（父链重新变有效 / 候选已消失）并按实际删除数计数；
//! - UNC 根路径归一化（纯函数单测在 `src/indexer.rs::tests`）。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use oml::indexer::{
    CLEANUP_HOOK, ENUM_HOOK, FileIndex, INDEX_FILENAME, IndexError, IndexTestHook, ScanProgress,
    ScanProgressCallback,
};
use rusqlite::{Connection, params};

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-oracle-{}-{tag}-{sequence}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建测试临时目录");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_file(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建父目录");
    }
    fs::write(path, b"x").expect("写临时文件");
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn open_index_with(data_dir: &Path, roots: &[&Path], exclude_paths: &[String]) -> FileIndex {
    let roots: Vec<String> = roots.iter().map(|root| path_string(root)).collect();
    FileIndex::open(data_dir, Some(&roots), &[], exclude_paths).expect("打开索引")
}

fn open_index(data_dir: &Path, root: &Path) -> FileIndex {
    open_index_with(data_dir, &[root], &[])
}

fn scan(index: &FileIndex) {
    index.start_scan(true, None).expect("启动扫描");
    assert!(
        index.wait_idle(Some(Duration::from_secs(20))),
        "扫描未在 20 秒内完成"
    );
}

fn db_connection(data_dir: &Path) -> Connection {
    let conn = Connection::open(data_dir.join(INDEX_FILENAME)).expect("打开索引数据库");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置忙等待");
    conn
}

fn snapshot_paths(conn: &Connection) -> HashSet<String> {
    let mut statement = conn
        .prepare(
            "SELECT CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name \
             ELSE d.path || '\\' || e.name END AS path \
             FROM entries e JOIN dirs d ON d.id = e.dir_id ORDER BY path",
        )
        .expect("准备查询");
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("执行查询")
        .map(|row| row.expect("读取行"))
        .collect()
}

fn db_totals(conn: &Connection) -> (i64, i64) {
    conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END),0) FROM entries",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )
    .expect("统计条目")
}

fn assert_stats_match_db(index: &FileIndex, conn: &Connection) {
    let stats = index.stats();
    let (entries, dirs) = db_totals(conn);
    assert_eq!(stats.entries, entries, "stats.entries 应与数据库一致");
    assert_eq!(stats.dirs, dirs, "stats.dirs 应与数据库一致");
    assert_eq!(stats.files, entries - dirs, "stats.files 应与数据库一致");
}

struct DirLock {
    _file: fs::File,
}

impl DirLock {
    /// 以不共享的读句柄打开目录，使随后 `std::fs::read_dir` 因共享冲突失败。
    fn acquire(path: &Path) -> Self {
        use std::os::windows::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(0x0200_0000)
            .open(path)
            .expect("独占打开目录句柄");
        Self { _file: file }
    }
}

struct HookGuard {
    hook: &'static Mutex<Option<IndexTestHook>>,
}

impl HookGuard {
    fn install(hook: &'static Mutex<Option<IndexTestHook>>, callback: IndexTestHook) -> Self {
        *hook.lock().unwrap_or_else(|error| error.into_inner()) = Some(callback);
        Self { hook }
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        *self.hook.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

#[derive(Default)]
struct BlockGate {
    state: Mutex<(bool, bool)>,
    cond: Condvar,
}

impl BlockGate {
    fn block(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.0 = true;
        self.cond.notify_all();
        while !state.1 {
            state = self
                .cond
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn wait_blocked(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while !state.0 {
            state = self
                .cond
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.1 = true;
        self.cond.notify_all();
    }
}

#[test]
fn superseded_full_scan_buffer_is_discarded_without_touching_new_scan_state() {
    let _lock = lock_tests();
    let temp = TempDir::new("old-scan");
    let root = temp.path.join("root");
    let bad = root.join("bad");
    let data_dir = temp.path.join("data");
    write_file(&root.join("base.txt"));
    write_file(&bad.join("inside.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);

    // 旧扫描：根目录先完成（缓冲里有 old_only.txt），随后 bad 枚举失败（errors=1）并在
    // 进度回调里被卡住，等待新扫描取代它。
    write_file(&root.join("old_only.txt"));
    let bad_lock = DirLock::acquire(&bad);
    let gate = Arc::new(BlockGate::default());
    let callback_gate = Arc::clone(&gate);
    let callback_blocked = Arc::new(AtomicBool::new(false));
    let callback: ScanProgressCallback = Arc::new(move |progress: ScanProgress| {
        if progress.errors >= 1 && !callback_blocked.swap(true, Ordering::SeqCst) {
            callback_gate.block();
        }
    });
    index.start_scan(true, Some(callback)).expect("启动旧扫描");
    gate.wait_blocked();

    fs::remove_file(root.join("old_only.txt")).unwrap();
    drop(bad_lock);
    index.start_scan(true, None).expect("启动新扫描");
    assert!(
        index.wait_idle(Some(Duration::from_secs(10))),
        "新扫描未在 10 秒内完成"
    );

    let conn = db_connection(&data_dir);
    let old_only = path_string(&root.join("old_only.txt"));
    assert!(!snapshot_paths(&conn).contains(&old_only));
    assert_eq!(index.stats().errors, 0, "新扫描 errors 应为 0");

    gate.release();
    for _ in 0..100 {
        assert_eq!(
            index.stats().errors,
            0,
            "旧扫描不得用旧错误数覆盖新扫描状态"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 1, 2));
    let paths = snapshot_paths(&conn);
    assert!(
        !paths.contains(&old_only),
        "旧扫描缓冲不得在新扫描之后写回已删除文件"
    );
    assert_eq!(db_totals(&conn), (3, 1));
    assert_stats_match_db(&index, &conn);
    drop(index);
}

#[test]
fn rescan_tree_same_generation_cancel_still_commits_completed_dirs() {
    let _lock = lock_tests();
    let temp = TempDir::new("tree-cancel");
    let root = temp.path.join("root");
    let tree = root.join("tree");
    let data_dir = temp.path.join("data");
    write_file(&tree.join("a").join("inside.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);

    write_file(&tree.join("top_new.txt"));
    write_file(&tree.join("a").join("new_inside.txt"));
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_index = Arc::clone(&index);
    let hook_calls = Arc::clone(&calls);
    let hook: IndexTestHook = Arc::new(move || {
        if hook_calls.fetch_add(1, Ordering::SeqCst) == 1 {
            hook_index.cancel_scan();
        }
    });
    let guard = HookGuard::install(&ENUM_HOOK, hook);
    let result = index.rescan_tree(&path_string(&tree));
    drop(guard);
    assert!(
        matches!(result, Err(IndexError::Rescan { .. })),
        "同代取消应返回 Rescan 错误"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2, "应在 2 个目录时触发取消");

    let conn = db_connection(&data_dir);
    let paths = snapshot_paths(&conn);
    assert!(
        paths.contains(&path_string(&tree.join("top_new.txt"))),
        "取消前已完成目录（tree）的新增子项应已提交"
    );
    assert!(
        paths.contains(&path_string(&tree.join("a").join("inside.txt"))),
        "未处理目录 a 的旧行应保留"
    );
    assert!(
        !paths.contains(&path_string(&tree.join("a").join("new_inside.txt"))),
        "枚举到一半的目录 a 不应留下半截新行"
    );
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (4, 2, 2));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn rescan_tree_superseded_buffer_is_not_committed_by_new_scan() {
    let _lock = lock_tests();
    let temp = TempDir::new("tree-superseded");
    let root = temp.path.join("root");
    let tree = root.join("tree");
    let data_dir = temp.path.join("data");
    write_file(&tree.join("a").join("inside.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    write_file(&tree.join("ghost.txt"));

    let gate = Arc::new(BlockGate::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_gate = Arc::clone(&gate);
    let hook_calls = Arc::clone(&calls);
    let hook: IndexTestHook = Arc::new(move || {
        let call = hook_calls.fetch_add(1, Ordering::SeqCst);
        // 旧 rescan_tree：第 1 次是 tree 根（缓冲里有 ghost.txt），第 2 次进入 a 之前卡住。
        if call == 1 {
            hook_gate.block();
        }
    });
    let guard = HookGuard::install(&ENUM_HOOK, hook);
    let worker_index = Arc::clone(&index);
    let worker_tree = path_string(&tree);
    let handle = std::thread::spawn(move || worker_index.rescan_tree(&worker_tree));
    gate.wait_blocked();

    fs::remove_file(tree.join("ghost.txt")).unwrap();
    scan(&index);
    let conn = db_connection(&data_dir);
    assert!(
        !snapshot_paths(&conn).contains(&path_string(&tree.join("ghost.txt"))),
        "新扫描不应包含已删除的 ghost.txt"
    );

    gate.release();
    let result = handle.join().expect("rescan_tree 线程结束");
    drop(guard);
    assert!(
        matches!(result, Err(IndexError::Scanning)),
        "被新扫描取代的 rescan_tree 应返回 Scanning 错误，实际 {result:?}"
    );
    let paths = snapshot_paths(&conn);
    assert!(
        !paths.contains(&path_string(&tree.join("ghost.txt"))),
        "旧 rescan_tree 缓冲不得在新扫描之后写回 ghost.txt"
    );
    assert_eq!(db_totals(&conn), (3, 2));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 2, 1));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn rescan_tree_cancel_removes_descendants_of_deleted_directories() {
    let _lock = lock_tests();
    let temp = TempDir::new("tree-descendants");
    let root = temp.path.join("root");
    let tree = root.join("tree");
    let data_dir = temp.path.join("data");
    write_file(&tree.join("gone").join("deep").join("leaf.txt"));
    write_file(&tree.join("stay").join("keep.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    fs::remove_dir_all(tree.join("gone")).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let hook_index = Arc::clone(&index);
    let hook_calls = Arc::clone(&calls);
    let hook: IndexTestHook = Arc::new(move || {
        if hook_calls.fetch_add(1, Ordering::SeqCst) == 1 {
            hook_index.cancel_scan();
        }
    });
    let guard = HookGuard::install(&ENUM_HOOK, hook);
    let result = index.rescan_tree(&path_string(&tree));
    drop(guard);
    assert!(
        matches!(result, Err(IndexError::Rescan { .. })),
        "同代取消应返回 Rescan 错误"
    );

    let conn = db_connection(&data_dir);
    let paths = snapshot_paths(&conn);
    let gone_prefix = format!("{}\\", path_string(&tree.join("gone")));
    assert!(
        paths.iter().all(|path| !path.starts_with(&gone_prefix)),
        "已删除目录及其严格后代行都应被清掉，剩余：{paths:?}"
    );
    assert!(paths.contains(&path_string(&tree.join("stay").join("keep.txt"))));
    assert_eq!(db_totals(&conn), (3, 2));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 2, 1));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn rescan_dir_directory_becoming_file_removes_old_descendants() {
    let _lock = lock_tests();
    let temp = TempDir::new("flip-descendants");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    write_file(&root.join("flip").join("child.txt"));
    write_file(&root.join("other.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    fs::remove_dir_all(root.join("flip")).unwrap();
    write_file(&root.join("flip"));
    index.rescan_dir(&path_string(&root)).expect("重扫根目录");

    let conn = db_connection(&data_dir);
    let paths = snapshot_paths(&conn);
    assert!(paths.contains(&path_string(&root.join("other.txt"))));
    assert!(paths.contains(&path_string(&root.join("flip"))));
    assert!(
        !paths.contains(&path_string(&root.join("flip").join("child.txt"))),
        "目录变成文件后旧后代行应一并删除"
    );
    let is_dir: i64 = conn
        .query_row(
            "SELECT e.is_dir FROM entries e JOIN dirs d ON d.id = e.dir_id \
             WHERE CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name \
             ELSE d.path || '\\' || e.name END = ?1",
            params![path_string(&root.join("flip"))],
            |row| row.get(0),
        )
        .expect("读取 flip 行");
    assert_eq!(is_dir, 0);
    assert_eq!(db_totals(&conn), (2, 0));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (2, 0, 2));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn full_scan_clears_rows_of_configured_root_added_to_excluded_paths() {
    let _lock = lock_tests();
    let temp = TempDir::new("excluded-root");
    let root_a = temp.path.join("a");
    let root_b = temp.path.join("b");
    let data_dir = temp.path.join("data");
    write_file(&root_a.join("x.txt"));
    write_file(&root_a.join("sub").join("y.txt"));
    write_file(&root_b.join("z.txt"));

    let index = open_index_with(&data_dir, &[&root_a, &root_b], &[]);
    scan(&index);
    let conn = db_connection(&data_dir);
    assert_eq!(db_totals(&conn), (4, 1));
    drop(index);

    let index = open_index_with(&data_dir, &[&root_a, &root_b], &[path_string(&root_a)]);
    scan(&index);
    let paths = snapshot_paths(&conn);
    let a_prefix = format!("{}\\", path_string(&root_a));
    assert!(
        paths.iter().all(|path| !path.starts_with(&a_prefix)),
        "被排除的配置根下的旧行应全部清掉，剩余：{paths:?}"
    );
    assert!(paths.contains(&path_string(&root_b.join("z.txt"))));
    assert_eq!(db_totals(&conn), (1, 0));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (1, 0, 1));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn full_scan_cleanup_rechecks_candidates_inside_transaction() {
    let _lock = lock_tests();
    let temp = TempDir::new("cleanup-recheck");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    write_file(&root.join("keep.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    drop(index);

    // 直接构造两条父目录不存在的孤儿候选行，再重新打开让计数与数据库同步。
    let p_parent = path_string(&root.join("p"));
    let p_child = path_string(&root.join("p").join("child.txt"));
    let q_parent = path_string(&root.join("q"));
    let q_child = path_string(&root.join("q").join("child.txt"));
    {
        let conn = db_connection(&data_dir);
        let _root_id: i64 = conn
            .query_row(
                "SELECT id FROM dirs WHERE path = ?1 COLLATE NOCASE",
                params![path_string(&root)],
                |row| row.get(0),
            )
            .expect("读取根目录行");
        for parent in [&p_parent, &q_parent] {
            let name = parent
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(parent)
                .to_string();
            conn.execute(
                "INSERT INTO dirs (path, parent_id, name, mtime) VALUES (?1, NULL, ?2, -1)",
                params![parent, name],
            )
            .expect("插入孤儿目录行");
            let parent_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
                 VALUES (?1, 'child.txt', 0, 'c', 'child.txt', 0)",
                params![parent_id],
            )
            .expect("插入孤儿候选行");
        }
    }

    let index = Arc::new(open_index(&data_dir, &root));
    let fired = Arc::new(AtomicBool::new(false));
    let hook_fired = Arc::clone(&fired);
    let hook_index = Arc::clone(&index);
    let hook_data_dir = data_dir.clone();
    let hook_root = root.clone();
    let hook_p = root.join("p");
    let hook_q_child = root.join("q").join("child.txt");
    let hook: IndexTestHook = Arc::new(move || {
        hook_fired.store(true, Ordering::SeqCst);
        // 全量扫描进行中维护入口（rescan_dir 等）会被拒绝（返回 Scanning），因此这里
        // 用独立连接直接把 p 目录行写进库，让 p\child.txt 的父链在复核时重新变有效；
        // 同时通过公开 API remove_subtree 删掉另一个候选 q\child.txt。
        let conn = Connection::open(hook_data_dir.join(INDEX_FILENAME)).expect("钩子里打开库");
        let root_id: i64 = conn
            .query_row(
                "SELECT id FROM dirs WHERE path = ?1 COLLATE NOCASE",
                params![path_string(&hook_root)],
                |row| row.get(0),
            )
            .expect("钩子里读取根目录行");
        conn.execute(
            "UPDATE dirs SET parent_id = ?1 WHERE path = ?2 COLLATE NOCASE",
            params![root_id, path_string(&hook_p)],
        )
        .expect("钩子里重建 p 父链");
        conn.execute(
            "INSERT INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
             VALUES (?1, 'p', 1, 'p', 'p', 0)",
            params![root_id],
        )
        .expect("钩子里重建 p 条目行");
        hook_index
            .remove_subtree(&path_string(&hook_q_child))
            .expect("钩子里删除 q 候选");
    });
    let guard = HookGuard::install(&CLEANUP_HOOK, hook);
    scan(&index);
    drop(guard);
    assert!(
        fired.load(Ordering::SeqCst),
        "全量扫描收尾应调用 CLEANUP_HOOK"
    );

    let conn = db_connection(&data_dir);
    let paths = snapshot_paths(&conn);
    assert!(paths.contains(&path_string(&root.join("keep.txt"))));
    assert!(paths.contains(&p_parent));
    assert!(paths.contains(&p_child), "父链重新变有效的候选不应被清理");
    assert!(
        !paths.contains(&q_child),
        "已通过公开 API 删除的候选不应复活"
    );
    assert_eq!(db_totals(&conn), (3, 1));
    // v3 计数持久化在 meta、按增量维护；钩子里的直接写库绕过了 FileIndex 的增量计数，
    // 重开只读取 meta 不再 `COUNT(*)`，因此这里只核对数据库内容。
    drop(index);
    let reopened = open_index(&data_dir, &root);
    let stats = reopened.stats();
    assert_eq!(stats.files + stats.dirs, stats.entries);
}
