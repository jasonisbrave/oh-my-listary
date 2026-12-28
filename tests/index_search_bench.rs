//! 自建文件索引的百万行检索基准（时延与 top-50 召回）。
//!
//! 默认 `#[ignore]`，手动运行：
//! `cargo test --test index_search_bench -- --ignored --nocapture`
//!
//! 环境变量：
//! - `OML_BENCH_ROWS`：合成数据行数，默认 1_000_000；
//! - `OML_BENCH_ITERS`：每个查询的计时重复次数，默认 20；
//! - `OML_BENCH_DB`：现成索引库路径（先复制到临时目录，只用副本，不修改源文件）；
//! - `OML_BENCH_OUT`：把结果报告同时写入该文件。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use oml::filesearch::{FileHit, rank_file_hits};
use oml::indexer::{CANDIDATE_CAP, CANDIDATE_FACTOR, FileIndex, INDEX_FILENAME, SCHEMA_VERSION};
use rusqlite::{Connection, params, params_from_iter};

const DEFAULT_ROWS: u64 = 1_000_000;
const DEFAULT_ITERS: usize = 20;
const RESULT_LIMIT: usize = 50;
const RECALL_SKIP_THRESHOLD: i64 = 500_000;
const SEED: u64 = 0x9E37_79B9_7F4A_7C15;

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 基准专用临时目录，Drop 时兜底清理。
struct TempDir {
    path: PathBuf,
    active: bool,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("oml-bench-{tag}-{}-{sequence}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("创建基准临时目录失败");
        Self { path, active: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// 显式清理并返回（路径, 是否清理干净）。
    fn cleanup(mut self) -> (PathBuf, bool) {
        let path = self.path.clone();
        let _ = fs::remove_dir_all(&path);
        self.active = false;
        let cleaned = !path.exists();
        (path, cleaned)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// 简单线性同余伪随机数（不引入第三方依赖）。
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, upper: u32) -> u32 {
        if upper == 0 {
            return 0;
        }
        self.next_u32() % upper
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u64>()
            .unwrap_or_else(|err| panic!("环境变量 {name} 不是非负整数：{raw}（{err}）")),
        _ => default,
    }
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 查询与 SQL 辅助
// ---------------------------------------------------------------------------

struct Query {
    label: &'static str,
    kind: &'static str,
    terms: Vec<String>,
}

fn bench_queries() -> Vec<Query> {
    vec![
        Query {
            label: "zephyrion",
            kind: "稀有词",
            terms: vec!["zephyrion".to_string()],
        },
        Query {
            label: "budget",
            kind: "中等词",
            terms: vec!["budget".to_string()],
        },
        Query {
            label: "report",
            kind: "泛词",
            terms: vec!["report".to_string()],
        },
        Query {
            label: "合同",
            kind: "中文词",
            terms: vec!["合同".to_string()],
        },
        Query {
            label: "budget 2024",
            kind: "两词 AND",
            terms: vec!["budget".to_string(), "2024".to_string()],
        },
        Query {
            label: "qzxvbnmnonexistent",
            kind: "无命中",
            terms: vec!["qzxvbnmnonexistent".to_string()],
        },
    ]
}

/// 与 `src/indexer.rs` 的 `like_escape` 保持一致。
fn like_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '%' => out.push_str("\\%"),
            '_' => out.push_str("\\_"),
            other => out.push(other),
        }
    }
    out
}

fn where_clause(terms: &[String]) -> String {
    vec!["e.name_cf LIKE ? ESCAPE '\\'"; terms.len()].join(" AND ")
}

fn like_params(terms: &[String]) -> Vec<String> {
    terms
        .iter()
        .map(|term| format!("%{}%", like_escape(term)))
        .collect()
}

fn count_hits(conn: &Connection, terms: &[String]) -> i64 {
    let sql = format!(
        "SELECT COUNT(*) FROM entries e WHERE {}",
        where_clause(terms)
    );
    let patterns = like_params(terms);
    conn.query_row(&sql, params_from_iter(patterns.iter()), |row| row.get(0))
        .expect("统计命中数失败")
}

