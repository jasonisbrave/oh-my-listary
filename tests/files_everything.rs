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

// ---- 超时重试与回退（#7） ----

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::everything::{SEARCH_RETRY_TIMEOUT_MS, SEARCH_TIMEOUT_MS, TIMEOUT_ERROR_MESSAGE};
use oml::filesearch::{
    Backend, EVERYTHING_TIMEOUT_FALLBACK_NOTICE, EVERYTHING_TIMEOUT_RETRIED_STATUS, EverythingOps,
    FileResults, FileSearchWorker,
};
use oml::index_service::IndexService;
use oml::messages::WM_APP_FILE_RESULT;
use oml::win::msg::StateCell;
use oml::win::msg::{
    default_proc, dispatch, hwnd, install_state, register_class, state_cell, take_state, wide,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSEXW,
};
use windows::core::PCWSTR;

#[derive(Clone)]
enum RetryOutcome {
    Success(Vec<FileHit>),
    Timeout,
}

#[derive(Clone)]
struct FakeEverything {
    search_calls: Arc<AtomicUsize>,
    retry_calls: Arc<AtomicUsize>,
    retry_outcome: Arc<RetryOutcome>,
}

impl FakeEverything {
    fn new(retry_outcome: RetryOutcome) -> Self {
        Self {
            search_calls: Arc::new(AtomicUsize::new(0)),
            retry_calls: Arc::new(AtomicUsize::new(0)),
            retry_outcome: Arc::new(retry_outcome),
        }
    }
}

impl EverythingOps for FakeEverything {
    fn is_available(&self) -> bool {
        true
    }

    fn status_text(&self) -> String {
        "Everything：已连接".to_string()
    }

    fn search(&self, _query: &str, _max_results: u32) -> Result<Vec<FileHit>, String> {
        self.search_calls.fetch_add(1, Ordering::SeqCst);
        Err(TIMEOUT_ERROR_MESSAGE.to_string())
    }

    fn retry_search(&self, _query: &str, _max_results: u32) -> Result<Vec<FileHit>, String> {
        self.retry_calls.fetch_add(1, Ordering::SeqCst);
        match self.retry_outcome.as_ref() {
            RetryOutcome::Success(hits) => Ok(hits.clone()),
            RetryOutcome::Timeout => Err(TIMEOUT_ERROR_MESSAGE.to_string()),
        }
    }
}

#[derive(Default)]
struct Collector {
    results: Vec<FileResults>,
}

unsafe extern "system" fn collector_proc(
    raw_hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hwnd_value = raw_hwnd.0 as isize;
    LRESULT(dispatch(
        hwnd_value,
        msg,
        wparam.0,
        lparam.0,
        |cell: &StateCell<Collector>, msg, wparam, lparam| {
            if msg == WM_APP_FILE_RESULT {
                if lparam != 0 {
                    // SAFETY: 发送方按约定以 Box::into_raw 转移所有权，且投递成功后才由接收方回收。
                    let results = unsafe { Box::from_raw(lparam as *mut FileResults) };
                    cell.with(|state| state.results.push(*results));
                }
                return 0;
            }
            default_proc(hwnd_value, msg, wparam, lparam)
        },
    ))
}

struct TestWindow {
    raw: isize,
}

