//! P1-15 拼音首字母搜索测试。

use oml::pinyin::{TABLE, match_names};
use oml::search::{normalized_char_indices, score_window};
use oml::win::window::WindowItem;

fn item(title: &str, exe_name: &str, class_name: &str) -> WindowItem {
    WindowItem {
        hwnd: 1,
        title: title.to_string(),
        class_name: class_name.to_string(),
        pid: 100,
        exe_path: format!(r"C:\Program Files\{exe_name}"),
        exe_name: exe_name.to_string(),
        aumid: None,
    }
}

fn wechat() -> WindowItem {
    item("微信", "WeChat.exe", "WeChatMainWndForPC")
}

#[test]
fn table_initials_match_name_length_and_are_ascii_lowercase() {
    assert!(
        (40..=60).contains(&TABLE.len()),
        "表条目应在 40–60 条，实际 {}",
        TABLE.len()
    );
    for (name, initials) in TABLE {
        assert!(!name.is_empty(), "中文名不能为空");
        assert!(
            !initials.is_empty() && initials.bytes().all(|b| b.is_ascii_lowercase()),
            "{name} 的首字母必须是非空小写 ASCII：{initials:?}"
        );
        assert_eq!(
            initials.chars().count(),
            name.chars().count(),
            "{name} 的首字母 {initials} 长度应等于名字字符数"
        );
    }
    // 首字母不重复，避免一个查询词对应多个中文名。
    let mut seen = std::collections::BTreeSet::new();
    for (name, initials) in TABLE {
        assert!(seen.insert(*initials), "首字母 {initials}（{name}）重复");
    }
}

#[test]
fn table_covers_common_apps_and_system_locations() {
    let expected = [
        ("微信", "wx"),
        ("企业微信", "qywx"),
        ("腾讯会议", "txhy"),
        ("钉钉", "dd"),
        ("飞书", "fs"),
        ("网易云音乐", "wyyyy"),
        ("QQ音乐", "qqyy"),
        ("酷狗音乐", "kgyy"),
        ("爱奇艺", "aqy"),
        ("腾讯视频", "txsp"),
        ("哔哩哔哩", "blbl"),
        ("记事本", "jsb"),
        ("计算器", "jsq"),
        ("画图", "ht"),
        ("设置", "sz"),
        ("控制面板", "kzmb"),
        ("任务管理器", "rwglq"),
        ("资源管理器", "zyglq"),
        ("文件资源管理器", "wjzyglq"),
        ("终端", "zd"),
        ("命令提示符", "mltsf"),
        ("回收站", "hsz"),
        ("此电脑", "cdn"),
        ("文档", "wd"),
        ("下载", "xz"),
        ("图片", "tp"),
        ("音乐", "yy"),
        ("视频", "sp"),
        ("桌面", "zm"),
        ("注册表编辑器", "zcbbjq"),
        ("服务", "fw"),
        ("事件查看器", "sjckq"),
        ("设备管理器", "sbglq"),
        ("磁盘管理", "cpgl"),
        ("系统配置", "xtpz"),
        ("任务计划程序", "rwjhcx"),
        ("远程桌面", "yczm"),
        ("任务视图", "rwst"),
    ];
    for (name, initials) in expected {
        let found = TABLE
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .unwrap_or_else(|| panic!("表中缺少 {name}"));
        assert_eq!(found.1, initials, "{name} 的首字母");
    }
}

#[test]
fn matches_wechat_by_wx_with_highlight_offsets() {
    let scored = score_window("wx", &wechat()).expect("wx 应命中微信");
    assert_eq!(scored.score, 1200);
    // 标题 "微信" 两个字符的 UTF-16 下标，高亮整个中文名。
    assert_eq!(scored.title_hits, vec![0, 1]);
    assert!(scored.exe_hits.is_empty());

    let raw = "微信 - 张三";
    let scored = score_window("wx", &item(raw, "WeChat.exe", "WeChatMainWndForPC"))
        .expect("标题含微信应命中");
    assert_eq!(scored.title_hits, vec![0, 1]);
    assert_eq!(normalized_char_indices(raw, &scored.title_hits), vec![0, 1]);

    let raw = "任务栏 微信";
    let scored = score_window("wx", &item(raw, "WeChat.exe", "WeChatMainWndForPC"))
        .expect("标题中段含微信应命中");
    assert_eq!(scored.title_hits, vec![4, 5]);
    assert_eq!(normalized_char_indices(raw, &scored.title_hits), vec![4, 5]);
    assert!(scored.score < 1200, "非字段开头不应高于标题词首匹配");
}

