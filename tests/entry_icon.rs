//! 图标缓存、后台预热与绘制路径回归测试。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oml::filesearch::{FileHit, ScoredFile};
use oml::search::Scored;
use oml::ui::model::{Entry, PaletteModel};
use oml::ui::paint::Painter;
use oml::ui::theme::theme_for;
use oml::win::handle::OwnedIcon;
use oml::win::icon::{
    CachedIcon, IconCache, IconExtractor, MAX_ICONS, file_icon_key, normalize_path_key,
    window_icon_key,
};
use oml::win::window::WindowItem;
use windows::Win32::Graphics::Gdi::{
    BITMAP, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetObjectW,
    HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CopyIcon, CreateWindowExW, DestroyWindow, GetIconInfo, HICON, ICONINFO, IDI_APPLICATION,
    LoadIconW, MSG, PM_REMOVE, PeekMessageW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_PAINT,
};
use windows::core::w;

fn counting_extractor(calls: Arc<AtomicUsize>, delay: Duration, result: bool) -> IconExtractor {
    Arc::new(move |_key: &str, _size_px: i32| {
        calls.fetch_add(1, Ordering::SeqCst);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if result { owned_icon_copy() } else { None }
    })
}

/// 复制一份系统共享应用图标，得到可由 `OwnedIcon` 安全销毁的自有句柄。
fn owned_icon_copy() -> Option<OwnedIcon> {
    // SAFETY: IDI_APPLICATION 为系统共享图标；CopyIcon 返回独立副本，交由 OwnedIcon 释放。
    unsafe {
        let shared = LoadIconW(None, IDI_APPLICATION).ok()?;
        let copy = CopyIcon(shared).ok()?;
        OwnedIcon::new(copy.0 as isize).ok()
    }
}

#[test]
fn path_and_window_keys_normalize_case_and_slashes() {
    assert_eq!(
        normalize_path_key("  C:/Windows/System32/NOTEPAD.EXE  "),
        r"c:\windows\system32\notepad.exe"
    );
    assert_eq!(
        window_icon_key(r"C:\Windows\Notepad.EXE"),
        window_icon_key("c:/windows/notepad.exe")
    );
    assert_eq!(window_icon_key("C:/X/App.EXE"), r"exe:c:\x\app.exe");
}

#[test]
fn file_keys_use_directory_marker_and_lowercase_extension() {
    assert_eq!(file_icon_key(true, "Anything.TXT"), "dir");
    assert_eq!(file_icon_key(false, "README.MD"), "ext:.md");
    assert_eq!(file_icon_key(false, "Photo.JPG"), "ext:.jpg");
    assert_eq!(file_icon_key(false, "Makefile"), "ext:");
    assert_eq!(file_icon_key(false, "trailing."), "ext:");
}

#[test]
fn negative_cache_prevents_repeated_extraction() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cache =
        IconCache::with_extractor(96, counting_extractor(calls.clone(), Duration::ZERO, false));
    assert_eq!(cache.lookup("ext:.missing"), CachedIcon::Missing);
    cache.prewarm_blocking(&["ext:.missing".to_string()]);
    assert_eq!(cache.lookup("ext:.missing"), CachedIcon::Failed);
    cache.prewarm_blocking(&["ext:.missing".to_string()]);
    cache.prewarm_blocking(&["ext:.missing".to_string()]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(cache.len(), 1);
}

