//! Everything 1.4 IPC 客户端：构造查询负载、解析回复、向 Everything 消息窗口收发数据。
//!
//! 行为基准为 Python 版 `oml/everything.py`。查询窗口与消息泵都在调用线程上运行。

use std::ffi::c_void;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW,
    SEND_MESSAGE_TIMEOUT_FLAGS, SendMessageTimeoutW, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_COPYDATA, WM_USER, WNDCLASSEXW,
};
use windows::core::PCWSTR;

use crate::filesearch::{Backend, FileHit, FileSearch};
use crate::win::error::WinError;
use crate::win::msg::{
    StateCell, default_proc, dispatch, find_window_by_class, hwnd, register_class, set_state,
    take_state, wide,
};

/// Everything 主窗口类名。
pub const EVERYTHING_WINDOW_CLASS: &str = "EVERYTHING_TASKBAR_NOTIFICATION";

/// Everything IPC 消息命令。
const IPC_GET_MAJOR_VERSION: u32 = 0;
const IPC_GET_MINOR_VERSION: u32 = 1;
const IPC_GET_REVISION: u32 = 2;
const IPC_GET_BUILD_NUMBER: u32 = 3;
const IPC_IS_DB_LOADED: u32 = 401;

/// 查询负载中回复消息字段的取值（与 Python 版一致，使用 `EVERYTHING_IPC_COPYDATAQUERYW`）。
pub const EVERYTHING_IPC_COPYDATAQUERYW: usize = 2;
pub const EVERYTHING_IPC_COPYDATAQUERYA: usize = 1;
pub const QUERY_FLAGS_DEFAULT: u32 = 0;

/// 回复数据头的固定长度（7 个 DWORD）与单个条目的固定长度（3 个 DWORD）。
pub const LIST_HEADER_SIZE: usize = 28;
pub const LIST_ITEM_SIZE: usize = 12;

/// 查询负载固定头长度（5 个 DWORD：reply_hwnd、reply_copydata_message、search_flags、offset、max_results）。
pub const QUERY_PAYLOAD_HEADER_SIZE: usize = 20;

/// 结果条目 flags。
pub const ITEM_FLAG_FOLDER: u32 = 1;
pub const ITEM_FLAG_DRIVE: u32 = 2;

/// `SendMessageTimeoutW` 标志。不变量 5：禁止携带 `SMTO_NOTIMEOUTIFNOTHUNG`。
pub const SMTO_BLOCK: u32 = 1;
pub const SMTO_ABORTIFHUNG: u32 = 2;
pub const SMTO_NOTIMEOUTIFNOTHUNG: u32 = 8;
pub const IPC_SEND_FLAGS: u32 = SMTO_BLOCK | SMTO_ABORTIFHUNG;

/// 单条回复允许的最大字节数（不变量 11）。
pub const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

const DEFAULT_TIMEOUT_MS: u32 = 500;
/// 单次 Everything 查询等待回复的上限（毫秒）。
pub const SEARCH_TIMEOUT_MS: u32 = 1000;
/// 查询超时后自动重试一次时放宽的等待上限（毫秒）。
pub const SEARCH_RETRY_TIMEOUT_MS: u32 = 3000;
/// `EverythingError::Timeout` 的展示文案；同时用于识别超时错误。
pub const TIMEOUT_ERROR_MESSAGE: &str = "Everything 查询超时或未返回结果";
const INITIAL_COOKIE: u32 = 0x4F4D_4C00;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

const REPLY_WINDOW_CLASS: &str = "OmlEverythingReply";
const REPLY_WINDOW_TITLE: &str = "oml-everything-query";

/// Everything IPC 错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EverythingError {
    /// 未找到 Everything 主窗口（Everything 未运行）。
    NotRunning,
    /// 等待回复超时。
    Timeout,
    /// 回复格式非法、过大，或查询发送失败/被拒绝。
    MalformedReply(String),
}