#[test]
fn offsets_follow_utf16_and_skip_leading_space_and_zero_width() {
    let raw = " \u{200b}微信";
    let scored = score_window("wx", &item(raw, "WeChat.exe", "WeChatMainWndForPC"))
        .expect("去空白与零宽后仍含微信");
    // 原始串：空格(1)+零宽(1)+微(1)+信(1)，微的 UTF-16 下标为 2。
    assert_eq!(scored.title_hits, vec![2, 3]);
    assert_eq!(normalized_char_indices(raw, &scored.title_hits), vec![0, 1]);
}

#[test]
fn initials_match_case_insensitively() {
    for query in ["wx", "WX", "Wx", "wX"] {
        let scored = score_window(query, &wechat())
            .unwrap_or_else(|| panic!("{query} 应不区分大小写命中微信"));
        assert_eq!(scored.score, 1200, "{query}");
        assert_eq!(scored.title_hits, vec![0, 1], "{query}");
    }
    assert_eq!(match_names("Wx"), vec!["微信"]);
}

#[test]
fn names_outside_table_do_not_match() {
    // 表外中文名不生效。
    let outsider = item("某某应用", "other.exe", "Other");
    assert!(score_window("mmyy", &outsider).is_none());
    // 表内名字的完整拼音不生效（只支持首字母）。
    assert!(score_window("weixin", &wechat()).is_none());
    // 首字母的前缀不算命中，必须等于整个词（用不含英文字符 w 的 exe 名排除英文子串命中）。
    let chinese_only = item("微信", "x.exe", "X");
    assert!(score_window("w", &chinese_only).is_none());
    // 拼音首字母只查标题与 exe 名，不查 class_name。
    let class_only = item("无标题", "x.exe", "微信");
    assert!(score_window("wx", &class_only).is_none());
}

#[test]
fn matches_exe_name_contains_chinese_name() {
    let scored = score_window("wx", &item("无标题", "微信.exe", "X")).expect("exe 名含微信应命中");
    assert_eq!(scored.exe_hits, vec![0, 1]);
    assert!(scored.title_hits.is_empty());
}

#[test]
fn multi_word_query_requires_each_word_to_match() {
    let item = item("微信 文件传输助手", "WeChat.exe", "WeChatMainWndForPC");
    let scored = score_window("wx 文件", &item).expect("wx 与 文件 应各自命中");
    assert_eq!(scored.title_hits, vec![0, 1, 3, 4]);
    assert_eq!(scored.score, 1200 + 1117);

    // 任一词不命中则整体不命中。
    assert!(score_window("wx 不存在", &item).is_none());
    assert!(score_window("不存在 wx", &item).is_none());
}

#[test]
fn coexists_with_english_substring_matching() {
    // 字面命中平手时保留字面命中。
    let both = item("wx 微信", "WeChat.exe", "WeChatMainWndForPC");
    let scored = score_window("wx", &both).expect("字面与拼音都应命中");
    assert_eq!(scored.title_hits, vec![0, 1]);
    assert_eq!(scored.score, 1200);

    // 字面命中别处、拼音命中开头时取拼音分。
    let late_literal = item("WeChat wx 微信", "WeChat.exe", "WeChatMainWndForPC");
    let scored = score_window("wx", &late_literal).expect("应命中");
    // 中文名在字符下标 10：1200 - 1 - 10 = 1189，高于字面 wx 的 1113。
    assert_eq!(scored.score, 1189);
    assert_eq!(scored.title_hits, vec![10, 11]);

    // 英文子串匹配照常工作（不受拼音表影响）。
    let plain = item("Notepad - notes.txt", "notepad.exe", "Notepad");
    assert_eq!(
        score_window("notes.txt", &plain).map(|s| s.score),
        Some(1110)
    );
    assert!(score_window("wx", &plain).is_none());
}

#[test]
fn empty_query_never_triggers_pinyin() {
    let scored = score_window("", &wechat()).expect("空查询返回 0 分");
    assert_eq!(scored.score, 0);
    assert!(scored.title_hits.is_empty());
    assert!(scored.exe_hits.is_empty());
    assert!(score_window("   \t ", &wechat()).is_some_and(|s| s.score == 0));
    assert!(match_names("").is_empty());
    assert!(match_names("w1").is_empty());
    assert!(match_names("微").is_empty());
}

#[test]
fn pinyin_score_does_not_exceed_prefix_match() {
    // 同一窗口，精确中文查询 1200 分，拼音 1200 分，二者同级。
    let exact = score_window("微信", &wechat()).expect("精确命中");
    let pinyin = score_window("wx", &wechat()).expect("拼音命中");
    assert_eq!(exact.score, 1200);
    assert_eq!(pinyin.score, 1200);

    // 前缀匹配 1200，拼音不高于它。
    let prefix_item = item("微信 wechat", "WeChat.exe", "WeChatMainWndForPC");
    let prefix = score_window("微信", &prefix_item).expect("前缀命中");
    let pinyin = score_window("wx", &prefix_item).expect("拼音命中");
    assert_eq!(prefix.score, 1200);
    assert!(pinyin.score <= prefix.score);
}
