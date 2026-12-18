"""Hotkey handling: registered combos plus Listary-style double-Ctrl.

Registered combos use RegisterHotKey. Double-Ctrl uses a WH_KEYBOARD_LL hook
that runs in our own message-loop thread; no DLL is injected into any other
process. Space can never be a hotkey key, so QuickLook keeps Space.
"""

from __future__ import annotations

import ctypes
import re
import threading
import time
from ctypes import wintypes

from . import win32api as w

MOD_ALT = 0x0001
MOD_CONTROL = 0x0002
MOD_SHIFT = 0x0004
MOD_WIN = 0x0008
MOD_NOREPEAT = 0x4000

_VK_NAMES = {
    "backspace": 0x08, "tab": 0x09, "enter": 0x0D, "shift": 0x10,
    "ctrl": 0x11, "alt": 0x12, "space": 0x20, "esc": 0x1B,
    "escape": 0x1B, "home": 0x24, "end": 0x23, "pgup": 0x21,
    "pgdn": 0x22, "del": 0x2E, "insert": 0x2D,
    "up": 0x26, "down": 0x28, "left": 0x25, "right": 0x27,
    "win": 0x5B,
}
for _i in range(1, 13):
    _VK_NAMES[f"f{_i}"] = 0x6F + _i

_MOD_NAMES = {"alt": MOD_ALT, "ctrl": MOD_CONTROL, "shift": MOD_SHIFT, "win": MOD_WIN}

# 左 Ctrl、右 Ctrl、通用 Ctrl；与 win32api.CONTROL_KEYS 一致，这里独立定义以保持检测器纯 Python。
_DOUBLE_CTRL_VKS = (0x11, 0xA2, 0xA3)

# 双击 Ctrl 时若按住的修饰键（Shift/Alt/Win，含通用与左右具体码）则不算触发。
_MODIFIER_VKS = frozenset(
    (0x10, 0x12, 0x5B, 0x5C, 0xA0, 0xA1, 0xA4, 0xA5)
)


class DoubleCtrlDetector:
    """纯 Python 的双击 Ctrl 判定器。

    「一次点按」= Ctrl 按下后松开，期间没有任何其他按键事件；长按产生的重复
    KEYDOWN（同一 Ctrl 键已处于按下状态）不算新的按下。
    「双击」= 第一次点按松开后 double_ctrl_ms 内完成第二次点按，并在第二次
    点按松开时返回 True。任意非 Ctrl 按键事件（按下或松开）都会取消待命，
    且 Ctrl 按住期间出现过其他按键的那次按压不算点按。
    """

    def __init__(self, double_ctrl_ms: float = 350):
        self.double_ctrl_ms = float(double_ctrl_ms)
        self.reset()

    def reset(self) -> None:
        self._held: set[int] = set()
        self._held_modifiers: set[int] = set()
        self._dirty = False
        self._last_tap_at: float | None = None

    def feed(self, vk: int, is_down: bool, now: float) -> bool:
        """喂入一个按键事件；在「构成一次双击」的那一刻返回 True。"""
        if vk in _DOUBLE_CTRL_VKS:
            if is_down:
                if vk in self._held:
                    # 长按的系统重复 KEYDOWN，不算新的按下
                    return False
                if not self._held:
                    # 全新一次按压
                    self._dirty = False
                else:
                    # 另一个 Ctrl 键仍按住时又按下第二个 Ctrl，视为不干净
                    self._dirty = True
                self._held.add(vk)
                return False
            # KEYUP
            if vk not in self._held:
                return False
            self._held.discard(vk)
            if self._held:
                return False
            if self._dirty:
                self._dirty = False
                self._last_tap_at = None
                return False
            if self._held_modifiers:
                # Shift/Alt/Win 仍按住：不触发，也不把这次松开当作待命。
                self._last_tap_at = None
                return False
            if (
                self._last_tap_at is not None
                and now - self._last_tap_at <= self.double_ctrl_ms / 1000.0
            ):
                self._last_tap_at = None
                return True
            self._last_tap_at = now
            return False
        # 非 Ctrl 按键：持续跟踪修饰键状态；取消待命；若 Ctrl 正按住，则本次按压不再算点按
        if vk in _MODIFIER_VKS:
            if is_down:
                self._held_modifiers.add(vk)
            else:
                self._held_modifiers.discard(vk)
        self._last_tap_at = None
        if self._held:
            self._dirty = True
        return False


class ReservedKeyError(ValueError):
    """Raised when a hotkey would steal a key reserved for another app."""


