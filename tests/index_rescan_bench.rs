//! `FileIndex::rescan_dir` 在真实索引库副本上的重扫耗时与写入量基准。
//!
//! 默认 `#[ignore]`，手动运行：
//! `cargo test --test index_rescan_bench -- --ignored --nocapture`
//!
//! 环境变量：
//! - `OML_RESCAN_DATA_DIR`：含 `index.sqlite3` 副本的目录；未设置则直接返回；
//! - `OML_RESCAN_DIR`：要重扫的目录，默认 `std::env::temp_dir()`；
//! - `OML_RESCAN_ITERS`：重扫重复次数，默认 5。

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use oml::indexer::{FileIndex, INDEX_FILENAME};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 基准专用临时目录，Drop 时兜底清理。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("oml-bench-{tag}-{}-{sequence}", std::process::id()));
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn file_mtime_ms(path: &Path) -> String {
    match fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    {
        Some(duration) => format!("{}.{:03}", duration.as_secs(), duration.subsec_millis()),
        None => "无".to_string(),
    }
}

/// 纯字典序规范化路径键（不访问文件系统），用于真实数据目录的安全防线。
fn lexical_path_key(path: &Path) -> String {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::Normal(part) => normalized.push(part),
        }
    }
    let mut key = normalized
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase();
    if key.len() == 2 && key.as_bytes().get(1) == Some(&b':') {
        key.push('\\');
    }
    while key.len() > 3 && key.ends_with('\\') {
        key.pop();
    }
    key
}

fn within_key(key: &str, base: &str) -> bool {
    if key == base {
        return true;
    }
    let prefix = if base.ends_with('\\') {
        base.to_string()
    } else {
        format!("{base}\\")
    };
    key.starts_with(&prefix)
}

/// 真实数据目录 `%APPDATA%\oh-my-listary` 的规范化键。
///
/// 无法确认真实数据目录或无法规范化时直接 panic，绝不跳过安全防线。
fn real_data_dir_key() -> String {
    let appdata = std::env::var("APPDATA")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|profile| {
                    format!(
                        "{}\\AppData\\Roaming",
                        profile.trim_end_matches(['\\', '/'])
                    )
                })
        })
        .unwrap_or_else(|| {
            panic!("无法确认真实数据目录：APPDATA 与 USERPROFILE 均未设置，不能跳过安全防线")
        });
    let base = PathBuf::from(format!(
        "{}\\oh-my-listary",
        appdata.trim_end_matches(['\\', '/'])
    ));
    let canonical = fs::canonicalize(&base)
        .unwrap_or_else(|err| panic!("无法规范化真实数据目录 {}：{err}", base.display()));
    lexical_path_key(&canonical)
}

#[test]
#[ignore = "真实索引库副本上的重扫基准；用 cargo test --test index_rescan_bench -- --ignored --nocapture 手动运行"]
fn bench_rescan_dir_on_real_db() {
    let Some(data_dir_raw) = env_opt("OML_RESCAN_DATA_DIR") else {
        println!("未设置 OML_RESCAN_DATA_DIR（含 index.sqlite3 副本的目录），跳过重扫基准。");
        return;
    };
    let data_dir = PathBuf::from(&data_dir_raw);

    // 安全防线：任何读写之前先规范化数据目录并做纯路径比较，拒绝指向真实数据目录（或其后代）。
    // 规范化失败直接 panic：目录不存在时 SQLite 会新建，正是不该发生的情况。
    let data_dir = fs::canonicalize(&data_dir).unwrap_or_else(|err| {
        panic!(
            "无法规范化 OML_RESCAN_DATA_DIR {}：{err}（目录必须已存在）",
            data_dir.display()
        )
    });
    let real_key = real_data_dir_key();
    let candidate_key = lexical_path_key(&data_dir);
    if within_key(&candidate_key, &real_key) {
        panic!(
            "拒绝在真实数据目录上运行：OML_RESCAN_DATA_DIR={} 指向或位于 {} 之内，请改用副本目录",
            data_dir.display(),
            real_key
        );
    }

    let db_path = data_dir.join(INDEX_FILENAME);
    if !db_path.is_file() {
        panic!(
            "OML_RESCAN_DATA_DIR 下缺少索引库副本：{}",
            db_path.display()
        );
    }

    let rescan_dir = env_opt("OML_RESCAN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    if !rescan_dir.is_dir() {
        panic!("OML_RESCAN_DIR 指向的目录不存在：{}", rescan_dir.display());
    }
    let iters = match env_opt("OML_RESCAN_ITERS") {
        Some(raw) => raw
            .parse::<usize>()
            .unwrap_or_else(|err| panic!("OML_RESCAN_ITERS 不是正整数：{raw}（{err}）"))
            .max(1),
        None => 5,
    };

    let temp = TempDir::new("rescan");
    let empty_root = temp.path().join("empty-root");
    fs::create_dir_all(&empty_root).expect("创建临时空根目录失败");
    let roots = vec![empty_root.to_string_lossy().into_owned()];

    let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("打开索引库副本失败");
    let wal_path = with_suffix(&db_path, "-wal");
    let rescan_target = rescan_dir.to_string_lossy().into_owned();

    println!("重扫基准：数据目录副本 {}", data_dir.display());
    println!("重扫目录：{}；次数：{iters}", rescan_dir.display());

    let mut durations: Vec<f64> = Vec::with_capacity(iters);
    let mut failures: usize = 0;
    for iteration in 1..=iters {
        let started = Instant::now();
        let outcome = index.rescan_dir(&rescan_target);
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        durations.push(elapsed_ms);
        let outcome_text = match outcome {
            Ok(count) => format!("Ok({count})"),
            Err(error) => {
                failures += 1;
                format!("Err({error})")
            }
        };
        println!(
            "第 {iteration}/{iters} 次：耗时 {elapsed_ms:.3} ms，结果 {outcome_text}，\
主库 {} 字节（mtime {}），WAL {} 字节（mtime {}）",
            file_size(&db_path),
            file_mtime_ms(&db_path),
            file_size(&wal_path),
            file_mtime_ms(&wal_path)
        );
    }

    let average = durations.iter().sum::<f64>() / durations.len() as f64;
    let max = durations.iter().copied().fold(0.0_f64, f64::max);
    println!("汇总：平均 {average:.3} ms，最大 {max:.3} ms，失败 {failures}/{iters} 次");
    println!("stats：{:?}", index.stats());
    let _ = index.close(Some(Duration::from_secs(3)));
}
