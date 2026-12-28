//! CLI 子命令、解析、文案与退出码测试（移植自 tests/test_main.py / tests/test_protocol.py，
//! 通过 `CliOps` 注入假实现，不触碰真实控制窗口、互斥量、注册表或进程）。

// 假实现按场景逐字段赋值比每个用例写完整结构体字面量更易读。
#![allow(clippy::field_reassign_with_default)]

use std::time::Duration;

use oml::cli::{CliOps, run_with, run_with_timeout, usage};
use oml::messages::ControlAction;
use oml::win::window::WindowItem;

struct FakeOps {
    find_seq: Vec<Option<isize>>,
    find_calls: usize,
    post_result: bool,
    posted: Vec<ControlAction>,
    acquire_result: bool,
    acquire_calls: usize,
    release_calls: usize,
    alive_seq: Vec<bool>,
    alive_calls: usize,
    launch_result: Result<(), String>,
    launch_calls: usize,
    windows: Vec<WindowItem>,
    force_result: bool,
    forced: Vec<isize>,
    flashed: Vec<isize>,
    revealed: Vec<String>,
    recorded: Vec<String>,
    record_result: Result<(), String>,
    autostart_command: String,
    autostart_result: Result<bool, String>,
    autostart_calls: Vec<bool>,
    hotkey: String,
    run_app_code: i32,
    run_app_panic: Option<String>,
    run_app_calls: usize,
    startup_errors: Vec<String>,
    sleeps: Vec<Duration>,
    sleep_real: bool,
}

impl Default for FakeOps {
    fn default() -> Self {
        Self {
            find_seq: Vec::new(),
            find_calls: 0,
            post_result: true,
            posted: Vec::new(),
            acquire_result: true,
            acquire_calls: 0,
            release_calls: 0,
            alive_seq: Vec::new(),
            alive_calls: 0,
            launch_result: Ok(()),
            launch_calls: 0,
            windows: Vec::new(),
            force_result: true,
            forced: Vec::new(),
            flashed: Vec::new(),
            revealed: Vec::new(),
            recorded: Vec::new(),
            record_result: Ok(()),
            autostart_command: r#""C:\Apps\oh-my-listary\omlw.exe""#.to_string(),
            autostart_result: Ok(false),
            autostart_calls: Vec::new(),
            hotkey: "Alt+Space".to_string(),
            run_app_code: 0,
            run_app_panic: None,
            run_app_calls: 0,
            startup_errors: Vec::new(),
            sleeps: Vec::new(),
            sleep_real: false,
        }
    }
}

impl CliOps for FakeOps {
    fn find_control(&mut self) -> Option<isize> {
        let index = self.find_calls.min(self.find_seq.len().saturating_sub(1));
        self.find_calls += 1;
        self.find_seq.get(index).copied().flatten()
    }

    fn post_control(&mut self, action: ControlAction) -> bool {
        self.posted.push(action);
        self.post_result
    }

    fn acquire_lock(&mut self) -> bool {
        self.acquire_calls += 1;
        self.acquire_result
    }

    fn release_lock(&mut self) {
        self.release_calls += 1;
    }

    fn single_instance_alive(&mut self) -> bool {
        let index = self.alive_calls.min(self.alive_seq.len().saturating_sub(1));
        self.alive_calls += 1;
        self.alive_seq.get(index).copied().unwrap_or(false)
    }

    fn launch_detached(&mut self) -> Result<(), String> {
        self.launch_calls += 1;
        self.launch_result.clone()
    }

    fn collect_windows(&mut self) -> Vec<WindowItem> {
        self.windows.clone()
    }

    fn force_foreground(&mut self, hwnd: isize) -> bool {
        self.forced.push(hwnd);
        self.force_result
    }

    fn flash_window(&mut self, hwnd: isize) -> bool {
        self.flashed.push(hwnd);
        true
    }

    fn reveal_in_explorer(&mut self, path: &str) -> bool {
        self.revealed.push(path.to_string());
        true
    }

    fn record_app_use(&mut self, exe: &str) -> Result<(), String> {
        self.recorded.push(exe.to_string());
        self.record_result.clone()
    }

