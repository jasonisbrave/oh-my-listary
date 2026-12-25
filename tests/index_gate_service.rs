//! 门禁修复测试（B1 / S3）：在途打开与停止/重配/停用并发，以及回滚旧配置同步重开。
//!
//! 本文件中的测试共享进程级 `OPEN_HOOK`，用全局 `TEST_LOCK` 串行化，结束时清理钩子与临时目录。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::IndexService;
use oml::indexer::{IndexTestHook, OPEN_HOOK};

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-gate-service-{}-{}-{}",
            std::process::id(),
            tag,
            sequence
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn clear_hooks() {
    *OPEN_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

struct GateGuard;

impl GateGuard {
    fn clear() -> Self {
        clear_hooks();
        GateGuard
    }
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        clear_hooks();
    }
}

fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn builtin(roots: &[PathBuf]) -> BuiltinConfig {
    BuiltinConfig {
        roots: roots
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        exclude_names: Vec::new(),
        exclude_paths: Vec::new(),
    }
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

fn search_names(service: &IndexService, term: &str, limit: usize) -> Vec<String> {
    service
        .search(&[term.to_string()], limit)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

/// 安装一次性阻塞钩子：第一次 `FileIndex::open` 通知 entered 并等待 release。
fn install_blocking_open() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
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
    *OPEN_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);
    (entered_rx, release_tx)
}

#[test]
fn b1_inflight_ensure_ready_does_not_survive_shutdown() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let temp = TempDir::new("b1-shutdown");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("root");
    fs::write(root.join("needle.txt"), "x").expect("文件");

    let service = Arc::new(IndexService::new(
        &builtin(std::slice::from_ref(&root)),
        &temp.path.join("data"),
    ));
    let (entered_rx, release_tx) = install_blocking_open();
    let worker = Arc::clone(&service);
    let handle = thread::spawn(move || worker.ensure_ready());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("打开钩子应被调用");

    let started = Instant::now();
    service.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "shutdown 不应被在途打开阻塞"
    );
    release_tx.send(()).expect("释放钩子");
    let result = handle.join().expect("打开线程不应 panic");
    let error = result.expect_err("旧代际的打开必须失败");
    assert!(
        error.contains("配置已变化，本次打开作废"),
        "错误信息应说明本次打开作废，实际：{error}"
    );

    let status = service.status();
    assert!(!status.active, "shutdown 后不应被重新激活");
    assert!(!status.scanning);
    assert!(!status.watching);
    assert_eq!(status.entries, 0);

    thread::sleep(Duration::from_millis(300));
    let status = service.status();
    assert!(!status.active && !status.watching && !status.scanning);
    assert_eq!(status.entries, 0, "shutdown 后服务不得复活");
    service.shutdown();
}

#[test]
fn b1_inflight_ensure_ready_does_not_survive_deactivate() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let temp = TempDir::new("b1-deactivate");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("root");
    fs::write(root.join("needle.txt"), "x").expect("文件");

    let service = Arc::new(IndexService::new(
        &builtin(std::slice::from_ref(&root)),
        &temp.path.join("data"),
    ));
    let (entered_rx, release_tx) = install_blocking_open();
    let worker = Arc::clone(&service);
    let handle = thread::spawn(move || worker.ensure_ready());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("打开钩子应被调用");

    service.deactivate();
    release_tx.send(()).expect("释放钩子");
    let result = handle.join().expect("打开线程不应 panic");
    let error = result.expect_err("停用后旧代际的打开必须失败");
    assert!(
        error.contains("配置已变化，本次打开作废"),
        "错误信息应说明本次打开作废，实际：{error}"
    );

    let status = service.status();
    assert!(!status.active, "deactivate 后不应被在途打开重新激活");
    assert!(!status.scanning);
    assert!(!status.watching);
    assert_eq!(status.entries, 0);

    thread::sleep(Duration::from_millis(300));
    let status = service.status();
    assert!(!status.active && !status.watching && !status.scanning);
    assert_eq!(status.entries, 0);

    // 停用后正常重新启用仍应可用（stopping 不得卡死）。
    service.activate().expect("重新启用");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, "needle", 10).contains(&"needle.txt".to_string())
        }),
        "重新启用后应索引旧根目录"
    );
    service.shutdown();
}

#[test]
fn b1_inflight_ensure_ready_does_not_survive_reconfigure() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let temp = TempDir::new("b1-reconfigure");
    let root1 = temp.path.join("root1");
    let root2 = temp.path.join("root2");
    fs::create_dir_all(&root1).expect("root1");
    fs::create_dir_all(&root2).expect("root2");
    fs::write(root1.join("old_unique.txt"), "x").expect("旧根文件");
    fs::write(root2.join("new_unique.txt"), "x").expect("新根文件");

    let service = Arc::new(IndexService::new(
        &builtin(std::slice::from_ref(&root1)),
        &temp.path.join("data"),
    ));
    let (entered_rx, release_tx) = install_blocking_open();
    let worker = Arc::clone(&service);
    let open_thread = thread::spawn(move || worker.ensure_ready());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("打开钩子应被调用");

    // reconfigure 会等 open_lock，因此放到独立线程；先确保它已递增代际并进入重开流程。
    let reconfigure_service = Arc::clone(&service);
    let new_builtin = builtin(std::slice::from_ref(&root2));
    let reconfigure_thread = thread::spawn(move || reconfigure_service.reconfigure(&new_builtin));
    thread::sleep(Duration::from_millis(500));
    release_tx.send(()).expect("释放钩子");

    let open_result = open_thread.join().expect("打开线程不应 panic");
    let open_error = open_result.expect_err("重配后旧代际的打开必须失败");
    assert!(
        open_error.contains("配置已变化，本次打开作废"),
        "错误信息应说明本次打开作废，实际：{open_error}"
    );
    reconfigure_thread
        .join()
        .expect("重配线程不应 panic")
        .expect("reconfigure 应成功");

    let status = service.status();
    assert!(status.active, "reconfigure 后应保持启用");
    assert!(
        wait_until(Duration::from_secs(10), || {
            search_names(&service, "new_unique", 10).contains(&"new_unique.txt".to_string())
                && search_names(&service, "old_unique", 10).is_empty()
        }),
        "reconfigure 后应只索引新根目录"
    );
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "新配置应完成扫描"
    );

    fs::write(root1.join("after_switch_gate.txt"), "x").expect("旧根新文件");
    thread::sleep(Duration::from_millis(600));
    assert!(
        search_names(&service, "after_switch_gate", 10).is_empty(),
        "旧根目录不得继续进入索引"
    );
    service.shutdown();
}

