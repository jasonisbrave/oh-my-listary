//! 启动参数组装（纯函数）与真实句柄继承验证。
//!
//! 纯函数用例不启动进程；真实用例标记 `#[ignore]`，需先 `cargo build --release` 后手工执行：
//! `cargo test --test cli_spawn -- --ignored --nocapture`。

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::core::BOOL;

use oml::launcher::build_launch_plan;

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
const ERROR_BROKEN_PIPE: i32 = 109;

#[test]
fn rust_launch_plan_working_dir_is_launcher_parent() {
    let cases = [
        (
            r"C:\Program Files\oh-my-listary\omlw.exe",
            r"C:\Program Files\oh-my-listary",
        ),
        (
            r"D:\Code\Projects\oh-my-listary\omlw.exe",
            r"D:\Code\Projects\oh-my-listary",
        ),
        (r"C:\omlw.exe", r"C:\"),
    ];
    for (launcher, expected_dir) in cases {
        let plan = build_launch_plan(Path::new(launcher), 0x1234);
        assert_eq!(
            plan.working_dir,
            PathBuf::from(expected_dir),
            "launcher={launcher}"
        );
        assert_eq!(plan.application, PathBuf::from(launcher));
    }
}

#[test]
fn rust_launch_plan_command_line_is_quoted_launcher_path() {
    let launcher = Path::new(r"C:\Program Files\oh-my-listary\omlw.exe");
    let plan = build_launch_plan(launcher, 0x1234);
    assert_eq!(
        plan.command_line,
        "\"C:\\Program Files\\oh-my-listary\\omlw.exe\""
    );
}

#[test]
fn rust_launch_plan_flags_include_extended_startupinfo_and_keep_base_flags() {
    let plan = build_launch_plan(Path::new(r"C:\oml\omlw.exe"), 0x1234);
    assert_eq!(
        plan.creation_flags,
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | EXTENDED_STARTUPINFO_PRESENT
    );
    assert_ne!(plan.creation_flags & EXTENDED_STARTUPINFO_PRESENT, 0);
    assert_ne!(plan.creation_flags & DETACHED_PROCESS, 0);
    assert_ne!(plan.creation_flags & CREATE_NEW_PROCESS_GROUP, 0);
    assert_eq!(plan.creation_flags & CREATE_NO_WINDOW, 0);
}

#[test]
fn rust_launch_plan_inherits_only_nul_handle() {
    let plan = build_launch_plan(Path::new(r"C:\oml\omlw.exe"), 0x1234);
    assert_eq!(plan.standard_handles, [0x1234; 3]);
    assert_eq!(plan.inherit_handles, [0x1234]);
    assert!(
        plan.inherit_handles
            .iter()
            .all(|&handle| handle == plan.standard_handles[0]),
        "继承列表必须只含 NUL 标准句柄"
    );
}

// ---------- 真实启动验证（#[ignore]） ----------

#[allow(non_snake_case)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreatePipe(
        hReadPipe: *mut *mut c_void,
        hWritePipe: *mut *mut c_void,
        lpPipeAttributes: *const SECURITY_ATTRIBUTES,
        nSize: u32,
    ) -> i32;
    fn PeekNamedPipe(
        hNamedPipe: *mut c_void,
        lpBuffer: *mut c_void,
        nBufferSize: u32,
        lpBytesRead: *mut u32,
        lpTotalBytesAvail: *mut u32,
        lpBytesLeftThisMessage: *mut u32,
    ) -> i32;
}

struct InstanceCleanup {
    oml_exe: PathBuf,
    dir: PathBuf,
    old_oml_data_dir: Option<std::ffi::OsString>,
}

