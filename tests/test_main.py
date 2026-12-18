"""单实例保护测试：持住同名互斥量后 `python -m oml run` 应以退出码 3 快速退出。"""

from __future__ import annotations

import ctypes
from ctypes import wintypes
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest import mock
import uuid

PROJECT_DIR = Path(__file__).resolve().parent.parent
MUTEX_NAME = r"Local\oh-my-listary"


class SingleInstanceTests(unittest.TestCase):
    def _hold_mutex(self):
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.LPCWSTR]
        kernel32.CreateMutexW.restype = wintypes.HANDLE
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel32.CloseHandle.restype = wintypes.BOOL
        handle = kernel32.CreateMutexW(None, False, MUTEX_NAME)
        self.assertTrue(handle, f"CreateMutexW failed, GetLastError={ctypes.get_last_error()}")
        return kernel32, handle

    def test_second_instance_exits_with_code_3(self):
        kernel32, handle = self._hold_mutex()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                env = os.environ.copy()
                env["OML_DATA_DIR"] = tmp
                proc = subprocess.Popen(
                    [sys.executable, "-m", "oml", "run"],
                    cwd=str(PROJECT_DIR),
                    env=env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                )
                try:
                    try:
                        out, err = proc.communicate(timeout=10)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        out, err = proc.communicate(timeout=10)
                        self.fail(f"second instance did not exit in time; stdout={out!r} stderr={err!r}")
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=10)
                self.assertEqual(proc.returncode, 3, f"stdout={out!r} stderr={err!r}")
                self.assertIn("oh-my-listary 已在运行", err)
                # 第二个实例不应写出配置模板
                self.assertFalse((Path(tmp) / "config.json").exists())
        finally:
            if handle:
                kernel32.CloseHandle(handle)

    def test_lock_acquirable_when_not_held(self):
        # 在本进程内先获取一次成功；再次获取同名互斥量应返回 False
        from oml import win32api as w

        self.assertTrue(w.acquire_single_instance_lock(r"Local\oh-my-listary-unittest-probe"))
        self.assertFalse(w.acquire_single_instance_lock(r"Local\oh-my-listary-unittest-probe"))
        self.assertIsNotNone(w._single_instance_mutex)


class _FakePalette:
    def __init__(self):
        self.events = queue.Queue()
        self.registered: dict[str, object] = {}
        self.root = None
        self.applied: list[dict] = []
        self.index_activity_callback = None

    def register(self, name, callback):
        self.registered[name] = callback

    def apply_settings(self, settings):
        self.applied.append(settings)

    def set_index_activity_callback(self, callback):
        self.index_activity_callback = callback


class _FakeService:
    def __init__(self, *, scanning=False, active=True, entries=123456, errors=0):
        self.status_value = SimpleNamespace(
            scanning=scanning,
            active=active,
            entries=entries,
            errors=errors,
            dirs=0,
            files=entries,
            watching=active,
            last_scan_iso=None,
        )
        self.rebuild_calls = 0
        self.activate_calls = 0
        self.deactivate_calls = 0
        self.reconfigure_calls: list[dict] = []
        self.shutdown_calls = 0
        self.start_calls = 0

    def start(self):
        self.start_calls += 1

    def status(self):
        return self.status_value

    def rebuild(self):
        self.rebuild_calls += 1

    def activate(self):
        self.activate_calls += 1

    def deactivate(self):
        self.deactivate_calls += 1

    def reconfigure(self, builtin):
        self.reconfigure_calls.append(builtin)

    def shutdown(self):
        self.shutdown_calls += 1


def _settings(mode="auto", *, roots=None, hotkey="ctrl+g"):
    builtin = {
        "roots": list(roots or []),
        "exclude_names": ["node_modules"],
        "exclude_paths": [],
    }
    return {
        "hotkey": hotkey,
        "double_ctrl": False,
        "double_ctrl_ms": 350,
        "file_search": {"mode": mode, "max_results": 8, "builtin": builtin},
    }


