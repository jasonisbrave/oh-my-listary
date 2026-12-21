//! 目录变化监听与批量合并（watcher lane 实现）。
//!
//! 契约见 `docs/rust-design.md` §5「Pass 2 契约」；语义对照 `oml/watcher.py`。

use std::sync::Arc;
use std::time::Duration;

/// 解析 ReadDirectoryChangesW 的缓冲区：返回 (动作, 相对路径)；非法条目跳过。
pub fn parse_changes(data: &[u8]) -> Vec<(u32, String)> {
    let _ = data;
    todo!("Pass 2 未实现：watcher::parse_changes")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeBatch {
    pub dirs: Vec<String>,
    pub subtrees: Vec<String>,
    pub overflow: bool,
}

pub type PathPredicate = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct ChangeCoalescer;

impl ChangeCoalescer {
    pub fn new(
        root: Option<&str>,
        is_excluded: Option<PathPredicate>,
        max_pending: usize,
    ) -> ChangeCoalescer {
        let _ = (root, is_excluded, max_pending);
        todo!("Pass 2 未实现：ChangeCoalescer::new")
    }

    pub fn overflowed(&self) -> bool {
        todo!("Pass 2 未实现：ChangeCoalescer::overflowed")
    }

    pub fn pending_count(&self) -> usize {
        todo!("Pass 2 未实现：ChangeCoalescer::pending_count")
    }

    pub fn mark_overflow(&self) {
        todo!("Pass 2 未实现：ChangeCoalescer::mark_overflow")
    }

    pub fn add(&self, path: &str) {
        let _ = path;
        todo!("Pass 2 未实现：ChangeCoalescer::add")
    }

    pub fn take_batch(&self, max_dirs: usize) -> ChangeBatch {
        let _ = max_dirs;
        todo!("Pass 2 未实现：ChangeCoalescer::take_batch")
    }
}

pub type ChangeCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type OverflowCallback = Arc<dyn Fn() + Send + Sync>;
pub type ErrorCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub struct DirectoryWatcher;

impl DirectoryWatcher {
    pub fn new(
        root: &str,
        on_change: ChangeCallback,
        is_excluded: Option<PathPredicate>,
        on_overflow: Option<OverflowCallback>,
        on_error: Option<ErrorCallback>,
        buffer_size: usize,
    ) -> Result<DirectoryWatcher, String> {
        let _ = (
            root,
            on_change,
            is_excluded,
            on_overflow,
            on_error,
            buffer_size,
        );
        Err("Pass 2 未实现：DirectoryWatcher::new".to_string())
    }

    pub fn start(&self) -> Result<(), String> {
        Err("Pass 2 未实现：DirectoryWatcher::start".to_string())
    }

    pub fn is_alive(&self) -> bool {
        todo!("Pass 2 未实现：DirectoryWatcher::is_alive")
    }

    pub fn stop(&self, timeout: Duration) {
        let _ = timeout;
        todo!("Pass 2 未实现：DirectoryWatcher::stop")
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        self.stop(Duration::from_secs(3));
    }
}
