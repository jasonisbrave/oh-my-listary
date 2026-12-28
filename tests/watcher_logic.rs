//! 文件系统变化解析与增量变化合并的纯逻辑测试（移植自 `tests/test_watcher.py`）。

use std::path::PathBuf;
use std::sync::Arc;

use oml::watcher::{
    ChangeBatch, ChangeCoalescer, ChangeEvent, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
    FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, PathPredicate,
    parse_changes, parse_events, resolve_change_path,
};

fn chain(records: &[(u32, &str)]) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut offsets = Vec::new();
    for (action, name) in records {
        offsets.push(raw.len());
        let encoded: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&action.to_le_bytes());
        raw.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        raw.extend_from_slice(&encoded);
        while raw.len() % 4 != 0 {
            raw.push(0);
        }
    }
    for (index, offset) in offsets.iter().enumerate() {
        let next_offset = if index + 1 < offsets.len() {
            (offsets[index + 1] - offset) as u32
        } else {
            0
        };
        raw[*offset..*offset + 4].copy_from_slice(&next_offset.to_le_bytes());
    }
    raw
}

fn record(next_offset: u32, action: u32, name_len: u32, name: &[u8]) -> Vec<u8> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&next_offset.to_le_bytes());
    raw.extend_from_slice(&action.to_le_bytes());
    raw.extend_from_slice(&name_len.to_le_bytes());
    raw.extend_from_slice(name);
    raw
}

fn listed(changes: &[(u32, String)]) -> Vec<(u32, &str)> {
    changes
        .iter()
        .map(|(action, name)| (*action, name.as_str()))
        .collect()
}

#[test]
fn py_empty_bytes() {
    assert_eq!(parse_changes(b""), []);
}

#[test]
fn py_multiple_records_and_rename_actions() {
    let data = chain(&[
        (1, "added.txt"),
        (2, "删除 文件.txt"),
        (4, "old\\dir"),
        (5, "new\\dir"),
        (3, "modified.log"),
    ]);
    assert_eq!(
        listed(&parse_changes(&data)),
        [
            (1, "added.txt"),
            (2, "删除 文件.txt"),
            (4, "old\\dir"),
            (5, "new\\dir"),
            (3, "modified.log"),
        ]
    );
}

#[test]
fn py_name_with_nul_padding_is_trimmed() {
    let mut encoded: Vec<u8> = "中文.txt"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    encoded.extend_from_slice(&[0, 0]);
    let raw = record(0, 1, encoded.len() as u32, &encoded);
    assert_eq!(listed(&parse_changes(&raw)), [(1, "中文.txt")]);
}

#[test]
fn py_truncated_name_is_ignored() {
    let short: Vec<u8> = "short".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let raw = record(0, 1, 100, &short);
    assert_eq!(parse_changes(&raw), []);
}

#[test]
fn py_dangling_next_offset_keeps_parsed_prefix() {
    let mut first = chain(&[(1, "a.txt")]);
    first[0..4].copy_from_slice(&4096u32.to_le_bytes());
    assert_eq!(listed(&parse_changes(&first)), [(1, "a.txt")]);
}

#[test]
fn py_trailing_garbage_after_end_is_ignored() {
    let mut data = chain(&[(1, "a.txt")]);
    data.extend_from_slice(b"junk-trailing-bytes");
    assert_eq!(listed(&parse_changes(&data)), [(1, "a.txt")]);
}

#[test]
fn py_invalid_utf16_is_replaced_not_crashing() {
    let name = b"a\x00b";
    let raw = record(0, 1, name.len() as u32, name);
    let changes = parse_changes(&raw);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].0, 1);
    assert!(changes[0].1.starts_with('a'));
}

fn root() -> PathBuf {
    std::path::absolute(PathBuf::from(r"C:\watch-root")).expect("测试根路径可绝对化")
}

fn root_str() -> String {
    root().to_string_lossy().into_owned()
}

fn join(parts: &[&str]) -> String {
    let mut path = root();
    for part in parts {
        path.push(part);
    }
    path.to_string_lossy().into_owned()
}

