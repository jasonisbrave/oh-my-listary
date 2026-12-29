# -*- coding: utf-8 -*-
"""oh-my-listary（Rust 版）隔离实例的真机冒烟。

用法：python scripts/smoke_isolated.py <omlw.exe 路径>

前提与影响：
- 桌面必须已解锁；脚本会短暂抢前台（面板弹出、切换一次窗口、打开一个资源管理器窗口并关闭）。
- 不影响已部署的实例：用临时数据目录（OML_DATA_DIR）、冷门热键 Ctrl+Alt+Shift+F12、double_ctrl=false。
- 每次要向前台输入之前都先确认面板就是前台窗口，否则该步骤直接判失败，不输入。
- 查询内容用 WM_SETTEXT 直接写进输入框（不经过输入法，结果不受中英/候选状态影响）；Enter、Ctrl+Enter、
  Esc 和最后一项的真实键入走真实键盘输入。另外用 GetGUIThreadInfo 确认键盘焦点确实在输入框上。
- 最后一项检查实例日志里没有「窗口回调重入」和「窗口过程发生 panic」（设计文档 §6-3、§6-16）。

退出码：0 全部通过；1 有失败项；2 用法错误或桌面正在被使用（本次未执行）；3 Everything 未运行（本次未执行）。
"""
import ctypes
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes

VK_SHIFT, VK_CONTROL, VK_MENU, VK_F12, VK_RETURN, VK_ESC = 0x10, 0x11, 0x12, 0x7B, 0x0D, 0x1B
KEYEVENTF_KEYUP, KEYEVENTF_UNICODE = 0x0002, 0x0004
WM_APP, WM_CLOSE = 0x8000, 0x0010
WM_CONTROL, WM_APP_TRAY = WM_APP + 1, WM_APP + 2
ACTION_EXIT, ACTION_SETTINGS = 2, 3
ACTION_TOGGLE = 1
ACTION_PAUSE, ACTION_RESUME, WM_LBUTTONUP = 4, 5, 0x0202
SETTINGS_CLASS = "omlSettingsWindow"
NEW_FILE = "zz_oml_smoke_new.txt"
HOTKEY = "ctrl+alt+shift+f12"
LOCATE_DIR = "oml-rust-smoke-locate"
LOCATE_FILE = "zz_oml_smoke_locate.txt"

u = ctypes.windll.user32
u.GetForegroundWindow.restype = wintypes.HWND
u.IsWindowVisible.argtypes = [wintypes.HWND]
u.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
u.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
u.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
u.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
u.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
u.SetForegroundWindow.argtypes = [wintypes.HWND]
u.SendInput.argtypes = [wintypes.UINT, ctypes.c_void_p, ctypes.c_int]
u.SendInput.restype = wintypes.UINT
u.SendMessageW.restype = ctypes.c_ssize_t
u.SendMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
u.FindWindowExW.restype = wintypes.HWND
u.FindWindowExW.argtypes = [wintypes.HWND, wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR]
u.FindWindowW.restype = wintypes.HWND
u.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
u.GetUserObjectInformationW.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p,
                                        wintypes.DWORD, ctypes.POINTER(wintypes.DWORD)]
u.CloseDesktop.argtypes = [wintypes.HANDLE]
u.IsWindow.argtypes = [wintypes.HWND]
k = ctypes.windll.kernel32
k.OpenProcess.restype = wintypes.HANDLE
k.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
k.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
k.TerminateProcess.argtypes = [wintypes.HANDLE, wintypes.UINT]
k.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
k.CloseHandle.argtypes = [wintypes.HANDLE]
SYNCHRONIZE, PROCESS_TERMINATE, WAIT_TIMEOUT = 0x00100000, 0x0001, 0x0102


def proc_alive(pid):
    """按 pid 判断进程是否还在（用于不是本脚本子进程的实例，比如 `oml restart` 之后的新实例）。"""
    if not pid:
        return False
    handle = k.OpenProcess(SYNCHRONIZE, False, pid)
    if not handle:
        return False
    try:
        return k.WaitForSingleObject(handle, 0) == WAIT_TIMEOUT
    finally:
        k.CloseHandle(handle)


def window_pid(hwnd):
    owner = wintypes.DWORD()
    u.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
    return owner.value
WM_GETTEXT, WM_SETTEXT = 0x000D, 0x000C
WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)


class GUITHREADINFO(ctypes.Structure):
    _fields_ = [("cbSize", wintypes.DWORD), ("flags", wintypes.DWORD), ("hwndActive", wintypes.HWND),
                ("hwndFocus", wintypes.HWND), ("hwndCapture", wintypes.HWND), ("hwndMenuOwner", wintypes.HWND),
                ("hwndMoveSize", wintypes.HWND), ("hwndCaret", wintypes.HWND), ("rcCaret", wintypes.RECT)]


u.GetGUIThreadInfo.argtypes = [wintypes.DWORD, ctypes.POINTER(GUITHREADINFO)]

try:
    ctypes.windll.shcore.SetProcessDpiAwareness(2)  # 按物理像素取窗口矩形并截图，两者同一坐标系
except Exception:
    pass
