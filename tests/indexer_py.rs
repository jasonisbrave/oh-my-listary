//! 移植自 `tests/test_indexer.py` 的 25 个用例（`py_` 前缀）。
//!
//! Python 用例中 mock 的 `os.scandir` 在 Rust 里用临时目录真实文件系统替代：
//! 失败目录通过独占共享模式（share_mode=0）打开目录句柄制造真实枚举失败，
//! 阻塞扫描通过进度回调阻塞扫描线程实现。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oml::filesearch::FileHit;
use oml::indexer::{
    FileIndex, IndexError, IndexStats, ScanProgress, ScanProgressCallback, default_roots,
    is_reparse_point,
};
use rusqlite::{Connection, params};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-indexer-{}-{}",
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

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn open_index(
    data_dir: &Path,
    roots: Option<&[String]>,
    exclude_names: &[&str],
    exclude_paths: &[&str],
) -> FileIndex {
    let names = strings(exclude_names);
    let paths = strings(exclude_paths);
    FileIndex::open(data_dir, roots, &names, &paths).expect("打开索引")
}

fn index_for(root: &Path, data_dir: &Path) -> FileIndex {
    open_index(data_dir, Some(&[path_string(root)]), &[], &[])
}

fn scan(index: &FileIndex) {
    index.start_scan(true, None).expect("启动扫描");
    assert!(
        index.wait_idle(Some(Duration::from_secs(10))),
        "扫描未在 10 秒内完成"
    );
}

fn search(index: &FileIndex, query: &str, limit: usize) -> Vec<FileHit> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_string).collect();
    index.search(&terms, limit)
}

fn search_list(index: &FileIndex, terms: &[&str], limit: usize) -> Vec<FileHit> {
    let terms: Vec<String> = terms.iter().map(|term| term.to_string()).collect();
    index.search(&terms, limit)
}

fn names(hits: &[FileHit]) -> Vec<String> {
    hits.iter().map(|hit| hit.name.clone()).collect()
}

fn name_set(hits: &[FileHit]) -> std::collections::HashSet<String> {
    hits.iter().map(|hit| hit.name.clone()).collect()
}

fn db_connection(data_dir: &Path) -> Connection {
    let conn = Connection::open(data_dir.join("index.sqlite3")).expect("打开索引数据库");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置忙等待");
    conn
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
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
            .open(path)
            .expect("独占打开目录句柄");
        Self { _file: file }
    }
}

fn blocking_callback() -> (ScanProgressCallback, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let first = Arc::new(AtomicBool::new(true));
    let callback: ScanProgressCallback = Arc::new(move |_progress: ScanProgress| {
        if first.swap(false, Ordering::SeqCst) {
            let _ = started_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(10));
        }
    });
    (callback, started_rx, release_tx)
}

