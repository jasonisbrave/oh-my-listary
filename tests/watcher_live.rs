//! 真监听测试：只监听测试自建临时目录，验证停止路径与冒烟场景。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oml::watcher::{DirectoryWatcher, PathPredicate};

const WAIT: Duration = Duration::from_secs(3);

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> TempDir {
        let index = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-watcher-{}-{}",
            std::process::id(),
            index
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录");
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[derive(Clone)]
struct Recorder {
    changes: Arc<Mutex<Vec<String>>>,
    errors: Arc<Mutex<Vec<String>>>,
    overflows: Arc<AtomicUsize>,
}

impl Recorder {
    fn new() -> Recorder {
        Recorder {
            changes: Arc::new(Mutex::new(Vec::new())),
            errors: Arc::new(Mutex::new(Vec::new())),
            overflows: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn changes(&self) -> Vec<String> {
        self.changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn errors(&self) -> Vec<String> {
        self.errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

fn recorder_watcher(root: &Path, excluded: Option<PathPredicate>) -> (DirectoryWatcher, Recorder) {
    let recorder = Recorder::new();
    let watcher = DirectoryWatcher::new(
        &path_str(root),
        Arc::new({
            let rec = recorder.clone();
            move |relative: &str| {
                rec.changes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(relative.to_string());
            }
        }),
        excluded,
        Some(Arc::new({
            let rec = recorder.clone();
            move |_root: &str| {
                rec.overflows.fetch_add(1, Ordering::SeqCst);
            }
        })),
        Some(Arc::new({
            let rec = recorder.clone();
            move |message: &str| {
                rec.errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(message.to_string());
            }
        })),
        4096,
    )
    .expect("创建临时目录监听器");
    (watcher, recorder)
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

#[test]
fn live_one_mib_buffer_reports_single_change_within_one_second() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();
    let recorder = Recorder::new();
    let watcher = DirectoryWatcher::new(
        &path_str(&root),
        Arc::new({
            let rec = recorder.clone();
            move |relative: &str| {
                rec.changes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(relative.to_string());
            }
        }),
        None,
        Some(Arc::new({
            let rec = recorder.clone();
            move |_root: &str| {
                rec.overflows.fetch_add(1, Ordering::SeqCst);
            }
        })),
        None,
        1024 * 1024,
    )
    .expect("创建 1 MiB 缓冲区监听");

    watcher.start().expect("启动监听");
    assert!(watcher.is_alive());
    std::thread::sleep(Duration::from_millis(100));

    let started = Instant::now();
    std::fs::write(root.join("single-change.txt"), b"x").unwrap();
    let got = wait_until(Duration::from_secs(1), || {
        recorder
            .changes()
            .iter()
            .any(|path| path.eq_ignore_ascii_case("single-change.txt"))
    });
    let elapsed = started.elapsed();
    let changes = recorder.changes();
    assert!(
        got,
        "1 MiB 缓冲区下单次变更未在 1 秒内到达（实际 {elapsed:?}），changes={changes:?}"
    );
    watcher.stop(Duration::from_secs(3));
    assert!(!watcher.is_alive());
}

#[test]
fn live_create_file_reports_relative_path() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(root.join("src").join("sub")).unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    assert!(watcher.is_alive());
    std::thread::sleep(Duration::from_millis(100));

    std::fs::write(root.join("src").join("sub").join("fresh.txt"), b"x").unwrap();
    let got = wait_until(WAIT, || {
        rec.changes()
            .iter()
            .any(|path| path.eq_ignore_ascii_case("src\\sub\\fresh.txt"))
    });
    let changes = rec.changes();
    assert!(got, "未在 3 秒内收到新建文件相对路径，changes={changes:?}");
    watcher.stop(Duration::from_secs(3));
    assert!(!watcher.is_alive());
}

#[test]
fn live_rename_dir_reports_changes() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(root.join("src").join("oldname")).unwrap();
    std::fs::write(root.join("src").join("oldname").join("target.txt"), b"x").unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    std::fs::rename(
        root.join("src").join("oldname"),
        root.join("src").join("newname_5c9b"),
    )
    .expect("重命名测试目录");
    let got = wait_until(WAIT, || {
        let changes = rec.changes();
        let lower: Vec<String> = changes.iter().map(|p| p.to_lowercase()).collect();
        lower.iter().any(|p| p.contains("oldname"))
            && lower.iter().any(|p| p.contains("newname_5c9b"))
    });
    let changes = rec.changes();
    assert!(got, "未在 3 秒内收到重命名目录变化，changes={changes:?}");
    watcher.stop(Duration::from_secs(3));
    assert!(!watcher.is_alive());
}

#[test]
fn live_delete_file_reported() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("gone.txt"), b"x").unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    std::fs::remove_file(root.join("gone.txt")).expect("删除测试文件");
    let got = wait_until(WAIT, || {
        rec.changes()
            .iter()
            .any(|path| path.eq_ignore_ascii_case("gone.txt"))
    });
    let changes = rec.changes();
    assert!(got, "未在 3 秒内收到删除文件变化，changes={changes:?}");
    watcher.stop(Duration::from_secs(3));
    assert!(!watcher.is_alive());
}

#[test]
fn live_excluded_subdir_changes_not_reported() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(root.join("excluded")).unwrap();

    let excluded: PathPredicate = Arc::new(|path: &str| path.to_lowercase().contains("\\excluded"));
    let (watcher, rec) = recorder_watcher(&root, Some(excluded));
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    std::fs::write(root.join("excluded").join("inside.txt"), b"x").unwrap();
    std::fs::write(root.join("control.txt"), b"x").unwrap();
    let got_control = wait_until(WAIT, || {
        rec.changes()
            .iter()
            .any(|path| path.eq_ignore_ascii_case("control.txt"))
    });
    assert!(
        got_control,
        "对照文件变化未收到，changes={:?}",
        rec.changes()
    );
    std::thread::sleep(Duration::from_millis(200));
    let changes = rec.changes();
    assert!(
        !changes
            .iter()
            .any(|path| path.to_lowercase().contains("excluded")),
        "排除目录内的变化不应上报：{changes:?}"
    );
    watcher.stop(Duration::from_secs(3));
}

#[test]
fn live_root_renamed_triggers_error() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(150));

    std::fs::rename(&root, temp.path.join("renamed-root")).expect("重命名根目录");
    let got_error = wait_until(WAIT, || !rec.errors().is_empty());
    let errors = rec.errors();
    assert!(got_error, "根目录改名后未在 3 秒内触发 on_error");
    assert!(errors.iter().all(|message| !message.is_empty()));
    assert!(
        wait_until(WAIT, || !watcher.is_alive()),
        "根目录改名后监听线程应退出"
    );
    watcher.stop(Duration::from_secs(3));
}

