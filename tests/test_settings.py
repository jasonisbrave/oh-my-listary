"""设置表单校验、配置原子写与设置保存回滚测试。"""

from __future__ import annotations

import json
from pathlib import Path
import queue
import tempfile
import unittest
from unittest import mock

from oml import config
from oml.settings_form import merge_settings, validate_settings_input
from oml.settings_ui import FILE_SEARCH_MODE_CHOICES, SettingsDialog


def _raw(**overrides) -> dict:
    raw = {
        "hotkey": "ctrl+g",
        "double_ctrl": True,
        "double_ctrl_ms": "350",
        "width": "720",
        "font_size": "14",
        "max_results": "12",
        "show_process": True,
        "topmost": True,
    }
    raw.update(overrides)
    return raw


class SettingsFormTests(unittest.TestCase):
    def test_valid_input_maps_to_patch(self):
        patch, errors = validate_settings_input(_raw(hotkey="  ctrl+k  ", width="800"))
        self.assertEqual(errors, {})
        self.assertEqual(
            patch,
            {
                "hotkey": "ctrl+k",
                "double_ctrl": True,
                "double_ctrl_ms": 350,
                "width": 800,
                "font_size": 14,
                "max_results": 12,
                "show_process": True,
                "topmost": True,
            },
        )

    def test_invalid_hotkey_is_rejected(self):
        for bad in ("", "ctrl+", "space", "ctrl+a+b"):
            patch, errors = validate_settings_input(_raw(hotkey=bad))
            self.assertIsNone(patch, bad)
            self.assertIn("hotkey", errors, bad)

    def test_ranges_and_integer_errors(self):
        cases = {
            "double_ctrl_ms": ("99", "1001", "abc"),
            "width": ("399", "1601", "x"),
            "font_size": ("7", "33", ""),
            "max_results": ("2", "51", "3.5"),
        }
        for field, bad_values in cases.items():
            for bad in bad_values:
                patch, errors = validate_settings_input(_raw(**{field: bad}))
                self.assertIsNone(patch, f"{field}={bad!r}")
                self.assertIn(field, errors, f"{field}={bad!r}")
            for good in (str(cases[field][0] and {"double_ctrl_ms": "100", "width": "400", "font_size": "8", "max_results": "3"}[field]),
                         str({"double_ctrl_ms": "1000", "width": "1600", "font_size": "32", "max_results": "50"}[field])):
                patch, errors = validate_settings_input(_raw(**{field: good}))
                self.assertEqual(errors, {}, f"{field}={good!r}")
                self.assertEqual(patch[field], int(good))

    def test_merge_does_not_mutate_and_keeps_other_keys(self):
        current = {"hotkey": "ctrl+g", "theme": "dark", "width": 720}
        merged = merge_settings(current, {"width": 900})
        self.assertEqual(merged, {"hotkey": "ctrl+g", "theme": "dark", "width": 900})
        self.assertEqual(current["width"], 720)


