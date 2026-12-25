//! 编译期 API 探针：验证 `Cargo.toml` 的 windows feature 足以覆盖 Pass 1 各 lane
//! 会用到的 Win32 API、类型与常用常量。
//!
//! 本文件中的函数从不运行；引用函数项只做类型检查，若缺少 feature 会直接编译失败。

#![allow(dead_code, unused_imports, clippy::all)]

use std::mem::size_of;

use windows::core::PCWSTR;

/// 窗口创建、消息循环与窗口管理。
fn probe_window_apis() {
    use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect};
    use windows::Win32::UI::WindowsAndMessaging::*;

    let _ = RegisterClassExW;
    let _ = CreateWindowExW::<PCWSTR, PCWSTR>;
    let _ = DefWindowProcW;
    let _ = DestroyWindow;
    let _ = PostMessageW;
    let _ = PostThreadMessageW;
    let _ = GetMessageW;
    let _ = PeekMessageW;
    let _ = TranslateMessage;
    let _ = DispatchMessageW;
    let _ = PostQuitMessage;
    let _ = ShowWindow;
    let _ = SetWindowPos;
    let _ = GetWindowRect;
    let _ = GetClientRect;
    let _ = InvalidateRect;
    let _ = BeginPaint;
    let _ = EndPaint;
    let _ = GetWindowLongPtrW;
    let _ = SetWindowLongPtrW;
    let _ = GetSystemMetrics;
    let _ = SendMessageW;
    let _ = SendMessageTimeoutW;
    let _ = GetWindowTextW;
    let _ = GetClassNameW;
    let _ = IsWindowVisible;
    let _ = GetWindow;
    let _ = GetAncestor;
    let _ = EnumWindows;
    let _ = GetWindowThreadProcessId;
    let _ = SetForegroundWindow;
    let _ = BringWindowToTop;
    let _ = ShowWindowAsync;
    let _ = GetForegroundWindow;

    let _ = size_of::<MSG>();
    let _ = size_of::<WNDCLASSEXW>();
    let _ = WM_APP;
    let _ = WM_PAINT;
    let _ = WM_TIMER;
    let _ = WM_KEYDOWN;
    let _ = WM_KEYUP;
    let _ = WM_SYSKEYDOWN;
    let _ = WM_SYSKEYUP;
    let _ = WM_LBUTTONUP;
    let _ = WM_RBUTTONUP;
    let _ = WM_CONTEXTMENU;
    let _ = WM_DESTROY;
    let _ = WM_CLOSE;
    let _ = WM_NCHITTEST;
    let _ = WM_COPYDATA;
    let _ = WS_OVERLAPPEDWINDOW;
    let _ = WS_POPUP;
    let _ = WS_VISIBLE;
    let _ = WS_EX_TOOLWINDOW;
    let _ = WS_EX_TOPMOST;
    let _ = SW_SHOW;
    let _ = SW_HIDE;
    let _ = SW_RESTORE;
    let _ = SW_SHOWNORMAL;
    let _ = ES_LEFT;
    let _ = ES_AUTOHSCROLL;
    let _ = ES_MULTILINE;
    let _ = GWL_STYLE;
    let _ = GA_ROOT;
    let _ = SMTO_BLOCK;
    let _ = PM_REMOVE;
    let _ = MB_OK;
    let _ = MB_ICONERROR;
}

/// 热键、键盘钩子与鼠标跟踪。
fn probe_hotkey_apis() {
    use windows::Win32::System::Threading::AttachThreadInput;
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    let _ = RegisterHotKey;
    let _ = UnregisterHotKey;
    let _ = SetWindowsHookExW;
    let _ = UnhookWindowsHookEx;
    let _ = CallNextHookEx;
    let _ = GetAsyncKeyState;
    let _ = keybd_event;
    let _ = AttachThreadInput;
    let _ = TrackMouseEvent;

    let _ = size_of::<KBDLLHOOKSTRUCT>();
    let _ = size_of::<TRACKMOUSEEVENT>();
    let _ = WM_HOTKEY;
    let _ = WH_KEYBOARD_LL;
    let _ = LLKHF_UP;
    let _ = MOD_ALT;
    let _ = MOD_CONTROL;
    let _ = MOD_SHIFT;
    let _ = MOD_WIN;
    let _ = MOD_NOREPEAT;
    let _ = VK_CONTROL;
    let _ = VK_LCONTROL;
    let _ = VK_F24;
}

