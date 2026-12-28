//! 监听缓冲区溢出：只重扫溢出的根目录，不再排队整库全量扫描。
//!
//! 本文件中的服务层测试共享进程级 `ENUM_HOOK` 与日志单例，用全局 `TEST_LOCK` 串行化，
//! 结束时清理钩子与临时目录。所有测试只操作自建临时目录。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::{IndexService, MAX_MAINTENANCE_RETRIES};
use oml::indexer::{ENUM_HOOK, INDEX_FILENAME, IndexTestHook};
use oml::logging;
use oml::watcher::DirectoryWatcher;
use rusqlite::Connection;

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-overflow-{}-{}-{}",
            std::process::id(),
            tag,
            sequence
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }

    fn root(&self) -> PathBuf {
        let root = self.path.join("root");
        fs::create_dir_all(&root).expect("创建根目录");
        root
    }

    fn data(&self) -> PathBuf {
        self.path.join("data")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn builtin(root: &Path) -> BuiltinConfig {
    builtin_roots(&[root])
}

fn builtin_roots(roots: &[&Path]) -> BuiltinConfig {
    BuiltinConfig {
        roots: roots.iter().map(|root| path_string(root)).collect(),
        exclude_names: Vec::new(),
        exclude_paths: Vec::new(),
    }
}

fn search_has(service: &IndexService, term: &str, expected_name: &str) -> bool {
    service
        .search(&[term.to_string()], 10)
        .into_iter()
        .any(|hit| hit.name == expected_name)
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F) -> bool {
    let started = Instant::now();
    loop {
        if predicate() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

/// 读取 `meta` 表的 `scan_id`（全量扫描完成时递增）。
fn read_scan_id(data: &Path) -> Option<String> {
    let conn = Connection::open(data.join(INDEX_FILENAME)).ok()?;
    conn.busy_timeout(Duration::from_millis(200)).ok()?;
    conn.query_row("SELECT value FROM meta WHERE key = 'scan_id'", [], |row| {
        row.get::<_, String>(0)
    })
    .ok()
}

/// 统计名字以 `prefix` 开头的已索引条目数；数据库瞬态锁失败时返回 `None`。
fn count_entries_with_prefix(data: &Path, prefix: &str) -> Option<i64> {
    let conn = Connection::open(data.join(INDEX_FILENAME)).ok()?;
    conn.busy_timeout(Duration::from_millis(200)).ok()?;
    conn.query_row(
        "SELECT COUNT(*) FROM entries WHERE name LIKE ?1",
        [format!("{prefix}%")],
        |row| row.get::<_, i64>(0),
    )
    .ok()
}

/// 多线程并发创建一批长文件名文件，尽快填满监听缓冲区（返回创建的文件数）。
fn create_parallel_burst(root: &Path, burst: usize) -> usize {
    const THREADS: usize = 8;
    const PER_THREAD: usize = 500;
    let root = root.to_path_buf();
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(THREADS);
        for thread_index in 0..THREADS {
            let root = root.clone();
            let base = thread_index * PER_THREAD;
            handles.push(scope.spawn(move || {
                let padding = "x".repeat(100);
                for index in 0..PER_THREAD {
                    let name = format!(
                        "overflowneedle-{burst:02}-{:05}-{padding}.txt",
                        base + index
                    );
                    fs::write(root.join(&name), "x").expect("写入测试文件");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("创建文件线程不应 panic");
        }
    });
    THREADS * PER_THREAD
}

fn install_blocking_enum() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let first = Arc::new(AtomicBool::new(true));
    let hook: IndexTestHook = Arc::new(move || {
        if first.swap(false, Ordering::SeqCst) {
            let _ = entered_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(10));
        }
    });
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);
    (entered_rx, release_tx)
}

/// 在第 `target` 次（从 0 开始）目录枚举进入时卡住扫描线程。
fn install_blocking_enum_at(target: usize) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: IndexTestHook = Arc::new(move || {
        if calls.fetch_add(1, Ordering::SeqCst) == target {
            let _ = entered_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(10));
        }
    });
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);
    (entered_rx, release_tx)
}

