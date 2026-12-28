//! 热键解析、双击 Ctrl 检测器与热键线程的移植/冒烟测试。
//!
//! Python 用例使用浮点秒；Rust `feed` 接收整数时间单位，这里把 1ms 放大为 32 个 tick，
//! 以精确保留 1/32 秒等边界值。

use std::sync::Mutex;
use std::time::Duration;

use oml::hotkey::{
    DoubleCtrlDetector, DoubleModifier, HotkeyError, HotkeyOptions, HotkeyThread, parse_hotkey,
};

const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_WIN: u32 = 0x0008;
const MOD_NOREPEAT: u32 = 0x4000;

const LCONTROL: u32 = 0xA2;
const RCONTROL: u32 = 0xA3;
const CONTROL: u32 = 0x11;
const KEY_A: u32 = 0x41;
const KEY_C: u32 = 0x43;

const TICKS_PER_MS: u64 = 32;

fn detector(window_ms: u32) -> DoubleCtrlDetector {
    DoubleCtrlDetector::new(window_ms * TICKS_PER_MS as u32)
}

fn ticks(seconds: f64) -> u64 {
    (seconds * 1000.0 * TICKS_PER_MS as f64).round() as u64
}

fn tap(d: &mut DoubleCtrlDetector, now_down: f64, length: f64, vk: u32) -> bool {
    assert!(!d.feed(vk, true, ticks(now_down)));
    d.feed(vk, false, ticks(now_down + length))
}

// ---------- DoubleCtrlDetector（移植 tests/test_hotkey.py） ----------

#[test]
fn py_clean_double_triggers_exactly_on_second_release() {
    let mut d = detector(350);
    assert!(!d.feed(LCONTROL, true, ticks(0.00)));
    assert!(!d.feed(LCONTROL, false, ticks(0.05)));
    assert!(!d.feed(LCONTROL, true, ticks(0.20)));
    assert!(d.feed(LCONTROL, false, ticks(0.25)));
}

#[test]
fn py_single_tap_does_not_trigger() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, LCONTROL));
    assert!(!tap(&mut d, 1.00, 0.05, LCONTROL));
}

#[test]
fn py_long_press_repeat_keydowns_do_not_trigger() {
    let mut d = detector(350);
    assert!(!d.feed(LCONTROL, true, ticks(0.00)));
    for t in [0.10, 0.20, 0.30, 0.40, 0.50] {
        assert!(!d.feed(LCONTROL, true, ticks(t)));
    }
    assert!(!d.feed(LCONTROL, false, ticks(0.60)));
    assert!(!tap(&mut d, 1.00, 0.05, LCONTROL));
}

#[test]
fn py_long_press_then_immediate_tap_within_window_triggers_once() {
    let mut d = detector(350);
    assert!(!d.feed(LCONTROL, true, ticks(0.00)));
    assert!(!d.feed(LCONTROL, true, ticks(0.30)));
    assert!(!d.feed(LCONTROL, false, ticks(0.60)));
    assert!(!d.feed(LCONTROL, true, ticks(0.70)));
    assert!(d.feed(LCONTROL, false, ticks(0.75)));
}

#[test]
fn py_other_key_while_ctrl_held_cancels_tap() {
    let mut d = detector(350);
    assert!(!d.feed(LCONTROL, true, ticks(0.00)));
    assert!(!d.feed(KEY_C, true, ticks(0.02)));
    assert!(!d.feed(KEY_C, false, ticks(0.04)));
    assert!(!d.feed(LCONTROL, false, ticks(0.06)));
    assert!(!tap(&mut d, 0.10, 0.05, LCONTROL));
    assert!(tap(&mut d, 0.20, 0.05, LCONTROL));
}

#[test]
fn py_non_ctrl_key_between_taps_cancels_pending() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, LCONTROL));
    assert!(!d.feed(KEY_A, true, ticks(0.10)));
    assert!(!d.feed(KEY_A, false, ticks(0.12)));
    assert!(!tap(&mut d, 0.15, 0.05, LCONTROL));
    assert!(tap(&mut d, 0.25, 0.05, LCONTROL));
}

#[test]
fn py_non_ctrl_keyup_alone_cancels_pending() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, LCONTROL));
    assert!(!d.feed(KEY_A, false, ticks(0.10)));
    assert!(!tap(&mut d, 0.15, 0.05, LCONTROL));
}

#[test]
fn py_timeout_window_boundary() {
    let mut d = detector(500);
    assert!(!d.feed(LCONTROL, true, ticks(0.0)));
    assert!(!d.feed(LCONTROL, false, ticks(0.125)));
    assert!(!d.feed(LCONTROL, true, ticks(0.500)));
    assert!(d.feed(LCONTROL, false, ticks(0.625)));

    d.reset();
    assert!(!d.feed(LCONTROL, true, ticks(0.0)));
    assert!(!d.feed(LCONTROL, false, ticks(0.125)));
    assert!(!d.feed(LCONTROL, true, ticks(0.500)));
    assert!(!d.feed(LCONTROL, false, ticks(0.65625)));
    assert!(!d.feed(LCONTROL, true, ticks(0.75)));
    assert!(d.feed(LCONTROL, false, ticks(0.8125)));
}

