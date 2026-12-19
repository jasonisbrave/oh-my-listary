//! GUI 入口与消息循环（SYS lane 实现）。
//!
//! 负责 DPI 感知、单实例互斥量、配置加载、托盘/热键/文件搜索线程的启动与协作。
//!
//! 退出码约定：
//! - `0`：正常退出（含已有实例运行时本实例直接退出）
//! - `2`：启动失败（控制窗口、热键线程、面板创建失败或热键线程启动失败）
//! - `3`：单实例互斥量获取失败（非重复实例错误）
//! - `4`：清理阶段热键线程未能在时限内退出

use std::mem::size_of;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, IDI_APPLICATION, LoadIconW,
    MB_ICONERROR, MB_OK, MSG, MessageBoxW, PM_REMOVE, PeekMessageW, PostQuitMessage,
    TranslateMessage, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_NCDESTROY, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::PCWSTR;

use crate::config::{self, Config, InstanceIdentity};
use crate::filesearch::{FileResults, FileSearchWorker};
use crate::hotkey::{HotkeyOptions, HotkeyThread, parse_hotkey};
use crate::logging;
use crate::messages::{ControlAction, WM_APP_FILE_RESULT, WM_APP_HOTKEY, WM_APP_TRAY, WM_CONTROL};
use crate::single_instance::InstanceLock;
use crate::tray::{Tray, TrayCommand, TrayMenuItem};
use crate::ui::Palette;
use crate::win::dpi;
use crate::win::error::WinError;
use crate::win::msg;

const TRAY_TOOLTIP: &str = "oh-my-listary";
const TRAY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// 托盘回调事件（经 `WM_APP_TRAY` 的 `lParam` 低字传递）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// 左键点击图标：唤出/隐藏面板。
    LeftClick,
    /// 右键或上下文菜单请求：弹出托盘菜单。
    ContextMenu,
    /// 其它事件，忽略。
    Other,
}

/// 将 `WM_APP_TRAY` 的 `lParam` 映射为托盘事件。
///
/// `NOTIFYICON_VERSION_4` 下低字是通知事件，高字是图标 ID，因此只取低 16 位比较。
pub fn tray_event_from_lparam(lparam: isize) -> TrayEvent {
    let event = (lparam as u32) & 0xFFFF;
    match event {
        0x0202 | 0x0400 | 0x0401 => TrayEvent::LeftClick, // WM_LBUTTONUP/NIN_SELECT/NIN_KEYSELECT
        0x007B | 0x0205 => TrayEvent::ContextMenu,        // WM_CONTEXTMENU/WM_RBUTTONUP
        _ => TrayEvent::Other,
    }
}

/// 将 `WM_CONTROL` 的 `wParam` 解析为控制动作。
pub fn control_action_from_wparam(wparam: usize) -> Option<ControlAction> {
    let raw = u32::try_from(wparam).ok()?;
    ControlAction::from_u32(raw)
}

struct Runtime {
    hotkey: Option<HotkeyThread>,
    worker: Option<Arc<FileSearchWorker>>,
    palette: Option<Palette>,
    tray: Option<Tray>,
}

impl Runtime {
    fn new() -> Self {
        Self {
            hotkey: None,
            worker: None,
            palette: None,
            tray: None,
        }
    }
}

struct ControlState {
    config: Config,
    taskbar_created: u32,
    runtime: Runtime,
    menu_open: bool,
}

/// 短暂把面板从窗口状态中取出，调用期间不持有 [`msg::StateCell`] 借用。
struct PaletteLease<'a> {
    cell: &'a msg::StateCell<ControlState>,
    palette: Option<Palette>,
}

impl<'a> PaletteLease<'a> {
    fn take(cell: &'a msg::StateCell<ControlState>) -> Option<Self> {
        let palette = cell.with(|state| state.runtime.palette.take());
        palette.map(|palette| Self {
            cell,
            palette: Some(palette),
        })
    }

    fn palette_mut(&mut self) -> &mut Palette {
        self.palette.as_mut().expect("PaletteLease 必须持有面板")
    }

