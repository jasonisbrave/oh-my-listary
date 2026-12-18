"""Everything IPC 请求编码、结果解析与客户端行为测试（全部注入假 api）。"""

from __future__ import annotations

import ctypes
import struct
import unittest
from unittest import mock

import oml.everything as everything
from oml.everything import (
    EVERYTHING_IPC_COPYDATAQUERYW,
    EVERYTHING_WINDOW_CLASS,
    EverythingClient,
    EverythingError,
    FileHit,
    IPC_GET_BUILD_NUMBER,
    IPC_GET_MAJOR_VERSION,
    IPC_GET_MINOR_VERSION,
    IPC_GET_REVISION,
    IPC_IS_DB_LOADED,
    IPC_SEND_FLAGS,
    MAX_REPLY_BYTES,
    SMTO_ABORTIFHUNG,
    SMTO_BLOCK,
    WM_COPYDATA,
    WM_USER,
    build_query_payload,
    format_status,
    parse_reply_payload,
)


def _make_reply(items: list[tuple[int, str, str]]) -> bytes:
    """按 EVERYTHING_IPC_LISTW 布局构造结果字节串；偏移单位为字节。"""
    header_size = 28
    item_size = 12
    data_start = header_size + item_size * len(items)
    strings = bytearray()
    entries = []
    for flags, name, parent in items:
        name_offset = data_start + len(strings)
        strings += name.encode("utf-16-le") + b"\x00\x00"
        parent_offset = data_start + len(strings)
        strings += parent.encode("utf-16-le") + b"\x00\x00"
        entries.append((flags, name_offset, parent_offset))
    header = struct.pack(
        "<7I",
        len(items),  # totfolders
        0,           # totfiles
        len(items),  # totitems
        len(items),  # numfolders
        0,           # numfiles
        len(items),  # numitems
        0,           # offset
    )
    body = b"".join(struct.pack("<3I", *entry) for entry in entries)
    return header + body + bytes(strings)


class QueryPayloadTests(unittest.TestCase):
    def test_query_payload_layout(self):
        payload = build_query_payload(0x1234, 0x4F4D4C31, "oml 测试", 10)
        self.assertEqual(
            struct.unpack_from("<5I", payload, 0),
            (0x1234, 0x4F4D4C31, 0, 0, 10),
        )
        self.assertEqual(payload[20:], "oml 测试".encode("utf-16-le") + b"\x00\x00")

    def test_query_payload_flags_offset_and_max_results_mask(self):
        payload = build_query_payload(
            0x1_0000_0002,
            17,
            "abc",
            0xFFFFFFFF,
            search_flags=0x08,
            offset=5,
        )
        self.assertEqual(
            struct.unpack_from("<5I", payload, 0),
            (0x00000002, 17, 0x08, 5, 0xFFFFFFFF),
        )
        self.assertTrue(payload.endswith(b"a\x00b\x00c\x00\x00\x00"))

    def test_query_payload_strips_embedded_nul(self):
        payload = build_query_payload(1, 2, "a\x00b", 1)
        self.assertEqual(payload[20:], "ab".encode("utf-16-le") + b"\x00\x00")


class ReplyParsingTests(unittest.TestCase):
    def test_parse_real_layout_items_and_flags(self):
        data = _make_reply(
            [
                (0, "report.docx", r"D:\docs"),
                (1, "projects", r"D:\docs"),
                (2, "C:", ""),
            ]
        )
        hits = parse_reply_payload(data)
        self.assertEqual(
            hits,
            [
                FileHit(r"D:\docs\report.docx", "report.docx", r"D:\docs", False),
                FileHit(r"D:\docs\projects", "projects", r"D:\docs", True),
                FileHit("C:", "C:", "", True),
            ],
        )

    def test_parent_with_trailing_separator_not_doubled(self):
        data = _make_reply([(0, "a.txt", "C:\\")])
        hits = parse_reply_payload(data)
        self.assertEqual(hits[0].path, "C:\\a.txt")
        self.assertEqual(hits[0].parent, "C:")

    def test_empty_result_list(self):
        data = _make_reply([])
        self.assertEqual(parse_reply_payload(data), [])

    def test_malformed_replies_raise(self):
        with self.assertRaises(EverythingError):
            parse_reply_payload(b"\x00" * 10)
        header = struct.pack("<7I", 0, 0, 0, 0, 0, 5, 0)
        with self.assertRaises(EverythingError):
            parse_reply_payload(header)
        # 字符串偏移越界
        bad = struct.pack("<7I", 1, 0, 1, 1, 0, 1, 0) + struct.pack("<3I", 0, 0xFFFF, 0)
        with self.assertRaises(EverythingError):
            parse_reply_payload(bad)
        # 字符串没有 0 结尾
        no_nul = struct.pack("<7I", 1, 0, 1, 1, 0, 1, 0) + struct.pack("<3I", 0, 40, 40) + b"A\x00"
        with self.assertRaises(EverythingError):
            parse_reply_payload(no_nul)
        # 奇数偏移
        odd = struct.pack("<7I", 1, 0, 1, 1, 0, 1, 0) + struct.pack("<3I", 0, 41, 40) + b"A\x00"
        with self.assertRaises(EverythingError):
            parse_reply_payload(odd)


