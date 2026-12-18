"""oh-my-listary: find, locate and jump to open windows without injected hooks."""

from __future__ import annotations

import argparse
import sys
import threading
import time
import tkinter as tk
import traceback

from . import autostart, config, launcher
from .everything import EverythingClient
from .hotkey import Hotkey
from .search import rank_windows
from .settings_ui import SettingsDialog
from .ui import Palette
from .windows import collect_windows

SINGLE_INSTANCE_MUTEX = r"Local\oh-my-listary"
STARTUP_FAILURE_TITLE = "oh-my-listary 启动失败"
TRAY_RETRY_DELAYS_MS = (1000, 2000, 4000)
TRAY_FAILURE_MESSAGE = (
    "托盘图标添加失败，热键仍可用，可用 python -m oml quit 退出。"
)


def tray_tip_text(paused: bool, index_status=None) -> str:
    """构造托盘提示文字；暂停时只显示暂停，服务闲置时不附带索引行。"""
    base = "oh-my-listary（已暂停）" if paused else "oh-my-listary"
    if paused or index_status is None:
        return base
    scanning = bool(getattr(index_status, "scanning", False))
    active = bool(getattr(index_status, "active", False))
    if not scanning and not active:
        return base
    count = int(getattr(index_status, "entries", 0) or 0)
    if scanning:
        line = f"文件索引：扫描中 {count:,} 项"
    else:
        line = f"文件索引：{count:,} 项"
    return f"{base}\n{line}"


def _report_error(text: str) -> None:
    """输出错误：stderr 可用时写 stderr，否则（pythonw 无控制台）用消息框。"""
    if sys.stderr is not None:
        try:
            print(text, file=sys.stderr)
            return
        except Exception:
            pass
    from . import win32api as w

    w.message_box(text)


def show_startup_error(text: str | None = None) -> None:
    """启动阶段未捕获异常：traceback 写 stderr（若有）并用 MessageBoxW 显示。"""
    if text is None:
        text = traceback.format_exc()
    if sys.stderr is not None:
        try:
            print(text, file=sys.stderr)
        except Exception:
            pass
    try:
        from . import win32api as w

        w.message_box(text, title=STARTUP_FAILURE_TITLE)
    except Exception:
        pass