#[test]
fn py_test_scan_and_search_words_chinese_multiword() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("docs").join("年度报告.docx"));
    write_file(&root.join("docs").join("report-final.txt"));
    write_file(&root.join("docs").join("sub").join("月度报告.md"));
    write_file(&root.join("src").join("main.py"));
    fs::create_dir_all(root.join("报告目录")).unwrap();

    let index = index_for(&root, &data_dir);
    scan(&index);
    let stats = index.stats();
    assert!(!stats.scanning);
    assert_eq!(stats.errors, 0);
    assert!(stats.last_scan_iso.is_some());
    assert_eq!((stats.entries, stats.dirs, stats.files), (8, 4, 4));

    assert_eq!(
        name_set(&search(&index, "报告", 10)),
        ["年度报告.docx", "月度报告.md", "报告目录"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(
        names(&search(&index, "年度 报告", 10)),
        vec!["年度报告.docx"]
    );
    assert_eq!(
        names(&search(&index, "report", 10)),
        vec!["report-final.txt"]
    );
    assert_eq!(
        names(&search(&index, "REPORT", 10)),
        vec!["report-final.txt"]
    );
    assert_eq!(names(&search(&index, "docx", 10)), vec!["年度报告.docx"]);
    let dir_hit = &search(&index, "报告目录", 5)[0];
    assert!(dir_hit.is_dir);
    assert_eq!(dir_hit.parent, path_string(&root));
    // 空查询/无结果/limit=0
    assert!(search(&index, "", 10).is_empty());
    assert!(search(&index, "   ", 10).is_empty());
    assert!(search(&index, "不存在的词", 10).is_empty());
    assert!(search(&index, "报告", 0).is_empty());
}

#[test]
fn py_test_search_limit_and_term_order_independent() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("alpha-beta.txt"));
    write_file(&root.join("beta-alpha.txt"));
    write_file(&root.join("alpha.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    let first = names(&search(&index, "alpha beta", 10));
    let second = names(&search(&index, "beta alpha", 10));
    assert_eq!(first, second);
    assert_eq!(
        first
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>(),
        ["alpha-beta.txt", "beta-alpha.txt"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(names(&search(&index, "alpha beta", 1)), first[..1]);
    assert_eq!(names(&search_list(&index, &["ALPHA", "beta"], 10)), first);
}

#[test]
fn py_test_like_wildcards_escaped() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("100%_done.txt"));
    write_file(&root.join("a_b.txt"));
    write_file(&root.join("plain.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    assert_eq!(names(&search(&index, "100%", 10)), vec!["100%_done.txt"]);
    assert_eq!(names(&search(&index, "a_b", 10)), vec!["a_b.txt"]);
    assert_eq!(
        name_set(&search(&index, "_", 10)),
        ["100%_done.txt", "a_b.txt"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(names(&search(&index, "%", 10)), vec!["100%_done.txt"]);
}

#[test]
fn py_test_exclude_names_and_paths() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("keep").join("a.txt"));
    write_file(&root.join("node_modules").join("x.js"));
    write_file(&root.join("sub").join("NODE_MODULES").join("y.js"));
    write_file(&root.join("skipme").join("s.txt"));
    write_file(&root.join("keep").join("skipme").join("z.txt"));
    write_file(&root.join("keepish").join("w.txt"));
    write_file(&root.join("other").join("b.txt"));
    write_file(&root.join("keep").join("node_modules"));

    let skipme = path_string(&root.join("skipme"));
    let keep_skipme = path_string(&root.join("keep").join("skipme"));
    let other = path_string(&root.join("other"));
    let index = open_index(
        &data_dir,
        Some(&[path_string(&root)]),
        &["Node_Modules"],
        &[&skipme, &keep_skipme, &other],
    );
    scan(&index);
    let all_names = name_set(&search(&index, "a b w x y z s", 100));
    assert_eq!(names(&search(&index, "a.txt", 10)), vec!["a.txt"]);
    assert_eq!(
        names(&search(&index, "node_modules", 10)),
        vec!["node_modules"]
    );
    assert_eq!(names(&search(&index, "w.txt", 10)), vec!["w.txt"]);
    assert!(search(&index, "b.txt", 10).is_empty());
    assert!(search(&index, "y.js", 10).is_empty());
    assert!(search(&index, "s.txt", 10).is_empty());
    assert!(search(&index, "z.txt", 10).is_empty());
    assert!(all_names.is_empty());
}

#[test]
fn py_test_reparse_point_predicate() {
    assert!(!is_reparse_point(0));
    assert!(!is_reparse_point(0x10));
    assert!(is_reparse_point(0x400));
    assert!(is_reparse_point(0x410));
    assert!(!is_reparse_point(0x800));
}

#[test]
fn py_test_persistence_reopen_does_not_rescan() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("persist").join("记住我.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    let before = index.stats();
    index.close(Some(Duration::from_secs(5)));

    let reopened = open_index(
        &data_dir,
        Some(&[path_string(&temp.path.join("unused"))]),
        &[],
        &[],
    );
    let after = reopened.stats();
    assert_eq!(after.entries, before.entries);
    assert_eq!(after.dirs, before.dirs);
    assert_eq!(after.files, before.files);
    assert_eq!(after.last_scan_iso, before.last_scan_iso);
    assert!(!after.scanning);
    assert_eq!(names(&search(&reopened, "记住我", 10)), vec!["记住我.txt"]);
    reopened.close(Some(Duration::from_secs(5)));
}

#[test]
fn py_test_rebuild_replaces_stale_entries() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("old.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    assert_eq!(names(&search(&index, "old", 10)), vec!["old.txt"]);
    fs::remove_file(root.join("old.txt")).unwrap();
    write_file(&root.join("new.txt"));
    index.start_scan(true, None).unwrap();
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    assert!(search(&index, "old", 10).is_empty());
    assert_eq!(names(&search(&index, "new", 10)), vec!["new.txt"]);
    assert_eq!(index.stats().files, 1);
}

#[test]
fn py_test_cancel_scan_leaves_consistent_state() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    for i in 0..5 {
        write_file(&root.join(format!("dir{i}")).join(format!("file{i}.txt")));
    }
    let index = index_for(&root, &data_dir);
    let (callback, started_rx, release_tx) = blocking_callback();
    index.start_scan(true, Some(callback)).unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("扫描未开始");
    index.cancel_scan();
    let _ = release_tx.send(());
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    let stats = index.stats();
    assert!(!stats.scanning);
    assert!(stats.last_scan_iso.is_none());
    let _ = search(&index, "file", 10);
    scan(&index);
    assert_eq!(index.stats().files, 5);
}

#[test]
fn py_test_default_roots_and_empty_roots_use_fixed_drives() {
    let roots = default_roots();
    assert!(!roots.is_empty());
    for root in &roots {
        let chars: Vec<char> = root.chars().collect();
        assert_eq!(chars.len(), 3);
        assert!(chars[0].is_ascii_uppercase());
        assert_eq!(chars[1], ':');
        assert_eq!(chars[2], '\\');
    }
    let temp = TempDir::new();
    for roots in [None, Some(&[][..])] {
        let data_dir = temp.path.join("indexdata");
        let index = FileIndex::open(&data_dir, roots, &[], &[]).expect("空 roots 打开索引");
        let stats = index.stats();
        assert_eq!(stats.entries, 0);
        assert!(!stats.scanning);
        index.close(Some(Duration::from_secs(3)));
    }
}

#[test]
fn py_test_scan_errors_on_missing_root_do_not_crash() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let missing = path_string(&temp.path.join("not-there"));
    fs::create_dir_all(&root).unwrap();
    let index = open_index(&data_dir, Some(&[path_string(&root), missing]), &[], &[]);
    scan(&index);
    let stats = index.stats();
    assert!(!stats.scanning);
    assert!(stats.errors >= 1);
    assert!(stats.last_scan_iso.is_some());
}

#[test]
fn py_test_full_scan_uses_new_scan_id_and_removes_old_rows_after_success() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("old.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    assert_eq!(names(&search(&index, "old", 10)), vec!["old.txt"]);

    fs::remove_file(root.join("old.txt")).unwrap();
    write_file(&root.join("new.txt"));

    let (callback, started_rx, release_tx) = blocking_callback();
    index.start_scan(true, Some(callback)).unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("全量扫描未开始");
    // 按组写差量：首个进度回调时根目录还在待写缓冲里，旧行尚未被整库清空。
    assert_eq!(names(&search(&index, "old", 10)), vec!["old.txt"]);
    assert!(search(&index, "new", 10).is_empty());
    assert!(index.stats().scanning);
    let _ = release_tx.send(());
    assert!(index.wait_idle(Some(Duration::from_secs(10))));

    assert!(search(&index, "old", 10).is_empty());
    assert_eq!(names(&search(&index, "new", 10)), vec!["new.txt"]);
    let conn = db_connection(&data_dir);
    let scan_value: String = conn
        .query_row("SELECT value FROM meta WHERE key='scan_id'", [], |row| {
            row.get(0)
        })
        .unwrap();
    let mut statement = conn
        .prepare("SELECT DISTINCT scan_id FROM entries")
        .unwrap();
    let scan_ids: Vec<i64> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(scan_value, "2");
    assert_eq!(scan_ids, vec![2]);
}

#[test]
fn py_test_rescan_dir_replaces_children_counts_and_scan_id() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let directory = root.join("dir");
    fs::create_dir_all(&root).unwrap();
    write_file(&directory.join("a.txt"));
    write_file(&directory.join("still.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    assert_eq!(index.stats().entries, 3);

    fs::remove_file(directory.join("a.txt")).unwrap();
    write_file(&directory.join("c.txt"));
    let inserted = index.rescan_dir(&path_string(&directory)).unwrap();
    assert_eq!(inserted, 2);
    assert!(search(&index, "a.txt", 10).is_empty());
    assert_eq!(names(&search(&index, "still", 10)), vec!["still.txt"]);
    assert_eq!(names(&search(&index, "c.txt", 10)), vec!["c.txt"]);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 1, 2));
    let conn = db_connection(&data_dir);
    let mut statement = conn
        .prepare(
            "SELECT DISTINCT e.scan_id FROM entries e JOIN dirs d ON d.id = e.dir_id WHERE d.path = ?1",
        )
        .unwrap();
    let scan_ids: Vec<i64> = statement
        .query_map(params![path_string(&directory)], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(scan_ids, vec![1]);
}

#[test]
fn py_test_rescan_dir_before_any_full_scan_uses_scan_id_zero() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let directory = root.join("early");
    fs::create_dir_all(&root).unwrap();
    write_file(&directory.join("x.txt"));
    let index = index_for(&root, &data_dir);
    let inserted = index.rescan_dir(&path_string(&directory)).unwrap();
    assert_eq!(inserted, 1);
    let conn = db_connection(&data_dir);
    let scan_id: i64 = conn
        .query_row(
            "SELECT e.scan_id FROM entries e JOIN dirs d ON d.id = e.dir_id \
             WHERE d.path = ?1 AND e.name = 'x.txt'",
            params![path_string(&directory)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(scan_id, 0);
}

#[test]
fn py_test_remove_subtree_removes_only_prefix_boundary() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("foo").join("bar").join("x.txt"));
    write_file(&root.join("foobar").join("y.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    assert_eq!(index.stats().entries, 5);

    let (removed_count, removed_dirs) = index
        .remove_subtree(&path_string(&root.join("foo")))
        .unwrap();
    assert_eq!((removed_count, removed_dirs), (3, 2));
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (2, 1, 1));
    assert!(search(&index, "x.txt", 10).is_empty());
    // 搜索分层后路径包含命中：foobar\y.txt 的路径含 bar。
    assert_eq!(names(&search(&index, "bar", 10)), vec!["foobar", "y.txt"]);
    assert_eq!(names(&search(&index, "y.txt", 10)), vec!["y.txt"]);
    assert_eq!(
        names(&search(&index, "foobar", 10)),
        vec!["foobar", "y.txt"]
    );
}

#[test]
fn py_test_rescan_tree_updates_counts_without_full_count_query() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let old = root.join("olddir");
    fs::create_dir_all(&root).unwrap();
    write_file(&old.join("sub").join("inside.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    assert_eq!(index.stats().entries, 3);

    let new = root.join("newdir");
    fs::rename(&old, &new).unwrap();
    index.remove_subtree(&path_string(&old)).unwrap();
    let inserted = index.rescan_tree(&path_string(&new)).unwrap();
    assert_eq!(inserted, 3);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (3, 2, 1));
    assert_eq!(
        names(&search(&index, "newdir", 10)),
        vec!["newdir", "inside.txt", "sub"]
    );
    assert_eq!(names(&search(&index, "inside", 10)), vec!["inside.txt"]);
}

#[test]
fn py_test_rescan_tree_restores_renamed_directory_root_and_children() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let old = root.join("olddir");
    fs::create_dir_all(&root).unwrap();
    write_file(&old.join("sub").join("inside.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    assert_eq!(index.stats().entries, 3);

    let new = root.join("newdir");
    fs::rename(&old, &new).unwrap();
    write_file(&new.join("added.txt"));
    index.remove_subtree(&path_string(&old)).unwrap();
    assert!(search(&index, "olddir", 10).is_empty());
    assert!(search(&index, "inside", 10).is_empty());

    index.rescan_tree(&path_string(&new)).unwrap();
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (4, 2, 2));
    assert_eq!(
        names(&search(&index, "newdir", 10)),
        vec!["newdir", "added.txt", "inside.txt", "sub"]
    );
    assert_eq!(names(&search(&index, "sub", 10)), vec!["sub", "inside.txt"]);
    let inside = search(&index, "inside", 10);
    assert_eq!(names(&inside), vec!["inside.txt"]);
    assert_eq!(inside[0].parent, path_string(&new.join("sub")));
}

#[test]
fn py_test_v1_database_is_rebuilt_to_v3_on_open() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    {
        let conn = Connection::open(data_dir.join("index.sqlite3")).unwrap();
        conn.execute_batch(
            "CREATE TABLE entries (path TEXT PRIMARY KEY, name TEXT NOT NULL);\
             INSERT INTO entries (path, name) VALUES ('C:\\\\fake', 'fake');\
             PRAGMA user_version=1;",
        )
        .unwrap();
    }

    let index = index_for(&root, &data_dir);
    let stats = index.stats();
    assert_eq!(stats.entries, 0);
    {
        let conn = db_connection(&data_dir);
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 3);
        let mut statement = conn.prepare("PRAGMA table_info(entries)").unwrap();
        let columns: Vec<String> = statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(columns.iter().any(|column| column == "scan_id"));
    }
    write_file(&root.join("after.txt"));
    scan(&index);
    assert_eq!(names(&search(&index, "after", 10)), vec!["after.txt"]);
    index.close(Some(Duration::from_secs(5)));
}