fn fetch_all_hits(conn: &Connection, terms: &[String]) -> Vec<FileHit> {
    let sql = format!(
        "SELECT CASE WHEN substr(d.path,-1)='\\' THEN d.path || e.name ELSE d.path || '\\' || e.name END, \
         e.name, d.path, e.is_dir FROM entries e JOIN dirs d ON d.id = e.dir_id WHERE {}",
        where_clause(terms)
    );
    let patterns = like_params(terms);
    let mut statement = conn.prepare(&sql).expect("准备 oracle 查询失败");
    let rows = statement
        .query_map(params_from_iter(patterns.iter()), |row| {
            Ok(FileHit {
                name: row.get(1)?,
                parent: row.get(2)?,
                is_dir: row.get::<_, i64>(3)? != 0,
                is_drive: false,
            })
        })
        .expect("执行 oracle 查询失败");
    rows.map(|row| row.expect("读取 oracle 行失败")).collect()
}

// ---------------------------------------------------------------------------
// 合成数据
// ---------------------------------------------------------------------------

const L1_DIRS: [&str; 12] = [
    "Documents",
    "下载",
    "Projects",
    "图片",
    "工作",
    "Desktop",
    "归档",
    "Media",
    "学习",
    "Backup",
    "视频",
    "Software",
];

/// 目录词池：中英文混合，刻意避开查询词（report / budget / 合同 / 2024 / zephyrion）。
const EN_DIRS: &[&str] = &[
    "Documents",
    "Downloads",
    "Projects",
    "Pictures",
    "Desktop",
    "Work",
    "Archive",
    "Media",
    "Study",
    "Backup",
    "Videos",
    "Software",
    "Music",
    "Notes",
    "Design",
    "Clients",
    "Sources",
    "Build",
    "Config",
    "Logs",
    "Tests",
    "Docs",
    "Assets",
    "Temp",
    "Exports",
    "Imports",
    "Research",
    "Personal",
    "Shared",
    "Tools",
    "Old",
];

const CN_DIRS: &[&str] = &[
    "文档", "下载", "项目", "图片", "工作", "归档", "媒体", "学习", "备份", "视频", "软件", "音乐",
    "笔记", "设计", "客户", "源码", "构建", "配置", "日志", "测试", "资料", "素材", "临时", "导出",
    "导入", "研究", "个人", "共享", "工具", "旧版", "照片", "财务", "培训",
];

/// 文件名基础词池（同样避开查询词，避免干扰命中分布）。
const OTHER_BASES: &[&str] = &[
    "invoice",
    "meeting",
    "design",
    "project",
    "readme",
    "config",
    "setup",
    "backup",
    "photo",
    "screenshot",
    "resume",
    "notes",
    "draft",
    "final",
    "test",
    "data",
    "log",
    "archive",
    "manual",
    "guide",
    "script",
    "deploy",
    "build",
    "release",
    "client",
    "vendor",
    "contract",
    "roadmap",
    "summary",
    "index",
    "sample",
    "template",
    "export",
    "import",
    "patch",
    "driver",
    "firmware",
    "installer",
    "catalog",
    "price",
    "order",
    "stock",
    "training",
    "plan",
    "schedule",
    "weekly",
    "monthly",
    "annual",
    "document",
    "sheet",
    "slide",
    "asset",
    "recording",
    "video",
    "music",
    "profile",
    "avatar",
    "banner",
    "poster",
    "发票",
    "会议",
    "设计",
    "项目",
    "照片",
    "截图",
    "简历",
    "笔记",
    "草稿",
    "最终",
    "测试",
    "数据",
    "日志",
    "归档",
    "手册",
    "指南",
    "脚本",
    "部署",
    "构建",
    "发布",
    "客户",
    "供应商",
    "路线图",
    "总结",
    "模板",
    "导出",
    "导入",
    "补丁",
    "驱动",
    "固件",
    "安装包",
    "目录",
    "价格",
    "订单",
    "库存",
    "培训",
    "方案",
    "计划",
    "进度",
    "周报",
    "月报",
    "年报",
    "文档",
    "表格",
    "演示",
    "素材",
    "备份",
    "录音",
    "视频",
    "音乐",
    "资料",
];

