//! 面板布局计算（VISUAL lane，纯函数，无 Win32 调用）。
//!
//! 行下标包含组标题与占位行；条目下标始终是 `PaletteModel::entries` 的下标。

use crate::ui::model::{Entry, PaletteModel};
use crate::ui::theme::Theme;
use crate::win::geom::Rect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    GroupHeader { label: String },
    Entry { index: usize },
    Empty { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRect {
    /// 行在客户区坐标里的矩形；首尾可见行可能被列表边界裁掉一部分。
    pub rect: Rect,
    pub kind: RowKind,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    pub input: Rect,
    pub list: Rect,
    pub status: Rect,
    pub rows: Vec<RowRect>,
    /// 输入框、全部列表行与状态栏展开后的客户区高度。
    pub content_height: i32,
    pub max_first_row: usize,
}

fn all_rows(model: &PaletteModel) -> Vec<RowKind> {
    let has_windows = model
        .entries
        .iter()
        .any(|entry| matches!(entry, Entry::Window { .. }));
    let has_files = model
        .entries
        .iter()
        .any(|entry| matches!(entry, Entry::File { .. }));
    let mut rows = Vec::with_capacity(model.entries.len() + 3);
    let mut window_header_added = false;
    let mut file_header_added = false;

    for (index, entry) in model.entries.iter().enumerate() {
        match entry {
            Entry::Window { .. } => {
                if !window_header_added {
                    rows.push(RowKind::GroupHeader {
                        label: "窗口".to_string(),
                    });
                    window_header_added = true;
                }
            }
            Entry::File { .. } => {
                if !file_header_added {
                    rows.push(RowKind::GroupHeader {
                        label: "文件".to_string(),
                    });
                    file_header_added = true;
                }
            }
        }
        rows.push(RowKind::Entry { index });
    }

    if model.file_pending && !has_files {
        if !file_header_added {
            rows.push(RowKind::GroupHeader {
                label: "文件".to_string(),
            });
        }
        rows.push(RowKind::Empty {
            message: "正在搜索…".to_string(),
        });
    }

    if !has_windows && !has_files && !model.file_pending {
        let message = if model.query.trim().is_empty() {
            "输入关键字搜索文件"
        } else {
            "没有匹配的窗口"
        };
        rows.push(RowKind::Empty {
            message: message.to_string(),
        });
    }
    rows
}

fn row_height(kind: &RowKind, theme: &Theme) -> i32 {
    match kind {
        RowKind::GroupHeader { .. } => theme.group_header_height(),
        RowKind::Entry { .. } => theme.entry_row_height(),
        RowKind::Empty { .. } => theme.empty_row_height(),
    }
}

/// 每个元素是对应行相对列表顶部的 y 坐标，末尾附加总内容高度。
fn row_offsets(rows: &[RowKind], theme: &Theme) -> Vec<i32> {
    let mut offsets = Vec::with_capacity(rows.len() + 1);
    let mut y: i32 = 0;
    offsets.push(y);
    for row in rows {
        y = y.saturating_add(row_height(row, theme));
        offsets.push(y);
    }
    offsets
}

fn max_first_row(rows: &[RowKind], offsets: &[i32], list_height: i32) -> usize {
    if rows.is_empty() {
        return 0;
    }
    let content_height = offsets[rows.len()];
    if content_height <= list_height.max(0) {
        return 0;
    }
    for (first, offset) in offsets.iter().enumerate().take(rows.len()) {
        if content_height.saturating_sub(*offset) <= list_height.max(0) {
            return first;
        }
    }
    rows.len() - 1
}

pub fn layout(
    client_width: i32,
    client_height: i32,
    model: &PaletteModel,
    theme: &Theme,
) -> Layout {
    let width = client_width.max(0);
    let height = client_height.max(0);
    let border = theme.border_width();
    let left = border.saturating_add(theme.padding_x()).min(width);
    let right = width
        .saturating_sub(border.saturating_add(theme.padding_x()))
        .max(left);
    let input_top = border.saturating_add(theme.padding_top());
    let input = Rect {
        left,
        top: input_top,
        right,
        bottom: input_top.saturating_add(theme.input_height()),
    };
    let status_bottom = height
        .saturating_sub(border.saturating_add(theme.padding_bottom()))
        .max(0);
    let status = Rect {
        left,
        top: status_bottom.saturating_sub(theme.status_height()).max(0),
        right,
        bottom: status_bottom,
    };
    let list_top = input.bottom.saturating_add(theme.section_gap());
    let list = Rect {
        left,
        top: list_top,
        right,
        bottom: status.top.saturating_sub(theme.section_gap()).max(list_top),
    };

    let rows = all_rows(model);
    let offsets = row_offsets(&rows, theme);
    let max_first_row = max_first_row(&rows, &offsets, list.height());
    let first = model.first_visible_row.min(max_first_row);
    let mut visible_rows = Vec::new();
    let mut y = list.top;
    for kind in rows.iter().skip(first) {
        if y >= list.bottom {
            break;
        }
        let row_height = row_height(kind, theme);
        let rect = Rect {
            left: list.left,
            top: y,
            right: list.right,
            bottom: y.saturating_add(row_height),
        };
        if rect.bottom > list.top {
            visible_rows.push(RowRect {
                rect,
                kind: kind.clone(),
            });
        }
        y = rect.bottom;
    }

    Layout {
        input,
        list,
        status,
        rows: visible_rows,
        content_height: theme.chrome_height().saturating_add(offsets[rows.len()]),
        max_first_row,
    }
}

pub fn preferred_height(_width: i32, model: &PaletteModel, theme: &Theme, max_height: i32) -> i32 {
    let rows = all_rows(model);
    let rows_height = rows
        .iter()
        .fold(0_i32, |sum, row| sum.saturating_add(row_height(row, theme)));
    let desired = theme.chrome_height().saturating_add(rows_height);
    let minimum = theme
        .chrome_height()
        .saturating_add(theme.entry_row_height());
    // 工作区异常狭小时优先遵守 max_height；正常情况下同时满足下限与上限。
    desired.max(minimum).min(max_height.max(0))
}

pub fn row_at(layout: &Layout, x: i32, y: i32) -> Option<usize> {
    if !layout.list.contains(x, y) {
        return None;
    }
    layout.rows.iter().find_map(|row| match row.kind {
        RowKind::Entry { index } if row.rect.contains(x, y) => Some(index),
        _ => None,
    })
}

pub fn first_row_to_show(model: &PaletteModel, theme: &Theme, list_height: i32) -> usize {
    if model.entries.is_empty() {
        return 0;
    }
    let rows = all_rows(model);
    let offsets = row_offsets(&rows, theme);
    let maximum = max_first_row(&rows, &offsets, list_height);
    let current = model.first_visible_row.min(maximum);
    let selected = model.selected.min(model.entries.len() - 1);
    let Some(target) = rows
        .iter()
        .position(|row| matches!(row, RowKind::Entry { index } if *index == selected))
    else {
        return current;
    };

    let visible_height = list_height.max(0);
    let view_top = offsets[current];
    let view_bottom = view_top.saturating_add(visible_height);
    if offsets[target] >= view_top && offsets[target + 1] <= view_bottom {
        return current;
    }
    if offsets[target] < view_top {
        return target.min(maximum);
    }

    // 向下移动时只增加必要的整行滚动量，让目标行底边进入列表。
    for (first, offset) in offsets.iter().enumerate().take(target + 1).skip(current) {
        if offsets[target + 1].saturating_sub(*offset) <= visible_height {
            return first.min(maximum);
        }
    }
    target.min(maximum)
}
