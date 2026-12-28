//! `src/indexer.rs` 的真文件系统冒烟、schema 兼容、并发与 rebuild 测试。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oml::indexer::{FileIndex, INDEX_FILENAME, IndexError, ScanProgress, ScanProgressCallback};
use rusqlite::Connection;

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

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn search(index: &FileIndex, query: &str, limit: usize) -> Vec<String> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_string).collect();
    index
        .search(&terms, limit)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

/// 等到进度报告已枚举条目数达到 `min_entries`（此时第一批已按组提交）后再阻塞回调。
fn blocking_callback_after_entries(
    min_entries: u64,
) -> (ScanProgressCallback, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let armed = Arc::new(AtomicBool::new(false));
    let callback: ScanProgressCallback = Arc::new(move |progress: ScanProgress| {
        if progress.entries >= min_entries && !armed.swap(true, Ordering::SeqCst) {
            let _ = started_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(10));
        }
    });
    (callback, started_rx, release_tx)
}

fn db_connection(data_dir: &Path) -> Connection {
    let conn = Connection::open(data_dir.join(INDEX_FILENAME)).expect("打开索引数据库");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置忙等待");
    conn
}

#[test]
fn indexer_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FileIndex>();
}

#[test]
fn schema_v3_dirs_entries_structure() {
    let temp = TempDir::new();
    let data_dir = temp.path.join("indexdata");
    let index = FileIndex::open(&data_dir, Some(&[]), &[], &[]).expect("打开索引");
    let conn = db_connection(&data_dir);
    let mut statement = conn
        .prepare(
            "SELECT type, name FROM sqlite_master \
             WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
        )
        .unwrap();
    let rows: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            ("index".to_string(), "idx_dirs_file_id".to_string()),
            ("index".to_string(), "idx_dirs_parent_name".to_string()),
            ("index".to_string(), "idx_entries_bucket_name".to_string()),
            ("index".to_string(), "idx_entries_dir_name".to_string()),
            ("index".to_string(), "idx_entries_name_cf".to_string()),
            ("table".to_string(), "dirs".to_string()),
            ("table".to_string(), "entries".to_string()),
            ("table".to_string(), "meta".to_string()),
        ]
    );
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 3);
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_lowercase(), "wal");
    type ColumnInfo = (i64, String, String, i64, Option<String>, i64);
    let table_columns = |table: &str| -> Vec<ColumnInfo> {
        let mut info = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        info.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    assert_eq!(
        table_columns("dirs"),
        vec![
            (0, "id".to_string(), "INTEGER".to_string(), 0, None, 1),
            (1, "path".to_string(), "TEXT".to_string(), 1, None, 0),
            (
                2,
                "parent_id".to_string(),
                "INTEGER".to_string(),
                0,
                None,
                0
            ),
            (3, "name".to_string(), "TEXT".to_string(), 1, None, 0),
            (
                4,
                "mtime".to_string(),
                "INTEGER".to_string(),
                1,
                Some("-1".to_string()),
                0
            ),
            (
                5,
                "created".to_string(),
                "INTEGER".to_string(),
                1,
                Some("0".to_string()),
                0
            ),
            (
                6,
                "file_id".to_string(),
                "TEXT".to_string(),
                1,
                Some("''".to_string()),
                0
            ),
        ]
    );
    assert_eq!(
        table_columns("entries"),
        vec![
            (0, "id".to_string(), "INTEGER".to_string(), 0, None, 1),
            (1, "dir_id".to_string(), "INTEGER".to_string(), 1, None, 0),
            (2, "name".to_string(), "TEXT".to_string(), 1, None, 0),
            (3, "is_dir".to_string(), "INTEGER".to_string(), 1, None, 0),
            (4, "bucket".to_string(), "TEXT".to_string(), 1, None, 0),
            (5, "name_cf".to_string(), "TEXT".to_string(), 1, None, 0),
            (
                6,
                "scan_id".to_string(),
                "INTEGER".to_string(),
                1,
                Some("0".to_string()),
                0
            ),
        ]
    );
    index.close(Some(Duration::from_secs(3)));
}

