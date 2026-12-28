//! 面板顶层窗口、输入框与消息循环（PALETTE lane 实现）。

use std::cell::Cell;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicI8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, GlobalFree, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetObjectW, HDC, HGDIOBJ, InvalidateRect, LOGBRUSH, SetBkColor, SetTextColor,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::Ime::{
    GCS_COMPSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_MENU, VK_NEXT,
    VK_PRIOR, VK_RETURN, VK_UP,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL,
    ES_LEFT, GetClassNameW, GetClientRect, GetCursorPos, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, HMENU, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IsChild, KillTimer,
    LoadCursorW, MF_STRING, MoveWindow, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetTimer, SetWindowPos, SetWindowTextW,
    ShowWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WA_INACTIVE,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT,
    WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCDESTROY, WM_NULL, WM_PAINT, WM_RBUTTONUP, WM_SETFONT, WM_SIZE, WM_SYSCHAR, WM_SYSKEYDOWN,
    WM_TIMER, WNDCLASSEXW, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::PCWSTR;

use crate::config::Config;
use crate::filesearch::{Backend, FileResults, FileSearchWorker};
use crate::launcher;
use crate::logging;
use crate::win::geom::Rect;
use crate::win::handle::OwnedMenu;
use crate::win::icon::IconCache;
use crate::win::msg::{self, StateCell};
use crate::win::{dpi, window};

use self::layout::Layout;
use self::model::{Entry, PaletteModel};
use self::paint::Painter;
use self::theme::Theme;

pub mod layout;
pub mod model;
pub mod paint;
pub mod settings;
pub mod theme;

const PALETTE_CLASS: &str = "omlPaletteWindow";
const PALETTE_TITLE: &str = "oh-my-listary";
const EDIT_ID: usize = 1001;
const SUBCLASS_ID: usize = 1;
const TIMER_FOCUS_RETRY: usize = 1;
const TIMER_FOCUS_RECHECK: usize = 2;

/// 失焦后延迟复核实际前台的毫秒数。
pub const FOCUS_RECHECK_DELAY_MS: u32 = 120;

/// 显示后的前台保护时间。
const SHOW_FOCUS_GRACE_MS: u64 = 300;

/// 本线程输入法宿主窗口的类名。
const IME_CLASS_NAMES: [&str; 2] = ["IME", "MSCTFIME UI"];

/// 状态栏默认提示。
const STATUS_HINT: &str =
    "输入筛选  |  ↑↓ 选择  |  Enter 跳转  |  Alt+数字 直选  |  Ctrl+Enter 定位  |  Esc 关闭";

/// 面板首次取得前台失败后的重试间隔（毫秒）。
pub const FOCUS_RETRY_DELAYS_MS: [u32; 2] = [70, 180];

/// 前台激活重试动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusAction {
    /// 已取得前台或无需重试。
    None,
    /// 延迟指定毫秒后重试。
    Retry(u32),
    /// 重试次数耗尽。
    GiveUp,
}

/// 控制面板前台激活的重试状态机。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FocusRetry {
    attempt: usize,
}

impl FocusRetry {
    /// 新的重试状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 面板重新显示时重置。
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// 根据可见性与激活结果决定下一步；隐藏时不调用激活闭包。
    pub fn action<F: FnOnce() -> bool>(&mut self, visible: bool, activate: F) -> FocusAction {
        if !visible {
            self.attempt = 0;
            return FocusAction::None;
        }
        if activate() {
            self.attempt = 0;
            return FocusAction::None;
        }
        let Some(&delay) = FOCUS_RETRY_DELAYS_MS.get(self.attempt) else {
            return FocusAction::GiveUp;
        };
        self.attempt += 1;
        FocusAction::Retry(delay)
    }
}

/// 失焦判定需要的单个窗口事实。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusProbe {
    pub hwnd: isize,
    pub is_own: bool,
    pub in_current_thread: bool,
    pub class_name: Option<String>,
}

/// 一次失焦事件采集到的全部事实。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusFacts {
    pub target: FocusProbe,
    pub foreground: FocusProbe,
}

/// 失焦处理决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusDecision {
    /// 隐藏面板。
    Hide,
    /// 不处理，保持显示。
    Ignore,
    /// 延迟后复核实际前台再决定。
    Recheck,
}

fn is_current_thread_ime(probe: &FocusProbe) -> bool {
    probe.in_current_thread
        && probe
            .class_name
            .as_deref()
            .is_some_and(|name| IME_CLASS_NAMES.contains(&name))
}

/// 纯函数：根据失焦目标与当前前台事实决定立即隐藏、忽略或延迟复核。
pub fn decide_focus_lost(facts: &FocusFacts) -> FocusDecision {
    if facts.target.hwnd == 0 || facts.target.is_own || is_current_thread_ime(&facts.target) {
        return FocusDecision::Ignore;
    }
    if facts.foreground.is_own || is_current_thread_ime(&facts.foreground) {
        return FocusDecision::Ignore;
    }
    FocusDecision::Recheck
}

/// 纯函数：延迟复核时，只有实际前台仍不属于面板（也不是本线程输入法窗口）才隐藏。
pub fn decide_focus_recheck(facts: &FocusFacts) -> FocusDecision {
    if facts.foreground.is_own || is_current_thread_ime(&facts.foreground) {
        FocusDecision::Ignore
    } else {
        FocusDecision::Hide
    }
}

/// 面板位置计算：夹在给定显示器工作区内（沿用 Python 版比例与偏移）。
pub fn panel_rect(work: Rect, dpi: u32, width: i32, height: i32) -> Rect {
    let work_w = work.width().max(1);
    let work_h = work.height().max(1);
    let width = width.clamp(1, work_w);
    let height = height.clamp(1, work_h);
    let x = work.left + (work_w - width).max(0) / 2;
    let preferred_top = dpi::scale(40, dpi);
    let ratio_top = (i64::from(work_h) * 18 / 100) as i32;
    let mut y = work.top + preferred_top.max(ratio_top);
    let bottom = work.top + work_h;
    if y + height > bottom {
        y = work.top.max(bottom - height);
    }
    Rect {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    }
}

struct PaletteState {
    hwnd: isize,
    edit_hwnd: isize,
    config: Config,
    worker: Arc<FileSearchWorker>,
    model: PaletteModel,
    theme: Theme,
    painter: Painter,
    /// 与绘制器共享的图标缓存；列表变化与 DPI 变化时后台预热。
    icons: Arc<IconCache>,
    layout: Layout,
    dpi: u32,
    visible: bool,
    seq: u64,
    focus_retry: FocusRetry,
    shown_at: Option<Instant>,
    suppress_edit_change: bool,
    topmost: bool,
    index_activity_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 鼠标当前悬停的条目下标（上次 `WM_MOUSEMOVE` 命中的行；离开列表时为 `None`）。
    hovered: Option<usize>,
}

/// 面板右键菜单动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum MenuAction {
    /// 切换到该窗口。
    SwitchWindow,
    /// 最小化该窗口。
    MinimizeWindow,
    /// 复制条目对应的路径。
    CopyPath,
    /// 打开文件。
    OpenFile,
    /// 在资源管理器中定位文件。
    LocateFile,
}

/// 窗口项右键菜单（顺序固定；不提供「关闭窗口」）。
#[doc(hidden)]
pub const WINDOW_MENU_ACTIONS: [MenuAction; 3] = [
    MenuAction::SwitchWindow,
    MenuAction::MinimizeWindow,
    MenuAction::CopyPath,
];

/// 文件项右键菜单（顺序固定）。
#[doc(hidden)]
pub const FILE_MENU_ACTIONS: [MenuAction; 3] = [
    MenuAction::OpenFile,
    MenuAction::CopyPath,
    MenuAction::LocateFile,
];

/// 切换窗口失败的提示。
const NOTICE_SWITCH_FAILED: &str = "无法切换到窗口";

/// 最小化窗口失败的提示。
const NOTICE_MINIMIZE_FAILED: &str = "无法最小化窗口";

/// 复制路径失败的提示。
const NOTICE_COPY_FAILED: &str = "复制路径失败";

/// 面板窗口句柄包装。
#[derive(Debug)]
pub struct Palette {
    hwnd: isize,
}

thread_local! {
    static SUBCLASS_REENTRY_WARNED: Cell<bool> = const { Cell::new(false) };
    static SUBCLASS_REENTRY_DROPS: Cell<u64> = const { Cell::new(0) };
}

