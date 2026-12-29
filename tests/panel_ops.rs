//! 面板操作补全回归测试（P1-14）：Alt+数字直选、悬停选中、右键菜单、上下不绕回。

use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard};

use oml::config::Config;
use oml::filesearch::{FileHit, FileSearchWorker, ScoredFile};
use oml::search::Scored;
use oml::ui::model::{Entry, PaletteModel};
use oml::ui::{
    FILE_MENU_ACTIONS, MenuAction, Palette, WINDOW_MENU_ACTIONS, debug_alt_digit_swallowed,
    debug_alt_syschar_forwarded, row_menu_items, set_clipboard_text,
};
use oml::win::msg;
use oml::win::window::WindowItem;
use windows::Win32::Foundation::{HGLOBAL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmReleaseContext, ImmSetCompositionStringW, SCS_SETSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardState, GetLastInputInfo, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, LASTINPUTINFO,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, SetKeyboardState, VK_DOWN, VK_MENU, VK_NUMPAD0,
    VK_NUMPAD1, VK_NUMPAD2, VK_NUMPAD6, VK_NUMPAD9, VK_RETURN, VK_UP, keybd_event, mouse_event,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GetClassNameW,
    GetForegroundWindow, GetMenuItemRect, GetWindowThreadProcessId, HMENU, IsIconic,
    IsWindowVisible, MN_GETHMENU, MSG, PM_REMOVE, PeekMessageW, PostMessageW, SendMessageW,
    SetCursorPos, SetForegroundWindow, TranslateMessage, WINDOW_EX_STYLE, WM_CHAR, WM_CLOSE,
    WM_KEYDOWN, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SYSCHAR, WM_SYSKEYDOWN, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn test_guard() -> MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn new_palette() -> Palette {
    Palette::new(0, &Config::default(), Arc::new(FileSearchWorker::new(0))).expect("创建隐藏面板")
}

fn window(hwnd: isize, title: &str) -> WindowItem {
    WindowItem {
        hwnd,
        title: title.to_string(),
        class_name: "TestWindowClass".to_string(),
        pid: 10,
        exe_path: r"C:\x\test.exe".to_string(),
        exe_name: "test.exe".to_string(),
        aumid: None,
    }
}

fn windows_titled(titles: &[&str]) -> Vec<WindowItem> {
    titles
        .iter()
        .enumerate()
        .map(|(index, title)| window(index as isize + 1, title))
        .collect()
}

fn entry_window(hwnd: isize, title: &str) -> Entry {
    Entry::Window {
        item: window(hwnd, title),
        scored: Scored::default(),
    }
}

fn entry_file(parent: &str, name: &str) -> Entry {
    Entry::File {
        scored: ScoredFile {
            hit: FileHit {
                name: name.to_string(),
                parent: parent.to_string(),
                is_dir: false,
                is_drive: false,
            },
            score: 0,
            name_hits: vec![0],
        },
    }
}

fn lparam_xy(x: i32, y: i32) -> isize {
    (((y as u16 as u32) << 16) | (x as u16 as u32)) as isize
}

fn send_key(edit: isize, vk: u16) {
    // SAFETY: 向本测试线程创建的输入框同步发送按键消息。
    let _ = unsafe {
        SendMessageW(
            msg::hwnd(edit),
            WM_KEYDOWN,
            Some(WPARAM(vk as usize)),
            Some(LPARAM(0)),
        )
    };
}

fn send_char(edit: isize, ch: char) {
    // SAFETY: 向本测试线程创建的输入框同步发送字符消息。
    let _ = unsafe {
        SendMessageW(
            msg::hwnd(edit),
            WM_CHAR,
            Some(WPARAM(ch as u32 as usize)),
            Some(LPARAM(0)),
        )
    };
}

/// 模拟按住 Alt：修改当前线程键盘状态表（`GetKeyState` 读取的就是它），离开作用域时恢复。
struct AltHeld {
    previous: [u8; 256],
}

fn hold_alt() -> AltHeld {
    let mut previous = [0u8; 256];
    // SAFETY: 读取当前线程 256 字节键盘状态表。
    let _ = unsafe { GetKeyboardState(&mut previous) };
    let mut next = previous;
    next[VK_MENU.0 as usize] = 0x80;
    // SAFETY: `next` 为 256 字节键盘状态表，与 GetKeyboardState 读取的格式一致。
    let _ = unsafe { SetKeyboardState(&next) };
    AltHeld { previous }
}

impl Drop for AltHeld {
    fn drop(&mut self) {
        // SAFETY: 恢复进入作用域前的线程键盘状态表。
        let _ = unsafe { SetKeyboardState(&self.previous) };
    }
}

fn send_sys_key(edit: isize, vk: u16) -> isize {
    // SAFETY: 向本测试线程创建的输入框同步发送系统按键消息。
    unsafe {
        SendMessageW(
            msg::hwnd(edit),
            WM_SYSKEYDOWN,
            Some(WPARAM(vk as usize)),
            Some(LPARAM(0)),
        )
    }
    .0
}

/// 面板因命中而隐藏、激活权移走后，线程键盘状态会被系统同步成硬件状态；
/// 再次用 SetKeyboardState 模拟 Alt 按住（见 `hold_alt`）。
fn rehold_alt() {
    let mut state = [0u8; 256];
    // SAFETY: 读取当前线程 256 字节键盘状态表。
    let _ = unsafe { GetKeyboardState(&mut state) };
    state[VK_MENU.0 as usize] = 0x80;
    // SAFETY: `state` 为 256 字节键盘状态表，与 GetKeyboardState 读取的格式一致。
    let _ = unsafe { SetKeyboardState(&state) };
}

fn send_sys_char(edit: isize, ch: char) -> isize {
    send_sys_char_with_lparam(edit, ch, 0)
}

fn send_sys_char_with_lparam(edit: isize, ch: char, lparam: isize) -> isize {
    // SAFETY: 向本测试线程创建的输入框同步发送系统字符消息。
    unsafe {
        SendMessageW(
            msg::hwnd(edit),
            WM_SYSCHAR,
            Some(WPARAM(ch as u32 as usize)),
            Some(LPARAM(lparam)),
        )
    }
    .0
}

fn send_palette(palette: &Palette, message: u32, wparam: usize, lparam: isize) {
    // SAFETY: 向本测试线程创建的面板窗口同步发送消息。
    let _ = unsafe {
        SendMessageW(
            msg::hwnd(palette.debug_hwnd()),
            message,
            Some(WPARAM(wparam)),
            Some(LPARAM(lparam)),
        )
    };
}

fn read_clipboard_text() -> Option<String> {
    // 其他进程（剪贴板历史、资源管理器等）可能短暂占用剪贴板；重试约 0.5 秒再放弃，
    // 避免并行测试下偶发读不回。
    let mut opened = false;
    for _ in 0..50 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !opened {
        return None;
    }
    let text = (|| {
        // SAFETY: 剪贴板已由本线程打开。
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32) }.ok()?;
        // SAFETY: 句柄来自 GetClipboardData，剪贴板仍处于打开状态。
        let ptr = unsafe { GlobalLock(HGLOBAL(handle.0)) };
        if ptr.is_null() {
            return None;
        }
        let units = ptr.cast::<u16>();
        let mut len = 0usize;
        // SAFETY: 剪贴板全局内存以 NUL 结尾；限制上限防止异常数据导致越界。
        unsafe {
            while len < 1_000_000 && units.add(len).read() != 0 {
                len += 1;
            }
        }
        // SAFETY: 前 len 个 UTF-16 单元已确认有效且不含 NUL。
        let slice = unsafe { std::slice::from_raw_parts(units, len) };
        let result = String::from_utf16_lossy(slice);
        // SAFETY: 与 GlobalLock 成对解锁。
        let _ = unsafe { GlobalUnlock(HGLOBAL(handle.0)) };
        Some(result)
    })();
    // SAFETY: 与 OpenClipboard 成对关闭。
    let _ = unsafe { CloseClipboard() };
    text
}

