"""activate_window / top_level_hwnd：前台锁放行时不合成输入，被拦住时按住 F24 再切。"""

from __future__ import annotations

import unittest
from unittest import mock

import oml.win32api as w

TARGET = 2222
OTHER = 1111


class _FakeUser32:
    def __init__(self, foreground, ancestor=0, fail_on_set_call=0):
        # 每次 GetForegroundWindow 依次返回 foreground 里的一项
        self.foreground = list(foreground)
        self.ancestor = ancestor
        self.fail_on_set_call = fail_on_set_call
        self.calls: list[tuple] = []
        self._set_calls = 0

    def GetForegroundWindow(self):
        self.calls.append(("GetForegroundWindow",))
        return self.foreground.pop(0)

    def GetAncestor(self, hwnd, flags):
        self.calls.append(("GetAncestor", hwnd, flags))
        return self.ancestor

    def SetForegroundWindow(self, hwnd):
        self._set_calls += 1
        self.calls.append(("SetForegroundWindow", hwnd))
        if self._set_calls == self.fail_on_set_call:
            raise OSError("SetForegroundWindow 失败")
        return 1

    def BringWindowToTop(self, hwnd):
        self.calls.append(("BringWindowToTop", hwnd))
        return 1

    def keybd_event(self, vk, scan, flags, extra):
        self.calls.append(("keybd_event", vk, flags))


def _names(fake):
    return [call[0] for call in fake.calls]


class TopLevelHwndTests(unittest.TestCase):
    def test_child_window_resolves_to_its_top_level_owner(self):
        fake = _FakeUser32([], ancestor=TARGET)
        with mock.patch.object(w, "user32", fake):
            self.assertEqual(w.top_level_hwnd(3333), TARGET)
        self.assertEqual(fake.calls, [("GetAncestor", 3333, w.GA_ROOT)])

    def test_unresolvable_handle_returns_the_input(self):
        fake = _FakeUser32([], ancestor=None)
        with mock.patch.object(w, "user32", fake):
            self.assertEqual(w.top_level_hwnd(3333), 3333)


class ActivateWindowTests(unittest.TestCase):
    def test_already_foreground_touches_nothing(self):
        fake = _FakeUser32([TARGET, TARGET])
        with mock.patch.object(w, "user32", fake):
            self.assertTrue(w.activate_window(TARGET))
        self.assertEqual(_names(fake), ["GetForegroundWindow"])

    def test_plain_set_foreground_succeeds_without_synthetic_input(self):
        fake = _FakeUser32([OTHER, TARGET, TARGET])
        with mock.patch.object(w, "user32", fake):
            self.assertTrue(w.activate_window(TARGET))
        self.assertEqual(_names(fake), ["GetForegroundWindow", "SetForegroundWindow", "GetForegroundWindow"])

    def test_locked_out_presses_f24_and_releases_after_the_switch(self):
        fake = _FakeUser32([OTHER, OTHER, TARGET, TARGET])
        with mock.patch.object(w, "user32", fake):
            self.assertTrue(w.activate_window(TARGET))
        self.assertEqual(
            fake.calls,
            [
                ("GetForegroundWindow",),
                ("SetForegroundWindow", TARGET),
                ("GetForegroundWindow",),
                ("keybd_event", w.VK_F24, 0),
                ("BringWindowToTop", TARGET),
                ("SetForegroundWindow", TARGET),
                ("keybd_event", w.VK_F24, w.KEYEVENTF_KEYUP),
                ("GetForegroundWindow",),
            ],
        )

    def test_still_locked_out_reports_failure_and_releases_the_key(self):
        fake = _FakeUser32([OTHER, OTHER, OTHER, OTHER])
        with mock.patch.object(w, "user32", fake):
            self.assertFalse(w.activate_window(TARGET))
        self.assertEqual(fake.calls[-2], ("keybd_event", w.VK_F24, w.KEYEVENTF_KEYUP))

    def test_error_during_switch_still_releases_the_key(self):
        fake = _FakeUser32([OTHER, OTHER, TARGET, TARGET], fail_on_set_call=2)
        with mock.patch.object(w, "user32", fake):
            with self.assertRaises(OSError):
                w.activate_window(TARGET)
        self.assertEqual(_names(fake)[-2:], ["SetForegroundWindow", "keybd_event"])
        self.assertEqual(fake.calls[-1], ("keybd_event", w.VK_F24, w.KEYEVENTF_KEYUP))


if __name__ == "__main__":
    unittest.main()
