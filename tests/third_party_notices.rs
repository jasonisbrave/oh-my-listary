//! 校验仓库根的 `THIRD_PARTY_NOTICES.md` 覆盖了 `Cargo.lock` 里的全部依赖包。
//!
//! 目的：以后新增、升级或删除依赖却忘了同步第三方许可说明表格时，这里直接失败。
//! 只认说明文件里 Markdown 表格行的 `| 名称 | 版本 |`，正文提及或名字作为别的包名/
//! URL 的子串出现都不算覆盖。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 仓库根目录（本测试文件位于 `tests/` 下一层）。
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// 包标识：`(包名, 版本)`。
type Package = (String, String);

/// 从 `Cargo.lock` 文本中解析出全部 `[[package]]` 的 `(name, version)`（去掉根包 `oml`）。
/// 同一包名的多个版本（如 `syn`）各自保留一条。
fn parse_lock_packages(text: &str) -> Vec<Package> {
    let mut packages: Vec<Package> = Vec::new();
    let mut current_name: Option<String> = None;
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            current_name = None;
            in_package = true;
            continue;
        }
        if line.starts_with('[') {
            current_name = None;
            in_package = false;
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name = \"") {
            let Some(name) = rest.strip_suffix('"') else {
                panic!("Cargo.lock 中无法解析的 name 行：{line}");
            };
            current_name = Some(name.to_string());
        } else if let Some(rest) = line.strip_prefix("version = \"") {
            let Some(version) = rest.strip_suffix('"') else {
                panic!("Cargo.lock 中无法解析的 version 行：{line}");
            };
            let Some(name) = current_name.take() else {
                panic!("Cargo.lock 中 version 之前缺少 name：{line}");
            };
            if name != "oml" {
                packages.push((name, version.to_string()));
            }
        }
    }
    packages
}

/// 解析 `THIRD_PARTY_NOTICES.md` 中所有 `| 名称 | 版本 | ... |` 表格行的 `(名称, 版本)`。
/// 表头、分隔行和正文都不计入。
fn parse_notices_table(text: &str) -> Vec<Package> {
    let mut packages: Vec<Package> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('|') || !line.ends_with('|') {
            continue;
        }
        let cells: Vec<&str> = line
            .split('|')
            .skip(1)
            .take(line.split('|').count().saturating_sub(2))
            .map(str::trim)
            .collect();
        if cells.len() < 2 {
            continue;
        }
        let name = cells[0];
        let version = cells[1];
        // 表头（| crate | 版本 | ... |）与分隔行（| --- | --- | ... |）。
        if name.is_empty() || name == "crate" || version == "版本" {
            continue;
        }
        if name.chars().all(|c| c == '-' || c == ':') {
            continue;
        }
        // 版本列必须是完整版本号本身，避免表头/说明行误入。
        if version.is_empty() || !version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        packages.push((name.to_string(), version.to_string()));
    }
    packages
}

/// 按多重集合比较：返回 `(说明文件缺少的包, 说明文件中多出的包)`。
fn diff_packages(lock: &[Package], notices: &[Package]) -> (Vec<Package>, Vec<Package>) {
    fn counts(packages: &[Package]) -> BTreeMap<Package, usize> {
        let mut map = BTreeMap::new();
        for package in packages {
            *map.entry(package.clone()).or_insert(0) += 1;
        }
        map
    }

    let lock_counts = counts(lock);
    let notice_counts = counts(notices);
    let mut missing = Vec::new();
    for (package, lock_count) in &lock_counts {
        let notice_count = notice_counts.get(package).copied().unwrap_or(0);
        for _ in 0..lock_count.saturating_sub(notice_count) {
            missing.push(package.clone());
        }
    }
    let mut extra = Vec::new();
    for (package, notice_count) in &notice_counts {
        let lock_count = lock_counts.get(package).copied().unwrap_or(0);
        for _ in 0..notice_count.saturating_sub(lock_count) {
            extra.push(package.clone());
        }
    }
    (missing, extra)
}

/// 纯函数入口：比较 `Cargo.lock` 文本与说明文件文本，返回 `(缺少, 多余)`。
fn compare_notices(lock_text: &str, notices_text: &str) -> (Vec<Package>, Vec<Package>) {
    let lock = parse_lock_packages(lock_text);
    assert!(
        !lock.is_empty(),
        "Cargo.lock 中没解析到任何依赖包，解析逻辑可能失效"
    );
    let notices = parse_notices_table(notices_text);
    diff_packages(&lock, &notices)
}

fn read_repo_file(name: &str) -> String {
    let path = repo_root().join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", path.display()))
}

