//! 面板 StateCell 重入、失焦判定、绘制与主题重建回归测试。

use std::sync::{Arc, Mutex, MutexGuard};

use oml::config::Config;
use oml::filesearch::FileSearchWorker;
use oml::ui::{
    FocusDecision, FocusFacts, FocusProbe, Palette, debug_subclass_reentry_drops,
    decide_focus_lost, decide_focus_recheck,
};
use oml::win::msg;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow};
use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_DOWN;
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WM_GETFONT, WM_KEYDOWN, WM_PAINT,
    WS_EX_NOACTIVATE,
};
use windows::core::w;

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn test_guard() -> MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn new_palette() -> Palette {
    Palette::new(0, &Config::default(), Arc::new(FileSearchWorker::new(0))).expect("创建隐藏面板")
}

fn probe(hwnd: isize, is_own: bool, in_current_thread: bool, class_name: &str) -> FocusProbe {
    FocusProbe {
        hwnd,
        is_own,
        in_current_thread,
        class_name: Some(class_name.to_string()),
    }
}

#[test]
fn set_window_text_reentry_updates_query_and_keeps_state_consistent() {
    let _guard = test_guard();
    let palette = new_palette();
    let edit = palette.debug_edit_hwnd();
    assert_ne!(edit, 0, "输入框应已创建");

    // SAFETY: `edit` 是本测试线程创建的面板输入框句柄；同步 EN_CHANGE 走父窗口 dispatch。
    let result = unsafe { SetWindowTextW(msg::hwnd(edit), w!("hello")) };
    assert!(result.is_ok(), "SetWindowTextW 失败：{result:?}");

    assert_eq!(palette.debug_query(), "hello");
    assert!(!palette.debug_suppress_edit_change());
    assert_eq!(palette.debug_dropped_messages(), 0);

    palette.destroy();
}

#[test]
fn subclass_reentry_with_outer_borrow_falls_back_to_def_subclass_proc() {
    let _guard = test_guard();
    let palette = new_palette();
    let edit = palette.debug_edit_hwnd();
    let before = debug_subclass_reentry_drops();

    palette.debug_with_state_borrow(|| {
        // SAFETY: 在状态借用外层的同一线程内向输入框同步发送按键消息，验证 try_with 回落。
        let _ = unsafe {
            SendMessageW(
                msg::hwnd(edit),
                WM_KEYDOWN,
                Some(WPARAM(VK_DOWN.0 as usize)),
                Some(LPARAM(0)),
            )
        };
    });

    assert_eq!(debug_subclass_reentry_drops(), before + 1);
    assert_eq!(palette.debug_dropped_messages(), 0);
    assert_eq!(palette.debug_query(), "");

    palette.destroy();
}

#[test]
fn parent_dispatch_reentry_while_borrowed_drops_change_message() {
    let _guard = test_guard();
    let palette = new_palette();
    let edit = palette.debug_edit_hwnd();
    let before = palette.debug_dropped_messages();

    palette.debug_with_state_borrow(|| {
        // SAFETY: 借用期间同步 SetWindowTextW 会在同一线程重入父窗口过程，由 dispatch 丢弃。
        let _ = unsafe { SetWindowTextW(msg::hwnd(edit), w!("during-borrow")) };
    });

    assert!(palette.debug_dropped_messages() > before);
    assert_eq!(palette.debug_query(), "");

    palette.destroy();
}

#[test]
#[ignore = "需要显示离屏面板窗口以触发 WM_PAINT，默认不运行"]
fn paint_does_not_drop_reentrant_messages() {
    let _guard = test_guard();
    let palette = new_palette();
    let hwnd = HWND(palette.debug_hwnd() as *mut core::ffi::c_void);

    // SAFETY: 将本测试创建的面板移到离屏并设为不激活，避免抢前台。
    let moved = unsafe {
        SetWindowPos(
            hwnd,
            None,
            -32000,
            -32000,
            360,
            220,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    assert!(moved.is_ok(), "移到离屏失败：{moved:?}");
    // SAFETY: 读取/写回窗口扩展样式不涉及指针参数。
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    // SAFETY: 同上，只添加 WS_EX_NOACTIVATE 扩展样式。
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style | WS_EX_NOACTIVATE.0 as isize);
    }
    // SAFETY: 离屏显示本线程窗口，NOACTIVATE 样式避免抢前台焦点。
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };

    // SAFETY: 对本线程离屏窗口同步重绘；Painter::paint 会执行 BeginPaint/EndPaint。
    let redrawn = unsafe { RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_UPDATENOW) };
    assert!(redrawn.as_bool(), "RedrawWindow 失败");
    assert_eq!(palette.debug_dropped_messages(), 0);

    palette.destroy();
}

