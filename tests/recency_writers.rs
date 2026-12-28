//! 最近使用双写者回归测试：面板/跟踪器与 CLI 磁盘写入合并、并发无丢失。

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard};
use std::thread;

use serde_json::json;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    LOCKFILE_EXCLUSIVE_LOCK, LockFileEx, OPEN_ALWAYS, UnlockFileEx,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::core::PCWSTR;

use oml::config::{self, RecencyEntry, load_state, state_path};
use oml::recency::{flush_now, flush_now_with, record_use, set_enabled, tracker};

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
    record_use("chrome.exe").expect("记录失败");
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
    record_use("panel.exe").expect("记录失败");
    flush_now().expect("首次 flush 失败");

    // 模拟 CLI 进程在两次 flush 之间直接写盘：新增键并提高已有键计数。
    config::record_app_use("cli.exe").expect("CLI 记录失败");
    config::record_app_use("cli.exe").expect("CLI 记录失败");
    config::record_app_use("chrome.exe").expect("CLI 记录失败");
    config::record_app_use("chrome.exe").expect("CLI 记录失败");

    // 跟踪器再产生一条脏记录并写回，应合并而非覆盖 CLI 数据。
    record_use("panel.exe").expect("记录失败");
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
            record_use("mem.exe").expect("记录失败");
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

/// 在后台线程持有 `state.json.lock` 的独占锁，返回释放信号与线程句柄。
fn hold_state_lock() -> (Sender<()>, thread::JoinHandle<()>) {
    let lock_path = state_path()
        .parent()
        .expect("state.json 应有父目录")
        .join("state.json.lock");
    let (locked_tx, locked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx): (Sender<()>, Receiver<()>) = mpsc::channel();
    let handle = thread::spawn(move || {
        let wide: Vec<u16> = lock_path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: wide 以 NUL 结尾且在本线程存活；句柄由本线程关闭。
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .expect("打开 state.json.lock 失败");
        let mut overlapped = OVERLAPPED::default();
        // SAFETY: handle 有效，overlapped 在持锁期间地址稳定。
        unsafe { LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK, None, 1, 0, &mut overlapped) }
            .expect("持有 state.json.lock 失败");
        let _ = locked_tx.send(());
        let _ = release_rx.recv();
        // SAFETY: 解锁并关闭本线程创建的句柄。
        unsafe {
            let _ = UnlockFileEx(handle, None, 1, 0, &mut overlapped);
            let _ = CloseHandle(handle);
        }
    });
    locked_rx.recv().expect("等待持锁线程就绪失败");
    (release_tx, handle)
}

fn write_initial_count(count: u32) {
    let initial = json!({
        "recency": {
            "chrome.exe": {"count": count, "last": 10}
        }
    });
    fs::write(
        state_path(),
        serde_json::to_vec(&initial).expect("序列化失败"),
    )
    .expect("写入初始 state 失败");
}

#[test]
fn same_key_cli_then_tracker_conserves_count() {
    let _data = TempDataDir::new("order-cli-first");
    let _cleanup = DisableOnDrop;
    write_initial_count(10);
    set_enabled(false).expect("停用失败");
    set_enabled(true).expect("启用失败");

    for _ in 0..4 {
        config::record_app_use("chrome.exe").expect("CLI 记录失败");
    }
    for _ in 0..3 {
        record_use("chrome.exe").expect("跟踪器记录失败");
    }
    flush_now().expect("flush 失败");

    let state = load_state();
    assert_eq!(
        state.recency.get("chrome.exe").map(|entry| entry.count),
        Some(17),
        "初值 10 + CLI 4 + 跟踪器 3 应守恒：{:?}",
        state.recency
    );
}

#[test]
fn same_key_tracker_then_cli_conserves_count() {
    let _data = TempDataDir::new("order-tracker-first");
    let _cleanup = DisableOnDrop;
    write_initial_count(10);
    set_enabled(false).expect("停用失败");
    set_enabled(true).expect("启用失败");

    for _ in 0..3 {
        record_use("chrome.exe").expect("跟踪器记录失败");
    }
    for _ in 0..4 {
        config::record_app_use("chrome.exe").expect("CLI 记录失败");
    }
    flush_now().expect("flush 失败");

    let state = load_state();
    assert_eq!(
        state.recency.get("chrome.exe").map(|entry| entry.count),
        Some(17),
        "初值 10 + 跟踪器 3 + CLI 4 应守恒：{:?}",
        state.recency
    );
}

#[test]
fn lock_timeout_returns_error_keeps_dirty_and_retries() {
    let _data = TempDataDir::new("lock-timeout");
    let _cleanup = DisableOnDrop;
    set_enabled(false).expect("停用失败");
    set_enabled(true).expect("启用失败");

    let (release, holder) = hold_state_lock();
    let err = record_use("locked.exe").expect_err("持锁期间记录应返回锁超时");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
    assert!(
        tracker()
            .expect("跟踪器应存在")
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_dirty(),
        "锁超时失败后 dirty 应保持为真"
    );

    release.send(()).expect("释放持锁线程失败");
    holder.join().expect("持锁线程 panic");
    flush_now().expect("释放锁后重试应成功");

    let state = load_state();
    assert_eq!(
        state.recency.get("locked.exe").map(|entry| entry.count),
        Some(1),
        "超时未写盘的记录应在重试后落盘：{:?}",
        state.recency
    );
}

#[test]
fn save_failure_restores_dirty_preserves_new_records_and_retries() {
    let _data = TempDataDir::new("save-failure");
    let _cleanup = DisableOnDrop;
    write_initial_count(10);
    set_enabled(false).expect("停用失败");
    set_enabled(true).expect("启用失败");

    // 第一次记录立即触发节流写回：磁盘 10 + 1 = 11。
    record_use("chrome.exe").expect("首次记录失败");
    // 第二次记录进入待写回增量（节流窗口内不立即写盘）。
    record_use("chrome.exe").expect("第二次记录失败");

    let err = flush_now_with(|pending| {
        assert_eq!(
            pending.get("chrome.exe").map(|entry| entry.count),
            Some(1),
            "失败尝试应只包含本次待写回增量"
        );
        // 模拟保存进行期间又有新记录产生：失败回退不得覆盖它。
        record_use("chrome.exe").expect("保存期间记录失败");
        Err(std::io::Error::other("注入保存失败"))
    })
    .expect_err("注入保存失败应返回错误");
    assert!(err.to_string().contains("注入保存失败"), "{err}");
    assert!(
        tracker()
            .expect("跟踪器应存在")
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_dirty(),
        "保存失败后 dirty 应保持为真"
    );

    flush_now().expect("下一次 flush 重试应成功");
    let state = load_state();
    assert_eq!(
        state.recency.get("chrome.exe").map(|entry| entry.count),
        Some(13),
        "磁盘 11 + 失败批次 1 + 期间新记录 1 应守恒：{:?}",
        state.recency
    );
}