#[test]
fn schema_normalized_columns_and_scan_metadata() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("MixedCase.TXT"));
    let index =
        FileIndex::open(&data_dir, Some(&[path_string(&root)]), &[], &[]).expect("打开索引");
    index.start_scan(false, None).unwrap();
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    let conn = db_connection(&data_dir);
    let row: (String, String, String, i64, String, String, i64) = conn
        .query_row(
            "SELECT CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name \
             ELSE d.path || '\\' || e.name END, e.name, d.path, e.is_dir, e.bucket, \
             e.name_cf, e.scan_id \
             FROM entries e JOIN dirs d ON d.id = e.dir_id",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, path_string(&root.join("MixedCase.TXT")));
    assert_eq!(row.1, "MixedCase.TXT");
    assert_eq!(row.2, path_string(&root));
    assert_eq!(row.3, 0);
    assert_eq!(row.4, "m");
    assert_eq!(row.5, "mixedcase.txt");
    assert_eq!(row.6, 1);
    let last_errors: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key='last_errors'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let last_scan_errors: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key='last_scan_errors'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(last_errors, "0");
    assert_eq!(last_scan_errors, "0");
    index.close(Some(Duration::from_secs(3)));
}

#[test]
fn smoke_scan_search_exclude_and_incremental_updates() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("docs").join("年度报告.docx"));
    write_file(&root.join("docs").join("sub").join("report-final.txt"));
    write_file(&root.join("node_modules").join("pkg").join("secret.js"));
    let excluded_path = root.join("other").join("excluded_dir");
    write_file(&excluded_path.join("hidden.txt"));
    write_file(&root.join("other").join("visible.txt"));
    write_file(&root.join("readme.txt"));

    let index = FileIndex::open(
        &data_dir,
        Some(&[path_string(&root)]),
        &["node_modules".to_string()],
        &[path_string(&excluded_path)],
    )
    .expect("打开索引");
    let progress_calls = Arc::new(AtomicUsize::new(0));
    let progress_counter = Arc::clone(&progress_calls);
    let callback: ScanProgressCallback = Arc::new(move |progress| {
        progress_counter.fetch_add(1, Ordering::SeqCst);
        assert_eq!(progress.errors, 0);
        assert!(progress.entries >= progress.dirs + progress.files);
    });
    index.start_scan(false, Some(callback)).expect("启动扫描");
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    assert!(progress_calls.load(Ordering::SeqCst) >= 1);

    let stats = index.stats();
    assert!(!stats.scanning);
    assert_eq!(stats.errors, 0);
    assert_eq!(stats.last_scan_errors, 0);
    assert!(stats.last_scan_iso.is_some());
    // dirs: docs, docs\sub, other；files: 年度报告.docx, report-final.txt, visible.txt, readme.txt
    assert_eq!((stats.entries, stats.dirs, stats.files), (7, 3, 4));

    assert_eq!(search(&index, "年度 报告", 10), vec!["年度报告.docx"]);
    assert_eq!(search(&index, "report final", 10), vec!["report-final.txt"]);
    assert!(search(&index, "secret", 10).is_empty());
    assert!(search(&index, "hidden", 10).is_empty());
    assert!(search(&index, "node_modules", 10).is_empty());
    assert_eq!(search(&index, "readme", 10), vec!["readme.txt"]);

    assert!(index.is_path_excluded(&path_string(&root.join("node_modules").join("pkg"))));
    assert!(index.is_path_excluded(&path_string(&excluded_path.join("deeper"))));
    assert!(!index.is_path_excluded(&path_string(&root.join("other"))));
    assert!(!index.is_path_excluded(&path_string(&root.join("docs"))));

    // 新建文件后递增重扫父目录可搜到。
    let new_file = root.join("docs").join("new-file.txt");
    write_file(&new_file);
    let inserted = index.rescan_dir(&path_string(&root.join("docs"))).unwrap();
    assert_eq!(inserted, 3);
    assert_eq!(search(&index, "new", 10), vec!["new-file.txt"]);
    assert_eq!(index.stats().files, 5);

    // 删除文件后重扫父目录搜不到。
    fs::remove_file(&new_file).unwrap();
    index.rescan_dir(&path_string(&root.join("docs"))).unwrap();
    assert!(search(&index, "new", 10).is_empty());
    assert_eq!(index.stats().files, 4);

    // 重命名目录：移除旧子树并扫描新子树后旧路径消失、新路径可搜到且计数不变。
    let before_rename = index.stats();
    let old_sub = root.join("docs").join("sub");
    let new_sub = root.join("docs").join("renamed");
    fs::rename(&old_sub, &new_sub).unwrap();
    let (removed_entries, removed_dirs) = index.remove_subtree(&path_string(&old_sub)).unwrap();
    assert_eq!((removed_entries, removed_dirs), (2, 1));
    assert!(search(&index, "sub", 10).is_empty());
    let inserted = index.rescan_tree(&path_string(&new_sub)).unwrap();
    assert_eq!(inserted, 2);
    let after_rename = index.stats();
    assert_eq!(
        (after_rename.entries, after_rename.dirs, after_rename.files),
        (
            before_rename.entries,
            before_rename.dirs,
            before_rename.files
        )
    );
    assert_eq!(
        search(&index, "renamed", 10),
        vec!["renamed", "report-final.txt"]
    );
    let hits = index.search(&["report".to_string(), "final".to_string()], 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "report-final.txt");
    assert_eq!(hits[0].parent, path_string(&new_sub));

    assert!(index.close(Some(Duration::from_secs(5))));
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
    assert!(matches!(
        index.remove_subtree(&path_string(&root)),
        Err(IndexError::Closed)
    ));
    assert!(matches!(
        index.rescan_tree(&path_string(&root)),
        Err(IndexError::Closed)
    ));
    assert!(search(&index, "readme", 10).is_empty());
}

