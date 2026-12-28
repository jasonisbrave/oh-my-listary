//! `FileIndex::rescan_dir` 差量写入测试：结果与整批替换一致，且只写实际差异。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use oml::indexer::{FileIndex, INDEX_FILENAME};
use rusqlite::{Connection, params};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-indexer-delta-{}-{}",
            std::process::id(),
            sequence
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

fn open_index(data_dir: &Path, roots: &Path, exclude_paths: &[String]) -> FileIndex {
    let root_list = vec![path_string(roots)];
    FileIndex::open(data_dir, Some(&root_list), &[], exclude_paths).expect("打开索引")
}

fn scan(index: &FileIndex) {
    index.start_scan(false, None).expect("启动扫描");
    assert!(
        index.wait_idle(Some(Duration::from_secs(10))),
        "扫描未在 10 秒内完成"
    );
}

fn db_connection(data_dir: &Path) -> Connection {
    let conn = Connection::open(data_dir.join(INDEX_FILENAME)).expect("打开索引数据库");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置忙等待");
    conn
}

type ChildRow = (i64, String, i64, i64);

/// 读取某目录直接子项的 `(rowid, path, is_dir, scan_id)`，按路径排序。
fn child_rows(conn: &Connection, parent: &str) -> Vec<ChildRow> {
    let mut statement = conn
        .prepare(
            "SELECT e.rowid, \
             CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name \
             ELSE d.path || '\\' || e.name END AS path, e.is_dir, e.scan_id \
             FROM entries e JOIN dirs d ON d.id = e.dir_id \
             WHERE d.path = ?1 COLLATE NOCASE ORDER BY path",
        )
        .expect("准备子项查询");
    statement
        .query_map(params![parent], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .expect("执行子项查询")
        .map(|row| row.expect("读取子项行"))
        .collect()
}

fn rowid_of(rows: &[ChildRow], path: &str) -> i64 {
    rows.iter()
        .find(|row| row.1 == path)
        .unwrap_or_else(|| panic!("未找到行：{path}"))
        .0
}

#[test]
fn delta_rescan_unchanged_produces_identical_rows() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let directory = root.join("dir");
    write_file(&directory.join("a.txt"));
    write_file(&directory.join("b.txt"));
    fs::create_dir_all(directory.join("sub")).unwrap();
    write_file(&directory.join("sub").join("c.txt"));

    let index = open_index(&data_dir, &root, &[]);
    scan(&index);
    let conn = db_connection(&data_dir);
    let parent = path_string(&directory);
    let before = child_rows(&conn, &parent);
    assert_eq!(before.len(), 3);
    assert_eq!(index.stats().entries, 5);

    for _ in 0..2 {
        let inserted = index.rescan_dir(&parent).expect("重扫目录");
        assert_eq!(inserted, 3);
        let after = child_rows(&conn, &parent);
        // rowid、path、is_dir、scan_id 全部不变：没有删除再插入，也没有产生写入。
        assert_eq!(after, before);
        let stats = index.stats();
        assert_eq!((stats.entries, stats.dirs, stats.files), (5, 2, 3));
    }
}

#[test]
fn delta_rescan_add_and_delete_touch_only_changed_rows() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let directory = root.join("dir");
    write_file(&directory.join("keep1.txt"));
    write_file(&directory.join("keep2.txt"));
    write_file(&directory.join("gone.txt"));

    let index = open_index(&data_dir, &root, &[]);
    scan(&index);
    let conn = db_connection(&data_dir);
    let parent = path_string(&directory);
    let before = child_rows(&conn, &parent);

    fs::remove_file(directory.join("gone.txt")).unwrap();
    write_file(&directory.join("new.txt"));
    let inserted = index.rescan_dir(&parent).expect("重扫目录");
    assert_eq!(inserted, 3);

    let after = child_rows(&conn, &parent);
    let paths: Vec<String> = after.iter().map(|row| row.1.clone()).collect();
    assert_eq!(
        paths,
        vec![
            path_string(&directory.join("keep1.txt")),
            path_string(&directory.join("keep2.txt")),
            path_string(&directory.join("new.txt")),
        ]
    );
    assert_eq!(
        rowid_of(&after, &path_string(&directory.join("keep1.txt"))),
        rowid_of(&before, &path_string(&directory.join("keep1.txt")))
    );
    assert_eq!(
        rowid_of(&after, &path_string(&directory.join("keep2.txt"))),
        rowid_of(&before, &path_string(&directory.join("keep2.txt")))
    );
    assert!(after.iter().all(|row| row.3 == 1));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (4, 1, 3));
}

