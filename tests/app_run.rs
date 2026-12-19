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
fn run_returns_zero_when_instance_lock_already_held() {
    let _env_lock = lock_env();
    let env = EnvGuard::new();

    let identity = config::instance_identity();
    let lock = InstanceLock::acquire(&identity).expect("测试线程应取得实例锁");

    let started = Instant::now();
    let code = thread::spawn(oml::app::run)
        .join()
        .expect("run() 线程不应 panic");
    assert_eq!(code, 0, "重复实例应返回退出码 0");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "重复实例应立即退出，实际耗时 {:?}",
        started.elapsed()
    );

    drop(lock);
    drop(env);
}

#[test]
#[ignore = "requires unlocked interactive desktop"]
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
