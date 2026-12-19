//! 面板布局计算（VISUAL lane 实现，纯函数）。
//!
//! 契约（`docs/rust-design.md` §5）：行下标是「行」的空间（含组标题），条目下标是
//! `PaletteModel::entries` 的空间。滚动状态只有 `PaletteModel::first_visible_row` 一个字段。

use crate::ui::model::PaletteModel;
use crate::ui::theme::Theme;
use crate::win::geom::Rect;

/// 列表行类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    /// 分组标题（「窗口」「文件」）。
    GroupHeader { label: String },
    /// 条目行；`index` 是 `PaletteModel::entries` 的下标。
    Entry { index: usize },
    /// 空状态提示。
    Empty { message: String },
}

/// 单行布局矩形与类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRect {
    /// 行在客户区坐标里的矩形（可能部分超出列表区域）。
    pub rect: Rect,
    pub kind: RowKind,
}

/// 面板整体布局结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    /// 输入框区域。
    pub input: Rect,
    /// 列表区域（绘制与命中测试都以它裁剪）。
    pub list: Rect,
    /// 状态栏区域。
    pub status: Rect,
    /// 可见行，按显示顺序排列。
    pub rows: Vec<RowRect>,
    /// 全部内容展开后的总高度（输入框 + 列表内容 + 状态栏）。
    pub content_height: i32,
    /// 当前内容与客户区下，`first_visible_row` 允许的最大值（内容放得下时为 0）。
    pub max_first_row: usize,
}

/// 根据客户区宽高、模型与主题计算布局：从 `model.first_visible_row` 开始排，裁剪到 `list`。
pub fn layout(
    _client_width: i32,
    _client_height: i32,
    _model: &PaletteModel,
    _theme: &Theme,
) -> Layout {
    Layout::default()
}

/// 内容自适应高度：按内容算出的客户区高度，不超过 `max_height`（最小为「输入框 + 状态栏 + 一行」）。
pub fn preferred_height(
    _width: i32,
    _model: &PaletteModel,
    _theme: &Theme,
    _max_height: i32,
) -> i32 {
    0
}

/// 返回坐标所在条目在 `entries` 里的下标；落在组标题、空白或列表区域之外时返回 `None`。
pub fn row_at(_layout: &Layout, _x: i32, _y: i32) -> Option<usize> {
    None
}

/// 让 `model.selected` 可见所需的 `first_visible_row`：已可见时保持当前值，否则做最小滚动。
/// `list_height` 取当前 `Layout::list` 的高度。
pub fn first_row_to_show(_model: &PaletteModel, _theme: &Theme, _list_height: i32) -> usize {
    0
}
