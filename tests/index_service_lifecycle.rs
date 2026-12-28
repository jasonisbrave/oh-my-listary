//! 服务层生命周期与可观测性测试：待补扫标记、停止前冲刷、扫描结束回调、
//! 状态文件、监听失败列表、监听降级复位、24 小时刷新与剪枝重启用。
//!
//! 只操作自建临时目录；使用进程级 `ENUM_HOOK` / 被弃监听资源的测试用 `TEST_LOCK` 串行化。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::{
    IndexService, STATUS_FILENAME, ScanFinishedHook, ScanSummary, ServiceStatus,
};
use oml::indexer::{ENUM_HOOK, FileIndex, IndexTestHook};
use oml::watcher::{
    MAX_ABANDONED_RESOURCES, abandoned_count, reclaim_abandoned, test_abandon_resource,
    test_signal_all_abandoned,
};

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-service-{}-{}-{}",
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
    BuiltinConfig {
        roots: vec![path_string(root)],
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
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

fn search_has(service: &IndexService, term: &str, expected_name: &str) -> bool {
    service
        .search(&[term.to_string()], 10)
        .into_iter()
        .any(|hit| hit.name == expected_name)
}

fn install_summary_hook() -> (ScanFinishedHook, Arc<Mutex<Vec<ScanSummary>>>) {
    let summaries = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&summaries);
    let hook: ScanFinishedHook = Arc::new(move |summary: ScanSummary| {
        sink.lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(summary);
    });
    (hook, summaries)
}

fn summary_count(summaries: &Arc<Mutex<Vec<ScanSummary>>>) -> usize {
    summaries
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .len()
}

fn wait_summaries(
    summaries: &Arc<Mutex<Vec<ScanSummary>>>,
    count: usize,
    timeout: Duration,
) -> bool {
    wait_until(timeout, || summary_count(summaries) >= count)
}

fn read_scan_requested(data: &Path, root: &Path) -> bool {
    let roots = vec![path_string(root)];
    let index = FileIndex::open(data, Some(&roots), &[], &[]).expect("只读打开索引检查待补扫标记");
    let requested = index.scan_requested();
    index.close(Some(Duration::from_secs(2)));
    requested
}

/// 只阻塞首次目录枚举，返回（进入信号，放行发送端）。
fn install_blocking_enum_first() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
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

fn clear_enum_hook() {
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

fn drain_abandoned() {
    test_signal_all_abandoned();
    reclaim_abandoned();
}

#[test]
fn deactivate_sets_scan_requested_and_activate_uses_prune_scan() {
    let _lock = lock_tests();
    let temp = TempDir::new("scan-requested");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    let (hook, summaries) = install_summary_hook();
    service.set_scan_finished_hook(Some(hook));

    service.activate().expect("启用应成功");
    assert!(
        wait_scanned(&service, Duration::from_secs(15)),
        "首次扫描应完成"
    );
    assert!(wait_summaries(&summaries, 1, Duration::from_secs(5)));
    {
        let items = summaries.lock().unwrap_or_else(|error| error.into_inner());
        assert!(
            items[0].rebuild,
            "首次扫描（从未扫描过）应传 rebuild = true"
        );
        assert!(items[0].ok);
        assert_eq!(items[0].errors, 0);
        assert!(items[0].last_error.is_none());
        assert!(!items[0].finished_iso.is_empty());
    }
    assert!(
        !service.scan_requested_for_test(),
        "扫描成功完成后应清除待补扫标记"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !service.force_full_scan()),
        "成功后不应残留强制全量标志"
    );

    service.deactivate();
    assert!(service.scan_requested_for_test(), "停用应持久化待补扫标记");
    assert!(
        read_scan_requested(&data, &root),
        "待补扫标记应写入索引 meta，跨关闭持久"
    );

    service.activate().expect("重新启用应成功");
    assert!(
        wait_summaries(&summaries, 2, Duration::from_secs(15)),
        "重新启用后应完成一次扫描"
    );
    {
        let items = summaries.lock().unwrap_or_else(|error| error.into_inner());
        assert!(
            !items[1].rebuild,
            "重新启用应走剪枝扫描（rebuild = false），而不是强制全量"
        );
        assert!(items[1].ok);
    }
    assert!(
        !service.scan_requested_for_test(),
        "剪枝扫描成功完成后应清除待补扫标记"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !service.force_full_scan()),
        "重新启用不应残留强制全量标志"
    );
    assert!(
        !read_scan_requested(&data, &root),
        "待补扫标记应已从索引 meta 清除"
    );
    assert!(wait_scanned(&service, Duration::from_secs(10)));
    assert!(search_has(&service, "alpha", "alpha.txt"));

    let status = service.status();
    let last = status.last_scan.expect("status 应返回最近一次扫描结果");
    assert!(!last.rebuild, "last_scan 应与本次剪枝扫描一致");
    assert!(last.ok);
    assert_eq!(last.errors, 0);
    assert!(last.last_error.is_none());

    service.shutdown();
}

