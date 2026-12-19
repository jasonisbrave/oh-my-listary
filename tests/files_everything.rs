//! Everything IPC 单元测试（移植自 Python `tests/test_everything.py`，另含实机只读冒烟）。

use std::ffi::c_void;

use oml::everything::{
    EverythingClient, EverythingError, IPC_SEND_FLAGS, ITEM_FLAG_DRIVE, ITEM_FLAG_FOLDER,
    LIST_HEADER_SIZE, LIST_ITEM_SIZE, MAX_REPLY_BYTES, ReplyOutcome, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    SMTO_NOTIMEOUTIFNOTHUNG, build_query_payload, copy_data_payload, format_status,
    handle_reply_message, parse_reply_payload,
};
use oml::filesearch::FileHit;
use windows::Win32::UI::WindowsAndMessaging::{WM_COPYDATA, WM_USER};

const QUERY_PAYLOAD_HEADER_SIZE: usize = 20;

fn utf16z(text: &str) -> Vec<u8> {
    let mut bytes: Vec<u8> = text
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

fn put_u32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn build_reply(items: &[(u32, &str, &str)]) -> Vec<u8> {
    let base = LIST_HEADER_SIZE + items.len() * LIST_ITEM_SIZE;
    let mut strings = Vec::new();
    let mut metas = Vec::new();
    for &(flags, name, parent) in items {
        let name_offset = base + strings.len();
        strings.extend(utf16z(name));
        let path_offset = base + strings.len();
        strings.extend(utf16z(parent));
        metas.push((flags, name_offset, path_offset));
    }
    let mut data = vec![0u8; base];
    put_u32(&mut data, 0, 0x100);
    put_u32(&mut data, 12, 0x123);
    put_u32(&mut data, 20, items.len() as u32);
    for (index, &(flags, name_offset, path_offset)) in metas.iter().enumerate() {
        let offset = LIST_HEADER_SIZE + index * LIST_ITEM_SIZE;
        put_u32(&mut data, offset, flags);
        put_u32(&mut data, offset + 4, name_offset as u32);
        put_u32(&mut data, offset + 8, path_offset as u32);
    }
    data.extend(strings);
    data
}

fn hit(name: &str, parent: &str, is_dir: bool) -> FileHit {
    FileHit {
        name: name.to_string(),
        parent: parent.to_string(),
        is_dir,
        is_drive: false,
    }
}

#[test]
fn py_test_query_payload_layout() {
    let payload = build_query_payload(0x1234, 0x4F4D_4C31, "oml 测试", 10, 0, 0);
    assert_eq!(
        payload.len(),
        QUERY_PAYLOAD_HEADER_SIZE + utf16z("oml 测试").len()
    );
    assert_eq!(&payload[0..4], &0x1234u32.to_le_bytes());
    assert_eq!(&payload[4..8], &0x4F4D_4C31u32.to_le_bytes());
    assert_eq!(&payload[8..12], &0u32.to_le_bytes());
    assert_eq!(&payload[12..16], &0u32.to_le_bytes());
    assert_eq!(&payload[16..20], &10u32.to_le_bytes());
    assert_eq!(
        &payload[QUERY_PAYLOAD_HEADER_SIZE..],
        utf16z("oml 测试").as_slice()
    );
}

#[test]
fn py_test_query_payload_flags_offset_and_max_results_mask() {
    let payload = build_query_payload(0x1_0000_0002isize, 17, "abc", u32::MAX, 0x08, 5);
    assert_eq!(&payload[0..4], &2u32.to_le_bytes());
    assert_eq!(&payload[4..8], &17u32.to_le_bytes());
    assert_eq!(&payload[8..12], &8u32.to_le_bytes());
    assert_eq!(&payload[12..16], &5u32.to_le_bytes());
    assert_eq!(&payload[16..20], &u32::MAX.to_le_bytes());
    assert!(payload.ends_with(&utf16z("abc")));
}

#[test]
fn py_test_query_payload_strips_embedded_nul() {
    let payload = build_query_payload(1, 2, "a\0b", 1, 0, 0);
    assert_eq!(
        &payload[QUERY_PAYLOAD_HEADER_SIZE..],
        utf16z("ab").as_slice()
    );
}

#[test]
fn py_test_parse_real_layout_items_and_flags() {
    let payload = build_reply(&[
        (0, "report.docx", r"D:\docs"),
        (ITEM_FLAG_FOLDER, "projects", r"D:\docs"),
        (ITEM_FLAG_DRIVE, "C:", ""),
    ]);
    let hits = parse_reply_payload(&payload).expect("正常回复应解析成功");
    assert_eq!(
        hits,
        vec![
            hit("report.docx", r"D:\docs", false),
            hit("projects", r"D:\docs", true),
            FileHit {
                name: "C:".to_string(),
                parent: String::new(),
                is_dir: true,
                is_drive: true,
            },
        ]
    );
}

#[test]
fn py_test_parent_with_trailing_separator_not_doubled() {
    let payload = build_reply(&[(0, "a.txt", "C:\\")]);
    let hits = parse_reply_payload(&payload).expect("正常回复应解析成功");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "a.txt");
    assert_eq!(hits[0].parent, "C:");
    assert!(!hits[0].is_dir);
    assert!(!hits[0].is_drive);
}

