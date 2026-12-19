//! 主题与配色（VISUAL lane 实现）。

/// 面板主题资源与颜色表。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Theme;

/// 按配置主题名与 DPI 解析主题（`"dark"` / `"light"`）。
pub fn theme_for(_name: &str, _dpi: u32) -> Theme {
    Theme
}