class AppController:
    """常驻实例的控制器：持有设置、面板、热键与动作队列，并维护隐藏控制窗口和托盘。

    WndProc 只把动作放进面板事件队列，所有动作都由 Tk 主线程上的 pump() 执行。
    """

    def __init__(
        self,
        settings: dict,
        palette: Palette,
        *,
        hotkey_factory=None,
        report_error=None,
        config_path=None,
        tray_icon_factory=None,
        index_service=None,
    ):
        self.settings = dict(settings)
        self.palette = palette
        self.queue = palette.events
        self._hotkey_factory = hotkey_factory or self._default_hotkey
        self._report_error = report_error or _report_error
        self._config_path = config_path
        self._tray_icon_factory = tray_icon_factory or self._default_icon
        if index_service is None:
            try:
                from .index_service import IndexService

                file_search = self.settings.get("file_search") or {}
                builtin = config.normalize_builtin_config(
                    file_search.get("builtin") if isinstance(file_search, dict) else None
                )
                index_service = IndexService(builtin, config.APP_DIR)
            except Exception:
                index_service = None
        self._index_service = index_service
        if index_service is not None:
            setter = getattr(palette, "set_index_service", None)
            if callable(setter):
                setter(index_service)
        self._tip_after_id = None
        self._last_index_scanning = False
        self._tray_retry_after_id = None
        self._tray_retry_index = 0
        self._tray_failure_warned = False
        self._probe_thread: threading.Thread | None = None
        activity_setter = getattr(palette, "set_index_activity_callback", None)
        if callable(activity_setter):
            activity_setter(self._on_palette_index_activity)

        self.hotkey = None
        self.paused = False
        self.hwnd = 0
        self.icon = 0
        self.tray_added = False
        self._taskbar_created = 0
        self._settings_dialog: SettingsDialog | None = None
        self._shut_down = False

        palette.register("exit", self.exit)
        palette.register("pause", self.pause)
        palette.register("resume", self.resume)
        palette.register("settings", self.open_settings)
        palette.register("toggle_autostart", self.toggle_autostart)
        palette.register("rebuild_index", self.rebuild_index)

    # ---- 构造辅助 ----

    def _default_hotkey(self, settings: dict) -> Hotkey:
        return Hotkey(
            settings["hotkey"],
            self.palette.notify,
            double_ctrl=bool(settings.get("double_ctrl", False)),
            double_ctrl_ms=int(settings.get("double_ctrl_ms", 350)),
        )

    def _current_dpi(self) -> int:
        from . import win32api as w

        _left, _top, _right, _bottom, dpi = w.monitor_at_point(*w.cursor_pos())
        return dpi if dpi > 0 else 96

    def _default_icon(self) -> int:
        from . import win32api as w

        size = max(8, int(round(16 * self._current_dpi() / 96.0)))
        icon = w.make_app_icon(size)
        if icon:
            return icon
        return w.load_default_icon()

    def _resolved_config_path(self):
        return self._config_path if self._config_path is not None else config.CONFIG_PATH

    def _file_search_mode(self) -> str:
        file_search = self.settings.get("file_search")
        if isinstance(file_search, dict):
            mode = file_search.get("mode")
            if mode in config.FILE_SEARCH_MODES:
                return str(mode)
        return "auto"

    def _everything_available(self) -> bool:
        try:
            return bool(EverythingClient(timeout_ms=200).is_available())
        except Exception:
            return False

    def _notify_ui(self, callback) -> None:
        """把回调投递到 Tk 线程（经 palette.notify）；无 notify 的测试替身直接执行。"""
        notify = getattr(self.palette, "notify", None)
        if callable(notify):
            try:
                notify(callback)
                return
            except TypeError:
                pass
        callback()

    def _start_everything_probe(self, service) -> None:
        """守护线程里探测 Everything；只在未运行时激活自建索引。"""

        def worker() -> None:
            try:
                # 不走 _everything_available 的吞异常版本，探测错误要能上报到界面。
                available = bool(EverythingClient(timeout_ms=200).is_available())
                if not available and not self._shut_down:
                    service.activate()
            except Exception as exc:
                message = f"启用文件索引失败：{exc}"
                self._notify_ui(lambda: self._report_error(message))
                return
            if not self._shut_down:
                self._notify_ui(self._refresh_tip)

        thread = threading.Thread(
            target=worker, name="oml-everything-probe", daemon=True
        )
        self._probe_thread = thread
        thread.start()

    def _start_index_service(self) -> None:
        service = self._index_service
        if service is None:
            return
        try:
            service.start()
        except Exception as exc:
            self._report_error(f"启动文件索引失败：{exc}")
            return
        mode = self._file_search_mode()
        if mode == "builtin":
            try:
                service.activate()
            except Exception as exc:
                self._report_error(f"启用文件索引失败：{exc}")
        elif mode == "auto":
            # Everything 探测可能阻塞：放到守护线程，成功与否都经 Tk 事件队列刷新。
            self._start_everything_probe(service)
        self._refresh_tip()

    def _tray_status(self):
        service = self._index_service
        if service is None:
            return None
        try:
            return service.status()
        except Exception:
            return None

    def _on_palette_index_activity(self, result) -> None:
        """面板收到自建索引用结果时，按扫描状态翻转刷新托盘提示。"""
        if getattr(result, "backend", "") != "builtin":
            return
        status = self._tray_status()
        if status is not None:
            scanning = bool(getattr(status, "scanning", False))
        else:
            scanning = bool(getattr(result, "partial", False))
        if scanning == self._last_index_scanning:
            return
        self._last_index_scanning = scanning
        self._refresh_tip()

    def _tray_tip(self) -> str:
        return tray_tip_text(self.paused, self._tray_status())

    def _index_status_text(self) -> str:
        """设置窗口用的一行自建索引状态。"""
        status = self._tray_status()
        if status is None:
            return "自建索引：未启用"
        entries = int(getattr(status, "entries", 0) or 0)
        if bool(getattr(status, "scanning", False)):
            return f"自建索引：扫描中 {entries:,} 项"
        if bool(getattr(status, "active", False)) or entries:
            return f"自建索引：{entries:,} 项"
        return "自建索引：未启用"

    def _cancel_tip_timer(self) -> None:
        after_id = self._tip_after_id
        self._tip_after_id = None
        if after_id is None:
            return
        root = getattr(self.palette, "root", None)
        cancel = getattr(root, "after_cancel", None)
        if callable(cancel):
            try:
                cancel(after_id)
            except Exception:
                pass

    def _schedule_tip_timer(self) -> None:
        if self.paused or not self.tray_added or not self.hwnd:
            return
        status = self._tray_status()
        if status is None or not bool(getattr(status, "scanning", False)):
            return
        root = getattr(self.palette, "root", None)
        after = getattr(root, "after", None)
        if not callable(after):
            return
        try:
            self._tip_after_id = after(1000, self._tip_tick)
        except Exception:
            self._tip_after_id = None

    def _tip_tick(self) -> None:
        self._tip_after_id = None
        self._refresh_tip()

    # ---- 窗口过程：只入队，不直接操作 Tk ----

    def _wnd_proc(self, hwnd, msg, wparam, lparam):
        from . import win32api as w

        if msg == w.WM_CONTROL:
            name = w.CONTROL_ACTIONS.get(int(wparam))
            if name:
                self.queue.put(name)
            return 0
        if msg == w.WM_TRAY:
            code = int(lparam) & 0xFFFF
            if code == w.WM_LBUTTONUP:
                self.queue.put("toggle")
            elif code in (w.WM_RBUTTONUP, w.WM_CONTEXTMENU):
                self.queue.put(self._show_tray_menu)
            return 0
        if self._taskbar_created and msg == self._taskbar_created:
            self.tray_added = False
            self.queue.put(self._add_tray)
            return 0
        if msg == w.WM_DESTROY:
            return 0
        return None

    # ---- 托盘 ----

    def _start_tray(self) -> None:
        """启动时尝试添加托盘图标；失败则经 Tk after 有限次退避重试。"""
        self._cancel_tray_retry()
        self._tray_retry_index = 0
        self._tray_failure_warned = False
        if self._add_tray():
            return
        self._schedule_tray_retry()

    def _cancel_tray_retry(self) -> None:
        after_id = getattr(self, "_tray_retry_after_id", None)
        self._tray_retry_after_id = None
        if after_id is None:
            return
        root = getattr(self.palette, "root", None)
        cancel = getattr(root, "after_cancel", None)
        if callable(cancel):
            try:
                cancel(after_id)
            except Exception:
                pass

    def _schedule_tray_retry(self) -> None:
        if self._shut_down or self.tray_added or self._tray_failure_warned:
            return
        if self._tray_retry_index >= len(TRAY_RETRY_DELAYS_MS):
            self._warn_tray_failed()
            return
        delay = TRAY_RETRY_DELAYS_MS[self._tray_retry_index]
        self._tray_retry_index += 1
        root = getattr(self.palette, "root", None)
        after = getattr(root, "after", None)
        if not callable(after):
            self._warn_tray_failed()
            return
        try:
            self._tray_retry_after_id = after(delay, self._retry_add_tray)
        except Exception:
            self._tray_retry_after_id = None
            self._warn_tray_failed()

    def _retry_add_tray(self) -> None:
        self._tray_retry_after_id = None
        if self._shut_down or self.tray_added:
            return
        if self._add_tray():
            self._tray_retry_index = 0
            return
        self._schedule_tray_retry()

    def _warn_tray_failed(self) -> None:
        if self._tray_failure_warned or self.tray_added or self._shut_down:
            return
        self._tray_failure_warned = True
        self._report_error(TRAY_FAILURE_MESSAGE)

    def _add_tray(self) -> bool:
        from . import win32api as w

        if not self.hwnd:
            return False
        if not self.icon:
            try:
                self.icon = self._tray_icon_factory()
            except Exception as exc:
                self._report_error(f"生成托盘图标失败，使用默认图标：{exc}")
                self.icon = w.load_default_icon()
        tip = self._tray_tip()
        ok = bool(w.tray_add(self.hwnd, w.WM_TRAY, self.icon, tip))
        self.tray_added = ok
        if sys.stderr is not None:
            print(f"Shell_NotifyIconW(NIM_ADD) returned {int(ok)}", file=sys.stderr)
        if ok:
            self._schedule_tip_timer()
        return ok

    def _refresh_tip(self) -> None:
        from . import win32api as w

        self._cancel_tip_timer()
        tip = self._tray_tip()
        if self.hwnd and self.tray_added:
            w.tray_update_tip(tip)
        self._schedule_tip_timer()

    def _show_tray_menu(self) -> None:
        from . import win32api as w

        paused = self.paused
        items = [
            (w.ACTION_TOGGLE, "唤出面板", False),
            (w.ACTION_RESUME if paused else w.ACTION_PAUSE,
             "恢复热键" if paused else "暂停热键", False),
            (w.ACTION_TOGGLE_AUTOSTART, "开机自启", autostart.get_autostart() is not None),
            None,
            (w.ACTION_SETTINGS, "设置…", False),
        ]
        if self._file_search_mode() != "everything":
            items.append((w.ACTION_REBUILD_INDEX, "重建文件索引", False))
        items.append((w.ACTION_EXIT, "退出", False))
        selected = w.show_tray_menu(self.hwnd, items)
        name = w.MENU_ACTIONS.get(selected)
        if name:
            self.queue.put(name)

    def rebuild_index(self) -> None:
        """托盘动作：立即触发一次非破坏性的全量索引重建。"""
        service = self._index_service
        if service is None:
            return
        try:
            service.rebuild()
        except Exception as exc:
            self._report_error(f"重建文件索引失败：{exc}")
            return
        self._refresh_tip()

    def toggle_autostart(self) -> None:
        """托盘菜单勾选「开机自启」：用户主动点击时才读写真实 Run 键。"""
        try:
            enabled = autostart.get_autostart() is None
            autostart.set_autostart(enabled)
        except OSError as exc:
            self._report_error(f"更新开机自启失败：{exc}")

    # ---- 热键线程 ----

    @staticmethod
    def _join_hotkey(hotkey) -> None:
        join = getattr(hotkey, "join", None)
        if callable(join):
            try:
                join(timeout=2.0)
            except RuntimeError:
                pass

    def _hotkey_error_text(self, reason: str, settings: dict | None = None) -> str:
        settings = self.settings if settings is None else settings
        return (
            f"{reason}；热键 {settings.get('hotkey', '')}；"
            f"配置文件：{self._resolved_config_path()}；"
            "可能被其他程序占用，或已有 oh-my-listary 实例在运行"
        )

    def _start_hotkey(self, settings: dict) -> str | None:
        hotkey = self._hotkey_factory(settings)
        hotkey.start()
        if not hotkey.wait_ready(5.0):
            hotkey.stop()
            self._join_hotkey(hotkey)
            return self._hotkey_error_text("热键注册线程未能在 5 秒内就绪", settings)
        if hotkey.error:
            error_text = hotkey.error
            hotkey.stop()
            self._join_hotkey(hotkey)
            return self._hotkey_error_text(f"热键注册失败：{error_text}", settings)
        self.hotkey = hotkey
        return None

    def _stop_hotkey(self) -> None:
        hotkey = self.hotkey
        if hotkey is not None:
            self.hotkey = None
            hotkey.stop()
            self._join_hotkey(hotkey)

    def pause(self) -> None:
        if self.paused:
            return
        self.paused = True
        self._stop_hotkey()
        self._refresh_tip()

    def resume(self) -> None:
        if not self.paused:
            return
        error = self._start_hotkey(self.settings)
        if error:
            self._report_error(error)
            return
        self.paused = False
        self._refresh_tip()

    # ---- 设置窗口 ----

    def open_settings(self) -> None:
        if self._settings_dialog is not None and self._settings_dialog.exists():
            self._settings_dialog.focus()
            return
        self._settings_dialog = SettingsDialog(
            self.palette.root,
            self.settings,
            self.save_settings,
            on_close=self._settings_closed,
            index_status=self._index_status_text,
            on_rebuild_index=self.rebuild_index,
        )

    def _settings_closed(self) -> None:
        self._settings_dialog = None

    def _apply_file_search_changes(self, old_settings: dict, new_settings: dict) -> None:
        service = self._index_service
        if service is None:
            return
        old_fs = old_settings.get("file_search")
        old_fs = old_fs if isinstance(old_fs, dict) else {}
        new_fs = new_settings.get("file_search")
        new_fs = new_fs if isinstance(new_fs, dict) else {}
        old_builtin = config.normalize_builtin_config(old_fs.get("builtin"))
        new_builtin = config.normalize_builtin_config(new_fs.get("builtin"))
        try:
            if new_builtin != old_builtin:
                service.reconfigure(new_builtin)
        except Exception as exc:
            self._report_error(f"更新文件索引设置失败：{exc}")
        old_mode = old_fs.get("mode", "auto")
        new_mode = new_fs.get("mode", "auto")
        if new_mode != old_mode:
            try:
                if new_mode == "builtin":
                    service.activate()
                elif new_mode == "everything":
                    service.deactivate()
                elif self._everything_available():
                    service.deactivate()
                else:
                    service.activate()
            except Exception as exc:
                self._report_error(f"切换文件搜索模式失败：{exc}")
        self._refresh_tip()

    def save_settings(self, new_settings: dict) -> str | None:
        """保存设置：原子写配置 → 立即套用外观 → 重启热键 → 应用文件搜索设置。"""
        old = dict(self.settings)
        path = self._resolved_config_path()
        try:
            config.write_config_atomic(new_settings, path)
        except OSError as exc:
            return f"保存配置失败：{exc}"
        try:
            self.palette.apply_settings(new_settings)
        except Exception as exc:
            self._rollback_config(old, path)
            return f"应用外观设置失败：{exc}"
        if self.paused:
            # 暂停状态下不启动热键，待恢复时再用新配置注册。
            self.settings = dict(new_settings)
            self._apply_file_search_changes(old, new_settings)
            return None
        self._stop_hotkey()
        error = self._start_hotkey(new_settings)
        if error is None:
            self.settings = dict(new_settings)
            self._apply_file_search_changes(old, new_settings)
            return None
        self._rollback_config(old, path)
        try:
            self.palette.apply_settings(old)
        except Exception as exc:
            error += f"；恢复外观设置失败：{exc}"
        restore_error = self._start_hotkey(old)
        if restore_error:
            error += f"；恢复原热键失败：{restore_error}"
        return error

    @staticmethod
    def _rollback_config(old: dict, path) -> None:
        try:
            config.write_config_atomic(old, path)
        except OSError:
            return

    # ---- 生命周期 ----

    def start(self) -> str | None:
        from . import win32api as w

        self._taskbar_created = w.register_window_message("TaskbarCreated")
        self.hwnd = w.create_control_window(w.CONTROL_CLASS, w.CONTROL_TITLE, self._wnd_proc)
        if not self.hwnd:
            return "无法创建隐藏控制窗口"
        self._start_tray()
        # 热键优先注册，避免 Everything 探测阻塞导致全局热键迟迟不可用。
        error = self._start_hotkey(self.settings)
        if error:
            return error
        self._start_index_service()
        return None

    def exit(self) -> None:
        self.palette.quit()

    def shutdown(self) -> None:
        from . import win32api as w

        if self._shut_down:
            return
        self._shut_down = True
        self._cancel_tip_timer()
        self._cancel_tray_retry()
        self._stop_hotkey()
        if self._index_service is not None:
            try:
                self._index_service.shutdown()
            except Exception:
                pass
        if self._settings_dialog is not None:
            self._settings_dialog.close()
        if self.tray_added:
            w.tray_remove()
            self.tray_added = False
        if self.hwnd:
            w.destroy_window(self.hwnd)
            self.hwnd = 0


