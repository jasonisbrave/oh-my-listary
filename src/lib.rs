//! oh-my-listary 的 Rust 重写（Pass 1 工程骨架）。
//!
//! 设计契约见 `docs/rust-design.md`；本 crate 仅支持 Windows。

#[cfg(not(windows))]
compile_error!("oh-my-listary 仅支持 Windows");

/// 包版本，来源于 `Cargo.toml`。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// 确保 bundled SQLite 依赖在 R0 即进入编译面（Pass 2 的 indexer 才会实际使用）。
const _: usize = size_of::<rusqlite::Connection>();

pub mod app;
pub mod autostart;
pub mod cli;
pub mod config;
pub mod everything;
pub mod filesearch;
pub mod hotkey;
pub mod launcher;
pub mod logging;
pub mod messages;
pub mod search;
pub mod single_instance;
pub mod tray;
pub mod ui;
pub mod win;