#[test]
fn py_test_empty_result_list() {
    let payload = build_reply(&[]);
    let hits = parse_reply_payload(&payload).expect("空结果应解析成功");
    assert!(hits.is_empty());
}

#[test]
fn py_test_malformed_replies_raise() {
    let err = parse_reply_payload(&[0u8; 10]).unwrap_err();
    assert_eq!(
        err,
        EverythingError::MalformedReply("Everything 结果数据过短".to_string())
    );

    let mut too_many = vec![0u8; LIST_HEADER_SIZE];
    put_u32(&mut too_many, 20, 5);
    let err = parse_reply_payload(&too_many).unwrap_err();
    assert_eq!(
        err,
        EverythingError::MalformedReply("Everything 结果条目数超出数据长度".to_string())
    );

    let mut bad_offset = vec![0u8; LIST_HEADER_SIZE + LIST_ITEM_SIZE];
    put_u32(&mut bad_offset, 20, 1);
    put_u32(&mut bad_offset, LIST_HEADER_SIZE, 0);
    put_u32(&mut bad_offset, LIST_HEADER_SIZE + 4, 0xFFFF);
    put_u32(&mut bad_offset, LIST_HEADER_SIZE + 8, 40);
    bad_offset.extend(utf16z("A"));
    let err = parse_reply_payload(&bad_offset).unwrap_err();
    assert_eq!(
        err,
        EverythingError::MalformedReply("Everything 结果偏移非法".to_string())
    );

    let mut odd_offset = vec![0u8; LIST_HEADER_SIZE + LIST_ITEM_SIZE];
    put_u32(&mut odd_offset, 20, 1);
    put_u32(&mut odd_offset, LIST_HEADER_SIZE, 0);
    put_u32(&mut odd_offset, LIST_HEADER_SIZE + 4, 41);
    put_u32(&mut odd_offset, LIST_HEADER_SIZE + 8, 41);
    odd_offset.extend(utf16z("A"));
    let err = parse_reply_payload(&odd_offset).unwrap_err();
    assert_eq!(
        err,
        EverythingError::MalformedReply("Everything 结果偏移非法".to_string())
    );

    let mut unterminated = vec![0u8; LIST_HEADER_SIZE + LIST_ITEM_SIZE];
    put_u32(&mut unterminated, 20, 1);
    put_u32(&mut unterminated, LIST_HEADER_SIZE, 0);
    put_u32(&mut unterminated, LIST_HEADER_SIZE + 4, 40);
    put_u32(&mut unterminated, LIST_HEADER_SIZE + 8, 40);
    unterminated.extend([b'A', 0]);
    let err = parse_reply_payload(&unterminated).unwrap_err();
    assert_eq!(
        err,
        EverythingError::MalformedReply("Everything 结果字符串未结束".to_string())
    );
}