/// 扩展名（重复项即权重，常见扩展名占比更高）。
const EXTENSIONS: &[&str] = &[
    "txt", "txt", "txt", "md", "md", "docx", "docx", "doc", "xlsx", "xlsx", "xls", "pptx", "pdf",
    "pdf", "pdf", "jpg", "jpg", "jpeg", "png", "png", "gif", "zip", "zip", "rar", "7z", "exe",
    "exe", "msi", "rs", "rs", "py", "py", "js", "ts", "json", "json", "yaml", "toml", "log", "log",
    "csv", "mp4", "mp3", "sql", "ps1", "bat", "dll", "ini", "html", "css", "xml", "bak", "tmp",
    "iso", "apk", "psd", "ai",
];

struct DirRow {
    path: String,
    name: String,
    parent: String,
}

fn dir_pool() -> Vec<&'static str> {
    let mut pool = Vec::with_capacity(EN_DIRS.len() + CN_DIRS.len());
    pool.extend_from_slice(EN_DIRS);
    pool.extend_from_slice(CN_DIRS);
    pool
}

/// 生成 3–5 层目录树，返回（目录行, 叶子目录路径）。
fn build_tree() -> (Vec<DirRow>, Vec<String>) {
    let base = "C:\\BenchData";
    let pool = dir_pool();
    let pool_len = pool.len();
    let mut dirs: Vec<DirRow> = Vec::new();
    let mut leaves: Vec<String> = Vec::new();

    for (i1, name1) in L1_DIRS.iter().enumerate() {
        let path1 = format!("{base}\\{name1}");
        dirs.push(DirRow {
            path: path1.clone(),
            name: (*name1).to_string(),
            parent: base.to_string(),
        });
        for k2 in 0..16usize {
            let name2 = pool[(i1 * 7 + k2) % pool_len];
            let path2 = format!("{path1}\\{name2}");
            dirs.push(DirRow {
                path: path2.clone(),
                name: name2.to_string(),
                parent: path1.clone(),
            });
            for k3 in 0..12usize {
                let name3 = pool[(i1 * 13 + k2 * 3 + k3 + 5) % pool_len];
                let path3 = format!("{path2}\\{name3}");
                dirs.push(DirRow {
                    path: path3.clone(),
                    name: name3.to_string(),
                    parent: path2.clone(),
                });
                if (i1 + k2 + k3) % 3 == 0 {
                    for k4 in 0..8usize {
                        let name4 = pool[(i1 * 5 + k2 * 11 + k3 * 7 + k4 + 17) % pool_len];
                        let path4 = format!("{path3}\\{name4}");
                        dirs.push(DirRow {
                            path: path4.clone(),
                            name: name4.to_string(),
                            parent: path3.clone(),
                        });
                        if (k4 + k3) % 4 == 0 {
                            for k5 in 0..5usize {
                                let name5 =
                                    pool[(i1 * 3 + k2 * 9 + k3 * 5 + k4 * 2 + k5 + 23) % pool_len];
                                let path5 = format!("{path4}\\{name5}");
                                dirs.push(DirRow {
                                    path: path5.clone(),
                                    name: name5.to_string(),
                                    parent: path4.clone(),
                                });
                                leaves.push(path5);
                            }
                        } else {
                            leaves.push(path4);
                        }
                    }
                } else {
                    leaves.push(path3);
                }
            }
        }
    }
    (dirs, leaves)
}

