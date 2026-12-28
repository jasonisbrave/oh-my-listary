//! 进程间控制消息常量和协议编码测试（移植自 tests/test_protocol.py 与 tests/test_autostart.py）。

use oml::autostart::RUN_VALUE;
use oml::messages::{CONTROL_TITLE, ControlAction, WM_APP_TRAY, WM_CONTROL};
use oml::win::window::WindowItem;

#[test]
fn py_control_constants() {
    assert_eq!(WM_CONTROL, 0x8001);
    assert_eq!(WM_APP_TRAY, 0x8002);
    assert_eq!(CONTROL_TITLE, "oh-my-listary-tray");
    assert_eq!(ControlAction::Toggle.as_u32(), 1);
    assert_eq!(ControlAction::Exit.as_u32(), 2);
    assert_eq!(ControlAction::Settings.as_u32(), 3);
    assert_eq!(ControlAction::Pause.as_u32(), 4);
    assert_eq!(ControlAction::Resume.as_u32(), 5);
    assert_eq!(ControlAction::ToggleAutostart.as_u32(), 6);
    assert_eq!(ControlAction::RebuildIndex.as_u32(), 7);
    for (value, action) in [
        (1, ControlAction::Toggle),
        (2, ControlAction::Exit),
        (3, ControlAction::Settings),
        (4, ControlAction::Pause),
        (5, ControlAction::Resume),
        (6, ControlAction::ToggleAutostart),
        (7, ControlAction::RebuildIndex),
    ] {
        assert_eq!(ControlAction::from_u32(value), Some(action));
    }
    assert_eq!(ControlAction::from_u32(0), None);
    assert_eq!(ControlAction::from_u32(8), None);
}

#[test]
fn py_autostart_run_value_matches_python() {
    assert_eq!(RUN_VALUE, "oh-my-listary");
}

#[test]
fn py_default_autostart_command_is_quoted_current_launcher() {
    let command = oml::autostart::command_line();
    assert!(command.starts_with('"') && command.ends_with('"'));
    let inner = &command[1..command.len() - 1];
    assert!(!inner.is_empty());
    // 只读取当前测试可执行文件与可能存在的同目录 omlw.exe 路径；不写注册表。
    let current = std::env::current_exe().expect("当前测试可执行文件路径");
    let expected_sibling = current.parent().map(|dir| dir.join("omlw.exe"));
    match expected_sibling {
        Some(sibling) if sibling.is_file() => {
            assert_eq!(inner, sibling.display().to_string());
        }
        _ => assert_eq!(inner, current.display().to_string()),
    }
}

#[test]
fn cli_window_item_for_ranking_is_plain_data() {
    let item = WindowItem {
        hwnd: 1,
        title: "编辑器".to_string(),
        class_name: "Notepad".to_string(),
        pid: 2,
        exe_path: String::new(),
        exe_name: "Notepad.exe".to_string(),
        aumid: None,
    };
    let scored = oml::search::score_window("note", &item).expect("应匹配");
    assert!(scored.score > 0);
}