// ---- 纯逻辑 ----

#[test]
fn digit_to_index_maps_number_keys_to_slots() {
    for (index, vk) in (0x31u16..=0x39).enumerate() {
        assert_eq!(PaletteModel::digit_to_index(vk), Some(index));
    }
    assert_eq!(
        PaletteModel::digit_to_index(0x30),
        Some(9),
        "0 对应第 10 项"
    );
    assert_eq!(PaletteModel::digit_to_index(0x41), None);
    assert_eq!(PaletteModel::digit_to_index(0x20), None);
}

#[test]
fn digit_to_index_ignores_numpad_keys_for_alt_code_input() {
    for vk in 0x60u16..=0x69 {
        assert_eq!(
            PaletteModel::digit_to_index(vk),
            None,
            "小键盘数字 VK={vk:#x} 不参与 Alt+数字直选（留给 Alt 码输入）"
        );
    }
    assert_eq!(PaletteModel::digit_to_index(VK_NUMPAD2.0), None);
}

#[test]
fn select_by_digit_requires_existing_entry() {
    let windows = windows_titled(&["A", "B"]);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);
    assert_eq!(model.select_by_digit(0x32), Some(1));
    assert_eq!(model.selected, 1);
    assert_eq!(model.select_by_digit(0x33), None);
    assert_eq!(model.selected, 1, "没有第 3 项时不改变选中");
    assert_eq!(model.select_by_digit(0x30), None);
    assert_eq!(model.select_by_digit(0x41), None);
    assert_eq!(model.selected, 1);
}

#[test]
fn select_by_digit_works_with_nonempty_query() {
    let windows = windows_titled(&["A", "B", "C"]);
    let mut model = PaletteModel::new();
    model.set_query("a", &windows);
    assert!(!model.query.is_empty());
    assert_eq!(
        model.select_by_digit(0x32),
        Some(1),
        "带查询时 Alt+2 仍直选第 2 项"
    );
    assert_eq!(model.selected, 1);
}

#[test]
fn row_menu_items_follow_entry_kind_without_close_action() {
    let window_entry = entry_window(0, "甲");
    let file_entry = entry_file(r"C:\tmp", "a.txt");

    let window_items = row_menu_items(&window_entry);
    assert_eq!(
        window_items
            .iter()
            .map(|(action, label)| (*action, *label))
            .collect::<Vec<_>>(),
        vec![
            (MenuAction::SwitchWindow, "切换到该窗口"),
            (MenuAction::MinimizeWindow, "最小化"),
            (MenuAction::CopyPath, "复制路径"),
        ]
    );
    assert_eq!(
        window_items
            .iter()
            .map(|(action, _)| *action)
            .collect::<Vec<_>>(),
        WINDOW_MENU_ACTIONS.to_vec()
    );

    let file_items = row_menu_items(&file_entry);
    assert_eq!(
        file_items
            .iter()
            .map(|(action, label)| (*action, *label))
            .collect::<Vec<_>>(),
        vec![
            (MenuAction::OpenFile, "打开"),
            (MenuAction::CopyPath, "复制路径"),
            (MenuAction::LocateFile, "在资源管理器中定位"),
        ]
    );
    assert_eq!(
        file_items
            .iter()
            .map(|(action, _)| *action)
            .collect::<Vec<_>>(),
        FILE_MENU_ACTIONS.to_vec()
    );

    assert!(
        window_items
            .iter()
            .chain(file_items.iter())
            .all(|(_, label)| !label.contains("关闭")),
        "右键菜单不提供「关闭窗口」"
    );
}

#[test]
fn set_clipboard_text_round_trips_unicode() {
    let _guard = test_guard();
    let previous = read_clipboard_text();
    let sample = format!("oh-my-listary 路径测试 {}", std::process::id());
    match set_clipboard_text(&sample) {
        Ok(()) => {
            assert_eq!(read_clipboard_text().as_deref(), Some(sample.as_str()));
        }
        Err(err) if err.contains("无法打开剪贴板") => {
            eprintln!("跳过剪贴板回读：{err}");
        }
        Err(err) => panic!("写入剪贴板失败：{err}"),
    }
    if let Some(previous) = previous {
        let _ = set_clipboard_text(&previous);
    }
}

// ---- 面板窗口 ----

