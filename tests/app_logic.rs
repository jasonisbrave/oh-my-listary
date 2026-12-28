use oml::app::{
    ApplyPlan, ModeChange, format_count, hotkey_error_text, index_status_text,
    normalize_file_search_mode, plan_apply, tray_menu_items, tray_tip_for_status, tray_tip_text,
};
use oml::config::Config;
use oml::index_service::ServiceStatus;
use oml::tray::TrayCommand;

fn status(entries: i64, scanning: bool, active: bool) -> ServiceStatus {
    ServiceStatus {
        entries,
        dirs: 0,
        files: entries,
        scanning,
        watching: false,
        active,
        last_scan_iso: None,
        errors: 0,
        ..Default::default()
    }
}

#[test]
fn tray_tip_text_matches_python_states() {
    assert_eq!(
        tray_tip_text(true, Some("文件索引：扫描中 9 项")),
        "oh-my-listary（已暂停）"
    );
    assert_eq!(tray_tip_text(false, None), "oh-my-listary");
    assert_eq!(tray_tip_text(false, Some("")), "oh-my-listary");
    assert_eq!(
        tray_tip_text(false, Some("文件索引：扫描中 123,456 项")),
        "oh-my-listary\n文件索引：扫描中 123,456 项"
    );
    assert_eq!(
        tray_tip_text(false, Some("文件索引：123,456 项")),
        "oh-my-listary\n文件索引：123,456 项"
    );
}

#[test]
fn tray_tip_for_status_hides_inactive_and_formats_progress() {
    assert_eq!(
        tray_tip_for_status(true, Some(&status(9, true, true))),
        "oh-my-listary（已暂停）"
    );
    assert_eq!(tray_tip_for_status(false, None), "oh-my-listary");
    assert_eq!(
        tray_tip_for_status(false, Some(&status(99, false, false))),
        "oh-my-listary"
    );
    assert_eq!(
        tray_tip_for_status(false, Some(&status(123_456, true, true))),
        "oh-my-listary\n文件索引：扫描中 123,456 项"
    );
    assert_eq!(
        tray_tip_for_status(false, Some(&status(123_456, false, true))),
        "oh-my-listary\n文件索引：123,456 项"
    );
    assert_eq!(
        tray_tip_for_status(false, Some(&status(0, true, false))),
        "oh-my-listary\n文件索引：扫描中 0 项"
    );
}

#[test]
fn index_status_text_matches_python_states() {
    assert_eq!(index_status_text(None), "自建索引：未启用");
    assert_eq!(
        index_status_text(Some(&status(1_234, true, false))),
        "自建索引：扫描中 1,234 项"
    );
    assert_eq!(
        index_status_text(Some(&status(0, false, false))),
        "自建索引：未启用"
    );
    assert_eq!(
        index_status_text(Some(&status(0, false, true))),
        "自建索引：0 项"
    );
    assert_eq!(
        index_status_text(Some(&status(123_456, false, false))),
        "自建索引：123,456 项"
    );
}

#[test]
fn format_count_groups_thousands() {
    assert_eq!(format_count(0), "0");
    assert_eq!(format_count(999), "999");
    assert_eq!(format_count(1000), "1,000");
    assert_eq!(format_count(123456), "123,456");
    assert_eq!(format_count(1_234_567_890), "1,234,567,890");
    assert_eq!(format_count(-1234), "-1,234");
}

