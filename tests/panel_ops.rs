//! 面板操作补全回归测试（P1-14）：Alt+数字直选、悬停选中、右键菜单、上下不绕回。

use std::sync::{Arc, Mutex, MutexGuard};

use oml::config::Config;
use oml::filesearch::{FileHit, FileSearchWorker, ScoredFile};
use oml::search::Scored;
use oml::ui::model::{Entry, PaletteModel};
use oml::ui::{
    FILE_MENU_ACTIONS, MenuAction, Palette, WINDOW_MENU_ACTIONS, debug_alt_digit_swallowed,
    row_menu_items, set_clipboard_text,
};
use oml::win::msg;
use oml::win::window::WindowItem;
use windows::Win32::Foundation::{HGLOBAL, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Input::Ime::{
    ImmGetContext, ImmReleaseContext, ImmSetCompositionStringW, SCS_SETSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardState, SetKeyboardState, VK_DOWN, VK_MENU, VK_NUMPAD0, VK_NUMPAD1, VK_NUMPAD2,
    VK_NUMPAD6, VK_NUMPAD9, VK_RETURN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageW, WM_CHAR, WM_KEYDOWN, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SYSCHAR, WM_SYSKEYDOWN,
};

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
    // SAFETY: 按线程打开剪贴板读取文本；失败返回 None。
    unsafe { OpenClipboard(None) }.ok()?;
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

#[test]
fn alt_numpad_digit_sequence_does_not_select_and_is_not_swallowed() {
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    let edit = palette.debug_edit_hwnd();
    let _alt = hold_alt();

    // Windows Alt 码输入：Alt+0169 逐个小键盘数字按下，不能被直选吞掉。
    let before = debug_alt_digit_swallowed();
    for vk in [VK_NUMPAD0.0, VK_NUMPAD1.0, VK_NUMPAD6.0, VK_NUMPAD9.0] {
        send_sys_key(edit, vk);
        send_key(edit, vk);
    }
    assert_eq!(
        debug_alt_digit_swallowed(),
        before,
        "Alt+小键盘数字消息应原样交回 EDIT，不被面板吞掉"
    );
    assert_eq!(palette.debug_selected(), 0, "小键盘数字不移动选中项");
    assert_eq!(palette.debug_query(), "", "小键盘数字不进入查询文本");
    assert!(
        !palette.debug_status().contains("无法切换到窗口"),
        "小键盘数字不触发打开动作：{}",
        palette.debug_status()
    );

    // 小键盘数字对应的 WM_SYSCHAR 带扩展键位（bit 24），同样放行。
    let extended = 1isize << 24;
    send_sys_char_with_lparam(edit, '2', extended);
    assert_eq!(
        debug_alt_digit_swallowed(),
        before,
        "带扩展键位的 WM_SYSCHAR（小键盘）不被吞掉"
    );

    // 对照：主键盘 Alt+2 命中并吞掉消息。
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
    palette.debug_set_entries(vec![entry_window(0, "甲"), entry_window(0, "乙")]);
    let edit = palette.debug_edit_hwnd();
    let _alt = hold_alt();
    assert_eq!(
        send_sys_char(edit, '2'),
        0,
        "命中项时吞掉 WM_SYSCHAR，避免 EDIT 蜂鸣"
    );
    let before = debug_alt_digit_swallowed();
    assert_eq!(
        send_sys_char_with_lparam(edit, '2', 1isize << 24),
        0,
        "小键盘 WM_SYSCHAR 放行交回 EDIT（DefSubclassProc 返回 0）"
    );
    assert_eq!(
        debug_alt_digit_swallowed(),
        before,
        "小键盘 WM_SYSCHAR 不被面板吞掉"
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

    if !set_composition(edit, "ni") {
        eprintln!("跳过：当前环境无法设置输入法组字串");
        palette.destroy();
        return;
    }
    assert!(palette.debug_ime_composing(), "组字串非空应判定为组字中");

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

#[test]
#[ignore = "需要交互桌面与真实鼠标：右键弹出菜单后由人点击菜单项"]
fn right_click_popup_menu_opens_and_applies_clicked_action_manually() {
    // 手工验证步骤：
    // 1. 真实显示面板，把鼠标移到任一条目行上右键；
    // 2. 确认弹出菜单文案与条目类型一致（窗口：切换到该窗口 / 最小化 / 复制路径；
    //    文件：打开 / 复制路径 / 在资源管理器中定位），且没有「关闭窗口」；
    // 3. 点击「复制路径」，确认状态栏提示「已复制路径：…」且剪贴板内容一致。
    let _guard = test_guard();
    let palette = new_palette();
    palette.debug_set_entries(vec![entry_window(0, "示例窗口")]);
    let (x, y) = palette.debug_row_center(0).expect("窗口行");
    assert!(palette.debug_prepare_row_menu(x, y).is_some());
    palette.destroy();
}
