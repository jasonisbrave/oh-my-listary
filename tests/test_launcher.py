"""`oml start` 命令拼装与无控制台启动器测试。"""

from __future__ import annotations

from pathlib import Path
import tempfile
import unittest
from unittest import mock

from oml import launcher


class LauncherTests(unittest.TestCase):
    def test_prefers_pythonw_beside_interpreter(self):
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "python.exe"
            pythonw = Path(tmp) / "pythonw.exe"
            exe.write_bytes(b"")
            pythonw.write_bytes(b"")
            resolved, is_pythonw = launcher.resolve_windowless_python(exe)
            self.assertEqual(resolved, pythonw)
            self.assertTrue(is_pythonw)
            cmd, flags = launcher.build_start_command(exe, launcher.LAUNCHER_PATH)
            self.assertEqual(cmd, [str(pythonw), str(launcher.LAUNCHER_PATH)])
            self.assertTrue(flags & launcher.DETACHED_PROCESS)
            self.assertTrue(flags & launcher.CREATE_NEW_PROCESS_GROUP)
            self.assertFalse(flags & launcher.CREATE_NO_WINDOW)

    def test_falls_back_to_python_with_no_window(self):
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "python.exe"
            exe.write_bytes(b"")
            resolved, is_pythonw = launcher.resolve_windowless_python(exe)
            self.assertEqual(resolved, exe)
            self.assertFalse(is_pythonw)
            cmd, flags = launcher.build_start_command(exe, launcher.LAUNCHER_PATH)
            self.assertEqual(cmd[0], str(exe))
            self.assertTrue(flags & launcher.DETACHED_PROCESS)
            self.assertTrue(flags & launcher.CREATE_NEW_PROCESS_GROUP)
            self.assertTrue(flags & launcher.CREATE_NO_WINDOW)

    def test_autostart_command_quotes_both_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "python.exe"
            pythonw = Path(tmp) / "pythonw.exe"
            exe.write_bytes(b"")
            pythonw.write_bytes(b"")
            text = launcher.build_autostart_command(exe, Path(tmp) / "omlw.pyw")
            self.assertEqual(text, f'"{pythonw}" "{Path(tmp) / "omlw.pyw"}"')

    def test_launch_detached_uses_devnull_and_flags(self):
        with mock.patch.object(launcher.subprocess, "Popen") as popen:
            rc = launcher.launch_detached()
        self.assertEqual(rc, 0)
        popen.assert_called_once()
        args, kwargs = popen.call_args
        self.assertEqual(args[0][1], str(launcher.LAUNCHER_PATH))
        self.assertEqual(kwargs["cwd"], str(launcher.PROJECT_DIR))
        self.assertIs(kwargs["stdin"], launcher.subprocess.DEVNULL)
        self.assertIs(kwargs["stdout"], launcher.subprocess.DEVNULL)
        self.assertIs(kwargs["stderr"], launcher.subprocess.DEVNULL)
        self.assertTrue(kwargs["creationflags"] & launcher.DETACHED_PROCESS)
        self.assertTrue(kwargs["creationflags"] & launcher.CREATE_NEW_PROCESS_GROUP)

    def test_root_launcher_script_exists(self):
        path = launcher.PROJECT_DIR / "omlw.pyw"
        self.assertTrue(path.exists())
        text = path.read_text(encoding="utf-8")
        self.assertIn('main(["run"])', text)

    def test_root_launcher_reports_startup_exception(self):
        import importlib.util
        import sys

        import oml.main as main_module

        path = launcher.PROJECT_DIR / "omlw.pyw"
        spec = importlib.util.spec_from_file_location("omlw_launcher_test", path)
        module = importlib.util.module_from_spec(spec)
        with mock.patch.object(
            main_module, "main", side_effect=RuntimeError("启动器异常")
        ), mock.patch.object(main_module, "show_startup_error") as show:
            with self.assertRaises(SystemExit) as ctx:
                spec.loader.exec_module(module)
        self.assertEqual(ctx.exception.code, 1)
        show.assert_called_once()
        self.assertIn("RuntimeError: 启动器异常", show.call_args.args[0])
        sys.modules.pop("omlw_launcher_test", None)


if __name__ == "__main__":
    unittest.main()