#[test]
fn tray_menu_depends_on_paused_autostart_and_mode() {
    let items = tray_menu_items(false, true, "auto");
    let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "唤出面板",
            "暂停热键",
            "开机自启",
            "",
            "设置…",
            "重建文件索引",
            "退出"
        ]
    );
    assert!(items[2].checked);
    assert!(!items[0].checked);
    assert!(items.iter().all(|item| !item.r#default));
    assert_eq!(
        items.iter().map(|item| item.cmd).collect::<Vec<_>>(),
        vec![
            TrayCommand::Toggle,
            TrayCommand::Pause,
            TrayCommand::ToggleAutostart,
            TrayCommand::EditConfig,
            TrayCommand::Settings,
            TrayCommand::RebuildIndex,
            TrayCommand::Exit
        ]
    );

    let paused = tray_menu_items(true, false, "builtin");
    assert_eq!(paused[1].cmd, TrayCommand::Resume);
    assert_eq!(paused[1].label, "恢复热键");
    assert!(!paused[2].checked);
    assert!(
        paused
            .iter()
            .any(|item| item.cmd == TrayCommand::RebuildIndex)
    );
}

#[test]
fn tray_menu_hides_rebuild_only_in_everything_mode() {
    let everything = tray_menu_items(false, false, "everything");
    assert!(
        !everything
            .iter()
            .any(|item| item.cmd == TrayCommand::RebuildIndex)
    );
    assert_eq!(everything.last().unwrap().cmd, TrayCommand::Exit);
    let builtin = tray_menu_items(false, false, "builtin");
    assert!(
        builtin
            .iter()
            .any(|item| item.cmd == TrayCommand::RebuildIndex)
    );
    // 未知模式按 auto 处理，显示重建项。
    let unknown = tray_menu_items(false, false, "bogus");
    assert!(
        unknown
            .iter()
            .any(|item| item.cmd == TrayCommand::RebuildIndex)
    );
    assert_eq!(normalize_file_search_mode("bogus"), "auto");
    assert_eq!(normalize_file_search_mode("Everything"), "auto");
}

#[test]
fn plan_apply_detects_no_changes() {
    let config = Config::default();
    assert_eq!(
        plan_apply(&config, &config.clone()),
        ApplyPlan {
            hotkey_changed: false,
            appearance_changed: false,
            builtin_changed: false,
            mode_change: None,
        }
    );
}

#[test]
fn plan_apply_detects_hotkey_changes() {
    let old = Config::default();
    let mut new = old.clone();
    new.hotkey = "ctrl+alt+k".to_string();
    assert!(plan_apply(&old, &new).hotkey_changed);
    assert!(!plan_apply(&old, &new).appearance_changed);

    let mut new = old.clone();
    new.double_ctrl = !old.double_ctrl;
    assert!(plan_apply(&old, &new).hotkey_changed);

    let mut new = old.clone();
    new.double_ctrl_ms = old.double_ctrl_ms + 100;
    assert!(plan_apply(&old, &new).hotkey_changed);

    let mut new = old.clone();
    new.hotkey = format!("  {}  ", old.hotkey);
    assert!(!plan_apply(&old, &new).hotkey_changed);
}

#[test]
fn plan_apply_detects_appearance_changes() {
    let old = Config::default();
    for mutate in [
        (|c: &mut Config| c.font_size += 2) as fn(&mut Config),
        |c| c.show_process = !c.show_process,
        |c| c.width += 40,
        |c| c.topmost = !c.topmost,
        |c| c.theme = "light".to_string(),
    ] {
        let mut new = old.clone();
        mutate(&mut new);
        let plan = plan_apply(&old, &new);
        assert!(plan.appearance_changed);
        assert!(!plan.hotkey_changed);
        assert!(!plan.builtin_changed);
        assert_eq!(plan.mode_change, None);
    }
}

#[test]
fn plan_apply_detects_builtin_changes() {
    let old = Config::default();
    let mut new = old.clone();
    new.file_search.builtin.roots.push("D:\\docs".to_string());
    let plan = plan_apply(&old, &new);
    assert!(plan.builtin_changed);
    assert_eq!(plan.mode_change, None);
    assert!(!plan.hotkey_changed);
    assert!(!plan.appearance_changed);
}

#[test]
fn plan_apply_maps_mode_transitions() {
    let old = Config::default();
    for (from, to, expected) in [
        ("auto", "builtin", Some(ModeChange::Activate)),
        ("auto", "everything", Some(ModeChange::Deactivate)),
        ("builtin", "everything", Some(ModeChange::Deactivate)),
        ("builtin", "auto", Some(ModeChange::CheckEverything)),
        ("everything", "auto", Some(ModeChange::CheckEverything)),
        ("everything", "builtin", Some(ModeChange::Activate)),
        ("auto", "bogus", None),
        ("bogus", "auto", None),
        ("builtin", "builtin", None),
    ] {
        let mut old_config = old.clone();
        old_config.file_search.mode = from.to_string();
        let mut new_config = old.clone();
        new_config.file_search.mode = to.to_string();
        assert_eq!(
            plan_apply(&old_config, &new_config).mode_change,
            expected,
            "{from} -> {to}"
        );
    }
}

#[test]
fn hotkey_error_text_contains_hint() {
    let config = Config::default();
    let text = hotkey_error_text("注册失败", &config);
    assert!(text.contains("注册失败"));
    assert!(text.contains(&config.hotkey));
    assert!(text.contains("可能被其他程序占用，或已有 oh-my-listary 实例在运行"));
}
