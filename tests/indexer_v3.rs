//! schema v3 结构、剪枝扫描、计数持久化、搜索分层、分批删除、WAL 控制与
//! `scan_requested` 持久化的针对性测试。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oml::indexer::{FileIndex, INDEX_FILENAME, MaintOp};
use rusqlite::Connection;

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-v3-{}-{tag}-{sequence}",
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

fn scan_full(index: &FileIndex) {
    index.start_scan(true, None).expect("启动全量扫描");
    assert!(
        index.wait_idle(Some(Duration::from_secs(20))),
        "全量扫描未在 20 秒内完成"
    );
}

fn scan_prune(index: &FileIndex) {
    index.start_scan(false, None).expect("启动剪枝扫描");
    assert!(
        index.wait_idle(Some(Duration::from_secs(20))),
        "剪枝扫描未在 20 秒内完成"
    );
}

fn search_hits(index: &FileIndex, query: &str, limit: usize) -> Vec<(String, String)> {
    index
        .search(&[query.to_string()], limit)
        .into_iter()
        .map(|hit| (hit.parent, hit.name))
        .collect()
}

fn search_names(index: &FileIndex, query: &str, limit: usize) -> Vec<String> {
    index
        .search(&[query.to_string()], limit)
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
fn snapshot_entries(conn: &Connection) -> Vec<(i64, String, i64, i64)> {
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

/// `(id, path, parent_id, name, mtime)`，按 path 排序。
fn snapshot_dirs(conn: &Connection) -> Vec<(i64, String, Option<i64>, String, i64)> {
    let mut statement = conn
        .prepare("SELECT id, path, parent_id, name, mtime FROM dirs ORDER BY path")
        .expect("准备查询");
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .expect("执行查询")
        .map(|row| row.expect("读取行"))
        .collect()
}

fn meta_value(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
        row.get::<_, String>(0)
    })
    .ok()
}

