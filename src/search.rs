//! 窗口搜索与匹配打分（PALETTE lane 实现）。

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::config::RecencyEntry;
use crate::win::window::WindowItem;

/// 空查询时「最近使用」的有效窗口：30 天（毫秒）。
pub const RECENT_ACTIVE_WINDOW_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// 搜索打分结果。
///
/// 命中下标单位：
/// - `title_hits` / `exe_hits`：被命中字符在原始（未归一化）`title` / `exe_name` 字符串的
///   UTF-16 码元序列中的起始下标（BMP 字符占 1 个码元，emoji 等增补平面字符占 2 个）；
///   多个查询词依次追加，每个词一组，组内按匹配顺序（子串为连续区间，子序列为各字符位置）。
/// - `class_hits`：被命中词在查询中的序号（保留旧行为，当前无消费者）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scored {
    pub score: i32,
    pub title_hits: Vec<usize>,
    pub exe_hits: Vec<usize>,
    pub class_hits: Vec<usize>,
}

const ZERO_WIDTH_CHARS: [char; 5] = ['\u{200B}', '\u{200C}', '\u{200D}', '\u{2060}', '\u{FEFF}'];

/// 规范化查询/标题：去首尾空白并移除零宽字符。
pub fn normalize_text(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| !ZERO_WIDTH_CHARS.contains(c))
        .collect()
}

/// 将原始字符串的 UTF-16 码元下标映射为 [`normalize_text`] 结果中的字符下标。
///
/// 用于绘制高亮：落在被裁掉的首尾空白或零宽字符上的下标不会映射到任何字符。
pub fn normalized_char_indices(raw: &str, utf16_hits: &[usize]) -> Vec<usize> {
    if utf16_hits.is_empty() {
        return Vec::new();
    }
    let trimmed = raw.trim();
    let base = raw.as_ptr() as usize;
    let trim_start = trimmed.as_ptr() as usize - base;
    let trim_end = trim_start + trimmed.len();
    let mut out = Vec::new();
    let mut utf16 = 0_usize;
    let mut char_index = 0_usize;
    for (byte_index, ch) in raw.char_indices() {
        let kept =
            byte_index >= trim_start && byte_index < trim_end && !ZERO_WIDTH_CHARS.contains(&ch);
        if kept {
            if utf16_hits.contains(&utf16) {
                out.push(char_index);
            }
            char_index += 1;
        }
        utf16 += ch.len_utf16();
    }
    out
}

/// 规范化后的匹配字符及其在原始字符串 UTF-16 码元序列中的起始下标。
struct MappedChar {
    ch: char,
    orig_utf16: usize,
}

/// 按现有匹配归一化（`trim`、去零宽、`char::to_lowercase`）展开原始字符串，
/// 并记录每个结果字符来自原串的哪个 UTF-16 码元。
fn mapped_chars(raw: &str) -> Vec<MappedChar> {
    let trimmed = raw.trim();
    let trim_start = trimmed.as_ptr() as usize - raw.as_ptr() as usize;
    let trim_end = trim_start + trimmed.len();
    let mut out = Vec::new();
    let mut utf16 = 0_usize;
    for (byte_index, ch) in raw.char_indices() {
        let start = utf16;
        utf16 += ch.len_utf16();
        if byte_index < trim_start || byte_index >= trim_end || ZERO_WIDTH_CHARS.contains(&ch) {
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(MappedChar {
                ch: lower,
                orig_utf16: start,
            });
        }
    }
    out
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

/// 与 Python `_subsequence_score` 一致的匹配：返回分数和命中字符在 `text_chars` 中的下标。
fn match_chars(query: &str, text_chars: &[char]) -> Option<(i32, Vec<usize>)> {
    let query_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if query_chars.is_empty() {
        return Some((0, Vec::new()));
    }
    if let Some(direct) = find_subslice(text_chars, &query_chars) {
        let mut score = 1000 - direct as i32;
        if direct == 0 {
            score += 200;
        } else if !text_chars[direct - 1].is_alphanumeric() {
            score += 120;
        }
        return Some((score, (direct..direct + query_chars.len()).collect()));
    }

    let mut pos = 0usize;
    let mut score = 0i32;
    let mut streak = 0i32;
    let mut first: Option<usize> = None;
    let mut hits = Vec::with_capacity(query_chars.len());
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
        hits.push(found);
        pos = found + 1;
    }
    let first = first.unwrap_or(0).min(40) as i32;
    Some((score - first, hits))
}

/// 与 Python `_subsequence_score` 一致的匹配分：输入为空查询时得 0，
/// 未匹配返回 `None`。
#[doc(hidden)]
pub fn subsequence_score(query: &str, text: &str) -> Option<i32> {
    let text_chars: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    match_chars(query, &text_chars).map(|(score, _)| score)
}

/// 对单个字段计算词项匹配分，并返回命中字符在原始字段 UTF-16 码元序列中的下标。
pub(crate) fn score_field_with_hits(term: &str, raw_text: &str) -> Option<(i32, Vec<usize>)> {
    if normalize_text(raw_text).is_empty() {
        return None;
    }
    let mapped = mapped_chars(raw_text);
    let text_chars: Vec<char> = mapped.iter().map(|mapped| mapped.ch).collect();
    let (score, positions) = match_chars(term, &text_chars)?;
    let hits = positions
        .into_iter()
        .map(|position| mapped[position].orig_utf16)
        .collect();
    Some((score, hits))
}

