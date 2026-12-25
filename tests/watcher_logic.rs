//! 文件系统变化解析与增量变化合并的纯逻辑测试（移植自 `tests/test_watcher.py`）。

use std::path::PathBuf;
use std::sync::Arc;

use oml::watcher::{ChangeBatch, ChangeCoalescer, PathPredicate, parse_changes};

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
    assert_eq!(batch.dirs, [join(&["sub"])]);
    let subtrees: std::collections::HashSet<_> = batch.subtrees.into_iter().collect();
    let expected: std::collections::HashSet<_> = [join(&["sub", "a.txt"]), join(&["sub", "b.txt"])]
        .into_iter()
        .collect();
    assert_eq!(subtrees, expected);
    assert_eq!(coal.pending_count(), 0);
}

#[test]
fn py_directory_event_checks_parent_and_whole_path() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    coal.add("folder");
    let batch = coal.take_batch(10);
    assert_eq!(batch.dirs, [root_str()]);
    assert_eq!(batch.subtrees, [join(&["folder"])]);
}

#[test]
fn py_same_directory_merged() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    for index in 0..20 {
        coal.add(&format!("same\\file-{index}.txt"));
    }
    let batch = coal.take_batch(100);
    assert_eq!(batch.dirs, [join(&["same"])]);
    assert_eq!(batch.subtrees.len(), 20);
}

#[test]
fn py_excluded_path_ignored() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), excluded_node_modules(), 50_000);
    coal.add("src\\node_modules\\x.js");
    coal.add("src\\keep\\y.js");
    let batch = coal.take_batch(10);
    assert_eq!(batch.dirs, [join(&["src", "keep"])]);
    assert_eq!(batch.subtrees, [join(&["src", "keep", "y.js"])]);
}

#[test]
fn py_take_batch_limits_items() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    for index in 0..3 {
        coal.add(&format!("d{index}\\f.txt"));
    }
    let first = coal.take_batch(2);
    assert_eq!(first.dirs.len(), 2);
    assert_eq!(first.subtrees.len(), 2);
    assert_eq!(coal.pending_count(), 2);
    let second = coal.take_batch(2);
    assert_eq!(second.dirs.len(), 1);
    assert_eq!(second.subtrees.len(), 1);
    assert_eq!(coal.pending_count(), 0);
}

#[test]
fn py_limit_overflow_marks_all_once() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 2);
    coal.add("a");
    assert!(!coal.overflowed());
    assert_eq!(coal.pending_count(), 2);
    coal.add("b");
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
    assert_eq!(after.subtrees, [join(&["c"])]);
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
    assert_eq!(preserved.dirs, [r"C:\Root-B\sub", r"C:\Root-B\other"]);
    assert_eq!(
        preserved.subtrees,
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
    assert_eq!(preserved.dirs, [r"C:\root-a2"]);
    assert_eq!(preserved.subtrees, [r"C:\root-a2\f2.txt"]);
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
    coal.add("outside.txt");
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
    assert_eq!(batch.dirs, [join(&["abs"])]);
    assert_eq!(batch.subtrees, [absolute]);
}

/// Python 的 `__init__` 默认 `max_pending=50000`；Rust 签名把该值作为显式参数，
/// 因此这里验证契约默认值 50000 的边界行为。
#[test]
fn py_default_pending_limit_is_50000() {
    let coal = ChangeCoalescer::new(Some(root_str().as_str()), None, 50_000);
    for index in 0..25_000 {
        coal.add(&format!("d{index}\\f.txt"));
    }
    assert!(!coal.overflowed());
    assert_eq!(coal.pending_count(), 50_000);
    coal.add("d-overflow\\f.txt");
    assert!(coal.overflowed());
    assert_eq!(coal.pending_count(), 0);
}
