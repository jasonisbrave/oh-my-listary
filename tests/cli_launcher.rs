//! 启动器路径解析、引号拼装与分离标志测试（移植自 tests/test_launcher.py 的命令拼装/路径解析语义；
//! 不真实调用 `launch_detached`，避免拉起进程）。

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use oml::launcher::{
    LAUNCH_CREATION_FLAGS, LAUNCHER_EXE_NAME, build_launch_command, quote_arg,
    resolve_launcher_path,
};

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("oml-cli-{tag}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn py_prefers_pythonw_beside_interpreter() {
    // Rust 等价：同目录存在 omlw.exe 时解析到它。
    let tmp = TempDir::new("prefer");
    let exe = tmp.path.join("oml.exe");
    let launcher = tmp.path.join(LAUNCHER_EXE_NAME);
    fs::write(&exe, b"").expect("写 oml.exe");
    fs::write(&launcher, b"").expect("写 omlw.exe");
    let resolved = resolve_launcher_path(&exe).expect("应找到同目录 omlw.exe");
    assert_eq!(resolved, launcher);
    let command = build_launch_command(&resolved);
    assert_eq!(command, format!("\"{}\"", launcher.display()));
    assert_ne!(LAUNCH_CREATION_FLAGS & DETACHED_PROCESS, 0);
    assert_ne!(LAUNCH_CREATION_FLAGS & CREATE_NEW_PROCESS_GROUP, 0);
    assert_eq!(LAUNCH_CREATION_FLAGS & CREATE_NO_WINDOW, 0);
}

#[test]
fn py_falls_back_to_python_with_no_window() {
    // Rust 无 python 回退：缺少 omlw.exe 时返回中文错误并指明候选路径。
    let tmp = TempDir::new("missing");
    let exe = tmp.path.join("oml.exe");
    let error = resolve_launcher_path(&exe).expect_err("缺少 omlw.exe 应返回 Err");
    assert!(error.contains(LAUNCHER_EXE_NAME));
    assert!(error.contains("未找到同目录的"));
    assert!(error.contains(&tmp.path.join(LAUNCHER_EXE_NAME).display().to_string()));
}

#[test]
fn py_autostart_command_quotes_both_paths() {
    let path = r"C:\Program Files\oh-my-listary\omlw.exe";
    assert_eq!(build_launch_command(Path::new(path)), format!("\"{path}\""));
    assert_eq!(quote_arg(path), format!("\"{path}\""));
}

#[test]
fn py_launch_detached_uses_devnull_and_flags() {
    assert_eq!(
        LAUNCH_CREATION_FLAGS,
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    );
    assert_eq!(LAUNCHER_EXE_NAME, "omlw.exe");
}

#[test]
fn cli_quote_arg_escapes_quotes_and_trailing_backslashes() {
    assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
    assert_eq!(quote_arg(r"C:\dir\"), r#""C:\dir\\""#);
    assert_eq!(quote_arg(""), r#""""#);
    assert_eq!(quote_arg(r#"C:\a b\"c\d\"#), r#""C:\a b\\\"c\d\\""#);
}

#[test]
fn cli_resolve_requires_file_not_directory() {
    let tmp = TempDir::new("dir");
    let exe = tmp.path.join("oml.exe");
    fs::create_dir_all(tmp.path.join(LAUNCHER_EXE_NAME)).expect("创建同名目录");
    let error = resolve_launcher_path(&exe).expect_err("同名目录不是文件");
    assert!(error.contains("omlw.exe"));
}