fn direct_children_in_db(data: &Path, parent: &str) -> Option<Vec<(String, bool)>> {
    let conn = Connection::open(data.join(INDEX_FILENAME)).ok()?;
    conn.busy_timeout(Duration::from_millis(200)).ok()?;
    let mut statement = conn
        .prepare(
            "SELECT e.name, e.is_dir FROM entries e JOIN dirs d ON d.id = e.dir_id \
             WHERE d.path = ?1 COLLATE NOCASE",
        )
        .ok()?;
    let rows = statement
        .query_map([parent], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
        })
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let mut rows = rows;
    rows.sort();
    Some(rows)
}

fn direct_children_on_disk(directory: &Path) -> Vec<(String, bool)> {
    let mut rows: Vec<(String, bool)> = fs::read_dir(directory)
        .expect("读取目录")
        .filter_map(Result::ok)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            (name, is_dir)
        })
        .collect();
    rows.sort();
    rows
}

struct HookGuard;

impl HookGuard {
    fn clear() -> Self {
        *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
        HookGuard
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

#[test]
fn live_overflow_reports_watched_root() {
    let _lock = lock_tests();
    let temp = TempDir::new("live-root");
    let root = temp.root();
    let expected = path_string(&std::path::absolute(&root).expect("绝对路径"));
    let overflows: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let watcher = DirectoryWatcher::new(
        &path_string(&root),
        Arc::new({
            // 第一次回调时阻塞监听线程，让后续变更在缓冲区里堆积，从而稳定触发溢出。
            let delayed = AtomicBool::new(false);
            move |_relative: &str| {
                if !delayed.swap(true, Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }),
        None,
        Some(Arc::new({
            let overflows = Arc::clone(&overflows);
            move |reported: &str| {
                overflows
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(reported.to_string());
            }
        })),
        None,
        1024,
    )
    .expect("创建监听");
    watcher.start().expect("启动监听");
    thread::sleep(Duration::from_millis(200));

    let total = create_parallel_burst(&root, 0);
    let overflowed = wait_until(Duration::from_secs(3), || {
        !overflows
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
    });
    watcher.stop(Duration::from_secs(2));

    let reported = overflows
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert!(
        overflowed && !reported.is_empty(),
        "1024 字节缓冲区在并发生成 {total} 个长文件名后应触发溢出回调"
    );
    assert!(
        reported.iter().all(|item| item == &expected),
        "溢出回调应携带被监听的根目录 {expected}，实际：{reported:?}"
    );
}

#[test]
fn service_overflow_rescans_only_root_without_full_scan() {
    let _lock = lock_tests();
    let temp = TempDir::new("service-root");
    let root = temp.root();
    let data = temp.data();
    let log_dir = temp.path.join("logs");
    logging::init(&log_dir).expect("初始化日志");

    let service = IndexService::new(&builtin(&root), &data);
    // 注入 1 KiB 缓冲区，让真实监听在测试时间窗口内稳定溢出。
    service
        .set_watch_buffer_size(1024)
        .expect("start 之前应可注入监听缓冲区大小");
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应已启动"
    );
    let before_scan_id = read_scan_id(&data).expect("初始扫描后应有 scan_id");
    assert_eq!(before_scan_id, "1");
    thread::sleep(Duration::from_millis(200));

    let mut total = 0i64;
    let mut overflowed = false;
    for attempt in 0..4 {
        total += create_parallel_burst(&root, attempt) as i64;
        overflowed = wait_until(Duration::from_secs(2), || {
            fs::read_to_string(log_dir.join("oml.log"))
                .unwrap_or_default()
                .contains("监听缓冲区溢出")
        });
        if overflowed {
            break;
        }
    }
    assert!(
        overflowed,
        "1024 字节缓冲区并发生成 {total} 个长文件名文件应触发监听缓冲区溢出并写入 warn 日志"
    );

    assert!(
        wait_until(Duration::from_secs(20), || {
            count_entries_with_prefix(&data, "overflowneedle-") == Some(total)
        }),
        "溢出时正在写入的文件应在差量重扫后全部入索引（期望 {total} 条）"
    );
    let log = fs::read_to_string(log_dir.join("oml.log")).unwrap_or_default();
    assert!(
        log.contains("监听缓冲区溢出，重扫根目录："),
        "warn 日志应说明只重扫溢出根目录，实际日志：{log}"
    );
    assert_eq!(
        read_scan_id(&data).as_deref(),
        Some(before_scan_id.as_str()),
        "单根溢出重扫不应改变 meta.scan_id（不触发全量扫描）"
    );
    assert!(!service.status().scanning);
    service.shutdown();
}

#[test]
fn service_overflow_only_rescans_overflowed_root() {
    let _lock = lock_tests();
    let temp = TempDir::new("two-roots");
    let root_a = temp.path.join("root-a");
    let root_b = temp.path.join("root-b");
    fs::create_dir_all(&root_a).expect("创建 A 根目录");
    fs::create_dir_all(&root_b).expect("创建 B 根目录");
    let data = temp.data();
    let log_dir = temp.path.join("logs");
    logging::init(&log_dir).expect("初始化日志");

    let service = IndexService::new(&builtin_roots(&[&root_a, &root_b]), &data);
    service
        .set_watch_buffer_size(1024)
        .expect("start 之前应可注入监听缓冲区大小");
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "两个根的监听都应启动"
    );
    let before_scan_id = read_scan_id(&data).expect("初始扫描后应有 scan_id");
    assert_eq!(before_scan_id, "1");
    thread::sleep(Duration::from_millis(200));

    // 溢出前在 B 根登记一个待处理变化，随后的 A 根溢出不得把它清掉。
    fs::write(root_b.join("b-before.txt"), "x").expect("写入 B 根文件");
    let mut total_a = 0i64;
    let mut overflowed = false;
    for attempt in 0..4 {
        total_a += create_parallel_burst(&root_a, attempt) as i64;
        overflowed = wait_until(Duration::from_secs(2), || {
            fs::read_to_string(log_dir.join("oml.log"))
                .unwrap_or_default()
                .contains("监听缓冲区溢出")
        });
        if overflowed {
            break;
        }
    }
    assert!(
        overflowed,
        "1024 字节缓冲区并发多轮生成 {total_a} 个长文件名文件应触发 A 根溢出"
    );
    // 溢出之后 B 根的新建文件仍应正常入索引。
    fs::write(root_b.join("b-after.txt"), "x").expect("写入 B 根文件");

    assert!(
        wait_until(Duration::from_secs(20), || {
            count_entries_with_prefix(&data, "overflowneedle-") == Some(total_a)
        }),
        "A 根被重扫后 {total_a} 个文件应全部入索引"
    );
    assert!(
        wait_until(Duration::from_secs(10), || {
            search_has(&service, "b-before", "b-before.txt")
                && search_has(&service, "b-after", "b-after.txt")
        }),
        "A 根溢出前后 B 根新建的文件都应可搜到"
    );

    let log = fs::read_to_string(log_dir.join("oml.log")).unwrap_or_default();
    let root_a_text = path_string(&root_a);
    let root_b_text = path_string(&root_b);
    let rescan_lines: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("监听缓冲区溢出，重扫根目录："))
        .collect();
    assert!(
        !rescan_lines.is_empty(),
        "日志应记录溢出根目录重扫，实际日志：{log}"
    );
    assert!(
        rescan_lines
            .iter()
            .all(|line| line.contains(&root_a_text) && !line.contains(&root_b_text)),
        "只应重扫溢出的 A 根（{root_a_text}），不应重扫 B 根（{root_b_text}），实际重扫日志：{rescan_lines:?}"
    );
    assert_eq!(
        read_scan_id(&data).as_deref(),
        Some(before_scan_id.as_str()),
        "单根溢出重扫不应改变 meta.scan_id（不触发全量扫描）"
    );
    assert!(!service.status().scanning);
    service.shutdown();
}

#[test]
fn ensure_ready_during_scan_does_not_queue_second_scan() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("ensure-during-scan");
    let root = temp.root();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let data = temp.data();