EVERYTHING_CLASS = "EVERYTHING_TASKBAR_NOTIFICATION"
SELECTED_BGR = b"\xa5\x6e\x3a"  # 深色主题选中行 0x3a6ea5（src/ui/theme.rs），BMP 里是 BGR
SELECTED_MIN = 2000  # 选中行是一条通栏色带，100% 缩放也有两万像素上下
g = ctypes.windll.gdi32
u.GetDC.restype = ctypes.c_void_p
u.GetDC.argtypes = [wintypes.HWND]
u.ReleaseDC.argtypes = [wintypes.HWND, ctypes.c_void_p]
u.FindWindowW.restype = wintypes.HWND
u.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
g.CreateCompatibleDC.restype = ctypes.c_void_p
# 不声明 argtypes 时句柄按 32 位 int 传，HDC 超过 2^31 会抛 OverflowError。
g.CreateCompatibleDC.argtypes = [ctypes.c_void_p]
g.CreateCompatibleBitmap.restype = ctypes.c_void_p
g.CreateCompatibleBitmap.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int]
g.SelectObject.restype = ctypes.c_void_p
g.SelectObject.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
g.BitBlt.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
                     ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
g.GetDIBits.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint, ctypes.c_uint,
                        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint]
g.DeleteObject.argtypes = [ctypes.c_void_p]
g.DeleteDC.argtypes = [ctypes.c_void_p]


def selected_pixels(palette):
    """面板截图里选中行颜色的像素个数；截图失败返回 -1。"""
    rc = rect(palette)
    w, h = max(1, rc.right - rc.left), max(1, rc.bottom - rc.top)
    sdc, mdc, bmp = u.GetDC(None), None, None
    try:
        mdc = g.CreateCompatibleDC(sdc)
        bmp = g.CreateCompatibleBitmap(sdc, w, h)
        old = g.SelectObject(mdc, bmp)
        g.BitBlt(mdc, 0, 0, w, h, sdc, rc.left, rc.top, 0x00CC0020)
        g.SelectObject(mdc, old)
        header = ctypes.create_string_buffer(40)
        struct.pack_into("<IiiHHIIiiII", header, 0, 40, w, -h, 1, 32, 0, 0, 0, 0, 0, 0)
        pixels = ctypes.create_string_buffer(w * h * 4)
        got = g.GetDIBits(mdc, bmp, 0, h, pixels, header, 0)
    finally:
        if bmp:
            g.DeleteObject(bmp)
        if mdc:
            g.DeleteDC(mdc)
        u.ReleaseDC(None, sdc)
    if not got:
        return -1
    return pixels.raw.count(SELECTED_BGR)


def focus_hwnd(palette):
    """面板所在线程当前的键盘焦点窗口（失败返回 0）。"""
    tid = u.GetWindowThreadProcessId(palette, None)
    info = GUITHREADINFO(cbSize=ctypes.sizeof(GUITHREADINFO))
    return info.hwndFocus if u.GetGUIThreadInfo(tid, ctypes.byref(info)) else 0


class KEYBDINPUT(ctypes.Structure):
    _fields_ = [("wVk", wintypes.WORD), ("wScan", wintypes.WORD), ("dwFlags", wintypes.DWORD),
                ("time", wintypes.DWORD), ("dwExtraInfo", ctypes.c_size_t)]


class INPUT(ctypes.Structure):
    class _U(ctypes.Union):
        _fields_ = [("ki", KEYBDINPUT), ("pad", ctypes.c_byte * 32)]

    _fields_ = [("type", wintypes.DWORD), ("u", _U)]


def _send(vk, scan, flags):
    inp = INPUT(type=1)
    inp.u.ki = KEYBDINPUT(vk, scan, flags, 0, 0)
    return u.SendInput(1, ctypes.byref(inp), ctypes.sizeof(INPUT)) == 1


def press_combo(vks):
    for vk in vks:
        _send(vk, 0, 0)
    for vk in reversed(vks):
        _send(vk, 0, KEYEVENTF_KEYUP)
    time.sleep(0.05)


def type_text(text, guard=None):
    """逐字符输入。给了 guard（面板句柄）时，每输入一个字符前先确认面板仍是前台，不是就立刻停，
    避免面板中途隐藏后把剩下的字符输进别的窗口。"""
    for ch in text:
        if guard is not None and u.GetForegroundWindow() != guard:
            return False
        _send(0, ord(ch), KEYEVENTF_UNICODE)
        _send(0, ord(ch), KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)
        time.sleep(0.02)
    return True


class LASTINPUTINFO(ctypes.Structure):
    _fields_ = [("cbSize", wintypes.UINT), ("dwTime", wintypes.DWORD)]


def idle_seconds():
    """距离最后一次键鼠输入（含本脚本注入的）过了多少秒。"""
    info = LASTINPUTINFO(ctypes.sizeof(LASTINPUTINFO), 0)
    u.GetLastInputInfo(ctypes.byref(info))
    return (ctypes.windll.kernel32.GetTickCount() - info.dwTime) / 1000


def wait_for_idle(min_idle=5.0, timeout=15.0):
    """等到距最后一次键鼠输入满 min_idle 秒；超时也返回，由调用方的守卫决定是否继续。"""
    deadline = time.time() + timeout
    while idle_seconds() < min_idle and time.time() < deadline:
        time.sleep(0.5)