/// 测试辅助：当前线程中子类化回调因外层借用未释放而回落的次数。
#[doc(hidden)]
pub fn debug_subclass_reentry_drops() -> u64 {
    SUBCLASS_REENTRY_DROPS.with(Cell::get)
}

fn effective_dpi(dpi: u32) -> u32 {
    if dpi == 0 { 96 } else { dpi }
}

fn register_palette_class(instance: HINSTANCE) -> Result<(), String> {
    let class_name = msg::wide(PALETTE_CLASS);
    let cursor =
        unsafe { LoadCursorW(None, IDC_ARROW) }.map_err(|err| format!("加载光标失败：{err}"))?;
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(palette_proc),
        hInstance: instance,
        hCursor: cursor,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    msg::register_class(&wc).map_err(|err| format!("注册面板窗口类失败：{err}"))
}

fn client_size(hwnd: isize) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: `rect` 是有效的可写 RECT；`hwnd` 是本线程的面板窗口句柄。
    if unsafe { GetClientRect(msg::hwnd(hwnd), &mut rect) }.is_err() {
        return (0, 0);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

fn invalidate_hwnd(hwnd: isize) {
    // SAFETY: `hwnd` 是本线程面板窗口句柄；重绘区域为整个客户区。
    let _ = unsafe { InvalidateRect(Some(msg::hwnd(hwnd)), None, false) };
}

fn invalidate_cell(cell: &StateCell<PaletteState>) {
    let hwnd = cell.with(|state| state.hwnd);
    invalidate_hwnd(hwnd);
}

fn send_edit_font(edit_hwnd: isize, font: isize) {
    if edit_hwnd == 0 || font == 0 {
        return;
    }
    // SAFETY: 字体来自当前主题并保持存活；输入框是本窗口的子控件。
    let _ = unsafe {
        SendMessageW(
            msg::hwnd(edit_hwnd),
            WM_SETFONT,
            Some(WPARAM(font as usize)),
            Some(LPARAM(1)),
        )
    };
}

fn apply_edit_font(cell: &StateCell<PaletteState>) {
    let (edit_hwnd, font) = cell.with(|state| (state.edit_hwnd, state.theme.input_font()));
    send_edit_font(edit_hwnd, font);
}

/// 先构造新主题并让输入框换用新字体，再释放旧主题与旧绘制器。
fn install_theme(
    cell: &StateCell<PaletteState>,
    dpi: u32,
    name: &str,
    font_size: i32,
    show_process: bool,
) {
    let new_theme = theme::theme_for(name, dpi, font_size);
    let mut new_painter = Painter::new(dpi);
    new_painter.set_show_process(show_process);
    let (edit_hwnd, font, old_theme, old_painter) = cell.with(|state| {
        if state.dpi != dpi {
            state.icons.set_dpi(dpi);
        }
        new_painter.set_icons(Arc::clone(&state.icons));
        let old_theme = std::mem::replace(&mut state.theme, new_theme);
        let old_painter = std::mem::replace(&mut state.painter, new_painter);
        state.dpi = dpi;
        (
            state.edit_hwnd,
            state.theme.input_font(),
            old_theme,
            old_painter,
        )
    });
    send_edit_font(edit_hwnd, font);
    drop(old_theme);
    drop(old_painter);
}

fn apply_topmost(hwnd: isize, topmost: bool) {
    let insert_after = Some(if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    });
    // SAFETY: 只调整 Z 序，不移动、不缩放、不激活面板窗口。
    if let Err(err) = unsafe {
        SetWindowPos(
            msg::hwnd(hwnd),
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    } {
        logging::warn(&format!("设置窗口置顶状态失败：{err}"));
    }
}

fn relayout(cell: &StateCell<PaletteState>) {
    let hwnd = cell.with(|state| state.hwnd);
    let (width, height) = client_size(hwnd);
    let (edit_hwnd, input) = cell.with(|state| {
        let show_process = state.config.show_process;
        let mut layout =
            layout::layout_with_process(width, height, &state.model, &state.theme, show_process);
        if state.model.first_visible_row > layout.max_first_row {
            state.model.first_visible_row = layout.max_first_row;
            layout = layout::layout_with_process(
                width,
                height,
                &state.model,
                &state.theme,
                show_process,
            );
        }
        state.layout = layout;
        (state.edit_hwnd, state.layout.input)
    });
    if edit_hwnd != 0 && input.width() > 0 && input.height() > 0 {
        // SAFETY: 输入框是本面板子窗口，布局矩形有效且为正尺寸。
        let _ = unsafe {
            MoveWindow(
                msg::hwnd(edit_hwnd),
                input.left,
                input.top,
                input.width(),
                input.height(),
                true,
            )
        };
    }
}

/// 选择变化后重排、重算滚动位置并重绘。
fn reveal_and_layout(cell: &StateCell<PaletteState>) {
    relayout(cell);
    let changed = cell.with(|state| {
        let list_height = state.layout.list.height();
        let desired = layout::first_row_to_show_with_process(
            &state.model,
            &state.theme,
            list_height,
            state.config.show_process,
        );
        if desired != state.model.first_visible_row {
            state.model.first_visible_row = desired;
            true
        } else {
            false
        }
    });
    if changed {
        relayout(cell);
    }
    prewarm_icons(cell);
    invalidate_cell(cell);
}

/// 把当前列表条目的图标键交给后台线程预热；未命中由绘制画占位，不阻塞。
fn prewarm_icons(cell: &StateCell<PaletteState>) {
    let Some((hwnd, icons, keys)) = cell.try_with(|state| {
        let mut keys = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for entry in &state.model.entries {
            let key = entry.icon_key();
            if seen.insert(key.clone()) {
                keys.push(key);
            }
        }
        (state.hwnd, Arc::clone(&state.icons), keys)
    }) else {
        return;
    };
    icons.prewarm_async(hwnd, keys);
}

fn ensure_foreground(cell: &StateCell<PaletteState>) {
    let (visible, hwnd) = cell.with(|state| (state.visible, state.hwnd));
    let activated = if visible {
        window::activate_window(hwnd)
    } else {
        false
    };
    let visible_now = cell.with(|state| state.visible);
    let action = cell.with(|state| state.focus_retry.action(visible_now, || activated));
    match action {
        FocusAction::None => {}
        FocusAction::Retry(delay) => {
            // SAFETY: `hwnd` 是本线程面板窗口，定时器回调发往该窗口。
            let timer_id =
                unsafe { SetTimer(Some(msg::hwnd(hwnd)), TIMER_FOCUS_RETRY, delay, None) };
            if timer_id == 0 {
                logging::warn("设置前台重试定时器失败");
            }
        }
        FocusAction::GiveUp => {
            logging::warn("面板多次尝试后仍未取得前台焦点");
        }
    }
}

fn hide_cell(cell: &StateCell<PaletteState>) {
    let hwnd = cell.with(|state| {
        state.visible = false;
        state.shown_at = None;
        state.seq = state.seq.wrapping_add(1);
        state.model.file_pending = false;
        state.focus_retry.reset();
        state.hwnd
    });
    let target = msg::hwnd(hwnd);
    // SAFETY: 定时器与窗口都属于本线程面板；重复取消失败可忽略。
    let _ = unsafe { KillTimer(Some(target), TIMER_FOCUS_RETRY) };
    // SAFETY: 同上，取消失焦复核定时器。
    let _ = unsafe { KillTimer(Some(target), TIMER_FOCUS_RECHECK) };
    // SAFETY: 隐藏本线程创建的面板窗口，不释放窗口。
    let _ = unsafe { ShowWindow(target, SW_HIDE) };
}

fn probe_window(hwnd_raw: isize, palette_hwnd: isize) -> FocusProbe {
    if hwnd_raw == 0 {
        return FocusProbe::default();
    }
    let window = msg::hwnd(hwnd_raw);
    let palette = msg::hwnd(palette_hwnd);
    // SAFETY: 两个句柄都是当前桌面上的窗口句柄；IsChild 只查询父子关系。
    let is_own = hwnd_raw == palette_hwnd || unsafe { IsChild(palette, window) }.as_bool();
    // SAFETY: 无参数，返回当前线程 ID。
    let current_tid = unsafe { GetCurrentThreadId() };
    // SAFETY: 只查询窗口所属线程 ID，不写输出指针。
    let tid = unsafe { GetWindowThreadProcessId(window, None) };
    let mut buffer = [0u16; 256];
    // SAFETY: 缓冲区有效可写；失败时返回 0。
    let len = unsafe { GetClassNameW(window, &mut buffer) }.max(0) as usize;
    let class_name = (len > 0).then(|| String::from_utf16_lossy(&buffer[..len.min(buffer.len())]));
    FocusProbe {
        hwnd: hwnd_raw,
        is_own,
        in_current_thread: tid != 0 && tid == current_tid,
        class_name,
    }
}

fn collect_focus_facts(palette_hwnd: isize, target_hwnd: isize) -> FocusFacts {
    let foreground = window::foreground_hwnd().unwrap_or(0);
    FocusFacts {
        target: probe_window(target_hwnd, palette_hwnd),
        foreground: probe_window(foreground, palette_hwnd),
    }
}

fn try_with_state<R>(
    cell: &StateCell<PaletteState>,
    f: impl FnOnce(&mut PaletteState) -> R,
) -> Option<R> {
    match cell.try_with(f) {
        Some(value) => {
            SUBCLASS_REENTRY_WARNED.with(|flag| flag.set(false));
            Some(value)
        }
        None => {
            let should_warn = SUBCLASS_REENTRY_WARNED.with(|flag| !flag.replace(true));
            SUBCLASS_REENTRY_DROPS.with(|count| count.set(count.get() + 1));
            if should_warn {
                logging::warn("子类化回调重入：外层状态借用尚未释放，消息交回 DefSubclassProc");
            }
            None
        }
    }
}

fn handle_focus_lost(cell: &StateCell<PaletteState>, target_hwnd: isize) {
    let Some((visible, shown_at, palette_hwnd)) =
        try_with_state(cell, |state| (state.visible, state.shown_at, state.hwnd))
    else {
        return;
    };
    if !visible {
        return;
    }
    if shown_at.is_some_and(|at| at.elapsed() < Duration::from_millis(SHOW_FOCUS_GRACE_MS)) {
        return;
    }
    let facts = collect_focus_facts(palette_hwnd, target_hwnd);
    match decide_focus_lost(&facts) {
        FocusDecision::Ignore => {}
        FocusDecision::Hide => hide_cell(cell),
        FocusDecision::Recheck => {
            // SAFETY: `palette_hwnd` 是本线程面板窗口，定时器消息发往该窗口。
            let id = unsafe {
                SetTimer(
                    Some(msg::hwnd(palette_hwnd)),
                    TIMER_FOCUS_RECHECK,
                    FOCUS_RECHECK_DELAY_MS,
                    None,
                )
            };
            if id == 0 {
                logging::warn("设置失焦复核定时器失败");
            }
        }
    }
}

fn handle_focus_recheck(cell: &StateCell<PaletteState>) {
    let Some((visible, palette_hwnd)) = try_with_state(cell, |state| (state.visible, state.hwnd))
    else {
        return;
    };
    if !visible {
        return;
    }
    let foreground = window::foreground_hwnd().unwrap_or(0);
    let facts = FocusFacts {
        target: FocusProbe::default(),
        foreground: probe_window(foreground, palette_hwnd),
    };
    if decide_focus_recheck(&facts) == FocusDecision::Hide {
        hide_cell(cell);
    }
}

fn edit_text(edit_hwnd: isize) -> String {
    if edit_hwnd == 0 {
        return String::new();
    }
    let hwnd = msg::hwnd(edit_hwnd);
    // SAFETY: 查询本线程输入框文本长度，不修改窗口。
    let length = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
    let mut buffer = vec![0u16; length + 1];
    // SAFETY: `buffer` 长度足够容纳文本与 NUL；读取不超过缓冲区长度。
    let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) }.max(0) as usize;
    String::from_utf16_lossy(&buffer[..copied.min(buffer.len())])
}

