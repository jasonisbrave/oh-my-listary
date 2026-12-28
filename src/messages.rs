//! 跨线程消息号与控制码。
//!
//! 本文件在 R0 后冻结，其他 lane 不得修改；新增消息号或控制码需要先改设计文档。
//! 消息号与控制码沿用 Python 实现（`oml/win32api.py:560-576`），切换后外部 CLI/脚本无需改动。

use windows::Win32::UI::WindowsAndMessaging::WM_APP;

/// 控制请求（CLI 等外部进程也向控制窗口发送这条消息）。
pub const WM_CONTROL: u32 = WM_APP + 1;
/// 托盘回调消息（`lParam` 为鼠标消息）。
pub const WM_APP_TRAY: u32 = WM_APP + 2;
/// 文件搜索结果（`lParam` 指向堆上的 `FileResults`，所有权规则见设计文档 §4）。
pub const WM_APP_FILE_RESULT: u32 = WM_APP + 11;
/// 热键线程通知控制窗口（`wParam` 为 `HotkeySource`，仅本进程内部使用）。
pub const WM_APP_HOTKEY: u32 = WM_APP + 12;
/// Everything 探测结果：wParam 1 = 可用，0 = 不可用。仅本进程内部使用。
pub const WM_APP_PROBE_RESULT: u32 = WM_APP + 13;
/// 一次完整扫描（全量 / 重建 / 强制补偿）结束：由索引服务扫描线程经 `PostMessage` 投递，无参数。
/// 仅本进程内部使用（`WM_APP + 14` 已被 `win::msg::WM_APP_INDEX_SWITCHED` 占用）。
pub const WM_APP_SCAN_FINISHED: u32 = WM_APP + 15;
/// 控制窗口标题（控制窗口类名为 `omlTrayWindow`）。
pub const CONTROL_TITLE: &str = "oh-my-listary-tray";

/// 热键通知来源，对应 `WM_APP_HOTKEY` 的 `wParam`。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeySource {
    /// 全局热键（`RegisterHotKey` / `WM_HOTKEY`）。
    Hotkey = 1,
    /// 双击 Ctrl（低级键盘钩子）。
    DoubleCtrl = 2,
}

impl HotkeySource {
    /// 转换为消息参数使用的 `u32`。
    pub fn as_u32(self) -> u32 {
        self as u32
    }

    /// 从消息参数还原来源；未知值返回 `None`。
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Hotkey),
            2 => Some(Self::DoubleCtrl),
            _ => None,
        }
    }
}

/// 控制请求，对应 `WM_CONTROL` 的 `wParam`。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlAction {
    /// 切换面板显示状态。
    Toggle = 1,
    /// 退出常驻进程。
    Exit = 2,
    /// 打开设置窗口。
    Settings = 3,
    /// 暂停热键（面板与托盘仍可用）。
    Pause = 4,
    /// 恢复热键。
    Resume = 5,
    /// 切换开机自启。
    ToggleAutostart = 6,
    /// 重建文件索引。
    RebuildIndex = 7,
}

impl ControlAction {
    /// 转换为消息参数使用的 `u32`。
    pub fn as_u32(self) -> u32 {
        self as u32
    }

    /// 从消息参数还原控制动作；未知值返回 `None`。
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Toggle),
            2 => Some(Self::Exit),
            3 => Some(Self::Settings),
            4 => Some(Self::Pause),
            5 => Some(Self::Resume),
            6 => Some(Self::ToggleAutostart),
            7 => Some(Self::RebuildIndex),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_ids_are_distinct_and_in_app_range() {
        let ids = [
            WM_CONTROL,
            WM_APP_TRAY,
            WM_APP_FILE_RESULT,
            WM_APP_HOTKEY,
            WM_APP_PROBE_RESULT,
            WM_APP_SCAN_FINISHED,
        ];
        assert_eq!(WM_CONTROL, WM_APP + 1);
        assert_eq!(WM_APP_TRAY, WM_APP + 2);
        assert_eq!(WM_APP_FILE_RESULT, WM_APP + 11);
        assert_eq!(WM_APP_HOTKEY, WM_APP + 12);
        assert_eq!(WM_APP_PROBE_RESULT, WM_APP + 13);
        assert_eq!(WM_APP_SCAN_FINISHED, WM_APP + 15);
        assert_eq!(CONTROL_TITLE, "oh-my-listary-tray");
        for (i, a) in ids.iter().enumerate() {
            assert!(*a >= WM_APP);
            for b in &ids[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn hotkey_source_round_trips() {
        let all = [(HotkeySource::Hotkey, 1), (HotkeySource::DoubleCtrl, 2)];
        for (source, value) in all {
            assert_eq!(source.as_u32(), value);
            assert_eq!(HotkeySource::from_u32(value), Some(source));
        }
        assert_eq!(HotkeySource::from_u32(0), None);
        assert_eq!(HotkeySource::from_u32(3), None);
    }

    #[test]
    fn control_action_round_trips() {
        let all = [
            (ControlAction::Toggle, 1),
            (ControlAction::Exit, 2),
            (ControlAction::Settings, 3),
            (ControlAction::Pause, 4),
            (ControlAction::Resume, 5),
            (ControlAction::ToggleAutostart, 6),
            (ControlAction::RebuildIndex, 7),
        ];
        for (action, value) in all {
            assert_eq!(action.as_u32(), value);
            assert_eq!(ControlAction::from_u32(value), Some(action));
        }
        assert_eq!(ControlAction::from_u32(0), None);
        assert_eq!(ControlAction::from_u32(8), None);
    }
}