#[test]
fn arrow_keys_stop_at_list_ends_in_palette_window() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![
        entry_window(0, "甲"),
        entry_window(0, "乙"),
        entry_window(0, "丙"),
    ]);
    let edit = palette.debug_edit_hwnd();
    send_key(edit, VK_UP.0);
    send_key(edit, VK_UP.0);
    assert_eq!(palette.debug_selected(), 0, "第一项按 ↑ 不绕到末尾");
    send_key(edit, VK_DOWN.0);
    assert_eq!(palette.debug_selected(), 1);
    send_key(edit, VK_DOWN.0);
    send_key(edit, VK_DOWN.0);
    assert_eq!(palette.debug_selected(), 2, "最后一项按 ↓ 不绕回开头");
    palette.destroy();
}

#[test]
fn alt_digit_opens_entry_when_matching_slot_exists() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    let edit = palette.debug_edit_hwnd();
    let _alt = hold_alt();

    send_sys_key(edit, 0x32);
    assert_eq!(palette.debug_selected(), 1, "Alt+2 选中并打开第 2 项");
    assert!(
        palette.debug_status().contains("无法切换到窗口：乙"),
        "应触发第 2 项的切换动作：{}",
        palette.debug_status()
    );
    assert_eq!(palette.debug_query(), "", "Alt+数字不进入查询文本");

    send_sys_key(edit, 0x31);
    assert_eq!(palette.debug_selected(), 0, "Alt+1 打开第 1 项");
    assert!(
        palette.debug_status().contains("无法切换到窗口：甲"),
        "应触发第 1 项的切换动作：{}",
        palette.debug_status()
    );
    assert_eq!(palette.debug_query(), "");
    palette.destroy();
}

#[test]
fn alt_digit_without_matching_entry_does_nothing() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲")]);
    let edit = palette.debug_edit_hwnd();
    let _alt = hold_alt();
    send_sys_key(edit, 0x35);
    assert_eq!(palette.debug_selected(), 0, "没有第 5 项时不改变选中");
    assert_eq!(palette.debug_query(), "", "Alt+数字不进入查询文本");
    assert!(
        !palette.debug_status().contains("无法切换到窗口"),
        "没有对应项时不应触发打开动作：{}",
        palette.debug_status()
    );
    palette.destroy();
}

#[test]
fn alt_digit_selects_nth_entry_with_nonempty_query() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    let edit = palette.debug_edit_hwnd();
    palette.debug_set_query("a");
    assert_eq!(palette.debug_query(), "a");

    let _alt = hold_alt();
    send_sys_key(edit, 0x32);
    assert_eq!(
        palette.debug_selected(),
        1,
        "带查询时 Alt+2 直选当前列表第 2 项"
    );
    assert!(
        palette.debug_status().contains("无法切换到窗口：乙"),
        "带查询时 Alt+2 应触发第 2 项打开动作：{}",
        palette.debug_status()
    );
    assert_eq!(palette.debug_query(), "a", "Alt+数字不改变查询文本");
    palette.destroy();
}

fn ten_windows() -> Vec<Entry> {
    (0..10)
        .map(|index| entry_window(index as isize + 1, &format!("窗口{index}")))
        .collect()
}

#[test]
fn alt_numpad_digit_sequence_does_not_select_and_is_not_swallowed() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(ten_windows());
    let edit = palette.debug_edit_hwnd();
    let _alt = hold_alt();

    // Windows Alt 码输入：Alt+0169 逐个小键盘数字按下（WM_SYSKEYDOWN + WM_SYSCHAR），
    // 真实消息里小键盘数字的 WM_SYSCHAR lParam 不带扩展位（bit 24 = 0），不能被直选吞掉。
    let before = debug_alt_digit_swallowed();
    let forwarded_before = debug_alt_syschar_forwarded();
    for (index, (vk, ch)) in [
        (VK_NUMPAD0.0, '0'),
        (VK_NUMPAD1.0, '1'),
        (VK_NUMPAD6.0, '6'),
        (VK_NUMPAD9.0, '9'),
    ]
    .into_iter()
    .enumerate()
    {
        send_sys_key(edit, vk);
        assert_eq!(
            send_sys_char_with_lparam(edit, ch, 0),
            0,
            "小键盘 WM_SYSCHAR（bit 24 = 0）放行交回 EDIT"
        );
        assert_eq!(
            debug_alt_syschar_forwarded(),
            forwarded_before + index as u64 + 1,
            "小键盘 WM_SYSCHAR（bit 24 = 0）应原样交回 EDIT，不被面板吞掉"
        );
        assert_eq!(
            debug_alt_digit_swallowed(),
            before,
            "小键盘数字 {vk:#x} 的 SYSKEYDOWN/SYSCHAR 不被面板吞掉"
        );
        send_key(edit, vk);
    }
    assert_eq!(
        debug_alt_digit_swallowed(),
        before,
        "Alt+小键盘数字消息应原样交回 EDIT，不被面板吞掉"
    );
    assert_eq!(palette.debug_selected(), 0, "小键盘数字不移动选中项");
    assert!(
        !palette.debug_status().contains("无法切换到窗口"),
        "小键盘数字不触发打开动作：{}",
        palette.debug_status()
    );

    // 小键盘数字对应的 WM_SYSCHAR 带扩展键位（bit 24 = 1）时同样放行。
    let extended = 1isize << 24;
    send_sys_char_with_lparam(edit, '2', extended);
    assert_eq!(
        debug_alt_digit_swallowed(),
        before,
        "带扩展键位的 WM_SYSCHAR（小键盘）不被吞掉"
    );

    // Alt 码字符最终由 EDIT 收到进入查询框。
    for ch in ['0', '1', '6', '9'] {
        send_char(edit, ch);
    }
    assert_eq!(
        palette.debug_query(),
        "0169",
        "小键盘 Alt 码字符应进入查询文本（EDIT 收到），而不是被面板拦截"
    );

    // 对照：主键盘 Alt+2 命中并吞掉消息。
    palette.debug_set_query("");
    palette.debug_set_entries(ten_windows());
    send_sys_key(edit, 0x32);
    assert_eq!(palette.debug_selected(), 1, "主键盘 Alt+2 仍直选第 2 项");
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 1,
        "主键盘 Alt+数字命中时应吞掉消息"
    );
    palette.destroy();
}