#[test]
fn live_root_deleted_triggers_error() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(150));

    std::fs::remove_dir(&root).expect("删除根目录");
    let got_error = wait_until(WAIT, || !rec.errors().is_empty());
    let errors = rec.errors();
    assert!(got_error, "根目录删除后未在 3 秒内触发 on_error");
    assert!(errors.iter().all(|message| !message.is_empty()));
    assert!(
        wait_until(WAIT, || !watcher.is_alive()),
        "根目录删除后监听线程应退出"
    );
    watcher.stop(Duration::from_secs(3));
}

#[test]
fn live_idle_stop_returns_promptly() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, _rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(150));

    let started = Instant::now();
    watcher.stop(Duration::from_secs(3));
    let elapsed = started.elapsed();
    assert!(!watcher.is_alive());
    assert!(
        elapsed < Duration::from_secs(1),
        "空闲停止过慢：{elapsed:?}"
    );
}

#[test]
fn live_stop_with_pending_read_releases_directory() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, _rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(200));

    let started = Instant::now();
    watcher.stop(Duration::from_secs(2));
    let elapsed = started.elapsed();
    assert!(!watcher.is_alive());
    assert!(
        elapsed < Duration::from_secs(2),
        "挂起读停止过慢：{elapsed:?}"
    );
    drop(watcher);

    std::fs::remove_dir_all(&temp.path).expect("停止后应能删除临时目录（句柄已释放）");
    assert!(!temp.path.exists());
}