#[test]
fn py_triple_tap_triggers_only_once() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, LCONTROL));
    assert!(tap(&mut d, 0.10, 0.05, LCONTROL));
    assert!(!tap(&mut d, 0.20, 0.05, LCONTROL));
    assert!(tap(&mut d, 0.30, 0.05, LCONTROL));
    assert!(!tap(&mut d, 1.00, 0.05, LCONTROL));
    assert!(tap(&mut d, 1.10, 0.05, LCONTROL));
}

#[test]
fn py_can_trigger_again_after_trigger() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, LCONTROL));
    assert!(tap(&mut d, 0.10, 0.05, LCONTROL));
    assert!(!tap(&mut d, 1.00, 0.05, LCONTROL));
    assert!(tap(&mut d, 1.10, 0.05, LCONTROL));
}

#[test]
fn py_left_and_right_ctrl_mixed() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, LCONTROL));
    assert!(tap(&mut d, 0.15, 0.05, RCONTROL));
    assert!(!tap(&mut d, 0.30, 0.05, RCONTROL));
    assert!(tap(&mut d, 0.45, 0.05, LCONTROL));
}

#[test]
fn py_generic_control_vk_supported() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, CONTROL));
    assert!(tap(&mut d, 0.15, 0.05, CONTROL));
}

#[test]
fn py_ctrl_keyup_without_keydown_ignored() {
    let mut d = detector(350);
    assert!(!d.feed(LCONTROL, false, ticks(0.00)));
    assert!(!d.feed(LCONTROL, false, ticks(0.10)));
    assert!(!tap(&mut d, 0.20, 0.05, LCONTROL));
}

#[test]
fn py_other_key_alone_does_not_arm() {
    let mut d = detector(350);
    assert!(!d.feed(KEY_A, true, ticks(0.00)));
    assert!(!d.feed(KEY_A, false, ticks(0.05)));
}

#[test]
fn py_reset_clears_state() {
    let mut d = detector(350);
    assert!(!tap(&mut d, 0.00, 0.05, LCONTROL));
    d.reset();
    assert!(!tap(&mut d, 0.10, 0.05, LCONTROL));
    assert!(!d.feed(LCONTROL, true, ticks(0.50)));
    d.reset();
    assert!(!d.feed(LCONTROL, false, ticks(0.55)));
    assert!(!tap(&mut d, 0.60, 0.05, LCONTROL));
}

#[test]
fn py_custom_window() {
    let mut d = detector(100);
    assert!(!d.feed(LCONTROL, true, ticks(0.0625)));
    assert!(!d.feed(LCONTROL, false, ticks(0.125)));
    assert!(!d.feed(LCONTROL, true, ticks(0.125)));
    assert!(!d.feed(LCONTROL, false, ticks(0.25)));
    assert!(!d.feed(LCONTROL, true, ticks(0.30)));
    assert!(d.feed(LCONTROL, false, ticks(0.3125)));
}

#[test]
fn py_preheld_modifier_blocks_double_ctrl_until_released() {
    for modifier in [0x10_u32, 0x12, 0x5B, 0x5C] {
        let mut d = detector(350);
        assert!(!d.feed(modifier, true, ticks(0.00)));
        assert!(!tap(&mut d, 0.05, 0.05, LCONTROL));
        assert!(!tap(&mut d, 0.10, 0.05, LCONTROL));
        assert!(!d.feed(modifier, false, ticks(0.20)));
        assert!(!tap(&mut d, 0.25, 0.05, LCONTROL));
        assert!(tap(&mut d, 0.30, 0.05, LCONTROL));
    }
}

#[test]
fn py_preheld_shift_with_left_and_right_alt_win_tracked_independently() {
    let mut d = detector(350);
    assert!(!d.feed(0x10, true, ticks(0.00)));
    assert!(!d.feed(0x5C, true, ticks(0.01)));
    assert!(!d.feed(0x10, false, ticks(0.02)));
    assert!(!tap(&mut d, 0.05, 0.05, LCONTROL));
    assert!(!tap(&mut d, 0.10, 0.05, LCONTROL));
    assert!(!d.feed(0x5C, false, ticks(0.12)));
    assert!(!tap(&mut d, 0.15, 0.05, LCONTROL));
    assert!(tap(&mut d, 0.20, 0.05, LCONTROL));
}

// ---------- parse_hotkey（移植 tests/test_hotkey.py） ----------

