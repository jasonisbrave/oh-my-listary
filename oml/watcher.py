"""文件系统变化监听：解析 FILE_NOTIFY_INFORMATION、合并变化并封装 ReadDirectoryChangesW。"""

from __future__ import annotations

import ctypes
from ctypes import wintypes
import os
import struct
import threading
from typing import Callable, NamedTuple

from . import win32api


def parse_changes(data: bytes) -> list[tuple[int, str]]:
    """解析 ReadDirectoryChangesW 返回的 FILE_NOTIFY_INFORMATION 链。

    返回 ``[(action, 相对路径), ...]``；损坏或越界的尾部会被忽略。
    """
    if not data:
        return []
    raw = bytes(data)
    size = len(raw)
    changes: list[tuple[int, str]] = []
    offset = 0
    while offset + 12 <= size:
        next_offset, action, name_len = struct.unpack_from("<III", raw, offset)
        start = offset + 12
        end = start + name_len
        if end > size:
            break
        name = raw[start:end]
        try:
            text = name.decode("utf-16-le")
        except UnicodeDecodeError:
            text = name.decode("utf-16-le", errors="replace")
        changes.append((int(action), text.rstrip("\x00")))
        if next_offset == 0:
            break
        if next_offset < 12 or offset + next_offset >= size:
            break
        offset += next_offset
    return changes


class ChangeBatch(NamedTuple):
    """一批待处理的增量变化。"""

    dirs: list[str]
    subtrees: list[str]
    overflow: bool = False


class ChangeCoalescer:
    """合并通知路径：每个事件记为「父目录需重扫」和「该路径的子树需检查」。"""

    def __init__(
        self,
        root: str | None = None,
        is_excluded: Callable[[str], bool] | None = None,
        max_pending: int = 50000,
    ):
        self.root = os.path.abspath(root) if root else None
        self.is_excluded = is_excluded
        self.max_pending = max(1, int(max_pending))
        self._dirs: dict[str, None] = {}
        self._subtrees: dict[str, None] = {}
        self._overflow = False
        self._lock = threading.Lock()

    @property
    def overflowed(self) -> bool:
        with self._lock:
            return self._overflow

    @property
    def pending_count(self) -> int:
        with self._lock:
            return len(self._dirs) + len(self._subtrees)

    def mark_overflow(self) -> None:
        """缓冲溢出或待处理过多：升级为一次全量重扫。"""
        with self._lock:
            self._overflow = True
            self._dirs.clear()
            self._subtrees.clear()

    def _normalize(self, path: str) -> str:
        text = str(path)
        if self.root and not os.path.isabs(text):
            text = os.path.join(self.root, text)
        return os.path.abspath(text)

    def add(self, path: str) -> None:
        """记录一个发生变化（或删除）的路径。"""
        if not path:
            return
        absolute = self._normalize(path)
        if self.is_excluded is not None and self.is_excluded(absolute):
            return
        parent = os.path.dirname(absolute)
        with self._lock:
            if self._overflow:
                return
            if parent:
                self._dirs[parent] = None
            self._subtrees[absolute] = None
            if len(self._dirs) + len(self._subtrees) > self.max_pending:
                self._overflow = True
                self._dirs.clear()
                self._subtrees.clear()

    def take_batch(self, max_dirs: int = 200) -> ChangeBatch:
        """取出至多 ``max_dirs`` 个脏目录和同样数量的待检查路径。"""
        limit = max(1, int(max_dirs))
        with self._lock:
            if self._overflow:
                self._overflow = False
                return ChangeBatch([], [], True)
            dirs: list[str] = []
            while self._dirs and len(dirs) < limit:
                key = next(iter(self._dirs))
                del self._dirs[key]
                dirs.append(key)
            subtrees: list[str] = []
            while self._subtrees and len(subtrees) < limit:
                key = next(iter(self._subtrees))
                del self._subtrees[key]
                subtrees.append(key)
            return ChangeBatch(dirs, subtrees, False)


class _OVERLAPPED(ctypes.Structure):
    _fields_ = [
        ("Internal", ctypes.c_size_t),
        ("InternalHigh", ctypes.c_size_t),
        ("Offset", wintypes.DWORD),
        ("OffsetHigh", wintypes.DWORD),
        ("hEvent", wintypes.HANDLE),
    ]


