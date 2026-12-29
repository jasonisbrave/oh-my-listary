//! auto 模式自动停用/启用自建索引的判定表与工作线程测试。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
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
    // 仅 auto 模式；连续 2 次 Everything 查询成功；距上次自动启用 >= 10 秒；自建索引启用。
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
fn builtin_index_configured_accepts_default_roots() {
    use oml::app::builtin_index_configured;
    use oml::config::Config;

    let mut explicit = Config::default();
    explicit.file_search.builtin.roots.push("C:\\".to_string());
    assert!(builtin_index_configured(&explicit));
    // 不写 roots 时服务会落到默认根目录（本地固定盘）：有固定盘的机器上应算「已配置」，
    // 否则默认配置下设置窗口和 `oml.exe status` 会把正在建的自建索引显示成「未配置」。
    assert_eq!(
        builtin_index_configured(&Config::default()),
        !oml::indexer::default_roots().is_empty()
    );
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
        "自建索引未启用（Everything 不可用，文件搜索时自动启用）"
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

/// 查询进行中执行一次的动作：用来在「请求开始之后、决定停用之前」制造并发事件。
type DuringSearch = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

struct FakeEverything {
    available: Arc<AtomicBool>,
    fail_search: Arc<AtomicBool>,
    empty_results: Arc<AtomicBool>,
    during_search: DuringSearch,
}

impl FakeEverything {
    fn new(available: &Arc<AtomicBool>) -> Self {
        Self {
            available: Arc::clone(available),
            fail_search: Arc::new(AtomicBool::new(false)),
            empty_results: Arc::new(AtomicBool::new(false)),
            during_search: Arc::new(Mutex::new(None)),
        }
    }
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
        if self.fail_search.load(Ordering::SeqCst) {
            return Err("Everything 查询失败".to_string());
        }
        if self.empty_results.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let action = self
            .during_search
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(action) = action {
            action();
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
    let (window, worker, _fail_search, _empty_results) = auto_worker_flags(available, service);
    (window, worker)
}

/// 返回 `(窗口, worker, 查询失败开关, 空结果开关)`，便于注入 Everything 查询失败/空结果。
fn auto_worker_flags(
    available: &Arc<AtomicBool>,
    service: &Arc<IndexService>,
) -> (
    TestWindow,
    FileSearchWorker,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
) {
    let (window, worker, fail_search, empty_results, _during_search) =
        build_worker(available, service);
    (window, worker, fail_search, empty_results)
}

/// 返回 `(窗口, worker, 查询失败开关, 空结果开关, 查询进行中的动作)`。
fn build_worker(
    available: &Arc<AtomicBool>,
    service: &Arc<IndexService>,
) -> (
    TestWindow,
    FileSearchWorker,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    DuringSearch,
) {
    let window = TestWindow::new();
    let fake = FakeEverything::new(available);
    let fail_search = Arc::clone(&fake.fail_search);
    let empty_results = Arc::clone(&fake.empty_results);
    let during_search = Arc::clone(&fake.during_search);
    let worker = FileSearchWorker::new_with_everything(window.raw, Box::new(fake));
    worker.set_index_service(Some(Arc::clone(service)));
    (window, worker, fail_search, empty_results, during_search)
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

/// 等待日志文件中出现指定子串，最多 5 秒。
fn wait_for_log(log_dir: &Path, needle: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let text = fs::read_to_string(log_dir.join("oml.log")).unwrap_or_default();
        if text.contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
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

    // 10 秒内 Everything 恢复并连续 2 次服务：冷却只约束自动停用方向，不得立即停用。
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

#[test]
fn worker_auto_failed_everything_queries_do_not_deactivate() {
    let temp = TestTemp::new("fail");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker, fail_search, _empty_results) = auto_worker_flags(&available, &service);
    fail_search.store(true, Ordering::SeqCst);

    for seq in [41u64, 42u64, 43u64] {
        worker.submit(seq, "needle", "auto", 8);
        assert!(window.pump_until_results(1, Duration::from_secs(5)));
        let results = window.take_results();
        // 出错时 execute 仍返回 backend = Some(Everything)，但不得计入成功次数。
        assert_eq!(results[0].backend, Some(Backend::Everything));
        assert_eq!(results[0].status, "Everything 查询失败");
    }
    window.pump_for(Duration::from_millis(300));
    assert!(
        service.status().active,
        "Everything 查询失败不得累计，连续失败不能停用健康的自建索引"
    );

    // 失败清零后，恢复成功需要重新累计连续 2 次。
    fail_search.store(false, Ordering::SeqCst);
    worker.submit(44, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let fourth = window.take_results();
    assert_eq!(fourth[0].backend, Some(Backend::Everything));
    window.pump_for(Duration::from_millis(200));
    assert!(service.status().active, "失败清零后仅 1 次成功不应停用");

    worker.submit(45, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let fifth = window.take_results();
    assert_eq!(fifth[0].backend, Some(Backend::Everything));
    assert!(
        wait_inactive(&service, Duration::from_secs(5)),
        "连续 2 次成功后应停用自建索引"
    );

    std::thread::sleep(Duration::from_millis(100));
    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_empty_everything_results_count_as_success() {
    let temp = TestTemp::new("empty");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker, _fail_search, empty_results) = auto_worker_flags(&available, &service);
    empty_results.store(true, Ordering::SeqCst);

    for seq in [51u64, 52u64] {
        worker.submit(seq, "needle", "auto", 8);
        assert!(window.pump_until_results(1, Duration::from_secs(5)));
        let results = window.take_results();
        assert_eq!(results[0].backend, Some(Backend::Everything));
        assert!(results[0].hits.is_empty());
    }
    assert!(
        wait_inactive(&service, Duration::from_secs(5)),
        "Everything 返回空结果也算成功，连续 2 次应停用自建索引"
    );

    std::thread::sleep(Duration::from_millis(100));
    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_rechecks_mode_before_deactivate() {
    let temp = TestTemp::new("recheck");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker) = auto_worker(&available, &service);
    let gate = Arc::new(AtomicBool::new(false));
    worker.set_auto_deactivate_gate_for_test(Some(Arc::clone(&gate)));

    worker.submit(61, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let first = window.take_results();
    assert_eq!(first[0].backend, Some(Backend::Everything));

    worker.submit(62, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let second = window.take_results();
    assert_eq!(second[0].backend, Some(Backend::Everything));
    // 后台停用线程卡在 gate 前；用户此时把模式切到 builtin。
    window.pump_for(Duration::from_millis(100));
    assert!(service.status().active, "gate 未放行前后台线程不应停用");

    worker.submit(63, "needle", "builtin", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let third = window.take_results();
    assert_eq!(third[0].backend, Some(Backend::Builtin));
    assert!(service.status().active);

    gate.store(true, Ordering::SeqCst);
    window.pump_for(Duration::from_millis(400));
    assert!(
        service.status().active,
        "停用前复核发现模式已不是 auto 时应跳过停用"
    );

    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_skips_deactivate_when_index_was_reactivated() {
    let temp = TestTemp::new("epoch");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker) = auto_worker(&available, &service);
    let gate = Arc::new(AtomicBool::new(false));
    worker.set_auto_deactivate_gate_for_test(Some(Arc::clone(&gate)));

    worker.submit(71, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    window.take_results();
    worker.submit(72, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    window.take_results();
    window.pump_for(Duration::from_millis(100));
    assert!(service.status().active, "gate 未放行前后台线程不应停用");

    // 后台停用任务排队期间，索引被重新启用（回落或用户手动启用），
    // 但模式仍是 auto，也没有新的搜索请求：旧任务必须作废。
    service.deactivate();
    service.activate().expect("重新启用");

    gate.store(true, Ordering::SeqCst);
    window.pump_for(Duration::from_millis(400));
    assert!(
        service.status().active,
        "生命周期纪元已变化时，旧的自动停用任务不应停用索引"
    );

    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_keeps_index_active_when_fallback_races_auto_deactivate() {
    let temp = TestTemp::new("fallback-race");
    let log_dir = temp.path.join("logs");
    oml::logging::init(&log_dir).expect("初始化日志");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker) = auto_worker(&available, &service);
    let gate = Arc::new(AtomicBool::new(false));
    worker.set_auto_deactivate_gate_for_test(Some(Arc::clone(&gate)));

    // 连续 2 次 Everything 成功：后台自动停用任务已排队，并捕获了当时的生命周期纪元。
    for seq in [91u64, 92u64] {
        worker.submit(seq, "needle", "auto", 8);
        assert!(window.pump_until_results(1, Duration::from_secs(5)));
        let results = window.take_results();
        assert_eq!(results[0].backend, Some(Backend::Everything));
    }
    window.pump_for(Duration::from_millis(100));
    assert!(service.status().active, "gate 未放行前后台线程不应停用");

    // Everything 掉线：auto 请求回落到自建索引，`ensure_ready` 每次进入都推进纪元。
    available.store(false, Ordering::SeqCst);
    worker.submit(93, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let fallback = window.take_results();
    assert_eq!(fallback[0].backend, Some(Backend::Builtin));
    assert!(service.status().active, "回落自建索引后应处于启用状态");

    // 放行排队的自动停用任务：它捕获的是旧纪元，必须作废。
    gate.store(true, Ordering::SeqCst);
    let logged = wait_for_log(&log_dir, "自建索引状态已变化，跳过自动停用");
    assert!(
        service.status().active,
        "正在使用的自建索引不得被排队的旧自动停用任务停掉"
    );
    assert!(logged, "日志应记录跳过自动停用");

    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_falls_back_immediately_during_cooldown() {
    let temp = TestTemp::new("fallback");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker) = auto_worker(&available, &service);

    // 连续 2 次 Everything 成功后自建索引被自动停用（记录切换时间）。
    for seq in [71u64, 72u64] {
        worker.submit(seq, "needle", "auto", 8);
        assert!(window.pump_until_results(1, Duration::from_secs(5)));
        let results = window.take_results();
        assert_eq!(results[0].backend, Some(Backend::Everything));
    }
    assert!(wait_inactive(&service, Duration::from_secs(5)));
    // 等后台停用线程完整结束（stop_runtime 完成）后，再模拟 Everything 立刻不可用。
    window.pump_for(Duration::from_millis(200));
    assert!(!service.status().active);

    available.store(false, Ordering::SeqCst);
    worker.submit(73, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let fallback = window.take_results();
    assert_eq!(
        fallback[0].backend,
        Some(Backend::Builtin),
        "10 秒冷却内 Everything 不可用也应立即回落自建索引"
    );
    assert!(service.status().active, "回落自建索引后应重新处于启用状态");
    assert!(
        !fallback[0].status.contains("不可用"),
        "回落成功不应提示文件索引不可用：{}",
        fallback[0].status
    );

    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_auto_activation_during_query_voids_auto_deactivate() {
    let temp = TestTemp::new("activate-during-query");
    let service = temp.service(true);
    let available = Arc::new(AtomicBool::new(true));
    let (mut window, worker, _fail_search, _empty_results, during_search) =
        build_worker(&available, &service);

    worker.submit(81, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    assert_eq!(window.take_results()[0].backend, Some(Backend::Everything));

    // 第二次查询进行中，索引被重新启用（模拟控制窗口在这期间收到 Everything 不可用的
    // 探测结果并启用索引）。停用任务如果用查询之后的纪元，就会停掉刚启用的索引。
    let epoch_before = service.lifecycle_epoch();
    {
        let service = Arc::clone(&service);
        *during_search
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(move || {
            service.deactivate();
            service.activate().expect("重新启用");
        }));
    }
    worker.submit(82, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    assert_eq!(window.take_results()[0].backend, Some(Backend::Everything));

    assert!(
        service.lifecycle_epoch() != epoch_before,
        "查询进行中应已重新启用过索引"
    );
    let epoch_after = service.lifecycle_epoch();
    // 后台停用任务会在这段时间内跑完；它用的是查询之前的纪元，必须作废。
    window.pump_for(Duration::from_millis(500));
    assert!(
        service.status().active,
        "查询期间被重新启用的索引不能被这次查询的自动停用任务停掉"
    );
    assert_eq!(
        service.lifecycle_epoch(),
        epoch_after,
        "停用任务作废后不应再改动索引的启停状态"
    );

    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_without_builtin_config_reports_status_text() {
    let mut window = TestWindow::new();
    let available = Arc::new(AtomicBool::new(false));
    let worker = FileSearchWorker::new_with_everything(
        window.raw,
        Box::new(FakeEverything::new(&available)),
    );

    worker.submit(81, "needle", "auto", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let auto_missing = window.take_results();
    assert_eq!(auto_missing[0].backend, None);
    assert_eq!(
        auto_missing[0].status,
        "文件索引不可用：Everything 未运行且未配置自建索引"
    );

    available.store(true, Ordering::SeqCst);
    worker.submit(82, "needle", "builtin", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    let builtin_missing = window.take_results();
    assert_eq!(builtin_missing[0].backend, None);
    assert_eq!(builtin_missing[0].status, "文件索引不可用：未配置自建索引");

    worker.stop();
}