def _cmd_list(args: argparse.Namespace) -> int:
    items = collect_windows()
    ranked = rank_windows(args.query, items, limit=args.limit)
    if not ranked:
        print("no matching window")
        return 1
    for item, score in ranked:
        print(f"{score:>5}  {item.title}  [{item.exe_name}]  hwnd={item.hwnd} pid={item.pid}")
    return 0


def _cmd_jump(args: argparse.Namespace) -> int:
    ranked = rank_windows(args.query, collect_windows(), limit=1)
    if not ranked:
        print("no matching window", file=sys.stderr)
        return 1
    from . import win32api as w
    item = ranked[0][0]
    ok = w.force_foreground(item.hwnd)
    config.record_use(f"{item.exe_name}|{item.title}")
    print(f"jumped to: {item.title} (foreground={'ok' if ok else 'requested'})")
    return 0


def _cmd_locate(args: argparse.Namespace) -> int:
    ranked = rank_windows(args.query, collect_windows(), limit=1)
    if not ranked:
        print("no matching window", file=sys.stderr)
        return 1
    from . import win32api as w
    item = ranked[0][0]
    w.flash_window(item.hwnd)
    if item.exe_path:
        w.reveal_in_explorer(item.exe_path)
    config.record_use(f"{item.exe_name}|{item.title}")
    print(f"located: {item.title}  exe={item.exe_path}")
    return 0