    fn restore(&mut self) {
        let Some(palette) = self.palette.take() else {
            return;
        };
        if self
            .cell
            .try_with(|state| state.runtime.palette = Some(palette))
            .is_none()
        {
            logging::warn("恢复面板状态失败：控制窗口状态不可用");
        }
    }
}

impl Drop for PaletteLease<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}

/// 短暂把托盘从窗口状态中取出，调用期间不持有 [`msg::StateCell`] 借用。
struct TrayLease<'a> {
    cell: &'a msg::StateCell<ControlState>,
    tray: Option<Tray>,
}

impl<'a> TrayLease<'a> {
    fn take(cell: &'a msg::StateCell<ControlState>) -> Option<Self> {
        let tray = cell.with(|state| state.runtime.tray.take());
        tray.map(|tray| Self {
            cell,
            tray: Some(tray),
        })
    }

    fn tray(&self) -> &Tray {
        self.tray.as_ref().expect("TrayLease 必须持有托盘")
    }

    fn restore(&mut self) {
        let Some(tray) = self.tray.take() else {
            return;
        };
        if self
            .cell
            .try_with(|state| state.runtime.tray = Some(tray))
            .is_none()
        {
            logging::warn("恢复托盘状态失败：控制窗口状态不可用");
        }
    }
}

impl Drop for TrayLease<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}

/// 托盘菜单打开标志的 Drop 守卫；即使弹出菜单期间 panic 也会复位，避免菜单永久锁死。
struct MenuOpenGuard<'a> {
    cell: &'a msg::StateCell<ControlState>,
    active: bool,
}

impl MenuOpenGuard<'_> {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for MenuOpenGuard<'_> {
    fn drop(&mut self) {
        if self.active
            && self
                .cell
                .try_with(|state| state.menu_open = false)
                .is_none()
        {
            logging::warn("恢复托盘菜单状态失败：控制窗口状态不可用");
        }
    }
}

/// 启动应用并返回退出码（不会主动注册 Ctrl+G，也不在本层安装全局键盘钩子）。
pub fn run() -> i32 {
    let _ = dpi::enable_awareness();

    let data_dir = config::data_dir();
    // 日志初始化失败时保持静默后缀，不阻塞启动。
    let _ = logging::init(&data_dir);

    let config = Config::load();
    let (hotkey, hotkey_error) = hotkey_options(&config);
    if let Some(error) = hotkey_error {
        logging::error(&error);
    } else if config.hotkey.trim().is_empty() {
        logging::info("配置中的热键为空，本次不注册全局热键");
    }
    let identity = config::instance_identity();

    let lock = match InstanceLock::acquire(&identity) {
        Ok(lock) => lock,
        Err(err) => {
            if err.is_win32(ERROR_ALREADY_EXISTS.0) {
                logging::info("已有 oh-my-listary 实例在运行，本实例退出");
                return 0;
            }
            logging::error(&format!("获取单实例互斥量失败：{err}"));
            return 3;
        }
    };

    let code = run_instance(&identity, &config, hotkey);
    drop(lock);
    code
}

/// 从配置解析热键选项（纯函数，不注册热键、不记日志）。
///
/// - `hotkey` 为空白 → 不注册全局热键；
/// - 合法规格 → 注册对应热键；
/// - 非法规格 → 不注册，并返回包含原值与原因的文本，由启动流程记错误日志。
pub fn hotkey_options(config: &Config) -> (HotkeyOptions, Option<String>) {
    let setting = config.hotkey.trim();
    let (hotkey, error) = if setting.is_empty() {
        (None, None)
    } else {
        match parse_hotkey(setting) {
            Ok(parsed) => (Some(parsed), None),
            Err(reason) => (
                None,
                Some(format!(
                    "热键配置无效（{}）：{reason}；本次不注册全局热键",
                    config.hotkey
                )),
            ),
        }
    };
    let options = HotkeyOptions {
        hotkey,
        double_ctrl: config.double_ctrl,
        double_ctrl_ms: config.double_ctrl_ms,
    };
    (options, error)
}

