//! 面板状态模型（PALETTE lane 实现）。

use crate::filesearch::{Backend, ScoredFile};
use crate::search::Scored;
use crate::win::window::WindowItem;

/// 面板列表条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Window { item: WindowItem, scored: Scored },
    File { scored: ScoredFile },
}

/// 面板视图模型。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaletteModel {
    pub query: String,
    pub entries: Vec<Entry>,
    pub selected: usize,
    pub window_count: usize,
    pub status: String,
    pub notice: Option<String>,
    /// 文件搜索正在进行（显示加载提示）。
    pub file_pending: bool,
    pub file_backend: Option<Backend>,
    /// 第一个可见行的行下标（含组标题；见 `ui::layout`）。唯一滚动状态：
    /// 滚轮增减后夹到 `Layout::max_first_row`；选择变化后用 `ui::layout::first_row_to_show` 重算。
    pub first_visible_row: usize,
}

impl PaletteModel {
    /// 创建空模型。
    pub fn new() -> Self {
        Self::default()
    }

    /// 查询或窗口列表变化时重建窗口条目；空查询可展示最近使用。
    pub fn set_query(&mut self, _query: &str, _windows: &[WindowItem]) {}

    /// 文件搜索结果到达时更新文件条目。
    pub fn set_files(&mut self, _files: Option<Vec<ScoredFile>>) {}

    /// 上下移动选中项。
    pub fn move_selection(&mut self, _delta: i32) {}

    /// 直接选中指定索引（越界时忽略）。
    pub fn select_index(&mut self, _index: usize) {}

    /// 选中第一项。
    pub fn home(&mut self) {}

    /// 选中最后一项。
    pub fn end(&mut self) {}

    /// 上翻一页。
    pub fn page_up(&mut self) {}

    /// 下翻一页。
    pub fn page_down(&mut self) {}

    /// 当前选中条目；列表为空时返回 `None`。
    pub fn current(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }
}
