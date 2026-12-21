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
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, IDI_APPLICATION, KillTimer,
    LoadIconW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PM_REMOVE, PeekMessageW, PostQuitMessage,
    SetTimer, TranslateMessage, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_NCDESTROY, WM_TIMER,
    WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};
use windows::core::PCWSTR;

use crate::autostart;
use crate::config::{self, Config, InstanceIdentity};
use crate::everything::EverythingClient;
use crate::filesearch::{FileResults, FileSearchWorker};
use crate::hotkey::{HotkeyError, HotkeyOptions, HotkeyThread, parse_hotkey};
use crate::index_service::{IndexService, ServiceStatus};
use crate::logging;
use crate::messages::{
    ControlAction, WM_APP_FILE_RESULT, WM_APP_HOTKEY, WM_APP_PROBE_RESULT, WM_APP_TRAY, WM_CONTROL,
};
use crate::single_instance::InstanceLock;
use crate::tray::{Tray, TrayCommand, TrayMenuItem};
use crate::ui::Palette;
use crate::ui::settings::{SettingsDialog, SettingsHooks};
use crate::win::dpi;
use crate::win::error::WinError;
use crate::win::msg;

const TRAY_TOOLTIP: &str = "oh-my-listary";
const TRAY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// 索引扫描期间每秒刷新托盘提示的定时器 ID。
const TIMER_TRAY_TIP: usize = 1;
const TIP_REFRESH_INTERVAL_MS: u32 = 1000;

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

/// 规范化文件搜索模式；未知值按 `auto` 处理。
pub fn normalize_file_search_mode(mode: &str) -> &str {
    match mode {
        "builtin" => "builtin",
        "everything" => "everything",
        _ => "auto",
    }
}

/// 文件搜索模式切换时需要执行的索引服务动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeChange {
    /// 启用自建索引。
    Activate,
    /// 停用自建索引。
    Deactivate,
    /// 自动模式：探测 Everything，运行则停用，否则启用。
    CheckEverything,
}

/// 新旧配置对比后的执行计划。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApplyPlan {
    /// 热键相关设置发生变化，需要重启热键线程（暂停时除外）。
    pub hotkey_changed: bool,
    /// 面板外观相关设置发生变化。
    pub appearance_changed: bool,
    /// 自建索引配置（根目录/排除项）发生变化。
    pub builtin_changed: bool,
    /// 文件搜索模式变化时需要执行的索引动作。
    pub mode_change: Option<ModeChange>,
}

/// 比较新旧配置，得出保存设置时需要做的动作。
pub fn plan_apply(old: &Config, new: &Config) -> ApplyPlan {
    let hotkey_changed = old.hotkey.trim() != new.hotkey.trim()
        || old.double_ctrl != new.double_ctrl
        || old.double_ctrl_ms != new.double_ctrl_ms;
    let appearance_changed = old.font_size != new.font_size
        || old.show_process != new.show_process
        || old.width != new.width
        || old.topmost != new.topmost
        || old.theme != new.theme;
    let builtin_changed = old.file_search.builtin != new.file_search.builtin;
    let old_mode = normalize_file_search_mode(&old.file_search.mode);
    let new_mode = normalize_file_search_mode(&new.file_search.mode);
    let mode_change = if old_mode == new_mode {
        None
    } else {
        match new_mode {
            "builtin" => Some(ModeChange::Activate),
            "everything" => Some(ModeChange::Deactivate),
            _ => Some(ModeChange::CheckEverything),
        }
    };
    ApplyPlan {
        hotkey_changed,
        appearance_changed,
        builtin_changed,
        mode_change,
    }
}