#[test]
fn py_parse_ctrl_g() {
    let (mods, vk) = parse_hotkey("ctrl+g").expect("ctrl+g 应合法");
    assert_eq!(mods, MOD_NOREPEAT | MOD_CONTROL);
    assert_eq!(vk, u32::from(b'G'));
}

#[test]
fn py_parse_all_modifiers_and_fkey() {
    let (mods, vk) = parse_hotkey("ctrl+alt+shift+f12").expect("组合键应合法");
    assert_eq!(mods, MOD_NOREPEAT | MOD_CONTROL | MOD_ALT | MOD_SHIFT);
    assert_eq!(vk, 0x7B);
}

#[test]
fn py_parse_case_insensitive_and_spaces() {
    let (mods, vk) = parse_hotkey(" WIN + F5 ").expect("带空格应合法");
    assert_eq!(mods, MOD_NOREPEAT | MOD_WIN);
    assert_eq!(vk, 0x74);
}

#[test]
fn py_parse_special_named_key() {
    let (mods, vk) = parse_hotkey("alt+enter").expect("alt+enter 应合法");
    assert_eq!(mods, MOD_NOREPEAT | MOD_ALT);
    assert_eq!(vk, 0x0D);
}

#[test]
fn py_parse_space_reserved() {
    assert!(parse_hotkey("space").is_err());
    assert!(parse_hotkey("ctrl+space").is_err());
}

#[test]
fn py_parse_invalid_specs() {
    for spec in ["", "ctrl+shift", "ctrl+a+b", "ctrl+notakey"] {
        assert!(parse_hotkey(spec).is_err(), "应拒绝非法热键: {spec:?}");
    }
}

// ---------- 标点 / 小键盘 / 修饰键扩展 ----------

#[test]
fn parse_punctuation_literals_and_names_map_to_oem_vks() {
    let pairs = [
        ("semicolon", ';', 0xBAu32),
        ("equals", '=', 0xBB),
        ("comma", ',', 0xBC),
        ("minus", '-', 0xBD),
        ("period", '.', 0xBE),
        ("slash", '/', 0xBF),
        ("backtick", '`', 0xC0),
        ("lbracket", '[', 0xDB),
        ("backslash", '\\', 0xDC),
        ("rbracket", ']', 0xDD),
        ("quote", '\'', 0xDE),
    ];
    for (name, ch, vk) in pairs {
        let by_char = format!("ctrl+{ch}");
        assert_eq!(
            parse_hotkey(&by_char),
            Ok((MOD_CONTROL | MOD_NOREPEAT, vk)),
            "字面字符 {by_char}"
        );
        let by_name = format!("alt+{name}");
        assert_eq!(
            parse_hotkey(&by_name),
            Ok((MOD_ALT | MOD_NOREPEAT, vk)),
            "键名 {by_name}"
        );
    }
}

#[test]
fn parse_numpad_names_map_to_numpad_vks() {
    for digit in 0..=9u32 {
        let spec = format!("ctrl+num{digit}");
        assert_eq!(
            parse_hotkey(&spec),
            Ok((MOD_CONTROL | MOD_NOREPEAT, 0x60 + digit)),
            "{spec}"
        );
    }
    for (name, vk) in [
        ("numadd", 0x6Bu32),
        ("numsub", 0x6D),
        ("nummul", 0x6A),
        ("numdiv", 0x6F),
        ("numdot", 0x6E),
        ("numenter", 0x0D),
    ] {
        let spec = format!("shift+{name}");
        assert_eq!(
            parse_hotkey(&spec),
            Ok((MOD_SHIFT | MOD_NOREPEAT, vk)),
            "{spec}"
        );
    }
}

#[test]
fn parse_function_keys_extend_to_f24() {
    for n in 1..=24u32 {
        let spec = format!("ctrl+f{n}");
        assert_eq!(
            parse_hotkey(&spec),
            Ok((MOD_CONTROL | MOD_NOREPEAT, 0x6F + n)),
            "{spec}"
        );
    }
    assert!(parse_hotkey("ctrl+f25").is_err());
}

#[test]
fn parse_invalid_keys_report_chinese_messages() {
    for spec in ["ctrl+notakey", "ctrl+num", "ctrl+num10", "ctrl+f0"] {
        let message = parse_hotkey(spec).expect_err("应拒绝非法按键");
        assert!(message.contains("不支持的热键按键"), "{spec}: {message}");
        assert!(
            message
                .chars()
                .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
            "错误信息应为中文：{message}"
        );
    }
    assert!(parse_hotkey("").unwrap_err().contains("热键规格为空"));
    assert!(
        parse_hotkey("ctrl+a+b")
            .unwrap_err()
            .contains("热键包含多个按键")
    );
    assert!(
        parse_hotkey("ctrl+shift")
            .unwrap_err()
            .contains("热键缺少非修饰键")
    );
    assert!(
        parse_hotkey("ctrl+space")
            .unwrap_err()
            .contains("空格已保留")
    );
}

