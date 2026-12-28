use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use oml::config;
use oml::messages::{ControlAction, WM_CONTROL};
use oml::single_instance::InstanceLock;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, WM_CLOSE,
};
use windows::core::BOOL;

const TEST_HOTKEY: &str = "ctrl+alt+shift+f12";
const SETTINGS_CLASS: &str = "omlSettingsWindow";

static ENV_LOCK: Mutex<()> = Mutex::new(());
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

struct EnvGuard {
    previous: Option<OsString>,
    dir: PathBuf,
}

impl EnvGuard {
    fn new() -> Self {
        let previous = std::env::var_os("OML_DATA_DIR");
        let mut dir = std::env::temp_dir();
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        dir.push(format!("oml-app-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时 OML_DATA_DIR 失败");
        // SAFETY: 所有读写 `OML_DATA_DIR` 的测试都由 `ENV_LOCK` 串行化，
        // 且当前测试线程是唯一修改者。
        unsafe { std::env::set_var("OML_DATA_DIR", &dir) };
        Self { previous, dir }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: 同 `new`，由全局测试锁保证没有并发环境变量访问。
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var("OML_DATA_DIR", value),
                None => std::env::remove_var("OML_DATA_DIR"),
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn run_returns_duplicate_exit_code_when_instance_lock_already_held() {
    let _env_lock = lock_env();
    let env = EnvGuard::new();

    let identity = config::instance_identity();
    let lock = InstanceLock::acquire(&identity).expect("测试线程应取得实例锁");

    let started = Instant::now();
    let code = thread::spawn(oml::app::run)
        .join()
        .expect("run() 线程不应 panic");
    assert_eq!(code, 3, "重复实例应返回退出码 3");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "重复实例应立即退出，实际耗时 {:?}",
        started.elapsed()
    );

    drop(lock);
    drop(env);
}

#[test]
#[ignore = "requires isolated interactive desktop"]
fn run_full_path_exits_on_control_message() {
    let _env_lock = lock_env();
    let env = EnvGuard::new();

    let config_path = config::config_path();
    fs::write(&config_path, r#"{"double_ctrl": false, "hotkey": ""}"#).expect("写入临时配置失败");

    let identity = config::instance_identity();
    let class_name = identity.window_class.clone();

    let runner = thread::spawn(oml::app::run);

    let deadline = Instant::now() + Duration::from_secs(5);
    let control_hwnd = loop {
        if let Some(hwnd) = oml::win::msg::find_window_by_class(&class_name) {
            break hwnd;
        }
        assert!(
            !runner.is_finished(),
            "控制窗口尚未出现，run() 已提前退出：{:?}",
            runner.join()
        );
        assert!(
            Instant::now() < deadline,
            "5 秒内未找到控制窗口（类名 {class_name}）"
        );
        thread::sleep(Duration::from_millis(20));
    };

    assert!(
        oml::win::msg::post_message(
            control_hwnd,
            WM_CONTROL,
            ControlAction::Exit.as_u32() as usize,
            0,
        ),
        "向控制窗口投递 WM_CONTROL(Exit) 失败"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while !runner.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(runner.is_finished(), "10 秒内 run() 未退出");
    let code = runner.join().expect("run() 线程不应 panic");
    assert_eq!(code, 0, "收到 Exit 后应返回退出码 0");

    assert_eq!(
        oml::win::msg::find_window_by_class(&class_name),
        None,
        "退出后控制窗口应已销毁"
    );

    drop(env);
}

struct FindState<'a> {
    class: &'a str,
    pid: u32,
    matches: Vec<isize>,
}

unsafe extern "system" fn find_class_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` 是 `find_own_windows_by_class` 中传入的栈上 `FindState` 指针，
    // 仅在同一次 `EnumWindows` 同步调用期间使用。
    let state = unsafe { &mut *(lparam.0 as *mut FindState<'_>) };
    let mut pid = 0u32;
    // SAFETY: `hwnd` 由系统枚举回调传入，有效；`pid` 栈变量可写。
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != state.pid {
        return BOOL(1);
    }
    let mut buf = [0u16; 128];
    // SAFETY: 缓冲区大小与长度一致，`hwnd` 有效。
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == state.class {
        state.matches.push(hwnd.0 as isize);
    }
    BOOL(1)
}

fn find_own_windows_by_class(class_name: &str) -> Vec<isize> {
    let mut state = FindState {
        class: class_name,
        pid: std::process::id(),
        matches: Vec::new(),
    };
    let ptr = (&raw mut state) as isize;
    // SAFETY: 回调同步执行，指针在调用期间有效。
    let _ = unsafe { EnumWindows(Some(find_class_proc), LPARAM(ptr)) };
    state.matches
}

fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_window(class_name: &str, runner: &thread::JoinHandle<i32>, timeout: Duration) -> isize {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(hwnd) = oml::win::msg::find_window_by_class(class_name) {
            return hwnd;
        }
        assert!(
            !runner.is_finished(),
            "窗口 {class_name} 尚未出现，run() 已提前退出"
        );
        assert!(
            Instant::now() < deadline,
            "{timeout:?} 内未找到窗口（类名 {class_name}）"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn post_control(control_hwnd: isize, action: ControlAction) {
    assert!(
        oml::win::msg::post_message(control_hwnd, WM_CONTROL, action.as_u32() as usize, 0),
        "向控制窗口投递 WM_CONTROL({action:?}) 失败"
    );
}

fn wait_runner_exit(runner: thread::JoinHandle<i32>, timeout: Duration) -> i32 {
    let deadline = Instant::now() + timeout;
    let mut finished = false;
    while Instant::now() < deadline {
        if runner.is_finished() {
            finished = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if !finished {
        panic!("{timeout:?} 内 run() 未退出");
    }
    runner.join().expect("run() 线程不应 panic")
}

/// 探测测试热键当前是否被占用（被占用返回 `true`）。
fn hotkey_is_busy(spec: &str) -> bool {
    let (mods, vk) = oml::hotkey::parse_hotkey(spec).expect("解析测试热键失败");
    let id = 0x4242;
    // SAFETY: 独立测试热键 ID，不涉及窗口；成功时立即注销。
    match unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(mods), vk) } {
        Ok(()) => {
            // SAFETY: 与上面的注册配对。
            let _ = unsafe { UnregisterHotKey(None, id) };
            false
        }
        Err(_) => true,
    }
}

#[test]
#[ignore = "requires isolated interactive desktop"]
fn settings_window_opens_focuses_and_closes_via_control_messages() {
    let _env_lock = lock_env();
    let env = EnvGuard::new();

    let config_path = config::config_path();
    // 索引范围限定为一个空的临时目录：留空会回退到所有本地固定盘，测试期间会真扫全盘。
    let empty_roots = config::data_dir().join("empty-roots");
    fs::create_dir_all(&empty_roots).expect("创建空索引根目录失败");
    let roots_json = empty_roots.to_string_lossy().replace('\\', "\\\\");
    fs::write(
        &config_path,
        format!(
            r#"{{"double_ctrl": false, "hotkey": "{TEST_HOTKEY}", "file_search": {{"mode": "builtin", "builtin": {{"roots": ["{roots_json}"]}}}}}}"#
        ),
    )
    .expect("写入临时配置失败");

    let identity = config::instance_identity();
    let class_name = identity.window_class.clone();

    let runner = thread::spawn(oml::app::run);
    let control_hwnd = wait_for_window(&class_name, &runner, Duration::from_secs(5));

    assert!(
        find_own_windows_by_class(SETTINGS_CLASS).is_empty(),
        "启动时不应打开设置窗口"
    );

    post_control(control_hwnd, ControlAction::Settings);
    assert!(
        wait_until(
            || !find_own_windows_by_class(SETTINGS_CLASS).is_empty(),
            Duration::from_secs(5)
        ),
        "Settings 后应出现设置窗口"
    );
    let first = find_own_windows_by_class(SETTINGS_CLASS)[0];

    // 再次发 Settings：已打开则聚焦，不创建第二个窗口。
    post_control(control_hwnd, ControlAction::Settings);
    thread::sleep(Duration::from_millis(200));
    let windows = find_own_windows_by_class(SETTINGS_CLASS);
    assert_eq!(windows.len(), 1, "同一时刻只应存在一个设置窗口");

    assert!(
        oml::win::msg::post_message(first, WM_CLOSE, 0, 0),
        "向设置窗口投递 WM_CLOSE 失败"
    );
    assert!(
        wait_until(
            || find_own_windows_by_class(SETTINGS_CLASS).is_empty(),
            Duration::from_secs(5)
        ),
        "WM_CLOSE 后设置窗口应关闭"
    );

    // 关闭后再次打开应重新创建窗口。
    post_control(control_hwnd, ControlAction::Settings);
    assert!(
        wait_until(
            || !find_own_windows_by_class(SETTINGS_CLASS).is_empty(),
            Duration::from_secs(5)
        ),
        "关闭后再次 Settings 应重新打开设置窗口"
    );

    post_control(control_hwnd, ControlAction::Exit);
    let code = wait_runner_exit(runner, Duration::from_secs(10));
    assert_eq!(code, 0, "收到 Exit 后应返回退出码 0");
    assert!(
        find_own_windows_by_class(SETTINGS_CLASS).is_empty(),
        "退出后设置窗口应已销毁"
    );
    assert_eq!(
        oml::win::msg::find_window_by_class(&class_name),
        None,
        "退出后控制窗口应已销毁"
    );

    drop(env);
}

#[test]
#[ignore = "requires isolated interactive desktop"]
fn pause_stops_hotkey_and_resume_restores_it() {
    let _env_lock = lock_env();
    let env = EnvGuard::new();

    let config_path = config::config_path();
    fs::write(
        &config_path,
        format!(
            r#"{{"double_ctrl": false, "hotkey": "{TEST_HOTKEY}", "file_search": {{"mode": "everything"}}}}"#
        ),
    )
    .expect("写入临时配置失败");

    let identity = config::instance_identity();
    let class_name = identity.window_class.clone();

    let runner = thread::spawn(oml::app::run);
    let control_hwnd = wait_for_window(&class_name, &runner, Duration::from_secs(5));

    assert!(
        wait_until(|| hotkey_is_busy(TEST_HOTKEY), Duration::from_secs(5)),
        "启动后热键应已注册"
    );

    post_control(control_hwnd, ControlAction::Pause);
    assert!(
        wait_until(|| !hotkey_is_busy(TEST_HOTKEY), Duration::from_secs(5)),
        "Pause 后热键应已注销"
    );

    // 暂停期间控制窗口仍可用，其他控制消息仍能处理。
    post_control(control_hwnd, ControlAction::Toggle);
    thread::sleep(Duration::from_millis(200));
    assert!(!runner.is_finished(), "暂停期间进程应保持运行");

    post_control(control_hwnd, ControlAction::Resume);
    assert!(
        wait_until(|| hotkey_is_busy(TEST_HOTKEY), Duration::from_secs(5)),
        "Resume 后热键应重新注册"
    );

    post_control(control_hwnd, ControlAction::Exit);
    let code = wait_runner_exit(runner, Duration::from_secs(10));
    assert_eq!(code, 0, "收到 Exit 后应返回退出码 0");
    assert!(
        wait_until(|| !hotkey_is_busy(TEST_HOTKEY), Duration::from_secs(5)),
        "退出后热键应已注销"
    );
    assert_eq!(
        oml::win::msg::find_window_by_class(&class_name),
        None,
        "退出后控制窗口应已销毁"
    );

    drop(env);
}