def desktop_blocker():
    """桌面不适合做前台测试时返回原因文字；适合时返回 None。

    锁屏、屏保、UAC 安全桌面下没有前台窗口，热键也不会投递，硬跑只会得到一串假失败。
    """
    u.OpenInputDesktop.restype = wintypes.HANDLE
    name = ctypes.create_unicode_buffer(256)
    needed = wintypes.DWORD(0)
    desktop = u.OpenInputDesktop(0, False, 0x0001)  # DESKTOP_READOBJECTS
    if desktop:
        try:
            if u.GetUserObjectInformationW(desktop, 2, name, ctypes.sizeof(name), ctypes.byref(needed)):
                if name.value != "Default":
                    return "输入桌面是「%s」而不是 Default" % name.value
        finally:
            u.CloseDesktop(desktop)
    if not u.GetForegroundWindow():
        return "当前没有前台窗口（桌面处于锁屏、屏保或安全桌面）"
    return None


def class_name(hwnd):
    buf = ctypes.create_unicode_buffer(128)
    u.GetClassNameW(hwnd, buf, 128)
    return buf.value


def title(hwnd):
    buf = ctypes.create_unicode_buffer(512)
    u.GetWindowTextW(hwnd, buf, 512)
    return buf.value


def top_windows():
    out = []

    def cb(hwnd, _):
        out.append(hwnd)
        return True

    u.EnumWindows(WNDENUMPROC(cb), 0)
    return out


def visible_titles():
    """可见且有标题的顶层窗口：[(句柄, 类名, 标题)]。"""
    found = []
    for hwnd in top_windows():
        text = title(hwnd).strip()
        if text and u.IsWindowVisible(hwnd):
            found.append((hwnd, class_name(hwnd), text))
    return found


def windows_of(pid):
    found = []
    for hwnd in top_windows():
        owner = wintypes.DWORD()
        u.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid:
            found.append((hwnd, class_name(hwnd), title(hwnd)))
    return found


