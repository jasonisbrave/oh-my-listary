//! 面板顶层窗口、输入框与消息循环（PALETTE lane 实现）。

use std::mem::size_of;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetObjectW, HDC, HGDIOBJ, InvalidateRect, LOGBRUSH, SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_UP,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL, ES_LEFT, GetClientRect,
    GetWindowTextLengthW, GetWindowTextW, HMENU, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IsChild,
    KillTimer, LoadCursorW, MoveWindow, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow, WA_INACTIVE,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT,
    WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCDESTROY, WM_PAINT, WM_SETFONT, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::PCWSTR;

use crate::config::{self, Config};
use crate::filesearch::{FileResults, FileSearchWorker};
use crate::launcher;
use crate::logging;
use crate::win::geom::Rect;
use crate::win::{dpi, msg, window};

use self::layout::Layout;
use self::model::{Entry, PaletteModel};
use self::paint::Painter;
use self::theme::Theme;

pub mod layout;
pub mod model;
pub mod paint;
pub mod theme;

const PALETTE_CLASS: &str = "omlPaletteWindow";
const PALETTE_TITLE: &str = "oh-my-listary";
const EDIT_ID: usize = 1001;
const SUBCLASS_ID: usize = 1;
const TIMER_FOCUS_RETRY: usize = 1;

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
}

/// 面板窗口句柄包装。
#[derive(Debug)]
pub struct Palette {
    hwnd: isize,
}

fn effective_dpi(dpi: u32) -> u32 {
    if dpi == 0 { 96 } else { dpi }
}