/// 拼音首字母命中分数，与标题词首匹配同级（精确/前缀匹配为 1200，与之一致，不高于）。
const PYINYIN_TITLE_SCORE: i32 = 1200;

/// 拼音首字母匹配：查询词只含 ASCII 字母且等于内置表中某个中文名的首字母，
/// 且该中文名出现在字段中时命中，返回中文名各字符的 UTF-16 下标（高亮整个中文名）。
///
/// 分数与「标题词首匹配」同级（`match_chars` 在字段开头命中时为 1200），
/// 且最高不超过 1200：精确/前缀匹配仍排在前面。
pub(crate) fn pinyin_score_field(term: &str, raw_text: &str) -> Option<(i32, Vec<usize>)> {
    if term.is_empty() || !term.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    let mapped = mapped_chars(raw_text);
    let text_chars: Vec<char> = mapped.iter().map(|mapped| mapped.ch).collect();
    let mut best: Option<(i32, Vec<usize>)> = None;
    for name in crate::pinyin::match_names(term) {
        let name_chars: Vec<char> = name.chars().collect();
        let Some(start) = find_subslice(&text_chars, &name_chars) else {
            continue;
        };
        // 分数与「标题词首匹配」同级：1200 起，非字段开头时略低以便前缀匹配优先。
        let score = if start == 0 {
            PYINYIN_TITLE_SCORE
        } else {
            PYINYIN_TITLE_SCORE - 1 - start as i32
        };
        let hits: Vec<usize> = (start..start + name_chars.len())
            .map(|position| mapped[position].orig_utf16)
            .collect();
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, hits));
        }
    }
    best
}

/// 计算查询对单个窗口的匹配分；不匹配返回 `None`。
pub fn score_window(query: &str, item: &WindowItem) -> Option<Scored> {
    let query = normalize_text(query);
    if query.is_empty() {
        return Some(Scored::default());
    }

    let raw_fields = [
        item.title.as_str(),
        item.exe_name.as_str(),
        item.class_name.as_str(),
    ];
    let fields = [
        normalize_text(&item.title),
        normalize_text(&item.exe_name),
        normalize_text(&item.class_name),
    ];

    let mut scored = Scored::default();
    for (term_idx, term) in query.split_whitespace().enumerate() {
        let mut best: Option<(i32, usize, Vec<usize>)> = None;
        // 现有匹配优先；拼音首字母只在分数更高时覆盖，平手保留字面命中。
        for (field_idx, field) in fields.iter().enumerate() {
            if field.is_empty() {
                continue;
            }
            if let Some((score, hits)) = score_field_with_hits(term, raw_fields[field_idx])
                && best
                    .as_ref()
                    .is_none_or(|(best_score, _, _)| score > *best_score)
            {
                best = Some((score, field_idx, hits));
            }
        }
        // 拼音首字母：只查标题与 exe 名（只作用于窗口列表，不作用于文件结果）。
        for (field_idx, field) in fields.iter().take(2).enumerate() {
            if field.is_empty() {
                continue;
            }
            if let Some((score, hits)) = pinyin_score_field(term, raw_fields[field_idx])
                && best
                    .as_ref()
                    .is_none_or(|(best_score, _, _)| score > *best_score)
            {
                best = Some((score, field_idx, hits));
            }
        }
        let (score, field_idx, hits) = best?;
        scored.score += score;
        match field_idx {
            0 => scored.title_hits.extend(hits),
            1 => scored.exe_hits.extend(hits),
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
    rank_windows_with_recency(query, items, limit, &HashMap::new(), 0)
}

/// 过滤并排序窗口列表；空查询按最近使用记录排序，非空查询保持分数排序不变。
///
/// 空查询时：最近 30 天内使用过的应用（`last` 降序）排在前面；其余按 `count` 降序、
/// 再标题小写升序。非空查询忽略 `recency`。
pub fn rank_windows_with_recency<'a>(
    query: &str,
    items: &'a [WindowItem],
    limit: usize,
    recency: &HashMap<String, RecencyEntry>,
    now_ms: u64,
) -> Vec<(&'a WindowItem, Scored)> {
    if normalize_text(query).is_empty() {
        let mut ranked: Vec<(&WindowItem, Scored)> =
            items.iter().map(|item| (item, Scored::default())).collect();
        ranked.sort_by(|(a_item, _), (b_item, _)| {
            let a = lookup_recency(recency, &a_item.exe_name);
            let b = lookup_recency(recency, &b_item.exe_name);
            let a_active = is_recently_active(a, now_ms);
            let b_active = is_recently_active(b, now_ms);
            b_active
                .cmp(&a_active)
                .then_with(|| {
                    if a_active && b_active {
                        b.last.cmp(&a.last)
                    } else {
                        Ordering::Equal
                    }
                })
                .then_with(|| b.count.cmp(&a.count))
                .then_with(|| {
                    a_item
                        .title
                        .to_lowercase()
                        .cmp(&b_item.title.to_lowercase())
                })
        });
        ranked.truncate(limit);
        return ranked;
    }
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

fn lookup_recency(recency: &HashMap<String, RecencyEntry>, exe_name: &str) -> RecencyEntry {
    recency
        .get(&exe_name.to_lowercase())
        .copied()
        .unwrap_or_default()
}

fn is_recently_active(entry: RecencyEntry, now_ms: u64) -> bool {
    entry.last > 0 && now_ms.saturating_sub(entry.last) <= RECENT_ACTIVE_WINDOW_MS
}
