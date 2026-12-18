"""Everything 1.4 IPC 客户端（只读查询与版本查询，不发送任何修改索引的消息）。

协议依据 Everything SDK 的 ``ipc/everything_ipc.h``：

* 目标窗口类名 ``EVERYTHING_TASKBAR_NOTIFICATION``，通过 ``WM_USER`` 子命令
  查询版本和数据库状态；
* 搜索请求通过 ``WM_COPYDATA`` 发送 ``EVERYTHING_IPC_QUERYW``；
* Everything 把 ``EVERYTHING_IPC_LISTW`` 结果通过 ``WM_COPYDATA`` 发回请求里
  指定的窗口，因此客户端在调用线程创建一个 message-only 窗口接收结果。

Win32 调用集中在 ``_RealApi`` 中，客户端接受可注入的 api 对象，单元测试不依赖
真实 Everything。
"""

from __future__ import annotations

import ctypes
from ctypes import wintypes
from dataclasses import dataclass
import os
import struct
import threading
import time

# 窗口与消息常量（来自 Everything SDK 的 ipc/everything_ipc.h）。
EVERYTHING_WINDOW_CLASS = "EVERYTHING_TASKBAR_NOTIFICATION"
WM_USER = 0x0400
WM_COPYDATA = 0x004A

# 版本子命令：wParam 依次为主版本、次版本、修订号、构建号。
IPC_GET_MAJOR_VERSION = 0
IPC_GET_MINOR_VERSION = 1
IPC_GET_REVISION = 2
IPC_GET_BUILD_NUMBER = 3
IPC_IS_DB_LOADED = 401

# WM_COPYDATA 的 dwData：Unicode 查询结果。
EVERYTHING_IPC_COPYDATAQUERYW = 2
EVERYTHING_IPC_COPYDATAQUERYA = 1

# PeekMessageW 的 PM_REMOVE。
PM_REMOVE = 0x0001

# 查询标志：0 表示不区分大小写、不整词、不匹配路径。
QUERY_FLAGS_DEFAULT = 0

# 结果项标志。
ITEM_FLAG_FOLDER = 0x00000001
ITEM_FLAG_DRIVE = 0x00000002

# SendMessageTimeout 标志。
SMTO_BLOCK = 0x0001
SMTO_ABORTIFHUNG = 0x0002
SMTO_NOTIMEOUTIFNOTHUNG = 0x0008
# 不使用 SMTO_NOTIMEOUTIFNOTHUNG：接收线程仍在处理消息时它会让调用超过超时时间。
IPC_SEND_FLAGS = SMTO_BLOCK | SMTO_ABORTIFHUNG

# 列表结果头部：7 个 DWORD；每个 ITEMW 为 3 个 DWORD。
_LIST_HEADER_SIZE = 28
_ITEM_SIZE = 12
# WM_COPYDATA 回复长度上限；超过视为协议错误，避免按外部 cbData 无上限读取内存。
MAX_REPLY_BYTES = 16 * 1024 * 1024


class EverythingError(Exception):
    """Everything 不可用、查询超时或返回了非法数据。"""


@dataclass(frozen=True)
class FileHit:
    path: str      # 完整路径
    name: str      # 文件名
    parent: str    # 父目录
    is_dir: bool


def build_query_payload(
    reply_hwnd: int,
    reply_message: int,
    query: str,
    max_results: int,
    *,
    search_flags: int = QUERY_FLAGS_DEFAULT,
    offset: int = 0,
) -> bytes:
    """构造 ``EVERYTHING_IPC_QUERYW``（pack(1)）的完整字节串。

    前 5 个 DWORD 依次是：reply_hwnd、reply_copydata_message、search_flags、
    offset、max_results；随后是以 0 结尾的 UTF-16LE 搜索串。
    """
    header = struct.pack(
        "<5I",
        int(reply_hwnd) & 0xFFFFFFFF,
        int(reply_message) & 0xFFFFFFFF,
        int(search_flags) & 0xFFFFFFFF,
        int(offset) & 0xFFFFFFFF,
        int(max_results) & 0xFFFFFFFF,
    )
    encoded = str(query).replace("\x00", "").encode("utf-16-le")
    return header + encoded + b"\x00\x00"


