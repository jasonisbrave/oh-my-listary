//! 面板状态模型（PALETTE lane 实现）。

use crate::filesearch::{Backend, ScoredFile};
use crate::search::{Scored, rank_windows, rank_windows_with_recency};
use crate::win::window::WindowItem;

/// 翻页移动的条目数。
pub const PAGE_SIZE: usize = 8;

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

    fn clamp_selection(&mut self) {
        if self.entries.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.entries.len() {
            self.selected = self.entries.len() - 1;
        }
    }

    /// 查询或窗口列表变化时重建窗口条目；空查询可展示最近使用。
    pub fn set_query(&mut self, query: &str, windows: &[WindowItem]) {
        self.query = query.to_string();

        let mut entries: Vec<Entry> = Vec::new();
        if query.trim().is_empty() {
            entries.extend(
                rank_windows_with_recency(
                    query,
                    windows,
                    windows.len(),
                    &crate::recency::current(),
                    crate::config::now_unix_ms(),
                )
                .into_iter()
                .map(|(item, scored)| Entry::Window {
                    item: item.clone(),
                    scored,
                }),
            );
        } else {
            entries.extend(rank_windows(query, windows, windows.len()).into_iter().map(
                |(item, scored)| Entry::Window {
                    item: item.clone(),
                    scored,
                },
            ));
        }
        self.window_count = entries.len();

        // 保留现有文件条目，排在窗口条目之后。
        entries.extend(
            self.entries
                .drain(..)
                .filter(|entry| matches!(entry, Entry::File { .. })),
        );
        self.entries = entries;
        self.clamp_selection();
    }

    /// 文件搜索结果到达时更新文件条目。
    pub fn set_files(&mut self, files: Option<Vec<ScoredFile>>) {
        self.entries
            .retain(|entry| !matches!(entry, Entry::File { .. }));
        if let Some(files) = files {
            self.entries
                .extend(files.into_iter().map(|scored| Entry::File { scored }));
        }
        self.clamp_selection();
    }

    /// 上下移动选中项。
    pub fn move_selection(&mut self, delta: i32) {
        if self.entries.is_empty() {
            self.selected = 0;
            return;
        }
        let last = self.entries.len() - 1;
        let current = self.selected.min(last);
        if delta < 0 {
            self.selected = current.saturating_sub(delta.unsigned_abs() as usize);
        } else {
            self.selected = current.saturating_add(delta as usize).min(last);
        }
    }

    /// 直接选中指定索引（越界时忽略）。
    pub fn select_index(&mut self, index: usize) {
        if index < self.entries.len() {
            self.selected = index;
        }
    }

    /// 数字键直选的目标下标：`1`–`9` → 第 1–9 项，`0` → 第 10 项。
    ///
    /// 返回 `None` 表示这个字符不是直选键，调用方应让它作为普通输入
    /// 交给输入框；返回 `Some(None)` 表示是直选键但当前没有对应结果，应忽略。
    pub fn digit_to_index(ch: char) -> Option<Option<usize>> {
        match ch {
            '1'..='9' => Some(Some(ch as usize - '1' as usize)),
            '0' => Some(Some(9)),
            _ => None,
        }
    }

    /// 查询为空（未筛选）时数字键才直选；查询非空时数字是正常输入。
    pub fn digit_select_applies(&self) -> bool {
        self.query.trim().is_empty()
    }

    /// 按数字键直选条目；没有对应结果时返回 `None` 且不改变选择。
    pub fn select_by_digit(&mut self, ch: char) -> Option<usize> {
        let index = Self::digit_to_index(ch)??;
        if index >= self.entries.len() {
            return None;
        }
        self.selected = index;
        Some(index)
    }

    /// 选中第一项。
    pub fn home(&mut self) {
        self.selected = 0;
    }

    /// 选中最后一项。
    pub fn end(&mut self) {
        self.selected = self.entries.len().saturating_sub(1);
    }

    /// 上翻一页。
    pub fn page_up(&mut self) {
        self.move_selection(-(PAGE_SIZE as i32));
    }

    /// 下翻一页。
    pub fn page_down(&mut self) {
        self.move_selection(PAGE_SIZE as i32);
    }

    /// 当前选中条目；列表为空时返回 `None`。
    pub fn current(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }
}
