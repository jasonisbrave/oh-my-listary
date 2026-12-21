#![cfg(windows)]

use std::sync::{Arc, Mutex};

use oml::config::Config;
use oml::ui::settings::{self, SettingsHooks};
use serde_json::json;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, CB_GETCURSEL, CB_SETCURSEL, GWL_STYLE, GetDlgItem, GetWindowLongW,
    SendMessageW, WM_COMMAND, WM_GETTEXT, WM_GETTEXTLENGTH, WS_VISIBLE,
};

#[derive(Default)]
struct Recorder {
    saves: Mutex<Vec<Config>>,
    fail_save: Mutex<Option<String>>,
    rebuilds: Mutex<usize>,
    status_calls: Mutex<usize>,
}

fn hooks() -> (SettingsHooks, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let save_recorder = recorder.clone();
    let rebuild_recorder = recorder.clone();
    let status_recorder = recorder.clone();
    (
        SettingsHooks {
            save: Arc::new(move |config| {
                if let Some(reason) = save_recorder.fail_save.lock().unwrap().clone() {
                    return Err(reason);
                }
                save_recorder.saves.lock().unwrap().push(config.clone());
                Ok(())
            }),
            rebuild_index: Arc::new(move || {
                *rebuild_recorder.rebuilds.lock().unwrap() += 1;
            }),
            index_status: Arc::new(move || {
                let mut calls = status_recorder.status_calls.lock().unwrap();
                *calls += 1;
                format!("索引状态 {}", *calls)
            }),
        },
        recorder,
    )
}

fn config() -> Config {
    Config::from_json_value(&json!({
        "hotkey": "ctrl+k", "double_ctrl": true, "double_ctrl_ms": 250,
        "topmost": false, "show_process": true, "width": 760,
        "font_size": 15, "theme": "dark", "max_results": 40,
        "file_search": {"mode": "auto", "max_results": 12, "builtin": {
            "roots": ["D:\\Docs", "D:\\Code"],
            "exclude_names": ["target", ".git"],
            "exclude_paths": ["D:\\Temp"]
        }}
    }))
}

fn item(dialog: &settings::SettingsDialog, id: i32) -> HWND {
    unsafe { GetDlgItem(Some(HWND(dialog.hwnd() as *mut std::ffi::c_void)), id) }
        .expect("控件必须存在")
}

fn text(dialog: &settings::SettingsDialog, id: i32) -> String {
    let hwnd = item(dialog, id);
    let len = unsafe { SendMessageW(hwnd, WM_GETTEXTLENGTH, None, None) }.0 as usize;
    let mut buffer = vec![0u16; len + 1];
    let copied = unsafe {
        SendMessageW(
            hwnd,
            WM_GETTEXT,
            Some(WPARAM(buffer.len())),
            Some(LPARAM(buffer.as_mut_ptr() as isize)),
        )
    }
    .0 as usize;
    String::from_utf16_lossy(&buffer[..copied])
}

fn set_text(dialog: &settings::SettingsDialog, id: i32, value: &str) {
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        SendMessageW(
            item(dialog, id),
            windows::Win32::UI::WindowsAndMessaging::WM_SETTEXT,
            None,
            Some(LPARAM(wide.as_ptr() as isize)),
        )
    };
}

fn set_check(dialog: &settings::SettingsDialog, id: i32, checked: bool) {
    unsafe {
        SendMessageW(
            item(dialog, id),
            BM_SETCHECK,
            Some(WPARAM(if checked {
                BST_CHECKED.0
            } else {
                BST_UNCHECKED.0
            } as usize)),
            None,
        )
    };
}

fn checked(dialog: &settings::SettingsDialog, id: i32) -> bool {
    unsafe { SendMessageW(item(dialog, id), BM_GETCHECK, None, None) }.0 == BST_CHECKED.0 as isize
}