fn status_running(oml_exe: &Path, dir: &Path) -> bool {
    Command::new(oml_exe)
        .arg("status")
        .env("OML_DATA_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.code() == Some(0))
        .unwrap_or(false)
}

fn wait_for_running(oml_exe: &Path, dir: &Path, want_running: bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if status_running(oml_exe, dir) == want_running {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

impl Drop for InstanceCleanup {
    fn drop(&mut self) {
        if wait_for_running(&self.oml_exe, &self.dir, true, Duration::from_secs(15)) {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let _ = Command::new(&self.oml_exe)
                    .arg("quit")
                    .env("OML_DATA_DIR", &self.dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                if wait_for_running(&self.oml_exe, &self.dir, false, Duration::from_secs(2)) {
                    break;
                }
                if Instant::now() >= deadline {
                    eprintln!("警告：omlw.exe 未在超时内退出，请检查残留进程");
                    break;
                }
            }
        } else {
            let _ = Command::new(&self.oml_exe)
                .arg("quit")
                .env("OML_DATA_DIR", &self.dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        // 恢复测试进程环境变量。
        // SAFETY: 只有本真实用例读写 OML_DATA_DIR，且此处恢复为进入前的值。
        unsafe {
            match &self.old_oml_data_dir {
                Some(value) => env::set_var("OML_DATA_DIR", value),
                None => env::remove_var("OML_DATA_DIR"),
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// 真实启动 `target\release\omlw.exe`，验证子进程不继承可继承管道写端：
/// 启动后关闭测试进程的写端，读端必须立刻变成 `ERROR_BROKEN_PIPE`；若子进程继承了写端，
/// 读端在实例退出前仍保持可读（`PeekNamedPipe` 成功），修复前此断言失败。
#[test]
#[ignore = "真实启动 target\\release\\omlw.exe 与 oml.exe quit；需先 cargo build --release"]
fn real_start_does_not_leak_inheritable_handles() {
    let release = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("release");
    let omlw_exe = release.join("omlw.exe");
    let oml_exe = release.join("oml.exe");
    assert!(
        omlw_exe.is_file() && oml_exe.is_file(),
        "缺少 {} 或 {}，请先执行 cargo build --release",
        omlw_exe.display(),
        oml_exe.display()
    );

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = env::temp_dir().join(format!("oml-cli-spawn-{}-{stamp}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("创建临时数据目录失败");
    // 关闭热键与双击 Ctrl：避免与本机正在运行的真实实例争抢全局热键，
    // 否则本用例实例会在热键注册失败后弹出模态错误框而不退出。
    fs::write(
        dir.join("config.json"),
        r#"{"hotkey":"","double_ctrl":false}"#,
    )
    .expect("写入测试配置失败");

    let old_oml_data_dir = env::var_os("OML_DATA_DIR");
    // SAFETY: 真实用例人工串行执行，只有本测试读写 OML_DATA_DIR，Drop 会恢复原值。
    unsafe {
        env::set_var("OML_DATA_DIR", &dir);
    }
    let cleanup = InstanceCleanup {
        oml_exe: oml_exe.clone(),
        dir: dir.clone(),
        old_oml_data_dir,
    };

    let mut read_raw: *mut c_void = std::ptr::null_mut();
    let mut write_raw: *mut c_void = std::ptr::null_mut();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: BOOL(1),
    };
    // SAFETY: `attributes` 有效；两个输出指针指向本函数栈上可写变量。
    let created = unsafe { CreatePipe(&mut read_raw, &mut write_raw, &attributes, 0) };
    assert_ne!(
        created,
        0,
        "CreatePipe 失败：{}",
        std::io::Error::last_os_error()
    );

    let spawn_result = oml::launcher::spawn_detached(&omlw_exe);

    // 关闭测试进程持有的写端：此后只有继承它的进程还持有写端。
    // SAFETY: `write_raw` 来自刚创建的管道写端且只关闭一次。
    if let Err(err) = unsafe { CloseHandle(HANDLE(write_raw)) } {
        panic!("关闭管道写端失败：{err}");
    }

    // 非阻塞查询读端：无写端时返回 FALSE 且错误码为 ERROR_BROKEN_PIPE。
    let mut available: u32 = 0;
    // SAFETY: `read_raw` 是有效的管道读端；空缓冲与空输出指针按文档允许。
    let peek_ok = unsafe {
        PeekNamedPipe(
            read_raw,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    let peek_error = if peek_ok == 0 {
        std::io::Error::last_os_error().raw_os_error()
    } else {
        None
    };
    // SAFETY: `read_raw` 来自刚创建的管道读端且只关闭一次。
    let _ = unsafe { CloseHandle(HANDLE(read_raw)) };

    // 先让实例退出并清理临时目录，再断言结果（避免断言失败留下进程）。
    drop(cleanup);

    assert!(
        spawn_result.is_ok(),
        "spawn_detached 失败：{:?}",
        spawn_result.err()
    );
    assert_eq!(
        peek_error,
        Some(ERROR_BROKEN_PIPE),
        "读端未立刻 broken pipe（PeekNamedPipe 返回 {peek_ok}，可用字节 {available}）：子进程继承了管道写端"
    );
}
