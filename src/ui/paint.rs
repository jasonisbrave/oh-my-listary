//! 纯 Win32 GDI 双缓冲绘制（VISUAL lane）。

use std::borrow::Cow;
use std::ffi::c_void;
use std::sync::Arc;

use windows::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DEFAULT_GUI_FONT, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DrawTextW, ETO_CLIPPED, ExtTextOutW, FillRect, GetStockObject, GetTextExtentPoint32W,
    GetTextMetricsW, HDC, HGDIOBJ, IntersectClipRect, PAINTSTRUCT, RestoreDC, SRCCOPY, SaveDC,
    SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx, GetClientRect, HICON};
use windows::core::PCWSTR;

use crate::search::{normalize_text, normalized_char_indices};
use crate::ui::layout::{
    Layout, RowKind, entry_has_second_line, entry_icon_rect, entry_primary_text_rect,
    entry_secondary_text_rect, entry_text_rect, layout_with_process,
};
use crate::ui::model::{Entry, PaletteModel};
use crate::ui::theme::Theme;
use crate::win::geom::Rect;
use crate::win::icon::{self, IconCache};

#[derive(Debug)]
struct OffscreenBuffer {
    hdc: HDC,
    _bitmap: crate::win::handle::OwnedGdiObject,
    previous_bitmap: HGDIOBJ,
    width: i32,
    height: i32,
}

impl Drop for OffscreenBuffer {
    fn drop(&mut self) {
        if !self.previous_bitmap.0.is_null() {
            // SAFETY: hdc 仍有效，previous_bitmap 是创建缓冲区时保存的原位图。
            unsafe {
                SelectObject(self.hdc, self.previous_bitmap);
            }
        }
        // SAFETY: hdc 由 CreateCompatibleDC 创建，位图已换出，且只在此处释放一次。
        unsafe {
            let _ = DeleteDC(self.hdc);
        }
        // bitmap 字段随后由 OwnedGdiObject 释放。
    }
}

/// 面板绘制器。缓存兼容 DC 与随客户区尺寸调整的离屏位图。
#[derive(Debug)]
pub struct Painter {
    dpi: u32,
    buffer: Option<OffscreenBuffer>,
    show_process: bool,
    icons: Arc<IconCache>,
}

impl Painter {
    pub fn new(dpi: u32) -> Self {
        let dpi = dpi.max(1);
        Self {
            dpi,
            buffer: None,
            show_process: false,
            icons: Arc::new(IconCache::new(dpi)),
        }
    }

    pub fn set_show_process(&mut self, show: bool) {
        self.show_process = show;
    }

    /// 与面板共享同一份图标缓存（由状态层负责后台预热与 DPI 失效）。
    pub fn set_icons(&mut self, icons: Arc<IconCache>) {
        self.icons = icons;
    }

    pub fn icons(&self) -> Arc<IconCache> {
        Arc::clone(&self.icons)
    }

