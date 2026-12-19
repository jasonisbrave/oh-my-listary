//! Win32 错误码与错误信息转换。
//!
//! 三类失败统一成 [`WinError`]：`HRESULT`（`windows` crate 的 `Result`）、Win32 `GetLastError()`、
//! `std::io::Error`。错误码统一按 `HRESULT` 存放（Win32 码位于 `FACILITY_WIN32`），
//! [`WinError::win32_code`] 可以取回原始 Win32 码。
//!
//! 取 `GetLastError()` 必须紧跟在失败调用之后，中间不能再调用其他 Win32 函数：
//! 能返回 `Result` / `BOOL` 的 API 优先用 [`check_bool`]、[`check_hresult`]、[`check_ptr`]。

use std::fmt;

use windows::Win32::Foundation::{E_FAIL, WIN32_ERROR};
use windows::core::{BOOL, HRESULT};

/// `FACILITY_WIN32`：`HRESULT` 里表示「低 16 位是 Win32 错误码」的设施号。
const FACILITY_WIN32: u32 = 7;

/// Win32 / COM / IO 失败。值语义，可跨线程。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct WinError {
    /// 统一按 `HRESULT` 存放；成功码归一为 `E_FAIL`。
    pub code: i32,
}

impl WinError {
    /// 由 `HRESULT` 构造；成功码不算错误，归一为 `E_FAIL`。
    pub fn from_hresult(hr: HRESULT) -> Self {
        Self {
            code: if hr.is_ok() { E_FAIL.0 } else { hr.0 },
        }
    }

    /// 读取调用线程的 `GetLastError()`。
    pub fn last() -> Self {
        Self::from_hresult(HRESULT::from_thread())
    }

    /// 由 Win32 错误码构造。
    pub fn from_win32(code: u32) -> Self {
        Self::from_hresult(WIN32_ERROR(code).to_hresult())
    }

    /// 由 `windows` crate 的错误构造。
    pub fn from_core(err: &windows::core::Error) -> Self {
        Self::from_hresult(err.code())
    }

    /// 由 `std::io::Error` 构造；没有系统码的错误记为 `E_FAIL`。
    pub fn from_std(err: &std::io::Error) -> Self {
        match err.raw_os_error() {
            Some(code) => Self::from_win32(code as u32),
            None => Self { code: E_FAIL.0 },
        }
    }

    /// 对应的 `HRESULT`。
    pub fn hresult(&self) -> HRESULT {
        HRESULT(self.code)
    }

    /// 如果本错误是 Win32 错误码，返回它；否则 `None`。
    pub fn win32_code(&self) -> Option<u32> {
        let raw = self.code as u32;
        if (raw >> 16) & 0x7FF == FACILITY_WIN32 {
            Some(raw & 0xFFFF)
        } else {
            None
        }
    }

    /// 是否为指定的 Win32 错误码。
    pub fn is_win32(&self, code: u32) -> bool {
        self.win32_code() == Some(code)
    }
}

impl fmt::Display for WinError {
    /// 格式：`系统消息（0x80070002）`；取不到系统消息时只有 `错误 0x…`。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = HRESULT(self.code).message();
        let text = text.trim();
        if text.is_empty() {
            write!(f, "错误 0x{:08X}", self.code as u32)
        } else {
            write!(f, "{text}（0x{:08X}）", self.code as u32)
        }
    }
}

impl std::error::Error for WinError {}

impl From<windows::core::Error> for WinError {
    fn from(err: windows::core::Error) -> Self {
        Self::from_core(&err)
    }
}

impl From<std::io::Error> for WinError {
    fn from(err: std::io::Error) -> Self {
        Self::from_std(&err)
    }
}

/// 把 `BOOL` 转成 `Result`，失败时取 `GetLastError()`。
pub fn check_bool(ok: BOOL) -> Result<(), WinError> {
    if ok.as_bool() {
        Ok(())
    } else {
        Err(WinError::last())
    }
}

/// 把 `HRESULT` 转成 `Result`。
pub fn check_hresult(hr: HRESULT) -> Result<(), WinError> {
    if hr.is_ok() {
        Ok(())
    } else {
        Err(WinError::from_hresult(hr))
    }
}

/// 检查「失败时返回空指针」的 API 结果，空指针转为 `GetLastError()`。
pub fn check_ptr<T>(ptr: *mut T) -> Result<*mut T, WinError> {
    if ptr.is_null() {
        Err(WinError::last())
    } else {
        Ok(ptr)
    }
}