#[test]
fn prewarm_extracts_each_unique_key_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cache =
        IconCache::with_extractor(96, counting_extractor(calls.clone(), Duration::ZERO, true));
    cache.prewarm_blocking(&[
        "ext:.a".to_string(),
        "ext:.a".to_string(),
        "ext:.b".to_string(),
    ]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(matches!(cache.lookup("ext:.a"), CachedIcon::Ready(raw) if raw != 0));
    assert!(matches!(cache.lookup("ext:.b"), CachedIcon::Ready(raw) if raw != 0));
    cache.prewarm_blocking(&["ext:.a".to_string(), "ext:.b".to_string()]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn cache_cap_clears_when_full() {
    assert_eq!(MAX_ICONS, 256);
    let cache = IconCache::with_extractor(
        96,
        counting_extractor(Arc::new(AtomicUsize::new(0)), Duration::ZERO, false),
    );
    for index in 0..MAX_ICONS {
        cache.put(&format!("ext:.{index}"), None);
    }
    assert_eq!(cache.len(), MAX_ICONS);
    assert_eq!(cache.lookup("ext:.0"), CachedIcon::Failed);
    cache.put("ext:.overflow", None);
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.lookup("ext:.0"), CachedIcon::Missing);
    assert_eq!(cache.lookup("ext:.overflow"), CachedIcon::Failed);
}

#[test]
fn dpi_change_invalidates_cache_and_rescales_size() {
    let cache = IconCache::with_extractor(
        96,
        counting_extractor(Arc::new(AtomicUsize::new(0)), Duration::ZERO, false),
    );
    assert_eq!(cache.size_px(), 16);
    cache.put("dir", None);
    let generation = cache.generation();
    assert_eq!(cache.set_dpi(144), generation + 1);
    assert_eq!(cache.size_px(), 24);
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.set_dpi(144), generation + 1);
    assert_eq!(cache.set_dpi(192), generation + 2);
    assert_eq!(cache.size_px(), 32);
}

#[test]
fn prewarm_async_returns_immediately_and_does_not_block_ui_thread() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(IconCache::with_extractor(
        96,
        counting_extractor(calls.clone(), Duration::from_millis(25), false),
    ));
    let keys: Vec<String> = (0..10).map(|index| format!("ext:.slow{index}")).collect();
    let started = Instant::now();
    let _sequence = cache.prewarm_async(0, keys);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(60),
        "prewarm_async 阻塞调用线程 {elapsed:?}"
    );
    assert_eq!(cache.len(), 0);
    let deadline = Instant::now() + Duration::from_secs(3);
    while cache.len() < 10 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(cache.len(), 10);
    assert_eq!(calls.load(Ordering::SeqCst), 10);
}

