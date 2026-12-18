"""文件系统变化解析与增量变化合并的纯逻辑测试（不启动真实监听线程）。"""

from __future__ import annotations

import ctypes
import os
import struct
import threading
import time
import unittest
from unittest import mock

from oml import win32api
from oml.watcher import (
    ChangeBatch,
    ChangeCoalescer,
    DirectoryWatcher,
    parse_changes,
)


def _chain(records: list[tuple[int, str]]) -> bytes:
    """把若干条 (action, name) 编码为带 NextEntryOffset 的 FILE_NOTIFY_INFORMATION 链。"""
    raw = bytearray()
    offsets: list[int] = []
    for action, name in records:
        offsets.append(len(raw))
        encoded = name.encode("utf-16-le")
        raw += struct.pack("<III", 0, action, len(encoded)) + encoded
        raw += b"\x00" * ((-len(raw)) % 4)
    for index, offset in enumerate(offsets):
        next_offset = offsets[index + 1] - offset if index + 1 < len(offsets) else 0
        struct.pack_into("<I", raw, offset, next_offset)
    return bytes(raw)


class ParseChangesTests(unittest.TestCase):
    def test_empty_bytes(self):
        self.assertEqual(parse_changes(b""), [])

    def test_multiple_records_and_rename_actions(self):
        data = _chain(
            [
                (1, "added.txt"),
                (2, "删除 文件.txt"),
                (4, "old\\dir"),
                (5, "new\\dir"),
                (3, "modified.log"),
            ]
        )
        self.assertEqual(
            parse_changes(data),
            [
                (1, "added.txt"),
                (2, "删除 文件.txt"),
                (4, "old\\dir"),
                (5, "new\\dir"),
                (3, "modified.log"),
            ],
        )

    def test_name_with_nul_padding_is_trimmed(self):
        encoded = "中文.txt".encode("utf-16-le") + b"\x00\x00"
        raw = struct.pack("<III", 0, 1, len(encoded)) + encoded
        self.assertEqual(parse_changes(raw), [(1, "中文.txt")])

    def test_truncated_name_is_ignored(self):
        raw = struct.pack("<III", 0, 1, 100) + "short".encode("utf-16-le")
        self.assertEqual(parse_changes(raw), [])

    def test_dangling_next_offset_keeps_parsed_prefix(self):
        first = bytearray(_chain([(1, "a.txt")]))
        # 第一条记录本应结束（next_offset=0），改成指向缓冲之外的偏移。
        struct.pack_into("<I", first, 0, 4096)
        self.assertEqual(parse_changes(bytes(first)), [(1, "a.txt")])

    def test_trailing_garbage_after_end_is_ignored(self):
        data = _chain([(1, "a.txt")]) + b"junk-trailing-bytes"
        self.assertEqual(parse_changes(data), [(1, "a.txt")])

    def test_invalid_utf16_is_replaced_not_crashing(self):
        name = b"a\x00b"  # 奇数长度
        raw = struct.pack("<III", 0, 1, len(name)) + name
        changes = parse_changes(raw)
        self.assertEqual(len(changes), 1)
        self.assertEqual(changes[0][0], 1)
        self.assertTrue(changes[0][1].startswith("a"))