class AppControllerWiringTests(unittest.TestCase):
    def _controller(self, service=None, settings=None):
        from oml.main import AppController

        self.palette = _FakePalette()
        self.service = service or _FakeService()
        controller = AppController(
            settings or _settings(),
            self.palette,
            index_service=self.service,
            report_error=lambda text: None,
        )
        return controller

    def test_tray_tip_text_states(self):
        from oml.main import tray_tip_text

        self.assertEqual(
            tray_tip_text(True, SimpleNamespace(scanning=True, active=True, entries=9)),
            "oh-my-listary（已暂停）",
        )
        self.assertEqual(tray_tip_text(False, None), "oh-my-listary")
        self.assertEqual(
            tray_tip_text(False, SimpleNamespace(scanning=False, active=False, entries=99)),
            "oh-my-listary",
        )
        self.assertEqual(
            tray_tip_text(
                False, SimpleNamespace(scanning=True, active=True, entries=123456)
            ),
            "oh-my-listary\n文件索引：扫描中 123,456 项",
        )
        self.assertEqual(
            tray_tip_text(
                False, SimpleNamespace(scanning=False, active=True, entries=123456)
            ),
            "oh-my-listary\n文件索引：123,456 项",
        )

    def test_rebuild_index_action_is_registered_and_calls_service(self):
        controller = self._controller()
        self.assertEqual(
            self.palette.registered.get("rebuild_index").__self__, controller
        )
        self.assertEqual(
            self.palette.registered.get("rebuild_index").__func__,
            controller.rebuild_index.__func__,
        )
        controller.rebuild_index()
        self.assertEqual(self.service.rebuild_calls, 1)

    def test_rebuild_index_error_reported(self):
        service = _FakeService()
        reported: list[str] = []
        from oml.main import AppController

        controller = AppController(
            _settings(),
            _FakePalette(),
            index_service=service,
            report_error=reported.append,
        )

        def failing():
            raise RuntimeError("索引损坏")

        service.rebuild = failing
        controller.rebuild_index()
        self.assertEqual(len(reported), 1)
        self.assertIn("重建文件索引失败", reported[0])
        self.assertIn("索引损坏", reported[0])

    def test_shutdown_closes_index_service_once(self):
        controller = self._controller()
        controller.shutdown()
        controller.shutdown()
        self.assertEqual(self.service.shutdown_calls, 1)

    def test_tray_menu_hides_rebuild_only_in_everything_mode(self):
        from oml import win32api as w

        for mode, expected in (("everything", False), ("auto", True), ("builtin", True)):
            with self.subTest(mode=mode):
                controller = self._controller(settings=_settings(mode))
                captured: list = []

                def fake_menu(hwnd, items):
                    captured.extend(items)
                    return None

                with mock.patch.object(w, "show_tray_menu", side_effect=fake_menu), mock.patch(
                    "oml.autostart.get_autostart", return_value=None
                ):
                    controller._show_tray_menu()
                labels = [item[1] for item in captured if item is not None]
                self.assertEqual("重建文件索引" in labels, expected)
                if expected:
                    action = next(
                        item[0] for item in captured if item and item[1] == "重建文件索引"
                    )
                    self.assertEqual(w.MENU_ACTIONS.get(action), "rebuild_index")

    def test_apply_file_search_changes_mode_and_builtin(self):
        controller = self._controller()
        service = self.service
        old = _settings("auto")
        new = _settings("builtin", roots=["D:\\Data"])
        controller._apply_file_search_changes(old, new)
        self.assertEqual(service.activate_calls, 1)
        self.assertEqual(len(service.reconfigure_calls), 1)
        self.assertEqual(service.reconfigure_calls[0]["roots"], ["D:\\Data"])

        controller._apply_file_search_changes(_settings("builtin"), _settings("everything"))
        self.assertEqual(service.deactivate_calls, 1)

        with mock.patch.object(controller, "_everything_available", return_value=False):
            controller._apply_file_search_changes(_settings("everything"), _settings("auto"))
        self.assertEqual(service.activate_calls, 2)

        with mock.patch.object(controller, "_everything_available", return_value=True):
            controller._apply_file_search_changes(_settings("auto"), _settings("auto", roots=["C:\\X"]))
        self.assertEqual(len(service.reconfigure_calls), 2)
        self.assertEqual(service.reconfigure_calls[1]["roots"], ["C:\\X"])

    def test_save_settings_applies_file_search_changes(self):
        from oml import main as main_module

        controller = self._controller(settings=_settings("auto"))
        controller.settings = _settings("auto")
        new_settings = _settings("builtin", roots=["D:\\Data"], hotkey="ctrl+k")
        with mock.patch.object(main_module.config, "write_config_atomic") as write, mock.patch.object(
            controller, "_start_hotkey", return_value=None
        ):
            error = controller.save_settings(new_settings)
        self.assertIsNone(error)
        write.assert_called_once()
        self.assertEqual(self.service.activate_calls, 1)
        self.assertEqual(len(self.service.reconfigure_calls), 1)
        self.assertEqual(self.palette.applied, [new_settings])

    def test_palette_activity_callback_is_wired(self):
        controller = self._controller()
        callback = self.palette.index_activity_callback
        self.assertIsNotNone(callback)
        self.assertIs(callback.__self__, controller)
        self.assertIs(
            callback.__func__, controller._on_palette_index_activity.__func__
        )

    def test_palette_index_activity_refreshes_only_on_scanning_flip(self):
        service = _FakeService(scanning=False)
        controller = self._controller(service=service)
        calls: list[int] = []
        with mock.patch.object(
            controller, "_refresh_tip", side_effect=lambda: calls.append(1)
        ):
            builtin = SimpleNamespace(backend="builtin", partial=False)
            controller._on_palette_index_activity(builtin)
            self.assertEqual(calls, [])

            service.status_value.scanning = True
            controller._on_palette_index_activity(builtin)
            self.assertEqual(len(calls), 1)
            controller._on_palette_index_activity(builtin)
            self.assertEqual(len(calls), 1)

            service.status_value.scanning = False
            controller._on_palette_index_activity(builtin)
            self.assertEqual(len(calls), 2)

            service.status_value.scanning = True
            controller._on_palette_index_activity(
                SimpleNamespace(backend="everything", partial=False)
            )
            self.assertEqual(len(calls), 2)


