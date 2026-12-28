//! 控制台版 CLI 入口（cli lane 实现）。
//!
//! 子命令、输出文案与退出码与 Python 版 `oml/main.py:650-852` 一致。
//! 所有有副作用的操作都经过 [`CliOps`]，测试可注入假实现并通过 `out`/`err` 捕获输出。

use std::fs;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::ERROR_ALREADY_EXISTS;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
use windows::core::PCWSTR;

use crate::autostart::{RUN_KEY, RUN_VALUE};
use crate::config;
use crate::filesearch::FileHit;
use crate::index_service::{ScanSummary, ServiceStatus};
use crate::messages::{ControlAction, WM_CONTROL};
use crate::search::rank_windows;
use crate::single_instance::InstanceLock;
use crate::win::error::WinError;
use crate::win::handle::OwnedHandle;
use crate::win::msg;
use crate::win::window::{WindowItem, collect_windows, flash_window, force_foreground};

/// `restart` 等待旧实例退出的最长时间。
#[doc(hidden)]
pub const RESTART_TIMEOUT: Duration = Duration::from_secs(5);
/// `restart` 轮询旧实例退出状态的间隔。
#[doc(hidden)]
pub const RESTART_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// CLI 所需的全部副作用接口；真实实现见 [`RealCliOps`]，测试注入假实现。
#[doc(hidden)]
pub trait CliOps {
    /// 查找控制窗口。
    fn find_control(&mut self) -> Option<isize>;
    /// 向控制窗口投递控制动作。
    fn post_control(&mut self, action: ControlAction) -> bool;
    /// 预检单实例互斥量；成功时持有，随后由 [`CliOps::release_lock`] 释放。
    fn acquire_lock(&mut self) -> bool;
    /// 释放 [`CliOps::acquire_lock`] 取得的互斥量。
    fn release_lock(&mut self);
    /// 同名互斥量当前是否仍被其他实例持有。
    fn single_instance_alive(&mut self) -> bool;
    /// 启动同目录 `omlw.exe`。
    fn launch_detached(&mut self) -> Result<(), String>;
    /// 枚举可切换的顶层窗口。
    fn collect_windows(&mut self) -> Vec<WindowItem>;
    /// 把窗口切到前台；返回是否实际到达前台。
    fn force_foreground(&mut self, hwnd: isize) -> bool;
    /// 闪烁窗口任务栏按钮。
    fn flash_window(&mut self, hwnd: isize) -> bool;
    /// 在资源管理器中选中可执行文件。
    fn reveal_in_explorer(&mut self, path: &str) -> bool;
    /// 记录一次应用使用（按 exe 文件名）；失败时返回错误供 CLI 提示并返回非零退出码。
    fn record_app_use(&mut self, exe: &str) -> Result<(), String>;
    /// 开机自启命令（用于 install 输出）。
    fn autostart_command(&mut self) -> String;
    /// 开启/关闭自启；关闭时返回是否删除了已存在的值。
    fn autostart_set(&mut self, enabled: bool) -> Result<bool, String>;
    /// 当前配置的热键文本（用于 run 的成功提示）。
    fn hotkey_setting(&mut self) -> String;
    /// 进入常驻实例的消息循环并返回退出码。
    fn run_app(&mut self) -> i32;
    /// 启动异常时显示错误框。
    fn show_startup_error(&mut self, text: &str);
    /// 等待 `restart` 轮询间隔。
    fn sleep(&mut self, duration: Duration);

    /// 自建索引状态文字（`status` 命令附加输出）；测试替身默认不提供。
    fn index_status_line(&mut self) -> Option<String> {
        None
    }
}

/// 真实副作用实现。
#[doc(hidden)]
#[derive(Default)]
pub struct RealCliOps {
    lock: Option<InstanceLock>,
}

impl RealCliOps {
    /// 创建真实实现。
    pub fn new() -> Self {
        Self::default()
    }
}