def _read_wide_string(data: bytes, offset: int) -> str:
    """从 LISTW 起始偏移 offset 读一个以 0 结尾的 UTF-16LE 字符串。"""
    if offset < 0 or offset + 2 > len(data) or offset % 2:
        raise EverythingError("Everything 结果偏移非法")
    pos = offset
    while pos + 1 < len(data):
        if data[pos] == 0 and data[pos + 1] == 0:
            return data[offset:pos].decode("utf-16-le", errors="replace")
        pos += 2
    raise EverythingError("Everything 结果字符串未结束")


def parse_reply_payload(data: bytes) -> list[FileHit]:
    """解析 ``EVERYTHING_IPC_LISTW`` 字节串，返回文件命中列表。"""
    if len(data) < _LIST_HEADER_SIZE:
        raise EverythingError("Everything 结果数据过短")
    fields = struct.unpack_from("<7I", data, 0)
    num_items = int(fields[5])
    items_end = _LIST_HEADER_SIZE + num_items * _ITEM_SIZE
    if items_end > len(data):
        raise EverythingError("Everything 结果条目数超出数据长度")
    hits: list[FileHit] = []
    for index in range(num_items):
        base = _LIST_HEADER_SIZE + index * _ITEM_SIZE
        flags, name_offset, path_offset = struct.unpack_from("<3I", data, base)
        name = _read_wide_string(data, int(name_offset))
        parent = _read_wide_string(data, int(path_offset))
        if parent:
            if parent[-1] in "\\/":
                full_path = parent + name
                shown_parent = parent.rstrip("\\/") or parent
            else:
                full_path = parent + "\\" + name
                shown_parent = parent
        else:
            full_path = name
            shown_parent = ""
        is_dir = bool(flags & ITEM_FLAG_FOLDER) or bool(flags & ITEM_FLAG_DRIVE)
        hits.append(FileHit(path=full_path, name=name, parent=shown_parent, is_dir=is_dir))
    return hits


# ---- 真实 Win32 调用层 ----

class _CopyDataStruct(ctypes.Structure):
    _fields_ = [
        ("dwData", ctypes.c_size_t),
        ("cbData", wintypes.DWORD),
        ("lpData", ctypes.c_void_p),
    ]


class _WndClassW(ctypes.Structure):
    _fields_ = [
        ("style", wintypes.UINT),
        ("lpfnWndProc", ctypes.c_void_p),
        ("cbClsExtra", ctypes.c_int),
        ("cbWndExtra", ctypes.c_int),
        ("hInstance", wintypes.HINSTANCE),
        ("hIcon", wintypes.HICON),
        ("hCursor", wintypes.HANDLE),
        ("hbrBackground", wintypes.HBRUSH),
        ("lpszMenuName", wintypes.LPCWSTR),
        ("lpszClassName", wintypes.LPCWSTR),
    ]


class _Msg(ctypes.Structure):
    """Win32 MSG 结构，供 PeekMessageW / TranslateMessage / DispatchMessageW 使用。"""

    _fields_ = [
        ("hwnd", wintypes.HWND),
        ("message", wintypes.UINT),
        ("wParam", wintypes.WPARAM),
        ("lParam", wintypes.LPARAM),
        ("time", wintypes.DWORD),
        ("pt", wintypes.POINT),
        ("lPrivate", wintypes.DWORD),
    ]


_WNDPROC = ctypes.WINFUNCTYPE(
    ctypes.c_ssize_t, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM
)