#[test]
fn rebuild_and_24h_refresh_pass_rebuild_true() {
    let _lock = lock_tests();
    let temp = TempDir::new("rebuild-flag");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    let (hook, summaries) = install_summary_hook();
    service.set_scan_finished_hook(Some(hook));

    service.activate().expect("启用应成功");
    assert!(wait_summaries(&summaries, 1, Duration::from_secs(15)));

    service.rebuild().expect("重建应成功");
    assert!(
        wait_summaries(&summaries, 2, Duration::from_secs(15)),
        "重建应完成一次扫描"
    );
    {
        let items = summaries.lock().unwrap_or_else(|error| error.into_inner());
        assert!(items[1].rebuild, "rebuild() 应传 rebuild = true");
        assert!(items[1].ok);
    }
    assert!(!service.scan_requested_for_test());

    // 24 小时刷新：把最大年龄设为 0，停用（置待补扫标记）后再启用，应因超龄走全量。
    // 年龄按整秒计算，等跨过一个整秒再启用，确保 age > 0。
    service.set_full_scan_max_age_for_test(Some(Duration::ZERO));
    thread::sleep(Duration::from_millis(1100));
    service.deactivate();
    service.activate().expect("重新启用应成功");
    assert!(
        wait_summaries(&summaries, 3, Duration::from_secs(15)),
        "重新启用后应完成一次扫描"
    );
    {
        let items = summaries.lock().unwrap_or_else(|error| error.into_inner());
        assert!(
            items[2].rebuild,
            "超过 24 小时（FULL_SCAN_MAX_AGE 到期）应传 rebuild = true"
        );
        assert!(items[2].ok);
    }
    assert!(!service.scan_requested_for_test());

    service.shutdown();
}

#[test]
fn scan_finished_hook_reports_read_errors_and_last_error() {
    let _lock = lock_tests();
    let temp = TempDir::new("scan-errors");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    // 缺失的根目录 read_dir 失败，制造一个无法读取的目录。
    let missing = temp.path.join("missing-root");
    let config = BuiltinConfig {
        roots: vec![path_string(&root), path_string(&missing)],
        exclude_names: Vec::new(),
        exclude_paths: Vec::new(),
    };
    let service = IndexService::new(&config, &data);
    let (hook, summaries) = install_summary_hook();
    service.set_scan_finished_hook(Some(hook));

    service.activate().expect("启用应成功");
    assert!(
        wait_summaries(&summaries, 1, Duration::from_secs(15)),
        "扫描应完成并触发 hook"
    );
    let summary = {
        let items = summaries.lock().unwrap_or_else(|error| error.into_inner());
        items[0].clone()
    };
    assert!(summary.ok, "目录读取失败仍视为扫描正常完成");
    assert!(summary.errors >= 1, "应报告无法读取的目录数");
    assert_eq!(
        summary.last_error,
        Some(format!("{} 个目录无法读取", summary.errors))
    );
    let status_last = service.status().last_scan.expect("status 应包含 last_scan");
    assert_eq!(status_last.errors, summary.errors);
    assert_eq!(status_last.last_error, summary.last_error);
    assert_eq!(status_last.ok, summary.ok);
    assert_eq!(status_last.rebuild, summary.rebuild);

    service.shutdown();
}

