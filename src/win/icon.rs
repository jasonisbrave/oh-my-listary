//! 窗口与文件图标提取、缓存与后台预热。
//!
//! 绘制线程只做缓存查询，未命中时画通用占位，绝不在 `WM_PAINT` 内同步提取。

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
};
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HICON, IDI_APPLICATION, LoadIconW, PostMessageW, PrivateExtractIconsW, WM_PAINT,
};
use windows::core::PCWSTR;

use crate::logging;
use crate::win::dpi;
use crate::win::handle::OwnedIcon;

/// 图标逻辑边长（96 DPI 像素），实际尺寸按 DPI 缩放。
pub const ICON_LOGICAL_SIZE: i32 = 16;
/// 缓存条目上限；达到上限后再插入新键会清空整个缓存（简单「超出即清空」策略）。
pub const MAX_ICONS: usize = 256;

/// 图标提取函数：入参为归一化键与目标像素尺寸。
pub type IconExtractor = Arc<dyn Fn(&str, i32) -> Option<OwnedIcon> + Send + Sync>;

/// 缓存查询结果；`Failed` 表示此前提取失败（负缓存），绘制时同样画通用占位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachedIcon {
    Missing,
    Failed,
    Ready(isize),
}

struct IconInner {
    entries: HashMap<String, Option<OwnedIcon>>,
    generation: u64,
    size_px: i32,
}

/// 线程安全的图标缓存；UI 线程绘制时查询，后台线程预热时写入。
pub struct IconCache {
    inner: Mutex<IconInner>,
    extractor: IconExtractor,
    prewarm_seq: AtomicU64,
}

impl std::fmt::Debug for IconCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (len, generation, size_px) = match self.inner.lock() {
            Ok(inner) => (inner.entries.len(), inner.generation, inner.size_px),
            Err(_) => (0, 0, 0),
        };
        f.debug_struct("IconCache")
            .field("len", &len)
            .field("generation", &generation)
            .field("size_px", &size_px)
            .finish()
    }
}

/// 归一化路径键：去掉首尾空白、统一反斜杠并转小写。
pub fn normalize_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// 窗口项图标键：`exe:` + 归一化小写路径。
pub fn window_icon_key(exe_path: &str) -> String {
    format!("exe:{}", normalize_path_key(exe_path))
}

/// 文件项图标键：目录固定 `dir`，普通文件为 `ext:` + 小写扩展名（含点），无扩展名为 `ext:`。
pub fn file_icon_key(is_dir: bool, name: &str) -> String {
    if is_dir {
        return "dir".to_string();
    }
    let extension = std::path::Path::new(name)
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .filter(|ext| !ext.is_empty());
    match extension {
        Some(ext) => format!("ext:.{ext}"),
        None => "ext:".to_string(),
    }
}

/// 通用应用图标（`IDI_APPLICATION` 系统共享句柄，不得 `DestroyIcon`）。
pub fn generic_application_icon() -> isize {
    // SAFETY: `IDI_APPLICATION` 是系统共享图标，只用于绘制。
    unsafe {
        LoadIconW(None, IDI_APPLICATION)
            .map(|icon| icon.0 as isize)
            .unwrap_or(0)
    }
}

impl IconCache {
    /// 使用真实 Win32 提取器创建缓存。
    pub fn new(dpi: u32) -> Self {
        Self::with_extractor(dpi, Arc::new(real_extract))
    }

    /// 使用自定义提取器创建缓存（测试注入用）。
    pub fn with_extractor(dpi: u32, extractor: IconExtractor) -> Self {
        Self {
            inner: Mutex::new(IconInner {
                entries: HashMap::new(),
                generation: 0,
                size_px: icon_size_px(dpi),
            }),
            extractor,
            prewarm_seq: AtomicU64::new(0),
        }
    }

    /// 当前目标像素尺寸（16 逻辑像素按 DPI 缩放）。
    pub fn size_px(&self) -> i32 {
        self.lock_inner().size_px
    }

