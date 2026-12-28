//! 第七轮回归：维护子树清理的事务内复核，以及全量扫描期间维护入口返回 `Scanning`。
//!
//! 覆盖：
//! - `run_maintenance(RescanTree)` 清理时不会误删同前缀兄弟目录/文件，真正失效的孤儿行仍被删；
//! - 配置根不是盘符根时，`run_maintenance(RescanTree(根))` 与独立 `rescan_tree` 行为一致；
//! - 全量扫描被钩子卡住时，`run_maintenance` / `rescan_dir` / `rescan_tree` 都返回
//!   `IndexError::Scanning` 且库不变；放行后扫描完成，再调返回 `Ok` 且行等于磁盘；
//! - 准备阶段之后才启动并完成新的全量扫描时，写库前的复查返回 `Scanning`。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use oml::indexer::{ENUM_HOOK, FileIndex, INDEX_FILENAME, IndexError, IndexTestHook, MaintOp};
use rusqlite::{Connection, OptionalExtension, params};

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
            "oml-rust-test-maint-{}-{tag}-{sequence}",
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

fn open_index(data_dir: &Path, root: &Path) -> FileIndex {
    let roots = vec![path_string(root)];
    FileIndex::open(data_dir, Some(&roots), &[], &[]).expect("打开索引")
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

/// 取目录行的 id；不存在时以 `PENDING_MTIME` 占位建一行（测试直接改库用）。
fn dir_id_for_test(conn: &Connection, path: &str) -> i64 {
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM dirs WHERE path = ?1",
            params![path],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .expect("查询目录行")
    {
        return id;
    }
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path).to_string();
    conn.execute(
        "INSERT INTO dirs (path, parent_id, name, mtime) VALUES (?1, NULL, ?2, -1)",
        params![path, name],
    )
    .expect("插入目录行");
    conn.last_insert_rowid()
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

/// 测试直接改库后把 meta 计数同步为当前真实行数（v3 计数持久化在 meta，open 不再 COUNT(*)）。
fn sync_counts_meta_for_test(conn: &Connection) {
    let entries: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("统计条目");
    let dirs: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END),0) FROM entries",
            [],
            |row| row.get(0),
        )
        .expect("统计目录");
    for (key, value) in [
        ("count_entries", entries),
        ("count_dirs", dirs),
        ("count_files", entries - dirs),
    ] {
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value.to_string()],
        )
        .expect("同步计数 meta");
    }
}

