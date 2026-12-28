//! 移植自 tests/test_search.py 的窗口打分回归测试（PALETTE lane）。

use oml::search::{rank_windows, score_window, subsequence_score};
use oml::win::window::WindowItem;

fn edge_item_with_title(title: &str) -> WindowItem {
    WindowItem {
        hwnd: 1,
        title: title.to_string(),
        class_name: "Chrome_WidgetWin_1".to_string(),
        pid: 123,
        exe_path: r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_string(),
        exe_name: "msedge.exe".to_string(),
        aumid: None,
    }
}

fn edge_item() -> WindowItem {
    edge_item_with_title("OpenCode - 个人 - Microsoft Edge")
}

fn plain_item() -> WindowItem {
    WindowItem {
        hwnd: 2,
        title: "Notepad - notes.txt".to_string(),
        class_name: "Notepad".to_string(),
        pid: 456,
        exe_path: r"C:\Windows\System32\notepad.exe".to_string(),
        exe_name: "notepad.exe".to_string(),
        aumid: None,
    }
}

fn wechat_item() -> WindowItem {
    WindowItem {
        hwnd: 3,
        title: "微信".to_string(),
        class_name: "WeChatMainWndForPC".to_string(),
        pid: 789,
        exe_path: r"C:\Program Files\Tencent\WeChat\WeChat.exe".to_string(),
        exe_name: "WeChat.exe".to_string(),
        aumid: None,
    }
}

fn score(query: &str, item: &WindowItem) -> Option<i32> {
    score_window(query, item).map(|scored| scored.score)
}

#[test]
fn py_test_subsequence_score_baselines() {
    let title = "OpenCode - 个人 - Microsoft Edge";
    assert_eq!(subsequence_score("edge", title), Some(1094));
    assert_eq!(subsequence_score("microsoft edge", title), Some(1104));
    assert_eq!(subsequence_score("个人", title), Some(1109));
    assert_eq!(subsequence_score("OpenCode", title), Some(1200));
    assert_eq!(subsequence_score("opencode", title), Some(1200));
    assert_eq!(subsequence_score("oc", title), Some(16));
    assert_eq!(
        subsequence_score("notepad notes", "Notepad - notes.txt"),
        Some(208)
    );
    assert_eq!(
        subsequence_score("Notepad - notes.txt", "Notepad - notes.txt"),
        Some(1200)
    );
    assert_eq!(
        subsequence_score("notes.txt", "Notepad - notes.txt"),
        Some(1110)
    );
}

#[test]
fn py_test_score_window_baselines_edge_item() {
    let item = edge_item();
    assert_eq!(score("edge", &item), Some(1094));
    assert_eq!(score("个人", &item), Some(1109));
    assert_eq!(score("OpenCode", &item), Some(1200));
    assert_eq!(score("opencode", &item), Some(1200));
    assert_eq!(score("oc", &item), Some(16));
    assert_eq!(score("msedge", &item), Some(1200));
    // class_name 命中
    assert_eq!(score("chrome", &item), Some(1200));
}

#[test]
fn py_test_score_window_baselines_other_items() {
    let plain = plain_item();
    let wechat = wechat_item();
    // 「notepad notes」拆成两词求和：1200 + 1110
    assert_eq!(score("notepad notes", &plain), Some(2310));
    assert_eq!(score("notes", &plain), Some(1110));
    assert_eq!(score("notes.txt", &plain), Some(1110));
    assert_eq!(score("微信", &wechat), Some(1200));
    // P1-15：`wx` 命中内置拼音表「微信」（标题开头，与标题词首匹配同级 1200），旧值为 16。
    assert_eq!(score("wx", &wechat), Some(1200));
    assert_eq!(score("edge", &plain), None);
    assert_eq!(score("notepad", &edge_item()), None);
}

#[test]
fn py_test_subsequence_score_missing_char_returns_none() {
    assert_eq!(subsequence_score("xyz", "OpenCode"), None);
}

#[test]
fn py_test_both_orders_hit() {
    let item = edge_item();
    assert!(score_window("个人 edge", &item).is_some());
    assert!(score_window("edge 个人", &item).is_some());
}