class ChangeCoalescerTests(unittest.TestCase):
    def setUp(self):
        self.root = os.path.abspath(r"C:\watch-root")

    def _coalescer(self, **kwargs) -> ChangeCoalescer:
        return ChangeCoalescer(root=self.root, **kwargs)

    def test_file_event_marks_parent_dir_and_subtree_check(self):
        coal = self._coalescer()
        coal.add("sub\\a.txt")
        coal.add("sub\\b.txt")
        batch = coal.take_batch(10)
        self.assertIsInstance(batch, ChangeBatch)
        self.assertFalse(batch.overflow)
        self.assertEqual(batch.dirs, [os.path.join(self.root, "sub")])
        self.assertEqual(
            set(batch.subtrees),
            {
                os.path.join(self.root, "sub", "a.txt"),
                os.path.join(self.root, "sub", "b.txt"),
            },
        )
        self.assertEqual(coal.pending_count, 0)

    def test_directory_event_checks_parent_and_whole_path(self):
        coal = self._coalescer()
        coal.add("folder")
        batch = coal.take_batch(10)
        self.assertEqual(batch.dirs, [self.root])
        self.assertEqual(batch.subtrees, [os.path.join(self.root, "folder")])

    def test_same_directory_merged(self):
        coal = self._coalescer()
        for index in range(20):
            coal.add(f"same\\file-{index}.txt")
        batch = coal.take_batch(100)
        self.assertEqual(batch.dirs, [os.path.join(self.root, "same")])
        self.assertEqual(len(batch.subtrees), 20)

    def test_excluded_path_ignored(self):
        coal = self._coalescer(
            is_excluded=lambda path: "node_modules" in path.casefold()
        )
        coal.add("src\\node_modules\\x.js")
        coal.add("src\\keep\\y.js")
        batch = coal.take_batch(10)
        self.assertEqual(
            batch.dirs,
            [os.path.join(self.root, "src", "keep")],
        )
        self.assertEqual(
            batch.subtrees, [os.path.join(self.root, "src", "keep", "y.js")]
        )

    def test_take_batch_limits_items(self):
        coal = self._coalescer()
        for index in range(3):
            coal.add(f"d{index}\\f.txt")
        first = coal.take_batch(2)
        self.assertEqual(len(first.dirs), 2)
        self.assertEqual(len(first.subtrees), 2)
        self.assertEqual(coal.pending_count, 2)
        second = coal.take_batch(2)
        self.assertEqual(len(second.dirs), 1)
        self.assertEqual(len(second.subtrees), 1)
        self.assertEqual(coal.pending_count, 0)

    def test_limit_overflow_upgrades_to_full_rescan_once(self):
        coal = self._coalescer(max_pending=2)
        coal.add("a")
        self.assertFalse(coal.overflowed)
        self.assertEqual(coal.pending_count, 2)  # 父目录 + 该路径
        coal.add("b")
        self.assertTrue(coal.overflowed)
        self.assertEqual(coal.pending_count, 0)

        batch = coal.take_batch(10)
        self.assertTrue(batch.overflow)
        self.assertEqual((batch.dirs, batch.subtrees), ([], []))
        self.assertFalse(coal.overflowed)

        # 溢出批次被取走后，后续正常变化可以继续记录。
        coal.add("c")
        after = coal.take_batch(10)
        self.assertFalse(after.overflow)
        self.assertEqual(after.subtrees, [os.path.join(self.root, "c")])

    def test_mark_overflow_clears_pending(self):
        coal = self._coalescer()
        coal.add("x\\y.txt")
        coal.mark_overflow()
        self.assertTrue(coal.overflowed)
        self.assertEqual(coal.pending_count, 0)
        batch = coal.take_batch(10)
        self.assertTrue(batch.overflow)
        self.assertFalse(coal.overflowed)
        self.assertEqual(coal.take_batch(10), ChangeBatch([], [], False))

    def test_absolute_path_is_accepted_and_empty_ignored(self):
        coal = self._coalescer()
        absolute = os.path.join(self.root, "abs", "f.txt")
        coal.add("")
        coal.add(absolute)
        batch = coal.take_batch(10)
        self.assertEqual(batch.dirs, [os.path.join(self.root, "abs")])
        self.assertEqual(batch.subtrees, [absolute])

    def test_default_pending_limit_is_50000(self):
        self.assertEqual(self._coalescer().max_pending, 50000)


class WatchFlagsTests(unittest.TestCase):
    def test_watch_flags_only_name_changes(self):
        from oml import watcher

        expected = (
            win32api.FILE_NOTIFY_CHANGE_FILE_NAME
            | win32api.FILE_NOTIFY_CHANGE_DIR_NAME
        )
        self.assertEqual(watcher._WATCH_FLAGS, expected)
        for name in (
            "FILE_NOTIFY_CHANGE_ATTRIBUTES",
            "FILE_NOTIFY_CHANGE_SIZE",
            "FILE_NOTIFY_CHANGE_LAST_WRITE",
            "FILE_NOTIFY_CHANGE_CREATION",
        ):
            bit = getattr(win32api, name, 0)
            self.assertFalse(watcher._WATCH_FLAGS & bit, name)


class _FakeKernel32:
    """记录调用顺序的假 kernel32，仅用于验证监听线程的停止路径。"""

    def __init__(
        self,
        *,
        read_mode="success",
        complete_empty=False,
        final_wait_result=None,
    ):
        self.read_mode = read_mode
        self.complete_empty = complete_empty
        self.final_wait_result = final_wait_result
        self.calls: list[tuple] = []
        self.read_started = threading.Event()
        self.read_count = 0

    def CreateEventW(self, *args):
        self.calls.append(("CreateEventW",))
        return 101

    def CreateFileW(self, *args):
        self.calls.append(("CreateFileW",))
        return 202

    def ReadDirectoryChangesW(self, *args):
        self.read_count += 1
        self.calls.append(("ReadDirectoryChangesW", self.read_count))
        self.read_started.set()
        if self.read_mode == "pending":
            ctypes.set_last_error(win32api.ERROR_IO_PENDING)
            return False
        return True

    def WaitForSingleObject(self, handle, timeout):
        self.calls.append(("WaitForSingleObject", handle, timeout))
        if timeout >= 1000:
            if self.final_wait_result is not None:
                return self.final_wait_result
            return win32api.WAIT_OBJECT_0
        if self.complete_empty:
            return win32api.WAIT_OBJECT_0
        time.sleep(0.005)
        return win32api.WAIT_TIMEOUT

    def GetOverlappedResult(self, handle, ov, transferred, wait):
        self.calls.append(("GetOverlappedResult", handle))
        if self.complete_empty:
            ctypes.cast(
                transferred, ctypes.POINTER(ctypes.c_uint32)
            ).contents.value = 0
            return True
        return False

    def CancelIoEx(self, handle, ov):
        self.calls.append(("CancelIoEx", handle))
        return True

    def CloseHandle(self, handle):
        self.calls.append(("CloseHandle", handle))
        return True