fn run_instance(identity: &InstanceIdentity, config: &Config, hotkey: HotkeyOptions) -> i32 {
    let taskbar_created = msg::register_window_message("TaskbarCreated");

    let control_hwnd = match create_control_window(&identity.window_class, &identity.window_title) {
        Ok(hwnd) => hwnd,
        Err(err) => {
            logging::error(&format!("创建控制窗口失败：{err}"));
            return 2;
        }
    };

    let mut runtime = Runtime::new();

    if hotkey.double_ctrl || hotkey.hotkey.is_some() {
        let hotkey_thread = HotkeyThread::start(hotkey, control_hwnd);
        if let Err(err) = hotkey_thread.wait_ready(Duration::from_secs(3)) {
            let message = format!("热键初始化失败：{err}");
            logging::error(&message);
            show_message_box(&message);
            runtime.hotkey = Some(hotkey_thread);
            let timed_out = cleanup_runtime(&mut runtime, control_hwnd);
            return if timed_out { 4 } else { 2 };
        }
        runtime.hotkey = Some(hotkey_thread);
    }

    runtime.tray = create_tray(control_hwnd);

    let worker = Arc::new(FileSearchWorker::new(control_hwnd));
    runtime.worker = Some(Arc::clone(&worker));
    match Palette::new(control_hwnd, config, worker) {
        Ok(palette) => runtime.palette = Some(palette),
        Err(err) => {
            let message = format!("创建面板失败：{err}");
            logging::error(&message);
            show_message_box(&message);
            let timed_out = cleanup_runtime(&mut runtime, control_hwnd);
            return if timed_out { 4 } else { 2 };
        }
    }

    let _state_ptr = msg::install_state::<ControlState>(
        control_hwnd,
        ControlState {
            config: config.clone(),
            taskbar_created,
            runtime,
            menu_open: false,
        },
    );

    let mut msg = MSG::default();
    let mut loop_failed = false;
    loop {
        // SAFETY: `msg` 是有效可写缓冲区；`None` 表示获取当前线程的窗口消息。
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 == 0 {
            break;
        }
        if result.0 == -1 {
            let err = WinError::last();
            logging::error(&format!("主消息循环失败：{err}"));
            loop_failed = true;
            break;
        }
        // SAFETY: `msg` 由 `GetMessageW` 填充；转换和分发只读取该结构。
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let timed_out = match msg::state_cell::<ControlState>(control_hwnd) {
        Some(cell) => cleanup_state(&cell, control_hwnd),
        None => {
            logging::error("退出清理时控制窗口状态不可用，跳过资源清理");
            destroy_control_window(control_hwnd);
            false
        }
    };

    if timed_out {
        4
    } else if loop_failed {
        2
    } else {
        0
    }
}

fn create_control_window(class_name: &str, title: &str) -> Result<isize, WinError> {
    // SAFETY: `GetModuleHandleW(None)` 获取当前进程主模块句柄，无指针参数。
    let module = unsafe { GetModuleHandleW(None) }?;
    let instance = HINSTANCE(module.0);
    let class_wide = msg::wide(class_name);
    let title_wide = msg::wide(title);

    let window_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(control_wnd_proc),
        hInstance: instance,
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };
    msg::register_class(&window_class)?;

    // SAFETY: 类名、标题均为有效 NUL 结尾 UTF-16 缓冲；控制窗口是不可见的普通顶层窗口。
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_wide.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }?;
    Ok(hwnd.0 as isize)
}

