use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};

use oml::filesearch::{FileHit, ScoredFile};
use oml::search::Scored;
use oml::ui::model::{Entry, PaletteModel};
use oml::ui::paint::Painter;
use oml::ui::theme::theme_for;
use oml::win::window::WindowItem;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, GetDIBits, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SelectObject,
};

struct Surface {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    width: i32,
    height: i32,
}

impl Surface {
    fn new(width: i32, height: i32) -> Self {
        // SAFETY: None 请求屏幕 DC，不需要创建或显示窗口。
        let screen = unsafe { GetDC(None) };
        assert!(!screen.0.is_null());
        // SAFETY: screen 在本函数与后续绘制期间保持有效。
        let memory = unsafe { CreateCompatibleDC(Some(screen)) };
        assert!(!memory.0.is_null());
        // SAFETY: screen 有效，宽高均为正。
        let bitmap = unsafe { CreateCompatibleBitmap(screen, width, height) };
        assert!(!bitmap.0.is_null());
        // SAFETY: bitmap 与 memory 均为兼容的彩色 GDI 资源。
        let previous = unsafe { SelectObject(memory, HGDIOBJ(bitmap.0)) };
        assert!(!previous.0.is_null());
        Self {
            screen,
            memory,
            bitmap,
            previous,
            width,
            height,
        }
    }