def wait_for(pred, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = pred()
        if value:
            return value
        time.sleep(0.05)
    return pred()


def rect(hwnd):
    r = wintypes.RECT()
    u.GetWindowRect(hwnd, ctypes.byref(r))
    return r


def _print_log(lines):
    print("日志 %d 行，末 3 行：%s" % (len(lines), lines[-3:]))
    if os.environ.get("OML_SMOKE_FULL_LOG") == "1":
        for line in lines:
            print("    " + line)


def everything_ready(timeout=60):
    """等到 Everything 的窗口过程能应答只读查询（数据库已加载）为止。

    刚启动的 Everything 客户端有一段时间不回应 IPC：这期间被测实例的探测会得到「不可用」，
    auto 模式回落到自建索引，第 5、6 项就会失败。这里用和被测实例同一种只读查询
    （`EVERYTHING_IPC_IS_DB_LOADED` = 401）确认它真的能用了再开跑。
    """
    hwnd = u.FindWindowW(EVERYTHING_CLASS, None)
    if not hwnd:
        return False
    u.SendMessageTimeoutW.restype = ctypes.c_void_p
    u.SendMessageTimeoutW.argtypes = [wintypes.HWND, ctypes.c_uint, ctypes.c_size_t, ctypes.c_ssize_t,
                                      ctypes.c_uint, ctypes.c_uint, ctypes.POINTER(ctypes.c_size_t)]
    WM_USER = 0x400
    SMTO_ABORTIFHUNG, SMTO_BLOCK = 0x2, 0x1
    deadline = time.time() + timeout
    streak = 0
    while time.time() < deadline:
        result = ctypes.c_size_t(0)
        if u.SendMessageTimeoutW(hwnd, WM_USER, 401, 0, SMTO_ABORTIFHUNG | SMTO_BLOCK, 500,
                                 ctypes.byref(result)) and result.value == 1:
            streak += 1
            if streak >= 3:
                return True
        else:
            streak = 0
        time.sleep(0.3)
    return False


class Smoke:
    def __init__(self, exe):
        self.exe = os.path.abspath(exe)
        self.data_dir = tempfile.mkdtemp(prefix="oml-rust-smoke-")
        self.locate_dir = os.path.join(tempfile.gettempdir(), LOCATE_DIR)
        self.env = dict(os.environ, OML_DATA_DIR=self.data_dir)
        self.proc = None
        self.pid = 0
        self.remote = None
        self.control = None
        self.control_class = ""
        self.control_title = ""
        self.palette = None
        self.results = []
        self.cli = os.path.join(os.path.dirname(self.exe), "oml.exe")

    def record(self, name, ok, detail=""):
        self.results.append((name, bool(ok), detail))
        print("%s %s%s" % ("PASS" if ok else "FAIL", name, "：" + detail if detail else ""))
        return bool(ok)

    def post(self, action):
        u.PostMessageW(self.control, WM_CONTROL, action, 0)

    def cli_run(self, *args, env=None):
        # 输出写进临时文件而不是管道：`start`/`restart` 拉起的常驻实例会继承调用者的句柄，
        # 用管道收集时要等它退出才能读到结尾，脚本会被卡住。
        command = [self.cli] + list(args)
        out_path = os.path.join(self.data_dir, "cli-out.txt")
        err_path = os.path.join(self.data_dir, "cli-err.txt")
        with open(out_path, "wb") as out, open(err_path, "wb") as err:
            try:
                code = subprocess.run(command, env=env or self.env, stdin=subprocess.DEVNULL,
                                      stdout=out, stderr=err, timeout=30).returncode
            except subprocess.TimeoutExpired:
                code = -1

        def read(path):
            with open(path, "rb") as handle:
                return handle.read().decode("utf-8", "replace")

        return subprocess.CompletedProcess(command, code, read(out_path), read(err_path))

    def start(self):
        self.proc = subprocess.Popen([self.exe], env=self.env)
        wins = wait_for(lambda: [w for w in windows_of(self.proc.pid)
                                 if w[2].startswith("oh-my-listary-tray")] or None, 8)
        if not wins:
            return False
        self.pid = self.proc.pid
        self.control, self.control_class, self.control_title = wins[0][0], wins[0][1], wins[0][2]
        self.palette = wait_for(lambda: self.find_palette() or None, 5)
        return self.palette is not None

    def find_palette(self):
        # `oml restart` 之后实例不再是本脚本的子进程，所以按记录下来的 pid 找。
        for hwnd, cls, _ in windows_of(self.pid):
            if cls == "omlPaletteWindow":
                return hwnd
        return None

    def palette_is_foreground(self):
        return (self.palette and u.IsWindowVisible(self.palette)
                and u.GetForegroundWindow() == self.palette)

    def edit(self):
        """面板里的输入框；找不到返回 0。"""
        if not self.palette:
            return 0
        return u.FindWindowExW(self.palette, None, "Edit", None) or 0

    def focus_is_edit(self):
        edit = self.edit()
        return bool(edit) and focus_hwnd(self.palette) == edit

    def set_query(self, text):
        """面板是前台且焦点在输入框时，用 WM_SETTEXT 把查询写进输入框（不经输入法）。"""
        edit = self.edit()
        if not self.palette_is_foreground() or not edit or focus_hwnd(self.palette) != edit:
            return False
        buf = ctypes.create_unicode_buffer(text)
        u.SendMessageW(edit, WM_SETTEXT, 0, ctypes.addressof(buf))
        time.sleep(0.2)
        return True

    def query(self):
        edit = self.edit()
        if not edit:
            return ""
        buf = ctypes.create_unicode_buffer(512)
        u.SendMessageW(edit, WM_GETTEXT, 512, ctypes.addressof(buf))
        return buf.value

    def step_duplicate(self):
        """第二个实例与 Python 版一致（`oml/main.py:693-701`）：向已有实例发「切换面板」后以退出码 3 退出。"""
        if u.IsWindowVisible(self.palette):
            self.post(ACTION_TOGGLE)
            wait_for(lambda: not u.IsWindowVisible(self.palette), 2)
        second = subprocess.Popen([self.exe], env=self.env)
        try:
            code = second.wait(timeout=6)
        except subprocess.TimeoutExpired:
            second.kill()
            return self.record("2 重复实例唤出面板后退出", False, "6 秒内未退出")
        shown = wait_for(lambda: u.IsWindowVisible(self.palette) or None, 3)
        if u.IsWindowVisible(self.palette):
            self.post(ACTION_TOGGLE)
            wait_for(lambda: not u.IsWindowVisible(self.palette), 2)
        ok = code == 3 and bool(shown)
        return self.record("2 重复实例唤出面板后退出", ok,
                           "" if ok else "退出码 %d，面板显示=%s" % (code, bool(shown)))

    def step_hotkey(self):
        press_combo([VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12])
        ok = wait_for(lambda: self.palette_is_foreground() and self.focus_is_edit(), 3)
        return self.record("3 冷门热键唤出面板并拿到前台与输入焦点", ok,
                           "" if ok else "3 秒内面板没有成为带输入焦点的前台窗口")

    def listed_hwnds(self):
        """应用自己的窗口列表里出现的句柄（`oml list` 的输出）；拿不到列表时返回 None，表示不过滤。"""
        listed = self.cli_run("list")
        if listed.returncode != 0:
            return None
        found = set(int(value) for value in re.findall(r"hwnd=(\d+)", listed.stdout))
        return found or None

    def pick_target(self):
        """挑一个标题首词在所有可见窗口里唯一、并且应用自己也会列出的窗口，返回 (句柄, 首词, 标题)。

        挑不到返回 None。悬浮球、托盘预览这类可见的工具窗口应用按设计不列出，拿它当目标什么都测不出来。
        """
        listed = self.listed_hwnds()
        candidates = []
        self_pid = os.getpid()
        for hwnd in top_windows():
            owner = wintypes.DWORD()
            u.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
            if owner.value in (self_pid, self.pid) or not u.IsWindowVisible(hwnd):
                continue
            text = title(hwnd).strip()
            if len(text) >= 4 and hwnd != u.GetForegroundWindow():
                candidates.append((hwnd, text))
        for hwnd, text in candidates:
            if listed is not None and hwnd not in listed:
                continue
            word = text.split(" ")[0].split("—")[0].strip()
            if len(word) >= 2 and sum(1 for _, t in candidates if word in t) == 1:
                return hwnd, word, text
        return None

    def step_filter(self):
        """无匹配的查询不应有选中行；匹配某个窗口标题的查询应出现选中行（列表里有条目）。"""
        skipped = "面板不是带输入焦点的前台窗口，已跳过输入"
        if not self.set_query("zzqqxxvv"):
            return self.record("4 窗口实时筛选", False, skipped)
        none_pixels = selected_pixels(self.palette)
        target = self.pick_target()
        if not target:
            return self.record("4 窗口实时筛选", False, "没有找到标题唯一的窗口")
        if not self.set_query(target[1]):
            return self.record("4 窗口实时筛选", False, skipped)
        hit_pixels = wait_for(lambda: selected_pixels(self.palette) if self.palette_is_foreground() else -1, 1.5)
        ok = 0 <= none_pixels < 500 and hit_pixels >= SELECTED_MIN
        return self.record("4 窗口实时筛选", ok,
                           "查询「%s」：无匹配选中行像素 %d，有匹配 %d" % (target[1], none_pixels, hit_pixels))

    def step_typing(self):
        """真实键盘输入：热键唤出后键入字母，输入框内容必须变化。"""
        press_combo([VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12])
        if not wait_for(lambda: self.palette_is_foreground() and self.focus_is_edit(), 3):
            return self.record("9 真实按键进入输入框", False, "热键唤出后 3 秒内面板没有成为带输入焦点的前台窗口")
        before = self.query()
        if not type_text("zzq", self.palette):
            return self.record("9 真实按键进入输入框", False, "输入途中面板失去前台")
        time.sleep(0.3)
        after = self.query()
        return self.record("9 真实按键进入输入框", after != before,
                           "" if after != before else "键入 zzq 后输入框内容仍是 %r" % after)

    def step_files(self):
        """查询测试文件名：没有任何窗口标题包含它，所以列表里出现条目就只能是文件搜索的结果。"""
        skipped = "面板不是带输入焦点的前台窗口，已跳过输入"
        clash = [t for _, _, t in visible_titles() if LOCATE_FILE in t.lower()]
        if clash:
            return self.record("5 文件搜索结果进入列表", False, "有窗口标题包含测试文件名，无法区分来源")
        if not self.set_query("zzqqxxvv"):
            return self.record("5 文件搜索结果进入列表", False, skipped)
        none_pixels = selected_pixels(self.palette)
        if not self.set_query(LOCATE_FILE):
            return self.record("5 文件搜索结果进入列表", False, skipped)
        def big():
            count = selected_pixels(self.palette)
            return count if count >= SELECTED_MIN else None

        hit_pixels = wait_for(big, 6)
        ok = 0 <= none_pixels < 500 and bool(hit_pixels)
        return self.record("5 文件搜索结果进入列表", ok,
                           "无结果选中行像素 %d，有结果 %s" % (none_pixels, hit_pixels))

    def step_locate(self):
        before = set(h for h in top_windows() if class_name(h) == "CabinetWClass")
        if not self.palette_is_foreground():
            return self.record("6 Ctrl+Enter 在资源管理器定位", False, "面板不是前台，已跳过")
        press_combo([VK_CONTROL, VK_RETURN])
        time.sleep(0.3)
        hidden = wait_for(lambda: not u.IsWindowVisible(self.palette), 2)
        opened = wait_for(lambda: [h for h in top_windows()
                                   if class_name(h) == "CabinetWClass"
                                   and (h not in before or LOCATE_DIR in title(h))] or None, 8)
        if opened:
            for h in opened:
                u.PostMessageW(h, WM_CLOSE, 0, 0)
        return self.record("6 Ctrl+Enter 在资源管理器定位", hidden and bool(opened),
                           "" if hidden and opened else "面板隐藏=%s 资源管理器窗口=%s" % (hidden, bool(opened)))

    def step_switch(self):
        press_combo([VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12])
        if not wait_for(lambda: self.palette_is_foreground() and self.focus_is_edit(), 3):
            return self.record("7 Enter 切换到匹配窗口", False, "面板没有成为带输入焦点的前台窗口")
        target = self.pick_target()
        if not target:
            return self.record("7 Enter 切换到匹配窗口", False, "没有找到标题唯一的窗口")
        target_hwnd, word, text = target
        if not self.set_query(word):
            return self.record("7 Enter 切换到匹配窗口", False, "面板不是带输入焦点的前台窗口，已跳过输入")
        time.sleep(0.5)
        if not self.palette_is_foreground():
            return self.record("7 Enter 切换到匹配窗口", False, "输入查询后面板失去前台")
        press_combo([VK_RETURN])
        foreground = wait_for(lambda: u.GetForegroundWindow() if u.GetForegroundWindow() == target_hwnd else None, 3)
        hidden = not u.IsWindowVisible(self.palette)
        ok = foreground is not None and hidden
        detail = "" if ok else "目标「%s」(class %s)：切到目标=%s 面板隐藏=%s 实际前台=%r" % (
            text[:40], class_name(target_hwnd), foreground is not None, hidden, title(u.GetForegroundWindow())[:40])
        return self.record("7 Enter 切换到匹配窗口", ok, detail)

    def step_tray(self):
        u.PostMessageW(self.control, WM_APP_TRAY, 0, WM_LBUTTONUP)
        shown = wait_for(lambda: u.IsWindowVisible(self.palette) or None, 2)
        u.PostMessageW(self.control, WM_APP_TRAY, 0, WM_LBUTTONUP)
        hidden = wait_for(lambda: not u.IsWindowVisible(self.palette), 2)
        return self.record("8 托盘左键消息切换面板", bool(shown) and hidden,
                           "显示=%s 隐藏=%s" % (bool(shown), hidden))

    def settings_windows(self):
        return [hwnd for hwnd, cls, _ in windows_of(self.pid) if cls == SETTINGS_CLASS]

    def step_settings(self):
        """Settings 控制消息：出现且只出现一个设置窗口；再次 Settings 不新建；WM_CLOSE 后关闭。"""
        self.post(ACTION_SETTINGS)
        if not wait_for(lambda: self.settings_windows() or None, 4):
            return self.record("12 设置窗口经控制消息打开与关闭", False, "4 秒内没有出现 omlSettingsWindow")
        self.post(ACTION_SETTINGS)
        time.sleep(0.3)
        windows = self.settings_windows()
        u.PostMessageW(windows[0], WM_CLOSE, 0, 0)
        closed = wait_for(lambda: not self.settings_windows(), 4)
        return self.record("12 设置窗口经控制消息打开与关闭", len(windows) == 1 and closed,
                           "重复 Settings 后窗口数 %d，关闭=%s" % (len(windows), closed))

    def step_pause_resume(self):
        if u.IsWindowVisible(self.palette):
            press_combo([VK_ESCAPE])
            wait_for(lambda: not u.IsWindowVisible(self.palette), 2)
        self.post(ACTION_PAUSE)
        time.sleep(0.6)
        press_combo([VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12])
        time.sleep(1.0)
        stayed_hidden = not u.IsWindowVisible(self.palette)
        self.post(ACTION_RESUME)
        time.sleep(0.6)
        press_combo([VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12])
        back = wait_for(lambda: (self.palette_is_foreground() and self.focus_is_edit()) or None, 3)
        ok = stayed_hidden and bool(back)
        return self.record("13 暂停热键后热键失效、恢复后重新可用", ok,
                           "" if ok else "暂停后面板仍被唤出=%s，恢复后唤出=%s" % (not stayed_hidden, bool(back)))

    def step_cli(self):
        status = self.cli_run("status")
        listed = self.cli_run("list")
        ok = (status.returncode == 0 and "正在运行" in status.stdout
              and listed.returncode == 0 and "hwnd=" in listed.stdout)
        return self.record("14 CLI 指向隔离实例（status / list）", ok,
                           "status 退出码 %d 输出 %r；list 退出码 %d，%d 行" % (
                               status.returncode, status.stdout.strip()[:30], listed.returncode,
                               len(listed.stdout.splitlines())))

    def find_new_control(self, old_pid):
        hwnd = u.FindWindowW(self.control_class, self.control_title)
        pid = window_pid(hwnd) if hwnd else 0
        return (hwnd, pid) if pid and pid != old_pid else None

    def step_restart(self):
        """`oml restart`：旧实例退出，新实例以同一身份起来，托盘左键消息仍能切换面板。"""
        old_pid = self.pid
        done = self.cli_run("restart")
        if done.returncode != 0:
            return self.record("15 oml restart 换新实例", False,
                               "退出码 %d：%s" % (done.returncode, done.stderr.strip()[:80]))
        self.proc = None  # 旧实例由 CLI 负责退出；新实例不是本脚本的子进程
        found = wait_for(lambda: self.find_new_control(old_pid) or None, 10)
        if not found:
            return self.record("15 oml restart 换新实例", False, "10 秒内没有出现新的控制窗口")
        self.control, self.pid = found
        self.remote = k.OpenProcess(SYNCHRONIZE, False, self.pid)
        self.palette = wait_for(lambda: self.find_palette() or None, 5)
        u.PostMessageW(self.control, WM_APP_TRAY, 0, WM_LBUTTONUP)
        shown = bool(self.palette) and wait_for(lambda: u.IsWindowVisible(self.palette) or None, 3)
        u.PostMessageW(self.control, WM_APP_TRAY, 0, WM_LBUTTONUP)
        hidden = bool(self.palette) and wait_for(lambda: not u.IsWindowVisible(self.palette), 3)
        return self.record("15 oml restart 换新实例", bool(shown) and hidden,
                           "新 pid %d（旧 %d），面板 显示=%s 隐藏=%s" % (self.pid, old_pid, bool(shown), hidden))

    def wait_exit(self, timeout):
        """等实例退出并返回退出码；超时返回 None。"""
        if self.proc is not None:
            try:
                return self.proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                return None
        if not self.remote or k.WaitForSingleObject(self.remote, int(timeout * 1000)) != 0:
            return None
        code = wintypes.DWORD()
        k.GetExitCodeProcess(self.remote, ctypes.byref(code))
        return code.value

    def step_exit(self, via_cli=False, number="10"):
        name = "%s %s 后干净退出" % (number, "oml quit" if via_cli else "Exit 消息")
        if via_cli:
            done = self.cli_run("quit")
            if done.returncode != 0:
                return self.record(name, False, "oml quit 退出码 %d：%s" % (done.returncode, done.stderr.strip()[:80]))
        else:
            self.post(ACTION_EXIT)
        code = self.wait_exit(6)
        if code is None:
            return self.record(name, False, "6 秒内未退出")
        left = windows_of(self.pid)
        return self.record(name, code == 0 and not left,
                           "退出码 %d，残留窗口 %d" % (code, len(left)))

    def run(self):
        blocker = desktop_blocker()
        if blocker:
            print("%s：热键不会投递、窗口也拿不到前台，本次不执行。" % blocker)
            print("解锁桌面（并退出屏保）后重新运行即可。")
            self.cleanup()
            return 3
        idle = idle_seconds()
        if idle < 5:
            print("桌面 %.1f 秒前刚有过键鼠输入，可能有人正在使用；为避免抢前台打断操作，本次不执行。" % idle)
            print("等桌面空闲（5 秒无输入）后重新运行即可。")
            self.cleanup()
            return 2
        try:
            if not self.record("1 隔离实例启动", self.start(), "控制窗口=%s 面板=%s" % (self.control, self.palette)):
                return 1
            self.step_duplicate()
            self.step_hotkey()
            self.step_filter()
            self.step_files()
            self.step_locate()
            self.step_switch()
            self.step_tray()
            self.step_typing()
            self.step_settings()
            self.step_pause_resume()
            self.step_cli()
            self.step_restart()
            self.step_exit(via_cli=True)
            self.step_log()
        finally:
            self.cleanup()

    def run_builtin(self, locate):
        """自建索引模式：索引范围只有 locate 目录；启动后新建文件，监听应把它收进索引。"""
        blocker = desktop_blocker()
        if blocker:
            print("%s：自建索引阶段需要热键唤出面板，本次不执行。" % blocker)
            self.cleanup()
            return 3
        idle = idle_seconds()
        if idle < 5:
            print("桌面 %.1f 秒前刚有过键鼠输入，自建索引阶段本次不执行。" % idle)
            self.cleanup()
            return 2
        try:
            # 第一阶段结束时已清理 locate 目录；这里重建，并放入启动前就存在的文件。
            os.makedirs(locate, exist_ok=True)
            with open(os.path.join(locate, LOCATE_FILE), "w", encoding="utf-8") as handle:
                handle.write("oml rust smoke")
            if not self.record("16 自建索引模式启动", self.start(), "控制窗口=%s" % self.control):
                return 1
            stem = NEW_FILE[:-4]
            press_combo([VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12])
            wait_for(lambda: (self.palette_is_foreground() and self.focus_is_edit()) or None, 3)
            if not self.palette_is_foreground():
                return self.record("17 自建索引收录启动后新建的文件", False, "热键唤出面板失败")
            with open(os.path.join(locate, NEW_FILE), "w", encoding="utf-8") as handle:
                handle.write("oml rust smoke new")
            created = time.time()
            found = None
            deadline = created + 15
            while time.time() < deadline and self.palette_is_foreground():
                # 同样的文本不会触发 EN_CHANGE，所以先清空再写入，逼面板重新搜索。
                self.set_query("")
                self.set_query(stem)
                if selected_pixels(self.palette) >= SELECTED_MIN:
                    found = round(time.time() - created, 1)
                    break
                time.sleep(0.5)
            self.record("17 自建索引收录启动后新建的文件", found is not None,
                        "" if found is not None else "15 秒内查询「%s」没有出现选中行" % stem)
            self.step_exit(number="20")
            self.step_log("19 自建索引阶段日志无回调重入与 panic")
            try:
                import sqlite3
                db = os.path.join(self.data_dir, "index.sqlite3")
                con = sqlite3.connect("file:" + db.replace("\\", "/") + "?mode=ro", uri=True, timeout=5)
                names = {row[0] for row in con.execute("SELECT name FROM entries")}
                con.close()
                count = len(names & {NEW_FILE, LOCATE_FILE})
            except Exception as err:  # noqa: BLE001 - 冒烟脚本：把失败原样记下来
                print("读取索引库失败：%r" % (err,))
            self.record("18 索引库内容与界面一致", count == 2, "两个测试文件在索引库中找到 %s 个" % count)
        finally:
            self.cleanup()

    BAD_LOG_MARKS = ("窗口回调重入", "窗口过程发生 panic")

    def step_log(self, name="11 日志无回调重入与 panic"):
        """不变量 16 / 3：运行期间不得出现回调重入（外层借用未释放）或窗口过程 panic。"""
        self.log_printed = True
        log = os.path.join(self.data_dir, "oml.log")
        if not os.path.isfile(log):
            return self.record(name, False, "未生成 oml.log")
        with open(log, encoding="utf-8") as handle:
            lines = handle.read().splitlines()
        _print_log(lines)
        bad = [line for line in lines if any(mark in line for mark in self.BAD_LOG_MARKS)]
        return self.record(name, not bad, "违规 %d 行：%s" % (len(bad), bad[:3]))

    def cleanup(self):
        if self.proc and self.proc.poll() is None:
            if self.control:
                u.PostMessageW(self.control, WM_CONTROL, ACTION_EXIT, 0)
            try:
                self.proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=4)
        elif self.remote and self.wait_exit(0) is None:
            # `oml restart` 之后的新实例不是本脚本的子进程：先请它退出，不行再结束进程。
            if u.IsWindow(self.control):
                u.PostMessageW(self.control, WM_CONTROL, ACTION_EXIT, 0)
            if self.wait_exit(4) is None:
                handle = k.OpenProcess(PROCESS_TERMINATE, False, self.pid)
                if handle:
                    k.TerminateProcess(handle, 1)
                    k.CloseHandle(handle)
                    print("已强制结束残留的 omlw.exe（pid %d）" % self.pid)
        if self.remote:
            k.CloseHandle(self.remote)
            self.remote = None
        log = os.path.join(self.data_dir, "oml.log")
        if os.path.isfile(log) and not getattr(self, "log_printed", False):
            with open(log, encoding="utf-8") as handle:
                lines = handle.read().splitlines()
            _print_log(lines)
        shutil.rmtree(self.data_dir, ignore_errors=True)
        shutil.rmtree(self.locate_dir, ignore_errors=True)


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    blocker = desktop_blocker()
    if blocker:
        print("%s：热键不会投递、窗口也拿不到前台，前台相关步骤无法验证，本次不执行。" % blocker)
        print("解锁桌面（并退出屏保）后重新运行即可。")
        return 3
    if not u.FindWindowW(EVERYTHING_CLASS, None):
        print("Everything 客户端没有在当前登录会话里运行（找不到窗口类 %s）；第 5、6 项无法验证，本次不执行。" % EVERYTHING_CLASS)
        print("启动 Everything（安装目录下的 Everything.exe -startup）后重新运行即可。")
        return 3
    locate = os.path.join(tempfile.gettempdir(), LOCATE_DIR)
    os.makedirs(locate, exist_ok=True)
    with open(os.path.join(locate, LOCATE_FILE), "w", encoding="utf-8") as handle:
        handle.write("oml rust smoke")
    exe = os.path.abspath(sys.argv[1])
    smoke = Smoke(exe)
    if not os.path.isfile(smoke.cli):
        print("找不到 %s；请先完成 release 构建再运行。" % smoke.cli)
        shutil.rmtree(smoke.data_dir, ignore_errors=True)
        return 2
    with open(os.path.join(smoke.data_dir, "config.json"), "w", encoding="utf-8") as handle:
        json.dump({"double_ctrl": False, "hotkey": HOTKEY, "theme": "dark",
                   "file_search": {"mode": "auto"}}, handle)
    # Everything 客户端刚启动（尤其是开机后第一次）要花几分钟把数据库装进自己的进程，这期间
    # `IS_DB_LOADED` 返回 0；先等它就绪，再做一次桌面检查（等的过程中可能进屏保）。
    ready_since = time.time()
    blocker = None
    while not everything_ready(timeout=15):
        if time.time() - ready_since > 600:
            blocker = "Everything 客户端 10 分钟内没有装载数据库（IS_DB_LOADED 一直为 0）"
            break
        print("等待 Everything 客户端装载数据库…（已等 %.0f 秒）" % (time.time() - ready_since))
    blocker = blocker or desktop_blocker()
    if blocker:
        print("%s：热键不会投递、窗口也拿不到前台，前台相关步骤无法验证，本次不执行。" % blocker)
        shutil.rmtree(smoke.data_dir, ignore_errors=True)
        return 3
    print("等待 Everything 收录定位用的临时文件…")
    time.sleep(3)
    # 刚启动脚本时用户可能才点过「开始」，同样先等输入静下来。
    wait_for_idle()
    code = smoke.run()

    # 第一阶段自己注入的按键也算「最近有输入」；等它过去再跑第二阶段。
    wait_for_idle()

    # 第二阶段：自建索引模式，索引范围只有 locate 目录（Everything 完全不参与）。
    builtin = Smoke(exe)
    with open(os.path.join(builtin.data_dir, "config.json"), "w", encoding="utf-8") as handle:
        json.dump({"double_ctrl": False, "hotkey": HOTKEY, "theme": "dark",
                   "file_search": {"mode": "builtin", "builtin": {"roots": [locate]}}}, handle)
    builtin_code = builtin.run_builtin(locate)

    results = smoke.results + builtin.results
    failed = [name for name, ok, _ in results if not ok]
    print("合计 %d 项，失败 %d 项" % (len(results), len(failed)))
    if failed:
        return 1
    # 两阶段都没跑（桌面被占用 / 锁屏 / Everything 没运行）时不能报成功。
    skipped = [c for c in (code, builtin_code) if c in (2, 3)]
    return max(skipped) if skipped else 0


if __name__ == "__main__":
    sys.exit(main())
