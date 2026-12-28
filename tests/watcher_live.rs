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

// ---------------------------------------------------------------------------
// 双缓冲改造新增：改名事件、无丢失无重复、批量溢出降级入口、双挂起停止
// ---------------------------------------------------------------------------

#[test]
fn live_rename_file_reports_old_and_new_names() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src").join("old-name.txt"), b"x").unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    std::fs::rename(
        root.join("src").join("old-name.txt"),
        root.join("src").join("new-name.txt"),
    )
    .expect("重命名测试文件");
    let got = wait_until(WAIT, || {
        let changes = rec.changes();
        let lower: Vec<String> = changes.iter().map(|p| p.to_lowercase()).collect();
        lower.iter().any(|p| p == r"src\old-name.txt")
            && lower.iter().any(|p| p == r"src\new-name.txt")
    });
    let changes = rec.changes();
    assert!(got, "未收到改名旧名与新名，changes={changes:?}");
    watcher.stop(Duration::from_secs(3));
    assert!(!watcher.is_alive());
}

#[test]
fn live_double_buffer_no_loss_or_duplicate_with_slow_callback() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let recorder = Recorder::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let watcher = DirectoryWatcher::new(
        &path_str(&root),
        Arc::new({
            let rec = recorder.clone();
            let calls = Arc::clone(&calls);
            move |relative: &str| {
                // 首次回调故意阻塞，制造“处理缓冲区期间”的时间窗口。
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(150));
                }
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
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    const FILES: usize = 12;
    std::fs::write(root.join("burst-00.txt"), b"x").unwrap();
    // 等首次回调进入阻塞，再在其阻塞窗口内制造剩余变化。
    assert!(wait_until(WAIT, || calls.load(Ordering::SeqCst) >= 1));
    std::thread::sleep(Duration::from_millis(30));
    for index in 1..FILES {
        std::fs::write(root.join(format!("burst-{index:02}.txt")), b"x").unwrap();
    }
    let got_all = wait_until(WAIT, || {
        let changes = recorder.changes();
        (0..FILES).all(|index| {
            changes
                .iter()
                .any(|path| path.eq_ignore_ascii_case(&format!("burst-{index:02}.txt")))
        })
    });
    let changes = recorder.changes();
    assert!(got_all, "慢回调期间事件丢失，changes={changes:?}");
    assert_eq!(recorder.overflows.load(Ordering::SeqCst), 0, "不应溢出");
    assert!(
        recorder.errors().is_empty(),
        "不应上报错误：{:?}",
        recorder.errors()
    );
    for index in 0..FILES {
        let name = format!("burst-{index:02}.txt");
        let count = changes
            .iter()
            .filter(|path| path.eq_ignore_ascii_case(&name))
            .count();
        assert_eq!(count, 1, "{name} 应恰好出现一次，changes={changes:?}");
    }
    watcher.stop(Duration::from_secs(3));
    assert!(!watcher.is_alive());
}

#[test]
fn live_burst_2000_files_overflows_and_reports_root_then_recovers() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let recorder = Recorder::new();
    let overflow_roots: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let watcher = DirectoryWatcher::new(
        &path_str(&root),
        Arc::new({
            let rec = recorder.clone();
            let calls = Arc::clone(&calls);
            move |relative: &str| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(300));
                }
                rec.changes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(relative.to_string());
            }
        }),
        None,
        Some(Arc::new({
            let rec = recorder.clone();
            let roots = Arc::clone(&overflow_roots);
            move |watched_root: &str| {
                rec.overflows.fetch_add(1, Ordering::SeqCst);
                roots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(watched_root.to_string());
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
        1024,
    )
    .expect("创建小缓冲区监听器");
    watcher.start().expect("启动监听");
    std::thread::sleep(Duration::from_millis(100));

    const THREADS: usize = 8;
    const PER_THREAD: usize = 250;
    let padding = "p".repeat(100);
    let handles: Vec<_> = (0..THREADS)
        .map(|thread_index| {
            let root = root.clone();
            let padding = padding.clone();
            std::thread::spawn(move || {
                for index in 0..PER_THREAD {
                    let name = format!("overflowneedle-{thread_index:02}-{index:05}-{padding}.txt");
                    std::fs::write(root.join(name), b"x").expect("创建批量文件");
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("批量创建线程");
    }
    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        THREADS * PER_THREAD
    );

    let overflowed = wait_until(Duration::from_secs(10), || {
        recorder.overflows.load(Ordering::SeqCst) >= 1
    });
    assert!(
        overflowed,
        "2000 个长文件名文件未触发溢出通知，changes 数={}",
        recorder.changes().len()
    );
    let roots = overflow_roots
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert!(
        roots
            .iter()
            .all(|watched| watched.eq_ignore_ascii_case(&path_str(&root))),
        "溢出通知应指向被监听的根：{roots:?}"
    );
    assert!(
        recorder.errors().is_empty(),
        "溢出不应上报错误：{:?}",
        recorder.errors()
    );
    assert!(watcher.is_alive(), "溢出后监听线程应继续存活");

    // 降级路径入口之后监听仍能继续投递后续变化。
    let marker = "after-overflow-marker.txt";
    std::fs::write(root.join(marker), b"x").unwrap();
    let recovered = wait_until(WAIT, || {
        recorder
            .changes()
            .iter()
            .any(|path| path.eq_ignore_ascii_case(marker))
    });
    assert!(
        recovered,
        "溢出后未继续收到新变化，changes 尾部={:?}",
        recorder.changes().iter().rev().take(10).collect::<Vec<_>>()
    );
    watcher.stop(Duration::from_secs(3));
    assert!(!watcher.is_alive());
}

#[test]
fn live_stop_with_two_pending_reads_exits_promptly_and_releases_directory() {
    let temp = TempDir::new();
    let root = temp.path.join("watch-root");
    std::fs::create_dir_all(&root).unwrap();

    let (watcher, rec) = recorder_watcher(&root, None);
    watcher.start().expect("启动监听");
    assert!(watcher.is_alive());
    // 无任何变化：两个槽位的读都处于挂起状态。
    std::thread::sleep(Duration::from_millis(200));

    let started = Instant::now();
    watcher.stop(Duration::from_secs(2));
    let elapsed = started.elapsed();
    assert!(!watcher.is_alive(), "停止后监听线程应退出");
    assert!(
        elapsed < Duration::from_millis(1500),
        "双挂起读停止耗时过长：{elapsed:?}"
    );
    assert!(
        rec.errors().is_empty(),
        "正常停止不应上报错误：{:?}",
        rec.errors()
    );
    drop(watcher);

    std::fs::remove_dir_all(&temp.path).expect("停止后应能删除临时目录（句柄已释放）");
    assert!(!temp.path.exists());
}