fn handle_query_change(cell: &StateCell<PaletteState>) {
    let (suppress, edit_hwnd) = cell.with(|state| (state.suppress_edit_change, state.edit_hwnd));
    if suppress {
        return;
    }
    let query = edit_text(edit_hwnd);
    let windows = window::collect_windows(&[std::process::id()]);
    let submit = cell.with(|state| {
        state.model.set_files(None);
        state.model.notice = None;
        state.model.file_backend = None;
        state.model.status = STATUS_HINT.to_string();
        state.model.set_query(&query, &windows);
        state.hovered = None;

        state.seq = state.seq.wrapping_add(1);
        if state.visible && !query.trim().is_empty() {
            state.model.file_pending = true;
            Some((
                state.worker.clone(),
                state.seq,
                query.clone(),
                state.config.file_search.mode.clone(),
                state.config.file_search.max_results,
            ))
        } else {
            state.model.file_pending = false;
            None
        }
    });
    if let Some((worker, seq, query, mode, max_results)) = submit {
        worker.submit(seq, &query, &mode, max_results);
    }
    reveal_and_layout(cell);
}

fn set_focus_edit(cell: &StateCell<PaletteState>) {
    let edit_hwnd = cell.with(|state| state.edit_hwnd);
    if edit_hwnd == 0 {
        return;
    }
    // SAFETY: 输入框是本线程面板的子窗口，句柄在窗口存活期间有效。
    if let Err(err) = unsafe { SetFocus(Some(msg::hwnd(edit_hwnd))) } {
        logging::warn(&format!("聚焦输入框失败：{err}"));
    }
}

/// 执行当前选中条目：窗口切换到前台，文件按 `ctrl` 打开或定位。
fn enter_cell(cell: &StateCell<PaletteState>, ctrl: bool) {
    let Some(entry) = cell.with(|state| state.model.current().cloned()) else {
        return;
    };
    activate_entry(cell, &entry, ctrl);
}

fn activate_entry(cell: &StateCell<PaletteState>, entry: &Entry, ctrl: bool) {
    match entry {
        Entry::Window { item, .. } => {
            if window::force_foreground(item.hwnd) {
                hide_cell(cell);
                if let Err(err) = crate::recency::record_use(&item.exe_name) {
                    logging::warn(&format!("记录应用使用失败：{err}"));
                }
            } else {
                logging::warn(&format!(
                    "无法切换到窗口：{} (hwnd={})",
                    item.title, item.hwnd
                ));
                cell.with(|state| {
                    state.model.status = format!("{}：{}", NOTICE_SWITCH_FAILED, item.title);
                });
                invalidate_cell(cell);
            }
        }
        Entry::File { scored } => {
            let result = if ctrl {
                launcher::locate_file(&scored.hit)
            } else {
                launcher::open_file(&scored.hit)
            };
            match result {
                Ok(()) => hide_cell(cell),
                Err(message) => {
                    logging::error(&message);
                    cell.with(|state| state.model.notice = Some(message));
                    invalidate_cell(cell);
                }
            }
        }
    }
}

/// 右键菜单项的动作文案。
fn menu_label(action: MenuAction) -> &'static str {
    match action {
        MenuAction::SwitchWindow => "切换到该窗口",
        MenuAction::MinimizeWindow => "最小化",
        MenuAction::CopyPath => "复制路径",
        MenuAction::OpenFile => "打开",
        MenuAction::LocateFile => "在资源管理器中定位",
    }
}

/// 由条目生成右键菜单项：窗口项与文件项各 3 项，顺序固定，不提供「关闭窗口」。
#[doc(hidden)]
pub fn row_menu_items(entry: &Entry) -> Vec<(MenuAction, &'static str)> {
    let actions: &[MenuAction] = match entry {
        Entry::Window { .. } => &WINDOW_MENU_ACTIONS,
        Entry::File { .. } => &FILE_MENU_ACTIONS,
    };
    actions
        .iter()
        .map(|action| (*action, menu_label(*action)))
        .collect()
}

/// 条目对应的完整路径：窗口为可执行文件路径，文件为父目录拼接文件名。
fn entry_path(entry: &Entry) -> String {
    match entry {
        Entry::Window { item, .. } => item.exe_path.clone(),
        Entry::File { scored } => launcher::full_path(&scored.hit),
    }
}