#[test]
fn digit_key_types_into_query_when_query_empty() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    let edit = palette.debug_edit_hwnd();

    send_char(edit, '1');
    let query = palette.debug_query();
    assert!(
        query.contains('1'),
        "普通数字键在查询为空时应进入查询框：{query}"
    );
    assert_eq!(palette.debug_selected(), 0, "普通数字键不直选");
    assert!(
        !palette.debug_status().contains("无法切换到窗口"),
        "普通数字键不应触发打开动作：{}",
        palette.debug_status()
    );

    // 不按 Alt 的 WM_KEYDOWN 数字键同样不直选。
    send_key(edit, 0x32);
    assert_eq!(palette.debug_selected(), 0, "未按 Alt 的数字键不直选");
    assert!(!palette.debug_status().contains("无法切换到窗口"));
    palette.destroy();
}

#[test]
fn alt_digit_swallows_syschar_when_entry_exists() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(ten_windows());
    let edit = palette.debug_edit_hwnd();
    let _alt = hold_alt();
    let before = debug_alt_digit_swallowed();

    // 主键盘 Alt+2 命中后，只吞对应的下一次 WM_SYSCHAR（bit 24 = 0，真实消息形态）。
    send_sys_key(edit, 0x32);
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 1,
        "主键盘 Alt+2 命中并吞掉 SYSKEYDOWN"
    );
    // 命中后面板已隐藏，激活权移走时系统会把线程键盘状态同步成硬件状态（Alt 并非真的按住），
    // SetKeyboardState 的模拟随之失效；真实使用中 Alt 此时仍被按住，这里重新按住再发 SYSCHAR。
    rehold_alt();
    assert_eq!(
        send_sys_char(edit, '2'),
        0,
        "命中项时吞掉随后的 WM_SYSCHAR，避免 EDIT 蜂鸣"
    );
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 2,
        "命中的主键盘 Alt+数字吞掉其对应的 WM_SYSCHAR"
    );
    // 只吞一次：再来一个同字符 WM_SYSCHAR 不再被吞。
    send_sys_char(edit, '2');
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 2,
        "WM_SYSCHAR 只吞一次，后续同字符放行"
    );
    // 没有前置命中时，带扩展位（bit 24 = 1）的 WM_SYSCHAR 放行。
    let extended = 1isize << 24;
    send_sys_char_with_lparam(edit, '2', extended);
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 2,
        "带扩展键位的 WM_SYSCHAR（bit 24 = 1）不被面板吞掉"
    );
    // 没有前置命中时，小键盘 WM_SYSCHAR（bit 24 = 0）同样放行。
    send_sys_char(edit, '9');
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 2,
        "无前置命中的 WM_SYSCHAR（bit 24 = 0）不被面板吞掉"
    );
    palette.destroy();
}

#[test]
fn alt_digit_via_wm_keydown_fallback_does_not_swallow_later_syschar() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(ten_windows());
    let edit = palette.debug_edit_hwnd();
    let _alt = hold_alt();
    let before = debug_alt_digit_swallowed();

    // 个别环境 Alt+数字只发 WM_KEYDOWN：仍直选，但不会产生 WM_SYSCHAR，
    // 因此不得把后续无关的 WM_SYSCHAR 误吞。
    send_key(edit, 0x32);
    assert_eq!(
        palette.debug_selected(),
        1,
        "WM_KEYDOWN 路径的 Alt+2 仍直选第 2 项"
    );
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 1,
        "WM_KEYDOWN 路径命中时吞掉该按键"
    );
    send_sys_char(edit, '2');
    assert_eq!(
        debug_alt_digit_swallowed(),
        before + 1,
        "WM_KEYDOWN 命中不留下待吞的 WM_SYSCHAR"
    );
    palette.destroy();
}

#[test]
fn mouse_hover_selects_row_without_scrolling_or_changing_on_leave() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![
        entry_window(0, "甲"),
        entry_window(0, "乙"),
        entry_window(0, "丙"),
        entry_window(0, "丁"),
    ]);
    let (x, y) = palette.debug_row_center(2).expect("第 3 项应有行矩形");
    send_palette(&palette, WM_MOUSEMOVE, 0, lparam_xy(x, y));
    assert_eq!(palette.debug_selected(), 2, "悬停应移动选中项");
    assert_eq!(palette.debug_hovered(), Some(2));
    assert_eq!(palette.debug_first_visible_row(), 0, "悬停不滚动列表");

    send_palette(&palette, WM_MOUSEMOVE, 0, lparam_xy(4, 4));
    assert_eq!(palette.debug_hovered(), None);
    assert_eq!(palette.debug_selected(), 2, "离开列表区域不改变选中");
    palette.destroy();
}

#[test]
fn second_line_click_and_hover_hit_the_same_entry() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![
        entry_window(0, "一"),
        entry_window(0, "二"),
        entry_file(r"C:\tmp", "a.txt"),
    ]);
    let rect = palette.debug_row_rect(1).expect("第 2 行应有行矩形");
    assert!(
        rect.height() > 40,
        "默认 show_process 下窗口条目应为两行高度"
    );
    let (x, y) = (rect.left + 8, rect.bottom - 3);
    send_palette(&palette, WM_MOUSEMOVE, 0, lparam_xy(x, y));
    assert_eq!(palette.debug_selected(), 1, "悬停第二行应选中该项");
    assert_eq!(palette.debug_hovered(), Some(1));

    let file_rect = palette.debug_row_rect(2).expect("第 3 行应有行矩形");
    let (fx, fy) = (file_rect.left + 8, file_rect.bottom - 3);
    assert!(
        palette.debug_prepare_row_menu(fx, fy).is_some(),
        "右键第二行应命中同一项"
    );
    send_palette(&palette, WM_MOUSEMOVE, 0, lparam_xy(fx, fy));
    assert_eq!(palette.debug_selected(), 2, "文件条目第二行悬停应选中该项");
    palette.destroy();
}