class PaletteIndexActivityTests(unittest.TestCase):
    def _palette(self, callback):
        from oml.filesearch import FileResultTracker
        from oml.ui import Palette

        palette = object.__new__(Palette)
        palette._tracker = FileResultTracker()
        palette._searching = True
        palette._on_index_activity = callback
        palette._compose_calls = 0

        def compose():
            palette._compose_calls += 1

        palette._compose_and_render = compose
        palette._tracker.next_query()
        return palette

    def test_builtin_result_invokes_callback(self):
        from oml.filesearch import FileSearchResult

        calls: list = []
        palette = self._palette(calls.append)
        result = FileSearchResult(
            seq=palette._tracker.seq, status="ok", backend="builtin", partial=True
        )
        palette._handle_file_result(result)
        self.assertEqual(calls, [result])
        self.assertEqual(palette._compose_calls, 1)
        self.assertFalse(palette._searching)

    def test_non_builtin_and_stale_results_do_not_invoke_callback(self):
        from oml.filesearch import FileSearchResult

        calls: list = []
        palette = self._palette(calls.append)
        palette._handle_file_result(
            FileSearchResult(
                seq=palette._tracker.seq, status="ok", backend="everything"
            )
        )
        palette._handle_file_result(
            FileSearchResult(
                seq=palette._tracker.seq + 1, status="ok", backend="builtin"
            )
        )
        self.assertEqual(calls, [])
        self.assertEqual(palette._compose_calls, 1)

    def test_default_none_callback_keeps_behavior(self):
        from oml.filesearch import FileSearchResult

        palette = self._palette(None)
        palette._handle_file_result(
            FileSearchResult(
                seq=palette._tracker.seq, status="ok", backend="builtin"
            )
        )
        self.assertEqual(palette._compose_calls, 1)

    def test_set_index_activity_callback(self):
        from oml.ui import Palette

        palette = object.__new__(Palette)
        palette._on_index_activity = None
        calls: list = []
        palette.set_index_activity_callback(calls.append)
        marker = object()
        palette._on_index_activity(marker)
        self.assertEqual(calls, [marker])


class _NotifyPalette(_FakePalette):
    def __init__(self):
        super().__init__()
        self.notified: list[object] = []

    def notify(self, callback=None):
        if callable(callback):
            self.notified.append(callback)
        else:
            self.events.put("toggle")


class _FakeHotkey:
    def __init__(self, started_events=None):
        self.started = False
        self.error = None
        self._started_events = started_events

    def start(self):
        self.started = True
        if self._started_events is not None:
            self._started_events.append("hotkey_start")

    def wait_ready(self, timeout):
        return True

    def stop(self):
        pass


