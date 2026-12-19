//! 双缓冲 GDI 绘制（VISUAL lane 实现）。

use crate::ui::model::PaletteModel;
use crate::ui::theme::Theme;

/// 面板绘制器（缓存字体/画刷/离屏位图）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Painter;

impl Painter {
    /// 按 DPI 创建绘制资源。
    pub fn new(_dpi: u32) -> Self {
        Self
    }

    /// 把模型与主题绘制到指定窗口。
    pub fn paint(&mut self, _hwnd: isize, _model: &PaletteModel, _theme: &Theme) {}
}
