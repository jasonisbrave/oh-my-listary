//! 校验仓库根的 `THIRD_PARTY_NOTICES.md` 覆盖了 `Cargo.lock` 里的全部依赖包。
//!
//! 目的：以后新增依赖却忘了补第三方许可说明时，这里直接失败。

use std::path::{Path, PathBuf};

/// 仓库根目录（本测试文件位于 `tests/` 下一层）。
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// 从 `Cargo.lock` 里解析出全部包名（去掉根包 `oml`），保持首次出现顺序去重。
fn lock_package_names() -> Vec<String> {
    let lock_path = repo_root().join("Cargo.lock");
    let text = std::fs::read_to_string(&lock_path)
        .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", lock_path.display()));

    let mut names: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("name = \"") else {
            continue;
        };
        let Some(name) = rest.strip_suffix('"') else {
            panic!("Cargo.lock 中无法解析的 name 行：{line}");
        };
        if name == "oml" || names.iter().any(|seen| seen == name) {
            continue;
        }
        names.push(name.to_string());
    }

    assert!(
        !names.is_empty(),
        "Cargo.lock 中没解析到任何依赖包，解析逻辑可能失效"
    );
    names
}

fn read_notices() -> String {
    let path = repo_root().join("THIRD_PARTY_NOTICES.md");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", path.display()))
}

#[test]
fn notices_cover_every_locked_package() {
    let notices = read_notices();
    let missing: Vec<String> = lock_package_names()
        .into_iter()
        .filter(|name| !notices.contains(name.as_str()))
        .collect();

    assert!(
        missing.is_empty(),
        "THIRD_PARTY_NOTICES.md 缺少以下依赖包：{}；新增或升级依赖后请同步更新说明",
        missing.join(", ")
    );
}

#[test]
fn notices_explain_bundled_sqlite() {
    let notices = read_notices();
    assert!(
        notices.contains("SQLite"),
        "THIRD_PARTY_NOTICES.md 未说明随包编译的 SQLite"
    );
    assert!(
        notices.contains("public domain"),
        "THIRD_PARTY_NOTICES.md 未说明 SQLite 处于 public domain"
    );
}
