//! 静态检查（不变量 16，见 `docs/rust-design.md`）：`StateCell` 的借用作用域里不得出现会同步重入
//! 窗口过程的调用。
//!
//! 扫描 `src/` 下全部源码，找出 `.with(|..| ..)` 与 `.try_with(|..| ..)` 的闭包体，报告其中出现的
//! 重入型 Win32 API 及本项目里的封装。注释与字符串字面量不参与匹配。
//!
//! 这个检查只能发现「直接写在借用作用域里的调用」；作用域里调用了别的方法、而那个方法内部再去
//! 调 Win32 的情况查不出来，那种靠代码评审和 `dropped_messages` 计数兜底。

use std::fs;
use std::path::{Path, PathBuf};

/// 会同步重入本线程窗口过程的调用（Win32 API 及本项目里的封装）；出现在借用作用域里即失败。
const BANNED: &[&str] = &[
    "SetWindowTextW",
    "ShowWindow",
    "SetWindowPos",
    "MoveWindow",
    "SetFocus",
    "SetForegroundWindow",
    "SendMessageW",
    "SendMessageTimeoutW",
    "TrackPopupMenu",
    "DestroyWindow",
    "MessageBoxW",
    "GetWindowTextW",
    "GetWindowTextLengthW",
    "SetWindowSubclass",
    "RemoveWindowSubclass",
    "UpdateWindow",
    "RedrawWindow",
    "GetMessageW",
    "PeekMessageW",
    "WaitMessage",
    "Shell_NotifyIconW",
    "flash_window",
    "force_foreground",
    "activate_window",
    "collect_windows",
    "monitor_at_mouse",
    "open_file",
    "locate_file",
    "record_use",
    "re_add",
    "pick_menu",
];

/// 不会主动重入、但属于窗口相关 FFI 的调用；只提示，不失败。
const REVIEW: &[&str] = &[
    "InvalidateRect",
    "ValidateRect",
    "SetTimer",
    "KillTimer",
    "GetDC",
    "ReleaseDC",
    "BeginPaint",
    "EndPaint",
];

#[derive(Debug, Default, PartialEq, Eq)]
struct Findings {
    /// `(行号, 标识符)`：借用作用域里的重入型调用。
    banned: Vec<(usize, String)>,
    /// `(行号, 标识符)`：借用作用域里的窗口相关 FFI，供人工复核。
    review: Vec<(usize, String)>,
    /// 扫描到的借用闭包数量。
    scopes: usize,
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// 把注释与字符串/字符字面量的内容替换成空格（保留长度与换行，便于报告行号）。
fn strip_literals(src: &str) -> Vec<char> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = chars.clone();
    let blank = |out: &mut Vec<char>, start: usize, end: usize| {
        for slot in out.iter_mut().take(end.min(chars.len())).skip(start) {
            if *slot != '\n' {
                *slot = ' ';
            }
        }
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut next = i + 1;
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            let start = i;
            let mut j = i;
            while j < chars.len() && chars[j] != '\n' {
                j += 1;
            }
            blank(&mut out, start, j);
            next = j;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            // 块注释（支持嵌套）。
            let start = i;
            let mut j = i;
            let mut depth = 0usize;
            while j < chars.len() {
                if chars[j] == '/' && chars.get(j + 1) == Some(&'*') {
                    depth += 1;
                    j += 2;
                } else if chars[j] == '*' && chars.get(j + 1) == Some(&'/') {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(&mut out, start, j);
            next = j;
        } else if c == 'r'
            && (i == 0 || !is_ident_char(chars[i - 1]))
            && (chars.get(i + 1) == Some(&'"') || chars.get(i + 1) == Some(&'#'))
        {
            // 原始字符串：r"…" 或 r#"…"#。
            let start = i;
            let mut j = i + 1;
            let mut hashes = 0usize;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                let mut k = j + 1;
                while k < chars.len() {
                    if chars[k] == '"' && (1..=hashes).all(|d| chars.get(k + d) == Some(&'#')) {
                        k += hashes;
                        break;
                    }
                    k += 1;
                }
                blank(&mut out, start, k + 1);
                next = k + 1;
            }
        } else if c == '"' {
            let start = i;
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j] == '\\' {
                    j += 2;
                    continue;
                }
                if chars[j] == '"' {
                    break;
                }
                j += 1;
            }
            blank(&mut out, start, j + 1);
            next = j + 1;
        } else if c == '\'' {
            // 字符字面量（一个字符，或 \n、\x41、\u{..} 这类转义）；lifetime（如 'a）原样保留。
            let mut j = i + 1;
            if chars.get(j) == Some(&'\\') {
                j += 2;
                if chars.get(j - 1) == Some(&'x') {
                    j += 2;
                } else if chars.get(j - 1) == Some(&'u') && chars.get(j) == Some(&'{') {
                    j += 1;
                    while chars.get(j).is_some_and(|&c| c != '}') {
                        j += 1;
                    }
                    j += 1;
                }
            } else {
                j += 1;
            }
            if chars.get(j) == Some(&'\'') {
                blank(&mut out, i, j + 1);
                next = j + 1;
            }
        }
        i = next;
    }
    out
}

