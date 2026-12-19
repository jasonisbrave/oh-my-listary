//! 托盘图标与菜单的平台测试（SYS lane）。

use oml::tray::{Tray, TrayCommand, TrayMenuItem};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, IDI_APPLICATION, LoadIconW, WINDOW_EX_STYLE,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::w;

#[test]
fn tray_new_with_zero_hwnd_fails() {
    let err = Tray::new(0, "oml", 0).expect_err("空通知窗口句柄应失败");
    assert!(
        err.contains("托盘"),
        "错误信息应为中文托盘原因，实际为：{err}"
    );
}

#[test]
#[ignore = "真实弹出托盘菜单需要交互点击，默认不运行"]
fn pick_menu_real_popup() {
    // SAFETY: 使用系统预注册的 `STATIC` 类创建本测试拥有的隐藏窗口，所有指针参数均为 NUL 常量。
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("oml tray test"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            200,
            100,
            None,
            None,
            None,
            None,
        )
    }
    .expect("创建测试窗口失败");

    // SAFETY: `IDI_APPLICATION` 是系统预定义图标资源，加载不需要额外清理。
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }
        .ok()
        .map_or(0, |handle| handle.0 as isize);
    let hwnd_raw = hwnd.0 as isize;
    let tray = Tray::new(hwnd_raw, "oml tray test", icon).expect("添加测试托盘图标失败");

    let items = vec![
        TrayMenuItem {
            cmd: TrayCommand::Toggle,
            label: "显示/隐藏".to_string(),
            checked: false,
            r#default: true,
        },
        TrayMenuItem {
            cmd: TrayCommand::Pause,
            label: String::new(),
            checked: false,
            r#default: false,
        },
        TrayMenuItem {
            cmd: TrayCommand::Exit,
            label: "退出".to_string(),
            checked: false,
            r#default: false,
        },
    ];

    if let Some(command) = Tray::pick_menu(hwnd_raw, &items) {
        assert!(
            items.iter().any(|item| item.cmd == command),
            "选中命令应来自菜单项"
        );
    }

    drop(tray);
    // SAFETY: `hwnd` 是上面由本测试创建且尚未销毁的窗口句柄。
    let _ = unsafe { DestroyWindow(hwnd) };
}