/// 生成单个文件名。
///
/// 分布：约 15% 含 `report`（泛词）、1% 含 `合同`（中文词）、0.4% 含 `budget`（中等词），
/// 前 7 个文件含 `zephyrion`（稀有词，命中固定为 7）。
fn generate_file_name(rng: &mut Lcg, index: u64) -> String {
    if index < 7 {
        return format!("zephyrion_note_{index}.txt");
    }
    let bucket = rng.below(1000);
    let mut base = if bucket < 150 {
        "report".to_string()
    } else if bucket < 160 {
        "合同".to_string()
    } else if bucket < 164 {
        "budget".to_string()
    } else {
        OTHER_BASES[rng.below(OTHER_BASES.len() as u32) as usize].to_string()
    };

    // 25% 追加第二个词，形成中英文混合名字。
    if rng.below(100) < 25 {
        let second = OTHER_BASES[rng.below(OTHER_BASES.len() as u32) as usize];
        if rng.below(2) == 0 {
            base.push('_');
        } else {
            base.push('-');
        }
        base.push_str(second);
    }

    // 数字 / 年份 / 版本号。
    let number_roll = rng.below(100);
    if number_roll < 20 {
        // 一半的带日期文件使用 2024，使 `budget 2024` 的 AND 查询有稳定命中。
        const YEARS: [&str; 6] = ["2024", "2024", "2024", "2023", "2025", "2022"];
        base.push('_');
        base.push_str(YEARS[rng.below(6) as usize]);
    } else if number_roll < 35 {
        let major = rng.below(10) + 1;
        let minor = rng.below(20);
        let patch = rng.below(20);
        if rng.below(2) == 0 {
            base.push_str(&format!("_v{major}.{minor}"));
        } else {
            base.push_str(&format!("-{major}.{minor}.{patch}"));
        }
    } else if number_roll < 55 {
        base.push('_');
        base.push_str(&format!("{:06}", rng.below(1_000_000)));
    }

    // 15% 英文首字母大写，模拟真实大小写；name_cf 仍是小写。
    if rng.below(100) < 15 {
        let mut chars = base.chars();
        if let Some(first) = chars.next()
            && first.is_ascii_lowercase()
        {
            base = format!("{}{}", first.to_ascii_uppercase(), chars.as_str());
        }
    }

    let ext = EXTENSIONS[rng.below(EXTENSIONS.len() as u32) as usize];
    format!("{base}.{ext}")
}

fn insert_entry(
    statement: &mut rusqlite::Statement<'_>,
    dir_id: i64,
    name: &str,
    is_dir: i64,
    scan_id: i64,
) -> rusqlite::Result<()> {
    let name_cf = name.to_lowercase();
    let bucket = name_cf
        .chars()
        .next()
        .map(|ch| ch.to_string())
        .unwrap_or_default();
    statement.execute(params![dir_id, name, is_dir, bucket, name_cf, scan_id])?;
    Ok(())
}

