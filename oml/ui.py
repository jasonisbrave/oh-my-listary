"""The search palette: a borderless always-on-top tkinter window.

Space is intentionally left as ordinary text input in the search box, so
QuickLook keeps its Space-to-preview behavior everywhere outside the palette
and the palette itself never consumes Space as a commit key.
"""

from __future__ import annotations

import os
import queue
import sys
import time
import tkinter as tk
import traceback
from tkinter import ttk

from . import config, win32api as w
from .config import FILE_SEARCH_DEFAULTS, FILE_SEARCH_MAX_RANGE, FILE_SEARCH_MODES
from .everything import FileHit
from .filesearch import (
    FileResultTracker,
    FileSearchResult,
    FileSearchWorker,
    format_file_row,
)
from .search import rank_windows
from .windows import WindowItem, collect_windows

# 面板高度（逻辑像素，按显示器 DPI 缩放）。
LOGICAL_HEIGHT = 420
LIST_FONT_PT = 11
STATUS_FONT_PT = 9

STATUS_HINT = "type to filter  |  up/down select  |  enter jump  |  ctrl+enter locate  |  esc close"
GROUP_COLOR = "#8a8a96"
FILE_SEARCH_DELAY_MS = 150
FOCUS_RETRY_DELAYS_MS = (70, 180)
FILE_ERROR_BOX_COOLDOWN = 3.0


