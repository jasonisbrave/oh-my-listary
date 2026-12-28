//! Win32 设置窗口。
//!
//! 窗口持有自己的控件、字体与画刷；保存和重建索引通过 [`SettingsHooks`]
//! 委托给应用层。测试可创建不显示的窗口，因此本模块不会启动消息循环。

use std::cell::Cell;
use std::ffi::c_void;
use std::fmt;
use std::rc::Rc;
use std::sync::OnceLock;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DrawFocusRect, DrawTextW, EndPaint,
    FF_SWISS, FW_BOLD, FW_NORMAL, FillRect, GetMonitorInfoW, HBRUSH, HDC, HFONT, HGDIOBJ,
    InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, OPAQUE,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED, SetScrollInfo};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MONITOR_DPI_TYPE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, IsWindowEnabled, SetFocus, VK_CONTROL, VK_ESCAPE, VK_RETURN, VK_S,
    VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_OWNERDRAW,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST, CreateWindowExW,
    DestroyWindow, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_WANTRETURN, GW_CHILD,
    GW_HWNDNEXT, GWL_STYLE, GetClientRect, GetDlgCtrlID, GetDlgItem, GetSystemMetrics, GetWindow,
    GetWindowLongPtrW, HMENU, IDC_ARROW, IsWindow, LoadCursorW, RegisterClassExW, SB_BOTTOM,
    SB_LINEDOWN, SB_LINEUP, SB_PAGEDOWN, SB_PAGEUP, SB_THUMBPOSITION, SB_THUMBTRACK, SB_TOP,
    SB_VERT, SCROLLINFO, SIF_PAGE, SIF_POS, SIF_RANGE, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowPos, SetWindowTextW,
    ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DPICHANGED, WM_DRAWITEM,
    WM_ERASEBKGND, WM_GETTEXT, WM_GETTEXTLENGTH, WM_KEYDOWN, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT,
    WM_SETFONT, WM_SIZE, WM_VSCROLL, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use crate::config::Config;
use crate::settings_form::{FieldErrors, merge_settings, validate_settings_input};
use crate::win::dpi;
use crate::win::handle::OwnedGdiObject;
use crate::win::msg::{self, StateCell};

const CLASS_NAME: PCWSTR = w!("omlSettingsWindow");
const TITLE: PCWSTR = w!("oh-my-listary 设置");
const BG: COLORREF = COLORREF(0x0024_1e1e);
const FG: COLORREF = COLORREF(0x00f5_f2f2);
const FIELD_BG: COLORREF = COLORREF(0x0033_2b2b);
const HINT: COLORREF = COLORREF(0x0096_8a8a);
const ERROR: COLORREF = COLORREF(0x0072_7bff);
const WINDOW_WIDTH: i32 = 560;
const WINDOW_HEIGHT: i32 = 700;

#[doc(hidden)]
pub const IDC_HOTKEY: i32 = 1101;
#[doc(hidden)]
pub const IDC_DOUBLE_CTRL: i32 = 1102;
#[doc(hidden)]
pub const IDC_DOUBLE_CTRL_MS: i32 = 1103;
#[doc(hidden)]
pub const IDC_WIDTH: i32 = 1104;
#[doc(hidden)]
pub const IDC_FONT_SIZE: i32 = 1105;
#[doc(hidden)]
pub const IDC_MAX_RESULTS: i32 = 1106;
#[doc(hidden)]
pub const IDC_THEME: i32 = 1107;
#[doc(hidden)]
pub const IDC_SHOW_PROCESS: i32 = 1108;
#[doc(hidden)]
pub const IDC_TOPMOST: i32 = 1109;
#[doc(hidden)]
pub const IDC_REMEMBER_RECENT: i32 = 1121;
#[doc(hidden)]
pub const IDC_FILE_MODE: i32 = 1110;
#[doc(hidden)]
pub const IDC_FILE_MAX_RESULTS: i32 = 1111;
#[doc(hidden)]
pub const IDC_BUILTIN_ROOTS: i32 = 1112;
#[doc(hidden)]
pub const IDC_BUILTIN_EXCLUDE_NAMES: i32 = 1113;
#[doc(hidden)]
pub const IDC_BUILTIN_EXCLUDE_PATHS: i32 = 1114;
#[doc(hidden)]
pub const IDC_INDEX_STATUS: i32 = 1115;
#[doc(hidden)]
pub const IDC_REBUILD: i32 = 1116;
#[doc(hidden)]
pub const IDC_SAVE_ERROR: i32 = 1117;
#[doc(hidden)]
pub const IDC_SAVE: i32 = 1118;
#[doc(hidden)]
pub const IDC_CANCEL: i32 = 1119;
#[doc(hidden)]
pub const IDC_DOUBLE_MODIFIER: i32 = 1120;

#[doc(hidden)]
pub const ERR_HOTKEY: i32 = 1201;
#[doc(hidden)]
pub const ERR_DOUBLE_CTRL_MS: i32 = 1202;
#[doc(hidden)]
pub const ERR_WIDTH: i32 = 1203;
#[doc(hidden)]
pub const ERR_FONT_SIZE: i32 = 1204;
#[doc(hidden)]
pub const ERR_MAX_RESULTS: i32 = 1205;
#[doc(hidden)]
pub const ERR_FILE_MODE: i32 = 1206;
#[doc(hidden)]
pub const ERR_FILE_MAX_RESULTS: i32 = 1207;
#[doc(hidden)]
pub const ERR_BUILTIN_ROOTS: i32 = 1208;
#[doc(hidden)]
pub const ERR_BUILTIN_EXCLUDE_NAMES: i32 = 1209;
#[doc(hidden)]
pub const ERR_BUILTIN_EXCLUDE_PATHS: i32 = 1210;
#[doc(hidden)]
pub const ERR_DOUBLE_MODIFIER: i32 = 1211;

const LBL_HOTKEY: i32 = 1301;
const LBL_DOUBLE_CTRL_MS: i32 = 1302;
const LBL_WIDTH: i32 = 1303;
const LBL_FONT_SIZE: i32 = 1304;
const LBL_MAX_RESULTS: i32 = 1305;
const LBL_THEME: i32 = 1306;
const LBL_FILE_MODE: i32 = 1307;
const LBL_FILE_MAX_RESULTS: i32 = 1308;
const LBL_BUILTIN_ROOTS: i32 = 1309;
const LBL_BUILTIN_EXCLUDE_NAMES: i32 = 1310;
const LBL_BUILTIN_EXCLUDE_PATHS: i32 = 1311;
const LBL_DOUBLE_MODIFIER: i32 = 1312;
const SEC_HOTKEY: i32 = 1321;
const SEC_APPEARANCE: i32 = 1322;
const SEC_FILE: i32 = 1323;
const SEC_BUILTIN: i32 = 1324;
const HINT_ROOTS: i32 = 1331;
const HINT_NAMES: i32 = 1332;
const HINT_PATHS: i32 = 1333;
const IDC_FOOTER_BACKGROUND: i32 = 1334;
#[doc(hidden)]
pub const HINT_DOUBLE_MODIFIER: i32 = 1335;

/// 文件中「自建索引」区域的全部控件（含索引状态与重建按钮）；模式为 `everything` 时整体隐藏。
#[doc(hidden)]
pub const BUILTIN_CONTROL_IDS: &[i32] = &[
    SEC_BUILTIN,
    LBL_BUILTIN_ROOTS,
    IDC_BUILTIN_ROOTS,
    ERR_BUILTIN_ROOTS,
    HINT_ROOTS,
    LBL_BUILTIN_EXCLUDE_NAMES,
    IDC_BUILTIN_EXCLUDE_NAMES,
    ERR_BUILTIN_EXCLUDE_NAMES,
    HINT_NAMES,
    LBL_BUILTIN_EXCLUDE_PATHS,
    IDC_BUILTIN_EXCLUDE_PATHS,
    ERR_BUILTIN_EXCLUDE_PATHS,
    HINT_PATHS,
    IDC_INDEX_STATUS,
    IDC_REBUILD,
];

