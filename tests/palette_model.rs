//! 面板模型与纯逻辑（布局、前台重试）测试（PALETTE lane）。

use oml::filesearch::{FileHit, ScoredFile};
use oml::search::Scored;
use oml::ui::model::{Entry, PAGE_SIZE, PaletteModel};
use oml::ui::{FocusAction, FocusRetry, panel_rect};
use oml::win::dpi;
use oml::win::geom::Rect;
use oml::win::window::WindowItem;

fn window(hwnd: isize, title: &str) -> WindowItem {
    WindowItem {
        hwnd,
        title: title.to_string(),
        class_name: "Chrome_WidgetWin_1".to_string(),
        pid: 10,
        exe_path: r"C:\x\msedge.exe".to_string(),
        exe_name: "msedge.exe".to_string(),
        aumid: None,
    }
}

fn windows_titled(titles: &[&str]) -> Vec<WindowItem> {
    titles
        .iter()
        .enumerate()
        .map(|(index, title)| window(index as isize + 1, title))
        .collect()
}

fn scored_file(index: usize) -> ScoredFile {
    ScoredFile {
        hit: FileHit {
            name: format!("file{index}.txt"),
            parent: r"C:\tmp".to_string(),
            is_dir: false,
            is_drive: false,
        },
        score: index as i32,
        name_hits: vec![0],
    }
}

fn rect(left: i32, top: i32, width: i32, height: i32) -> Rect {
    Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn geometry(work: Rect, dpi_value: u32, width: i32) -> String {
    let scaled_width = dpi::scale(width, dpi_value).max(1);
    let scaled_height = dpi::scale(420, dpi_value).max(1);
    let result = panel_rect(work, dpi_value, scaled_width, scaled_height);
    format!(
        "{}x{}+{}+{}",
        result.width(),
        result.height(),
        result.left,
        result.top
    )
}

// ---- tests/test_ui.py: MetricsTests ----

#[test]
fn py_test_small_high_dpi_work_area_clamps_panel_size() {
    assert_eq!(geometry(rect(0, 0, 400, 300), 192, 720), "400x300+0+0");
}

#[test]
fn py_test_work_area_at_offset_clamps_and_positions_within_work_area() {
    // 缩放后 1800 宽、840 高，被 400x300 工作区夹住；x 居中为 0，y 为 0。
    assert_eq!(
        geometry(rect(100, 50, 400, 300), 192, 900),
        "400x300+100+50"
    );
}

#[test]
fn py_test_normal_work_area_keeps_scaled_panel_size() {
    // 1440x840，在 3840x2160 内居中，y 取 max(sp(40)=80, 2160*0.18=388)。
    assert_eq!(
        geometry(rect(0, 0, 3840, 2160), 192, 720),
        "1440x840+1200+388"
    );
}

// ---- tests/test_ui.py: EnsureForegroundTests ----

#[test]
fn py_test_first_try_success_schedules_no_retry() {
    let mut retry = FocusRetry::new();
    let mut calls = 0;
    let action = retry.action(true, || {
        calls += 1;
        true
    });
    assert_eq!(action, FocusAction::None);
    assert_eq!(calls, 1);
}

#[test]
fn py_test_failure_retries_twice_then_gives_up() {
    let mut retry = FocusRetry::new();
    let mut calls = 0;
    let mut next = || {
        calls += 1;
        false
    };
    assert_eq!(retry.action(true, &mut next), FocusAction::Retry(70));
    assert_eq!(retry.action(true, &mut next), FocusAction::Retry(180));
    assert_eq!(retry.action(true, &mut next), FocusAction::GiveUp);
    assert_eq!(calls, 3);
}

#[test]
fn py_test_success_on_retry_stops_retrying() {
    let mut retry = FocusRetry::new();
    let mut results = [false, true, true].into_iter();
    assert_eq!(
        retry.action(true, || results.next().unwrap()),
        FocusAction::Retry(70)
    );
    assert_eq!(
        retry.action(true, || results.next().unwrap()),
        FocusAction::None
    );
    assert_eq!(results.next(), Some(true));
}

#[test]
fn py_test_hidden_palette_does_not_activate() {
    let mut retry = FocusRetry::new();
    let action = retry.action(false, || panic!("隐藏时不应调用激活"));
    assert_eq!(action, FocusAction::None);
}

// ---- PaletteModel ----

#[test]
fn empty_query_sorts_all_windows_by_lowercase_title() {
    let windows = windows_titled(&["beta", "Alpha", "alpha2", "Gamma"]);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);
    let titles: Vec<&str> = model
        .entries
        .iter()
        .map(|entry| match entry {
            Entry::Window { item, .. } => item.title.as_str(),
            Entry::File { .. } => panic!("不应有文件条目"),
        })
        .collect();
    assert_eq!(titles, vec!["Alpha", "alpha2", "beta", "Gamma"]);
    assert!(model.entries.iter().all(|entry| matches!(
        entry,
        Entry::Window { scored, .. } if *scored == Scored::default()
    )));
    assert_eq!(model.window_count, 4);
    assert_eq!(model.selected, 0);
}