/// 托盘图标、菜单与外壳执行。
fn probe_tray_shell_apis() {
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    let _ = Shell_NotifyIconW;
    let _ = CreatePopupMenu;
    let _ = AppendMenuW::<PCWSTR>;
    let _ = TrackPopupMenu;
    let _ = DestroyMenu;
    let _ = SetWindowSubclass;
    let _ = RemoveWindowSubclass;
    let _ = DefSubclassProc;
    let _ = ShellExecuteW::<PCWSTR, PCWSTR, PCWSTR, PCWSTR>;
    let _ = SHGetFileInfoW::<PCWSTR>;
    let _ = SHOpenFolderAndSelectItems;

    let _ = size_of::<NOTIFYICONDATAW>();
    let _ = size_of::<SHFILEINFOW>();
    let _ = NIM_ADD;
    let _ = NIM_MODIFY;
    let _ = NIM_DELETE;
    let _ = NIM_SETFOCUS;
    let _ = NIM_SETVERSION;
    let _ = NIF_MESSAGE;
    let _ = NIF_ICON;
    let _ = NIF_TIP;
    let _ = NIF_SHOWTIP;
    let _ = MF_STRING;
    let _ = MF_SEPARATOR;
    let _ = MF_CHECKED;
    let _ = TPM_RIGHTBUTTON;
    let _ = TPM_NONOTIFY;
    let _ = TPM_RETURNCMD;
}

/// GDI 绘制、离屏缓冲与显示器信息。
fn probe_gdi_apis() {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::WindowsAndMessaging::DrawIconEx;

    let _ = CreateSolidBrush;
    let _ = CreatePen;
    let _ = CreateFontW::<PCWSTR>;
    let _ = SelectObject;
    let _ = DeleteObject;
    let _ = SetTextColor;
    let _ = SetBkColor;
    let _ = SetBkMode;
    let _ = FillRect;
    let _ = RoundRect;
    let _ = DrawTextW;
    let _ = ExtTextOutW::<PCWSTR>;
    let _ = TextOutW;
    let _ = GetTextExtentPoint32W;
    let _ = CreateCompatibleDC;
    let _ = CreateCompatibleBitmap;
    let _ = CreateDIBSection;
    let _ = BitBlt;
    let _ = GetDC;
    let _ = ReleaseDC;
    let _ = MonitorFromPoint;
    let _ = GetMonitorInfoW;
    let _ = DrawIconEx;
    let _ = GetDeviceCaps;

    let _ = size_of::<PAINTSTRUCT>();
    let _ = size_of::<BITMAPINFO>();
    let _ = size_of::<MONITORINFO>();
    let _ = DT_SINGLELINE;
    let _ = DT_LEFT;
    let _ = DT_VCENTER;
    let _ = DT_END_ELLIPSIS;
    let _ = DT_NOPREFIX;
    let _ = DT_CALCRECT;
    let _ = PS_SOLID;
    let _ = NULL_PEN;
    let _ = NULL_BRUSH;
    let _ = HOLLOW_BRUSH;
    let _ = DIB_RGB_COLORS;
    let _ = BI_RGB;
    let _ = SRCCOPY;
    let _ = TRANSPARENT;
    let _ = OPAQUE;
}

/// DWM 窗口属性。
fn probe_dwm_apis() {
    use windows::Win32::Graphics::Dwm::*;

    let _ = DwmSetWindowAttribute;
    let _ = DWMWA_USE_IMMERSIVE_DARK_MODE;
    let _ = DWMWA_WINDOW_CORNER_PREFERENCE;
    let _ = DWMWA_SYSTEMBACKDROP_TYPE;
    let _ = DWMWA_CLOAK;
    let _ = DWMWA_BORDER_COLOR;
}