def _cmd_run(_args: argparse.Namespace) -> int:
    from . import win32api as w

    if not w.acquire_single_instance_lock(SINGLE_INSTANCE_MUTEX):
        # 第二个实例：若已有实例的控制窗口在，就向它发「切换面板」。
        w.post_control_action(w.ACTION_TOGGLE)
        # 单实例冲突只写 stderr，不弹窗（pythonw 下 stderr 可能为 None）。
        if sys.stderr is not None:
            try:
                print("oh-my-listary 已在运行", file=sys.stderr)
            except Exception:
                pass
        return 3
    palette = None
    controller = None

    def cleanup() -> None:
        if controller is not None:
            try:
                controller.shutdown()
            except Exception:
                pass
        if palette is not None:
            try:
                root = getattr(palette, "root", None)
                if root is not None:
                    root.destroy()
            except Exception:
                pass

    try:
        w.enable_dpi_awareness()
        settings = config.load_config()
        palette = Palette(settings)
        controller = AppController(settings, palette)
        error = controller.start()
    except Exception:
        failure_text = traceback.format_exc()
        cleanup()
        show_startup_error(failure_text)
        return 1
    if error:
        _report_error(error)
        cleanup()
        return 2
    if sys.stderr is not None:
        print(
            f"oh-my-listary running; hotkey {settings['hotkey']} toggles the palette",
            file=sys.stderr,
        )
    try:
        palette.run()
    finally:
        controller.shutdown()
    return 0