fn excluded_node_modules() -> Option<PathPredicate> {
    Some(Arc::new(|path: &str| {
        path.to_lowercase().contains("node_modules")
    }))
}

#[test]
fn py_file_event_marks_parent_dir_and_subtree_check() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    coal.add("sub\\a.txt");
    coal.add("sub\\b.txt");
    let batch = coal.take_batch(10);
    let _: &ChangeBatch = &batch;
    assert!(!batch.overflow_all);
    assert!(batch.overflow_roots.is_empty());
    assert!(batch.dirs.is_empty());
    assert!(batch.subtrees.is_empty());
    let entries: std::collections::HashSet<_> = batch.entries.into_iter().collect();
    let expected: std::collections::HashSet<_> = [join(&["sub", "a.txt"]), join(&["sub", "b.txt"])]
        .into_iter()
        .collect();
    assert_eq!(entries, expected);
    assert_eq!(coal.pending_count(), 0);
}

#[test]
fn py_directory_event_checks_parent_and_whole_path() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    coal.add("folder");
    let batch = coal.take_batch(10);
    assert!(batch.dirs.is_empty());
    assert!(batch.subtrees.is_empty());
    assert_eq!(batch.entries, [join(&["folder"])]);
}

#[test]
fn py_same_directory_merged() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    for index in 0..20 {
        coal.add(&format!("same\\file-{index}.txt"));
    }
    let batch = coal.take_batch(100);
    assert!(batch.dirs.is_empty());
    assert_eq!(batch.entries.len(), 20);
}

#[test]
fn py_excluded_path_ignored() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), excluded_node_modules(), 50_000);
    coal.add("src\\node_modules\\x.js");
    coal.add("src\\keep\\y.js");
    let batch = coal.take_batch(10);
    assert!(batch.dirs.is_empty());
    assert!(batch.subtrees.is_empty());
    assert_eq!(batch.entries, [join(&["src", "keep", "y.js"])]);
}

#[test]
fn py_take_batch_limits_items() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    for index in 0..3 {
        coal.add(&format!("d{index}\\f.txt"));
    }
    // entries 使用独立的 ENTRY_BATCH_SIZE，不受 take_batch(max_dirs) 限制。
    let first = coal.take_batch(2);
    assert_eq!(first.entries.len(), 3);
    assert!(first.dirs.is_empty());
    assert_eq!(coal.pending_count(), 0);

    // dirs 仍按 max_dirs 限流。
    for index in 0..3 {
        coal.add_dir(&format!("d{index}"));
    }
    let dirs_first = coal.take_batch(2);
    assert_eq!(dirs_first.dirs.len(), 2);
    assert_eq!(coal.pending_count(), 1);
    let dirs_second = coal.take_batch(2);
    assert_eq!(dirs_second.dirs.len(), 1);
    assert_eq!(coal.pending_count(), 0);
}

#[test]
fn py_limit_overflow_marks_all_once() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 2);
    coal.add("a");
    assert!(!coal.overflowed());
    assert_eq!(coal.pending_count(), 1);
    coal.add("b");
    assert!(!coal.overflowed());
    assert_eq!(coal.pending_count(), 2);
    coal.add("c");
    assert!(coal.overflowed());
    assert_eq!(coal.pending_count(), 0);

    let batch = coal.take_batch(10);
    assert!(batch.overflow_all);
    assert!(batch.overflow_roots.is_empty());
    assert_eq!((batch.dirs, batch.subtrees), (vec![], vec![]));
    assert!(!coal.overflowed());

    coal.add("c");
    let after = coal.take_batch(10);
    assert!(!after.overflow_all);
    assert!(after.overflow_roots.is_empty());
    assert_eq!(after.entries, [join(&["c"])]);
}

#[test]
fn py_mark_overflow_clears_pending() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    coal.add("x\\y.txt");
    coal.mark_overflow(&root_str());
    assert!(coal.overflowed());
    assert_eq!(coal.pending_count(), 0);
    let batch = coal.take_batch(10);
    assert!(!batch.overflow_all);
    assert_eq!(batch.overflow_roots, [root_str()]);
    assert_eq!((batch.dirs, batch.subtrees), (vec![], vec![]));
    assert!(!coal.overflowed());
    assert_eq!(coal.take_batch(10), ChangeBatch::default());
}

