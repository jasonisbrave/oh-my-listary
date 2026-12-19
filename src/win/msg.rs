//! 窗口消息辅助函数：FFI 回调的 panic 隔离、窗口状态分发、窗口类注册、消息投递与窗口查找。
//!
//! 所有 `extern "system"` 回调（窗口过程、钩子、定时器、枚举回调）都必须经过这里的包装：
//! 回调里发生 panic 时记日志并返回安全默认值，绝不让 panic 穿过 FFI（设计文档 §4、§6-3）。

use std::any::Any;
use std::cell::{Cell, RefCell};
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

/// 把裸指针存进 `GWLP_USERDATA`（正常情况下用 [`install_state`]，这里留给迁移期和特殊用途）。
pub fn set_state<T>(hwnd: isize, state: *mut T) {
    unsafe { SetWindowLongPtrW(self::hwnd(hwnd), GWLP_USERDATA, state as isize) };
}

/// 取出 `GWLP_USERDATA` 里的指针；未设置时为空。
pub fn state_ptr<T>(hwnd: isize) -> *mut T {
    (unsafe { GetWindowLongPtrW(self::hwnd(hwnd), GWLP_USERDATA) }) as *mut T
}

/// 默认的窗口过程（`DefWindowProcW`）。
pub fn default_proc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { DefWindowProcW(self::hwnd(hwnd), msg, WPARAM(wparam), LPARAM(lparam)) }.0
}

/// 可重入窗口的状态单元。
///
/// 很多 Win32 调用会同步回到本线程的窗口过程：`ShowWindow`、`SetWindowPos`、`MoveWindow`、
/// `SetFocus`、`SetForegroundWindow`、`SetWindowTextW`、发给本线程窗口的 `SendMessageW`、
/// `GetWindowTextW`、`TrackPopupMenu`、`DestroyWindow` 等等。窗口过程如果在回调期间仍持有状态的
/// `&mut`，重入的那一层就会再造出一个重叠的 `&mut`，这是未定义行为。
///
/// 所以窗口状态一律放进 `StateCell`，并遵守一条规则：
///
/// **持有借用期间，不得调用任何可能同步重入窗口过程的 Win32 API。**
///
/// 做法是把处理器拆成「短借用取值 → 释放后调用 API → 短借用写回」三步。[`dispatch`] 在进入
/// 处理器之前检查外层借用是否已经释放；没有释放时记一条警告、计数加一，并让这条消息回落
/// [`default_proc`]。
#[derive(Debug)]
pub struct StateCell<T> {
    value: RefCell<T>,
    reentered: Cell<u64>,
}

impl<T> StateCell<T> {
    pub fn new(value: T) -> Self {
        Self {
            value: RefCell::new(value),
            reentered: Cell::new(0),
        }
    }

    /// 取回内部值（销毁时用）。
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }

    /// 短作用域的可变访问。`f` 返回之前必须结束借用：`f` 里面不要调用可能重入的 Win32 API。
    /// 外层借用未释放时再次调用会 panic（由 [`dispatch`] 捕获，不会穿过 FFI）。
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        self.try_with(f)
            .expect("StateCell 重入：外层借用未释放就再次借用")
    }

    /// 同 [`Self::with`]，但外层借用未释放时返回 `None`（用于不经过 [`dispatch`] 的回调，如子类化过程）。
    pub fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut guard = self.value.try_borrow_mut().ok()?;
        Some(f(&mut *guard))
    }

    /// 当前是否有借用未释放。
    pub fn is_borrowed(&self) -> bool {
        self.value.try_borrow_mut().is_err()
    }

    /// 因外层借用未释放而被 [`dispatch`] 丢弃的消息次数（正确实现下恒为 0）。
    pub fn dropped_messages(&self) -> u64 {
        self.reentered.get()
    }
}

/// 把窗口状态装进窗口：装箱后把指针写进 `GWLP_USERDATA`，窗口过程用 [`dispatch`] 取回。
/// 返回同一个指针；窗口销毁时用 [`take_state`] 取回并释放。
pub fn install_state<T>(hwnd: isize, value: T) -> *mut StateCell<T> {
    let cell = Box::into_raw(Box::new(StateCell::new(value)));
    set_state(hwnd, cell);
    cell
}

/// 取窗口的状态单元；未安装时返回 `None`。返回的引用只在 [`take_state`] 之前有效。
pub fn state_cell<T: 'static>(hwnd: isize) -> Option<&'static StateCell<T>> {
    let ptr = state_ptr::<StateCell<T>>(hwnd);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: 非空指针来自 `install_state` 的 `Box::into_raw`；窗口过程与 `take_state` 都在窗口
    // 所属线程上运行，取走之后 `GWLP_USERDATA` 被清空，不会再给出这个指针。
    Some(unsafe { &*ptr })
}

/// 取回窗口状态并清空 `GWLP_USERDATA`（在 `WM_NCDESTROY` 里调用，或在消息循环结束后调用）。
pub fn take_state<T>(hwnd: isize) -> Option<Box<StateCell<T>>> {
    let ptr = state_ptr::<StateCell<T>>(hwnd);
    if ptr.is_null() {
        return None;
    }
    set_state::<StateCell<T>>(hwnd, std::ptr::null_mut());
    // SAFETY: 指针来自 `install_state` 的 `Box::into_raw`；清空 `GWLP_USERDATA` 之后这里是唯一持有者。
    Some(unsafe { Box::from_raw(ptr) })
}

/// 窗口过程分发：把窗口的状态单元交给 `handler`。
///
/// 状态尚未安装（窗口创建早期）、已经取走（销毁晚期）、外层借用未释放（回调重入）或 `handler`
/// panic 时，回落 [`default_proc`]。`handler` 返回后不再访问状态，所以它可以在返回前用
/// [`take_state`] 把状态取走。
pub fn dispatch<T: 'static>(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    handler: impl FnOnce(&StateCell<T>, u32, usize, isize) -> isize,
) -> isize {
    let Some(cell) = state_cell::<T>(hwnd) else {
        return default_proc(hwnd, msg, wparam, lparam);
    };
    match catch_unwind(AssertUnwindSafe(|| {
        if cell.is_borrowed() {
            cell.reentered.set(cell.reentered.get() + 1);
            crate::logging::warn(&format!(
                "窗口回调重入（窗口 0x{hwnd:X}，消息 0x{msg:X}）：外层借用尚未释放，这条消息回落 DefWindowProc"
            ));
            return default_proc(hwnd, msg, wparam, lparam);
        }
        handler(cell, msg, wparam, lparam)
    })) {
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

/// 迁移期专用：旧版分发，把状态作为 `&mut T` 交给整个 `handler`。
///
/// **处理器在持有 `&mut T` 期间调用任何可能重入窗口过程的 Win32 API 都是未定义行为**，新代码
/// 一律用 [`dispatch`]；尚未迁移的两个调用点（`ui/mod.rs`、`app.rs`）迁完后删除本函数。
pub fn dispatch_legacy<T>(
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