fn select(dialog: &settings::SettingsDialog, id: i32, index: usize) {
    unsafe { SendMessageW(item(dialog, id), CB_SETCURSEL, Some(WPARAM(index)), None) };
    let notification = windows::Win32::UI::WindowsAndMessaging::CBN_SELCHANGE as usize;
    unsafe {
        SendMessageW(
            HWND(dialog.hwnd() as *mut std::ffi::c_void),
            WM_COMMAND,
            Some(WPARAM((notification << 16) | id as usize)),
            Some(LPARAM(item(dialog, id).0 as isize)),
        )
    };
}

fn selected(dialog: &settings::SettingsDialog, id: i32) -> usize {
    unsafe { SendMessageW(item(dialog, id), CB_GETCURSEL, None, None) }.0 as usize
}

fn click(dialog: &settings::SettingsDialog, id: i32) {
    unsafe {
        SendMessageW(
            HWND(dialog.hwnd() as *mut std::ffi::c_void),
            WM_COMMAND,
            Some(WPARAM(id as usize)),
            Some(LPARAM(item(dialog, id).0 as isize)),
        )
    };
}

fn visible_style(dialog: &settings::SettingsDialog, id: i32) -> bool {
    (unsafe { GetWindowLongW(item(dialog, id), GWL_STYLE) } as u32 & WS_VISIBLE.0) != 0
}

#[test]
fn hidden_window_creates_all_controls_and_prefills_config() {
    let (hooks, recorder) = hooks();
    let dialog =
        settings::SettingsDialog::open_with_visibility(0, &config(), hooks, false).unwrap();
    assert!(dialog.is_open());
    for id in [
        settings::IDC_HOTKEY,
        settings::IDC_DOUBLE_CTRL,
        settings::IDC_DOUBLE_CTRL_MS,
        settings::IDC_TOPMOST,
        settings::IDC_SHOW_PROCESS,
        settings::IDC_WIDTH,
        settings::IDC_FONT_SIZE,
        settings::IDC_THEME,
        settings::IDC_MAX_RESULTS,
        settings::IDC_FILE_MODE,
        settings::IDC_FILE_MAX_RESULTS,
        settings::IDC_BUILTIN_ROOTS,
        settings::IDC_BUILTIN_EXCLUDE_NAMES,
        settings::IDC_BUILTIN_EXCLUDE_PATHS,
        settings::IDC_INDEX_STATUS,
        settings::IDC_REBUILD,
        settings::IDC_SAVE_ERROR,
        settings::IDC_SAVE,
        settings::IDC_CANCEL,
    ] {
        assert!(!item(&dialog, id).is_invalid(), "控件 {id} 不存在");
    }
    assert_eq!(text(&dialog, settings::IDC_HOTKEY), "ctrl+k");
    assert_eq!(text(&dialog, settings::IDC_DOUBLE_CTRL_MS), "250");
    assert_eq!(text(&dialog, settings::IDC_WIDTH), "760");
    assert_eq!(text(&dialog, settings::IDC_FONT_SIZE), "15");
    assert_eq!(text(&dialog, settings::IDC_MAX_RESULTS), "40");
    assert_eq!(text(&dialog, settings::IDC_FILE_MAX_RESULTS), "12");
    assert_eq!(
        text(&dialog, settings::IDC_BUILTIN_ROOTS),
        "D:\\Docs\r\nD:\\Code"
    );
    assert_eq!(
        text(&dialog, settings::IDC_BUILTIN_EXCLUDE_NAMES),
        "target\r\n.git"
    );
    assert_eq!(
        text(&dialog, settings::IDC_BUILTIN_EXCLUDE_PATHS),
        "D:\\Temp"
    );
    assert!(checked(&dialog, settings::IDC_DOUBLE_CTRL));
    assert!(!checked(&dialog, settings::IDC_TOPMOST));
    assert!(checked(&dialog, settings::IDC_SHOW_PROCESS));
    assert_eq!(selected(&dialog, settings::IDC_THEME), 0);
    assert_eq!(selected(&dialog, settings::IDC_FILE_MODE), 0);
    assert_eq!(text(&dialog, settings::IDC_INDEX_STATUS), "索引状态 1");
    assert_eq!(*recorder.status_calls.lock().unwrap(), 1);
    dialog.close();
    dialog.close();
    assert!(!dialog.is_open());
}