#[test]
fn mark_overflow_only_drops_items_under_that_root() {
    let coal = ChangeCoalescer::new(None, None, 50_000);
    coal.add(r"C:\root-a\sub\a1.txt");
    coal.add(r"C:\Root-B\sub\b1.txt");
    coal.add(r"C:\root-a\sub2\a2.txt");
    coal.add(r"C:\Root-B\other\b2.txt");
    coal.add(r"C:\Root-B\sub\b3.txt");
    coal.mark_overflow(r"C:\ROOT-A");

    let overflow = coal.take_batch(10);
    assert_eq!(overflow.overflow_roots, [r"C:\ROOT-A"]);
    assert!(!overflow.overflow_all);
    assert!(overflow.dirs.is_empty());
    assert!(overflow.subtrees.is_empty());
    assert!(!coal.overflowed());

    let preserved = coal.take_batch(10);
    assert!(preserved.dirs.is_empty());
    assert!(preserved.subtrees.is_empty());
    assert_eq!(
        preserved.entries,
        [
            r"C:\Root-B\sub\b1.txt",
            r"C:\Root-B\other\b2.txt",
            r"C:\Root-B\sub\b3.txt",
        ]
    );
}

#[test]
fn mark_overflow_trailing_separator_does_not_drop_sibling_root() {
    let coal = ChangeCoalescer::new(None, None, 50_000);
    coal.add(r"C:\root-a\f1.txt");
    coal.add(r"C:\root-a2\f2.txt");
    coal.mark_overflow(r"C:\root-a\");

    let overflow = coal.take_batch(10);
    assert_eq!(overflow.overflow_roots.len(), 1);
    assert!(!overflow.overflow_all);
    let preserved = coal.take_batch(10);
    assert!(preserved.dirs.is_empty());
    assert_eq!(preserved.entries, [r"C:\root-a2\f2.txt"]);
}

#[test]
fn mark_overflow_dedups_and_keeps_first_seen_order() {
    let coal = ChangeCoalescer::new(None, None, 50_000);
    let first = join(&["first-root"]);
    let second = join(&["second-root"]);
    let third = join(&["third-root"]);
    coal.mark_overflow(&second);
    coal.mark_overflow(&first);
    coal.mark_overflow(&second);
    coal.mark_overflow(&third);
    let batch = coal.take_batch(10);
    assert_eq!(batch.overflow_roots, [second, first, third]);
    assert!(!batch.overflow_all);
    assert!(!coal.overflowed());
    assert_eq!(coal.take_batch(10), ChangeBatch::default());
}

#[test]
fn mark_overflow_then_queue_full_marks_all_roots() {
    let coal = ChangeCoalescer::new(None, None, 1);
    coal.mark_overflow(&join(&["one-root"]));
    coal.add("outside-1.txt");
    coal.add("outside-2.txt");
    let batch = coal.take_batch(10);
    assert!(batch.overflow_all);
    assert_eq!(batch.overflow_roots, [join(&["one-root"])]);
}

#[test]
fn mark_overflow_with_root_after_queue_full_keeps_all() {
    let coal = ChangeCoalescer::new(None, None, 1);
    coal.add("a.txt");
    coal.add("b.txt");
    assert!(coal.overflowed());
    coal.mark_overflow(&join(&["late-root"]));
    let batch = coal.take_batch(10);
    assert!(batch.overflow_all);
    assert_eq!(batch.overflow_roots, [join(&["late-root"])]);
    assert!(!coal.overflowed());
    assert_eq!(coal.take_batch(10), ChangeBatch::default());
}

#[test]
fn py_absolute_path_is_accepted_and_empty_ignored() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    let absolute = join(&["abs", "f.txt"]);
    coal.add("");
    coal.add(&absolute);
    let batch = coal.take_batch(10);
    assert!(batch.dirs.is_empty());
    assert_eq!(batch.entries, [absolute]);
}

