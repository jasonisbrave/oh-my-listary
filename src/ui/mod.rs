//! 面板顶层窗口、输入框与消息循环（PALETTE lane 实现）。

use std::cell::Cell;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetObjectW, HDC, HGDIOBJ, InvalidateRect, LOGBRUSH, SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_UP,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL, ES_LEFT, GetClassNameW,
    GetClientRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HMENU,
    HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IsChild, KillTimer, LoadCursorW, MoveWindow, SW_HIDE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetTimer,
    SetWindowPos, SetWindowTextW, ShowWindow, WA_INACTIVE, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_ACTIVATE, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_ERASEBKGND, WM_KEYDOWN,
    WM_KILLFOCUS, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_SETFONT,
    WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};
use windows::core::PCWSTR;

use crate::config::{self, Config};
use crate::filesearch::{Backend, FileResults, FileSearchWorker};
use crate::launcher;
use crate::logging;
use crate::win::geom::Rect;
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
const STATUS_HINT: &str = "输入筛选  |  ↑↓ 选择  |  Enter 跳转  |  Ctrl+Enter 定位  |  Esc 关闭";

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
    layout: Layout,
    dpi: u32,
    visible: bool,
    seq: u64,
    focus_retry: FocusRetry,
    shown_at: Option<Instant>,
    suppress_edit_change: bool,
    topmost: bool,
    index_activity_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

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
        let mut layout = layout::layout(width, height, &state.model, &state.theme);
        if state.model.first_visible_row > layout.max_first_row {
            state.model.first_visible_row = layout.max_first_row;
            layout = layout::layout(width, height, &state.model, &state.theme);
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
        let desired = layout::first_row_to_show(&state.model, &state.theme, list_height);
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
    invalidate_cell(cell);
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

fn enter_cell(cell: &StateCell<PaletteState>, ctrl: bool) {
    let Some(entry) = cell.with(|state| state.model.current().cloned()) else {
        return;
    };
    match entry {
        Entry::Window { item, .. } => {
            if window::force_foreground(item.hwnd) {
                hide_cell(cell);
                let key = format!("{}|{}", item.exe_name, item.title);
                if let Err(err) = config::record_use(&key) {
                    logging::warn(&format!("记录窗口使用失败：{err}"));
                }
            } else {
                logging::warn(&format!(
                    "无法切换到窗口：{} (hwnd={})",
                    item.title, item.hwnd
                ));
                cell.with(|state| {
                    state.model.status = format!("无法切换到窗口：{}", item.title);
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

fn mouse_xy(lparam: isize) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

fn handle_query_mouse_move(cell: &StateCell<PaletteState>, lparam: isize) {
    let (x, y) = mouse_xy(lparam);
    let changed = cell.with(|state| {
        if let Some(index) = layout::row_at(&state.layout, x, y)
            && index != state.model.selected
        {
            state.model.select_index(index);
            true
        } else {
            false
        }
    });
    if changed {
        reveal_and_layout(cell);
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

fn handle_edit_subclass(
    cell: &StateCell<PaletteState>,
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    match msg {
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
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
        WM_CHAR => {
            let outcome = try_with_state(cell, |_| matches!(wparam.0 as u32, 13 | 10 | 27));
            match outcome {
                Some(true) => 0,
                Some(false) | None => forward_def_subclass(hwnd, msg, wparam, lparam),
            }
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
        let model = PaletteModel {
            status: STATUS_HINT.to_string(),
            ..PaletteModel::default()
        };
        let width = dpi::scale(config.width, dpi).max(1);
        let work_height = monitor.work.height().max(1);
        let height = layout::preferred_height(width, &model, &theme, work_height).max(1);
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
            layout: Layout::default(),
            dpi,
            visible: false,
            seq: 0,
            focus_retry: FocusRetry::new(),
            shown_at: None,
            suppress_edit_change: false,
            topmost: config.topmost,
            index_activity_hook: None,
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
            state.seq = state.seq.wrapping_add(1);

            let width = dpi::scale(config.width, dpi).max(1);
            let work_height = monitor.work.height().max(1);
            let height =
                layout::preferred_height(width, &state.model, &state.theme, work_height).max(1);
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
}
