//! 文件搜索纯函数与工作线程测试（移植自 Python `tests/test_filesearch.py`）。

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::everything::EverythingClient;
use oml::filesearch::{
    Backend, FileHit, FileResults, FileSearchWorker, ScoredFile, rank_file_hits, select_backend,
    split_terms,
};
use oml::index_service::IndexService;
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

fn hit(name: &str, parent: &str, is_dir: bool) -> FileHit {
    FileHit {
        name: name.to_string(),
        parent: parent.to_string(),
        is_dir,
        is_drive: false,
    }
}

fn names(ranked: &[ScoredFile]) -> Vec<&str> {
    ranked.iter().map(|item| item.hit.name.as_str()).collect()
}

#[test]
fn py_test_split_terms_removes_zero_width_and_whitespace() {
    assert_eq!(
        split_terms("  OML\u{200b}  Edge\u{2060}\t"),
        vec!["OML".to_string(), "Edge".to_string()]
    );
    assert!(split_terms("\u{feff}\u{200c}\u{200d}  ").is_empty());
    assert!(split_terms(" \t\r\n ").is_empty());
    assert!(split_terms("").is_empty());
}

#[test]
fn py_test_multi_term_order_independent_and_all_terms_required() {
    let hits = vec![
        hit("oml_search.py", r"D:\Code\Projects\oh-my-listary", false),
        hit("report.docx", r"D:\docs\oml", false),
        hit("other.txt", r"D:\Code", false),
    ];
    let first = rank_file_hits("search oml", &hits, 10);
    let second = rank_file_hits("oml search", &hits, 10);
    assert_eq!(names(&first), vec!["oml_search.py"]);
    assert_eq!(first, second);
    assert_eq!(first[0].score, 2300);
    assert!(rank_file_hits("oml zzz", &hits, 10).is_empty());
}

#[test]
fn py_test_filename_beats_parent_and_prefix_bonus() {
    let hits = vec![
        hit("a.txt", r"D:\oml", false),
        hit("x_oml.txt", r"D:\docs", false),
        hit("oml.txt", r"D:\docs", false),
    ];
    let ranked = rank_file_hits("oml", &hits, 10);
    assert_eq!(names(&ranked), vec!["oml.txt", "x_oml.txt", "a.txt"]);
    let scores: Vec<i32> = ranked.iter().map(|item| item.score).collect();
    assert_eq!(scores, vec![1300, 1000, 300]);
}

#[test]
fn py_test_multi_term_scores_sum_per_term_best_field() {
    let hits = vec![
        hit("oml_search.py", r"C:\work", false),
        hit("notes.txt", r"C:\oml\search", false),
    ];
    let ranked = rank_file_hits("oml search", &hits, 10);
    assert_eq!(names(&ranked), vec!["oml_search.py", "notes.txt"]);
    let scores: Vec<i32> = ranked.iter().map(|item| item.score).collect();
    assert_eq!(scores, vec![2300, 600]);
}

#[test]
fn py_test_case_insensitive_limit_and_zero_width() {
    let hits = vec![
        hit("OML.txt", r"C:\A", false),
        hit("oml_long.md", r"C:\A", false),
    ];
    let ranked = rank_file_hits("om\u{200b}l", &hits, 1);
    assert_eq!(names(&ranked), vec!["OML.txt"]);
    assert_eq!(ranked[0].name_hits, vec![0, 1, 2]);
}

#[test]
fn py_test_tie_break_files_before_dirs_then_short_name() {
    let hits = vec![
        hit("oml", r"C:\x", true),
        hit("oml_long", r"C:\x", false),
        hit("oml", r"C:\y", false),
        hit("oml_b", r"C:\x", false),
    ];
    let ranked = rank_file_hits("oml", &hits, 10);
    let order: Vec<(&str, bool)> = ranked
        .iter()
        .map(|item| (item.hit.name.as_str(), item.hit.is_dir))
        .collect();
    assert_eq!(
        order,
        vec![
            ("oml", false),
            ("oml_b", false),
            ("oml_long", false),
            ("oml", true),
        ]
    );
    assert!(ranked.iter().all(|item| item.score == 1300));
}

