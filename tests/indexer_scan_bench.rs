//! 真实索引库副本上的全量/剪枝扫描耗时与写入量基准。
//!
//! 默认 `#[ignore]`，手动运行：
//! `cargo test --release --test indexer_scan_bench -- --ignored --nocapture`
//!
//! 环境变量：
//! - `OML_BENCH_DB`：源索引库副本路径（只读取复制到临时目录，不改源文件）；
//! - `OML_BENCH_REBUILD_OUT`：可选，把重建后的 v3 库另存到该路径；
//! - `OML_BENCH_SKIP_FULL`：设为 1 时只测剪枝扫描。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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
            "oml-scan-bench-{tag}-{}-{sequence}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建基准临时目录失败");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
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

fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                total += meta.len();
            }
        }
    }
    total
}

#[test]
#[ignore = "真实索引库副本上的扫描基准；用 cargo test --release --test indexer_scan_bench -- --ignored --nocapture 手动运行"]
fn bench_full_vs_prune_scan() {
    let Some(source) = env_opt("OML_BENCH_DB") else {
        println!("跳过：未设置 OML_BENCH_DB（需要真实索引库副本路径）");
        return;
    };
    let source = PathBuf::from(source);
    if !source.is_file() {
        panic!("OML_BENCH_DB 指向的索引库不存在：{}", source.display());
    }
    let work = TempDir::new("work");
    let db_path = work.path().join(INDEX_FILENAME);
    fs::copy(&source, &db_path).expect("复制索引库副本失败");
    println!(
        "扫描基准：源 {} 大小 {} MB",
        source.display(),
        fs::metadata(&source).unwrap().len() / (1024 * 1024)
    );

    let skip_full = env_opt("OML_BENCH_SKIP_FULL").as_deref() == Some("1");
    let index = FileIndex::open(work.path(), None, &[], &[]).expect("打开索引库副本失败");
    if !skip_full {
        let stats = {
            // 通过一次全量扫描强制 v2→v3 重建并计时。
            let started = Instant::now();
            let before = index.total_changes();
            index.start_scan(true, None).expect("启动全量扫描失败");
            assert!(index.wait_idle(Some(Duration::from_secs(3600))));
            let elapsed = started.elapsed();
            let changes = index.total_changes().saturating_sub(before);
            let stats = index.stats();
            println!(
                "全量扫描：耗时 {:.2} s，total_changes={}，entries={} dirs={} files={} errors={}",
                elapsed.as_secs_f64(),
                changes,
                stats.entries,
                stats.dirs,
                stats.files,
                stats.errors
            );
            stats
        };
        let _ = stats;
        if !index.close(Some(Duration::from_secs(30))) {
            panic!("关闭索引失败");
        }
        println!(
            "重建后数据目录大小 {} MB",
            dir_size(work.path()) / (1024 * 1024)
        );
        if let Some(out) = env_opt("OML_BENCH_REBUILD_OUT") {
            let out = PathBuf::from(out);
            let _ = fs::remove_file(&out);
            fs::copy(&db_path, &out).expect("另存重建后的库失败");
            println!("已另存重建后的 v3 库：{}", out.display());
        }
    } else if !index.close(Some(Duration::from_secs(30))) {
        panic!("关闭索引失败");
    }

    // 重新打开：先测全量，再测剪枝。
    let index = FileIndex::open(work.path(), None, &[], &[]).expect("再次打开索引库失败");
    if !skip_full {
        let started = Instant::now();
        let before = index.total_changes();
        index.start_scan(true, None).expect("启动全量扫描失败");
        assert!(index.wait_idle(Some(Duration::from_secs(3600))));
        println!(
            "未变化树全量扫描：耗时 {:.2} s，total_changes={}",
            started.elapsed().as_secs_f64(),
            index.total_changes().saturating_sub(before)
        );
    }
    let started = Instant::now();
    let before = index.total_changes();
    index.start_scan(false, None).expect("启动剪枝扫描失败");
    assert!(index.wait_idle(Some(Duration::from_secs(3600))));
    println!(
        "未变化树剪枝扫描：耗时 {:.2} s，total_changes={}",
        started.elapsed().as_secs_f64(),
        index.total_changes().saturating_sub(before)
    );
    assert!(index.close(Some(Duration::from_secs(30))));
}