#[test]
fn nonempty_query_ranks_windows_and_groups_files_after() {
    let windows = windows_titled(&["Alpha", "Alphabet", "Zeta"]);
    let mut model = PaletteModel::new();
    model.set_files(Some(vec![scored_file(1), scored_file(2)]));
    model.set_query("alpha", &windows);

    // 同分（都在标题开头直接命中，1200）按标题小写比较：Alpha 在 Alphabet 之前；Zeta 不匹配。
    assert_eq!(model.entries.len(), 4);
    assert!(matches!(
        &model.entries[0],
        Entry::Window { item, scored } if item.title == "Alpha" && scored.score == 1200
    ));
    assert!(matches!(
        &model.entries[1],
        Entry::Window { item, scored } if item.title == "Alphabet" && scored.score == 1200
    ));
    assert!(matches!(&model.entries[2], Entry::File { .. }));
    assert!(matches!(&model.entries[3], Entry::File { .. }));
    assert_eq!(model.window_count, 2);
}

#[test]
fn set_files_replaces_only_file_entries() {
    let windows = windows_titled(&["Alpha", "Beta"]);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);
    model.set_files(Some(vec![scored_file(0), scored_file(1), scored_file(2)]));
    assert_eq!(model.entries.len(), 5);
    assert!(matches!(&model.entries[2], Entry::File { scored } if scored.hit.name == "file0.txt"));

    model.set_files(Some(vec![scored_file(9)]));
    assert_eq!(model.entries.len(), 3);
    assert!(matches!(&model.entries[2], Entry::File { scored } if scored.hit.name == "file9.txt"));
    assert_eq!(model.window_count, 2);

    model.set_files(None);
    assert_eq!(model.entries.len(), 2);
    assert!(
        model
            .entries
            .iter()
            .all(|entry| matches!(entry, Entry::Window { .. }))
    );
    assert_eq!(model.window_count, 2);
}

#[test]
fn set_files_none_clamps_selection_to_last_window() {
    let windows = windows_titled(&["Alpha", "Beta"]);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);
    model.set_files(Some(vec![scored_file(0), scored_file(1), scored_file(2)]));
    model.select_index(4);
    assert_eq!(model.selected, 4);
    assert!(matches!(model.current(), Some(Entry::File { .. })));

    model.set_files(None);
    assert_eq!(model.entries.len(), 2);
    assert_eq!(model.selected, 1);
    assert!(matches!(
        model.current(),
        Some(Entry::Window { item, .. }) if item.title == "Beta"
    ));
}

#[test]
fn move_selection_stops_at_ends_without_wrapping() {
    let windows = windows_titled(&["A", "B", "C"]);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);
    assert_eq!(model.selected, 0);
    model.move_selection(-1);
    assert_eq!(model.selected, 0);
    model.move_selection(1);
    assert_eq!(model.selected, 1);
    model.move_selection(1);
    assert_eq!(model.selected, 2);
    model.move_selection(1);
    assert_eq!(model.selected, 2);
    model.move_selection(-10);
    assert_eq!(model.selected, 0);
    model.move_selection(10);
    assert_eq!(model.selected, 2);
}

#[test]
fn home_end_and_page_keys_use_page_size_without_wrapping() {
    let titles: Vec<String> = (0..20).map(|index| format!("win{index:02}")).collect();
    let title_refs: Vec<&str> = titles.iter().map(String::as_str).collect();
    let windows = windows_titled(&title_refs);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);

    model.page_down();
    assert_eq!(model.selected, PAGE_SIZE);
    model.page_down();
    assert_eq!(model.selected, PAGE_SIZE * 2);
    model.page_down();
    assert_eq!(model.selected, 19);
    model.page_down();
    assert_eq!(model.selected, 19);

    model.page_up();
    assert_eq!(model.selected, 19 - PAGE_SIZE);
    model.home();
    assert_eq!(model.selected, 0);
    model.page_up();
    assert_eq!(model.selected, 0);

    model.end();
    assert_eq!(model.selected, 19);
    model.home();
    assert_eq!(model.selected, 0);
}

#[test]
fn select_index_out_of_range_is_ignored() {
    let windows = windows_titled(&["A", "B"]);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);
    model.select_index(1);
    assert_eq!(model.selected, 1);
    model.select_index(2);
    assert_eq!(model.selected, 1);
    model.select_index(usize::MAX);
    assert_eq!(model.selected, 1);
    model.select_index(0);
    assert_eq!(model.selected, 0);
}

#[test]
fn empty_model_current_is_none_and_navigation_is_safe() {
    let mut model = PaletteModel::new();
    assert!(model.current().is_none());
    assert_eq!(model.selected, 0);
    model.move_selection(1);
    model.move_selection(-1);
    model.home();
    model.end();
    model.page_down();
    model.page_up();
    model.select_index(0);
    model.set_files(None);
    assert!(model.current().is_none());
    assert!(model.entries.is_empty());
    assert_eq!(model.window_count, 0);
}

#[test]
fn set_query_clamps_selection_when_windows_shrink_or_disappear() {
    let windows = windows_titled(&["Alpha", "Beta", "Gamma"]);
    let mut model = PaletteModel::new();
    model.set_query("", &windows);
    model.select_index(2);

    model.set_query("beta", &windows);
    assert_eq!(model.entries.len(), 1);
    assert_eq!(model.selected, 0);
    assert_eq!(model.window_count, 1);

    model.set_query("nomatch-zzz", &windows);
    assert!(model.entries.is_empty());
    assert_eq!(model.selected, 0);
    assert_eq!(model.window_count, 0);
    assert!(model.current().is_none());
}

#[test]
fn empty_query_with_no_windows_keeps_files_after_the_window_group() {
    let mut model = PaletteModel::new();
    model.set_files(Some(vec![scored_file(0)]));
    model.set_query("", &[]);
    assert_eq!(model.window_count, 0);
    assert_eq!(model.entries.len(), 1);
    assert!(matches!(&model.entries[0], Entry::File { .. }));
    assert_eq!(model.selected, 0);
}
