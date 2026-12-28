//! 主题、字体与 DPI 度量（VISUAL lane）。

use windows::Win32::Foundation::COLORREF;
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, FF_SWISS, FW_NORMAL, OUT_DEFAULT_PRECIS,
};
use windows::core::PCWSTR;

use crate::win::dpi;
use crate::win::handle::OwnedGdiObject;
use crate::win::msg::wide;

const FONT_FACE: &str = "Microsoft YaHei UI";
const INPUT_FONT_SIZE: i32 = 14;
const LIST_FONT_SIZE: i32 = 11;
const SECONDARY_FONT_SIZE: i32 = 9;
const GROUP_FONT_SIZE: i32 = 9;
const STATUS_FONT_SIZE: i32 = 9;
/// 行高 = 字号像素 + 行距余量（96 DPI 逻辑像素）。
const LINE_HEIGHT_EXTRA: i32 = 5;
const ENTRY_PADDING_Y: i32 = 10;
const ENTRY_LINE_GAP: i32 = 2;
const ICON_SIZE: i32 = 16;
const ICON_GAP: i32 = 8;

/// 将 sRGB 的 `0xRRGGBB` 转为 GDI 的 `0x00BBGGRR`。
const fn rgb(hex: u32) -> COLORREF {
    COLORREF((hex & 0xff) << 16 | (hex & 0xff00) | (hex >> 16) & 0xff)
}

/// 面板主题：配色、缩放量与归主题所有的 GDI 资源。
///
/// `Default` 保留完整的 dark 颜色与 96 DPI 度量，但所有 GDI 句柄均为 0，
/// 因而可以安全用于纯布局计算。实际绘制请使用 [`theme_for`]。
#[derive(Debug)]
pub struct Theme {
    name: String,
    dpi: u32,
    input_font: Option<OwnedGdiObject>,
    list_font: Option<OwnedGdiObject>,
    secondary_font: Option<OwnedGdiObject>,
    group_font: Option<OwnedGdiObject>,
    status_font: Option<OwnedGdiObject>,
    background_brush: Option<OwnedGdiObject>,
    input_bg_brush: Option<OwnedGdiObject>,
    list_bg_brush: Option<OwnedGdiObject>,
    selected_bg_brush: Option<OwnedGdiObject>,
    border_brush: Option<OwnedGdiObject>,
    accent_brush: Option<OwnedGdiObject>,
    input_text_color: COLORREF,
    text_color: COLORREF,
    secondary_text_color: COLORREF,
    group_text_color: COLORREF,
    selected_text_color: COLORREF,
    hit_text_color: COLORREF,
    selected_hit_text_color: COLORREF,
    notice_text_color: COLORREF,
    background_color: COLORREF,
    input_bg_color: COLORREF,
    list_bg_color: COLORREF,
    selected_bg_color: COLORREF,
    border_color: COLORREF,
    accent_color: COLORREF,
    border_width: i32,
    padding_x: i32,
    padding_top: i32,
    padding_bottom: i32,
    input_height: i32,
    section_gap: i32,
    status_height: i32,
    entry_row_height: i32,
    entry_single_row_height: i32,
    entry_primary_line_height: i32,
    entry_secondary_line_height: i32,
    entry_padding_y: i32,
    entry_line_gap: i32,
    icon_size: i32,
    icon_gap: i32,
    group_header_height: i32,
    empty_row_height: i32,
    text_padding: i32,
    text_gap: i32,
}

impl Default for Theme {
    fn default() -> Self {
        Self::palette("dark", 96, INPUT_FONT_SIZE)
    }
}

