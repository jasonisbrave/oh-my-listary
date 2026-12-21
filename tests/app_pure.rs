use oml::app::{
    TrayEvent, control_action_from_wparam, replacement_allowed, tray_event_from_lparam,
};
use oml::messages::ControlAction;

#[test]
fn tray_event_maps_v4_events_and_unknown() {
    // 低字是事件；高位（图标 ID）不应影响判定。
    assert_eq!(tray_event_from_lparam(0x0202), TrayEvent::LeftClick);
    assert_eq!(tray_event_from_lparam(0x0400), TrayEvent::LeftClick);
    assert_eq!(tray_event_from_lparam(0x0401), TrayEvent::LeftClick);
    assert_eq!(tray_event_from_lparam(0x007B), TrayEvent::ContextMenu);
    assert_eq!(tray_event_from_lparam(0x0205), TrayEvent::ContextMenu);
    assert_eq!(tray_event_from_lparam(0x0001_0202), TrayEvent::LeftClick);
    assert_eq!(tray_event_from_lparam(0x0001_007B), TrayEvent::ContextMenu);

    for unknown in [0, 0x0200, 0x0201, 0x0203, 0x0402, 0xFFFF, -1] {
        assert_eq!(
            tray_event_from_lparam(unknown),
            TrayEvent::Other,
            "lparam=0x{:X}",
            unknown as usize
        );
    }
}

#[test]
fn control_action_parses_all_variants_and_unknown() {
    let cases = [
        (ControlAction::Toggle, 1u32),
        (ControlAction::Exit, 2),
        (ControlAction::Settings, 3),
        (ControlAction::Pause, 4),
        (ControlAction::Resume, 5),
        (ControlAction::ToggleAutostart, 6),
        (ControlAction::RebuildIndex, 7),
    ];
    for (action, raw) in cases {
        assert_eq!(action.as_u32(), raw);
        assert_eq!(control_action_from_wparam(raw as usize), Some(action));
    }

    for unknown in [0usize, 8, 99, u32::MAX as usize + 1] {
        assert_eq!(control_action_from_wparam(unknown), None);
    }
}

#[test]
fn replacement_hotkey_allowed_only_when_no_retiring_or_retiring_exited() {
    let cases = [
        (None, true, "没有正在退出的旧线程"),
        (Some(true), true, "旧线程已确认退出"),
        (Some(false), false, "旧线程尚未退出时必须等待"),
    ];
    for (retiring_exited, expected, reason) in cases {
        assert_eq!(
            replacement_allowed(retiring_exited),
            expected,
            "{reason}: {retiring_exited:?}"
        );
    }
}
