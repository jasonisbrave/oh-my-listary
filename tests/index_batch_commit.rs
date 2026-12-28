//! 批量维护入口 `FileIndex::run_maintenance` 的验收测试。
//!
//! 使用临时数据目录；覆盖单事务写入量、结果列表、取消回滚、空批次、
//! 超过子树上限的延迟处理，以及 `ENUM_HOOK` 触发的取消路径。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oml::indexer::{
    BATCH_TREE_DIR_LIMIT, ENUM_HOOK, FileIndex, INDEX_FILENAME, IndexTestHook, MaintOp,
    MaintOutcome,
};
use rusqlite::Connection;

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);
/// `ENUM_HOOK` 是进程级全局变量，本文件内的用例串行执行，避免互相触发钩子。
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-batch-{}-{tag}-{sequence}",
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

fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    index.start_scan(false, None).expect("启动扫描");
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

/// `(rowid, path, is_dir, scan_id)`，按 path 排序。
type Row = (i64, String, i64, i64);

fn snapshot(conn: &Connection) -> Vec<Row> {
    let mut statement = conn
        .prepare(
            "SELECT e.rowid, \
             CASE WHEN substr(d.path, -1) = '\\' THEN d.path || e.name \
             ELSE d.path || '\\' || e.name END AS path, e.is_dir, e.scan_id \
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

fn rows_map(rows: &[Row]) -> HashMap<String, (i64, i64, i64)> {
    rows.iter()
        .map(|(rowid, path, is_dir, scan_id)| (path.clone(), (*rowid, *is_dir, *scan_id)))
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

struct BatchWorkload {
    _temp: TempDir,
    data_dir: PathBuf,
    root: PathBuf,
    scan_dirs: Vec<PathBuf>,
    ops: Vec<MaintOp>,
}

impl BatchWorkload {
    fn new(tag: &str) -> Self {
        let temp = TempDir::new(tag);
        let data_dir = temp.path.join("data");
        let root = temp.path.join("root");
        let mut scan_dirs = Vec::with_capacity(200);
        let mut remove_files = Vec::with_capacity(200);
        let mut ops = Vec::with_capacity(400);
        for index in 0..200 {
            let scan_dir = root.join(format!("scan_{index:03}"));
            write_file(&scan_dir.join("base.txt"));
            scan_dirs.push(scan_dir);

            let remove_file = root.join(format!("remove_{index:03}.txt"));
            write_file(&remove_file);
            remove_files.push(remove_file);
        }
        for (scan_dir, remove_file) in scan_dirs.iter().zip(remove_files.iter()) {
            // 交错排列两类操作，校验 done 顺序与入参一致且混合提交。
            ops.push(MaintOp::RescanDir(path_string(scan_dir)));
            ops.push(MaintOp::RemoveSubtree(path_string(remove_file)));
        }
        Self {
            _temp: temp,
            data_dir,
            root,
            scan_dirs,
            ops,
        }
    }

    /// 让下一轮 400 条操作每条都产生 1 行增删，而不是空转。
    fn arm_round(&self, index: &FileIndex, round: usize) {
        // RemoveSubtree 只删索引行、不删磁盘文件；先重扫根把文件行补回索引。
        index
            .rescan_dir(&path_string(&self.root))
            .expect("重扫根目录");
        for dir in &self.scan_dirs {
            write_file(&dir.join(format!("extra_{round}.txt")));
        }
    }
}

fn run_ops_individually(index: &FileIndex, ops: &[MaintOp]) {
    for op in ops {
        match op {
            MaintOp::RescanDir(path) => {
                let children = index.rescan_dir(path).expect("逐条 rescan_dir");
                assert!(
                    children >= 2,
                    "目录应至少包含基础文件和新加文件，实际子项数 {children}"
                );
            }
            MaintOp::RemoveSubtree(path) => {
                let (removed, dirs) = index.remove_subtree(path).expect("逐条 remove_subtree");
                assert_eq!(removed, 1, "逐条删除应删除 1 个文件行");
                assert_eq!(dirs, 0);
            }
            MaintOp::RescanTree(_) => panic!("批量基准工作负载不应包含 RescanTree"),
            MaintOp::SyncEntry(_) => panic!("批量基准工作负载不应包含 SyncEntry"),
        }
    }
}

fn measure_batch_commits() -> (u64, Duration) {
    let workload = BatchWorkload::new("batch");
    let index = open_index(&workload.data_dir, &workload.root);
    scan(&index);

    // 预热一轮：建库、初次扫描和第一轮写入的 checkpoint 不计入测量。
    workload.arm_round(&index, 0);
    let outcome = index
        .run_maintenance(&workload.ops)
        .expect("预热批处理成功");
    assert_eq!(outcome.done.len(), 400);
    assert!(outcome.failed.is_empty() && outcome.deferred.is_empty());

    workload.arm_round(&index, 1);
    // 先把热身写入 checkpoint 进主库并截断 WAL，再固定只读快照阻止自动 checkpoint
    // 重置 / 复用 WAL，这样测到的文件长度增量就是本轮真实追加的写入字节数。
    truncate_wal(&workload.data_dir);
    let reader = db_connection(&workload.data_dir);
    reader.execute_batch("BEGIN").expect("开始只读事务");
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("建立只读快照");

    let db_path = workload.data_dir.join(INDEX_FILENAME);
    let wal_path = with_suffix(&db_path, "-wal");
    let wal_before = file_size(&wal_path);
    let started = Instant::now();
    let outcome = index
        .run_maintenance(&workload.ops)
        .expect("测量批处理成功");
    let elapsed = started.elapsed();
    let wal_after = file_size(&wal_path);
    drop(reader);

    assert_eq!(outcome.done.len(), 400);
    assert!(outcome.failed.is_empty());
    assert!(outcome.deferred.is_empty());
    assert_eq!(
        outcome.done,
        workload.ops.iter().map(op_path).collect::<Vec<_>>()
    );

    (wal_after.saturating_sub(wal_before), elapsed)
}

fn measure_sequential_commits() -> (u64, Duration) {
    let workload = BatchWorkload::new("sequential");
    let index = open_index(&workload.data_dir, &workload.root);
    scan(&index);

    workload.arm_round(&index, 0);
    run_ops_individually(&index, &workload.ops);

    workload.arm_round(&index, 1);
    truncate_wal(&workload.data_dir);
    let reader = db_connection(&workload.data_dir);
    reader.execute_batch("BEGIN").expect("开始只读事务");
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("建立只读快照");

    let db_path = workload.data_dir.join(INDEX_FILENAME);
    let wal_path = with_suffix(&db_path, "-wal");
    let wal_before = file_size(&wal_path);
    let started = Instant::now();
    run_ops_individually(&index, &workload.ops);
    let elapsed = started.elapsed();
    let wal_after = file_size(&wal_path);
    drop(reader);

    (wal_after.saturating_sub(wal_before), elapsed)
}

fn op_path(op: &MaintOp) -> String {
    match op {
        MaintOp::RescanDir(path)
        | MaintOp::RemoveSubtree(path)
        | MaintOp::RescanTree(path)
        | MaintOp::SyncEntry(path) => path.clone(),
    }
}

#[test]
fn batch_commit_400_ops_stays_under_1mb_while_individual_exceeds_4mb() {
    let _guard = lock_tests();
    let (batch_wal, batch_elapsed) = measure_batch_commits();
    let (sequential_wal, sequential_elapsed) = measure_sequential_commits();

    println!(
        "400 条操作 WAL 增长：批量 {} 字节（{:.1} ms），逐条 {} 字节（{:.1} ms）",
        batch_wal,
        batch_elapsed.as_secs_f64() * 1000.0,
        sequential_wal,
        sequential_elapsed.as_secs_f64() * 1000.0
    );

    assert!(
        batch_wal < 1024 * 1024,
        "一次 run_maintenance 处理 400 条操作的 WAL 增长应 < 1 MB，实际 {batch_wal} 字节"
    );
    assert!(
        sequential_wal > 4 * 1024 * 1024,
        "400 条逐条提交的 WAL 增长应 > 4 MB，实际 {sequential_wal} 字节"
    );
}

#[test]
fn batch_outcome_lists_and_visibility() {
    let _guard = lock_tests();
    let temp = TempDir::new("outcome");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");

    write_file(&root.join("ok_dir").join("base.txt"));
    write_file(&root.join("gone.txt"));
    write_file(&root.join("bad_dir").join("inside.txt"));
    write_file(&root.join("missing_dir").join("inside.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);

    // 成功项：ok_dir 新增文件；gone 被批内删除；missing_dir 在枚举前已从磁盘消失。
    write_file(&root.join("ok_dir").join("new.txt"));
    fs::remove_file(root.join("gone.txt")).expect("删除 gone.txt");
    fs::remove_dir_all(root.join("missing_dir")).expect("删除 missing_dir");
    let lock = DirLock::acquire(&root.join("bad_dir"));

    let ok_dir = path_string(&root.join("ok_dir"));
    let bad_dir = path_string(&root.join("bad_dir"));
    let gone = path_string(&root.join("gone.txt"));
    let missing_dir = path_string(&root.join("missing_dir"));
    let ops = vec![
        MaintOp::RescanDir(ok_dir.clone()),
        MaintOp::RescanDir(bad_dir.clone()),
        MaintOp::RemoveSubtree(gone.clone()),
        MaintOp::RescanDir(missing_dir.clone()),
    ];
    let outcome = index.run_maintenance(&ops).expect("批处理应整体成功");

    assert_eq!(
        outcome.done,
        vec![ok_dir.clone(), gone.clone(), missing_dir.clone()]
    );
    assert_eq!(outcome.failed, vec![bad_dir.clone()]);
    assert!(outcome.deferred.is_empty());

    let after = snapshot(&conn);
    let before_map = rows_map(&before);
    let after_map = rows_map(&after);

    let new_path = path_string(&root.join("ok_dir").join("new.txt"));
    assert!(after_map.contains_key(&new_path), "新增文件应已可见");
    assert!(
        !after_map.contains_key(&gone),
        "RemoveSubtree 的路径行应已删除"
    );
    assert!(
        !after_map.contains_key(&missing_dir),
        "目录不存在时其自身行应已删除"
    );
    assert!(
        !after_map.contains_key(&path_string(&root.join("missing_dir").join("inside.txt"))),
        "目录不存在时其子项行应已删除"
    );

    // 失败目录的行（含 rowid / scan_id）保持原样。
    for (path, old) in &before_map {
        if path.starts_with(&bad_dir) {
            assert_eq!(
                after_map.get(path),
                Some(old),
                "失败目录的行不应改变：{path}"
            );
        }
    }
    // ok_dir 里未变化的基础文件 rowid 不变（差量写入，而非整批重插）。
    let base_path = path_string(&root.join("ok_dir").join("base.txt"));
    assert_eq!(
        after_map.get(&base_path).map(|row| row.0),
        before_map.get(&base_path).map(|row| row.0),
        "未变化行的 rowid 应保持不变"
    );

    drop(lock);
    assert_stats_match_db(&index, &conn);
}

#[test]
fn batch_cancel_rolls_back_every_operation() {
    let _guard = lock_tests();
    let temp = TempDir::new("cancel");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    write_file(&root.join("a.txt"));
    write_file(&root.join("b.txt"));
    write_file(&root.join("dir").join("c.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);

    // 待插入文件 + 先删一个已有文件，再做会触发枚举钩子的重扫。
    write_file(&root.join("new.txt"));
    let fired = Arc::new(AtomicBool::new(false));
    let hook_fired = Arc::clone(&fired);
    let hook_index = Arc::clone(&index);
    let _hook = EnumHookGuard::install(Arc::new(move || {
        if !hook_fired.swap(true, Ordering::SeqCst) {
            hook_index.cancel_scan();
        }
    }));

    let ops = vec![
        MaintOp::RemoveSubtree(path_string(&root.join("b.txt"))),
        MaintOp::RescanDir(path_string(&root)),
    ];
    let result = index.run_maintenance(&ops);
    assert!(
        matches!(result, Err(oml::indexer::IndexError::Rescan { .. })),
        "取消时应返回 Rescan 取消错误，实际 {result:?}"
    );
    assert!(fired.load(Ordering::SeqCst), "枚举钩子应已被调用");
    drop(_hook);

    let after = snapshot(&conn);
    assert_eq!(after, before, "取消后批内已做的删除和未提交的新增都应回滚");
    assert!(
        after
            .iter()
            .any(|(_, path, _, _)| path == &path_string(&root.join("b.txt"))),
        "先删掉的行应已回滚恢复"
    );
    assert!(
        !after
            .iter()
            .any(|(_, path, _, _)| path == &path_string(&root.join("new.txt"))),
        "新文件行不应被写入"
    );
}

#[test]
fn empty_batch_does_not_touch_wal() {
    let _guard = lock_tests();
    let temp = TempDir::new("empty");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    write_file(&root.join("a.txt"));

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);
    let wal_path = with_suffix(&data_dir.join(INDEX_FILENAME), "-wal");
    let wal_before = file_size(&wal_path);

    let outcome = index.run_maintenance(&[]).expect("空批次应成功");
    assert_eq!(outcome, MaintOutcome::default());

    assert_eq!(
        file_size(&wal_path),
        wal_before,
        "空 ops 不应写 WAL，也不应开事务"
    );
    assert_eq!(snapshot(&conn), before);
}

#[test]
fn rescan_tree_over_limit_is_deferred_and_rows_unchanged() {
    let _guard = lock_tests();
    assert_eq!(BATCH_TREE_DIR_LIMIT, 200);
    let temp = TempDir::new("defer");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    write_file(&root.join("other.txt"));
    let big = root.join("big");
    for index in 0..=BATCH_TREE_DIR_LIMIT {
        write_file(&big.join(format!("d{index:03}")).join("file.txt"));
    }

    let index = open_index(&data_dir, &root);
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);

    write_file(&big.join("d000").join("new.txt"));
    let big_path = path_string(&big);
    let other_path = path_string(&root.join("other.txt"));
    let ops = vec![
        MaintOp::RemoveSubtree(other_path.clone()),
        MaintOp::RescanTree(big_path.clone()),
    ];
    let outcome = index.run_maintenance(&ops).expect("批处理应成功");

    assert_eq!(outcome.done, vec![other_path.clone()]);
    assert_eq!(outcome.deferred, vec![big_path.clone()]);
    assert!(outcome.failed.is_empty());

    let after = snapshot(&conn);
    let before_big: Vec<&Row> = before
        .iter()
        .filter(|(_, path, _, _)| path.starts_with(&big_path))
        .collect();
    let after_big: Vec<&Row> = after
        .iter()
        .filter(|(_, path, _, _)| path.starts_with(&big_path))
        .collect();
    assert_eq!(after_big, before_big, "deferred 子树的行应完全不变");
    assert!(!after.iter().any(|(_, path, _, _)| path == &other_path));
    assert!(
        !after
            .iter()
            .any(|(_, path, _, _)| path == &path_string(&big.join("d000").join("new.txt"))),
        "deferred 子树里的新文件不应被索引"
    );
    assert_stats_match_db(&index, &conn);

    // 批提交后调用方单独处理该子树，应能正常完成并看到新文件。
    let inserted = index
        .rescan_tree(&big_path)
        .expect("单独重扫 deferred 子树");
    assert!(inserted >= 1, "单独重扫应至少插入新文件");
    let after_single = snapshot(&conn);
    assert!(
        after_single
            .iter()
            .any(|(_, path, _, _)| path == &path_string(&big.join("d000").join("new.txt"))),
        "单独重扫后新文件应可见"
    );
    assert_stats_match_db(&index, &conn);
}

#[test]
fn batch_large_enumeration_does_not_block_search() {
    let _guard = lock_tests();
    let temp = TempDir::new("search-during-batch");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    let big = root.join("big");
    fs::create_dir_all(&big).expect("创建大目录");
    const BIG_FILES: usize = 30_000;
    for index in 0..BIG_FILES {
        fs::File::create(big.join(format!("f{index:05}.txt"))).expect("写大目录文件");
    }
    write_file(&root.join("needle.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    let conn = db_connection(&data_dir);
    assert_stats_match_db(&index, &conn);
    let big_path = path_string(&big);

    // 预热一次，避免语句编译与页缓存计入最大耗时。
    let terms = ["needle".to_string()];
    assert_eq!(index.search(&terms, 10).len(), 1);

    let stop = Arc::new(AtomicBool::new(false));
    let max_search = Arc::new(AtomicUsize::new(0));
    let search_count = Arc::new(AtomicUsize::new(0));
    let searcher = {
        let index = Arc::clone(&index);
        let stop = Arc::clone(&stop);
        let max_search = Arc::clone(&max_search);
        let search_count = Arc::clone(&search_count);
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let started = Instant::now();
                let hits = index.search(&terms, 10);
                let micros = started.elapsed().as_micros().min(usize::MAX as u128) as usize;
                assert!(
                    hits.iter().any(|hit| hit.name == "needle.txt"),
                    "搜索应始终能看到 needle.txt"
                );
                max_search.fetch_max(micros, Ordering::SeqCst);
                search_count.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };

    // 目录枚举在状态锁外完成：用一次枚举延迟模拟慢盘 / 网络盘上的大目录枚举。
    // 实测这台机器上 30,000 项的枚举约 280 ms、锁内差量约 110 ms；不加延迟时整批耗时
    // 只有单次搜索最慢值的约 3.5 倍。加 1.5 s 延迟后换得 5 倍阈值（整批 / 5）以上的余量。
    let _hook = EnumHookGuard::install(Arc::new(|| {
        std::thread::sleep(Duration::from_millis(1500));
    }));

    let started = Instant::now();
    let outcome = index
        .run_maintenance(&[MaintOp::RescanDir(big_path.clone())])
        .expect("重扫大目录应成功");
    let elapsed = started.elapsed();
    stop.store(true, Ordering::SeqCst);
    searcher.join().expect("检索线程结束");

    assert_eq!(outcome.done, vec![big_path]);
    assert!(outcome.failed.is_empty() && outcome.deferred.is_empty());
    let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
    let max_ms = max_search.load(Ordering::SeqCst) as f64 / 1000.0;
    let searches = search_count.load(Ordering::SeqCst);
    println!("批处理耗时 {elapsed_ms:.1} ms，期间最慢一次搜索 {max_ms:.1} ms（共 {searches} 次）");
    assert!(searches >= 3, "枚举期间应完成多次搜索，实际 {searches} 次");
    assert!(
        max_ms * 5.0 < elapsed_ms,
        "锁外枚举期间单次搜索最慢 {max_ms:.1} ms，应明显小于整批耗时 {elapsed_ms:.1} ms（阈值 1/5）"
    );
    assert_stats_match_db(&index, &conn);
}

#[test]
fn prepare_phase_cancel_writes_nothing() {
    let _guard = lock_tests();
    let temp = TempDir::new("prepare-cancel");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    write_file(&root.join("a.txt"));
    write_file(&root.join("dir1").join("b.txt"));
    write_file(&root.join("dir2").join("c.txt"));

    let index = Arc::new(open_index(&data_dir, &root));
    scan(&index);
    let conn = db_connection(&data_dir);
    let before = snapshot(&conn);
    let changes_before = index.total_changes();

    // 让 dir1 正常准备完，枚举 dir2 时由钩子取消：此时缓冲里已有 dir1 的差异与 remove 操作，
    // 仍必须一行都没写。
    write_file(&root.join("dir1").join("new.txt"));
    let dir1 = path_string(&root.join("dir1"));
    let dir2 = path_string(&root.join("dir2"));

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_hook = Arc::clone(&calls);
    let index_hook = Arc::clone(&index);
    let _hook = EnumHookGuard::install(Arc::new(move || {
        // 第 1 次枚举 dir1 不取消，第 2 次枚举 dir2 时取消。
        if calls_hook.fetch_add(1, Ordering::SeqCst) >= 1 {
            index_hook.cancel_scan();
        }
    }));

    let result = index.run_maintenance(&[
        MaintOp::RemoveSubtree(path_string(&root.join("a.txt"))),
        MaintOp::RescanDir(dir1),
        MaintOp::RescanDir(dir2),
    ]);
    assert!(
        matches!(result, Err(oml::indexer::IndexError::Rescan { .. })),
        "准备阶段取消应返回 Rescan 错误：{result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2, "应在第二次枚举时取消");
    drop(_hook);

    assert_eq!(snapshot(&conn), before, "准备阶段取消后库里一行都不应改变");
    assert_eq!(
        index.total_changes(),
        changes_before,
        "准备阶段取消不应执行任何写语句"
    );
    assert_stats_match_db(&index, &conn);
}