class FakeApi:
    def __init__(
        self,
        *,
        window=0x100,
        db_loaded=True,
        version=(1, 4, 1, 1032),
        reply_items=None,
        reply_ok=True,
        callback_exception=None,
        reply_timeout=False,
        stale_reply_items=None,
        stale_only=False,
    ):
        self.window = window
        self.db_loaded = db_loaded
        self.version = version
        if reply_items is None:
            reply_items = [
                (0, "oml.txt", r"D:\work"),
                (1, "oml", r"D:\work"),
            ]
        self.reply_items = list(reply_items)
        self.reply_ok = reply_ok
        self.callback_exception = callback_exception
        self.reply_timeout = reply_timeout
        self.stale_reply_items = stale_reply_items
        self.stale_only = stale_only
        self.messages: list[tuple[int, int, int, int]] = []
        self.copy_calls: list[dict] = []
        self.pump_calls: list[int] = []
        self.events: list[str] = []
        self.created = 0
        self.destroyed: list[int] = []
        self._callback = None
        self._pending_replies: list[tuple[int, int, bytes]] = []
        self._next_hwnd = 0x2000

    def find_window(self, class_name, title=None):
        return self.window if class_name == EVERYTHING_WINDOW_CLASS else 0

    def send_message_timeout(self, hwnd, msg, wparam, lparam, flags, timeout_ms):
        self.messages.append((int(hwnd), int(msg), int(wparam), int(flags)))
        if msg == WM_USER and wparam == IPC_IS_DB_LOADED:
            return True, int(self.db_loaded)
        if msg == WM_USER and wparam in (0, 1, 2, 3):
            return True, self.version[int(wparam)]
        return True, 0

    def create_message_window(self, on_message):
        self.created += 1
        self._callback = on_message
        self._next_hwnd += 1
        return self._next_hwnd

    def destroy_window(self, hwnd):
        self.destroyed.append(int(hwnd))
        self._callback = None
        self._pending_replies.clear()

    def send_copy_data(self, hwnd, msg, wparam, dw_data, data, flags, timeout_ms):
        self.events.append("send")
        self.copy_calls.append(
            {
                "hwnd": int(hwnd),
                "msg": int(msg),
                "wparam": int(wparam),
                "dw_data": int(dw_data),
                "data": bytes(data),
                "flags": int(flags),
                "timeout": int(timeout_ms),
            }
        )
        if not self.reply_ok:
            return False, 0
        if self.reply_timeout:
            return True, 1
        reply_msg = struct.unpack_from("<I", data, 4)[0]
        if self.stale_reply_items is not None:
            stale_cookie = (reply_msg ^ 0x5A5A5A5A) & 0xFFFFFFFF
            self._pending_replies.append(
                (int(hwnd), stale_cookie, _make_reply(self.stale_reply_items))
            )
        if not self.stale_only:
            payload = (
                self.callback_exception
                if self.callback_exception is not None
                else _make_reply(self.reply_items)
            )
            self._pending_replies.append((int(hwnd), int(reply_msg), payload))
        return True, 1

    def pump_messages(self, until, timeout_ms):
        """模拟 Everything 不立即回复：消息在泵消息时才投递给窗口回调。"""
        self.events.append("pump")
        self.pump_calls.append(int(timeout_ms))
        while self._pending_replies:
            hwnd, cookie, payload = self._pending_replies.pop(0)
            self._callback(WM_COPYDATA, hwnd, cookie, payload)
            self.events.append("callback")
        return bool(until())


