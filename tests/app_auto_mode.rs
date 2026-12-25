//! auto 模式自动停用/启用自建索引的判定表与工作线程测试。

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use oml::app::index_status_text_for;
use oml::config::BuiltinConfig;
use oml::filesearch::{
    Backend, EverythingOps, FileHit, FileResults, FileSearchWorker, should_deactivate_builtin,
};
use oml::index_service::{IndexService, ServiceStatus};
use oml::messages::WM_APP_FILE_RESULT;
use oml::win::msg::StateCell;
use oml::win::msg::{
    default_proc, dispatch, hwnd, install_state, register_class, state_cell, take_state, wide,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSEXW,
};
use windows::core::PCWSTR;

// ---------- 纯函数判定表 ----------

#[test]
fn should_deactivate_table() {
    // 仅 auto 模式；连续 2 次由 Everything 服务；距上次切换 >= 10 秒；自建索引启用。
    assert!(should_deactivate_builtin("auto", true, true, 2, 10));
    assert!(should_deactivate_builtin("AUTO", true, true, 3, 11));
    assert!(should_deactivate_builtin("auto", true, true, 2, u64::MAX));
    assert!(!should_deactivate_builtin("auto", true, true, 2, 9));
    assert!(!should_deactivate_builtin("auto", true, true, 1, 10));
    assert!(!should_deactivate_builtin("auto", true, true, 0, 10));
    assert!(!should_deactivate_builtin("auto", false, true, 2, 10));
    assert!(!should_deactivate_builtin("auto", true, false, 2, 10));
    for mode in ["builtin", "everything", "", "unknown"] {
        assert!(
            !should_deactivate_builtin(mode, true, true, 100, u64::MAX),
            "mode={mode} 不得自动停用"
        );
    }
}

#[test]
fn index_status_text_distinguishes_states() {
    let active = ServiceStatus {
        active: true,
        ..Default::default()
    };
    let inactive = ServiceStatus::default();
    assert_eq!(index_status_text_for("auto", false, false, None), "未配置");
    assert_eq!(
        index_status_text_for("auto", false, true, Some(&inactive)),
        "未配置"
    );
    assert_eq!(
        index_status_text_for("auto", true, true, Some(&active)),
        "自建索引启用中"
    );
    assert_eq!(
        index_status_text_for("auto", true, false, Some(&active)),
        "自建索引启用中"
    );
    assert_eq!(
        index_status_text_for("auto", true, true, Some(&inactive)),
        "自建索引已停用（Everything 可用）"
    );
    assert_eq!(
        index_status_text_for("auto", true, false, Some(&inactive)),
        "自建索引未启用"
    );
    assert_eq!(
        index_status_text_for("builtin", true, false, Some(&active)),
        "自建索引启用中"
    );
    assert_eq!(
        index_status_text_for("builtin", true, false, None),
        "自建索引启用中"
    );
    assert_eq!(
        index_status_text_for("auto", true, false, None),
        "自建索引启用中"
    );
    assert_eq!(
        index_status_text_for("auto", true, true, None),
        "自建索引已停用（Everything 可用）"
    );
    assert_eq!(
        index_status_text_for("everything", true, true, Some(&inactive)),
        "自建索引已停用（仅使用 Everything）"
    );
}

// ---------- 可控 Everything 替身 ----------

struct FakeEverything {
    available: Arc<AtomicBool>,
}

impl EverythingOps for FakeEverything {
    fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    fn status_text(&self) -> String {
        if self.is_available() {
            "Everything：就绪".to_string()
        } else {
            "Everything：未运行".to_string()
        }
    }

    fn search(&self, _query: &str, _max_results: u32) -> Result<Vec<FileHit>, String> {
        if !self.is_available() {
            return Err("Everything 未运行".to_string());
        }
        Ok(vec![FileHit {
            name: "needle_report.txt".to_string(),
            parent: r"C:\fake".to_string(),
            is_dir: false,
            is_drive: false,
        }])
    }
}

// ---------- 结果收集窗口 ----------

#[derive(Default)]
struct Collector {
    results: Vec<FileResults>,
}

unsafe extern "system" fn collector_proc(
    raw_hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hwnd_value = raw_hwnd.0 as isize;
    LRESULT(dispatch(
        hwnd_value,
        msg,
        wparam.0,
        lparam.0,
        |cell: &StateCell<Collector>, msg, wparam, lparam| {
            if msg == WM_APP_FILE_RESULT {
                if lparam != 0 {
                    // SAFETY: 发送方按约定以 Box::into_raw 转移所有权。
                    let results = unsafe { Box::from_raw(lparam as *mut FileResults) };
                    cell.with(|state| state.results.push(*results));
                }
                return 0;
            }
            default_proc(hwnd_value, msg, wparam, lparam)
        },
    ))
}

struct TestWindow {
    raw: isize,
}