class DirectoryWatcherStopTests(unittest.TestCase):
    def test_stop_waits_for_pending_overlapped_read_before_closing_handles(self):
        for read_mode in ("success", "pending"):
            with self.subTest(read_mode=read_mode):
                fake = _FakeKernel32(read_mode=read_mode)
                watcher = DirectoryWatcher(
                    os.path.abspath(os.getcwd()),
                    lambda _relative: None,
                )
                with mock.patch.object(win32api, "kernel32", fake):
                    watcher.start()
                    self.assertTrue(fake.read_started.wait(2.0))
                    watcher.stop(timeout=2.0)
                    self.assertFalse(watcher.is_alive())

                calls = fake.calls
                wait_2000 = [
                    i
                    for i, call in enumerate(calls)
                    if call == ("WaitForSingleObject", 101, 2000)
                ]
                self.assertTrue(wait_2000, f"停止时未等待 pending 事件：{calls}")
                wait_index = wait_2000[-1]
                last_cancel = max(
                    i for i, call in enumerate(calls) if call == ("CancelIoEx", 202)
                )
                close_handle = [
                    i for i, call in enumerate(calls) if call == ("CloseHandle", 202)
                ]
                close_event = [
                    i for i, call in enumerate(calls) if call == ("CloseHandle", 101)
                ]
                self.assertTrue(close_handle and close_event, calls)
                self.assertLess(last_cancel, wait_index)
                self.assertLess(wait_index, close_handle[-1])
                self.assertLess(wait_index, close_event[-1])
                self.assertIsNone(watcher._dir_handle)
                self.assertIsNone(watcher._overlapped)
                self.assertIsNone(watcher._event)

    def test_stop_timeout_leaks_handles_overlapped_and_buffer(self):
        from oml import watcher as watcher_module

        fake = _FakeKernel32(
            read_mode="pending",
            final_wait_result=win32api.WAIT_TIMEOUT,
        )
        abandoned: list[tuple] = []
        watcher = DirectoryWatcher(
            os.path.abspath(os.getcwd()),
            lambda _relative: None,
        )
        with mock.patch.object(win32api, "kernel32", fake), \
                mock.patch.object(
                    watcher_module, "_ABANDONED_WATCH_RESOURCES", abandoned
                ):
            watcher.start()
            self.assertTrue(fake.read_started.wait(2.0))
            watcher.stop(timeout=2.0)
            self.assertFalse(watcher.is_alive())

        calls = fake.calls
        self.assertIn(("WaitForSingleObject", 101, 2000), calls)
        self.assertFalse(
            any(call[0] == "CloseHandle" for call in calls),
            f"等待超时后不应关闭句柄或事件：{calls}",
        )
        self.assertEqual(len(abandoned), 1)
        handle, event, overlapped, buffer = abandoned[0]
        self.assertEqual((handle, event), (202, 101))
        self.assertIsNotNone(overlapped)
        self.assertIsNotNone(buffer)

    def test_no_final_wait_after_overlapped_result_cleared_pending(self):
        fake = _FakeKernel32(complete_empty=True)
        watcher = DirectoryWatcher(
            os.path.abspath(os.getcwd()),
            lambda _relative: None,
            on_overflow=lambda: watcher._stop.set(),
        )
        with mock.patch.object(win32api, "kernel32", fake):
            watcher.start()
            self.assertTrue(watcher._done.wait(2.0))
            self.assertIsNotNone(watcher._thread)
            watcher._thread.join(2.0)
            self.assertFalse(watcher.is_alive())

        calls = fake.calls
        self.assertIn(("GetOverlappedResult", 202), calls)
        self.assertIn(("CloseHandle", 202), calls)
        self.assertIn(("CloseHandle", 101), calls)
        self.assertFalse(
            any(call == ("WaitForSingleObject", 101, 2000) for call in calls),
            f"read_pending 已清零，不应再等待 2 秒：{calls}",
        )


if __name__ == "__main__":
    unittest.main()
