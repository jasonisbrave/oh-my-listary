//! known-issues #4 Round 2：精确路径增量同步（`MaintOp::SyncEntry`）与服务层按
//! 磁盘 stat 分类的条目处理（`batch.entries`）测试。
//!
//! 契约覆盖：
//! - C1 合并器记录精确路径（`entries`），不再登记父目录；
//! - C2 `SyncEntry` 文件/目录 upsert、删除、目录整树枚举与改名覆盖；
//! - C3 父目录未知时返回 `fallback`；
//! - C4 `has_dir`；
//! - C5 服务层分类（含 `~` 名回退父目录枚举）；
//! - C6 扫描中整批放回、整批失败放回、溢出根重扫；
//! - C7 分类后路径变成目录的竞态可被索引且无错误。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::IndexService;
use oml::indexer::{
    ENUM_HOOK, FileIndex, INDEX_FILENAME, IndexError, IndexTestHook, MaintOp, MaintOutcome,
};
use rusqlite::Connection;

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-entry-sync-{}-{tag}-{sequence}",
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

fn search_names(index: &FileIndex, query: &str, limit: usize) -> Vec<String> {
    index
        .search(&[query.to_string()], limit)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

fn sync_entry(index: &FileIndex, path: &Path) -> MaintOutcome {
    index
        .run_maintenance(&[MaintOp::SyncEntry(path_string(path))])
        .expect("run_maintenance")
}

fn db_connection(data_dir: &Path) -> Connection {
    let conn = Connection::open(data_dir.join(INDEX_FILENAME)).expect("打开索引数据库");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("设置忙等待");
    conn
}

fn meta_value(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
        row.get::<_, String>(0)
    })
    .ok()
}

/// 断言 meta 计数、`stats()` 与数据库实际行数三者一致。
fn assert_counts_consistent(index: &FileIndex, data_dir: &Path) {
    let conn = db_connection(data_dir);
    let entries: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("统计 entries");
    let dirs: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries WHERE is_dir = 1", [], |row| {
            row.get(0)
        })
        .expect("统计 dirs");
    let files: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries WHERE is_dir = 0", [], |row| {
            row.get(0)
        })
        .expect("统计 files");
    let meta_entries: i64 = meta_value(&conn, "count_entries")
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    let meta_dirs: i64 = meta_value(&conn, "count_dirs")
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    let meta_files: i64 = meta_value(&conn, "count_files")
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    assert_eq!(
        (meta_entries, meta_dirs, meta_files),
        (entries, dirs, files),
        "meta 计数应与数据库实际行数一致"
    );
    let stats = index.stats();
    assert_eq!(
        (stats.entries, stats.dirs, stats.files),
        (entries, dirs, files),
        "stats 应与数据库实际行数一致"
    );
}

struct HookGuard {
    slot: &'static Mutex<Option<IndexTestHook>>,
}

