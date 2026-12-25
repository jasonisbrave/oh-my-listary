//! 索引范围兜底：`rescan_tree` / `MaintOp::RescanTree` 对配置根范围外的路径为空操作。
//!
//! 覆盖：
//! - (a) 配置根为临时目录 A，对兄弟目录 B 调 `rescan_tree(B)` 返回 `Ok(0)`，索引为空，
//!   搜索不到 B 下的文件；
//! - (b) `run_maintenance(&[MaintOp::RescanTree(B)])` 把 B 计入 `done`，行数不变；
//! - (c) 配置根范围内的 `rescan_tree(A)` 与 `run_maintenance(RescanTree(A))` 正常收录；
//! - (d) 配置根的前缀路径（如 `...\r` 与 `...\ro`）不算在范围内，仍是空操作；
//! - (e) 索引里已有行时，对范围外路径重扫不会删掉或改动已有行。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use oml::indexer::{FileIndex, MaintOp};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "oml-rust-test-scope-{}-{tag}-{sequence}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建测试临时目录");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_file(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建父目录");
    }
    fs::write(path, b"x").expect("写临时文件");
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn open_index(data_dir: &Path, roots: &[&Path]) -> FileIndex {
    let roots: Vec<String> = roots.iter().map(|root| path_string(root)).collect();
    FileIndex::open(data_dir, Some(&roots), &[], &[]).expect("打开索引")
}

fn search_names(index: &FileIndex, query: &str) -> Vec<String> {
    index
        .search(&[query.to_string()], 20)
        .into_iter()
        .map(|hit| hit.name)
        .collect()
}

/// (a) + (e)：范围外路径空操作、索引为空、搜索无命中；已有行后重扫范围外路径行数不变。
#[test]
fn out_of_scope_rescan_tree_is_noop_and_keeps_entries() {
    let temp = TempDir::new("tree-out-of-scope");
    let root_a = temp.path.join("root_a");
    let sibling_b = temp.path.join("sibling_b");
    let data_dir = temp.path.join("data");
    write_file(&root_a.join("alpha_marker.txt"));
    write_file(&sibling_b.join("bravo_marker.txt"));
    let index = open_index(&data_dir, &[&root_a]);

    let result = index
        .rescan_tree(&path_string(&sibling_b))
        .expect("范围外 rescan_tree 应返回 Ok");
    assert_eq!(result, 0, "范围外路径应返回 Ok(0)");
    assert_eq!(index.stats().entries, 0, "范围外重扫不应写入任何行");
    assert!(
        search_names(&index, "bravo_marker").is_empty(),
        "搜索不应命中配置根之外的文件"
    );

    let inserted = index
        .rescan_tree(&path_string(&root_a))
        .expect("范围内 rescan_tree 应成功");
    assert!(inserted > 0, "范围内 rescan_tree 应收录行");
    let before = index.stats();
    assert!(before.entries > 0);
    assert_eq!(
        search_names(&index, "alpha_marker"),
        vec!["alpha_marker.txt".to_string()]
    );

    let again = index
        .rescan_tree(&path_string(&sibling_b))
        .expect("再次对范围外路径 rescan_tree 应返回 Ok");
    assert_eq!(again, 0);
    assert_eq!(
        index.stats().entries,
        before.entries,
        "范围外重扫不得删除或新增已有行"
    );
    assert_eq!(
        search_names(&index, "alpha_marker"),
        vec!["alpha_marker.txt".to_string()],
        "已有行应原样保留"
    );
    assert!(
        search_names(&index, "bravo_marker").is_empty(),
        "范围外重扫后仍不应出现 B 的文件"
    );
}

