//! 文件打开与定位测试。
//!
//! Python `tests/test_launcher.py` 覆盖的是 `oml start` 启动器拼装（`pythonw`/`DETACHED_PROCESS` 等），
//! 与 Rust 版 `open_file` / `locate_file` 无对应关系，因此这里直接覆盖 Rust 行为；
//! 会真实拉起文件或资源管理器的用例标记 `#[ignore]`。

use std::fs;
use std::path::Path;

use oml::filesearch::FileHit;
use oml::launcher::{locate_file, open_file};

fn file_hit(path: &Path) -> FileHit {
    let name = path
        .file_name()
        .expect("测试路径应有文件名")
        .to_string_lossy()
        .into_owned();
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    FileHit {
        name,
        parent,
        is_dir: false,
        is_drive: false,
    }
}

#[test]
fn locate_file_missing_path_returns_error_with_path() {
    let dir = std::env::temp_dir().join("oml_launcher_missing_dir_0123456789");
    let path = dir.join("no_such_file.txt");
    let hit = file_hit(&path);
    let err = locate_file(&hit).expect_err("不存在的路径应返回错误");
    assert!(err.contains("定位文件失败"), "err={err}");
    assert!(
        err.contains(&path.to_string_lossy().to_string()),
        "err={err}"
    );
}

#[test]
fn locate_file_empty_path_returns_error() {
    let hit = FileHit {
        name: String::new(),
        parent: String::new(),
        is_dir: false,
        is_drive: false,
    };
    let err = locate_file(&hit).expect_err("空路径应返回错误");
    assert!(err.contains("定位文件失败"), "err={err}");
}

#[test]
fn open_file_failure_returns_error_with_path() {
    let dir = std::env::temp_dir().join("oml_launcher_missing_open_dir_0123456789");
    let path = dir.join("no_such_file.oml_missing_launcher_test_ext");
    let hit = file_hit(&path);
    let err = open_file(&hit).expect_err("不存在的文件应返回错误");
    assert!(err.contains("打开文件失败"), "err={err}");
    assert!(
        err.contains(&path.to_string_lossy().to_string()),
        "err={err}"
    );
}

#[test]
#[ignore = "真实打开文件，会拉起系统默认程序"]
fn real_open_file_opens_created_file() {
    let path = std::env::temp_dir().join("oml_launcher_open_test.txt");
    fs::write(&path, "oh-my-listary launcher test").expect("写入临时文件");
    let hit = file_hit(&path);
    let result = open_file(&hit);
    let _ = fs::remove_file(&path);
    result.expect("打开临时文件应成功");
}

#[test]
#[ignore = "真实定位文件，会拉起资源管理器"]
fn real_locate_file_reveals_created_file() {
    let path = std::env::temp_dir().join("oml_launcher_locate_test.txt");
    fs::write(&path, "oh-my-listary launcher test").expect("写入临时文件");
    let hit = file_hit(&path);
    let result = locate_file(&hit);
    let _ = fs::remove_file(&path);
    result.expect("定位临时文件应成功");
}