fn format_packages(packages: &[Package]) -> String {
    packages
        .iter()
        .map(|(name, version)| format!("{name} {version}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn notices_cover_every_locked_package() {
    let lock = read_repo_file("Cargo.lock");
    let notices = read_repo_file("THIRD_PARTY_NOTICES.md");
    let (missing, extra) = compare_notices(&lock, &notices);

    assert!(
        missing.is_empty(),
        "THIRD_PARTY_NOTICES.md 表格缺少以下依赖包：{}；新增或升级依赖后请同步更新表格",
        format_packages(&missing)
    );
    assert!(
        extra.is_empty(),
        "THIRD_PARTY_NOTICES.md 表格多出以下 Cargo.lock 中已不存在的依赖包：{}；删除或降级依赖后请同步更新表格",
        format_packages(&extra)
    );
}

#[test]
fn notices_explain_bundled_sqlite() {
    let notices = read_repo_file("THIRD_PARTY_NOTICES.md");
    assert!(
        notices.contains("SQLite"),
        "THIRD_PARTY_NOTICES.md 未说明随包编译的 SQLite"
    );
    assert!(
        notices.contains("public domain"),
        "THIRD_PARTY_NOTICES.md 未说明 SQLite 处于 public domain"
    );
}

fn lock_block(packages: &[(&str, &str)]) -> String {
    packages
        .iter()
        .map(|(name, version)| format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"))
        .collect()
}

fn notices_table(packages: &[(&str, &str)], extra_body: &str) -> String {
    let mut text =
        String::from("| crate | 版本 | 许可证 | 上游地址 |\n| --- | --- | --- | --- |\n");
    for (name, version) in packages {
        text.push_str(&format!(
            "| {name} | {version} | MIT | https://example.invalid/{name} |\n"
        ));
    }
    text.push_str(extra_body);
    text
}

#[test]
fn compare_accepts_matching_multiset_with_duplicate_syn() {
    let lock = format!(
        "{}\n[[package]]\nname = \"oml\"\nversion = \"0.2.0-dev\"\n",
        lock_block(&[("serde", "1.0.230"), ("syn", "2.0.119"), ("syn", "3.0.10")])
    );
    let notices = notices_table(
        &[("serde", "1.0.230"), ("syn", "2.0.119"), ("syn", "3.0.10")],
        "",
    );
    assert_eq!(compare_notices(&lock, &notices), (vec![], vec![]));
}

#[test]
fn compare_rejects_missing_row_even_when_name_appears_elsewhere() {
    let lock = lock_block(&[("cc", "1.15.0"), ("find-msvc-tools", "0.1.18")]);
    // find-msvc-tools 的 URL 里含 "cc-rs"，正文也提到 cc，但 cc 自己的表格行缺失。
    let notices = notices_table(
        &[("find-msvc-tools", "0.1.18")],
        "\n正文提及 cc 1.15.0 和 libsqlite3-sys 0.41.0。\n",
    );
    let (missing, extra) = compare_notices(&lock, &notices);
    assert_eq!(
        missing,
        vec![("cc".to_string(), "1.15.0".to_string())],
        "整行缺失时不能因为正文或 URL 子串而通过"
    );
    assert!(extra.is_empty());
}

#[test]
fn compare_rejects_version_drift() {
    let lock = lock_block(&[("serde", "1.0.230")]);
    let notices = notices_table(&[("serde", "1.0.229")], "");
    let (missing, extra) = compare_notices(&lock, &notices);
    assert_eq!(missing, vec![("serde".to_string(), "1.0.230".to_string())]);
    assert_eq!(extra, vec![("serde".to_string(), "1.0.229".to_string())]);
}

#[test]
fn compare_rejects_substring_only_mentions() {
    let lock = lock_block(&[("thiserror", "2.0.21")]);
    let notices = notices_table(
        &[("thiserror-impl", "2.0.21")],
        "\n正文：thiserror 2.0.21\n",
    );
    let (missing, _) = compare_notices(&lock, &notices);
    assert_eq!(
        missing,
        vec![("thiserror".to_string(), "2.0.21".to_string())],
        "thiserror-impl 表格行是子串，不能算覆盖 thiserror"
    );
}

#[test]
fn compare_rejects_body_mention_without_table_row() {
    let lock = lock_block(&[("libsqlite3-sys", "0.41.0")]);
    let notices = notices_table(
        &[("rusqlite", "0.44.0")],
        "\n`libsqlite3-sys` 在构建时编译 SQLite 0.41.0。\n",
    );
    let lock2 = format!("{lock}{}", lock_block(&[("rusqlite", "0.44.0")]));
    let (missing, _) = compare_notices(&lock2, &notices);
    assert_eq!(
        missing,
        vec![("libsqlite3-sys".to_string(), "0.41.0".to_string())],
        "正文提及不算表格覆盖"
    );
}

#[test]
fn compare_rejects_missing_duplicate_version_row() {
    let lock = lock_block(&[("syn", "2.0.119"), ("syn", "3.0.10")]);
    let notices = notices_table(&[("syn", "2.0.119")], "");
    let (missing, _) = compare_notices(&lock, &notices);
    assert_eq!(missing, vec![("syn".to_string(), "3.0.10".to_string())]);
}
