//! DPI 感知与坐标换算辅助。
//!
//! [`scale`] 与感知、查询函数均按 `docs/rust-design.md` §5 的契约实现。

use std::ffi::c_void;

use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::SetProcessDPIAware;

use crate::win::msg::hwnd as to_hwnd;

/// 按 96 DPI 基准缩放：`(value * dpi + 48) / 96`，四舍五入。
pub fn scale(value: i32, dpi: u32) -> i32 {
    ((i64::from(value) * i64::from(dpi) + 48) / 96) as i32
}

/// 请求 Per-Monitor-V2 → Per-Monitor → System 的 DPI 感知；返回是否达到 Per-Monitor 及以上。
pub fn enable_awareness() -> bool {
    // SAFETY: `SetProcessDpiAwarenessContext` 只读取传入的常量上下文句柄，无指针参数。
    if unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.is_ok()
    {
        return true;
    }
    // SAFETY: 同上，传入的是系统预定义的 Per-Monitor 上下文常量。
    if unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE) }.is_ok() {
        return true;
    }
    // SAFETY: `SetProcessDPIAware` 无参数，只设置当前进程的 DPI 感知模式。
    let _ = unsafe { SetProcessDPIAware() };
    false
}

/// 返回窗口所在显示器的 DPI；无效窗口回落 96。
pub fn dpi_for_window(hwnd: isize) -> u32 {
    if hwnd == 0 {
        return 96;
    }
    // SAFETY: `GetDpiForWindow` 只查询窗口属性；无效句柄时返回 0，不会解引用调用方内存。
    let dpi = unsafe { GetDpiForWindow(to_hwnd(hwnd)) };
    if dpi == 0 { 96 } else { dpi }
}

/// 返回显示器的有效 DPI；取不到回落 96。
pub fn dpi_for_monitor(hmonitor: isize) -> u32 {
    if hmonitor == 0 {
        return 96;
    }
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    // SAFETY: `hmonitor` 为非空句柄（空值已在上面排除）；两个输出指针指向本函数栈上的有效变量。
    let ok = unsafe {
        GetDpiForMonitor(
            HMONITOR(hmonitor as *mut c_void),
            MDT_EFFECTIVE_DPI,
            &mut dpi_x,
            &mut dpi_y,
        )
    }
    .is_ok();
    if ok && dpi_x > 0 { dpi_x } else { 96 }
}