#[test]
fn v3_schema_has_dirs_and_entries_without_full_path() {
    let temp = TempDir::new("schema");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    let conn = db_connection(&data_dir);

    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("读取 user_version");
    assert_eq!(version, 3, "SCHEMA_VERSION 应为 3");

    let entry_columns: Vec<String> = conn
        .prepare("PRAGMA table_info(entries)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert!(entry_columns.contains(&"dir_id".to_string()));
    assert!(entry_columns.contains(&"name".to_string()));
    assert!(!entry_columns.contains(&"path".to_string()));
    assert!(!entry_columns.contains(&"parent".to_string()));

    let dir_columns: Vec<String> = conn
        .prepare("PRAGMA table_info(dirs)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    for column in ["id", "path", "parent_id", "name", "mtime"] {
        assert!(
            dir_columns.contains(&column.to_string()),
            "dirs 缺少列 {column}: {dir_columns:?}"
        );
    }

    let dirs = snapshot_dirs(&conn);
    assert_eq!(dirs.len(), 1, "只有一个根目录行");
    assert_eq!(dirs[0].1.to_lowercase(), path_string(&root).to_lowercase());
    let (file_dir_id, file_name): (i64, String) = conn
        .query_row(
            "SELECT dir_id, name FROM entries WHERE is_dir=0",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("读取文件行");
    assert_eq!(file_name, "a.txt");
    assert_eq!(file_dir_id, dirs[0].0);
}

#[test]
fn dir_lookup_is_nocase_and_case_only_rename_keeps_row() {
    let temp = TempDir::new("nocase");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("Sub").join("file.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    let conn = db_connection(&data_dir);
    let before_dirs = snapshot_dirs(&conn);
    let sub_before = before_dirs
        .iter()
        .find(|(_, path, _, _, _)| path.to_lowercase().ends_with("\\sub"))
        .cloned()
        .expect("Sub 目录行");
    let entries_before: Vec<(i64, i64, String)> = conn
        .prepare("SELECT rowid, dir_id, name FROM entries WHERE is_dir=0 ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    // 仅大小写改名：Windows 上同一目录换大小写。
    let upper = root.join("Sub");
    let lower = root.join("sub");
    fs::rename(&upper, &lower).expect("大小写改名");
    scan_prune(&index);

    let after_dirs = snapshot_dirs(&conn);
    assert_eq!(
        after_dirs.len(),
        before_dirs.len(),
        "大小写改名不应新增目录行：{before_dirs:?} -> {after_dirs:?}"
    );
    let sub_after = after_dirs
        .iter()
        .find(|(id, _, _, _, _)| *id == sub_before.0)
        .expect("同一 dirs.id 应保留");
    assert_eq!(
        sub_after.1.to_lowercase(),
        path_string(&lower).to_lowercase()
    );
    assert_eq!(sub_after.3, "sub");
    assert_eq!(sub_after.2, sub_before.2, "parent_id 不变");

    let entries_after: Vec<(i64, i64, String)> = conn
        .prepare("SELECT rowid, dir_id, name FROM entries WHERE is_dir=0 ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    assert_eq!(
        entries_after, entries_before,
        "文件 entries 行（rowid/dir_id/name）不应因目录大小写改名而改写"
    );
    let hits = search_hits(&index, "file", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].1, "file.txt");
    assert_eq!(hits[0].0.to_lowercase(), path_string(&lower).to_lowercase());
}

#[test]
fn dir_rename_updates_only_dirs_rows_not_children_entries() {
    let temp = TempDir::new("rename");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("old").join("inner").join("deep.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    let conn = db_connection(&data_dir);
    let dirs_before = snapshot_dirs(&conn);
    let old_dir = dirs_before
        .iter()
        .find(|(_, path, _, _, _)| path.to_lowercase().ends_with("\\old"))
        .cloned()
        .expect("old 目录行");
    let inner_dir = dirs_before
        .iter()
        .find(|(_, path, _, _, _)| path.to_lowercase().ends_with("\\old\\inner"))
        .cloned()
        .expect("inner 目录行");
    let deep_before: (i64, i64, String, i64) = conn
        .query_row(
            "SELECT rowid, dir_id, name, scan_id FROM entries WHERE name='deep.txt'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("deep.txt 行");

    fs::rename(root.join("old"), root.join("new")).expect("重命名目录");
    scan_prune(&index);

    let dirs_after = snapshot_dirs(&conn);
    let renamed = dirs_after
        .iter()
        .find(|(id, _, _, _, _)| *id == old_dir.0)
        .expect("改名后应保留原 dirs.id（按 file_id+created 识别）");
    assert_eq!(
        renamed.1.to_lowercase(),
        path_string(&root.join("new")).to_lowercase()
    );
    assert_eq!(renamed.3, "new");
    assert_eq!(renamed.2, old_dir.2);
    let inner_after = dirs_after
        .iter()
        .find(|(id, _, _, _, _)| *id == inner_dir.0)
        .expect("子目录 dirs.id 不变");
    assert_eq!(
        inner_after.1.to_lowercase(),
        path_string(&root.join("new").join("inner")).to_lowercase()
    );

    let deep_after: (i64, i64, String, i64) = conn
        .query_row(
            "SELECT rowid, dir_id, name, scan_id FROM entries WHERE name='deep.txt'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("改名后 deep.txt 行");
    assert_eq!(
        deep_after, deep_before,
        "目录改名不应改写子项 entries 行（rowid/dir_id/name/scan_id）"
    );

    let hits = search_hits(&index, "deep", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].0.to_lowercase(),
        path_string(&root.join("new").join("inner")).to_lowercase()
    );
    let stale = search_hits(&index, "old", 10);
    assert!(
        stale.iter().all(|(parent, name)| {
            !parent.to_lowercase().contains("\\old") && !name.eq_ignore_ascii_case("old")
        }),
        "旧目录名不应残留：{stale:?}"
    );
}

#[test]
fn prune_scan_detects_changed_dir_added_file() {
    let temp = TempDir::new("prune-add");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    write_file(&root.join("sub").join("b.txt"));

    let index = open_index(&data_dir, &root);
    // 空库时 prune 自然退化为全量。
    scan_prune(&index);
    let before = index.stats();
    assert_eq!(before.files, 2);

    write_file(&root.join("sub").join("c.txt"));
    scan_prune(&index);
    let after = index.stats();
    assert_eq!(after.files, before.files + 1);
    assert_eq!(after.entries, before.entries + 1);
    let hits = search_hits(&index, "c.txt", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].1, "c.txt");
    assert_eq!(
        hits[0].0.to_lowercase(),
        path_string(&root.join("sub")).to_lowercase()
    );
}

#[test]
fn prune_scan_detects_new_nested_dirs() {
    let temp = TempDir::new("prune-nested");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));

    let index = open_index(&data_dir, &root);
    scan_prune(&index);
    let before = index.stats();

    write_file(&root.join("n1").join("n2").join("n3").join("deep.txt"));
    scan_prune(&index);
    let after = index.stats();
    assert_eq!(after.dirs, before.dirs + 3, "n1/n2/n3 三个新目录");
    assert_eq!(after.files, before.files + 1);
    assert_eq!(after.entries, before.entries + 4);
    let hits = search_hits(&index, "deep.txt", 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].0.to_lowercase(),
        path_string(&root.join("n1").join("n2").join("n3")).to_lowercase()
    );
}

#[test]
fn prune_scan_detects_deleted_dir() {
    let temp = TempDir::new("prune-delete");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("keep.txt"));
    write_file(&root.join("gone").join("x.txt"));
    write_file(&root.join("gone").join("inner").join("y.txt"));

    let index = open_index(&data_dir, &root);
    scan_prune(&index);
    let before = index.stats();
    assert_eq!(before.files, 3);
    // dirs 统计不含根目录：gone 与 gone\inner 两个子目录条目。
    assert_eq!(before.dirs, 2);

    fs::remove_dir_all(root.join("gone")).expect("删除目录");
    scan_prune(&index);
    let after = index.stats();
    assert_eq!(after.files, before.files - 2);
    assert_eq!(after.dirs, before.dirs - 2);
    assert_eq!(after.entries, before.entries - 4);
    assert!(search_hits(&index, "x.txt", 10).is_empty());
    assert!(search_hits(&index, "y.txt", 10).is_empty());
    let conn = db_connection(&data_dir);
    let dirs = snapshot_dirs(&conn);
    assert!(
        dirs.iter()
            .all(|(_, path, _, _, _)| !path.to_lowercase().contains("\\gone")),
        "已删除目录的 dirs 行应清理：{dirs:?}"
    );
}

