//! 开机自启：仅读写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的 `oh-my-listary` 值。

use std::ffi::c_void;
use std::path::PathBuf;

use crate::win::msg::wide;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW,
};
use windows::core::PCWSTR;

/// 当前用户 Run 键路径。
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// 本应用在 Run 键下的值名（与 `oml/autostart.py:11` 一致）。
pub const RUN_VALUE: &str = "oh-my-listary";

struct KeyGuard(HKEY);

impl Drop for KeyGuard {
    fn drop(&mut self) {
        // SAFETY: KeyGuard 只在 RegCreateKeyExW / RegOpenKeyExW 成功后构造，句柄有效且未重复关闭。
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn registry_error(operation: &str, status: WIN32_ERROR) -> String {
    format!("{operation} 失败（Win32 错误码 {}）", status.0)
}

/// 启动命令：优先同目录 `omlw.exe`，否则当前可执行文件，整体加双引号。
pub fn command_line() -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("omlw.exe"));
    let chosen = exe
        .parent()
        .map(|dir| dir.join("omlw.exe"))
        .filter(|candidate| candidate.is_file())
        .unwrap_or(exe);
    format!("\"{}\"", chosen.display())
}

/// 读取指定注册表键下的字符串值；不存在时返回 `Ok(None)`。
#[doc(hidden)]
pub fn read_registry_value(key_path: &str, value_name: &str) -> Result<Option<String>, String> {
    let subkey = wide(key_path);
    let name = wide(value_name);
    let mut size: u32 = 0;
    // SAFETY: 传入的宽字符串缓冲以 NUL 结尾且在该调用期间存活；输出指针均为空，仅查询所需字节数。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(registry_error("RegGetValueW(查询大小)", status));
    }
    if size == 0 {
        return Ok(Some(String::new()));
    }
    let mut buffer = vec![0u16; (size as usize).div_ceil(2) + 1];
    let mut capacity_bytes = u32::try_from(buffer.len() * 2).unwrap_or(u32::MAX);
    // SAFETY: buffer 可写且容量由 capacity_bytes 描述；键路径与值名宽字符串均以 NUL 结尾并保持存活。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            Some(&mut capacity_bytes),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(registry_error("RegGetValueW(读取)", status));
    }
    let length = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Ok(Some(String::from_utf16_lossy(&buffer[..length])))
}

/// 写入指定注册表键下的 `REG_SZ` 值（键不存在时创建）。
#[doc(hidden)]
pub fn write_registry_value(key_path: &str, value_name: &str, value: &str) -> Result<(), String> {
    let subkey = wide(key_path);
    let mut key = HKEY::default();
    // SAFETY: subkey 以 NUL 结尾并在调用期间存活；key 是有效的输出指针；类名与安全属性可省略。
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(registry_error("RegCreateKeyExW", status));
    }
    let _guard = KeyGuard(key);
    let name = wide(value_name);
    let data = wide(value);
    let mut bytes = Vec::with_capacity(data.len() * 2);
    for unit in &data {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    // SAFETY: key 已成功打开；name 为 NUL 结尾宽字符串；bytes 为含结尾 NUL 的宽字符 UTF-16LE 字节序列。
    let status = unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&bytes)) };
    if status != ERROR_SUCCESS {
        return Err(registry_error("RegSetValueExW", status));
    }
    Ok(())
}

/// 删除指定注册表键下的值；键或值不存在时返回 `Ok(false)`。
#[doc(hidden)]
pub fn delete_registry_value(key_path: &str, value_name: &str) -> Result<bool, String> {
    let subkey = wide(key_path);
    let mut key = HKEY::default();
    // SAFETY: subkey 以 NUL 结尾并存活；key 是有效输出指针。
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status != ERROR_SUCCESS {
        return Err(registry_error("RegOpenKeyExW", status));
    }
    let _guard = KeyGuard(key);
    let name = wide(value_name);
    // SAFETY: key 已成功打开且具备 KEY_SET_VALUE 权限；name 为以 NUL 结尾的宽字符串。
    let status = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status != ERROR_SUCCESS {
        return Err(registry_error("RegDeleteValueW", status));
    }
    Ok(true)
}

/// 删除空的临时测试键；不存在时返回 `Ok(false)`。
#[doc(hidden)]
pub fn delete_registry_key(key_path: &str) -> Result<bool, String> {
    let subkey = wide(key_path);
    // SAFETY: subkey 为以 NUL 结尾并存活；调用方保证该键下无子键（测试清理专用）。
    let status = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status != ERROR_SUCCESS {
        return Err(registry_error("RegDeleteKeyW", status));
    }
    Ok(true)
}

/// 当前用户是否已注册开机自启。
pub fn is_enabled() -> Result<bool, String> {
    read_registry_value(RUN_KEY, RUN_VALUE).map(|value| value.is_some())
}

/// 开启或关闭当前用户开机自启。
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        let command = command_line();
        write_registry_value(RUN_KEY, RUN_VALUE, &command)
    } else {
        delete_registry_value(RUN_KEY, RUN_VALUE).map(|_| ())
    }
}
