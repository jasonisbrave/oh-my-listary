//! 顶层窗口枚举、前景窗口查询、窗口激活与显示器信息。

use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_F24, VK_MENU, keybd_event,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, FLASHW_ALL, FLASHW_TIMERNOFG, FLASHWINFO, FlashWindowEx,
    GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindow, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, SM_CXSCREEN, SM_CYSCREEN, SW_RESTORE, SW_SHOW, SetForegroundWindow,
    ShowWindow, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PWSTR};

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
        let exe_path = exe_path(pid);
        let exe_name = exe_name(&exe_path);
        let class_name = window_class(raw);
        items.push(WindowItem {
            hwnd: raw,
            title,
            class_name,
            pid,
            exe_path,
            exe_name,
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