impl CliOps for RealCliOps {
    fn find_control(&mut self) -> Option<isize> {
        let identity = config::instance_identity();
        msg::find_window_by_class(&identity.window_class)
    }

    fn post_control(&mut self, action: ControlAction) -> bool {
        post_control_action(action)
    }

    fn acquire_lock(&mut self) -> bool {
        let identity = config::instance_identity();
        match InstanceLock::acquire(&identity) {
            Ok(lock) => {
                self.lock = Some(lock);
                true
            }
            Err(_) => false,
        }
    }

    fn release_lock(&mut self) {
        self.lock = None;
    }

    fn single_instance_alive(&mut self) -> bool {
        let identity = config::instance_identity();
        single_instance_alive(&identity.mutex_name)
    }

    fn launch_detached(&mut self) -> Result<(), String> {
        crate::launcher::launch_detached()
    }

    fn collect_windows(&mut self) -> Vec<WindowItem> {
        collect_windows(&[])
    }

    fn force_foreground(&mut self, hwnd: isize) -> bool {
        force_foreground(hwnd)
    }

    fn flash_window(&mut self, hwnd: isize) -> bool {
        flash_window(hwnd)
    }

    fn reveal_in_explorer(&mut self, path: &str) -> bool {
        reveal_in_explorer(path)
    }

    fn record_app_use(&mut self, exe: &str) -> Result<(), String> {
        crate::recency::record_use(exe).map_err(|err| err.to_string())
    }

    fn autostart_command(&mut self) -> String {
        crate::autostart::command_line()
    }

    fn autostart_set(&mut self, enabled: bool) -> Result<bool, String> {
        if enabled {
            crate::autostart::set_enabled(true).map(|_| false)
        } else {
            crate::autostart::delete_registry_value(RUN_KEY, RUN_VALUE)
        }
    }

    fn hotkey_setting(&mut self) -> String {
        config::Config::load().hotkey
    }

    fn run_app(&mut self) -> i32 {
        crate::app::run()
    }

    fn show_startup_error(&mut self, text: &str) {
        show_startup_error(text);
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn index_status_line(&mut self) -> Option<String> {
        let config = config::Config::load();
        Some(index_status_output_for(&config::data_dir(), &config))
    }
}

/// 生成 `status` 命令的索引状态输出（多行）。
///
/// 优先读取数据目录下的 `index-status.json`；文件缺失或解析失败时回退到按模式与
/// Everything 可用性推断的结果，并标注缓存状态不可用。
#[doc(hidden)]
pub fn index_status_output_for(data_dir: &Path, config: &config::Config) -> String {
    let configured = crate::app::builtin_index_configured(config);
    let mode = crate::app::normalize_file_search_mode(&config.file_search.mode).to_string();
    let available =
        mode == "auto" && configured && crate::everything::EverythingClient::new().is_available();
    let status = fs::read_to_string(ServiceStatus::status_file_path(data_dir))
        .ok()
        .and_then(|text| ServiceStatus::from_json(&text));
    let Some(status) = status else {
        let inferred = crate::app::index_status_text_for(&mode, configured, available, None);
        return format!("（缓存状态不可用，以下为推断）\n{inferred}");
    };
    let index_line = if status.scanning && configured {
        "自建索引扫描中".to_string()
    } else {
        // 监听与上次扫描状态下面单独分行输出，这里只取基础文案，避免附加提示重复。
        crate::app::index_status_base_text_for(&mode, configured, available, Some(&status))
    };
    let mut lines = vec![index_line, watcher_status_line(&status)];
    if let Some(scan) = &status.last_scan {
        lines.push(last_scan_status_line(scan));
    }
    lines.join("\n")
}

fn watcher_status_line(status: &ServiceStatus) -> String {
    if status.watch_degraded {
        "目录监听：已暂停".to_string()
    } else if !status.watcher_failed_roots.is_empty() {
        format!(
            "目录监听：{} 个目录监听启动失败",
            status.watcher_failed_roots.len()
        )
    } else {
        "目录监听：正常".to_string()
    }
}

fn last_scan_status_line(scan: &ScanSummary) -> String {
    format!(
        "上次扫描：{} {}，{} 个错误",
        scan.finished_iso,
        if scan.ok { "成功" } else { "失败" },
        scan.errors
    )
}

/// 向当前实例的控制窗口投递控制动作；找不到窗口或投递失败返回 `false`。
pub(crate) fn post_control_action(action: ControlAction) -> bool {
    let identity = config::instance_identity();
    let Some(hwnd) = msg::find_window_by_class(&identity.window_class) else {
        return false;
    };
    msg::post_message(hwnd, WM_CONTROL, action.as_u32() as usize, 0)
}

/// 同名互斥量当前是否已被其他句柄持有；不改变原持有状态。
fn single_instance_alive(mutex_name: &str) -> bool {
    let name = msg::wide(mutex_name);
    // SAFETY: `name` 是本函数栈上以 NUL 结尾的 UTF-16 缓冲；不请求初始所有权。
    let Ok(raw) = (unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }) else {
        return false;
    };
    let handle = match OwnedHandle::new(raw.0 as isize) {
        Ok(handle) => handle,
        Err(_) => return false,
    };
    // `CreateMutexW` 成功返回前若互斥量已存在，线程最后错误码为 `ERROR_ALREADY_EXISTS`；
    // 接管句柄（纯 Rust 构造）不会调用其他 Win32 API 覆盖它。
    let alive = WinError::last().is_win32(ERROR_ALREADY_EXISTS.0);
    drop(handle);
    alive
}