def _cmd_start(_args: argparse.Namespace) -> int:
    return launcher.launch_detached()


def _cmd_quit(_args: argparse.Namespace) -> int:
    from . import win32api as w

    hwnd = w.find_control_window()
    if not hwnd or not w.post_control_action(w.ACTION_EXIT):
        print("oh-my-listary 未在运行", file=sys.stderr)
        return 1
    return 0


def _cmd_restart(_args: argparse.Namespace) -> int:
    from . import win32api as w

    hwnd = w.find_control_window()
    if not hwnd or not w.post_control_action(w.ACTION_EXIT):
        print("oh-my-listary 未在运行，无法重启", file=sys.stderr)
        return 1
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        if not w.find_control_window() and not w.single_instance_alive(
            SINGLE_INSTANCE_MUTEX
        ):
            return launcher.launch_detached()
        time.sleep(0.05)
    print("等待旧的 oh-my-listary 实例退出超时", file=sys.stderr)
    return 1


def _cmd_status(_args: argparse.Namespace) -> int:
    from . import win32api as w

    if w.find_control_window():
        print("oh-my-listary 正在运行")
        return 0
    print("oh-my-listary 未在运行")
    return 1


def _cmd_install(_args: argparse.Namespace) -> int:
    command = autostart.build_autostart_command()
    autostart.set_autostart(True)
    print(f"已设置开机自启：{autostart.RUN_KEY}\\{autostart.RUN_VALUE} = {command}")
    return 0