/// 用 rusqlite 直接批量写入合成数据（单事务 + prepared statement，schema v3）。
fn populate_synthetic(data_dir: &Path, rows: u64) -> (usize, usize) {
    let (dirs, leaves) = build_tree();
    let dir_count = dirs.len();
    if rows < dir_count as u64 {
        panic!("OML_BENCH_ROWS={rows} 小于合成目录树行数 {dir_count}，请调大行数");
    }
    let file_total = (rows - dir_count as u64) as usize;
    let mut conn = Connection::open(data_dir.join(INDEX_FILENAME)).expect("打开索引数据库失败");
    conn.busy_timeout(Duration::from_secs(30))
        .expect("设置忙等待失败");
    conn.execute_batch("PRAGMA synchronous=OFF;")
        .expect("关闭同步失败");

    let tx = conn.transaction().expect("开启写入事务失败");
    // 目录行：路径 → id。base 根目录不在 build_tree 的 dirs 里，按最浅路径补建。
    let mut path_to_id: HashMap<String, i64> = HashMap::new();
    let mut all_dir_paths: Vec<String> = Vec::with_capacity(dirs.len() + 1);
    let mut seen_paths: HashSet<String> = HashSet::new();
    if let Some(first) = dirs.first() {
        let base = match first.parent.rfind('\\') {
            Some(index) => first.parent[..index].to_string(),
            None => first.parent.clone(),
        };
        if seen_paths.insert(base.to_lowercase()) {
            all_dir_paths.push(base);
        }
    }
    for dir in &dirs {
        if seen_paths.insert(dir.path.to_lowercase()) {
            all_dir_paths.push(dir.path.clone());
        }
    }
    all_dir_paths.sort_by_key(|path| path.matches('\\').count());
    let insert_dir_sql = "INSERT INTO dirs (path, parent_id, name, mtime, created, file_id) \
                          VALUES (?1, ?2, ?3, 0, 0, '')";
    {
        let mut statement = tx.prepare(insert_dir_sql).expect("准备插入目录语句失败");
        for path in &all_dir_paths {
            let parent_path = match path.rfind('\\') {
                Some(index) => Some(path[..index].to_string()),
                None => None,
            };
            let parent_id = parent_path
                .as_ref()
                .and_then(|parent| path_to_id.get(&parent.to_lowercase()).copied());
            let name = match path.rfind('\\') {
                Some(index) => path[index + 1..].to_string(),
                None => path.clone(),
            };
            statement
                .execute(params![path, parent_id, name])
                .expect("插入目录行失败");
            let id = tx.last_insert_rowid();
            path_to_id.insert(path.to_lowercase(), id);
        }
    }

    let insert_sql = "INSERT OR REPLACE INTO entries \
(dir_id, name, is_dir, bucket, name_cf, scan_id) \
VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
    {
        let mut statement = tx.prepare(insert_sql).expect("准备插入语句失败");
        for dir in &dirs {
            let parent_id = path_to_id
                .get(&dir.parent.to_lowercase())
                .copied()
                .unwrap_or_else(|| panic!("缺少父目录行：{}", dir.parent));
            insert_entry(&mut statement, parent_id, &dir.name, 1, 1).expect("插入目录行失败");
        }

        let leaf_count = leaves.len();
        let per_leaf = file_total / leaf_count;
        let extra = file_total % leaf_count;
        let mut rng = Lcg::new(SEED);
        let mut file_index: u64 = 0;
        for (leaf_index, leaf) in leaves.iter().enumerate() {
            let count = if leaf_index < extra {
                per_leaf + 1
            } else {
                per_leaf
            };
            let leaf_id = path_to_id
                .get(&leaf.to_lowercase())
                .copied()
                .unwrap_or_else(|| panic!("缺少叶子目录行：{leaf}"));
            let mut used: HashSet<String> = HashSet::with_capacity(count * 2);
            for _ in 0..count {
                let mut candidate = generate_file_name(&mut rng, file_index);
                let mut suffix = 1u32;
                while !used.insert(candidate.clone()) {
                    // 同一目录内重名时附加序号，保证 (dir_id, name) 唯一。
                    candidate = format!("{}_{suffix}", generate_file_name(&mut rng, file_index));
                    suffix += 1;
                }
                file_index += 1;
                insert_entry(&mut statement, leaf_id, &candidate, 0, 1).expect("插入文件行失败");
            }
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('scan_id', '1')",
        [],
    )
    .expect("写入 meta 失败");
    for (key, value) in [
        ("count_entries", dir_count + file_total),
        ("count_dirs", dir_count),
        ("count_files", file_total),
    ] {
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value.to_string()],
        )
        .expect("写入计数 meta 失败");
    }
    tx.commit().expect("提交合成数据失败");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("检查点失败");
    (dir_count, file_total)
}

// ---------------------------------------------------------------------------
// 基准
// ---------------------------------------------------------------------------

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

