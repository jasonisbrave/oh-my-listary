"""Thin ctypes wrappers around the Win32 APIs used by oh-my-listary.

No DLL is injected into another process; every call here is a normal Win32
API call from our own process.
"""

from __future__ import annotations

import ctypes
from ctypes import wintypes
import os

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
dwmapi = ctypes.WinDLL("dwmapi", use_last_error=True)
shell32 = ctypes.WinDLL("shell32", use_last_error=True)
try:
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
except OSError:
    psapi = None
try:
    shcore = ctypes.WinDLL("shcore", use_last_error=True)
except OSError:
    shcore = None
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)


class MSG(ctypes.Structure):
    _fields_ = [
        ("hwnd", wintypes.HWND),
        ("message", wintypes.UINT),
        ("wParam", wintypes.WPARAM),
        ("lParam", wintypes.LPARAM),
        ("time", wintypes.DWORD),
        ("pt", wintypes.POINT),
    ]


class FLASHWINFO(ctypes.Structure):
    _fields_ = [
        ("cbSize", wintypes.UINT),
        ("hwnd", wintypes.HWND),
        ("dwFlags", wintypes.DWORD),
        ("uCount", wintypes.UINT),
        ("dwTimeout", wintypes.DWORD),
    ]


class MONITORINFO(ctypes.Structure):
    _fields_ = [
        ("cbSize", wintypes.DWORD),
        ("rcMonitor", wintypes.RECT),
        ("rcWork", wintypes.RECT),
        ("dwFlags", wintypes.DWORD),
    ]


class GUID(ctypes.Structure):
    _fields_ = [
        ("Data1", wintypes.DWORD),
        ("Data2", wintypes.WORD),
        ("Data3", wintypes.WORD),
        ("Data4", ctypes.c_ubyte * 8),
    ]


class NOTIFYICONDATAW(ctypes.Structure):
    _fields_ = [
        ("cbSize", wintypes.DWORD),
        ("hWnd", wintypes.HWND),
        ("uID", wintypes.UINT),
        ("uFlags", wintypes.UINT),
        ("uCallbackMessage", wintypes.UINT),
        ("hIcon", wintypes.HANDLE),
        ("szTip", wintypes.WCHAR * 128),
        ("dwState", wintypes.DWORD),
        ("dwStateMask", wintypes.DWORD),
        ("szInfo", wintypes.WCHAR * 256),
        ("uVersion", wintypes.UINT),
        ("szInfoTitle", wintypes.WCHAR * 64),
        ("dwInfoFlags", wintypes.DWORD),
        ("guidItem", GUID),
        ("hBalloonIcon", wintypes.HANDLE),
    ]


class RGBQUAD(ctypes.Structure):
    _fields_ = [
        ("rgbBlue", ctypes.c_ubyte),
        ("rgbGreen", ctypes.c_ubyte),
        ("rgbRed", ctypes.c_ubyte),
        ("rgbReserved", ctypes.c_ubyte),
    ]


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [
        ("biSize", wintypes.DWORD),
        ("biWidth", wintypes.LONG),
        ("biHeight", wintypes.LONG),
        ("biPlanes", wintypes.WORD),
        ("biBitCount", wintypes.WORD),
        ("biCompression", wintypes.DWORD),
        ("biSizeImage", wintypes.DWORD),
        ("biXPelsPerMeter", wintypes.LONG),
        ("biYPelsPerMeter", wintypes.LONG),
        ("biClrUsed", wintypes.DWORD),
        ("biClrImportant", wintypes.DWORD),
    ]


class BITMAPINFO(ctypes.Structure):
    _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", RGBQUAD * 1)]


class ICONINFO(ctypes.Structure):
    _fields_ = [
        ("fIcon", wintypes.BOOL),
        ("xHotspot", wintypes.DWORD),
        ("yHotspot", wintypes.DWORD),
        ("hbmMask", wintypes.HANDLE),
        ("hbmColor", wintypes.HANDLE),
    ]


WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)


class WNDCLASSW(ctypes.Structure):
    _fields_ = [
        ("style", wintypes.UINT),
        ("lpfnWndProc", WNDPROC),
        ("cbClsExtra", ctypes.c_int),
        ("cbWndExtra", ctypes.c_int),
        ("hInstance", wintypes.HINSTANCE),
        ("hIcon", wintypes.HANDLE),
        ("hCursor", wintypes.HANDLE),
        ("hbrBackground", wintypes.HANDLE),
        ("lpszMenuName", wintypes.LPCWSTR),
        ("lpszClassName", wintypes.LPCWSTR),
    ]


WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)


def _bind(fn, restype, argtypes):
    fn.restype = restype
    fn.argtypes = argtypes


_bind(user32.GetMessageW, wintypes.BOOL, [ctypes.POINTER(MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT])
_bind(user32.PeekMessageW, wintypes.BOOL, [ctypes.POINTER(MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT, wintypes.UINT])
_bind(user32.TranslateMessage, wintypes.BOOL, [ctypes.POINTER(MSG)])
_bind(user32.DispatchMessageW, None, [ctypes.POINTER(MSG)])
_bind(user32.PostThreadMessageW, wintypes.BOOL, [wintypes.DWORD, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM])
_bind(user32.RegisterHotKey, wintypes.BOOL, [wintypes.HWND, ctypes.c_int, wintypes.UINT, wintypes.UINT])
_bind(user32.UnregisterHotKey, wintypes.BOOL, [wintypes.HWND, ctypes.c_int])

HOOKPROC = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM)
_bind(user32.SetWindowsHookExW, wintypes.HHOOK, [ctypes.c_int, HOOKPROC, wintypes.HINSTANCE, wintypes.DWORD])
_bind(user32.UnhookWindowsHookEx, wintypes.BOOL, [wintypes.HHOOK])
_bind(user32.CallNextHookEx, ctypes.c_ssize_t, [wintypes.HHOOK, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM])
_bind(kernel32.GetModuleHandleW, wintypes.HINSTANCE, [wintypes.LPCWSTR])


class KBDLLHOOKSTRUCT(ctypes.Structure):
    _fields_ = [
        ("vkCode", wintypes.DWORD),
        ("scanCode", wintypes.DWORD),
        ("flags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ctypes.c_size_t),
    ]

_bind(user32.EnumWindows, wintypes.BOOL, [WNDENUMPROC, wintypes.LPARAM])
_bind(user32.IsWindowVisible, wintypes.BOOL, [wintypes.HWND])
_bind(user32.IsIconic, wintypes.BOOL, [wintypes.HWND])
_bind(user32.GetWindow, wintypes.HWND, [wintypes.HWND, wintypes.UINT])
_bind(user32.ShowWindow, wintypes.BOOL, [wintypes.HWND, ctypes.c_int])
_bind(user32.BringWindowToTop, wintypes.BOOL, [wintypes.HWND])
_bind(user32.SetForegroundWindow, wintypes.BOOL, [wintypes.HWND])
_bind(user32.GetForegroundWindow, wintypes.HWND, [])
_bind(user32.GetAncestor, wintypes.HWND, [wintypes.HWND, wintypes.UINT])
_bind(user32.GetWindowTextLengthW, ctypes.c_int, [wintypes.HWND])
_bind(user32.GetWindowTextW, ctypes.c_int, [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int])
_bind(user32.GetClassNameW, ctypes.c_int, [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int])
_bind(user32.GetWindowThreadProcessId, wintypes.DWORD, [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)])
_bind(user32.FlashWindowEx, wintypes.BOOL, [ctypes.POINTER(FLASHWINFO)])
_bind(user32.AttachThreadInput, wintypes.BOOL, [wintypes.DWORD, wintypes.DWORD, wintypes.BOOL])
_bind(user32.keybd_event, None, [wintypes.BYTE, wintypes.BYTE, wintypes.DWORD, ctypes.c_void_p])

_bind(kernel32.GetCurrentThreadId, wintypes.DWORD, [])
_bind(kernel32.OpenProcess, wintypes.HANDLE, [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD])
_bind(kernel32.CloseHandle, wintypes.BOOL, [wintypes.HANDLE])
_bind(kernel32.QueryFullProcessImageNameW, wintypes.BOOL, [wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD)])
_bind(kernel32.CreateMutexW, wintypes.HANDLE, [ctypes.c_void_p, wintypes.BOOL, wintypes.LPCWSTR])
_bind(kernel32.GetLogicalDrives, wintypes.DWORD, [])
_bind(kernel32.GetDriveTypeW, wintypes.UINT, [wintypes.LPCWSTR])
_bind(kernel32.CreateFileW, wintypes.HANDLE, [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE])
_bind(kernel32.ReadDirectoryChangesW, wintypes.BOOL, [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD, wintypes.BOOL, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p, ctypes.c_void_p])
_bind(kernel32.CreateEventW, wintypes.HANDLE, [ctypes.c_void_p, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR])
_bind(kernel32.WaitForSingleObject, wintypes.DWORD, [wintypes.HANDLE, wintypes.DWORD])
_bind(kernel32.GetOverlappedResult, wintypes.BOOL, [wintypes.HANDLE, ctypes.c_void_p, ctypes.POINTER(wintypes.DWORD), wintypes.BOOL])
_bind(kernel32.CancelIoEx, wintypes.BOOL, [wintypes.HANDLE, ctypes.c_void_p])

