//! 打开文件、定位文件与打开所在文件夹（FILES lane 实现）。

use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::filesearch::FileHit;
use crate::win::handle::OwnedHandle;
use crate::win::msg::wide;

/// 同目录常驻实例可执行文件名。
#[doc(hidden)]
pub const LAUNCHER_EXE_NAME: &str = "omlw.exe";
/// 分离进程标志：`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`。
#[doc(hidden)]
pub const LAUNCH_CREATION_FLAGS: u32 = DETACHED_PROCESS.0 | CREATE_NEW_PROCESS_GROUP.0;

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

/// 按 Windows 命令行规则用双引号包裹单个参数（反斜杠与引号转义）。
#[doc(hidden)]
pub fn quote_arg(arg: &str) -> String {
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(ch);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// 拼装无控制台启动命令行（唯一参数为 `omlw.exe` 路径，带引号）。
#[doc(hidden)]
pub fn build_launch_command(launcher: &Path) -> String {
    quote_arg(&launcher.to_string_lossy())
}

/// 解析同目录 `omlw.exe` 路径；不存在时返回中文错误。
#[doc(hidden)]
pub fn resolve_launcher_path(current_exe: &Path) -> Result<PathBuf, String> {
    let Some(dir) = current_exe.parent() else {
        return Err(format!(
            "无法确定当前可执行文件所在目录，找不到同目录的 {LAUNCHER_EXE_NAME}"
        ));
    };
    let candidate = dir.join(LAUNCHER_EXE_NAME);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(format!(
            "未找到同目录的 {LAUNCHER_EXE_NAME}：{}",
            candidate.display()
        ))
    }
}

fn create_nul_handle() -> Result<OwnedHandle, String> {
    let name = wide("NUL");
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: BOOL(1),
    };
    // SAFETY: `name` 是以 NUL 结尾的宽字符串且在本调用期间存活；`attributes` 是有效结构；
    // 读取/写入共享的 NUL 设备句柄随后由 `OwnedHandle` 关闭。
    let raw = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&attributes),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|err| format!("打开 NUL 设备失败：{err}"))?;
    OwnedHandle::new(raw.0 as isize).map_err(|err| format!("接管 NUL 设备句柄失败：{err}"))
}

fn spawn_detached(launcher: &Path) -> Result<(), String> {
    let application = wide(&launcher.to_string_lossy());
    let mut command = wide(&build_launch_command(launcher));
    let nul = create_nul_handle()?;
    let nul_raw = HANDLE(nul.raw() as *mut c_void);
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: nul_raw,
        hStdOutput: nul_raw,
        hStdError: nul_raw,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: 应用路径与可变命令行缓冲均为以 NUL 结尾的宽字符串并在调用期间存活；
    // NUL 句柄可继承且处于有效状态；不传环境块表示继承当前环境变量；`startup`/`info` 有效。
    unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            PROCESS_CREATION_FLAGS(LAUNCH_CREATION_FLAGS),
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )
    }
    .map_err(|err| {
        format!(
            "启动 {} 失败（{}）：{err}",
            launcher.display(),
            err.code().0
        )
    })?;

    // 子进程独立运行；关闭本进程持有的进程/线程句柄即可。
    if let Ok(handle) = OwnedHandle::new(info.hThread.0 as isize) {
        drop(handle);
    }
    if let Ok(handle) = OwnedHandle::new(info.hProcess.0 as isize) {
        drop(handle);
    }
    Ok(())
}

/// 以无控制台方式启动同目录 `omlw.exe`，继承当前环境变量；找不到返回 Err。
pub fn launch_detached() -> Result<(), String> {
    let current =
        std::env::current_exe().map_err(|err| format!("无法确定当前可执行文件路径：{err}"))?;
    let launcher = resolve_launcher_path(&current)?;
    spawn_detached(&launcher)
}