class _RealApi:
    """真实 user32/kernel32 调用；只在真实运行或冒烟脚本中使用。"""

    def __init__(self):
        self._user32 = ctypes.WinDLL("user32", use_last_error=True)
        self._kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        user32 = self._user32
        kernel32 = self._kernel32

        user32.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
        user32.FindWindowW.restype = wintypes.HWND
        user32.SendMessageTimeoutW.argtypes = [
            wintypes.HWND,
            wintypes.UINT,
            wintypes.WPARAM,
            wintypes.LPARAM,
            wintypes.UINT,
            wintypes.UINT,
            ctypes.POINTER(ctypes.c_size_t),
        ]
        user32.SendMessageTimeoutW.restype = ctypes.c_ssize_t
        user32.RegisterClassW.argtypes = [ctypes.POINTER(_WndClassW)]
        user32.RegisterClassW.restype = wintypes.ATOM
        user32.CreateWindowExW.argtypes = [
            wintypes.DWORD,
            wintypes.LPCWSTR,
            wintypes.LPCWSTR,
            wintypes.DWORD,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            wintypes.HWND,
            wintypes.HMENU,
            wintypes.HINSTANCE,
            wintypes.LPVOID,
        ]
        user32.CreateWindowExW.restype = wintypes.HWND
        user32.DestroyWindow.argtypes = [wintypes.HWND]
        user32.DestroyWindow.restype = wintypes.BOOL
        user32.DefWindowProcW.argtypes = [
            wintypes.HWND,
            wintypes.UINT,
            wintypes.WPARAM,
            wintypes.LPARAM,
        ]
        user32.DefWindowProcW.restype = ctypes.c_ssize_t
        user32.PeekMessageW.argtypes = [
            ctypes.POINTER(_Msg),
            wintypes.HWND,
            wintypes.UINT,
            wintypes.UINT,
            wintypes.UINT,
        ]
        user32.PeekMessageW.restype = wintypes.BOOL
        user32.TranslateMessage.argtypes = [ctypes.POINTER(_Msg)]
        user32.TranslateMessage.restype = wintypes.BOOL
        user32.DispatchMessageW.argtypes = [ctypes.POINTER(_Msg)]
        user32.DispatchMessageW.restype = ctypes.c_ssize_t
        kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
        kernel32.GetModuleHandleW.restype = wintypes.HMODULE

        self._class_name = f"OmlEverythingReply_{os.getpid()}_{id(self):x}"
        self._class_registered = False
        self._callbacks: dict[int, object] = {}
        self._wndproc = None

    def find_window(self, class_name: str, title: str | None = None) -> int:
        hwnd = self._user32.FindWindowW(class_name, title)
        return int(hwnd or 0)

    def send_message_timeout(
        self,
        hwnd: int,
        msg: int,
        wparam: int,
        lparam: int,
        flags: int,
        timeout_ms: int,
    ) -> tuple[bool, int]:
        result = ctypes.c_size_t(0)
        ok = self._user32.SendMessageTimeoutW(
            wintypes.HWND(hwnd),
            wintypes.UINT(msg),
            wintypes.WPARAM(wparam),
            wintypes.LPARAM(lparam),
            wintypes.UINT(flags),
            wintypes.UINT(timeout_ms),
            ctypes.byref(result),
        )
        return bool(ok), int(result.value)

    def send_copy_data(
        self,
        hwnd: int,
        msg: int,
        wparam: int,
        dw_data: int,
        data: bytes,
        flags: int,
        timeout_ms: int,
    ) -> tuple[bool, int]:
        buf = ctypes.create_string_buffer(bytes(data), max(1, len(data)))
        cds = _CopyDataStruct(
            dwData=int(dw_data),
            cbData=len(data),
            lpData=ctypes.cast(buf, ctypes.c_void_p),
        )
        return self.send_message_timeout(
            hwnd, msg, wparam, ctypes.addressof(cds), flags, timeout_ms
        )

    def _dispatch(self, hwnd, msg, wparam, lparam):
        if msg == WM_COPYDATA:
            callback = self._callbacks.get(int(hwnd or 0))
            if callback is not None:
                cds = _CopyDataStruct.from_address(int(lparam))
                length = int(cds.cbData)
                if cds.lpData and length > MAX_REPLY_BYTES:
                    # 超限回复不读取内存，传 None 让客户端按协议错误处理并丢弃。
                    payload = None
                elif cds.lpData and length:
                    payload = ctypes.string_at(cds.lpData, length)
                else:
                    payload = b""
                try:
                    result = callback(msg, int(wparam), int(cds.dwData), payload)
                except Exception:
                    return 0
                if result is not None:
                    return int(result)
        return int(
            self._user32.DefWindowProcW(
                wintypes.HWND(hwnd),
                wintypes.UINT(msg),
                wintypes.WPARAM(wparam),
                wintypes.LPARAM(lparam),
            )
        )

    def create_message_window(self, on_message) -> int:
        if not self._class_registered:
            self._wndproc = _WNDPROC(self._dispatch)
            hinst = self._kernel32.GetModuleHandleW(None)
            wc = _WndClassW()
            wc.lpfnWndProc = ctypes.cast(self._wndproc, ctypes.c_void_p)
            wc.hInstance = wintypes.HINSTANCE(hinst)
            wc.lpszClassName = self._class_name
            atom = self._user32.RegisterClassW(ctypes.byref(wc))
            if not atom:
                raise EverythingError(
                    f"注册查询结果窗口类失败（错误码 {ctypes.get_last_error()}）"
                )
            self._class_registered = True
        hinst = self._kernel32.GetModuleHandleW(None)
        hwnd = self._user32.CreateWindowExW(
            0,
            self._class_name,
            "oml-everything-query",
            0,
            0,
            0,
            0,
            0,
            wintypes.HWND(-3),  # HWND_MESSAGE：message-only 窗口
            None,
            wintypes.HINSTANCE(hinst),
            None,
        )
        if not hwnd:
            raise EverythingError(
                f"创建查询结果窗口失败（错误码 {ctypes.get_last_error()}）"
            )
        key = int(hwnd)
        self._callbacks[key] = on_message
        return key

    def destroy_window(self, hwnd: int) -> None:
        self._callbacks.pop(int(hwnd), None)
        self._user32.DestroyWindow(wintypes.HWND(hwnd))

    def pump_messages(self, until, timeout_ms: int) -> bool:
        """在调用线程泵消息直到 ``until()`` 为真或超时。

        使用 ``PeekMessageW(PM_REMOVE)`` 轮询而不使用会无限阻塞的 ``GetMessageW``；
        取到的消息按常规 ``TranslateMessage`` / ``DispatchMessageW`` 分派，空闲时短暂休眠。
        """
        deadline = time.monotonic() + max(0, int(timeout_ms)) / 1000.0
        msg = _Msg()
        while True:
            while self._user32.PeekMessageW(
                ctypes.byref(msg), None, 0, 0, PM_REMOVE
            ):
                self._user32.TranslateMessage(ctypes.byref(msg))
                self._user32.DispatchMessageW(ctypes.byref(msg))
            if until():
                return True
            if time.monotonic() >= deadline:
                return False
            time.sleep(0.005)


