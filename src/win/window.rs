//! 顶层窗口枚举、前景窗口查询、窗口激活与显示器信息。

use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, WIN32_ERROR};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::Storage::Packaging::Appx::{GetApplicationUserModelId, GetPackageFamilyName};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_F24, VK_MENU, keybd_event,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, FLASHW_ALL, FLASHW_TIMERNOFG, FLASHWINFO, FindWindowExW,
    FlashWindowEx, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SM_CXSCREEN, SM_CYSCREEN, SW_RESTORE,
    SW_SHOW, SetForegroundWindow, ShowWindow, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::win::geom::Rect;
use crate::win::handle::OwnedHandle;
use crate::win::msg::{catch_panic, hwnd as to_hwnd};

/// 窗口条目，供搜索排序与面板展示使用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowItem {
    pub hwnd: isize,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    pub exe_path: String,
    pub exe_name: String,
    /// UWP 应用的 AUMID（`包族名!AppId`），普通桌面窗口为空。
    pub aumid: Option<String>,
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

/// 判断一个顶层窗口是否应纳入窗口候选。
///
/// 规则与 Python 版 `collect_windows` 一致：可见、未被 DWM cloaked、标题非空、
/// 非工具窗口（带 `WS_EX_APPWINDOW` 的除外）、没有 owner，且 PID 不在排除列表。
pub fn is_candidate(
    visible: bool,
    cloaked: bool,
    title: &str,
    ex_style: isize,
    owner: isize,
    pid: u32,
    exclude_pids: &[u32],
) -> bool {
    if !visible || cloaked || title.is_empty() {
        return false;
    }
    let tool_window = (ex_style & (WS_EX_TOOLWINDOW.0 as isize)) != 0;
    let app_window = (ex_style & (WS_EX_APPWINDOW.0 as isize)) != 0;
    if tool_window && !app_window {
        return false;
    }
    if owner != 0 {
        return false;
    }
    !exclude_pids.contains(&pid)
}

unsafe extern "system" fn enum_windows_proc(raw: HWND, lparam: LPARAM) -> BOOL {
    catch_panic(BOOL(1), || {
        // SAFETY: `lparam` 是本次 `EnumWindows` 调用中传入的 `&mut Vec<isize>` 裸指针，
        // 仅在调用期间、同一线程上使用，且 `handles` 在调用返回前保持存活。
        let handles = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
        handles.push(raw.0 as isize);
        BOOL(1)
    })
}

fn top_level_hwnds() -> Vec<isize> {
    let mut handles: Vec<isize> = Vec::new();
    let ptr = (&raw mut handles) as isize;
    // SAFETY: 回调只在 `EnumWindows` 同步执行期间访问 `ptr` 指向的 `handles`；
    // 回调经 `catch_panic` 包装，不会让 panic 穿过 FFI。
    let _ = unsafe { EnumWindows(Some(enum_windows_proc), LPARAM(ptr)) };
    handles
}