#[test]
fn prewarm_async_posts_wm_paint_when_done() {
    // SAFETY: 创建隐藏的 STATIC 消息窗口用于接收预热完成通知。
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("oml-icon-prewarm-test"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }
    .expect("创建消息窗口");
    let calls = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(IconCache::with_extractor(
        96,
        counting_extractor(calls.clone(), Duration::from_millis(5), false),
    ));
    let started = Instant::now();
    let _ = cache.prewarm_async(hwnd.0 as isize, vec!["dir".to_string()]);
    assert!(started.elapsed() < Duration::from_millis(40));
    let mut received = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !received && Instant::now() < deadline {
        let mut message = MSG::default();
        // SAFETY: 只从本线程消息队列取出投递的消息。
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_PAINT && message.hwnd == hwnd {
                received = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(received, "预热完成后未收到 WM_PAINT");
    assert_eq!(cache.lookup("dir"), CachedIcon::Failed);
    // SAFETY: 销毁本测试创建的隐藏窗口。
    let _ = unsafe { DestroyWindow(hwnd) };
}

#[test]
fn new_prewarm_cancels_previous_and_dpi_change_discards_stale_extraction() {
    let calls = Arc::new(AtomicUsize::new(0));
    let sizes = Arc::new(Mutex::new(Vec::<i32>::new()));
    let sizes_for_extractor = Arc::clone(&sizes);
    let calls_for_extractor = Arc::clone(&calls);
    let extractor: IconExtractor = Arc::new(move |_key: &str, size_px: i32| {
        calls_for_extractor.fetch_add(1, Ordering::SeqCst);
        sizes_for_extractor.lock().unwrap().push(size_px);
        std::thread::sleep(Duration::from_millis(40));
        None
    });
    let cache = Arc::new(IconCache::with_extractor(96, extractor));
    let first: Vec<String> = (0..8).map(|index| format!("ext:.old{index}")).collect();
    cache.prewarm_async(0, first);
    let _second = cache.prewarm_async(0, vec!["ext:.new".to_string()]);
    let deadline = Instant::now() + Duration::from_secs(2);
    while cache.lookup("ext:.new") == CachedIcon::Missing && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(cache.lookup("ext:.new"), CachedIcon::Failed);
    std::thread::sleep(Duration::from_millis(120));
    let after_cancel = calls.load(Ordering::SeqCst);
    assert!(
        after_cancel <= 3,
        "旧预热线程未及时停止，调用 {after_cancel} 次"
    );

    cache.set_dpi(192);
    cache.clear();
    let calls_before = calls.load(Ordering::SeqCst);
    cache.prewarm_async(0, vec!["ext:.hi".to_string()]);
    let deadline = Instant::now() + Duration::from_secs(2);
    while cache.lookup("ext:.hi") == CachedIcon::Missing && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(cache.lookup("ext:.hi"), CachedIcon::Failed);
    assert!(calls.load(Ordering::SeqCst) > calls_before);
    let recorded = sizes.lock().unwrap();
    assert_eq!(recorded.last().copied(), Some(32));
}

#[test]
fn real_extraction_covers_dir_extension_and_system_exe() {
    let cache = IconCache::new(96);
    cache.prewarm_blocking(&["dir".to_string(), "ext:.txt".to_string()]);
    assert!(matches!(cache.lookup("dir"), CachedIcon::Ready(raw) if raw != 0));
    assert!(matches!(cache.lookup("ext:.txt"), CachedIcon::Ready(raw) if raw != 0));

    let exe = std::path::Path::new(r"C:\Windows\System32\notepad.exe");
    if exe.exists() {
        let key = window_icon_key(&exe.to_string_lossy());
        cache.prewarm_blocking(std::slice::from_ref(&key));
        assert!(matches!(cache.lookup(&key), CachedIcon::Ready(raw) if raw != 0));
    }
    // 未知键返回 None 并进入负缓存，不崩溃。
    cache.prewarm_blocking(&["bogus".to_string()]);
    assert_eq!(cache.lookup("bogus"), CachedIcon::Failed);
    drop(cache);

    // 反复创建与 RAII 销毁自有图标句柄不崩溃。
    for _ in 0..64 {
        let icon = owned_icon_copy().expect("复制系统图标");
        assert_ne!(icon.raw(), 0);
    }
}

fn window_entry(title: &str, exe_path: &str, exe_name: &str) -> Entry {
    Entry::Window {
        item: WindowItem {
            hwnd: 1,
            title: title.to_string(),
            class_name: "TestWindowClass".to_string(),
            pid: 10,
            exe_path: exe_path.to_string(),
            exe_name: exe_name.to_string(),
            aumid: None,
        },
        scored: Scored::default(),
    }
}

fn file_entry(name: &str, is_dir: bool) -> Entry {
    Entry::File {
        scored: ScoredFile {
            hit: FileHit {
                name: name.to_string(),
                parent: r"C:\Users\jason\Documents".to_string(),
                is_dir,
                is_drive: false,
            },
            score: 0,
            name_hits: vec![0],
        },
    }
}

fn model_with_entries(entries: Vec<Entry>) -> PaletteModel {
    PaletteModel {
        entries,
        ..PaletteModel::default()
    }
}

struct MemDc {
    screen: HDC,
    memory: HDC,
    bitmap: HGDIOBJ,
    previous: HGDIOBJ,
}

impl MemDc {
    fn new(width: i32, height: i32) -> Self {
        // SAFETY: 获取屏幕 DC 并创建兼容内存 DC/位图用于离屏绘制。
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            let previous = SelectObject(memory, HGDIOBJ(bitmap.0));
            Self {
                screen,
                memory,
                bitmap: HGDIOBJ(bitmap.0),
                previous,
            }
        }
    }
}

impl Drop for MemDc {
    fn drop(&mut self) {
        // SAFETY: 恢复并释放本结构创建的 GDI 资源。
        unsafe {
            SelectObject(self.memory, self.previous);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.memory);
            let _ = ReleaseDC(None, self.screen);
        }
    }
}