/// (b)：`run_maintenance` 中范围外的 `RescanTree` 计入 `done`，行数不变。
#[test]
fn maintenance_out_of_scope_rescan_tree_counts_done_without_changes() {
    let temp = TempDir::new("tree-maint-out-of-scope");
    let root_a = temp.path.join("root_a");
    let sibling_b = temp.path.join("sibling_b");
    let data_dir = temp.path.join("data");
    write_file(&root_a.join("alpha_marker.txt"));
    write_file(&sibling_b.join("bravo_marker.txt"));
    let index = open_index(&data_dir, &[&root_a]);
    let sibling_b_string = path_string(&sibling_b);

    let outcome = index
        .run_maintenance(&[MaintOp::RescanTree(sibling_b_string.clone())])
        .expect("维护调用应成功");
    assert_eq!(outcome.done, vec![sibling_b_string.clone()]);
    assert!(outcome.failed.is_empty());
    assert!(outcome.deferred.is_empty());
    assert_eq!(index.stats().entries, 0, "空索引不应因范围外维护写入行");

    index
        .rescan_tree(&path_string(&root_a))
        .expect("范围内 rescan_tree 应成功");
    let before = index.stats();

    let outcome = index
        .run_maintenance(&[MaintOp::RescanTree(sibling_b_string.clone())])
        .expect("维护调用应成功");
    assert_eq!(outcome.done, vec![sibling_b_string]);
    assert_eq!(
        index.stats().entries,
        before.entries,
        "范围外维护不得改变已有行数"
    );
    assert_eq!(
        search_names(&index, "alpha_marker"),
        vec!["alpha_marker.txt".to_string()]
    );
    assert!(search_names(&index, "bravo_marker").is_empty());
}

/// (c)：配置根范围内的 `rescan_tree` 与 `run_maintenance(RescanTree)` 正常收录。
#[test]
fn in_scope_rescan_tree_and_maintenance_index_normally() {
    let temp = TempDir::new("tree-in-scope");
    let root_a = temp.path.join("root_a");
    let data_dir = temp.path.join("data");
    write_file(&root_a.join("alpha_marker.txt"));
    write_file(&root_a.join("sub").join("nested_marker.txt"));
    let index = open_index(&data_dir, &[&root_a]);
    let root_a_string = path_string(&root_a);

    let inserted = index
        .rescan_tree(&root_a_string)
        .expect("范围内 rescan_tree 应成功");
    assert!(inserted > 0, "范围内 rescan_tree 应收录行");
    let after_tree = index.stats();
    assert!(after_tree.entries > 0);
    assert_eq!(
        search_names(&index, "alpha_marker"),
        vec!["alpha_marker.txt".to_string()]
    );
    assert_eq!(
        search_names(&index, "nested_marker"),
        vec!["nested_marker.txt".to_string()]
    );

    let outcome = index
        .run_maintenance(&[MaintOp::RescanTree(root_a_string.clone())])
        .expect("范围内维护应成功");
    assert_eq!(outcome.done, vec![root_a_string]);
    assert!(outcome.failed.is_empty());
    assert!(outcome.deferred.is_empty());
    assert_eq!(
        index.stats().entries,
        after_tree.entries,
        "重复重扫范围内根不应改变行数"
    );
    assert_eq!(
        search_names(&index, "alpha_marker"),
        vec!["alpha_marker.txt".to_string()]
    );
}

/// (d)：配置根的前缀路径（`...\r` 与 `...\ro`）不在范围内，仍是空操作。
#[test]
fn prefix_of_configured_root_is_out_of_scope() {
    let temp = TempDir::new("tree-prefix");
    let prefix_dir = temp.path.join("r");
    let root_dir = temp.path.join("ro");
    let data_dir = temp.path.join("data");
    write_file(&prefix_dir.join("prefix_marker.txt"));
    write_file(&root_dir.join("root_marker.txt"));
    let index = open_index(&data_dir, &[&root_dir]);
    let prefix_string = path_string(&prefix_dir);
    let root_string = path_string(&root_dir);

    let result = index
        .rescan_tree(&prefix_string)
        .expect("前缀路径 rescan_tree 应返回 Ok");
    assert_eq!(result, 0);
    assert_eq!(index.stats().entries, 0);
    assert!(search_names(&index, "prefix_marker").is_empty());

    let outcome = index
        .run_maintenance(&[MaintOp::RescanTree(prefix_string.clone())])
        .expect("前缀路径维护应成功");
    assert_eq!(outcome.done, vec![prefix_string.clone()]);
    assert_eq!(index.stats().entries, 0);

    index
        .rescan_tree(&root_string)
        .expect("范围内 rescan_tree 应成功");
    let before = index.stats();
    assert!(before.entries > 0);
    assert_eq!(
        search_names(&index, "root_marker"),
        vec!["root_marker.txt".to_string()]
    );

    let result = index
        .rescan_tree(&prefix_string)
        .expect("前缀路径 rescan_tree 应返回 Ok");
    assert_eq!(result, 0);
    assert_eq!(
        index.stats().entries,
        before.entries,
        "前缀路径重扫不得改动已有行"
    );
    assert!(search_names(&index, "prefix_marker").is_empty());
    assert_eq!(
        search_names(&index, "root_marker"),
        vec!["root_marker.txt".to_string()]
    );
}
