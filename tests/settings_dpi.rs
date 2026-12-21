#![cfg(windows)]

use std::ffi::c_void;
use std::sync::Mutex;

use oml::config::Config;
use oml::ui::settings::{self, SettingsHooks};
use serde_json::json;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetDlgCtrlID, GetScrollInfo, GetWindowRect, SB_LINEDOWN, SB_VERT, SCROLLINFO,
    SIF_POS, SendMessageW, WM_DPICHANGED, WM_VSCROLL,
};
use windows::core::BOOL;

/// 真实窗口用例串行执行，避免多个窗口同时显示、抓取时互相干扰。
static DESKTOP_LOCK: Mutex<()> = Mutex::new(());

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

fn hwnd(dialog: &settings::SettingsDialog) -> HWND {
    HWND(dialog.hwnd() as *mut c_void)
}

fn window_rect(dialog: &settings::SettingsDialog) -> RECT {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd(dialog), &mut rect) }.expect("必须能读取窗口矩形");
    rect
}

fn scroll_pos(dialog: &settings::SettingsDialog) -> i32 {
    let mut info = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_POS,
        ..Default::default()
    };
    let _ = unsafe { GetScrollInfo(hwnd(dialog), SB_VERT, &mut info) };
    info.nPos
}

unsafe extern "system" fn collect_child(child: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam 是 child_rects 传入的 Vec 指针，回调在 EnumChildWindows 期间同步执行。
    let list = unsafe { &mut *(lparam.0 as *mut Vec<(i32, RECT)>) };
    let id = unsafe { GetDlgCtrlID(child) };
    let mut rect = RECT::default();
    unsafe { GetWindowRect(child, &mut rect) }.ok();
    list.push((id, rect));
    BOOL(1)
}

/// 枚举所有子控件，返回相对父窗口左上角的矩形，按控件 id 排序。
fn child_rects(dialog: &settings::SettingsDialog) -> Vec<(i32, RECT)> {
    let parent = hwnd(dialog);
    let parent_rect = window_rect(dialog);
    let mut list: Vec<(i32, RECT)> = Vec::new();
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(collect_child),
            LPARAM((&raw mut list) as isize),
        );
    }
    for (_, rect) in &mut list {
        rect.left -= parent_rect.left;
        rect.top -= parent_rect.top;
        rect.right -= parent_rect.left;
        rect.bottom -= parent_rect.top;
    }
    list.sort_by_key(|(id, _)| *id);
    list
}

fn send_dpi_change(dialog: &settings::SettingsDialog, dpi: u16, suggested: &RECT) -> LRESULT {
    let wparam = usize::from(dpi) | (usize::from(dpi) << 16);
    unsafe {
        SendMessageW(
            hwnd(dialog),
            WM_DPICHANGED,
            Some(WPARAM(wparam)),
            Some(LPARAM(suggested as *const RECT as isize)),
        )
    }
}

#[test]
fn dpi_from_wparam_reads_low_word() {
    assert_eq!(settings::dpi_from_wparam(0), 0);
    assert_eq!(settings::dpi_from_wparam(96 | (96 << 16)), 96);
    assert_eq!(settings::dpi_from_wparam(144 | (144 << 16)), 144);
    assert_eq!(settings::dpi_from_wparam((168 << 16) | 120), 120);
    assert_eq!(settings::dpi_from_wparam(usize::MAX & !0xffff), 0);
}

