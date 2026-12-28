//! 目录重扫限频测试：真实 `DirectoryWatcher`、真实 `FileIndex` 与临时根目录。
//!
//! 维护线程每 1 秒轮询一次，且 `last_rescan_success` 记录在重扫完成时，
//! 因此注入间隔必须明显大于 1 秒才能在下一轮观察「延后」路径（否则下一轮
//! 轮询时已经到期）。这里统一注入 1.5 秒；默认值 5 秒由常量断言覆盖。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::index_service::{IndexService, MIN_RESCAN_INTERVAL};

/// 维护线程轮询周期为 1 秒，测试间隔取 1.5 秒以稳定观察到限频与到期补扫。
const TEST_INTERVAL: Duration = Duration::from_millis(1500);
/// 创建后观察「仍搜不到」的时长。
const ABSENT_WINDOW: Duration = Duration::from_millis(600);
/// 「写入后等待可搜到」的预算；通过即提前返回，不影响总时长。
const INDEX_WAIT: Duration = Duration::from_secs(5);

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-throttle-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }

    fn root(&self) -> PathBuf {
        let root = self.path.join("root");
        fs::create_dir_all(&root).expect("创建索引根目录");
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

fn builtin(root: &Path) -> BuiltinConfig {
    BuiltinConfig {
        roots: vec![root.to_string_lossy().into_owned()],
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
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_scanned(service: &IndexService, timeout: Duration) -> bool {
    wait_until(timeout, || {
        let status = service.status();
        !status.scanning && status.last_scan_iso.is_some()
    })
}

fn contains_name(service: &IndexService, name: &str) -> bool {
    service
        .search(&[name.to_string()], 10)
        .into_iter()
        .any(|hit| hit.name == name)
}

fn started_service(temp: &TempDir, root: &Path) -> Arc<IndexService> {
    let service = Arc::new(IndexService::new(&builtin(root), &temp.data()));
    service
        .set_min_rescan_interval(TEST_INTERVAL)
        .expect("start 之前应可注入重扫间隔");
    service.start().expect("start");
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(3)),
        "初始扫描未完成"
    );
    service
}

#[test]
fn throttle_first_change_rescans_immediately() {
    assert_eq!(MIN_RESCAN_INTERVAL, Duration::from_secs(5));
    let temp = TempDir::new("first");
    let root = temp.root();
    let service = Arc::new(IndexService::new(&builtin(&root), &temp.data()));
    assert!(service.set_min_rescan_interval(TEST_INTERVAL).is_ok());
    service.start().expect("start");
    assert!(
        service.set_min_rescan_interval(TEST_INTERVAL).is_err(),
        "start 之后注入应返回 Err"
    );
    service.activate().expect("activate");
    assert!(
        wait_scanned(&service, Duration::from_secs(3)),
        "初始扫描未完成"
    );

    fs::write(root.join("first-change.txt"), "x").expect("写文件");
    assert!(
        wait_until(INDEX_WAIT, || {
            contains_name(&service, "first-change.txt")
        }),
        "目录第一次变更应立即重扫并可搜到"
    );
    service.shutdown();
}

#[test]
fn throttle_defers_second_change_until_interval_expires() {
    let temp = TempDir::new("defer");
    let root = temp.root();
    let dir = root.join("hot");
    fs::create_dir_all(&dir).expect("创建子目录");
    let service = started_service(&temp, &root);

    // 文件名含 ~ 视为可能的 8.3 短名，走父目录重扫回退路径（受限频约束）。
    fs::write(dir.join("hot~first.txt"), "x").expect("写第一个文件");
    assert!(
        wait_until(INDEX_WAIT, || { contains_name(&service, "hot~first.txt") }),
        "第一次变更应立即进入索引"
    );
    assert!(
        wait_until(INDEX_WAIT, || service.rescan_count_for_test() >= 1),
        "第一次变更应完成一次重扫"
    );
    let after_first = service.rescan_count_for_test();

    // 紧接着在同一目录再建一个文件；期间不再产生其他变更通知。
    fs::write(dir.join("hot~second.txt"), "x").expect("写第二个文件");
    let observed = Instant::now();
    while observed.elapsed() < ABSENT_WINDOW {
        assert_eq!(
            service.rescan_count_for_test(),
            after_first,
            "间隔未到期时被延后的重扫不应执行"
        );
        assert!(
            !contains_name(&service, "hot~second.txt"),
            "间隔未到期时第二次变更不应被重扫进索引"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        wait_until(INDEX_WAIT, || { contains_name(&service, "hot~second.txt") }),
        "延后项到期后应自动补扫并可搜到"
    );
    assert_eq!(
        service.rescan_count_for_test(),
        after_first + 1,
        "被延后的那次重扫在间隔到期后恰好执行一次"
    );
    assert_eq!(service.status().errors, 0);
    service.shutdown();
}

#[test]
fn throttle_change_after_interval_rescans_immediately_again() {
    let temp = TempDir::new("after");
    let root = temp.root();
    let dir = root.join("hot");
    fs::create_dir_all(&dir).expect("创建子目录");
    let service = started_service(&temp, &root);

    fs::write(dir.join("after-seed.txt"), "x").expect("写种子文件");
    assert!(
        wait_until(INDEX_WAIT, || { contains_name(&service, "after-seed.txt") }),
        "第一次变更应立即进入索引"
    );
    // 等待限频间隔过去后再改同一目录。
    std::thread::sleep(TEST_INTERVAL + Duration::from_millis(100));
    fs::write(dir.join("after-next.txt"), "x").expect("写新文件");
    assert!(
        wait_until(INDEX_WAIT, || { contains_name(&service, "after-next.txt") }),
        "间隔到期后同一目录的变更应立即重扫"
    );
    service.shutdown();
}

#[test]
fn throttle_is_per_directory() {
    let temp = TempDir::new("per-dir");
    let root = temp.root();
    let dir_a = root.join("dir-a");
    let dir_b = root.join("dir-b");
    fs::create_dir_all(&dir_a).expect("创建 dir-a");
    fs::create_dir_all(&dir_b).expect("创建 dir-b");
    let service = started_service(&temp, &root);

    fs::write(dir_a.join("alpha-only.txt"), "x").expect("写 a 文件");
    assert!(
        wait_until(INDEX_WAIT, || { contains_name(&service, "alpha-only.txt") }),
        "dir-a 第一次变更应立即进入索引"
    );

    // dir-a 刚重扫过处于限频窗口内，但 dir-b 尚未重扫过，应不受影响。
    fs::write(dir_b.join("beta-only.txt"), "x").expect("写 b 文件");
    assert!(
        wait_until(INDEX_WAIT, || { contains_name(&service, "beta-only.txt") }),
        "dir-b 的第一次变更不应被 dir-a 的限频拖累"
    );
    service.shutdown();
}