/// 进程、线程、事件、互斥体与句柄。
fn probe_process_thread_apis() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::*;

    let _ = GetCurrentThreadId;
    let _ = GetCurrentProcessId;
    let _ = OpenProcess;
    let _ = QueryFullProcessImageNameW;
    let _ = CreateEventW::<PCWSTR>;
    let _ = SetEvent;
    let _ = WaitForSingleObject;
    let _ = CreateMutexW::<PCWSTR>;
    let _ = ReleaseMutex;
    let _ = CloseHandle;
}

/// 模块路径与注册表。
fn probe_module_registry_apis() {
    use windows::Win32::System::LibraryLoader::*;
    use windows::Win32::System::Registry::*;

    let _ = GetModuleHandleW::<PCWSTR>;
    let _ = GetModuleFileNameW;
    let _ = RegGetValueW::<PCWSTR, PCWSTR>;
    let _ = RegSetValueExW::<PCWSTR>;
    let _ = RegDeleteValueW::<PCWSTR>;
    let _ = RegCreateKeyExW::<PCWSTR, PCWSTR>;
    let _ = RegCloseKey;
}

/// DPI 感知与换算。
fn probe_dpi_apis() {
    use windows::Win32::UI::HiDpi::*;

    let _ = SetProcessDpiAwarenessContext;
    let _ = GetDpiForWindow;
    let _ = GetDpiForMonitor;
}

/// 跨进程控制消息。
fn probe_ipc_apis() {
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;

    let _ = size_of::<COPYDATASTRUCT>();
}

/// 文件系统与异步 IO。
fn probe_file_apis() {
    use windows::Win32::Storage::FileSystem::*;
    use windows::Win32::System::IO::*;

    let _ = ReadDirectoryChangesW;
    let _ = CancelIoEx;
    let _ = GetOverlappedResult;
    let _ = CreateFileW::<PCWSTR>;

    let _ = size_of::<FILE_NOTIFY_INFORMATION>();
    let _ = size_of::<OVERLAPPED>();
}

/// WinEvent 钩子与 COM 初始化。
fn probe_win_event_com_apis() {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent};

    let _ = SetWinEventHook;
    let _ = UnhookWinEvent;
    let _ = CoInitializeEx;
    let _ = CoUninitialize;
}

/// 依赖白名单可用性（serde_json、rusqlite bundled）。
fn probe_dependencies() {
    let _ = serde_json::Value::Null;
    let _ = size_of::<rusqlite::Connection>();
}

/// 契约修订补充：控制窗口、消息框、定时器、外部控制与输入状态。
fn probe_contract_revision_apis() {
    use windows::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, GetLastError,
    };
    use windows::Win32::System::Threading::OpenMutexW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, GetKeyState, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, KillTimer, MessageBoxW, RegisterWindowMessageW, SetTimer, SetWindowTextW,
    };

    let _ = RegisterWindowMessageW::<PCWSTR>;
    let _ = MessageBoxW::<PCWSTR, PCWSTR>;
    let _ = SetTimer;
    let _ = KillTimer;
    let _ = GetCursorPos;
    let _ = OpenMutexW::<PCWSTR>;
    let _ = GetLastError;
    let _ = ERROR_ALREADY_EXISTS;
    let _ = ERROR_CLASS_ALREADY_EXISTS;
    let _ = SetFocus;
    let _ = GetFocus;
    let _ = GetKeyState;
    let _ = SetWindowTextW::<PCWSTR>;
}

