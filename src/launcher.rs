//! 打开文件、定位文件与打开所在文件夹（FILES lane 实现）。

use std::path::Path;

use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::filesearch::FileHit;
use crate::win::msg::wide;

/// 用系统默认程序打开文件/文件夹。
pub fn open_file(hit: &FileHit) -> Result<(), String> {
    let path = hit_path(hit);
    let operation = wide("open");
    let file = wide(&path);
    // SAFETY: 各字符串在调用期间有效且以 NUL 结尾；不传参数与工作目录。
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code > 32 {
        return Ok(());
    }
    let message = format!("打开文件失败：{path}（ShellExecuteW 返回 {code}）");
    crate::logging::error(&message);
    Err(message)
}

/// 在资源管理器中选中指定文件/文件夹。
pub fn locate_file(hit: &FileHit) -> Result<(), String> {
    let path = hit_path(hit);
    if path.is_empty() || !Path::new(&path).exists() {
        let message = format!("定位文件失败：路径不存在：{path}");
        crate::logging::error(&message);
        return Err(message);
    }
    let operation = wide("open");
    let program = wide("explorer.exe");
    let parameters = wide(&format!("/select,\"{path}\""));
    // SAFETY: 各字符串在调用期间有效且以 NUL 结尾。
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(program.as_ptr()),
            PCWSTR(parameters.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code > 32 {
        return Ok(());
    }
    let message = format!("定位文件失败：{path}（ShellExecuteW 返回 {code}）");
    crate::logging::error(&message);
    Err(message)
}

fn hit_path(hit: &FileHit) -> String {
    if hit.parent.is_empty() {
        hit.name.clone()
    } else if hit.parent.ends_with('\\') || hit.parent.ends_with('/') {
        format!("{}{}", hit.parent, hit.name)
    } else {
        format!("{}\\{}", hit.parent, hit.name)
    }
}

/// 以无控制台方式启动常驻实例（omlw.exe），继承当前环境变量；找不到 omlw.exe 返回 Err。
pub fn launch_detached() -> Result<(), String> {
    Err("Pass 2 未实现：launcher::launch_detached".to_string())
}