fn recall_at_limit(index: &FileIndex, conn: &Connection, query: &Query, total_hits: i64) -> String {
    if total_hits > RECALL_SKIP_THRESHOLD {
        return format!("未计算（命中数 {total_hits} 超过 50 万）");
    }
    let all_hits = fetch_all_hits(conn, &query.terms);
    let query_text = query.terms.join(" ");
    let oracle: Vec<FileHit> = rank_file_hits(&query_text, &all_hits, RESULT_LIMIT)
        .into_iter()
        .map(|scored| scored.hit)
        .collect();
    let oracle_keys: HashSet<(String, String)> = oracle
        .iter()
        .map(|hit| (hit.parent.clone(), hit.name.clone()))
        .collect();
    let returned = index.search(&query.terms, RESULT_LIMIT);
    let matched = returned
        .iter()
        .filter(|hit| oracle_keys.contains(&(hit.parent.clone(), hit.name.clone())))
        .count();
    format!(
        "{:.3}（{}/{}）",
        matched as f64 / RESULT_LIMIT as f64,
        matched,
        RESULT_LIMIT
    )
}

struct BenchRow {
    label: String,
    kind: &'static str,
    hits: i64,
    candidates: i64,
    p50: f64,
    p95: f64,
    max: f64,
    recall: String,
}

fn format_table(rows: &[BenchRow]) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "{:<20} | {:<10} | {:>9} | {:>10} | {:>8} | {:>8} | {:>8} | {}",
        "查询", "类型", "命中数", "返回候选数", "p50(ms)", "p95(ms)", "max(ms)", "recall@50"
    ));
    lines.push("-".repeat(120));
    for row in rows {
        lines.push(format!(
            "{:<20} | {:<10} | {:>9} | {:>10} | {:>8.3} | {:>8.3} | {:>8.3} | {}",
            row.label, row.kind, row.hits, row.candidates, row.p50, row.p95, row.max, row.recall
        ));
    }
    lines
}

