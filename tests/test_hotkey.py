"""DoubleCtrlDetector 语义与 parse_hotkey 行为测试（纯逻辑，不安装真实钩子）。"""

from __future__ import annotations

import unittest

from oml.hotkey import (
    MOD_CONTROL,
    MOD_NOREPEAT,
    MOD_ALT,
    MOD_SHIFT,
    MOD_WIN,
    DoubleCtrlDetector,
    ReservedKeyError,
    parse_hotkey,
)

LCONTROL = 0xA2
RCONTROL = 0xA3
CONTROL = 0x11
KEY_A = 0x41
KEY_C = 0x43


class DoubleCtrlDetectorTests(unittest.TestCase):
    def setUp(self):
        self.d = DoubleCtrlDetector(350)

    def tap(self, now_down: float, length: float = 0.05, vk: int = LCONTROL) -> bool:
        """喂入一次按下+松开，返回松开时是否触发。"""
        self.assertFalse(self.d.feed(vk, True, now_down))
        return self.d.feed(vk, False, now_down + length)

    def test_clean_double_triggers_exactly_on_second_release(self):
        self.assertFalse(self.d.feed(LCONTROL, True, 0.00))
        self.assertFalse(self.d.feed(LCONTROL, False, 0.05))
        self.assertFalse(self.d.feed(LCONTROL, True, 0.20))  # 第二次按下不触发
        self.assertTrue(self.d.feed(LCONTROL, False, 0.25))  # 第二次松开才触发

    def test_single_tap_does_not_trigger(self):
        self.assertFalse(self.tap(0.00))
        self.assertFalse(self.tap(1.00))

    def test_long_press_repeat_keydowns_do_not_trigger(self):
        self.assertFalse(self.d.feed(LCONTROL, True, 0.00))
        for t in (0.10, 0.20, 0.30, 0.40, 0.50):
            self.assertFalse(self.d.feed(LCONTROL, True, t))  # 系统重复 KEYDOWN
        self.assertFalse(self.d.feed(LCONTROL, False, 0.60))
        # 超过时间窗后再来一次点按也不触发
        self.assertFalse(self.tap(1.00, length=0.05))

    def test_long_press_then_immediate_tap_within_window_triggers_once(self):
        self.assertFalse(self.d.feed(LCONTROL, True, 0.00))
        self.assertFalse(self.d.feed(LCONTROL, True, 0.30))  # 重复
        self.assertFalse(self.d.feed(LCONTROL, False, 0.60))
        self.assertFalse(self.d.feed(LCONTROL, True, 0.70))
        self.assertTrue(self.d.feed(LCONTROL, False, 0.75))

    def test_other_key_while_ctrl_held_cancels_tap(self):
        # Ctrl+C 的一次按压
        self.assertFalse(self.d.feed(LCONTROL, True, 0.00))
        self.assertFalse(self.d.feed(KEY_C, True, 0.02))
        self.assertFalse(self.d.feed(KEY_C, False, 0.04))
        self.assertFalse(self.d.feed(LCONTROL, False, 0.06))
        # 350ms 内立刻再点一次 Ctrl 不应算双击
        self.assertFalse(self.tap(0.10))
        # 再点一次（距 0.15 的松开在窗口内，且这次是干净点按）才触发
        self.assertTrue(self.tap(0.20))

    def test_non_ctrl_key_between_taps_cancels_pending(self):
        self.assertFalse(self.tap(0.00, length=0.05))  # 松开于 0.05
        self.assertFalse(self.d.feed(KEY_A, True, 0.10))
        self.assertFalse(self.d.feed(KEY_A, False, 0.12))
        self.assertFalse(self.tap(0.15, length=0.05))  # 0.20 松开，距上次仅 150ms 也不触发
        # 这次成为新的待命，窗口内下一次干净点按触发
        self.assertTrue(self.tap(0.25, length=0.05))  # 0.30 松开

    def test_non_ctrl_keyup_alone_cancels_pending(self):
        self.assertFalse(self.tap(0.00, length=0.05))
        self.assertFalse(self.d.feed(KEY_A, False, 0.10))  # 仅松开也取消
        self.assertFalse(self.tap(0.15, length=0.05))

    def test_timeout_window_boundary(self):
        d = DoubleCtrlDetector(500)  # 0.5 秒，二进制精确，便于测边界
        # 第一次松开于 0.125
        self.assertFalse(d.feed(LCONTROL, True, 0.0))
        self.assertFalse(d.feed(LCONTROL, False, 0.125))
        # 恰好 500ms：触发
        self.assertFalse(d.feed(LCONTROL, True, 0.500))
        self.assertTrue(d.feed(LCONTROL, False, 0.625))
        # 恰好超时 1/32 秒：不触发
        d.reset()
        self.assertFalse(d.feed(LCONTROL, True, 0.0))
        self.assertFalse(d.feed(LCONTROL, False, 0.125))
        self.assertFalse(d.feed(LCONTROL, True, 0.500))
        self.assertFalse(d.feed(LCONTROL, False, 0.65625))  # 0.53125s > 0.5s
        # 超过窗口的那次点按仍成为新的待命
        self.assertFalse(d.feed(LCONTROL, True, 0.75))
        self.assertTrue(d.feed(LCONTROL, False, 0.8125))  # 0.15625s <= 0.5s

    def test_triple_tap_triggers_only_once(self):
        self.assertFalse(self.tap(0.00, length=0.05))
        self.assertTrue(self.tap(0.10, length=0.05))
        self.assertFalse(self.tap(0.20, length=0.05))  # 第三下：不触发，成为新待命
        # 第四下与第三下在窗口内：构成另一对，只再触发一次
        self.assertTrue(self.tap(0.30, length=0.05))
        # 间隔超过窗口后再来一次干净双击，可再次触发
        self.assertFalse(self.tap(1.00, length=0.05))
        self.assertTrue(self.tap(1.10, length=0.05))

    def test_can_trigger_again_after_trigger(self):
        self.assertFalse(self.tap(0.00))
        self.assertTrue(self.tap(0.10))
        self.assertFalse(self.tap(1.00))
        self.assertTrue(self.tap(1.10))

    def test_left_and_right_ctrl_mixed(self):
        self.assertFalse(self.tap(0.00, vk=LCONTROL))
        self.assertTrue(self.tap(0.15, vk=RCONTROL))
        self.assertFalse(self.tap(0.30, vk=RCONTROL))
        self.assertTrue(self.tap(0.45, vk=LCONTROL))

    def test_generic_control_vk_supported(self):
        self.assertFalse(self.tap(0.00, vk=CONTROL))
        self.assertTrue(self.tap(0.15, vk=CONTROL))

    def test_ctrl_keyup_without_keydown_ignored(self):
        self.assertFalse(self.d.feed(LCONTROL, False, 0.00))
        self.assertFalse(self.d.feed(LCONTROL, False, 0.10))
        self.assertFalse(self.tap(0.20))

    def test_other_key_alone_does_not_arm(self):
        self.assertFalse(self.d.feed(KEY_A, True, 0.00))
        self.assertFalse(self.d.feed(KEY_A, False, 0.05))

    def test_reset_clears_state(self):
        self.assertFalse(self.tap(0.00))
        self.d.reset()
        self.assertFalse(self.tap(0.10))
        # 按住状态下 reset
        self.assertFalse(self.d.feed(LCONTROL, True, 0.50))
        self.d.reset()
        self.assertFalse(self.d.feed(LCONTROL, False, 0.55))
        self.assertFalse(self.tap(0.60))

    def test_custom_window(self):
        d = DoubleCtrlDetector(100)
        self.assertFalse(d.feed(LCONTROL, True, 0.0625))
        self.assertFalse(d.feed(LCONTROL, False, 0.125))
        self.assertFalse(d.feed(LCONTROL, True, 0.125))
        self.assertFalse(d.feed(LCONTROL, False, 0.25))  # 125ms > 100ms
        # 这次松开成为新待命，100ms 内完成下一次点按才触发
        self.assertFalse(d.feed(LCONTROL, True, 0.30))
        self.assertTrue(d.feed(LCONTROL, False, 0.3125))  # 62.5ms

    def test_preheld_modifier_blocks_double_ctrl_until_released(self):
        for modifier in (0x10, 0x12, 0x5B, 0x5C):
            with self.subTest(modifier=hex(modifier)):
                self.d = DoubleCtrlDetector(350)
                self.assertFalse(self.d.feed(modifier, True, 0.00))
                self.assertFalse(self.tap(0.05))
                self.assertFalse(self.tap(0.10))  # 第二次 Ctrl 松开时修饰键仍按住
                self.assertFalse(self.d.feed(modifier, False, 0.20))
                # 松开修饰键后，全新的一对双击可触发
                self.assertFalse(self.tap(0.25))
                self.assertTrue(self.tap(0.30))

    def test_preheld_shift_with_left_and_right_alt_win_tracked_independently(self):
        self.d = DoubleCtrlDetector(350)
        self.assertFalse(self.d.feed(0x10, True, 0.00))
        self.assertFalse(self.d.feed(0x5C, True, 0.01))
        self.assertFalse(self.d.feed(0x10, False, 0.02))
        self.assertFalse(self.tap(0.05))
        self.assertFalse(self.tap(0.10))  # 右 Win 仍按住
        self.assertFalse(self.d.feed(0x5C, False, 0.12))
        self.assertFalse(self.tap(0.15))
        self.assertTrue(self.tap(0.20))