DRIVE_FIXED = 3
FILE_LIST_DIRECTORY = 0x0001
FILE_SHARE_READ = 0x00000001
FILE_SHARE_WRITE = 0x00000002
FILE_SHARE_DELETE = 0x00000004
OPEN_EXISTING = 3
FILE_FLAG_BACKUP_SEMANTICS = 0x02000000
FILE_FLAG_OVERLAPPED = 0x40000000
FILE_NOTIFY_CHANGE_FILE_NAME = 0x00000001
FILE_NOTIFY_CHANGE_DIR_NAME = 0x00000002
FILE_NOTIFY_CHANGE_ATTRIBUTES = 0x00000004
FILE_NOTIFY_CHANGE_SIZE = 0x00000008
FILE_NOTIFY_CHANGE_LAST_WRITE = 0x00000010
ERROR_IO_PENDING = 997
ERROR_NOTIFY_ENUM_DIR = 1022
WAIT_OBJECT_0 = 0
WAIT_TIMEOUT = 258
INFINITE = 0xFFFFFFFF
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value


def logical_drives() -> int:
    """返回逻辑磁盘位掩码（bit0 为 A:，bit25 为 Z:）。"""
    return int(kernel32.GetLogicalDrives())


def drive_type(root: str) -> int:
    """返回指定根目录（如 "C:\\\"）的驱动器类型。"""
    return int(kernel32.GetDriveTypeW(root))

# 单实例互斥量句柄：进程存活期间不关闭（关闭句柄会释放互斥量）。
_single_instance_mutex = None


def acquire_single_instance_lock(name: str) -> bool:
    """创建命名互斥量；已存在同名互斥量时返回 False，成功持有返回 True。"""
    global _single_instance_mutex
    handle = kernel32.CreateMutexW(None, False, name)
    if not handle:
        return False
    if ctypes.get_last_error() == ERROR_ALREADY_EXISTS:
        kernel32.CloseHandle(handle)
        return False
    _single_instance_mutex = handle
    return True


def single_instance_alive(name: str) -> bool:
    """同名互斥量当前是否已被其他句柄持有；不改变原持有状态。"""
    handle = kernel32.CreateMutexW(None, False, name)
    if not handle:
        return False
    try:
        return ctypes.get_last_error() == ERROR_ALREADY_EXISTS
    finally:
        kernel32.CloseHandle(handle)

_bind(dwmapi.DwmGetWindowAttribute, ctypes.c_long, [wintypes.HWND, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD])
_bind(shell32.ShellExecuteW, ctypes.c_void_p, [wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.LPCWSTR, ctypes.c_int])

_get_window_long = getattr(user32, "GetWindowLongPtrW", None) or user32.GetWindowLongW
_bind(_get_window_long, ctypes.c_ssize_t, [wintypes.HWND, ctypes.c_int])

GW_OWNER = 4
GWL_EXSTYLE = -20
WS_EX_TOOLWINDOW = 0x00000080
WS_EX_APPWINDOW = 0x00040000
DWMWA_CLOAKED = 14
SW_SHOW = 5
SW_RESTORE = 9
SW_SHOWNORMAL = 1
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
FLASHW_ALL = 0x0003
FLASHW_TIMERNOFG = 0x000C
WM_HOTKEY = 0x0312
WM_QUIT = 0x0012
WM_KEYDOWN = 0x0100
WM_KEYUP = 0x0101
WM_SYSKEYDOWN = 0x0104
WM_SYSKEYUP = 0x0105
ERROR_ALREADY_EXISTS = 183
WH_KEYBOARD_LL = 13
VK_CONTROL = 0x11
VK_LCONTROL = 0xA2
VK_RCONTROL = 0xA3
CONTROL_KEYS = (VK_CONTROL, VK_LCONTROL, VK_RCONTROL)
LLKHF_UP = 0x80
PM_NOREMOVE = 0x0000
VK_MENU = 0x12
KEYEVENTF_KEYUP = 0x0002
VK_F24 = 0x87
GA_ROOT = 2


