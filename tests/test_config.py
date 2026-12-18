"""oml.config 数据目录覆盖与读写测试（不触碰真实 %APPDATA%\\oh-my-listary）。"""

from __future__ import annotations

import importlib
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from oml import config

PROJECT_DIR = Path(__file__).resolve().parent.parent


class ConfigDataDirTests(unittest.TestCase):
    def _reload(self):
        return importlib.reload(config)

    def tearDown(self):
        # 确保测试结束后模块回到真实的默认路径
        importlib.reload(config)

    def test_oml_data_dir_overrides_app_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(
                os.environ, {"OML_DATA_DIR": tmp, "APPDATA": str(Path(tmp) / "fake_appdata")}
            ):
                self._reload()
                self.assertEqual(config.APP_DIR, Path(tmp))
                self.assertEqual(config.CONFIG_PATH, Path(tmp) / "config.json")
                self.assertEqual(config.STATE_PATH, Path(tmp) / "state.json")
            self._reload()

    def test_oml_data_dir_expands_env_vars_and_user(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(
                os.environ,
                {
                    "OML_DATA_DIR": os.path.join("%APPDATA%", "oml-test-dir"),
                    "APPDATA": tmp,
                },
            ):
                self._reload()
                self.assertEqual(config.APP_DIR, Path(tmp) / "oml-test-dir")
            with mock.patch.dict(
                os.environ,
                {"OML_DATA_DIR": os.path.join("~", "oml-home-test"), "USERPROFILE": tmp},
            ):
                self._reload()
                self.assertEqual(config.APP_DIR, Path(tmp) / "oml-home-test")
            self._reload()

    def test_default_used_when_override_empty(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"APPDATA": tmp}):
                os.environ.pop("OML_DATA_DIR", None)
                self._reload()
                self.assertEqual(config.APP_DIR, Path(tmp) / "oh-my-listary")
            # 空字符串也视为未设置
            with mock.patch.dict(os.environ, {"APPDATA": tmp, "OML_DATA_DIR": ""}):
                self._reload()
                self.assertEqual(config.APP_DIR, Path(tmp) / "oh-my-listary")
            self._reload()

    def test_template_and_recency_in_temp_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"OML_DATA_DIR": tmp}):
                self._reload()
                self.assertFalse(config.CONFIG_PATH.exists())
                self.assertEqual(config.load_config(), dict(config.DEFAULTS))
                self.assertEqual(config.load_recency(), {})

                config.ensure_config_template()
                self.assertEqual(config.CONFIG_PATH, Path(tmp) / "config.json")
                data = json.loads(config.CONFIG_PATH.read_text(encoding="utf-8"))
                self.assertEqual(data["hotkey"], config.DEFAULTS["hotkey"])

                self.assertEqual(config.load_config(), dict(config.DEFAULTS))

                self.assertEqual(config.load_recency(), {})
                config.record_use("msedge.exe|OpenCode")
                config.record_use("msedge.exe|OpenCode")
                config.record_use("notepad.exe|notes")
                self.assertEqual(
                    config.load_recency(),
                    {"msedge.exe|OpenCode": 2, "notepad.exe|notes": 1},
                )
                self.assertTrue((Path(tmp) / "state.json").exists())
            self._reload()

    def test_load_config_reads_custom_values_from_override_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"OML_DATA_DIR": tmp}):
                self._reload()
                config.APP_DIR.mkdir(parents=True, exist_ok=True)
                config.CONFIG_PATH.write_text(
                    json.dumps({"hotkey": "ctrl+alt+f9", "double_ctrl": False, "unknown": 1}),
                    encoding="utf-8",
                )
                loaded = config.load_config()
                self.assertEqual(loaded["hotkey"], "ctrl+alt+f9")
                self.assertFalse(loaded["double_ctrl"])
                self.assertNotIn("unknown", loaded)
                # 未在文件里出现的键仍用默认值
                self.assertEqual(loaded["double_ctrl_ms"], config.DEFAULTS["double_ctrl_ms"])
            self._reload()


    def test_load_config_normalizes_bad_values(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"OML_DATA_DIR": tmp}):
                self._reload()
                config.APP_DIR.mkdir(parents=True, exist_ok=True)
                config.CONFIG_PATH.write_text(
                    json.dumps(
                        {
                            "width": "wide",
                            "height": 100000,
                            "font_size": True,
                            "max_results": -20,
                            "double_ctrl_ms": "fast",
                            "double_ctrl": "maybe",
                            "show_process": 1,
                            "topmost": "false",
                            "hotkey": 123,
                        },
                        ensure_ascii=False,
                    ),
                    encoding="utf-8",
                )
                loaded = config.load_config()
                defaults = config.DEFAULTS
                self.assertEqual(loaded["width"], defaults["width"])
                self.assertEqual(loaded["font_size"], defaults["font_size"])
                self.assertEqual(loaded["max_results"], 3)
                self.assertEqual(loaded["double_ctrl_ms"], defaults["double_ctrl_ms"])
                self.assertIsInstance(loaded["width"], int)
                self.assertIsInstance(loaded["double_ctrl_ms"], int)
                self.assertIsInstance(loaded["double_ctrl"], bool)
                self.assertIs(loaded["double_ctrl"], True)
                self.assertIs(loaded["show_process"], True)
                self.assertIs(loaded["topmost"], False)
                self.assertEqual(loaded["hotkey"], defaults["hotkey"])
            self._reload()

    def test_load_config_clamps_numeric_ranges_and_parses_numeric_strings(self):
        self.assertEqual(config._normalize_int("820", 720, 400, 1600), 820)
        self.assertEqual(config._normalize_int(-50, 720, 400, 1600), 400)
        self.assertEqual(config._normalize_int(99999, 720, 400, 1600), 1600)
        self.assertEqual(config._normalize_int(True, 14, 8, 32), 14)
        self.assertEqual(config._normalize_int(14.0, 14, 8, 32), 14)
        self.assertEqual(config._normalize_int("14.5", 14, 8, 32), 14)
        self.assertIs(config._normalize_bool("on", False), True)
        self.assertIs(config._normalize_bool(0, True), False)
        self.assertEqual(config._normalize_hotkey("  ", "ctrl+g"), "ctrl+g")
        self.assertEqual(config._normalize_hotkey(" ctrl+k ", "ctrl+g"), "ctrl+k")

    def test_load_recency_rejects_bad_structures_and_values(self):
        for raw in ("[]", "1", "null", '"x"', '{"recency": []}', '{"recency": "bad"}'):
            with self.subTest(raw=raw), tempfile.TemporaryDirectory() as tmp:
                with mock.patch.dict(os.environ, {"OML_DATA_DIR": tmp}):
                    self._reload()
                    config.APP_DIR.mkdir(parents=True, exist_ok=True)
                    config.STATE_PATH.write_text(raw, encoding="utf-8")
                    self.assertEqual(config.load_recency(), {})
            self._reload()
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"OML_DATA_DIR": tmp}):
                self._reload()
                config.APP_DIR.mkdir(parents=True, exist_ok=True)
                config.STATE_PATH.write_text(
                    json.dumps(
                        {
                            "recency": {
                                "good": 3,
                                "text": "x",
                                "list": [],
                                "bool": True,
                                "none": None,
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                self.assertEqual(config.load_recency(), {"good": 3})
            self._reload()


if __name__ == "__main__":
    unittest.main()
