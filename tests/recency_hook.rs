//! 真实前台事件的 WinEvent 钩子验证（需要交互式桌面，默认忽略）。

use std::env;
use std::fs;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oml::recency::{RecencyTracker, current};

#[test]
#[ignore = "需要真实桌面会话并在 10 秒内切换前台窗口；待用户实机验证"]
fn foreground_hook_records_event() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = env::temp_dir().join(format!("oml-recency-hook-{}-{stamp}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("创建临时目录失败");
    let old = env::var_os("OML_DATA_DIR");
    // SAFETY: 本测试是独立进程中的唯一用例，结束前恢复环境变量。
    unsafe { env::set_var("OML_DATA_DIR", &root) };

    let mut tracker = RecencyTracker::start().expect("启动跟踪器失败");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut received = false;
    while Instant::now() < deadline {
        if !current().is_empty() {
            received = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    tracker.stop().expect("停止并写回失败");

    // SAFETY: 同上方设置。
    unsafe {
        match old {
            Some(value) => env::set_var("OML_DATA_DIR", value),
            None => env::remove_var("OML_DATA_DIR"),
        }
    }
    let _ = fs::remove_dir_all(&root);
    assert!(received, "10 秒内未收到前台窗口事件");
}
