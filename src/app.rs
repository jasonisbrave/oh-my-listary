//! GUI 入口与消息循环（SYS lane 实现）。
//!
//! 负责 DPI 感知、单实例互斥量、配置加载、托盘/热键/文件搜索线程的启动与协作。
//!
//! 退出码约定：
//! - `0`：正常退出
//! - `2`：启动失败（控制窗口、热键线程、面板创建失败或热键线程启动失败）
//! - `3`：已有实例在运行（已向它发送唤出面板请求后退出），或单实例互斥量获取失败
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
use crate::hotkey::{DoubleModifier, HotkeyError, HotkeyOptions, HotkeyThread, parse_hotkey};
use crate::index_service::{IndexService, ScanSummary, ServiceStatus};
use crate::logging;
use crate::messages::{
    ControlAction, WM_APP_FILE_RESULT, WM_APP_HOTKEY, WM_APP_PROBE_RESULT, WM_APP_SCAN_FINISHED,
    WM_APP_TRAY, WM_CONTROL,
};
use crate::single_instance::InstanceLock;
use crate::tray::{Tray, TrayCommand, TrayMenuItem};
use crate::ui::Palette;
use crate::ui::settings::{SettingsDialog, SettingsHooks};
use crate::win::dpi;
use crate::win::error::WinError;
use crate::win::msg::{self, WM_APP_INDEX_SWITCHED};

const TRAY_TOOLTIP: &str = "oh-my-listary";
const TRAY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// 启动阶段托盘最终创建失败时的可见提示（对应 Python `TRAY_FAILURE_MESSAGE`）。
const TRAY_FAILURE_MESSAGE: &str = "托盘图标添加失败，热键仍可用，可用 oml quit 退出。";
/// 索引扫描期间每秒刷新托盘提示的定时器 ID。
const TIMER_TRAY_TIP: usize = 1;
const TIP_REFRESH_INTERVAL_MS: u32 = 1000;
/// 运行期停止热键线程的等待时限。
const HOTKEY_STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// 启动阶段等待热键线程就绪的时限。
const HOTKEY_STARTUP_READY_TIMEOUT: Duration = Duration::from_secs(3);
/// 恢复热键或更换热键时等待就绪的时限。
const HOTKEY_RESUME_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// 进程退出清理时等待热键线程退出的时限。
const HOTKEY_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
/// 上一条热键线程尚未确认退出时拒绝启动替代线程的提示。
#[doc(hidden)]
pub const RETIRING_HOTKEY_ERROR: &str = "上一条热键线程尚未退出，请稍后重试";

/// 收到 `TaskbarCreated` 后的托盘恢复动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayRecovery {
    /// 已有托盘对象：在原对象上调用 `re_add`。
    ReAdd,
    /// 当前没有托盘对象：重新走带重试的 `create_tray`。
    Recreate,
}

/// 根据当前是否已有托盘决定 `TaskbarCreated` 后的恢复动作（纯函数）。
pub fn tray_recovery_action(has_tray: bool) -> TrayRecovery {
    if has_tray {
        TrayRecovery::ReAdd
    } else {
        TrayRecovery::Recreate
    }
}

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
    /// 最近使用记录开关发生变化。
    pub remember_recent_changed: bool,
}