#[test]
fn prune_scan_unchanged_tree_writes_only_meta() {
    let temp = TempDir::new("prune-unchanged");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    write_file(&root.join("sub").join("b.txt"));
    fs::create_dir_all(root.join("empty")).unwrap();

    let index = open_index(&data_dir, &root);
    scan_prune(&index);
    let conn = db_connection(&data_dir);
    let entries_before = snapshot_entries(&conn);
    let dirs_before = snapshot_dirs(&conn);
    assert!(!entries_before.is_empty());
    let changes_before = index.total_changes();

    scan_prune(&index);

    let entries_after = snapshot_entries(&conn);
    let dirs_after = snapshot_dirs(&conn);
    assert_eq!(
        entries_after, entries_before,
        "未变化树剪枝扫描不应改写任何 entries 行（含 rowid/scan_id）"
    );
    assert_eq!(
        dirs_after, dirs_before,
        "未变化树剪枝扫描不应改写任何 dirs 行（含 mtime）"
    );
    let changes = index.total_changes() - changes_before;
    // 只有 meta 写入：scan_id（启动时）+ last_scan_iso / last_errors / last_scan_errors（结束时）。
    assert_eq!(
        changes, 4,
        "未变化树剪枝扫描的改动应只有 4 行 meta（scan_id 与 3 个结束状态键），实际 {changes}"
    );
}