/// R0b 补充：资源管理器定位（PIDL）、本地时间、调试输出、IME、控件主题。
fn probe_extra_feature_apis() {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Com::{CoTaskMemFree, IBindCtx};
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount64};
    use windows::Win32::UI::Controls::SetWindowTheme;
    use windows::Win32::UI::Input::Ime::{ImmGetContext, ImmReleaseContext};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};

    let _ = SHParseDisplayName::<PCWSTR, Option<&IBindCtx>>;
    let _ = SHOpenFolderAndSelectItems;
    let _ = size_of::<ITEMIDLIST>();
    let _ = CoTaskMemFree;
    let _ = GetLocalTime;
    let _ = size_of::<SYSTEMTIME>();
    let _ = GetTickCount64;
    let _ = OutputDebugStringW::<PCWSTR>;
    let _ = ImmGetContext;
    let _ = ImmReleaseContext;
    let _ = SetWindowTheme::<PCWSTR, PCWSTR>;
}

/// 触发 Rust 编译期 API/常量类型检查。
fn probe_all() {
    probe_window_apis();
    probe_hotkey_apis();
    probe_tray_shell_apis();
    probe_gdi_apis();
    probe_dwm_apis();
    probe_process_thread_apis();
    probe_module_registry_apis();
    probe_dpi_apis();
    probe_ipc_apis();
    probe_file_apis();
    probe_win_event_com_apis();
    probe_contract_revision_apis();
    probe_extra_feature_apis();
    probe_dependencies();
    probe_crate_types();
    probe_pass2_contracts();
    probe_pass2_win32_apis();
}