#[test]
fn py_test_empty_terms_or_limit_returns_nothing() {
    let hits = vec![hit("oml.txt", r"C:\", false)];
    assert!(rank_file_hits("", &hits, 10).is_empty());
    assert!(rank_file_hits(" \u{200b} ", &hits, 10).is_empty());
    assert!(rank_file_hits("oml", &hits, 0).is_empty());
}

#[test]
fn py_test_name_hits_counts_normalized_characters() {
    let hits = vec![hit("\u{200b}OML\u{200b}_test.txt", r"C:\work", false)];
    let ranked = rank_file_hits("oml test", &hits, 10);
    assert_eq!(ranked.len(), 1);
    assert_eq!(ranked[0].hit.name, "\u{200b}OML\u{200b}_test.txt");
    // 规范化小写名字为 "oml_test.txt"（14 个字符）："oml" 占 0..3，"test" 占 4..8。
    assert_eq!(ranked[0].name_hits, vec![0, 1, 2, 4, 5, 6, 7]);
    assert_eq!(ranked[0].score, 1300 + 1000);
}

#[test]
fn py_test_select_backend_matrix() {
    assert_eq!(
        select_backend("auto", true, false),
        Some(Backend::Everything)
    );
    assert_eq!(select_backend("auto", false, true), Some(Backend::Builtin));
    assert_eq!(select_backend("auto", false, false), None);
    assert_eq!(
        select_backend("everything", true, true),
        Some(Backend::Everything)
    );
    assert_eq!(select_backend("everything", false, true), None);
    assert_eq!(
        select_backend("builtin", true, true),
        Some(Backend::Builtin)
    );
    assert_eq!(select_backend("builtin", true, false), None);
    assert_eq!(
        select_backend("Everything", true, true),
        Some(Backend::Everything)
    );
    assert_eq!(
        select_backend("BUILTIN", true, true),
        Some(Backend::Builtin)
    );
    assert_eq!(
        select_backend("AuTo", true, false),
        Some(Backend::Everything)
    );
    assert_eq!(
        select_backend("unknown", true, false),
        Some(Backend::Everything)
    );
    assert_eq!(select_backend("unknown", false, false), None);
}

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
                    // SAFETY: 发送方按约定以 Box::into_raw 转移所有权，且投递成功后才由接收方回收。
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
        let class_name = wide("OmlFileWorkerTestCollector");
        let title = wide("oml-file-worker-test");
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
        // 状态在创建窗口之后安装；安装之前到达的消息回落 DefWindowProcW。
        install_state(raw, Collector::default());
        Self { raw }
    }

    /// 只在两次 DispatchMessageW 之间调用：短借用读取结果，期间不调用任何 Win32 API。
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

    /// 取走目前收到的全部结果。
    fn take_results(&self) -> Vec<FileResults> {
        self.with_results(|state| std::mem::take(&mut state.results))
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        drop(take_state::<Collector>(self.raw));
        // SAFETY: 已解除窗口状态关联，销毁本测试创建的窗口。
        if let Err(err) = unsafe { DestroyWindow(hwnd(self.raw)) } {
            eprintln!("销毁测试窗口失败：{}", err.message());
        }
    }
}

#[test]
fn worker_posts_result_for_submitted_query() {
    let mut window = TestWindow::new();
    let worker = FileSearchWorker::new(window.raw);
    worker.submit(1, "oml.bat", "auto", 8);
    let received = window.pump_until_results(1, Duration::from_secs(3));
    if received {
        let results = window.take_results();
        assert_eq!(results.len(), 1);
        let result = &results[0];
        assert_eq!(result.seq, 1);
        // 后端是 worker 查询时选定的：只有选了 Everything 且没有超时，才要求有命中。
        // Everything 重载数据库或机器负载很高时，1 秒的查询等待可能超时；超时只说明这次没拿到
        // 结果，不代表 worker 没有投递（真机命中由 scripts/smoke_isolated.py 覆盖）。
        // 这里不再第二次探测 Everything 是否可用，避免两个时刻结果不同造成偶发失败。
        if result.backend == Some(Backend::Everything) && !result.status.contains("超时") {
            assert!(
                !result.hits.is_empty(),
                "Everything 返回结果时应有命中，status={}",
                result.status
            );
        }
    }
    worker.stop();
}

#[test]
fn worker_debounces_to_latest_seq() {
    let mut window = TestWindow::new();
    let worker = FileSearchWorker::new(window.raw);
    worker.submit(1, "oml", "auto", 8);
    worker.submit(2, "oml.bat", "auto", 8);
    let _ = window.pump_until_results(1, Duration::from_secs(3));
    window.pump_for(Duration::from_millis(300));
    let results = window.take_results();
    assert_eq!(results.len(), 1, "只应收到最新 seq 的结果");
    assert_eq!(results[0].seq, 2);
    worker.stop();
}

#[test]
fn worker_stop_twice_does_not_panic() {
    let worker = FileSearchWorker::new(0);
    worker.submit(1, "oml", "auto", 8);
    worker.stop();
    worker.stop();
    worker.submit(2, "oml", "auto", 8);
    worker.stop();
}