#[test]
fn cancelled_scan_does_not_invoke_scan_finished_hook() {
    let _lock = lock_tests();
    let temp = TempDir::new("cancel-hook");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    let (hook, summaries) = install_summary_hook();
    service.set_scan_finished_hook(Some(hook));

    service.activate().expect("启用应成功");
    assert!(
        wait_summaries(&summaries, 1, Duration::from_secs(15)),
        "首次扫描应完成"
    );
    assert!(wait_until(Duration::from_secs(5), || !service.force_full_scan()));

    // 重建扫描阻塞在目录枚举钩子上，随后被停用取消（钩子仍阻塞，deactivate 在等待超时后返回）。
    let (entered_rx, release_tx) = install_blocking_enum_first();
    service.rebuild().expect("重建应成功启动扫描");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("重建扫描应进入目录枚举钩子");

    service.deactivate();
    release_tx.send(()).expect("放行被取消的扫描");
    clear_enum_hook();
    // 等被取消的扫描线程真正结束（scanning 清零）再重新启用：
    // 否则 activate 可能看到旧扫描仍占着 scanning，跳过启动新扫描，测试偶发超时。
    assert!(
        wait_until(Duration::from_secs(5), || !service.status().scanning),
        "被取消的重建扫描应结束并清除 scanning"
    );
    assert_eq!(
        summary_count(&summaries),
        1,
        "被取消的重建扫描不得触发 scan_finished_hook"
    );

    // 重新启用后的新扫描正常完成，只新增一次回调（证明旧的被取消扫描确实没有回调）。
    service.activate().expect("重新启用应成功");
    assert!(
        wait_summaries(&summaries, 2, Duration::from_secs(15)),
        "新扫描应完成并触发 hook"
    );
    {
        let items = summaries.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(items.len(), 2, "只有新扫描触发了一次回调");
        assert!(!items[1].rebuild, "重新启用走剪枝扫描");
        assert!(items[1].ok);
    }
    service.shutdown();
}

#[test]
fn shutdown_flushes_pending_changes_into_index() {
    let _lock = lock_tests();
    let temp = TempDir::new("shutdown-flush");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    service.activate().expect("启用应成功");
    assert!(wait_scanned(&service, Duration::from_secs(15)));
    assert!(search_has(&service, "alpha", "alpha.txt"));

    // 写入新文件后立刻关闭，让变更留在合并队列里由 shutdown 的冲刷路径处理。
    fs::write(root.join("beta.txt"), "y").expect("写入新文件");
    assert!(
        wait_until(Duration::from_secs(10), || {
            service.coalescer_pending_count() > 0 || search_has(&service, "beta", "beta.txt")
        }),
        "应观察到待处理变更"
    );
    service.shutdown();
    assert!(
        !read_scan_requested(&data, &root),
        "待处理变更在预算内冲刷完成，不应残留待补扫标记"
    );

    let reopened = IndexService::new(&builtin(&root), &data);
    reopened.activate().expect("重新启用应成功");
    assert!(wait_scanned(&reopened, Duration::from_secs(15)));
    assert!(
        search_has(&reopened, "beta", "beta.txt"),
        "shutdown 冲刷的变更应在重新打开后的索引里可见"
    );
    reopened.shutdown();
}

#[test]
fn unflushed_overflow_sets_scan_requested_for_next_start() {
    let _lock = lock_tests();
    let temp = TempDir::new("overflow-marker");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    let (hook, summaries) = install_summary_hook();
    service.set_scan_finished_hook(Some(hook));
    service.activate().expect("启用应成功");
    assert!(wait_summaries(&summaries, 1, Duration::from_secs(15)));

    // 溢出无法在关闭时沿维护路径补扫，应落成待补扫标记。
    fs::write(root.join("gamma.txt"), "z").expect("写入新文件");
    service
        .inject_overflow_for_test(&path_string(&root))
        .expect("注入溢出");
    service.shutdown();
    assert!(
        read_scan_requested(&data, &root),
        "溢出冲刷不完时应持久化待补扫标记"
    );

    let reopened = IndexService::new(&builtin(&root), &data);
    let (hook2, summaries2) = install_summary_hook();
    reopened.set_scan_finished_hook(Some(hook2));
    reopened.activate().expect("重新启用应成功");
    assert!(
        wait_summaries(&summaries2, 1, Duration::from_secs(15)),
        "待补扫标记应触发一次剪枝扫描"
    );
    {
        let items = summaries2.lock().unwrap_or_else(|error| error.into_inner());
        assert!(!items[0].rebuild, "待补扫标记只做剪枝扫描");
    }
    assert!(
        !reopened.scan_requested_for_test(),
        "补扫成功后应清除待补扫标记"
    );
    assert!(search_has(&reopened, "gamma", "gamma.txt"));
    reopened.shutdown();
}

