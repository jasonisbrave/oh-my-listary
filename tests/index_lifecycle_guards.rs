//! 索引服务生命周期守卫：扫描结束后重扫的代次过滤、补扫标志等扫描完成后再清除。
//!
//! 本文件共享进程级 `ENUM_HOOK`，用全局 `TEST_LOCK` 串行化；只操作自建临时目录。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::IndexService;
use oml::indexer::{ENUM_HOOK, INDEX_FILENAME, IndexTestHook};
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
            "oml-rust-test-lifecycle-{}-{}-{}",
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
        thread::sleep(Duration::from_millis(50));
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

/// 读取 `meta` 表的 `scan_id`（全量扫描开始与完成期间递增）。
fn read_scan_id(data: &Path) -> Option<String> {
    let conn = Connection::open(data.join(INDEX_FILENAME)).ok()?;
    conn.busy_timeout(Duration::from_millis(200)).ok()?;
    conn.query_row("SELECT value FROM meta WHERE key = 'scan_id'", [], |row| {
        row.get::<_, String>(0)
    })
    .ok()
}

/// 只阻塞首次目录枚举，便于在扫描进行中做确定性的并发操作。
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

// ---------- 任务 2：扫描结束后重扫的代次过滤 ----------

#[test]
fn deactivate_drops_stale_generation_rescans() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("stale-generation");
    let root = temp.root();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let data = temp.data();
    let root_text = path_string(&root);

    let (entered_rx, release_tx) = install_blocking_enum();
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首次全量扫描应进入目录枚举钩子");

    let old_generation = service.generation();
    service.requeue_post_scan_rescan_for_test(old_generation, &root_text);
    assert_eq!(
        service.pending_post_scan_rescans(),
        vec![root_text.clone()],
        "启用时当前代次入队应保留"
    );

    service.deactivate();
    assert!(
        service.pending_post_scan_rescans().is_empty(),
        "deactivate 应清空等待重扫队列"
    );

    // 旧维护轮次持有的是停用前的代次：重新入队必须被丢弃。
    service.requeue_post_scan_rescan_for_test(old_generation, &root_text);
    assert!(
        service.pending_post_scan_rescans().is_empty(),
        "旧代次的入队应在停用后被丢弃"
    );
    assert_ne!(service.generation(), old_generation, "停用后代次应变化");

    release_tx.send(()).expect("释放枚举钩子");
    service.shutdown();
}

#[test]
fn inactive_reconfigure_clears_pending_rescans() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("reconfigure-inactive");
    let root = temp.root();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let data = temp.data();
    let config = builtin(&root);
    let root_text = path_string(&root);

    // 从未启动的服务：inactive 提前返回分支也应保持队列为空。
    {
        let fresh = IndexService::new(&config, &data);
        let mut changed = config.clone();
        changed.exclude_names.push("node_modules".to_string());
        fresh.reconfigure(&changed).expect("未启动时重配应成功");
        assert!(fresh.pending_post_scan_rescans().is_empty());
    }

    // 启用时入队 → 停用清空 → inactive 重配后仍为空。
    let (entered_rx, release_tx) = install_blocking_enum();
    let service = IndexService::new(&config, &data);
    service.start().expect("start");
    service.activate().expect("activate");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首次全量扫描应进入目录枚举钩子");

    let generation = service.generation();
    service.requeue_post_scan_rescan_for_test(generation, &root_text);
    assert_eq!(service.pending_post_scan_rescans(), vec![root_text.clone()]);

    service.deactivate();
    assert!(
        service.pending_post_scan_rescans().is_empty(),
        "停用后队列应已清空"
    );
    release_tx.send(()).expect("释放枚举钩子");

    let mut changed = config.clone();
    changed.exclude_names.push("node_modules".to_string());
    service.reconfigure(&changed).expect("inactive 重配应成功");
    assert!(
        service.pending_post_scan_rescans().is_empty(),
        "inactive 重配后等待重扫队列应为空"
    );

    service.shutdown();
}

#[test]
fn current_generation_rescans_run_after_scan_completes() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("current-generation");
    let root = temp.root();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let data = temp.data();
    let root_text = path_string(&root);

    let (entered_rx, release_tx) = install_blocking_enum();
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首次全量扫描应进入目录枚举钩子");

    let generation = service.generation();
    service.requeue_post_scan_rescan_for_test(generation, &root_text);
    assert_eq!(service.pending_post_scan_rescans(), vec![root_text.clone()]);

    release_tx.send(()).expect("释放枚举钩子");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "首次全量扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(10), || service.root_rescan_attempts()
            >= 1),
        "当前代次的排队根应在扫描结束后被重扫"
    );
    assert!(
        wait_until(Duration::from_secs(10), || search_has(
            &service,
            "alpha",
            "alpha.txt"
        )),
        "重扫后根目录中的文件应可搜到"
    );
    assert!(
        service.pending_post_scan_rescans().is_empty(),
        "处理完后队列应清空"
    );

    service.shutdown();
}