/// 带 `WS_TABSTOP` 的控件 id，按 Tab 顺序排列。
#[doc(hidden)]
pub const TAB_ORDER: &[i32] = &[
    IDC_HOTKEY,
    IDC_DOUBLE_CTRL,
    IDC_DOUBLE_MODIFIER,
    IDC_DOUBLE_CTRL_MS,
    IDC_WIDTH,
    IDC_FONT_SIZE,
    IDC_THEME,
    IDC_MAX_RESULTS,
    IDC_SHOW_PROCESS,
    IDC_TOPMOST,
    IDC_REMEMBER_RECENT,
    IDC_FILE_MODE,
    IDC_FILE_MAX_RESULTS,
    IDC_BUILTIN_ROOTS,
    IDC_BUILTIN_EXCLUDE_NAMES,
    IDC_BUILTIN_EXCLUDE_PATHS,
    IDC_REBUILD,
    IDC_SAVE,
    IDC_CANCEL,
];

/// 给定按 Tab 顺序排列的可聚焦控件与当前焦点控件，返回下一个（`backward=true` 时为上一个）控件。
///
/// `controls` 应只包含可见、可用且带 `WS_TABSTOP` 的控件；为空时返回 `None`。
/// 当前焦点不在列表中时，正向从第一个开始、反向从最后一个开始；首尾循环。
#[doc(hidden)]
#[must_use]
pub fn next_tab_control(controls: &[i32], current: Option<i32>, backward: bool) -> Option<i32> {
    if controls.is_empty() {
        return None;
    }
    let len = controls.len();
    let index = current.and_then(|id| controls.iter().position(|control| *control == id));
    let next = match (index, backward) {
        (Some(position), false) => (position + 1) % len,
        (Some(position), true) => (position + len - 1) % len,
        (None, false) => 0,
        (None, true) => len - 1,
    };
    Some(controls[next])
}

const ERROR_FIELDS: &[(&str, i32, i32)] = &[
    ("hotkey", IDC_HOTKEY, ERR_HOTKEY),
    ("double_ctrl_ms", IDC_DOUBLE_CTRL_MS, ERR_DOUBLE_CTRL_MS),
    ("width", IDC_WIDTH, ERR_WIDTH),
    ("font_size", IDC_FONT_SIZE, ERR_FONT_SIZE),
    ("max_results", IDC_MAX_RESULTS, ERR_MAX_RESULTS),
    ("file_search_mode", IDC_FILE_MODE, ERR_FILE_MODE),
    (
        "file_search_max_results",
        IDC_FILE_MAX_RESULTS,
        ERR_FILE_MAX_RESULTS,
    ),
    (
        "file_search_builtin_roots",
        IDC_BUILTIN_ROOTS,
        ERR_BUILTIN_ROOTS,
    ),
    (
        "file_search_builtin_exclude_names",
        IDC_BUILTIN_EXCLUDE_NAMES,
        ERR_BUILTIN_EXCLUDE_NAMES,
    ),
    (
        "file_search_builtin_exclude_paths",
        IDC_BUILTIN_EXCLUDE_PATHS,
        ERR_BUILTIN_EXCLUDE_PATHS,
    ),
    ("double_modifier", IDC_DOUBLE_MODIFIER, ERR_DOUBLE_MODIFIER),
];

/// 设置窗口与应用层的交互接口。
#[derive(Clone)]
pub struct SettingsHooks {
    /// 保存完整配置。返回 Err 时窗口保持打开。
    #[allow(clippy::type_complexity)] // 冻结签名保持与契约轮完全一致。
    pub save: std::sync::Arc<dyn Fn(&Config) -> Result<(), String> + Send + Sync>,
    /// 重建自建索引；`None` 表示没有可重建的自建索引，按钮禁用。
    #[allow(clippy::type_complexity)] // 冻结签名与契约轮保持一致。
    pub rebuild_index: Option<std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
    /// 获取索引状态，直接显示在文件搜索区。
    pub index_status: std::sync::Arc<dyn Fn() -> String + Send + Sync>,
}

impl Default for SettingsHooks {
    fn default() -> Self {
        Self::noop()
    }
}

impl fmt::Debug for SettingsHooks {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SettingsHooks")
            .finish_non_exhaustive()
    }
}

impl SettingsHooks {
    #[must_use]
    pub fn noop() -> Self {
        Self {
            save: std::sync::Arc::new(|_| Ok(())),
            rebuild_index: None,
            index_status: std::sync::Arc::new(String::new),
        }
    }
}

/// 非模态设置窗口；关闭即销毁，未应用任何设置。
pub struct SettingsDialog {
    hwnd: Cell<isize>,
}

impl fmt::Debug for SettingsDialog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SettingsDialog")
            .field("hwnd", &self.hwnd.get())
            .field("is_open", &self.is_open())
            .finish()
    }
}

impl SettingsDialog {
    /// 创建并显示设置窗口。保存/重建通过 hooks 回调执行。
    pub fn open(
        owner_hwnd: isize,
        config: &Config,
        hooks: SettingsHooks,
    ) -> Result<SettingsDialog, String> {
        Self::open_with_visibility(owner_hwnd, config, hooks, true)
    }

    /// 创建设置窗口；`show=false` 时不显示，供自动化测试使用。
    #[doc(hidden)]
    pub fn open_with_visibility(
        owner_hwnd: isize,
        config: &Config,
        hooks: SettingsHooks,
        show: bool,
    ) -> Result<SettingsDialog, String> {
        Self::open_internal(owner_hwnd, config, hooks, show, None)
    }

    /// 以指定 DPI 创建隐藏窗口，仅供视觉快照测试使用。
    #[doc(hidden)]
    pub fn open_for_visual_test(
        owner_hwnd: isize,
        config: &Config,
        hooks: SettingsHooks,
        dpi: u32,
    ) -> Result<SettingsDialog, String> {
        Self::open_internal(owner_hwnd, config, hooks, false, Some(dpi))
    }

    fn open_internal(
        owner_hwnd: isize,
        config: &Config,
        hooks: SettingsHooks,
        show: bool,
        dpi_override: Option<u32>,
    ) -> Result<SettingsDialog, String> {
        let owner = HWND(owner_hwnd as *mut c_void);
        let dpi = dpi_override.unwrap_or_else(|| owner_dpi(owner));
        let instance = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("获取设置窗口模块实例失败：{e}"))?;
        register_class(HINSTANCE(instance.0))?;

        let state = State {
            hooks,
            config: config.to_json_value(),
            dpi,
            errors: std::cell::RefCell::new(FieldErrors::new()),
            save_error: std::cell::RefCell::new(String::new()),
            content_height: Cell::new(0),
            scroll_y: Cell::new(0),
            background: create_brush(BG)?,
            field_background: create_brush(FIELD_BG)?,
            normal_font: create_font(dpi, 10, false)?,
            section_font: create_font(dpi, 11, true)?,
            hint_font: create_font(dpi, 9, false)?,
        };

        let (x, y, width, height) = initial_window_rect(owner, dpi);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_DLGMODALFRAME,
                CLASS_NAME,
                TITLE,
                WS_OVERLAPPED
                    | WS_CAPTION
                    | WS_SYSMENU
                    | WS_MINIMIZEBOX
                    | WS_VSCROLL
                    | WS_CLIPCHILDREN,
                x,
                y,
                width,
                height,
                Some(owner),
                None,
                Some(instance.into()),
                None,
            )
        }
        .map_err(|e| format!("创建设置窗口失败：{e}"))?;

        drop(msg::install_state(hwnd.0 as isize, state));
        if let Err(reason) = create_controls(hwnd, HINSTANCE(instance.0), config) {
            unsafe { DestroyWindow(hwnd) }.ok();
            return Err(reason);
        }
        sync_rebuild_button(hwnd);
        refresh_status(hwnd);
        relayout(hwnd);
        if show {
            let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
            let _ = unsafe { SetForegroundWindow(hwnd) };
        }
        Ok(SettingsDialog {
            hwnd: Cell::new(hwnd.0 as isize),
        })
    }

    #[must_use]
    pub fn hwnd(&self) -> isize {
        self.hwnd.get()
    }

    /// 窗口当前记录的 DPI，仅供测试断言使用。
    #[doc(hidden)]
    #[must_use]
    pub fn dpi(&self) -> u32 {
        let raw = self.hwnd.get();
        if raw == 0 {
            return 96;
        }
        let hwnd = HWND(raw as *mut c_void);
        window_state(hwnd).map_or(96, |cell| cell.with(|state| state.dpi))
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        let raw = self.hwnd.get();
        raw != 0 && unsafe { IsWindow(Some(HWND(raw as *mut c_void))) }.as_bool()
    }

    pub fn focus(&self) {
        if !self.is_open() {
            return;
        }
        let hwnd = HWND(self.hwnd.get() as *mut c_void);
        let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        let _ = unsafe { SetForegroundWindow(hwnd) };
        let _ = unsafe { SetFocus(Some(hwnd)) };
    }

    /// 重新调用 `index_status` 钩子刷新索引状态行；窗口未打开时无操作。
    pub fn refresh_index_status(&self) {
        if !self.is_open() {
            return;
        }
        refresh_status(HWND(self.hwnd.get() as *mut c_void));
    }

    pub fn close(&self) {
        let raw = self.hwnd.get();
        if raw == 0 {
            return;
        }
        self.hwnd.set(0);
        let hwnd = HWND(raw as *mut c_void);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            unsafe { DestroyWindow(hwnd) }.ok();
        }
    }
}

