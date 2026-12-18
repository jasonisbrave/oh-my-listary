"""进程间控制消息常量与命令行解析测试。"""

from __future__ import annotations

import unittest


class ProtocolTests(unittest.TestCase):
    def test_control_constants(self):
        from oml import win32api as w

        self.assertEqual(w.WM_APP, 0x8000)
        self.assertEqual(w.WM_CONTROL, w.WM_APP + 1)
        self.assertEqual(w.WM_TRAY, w.WM_APP + 2)
        self.assertEqual(w.CONTROL_CLASS, "omlTrayWindow")
        self.assertEqual(w.CONTROL_TITLE, "oh-my-listary-tray")
        self.assertEqual(w.ACTION_TOGGLE, 1)
        self.assertEqual(w.ACTION_EXIT, 2)
        self.assertEqual(w.ACTION_SETTINGS, 3)
        self.assertEqual(w.ACTION_PAUSE, 4)
        self.assertEqual(w.ACTION_RESUME, 5)
        self.assertEqual(w.ACTION_TOGGLE_AUTOSTART, 6)
        self.assertEqual(w.ACTION_REBUILD_INDEX, 7)
        self.assertEqual(
            w.CONTROL_ACTIONS,
            {
                1: "toggle",
                2: "exit",
                3: "settings",
                4: "pause",
                5: "resume",
                7: "rebuild_index",
            },
        )
        self.assertEqual(w.MENU_ACTIONS[6], "toggle_autostart")
        self.assertEqual(w.MENU_ACTIONS[7], "rebuild_index")
        self.assertEqual(w.TRAY_TIP, "oh-my-listary")
        self.assertIn("暂停", w.TRAY_TIP_PAUSED)

    def test_cli_has_new_subcommands_with_chinese_help(self):
        from oml.main import build_parser

        parser = build_parser()
        help_text = parser.format_help()
        for command in ("run", "start", "quit", "restart", "status", "install", "uninstall"):
            self.assertIn(command, help_text)
            args = parser.parse_args([command])
            self.assertTrue(callable(args.func), command)
        self.assertIn("开机自启", help_text)


if __name__ == "__main__":
    unittest.main()
