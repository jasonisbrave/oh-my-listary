//! 窗口枚举、候选过滤与显示器信息的平台测试（SYS lane）。

use oml::win::window::{collect_windows, foreground_hwnd, is_candidate, monitor_at_mouse};
use windows::Win32::UI::WindowsAndMessaging::{
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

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
fn is_candidate_filters_by_rules() {
    let tool = WS_EX_TOOLWINDOW.0 as isize;
    let app = WS_EX_APPWINDOW.0 as isize;
    let noactivate = WS_EX_NOACTIVATE.0 as isize;

    assert!(is_candidate(true, false, "标题", 0, 10, &[]));
    assert!(!is_candidate(false, false, "标题", 0, 10, &[]));
    assert!(!is_candidate(true, true, "标题", 0, 10, &[]));
    assert!(!is_candidate(true, false, "", 0, 10, &[]));
    assert!(!is_candidate(true, false, "标题", tool, 10, &[]));
    assert!(is_candidate(true, false, "标题", tool | app, 10, &[]));
    assert!(!is_candidate(true, false, "标题", noactivate, 10, &[]));
    assert!(!is_candidate(
        true,
        false,
        "标题",
        noactivate | app,
        10,
        &[]
    ));
    assert!(!is_candidate(true, false, "标题", 0, 10, &[10]));
    assert!(is_candidate(true, false, "标题", 0, 10, &[11]));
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

mod uwp_tests {
    use oml::win::msg::{register_class, wide};
    use oml::win::window::collect_windows;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowExW, GetWindowThreadProcessId,
        PostMessageW, WINDOW_EX_STYLE, WM_CLOSE, WNDCLASSEXW, WS_CHILD, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::{PCWSTR, PWSTR, w};

    unsafe extern "system" fn plain_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn register_plain(name: &str) -> Vec<u16> {
        let class_name = wide(name);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(plain_proc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        register_class(&class).expect("注册测试窗口类");
        class_name
    }

    fn create_window(
        class: &[u16],
        title: &str,
        style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        parent: Option<HWND>,
    ) -> HWND {
        let title = wide(title);
        unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                style,
                0,
                0,
                200,
                100,
                parent,
                None,
                None,
                None,
            )
        }
        .expect("创建测试窗口")
    }

    #[test]
    fn collect_windows_keeps_frame_hwnd_for_fake_uwp_window() {
        let frame_class = register_plain("ApplicationFrameWindow");
        let core_class = register_plain("Windows.UI.Core.CoreWindow");
        let title = format!("oml-uwp-fixture-{}", std::process::id());
        let frame = create_window(
            &frame_class,
            &title,
            WS_POPUP | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            None,
        );
        let core = create_window(
            &core_class,
            "",
            WS_CHILD | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            Some(frame),
        );

        let items = collect_windows(&[]);
        let item = items
            .iter()
            .find(|item| item.hwnd == frame.0 as isize)
            .expect("顶层宿主窗口应按原句柄保留在列表中");
        assert_eq!(item.class_name, "ApplicationFrameWindow");
        assert_eq!(item.title, title);
        assert_eq!(
            item.pid,
            std::process::id(),
            "应解析为 CoreWindow 子窗口的进程"
        );
        let current = std::env::current_exe().expect("当前测试进程路径");
        let expected_name = current.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(item.exe_name.eq_ignore_ascii_case(expected_name));
        assert_eq!(
            item.exe_path.to_lowercase(),
            current.to_string_lossy().to_lowercase()
        );
        assert!(item.aumid.is_none());
        assert!(
            items.iter().all(|i| i.hwnd != core.0 as isize),
            "CoreWindow 子窗口不是顶层窗口，不应单独出现"
        );

        // SAFETY: 两个句柄都由本测试创建。
        unsafe {
            let _ = DestroyWindow(core);
            let _ = DestroyWindow(frame);
        }
    }

    fn probe_pid(raw: isize) -> u32 {
        let mut pid = 0u32;
        // SAFETY: `raw` 为枚举得到的窗口句柄，`pid` 可写。
        unsafe {
            GetWindowThreadProcessId(HWND(raw as *mut core::ffi::c_void), Some(&mut pid));
        }
        pid
    }

    fn probe_exe(pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }
        // SAFETY: 标准 OpenProcess + 查询镜像路径流程。
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return String::new();
            };
            let mut buf = vec![0u16; 1024];
            let mut size = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                h,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
            .is_ok();
            let _ = CloseHandle(h);
            if ok {
                String::from_utf16_lossy(&buf[..size as usize])
            } else {
                String::new()
            }
        }
    }

    fn probe_core(frame: isize) -> Option<isize> {
        // SAFETY: 只查询子窗口关系。
        unsafe {
            FindWindowExW(
                Some(HWND(frame as *mut core::ffi::c_void)),
                None,
                w!("Windows.UI.Core.CoreWindow"),
                PCWSTR::null(),
            )
        }
        .ok()
        .map(|h| h.0 as isize)
        .filter(|h| *h != 0)
    }

    fn close_frame(raw: isize, real_pid: u32) {
        // SAFETY: 对枚举到的顶层窗口发送关闭消息。
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut core::ffi::c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            // SAFETY: 查询窗口是否仍存在。
            let exists = unsafe {
                windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(HWND(
                    raw as *mut core::ffi::c_void,
                )))
            }
            .as_bool();
            if !exists {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if real_pid != 0 && real_pid != std::process::id() {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &real_pid.to_string(), "/F"])
                .status();
        }
    }

    #[test]
    #[ignore = "真机 UWP 探测：会打开并关闭计算器与设置窗口"]
    fn uwp_probe() {
        let before: Vec<isize> = collect_windows(&[])
            .into_iter()
            .filter(|item| item.class_name == "ApplicationFrameWindow")
            .map(|item| item.hwnd)
            .collect();
        for target in ["calculator:", "ms-settings:"] {
            let status = std::process::Command::new("cmd")
                .args(["/C", "start", "", target])
                .status();
            println!("launch {target}: {status:?}");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        let mut frames;
        loop {
            frames = collect_windows(&[])
                .into_iter()
                .filter(|item| item.class_name == "ApplicationFrameWindow")
                .collect::<Vec<_>>();
            let fresh = frames
                .iter()
                .filter(|item| !before.contains(&item.hwnd))
                .count();
            if fresh >= 2 || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        println!(
            "== UWP probe (fresh frame count: {}) ==",
            frames.iter().filter(|i| !before.contains(&i.hwnd)).count()
        );
        let mut fresh: Vec<_> = frames
            .into_iter()
            .filter(|item| !before.contains(&item.hwnd))
            .collect();
        for item in &fresh {
            let host_pid = probe_pid(item.hwnd);
            let core = probe_core(item.hwnd);
            let real_pid = core.map(probe_pid).unwrap_or(0);
            println!(
                "class={} title={:?} frame_hwnd=0x{:X} host_pid={} host_exe={} core_hwnd={} real_pid={} real_exe={} item_pid={} item_exe_name={} aumid={:?}",
                item.class_name,
                item.title,
                item.hwnd as usize,
                host_pid,
                probe_exe(host_pid),
                core.map(|h| format!("0x{:X}", h as usize))
                    .unwrap_or_else(|| "none".into()),
                real_pid,
                probe_exe(real_pid),
                item.pid,
                item.exe_name,
                item.aumid,
            );
        }
        if fresh.is_empty() {
            println!("未观察到新的 ApplicationFrameWindow");
        }
        // 断言（真机 UWP 窗口）：条目带 AUMID，标题非空，宿主进程为 ApplicationFrameHost.exe，
        // 条目 exe_name 为真实应用名（取不到真实 exe 时回退为 AUMID）。
        let uwp: Vec<_> = collect_windows(&[])
            .into_iter()
            .filter(|item| item.aumid.is_some())
            .collect();
        assert!(
            !uwp.is_empty(),
            "未找到 UWP 窗口，请先打开设置/计算器等 UWP 应用再跑"
        );
        for item in &uwp {
            assert!(
                !item.title.trim().is_empty(),
                "UWP 条目标题不应为空：hwnd=0x{:X}",
                item.hwnd as usize
            );
            let aumid = item.aumid.as_deref().unwrap_or_default();
            assert!(
                aumid.contains('!'),
                "UWP 条目 aumid 应含 '!'：{aumid:?}（title={:?}）",
                item.title
            );
            let host_exe = probe_exe(probe_pid(item.hwnd));
            let host_name = host_exe
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert_eq!(
                host_name, "applicationframehost.exe",
                "UWP 宿主进程应为 ApplicationFrameHost.exe：{host_exe:?}（title={:?}）",
                item.title
            );
            let real_exe = probe_exe(item.pid);
            let real_name = real_exe.rsplit(['\\', '/']).next().unwrap_or_default();
            assert!(
                item.exe_name.eq_ignore_ascii_case(real_name) || item.exe_name == aumid,
                "UWP 条目 exe_name 应为真实应用名或 AUMID 回退：exe_name={:?} real={real_name:?} aumid={aumid:?}",
                item.exe_name
            );
        }
        fresh.sort_by_key(|i| i.hwnd);
        for item in &fresh {
            let real_pid = probe_core(item.hwnd).map(probe_pid).unwrap_or(0);
            close_frame(item.hwnd, real_pid);
        }
    }
}

mod filter_tests {
    use oml::win::msg::{register_class, wide};
    use oml::win::window::collect_windows;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSEXW,
        WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::PCWSTR;

    unsafe extern "system" fn plain_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn register_plain(name: &str) -> Vec<u16> {
        let class_name = wide(name);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(plain_proc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        register_class(&class).expect("注册测试窗口类");
        class_name
    }

    fn create_window(
        class: &[u16],
        title: &str,
        style: WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        owner: Option<HWND>,
    ) -> HWND {
        let title = wide(title);
        unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                style,
                0,
                0,
                200,
                100,
                owner,
                None,
                None,
                None,
            )
        }
        .expect("创建测试窗口")
    }

    #[test]
    fn collect_windows_filters_owned_tool_noactivate_and_empty_titled() {
        let class = register_plain("OmlFilterFixtureWindow");
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
        let owner = create_window(&class, "oml-owner-fixture", style, WINDOW_EX_STYLE(0), None);
        let owned = create_window(
            &class,
            "oml-owned-dialog-fixture",
            style,
            WINDOW_EX_STYLE(0),
            Some(owner),
        );
        let tool = create_window(&class, "oml-tool-fixture", style, WS_EX_TOOLWINDOW, None);
        let tool_app = create_window(
            &class,
            "oml-tool-app-fixture",
            style,
            WS_EX_TOOLWINDOW | WS_EX_APPWINDOW,
            None,
        );
        let noactivate = create_window(
            &class,
            "oml-noactivate-fixture",
            style,
            WS_EX_NOACTIVATE,
            None,
        );
        let empty = create_window(&class, "", style, WINDOW_EX_STYLE(0), None);

        let items = collect_windows(&[]);
        let has = |w: HWND| items.iter().any(|item| item.hwnd == w.0 as isize);
        assert!(has(owner), "普通可见窗口应纳入");
        assert!(has(owned), "带 owner 的可见对话框应纳入");
        assert!(!has(tool), "工具窗口应排除");
        assert!(has(tool_app), "带 WS_EX_APPWINDOW 的工具窗口应纳入");
        assert!(!has(noactivate), "WS_EX_NOACTIVATE 窗口应排除");
        assert!(!has(empty), "空标题窗口应排除");

        let owned_item = items
            .iter()
            .find(|item| item.hwnd == owned.0 as isize)
            .expect("被 owner 的窗口应出现在列表中");
        assert_eq!(owned_item.title, "oml-owned-dialog-fixture");
        assert_eq!(owned_item.pid, std::process::id());
        assert_eq!(owned_item.exe_name.to_lowercase(), {
            let current = std::env::current_exe().expect("当前测试进程路径");
            current
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_lowercase()
        });

        let own_pid = std::process::id();
        assert!(has(owner), "不传排除列表时本进程窗口可见");
        let excluded = collect_windows(&[own_pid]);
        assert!(
            excluded
                .iter()
                .all(|item| item.pid != own_pid && item.hwnd != owned.0 as isize),
            "按本进程 PID 排除后不应包含本进程窗口"
        );

        // SAFETY: 所有句柄都由本测试创建。
        unsafe {
            for w in [owned, owner, tool, tool_app, noactivate, empty] {
                let _ = DestroyWindow(w);
            }
        }
    }
}