class StartupOrderAndProbeTests(unittest.TestCase):
    def test_start_registers_hotkey_before_blocking_everything_probe(self):
        from oml import main as main_module
        from oml import win32api as w

        probe_entered = threading.Event()
        release = threading.Event()

        class BlockingEverythingClient:
            def __init__(self, *args, **kwargs):
                pass

            def is_available(self):
                probe_entered.set()
                release.wait(5)
                return False

        palette = _NotifyPalette()
        service = _FakeService()
        fake_hotkey = _FakeHotkey()
        reported: list[str] = []
        controller = main_module.AppController(
            _settings("auto"),
            palette,
            index_service=service,
            hotkey_factory=lambda settings: fake_hotkey,
            tray_icon_factory=lambda: 1,
            report_error=reported.append,
        )
        result: dict[str, object] = {}
        with mock.patch.object(
            w, "register_window_message", return_value=123
        ), mock.patch.object(w, "create_control_window", return_value=456), mock.patch.object(
            w, "tray_add", return_value=True
        ), mock.patch.object(
            w, "tray_update_tip"
        ), mock.patch.object(
            main_module, "EverythingClient", BlockingEverythingClient
        ):
            def run_start():
                result["error"] = controller.start()

            start_thread = threading.Thread(target=run_start, daemon=True)
            start_thread.start()
            start_thread.join(1.0)
            blocked = start_thread.is_alive()
            try:
                self.assertFalse(blocked, "start() 被 Everything 探测阻塞")
            finally:
                release.set()
            if blocked:
                start_thread.join(2.0)
            self.assertIsNone(result.get("error"))
            self.assertTrue(fake_hotkey.started)
            self.assertTrue(probe_entered.wait(1.0))
            self.assertEqual(service.start_calls, 1)
            self.assertEqual(service.activate_calls, 0, "探测线程尚未返回前不应激活")

            deadline = time.monotonic() + 2.0
            while not palette.notified and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertEqual(len(palette.notified), 1)
            self.assertTrue(callable(palette.notified[0]))
            palette.notified.pop(0)()
        self.assertEqual(service.activate_calls, 1)
        self.assertEqual(reported, [])

    def test_probe_error_is_reported_through_ui_callback(self):
        from oml import main as main_module
        from oml import win32api as w

        class FailingEverythingClient:
            def __init__(self, *args, **kwargs):
                pass

            def is_available(self):
                raise RuntimeError("探测爆了")

        palette = _NotifyPalette()
        reported: list[str] = []
        controller = main_module.AppController(
            _settings("auto"),
            palette,
            index_service=_FakeService(),
            tray_icon_factory=lambda: 1,
            report_error=reported.append,
        )
        controller.hwnd = 456
        controller.tray_added = True
        with mock.patch.object(
            main_module, "EverythingClient", FailingEverythingClient
        ), mock.patch.object(w, "tray_update_tip"):
            controller._start_index_service()
            self.assertIsNotNone(controller._probe_thread)
            controller._probe_thread.join(2.0)
            self.assertFalse(controller._probe_thread.is_alive())
            self.assertEqual(len(palette.notified), 1)
            palette.notified.pop(0)()
        self.assertEqual(len(reported), 1)
        self.assertIn("启用文件索引失败", reported[0])
        self.assertIn("探测爆了", reported[0])


class TrayRetryTests(unittest.TestCase):
    def _controller(self, reported):
        from oml.main import AppController

        palette = _FakePalette()

        class Root:
            def __init__(self):
                self.after_calls: list[tuple[int, object]] = []

            def after(self, delay, callback):
                self.after_calls.append((delay, callback))
                return len(self.after_calls)

            def after_cancel(self, after_id):
                pass

        palette.root = Root()
        controller = AppController(
            _settings("auto"),
            palette,
            index_service=_FakeService(),
            tray_icon_factory=lambda: 1,
            report_error=reported.append,
        )
        controller.hwnd = 123
        return controller, palette

    def test_tray_add_failure_retries_with_backoff_then_warns_once(self):
        from oml import win32api as w

        reported: list[str] = []
        controller, palette = self._controller(reported)
        with mock.patch.object(w, "tray_add", return_value=False):
            controller._start_tray()
            self.assertEqual([c[0] for c in palette.root.after_calls], [1000])
            for index, expected_delay in enumerate((1000, 2000, 4000)):
                self.assertEqual(palette.root.after_calls[index][0], expected_delay)
                palette.root.after_calls[index][1]()
        self.assertEqual([c[0] for c in palette.root.after_calls], [1000, 2000, 4000])
        self.assertEqual(len(reported), 1)
        self.assertIn("托盘图标添加失败", reported[0])
        self.assertIn("python -m oml quit", reported[0])

    def test_tray_add_retry_success_stops_retrying(self):
        from oml import win32api as w

        reported: list[str] = []
        controller, palette = self._controller(reported)
        with mock.patch.object(w, "tray_add", side_effect=[False, True]):
            controller._start_tray()
            self.assertEqual(len(palette.root.after_calls), 1)
            palette.root.after_calls[0][1]()
        self.assertTrue(controller.tray_added)
        self.assertEqual(len(palette.root.after_calls), 1)
        self.assertEqual(reported, [])

    def test_toggle_autostart_get_failure_is_reported(self):
        from oml.main import AppController

        reported: list[str] = []
        controller = AppController(
            _settings("auto"),
            _FakePalette(),
            index_service=_FakeService(),
            report_error=reported.append,
        )
        with mock.patch(
            "oml.main.autostart.get_autostart", side_effect=OSError("拒绝访问")
        ):
            controller.toggle_autostart()
        self.assertEqual(len(reported), 1)
        self.assertIn("更新开机自启失败", reported[0])


