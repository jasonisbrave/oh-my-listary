//! Everything 超时回退自建索引期间服务被停用的回归测试。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use oml::config::BuiltinConfig;
use oml::filesearch::timeout_fallback_for_test;
use oml::index_service::IndexService;

static TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-filesearch-{}-{}-{}",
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

fn builtin(root: &std::path::Path) -> BuiltinConfig {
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
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn timeout_fallback_does_not_publish_builtin_results_after_deactivate() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let temp = TempDir::new("fallback-deactivate");
    let root = temp.path.join("root");
    fs::create_dir_all(&root).expect("创建根目录");
    fs::write(root.join("needle.txt"), "x").expect("写入测试文件");
    let data = temp.path.join("data");

    let service = Arc::new(IndexService::new(&builtin(&root), &data));
    service.activate().expect("启用应成功");
    assert!(
        wait_until(Duration::from_secs(15), || {
            let status = service.status();
            !status.scanning && status.last_scan_iso.is_some()
        }),
        "初始扫描应完成"
    );

    // 搜索返回后、回退发布前触发停用：模拟 Everything 超时回退搜索期间服务被停用。
    let fired = Arc::new(AtomicBool::new(false));
    let weak = Arc::downgrade(&service);
    let fired_hook = Arc::clone(&fired);
    service.set_search_after_test_hook(Some(Arc::new(move || {
        if !fired_hook.swap(true, Ordering::SeqCst)
            && let Some(service) = weak.upgrade()
        {
            service.deactivate();
        }
    })));

    let terms = vec!["needle".to_string()];
    let result = timeout_fallback_for_test(11, "needle", &terms, 8, Some(&service));
    assert!(fired.load(Ordering::SeqCst), "搜索返回后的停用接缝应被触发");
    assert!(!service.status().active, "服务应已停用");
    assert!(
        result.is_none(),
        "搜索期间服务失活时不得发布带 Builtin 标记的结果，应走超时不可用路径"
    );
    service.shutdown();
}
