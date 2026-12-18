"""设置窗口（Tk Toplevel）：表单、行内校验与保存回调。

纯界面层：校验/映射交给 settings_form，保存与重启热键由 AppController 负责。
"""

from __future__ import annotations

import tkinter as tk

from . import everything
from . import win32api as w
from .config import FILE_SEARCH_DEFAULTS, FILE_SEARCH_MODES, normalize_builtin_config
from .settings_form import validate_settings_input

BG = "#1e1e24"
FG = "#f2f2f5"
FIELD_BG = "#2b2b33"
HINT_FG = "#8a8a96"
ERROR_FG = "#ff7b72"

FILE_SEARCH_MODE_CHOICES = (
    ("auto", "自动"),
    ("everything", "仅 Everything"),
    ("builtin", "仅自建索引"),
)


class SettingsDialog:
    def __init__(
        self,
        parent: tk.Misc,
        settings: dict,
        on_save,
        on_close=None,
        everything_status=None,
        index_status=None,
        on_rebuild_index=None,
        rebuild_index=None,
    ):
        self.on_save = on_save
        self.on_close = on_close
        self._index_status = index_status
        self._on_rebuild_index = (
            on_rebuild_index if on_rebuild_index is not None else rebuild_index
        )
        self._closed = False

        point = w.cursor_pos()
        left, top, right, bottom, dpi = w.monitor_at_point(*point)
        scale = (dpi if dpi > 0 else 96) / 96.0

        def sp(value: float) -> int:
            return max(1, int(round(value * scale)))

        def font(pt: float):
            return ("Microsoft YaHei UI", -max(1, int(round(pt * dpi / 72.0))))

        self.win = tk.Toplevel(parent)
        self.win.title("oh-my-listary 设置")
        self.win.configure(bg=BG)
        self.win.resizable(False, False)
        width = sp(430)
        work_w = max(1, right - left)
        work_h = max(1, bottom - top)
        # 内容较多，使用可滚动区域；窗口高度不超过工作区，200% 缩放下也能完整落在屏幕内。
        height = min(sp(700), max(1, work_h - sp(8)))
        x = left + max(0, (work_w - width) // 2)
        y = top + max(0, (work_h - height) // 2)
        self.win.geometry(f"{width}x{height}+{x}+{y}")
        self.win.protocol("WM_DELETE_WINDOW", self.close)
        self.win.attributes("-topmost", True)

        container = tk.Frame(self.win, bg=BG)
        container.pack(fill="both", expand=True)
        self._canvas = tk.Canvas(container, bg=BG, highlightthickness=0, bd=0)
        self._scrollbar = tk.Scrollbar(
            container, orient="vertical", command=self._canvas.yview
        )
        self._canvas.configure(yscrollcommand=self._scrollbar.set)
        self._scrollbar.pack(side="right", fill="y")
        self._canvas.pack(side="left", fill="both", expand=True)
        body = tk.Frame(self._canvas, bg=BG, padx=sp(16), pady=sp(12))
        self._body = body
        self._body_window = self._canvas.create_window((0, 0), window=body, anchor="nw")

        def _on_body_configure(_event=None):
            self._canvas.configure(scrollregion=self._canvas.bbox("all"))

        def _on_canvas_configure(event):
            self._canvas.itemconfigure(self._body_window, width=event.width)

        body.bind("<Configure>", _on_body_configure)
        self._canvas.bind("<Configure>", _on_canvas_configure)
        self.win.bind(
            "<MouseWheel>",
            lambda event: self._canvas.yview_scroll(-int(event.delta / 120), "units"),
        )

        def section(text: str, parent=None) -> None:
            parent = body if parent is None else parent
            tk.Label(parent, text=text, font=font(11), bg=BG, fg=FG, anchor="w").pack(
                fill="x", pady=(sp(8), sp(4))
            )

        def row(label: str, widget, parent=None) -> None:
            parent = body if parent is None else parent
            line = tk.Frame(parent, bg=BG)
            line.pack(fill="x", pady=sp(3))
            tk.Label(line, text=label, font=font(10), bg=BG, fg=FG, width=16, anchor="w").pack(
                side="left"
            )
            widget.pack(in_=line, side="left", fill="x", expand=True)

        def hint(text: str, parent=None) -> None:
            parent = body if parent is None else parent
            tk.Label(
                parent, text=text, font=font(8), bg=BG, fg=HINT_FG, anchor="w",
                justify="left", wraplength=width - sp(44),
            ).pack(fill="x", padx=sp(2))

        self.hotkey_var = tk.StringVar(value=str(settings.get("hotkey", "ctrl+g")))
        self.double_ctrl_var = tk.BooleanVar(value=bool(settings.get("double_ctrl", False)))
        self.double_ctrl_ms_var = tk.StringVar(value=str(settings.get("double_ctrl_ms", 350)))
        self.width_var = tk.StringVar(value=str(settings.get("width", 720)))
        self.font_size_var = tk.StringVar(value=str(settings.get("font_size", 14)))
        self.max_results_var = tk.StringVar(value=str(settings.get("max_results", 12)))
        self.show_process_var = tk.BooleanVar(value=bool(settings.get("show_process", True)))
        self.topmost_var = tk.BooleanVar(value=bool(settings.get("topmost", True)))

        file_search = settings.get("file_search")
        if not isinstance(file_search, dict):
            file_search = {}
        initial_mode = file_search.get("mode", FILE_SEARCH_DEFAULTS["mode"])
        if initial_mode not in FILE_SEARCH_MODES:
            initial_mode = FILE_SEARCH_DEFAULTS["mode"]
        initial_max = file_search.get(
            "max_results", FILE_SEARCH_DEFAULTS["max_results"]
        )
        self._label_to_mode = {label: mode for mode, label in FILE_SEARCH_MODE_CHOICES}
        self._mode_to_label = {mode: label for mode, label in FILE_SEARCH_MODE_CHOICES}
        self.file_search_mode_var = tk.StringVar(
            value=self._mode_to_label.get(initial_mode, FILE_SEARCH_MODE_CHOICES[0][1])
        )
        self.file_search_max_results_var = tk.StringVar(value=str(initial_max))

        def entry(var) -> tk.Entry:
            return tk.Entry(
                body, textvariable=var, font=font(10), bg=FIELD_BG, fg=FG,
                insertbackground=FG, relief="flat", bd=sp(3),
            )

        def check(var, text: str) -> tk.Checkbutton:
            return tk.Checkbutton(
                body, text=text, variable=var, font=font(10), bg=BG, fg=FG,
                activebackground=BG, activeforeground=FG, selectcolor=FIELD_BG,
                highlightthickness=0, anchor="w",
            )

        section("热键")
        row("热键组合", entry(self.hotkey_var))
        row("", check(self.double_ctrl_var, "双击 Ctrl 唤出"))
        row("双击间隔（毫秒）", entry(self.double_ctrl_ms_var))

        section("外观")
        row("面板宽度", entry(self.width_var))
        row("字体大小", entry(self.font_size_var))
        row("最多结果数", entry(self.max_results_var))
        row("", check(self.show_process_var, "显示进程名"))
        row("", check(self.topmost_var, "窗口置顶"))

        section("文件搜索")
        mode_labels = [label for _mode, label in FILE_SEARCH_MODE_CHOICES]
        self.file_search_mode_menu = tk.OptionMenu(
            body, self.file_search_mode_var, *mode_labels
        )
        self.file_search_mode_menu.configure(
            font=font(10),
            bg=FIELD_BG,
            fg=FG,
            activebackground=BG,
            activeforeground=FG,
            highlightthickness=0,
            bd=sp(1),
            anchor="w",
        )
        self.file_search_mode_menu["menu"].configure(
            font=font(10), bg=FIELD_BG, fg=FG, activebackground=BG, activeforeground=FG
        )
        row("搜索模式", self.file_search_mode_menu)
        row("最多显示条数", entry(self.file_search_max_results_var))

        status_provider = everything_status or everything.describe_status
        try:
            status_text = status_provider()
        except Exception:
            status_text = everything.format_status(False, None)
        self.everything_status_var = tk.StringVar(value=status_text)
        tk.Label(
            body,
            textvariable=self.everything_status_var,
            font=font(9),
            bg=BG,
            fg=HINT_FG,
            anchor="w",
        ).pack(fill="x", padx=sp(2), pady=(sp(2), 0))

        # 自建索引配置：仅「自动」和「仅自建索引」模式下显示。
        builtin = normalize_builtin_config(file_search.get("builtin"))
        self.builtin_frame = tk.Frame(body, bg=BG)

        def multiline(initial: list[str], height: int = 2) -> tk.Text:
            widget = tk.Text(
                self.builtin_frame,
                height=height,
                width=24,
                font=font(10),
                bg=FIELD_BG,
                fg=FG,
                insertbackground=FG,
                relief="flat",
                bd=sp(3),
                highlightthickness=0,
                wrap="none",
            )
            widget.insert("1.0", "\n".join(initial))
            return widget

        section("自建索引", self.builtin_frame)
        self.file_search_roots_text = multiline(builtin["roots"])
        row("索引范围", self.file_search_roots_text, self.builtin_frame)
        hint("每行一个目录；留空 = 所有本地固定磁盘", self.builtin_frame)
        self.file_search_exclude_names_text = multiline(builtin["exclude_names"])
        row("排除目录名", self.file_search_exclude_names_text, self.builtin_frame)
        hint("每行一个名称，不区分大小写；命中后整棵子树不索引", self.builtin_frame)
        self.file_search_exclude_paths_text = multiline(builtin["exclude_paths"])
        row("排除路径", self.file_search_exclude_paths_text, self.builtin_frame)
        hint("每行一个路径；支持 %ENV% 环境变量", self.builtin_frame)

        try:
            index_status_text = (
                index_status() if callable(index_status) else "自建索引：未启用"
            )
        except Exception:
            index_status_text = "自建索引：状态不可用"
        self.index_status_var = tk.StringVar(value=str(index_status_text))
        tk.Label(
            self.builtin_frame,
            textvariable=self.index_status_var,
            font=font(9),
            bg=BG,
            fg=HINT_FG,
            anchor="w",
        ).pack(fill="x", padx=sp(2), pady=(sp(4), 0))
        self.rebuild_index_button = tk.Button(
            self.builtin_frame,
            text="立即重建索引",
            font=font(9),
            command=self._rebuild_index,
            state="normal" if callable(self._on_rebuild_index) else "disabled",
        )
        self.rebuild_index_button.pack(anchor="w", pady=(sp(4), 0))

        self._file_search_mode_var = self.file_search_mode_var
        self.file_search_mode_var.trace_add("write", lambda *_args: self._update_file_hint())
        self._update_file_hint()

        self.error_var = tk.StringVar(value="")
        self.error_label = tk.Label(
            body, textvariable=self.error_var, font=font(9), bg=BG, fg=ERROR_FG,
            anchor="w", justify="left", wraplength=width - sp(40),
        )
        self.error_label.pack(fill="x", pady=(sp(8), sp(2)))

        buttons = tk.Frame(body, bg=BG)
        buttons.pack(fill="x", pady=(sp(8), 0))
        tk.Button(buttons, text="取消", font=font(10), command=self.close).pack(side="right")
        tk.Button(buttons, text="保存", font=font(10), command=self.save).pack(
            side="right", padx=(0, sp(8))
        )

        self.win.bind("<Escape>", lambda _e: self.close())
        self.win.update_idletasks()
        self.win.lift()
        self.win.focus_force()
        self.win.after(50, self._focus_first)

    def _update_file_hint(self) -> None:
        mode = self._label_to_mode.get(self.file_search_mode_var.get(), "auto")
        if mode in ("auto", "builtin"):
            if not self.builtin_frame.winfo_manager():
                # 运行中再次显示时排到错误提示和按钮之前，避免出现在窗口底部。
                error_label = getattr(self, "error_label", None)
                if error_label is not None:
                    self.builtin_frame.pack(fill="x", before=error_label)
                else:
                    self.builtin_frame.pack(fill="x")
        else:
            self.builtin_frame.pack_forget()

    @staticmethod
    def _text_lines(widget: tk.Text) -> list[str]:
        return widget.get("1.0", "end-1c").splitlines()

    def _rebuild_index(self) -> None:
        callback = self._on_rebuild_index
        if not callable(callback):
            return
        try:
            callback()
        except Exception as exc:
            try:
                self.error_var.set(f"重建文件索引失败：{exc}")
            except tk.TclError:
                pass
            return
        if callable(self._index_status):
            try:
                self.index_status_var.set(str(self._index_status()))
            except Exception:
                pass

    def _focus_first(self) -> None:
        if not self.exists():
            return
        try:
            self.win.focus_force()
        except tk.TclError:
            pass

    def exists(self) -> bool:
        if self._closed:
            return False
        try:
            return bool(self.win.winfo_exists())
        except tk.TclError:
            return False

    def focus(self) -> None:
        if not self.exists():
            return
        try:
            self.win.deiconify()
            self.win.lift()
            self.win.focus_force()
        except tk.TclError:
            pass

    def collect(self) -> dict:
        return {
            "hotkey": self.hotkey_var.get(),
            "double_ctrl": bool(self.double_ctrl_var.get()),
            "double_ctrl_ms": self.double_ctrl_ms_var.get(),
            "width": self.width_var.get(),
            "font_size": self.font_size_var.get(),
            "max_results": self.max_results_var.get(),
            "show_process": bool(self.show_process_var.get()),
            "topmost": bool(self.topmost_var.get()),
            "file_search_mode": self._label_to_mode.get(self.file_search_mode_var.get(), "auto"),
            "file_search_max_results": self.file_search_max_results_var.get(),
            "file_search_roots": self._text_lines(self.file_search_roots_text),
            "file_search_exclude_names": self._text_lines(
                self.file_search_exclude_names_text
            ),
            "file_search_exclude_paths": self._text_lines(
                self.file_search_exclude_paths_text
            ),
        }

    def save(self) -> None:
        patch, errors = validate_settings_input(self.collect())
        if errors:
            self.error_var.set("\n".join(errors.values()))
            return
        error = self.on_save(patch)
        if error:
            self.error_var.set(str(error))
            return
        self.close()

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        try:
            self.win.destroy()
        except tk.TclError:
            pass
        if self.on_close is not None:
            self.on_close()