fn create_tray(control_hwnd: isize) -> Option<Tray> {
    // SAFETY: `LoadIconW(None, IDI_APPLICATION)` 加载系统共享的默认应用图标。
    let hicon_raw = match unsafe { LoadIconW(None, IDI_APPLICATION) } {
        Ok(icon) => icon.0 as isize,
        Err(err) => {
            logging::warn(&format!("加载默认托盘图标失败：{err}"));
            0
        }
    };

    let mut last_error = String::new();
    for attempt in 0..=TRAY_RETRY_DELAYS.len() {
        match Tray::new(control_hwnd, TRAY_TOOLTIP, hicon_raw) {
            Ok(tray) => return Some(tray),
            Err(err) => {
                last_error = err;
                if let Some(delay) = TRAY_RETRY_DELAYS.get(attempt) {
                    logging::warn(&format!(
                        "添加托盘图标失败：{last_error}；{}ms 后重试",
                        delay.as_millis()
                    ));
                    thread::sleep(*delay);
                }
            }
        }
    }
    logging::error(&format!("添加托盘图标失败：{last_error}"));
    None
}

fn show_message_box(text: &str) {
    let text_wide = msg::wide(text);
    let caption_wide = msg::wide("oh-my-listary");
    // SAFETY: 文本和标题均为有效 NUL 结尾 UTF-16 缓冲，`None` 表示无父窗口。
    let _ = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text_wide.as_ptr()),
            PCWSTR(caption_wide.as_ptr()),
            MB_OK | MB_ICONERROR,
        )
    };
}

fn post_quit_message(code: i32) {
    // SAFETY: `PostQuitMessage` 仅向当前线程消息队列投递 WM_QUIT，无指针参数。
    unsafe { PostQuitMessage(code) };
}

fn cleanup_runtime(runtime: &mut Runtime, control_hwnd: isize) -> bool {
    cleanup_parts(
        runtime.hotkey.take(),
        runtime.worker.take(),
        runtime.palette.take(),
        runtime.tray.take(),
        control_hwnd,
    )
}

fn cleanup_state(cell: &msg::StateCell<ControlState>, control_hwnd: isize) -> bool {
    let (hotkey, worker, palette, tray) = cell.with(|state| {
        (
            state.runtime.hotkey.take(),
            state.runtime.worker.take(),
            state.runtime.palette.take(),
            state.runtime.tray.take(),
        )
    });
    cleanup_parts(hotkey, worker, palette, tray, control_hwnd)
}

fn cleanup_parts(
    hotkey: Option<HotkeyThread>,
    worker: Option<Arc<FileSearchWorker>>,
    palette: Option<Palette>,
    tray: Option<Tray>,
    control_hwnd: isize,
) -> bool {
    let mut timed_out = false;

    if let Some(mut hotkey) = hotkey
        && !hotkey.stop_timeout(Duration::from_secs(3))
    {
        logging::error("退出时热键线程未在 3 秒内退出");
        timed_out = true;
        // 超时后不再让 Drop 重复等待同一线程；进程即将退出，句柄交由系统回收。
        std::mem::forget(hotkey);
    }
    if let Some(worker) = worker {
        worker.stop();
    }
    if let Some(palette) = palette {
        palette.destroy();
    }
    if let Some(tray) = tray {
        tray.remove();
    }

    drain_file_results();
    destroy_control_window(control_hwnd);

    timed_out
}

fn destroy_control_window(control_hwnd: isize) {
    if control_hwnd == 0 {
        return;
    }
    // SAFETY: `control_hwnd` 是本进程创建的控制窗口；重复销毁由错误路径忽略。
    if let Err(err) = unsafe { DestroyWindow(msg::hwnd(control_hwnd)) } {
        logging::warn(&format!("销毁控制窗口失败：{err}"));
    }
}

