//! 窗口消息辅助函数：FFI 回调的 panic 隔离、窗口状态分发、窗口类注册、消息投递与窗口查找。
//!
//! 所有 `extern "system"` 回调（窗口过程、钩子、定时器、枚举回调）都必须经过这里的包装：
//! 回调里发生 panic 时记日志并返回安全默认值，绝不让 panic 穿过 FFI（设计文档 §4、§6-3）。

use std::any::Any;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::win::error::WinError;
use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, FindWindowW, GWLP_USERDATA, GetWindowLongPtrW, PostMessageW, RegisterClassExW,
    RegisterWindowMessageW, SetWindowLongPtrW, WNDCLASSEXW,
};
use windows::core::PCWSTR;

/// FFI 回调的 panic 隔离：执行 `f`，panic 时记日志并返回 `default`。
pub fn catch_panic<T>(default: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(payload) => {
            crate::logging::error(&format!("回调发生 panic：{}", panic_message(payload)));
            default
        }
    }
}

/// 把 panic 载荷转成可读文本。
pub fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "未知 panic".to_string()
    }
}

/// 字符串转以 NUL 结尾的 UTF-16，供 `PCWSTR` / `PWSTR` 使用。
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `isize` 还原成 `HWND`。
pub fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

/// 把窗口状态的裸指针存进 `GWLP_USERDATA`（窗口过程用 [`dispatch`] 取回）。
pub fn set_state<T>(hwnd: isize, state: *mut T) {
    unsafe { SetWindowLongPtrW(self::hwnd(hwnd), GWLP_USERDATA, state as isize) };
}

/// 取出 `GWLP_USERDATA` 里的状态指针；未设置时为空。
pub fn state_ptr<T>(hwnd: isize) -> *mut T {
    (unsafe { GetWindowLongPtrW(self::hwnd(hwnd), GWLP_USERDATA) }) as *mut T
}

/// 默认的窗口过程（`DefWindowProcW`）。
pub fn default_proc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { DefWindowProcW(self::hwnd(hwnd), msg, WPARAM(wparam), LPARAM(lparam)) }.0
}

/// 窗口过程分发：把 `GWLP_USERDATA` 指向的状态（`&mut T`）交给 `handler`。
///
/// 状态尚未设置（窗口创建早期）、已经取走（销毁晚期）或 `handler` panic 时，回落
/// [`default_proc`]。`handler` 返回后不再访问状态，所以它可以在返回前把状态取走。
pub fn dispatch<T>(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    handler: impl FnOnce(&mut T, u32, usize, isize) -> isize,
) -> isize {
    let ptr = state_ptr::<T>(hwnd);
    if ptr.is_null() {
        return default_proc(hwnd, msg, wparam, lparam);
    }
    // SAFETY: 指针由本窗口的创建代码通过 `set_state` 写入，只在窗口过程（同一线程）里访问；
    // `handler` 结束后不再解引用。
    let state = unsafe { &mut *ptr };
    match catch_unwind(AssertUnwindSafe(|| handler(state, msg, wparam, lparam))) {
        Ok(result) => result,
        Err(payload) => {
            crate::logging::error(&format!(
                "窗口过程发生 panic（消息 0x{msg:X}）：{}",
                panic_message(payload)
            ));
            default_proc(hwnd, msg, wparam, lparam)
        }
    }
}

/// 注册窗口类；同名类已存在时视为成功（本进程内只注册一次）。
pub fn register_class(class: &WNDCLASSEXW) -> Result<(), WinError> {
    let atom = unsafe { RegisterClassExW(class) };
    if atom != 0 {
        return Ok(());
    }
    let err = WinError::last();
    if err.is_win32(ERROR_CLASS_ALREADY_EXISTS.0) {
        Ok(())
    } else {
        Err(err)
    }
}

/// 登记广播消息号；失败返回 0。
pub fn register_window_message(name: &str) -> u32 {
    let name = wide(name);
    unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
}

/// 异步投递消息；失败返回 `false`（调用方据此决定是否释放随消息传递的所有权）。
pub fn post_message(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> bool {
    unsafe { PostMessageW(Some(self::hwnd(hwnd)), msg, WPARAM(wparam), LPARAM(lparam)) }.is_ok()
}

/// 按窗口类名查找顶层窗口（不找 message-only 窗口）；不存在时返回 `None`。
pub fn find_window_by_class(class_name: &str) -> Option<isize> {
    let class_name = wide(class_name);
    let found = unsafe { FindWindowW(PCWSTR(class_name.as_ptr()), PCWSTR::null()) }.ok()?;
    let raw = found.0 as isize;
    (raw != 0).then_some(raw)
}