class ParseHotkeyTests(unittest.TestCase):
    def test_ctrl_g(self):
        mods, vk = parse_hotkey("ctrl+g")
        self.assertEqual(mods, MOD_NOREPEAT | MOD_CONTROL)
        self.assertEqual(vk, ord("G"))

    def test_all_modifiers_and_fkey(self):
        mods, vk = parse_hotkey("ctrl+alt+shift+f12")
        self.assertEqual(mods, MOD_NOREPEAT | MOD_CONTROL | MOD_ALT | MOD_SHIFT)
        self.assertEqual(vk, 0x7B)

    def test_case_insensitive_and_spaces(self):
        mods, vk = parse_hotkey(" WIN + F5 ")
        self.assertEqual(mods, MOD_NOREPEAT | MOD_WIN)
        self.assertEqual(vk, 0x74)

    def test_special_named_key(self):
        mods, vk = parse_hotkey("alt+enter")
        self.assertEqual(mods, MOD_NOREPEAT | MOD_ALT)
        self.assertEqual(vk, 0x0D)

    def test_space_reserved(self):
        with self.assertRaises(ReservedKeyError):
            parse_hotkey("space")
        with self.assertRaises(ReservedKeyError):
            parse_hotkey("ctrl+space")

    def test_invalid_specs(self):
        for spec in ("", "ctrl+shift", "ctrl+a+b", "ctrl+notakey"):
            with self.subTest(spec=spec), self.assertRaises(ValueError):
                parse_hotkey(spec)


if __name__ == "__main__":
    unittest.main()