/// Python 的 `__init__` 默认 `max_pending=50000`；Rust 签名把该值作为显式参数，
/// 因此这里验证契约默认值 50000 的边界行为。
#[test]
fn py_default_pending_limit_is_50000() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    for index in 0..50_000 {
        coal.add(&format!("d{index}\\f.txt"));
    }
    assert!(!coal.overflowed());
    assert_eq!(coal.pending_count(), 50_000);
    coal.add("d-overflow\\f.txt");
    assert!(coal.overflowed());
    assert_eq!(coal.pending_count(), 0);
}

// ---------------------------------------------------------------------------
// 双缓冲改造新增：事件语义解析（rename 配对）、截断与 UTF-16 边界、路径拼接
// ---------------------------------------------------------------------------

fn events_listed(events: &[ChangeEvent]) -> Vec<(&'static str, String, Option<String>)> {
    events
        .iter()
        .map(|event| match event {
            ChangeEvent::Added(path) => ("added", path.clone(), None),
            ChangeEvent::Removed(path) => ("removed", path.clone(), None),
            ChangeEvent::Modified(path) => ("modified", path.clone(), None),
            ChangeEvent::Renamed { from, to } => ("renamed", from.clone(), Some(to.clone())),
            ChangeEvent::Other { action, path } => {
                ("other", path.clone(), Some(action.to_string()))
            }
        })
        .collect()
}

#[test]
fn parse_events_pairs_rename_old_with_new() {
    let data = chain(&[
        (FILE_ACTION_ADDED, "added.txt"),
        (FILE_ACTION_RENAMED_OLD_NAME, "old\\dir"),
        (FILE_ACTION_RENAMED_NEW_NAME, "new\\dir"),
        (FILE_ACTION_MODIFIED, "modified.log"),
    ]);
    assert_eq!(
        events_listed(&parse_events(&data)),
        [
            ("added", "added.txt".to_string(), None),
            (
                "renamed",
                "old\\dir".to_string(),
                Some("new\\dir".to_string())
            ),
            ("modified", "modified.log".to_string(), None),
        ]
    );
}

#[test]
fn parse_events_multiple_rename_pairs_in_one_buffer() {
    let data = chain(&[
        (FILE_ACTION_RENAMED_OLD_NAME, "a"),
        (FILE_ACTION_RENAMED_NEW_NAME, "b"),
        (FILE_ACTION_REMOVED, "gone.txt"),
        (FILE_ACTION_RENAMED_OLD_NAME, "c"),
        (FILE_ACTION_RENAMED_NEW_NAME, "d"),
    ]);
    assert_eq!(
        events_listed(&parse_events(&data)),
        [
            ("renamed", "a".to_string(), Some("b".to_string())),
            ("removed", "gone.txt".to_string(), None),
            ("renamed", "c".to_string(), Some("d".to_string())),
        ]
    );
}

#[test]
fn parse_events_unpaired_old_or_new_falls_back_to_other() {
    let data = chain(&[
        (FILE_ACTION_RENAMED_OLD_NAME, "orphan-old"),
        (FILE_ACTION_ADDED, "between.txt"),
        (FILE_ACTION_RENAMED_NEW_NAME, "orphan-new"),
    ]);
    assert_eq!(
        events_listed(&parse_events(&data)),
        [
            (
                "other",
                "orphan-old".to_string(),
                Some(FILE_ACTION_RENAMED_OLD_NAME.to_string())
            ),
            ("added", "between.txt".to_string(), None),
            (
                "other",
                "orphan-new".to_string(),
                Some(FILE_ACTION_RENAMED_NEW_NAME.to_string())
            ),
        ]
    );
}

#[test]
fn parse_events_old_old_new_pairs_the_adjacent_old() {
    let data = chain(&[
        (FILE_ACTION_RENAMED_OLD_NAME, "first-orphan"),
        (FILE_ACTION_RENAMED_OLD_NAME, "second"),
        (FILE_ACTION_RENAMED_NEW_NAME, "second-new"),
    ]);
    assert_eq!(
        events_listed(&parse_events(&data)),
        [
            (
                "other",
                "first-orphan".to_string(),
                Some(FILE_ACTION_RENAMED_OLD_NAME.to_string())
            ),
            (
                "renamed",
                "second".to_string(),
                Some("second-new".to_string())
            ),
        ]
    );
}

