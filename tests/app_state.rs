//! 应用层状态机与热键生命周期回归测试（对应 Python test_settings.py / test_main.py 相关场景）。
//!
//! 全部通过 `app::testing` 的假热键线程与假后端驱动：不注册真实热键、不写真实配置、
//! 不创建窗口。

use std::time::Duration;

use oml::app::testing::{FakeHotkeyControl, TestState};
use oml::app::{RETIRING_HOTKEY_ERROR, start_startup_hotkey};
use oml::config::Config;
use oml::hotkey::{HotkeyError, parse_hotkey};

fn config_with_hotkey(spec: &str) -> Config {
    Config {
        hotkey: spec.to_string(),
        ..Config::default()
    }
}

fn config_with(spec: &str, max_results: usize) -> Config {
    Config {
        hotkey: spec.to_string(),
        max_results,
        ..Config::default()
    }
}

/// 对应 Python `test_start_creates_hotkey_and_registers_actions`：
/// 启动阶段按配置决定热键选项、用控制窗口启动热键线程；非法或未配置热键时不启动。
#[test]
fn py_start_creates_hotkey_and_registers_actions() {
    let control = FakeHotkeyControl::new();

    // double_ctrl=false + 非法热键：不创建线程，记录配置错误。
    let invalid = Config {
        hotkey: "ctrl+space".to_string(),
        double_ctrl: false,
        ..Config::default()
    };
    let outcome = start_startup_hotkey(&control, 0x1234, &invalid);
    assert!(outcome.thread.is_none());
    assert!(outcome.init_error.is_none());
    assert!(outcome.failed_thread.is_none());
    assert!(
        outcome
            .config_error
            .as_deref()
            .is_some_and(|text| text.contains("热键配置无效")),
        "config_error={:?}",
        outcome.config_error
    );
    assert_eq!(control.start_count(), 0);

    // double_ctrl=false + 空白热键：完全不启用热键，也不算配置错误。
    let blank = Config {
        hotkey: "   ".to_string(),
        double_ctrl: false,
        ..Config::default()
    };
    let outcome = start_startup_hotkey(&control, 0x1234, &blank);
    assert!(outcome.thread.is_none());
    assert!(outcome.config_error.is_none());
    assert!(outcome.init_error.is_none());
    assert_eq!(control.start_count(), 0);

    // 合法配置：使用传入的控制窗口启动一次，并把选项原样交给热键控制器。
    let valid = Config {
        hotkey: "ctrl+alt+k".to_string(),
        double_ctrl: true,
        double_ctrl_ms: 250,
        ..Config::default()
    };
    let outcome = start_startup_hotkey(&control, 0x1234, &valid);
    assert!(outcome.thread.is_some());
    assert!(outcome.config_error.is_none());
    assert!(outcome.init_error.is_none());
    assert!(outcome.failed_thread.is_none());
    assert_eq!(control.start_count(), 1);
    let started = control.started(0).expect("应记录启动的热键线程");
    assert_eq!(started.control_hwnd, 0x1234);
    assert!(started.options.double_ctrl);
    assert_eq!(started.options.double_ctrl_ms, 250);
    assert_eq!(started.options.hotkey, parse_hotkey("ctrl+alt+k").ok());

    // 启动等待就绪超时：报告初始化错误，并把仍持有的线程交回清理流程。
    control.push_plan(Some(HotkeyError::Timeout), &[true]);
    let outcome = start_startup_hotkey(&control, 0x5678, &valid);
    assert!(outcome.thread.is_none());
    assert!(outcome.failed_thread.is_some());
    assert!(
        outcome
            .init_error
            .as_deref()
            .is_some_and(|text| text.contains("热键初始化失败")),
        "init_error={:?}",
        outcome.init_error
    );
    assert_eq!(control.start_count(), 2);
}