#[test]
#[ignore = "需要在真实桌面创建设置窗口"]
fn dpi_change_relayouts_like_direct_open() {
    let _desktop = DESKTOP_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // 直接以 144 DPI 打开的基准窗口。其窗口矩形就是同一个逻辑尺寸在 144 DPI 下的
    // 外框尺寸，用它作为 96 → 144 的建议矩形（相当于系统建议的 1.5 倍外框）。
    let direct =
        settings::SettingsDialog::open_for_visual_test(0, &config(), SettingsHooks::noop(), 144)
            .expect("直接以 144 DPI 打开设置窗口失败");
    assert_eq!(direct.dpi(), 144);
    let suggested = window_rect(&direct);
    let direct_children = child_rects(&direct);
    assert!(
        !direct_children.is_empty(),
        "直接 144 DPI 窗口中未枚举到任何子控件，无法比较布局"
    );

    let dialog =
        settings::SettingsDialog::open_for_visual_test(0, &config(), SettingsHooks::noop(), 96)
            .expect("以 96 DPI 打开设置窗口失败");
    assert_eq!(dialog.dpi(), 96);

    // 先把滚动条滚到非零位置，验证切换 DPI 后归零。
    for _ in 0..20 {
        unsafe {
            SendMessageW(
                hwnd(&dialog),
                WM_VSCROLL,
                Some(WPARAM(SB_LINEDOWN.0 as usize)),
                None,
            )
        };
    }
    let before_children = child_rects(&dialog);
    let before_scroll = scroll_pos(&dialog);
    println!(
        "96 DPI 窗口矩形 {:?}，滚动前 nPos={before_scroll}，子控件数 {}",
        window_rect(&dialog),
        before_children.len()
    );
    assert!(before_scroll > 0, "滚动后 nPos 应大于 0，才能验证归零");

    send_dpi_change(&dialog, 144, &suggested);

    assert_eq!(dialog.dpi(), 144, "state.dpi 应更新为 144");
    let after_rect = window_rect(&dialog);
    assert_eq!(after_rect, suggested, "切换 DPI 后窗口矩形应等于建议矩形");
    assert_eq!(scroll_pos(&dialog), 0, "切换 DPI 后滚动位置应归零");

    let changed_children = child_rects(&dialog);
    let mut mismatches = Vec::new();
    let mut checked = 0_usize;
    for (id, direct_rect) in &direct_children {
        let Some((_, changed_rect)) = changed_children.iter().find(|(other, _)| other == id) else {
            mismatches.push(format!("控件 {id}：合成切换后缺失"));
            continue;
        };
        let delta = [
            changed_rect.left - direct_rect.left,
            changed_rect.top - direct_rect.top,
            changed_rect.right - direct_rect.right,
            changed_rect.bottom - direct_rect.bottom,
        ];
        checked += 1;
        if delta.iter().any(|value| value.abs() > 1) {
            mismatches.push(format!(
                "控件 {id}：直接 144={direct_rect:?}，合成切换={changed_rect:?}，差值={delta:?}"
            ));
        }
    }
    for (id, _) in &changed_children {
        if !direct_children.iter().any(|(other, _)| other == id) {
            mismatches.push(format!("控件 {id}：直接 144 窗口中不存在"));
        }
    }
    println!(
        "子控件对比：直接 144 共 {} 个，合成切换共 {} 个，逐项比对 {checked} 个，不一致 {} 个",
        direct_children.len(),
        changed_children.len(),
        mismatches.len()
    );
    for line in &mismatches {
        println!("不一致：{line}");
    }
    assert_eq!(
        checked,
        direct_children.len(),
        "应逐个比对直接 144 窗口中的全部子控件"
    );
    assert!(
        mismatches.is_empty(),
        "子控件矩形与直接 144 DPI 打开不一致：{}",
        mismatches.join("；")
    );
}

#[cfg(test)]
mod visual {
    use std::ffi::c_void;

