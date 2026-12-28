//! 空查询按最近使用排序与非空查询兼容性测试。

use std::collections::HashMap;

use oml::config::RecencyEntry;
use oml::search::{RECENT_ACTIVE_WINDOW_MS, rank_windows, rank_windows_with_recency};
use oml::win::window::WindowItem;

const NOW: u64 = 10_000_000_000;

fn window(hwnd: isize, title: &str, exe: &str) -> WindowItem {
    WindowItem {
        hwnd,
        title: title.to_string(),
        class_name: "TestClass".to_string(),
        pid: 100 + hwnd as u32,
        exe_path: format!(r"C:\apps\{exe}"),
        exe_name: exe.to_string(),
        aumid: None,
    }
}

fn entry(count: u32, last: u64) -> RecencyEntry {
    RecencyEntry { count, last }
}

fn titles<'a>(ranked: &[(&'a WindowItem, oml::search::Scored)]) -> Vec<&'a str> {
    ranked.iter().map(|(item, _)| item.title.as_str()).collect()
}

#[test]
fn empty_query_recent_30d_first_by_last_desc() {
    let items = vec![
        window(1, "Alpha", "alpha.exe"),
        window(2, "Beta", "beta.exe"),
        window(3, "Gamma", "gamma.exe"),
        window(4, "Delta", "delta.exe"),
    ];
    let mut recency = HashMap::new();
    recency.insert("alpha.exe".to_string(), entry(50, NOW - 1000));
    recency.insert("beta.exe".to_string(), entry(1, NOW - 500));
    recency.insert(
        "gamma.exe".to_string(),
        entry(1, NOW - RECENT_ACTIVE_WINDOW_MS),
    );
    recency.insert(
        "delta.exe".to_string(),
        entry(999, NOW - RECENT_ACTIVE_WINDOW_MS - 1),
    );
    let ranked = rank_windows_with_recency("", &items, 10, &recency, NOW);
    assert_eq!(titles(&ranked), vec!["Beta", "Alpha", "Gamma", "Delta"]);
}

#[test]
fn outside_30d_sorted_by_count_then_title() {
    let items = vec![
        window(1, "zebra", "zebra.exe"),
        window(2, "Apple", "apple.exe"),
        window(3, "mango", "mango.exe"),
        window(4, "banana", "banana.exe"),
    ];
    let old = NOW - RECENT_ACTIVE_WINDOW_MS - 1;
    let mut recency = HashMap::new();
    recency.insert("zebra.exe".to_string(), entry(1, old));
    recency.insert("apple.exe".to_string(), entry(5, old));
    recency.insert("mango.exe".to_string(), entry(5, old));
    recency.insert("banana.exe".to_string(), entry(9, old));
    let ranked = rank_windows_with_recency("", &items, 10, &recency, NOW);
    assert_eq!(titles(&ranked), vec!["banana", "Apple", "mango", "zebra"]);
}

#[test]
fn active_tie_breaks_by_count_then_title() {
    let items = vec![
        window(1, "delta", "delta.exe"),
        window(2, "Charlie", "charlie.exe"),
        window(3, "bravo", "bravo.exe"),
    ];
    let last = NOW - 10;
    let mut recency = HashMap::new();
    recency.insert("delta.exe".to_string(), entry(1, last));
    recency.insert("charlie.exe".to_string(), entry(3, last));
    recency.insert("bravo.exe".to_string(), entry(3, last));
    let ranked = rank_windows_with_recency("", &items, 10, &recency, NOW);
    assert_eq!(titles(&ranked), vec!["bravo", "Charlie", "delta"]);
}

#[test]
fn non_empty_query_matches_rank_windows_exactly() {
    let items = vec![
        window(1, "Visual Studio Code", "code.exe"),
        window(2, "Chrome 文档", "chrome.exe"),
        window(3, "Notepad", "notepad.exe"),
    ];
    let mut recency = HashMap::new();
    recency.insert("chrome.exe".to_string(), entry(100, NOW - 10));
    recency.insert("code.exe".to_string(), entry(5, NOW - 20));
    for query in ["co", "chrome", "notepad", "zzz"] {
        let expected = rank_windows(query, &items, 10);
        let actual = rank_windows_with_recency(query, &items, 10, &recency, NOW);
        assert_eq!(actual, expected, "query={query:?}");
    }
}

#[test]
fn no_recency_data_equals_title_order() {
    let items = vec![
        window(1, "Zeta", "z.exe"),
        window(2, "alpha", "a.exe"),
        window(3, "Beta", "b.exe"),
    ];
    let ranked = rank_windows("", &items, 10);
    assert_eq!(titles(&ranked), vec!["alpha", "Beta", "Zeta"]);
    let empty = HashMap::new();
    let with_empty = rank_windows_with_recency("", &items, 10, &empty, NOW);
    assert_eq!(titles(&with_empty), vec!["alpha", "Beta", "Zeta"]);
}

#[test]
fn limit_is_respected_for_empty_query() {
    let items = vec![
        window(1, "Zeta", "z.exe"),
        window(2, "alpha", "a.exe"),
        window(3, "Beta", "b.exe"),
    ];
    let ranked = rank_windows_with_recency("", &items, 2, &HashMap::new(), NOW);
    assert_eq!(titles(&ranked), vec!["alpha", "Beta"]);
}