fn path_set(paths: &[String]) -> HashSet<String> {
    paths.iter().cloned().collect()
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
fn maintenance_tree_rescan_keeps_nested_prefix_siblings_and_counts() {
    let _lock = lock_tests();
    let temp = TempDir::new("prefix-siblings");
    let root = temp.path.join("r");
    let a = root.join("a");
    let foo = a.join("foo");
    let data_dir = temp.path.join("data");
    write_file(&foo.join("inside.txt"));
    write_file(&a.join("foo.txt"));
    write_file(&a.join("foo-bar").join("deep.txt"));
    write_file(&a.join("fobar").join("nested.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before_paths = snapshot_paths(&conn);
    let before_totals = db_totals(&conn);
    let before_stats = index.stats();
    assert!(before_paths.contains(&path_string(&a.join("foo.txt"))));
    assert!(before_paths.contains(&path_string(&a.join("foo-bar").join("deep.txt"))));
    assert!(before_paths.contains(&path_string(&a.join("fobar").join("nested.txt"))));
    assert_stats_match_db(&index, &conn);

    let foo_string = path_string(&foo);
    let outcome = index
        .run_maintenance(&[MaintOp::RescanTree(foo_string.clone())])
        .expect("维护重扫子树应成功");
    assert_eq!(outcome.done, vec![foo_string]);
    assert!(outcome.failed.is_empty());
    assert!(outcome.deferred.is_empty());

    let after_paths = snapshot_paths(&conn);
    assert_eq!(after_paths, before_paths, "同前缀兄弟行必须保持不变");
    assert_eq!(
        db_totals(&conn),
        before_totals,
        "同前缀兄弟的计数必须保持不变"
    );
    let after_stats = index.stats();
    assert_eq!(
        (after_stats.entries, after_stats.dirs, after_stats.files),
        (before_stats.entries, before_stats.dirs, before_stats.files)
    );
    assert_stats_match_db(&index, &conn);
}

type ExtraSiblingOutcome = ((bool, bool), HashSet<String>, (i64, i64), (i64, i64, i64));

/// 构造 `<临时目录>\r` 为配置根、库里另有一条 `<临时目录>\r.txt` 旧行的场景，
/// 按指定入口执行一次子树重扫，返回归一化后的行集合与计数。
fn extra_sibling_outcome(tag: &str, use_maintenance: bool) -> ExtraSiblingOutcome {
    let temp = TempDir::new(tag);
    let root = temp.path.join("r");
    let data_dir = temp.path.join("data");
    write_file(&root.join("inside.txt"));
    let index = open_index(&data_dir, &root);
    scan(&index);
    drop(index);

    let extra = temp.path.join("r.txt");
    {
        let conn = db_connection(&data_dir);
        let parent_id = dir_id_for_test(&conn, &path_string(&temp.path));
        conn.execute(
            "INSERT INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
             VALUES (?1, 'r.txt', 0, 'r', 'r.txt', 1)",
            params![parent_id],
        )
        .expect("插入同前缀兄弟旧行");
        sync_counts_meta_for_test(&conn);
    }

    let index = open_index(&data_dir, &root);
    let conn = db_connection(&data_dir);
    let before_extra = snapshot_paths(&conn).contains(&path_string(&extra));
    assert_stats_match_db(&index, &conn);
    let root_string = path_string(&root);
    if use_maintenance {
        let outcome = index
            .run_maintenance(&[MaintOp::RescanTree(root_string)])
            .expect("维护重扫配置根应成功");
        assert_eq!(outcome.done.len(), 1);
        assert!(outcome.failed.is_empty());
        assert!(outcome.deferred.is_empty());
    } else {
        index.rescan_tree(&root_string).expect("rescan_tree 应成功");
    }
    let conn = db_connection(&data_dir);
    let paths = snapshot_paths(&conn);
    let after_extra = paths.contains(&path_string(&extra));
    let totals = db_totals(&conn);
    let stats = index.stats();
    assert_stats_match_db(&index, &conn);

    let prefix = path_string(&temp.path);
    let normalized: HashSet<String> = paths
        .into_iter()
        .map(|path| {
            path.strip_prefix(&prefix)
                .map(str::to_string)
                .unwrap_or(path)
        })
        .collect();
    (
        (before_extra, after_extra),
        normalized,
        totals,
        (stats.entries, stats.dirs, stats.files),
    )
}

#[test]
fn maintenance_tree_matches_rescan_tree_for_configured_root_sibling_row() {
    let _lock = lock_tests();
    let maintenance = extra_sibling_outcome("root-sibling-maint", true);
    let direct = extra_sibling_outcome("root-sibling-direct", false);
    assert!(maintenance.0.0 && direct.0.0, "构造的兄弟旧行应存在于库中");
    assert_eq!(
        maintenance.0.1, direct.0.1,
        "两个入口对配置根同前缀兄弟旧行的处理应一致"
    );
    assert_eq!(maintenance.1, direct.1, "两个入口的最终行集合应一致");
    assert_eq!(maintenance.2, direct.2, "两个入口的最终计数应一致");
    assert_eq!(maintenance.3, direct.3, "两个入口的 stats 应一致");
    assert!(
        !maintenance.0.1,
        "两个入口一致的结果：该兄弟旧行不属于任何有效根，应被判定失效并删除"
    );
}

#[test]
fn maintenance_tree_deletes_true_orphan_descendant() {
    let _lock = lock_tests();
    let temp = TempDir::new("true-orphan");
    let root = temp.path.join("r");
    let foo = root.join("a").join("foo");
    let orphan = foo.join("orphan");
    let orphan_file = orphan.join("old.txt");
    let keep = foo.join("keep.txt");
    let data_dir = temp.path.join("data");
    write_file(&keep);

    let index = open_index(&data_dir, &root);
    scan(&index);
    drop(index);
    {
        let conn = db_connection(&data_dir);
        let foo_id = dir_id_for_test(&conn, &path_string(&foo));
        let orphan_id = dir_id_for_test(&conn, &path_string(&orphan));
        conn.execute(
            "UPDATE dirs SET parent_id = ?1 WHERE id = ?2",
            params![foo_id, orphan_id],
        )
        .expect("挂接孤儿目录行");
        conn.execute(
            "INSERT INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
             VALUES (?1, 'orphan', 1, 'o', 'orphan', 1)",
            params![foo_id],
        )
        .expect("插入孤儿目录行");
        conn.execute(
            "INSERT INTO entries (dir_id, name, is_dir, bucket, name_cf, scan_id) \
             VALUES (?1, 'old.txt', 0, 'o', 'old.txt', 1)",
            params![orphan_id],
        )
        .expect("插入孤儿文件行");
        conn.execute(
            "DELETE FROM entries WHERE dir_id = ?1 AND name = 'orphan'",
            params![foo_id],
        )
        .expect("删除孤儿目录行");
        sync_counts_meta_for_test(&conn);
    }

    let index = open_index(&data_dir, &root);
    let conn = db_connection(&data_dir);
    assert!(snapshot_paths(&conn).contains(&path_string(&orphan_file)));
    assert_stats_match_db(&index, &conn);

    let foo_string = path_string(&foo);
    let outcome = index
        .run_maintenance(&[MaintOp::RescanTree(foo_string.clone())])
        .expect("维护重扫子树应成功");
    assert_eq!(outcome.done, vec![foo_string]);

    let paths = snapshot_paths(&conn);
    assert!(
        !paths.contains(&path_string(&orphan_file)),
        "父目录已不存在的孤儿行仍应被清理"
    );
    assert!(paths.contains(&path_string(&keep)));
    // v3：entries 含目录条目（r\a、r\a\foo）与文件 keep.txt；配置根 r 只在 dirs 表。
    assert_eq!(db_totals(&conn), (3, 2));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 2, 1));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn full_scan_in_progress_rejects_maintenance_and_tree_entries() {
    let _lock = lock_tests();
    let temp = TempDir::new("scanning-reject");
    let root = temp.path.join("root");
    let d = root.join("d");
    let data_dir = temp.path.join("data");
    write_file(&root.join("a.txt"));
    write_file(&d.join("old.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = path_set(&[
        path_string(&root.join("a.txt")),
        path_string(&d),
        path_string(&d.join("old.txt")),
    ]);
    assert_eq!(snapshot_paths(&conn), before);
    assert_stats_match_db(&index, &conn);

    fs::remove_file(d.join("old.txt")).unwrap();
    write_file(&d.join("new.txt"));
    write_file(&root.join("new_root.txt"));

    let gate = Arc::new(BlockGate::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_gate = Arc::clone(&gate);
    let hook_calls = Arc::clone(&calls);
    let hook: IndexTestHook = Arc::new(move || {
        let call = hook_calls.fetch_add(1, Ordering::SeqCst);
        // 第 0 次是根目录（已枚举完并进入待写缓冲），第 1 次进入子目录 d 前卡住。
        if call == 1 {
            hook_gate.block();
        }
    });
    let guard = HookGuard::install(&ENUM_HOOK, hook);
    index.start_scan(true, None).expect("启动全量扫描");
    gate.wait_blocked();
    assert!(index.stats().scanning, "全量扫描应处于进行中状态");
    assert_eq!(snapshot_paths(&conn), before, "扫描阻塞期间库应仍是旧快照");

    let root_path = path_string(&root);
    assert!(
        matches!(
            index.run_maintenance(&[MaintOp::RescanDir(root_path.clone())]),
            Err(IndexError::Scanning)
        ),
        "扫描中 run_maintenance 应返回 Scanning"
    );
    assert!(
        matches!(index.rescan_dir(&root_path), Err(IndexError::Scanning)),
        "扫描中 rescan_dir 应返回 Scanning"
    );
    assert!(
        matches!(index.rescan_tree(&root_path), Err(IndexError::Scanning)),
        "扫描中 rescan_tree 应返回 Scanning"
    );
    assert_eq!(snapshot_paths(&conn), before, "被拒绝的维护调用不得写库");
    assert_stats_match_db(&index, &conn);

    gate.release();
    assert!(
        index.wait_idle(Some(Duration::from_secs(10))),
        "全量扫描应在放行后完成"
    );
    drop(guard);
    assert!(!index.stats().scanning);
    let expected = path_set(&[
        path_string(&root.join("a.txt")),
        path_string(&root.join("new_root.txt")),
        path_string(&d),
        path_string(&d.join("new.txt")),
    ]);
    assert_eq!(
        snapshot_paths(&conn),
        expected,
        "放行后全量扫描应写入磁盘当前状态"
    );
    assert_stats_match_db(&index, &conn);

    let outcome = index
        .run_maintenance(&[MaintOp::RescanDir(root_path.clone())])
        .expect("扫描结束后维护重扫应成功");
    assert_eq!(outcome.done, vec![root_path.clone()]);
    assert!(outcome.failed.is_empty());
    assert!(outcome.deferred.is_empty());
    assert_eq!(snapshot_paths(&conn), expected, "重扫后行应等于磁盘");
    assert_stats_match_db(&index, &conn);

    assert!(
        index.rescan_tree(&root_path).is_ok(),
        "扫描结束后 rescan_tree 应成功"
    );
    assert_eq!(
        snapshot_paths(&conn),
        expected,
        "rescan_tree 后行应等于磁盘"
    );
    assert_stats_match_db(&index, &conn);
}

#[test]
fn maintenance_write_after_prepare_returns_scanning_when_new_scan_started() {
    let _lock = lock_tests();
    let temp = TempDir::new("maint-superseded");
    let root = temp.path.join("root");
    let d = root.join("d");
    let data_dir = temp.path.join("data");
    write_file(&d.join("old.txt"));
    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    write_file(&d.join("new.txt"));

    let calls = Arc::new(AtomicUsize::new(0));
    let hook_index = Arc::clone(&index);
    let hook_calls = Arc::clone(&calls);
    let hook: IndexTestHook = Arc::new(move || {
        if hook_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            hook_index
                .start_scan(true, None)
                .expect("在准备阶段启动新的全量扫描");
            assert!(
                hook_index.wait_idle(Some(Duration::from_secs(10))),
                "新全量扫描应在准备阶段内完成"
            );
        }
    });
    let guard = HookGuard::install(&ENUM_HOOK, hook);
    let result = index.run_maintenance(&[MaintOp::RescanDir(path_string(&d))]);
    drop(guard);
    assert!(
        matches!(result, Err(IndexError::Scanning)),
        "准备后扫描代次已变化应返回 Scanning，实际 {result:?}"
    );
    let conn = db_connection(&data_dir);
    let paths = snapshot_paths(&conn);
    assert!(paths.contains(&path_string(&d.join("new.txt"))));
    assert!(paths.contains(&path_string(&d.join("old.txt"))));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn rescan_dir_after_enumeration_returns_scanning_when_new_scan_started() {
    let _lock = lock_tests();
    let temp = TempDir::new("rescan-dir-superseded");
    let root = temp.path.join("root");
    let d = root.join("d");
    let data_dir = temp.path.join("data");
    write_file(&d.join("old.txt"));
    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    write_file(&d.join("new.txt"));

    let calls = Arc::new(AtomicUsize::new(0));
    let hook_index = Arc::clone(&index);
    let hook_calls = Arc::clone(&calls);
    let hook: IndexTestHook = Arc::new(move || {
        if hook_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            hook_index
                .start_scan(true, None)
                .expect("在枚举阶段启动新的全量扫描");
            assert!(
                hook_index.wait_idle(Some(Duration::from_secs(10))),
                "新全量扫描应在枚举阶段内完成"
            );
        }
    });
    let guard = HookGuard::install(&ENUM_HOOK, hook);
    let result = index.rescan_dir(&path_string(&d));
    drop(guard);
    assert!(
        matches!(result, Err(IndexError::Scanning)),
        "枚举后扫描代次已变化应返回 Scanning，实际 {result:?}"
    );
    let conn = db_connection(&data_dir);
    let paths = snapshot_paths(&conn);
    assert!(paths.contains(&path_string(&d.join("new.txt"))));
    assert!(paths.contains(&path_string(&d.join("old.txt"))));
    assert_stats_match_db(&index, &conn);
}
