//! `win::error` / `win::handle` / `win::msg` 的基础测试：不需要桌面交互，只需要能创建窗口。

use std::rc::Rc;

use oml::win::error::{WinError, check_bool};
use oml::win::handle::{OwnedGdiObject, OwnedHandle, OwnedMenu};
use oml::win::msg::StateCell;
use oml::win::msg::{
    catch_panic, default_proc, dispatch, find_window_by_class, install_state, register_class,
    state_cell, take_state, wide,
};
use windows::Win32::Foundation::{COLORREF, E_FAIL, HWND, LPARAM, LRESULT, S_OK, WPARAM};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DestroyWindow, HWND_MESSAGE, SendMessageW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_NULL, WNDCLASSEXW,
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
        |cell: &StateCell<TestState>, m, w, _| {
            // 短借用：记录完就释放，后面的分支里才会调用 Win32。
            cell.with(|state| state.seen.push(m));
            match m {
                // 处理器里 panic。
                _ if w == 99 => panic!("boom"),
                // 遵守规则：借用已释放，再同步重入自己（WM_APP + 4）。
                _ if m == WM_APP + 3 => {
                    // SAFETY: 同线程 SendMessageW；处理期间外层没有借用。
                    let inner = unsafe { SendMessageW(h, WM_APP + 4, None, None) };
                    40 + inner.0
                }
                // 内层消息，正常处理。
                _ if m == WM_APP + 4 => 2,
                // 故意违反规则：借用未释放就同步重入（WM_APP + 6）。
                _ if m == WM_APP + 5 => cell.with(|_| {
                    // SAFETY: 同线程 SendMessageW；借用由 RefCell 保护，内层不会被分发。
                    unsafe { SendMessageW(h, WM_APP + 6, None, None) }.0
                }),
                _ => 42,
            }
        },
    ))
}

/// 建 message-only 测试窗口并安装状态，返回 (hwnd, 窗口句柄的数值)。
fn test_window(state: TestState) -> (HWND, isize) {
    let class_name = wide(&format!("oml-rust-test-{}", std::process::id()));
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(test_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    register_class(&class).unwrap();
    register_class(&class).unwrap();

    // SAFETY: 类名与标题在调用期间有效；创建 message-only 窗口。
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
    assert!(
        oml::win::msg::state_ptr::<TestState>(raw).is_null(),
        "新窗口没有状态"
    );
    install_state(raw, state);
    let cell = state_cell::<TestState>(raw).unwrap();
    assert_eq!(
        oml::win::msg::state_ptr::<StateCell<TestState>>(raw).cast_const(),
        Rc::as_ptr(&cell),
        "state_cell 返回的句柄就是窗口用户数据里的状态单元"
    );
    (hwnd, raw)
}

fn send(hwnd: HWND, msg: u32, wparam: usize) -> isize {
    // SAFETY: 同线程同步消息。
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(0))) }.0
}

fn destroy(hwnd: HWND) {
    // SAFETY: 只销毁本测试创建的窗口。
    unsafe { DestroyWindow(hwnd) }.unwrap();
}

#[test]
fn dispatch_routes_state_and_contains_panic() {
    let (hwnd, raw) = test_window(TestState { seen: Vec::new() });

    // WM_NULL 走 DefWindowProcW 只返回 0，不会动窗口（WM_CLOSE 会销毁窗口，不能用）。
    assert_eq!(default_proc(raw, WM_NULL, 0, 0), 0);

    assert_eq!(send(hwnd, WM_APP + 1, 7), 42);
    assert_eq!(send(hwnd, WM_APP + 2, 99), 0, "panic 后回落 DefWindowProcW");

    let cell = state_cell::<TestState>(raw).unwrap();
    {
        let seen = cell.with(|state| state.seen.clone());
        assert_eq!(&seen[..2], &[WM_APP + 1, WM_APP + 2]);
    }
    assert_eq!(cell.dropped_messages(), 0);

    // 取回状态后窗口过程回落 DefWindowProcW，销毁期间的消息不再经状态分发。
    let state = take_state::<TestState>(raw).unwrap();
    assert!(state_cell::<TestState>(raw).is_none());
    assert!(take_state::<TestState>(raw).is_none(), "只能取回一次");
    // 状态被取走之前拿到的句柄仍然有效（状态单元由 Rc 托管）。
    assert_eq!(
        cell.dropped_messages(),
        0,
        "已拿到的句柄在状态取走后仍然可用"
    );
    destroy(hwnd);
    state.with(|state| assert_eq!(state.seen.clone(), vec![WM_APP + 1, WM_APP + 2]));
}

#[test]
fn dispatch_handles_reentry_after_borrow_released() {
    let (hwnd, raw) = test_window(TestState { seen: Vec::new() });

    let result = send(hwnd, WM_APP + 3, 0);

    assert_eq!(
        result, 42,
        "内层消息 WM_APP+4 经处理器返回 2，外层返回 40 + 2"
    );
    let state = take_state::<TestState>(raw).unwrap();
    assert_eq!(state.dropped_messages(), 0);
    state.with(|state| assert_eq!(state.seen.clone(), vec![WM_APP + 3, WM_APP + 4]));
    destroy(hwnd);
}

#[test]
fn dispatch_reentry_with_borrow_held_falls_back_and_counts() {
    let (hwnd, raw) = test_window(TestState { seen: Vec::new() });

    let result = send(hwnd, WM_APP + 5, 0);

    assert_eq!(result, 0, "内层 WM_APP+6 回落 DefWindowProcW，返回 0");
    let state = take_state::<TestState>(raw).unwrap();
    assert_eq!(state.dropped_messages(), 1, "被丢弃的重入消息要计数");
    state.with(|state| {
        assert_eq!(
            state.seen.clone(),
            vec![WM_APP + 5],
            "被丢弃的消息不进处理器"
        )
    });
    destroy(hwnd);
}

#[test]
fn state_cell_try_with_reports_active_borrow() {
    let cell = StateCell::new(3);
    assert!(!cell.is_borrowed());
    assert_eq!(cell.try_with(|value| *value + 1), Some(4));
    cell.with(|_| {
        assert!(cell.is_borrowed());
        assert_eq!(cell.try_with(|_| 0), None);
    });
    assert_eq!(cell.into_inner(), 3);
}
