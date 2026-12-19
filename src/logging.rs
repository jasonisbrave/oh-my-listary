//! 简单线程安全文件日志：`<dir>/oml.log`，超过 512 KiB 轮转（最多保留 `.1`–`.3`）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_LOG_BYTES: u64 = 512 * 1024;

struct Logger {
    file: Option<File>,
    path: PathBuf,
}

static LOGGER: OnceLock<Mutex<Option<Logger>>> = OnceLock::new();

fn slot() -> MutexGuard<'static, Option<Logger>> {
    LOGGER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn rotated_path(path: &Path, index: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn remove_if_exists(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        // 日志自身失败不能影响调用方。
    }
}

fn rotate(logger: &mut Logger) {
    // 先释放当前句柄，Windows 上才能重命名正在使用的文件。
    logger.file = None;
    remove_if_exists(&rotated_path(&logger.path, 3));
    for index in (1..=2).rev() {
        let from = rotated_path(&logger.path, index);
        let to = rotated_path(&logger.path, index + 1);
        if fs::rename(&from, &to).is_err() {
            // 源文件不存在或重命名失败：继续尝试其余步骤。
        }
    }
    if fs::rename(&logger.path, rotated_path(&logger.path, 1)).is_err() {
        // 主日志不存在或重命名失败：后面会追加打开原路径。
    }
    match OpenOptions::new()
        .create(true)
        .append(true)
        .open(&logger.path)
    {
        Ok(file) => logger.file = Some(file),
        Err(_) => logger.file = None,
    }
}

fn local_timestamp() -> String {
    // SAFETY: GetLocalTime 无参数且写入调用方提供的 SYSTEMTIME，不需要额外前提。
    let now = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
    )
}

fn write_line(level: &str, message: &str) {
    let mut guard = slot();
    let Some(logger) = guard.as_mut() else {
        return;
    };
    let too_large = fs::metadata(&logger.path)
        .map(|meta| meta.len() > MAX_LOG_BYTES)
        .unwrap_or(false);
    if too_large {
        rotate(logger);
    }
    let Some(file) = logger.file.as_mut() else {
        return;
    };
    let line = format!("[{}] [{}] {}\n", local_timestamp(), level, message);
    if file.write_all(line.as_bytes()).is_err() || file.flush().is_err() {
        logger.file = None;
    }
}

/// 初始化日志文件（可重复调用，后一次生效）。`dir` 不存在时自动创建。
pub fn init(dir: &Path) -> io::Result<()> {
    let mut guard = slot();
    // 先清除旧状态：初始化失败后后续日志应静默丢弃，而不是写入旧文件。
    *guard = None;
    fs::create_dir_all(dir)?;
    let path = dir.join("oml.log");
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    *guard = Some(Logger {
        file: Some(file),
        path,
    });
    Ok(())
}

/// 当前生效的日志文件路径；尚未成功初始化时为 `None`。
pub fn log_path() -> Option<PathBuf> {
    slot().as_ref().map(|logger| logger.path.clone())
}

/// 写入 INFO 行。
pub fn info(message: &str) {
    write_line("INFO", message);
}

/// 写入 WARN 行。
pub fn warn(message: &str) {
    write_line("WARN", message);
}

/// 写入 ERROR 行。
pub fn error(message: &str) {
    write_line("ERROR", message);
}
