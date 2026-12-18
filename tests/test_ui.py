"""Palette 事件泵、坐标适配和文件错误提示测试。"""

from __future__ import annotations

import queue
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import oml.ui as ui
from oml.everything import FileHit
from oml.ui import Palette


class _FakeRoot:
    def __init__(self):
        self.after_calls: list[tuple[int, object]] = []
        self.geometry_value = ""

    def after(self, delay, callback):
        self.after_calls.append((delay, callback))
        return f"after-{len(self.after_calls)}"

    def geometry(self, value):
        self.geometry_value = value


class _FakeWidget:
    def __init__(self):
        self.configure_calls: list[dict] = []
        self.pack_calls: list[dict] = []

    def configure(self, **kwargs):
        self.configure_calls.append(kwargs)

    def pack_configure(self, **kwargs):
        self.pack_calls.append(kwargs)


class PumpTests(unittest.TestCase):
    def _palette(self, on_error=None):
        palette = object.__new__(Palette)
        palette.events = queue.Queue()
        palette.handlers = {}
        palette._closing = False
        palette._on_error = on_error
        palette.root = _FakeRoot()
        palette.visible = False
        palette.shown = []
        palette.hidden = []
        palette.show = lambda: (palette.shown.append(True), setattr(palette, "visible", True))
        palette.hide = lambda: (palette.hidden.append(True), setattr(palette, "visible", False))
        return palette

    def test_exception_in_one_event_does_not_stop_later_events_or_rescheduling(self):
        errors = []
        palette = self._palette(errors.append)
        order = []
        palette.handlers["exit"] = lambda: order.append("exit")

        def boom():
            order.append("boom")
            raise RuntimeError("处理器异常")

        palette.events.put(boom)
        palette.events.put("toggle")
        palette.events.put("exit")
        palette.pump()

        self.assertEqual(order, ["boom", "exit"])
        self.assertEqual(palette.shown, [True])
        self.assertEqual(palette.hidden, [])
        self.assertTrue(palette.visible)
        self.assertEqual(len(errors), 1)
        self.assertIsInstance(errors[0], RuntimeError)
        self.assertEqual(len(palette.root.after_calls), 1)
        delay, callback = palette.root.after_calls[0]
        self.assertEqual(delay, 40)
        self.assertEqual(callback, palette.pump)
        self.assertTrue(palette.events.empty())

    def test_closing_during_pump_does_not_reschedule(self):
        palette = self._palette()

        def close():
            palette._closing = True

        palette.events.put(close)
        palette.pump()
        self.assertEqual(palette.root.after_calls, [])


class MetricsTests(unittest.TestCase):
    def _palette(self, width, height=420):
        palette = object.__new__(Palette)
        palette.settings = {"width": width, "font_size": 14, "topmost": True}
        palette.entry = _FakeWidget()
        palette.listbox = _FakeWidget()
        palette.status = _FakeWidget()
        palette.frame = _FakeWidget()
        palette.list_frame = _FakeWidget()
        palette.root = _FakeRoot()
        palette._font = lambda size: ("fake", size)
        return palette

    def test_small_high_dpi_work_area_clamps_panel_size(self):
        palette = self._palette(720)
        with mock.patch.object(
            ui.w, "monitor_at_point", return_value=(0, 0, 400, 300, 192)
        ):
            palette._apply_metrics((10, 10))
        self.assertEqual(palette.root.geometry_value, "400x300+0+0")

    def test_work_area_at_offset_clamps_and_positions_within_work_area(self):
        palette = self._palette(900)
        with mock.patch.object(
            ui.w, "monitor_at_point", return_value=(100, 50, 500, 350, 192)
        ):
            palette._apply_metrics((200, 100))
        # 缩放后 1800 宽、840 高，被 400x300 工作区夹住；x 居中为 0，y 为 0。
        self.assertEqual(palette.root.geometry_value, "400x300+100+50")

    def test_normal_work_area_keeps_scaled_panel_size(self):
        palette = self._palette(720)
        with mock.patch.object(
            ui.w, "monitor_at_point", return_value=(0, 0, 3840, 2160, 192)
        ):
            palette._apply_metrics((10, 10))
        # 1440x840，在 3840x2160 内居中，y 取 max(sp(40)=80, 2160*0.18=388)。
        self.assertEqual(palette.root.geometry_value, "1440x840+1200+388")


