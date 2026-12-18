"""无控制台启动：拼装 `oml start` 与开机自启命令，并以分离进程启动 omlw.pyw。"""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys

PROJECT_DIR = Path(__file__).resolve().parent.parent
LAUNCHER_PATH = PROJECT_DIR / "omlw.pyw"

DETACHED_PROCESS = 0x00000008
CREATE_NEW_PROCESS_GROUP = 0x00000200
CREATE_NO_WINDOW = 0x08000000


def resolve_windowless_python(python_exe: str | os.PathLike[str] | None = None) -> tuple[Path, bool]:
    """返回 (可执行文件路径, 是否为 pythonw)。

    优先用与当前解释器同目录的 pythonw.exe；不存在时回退当前解释器（调用方需加 CREATE_NO_WINDOW）。
    """
    exe = Path(python_exe) if python_exe is not None else Path(sys.executable)
    pythonw = exe.with_name("pythonw.exe")
    if pythonw.exists():
        return pythonw, True
    return exe, False


def build_start_command(
    python_exe: str | os.PathLike[str] | None = None,
    launcher: str | os.PathLike[str] | None = None,
) -> tuple[list[str], int]:
    """拼装 `oml start` 使用的命令行与 creationflags。"""
    exe, is_pythonw = resolve_windowless_python(python_exe)
    launcher_path = Path(launcher) if launcher is not None else LAUNCHER_PATH
    flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    if not is_pythonw:
        flags |= CREATE_NO_WINDOW
    return [str(exe), str(launcher_path)], flags


def build_autostart_command(
    python_exe: str | os.PathLike[str] | None = None,
    launcher: str | os.PathLike[str] | None = None,
) -> str:
    """拼装开机自启 Run 值：`"<pythonw.exe 完整路径>" "<项目目录>\\omlw.pyw"`。"""
    exe, _ = resolve_windowless_python(python_exe)
    launcher_path = Path(launcher) if launcher is not None else LAUNCHER_PATH
    return f'"{exe}" "{launcher_path}"'


def launch_detached() -> int:
    """以分离进程启动 omlw.pyw，命令立即返回。"""
    cmd, flags = build_start_command()
    subprocess.Popen(
        cmd,
        cwd=str(PROJECT_DIR),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        creationflags=flags,
        close_fds=True,
    )
    return 0