/// 比较新旧配置，得出保存设置时需要做的动作。
pub fn plan_apply(old: &Config, new: &Config) -> ApplyPlan {
    let hotkey_changed = old.hotkey.trim() != new.hotkey.trim()
        || old.double_ctrl != new.double_ctrl
        || old.double_ctrl_ms != new.double_ctrl_ms
        || old.double_modifier != new.double_modifier;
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
        remember_recent_changed: old.remember_recent != new.remember_recent,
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

/// 目录监听降级提示（设置窗口状态行与托盘提示共用）。
pub const WATCH_DEGRADED_TEXT: &str = "目录监听已暂停，重启应用后恢复";

/// 根据索引服务状态生成托盘提示（对应 Python `_tray_tip`）。
///
/// 目录监听降级时在索引行后追加 [`WATCH_DEGRADED_TEXT`]；没有索引行时单独显示该提示。
pub fn tray_tip_for_status(paused: bool, status: Option<&ServiceStatus>) -> String {
    let line = status.and_then(|s| {
        let index_line = if s.scanning || s.active {
            let count = format_count(s.entries.max(0));
            Some(if s.scanning {
                format!("文件索引：扫描中 {count} 项")
            } else {
                format!("文件索引：{count} 项")
            })
        } else {
            None
        };
        match (index_line, s.watch_degraded) {
            (Some(line), true) => Some(format!("{line}；{WATCH_DEGRADED_TEXT}")),
            (Some(line), false) => Some(line),
            (None, true) => Some(WATCH_DEGRADED_TEXT.to_string()),
            (None, false) => None,
        }
    });
    tray_tip_text(paused, line.as_deref())
}

/// 重建结果文案：成功显示条目数（有错误时附错误数），失败显示最近错误或「未知错误」。
pub fn rebuild_result_text(summary: &ScanSummary, entries: i64) -> String {
    if summary.ok {
        let count = format_count(entries.max(0));
        if summary.errors > 0 {
            format!("重建完成（{count} 个条目，{} 个错误）", summary.errors)
        } else {
            format!("重建完成（{count} 个条目）")
        }
    } else {
        let reason = summary
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .unwrap_or("未知错误");
        if summary.errors > 0 {
            format!("重建中断或失败：{reason}（{} 个错误）", summary.errors)
        } else {
            format!("重建中断或失败：{reason}")
        }
    }
}

/// 索引状态附加提示：监听降级、监听根启动失败、重建结果；无附加项时为空。
pub fn status_notices(status: Option<&ServiceStatus>) -> Vec<String> {
    let Some(status) = status else {
        return Vec::new();
    };
    let mut notices = Vec::new();
    if status.watch_degraded {
        notices.push(WATCH_DEGRADED_TEXT.to_string());
    }
    if !status.watcher_failed_roots.is_empty() {
        notices.push(format!(
            "{} 个目录监听启动失败",
            status.watcher_failed_roots.len()
        ));
    }
    if let Some(summary) = status.last_scan.as_ref().filter(|summary| summary.rebuild) {
        notices.push(rebuild_result_text(summary, status.entries));
    }
    notices
}

/// 把附加提示用「；」拼到基础状态文案后。
fn append_status_notices(base: String, status: Option<&ServiceStatus>) -> String {
    let notices = status_notices(status);
    if notices.is_empty() {
        base
    } else {
        format!("{base}；{}", notices.join("；"))
    }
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

/// 按模式、配置与 Everything 可用性区分的索引状态文字（供设置窗口与 CLI 使用）。
/// `status` 为 `None` 时按模式与 Everything 可用性推断（CLI 无法直接读取运行中服务的状态）。
///
/// 运行中服务有附加提示（监听降级、监听根启动失败、重建结果）时用「；」追加在基础文案后。
pub fn index_status_text_for(
    mode: &str,
    configured: bool,
    everything_available: bool,
    status: Option<&ServiceStatus>,
) -> String {
    if !configured {
        return "未配置".to_string();
    }
    append_status_notices(
        index_status_base_text_for(mode, configured, everything_available, status),
        status,
    )
}

/// [`index_status_text_for`] 的基础文案部分（不含监听降级、监听根失败、重建结果等附加提示）。
/// `oml.exe status` 自己分行输出监听与上次扫描状态，用这个避免重复。
#[doc(hidden)]
pub fn index_status_base_text_for(
    mode: &str,
    configured: bool,
    everything_available: bool,
    status: Option<&ServiceStatus>,
) -> String {
    if !configured {
        return "未配置".to_string();
    }
    let mode = normalize_file_search_mode(mode);
    let active = match status {
        Some(status) => status.active || status.scanning,
        None => mode == "builtin",
    };
    if active {
        "自建索引启用中".to_string()
    } else if mode == "everything" {
        "自建索引已停用（仅使用 Everything）".to_string()
    } else if everything_available {
        "自建索引已停用（Everything 可用）".to_string()
    } else if status.is_none() && mode == "auto" {
        // auto 模式下自建索引由启动探测或首次文件查询启用；状态文件不存在说明还没启用。
        "自建索引未启用（Everything 不可用，文件搜索时自动启用）".to_string()
    } else {
        "自建索引未启用".to_string()
    }
}

/// 自建索引能否运行：配置了根目录，或者没配置时能落到默认根（本地固定盘）。
///
/// 设置窗口与 `oml.exe status` 共用。两边以前只看 `roots` 是否非空，默认配置（不写 `builtin` 段）
/// 会显示成「未配置」，而服务实际在用默认根目录建索引。
pub fn builtin_index_configured(config: &Config) -> bool {
    !config.file_search.builtin.roots.is_empty() || !crate::indexer::default_roots().is_empty()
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

/// 是否允许启动替代热键线程。
///
/// `retiring_exited` 为 `None` 表示没有需要等待的旧线程；`Some(true)` 表示旧线程已在
/// `stop_timeout(0)` 内确认退出；`Some(false)` 表示旧线程尚未退出，必须继续等待。
#[doc(hidden)]
pub fn replacement_allowed(retiring_exited: Option<bool>) -> bool {
    match retiring_exited {
        None | Some(true) => true,
        Some(false) => false,
    }
}

/// 热键线程句柄接缝：真实实现为 [`HotkeyThread`]，测试可注入假实现。
#[doc(hidden)]
pub trait HotkeyThreadHandle {
    fn wait_ready(&self, timeout: Duration) -> Result<(), HotkeyError>;
    fn stop_timeout(&mut self, timeout: Duration) -> bool;
}

impl HotkeyThreadHandle for HotkeyThread {
    fn wait_ready(&self, timeout: Duration) -> Result<(), HotkeyError> {
        HotkeyThread::wait_ready(self, timeout)
    }

    fn stop_timeout(&mut self, timeout: Duration) -> bool {
        HotkeyThread::stop_timeout(self, timeout)
    }
}

/// 热键线程启动接缝：真实实现调用 [`HotkeyThread::start`]。
#[doc(hidden)]
pub trait HotkeyControl {
    fn start(&self, options: HotkeyOptions, control_hwnd: isize) -> Box<dyn HotkeyThreadHandle>;
}

struct RealHotkeyControl;

impl HotkeyControl for RealHotkeyControl {
    fn start(&self, options: HotkeyOptions, control_hwnd: isize) -> Box<dyn HotkeyThreadHandle> {
        Box::new(HotkeyThread::start(options, control_hwnd))
    }
}

/// 应用层后端接缝（启动热键线程、应用文件搜索配置、写配置文件、报告错误、外观应用回调）。
#[doc(hidden)]
pub trait AppBackend {
    fn hotkey_control(&self) -> Arc<dyn HotkeyControl>;
    fn apply_file_search(
        &self,
        service: Option<&Arc<IndexService>>,
        old: &Config,
        new: &Config,
    ) -> Result<(), String>;
    fn save_config(&self, config: &Config) -> Result<(), String>;
    fn report_error(&self, text: &str);
    fn on_appearance_applied(&self, config: &Config);
}

struct RealBackend;

impl AppBackend for RealBackend {
    fn hotkey_control(&self) -> Arc<dyn HotkeyControl> {
        Arc::new(RealHotkeyControl)
    }

    fn apply_file_search(
        &self,
        service: Option<&Arc<IndexService>>,
        old: &Config,
        new: &Config,
    ) -> Result<(), String> {
        apply_file_search_with_service(service, old, new)
    }

    fn save_config(&self, config: &Config) -> Result<(), String> {
        config.save().map_err(|err| err.to_string())
    }

    fn report_error(&self, text: &str) {
        report_error(text);
    }

    fn on_appearance_applied(&self, _config: &Config) {}
}

struct Runtime {
    backend: Arc<dyn AppBackend>,
    hotkey: Option<Box<dyn HotkeyThreadHandle>>,
    retiring_hotkey: Option<Box<dyn HotkeyThreadHandle>>,
    worker: Option<Arc<FileSearchWorker>>,
    index_service: Option<Arc<IndexService>>,
    settings: Option<SettingsDialog>,
    palette: Option<Palette>,
    tray: Option<Tray>,
}

impl Runtime {
    fn new() -> Self {
        Self::with_backend(Arc::new(RealBackend))
    }

    fn with_backend(backend: Arc<dyn AppBackend>) -> Self {
        Self {
            backend,
            hotkey: None,
            retiring_hotkey: None,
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
    /// 上一次观察到的 `watch_degraded`，用于只在 false→true 时记一次日志。
    last_watch_degraded: bool,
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
    let (_, hotkey_error) = hotkey_options(&config);
    if let Some(error) = hotkey_error {
        logging::error(&error);
    } else if config.hotkey.trim().is_empty() {
        logging::info("配置中的热键为空，本次不注册全局热键");
    }
    let identity = config::instance_identity();

    let lock = match InstanceLock::acquire(&identity) {
        Ok(lock) => lock,
        Err(err) => match instance_lock_outcome(Some(&err)) {
            InstanceLockOutcome::ToggleExisting => {
                // 与 Python 版 `omlw.pyw` / `oml run` 一致：已有实例时向控制窗口发 Toggle 唤出面板，
                // 再以退出码 3 退出（投递失败也只记日志，不启动第二个实例）。
                let action = duplicate_instance_action();
                if !crate::cli::post_control_action(action) {
                    logging::warn("已有 oh-my-listary 实例在运行，但唤出面板的消息投递失败");
                } else {
                    logging::info("已有 oh-my-listary 实例在运行，已请求唤出面板，本实例退出");
                }
                return DUPLICATE_INSTANCE_EXIT_CODE;
            }
            InstanceLockOutcome::Failed => {
                logging::error(&format!("获取单实例互斥量失败：{err}"));
                return DUPLICATE_INSTANCE_EXIT_CODE;
            }
            InstanceLockOutcome::Start => unreachable!("错误分支不会返回 Start"),
        },
    };

    if let Err(err) = crate::recency::set_enabled(config.remember_recent) {
        logging::warn(&format!("启动最近使用跟踪失败：{err}"));
    }
    let code = run_instance(&identity, &config);
    if let Err(err) = crate::recency::set_enabled(false) {
        logging::warn(&format!("停止最近使用跟踪失败：{err}"));
    }
    drop(lock);
    code
}

/// 已有实例运行时，本实例向它发送的控制动作（与 Python `ACTION_TOGGLE` 一致）。
pub const fn duplicate_instance_action() -> ControlAction {
    ControlAction::Toggle
}

/// 已有实例运行或互斥量获取失败时的退出码（与 Python `omlw.pyw` / `oml run` 一致）。
pub const DUPLICATE_INSTANCE_EXIT_CODE: i32 = 3;

/// 单实例启动决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceLockOutcome {
    /// 本实例拿到互斥量：正常启动。
    Start,
    /// 已有实例在运行：发送 [`duplicate_instance_action`] 后退出。
    ToggleExisting,
    /// 其他互斥量错误：记录错误后退出。
    Failed,
}

/// 根据 `InstanceLock::acquire` 的错误决定下一步（纯函数，便于测试）。
pub fn instance_lock_outcome(error: Option<&WinError>) -> InstanceLockOutcome {
    match error {
        None => InstanceLockOutcome::Start,
        Some(err) if err.is_win32(ERROR_ALREADY_EXISTS.0) => InstanceLockOutcome::ToggleExisting,
        Some(_) => InstanceLockOutcome::Failed,
    }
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
        double_modifier: DoubleModifier::parse(&config.double_modifier),
    };
    (options, error)
}

fn run_instance(identity: &InstanceIdentity, config: &Config) -> i32 {
    let taskbar_created = msg::register_window_message("TaskbarCreated");

    let control_hwnd = match create_control_window(&identity.window_class, &identity.window_title) {
        Ok(hwnd) => hwnd,
        Err(err) => {
            logging::error(&format!("创建控制窗口失败：{err}"));
            return 2;
        }
    };

    let mut runtime = Runtime::new();

    let hotkey_control = runtime.backend.hotkey_control();
    let startup = start_startup_hotkey(&*hotkey_control, control_hwnd, config);
    if let Some(message) = startup.init_error {
        logging::error(&message);
        show_message_box(&message);
        runtime.hotkey = startup.failed_thread;
        let timed_out = cleanup_runtime(&mut runtime, control_hwnd);
        return if timed_out { 4 } else { 2 };
    }
    runtime.hotkey = startup.thread;

    runtime.tray = create_tray(control_hwnd);
    if runtime.tray.is_none() {
        // create_tray 已记录 error 日志；启动阶段重试耗尽后按 Python 行为给一次可见提示。
        show_message_box(TRAY_FAILURE_MESSAGE);
    }

    let worker = Arc::new(FileSearchWorker::new(control_hwnd));
    runtime.worker = Some(Arc::clone(&worker));

    let data_dir = config::data_dir();
    let service = Arc::new(IndexService::new(&config.file_search.builtin, &data_dir));
    runtime.index_service = Some(Arc::clone(&service));
    worker.set_index_service(Some(Arc::clone(&service)));
    // 扫描完成回调运行在扫描线程：只投递消息，不阻塞、不直接碰窗口。
    let hook_hwnd = control_hwnd;
    service.set_scan_finished_hook(Some(Arc::new(move |_summary: ScanSummary| {
        let _ = msg::post_message(hook_hwnd, WM_APP_SCAN_FINISHED, 0, 0);
    })));
    if let Err(err) = service.start() {
        runtime
            .backend
            .report_error(&format!("启动文件索引失败：{err}"));
    }
    let mode = normalize_file_search_mode(&config.file_search.mode);
    if mode == "builtin" {
        if let Err(err) = service.activate() {
            runtime
                .backend
                .report_error(&format!("启用文件索引失败：{err}"));
        }
        // 启动时自建索引刚开始扫描，立即刷新一次托盘提示（不经过 StateCell）。
        apply_tray_tip(
            control_hwnd,
            false,
            Some(&service),
            runtime.tray.is_some(),
            runtime.tray.as_ref(),
        );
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
            last_watch_degraded: false,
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
        runtime.retiring_hotkey.take(),
        runtime.worker.take(),
        runtime.index_service.take(),
        runtime.settings.take(),
        runtime.palette.take(),
        runtime.tray.take(),
        control_hwnd,
    )
}

fn cleanup_state(cell: &msg::StateCell<ControlState>, control_hwnd: isize) -> bool {
    let (hotkey, retiring_hotkey, worker, service, settings, palette, tray) = cell.with(|state| {
        (
            state.runtime.hotkey.take(),
            state.runtime.retiring_hotkey.take(),
            state.runtime.worker.take(),
            state.runtime.index_service.take(),
            state.runtime.settings.take(),
            state.runtime.palette.take(),
            state.runtime.tray.take(),
        )
    });
    cleanup_parts(
        hotkey,
        retiring_hotkey,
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
    hotkey: Option<Box<dyn HotkeyThreadHandle>>,
    retiring_hotkey: Option<Box<dyn HotkeyThreadHandle>>,
    worker: Option<Arc<FileSearchWorker>>,
    service: Option<Arc<IndexService>>,
    settings: Option<SettingsDialog>,
    palette: Option<Palette>,
    tray: Option<Tray>,
    control_hwnd: isize,
) -> bool {
    let mut timed_out = false;

    if let Some(mut hotkey) = hotkey
        && !hotkey.stop_timeout(HOTKEY_CLEANUP_TIMEOUT)
    {
        logging::error("退出时热键线程未在 5 秒内退出");
        timed_out = true;
        // 超时后不再让 Drop 重复等待同一线程；进程即将退出，句柄交由系统回收。
        std::mem::forget(hotkey);
    }
    if let Some(mut hotkey) = retiring_hotkey
        && !hotkey.stop_timeout(HOTKEY_CLEANUP_TIMEOUT)
    {
        logging::error("退出时仍在退出的热键线程未在 5 秒内退出");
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

/// 停止运行期热键线程；超时未退出时转入 `retiring_hotkey` 等待下次检查，不得 forget。
fn stop_runtime_hotkey(
    cell: &msg::StateCell<ControlState>,
    hotkey: Option<Box<dyn HotkeyThreadHandle>>,
) {
    let Some(mut hotkey) = hotkey else {
        return;
    };
    if hotkey.stop_timeout(HOTKEY_STOP_TIMEOUT) {
        return;
    }
    logging::error("停止热键线程超时（2 秒），保留线程等待其退出");
    store_retiring_hotkey(cell, hotkey);
}

fn store_retiring_hotkey(cell: &msg::StateCell<ControlState>, hotkey: Box<dyn HotkeyThreadHandle>) {
    let previous = cell.with(|state| state.runtime.retiring_hotkey.replace(hotkey));
    if let Some(previous) = previous {
        logging::warn("已有正在退出的热键线程记录，旧记录将被丢弃");
        drop(previous);
    }
}

/// 检查正在退出的旧热键线程：`None` 表示没有旧线程，`Some(true)` 表示已确认退出，
/// `Some(false)` 表示仍未退出。
fn poll_retiring_hotkey(cell: &msg::StateCell<ControlState>) -> Option<bool> {
    let mut hotkey = cell.with(|state| state.runtime.retiring_hotkey.take())?;
    let exited = hotkey.stop_timeout(Duration::ZERO);
    if !exited {
        cell.with(|state| state.runtime.retiring_hotkey = Some(hotkey));
    }
    Some(exited)
}

fn request_pause(cell: &msg::StateCell<ControlState>) {
    if cell.with(|state| state.paused) {
        return;
    }
    let hotkey = cell.with(|state| {
        state.paused = true;
        state.runtime.hotkey.take()
    });
    stop_runtime_hotkey(cell, hotkey);
    logging::info("已暂停全局热键");
    refresh_tray_tip(cell);
}

fn request_resume(cell: &msg::StateCell<ControlState>) {
    if !cell.with(|state| state.paused) {
        return;
    }
    let config = cell.with(|state| state.config.clone());
    match start_hotkey_for(cell, &config) {
        Ok(thread) => {
            cell.with(|state| {
                state.runtime.hotkey = thread;
                state.paused = false;
            });
            logging::info("已恢复全局热键");
        }
        Err(message) => report_error_in(cell, &message),
    }
    refresh_tray_tip(cell);
}

fn report_error_in(cell: &msg::StateCell<ControlState>, text: &str) {
    let backend = cell.with(|state| Arc::clone(&state.runtime.backend));
    backend.report_error(text);
}

struct ReplacementAttempt {
    thread: Option<Box<dyn HotkeyThreadHandle>>,
    retiring: Option<Box<dyn HotkeyThreadHandle>>,
    error: Option<String>,
}

fn start_replacement_hotkey(
    control: &dyn HotkeyControl,
    control_hwnd: isize,
    config: &Config,
) -> ReplacementAttempt {
    let (options, parse_error) = hotkey_options(config);
    if let Some(error) = parse_error {
        return ReplacementAttempt {
            thread: None,
            retiring: None,
            error: Some(hotkey_error_text(&error, config)),
        };
    }
    if !options.double_ctrl && options.hotkey.is_none() {
        return ReplacementAttempt {
            thread: None,
            retiring: None,
            error: None,
        };
    }
    let mut thread = control.start(options, control_hwnd);
    match thread.wait_ready(HOTKEY_RESUME_READY_TIMEOUT) {
        Ok(()) => ReplacementAttempt {
            thread: Some(thread),
            retiring: None,
            error: None,
        },
        Err(err) => {
            let retiring = if thread.stop_timeout(HOTKEY_STOP_TIMEOUT) {
                None
            } else {
                logging::error("启动失败的热键线程未在 2 秒内退出，保留线程等待其退出");
                Some(thread)
            };
            let reason = match err {
                HotkeyError::Timeout => "热键注册线程未能在 5 秒内就绪".to_string(),
                other => format!("热键注册失败：{other}"),
            };
            ReplacementAttempt {
                thread: None,
                retiring,
                error: Some(hotkey_error_text(&reason, config)),
            }
        }
    }
}

/// 启动替代热键线程并等待就绪；返回 `Ok(None)` 表示配置未启用任何热键。
///
/// 启动前先对正在退出的旧线程调用 `stop_timeout(0)`；旧线程尚未退出时不创建新线程。
fn start_hotkey_for(
    cell: &msg::StateCell<ControlState>,
    config: &Config,
) -> Result<Option<Box<dyn HotkeyThreadHandle>>, String> {
    let retiring_exited = poll_retiring_hotkey(cell);
    if !replacement_allowed(retiring_exited) {
        logging::error(RETIRING_HOTKEY_ERROR);
        return Err(RETIRING_HOTKEY_ERROR.to_string());
    }
    let (control, control_hwnd) =
        cell.with(|state| (state.runtime.backend.hotkey_control(), state.control_hwnd));
    let attempt = start_replacement_hotkey(&*control, control_hwnd, config);
    if let Some(retiring) = attempt.retiring {
        store_retiring_hotkey(cell, retiring);
    }
    match attempt.error {
        Some(message) => Err(message),
        None => Ok(attempt.thread),
    }
}

/// 启动阶段创建热键线程的结果。
#[doc(hidden)]
#[derive(Default)]
pub struct StartupHotkeyOutcome {
    /// 已就绪的热键线程；`None` 表示未启用热键或等待就绪失败。
    pub thread: Option<Box<dyn HotkeyThreadHandle>>,
    /// 热键配置解析错误（非致命，由启动流程记日志后继续）。
    pub config_error: Option<String>,
    /// 等待就绪失败（致命，需清理 `failed_thread` 后非零退出）。
    pub init_error: Option<String>,
    /// 等待就绪失败时仍持有的线程句柄，由调用方交给清理流程。
    pub failed_thread: Option<Box<dyn HotkeyThreadHandle>>,
}

/// 启动阶段按配置决定热键选项并通过 `control` 启动线程（3 秒就绪超时）。
#[doc(hidden)]
pub fn start_startup_hotkey(
    control: &dyn HotkeyControl,
    control_hwnd: isize,
    config: &Config,
) -> StartupHotkeyOutcome {
    let (options, parse_error) = hotkey_options(config);
    let mut outcome = StartupHotkeyOutcome {
        config_error: parse_error,
        ..StartupHotkeyOutcome::default()
    };
    if !options.double_ctrl && options.hotkey.is_none() {
        return outcome;
    }
    let thread = control.start(options, control_hwnd);
    match thread.wait_ready(HOTKEY_STARTUP_READY_TIMEOUT) {
        Ok(()) => outcome.thread = Some(thread),
        Err(err) => {
            outcome.init_error = Some(format!("热键初始化失败：{err}"));
            outcome.failed_thread = Some(thread);
        }
    }
    outcome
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

/// 用给定托盘句柄和索引服务刷新托盘提示与扫描定时器（不持有 StateCell 借用）。
fn apply_tray_tip(
    control_hwnd: isize,
    paused: bool,
    service: Option<&Arc<IndexService>>,
    has_tray: bool,
    tray: Option<&Tray>,
) {
    let status = tray_status(service);
    apply_tray_tip_for_status(control_hwnd, paused, status.as_ref(), has_tray, tray);
}

/// 用已读取的索引状态刷新托盘提示与扫描定时器。
fn apply_tray_tip_for_status(
    control_hwnd: isize,
    paused: bool,
    status: Option<&ServiceStatus>,
    has_tray: bool,
    tray: Option<&Tray>,
) {
    let scanning = status.is_some_and(|s| s.scanning);
    let tip = tray_tip_for_status(paused, status);
    if let Some(tray) = tray
        && !tray.set_tooltip(&tip)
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

/// 监听降级日志去重：只在 false→true 时返回 `true`。
pub fn watch_degraded_transition(previous: bool, current: bool) -> bool {
    !previous && current
}

/// 观察到新的 `watch_degraded` 状态；只在 false→true 时记一次日志。
fn note_watch_degraded(cell: &msg::StateCell<ControlState>, degraded: bool) {
    let should_log = cell.with(|state| {
        let should_log = watch_degraded_transition(state.last_watch_degraded, degraded);
        state.last_watch_degraded = degraded;
        should_log
    });
    if should_log {
        logging::warn(&format!("目录监听已降级：{WATCH_DEGRADED_TEXT}"));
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
    let lease = TrayLease::take(cell);
    let status = tray_status(service.as_ref());
    if let Some(status) = status.as_ref() {
        note_watch_degraded(cell, status.watch_degraded);
    }
    apply_tray_tip_for_status(
        control_hwnd,
        paused,
        status.as_ref(),
        has_tray,
        lease.as_ref().map(TrayLease::tray),
    );
    drop(lease);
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
    let (worker, backend) = cell.with(|state| {
        (
            state.runtime.worker.clone(),
            Arc::clone(&state.runtime.backend),
        )
    });
    if let Some(worker) = worker
        && let Some(mut lease) = PaletteLease::take(cell)
    {
        lease.palette_mut().apply_settings(config, worker);
    }
    backend.on_appearance_applied(config);
}

/// 真实文件搜索配置应用逻辑（对应 Python `_apply_file_search_changes` 的主体）。
fn apply_file_search_with_service(
    service: Option<&Arc<IndexService>>,
    old: &Config,
    new: &Config,
) -> Result<(), String> {
    let plan = plan_apply(old, new);
    let Some(service) = service else {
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
    match first_error {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

/// 对应 Python `_apply_file_search_changes`：按配置差异重配/启用/停用索引服务。
fn apply_file_search_changes(
    cell: &msg::StateCell<ControlState>,
    old: &Config,
    new: &Config,
) -> Result<(), String> {
    let (service, backend) = cell.with(|state| {
        (
            state.runtime.index_service.clone(),
            Arc::clone(&state.runtime.backend),
        )
    });
    let result = backend.apply_file_search(service.as_ref(), old, new);
    refresh_tray_tip(cell);
    result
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
        stop_runtime_hotkey(cell, current);
        match start_hotkey_for(cell, old_config) {
            Ok(thread) => {
                cell.with(|state| state.runtime.hotkey = thread);
            }
            Err(err) => message.push_str(&format!("；恢复原热键失败：{err}")),
        }
    }
    if file_search_applied && let Err(err) = apply_file_search_changes(cell, new_config, old_config)
    {
        let restore_error = format!("恢复文件索引设置失败：{err}");
        logging::error(&restore_error);
        report_error_in(cell, &restore_error);
        message.push_str(&format!("；{restore_error}"));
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
        stop_runtime_hotkey(cell, old_hotkey);
        hotkey_restarted = true;
        match start_hotkey_for(cell, new_config) {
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

    // 关闭开关时先在旧配置（仍为 true）下停止并最终写回，再保存新配置；
    // 保存失败时按旧配置恢复运行。
    let disable_recency = plan.remember_recent_changed && !new_config.remember_recent;
    if disable_recency && let Err(err) = crate::recency::set_enabled(false) {
        logging::warn(&format!("停止最近使用跟踪失败：{err}"));
    }
    let backend = cell.with(|state| Arc::clone(&state.runtime.backend));
    if let Err(err) = backend.save_config(new_config) {
        if disable_recency
            && let Err(restore_err) = crate::recency::set_enabled(old_config.remember_recent)
        {
            logging::warn(&format!("恢复最近使用跟踪失败：{restore_err}"));
        }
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
    if plan.remember_recent_changed
        && new_config.remember_recent
        && let Err(err) = crate::recency::set_enabled(true)
    {
        logging::warn(&format!("启动最近使用跟踪失败：{err}"));
    }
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
        rebuild_index: Some(Arc::new(move || {
            let Some(cell) = msg::state_cell::<ControlState>(control_hwnd) else {
                return Err("控制窗口状态不可用".to_string());
            };
            rebuild_index(&cell)
        })),
        index_status: Arc::new(move || {
            let Some(cell) = msg::state_cell::<ControlState>(status_hwnd) else {
                return "未配置".to_string();
            };
            let (service, configured, mode) = cell
                .try_with(|state| {
                    (
                        state.runtime.index_service.clone(),
                        builtin_index_configured(&state.config),
                        normalize_file_search_mode(&state.config.file_search.mode).to_string(),
                    )
                })
                .unwrap_or((None, false, "auto".to_string()));
            if !configured {
                return index_status_text_for(&mode, false, false, None);
            }
            let status = service
                .as_ref()
                .and_then(|service| tray_status(Some(service)));
            let available = if mode == "auto" {
                everything_available()
            } else {
                false
            };
            index_status_text_for(&mode, configured, available, status.as_ref())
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
        Err(err) => report_error_in(cell, &format!("打开设置窗口失败：{err}")),
    }
}

/// 设置窗口打开时刷新其索引状态行（扫描完成后由 `WM_APP_SCAN_FINISHED` 触发）。
fn refresh_settings_status(cell: &msg::StateCell<ControlState>) {
    let dialog = cell.with(|state| state.runtime.settings.take());
    let Some(dialog) = dialog else {
        return;
    };
    if dialog.is_open() {
        dialog.refresh_index_status();
    }
    if cell
        .try_with(|state| state.runtime.settings = Some(dialog))
        .is_none()
    {
        logging::warn("恢复设置窗口状态失败：控制窗口状态不可用");
    }
}

fn rebuild_index(cell: &msg::StateCell<ControlState>) -> Result<(), String> {
    let service = cell.with(|state| state.runtime.index_service.clone());
    let Some(service) = service else {
        return Err("自建索引未启用".to_string());
    };
    service.rebuild()?;
    refresh_tray_tip(cell);
    Ok(())
}

fn toggle_autostart(cell: &msg::StateCell<ControlState>) {
    let enabled = match autostart::is_enabled() {
        Ok(current) => !current,
        Err(err) => {
            report_error_in(cell, &format!("更新开机自启失败：{err}"));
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
        Err(err) => report_error_in(cell, &format!("更新开机自启失败：{err}")),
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
        Some(TrayCommand::RebuildIndex) => {
            if let Err(err) = rebuild_index(cell) {
                report_error_in(cell, &format!("重建文件索引失败：{err}"));
            }
        }
        Some(TrayCommand::Exit) => request_exit(cell),
        _ => {}
    }
}

/// 收到 `TaskbarCreated` 后恢复托盘：有托盘走 `re_add`，无托盘重新走带重试的 `create_tray`。
///
/// `create_tray` 会 `sleep` 并同步调用 Win32，调用前不得持有 `StateCell` 借用或 `TrayLease`（不变量 16）。
fn recover_tray(cell: &msg::StateCell<ControlState>, control_hwnd: isize) {
    let has_tray = cell.with(|state| state.runtime.tray.is_some());
    match tray_recovery_action(has_tray) {
        TrayRecovery::ReAdd => {
            if let Some(lease) = TrayLease::take(cell)
                && !lease.tray().re_add()
            {
                logging::warn("TaskbarCreated 后重新添加托盘图标失败");
            }
        }
        TrayRecovery::Recreate => match create_tray(control_hwnd) {
            Some(tray) => {
                let previous = cell.with(|state| state.runtime.tray.replace(tray));
                if let Some(previous) = previous {
                    drop(previous);
                }
                logging::info("TaskbarCreated 后重新创建托盘图标成功");
            }
            None => logging::warn("TaskbarCreated 后重新创建托盘图标失败"),
        },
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
                Some(ControlAction::RebuildIndex) => {
                    if let Err(err) = rebuild_index(cell) {
                        report_error_in(cell, &format!("重建文件索引失败：{err}"));
                    }
                }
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
        WM_APP_INDEX_SWITCHED => {
            refresh_tray_tip(cell);
            0
        }
        WM_APP_SCAN_FINISHED => {
            // 扫描线程只投递消息；这里刷新托盘提示与设置窗口索引状态行（含重建结果文案）。
            refresh_tray_tip(cell);
            refresh_settings_status(cell);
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
                    report_error_in(cell, &format!("启用文件索引失败：{err}"));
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
            recover_tray(cell, control_hwnd);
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

/// 供集成测试使用的应用状态机接缝：不注册真实热键、不写真实配置、不创建窗口。
#[doc(hidden)]
pub mod testing {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// 一次 `FakeHotkeyControl::start` 的计划行为。
    #[derive(Default)]
    pub struct FakeThreadPlan {
        pub ready_error: Option<HotkeyError>,
        pub stop_results: Vec<bool>,
    }

    /// 可注入的假热键线程，记录停止调用并可按计划返回超时。
    pub struct FakeHotkeyThread {
        pub options: HotkeyOptions,
        pub control_hwnd: isize,
        ready_error: Option<HotkeyError>,
        stop_results: Mutex<VecDeque<bool>>,
        pub stop_calls: AtomicUsize,
        pub stop_timeouts: Mutex<Vec<Duration>>,
        pub exited: AtomicBool,
    }

    impl FakeHotkeyThread {
        fn from_plan(
            options: HotkeyOptions,
            control_hwnd: isize,
            plan: FakeThreadPlan,
        ) -> Arc<Self> {
            Arc::new(Self {
                options,
                control_hwnd,
                ready_error: plan.ready_error,
                stop_results: Mutex::new(plan.stop_results.into()),
                stop_calls: AtomicUsize::new(0),
                stop_timeouts: Mutex::new(Vec::new()),
                exited: AtomicBool::new(false),
            })
        }

        pub fn stop_calls(&self) -> usize {
            self.stop_calls.load(Ordering::SeqCst)
        }

        pub fn exited(&self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }
    }

    struct FakeHotkeyHandle(Arc<FakeHotkeyThread>);

    impl HotkeyThreadHandle for FakeHotkeyHandle {
        fn wait_ready(&self, _timeout: Duration) -> Result<(), HotkeyError> {
            match &self.0.ready_error {
                Some(err) => Err(err.clone()),
                None => Ok(()),
            }
        }

        fn stop_timeout(&mut self, timeout: Duration) -> bool {
            self.0.stop_calls.fetch_add(1, Ordering::SeqCst);
            self.0.stop_timeouts.lock().unwrap().push(timeout);
            let result = self
                .0
                .stop_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(true);
            if result {
                self.0.exited.store(true, Ordering::SeqCst);
            }
            result
        }
    }

    /// 可注入的假热键控制器：按计划创建线程并记录启动次数、选项和控制窗口。
    pub struct FakeHotkeyControl {
        plans: Mutex<VecDeque<FakeThreadPlan>>,
        starts: Mutex<Vec<Arc<FakeHotkeyThread>>>,
    }

    impl Default for FakeHotkeyControl {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FakeHotkeyControl {
        pub fn new() -> Self {
            Self {
                plans: Mutex::new(VecDeque::new()),
                starts: Mutex::new(Vec::new()),
            }
        }

        /// 按启动顺序追加每个线程的计划；未配置的启动默认立即就绪、停止立即成功。
        pub fn push_plan(&self, ready_error: Option<HotkeyError>, stop_results: &[bool]) {
            self.plans.lock().unwrap().push_back(FakeThreadPlan {
                ready_error,
                stop_results: stop_results.to_vec(),
            });
        }

        pub fn start_count(&self) -> usize {
            self.starts.lock().unwrap().len()
        }

        pub fn started(&self, index: usize) -> Option<Arc<FakeHotkeyThread>> {
            self.starts.lock().unwrap().get(index).cloned()
        }
    }

    impl HotkeyControl for FakeHotkeyControl {
        fn start(
            &self,
            options: HotkeyOptions,
            control_hwnd: isize,
        ) -> Box<dyn HotkeyThreadHandle> {
            let plan = self.plans.lock().unwrap().pop_front().unwrap_or_default();
            let thread = FakeHotkeyThread::from_plan(options, control_hwnd, plan);
            self.starts.lock().unwrap().push(Arc::clone(&thread));
            Box::new(FakeHotkeyHandle(thread))
        }
    }

    /// 可注入的假后端：记录配置应用、保存与错误报告调用，并按队列返回结果。
    pub struct FakeBackend {
        pub hotkey: Arc<FakeHotkeyControl>,
        pub file_search_calls: Mutex<Vec<(Config, Config)>>,
        pub file_search_results: Mutex<VecDeque<Result<(), String>>>,
        pub save_calls: Mutex<Vec<Config>>,
        pub save_results: Mutex<VecDeque<Result<(), String>>>,
        pub reported_errors: Mutex<Vec<String>>,
        pub appearance_calls: AtomicUsize,
    }

    impl FakeBackend {
        pub fn new(hotkey: Arc<FakeHotkeyControl>) -> Self {
            Self {
                hotkey,
                file_search_calls: Mutex::new(Vec::new()),
                file_search_results: Mutex::new(VecDeque::new()),
                save_calls: Mutex::new(Vec::new()),
                save_results: Mutex::new(VecDeque::new()),
                reported_errors: Mutex::new(Vec::new()),
                appearance_calls: AtomicUsize::new(0),
            }
        }

        pub fn push_file_search_result(&self, result: Result<(), String>) {
            self.file_search_results.lock().unwrap().push_back(result);
        }

        pub fn push_save_result(&self, result: Result<(), String>) {
            self.save_results.lock().unwrap().push_back(result);
        }

        pub fn errors(&self) -> Vec<String> {
            self.reported_errors.lock().unwrap().clone()
        }
    }

    impl AppBackend for FakeBackend {
        fn hotkey_control(&self) -> Arc<dyn HotkeyControl> {
            Arc::clone(&self.hotkey) as Arc<dyn HotkeyControl>
        }

        fn apply_file_search(
            &self,
            _service: Option<&Arc<IndexService>>,
            old: &Config,
            new: &Config,
        ) -> Result<(), String> {
            self.file_search_calls
                .lock()
                .unwrap()
                .push((old.clone(), new.clone()));
            self.file_search_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))
        }

        fn save_config(&self, config: &Config) -> Result<(), String> {
            self.save_calls.lock().unwrap().push(config.clone());
            self.save_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))
        }

        fn report_error(&self, text: &str) {
            self.reported_errors.lock().unwrap().push(text.to_string());
        }

        fn on_appearance_applied(&self, _config: &Config) {
            self.appearance_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// 测试用应用状态：持有 `StateCell` 与假后端，直接驱动应用层状态机。
    pub struct TestState {
        cell: msg::StateCell<ControlState>,
        pub backend: Arc<FakeBackend>,
        pub hotkey_control: Arc<FakeHotkeyControl>,
    }

    impl TestState {
        pub fn new(config: Config) -> Self {
            let hotkey_control = Arc::new(FakeHotkeyControl::new());
            let backend = Arc::new(FakeBackend::new(Arc::clone(&hotkey_control)));
            let backend_dyn: Arc<dyn AppBackend> = backend.clone();
            let cell = msg::StateCell::new(ControlState {
                config,
                taskbar_created: 0,
                runtime: Runtime::with_backend(backend_dyn),
                menu_open: false,
                paused: false,
                control_hwnd: 0,
                shutting_down: false,
                last_index_scanning: false,
                last_watch_degraded: false,
            });
            Self {
                cell,
                backend,
                hotkey_control,
            }
        }

        pub fn config(&self) -> Config {
            self.cell.with(|state| state.config.clone())
        }

        pub fn is_paused(&self) -> bool {
            self.cell.with(|state| state.paused)
        }

        pub fn has_hotkey(&self) -> bool {
            self.cell.with(|state| state.runtime.hotkey.is_some())
        }

        pub fn has_retiring_hotkey(&self) -> bool {
            self.cell
                .with(|state| state.runtime.retiring_hotkey.is_some())
        }

        pub fn set_paused(&self, paused: bool) {
            self.cell.with(|state| state.paused = paused);
        }

        /// 模拟最初已运行的热键线程（走启动路径，记录启动次数）。
        pub fn start_hotkey(&self, config: &Config) -> Result<bool, String> {
            let thread = super::start_hotkey_for(&self.cell, config)?;
            let had_thread = thread.is_some();
            self.cell.with(|state| state.runtime.hotkey = thread);
            Ok(had_thread)
        }

        pub fn request_pause(&self) {
            super::request_pause(&self.cell);
        }

        pub fn request_resume(&self) {
            super::request_resume(&self.cell);
        }

        pub fn save_settings(&self, new_config: &Config) -> Result<(), String> {
            super::save_settings(&self.cell, new_config)
        }
    }

    /// 真实桌面托盘恢复测试接缝：在调用线程创建控制窗口并安装「托盘为空」的应用状态，
    /// 不创建热键线程、面板或工作线程。
    pub struct TrayRecoveryHarness {
        control_hwnd: isize,
        taskbar_created: u32,
        cell: std::rc::Rc<msg::StateCell<ControlState>>,
    }

    impl TrayRecoveryHarness {
        pub fn new(class_name: &str, title: &str) -> Result<Self, WinError> {
            let taskbar_created = msg::register_window_message("TaskbarCreated");
            let control_hwnd = super::create_control_window(class_name, title)?;
            let cell = msg::install_state::<ControlState>(
                control_hwnd,
                ControlState {
                    config: Config::default(),
                    taskbar_created,
                    runtime: Runtime::new(),
                    menu_open: false,
                    paused: false,
                    control_hwnd,
                    shutting_down: false,
                    last_index_scanning: false,
                    last_watch_degraded: false,
                },
            );
            Ok(Self {
                control_hwnd,
                taskbar_created,
                cell,
            })
        }

        pub fn control_hwnd(&self) -> isize {
            self.control_hwnd
        }

        pub fn taskbar_created(&self) -> u32 {
            self.taskbar_created
        }

        pub fn has_tray(&self) -> bool {
            self.cell.with(|state| state.runtime.tray.is_some())
        }

        /// 取出并释放托盘对象（Drop 会移除图标），模拟托盘丢失；返回之前是否有托盘。
        pub fn clear_tray(&self) -> bool {
            let tray = self.cell.with(|state| state.runtime.tray.take());
            let had_tray = tray.is_some();
            drop(tray);
            had_tray
        }

        /// 泵送调用线程的消息队列，直到托盘恢复或超时。
        pub fn pump_until_tray(&self, timeout: Duration) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            let mut msg = MSG::default();
            loop {
                // SAFETY: `msg` 是有效可写缓冲区；只从当前线程队列取出消息。
                let has_message =
                    unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
                if has_message {
                    // SAFETY: `msg` 由 PeekMessageW 填充；转换和分发只读取该结构。
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                if self.has_tray() {
                    return true;
                }
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                if !has_message {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    impl Drop for TrayRecoveryHarness {
        fn drop(&mut self) {
            let tray = self.cell.with(|state| state.runtime.tray.take());
            if let Some(tray) = tray {
                tray.remove();
            }
            super::destroy_control_window(self.control_hwnd);
        }
    }
}