#[test]
fn concurrent_search_and_stats_during_scan_are_not_blocked() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("needle.txt"));
    for directory_index in 0..300 {
        for file_index in 0..10 {
            write_file(
                &root
                    .join(format!("group-{directory_index:02}"))
                    .join(format!("file-{directory_index:02}-{file_index:02}.txt")),
            );
        }
    }
    let index = Arc::new(
        FileIndex::open(&data_dir, Some(&[path_string(&root)]), &[], &[]).expect("打开索引"),
    );
    // 第一批（根 + 前 255 个子目录）提交后、扫描尚未结束时阻塞回调，验证搜索不被阻塞且可见已提交行。
    let (callback, started_rx, release_tx) = blocking_callback_after_entries(2900);
    index.start_scan(false, Some(callback)).unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("扫描未开始");

    let (result_tx, result_rx) = mpsc::channel();
    let index_for_thread = Arc::clone(&index);
    let received = std::thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let started = Instant::now();
            let hits = index_for_thread.search(&["needle".to_string()], 10);
            let stats = index_for_thread.stats();
            let elapsed = started.elapsed();
            let _ = result_tx.send((hits, stats, elapsed));
        });
        let received = result_rx.recv_timeout(Duration::from_secs(2));
        let _ = release_tx.send(());
        handle.join().expect("检索线程结束");
        received
    });
    let (hits, during_stats, elapsed) = received.expect("扫描进行中 search/stats 超过 2 秒未返回");
    assert!(elapsed < Duration::from_secs(2));
    assert!(during_stats.scanning);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "needle.txt");

    assert!(index.wait_idle(Some(Duration::from_secs(15))));
    let stats = index.stats();
    assert!(!stats.scanning);
    assert_eq!(stats.errors, 0);
    assert_eq!((stats.entries, stats.dirs, stats.files), (3301, 300, 3001));
}

#[test]
fn rebuild_full_scan_removes_previously_deleted_files() {
    let temp = TempDir::new();
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("gone.txt"));
    write_file(&root.join("keep.txt"));
    let index =
        FileIndex::open(&data_dir, Some(&[path_string(&root)]), &[], &[]).expect("打开索引");
    index.start_scan(false, None).unwrap();
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    assert_eq!(search(&index, "gone", 10), vec!["gone.txt"]);

    fs::remove_file(root.join("gone.txt")).unwrap();
    write_file(&root.join("fresh.txt"));
    index.start_scan(true, None).unwrap();
    assert!(index.wait_idle(Some(Duration::from_secs(10))));
    assert!(search(&index, "gone", 10).is_empty());
    assert_eq!(search(&index, "fresh", 10), vec!["fresh.txt"]);
    assert_eq!(search(&index, "keep", 10), vec!["keep.txt"]);
    let stats = index.stats();
    assert_eq!((stats.entries, stats.dirs, stats.files), (2, 0, 2));
    index.close(Some(Duration::from_secs(3)));
}