def enum_top_level_windows() -> list[int]:
    handles: list[int] = []

    @WNDENUMPROC
    def callback(hwnd, _lparam):
        handles.append(int(hwnd))
        return True

    user32.EnumWindows(callback, 0)
    return handles


def window_title(hwnd: int) -> str:
    length = user32.GetWindowTextLengthW(hwnd)
    if length <= 0:
        return ""
    buf = ctypes.create_unicode_buffer(length + 1)
    user32.GetWindowTextW(hwnd, buf, length + 1)
    return buf.value


def window_class(hwnd: int) -> str:
    buf = ctypes.create_unicode_buffer(256)
    user32.GetClassNameW(hwnd, buf, 256)
    return buf.value


def window_pid(hwnd: int) -> int:
    pid = wintypes.DWORD()
    user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    return pid.value


def window_thread_ids(hwnd: int) -> tuple[int, int]:
    pid = wintypes.DWORD()
    tid = user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    return int(tid), pid.value


def is_visible(hwnd: int) -> bool:
    return bool(user32.IsWindowVisible(hwnd))


def is_iconic(hwnd: int) -> bool:
    return bool(user32.IsIconic(hwnd))


def is_cloaked(hwnd: int) -> bool:
    value = wintypes.DWORD(0)
    hr = dwmapi.DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, ctypes.byref(value), ctypes.sizeof(value))
    return hr == 0 and value.value != 0


def ex_style(hwnd: int) -> int:
    return int(_get_window_long(hwnd, GWL_EXSTYLE)) & 0xFFFFFFFF


def owner_hwnd(hwnd: int) -> int:
    return int(user32.GetWindow(hwnd, GW_OWNER) or 0)


def exe_path(pid: int) -> str:
    if not pid:
        return ""
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return ""
    try:
        buf = ctypes.create_unicode_buffer(32768)
        size = wintypes.DWORD(len(buf))
        if kernel32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
            return buf.value
        if psapi is not None:
            _bind(psapi.GetModuleFileNameExW, wintypes.DWORD, [wintypes.HANDLE, wintypes.HANDLE, wintypes.LPWSTR, wintypes.DWORD])
            buf2 = ctypes.create_unicode_buffer(32768)
            if psapi.GetModuleFileNameExW(handle, None, buf2, len(buf2)):
                return buf2.value
    finally:
        kernel32.CloseHandle(handle)
    return ""


def foreground_window() -> int:
    return int(user32.GetForegroundWindow() or 0)


def force_foreground(hwnd: int) -> bool:
    current_tid = kernel32.GetCurrentThreadId()
    fg_tid, _ = window_thread_ids(foreground_window())
    target_tid, _ = window_thread_ids(hwnd)
    attached: list[int] = []
    for tid in {fg_tid, target_tid}:
        if tid and tid != current_tid and user32.AttachThreadInput(current_tid, tid, True):
            attached.append(tid)
    try:
        if is_iconic(hwnd):
            user32.ShowWindow(hwnd, SW_RESTORE)
        else:
            user32.ShowWindow(hwnd, SW_SHOW)
        user32.keybd_event(VK_MENU, 0, 0, None)
        user32.keybd_event(VK_MENU, 0, KEYEVENTF_KEYUP, None)
        user32.BringWindowToTop(hwnd)
        result = bool(user32.SetForegroundWindow(hwnd))
    finally:
        for tid in attached:
            user32.AttachThreadInput(current_tid, tid, False)
    return result


def top_level_hwnd(hwnd: int) -> int:
    """取 hwnd 所属的顶层窗口句柄（Tk 的 winfo_id 返回的是外层框架的子窗口）。"""
    return int(user32.GetAncestor(hwnd, GA_ROOT) or hwnd)


def activate_window(hwnd: int) -> bool:
    """把本进程的窗口切到前台，返回它现在是否真的是前台窗口。

    先直接 SetForegroundWindow：热键路径和用户刚刚点过本窗口时系统会放行，
    不产生任何输入。被前台锁拦住时按住再松开一个没有动作的键（F24），
    系统会给最近合成过输入的进程放行；松开放在切换之后，
    这一下落在我们自己刚到前台的窗口上，不会进到用户原来的窗口。
    """
    if foreground_window() == hwnd:
        return True
    user32.SetForegroundWindow(hwnd)
    if foreground_window() == hwnd:
        return True
    user32.keybd_event(VK_F24, 0, 0, None)
    try:
        user32.BringWindowToTop(hwnd)
        user32.SetForegroundWindow(hwnd)
    finally:
        user32.keybd_event(VK_F24, 0, KEYEVENTF_KEYUP, None)
    return foreground_window() == hwnd