#[test]
fn py_test_stats_reads_memory_counts_without_count_query() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("one.txt"));
    write_file(&root.join("sub").join("two.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    let expected = index.stats();
    assert_eq!((expected.entries, expected.dirs, expected.files), (3, 1, 2));
    // 计数在内存中维护：重复读取结果一致，不依赖额外查询。
    for _ in 0..3 {
        let stats: IndexStats = index.stats();
        assert_eq!(stats.entries, expected.entries);
        assert_eq!(stats.dirs, expected.dirs);
        assert_eq!(stats.files, expected.files);
    }
}

#[test]
fn py_test_rescan_dir_failure_keeps_old_rows_and_raises() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let subdir = root.join("sub");
    fs::create_dir_all(&root).unwrap();
    write_file(&subdir.join("old.txt"));
    write_file(&root.join("top.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    let before = index.stats();
    assert_eq!((before.entries, before.dirs, before.files), (3, 1, 2));

    {
        let _lock = DirLock::acquire(&subdir);
        let error = index
            .rescan_dir(&path_string(&subdir))
            .expect_err("失败目录应返回错误");
        assert!(matches!(error, IndexError::Rescan { .. }));
    }

    let after = index.stats();
    assert_eq!(
        (after.entries, after.dirs, after.files),
        (before.entries, before.dirs, before.files)
    );
    assert_eq!(names(&search(&index, "old", 10)), vec!["old.txt"]);
    assert_eq!(names(&search(&index, "top", 10)), vec!["top.txt"]);
}

#[test]
fn py_test_rescan_tree_partial_failure_keeps_failed_old_rows() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let tree = root.join("tree");
    let good = tree.join("good");
    let bad = tree.join("bad");
    fs::create_dir_all(&root).unwrap();
    write_file(&good.join("a.txt"));
    write_file(&bad.join("old.txt"));
    write_file(&bad.join("sub").join("old2.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    let before = index.stats();
    assert_eq!((before.entries, before.dirs, before.files), (7, 4, 3));

    fs::remove_file(good.join("a.txt")).unwrap();
    write_file(&good.join("new.txt"));
    fs::remove_file(bad.join("old.txt")).unwrap();
    write_file(&bad.join("newbad.txt"));

    let inserted = {
        let _lock = DirLock::acquire(&bad);
        index.rescan_tree(&path_string(&tree)).unwrap()
    };
    assert_eq!(inserted, 3);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (7, 4, 3));
    assert_eq!(
        name_set(&search(&index, "old", 10)),
        ["old.txt", "old2.txt"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(names(&search(&index, "new.txt", 10)), vec!["new.txt"]);
    assert!(search(&index, "newbad", 10).is_empty());
    assert!(search(&index, "a.txt", 10).is_empty());
}

#[test]
fn py_test_rescan_tree_root_failure_keeps_whole_tree() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let tree = root.join("tree");
    fs::create_dir_all(&root).unwrap();
    write_file(&tree.join("old.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    let before = index.stats();

    {
        let _lock = DirLock::acquire(&tree);
        let error = index
            .rescan_tree(&path_string(&tree))
            .expect_err("根目录失败应返回错误");
        assert!(matches!(error, IndexError::Rescan { .. }));
    }

    let after = index.stats();
    assert_eq!(
        (after.entries, after.dirs, after.files),
        (before.entries, before.dirs, before.files)
    );
    assert_eq!(names(&search(&index, "tree", 10)), vec!["tree", "old.txt"]);
    assert_eq!(names(&search(&index, "old", 10)), vec!["old.txt"]);
}

#[test]
fn py_test_rescan_tree_success_uses_latest_scan_id() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let tree = root.join("tree");
    fs::create_dir_all(&root).unwrap();
    write_file(&tree.join("a.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    fs::remove_file(tree.join("a.txt")).unwrap();
    write_file(&tree.join("b.txt"));
    index.close(Some(Duration::from_secs(5)));
    {
        let conn = db_connection(&data_dir);
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('scan_id', '7')",
            [],
        )
        .unwrap();
    }
    let index = index_for(&root, &data_dir);
    index.rescan_tree(&path_string(&tree)).unwrap();
    assert!(search(&index, "a.txt", 10).is_empty());
    assert_eq!(names(&search(&index, "b", 10)), vec!["b.txt"]);
    let conn = db_connection(&data_dir);
    let mut statement = conn.prepare("SELECT scan_id FROM entries").unwrap();
    let ids: std::collections::HashSet<i64> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    // 未变化的子树根行保留原扫描号 1，只给新增的 b.txt 写入当前扫描号 7。
    assert_eq!(ids, [1, 7].into_iter().collect());
}

#[test]
fn py_test_full_scan_failure_preserves_failed_dir_rows_until_next_success() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    let bad = root.join("bad");
    let good = root.join("good");
    fs::create_dir_all(&root).unwrap();
    write_file(&bad.join("old.txt"));
    write_file(&bad.join("sub").join("old2.txt"));
    write_file(&good.join("keep.txt"));
    let index = index_for(&root, &data_dir);
    scan(&index);
    let initial = index.stats();
    assert_eq!((initial.entries, initial.dirs, initial.files), (6, 3, 3));
    assert_eq!(initial.last_scan_errors, 0);

    fs::remove_file(bad.join("old.txt")).unwrap();
    fs::remove_file(bad.join("sub").join("old2.txt")).unwrap();
    write_file(&good.join("new.txt"));
    {
        let _lock = DirLock::acquire(&bad);
        index.start_scan(true, None).unwrap();
        assert!(index.wait_idle(Some(Duration::from_secs(10))));
    }

    let stats = index.stats();
    assert_eq!(stats.last_scan_errors, 1);
    assert_eq!((stats.entries, stats.dirs, stats.files), (7, 3, 4));
    assert!(stats.last_scan_iso.is_some());
    assert!(stats.errors >= 1);
    assert_eq!(
        name_set(&search(&index, "old", 10)),
        ["old.txt", "old2.txt"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(names(&search(&index, "new", 10)), vec!["new.txt"]);
    {
        let conn = db_connection(&data_dir);
        let mut statement = conn
            .prepare(
                "SELECT e.scan_id FROM entries e JOIN dirs d ON d.id = e.dir_id \
                 WHERE CASE WHEN substr(d.path,-1)='\\' THEN d.path || e.name ELSE d.path || '\\' || e.name END LIKE ?1",
            )
            .unwrap();
        let pattern = format!("{}\\bad\\%", path_string(&root));
        let scan_ids: Vec<i64> = statement
            .query_map(params![pattern], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(scan_ids.contains(&1));
        let meta_value: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='last_scan_errors'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(meta_value, "1");
    }

    // 下一次成功的全量扫描清掉保留的旧行并重置 last_scan_errors。
    index.start_scan(true, None).unwrap();
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    let stats = index.stats();
    assert_eq!(stats.last_scan_errors, 0);
    assert!(search(&index, "old", 10).is_empty());
    assert_eq!((stats.entries, stats.dirs, stats.files), (5, 3, 2));
    assert_eq!(names(&search(&index, "keep", 10)), vec!["keep.txt"]);
    assert_eq!(names(&search(&index, "new", 10)), vec!["new.txt"]);
}

#[test]
fn py_test_start_scan_is_bounded_when_old_thread_stuck_in_scandir() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("a.txt"));
    let index = index_for(&root, &data_dir);
    let (callback, started_rx, release_tx) = blocking_callback();
    index.start_scan(false, Some(callback)).unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("旧扫描未开始");

    let started = Instant::now();
    index.start_scan(false, None).expect("重入扫描");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "start_scan 阻塞过久：{elapsed:?}"
    );
    let _ = release_tx.send(());
    assert!(index.wait_idle(Some(Duration::from_secs(5))));
    assert_eq!(names(&search(&index, "a.txt", 10)), vec!["a.txt"]);
}

#[test]
fn py_test_close_timeout_returns_false_and_worker_fails_safely() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    fs::create_dir_all(&root).unwrap();
    write_file(&root.join("a.txt"));
    let index = index_for(&root, &data_dir);
    let (callback, started_rx, release_tx) = blocking_callback();
    index.start_scan(false, Some(callback)).unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("扫描未开始");

    let started = Instant::now();
    let closed = index.close(Some(Duration::from_millis(100)));
    let elapsed = started.elapsed();
    assert!(!closed);
    assert!(
        elapsed < Duration::from_secs(1),
        "close 阻塞过久：{elapsed:?}"
    );
    let stats = index.stats();
    assert!(!stats.scanning);
    assert!(matches!(
        index.start_scan(false, None),
        Err(IndexError::Closed)
    ));
    assert!(matches!(
        index.rescan_dir(&path_string(&root)),
        Err(IndexError::Closed)
    ));
    let _ = release_tx.send(());
    assert!(index.wait_idle(Some(Duration::from_secs(2))));
}
