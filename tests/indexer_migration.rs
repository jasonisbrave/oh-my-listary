//! schema v2→v3 迁移的原子性、VACUUM 补偿与磁盘空间预检回归测试。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use oml::indexer::{FileIndex, INDEX_FILENAME, IndexError, MigrationConnHook, MigrationTestHooks};
use rusqlite::{Connection, params};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-migration-{}-{tag}-{sequence}",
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

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn write_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建父目录");
    }
    fs::write(path, content).expect("写入临时文件");
}

fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join(INDEX_FILENAME)
}

/// 构造一个 user_version=2 的旧库；`free_pages` 为真时写入大量行再删掉，制造空闲页。
fn create_v2_db(data_dir: &Path, free_pages: bool) {
    fs::create_dir_all(data_dir).expect("创建数据目录");
    let conn = Connection::open(db_path(data_dir)).expect("创建旧库");
    conn.execute_batch(
        "PRAGMA journal_mode=DELETE; \
         CREATE TABLE entries (id INTEGER PRIMARY KEY, path TEXT NOT NULL, parent TEXT NOT NULL, \
             name TEXT NOT NULL, name_cf TEXT NOT NULL, is_dir INTEGER NOT NULL, \
             bucket TEXT NOT NULL, scan_id INTEGER NOT NULL DEFAULT 0); \
         CREATE TABLE dirs (id INTEGER PRIMARY KEY, path TEXT NOT NULL); \
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL); \
         INSERT INTO dirs (path) VALUES ('C:\\\\old'), ('C:\\\\old\\\\sub'); \
         INSERT INTO meta (key, value) VALUES ('scan_id', '7'); \
         INSERT INTO entries (path, parent, name, name_cf, is_dir, bucket) \
             VALUES ('C:\\\\old\\\\a.txt', 'C:\\\\old', 'a.txt', 'a.txt', 0, 'a'); \
         INSERT INTO entries (path, parent, name, name_cf, is_dir, bucket) \
             VALUES ('C:\\\\old\\\\b.txt', 'C:\\\\old', 'b.txt', 'b.txt', 0, 'b'); \
         PRAGMA user_version=2;",
    )
    .expect("建立 v2 表");
    if free_pages {
        let filler = "x".repeat(1024);
        let tx = conn.unchecked_transaction().expect("开启事务");
        for i in 0..3000 {
            tx.execute(
                "INSERT INTO entries (path, parent, name, name_cf, is_dir, bucket) \
                 VALUES (?1, 'C:\\\\old', ?2, ?2, 0, 'x')",
                params![
                    format!("C:\\\\old\\\\{i}_{filler}"),
                    format!("{i}_{filler}")
                ],
            )
            .expect("写入填充行");
        }
        tx.commit().expect("提交填充行");
        conn.execute(
            "DELETE FROM entries WHERE name != 'a.txt' AND name != 'b.txt'",
            [],
        )
        .expect("删除填充行制造空闲页");
    }
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    conn.prepare(&format!("PRAGMA table_info({table})"))
        .expect("准备列信息查询")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("执行列信息查询")
        .map(|row| row.expect("读取列名"))
        .collect()
}

fn row_count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .expect("统计行数")
}

fn user_version(conn: &Connection) -> i64 {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("读取 user_version")
}

fn meta_value(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
        row.get::<_, String>(0)
    })
    .ok()
}

fn open_with_hooks(
    data_dir: &Path,
    root: &Path,
    hooks: MigrationTestHooks,
) -> Result<FileIndex, IndexError> {
    let roots = vec![path_string(root)];
    FileIndex::open_with_test_hooks(data_dir, Some(&roots), &[], &[], hooks)
}

fn scan_full(index: &FileIndex) {
    index.start_scan(true, None).expect("启动全量扫描");
    assert!(
        index.wait_idle(Some(Duration::from_secs(20))),
        "全量扫描未在 20 秒内结束"
    );
}

