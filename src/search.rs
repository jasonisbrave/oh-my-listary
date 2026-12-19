//! 窗口搜索与匹配打分（PALETTE lane 实现）。

use crate::win::window::WindowItem;

/// 搜索打分结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scored {
    pub score: i32,
    pub title_hits: Vec<usize>,
    pub exe_hits: Vec<usize>,
    pub class_hits: Vec<usize>,
}

/// 规范化查询/标题：去首尾空白并移除零宽字符。
pub fn normalize_text(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
            )
        })
        .collect()
}

/// 计算查询对单个窗口的匹配分；不匹配返回 `None`。
pub fn score_window(_query: &str, _item: &WindowItem) -> Option<Scored> {
    None
}

/// 过滤并排序窗口列表（按分数降序、稳定次序兜底）。
pub fn rank_windows<'a>(
    _query: &str,
    _items: &'a [WindowItem],
    _limit: usize,
) -> Vec<(&'a WindowItem, Scored)> {
    Vec::new()
}
