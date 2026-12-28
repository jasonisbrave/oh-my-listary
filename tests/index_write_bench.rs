//! 全量扫描 / 子树重扫 / 单目录重扫在真实索引库副本上的写入量基准。
//!
//! 默认 `#[ignore]`，手动运行：
//! `cargo test --test index_write_bench -- --ignored --nocapture`
//!
//! 环境变量：
//! - `OML_BENCH_DB`：真实索引库的副本路径（先复制到临时目录，源文件从不打开）；
//!   未设置时打印「跳过」并返回。
//!
//! 本文件只使用 `FileIndex` 的公开 API，便于原样拷到旧代码上做对照；
//! 每步开始前打印 `PHASE <名字>` 并停 3 秒，结束后打印耗时、`stats()` 与 WAL 大小变化。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use oml::indexer::{ENUM_HOOK, FileIndex, INDEX_FILENAME, MaintOp};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-bench-write-{tag}-{}-{sequence}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建基准临时目录失败");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn write_file(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建基准工作目录失败");
    }
    fs::write(path, b"x").expect("写基准临时文件失败");
}

/// 当前进程累计的（读取字节数，写入字节数）。
fn process_io_bytes() -> (u64, u64) {
    let mut counters = windows::Win32::System::Threading::IO_COUNTERS::default();
    // SAFETY: GetCurrentProcess 返回当前进程的伪句柄；counters 是有效的可写输出指针，
    // 调用成功时由系统填充，不涉及跨线程共享状态。
    unsafe {
        windows::Win32::System::Threading::GetProcessIoCounters(
            windows::Win32::System::Threading::GetCurrentProcess(),
            &mut counters,
        )
        .expect("读取进程 IO 计数失败");
    }
    (counters.ReadTransferCount, counters.WriteTransferCount)
}

fn run_phase(index: &FileIndex, db_path: &Path, name: &str, action: impl FnOnce() -> String) {
    println!("PHASE {name}");
    let _ = std::io::stdout().flush();
    thread::sleep(Duration::from_secs(3));

    let wal_path = with_suffix(db_path, "-wal");
    let wal_before = file_size(&wal_path);
    let stats_before = index.stats();
    let (io_read_before, io_write_before) = process_io_bytes();
    let started = Instant::now();
    let result = action();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let wal_after = file_size(&wal_path);
    let stats_after = index.stats();
    let (io_read_after, io_write_after) = process_io_bytes();
    println!(
        "PHASE {name} 结束：耗时 {elapsed_ms:.1} ms，WAL {wal_before} -> {wal_after}（增量 {} 字节），进程IO读取 {} 字节/写入 {} 字节，stats entries/dirs/files {}/{}/{} -> {}/{}/{}，结果 {result}",
        wal_after as i128 - wal_before as i128,
        io_read_after.saturating_sub(io_read_before),
        io_write_after.saturating_sub(io_write_before),
        stats_before.entries,
        stats_before.dirs,
        stats_before.files,
        stats_after.entries,
        stats_after.dirs,
        stats_after.files,
    );
    let _ = std::io::stdout().flush();
}