/// 千分位格式化整数（与 Python `f"{value:,}"` 一致）。
pub fn format_count(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3 + 1);
    if value < 0 {
        out.push('-');
    }
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (len - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 拼接托盘提示：暂停时只显示基础提示；`index_status` 为已格式化的索引行。
pub fn tray_tip_text(paused: bool, index_status: Option<&str>) -> String {
    let base = if paused {
        "oh-my-listary（已暂停）"
    } else {
        "oh-my-listary"
    };
    if paused {
        return base.to_string();
    }
    match index_status {
        Some(line) if !line.is_empty() => format!("{base}\n{line}"),
        _ => base.to_string(),
    }
}

/// 根据索引服务状态生成托盘提示（对应 Python `_tray_tip`）。
pub fn tray_tip_for_status(paused: bool, status: Option<&ServiceStatus>) -> String {
    let line = status.filter(|s| s.scanning || s.active).map(|s| {
        let count = format_count(s.entries.max(0));
        if s.scanning {
            format!("文件索引：扫描中 {count} 项")
        } else {
            format!("文件索引：{count} 项")
        }
    });
    tray_tip_text(paused, line.as_deref())
}

/// 设置窗口文件搜索区显示的索引状态文本（对应 Python `_index_status_text`）。
pub fn index_status_text(status: Option<&ServiceStatus>) -> String {
    match status {
        None => "自建索引：未启用".to_string(),
        Some(status) => {
            let entries = status.entries.max(0);
            if status.scanning {
                format!("自建索引：扫描中 {} 项", format_count(entries))
            } else if status.active || entries > 0 {
                format!("自建索引：{} 项", format_count(entries))
            } else {
                "自建索引：未启用".to_string()
            }
        }
    }
}

fn plain_item(cmd: TrayCommand, label: &str, checked: bool) -> TrayMenuItem {
    TrayMenuItem {
        cmd,
        label: label.to_string(),
        checked,
        r#default: false,
    }
}

/// 生成托盘菜单项（顺序与 Python `_show_tray_menu` 一致）。
pub fn tray_menu_items(
    paused: bool,
    autostart_enabled: bool,
    file_search_mode: &str,
) -> Vec<TrayMenuItem> {
    let mut items = vec![
        plain_item(TrayCommand::Toggle, "唤出面板", false),
        if paused {
            plain_item(TrayCommand::Resume, "恢复热键", false)
        } else {
            plain_item(TrayCommand::Pause, "暂停热键", false)
        },
        plain_item(TrayCommand::ToggleAutostart, "开机自启", autostart_enabled),
        // 空标签在 `Tray::pick_menu` 中渲染为分隔线。
        plain_item(TrayCommand::EditConfig, "", false),
        plain_item(TrayCommand::Settings, "设置…", false),
    ];
    if normalize_file_search_mode(file_search_mode) != "everything" {
        items.push(plain_item(TrayCommand::RebuildIndex, "重建文件索引", false));
    }
    items.push(plain_item(TrayCommand::Exit, "退出", false));
    items
}

/// 热键错误详情（对应 Python `_hotkey_error_text`）。
pub fn hotkey_error_text(reason: &str, config: &Config) -> String {
    format!(
        "{reason}；热键 {}；配置文件：{}；可能被其他程序占用，或已有 oh-my-listary 实例在运行",
        config.hotkey,
        config::config_path().display()
    )
}

struct Runtime {
    hotkey: Option<HotkeyThread>,
    worker: Option<Arc<FileSearchWorker>>,
    index_service: Option<Arc<IndexService>>,
    settings: Option<SettingsDialog>,
    palette: Option<Palette>,
    tray: Option<Tray>,
}

impl Runtime {
    fn new() -> Self {
        Self {
            hotkey: None,
            worker: None,
            index_service: None,
            settings: None,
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
    paused: bool,
    control_hwnd: isize,
    shutting_down: bool,
    last_index_scanning: bool,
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

    let data_dir = config::data_dir();
    let service = Arc::new(IndexService::new(&config.file_search.builtin, &data_dir));
    runtime.index_service = Some(Arc::clone(&service));
    worker.set_index_service(Some(Arc::clone(&service)));
    if let Err(err) = service.start() {
        report_error(&format!("启动文件索引失败：{err}"));
    }
    let mode = normalize_file_search_mode(&config.file_search.mode);
    if mode == "builtin" {
        if let Err(err) = service.activate() {
            report_error(&format!("启用文件索引失败：{err}"));
        }
    } else if mode == "auto" {
        spawn_everything_probe(control_hwnd);
    }

    match Palette::new(control_hwnd, config, Arc::clone(&worker)) {
        Ok(mut palette) => {
            palette.set_index_activity_hook(Some(Arc::new(move || {
                on_palette_index_activity(control_hwnd);
            })));
            runtime.palette = Some(palette);
        }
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
            paused: false,
            control_hwnd,
            shutting_down: false,
            last_index_scanning: false,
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

fn report_error(text: &str) {
    logging::error(text);
    show_message_box(text);
}

fn post_quit_message(code: i32) {
    // SAFETY: `PostQuitMessage` 仅向当前线程消息队列投递 WM_QUIT，无指针参数。
    unsafe { PostQuitMessage(code) };
}

fn cleanup_runtime(runtime: &mut Runtime, control_hwnd: isize) -> bool {
    cleanup_parts(
        runtime.hotkey.take(),
        runtime.worker.take(),
        runtime.index_service.take(),
        runtime.settings.take(),
        runtime.palette.take(),
        runtime.tray.take(),
        control_hwnd,
    )
}

fn cleanup_state(cell: &msg::StateCell<ControlState>, control_hwnd: isize) -> bool {
    let (hotkey, worker, service, settings, palette, tray) = cell.with(|state| {
        (
            state.runtime.hotkey.take(),
            state.runtime.worker.take(),
            state.runtime.index_service.take(),
            state.runtime.settings.take(),
            state.runtime.palette.take(),
            state.runtime.tray.take(),
        )
    });
    cleanup_parts(
        hotkey,
        worker,
        service,
        settings,
        palette,
        tray,
        control_hwnd,
    )
}

#[allow(clippy::too_many_arguments)]
fn cleanup_parts(
    hotkey: Option<HotkeyThread>,
    worker: Option<Arc<FileSearchWorker>>,
    service: Option<Arc<IndexService>>,
    settings: Option<SettingsDialog>,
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
    if let Some(service) = service {
        service.shutdown();
    }
    if let Some(settings) = settings {
        settings.close();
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

fn request_exit(cell: &msg::StateCell<ControlState>) {
    cell.with(|state| state.shutting_down = true);
    post_quit_message(0);
}

fn stop_runtime_hotkey(hotkey: Option<HotkeyThread>) {
    if let Some(mut hotkey) = hotkey
        && !hotkey.stop_timeout(Duration::from_secs(2))
    {
        logging::error("停止热键线程超时（2 秒）");
        std::mem::forget(hotkey);
    }
}

fn request_pause(cell: &msg::StateCell<ControlState>) {
    if cell.with(|state| state.paused) {
        return;
    }
    let hotkey = cell.with(|state| {
        state.paused = true;
        state.runtime.hotkey.take()
    });
    stop_runtime_hotkey(hotkey);
    logging::info("已暂停全局热键");
    refresh_tray_tip(cell);
}

fn request_resume(cell: &msg::StateCell<ControlState>) {
    if !cell.with(|state| state.paused) {
        return;
    }
    let (config, control_hwnd) = cell.with(|state| (state.config.clone(), state.control_hwnd));
    match start_hotkey_for(control_hwnd, &config) {
        Ok(thread) => {
            cell.with(|state| {
                state.runtime.hotkey = thread;
                state.paused = false;
            });
            logging::info("已恢复全局热键");
        }
        Err(message) => report_error(&message),
    }
    refresh_tray_tip(cell);
}

/// 启动热键线程并等待就绪；返回 `Ok(None)` 表示配置未启用任何热键。
fn start_hotkey_for(control_hwnd: isize, config: &Config) -> Result<Option<HotkeyThread>, String> {
    let (options, parse_error) = hotkey_options(config);
    if let Some(error) = parse_error {
        return Err(hotkey_error_text(&error, config));
    }
    if !options.double_ctrl && options.hotkey.is_none() {
        return Ok(None);
    }
    let mut thread = HotkeyThread::start(options, control_hwnd);
    match thread.wait_ready(Duration::from_secs(5)) {
        Ok(()) => Ok(Some(thread)),
        Err(err) => {
            if !thread.stop_timeout(Duration::from_secs(2)) {
                std::mem::forget(thread);
            }
            let reason = match err {
                HotkeyError::Timeout => "热键注册线程未能在 5 秒内就绪".to_string(),
                other => format!("热键注册失败：{other}"),
            };
            Err(hotkey_error_text(&reason, config))
        }
    }
}

fn tray_status(service: Option<&Arc<IndexService>>) -> Option<ServiceStatus> {
    let service = service?;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| service.status())) {
        Ok(status) => Some(status),
        Err(_) => {
            logging::warn("读取索引服务状态失败，忽略本次托盘提示刷新");
            None
        }
    }
}

fn everything_available() -> bool {
    EverythingClient::new().is_available()
}

fn spawn_everything_probe(control_hwnd: isize) {
    let result = thread::Builder::new()
        .name("oml-everything-probe".to_string())
        .spawn(move || {
            let available = everything_available();
            if !msg::post_message(control_hwnd, WM_APP_PROBE_RESULT, usize::from(available), 0) {
                logging::warn("投递 Everything 探测结果失败");
            }
        });
    if let Err(err) = result {
        logging::error(&format!("启动 Everything 探测线程失败：{err}"));
    }
}

/// 刷新托盘提示；扫描进行中时启动每秒定时器，扫描结束后停止。
fn refresh_tray_tip(cell: &msg::StateCell<ControlState>) {
    let (control_hwnd, paused, service, has_tray) = cell.with(|state| {
        (
            state.control_hwnd,
            state.paused,
            state.runtime.index_service.clone(),
            !state.shutting_down && state.runtime.tray.is_some(),
        )
    });
    let status = tray_status(service.as_ref());
    let scanning = status.as_ref().is_some_and(|s| s.scanning);
    let tip = tray_tip_for_status(paused, status.as_ref());
    if let Some(lease) = TrayLease::take(cell)
        && !lease.tray().set_tooltip(&tip)
    {
        logging::warn("更新托盘提示失败");
    }
    if control_hwnd != 0 {
        // SAFETY: 控制窗口属于当前线程；定时器 ID 固定且只用于刷新提示。
        let _ = unsafe { KillTimer(Some(msg::hwnd(control_hwnd)), TIMER_TRAY_TIP) };
        if !paused && scanning && has_tray {
            // SAFETY: 同上；`SetTimer` 在窗口销毁时自动清除。
            unsafe {
                SetTimer(
                    Some(msg::hwnd(control_hwnd)),
                    TIMER_TRAY_TIP,
                    TIP_REFRESH_INTERVAL_MS,
                    None,
                );
            }
        }
    }
}

/// 面板以自建索引返回结果时由面板钩子调用（对应 Python `_on_palette_index_activity`）。
fn on_palette_index_activity(control_hwnd: isize) {
    let Some(cell) = msg::state_cell::<ControlState>(control_hwnd) else {
        return;
    };
    let (service, last_scanning) = cell.with(|state| {
        (
            state.runtime.index_service.clone(),
            state.last_index_scanning,
        )
    });
    let status = tray_status(service.as_ref());
    let scanning = status.as_ref().is_some_and(|s| s.scanning);
    if scanning == last_scanning {
        return;
    }
    cell.with(|state| state.last_index_scanning = scanning);
    refresh_tray_tip(&cell);
}

fn apply_palette_config(cell: &msg::StateCell<ControlState>, config: &Config) {
    let worker = cell.with(|state| state.runtime.worker.clone());
    let Some(worker) = worker else {
        return;
    };
    if let Some(mut lease) = PaletteLease::take(cell) {
        lease.palette_mut().apply_settings(config, worker);
    }
}

/// 对应 Python `_apply_file_search_changes`：按配置差异重配/启用/停用索引服务。
fn apply_file_search_changes(
    cell: &msg::StateCell<ControlState>,
    old: &Config,
    new: &Config,
) -> Result<(), String> {
    let plan = plan_apply(old, new);
    let service = cell.with(|state| state.runtime.index_service.clone());
    let Some(service) = service else {
        refresh_tray_tip(cell);
        return Ok(());
    };
    let mut first_error: Option<String> = None;
    if plan.builtin_changed
        && let Err(err) = service.reconfigure(&new.file_search.builtin)
    {
        let message = format!("更新文件索引设置失败：{err}");
        logging::error(&message);
        first_error = Some(message);
    }
    if let Some(change) = plan.mode_change {
        let result = match change {
            ModeChange::Activate => service.activate(),
            ModeChange::Deactivate => {
                service.deactivate();
                Ok(())
            }
            ModeChange::CheckEverything => {
                if everything_available() {
                    service.deactivate();
                    Ok(())
                } else {
                    service.activate()
                }
            }
        };
        if let Err(err) = result {
            let message = format!("切换文件搜索模式失败：{err}");
            logging::error(&message);
            if first_error.is_none() {
                first_error = Some(message);
            }
        }
    }
    refresh_tray_tip(cell);
    match first_error {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

fn rollback_settings(
    cell: &msg::StateCell<ControlState>,
    old_config: &Config,
    new_config: &Config,
    hotkey_changed: bool,
    file_search_applied: bool,
    message: String,
) -> String {
    let mut message = message;
    if hotkey_changed {
        let current = cell.with(|state| state.runtime.hotkey.take());
        stop_runtime_hotkey(current);
        let control_hwnd = cell.with(|state| state.control_hwnd);
        match start_hotkey_for(control_hwnd, old_config) {
            Ok(thread) => {
                cell.with(|state| state.runtime.hotkey = thread);
            }
            Err(err) => message.push_str(&format!("；恢复原热键失败：{err}")),
        }
    }
    if file_search_applied && let Err(err) = apply_file_search_changes(cell, new_config, old_config)
    {
        message.push_str(&format!("；恢复文件索引设置失败：{err}"));
    }
    apply_palette_config(cell, old_config);
    logging::error(&message);
    refresh_tray_tip(cell);
    message
}

/// 保存设置（对应 Python `save_settings`）：按计划应用、写入配置，失败时回滚。
fn save_settings(cell: &msg::StateCell<ControlState>, new_config: &Config) -> Result<(), String> {
    let old_config = cell.with(|state| state.config.clone());
    let plan = plan_apply(&old_config, new_config);
    let paused = cell.with(|state| state.paused);
    let file_search_changed = plan.builtin_changed || plan.mode_change.is_some();

    apply_palette_config(cell, new_config);

    if let Err(message) = apply_file_search_changes(cell, &old_config, new_config) {
        let message = rollback_settings(
            cell,
            &old_config,
            new_config,
            false,
            file_search_changed,
            message,
        );
        return Err(message);
    }

    let mut hotkey_restarted = false;
    if plan.hotkey_changed && !paused {
        let old_hotkey = cell.with(|state| state.runtime.hotkey.take());
        stop_runtime_hotkey(old_hotkey);
        hotkey_restarted = true;
        let control_hwnd = cell.with(|state| state.control_hwnd);
        match start_hotkey_for(control_hwnd, new_config) {
            Ok(thread) => {
                cell.with(|state| state.runtime.hotkey = thread);
            }
            Err(message) => {
                let message = rollback_settings(
                    cell,
                    &old_config,
                    new_config,
                    hotkey_restarted,
                    file_search_changed,
                    message,
                );
                return Err(message);
            }
        }
    }

    if let Err(err) = new_config.save() {
        let message = format!("保存配置失败：{err}");
        let message = rollback_settings(
            cell,
            &old_config,
            new_config,
            hotkey_restarted,
            file_search_changed,
            message,
        );
        return Err(message);
    }

    cell.with(|state| state.config = new_config.clone());
    logging::info("设置已保存");
    refresh_tray_tip(cell);
    Ok(())
}

fn settings_hooks(control_hwnd: isize) -> SettingsHooks {
    let status_hwnd = control_hwnd;
    SettingsHooks {
        save: Arc::new(move |new_config: &Config| {
            let Some(cell) = msg::state_cell::<ControlState>(control_hwnd) else {
                return Err("控制窗口状态不可用".to_string());
            };
            save_settings(&cell, new_config)
        }),
        rebuild_index: Arc::new(move || {
            let Some(cell) = msg::state_cell::<ControlState>(control_hwnd) else {
                return;
            };
            rebuild_index(&cell);
        }),
        index_status: Arc::new(move || {
            let status = msg::state_cell::<ControlState>(status_hwnd)
                .and_then(|cell| {
                    cell.try_with(|state| state.runtime.index_service.clone())
                        .flatten()
                })
                .and_then(|service| tray_status(Some(&service)));
            index_status_text(status.as_ref())
        }),
    }
}

fn open_settings(cell: &msg::StateCell<ControlState>) {
    let existing = cell.with(|state| state.runtime.settings.take());
    if let Some(dialog) = existing
        && dialog.is_open()
    {
        dialog.focus();
        if cell
            .try_with(|state| state.runtime.settings = Some(dialog))
            .is_none()
        {
            logging::warn("恢复设置窗口状态失败：控制窗口状态不可用");
        }
        return;
    }
    let (config, control_hwnd) = cell.with(|state| (state.config.clone(), state.control_hwnd));
    let hooks = settings_hooks(control_hwnd);
    match SettingsDialog::open(control_hwnd, &config, hooks) {
        Ok(dialog) => {
            if cell
                .try_with(|state| state.runtime.settings = Some(dialog))
                .is_none()
            {
                logging::warn("保存设置窗口状态失败：控制窗口状态不可用");
            }
        }
        Err(err) => report_error(&format!("打开设置窗口失败：{err}")),
    }
}

fn rebuild_index(cell: &msg::StateCell<ControlState>) {
    let service = cell.with(|state| state.runtime.index_service.clone());
    let Some(service) = service else {
        return;
    };
    if let Err(err) = service.rebuild() {
        report_error(&format!("重建文件索引失败：{err}"));
        return;
    }
    refresh_tray_tip(cell);
}

fn toggle_autostart(cell: &msg::StateCell<ControlState>) {
    let enabled = match autostart::is_enabled() {
        Ok(current) => !current,
        Err(err) => {
            report_error(&format!("更新开机自启失败：{err}"));
            return;
        }
    };
    match autostart::set_enabled(enabled) {
        Ok(()) => {
            if enabled {
                logging::info("已开启开机自启");
            } else {
                logging::info("已关闭开机自启");
            }
            refresh_tray_tip(cell);
        }
        Err(err) => report_error(&format!("更新开机自启失败：{err}")),
    }
}

fn open_tray_menu(cell: &msg::StateCell<ControlState>, control_hwnd: isize) {
    let autostart_enabled = match autostart::is_enabled() {
        Ok(enabled) => enabled,
        Err(err) => {
            logging::warn(&format!("读取开机自启状态失败：{err}"));
            false
        }
    };
    let Some(items) = cell.with(|state| {
        if state.menu_open || state.runtime.tray.is_none() {
            return None;
        }
        state.menu_open = true;
        let mode = normalize_file_search_mode(&state.config.file_search.mode);
        Some(tray_menu_items(state.paused, autostart_enabled, mode))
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
        Some(TrayCommand::Pause) => request_pause(cell),
        Some(TrayCommand::Resume) => request_resume(cell),
        Some(TrayCommand::ToggleAutostart) => toggle_autostart(cell),
        Some(TrayCommand::Settings) => open_settings(cell),
        Some(TrayCommand::RebuildIndex) => rebuild_index(cell),
        Some(TrayCommand::Exit) => request_exit(cell),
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
                Some(ControlAction::Exit) => request_exit(cell),
                Some(ControlAction::Settings) => open_settings(cell),
                Some(ControlAction::Pause) => request_pause(cell),
                Some(ControlAction::Resume) => request_resume(cell),
                Some(ControlAction::ToggleAutostart) => toggle_autostart(cell),
                Some(ControlAction::RebuildIndex) => rebuild_index(cell),
                None => {}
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
        WM_APP_PROBE_RESULT => {
            let available = wparam != 0;
            let (service, shutting_down, mode) = cell.with(|state| {
                (
                    state.runtime.index_service.clone(),
                    state.shutting_down,
                    normalize_file_search_mode(&state.config.file_search.mode).to_string(),
                )
            });
            if !shutting_down {
                if let Some(service) = service
                    && mode == "auto"
                    && !available
                    && let Err(err) = service.activate()
                {
                    report_error(&format!("启用文件索引失败：{err}"));
                }
                refresh_tray_tip(cell);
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
        WM_TIMER => {
            if wparam == TIMER_TRAY_TIP {
                refresh_tray_tip(cell);
            }
            0
        }
        WM_CLOSE | WM_DESTROY => {
            request_exit(cell);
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
