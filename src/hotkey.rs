//! 全局热键注册、低级键盘钩子与双 Ctrl 检测（INPUT lane 实现）。

use std::fmt;
use std::time::Duration;

/// 解析热键文本（如 `"ctrl+g"`、`"alt+space"`）为 `(modifiers, vk)`。
///
/// 修饰键位掩码使用 Win32 `MOD_*`，主键使用 `VK_*`。
pub fn parse_hotkey(_spec: &str) -> Result<(u32, u32), String> {
    Err("未实现：hotkey".to_string())
}

/// 双击 Ctrl 状态机（基于低级键盘钩子输入）。
#[derive(Debug, Default)]
pub struct DoubleCtrlDetector;

impl DoubleCtrlDetector {
    /// `window_ms` 为两次 Ctrl 抬起之间允许的最大间隔（毫秒）。
    pub fn new(_window_ms: u32) -> Self {
        Self
    }

    /// 清除尚未完成的按键序列。
    pub fn reset(&mut self) {}

    /// 喂入一次按键事件，返回本次事件是否构成双 Ctrl 触发。
    pub fn feed(&mut self, _vk: u32, _is_down: bool, _now_ms: u64) -> bool {
        false
    }
}

/// 热键线程配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyOptions {
    pub hotkey: Option<(u32, u32)>,
    pub double_ctrl: bool,
    pub double_ctrl_ms: u32,
}

impl Default for HotkeyOptions {
    fn default() -> Self {
        Self {
            hotkey: None,
            double_ctrl: false,
            double_ctrl_ms: 350,
        }
    }
}

/// 热键线程启动/注册错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    Timeout,
    RegistrationFailed(String),
    Stopped,
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "热键线程启动超时"),
            Self::RegistrationFailed(message) => write!(f, "热键注册失败：{message}"),
            Self::Stopped => write!(f, "热键线程已停止"),
        }
    }
}

impl std::error::Error for HotkeyError {}

/// 热键线程句柄。
#[derive(Debug, Default)]
pub struct HotkeyThread;

impl HotkeyThread {
    /// 启动热键线程；就绪或失败通过 `wait_ready` 获取。
    pub fn start(_options: HotkeyOptions, _notify_hwnd: isize) -> Self {
        Self
    }

    /// 等待线程完成消息循环初始化与热键注册。
    pub fn wait_ready(&self, _timeout: Duration) -> Result<(), HotkeyError> {
        Err(HotkeyError::RegistrationFailed(
            "未实现：hotkey".to_string(),
        ))
    }

    /// 停止线程：`PostThreadMessageW(WM_QUIT)` + join，并注销热键/钩子。
    pub fn stop(&mut self) {}
}