impl Drop for SettingsDialog {
    fn drop(&mut self) {
        self.close();
    }
}

struct State {
    hooks: SettingsHooks,
    config: serde_json::Value,
    dpi: u32,
    errors: std::cell::RefCell<FieldErrors>,
    save_error: std::cell::RefCell<String>,
    content_height: Cell<i32>,
    scroll_y: Cell<i32>,
    background: OwnedGdiObject,
    field_background: OwnedGdiObject,
    normal_font: OwnedGdiObject,
    section_font: OwnedGdiObject,
    hint_font: OwnedGdiObject,
}

struct Placement {
    id: i32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    visible: bool,
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    LRESULT(msg::dispatch::<State>(
        hwnd.0 as isize,
        message,
        wparam.0,
        lparam.0,
        |cell, message, wparam_raw, lparam_raw| {
            let wparam = WPARAM(wparam_raw);
            let lparam = LPARAM(lparam_raw);
            if message == WM_NCDESTROY {
                drop(msg::take_state::<State>(hwnd.0 as isize));
                return msg::default_proc(hwnd.0 as isize, message, wparam_raw, lparam_raw);
            }
            match message {
                WM_COMMAND => {
                    let id = (wparam.0 & 0xffff) as i32;
                    let notification = ((wparam.0 >> 16) & 0xffff) as u32;
                    match id {
                        IDC_SAVE if notification == BN_CLICKED || notification == 0 => save(hwnd),
                        IDC_CANCEL => close_window(hwnd),
                        IDC_REBUILD => rebuild(hwnd),
                        IDC_FILE_MODE if notification == CBN_SELCHANGE => relayout(hwnd),
                        _ => {}
                    }
                    LRESULT(0)
                }
                WM_CLOSE => {
                    close_window(hwnd);
                    LRESULT(0)
                }
                WM_DPICHANGED => {
                    apply_dpi_change(hwnd, cell, wparam_raw, lparam_raw);
                    LRESULT(0)
                }
                WM_SIZE | WM_VSCROLL | WM_MOUSEWHEEL => {
                    if message == WM_VSCROLL {
                        scroll_from_message(hwnd, wparam, lparam);
                    } else if message == WM_MOUSEWHEEL {
                        let delta = ((wparam.0 >> 16) as i16) as i32;
                        scroll_by(hwnd, if delta > 0 { -48 } else { 48 });
                    }
                    relayout(hwnd);
                    LRESULT(0)
                }
                WM_ERASEBKGND => {
                    let brush = cell.with(|state| state.background.raw());
                    let mut rect = RECT::default();
                    unsafe { GetClientRect(hwnd, &mut rect) }.ok();
                    unsafe {
                        FillRect(
                            HDC(wparam.0 as *mut c_void),
                            &rect,
                            HBRUSH(brush as *mut c_void),
                        )
                    };
                    LRESULT(1)
                }
                WM_PAINT => {
                    let mut paint = PAINTSTRUCT::default();
                    let dc = unsafe { BeginPaint(hwnd, &mut paint) };
                    let brush = cell.with(|state| state.background.raw());
                    unsafe { FillRect(dc, &paint.rcPaint, HBRUSH(brush as *mut c_void)) };
                    let _ = unsafe { EndPaint(hwnd, &paint) };
                    LRESULT(0)
                }
                WM_DRAWITEM => {
                    if draw_button(cell, hwnd, lparam) {
                        LRESULT(1)
                    } else {
                        LRESULT(msg::default_proc(
                            hwnd.0 as isize,
                            message,
                            wparam_raw,
                            lparam_raw,
                        ))
                    }
                }
                WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                    let brush = cell.with(|state| state.field_background.raw());
                    let dc = HDC(wparam.0 as *mut c_void);
                    unsafe { SetTextColor(dc, FG) };
                    unsafe { SetBkColor(dc, FIELD_BG) };
                    LRESULT(brush)
                }
                WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                    let control = HWND(lparam.0 as *mut c_void);
                    let id = unsafe { GetDlgCtrlID(control) };
                    let brush = cell.with(|state| state.background.raw());
                    let dc = HDC(wparam.0 as *mut c_void);
                    unsafe {
                        SetBkMode(
                            dc,
                            if id == IDC_FOOTER_BACKGROUND {
                                OPAQUE
                            } else {
                                TRANSPARENT
                            },
                        )
                    };
                    unsafe { SetBkColor(dc, BG) };
                    unsafe { SetTextColor(dc, label_color(id)) };
                    LRESULT(brush)
                }
                _ => LRESULT(msg::default_proc(
                    hwnd.0 as isize,
                    message,
                    wparam_raw,
                    lparam_raw,
                )),
            }
            .0
        },
    ))
}

unsafe extern "system" fn control_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    LRESULT(msg::catch_panic(0, || {
        if message == WM_KEYDOWN {
            let parent = unsafe { windows::Win32::UI::WindowsAndMessaging::GetParent(hwnd) }
                .unwrap_or_default();
            if wparam.0 == VK_ESCAPE.0 as usize {
                close_window(parent);
                return 0;
            }
            if wparam.0 == VK_TAB.0 as usize {
                focus_next_tab(parent, hwnd);
                return 0;
            }
            let ctrl_down = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
            if ctrl_down && wparam.0 == VK_S.0 as usize {
                save(parent);
                return 0;
            }
            if wparam.0 == VK_RETURN.0 as usize && is_single_line_edit(hwnd) {
                return 0;
            }
        }
        if message == WM_NCDESTROY {
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(control_subclass), hwnd.0 as usize) };
        }
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }.0
    }))
}

/// 当前可见、可用且带 `WS_TABSTOP` 的控件 id 列表（保持 [`TAB_ORDER`] 的顺序）。
fn tab_controls(parent: HWND) -> Vec<i32> {
    TAB_ORDER
        .iter()
        .copied()
        .filter(|id| {
            let control = dlg_item(parent, *id);
            if control.is_invalid() {
                return false;
            }
            // SAFETY: control 是有效窗口句柄；GWL_STYLE 只读取样式位。
            let style = (unsafe { GetWindowLongPtrW(control, GWL_STYLE) }) as u32;
            // SAFETY: control 是有效窗口句柄；IsWindowEnabled 只查询启用状态。
            style & WS_VISIBLE.0 != 0
                && style & WS_TABSTOP.0 != 0
                && unsafe { IsWindowEnabled(control) }.as_bool()
        })
        .collect()
}

fn focus_next_tab(parent: HWND, current: HWND) {
    let controls = tab_controls(parent);
    let current_id = unsafe { GetDlgCtrlID(current) };
    let backward = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
    let Some(next_id) = next_tab_control(&controls, Some(current_id), backward) else {
        return;
    };
    let next = dlg_item(parent, next_id);
    if !next.is_invalid() {
        let _ = unsafe { SetFocus(Some(next)) };
    }
}