// ---------- 任务 3：补扫标志等扫描完成后再清除 ----------

#[test]
fn force_full_scan_flag_is_kept_until_scan_completes() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("flag-until-complete");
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

    // 扫描「启动了但还没完成」：补扫标志必须仍然保留（旧逻辑在启动成功后立刻清除）。
    assert!(service.status().scanning, "扫描应仍在进行");
    assert!(
        service.force_full_scan(),
        "扫描启动后、完成前不得清除补扫标志"
    );

    release_tx.send(()).expect("释放枚举钩子");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "首次全量扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(10), || !service.force_full_scan()),
        "扫描真正完成后才应清除补扫标志"
    );

    service.shutdown();
}

#[test]
fn rebuild_during_forced_scan_clears_flag_and_does_not_loop() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("rebuild-during-scan");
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
    assert!(service.force_full_scan(), "扫描进行中补扫标志应保留");

    // 扫描中重建：新扫描取代旧的强制扫描，旧扫描被取消且不写入完成时间。
    service.rebuild().expect("扫描中 rebuild 应成功");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "取代后的全量扫描应完成"
    );
    release_tx.send(()).expect("释放被取代的扫描");
    assert!(
        wait_until(Duration::from_secs(10), || !service.force_full_scan()),
        "扫描完成后应清除补扫标志"
    );
    assert!(service.status().active);
    assert!(
        wait_until(Duration::from_secs(10), || search_has(
            &service,
            "alpha",
            "alpha.txt"
        )),
        "重建后索引应可用"
    );

    // 标志清除后不应无限重复扫描。
    let scan_id = read_scan_id(&data).expect("扫描后应写入 scan_id");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        assert_eq!(
            read_scan_id(&data).as_deref(),
            Some(scan_id.as_str()),
            "补扫标志清除后不应再次启动全量扫描"
        );
        assert!(!service.status().scanning);
        thread::sleep(Duration::from_millis(100));
    }

    service.shutdown();
}

// ---------- 第五轮：补扫标志改为「扫描号令牌」 ----------

/// 阻塞每一次目录枚举：每次进入先发送 `entered`，再等待一次 `release` 放行。
/// 用于在新旧句柄切换后仍能固定住新扫描的顺序。
fn install_blocking_enum_every() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let hook: IndexTestHook = Arc::new(move || {
        let _ = entered_tx.send(());
        let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
        let _ = guard.recv_timeout(Duration::from_secs(10));
    });
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);
    (entered_rx, release_tx)
}

/// 第一次目录枚举阻塞等待放行；第二次目录枚举直接 panic，模拟「新扫描启动后在枚举阶段失败」。
fn install_block_then_fail_enum() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: IndexTestHook = Arc::new(move || match calls.fetch_add(1, Ordering::SeqCst) {
        0 => {
            let _ = entered_tx.send(());
            let guard = release_rx.lock().unwrap_or_else(|error| error.into_inner());
            let _ = guard.recv_timeout(Duration::from_secs(10));
        }
        1 => panic!("测试注入：新扫描在目录枚举时失败"),
        _ => {}
    });
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some(hook);
    (entered_rx, release_tx)
}

fn clear_enum_hook() {
    *ENUM_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

#[test]
fn same_second_rescan_completion_clears_flag() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("same-second");
    let root = temp.root();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let data = temp.data();

    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(10)),
        "首次全量扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(10), || !service.force_full_scan()),
        "首次扫描完成后应清除补扫标志"
    );

    // 连续触发重建扫描，直到观察到「新扫描与上一次扫描在同一秒内完成」（秒级时间戳相同）。
    // 旧实现按时间字符串是否变化来清标志，这种情形下标志会滞留；改成扫描号令牌后必须清除。
    // 这里不等维护线程（约 1 秒一轮）来清标志，而是用同一确认函数立即确认，保证两次完成落在同一秒内。
    let token = service.capture_handle_token().expect("应有当前句柄");
    let generation = service.generation();
    let mut observed_same_second = false;
    for _ in 0..10 {
        let before = service
            .status()
            .last_scan_iso
            .clone()
            .expect("上次扫描时间");
        let completed_before = service.completed_scan_id();
        service.rebuild().expect("rebuild");
        assert!(
            wait_until(Duration::from_secs(10), || {
                service.completed_scan_id() > completed_before && !service.status().scanning
            }),
            "重建后的全量扫描应成功完成"
        );
        let after = service
            .status()
            .last_scan_iso
            .clone()
            .expect("本次扫描时间");
        service.reconcile_full_scan_request_for_test(&token, generation);
        assert!(
            !service.force_full_scan(),
            "扫描成功完成后应清除补扫标志（上次 {before}，本次 {after}）"
        );
        if before == after {
            observed_same_second = true;
            break;
        }
    }
    assert!(
        observed_same_second,
        "应至少观察到一次同一秒内完成的重扫，以覆盖旧实现滞留标志的情形"
    );

    service.shutdown();
}