#[test]
fn right_click_menu_selects_clicked_row_and_offers_expected_items() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_file(r"C:\tmp", "a.txt")]);

    let (wx, wy) = palette.debug_row_center(0).expect("窗口行");
    let window_items = palette.debug_prepare_row_menu(wx, wy).expect("窗口行菜单");
    assert_eq!(
        window_items,
        vec![
            (MenuAction::SwitchWindow, "切换到该窗口"),
            (MenuAction::MinimizeWindow, "最小化"),
            (MenuAction::CopyPath, "复制路径"),
        ]
    );
    assert_eq!(palette.debug_selected(), 0);

    let (fx, fy) = palette.debug_row_center(1).expect("文件行");
    let file_items = palette.debug_prepare_row_menu(fx, fy).expect("文件行菜单");
    assert_eq!(
        file_items,
        vec![
            (MenuAction::OpenFile, "打开"),
            (MenuAction::CopyPath, "复制路径"),
            (MenuAction::LocateFile, "在资源管理器中定位"),
        ]
    );
    assert_eq!(palette.debug_selected(), 1, "右键菜单先选中被右键的行");

    let header_y = palette.debug_list_top() + 2;
    assert_eq!(
        palette.debug_prepare_row_menu(wx, header_y),
        None,
        "组标题行不弹出菜单"
    );
    assert_eq!(palette.debug_selected(), 1, "非条目行不改变选中");
    assert_eq!(palette.debug_prepare_row_menu(4, 4), None);
    assert_eq!(palette.debug_selected(), 1);
    palette.destroy();
}

#[test]
fn right_click_over_non_row_area_is_ignored() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    send_palette(&palette, WM_RBUTTONUP, 0, lparam_xy(4, 4));
    assert_eq!(palette.debug_selected(), 0);
    palette.destroy();
}

#[test]
fn copy_path_menu_action_writes_entry_path_to_clipboard() {
    let _guard = test_guard();
    let previous = read_clipboard_text();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_file(r"C:\tmp\测试", "a.txt")]);
    let (x, y) = palette.debug_row_center(0).expect("文件行");
    let items = palette.debug_prepare_row_menu(x, y).expect("文件行菜单");
    assert!(
        items
            .iter()
            .any(|(action, _)| *action == MenuAction::CopyPath)
    );

    let expected = r"C:\tmp\测试\a.txt";
    match palette.debug_apply_menu_action(MenuAction::CopyPath) {
        Some(text) if text.starts_with("已复制路径：") => {
            assert_eq!(text, format!("已复制路径：{expected}"));
            assert_eq!(read_clipboard_text().as_deref(), Some(expected));
        }
        Some(text) if text.contains("无法打开剪贴板") => {
            eprintln!("跳过剪贴板校验：{text}");
        }
        other => panic!("复制路径失败：{other:?}"),
    }
    palette.destroy();
    if let Some(previous) = previous {
        let _ = set_clipboard_text(&previous);
    }
}

#[test]
fn minimize_action_on_missing_window_sets_status_and_keeps_palette() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "不存在")]);
    let (x, y) = palette.debug_row_center(0).expect("窗口行");
    let _ = palette.debug_prepare_row_menu(x, y).expect("窗口行菜单");
    palette.debug_apply_menu_action(MenuAction::MinimizeWindow);
    assert!(
        palette.debug_status().contains("无法最小化窗口：不存在"),
        "status={}",
        palette.debug_status()
    );
    assert!(!palette.debug_visible());
    palette.destroy();
}

#[test]
fn ime_composition_guard_blocks_selection_enter_and_digit_actions() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    let edit = palette.debug_edit_hwnd();

    // 本机可能没有可用的中文输入法，无法合成真实组字串；用组字状态开关驱动守卫路径。
    palette.debug_set_ime_composing(Some(true));
    assert!(palette.debug_ime_composing());

    send_key(edit, VK_DOWN.0);
    assert_eq!(palette.debug_selected(), 0, "组字期间方向键不移动选中");
    send_key(edit, VK_UP.0);
    assert_eq!(palette.debug_selected(), 0, "组字期间方向键不移动选中");
    send_key(edit, VK_RETURN.0);
    assert!(
        !palette.debug_status().contains("无法切换到窗口"),
        "组字期间 Enter 不打开选中项：{}",
        palette.debug_status()
    );

    palette.debug_set_ime_composing(Some(false));
    assert!(!palette.debug_ime_composing(), "关闭组字状态后守卫解除");
    send_key(edit, VK_DOWN.0);
    assert_eq!(palette.debug_selected(), 1, "非组字时方向键恢复");

    palette.debug_set_ime_composing(Some(true));
    let _alt = hold_alt();
    send_sys_key(edit, 0x31);
    assert!(
        !palette.debug_status().contains("无法切换到窗口"),
        "组字期间 Alt+数字不直选：{}",
        palette.debug_status()
    );
    assert_eq!(palette.debug_query(), "", "组字期间 Alt+数字不进入查询文本");
    drop(_alt);

    palette.debug_set_ime_composing(None);
    palette.destroy();
}

fn set_composition(edit: isize, text: &str) -> bool {
    // SAFETY: 查询本线程输入框的输入法上下文。
    let himc = unsafe { ImmGetContext(msg::hwnd(edit)) };
    if himc.0.is_null() {
        return false;
    }
    // 确保输入法处于打开状态，否则组字串会被忽略。
    // SAFETY: `himc` 有效。
    let _ = unsafe { windows::Win32::UI::Input::Ime::ImmSetOpenStatus(himc, true) };
    let units: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: `himc` 有效；设置组字串，不读写候选串；空串时传 None 清空组字。
    let result = if units.is_empty() {
        unsafe { ImmSetCompositionStringW(himc, SCS_SETSTR, None, 0, None, 0) }
    } else {
        unsafe {
            ImmSetCompositionStringW(
                himc,
                SCS_SETSTR,
                Some(units.as_ptr().cast()),
                (units.len() * 2) as u32,
                None,
                0,
            )
        }
    };
    // SAFETY: 与 ImmGetContext 成对释放。
    let _ = unsafe { ImmReleaseContext(msg::hwnd(edit), himc) };
    result.as_bool()
}

