# -*- coding: utf-8 -*-
"""oh-my-listary（Rust 版）隔离实例的真机冒烟。

用法：python scripts/smoke_isolated.py <omlw.exe 路径>

前提与影响：
- 桌面必须已解锁；脚本会短暂抢前台（面板弹出、切换一次窗口、打开一个资源管理器窗口并关闭）。
- 不影响已部署的 Python 实例：用临时数据目录（OML_DATA_DIR）、冷门热键 Ctrl+Alt+Shift+F12、double_ctrl=false。
- 每次要向前台输入之前都先确认面板就是前台窗口，否则该步骤直接判失败，不输入。
- 查询内容用 WM_SETTEXT 直接写进输入框（不经过输入法，结果不受中英/候选状态影响）；Enter、Ctrl+Enter、
  Esc 和最后一项的真实键入走真实键盘输入。另外用 GetGUIThreadInfo 确认键盘焦点确实在输入框上。
- 最后一项检查实例日志里没有「窗口回调重入」和「窗口过程发生 panic」（设计文档 §6-3、§6-16）。

退出码：0 全部通过；1 有失败项；2 用法错误或桌面正在被使用（本次未执行）；3 Everything 未运行（本次未执行）。
"""
import ctypes
import json
import os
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
ACTION_EXIT, WM_LBUTTONUP = 2, 0x0202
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
u.ReleaseDC.argtypes = [wintypes.HWND, ctypes.c_void_p]
u.FindWindowW.restype = wintypes.HWND
u.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
g.CreateCompatibleDC.restype = ctypes.c_void_p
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


class Smoke:
    def __init__(self, exe):
        self.exe = os.path.abspath(exe)
        self.data_dir = tempfile.mkdtemp(prefix="oml-rust-smoke-")
        self.locate_dir = os.path.join(tempfile.gettempdir(), LOCATE_DIR)
        self.env = dict(os.environ, OML_DATA_DIR=self.data_dir)
        self.proc = None
        self.control = None
        self.palette = None
        self.results = []

    def record(self, name, ok, detail=""):
        self.results.append((name, bool(ok), detail))
        print("%s %s%s" % ("PASS" if ok else "FAIL", name, "：" + detail if detail else ""))
        return bool(ok)

    def start(self):
        self.proc = subprocess.Popen([self.exe], env=self.env)
        wins = wait_for(lambda: [w for w in windows_of(self.proc.pid)
                                 if w[2].startswith("oh-my-listary-tray")] or None, 8)
        if not wins:
            return False
        self.control = wins[0][0]
        self.palette = wait_for(lambda: self.find_palette() or None, 5)
        return self.palette is not None

    def find_palette(self):
        for hwnd, cls, _ in windows_of(self.proc.pid):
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
        second = subprocess.Popen([self.exe], env=self.env)
        try:
            code = second.wait(timeout=6)
        except subprocess.TimeoutExpired:
            second.kill()
            return self.record("2 重复实例立即退出", False, "6 秒内未退出")
        return self.record("2 重复实例立即退出", code == 0, "退出码 %d" % code)

    def step_hotkey(self):
        press_combo([VK_CONTROL, VK_MENU, VK_SHIFT, VK_F12])
        ok = wait_for(lambda: self.palette_is_foreground() and self.focus_is_edit(), 3)
        return self.record("3 冷门热键唤出面板并拿到前台与输入焦点", ok,
                           "" if ok else "3 秒内面板没有成为带输入焦点的前台窗口")

    def pick_target(self):
        """挑一个标题首词在所有可见窗口里唯一的窗口，返回 (句柄, 首词, 标题)；挑不到返回 None。"""
        candidates = []
        self_pid = os.getpid()
        for hwnd in top_windows():
            owner = wintypes.DWORD()
            u.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
            if owner.value in (self_pid, self.proc.pid) or not u.IsWindowVisible(hwnd):
                continue
            text = title(hwnd).strip()
            if len(text) >= 4 and hwnd != u.GetForegroundWindow():
                candidates.append((hwnd, text))
        for hwnd, text in candidates:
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
        return self.record("7 Enter 切换到匹配窗口", ok, "目标「%s」" % text[:40])

    def step_tray(self):
        u.PostMessageW(self.control, WM_APP_TRAY, 0, WM_LBUTTONUP)
        shown = wait_for(lambda: u.IsWindowVisible(self.palette) or None, 2)
        u.PostMessageW(self.control, WM_APP_TRAY, 0, WM_LBUTTONUP)
        hidden = wait_for(lambda: not u.IsWindowVisible(self.palette), 2)
        return self.record("8 托盘左键消息切换面板", bool(shown) and hidden,
                           "显示=%s 隐藏=%s" % (bool(shown), hidden))

    def step_exit(self):
        u.PostMessageW(self.control, WM_CONTROL, ACTION_EXIT, 0)
        try:
            code = self.proc.wait(timeout=6)
        except subprocess.TimeoutExpired:
            return self.record("10 Exit 消息后干净退出", False, "6 秒内未退出")
        left = windows_of(self.proc.pid)
        return self.record("10 Exit 消息后干净退出", code == 0 and not left,
                           "退出码 %d，残留窗口 %d" % (code, len(left)))

    def run(self):
        idle = idle_seconds()
        if idle < 5:
            print("桌面 %.1f 秒前刚有过键鼠输入，可能有人正在使用；为避免抢前台打断操作，本次不执行。" % idle)
            print("等桌面空闲（5 秒无输入）后重新运行即可。")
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
            self.step_exit()
            self.step_log()
        finally:
            self.cleanup()

    BAD_LOG_MARKS = ("窗口回调重入", "窗口过程发生 panic")

    def step_log(self):
        """不变量 16 / 3：运行期间不得出现回调重入（外层借用未释放）或窗口过程 panic。"""
        self.log_printed = True
        log = os.path.join(self.data_dir, "oml.log")
        if not os.path.isfile(log):
            return self.record("11 日志无回调重入与 panic", False, "未生成 oml.log")
        with open(log, encoding="utf-8") as handle:
            lines = handle.read().splitlines()
        print("日志 %d 行，末 3 行：%s" % (len(lines), lines[-3:]))
        bad = [line for line in lines if any(mark in line for mark in self.BAD_LOG_MARKS)]
        return self.record("11 日志无回调重入与 panic", not bad,
                           "违规 %d 行：%s" % (len(bad), bad[:3]))

    def cleanup(self):
        if self.proc and self.proc.poll() is None:
            if self.control:
                u.PostMessageW(self.control, WM_CONTROL, ACTION_EXIT, 0)
            try:
                self.proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=4)
        log = os.path.join(self.data_dir, "oml.log")
        if os.path.isfile(log) and not getattr(self, "log_printed", False):
            with open(log, encoding="utf-8") as handle:
                lines = handle.read().splitlines()
            print("日志 %d 行，末 3 行：%s" % (len(lines), lines[-3:]))
        shutil.rmtree(self.data_dir, ignore_errors=True)
        shutil.rmtree(self.locate_dir, ignore_errors=True)


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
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
    with open(os.path.join(smoke.data_dir, "config.json"), "w", encoding="utf-8") as handle:
        json.dump({"double_ctrl": False, "hotkey": HOTKEY, "theme": "dark",
                   "file_search": {"mode": "auto"}}, handle)
    print("等待 Everything 收录定位用的临时文件…")
    time.sleep(3)
    code = smoke.run()
    failed = [name for name, ok, _ in smoke.results if not ok]
    print("合计 %d 项，失败 %d 项" % (len(smoke.results), len(failed)))
    if not smoke.results:
        return code
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
