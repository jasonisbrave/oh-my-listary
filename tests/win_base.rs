//! `win::error` / `win::handle` / `win::msg` 的基础测试：不需要桌面交互，只需要能创建窗口。

use oml::win::error::{WinError, check_bool};
use oml::win::handle::{OwnedGdiObject, OwnedHandle, OwnedMenu};
use oml::win::msg::{
    catch_panic, default_proc, dispatch, find_window_by_class, register_class, set_state, wide,
};
use windows::Win32::Foundation::{COLORREF, E_FAIL, HWND, LPARAM, LRESULT, S_OK, WPARAM};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DestroyWindow, HWND_MESSAGE, SendMessageW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_NCDESTROY, WM_NULL, WNDCLASSEXW,
};
use windows::core::{BOOL, PCWSTR, w};

#[test]
fn win_error_keeps_code_and_win32_facility() {
    let not_found = WinError::from_win32(2);
    assert_eq!(not_found.win32_code(), Some(2));
    assert!(not_found.is_win32(2));
    let text = not_found.to_string();
    assert!(text.ends_with("（0x80070002）"), "{text}");
    assert!(!text.starts_with("错误"), "应取到系统消息：{text}");

    let e_fail = WinError::from_hresult(S_OK);
    assert_eq!(e_fail.code, E_FAIL.0, "成功码归一为 E_FAIL");
    assert_eq!(e_fail.win32_code(), None);

    let io = WinError::from_std(&std::io::Error::from_raw_os_error(3));
    assert_eq!(io.win32_code(), Some(3));
}

#[test]
fn check_bool_reports_last_error() {
    assert!(check_bool(BOOL(1)).is_ok());
    assert!(check_bool(BOOL(0)).is_err());
}

#[test]
fn owned_handle_rejects_null_and_closes_once() {
    assert!(OwnedHandle::new(0).is_err());

    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.unwrap();
    let raw = event.0 as isize;
    assert_ne!(raw, 0);
    let mut owned = OwnedHandle::new(raw).unwrap();
    assert!(owned.is_valid());
    assert_eq!(owned.raw(), raw);
    owned.close().unwrap();
    assert!(!owned.is_valid());
    assert!(owned.close().is_ok(), "重复释放必须是 Ok");
}

#[test]
fn owned_gdi_and_menu_release_on_drop() {
    assert!(OwnedGdiObject::new(0).is_err());
    assert!(OwnedMenu::new(0).is_err());

    let brush = unsafe { CreateSolidBrush(COLORREF(0)) };
    let raw = OwnedGdiObject::new(brush.0 as isize).unwrap().into_raw();
    assert_ne!(raw, 0, "into_raw 交出句柄");
    drop(OwnedGdiObject::new(raw).unwrap());

    let menu = unsafe { CreatePopupMenu() }.unwrap();
    drop(OwnedMenu::new(menu.0 as isize).unwrap());
}

#[test]
fn catch_panic_returns_default_and_wide_appends_nul() {
    assert_eq!(catch_panic(7, || 7), 7);
    assert_eq!(catch_panic(7, || panic!("boom")), 7);
    assert_eq!(wide("ab"), vec![0x61, 0x62, 0]);
    assert!(find_window_by_class("oml-no-such-class-zzq").is_none());
}

struct TestState {
    seen: Vec<u32>,
}

unsafe extern "system" fn test_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    LRESULT(dispatch(
        h.0 as isize,
        msg,
        wp.0,
        lp.0,
        |state: &mut TestState, m, w, _| {
            state.seen.push(m);
            if w == 99 {
                panic!("boom");
            }
            42
        },
    ))
}

#[test]
fn dispatch_routes_state_and_contains_panic() {
    let class_name = wide(&format!("oml-rust-test-{}", std::process::id()));
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(test_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    register_class(&class).unwrap();
    register_class(&class).unwrap();

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            w!("oml-test"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .unwrap();
    let raw = hwnd.0 as isize;
    assert_ne!(raw, 0);

    let mut state = Box::new(TestState { seen: Vec::new() });
    let state_ptr: *mut TestState = &mut *state;
    set_state(raw, state_ptr);

    // WM_NULL 走 DefWindowProcW 只返回 0，不会动窗口（WM_CLOSE 会销毁窗口，不能用）。
    assert_eq!(default_proc(raw, WM_NULL, 0, 0), 0);

    let hit = unsafe { SendMessageW(hwnd, WM_APP + 1, Some(WPARAM(7)), Some(LPARAM(0))) };
    assert_eq!(hit.0, 42);
    let panicked = unsafe { SendMessageW(hwnd, WM_APP + 2, Some(WPARAM(99)), Some(LPARAM(0))) };
    assert_eq!(panicked.0, 0, "panic 后回落 DefWindowProcW");

    unsafe { DestroyWindow(hwnd) }.unwrap();
    // DestroyWindow 期间的 WM_DESTROY / WM_NCDESTROY 也会经状态分发，所以只断言前两条。
    assert_eq!(&state.seen[..2], &[WM_APP + 1, WM_APP + 2]);
    assert!(state.seen.contains(&WM_NCDESTROY));
}