/// 对应 Python `test_save_success_applies_config_and_closes`：
/// 保存成功应用配置、写入配置文件并更新内存配置。
#[test]
fn py_save_success_applies_config_and_closes() {
    let old = config_with("ctrl+alt+k", 50);
    let new = config_with("ctrl+alt+k", 80);
    let state = TestState::new(old);

    state.save_settings(&new).expect("保存应成功");

    assert_eq!(state.config().max_results, 80);
    assert!(!state.is_paused());
    assert_eq!(
        state
            .backend
            .appearance_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let save_calls = state.backend.save_calls.lock().unwrap();
    assert_eq!(save_calls.len(), 1);
    assert_eq!(save_calls[0].max_results, 80);
    assert!(state.backend.errors().is_empty());
    assert_eq!(state.hotkey_control.start_count(), 0);
}

/// 对应 Python `test_paused_save_keeps_paused_and_applies_other_fields`：
/// 暂停时保存即使改了热键也不启动热键线程，其余字段照常应用且保持暂停。
#[test]
fn py_paused_save_keeps_paused_and_applies_other_fields() {
    let old = config_with("ctrl+alt+k", 50);
    let new = config_with("ctrl+alt+j", 90);
    let state = TestState::new(old);
    state.set_paused(true);

    state.save_settings(&new).expect("暂停时保存应成功");

    assert!(state.is_paused());
    assert_eq!(state.config().max_results, 90);
    assert_eq!(state.config().hotkey, "ctrl+alt+j");
    assert_eq!(state.hotkey_control.start_count(), 0);
    assert!(!state.has_hotkey());
    assert!(!state.has_retiring_hotkey());
    assert_eq!(state.backend.save_calls.lock().unwrap().len(), 1);
    assert_eq!(
        state
            .backend
            .appearance_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

/// 对应 Python `test_save_hotkey_failure_rolls_back_and_stays_open`：
/// 新热键注册失败时回滚：恢复旧热键、配置保持旧值且不写盘，返回错误信息。
#[test]
fn py_save_hotkey_failure_rolls_back_and_stays_open() {
    let old = config_with("ctrl+alt+k", 50);
    let new = config_with("ctrl+alt+j", 80);
    let state = TestState::new(old.clone());
    state.hotkey_control.push_plan(None, &[true]);
    assert!(state.start_hotkey(&old).expect("初始热键应启动"));
    // 新热键就绪失败，停止立即成功；回滚用的旧热键立即就绪。
    state.hotkey_control.push_plan(
        Some(HotkeyError::RegistrationFailed("冲突".to_string())),
        &[true],
    );
    state.hotkey_control.push_plan(None, &[true]);

    let error = state
        .save_settings(&new)
        .expect_err("新热键注册失败时保存应返回错误");

    assert!(error.contains("热键注册失败"), "error={error}");
    assert!(error.contains("冲突"), "error={error}");
    assert_eq!(state.config().hotkey, "ctrl+alt+k");
    assert_eq!(state.config().max_results, 50);
    assert!(!state.is_paused());
    assert!(state.has_hotkey(), "回滚后应恢复旧热键");
    assert!(state.backend.save_calls.lock().unwrap().is_empty());
    assert_eq!(state.hotkey_control.start_count(), 3);
    let restored = state.hotkey_control.started(2).expect("应记录回滚线程");
    assert_eq!(restored.options.hotkey, parse_hotkey("ctrl+alt+k").ok());
}

/// 对应 Python `test_resume_failure_reports_error_and_stays_paused`：
/// 恢复失败时报告错误、保持暂停且不残留热键线程。
#[test]
fn py_resume_failure_reports_error_and_stays_paused() {
    let config = config_with_hotkey("ctrl+alt+k");
    let state = TestState::new(config);
    state.set_paused(true);
    state
        .hotkey_control
        .push_plan(Some(HotkeyError::Timeout), &[true]);

    state.request_resume();

    assert!(state.is_paused());
    assert!(!state.has_hotkey());
    assert!(!state.has_retiring_hotkey());
    assert_eq!(state.hotkey_control.start_count(), 1);
    let errors = state.backend.errors();
    assert!(
        errors.iter().any(|text| text.contains("未能在 5 秒内就绪")),
        "errors={errors:?}"
    );
}

/// S1：暂停时旧热键线程停止超时，不 forget 而是转入 retiring；旧线程未确认退出前
/// 恢复请求不得创建替代线程，保持暂停并报告错误；确认退出后才能恢复成功。
#[test]
fn s1_pause_stop_timeout_retires_thread_and_blocks_resume_until_exit() {
    let config = config_with_hotkey("ctrl+alt+k");
    let state = TestState::new(config.clone());
    // 初始线程：暂停时 stop_timeout(2s) 超时；两次 poll stop_timeout(0) 先失败后成功。
    state.hotkey_control.push_plan(None, &[false, false, true]);
    // 旧线程确认退出后真正启动的替代线程。
    state.hotkey_control.push_plan(None, &[true]);
    assert!(state.start_hotkey(&config).expect("初始热键应启动"));
    let initial = state.hotkey_control.started(0).expect("初始线程");
    assert_eq!(state.hotkey_control.start_count(), 1);

    state.request_pause();

    assert!(state.is_paused());
    assert!(!state.has_hotkey());
    assert!(state.has_retiring_hotkey(), "停止超时的线程应转入 retiring");
    assert!(!initial.exited(), "旧线程尚未退出");
    assert_eq!(initial.stop_calls(), 1);

    // 第一次恢复：旧线程仍未退出，不创建新线程，保持暂停并报告错误。
    state.request_resume();

    assert!(state.is_paused());
    assert!(!state.has_hotkey());
    assert!(state.has_retiring_hotkey());
    assert_eq!(state.hotkey_control.start_count(), 1, "不得创建替代线程");
    assert_eq!(initial.stop_calls(), 2);
    let errors = state.backend.errors();
    assert!(
        errors.iter().any(|text| text == RETIRING_HOTKEY_ERROR),
        "errors={errors:?}"
    );
    let timeouts = initial.stop_timeouts.lock().unwrap().clone();
    assert_eq!(timeouts, vec![Duration::from_secs(2), Duration::ZERO]);

    // 第二次恢复：poll 确认旧线程已退出，丢弃后启动替代线程并解除暂停。
    state.request_resume();

    assert!(!state.is_paused());
    assert!(state.has_hotkey());
    assert!(!state.has_retiring_hotkey());
    assert!(initial.exited());
    assert_eq!(state.hotkey_control.start_count(), 2);
    let replacement = state.hotkey_control.started(1).expect("替代线程");
    assert_eq!(replacement.options.hotkey, parse_hotkey("ctrl+alt+k").ok());
}

/// S1：恢复时新线程就绪失败且停止超时，旧线程转入 retiring；重试期间不创建新线程。
#[test]
fn s1_resume_ready_timeout_with_stop_timeout_blocks_retry_until_exit() {
    let config = config_with_hotkey("ctrl+alt+k");
    let state = TestState::new(config);
    state.set_paused(true);
    // 第一次恢复线程：wait_ready 超时，stop_timeout(2s) 超时，后续 poll 先失败后成功。
    state
        .hotkey_control
        .push_plan(Some(HotkeyError::Timeout), &[false, false, true]);
    // 确认退出后的重试线程。
    state.hotkey_control.push_plan(None, &[true]);

    state.request_resume();

    assert!(state.is_paused());
    assert!(!state.has_hotkey());
    assert!(state.has_retiring_hotkey());
    assert_eq!(state.hotkey_control.start_count(), 1);
    let first = state.hotkey_control.started(0).expect("第一次恢复的线程");
    assert!(!first.exited());
    let errors = state.backend.errors();
    assert!(
        errors.iter().any(|text| text.contains("未能在 5 秒内就绪")),
        "errors={errors:?}"
    );

    // 重试：旧线程尚未退出，不创建新线程。
    state.request_resume();
    assert!(state.is_paused());
    assert!(state.has_retiring_hotkey());
    assert_eq!(state.hotkey_control.start_count(), 1);
    let errors = state.backend.errors();
    assert!(
        errors.iter().any(|text| text == RETIRING_HOTKEY_ERROR),
        "errors={errors:?}"
    );

    // 旧线程确认退出后重试成功。
    state.request_resume();
    assert!(!state.is_paused());
    assert!(state.has_hotkey());
    assert!(!state.has_retiring_hotkey());
    assert!(first.exited());
    assert_eq!(state.hotkey_control.start_count(), 2);
}

/// S1：保存后更换热键时旧线程停止超时，不启动新热键；回滚也被尚未退出的旧线程阻塞，
/// 返回错误且配置未写入。
#[test]
fn s1_save_hotkey_change_blocked_by_retiring_thread() {
    let old = config_with("ctrl+alt+k", 50);
    let new = config_with("ctrl+alt+j", 80);
    let state = TestState::new(old.clone());
    // 初始线程：stop_timeout(2s) 超时；更换时的 poll 与回滚时的 poll 都仍未退出。
    state
        .hotkey_control
        .push_plan(None, &[false, false, false, true]);
    assert!(state.start_hotkey(&old).expect("初始热键应启动"));
    let initial = state.hotkey_control.started(0).expect("初始线程");

    let error = state
        .save_settings(&new)
        .expect_err("旧线程未退出时更换热键应失败");

    assert!(error.contains(RETIRING_HOTKEY_ERROR), "error={error}");
    assert!(state.has_retiring_hotkey());
    assert!(!state.has_hotkey(), "旧线程未退出时不得启动替代热键");
    assert!(!initial.exited());
    assert_eq!(state.hotkey_control.start_count(), 1, "不得创建替代线程");
    assert_eq!(initial.stop_calls(), 3);
    assert_eq!(state.config().hotkey, "ctrl+alt+k");
    assert_eq!(state.config().max_results, 50);
    assert!(state.backend.save_calls.lock().unwrap().is_empty());
}
