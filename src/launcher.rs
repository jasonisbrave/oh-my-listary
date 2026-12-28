//! 打开文件、定位文件与打开所在文件夹（FILES lane 实现）。

use std::ffi::c_void;
use std::mem::{align_of, size_of};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, HWND};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, IsWindow, IsWindowVisible, SW_MINIMIZE, SW_SHOWNORMAL, ShowWindow,
};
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

/// 文件条目的完整路径（供复制路径等操作使用）。
#[doc(hidden)]
pub fn full_path(hit: &FileHit) -> String {
    hit_path(hit)
}

/// 最小化指定顶层窗口；窗口不存在或无法最小化时返回 `false`。
pub fn minimize_window(hwnd: isize) -> bool {
    let handle = HWND(hwnd as *mut c_void);
    if handle.0.is_null() {
        return false;
    }
    // SAFETY: 仅查询系统窗口状态，不修改窗口。
    if !unsafe { IsWindow(Some(handle)).as_bool() } || !unsafe { IsWindowVisible(handle).as_bool() }
    {
        return false;
    }
    // SAFETY: 向有效顶层窗口发出最小化命令，不涉及模块初始化。
    let _ = unsafe { ShowWindow(handle, SW_MINIMIZE) };
    // SAFETY: 检查最小化结果，确认窗口已进入最小化状态。
    unsafe { IsIconic(handle).as_bool() }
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

/// 启动常驻实例所需的纯数据（与 Win32 调用分离，便于测试）。
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    /// `CreateProcessW` 的 `lpApplicationName`。
    pub application: PathBuf,
    /// `CreateProcessW` 的 `lpCommandLine`（带引号的 launcher 路径）。
    pub command_line: String,
    /// `CreateProcessW` 的 `lpCurrentDirectory`（launcher 所在目录，与 Python 版一致）。
    pub working_dir: PathBuf,
    /// `CreateProcessW` 的 `dwCreationFlags`。
    pub creation_flags: u32,
    /// 标准输入/输出/错误句柄；三者均为同一个可继承的 NUL 句柄。
    pub standard_handles: [usize; 3],
    /// 通过 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 允许子进程继承的句柄；只含 NUL 句柄。
    pub inherit_handles: [usize; 1],
}

/// 根据 launcher 路径与 NUL 句柄值组装启动参数。
#[doc(hidden)]
pub fn build_launch_plan(launcher: &Path, nul_handle: usize) -> LaunchPlan {
    let working_dir = launcher
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    LaunchPlan {
        application: launcher.to_path_buf(),
        command_line: build_launch_command(launcher),
        working_dir,
        creation_flags: LAUNCH_CREATION_FLAGS | EXTENDED_STARTUPINFO_PRESENT.0,
        standard_handles: [nul_handle; 3],
        inherit_handles: [nul_handle],
    }
}

/// `PROC_THREAD_ATTRIBUTE_LIST` 的 RAII 持有者：`Drop` 时释放系统分配的属性列表。
struct AttributeList {
    /// 以 `usize` 对齐的底层存储，容量覆盖 `InitializeProcThreadAttributeList` 要求的字节数。
    storage: Vec<usize>,
    initialized: bool,
}

// `Vec<usize>` 的对齐不小于指针大小的 `LPPROC_THREAD_ATTRIBUTE_LIST`。
const _: () = assert!(
    align_of::<usize>() >= align_of::<LPPROC_THREAD_ATTRIBUTE_LIST>(),
    "属性列表存储对齐不足"
);

impl AttributeList {
    /// 查询所需字节数，分配并初始化一个可容纳 `attribute_count` 个属性的列表。
    fn new(attribute_count: u32) -> Result<Self, String> {
        let mut size: usize = 0;
        // SAFETY: 第一次调用按文档传空列表与有效的 `size` 指针，仅查询所需字节数；
        // 该调用预期失败并置 `ERROR_INSUFFICIENT_BUFFER`，返回值仅为获取 `size`。
        let _ =
            unsafe { InitializeProcThreadAttributeList(None, attribute_count, Some(0), &mut size) };
        if size == 0 {
            return Err("查询进程属性列表所需内存失败".to_string());
        }
        let words = size.div_ceil(size_of::<usize>());
        let mut storage = vec![0usize; words];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        // SAFETY: `storage` 按 `usize` 对齐且至少 `size` 字节，在本调用期间存活；
        // 初始化成功后由本结构的 `Drop` 调用 `DeleteProcThreadAttributeList`。
        unsafe {
            InitializeProcThreadAttributeList(Some(list), attribute_count, Some(0), &mut size)
        }
        .map_err(|err| format!("初始化进程属性列表失败：{err}"))?;
        Ok(Self {
            storage,
            initialized: true,
        })
    }

    fn as_list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_mut_ptr().cast())
    }

    /// 设置 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`，只允许子进程继承 `handles` 中的句柄。
    fn set_handle_list(&mut self, handles: &[usize]) -> Result<(), String> {
        let list = self.as_list();
        // SAFETY: 列表已初始化；`handles` 按 HANDLE 值（按 `usize` 存）排列且在本调用期间存活；
        // 传入字节长度而非元素个数；句柄本身需可继承（由调用方保证）。
        unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                size_of_val(handles),
                None,
                None,
            )
        }
        .map_err(|err| format!("设置继承句柄列表失败：{err}"))
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: 列表由 `new` 成功初始化，本结构独占其底层存储，且只释放一次。
            unsafe {
                DeleteProcThreadAttributeList(self.as_list());
            }
        }
    }
}

/// 以无控制台方式启动给定路径的常驻实例；返回后不保留属性列表与 NUL 句柄。
#[doc(hidden)]
pub fn spawn_detached(launcher: &Path) -> Result<(), String> {
    let nul = create_nul_handle()?;
    let plan = build_launch_plan(launcher, nul.raw() as usize);
    let application = wide(&plan.application.to_string_lossy());
    let mut command = wide(&plan.command_line);
    let working_dir_wide = if plan.working_dir.as_os_str().is_empty() {
        None
    } else {
        Some(wide(&plan.working_dir.to_string_lossy()))
    };

    let mut attributes = AttributeList::new(1)?;
    attributes.set_handle_list(&plan.inherit_handles)?;

    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: HANDLE(plan.standard_handles[0] as *mut c_void),
            hStdOutput: HANDLE(plan.standard_handles[1] as *mut c_void),
            hStdError: HANDLE(plan.standard_handles[2] as *mut c_void),
            ..Default::default()
        },
        lpAttributeList: attributes.as_list(),
    };

    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: 应用路径、命令行缓冲、工作目录均为以 NUL 结尾的宽字符串并在调用期间存活；
    // 属性列表已初始化且只含可继承的 NUL 句柄（`bInheritHandles = true` 时仅继承该列表）；
    // 不传环境块表示继承当前环境变量；`startup`/`info` 有效。
    let result = unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            PROCESS_CREATION_FLAGS(plan.creation_flags),
            None,
            working_dir_wide
                .as_ref()
                .map_or(PCWSTR::null(), |dir| PCWSTR(dir.as_ptr())),
            &startup.StartupInfo,
            &mut info,
        )
    };
    // 失败路径上 `attributes` 与 `nul` 均由 RAII 释放。
    result.map_err(|err| {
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
