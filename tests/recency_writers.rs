//! 最近使用双写者回归测试：面板/跟踪器与 CLI 磁盘写入合并、并发无丢失。

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;

use serde_json::json;

use oml::config::{self, RecencyEntry, load_state, state_path};
use oml::recency::{flush_now, record_use, set_enabled};

static ENV_LOCK: Mutex<()> = Mutex::new(());
static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDataDir {
    _guard: MutexGuard<'static, ()>,
    old: Option<OsString>,
    root: PathBuf,
}

impl TempDataDir {
    fn new(name: &str) -> Self {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = env::temp_dir().join(format!(
            "oml-recency-writers-{}-{}-{name}",
            std::process::id(),
            DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建临时目录失败");
        let old = env::var_os("OML_DATA_DIR");
        // SAFETY: 本文件测试由 ENV_LOCK 串行执行，Drop 时恢复。
        unsafe { env::set_var("OML_DATA_DIR", &root) };
        Self {
            _guard: guard,
            old,
            root,
        }
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        // SAFETY: 同 TempDataDir::new。
        unsafe {
            match &self.old {
                Some(value) => env::set_var("OML_DATA_DIR", value),
                None => env::remove_var("OML_DATA_DIR"),
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct DisableOnDrop;

impl Drop for DisableOnDrop {
    fn drop(&mut self) {
        let _ = set_enabled(false);
    }
}

#[test]
fn panel_record_while_tracker_runs_is_persisted_by_flush() {
    let _data = TempDataDir::new("panel");
    let _cleanup = DisableOnDrop;
    set_enabled(false).expect("停用失败");
    set_enabled(true).expect("启用失败");

    // 面板记录路径：跟踪器运行时只更新内存表，不直接写盘。
    record_use("chrome.exe");
    flush_now().expect("flush 失败");

    let state = load_state();
    let entry = state.recency.get("chrome.exe").copied();
    assert_eq!(
        entry.map(|e| e.count),
        Some(1),
        "面板记录未写入磁盘：{:?}",
        state.recency
    );
    assert!(entry.is_some_and(|e| e.last > 0));
}

#[test]
fn flush_merges_cli_disk_writes_instead_of_overwriting() {
    let _data = TempDataDir::new("merge");
    let _cleanup = DisableOnDrop;
    // 预置未知顶层键，确认写回时保留。
    let initial = json!({
        "recency": {
            "chrome.exe": {"count": 1, "last": 10}
        },
        "unknown_top": {"keep": true}
    });
    fs::write(
        state_path(),
        serde_json::to_vec(&initial).expect("序列化失败"),
    )
    .expect("写入初始 state 失败");

    set_enabled(false).expect("停用失败");
    set_enabled(true).expect("启用失败");

    // 第一次面板记录触发节流写回。
    record_use("panel.exe");
    flush_now().expect("首次 flush 失败");

    // 模拟 CLI 进程在两次 flush 之间直接写盘：新增键并提高已有键计数。
    config::record_app_use("cli.exe").expect("CLI 记录失败");
    config::record_app_use("cli.exe").expect("CLI 记录失败");
    config::record_app_use("chrome.exe").expect("CLI 记录失败");
    config::record_app_use("chrome.exe").expect("CLI 记录失败");

    // 跟踪器再产生一条脏记录并写回，应合并而非覆盖 CLI 数据。
    record_use("panel.exe");
    flush_now().expect("第二次 flush 失败");

    let state = load_state();
    assert_eq!(state.recency.get("panel.exe").map(|e| e.count), Some(2));
    assert_eq!(state.recency.get("cli.exe").map(|e| e.count), Some(2));
    assert_eq!(state.recency.get("chrome.exe").map(|e| e.count), Some(3));

    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state_path()).expect("读取失败"))
            .expect("解析失败");
    assert_eq!(raw["unknown_top"], json!({"keep": true}));
}

#[test]
fn concurrent_disk_rmw_and_flush_200_rounds_do_not_lose_or_deadlock() {
    let _data = TempDataDir::new("concurrent");
    let _cleanup = DisableOnDrop;
    set_enabled(false).expect("停用失败");
    set_enabled(true).expect("启用失败");

    let disk = thread::spawn(|| {
        for _ in 0..200 {
            config::record_app_use("disk.exe").expect("磁盘记录失败");
        }
    });
    let memory = thread::spawn(|| {
        for _ in 0..200 {
            record_use("mem.exe");
            flush_now().expect("flush 失败");
        }
    });
    disk.join().expect("磁盘线程 panic");
    memory.join().expect("内存线程 panic");
    flush_now().expect("最终 flush 失败");

    let state = load_state();
    assert_eq!(
        state.recency.get("disk.exe").map(|e| e.count),
        Some(200),
        "磁盘侧记录丢失：{:?}",
        state.recency
    );
    assert_eq!(
        state.recency.get("mem.exe").map(|e| e.count),
        Some(200),
        "跟踪器侧记录丢失：{:?}",
        state.recency
    );
    // 保持 RecencyEntry 导入用于类型说明。
    let _: Option<&RecencyEntry> = state.recency.get("disk.exe");
}