    fn autostart_command(&mut self) -> String {
        self.autostart_command.clone()
    }

    fn autostart_set(&mut self, enabled: bool) -> Result<bool, String> {
        self.autostart_calls.push(enabled);
        self.autostart_result.clone()
    }

    fn hotkey_setting(&mut self) -> String {
        self.hotkey.clone()
    }

    fn run_app(&mut self) -> i32 {
        self.run_app_calls += 1;
        if let Some(text) = &self.run_app_panic {
            panic!("{}", text);
        }
        self.run_app_code
    }

    fn show_startup_error(&mut self, text: &str) {
        self.startup_errors.push(text.to_string());
    }

    fn sleep(&mut self, duration: Duration) {
        self.sleeps.push(duration);
        if self.sleep_real {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

struct Outcome {
    code: i32,
    out: String,
    err: String,
}

fn run_cli(args: &[&str], ops: &mut FakeOps) -> Outcome {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with(&args, ops, &mut out, &mut err);
    Outcome {
        code,
        out: String::from_utf8(out).expect("stdout 应为 UTF-8"),
        err: String::from_utf8(err).expect("stderr 应为 UTF-8"),
    }
}

fn run_cli_timeout(args: &[&str], ops: &mut FakeOps, timeout: Duration) -> Outcome {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_with_timeout(&args, ops, &mut out, &mut err, timeout);
    Outcome {
        code,
        out: String::from_utf8(out).expect("stdout 应为 UTF-8"),
        err: String::from_utf8(err).expect("stderr 应为 UTF-8"),
    }
}

fn window(hwnd: isize, title: &str, exe_name: &str, exe_path: &str, pid: u32) -> WindowItem {
    WindowItem {
        hwnd,
        title: title.to_string(),
        class_name: "Notepad".to_string(),
        pid,
        exe_path: exe_path.to_string(),
        exe_name: exe_name.to_string(),
        aumid: None,
    }
}

fn editor() -> WindowItem {
    window(
        100,
        "编辑器",
        "Notepad.exe",
        r"C:\Windows\notepad.exe",
        1234,
    )
}

#[test]
fn py_cli_list_outputs_ranked_lines() {
    let mut ops = FakeOps::default();
    ops.windows = vec![
        window(200, "terminal", "WindowsTerminal.exe", r"C:\wt.exe", 22),
        editor(),
    ];
    let result = run_cli(&["list", "notepad.exe"], &mut ops);
    assert_eq!(result.code, 0);
    assert!(result.err.is_empty());
    assert_eq!(
        result.out,
        " 1200  编辑器  [Notepad.exe]  hwnd=100 pid=1234\n"
    );
}

#[test]
fn py_cli_list_no_match_prints_to_stdout_and_returns_1() {
    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    let result = run_cli(&["list", "zzz"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.out, "no matching window\n");
    assert!(result.err.is_empty());
}

#[test]
fn cli_list_default_limit_is_20() {
    let mut ops = FakeOps::default();
    ops.windows = (0..25)
        .map(|i| window(i, &format!("win {i:02}"), "app.exe", "", 1))
        .collect();
    let result = run_cli(&["list"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out.lines().count(), 20);
}

#[test]
fn cli_list_limit_flag_and_invalid_values() {
    let mut ops = FakeOps::default();
    ops.windows = (0..5)
        .map(|i| window(i, &format!("win {i}"), "app.exe", "", 1))
        .collect();
    let result = run_cli(&["list", "--limit", "2"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out.lines().count(), 2);

    let result = run_cli(&["list", "--limit=1"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out.lines().count(), 1);

    let result = run_cli(&["list", "--limit"], &mut ops);
    assert_eq!(result.code, 2);
    assert!(result.out.is_empty());

    let result = run_cli(&["list", "--limit", "abc"], &mut ops);
    assert_eq!(result.code, 2);
    assert!(result.err.contains("--limit"));
}

#[test]
fn py_cli_jump_success_and_no_match() {
    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    ops.force_result = true;
    let result = run_cli(&["jump", "note"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out, "jumped to: 编辑器 (foreground=ok)\n");
    assert_eq!(ops.forced, vec![100]);
    assert_eq!(ops.recorded, vec!["Notepad.exe".to_string()]);

    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    ops.force_result = false;
    let result = run_cli(&["jump", "note"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out, "jumped to: 编辑器 (foreground=requested)\n");

    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    let result = run_cli(&["jump", "zzz"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "no matching window\n");
    assert!(ops.forced.is_empty());
    assert!(ops.recorded.is_empty());
}

#[test]
fn py_cli_locate_flashes_reveals_and_records() {
    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    let result = run_cli(&["locate", "note"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(
        result.out,
        "located: 编辑器  exe=C:\\Windows\\notepad.exe\n"
    );
    assert_eq!(ops.flashed, vec![100]);
    assert_eq!(ops.revealed, vec![r"C:\Windows\notepad.exe".to_string()]);
    assert_eq!(ops.recorded, vec!["Notepad.exe".to_string()]);
    assert!(result.err.is_empty());

    let mut ops = FakeOps::default();
    ops.windows = vec![window(101, "无路径", "app.exe", "", 7)];
    let result = run_cli(&["locate", "无路径"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out, "located: 无路径  exe=\n");
    assert!(ops.revealed.is_empty());

    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    let result = run_cli(&["locate", "zzz"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "no matching window\n");
    assert!(ops.flashed.is_empty());
    assert!(ops.recorded.is_empty());
}

#[test]
fn cli_record_failure_reports_stderr_but_keeps_exit_code() {
    // 最近使用写入是附带动作：jump / locate 的主操作已成功，退出码保持 0（与 Python 版契约一致）。
    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    ops.record_result = Err("模拟写盘失败".to_string());
    let result = run_cli(&["jump", "note"], &mut ops);
    assert_eq!(result.code, 0);
    assert!(result.out.contains("jumped to:"), "{}", result.out);
    assert!(
        result.err.contains("记录最近使用失败：模拟写盘失败"),
        "{}",
        result.err
    );
    assert_eq!(ops.recorded, vec!["Notepad.exe".to_string()]);

    let mut ops = FakeOps::default();
    ops.windows = vec![editor()];
    ops.record_result = Err("模拟写盘失败".to_string());
    let result = run_cli(&["locate", "note"], &mut ops);
    assert_eq!(result.code, 0);
    assert!(result.out.contains("located:"), "{}", result.out);
    assert!(
        result.err.contains("记录最近使用失败：模拟写盘失败"),
        "{}",
        result.err
    );
    assert_eq!(ops.recorded, vec!["Notepad.exe".to_string()]);
}

#[test]
fn py_second_instance_still_returns_3_without_popup() {
    let mut ops = FakeOps::default();
    ops.acquire_result = false;
    let result = run_cli(&["run"], &mut ops);
    assert_eq!(result.code, 3);
    assert_eq!(ops.posted, vec![ControlAction::Toggle]);
    assert_eq!(result.err, "oh-my-listary 已在运行\n");
    assert!(result.out.is_empty());
    assert!(ops.startup_errors.is_empty());
    assert_eq!(ops.run_app_calls, 0);
    assert_eq!(ops.release_calls, 0);
}

#[test]
fn cli_run_success_prints_running_and_uses_app_exit_code() {
    let mut ops = FakeOps::default();
    ops.acquire_result = true;
    ops.hotkey = "Ctrl+Shift+Space".to_string();
    ops.run_app_code = 0;
    let result = run_cli(&["run"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(ops.acquire_calls, 1);
    assert_eq!(ops.release_calls, 1);
    assert_eq!(ops.run_app_calls, 1);
    assert_eq!(
        result.err,
        "oh-my-listary running; hotkey Ctrl+Shift+Space toggles the palette\n"
    );
    assert!(result.out.is_empty());

    let mut ops = FakeOps::default();
    ops.run_app_code = 2;
    assert_eq!(run_cli(&["run"], &mut ops).code, 2);
}

#[test]
fn py_startup_exception_shows_message_box_cleans_up_and_returns_nonzero() {
    let mut ops = FakeOps::default();
    ops.acquire_result = true;
    ops.run_app_panic = Some("RuntimeError: 启动炸了".to_string());
    let result = run_cli(&["run"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(ops.startup_errors.len(), 1);
    assert!(ops.startup_errors[0].contains("RuntimeError: 启动炸了"));
    assert!(result.err.contains("RuntimeError: 启动炸了"));
    assert_eq!(ops.acquire_calls, 1);
    assert_eq!(ops.release_calls, 1);
}

#[test]
fn cli_no_args_defaults_to_run() {
    let mut ops = FakeOps::default();
    ops.acquire_result = false;
    let result = run_cli(&[], &mut ops);
    assert_eq!(result.code, 3);
    assert_eq!(result.err, "oh-my-listary 已在运行\n");
    assert_eq!(ops.posted, vec![ControlAction::Toggle]);
}

#[test]
fn cli_start_launches_or_reports_error() {
    let mut ops = FakeOps::default();
    let result = run_cli(&["start"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(ops.launch_calls, 1);
    assert!(result.out.is_empty());
    assert!(result.err.is_empty());

    let mut ops = FakeOps::default();
    ops.launch_result = Err("未找到同目录的 omlw.exe：C:\\x\\omlw.exe".to_string());
    let result = run_cli(&["start"], &mut ops);
    assert_eq!(result.code, 1);
    assert!(result.err.contains("omlw.exe"));
    assert_eq!(ops.launch_calls, 1);
}

#[test]
fn py_cli_quit_running_and_not_running() {
    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100)];
    let result = run_cli(&["quit"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(ops.posted, vec![ControlAction::Exit]);
    assert!(result.out.is_empty());
    assert!(result.err.is_empty());

    let mut ops = FakeOps::default();
    ops.find_seq = vec![None];
    let result = run_cli(&["quit"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "oh-my-listary 未在运行\n");
    assert!(ops.posted.is_empty());

    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100)];
    ops.post_result = false;
    let result = run_cli(&["quit"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "oh-my-listary 未在运行\n");
}

#[test]
fn py_cmd_restart_waits_for_mutex_release() {
    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100), None, None, None];
    ops.alive_seq = vec![true, true, false];
    ops.post_result = true;
    let result = run_cli(&["restart"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(ops.posted, vec![ControlAction::Exit]);
    assert_eq!(ops.alive_calls, 3);
    assert_eq!(ops.launch_calls, 1);
    assert_eq!(ops.sleeps.len(), 2);
    assert!(result.out.is_empty());
    assert!(result.err.is_empty());
}

#[test]
fn cli_restart_waits_for_mutex_after_window_disappears() {
    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100), None, None, None];
    ops.alive_seq = vec![true, false];
    ops.post_result = true;
    let result = run_cli(&["restart"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(ops.alive_calls, 2);
    assert_eq!(ops.sleeps.len(), 1);
    assert_eq!(ops.launch_calls, 1);
}

#[test]
fn cli_restart_not_running_or_post_failure() {
    let mut ops = FakeOps::default();
    ops.find_seq = vec![None];
    let result = run_cli(&["restart"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "oh-my-listary 未在运行，无法重启\n");
    assert!(ops.posted.is_empty());
    assert_eq!(ops.launch_calls, 0);

    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100)];
    ops.post_result = false;
    let result = run_cli(&["restart"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "oh-my-listary 未在运行，无法重启\n");
    assert_eq!(ops.launch_calls, 0);
}

#[test]
fn cli_restart_times_out_waiting_for_old_instance() {
    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100), None];
    ops.alive_seq = vec![true, true];
    ops.post_result = true;
    ops.sleep_real = true;
    let result = run_cli_timeout(&["restart"], &mut ops, Duration::from_millis(15));
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "等待旧的 oh-my-listary 实例退出超时\n");
    assert_eq!(ops.launch_calls, 0);
    assert!(ops.posted == vec![ControlAction::Exit]);
    assert!(!ops.sleeps.is_empty());
    assert_eq!(ops.sleeps[0], Duration::from_millis(50));
}

#[test]
fn cli_restart_launch_failure_reports_error() {
    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100), None];
    ops.alive_seq = vec![false];
    ops.post_result = true;
    ops.launch_result = Err("未找到同目录的 omlw.exe".to_string());
    let result = run_cli(&["restart"], &mut ops);
    assert_eq!(result.code, 1);
    assert!(result.err.contains("omlw.exe"));
    assert_eq!(ops.launch_calls, 1);
}

#[test]
fn py_cli_status_running_and_not_running() {
    let mut ops = FakeOps::default();
    ops.find_seq = vec![Some(100)];
    let result = run_cli(&["status"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out, "oh-my-listary 正在运行\n");
    assert!(result.err.is_empty());

    let mut ops = FakeOps::default();
    ops.find_seq = vec![None];
    let result = run_cli(&["status"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.out, "oh-my-listary 未在运行\n");
    assert!(result.err.is_empty());
}

#[test]
fn py_cli_install_and_uninstall_messages() {
    let mut ops = FakeOps::default();
    ops.autostart_result = Ok(false);
    let result = run_cli(&["install"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(
        result.out,
        "已设置开机自启：Software\\Microsoft\\Windows\\CurrentVersion\\Run\\oh-my-listary = \"C:\\Apps\\oh-my-listary\\omlw.exe\"\n"
    );
    assert_eq!(ops.autostart_calls, vec![true]);

    let mut ops = FakeOps::default();
    ops.autostart_result = Ok(true);
    let result = run_cli(&["uninstall"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(
        result.out,
        "已取消开机自启：Software\\Microsoft\\Windows\\CurrentVersion\\Run\\oh-my-listary\n"
    );
    assert_eq!(ops.autostart_calls, vec![false]);

    let mut ops = FakeOps::default();
    ops.autostart_result = Ok(false);
    let result = run_cli(&["uninstall"], &mut ops);
    assert_eq!(result.code, 0);
    assert_eq!(result.out, "未设置开机自启，无需取消\n");

    let mut ops = FakeOps::default();
    ops.autostart_result = Err("写入失败".to_string());
    let result = run_cli(&["install"], &mut ops);
    assert_eq!(result.code, 1);
    assert_eq!(result.err, "写入失败\n");
}

#[test]
fn py_cli_has_new_subcommands_with_chinese_help() {
    let text = usage();
    for command in [
        "run",
        "start",
        "quit",
        "restart",
        "status",
        "list",
        "jump",
        "locate",
        "install",
        "uninstall",
    ] {
        assert!(text.contains(command), "help 缺少子命令 {command}");
    }
    assert!(text.contains("开机自启"));
    assert!(text.contains("usage: oml"));
    assert!(text.contains("默认 20"));
}

#[test]
fn cli_help_flags_print_usage_and_return_0() {
    for args in [
        vec!["--help"],
        vec!["-h"],
        vec!["list", "--help"],
        vec!["list", "-h"],
        vec!["jump", "-h"],
        vec!["locate", "--help"],
        vec!["status", "-h"],
        vec!["install", "--help"],
    ] {
        let mut ops = FakeOps::default();
        let result = run_cli(&args, &mut ops);
        assert_eq!(result.code, 0, "args={args:?}");
        assert_eq!(result.out, usage(), "args={args:?}");
        assert!(result.err.is_empty(), "args={args:?}");
        assert_eq!(ops.acquire_calls, 0);
        assert_eq!(ops.launch_calls, 0);
    }
}

#[test]
fn cli_unknown_subcommand_or_missing_args_print_usage_and_return_2() {
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["bogus"], "未知子命令"),
        (vec!["jump"], "缺少必需参数"),
        (vec!["locate"], "缺少必需参数"),
        (vec!["--bogus"], "无法识别的参数"),
        (vec!["status", "extra"], "无法识别的参数"),
        (vec!["list", "--bogus"], "无法识别的参数"),
    ];
    for (args, needle) in cases {
        let mut ops = FakeOps::default();
        let result = run_cli(&args, &mut ops);
        assert_eq!(result.code, 2, "args={args:?}");
        assert!(result.out.is_empty(), "args={args:?}");
        assert!(result.err.contains("usage: oml"), "args={args:?}");
        assert!(
            result.err.contains(needle),
            "args={args:?} err={}",
            result.err
        );
        assert_eq!(ops.acquire_calls, 0);
        assert_eq!(ops.launch_calls, 0);
    }
}