impl Theme {
    fn palette(name: &str, dpi: u32, font_size: i32) -> Self {
        let dark = name != "light";
        let (background, input, list, selected, border, accent) = if dark {
            (0x1e1e24, 0x2b2b33, 0x25252d, 0x3a6ea5, 0x44444f, 0x75a7d8)
        } else {
            (0xf3f5f9, 0xffffff, 0xffffff, 0xd8e8f8, 0xc5cbd6, 0x2f6fad)
        };
        let (text, secondary, group, selected_text) = if dark {
            (0xe6e6ec, 0xa4a4b2, 0x8a8a96, 0xffffff)
        } else {
            (0x20242d, 0x626b7c, 0x737b8c, 0x17365d)
        };
        let (hit, selected_hit, notice) = if dark {
            (0x7cc7ff, 0xffe29a, 0xffb86b)
        } else {
            (0x0067b8, 0x8a4b00, 0xb42318)
        };
        let (background, input, list, selected, border, accent) = (
            rgb(background),
            rgb(input),
            rgb(list),
            rgb(selected),
            rgb(border),
            rgb(accent),
        );
        let (text, secondary, group, selected_text) =
            (rgb(text), rgb(secondary), rgb(group), rgb(selected_text));
        let (hit, selected_hit, notice) = (rgb(hit), rgb(selected_hit), rgb(notice));
        let scaled = |value| dpi::scale(scaled_size(value, font_size), dpi).max(1);
        let primary_line_height = dpi::scale(
            scaled_size(LIST_FONT_SIZE, font_size) + LINE_HEIGHT_EXTRA,
            dpi,
        )
        .max(1);
        let secondary_line_height = dpi::scale(
            scaled_size(SECONDARY_FONT_SIZE, font_size) + LINE_HEIGHT_EXTRA,
            dpi,
        )
        .max(1);
        let entry_padding_y = scaled(ENTRY_PADDING_Y);
        let entry_line_gap = scaled(ENTRY_LINE_GAP);
        let entry_single_row_height = entry_padding_y
            .saturating_mul(2)
            .saturating_add(primary_line_height);
        let entry_row_height = entry_single_row_height
            .saturating_add(entry_line_gap)
            .saturating_add(secondary_line_height);
        Self {
            name: if dark { "dark" } else { "light" }.to_string(),
            dpi,
            input_font: None,
            list_font: None,
            secondary_font: None,
            group_font: None,
            status_font: None,
            background_brush: None,
            input_bg_brush: None,
            list_bg_brush: None,
            selected_bg_brush: None,
            border_brush: None,
            accent_brush: None,
            input_text_color: text,
            text_color: text,
            secondary_text_color: secondary,
            group_text_color: group,
            selected_text_color: selected_text,
            hit_text_color: hit,
            selected_hit_text_color: selected_hit,
            notice_text_color: notice,
            background_color: background,
            input_bg_color: input,
            list_bg_color: list,
            selected_bg_color: selected,
            border_color: border,
            accent_color: accent,
            border_width: scaled(1),
            padding_x: scaled(12),
            padding_top: scaled(10),
            padding_bottom: scaled(8),
            input_height: scaled(40),
            section_gap: scaled(8),
            status_height: scaled(20),
            entry_row_height,
            entry_single_row_height,
            entry_primary_line_height: primary_line_height,
            entry_secondary_line_height: secondary_line_height,
            entry_padding_y,
            entry_line_gap,
            icon_size: scaled(ICON_SIZE),
            icon_gap: scaled(ICON_GAP),
            group_header_height: scaled(24),
            empty_row_height: scaled(40),
            text_padding: scaled(10),
            text_gap: scaled(12),
        }
    }

