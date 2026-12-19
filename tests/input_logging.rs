//! 日志写入、轮转与失败路径测试。
//!
//! 日志初始化是进程级状态，本文件所有用例用同一把全局锁串行，并在结束时清空句柄、清理临时目录。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use oml::logging;

static LOG_LOCK: Mutex<()> = Mutex::new(());
static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const MAX_LOG_BYTES: u64 = 512 * 1024;

struct LogEnv {
    _guard: MutexGuard<'static, ()>,
    dir: PathBuf,
    blocker: PathBuf,
}

impl LogEnv {
    fn new(name: &str) -> Self {
        let guard = LOG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "oml-rust-test-{}-{}-{}",
            std::process::id(),
            DIR_COUNTER.fetch_add(1, Ordering::Relaxed),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建日志测试目录失败");
        let blocker = dir.join("blocker-file");
        fs::write(&blocker, b"x").expect("创建阻塞文件失败");
        Self {
            _guard: guard,
            dir,
            blocker,
        }
    }
}

impl Drop for LogEnv {
    fn drop(&mut self) {
        // blocker 是普通文件，用它做父目录必然失败；init 失败会先清空全局 Logger 并释放文件句柄。
        let _ = logging::init(&self.blocker.join("sub"));
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn logging_writes_and_reads_back_lines() {
    let env = LogEnv::new("write-read");
    let log_dir = env.dir.join("logs");
    logging::init(&log_dir).expect("初始化日志失败");
    let log_path = logging::log_path().expect("初始化成功后应返回日志路径");
    assert_eq!(log_path, log_dir.join("oml.log"));

    logging::info("hello-input-logging");
    logging::warn("warn-input-logging");
    logging::error("error-input-logging");

    let text = fs::read_to_string(&log_path).expect("读取日志失败");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "日志内容: {text}");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with('[') && line.ends_with("] [INFO] hello-input-logging")),
        "缺少 INFO 行: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with('[') && line.ends_with("] [WARN] warn-input-logging"))
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with('[') && line.ends_with("] [ERROR] error-input-logging"))
    );

    // 重复 init 后一次生效。
    let second_dir = env.dir.join("logs-second");
    logging::init(&second_dir).expect("第二次初始化日志失败");
    assert_eq!(logging::log_path(), Some(second_dir.join("oml.log")));
    logging::info("second-dir-line");
    let second_text = fs::read_to_string(second_dir.join("oml.log")).expect("读取新日志失败");
    assert!(second_text.contains("second-dir-line"));
    let first_text = fs::read_to_string(&log_path).expect("读取旧日志失败");
    assert!(!first_text.contains("second-dir-line"));
}

#[test]
fn logging_rotates_after_exceeding_limit() {
    let env = LogEnv::new("rotate");
    let log_dir = env.dir.join("logs");
    logging::init(&log_dir).expect("初始化日志失败");
    let log_path = log_dir.join("oml.log");

    logging::info(&"x".repeat(600 * 1024));
    assert!(fs::metadata(&log_path).expect("读取日志大小失败").len() > MAX_LOG_BYTES);

    logging::info("after-rotation");
    let rotated = log_dir.join("oml.log.1");
    assert!(rotated.is_file(), "轮转后应出现 oml.log.1");
    assert!(fs::metadata(&rotated).expect("读取轮转文件失败").len() > MAX_LOG_BYTES);
    let new_len = fs::metadata(&log_path).expect("读取新日志大小失败").len();
    assert!(new_len < MAX_LOG_BYTES, "新日志应变小，实际 {new_len}");
    let text = fs::read_to_string(&log_path).expect("读取新日志失败");
    assert!(text.contains("after-rotation"));

    for index in 0..5 {
        logging::info(&"y".repeat(600 * 1024));
        logging::info(&format!("tail-{index}"));
    }
    assert!(log_dir.join("oml.log.1").is_file());
    assert!(log_dir.join("oml.log.2").is_file());
    assert!(log_dir.join("oml.log.3").is_file());
    assert!(!log_dir.join("oml.log.4").exists());
}

#[test]
fn logging_failed_init_drops_messages_without_panic() {
    let env = LogEnv::new("failed-init");
    let bad_dir = env.blocker.join("nested");
    assert!(logging::init(&bad_dir).is_err());
    assert!(logging::log_path().is_none());

    logging::info("dropped-info");
    logging::warn("dropped-warn");
    logging::error("dropped-error");
    assert!(logging::log_path().is_none());
}