    /// WM_PAINT 入口：BeginPaint/EndPaint 成对发生，实际场景先画进离屏位图。
    pub fn paint(&mut self, hwnd: isize, model: &PaletteModel, theme: &Theme) {
        let hwnd = HWND(hwnd as *mut c_void);
        let mut paint_struct = PAINTSTRUCT::default();
        // SAFETY: hwnd 来自 PALETTE 的窗口句柄，paint_struct 指向有效可写内存。
        let hdc = unsafe { windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut paint_struct) };
        if hdc.0.is_null() {
            return;
        }
        let mut client = RECT::default();
        // SAFETY: hwnd 有效，client 指向有效可写 RECT。
        let client_result = unsafe { GetClientRect(hwnd, &mut client) };
        if client_result.is_ok() {
            self.paint_to_memory(
                hdc.0 as isize,
                client.right - client.left,
                client.bottom - client.top,
                model,
                theme,
            );
        }
        // SAFETY: 与本次成功的 BeginPaint 对应，paint_struct 尚未被修改或释放。
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &paint_struct);
        }
    }

    /// 将完整场景双缓冲绘制到任意目标 DC；供 WM_PAINT 与内存快照共用。
    pub fn paint_to_memory(
        &mut self,
        hdc: isize,
        width: i32,
        height: i32,
        model: &PaletteModel,
        theme: &Theme,
    ) {
        if hdc == 0 || width <= 0 || height <= 0 {
            return;
        }
        if self.dpi == 0 {
            self.dpi = 96;
        }
        let target = HDC(hdc as *mut c_void);
        if !self.ensure_buffer(target, width, height) {
            return;
        }
        let Some(buffer) = self.buffer.as_ref() else {
            return;
        };
        draw_scene(
            buffer.hdc,
            width,
            height,
            model,
            theme,
            self.show_process,
            &self.icons,
        );
        // SAFETY: 两个 DC 在调用期间均有效，源位图尺寸与复制区域一致。
        let _ = unsafe { BitBlt(target, 0, 0, width, height, Some(buffer.hdc), 0, 0, SRCCOPY) };
    }

    fn ensure_buffer(&mut self, target: HDC, width: i32, height: i32) -> bool {
        if self
            .buffer
            .as_ref()
            .is_some_and(|buffer| buffer.width == width && buffer.height == height)
        {
            return true;
        }
        // Drop 会先换回原位图，再释放 DC 和位图。
        self.buffer = None;
        // SAFETY: target 在调用期间有效；返回的兼容 DC 由本对象独占。
        let hdc = unsafe { CreateCompatibleDC(Some(target)) };
        if hdc.0.is_null() {
            return false;
        }
        // SAFETY: target 有效，宽高均为正；返回位图将在选入 DC 后由本对象管理。
        let bitmap = unsafe { CreateCompatibleBitmap(target, width, height) };
        if bitmap.0.is_null() {
            // SAFETY: hdc 已创建且尚未选入自建位图。
            unsafe {
                let _ = DeleteDC(hdc);
            }
            return false;
        }
        // SAFETY: bitmap 是兼容位图，hdc 是兼容内存 DC。
        let previous_bitmap = unsafe { SelectObject(hdc, HGDIOBJ(bitmap.0)) };
        if previous_bitmap.0.is_null() {
            // SAFETY: 位图未成功选入 DC，可以立即删除。
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::DeleteObject(HGDIOBJ(bitmap.0));
            }
            // SAFETY: hdc 已创建且无自建资源需要换出。
            unsafe {
                let _ = DeleteDC(hdc);
            }
            return false;
        }
        let Ok(bitmap) = crate::win::handle::OwnedGdiObject::new(bitmap.0 as isize) else {
            // 理论上只有空句柄才会失败；仍按完整资源路径清理。
            // SAFETY: 恢复创建缓冲区前的原位图。
            unsafe {
                SelectObject(hdc, previous_bitmap);
            }
            // SAFETY: 已换出位图，删除自建 DC。
            unsafe {
                let _ = DeleteDC(hdc);
            }
            return false;
        };
        self.buffer = Some(OffscreenBuffer {
            hdc,
            _bitmap: bitmap,
            previous_bitmap,
            width,
            height,
        });
        true
    }
}

fn fill_rect(hdc: HDC, rect: Rect, brush: isize) {
    if brush == 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let native = RECT::from(rect);
    // SAFETY: hdc 与画刷在调用期间有效，native 指向有效 RECT。
    unsafe {
        FillRect(
            hdc,
            &native,
            windows::Win32::Graphics::Gdi::HBRUSH(brush as *mut c_void),
        );
    }
}