fn save(hwnd: HWND) {
    clear_errors(hwnd);
    let raw = collect_raw(hwnd);
    let patch = match validate_settings_input(&raw) {
        Ok(patch) => patch,
        Err(errors) => {
            show_errors(hwnd, &errors);
            return;
        }
    };
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    let (current, hooks) = cell.with(|state| (state.config.clone(), state.hooks.clone()));
    let mut patch = patch;
    if let Some(object) = patch.as_object_mut() {
        object.insert(
            "theme".into(),
            serde_json::Value::String(selected_theme(hwnd)),
        );
    }
    let merged = merge_settings(&current, &patch);
    let new_config = Config::from_json_value(&merged);
    if let Err(reason) = (hooks.save)(&new_config) {
        cell.with(|state| *state.save_error.borrow_mut() = reason.clone());
        set_control_text(hwnd, IDC_SAVE_ERROR, &reason);
        relayout(hwnd);
        return;
    }
    refresh_status(hwnd);
    close_window(hwnd);
}

fn rebuild(hwnd: HWND) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    let Some(callback) = cell.with(|state| state.hooks.rebuild_index.clone()) else {
        return;
    };
    if let Err(reason) = callback() {
        let message = format!("重建文件索引失败：{reason}");
        cell.with(|state| *state.save_error.borrow_mut() = message.clone());
        set_control_text(hwnd, IDC_SAVE_ERROR, &message);
        relayout(hwnd);
        return;
    }
    refresh_status(hwnd);
}

/// 钩子可用时启用「重建」按钮，否则禁用它。
fn sync_rebuild_button(hwnd: HWND) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    let enabled = cell.with(|state| state.hooks.rebuild_index.is_some());
    let control = dlg_item(hwnd, IDC_REBUILD);
    if !control.is_invalid() {
        let _ = unsafe { EnableWindow(control, enabled) };
    }
}

fn refresh_status(hwnd: HWND) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    let hooks = cell.with(|state| state.hooks.clone());
    let status = (hooks.index_status)();
    set_control_text(hwnd, IDC_INDEX_STATUS, &status);
}

fn close_window(hwnd: HWND) {
    unsafe { DestroyWindow(hwnd) }.ok();
}

fn clear_errors(hwnd: HWND) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    cell.with(|state| {
        state.errors.borrow_mut().clear();
        state.save_error.borrow_mut().clear();
    });
    for &(_, _, error_id) in ERROR_FIELDS {
        set_control_text(hwnd, error_id, "");
    }
    set_control_text(hwnd, IDC_SAVE_ERROR, "");
    relayout(hwnd);
}

fn show_errors(hwnd: HWND, errors: &FieldErrors) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    cell.with(|state| *state.errors.borrow_mut() = errors.clone());
    for &(key, input_id, error_id) in ERROR_FIELDS {
        if let Some(message) = errors.get(key) {
            set_control_text(hwnd, error_id, message);
        }
        if errors.contains_key(key) {
            let _ = unsafe { SetFocus(Some(dlg_item(hwnd, input_id))) };
            break;
        }
    }
    if let Some(message) = errors.get("file_search_builtin") {
        set_control_text(hwnd, ERR_BUILTIN_ROOTS, message);
    }
    relayout(hwnd);
}

fn collect_raw(hwnd: HWND) -> serde_json::Value {
    let mut raw = serde_json::Map::new();
    raw.insert(
        "hotkey".into(),
        serde_json::Value::String(control_text(hwnd, IDC_HOTKEY)),
    );
    for (key, _, _) in crate::settings_form::RANGES {
        let id = match key {
            "double_ctrl_ms" => IDC_DOUBLE_CTRL_MS,
            "width" => IDC_WIDTH,
            "font_size" => IDC_FONT_SIZE,
            "max_results" => IDC_MAX_RESULTS,
            _ => continue,
        };
        let text = control_text(hwnd, id);
        raw.insert(
            key.into(),
            text.trim()
                .parse::<i64>()
                .map_or(serde_json::Value::String(text), serde_json::Value::from),
        );
    }
    for key in crate::settings_form::BOOL_FIELDS {
        let id = match key {
            "double_ctrl" => IDC_DOUBLE_CTRL,
            "show_process" => IDC_SHOW_PROCESS,
            "topmost" => IDC_TOPMOST,
            "remember_recent" => IDC_REMEMBER_RECENT,
            _ => continue,
        };
        raw.insert(key.into(), serde_json::Value::Bool(is_checked(hwnd, id)));
    }
    raw.insert(
        "file_search_mode".into(),
        serde_json::Value::String(selected_mode(hwnd)),
    );
    raw.insert(
        "double_modifier".into(),
        serde_json::Value::String(selected_double_modifier(hwnd)),
    );
    let maximum = control_text(hwnd, IDC_FILE_MAX_RESULTS);
    raw.insert(
        "file_search_max_results".into(),
        maximum
            .trim()
            .parse::<i64>()
            .map_or(serde_json::Value::String(maximum), serde_json::Value::from),
    );
    for (key, id) in [
        ("file_search_roots", IDC_BUILTIN_ROOTS),
        ("file_search_exclude_names", IDC_BUILTIN_EXCLUDE_NAMES),
        ("file_search_exclude_paths", IDC_BUILTIN_EXCLUDE_PATHS),
    ] {
        let items = control_text(hwnd, id)
            .lines()
            .map(|line| serde_json::Value::String(line.into()))
            .collect();
        raw.insert(key.into(), serde_json::Value::Array(items));
    }
    serde_json::Value::Object(raw)
}

fn selected_double_modifier(hwnd: HWND) -> String {
    match combo_selection(hwnd, IDC_DOUBLE_MODIFIER) {
        1 => "alt".to_string(),
        2 => "shift".to_string(),
        _ => "ctrl".to_string(),
    }
}

fn selected_mode(hwnd: HWND) -> String {
    match combo_selection(hwnd, IDC_FILE_MODE) {
        1 => "everything".into(),
        2 => "builtin".into(),
        _ => "auto".into(),
    }
}

fn selected_theme(hwnd: HWND) -> String {
    if combo_selection(hwnd, IDC_THEME) == 1 {
        "light".into()
    } else {
        "dark".into()
    }
}

fn draw_button(cell: &StateCell<State>, parent: HWND, lparam: LPARAM) -> bool {
    // SAFETY: WM_DRAWITEM 的 lparam 在消息处理期间指向有效的 DRAWITEMSTRUCT。
    let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
    if !matches!(item.CtlID as i32, IDC_REBUILD | IDC_SAVE | IDC_CANCEL) {
        return false;
    }
    let (field, background, font) = cell.with(|state| {
        (
            state.field_background.raw(),
            state.background.raw(),
            state.normal_font.raw(),
        )
    });
    let brush = if item.itemState.0 & ODS_SELECTED.0 != 0 {
        background
    } else {
        field
    };
    // SAFETY: item.hDC 与 rcItem 由系统在本次绘制回调中提供，画刷仍由 State 持有。
    unsafe { FillRect(item.hDC, &item.rcItem, HBRUSH(brush as *mut c_void)) };
    // SAFETY: font 是 State 持有的 HFONT，item.hDC 在本次绘制期间有效。
    unsafe { SelectObject(item.hDC, HGDIOBJ(font as *mut c_void)) };
    // SAFETY: item.hDC 有效，文字颜色不改变对象所有权。
    unsafe { SetTextColor(item.hDC, FG) };
    // SAFETY: item.hDC 有效，背景透明以保留刚绘制的按钮底色。
    unsafe { SetBkMode(item.hDC, TRANSPARENT) };
    let mut text = wide(&control_text(parent, item.CtlID as i32));
    let mut rect = item.rcItem;
    // SAFETY: text 是可写 UTF-16 缓冲区，rect 指向有效局部变量。
    unsafe {
        DrawTextW(
            item.hDC,
            &mut text,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        )
    };
    if item.itemState.0 & ODS_FOCUS.0 != 0 {
        // SAFETY: item.hDC 与 rect 在本次绘制回调中有效。
        let _ = unsafe { DrawFocusRect(item.hDC, &rect) };
    }
    true
}