#[test]
fn parse_events_old_with_truncated_new_keeps_old_as_other() {
    let full = chain(&[
        (FILE_ACTION_RENAMED_OLD_NAME, "old-name"),
        (FILE_ACTION_RENAMED_NEW_NAME, "new-name"),
    ]);
    let cut = full.len() - 4;
    assert_eq!(
        events_listed(&parse_events(&full[..cut])),
        [(
            "other",
            "old-name".to_string(),
            Some(FILE_ACTION_RENAMED_OLD_NAME.to_string())
        )]
    );
}

#[test]
fn parse_events_unknown_action_is_other() {
    let data = chain(&[(99, "mystery.txt")]);
    assert_eq!(
        events_listed(&parse_events(&data)),
        [("other", "mystery.txt".to_string(), Some("99".to_string()))]
    );
}

#[test]
fn parse_events_short_name_paired_with_long_name() {
    let data = chain(&[
        (FILE_ACTION_RENAMED_OLD_NAME, "SHORT~1.TXT"),
        (FILE_ACTION_RENAMED_NEW_NAME, "长文件名 long file name.txt"),
    ]);
    assert_eq!(
        events_listed(&parse_events(&data)),
        [(
            "renamed",
            "SHORT~1.TXT".to_string(),
            Some("长文件名 long file name.txt".to_string())
        )]
    );
}

#[test]
fn parse_events_truncated_mid_header_keeps_earlier_events() {
    let full = chain(&[
        (FILE_ACTION_ADDED, "one.txt"),
        (FILE_ACTION_ADDED, "two.txt"),
    ]);
    // 第二个条目只留下 8 字节头部，缺少完整 FileNameLength 字段。
    let first_len = 12 + "one.txt".len() * 2;
    let cut = first_len + 8;
    assert_eq!(
        events_listed(&parse_events(&full[..cut])),
        [("added", "one.txt".to_string(), None)]
    );
}

#[test]
fn parse_events_odd_name_length_yields_replacement_char() {
    let mut encoded: Vec<u8> = "ab".encode_utf16().flat_map(u16::to_le_bytes).collect();
    encoded.push(0x41);
    let data = record(0, FILE_ACTION_ADDED, encoded.len() as u32, &encoded);
    assert_eq!(
        events_listed(&parse_events(&data)),
        [("added", "ab\u{FFFD}".to_string(), None)]
    );
}

#[test]
fn parse_events_surrogate_pair_cut_at_boundary_does_not_panic() {
    let encoded: Vec<u8> = "😀x.txt"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    // 3 字节：完整高代理项（2 字节）+ 低代理项的第一个字节，截断在代理对中间。
    let cut = record(0, FILE_ACTION_ADDED, 3, &encoded[..3]);
    assert_eq!(
        events_listed(&parse_events(&cut)),
        [("added", "\u{FFFD}\u{FFFD}".to_string(), None)]
    );

    let intact = record(0, FILE_ACTION_ADDED, encoded.len() as u32, &encoded);
    assert_eq!(
        events_listed(&parse_events(&intact)),
        [("added", "😀x.txt".to_string(), None)]
    );
}

#[test]
fn parse_events_empty_and_garbage_buffers_are_empty() {
    assert!(parse_events(b"").is_empty());
    assert!(parse_events(&[0u8; 11]).is_empty());
}

#[test]
fn resolve_change_path_joins_relative_and_keeps_absolute() {
    assert_eq!(
        resolve_change_path(r"C:\watch-root", r"src\a.txt"),
        r"C:\watch-root\src\a.txt"
    );
    assert_eq!(
        resolve_change_path(r"C:\watch-root", r"D:\other\b.txt"),
        r"D:\other\b.txt"
    );
    assert_eq!(
        resolve_change_path(r"C:\watch-root", "根目录.txt"),
        r"C:\watch-root\根目录.txt"
    );
}