impl fmt::Display for EverythingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("Everything 未运行"),
            Self::Timeout => f.write_str(TIMEOUT_ERROR_MESSAGE),
            Self::MalformedReply(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for EverythingError {}

/// 把回复字节解析为文件命中列表。
pub fn parse_reply_payload(data: &[u8]) -> Result<Vec<FileHit>, EverythingError> {
    if data.len() < LIST_HEADER_SIZE {
        return Err(EverythingError::MalformedReply(
            "Everything 结果数据过短".to_string(),
        ));
    }
    let num_items = read_u32(data, 20) as usize;
    if num_items
        .checked_mul(LIST_ITEM_SIZE)
        .and_then(|size| LIST_HEADER_SIZE.checked_add(size))
        .is_none_or(|end| end > data.len())
    {
        return Err(EverythingError::MalformedReply(
            "Everything 结果条目数超出数据长度".to_string(),
        ));
    }

    let mut hits = Vec::with_capacity(num_items);
    for index in 0..num_items {
        let item_offset = LIST_HEADER_SIZE + index * LIST_ITEM_SIZE;
        let flags = read_u32(data, item_offset);
        let name_offset = read_u32(data, item_offset + 4) as usize;
        let path_offset = read_u32(data, item_offset + 8) as usize;
        let name = read_wide_string(data, name_offset)?;
        let parent_raw = read_wide_string(data, path_offset)?;
        let parent = shown_parent(parent_raw);
        let is_drive = flags & ITEM_FLAG_DRIVE != 0;
        let is_dir = flags & ITEM_FLAG_FOLDER != 0 || is_drive;
        hits.push(FileHit {
            name,
            parent,
            is_dir,
            is_drive,
        });
    }
    Ok(hits)
}

/// 构造 `EVERYTHING_IPC_COPYDATAQUERYW` 查询负载。
pub fn build_query_payload(
    reply_hwnd: isize,
    reply_copydata_message: u32,
    query: &str,
    max_results: u32,
    search_flags: u32,
    offset: u32,
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(QUERY_PAYLOAD_HEADER_SIZE + query.len() * 2 + 2);
    payload.extend_from_slice(&(reply_hwnd as u32).to_le_bytes());
    payload.extend_from_slice(&reply_copydata_message.to_le_bytes());
    payload.extend_from_slice(&search_flags.to_le_bytes());
    payload.extend_from_slice(&offset.to_le_bytes());
    payload.extend_from_slice(&max_results.to_le_bytes());
    for unit in query.encode_utf16() {
        if unit == 0 {
            continue;
        }
        payload.extend_from_slice(&unit.to_le_bytes());
    }
    payload.extend_from_slice(&[0, 0]);
    payload
}

/// 读取 `WM_COPYDATA` 的载荷。超过 [`MAX_REPLY_BYTES`] 时不读取内存，返回 `None`。
///
/// # Safety
///
/// `lp_data` 非空时必须指向至少 `cb_data` 字节、在当前调用期间有效且可读的缓冲区；
/// 当 `cb_data` 超过上限时本函数不会解引用该指针。
pub unsafe fn copy_data_payload(cb_data: u32, lp_data: *const c_void) -> Option<Vec<u8>> {
    if lp_data.is_null() || cb_data == 0 {
        return Some(Vec::new());
    }
    let len = cb_data as usize;
    if len > MAX_REPLY_BYTES {
        return None;
    }
    // SAFETY: 由调用方保证指针在 len 字节范围内有效可读（见函数安全约定）。
    let bytes = unsafe { std::slice::from_raw_parts(lp_data.cast::<u8>(), len) };
    Some(bytes.to_vec())
}

/// 处理一条窗口消息后的结果；用于把协议判定逻辑与窗口过程解耦。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyOutcome {
    /// 不是 `WM_COPYDATA`，应交给默认窗口过程。
    NotCopyData,
    /// 是 `WM_COPYDATA`，但 `dwData` 与本次查询 cookie 不匹配，忽略。
    Ignored,
    /// cookie 匹配且回复解析成功。
    Accepted(Vec<FileHit>),
    /// cookie 匹配，但回复非法（过大或解析失败）。
    Rejected(EverythingError),
}

/// 判定并解析一条回复消息：只接受 `dw_data == expected_cookie` 的 `WM_COPYDATA`。
pub fn handle_reply_message(
    expected_cookie: u32,
    msg: u32,
    dw_data: usize,
    payload: Option<&[u8]>,
) -> ReplyOutcome {
    if msg != WM_COPYDATA {
        return ReplyOutcome::NotCopyData;
    }
    if dw_data != expected_cookie as usize {
        return ReplyOutcome::Ignored;
    }
    let Some(payload) = payload else {
        return ReplyOutcome::Rejected(EverythingError::MalformedReply(
            "Everything 回复长度超出上限".to_string(),
        ));
    };
    match parse_reply_payload(payload) {
        Ok(hits) => ReplyOutcome::Accepted(hits),
        Err(err) => ReplyOutcome::Rejected(err),
    }
}