fn window_title(raw: isize) -> String {
    // SAFETY: `GetWindowTextLengthW` 只查询窗口标题长度，对无效句柄返回 0 并设置错误码。
    let length = unsafe { GetWindowTextLengthW(to_hwnd(raw)) };
    if length <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; length as usize + 1];
    // SAFETY: 缓冲区长度足够容纳 `length + 1` 个 UTF-16 码元，Windows 最多写入该长度。
    let copied = unsafe { GetWindowTextW(to_hwnd(raw), &mut buf) };
    let n = usize::try_from(copied).unwrap_or(0).min(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn window_class(raw: isize) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: 传入本函数栈上长度为 256 的可写缓冲区，`GetClassNameW` 最多写入缓冲区长度。
    let copied = unsafe { GetClassNameW(to_hwnd(raw), &mut buf) };
    let n = usize::try_from(copied).unwrap_or(0).min(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn window_pid(raw: isize) -> u32 {
    let mut pid = 0u32;
    // SAFETY: `pid` 是本函数栈上的有效输出变量，`GetWindowThreadProcessId` 写入 PID。
    unsafe { GetWindowThreadProcessId(to_hwnd(raw), Some(&mut pid)) };
    pid
}

fn is_cloaked(raw: isize) -> bool {
    let mut value = 0u32;
    // SAFETY: `value` 是有效可写变量，长度与 `DWM_CLOAKED` 属性要求的 `u32` 一致。
    let ok = unsafe {
        DwmGetWindowAttribute(
            to_hwnd(raw),
            DWMWA_CLOAKED,
            (&raw mut value).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    }
    .is_ok();
    ok && value != 0
}

fn ex_style(raw: isize) -> isize {
    // SAFETY: `GetWindowLongPtrW` 只读取窗口样式；无效句柄时返回 0。
    unsafe { GetWindowLongPtrW(to_hwnd(raw), GWL_EXSTYLE) }
}

fn owner_hwnd(raw: isize) -> isize {
    // SAFETY: `GetWindow` 只读取窗口关系；没有 owner 时失败或返回空句柄。
    unsafe { GetWindow(to_hwnd(raw), GW_OWNER) }
        .map(|owner| owner.0 as isize)
        .unwrap_or(0)
}

fn exe_path(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    // SAFETY: `OpenProcess` 只接收标量参数，失败返回 `Err`，成功返回拥有的进程句柄。
    let raw_handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(_) => return String::new(),
    };
    let handle = match OwnedHandle::new(raw_handle.0 as isize) {
        Ok(handle) => handle,
        Err(_) => return String::new(),
    };
    let mut buf = vec![0u16; 32768];
    let mut size = buf.len() as u32;
    // SAFETY: `handle.raw()` 是刚取得的有效进程句柄并由 `OwnedHandle` 保持存活；
    // `buf` 可写且长度等于初始 `size`，API 失败时不采用缓冲区内容。
    let ok = unsafe {
        QueryFullProcessImageNameW(
            HANDLE(handle.raw() as *mut c_void),
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
    }
    .is_ok();
    if !ok {
        return String::new();
    }
    let n = (size as usize).min(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn exe_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

const APP_FRAME_HOST_EXE: &str = "ApplicationFrameHost.exe";
const APP_FRAME_CLASS: &str = "ApplicationFrameWindow";

/// 判断顶层窗口是否由 UWP 宿主（`ApplicationFrameHost.exe`）托管。
fn is_uwp_host(class_name: &str, host_exe_name: &str) -> bool {
    class_name == APP_FRAME_CLASS || host_exe_name.eq_ignore_ascii_case(APP_FRAME_HOST_EXE)
}

/// 查找 `ApplicationFrameWindow` 下的真实 `CoreWindow` 子窗口。
///
/// `FindWindowExW` 只查询父窗口的子窗口关系，不向其他线程发送窗口消息；仅对 UWP 宿主调用。
fn core_window_hwnd(frame: isize) -> Option<isize> {
    // SAFETY: `frame` 来自 `EnumWindows` 返回的顶层窗口；类名为静态 UTF-16 常量。
    let child = unsafe {
        FindWindowExW(
            Some(to_hwnd(frame)),
            None,
            w!("Windows.UI.Core.CoreWindow"),
            PCWSTR::null(),
        )
    }
    .ok()?;
    let raw = child.0 as isize;
    (raw != 0).then_some(raw)
}

/// 查询进程的 AUMID 或包族名（字符串形式由 `full_aumid` 决定）。
fn query_app_model_string(pid: u32, full_aumid: bool) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: `OpenProcess` 只接收标量参数，失败返回 `Err`，成功返回拥有的进程句柄。
    let raw_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let handle = OwnedHandle::new(raw_handle.0 as isize).ok()?;
    let process = HANDLE(handle.raw() as *mut c_void);
    let query: unsafe fn(HANDLE, *mut u32, Option<PWSTR>) -> WIN32_ERROR = if full_aumid {
        GetApplicationUserModelId
    } else {
        GetPackageFamilyName
    };
    let mut length = 0u32;
    // SAFETY: 首次调用传空缓冲区以取得所需长度；`process` 是有效进程句柄。
    let _ = unsafe { query(process, &mut length, None) };
    if length == 0 {
        return None;
    }
    let mut buf = vec![0u16; length as usize];
    // SAFETY: `buf` 长度等于 API 返回的所需长度，`length` 是可写长度变量。
    let status = unsafe { query(process, &mut length, Some(PWSTR(buf.as_mut_ptr()))) };
    if status.0 != 0 {
        return None;
    }
    let n = (length as usize).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..n]);
    let text = text.trim_end_matches('\0');
    (!text.is_empty()).then(|| text.to_string())
}

/// 取进程的 AUMID（`包族名!AppId`）；取不到时退回包族名。
fn process_aumid(pid: u32) -> Option<String> {
    query_app_model_string(pid, true).or_else(|| query_app_model_string(pid, false))
}

struct UwpTarget {
    pid: u32,
    exe_path: String,
    exe_name: String,
    aumid: Option<String>,
}

/// 解析 UWP 宿主窗口的真实进程、exe 名与 AUMID。
///
/// 子窗口不存在（宿主未挂上 CoreWindow 或不是 UWP）时返回 `None`，调用方保持原样。
fn resolve_uwp_host(frame: isize, class_name: &str, host_exe_name: &str) -> Option<UwpTarget> {
    if !is_uwp_host(class_name, host_exe_name) {
        return None;
    }
    let core = core_window_hwnd(frame)?;
    let pid = window_pid(core);
    if pid == 0 {
        return None;
    }
    let exe_path = exe_path(pid);
    let mut exe_name = exe_name(&exe_path);
    let aumid = process_aumid(pid);
    if exe_name.is_empty()
        && let Some(id) = &aumid
    {
        exe_name = id.clone();
    }
    Some(UwpTarget {
        pid,
        exe_path,
        exe_name,
        aumid,
    })
}

/// 枚举当前用户可切换的顶层窗口（按 Z 序，过滤不可见/工具窗口等）。
pub fn collect_windows(exclude_pids: &[u32]) -> Vec<WindowItem> {
    let mut items = Vec::new();
    for raw in top_level_hwnds() {
        // SAFETY: `IsWindowVisible` 只查询窗口样式，对无效句柄返回 false。
        let visible = unsafe { IsWindowVisible(to_hwnd(raw)) }.as_bool();
        if !visible {
            continue;
        }
        let cloaked = is_cloaked(raw);
        if cloaked {
            continue;
        }
        let title = window_title(raw);
        if title.is_empty() {
            continue;
        }
        let style = ex_style(raw);
        let owner = owner_hwnd(raw);
        let pid = window_pid(raw);
        if !is_candidate(visible, cloaked, &title, style, owner, pid, exclude_pids) {
            continue;
        }
        let class_name = window_class(raw);
        let host_exe_path = exe_path(pid);
        let host_exe_name = exe_name(&host_exe_path);
        let (pid, exe_path, exe_name, aumid) =
            match resolve_uwp_host(raw, &class_name, &host_exe_name) {
                Some(target) => (target.pid, target.exe_path, target.exe_name, target.aumid),
                None => (pid, host_exe_path, host_exe_name, None),
            };
        items.push(WindowItem {
            hwnd: raw,
            title,
            class_name,
            pid,
            exe_path,
            exe_name,
            aumid,
        });
    }
    items
}

/// 返回当前前台窗口句柄（`GetForegroundWindow`）。
pub fn foreground_hwnd() -> Option<isize> {
    // SAFETY: `GetForegroundWindow` 无参数，只返回当前前台窗口句柄（无前台时为 0）。
    let raw = unsafe { GetForegroundWindow() }.0 as isize;
    (raw != 0).then_some(raw)
}

/// 尝试将指定窗口切到前台。
pub fn activate_window(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let target = to_hwnd(hwnd);
    // SAFETY: `IsIconic` 只查询窗口状态。
    if unsafe { IsIconic(target) }.as_bool() {
        // SAFETY: 最小化的窗口要先还原才可能到前台；`SW_SHOW` 不会还原最小化窗口。
        let _ = unsafe { ShowWindow(target, SW_RESTORE) };
    }
    if foreground_hwnd() == Some(hwnd) {
        return true;
    }
    // SAFETY: `SetForegroundWindow` 传入有效窗口句柄，无指针参数。
    let _ = unsafe { SetForegroundWindow(target) };
    if foreground_hwnd() == Some(hwnd) {
        return true;
    }
    // SAFETY: `keybd_event` 只注入一个无副作用的合成按键；先按下 F24 以获得前台切换许可。
    unsafe { keybd_event(VK_F24.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0) };
    // SAFETY: 把目标窗口提到 Z 序顶部；与 Python 版 `activate_window` 的顺序一致。
    let _ = unsafe { BringWindowToTop(target) };
    // SAFETY: 同上，第二次尝试把目标窗口切到前台。
    let _ = unsafe { SetForegroundWindow(target) };
    // SAFETY: 与上面的 F24 按下配对松开；无论切换是否成功都执行到这里。
    unsafe { keybd_event(VK_F24.0 as u8, 0, KEYEVENTF_KEYUP, 0) };
    foreground_hwnd() == Some(hwnd)
}

/// 闪烁指定窗口的任务栏按钮（与 Python `flash_window` 默认行为一致：5 次）。
pub fn flash_window(hwnd: isize) -> bool {
    let info = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd: to_hwnd(hwnd),
        dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
        uCount: 5,
        dwTimeout: 90,
    };
    // SAFETY: `info` 已完整初始化且在本调用期间存活，`FlashWindowEx` 只读取它。
    unsafe { FlashWindowEx(&info) }.as_bool()
}

/// 强制把指定窗口置前（用于前台锁场景的降级路径）。
pub fn force_foreground(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let target = to_hwnd(hwnd);
    // SAFETY: `GetCurrentThreadId` 无参数，返回当前线程 ID。
    let current_tid = unsafe { GetCurrentThreadId() };
    // SAFETY: `GetWindowThreadProcessId` 只查询窗口所属线程，不取消输出指针。
    let fg_tid = unsafe { GetWindowThreadProcessId(GetForegroundWindow(), None) };
    // SAFETY: 同上，查询目标窗口所属线程。
    let target_tid = unsafe { GetWindowThreadProcessId(target, None) };
    let mut attached: Vec<u32> = Vec::new();
    for tid in [fg_tid, target_tid] {
        if tid == 0 || tid == current_tid || attached.contains(&tid) {
            continue;
        }
        // SAFETY: 把当前线程的输入状态附加到两个有效 TID；返回真时记录以便稍后解除。
        if unsafe { AttachThreadInput(current_tid, tid, true) }.as_bool() {
            attached.push(tid);
        }
    }
    // SAFETY: `IsIconic` 只查询窗口是否最小化。
    if unsafe { IsIconic(target) }.as_bool() {
        // SAFETY: 还原最小化窗口；失败不影响后续切换尝试。
        let _ = unsafe { ShowWindow(target, SW_RESTORE) };
    } else {
        // SAFETY: 显示未最小化的目标窗口；返回值表示之前是否可见。
        let _ = unsafe { ShowWindow(target, SW_SHOW) };
    }
    // SAFETY: 合成一次 Alt 按下/松开以解除前台锁，不依赖指针参数。
    unsafe {
        keybd_event(VK_MENU.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_KEYUP, 0);
    }
    // SAFETY: 把目标窗口提到 Z 序顶部；即使失败仍继续尝试切换前台。
    let _ = unsafe { BringWindowToTop(target) };
    // SAFETY: 请求把目标窗口设为前台；结果以实际前台窗口为准。
    let _ = unsafe { SetForegroundWindow(target) };
    for tid in attached {
        // SAFETY: 解除此前成功附加的输入状态；失败不影响结果判断。
        let _ = unsafe { AttachThreadInput(current_tid, tid, false) };
    }
    if foreground_hwnd() == Some(hwnd) {
        return true;
    }
    let _ = flash_window(hwnd);
    false
}

/// 返回鼠标所在显示器的工作区与 DPI。
pub fn monitor_at_mouse() -> MonitorArea {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` 是栈上有效可写变量；失败时保持 (0, 0)。
    let got_cursor = unsafe { GetCursorPos(&mut point) }.is_ok();
    if !got_cursor {
        point = POINT { x: 0, y: 0 };
    }
    // SAFETY: `MonitorFromPoint` 按值接收坐标，返回包含该点的显示器句柄。
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let mut area = MonitorArea::default();
    // SAFETY: `MONITORINFO` 是纯 POD 结构；清零是合法初值，随后设置 `cbSize` 供 API 填写。
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    // SAFETY: `monitor` 来自 `MonitorFromPoint`；`info` 可写且 `cbSize` 已正确设置。
    let has_info = unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool();
    if has_info {
        area.work = info.rcWork.into();
    } else {
        // SAFETY: `GetSystemMetrics` 只接收标量索引并返回主屏尺寸。
        let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        // SAFETY: 同上，读取主屏高度。
        let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        area.work = Rect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
    }
    area.dpi = crate::win::dpi::dpi_for_monitor(monitor.0 as isize);
    area
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::msg::{register_class, wide};
    use windows::Win32::Foundation::{LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSEXW,
        WS_CHILD, WS_POPUP, WS_VISIBLE,
    };

    unsafe extern "system" fn plain_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: 透传给默认窗口过程。
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn register_plain(name: &str) -> Vec<u16> {
        let class_name = wide(name);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(plain_proc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        register_class(&class).expect("注册测试窗口类");
        class_name
    }

    fn create_window(
        class: &[u16],
        style: WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        parent: Option<HWND>,
    ) -> HWND {
        let title = wide("oml-uwp-test");
        // SAFETY: 类名与标题缓冲区在调用期间存活。
        unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                style,
                0,
                0,
                200,
                100,
                parent,
                None,
                None,
                None,
            )
        }
        .expect("创建测试窗口")
    }

    #[test]
    fn is_uwp_host_recognizes_class_or_exe() {
        assert!(is_uwp_host(
            "ApplicationFrameWindow",
            "ApplicationFrameHost.exe"
        ));
        assert!(is_uwp_host("SomeOtherClass", "applicationframehost.exe"));
        assert!(!is_uwp_host("Notepad", "notepad.exe"));
    }

    #[test]
    fn resolve_uwp_host_uses_core_window_process() {
        let frame_class = register_plain("ApplicationFrameWindow");
        let core_class = register_plain("Windows.UI.Core.CoreWindow");
        let frame = create_window(
            &frame_class,
            WS_POPUP | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            None,
        );
        let frame_raw = frame.0 as isize;

        assert!(
            resolve_uwp_host(frame_raw, "ApplicationFrameWindow", APP_FRAME_HOST_EXE).is_none(),
            "没有 CoreWindow 子窗口时应保持原样"
        );
        let core = create_window(
            &core_class,
            WS_CHILD | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            Some(frame),
        );
        assert_eq!(core_window_hwnd(frame_raw), Some(core.0 as isize));

        let target = resolve_uwp_host(frame_raw, "ApplicationFrameWindow", APP_FRAME_HOST_EXE)
            .expect("挂上 CoreWindow 子窗口后应解析出真实进程");
        assert_eq!(
            target.pid,
            std::process::id(),
            "PID 应来自 CoreWindow 子窗口"
        );
        let current = std::env::current_exe().expect("当前测试进程路径");
        let expected = exe_name(&current.to_string_lossy());
        assert!(
            target.exe_name.eq_ignore_ascii_case(&expected),
            "exe 名应来自真实进程：{} vs {expected}",
            target.exe_name
        );
        assert_eq!(
            target.exe_path.to_lowercase(),
            current.to_string_lossy().to_lowercase()
        );
        assert!(target.aumid.is_none(), "未打包测试进程不应有 AUMID");

        // SAFETY: 两个句柄都由本测试创建。
        unsafe {
            let _ = DestroyWindow(core);
            let _ = DestroyWindow(frame);
        }
    }
}
