//! 顶层窗口枚举、前景窗口查询、窗口激活与显示器信息。
//!
//! R0 仅提供编译用桩；SYS lane 在 `win/window.rs` 内实现 `/simplify` 等价行为。

use crate::win::geom::Rect;

/// 窗口条目，供搜索排序与面板展示使用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowItem {
    pub hwnd: isize,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    pub exe_path: String,
    pub exe_name: String,
}

/// 显示器工作区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorArea {
    pub work: Rect,
    pub dpi: u32,
}

impl Default for MonitorArea {
    fn default() -> Self {
        Self {
            work: Rect::default(),
            dpi: 96,
        }
    }
}

/// 枚举当前用户可切换的顶层窗口（按 Z 序，过滤不可见/工具窗口等）。
pub fn collect_windows(_exclude_pids: &[u32]) -> Vec<WindowItem> {
    Vec::new()
}

/// 返回当前前台窗口句柄（`GetForegroundWindow`）。
pub fn foreground_hwnd() -> Option<isize> {
    None
}

/// 尝试将指定窗口切到前台。
pub fn activate_window(_hwnd: isize) -> bool {
    false
}

/// 强制把指定窗口置前（用于前台锁场景的降级路径）。
pub fn force_foreground(_hwnd: isize) -> bool {
    false
}

/// 返回鼠标所在显示器的工作区与 DPI。
pub fn monitor_at_mouse() -> MonitorArea {
    MonitorArea::default()
}