class SingleInstanceAliveTests(unittest.TestCase):
    def test_single_instance_alive_uses_unique_mutex_lifetime(self):
        from oml import win32api as w

        name = rf"Local\oml-unittest-{uuid.uuid4().hex}"
        kernel32 = w.kernel32
        handle = kernel32.CreateMutexW(None, False, name)
        self.assertTrue(handle)
        try:
            self.assertTrue(w.single_instance_alive(name))
        finally:
            kernel32.CloseHandle(handle)
        self.assertFalse(w.single_instance_alive(name))

    def test_cmd_restart_waits_for_mutex_release(self):
        from oml import main as main_module
        from oml import win32api as w

        with mock.patch.object(
            w, "find_control_window", side_effect=[100, 0, 0, 0]
        ), mock.patch.object(
            w, "post_control_action", return_value=True
        ) as post, mock.patch.object(
            w, "single_instance_alive", side_effect=[True, True, False]
        ) as alive, mock.patch.object(
            main_module.launcher, "launch_detached", return_value=0
        ) as launch, mock.patch.object(main_module.time, "sleep"):
            rc = main_module._cmd_restart(SimpleNamespace())
        self.assertEqual(rc, 0)
        post.assert_called_once_with(w.ACTION_EXIT)
        self.assertEqual(alive.call_count, 3)
        launch.assert_called_once()


class CmdRunStartupFailureTests(unittest.TestCase):
    def test_startup_exception_shows_message_box_cleans_up_and_returns_nonzero(self):
        from oml import main as main_module
        from oml import win32api as w

        class Root:
            def __init__(self):
                self.destroyed = False

            def destroy(self):
                self.destroyed = True

        created = {}

        class FakePalette:
            def __init__(self, settings):
                self.settings = settings
                self.root = Root()
                created["palette"] = self

        class FakeController:
            def __init__(self, settings, palette):
                self.settings = settings
                self.palette = palette
                self.shutdown_calls = 0
                created["controller"] = self

            def start(self):
                raise RuntimeError("启动炸了")

            def shutdown(self):
                self.shutdown_calls += 1

        with mock.patch.object(
            w, "acquire_single_instance_lock", return_value=True
        ), mock.patch.object(w, "enable_dpi_awareness"), mock.patch.object(
            main_module.config, "load_config", return_value=dict(main_module.config.DEFAULTS)
        ), mock.patch.object(
            main_module, "Palette", FakePalette
        ), mock.patch.object(
            main_module, "AppController", FakeController
        ), mock.patch.object(
            w, "message_box"
        ) as box:
            rc = main_module._cmd_run(SimpleNamespace())
        self.assertEqual(rc, 1)
        box.assert_called_once()
        text = box.call_args.args[0]
        self.assertIn("RuntimeError: 启动炸了", text)
        self.assertEqual(box.call_args.kwargs.get("title"), "oh-my-listary 启动失败")
        self.assertTrue(created["palette"].root.destroyed)
        self.assertEqual(created["controller"].shutdown_calls, 1)

    def test_second_instance_still_returns_3_without_popup(self):
        from oml import main as main_module
        from oml import win32api as w

        with mock.patch.object(
            w, "acquire_single_instance_lock", return_value=False
        ), mock.patch.object(w, "post_control_action") as post, mock.patch.object(
            w, "message_box"
        ) as box:
            rc = main_module._cmd_run(SimpleNamespace())
        self.assertEqual(rc, 3)
        post.assert_called_once_with(w.ACTION_TOGGLE)
        box.assert_not_called()


if __name__ == "__main__":
    unittest.main()