_WATCH_FLAGS = (
    win32api.FILE_NOTIFY_CHANGE_FILE_NAME
    | win32api.FILE_NOTIFY_CHANGE_DIR_NAME
)

# 停止时等待内核完成挂起 I/O 超时的资源：永不释放，避免内核写入已释放的 OVERLAPPED/缓冲区。
_ABANDONED_WATCH_RESOURCES: list[tuple] = []


class DirectoryWatcher:
    """在一个根目录上以后台线程使用 overlapped ReadDirectoryChangesW 监听变化。"""

    def __init__(
        self,
        root: str,
        on_change: Callable[[str], None],
        *,
        is_excluded: Callable[[str], bool] | None = None,
        on_overflow: Callable[[], None] | None = None,
        on_error: Callable[[str], None] | None = None,
        buffer_size: int = 65536,
    ):
        self.root = os.path.abspath(str(root))
        self.on_change = on_change
        self.is_excluded = is_excluded
        self.on_overflow = on_overflow
        self.on_error = on_error
        self.buffer_size = max(1024, int(buffer_size))
        self.error: str | None = None
        self._stop = threading.Event()
        self._done = threading.Event()
        self._thread: threading.Thread | None = None
        self._state_lock = threading.Lock()
        self._dir_handle = None
        self._overlapped: _OVERLAPPED | None = None
        self._event = None

    def start(self) -> None:
        if self._thread is not None and self._thread.is_alive():
            return
        self._stop.clear()
        self._done.clear()
        thread = threading.Thread(
            target=self._run, name="oml-dir-watch", daemon=True
        )
        self._thread = thread
        thread.start()

    def is_alive(self) -> bool:
        return self._thread is not None and self._thread.is_alive()

    def stop(self, timeout: float = 3.0) -> None:
        """请求监听线程退出，用 CancelIoEx 取消挂起的读取后等待其结束。"""
        self._stop.set()
        with self._state_lock:
            handle = self._dir_handle
            ov = self._overlapped
        if handle and ov is not None:
            try:
                win32api.kernel32.CancelIoEx(handle, ctypes.byref(ov))
            except Exception:
                pass
        thread = self._thread
        if thread is not None and thread.is_alive():
            thread.join(timeout)
        self._done.set()

    def _report_error(self, message: str) -> None:
        self.error = message
        callback = self.on_error
        if callback is not None:
            try:
                callback(message)
            except Exception:
                pass

    def _run(self) -> None:
        handle = None
        event = None
        buffer = None
        read_pending = False
        try:
            event = win32api.kernel32.CreateEventW(None, False, False, None)
            if not event:
                self._report_error("创建监听事件失败")
                return
            handle = win32api.kernel32.CreateFileW(
                self.root,
                win32api.FILE_LIST_DIRECTORY,
                win32api.FILE_SHARE_READ
                | win32api.FILE_SHARE_WRITE
                | win32api.FILE_SHARE_DELETE,
                None,
                win32api.OPEN_EXISTING,
                win32api.FILE_FLAG_BACKUP_SEMANTICS
                | win32api.FILE_FLAG_OVERLAPPED,
                None,
            )
            if handle in (None, 0, win32api.INVALID_HANDLE_VALUE):
                self._report_error(f"无法监听目录：{self.root}")
                return
            ov = _OVERLAPPED()
            ov.hEvent = event
            with self._state_lock:
                self._event = event
                self._dir_handle = handle
                self._overlapped = ov
            buffer = ctypes.create_string_buffer(self.buffer_size)
            while not self._stop.is_set():
                bytes_returned = wintypes.DWORD(0)
                ov.Internal = 0
                ov.InternalHigh = 0
                ov.Offset = 0
                ov.OffsetHigh = 0
                ok = win32api.kernel32.ReadDirectoryChangesW(
                    handle,
                    ctypes.cast(buffer, ctypes.c_void_p),
                    self.buffer_size,
                    True,
                    _WATCH_FLAGS,
                    ctypes.byref(bytes_returned),
                    ctypes.byref(ov),
                    None,
                )
                if not ok:
                    err = ctypes.get_last_error()
                    if err != win32api.ERROR_IO_PENDING:
                        if err == win32api.ERROR_NOTIFY_ENUM_DIR:
                            self._notify_overflow()
                            continue
                        if not self._stop.is_set():
                            self._report_error(f"监听目录失败：{self.root}（错误 {err}）")
                        return
                # 成功发起或 ERROR_IO_PENDING 后，内核都可能在稍后写入 OVERLAPPED/缓冲区；
                # 停止或退出时必须等这次读取完成后再释放内存，避免 use-after-free。
                read_pending = True
                # 使用 overlapped 时 ReadDirectoryChangesW 返回非零只表示请求已发起，
                # 完成信号要等 hEvent；此时直接 GetOverlappedResult(bWait=False) 会得到 996。
                completed = False
                while not completed and not self._stop.is_set():
                    wait = win32api.kernel32.WaitForSingleObject(event, 200)
                    if wait == win32api.WAIT_OBJECT_0:
                        completed = True
                        break
                    if wait == win32api.WAIT_TIMEOUT:
                        continue
                    return
                if self._stop.is_set():
                    break
                if not completed:
                    continue
                transferred = wintypes.DWORD(0)
                res = win32api.kernel32.GetOverlappedResult(
                    handle, ctypes.byref(ov), ctypes.byref(transferred), False
                )
                read_pending = False
                if not res:
                    err = ctypes.get_last_error()
                    if err == win32api.ERROR_NOTIFY_ENUM_DIR:
                        self._notify_overflow()
                        continue
                    if err in (995, 1236):  # ERROR_OPERATION_ABORTED / ERROR_CONNECTION_ABORTED
                        if self._stop.is_set():
                            break
                    if not self._stop.is_set():
                        self._report_error(f"监听目录失败：{self.root}（错误 {err}）")
                    return
                count = int(transferred.value)
                if count <= 0:
                    # 缓冲溢出时可能返回 0 字节，要求全量重扫。
                    self._notify_overflow()
                    continue
                raw = buffer.raw[:count]
                for _action, relative in parse_changes(raw):
                    if not relative:
                        continue
                    absolute = (
                        relative
                        if os.path.isabs(relative)
                        else os.path.join(self.root, relative)
                    )
                    if self.is_excluded is not None and self.is_excluded(absolute):
                        continue
                    try:
                        self.on_change(relative)
                    except Exception:
                        pass
        except Exception as exc:
            if not self._stop.is_set():
                self._report_error(f"监听目录异常：{self.root}（{exc}）")
        finally:
            with self._state_lock:
                held_handle = self._dir_handle
                held_ov = self._overlapped
                self._dir_handle = None
                self._overlapped = None
                self._event = None
            abandoned = False
            if held_handle not in (None, 0, win32api.INVALID_HANDLE_VALUE):
                if held_ov is not None:
                    try:
                        win32api.kernel32.CancelIoEx(held_handle, ctypes.byref(held_ov))
                    except Exception:
                        pass
                completed = not read_pending
                if read_pending:
                    completed = False
                    if held_ov is not None and event:
                        try:
                            completed = (
                                win32api.kernel32.WaitForSingleObject(event, 2000)
                                == win32api.WAIT_OBJECT_0
                            )
                        except Exception:
                            completed = False
                if not completed:
                    # 等待超时或无法确认完成：内核可能仍会写入这些内存；
                    # 句柄、事件、OVERLAPPED 和缓冲区全部保留到模块级列表永不释放。
                    _ABANDONED_WATCH_RESOURCES.append(
                        (held_handle, event, held_ov, buffer)
                    )
                    abandoned = True
                else:
                    try:
                        win32api.kernel32.CloseHandle(held_handle)
                    except Exception:
                        pass
            if event and not abandoned:
                try:
                    win32api.kernel32.CloseHandle(event)
                except Exception:
                    pass
            self._done.set()

    def _notify_overflow(self) -> None:
        callback = self.on_overflow
        if callback is not None:
            try:
                callback()
            except Exception:
                pass
        elif self.on_change is not None:
            try:
                self.on_change(None)  # type: ignore[arg-type]
            except Exception:
                pass
