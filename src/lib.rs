//! oh-my-listary 的 Rust 重写（Pass 1 工程骨架）。
//!
//! 设计契约见 `docs/rust-design.md`；本 crate 仅支持 Windows。

#[cfg(not(windows))]
compile_error!("oh-my-listary 仅支持 Windows");

/// 包版本，来源于 `Cargo.toml`。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod app;
pub mod autostart;
pub mod cli;
pub mod config;
pub mod everything;
pub mod filesearch;
pub mod hotkey;
pub mod index_service;
pub mod indexer;
pub mod launcher;
pub mod logging;
pub mod messages;
pub mod pinyin;
pub mod recency;
pub mod search;
pub mod settings_form;
pub mod single_instance;
pub mod tray;
pub mod ui;
pub mod watcher;
pub mod win;