fn state_mut(raw: isize) -> Option<&'static mut PaletteState> {
    if raw == 0 {
        return None;
    }
    let ptr = msg::state_ptr::<PaletteState>(raw);
    if ptr.is_null() {
        None
    } else {
        // SAFETY: 指针来自 set_state，在 WM_NCDESTROY 释放前始终有效。
        Some(unsafe { &mut *ptr })
    }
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
    if unsafe { GetClientRect(msg::hwnd(hwnd), &mut rect) }.is_err() {
        return (0, 0);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

fn invalidate(state: &PaletteState) {
    let _ = unsafe { InvalidateRect(Some(msg::hwnd(state.hwnd)), None, false) };
}

fn apply_edit_font(state: &PaletteState) {
    if state.edit_hwnd == 0 {
        return;
    }
    let font = state.theme.input_font();
    let _ = unsafe {
        SendMessageW(
            msg::hwnd(state.edit_hwnd),
            WM_SETFONT,
            Some(WPARAM(font as usize)),
            Some(LPARAM(1)),
        )
    };
}

fn apply_topmost(hwnd: isize, topmost: bool) {
    let insert_after = Some(if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    });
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

fn relayout(state: &mut PaletteState) {
    let (width, height) = client_size(state.hwnd);
    let mut layout = layout::layout(width, height, &state.model, &state.theme);
    if state.model.first_visible_row > layout.max_first_row {
        state.model.first_visible_row = layout.max_first_row;
        layout = layout::layout(width, height, &state.model, &state.theme);
    }
    state.layout = layout;
    if state.edit_hwnd != 0 {
        let input = state.layout.input;
        if input.width() > 0 && input.height() > 0 {
            let _ = unsafe {
                MoveWindow(
                    msg::hwnd(state.edit_hwnd),
                    input.left,
                    input.top,
                    input.width(),
                    input.height(),
                    true,
                )
            };
        }
    }
}

/// 选择变化后重排、重算滚动位置并重绘。
fn reveal_and_layout(state: &mut PaletteState) {
    relayout(state);
    let list_height = state.layout.list.height();
    let desired = layout::first_row_to_show(&state.model, &state.theme, list_height);
    if desired != state.model.first_visible_row {
        state.model.first_visible_row = desired;
        relayout(state);
    }
    invalidate(state);
}

fn ensure_foreground(state: &mut PaletteState) {
    let visible = state.visible;
    let hwnd = state.hwnd;
    match state
        .focus_retry
        .action(visible, || window::activate_window(hwnd))
    {
        FocusAction::None => {}
        FocusAction::Retry(delay) => {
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

fn hide_state(state: &mut PaletteState) {
    state.visible = false;
    state.shown_at = None;
    state.seq = state.seq.wrapping_add(1);
    state.model.file_pending = false;
    state.focus_retry.reset();
    let _ = unsafe { KillTimer(Some(msg::hwnd(state.hwnd)), TIMER_FOCUS_RETRY) };
    let _ = unsafe { ShowWindow(msg::hwnd(state.hwnd), SW_HIDE) };
}

fn focus_lost(state: &mut PaletteState, target_hwnd: isize) {
    if !state.visible {
        return;
    }
    if state
        .shown_at
        .is_some_and(|shown_at| shown_at.elapsed() < Duration::from_millis(300))
    {
        return;
    }
    let target = msg::hwnd(target_hwnd);
    let is_own =
        target_hwnd == state.hwnd || unsafe { IsChild(msg::hwnd(state.hwnd), target) }.as_bool();
    if is_own {
        return;
    }
    hide_state(state);
}

fn edit_text(edit_hwnd: isize) -> String {
    if edit_hwnd == 0 {
        return String::new();
    }
    let hwnd = msg::hwnd(edit_hwnd);
    let length = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
    let mut buffer = vec![0u16; length + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) }.max(0) as usize;
    String::from_utf16_lossy(&buffer[..copied.min(buffer.len())])
}

fn handle_query_change(state: &mut PaletteState) {
    if state.suppress_edit_change {
        return;
    }
    let query = edit_text(state.edit_hwnd);
    state.model.set_files(None);
    state.model.notice = None;
    state.model.file_backend = None;
    state.model.status = STATUS_HINT.to_string();

    let windows = window::collect_windows(&[std::process::id()]);
    state.model.set_query(&query, &windows);

    state.seq = state.seq.wrapping_add(1);
    if state.visible && !query.trim().is_empty() {
        state.model.file_pending = true;
        state.worker.submit(
            state.seq,
            &query,
            &state.config.file_search.mode,
            state.config.file_search.max_results,
        );
    } else {
        state.model.file_pending = false;
    }
    reveal_and_layout(state);
}

fn set_focus_edit(state: &PaletteState) {
    if state.edit_hwnd == 0 {
        return;
    }
    if let Err(err) = unsafe { SetFocus(Some(msg::hwnd(state.edit_hwnd))) } {
        logging::warn(&format!("聚焦输入框失败：{err}"));
    }
}

fn on_enter(state: &mut PaletteState, ctrl: bool) {
    let Some(entry) = state.model.current().cloned() else {
        return;
    };
    match entry {
        Entry::Window { item, .. } => {
            if window::force_foreground(item.hwnd) {
                hide_state(state);
                let key = format!("{}|{}", item.exe_name, item.title);
                if let Err(err) = config::record_use(&key) {
                    logging::warn(&format!("记录窗口使用失败：{err}"));
                }
            } else {
                logging::warn(&format!(
                    "无法切换到窗口：{} (hwnd={})",
                    item.title, item.hwnd
                ));
                state.model.status = format!("无法切换到窗口：{}", item.title);
                invalidate(state);
            }
        }
        Entry::File { scored } => {
            let result = if ctrl {
                launcher::locate_file(&scored.hit)
            } else {
                launcher::open_file(&scored.hit)
            };
            match result {
                Ok(()) => hide_state(state),
                Err(message) => {
                    logging::error(&message);
                    state.model.notice = Some(message);
                    invalidate(state);
                }
            }
        }
    }
}

fn handle_query_mouse_move(state: &mut PaletteState, lparam: isize) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    if let Some(index) = layout::row_at(&state.layout, x, y)
        && index != state.model.selected
    {
        state.model.select_index(index);
        reveal_and_layout(state);
    }
}

fn handle_query_mouse_down(state: &mut PaletteState, lparam: isize) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    if let Some(index) = layout::row_at(&state.layout, x, y) {
        state.model.select_index(index);
        on_enter(state, false);
        if state.visible {
            set_focus_edit(state);
        }
    }
}

fn handle_mouse_wheel(state: &mut PaletteState, wparam: usize) {
    let delta = ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    if delta == 0 {
        return;
    }
    let rows = {
        let notches = delta / 120;
        if notches == 0 {
            1
        } else {
            notches.unsigned_abs() as usize
        }
    };
    let max_first_row = state.layout.max_first_row;
    let current = state.model.first_visible_row.min(max_first_row);
    let next = if delta > 0 {
        current.saturating_sub(rows)
    } else {
        current.saturating_add(rows)
    };
    state.model.first_visible_row = next.min(max_first_row);
    relayout(state);
    invalidate(state);
}

fn input_bg_color(brush: isize) -> COLORREF {
    if brush == 0 {
        return COLORREF(0);
    }
    let mut logbrush = LOGBRUSH::default();
    let copied = unsafe {
        GetObjectW(
            HGDIOBJ(brush as *mut core::ffi::c_void),
            size_of::<LOGBRUSH>() as i32,
            Some(&mut logbrush as *mut LOGBRUSH as *mut core::ffi::c_void),
        )
    };
    if copied != 0 {
        logbrush.lbColor
    } else {
        COLORREF(0)
    }
}

fn handle_palette_message(
    state: &mut PaletteState,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        WM_PAINT => {
            state.painter.paint(state.hwnd, &state.model, &state.theme);
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            relayout(state);
            invalidate(state);
            0
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam as *mut core::ffi::c_void);
            let brush = state.theme.input_bg_brush();
            let bg = input_bg_color(brush);
            let _ = unsafe { SetBkColor(hdc, bg) };
            let _ = unsafe { SetTextColor(hdc, COLORREF(state.theme.input_text_color())) };
            brush
        }
        WM_MOUSEWHEEL => {
            handle_mouse_wheel(state, wparam);
            0
        }
        WM_MOUSEMOVE => {
            handle_query_mouse_move(state, lparam);
            0
        }
        WM_LBUTTONDOWN => {
            handle_query_mouse_down(state, lparam);
            0
        }
        WM_ACTIVATE => {
            let active = (wparam & 0xFFFF) as u16;
            if active == WA_INACTIVE as u16 {
                focus_lost(state, lparam);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_FOCUS_RETRY {
                let _ = unsafe { KillTimer(Some(msg::hwnd(state.hwnd)), TIMER_FOCUS_RETRY) };
                if state.visible {
                    ensure_foreground(state);
                }
            }
            0
        }
        WM_CLOSE => {
            hide_state(state);
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            let code = ((wparam >> 16) & 0xFFFF) as u32;
            if id == EDIT_ID && code == EN_CHANGE {
                handle_query_change(state);
                0
            } else {
                msg::default_proc(state.hwnd, msg, wparam, lparam)
            }
        }
        WM_NCDESTROY => {
            let raw = state.hwnd;
            msg::set_state::<PaletteState>(raw, std::ptr::null_mut());
            let ptr: *mut PaletteState = std::ptr::from_mut(state);
            // SAFETY: `msg::dispatch` 允许 handler 在返回前取走状态；此时 GWLP_USERDATA
            // 已置空，handler 返回后不会再访问该状态。
            unsafe { drop(Box::from_raw(ptr)) };
            msg::default_proc(raw, msg, wparam, lparam)
        }
        _ => msg::default_proc(state.hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn palette_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // TODO(迁移期)：改用 StateCell + msg::dispatch，见 docs/rust-design.md §5。
    LRESULT(msg::dispatch_legacy(
        hwnd.0 as isize,
        msg,
        wparam.0,
        lparam.0,
        |state: &mut PaletteState, msg, wparam, lparam| {
            handle_palette_message(state, msg, wparam, lparam)
        },
    ))
}

fn handle_edit_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    palette_raw: isize,
) -> isize {
    let forward = || {
        // SAFETY: 子类化回调必须把未处理消息交回原窗口过程。
        LRESULT(unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }.0).0
    };

    match msg {
        WM_KEYDOWN => {
            let Some(state) = state_mut(palette_raw) else {
                return forward();
            };
            let vk = wparam.0 as u16;
            if vk == VK_UP.0 {
                state.model.move_selection(-1);
                reveal_and_layout(state);
                return 0;
            }
            if vk == VK_DOWN.0 {
                state.model.move_selection(1);
                reveal_and_layout(state);
                return 0;
            }
            if vk == VK_PRIOR.0 {
                state.model.page_up();
                reveal_and_layout(state);
                return 0;
            }
            if vk == VK_NEXT.0 {
                state.model.page_down();
                reveal_and_layout(state);
                return 0;
            }
            if vk == VK_HOME.0 {
                state.model.home();
                reveal_and_layout(state);
                return 0;
            }
            if vk == VK_END.0 {
                state.model.end();
                reveal_and_layout(state);
                return 0;
            }
            if vk == VK_RETURN.0 {
                let ctrl = (unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } as u16) & 0x8000 != 0;
                on_enter(state, ctrl);
                return 0;
            }
            if vk == VK_ESCAPE.0 {
                hide_state(state);
                return 0;
            }
            forward()
        }
        WM_CHAR => {
            if state_mut(palette_raw).is_some() && matches!(wparam.0 as u32, 13 | 10 | 27) {
                0
            } else {
                forward()
            }
        }
        WM_KILLFOCUS => {
            let result = forward();
            if let Some(state) = state_mut(palette_raw) {
                focus_lost(state, wparam.0 as isize);
            }
            result
        }
        _ => forward(),
    }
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
        handle_edit_subclass(hwnd, msg, wparam, lparam, refdata as isize)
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

        let module =
            unsafe { GetModuleHandleW(None) }.map_err(|err| format!("获取模块句柄失败：{err}"))?;
        let instance = HINSTANCE(module.0);
        let registration = CLASS_REGISTRATION.get_or_init(|| register_palette_class(instance));
        if let Err(err) = registration {
            return Err(err.clone());
        }

        let monitor = window::monitor_at_mouse();
        let dpi = effective_dpi(monitor.dpi);
        let theme = theme::theme_for(&config.theme, dpi);
        let painter = Painter::new(dpi);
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

        let state = Box::new(PaletteState {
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
        });
        let state_ptr = Box::into_raw(state);
        msg::set_state::<PaletteState>(raw, state_ptr);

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
                Some(HMENU(EDIT_ID as *mut core::ffi::c_void)),
                Some(instance),
                None,
            )
        };
        let edit = match edit {
            Ok(edit) => edit,
            Err(err) => {
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err(format!("创建输入框失败：{err}"));
            }
        };
        let edit_raw = edit.0 as isize;

        // SAFETY: 状态指针已保存到 GWLP_USERDATA，直到 WM_NCDESTROY 才释放。
        let state_ref = unsafe { &mut *state_ptr };
        state_ref.edit_hwnd = edit_raw;

        let subclass_ok =
            unsafe { SetWindowSubclass(edit, Some(edit_subclass_proc), SUBCLASS_ID, raw as usize) };
        if !subclass_ok.as_bool() {
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err("子类化输入框失败".to_string());
        }

        apply_edit_font(state_ref);
        relayout(state_ref);

        Ok(Palette { hwnd: raw })
    }

    /// 显示面板并重置查询与文件结果。
    pub fn show(&mut self, config: &Config) {
        let Some(state) = state_mut(self.hwnd) else {
            return;
        };
        state.config = config.clone();
        if state.topmost != config.topmost {
            apply_topmost(state.hwnd, config.topmost);
            state.topmost = config.topmost;
        }

        let monitor = window::monitor_at_mouse();
        let dpi = effective_dpi(monitor.dpi);
        if dpi != state.dpi || state.theme.name() != state.config.theme {
            state.dpi = dpi;
            state.theme = theme::theme_for(&state.config.theme, dpi);
            state.painter = Painter::new(dpi);
            apply_edit_font(state);
        }

        state.suppress_edit_change = true;
        if state.edit_hwnd != 0 {
            let _ = unsafe { SetWindowTextW(msg::hwnd(state.edit_hwnd), windows::core::w!("")) };
        }
        state.suppress_edit_change = false;

        let windows = window::collect_windows(&[std::process::id()]);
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
        let rect = panel_rect(monitor.work, dpi, width, height);
        if let Err(err) = unsafe {
            SetWindowPos(
                msg::hwnd(state.hwnd),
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

        state.visible = true;
        state.shown_at = Some(Instant::now());
        state.focus_retry.reset();
        let _ = unsafe { ShowWindow(msg::hwnd(state.hwnd), SW_SHOW) };
        set_focus_edit(state);
        ensure_foreground(state);
    }

    /// 隐藏面板。
    pub fn hide(&mut self) {
        if let Some(state) = state_mut(self.hwnd) {
            hide_state(state);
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
        let ptr = msg::state_ptr::<PaletteState>(self.hwnd);
        if ptr.is_null() {
            return false;
        }
        // SAFETY: 指针在窗口销毁前指向有效的已绑定状态。
        unsafe { (*ptr).visible }
    }

    /// 应用新配置：替换配置与文件搜索 worker，重建主题并失效在途结果。
    pub fn apply_settings(&mut self, config: &Config, worker: Arc<FileSearchWorker>) {
        let Some(state) = state_mut(self.hwnd) else {
            return;
        };
        state.config = config.clone();
        state.worker = worker;
        if state.topmost != config.topmost {
            apply_topmost(state.hwnd, config.topmost);
            state.topmost = config.topmost;
        }
        state.theme = theme::theme_for(&state.config.theme, state.dpi);
        state.painter = Painter::new(state.dpi);
        apply_edit_font(state);
        state.seq = state.seq.wrapping_add(1);
        state.model.file_pending = false;

        if state.visible {
            let query = state.model.query.clone();
            state.model.set_files(None);
            state.model.notice = None;
            state.model.file_backend = None;
            state.model.status = STATUS_HINT.to_string();
            let windows = window::collect_windows(&[std::process::id()]);
            state.model.set_query(&query, &windows);
            state.seq = state.seq.wrapping_add(1);
            if !query.trim().is_empty() {
                state.model.file_pending = true;
                state.worker.submit(
                    state.seq,
                    &query,
                    &state.config.file_search.mode,
                    state.config.file_search.max_results,
                );
            }
            reveal_and_layout(state);
        } else {
            invalidate(state);
        }
    }

    /// 接收文件搜索结果；序号过期的结果直接丢弃。
    pub fn on_file_results(&mut self, results: FileResults) {
        let Some(state) = state_mut(self.hwnd) else {
            return;
        };
        if results.seq != state.seq {
            return;
        }
        let FileResults {
            seq: _,
            hits,
            backend,
            status,
        } = results;
        state.model.set_files(Some(hits));
        state.model.file_pending = false;
        state.model.file_backend = backend;
        state.model.status = status;
        reveal_and_layout(state);
    }

    /// 销毁窗口并释放状态。
    pub fn destroy(self) {
        if self.hwnd == 0 {
            return;
        }
        if let Err(err) = unsafe { DestroyWindow(msg::hwnd(self.hwnd)) } {
            logging::warn(&format!("销毁面板窗口失败：{err}"));
        }
    }
}