#[test]
fn paint_never_extracts_synchronously_on_cold_cache() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(IconCache::with_extractor(
        96,
        counting_extractor(calls.clone(), Duration::from_millis(200), true),
    ));
    let mut painter = Painter::new(96);
    painter.set_icons(Arc::clone(&cache));
    let theme = theme_for("dark", 96, 14);
    let entries = vec![
        window_entry(
            "记事本 - 无标题",
            r"C:\Windows\System32\notepad.exe",
            "notepad.exe",
        ),
        file_entry("报告.txt", false),
        file_entry("文档", true),
    ];
    let model = model_with_entries(entries);
    let surface = MemDc::new(720, 420);
    let started = Instant::now();
    painter.paint_to_memory(surface.memory.0 as isize, 720, 420, &model, &theme);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(150),
        "冷缓存首次绘制被同步提取阻塞：{elapsed:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(cache.len(), 0);
}

#[test]
fn first_paint_timing_for_10_and_50_entries() {
    for count in [10_usize, 50] {
        let entries: Vec<Entry> = (0..count)
            .map(|index| {
                if index % 2 == 0 {
                    window_entry(
                        &format!("测试窗口 {index} - 长标题用于验证绘制耗时"),
                        &format!(r"C:\Windows\System32\app{index}.exe"),
                        &format!("app{index}.exe"),
                    )
                } else {
                    file_entry(&format!("文档_{index}.txt"), index % 5 == 0)
                }
            })
            .collect();
        let model = model_with_entries(entries);
        let theme = theme_for("dark", 96, 14);
        let width = 720;
        let height = 900;
        let surface = MemDc::new(width, height);
        let mut best = u128::MAX;
        let mut total = 0_u128;
        let runs = 5_u32;
        for _ in 0..runs {
            let mut painter = Painter::new(96);
            let started = Instant::now();
            painter.paint_to_memory(surface.memory.0 as isize, width, height, &model, &theme);
            let micros = started.elapsed().as_micros();
            best = best.min(micros);
            total += micros;
        }
        println!(
            "first_paint entries={count} runs={runs} best={best}us avg={}us",
            total / u128::from(runs)
        );
    }
}

/// 读取图标位图的实际像素尺寸（同时释放 GetIconInfo 创建的两个位图）。
fn icon_bitmap_size(hicon: isize) -> (i32, i32) {
    unsafe {
        let mut info = ICONINFO::default();
        GetIconInfo(HICON(hicon as *mut std::ffi::c_void), &mut info).expect("GetIconInfo 失败");
        let mut bitmap = BITMAP::default();
        let copied = GetObjectW(
            HGDIOBJ(info.hbmColor.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bitmap as *mut BITMAP as *mut std::ffi::c_void),
        );
        let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        assert!(copied > 0, "GetObjectW 读取图标位图失败");
        (bitmap.bmWidth, bitmap.bmHeight)
    }
}

/// 高 DPI 图标清晰度：144 / 192 DPI 下从 exe 提取的图标位图尺寸不小于目标边长，
/// 而不是 16px 小图标被 `DrawIconEx` 放大。
#[test]
fn high_dpi_extracts_exe_icon_at_least_target_size() {
    let key = window_icon_key(r"C:\Windows\System32\notepad.exe");
    for (dpi, target) in [(144_u32, 24_i32), (192, 32)] {
        let cache = IconCache::new(dpi);
        cache.prewarm_blocking(std::slice::from_ref(&key));
        match cache.lookup(&key) {
            CachedIcon::Ready(raw) => {
                let (width, height) = icon_bitmap_size(raw);
                println!("dpi={dpi} target={target} actual={width}x{height}");
                assert!(
                    width >= target && height >= target,
                    "dpi={dpi} 目标边长 {target}px，实际位图 {width}x{height}"
                );
            }
            CachedIcon::Missing => panic!("dpi={dpi} 预热后图标仍为 Missing"),
            CachedIcon::Failed => panic!("dpi={dpi} notepad.exe 图标提取失败"),
        }
    }
}