def flash_window(hwnd: int, count: int = 5) -> bool:
    info = FLASHWINFO()
    info.cbSize = ctypes.sizeof(FLASHWINFO)
    info.hwnd = hwnd
    info.dwFlags = FLASHW_ALL | FLASHW_TIMERNOFG
    info.uCount = count
    info.dwTimeout = 90
    return bool(user32.FlashWindowEx(ctypes.byref(info)))


def reveal_in_explorer(path: str) -> bool:
    if not path or not os.path.exists(path):
        return False
    args = f'/select,"{path}"'
    result = shell32.ShellExecuteW(None, "open", "explorer.exe", args, None, SW_SHOWNORMAL)
    return int(result) > 32


# ---------------------------------------------------------------------------
# 高 DPI 与多屏定位
# ---------------------------------------------------------------------------

MONITOR_DEFAULTTONEAREST = 2
MDT_EFFECTIVE_DPI = 0
DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4


def enable_dpi_awareness() -> bool:
    """声明 DPI 感知：Per-Monitor-V2 → shcore Per-Monitor → 系统 DPI 感知，成功一个即止。"""
    fn = getattr(user32, "SetProcessDpiAwarenessContext", None)
    if fn is not None:
        try:
            fn.argtypes = [ctypes.c_void_p]
            fn.restype = wintypes.BOOL
            if fn(ctypes.c_void_p(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)):
                return True
        except Exception:
            pass
    if shcore is not None:
        try:
            _bind(shcore.SetProcessDpiAwareness, ctypes.c_long, [ctypes.c_int])
            if shcore.SetProcessDpiAwareness(2) == 0:
                return True
        except Exception:
            pass
    try:
        _bind(user32.SetProcessDPIAware, wintypes.BOOL, [])
        return bool(user32.SetProcessDPIAware())
    except Exception:
        return False


_bind(user32.GetCursorPos, wintypes.BOOL, [ctypes.POINTER(wintypes.POINT)])
_bind(user32.MonitorFromPoint, wintypes.HMONITOR, [wintypes.POINT, wintypes.DWORD])
_bind(user32.GetMonitorInfoW, wintypes.BOOL, [wintypes.HMONITOR, ctypes.POINTER(MONITORINFO)])
_bind(user32.GetSystemMetrics, ctypes.c_int, [ctypes.c_int])
_bind(user32.GetWindowRect, wintypes.BOOL, [wintypes.HWND, ctypes.POINTER(wintypes.RECT)])
_dpi_for_window = getattr(user32, "GetDpiForWindow", None)
if _dpi_for_window is not None:
    _bind(_dpi_for_window, wintypes.UINT, [wintypes.HWND])


def cursor_pos() -> tuple[int, int]:
    pt = wintypes.POINT()
    if user32.GetCursorPos(ctypes.byref(pt)):
        return int(pt.x), int(pt.y)
    return 0, 0


def monitor_at_point(x: int, y: int) -> tuple[int, int, int, int, int]:
    """返回包含 (x, y) 那台显示器的 (工作区 left, top, right, bottom, 有效 DPI)。"""
    pt = wintypes.POINT(int(x), int(y))
    hmon = user32.MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
    rect = (0, 0, int(user32.GetSystemMetrics(0) or 0), int(user32.GetSystemMetrics(1) or 0))
    if hmon:
        info = MONITORINFO()
        info.cbSize = ctypes.sizeof(MONITORINFO)
        if user32.GetMonitorInfoW(hmon, ctypes.byref(info)):
            work = info.rcWork
            rect = (int(work.left), int(work.top), int(work.right), int(work.bottom))
    dpi = 96
    if shcore is not None and hmon:
        try:
            _bind(shcore.GetDpiForMonitor, ctypes.c_long, [
                wintypes.HMONITOR, ctypes.c_int,
                ctypes.POINTER(wintypes.UINT), ctypes.POINTER(wintypes.UINT),
            ])
            dx = wintypes.UINT(96)
            dy = wintypes.UINT(96)
            if shcore.GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, ctypes.byref(dx), ctypes.byref(dy)) == 0 and dx.value:
                dpi = int(dx.value)
        except Exception:
            pass
    return rect[0], rect[1], rect[2], rect[3], dpi


def dpi_for_window(hwnd: int) -> int:
    if _dpi_for_window is not None:
        try:
            dpi = int(_dpi_for_window(hwnd) or 0)
            if dpi > 0:
                return dpi
        except Exception:
            pass
    return 96


