//! 热键解析、双击 Ctrl 检测器与热键线程的移植/冒烟测试。
//!
//! Python 用例使用浮点秒；Rust `feed` 接收整数时间单位，这里把 1ms 放大为 32 个 tick，
//! 以精确保留 1/32 秒等边界值。

use std::sync::Mutex;
use std::time::Duration;

use oml::hotkey::{DoubleCtrlDetector, HotkeyError, HotkeyOptions, HotkeyThread, parse_hotkey};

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
    };
    let mut thread = HotkeyThread::start(options, 0);
    assert_eq!(thread.wait_ready(Duration::from_secs(3)), Ok(()));
    thread.stop();
    thread.stop();
}