#[test]
#[ignore = "需要已安装并启用的中文输入法：无 IME 的机器无法合成组字串"]
fn ime_composition_detected_from_real_input_context_manually() {
    // 在装有中文输入法的机器上运行：cargo test --test panel_ops -- --ignored
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    let edit = palette.debug_edit_hwnd();

    if !set_composition(edit, "ni") || !palette.debug_ime_composing() {
        palette.destroy();
        panic!(
            "本机输入法环境不支持 ImmSetCompositionString，需人工验证：启用中文输入法后手工输入拼音并在组字期间按 Enter/方向键"
        );
    }

    send_key(edit, VK_DOWN.0);
    assert_eq!(palette.debug_selected(), 0, "组字期间方向键不移动选中");
    send_key(edit, VK_RETURN.0);
    assert!(
        !palette.debug_status().contains("无法切换到窗口"),
        "组字期间 Enter 不打开选中项：{}",
        palette.debug_status()
    );

    assert!(set_composition(edit, ""));
    assert!(!palette.debug_ime_composing(), "清空组字后守卫解除");
    send_key(edit, VK_DOWN.0);
    assert_eq!(palette.debug_selected(), 1, "清空组字后方向键恢复");
    palette.destroy();
}

fn clear_clipboard() {
    // SAFETY: 按线程打开剪贴板并清空；失败时静默返回（测试结束清理用）。
    unsafe {
        if OpenClipboard(None).is_ok() {
            let _ = EmptyClipboard();
            let _ = CloseClipboard();
        }
    }
}

