"""开机自启：读写当前用户 Run 键。函数均支持注入键路径与值名，测试只操作独立测试键。"""

from __future__ import annotations

import os
import winreg

from .launcher import build_autostart_command

RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
RUN_VALUE = "oh-my-listary"


def set_autostart(
    enabled: bool,
    *,
    key_path: str = RUN_KEY,
    value_name: str = RUN_VALUE,
    command: str | None = None,
    python_exe: str | os.PathLike[str] | None = None,
    launcher: str | os.PathLike[str] | None = None,
) -> bool:
    """写入或删除开机自启值，返回是否发生变更。

    enabled=True 时 command 缺省按当前解释器拼装 `"<pythonw.exe>" "<项目目录>\\omlw.pyw"`。
    """
    if enabled:
        cmd = command if command is not None else build_autostart_command(python_exe, launcher)
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, key_path, 0, winreg.KEY_SET_VALUE) as key:
            winreg.SetValueEx(key, value_name, 0, winreg.REG_SZ, cmd)
        return True
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key_path, 0, winreg.KEY_SET_VALUE) as key:
            winreg.DeleteValue(key, value_name)
        return True
    except FileNotFoundError:
        return False


def get_autostart(*, key_path: str = RUN_KEY, value_name: str = RUN_VALUE) -> str | None:
    """读取开机自启值；键或值不存在时返回 None。"""
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key_path, 0, winreg.KEY_QUERY_VALUE) as key:
            value, _value_type = winreg.QueryValueEx(key, value_name)
            return str(value)
    except FileNotFoundError:
        return None