/// 在资源管理器中选中文件；路径不存在时与 Python `reveal_in_explorer` 一样返回 `false`。
fn reveal_in_explorer(path: &str) -> bool {
    if path.is_empty() || !Path::new(path).exists() {
        return false;
    }
    let hit = FileHit {
        name: path.to_string(),
        parent: String::new(),
        is_dir: false,
        is_drive: false,
    };
    crate::launcher::locate_file(&hit).is_ok()
}

/// 启动异常错误框（标题与 Python `STARTUP_FAILURE_TITLE` 一致）。
fn show_startup_error(text: &str) {
    let text_wide = msg::wide(text);
    let title_wide = msg::wide("oh-my-listary 启动失败");
    // SAFETY: 文本与标题均为有效 NUL 结尾 UTF-16 缓冲，`None` 表示无父窗口。
    let _ = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text_wide.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        )
    };
}

/// 子命令参数解析结果。
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run,
    Start,
    Quit,
    Restart,
    Status,
    List { query: String, limit: usize },
    Jump(String),
    Locate(String),
    Install,
    Uninstall,
}

/// 解析结果：执行命令、打印帮助或报错（报错时退出码 2）。
#[derive(Debug, PartialEq, Eq)]
enum ParseResult {
    Command(Command),
    Help,
    Error(String),
}

fn is_help(arg: &str) -> bool {
    arg == "-h" || arg == "--help"
}

fn parse_no_args(command_name: &str, rest: &[String], command: Command) -> ParseResult {
    let Some(arg) = rest.first() else {
        return ParseResult::Command(command);
    };
    if is_help(arg) {
        return ParseResult::Help;
    }
    ParseResult::Error(format!("oml {command_name}: error: 无法识别的参数: {arg}"))
}

fn parse_query(command_name: &str, rest: &[String]) -> ParseResult {
    let mut query: Option<String> = None;
    for arg in rest {
        if is_help(arg) {
            return ParseResult::Help;
        }
        if arg.starts_with('-') && arg != "-" {
            return ParseResult::Error(format!("oml {command_name}: error: 无法识别的参数: {arg}"));
        }
        if query.is_some() {
            return ParseResult::Error(format!("oml {command_name}: error: 无法识别的参数: {arg}"));
        }
        query = Some(arg.clone());
    }
    match query {
        Some(query) => {
            let command = if command_name == "jump" {
                Command::Jump(query)
            } else {
                Command::Locate(query)
            };
            ParseResult::Command(command)
        }
        None => ParseResult::Error(format!("oml {command_name}: error: 缺少必需参数: query")),
    }
}