/// 生成状态栏文本。`available == false` 表示 Everything 未运行。
pub fn format_status(available: bool, version: Option<&str>) -> String {
    if !available {
        return "Everything：未运行".to_string();
    }
    match version {
        Some(version) if !version.is_empty() => format!("Everything：已连接（{version}）"),
        _ => "Everything：已连接".to_string(),
    }
}

/// 探测 Everything 并返回可直接展示的中文状态文本。
pub fn describe_status() -> String {
    let client = EverythingClient::new();
    if !client.is_available() {
        return format_status(false, None);
    }
    let version = client.version().map(format_version);
    format_status(true, version.as_deref())
}

/// Everything IPC 客户端。
#[derive(Debug)]
pub struct EverythingClient {
    timeout_ms: u32,
    cookie: AtomicU32,
}

impl Default for EverythingClient {
    fn default() -> Self {
        Self::new()
    }
}

impl EverythingClient {
    pub fn new() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            cookie: AtomicU32::new(INITIAL_COOKIE),
        }
    }

    /// 返回下一个非零 cookie（按 32 位无符号加法递增）。
    fn next_cookie(&self) -> u32 {
        let mut current = self.cookie.load(Ordering::Relaxed);
        loop {
            let mut next = current.wrapping_add(1);
            if next == 0 {
                next = 1;
            }
            match self.cookie.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    /// Everything 进程是否在运行且数据库已加载。
    pub fn is_available(&self) -> bool {
        let Some(target) = find_everything_window() else {
            return false;
        };
        let (ok, result) = send_message_timeout(
            target,
            WM_USER,
            IPC_IS_DB_LOADED as usize,
            0,
            IPC_SEND_FLAGS,
            self.timeout_ms,
        );
        ok && result != 0
    }

    /// 读取 Everything 版本 `(major, minor, revision, build)`，与 Python 版 `version()` 的
    /// `1.4.1.1032` 同源；任一命令失败返回 `None`。
    pub fn version(&self) -> Option<(u32, u32, u32, u32)> {
        let target = find_everything_window()?;
        let commands = [
            IPC_GET_MAJOR_VERSION,
            IPC_GET_MINOR_VERSION,
            IPC_GET_REVISION,
            IPC_GET_BUILD_NUMBER,
        ];
        let mut parts = [0u32; 4];
        for (index, command) in commands.into_iter().enumerate() {
            let (ok, value) = send_message_timeout(
                target,
                WM_USER,
                command as usize,
                0,
                IPC_SEND_FLAGS,
                self.timeout_ms,
            );
            if !ok {
                return None;
            }
            parts[index] = value as u32;
        }
        Some((parts[0], parts[1], parts[2], parts[3]))
    }

    /// 发送查询并等待带本次 cookie 的回复；超时后自动放宽阈值重试一次。
    pub fn search(&self, query: &str, max_results: u32) -> Result<Vec<FileHit>, EverythingError> {
        match self.search_once(query, max_results, SEARCH_TIMEOUT_MS) {
            Err(EverythingError::Timeout) => {
                self.search_once(query, max_results, SEARCH_RETRY_TIMEOUT_MS)
            }
            other => other,
        }
    }

    /// 发送单次查询并等待带本次 cookie 的回复，`wait_ms` 为等待回复的上限。
    pub(crate) fn search_once(
        &self,
        query: &str,
        max_results: u32,
        wait_ms: u32,
    ) -> Result<Vec<FileHit>, EverythingError> {
        let Some(target) = find_everything_window() else {
            return Err(EverythingError::NotRunning);
        };
        let cookie = self.next_cookie();
        let cell = Rc::new(StateCell::new(ReplyState {
            cookie,
            ..Default::default()
        }));
        let source = create_message_window(Rc::clone(&cell))?;

        let payload =
            build_query_payload(source, cookie, query, max_results, QUERY_FLAGS_DEFAULT, 0);
        let (ok, result) = send_copy_data(
            target,
            WM_COPYDATA,
            source as usize,
            EVERYTHING_IPC_COPYDATAQUERYW,
            &payload,
            IPC_SEND_FLAGS,
            wait_ms,
        );

        let outcome = if !ok {
            Err(EverythingError::MalformedReply(
                "Everything 查询发送失败或超时".to_string(),
            ))
        } else if result == 0 {
            Err(EverythingError::MalformedReply(
                "Everything 拒绝查询（可能被权限隔离或被 UIPI 拦截）".to_string(),
            ))
        } else {
            // 查询窗口仍存在，状态单元有效；窗口回调只在这条线程上运行，且下面的读取都是短借用，
            // 读取期间不调用任何 Win32 API。
            let cell = cell.as_ref();
            if cell.with(|state| state.received) {
                Ok(())
            } else {
                // `until` 只在两次 DispatchMessageW 之间被调用，不会与窗口回调的借用重叠。
                let delivered = pump_messages(|| cell.with(|state| state.received), wait_ms);
                if delivered || cell.with(|state| state.received) {
                    Ok(())
                } else {
                    Err(EverythingError::Timeout)
                }
            }
        };

        destroy_window(source);
        outcome?;
        // 窗口已销毁并放掉了它那一份句柄；状态单元由 Rc 共享，取出结果用 take_value。
        let state = cell.take_value();
        if let Some(err) = state.parse_error {
            return Err(err);
        }
        if !state.received {
            return Err(EverythingError::Timeout);
        }
        Ok(state.collected)
    }
}

impl FileSearch for EverythingClient {
    fn backend(&self) -> Option<Backend> {
        if self.is_available() {
            Some(Backend::Everything)
        } else {
            None
        }
    }

    fn status_text(&self) -> String {
        if !self.is_available() {
            return format_status(false, None);
        }
        let version = self.version().map(format_version);
        format_status(true, version.as_deref())
    }

    fn search(&self, query: &str, max_results: usize) -> Vec<FileHit> {
        let max_results = u32::try_from(max_results).unwrap_or(u32::MAX);
        match EverythingClient::search(self, query, max_results) {
            Ok(hits) => hits,
            Err(err) => {
                crate::logging::error(&format!("文件搜索失败：{err}"));
                Vec::new()
            }
        }
    }
}

#[derive(Debug, Default)]
struct ReplyState {
    cookie: u32,
    received: bool,
    collected: Vec<FileHit>,
    parse_error: Option<EverythingError>,
}

fn format_version(version: (u32, u32, u32, u32)) -> String {
    let (major, minor, revision, build) = version;
    format!("{major}.{minor}.{revision}.{build}")
}

fn find_everything_window() -> Option<isize> {
    find_window_by_class(EVERYTHING_WINDOW_CLASS)
}

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn read_wide_string(data: &[u8], offset: usize) -> Result<String, EverythingError> {
    if !offset.is_multiple_of(2) || offset + 2 > data.len() {
        return Err(EverythingError::MalformedReply(
            "Everything 结果偏移非法".to_string(),
        ));
    }
    let mut position = offset;
    while position + 2 <= data.len() {
        if data[position] == 0 && data[position + 1] == 0 {
            let mut units = Vec::with_capacity((position - offset) / 2);
            let mut cursor = offset;
            while cursor < position {
                units.push(u16::from_le_bytes([data[cursor], data[cursor + 1]]));
                cursor += 2;
            }
            return Ok(String::from_utf16_lossy(&units));
        }
        position += 2;
    }
    Err(EverythingError::MalformedReply(
        "Everything 结果字符串未结束".to_string(),
    ))
}

fn shown_parent(parent: String) -> String {
    fn is_separator(c: char) -> bool {
        c == '\\' || c == '/'
    }
    if parent.chars().last().is_some_and(is_separator) {
        let trimmed = parent.trim_end_matches(is_separator);
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    parent
}

fn window_error(context: &str, err: &windows::core::Error) -> EverythingError {
    let win_error = WinError::from_core(err);
    let code = win_error.win32_code().unwrap_or(win_error.code as u32);
    EverythingError::MalformedReply(format!("{context}（错误码 {code}）"))
}

fn create_message_window(state: Rc<StateCell<ReplyState>>) -> Result<isize, EverythingError> {
    let class_name = wide(REPLY_WINDOW_CLASS);
    let title = wide(REPLY_WINDOW_TITLE);
    // SAFETY: GetModuleHandleW(NULL) 只返回当前进程的模块句柄，无解引用。
    let module = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|err| window_error("创建查询结果窗口失败", &err))?;
    let instance = HINSTANCE(module.0);
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(reply_window_proc),
        hInstance: instance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    register_class(&class).map_err(|err| {
        let code = err.win32_code().unwrap_or(err.code as u32);
        EverythingError::MalformedReply(format!("创建查询结果窗口失败（错误码 {code}）"))
    })?;
    // SAFETY: 类名与标题在调用期间有效；创建 HWND_MESSAGE 子窗口。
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
            Some(instance),
            None,
        )
    }
    .map_err(|err| window_error("创建查询结果窗口失败", &err))?;
    let raw = window.0 as isize;
    // SAFETY: `Rc::into_raw` 把一份强引用交给窗口用户数据；销毁窗口时用 `take_state` 取回并释放。
    set_state(raw, Rc::into_raw(state).cast_mut());
    Ok(raw)
}

