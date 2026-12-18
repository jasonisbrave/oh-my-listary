"""开机自启 Run 键往返测试：只操作独立测试键并在结束后删除整个测试键。"""

from __future__ import annotations

import unittest
import winreg

TEST_ROOT = r"Software\oh-my-listary-tests"
TEST_KEY = TEST_ROOT + r"\Run"
TEST_VALUE = "oh-my-listary-test"


def _delete_tree(path: str) -> None:
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, path, 0, winreg.KEY_ALL_ACCESS) as key:
            while True:
                try:
                    child = winreg.EnumKey(key, 0)
                except OSError:
                    break
                _delete_tree(path + "\\" + child)
        winreg.DeleteKey(winreg.HKEY_CURRENT_USER, path)
    except FileNotFoundError:
        pass


class AutostartTests(unittest.TestCase):
    def setUp(self):
        _delete_tree(TEST_ROOT)

    def tearDown(self):
        _delete_tree(TEST_ROOT)

    def test_roundtrip_on_test_key(self):
        from oml import autostart

        self.assertIsNone(autostart.get_autostart(key_path=TEST_KEY, value_name=TEST_VALUE))
        command = '"C:\\fake\\pythonw.exe" "D:\\proj\\omlw.pyw"'
        self.assertTrue(
            autostart.set_autostart(
                True, key_path=TEST_KEY, value_name=TEST_VALUE, command=command
            )
        )
        self.assertEqual(autostart.get_autostart(key_path=TEST_KEY, value_name=TEST_VALUE), command)
        self.assertTrue(
            autostart.set_autostart(
                True, key_path=TEST_KEY, value_name=TEST_VALUE, command=command
            )
        )
        self.assertTrue(autostart.set_autostart(False, key_path=TEST_KEY, value_name=TEST_VALUE))
        self.assertIsNone(autostart.get_autostart(key_path=TEST_KEY, value_name=TEST_VALUE))
        self.assertFalse(autostart.set_autostart(False, key_path=TEST_KEY, value_name=TEST_VALUE))

    def test_default_command_points_to_pythonw_and_launcher(self):
        from oml import autostart, launcher

        self.assertTrue(autostart.set_autostart(True, key_path=TEST_KEY, value_name=TEST_VALUE))
        value = autostart.get_autostart(key_path=TEST_KEY, value_name=TEST_VALUE)
        self.assertEqual(value, launcher.build_autostart_command())
        self.assertIn(str(launcher.PROJECT_DIR / "omlw.pyw"), value)
        self.assertTrue(value.startswith('"') and value.count('"') == 4)


if __name__ == "__main__":
    unittest.main()