    let (entered_rx, release_tx) = install_blocking_enum();
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首次全量扫描应进入目录枚举钩子");
    assert!(service.status().scanning);
    service.ensure_ready().expect("扫描期间 ensure_ready");

    release_tx.send(()).expect("释放枚举钩子");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "首次全量扫描应完成"
    );
    let first_scan_id = read_scan_id(&data).expect("应写入 scan_id");
    assert_eq!(first_scan_id, "1");

    // 旧逻辑会在扫描结束后由维护线程补一轮全量扫描（scan_id 变 2）；
    // 观察超过一个维护周期确认不会发生。
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let current = read_scan_id(&data);
        assert_eq!(
            current.as_deref(),
            Some(first_scan_id.as_str()),
            "扫描进行中 ensure_ready 不应排队第二轮全量扫描"
        );
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!service.status().scanning);
    service.shutdown();
}

#[test]
fn fresh_ensure_ready_arms_watcher_before_scan_starts() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("armed-before-scan");
    let root = temp.root();
    fs::write(root.join("armed_scan.txt"), "x").expect("写入测试文件");
    let data = temp.data();

    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let first = Arc::new(AtomicBool::new(true));
    let armed_at_scan_start = Arc::new(AtomicUsize::new(0));
    let service = Arc::new(IndexService::new(&builtin(&root), &data));
    let service_for_hook = Arc::clone(&service);
    let armed_for_hook = Arc::clone(&armed_at_scan_start);
    let hook: IndexTestHook = Arc::new(move || {
        if first.swap(false, Ordering::SeqCst) {
            armed_for_hook.store(service_for_hook.armed_watcher_count(), Ordering::SeqCst);
            let _ = entered_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(10));
        }
    });
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);

    service.ensure_ready().expect("ensure_ready");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("扫描线程应进入目录枚举钩子");
    let armed = armed_at_scan_start.load(Ordering::SeqCst);
    release_tx.send(()).expect("释放枚举钩子");
    assert!(
        armed >= 1,
        "全新数据目录 ensure_ready 后，全量扫描线程开始时至少应有一个已武装监听，实际 {armed}"
    );
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    service.shutdown();
}