impl HookGuard {
    fn install(slot: &'static Mutex<Option<IndexTestHook>>, hook: IndexTestHook) -> Self {
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
        Self { slot }
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        *self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// 可阻塞的枚举钩子：第一次触发时置位 entered 并等待 release。
struct BlockingHook {
    state: Arc<(Mutex<(bool, bool)>, Condvar)>,
    _guard: HookGuard,
}

impl BlockingHook {
    fn install() -> Self {
        let state = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let hook_state = Arc::clone(&state);
        let guard = HookGuard::install(
            &ENUM_HOOK,
            Arc::new(move || {
                let (lock, cvar) = &*hook_state;
                let mut pair = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                pair.0 = true;
                cvar.notify_all();
                while !pair.1 {
                    pair = cvar
                        .wait(pair)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }),
        );
        Self {
            state,
            _guard: guard,
        }
    }

    fn wait_entered(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.state;
        let pair = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (pair, _) = cvar
            .wait_timeout_while(pair, timeout, |pair| !pair.0)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pair.0
    }

    fn release(&self) {
        let (lock, cvar) = &*self.state;
        let mut pair = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        pair.1 = true;
        cvar.notify_all();
    }
}

// ---------------------------------------------------------------------------
// 索引层：MaintOp::SyncEntry
// ---------------------------------------------------------------------------

#[test]
fn sync_entry_file_create_update_delete() {
    let _lock = lock_tests();
    let temp = TempDir::new("file-crud");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    let index = open_index(&data_dir, &root);
    scan_full(&index);

    let b = root.join("b.txt");
    write_file(&b);
    let outcome = sync_entry(&index, &b);
    assert_eq!(outcome.done, vec![path_string(&b)]);
    assert!(outcome.failed.is_empty());
    assert!(search_names(&index, "b.txt", 10).contains(&"b.txt".to_string()));
    assert_counts_consistent(&index, &data_dir);

    fs::write(&b, b"longer content").expect("更新文件");
    let outcome = sync_entry(&index, &b);
    assert_eq!(outcome.done, vec![path_string(&b)]);
    let conn = db_connection(&data_dir);
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM entries e JOIN dirs d ON d.id = e.dir_id \
             WHERE d.path = ?1 AND e.name = 'b.txt' COLLATE NOCASE",
            [path_string(&root)],
            |row| row.get(0),
        )
        .expect("统计 b.txt 行数");
    assert_eq!(rows, 1, "更新文件应就地 upsert，不产生重复行");
    drop(conn);
    assert_counts_consistent(&index, &data_dir);

    fs::remove_file(&b).expect("删除文件");
    sync_entry(&index, &b);
    assert!(!search_names(&index, "b.txt", 10).contains(&"b.txt".to_string()));
    assert_counts_consistent(&index, &data_dir);
}

#[test]
fn sync_entry_file_rename_and_cross_dir_move() {
    let _lock = lock_tests();
    let temp = TempDir::new("file-move");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("dir1").join("a.txt"));
    write_file(&root.join("dir2").join("keep.txt"));
    let index = open_index(&data_dir, &root);
    scan_full(&index);

    let old = root.join("dir1").join("a.txt");
    let renamed = root.join("dir1").join("c.txt");
    fs::rename(&old, &renamed).expect("同目录改名");
    index
        .run_maintenance(&[
            MaintOp::SyncEntry(path_string(&old)),
            MaintOp::SyncEntry(path_string(&renamed)),
        ])
        .expect("同步改名");
    let names = search_names(&index, "a.txt", 10);
    assert!(!names.contains(&"a.txt".to_string()));
    assert!(search_names(&index, "c.txt", 10).contains(&"c.txt".to_string()));

    let moved = root.join("dir2").join("c.txt");
    fs::rename(&renamed, &moved).expect("跨目录移动");
    index
        .run_maintenance(&[
            MaintOp::SyncEntry(path_string(&renamed)),
            MaintOp::SyncEntry(path_string(&moved)),
        ])
        .expect("同步移动");
    let hits: Vec<_> = index
        .search(&["c.txt".to_string()], 10)
        .into_iter()
        .map(|hit| (hit.parent, hit.name))
        .collect();
    assert_eq!(hits.len(), 1, "移动后只应有一行：{hits:?}");
    assert_eq!(hits[0].1, "c.txt");
    assert!(
        hits[0].0.ends_with("dir2"),
        "应位于 dir2 下：{:?}",
        hits[0].0
    );
    assert_counts_consistent(&index, &data_dir);
}

#[test]
fn sync_entry_directory_create_rename_move_delete() {
    let _lock = lock_tests();
    let temp = TempDir::new("dir-ops");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("other").join("o.txt"));
    let index = open_index(&data_dir, &root);
    scan_full(&index);

    let d1 = root.join("d1");
    write_file(&d1.join("d2").join("f.txt"));
    let outcome = sync_entry(&index, &d1);
    assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
    assert!(search_names(&index, "f.txt", 10).contains(&"f.txt".to_string()));
    assert!(index.has_dir(&path_string(&d1)));
    assert!(index.has_dir(&path_string(&d1.join("d2"))));
    assert_counts_consistent(&index, &data_dir);