#[test]
fn live_drop_without_stop_is_clean() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();
    {
        let (watcher, _rec) = recorder_watcher(&root, None);
        watcher.start().expect("启动监听");
        std::thread::sleep(Duration::from_millis(150));
    }
    std::fs::remove_dir_all(&temp.path).expect("Drop 后应能删除临时目录");
    assert!(!temp.path.exists());
}

#[test]
fn live_on_change_panic_is_isolated() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let watcher = DirectoryWatcher::new(
        &path_str(&root),
        Arc::new({
            let calls = Arc::clone(&calls);
            let seen = Arc::clone(&seen);
            move |relative: &str| {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    panic!("回调故意 panic");
                }
                seen.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(relative.to_string());
            }
        }),
        None,
        None,
        Some(Arc::new(|_: &str| {})),
        4096,
    )
    .expect("创建目录监听器");
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    std::fs::write(root.join("first.txt"), b"x").unwrap();
    assert!(wait_until(WAIT, || calls.load(Ordering::SeqCst) >= 1));
    std::fs::write(root.join("second.txt"), b"x").unwrap();
    let got_second = wait_until(WAIT, || {
        seen.lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|path| {
                path.eq_ignore_ascii_case("second.txt") && calls.load(Ordering::SeqCst) >= 2
            })
    });
    assert!(got_second, "回调 panic 后监听线程应继续工作");
    assert!(watcher.is_alive());
    watcher.stop(Duration::from_secs(3));
}

#[test]
fn py_stop_waits_for_pending_overlapped_read_before_closing_handles() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, _rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    // 无文件变化，读请求保持挂起。
    std::thread::sleep(Duration::from_millis(200));

    let started = Instant::now();
    watcher.stop(Duration::from_secs(2));
    let elapsed = started.elapsed();
    assert!(!watcher.is_alive());
    assert!(
        elapsed < Duration::from_millis(1500),
        "停止耗时 {elapsed:?}"
    );
    drop(watcher);

    std::fs::remove_dir_all(&temp.path).expect("句柄应已在停止时关闭");
    assert!(!temp.path.exists());
}

/// 公开 API 冻结，无法注入假 kernel32；改用真实目录验证零超时停止不阻塞调用方，
/// 后台收尾仍能关闭资源且不泄漏。
#[test]
fn py_stop_timeout_leaks_handles_overlapped_and_buffer() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, _rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(200));

    let started = Instant::now();
    watcher.stop(Duration::from_millis(1));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "超时停止不应阻塞：{elapsed:?}"
    );
    assert!(
        wait_until(WAIT, || !watcher.is_alive()),
        "后台监听线程应完成收尾"
    );
    drop(watcher);

    std::fs::remove_dir_all(&temp.path).expect("后台收尾后应能删除临时目录");
    assert!(!temp.path.exists());
}

/// 对应「已观察到完成读后不再等待 2 秒」：收到一次完成通知后停止，应迅速返回。
#[test]
fn py_no_final_wait_after_overlapped_result_cleared_pending() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    std::fs::write(root.join("done.txt"), b"x").unwrap();
    assert!(
        wait_until(WAIT, || {
            rec.changes()
                .iter()
                .any(|path| path.eq_ignore_ascii_case("done.txt"))
        }),
        "未收到完成通知"
    );
    let started = Instant::now();
    watcher.stop(Duration::from_secs(2));
    let elapsed = started.elapsed();
    assert!(!watcher.is_alive());
    assert!(
        elapsed < Duration::from_millis(1500),
        "完成读后停止不应再等 2 秒：{elapsed:?}"
    );
}