/// Pass 2 契约：新模块的公共签名、常量类型与 `Send + Sync`（只编译不调用）。
fn probe_pass2_contracts() {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use windows::Win32::UI::WindowsAndMessaging::WM_APP;

    use oml::config::{BuiltinConfig, Config};
    use oml::filesearch::{FileHit, FileSearchWorker};
    use oml::index_service::{
        FULL_SCAN_MAX_AGE, IndexService, MAINTENANCE_BATCH, MAINTENANCE_INTERVAL,
        MAX_MAINTENANCE_RETRIES, ServiceStatus, WATCH_RESTART_BACKOFF,
    };
    use oml::indexer::{
        BATCH_TREE_DIR_LIMIT, CANDIDATE_CAP, CANDIDATE_FACTOR, FileIndex, INDEX_FILENAME,
        IndexError, IndexStats, MaintOp, MaintOutcome, SCHEMA_VERSION, ScanProgress,
        ScanProgressCallback,
    };
    use oml::messages::WM_APP_PROBE_RESULT;
    use oml::settings_form::{
        BOOL_FIELDS, BUILTIN_LIST_LABELS, BUILTIN_RAW_KEYS, FILE_SEARCH_MAX_LABEL,
        FILE_SEARCH_MODE_LABEL, FieldErrors, LABELS, RANGES, merge_settings,
        validate_settings_input,
    };
    use oml::ui::settings::{SettingsDialog, SettingsHooks};
    use oml::watcher::{
        ChangeBatch, ChangeCallback, ChangeCoalescer, DirectoryWatcher, ErrorCallback,
        OverflowCallback, PathPredicate, parse_changes,
    };

    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FileIndex>();
    assert_send_sync::<ChangeCoalescer>();
    assert_send_sync::<DirectoryWatcher>();
    assert_send_sync::<IndexService>();

    fn assert_value_traits<T: std::fmt::Debug + Clone + Default + PartialEq + Eq>() {}
    assert_value_traits::<IndexStats>();
    assert_value_traits::<ServiceStatus>();
    fn assert_copy<T: Copy>() {}
    assert_copy::<ScanProgress>();

    // indexer
    let _: i32 = SCHEMA_VERSION;
    let _: &str = INDEX_FILENAME;
    let _: usize = CANDIDATE_FACTOR;
    let _: usize = CANDIDATE_CAP;
    let _: fn(u32) -> bool = oml::indexer::is_reparse_point;
    let _: fn() -> Vec<String> = oml::indexer::default_roots;
    let _: fn(&IndexError) -> String = IndexError::to_string;
    let _: fn(&Path, Option<&[String]>, &[String], &[String]) -> Result<FileIndex, IndexError> =
        FileIndex::open;
    let _: fn(&FileIndex, bool, Option<ScanProgressCallback>) -> Result<(), IndexError> =
        FileIndex::start_scan;
    let _: fn(&FileIndex) = FileIndex::cancel_scan;
    let _: fn(&FileIndex, Option<Duration>) -> bool = FileIndex::wait_idle;
    let _: fn(&FileIndex, &str) -> bool = FileIndex::is_path_excluded;
    let _: fn(&FileIndex) -> IndexStats = FileIndex::stats;
    let _: fn(&FileIndex, &str) -> Result<usize, IndexError> = FileIndex::rescan_dir;
    let _: fn(&FileIndex, &str) -> Result<(usize, usize), IndexError> = FileIndex::remove_subtree;
    let _: fn(&FileIndex, &str) -> Result<usize, IndexError> = FileIndex::rescan_tree;
    let _: fn(&FileIndex, &[String], usize) -> Vec<FileHit> = FileIndex::search;
    let _: fn(&FileIndex, Option<Duration>) -> bool = FileIndex::close;
    let _: ScanProgressCallback = Arc::new(|_: ScanProgress| {});

    // 批量维护契约（p2h）
    let _: usize = BATCH_TREE_DIR_LIMIT;
    let _: fn(&FileIndex, &[MaintOp]) -> Result<MaintOutcome, IndexError> =
        FileIndex::run_maintenance;
    fn assert_maint_op_traits<T: std::fmt::Debug + Clone + PartialEq + Eq>() {}
    assert_maint_op_traits::<MaintOp>();
    assert_value_traits::<MaintOutcome>();
    let op_rescan_dir = MaintOp::RescanDir(String::new());
    let op_remove_subtree = MaintOp::RemoveSubtree(String::new());
    let op_rescan_tree = MaintOp::RescanTree(String::new());
    let _: [MaintOp; 3] = [op_rescan_dir, op_remove_subtree, op_rescan_tree];
    let outcome = MaintOutcome::default();
    let _: &Vec<String> = &outcome.done;
    let _: &Vec<String> = &outcome.failed;
    let _: &Vec<String> = &outcome.deferred;

    // watcher
    let _: fn(&[u8]) -> Vec<(u32, String)> = parse_changes;
    let _: ChangeBatch = ChangeBatch::default();
    let _: PathPredicate = Arc::new(|_: &str| false);
    let _: ChangeCallback = Arc::new(|_: &str| {});
    let _: OverflowCallback = Arc::new(|_root: &str| {});
    let _: ErrorCallback = Arc::new(|_: &str| {});
    let _: fn(Option<&str>, Option<PathPredicate>, usize) -> ChangeCoalescer = ChangeCoalescer::new;
    let _: fn(&ChangeCoalescer) -> bool = ChangeCoalescer::overflowed;
    let _: fn(&ChangeCoalescer) -> usize = ChangeCoalescer::pending_count;
    let _: fn(&ChangeCoalescer, &str) = ChangeCoalescer::mark_overflow;
    let _: fn(&ChangeCoalescer, &str) = ChangeCoalescer::add;
    let _: fn(&ChangeCoalescer, usize) -> ChangeBatch = ChangeCoalescer::take_batch;
    let _: fn(
        &str,
        ChangeCallback,
        Option<PathPredicate>,
        Option<OverflowCallback>,
        Option<ErrorCallback>,
        usize,
    ) -> Result<DirectoryWatcher, String> = DirectoryWatcher::new;
    let _: fn(&DirectoryWatcher) -> Result<(), String> = DirectoryWatcher::start;
    let _: fn(&DirectoryWatcher) -> bool = DirectoryWatcher::is_alive;
    let _: fn(&DirectoryWatcher, Duration) = DirectoryWatcher::stop;

    // index_service
    let _: Duration = FULL_SCAN_MAX_AGE;
    let _: usize = MAINTENANCE_BATCH;
    let _: Duration = MAINTENANCE_INTERVAL;
    let _: usize = MAX_MAINTENANCE_RETRIES;
    let _: Duration = WATCH_RESTART_BACKOFF;
    let _: fn(&BuiltinConfig, &Path) -> IndexService = IndexService::new;
    let _: fn(&IndexService) -> Result<(), String> = IndexService::start;
    let _: fn(&IndexService) -> Result<(), String> = IndexService::activate;
    let _: fn(&IndexService) = IndexService::deactivate;
    let _: fn(&IndexService) -> Result<(), String> = IndexService::ensure_ready;
    let _: fn(&IndexService) -> Result<(), String> = IndexService::rebuild;
    let _: fn(&IndexService, &BuiltinConfig) -> Result<(), String> = IndexService::reconfigure;
    let _: fn(&IndexService, &[String], usize) -> Vec<FileHit> = IndexService::search;
    let _: fn(&IndexService) -> ServiceStatus = IndexService::status;
    let _: fn(&IndexService) = IndexService::shutdown;
    let _: fn(&IndexService, Duration) = IndexService::set_scan_start_retry_backoff_for_test;
    let _: fn(&IndexService, Option<Arc<dyn Fn() + Send + Sync>>) =
        IndexService::set_deactivate_hook_for_test;
    let _: fn(&IndexService) -> usize = IndexService::coalescer_pending_count;

    // settings_form
    let _: fn(&serde_json::Value) -> Result<serde_json::Value, FieldErrors> =
        validate_settings_input;
    let _: fn(&serde_json::Value, &serde_json::Value) -> serde_json::Value = merge_settings;
    let _: [(&str, i64, i64); 4] = RANGES;
    let _: [(&str, &str); 4] = LABELS;
    let _: [&str; 3] = BOOL_FIELDS;
    let _: &str = FILE_SEARCH_MODE_LABEL;
    let _: &str = FILE_SEARCH_MAX_LABEL;
    let _: [(&str, &str); 3] = BUILTIN_LIST_LABELS;
    let _: [(&str, &str); 3] = BUILTIN_RAW_KEYS;

    // ui/settings.rs
    fn _hooks_fields(hooks: SettingsHooks) {
        let _: Arc<dyn Fn(&Config) -> Result<(), String> + Send + Sync> = hooks.save;
        let _: Option<Arc<dyn Fn() -> Result<(), String> + Send + Sync>> = hooks.rebuild_index;
        let _: Arc<dyn Fn() -> String + Send + Sync> = hooks.index_status;
    }
    let _: fn(isize, &Config, SettingsHooks) -> Result<SettingsDialog, String> =
        SettingsDialog::open;
    let _: fn(&SettingsDialog) -> isize = SettingsDialog::hwnd;
    let _: fn(&SettingsDialog) -> bool = SettingsDialog::is_open;
    let _: fn(&SettingsDialog) = SettingsDialog::focus;
    let _: fn(&SettingsDialog) = SettingsDialog::close;

    // cli / launcher / filesearch / messages / theme / paint
    let _: fn() -> i32 = oml::cli::main;
    let _: fn(&[String]) -> i32 = oml::cli::run;
    let _: fn() -> String = oml::cli::usage;
    let _: fn() -> Result<(), String> = oml::launcher::launch_detached;
    let _: u32 = WM_APP_PROBE_RESULT;
    let _: fn(&FileSearchWorker, Option<Arc<IndexService>>) = FileSearchWorker::set_index_service;
    let _: fn(&str, u32, i32) -> oml::ui::theme::Theme = oml::ui::theme::theme_for;
    let _: fn(&mut oml::ui::paint::Painter, bool) = oml::ui::paint::Painter::set_show_process;

    // 常量取值（仅编译期）
    const _: () = assert!(SCHEMA_VERSION == 2);
    const _: () = assert!(CANDIDATE_FACTOR == 20);
    const _: () = assert!(CANDIDATE_CAP == 2000);
    const _: () = assert!(INDEX_FILENAME.len() == 13);
    const _: () = assert!(FULL_SCAN_MAX_AGE.as_secs() == 24 * 60 * 60);
    const _: () = assert!(MAINTENANCE_BATCH == 1000);
    const _: () = assert!(MAINTENANCE_INTERVAL.as_secs() == 1);
    const _: () = assert!(MAX_MAINTENANCE_RETRIES == 3);
    const _: () = assert!(WATCH_RESTART_BACKOFF.as_secs() == 10);
    const _: () = assert!(RANGES[0].1 == 100 && RANGES[0].2 == 1000);
    const _: () = assert!(RANGES[1].1 == 400 && RANGES[1].2 == 1600);
    const _: () = assert!(RANGES[2].1 == 8 && RANGES[2].2 == 32);
    const _: () = assert!(RANGES[3].1 == 3 && RANGES[3].2 == 50);
    const _: () = assert!(BOOL_FIELDS.len() == 3);
    const _: () = assert!(BUILTIN_LIST_LABELS.len() == 3);
    const _: () = assert!(BUILTIN_RAW_KEYS.len() == 3);
    const _: () = assert!(WM_APP_PROBE_RESULT == WM_APP + 13);
}