    // 同父改名。
    let d1r = root.join("d1r");
    fs::rename(&d1, &d1r).expect("同父改名");
    index
        .run_maintenance(&[
            MaintOp::SyncEntry(path_string(&d1)),
            MaintOp::SyncEntry(path_string(&d1r)),
        ])
        .expect("同步同父改名");
    assert!(!index.has_dir(&path_string(&d1)));
    assert!(index.has_dir(&path_string(&d1r)));
    let hits: Vec<_> = index
        .search(&["f.txt".to_string()], 10)
        .into_iter()
        .map(|hit| hit.parent)
        .collect();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert!(hits[0].ends_with("d1r\\d2"), "旧路径应消失：{hits:?}");
    assert_counts_consistent(&index, &data_dir);

    // 跨父移动。
    let moved = root.join("other").join("d1m");
    fs::rename(&d1r, &moved).expect("跨父移动");
    index
        .run_maintenance(&[
            MaintOp::SyncEntry(path_string(&d1r)),
            MaintOp::SyncEntry(path_string(&moved)),
        ])
        .expect("同步跨父移动");
    let hits: Vec<_> = index
        .search(&["f.txt".to_string()], 10)
        .into_iter()
        .map(|hit| hit.parent)
        .collect();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert!(hits[0].ends_with("other\\d1m\\d2"), "{hits:?}");
    assert_counts_consistent(&index, &data_dir);

    // 删除目录。
    fs::remove_dir_all(&moved).expect("删除目录");
    sync_entry(&index, &moved);
    assert!(!index.has_dir(&path_string(&moved)));
    assert!(!search_names(&index, "f.txt", 10).contains(&"f.txt".to_string()));
    assert_counts_consistent(&index, &data_dir);
}

#[test]
fn sync_entry_directory_rename_over_stale_indexed_dir_clears_children() {
    let _lock = lock_tests();
    let temp = TempDir::new("dir-overwrite");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("d1").join("f1.txt"));
    write_file(&root.join("d2").join("f2.txt"));
    let index = open_index(&data_dir, &root);
    scan_full(&index);

    // d2 在磁盘上已删除但索引中仍保留旧行（例如事件丢失）；随后把 d1 改名到 d2。
    fs::remove_dir_all(root.join("d2")).expect("删除 d2");
    fs::rename(root.join("d1"), root.join("d2")).expect("d1 改名到 d2");
    let d2 = root.join("d2");
    let outcome = sync_entry(&index, &d2);
    assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
    let f2 = search_names(&index, "f2.txt", 10);
    assert!(f2.is_empty(), "陈旧子项 f2.txt 不应残留：{f2:?}");
    let f1 = search_names(&index, "f1.txt", 10);
    assert_eq!(f1, vec!["f1.txt".to_string()]);
    assert_counts_consistent(&index, &data_dir);
}

#[test]
fn sync_entry_parent_unknown_returns_fallback_and_has_dir() {
    let _lock = lock_tests();
    let temp = TempDir::new("fallback");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("known").join("k.txt"));
    let index = open_index(&data_dir, &root);
    scan_full(&index);

    assert!(index.has_dir(&path_string(&root)));
    assert!(index.has_dir(&path_string(&root.join("known"))));
    assert!(!index.has_dir(&path_string(&root.join("unknown"))));

    let orphan = root.join("unknown").join("child").join("x.txt");
    write_file(&orphan);
    let outcome = sync_entry(&index, &orphan);
    assert_eq!(outcome.fallback, vec![path_string(&orphan)]);
    assert!(outcome.done.is_empty());
    assert!(outcome.failed.is_empty());
    assert!(!index.has_dir(&path_string(&root.join("unknown"))));
    assert!(!search_names(&index, "x.txt", 10).contains(&"x.txt".to_string()));
    assert_counts_consistent(&index, &data_dir);
}