#[test]
fn invalid_save_shows_field_error_and_does_not_call_save() {
    let (hooks, recorder) = hooks();
    let dialog =
        settings::SettingsDialog::open_with_visibility(0, &config(), hooks, false).unwrap();
    set_text(&dialog, settings::IDC_DOUBLE_CTRL_MS, "50");
    click(&dialog, settings::IDC_SAVE);
    assert!(dialog.is_open());
    assert!(recorder.saves.lock().unwrap().is_empty());
    assert!(visible_style(&dialog, settings::ERR_DOUBLE_CTRL_MS));
    assert_eq!(
        text(&dialog, settings::ERR_DOUBLE_CTRL_MS),
        "双击间隔（毫秒）必须在 100–1000 之间"
    );
}

#[test]
fn py_test_collect_reads_builtin_fields_and_validates_to_patch() {
    let (hooks, recorder) = hooks();
    let dialog =
        settings::SettingsDialog::open_with_visibility(0, &config(), hooks, false).unwrap();
    set_text(&dialog, settings::IDC_DOUBLE_CTRL_MS, "300");
    set_text(&dialog, settings::IDC_WIDTH, "900");
    set_check(&dialog, settings::IDC_TOPMOST, true);
    select(&dialog, settings::IDC_THEME, 1);
    select(&dialog, settings::IDC_FILE_MODE, 2);
    click(&dialog, settings::IDC_SAVE);
    assert!(!dialog.is_open());
    let saves = recorder.saves.lock().unwrap();
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0].double_ctrl_ms, 300);
    assert_eq!(saves[0].width, 900);
    assert!(saves[0].topmost);
    assert_eq!(saves[0].theme, "light");
    assert_eq!(saves[0].file_search.mode, "builtin");
    assert_eq!(*recorder.status_calls.lock().unwrap(), 2);
}

#[test]
fn save_error_keeps_window_open_and_shows_reason() {
    let (hooks, recorder) = hooks();
    *recorder.fail_save.lock().unwrap() = Some("配置目录不可写".into());
    let dialog =
        settings::SettingsDialog::open_with_visibility(0, &config(), hooks, false).unwrap();
    click(&dialog, settings::IDC_SAVE);
    assert!(dialog.is_open());
    assert!(visible_style(&dialog, settings::IDC_SAVE_ERROR));
    assert_eq!(text(&dialog, settings::IDC_SAVE_ERROR), "配置目录不可写");
    assert!(recorder.saves.lock().unwrap().is_empty());
}

#[test]
fn py_test_collect_maps_all_mode_labels() {
    let (hooks, _recorder) = hooks();
    let dialog =
        settings::SettingsDialog::open_with_visibility(0, &config(), hooks, false).unwrap();
    assert!(visible_style(&dialog, settings::IDC_REBUILD));
    select(&dialog, settings::IDC_FILE_MODE, 1);
    assert!(!visible_style(&dialog, settings::IDC_REBUILD));
    select(&dialog, settings::IDC_FILE_MODE, 2);
    assert!(visible_style(&dialog, settings::IDC_REBUILD));
    select(&dialog, settings::IDC_FILE_MODE, 0);
    assert!(visible_style(&dialog, settings::IDC_REBUILD));
}

#[test]
fn py_test_rebuild_button_calls_callback_and_refreshes_status() {
    let (hooks, recorder) = hooks();
    let dialog =
        settings::SettingsDialog::open_with_visibility(0, &config(), hooks, false).unwrap();
    click(&dialog, settings::IDC_REBUILD);
    assert_eq!(*recorder.rebuilds.lock().unwrap(), 1);
    assert_eq!(*recorder.status_calls.lock().unwrap(), 2);
    assert_eq!(text(&dialog, settings::IDC_INDEX_STATUS), "索引状态 2");
}

#[test]
fn cancel_closes_without_saving() {
    let (hooks, recorder) = hooks();
    let dialog =
        settings::SettingsDialog::open_with_visibility(0, &config(), hooks, false).unwrap();
    click(&dialog, settings::IDC_CANCEL);
    assert!(!dialog.is_open());
    assert!(recorder.saves.lock().unwrap().is_empty());
}

