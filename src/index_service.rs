//! 自建索引服务：扫描、watcher、维护线程的协调（index-service lane 实现）。
//!
//! 契约见 `docs/rust-design.md` §5「Pass 2 契约」；语义对照 `oml/index_service.py`。

use std::path::Path;
use std::time::Duration;

use crate::config::BuiltinConfig;
use crate::filesearch::FileHit;

pub const FULL_SCAN_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const MAINTENANCE_BATCH: usize = 1000;
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
pub const MAX_MAINTENANCE_RETRIES: usize = 3;
pub const WATCH_RESTART_BACKOFF: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceStatus {
    pub entries: i64,
    pub dirs: i64,
    pub files: i64,
    pub scanning: bool,
    pub watching: bool,
    pub active: bool,
    pub last_scan_iso: Option<String>,
    pub errors: i64,
}

/// 内部 Arc，所有方法取 `&self`，可跨线程共享。
pub struct IndexService;

impl IndexService {
    pub fn new(builtin: &BuiltinConfig, data_dir: &Path) -> IndexService {
        let _ = (builtin, data_dir);
        todo!("Pass 2 未实现：IndexService::new")
    }

    pub fn start(&self) -> Result<(), String> {
        Err("Pass 2 未实现：IndexService::start".to_string())
    }

    pub fn activate(&self) -> Result<(), String> {
        Err("Pass 2 未实现：IndexService::activate".to_string())
    }

    pub fn deactivate(&self) {
        todo!("Pass 2 未实现：IndexService::deactivate")
    }

    pub fn ensure_ready(&self) -> Result<(), String> {
        Err("Pass 2 未实现：IndexService::ensure_ready".to_string())
    }

    pub fn rebuild(&self) -> Result<(), String> {
        Err("Pass 2 未实现：IndexService::rebuild".to_string())
    }

    pub fn reconfigure(&self, builtin: &BuiltinConfig) -> Result<(), String> {
        let _ = builtin;
        Err("Pass 2 未实现：IndexService::reconfigure".to_string())
    }

    pub fn search(&self, terms: &[String], limit: usize) -> Vec<FileHit> {
        let _ = (terms, limit);
        todo!("Pass 2 未实现：IndexService::search")
    }

    pub fn status(&self) -> ServiceStatus {
        todo!("Pass 2 未实现：IndexService::status")
    }

    pub fn shutdown(&self) {
        todo!("Pass 2 未实现：IndexService::shutdown")
    }
}

impl Drop for IndexService {
    fn drop(&mut self) {
        self.shutdown();
    }
}
