//! 全量扫描 / 子树重扫按组提交测试。
//!
//! 重点验证：
//! - 空索引全量扫描 600 个目录时，WAL 追加 < 2 MB；
//! - 无变化再扫一次只产生 meta 写入，目录行零写入；
//! - 扫描中取消保留已枚举完目录的差量，不留下枚举一半的目录；
//! - `rescan_tree` 在空索引上按组提交；
//! - 遇到读不了的目录时 `stats()` 仍与数据库行数一致。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oml::indexer::{ENUM_HOOK, FileIndex, INDEX_FILENAME, IndexTestHook};
use rusqlite::Connection;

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
        let path =
            std::env::temp_dir().join(format!("og{}{}{}", std::process::id(), sequence, tag));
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
        index.wait_idle(Some(Duration::from_secs(30))),
        "扫描未在 30 秒内完成"
    );
}

fn db_connection(data_dir: &Path) -> Connection {
    let conn = Connection::open(data_dir.join(INDEX_FILENAME)).expect("打开索引数据库");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置忙等待");
    conn
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn wal_path(data_dir: &Path) -> PathBuf {
    with_suffix(&data_dir.join(INDEX_FILENAME), "-wal")
}

fn truncate_wal(data_dir: &Path) {
    let conn = db_connection(data_dir);
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .expect("截断 WAL 前 checkpoint");
    assert_eq!(
        busy, 0,
        "热身结束后 checkpoint 不应被占用：busy={busy} log={log} checkpointed={checkpointed}"
    );
}

/// 打开一个只读快照连接，阻止后续提交复用 / 重置 WAL，便于按文件长度测追加量。
fn hold_read_snapshot(data_dir: &Path) -> Connection {
    let reader = db_connection(data_dir);
    reader.execute_batch("BEGIN").expect("开始只读事务");
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("建立只读快照");
    reader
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

fn build_wide_tree(root: &Path) {
    for directory in 0..600 {
        for file in 0..5 {
            write_file(&root.join(format!("d{directory}")).join(format!("f{file}")));
        }
    }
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

struct EnumHookGuard;

impl EnumHookGuard {
    fn install(hook: IndexTestHook) -> Self {
        *ENUM_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
        Self
    }
}

impl Drop for EnumHookGuard {
    fn drop(&mut self) {
        *ENUM_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

#[test]
fn full_scan_empty_index_groups_commits_under_2mb() {
    let _lock = lock_tests();
    let temp = TempDir::new("a");
    let root = temp.path.join("r");
    let data_dir = temp.path.join("data");
    build_wide_tree(&root);

    let index = open_index(&data_dir, &root);
    truncate_wal(&data_dir);
    let reader = hold_read_snapshot(&data_dir);
    let wal = wal_path(&data_dir);
    let before = file_size(&wal);
    scan(&index);
    let after = file_size(&wal);
    drop(reader);

    let delta = after.saturating_sub(before);
    assert!(
        delta < 2 * 1024 * 1024,
        "空索引全量扫描 600 个目录（3600 行）WAL 追加应 < 2 MB，实际 {delta} 字节"
    );
    let conn = db_connection(&data_dir);
    assert_eq!(db_totals(&conn), (3600, 600));
    assert_stats_match_db(&index, &conn);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3600, 600, 3000));
    assert_eq!(stats.errors, 0);
}

#[test]
fn full_scan_unchanged_second_scan_writes_no_directory_rows() {
    let _lock = lock_tests();
    let temp = TempDir::new("b");
    let root = temp.path.join("r");
    let data_dir = temp.path.join("data");
    build_wide_tree(&root);

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before_rows = snapshot_rows(&conn);

    truncate_wal(&data_dir);
    let reader = hold_read_snapshot(&data_dir);
    let wal = wal_path(&data_dir);
    let before = file_size(&wal);
    let changes_before = index.total_changes();
    scan(&index);
    let after = file_size(&wal);
    let changes = index.total_changes() - changes_before;
    drop(reader);

    let delta = after.saturating_sub(before);
    assert_eq!(
        snapshot_rows(&conn),
        before_rows,
        "无变化再扫一次不应改动任何目录行（包括 rowid）"
    );
    assert!(
        changes <= 4,
        "无变化全量扫描只允许 meta 写入（≤4 行改动），实际 {changes}"
    );
    assert!(
        delta <= 64 * 1024,
        "无变化全量扫描不应追加目录行页（只允许 meta 页），WAL 增量 {delta} 字节"
    );
    assert_stats_match_db(&index, &conn);
}

fn snapshot_rows(conn: &Connection) -> HashMap<String, (i64, i64, i64)> {
    let mut statement = conn
        .prepare(
            "SELECT e.rowid, \
             CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name ELSE d.path || '\\' || e.name END AS path, \
             e.is_dir, e.scan_id \
             FROM entries e JOIN dirs d ON d.id = e.dir_id ORDER BY path",
        )
        .expect("准备查询");
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                (
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ),
            ))
        })
        .expect("执行查询")
        .map(|row| row.expect("读取行"))
        .collect()
}

