//! 系统托盘图标与右键菜单（SYS lane 实现）。

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, GetCursorPos, HICON, HMENU, MENUITEMINFOW, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MFS_CHECKED, MFS_DEFAULT, MIIM_STATE, SetForegroundWindow,
    SetMenuItemInfoW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
};
use windows::core::PCWSTR;

use crate::messages::WM_APP_TRAY;
use crate::win::error::WinError;
use crate::win::handle::OwnedMenu;
use crate::win::msg::{hwnd, post_message, wide};

const TRAY_UID: u32 = 1;
/// `szTip` 共 128 个 UTF-16 码元，最后一个留给 NUL。
const TIP_MAX_UNITS: usize = 127;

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
pub struct Tray {
    notify_hwnd: isize,
    uid: u32,
    hicon_raw: isize,
    tooltip: RefCell<String>,
    removed: Cell<bool>,
}

fn hicon(raw: isize) -> HICON {
    HICON(raw as *mut c_void)
}

fn hmenu(raw: isize) -> HMENU {
    HMENU(raw as *mut c_void)
}

fn notify_data(notify_hwnd: isize, uid: u32) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd(notify_hwnd),
        uID: uid,
        ..Default::default()
    }
}

fn fill_tip(data: &mut NOTIFYICONDATAW, text: &str) {
    data.szTip = [0u16; 128];
    for (slot, unit) in data
        .szTip
        .iter_mut()
        .zip(text.encode_utf16().take(TIP_MAX_UNITS))
    {
        *slot = unit;
    }
}

/// 构造托盘弹出菜单；空标签项为分隔线，选中项的命令 ID 为「下标 + 1」。
fn build_menu(items: &[TrayMenuItem]) -> Result<OwnedMenu, WinError> {
    // SAFETY: `CreatePopupMenu` 无参数；成功返回新建的空弹出菜单句柄。
    let raw = unsafe { CreatePopupMenu() }?;
    let menu = OwnedMenu::new(raw.0 as isize)?;
    for (index, item) in items.iter().enumerate() {
        let id = index + 1;
        let handle = hmenu(menu.raw());
        if item.label.is_empty() {
            // SAFETY: `handle` 是有效菜单句柄；分隔线不读取标签字符串。
            unsafe { AppendMenuW(handle, MF_SEPARATOR, 0, PCWSTR::null()) }?;
            continue;
        }
        let mut flags = MF_STRING;
        if item.checked {
            flags |= MF_CHECKED;
        }
        let label = wide(&item.label);
        // SAFETY: `handle` 有效，`label` 在调用期间存活且以 NUL 结尾。
        unsafe { AppendMenuW(handle, flags, id, PCWSTR(label.as_ptr())) }?;
        if item.r#default {
            let state = if item.checked {
                MFS_DEFAULT | MFS_CHECKED
            } else {
                MFS_DEFAULT
            };
            // SAFETY: `MENUITEMINFOW` 是纯 POD 结构，全零是合法初值；随后填写所需字段。
            let mut info: MENUITEMINFOW = unsafe { std::mem::zeroed() };
            info.cbSize = size_of::<MENUITEMINFOW>() as u32;
            info.fMask = MIIM_STATE;
            info.fState = state;
            // SAFETY: `handle` 与 `id` 对应刚追加的菜单项，`info` 已完整初始化并在调用期间存活。
            unsafe { SetMenuItemInfoW(handle, id as u32, false, &info) }?;
        }
    }
    Ok(menu)
}