#[test]
fn rebuild_interleave_new_scan_failure_keeps_flag_until_next_success() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("rebuild-failure-keeps-flag");
    let root = temp.root();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let data = temp.data();

    let (entered_rx, release_tx) = install_block_then_fail_enum();
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首次全量扫描应进入目录枚举钩子");
    assert!(service.status().scanning, "旧扫描应仍在进行");

    // 旧扫描 S1 被 rebuild 取消（阻塞在钩子里），新扫描 S2 在目录枚举时失败。
    service.rebuild().expect("扫描中 rebuild 应成功");
    assert!(
        wait_until(Duration::from_secs(10), || !service.status().scanning),
        "失败的新扫描应结束"
    );
    assert_eq!(
        service.completed_scan_id(),
        0,
        "被取消 / 出错的扫描不应推进完成扫描号"
    );
    assert!(service.force_full_scan(), "新扫描失败后补扫标志必须保留");

    // 释放被取代的旧扫描（它已被停止，不会写入完成时间）。
    release_tx.send(()).expect("释放旧扫描");
    let token = service.capture_handle_token().expect("应有当前句柄");
    service.reconcile_full_scan_request_for_test(&token, service.generation());
    assert!(
        service.force_full_scan(),
        "没有成功完成的扫描时确认不得清除补扫标志"
    );

    // 没跑完后的重试有 10 秒退避：维护线程确认到「扫描已结束但没成功完成」之后，
    // 退避期内再来 ensure_ready 也不应重新开始扫描。钩子从第三次枚举起不再捣乱，
    // 重扫一旦发生就会成功，所以看完成号是否推进。
    std::thread::sleep(Duration::from_millis(2500));
    service.ensure_ready().expect("退避期内的 ensure_ready");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!service.status().scanning, "退避期内不应重新开始全量扫描");
    assert_eq!(
        service.completed_scan_id(),
        0,
        "扫描没跑完后的重试应先退避 10 秒，不应立刻重新扫描"
    );
    assert!(service.force_full_scan(), "退避期内补扫标志必须保留");

    // 用户再次点「重建索引」不受退避影响；下一次成功扫描完成后才清标志。
    clear_enum_hook();
    service.rebuild().expect("再次 rebuild");
    assert!(
        wait_until(Duration::from_secs(10), || {
            service.completed_scan_id() > 0 && !service.status().scanning
        }),
        "下一次全量扫描应成功完成"
    );
    assert!(
        wait_until(Duration::from_secs(10), || !service.force_full_scan()),
        "下一次成功完成后才清除补扫标志"
    );

    service.shutdown();
}

#[test]
fn stale_handle_and_generation_do_not_clear_current_flag() {
    let _lock = lock_tests();
    let _guard = HookGuard::clear();
    let temp = TempDir::new("stale-reconcile");
    let root = temp.root();
    fs::write(root.join("alpha.txt"), "x").expect("写入测试文件");
    let data = temp.data();

    let (entered_rx, release_tx) = install_blocking_enum_every();
    let service = IndexService::new(&builtin(&root), &data);
    service.start().expect("start");
    service.activate().expect("activate");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("首次全量扫描应进入目录枚举钩子");

    let stale_handle = service.capture_handle_token().expect("应有旧句柄");
    let stale_generation = service.generation();

    // 重配：换新句柄与新代次；新扫描进入钩子并被阻塞。
    let mut changed = builtin(&root);
    changed.exclude_names.push("node_modules".to_string());
    service.reconfigure(&changed).expect("reconfigure");
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("重配后的全量扫描应进入目录枚举钩子");
    let current_generation = service.generation();
    assert_ne!(current_generation, stale_generation, "重配应推进代次");
    let current_handle = service.capture_handle_token().expect("应有新句柄");
    assert!(service.force_full_scan(), "重配后应有待完成补扫标志");
    assert!(service.status().scanning, "新扫描应仍在进行");

    // 旧维护轮次：旧句柄 + 旧代次 / 旧句柄 + 当前代次 / 当前句柄 + 旧代次，都不得清除标志。
    service.reconcile_full_scan_request_for_test(&stale_handle, stale_generation);
    service.reconcile_full_scan_request_for_test(&stale_handle, current_generation);
    service.reconcile_full_scan_request_for_test(&current_handle, stale_generation);
    assert!(
        service.force_full_scan(),
        "旧句柄 / 旧代次的确认不得清除当前补扫标志"
    );

    // 放行旧扫描与新扫描（钩子已清掉，后续扫描不再阻塞）。
    clear_enum_hook();
    release_tx.send(()).expect("释放旧扫描");
    release_tx.send(()).expect("释放新扫描");
    assert!(
        wait_until(Duration::from_secs(10), || {
            service.completed_scan_id() > 0 && !service.status().scanning
        }),
        "重配后的全量扫描应完成"
    );
    assert!(
        wait_until(Duration::from_secs(10), || !service.force_full_scan()),
        "新句柄的扫描完成后才清除补扫标志"
    );

    service.shutdown();
}
