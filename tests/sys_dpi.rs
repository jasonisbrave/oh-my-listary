//! DPI 辅助函数的平台测试（SYS lane）。

use oml::win::dpi::{dpi_for_monitor, dpi_for_window, scale};

#[test]
fn scale_at_96_is_identity() {
    assert_eq!(scale(0, 96), 0);
    assert_eq!(scale(7, 96), 7);
    assert_eq!(scale(100, 96), 100);
}

#[test]
fn scale_at_144_rounds_and_carries() {
    assert_eq!(scale(7, 144), 11);
    assert_eq!(scale(1, 144), 2);
    assert_eq!(scale(5, 144), 8);
    assert_eq!(scale(10, 144), 15);
}

#[test]
fn scale_at_192_doubles() {
    assert_eq!(scale(0, 192), 0);
    assert_eq!(scale(1, 192), 2);
    assert_eq!(scale(7, 192), 14);
    assert_eq!(scale(100, 192), 200);
}

#[test]
fn dpi_queries_fall_back_to_96() {
    assert_eq!(dpi_for_window(0), 96);
    assert_eq!(dpi_for_monitor(0), 96);
}