    /// 当前缓存代次；DPI 变化或清空缓存时递增。
    pub fn generation(&self) -> u64 {
        self.lock_inner().generation
    }

    /// 当前缓存条目数（含负缓存）。
    pub fn len(&self) -> usize {
        self.lock_inner().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// DPI 变化时失效并更新目标尺寸；DPI 未变时保留缓存。
    pub fn set_dpi(&self, dpi: u32) -> u64 {
        let new_size = icon_size_px(dpi);
        let mut inner = self.lock_inner();
        if inner.size_px != new_size {
            inner.size_px = new_size;
            inner.generation = inner.generation.wrapping_add(1);
            inner.entries.clear();
        }
        inner.generation
    }

    /// 主动失效整个缓存并开启新代次。
    pub fn clear(&self) -> u64 {
        let mut inner = self.lock_inner();
        inner.generation = inner.generation.wrapping_add(1);
        inner.entries.clear();
        inner.generation
    }

    /// 查询缓存；不会触发提取。
    pub fn lookup(&self, key: &str) -> CachedIcon {
        let inner = self.lock_inner();
        match inner.entries.get(key) {
            None => CachedIcon::Missing,
            Some(None) => CachedIcon::Failed,
            Some(Some(icon)) => CachedIcon::Ready(icon.raw()),
        }
    }

    /// 在持有缓存锁期间使用已缓存图标句柄，避免绘制过程中被后台淘汰释放。
    pub fn with_cached<R>(&self, key: &str, f: impl FnOnce(Option<isize>) -> R) -> R {
        let inner = self.lock_inner();
        let raw = match inner.entries.get(key) {
            Some(Some(icon)) => Some(icon.raw()),
            _ => None,
        };
        f(raw)
    }

    /// 直接写入缓存（测试与预热共用）；新键超出上限时清空整个缓存。
    pub fn put(&self, key: &str, icon: Option<OwnedIcon>) {
        let mut inner = self.lock_inner();
        if !inner.entries.contains_key(key) && inner.entries.len() >= MAX_ICONS {
            inner.entries.clear();
        }
        inner.entries.insert(key.to_string(), icon);
    }

    /// 在调用线程同步提取一个键（后台预热线程与测试用）。
    ///
    /// 已缓存（包括负缓存）或代次已变化时跳过；提取在锁外执行。
    pub fn extract_into(&self, key: &str, generation: u64) {
        let size_px = {
            let inner = self.lock_inner();
            if inner.generation != generation || inner.entries.contains_key(key) {
                return;
            }
            inner.size_px
        };
        let extracted = (self.extractor)(key, size_px);
        let mut inner = self.lock_inner();
        if inner.generation != generation || inner.entries.contains_key(key) {
            return;
        }
        if inner.entries.len() >= MAX_ICONS {
            inner.entries.clear();
        }
        inner.entries.insert(key.to_string(), extracted);
    }

    /// 同步预热给定键（视觉快照等确定性场景用）。
    pub fn prewarm_blocking(&self, keys: &[String]) {
        let generation = self.generation();
        for key in keys {
            self.extract_into(key, generation);
        }
    }

    /// 在后台线程预热图标；立即返回，不阻塞调用线程。
    ///
    /// 新预热请求会使旧线程在下一个键前停止；DPI 变化（代次递增）也会让旧线程停止。
    /// 预热完成后若代次仍有效，则向 `notify_hwnd` 投递一次 `WM_PAINT`。
    pub fn prewarm_async(self: &Arc<Self>, notify_hwnd: isize, keys: Vec<String>) -> u64 {
        let sequence = self.prewarm_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let generation = self.generation();
        if keys.is_empty() {
            return sequence;
        }
        let cache = Arc::clone(self);
        let spawn = std::thread::Builder::new()
            .name("oml-icon-prewarm".to_string())
            .spawn(move || {
                for key in keys {
                    if cache.prewarm_seq.load(Ordering::SeqCst) != sequence
                        || cache.generation() != generation
                    {
                        return;
                    }
                    cache.extract_into(&key, generation);
                }
                if notify_hwnd != 0
                    && cache.generation() == generation
                    && cache.prewarm_seq.load(Ordering::SeqCst) == sequence
                {
                    // SAFETY: 只向面板窗口投递消息，不等待处理；窗口销毁后投递失败可忽略。
                    let _ = unsafe {
                        PostMessageW(
                            Some(HWND(notify_hwnd as *mut c_void)),
                            WM_PAINT,
                            WPARAM(0),
                            LPARAM(0),
                        )
                    };
                }
            });
        if let Err(err) = spawn {
            logging::warn(&format!("启动图标预热线程失败：{err}"));
        }
        sequence
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, IconInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                logging::warn("图标缓存互斥锁已中毒，继续使用内部数据");
                poisoned.into_inner()
            }
        }
    }
}