class _OversizedReplyApi(FakeApi):
    """模拟 Everything 回了一条超限数据：窗口回调收到 data=None。"""

    def send_copy_data(self, hwnd, msg, wparam, dw_data, data, flags, timeout_ms):
        self.events.append("send")
        reply_msg = struct.unpack_from("<I", data, 4)[0]
        self._pending_replies.append((int(hwnd), int(reply_msg), None))
        return True, 1


class EverythingClientTests(unittest.TestCase):
    def test_ipc_send_flags_block_and_abort_if_hung_only(self):
        self.assertEqual(IPC_SEND_FLAGS, SMTO_BLOCK | SMTO_ABORTIFHUNG)
        self.assertEqual(IPC_SEND_FLAGS & everything.SMTO_NOTIMEOUTIFNOTHUNG, 0)
        self.assertEqual(MAX_REPLY_BYTES, 16 * 1024 * 1024)

    def test_search_rejects_oversized_reply_as_protocol_error(self):
        api = _OversizedReplyApi()
        with self.assertRaises(EverythingError) as ctx:
            EverythingClient(api).search("x", timeout_ms=50)
        self.assertIn("超出上限", str(ctx.exception))
        self.assertEqual(api.destroyed, [0x2001])

    def test_dispatch_does_not_read_oversized_copy_data_payload(self):
        raw = everything._CopyDataStruct()
        buffer = ctypes.create_string_buffer(b"x")
        raw.dwData = 1
        raw.cbData = MAX_REPLY_BYTES + 1
        raw.lpData = ctypes.cast(buffer, ctypes.c_void_p)
        received: list[object] = []
        api = object.__new__(everything._RealApi)
        api._callbacks = {
            1: lambda msg, wparam, dw_data, data: received.append(data) or 1
        }
        with mock.patch.object(ctypes, "string_at") as string_at:
            result = api._dispatch(1, WM_COPYDATA, 2, ctypes.addressof(raw))
        self.assertEqual(result, 1)
        self.assertEqual(received, [None])
        string_at.assert_not_called()

    def test_is_available_and_version_read_only_commands(self):
        api = FakeApi()
        client = EverythingClient(api, timeout_ms=250)
        self.assertTrue(client.is_available())
        self.assertEqual(client.version(), "1.4.1.1032")
        allowed = {
            IPC_GET_MAJOR_VERSION,
            IPC_GET_MINOR_VERSION,
            IPC_GET_REVISION,
            IPC_GET_BUILD_NUMBER,
            IPC_IS_DB_LOADED,
        }
        for hwnd, msg, wparam, flags in api.messages:
            self.assertEqual(hwnd, 0x100)
            self.assertEqual(msg, WM_USER)
            self.assertIn(wparam, allowed)
            self.assertEqual(flags, IPC_SEND_FLAGS)

    def test_not_running_and_db_not_loaded(self):
        self.assertFalse(EverythingClient(FakeApi(window=0)).is_available())
        self.assertIsNone(EverythingClient(FakeApi(window=0)).version())
        self.assertFalse(EverythingClient(FakeApi(db_loaded=False)).is_available())

    def test_search_flow_only_sends_query_message_and_destroys_window(self):
        api = FakeApi()
        client = EverythingClient(api, timeout_ms=300)
        hits = client.search("oml 文件", max_results=7, timeout_ms=300)
        self.assertEqual(
            hits,
            [
                FileHit(r"D:\work\oml.txt", "oml.txt", r"D:\work", False),
                FileHit(r"D:\work\oml", "oml", r"D:\work", True),
            ],
        )
        # 发送时不会立即回调；回复在 pump 阶段才送达并解析。
        self.assertEqual(api.events, ["send", "pump", "callback"])
        self.assertEqual(api.pump_calls, [300])
        self.assertEqual(len(api.copy_calls), 1)
        call = api.copy_calls[0]
        self.assertEqual(call["hwnd"], 0x100)
        self.assertEqual(call["msg"], WM_COPYDATA)
        self.assertEqual(call["dw_data"], EVERYTHING_IPC_COPYDATAQUERYW)
        self.assertEqual(call["wparam"], 0x2001)
        self.assertEqual(call["timeout"], 300)
        self.assertEqual(call["flags"], IPC_SEND_FLAGS)
        cookie = struct.unpack_from("<I", call["data"], 4)[0]
        self.assertNotEqual(cookie, 0x4F4D4C31)
        self.assertEqual(
            struct.unpack_from("<5I", call["data"], 0),
            (0x2001, cookie, 0, 0, 7),
        )
        self.assertEqual(
            call["data"][20:], "oml 文件".encode("utf-16-le") + b"\x00\x00"
        )
        self.assertEqual(api.destroyed, [0x2001])
        self.assertEqual(api.created, 1)

    def test_search_uses_incrementing_cookie(self):
        api = FakeApi()
        client = EverythingClient(api, timeout_ms=300)
        client.search("first", timeout_ms=300)
        client.search("second", timeout_ms=300)
        cookies = [
            struct.unpack_from("<I", call["data"], 4)[0]
            for call in api.copy_calls
        ]
        self.assertEqual(len(cookies), 2)
        self.assertNotEqual(cookies[0], cookies[1])
        for cookie in cookies:
            self.assertNotEqual(cookie, 0)
            self.assertNotEqual(cookie, 0x4F4D4C31)

    def test_search_receives_delayed_reply_and_empty_result(self):
        api = FakeApi(reply_items=[])
        client = EverythingClient(api, timeout_ms=300)
        self.assertEqual(client.search("missing", timeout_ms=300), [])
        self.assertEqual(api.events, ["send", "pump", "callback"])
        self.assertEqual(len(api.copy_calls), 1)
        self.assertEqual(api.destroyed, [0x2001])

    def test_search_ignores_mismatched_cookie_reply(self):
        api = FakeApi(
            reply_items=[(0, "fresh.txt", r"D:\work")],
            stale_reply_items=[(0, "stale.txt", r"D:\work")],
        )
        client = EverythingClient(api, timeout_ms=300)
        hits = client.search("fresh", timeout_ms=300)
        self.assertEqual(
            hits,
            [FileHit(r"D:\work\fresh.txt", "fresh.txt", r"D:\work", False)],
        )
        self.assertEqual(
            api.events, ["send", "pump", "callback", "callback"]
        )

    def test_search_only_mismatched_cookie_times_out(self):
        api = FakeApi(
            reply_items=[(0, "fresh.txt", r"D:\work")],
            stale_reply_items=[(0, "stale.txt", r"D:\work")],
            stale_only=True,
        )
        client = EverythingClient(api, timeout_ms=40)
        with self.assertRaises(EverythingError) as ctx:
            client.search("fresh", timeout_ms=40)
        self.assertIn("超时或未返回结果", str(ctx.exception))
        self.assertEqual(api.pump_calls, [40])
        self.assertEqual(api.destroyed, [0x2001])

    def test_search_errors_and_timeout(self):
        with self.assertRaises(EverythingError):
            EverythingClient(FakeApi(window=0)).search("x")
        api = FakeApi(reply_ok=False)
        with self.assertRaises(EverythingError) as send_ctx:
            EverythingClient(api).search("x", timeout_ms=60)
        self.assertIn("发送失败", str(send_ctx.exception))
        self.assertEqual(api.pump_calls, [])
        self.assertEqual(api.destroyed, [0x2001])
        timeout_api = FakeApi(reply_timeout=True)
        with self.assertRaises(EverythingError) as timeout_ctx:
            EverythingClient(timeout_api).search("x", timeout_ms=70)
        self.assertIn("超时或未返回结果", str(timeout_ctx.exception))
        self.assertNotEqual(str(send_ctx.exception), str(timeout_ctx.exception))
        self.assertEqual(timeout_api.pump_calls, [70])
        self.assertEqual(timeout_api.destroyed, [0x2001])
        with self.assertRaises(EverythingError):
            EverythingClient(FakeApi(callback_exception=b"bad")).search("x")

    def test_search_raises_when_everything_returns_false(self):
        api = FakeApi()
        api.send_copy_data = lambda *args: (True, 0)
        with self.assertRaises(EverythingError) as ctx:
            EverythingClient(api).search("x")
        self.assertIn("拒绝查询", str(ctx.exception))

    def test_status_text(self):
        self.assertEqual(format_status(False), "Everything：未运行")
        self.assertEqual(format_status(True), "Everything：已连接")
        self.assertEqual(format_status(True, "1.4.1.1032"), "Everything：已连接（1.4.1.1032）")


if __name__ == "__main__":
    unittest.main()