class Palette:
    def __init__(
        self,
        settings: dict,
        *,
        index_service=None,
        on_index_activity=None,
        on_error=None,
    ):
        self.settings = self._copy_settings(settings)
        self._on_error = on_error
        self._last_error_box_at = float("-inf")
        self.events: queue.Queue = queue.Queue()
        self.handlers: dict[str, object] = {}
        self.selection = 0
        self.visible = False
        self._shown_at = 0.0
        self._focus_attempt = 0
        self._closing = False
        self._dpi = 96
        self._last_pos = (0, 0)

        # 结果行状态：entries 只存可选项，rows/row_entry 对应 Listbox 的每一行；
        # 组标题、占位提示的 row_entry 为 None，键盘上下移动会自动跳过。
        self._window_matches: list[WindowItem] = []
        self._entries: list[tuple[str, object]] = []
        self._rows: list[str] = []
        self._row_entry: list[int | None] = []
        self._row_gray: list[bool] = []
        self._entry_rows: list[int] = []
        self._tracker = FileResultTracker()
        self._searching = False
        self._file_worker = FileSearchWorker(self.post)
        self._on_index_activity = on_index_activity
        if index_service is not None:
            self._file_worker.set_index_service(index_service)
        self._file_worker.start()

        self.root = tk.Tk()
        self.root.withdraw()
        self.root.overrideredirect(True)
        self.root.attributes("-topmost", bool(settings.get("topmost", True)))
        self.root.resizable(False, False)
        self.root.configure(bg="#1e1e24")

        self.frame = tk.Frame(self.root, bg="#1e1e24")
        self.frame.pack(fill="both", expand=True, padx=2, pady=2)

        entry_font = ("Microsoft YaHei UI", int(settings.get("font_size", 14)))
        self.query = tk.StringVar()
        self.entry = tk.Entry(
            self.frame,
            textvariable=self.query,
            font=entry_font,
            bg="#2b2b33",
            fg="#f2f2f5",
            insertbackground="#f2f2f5",
            relief="flat",
            bd=0,
        )
        self.entry.pack(fill="x", padx=10, pady=(10, 6), ipady=6)
        self.entry.focus_set()

        self.list_frame = tk.Frame(self.frame, bg="#1e1e24")
        self.list_frame.pack(fill="both", expand=True, padx=10, pady=(0, 6))

        self.listbox = tk.Listbox(
            self.list_frame,
            font=("Microsoft YaHei UI", LIST_FONT_PT),
            bg="#25252d",
            fg="#e6e6ec",
            selectbackground="#3a6ea5",
            selectforeground="#ffffff",
            activestyle="none",
            relief="flat",
            bd=0,
            highlightthickness=0,
        )
        self.scrollbar = ttk.Scrollbar(self.list_frame, orient="vertical", command=self.listbox.yview)
        self.listbox.configure(yscrollcommand=self.scrollbar.set)
        self.scrollbar.pack(side="right", fill="y")
        self.listbox.pack(side="left", fill="both", expand=True)

        self.status = tk.Label(
            self.frame,
            text=STATUS_HINT,
            font=("Microsoft YaHei UI", STATUS_FONT_PT),
            bg="#1e1e24",
            fg=GROUP_COLOR,
            anchor="w",
        )
        self.status.pack(fill="x", padx=12, pady=(0, 8))

        self.query.trace_add("write", lambda *_args: self.refresh())
        self.entry.bind("<Up>", lambda _e: self.move(-1))
        self.entry.bind("<Down>", lambda _e: self.move(1))
        self.entry.bind("<Return>", self.on_enter)
        self.entry.bind("<Escape>", lambda _e: self.hide())
        self.listbox.bind("<ButtonRelease-1>", self.on_click)
        self.root.bind("<FocusOut>", self._on_focus_out)

        self._apply_metrics(w.cursor_pos())

    # ---- 高 DPI 与多屏定位 ----

    def _font(self, pt: float) -> tuple[str, int]:
        """逻辑磅值换算为 Tk 像素字号（负数表示像素），DPI 感知后不依赖 Tk 隐式缩放。"""
        pixels = max(1, int(round(pt * self._dpi / 72.0)))
        return ("Microsoft YaHei UI", -pixels)

    def _apply_metrics(self, point: tuple[int, int]) -> None:
        self._last_pos = (int(point[0]), int(point[1]))
        left, top, right, bottom, dpi = w.monitor_at_point(*self._last_pos)
        self._dpi = dpi if dpi > 0 else 96
        scale = self._dpi / 96.0

        def sp(value: float) -> int:
            return max(1, int(round(value * scale)))

        self.entry.configure(font=self._font(int(self.settings.get("font_size", 14))))
        self.listbox.configure(font=self._font(LIST_FONT_PT))
        self.status.configure(font=self._font(STATUS_FONT_PT))
        self.frame.pack_configure(padx=sp(2), pady=sp(2))
        self.entry.pack_configure(padx=sp(10), pady=(sp(10), sp(6)), ipady=sp(6))
        self.list_frame.pack_configure(padx=sp(10), pady=(0, sp(6)))
        self.status.pack_configure(padx=sp(12), pady=(0, sp(8)))

        work_w = max(1, right - left)
        work_h = max(1, bottom - top)
        width = min(sp(int(self.settings.get("width", 720))), work_w)
        height = min(sp(LOGICAL_HEIGHT), work_h)
        x = left + max(0, (work_w - width) // 2)
        y = top + max(sp(40), int(work_h * 0.18))
        if y + height > bottom:
            y = max(top, bottom - height)
        self.root.geometry(f"{width}x{height}+{x}+{y}")

    @staticmethod
    def _copy_settings(settings: dict) -> dict:
        copied = dict(settings)
        nested = copied.get("file_search")
        if isinstance(nested, dict):
            copied["file_search"] = dict(nested)
        return copied

    def apply_settings(self, settings: dict) -> None:
        """应用新配置：窗口置顶、宽度、字体等立即生效。"""
        self.settings = self._copy_settings(settings)
        self.root.attributes("-topmost", bool(self.settings.get("topmost", True)))
        self._apply_metrics(self._last_pos)
        self.refresh()

    # ---- 事件与动作 ----

    def register(self, name: str, handler) -> None:
        self.handlers[name] = handler

    def set_index_service(self, index_service) -> None:
        """接入（或替换）自建索引服务，供后续文件查询使用。"""
        self._file_worker.set_index_service(index_service)

    def set_index_activity_callback(self, callback) -> None:
        """设置自建索引活动回调；收到 builtin 后端结果时调用。"""
        self._on_index_activity = callback

    def post(self, event) -> None:
        self.events.put(event)

    def notify(self, callback=None) -> None:
        """热键回调（无参数）投递「toggle」；传入 callable 时在 Tk 线程执行它。"""
        if callable(callback):
            self.events.put(callback)
        else:
            self.events.put("toggle")

    def show(self) -> None:
        self._apply_metrics(w.cursor_pos())
        self.query.set("")
        self.selection = 0
        self.refresh()
        self.root.deiconify()
        self.root.lift()
        self.visible = True
        self._shown_at = time.monotonic()
        self.entry.focus_set()
        self._focus_attempt = 0
        self._ensure_foreground()

    def _ensure_foreground(self) -> None:
        """双击 Ctrl 来自键盘钩子，系统不会像热键那样自动把前台交给我们。

        面板只在屏幕上置顶、没被激活时，按键会全部进到原来的窗口。
        窗口刚显示时可能还没准备好被激活，所以没切过去就稍后重试两次。
        """
        if not self.visible:
            return
        try:
            ok = w.activate_window(w.top_level_hwnd(self.root.winfo_id()))
        except Exception as exc:
            self._report_pump_error(exc)
            return
        if ok or self._focus_attempt >= len(FOCUS_RETRY_DELAYS_MS):
            return
        delay = FOCUS_RETRY_DELAYS_MS[self._focus_attempt]
        self._focus_attempt += 1
        self.root.after(delay, self._ensure_foreground)

    def hide(self) -> None:
        self.visible = False
        self._searching = False
        self._tracker.invalidate()
        self.root.withdraw()

    def quit(self) -> None:
        """请求主循环退出：设置好标记后 mainloop 返回，由 run() 销毁 Tk。"""
        if self._closing:
            return
        self._closing = True
        self._file_worker.stop()
        self.hide()
        self.root.quit()

    # ---- 文件搜索配置与状态 ----

    def _file_search_settings(self) -> dict:
        raw = self.settings.get("file_search")
        mode = FILE_SEARCH_DEFAULTS["mode"]
        max_results = FILE_SEARCH_DEFAULTS["max_results"]
        if isinstance(raw, dict):
            if raw.get("mode") in FILE_SEARCH_MODES:
                mode = raw["mode"]
            value = raw.get("max_results")
            low, high = FILE_SEARCH_MAX_RANGE
            if isinstance(value, int) and not isinstance(value, bool):
                if low <= value <= high:
                    max_results = value
        return {"mode": mode, "max_results": max_results}

    def _show_searching(self, seq: int) -> None:
        """超过 150ms 仍无结果时，在文件组位置显示「搜索中…」。"""
        if not self.visible or seq != self._tracker.seq:
            return
        if self._tracker.result is not None:
            return
        self._searching = True
        self._compose_and_render()

    def _handle_file_result(self, result: FileSearchResult) -> None:
        if not self._tracker.offer(result):
            return
        self._searching = False
        if result.backend == "builtin":
            callback = self._on_index_activity
            if callable(callback):
                callback(result)
        self._compose_and_render()

    def refresh(self) -> None:
        self._set_status(STATUS_HINT)
        text = self.query.get()
        limit = int(self.settings.get("max_results", 12))
        exclude = {self.root.winfo_id()} if self.visible else set()
        windows = collect_windows(exclude)
        recency = config.load_recency()
        scored = rank_windows(text, windows, limit=max(limit * 3, 40))
        scored.sort(
            key=lambda pair: (
                -pair[1] - min(recency.get(f"{pair[0].exe_name}|{pair[0].title}", 0), 50),
                pair[0].title.lower(),
            )
        )
        self._window_matches = [item for item, _score in scored[:limit]]

        file_settings = self._file_search_settings()
        self._searching = False
        seq = self._tracker.next_query()
        if self.visible and text.strip():
            self._file_worker.submit(
                seq, text, file_settings["mode"], file_settings["max_results"]
            )
            self.root.after(
                FILE_SEARCH_DELAY_MS, lambda seq=seq: self._show_searching(seq)
            )
        self._compose_and_render()

    def _compose_rows(self) -> None:
        entries: list[tuple[str, object]] = []
        rows: list[str] = []
        row_entry: list[int | None] = []
        row_gray: list[bool] = []
        entry_rows: list[int] = []

        def add_blank(text: str) -> None:
            rows.append(text)
            row_entry.append(None)
            row_gray.append(True)

        def add_entry(kind: str, payload: object, text: str) -> None:
            entry_index = len(entries)
            entries.append((kind, payload))
            row_index = len(rows)
            rows.append(text)
            row_entry.append(entry_index)
            row_gray.append(False)
            entry_rows.append(row_index)

        windows = self._window_matches
        if windows:
            add_blank(f"窗口 ({len(windows)})")
            show_process = bool(self.settings.get("show_process", True))
            for item in windows:
                label = item.label if show_process else item.title
                add_entry("window", item, label)

        result = self._tracker.result
        hits: tuple[FileHit, ...] = ()
        partial = False
        if result is not None and result.status == "ok":
            hits = result.hits
            partial = bool(result.partial)
        file_mode = self._file_search_settings()["mode"]
        if hits or partial:
            if partial:
                add_blank(f"文件 ({len(hits)}，索引中)")
            else:
                add_blank(f"文件 ({len(hits)})")
            for hit in hits:
                add_entry("file", hit, format_file_row(hit))
        elif result is not None and result.status == "error":
            add_blank("文件：搜索失败")
        elif (
            result is not None
            and result.status == "unavailable"
            and file_mode in ("builtin", "auto")
        ):
            add_blank("文件：自建索引不可用")
        elif result is None and self._searching:
            add_blank("文件：搜索中…")
        if not rows:
            add_blank("no matching window")

        self._entries = entries
        self._rows = rows
        self._row_entry = row_entry
        self._row_gray = row_gray
        self._entry_rows = entry_rows

    def _compose_and_render(self) -> None:
        self._compose_rows()
        self.listbox.delete(0, "end")
        for text in self._rows:
            self.listbox.insert("end", text)
        for index, gray in enumerate(self._row_gray):
            if gray:
                self.listbox.itemconfig(
                    index,
                    foreground=GROUP_COLOR,
                    selectbackground="#25252d",
                    selectforeground=GROUP_COLOR,
                )
            else:
                self.listbox.itemconfig(
                    index,
                    foreground="#e6e6ec",
                    selectbackground="#3a6ea5",
                    selectforeground="#ffffff",
                )
        if self._entries:
            self.selection = max(0, min(self.selection, len(self._entries) - 1))
            self._select_row()
        else:
            self.selection = 0
            self.listbox.selection_clear(0, "end")

    def _select_row(self) -> None:
        if not self._entries or not self._entry_rows:
            self.listbox.selection_clear(0, "end")
            return
        self.selection = max(0, min(self.selection, len(self._entries) - 1))
        row = self._entry_rows[self.selection]
        self.listbox.selection_clear(0, "end")
        self.listbox.selection_set(row)
        self.listbox.activate(row)
        self.listbox.see(row)

    def _set_status(self, text: str) -> None:
        self.status.configure(text=text)

    # ---- 选择、点击与执行 ----

    def move(self, delta: int) -> None:
        if not self._entries:
            return
        self.selection = (self.selection + delta) % len(self._entries)
        self._select_row()

    def current_entry(self) -> tuple[str, object] | None:
        if not self._entries:
            return None
        self.selection = max(0, min(self.selection, len(self._entries) - 1))
        return self._entries[self.selection]

    def on_click(self, _event=None) -> None:
        selected = self.listbox.curselection()
        if not selected:
            return
        row = int(selected[0])
        if row < 0 or row >= len(self._row_entry):
            return
        entry_index = self._row_entry[row]
        if entry_index is None or entry_index >= len(self._entries):
            # 点击了组标题或占位提示：恢复当前可选项。
            self._select_row()
            return
        self.selection = entry_index
        self.on_enter()

    def current_item(self) -> WindowItem | None:
        entry = self.current_entry()
        if entry is None or entry[0] != "window":
            return None
        return entry[1]  # type: ignore[return-value]

    def on_enter(self, event=None) -> str:
        entry = self.current_entry()
        if entry is None:
            return "break"
        ctrl_down = bool(getattr(event, "state", 0) & 0x0004) if event is not None else False
        kind, payload = entry
        if kind == "file":
            if ctrl_down:
                self.locate_file(payload)  # type: ignore[arg-type]
            else:
                self.open_file(payload)  # type: ignore[arg-type]
        else:
            if ctrl_down:
                self.locate()
            else:
                self.jump()
        return "break"

    def jump(self) -> None:
        item = self.current_item()
        if item is None:
            return
        self.hide()
        self.root.after(50, lambda: w.force_foreground(item.hwnd))
        config.record_use(f"{item.exe_name}|{item.title}")

    def locate(self) -> None:
        item = self.current_item()
        if item is None:
            return
        self.hide()
        w.flash_window(item.hwnd)
        if item.exe_path:
            w.reveal_in_explorer(item.exe_path)
        config.record_use(f"{item.exe_name}|{item.title}")

    def _notify_file_error(self, message: str) -> None:
        """文件打开/定位失败：更新状态栏并用系统错误框提示（带节流）。"""
        self._set_status(message)
        now = time.monotonic()
        last = getattr(self, "_last_error_box_at", float("-inf"))
        if now - last < FILE_ERROR_BOX_COOLDOWN:
            return
        self._last_error_box_at = now
        try:
            w.message_box(message)
        except Exception:
            pass

    def open_file(self, hit: FileHit) -> None:
        if not hit.path or not os.path.exists(hit.path):
            self._notify_file_error(f"文件不存在：{hit.path}")
            return
        self.hide()
        try:
            os.startfile(hit.path)
        except OSError as exc:
            self._notify_file_error(f"无法打开文件：{hit.path}\n{exc}")

    def locate_file(self, hit: FileHit) -> None:
        if not hit.path or not os.path.exists(hit.path):
            self._notify_file_error(f"路径已不存在：{hit.path}")
            return
        self.hide()
        try:
            ok = bool(w.reveal_in_explorer(hit.path))
        except Exception as exc:
            self._notify_file_error(f"无法定位文件：{hit.path}\n{exc}")
            return
        if not ok:
            self._notify_file_error(f"无法定位文件：{hit.path}")

    def _on_focus_out(self, _event=None) -> None:
        if not self.visible:
            return
        if time.monotonic() - self._shown_at < 0.3:
            return
        self.root.after(120, self._check_focus_lost)

    def _check_focus_lost(self) -> None:
        if not self.visible:
            return
        focused = self.root.focus_get()
        if focused is None:
            self.hide()
            return
        try:
            inside = str(focused) == str(self.root) or str(focused).startswith(str(self.root) + ".")
        except Exception:
            inside = False
        if not inside:
            self.hide()

    def _report_pump_error(self, exc: BaseException) -> None:
        handler = getattr(self, "_on_error", None)
        if callable(handler):
            try:
                handler(exc)
                return
            except Exception:
                pass
        if sys.stderr is not None:
            try:
                traceback.print_exception(
                    type(exc), exc, exc.__traceback__, file=sys.stderr
                )
            except Exception:
                pass

    def pump(self) -> None:
        try:
            while True:
                try:
                    event = self.events.get_nowait()
                except queue.Empty:
                    break
                try:
                    if event == "toggle":
                        if self.visible:
                            self.hide()
                        else:
                            self.show()
                    elif isinstance(event, str) and event in self.handlers:
                        self.handlers[event]()
                    elif isinstance(event, FileSearchResult):
                        self._handle_file_result(event)
                    elif callable(event):
                        event()
                except Exception as exc:
                    self._report_pump_error(exc)
                if self._closing:
                    return
        finally:
            if not self._closing:
                self.root.after(40, self.pump)

    def run(self) -> None:
        config.ensure_config_template()
        self.root.after(40, self.pump)
        try:
            self.root.mainloop()
        finally:
            self._file_worker.stop()
            try:
                self.root.destroy()
            except tk.TclError:
                pass
