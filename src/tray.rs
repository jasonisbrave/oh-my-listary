//! 系统托盘图标与右键菜单（SYS lane 实现）。

/// 托盘菜单命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrayCommand {
    Toggle,
    Pause,
    Resume,
    ToggleAutostart,
    EditConfig,
    ReloadConfig,
    Settings,
    RebuildIndex,
    Exit,
}

/// 托盘菜单项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub cmd: TrayCommand,
    pub label: String,
    pub checked: bool,
    /// 是否为默认菜单项（粗体显示）；Rust 关键字字段使用原始标识符 `r#default`。
    pub r#default: bool,
}

/// 托盘图标句柄。
#[derive(Debug)]
pub struct Tray;

impl Tray {
    /// 添加托盘图标并绑定通知窗口。
    pub fn new(_notify_hwnd: isize, _tooltip: &str, _hicon: isize) -> Result<Tray, String> {
        Err("未实现：tray".to_string())
    }

    /// 更新悬停提示文本。
    pub fn set_tooltip(&self, _text: &str) -> bool {
        false
    }

    /// 在托盘图标附近弹出菜单；选择后返回对应命令。
    pub fn pick_menu(&self, _hwnd: isize, _items: &[TrayMenuItem]) -> Option<TrayCommand> {
        None
    }

    /// 移除托盘图标。
    pub fn remove(&self) -> bool {
        false
    }
}