#[test]
fn status_file_written_on_lifecycle_changes_and_removed_on_shutdown() {
    let _lock = lock_tests();
    let temp = TempDir::new("status-file");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let status_path = ServiceStatus::status_file_path(&data);
    assert_eq!(status_path, data.join(STATUS_FILENAME));

    let service = IndexService::new(&builtin(&root), &data);
    service.activate().expect("启用应成功");
    assert!(
        wait_until(Duration::from_secs(5), || {
            fs::read_to_string(&status_path)
                .ok()
                .and_then(|text| ServiceStatus::from_json(&text))
                .is_some_and(|status| status.active && status.last_scan.is_some())
        }),
        "启用并扫描完成后应写出含 last_scan 的完整状态文件"
    );
    let parsed = ServiceStatus::from_json(&fs::read_to_string(&status_path).expect("读取状态文件"))
        .expect("状态文件应为合法 JSON");
    assert!(parsed.active);
    assert!(parsed.last_scan.as_ref().is_some_and(|scan| scan.ok));

    service.deactivate();
    let parsed = ServiceStatus::from_json(&fs::read_to_string(&status_path).expect("读取状态文件"))
        .expect("停用后状态文件应为合法 JSON");
    assert!(!parsed.active, "停用后状态文件应反映 active = false");

    service.shutdown();
    assert!(
        !status_path.exists(),
        "shutdown 后应删除状态文件：{}",
        status_path.display()
    );
}