#[test]
#[ignore = "百万行索引检索基准，耗时较长；用 cargo test --test index_search_bench -- --ignored --nocapture 手动运行"]
fn bench_search_latency_and_recall() {
    let requested_rows = env_u64("OML_BENCH_ROWS", DEFAULT_ROWS);
    let iters = env_u64("OML_BENCH_ITERS", DEFAULT_ITERS as u64).max(1) as usize;
    let source_db = env_opt("OML_BENCH_DB");
    let out_path = env_opt("OML_BENCH_OUT");

    let temp = TempDir::new("index-search");
    let data_dir = temp.path().join("data");
    let empty_root = temp.path().join("empty-root");
    fs::create_dir_all(&empty_root).expect("创建临时空根目录失败");
    let roots = vec![empty_root.to_string_lossy().into_owned()];
    let db_path = data_dir.join(INDEX_FILENAME);

    let synthetic_info;
    if let Some(source) = &source_db {
        let source = PathBuf::from(source);
        if !source.is_file() {
            panic!("OML_BENCH_DB 指向的索引库不存在：{}", source.display());
        }
        fs::create_dir_all(&data_dir).expect("创建临时数据目录失败");
        fs::copy(&source, &db_path).expect("复制索引库副本失败");
        for suffix in ["-wal", "-shm"] {
            let sibling = with_suffix(&source, suffix);
            if sibling.is_file() {
                fs::copy(&sibling, with_suffix(&db_path, suffix)).expect("复制索引库附属文件失败");
            }
        }
        // 只读副本的 user_version，避免 open 时误删表；源文件始终不打开。
        let check = Connection::open(&db_path).expect("打开索引库副本失败");
        let version: i64 = check
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("读取 schema 版本失败");
        if version != i64::from(SCHEMA_VERSION) {
            panic!(
                "索引库副本 schema 版本为 {version}，与当前 SCHEMA_VERSION={SCHEMA_VERSION} 不一致"
            );
        }
        drop(check);
        synthetic_info = format!("使用现成索引库副本（源：{}）", source.display());
    } else {
        // 先用 FileIndex::open 在临时数据目录建好 schema（roots 必须是临时空目录）。
        let schema_index =
            FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("打开索引以创建 schema 失败");
        assert!(
            schema_index.close(Some(Duration::from_secs(3))),
            "关闭建表用索引失败"
        );
        drop(schema_index);

        let started = Instant::now();
        let (dir_count, file_count) = populate_synthetic(&data_dir, requested_rows);
        let elapsed = started.elapsed().as_secs_f64();
        println!(
            "合成数据写入完成：目录 {dir_count} 行，文件 {file_count} 行，耗时 {elapsed:.2} 秒"
        );
        synthetic_info =
            format!("合成数据（请求 {requested_rows} 行：目录 {dir_count}，文件 {file_count}）");
    }

    let index = FileIndex::open(&data_dir, Some(&roots), &[], &[]).expect("打开基准索引失败");
    let conn = Connection::open(&db_path).expect("打开只读统计连接失败");
    conn.busy_timeout(Duration::from_secs(30))
        .expect("设置忙等待失败");

    let actual_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .expect("统计总行数失败");
    let main_size = file_size(&db_path);
    let wal_size = file_size(&with_suffix(&db_path, "-wal"));
    let total_size = main_size + wal_size;
    let candidate_limit = (RESULT_LIMIT
        .saturating_mul(CANDIDATE_FACTOR)
        .min(CANDIDATE_CAP)) as i64;

    let mut report: Vec<String> = Vec::new();
    report.push("自建文件索引检索基准".to_string());
    report.push(format!("数据来源：{synthetic_info}"));
    report.push(format!("数据行数：{actual_rows}"));
    report.push(format!(
        "数据库文件大小：{total_size} 字节（{:.2} MB，主库 {main_size} 字节，WAL {wal_size} 字节）",
        total_size as f64 / (1024.0 * 1024.0)
    ));
    report.push(format!("SQLite 版本：{}", rusqlite::version()));
    report.push(format!(
        "每个查询：热身 3 次，计时 {iters} 次；结果上限 {RESULT_LIMIT}，SQL 候选上限 {candidate_limit}"
    ));

    let queries = bench_queries();
    let mut rows: Vec<BenchRow> = Vec::with_capacity(queries.len());
    for query in &queries {
        let total_hits = count_hits(&conn, &query.terms);
        let candidates = total_hits.min(candidate_limit);
        println!(
            "查询 [{}]（{}）：SQL 命中 {total_hits} 行，候选 {candidates} 行",
            query.label, query.kind
        );

        for _ in 0..3 {
            let result = index.search(&query.terms, RESULT_LIMIT);
            std::hint::black_box(&result);
        }
        let mut durations: Vec<f64> = Vec::with_capacity(iters);
        for _ in 0..iters {
            let started = Instant::now();
            let result = index.search(&query.terms, RESULT_LIMIT);
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(&result);
            durations.push(elapsed_ms);
        }
        durations.sort_by(|a, b| a.partial_cmp(b).expect("时延数据含 NaN"));
        let p50 = percentile(&durations, 50.0);
        let p95 = percentile(&durations, 95.0);
        let max = durations.last().copied().unwrap_or(0.0);

        let recall = recall_at_limit(&index, &conn, query, total_hits);
        rows.push(BenchRow {
            label: query.label.to_string(),
            kind: query.kind,
            hits: total_hits,
            candidates,
            p50,
            p95,
            max,
            recall,
        });
    }

    report.extend(format_table(&rows));

    index.close(Some(Duration::from_secs(3)));
    drop(index);
    drop(conn);
    let (temp_path, cleaned) = temp.cleanup();
    let cleanup_line = format!(
        "临时目录已清理：{}（{}）",
        if cleaned { "是" } else { "否" },
        temp_path.display()
    );
    report.push(cleanup_line.clone());

    for line in &report {
        println!("{line}");
    }

    if let Some(out) = out_path {
        let out = PathBuf::from(out);
        if let Some(parent) = out.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).expect("创建输出目录失败");
        }
        fs::write(&out, format!("{}\n", report.join("\n"))).expect("写入基准结果文件失败");
        println!("结果已写入：{}", out.display());
    }
}