impl TestWindow {
    fn new() -> Self {
        let class_name = wide("OmlAppAutoModeCollector");
        let title = wide("oml-app-auto-mode-test");
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(collector_proc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        register_class(&class).expect("注册测试窗口类");
        // SAFETY: 类名与标题在调用期间有效；创建 message-only 窗口。
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("创建测试窗口");
        let raw = window.0 as isize;
        install_state(raw, Collector::default());
        Self { raw }
    }

    fn with_results<R>(&self, f: impl FnOnce(&mut Collector) -> R) -> R {
        state_cell::<Collector>(self.raw)
            .expect("测试窗口应已安装状态")
            .with(f)
    }

    fn dispatch_pending(&mut self) {
        let mut msg = MSG::default();
        loop {
            // SAFETY: `msg` 是可写局部变量；只取当前线程队列中的消息。
            let has_message = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
            if !has_message.as_bool() {
                break;
            }
            // SAFETY: `msg` 刚由 PeekMessageW 填充。
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }

    fn pump_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        loop {
            self.dispatch_pending();
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn pump_until_results(&mut self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            self.dispatch_pending();
            if self.result_count() >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.result_count() >= count
    }

    fn result_count(&self) -> usize {
        self.with_results(|state| state.results.len())
    }

    fn take_results(&self) -> Vec<FileResults> {
        self.with_results(|state| std::mem::take(&mut state.results))
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        drop(take_state::<Collector>(self.raw));
        // SAFETY: 已解除窗口状态关联，销毁本测试创建的窗口。
        let _ = unsafe { DestroyWindow(hwnd(self.raw)) };
    }
}

// ---------- 临时索引服务 ----------

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TestTemp {
    path: PathBuf,
    root: PathBuf,
    data: PathBuf,
}

impl TestTemp {
    fn new(tag: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-app-auto-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        let root = path.join("root");
        let data = path.join("data");
        fs::create_dir_all(&root).expect("创建临时根目录");
        fs::write(root.join("needle_report.txt"), "x").expect("写文件");
        Self { path, root, data }
    }

    fn service(&self, active: bool) -> Arc<IndexService> {
        let config = BuiltinConfig {
            roots: vec![self.root.to_string_lossy().into_owned()],
            exclude_names: Vec::new(),
            exclude_paths: Vec::new(),
        };
        let service = Arc::new(IndexService::new(&config, &self.data));
        service.start().expect("start");
        if active {
            service.activate().expect("activate");
        }
        service
    }
}

impl Drop for TestTemp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn auto_worker(
    available: &Arc<AtomicBool>,
    service: &Arc<IndexService>,
) -> (TestWindow, FileSearchWorker) {
    let window = TestWindow::new();
    let worker = FileSearchWorker::new_with_everything(
        window.raw,
        Box::new(FakeEverything {
            available: Arc::clone(available),
        }),
    );
    worker.set_index_service(Some(Arc::clone(service)));
    (window, worker)
}

fn wait_inactive(service: &IndexService, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !service.status().active {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    !service.status().active
}

#[test]
fn worker_auto_deactivates_after_two_everything_requests() {
    let temp = TestTemp::new("deactivate");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker) = auto_worker(&available, &service);

    worker.submit(1, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let first = window.take_results();
    assert_eq!(first[0].backend, Some(Backend::Everything));
    assert!(service.status().active, "仅 1 次由 Everything 服务不应停用");

    worker.submit(2, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let second = window.take_results();
    assert_eq!(second[0].backend, Some(Backend::Everything));

    assert!(
        wait_inactive(&service, Duration::from_secs(5)),
        "连续 2 次由 Everything 服务后应在后台停用自建索引"
    );
    std::thread::sleep(Duration::from_millis(100));
    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_single_everything_request_keeps_builtin_active() {
    let temp = TestTemp::new("single");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker) = auto_worker(&available, &service);

    worker.submit(11, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    window.take_results();
    window.pump_for(Duration::from_millis(300));
    assert!(service.status().active, "只有 1 次请求不应触发停用");

    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_switch_cooldown_blocks_redeactivation() {
    let temp = TestTemp::new("cooldown");
    // 初始未启用自建索引：第一次请求 Everything 不可用，自动启用自建索引并记录切换时间。
    let service = temp.service(false);
    assert!(!service.status().active);
    let available = Arc::new(AtomicBool::new(false));
    let (mut window, worker) = auto_worker(&available, &service);

    worker.submit(21, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let first = window.take_results();
    assert_eq!(first[0].backend, Some(Backend::Builtin));
    assert!(service.status().active);

    // 10 秒内 Everything 恢复并连续 2 次服务：受冷却保护，不得立即停用。
    available.store(true, Ordering::SeqCst);
    worker.submit(22, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let second = window.take_results();
    assert_eq!(second[0].backend, Some(Backend::Everything));
    worker.submit(23, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let third = window.take_results();
    assert_eq!(third[0].backend, Some(Backend::Everything));

    window.pump_for(Duration::from_millis(300));
    assert!(
        service.status().active,
        "距上次自动切换不足 10 秒时不应来回切换"
    );

    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_builtin_mode_never_deactivates() {
    let temp = TestTemp::new("builtin");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker) = auto_worker(&available, &service);

    for seq in [31u64, 32u64] {
        worker.submit(seq, "needle", "builtin", 8);
        assert!(window.pump_until_results(1, Duration::from_secs(5)));
        let results = window.take_results();
        assert_eq!(results[0].backend, Some(Backend::Builtin));
    }
    window.pump_for(Duration::from_millis(300));
    assert!(service.status().active, "builtin 模式不得自动停用");

    worker.stop();
    drop(worker);
    service.shutdown();
}