/// 把文本写入 Win32 剪贴板（`CF_UNICODETEXT`）；失败返回中文错误。
pub fn set_clipboard_text(text: &str) -> Result<(), String> {
    let mut wide_text: Vec<u16> = text.encode_utf16().collect();
    wide_text.push(0);
    let bytes = wide_text.len() * size_of::<u16>();
    // SAFETY: 分配可移动全局内存块，字节数按 UTF-16 长度计算且不为 0。
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }
        .map_err(|err| format!("{}：{err}", NOTICE_COPY_FAILED))?;
    // SAFETY: hglobal 由 GlobalAlloc 返回，所有权尚未转交。
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        // SAFETY: 锁定失败时仍拥有内存块，释放它。
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(format!("{}：锁定剪贴板内存失败", NOTICE_COPY_FAILED));
    }
    // SAFETY: ptr 指向 bytes 字节的可写区域，源切片长度与 bytes 一致且不重叠。
    unsafe {
        std::ptr::copy_nonoverlapping(wide_text.as_ptr(), ptr.cast::<u16>(), wide_text.len())
    };
    // SAFETY: 与 GlobalLock 成对解锁。
    let _ = unsafe { GlobalUnlock(hglobal) };

    // SAFETY: 传入空所有者窗口句柄，按线程打开剪贴板。
    if let Err(err) = unsafe { OpenClipboard(None) } {
        // SAFETY: 尚未写入剪贴板，内存块仍归本函数所有。
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(format!("{}：无法打开剪贴板：{err}", NOTICE_COPY_FAILED));
    }
    let written = (|| -> Result<(), String> {
        // SAFETY: 剪贴板已由本线程打开。
        unsafe { EmptyClipboard() }
            .map_err(|err| format!("{}：清空剪贴板失败：{err}", NOTICE_COPY_FAILED))?;
        // SAFETY: 成功时系统接管内存块所有权；失败时所有权仍归本函数。
        unsafe { SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hglobal.0))) }
            .map_err(|err| format!("{}：写入剪贴板失败：{err}", NOTICE_COPY_FAILED))?;
        Ok(())
    })();
    if written.is_err() {
        // SAFETY: 写入失败，内存块仍归本函数所有；成功后不能再释放。
        let _ = unsafe { GlobalFree(Some(hglobal)) };
    }
    // SAFETY: 与 OpenClipboard 成对关闭。
    let _ = unsafe { CloseClipboard() };
    written
}

fn copy_entry_path(cell: &StateCell<PaletteState>, entry: &Entry) {
    let path = entry_path(entry);
    match set_clipboard_text(&path) {
        Ok(()) => {
            cell.with(|state| state.model.notice = Some(format!("已复制路径：{path}")));
            invalidate_cell(cell);
        }
        Err(message) => {
            logging::error(&message);
            cell.with(|state| state.model.notice = Some(message));
            invalidate_cell(cell);
        }
    }
}

fn minimize_entry(cell: &StateCell<PaletteState>, entry: &Entry) {
    let Entry::Window { item, .. } = entry else {
        return;
    };
    if launcher::minimize_window(item.hwnd) {
        hide_cell(cell);
        return;
    }
    logging::warn(&format!(
        "无法最小化窗口：{} (hwnd={})",
        item.title, item.hwnd
    ));
    cell.with(|state| {
        state.model.status = format!("{}：{}", NOTICE_MINIMIZE_FAILED, item.title);
    });
    invalidate_cell(cell);
}

/// 按右键菜单动作处理条目；条目类型与动作不匹配时不动作（防御性）。
fn run_menu_action(cell: &StateCell<PaletteState>, entry: &Entry, action: MenuAction) {
    match (entry, action) {
        (Entry::Window { .. }, MenuAction::SwitchWindow) => activate_entry(cell, entry, false),
        (Entry::Window { .. }, MenuAction::MinimizeWindow) => minimize_entry(cell, entry),
        (Entry::Window { .. } | Entry::File { .. }, MenuAction::CopyPath) => {
            copy_entry_path(cell, entry)
        }
        (Entry::File { .. }, MenuAction::OpenFile) => activate_entry(cell, entry, false),
        (Entry::File { .. }, MenuAction::LocateFile) => activate_entry(cell, entry, true),
        _ => {}
    }
}