impl TestWindow {
    fn new() -> Self {
        let class_name = wide("OmlFileEverythingTimeoutTestCollector");
        let title = wide("oml-file-everything-timeout-test");
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(collector_proc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        register_class(&class).expect("注册测试窗口类");
        // SAFETY: 类名与标题在调用期间有效；创建 message-only 窗口。
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("创建测试窗口");
        let raw = window.0 as isize;
        install_state(raw, Collector::default());
        Self { raw }
    }

    fn with_results<R>(&self, f: impl FnOnce(&mut Collector) -> R) -> R {
        state_cell::<Collector>(self.raw)
            .expect("测试窗口应已安装状态")
            .with(f)
    }

    fn dispatch_pending(&mut self) {
        let mut msg = MSG::default();
        loop {
            // SAFETY: `msg` 是可写局部变量；只取当前线程队列中的消息。
            let has_message = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
            if !has_message.as_bool() {
                break;
            }
            // SAFETY: `msg` 刚由 PeekMessageW 填充。
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }

    fn pump_until_results(&mut self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            self.dispatch_pending();
            if self.with_results(|state| state.results.len()) >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.with_results(|state| state.results.len()) >= count
    }

    fn take_results(&self) -> Vec<FileResults> {
        self.with_results(|state| std::mem::take(&mut state.results))
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        drop(take_state::<Collector>(self.raw));
        // SAFETY: 已解除窗口状态关联，销毁本测试创建的窗口。
        if let Err(err) = unsafe { DestroyWindow(hwnd(self.raw)) } {
            eprintln!("销毁测试窗口失败：{}", err.message());
        }
    }
}

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempIndex {
    path: PathBuf,
    root: PathBuf,
    data: PathBuf,
}

impl TempIndex {
    fn new(tag: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-everything-timeout-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        let root = path.join("root");
        let data = path.join("data");
        fs::create_dir_all(&root).expect("创建临时根目录");
        Self { path, root, data }
    }

    fn service(&self) -> Arc<IndexService> {
        let config = BuiltinConfig {
            roots: vec![self.root.to_string_lossy().into_owned()],
            exclude_names: Vec::new(),
            exclude_paths: Vec::new(),
        };
        let service = Arc::new(IndexService::new(&config, &self.data));
        service.start().expect("start");
        service.activate().expect("activate");
        service.ensure_ready().expect("ensure_ready");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let status = service.status();
            if !status.scanning
                && status.last_scan_iso.is_some()
                && !service.search(&["needle".to_string()], 8).is_empty()
            {
                return service;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("索引服务未在 5 秒内就绪");
    }

    fn inactive_service(&self) -> Arc<IndexService> {
        let config = BuiltinConfig {
            roots: vec![self.root.to_string_lossy().into_owned()],
            exclude_names: Vec::new(),
            exclude_paths: Vec::new(),
        };
        Arc::new(IndexService::new(&config, &self.data))
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn submit_and_take(
    fake: FakeEverything,
    service: Option<Arc<IndexService>>,
    seq: u64,
) -> (FileResults, FakeEverything, Option<Arc<IndexService>>) {
    let mut window = TestWindow::new();
    let worker = FileSearchWorker::new_with_everything(window.raw, Box::new(fake.clone()));
    if let Some(service) = &service {
        worker.set_index_service(Some(Arc::clone(service)));
    }
    worker.submit(seq, "needle", "auto", 8);
    assert!(
        window.pump_until_results(1, Duration::from_secs(5)),
        "应收到文件搜索结果"
    );
    let results = window.take_results();
    worker.stop();
    let result = results.last().expect("至少一条结果").clone();
    (result, fake, service)
}

#[test]
fn timeout_constants_widen_retry_and_lock_messages() {
    assert_eq!(SEARCH_TIMEOUT_MS, 1000);
    assert_eq!(SEARCH_RETRY_TIMEOUT_MS, 3000);
    const { assert!(SEARCH_RETRY_TIMEOUT_MS > SEARCH_TIMEOUT_MS) };
    assert_eq!(TIMEOUT_ERROR_MESSAGE, "Everything 查询超时或未返回结果");
    assert_eq!(
        EVERYTHING_TIMEOUT_RETRIED_STATUS,
        "Everything 查询超时（已重试），请确认 Everything 正在运行"
    );
    assert_eq!(
        EVERYTHING_TIMEOUT_FALLBACK_NOTICE,
        "Everything 查询超时，已改用自建索引"
    );
}

#[test]
fn timeout_then_retry_success_uses_everything_without_fallback() {
    let fake = FakeEverything::new(RetryOutcome::Success(vec![hit(
        "needle_report.txt",
        r"D:\docs",
        false,
    )]));
    let (result, fake, _) = submit_and_take(fake, None, 1);
    assert_eq!(fake.search_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fake.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.backend, Some(Backend::Everything));
    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].hit.name, "needle_report.txt");
    assert_eq!(result.status, "Everything：已连接");
    assert!(!result.status.contains("超时"));
}

#[test]
fn timeout_then_retry_falls_back_to_active_builtin_index() {
    let temp = TempIndex::new("fallback");
    fs::write(temp.root.join("needle_report.txt"), "x").expect("写文件");
    let service = temp.service();
    let fake = FakeEverything::new(RetryOutcome::Timeout);
    let (result, fake, _) = submit_and_take(fake, Some(Arc::clone(&service)), 2);
    assert_eq!(fake.search_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fake.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.backend, Some(Backend::Builtin));
    assert!(
        result
            .hits
            .iter()
            .any(|item| item.hit.name == "needle_report.txt"),
        "应返回自建索引命中，实际：{:?}",
        result.hits
    );
    assert_eq!(result.status, EVERYTHING_TIMEOUT_FALLBACK_NOTICE);
    assert!(service.status().active, "超时回退不得改变自建索引启用状态");
}

#[test]
fn timeout_then_retry_without_builtin_reports_retried_timeout() {
    let fake = FakeEverything::new(RetryOutcome::Timeout);
    let (result, fake, _) = submit_and_take(fake, None, 3);
    assert_eq!(fake.search_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fake.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.backend, Some(Backend::Everything));
    assert!(result.hits.is_empty());
    assert_eq!(result.status, EVERYTHING_TIMEOUT_RETRIED_STATUS);
}

#[test]
fn timeout_fallback_does_not_activate_inactive_builtin_index() {
    let temp = TempIndex::new("inactive");
    let service = temp.inactive_service();
    assert!(!service.status().active);
    let fake = FakeEverything::new(RetryOutcome::Timeout);
    let (result, fake, _) = submit_and_take(fake, Some(Arc::clone(&service)), 4);
    assert_eq!(fake.search_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fake.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.backend, Some(Backend::Everything));
    assert!(result.hits.is_empty());
    assert_eq!(result.status, EVERYTHING_TIMEOUT_RETRIED_STATUS);
    assert!(
        !service.status().active,
        "超时不得为了当次回退而永久启用自建索引"
    );
}

#[test]
fn timeout_fallback_notice_mentions_incomplete_results_while_scanning() {
    assert_eq!(
        oml::filesearch::timeout_fallback_notice(false),
        oml::filesearch::EVERYTHING_TIMEOUT_FALLBACK_NOTICE
    );
    assert_eq!(
        oml::filesearch::timeout_fallback_notice(true),
        oml::filesearch::EVERYTHING_TIMEOUT_FALLBACK_SCANNING_NOTICE
    );
    assert!(oml::filesearch::EVERYTHING_TIMEOUT_FALLBACK_SCANNING_NOTICE.contains("扫描中"));
}
