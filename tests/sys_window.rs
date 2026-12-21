//! 窗口枚举、候选过滤与显示器信息的平台测试（SYS lane）。

use oml::win::window::{collect_windows, foreground_hwnd, is_candidate, monitor_at_mouse};
use windows::Win32::UI::WindowsAndMessaging::{WS_EX_APPWINDOW, WS_EX_TOOLWINDOW};

#[test]
fn collect_windows_returns_valid_entries() {
    let windows = collect_windows(&[]);
    for item in &windows {
        assert_ne!(item.hwnd, 0, "窗口句柄不应为 0");
        assert!(!item.title.is_empty(), "返回窗口的标题不应为空");
        // 读不到进程路径时（例如提权进程）exe_name 为空是合法状态，见 oml/windows.py:26。
        if !item.exe_path.is_empty() {
            assert!(
                !item.exe_name.is_empty(),
                "有 exe_path 的窗口应带有 exe_name"
            );
        }
    }
}

#[test]
fn collect_windows_excludes_own_process() {
    let own_pid = std::process::id();
    let windows = collect_windows(&[own_pid]);
    assert!(
        windows.iter().all(|item| item.pid != own_pid),
        "排除本进程 PID 后不应包含本进程窗口"
    );
}

#[test]
fn is_candidate_filters_by_python_rules() {
    let tool = WS_EX_TOOLWINDOW.0 as isize;
    let app = WS_EX_APPWINDOW.0 as isize;

    assert!(is_candidate(true, false, "标题", 0, 0, 10, &[]));
    assert!(!is_candidate(false, false, "标题", 0, 0, 10, &[]));
    assert!(!is_candidate(true, true, "标题", 0, 0, 10, &[]));
    assert!(!is_candidate(true, false, "", 0, 0, 10, &[]));
    assert!(!is_candidate(true, false, "标题", tool, 0, 10, &[]));
    assert!(is_candidate(true, false, "标题", tool | app, 0, 10, &[]));
    assert!(!is_candidate(true, false, "标题", 0, 123, 10, &[]));
    assert!(!is_candidate(true, false, "标题", 0, 0, 10, &[10]));
    assert!(is_candidate(true, false, "标题", 0, 0, 10, &[11]));
}

#[test]
fn monitor_at_mouse_has_positive_work_area_and_dpi() {
    let area = monitor_at_mouse();
    assert!(area.work.width() > 0, "工作区宽度应为正：{:?}", area.work);
    assert!(area.work.height() > 0, "工作区高度应为正：{:?}", area.work);
    assert!(area.dpi > 0, "DPI 应为正：{}", area.dpi);
}

#[test]
fn foreground_hwnd_is_none_or_nonzero() {
    if let Some(hwnd) = foreground_hwnd() {
        assert_ne!(hwnd, 0);
    }
}