#[test]
fn counts_persist_in_meta_and_open_does_not_count() {
    let temp = TempDir::new("counts");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    write_file(&root.join("sub").join("b.txt"));
    write_file(&root.join("sub").join("c.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    let stats = index.stats();
    // entries = entries 表行数（a.txt、sub 目录项、b.txt、c.txt），dirs = 子目录项（sub），files = 3。
    assert_eq!((stats.entries, stats.dirs, stats.files), (4, 1, 3));

    // open 后 stats 来自 meta，不执行 COUNT(*) 写操作，total_changes 为 0。
    drop(index);
    let reopened = open_index(&data_dir, &root);
    assert_eq!(reopened.total_changes(), 0, "open 不应产生任何写入");
    assert_eq!(reopened.stats(), stats, "重开后 stats 应与 meta 一致");
    let conn = db_connection(&data_dir);
    assert_eq!(
        meta_value(&conn, "count_entries").as_deref(),
        Some(stats.entries.to_string().as_str())
    );
    assert_eq!(
        meta_value(&conn, "count_dirs").as_deref(),
        Some(stats.dirs.to_string().as_str())
    );
    assert_eq!(
        meta_value(&conn, "count_files").as_deref(),
        Some(stats.files.to_string().as_str())
    );

    // rescan_dir：新增一个文件。
    write_file(&root.join("new.txt"));
    reopened
        .rescan_dir(&path_string(&root))
        .expect("rescan_dir 根目录");
    let after_rescan = reopened.stats();
    assert_eq!(after_rescan.entries, stats.entries + 1);
    assert_eq!(after_rescan.files, stats.files + 1);
    assert_eq!(after_rescan.dirs, stats.dirs);
    drop(reopened);
    let reopened = open_index(&data_dir, &root);
    assert_eq!(reopened.stats(), after_rescan);

    // remove_subtree：删除 sub。
    let (removed_entries, removed_dirs) = reopened
        .remove_subtree(&path_string(&root.join("sub")))
        .expect("remove_subtree");
    assert_eq!((removed_entries, removed_dirs), (3, 1));
    let after_remove = reopened.stats();
    assert_eq!(after_remove.entries, after_rescan.entries - 3);
    assert_eq!(after_remove.files, after_rescan.files - 2);
    assert_eq!(after_remove.dirs, after_rescan.dirs - 1);
    drop(reopened);
    let reopened = open_index(&data_dir, &root);
    assert_eq!(reopened.stats(), after_remove);

    // run_maintenance：RescanDir 与 RemoveSubtree 都同步更新 meta 计数。
    // 先删掉磁盘上的 sub（否则 RescanDir 根目录会把 sub 重新加回索引）。
    fs::remove_dir_all(root.join("sub")).expect("删除 sub 目录");
    write_file(&root.join("m.txt"));
    reopened
        .run_maintenance(&[MaintOp::RescanDir(path_string(&root))])
        .expect("run_maintenance RescanDir");
    let after_maint = reopened.stats();
    assert_eq!(after_maint.entries, after_remove.entries + 1);
    assert_eq!(after_maint.files, after_remove.files + 1);
    drop(reopened);
    let reopened = open_index(&data_dir, &root);
    assert_eq!(reopened.stats(), after_maint);

    let outcome = reopened
        .run_maintenance(&[MaintOp::RemoveSubtree(path_string(&root.join("m.txt")))])
        .expect("run_maintenance RemoveSubtree");
    assert_eq!(outcome.done.len(), 1);
    let after_remove_maint = reopened.stats();
    assert_eq!(after_remove_maint.entries, after_maint.entries - 1);
    assert_eq!(after_remove_maint.files, after_maint.files - 1);
    drop(reopened);
    let reopened = open_index(&data_dir, &root);
    assert_eq!(reopened.stats(), after_remove_maint);
    assert_eq!(reopened.total_changes(), 0);
}

#[test]
fn search_layers_prefix_contains_and_path() {
    let temp = TempDir::new("search-layers");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("alpha.txt"));
    write_file(&root.join("beta-alpha.txt"));
    write_file(&root.join("gamma").join("x.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);

    // (a) 名称前缀：alpha.txt 排在首位；limit=1 时只返回前缀层结果。
    let prefix = search_names(&index, "alp", 20);
    assert_eq!(prefix.first().map(String::as_str), Some("alpha.txt"));
    assert!(prefix.contains(&"beta-alpha.txt".to_string()));
    assert_eq!(
        search_names(&index, "alp", 1),
        vec!["alpha.txt".to_string()]
    );

    // (b) 名称包含（无前缀命中）。
    let mut contains = search_names(&index, "lph", 20);
    contains.sort();
    assert_eq!(
        contains,
        vec!["alpha.txt".to_string(), "beta-alpha.txt".to_string()]
    );

    // (c) 路径包含：x.txt 的名字不含 amma，仅因父目录 gamma 命中。
    let path_hits = search_hits(&index, "amma", 20);
    assert!(
        path_hits
            .iter()
            .any(|(parent, name)| name == "x.txt" && parent.to_lowercase().ends_with("\\gamma")),
        "路径包含层应返回 gamma\\x.txt：{path_hits:?}"
    );
}

#[test]
fn search_prefix_layer_full_skips_supplement_layers() {
    let temp = TempDir::new("search-prefix-full");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("al1.txt"));
    write_file(&root.join("al2.txt"));
    write_file(&root.join("al3.txt"));
    write_file(&root.join("x-al9.txt"));
    write_file(&root.join("al-dir").join("q.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);

    // limit=2 时 (a) 层已填满结果上限，不补 (b)(c)：结果全部是 al 前缀条目。
    let full = search_names(&index, "al", 2);
    assert_eq!(full.len(), 2);
    assert!(
        full.iter()
            .all(|name| name.to_lowercase().starts_with("al")),
        "(a) 层满额时不应混入 (b)(c) 层结果：{full:?}"
    );
    assert!(!full.iter().any(|name| name == "x-al9.txt"));
    assert!(!full.iter().any(|name| name == "q.txt"));

    // limit 足够大时才补充 (b)（x-al9.txt）与 (c)（al-dir\\q.txt）。
    let all = search_names(&index, "al", 20);
    assert!(all.iter().any(|name| name == "al1.txt"), "{all:?}");
    assert!(all.iter().any(|name| name == "x-al9.txt"), "{all:?}");
    assert!(all.iter().any(|name| name == "q.txt"), "{all:?}");
}

#[test]
fn search_supplement_budget_zero_skips_contains_and_path_layers() {
    let temp = TempDir::new("search-budget-zero");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("al1.txt"));
    write_file(&root.join("al2.txt"));
    write_file(&root.join("x-al9.txt"));
    write_file(&root.join("al-dir").join("q.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);

    index.set_search_supplement_budget_for_test(Duration::ZERO);
    // 预算为 0：补充层被跳过，仅返回 (a) 层结果。
    let prefix = search_names(&index, "al", 2);
    assert_eq!(prefix.len(), 2, "(a) 层不受预算影响：{prefix:?}");
    assert!(prefix.iter().all(|name| name.starts_with("al")));
    assert!(
        search_names(&index, "al9", 20).is_empty(),
        "预算为 0 时不应执行名称包含层"
    );
    assert!(
        search_names(&index, "al-dir", 20)
            .iter()
            .all(|name| name.starts_with("al")),
        "预算为 0 时不应执行路径包含层"
    );

    // 恢复默认预算后补充层生效。
    index.set_search_supplement_budget_for_test(Duration::from_millis(150));
    let contains = search_names(&index, "al9", 20);
    assert_eq!(contains, vec!["x-al9.txt".to_string()]);
    let path_hits = search_names(&index, "al-dir", 20);
    assert!(
        path_hits.iter().any(|name| name == "q.txt"),
        "恢复预算后路径包含层应返回 q.txt：{path_hits:?}"
    );
}

#[test]
fn delete_batched_yields_between_batches() {
    let temp = TempDir::new("delete-batched");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    // 超过 DELETE_SINGLE_TX_ROWS(5000) 行才会走分批删除。
    for index in 0..5_200 {
        write_file(&root.join(format!("f{index}.txt")));
    }

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    assert_eq!(index.stats().files, 5_200);

    let batches = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&batches);
    index.set_delete_batch_hook_for_test(Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })));
    let (removed_entries, removed_dirs) = index
        .remove_subtree(&path_string(&root))
        .expect("remove_subtree");
    index.set_delete_batch_hook_for_test(None);

    // 5200 个文件条目；根目录本身是 dirs 行，不计入 removed_entries/removed_dirs。
    assert_eq!(removed_entries, 5_200, "5200 个文件条目");
    assert_eq!(removed_dirs, 0, "根目录行不计入 removed_dirs");
    assert!(
        batches.load(Ordering::SeqCst) >= 2,
        "分批删除应至少 2 批并在批间让出，实际 {} 次",
        batches.load(Ordering::SeqCst)
    );
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (0, 0, 0));
}