    fn pixels_24(&mut self) -> Vec<u8> {
        // GetDIBits 要求位图未选入任何 DC。
        // SAFETY: previous 是创建 Surface 时保存的原位图。
        unsafe {
            SelectObject(self.memory, self.previous);
        }
        self.previous = HGDIOBJ(std::ptr::null_mut());
        let stride = (self.width * 3 + 3) & !3;
        let byte_len = (stride * self.height) as usize;
        let mut pixels = vec![0_u8; byte_len];
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of_val(&info.bmiHeader) as u32;
        info.bmiHeader.biWidth = self.width;
        info.bmiHeader.biHeight = self.height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 24;
        info.bmiHeader.biCompression = BI_RGB.0;
        info.bmiHeader.biSizeImage = byte_len as u32;
        // SAFETY: pixels 有 biSizeImage 字节可写空间，info 指向有效位图信息。
        let copied = unsafe {
            GetDIBits(
                self.memory,
                self.bitmap,
                0,
                self.height as u32,
                Some(pixels.as_mut_ptr().cast::<c_void>()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        assert_eq!(copied, self.height);
        pixels
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        if !self.previous.0.is_null() {
            // SAFETY: 恢复 Surface 创建前的原位图，避免删除仍在 DC 中的位图。
            unsafe {
                SelectObject(self.memory, self.previous);
            }
        }
        // SAFETY: bitmap 由本 Surface 创建且已经换出 DC。
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
        }
        // SAFETY: memory 由本 Surface 创建且只释放一次。
        unsafe {
            let _ = DeleteDC(self.memory);
        }
        // SAFETY: screen 来自 GetDC(None)，与 ReleaseDC(None, ..) 配对。
        unsafe {
            let _ = ReleaseDC(None, self.screen);
        }
    }
}

fn window(title: &str, exe_name: &str, hits: &[usize]) -> Entry {
    Entry::Window {
        item: WindowItem {
            hwnd: 1,
            title: title.to_string(),
            class_name: "Window".to_string(),
            pid: 42,
            exe_path: format!(r"C:\Apps\{exe_name}"),
            exe_name: exe_name.to_string(),
            aumid: None,
        },
        scored: Scored {
            score: 100,
            title_hits: hits.to_vec(),
            exe_hits: hits.iter().copied().take(2).collect(),
            class_hits: Vec::new(),
        },
    }
}

fn file(name: &str, parent: &str, hits: &[usize]) -> Entry {
    Entry::File {
        scored: ScoredFile {
            hit: FileHit {
                name: name.to_string(),
                parent: parent.to_string(),
                is_dir: false,
                is_drive: false,
            },
            score: 80,
            name_hits: hits.to_vec(),
        },
    }
}

fn empty_model() -> PaletteModel {
    PaletteModel {
        status: "输入以筛选窗口 · Esc 关闭".to_string(),
        ..PaletteModel::default()
    }
}

fn windows_model() -> PaletteModel {
    PaletteModel {
        query: "code".to_string(),
        entries: vec![
            window("Visual Studio Code", "Code.exe", &[0, 1]),
            window("oh-my-listary — Rust 启动器", "omlw.exe", &[0, 1]),
            window("终端 — cargo test", "WindowsTerminal.exe", &[0, 1]),
        ],
        selected: 0,
        window_count: 3,
        status: "↑↓ 选择 · Enter 切换 · Esc 关闭".to_string(),
        ..PaletteModel::default()
    }
}

fn windows_files_model() -> PaletteModel {
    PaletteModel {
        query: "oml".to_string(),
        entries: vec![
            window("oh-my-listary — 设置", "omlw.exe", &[0, 1, 2]),
            window("项目笔记 — oh-my-listary", "Code.exe", &[10, 11, 12]),
            file(
                "oh-my-listary.rs",
                r"D:\Code\Projects\oh-my-listary\src",
                &[0, 1, 2],
            ),
            file(
                "oml-design.md",
                r"D:\Code\Projects\oh-my-listary\docs",
                &[0, 1, 2],
            ),
            file("README.md", r"D:\Code\Projects\oh-my-listary", &[]),
        ],
        selected: 2,
        window_count: 2,
        status: "Everything · 5 个结果 · Ctrl+Enter 定位".to_string(),
        ..PaletteModel::default()
    }
}

fn output_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/visual")
}

fn write_bmp(path: &Path, width: i32, height: i32, pixels: &[u8]) {
    let pixel_offset = 14_u32 + 40;
    let file_size = pixel_offset + pixels.len() as u32;
    let mut bytes = Vec::with_capacity(file_size as usize);
    bytes.extend_from_slice(b"BM");
    bytes.extend_from_slice(&file_size.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&pixel_offset.to_le_bytes());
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

fn snapshot(name: &str, dpi: u32, width: i32, height: i32, model: PaletteModel) {
    snapshot_with_options(name, dpi, width, height, model, 14, true);
}

fn snapshot_with_options(
    name: &str,
    dpi: u32,
    width: i32,
    height: i32,
    model: PaletteModel,
    font_size: i32,
    show_process: bool,
) {
    let theme = theme_for(
        if name.starts_with("light") {
            "light"
        } else {
            "dark"
        },
        dpi,
        font_size,
    );
    let mut painter = Painter::new(dpi);
    painter.set_show_process(show_process);
    let keys: Vec<String> = model.entries.iter().map(|entry| entry.icon_key()).collect();
    painter.icons().prewarm_blocking(&keys);
    let mut surface = Surface::new(width, height);
    painter.paint_to_memory(surface.memory.0 as isize, width, height, &model, &theme);
    let pixels = surface.pixels_24();
    let stride = (width * 3 + 3) as usize;
    let first = [pixels[0], pixels[1], pixels[2]];
    let is_single_color = (0..height as usize).all(|y| {
        (0..width as usize).all(|x| {
            let offset = y * stride + x * 3;
            pixels[offset..offset + 3] == first
        })
    });
    assert!(!is_single_color, "{name} rendered as one color");

    let directory = output_dir();
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("{name}.bmp"));
    write_bmp(&path, width, height, &pixels);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(i32::from_le_bytes(bytes[18..22].try_into().unwrap()), width);
    assert_eq!(
        i32::from_le_bytes(bytes[22..26].try_into().unwrap()),
        height
    );
    assert_eq!(u16::from_le_bytes(bytes[28..30].try_into().unwrap()), 24);
    println!("{}", path.display());
}

#[test]
fn dark_96_empty() {
    snapshot("dark_96_empty", 96, 720, 420, empty_model());
}

#[test]
fn dark_96_windows() {
    snapshot("dark_96_windows", 96, 720, 420, windows_model());
}

#[test]
fn dark_96_windows_files_selected() {
    snapshot(
        "dark_96_windows_files_selected",
        96,
        720,
        420,
        windows_files_model(),
    );
}

#[test]
fn light_144_windows_files() {
    let mut model = windows_files_model();
    model.selected = 3;
    model.entries.push(file(
        "very-long-file-name-that-needs-an-ellipsis.md",
        r"D:\Code\Projects\oh-my-listary\a\very\deep\directory\used\to\test\truncation",
        &[0, 1, 2],
    ));
    snapshot("light_144_windows_files", 144, 1080, 630, model);
}

#[test]
fn dark_192_windows_files_notice() {
    let mut model = windows_files_model();
    model.notice = Some("无法打开文件，请检查路径".to_string());
    model.status = "Everything · 搜索完成".to_string();
    model.file_pending = true;
    snapshot("dark_192_windows_files_notice", 192, 1440, 840, model);
}

#[test]
fn dark_96_font18_windows_files() {
    snapshot_with_options(
        "dark_96_font18_windows_files",
        96,
        720,
        420,
        windows_files_model(),
        18,
        true,
    );
}

#[test]
fn dark_96_font10_windows() {
    snapshot_with_options(
        "dark_96_font10_windows",
        96,
        720,
        420,
        windows_model(),
        10,
        true,
    );
}

#[test]
fn dark_96_show_process_off_windows_files() {
    snapshot_with_options(
        "dark_96_show_process_off_windows_files",
        96,
        720,
        420,
        windows_files_model(),
        14,
        false,
    );
}

/// 真机快照：在真实面板窗口上按 96 / 144 / 192 DPI 渲染并抓取屏幕像素。
/// 截图路径：`target/visual/real_window_<dpi>.bmp`。
#[test]
#[ignore = "真机桌面快照：需要交互式桌面；cargo test --test visual_snap -- --ignored --nocapture"]
fn real_window_snapshots_96_144_192() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use oml::config::Config;
    use oml::filesearch::FileSearchWorker;
    use oml::ui::Palette;
    use oml::win::msg;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{BitBlt, SRCCOPY};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetWindowRect, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    let config = Config::default();
    let mut palette =
        Palette::new(0, &config, Arc::new(FileSearchWorker::new(0))).expect("创建真实面板窗口");
    palette.show(&config);
    let entries = windows_files_model().entries;
    for dpi in [96_u32, 144, 192] {
        palette.apply_settings_at_dpi(&config, Arc::new(FileSearchWorker::new(0)), dpi);
        palette.debug_set_entries(entries.clone());
        // 等待后台预热图标并泵送消息，让 WM_PAINT 真正绘制到窗口。
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            let mut message = MSG::default();
            // SAFETY: 只泵送本线程面板窗口的消息。
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                // SAFETY: message 来自本线程消息队列。
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut rect = RECT::default();
        // SAFETY: 读取本测试创建的可见面板窗口屏幕矩形。
        unsafe { GetWindowRect(msg::hwnd(palette.debug_hwnd()), &mut rect) }.expect("窗口矩形");
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let mut surface = Surface::new(width, height);
        // SAFETY: 从屏幕 DC 复制面板窗口区域像素到内存位图。
        unsafe {
            let _ = BitBlt(
                surface.memory,
                0,
                0,
                width,
                height,
                Some(surface.screen),
                rect.left,
                rect.top,
                SRCCOPY,
            );
        }
        let pixels = surface.pixels_24();
        let directory = output_dir();
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("real_window_{dpi}.bmp"));
        write_bmp(&path, width, height, &pixels);
        println!("{}", path.display());
    }
    palette.destroy();
}
