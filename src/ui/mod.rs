//! 面板 UI 子模块。

use std::sync::Arc;

use crate::config::Config;
use crate::filesearch::{FileResults, FileSearchWorker};

pub mod layout;
pub mod model;
pub mod paint;
pub mod theme;

/// 面板窗口控制器。
#[derive(Debug)]
pub struct Palette;

impl Palette {
    /// 创建面板窗口并初始化绘制资源。
    pub fn new(
        _owner_hwnd: isize,
        _config: &Config,
        _worker: Arc<FileSearchWorker>,
    ) -> Result<Palette, String> {
        Err("未实现：ui".to_string())
    }

    /// 显示面板并聚焦搜索框。
    pub fn show(&mut self, _config: &Config) {}

    /// 隐藏面板。
    pub fn hide(&mut self) {}

    /// 切换面板显示状态。
    pub fn toggle(&mut self, _config: &Config) {}

    /// 当前是否可见。
    pub fn is_visible(&self) -> bool {
        false
    }

    /// 应用新的配置与搜索 worker（含重新配置文件搜索 worker）。
    pub fn apply_settings(&mut self, _config: &Config, _worker: Arc<FileSearchWorker>) {}

    /// 处理 `WM_APP_FILE_RESULT` 投递来的文件搜索结果（有效期/释放规则见设计文档 §4）。
    pub fn on_file_results(&mut self, _results: FileResults) {}

    /// 销毁面板窗口与资源。
    pub fn destroy(self) {}
}