/// Pass 2 用到的 Win32 API 与常量（只编译不调用）。
fn probe_pass2_win32_apis() {
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_ACCESS,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY, FILE_NOTIFY_CHANGE_SIZE,
        ReadDirectoryChangesW,
    };
    use windows::Win32::System::Com::CoInitializeEx;
    use windows::Win32::System::Console::SetConsoleOutputCP;
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::UI::Shell::{BROWSEINFOW, SHBrowseForFolderW};
    use windows::Win32::UI::WindowsAndMessaging::{
        BM_GETCHECK, BS_AUTOCHECKBOX, CB_GETCURSEL, CBS_DROPDOWNLIST, CreateWindowExW, GetDlgItem,
        SendMessageW, WM_GETTEXT,
    };

    let _ = ReadDirectoryChangesW;
    let _ = CancelIoEx;
    let _ = GetOverlappedResult;
    let _ = CreateEventW::<PCWSTR>;
    let _ = CreateFileW::<PCWSTR>;
    let _ = WaitForSingleObject;
    let _ = size_of::<OVERLAPPED>();
    let _ = FILE_NOTIFY_CHANGE_FILE_NAME;
    let _ = FILE_NOTIFY_CHANGE_DIR_NAME;
    let _ = FILE_NOTIFY_CHANGE_ATTRIBUTES;
    let _ = FILE_NOTIFY_CHANGE_SIZE;
    let _ = FILE_NOTIFY_CHANGE_LAST_WRITE;
    let _ = FILE_NOTIFY_CHANGE_LAST_ACCESS;
    let _ = FILE_NOTIFY_CHANGE_CREATION;
    let _ = FILE_NOTIFY_CHANGE_SECURITY;
    let _ = CoInitializeEx;
    let _ = SHBrowseForFolderW;
    let _ = size_of::<BROWSEINFOW>();
    let _ = SetConsoleOutputCP;
    let _ = GetDlgItem;
    let _ = SendMessageW;
    let _ = BM_GETCHECK;
    let _ = CB_GETCURSEL;
    let _ = WM_GETTEXT;
    let _ = BS_AUTOCHECKBOX;
    let _ = CBS_DROPDOWNLIST;
    let _ = CreateWindowExW::<PCWSTR, PCWSTR>;
    let _: PCWSTR = windows::core::w!("BUTTON");
    let _: PCWSTR = windows::core::w!("EDIT");
    let _: PCWSTR = windows::core::w!("STATIC");
    let _: PCWSTR = windows::core::w!("COMBOBOX");
}

/// 冻结几何/消息类型可被外部使用。
fn probe_crate_types() {
    use oml::messages::{
        CONTROL_TITLE, ControlAction, HotkeySource, WM_APP_FILE_RESULT, WM_APP_HOTKEY, WM_APP_TRAY,
        WM_CONTROL,
    };
    use oml::win::geom::Rect;

    let _ = Rect::default().width();
    let _ = HotkeySource::DoubleCtrl.as_u32();
    let _ = ControlAction::Toggle.as_u32();
    let _ = WM_CONTROL + WM_APP_TRAY + WM_APP_FILE_RESULT + WM_APP_HOTKEY;
    let _ = CONTROL_TITLE;
}