/// 构造弹出菜单；项 ID 为下标 + 1，与分析结果按下标取动作对应。
fn build_row_menu(items: &[(MenuAction, &'static str)]) -> Option<OwnedMenu> {
    // SAFETY: CreatePopupMenu 无指针参数，只创建空弹出菜单。
    let raw = unsafe { CreatePopupMenu() }.ok()?;
    let menu = OwnedMenu::new(raw.0 as isize).ok()?;
    let handle = HMENU(menu.raw() as *mut c_void);
    for (index, (_, label)) in items.iter().enumerate() {
        let wide = msg::wide(label);
        // SAFETY: 菜单句柄有效；文案在调用期间以 NUL 结尾存活，ID 从 1 开始。
        if unsafe { AppendMenuW(handle, MF_STRING, index + 1, PCWSTR(wide.as_ptr())) }.is_err() {
            logging::warn("追加右键菜单项失败");
            return None;
        }
    }
    Some(menu)
}

/// 在鼠标位置弹出右键菜单并返回选中的动作。
///
/// 不借用面板状态：`TrackPopupMenu` 的模态循环会重入面板窗口过程，
/// 调用方必须保证调用期间没有未释放的状态借用。
fn pick_row_menu(target_hwnd: isize, items: &[(MenuAction, &'static str)]) -> Option<MenuAction> {
    let menu = build_row_menu(items)?;
    let target = msg::hwnd(target_hwnd);
    let mut point = POINT::default();
    // SAFETY: `point` 是有效可写变量；读取失败时退回 (0, 0)。
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        point = POINT::default();
    }
    // SAFETY: `target` 是本线程面板窗口句柄；置前后菜单才能随点击正常关闭。
    let _ = unsafe { SetForegroundWindow(target) };
    // SAFETY: 菜单由 `OwnedMenu` 持有并存活到调用结束；`target` 是拥有者窗口，
    // 未使用保留区与排除矩形参数。
    let selected = unsafe {
        TrackPopupMenu(
            HMENU(menu.raw() as *mut c_void),
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            None,
            target,
            None,
        )
    }
    .0;
    let _ = msg::post_message(target_hwnd, WM_NULL, 0, 0);
    let index = usize::try_from(selected).ok()?.checked_sub(1)?;
    items.get(index).map(|(action, _)| *action)
}

/// 右键菜单命中结果：面板句柄、被右键的条目、可用的菜单项。
type RowMenuHit = (isize, Entry, Vec<(MenuAction, &'static str)>);

/// 右键命中某一行时选中该行并返回条目与菜单项；不在条目行上时返回 `None` 且不改选中。
fn prepare_row_menu(cell: &StateCell<PaletteState>, x: i32, y: i32) -> Option<RowMenuHit> {
    cell.with(|state| {
        let index = layout::row_at(&state.layout, x, y)?;
        state.model.select_index(index);
        let entry = state.model.entries.get(index).cloned()?;
        let items = row_menu_items(&entry);
        Some((state.hwnd, entry, items))
    })
}

fn handle_query_right_click(cell: &StateCell<PaletteState>, lparam: isize) {
    let (x, y) = mouse_xy(lparam);
    // 短借用：选中被右键的行并取好条目与菜单项。
    let Some((hwnd, entry, items)) = prepare_row_menu(cell, x, y) else {
        return;
    };
    invalidate_hwnd(hwnd);
    // 无借用：TrackPopupMenu 模态循环可重入面板窗口过程。
    let Some(action) = pick_row_menu(hwnd, &items) else {
        return;
    };
    // 短借用：按动作处理条目。
    run_menu_action(cell, &entry, action);
    let visible = cell.with(|state| state.visible);
    if visible {
        set_focus_edit(cell);
    }
}

fn mouse_xy(lparam: isize) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

fn handle_query_mouse_move(cell: &StateCell<PaletteState>, lparam: isize) {
    let (x, y) = mouse_xy(lparam);
    let row = cell.with(|state| layout::row_at(&state.layout, x, y));
    match row {
        Some(index) => {
            let changed = cell.with(|state| {
                state.hovered = Some(index);
                if index != state.model.selected {
                    state.model.select_index(index);
                    true
                } else {
                    false
                }
            });
            if changed {
                // 悬停只移动选中，不滚动列表、不抢焦点，因此不调用 reveal_and_layout。
                invalidate_cell(cell);
            }
        }
        None => {
            // 离开列表区域不改变选中，只记录悬停已离开。
            cell.with(|state| state.hovered = None);
        }
    }
}

fn handle_query_mouse_down(cell: &StateCell<PaletteState>, lparam: isize) {
    let (x, y) = mouse_xy(lparam);
    let index = cell.with(|state| layout::row_at(&state.layout, x, y));
    if let Some(index) = index {
        cell.with(|state| state.model.select_index(index));
        enter_cell(cell, false);
        let visible = cell.with(|state| state.visible);
        if visible {
            set_focus_edit(cell);
        }
    }
}

fn handle_mouse_wheel(cell: &StateCell<PaletteState>, wparam: usize) {
    let delta = ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    if delta == 0 {
        return;
    }
    cell.with(|state| {
        let notches = delta / 120;
        let rows = if notches == 0 {
            1
        } else {
            notches.unsigned_abs() as usize
        };
        let max_first_row = state.layout.max_first_row;
        let current = state.model.first_visible_row.min(max_first_row);
        let next = if delta > 0 {
            current.saturating_sub(rows)
        } else {
            current.saturating_add(rows)
        };
        state.model.first_visible_row = next.min(max_first_row);
    });
    relayout(cell);
    invalidate_cell(cell);
}

fn input_bg_color(brush: isize) -> COLORREF {
    if brush == 0 {
        return COLORREF(0);
    }
    let mut logbrush = LOGBRUSH::default();
    // SAFETY: 画刷句柄来自主题；`logbrush` 是有效的可写输出缓冲区。
    let copied = unsafe {
        GetObjectW(
            HGDIOBJ(brush as *mut c_void),
            size_of::<LOGBRUSH>() as i32,
            Some(&mut logbrush as *mut LOGBRUSH as *mut c_void),
        )
    };
    if copied != 0 {
        logbrush.lbColor
    } else {
        COLORREF(0)
    }
}

fn forward_def_subclass(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> isize {
    // SAFETY: 子类化回调必须把未处理消息交回原窗口过程。
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditKeyAction {
    SelectionChanged,
    Enter(bool),
    Escape,
}

/// 测试辅助：强制组字状态（-1 未设置，0 非组字，1 组字中）。
/// 不放进 `PaletteState`，避免在状态已被借用的重入路径上多计一次重入丢弃。
static IME_COMPOSING_OVERRIDE: AtomicI8 = AtomicI8::new(-1);

/// 输入框当前是否存在未提交的输入法组字串。
///
/// 组字期间 Enter 确认候选、方向键选候选、Esc 取消组字都属于输入法，
/// 不能同时触发面板的跳转、选择或关闭动作。
fn ime_composing(edit_hwnd: HWND) -> bool {
    match IME_COMPOSING_OVERRIDE.load(Ordering::Relaxed) {
        1 => return true,
        0 => return false,
        _ => {}
    }
    // SAFETY: `edit_hwnd` 是本线程输入框句柄；没有输入法上下文时返回空句柄。
    let context = unsafe { ImmGetContext(edit_hwnd) };
    if context.0.is_null() {
        return false;
    }
    // SAFETY: `context` 有效且由 ImmGetContext 返回；传空缓冲区只查询组字串字节数。
    let bytes = unsafe { ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0) };
    // SAFETY: 与成功的 ImmGetContext 成对释放。
    let _ = unsafe { ImmReleaseContext(edit_hwnd, context) };
    bytes > 0
}

/// Alt 当前是否按住（查询当前线程消息队列的按键状态）。
fn alt_down() -> bool {
    // SAFETY: GetKeyState 只查询当前线程消息队列的按键状态。
    (unsafe { GetKeyState(i32::from(VK_MENU.0)) } as u16 & 0x8000) != 0
}

/// Alt+数字直选：Alt 按住 + 主键盘 `0`–`9`，`0` → 第 10 项，`1`–`9` → 第 1–9 项，
/// 不要求查询为空。
///
/// 只响应主键盘数字；Alt 按住时的小键盘数字（`VK_NUMPAD0`–`VK_NUMPAD9`）一律原样
/// 放行，否则用户输入 Windows Alt 码（如 Alt+0169）时第一个小键盘数字就会被吞掉。
///
/// 返回 `true` 表示已命中并打开第 N 项，调用方应吞掉消息；没有对应项、
/// Alt 未按住、不是主键盘数字或输入法正在组字时返回 `false`，消息交回 EDIT。
/// 注意：`WM_SYSKEYDOWN` 的命中由 `try_alt_digit_select` 判定，随后的 `WM_SYSCHAR`
/// 是否吞掉由 `PENDING_ALT_SYSCHAR` 记录（见下），不能凭 `WM_SYSCHAR` 的扩展位推断来源。
fn try_alt_digit_select(cell: &StateCell<PaletteState>, hwnd: HWND, vk: u16) -> bool {
    if !alt_down() || ime_composing(hwnd) || !(0x30..=0x39).contains(&vk) {
        return false;
    }
    let selected = try_with_state(cell, |state| state.model.select_by_digit(vk).is_some());
    if selected == Some(true) {
        ALT_DIGIT_SWALLOWED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        enter_cell(cell, false);
        true
    } else {
        false
    }
}

/// 测试辅助：被面板吞掉的 Alt+数字消息计数（验证小键盘数字等消息未被吞）。
#[doc(hidden)]
pub fn debug_alt_digit_swallowed() -> u64 {
    ALT_DIGIT_SWALLOWED.load(std::sync::atomic::Ordering::Relaxed)
}

static ALT_DIGIT_SWALLOWED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ALT_SYSCHAR_FORWARDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 测试辅助：放行交回 EDIT 的 `WM_SYSCHAR` 计数（验证小键盘 Alt 码的 `WM_SYSCHAR` 确实交给 EDIT）。
#[doc(hidden)]
pub fn debug_alt_syschar_forwarded() -> u64 {
    ALT_SYSCHAR_FORWARDED.load(std::sync::atomic::Ordering::Relaxed)
}

thread_local! {
    /// `WM_SYSKEYDOWN` 命中主键盘 Alt+数字直选时记下该键的字符码，只吞它对应的下一次
    /// `WM_SYSCHAR`。不能凭 `WM_SYSCHAR.lParam` 的扩展位（bit 24）推断来源：微软文档列出的
    /// 扩展键不含小键盘 0–9，真实消息里小键盘数字的 `WM_SYSCHAR` 通常 bit 24 = 0。
    /// 用线程局部状态与 `GetKeyState` 一样按 UI 线程隔离。
    static PENDING_ALT_SYSCHAR: Cell<u32> = const { Cell::new(0) };
}

fn take_pending_alt_syschar() -> u32 {
    PENDING_ALT_SYSCHAR.with(|pending| pending.replace(0))
}

fn set_pending_alt_syschar(code: u32) {
    PENDING_ALT_SYSCHAR.with(|pending| pending.set(code));
}

fn handle_edit_subclass(
    cell: &StateCell<PaletteState>,
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    match msg {
        WM_KEYDOWN => {
            if ime_composing(hwnd) {
                // 组字期间的按键属于输入法，原样交回 EDIT，不触发面板动作。
                return forward_def_subclass(hwnd, msg, wparam, lparam);
            }
            let vk = wparam.0 as u16;
            // Alt+数字通常经 WM_SYSKEYDOWN 到达（见下方分支）；个别环境只发 WM_KEYDOWN，
            // 这里用 GetKeyState(VK_MENU) 复核后再覆盖一次，普通数字键不受影响。
            // 小键盘数字在 Alt 按住时原样放行（留给 Alt 码输入）。
            if try_alt_digit_select(cell, hwnd, vk) {
                // WM_KEYDOWN 不会由 TranslateMessage 产生 WM_SYSCHAR，不留下待吞状态。
                set_pending_alt_syschar(0);
                return 0;
            }
            set_pending_alt_syschar(0);
            let ctrl = if vk == VK_RETURN.0 {
                // SAFETY: GetKeyState 只查询当前线程消息队列的按键状态。
                (unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } as u16 & 0x8000) != 0
            } else {
                false
            };
            let outcome = try_with_state(cell, |state| match vk {
                v if v == VK_UP.0 => {
                    state.model.move_selection(-1);
                    Some(EditKeyAction::SelectionChanged)
                }
                v if v == VK_DOWN.0 => {
                    state.model.move_selection(1);
                    Some(EditKeyAction::SelectionChanged)
                }
                v if v == VK_PRIOR.0 => {
                    state.model.page_up();
                    Some(EditKeyAction::SelectionChanged)
                }
                v if v == VK_NEXT.0 => {
                    state.model.page_down();
                    Some(EditKeyAction::SelectionChanged)
                }
                v if v == VK_HOME.0 => {
                    state.model.home();
                    Some(EditKeyAction::SelectionChanged)
                }
                v if v == VK_END.0 => {
                    state.model.end();
                    Some(EditKeyAction::SelectionChanged)
                }
                v if v == VK_RETURN.0 => Some(EditKeyAction::Enter(ctrl)),
                v if v == VK_ESCAPE.0 => Some(EditKeyAction::Escape),
                _ => None,
            });
            match outcome {
                Some(Some(EditKeyAction::SelectionChanged)) => {
                    reveal_and_layout(cell);
                    0
                }
                Some(Some(EditKeyAction::Enter(ctrl))) => {
                    enter_cell(cell, ctrl);
                    0
                }
                Some(Some(EditKeyAction::Escape)) => {
                    hide_cell(cell);
                    0
                }
                Some(None) | None => forward_def_subclass(hwnd, msg, wparam, lparam),
            }
        }
        WM_SYSKEYDOWN => {
            // Alt 按住时系统向焦点窗口（这里是 EDIT 子类）发 WM_SYSKEYDOWN。
            // 命中主键盘 Alt+数字直选返回 0，不让 EDIT 把它当助记键；未命中（含小键盘数字、
            // Alt 码输入）交回 EDIT。
            let vk = wparam.0 as u16;
            if try_alt_digit_select(cell, hwnd, vk) {
                // 记下命中的主键盘数字，只吞随后的那一个 WM_SYSCHAR。
                set_pending_alt_syschar(u32::from(vk));
                0
            } else {
                // 小键盘数字、Alt 码输入或未命中：清除待吞状态，WM_SYSCHAR 一律放行。
                set_pending_alt_syschar(0);
                forward_def_subclass(hwnd, msg, wparam, lparam)
            }
        }
        WM_SYSCHAR => {
            // TranslateMessage 会在 WM_SYSKEYDOWN 之后生成 WM_SYSCHAR，返回值无法阻止；
            // 只有前面 WM_SYSKEYDOWN 命中主键盘 Alt+数字时记下的那个字符才吞掉（一次），
            // 避免 EDIT 蜂鸣或当成助记键；其余 WM_SYSCHAR（含小键盘 Alt 码输入）一律放行。
            let code = wparam.0 as u32;
            let pending = take_pending_alt_syschar();
            let handled = pending != 0 && pending == code && alt_down() && !ime_composing(hwnd);
            if handled {
                ALT_DIGIT_SWALLOWED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                0
            } else {
                ALT_SYSCHAR_FORWARDED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                forward_def_subclass(hwnd, msg, wparam, lparam)
            }
        }
        WM_CHAR => {
            let code = wparam.0 as u32;
            if matches!(code, 13 | 10 | 27) {
                return 0;
            }
            // 普通数字键一律原样交给 EDIT 作为查询输入（Alt+数字在按键消息里处理）。
            forward_def_subclass(hwnd, msg, wparam, lparam)
        }
        WM_KILLFOCUS => {
            let result = forward_def_subclass(hwnd, msg, wparam, lparam);
            handle_focus_lost(cell, wparam.0 as isize);
            result
        }
        _ => forward_def_subclass(hwnd, msg, wparam, lparam),
    }
}

fn handle_palette_message(
    cell: &StateCell<PaletteState>,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        WM_PAINT => {
            // 借用只包住 Painter::paint；BeginPaint/EndPaint 不产生重入消息（测试验证）。
            cell.with(|state| {
                let PaletteState {
                    hwnd,
                    model,
                    theme,
                    painter,
                    ..
                } = state;
                painter.paint(*hwnd, model, theme);
            });
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            relayout(cell);
            invalidate_cell(cell);
            0
        }
        WM_CTLCOLOREDIT => {
            let (brush, text_color) =
                cell.with(|state| (state.theme.input_bg_brush(), state.theme.input_text_color()));
            let hdc = HDC(wparam as *mut c_void);
            let bg = input_bg_color(brush);
            // SAFETY: hdc 由系统为绘制输入框传入；颜色与画刷来自当前主题。
            let _ = unsafe { SetBkColor(hdc, bg) };
            // SAFETY: 同上，设置输入框文字颜色。
            let _ = unsafe { SetTextColor(hdc, COLORREF(text_color)) };
            brush
        }
        WM_MOUSEWHEEL => {
            handle_mouse_wheel(cell, wparam);
            0
        }
        WM_MOUSEMOVE => {
            handle_query_mouse_move(cell, lparam);
            0
        }
        WM_LBUTTONDOWN => {
            handle_query_mouse_down(cell, lparam);
            0
        }
        WM_RBUTTONUP => {
            handle_query_right_click(cell, lparam);
            0
        }
        WM_ACTIVATE => {
            let active = (wparam & 0xFFFF) as u16;
            if active == WA_INACTIVE as u16 {
                handle_focus_lost(cell, lparam);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_FOCUS_RETRY {
                let hwnd = cell.with(|state| state.hwnd);
                // SAFETY: 定时器属于本线程面板窗口。
                let _ = unsafe { KillTimer(Some(msg::hwnd(hwnd)), TIMER_FOCUS_RETRY) };
                let visible = cell.with(|state| state.visible);
                if visible {
                    ensure_foreground(cell);
                }
            } else if wparam == TIMER_FOCUS_RECHECK {
                let hwnd = cell.with(|state| state.hwnd);
                // SAFETY: 定时器属于本线程面板窗口。
                let _ = unsafe { KillTimer(Some(msg::hwnd(hwnd)), TIMER_FOCUS_RECHECK) };
                handle_focus_recheck(cell);
            }
            0
        }
        WM_CLOSE => {
            hide_cell(cell);
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            let code = ((wparam >> 16) & 0xFFFF) as u32;
            if id == EDIT_ID && code == EN_CHANGE {
                handle_query_change(cell);
                0
            } else {
                let hwnd = cell.with(|state| state.hwnd);
                msg::default_proc(hwnd, msg, wparam, lparam)
            }
        }
        WM_NCDESTROY => {
            let raw = cell.with(|state| state.hwnd);
            drop(msg::take_state::<PaletteState>(raw));
            msg::default_proc(raw, msg, wparam, lparam)
        }
        _ => {
            let hwnd = cell.with(|state| state.hwnd);
            msg::default_proc(hwnd, msg, wparam, lparam)
        }
    }
}

unsafe extern "system" fn palette_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    LRESULT(msg::dispatch::<PaletteState>(
        hwnd.0 as isize,
        msg,
        wparam.0,
        lparam.0,
        handle_palette_message,
    ))
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    refdata: usize,
) -> LRESULT {
    LRESULT(msg::catch_panic(0, || {
        let palette_raw = refdata as isize;
        let Some(cell) = msg::state_cell::<PaletteState>(palette_raw) else {
            // SAFETY: 状态已取走时仍须把子类化消息交回原窗口过程。
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }.0;
        };
        handle_edit_subclass(&cell, hwnd, msg, wparam, lparam)
    }))
}

impl Palette {
    /// 创建隐藏的面板窗口及单行输入框。
    pub fn new(
        owner_hwnd: isize,
        config: &Config,
        worker: Arc<FileSearchWorker>,
    ) -> Result<Palette, String> {
        static CLASS_REGISTRATION: OnceLock<Result<(), String>> = OnceLock::new();

        // SAFETY: `GetModuleHandleW(None)` 查询当前进程模块句柄，不写输出参数。
        let module =
            unsafe { GetModuleHandleW(None) }.map_err(|err| format!("获取模块句柄失败：{err}"))?;
        let instance = HINSTANCE(module.0);
        let registration = CLASS_REGISTRATION.get_or_init(|| register_palette_class(instance));
        if let Err(err) = registration {
            return Err(err.clone());
        }

        let monitor = window::monitor_at_mouse();
        let dpi = effective_dpi(monitor.dpi);
        let theme = theme::theme_for(&config.theme, dpi, config.font_size);
        let mut painter = Painter::new(dpi);
        painter.set_show_process(config.show_process);
        let icons = Arc::new(IconCache::new(dpi));
        painter.set_icons(Arc::clone(&icons));
        let model = PaletteModel {
            status: STATUS_HINT.to_string(),
            ..PaletteModel::default()
        };
        let width = dpi::scale(config.width, dpi).max(1);
        let work_height = monitor.work.height().max(1);
        let height = layout::preferred_height_with_process(
            width,
            &model,
            &theme,
            work_height,
            config.show_process,
        )
        .max(1);
        let rect = panel_rect(monitor.work, dpi, width, height);
        let ex_style = WS_EX_TOOLWINDOW
            | if config.topmost {
                WS_EX_TOPMOST
            } else {
                WINDOW_EX_STYLE(0)
            };
        let owner = if owner_hwnd != 0 {
            Some(msg::hwnd(owner_hwnd))
        } else {
            None
        };
        let class_wide = msg::wide(PALETTE_CLASS);
        let title_wide = msg::wide(PALETTE_TITLE);
        // SAFETY: 类名与标题缓冲区在调用期间存活；窗口样式与位置均已计算。
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                WS_POPUP,
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                owner,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|err| format!("创建面板窗口失败：{err}"))?;
        let raw = hwnd.0 as isize;

        let state = PaletteState {
            hwnd: raw,
            edit_hwnd: 0,
            config: config.clone(),
            worker,
            model,
            theme,
            painter,
            icons,
            layout: Layout::default(),
            dpi,
            visible: false,
            seq: 0,
            focus_retry: FocusRetry::new(),
            shown_at: None,
            suppress_edit_change: false,
            topmost: config.topmost,
            index_activity_hook: None,
            hovered: None,
        };
        msg::install_state(raw, state);
        let Some(cell) = msg::state_cell::<PaletteState>(raw) else {
            // SAFETY: 窗口由本函数刚创建；销毁失败只记录。
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err("安装面板状态失败".to_string());
        };

        // SAFETY: 标控件与父窗口句柄均有效；EDIT 使用系统预注册类名。
        let edit = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("EDIT"),
                windows::core::w!(""),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE((ES_AUTOHSCROLL | ES_LEFT) as u32),
                0,
                0,
                10,
                10,
                Some(hwnd),
                Some(HMENU(EDIT_ID as *mut c_void)),
                Some(instance),
                None,
            )
        };
        let edit = match edit {
            Ok(edit) => edit,
            Err(err) => {
                // SAFETY: 销毁本函数刚创建的面板窗口；WM_NCDESTROY 会取回状态。
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err(format!("创建输入框失败：{err}"));
            }
        };
        let edit_raw = edit.0 as isize;
        cell.with(|state| state.edit_hwnd = edit_raw);

        // SAFETY: 输入框句柄有效；子类化回调通过 refdata 取回面板句柄。
        let subclass_ok =
            unsafe { SetWindowSubclass(edit, Some(edit_subclass_proc), SUBCLASS_ID, raw as usize) };
        if !subclass_ok.as_bool() {
            // SAFETY: 销毁本函数刚创建的面板窗口；WM_NCDESTROY 会取回状态。
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err("子类化输入框失败".to_string());
        }

        apply_edit_font(&cell);
        relayout(&cell);

        Ok(Palette { hwnd: raw })
    }

    /// 显示面板并重置查询与文件结果。
    pub fn show(&mut self, config: &Config) {
        let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) else {
            return;
        };
        let hwnd = self.hwnd;
        let old_topmost = cell.with(|state| state.topmost);
        if old_topmost != config.topmost {
            apply_topmost(hwnd, config.topmost);
        }

        let monitor = window::monitor_at_mouse();
        let dpi = effective_dpi(monitor.dpi);
        let need_theme = cell.with(|state| dpi != state.dpi || state.theme.name() != config.theme);
        cell.with(|state| {
            state.config = config.clone();
            state.topmost = config.topmost;
        });
        if need_theme {
            install_theme(
                &cell,
                dpi,
                &config.theme,
                config.font_size,
                config.show_process,
            );
        } else {
            cell.with(|state| state.painter.set_show_process(config.show_process));
        }

        let edit_hwnd = cell.with(|state| state.edit_hwnd);
        cell.with(|state| state.suppress_edit_change = true);
        if edit_hwnd != 0 {
            // SAFETY: 输入框是本面板子窗口；清空文本会同步触发 EN_CHANGE，由 suppress 抑制。
            let _ = unsafe { SetWindowTextW(msg::hwnd(edit_hwnd), windows::core::w!("")) };
        }
        cell.with(|state| state.suppress_edit_change = false);

        let windows = window::collect_windows(&[std::process::id()]);
        let rect = cell.with(|state| {
            state.model.set_query("", &windows);
            state.model.set_files(None);
            state.model.selected = 0;
            state.model.first_visible_row = 0;
            state.model.status = STATUS_HINT.to_string();
            state.model.notice = None;
            state.model.file_pending = false;
            state.model.file_backend = None;
            state.hovered = None;
            state.seq = state.seq.wrapping_add(1);

            let width = dpi::scale(config.width, dpi).max(1);
            let work_height = monitor.work.height().max(1);
            let height = layout::preferred_height_with_process(
                width,
                &state.model,
                &state.theme,
                work_height,
                state.config.show_process,
            )
            .max(1);
            panel_rect(monitor.work, dpi, width, height)
        });
        // SAFETY: 只移动并缩放本面板窗口，不改变 Z 序、不激活。
        if let Err(err) = unsafe {
            SetWindowPos(
                msg::hwnd(hwnd),
                None,
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        } {
            logging::warn(&format!("调整面板位置失败：{err}"));
        }

        cell.with(|state| {
            state.visible = true;
            state.shown_at = Some(Instant::now());
            state.focus_retry.reset();
        });
        // SAFETY: 显示本面板窗口；不销毁窗口。
        let _ = unsafe { ShowWindow(msg::hwnd(hwnd), SW_SHOW) };
        prewarm_icons(&cell);
        set_focus_edit(&cell);
        ensure_foreground(&cell);
    }

    /// 隐藏面板。
    pub fn hide(&mut self) {
        if let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) {
            hide_cell(&cell);
        }
    }

    /// 可见则隐藏，否则显示。
    pub fn toggle(&mut self, config: &Config) {
        if self.is_visible() {
            self.hide();
        } else {
            self.show(config);
        }
    }

    /// 面板当前是否可见。
    pub fn is_visible(&self) -> bool {
        if self.hwnd == 0 {
            return false;
        }
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.visible))
            .unwrap_or(false)
    }

    /// 应用新配置：替换配置与文件搜索 worker，重建主题并失效在途结果。
    pub fn apply_settings(&mut self, config: &Config, worker: Arc<FileSearchWorker>) {
        let dpi = effective_dpi(window::monitor_at_mouse().dpi);
        self.apply_settings_at_dpi(config, worker, dpi);
    }

    /// 测试辅助：在指定 DPI 下应用新配置。
    #[doc(hidden)]
    pub fn apply_settings_at_dpi(
        &mut self,
        config: &Config,
        worker: Arc<FileSearchWorker>,
        dpi: u32,
    ) {
        let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) else {
            return;
        };
        let dpi = effective_dpi(dpi);
        let old_topmost = cell.with(|state| state.topmost);
        if old_topmost != config.topmost {
            apply_topmost(self.hwnd, config.topmost);
        }
        install_theme(
            &cell,
            dpi,
            &config.theme,
            config.font_size,
            config.show_process,
        );
        let (visible, query, old_worker) = cell.with(|state| {
            state.config = config.clone();
            let old_worker = std::mem::replace(&mut state.worker, worker);
            state.topmost = config.topmost;
            state.seq = state.seq.wrapping_add(1);
            state.model.file_pending = false;
            if state.visible {
                let query = state.model.query.clone();
                state.model.set_files(None);
                state.model.notice = None;
                state.model.file_backend = None;
                state.model.status = STATUS_HINT.to_string();
                (true, query, old_worker)
            } else {
                (false, String::new(), old_worker)
            }
        });
        drop(old_worker);
        if visible {
            let windows = window::collect_windows(&[std::process::id()]);
            let submit = cell.with(|state| {
                state.model.set_query(&query, &windows);
                state.seq = state.seq.wrapping_add(1);
                if !query.trim().is_empty() {
                    state.model.file_pending = true;
                    Some((
                        state.worker.clone(),
                        state.seq,
                        query.clone(),
                        state.config.file_search.mode.clone(),
                        state.config.file_search.max_results,
                    ))
                } else {
                    None
                }
            });
            if let Some((worker, seq, query, mode, max_results)) = submit {
                worker.submit(seq, &query, &mode, max_results);
            }
            reveal_and_layout(&cell);
        } else {
            prewarm_icons(&cell);
            invalidate_cell(&cell);
        }
    }

    /// 接收文件搜索结果；序号过期的结果直接丢弃。
    pub fn set_index_activity_hook(&mut self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) {
            cell.with(|state| state.index_activity_hook = hook);
        }
    }

    pub fn on_file_results(&mut self, results: FileResults) {
        let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) else {
            return;
        };
        let matches = cell.with(|state| results.seq == state.seq);
        if !matches {
            return;
        }
        let FileResults {
            seq: _,
            hits,
            backend,
            status,
        } = results;
        let builtin = backend == Some(Backend::Builtin);
        cell.with(|state| {
            state.model.set_files(Some(hits));
            state.model.file_pending = false;
            state.model.file_backend = backend;
            state.model.status = status;
        });
        reveal_and_layout(&cell);
        if builtin {
            let hook = cell
                .try_with(|state| state.index_activity_hook.clone())
                .flatten();
            if let Some(hook) = hook {
                hook();
            }
        }
    }

    /// 销毁窗口并释放状态。
    pub fn destroy(self) {
        if self.hwnd == 0 {
            return;
        }
        // SAFETY: 只销毁本对象创建的面板窗口；WM_NCDESTROY 取回并释放状态。
        if let Err(err) = unsafe { DestroyWindow(msg::hwnd(self.hwnd)) } {
            logging::warn(&format!("销毁面板窗口失败：{err}"));
        }
    }

    /// 测试辅助：面板窗口句柄。
    #[doc(hidden)]
    pub fn debug_hwnd(&self) -> isize {
        self.hwnd
    }

    /// 测试辅助：输入框窗口句柄。
    #[doc(hidden)]
    pub fn debug_edit_hwnd(&self) -> isize {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.edit_hwnd))
            .unwrap_or(0)
    }

    /// 测试辅助：当前模型查询文本。
    #[doc(hidden)]
    pub fn debug_query(&self) -> String {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.model.query.clone()))
            .unwrap_or_default()
    }

    /// 测试辅助：编辑框改变抑制标志。
    #[doc(hidden)]
    pub fn debug_suppress_edit_change(&self) -> bool {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.suppress_edit_change))
            .unwrap_or(false)
    }

    /// 测试辅助：状态单元丢弃的重入消息计数。
    #[doc(hidden)]
    pub fn debug_dropped_messages(&self) -> u64 {
        msg::state_cell::<PaletteState>(self.hwnd)
            .map(|cell| cell.dropped_messages())
            .unwrap_or(0)
    }

    /// 测试辅助：当前主题的输入框字体句柄。
    #[doc(hidden)]
    pub fn debug_theme_input_font(&self) -> isize {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.theme.input_font()))
            .unwrap_or(0)
    }

    /// 测试辅助：当前主题名称。
    #[doc(hidden)]
    pub fn debug_theme_name(&self) -> String {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.theme.name().to_string()))
            .unwrap_or_default()
    }

    /// 测试辅助：在外层状态借用未释放时执行回调，用于验证重入回落路径。
    #[doc(hidden)]
    pub fn debug_with_state_borrow(&self, f: impl FnOnce()) {
        if let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) {
            cell.with(|_| f());
        }
    }

    /// 测试辅助：直接替换条目并重排（查询置空，选中与滚动归零）。
    #[doc(hidden)]
    pub fn debug_set_entries(&self, entries: Vec<Entry>) {
        if let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) {
            cell.with(|state| {
                state.model.query.clear();
                state.model.entries = entries;
                state.model.selected = 0;
                state.model.first_visible_row = 0;
                state.hovered = None;
            });
            // 隐藏窗口不随条目数自适应高度；测试里把窗口高度调整到内容所需高度，
            // 让全部条目行进入可见布局，同时保持窗口隐藏。
            let (hwnd, width, height) = cell.with(|state| {
                let (width, _) = client_size(state.hwnd);
                let height = layout::preferred_height_with_process(
                    width,
                    &state.model,
                    &state.theme,
                    i32::MAX / 4,
                    state.config.show_process,
                )
                .max(1);
                (state.hwnd, width, height)
            });
            // SAFETY: `hwnd` 是本线程隐藏的面板窗口；仅调整尺寸，不移动、不激活、不显示。
            let _ = unsafe {
                SetWindowPos(
                    msg::hwnd(hwnd),
                    None,
                    0,
                    0,
                    width,
                    height,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            relayout(&cell);
            prewarm_icons(&cell);
        }
    }

    /// 测试辅助：设置查询文本但不触发刷新，也不改变当前条目（用于带查询的操作用例）。
    #[doc(hidden)]
    pub fn debug_set_query(&self, query: &str) {
        if let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) {
            let edit_hwnd = cell.with(|state| {
                state.suppress_edit_change = true;
                state.model.query = query.to_string();
                state.edit_hwnd
            });
            let wide: Vec<u16> = query.encode_utf16().chain(Some(0)).collect();
            // SAFETY: `wide` 以 NUL 结尾；由此触发的 EN_CHANGE 被 suppress_edit_change 忽略。
            let _ = unsafe { SetWindowTextW(msg::hwnd(edit_hwnd), PCWSTR(wide.as_ptr())) };
            cell.with(|state| state.suppress_edit_change = false);
        }
    }

    /// 测试辅助：列表区域顶边的客户区 y 坐标。
    #[doc(hidden)]
    pub fn debug_list_top(&self) -> i32 {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.layout.list.top))
            .unwrap_or(0)
    }

    /// 测试辅助：条目行中心点的客户区坐标。
    #[doc(hidden)]
    pub fn debug_row_center(&self, index: usize) -> Option<(i32, i32)> {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| {
                cell.try_with(|state| {
                    state.layout.rows.iter().find_map(|row| match row.kind {
                        layout::RowKind::Entry { index: i } if i == index => Some((
                            row.rect.left + row.rect.width() / 2,
                            row.rect.top + row.rect.height() / 2,
                        )),
                        _ => None,
                    })
                })
            })
            .flatten()
    }

    /// 测试辅助：条目行的客户区矩形。
    #[doc(hidden)]
    pub fn debug_row_rect(&self, index: usize) -> Option<Rect> {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| layout::row_rect(&state.layout, index)))
            .flatten()
    }

    /// 测试辅助：当前选中下标。
    #[doc(hidden)]
    pub fn debug_selected(&self) -> usize {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.model.selected))
            .unwrap_or(0)
    }

    /// 测试辅助：当前列表首行下标。
    #[doc(hidden)]
    pub fn debug_first_visible_row(&self) -> usize {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.model.first_visible_row))
            .unwrap_or(0)
    }

    /// 测试辅助：当前悬停的条目下标。
    #[doc(hidden)]
    pub fn debug_hovered(&self) -> Option<usize> {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.hovered))
            .flatten()
    }

    /// 测试辅助：按客户区坐标执行右键命中（选中该行并返回菜单项，不弹菜单）。
    #[doc(hidden)]
    pub fn debug_prepare_row_menu(
        &self,
        x: i32,
        y: i32,
    ) -> Option<Vec<(MenuAction, &'static str)>> {
        let cell = msg::state_cell::<PaletteState>(self.hwnd)?;
        let result = prepare_row_menu(&cell, x, y);
        if let Some((hwnd, _, _)) = &result {
            invalidate_hwnd(*hwnd);
        }
        result.map(|(_, _, items)| items)
    }

    /// 测试辅助：对当前选中条目执行右键菜单动作，返回执行后的提示文本。
    #[doc(hidden)]
    pub fn debug_apply_menu_action(&self, action: MenuAction) -> Option<String> {
        let cell = msg::state_cell::<PaletteState>(self.hwnd)?;
        let entry = cell.try_with(|state| state.model.current().cloned())??;
        run_menu_action(&cell, &entry, action);
        cell.try_with(|state| state.model.notice.clone()).flatten()
    }

    /// 测试辅助：当前状态栏文本。
    #[doc(hidden)]
    pub fn debug_status(&self) -> String {
        msg::state_cell::<PaletteState>(self.hwnd)
            .and_then(|cell| cell.try_with(|state| state.model.status.clone()))
            .unwrap_or_default()
    }

    /// 测试辅助：输入框当前是否处于输入法组字状态。
    #[doc(hidden)]
    pub fn debug_ime_composing(&self) -> bool {
        let Some(cell) = msg::state_cell::<PaletteState>(self.hwnd) else {
            return false;
        };
        let edit_hwnd = cell.try_with(|state| state.edit_hwnd).unwrap_or(0);
        edit_hwnd != 0 && ime_composing(msg::hwnd(edit_hwnd))
    }

    /// 测试辅助：强制指定组字状态（`None` 恢复按真实输入法上下文判断）。
    #[doc(hidden)]
    pub fn debug_set_ime_composing(&self, composing: Option<bool>) {
        let value = match composing {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        };
        IME_COMPOSING_OVERRIDE.store(value, Ordering::Relaxed);
    }

    /// 测试辅助：当前面板是否可见。
    #[doc(hidden)]
    pub fn debug_visible(&self) -> bool {
        self.is_visible()
    }
}