#[test]
fn delete_batched_reports_rows_actually_deleted_when_row_moves_before_delete() {
    let temp = TempDir::new("delete-count-consistency");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    // 超过 DELETE_SINGLE_TX_ROWS(5000) 行才会走分批删除：第一批 5000，第二批 200。
    for index in 0..5_200 {
        write_file(&root.join(format!("f{index}.txt")));
    }

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    assert_eq!(index.stats().files, 5_200);

    let root_text = path_string(&root);
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_calls = Arc::clone(&calls);
    index.set_delete_before_statement_hook_for_test(Some(Arc::new(move |conn: &Connection| {
            // 在第二批「统计」之后、「删除」之前把一条待删条目移出子树：
            // 旧实现用独立 COUNT 子查询计数，会多报 1 行；RETURNING 实现按实际删除行计数。
            if hook_calls.fetch_add(1, Ordering::SeqCst) == 1 {
                conn.execute(
                    "INSERT INTO dirs (path, name, parent_id) VALUES ('Z:\\__oml_moved__', '__oml_moved__', NULL)",
                    [],
                )
                .expect("插入临时目录");
                let moved = conn
                    .execute(
                        "UPDATE entries SET dir_id=(SELECT id FROM dirs WHERE path='Z:\\__oml_moved__') \
                         WHERE id IN (SELECT id FROM entries WHERE dir_id=(SELECT id FROM dirs WHERE path=?1) LIMIT 1)",
                        rusqlite::params![root_text],
                    )
                    .expect("移动条目");
                assert_eq!(moved, 1, "应移动一条待删条目");
            }
        })));

    let entries_before: i64 = db_connection(&data_dir)
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("统计删除前条目");
    let (removed_entries, _removed_dirs) = index
        .remove_subtree(&path_string(&root))
        .expect("remove_subtree");
    index.set_delete_before_statement_hook_for_test(None);
    let entries_after: i64 = db_connection(&data_dir)
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("统计删除后条目");

    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "5200 行应分批删除并至少触发两次计数后钩子，实际 {}",
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(
        removed_entries,
        usize::try_from(entries_before - entries_after).expect("差值应为非负"),
        "分批删除返回的条目数应与实际删除的行数一致"
    );
}

