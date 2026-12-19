//! 控制窗口借用规则回归：借用未释放时重入的消息由 `dispatch` 丢弃并计数，不 panic。

use oml::win::msg::{dispatch, install_state, register_class, state_cell, take_state, wide};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_NULL, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

unsafe extern "system" fn plain_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: 测试窗口只走默认窗口过程，参数由系统消息分发提供。
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn message_only_window() -> HWND {
    let class_name = wide(&format!("oml-input-app-state-{}", std::process::id()));
    let window_class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(plain_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    register_class(&window_class).expect("注册测试窗口类失败");

    // SAFETY: 类名在调用期间有效；创建仅消息窗口，不进入交互式桌面任务栏。
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            w!("oml-input-app-state"),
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
    .expect("创建测试窗口失败")
}

#[test]
fn dispatch_while_state_borrowed_drops_message_without_panic() {
    let hwnd = message_only_window();
    let raw = hwnd.0 as isize;
    install_state::<u32>(raw, 0);
    let cell = state_cell::<u32>(raw).expect("测试状态应已安装");

    cell.with(|value| {
        *value += 1;
        let result = dispatch::<u32>(raw, WM_NULL, 0, 0, |_, _, _, _| {
            panic!("借用未释放时消息不应进入处理器");
        });
        assert_eq!(result, 0, "被丢弃的消息回落 DefWindowProcW");
        assert_eq!(cell.dropped_messages(), 1, "丢弃的消息必须计数");
    });

    assert_eq!(cell.dropped_messages(), 1);
    let state = take_state::<u32>(raw).expect("应能取回测试状态");
    assert_eq!(state.dropped_messages(), 1);
    state.with(|value| assert_eq!(*value, 1, "外层借用写入应保留"));

    // SAFETY: 只销毁本测试创建的窗口。
    unsafe { DestroyWindow(hwnd) }.expect("销毁测试窗口失败");
}
