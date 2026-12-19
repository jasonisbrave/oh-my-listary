//! DPI 感知与坐标换算辅助。
//!
//! [`scale`] 是纯函数，已按 `docs/rust-design.md` §5 的契约定稿；
//! 其余三项由 SYS lane 在 Pass 1a 实现，当前是编译用桩（返回「未启用」与 96）。

/// 按 96 DPI 基准缩放：`(value * dpi + 48) / 96`，四舍五入。
pub fn scale(value: i32, dpi: u32) -> i32 {
    ((i64::from(value) * i64::from(dpi) + 48) / 96) as i32
}

/// 请求 Per-Monitor-V2 → Per-Monitor → System 的 DPI 感知；返回是否达到 Per-Monitor 及以上。
pub fn enable_awareness() -> bool {
    false
}

/// 返回窗口所在显示器的 DPI；无效窗口回落 96。
pub fn dpi_for_window(_hwnd: isize) -> u32 {
    96
}

/// 返回显示器的有效 DPI；取不到回落 96。
pub fn dpi_for_monitor(_hmonitor: isize) -> u32 {
    96
}