impl Tray {
    /// 添加托盘图标并绑定通知窗口。
    pub fn new(notify_hwnd: isize, tooltip: &str, hicon_raw: isize) -> Result<Tray, String> {
        if notify_hwnd == 0 {
            return Err("添加托盘图标失败：通知窗口句柄为空".to_string());
        }
        let mut data = notify_data(notify_hwnd, TRAY_UID);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_APP_TRAY;
        data.hIcon = hicon(hicon_raw);
        fill_tip(&mut data, tooltip);
        // SAFETY: `data` 已按 API 要求填写 cbSize、窗口、ID、标志、回调消息、图标和提示文本。
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
        if !added {
            return Err("添加托盘图标失败".to_string());
        }
        let mut version = notify_data(notify_hwnd, TRAY_UID);
        // `Anonymous.uVersion` 是 `NIM_SETVERSION` 使用的联合体成员。
        version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `version` 已填写 cbSize、窗口、ID 和版本号，其余字段不影响本消息。
        let versioned = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &version) }.as_bool();
        if !versioned {
            // SAFETY: `data` 仍描述刚添加的图标，用于回滚删除。
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
            return Err("设置托盘图标版本失败".to_string());
        }
        Ok(Tray {
            notify_hwnd,
            uid: TRAY_UID,
            hicon_raw,
            tooltip: RefCell::new(tooltip.to_string()),
            removed: Cell::new(false),
        })
    }

    /// 更新悬停提示文本。
    pub fn set_tooltip(&self, text: &str) -> bool {
        if self.removed.get() {
            return false;
        }
        let mut data = notify_data(self.notify_hwnd, self.uid);
        data.uFlags = NIF_TIP;
        fill_tip(&mut data, text);
        // SAFETY: `data` 已填写 cbSize、窗口、ID 和提示文本，用于修改现有托盘图标。
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool();
        if ok {
            *self.tooltip.borrow_mut() = text.to_string();
        }
        ok
    }

    /// `TaskbarCreated` 广播后重新添加托盘图标（已存在也视为成功），并恢复 v4 回调格式。
    pub fn re_add(&self) -> bool {
        if self.removed.get() {
            return false;
        }
        let mut data = notify_data(self.notify_hwnd, self.uid);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_APP_TRAY;
        data.hIcon = hicon(self.hicon_raw);
        let tip = self.tooltip.borrow();
        fill_tip(&mut data, tip.as_str());
        // SAFETY: `data` 已填写 cbSize、窗口、ID、回调消息、图标和提示文本。
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
        if !added {
            // 图标仍存在时 `NIM_ADD` 会失败，改用 `NIM_MODIFY` 刷新数据并视为成功。
            // SAFETY: `data` 同上，是合法的 NOTIFYICONDATAW。
            let modified = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool();
            if !modified {
                return false;
            }
        }
        drop(tip);
        let mut version = notify_data(self.notify_hwnd, self.uid);
        version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `version` 已填写 cbSize、窗口、ID 和版本号。
        unsafe { Shell_NotifyIconW(NIM_SETVERSION, &version) }.as_bool()
    }

    /// 在托盘图标附近弹出菜单；选择后返回对应命令。
    ///
    /// 不借用 `&self`：`TrackPopupMenu` 的模态循环会重入控制窗口，调用方应先在短借用中
    /// 准备菜单项，再在无借用状态下弹出，返回后另起短借用处理命令。
    pub fn pick_menu(hwnd_raw: isize, items: &[TrayMenuItem]) -> Option<TrayCommand> {
        let menu = build_menu(items).ok()?;
        let target = hwnd(hwnd_raw);
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: `point` 是有效可写变量；失败时保持 (0, 0)。
        let got_cursor = unsafe { GetCursorPos(&mut point) }.is_ok();
        if !got_cursor {
            point = POINT { x: 0, y: 0 };
        }
        // SAFETY: `target` 是调用方传入的通知窗口句柄，无指针参数。
        let _ = unsafe { SetForegroundWindow(target) };
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
        // SAFETY: `menu` 由 `OwnedMenu` 持有并存活到调用结束；`target` 作为拥有者窗口；
        // 未使用保留区与排除矩形参数。
        let selected = unsafe {
            TrackPopupMenu(
                hmenu(menu.raw()),
                flags,
                point.x,
                point.y,
                None,
                target,
                None,
            )
        }
        .0;
        let _ = post_message(hwnd_raw, WM_NULL, 0, 0);
        let index = usize::try_from(selected).ok()?.checked_sub(1)?;
        items.get(index).map(|item| item.cmd)
    }

    /// 移除托盘图标。
    pub fn remove(&self) -> bool {
        if self.removed.get() {
            return false;
        }
        self.removed.set(true);
        let data = notify_data(self.notify_hwnd, self.uid);
        // SAFETY: `data` 已填写 cbSize、窗口与 ID，用于删除已添加的托盘图标。
        unsafe { Shell_NotifyIconW(NIM_DELETE, &data) }.as_bool()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if !self.removed.get() {
            let _ = self.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::GetMenuItemCount;

    #[test]
    fn build_menu_counts_items_and_separators() {
        let items = vec![
            TrayMenuItem {
                cmd: TrayCommand::Toggle,
                label: "显示/隐藏".to_string(),
                checked: false,
                r#default: true,
            },
            TrayMenuItem {
                cmd: TrayCommand::Pause,
                label: String::new(),
                checked: false,
                r#default: false,
            },
            TrayMenuItem {
                cmd: TrayCommand::ToggleAutostart,
                label: "开机自启".to_string(),
                checked: true,
                r#default: false,
            },
            TrayMenuItem {
                cmd: TrayCommand::Exit,
                label: "退出".to_string(),
                checked: false,
                r#default: false,
            },
        ];
        let menu = build_menu(&items).expect("构造托盘菜单失败");
        // SAFETY: `menu` 持有有效菜单句柄且在本调用期间存活。
        let count = unsafe { GetMenuItemCount(Some(hmenu(menu.raw()))) };
        assert_eq!(count, items.len() as i32);
    }
}
