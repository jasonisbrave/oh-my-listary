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

impl Entry {
    /// 条目图标缓存键：窗口按 exe 路径归一化，文件按目录/小写扩展名。
    pub fn icon_key(&self) -> String {
        match self {
            Entry::Window { item, .. } => crate::win::icon::window_icon_key(&item.exe_path),
            Entry::File { scored } => {
                crate::win::icon::file_icon_key(scored.hit.is_dir, &scored.hit.name)
            }
        }
    }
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

    /// Alt+数字直选的目标下标：主键盘 `0`–`9` 的虚拟键码，`1`–`9` → 第 1–9 项，
    /// `0` → 第 10 项；其他键返回 `None`。
    ///
    /// 不映射小键盘 `VK_NUMPAD0`–`VK_NUMPAD9`：Alt 按住时小键盘数字要留给 Windows
    /// Alt 码输入（如 Alt+0169），不能触发直选。
    pub fn digit_to_index(vk: u16) -> Option<usize> {
        let digit = match vk {
            0x30..=0x39 => vk - 0x30,
            _ => return None,
        };
        Some(if digit == 0 {
            9
        } else {
            usize::from(digit - 1)
        })
    }

    /// 按 Alt+数字的虚拟键码直选条目；没有对应结果时返回 `None` 且不改变选择。
    ///
    /// 不要求查询为空：Alt 不参与文本输入，带查询时同样直选当前结果列表的第 N 项。
    pub fn select_by_digit(&mut self, vk: u16) -> Option<usize> {
        let index = Self::digit_to_index(vk)?;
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