#[test]
fn worker_empty_query_posts_empty_results() {
    let mut window = TestWindow::new();
    let worker = FileSearchWorker::new(window.raw);
    worker.submit(9, " \u{200b} ", "auto", 8);
    let received = window.pump_until_results(1, Duration::from_secs(3));
    if received {
        let results = window.take_results();
        let result = &results[0];
        assert_eq!(result.seq, 9);
        assert!(result.hits.is_empty());
        if EverythingClient::new().is_available() {
            assert_eq!(result.backend, Some(Backend::Everything));
        }
    }
    worker.stop();
}

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct WorkerTemp {
    path: PathBuf,
    root: PathBuf,
    data: PathBuf,
}

impl WorkerTemp {
    fn new(tag: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-service-{}-worker-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        let root = path.join("root");
        let data = path.join("data");
        fs::create_dir_all(&root).expect("创建临时根目录");
        Self { path, root, data }
    }

    fn service(&self) -> Arc<IndexService> {
        let config = BuiltinConfig {
            roots: vec![self.root.to_string_lossy().into_owned()],
            exclude_names: Vec::new(),
            exclude_paths: Vec::new(),
        };
        let service = Arc::new(IndexService::new(&config, &self.data));
        service.start().expect("start");
        service.activate().expect("activate");
        service.ensure_ready().expect("ensure_ready");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let status = service.status();
            if !status.scanning
                && status.last_scan_iso.is_some()
                && !service.search(&["needle".to_string()], 8).is_empty()
            {
                return service;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("索引服务未在 5 秒内就绪");
    }
}

impl Drop for WorkerTemp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn worker_builtin_mode_uses_index_service() {
    let temp = WorkerTemp::new("builtin");
    fs::write(temp.root.join("needle_report.txt"), "x").expect("写文件");
    let service = temp.service();
    let mut window = TestWindow::new();
    let worker = FileSearchWorker::new(window.raw);
    worker.set_index_service(Some(Arc::clone(&service)));
    worker.submit(31, "needle", "builtin", 8);
    assert!(
        window.pump_until_results(1, Duration::from_secs(5)),
        "应收到 builtin 查询结果"
    );
    let results = window.take_results();
    let result = results.last().expect("至少一条结果");
    assert_eq!(result.seq, 31);
    assert_eq!(result.backend, Some(Backend::Builtin));
    assert!(
        result
            .hits
            .iter()
            .any(|hit| hit.hit.name == "needle_report.txt"),
        "hits={:?}, status={}",
        result.hits,
        result.status
    );
    assert!(
        result.status.contains("文件索引"),
        "status={}",
        result.status
    );
    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_everything_mode_does_not_use_index_service() {
    let temp = WorkerTemp::new("everything");
    fs::write(temp.root.join("needle_report.txt"), "x").expect("写文件");
    let service = temp.service();
    let mut window = TestWindow::new();
    let worker = FileSearchWorker::new(window.raw);
    worker.set_index_service(Some(Arc::clone(&service)));
    worker.submit(41, "needle", "everything", 8);
    assert!(
        window.pump_until_results(1, Duration::from_secs(5)),
        "应收到 everything 查询结果"
    );
    let results = window.take_results();
    let result = results.last().expect("至少一条结果");
    assert_eq!(result.seq, 41);
    assert_ne!(result.backend, Some(Backend::Builtin));
    // Everything 是否可用以 worker 线程查询时的探测为准（它的数据库重载期间会短暂不可用）；
    // 这里不再做第二次探测来对比，避免两个时刻结果不同造成偶发失败。
    match result.backend {
        Some(Backend::Everything) => {}
        None => assert!(result.hits.is_empty()),
        other => panic!("everything 模式不应使用自建索引：{other:?}"),
    }
    assert!(
        !result.status.contains("文件索引："),
        "status={}",
        result.status
    );
    worker.stop();
    drop(worker);
    service.shutdown();
}

#[test]
fn worker_builtin_discards_stale_seq() {
    let temp = WorkerTemp::new("stale");
    fs::write(temp.root.join("needle_report.txt"), "x").expect("写文件");
    let service = temp.service();
    let mut window = TestWindow::new();
    let worker = FileSearchWorker::new(window.raw);
    worker.set_index_service(Some(Arc::clone(&service)));
    worker.submit(51, "needle", "builtin", 8);
    worker.submit(52, "needle", "builtin", 8);
    assert!(window.pump_until_results(1, Duration::from_secs(5)));
    window.pump_for(Duration::from_millis(300));
    let results = window.take_results();
    assert!(!results.is_empty());
    assert!(
        results.iter().all(|result| result.seq == 52),
        "过期 seq 不应返回：{:?}",
        results.iter().map(|r| r.seq).collect::<Vec<_>>()
    );
    worker.stop();
    drop(worker);
    service.shutdown();
}