def _cmd_uninstall(_args: argparse.Namespace) -> int:
    if autostart.set_autostart(False):
        print(f"已取消开机自启：{autostart.RUN_KEY}\\{autostart.RUN_VALUE}")
        return 0
    print("未设置开机自启，无需取消")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="oml",
        description="快速查找、定位并跳转到已打开的窗口（开源 Listary 风格快速切换工具）。",
    )
    sub = parser.add_subparsers(dest="command")

    run = sub.add_parser("run", help="在后台常驻运行并注册全局热键（默认命令）")
    run.set_defaults(func=_cmd_run)

    start = sub.add_parser("start", help="以无控制台方式在后台启动常驻实例")
    start.set_defaults(func=_cmd_start)

    quit_cmd = sub.add_parser("quit", help="让正在运行的常驻实例退出")
    quit_cmd.set_defaults(func=_cmd_quit)

    restart = sub.add_parser("restart", help="重启正在运行的常驻实例")
    restart.set_defaults(func=_cmd_restart)

    status = sub.add_parser("status", help="查看常驻实例是否正在运行")
    status.set_defaults(func=_cmd_status)

    listing = sub.add_parser("list", help="列出与模糊查询匹配的打开窗口")
    listing.add_argument("query", nargs="?", default="")
    listing.add_argument("--limit", type=int, default=20)
    listing.set_defaults(func=_cmd_list)

    jump = sub.add_parser("jump", help="跳转到最匹配的打开窗口")
    jump.add_argument("query")
    jump.set_defaults(func=_cmd_jump)

    locate = sub.add_parser("locate", help="闪烁并定位最匹配窗口对应的可执行文件")
    locate.add_argument("query")
    locate.set_defaults(func=_cmd_locate)

    install = sub.add_parser("install", help="设置当前用户登录后自动启动 oh-my-listary")
    install.set_defaults(func=_cmd_install)

    uninstall = sub.add_parser("uninstall", help="取消当前用户的开机自启设置")
    uninstall.set_defaults(func=_cmd_uninstall)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.command is None:
        args = parser.parse_args(["run"])
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
