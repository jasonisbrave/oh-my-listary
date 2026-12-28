use oml::filesearch::{FileHit, ScoredFile};
use oml::search::Scored;
use oml::ui::layout::{
    RowKind, entry_has_second_line, entry_primary_text_rect, entry_row_height,
    entry_secondary_text_rect, first_row_to_show_with_process, layout_with_process,
    preferred_height_with_process, row_at, row_rect,
};
use oml::ui::model::{Entry, PaletteModel};
use oml::ui::theme::{Theme, theme_for};
use oml::win::window::WindowItem;

fn window(index: usize) -> Entry {
    Entry::Window {
        item: WindowItem {
            hwnd: index as isize,
            title: format!("窗口 {index}"),
            exe_name: format!("app{index}.exe"),
            exe_path: format!(r"C:\Apps\app{index}.exe"),
            ..WindowItem::default()
        },
        scored: Scored::default(),
    }
}

fn window_without_exe(index: usize) -> Entry {
    Entry::Window {
        item: WindowItem {
            hwnd: index as isize,
            title: format!("窗口 {index}"),
            exe_name: String::new(),
            ..WindowItem::default()
        },
        scored: Scored::default(),
    }
}

fn file(index: usize, is_dir: bool) -> Entry {
    Entry::File {
        scored: ScoredFile {
            hit: FileHit {
                name: format!("文件 {index}.txt"),
                parent: r"D:\docs".to_string(),
                is_dir,
                is_drive: false,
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
fn window_and_file_second_line_rules() {
    let theme = Theme::default();
    let window = window(0);
    let file = file(0, false);
    let no_exe = window_without_exe(1);

    assert!(entry_has_second_line(&window, true));
    assert!(!entry_has_second_line(&window, false));
    assert!(entry_has_second_line(&file, true));
    assert!(entry_has_second_line(&file, false));
    assert!(!entry_has_second_line(&no_exe, true));

    assert_eq!(
        entry_row_height(&window, true, &theme),
        theme.entry_row_height()
    );
    assert_eq!(
        entry_row_height(&window, false, &theme),
        theme.entry_single_row_height()
    );
    assert_eq!(
        entry_row_height(&file, false, &theme),
        theme.entry_row_height()
    );
    assert_eq!(
        entry_row_height(&no_exe, true, &theme),
        theme.entry_single_row_height()
    );
    assert!(theme.entry_row_height() > theme.entry_single_row_height());
    // 96 DPI：两行 52、单行 36；按 DPI 线性缩放。
    assert_eq!(theme.entry_row_height(), 52);
    assert_eq!(theme.entry_single_row_height(), 36);
    assert_eq!(theme_for("dark", 144, 14).entry_row_height(), 78);
    assert_eq!(theme_for("dark", 144, 14).entry_single_row_height(), 54);
    assert_eq!(theme_for("dark", 192, 14).entry_row_height(), 104);
    assert_eq!(theme_for("dark", 192, 14).entry_single_row_height(), 72);
}

#[test]
fn layout_uses_per_entry_row_heights() {
    let theme = Theme::default();
    let entries = vec![window(0), file(1, false)];
    let model = model(entries);

    let shown = layout_with_process(720, 420, &model, &theme, true);
    assert_eq!(
        shown.rows[1].rect.height(),
        theme.entry_row_height(),
        "show_process=true 时窗口条目两行"
    );
    assert_eq!(shown.rows[3].rect.height(), theme.entry_row_height());

    let hidden = layout_with_process(720, 420, &model, &theme, false);
    assert_eq!(
        hidden.rows[1].rect.height(),
        theme.entry_single_row_height(),
        "show_process=false 时窗口条目退回单行"
    );
    assert_eq!(
        hidden.rows[3].rect.height(),
        theme.entry_row_height(),
        "文件条目始终两行（完整路径）"
    );
    let expected = theme.chrome_height()
        + theme.group_header_height()
        + theme.entry_single_row_height()
        + theme.group_header_height()
        + theme.entry_row_height();
    assert_eq!(hidden.content_height, expected);
    assert_eq!(
        shown.content_height,
        theme.chrome_height()
            + theme.group_header_height()
            + theme.entry_row_height()
            + theme.group_header_height()
            + theme.entry_row_height()
    );
}

#[test]
fn row_rect_matches_hit_testing_including_second_line() {
    let theme = Theme::default();
    let entries = vec![window(0), window(1), file(2, false), file(3, true)];
    let model = model(entries);
    for show_process in [true, false] {
        let layout = layout_with_process(720, 420, &model, &theme, show_process);
        for (index, entry) in model.entries.iter().enumerate() {
            let rect = row_rect(&layout, index).expect("条目应在可见布局中");
            let source = layout
                .rows
                .iter()
                .find_map(|row| match row.kind {
                    RowKind::Entry { index: i } if i == index => Some(row.rect),
                    _ => None,
                })
                .unwrap();
            assert_eq!(rect, source, "row_rect 与布局行矩形一致");
            assert_eq!(row_at(&layout, rect.left + 4, rect.top + 2), Some(index));
            assert_eq!(
                row_at(&layout, rect.left + 4, rect.top + rect.height() / 2),
                Some(index)
            );
            assert_eq!(
                row_at(&layout, rect.right - 4, rect.bottom - 2),
                Some(index),
                "点击第二行也应选中同一项（show_process={show_process}）"
            );
            let primary = entry_primary_text_rect(rect, &theme);
            assert!(primary.top >= rect.top);
            assert!(primary.bottom <= rect.bottom);
            if entry_has_second_line(entry, show_process) {
                let secondary = entry_secondary_text_rect(rect, &theme);
                assert!(secondary.top >= primary.bottom);
                assert!(secondary.bottom <= rect.bottom);
                assert!(secondary.height() > 0);
            }
        }
    }
}

#[test]
fn partially_visible_last_row_keeps_scroll_and_hit_testing_consistent() {
    let theme = Theme::default();
    let model = PaletteModel {
        entries: (0..10).map(window).collect(),
        first_visible_row: usize::MAX,
        ..PaletteModel::default()
    };
    let layout = layout_with_process(720, 190, &model, &theme, true);
    assert!(layout.max_first_row > 0);
    let last = layout.rows.last().expect("至少有一行");
    assert_eq!(last.kind, RowKind::Entry { index: 9 });
    assert!(
        last.rect.bottom <= layout.list.bottom,
        "clamp 后最后一项必须完整落在列表内"
    );

    // 上一档滚动位置让最后一项部分可见：可见部分可命中，裁掉部分不命中。
    let partial_model = PaletteModel {
        first_visible_row: layout.max_first_row - 1,
        ..model.clone()
    };
    let partial = layout_with_process(720, 190, &partial_model, &theme, true);
    let last = partial.rows.last().expect("至少有一行");
    assert_eq!(last.kind, RowKind::Entry { index: 9 });
    assert!(last.rect.bottom > partial.list.bottom, "最后一项应部分可见");
    let visible_top = last.rect.top.max(partial.list.top);
    assert!(visible_top < partial.list.bottom);
    assert_eq!(
        row_at(&partial, last.rect.left + 4, visible_top + 2),
        Some(9)
    );
    assert_eq!(
        row_at(&partial, last.rect.left + 4, partial.list.bottom - 1),
        Some(9)
    );
    assert_eq!(
        row_at(&partial, last.rect.left + 4, partial.list.bottom),
        None,
        "列表外不可命中"
    );
}

#[test]
fn preferred_height_follows_entry_count_and_show_process() {
    let theme = Theme::default();
    let empty = PaletteModel::default();
    assert_eq!(
        preferred_height_with_process(720, &empty, &theme, 1_000, true),
        theme.chrome_height() + theme.empty_row_height()
    );

    let one_window = model(vec![window(0)]);
    assert_eq!(
        preferred_height_with_process(720, &one_window, &theme, 1_000, true),
        theme.chrome_height() + theme.group_header_height() + theme.entry_row_height()
    );
    assert_eq!(
        preferred_height_with_process(720, &one_window, &theme, 1_000, false),
        theme.chrome_height() + theme.group_header_height() + theme.entry_single_row_height()
    );

    let one_file = model(vec![file(0, false)]);
    assert_eq!(
        preferred_height_with_process(720, &one_file, &theme, 1_000, false),
        theme.chrome_height() + theme.group_header_height() + theme.entry_row_height()
    );

    let mixed = model(vec![window(0), window(1), file(2, false)]);
    assert_eq!(
        preferred_height_with_process(720, &mixed, &theme, 1_000, false),
        theme.chrome_height()
            + theme.group_header_height()
            + 2 * theme.entry_single_row_height()
            + theme.group_header_height()
            + theme.entry_row_height()
    );
    assert!(preferred_height_with_process(720, &mixed, &theme, 200, true) <= 200);
}

#[test]
fn scroll_minimum_uses_mixed_row_heights() {
    let theme = Theme::default();
    let model = PaletteModel {
        entries: vec![window(0), file(1, false)],
        ..PaletteModel::default()
    };
    // show_process=false：窗口 36，文件 52；header 24；content=24+36+24+52=136。
    // list_height=80 时 offsets: 0,24,60,84,136，最大首行=2。
    let layout = layout_with_process(720, 176, &model, &theme, false);
    assert_eq!(layout.max_first_row, 2);

    let mut scrolled = model.clone();
    scrolled.selected = 1;
    assert_eq!(
        first_row_to_show_with_process(&scrolled, &theme, 80, false),
        2
    );
    scrolled.selected = 0;
    assert_eq!(
        first_row_to_show_with_process(&scrolled, &theme, 80, false),
        0
    );
}