class FileErrorFeedbackTests(unittest.TestCase):
    def _palette(self):
        palette = object.__new__(Palette)
        palette._last_error_box_at = float("-inf")
        palette.statuses: list[str] = []
        palette.hidden: list[bool] = []
        palette._set_status = palette.statuses.append
        palette.hide = lambda: palette.hidden.append(True)
        return palette

    def test_notify_file_error_throttles_message_box(self):
        palette = self._palette()
        with mock.patch.object(ui.w, "message_box") as box, mock.patch.object(
            ui.time, "monotonic", side_effect=[100.0, 100.5, 105.0]
        ):
            palette._notify_file_error("失败一")
            palette._notify_file_error("失败二")
            palette._notify_file_error("失败三")
        self.assertEqual(box.call_count, 2)
        self.assertEqual(box.call_args_list[0].args[0], "失败一")
        self.assertEqual(box.call_args_list[1].args[0], "失败三")
        self.assertEqual(palette.statuses, ["失败一", "失败二", "失败三"])

    def test_locate_file_failure_shows_message_box(self):
        palette = self._palette()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "a.txt"
            path.write_text("x", encoding="utf-8")
            hit = FileHit(str(path), path.name, tmp, False)
            with mock.patch.object(
                ui.w, "reveal_in_explorer", return_value=False
            ), mock.patch.object(ui.w, "message_box") as box:
                palette.locate_file(hit)
        self.assertEqual(palette.hidden, [True])
        self.assertEqual(box.call_count, 1)
        self.assertIn("无法定位文件", box.call_args.args[0])
        self.assertEqual(len(palette.statuses), 1)

    def test_open_missing_file_shows_message_box(self):
        palette = self._palette()
        missing = FileHit(r"D:\no-such-dir\missing.txt", "missing.txt", r"D:\no-such-dir", False)
        with mock.patch.object(ui.w, "message_box") as box:
            palette.open_file(missing)
        self.assertEqual(box.call_count, 1)
        self.assertIn("文件不存在", box.call_args.args[0])
        self.assertEqual(palette.hidden, [])


class EnsureForegroundTests(unittest.TestCase):
    """面板显示后显式切前台：切不过去时按 70ms、180ms 各重试一次，之后放弃。"""

    def _palette(self, activate_results, visible=True):
        palette = object.__new__(Palette)
        palette.root = _FakeRoot()
        palette.root.winfo_id = lambda: 111
        palette.visible = visible
        palette._focus_attempt = 0
        palette._on_error = None
        self.results = list(activate_results)
        self.activated = []
        patches = [
            mock.patch.object(ui.w, "top_level_hwnd", lambda hwnd: hwnd + 1000),
            mock.patch.object(ui.w, "activate_window", side_effect=self._activate),
        ]
        for patcher in patches:
            patcher.start()
            self.addCleanup(patcher.stop)
        return palette

    def _activate(self, hwnd):
        self.activated.append(hwnd)
        return self.results.pop(0)

    def _run_scheduled(self, palette):
        delay, callback = palette.root.after_calls[-1]
        callback()
        return delay

    def test_first_try_success_schedules_no_retry(self):
        palette = self._palette([True])
        palette._ensure_foreground()
        self.assertEqual(self.activated, [1111])
        self.assertEqual(palette.root.after_calls, [])

    def test_failure_retries_twice_then_gives_up(self):
        palette = self._palette([False, False, False, True])
        palette._ensure_foreground()
        self.assertEqual([delay for delay, _ in palette.root.after_calls], [70])
        self.assertEqual(self._run_scheduled(palette), 70)
        self.assertEqual([delay for delay, _ in palette.root.after_calls], [70, 180])
        self.assertEqual(self._run_scheduled(palette), 180)
        self.assertEqual(len(palette.root.after_calls), 2)
        self.assertEqual(len(self.activated), 3)

    def test_success_on_retry_stops_retrying(self):
        palette = self._palette([False, True, True])
        palette._ensure_foreground()
        self._run_scheduled(palette)
        self.assertEqual(len(palette.root.after_calls), 1)
        self.assertEqual(len(self.activated), 2)

    def test_hidden_palette_does_not_activate(self):
        palette = self._palette([True], visible=False)
        palette._ensure_foreground()
        self.assertEqual(self.activated, [])

    def test_activation_error_is_reported_without_retry(self):
        errors = []
        palette = self._palette([])
        palette._on_error = errors.append
        with mock.patch.object(ui.w, "activate_window", side_effect=OSError("切换前台失败")):
            palette._ensure_foreground()
        self.assertEqual(len(errors), 1)
        self.assertEqual(palette.root.after_calls, [])


if __name__ == "__main__":
    unittest.main()