#[test]
fn overflow_rescan_failure_requeues_root_and_retries() {
    let _lock = lock_tests();
    let temp = TempDir::new("overflow-retry");
    let root = temp.root();
    let root_text = path_string(&root);
    let data = temp.data();
    let service = IndexService::new(&builtin(&root), &data);
    service
        .set_watch_buffer_size(1024)
        .expect("start 之前应可注入监听缓冲区大小");
    service
        .set_min_rescan_interval(Duration::from_secs(3600))
        .expect("start 之前应可调整最小重扫间隔");
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应已启动"
    );
    let before_scan_id = read_scan_id(&data).expect("初始扫描后应有 scan_id");
    service.set_root_rescan_failures_for_test(1);
    thread::sleep(Duration::from_millis(200));

    let total = create_parallel_burst(&root, 0) as i64;
    // 真实缓冲区溢出依赖调度时序；这里直接注入同一根的溢出事件，
    // 确保服务层一定走到「溢出根重扫失败 → 重新入队 → 重试成功」路径。
    service
        .inject_overflow_for_test(&root_text)
        .expect("注入溢出事件");
    // 突发创建可能跨过多个维护 tick：首次失败、重新入队、重试成功都可能
    // 在 create_parallel_burst 返回前完成，因此不观察瞬时的重试计数，
    // 只等待最终状态（全部索引、计数清零、至少重新入队一次）。
    assert!(
        wait_until(Duration::from_secs(30), || {
            count_entries_with_prefix(&data, "overflowneedle-") == Some(total)
                && service.root_retry_count(&root_text) == 0
                && service.root_retry_requeues() >= 1
                && service.root_rescan_attempts() >= 2
        }),
        "重新入队后的根目录重扫应最终索引全部 {total} 个文件、清除重试计数并至少重新入队一次，剩余重试计数 {}，入队次数 {}，尝试 {}",
        service.root_retry_count(&root_text),
        service.root_retry_requeues(),
        service.root_rescan_attempts()
    );
    assert_eq!(
        service.root_retry_count(&root_text),
        0,
        "重试成功后应清除重试计数"
    );
    assert!(
        service.root_retry_requeues() >= 1,
        "根目录重扫失败后应重新入队，实际入队次数 {}",
        service.root_retry_requeues()
    );
    assert!(
        service.root_rescan_attempts() >= 2,
        "应有首次失败与后续重试尝试，实际 {}",
        service.root_rescan_attempts()
    );
    assert_eq!(
        read_scan_id(&data).as_deref(),
        Some(before_scan_id.as_str()),
        "根目录重试不应触发全量扫描"
    );
    service.shutdown();
}