#[test]
fn s3_failed_reconfigure_then_rollback_restores_index_and_watcher() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let temp = TempDir::new("s3-rollback");
    let root1 = temp.path.join("root1");
    let root2 = temp.path.join("root2");
    fs::create_dir_all(&root1).expect("root1");
    fs::create_dir_all(&root2).expect("root2");
    fs::write(root1.join("old_unique.txt"), "x").expect("旧根文件");
    fs::write(root2.join("new_unique.txt"), "x").expect("新根文件");
    let data = temp.path.join("data");

    let service = IndexService::new(&builtin(std::slice::from_ref(&root1)), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(wait_scanned(&service, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, "old_unique", 10).contains(&"old_unique.txt".to_string())
        }),
        "初始应索引旧根文件"
    );

    // 下一次 FileIndex::open 前把数据库文件挪走并占位成目录，使打开失败。
    let fired = Arc::new(AtomicBool::new(false));
    let hook_data = data.clone();
    let hook: IndexTestHook = Arc::new(move || {
        if fired.swap(true, Ordering::SeqCst) {
            return;
        }
        let db = hook_data.join("index.sqlite3");
        let backup = hook_data.join("index.sqlite3.bak");
        let _ = fs::remove_dir_all(&backup);
        if db.is_file() {
            fs::rename(&db, &backup).expect("备份数据库文件");
        }
        for suffix in ["-wal", "-shm"] {
            let source = hook_data.join(format!("index.sqlite3{suffix}"));
            let target = hook_data.join(format!("index.sqlite3{suffix}.bak"));
            if source.is_file() {
                fs::rename(&source, &target).expect("备份数据库附属文件");
            }
        }
        fs::create_dir(&db).expect("用目录占位数据库路径");
    });
    *OPEN_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);

    let error = service
        .reconfigure(&builtin(std::slice::from_ref(&root2)))
        .expect_err("新配置打开应失败");
    assert!(!error.is_empty(), "失败应返回中文错误");
    clear_hooks();

    // 还原数据库文件，模拟应用层回滚到旧配置。
    let db = data.join("index.sqlite3");
    fs::remove_dir(&db).expect("移除占位目录");
    let backup = data.join("index.sqlite3.bak");
    if backup.is_file() {
        fs::rename(&backup, &db).expect("还原数据库文件");
    }
    for suffix in ["-wal", "-shm"] {
        let source = data.join(format!("index.sqlite3{suffix}.bak"));
        let target = data.join(format!("index.sqlite3{suffix}"));
        if source.is_file() {
            fs::rename(&source, &target).expect("还原数据库附属文件");
        }
    }

    service
        .reconfigure(&builtin(std::slice::from_ref(&root1)))
        .expect("回滚旧配置应成功");

    // 不依赖懒恢复：reconfigure 返回后旧配置已打开、可搜索、监听已启动。
    let status = service.status();
    assert!(status.active, "回滚后应为启用状态");
    assert!(
        status.entries > 0,
        "回滚后索引应立即打开并带出旧行，实际条目数 {}",
        status.entries
    );
    assert!(
        wait_until(Duration::from_secs(5), || service.status().watching),
        "回滚后监听应在 5 秒内武装"
    );
    assert!(
        search_names(&service, "old_unique", 10).contains(&"old_unique.txt".to_string()),
        "回滚后旧配置应立即可搜索"
    );

    fs::write(root1.join("after_rollback_live_9a7c.txt"), "x").expect("写新文件");
    assert!(
        wait_until(Duration::from_secs(5), || {
            search_names(&service, "after_rollback_live_9a7c", 10)
                .contains(&"after_rollback_live_9a7c.txt".to_string())
        }),
        "回滚后监听应捕获新文件"
    );
    service.shutdown();
}

#[test]
fn watcher_start_returns_armed_before_first_change() {
    let _lock = lock_tests();
    let _guard = GateGuard::clear();
    let temp = TempDir::new("armed");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("创建根目录");
    let root_text = root.to_string_lossy().into_owned();
    let (tx, rx) = mpsc::channel::<String>();
    let on_change: oml::watcher::ChangeCallback = Arc::new(move |relative: &str| {
        let _ = tx.send(relative.to_string());
    });
    let watcher =
        oml::watcher::DirectoryWatcher::new(&root_text, on_change, None, None, None, 64 * 1024)
            .expect("创建监听");
    watcher.start().expect("启动监听");
    assert!(watcher.is_armed(), "start() 返回后监听应已武装");

    fs::write(root.join("armed_gap_probe.txt"), "x").expect("写探测文件");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut captured = false;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(relative)
                if relative
                    .to_ascii_lowercase()
                    .contains("armed_gap_probe.txt") =>
            {
                captured = true;
                break;
            }
            Ok(_) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
    }
    watcher.stop(Duration::from_secs(2));
    assert!(captured, "start() 返回后立刻发生的变更应被已武装的监听捕获");
}