#[test]
fn delta_rescan_flips_is_dir_and_updates_stats() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let directory = root.join("dir");
    write_file(&directory.join("item"));
    write_file(&directory.join("other.txt"));

    let index = open_index(&data_dir, &root, &[]);
    scan(&index);
    let conn = db_connection(&data_dir);
    let parent = path_string(&directory);
    let item_path = directory.join("item");
    let item_string = path_string(&item_path);
    let before = child_rows(&conn, &parent);
    let item_rowid = rowid_of(&before, &item_string);
    assert_eq!(
        before
            .iter()
            .find(|row| row.1 == item_string)
            .expect("item 行")
            .2,
        0
    );
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 1, 2));

    // 文件变成同名目录。
    fs::remove_file(&item_path).unwrap();
    fs::create_dir_all(&item_path).unwrap();
    let inserted = index.rescan_dir(&parent).expect("重扫目录");
    assert_eq!(inserted, 2);
    let after = child_rows(&conn, &parent);
    let item_row = after
        .iter()
        .find(|row| row.1 == item_string)
        .expect("item 行");
    assert_eq!(item_row.2, 1);
    // 原地 UPDATE is_dir，rowid 不变。
    assert_eq!(item_row.0, item_rowid);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 2, 1));

    // 再变回文件。
    fs::remove_dir(&item_path).unwrap();
    write_file(&item_path);
    let inserted = index.rescan_dir(&parent).expect("重扫目录");
    assert_eq!(inserted, 2);
    let after = child_rows(&conn, &parent);
    let item_row = after
        .iter()
        .find(|row| row.1 == item_string)
        .expect("item 行");
    assert_eq!(item_row.2, 0);
    assert_eq!(item_row.0, item_rowid);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 1, 2));
}

#[test]
fn delta_rescan_preserves_stale_scan_id_without_changing_rowid() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let directory = root.join("dir");
    write_file(&directory.join("a.txt"));
    write_file(&directory.join("b.txt"));
    fs::create_dir_all(directory.join("sub")).unwrap();

    let index = open_index(&data_dir, &root, &[]);
    scan(&index);
    let conn = db_connection(&data_dir);
    let parent = path_string(&directory);
    let before = child_rows(&conn, &parent);
    assert_eq!(before.len(), 3);
    assert!(before.iter().all(|row| row.3 == 1));

    // 用第二个连接把部分行的 scan_id 改小，模拟早于当前扫描代次的旧行。
    {
        let tx = conn.unchecked_transaction().expect("开启测试事务");
        let stale = [
            path_string(&directory.join("a.txt")),
            path_string(&directory.join("sub")),
        ];
        for path in &stale {
            tx.execute(
                "UPDATE entries SET scan_id=0 WHERE id IN (\
                 SELECT e.id FROM entries e JOIN dirs d ON d.id = e.dir_id \
                 WHERE (CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name \
                 ELSE d.path || '\\' || e.name END) = ?1)",
                params![path],
            )
            .expect("改小 scan_id");
        }
        tx.commit().expect("提交测试事务");
    }
    let stale_rows = child_rows(&conn, &parent);
    assert_eq!(stale_rows.iter().filter(|row| row.3 == 0).count(), 2);

    let inserted = index.rescan_dir(&parent).expect("重扫目录");
    assert_eq!(inserted, 3);
    let after = child_rows(&conn, &parent);
    // 不再逐行补盖扫描号：未变化的行连 scan_id 一起原样保留，rowid 也不变。
    assert_eq!(after.iter().filter(|row| row.3 == 0).count(), 2);
    assert_eq!(after, stale_rows);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (4, 2, 2));
}

