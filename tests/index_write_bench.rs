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

use oml::indexer::{FileIndex, INDEX_FILENAME};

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

fn run_phase(index: &FileIndex, db_path: &Path, name: &str, action: impl FnOnce() -> String) {
    println!("PHASE {name}");
    let _ = std::io::stdout().flush();
    thread::sleep(Duration::from_secs(3));

    let wal_path = with_suffix(db_path, "-wal");
    let wal_before = file_size(&wal_path);
    let stats_before = index.stats();
    let started = Instant::now();
    let result = action();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let wal_after = file_size(&wal_path);
    let stats_after = index.stats();
    println!(
        "PHASE {name} 结束：耗时 {elapsed_ms:.1} ms，WAL {wal_before} -> {wal_after}（增量 {} 字节），stats entries/dirs/files {}/{}/{} -> {}/{}/{}，结果 {result}",
        wal_after as i128 - wal_before as i128,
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

    println!("基准结束，stats：{:?}", index.stats());
    let _ = index.close(Some(Duration::from_secs(3)));
}