    fn create_resources(&mut self, font_size: i32) {
        self.input_font = create_font(self.dpi, font_size);
        self.list_font = create_font(self.dpi, scaled_size(LIST_FONT_SIZE, font_size));
        self.secondary_font = create_font(self.dpi, scaled_size(SECONDARY_FONT_SIZE, font_size));
        self.group_font = create_font(self.dpi, scaled_size(GROUP_FONT_SIZE, font_size));
        self.status_font = create_font(self.dpi, scaled_size(STATUS_FONT_SIZE, font_size));
        self.background_brush = create_brush(self.background_color);
        self.input_bg_brush = create_brush(self.input_bg_color);
        self.list_bg_brush = create_brush(self.list_bg_color);
        self.selected_bg_brush = create_brush(self.selected_bg_color);
        self.border_brush = create_brush(self.border_color);
        self.accent_brush = create_brush(self.accent_color);
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn input_font(&self) -> isize {
        raw(self.input_font.as_ref())
    }

    pub fn input_bg_brush(&self) -> isize {
        raw(self.input_bg_brush.as_ref())
    }

    pub fn input_text_color(&self) -> u32 {
        self.input_text_color.0
    }

    pub fn list_font(&self) -> isize {
        raw(self.list_font.as_ref())
    }

    pub fn secondary_font(&self) -> isize {
        raw(self.secondary_font.as_ref())
    }

    pub fn group_font(&self) -> isize {
        raw(self.group_font.as_ref())
    }

    pub fn status_font(&self) -> isize {
        raw(self.status_font.as_ref())
    }

    pub fn background_brush(&self) -> isize {
        raw(self.background_brush.as_ref())
    }

    pub fn list_bg_brush(&self) -> isize {
        raw(self.list_bg_brush.as_ref())
    }

    pub fn selected_bg_brush(&self) -> isize {
        raw(self.selected_bg_brush.as_ref())
    }

    pub fn border_brush(&self) -> isize {
        raw(self.border_brush.as_ref())
    }

    pub fn accent_brush(&self) -> isize {
        raw(self.accent_brush.as_ref())
    }

    pub fn text_color(&self) -> COLORREF {
        self.text_color
    }

    pub fn secondary_text_color(&self) -> COLORREF {
        self.secondary_text_color
    }

    pub fn group_text_color(&self) -> COLORREF {
        self.group_text_color
    }

    pub fn selected_text_color(&self) -> COLORREF {
        self.selected_text_color
    }

    pub fn hit_text_color(&self) -> COLORREF {
        self.hit_text_color
    }

    pub fn selected_hit_text_color(&self) -> COLORREF {
        self.selected_hit_text_color
    }

    pub fn notice_text_color(&self) -> COLORREF {
        self.notice_text_color
    }

    pub fn border_width(&self) -> i32 {
        self.border_width
    }

    pub fn padding_x(&self) -> i32 {
        self.padding_x
    }

    pub fn padding_top(&self) -> i32 {
        self.padding_top
    }

    pub fn padding_bottom(&self) -> i32 {
        self.padding_bottom
    }

    pub fn input_height(&self) -> i32 {
        self.input_height
    }

    pub fn section_gap(&self) -> i32 {
        self.section_gap
    }

    pub fn status_height(&self) -> i32 {
        self.status_height
    }

    /// 两行条目行高（两行文本 + 上下留白，按字号与 DPI 缩放）。
    pub fn entry_row_height(&self) -> i32 {
        self.entry_row_height
    }

    /// 单行条目行高（仅第一行文本 + 上下留白）。
    pub fn entry_single_row_height(&self) -> i32 {
        self.entry_single_row_height
    }

    pub fn entry_primary_line_height(&self) -> i32 {
        self.entry_primary_line_height
    }

    pub fn entry_secondary_line_height(&self) -> i32 {
        self.entry_secondary_line_height
    }

    pub fn entry_padding_y(&self) -> i32 {
        self.entry_padding_y
    }

    pub fn entry_line_gap(&self) -> i32 {
        self.entry_line_gap
    }

    pub fn icon_size(&self) -> i32 {
        self.icon_size
    }

    pub fn icon_gap(&self) -> i32 {
        self.icon_gap
    }

    pub fn group_header_height(&self) -> i32 {
        self.group_header_height
    }

    pub fn empty_row_height(&self) -> i32 {
        self.empty_row_height
    }

    pub fn text_padding(&self) -> i32 {
        self.text_padding
    }

    pub fn text_gap(&self) -> i32 {
        self.text_gap
    }

    /// 不包含列表行的固定 chrome 高度。
    pub fn chrome_height(&self) -> i32 {
        self.border_width * 2
            + self.padding_top
            + self.input_height
            + self.section_gap * 2
            + self.status_height
            + self.padding_bottom
    }
}

fn raw(resource: Option<&OwnedGdiObject>) -> isize {
    resource.map_or(0, OwnedGdiObject::raw)
}

fn scaled_size(value: i32, font_size: i32) -> i32 {
    (value * font_size + INPUT_FONT_SIZE / 2) / INPUT_FONT_SIZE
}

fn create_font(dpi_value: u32, point_size: i32) -> Option<OwnedGdiObject> {
    let face = wide(FONT_FACE);
    // 契约使用 96 DPI 逻辑像素字号；负值表示字符高度而非单元格高度。
    let height = -dpi::scale(point_size, dpi_value).max(1);
    // SAFETY: face 以 NUL 结尾，调用期间指针有效；其余参数均为 GDI 常量。
    let font = unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(DEFAULT_PITCH.0 | FF_SWISS.0),
            PCWSTR(face.as_ptr()),
        )
    };
    OwnedGdiObject::new(font.0 as isize).ok()
}

fn create_brush(color: COLORREF) -> Option<OwnedGdiObject> {
    // SAFETY: CreateSolidBrush 不接收指针，返回句柄由 OwnedGdiObject 接管。
    let brush = unsafe { CreateSolidBrush(color) };
    OwnedGdiObject::new(brush.0 as isize).ok()
}

/// 按配置主题名与 DPI 创建主题；只有精确的 `"light"` 选择浅色，其余回落 dark。
pub fn theme_for(name: &str, dpi: u32, font_size: i32) -> Theme {
    let font_size = font_size.clamp(8, 32);
    let mut theme = Theme::palette(name, dpi, font_size);
    theme.create_resources(font_size);
    theme
}