#[test]
fn overflow_rescan_failure_is_capped_after_max_retries() {
    let _lock = lock_tests();
    let temp = TempDir::new("overflow-retry-cap");
    let root = temp.root();
    let root_text = path_string(&root);
    let data = temp.data();
    let service = IndexService::new(&builtin(&root), &data);
    service
        .set_watch_buffer_size(1024)
        .expect("start 之前应可注入监听缓冲区大小");
    service
        .set_min_rescan_interval(Duration::from_secs(3600))
        .expect("start 之前应可调整最小重扫间隔");
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应已启动"
    );
    assert_eq!(service.status().errors, 0);
    service.set_root_rescan_failures_for_test(MAX_MAINTENANCE_RETRIES + 1);
    thread::sleep(Duration::from_millis(200));

    service
        .inject_overflow_for_test(&root_text)
        .expect("注入溢出事件");
    let max_attempts = (MAX_MAINTENANCE_RETRIES + 1) as u64;
    assert!(
        wait_until(Duration::from_secs(30), || {
            service.root_rescan_attempts() >= max_attempts
                && service.root_retry_count(&root_text) == 0
                && service.status().errors >= 1
        }),
        "根目录重扫失败应重试到上限 {max_attempts} 次尝试、清除重试计数并计入维护错误，实际尝试 {}、剩余重试计数 {}、错误数 {}",
        service.root_rescan_attempts(),
        service.root_retry_count(&root_text),
        service.status().errors
    );
    assert_eq!(
        service.root_retry_count(&root_text),
        0,
        "超过重试上限后应清除重试计数"
    );
    let attempts = service.root_rescan_attempts();
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        service.root_rescan_attempts(),
        attempts,
        "超过重试上限后不应再重新入队根目录"
    );
    assert_eq!(service.root_retry_count(&root_text), 0);
    service.shutdown();
}

#[test]
fn watcher_restart_rescan_failure_requeues_root_until_cap() {
    let _lock = lock_tests();
    let temp = TempDir::new("restart-retry-cap");
    let root = temp.root();
    let root_text = path_string(&root);
    fs::write(root.join("restart_initial.txt"), "x").expect("写入初始文件");
    let data = temp.data();
    let service = IndexService::new(&builtin(&root), &data);
    service
        .set_min_rescan_interval(Duration::from_secs(3600))
        .expect("start 之前应可调整最小重扫间隔");
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应已启动"
    );
    assert!(service.armed_watcher_count() >= 1);
    let errors_before = service.status().errors;
    service.set_root_rescan_failures_for_test(MAX_MAINTENANCE_RETRIES + 1);

    fs::remove_dir_all(&root).expect("删除根目录");
    assert!(
        wait_until(Duration::from_secs(5), || {
            service.status().errors > errors_before
        }),
        "根目录删除后监听应报告错误并退出"
    );
    let errors_after_delete = service.status().errors;
    fs::create_dir_all(&root).expect("重建根目录");
    // 监听重启退避、四次失败尝试与最终放弃都可能跨较长时间，
    // 不观察瞬时的重试计数，直接等待最终状态。
    let max_attempts = (MAX_MAINTENANCE_RETRIES + 1) as u64;
    assert!(
        wait_until(Duration::from_secs(40), || {
            service.root_rescan_attempts() >= max_attempts
                && service.root_retry_count(&root_text) == 0
                && service.status().errors > errors_after_delete
        }),
        "监听重启后的根目录重扫失败应重试到上限 {max_attempts} 次尝试、清除重试计数并计入维护错误，实际尝试 {}、剩余重试计数 {}、错误数 {}",
        service.root_rescan_attempts(),
        service.root_retry_count(&root_text),
        service.status().errors
    );
    assert_eq!(
        service.root_retry_count(&root_text),
        0,
        "超过重试上限后应清除重试计数"
    );
    let attempts = service.root_rescan_attempts();
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        service.root_rescan_attempts(),
        attempts,
        "超过重试上限后不应再重新入队根目录"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            service.armed_watcher_count() >= 1
        }),
        "根目录重建后监听应重新武装"
    );
    service.shutdown();
}