fn parse_limit(command_name: &str, value: &str) -> Result<usize, ParseResult> {
    value.parse::<usize>().map_err(|_| {
        ParseResult::Error(format!(
            "oml {command_name}: error: argument --limit: 无效整数: {value}"
        ))
    })
}

fn parse_list(rest: &[String]) -> ParseResult {
    let mut query: Option<String> = None;
    let mut limit: usize = 20;
    let mut index = 0usize;
    while index < rest.len() {
        let arg = &rest[index];
        if is_help(arg) {
            return ParseResult::Help;
        }
        if arg == "--limit" {
            index += 1;
            let Some(value) = rest.get(index) else {
                return ParseResult::Error("oml list: error: --limit 需要一个整数".to_string());
            };
            match parse_limit("list", value) {
                Ok(parsed) => limit = parsed,
                Err(error) => return error,
            }
        } else if let Some(value) = arg.strip_prefix("--limit=") {
            match parse_limit("list", value) {
                Ok(parsed) => limit = parsed,
                Err(error) => return error,
            }
        } else if (arg.starts_with('-') && arg != "-") || query.is_some() {
            return ParseResult::Error(format!("oml list: error: 无法识别的参数: {arg}"));
        } else {
            query = Some(arg.clone());
        }
        index += 1;
    }
    ParseResult::Command(Command::List {
        query: query.unwrap_or_default(),
        limit,
    })
}

fn parse_args(args: &[String]) -> ParseResult {
    let Some(first) = args.first() else {
        return ParseResult::Command(Command::Run);
    };
    if is_help(first) {
        return ParseResult::Help;
    }
    if first.starts_with('-') {
        return ParseResult::Error(format!("oml: error: 无法识别的参数: {first}"));
    }
    let rest = &args[1..];
    match first.as_str() {
        "run" => parse_no_args("run", rest, Command::Run),
        "start" => parse_no_args("start", rest, Command::Start),
        "quit" => parse_no_args("quit", rest, Command::Quit),
        "restart" => parse_no_args("restart", rest, Command::Restart),
        "status" => parse_no_args("status", rest, Command::Status),
        "list" => parse_list(rest),
        "jump" => parse_query("jump", rest),
        "locate" => parse_query("locate", rest),
        "install" => parse_no_args("install", rest, Command::Install),
        "uninstall" => parse_no_args("uninstall", rest, Command::Uninstall),
        other => ParseResult::Error(format!("oml: error: 未知子命令: {other}")),
    }
}

/// 格式化 `list` 的每行输出（与 Python 的 `f"{score:>5}  {title}  [{exe_name}]  hwnd=… pid=…"` 一致）。
fn format_list_line(item: &WindowItem, score: i32) -> String {
    format!(
        "{score:>5}  {}  [{}]  hwnd={} pid={}",
        item.title, item.exe_name, item.hwnd, item.pid
    )
}

fn rank_for_cli<'a>(
    query: &str,
    items: &'a [WindowItem],
    limit: usize,
) -> Vec<(&'a WindowItem, crate::search::Scored)> {
    if crate::search::normalize_text(query).is_empty() {
        let recency = if config::Config::load().remember_recent {
            config::load_state().recency
        } else {
            Default::default()
        };
        crate::search::rank_windows_with_recency(
            query,
            items,
            limit,
            &recency,
            config::now_unix_ms(),
        )
    } else {
        rank_windows(query, items, limit)
    }
}