def window_rect(hwnd: int) -> tuple[int, int, int, int]:
    rect = wintypes.RECT()
    if user32.GetWindowRect(hwnd, ctypes.byref(rect)):
        return int(rect.left), int(rect.top), int(rect.right), int(rect.bottom)
    return 0, 0, 0, 0


def monitor_at_window(hwnd: int) -> tuple[int, int, int, int, int]:
    left, top, right, bottom = window_rect(hwnd)
    return monitor_at_point((left + right) // 2, (top + bottom) // 2)


# ---------------------------------------------------------------------------
# 隐藏控制窗口与消息入口
# ---------------------------------------------------------------------------

CONTROL_CLASS = "omlTrayWindow"
CONTROL_TITLE = "oh-my-listary-tray"
WM_APP = 0x8000
WM_CONTROL = WM_APP + 1
WM_TRAY = WM_APP + 2
WM_NULL = 0x0000
WM_DESTROY = 0x0002
WM_LBUTTONUP = 0x0202
WM_RBUTTONUP = 0x0205
WM_CONTEXTMENU = 0x007B
ACTION_TOGGLE = 1
ACTION_EXIT = 2
ACTION_SETTINGS = 3
ACTION_PAUSE = 4
ACTION_RESUME = 5
ACTION_TOGGLE_AUTOSTART = 6
ACTION_REBUILD_INDEX = 7
# 控制消息 wParam 到面板动作队列的映射（菜单用菜单项 ID 查 MENU_ACTIONS）。
CONTROL_ACTIONS = {
    ACTION_TOGGLE: "toggle",
    ACTION_EXIT: "exit",
    ACTION_SETTINGS: "settings",
    ACTION_PAUSE: "pause",
    ACTION_RESUME: "resume",
    ACTION_REBUILD_INDEX: "rebuild_index",
}
MENU_ACTIONS = {
    **CONTROL_ACTIONS,
    ACTION_TOGGLE_AUTOSTART: "toggle_autostart",
}
ERROR_CLASS_ALREADY_EXISTS = 1410

_bind(user32.DefWindowProcW, ctypes.c_ssize_t, [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM])
_bind(user32.RegisterClassW, wintypes.ATOM, [ctypes.POINTER(WNDCLASSW)])
_bind(user32.CreateWindowExW, wintypes.HWND, [
    wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
    ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
    wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, ctypes.c_void_p,
])
_bind(user32.DestroyWindow, wintypes.BOOL, [wintypes.HWND])
_bind(user32.FindWindowW, wintypes.HWND, [wintypes.LPCWSTR, wintypes.LPCWSTR])
_bind(user32.PostMessageW, wintypes.BOOL, [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM])
_bind(user32.RegisterWindowMessageW, wintypes.UINT, [wintypes.LPCWSTR])

# 保持 Python 回调对象存活，避免被 GC 后窗口过程变成野指针。
_window_procs: dict[str, object] = {}


def create_control_window(class_name: str, title: str, handler) -> int:
    """在当前线程创建隐藏的顶层控制窗口。

    handler(hwnd, msg, wparam, lparam) 返回 int 作为结果，或在需要默认处理时返回 None。
    """
    existing = user32.FindWindowW(class_name, title)
    if existing:
        return int(existing)

    def _proc(hwnd, msg, wparam, lparam):
        try:
            result = handler(int(hwnd), int(msg), int(wparam), int(lparam))
        except Exception:
            result = None
        if result is None:
            return int(user32.DefWindowProcW(hwnd, msg, wparam, lparam))
        return int(result)

    proc = WNDPROC(_proc)
    _window_procs[class_name] = proc
    wc = WNDCLASSW()
    wc.lpfnWndProc = proc
    wc.hInstance = kernel32.GetModuleHandleW(None)
    wc.lpszClassName = class_name
    if not user32.RegisterClassW(ctypes.byref(wc)):
        if ctypes.get_last_error() != ERROR_CLASS_ALREADY_EXISTS:
            return 0
    hwnd = user32.CreateWindowExW(
        0, class_name, title, 0, 0, 0, 0, 0,
        None, None, kernel32.GetModuleHandleW(None), None,
    )
    return int(hwnd or 0)


def destroy_window(hwnd: int) -> bool:
    if not hwnd:
        return False
    return bool(user32.DestroyWindow(hwnd))


def find_control_window(class_name: str = CONTROL_CLASS, title: str = CONTROL_TITLE) -> int:
    return int(user32.FindWindowW(class_name, title) or 0)


def post_message(hwnd: int, msg: int, wparam: int = 0, lparam: int = 0) -> bool:
    if not hwnd:
        return False
    return bool(user32.PostMessageW(hwnd, msg, wparam, lparam))


def post_control_action(action: int, class_name: str = CONTROL_CLASS, title: str = CONTROL_TITLE) -> bool:
    hwnd = find_control_window(class_name, title)
    if not hwnd:
        return False
    return post_message(hwnd, WM_CONTROL, action, 0)


def register_window_message(name: str) -> int:
    return int(user32.RegisterWindowMessageW(name) or 0)


# ---------------------------------------------------------------------------
# 错误弹窗
# ---------------------------------------------------------------------------

MB_ICONERROR = 0x10
MB_SETFOREGROUND = 0x10000
_bind(user32.MessageBoxW, ctypes.c_int, [wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.UINT])


def message_box(text: str, title: str = "oh-my-listary", flags: int = MB_ICONERROR | MB_SETFOREGROUND) -> int:
    return int(user32.MessageBoxW(None, text, title, flags))


# ---------------------------------------------------------------------------
# 托盘图标、弹出菜单与 GDI 图标
# ---------------------------------------------------------------------------

NIM_ADD = 0
NIM_MODIFY = 1
NIM_DELETE = 2
NIF_MESSAGE = 0x01
NIF_ICON = 0x02
NIF_TIP = 0x04
TRAY_TIP = "oh-my-listary"
TRAY_TIP_PAUSED = "oh-my-listary（已暂停）"
TPM_RIGHTBUTTON = 0x0002
TPM_RETURNCMD = 0x0100
MF_STRING = 0x0000
MF_CHECKED = 0x0008
MF_SEPARATOR = 0x0800
IDI_APPLICATION = 32512

_bind(shell32.Shell_NotifyIconW, wintypes.BOOL, [wintypes.DWORD, ctypes.POINTER(NOTIFYICONDATAW)])
_bind(user32.LoadIconW, wintypes.HANDLE, [wintypes.HINSTANCE, ctypes.c_void_p])
_bind(user32.CreateIconIndirect, wintypes.HANDLE, [ctypes.POINTER(ICONINFO)])
_bind(user32.DestroyIcon, wintypes.BOOL, [wintypes.HANDLE])
_bind(user32.CreatePopupMenu, wintypes.HMENU, [])
_bind(user32.AppendMenuW, wintypes.BOOL, [wintypes.HMENU, wintypes.UINT, ctypes.c_size_t, wintypes.LPCWSTR])
_bind(user32.TrackPopupMenu, wintypes.BOOL, [wintypes.HMENU, wintypes.UINT, ctypes.c_int, ctypes.c_int, ctypes.c_int, wintypes.HWND, ctypes.c_void_p])
_bind(user32.DestroyMenu, wintypes.BOOL, [wintypes.HMENU])

_bind(gdi32.CreateCompatibleDC, wintypes.HDC, [wintypes.HDC])
_bind(gdi32.DeleteDC, wintypes.BOOL, [wintypes.HDC])
_bind(gdi32.CreateDIBSection, wintypes.HANDLE, [
    wintypes.HDC, ctypes.POINTER(BITMAPINFO), wintypes.UINT,
    ctypes.POINTER(ctypes.c_void_p), wintypes.HANDLE, wintypes.DWORD,
])
_bind(gdi32.CreateBitmap, wintypes.HANDLE, [ctypes.c_int, ctypes.c_int, wintypes.UINT, wintypes.UINT, ctypes.c_void_p])
_bind(gdi32.DeleteObject, wintypes.BOOL, [wintypes.HANDLE])

_tray_state: dict[str, object] = {}


def _tray_data(hwnd: int, uid: int) -> NOTIFYICONDATAW:
    data = NOTIFYICONDATAW()
    data.cbSize = ctypes.sizeof(NOTIFYICONDATAW)
    data.hWnd = hwnd
    data.uID = uid
    return data


def tray_add(hwnd: int, callback_message: int, icon: int, tip: str = TRAY_TIP, uid: int = 1) -> bool:
    """添加托盘图标；返回 Shell_NotifyIconW(NIM_ADD) 的结果。"""
    data = _tray_data(hwnd, uid)
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP
    data.uCallbackMessage = callback_message
    data.hIcon = icon
    data.szTip = tip[:127]
    ok = bool(shell32.Shell_NotifyIconW(NIM_ADD, ctypes.byref(data)))
    if ok:
        _tray_state.update({"hwnd": int(hwnd), "uid": int(uid), "icon": int(icon), "tip": tip})
    return ok


def tray_update_tip(tip: str) -> bool:
    hwnd = _tray_state.get("hwnd")
    if not hwnd:
        return False
    data = _tray_data(int(hwnd), int(_tray_state.get("uid", 1)))
    data.uFlags = NIF_TIP
    data.szTip = tip[:127]
    ok = bool(shell32.Shell_NotifyIconW(NIM_MODIFY, ctypes.byref(data)))
    if ok:
        _tray_state["tip"] = tip
    return ok


def tray_remove() -> bool:
    hwnd = _tray_state.get("hwnd")
    if not hwnd:
        return False
    data = _tray_data(int(hwnd), int(_tray_state.get("uid", 1)))
    ok = bool(shell32.Shell_NotifyIconW(NIM_DELETE, ctypes.byref(data)))
    _tray_state.clear()
    return ok


def tray_tip() -> str:
    return str(_tray_state.get("tip", ""))


def load_default_icon() -> int:
    return int(user32.LoadIconW(None, ctypes.c_void_p(IDI_APPLICATION)) or 0)


def make_app_icon(size: int) -> int:
    """用 GDI 生成 32 位 DIB 托盘图标（深蓝圆底 + 白色圆环字形）；失败回退系统默认图标。"""
    size = max(8, int(size))
    hicon = 0
    try:
        import math

        memdc = gdi32.CreateCompatibleDC(None)
        if not memdc:
            return load_default_icon()
        hbm = None
        mask = None
        try:
            bmi = BITMAPINFO()
            bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
            bmi.bmiHeader.biWidth = size
            bmi.bmiHeader.biHeight = -size  # 顶向下，便于按行写像素
            bmi.bmiHeader.biPlanes = 1
            bmi.bmiHeader.biBitCount = 32
            bmi.bmiHeader.biCompression = 0  # BI_RGB
            bits = ctypes.c_void_p()
            hbm = gdi32.CreateDIBSection(memdc, ctypes.byref(bmi), 0, ctypes.byref(bits), None, 0)
            if not hbm or not bits.value:
                return load_default_icon()
            pixels = (ctypes.c_uint32 * (size * size)).from_address(bits.value)
            center = (size - 1) / 2.0
            r_bg = size * 0.48
            r_out = size * 0.30
            r_in = size * 0.14
            accent = 0xFF3A6EA5  # 0xAARRGGBB：深蓝
            white = 0xFFFFFFFF
            for yy in range(size):
                for xx in range(size):
                    dist = math.hypot(xx - center, yy - center)
                    if dist > r_bg:
                        color = 0
                    elif r_in <= dist <= r_out:
                        color = white
                    else:
                        color = accent
                    pixels[yy * size + xx] = color
            row_bytes = ((size + 15) // 16) * 2
            mask_buf = ctypes.create_string_buffer(row_bytes * size)
            mask = gdi32.CreateBitmap(size, size, 1, 1, ctypes.cast(mask_buf, ctypes.c_void_p))
            if not mask:
                return load_default_icon()
            info = ICONINFO()
            info.fIcon = True
            info.hbmMask = mask
            info.hbmColor = hbm
            hicon = int(user32.CreateIconIndirect(ctypes.byref(info)) or 0)
        finally:
            if mask:
                gdi32.DeleteObject(mask)
            if hbm:
                gdi32.DeleteObject(hbm)
            gdi32.DeleteDC(memdc)
        if hicon:
            return hicon
    except Exception:
        pass
    return load_default_icon()


def show_tray_menu(hwnd: int, items, x: int | None = None, y: int | None = None) -> int:
    """弹出托盘菜单并返回选中的命令 ID（未选返回 0）。

    items 为 (id, 文本, 是否勾选) 或 None（分隔线）的序列。
    """
    menu = user32.CreatePopupMenu()
    if not menu:
        return 0
    try:
        for item in items:
            if item is None:
                user32.AppendMenuW(menu, MF_SEPARATOR, 0, None)
                continue
            item_id, text, checked = item
            flags = MF_STRING | (MF_CHECKED if checked else 0)
            user32.AppendMenuW(menu, flags, int(item_id), str(text))
        if x is None or y is None:
            x, y = cursor_pos()
        user32.SetForegroundWindow(hwnd)
        cmd = user32.TrackPopupMenu(
            menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, int(x), int(y), 0, hwnd, None
        )
        user32.PostMessageW(hwnd, WM_NULL, 0, 0)
        return int(cmd or 0)
    finally:
        user32.DestroyMenu(menu)
