//! 全量扫描 / 子树重扫的流式差量写入测试。
//!
//! 重点验证：
//! - 未变化的全量扫描零行写入（只写 meta，`total_changes()` 增量 ≤ 4）；
//! - 删除目录后只清理该子树，其余行 `rowid` 不变；
//! - 失败目录的行保留；
//! - 中途取消时已处理目录的差量生效、未处理目录不动、不做清理；
//! - `rescan_tree` 无变化零写入、改名 / 删除嵌套目录正确。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oml::indexer::{FileIndex, INDEX_FILENAME, ScanProgress, ScanProgressCallback};
use rusqlite::Connection;

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-scan-delta-{}-{tag}-{sequence}",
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
        index.wait_idle(Some(Duration::from_secs(10))),
        "扫描未在 10 秒内完成"
    );
}

fn search_names(index: &FileIndex, query: &str) -> Vec<String> {
    index
        .search(&[query.to_string()], 20)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

fn db_connection(data_dir: &Path) -> Connection {
    let conn = Connection::open(data_dir.join(INDEX_FILENAME)).expect("打开索引数据库");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置忙等待");
    conn
}

/// `(rowid, path, is_dir, scan_id)`，按 path 排序。
fn snapshot(conn: &Connection) -> Vec<(i64, String, i64, i64)> {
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
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .expect("执行查询")
        .map(|row| row.expect("读取行"))
        .collect()
}

fn rowid_map(rows: &[(i64, String, i64, i64)]) -> std::collections::HashMap<String, i64> {
    rows.iter()
        .map(|(rowid, path, _, _)| (path.clone(), *rowid))
        .collect()
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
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

#[test]
fn full_scan_unchanged_writes_only_meta() {
    let temp = TempDir::new("unchanged");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    write_file(&root.join("sub").join("b.txt"));
    write_file(&root.join("sub").join("deep").join("c.txt"));
    fs::create_dir_all(root.join("empty")).unwrap();

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);
    assert!(!before.is_empty());
    let changes_before = index.total_changes();
    let db_path = data_dir.join(INDEX_FILENAME);
    let wal_before = file_size(&with_suffix(&db_path, "-wal"));

    scan(&index);

    let after = snapshot(&conn);
    assert_eq!(after, before, "无变化重扫不应改动任何行（包括 rowid）");
    let changes = index.total_changes() - changes_before;
    assert!(
        changes <= 4,
        "无变化全量扫描只允许 meta 写入（≤4 行改动），实际 {changes}"
    );
    let wal_after = file_size(&with_suffix(&db_path, "-wal"));
    assert!(
        wal_after.saturating_sub(wal_before) <= 64 * 1024,
        "无变化全量扫描 WAL 增长应 ≤64 KiB：{wal_before} -> {wal_after}"
    );
}

#[test]
fn full_scan_removes_deleted_subtree_without_touching_other_rowids() {
    let temp = TempDir::new("delete-subtree");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let removed = root.join("removed");
    write_file(&root.join("keep.txt"));
    write_file(&root.join("top.txt"));
    write_file(&removed.join("level2").join("level3").join("deep.txt"));
    write_file(&removed.join("sibling.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);
    let before_ids = rowid_map(&before);
    assert!(
        before
            .iter()
            .any(|(_, path, _, _)| path.starts_with(&path_string(&removed)))
    );

    fs::remove_dir_all(&removed).unwrap();
    scan(&index);

    let after = snapshot(&conn);
    let removed_prefix = path_string(&removed);
    assert!(
        after.iter().all(
            |(_, path, _, _)| !path.starts_with(&removed_prefix) && !path.contains("\\removed")
        ),
        "已删除子树的目录行与深层文件行都应被清掉"
    );
    let after_ids = rowid_map(&after);
    for path in [
        path_string(&root.join("keep.txt")),
        path_string(&root.join("top.txt")),
    ] {
        assert_eq!(
            after_ids.get(&path),
            before_ids.get(&path),
            "{path} 的 rowid 不应变化"
        );
    }
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (2, 0, 2));
    assert!(search_names(&index, "deep").is_empty());
}

#[test]
fn full_scan_failed_directory_rows_are_preserved() {
    let temp = TempDir::new("failed-dir");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let bad = root.join("bad");
    let good = root.join("good");
    write_file(&bad.join("old.txt"));
    write_file(&bad.join("sub").join("old2.txt"));
    write_file(&good.join("keep.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);
    let bad_prefix = path_string(&bad);
    let bad_before: Vec<_> = before
        .iter()
        .filter(|(_, path, _, _)| path.starts_with(&bad_prefix))
        .cloned()
        .collect();
    assert!(!bad_before.is_empty());

    write_file(&good.join("new.txt"));
    {
        let _lock = DirLock::acquire(&bad);
        scan(&index);
    }

    let after_failed = snapshot(&conn);
    let bad_after: Vec<_> = after_failed
        .iter()
        .filter(|(_, path, _, _)| path.starts_with(&bad_prefix))
        .cloned()
        .collect();
    assert_eq!(bad_after, bad_before, "失败目录下的旧行应原样保留");
    assert_eq!(
        search_names(&index, "old")
            .into_iter()
            .collect::<std::collections::HashSet<_>>(),
        ["old.txt", "old2.txt"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(search_names(&index, "new.txt"), vec!["new.txt"]);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (7, 3, 4));
    assert_eq!(stats.last_scan_errors, 1);

    // 失败解除后删掉整棵 bad 目录，下一次成功全量扫描清掉其旧行。
    fs::remove_dir_all(&bad).unwrap();
    scan(&index);
    let after_success = snapshot(&conn);
    assert!(
        after_success
            .iter()
            .all(|(_, path, _, _)| !path.starts_with(&bad_prefix))
    );
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 1, 2));
    assert_eq!(stats.last_scan_errors, 0);
    assert!(search_names(&index, "old").is_empty());
}

#[test]
fn full_scan_cancel_midway_applies_processed_dirs_and_skips_cleanup() {
    let temp = TempDir::new("cancel");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let removed = root.join("removed");
    let kept = root.join("kept");
    write_file(&root.join("config.txt"));
    write_file(&removed.join("deep").join("old.txt"));
    write_file(&kept.join("original.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);

    fs::remove_file(root.join("config.txt")).unwrap();
    write_file(&root.join("added.txt"));
    write_file(&kept.join("added_in_kept.txt"));
    fs::remove_dir_all(&removed).unwrap();

    let cancel_index = Arc::clone(&index);
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let callback: ScanProgressCallback = Arc::new(move |_progress: ScanProgress| {
        if first.swap(false, Ordering::SeqCst) {
            cancel_index.cancel_scan();
        }
    });
    index.start_scan(false, Some(callback)).expect("启动扫描");
    assert!(index.wait_idle(Some(Duration::from_secs(10))));

    let conn = db_connection(&data_dir);
    let rows = snapshot(&conn);
    let paths: std::collections::HashSet<String> =
        rows.iter().map(|(_, path, _, _)| path.clone()).collect();

    // 根目录已处理：根上的增删已生效。
    assert!(paths.contains(&path_string(&root.join("added.txt"))));
    assert!(!paths.contains(&path_string(&root.join("config.txt"))));
    assert!(!paths.contains(&path_string(&removed)));
    // removed 是旧目录且已被根目录差量删除：它的严格后代行在同一事务里随目录一起删除；
    // kept 目录整棵未处理：新文件未收录，旧文件仍在（取消后不做全量清理）。
    assert!(!paths.contains(&path_string(&removed.join("deep"))));
    assert!(!paths.contains(&path_string(&removed.join("deep").join("old.txt"))));
    assert!(!paths.contains(&path_string(&kept.join("added_in_kept.txt"))));
    assert!(paths.contains(&path_string(&kept.join("original.txt"))));
}

#[test]
fn rescan_tree_unchanged_is_zero_write_and_updates_tree() {
    let temp = TempDir::new("tree");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let tree = root.join("tree");
    let other = root.join("other");
    write_file(&tree.join("sub").join("inside.txt"));
    write_file(&other.join("keep.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);

    // 1. 无变化的子树重扫：零行改动、rowid 全部不变。
    let changes_before = index.total_changes();
    let inserted = index.rescan_tree(&path_string(&tree)).expect("重扫子树");
    assert_eq!(inserted, 3);
    assert_eq!(
        snapshot(&conn),
        before,
        "无变化子树重扫不应改动任何行（包括子树根行）"
    );
    assert_eq!(index.total_changes(), changes_before);

    // 2. 子树改名：旧子树消失、新子树出现、other 行 rowid 不变。
    let new_tree = root.join("renamed");
    fs::rename(&tree, &new_tree).unwrap();
    let before_ids = rowid_map(&before);
    index
        .remove_subtree(&path_string(&tree))
        .expect("移除旧子树");
    index
        .rescan_tree(&path_string(&new_tree))
        .expect("重扫新子树");
    let after_rename = snapshot(&conn);
    let tree_prefix = path_string(&tree);
    assert!(
        after_rename
            .iter()
            .all(|(_, path, _, _)| !path.starts_with(&tree_prefix)),
        "旧子树行应全部消失"
    );
    assert!(
        after_rename
            .iter()
            .any(|(_, path, _, _)| path == &path_string(&new_tree.join("sub").join("inside.txt")))
    );
    let after_ids = rowid_map(&after_rename);
    let other_keep = path_string(&other.join("keep.txt"));
    let other_dir = path_string(&other);
    assert_eq!(after_ids.get(&other_keep), before_ids.get(&other_keep));
    assert_eq!(after_ids.get(&other_dir), before_ids.get(&other_dir));

    // 3. 子树里删除嵌套目录：清理后其行消失，其它行 rowid 不变。
    let renamed_before = snapshot(&conn);
    let renamed_ids = rowid_map(&renamed_before);
    fs::remove_dir_all(new_tree.join("sub")).unwrap();
    let inserted = index
        .rescan_tree(&path_string(&new_tree))
        .expect("重扫子树清理嵌套目录");
    assert_eq!(inserted, 1, "只剩子树根行");
    let after_delete = snapshot(&conn);
    assert!(
        after_delete.iter().all(
            |(_, path, _, _)| path != &path_string(&new_tree.join("sub"))
                && !path.contains("inside.txt")
        ),
        "被删嵌套目录及其行应消失"
    );
    let after_delete_ids = rowid_map(&after_delete);
    assert_eq!(
        after_delete_ids.get(&path_string(&new_tree)),
        renamed_ids.get(&path_string(&new_tree))
    );
    let stats = index.stats();
    // renamed 与 other 两个目录 + keep.txt 一个文件 + renamed 子树根自身 = 3 条
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 2, 1));
}

#[test]
fn full_scan_keeps_sibling_files_sharing_directory_name_prefix() {
    let temp = TempDir::new("prefix-sibling");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    // `sub/` 目录与 `sub.txt` 文件同父目录，文件名以目录名为前缀且排序在目录子树之前。
    write_file(&root.join("sub.txt"));
    write_file(&root.join("sub").join("inside.txt"));
    write_file(&root.join("sub").join("sub.txt"));
    write_file(&root.join("sub").join("deep.txt"));
    write_file(&root.join("sub").join("deep").join("sub.txt"));
    fs::create_dir_all(root.join("sub-empty")).unwrap();
    write_file(&root.join("sub-empty.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);

    let conn = db_connection(&data_dir);
    let rows = snapshot(&conn);
    let paths: std::collections::HashSet<String> =
        rows.iter().map(|(_, path, _, _)| path.clone()).collect();
    for expected in [
        root.join("sub.txt"),
        root.join("sub").join("inside.txt"),
        root.join("sub").join("sub.txt"),
        root.join("sub").join("deep.txt"),
        root.join("sub").join("deep").join("sub.txt"),
        root.join("sub-empty"),
        root.join("sub-empty.txt"),
    ] {
        assert!(
            paths.contains(&path_string(&expected)),
            "首次全量扫描不应把 {} 判为失效行",
            expected.display()
        );
    }
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (9, 3, 6));

    // 无变化再扫一遍：所有行 rowid 不变。
    let before_ids = rowid_map(&rows);
    scan(&index);
    let after_rows = snapshot(&conn);
    assert_eq!(after_rows, rows);
    let after_ids = rowid_map(&after_rows);
    assert_eq!(after_ids, before_ids);
}

#[test]
fn full_scan_progress_reports_enumerated_counts() {
    let temp = TempDir::new("progress");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    write_file(&root.join("sub").join("b.txt"));
    fs::create_dir_all(root.join("empty")).unwrap();

    let index = open_index(&data_dir, &root);
    let seen: Arc<Mutex<Vec<ScanProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let callback: ScanProgressCallback = Arc::new(move |progress: ScanProgress| {
        sink.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(progress);
    });
    index.start_scan(false, Some(callback)).expect("启动扫描");
    assert!(index.wait_idle(Some(Duration::from_secs(10))));

    let progress: Vec<ScanProgress> = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(!progress.is_empty());
    assert!(
        progress
            .iter()
            .any(|p| (p.entries, p.dirs, p.files) == (3, 2, 1)),
        "根目录枚举完应报告目录 2、文件 1、合计 3：{progress:?}"
    );
    let last = progress.last().expect("至少一次进度回调");
    assert_eq!((last.entries, last.dirs, last.files), (4, 2, 2));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (4, 2, 2));
}
