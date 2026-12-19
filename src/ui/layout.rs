//! 面板布局计算（VISUAL lane 实现）。

use crate::ui::model::PaletteModel;
use crate::ui::theme::Theme;
use crate::win::geom::Rect;

/// 列表行类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    GroupHeader { label: String },
    Entry { index: usize },
    Empty { message: String },
}

/// 单行布局矩形与类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRect {
    pub rect: Rect,
    pub kind: RowKind,
}

/// 面板整体布局结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    pub input: Rect,
    pub list: Rect,
    pub status: Rect,
    pub rows: Vec<RowRect>,
    pub content_height: i32,
}

/// 根据客户区宽度、模型与主题计算布局。
pub fn layout(_client_width: i32, _model: &PaletteModel, _theme: &Theme) -> Layout {
    Layout::default()
}

/// 列表内容总高度（用于滚动范围）。
pub fn preferred_height(
    _width: i32,
    _model: &PaletteModel,
    _theme: &Theme,
    _max_height: i32,
) -> i32 {
    0
}

/// 返回坐标所在行索引。
pub fn row_at(_layout: &Layout, _x: i32, _y: i32) -> Option<usize> {
    None
}