fn icon_size_px(dpi: u32) -> i32 {
    dpi::scale(ICON_LOGICAL_SIZE, dpi.max(1)).max(1)
}

/// 真实 Win32 图标提取：窗口按 exe 路径取图标，文件用 `SHGFI_USEFILEATTRIBUTES` 按扩展名/目录取图标。
/// 高 DPI 下（目标边长超过 96 DPI 的 16px）exe 走 `PrivateExtractIconsW` 按目标尺寸取源图，
/// 避免 `DrawIconEx` 放大 16px 小图标发糊；目录与扩展名图标仍用 shell 小图标回退。
fn real_extract(key: &str, size_px: i32) -> Option<OwnedIcon> {
    if let Some(path) = key.strip_prefix("exe:") {
        if size_px > ICON_LOGICAL_SIZE
            && let Some(icon) = extract_icon_at_size(path, size_px)
        {
            return Some(icon);
        }
        return shell_icon(path, FILE_ATTRIBUTE_NORMAL, SHGFI_FLAGS(0));
    }
    if key == "dir" {
        return shell_icon("folder", FILE_ATTRIBUTE_DIRECTORY, SHGFI_USEFILEATTRIBUTES);
    }
    if let Some(ext) = key.strip_prefix("ext:") {
        let fake_name = format!("file{ext}");
        return shell_icon(&fake_name, FILE_ATTRIBUTE_NORMAL, SHGFI_USEFILEATTRIBUTES);
    }
    None
}

fn extract_icon_at_size(path: &str, size_px: i32) -> Option<OwnedIcon> {
    let units: Vec<u16> = path.encode_utf16().collect();
    if units.len() >= 260 {
        return None;
    }
    let mut wide = [0u16; 260];
    wide[..units.len()].copy_from_slice(&units);
    let mut icons = [HICON::default()];
    // SAFETY: wide 是 NUL 结尾的定长缓冲；icons 是本栈有效数组；返回的 HICON 由调用方负责释放。
    let count =
        unsafe { PrivateExtractIconsW(&wide, 0, size_px, size_px, Some(&mut icons), None, 0) };
    if count == 0 || icons[0].0.is_null() {
        return None;
    }
    OwnedIcon::new(icons[0].0 as isize).ok()
}

fn shell_icon(
    path: &str,
    attributes: FILE_FLAGS_AND_ATTRIBUTES,
    extra_flags: SHGFI_FLAGS,
) -> Option<OwnedIcon> {
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut info = SHFILEINFOW::default();
    let flags = SHGFI_ICON | SHGFI_SMALLICON | extra_flags;
    // SAFETY: wide 以 NUL 结尾；info 是本栈有效结构；返回的 hIcon 由调用方负责释放。
    let result = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attributes,
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if result == 0 || info.hIcon.0.is_null() {
        return None;
    }
    OwnedIcon::new(info.hIcon.0 as isize).ok()
}