#[test]
fn py_test_word_order_does_not_change_score() {
    let item = edge_item();
    assert_eq!(score("个人 edge", &item), score("edge 个人", &item));
}

#[test]
fn py_test_multi_word_score_is_sum_of_best_per_word() {
    let item = edge_item();
    let expected = score("edge", &item).unwrap() + score("个人", &item).unwrap();
    assert_eq!(score("edge 个人", &item), Some(expected));
}

#[test]
fn py_test_each_word_matches_across_fields() {
    let item = edge_item();
    // 一个词命中标题，另一个词命中 exe_name / class_name
    let expected = score("个人", &item).unwrap() + score("msedge", &item).unwrap();
    assert_eq!(score("个人 msedge", &item), Some(expected));
    assert_eq!(
        score("chrome 个人", &item),
        Some(score("个人", &item).unwrap() + 1200)
    );
}

#[test]
fn py_test_extra_whitespace_splits_words() {
    let item = edge_item();
    assert_eq!(score("  edge   个人  ", &item), score("edge 个人", &item));
    assert_eq!(score("\tedge\n个人\t", &item), score("edge 个人", &item));
}

#[test]
fn py_test_any_unmatched_word_means_no_match() {
    let item = edge_item();
    assert!(score_window("edge 不存在的词zzz", &item).is_none());
    assert!(score_window("qqq edge", &item).is_none());
}

#[test]
fn py_test_single_word_not_in_any_field() {
    assert!(score_window("zzzzzz", &edge_item()).is_none());
}

#[test]
fn py_test_zero_width_in_title() {
    let item = edge_item_with_title(
        "Open\u{200b}Code - 个\u{200c}人 - Microsoft\u{200d} Edge\u{feff}\u{2060}",
    );
    assert_eq!(score("edge", &item), Some(1094));
    assert!(score_window("个人 edge", &item).is_some());
    assert_eq!(score("opencode", &item), Some(1200));
}

#[test]
fn py_test_zero_width_in_query() {
    let item = edge_item();
    assert_eq!(score("ed\u{200b}ge", &item), Some(1094));
    assert_eq!(score("个人\u{2060} edge", &item), score("个人 edge", &item));
}

#[test]
fn py_test_zero_width_in_exe_and_class() {
    let item = WindowItem {
        hwnd: 4,
        title: "无标题窗口".to_string(),
        class_name: "Chrome\u{200b}_WidgetWin_1".to_string(),
        pid: 1,
        exe_path: r"C:\x\msedge.exe".to_string(),
        exe_name: "ms\u{200b}edge.exe".to_string(),
        aumid: None,
    };
    assert_eq!(score("msedge", &item), Some(1200));
    assert_eq!(score("chrome", &item), Some(1200));
}

#[test]
fn py_test_empty_and_whitespace_query_score_zero() {
    let item = edge_item();
    assert_eq!(score("", &item), Some(0));
    assert_eq!(score("   \t\n ", &item), Some(0));
    assert_eq!(
        score("\u{200b}\u{200c}\u{200d}\u{2060}\u{feff}", &item),
        Some(0)
    );
}

#[test]
fn py_test_empty_query_keeps_all_windows_in_rank_order() {
    let items = [edge_item(), plain_item(), wechat_item()];
    let ranked = rank_windows("", &items, 12);
    assert_eq!(ranked.len(), 3);
    assert!(ranked.iter().all(|(_, scored)| scored.score == 0));
    let titles: Vec<String> = ranked.iter().map(|(item, _)| item.title.clone()).collect();
    let mut expected = titles.clone();
    expected.sort_by_key(|a| a.to_lowercase());
    assert_eq!(titles, expected);
}

#[test]
fn py_test_rank_windows_with_multi_word_query() {
    let items = [edge_item(), plain_item(), wechat_item()];
    let ranked = rank_windows("edge 个人", &items, 12);
    let hwnds: Vec<isize> = ranked.iter().map(|(item, _)| item.hwnd).collect();
    assert_eq!(hwnds, vec![1]);
    assert_eq!(ranked[0].1, score_window("edge 个人", &items[0]).unwrap());
}