fn control_text(hwnd: HWND, id: i32) -> String {
    let control = dlg_item(hwnd, id);
    let length = unsafe { SendMessageW(control, WM_GETTEXTLENGTH, None, None) }.0;
    let mut buffer = vec![0u16; length.max(0) as usize + 1];
    let copied = unsafe {
        SendMessageW(
            control,
            WM_GETTEXT,
            Some(WPARAM(buffer.len())),
            Some(LPARAM(buffer.as_mut_ptr() as isize)),
        )
    }
    .0;
    String::from_utf16_lossy(&buffer[..copied.max(0) as usize])
}

fn set_control_text(hwnd: HWND, id: i32, text: &str) {
    let control = dlg_item(hwnd, id);
    let wide = wide(text);
    unsafe { SetWindowTextW(control, PCWSTR(wide.as_ptr())) }.ok();
}

fn is_checked(hwnd: HWND, id: i32) -> bool {
    let control = dlg_item(hwnd, id);
    unsafe { SendMessageW(control, BM_GETCHECK, None, None) }.0 != 0
}

fn combo_selection(hwnd: HWND, id: i32) -> isize {
    let control = dlg_item(hwnd, id);
    unsafe { SendMessageW(control, CB_GETCURSEL, None, None) }.0
}

fn create_controls(hwnd: HWND, instance: HINSTANCE, config: &Config) -> Result<(), String> {
    static_text(hwnd, instance, SEC_HOTKEY, "热键")?;
    static_text(hwnd, instance, LBL_HOTKEY, "热键组合")?;
    edit(hwnd, instance, IDC_HOTKEY, &config.hotkey, false)?;
    static_text(hwnd, instance, ERR_HOTKEY, "")?;
    check(
        hwnd,
        instance,
        IDC_DOUBLE_CTRL,
        "双击 Ctrl 唤出",
        config.double_ctrl,
    )?;
    static_text(hwnd, instance, LBL_DOUBLE_CTRL_MS, "双击间隔（毫秒）")?;
    edit(
        hwnd,
        instance,
        IDC_DOUBLE_CTRL_MS,
        &config.double_ctrl_ms.to_string(),
        false,
    )?;
    static_text(hwnd, instance, ERR_DOUBLE_CTRL_MS, "")?;
    static_text(hwnd, instance, LBL_DOUBLE_MODIFIER, "双击修饰键")?;
    combo(
        hwnd,
        instance,
        IDC_DOUBLE_MODIFIER,
        &["ctrl", "alt", "shift"],
        &config.double_modifier,
    )?;
    static_text(hwnd, instance, ERR_DOUBLE_MODIFIER, "")?;
    static_text(
        hwnd,
        instance,
        HINT_DOUBLE_MODIFIER,
        "提示：单独点按 Alt 会让许多应用进入菜单栏模式；不支持 Win",
    )?;

    static_text(hwnd, instance, SEC_APPEARANCE, "外观")?;
    static_text(hwnd, instance, LBL_WIDTH, "面板宽度")?;
    edit(hwnd, instance, IDC_WIDTH, &config.width.to_string(), false)?;
    static_text(hwnd, instance, ERR_WIDTH, "")?;
    static_text(hwnd, instance, LBL_FONT_SIZE, "字体大小")?;
    edit(
        hwnd,
        instance,
        IDC_FONT_SIZE,
        &config.font_size.to_string(),
        false,
    )?;
    static_text(hwnd, instance, ERR_FONT_SIZE, "")?;
    static_text(hwnd, instance, LBL_THEME, "主题")?;
    combo(hwnd, instance, IDC_THEME, &["dark", "light"], &config.theme)?;
    static_text(hwnd, instance, LBL_MAX_RESULTS, "最多结果数")?;
    edit(
        hwnd,
        instance,
        IDC_MAX_RESULTS,
        &config.max_results.to_string(),
        false,
    )?;
    static_text(hwnd, instance, ERR_MAX_RESULTS, "")?;
    check(
        hwnd,
        instance,
        IDC_SHOW_PROCESS,
        "显示进程名",
        config.show_process,
    )?;
    check(hwnd, instance, IDC_TOPMOST, "窗口置顶", config.topmost)?;
    check(
        hwnd,
        instance,
        IDC_REMEMBER_RECENT,
        "记住最近使用的应用（用于空结果排序）",
        config.remember_recent,
    )?;

    static_text(hwnd, instance, SEC_FILE, "文件搜索")?;
    static_text(hwnd, instance, LBL_FILE_MODE, "搜索模式")?;
    combo(
        hwnd,
        instance,
        IDC_FILE_MODE,
        &["auto", "everything", "builtin"],
        &config.file_search.mode,
    )?;
    static_text(hwnd, instance, ERR_FILE_MODE, "")?;
    static_text(hwnd, instance, LBL_FILE_MAX_RESULTS, "最多显示条数")?;
    edit(
        hwnd,
        instance,
        IDC_FILE_MAX_RESULTS,
        &config.file_search.max_results.to_string(),
        false,
    )?;
    static_text(hwnd, instance, ERR_FILE_MAX_RESULTS, "")?;

    static_text(hwnd, instance, SEC_BUILTIN, "自建索引")?;
    static_text(hwnd, instance, LBL_BUILTIN_ROOTS, "索引范围")?;
    edit(
        hwnd,
        instance,
        IDC_BUILTIN_ROOTS,
        &config.file_search.builtin.roots.join("\r\n"),
        true,
    )?;
    static_text(hwnd, instance, ERR_BUILTIN_ROOTS, "")?;
    static_text(
        hwnd,
        instance,
        HINT_ROOTS,
        "每行一个目录；留空 = 所有本地固定磁盘",
    )?;
    static_text(hwnd, instance, LBL_BUILTIN_EXCLUDE_NAMES, "排除目录名")?;
    edit(
        hwnd,
        instance,
        IDC_BUILTIN_EXCLUDE_NAMES,
        &config.file_search.builtin.exclude_names.join("\r\n"),
        true,
    )?;
    static_text(hwnd, instance, ERR_BUILTIN_EXCLUDE_NAMES, "")?;
    static_text(
        hwnd,
        instance,
        HINT_NAMES,
        "每行一个名称，不区分大小写；命中后整棵子树不索引",
    )?;
    static_text(hwnd, instance, LBL_BUILTIN_EXCLUDE_PATHS, "排除路径")?;
    edit(
        hwnd,
        instance,
        IDC_BUILTIN_EXCLUDE_PATHS,
        &config.file_search.builtin.exclude_paths.join("\r\n"),
        true,
    )?;
    static_text(hwnd, instance, ERR_BUILTIN_EXCLUDE_PATHS, "")?;
    static_text(
        hwnd,
        instance,
        HINT_PATHS,
        "每行一个路径；支持 %ENV% 环境变量",
    )?;
    static_text(hwnd, instance, IDC_FOOTER_BACKGROUND, "")?;
    static_text(hwnd, instance, IDC_INDEX_STATUS, "")?;
    button(hwnd, instance, IDC_REBUILD, "重建文件索引")?;
    static_text(hwnd, instance, IDC_SAVE_ERROR, "")?;
    button(hwnd, instance, IDC_SAVE, "保存")?;
    button(hwnd, instance, IDC_CANCEL, "取消")?;
    Ok(())
}

fn create_control(
    hwnd: HWND,
    instance: HINSTANCE,
    class: PCWSTR,
    text: &str,
    style: u32,
    ex_style: u32,
    id: i32,
) -> Result<HWND, String> {
    let text = wide(text);
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(ex_style),
            class,
            PCWSTR(text.as_ptr()),
            WINDOW_STYLE(style),
            0,
            0,
            10,
            10,
            Some(hwnd),
            Some(HMENU(id as usize as *mut c_void)),
            Some(instance),
            None,
        )
    }
    .map_err(|e| format!("创建设置控件 {id} 失败：{e}"))
}

fn font_role(id: i32) -> FontRole {
    if matches!(id, SEC_HOTKEY | SEC_APPEARANCE | SEC_FILE | SEC_BUILTIN) {
        FontRole::Section
    } else if matches!(
        id,
        HINT_ROOTS | HINT_NAMES | HINT_PATHS | IDC_INDEX_STATUS | HINT_DOUBLE_MODIFIER
    ) {
        FontRole::Hint
    } else {
        FontRole::Normal
    }
}