#[test]
fn sync_entry_path_type_changes_between_file_and_directory() {
    let _lock = lock_tests();
    let temp = TempDir::new("type-change");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    let index = open_index(&data_dir, &root);
    scan_full(&index);

    // 文件 → 目录。
    let target = root.join("a.txt");
    fs::remove_file(&target).expect("删除文件");
    write_file(&target.join("inner.txt"));
    sync_entry(&index, &target);
    assert!(index.has_dir(&path_string(&target)));
    assert!(search_names(&index, "inner.txt", 10).contains(&"inner.txt".to_string()));
    assert_counts_consistent(&index, &data_dir);

    // 目录 → 文件。
    fs::remove_dir_all(&target).expect("删除目录");
    fs::write(&target, b"now a file").expect("写回文件");
    sync_entry(&index, &target);
    assert!(!index.has_dir(&path_string(&target)));
    assert!(!search_names(&index, "inner.txt", 10).contains(&"inner.txt".to_string()));
    assert!(search_names(&index, "a.txt", 10).contains(&"a.txt".to_string()));
    assert_counts_consistent(&index, &data_dir);
}

#[test]
fn sync_entry_while_scanning_returns_scanning_and_succeeds_after() {
    let _lock = lock_tests();
    let temp = TempDir::new("scanning");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("indexdata");
    write_file(&root.join("a.txt"));
    let index = open_index(&data_dir, &root);
    scan_full(&index);

    let blocker = BlockingHook::install();
    index.start_scan(true, None).expect("启动全量扫描");
    assert!(
        blocker.wait_entered(Duration::from_secs(10)),
        "扫描应进入枚举"
    );
    let new_file = root.join("new.txt");
    write_file(&new_file);
    let result = index.run_maintenance(&[MaintOp::SyncEntry(path_string(&new_file))]);
    assert!(
        matches!(result, Err(IndexError::Scanning)),
        "扫描期间维护应返回 Scanning：{result:?}"
    );
    blocker.release();
    drop(blocker);
    assert!(index.wait_idle(Some(Duration::from_secs(20))));
    assert!(search_names(&index, "new.txt", 10).contains(&"new.txt".to_string()));
    assert_counts_consistent(&index, &data_dir);
}

// ---------------------------------------------------------------------------
// 服务层：batch.entries 分类、回退、放回与竞态
// ---------------------------------------------------------------------------

