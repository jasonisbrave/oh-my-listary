//! 窗口搜索命中下标测试：`title_hits` / `exe_hits` 存原始字符串 UTF-16 码元下标，
//! 覆盖中文、emoji 代理对、组合字符、全角数字/字母、首尾空白与零宽字符。

use oml::search::{Scored, normalized_char_indices, score_window};
use oml::win::window::WindowItem;

fn window(title: &str, exe_name: &str) -> WindowItem {
    WindowItem {
        title: title.to_string(),
        exe_name: exe_name.to_string(),
        ..Default::default()
    }
}

fn hits(query: &str, title: &str, exe_name: &str) -> Scored {
    score_window(query, &window(title, exe_name)).expect("应匹配")
}

#[test]
fn ascii_substring_hits_are_utf16_offsets() {
    let scored = hits("calc", "Calculator", "calc.exe");
    assert_eq!(scored.title_hits, vec![0, 1, 2, 3]);
    assert!(scored.exe_hits.is_empty());

    let scored = hits("notes", "My Notes", "other.exe");
    assert_eq!(scored.title_hits, vec![3, 4, 5, 6, 7]);
    assert!(scored.exe_hits.is_empty());
}

#[test]
fn chinese_title_hits_are_utf16_offsets() {
    // 我0 的1 文2 档3 空4 -5 空6 记7 事8 本9
    let scored = hits("记事", "我的文档 - 记事本", "notepad.exe");
    assert_eq!(scored.title_hits, vec![7, 8]);
    assert!(scored.exe_hits.is_empty());
}

#[test]
fn emoji_surrogate_pairs_count_two_utf16_units() {
    // 😀 占 UTF-16 下标 0、1；空格 2；N 起于 3。
    let scored = hits("notes", "😀 Notes", "");
    assert_eq!(scored.title_hits, vec![3, 4, 5, 6, 7]);

    // A 在 0，😀 在 1、2，B 在 3。
    let scored = hits("b", "A😀B", "");
    assert_eq!(scored.title_hits, vec![3]);

    // 映射回归一化后的字符下标：😀=0，空格=1，N=2，o=3。
    assert_eq!(normalized_char_indices("😀 Notes", &[3, 4]), vec![2, 3]);
}

#[test]
fn combining_characters_keep_raw_utf16_positions() {
    // 分解形式：c0 a1 f2 e3 ◌́4 空5 N6 o7 t8 e9 s10
    let title = "cafe\u{0301} Notes";
    let scored = hits("notes", title, "");
    assert_eq!(scored.title_hits, vec![6, 7, 8, 9, 10]);

    // 单独匹配基字符 e：命中下标 3。
    let scored = hits("e", title, "");
    assert_eq!(scored.title_hits, vec![3]);

    // 高亮映射：归一化保留组合字符，字符下标与码元下标不同（N 是字符 6）。
    assert_eq!(
        normalized_char_indices(title, &[6, 7, 8, 9, 10]),
        vec![6, 7, 8, 9, 10]
    );
}

#[test]
fn full_width_digits_and_letters_match_literally() {
    // Ａ0 Ｂ1 Ｃ2 １3 ２4 ３5 空6 N7
    let title = "ＡＢＣ１２３ Notes";
    let scored = hits("１２３", title, "");
    assert_eq!(scored.title_hits, vec![3, 4, 5]);

    let scored = hits("ａｂｃ", title, "");
    assert_eq!(scored.title_hits, vec![0, 1, 2]);

    // 半角查询不会匹配全角字符（现有匹配不做全半角折叠）。
    assert!(score_window("123", &window(title, "")).is_none());
    assert!(score_window("abc", &window(title, "")).is_none());
}

#[test]
fn case_folding_maps_back_to_original_utf16() {
    let scored = hits("abc", "ABC Notes", "");
    assert_eq!(scored.title_hits, vec![0, 1, 2]);

    // 'İ' 小写展开为 'i' + 组合点，两个归一化字符都映射回原串下标 0；
    // "stan" 命中 s1 t2 a3 n4。
    let scored = hits("stan", "İstanbul", "");
    assert_eq!(scored.title_hits, vec![1, 2, 3, 4]);
    assert_eq!(
        normalized_char_indices("İstanbul", &[1, 2, 3, 4]),
        vec![1, 2, 3, 4]
    );
}

#[test]
fn trimmed_whitespace_and_zero_width_chars_are_skipped() {
    // 空0 空1 零宽2 H3 e4 l5 l6 o7 空8 空9
    let title = "  \u{200B}Hello  ";
    let scored = hits("hello", title, "");
    assert_eq!(scored.title_hits, vec![3, 4, 5, 6, 7]);
    // 归一化后是 "Hello"：字符下标 0..=4。
    assert_eq!(
        normalized_char_indices(title, &[3, 4, 5, 6, 7]),
        vec![0, 1, 2, 3, 4]
    );
    // 落在被裁掉的空白上的下标不会映射到任何字符。
    assert!(normalized_char_indices(title, &[0, 1, 2, 8, 9]).is_empty());
}

#[test]
fn exe_name_hits_go_to_exe_hits() {
    let scored = hits("notepad", "Untitled", "notepad.exe");
    assert!(scored.title_hits.is_empty());
    assert_eq!(scored.exe_hits, vec![0, 1, 2, 3, 4, 5, 6]);

    // 标题与 exe 都命中时，词命中得分更高的字段（标题起始命中得分更高）。
    let scored = hits("code", "Code", "code.exe");
    assert_eq!(scored.title_hits, vec![0, 1, 2, 3]);
    assert!(scored.exe_hits.is_empty());
}

#[test]
fn multi_term_hits_are_appended_group_by_group() {
    // V0 i1 s2 u3 a4 l5 空6 S7 t8 u9 d10 i11 o12 空13 C14 o15 d16 e17
    let scored = hits("vis code", "Visual Studio Code", "");
    assert_eq!(scored.title_hits, vec![0, 1, 2, 14, 15, 16, 17]);
}

#[test]
fn subsequence_hits_report_each_matched_position() {
    // 子序列取每个字符最早出现的位置：v=0，s=2（Visual 中的 s），c=14。
    let scored = hits("vsc", "Visual Studio Code", "");
    assert_eq!(scored.title_hits, vec![0, 2, 14]);
}

#[test]
fn class_only_match_keeps_term_index_behaviour() {
    let mut item = window("Untitled", "app.exe");
    item.class_name = "CustomClass".to_string();
    let scored = score_window("custom", &item).expect("应匹配类名");
    assert!(scored.title_hits.is_empty());
    assert!(scored.exe_hits.is_empty());
    assert_eq!(scored.class_hits, vec![0]);
}
