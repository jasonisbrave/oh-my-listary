use oml::filesearch::{FileHit, ScoredFile};
use oml::search::Scored;
use oml::ui::layout::{RowKind, first_row_to_show, layout, preferred_height, row_at};
use oml::ui::model::{Entry, PaletteModel};
use oml::ui::theme::{Theme, theme_for};
use oml::win::window::WindowItem;

fn window(index: usize) -> Entry {
    Entry::Window {
        item: WindowItem {
            hwnd: index as isize,
            title: format!("窗口 {index}"),
            exe_name: format!("app{index}.exe"),
            ..WindowItem::default()
        },
        scored: Scored::default(),
    }
}

fn file(index: usize) -> Entry {
    Entry::File {
        scored: ScoredFile {
            hit: FileHit {
                name: format!("文件 {index}.txt"),
                parent: r"D:\docs".to_string(),
                ..FileHit::default()
            },
            name_hits: Vec::new(),
            score: 0,
        },
    }
}

fn model(entries: Vec<Entry>) -> PaletteModel {
    PaletteModel {
        entries,
        ..PaletteModel::default()
    }
}

#[test]
fn empty_query_has_chinese_prompt_and_one_row() {
    let theme = Theme::default();
    let result = layout(720, 420, &PaletteModel::default(), &theme);
    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].kind,
        RowKind::Empty {
            message: "输入关键字搜索文件".to_string()
        }
    );
    assert_eq!(result.max_first_row, 0);
    assert_eq!(
        result.content_height,
        theme.chrome_height() + theme.empty_row_height()
    );
}

#[test]
fn nonempty_query_without_entries_has_no_match_prompt() {
    let theme = Theme::default();
    let model = PaletteModel {
        query: "missing".to_string(),
        ..PaletteModel::default()
    };
    let result = layout(720, 420, &model, &theme);
    assert_eq!(
        result.rows[0].kind,
        RowKind::Empty {
            message: "没有匹配的窗口".to_string()
        }
    );
}

#[test]
fn windows_have_group_header_then_entry_rows() {
    let theme = Theme::default();
    let result = layout(720, 420, &model(vec![window(0), window(1)]), &theme);
    let kinds: Vec<&RowKind> = result.rows.iter().map(|row| &row.kind).collect();
    assert_eq!(
        kinds,
        vec![
            &RowKind::GroupHeader {
                label: "窗口".to_string()
            },
            &RowKind::Entry { index: 0 },
            &RowKind::Entry { index: 1 },
        ]
    );
    assert_eq!(result.rows[1].rect.height(), theme.entry_row_height());
}

#[test]
fn mixed_entries_have_ordered_window_and_file_groups() {
    let theme = Theme::default();
    let result = layout(
        720,
        420,
        &model(vec![window(0), window(1), file(2), file(3)]),
        &theme,
    );
    assert!(matches!(
        result.rows[0].kind,
        RowKind::GroupHeader { ref label } if label == "窗口"
    ));
    assert_eq!(result.rows[2].kind, RowKind::Entry { index: 1 });
    assert!(matches!(
        result.rows[3].kind,
        RowKind::GroupHeader { ref label } if label == "文件"
    ));
    assert_eq!(result.rows[4].kind, RowKind::Entry { index: 2 });
}

#[test]
fn pending_file_search_owns_placeholder_row() {
    let theme = Theme::default();
    let model = PaletteModel {
        query: "rust".to_string(),
        entries: vec![window(0)],
        file_pending: true,
        ..PaletteModel::default()
    };
    let result = layout(720, 420, &model, &theme);
    assert_eq!(result.rows.len(), 4);
    assert!(matches!(
        result.rows[2].kind,
        RowKind::GroupHeader { ref label } if label == "文件"
    ));
    assert_eq!(
        result.rows[3].kind,
        RowKind::Empty {
            message: "正在搜索…".to_string()
        }
    );
}

#[test]
fn scrolling_is_clamped_to_smallest_first_row_showing_the_end() {
    let theme = Theme::default();
    let model = PaletteModel {
        entries: (0..20).map(window).collect(),
        first_visible_row: usize::MAX,
        ..PaletteModel::default()
    };
    let result = layout(720, 250, &model, &theme);
    assert!(result.max_first_row > 0);
    assert_eq!(result.max_first_row, 18);
    assert_eq!(
        result.rows.last().map(|row| &row.kind),
        Some(&RowKind::Entry { index: 19 })
    );
    assert!(result.rows.last().unwrap().rect.bottom <= result.list.bottom);
}

#[test]
fn row_at_returns_only_real_entries_inside_list() {
    let theme = Theme::default();
    let result = layout(720, 420, &model(vec![window(0), file(1)]), &theme);
    let header = &result.rows[0];
    assert_eq!(
        row_at(&result, header.rect.left + 1, header.rect.top + 1),
        None
    );
    let entry = &result.rows[1];
    assert_eq!(
        row_at(&result, entry.rect.left + 1, entry.rect.top + 1),
        Some(0)
    );
    assert_eq!(row_at(&result, -1, entry.rect.top + 1), None);
    assert_eq!(
        row_at(&result, entry.rect.left + 1, result.list.bottom),
        None
    );
}

#[test]
fn selection_scrolls_minimally_down_then_back_up() {
    let theme = Theme::default();
    let entries: Vec<Entry> = (0..20).map(window).collect();
    let list_height = 160;
    let mut model = PaletteModel {
        entries,
        selected: 1,
        first_visible_row: 2,
        ..PaletteModel::default()
    };
    assert_eq!(first_row_to_show(&model, &theme, list_height), 2);

    model.selected = 19;
    let down = first_row_to_show(&model, &theme, list_height);
    assert_eq!(down, 17);
    model.first_visible_row = down;
    model.selected = 0;
    assert_eq!(first_row_to_show(&model, &theme, list_height), 1);
}

#[test]
fn preferred_height_respects_content_maximum_and_minimum() {
    let theme = Theme::default();
    let empty = PaletteModel::default();
    let full_height = preferred_height(720, &empty, &theme, 1_000);
    assert_eq!(
        full_height,
        theme.chrome_height() + theme.empty_row_height()
    );
    assert_eq!(preferred_height(720, &empty, &theme, 100), 100);

    let many = model((0..20).map(window).collect());
    assert_eq!(preferred_height(720, &many, &theme, 300), 300);
    assert!(preferred_height(720, &many, &theme, 10_000) > full_height);
}

#[test]
fn theme_falls_back_to_dark_and_scales_metrics() {
    let dark = theme_for("unknown", 96, 14);
    let light = theme_for("light", 144, 14);
    assert_eq!(dark.name(), "dark");
    assert_eq!(light.name(), "light");
    assert!(dark.input_font() != 0);
    assert!(dark.input_bg_brush() != 0);
    assert_eq!(light.entry_row_height(), 60);
    assert_eq!(light.padding_x(), 18);
}