#[test]
fn hidden_wm_paint_does_not_drop_reentrant_messages() {
    let _guard = test_guard();
    let palette = new_palette();
    let hwnd = msg::hwnd(palette.debug_hwnd());

    // SAFETY: 隐藏窗口也能同步处理 WM_PAINT；用于在默认测试中真实执行 Painter::paint。
    let _ = unsafe { SendMessageW(hwnd, WM_PAINT, None, None) };

    assert_eq!(palette.debug_dropped_messages(), 0);
    palette.destroy();
}

#[test]
fn focus_loss_decision_handles_empty_child_ime_and_external_windows() {
    let external = probe(0x40, false, false, "Chrome_WidgetWin_1");
    let own_child = probe(0x10, true, true, "Edit");
    let ime = probe(0x30, false, true, "MSCTFIME UI");

    assert_eq!(
        decide_focus_lost(&FocusFacts {
            target: FocusProbe::default(),
            foreground: external.clone(),
        }),
        FocusDecision::Ignore,
        "目标为空不隐藏"
    );
    assert_eq!(
        decide_focus_lost(&FocusFacts {
            target: own_child.clone(),
            foreground: external.clone(),
        }),
        FocusDecision::Ignore,
        "目标仍是自己的子窗口不隐藏"
    );
    assert_eq!(
        decide_focus_lost(&FocusFacts {
            target: probe(0x31, false, false, "MSCTFIME UI"),
            foreground: external.clone(),
        }),
        FocusDecision::Recheck,
        "其他线程的同名窗口不是本线程 IME，按外部窗口延迟复核"
    );
    assert_eq!(
        decide_focus_lost(&FocusFacts {
            target: ime.clone(),
            foreground: external.clone(),
        }),
        FocusDecision::Ignore,
        "目标为本线程 IME 窗口不隐藏"
    );
    assert_eq!(
        decide_focus_lost(&FocusFacts {
            target: external.clone(),
            foreground: external.clone(),
        }),
        FocusDecision::Recheck,
        "真实外部窗口延迟复核"
    );
    assert_eq!(
        decide_focus_recheck(&FocusFacts {
            target: FocusProbe::default(),
            foreground: external,
        }),
        FocusDecision::Hide,
        "复核时前台仍是外部窗口才隐藏"
    );
    assert_eq!(
        decide_focus_recheck(&FocusFacts {
            target: FocusProbe::default(),
            foreground: ime,
        }),
        FocusDecision::Ignore,
        "复核时前台是本线程 IME 不隐藏"
    );
    assert_eq!(
        decide_focus_recheck(&FocusFacts {
            target: FocusProbe::default(),
            foreground: own_child,
        }),
        FocusDecision::Ignore,
        "复核时前台已回到面板不隐藏"
    );
}

#[test]
fn theme_rebuild_switches_edit_font_before_dropping_old_theme_without_gdi_growth() {
    let _guard = test_guard();
    let mut palette = new_palette();
    // 首次重建会触发 GDI 内部一次性缓存对象；先预热一次，再统计后续 50 次重建。
    palette.apply_settings_at_dpi(&Config::default(), Arc::new(FileSearchWorker::new(0)), 96);
    // SAFETY: 查询本进程 GDI 对象计数，不修改系统状态。
    let before = unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };

    for iteration in 0..50 {
        let config = Config {
            theme: if iteration % 2 == 0 {
                "light".to_string()
            } else {
                "dark".to_string()
            },
            ..Config::default()
        };
        let dpi = if iteration % 2 == 0 { 96 } else { 144 };
        let worker = Arc::new(FileSearchWorker::new(0));
        palette.apply_settings_at_dpi(&config, worker, dpi);

        let edit = palette.debug_edit_hwnd();
        // SAFETY: 读取本线程输入框当前字体句柄，不修改窗口。
        let edit_font = unsafe { SendMessageW(msg::hwnd(edit), WM_GETFONT, None, None) }.0;
        assert_eq!(
            edit_font as isize,
            palette.debug_theme_input_font(),
            "第 {iteration} 次重建后输入框字体应与新主题一致"
        );
        assert_eq!(
            palette.debug_theme_name(),
            config.theme,
            "第 {iteration} 次重建后主题名应更新"
        );
    }

    // SAFETY: 再次查询本进程 GDI 对象计数。
    let after = unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
    assert!(
        after <= before,
        "主题重建不应泄漏 GDI 对象：before={before}, after={after}"
    );

    palette.destroy();
}