class EverythingClient:
    """Everything 1.4 只读 IPC 客户端。

    不发送重建、更新、退出等任何会修改索引或进程状态的命令。
    """

    def __init__(self, api=None, timeout_ms: int = 500):
        self._api = api if api is not None else _RealApi()
        self._timeout_ms = int(timeout_ms)
        self._cookie = 0x4F4D4C00
        self._cookie_lock = threading.Lock()

    def _next_cookie(self) -> int:
        """返回下一次查询使用的递增 reply cookie（非 0）。"""
        with self._cookie_lock:
            self._cookie = (self._cookie + 1) & 0xFFFFFFFF
            if self._cookie == 0:
                self._cookie = 1
            return self._cookie

    def _find_window(self) -> int:
        try:
            return int(self._api.find_window(EVERYTHING_WINDOW_CLASS))
        except Exception:
            return 0

    def is_available(self) -> bool:
        """Everything 窗口存在且数据库已加载。"""
        hwnd = self._find_window()
        if not hwnd:
            return False
        try:
            ok, result = self._api.send_message_timeout(
                hwnd, WM_USER, IPC_IS_DB_LOADED, 0, IPC_SEND_FLAGS, self._timeout_ms
            )
        except Exception:
            return False
        return bool(ok and result)

    def version(self) -> str | None:
        """返回形如 ``1.4.1.1032`` 的版本号；不可用或超时返回 None。"""
        hwnd = self._find_window()
        if not hwnd:
            return None
        parts: list[str] = []
        for command in (
            IPC_GET_MAJOR_VERSION,
            IPC_GET_MINOR_VERSION,
            IPC_GET_REVISION,
            IPC_GET_BUILD_NUMBER,
        ):
            try:
                ok, value = self._api.send_message_timeout(
                    hwnd, WM_USER, command, 0, IPC_SEND_FLAGS, self._timeout_ms
                )
            except Exception:
                return None
            if not ok:
                return None
            parts.append(str(int(value) & 0xFFFFFFFF))
        return ".".join(parts)

    def search(
        self,
        query: str,
        max_results: int = 256,
        timeout_ms: int = 1000,
    ) -> list[FileHit]:
        """只读搜索文件/文件夹；失败、超时或被 UIPI 拦截时抛 EverythingError。

        Everything 的查询调用通常立即返回，而结果 ``WM_COPYDATA`` 会在稍后发给
        reply 窗口，因此发送成功后必须在当前线程泵消息等待回复。
        """
        hwnd = self._find_window()
        if not hwnd:
            raise EverythingError("Everything 未运行")
        cookie = self._next_cookie()
        wait_ms = max(0, int(timeout_ms))
        collected: list[FileHit] = []
        received = False
        parse_error: EverythingError | None = None

        def on_message(msg: int, wparam: int, dw_data: int, data: bytes | None):
            nonlocal received, parse_error
            if msg != WM_COPYDATA or dw_data != cookie:
                return 0
            received = True
            if data is None:
                parse_error = EverythingError("Everything 回复长度超出上限")
                return 1
            try:
                collected.extend(parse_reply_payload(data))
            except EverythingError as exc:
                parse_error = exc
            return 1

        try:
            source_hwnd = int(self._api.create_message_window(on_message))
        except EverythingError:
            raise
        except Exception as exc:
            raise EverythingError(f"创建查询结果窗口失败：{exc}") from exc
        try:
            payload = build_query_payload(
                source_hwnd,
                cookie,
                query,
                max(0, int(max_results)),
            )
            ok, result = self._api.send_copy_data(
                hwnd,
                WM_COPYDATA,
                source_hwnd,
                EVERYTHING_IPC_COPYDATAQUERYW,
                payload,
                IPC_SEND_FLAGS,
                wait_ms,
            )
            if not ok:
                raise EverythingError("Everything 查询发送失败或超时")
            if not result:
                raise EverythingError(
                    "Everything 拒绝查询（可能被权限隔离或被 UIPI 拦截）"
                )
            if not received:
                try:
                    delivered = self._api.pump_messages(lambda: received, wait_ms)
                except Exception as exc:
                    raise EverythingError(f"等待 Everything 回复失败：{exc}") from exc
                if not delivered and not received:
                    raise EverythingError("Everything 查询超时或未返回结果")
        finally:
            try:
                self._api.destroy_window(source_hwnd)
            except Exception:
                pass
        if parse_error is not None:
            raise parse_error
        if not received:
            raise EverythingError("Everything 查询超时或未返回结果")
        return collected


def format_status(available: bool, version: str | None = None) -> str:
    """设置窗口里显示的一行 Everything 状态文字。"""
    if not available:
        return "Everything：未运行"
    if version:
        return f"Everything：已连接（{version}）"
    return "Everything：已连接"


def describe_status() -> str:
    """只读探测真实 Everything，返回设置页状态文字；任何失败都视为未运行。"""
    try:
        client = EverythingClient()
        if not client.is_available():
            return format_status(False, None)
        return format_status(True, client.version())
    except Exception:
        return format_status(False, None)
