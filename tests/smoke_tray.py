"""真机冒烟：托盘常驻、控制消息（切换/暂停/恢复/设置/退出）、面板前台焦点与高 DPI 定位观测。

文件名不以 test_ 开头，不会被 unittest discover 收集；需显式运行：
    python tests/smoke_tray.py

只注入左 Ctrl 按键；所有数据写入临时 OML_DATA_DIR；不读写真实 %APPDATA%\\oh-my-listary。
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
    print(f"[smoke_tray] {msg}", flush=True)


def list_oml_processes() -> list[tuple[int, str]]:
    """列出所有 python/pythonw 启动的 `-m oml` 进程（PID, 命令行）。"""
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


def double_tap_left_ctrl() -> None:
    tap_left_ctrl()
    time.sleep(0.12)
    tap_left_ctrl()


def wait_until(predicate, timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if predicate():
                return True
        except Exception:
            pass
        time.sleep(0.05)
    try:
        return bool(predicate())
    except Exception:
        return False


def main() -> int:
    existing = list_oml_processes()
    if existing:
        log("检测到已有 python -m oml 进程在运行，跳过冒烟且不改动它：")
        for pid, cmd in existing:
            log(f"  pid={pid} cmd={cmd}")
        return 0

    w.enable_dpi_awareness()
    tmp_dir = tempfile.mkdtemp(prefix="oml-smoke-tray-")
    atexit.register(shutil.rmtree, tmp_dir, ignore_errors=True)
    config_path = Path(tmp_dir) / "config.json"
    config_path.write_text(
        json.dumps(
            {"hotkey": HOTKEY, "double_ctrl": True, "double_ctrl_ms": 350},
            ensure_ascii=False,
        ),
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

        stderr_lines: list[str] = []

        def _drain_stderr() -> None:
            while True:
                try:
                    line = lines.get_nowait()
                except queue.Empty:
                    return
                stderr_lines.append(line)
                log(f"child stderr: {line}")

        # 等待控制窗口出现
        control = 0
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            _drain_stderr()
            if proc.poll() is not None:
                break
            hwnd = w.find_control_window(w.CONTROL_CLASS, w.CONTROL_TITLE)
            if hwnd:
                control = hwnd
                break
            time.sleep(0.05)
        if not control:
            _drain_stderr()
            log(f"失败：控制窗口未出现，退出码={proc.poll()} stderr={stderr_lines}")
            return 1
        log(f"控制窗口已出现 hwnd={control} pid={proc.pid}")
        # 再收集一小会儿 stderr，等待托盘添加与就绪输出
        wait_until(lambda: any("oh-my-listary running" in line for line in stderr_lines), 5.0)
        _drain_stderr()
        tray_lines = [line for line in stderr_lines if "Shell_NotifyIconW" in line]
        log(f"Shell_NotifyIconW 记录: {tray_lines or '（未捕获到记录）'}")
        if not any("Shell_NotifyIconW(NIM_ADD) returned 1" in line for line in tray_lines):
            log("失败：未见托盘图标添加成功记录")
            return 1

        def visible():
            return visible_top_windows(proc.pid)

        def panel_is_foreground(step: str) -> bool:
            """面板显示后必须是前台窗口，否则按键会进到原来的窗口。"""
            hwnd = visible()[0][0]
            if wait_until(lambda: w.foreground_window() == hwnd, 2.0):
                log(f"{step}：面板是前台窗口 hwnd={hwnd}")
                return True
            log(f"失败：{step}面板可见但不是前台窗口 fg={w.foreground_window()} panel={hwnd}")
            return False

        def titles_containing(word: str):
            return [item for item in visible() if word in item[1]]

        # 1) 初始无可见顶层窗口（隐藏控制窗口不可见）
        time.sleep(0.5)
        initial = visible()
        log(f"初始可见顶层窗口数={len(initial)} {initial}")
        if initial:
            log("失败：初始就存在可见窗口")
            return 1

        # 2) 切换 → 面板可见，并打印 DPI/矩形观测值
        w.post_control_action(w.ACTION_TOGGLE)
        if not wait_until(lambda: len(visible()) == 1, 3.0):
            log(f"失败：切换后面板未出现 visible={visible()}")
            return 1
        _drain_stderr()
        panel = visible()[0]
        panel_hwnd = panel[0]
        panel_rect = w.window_rect(panel_hwnd)
        panel_dpi = w.dpi_for_window(panel_hwnd)
        cx, cy = w.cursor_pos()
        mon = w.monitor_at_point(cx, cy)
        log(f"面板可见: {panel}")
        log(f"面板 GetDpiForWindow={panel_dpi} 矩形={panel_rect}")
        log(f"鼠标=({cx},{cy}) 所在显示器矩形=({mon[0]},{mon[1]},{mon[2]},{mon[3]}) DPI={mon[4]} scale={mon[4] / 96:.3f}")
        width = panel_rect[2] - panel_rect[0]
        height = panel_rect[3] - panel_rect[1]
        log(f"面板尺寸(物理像素)={width}x{height}")
        if not panel_is_foreground("切换唤出后"):
            return 1

        # 3) 再切换 → 隐藏
        w.post_control_action(w.ACTION_TOGGLE)
        if not wait_until(lambda: len(visible()) == 0, 3.0):
            log(f"失败：切换后面板未隐藏 visible={visible()}")
            return 1
        log("再次切换后可见窗口数=0（已隐藏）")

        # 4) 暂停 → 左 Ctrl 双击不弹出
        w.post_control_action(w.ACTION_PAUSE)
        time.sleep(0.4)
        double_tap_left_ctrl()
        time.sleep(0.8)
        if visible():
            log(f"失败：暂停后双击左 Ctrl 仍唤出面板 {visible()}")
            return 1
        log("暂停后双击左 Ctrl：可见窗口数=0（热键已停用）")

        # 5) 恢复 → 左 Ctrl 双击可弹出
        w.post_control_action(w.ACTION_RESUME)
        time.sleep(0.4)
        double_tap_left_ctrl()
        if not wait_until(lambda: len(visible()) == 1, 3.0):
            log(f"失败：恢复后双击左 Ctrl 未唤出面板 visible={visible()}")
            return 1
        log("恢复后双击左 Ctrl：面板可见")
        if not panel_is_foreground("双击左 Ctrl 唤出后"):
            return 1
        _drain_stderr()

        # 6) 切回隐藏，再打开设置 → 恰好一个标题含「设置」的可见窗口
        w.post_control_action(w.ACTION_TOGGLE)
        wait_until(lambda: len(visible()) == 0, 3.0)
        time.sleep(0.3)
        w.post_control_action(w.ACTION_SETTINGS)
        if not wait_until(lambda: len(titles_containing("设置")) == 1, 3.0):
            log(f"失败：设置窗口未出现或数量不为 1 visible={visible()}")
            return 1
        time.sleep(0.4)
        settings_windows = titles_containing("设置")
        log(f"打开设置后标题含「设置」的可见窗口={settings_windows}")
        if len(settings_windows) != 1:
            log("失败：设置窗口数量不为 1")
            return 1

        # 7) 退出 → 5 秒内退出且退出码 0
        w.post_control_action(w.ACTION_EXIT)
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            log("失败：退出消息后进程未在 5 秒内退出")
            return 1
        _drain_stderr()
        log(f"退出消息后子进程退出码={proc.returncode}")
        if proc.returncode != 0:
            log("失败：退出码不是 0")
            return 1
        if wait_until(lambda: bool(w.find_control_window()), 0.5):
            log("失败：进程退出后控制窗口仍存在")
            return 1
        leftover = list_oml_processes()
        if leftover:
            log(f"失败：发现残留 python -m oml 进程 {leftover}")
            return 1
        log("冒烟通过：切换/隐藏/面板前台/暂停/恢复/设置/退出 全部符合预期，且无残留进程")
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
        log(f"子进程最终退出码={proc.returncode}")
        leftover = [item for item in list_oml_processes() if item[0] != proc.pid]
        if leftover:
            log(f"警告：发现残留 python -m oml 进程（非本次启动的不会处理）: {leftover}")
        else:
            log("确认无残留 python -m oml 进程")
        shutil.rmtree(tmp_dir, ignore_errors=True)
        log(f"已清理临时数据目录: {tmp_dir}")


if __name__ == "__main__":
    raise SystemExit(main())