fn drain_file_results() {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` 是有效可写缓冲区；只取出本模块投递的 WM_APP_FILE_RESULT。
        let has_message = unsafe {
            PeekMessageW(
                &mut msg,
                None,
                WM_APP_FILE_RESULT,
                WM_APP_FILE_RESULT,
                PM_REMOVE,
            )
        }
        .as_bool();
        if !has_message {
            break;
        }
        let lparam = msg.lParam.0;
        if lparam != 0 {
            // SAFETY: 与 `WM_APP_FILE_RESULT` 处理相同，每个结果对象只释放一次。
            drop(unsafe { Box::from_raw(lparam as *mut FileResults) });
        }
    }
}

fn request_toggle(cell: &msg::StateCell<ControlState>) {
    let Some(mut lease) = PaletteLease::take(cell) else {
        return;
    };
    let config = cell.with(|state| state.config.clone());
    lease.palette_mut().toggle(&config);
}

fn request_exit() {
    post_quit_message(0);
}

fn tray_menu_items() -> Vec<TrayMenuItem> {
    vec![
        TrayMenuItem {
            cmd: TrayCommand::Toggle,
            label: "唤出面板".to_string(),
            checked: false,
            r#default: false,
        },
        TrayMenuItem {
            cmd: TrayCommand::Exit,
            label: "退出".to_string(),
            checked: false,
            r#default: false,
        },
    ]
}

fn open_tray_menu(cell: &msg::StateCell<ControlState>, control_hwnd: isize) {
    let Some(items) = cell.with(|state| {
        if state.menu_open || state.runtime.tray.is_none() {
            return None;
        }
        state.menu_open = true;
        Some(tray_menu_items())
    }) else {
        return;
    };

    let mut guard = MenuOpenGuard { cell, active: true };
    let command = Tray::pick_menu(control_hwnd, &items);
    cell.with(|state| {
        state.menu_open = false;
    });
    guard.disarm();

    match command {
        Some(TrayCommand::Toggle) => request_toggle(cell),
        Some(TrayCommand::Exit) => request_exit(),
        _ => {}
    }
}

fn handle_control_message(
    cell: &msg::StateCell<ControlState>,
    control_hwnd: isize,
    msg_id: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    let taskbar_created = cell.with(|state| state.taskbar_created);
    match msg_id {
        WM_CONTROL => {
            match control_action_from_wparam(wparam) {
                Some(ControlAction::Toggle) => request_toggle(cell),
                Some(ControlAction::Exit) => request_exit(),
                // Settings/Pause/Resume/ToggleAutostart/RebuildIndex 由后续 Pass 接入。
                _ => {}
            }
            0
        }
        WM_APP_HOTKEY => {
            request_toggle(cell);
            0
        }
        WM_APP_TRAY => {
            match tray_event_from_lparam(lparam) {
                TrayEvent::LeftClick => request_toggle(cell),
                TrayEvent::ContextMenu => open_tray_menu(cell, control_hwnd),
                TrayEvent::Other => {}
            }
            0
        }
        WM_APP_FILE_RESULT => {
            if lparam == 0 {
                return 0;
            }
            // SAFETY: `WM_APP_FILE_RESULT` 的 `lParam` 是 `FileSearchWorker` 用
            // `Box::into_raw(FileResults)` 产生的唯一所有权指针，每条消息只消费一次。
            // `results` 即 RAII 守卫：未交给面板或面板调用 panic 时都会在离开作用域时释放。
            let results = unsafe { Box::from_raw(lparam as *mut FileResults) };
            if let Some(mut lease) = PaletteLease::take(cell) {
                lease.palette_mut().on_file_results(*results);
            }
            0
        }
        WM_CLOSE | WM_DESTROY => {
            request_exit();
            0
        }
        WM_NCDESTROY => {
            // 取回并释放控制状态；若队列里仍有未释放的文件结果指针，照旧释放。
            let state = msg::take_state::<ControlState>(control_hwnd);
            drain_file_results();
            let result = msg::default_proc(control_hwnd, msg_id, wparam, lparam);
            drop(state);
            result
        }
        _ if msg_id == taskbar_created => {
            if let Some(lease) = TrayLease::take(cell)
                && !lease.tray().re_add()
            {
                logging::warn("TaskbarCreated 后重新添加托盘图标失败");
            }
            0
        }
        _ => msg::default_proc(control_hwnd, msg_id, wparam, lparam),
    }
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg_id: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let raw = hwnd.0 as isize;
    LRESULT(msg::dispatch::<ControlState>(
        raw,
        msg_id,
        wparam.0,
        lparam.0,
        |cell, msg_id, wparam, lparam| handle_control_message(cell, raw, msg_id, wparam, lparam),
    ))
}