fn builtin(root: &Path) -> BuiltinConfig {
    BuiltinConfig {
        roots: vec![path_string(root)],
        exclude_names: Vec::new(),
        exclude_paths: Vec::new(),
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F) -> bool {
    let started = Instant::now();
    loop {
        if predicate() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

fn service_has(service: &IndexService, name: &str) -> bool {
    service
        .search(&[name.to_string()], 20)
        .into_iter()
        .any(|hit| hit.name == name)
}

fn started_service(temp: &TempDir, root: &Path) -> Arc<IndexService> {
    let data = temp.path.join("data");
    fs::create_dir_all(&data).expect("创建数据目录");
    let service = Arc::new(IndexService::new(&builtin(root), &data));
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(20)),
        "初始扫描未完成"
    );
    service
}

fn counting_hook() -> (Arc<AtomicUsize>, HookGuard) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let guard = HookGuard::install(
        &ENUM_HOOK,
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    (count, guard)
}

#[test]
fn service_file_changes_are_synced_without_enumeration() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-file");
    let root = temp.path.join("root");
    write_file(&root.join("seed.txt"));
    fs::create_dir_all(root.join("sub")).expect("创建子目录");
    write_file(&root.join("sub").join("sub-seed.txt"));
    let service = started_service(&temp, &root);
    let (enumerations, _guard) = counting_hook();

    let created = root.join("created.txt");
    write_file(&created);
    assert!(
        wait_until(Duration::from_secs(10), || {
            service_has(&service, "created.txt")
        }),
        "新建文件应被检索到"
    );

    let renamed = root.join("renamed.txt");
    fs::rename(&created, &renamed).expect("同目录改名");
    assert!(
        wait_until(Duration::from_secs(10), || {
            service_has(&service, "renamed.txt") && !service_has(&service, "created.txt")
        }),
        "改名后旧名消失新名可检索"
    );

    let moved = root.join("sub").join("renamed.txt");
    fs::rename(&renamed, &moved).expect("跨目录移动");
    assert!(
        wait_until(Duration::from_secs(10), || {
            service
                .search(&["renamed.txt".to_string()], 20)
                .into_iter()
                .any(|hit| hit.name == "renamed.txt" && hit.parent.ends_with("sub"))
                && !service
                    .search(&["renamed.txt".to_string()], 20)
                    .iter()
                    .any(|hit| hit.parent == path_string(&root))
        }),
        "跨目录移动后应位于 sub 下"
    );

    fs::remove_file(&moved).expect("删除文件");
    assert!(
        wait_until(Duration::from_secs(10), || {
            !service_has(&service, "renamed.txt")
        }),
        "删除后不应再被检索到"
    );

    assert_eq!(
        enumerations.load(Ordering::SeqCst),
        0,
        "正常文件变化不应枚举任何目录"
    );
    let status = service.status();
    assert_eq!(status.errors, 0);
    service.shutdown();
}

#[test]
fn service_directory_changes_index_recursively_and_disappear() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-dir");
    let root = temp.path.join("root");
    write_file(&root.join("seed.txt"));
    let service = started_service(&temp, &root);
    let (enumerations, _guard) = counting_hook();

    let tree = root.join("tree");
    write_file(&tree.join("nested").join("leaf.txt"));
    assert!(
        wait_until(Duration::from_secs(10), || {
            service_has(&service, "leaf.txt") && service_has(&service, "nested")
        }),
        "新建目录树应递归入索引"
    );
    assert!(
        enumerations.load(Ordering::SeqCst) >= 1,
        "新目录应枚举其子树"
    );

    let renamed = root.join("tree2");
    fs::rename(&tree, &renamed).expect("目录改名");
    assert!(
        wait_until(Duration::from_secs(10), || {
            service_has(&service, "leaf.txt") && service_has(&service, "tree2")
        }),
        "目录改名后新路径可检索"
    );
    let leaf_parents: Vec<_> = service
        .search(&["leaf.txt".to_string()], 20)
        .into_iter()
        .map(|hit| hit.parent)
        .collect();
    assert_eq!(leaf_parents.len(), 1, "旧路径不应残留：{leaf_parents:?}");
    assert!(leaf_parents[0].ends_with("tree2\\nested"));

    fs::remove_dir_all(&renamed).expect("删除目录树");
    assert!(
        wait_until(Duration::from_secs(10), || {
            !service_has(&service, "leaf.txt") && !service_has(&service, "tree2")
        }),
        "删除目录树后子树应消失"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn service_tilde_name_falls_back_to_parent_enumeration_once() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-tilde");
    let root = temp.path.join("root");
    write_file(&root.join("seed.txt"));
    let service = started_service(&temp, &root);
    let (enumerations, _guard) = counting_hook();

    write_file(&root.join("short~1.txt"));
    assert!(
        wait_until(Duration::from_secs(10), || {
            service_has(&service, "short~1.txt")
        }),
        "含 ~ 的文件名回退父目录枚举后应可检索"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            enumerations.load(Ordering::SeqCst) == 1
        }),
        "应恰好枚举父目录一次，实际 {}",
        enumerations.load(Ordering::SeqCst)
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(enumerations.load(Ordering::SeqCst), 1, "回退枚举不应重复");
    assert!(service.rescan_count_for_test() >= 1);
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn service_file_replaced_by_directory_is_indexed_without_errors() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-race");
    let root = temp.path.join("root");
    write_file(&root.join("seed.txt"));
    let service = started_service(&temp, &root);

    let target = root.join("race");
    write_file(&target);
    fs::remove_file(&target).expect("删除文件");
    write_file(&target.join("inner.txt"));
    assert!(
        wait_until(Duration::from_secs(10), || {
            service_has(&service, "inner.txt")
        }),
        "路径变成目录后应递归索引其子项"
    );
    let status = service.status();
    assert_eq!(status.errors, 0, "竞态不应记为错误");
    assert_eq!(service.consecutive_batch_failures(), 0);
    service.shutdown();
}

