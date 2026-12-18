"""Window snapshot model and candidate collection."""

from __future__ import annotations

from dataclasses import dataclass
import os

from . import win32api as w


@dataclass(frozen=True)
class WindowItem:
    hwnd: int
    title: str
    class_name: str
    pid: int
    exe_path: str
    exe_name: str

    @property
    def search_text(self) -> str:
        return f"{self.title} {self.exe_name} {self.class_name}".lower()

    @property
    def label(self) -> str:
        return f"{self.title}  [{self.exe_name}]" if self.exe_name else self.title


def collect_windows(exclude_hwnds: set[int] | None = None) -> list[WindowItem]:
    excluded = exclude_hwnds or set()
    items: list[WindowItem] = []
    for hwnd in w.enum_top_level_windows():
        if hwnd in excluded or not w.is_visible(hwnd) or w.is_cloaked(hwnd):
            continue
        title = w.window_title(hwnd)
        if not title:
            continue
        style = w.ex_style(hwnd)
        if style & w.WS_EX_TOOLWINDOW and not style & w.WS_EX_APPWINDOW:
            continue
        if w.owner_hwnd(hwnd):
            continue
        pid = w.window_pid(hwnd)
        exe_path = w.exe_path(pid)
        items.append(
            WindowItem(
                hwnd=hwnd,
                title=title,
                class_name=w.window_class(hwnd),
                pid=pid,
                exe_path=exe_path,
                exe_name=os.path.basename(exe_path),
            )
        )
    return items