#[test]
fn status_file_is_written_atomically_for_concurrent_readers() {
    let _lock = lock_tests();
    let temp = TempDir::new("status-atomic");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let status_path = ServiceStatus::status_file_path(&data);

    let service = Arc::new(IndexService::new(&builtin(&root), &data));
    service.activate().expect("启用应成功");
    assert!(wait_scanned(&service, Duration::from_secs(15)));
    // 等维护线程把状态文件写出来，读者才有文件可读。
    assert!(
        wait_until(Duration::from_secs(5), || status_path.exists()),
        "状态文件应已生成"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let stop = Arc::clone(&stop);
        let path = status_path.clone();
        thread::spawn(move || {
            let mut valid = 0usize;
            while !stop.load(Ordering::SeqCst) {
                match fs::read_to_string(&path) {
                    Ok(text) => {
                        if ServiceStatus::from_json(&text).is_none() {
                            return (valid, Some(text));
                        }
                        valid += 1;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return (valid, Some(format!("读取失败：{err}"))),
                }
            }
            (valid, None)
        })
    };

    // 反复停用 / 启用触发状态写入，读者只应看到完整 JSON。
    for _ in 0..3 {
        service.deactivate();
        service.activate().expect("重新启用应成功");
        assert!(wait_scanned(&service, Duration::from_secs(15)));
    }
    stop.store(true, Ordering::SeqCst);
    let (valid, bad) = reader.join().expect("读者线程不应 panic");
    assert!(bad.is_none(), "并发读者读到了不完整的 JSON：{bad:?}");
    assert!(valid > 0, "并发读者应至少读到一次完整状态");

    service.shutdown();
}

#[test]
fn watcher_failed_roots_are_bounded_logged_once_and_cleared() {
    let _lock = lock_tests();
    let temp = TempDir::new("watcher-failed");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let mut roots = vec![path_string(&root)];
    let mut missing = Vec::new();
    for index in 0..33 {
        let path = temp.path.join(format!("missing-{index}"));
        missing.push(path_string(&path));
        roots.push(path_string(&path));
    }
    let config = BuiltinConfig {
        roots,
        exclude_names: Vec::new(),
        exclude_paths: Vec::new(),
    };
    let service = IndexService::new(&config, &data);
    service.set_watch_restart_backoff_for_test(Duration::from_millis(100));
    service.activate().expect("监听失败不应阻止启用索引");
    assert!(wait_scanned(&service, Duration::from_secs(15)));

    assert!(
        wait_until(Duration::from_secs(10), || {
            service.status().watcher_failed_roots.len() == 32
        }),
        "失败根目录列表应填满并封顶在 32 条"
    );
    let failed = service.status().watcher_failed_roots;
    assert_eq!(failed.len(), 32);
    assert!(
        !failed.contains(&missing[0]),
        "超出上限后应移除最早失败的根目录"
    );
    assert!(
        failed.contains(&missing[32]),
        "最新失败的根目录应保留在列表中"
    );
    assert!(
        !failed.contains(&path_string(&root)),
        "正常监听的根目录不应在失败列表中"
    );

    // 让其中一个缺失根目录恢复：监听重启成功后应从失败列表移除。
    fs::create_dir_all(&missing[32]).expect("创建恢复的根目录");
    assert!(
        wait_until(Duration::from_secs(15), || {
            !service.status().watcher_failed_roots.contains(&missing[32])
        }),
        "监听恢复成功后应从失败列表移除该路径"
    );

    // 重新配置：失败列表清空，并按新配置重建监听。
    let valid_config = builtin(&root);
    service.reconfigure(&valid_config).expect("重新配置应成功");
    assert!(
        wait_until(Duration::from_secs(10), || {
            service.status().watcher_failed_roots.is_empty()
        }),
        "重新配置后失败列表应清空"
    );
    assert!(
        wait_until(Duration::from_secs(10), || {
            service.status().watching && service.armed_watcher_count() >= 1
        }),
        "重新配置后监听应恢复"
    );
    service.shutdown();
}

#[test]
fn watch_degraded_set_on_overflow_pause_and_reset_on_reenable_and_reconfigure() {
    let _lock = lock_tests();
    test_signal_all_abandoned();
    reclaim_abandoned();
    let temp = TempDir::new("watch-degraded");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("needle.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);

    for _ in 0..MAX_ABANDONED_RESOURCES {
        test_abandon_resource(false);
    }
    assert_eq!(abandoned_count(), MAX_ABANDONED_RESOURCES);

    service.activate().expect("降级状态下仍应能启用索引");
    assert!(wait_scanned(&service, Duration::from_secs(15)));
    let status = service.status();
    assert!(
        status.watch_degraded,
        "被弃监听资源达到上限后 status 应置位 watch_degraded"
    );
    assert!(!status.watching, "降级后不再启动监听");
    assert!(search_has(&service, "needle", "needle.txt"));

    // 重新启用：降级标记复位（资源仍满时再次置位，清理后恢复监听）。
    service.deactivate();
    assert!(
        !service.status().watch_degraded,
        "停用后 watch_degraded 应复位"
    );
    drain_abandoned();
    assert_eq!(abandoned_count(), 0);
    service.activate().expect("重新启用应成功");
    assert!(wait_scanned(&service, Duration::from_secs(15)));
    assert!(
        wait_until(Duration::from_secs(10), || {
            let status = service.status();
            !status.watch_degraded && status.watching
        }),
        "重新启用后 watch_degraded 应复位且监听恢复"
    );

    // 再次制造降级，然后用 reconfigure 复位。
    service.deactivate();
    for _ in 0..MAX_ABANDONED_RESOURCES {
        test_abandon_resource(false);
    }
    service.activate().expect("重新启用应成功");
    assert!(wait_scanned(&service, Duration::from_secs(15)));
    assert!(
        service.status().watch_degraded,
        "再次降级应置位 watch_degraded"
    );
    drain_abandoned();
    service
        .reconfigure(&builtin(&root))
        .expect("重新配置应成功");
    assert!(
        wait_until(Duration::from_secs(10), || {
            let status = service.status();
            !status.watch_degraded && status.watching
        }),
        "重新配置后 watch_degraded 应复位且监听恢复"
    );

    service.shutdown();
    drain_abandoned();
    assert_eq!(abandoned_count(), 0);
}

type BlockingBatchHook = (
    mpsc::Receiver<()>,
    mpsc::Sender<()>,
    Arc<AtomicBool>,
    Arc<dyn Fn() + Send + Sync>,
);

fn install_blocking_batch_hook() -> BlockingBatchHook {
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let first = Arc::new(AtomicBool::new(true));
    let done = Arc::new(AtomicBool::new(false));
    let done_hook = Arc::clone(&done);
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if first.swap(false, Ordering::SeqCst) {
            let _ = entered_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(15));
            done_hook.store(true, Ordering::SeqCst);
        }
    });
    (entered_rx, release_tx, done, hook)
}

