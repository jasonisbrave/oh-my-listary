//! 登录早期托盘恢复相关回归测试。
//!
//! 纯逻辑用例直接运行；真实桌面用例标 `#[ignore]`，在解锁桌面上手动执行。

use std::time::Duration;

use oml::app::{TrayRecovery, tray_recovery_action};

#[test]
fn tray_recovery_recreates_only_when_tray_missing() {
    assert_eq!(
        tray_recovery_action(false),
        TrayRecovery::Recreate,
        "当前没有托盘时 TaskbarCreated 应重新走 create_tray"
    );
    assert_eq!(
        tray_recovery_action(true),
        TrayRecovery::ReAdd,
        "已有托盘时 TaskbarCreated 应保持 re_add"
    );
}

#[test]
#[ignore = "requires isolated interactive desktop"]
fn taskbar_created_restores_missing_tray() {
    let class_name = format!("omlTrayRecoveryTest{}", std::process::id());
    let harness = oml::app::testing::TrayRecoveryHarness::new(&class_name, "oml tray test")
        .expect("创建测试控制窗口失败");

    // 把托盘置空，模拟启动早期托盘未创建成功。
    let _ = harness.clear_tray();
    assert!(!harness.has_tray(), "投递前托盘应为空");

    assert!(
        oml::win::msg::post_message(harness.control_hwnd(), harness.taskbar_created(), 0, 0),
        "向控制窗口投递 TaskbarCreated 失败"
    );
    assert!(
        harness.pump_until_tray(Duration::from_secs(10)),
        "TaskbarCreated 后应重新创建托盘"
    );
}