#[test]
fn delta_rescan_clears_rows_when_directory_deleted_or_excluded() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let deleted_dir = root.join("deleted");
    let excluded_dir = root.join("excluded");
    write_file(&deleted_dir.join("a.txt"));
    write_file(&excluded_dir.join("b.txt"));

    let index = open_index(&data_dir, &root, &[]);
    scan(&index);
    let conn = db_connection(&data_dir);
    let deleted_parent = path_string(&deleted_dir);
    let excluded_parent = path_string(&excluded_dir);
    assert_eq!(child_rows(&conn, &deleted_parent).len(), 1);
    assert_eq!(child_rows(&conn, &excluded_parent).len(), 1);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (4, 2, 2));

    fs::remove_dir_all(&deleted_dir).unwrap();
    let inserted = index.rescan_dir(&deleted_parent).expect("重扫已删除目录");
    assert_eq!(inserted, 0);
    assert!(child_rows(&conn, &deleted_parent).is_empty());
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 2, 1));
    drop(index);
    drop(conn);

    // 目录被排除：重新打开索引带上排除路径后重扫，其下子项行被清空。
    let excluded = vec![excluded_parent.clone()];
    let index = open_index(&data_dir, &root, &excluded);
    let conn = db_connection(&data_dir);
    let inserted = index.rescan_dir(&excluded_parent).expect("重扫被排除目录");
    assert_eq!(inserted, 0);
    assert!(child_rows(&conn, &excluded_parent).is_empty());
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (2, 2, 0));
}

#[test]
fn delta_rescan_handles_insert_delete_and_flip_together() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let directory = root.join("dir");
    write_file(&directory.join("keep.txt"));
    write_file(&directory.join("gone.txt"));
    write_file(&directory.join("flip_me"));
    fs::create_dir_all(directory.join("keep_dir")).unwrap();

    let index = open_index(&data_dir, &root, &[]);
    scan(&index);
    let conn = db_connection(&data_dir);
    let parent = path_string(&directory);
    let before = child_rows(&conn, &parent);
    assert_eq!(before.len(), 4);

    fs::remove_file(directory.join("gone.txt")).unwrap();
    fs::remove_file(directory.join("flip_me")).unwrap();
    fs::create_dir_all(directory.join("flip_me")).unwrap();
    write_file(&directory.join("new.txt"));

    let inserted = index.rescan_dir(&parent).expect("重扫目录");
    assert_eq!(inserted, 4);
    let after = child_rows(&conn, &parent);
    let paths: Vec<String> = after.iter().map(|row| row.1.clone()).collect();
    assert_eq!(
        paths,
        vec![
            path_string(&directory.join("flip_me")),
            path_string(&directory.join("keep.txt")),
            path_string(&directory.join("keep_dir")),
            path_string(&directory.join("new.txt")),
        ]
    );
    // 未变化的两行 rowid 保持不变。
    assert_eq!(
        rowid_of(&after, &path_string(&directory.join("keep.txt"))),
        rowid_of(&before, &path_string(&directory.join("keep.txt")))
    );
    assert_eq!(
        rowid_of(&after, &path_string(&directory.join("keep_dir"))),
        rowid_of(&before, &path_string(&directory.join("keep_dir")))
    );
    // 翻转行 is_dir 更新为 1；新增行与所有行都带当前扫描号。
    let flip_row = after
        .iter()
        .find(|row| row.1 == path_string(&directory.join("flip_me")))
        .expect("flip_me 行");
    assert_eq!(flip_row.2, 1);
    assert!(after.iter().all(|row| row.3 == 1));
    let stats = index.stats();
    // 目录行本身 + 4 个子项 = 5；其中目录 3（dir、flip_me、keep_dir），文件 2。
    assert_eq!((stats.entries, stats.dirs, stats.files), (5, 3, 2));
}