fn draw_scene(
    hdc: HDC,
    width: i32,
    height: i32,
    model: &PaletteModel,
    theme: &Theme,
    show_process: bool,
    icons: &IconCache,
) {
    let panel = layout_with_process(width, height, model, theme, show_process);
    let full = Rect {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    let border = theme.border_width();
    fill_rect(hdc, full, theme.border_brush());
    fill_rect(
        hdc,
        Rect {
            left: border,
            top: border,
            right: width - border,
            bottom: height - border,
        },
        theme.background_brush(),
    );
    draw_input(hdc, &panel, model, theme);
    fill_rect(hdc, panel.list, theme.list_bg_brush());

    // SAFETY: hdc 是有效内存 DC；SaveDC 保存字体、颜色与裁剪状态。
    let saved = unsafe { SaveDC(hdc) };
    if saved != 0 {
        // SAFETY: 列表矩形来自本次布局，所有行都只允许绘制在列表内。
        unsafe {
            IntersectClipRect(
                hdc,
                panel.list.left,
                panel.list.top,
                panel.list.right,
                panel.list.bottom,
            );
        }
        for row in &panel.rows {
            match &row.kind {
                RowKind::GroupHeader { label } => draw_plain_text(
                    hdc,
                    inset_left(row.rect, theme.text_padding()),
                    label,
                    theme.group_font(),
                    theme.group_text_color(),
                    DT_LEFT,
                ),
                RowKind::Empty { message } => draw_plain_text(
                    hdc,
                    row.rect,
                    message,
                    theme.list_font(),
                    theme.secondary_text_color(),
                    DT_CENTER,
                ),
                RowKind::Entry { index } => {
                    if let Some(entry) = model.entries.get(*index) {
                        draw_entry(
                            hdc,
                            row.rect,
                            entry,
                            model.selected == *index,
                            theme,
                            show_process,
                            icons,
                        );
                    }
                }
            }
        }
        // SAFETY: saved 是本函数对同一 DC 成功调用 SaveDC 的返回值。
        unsafe {
            let _ = RestoreDC(hdc, saved);
        }
    }
    draw_status(hdc, panel.status, model, theme);
}

fn draw_input(hdc: HDC, panel: &Layout, model: &PaletteModel, theme: &Theme) {
    fill_rect(hdc, panel.input, theme.input_bg_brush());
    let accent_width = (theme.border_width() * 2).max(2);
    fill_rect(
        hdc,
        Rect {
            left: panel.input.left,
            top: panel.input.top,
            right: (panel.input.left + accent_width).min(panel.input.right),
            bottom: panel.input.bottom,
        },
        theme.accent_brush(),
    );
    let text_rect = Rect {
        left: panel.input.left + theme.text_padding(),
        top: panel.input.top,
        right: panel.input.right - theme.text_padding() / 2,
        bottom: panel.input.bottom,
    };
    if model.query.is_empty() {
        draw_plain_text(
            hdc,
            text_rect,
            "搜索窗口与文件…",
            theme.input_font(),
            theme.secondary_text_color(),
            DT_LEFT,
        );
    } else {
        draw_plain_text(
            hdc,
            text_rect,
            &model.query,
            theme.input_font(),
            COLORREF(theme.input_text_color()),
            DT_LEFT,
        );
    }
}

fn draw_entry(
    hdc: HDC,
    rect: Rect,
    entry: &Entry,
    selected: bool,
    theme: &Theme,
    show_process: bool,
    icons: &IconCache,
) {
    if selected {
        fill_rect(hdc, rect, theme.selected_bg_brush());
    }
    draw_entry_icon(hdc, entry_icon_rect(rect, theme), &entry.icon_key(), icons);
    let base_color = if selected {
        theme.selected_text_color()
    } else {
        theme.text_color()
    };
    let secondary_color = if selected {
        theme.selected_text_color()
    } else {
        theme.secondary_text_color()
    };
    let hit_color = if selected {
        theme.selected_hit_text_color()
    } else {
        theme.hit_text_color()
    };
    let (primary, secondary, primary_hits, secondary_hits): (
        Cow<'_, str>,
        Cow<'_, str>,
        Vec<usize>,
        Vec<usize>,
    ) = match entry {
        // 窗口命中是原始标题/进程名 UTF-16 码元下标，换算为规范化文本的字符下标再绘制。
        Entry::Window { item, scored } => (
            Cow::Borrowed(item.title.as_str()),
            if show_process {
                Cow::Borrowed(item.exe_name.as_str())
            } else {
                Cow::Borrowed("")
            },
            normalized_char_indices(&item.title, &scored.title_hits),
            if show_process {
                normalized_char_indices(&item.exe_name, &scored.exe_hits)
            } else {
                Vec::new()
            },
        ),
        // 文件 `name_hits` 已是规范化名字文本中的字符下标；第二行始终显示完整路径。
        Entry::File { scored } => (
            Cow::Borrowed(scored.hit.name.as_str()),
            Cow::Owned(crate::launcher::full_path(&scored.hit)),
            scored.name_hits.clone(),
            Vec::new(),
        ),
    };
    let two_line = entry_has_second_line(entry, show_process);
    let primary_rect = if two_line {
        entry_primary_text_rect(rect, theme)
    } else {
        entry_text_rect(rect, theme)
    };
    if primary_rect.width() <= 0 || primary_rect.height() <= 0 {
        return;
    }
    draw_highlighted_text(
        hdc,
        primary_rect,
        &primary,
        &primary_hits,
        theme.list_font(),
        base_color,
        hit_color,
    );
    if !two_line {
        return;
    }
    let secondary_rect = entry_secondary_text_rect(rect, theme);
    if secondary_rect.width() <= 0 || secondary_rect.height() <= 0 {
        return;
    }
    if secondary_hits.is_empty() {
        let normalized_secondary = normalize_text(&secondary);
        draw_plain_text(
            hdc,
            secondary_rect,
            &normalized_secondary,
            theme.secondary_font(),
            secondary_color,
            DT_LEFT,
        );
    } else {
        draw_highlighted_text(
            hdc,
            secondary_rect,
            &secondary,
            &secondary_hits,
            theme.secondary_font(),
            secondary_color,
            hit_color,
        );
    }
}

/// 绘制条目图标；缓存未命中或负缓存时画 `IDI_APPLICATION` 占位，绝不在此同步提取。
fn draw_entry_icon(hdc: HDC, rect: Rect, key: &str, icons: &IconCache) {
    if rect.width() <= 0 || rect.height() <= 0 {
        return;
    }
    icons.with_cached(key, |cached| {
        let raw = cached.unwrap_or_else(icon::generic_application_icon);
        if raw == 0 {
            return;
        }
        // SAFETY: raw 为有效图标句柄（缓存持有的自有图标或系统共享图标），hdc 有效；只读绘制。
        let _ = unsafe {
            DrawIconEx(
                hdc,
                rect.left,
                rect.top,
                HICON(raw as *mut c_void),
                rect.width(),
                rect.height(),
                0,
                None,
                DI_NORMAL,
            )
        };
    });
}

fn draw_status(hdc: HDC, rect: Rect, model: &PaletteModel, theme: &Theme) {
    let notice = model.notice.as_deref().unwrap_or("");
    let notice_width = if notice.is_empty() {
        0
    } else {
        measure_with_font(hdc, theme.status_font(), notice).min(rect.width() / 2)
    };
    let status_rect = Rect {
        right: if notice_width > 0 {
            rect.right - notice_width - theme.text_gap()
        } else {
            rect.right
        },
        ..rect
    };
    draw_plain_text(
        hdc,
        status_rect,
        &model.status,
        theme.status_font(),
        theme.secondary_text_color(),
        DT_LEFT,
    );
    if notice_width > 0 {
        draw_plain_text(
            hdc,
            Rect {
                left: rect.right - notice_width,
                ..rect
            },
            notice,
            theme.status_font(),
            theme.notice_text_color(),
            DT_RIGHT,
        );
    }
}

fn inset_left(rect: Rect, amount: i32) -> Rect {
    Rect {
        left: (rect.left + amount).min(rect.right),
        ..rect
    }
}

fn select_font(hdc: HDC, font: isize) {
    let object = if font == 0 {
        // SAFETY: DEFAULT_GUI_FONT 请求系统拥有的库存对象，不需要释放。
        unsafe { GetStockObject(DEFAULT_GUI_FONT) }
    } else {
        HGDIOBJ(font as *mut c_void)
    };
    // SAFETY: object 是 Theme 存活期间有效的 HFONT 或库存字体。
    unsafe {
        SelectObject(hdc, object);
    }
}

fn measure_with_font(hdc: HDC, font: isize, text: &str) -> i32 {
    // SAFETY: hdc 有效，保存的字体状态会在返回前恢复。
    let saved = unsafe { SaveDC(hdc) };
    if saved == 0 {
        return 0;
    }
    select_font(hdc, font);
    let width = text_width(hdc, text);
    // SAFETY: saved 来自同一 DC 上成功的 SaveDC。
    unsafe {
        let _ = RestoreDC(hdc, saved);
    }
    width
}

fn text_width(hdc: HDC, text: &str) -> i32 {
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return 0;
    }
    let mut size = SIZE::default();
    // SAFETY: wide 在调用期间有效，size 指向可写 SIZE。
    let result = unsafe { GetTextExtentPoint32W(hdc, &wide, &mut size) };
    if result.as_bool() { size.cx } else { 0 }
}