#[test]
fn scanning_blocks_maintenance_writes_and_catches_up_after_scan() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("scanning-no-write");
    let root = temp.root();
    fs::create_dir_all(root.join("blocker")).expect("创建阻塞目录");
    fs::write(root.join("initial.txt"), "x").expect("写入初始文件");
    let root_text = path_string(&root);
    let data = temp.data();
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应已武装"
    );
    sleep_quiet(Duration::from_millis(200));

    let (entered_rx, release_tx) = install_blocking_enum_at(1);
    service.rebuild().expect("rebuild");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("全量扫描应卡在第二个目录 blocker 上");
    assert!(service.status().scanning);
    let batches_before = service.maintenance_batches();

    fs::write(root.join("late_after_enum.txt"), "x").expect("写入扫描期间新文件");
    sleep_quiet(Duration::from_millis(2200));
    assert_eq!(
        service.maintenance_batches(),
        batches_before,
        "全量扫描进行中不应执行维护写入"
    );
    assert_eq!(
        count_entries_with_prefix(&data, "late_after_enum"),
        Some(0),
        "扫描期间的维护批不应被处理"
    );

    release_tx.send(()).expect("放行枚举钩子");
    assert!(
        wait_until(Duration::from_secs(20), || {
            !service.status().scanning
                && count_entries_with_prefix(&data, "late_after_enum") == Some(1)
        }),
        "扫描结束后应处理积压的变更并索引新文件"
    );
    assert!(
        wait_until(Duration::from_secs(10), || {
            direct_children_in_db(&data, &root_text) == Some(direct_children_on_disk(&root))
        }),
        "扫描结束后 root 的目录行应与磁盘一致：db={:?} disk={:?}",
        direct_children_in_db(&data, &root_text),
        direct_children_on_disk(&root)
    );
    assert!(service.maintenance_batches() > batches_before);
    service.shutdown();
}

#[test]
fn scanning_defers_overflow_rescan_until_scan_finishes() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("scanning-overflow");
    let root = temp.root();
    fs::create_dir_all(root.join("blocker")).expect("创建阻塞目录");
    fs::write(root.join("initial.txt"), "x").expect("写入初始文件");
    let root_text = path_string(&root);
    let data = temp.data();
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "初始扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "监听应已武装"
    );
    sleep_quiet(Duration::from_millis(200));

    let (entered_rx, release_tx) = install_blocking_enum_at(1);
    service.rebuild().expect("rebuild");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("全量扫描应卡在第二个目录 blocker 上");
    assert!(service.status().scanning);
    let attempts_before = service.root_rescan_attempts();
    let batches_before = service.maintenance_batches();

    fs::write(root.join("late_after_overflow.txt"), "x").expect("写入扫描期间新文件");
    service
        .inject_overflow_for_test(&root_text)
        .expect("注入溢出记录");
    sleep_quiet(Duration::from_millis(2200));
    assert_eq!(
        service.root_rescan_attempts(),
        attempts_before,
        "扫描进行中不应执行根目录 rescan_tree"
    );
    assert_eq!(
        service.maintenance_batches(),
        batches_before,
        "扫描进行中不应执行批量维护"
    );
    assert_eq!(
        count_entries_with_prefix(&data, "late_after_overflow"),
        Some(0),
        "扫描进行中不应写入新文件"
    );

    release_tx.send(()).expect("放行枚举钩子");
    assert!(
        wait_until(Duration::from_secs(20), || {
            !service.status().scanning
                && service.root_rescan_attempts() > attempts_before
                && count_entries_with_prefix(&data, "late_after_overflow") == Some(1)
        }),
        "扫描结束后才应重扫溢出根并索引新文件：attempts={} scanning={} rows={:?}",
        service.root_rescan_attempts(),
        service.status().scanning,
        count_entries_with_prefix(&data, "late_after_overflow")
    );
    let scan_id = read_scan_id(&data).expect("扫描后应有 scan_id");
    sleep_quiet(Duration::from_millis(1200));
    assert_eq!(
        read_scan_id(&data).as_deref(),
        Some(scan_id.as_str()),
        "溢出根重扫不应再次触发全量扫描"
    );
    service.shutdown();
}

fn sleep_quiet(duration: Duration) {
    let started = Instant::now();
    while started.elapsed() < duration {
        let remaining = duration - started.elapsed();
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}