#[test]
fn full_scan_cancel_via_enum_hook_keeps_completed_dirs_without_half_dir() {
    let _lock = lock_tests();
    let temp = TempDir::new("c");
    let root = temp.path.join("r");
    let data_dir = temp.path.join("data");
    write_file(&root.join("root-file.txt"));
    write_file(&root.join("sub").join("inside.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    let hook_index = Arc::clone(&index);
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: IndexTestHook = Arc::new(move || {
        // 第 1 次是根目录，第 2 次进入 sub 之前取消：根已完成，sub 枚举到一半。
        if calls.fetch_add(1, Ordering::SeqCst) == 1 {
            hook_index.cancel_scan();
        }
    });
    let guard = EnumHookGuard::install(hook);
    index.start_scan(true, None).expect("启动扫描");
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    drop(guard);

    let conn = db_connection(&data_dir);
    let paths: std::collections::HashSet<String> = snapshot_rows(&conn).into_keys().collect();
    assert!(
        paths.contains(&path_string(&root.join("root-file.txt"))),
        "取消前已枚举完的根目录子项应已提交"
    );
    assert!(
        paths.contains(&path_string(&root.join("sub"))),
        "根目录枚举出的 sub 行应已提交"
    );
    assert!(
        !paths.contains(&path_string(&root.join("sub").join("inside.txt"))),
        "取消时枚举到一半的 sub 目录不应留下半截子项"
    );
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (2, 1, 1));
    assert_stats_match_db(&index, &conn);

    // 取消后正常重扫能补齐剩余目录。
    scan(&index);
    let paths: std::collections::HashSet<String> = snapshot_rows(&conn).into_keys().collect();
    assert!(paths.contains(&path_string(&root.join("sub").join("inside.txt"))));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 1, 2));
    assert_stats_match_db(&index, &conn);
}

#[test]
fn rescan_tree_empty_index_groups_commits_under_2mb() {
    let _lock = lock_tests();
    let temp = TempDir::new("d");
    let root = temp.path.join("r");
    let tree = root.join("tree");
    let data_dir = temp.path.join("data");
    build_wide_tree(&tree);

    let index = open_index(&data_dir, &root);
    truncate_wal(&data_dir);
    let reader = hold_read_snapshot(&data_dir);
    let wal = wal_path(&data_dir);
    let before = file_size(&wal);
    let inserted = index.rescan_tree(&path_string(&tree)).expect("重扫子树");
    let after = file_size(&wal);
    drop(reader);

    let delta = after.saturating_sub(before);
    assert!(
        delta < 2 * 1024 * 1024,
        "空索引 rescan_tree 600 个目录（含根行 3601 行）WAL 追加应 < 2 MB，实际 {delta} 字节"
    );
    assert_eq!(inserted, 3601);
    let conn = db_connection(&data_dir);
    assert_eq!(db_totals(&conn), (3601, 601));
    assert_stats_match_db(&index, &conn);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3601, 601, 3000));
}

#[test]
fn full_scan_with_unreadable_directory_keeps_stats_consistent() {
    let _lock = lock_tests();
    let temp = TempDir::new("e");
    let root = temp.path.join("r");
    let data_dir = temp.path.join("data");
    let bad = root.join("bad");
    write_file(&root.join("good.txt"));
    write_file(&bad.join("old.txt"));
    write_file(&bad.join("deep").join("old2.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    assert_stats_match_db(&index, &conn);

    write_file(&root.join("new.txt"));
    {
        let _bad_lock = DirLock::acquire(&bad);
        scan(&index);
        assert_stats_match_db(&index, &conn);
        let stats = index.stats();
        assert_eq!(stats.last_scan_errors, 1);
        assert_eq!((stats.entries, stats.dirs, stats.files), (6, 2, 4));
    }

    // 失败解除后再扫，旧行保留且新增可见，stats 继续与数据库一致。
    scan(&index);
    assert_stats_match_db(&index, &conn);
    let stats = index.stats();
    assert_eq!(stats.last_scan_errors, 0);
    assert_eq!((stats.entries, stats.dirs, stats.files), (6, 2, 4));

    // 删除读不了的子树后成功全量扫描，行被清掉且 stats 仍一致。
    fs::remove_dir_all(&bad).unwrap();
    scan(&index);
    assert_stats_match_db(&index, &conn);
    assert_eq!(db_totals(&conn), (2, 0));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (2, 0, 2));
}