fn execute(
    command: Command,
    ops: &mut dyn CliOps,
    out: &mut dyn Write,
    err: &mut dyn Write,
    restart_timeout: Duration,
) -> i32 {
    match command {
        Command::List { query, limit } => {
            let items = ops.collect_windows();
            let ranked = rank_for_cli(&query, &items, limit);
            if ranked.is_empty() {
                let _ = writeln!(out, "no matching window");
                return 1;
            }
            for (item, scored) in ranked {
                let _ = writeln!(out, "{}", format_list_line(item, scored.score));
            }
            0
        }
        Command::Jump(query) => {
            let items = ops.collect_windows();
            let ranked = rank_for_cli(&query, &items, 1);
            let Some((item, _)) = ranked.first() else {
                let _ = writeln!(err, "no matching window");
                return 1;
            };
            let ok = ops.force_foreground(item.hwnd);
            let record = ops.record_app_use(&item.exe_name);
            let state = if ok { "ok" } else { "requested" };
            let _ = writeln!(out, "jumped to: {} (foreground={state})", item.title);
            // 最近使用记录只是附带写入：窗口已切换，退出码必须保持 0（与 Python 版契约一致），失败只提示。
            if let Err(message) = record {
                let _ = writeln!(err, "记录最近使用失败：{message}");
            }
            0
        }
        Command::Locate(query) => {
            let items = ops.collect_windows();
            let ranked = rank_for_cli(&query, &items, 1);
            let Some((item, _)) = ranked.first() else {
                let _ = writeln!(err, "no matching window");
                return 1;
            };
            ops.flash_window(item.hwnd);
            if !item.exe_path.is_empty() {
                ops.reveal_in_explorer(&item.exe_path);
            }
            let record = ops.record_app_use(&item.exe_name);
            let _ = writeln!(out, "located: {}  exe={}", item.title, item.exe_path);
            // 同 Jump：定位已完成，最近使用写入失败只提示，不改变退出码。
            if let Err(message) = record {
                let _ = writeln!(err, "记录最近使用失败：{message}");
            }
            0
        }
        Command::Run => {
            if !ops.acquire_lock() {
                ops.post_control(ControlAction::Toggle);
                let _ = writeln!(err, "oh-my-listary 已在运行");
                return 3;
            }
            // `app::run()` 内部会重新获取单实例互斥量，先释放预检锁。
            ops.release_lock();
            let hotkey = ops.hotkey_setting();
            let _ = writeln!(
                err,
                "oh-my-listary running; hotkey {hotkey} toggles the palette"
            );
            match catch_unwind(AssertUnwindSafe(|| ops.run_app())) {
                Ok(code) => code,
                Err(payload) => {
                    let text = msg::panic_message(payload);
                    let _ = writeln!(err, "{text}");
                    ops.show_startup_error(&text);
                    1
                }
            }
        }
        Command::Start => match ops.launch_detached() {
            Ok(()) => 0,
            Err(message) => {
                let _ = writeln!(err, "{message}");
                1
            }
        },
        Command::Quit => {
            if ops.find_control().is_none() || !ops.post_control(ControlAction::Exit) {
                let _ = writeln!(err, "oh-my-listary 未在运行");
                return 1;
            }
            0
        }
        Command::Restart => {
            if ops.find_control().is_none() || !ops.post_control(ControlAction::Exit) {
                let _ = writeln!(err, "oh-my-listary 未在运行，无法重启");
                return 1;
            }
            let deadline = Instant::now() + restart_timeout;
            while Instant::now() < deadline {
                if ops.find_control().is_none() && !ops.single_instance_alive() {
                    return match ops.launch_detached() {
                        Ok(()) => 0,
                        Err(message) => {
                            let _ = writeln!(err, "{message}");
                            1
                        }
                    };
                }
                ops.sleep(RESTART_POLL_INTERVAL);
            }
            let _ = writeln!(err, "等待旧的 oh-my-listary 实例退出超时");
            1
        }
        Command::Status => {
            if ops.find_control().is_some() {
                let _ = writeln!(out, "oh-my-listary 正在运行");
                if let Some(line) = ops.index_status_line() {
                    let _ = writeln!(out, "{line}");
                }
                0
            } else {
                let _ = writeln!(out, "oh-my-listary 未在运行");
                1
            }
        }
        Command::Install => {
            let command = ops.autostart_command();
            match ops.autostart_set(true) {
                Ok(_) => {
                    let _ = writeln!(out, "已设置开机自启：{RUN_KEY}\\{RUN_VALUE} = {command}");
                    0
                }
                Err(message) => {
                    let _ = writeln!(err, "{message}");
                    1
                }
            }
        }
        Command::Uninstall => match ops.autostart_set(false) {
            Ok(true) => {
                let _ = writeln!(out, "已取消开机自启：{RUN_KEY}\\{RUN_VALUE}");
                0
            }
            Ok(false) => {
                let _ = writeln!(out, "未设置开机自启，无需取消");
                0
            }
            Err(message) => {
                let _ = writeln!(err, "{message}");
                1
            }
        },
    }
}