mod visual {
    use std::ffi::c_void;
    use std::fs;
    use std::path::Path;

    use super::{click, config, hooks, set_text, settings};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, FillRect, GetDC, GetDIBits, HGDIOBJ, ReleaseDC,
        SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        ShowWindow,
    };
    use windows::core::BOOL;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn PrintWindow(hwnd: HWND, hdc: windows::Win32::Graphics::Gdi::HDC, flags: u32) -> BOOL;
    }

    fn snapshot(name: &str, dpi: u32, with_errors: bool) {
        let (hooks, _) = hooks();
        let dialog =
            settings::SettingsDialog::open_for_visual_test(0, &config(), hooks, dpi).unwrap();
        if with_errors {
            set_text(&dialog, settings::IDC_DOUBLE_CTRL_MS, "50");
            set_text(&dialog, settings::IDC_WIDTH, "200");
            click(&dialog, settings::IDC_SAVE);
        }
        let hwnd = HWND(dialog.hwnd() as *mut c_void);
        let mut rect = windows::Win32::Foundation::RECT::default();
        unsafe { GetClientRect(hwnd, &mut rect) }.unwrap();
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let screen = unsafe { GetDC(None) };
        let memory = unsafe { CreateCompatibleDC(Some(screen)) };
        let bitmap = unsafe { CreateCompatibleBitmap(screen, width, height) };
        let previous = unsafe { SelectObject(memory, HGDIOBJ(bitmap.0)) };
        let brush = unsafe { CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0024_241e)) };
        unsafe { FillRect(memory, &rect, brush) };
        // 仅在被显式运行的 ignored 快照中把窗口移到屏幕外显示，桌面不会出现可见窗口。
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                -20_000,
                -20_000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .unwrap();
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNA) };
        // PW_CLIENTONLY | PW_RENDERFULLCONTENT。
        assert!(unsafe { PrintWindow(hwnd, memory, 1 | 2) }.as_bool());
        unsafe { SelectObject(memory, previous) };
        let stride = (width * 3 + 3) & !3;
        let byte_len = (stride * height) as usize;
        let mut pixels = vec![0_u8; byte_len];
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of_val(&info.bmiHeader) as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 24;
        info.bmiHeader.biCompression = BI_RGB.0;
        info.bmiHeader.biSizeImage = byte_len as u32;
        let copied = unsafe {
            GetDIBits(
                memory,
                bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr().cast::<c_void>()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        assert_eq!(copied, height);
        unsafe {
            let _ = DeleteObject(HGDIOBJ(brush.0));
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(memory);
            let _ = ReleaseDC(None, screen);
        }
        let first = [pixels[0], pixels[1], pixels[2]];
        assert!(
            pixels
                .as_chunks::<3>()
                .0
                .iter()
                .any(|pixel| pixel.as_slice() != first),
            "快照是纯色"
        );
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/visual");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("{name}.bmp"));
        write_bmp(&path, width, height, &pixels);
        println!("{}", path.display());
    }

    fn write_bmp(path: &Path, width: i32, height: i32, pixels: &[u8]) {
        let offset = 54_u32;
        let size = offset + pixels.len() as u32;
        let mut bytes = Vec::with_capacity(size as usize);
        bytes.extend_from_slice(b"BM");
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(&40_u32.to_le_bytes());
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&24_u16.to_le_bytes());
        bytes.extend_from_slice(&BI_RGB.0.to_le_bytes());
        bytes.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
        bytes.extend_from_slice(pixels);
        fs::write(path, bytes).unwrap();
    }

    #[test]
    #[ignore = "生成人工检查用 BMP，不作为常规测试执行"]
    fn settings_dark_96() {
        snapshot("settings_dark_96", 96, false);
    }

    #[test]
    #[ignore = "生成人工检查用 BMP，不作为常规测试执行"]
    fn settings_dark_144() {
        snapshot("settings_dark_144", 144, false);
    }

    #[test]
    #[ignore = "生成人工检查用 BMP，不作为常规测试执行"]
    fn settings_dark_96_errors() {
        snapshot("settings_dark_96_errors", 96, true);
    }
}
