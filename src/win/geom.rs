//! 屏幕/ DPI 几何类型。
//!
//! 本文件在 R0 后冻结，其他 lane 不得修改。

use windows::Win32::Foundation::RECT;

/// 逻辑/物理像素矩形，坐标原点为左上角，右/下边界为开区间。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    /// 矩形宽度（可能为负，调用方应保证规范化）。
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    /// 矩形高度（可能为负，调用方应保证规范化）。
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// 判断点是否位于矩形内（左/上闭，右/下开）。
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

impl From<RECT> for Rect {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

impl From<Rect> for RECT {
    fn from(r: Rect) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_and_height() {
        let r = Rect {
            left: -10,
            top: 20,
            right: 30,
            bottom: 50,
        };
        assert_eq!(r.width(), 40);
        assert_eq!(r.height(), 30);
    }

    #[test]
    fn contains_uses_half_open_bounds() {
        let r = Rect {
            left: 0,
            top: 0,
            right: 10,
            bottom: 10,
        };
        assert!(r.contains(0, 0));
        assert!(r.contains(9, 9));
        assert!(!r.contains(10, 9));
        assert!(!r.contains(9, 10));
        assert!(!r.contains(-1, 5));
        assert!(!r.contains(5, -1));
    }

    #[test]
    fn empty_rect_contains_nothing() {
        let r = Rect {
            left: 5,
            top: 5,
            right: 5,
            bottom: 5,
        };
        assert!(!r.contains(5, 5));
    }

    #[test]
    fn round_trips_through_win32_rect() {
        let r = Rect {
            left: 1,
            top: 2,
            right: 100,
            bottom: 200,
        };
        let native = RECT::from(r);
        assert_eq!(native.left, 1);
        assert_eq!(native.top, 2);
        assert_eq!(native.right, 100);
        assert_eq!(native.bottom, 200);
        assert_eq!(Rect::from(native), r);
    }
}