fn ellipsize(hdc: HDC, text: &str, max_width: i32) -> String {
    if max_width <= 0 {
        return String::new();
    }
    if text_width(hdc, text) <= max_width {
        return text.to_string();
    }
    const ELLIPSIS: &str = "…";
    let ellipsis_width = text_width(hdc, ELLIPSIS);
    if ellipsis_width > max_width {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut low = 0_usize;
    let mut high = chars.len();
    while low < high {
        let middle = (low + high).div_ceil(2);
        let candidate: String = chars[..middle].iter().collect();
        if text_width(hdc, &(candidate + ELLIPSIS)) <= max_width {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let mut fitted: String = chars[..low].iter().collect();
    fitted.push_str(ELLIPSIS);
    fitted
}

#[allow(clippy::too_many_arguments)]
fn draw_highlighted_text(
    hdc: HDC,
    rect: Rect,
    text: &str,
    hits: &[usize],
    font: isize,
    color: COLORREF,
    hit_color: COLORREF,
) {
    if rect.width() <= 0 || rect.height() <= 0 {
        return;
    }
    let normalized = normalize_text(text);
    // SAFETY: hdc 有效，SaveDC 保存后续修改的字体、文字色与裁剪区域。
    let saved = unsafe { SaveDC(hdc) };
    if saved == 0 {
        return;
    }
    select_font(hdc, font);
    // SAFETY: GDI 文字背景模式常量，无附加条件。
    unsafe {
        SetBkMode(hdc, TRANSPARENT);
    }
    // SAFETY: rect 是有效绘制范围，调用只收窄当前裁剪区域。
    unsafe {
        IntersectClipRect(hdc, rect.left, rect.top, rect.right, rect.bottom);
    }
    let fitted = ellipsize(hdc, &normalized, rect.width());
    let chars: Vec<char> = fitted.chars().collect();
    let mut metrics = TEXTMETRICW::default();
    // SAFETY: metrics 指向有效可写结构，当前 DC 已选中列表字体。
    unsafe {
        let _ = GetTextMetricsW(hdc, &mut metrics);
    }
    let y = rect.top + (rect.height() - metrics.tmHeight).max(0) / 2;
    let clip = RECT::from(rect);
    let mut x = rect.left;
    let mut start = 0_usize;
    while start < chars.len() {
        let highlighted = hits.contains(&start);
        let mut end = start + 1;
        while end < chars.len() && hits.contains(&end) == highlighted {
            end += 1;
        }
        let segment: String = chars[start..end].iter().collect();
        let wide: Vec<u16> = segment.encode_utf16().collect();
        // SAFETY: 当前文字色由有效 COLORREF 构造，无指针参数。
        unsafe {
            SetTextColor(hdc, if highlighted { hit_color } else { color });
        }
        // SAFETY: wide 在调用期间有效，显式长度不包含任何额外读取；clip 限制输出范围。
        unsafe {
            let _ = ExtTextOutW(
                hdc,
                x,
                y,
                ETO_CLIPPED,
                Some(&clip),
                PCWSTR(wide.as_ptr()),
                wide.len() as u32,
                None,
            );
        }
        x += text_width(hdc, &segment);
        start = end;
    }
    // SAFETY: saved 来自本函数对同一 DC 的成功 SaveDC。
    unsafe {
        let _ = RestoreDC(hdc, saved);
    }
}

fn draw_plain_text(
    hdc: HDC,
    rect: Rect,
    text: &str,
    font: isize,
    color: COLORREF,
    alignment: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    if text.is_empty() || rect.width() <= 0 || rect.height() <= 0 {
        return;
    }
    // SAFETY: hdc 有效，SaveDC 保存后续修改的字体、文字色与背景模式。
    let saved = unsafe { SaveDC(hdc) };
    if saved == 0 {
        return;
    }
    select_font(hdc, font);
    // SAFETY: 设置有效文字颜色，无指针参数。
    unsafe {
        SetTextColor(hdc, color);
    }
    // SAFETY: 文字背景设为透明，避免覆盖选中行与列表底色。
    unsafe {
        SetBkMode(hdc, TRANSPARENT);
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut native = RECT::from(rect);
    // SAFETY: wide 与 native 均在调用期间有效，且内容以显式 slice 长度传入。
    unsafe {
        DrawTextW(
            hdc,
            &mut wide,
            &mut native,
            alignment | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }
    // SAFETY: saved 来自本函数对同一 DC 的成功 SaveDC。
    unsafe {
        let _ = RestoreDC(hdc, saved);
    }
}