/// 空消息泵：把本线程消息队列里的消息派发出去，`TrackPopupMenu` 模态循环需要它。
fn pump_messages() {
    let mut message = MSG::default();
    // SAFETY: `message` 是可写局部变量，由 PeekMessageW 填充后立即派发。
    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
        // SAFETY: `message` 刚由 PeekMessageW 填充。
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// 本进程当前可见的弹出菜单窗口（`#32768`）。
///
/// 不能用 `FindWindowW`：系统会复用/保留已隐藏的菜单窗口，可能拿到别的线程或已关闭菜单的
/// 窗口，把按键投到空处。
fn visible_popup_menu() -> Option<HWND> {
    struct Ctx {
        pid: u32,
        found: Option<isize>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` 指向 `visible_popup_menu` 栈上的 `Ctx`。
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        let mut class = [0u16; 16];
        // SAFETY: `hwnd` 由系统枚举提供，`class` 是可写缓冲区。
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        let name = String::from_utf16_lossy(&class[..len.max(0) as usize]);
        if name == "#32768" {
            let mut pid = 0u32;
            // SAFETY: 只查询窗口所属进程。
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            // SAFETY: 只查询可见性。
            if pid == ctx.pid && unsafe { IsWindowVisible(hwnd) }.as_bool() && ctx.found.is_none() {
                ctx.found = Some(hwnd.0 as isize);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        pid: std::process::id(),
        found: None,
    };
    // SAFETY: 回调只读 `Ctx`。
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM((&mut ctx as *mut Ctx) as isize));
    }
    ctx.found.map(|raw| HWND(raw as *mut _))
}

/// 距最近一次真实键鼠输入经过的毫秒数；读取失败时返回 0（视为「正在使用」）。
fn desktop_idle_ms() -> u32 {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` 是有效的 LASTINPUTINFO 变量，cbSize 已按结构大小填写。
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return 0;
    }
    // SAFETY: GetTickCount 无参数，只读取系统启动毫秒数。
    unsafe { GetTickCount() }.wrapping_sub(info.dwTime)
}

/// 把测试面板切到前台，失败时返回 `Err`。
///
/// 后台进程直接调用 `SetForegroundWindow` 会被前台锁拒绝，而 `TrackPopupMenu` 要求所有者在前台，
/// 否则菜单弹出即被系统关闭。先尝试不产生输入的方式（把本线程输入队列临时挂到当前前台线程），
/// 仍不行再按一下并松开 Alt 键：系统会把这次输入记为来自本进程，从而授予前台权限。
/// 后者是一次真实的按键注入，因此这两个用例保持 `#[ignore]`，只在空闲桌面上手工运行。
fn bring_to_foreground(hwnd: HWND) -> Result<(), String> {
    fn is_foreground(hwnd: HWND) -> bool {
        // SAFETY: 只查询当前前台窗口。
        unsafe { GetForegroundWindow() == hwnd }
    }
    fn try_attach(hwnd: HWND) {
        // SAFETY: 仅查询当前线程 id 与前台窗口所属线程 id。
        let current = unsafe { GetCurrentThreadId() };
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.is_invalid() {
            return;
        }
        let owner = unsafe { GetWindowThreadProcessId(foreground, None) };
        if owner == 0 || owner == current {
            return;
        }
        // SAFETY: 两个线程 id 都属于当前桌面的交互进程；挂接后立即解除。
        let _ = unsafe { AttachThreadInput(current, owner, true) };
        // SAFETY: `hwnd` 是本测试线程创建且仍有效的面板窗口。
        let _ = unsafe { SetForegroundWindow(hwnd) };
        let _ = unsafe { AttachThreadInput(current, owner, false) };
    }
    // SAFETY: `hwnd` 是本测试线程创建且仍有效的面板窗口。
    let _ = unsafe { SetForegroundWindow(hwnd) };
    if is_foreground(hwnd) {
        return Ok(());
    }
    try_attach(hwnd);
    if is_foreground(hwnd) {
        return Ok(());
    }
    // SAFETY: 只注入一次 Alt 按下/抬起，不移动光标。
    unsafe {
        keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_EXTENDEDKEY, 0);
        keybd_event(
            VK_MENU.0 as u8,
            0,
            KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
            0,
        );
    }
    // SAFETY: 同上。
    let switched = unsafe { SetForegroundWindow(hwnd) }.as_bool();
    if switched || is_foreground(hwnd) {
        Ok(())
    } else {
        Err("测试面板无法进入前台，右键菜单会被系统立即关闭".into())
    }
}
/// 等待真实桌面空闲（至少 2 秒没有键鼠输入），最多等 60 秒。
///
/// 弹出菜单会捕获键盘：桌面上任何真实按键都会直接把菜单关掉，驱动必然失败。
fn wait_for_idle_desktop() -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let idle = desktop_idle_ms();
        if idle >= 2000 {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "真实桌面正在使用中（空闲 {idle} ms），无法可靠驱动弹出菜单"
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// 在后台线程等待右键菜单窗口（`#32768`）弹出，再用一次真实左键点击选中第 `item_index` 项（共 `item_count` 项）。
///
/// 不用方向键加回车：菜单在真实光标处弹出，光标正停在第 0 项上；本机实测（Windows 11，5 次一致）
/// 此时方向键虽然移动高亮，回车执行的仍是光标下的那一项，`TrackPopupMenu` 返回第 0 项的 id。
/// 点击目标项与用户实际操作一致，也不依赖初始高亮状态。
fn drive_popup_menu(
    item_index: usize,
    item_count: usize,
) -> std::thread::JoinHandle<Result<(), String>> {
    std::thread::spawn(move || {
        if item_index >= item_count {
            return Err(format!("菜单下标 {item_index} 超出项数 {item_count}"));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let menu = loop {
            if let Some(hwnd) = visible_popup_menu() {
                break hwnd;
            }
            if std::time::Instant::now() >= deadline {
                return Err("右键菜单未在 5 秒内弹出".to_string());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        // SAFETY: MN_GETHMENU 只查询弹出菜单窗口的 HMENU；GetMenuItemRect 只读目标项矩形。
        let mut rect = RECT::default();
        unsafe {
            let raw = SendMessageW(menu, MN_GETHMENU, None, None).0;
            if raw == 0 {
                return Err("弹出菜单没有 HMENU".to_string());
            }
            GetMenuItemRect(
                None,
                HMENU(raw as *mut c_void),
                item_index as u32,
                &mut rect,
            )
            .map_err(|e| format!("读取第 {item_index} 个菜单项矩形失败：{e}"))?;
        }
        let x = (rect.left + rect.right) / 2;
        let y = (rect.top + rect.bottom) / 2;
        // SAFETY: 把光标移到目标项中心并注入一次真实左键点击；只作用于刚弹出的菜单。
        unsafe {
            SetCursorPos(x, y).map_err(|e| format!("移动光标到菜单项失败：{e}"))?;
            std::thread::sleep(std::time::Duration::from_millis(60));
            mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
            mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
        }
        Ok(())
    })
}

/// 向面板投递真实右键抬起消息，并在主线程泵消息直到后台线程完成菜单选择。
/// `item_index` / `item_count` 为目标菜单项的下标与菜单项总数。
fn right_click_and_choose(palette: &Palette, x: i32, y: i32, item_index: usize, item_count: usize) {
    wait_for_idle_desktop().expect("等待真实桌面空闲");
    let hwnd = msg::hwnd(palette.debug_hwnd());
    bring_to_foreground(hwnd).expect("测试面板进入前台");
    // SAFETY: 向本测试线程创建的面板窗口投递右键消息；派发时窗口过程会进入 TrackPopupMenu 模态循环。
    let _ = unsafe { PostMessageW(Some(hwnd), WM_RBUTTONUP, WPARAM(0), LPARAM(lparam_xy(x, y))) };
    let driver = drive_popup_menu(item_index, item_count);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !driver.is_finished() && std::time::Instant::now() < deadline {
        pump_messages();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let result = driver.join().expect("菜单驱动线程不应 panic");
    if let Err(message) = result {
        panic!("右键菜单自动化失败：{message}");
    }
    pump_messages();
}

/// 真实右键弹出菜单：文件行 →「复制路径」，读回剪贴板校验被右键那一行。
///
/// 需要空闲的真实桌面：会弹出真实菜单，期间若有真实鼠标/键盘输入或窗口切换，菜单会被系统
/// 关掉；因此最多重试 3 次，仍不成立即失败。
#[test]
#[ignore = "需要空闲的真实桌面：会弹出真实右键菜单"]
fn right_click_popup_copy_path_writes_clicked_row_to_clipboard() {
    let _guard = test_guard();
    // 测试会清空剪贴板：非文本格式（图片/文件列表）无法恢复，文本内容在结束时写回。
    let previous = read_clipboard_text();
    let palette = new_palette();
    palette.debug_set_entries(vec![
        entry_file(r"C:\tmp\测试", "a.txt"),
        entry_file(r"C:\tmp\测试", "b.txt"),
    ]);
    let (x, y) = palette.debug_row_center(1).expect("第二个文件行");
    let expected = r"C:\tmp\测试\b.txt";
    // 文件菜单顺序：打开(0) / 复制路径(1) / 在资源管理器中定位(2)。
    let mut actual = None;
    for _ in 0..3 {
        right_click_and_choose(&palette, x, y, 1, 3);
        actual = read_clipboard_text();
        if actual.as_deref() == Some(expected) {
            break;
        }
    }
    assert_eq!(palette.debug_selected(), 1, "右键菜单先选中被右键的那一行");
    assert_eq!(
        actual.as_deref(),
        Some(expected),
        "菜单「复制路径」应把被右键行的路径写入剪贴板"
    );
    palette.destroy();
    match previous {
        Some(text) => {
            let _ = set_clipboard_text(&text);
        }
        None => clear_clipboard(),
    }
}

unsafe extern "system" fn plain_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: 默认窗口过程处理所有消息。
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// 创建测试自用的可见顶层窗口（最小化菜单动作的目标）。
fn create_test_window(title: &str) -> HWND {
    let class_name = msg::wide(&format!("oml-panel-ops-fixture-{}", std::process::id()));
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(plain_window_proc),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    msg::register_class(&class).expect("注册测试窗口类");
    let title_wide = msg::wide(title);
    // SAFETY: 类名与标题在调用期间存活；创建可见顶层窗口。
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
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
    .expect("创建测试窗口")
}

/// 真实右键弹出菜单：窗口行 →「最小化」，目标窗口进入最小化状态。
///
/// 需要空闲的真实桌面（原因与复制路径用例相同），最多重试 3 次。
#[test]
#[ignore = "需要空闲的真实桌面：会弹出真实右键菜单"]
fn right_click_popup_minimize_iconicizes_clicked_window() {
    let _guard = test_guard();
    let target = create_test_window("oml-panel-ops-minimize");
    let palette = new_palette();
    palette.debug_set_entries(vec![
        entry_window(0, "占位"),
        entry_window(target.0 as isize, "oml-panel-ops-minimize"),
    ]);
    let (x, y) = palette.debug_row_center(1).expect("第二个窗口行");
    // 窗口菜单顺序：切换到该窗口(0) / 最小化(1) / 复制路径(2)。
    let mut iconic = false;
    for _ in 0..3 {
        right_click_and_choose(&palette, x, y, 1, 3);
        // SAFETY: `target` 由本测试创建，仍有效。
        iconic = unsafe { IsIconic(target) }.as_bool();
        if iconic {
            break;
        }
    }
    assert_eq!(palette.debug_selected(), 1, "右键菜单先选中被右键的那一行");
    assert!(iconic, "菜单「最小化」应使目标窗口进入最小化状态");
    // SAFETY: `target` 由本测试创建。
    let _ = unsafe { DestroyWindow(target) };
    palette.destroy();
}

unsafe extern "system" fn collect_explorer_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut class = [0u16; 64];
    // SAFETY: `hwnd` 由系统枚举提供，`class` 是可写缓冲区。
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    let name = String::from_utf16_lossy(&class[..len.max(0) as usize]);
    if name == "CabinetWClass" {
        // SAFETY: `lparam` 是 `explorer_windows` 传入的 `&mut Vec<isize>`。
        let list = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
        list.push(hwnd.0 as isize);
    }
    // SAFETY: 返回非零继续枚举。
    BOOL(1)
}

fn explorer_windows() -> Vec<isize> {
    let mut found: Vec<isize> = Vec::new();
    // SAFETY: 枚举顶层窗口，回调只向捕获的 Vec 追加句柄。
    unsafe {
        let _ = EnumWindows(
            Some(collect_explorer_windows),
            LPARAM((&mut found as *mut Vec<isize>) as isize),
        );
    }
    found
}

/// 人工验证：真实右键文件行 →「在资源管理器中定位」，由人点击，自动化只检测新打开的资源管理器窗口。
///
/// 人工步骤：
/// 1. 运行 `cargo test --test panel_ops -- --ignored --nocapture right_click_explorer_action_manually_explorer`；
/// 2. 60 秒内右键面板里的临时文件行，点击「在资源管理器中定位」；
/// 3. 资源管理器打开并选中该文件后用例检测到新的 `CabinetWClass` 窗口而通过。
#[test]
#[ignore = "人工验证用例：需交互桌面，由人点击右键菜单「在资源管理器中定位」后自动检测资源管理器窗口"]
fn right_click_explorer_action_manually_explorer() {
    let _guard = test_guard();
    let config = Config::default();
    let file_path = std::env::temp_dir().join(format!("oml-explorer-{}.txt", std::process::id()));
    std::fs::write(&file_path, b"x").expect("创建临时文件");
    let parent = file_path
        .parent()
        .expect("临时目录有父目录")
        .to_string_lossy()
        .to_string();
    let name = file_path
        .file_name()
        .expect("临时文件有文件名")
        .to_string_lossy()
        .to_string();
    let mut palette = new_palette();
    palette.debug_set_entries(vec![entry_file(&parent, &name)]);
    palette.show(&config);
    if !palette.debug_visible() {
        let _ = std::fs::remove_file(&file_path);
        palette.destroy();
        panic!(
            "面板无法显示，需人工验证：请在有交互桌面的机器上右键文件行并点击「在资源管理器中定位」"
        );
    }
    let before = explorer_windows();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut opened = false;
    while std::time::Instant::now() < deadline {
        pump_messages();
        if explorer_windows().iter().any(|hwnd| !before.contains(hwnd)) {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(&file_path);
    palette.destroy();
    assert!(
        opened,
        "未检测到新打开的资源管理器窗口，需人工验证：右键文件行并点击「在资源管理器中定位」"
    );
}

/// 真实右键弹出菜单：文件行 →「在资源管理器中定位」，菜单由自动化点击第 3 项驱动，
/// 检测到新的 `CabinetWClass` 窗口即通过，结束时关闭新打开的资源管理器窗口。
///
/// 需要空闲的真实桌面（原因与复制路径用例相同），最多重试 2 次。
#[test]
#[ignore = "需要空闲的真实桌面：会弹出真实右键菜单并打开资源管理器"]
fn right_click_popup_locate_opens_explorer() {
    let _guard = test_guard();
    let file_path =
        std::env::temp_dir().join(format!("oml-explorer-auto-{}.txt", std::process::id()));
    std::fs::write(&file_path, b"x").expect("创建临时文件");
    let parent = file_path
        .parent()
        .expect("临时目录有父目录")
        .to_string_lossy()
        .to_string();
    let name = file_path
        .file_name()
        .expect("临时文件有文件名")
        .to_string_lossy()
        .to_string();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_file(&parent, &name)]);
    let (x, y) = palette.debug_row_center(0).expect("文件行");
    let before = explorer_windows();
    // 文件菜单顺序：打开(0) / 复制路径(1) / 在资源管理器中定位(2)。
    let mut opened: Vec<isize> = Vec::new();
    for _ in 0..2 {
        right_click_and_choose(&palette, x, y, 2, 3);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            pump_messages();
            opened = explorer_windows()
                .into_iter()
                .filter(|hwnd| !before.contains(hwnd))
                .collect();
            if !opened.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !opened.is_empty() {
            break;
        }
    }
    assert_eq!(palette.debug_selected(), 0, "右键菜单先选中被右键的那一行");
    assert!(
        !opened.is_empty(),
        "菜单「在资源管理器中定位」应打开新的资源管理器窗口"
    );
    palette.destroy();
    for hwnd in &opened {
        // SAFETY: 只关闭本用例检测到新打开的资源管理器窗口。
        let _ = unsafe { PostMessageW(Some(msg::hwnd(*hwnd)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    let _ = std::fs::remove_file(&file_path);
}