#[test]
#[ignore = "真实索引库副本写入量基准，耗时较长；用 cargo test --test index_write_bench -- --ignored --nocapture 手动运行"]
fn bench_scan_rescan_writes_on_real_db_copy() {
    let Some(source) = env_opt("OML_BENCH_DB") else {
        println!("跳过：未设置 OML_BENCH_DB（需要真实索引库的副本路径）");
        return;
    };
    let source = PathBuf::from(source);
    if !source.is_file() {
        panic!("OML_BENCH_DB 指向的索引库不存在：{}", source.display());
    }

    let temp = TempDir::new("db");
    let data_dir = temp.path.join("data");
    fs::create_dir_all(&data_dir).expect("创建临时数据目录失败");
    let db_path = data_dir.join(INDEX_FILENAME);

    fs::copy(&source, &db_path).expect("复制索引库副本失败");
    for suffix in ["-wal", "-shm"] {
        let sibling = with_suffix(&source, suffix);
        if sibling.is_file() {
            fs::copy(&sibling, with_suffix(&db_path, suffix)).expect("复制索引库附属文件失败");
        }
    }

    // roots 不传时使用 `default_roots()`（本机固定盘），与真实全量扫描口径一致；
    // 数据库是临时副本，源文件只被复制、从不打开。
    let index = FileIndex::open(&data_dir, None, &[], &[]).expect("打开基准索引副本失败");
    println!(
        "索引副本：{}，WAL 初始 {} 字节",
        db_path.display(),
        file_size(&with_suffix(&db_path, "-wal"))
    );

    run_phase(&index, &db_path, "full_scan", || {
        match index.start_scan(false, None) {
            Ok(()) => {
                let finished = index.wait_idle(Some(Duration::from_secs(1800)));
                format!("finished={finished}")
            }
            Err(error) => format!("start_scan err={error}"),
        }
    });

    run_phase(&index, &db_path, "rescan_tree_root", || {
        match index.rescan_tree(r"C:\") {
            Ok(count) => format!("ok inserted={count}"),
            Err(error) => format!("err={error}"),
        }
    });

    run_phase(&index, &db_path, "rescan_dir_base5", || {
        match index.rescan_dir(r"C:\Program Files\PostgreSQL\19\data\base\5") {
            Ok(count) => format!("ok children={count}"),
            Err(error) => format!("err={error}"),
        }
    });

    // 批量提交对照：同一套 200 条小操作分别走一次 run_maintenance 与逐条调用。
    let batch_root = temp.path.join("batch-work");
    let mut scan_dirs = Vec::with_capacity(100);
    let mut remove_files = Vec::with_capacity(100);
    for index in 0..100 {
        let scan_dir = batch_root.join(format!("scan_{index:03}"));
        write_file(&scan_dir.join("base.txt"));
        scan_dirs.push(scan_dir);
        let remove_file = batch_root.join(format!("remove_{index:03}.txt"));
        write_file(&remove_file);
        remove_files.push(remove_file);
    }
    let batch_root_string = batch_root.to_string_lossy().into_owned();
    match index.rescan_tree(&batch_root_string) {
        Ok(count) => println!("PHASE batch 准备：临时工作树已索引 {count} 行"),
        Err(error) => println!("PHASE batch 准备失败：{error}"),
    }
    let mut batch_ops = Vec::with_capacity(200);
    for i in 0..100 {
        write_file(&scan_dirs[i].join("extra_batch.txt"));
        batch_ops.push(MaintOp::RescanDir(
            scan_dirs[i].to_string_lossy().into_owned(),
        ));
        batch_ops.push(MaintOp::RemoveSubtree(
            remove_files[i].to_string_lossy().into_owned(),
        ));
    }

    run_phase(&index, &db_path, "batch", || {
        match index.run_maintenance(&batch_ops) {
            Ok(outcome) => format!(
                "done={} failed={} deferred={}",
                outcome.done.len(),
                outcome.failed.len(),
                outcome.deferred.len()
            ),
            Err(error) => format!("err={error}"),
        }
    });

    // 为逐条对照重新武装同一套操作：根目录重扫补回被批内删除的文件行，
    // 再给每个扫描目录各加一个新文件，保证每条操作都有实际写入。
    match index.rescan_dir(&batch_root_string) {
        Ok(count) => println!("PHASE batch_sequential 准备：根目录重扫 {count} 项"),
        Err(error) => println!("PHASE batch_sequential 准备失败：{error}"),
    }
    for scan_dir in &scan_dirs {
        write_file(&scan_dir.join("extra_sequential.txt"));
    }
    run_phase(&index, &db_path, "batch_sequential", || {
        let mut ok = 0usize;
        let mut errors = 0usize;
        for op in &batch_ops {
            let result = match op {
                MaintOp::RescanDir(path) => index.rescan_dir(path).map(|_| ()),
                MaintOp::RemoveSubtree(path) => index.remove_subtree(path).map(|_| ()),
                MaintOp::RescanTree(path) => index.rescan_tree(path).map(|_| ()),
                MaintOp::SyncEntry(_) => panic!("批量基准工作负载不应包含 SyncEntry"),
            };
            match result {
                Ok(()) => ok += 1,
                Err(error) => {
                    errors += 1;
                    println!("  {}", error);
                }
            }
        }
        format!("ok={ok} errors={errors}")
    });

    println!("基准结束，stats：{:?}", index.stats());
    let _ = index.close(Some(Duration::from_secs(3)));
}