#[test]
fn py_test_ipc_send_flags_block_and_abort_if_hung_only() {
    assert_eq!(SMTO_BLOCK | SMTO_ABORTIFHUNG, 3);
    assert_eq!(IPC_SEND_FLAGS, SMTO_BLOCK | SMTO_ABORTIFHUNG);
    assert_eq!(IPC_SEND_FLAGS & SMTO_NOTIMEOUTIFNOTHUNG, 0);
    assert_eq!(MAX_REPLY_BYTES, 16 * 1024 * 1024);
}

#[test]
fn py_test_search_rejects_oversized_reply_as_protocol_error() {
    match handle_reply_message(7, WM_COPYDATA, 7, None) {
        ReplyOutcome::Rejected(EverythingError::MalformedReply(message)) => {
            assert!(message.contains("超出上限"), "实际：{message}");
        }
        other => panic!("应拒绝超限回复，实际：{other:?}"),
    }
}

#[test]
fn py_test_dispatch_does_not_read_oversized_copy_data_payload() {
    let dangling = std::ptr::dangling::<c_void>();
    // SAFETY: 超限路径不会解引用指针；使用无效地址验证不会读取。
    let oversized = unsafe { copy_data_payload((MAX_REPLY_BYTES + 1) as u32, dangling) };
    assert!(oversized.is_none());

    let small = b"abcd";
    // SAFETY: 指针与长度对应有效的局部缓冲区。
    let payload = unsafe { copy_data_payload(4, small.as_ptr().cast::<c_void>()) };
    assert_eq!(payload, Some(b"abcd".to_vec()));

    // SAFETY: 空指针与 0 长度不会解引用。
    assert_eq!(
        unsafe { copy_data_payload(0, std::ptr::null()) },
        Some(Vec::new())
    );
}

#[test]
fn py_test_search_ignores_mismatched_cookie_reply() {
    let payload = build_reply(&[(0, "oml.bat", r"D:\Code")]);
    let outcome = handle_reply_message(6, WM_COPYDATA, 5, Some(&payload));
    assert_eq!(outcome, ReplyOutcome::Ignored);

    let matching = handle_reply_message(5, WM_COPYDATA, 5, Some(&payload));
    assert_eq!(
        matching,
        ReplyOutcome::Accepted(vec![hit("oml.bat", r"D:\Code", false)])
    );

    let other_message = handle_reply_message(5, WM_USER, 5, Some(&payload));
    assert_eq!(other_message, ReplyOutcome::NotCopyData);
}

#[test]
fn py_test_status_text() {
    assert_eq!(format_status(false, None), "Everything：未运行");
    assert_eq!(format_status(true, None), "Everything：已连接");
    assert_eq!(format_status(true, Some("")), "Everything：已连接");
    assert_eq!(
        format_status(true, Some("1.4.1.1032")),
        "Everything：已连接（1.4.1.1032）"
    );
}

#[test]
fn py_test_error_display() {
    assert_eq!(EverythingError::NotRunning.to_string(), "Everything 未运行");
    assert_eq!(
        EverythingError::Timeout.to_string(),
        "Everything 查询超时或未返回结果"
    );
    assert_eq!(
        EverythingError::MalformedReply("Everything 回复长度超出上限".to_string()).to_string(),
        "Everything 回复长度超出上限"
    );
}

/// 实机只读冒烟：Everything 可用时搜索 `oml.bat`；不可用时直接返回。
#[test]
fn real_everything_search_oml_bat_when_available() {
    let client = EverythingClient::new();
    if !client.is_available() {
        return;
    }
    let hits = client
        .search("oml.bat", 8)
        .expect("Everything 可用时搜索 oml.bat 应成功");
    assert!(!hits.is_empty(), "应至少返回 1 条 oml.bat");
    assert_eq!(hits[0].name, "oml.bat");
}