#[test]
fn migration_failure_before_commit_rolls_back_and_retries() {
    let temp = TempDir::new("before-commit");
    let data_dir = temp.path.join("indexdata");
    let root = temp.path.join("root");
    create_v2_db(&data_dir, false);

    let fail: MigrationConnHook = Arc::new(|_conn| Err("注入提交前失败".to_string()));
    let error = open_with_hooks(
        &data_dir,
        &root,
        MigrationTestHooks {
            before_commit: Some(fail),
            ..MigrationTestHooks::default()
        },
    )
    .err()
    .expect("提交前注入失败应返回错误");
    assert!(
        error.to_string().contains("迁移提交前失败"),
        "错误信息应包含注入原因：{error}"
    );

    let conn = Connection::open(db_path(&data_dir)).expect("重开旧库检查");
    assert_eq!(user_version(&conn), 2, "失败后应仍是 v2");
    assert_eq!(row_count(&conn, "entries"), 2, "旧 entries 行数应不变");
    assert_eq!(row_count(&conn, "dirs"), 2, "旧 dirs 行数应不变");
    assert_eq!(row_count(&conn, "meta"), 1, "旧 meta 行数应不变");
    assert!(
        table_columns(&conn, "entries").contains(&"path".to_string()),
        "旧 entries 表结构应保留"
    );
    drop(conn);

    let index = open_with_hooks(&data_dir, &root, MigrationTestHooks::default())
        .expect("再次打开应迁移成功");
    drop(index);
    let conn = Connection::open(db_path(&data_dir)).expect("打开迁移后的库");
    assert_eq!(user_version(&conn), 3);
    let columns = table_columns(&conn, "entries");
    assert!(columns.contains(&"dir_id".to_string()));
    assert!(!columns.contains(&"path".to_string()));
    assert_eq!(meta_value(&conn, "vacuum_pending"), None);
}

#[test]
fn vacuum_failure_keeps_pending_and_retries_next_open() {
    let temp = TempDir::new("vacuum-fail");
    let data_dir = temp.path.join("indexdata");
    let root = temp.path.join("root");
    write_file(&root.join("a.txt"), b"hello");
    create_v2_db(&data_dir, true);
    let size_before = fs::metadata(db_path(&data_dir))
        .expect("读取迁移前文件大小")
        .len();

    let fail: MigrationConnHook = Arc::new(|_conn| Err("注入 VACUUM 失败".to_string()));
    let index = open_with_hooks(
        &data_dir,
        &root,
        MigrationTestHooks {
            vacuum: Some(fail),
            ..MigrationTestHooks::default()
        },
    )
    .expect("VACUUM 失败不应阻止打开");
    {
        let conn = Connection::open(db_path(&data_dir)).expect("检查迁移后的库");
        conn.busy_timeout(Duration::from_secs(5)).expect("设置等待");
        assert_eq!(user_version(&conn), 3);
        assert_eq!(meta_value(&conn, "vacuum_pending").as_deref(), Some("1"));
    }
    // v3 结构可用：能写入扫描结果并正常搜索。
    scan_full(&index);
    let hits = index.search(&["a.txt".to_string()], 10);
    assert!(
        hits.iter().any(|hit| hit.name == "a.txt"),
        "VACUUM 失败后仍应能搜索"
    );
    drop(index);
    let size_after_failed_vacuum = fs::metadata(db_path(&data_dir))
        .expect("读取失败后文件大小")
        .len();
    assert!(
        size_after_failed_vacuum >= size_before / 2,
        "VACUUM 失败时文件应仍保留空闲页：前 {size_before} 后 {size_after_failed_vacuum}"
    );

    let index = open_with_hooks(&data_dir, &root, MigrationTestHooks::default())
        .expect("下次打开应重试 VACUUM 并成功");
    drop(index);
    let conn = Connection::open(db_path(&data_dir)).expect("检查重试后的库");
    assert_eq!(user_version(&conn), 3);
    assert_eq!(
        meta_value(&conn, "vacuum_pending"),
        None,
        "成功后应清除标记"
    );
    drop(conn);
    let size_after_retry = fs::metadata(db_path(&data_dir))
        .expect("读取重试后文件大小")
        .len();
    assert!(
        size_after_retry < size_before / 2,
        "重试 VACUUM 后文件应明显缩小：前 {size_before} 后 {size_after_retry}"
    );
}

#[test]
fn migration_space_precheck_fails_without_touching_db() {
    let temp = TempDir::new("space");
    let data_dir = temp.path.join("indexdata");
    let root = temp.path.join("root");
    create_v2_db(&data_dir, false);
    let before = fs::read(db_path(&data_dir)).expect("读取迁移前文件");

    let error = open_with_hooks(
        &data_dir,
        &root,
        MigrationTestHooks {
            available_bytes: Some(0),
            ..MigrationTestHooks::default()
        },
    )
    .err()
    .expect("空间不足应返回打开错误");
    let message = error.to_string();
    assert!(
        matches!(error, IndexError::Open(_)),
        "应为打开失败：{error}"
    );
    assert!(
        message.contains("磁盘空间不足，无法升级索引库"),
        "错误信息应明确提示空间不足：{message}"
    );
    assert!(
        message.contains("需要") && message.contains("可用"),
        "错误信息应包含所需/可用数字：{message}"
    );

    let after = fs::read(db_path(&data_dir)).expect("读取迁移后文件");
    assert_eq!(before, after, "预检失败时 v2 文件字节不应变化");
    let conn = Connection::open(db_path(&data_dir)).expect("打开旧库检查");
    assert_eq!(user_version(&conn), 2);
    assert_eq!(row_count(&conn, "entries"), 2);
    assert_eq!(row_count(&conn, "dirs"), 2);
    assert_eq!(row_count(&conn, "meta"), 1);
}