/// #4 Round 2：16 万个文件的大目录里改 1 个文件，一轮维护的耗时与枚举次数。
///
/// 默认 #[ignore]，手动运行：
/// cargo test --release --test index_write_bench bench_single_file_change_with_160k_files -- --ignored --nocapture
///
/// 期望：SyncEntry 一轮维护 0 次目录枚举，耗时 < 50 ms；对照组 RescanDir 整目录枚举 1 次。
#[test]
#[ignore = "手动基准：需创建 16 万个临时文件并全量扫描"]
fn bench_single_file_change_with_160k_files() {
    const FILE_COUNT: usize = 160_000;
    let temp = TempDir::new("entry-sync");
    let root = temp.path.join("root");
    let data_dir = temp.path.join("data");
    fs::create_dir_all(&root).expect("创建基准根目录失败");

    let create_start = Instant::now();
    for i in 0..FILE_COUNT {
        let path = root.join(format!("f_{i:06}.txt"));
        fs::write(&path, b"x").expect("创建基准文件失败");
    }
    println!(
        "创建 {FILE_COUNT} 个文件耗时 {:.1} ms",
        create_start.elapsed().as_secs_f64() * 1000.0
    );

    let root_string = root.to_string_lossy().into_owned();
    let roots = [root_string.clone()];
    let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("打开基准索引失败");
    let scan_start = Instant::now();
    index.start_scan(true, None).expect("全量扫描启动失败");
    assert!(
        index.wait_idle(Some(Duration::from_secs(1800))),
        "全量扫描超时"
    );
    println!(
        "全量扫描耗时 {:.1} ms，stats：{:?}",
        scan_start.elapsed().as_secs_f64() * 1000.0,
        index.stats()
    );
    assert_eq!(index.stats().files, FILE_COUNT as i64);

    static ENUMERATIONS: AtomicUsize = AtomicUsize::new(0);
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
        }
    }
    ENUMERATIONS.store(0, Ordering::SeqCst);
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) =
        Some(std::sync::Arc::new(|| {
            ENUMERATIONS.fetch_add(1, Ordering::SeqCst);
        }));
    let _guard = HookGuard;

    let target = root.join("f_000000.txt");
    fs::write(&target, b"changed").expect("修改基准文件失败");
    let sync_start = Instant::now();
    let outcome = index
        .run_maintenance(&[MaintOp::SyncEntry(target.to_string_lossy().into_owned())])
        .expect("SyncEntry 维护失败");
    let sync_ms = sync_start.elapsed().as_secs_f64() * 1000.0;
    let sync_enums = ENUMERATIONS.load(Ordering::SeqCst);
    println!(
        "SyncEntry：一轮维护 {sync_ms:.2} ms，枚举次数 {sync_enums}，done={:?}",
        outcome.done
    );
    assert!(outcome.failed.is_empty());
    assert_eq!(sync_enums, 0, "SyncEntry 不应枚举目录");
    assert!(
        sync_ms < 50.0,
        "SyncEntry 一轮维护应 < 50 ms，实际 {sync_ms:.2} ms"
    );

    // 对照组：旧的 RescanDir 行为（整目录枚举）。
    let rescan_start = Instant::now();
    let outcome = index
        .run_maintenance(&[MaintOp::RescanDir(root.to_string_lossy().into_owned())])
        .expect("RescanDir 维护失败");
    let rescan_ms = rescan_start.elapsed().as_secs_f64() * 1000.0;
    println!(
        "RescanDir 对照：一轮维护 {rescan_ms:.2} ms，枚举次数 {}，done={:?}",
        ENUMERATIONS.load(Ordering::SeqCst),
        outcome.done
    );
    assert!(outcome.failed.is_empty());

    drop(_guard);
    let _ = index.close(Some(Duration::from_secs(3)));
}