#[test]
fn alt_and_shift_modifier_detectors_use_their_own_vks() {
    let window = 350 * TICKS_PER_MS as u32;
    for (modifier, generic, left, right, other) in [
        (DoubleModifier::Alt, 0x12u32, 0xA4u32, 0xA5u32, LCONTROL),
        (DoubleModifier::Shift, 0x10, 0xA0, 0xA1, RCONTROL),
    ] {
        let mut d = DoubleCtrlDetector::for_modifier(window, modifier);
        assert!(!d.feed(generic, true, ticks(0.00)));
        assert!(!d.feed(generic, false, ticks(0.05)));
        assert!(!d.feed(right, true, ticks(0.20)));
        assert!(d.feed(right, false, ticks(0.25)), "generic+right 应触发");
        assert!(!d.feed(left, true, ticks(0.30)));
        assert!(!d.feed(left, false, ticks(0.31)));

        let mut d = DoubleCtrlDetector::for_modifier(window, modifier);
        assert!(!d.feed(left, true, ticks(0.00)));
        assert!(!d.feed(left, false, ticks(0.05)));
        assert!(!d.feed(left, true, ticks(0.15)));
        assert!(d.feed(left, false, ticks(0.20)), "left+left 应触发");

        // 另一修饰键的双击不触发目标修饰键。
        let mut d = DoubleCtrlDetector::for_modifier(window, modifier);
        assert!(!d.feed(other, true, ticks(0.00)));
        assert!(!d.feed(other, false, ticks(0.05)));
        assert!(!d.feed(other, true, ticks(0.10)));
        assert!(!d.feed(other, false, ticks(0.15)));

        // 中间插入普通键会打断双击。
        let mut d = DoubleCtrlDetector::for_modifier(window, modifier);
        assert!(!d.feed(left, true, ticks(0.00)));
        assert!(!d.feed(left, false, ticks(0.05)));
        assert!(!d.feed(KEY_A, true, ticks(0.08)));
        assert!(!d.feed(KEY_A, false, ticks(0.09)));
        assert!(!d.feed(left, true, ticks(0.10)));
        assert!(!d.feed(left, false, ticks(0.15)));

        // 目标键按住期间按其他键也不触发。
        let mut d = DoubleCtrlDetector::for_modifier(window, modifier);
        assert!(!d.feed(left, true, ticks(0.00)));
        assert!(!d.feed(KEY_A, true, ticks(0.02)));
        assert!(!d.feed(KEY_A, false, ticks(0.03)));
        assert!(!d.feed(left, false, ticks(0.05)));
        assert!(!d.feed(left, true, ticks(0.10)));
        assert!(!d.feed(left, false, ticks(0.15)));
    }
}

// ---------- 真实线程冒烟 ----------

static HOTKEY_THREAD_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn rust_thread_starts_double_ctrl_and_stops() {
    let _guard = HOTKEY_THREAD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let options = HotkeyOptions {
        hotkey: None,
        double_ctrl: true,
        double_ctrl_ms: 350,
        double_modifier: DoubleModifier::Ctrl,
    };
    let mut thread = HotkeyThread::start(options, 0);
    assert_eq!(thread.wait_ready(Duration::from_secs(3)), Ok(()));
    assert!(thread.stop_timeout(Duration::from_secs(3)));
}

#[test]
fn rust_thread_invalid_hotkey_reports_registration_failed() {
    let _guard = HOTKEY_THREAD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let options = HotkeyOptions {
        hotkey: Some((MOD_NOREPEAT, 0)),
        double_ctrl: false,
        double_ctrl_ms: 350,
        double_modifier: DoubleModifier::Ctrl,
    };
    let mut thread = HotkeyThread::start(options, 0);
    match thread.wait_ready(Duration::from_secs(3)) {
        Err(HotkeyError::RegistrationFailed(message)) => {
            assert!(!message.is_empty(), "失败原因不应为空");
        }
        other => panic!("应返回 RegistrationFailed，实际: {other:?}"),
    }
    assert!(matches!(
        thread.wait_ready(Duration::from_millis(10)),
        Err(HotkeyError::RegistrationFailed(_))
    ));
    assert!(thread.stop_timeout(Duration::from_secs(3)));
}

#[test]
fn rust_stop_can_be_repeated() {
    let _guard = HOTKEY_THREAD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let options = HotkeyOptions {
        hotkey: None,
        double_ctrl: true,
        double_ctrl_ms: 350,
        double_modifier: DoubleModifier::Ctrl,
    };
    let mut thread = HotkeyThread::start(options, 0);
    assert_eq!(thread.wait_ready(Duration::from_secs(3)), Ok(()));
    thread.stop();
    thread.stop();
}