#[test]
fn migration_v2_to_v3_vacuums_and_shrinks() {
    let temp = TempDir::new("shrink");
    let data_dir = temp.path.join("indexdata");
    let root = temp.path.join("root");
    create_v2_db(&data_dir, true);
    let size_before = fs::metadata(db_path(&data_dir))
        .expect("读取迁移前文件大小")
        .len();

    let index =
        open_with_hooks(&data_dir, &root, MigrationTestHooks::default()).expect("正常迁移应成功");
    drop(index);
    let conn = Connection::open(db_path(&data_dir)).expect("检查迁移结果");
    assert_eq!(user_version(&conn), 3);
    assert_eq!(meta_value(&conn, "vacuum_pending"), None);
    drop(conn);
    let size_after = fs::metadata(db_path(&data_dir))
        .expect("读取迁移后文件大小")
        .len();
    assert!(
        size_after < size_before / 2,
        "迁移后 VACUUM 应回收空闲页：前 {size_before} 后 {size_after}"
    );
}

#[test]
fn full_scan_reconciles_corrupted_counts() {
    let temp = TempDir::new("counts");
    let data_dir = temp.path.join("indexdata");
    let root = temp.path.join("root");
    write_file(&root.join("a.txt"), b"a");
    write_file(&root.join("sub").join("b.txt"), b"b");
    let roots = vec![path_string(&root)];

    let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("打开索引");
    scan_full(&index);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 1, 2));
    drop(index);

    {
        let conn = Connection::open(db_path(&data_dir)).expect("打开库改计数");
        conn.execute("UPDATE meta SET value='999' WHERE key='count_entries'", [])
            .expect("改 entries 计数");
        conn.execute("UPDATE meta SET value='888' WHERE key='count_dirs'", [])
            .expect("改 dirs 计数");
        conn.execute("UPDATE meta SET value='777' WHERE key='count_files'", [])
            .expect("改 files 计数");
    }

    let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("重开索引");
    let before_scan = index.stats();
    assert_eq!(
        (before_scan.entries, before_scan.dirs, before_scan.files),
        (999, 888, 777),
        "仅打开时不应 COUNT 核对"
    );
    // 维护路径不核对计数。
    write_file(&root.join("c.txt"), b"c");
    index.rescan_dir(&path_string(&root)).expect("维护重扫目录");
    let after_maint = index.stats();
    assert_ne!(
        (after_maint.entries, after_maint.dirs, after_maint.files),
        (4, 1, 3),
        "维护路径不应执行全量计数对账"
    );

    scan_full(&index);
    let after_scan = index.stats();
    assert_eq!(
        (after_scan.entries, after_scan.dirs, after_scan.files),
        (4, 1, 3),
        "完整扫描后应修正计数"
    );
    drop(index);

    let conn = Connection::open(db_path(&data_dir)).expect("检查持久化计数");
    assert_eq!(meta_value(&conn, "count_entries").as_deref(), Some("4"));
    assert_eq!(meta_value(&conn, "count_dirs").as_deref(), Some("1"));
    assert_eq!(meta_value(&conn, "count_files").as_deref(), Some("3"));
}

#[test]
fn count_reconciliation_query_scans_entries_once() {
    let conn = Connection::open_in_memory().expect("打开内存库");
    conn.execute_batch("CREATE TABLE entries (is_dir INTEGER NOT NULL)")
        .expect("建 entries 表");
    let plans: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT COUNT(*), \
             COALESCE(SUM(is_dir != 0), 0), \
             COALESCE(SUM(is_dir = 0), 0) FROM entries",
        )
        .expect("准备执行计划查询")
        .query_map([], |row| row.get::<_, String>(3))
        .expect("执行计划查询")
        .map(|row| row.expect("读取执行计划"))
        .collect();
    assert_eq!(plans.len(), 1, "对账 SQL 应只有单个执行计划节点：{plans:?}");
    assert!(
        plans[0].contains("SCAN entries"),
        "对账 SQL 应只扫描一次 entries：{plans:?}"
    );
}
