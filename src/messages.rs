//! 跨线程消息号与 IPC 常量。
//!
//! 本文件在 R0 后冻结，其他 lane 不得修改；新增消息号需要先改设计文档。

use windows::Win32::UI::WindowsAndMessaging::WM_APP;

/// 热键线程通知主线程（`WM_HOTKEY` 已注册/双 Ctrl 触发）。
pub const WM_APP_HOTKEY: u32 = WM_APP + 1;
/// 托盘线程通知主线程（托盘图标回调、菜单命令等）。
pub const WM_APP_TRAY: u32 = WM_APP + 2;
/// 控制线程通知主线程（`oml` CLI / 单实例转发指令）。
pub const WM_APP_CONTROL: u32 = WM_APP + 3;
/// 文件搜索线程向面板投递结果（`lparam` 指向 `FileResults`）。
pub const WM_APP_FILE_RESULT: u32 = WM_APP + 11;

/// 热键通知来源，对应 `WM_APP_HOTKEY` 的 `wparam`。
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
    pub fn as_u32(&self) -> u32 {
        *self as u32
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

/// 控制请求，对应 `WM_APP_CONTROL` 的 `wparam`。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlAction {
    /// 显示面板。
    Show = 1,
    /// 隐藏面板。
    Hide = 2,
    /// 切换面板显示状态。
    Toggle = 3,
    /// 暂停文件索引/搜索。
    Pause = 4,
    /// 恢复文件索引/搜索。
    Resume = 5,
    /// 重新读取配置文件。
    ReloadConfig = 6,
    /// 退出常驻进程。
    Exit = 7,
    /// 重启常驻进程。
    Restart = 8,
}

impl ControlAction {
    /// 转换为消息参数使用的 `u32`。
    pub fn as_u32(&self) -> u32 {
        *self as u32
    }

    /// 从消息参数还原控制动作；未知值返回 `None`。
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Show),
            2 => Some(Self::Hide),
            3 => Some(Self::Toggle),
            4 => Some(Self::Pause),
            5 => Some(Self::Resume),
            6 => Some(Self::ReloadConfig),
            7 => Some(Self::Exit),
            8 => Some(Self::Restart),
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
            WM_APP_HOTKEY,
            WM_APP_TRAY,
            WM_APP_CONTROL,
            WM_APP_FILE_RESULT,
        ];
        for (i, a) in ids.iter().enumerate() {
            assert!(*a >= WM_APP);
            for b in &ids[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn hotkey_source_round_trips() {
        for source in [HotkeySource::Hotkey, HotkeySource::DoubleCtrl] {
            assert_eq!(HotkeySource::from_u32(source.as_u32()), Some(source));
            assert_eq!(source.as_u32(), source as u32);
        }
        assert_eq!(HotkeySource::from_u32(0), None);
        assert_eq!(HotkeySource::from_u32(3), None);
    }

    #[test]
    fn control_action_round_trips() {
        let all = [
            ControlAction::Show,
            ControlAction::Hide,
            ControlAction::Toggle,
            ControlAction::Pause,
            ControlAction::Resume,
            ControlAction::ReloadConfig,
            ControlAction::Exit,
            ControlAction::Restart,
        ];
        for action in all {
            assert_eq!(ControlAction::from_u32(action.as_u32()), Some(action));
            assert_eq!(action.as_u32(), action as u32);
        }
        assert_eq!(ControlAction::from_u32(0), None);
        assert_eq!(ControlAction::from_u32(9), None);
    }
}
