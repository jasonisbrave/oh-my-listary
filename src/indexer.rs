//! 自建文件索引（indexer lane 实现）。
//!
//! 契约见 `docs/rust-design.md` §5「Pass 2 契约」；语义对照 `oml/indexer.py`。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::filesearch::FileHit;
// 实现 lane 会在此模块直接使用 rusqlite 连接；桩阶段先标明依赖被使用。
use rusqlite as _;

pub const SCHEMA_VERSION: i32 = 2;
pub const INDEX_FILENAME: &str = "index.sqlite3";
pub const CANDIDATE_FACTOR: usize = 20;
pub const CANDIDATE_CAP: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexError {
    Open(String),
    Sqlite(String),
    Rescan { path: String, message: String },
    Closed,
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IndexError::Open(message) => write!(f, "打开索引失败：{message}"),
            IndexError::Sqlite(message) => write!(f, "索引数据库错误：{message}"),
            IndexError::Rescan { path, message } => {
                write!(f, "重扫目录失败：{path}（{message}）")
            }
            IndexError::Closed => write!(f, "索引已关闭"),
        }
    }
}

impl std::error::Error for IndexError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub entries: i64,
    pub dirs: i64,
    pub files: i64,
    pub scanning: bool,
    pub last_scan_iso: Option<String>,
    pub errors: i64,
    pub last_scan_errors: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanProgress {
    pub entries: u64,
    pub dirs: u64,
    pub files: u64,
    pub errors: u64,
}

/// 扫描进度回调：在扫描线程上调用，不得阻塞。
pub type ScanProgressCallback = Arc<dyn Fn(ScanProgress) + Send + Sync>;

pub fn is_reparse_point(st_file_attributes: u32) -> bool {
    let _ = st_file_attributes;
    todo!("Pass 2 未实现：indexer::is_reparse_point")
}

pub fn default_roots() -> Vec<String> {
    todo!("Pass 2 未实现：indexer::default_roots")
}

pub struct FileIndex;

impl FileIndex {
    pub fn open(
        data_dir: &Path,
        roots: Option<&[String]>,
        exclude_names: &[String],
        exclude_paths: &[String],
    ) -> Result<FileIndex, IndexError> {
        let _ = (data_dir, roots, exclude_names, exclude_paths);
        Err(IndexError::Open(
            "Pass 2 未实现：FileIndex::open".to_string(),
        ))
    }

    pub fn start_scan(
        &self,
        rebuild: bool,
        progress: Option<ScanProgressCallback>,
    ) -> Result<(), IndexError> {
        let _ = (rebuild, progress);
        Err(IndexError::Sqlite(
            "Pass 2 未实现：FileIndex::start_scan".to_string(),
        ))
    }

    pub fn cancel_scan(&self) {
        todo!("Pass 2 未实现：FileIndex::cancel_scan")
    }

    pub fn wait_idle(&self, timeout: Option<Duration>) -> bool {
        let _ = timeout;
        todo!("Pass 2 未实现：FileIndex::wait_idle")
    }

    pub fn is_path_excluded(&self, path: &str) -> bool {
        let _ = path;
        todo!("Pass 2 未实现：FileIndex::is_path_excluded")
    }

    pub fn stats(&self) -> IndexStats {
        todo!("Pass 2 未实现：FileIndex::stats")
    }

    pub fn rescan_dir(&self, path: &str) -> Result<usize, IndexError> {
        Err(IndexError::Rescan {
            path: path.to_string(),
            message: "Pass 2 未实现：FileIndex::rescan_dir".to_string(),
        })
    }

    pub fn remove_subtree(&self, path: &str) -> Result<(usize, usize), IndexError> {
        Err(IndexError::Rescan {
            path: path.to_string(),
            message: "Pass 2 未实现：FileIndex::remove_subtree".to_string(),
        })
    }

    pub fn rescan_tree(&self, path: &str) -> Result<usize, IndexError> {
        Err(IndexError::Rescan {
            path: path.to_string(),
            message: "Pass 2 未实现：FileIndex::rescan_tree".to_string(),
        })
    }

    pub fn search(&self, terms: &[String], limit: usize) -> Vec<FileHit> {
        let _ = (terms, limit);
        todo!("Pass 2 未实现：FileIndex::search")
    }

    pub fn close(&self, timeout: Option<Duration>) -> bool {
        let _ = timeout;
        todo!("Pass 2 未实现：FileIndex::close")
    }
}

impl Drop for FileIndex {
    fn drop(&mut self) {
        let _ = self.close(Some(Duration::from_secs(3)));
    }
}