#[test]
fn detached_maintenance_marks_scan_requested_on_shutdown() {
    let _lock = lock_tests();
    let temp = TempDir::new("detached-shutdown");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    service.activate().expect("启用应成功");
    assert!(wait_scanned(&service, Duration::from_secs(15)));

    let (entered_rx, release_tx, done, hook) = install_blocking_batch_hook();
    service.set_maintenance_batch_taken_hook_for_test(Some(hook));
    fs::write(root.join("beta.txt"), "y").expect("写入第二个测试文件");
    assert!(
        entered_rx.recv_timeout(Duration::from_secs(15)).is_ok(),
        "维护线程应取到变更批"
    );

    // 维护线程仍卡在已取出的批次上：关闭时 3 秒等待超时后会被分离，该批可能未落库。
    service.shutdown();
    release_tx.send(()).expect("放行维护线程");
    assert!(wait_until(Duration::from_secs(5), || {
        done.load(Ordering::SeqCst)
    }));
    assert!(
        read_scan_requested(&data, &root),
        "维护线程被分离时可能未落库的批次必须补写待补扫标记"
    );
}

#[test]
fn discarded_batch_after_generation_change_marks_scan_requested() {
    let _lock = lock_tests();
    let temp = TempDir::new("discarded-batch");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    service.activate().expect("启用应成功");
    assert!(wait_scanned(&service, Duration::from_secs(15)));

    let (entered_rx, release_tx, done, hook) = install_blocking_batch_hook();
    service.set_maintenance_batch_taken_hook_for_test(Some(hook));
    service.set_batch_maintenance_failures_for_test(1);
    fs::write(root.join("beta.txt"), "y").expect("写入第二个测试文件");
    assert!(
        entered_rx.recv_timeout(Duration::from_secs(15)).is_ok(),
        "维护线程应取到变更批"
    );

    // 取批之后换代并重新启用：剪枝扫描完成会清掉停用时写入的标记。
    service.deactivate();
    service.activate().expect("重新启用应成功");
    assert!(
        wait_until(Duration::from_secs(15), || {
            let status = service.status();
            !service.scan_requested_for_test() && !status.scanning
        }),
        "重新启用后的剪枝扫描应完成并清除停用标记"
    );

    // 放行旧维护线程：它在旧代次上失败并丢弃已出队的批次，必须补写待补扫标记。
    release_tx.send(()).expect("放行维护线程");
    assert!(wait_until(Duration::from_secs(5), || {
        done.load(Ordering::SeqCst)
    }));
    assert!(
        wait_until(Duration::from_secs(5), || {
            service.scan_requested_for_test()
        }),
        "换代后丢弃的已出队批次必须补写待补扫标记"
    );
    service.shutdown();
}

#[test]
fn stale_generation_scan_finished_does_not_clear_marker_or_call_hook() {
    let _lock = lock_tests();
    let temp = TempDir::new("stale-scan-callback");
    let root = temp.root();
    let data = temp.data();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let service = IndexService::new(&builtin(&root), &data);
    let (summary_hook, summaries) = install_summary_hook();
    service.set_scan_finished_hook(Some(summary_hook));

    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let test_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = entered_tx.send(());
        let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
        let _ = guard.recv_timeout(Duration::from_secs(15));
    });
    service.set_scan_finished_test_hook(Some(test_hook));
    service.activate().expect("启用应成功");
    assert!(
        entered_rx.recv_timeout(Duration::from_secs(15)).is_ok(),
        "首次扫描的最终回调应进入测试接缝"
    );

    // 最终回调停在接缝里时停用服务：代次推进、active 置 false、并写入待补扫标记。
    service.deactivate();
    release_tx.send(()).expect("放行扫描回调");
    assert!(
        wait_until(Duration::from_secs(5), || !service.status().scanning),
        "旧代次扫描线程应退出"
    );
    assert_eq!(
        summary_count(&summaries),
        0,
        "旧代次的扫描结束回调不得调用 scan_finished_hook"
    );
    assert!(
        service.scan_requested_for_test(),
        "旧代次的扫描结束回调不得清除待补扫标记"
    );
    service.shutdown();
}