#[test]
fn wal_autocheckpoint_zero_during_scan_and_restored_after() {
    let temp = TempDir::new("wal");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    write_file(&root.join("sub").join("b.txt"));
    write_file(&root.join("sub").join("c.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    assert_eq!(
        index.wal_autocheckpoint_for_test(),
        Some(1000),
        "打开后默认 wal_autocheckpoint 应为 1000"
    );

    let observed = Arc::new(Mutex::new(Vec::<Option<i64>>::new()));
    let sink = Arc::clone(&observed);
    let hook_index = Arc::clone(&index);
    index.set_enum_hook_for_test(Some(Arc::new(move || {
        // 只记录本测试索引处于扫描中时的值；实例级钩子不会被并行测试覆盖。
        if let Some(value) = hook_index.scanning_wal_autocheckpoint_for_test() {
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(Some(value));
        }
    })));
    scan_full(&index);
    index.set_enum_hook_for_test(None);

    let seen = observed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(!seen.is_empty(), "扫描期间应至少枚举一个目录");
    assert!(
        seen.iter().all(|value| *value == Some(0)),
        "扫描期间 wal_autocheckpoint 应为 0：{seen:?}"
    );
    assert_eq!(
        index.wal_autocheckpoint_for_test(),
        Some(1000),
        "扫描结束后应恢复默认 wal_autocheckpoint"
    );
    let wal_path = data_dir.join(format!("{INDEX_FILENAME}-wal"));
    let wal_len = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
    assert_eq!(
        wal_len, 0,
        "扫描结束后 wal_checkpoint(TRUNCATE) 应使 WAL 为 0 字节"
    );
}

#[test]
fn scan_requested_persists_on_v3_db() {
    let temp = TempDir::new("scan-requested");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    assert!(!index.scan_requested());
    index.set_scan_requested(true).expect("设置 scan_requested");
    assert!(index.scan_requested());
    drop(index);

    let index = open_index(&data_dir, &root);
    assert!(index.scan_requested(), "重开后 scan_requested 应保持 true");
    let conn = db_connection(&data_dir);
    assert_eq!(meta_value(&conn, "scan_requested").as_deref(), Some("1"));
    index
        .set_scan_requested(false)
        .expect("清除 scan_requested");
    drop(index);

    let index = open_index(&data_dir, &root);
    assert!(!index.scan_requested(), "清除后重开应为 false");
}

fn file_paths(conn: &Connection) -> Vec<String> {
    snapshot_entries(conn)
        .into_iter()
        .filter(|entry| entry.2 == 0)
        .map(|entry| entry.1.to_lowercase())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn dir_paths(conn: &Connection) -> Vec<String> {
    snapshot_dirs(conn)
        .into_iter()
        .map(|dir| dir.1.to_lowercase())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[test]
fn prune_scan_matches_full_scan_after_deep_changes() {
    let temp = TempDir::new("prune-deep");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let fresh_dir = temp.path.join("freshdata");
    write_file(&root.join("a").join("b").join("c").join("one.txt"));
    write_file(&root.join("e1").join("e2").join("e3").join("two.txt"));
    write_file(&root.join("d1").join("d2").join("d3").join("three.txt"));
    write_file(&root.join("p").join("q").join("keep.txt"));
    write_file(&root.join("u").join("v").join("stay.txt"));

    let index = open_index(&data_dir, &root);
    scan_full(&index);
    let conn = db_connection(&data_dir);
    let entries_before = snapshot_entries(&conn);
    let dirs_before = snapshot_dirs(&conn);
    let changes_before = index.total_changes();

    // (a) 第 3 层目录新增文件（NTFS 只更新直接父目录 mtime）。
    write_file(&root.join("a").join("b").join("c").join("new.txt"));
    // (b) 第 2 层目录下新增嵌套目录 x\\y\\z。
    write_file(
        &root
            .join("p")
            .join("q")
            .join("x")
            .join("y")
            .join("z")
            .join("deep.txt"),
    );
    // (c) 删除第 3 层目录。
    fs::remove_dir_all(root.join("d1").join("d2").join("d3")).expect("删除 d3");
    // (d) 改名第 3 层目录。
    fs::rename(
        root.join("e1").join("e2").join("e3"),
        root.join("e1").join("e2").join("e3r"),
    )
    .expect("改名 e3");

    scan_prune(&index);
    let prune_changes = index.total_changes() - changes_before;

    // 另起临时库做全量扫描作为基准。
    let fresh = open_index(&fresh_dir, &root);
    scan_full(&fresh);
    let fresh_conn = db_connection(&fresh_dir);
    assert_eq!(
        file_paths(&conn),
        file_paths(&fresh_conn),
        "剪枝扫描后的文件集合应与全量扫描一致"
    );
    assert_eq!(
        dir_paths(&conn),
        dir_paths(&fresh_conn),
        "剪枝扫描后的目录集合应与全量扫描一致"
    );

    // 未变化的目录（u、u\\v）及其文件条目不得被改写。
    let entries_after = snapshot_entries(&conn);
    for entry in entries_before
        .iter()
        .filter(|entry| entry.1.to_lowercase().contains("\\u\\v\\"))
    {
        let after = entries_after
            .iter()
            .find(|candidate| candidate.1.eq_ignore_ascii_case(&entry.1))
            .expect("未变化文件应保留");
        assert_eq!(after, entry, "未变化目录的 entries 行不应被改写");
    }
    let dirs_after = snapshot_dirs(&conn);
    for dir in dirs_before.iter().filter(|dir| {
        dir.1.to_lowercase().ends_with("\\u") || dir.1.to_lowercase().ends_with("\\u\\v")
    }) {
        let after = dirs_after
            .iter()
            .find(|candidate| candidate.0 == dir.0)
            .expect("未变化目录行应保留");
        assert_eq!(after, dir, "未变化目录的 dirs 行不应被改写");
    }
    assert!(
        prune_changes < 100,
        "剪枝扫描只应写入 meta 与变化目录，实际改动 {prune_changes} 行"
    );
}