fn destroy_window(raw: isize) {
    // 窗口只在这条线程上使用；先取走并释放窗口持有的那份状态句柄，再销毁窗口（销毁期间到达的
    // 消息因状态已取走而回落 DefWindowProcW）。
    drop(take_state::<ReplyState>(raw));
    // SAFETY: raw 由本模块创建，且窗口状态已解除关联。
    if let Err(err) = unsafe { DestroyWindow(hwnd(raw)) } {
        crate::logging::warn(&format!("销毁查询结果窗口失败：{}", err.message()));
    }
}

/// 泵送当前线程的消息，直到 `until()` 为真或超时。
fn pump_messages(mut until: impl FnMut() -> bool, timeout_ms: u32) -> bool {
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    let mut msg = MSG::default();
    loop {
        loop {
            // SAFETY: `msg` 是有效可写的局部变量，仅取当前线程队列中的消息。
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
        if until() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn send_message_timeout(
    target: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    flags: u32,
    timeout_ms: u32,
) -> (bool, usize) {
    debug_assert_eq!(flags & SMTO_NOTIMEOUTIFNOTHUNG, 0);
    let mut result: usize = 0;
    // SAFETY: 以超时方式发送消息；`result` 是有效可写指针。
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd(target),
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
            SEND_MESSAGE_TIMEOUT_FLAGS(flags),
            timeout_ms,
            Some(&mut result),
        )
    };
    (ok.0 != 0, result)
}

fn send_copy_data(
    target: isize,
    msg: u32,
    wparam: usize,
    dw_data: usize,
    data: &[u8],
    flags: u32,
    timeout_ms: u32,
) -> (bool, usize) {
    let mut buffer = if data.is_empty() {
        vec![0u8]
    } else {
        data.to_vec()
    };
    let cds = COPYDATASTRUCT {
        dwData: dw_data,
        cbData: u32::try_from(data.len()).unwrap_or(u32::MAX),
        lpData: buffer.as_mut_ptr().cast::<c_void>(),
    };
    let result = send_message_timeout(
        target,
        msg,
        wparam,
        (&cds as *const COPYDATASTRUCT).cast::<c_void>() as isize,
        flags,
        timeout_ms,
    );
    drop(buffer);
    result
}

unsafe extern "system" fn reply_window_proc(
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
        |cell: &StateCell<ReplyState>, msg, wparam, lparam| {
            if msg != WM_COPYDATA {
                return default_proc(hwnd_value, msg, wparam, lparam);
            }
            if lparam == 0 {
                return 0;
            }
            // SAFETY: WM_COPYDATA 的 lparam 指向发送方提供的 COPYDATASTRUCT，消息处理期间有效。
            let cds = unsafe { &*(lparam as *const COPYDATASTRUCT) };
            let dw_data = cds.dwData;
            // SAFETY: lpData/cbData 由同一 COPYDATASTRUCT 描述，本函数内不越界读取。
            let payload = unsafe { copy_data_payload(cds.cbData, cds.lpData.cast_const()) };
            let cookie = cell.with(|state| state.cookie);
            match handle_reply_message(cookie, msg, dw_data, payload.as_deref()) {
                ReplyOutcome::NotCopyData => default_proc(hwnd_value, msg, wparam, lparam),
                ReplyOutcome::Ignored => 0,
                ReplyOutcome::Accepted(hits) => {
                    cell.with(|state| {
                        state.received = true;
                        state.collected.extend(hits);
                    });
                    1
                }
                ReplyOutcome::Rejected(err) => {
                    cell.with(|state| {
                        state.received = true;
                        state.parse_error = Some(err);
                    });
                    1
                }
            }
        },
    ))
}