/// CLI 入口：读 std::env::args()。子命令、输出文案、退出码与 Python 版 `oml/main.py` 一致
/// （run/start/quit/restart/status/list/jump/locate/install/uninstall；无参数 = run）。
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run(&args)
}

/// 可测试入口，等价于 Python 的 `main(argv)`（args 不含程序名）。
pub fn run(args: &[String]) -> i32 {
    let mut ops = RealCliOps::new();
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    run_with(args, &mut ops, &mut out, &mut err)
}

/// 使用注入的副作用接口与输出流执行 CLI（`restart` 超时为默认 5 秒）。
#[doc(hidden)]
pub fn run_with(
    args: &[String],
    ops: &mut dyn CliOps,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_with_timeout(args, ops, out, err, RESTART_TIMEOUT)
}

/// 同 [`run_with`]，可指定 `restart` 等待旧实例退出的超时（测试用短超时）。
#[doc(hidden)]
pub fn run_with_timeout(
    args: &[String],
    ops: &mut dyn CliOps,
    out: &mut dyn Write,
    err: &mut dyn Write,
    restart_timeout: Duration,
) -> i32 {
    match parse_args(args) {
        ParseResult::Help => {
            let _ = out.write_all(usage().as_bytes());
            0
        }
        ParseResult::Error(line) => {
            let _ = write!(err, "{}", usage());
            let _ = writeln!(err, "{line}");
            2
        }
        ParseResult::Command(command) => execute(command, ops, out, err, restart_timeout),
    }
}

/// `--help` 文本（中文）；内容与 `oml/main.py:803-844` 的 argparse 定义一致。
pub fn usage() -> String {
    [
        "usage: oml [-h] {run,start,quit,restart,status,list,jump,locate,install,uninstall} ...",
        "",
        "快速查找、定位并跳转到已打开的窗口（开源 Listary 风格快速切换工具）。",
        "",
        "子命令：",
        "  run                     在后台常驻运行并注册全局热键（默认命令）",
        "  start                   以无控制台方式在后台启动常驻实例",
        "  quit                    让正在运行的常驻实例退出",
        "  restart                 重启正在运行的常驻实例",
        "  status                  查看常驻实例是否正在运行",
        "  list [query] [--limit LIMIT]",
        "                          列出与模糊查询匹配的打开窗口",
        "  jump query              跳转到最匹配的打开窗口",
        "  locate query            闪烁并定位最匹配窗口对应的可执行文件",
        "  install                 设置当前用户登录后自动启动 oh-my-listary",
        "  uninstall               取消当前用户的开机自启设置",
        "",
        "选项：",
        "  -h, --help              显示帮助并退出",
        "",
        "list 选项：",
        "  --limit LIMIT           最多输出的窗口条数（默认 20）",
        "",
    ]
    .join("\n")
}