enum FontRole {
    Normal,
    Section,
    Hint,
}

#[derive(Clone, Copy)]
struct FontSet {
    normal: HFONT,
    section: HFONT,
    hint: HFONT,
}

fn finish_control(hwnd: HWND, control: HWND, id: i32) {
    let font = match font_role(id) {
        FontRole::Section => font_for(hwnd, true),
        FontRole::Hint => hint_font_for(hwnd),
        FontRole::Normal => font_for(hwnd, false),
    };
    unsafe {
        SendMessageW(
            control,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        )
    };
    let _ = unsafe { SetWindowSubclass(control, Some(control_subclass), id as usize, 0) };
}

fn static_text(hwnd: HWND, instance: HINSTANCE, id: i32, text: &str) -> Result<(), String> {
    let control = create_control(hwnd, instance, w!("STATIC"), text, WS_CHILD.0, 0, id)?;
    finish_control(hwnd, control, id);
    Ok(())
}

fn edit(
    hwnd: HWND,
    instance: HINSTANCE,
    id: i32,
    text: &str,
    multiline: bool,
) -> Result<(), String> {
    let style = WS_CHILD.0
        | WS_TABSTOP.0
        | if multiline {
            (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32 | WS_VSCROLL.0
        } else {
            ES_AUTOHSCROLL as u32
        };
    let control = create_control(
        hwnd,
        instance,
        w!("EDIT"),
        text,
        style,
        WS_EX_CLIENTEDGE.0,
        id,
    )?;
    finish_control(hwnd, control, id);
    Ok(())
}

fn check(
    hwnd: HWND,
    instance: HINSTANCE,
    id: i32,
    text: &str,
    checked: bool,
) -> Result<(), String> {
    let control = create_control(
        hwnd,
        instance,
        w!("BUTTON"),
        text,
        WS_CHILD.0 | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32,
        0,
        id,
    )?;
    finish_control(hwnd, control, id);
    unsafe {
        SendMessageW(
            control,
            BM_SETCHECK,
            Some(WPARAM(usize::from(checked))),
            None,
        )
    };
    Ok(())
}

fn combo(
    hwnd: HWND,
    instance: HINSTANCE,
    id: i32,
    items: &[&str],
    selected: &str,
) -> Result<(), String> {
    let control = create_control(
        hwnd,
        instance,
        w!("COMBOBOX"),
        "",
        WS_CHILD.0 | WS_TABSTOP.0 | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32,
        0,
        id,
    )?;
    finish_control(hwnd, control, id);
    let mut selection = 0;
    for (index, item) in items.iter().enumerate() {
        let item_wide = wide(item);
        unsafe {
            SendMessageW(
                control,
                CB_ADDSTRING,
                None,
                Some(LPARAM(item_wide.as_ptr() as isize)),
            )
        };
        if *item == selected {
            selection = index;
        }
    }
    unsafe { SendMessageW(control, CB_SETCURSEL, Some(WPARAM(selection)), None) };
    Ok(())
}

fn button(hwnd: HWND, instance: HINSTANCE, id: i32, text: &str) -> Result<(), String> {
    let control = create_control(
        hwnd,
        instance,
        w!("BUTTON"),
        text,
        WS_CHILD.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32,
        0,
        id,
    )?;
    finish_control(hwnd, control, id);
    Ok(())
}

fn font_for(hwnd: HWND, section: bool) -> HFONT {
    let Some(cell) = window_state(hwnd) else {
        return HFONT(std::ptr::null_mut());
    };
    cell.with(|state| {
        if section {
            HFONT(state.section_font.raw() as *mut c_void)
        } else {
            HFONT(state.normal_font.raw() as *mut c_void)
        }
    })
}

fn hint_font_for(hwnd: HWND) -> HFONT {
    let Some(cell) = window_state(hwnd) else {
        return HFONT(std::ptr::null_mut());
    };
    cell.with(|state| HFONT(state.hint_font.raw() as *mut c_void))
}

fn relayout(hwnd: HWND) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    let (dpi_value, errors, save_error, old_scroll) = cell.with(|state| {
        (
            state.dpi,
            state.errors.borrow().clone(),
            state.save_error.borrow().clone(),
            state.scroll_y.get(),
        )
    });
    let mode = selected_mode(hwnd);
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) }.ok();
    let client_width = (client.right - client.left).max(1);
    let client_height = (client.bottom - client.top).max(1);
    let placements = placements(
        dpi_value,
        client_width,
        client_height,
        &errors,
        &save_error,
        &mode,
    );
    let content_height = placements
        .iter()
        .filter(|item| item.visible && !is_footer(item.id))
        .map(|item| item.y + item.height)
        .max()
        .unwrap_or(0)
        + dpi::scale(8, dpi_value);
    let viewport_height =
        (client_height - dpi::scale(112, dpi_value)).max(dpi::scale(120, dpi_value));
    let max_scroll = (content_height - viewport_height).max(0);
    let scroll = old_scroll.clamp(0, max_scroll);
    cell.with(|state| {
        state.content_height.set(content_height);
        state.scroll_y.set(scroll);
    });
    let mut info = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
        nMin: 0,
        nMax: content_height,
        nPage: viewport_height as u32,
        nPos: scroll,
        ..Default::default()
    };
    unsafe { SetScrollInfo(hwnd, SB_VERT, &info, true) };
    for item in placements {
        let control = dlg_item(hwnd, item.id);
        unsafe {
            SetWindowPos(
                control,
                None,
                item.x,
                if is_footer(item.id) {
                    item.y
                } else {
                    item.y - scroll
                },
                item.width,
                item.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .ok();
        let _ = unsafe { ShowWindow(control, if item.visible { SW_SHOW } else { SW_HIDE }) };
    }
    let _ = &mut info;
}

fn placements(
    dpi_value: u32,
    client_width: i32,
    client_height: i32,
    errors: &FieldErrors,
    save_error: &str,
    mode: &str,
) -> Vec<Placement> {
    let s = |value| dpi::scale(value, dpi_value);
    let show_builtin = mode != "everything";
    let margin = s(20);
    let label_width = s(136);
    let gap = s(12);
    let input_x = margin + label_width + gap;
    let input_width = (client_width - input_x - margin).max(s(80));
    let full_width = (client_width - margin * 2).max(s(80));
    let mut result = Vec::new();
    let mut y = s(16);

    section(&mut result, &mut y, SEC_HOTKEY, margin, full_width, s, true);
    row(
        &mut result,
        &mut y,
        LBL_HOTKEY,
        IDC_HOTKEY,
        ERR_HOTKEY,
        "hotkey",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    check_row(
        &mut result,
        &mut y,
        IDC_DOUBLE_CTRL,
        input_x,
        input_width,
        s,
    );
    row(
        &mut result,
        &mut y,
        LBL_DOUBLE_MODIFIER,
        IDC_DOUBLE_MODIFIER,
        ERR_DOUBLE_MODIFIER,
        "double_modifier",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    push(
        &mut result,
        HINT_DOUBLE_MODIFIER,
        input_x,
        y,
        input_width,
        s(18),
        true,
    );
    y += s(22);
    row(
        &mut result,
        &mut y,
        LBL_DOUBLE_CTRL_MS,
        IDC_DOUBLE_CTRL_MS,
        ERR_DOUBLE_CTRL_MS,
        "double_ctrl_ms",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );

    section(
        &mut result,
        &mut y,
        SEC_APPEARANCE,
        margin,
        full_width,
        s,
        true,
    );
    row(
        &mut result,
        &mut y,
        LBL_WIDTH,
        IDC_WIDTH,
        ERR_WIDTH,
        "width",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    row(
        &mut result,
        &mut y,
        LBL_FONT_SIZE,
        IDC_FONT_SIZE,
        ERR_FONT_SIZE,
        "font_size",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    plain_row(
        &mut result,
        &mut y,
        LBL_THEME,
        IDC_THEME,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    row(
        &mut result,
        &mut y,
        LBL_MAX_RESULTS,
        IDC_MAX_RESULTS,
        ERR_MAX_RESULTS,
        "max_results",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    check_row(
        &mut result,
        &mut y,
        IDC_SHOW_PROCESS,
        input_x,
        input_width,
        s,
    );
    check_row(&mut result, &mut y, IDC_TOPMOST, input_x, input_width, s);
    check_row(
        &mut result,
        &mut y,
        IDC_REMEMBER_RECENT,
        input_x,
        input_width,
        s,
    );

    section(&mut result, &mut y, SEC_FILE, margin, full_width, s, true);
    row(
        &mut result,
        &mut y,
        LBL_FILE_MODE,
        IDC_FILE_MODE,
        ERR_FILE_MODE,
        "file_search_mode",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    row(
        &mut result,
        &mut y,
        LBL_FILE_MAX_RESULTS,
        IDC_FILE_MAX_RESULTS,
        ERR_FILE_MAX_RESULTS,
        "file_search_max_results",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
    );
    section(
        &mut result,
        &mut y,
        SEC_BUILTIN,
        margin,
        full_width,
        s,
        show_builtin,
    );
    list_row(
        &mut result,
        &mut y,
        LBL_BUILTIN_ROOTS,
        IDC_BUILTIN_ROOTS,
        ERR_BUILTIN_ROOTS,
        HINT_ROOTS,
        "file_search_builtin_roots",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
        show_builtin,
    );
    list_row(
        &mut result,
        &mut y,
        LBL_BUILTIN_EXCLUDE_NAMES,
        IDC_BUILTIN_EXCLUDE_NAMES,
        ERR_BUILTIN_EXCLUDE_NAMES,
        HINT_NAMES,
        "file_search_builtin_exclude_names",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
        show_builtin,
    );
    list_row(
        &mut result,
        &mut y,
        LBL_BUILTIN_EXCLUDE_PATHS,
        IDC_BUILTIN_EXCLUDE_PATHS,
        ERR_BUILTIN_EXCLUDE_PATHS,
        HINT_PATHS,
        "file_search_builtin_exclude_paths",
        errors,
        margin,
        label_width,
        input_x,
        input_width,
        s,
        show_builtin,
    );
    let button_y = client_height - s(40);
    push(
        &mut result,
        IDC_FOOTER_BACKGROUND,
        0,
        client_height - s(112),
        client_width,
        s(112),
        true,
    );
    push(
        &mut result,
        IDC_INDEX_STATUS,
        input_x,
        client_height - s(104),
        input_width,
        s(20),
        show_builtin,
    );
    push(
        &mut result,
        IDC_SAVE_ERROR,
        margin,
        client_height - s(80),
        full_width,
        s(20),
        !save_error.is_empty(),
    );
    push(
        &mut result,
        IDC_REBUILD,
        margin,
        button_y,
        s(144),
        s(30),
        show_builtin,
    );
    let button_width = s(88);
    push(
        &mut result,
        IDC_CANCEL,
        client_width - margin - button_width,
        button_y,
        button_width,
        s(30),
        true,
    );
    push(
        &mut result,
        IDC_SAVE,
        client_width - margin - button_width * 2 - s(8),
        button_y,
        button_width,
        s(30),
        true,
    );
    result
}

#[allow(clippy::too_many_arguments)]
fn row(
    output: &mut Vec<Placement>,
    y: &mut i32,
    label: i32,
    input: i32,
    error: i32,
    key: &str,
    errors: &FieldErrors,
    margin: i32,
    label_width: i32,
    input_x: i32,
    input_width: i32,
    s: impl Fn(i32) -> i32,
) {
    plain_row(
        output,
        y,
        label,
        input,
        margin,
        label_width,
        input_x,
        input_width,
        &s,
    );
    let visible = errors.contains_key(key)
        || (key == "file_search_builtin_roots" && errors.contains_key("file_search_builtin"));
    if visible {
        push(output, error, input_x, *y, input_width, s(18), true);
        *y += s(20);
    } else {
        push(output, error, input_x, *y, input_width, s(18), false);
    }
}

#[allow(clippy::too_many_arguments)]
fn plain_row(
    output: &mut Vec<Placement>,
    y: &mut i32,
    label: i32,
    input: i32,
    margin: i32,
    label_width: i32,
    input_x: i32,
    input_width: i32,
    s: impl Fn(i32) -> i32,
) {
    push(output, label, margin, *y + s(3), label_width, s(22), true);
    push(output, input, input_x, *y, input_width, s(26), true);
    *y += s(34);
}

fn section(
    output: &mut Vec<Placement>,
    y: &mut i32,
    id: i32,
    margin: i32,
    width: i32,
    s: impl Fn(i32) -> i32,
    visible: bool,
) {
    if !visible {
        push(output, id, margin, *y, width, s(24), false);
        return;
    }
    *y += s(4);
    push(output, id, margin, *y, width, s(24), true);
    *y += s(30);
}

fn check_row(
    output: &mut Vec<Placement>,
    y: &mut i32,
    id: i32,
    x: i32,
    width: i32,
    s: impl Fn(i32) -> i32,
) {
    push(output, id, x, *y, width, s(24), true);
    *y += s(28);
}

#[allow(clippy::too_many_arguments)]
fn list_row(
    output: &mut Vec<Placement>,
    y: &mut i32,
    label: i32,
    input: i32,
    error: i32,
    hint: i32,
    key: &str,
    errors: &FieldErrors,
    margin: i32,
    label_width: i32,
    input_x: i32,
    input_width: i32,
    s: impl Fn(i32) -> i32,
    visible: bool,
) {
    if !visible {
        push(output, label, margin, *y + s(3), label_width, s(22), false);
        push(output, input, input_x, *y, input_width, s(54), false);
        push(output, error, input_x, *y, input_width, s(18), false);
        push(output, hint, input_x, *y, input_width, s(30), false);
        return;
    }
    push(output, label, margin, *y + s(3), label_width, s(22), true);
    push(output, input, input_x, *y, input_width, s(54), true);
    *y += s(58);
    let visible_error = errors.contains_key(key)
        || (key == "file_search_builtin_roots" && errors.contains_key("file_search_builtin"));
    if visible_error {
        push(output, error, input_x, *y, input_width, s(18), true);
        *y += s(20);
    } else {
        push(output, error, input_x, *y, input_width, s(18), false);
    }
    push(output, hint, input_x, *y, input_width, s(30), true);
    *y += s(36);
}

fn push(
    output: &mut Vec<Placement>,
    id: i32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    visible: bool,
) {
    output.push(Placement {
        id,
        x,
        y,
        width,
        height,
        visible,
    });
}

fn is_footer(id: i32) -> bool {
    matches!(
        id,
        IDC_FOOTER_BACKGROUND
            | IDC_INDEX_STATUS
            | IDC_SAVE_ERROR
            | IDC_REBUILD
            | IDC_SAVE
            | IDC_CANCEL
    )
}

fn scroll_from_message(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    let _ = lparam;
    let request = (wparam.0 & 0xffff) as i32;
    let position = (wparam.0 >> 16) as i32;
    let amount = match request {
        value if value == SB_LINEUP.0 => -24,
        value if value == SB_LINEDOWN.0 => 24,
        value if value == SB_PAGEUP.0 => -240,
        value if value == SB_PAGEDOWN.0 => 240,
        value if value == SB_TOP.0 => return scroll_to(hwnd, 0),
        value if value == SB_BOTTOM.0 => return scroll_to(hwnd, i32::MAX),
        value if value == SB_THUMBPOSITION.0 || value == SB_THUMBTRACK.0 => {
            return scroll_to(hwnd, position);
        }
        _ => 0,
    };
    scroll_by(hwnd, amount);
}

fn scroll_by(hwnd: HWND, amount: i32) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    let (dpi_value, old) = cell.with(|state| (state.dpi, state.scroll_y.get()));
    scroll_to(hwnd, old + amount * dpi_value as i32 / 96);
}

fn scroll_to(hwnd: HWND, target: i32) {
    let Some(cell) = window_state(hwnd) else {
        return;
    };
    cell.with(|state| state.scroll_y.set(target.max(0)));
}

fn label_color(id: i32) -> COLORREF {
    if id == IDC_FOOTER_BACKGROUND {
        BG
    } else if ERROR_FIELDS.iter().any(|(_, _, error)| *error == id) || id == IDC_SAVE_ERROR {
        ERROR
    } else if matches!(
        id,
        HINT_ROOTS | HINT_NAMES | HINT_PATHS | IDC_INDEX_STATUS | HINT_DOUBLE_MODIFIER
    ) {
        HINT
    } else {
        FG
    }
}

fn is_single_line_edit(hwnd: HWND) -> bool {
    matches!(
        unsafe { GetDlgCtrlID(hwnd) },
        IDC_HOTKEY
            | IDC_DOUBLE_CTRL_MS
            | IDC_WIDTH
            | IDC_FONT_SIZE
            | IDC_MAX_RESULTS
            | IDC_FILE_MAX_RESULTS
    )
}

fn create_font(dpi_value: u32, points: i32, bold: bool) -> Result<OwnedGdiObject, String> {
    let font = unsafe {
        CreateFontW(
            -((points * dpi_value as i32 + 36) / 72),
            0,
            0,
            0,
            if bold {
                FW_BOLD.0 as i32
            } else {
                FW_NORMAL.0 as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(FF_SWISS.0),
            w!("Microsoft YaHei UI"),
        )
    };
    OwnedGdiObject::new(font.0 as isize).map_err(|e| format!("创建设置窗口字体失败：{e}"))
}

fn create_brush(color: COLORREF) -> Result<OwnedGdiObject, String> {
    let brush = unsafe { CreateSolidBrush(color) };
    OwnedGdiObject::new(brush.0 as isize).map_err(|e| format!("创建设置窗口画刷失败：{e}"))
}

fn register_class(instance: HINSTANCE) -> Result<(), String> {
    static REGISTER: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTER
        .get_or_init(|| {
            let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }
                .map_err(|e| format!("加载设置窗口光标失败：{e}"))?;
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance,
                hCursor: cursor,
                lpszClassName: CLASS_NAME,
                ..Default::default()
            };
            if unsafe { RegisterClassExW(&class) } == 0 {
                return Err("注册设置窗口类失败".into());
            }
            Ok(())
        })
        .clone()
}

fn owner_dpi(owner: HWND) -> u32 {
    if !owner.is_invalid() && unsafe { IsWindow(Some(owner)) }.as_bool() {
        return dpi::dpi_for_window(owner.0 as isize);
    }
    let monitor = unsafe { MonitorFromWindow(owner, MONITOR_DEFAULTTOPRIMARY) };
    if monitor.is_invalid() {
        return 96;
    }
    let mut x = 0;
    let mut y = 0;
    if unsafe { GetDpiForMonitor(monitor, MONITOR_DPI_TYPE(0), &mut x, &mut y) }.is_ok() {
        x
    } else {
        dpi::dpi_for_monitor(monitor.0 as isize)
    }
}

fn initial_window_rect(owner: HWND, dpi_value: u32) -> (i32, i32, i32, i32) {
    let monitor = unsafe { MonitorFromWindow(owner, MONITOR_DEFAULTTOPRIMARY) };
    let mut monitor_info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let work = if unsafe { GetMonitorInfoW(monitor, &mut monitor_info) }.as_bool() {
        monitor_info.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: unsafe { GetSystemMetrics(SM_CXSCREEN) },
            bottom: unsafe { GetSystemMetrics(SM_CYSCREEN) },
        }
    };
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: dpi::scale(WINDOW_WIDTH, dpi_value),
        bottom: dpi::scale(WINDOW_HEIGHT, dpi_value),
    };
    unsafe {
        AdjustWindowRectEx(
            &mut rect,
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VSCROLL,
            false,
            WINDOW_EX_STYLE(0),
        )
    }
    .ok();
    let mut width = rect.right - rect.left;
    let mut height = rect.bottom - rect.top;
    let work_width = work.right - work.left;
    let work_height = work.bottom - work.top;
    width = width.min((work_width - dpi::scale(24, dpi_value)).max(width / 2));
    height = height.min((work_height - dpi::scale(24, dpi_value)).max(height / 2));
    let x = work.left + (work_width - width).max(0) / 2;
    let y = work.top + (work_height - height).max(0) / 2;
    (x, y, width, height)
}

fn window_state(hwnd: HWND) -> Option<Rc<StateCell<State>>> {
    msg::state_cell(hwnd.0 as isize)
}

/// 从 `WM_DPICHANGED` 的 `wParam` 低 16 位取出新 DPI。
#[doc(hidden)]
#[must_use]
pub fn dpi_from_wparam(wparam: usize) -> u32 {
    (wparam & 0xffff) as u32
}

fn send_fonts_to_children(hwnd: HWND, fonts: FontSet) {
    let mut child = unsafe { GetWindow(hwnd, GW_CHILD) }.unwrap_or_default();
    while !child.is_invalid() {
        let id = unsafe { GetDlgCtrlID(child) };
        let font = match font_role(id) {
            FontRole::Normal => fonts.normal,
            FontRole::Section => fonts.section,
            FontRole::Hint => fonts.hint,
        };
        unsafe {
            SendMessageW(
                child,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            )
        };
        child = unsafe { GetWindow(child, GW_HWNDNEXT) }.unwrap_or_default();
    }
}

fn repaint_window(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn apply_dpi_change(hwnd: HWND, cell: &StateCell<State>, wparam_raw: usize, lparam_raw: isize) {
    let new_dpi = dpi_from_wparam(wparam_raw);
    let old_dpi = cell.with(|state| state.dpi);
    if new_dpi == 0 || new_dpi == old_dpi {
        return;
    }

    // 先在借用外按新 DPI 创建整套字体；任一失败则保持原状。
    let (normal, section, hint) = match (
        create_font(new_dpi, 10, false),
        create_font(new_dpi, 11, true),
        create_font(new_dpi, 9, false),
    ) {
        (Ok(normal), Ok(section), Ok(hint)) => (normal, section, hint),
        (normal, section, hint) => {
            let reasons: Vec<String> = [normal, section, hint]
                .into_iter()
                .filter_map(Result::err)
                .collect();
            crate::logging::warn(&format!(
                "设置窗口切换到 {new_dpi} DPI 时创建字体失败，保持原布局：{}",
                reasons.join("；")
            ));
            return;
        }
    };

    // 先把新字体发给所有子控件，旧字体此时仍由 State 持有、绘制安全。
    let fonts = FontSet {
        normal: HFONT(normal.raw() as *mut c_void),
        section: HFONT(section.raw() as *mut c_void),
        hint: HFONT(hint.raw() as *mut c_void),
    };
    send_fonts_to_children(hwnd, fonts);

    // 短借用：换入新字体并带出旧字体，借用结束后再删除旧字体。
    let (old_normal, old_section, old_hint) = cell.with(|state| {
        (
            std::mem::replace(&mut state.normal_font, normal),
            std::mem::replace(&mut state.section_font, section),
            std::mem::replace(&mut state.hint_font, hint),
        )
    });
    drop(old_normal);
    drop(old_section);
    drop(old_hint);

    // 短借用：记录新 DPI。
    cell.with(|state| state.dpi = new_dpi);

    // 按系统建议矩形调整窗口大小：不改 Z 序、不激活。
    if lparam_raw != 0 {
        // SAFETY: WM_DPICHANGED 的 lParam 指向系统提供的 RECT；在消息处理期间立即按值复制。
        let suggested = unsafe { *(lparam_raw as *const RECT) };
        let width = (suggested.right - suggested.left).max(1);
        let height = (suggested.bottom - suggested.top).max(1);
        // SAFETY: hwnd 是有效的设置窗口句柄；SWP_NOZORDER | SWP_NOACTIVATE 保持 Z 序且不激活。
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                suggested.left,
                suggested.top,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .ok();
    }

    // 滚动位置归零后按新 DPI 重排，最后整窗重绘。
    cell.with(|state| state.scroll_y.set(0));
    relayout(hwnd);
    repaint_window(hwnd);
}

fn dlg_item(hwnd: HWND, id: i32) -> HWND {
    unsafe { GetDlgItem(Some(hwnd), id) }.unwrap_or_default()
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
