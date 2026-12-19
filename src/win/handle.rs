//! Win32 句柄 RAII 封装。
//!
//! 约定：跨模块只传 `isize`（见设计文档 §4），进入本模块时再还原成 `windows` 类型。
//! 四种包装对应四种释放函数，接口一致：
//!
//! | 类型 | 释放函数 | 适用句柄 |
//! | --- | --- | --- |
//! | [`OwnedHandle`] | `CloseHandle` | 互斥量、事件、线程、文件 |
//! | [`OwnedGdiObject`] | `DeleteObject` | `HFONT`、`HBRUSH`、`HPEN`、`HBITMAP`、区域 |
//! | [`OwnedIcon`] | `DestroyIcon` | `HICON`、`HCURSOR` |
//! | [`OwnedMenu`] | `DestroyMenu` | `HMENU` |
//!
//! 包装只保证「不重复释放」；选进过 DC 的 GDI 对象要先换回旧对象再释放，借用来的句柄
//! （`GetStockObject`、系统光标、`BeginPaint` 的 DC）不要包进来。

use std::ffi::c_void;

use crate::win::error::{WinError, check_bool};

/// 接管一个非空句柄；空句柄视为失败并取 `GetLastError()`。
macro_rules! owned_resource {
    ($(#[$doc:meta])* $name:ident, $close:path, $what:literal) => {
        $(#[$doc])*
        #[derive(Debug)]
        pub struct $name {
            raw: Option<isize>,
        }

        impl $name {
            /// 接管一个非空句柄；空句柄视为失败并取 `GetLastError()`。
            pub fn new(raw: isize) -> Result<Self, WinError> {
                if raw == 0 {
                    return Err(WinError::last());
                }
                Ok(Self { raw: Some(raw) })
            }

            /// 句柄数值；已释放时为 0。
            pub fn raw(&self) -> isize {
                self.raw.unwrap_or(0)
            }

            /// 是否仍持有句柄。
            pub fn is_valid(&self) -> bool {
                self.raw.is_some()
            }

            /// 交出所有权但不释放（例如把句柄移交给系统或调用方）。
            pub fn into_raw(mut self) -> isize {
                self.raw.take().unwrap_or(0)
            }

            /// 立即释放；可重复调用，未持有句柄时返回 `Ok(())`。
            pub fn close(&mut self) -> Result<(), WinError> {
                match self.raw.take() {
                    Some(raw) => $close(raw),
                    None => Ok(()),
                }
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                if let Err(err) = self.close() {
                    crate::logging::warn(&format!("释放{}失败：{}", $what, err));
                }
            }
        }

        // 句柄由 owning 线程移交，不在多线程间共享释放。
        unsafe impl Send for $name {}
    };
}

fn close_handle(raw: isize) -> Result<(), WinError> {
    unsafe {
        windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(
            raw as *mut c_void,
        ))
    }
    .map_err(|err| WinError::from_core(&err))
}

fn delete_object(raw: isize) -> Result<(), WinError> {
    check_bool(unsafe {
        windows::Win32::Graphics::Gdi::DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(
            raw as *mut c_void,
        ))
    })
}

fn destroy_icon(raw: isize) -> Result<(), WinError> {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::DestroyIcon(
            windows::Win32::UI::WindowsAndMessaging::HICON(raw as *mut c_void),
        )
    }
    .map_err(|err| WinError::from_core(&err))
}

fn destroy_menu(raw: isize) -> Result<(), WinError> {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::DestroyMenu(
            windows::Win32::UI::WindowsAndMessaging::HMENU(raw as *mut c_void),
        )
    }
    .map_err(|err| WinError::from_core(&err))
}

owned_resource!(
    /// 内核句柄，释放时 `CloseHandle`。
    OwnedHandle,
    close_handle,
    "内核句柄"
);

owned_resource!(
    /// GDI 对象（`HFONT`、`HBRUSH`、`HPEN`、`HBITMAP`、区域），释放时 `DeleteObject`。
    OwnedGdiObject,
    delete_object,
    "GDI 对象"
);

owned_resource!(
    /// 图标或光标，释放时 `DestroyIcon`。
    OwnedIcon,
    destroy_icon,
    "图标"
);

owned_resource!(
    /// 菜单，释放时 `DestroyMenu`。
    OwnedMenu,
    destroy_menu,
    "菜单"
);