#[test]
fn service_scanning_requeues_entries_until_scan_finishes() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-scanning");
    let root = temp.path.join("root");
    write_file(&root.join("seed.txt"));
    let service = started_service(&temp, &root);

    let blocker = BlockingHook::install();
    service.rebuild().expect("启动重建扫描");
    assert!(
        blocker.wait_entered(Duration::from_secs(10)),
        "扫描应进入枚举"
    );

    write_file(&root.join("during-scan.txt"));
    assert!(
        wait_until(Duration::from_secs(10), || {
            service.coalescer_pending_count() > 0
        }),
        "扫描中条目应被放回合并器"
    );
    blocker.release();
    drop(blocker);

    assert!(
        wait_until(Duration::from_secs(20), || {
            !service.status().scanning && service_has(&service, "during-scan.txt")
        }),
        "扫描结束后放回的条目应生效"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn service_failed_batch_requeues_entries_and_retries() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-failed");
    let root = temp.path.join("root");
    write_file(&root.join("seed.txt"));
    let service = started_service(&temp, &root);
    service.set_batch_maintenance_failures_for_test(1);

    write_file(&root.join("retried.txt"));
    assert!(
        wait_until(Duration::from_secs(15), || {
            service_has(&service, "retried.txt")
        }),
        "整批失败放回的条目应在重试后生效"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            service.coalescer_pending_count() == 0
        }),
        "重试成功后不应有遗留待处理项"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn service_overflow_still_rescans_root() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-overflow");
    let root = temp.path.join("root");
    write_file(&root.join("seed.txt"));
    let service = started_service(&temp, &root);
    let attempts_before = service.root_rescan_attempts();
    service
        .inject_overflow_for_test(&path_string(&root))
        .expect("注入溢出");

    write_file(&root.join("after-overflow.txt"));
    assert!(
        wait_until(Duration::from_secs(10), || {
            service_has(&service, "after-overflow.txt")
        }),
        "溢出后根目录重扫应索引新文件"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            service.root_rescan_attempts() > attempts_before
        }),
        "应走根目录重扫路径"
    );
    service.shutdown();
}

#[test]
fn service_5000_new_files_drain_without_overflow_or_enumeration() {
    let _lock = lock_tests();
    let temp = TempDir::new("svc-5000");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("创建根目录");
    let service = started_service(&temp, &root);
    let (enumerations, _guard) = counting_hook();
    let attempts_before = service.root_rescan_attempts();

    for index in 0..5000 {
        fs::write(root.join(format!("bulk_{index:04}.txt")), b"x").expect("写批量文件");
    }
    assert!(
        wait_until(Duration::from_secs(60), || {
            service.status().files == 5000
        }),
        "5000 个新文件应在若干轮内全部入索引，当前 files={}",
        service.status().files
    );
    assert_eq!(enumerations.load(Ordering::SeqCst), 0, "不应枚举任何目录");
    assert_eq!(
        service.root_rescan_attempts(),
        attempts_before,
        "不应触发根目录重扫（未溢出）"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            service.coalescer_pending_count() == 0
        }),
        "待处理项应排空"
    );
    let status = service.status();
    assert_eq!((status.entries, status.dirs, status.files), (5000, 0, 5000));
    assert_eq!(status.errors, 0);
    service.shutdown();
}