class ConfigAtomicWriteTests(unittest.TestCase):
    def test_preserves_other_keys_and_replaces_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "config.json"
            path.write_text(
                json.dumps({"hotkey": "ctrl+g", "width": 720, "custom_key": "keep-me"}),
                encoding="utf-8",
            )
            config.write_config_atomic({"hotkey": "ctrl+k", "width": 900, "unknown": 1}, path)
            data = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(data["hotkey"], "ctrl+k")
            self.assertEqual(data["width"], 900)
            self.assertEqual(data["custom_key"], "keep-me")
            self.assertNotIn("unknown", data)
            self.assertEqual([p.name for p in Path(tmp).iterdir()], ["config.json"])

    def test_failed_replace_leaves_original_and_cleans_temp(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "config.json"
            original = json.dumps({"hotkey": "ctrl+g", "width": 720})
            path.write_text(original, encoding="utf-8")
            with mock.patch.object(config.os, "replace", side_effect=OSError("boom")):
                with self.assertRaises(OSError):
                    config.write_config_atomic({"hotkey": "ctrl+k"}, path)
            self.assertEqual(path.read_text(encoding="utf-8"), original)
            self.assertEqual([p.name for p in Path(tmp).iterdir()], ["config.json"])


class FakePalette:
    def __init__(self):
        self.events = queue.Queue()
        self.handlers = {}
        self.applied = []
        self.quit_called = False
        self.root = None

    def register(self, name, handler):
        self.handlers[name] = handler

    def apply_settings(self, settings):
        self.applied.append(dict(settings))

    def notify(self):
        self.events.put("toggle")

    def quit(self):
        self.quit_called = True


class FakeHotkey:
    def __init__(self, settings, fail_specs, registry):
        self.settings = dict(settings)
        self.spec = settings["hotkey"]
        self.error = None
        self.started = False
        self.stopped = False
        if settings["hotkey"] in fail_specs:
            self.error = f"could not register hotkey {self.spec}"
        registry.append(self)

    def start(self):
        self.started = True

    def stop(self):
        self.stopped = True

    def join(self, timeout=None):
        return None

    def wait_ready(self, timeout=5.0):
        return True


class RollbackTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = Path(self.tmp.name) / "config.json"
        self.path.write_text(
            json.dumps(
                {
                    "hotkey": "ctrl+g",
                    "width": 720,
                    "font_size": 14,
                    "max_results": 12,
                    "double_ctrl": True,
                    "double_ctrl_ms": 350,
                    "show_process": True,
                    "topmost": True,
                    "custom_key": "keep-me",
                }
            ),
            encoding="utf-8",
        )
        with mock.patch.object(config, "CONFIG_PATH", self.path):
            self.settings = config.load_config()
        self.palette = FakePalette()
        self.registry: list[FakeHotkey] = []
        self.fail_specs: set[str] = set()
        self.reported: list[str] = []

    def tearDown(self):
        self.tmp.cleanup()

    def _make_controller(self):
        from oml.main import AppController

        return AppController(
            self.settings,
            self.palette,
            hotkey_factory=lambda s: FakeHotkey(s, self.fail_specs, self.registry),
            report_error=self.reported.append,
            config_path=self.path,
            tray_icon_factory=lambda: 123,
        )

    def test_start_creates_hotkey_and_registers_actions(self):
        controller = self._make_controller()
        # 不创建真实窗口：只验证热键与动作注册
        self.assertIsNone(controller._start_hotkey(controller.settings))
        self.assertEqual(len(self.registry), 1)
        self.assertTrue(self.registry[0].started)
        for name in ("toggle_autostart", "pause", "resume", "settings", "exit"):
            self.assertIn(name, self.palette.handlers)

    def test_save_success_writes_config_and_restarts_hotkey(self):
        controller = self._make_controller()
        self.assertIsNone(controller._start_hotkey(controller.settings))
        old_hotkey = self.registry[0]
        new = dict(self.settings, hotkey="ctrl+k", width=900, font_size=16)
        self.assertIsNone(controller.save_settings(new))
        self.assertEqual(controller.settings["hotkey"], "ctrl+k")
        self.assertEqual(controller.settings["width"], 900)
        self.assertTrue(old_hotkey.stopped)
        self.assertEqual(len(self.registry), 2)
        self.assertEqual(self.registry[1].spec, "ctrl+k")
        self.assertIs(controller.hotkey, self.registry[1])
        data = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertEqual(data["width"], 900)
        self.assertEqual(data["hotkey"], "ctrl+k")
        self.assertEqual(data["custom_key"], "keep-me")
        self.assertEqual(self.palette.applied[-1]["font_size"], 16)

    def test_save_hotkey_failure_rolls_back_config_and_restores_old_hotkey(self):
        controller = self._make_controller()
        self.assertIsNone(controller._start_hotkey(controller.settings))
        old_hotkey = self.registry[0]
        self.fail_specs.add("ctrl+k")
        new = dict(self.settings, hotkey="ctrl+k", width=900, topmost=False)
        error = controller.save_settings(new)
        self.assertIsNotNone(error)
        self.assertIn("ctrl+k", error)
        # 配置回滚：保留保存前值和其他键
        data = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertEqual(data["hotkey"], "ctrl+g")
        self.assertEqual(data["width"], 720)
        self.assertEqual(data["topmost"], True)
        self.assertEqual(data["custom_key"], "keep-me")
        # 外观回滚为旧值（先新后旧）
        self.assertEqual(self.palette.applied[-1]["width"], 720)
        self.assertEqual(self.palette.applied[-1]["topmost"], True)
        # 原热键被恢复：旧线程停止，新建 ctrl+g 热键并运行
        self.assertTrue(old_hotkey.stopped)
        self.assertEqual(controller.settings["hotkey"], "ctrl+g")
        self.assertIs(controller.hotkey, self.registry[-1])
        self.assertEqual(self.registry[-1].spec, "ctrl+g")
        self.assertFalse(self.registry[-1].stopped)

    def test_paused_save_skips_hotkey_restart(self):
        controller = self._make_controller()
        controller.paused = True
        new = dict(self.settings, hotkey="ctrl+k", width=800)
        self.assertIsNone(controller.save_settings(new))
        self.assertEqual(self.registry, [])
        self.assertEqual(controller.settings["hotkey"], "ctrl+k")
        data = json.loads(self.path.read_text(encoding="utf-8"))
        self.assertEqual(data["width"], 800)

    def test_resume_failure_reports_error_and_stays_paused(self):
        controller = self._make_controller()
        self.assertIsNone(controller._start_hotkey(controller.settings))
        controller.pause()
        self.assertTrue(controller.paused)
        self.assertTrue(self.registry[0].stopped)
        self.fail_specs.add("ctrl+g")
        controller.resume()
        self.assertTrue(controller.paused)
        self.assertTrue(self.reported)
        self.assertIn("ctrl+g", self.reported[-1])
        self.assertIsNone(controller.hotkey)


class FileSearchSettingsTests(unittest.TestCase):
    def test_absent_keys_keep_patch_shape(self):
        patch, errors = validate_settings_input(_raw())
        self.assertEqual(errors, {})
        self.assertNotIn("file_search", patch)

    def test_valid_file_search_fields_map_to_patch(self):
        patch, errors = validate_settings_input(
            _raw(file_search_mode="builtin", file_search_max_results="15")
        )
        self.assertEqual(errors, {})
        self.assertEqual(patch["file_search"], {"mode": "builtin", "max_results": 15})

    def test_invalid_mode_rejected(self):
        patch, errors = validate_settings_input(_raw(file_search_mode="invalid"))
        self.assertIsNone(patch)
        self.assertIn("file_search_mode", errors)
        self.assertNotIn("file_search", patch or {})

    def test_invalid_max_results_rejected(self):
        for bad in ("2", "31", "abc", "", True):
            patch, errors = validate_settings_input(_raw(file_search_max_results=bad))
            self.assertIsNone(patch, repr(bad))
            self.assertIn("file_search_max_results", errors, repr(bad))

    def test_both_fields_invalid_reports_both(self):
        patch, errors = validate_settings_input(
            _raw(file_search_mode="x", file_search_max_results="99")
        )
        self.assertIsNone(patch)
        self.assertEqual(set(errors), {"file_search_mode", "file_search_max_results"})

    def test_config_old_and_invalid_file_search_normalized(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "config.json"
            path.write_text(json.dumps({"hotkey": "ctrl+g"}), encoding="utf-8")
            with mock.patch.object(config, "CONFIG_PATH", path):
                self.assertEqual(
                    config.load_config()["file_search"],
                    dict(config.FILE_SEARCH_DEFAULTS),
                )
            path.write_text(
                json.dumps({"file_search": {"mode": "bad", "max_results": 99}}),
                encoding="utf-8",
            )
            with mock.patch.object(config, "CONFIG_PATH", path):
                self.assertEqual(
                    config.load_config()["file_search"],
                    dict(config.FILE_SEARCH_DEFAULTS),
                )
            path.write_text(
                json.dumps({"file_search": {"mode": "builtin", "max_results": 20}}),
                encoding="utf-8",
            )
            with mock.patch.object(config, "CONFIG_PATH", path):
                self.assertEqual(
                    config.load_config()["file_search"],
                    {
                        "mode": "builtin",
                        "max_results": 20,
                        "builtin": {
                            "roots": [],
                            "exclude_names": [
                                "$recycle.bin",
                                "system volume information",
                                "node_modules",
                                ".git",
                                "__pycache__",
                            ],
                            "exclude_paths": ["%WINDIR%"],
                        },
                    },
                )
            config.write_config_atomic(
                {"file_search": {"mode": "everything", "max_results": 5}}, path
            )
            data = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(
                data["file_search"],
                {
                    "mode": "everything",
                    "max_results": 5,
                    "builtin": {
                        "roots": [],
                        "exclude_names": [
                            "$recycle.bin",
                            "system volume information",
                            "node_modules",
                            ".git",
                            "__pycache__",
                        ],
                        "exclude_paths": ["%WINDIR%"],
                    },
                },
            )

    def test_builtin_fields_validate_and_map_to_patch(self):
        patch, errors = validate_settings_input(
            _raw(
                file_search_roots=["  D:\\Data ", "", " C:\\Work "],
                file_search_exclude_names=["node_modules", " .git ", "  "],
                file_search_exclude_paths=["%WINDIR%", "D:\\Temp"],
            )
        )
        self.assertEqual(errors, {})
        builtin = patch["file_search"]["builtin"]
        self.assertEqual(builtin["roots"], ["D:\\Data", "C:\\Work"])
        self.assertEqual(builtin["exclude_names"], ["node_modules", ".git"])
        self.assertEqual(builtin["exclude_paths"], ["%WINDIR%", "D:\\Temp"])
        # 纯空白列表归一化为空列表，而不是拒绝。
        patch, errors = validate_settings_input(
            _raw(
                file_search_roots=["   "],
                file_search_exclude_names=[],
                file_search_exclude_paths=[" "],
            )
        )
        self.assertEqual(errors, {})
        self.assertEqual(patch["file_search"]["builtin"]["roots"], [])
        self.assertEqual(patch["file_search"]["builtin"]["exclude_names"], [])
        self.assertEqual(patch["file_search"]["builtin"]["exclude_paths"], [])

    def test_builtin_invalid_values_rejected(self):
        for key in (
            "file_search_roots",
            "file_search_exclude_names",
            "file_search_exclude_paths",
        ):
            for bad in (123, "D:\\Data", ["ok", 5], {"a": "b"}, None):
                patch, errors = validate_settings_input(_raw(**{key: bad}))
                self.assertIsNone(patch, (key, bad))
                self.assertIn(key, errors, (key, bad))
        patch, errors = validate_settings_input(_raw(file_search_builtin="bad"))
        self.assertIsNone(patch)
        self.assertIn("file_search_builtin", errors)

    def test_builtin_nested_form_supported(self):
        patch, errors = validate_settings_input(
            _raw(
                file_search_mode="auto",
                file_search_builtin={
                    "roots": [" E:\\Docs "],
                    "exclude_names": ["tmp", " "],
                    "exclude_paths": [],
                },
            )
        )
        self.assertEqual(errors, {})
        builtin = patch["file_search"]["builtin"]
        self.assertEqual(builtin["roots"], ["E:\\Docs"])
        self.assertEqual(builtin["exclude_names"], ["tmp"])
        self.assertEqual(builtin["exclude_paths"], [])

    def test_invalid_builtin_config_normalized_to_defaults(self):
        self.assertEqual(
            config.normalize_builtin_config({"roots": "bad", "exclude_names": [1]}),
            config._default_builtin(),
        )
        cleaned = config.normalize_builtin_config(
            {
                "roots": [" D:\\A ", ""],
                "exclude_names": "bad",
                "exclude_paths": [" %WINDIR% ", 3],
            }
        )
        self.assertEqual(cleaned["roots"], ["D:\\A"])
        self.assertEqual(cleaned["exclude_names"], config.FILE_SEARCH_BUILTIN_DEFAULTS["exclude_names"])
        self.assertEqual(cleaned["exclude_paths"], config.FILE_SEARCH_BUILTIN_DEFAULTS["exclude_paths"])


class _FakeVar:
    def __init__(self, value):
        self.value = value
        self.set_calls: list[str] = []

    def get(self):
        return self.value

    def set(self, value):
        self.value = value
        self.set_calls.append(value)


class _FakeText:
    def __init__(self, lines: list[str]):
        self.text = "\n".join(lines)

    def get(self, _start, _end):
        return self.text


class SettingsDialogCollectTests(unittest.TestCase):
    def _dialog(
        self,
        *,
        mode_label: str = "仅自建索引",
        roots=(" D:\\Data ", "", "C:\\Work"),
        exclude_names=("node_modules", " .git "),
        exclude_paths=("%WINDIR%", "D:\\Temp"),
        on_rebuild_index=None,
        index_status=None,
    ) -> SettingsDialog:
        dialog = object.__new__(SettingsDialog)
        dialog.hotkey_var = _FakeVar(" ctrl+k ")
        dialog.double_ctrl_var = _FakeVar(True)
        dialog.double_ctrl_ms_var = _FakeVar("400")
        dialog.width_var = _FakeVar("820")
        dialog.font_size_var = _FakeVar("15")
        dialog.max_results_var = _FakeVar("10")
        dialog.show_process_var = _FakeVar(False)
        dialog.topmost_var = _FakeVar(True)
        dialog._label_to_mode = {
            label: mode for mode, label in FILE_SEARCH_MODE_CHOICES
        }
        dialog.file_search_mode_var = _FakeVar(mode_label)
        dialog.file_search_max_results_var = _FakeVar("17")
        dialog.file_search_roots_text = _FakeText(list(roots))
        dialog.file_search_exclude_names_text = _FakeText(list(exclude_names))
        dialog.file_search_exclude_paths_text = _FakeText(list(exclude_paths))
        dialog._on_rebuild_index = on_rebuild_index
        dialog._index_status = index_status
        dialog.index_status_var = _FakeVar("初始状态")
        dialog.error_var = _FakeVar("")
        return dialog

    def test_collect_reads_builtin_fields_and_validates_to_patch(self):
        dialog = self._dialog()
        raw = dialog.collect()
        self.assertEqual(raw["file_search_mode"], "builtin")
        self.assertEqual(raw["file_search_max_results"], "17")
        self.assertEqual(raw["file_search_roots"], [" D:\\Data ", "", "C:\\Work"])
        self.assertEqual(raw["file_search_exclude_names"], ["node_modules", " .git "])
        self.assertEqual(raw["file_search_exclude_paths"], ["%WINDIR%", "D:\\Temp"])

        patch, errors = validate_settings_input(raw)
        self.assertEqual(errors, {})
        builtin = patch["file_search"]["builtin"]
        self.assertEqual(builtin["roots"], ["D:\\Data", "C:\\Work"])
        self.assertEqual(builtin["exclude_names"], ["node_modules", ".git"])
        self.assertEqual(builtin["exclude_paths"], ["%WINDIR%", "D:\\Temp"])
        self.assertEqual(patch["file_search"]["mode"], "builtin")
        self.assertEqual(patch["file_search"]["max_results"], 17)

    def test_collect_maps_all_mode_labels(self):
        for mode, label in FILE_SEARCH_MODE_CHOICES:
            with self.subTest(mode=mode):
                dialog = self._dialog(mode_label=label)
                self.assertEqual(dialog.collect()["file_search_mode"], mode)

    def test_rebuild_button_calls_callback_and_refreshes_status(self):
        calls: list[int] = []
        dialog = self._dialog(
            on_rebuild_index=lambda: calls.append(1),
            index_status=lambda: "自建索引：扫描中 12 项",
        )
        dialog._rebuild_index()
        self.assertEqual(calls, [1])
        self.assertEqual(dialog.index_status_var.get(), "自建索引：扫描中 12 项")
        self.assertEqual(dialog.error_var.get(), "")

    def test_rebuild_button_error_is_shown_inline(self):
        def failing():
            raise RuntimeError("扫描失败")

        dialog = self._dialog(on_rebuild_index=failing)
        dialog._rebuild_index()
        self.assertIn("重建文件索引失败", dialog.error_var.get())
        self.assertIn("扫描失败", dialog.error_var.get())

    def test_rebuild_button_disabled_when_no_callback(self):
        dialog = self._dialog(on_rebuild_index=None)
        dialog._rebuild_index()
        self.assertEqual(dialog.index_status_var.get(), "初始状态")
        self.assertEqual(dialog.error_var.get(), "")


if __name__ == "__main__":
    unittest.main()
