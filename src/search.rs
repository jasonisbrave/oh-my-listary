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

fn find_subslice(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 与 Python `_subsequence_score` 一致的匹配分：输入为空查询时得 0，
/// 未匹配返回 `None`。
#[doc(hidden)]
pub fn subsequence_score(query: &str, text: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let query_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let text_chars: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    if let Some(direct) = find_subslice(&text_chars, &query_chars) {
        let mut score = 1000 - direct as i32;
        if direct == 0 {
            score += 200;
        } else if !text_chars[direct - 1].is_alphanumeric() {
            score += 120;
        }
        return Some(score);
    }

    let mut pos = 0usize;
    let mut score = 0i32;
    let mut streak = 0i32;
    let mut first: Option<usize> = None;
    for ch in &query_chars {
        let found = text_chars
            .get(pos..)?
            .iter()
            .position(|candidate| candidate == ch)?
            + pos;
        if first.is_none() {
            first = Some(found);
        }
        if found == pos && pos > 0 {
            streak += 1;
            score += 6 + streak * 3;
        } else {
            streak = 0;
            score += 2;
        }
        if found == 0 || !text_chars[found - 1].is_alphanumeric() {
            score += 12;
        }
        pos = found + 1;
    }
    let first = first.unwrap_or(0).min(40) as i32;
    Some(score - first)
}

/// 对单个字段计算词项匹配分；空字段或未匹配返回 `None`。
fn score_field(term: &str, text: &str) -> Option<i32> {
    if text.is_empty() {
        return None;
    }
    subsequence_score(term, text)
}

/// 计算查询对单个窗口的匹配分；不匹配返回 `None`。
pub fn score_window(query: &str, item: &WindowItem) -> Option<Scored> {
    let query = normalize_text(query);
    if query.is_empty() {
        return Some(Scored::default());
    }

    let title = normalize_text(&item.title);
    let exe_name = normalize_text(&item.exe_name);
    let class_name = normalize_text(&item.class_name);
    let fields = [title.as_str(), exe_name.as_str(), class_name.as_str()];

    let mut scored = Scored::default();
    for (term_idx, term) in query.split_whitespace().enumerate() {
        let mut best: Option<(i32, usize)> = None;
        for (field_idx, field) in fields.iter().enumerate() {
            if let Some(score) = score_field(term, field)
                && best.is_none_or(|(best_score, _)| score > best_score)
            {
                best = Some((score, field_idx));
            }
        }
        let (score, field_idx) = best?;
        scored.score += score;
        match field_idx {
            0 => scored.title_hits.push(term_idx),
            1 => scored.exe_hits.push(term_idx),
            _ => scored.class_hits.push(term_idx),
        }
    }
    Some(scored)
}

/// 过滤并排序窗口列表（按分数降序、稳定次序兜底）。
pub fn rank_windows<'a>(
    query: &str,
    items: &'a [WindowItem],
    limit: usize,
) -> Vec<(&'a WindowItem, Scored)> {
    let mut ranked: Vec<(&WindowItem, Scored)> = items
        .iter()
        .filter_map(|item| score_window(query, item).map(|scored| (item, scored)))
        .collect();
    ranked.sort_by(|(a_item, a_score), (b_item, b_score)| {
        b_score.score.cmp(&a_score.score).then_with(|| {
            a_item
                .title
                .to_lowercase()
                .cmp(&b_item.title.to_lowercase())
        })
    });
    ranked.truncate(limit);
    ranked
}