/// 从 `open`（必须是 `(`、`[` 或 `{`）起找到同类的闭合括号。
fn matching_bracket(text: &[char], open: usize) -> Option<usize> {
    let (o, c) = match text.get(open)? {
        '(' => ('(', ')'),
        '[' => ('[', ']'),
        '{' => ('{', '}'),
        _ => return None,
    };
    let mut depth = 0usize;
    for (i, &ch) in text.iter().enumerate().skip(open) {
        if ch == o {
            depth += 1;
        } else if ch == c {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// 扫描一段源码。
fn scan(src: &str) -> Findings {
    let text = strip_literals(src);
    let mut line_starts = vec![0usize];
    for (index, ch) in src.char_indices() {
        if ch == '\n' {
            line_starts.push(index + 1);
        }
    }
    let line_of = |index: usize| -> usize {
        let byte = src.char_indices().nth(index).map_or(src.len(), |(b, _)| b);
        line_starts.partition_point(|&start| start <= byte)
    };
    let mut findings = Findings::default();

    let mut i = 0;
    while i < text.len() {
        let name_len = if text[i..].starts_with(&['.', 't', 'r', 'y', '_', 'w', 'i', 't', 'h', '('])
        {
            ".try_with(".len()
        } else if text[i..].starts_with(&['.', 'w', 'i', 't', 'h', '(']) {
            ".with(".len()
        } else {
            i += 1;
            continue;
        };
        let open = i + name_len - 1;
        let Some(close) = matching_bracket(&text, open) else {
            i += 1;
            continue;
        };
        // 闭包参数表：`|..|`，之后是块体 `{ .. }` 或到调用右括号为止的表达式体。
        let mut p = open + 1;
        while p < close && text[p].is_whitespace() {
            p += 1;
        }
        if text.get(p) != Some(&'|') {
            i = close;
            continue;
        }
        let mut q = p + 1;
        while q < close && text[q] != '|' {
            q += 1;
        }
        let mut body_start = q + 1;
        while body_start < close && text[body_start].is_whitespace() {
            body_start += 1;
        }
        let body_end = if text.get(body_start) == Some(&'{') {
            let Some(end) = matching_bracket(&text, body_start) else {
                i = close;
                continue;
            };
            end
        } else {
            close
        };
        findings.scopes += 1;

        let mut ident = String::new();
        let mut ident_start = 0usize;
        for (k, &ch) in text.iter().enumerate().take(body_end + 1).skip(body_start) {
            if is_ident_char(ch) {
                if ident.is_empty() {
                    ident_start = k;
                }
                ident.push(ch);
            } else if !ident.is_empty() {
                if BANNED.contains(&ident.as_str()) {
                    findings.banned.push((line_of(ident_start), ident.clone()));
                } else if REVIEW.contains(&ident.as_str()) {
                    findings.review.push((line_of(ident_start), ident.clone()));
                }
                ident.clear();
            }
        }
        i = close;
    }
    findings
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn scanner_detects_violations_in_sample() {
    let sample = r##"
        fn f<'a>(cell: &StateCell<S>, text: &'a str) {
            // 注释里的 SetWindowTextW 不算。
            let text = "字符串里的 ShowWindow 也不算";
            let raw = r#"原始字符串里的 DestroyWindow"#;
            let ch = 'x';
            let esc = '\'';
            let uni = '\u{1F600}';
            let _ = cell.with(|state| {
                unsafe { SetWindowTextW(state.edit, text) };
                SetTimer(state.hwnd, 1, 10, None);
            });
            let _ = cell.try_with(|state| state.painter.paint(1, &state.model, &state.theme));
            let _ = cell.with(|state| state.a = SendMessageW(1, 2, None, None).0);
            let _ = cell.with(|_| { state.x = trackPopupMenu_fake; });
        }
    "##;
    let findings = scan(sample);
    assert_eq!(findings.scopes, 4, "应识别出 4 个借用作用域");
    let banned: Vec<&str> = findings.banned.iter().map(|(_, n)| n.as_str()).collect();
    assert_eq!(banned, ["SetWindowTextW", "SendMessageW"]);
    assert_eq!(
        findings
            .review
            .iter()
            .map(|(_, n)| n.as_str())
            .collect::<Vec<_>>(),
        ["SetTimer"]
    );
}

#[test]
fn statecell_borrow_scopes_avoid_reentrant_calls() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "没有找到源码目录 {root:?}");

    let mut failures = Vec::new();
    let mut notes = Vec::new();
    let mut scopes = 0usize;
    for path in &files {
        let src = fs::read_to_string(path).unwrap_or_else(|e| panic!("读取 {path:?} 失败：{e}"));
        let shown = path.display().to_string();
        let findings = scan(&src);
        scopes += findings.scopes;
        for (line, name) in &findings.banned {
            failures.push(format!("{shown}:{line}: 借用作用域里调用了 {name}"));
        }
        for (line, name) in &findings.review {
            notes.push(format!(
                "{shown}:{line}: 借用作用域里出现 {name}（请确认它不会重入）"
            ));
        }
    }
    for note in &notes {
        eprintln!("复核提示：{note}");
    }
    eprintln!("已扫描 {} 个源码文件、{scopes} 个借用作用域", files.len());
    assert!(
        failures.is_empty(),
        "以下调用会在 StateCell 借用期间重入窗口过程（不变量 16）：\n{}",
        failures.join("\n")
    );
}
