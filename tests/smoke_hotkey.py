"""真机冒烟：只注入左 Ctrl，验证双击 Ctrl 钩子与单实例/热键注册路径。

文件名不以 test_ 开头，不会被 unittest discover 收集；需显式运行：
    python tests/smoke_hotkey.py
"""

from __future__ import annotations

import atexit
import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time

PROJECT_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(PROJECT_DIR))

from oml import win32api as w  # noqa: E402

HOTKEY = "ctrl+alt+shift+f12"
SCAN_LCONTROL = 0x1D


def log(msg: str) -> None:
    print(f"[smoke] {msg}", flush=True)


def list_oml_processes() -> list[tuple[int, str]]:
    """列出所有 `python -m oml` 进程（PID, 命令行）。"""
    ps = (
        "Get-CimInstance Win32_Process -Filter \"Name='python.exe' OR Name='pythonw.exe'\" | "
        "Where-Object { $_.CommandLine -match '-m\\s+oml(\\s|$)' } | "
        "ForEach-Object { \"$($_.ProcessId)`t$($_.CommandLine)\" }"
    )
    result = subprocess.run(
        ["powershell", "-NoProfile", "-Command", ps],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
    )
    procs: list[tuple[int, str]] = []
    for line in result.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        pid_text, _, cmd = line.partition("\t")
        try:
            procs.append((int(pid_text), cmd))
        except ValueError:
            continue
    return procs


def visible_top_windows(pid: int) -> list[tuple[int, str, str]]:
    found: list[tuple[int, str, str]] = []

    @w.WNDENUMPROC
    def callback(hwnd, _lparam):
        if int(hwnd) and w.window_pid(int(hwnd)) == pid and w.is_visible(int(hwnd)):
            found.append((int(hwnd), w.window_title(int(hwnd)), w.window_class(int(hwnd))))
        return True

    w.user32.EnumWindows(callback, 0)
    return found


def tap_left_ctrl() -> None:
    """只注入左 Ctrl 的按下与松开，不注入任何其他键。"""
    w.user32.keybd_event(w.VK_LCONTROL, SCAN_LCONTROL, 0, None)
    time.sleep(0.05)
    w.user32.keybd_event(w.VK_LCONTROL, SCAN_LCONTROL, w.KEYEVENTF_KEYUP, None)


def main() -> int:
    existing = list_oml_processes()
    if existing:
        log("检测到已有 python -m oml 进程在运行，跳过冒烟且不改动它：")
        for pid, cmd in existing:
            log(f"  pid={pid} cmd={cmd}")
        return 0

    tmp_dir = tempfile.mkdtemp(prefix="oml-smoke-")
    atexit.register(shutil.rmtree, tmp_dir, ignore_errors=True)
    config_path = Path(tmp_dir) / "config.json"
    config_path.write_text(
        json.dumps({"hotkey": HOTKEY, "double_ctrl": True, "double_ctrl_ms": 350}, ensure_ascii=False),
        encoding="utf-8",
    )
    env = os.environ.copy()
    env["OML_DATA_DIR"] = tmp_dir
    log(f"临时数据目录: {tmp_dir}; hotkey={HOTKEY}; double_ctrl=true")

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
    result = 1
    try:
        lines: queue.Queue[str] = queue.Queue()

        def _read_stderr() -> None:
            assert proc.stderr is not None
            for line in proc.stderr:
                lines.put(line.rstrip("\r\n"))

        threading.Thread(target=_read_stderr, daemon=True).start()

        ready = False
        deadline = time.monotonic() + 10.0
        stderr_lines: list[str] = []
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            try:
                line = lines.get(timeout=0.2)
            except queue.Empty:
                continue
            stderr_lines.append(line)
            log(f"child stderr: {line}")
            if "oh-my-listary running" in line:
                ready = True
                break
        if not ready:
            log(f"子进程未能就绪，退出码={proc.poll()}，stderr={stderr_lines}")
            return 1
        # 确保热键规格与子进程一致
        if HOTKEY not in " ".join(stderr_lines):
            log(f"警告：子进程就绪输出中未见热键 {HOTKEY}: {stderr_lines}")
        log(f"子进程已就绪 pid={proc.pid}")

        time.sleep(0.5)
        initial = visible_top_windows(proc.pid)
        log(f"就绪后可见顶层窗口数={len(initial)} {initial}")

        # 1) 单点按：不应出现可见窗口
        tap_left_ctrl()
        time.sleep(0.7)
        after_single = visible_top_windows(proc.pid)
        log(f"单点按后可见顶层窗口数={len(after_single)} {after_single}")
        if after_single:
            log("失败：单点按就唤出了面板")
            return 1

        # 2) 干净双击（相隔 120ms，远小于 350ms）：应出现恰好 1 个可见窗口
        time.sleep(0.5)
        tap_left_ctrl()
        time.sleep(0.12)
        tap_left_ctrl()
        time.sleep(0.8)
        after_double = visible_top_windows(proc.pid)
        log(f"双击后可见顶层窗口数={len(after_double)} {after_double}")
        if len(after_double) != 1:
            log("失败：双击后未出现恰好 1 个可见窗口")
            return 1

        # 3) 面板可见时再单点按：不应切换隐藏，仍只有那一个可见窗口
        time.sleep(0.5)
        tap_left_ctrl()
        time.sleep(0.7)
        after_single2 = visible_top_windows(proc.pid)
        log(f"面板可见时单点按后可见顶层窗口数={len(after_single2)} {after_single2}")
        if len(after_single2) != 1:
            log("失败：单点按改变了面板可见状态")
            return 1

        # 面板已打开时双击 Ctrl 应切回隐藏（额外确认状态切换正常）
        time.sleep(0.5)
        tap_left_ctrl()
        time.sleep(0.12)
        tap_left_ctrl()
        time.sleep(0.8)
        after_double2 = visible_top_windows(proc.pid)
        log(f"再次双击后可见顶层窗口数={len(after_double2)} {after_double2}")
        if after_double2:
            log("失败：再次双击未隐藏面板")
            return 1

        log("冒烟通过：单点按不触发；双击唤出 1 个可见窗口；再单点按不误触；再双击隐藏")
        result = 0
        return result
    finally:
        if proc.poll() is None:
            log(f"终止自己启动的子进程 pid={proc.pid}")
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        log(f"子进程退出码={proc.returncode}")
        leftover = list_oml_processes()
        if leftover:
            log(f"警告：发现残留 python -m oml 进程（非本次启动的不会处理）: {leftover}")
        else:
            log("确认无残留 python -m oml 进程")
        shutil.rmtree(tmp_dir, ignore_errors=True)
        log(f"已清理临时数据目录: {tmp_dir}")


if __name__ == "__main__":
    raise SystemExit(main())
