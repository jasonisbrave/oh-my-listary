//! 主题与配色（VISUAL lane 实现）。

/// 面板主题：颜色表与 GDI 资源（输入框字体、背景画刷）。
///
/// 契约（`docs/rust-design.md` §5）：PALETTE lane 只通过访问器取句柄，不依赖字段名；
/// 句柄由 `Theme` 持有并在 `Drop` 时释放，`Theme` 值存活期间句柄有效。
#[derive(Debug, Default)]
pub struct Theme {
    name: String,
    input_font: isize,
    input_bg_brush: isize,
    input_text_color: u32,
}

impl Theme {
    /// 主题名：`"dark"` 或 `"light"`。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 输入框字体句柄（HFONT，经 `WM_SETFONT` 交给输入控件）。
    pub fn input_font(&self) -> isize {
        self.input_font
    }

    /// 输入框背景画刷句柄（HBRUSH，`WM_CTLCOLOREDIT` 返回给它）。
    pub fn input_bg_brush(&self) -> isize {
        self.input_bg_brush
    }

    /// 输入框文字颜色（COLORREF，`WM_CTLCOLOREDIT` 时 `SetTextColor`）。
    pub fn input_text_color(&self) -> u32 {
        self.input_text_color
    }
}

/// 按配置主题名与 DPI 解析主题（`"dark"` / `"light"`）；未知名称回落到 dark。
pub fn theme_for(_name: &str, _dpi: u32) -> Theme {
    Theme::default()
}
