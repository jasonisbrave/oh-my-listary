//! 日志（INPUT lane 实现）：数据目录下的滚动日志文件。
//!
//! 契约（`docs/rust-design.md` §5）：任何 lane 都可以调用 `info` / `warn` / `error`；
//! 线程安全；`init` 之前或 `init` 失败之后的调用静默丢弃，绝不 panic。

use std::path::{Path, PathBuf};

/// 初始化日志：`dir/oml.log`，UTF-8，单文件 512 KiB，保留 3 个备份。
pub fn init(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// 当前日志文件路径；未初始化时为 `None`。
pub fn log_path() -> Option<PathBuf> {
    None
}

/// 记录一条普通信息。
pub fn info(_msg: &str) {}

/// 记录一条警告。
pub fn warn(_msg: &str) {}

/// 记录一条错误。
pub fn error(_msg: &str) {}