def parse_hotkey(spec: str) -> tuple[int, int]:
    parts = [p.strip().lower() for p in re.split(r"\s*\+\s*", spec) if p.strip()]
    if not parts:
        raise ValueError("hotkey specification is empty")
    mods = MOD_NOREPEAT
    key_part = None
    for part in parts:
        if part in _MOD_NAMES:
            mods |= _MOD_NAMES[part]
        else:
            if key_part is not None:
                raise ValueError(f"multiple keys in hotkey: {spec}")
            key_part = part
    if key_part is None:
        raise ValueError(f"hotkey needs a non-modifier key: {spec}")
    if key_part == "space":
        raise ReservedKeyError("space is reserved for QuickLook and cannot be used as a hotkey")
    if key_part in _VK_NAMES:
        vk = _VK_NAMES[key_part]
    elif len(key_part) == 1 and key_part.isalnum():
        vk = ord(key_part.upper())
    else:
        raise ValueError(f"unsupported hotkey key: {key_part}")
    return mods, vk


class Hotkey(threading.Thread):
    def __init__(self, spec: str, callback, double_ctrl: bool = False, double_ctrl_ms: int = 350):
        super().__init__(name="oml-hotkey", daemon=True)
        self.mods, self.vk = parse_hotkey(spec)
        self.spec = spec
        self.callback = callback
        self.hotkey_id = 1
        self.double_ctrl = double_ctrl
        self.double_ctrl_ms = double_ctrl_ms
        self._tid: int | None = None
        self._registered = False
        self._hook = None
        self._hook_proc_ref = None
        self._detector = DoubleCtrlDetector(double_ctrl_ms)
        self._ready = threading.Event()
        self.error: str | None = None

    def _low_level_keyboard(self, ncode, wparam, lparam):
        try:
            if ncode >= 0 and wparam in (
                w.WM_KEYDOWN, w.WM_SYSKEYDOWN, w.WM_KEYUP, w.WM_SYSKEYUP
            ):
                kb = ctypes.cast(lparam, ctypes.POINTER(w.KBDLLHOOKSTRUCT)).contents
                is_down = wparam in (w.WM_KEYDOWN, w.WM_SYSKEYDOWN) and not (
                    kb.flags & w.LLKHF_UP
                )
                if self._detector.feed(kb.vkCode, is_down, time.monotonic()):
                    self.callback()
        except Exception:
            pass
        return w.user32.CallNextHookEx(self._hook, ncode, wparam, lparam)

    def wait_ready(self, timeout: float = 5.0) -> bool:
        """等待注册线程完成初始化（成功、失败或异常都会置位），超时返回 False。"""
        return self._ready.wait(timeout)

    def run(self) -> None:
        try:
            self._setup()
        except Exception as exc:
            self.error = f"{type(exc).__name__}: {exc}"
        finally:
            self._ready.set()

        if self.error:
            self._cleanup()
            return
        try:
            self._message_loop()
        except Exception as exc:
            self.error = f"{type(exc).__name__}: {exc}"
        finally:
            self._cleanup()

    def _setup(self) -> None:
        self._tid = w.kernel32.GetCurrentThreadId()
        msg = w.MSG()
        w.user32.PeekMessageW(ctypes.byref(msg), None, 0, 0, w.PM_NOREMOVE)
        if not w.user32.RegisterHotKey(None, self.hotkey_id, self.mods, self.vk):
            self.error = f"could not register hotkey {self.spec} (possibly already in use)"
            return
        self._registered = True
        if self.double_ctrl:
            proc = w.HOOKPROC(self._low_level_keyboard)
            self._hook_proc_ref = proc
            self._hook = w.user32.SetWindowsHookExW(
                w.WH_KEYBOARD_LL, proc, w.kernel32.GetModuleHandleW(None), 0
            )
            if not self._hook:
                self.error = "could not install double-Ctrl hook"

    def _message_loop(self) -> None:
        msg = w.MSG()
        while True:
            result = w.user32.GetMessageW(ctypes.byref(msg), None, 0, 0)
            if result <= 0:
                break
            if msg.message == w.WM_HOTKEY and msg.wParam == self.hotkey_id:
                self.callback()
            w.user32.TranslateMessage(ctypes.byref(msg))
            w.user32.DispatchMessageW(ctypes.byref(msg))

    def _cleanup(self) -> None:
        if self._hook:
            w.user32.UnhookWindowsHookEx(self._hook)
            self._hook = None
        if self._registered:
            w.user32.UnregisterHotKey(None, self.hotkey_id)
            self._registered = False

    def stop(self) -> None:
        if self._tid and self.is_alive():
            w.user32.PostThreadMessageW(self._tid, w.WM_QUIT, 0, 0)