    use super::{DESKTOP_LOCK, config, hwnd, send_dpi_change, settings, window_rect};
    use oml::ui::settings::SettingsHooks;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, FillRect, GetDC, GetDIBits, HDC, HGDIOBJ,
        ReleaseDC, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetClientRect, MSG, PM_REMOVE, PeekMessageW, SW_SHOWNA, SWP_NOACTIVATE,
        SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, TranslateMessage,
    };
    use windows::core::BOOL;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn PrintWindow(hwnd: HWND, hdc: HDC, flags: u32) -> BOOL;
    }

    /// 与 tests/settings_ui.rs 的快照路径一致：移到屏幕外显示后 PrintWindow 抓客户区像素。
    fn capture_client(dialog: &settings::SettingsDialog) -> (i32, i32, Vec<u8>) {
        let hwnd = hwnd(dialog);
        let mut rect = RECT::default();
        unsafe { GetClientRect(hwnd, &mut rect) }.unwrap();
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let screen = unsafe { GetDC(None) };
        let memory = unsafe { CreateCompatibleDC(Some(screen)) };
        let bitmap = unsafe { CreateCompatibleBitmap(screen, width, height) };
        let previous = unsafe { SelectObject(memory, HGDIOBJ(bitmap.0)) };
        let brush = unsafe { CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0024_241e)) };
        unsafe { FillRect(memory, &rect, brush) };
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
        // 先把显示后的排队消息（WM_PAINT/WM_SIZE 等）处理掉，再抓取内容。
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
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
        (width, height, pixels)
    }

    fn write_bmp(path: &std::path::Path, width: i32, height: i32, pixels: &[u8]) {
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
        std::fs::write(path, bytes).unwrap();
    }

    fn color_stats(pixels: &[u8]) -> (usize, usize) {
        use std::collections::HashSet;
        let mut colors = HashSet::new();
        let mut non_bg = 0_usize;
        for pixel in pixels.as_chunks::<3>().0 {
            colors.insert(pixel);
            if *pixel != [0x1e, 0x1e, 0x24] && *pixel != [0x1e, 0x24, 0x24] {
                non_bg += 1;
            }
        }
        (colors.len(), non_bg)
    }

    #[test]
    #[ignore = "需要在真实桌面创建设置窗口"]
    fn dpi_change_snapshot_matches_direct_144() {
        let _desktop = DESKTOP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let direct = settings::SettingsDialog::open_for_visual_test(
            0,
            &config(),
            SettingsHooks::noop(),
            144,
        )
        .expect("直接以 144 DPI 打开设置窗口失败");
        let suggested = window_rect(&direct);

        let dialog =
            settings::SettingsDialog::open_for_visual_test(0, &config(), SettingsHooks::noop(), 96)
                .expect("以 96 DPI 打开设置窗口失败");
        send_dpi_change(&dialog, 144, &suggested);

        let (direct_width, direct_height, direct_pixels) = capture_client(&direct);
        let (changed_width, changed_height, changed_pixels) = capture_client(&dialog);
        println!(
            "快照尺寸：直接 144 = {direct_width}x{direct_height}，96→合成 144 = {changed_width}x{changed_height}"
        );
        assert_eq!(
            (direct_width, direct_height),
            (changed_width, changed_height),
            "两张快照客户区尺寸应一致"
        );

        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/visual");
        std::fs::create_dir_all(&directory).unwrap();
        let direct_path = directory.join("settings_dpi_direct_144.bmp");
        let changed_path = directory.join("settings_dpi_synth_144.bmp");
        write_bmp(&direct_path, direct_width, direct_height, &direct_pixels);
        write_bmp(
            &changed_path,
            changed_width,
            changed_height,
            &changed_pixels,
        );
        println!(
            "快照：{}；{}",
            direct_path.display(),
            changed_path.display()
        );
        let direct_stats = color_stats(&direct_pixels);
        let changed_stats = color_stats(&changed_pixels);
        println!("颜色统计：直接 144 = {direct_stats:?}，合成 144 = {changed_stats:?}");
        // PrintWindow 可能返回 true 却抓到全黑/空白图；两张图都空白时 diff_pixels == 0 会空通过。
        assert!(
            direct_stats.1 > 1000 && direct_stats.0 > 4,
            "直接 144 快照疑似空白或抓取失败（颜色数, 非背景像素数）={direct_stats:?}"
        );
        assert!(
            changed_stats.1 > 1000 && changed_stats.0 > 4,
            "合成 144 快照疑似空白或抓取失败（颜色数, 非背景像素数）={changed_stats:?}"
        );

        let mut diff_pixels = 0_usize;
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = -1_i32;
        let mut max_y = -1_i32;
        for y in 0..direct_height {
            for x in 0..direct_width {
                let offset = ((y * direct_width + x) * 3) as usize;
                if direct_pixels[offset..offset + 3] != changed_pixels[offset..offset + 3] {
                    diff_pixels += 1;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if diff_pixels == 0 {
            println!("像素对比：两张快照完全一致（0 个差异像素）");
        } else {
            println!(
                "像素对比：差异 {diff_pixels} 个像素，范围 x={min_x}..={max_x}, y={min_y}..={max_y}"
            );
        }
        assert_eq!(
            diff_pixels, 0,
            "96→合成 144 与直接 144 的像素快照应完全一致"
        );
    }
}
