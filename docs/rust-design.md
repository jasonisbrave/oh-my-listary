# oh-my-listary Rust 版设计（`rust` 分支）

> 归档说明（2026-12-28）：Python 版已归档，标签 `python-final`（`aa60a34`），不再维护。本文及源码注释中提到的 `oml/*.py`、`tests/*.py` 以该标签为准，当前树内不再保留。

> 行为基线：`main` @ `aa60a34` 的 Python 实现（P0 全部 + 热修复）与其 `tests/`。本文是 Rust 版的模块边界、线程模型和跨模块契约；与 Python 源码冲突时，**行为以 Python 源码和测试为准，结构以本文为准**，并把差异报给 Orchestrator。
> 用户已确认的决定（2026-12-19）：界面用原生 Win32 自绘；同仓库 `rust` 分支开发，功能对等并试用确认后合并切换；重构时顺手做 P1。
> 评审修订（2026-12-19，Oracle Pass 1 attempt 1）：控制协议与 Python 对齐（§5 messages.rs）、控制窗口先于热键与面板创建（§4）、`FileResults` 所有权与清理顺序冻结（§4、§6）、持久化规则（§5 config.rs）、隔离边界（§7）、热键线程同步（§5 hotkey.rs）。
> 门禁修订（2026-12-19，Oracle Pass 1 门禁）：窗口状态改为 `StateCell` 并订立借用规则（§5 win/msg.rs、§6-16）；托盘菜单改为关联函数（§5 tray.rs）；热键配置的非法值不再回落默认值（§5 app.rs、§6-9）；需要真实桌面的测试一律 `#[ignore]`（§8）。
> Pass 1a 落地修订（2026-12-19，Orchestrator）：`EverythingClient::version()` 返回四元组（含 build）；`HotkeyThread` 增加 `stop_timeout(&mut self, Duration) -> bool`（`stop()` = 3 秒）；`filesearch` 增加纯函数 `split_terms` / `rank_file_hits`；`PaletteModel::PAGE_SIZE = 8`；`Painter` 缓存 GDI 资源（不再 `Copy`），另加 `paint_to_memory` 供快照测试；托盘按 `NOTIFYICON_VERSION_4` 语义回调（左键 `lParam = WM_LBUTTONUP`，右键 `lParam = WM_CONTEXTMENU`，坐标在 `wParam`，与 Python 的 legacy 语义不同，见 §5 tray.rs 备注）。
> Pass 2 契约（R2，2026-12-21，Orchestrator）：写入 Pass 2 跨 lane 契约（§5.1）、归属（§3）、索引线程模型（§4）、不变量 17（§6）与 Pass 2 计划补项（§9）；对应桩与编译探针已落盘。
> Pass 3 契约（2026-12-28，Orchestrator）：索引 schema 升到 v3（§5.1 `indexer`）、`ServiceStatus` 增加字段与 `scan_requested` 补偿语义（§5.1 `index-service`）、新增 `recency` 模块与 `win::icon` 图标缓存（§4、§5.2）、不变量 20–22（§6）。

## 1. 目标

用 Rust 重写 Python 版并接续 P1–P3：托盘常驻、双击 Ctrl / 热键唤出面板、窗口筛选与切换、文件搜索（Everything 优先，自建索引可选）、设置、开机自启、CLI。

## 2. 技术选型

- 工具链：stable MSVC（本机 1.100.1），edition 2024，`cargo fmt` + `cargo clippy`。
- 依赖白名单（新增须 Orchestrator 同意）：
  - `windows`：微软官方 Win32 绑定，只开用到的 feature（当前 22 个，见 `Cargo.toml`；每新增一个都要在 `tests/api_probe.rs` 里加一条引用该 feature 符号的探针）。
  - `serde_json`：读写与 Python 版**同一份** `config.json` / `state.json`（手写规范化，不用 derive）。
  - `rusqlite`（`bundled`）：自建索引库 `index.sqlite3`，Pass 3 起 schema 为 v3（`user_version=3`，见 §5.1）；打开 v2 库时丢弃旧表重建并 `VACUUM`。
- 一个 lib crate（`oml`）+ 两个可执行文件：
  - `omlw.exe`（GUI 子系统）：常驻实例，入口 `oml::app::run()`。
  - `oml.exe`（控制台子系统）：CLI，入口 `oml::cli::main()`，子命令、退出码与 Python 版一致。

## 3. 目录与归属

| 路径 | 内容 | 归属 lane |
| --- | --- | --- |
| `Cargo.toml`、`build.rs`、`src/lib.rs`、`src/bin/oml.rs`、`src/bin/omlw.rs` | 工程骨架 | SYS（骨架阶段由 R0 建立） |
| `src/messages.rs`、`src/win/geom.rs` | 跨 lane 消息号、控制码、`Rect` | **冻结**（改动走 Orchestrator） |
| `src/win/mod.rs`、`error.rs`、`handle.rs`、`msg.rs`、`dpi.rs` | Win32 基础：错误文本、句柄 RAII、消息循环与带保护的分发、DPI | SYS |
| `src/win/window.rs` | `WindowItem`、窗口枚举、前台切换、显示器定位 | SYS |
| `src/tray.rs`、`src/single_instance.rs`、`src/app.rs` | 托盘图标与菜单（回调窗口 = 控制窗口）、互斥量、控制窗口与主线程控制器 | SYS |
| `src/hotkey.rs`、`config.rs`、`logging.rs`、`src/autostart.rs` | 热键与钩子线程、配置与状态、日志、自启 | INPUT |
| `src/cli.rs` | 控制台 CLI（全部子命令、输出与退出码） | cli |
| `src/ui/mod.rs`、`src/ui/model.rs`、`src/search.rs` | 面板窗口与输入、面板模型、打分 | PALETTE |
| `src/ui/theme.rs`、`src/ui/layout.rs`、`src/ui/paint.rs`、`tests/visual_snap.rs` | 主题、布局（纯函数）、GDI 绘制、视觉快照 | VISUAL |
| `src/everything.rs`、`src/filesearch.rs`、`src/launcher.rs` | Everything IPC、文件搜索与后台线程、打开/定位 | FILES |
| `src/indexer.rs` | 自建文件索引与 SQLite 存储 | indexer |
| `src/watcher.rs` | `ReadDirectoryChangesW` 监听与变更合并 | watcher |
| `src/index_service.rs` | 索引服务：扫描、watcher 与维护线程的协调 | index-service |
| `src/settings_form.rs` | 设置表单校验与合并（纯逻辑） | settings-form |
| `src/ui/settings.rs` | Win32 设置对话框 | settings-ui |
| `src/win/icon.rs`、`src/win/foreground_hook.rs`、`src/recency.rs` | Pass 3：图标缓存、前台事件钩子与最近使用跟踪 | `icon.rs` VISUAL；`foreground_hook.rs` / `recency.rs` SYS |

**并行纪律**：每个 lane 在自己的 git worktree 和子分支（Pass 1 用 `p1/<lane>`，如 `p1/sys`；`rust` 本身是分支名，不能用 `rust/<lane>`）上工作，只改归属表里自己的文件；需要动别人的文件或冻结文件时停下报给 Orchestrator。完成后在子分支提交（不推送），由 Orchestrator 合并进 `rust`。

## 4. 线程模型

| 线程 | 拥有 | 规则 |
| --- | --- | --- |
| 主线程（UI） | **控制窗口**（隐藏顶层窗口，兼作托盘回调窗口；类名 `omlTrayWindow`、标题 `oh-my-listary-tray`）、面板窗口、设置窗口；`GetMessageW` 循环 | 窗口枚举、绘制、配置读写、前台切换都在这里。热键、托盘、文件结果、外部控制消息**一律投递控制窗口**，由主线程直接路由给当前面板。Python 的 `after()` 轮询一律换成消息（`PostMessageW` / `PostThreadMessageW`）和 `SetTimer`。 |
| 钩子线程 | `WH_KEYBOARD_LL` 钩子、`RegisterHotKey(hwnd=NULL)`；自带消息循环 | **回调里只做双击判定和入队** `PostMessageW(控制窗口, WM_APP_HOTKEY, source, 0)`，不做任何可能阻塞的事。就绪 / 失败原因经 `mpsc` 回传，不依赖主线程的消息循环；停止 = `PostThreadMessageW(tid, WM_QUIT)` + join。 |
| 文件搜索线程 | 防抖、查询序号、`FileSearch::search`、Everything 查询窗口与消息泵 | 结果 `Box::into_raw` 后 `PostMessageW(控制窗口, WM_APP_FILE_RESULT, 0, ptr)` 回传；所有权规则见下。 |
| 索引线程（Pass 2） | 扫描线程（`FileIndex` 内）、每个根目录一个 watcher 线程（overlapped `ReadDirectoryChangesW`）、维护线程（`IndexService` 内，1 秒一轮） | 三者只通过 `Arc<Mutex<..>>` 与闭包回调通信，不持有 HWND；扫描进度回调在扫描线程上执行，不得阻塞；watcher 变更经合并队列交维护线程处理。 |
| 前台事件钩子（Pass 3） | 独立跟踪线程：`SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT)` 并自带消息循环；`RecencyTable`（`Arc<Mutex<..>>`）存内存记录与待写回增量 | 回调只取前台窗口 pid 并查 exe 名（pid → exe 缓存上限 `PID_CACHE_LIMIT` = 256、有效期 `PID_CACHE_TTL` = 1 小时，超限淘汰最早解析项），更新 `RecencyTable`；写回 `state.json` 按 `WRITE_INTERVAL`（5 秒）节流，在跨进程锁 `state.json.lock` 内重读磁盘、把待写回增量合并进磁盘记录（`save_recency`）；`set_enabled(false)` 停用跟踪并清空当前表（不删磁盘记录）。 |

约定：
- 所有 `extern "system"` 回调（WndProc、钩子、定时器）统一经过 `win::msg` 的分发包装：内部 `std::panic::catch_unwind`，记日志后返回安全默认值，**绝不让 panic 穿过 FFI**（Rust 会直接 abort）。这对应 P0 复核的阻塞 1。
- 跨线程只传 POD、`Box` 裸指针或 `Arc`；HWND 一律用 `isize`，不跨 lane 暴露 `windows` crate 类型。
- 不用 `SMTO_NOTIMEOUTIFNOTHUNG`；对外部进程发消息一律带超时且保证生效。

**索引线程（Pass 2）**：扫描线程在 `FileIndex` 内运行（全量扫描或单目录重扫），进度回调就在该扫描线程上调用且不得阻塞；每个索引根目录各有一个 watcher 线程，用 overlapped `ReadDirectoryChangesW` 监听；`IndexService` 内的维护线程每 1 秒一轮，批量消费变更队列、重启死掉的 watcher。这些线程不持有 HWND，只通过 `Arc<Mutex<..>>` 共享状态并用闭包回调通信，不直接触碰面板或设置窗口。

**启动顺序（`app::run`）**：DPI 感知 → 日志 → 读配置与热键解析 → 单实例互斥量 → **创建控制窗口**（登记 `TaskbarCreated`）→ 热键线程（`notify_hwnd` = 控制窗口，等就绪）→ 托盘（1s / 2s / 4s 重试）→ 文件搜索线程（目标 = 控制窗口）→ 面板（owner = 控制窗口）→ 消息循环。热键和文件结果都只认控制窗口，所以不依赖面板是否已创建。DPI 感知必须先于任何窗口创建；日志与配置先于互斥量，是为了让重复实例退出的那条 info 也能落盘（互斥量仍在最后释放，见下）。

**清理顺序（正常退出与任一启动失败路径相同；每一步都容忍对象不存在）**：停并 join 钩子线程 → 停并 join 文件搜索线程 → 销毁面板 → 移除托盘图标 → 排空主线程队列里残留的 `WM_APP_FILE_RESULT` → 销毁控制窗口 → **最后释放互斥量**。控制窗口在所有工作线程退出前不得销毁。任一线程超时仍未退出：记日志、退出码非 0，不得按「清理完成」处理。

**`FileResults` 所有权（冻结）**：发送方 `Box::into_raw` 后 `PostMessageW`，投递失败立即 `Box::from_raw` 释放并记日志，投递成功才转移所有权。接收方（控制窗口过程）处理该消息的第一句建立 RAII 守卫，离开作用域即释放，序号过期的结果同样释放；空指针直接忽略。`seq` 只存放在 `FileResults.seq`（`wParam` 恒为 0），由 UI 侧单调生成，新查询、隐藏面板、更换 worker 时失效，只接受 `seq` 等于当前值的结果（对齐 `oml/filesearch.py:132-152`）。

## 5. 跨 lane 契约（Pass 1）

下列签名由 R0 骨架落地成可编译的桩；lane 只填实现，不改签名（要改先报）。

```rust
// src/win/geom.rs（冻结）
pub struct Rect { pub left: i32, pub top: i32, pub right: i32, pub bottom: i32 }  // 含 width/height/contains
// src/messages.rs（冻结）——消息号与控制码沿用 Python（oml/win32api.py:560-576），切换后外部脚本无需改动
pub const WM_CONTROL: u32 = WM_APP + 1;          // wParam: ControlAction；CLI 等外部进程也发这条
pub const WM_APP_TRAY: u32 = WM_APP + 2;         // lParam: 鼠标消息（托盘回调）
pub const WM_APP_FILE_RESULT: u32 = WM_APP + 11; // lParam: *mut FileResults（所有权规则见 §4）
pub const WM_APP_HOTKEY: u32 = WM_APP + 12;      // wParam: HotkeySource（仅本进程：钩子线程 → 控制窗口）
pub const WM_APP_PROBE_RESULT: u32 = WM_APP + 13; // wParam: 1 = 可用，0 = 不可用（仅本进程：Everything 探测结果）
pub const CONTROL_TITLE: &str = "oh-my-listary-tray";
pub enum HotkeySource { Hotkey = 1, DoubleCtrl = 2 }
pub enum ControlAction { Toggle = 1, Exit = 2, Settings = 3, Pause = 4, Resume = 5, ToggleAutostart = 6, RebuildIndex = 7 }
impl ControlAction { pub fn as_u32(self) -> u32; pub fn from_u32(v: u32) -> Option<ControlAction> }

// src/win/window.rs
pub struct WindowItem { pub hwnd: isize, pub title: String, pub class_name: String, pub pid: u32, pub exe_path: String, pub exe_name: String }
pub fn collect_windows(exclude_pids: &[u32]) -> Vec<WindowItem>;
pub fn foreground_hwnd() -> Option<isize>;
pub fn activate_window(hwnd: isize) -> bool;   // 面板自用：先 SetForegroundWindow；被拦住时按住 F24 再切、切换之后松开；以实际前台为准
pub fn force_foreground(hwnd: isize) -> bool;  // 跳转目标窗口：移植 Python force_foreground，含还原最小化
pub struct MonitorArea { pub work: Rect, pub dpi: u32 }
pub fn monitor_at_mouse() -> MonitorArea;

// src/win/dpi.rs
pub fn enable_awareness() -> bool;          // 启动时、创建任何窗口之前调用一次：Per-Monitor-V2 → Per-Monitor → System；返回是否达到 Per-Monitor 或更高
pub fn dpi_for_window(hwnd: isize) -> u32;  // 无效窗口回落 96
pub fn dpi_for_monitor(hmonitor: isize) -> u32;  // 取不到时回落 96
pub fn scale(value: i32, dpi: u32) -> i32;  // 96 DPI 为基准，四舍五入；所有尺寸换算只走这里

// src/single_instance.rs
pub struct InstanceLock;  // acquire(identity: &InstanceIdentity) -> Result<InstanceLock, WinError>；已有实例 → Err（ERROR_ALREADY_EXISTS）；被放弃的互斥量视为可获取；Drop 释放；同名互斥量已存在时用 250ms 超时等待区分瞬时探针/已退出实例与存活实例（Python 版只占名字、不持有所有权）

// src/search.rs
pub fn normalize_text(text: &str) -> String;   // 去零宽字符 U+200B/200C/200D/2060/FEFF
pub struct Scored { pub score: i32, pub title_hits: Vec<usize>, pub exe_hits: Vec<usize>, pub class_hits: Vec<usize> } // 命中字符下标（规范化后文本的 char 下标）
pub fn score_window(query: &str, item: &WindowItem) -> Option<Scored>;
pub fn rank_windows<'a>(query: &str, items: &'a [WindowItem], limit: usize) -> Vec<(&'a WindowItem, Scored)>;

// src/filesearch.rs
pub struct FileHit { pub name: String, pub parent: String, pub is_dir: bool, pub is_drive: bool }
pub enum Backend { Everything, Builtin }
pub struct ScoredFile { pub hit: FileHit, pub score: i32, pub name_hits: Vec<usize> }
pub trait FileSearch: Send { fn backend(&self) -> Option<Backend>; fn status_text(&self) -> String; fn search(&self, query: &str, max_results: usize) -> Vec<FileHit>; }
pub struct FileResults { pub seq: u64, pub hits: Vec<ScoredFile>, pub backend: Option<Backend>, pub status: String }
pub struct FileSearchWorker;  // new(notify_hwnd: isize), submit(&self, seq: u64, query: &str, mode: &str, max_results: usize)（mode / max_results 取自 Config::file_search；防抖 150ms，只执行最新一条）；后台线程：结果投递控制窗口的 WM_APP_FILE_RESULT；stop(&self) = 发停止信号 + join，可重复调用；不实现 Default
pub fn select_backend(mode: &str, everything_available: bool, builtin_available: bool) -> Option<Backend>;

// src/launcher.rs
pub fn open_file(hit: &FileHit) -> Result<(), String>;
pub fn locate_file(hit: &FileHit) -> Result<(), String>;
pub fn launch_detached() -> Result<(), String>;  // 以无控制台方式启动同目录 omlw.exe，继承当前环境变量；找不到返回 Err

// src/everything.rs
pub struct EverythingClient;  // new() -> Self；is_available(&self) -> bool（Everything 窗口存在且数据库已加载）；version(&self) -> Option<(u32, u32, u32, u32)>（major、minor、revision、build，与 Python 版 `1.4.1.1032` 同源）；search(&self, query: &str, max_results: u32) -> Result<Vec<FileHit>, EverythingError>
pub enum EverythingError { NotRunning, Timeout, MalformedReply(String) }  // Display 为中文
// 查询协议逐行移植 oml/everything.py（WM_COPYDATA + 查询窗口收回复）；调用线程必须自己泵消息（FileSearchWorker 线程满足），EverythingClient 自带查询窗口与泵。

// src/config.rs
pub struct Config { /* 与 Python DEFAULTS 同名同义：hotkey, double_ctrl, double_ctrl_ms, max_results, width, font_size, show_process, topmost, theme, file_search{mode,max_results,builtin{roots,exclude_names,exclude_paths}} */ }
impl Config { pub fn load() -> Config; pub fn save(&self) -> std::io::Result<()>; pub fn from_json_value(&Value) -> Config; pub fn to_json_value(&self) -> Value; }
pub fn data_dir() -> PathBuf; pub fn config_path() -> PathBuf; pub fn state_path() -> PathBuf;
pub struct InstanceIdentity { pub mutex_name: String, pub window_class: String, pub window_title: String }
pub fn instance_identity() -> InstanceIdentity;   // 规则见 §7
pub struct AppState { pub recency: std::collections::HashMap<String, u32> }
pub fn load_state() -> AppState; pub fn record_use(key: &str) -> std::io::Result<()>;
// 持久化规则：save / record_use 都先读磁盘上的最新 JSON，只替换已知叶子键、保留其余键（含 file_search 下的未知键）；
// 两个文件都走「同目录临时文件 → flush + sync_all → 原子替换」，失败时删除临时文件。与 Python 的差异：Python 的 record_use
// 直接整写 {"recency": …} 且非原子（oml/config.py:260-264），Rust 版改为原子写并保留未知键。

// src/hotkey.rs
pub fn parse_hotkey(spec: &str) -> Result<(u32, u32), String>;
pub struct DoubleCtrlDetector;  // new(window_ms), reset(), feed(vk, is_down, now_ms) -> bool；规则同 Python（oml/hotkey.py:40-112）：其他按键取消待命；Shift/Alt/Win 按住时不触发
pub struct HotkeyOptions { pub hotkey: Option<(u32, u32)>, pub double_ctrl: bool, pub double_ctrl_ms: u32 }
pub struct HotkeyThread;         // start(options, notify_hwnd), wait_ready(timeout) -> Result<(), HotkeyError>（经 mpsc，不依赖主线程消息循环）, stop()（PostThreadMessageW(WM_QUIT) + join）
pub enum HotkeyError { Timeout, RegistrationFailed(String), Stopped }

// src/autostart.rs
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run"; pub const RUN_VALUE: &str = "oh-my-listary";  // 只写 HKCU（与 `oml/autostart.py:11` 一致）
pub fn command_line() -> String;   // 常驻实例的启动命令行，各段带引号：当前 exe 同目录的 omlw.exe，不存在时用当前 exe
pub fn is_enabled() -> Result<bool, String>; pub fn set_enabled(enabled: bool) -> Result<(), String>;

// src/tray.rs
pub struct Tray;  // new(notify_hwnd, tooltip, hicon) -> Result<Tray, String>; set_tooltip(text) -> bool; Tray::pick_menu(hwnd, items) -> Option<TrayCommand>（关联函数，不借 &self：TrackPopupMenu 的模态循环会重入控制窗口）; re_add() -> bool; remove() -> bool
// re_add：Explorer 重启（TaskbarCreated）后重新添加同一个图标（NIM_ADD，已存在也算成功，再设 v4 版本）；不要用「再 new 一个 Tray」的办法，旧对象 Drop 时会 NIM_DELETE 把新图标删掉。
// tray.rs 备注：图标按 NOTIFYICON_VERSION_4 创建，`WM_APP_TRAY` 按 v4 语义解释——`lParam` 是事件（左键 `WM_LBUTTONUP` 0x0202，右键 `WM_CONTEXTMENU` 0x007B），屏幕坐标在 `wParam`（低字 x、高字 y）；
// Python 版是 legacy 语义（`oml/main.py:316-322` 用 `lParam & 0xFFFF` 区分 `WM_LBUTTONUP` / `WM_RBUTTONUP` / `WM_CONTEXTMENU`），两版的右键事件值不同，控制窗口路由只认 v4 的事件值。
pub struct TrayMenuItem { pub cmd: TrayCommand, pub label: String, pub checked: bool, pub default: bool }
pub enum TrayCommand { Toggle, Pause, Resume, ToggleAutostart, EditConfig, ReloadConfig, Settings, RebuildIndex, Exit }

// src/ui/model.rs
pub enum Entry { Window { item: WindowItem, scored: Scored }, File { scored: ScoredFile } }
pub struct PaletteModel { pub query: String, pub entries: Vec<Entry>, pub selected: usize, pub window_count: usize, pub status: String, pub notice: Option<String>, pub file_pending: bool, pub file_backend: Option<Backend>, pub first_visible_row: usize }
// first_visible_row 是唯一的滚动状态（行下标含组标题）：滚轮增减后夹到 Layout::max_first_row；选择变化后用 layout::first_row_to_show 重算
impl PaletteModel { /* new, set_query(query, &[WindowItem]), set_files(Option<Vec<ScoredFile>>), move_selection(delta), select_index, home, end, page_up, page_down, current() -> Option<&Entry> */ }

// src/ui/theme.rs
pub struct Theme;  pub fn theme_for(name: &str, dpi: u32, font_size: i32) -> Theme;  // dark | light（未知名称回落 dark）；96 DPI 为基准按 dpi/96 缩放；font_size 来自配置（默认 14）
impl Theme { pub fn name(&self) -> &str; pub fn input_font(&self) -> isize /* HFONT */; pub fn input_bg_brush(&self) -> isize /* HBRUSH，WM_CTLCOLOREDIT 返回它 */; pub fn input_text_color(&self) -> u32 /* COLORREF */ }
// Theme 持有 GDI 句柄并在 Drop 时释放；PALETTE 只通过访问器取句柄，不依赖字段名；Theme 值存活期间句柄有效
// src/ui/layout.rs
pub enum RowKind { GroupHeader { label: String }, Entry { index: usize }, Empty { message: String } }
pub struct RowRect { pub rect: Rect, pub kind: RowKind }
pub struct Layout { pub input: Rect, pub list: Rect, pub status: Rect, pub rows: Vec<RowRect>, pub content_height: i32, pub max_first_row: usize }
pub fn layout(client_width: i32, client_height: i32, model: &PaletteModel, theme: &Theme) -> Layout;  // 从 model.first_visible_row 起排，裁剪到 list
pub fn preferred_height(width: i32, model: &PaletteModel, theme: &Theme, max_height: i32) -> i32;     // 内容自适应高度，夹到 max_height
pub fn row_at(layout: &Layout, x: i32, y: i32) -> Option<usize>;                                     // 返回 entries 下标；组标题 / 空白 / 列表外 → None
pub fn first_row_to_show(model: &PaletteModel, theme: &Theme, list_height: i32) -> usize;            // 让 selected 可见的最小滚动；已可见则保持 first_visible_row
// src/ui/paint.rs
pub struct Painter;  // new(dpi), paint(hwnd, &PaletteModel, &Theme)（处理 WM_PAINT，双缓冲）, paint_to_memory(..), set_show_process(&mut self, show: bool)

// src/logging.rs（INPUT）
pub fn init(dir: &std::path::Path) -> std::io::Result<()>;  // dir/oml.log，UTF-8，单文件 512 KiB，保留 3 个备份
pub fn log_path() -> Option<std::path::PathBuf>;
pub fn info(msg: &str); pub fn warn(msg: &str); pub fn error(msg: &str);  // 线程安全；init 之前或 init 失败之后静默丢弃，绝不 panic

// src/win/error.rs、handle.rs、msg.rs（已实现；SYS 维护，其他 lane 只使用，不改签名）
pub struct WinError { pub code: i32 }   // 统一按 HRESULT 存放（Win32 码在 FACILITY_WIN32，成功码归一为 E_FAIL）；Display =「系统消息（0x…）」
impl WinError { pub fn from_hresult(HRESULT) -> Self; pub fn last() -> Self /* GetLastError */; pub fn from_win32(u32) -> Self; pub fn from_core(&windows::core::Error) -> Self; pub fn from_std(&std::io::Error) -> Self; pub fn win32_code(&self) -> Option<u32>; pub fn is_win32(&self, code: u32) -> bool }
pub fn check_bool(BOOL) -> Result<(), WinError>; pub fn check_hresult(HRESULT) -> Result<(), WinError>; pub fn check_ptr<T>(*mut T) -> Result<*mut T, WinError>;
pub struct OwnedHandle; pub struct OwnedGdiObject; pub struct OwnedIcon; pub struct OwnedMenu;  // CloseHandle / DeleteObject / DestroyIcon / DestroyMenu；new(isize) -> Result<Self, WinError>（空句柄报错），raw()，is_valid()，into_raw()，close(&mut self) -> Result<(), WinError>（可重复，Drop 调用）；只实现 Send
pub fn catch_panic<T>(default: T, f: impl FnOnce() -> T) -> T;   // 所有 extern "system" 回调的统一 panic 隔离：记日志后返回 default
pub struct StateCell<T>;  // 窗口状态的单元：new(T)，with(&self, f: FnOnce(&mut T) -> R) -> R（短借用；外层借用未释放时 panic，由 dispatch 捕获），try_with(..) -> Option<R>，is_borrowed()，dropped_messages()，into_inner()，take_value() -> T（T: Default；状态单元经 Rc 共享、无法独占时用它取值）
pub fn install_state<T>(hwnd: isize, value: T) -> Rc<StateCell<T>>;  // 状态单元由 Rc 托管：一份强引用写进 GWLP_USERDATA，另一份返回给调用方（可不留）
pub fn state_cell<T: 'static>(hwnd: isize) -> Option<Rc<StateCell<T>>>;  // 每次调用克隆一份句柄；未安装或已被 take_state 取走时为 None
pub fn take_state<T>(hwnd: isize) -> Option<Rc<StateCell<T>>>;  // 清空 GWLP_USERDATA 并取走窗口持有的那一份（WM_NCDESTROY 或主循环结束后调用）；此前已拿到的句柄不受影响，状态单元随最后一个句柄释放
pub fn dispatch<T: 'static>(hwnd: isize, msg: u32, wparam: usize, lparam: isize, handler: impl FnOnce(&StateCell<T>, u32, usize, isize) -> isize) -> isize;  // 状态未安装、已取走、外层借用未释放（回调重入：记警告、dropped_messages 加一）或 panic 时回落 DefWindowProcW
pub fn set_state<T>(hwnd: isize, state: *mut T); pub fn state_ptr<T>(hwnd: isize) -> *mut T; pub fn default_proc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;  // set_state 只给不使用 StateCell / dispatch 的窗口用：dispatch 把用户数据当成 Rc 句柄做引用计数，经它分发的窗口必须用 install_state 安装状态
// 窗口状态所有权规则（不变量 16）：处理器拆成「短借用取值 → 释放后调用 Win32 → 短借用写回」。持有 StateCell 借用期间不得调用任何可能同步重入窗口过程的 API：ShowWindow、SetWindowPos、MoveWindow、SetFocus、SetForegroundWindow、SetWindowTextW、发给本线程窗口的 SendMessageW、GetWindowTextW（含 EnumWindows 回调里取标题）、TrackPopupMenu、DestroyWindow、MessageBox 等。不经过 dispatch 的回调（如 SetWindowSubclass 的子类化过程）用 try_with，拿不到借用时把消息交回 DefSubclassProc 并记警告。`tests/borrow_lint.rs` 对全部 `.with(..)` / `.try_with(..)` 作用域做静态检查；它只能发现直接写在作用域里的调用，经别的方法间接调到 Win32 的情况靠评审和 dropped_messages 计数兜底。
pub fn register_class(&WNDCLASSEXW) -> Result<(), WinError> /* 已存在视为成功 */; pub fn register_window_message(&str) -> u32; pub fn post_message(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> bool; pub fn find_window_by_class(&str) -> Option<isize>; pub fn wide(&str) -> Vec<u16> /* 带 NUL */; pub fn hwnd(isize) -> HWND;

// src/ui/mod.rs
pub struct Palette; // new(owner_hwnd, &Config, Arc<FileSearchWorker>) -> Result<Palette, String>; show(&mut self, &Config); hide(); toggle(&Config); is_visible(); apply_settings(&Config, Arc<FileSearchWorker>); on_file_results(&mut self, results: FileResults); destroy(self)

// src/app.rs
pub fn run() -> i32;  // 启动与清理顺序见 §4：DPI → 日志 → 读配置 → 互斥量 → 控制窗口 → 热键线程（等就绪）→ 托盘（1s/2s/4s 重试）→ 文件线程 → 面板 → 消息循环 → 按序清理
// 退出码：0 正常（含重复实例直接退出）、2 启动失败（控制窗口 / 热键线程 / 面板创建失败或主循环出错，失败原因弹 MessageBox 并记日志）、3 互斥量获取失败（非重复实例）、4 退出时热键线程未在 3 秒内结束。
// 热键规则：配置文件里 `hotkey` 显式写成空白 = 不注册全局热键（与 Python 不同：Python 把空白回落成 ctrl+g）；缺失或类型不是字符串 = 默认值 ctrl+g；字符串原样保留（非法值不回落默认值，与 Python 一致），由应用层 parse_hotkey 解析，失败时记 error、不注册热键、双击 Ctrl 照常。`double_ctrl` 与热键都未启用时不起热键线程。
```

### 5.1 Pass 2 契约（R2）

以下签名冻结：实现 lane 只填函数体，不得改名、改参数顺序或返回类型。语义以 Python 版为对照；未列细节处按对应函数实现。

```rust
// src/indexer.rs
pub const SCHEMA_VERSION: i32 = 3;
pub const INDEX_FILENAME: &str = "index.sqlite3";
pub const CANDIDATE_FACTOR: usize = 20;
pub const CANDIDATE_CAP: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexError { Open(String), Sqlite(String), Rescan { path: String, message: String }, Closed }
impl std::fmt::Display for IndexError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)] // 原契约含 Copy，但含 Option<String> 无法 Copy（R2 校验修正）
pub struct IndexStats { pub entries: i64, pub dirs: i64, pub files: i64, pub scanning: bool, pub last_scan_iso: Option<String>, pub errors: i64, pub last_scan_errors: i64 }
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanProgress { pub entries: u64, pub dirs: u64, pub files: u64, pub errors: u64 }
/// 扫描进度回调：在扫描线程上调用，不得阻塞。
pub type ScanProgressCallback = Arc<dyn Fn(ScanProgress) + Send + Sync>;

pub fn is_reparse_point(st_file_attributes: u32) -> bool;
pub fn default_roots() -> Vec<String>;

/// 批量维护操作（Pass 2h 增，与 Python 不同）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintOp { RescanDir(String), RemoveSubtree(String), RescanTree(String) }
/// `done` / `failed` / `deferred` 里是操作中的路径；`deferred` 只会是超过 `BATCH_TREE_DIR_LIMIT` 的 `RescanTree`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintOutcome { pub done: Vec<String>, pub failed: Vec<String>, pub deferred: Vec<String> }
pub const BATCH_TREE_DIR_LIMIT: usize = 200;

impl FileIndex {
    pub fn open(data_dir: &Path, roots: Option<&[String]>, exclude_names: &[String], exclude_paths: &[String]) -> Result<FileIndex, IndexError>;
    pub fn start_scan(&self, rebuild: bool, progress: Option<ScanProgressCallback>) -> Result<(), IndexError>;
    pub fn cancel_scan(&self);
    pub fn wait_idle(&self, timeout: Option<Duration>) -> bool;
    pub fn is_path_excluded(&self, path: &str) -> bool;
    pub fn stats(&self) -> IndexStats;
    pub fn rescan_dir(&self, path: &str) -> Result<usize, IndexError>;
    pub fn remove_subtree(&self, path: &str) -> Result<(usize, usize), IndexError>;
    pub fn rescan_tree(&self, path: &str) -> Result<usize, IndexError>;
    pub fn run_maintenance(&self, ops: &[MaintOp]) -> Result<MaintOutcome, IndexError>;
    pub fn search(&self, terms: &[String], limit: usize) -> Vec<crate::filesearch::FileHit>;
    pub fn close(&self, timeout: Option<Duration>) -> bool;
}

// src/watcher.rs
/// 解析 ReadDirectoryChangesW 的缓冲区：返回 (动作, 相对路径)；非法条目跳过。
pub fn parse_changes(data: &[u8]) -> Vec<(u32, String)>;
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeBatch { pub dirs: Vec<String>, pub subtrees: Vec<String>, pub overflow_roots: Vec<String>, pub overflow_all: bool }
pub type PathPredicate = Arc<dyn Fn(&str) -> bool + Send + Sync>;
impl ChangeCoalescer {
    pub fn new(root: Option<&str>, is_excluded: Option<PathPredicate>, max_pending: usize) -> ChangeCoalescer;
    pub fn overflowed(&self) -> bool;
    pub fn pending_count(&self) -> usize;
    pub fn mark_overflow(&self, root: &str);
    pub fn add(&self, path: &str);
    pub fn add_dir(&self, path: &str); // 只放回目录：整批维护失败后重新入队用
    pub fn take_batch(&self, max_dirs: usize) -> ChangeBatch;
}
pub type ChangeCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type OverflowCallback = Arc<dyn Fn(&str) + Send + Sync>; // 入参是发生溢出的根目录
pub type ErrorCallback = Arc<dyn Fn(&str) + Send + Sync>;
impl DirectoryWatcher {
    pub fn new(root: &str, on_change: ChangeCallback, is_excluded: Option<PathPredicate>, on_overflow: Option<OverflowCallback>, on_error: Option<ErrorCallback>, buffer_size: usize) -> Result<DirectoryWatcher, String>;
    pub fn start(&self) -> Result<(), String>;
    pub fn is_alive(&self) -> bool;
    pub fn is_armed(&self) -> bool;
    pub fn stop(&self, timeout: Duration);
}

// src/index_service.rs
pub const FULL_SCAN_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const MAINTENANCE_BATCH: usize = 1000;
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
pub const MAX_MAINTENANCE_RETRIES: usize = 3;
pub const WATCH_RESTART_BACKOFF: Duration = Duration::from_secs(10);
pub const MIN_RESCAN_INTERVAL: Duration = Duration::from_secs(5);
// 私有常量：WATCH_BUFFER_SIZE = 1 MiB、WATCH_ARM_GRACE = 5 秒、MAX_CONSECUTIVE_BATCH_FAILURES = 3。

#[derive(Debug, Clone, Default, PartialEq, Eq)] // 同上：去 Copy
pub struct ScanSummary { pub finished_iso: String, pub rebuild: bool, pub ok: bool, pub errors: i64, pub last_error: Option<String> }
pub struct ServiceStatus { pub entries: i64, pub dirs: i64, pub files: i64, pub scanning: bool, pub watching: bool, pub active: bool, pub last_scan_iso: Option<String>, pub errors: i64, pub watch_degraded: bool, pub watcher_failed_roots: Vec<String>, pub last_scan: Option<ScanSummary> }

impl IndexService {
    pub fn new(builtin: &crate::config::BuiltinConfig, data_dir: &Path) -> IndexService;
    #[doc(hidden)] pub fn set_min_rescan_interval(&self, interval: Duration) -> Result<(), String>; // 仅 start() 前
    #[doc(hidden)] pub fn set_watch_buffer_size(&self, size: usize) -> Result<(), String>; // 仅 start() 前
    #[doc(hidden)] pub fn maintenance_batches(&self) -> u64;
    pub fn start(&self) -> Result<(), String>;
    pub fn activate(&self) -> Result<(), String>;
    pub fn deactivate(&self);
    pub fn ensure_ready(&self) -> Result<(), String>;
    pub fn rebuild(&self) -> Result<(), String>;
    pub fn reconfigure(&self, builtin: &crate::config::BuiltinConfig) -> Result<(), String>;
    pub fn search(&self, terms: &[String], limit: usize) -> Vec<crate::filesearch::FileHit>;
    pub fn status(&self) -> ServiceStatus;
    pub fn shutdown(&self);
}

// src/settings_form.rs
pub type FieldErrors = std::collections::BTreeMap<String, String>;
pub fn validate_settings_input(raw: &serde_json::Value) -> Result<serde_json::Value, FieldErrors>;
pub fn merge_settings(current: &serde_json::Value, patch: &serde_json::Value) -> serde_json::Value;
pub const RANGES: [(&str, i64, i64); 4];        // ("double_ctrl_ms",100,1000) ("width",400,1600) ("font_size",8,32) ("max_results",3,50)
pub const LABELS: [(&str, &str); 4];            // 同上顺序：「双击间隔（毫秒）」「面板宽度」「字体大小」「最多结果数」
pub const BOOL_FIELDS: [&str; 3];               // "double_ctrl","show_process","topmost"
pub const FILE_SEARCH_MODE_LABEL: &str = "文件搜索模式";
pub const FILE_SEARCH_MAX_LABEL: &str = "文件搜索最多显示条数";
pub const BUILTIN_LIST_LABELS: [(&str, &str); 3]; // ("roots","索引根目录") ("exclude_names","排除目录名") ("exclude_paths","排除路径")
pub const BUILTIN_RAW_KEYS: [(&str, &str); 3];    // ("roots","file_search_roots") ("exclude_names","file_search_exclude_names") ("exclude_paths","file_search_exclude_paths")

// src/ui/settings.rs
pub struct SettingsHooks {
    pub save: Arc<dyn Fn(&crate::config::Config) -> Result<(), String> + Send + Sync>,
    pub rebuild_index: Option<Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
    pub index_status: Arc<dyn Fn() -> String + Send + Sync>,
}
impl SettingsDialog {
    pub fn open(owner_hwnd: isize, config: &crate::config::Config, hooks: SettingsHooks) -> Result<SettingsDialog, String>;
    pub fn hwnd(&self) -> isize;
    pub fn is_open(&self) -> bool;
    pub fn focus(&self);
    pub fn close(&self);
}

// src/cli.rs
pub fn main() -> i32;
pub fn run(args: &[String]) -> i32;
pub fn usage() -> String;
// src/launcher.rs 新增
pub fn launch_detached() -> Result<(), String>;
// src/messages.rs 新增
pub const WM_APP_PROBE_RESULT: u32 = WM_APP + 13;
// src/filesearch.rs 新增
impl FileSearchWorker { pub fn set_index_service(&self, service: Option<Arc<crate::index_service::IndexService>>); }
// src/ui/theme.rs 签名变更
pub fn theme_for(name: &str, dpi: u32, font_size: i32) -> Theme;
// src/ui/paint.rs 新增
impl Painter { pub fn set_show_process(&mut self, show: bool); }
```

**`indexer`**（`FileIndex: Send + Sync`；`Drop` 调 `close(Some(3s))`）
- `is_reparse_point`：判定 `FILE_ATTRIBUTE_REPARSE_POINT (0x400)` 位，纯函数（`oml/indexer.py:58-62`）。
- `default_roots`：枚举本机固定盘根（`oml/indexer.py:63-77`）。
- `FileIndex::open`：在 `data_dir` 打开/初始化 `index.sqlite3`，校验 `SCHEMA_VERSION`（3）不符时重建 schema（v2→v3：丢弃旧 `entries` / `dirs` / `meta` 重建并 `VACUUM` 回收空间，首次打开后旧索引需要重新扫描）；打开失败 `Err(Open)`，SQL 失败 `Err(Sqlite)`，已关闭 `Err(Closed)`（`oml/indexer.py:144-183`）。**schema v3**（`ba88265`）：`dirs` 表存目录路径、mtime 与 `parent_id`，`entries` 表按 `dir_id + name` 存条目（含 `is_dir`、`bucket`（首字符）、`name_cf`、`scan_id`）；目录改名 / 移动只改 `dirs` 行，不再重写整棵子树的条目；`idx_entries_name_cf` 与 `idx_entries_bucket_name` 支持前缀分层。`entries` / `dirs` / `files` 计数持久化在 `meta`，扫描与维护同步增减，`open` 不再 `COUNT(*)`（`bd477e2` 补上 `write_prepared_ops` 提交前写回计数）。扫描期间 `PRAGMA wal_autocheckpoint = 0`，每批提交后执行 `PRAGMA wal_checkpoint(PASSIVE)`（不等待读事务、不阻塞扫描线程），结束恢复默认 1000 并 `PRAGMA wal_checkpoint(TRUNCATE)`。
- `start_scan`：起扫描线程；`rebuild=true` 与 `false` 相同，均执行非破坏性的全量重扫，**按目录差量**（Pass 2h 起，与 Python 不同）：每个目录枚举到的行与库里的旧行比较，只写增删，没变的行不动它的 `rowid` / `scan_id`；扫描期间每累计 50,000 行或 256 个目录提交一次并做一次 `PASSIVE` 检查点（空库第一次建索引同样按组提交，不再每个目录一个事务），取消时先提交已扫完的目录；扫描结束后流式清理「父目录已不存在」的失效行（只写一行日志：删除条数与其中目录数），读不了的目录保留旧行；`progress` 在扫描线程回调；完成与没跑完各写一行日志；失败返回 `Err`（`oml/indexer.py:299-338`）。取消与代次（Oracle 复核后修订，`6c4d4dd`）：被新扫描取代的旧扫描丢弃缓冲、不写库；同代取消仍提交已完整枚举的目录。目录行被删除或由目录变成文件时，同一事务级联删除它的严格后代行（按实际删除的行数调整计数）。清理候选在锁外分批算出，删除前在事务内逐条复核（行仍在、父链确实断开），按实际删除行数扣减计数；清理用的根集合不含命中排除规则的配置根。UNC 共享根的路径键统一带尾随反斜杠（`\\server\share` 与 `\\server\share\` 视为同一根）。全量扫描进行中，维护入口（`run_maintenance`、`rescan_dir`、`rescan_tree`）返回 `IndexError::Scanning`，不写库（Oracle 复核后修订，`2d95e5a`）。
- `cancel_scan`：置取消标志，任意线程可调，不阻塞（`oml/indexer.py:339-342`）。
- `wait_idle`：等扫描线程结束，超时返回 `false`（`oml/indexer.py:343-352`）。
- `is_path_excluded`：按配置的目录名/路径排除规则判定（`oml/indexer.py:356-369`）。
- `stats`：读计数与扫描状态快照（`oml/indexer.py:554-573`）。
- `rescan_dir`：单目录重扫并对齐其直接子项，返回变更条数；差量提交（只写增删，没变的行不动 `rowid` / `scan_id`），目录枚举在锁外、写库前复查扫描号与停止标志；失败 `Err(Rescan)`（`oml/indexer.py:574-617`）。
- `remove_subtree`：删除某子树及其目录项，返回 `(条目数, 目录数)`；失败 `Err(Rescan)`（`oml/indexer.py:618-647`）。Pass 3 起大子树分批删除、批间让锁；删除用单条 `DELETE ... WHERE rowid IN (SELECT ... LIMIT ?) RETURNING is_dir`，按返回行计数 `is_dir`，避免两次子查询求值间行集变化导致计数偏差（`f27be7c`）。
- `rescan_tree`：重扫目录树并对齐条目，返回插入条数；流式差量：边枚举边按目录提交，不先把整棵子树读进内存，收尾时流式清理子树内的失效行；失败 `Err(Rescan)`（`oml/indexer.py:648-771`）。
- `run_maintenance`（Pass 2h 增）：一轮维护里的全部操作合成一次调用，常规情况只提交一个事务（实测：一行改动单独提交约 42 KB，合成后约 0.7 KB）。文件系统枚举全部在锁外完成，锁内只读旧行、写差异、提交（不变量 17）；准备阶段累计行数超过 500,000 时先提交再继续。单个操作失败不影响同批其他操作（进 `failed`，它的行保持原样）；`RescanTree` 超过 `BATCH_TREE_DIR_LIMIT`（200）个目录时不动它的行并进 `deferred`，由调用方单独 `rescan_tree`。遇到停止标志或扫描号变化时整批回滚并返回 `Err`，调用方重新入队。准备与写入之间到达的变化由监听送进下一批。
- `search`：按词做候选查询并排序返回 `FileHit`（`oml/indexer.py:772-815`）。Pass 3 起分层（`6aaded5`）：(a) 名称前缀 / 词首命中（走 `bucket, name_cf` 索引与 `name_cf LIKE '词%'`）；(b) 名称包含（`name_cf LIKE '%词%'`，扫描前 `CANDIDATE_CAP` 上限内）；(c) 路径包含（`CROSS JOIN` 强制先扫 `dirs`，避免退化为全表扫 `entries`）；(a) 层已填满结果上限时不再补 (b)(c)。
- `close`：等在途扫描至超时后关闭 SQLite 连接，成功返回 `true`（`oml/indexer.py:254-283`）。

**`watcher`**（`ChangeCoalescer` 与 `DirectoryWatcher` 均 `Send + Sync`）
- `parse_changes`：顺序解析 `FILE_NOTIFY_INFORMATION` 记录，非法/截断条目跳过（`oml/watcher.py:15-43`）。
- `ChangeCoalescer::new/overflowed/pending_count/mark_overflow/add/add_dir/take_batch`：跨线程合并变更：`add` 归一化相对路径并入队（按目录/子树合并），超过 `max_pending` 置 `overflow_all`；`take_batch(max_dirs)` 取一批，溢出时 `dirs` / `subtrees` 为空并带回 `overflow_roots`（来源不明时 `overflow_all`，视为全部根）；`mark_overflow(root)` 由 watcher 溢出时调用，**只丢弃该根下已登记未处理的项**（所有监听根共用一个合并队列，不能整体清空，否则别的盘的变化会丢）；`add_dir` 只放回目录，供整批失败后重新入队（`oml/watcher.py:54-130`）。
- `DirectoryWatcher::new/start/is_alive/is_armed/stop`：为单个根建目录句柄与重叠 I/O；`start` 在调用线程上同步发出第一次 `ReadDirectoryChangesW` 再起监听线程（失败 `Err(String)`），`is_armed()` 表示第一次读已在途、此后该根的变化不会漏；`stop(timeout)` 先等未完成 overlapped 读再退出；`Drop` 未停止时 `stop(3s)`（`oml/watcher.py:152-209`）。

**`index-service`**（`IndexService: Send + Sync`；`Drop` 调 `shutdown()`）
- 常量对应 `oml/index_service.py:16-24`（全量扫描最长 24 小时、维护批 1000、维护轮询 1 秒、最大重试 3、watcher 重启退避 10 秒）；另有 `MIN_RESCAN_INTERVAL`（5 秒）对 `process_changes` 中同一目录的成功重扫限频，跳过项登记为延后并在每个维护 tick 到期补扫。`set_min_rescan_interval`（`#[doc(hidden)]`，仅 `start()` 前有效）供测试注入间隔。已知取舍：延后重扫只保存在内存里，应用在间隔窗口（默认 5 秒）内退出时，那次变更要等该目录下一次变更或下一次全量扫描才进索引（Python 版同类窗口是 1 秒）；全量扫描期间到期的延后项会被幂等地补扫一次。
- `new`：仅保存规范化配置与数据目录，未启动（`oml/index_service.py:44-75`）。
- `start`：创建数据目录并打开索引；幂等；不扫描、不监听、不起维护线程（`oml/index_service.py:76-85`）。
- `activate`：启用服务并按需触发扫描/watcher（`oml/index_service.py:87-92`）。
- `deactivate`：停用；Pass 3 起不再置强制全量扫描，改为持久化 `scan_requested` 标记（`reconfigure` 关库时同样写），下次启用走剪枝扫描并在成功后清除（`cb85f03`）。
- `ensure_ready`：确保索引已打开；若从未扫描、全量扫描超 24 小时、标记强制或 `scan_requested` 为真，则启动全量 / 剪枝扫描（`oml/index_service.py:102-139`）；`rebuild` 与 24 小时过期传 `rebuild = true`，仅 `scan_requested` 走剪枝扫描。
- `rebuild`：强制全量重建（`oml/index_service.py:353-364`）。
- `reconfigure`：配置变化时重建/替换索引与 watcher，保留启动与启用状态（`oml/index_service.py:365-388`）。
- `search`：索引未打开时先 `ensure_ready()`（这一步会把服务置为启用），仍拿不到索引则返回空；否则转发 `FileIndex::search`（`oml/index_service.py:389-400`）。
- `status`：汇总统计、扫描中、活跃、至少一个 watcher 存活即 `watching`、错误数（`oml/index_service.py:401-425`）；Pass 3 起另有 `watch_degraded`（监听溢出暂停过）、`watcher_failed_roots`（创建失败且未恢复的根，上限 32）、`last_scan: Option<ScanSummary>`（最近一次全量 / 重建 / 剪枝扫描的结果摘要）。
- `shutdown`：停维护线程、watcher 与索引（`oml/index_service.py:459` 起）。Pass 3 起停止前在 1 秒预算内沿维护路径冲刷合并队列里的待处理变化（含溢出标记），冲刷不完整则写 `scan_requested` 标记供下次启动补扫；正常干净退出本身不写标记、不补扫（`cb85f03`）。
- **待补扫标记与补偿**（Pass 3，`cb85f03`、`487c071`）：`scan_requested` 持久化在库 meta，`activate` / `ensure_ready` 见到它就发起剪枝扫描，扫描成功完成后清除。三条丢批路径都统一补写标记（`compensate_discarded_batch_locked`）：维护线程被分离或异常退出、换代后已取出的批被丢弃、停止前冲刷未完成（或 `mark_scan_requested` 显式要求）。仅在线程分离、冲刷失败或标记为真时补写，干净 `shutdown` 不补。
- **扫描结束回调**（Pass 3，`cb85f03`、`d81898a`）：全量 / 重建 / 剪枝扫描正常完成时无锁调用 `scan_finished_hook(ScanSummary)`；回调先复核代次、`active` 与当前句柄（旧代次 / 已停用 / 停止中直接返回），清除 `scan_requested`、更新 `last_scan` 与调用钩子在同一状态锁内复核。取消或关库导致的结束不触发。
- **Everything 超时回退**（Pass 3，`8260a6e`）：文件搜索线程在 Everything 超时后回退自建索引，发布结果前复核服务 `active`；已失活则按超时不可用路径返回，不发布带 Builtin 标记的结果。
- **批量维护**（Pass 2h 增，与 Python 不同）：`process_changes` 每个 tick 把「被删除的路径 → `RemoveSubtree`」「目录事件 → `RescanTree`」「到期延后重扫与本批目录 → `RescanDir`」合成一次 `FileIndex::run_maintenance`，不再每个目录、每个被删文件各提交一个事务。整批 `Err` 时原样放回合并队列（不计入重试次数），连续失败超过 `MAX_CONSECUTIVE_BATCH_FAILURES`（3）次后丢弃该批并记一条 error，避免索引库持续出错时每秒失败一次。根目录整树重扫失败单独处理：计数放在独立的 `root_retry_counts`（上限仍是 `MAX_MAINTENANCE_RETRIES`，3 次），按子树重新入队（`ChangeCoalescer::add_subtree`，不登记根的父目录），普通目录重扫成功不会清掉它；达到上限后记一次维护错误并放弃。全量扫描进行中（`stats().scanning`）维护线程不取批、不写索引：这一轮的到期补扫与变更留在合并队列里，溢出根和监听重启的根进「扫描结束后重扫」列表（`pending_post_scan_rescans`，按路径去重）；`run_maintenance` 因扫描开始而返回 `Err` 时原样放回、不计失败次数。丢弃批次之后置 `force_full_scan`、登记一个以**丢弃时的最新扫描号**为下界的补扫请求（`FileIndex::latest_scan_id()`：当时已在跑的扫描不可能包含「它枚举之后才发生、又随该批被丢弃」的变化，所以不能由它清掉补偿），并立即尝试一次全量扫描补齐（已有扫描在跑则等它结束）。
- **维护轮次的存活复核**（Pass 2h 增，Oracle 第五轮后修订，`28b7d22`）：维护线程超过 3 秒没退出会被分离，旧轮次之后仍可能继续跑。每轮开头在同一次状态锁内捕获 `Round { handle, generation, coalescer }`，整轮只用这三个值；`Round::is_live(&State)` 要求「没在停止、已启用、代次相同、当前句柄与当前合并器都是本轮捕获的那两个 `Arc`」。取批（`take_batch_for_round`）与复核在同一次状态锁临界区内完成，不存活就不碰合并器——被分离的旧轮次不会取走（更不会丢弃）新代次的事件。所有按代次生效的状态（重试计数、根重试计数、延后表、连续失败计数、扫描结束后的重扫队列，以及失败后重新入队的资格与计数）只在复核通过的同一把状态锁内修改；重新入队时实际写合并器发生在状态锁释放之后，若期间换代，写入的是已经没人读的旧合并器，由新代次的全量扫描兜底；扫描结束后的重扫队列只取走「条目代次等于本轮代次」的条目。取批之后才失效的批保持丢弃：代次推进的两条路径（`deactivate_locked`、`reconfigure`）都置 `force_full_scan`，被丢弃的变化由新代次的全量扫描覆盖。锁序：生命周期锁（见下一条 auto 模式）→ `open_lock` / `scan_op` / 状态锁 → 合并器；只有 `take_batch_for_round` 一处在状态锁内拿合并器锁，合并器的方法不回调服务层。
- **补扫完成确认**（Pass 2h 增，Oracle 第三、四轮后修订）：强制 / 补偿全量扫描的标志不在启动时清，等扫描**成功完成**才清。登记信息 `ScanRequest { before, generation, handle, seq }`（`seq` 是单调递增的请求序号）：`before` 是持有 `scan_op` 时在 `start_scan` 紧前读到的「最近一次成功完成的全量扫描号」（`FileIndex::completed_scan_id()`：全量扫描成功收尾且仍是当前扫描时与 `last_scan_iso` 同一把锁写入，打开库时按 meta `scan_id` 回填，连接关闭返回 0）。维护线程每轮确认一次，四条同时成立才清：调用方代次仍是当前代次、登记的句柄仍是当前句柄、该句柄的扫描已结束、`completed_scan_id() > before`。不用秒级的 `last_scan_iso` 当完成凭据（同秒完成会让标志滞留，`rebuild` 交错会提前清除）；确认时只读调用方手里、且已确认是当前句柄的那个句柄；两次加锁（退避分支与成功分支）都复核「当前登记的请求序号仍是本次读到的 `seq`」，被分离的旧维护轮次不会清掉新配置的请求，也不会在新扫描成功之后补写一个旧的退避。扫描已结束却没有成功完成时标志保留并安排退避重试（`scan_start_retry_at`，与启动失败共用；维护线程每轮按 `full_scan_request.is_some()` 且当前不在扫描触发）：启动失败与没跑完共用连续计数 `scan_retry_streak`，退避从 10 秒起逐次翻倍、封顶 10 分钟（`scan_retry_backoff`，`b1a762b`），成功完成一次才清零——索引库持续出错时不会固定每 10 秒扫一遍盘；退避时长可用 `set_scan_start_retry_backoff_for_test` 注入。退避期内 `ensure_ready` 与维护线程都不再启动扫描；用户点「重建索引」不受退避影响。`rebuild` 发起的扫描现在也置 `force_full_scan`，没跑完时同样自动重试；界面上的中途失败反馈仍未做（已知问题第 20 条）。已知并接受：`rebuild` 时旧扫描恰好在「读 `before`」与「`start_scan` 取消它」之间成功完成，之后新扫描即使失败也会清标志（同句柄同配置，效果等同）。
- **监听溢出**（Pass 2h 增）：`ChangeCoalescer::mark_overflow(root)` 只丢弃该根下已登记未处理的变化，其他根的变化保留；服务层随后对这个根整树重扫（`rescan_tree`，记一条 warn），不再排队全量重扫；全量扫描进行中不立即重扫，这个根进 `pending_post_scan_rescans`，扫描结束后再扫（保证已扫过的目录不丢变化）。读缓冲区 `WATCH_BUFFER_SIZE` 从 64 KiB 加到 1 MiB；`#[doc(hidden)] IndexService::set_watch_buffer_size` 是测试接缝（只能在 `start()` 之前调用）。
- **监听武装**：全量扫描开始前最多等 `WATCH_ARM_GRACE`（5 秒）直到各根的监听都已武装（`is_armed()`），消除「扫描已开始、监听还没生效」之间的丢事件窗口；`status().watching` 的含义相应改为「至少一个监听已武装」。
- **监听先于扫描**（Pass 2h 增，Oracle 复核后修订）：`IndexService::ensure_ready()` 的顺序是打开索引 → 启动并武装监听 → 重启失败的根重新入队 → 等监听武装（最多 `WATCH_ARM_GRACE` 5 秒）→ 需要时启动全量扫描 → 启动维护线程。`DirectoryWatcher::start()` 在调用线程同步发出第一个 `ReadDirectoryChangesW`，`is_armed()` 为真表示已经有读请求在途，`status().watching` 取它。这样扫描扫过的目录不会在监听建立前漏掉变化。
- **日志**（Pass 2h 增）：启用、停用、全量扫描开始（附原因）、完成（用时、条目、读不了的目录数）或没跑完各一行 info；索引清理删除失效行一行 info。

**`settings-form`**（纯逻辑，不碰 Win32；对应 `oml/settings_form.py`）
- 常量表：`RANGES`/`LABELS` 见 `oml/settings_form.py:14-27`；`BOOL_FIELDS` 见 `:28`；`FILE_SEARCH_MODE_LABEL`/`FILE_SEARCH_MAX_LABEL`/`BUILTIN_LIST_LABELS`/`BUILTIN_RAW_KEYS` 见 `:29-42`。
- `validate_settings_input`：校验原始表单输入，成功返回配置补丁 JSON 对象，失败返回 `字段名 → 中文错误` 表；形状与 Python 一致（`oml/settings_form.py:57-159`）。
- `merge_settings`：把补丁浅合并进当前配置（`file_search` 整体替换），返回新对象（`oml/settings_form.py:160` 起）。

**`settings-ui`**（Win32 非模态顶层设置窗口，类名 `omlSettingsWindow`；`Drop` 调 `close()`）
- `SettingsDialog::open`：在 `owner_hwnd` 所属线程创建并显示对话框（单实例由调用方保证）；失败 `Err(中文原因)`。
- `SettingsHooks::save`：点击「保存」时在校验通过后调用；`Ok` 关闭窗口，`Err(中文原因)` 显示在窗口内并保持打开。
- `rebuild_index`：点击「重建索引」时调用；`None` 时按钮禁用，`Err(中文原因)` 在窗口内显示。
- `index_status`：打开窗口时、保存/重建后各调用一次，返回状态行文字。
- `hwnd/is_open/focus/close`：查询窗口句柄/存活状态、前置、关闭。

**`cli`**（`oml/main.py:803-852`；`run(args)` 等价 Python `main(argv)`，args 不含程序名；无参数 = `run`）
- `main`：读 `std::env::args()` 并返回退出码；`usage`：中文 `--help` 文本。子命令 run/start/quit/restart/status/list/jump/locate/install/uninstall，输出与退出码对齐 `oml/main.py:650-852`。

**其他增量**
- `launcher::launch_detached`：以无控制台方式启动同目录 `omlw.exe`（继承环境变量）；找不到返回 `Err`。
- `messages::WM_APP_PROBE_RESULT = WM_APP + 13`：wParam 1 = Everything 可用，0 = 不可用；仅本进程内部使用。`ControlAction::Pause`/`Resume` 语义为暂停/恢复热键（面板与托盘仍可用，`oml/main.py:499-514`）。
- **auto 模式自动停用**（Pass 2h 增，用户 2026-12-25 决定）：自建索引启用期间，连续 `AUTO_DEACTIVATE_STREAK`（2）次请求由 Everything **成功**服务（查询出错清零，空结果算成功）、且距上一次自动切换已过 `AUTO_SWITCH_COOLDOWN_SECS`（10 秒）→ 文件搜索线程先投结果，再在后台线程调用 `IndexService::deactivate_if_unchanged(epoch)`（info 日志），完成后投 `messages::WM_APP_INDEX_SWITCHED = WM_APP + 14` 刷新托盘提示。Everything 不可用时立即回落自建索引；冷却只约束自动停用这一个方向。后台线程停用前复核工作线程最近处理的模式仍是 auto（用户可能已经切走），不是则跳过并记一行 info；并用 `IndexService` 的生命周期纪元仲裁（Oracle 复核后修订，`2b92079`）：决定停用时取 `lifecycle_epoch()`，后台线程调用 `deactivate_if_unchanged(epoch) -> bool`，纪元已变（这期间有人启用、重配、重建过索引）就不停用并记一行 info。纪元快照取自**执行本次查询之前**，不是决定停用之后（Oracle 第四轮后修订）：查询进行中发生的启用同样会让任务作废。`activate`、`deactivate`、`ensure_ready`（每次进入都推进，Oracle 第三轮后修订，`0fbdf13`）、`reconfigure`、`rebuild`、`shutdown` 都推进纪元。生命周期操作（`activate`、`deactivate`、`deactivate_if_unchanged`、`reconfigure`、`rebuild`、`shutdown`，以及 `ensure_ready` 打开索引之后的步骤）由 `lifecycle_op` 锁串行（Oracle 第五轮后修订，`28b7d22`）：停用执行期间到达的启用会等停用完整结束再执行，最终状态以启用为准，不会留下「已启用但运行时没恢复」；`ensure_ready` 打开索引的阶段不持这把锁——在途的打开必须能被停用 / 重配 / 关闭立即作废（B1 门禁）。维护、扫描、监听线程都不获取这把锁。判定是纯函数 `filesearch::should_deactivate_builtin`；`EverythingOps` trait 是测试接缝。`cli::index_status_text_for` 给 `oml.exe status` 与设置窗口提供索引状态行，CLI 在 auto 模式下按 Everything 是否可用推断。
- `FileSearchWorker::set_index_service`：传入即视自建后端可用（即使仍在扫描），`None` 取消。
- `theme_for(name, dpi, font_size)`：`font_size` 来自配置（默认 14）；`Painter::set_show_process(show)`：绘制/主题套用处传入 `config.show_process`。

### 5.2 Pass 3 模块（`recency`、`win::icon`、热键与配置）

```rust
// src/recency.rs
pub const WRITE_INTERVAL: Duration = Duration::from_secs(5);
pub const PID_CACHE_LIMIT: usize = 256;
pub const PID_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
pub struct RecencyTable;  // new(entries), record(exe, now_ms) -> bool, snapshot(), pending_snapshot(), is_dirty(), is_due(now, interval), mark_written(now), take_pending_batch(now) -> Option<HashMap<String, RecencyEntry>>, restore_pending_batch(batch), take_dirty_snapshot()（旧接口）
pub fn tracker() -> Option<Arc<Mutex<RecencyTable>>>;
pub fn current() -> HashMap<String, RecencyEntry>;
pub fn record_use(exe: &str) -> std::io::Result<()>;
pub fn flush_now() -> std::io::Result<()>;
pub fn set_enabled(enabled: bool) -> Result<(), String>;
pub struct RecencyTracker;  // start() -> Result<Self, String>, stop(&mut self) -> std::io::Result<()>；Drop 时 stop()
// src/config.rs
pub fn save_recency(pending: &HashMap<String, RecencyEntry>) -> std::io::Result<()>;
pub fn record_app_use(exe: &str) -> std::io::Result<()>;  // 跟踪器未运行时走磁盘读—改—写
// src/win/icon.rs
pub const ICON_LOGICAL_SIZE: i32 = 16;
pub const MAX_ICONS: usize = 256;
pub fn normalize_path_key(path: &str) -> String;   // trim、'/'→'\'、转小写
pub fn window_icon_key(exe_path: &str) -> String;  // "exe:" + normalize_path_key
pub fn file_icon_key(is_dir: bool, name: &str) -> String; // "dir" / "ext:.扩展名" / "ext:"
pub fn generic_application_icon() -> isize;        // IDI_APPLICATION，系统共享句柄不释放
pub struct IconCache; // new(dpi), with_extractor(dpi, extractor), size_px(), generation(), len(), is_empty(), set_dpi(dpi) -> u64, clear() -> u64, lookup(key) -> CachedIcon, with_cached(key, f), put(key, Option<OwnedIcon>), prewarm(...)
// src/config.rs 新增键
// double_modifier: "ctrl" | "alt" | "shift"（默认 "ctrl"；非法值记 warn 回落默认；"win" 不支持并记 warn 回落）
// remember_recent: bool（默认 true）
pub const MAX_RECENCY_ENTRIES: usize = 256;
pub struct RecencyEntry { pub count: u32, pub last: u64 }
pub fn normalize_recency_key(key: &str) -> Option<String>;  // 小写 exe 文件名（去路径与标题），空键返回 None
```

- **`recency`**（SYS）：独立跟踪线程装 `SetWinEventHook(EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT)` 并自带消息循环；回调只做 pid → exe 名查询（缓存上限 256、有效期 1 小时，超限淘汰最早解析项）并更新 `RecencyTable`：`record` 按小写 exe 文件名归一化（`normalize_recency_key`），同时更新累计表 `entries` 与待写回增量 `pending`（`count` 饱和加一、`last` 为毫秒时间戳），累计表超出 256 条按 `(last, count, key)` 最小淘汰，`pending` 随之裁掉被淘汰的键。
- **写回语义**：`take_pending_batch(now)` 取出增量并清除脏标记、记录节流时间；`save_recency(pending)` 在跨进程锁 `state.json.lock`（`StateFileLock`，`LockFileEx`，与进程内锁合计 2 秒超时，超时返回 `io::ErrorKind::TimedOut`）内重读磁盘 `state.json`，对每个键 `disk.count = disk.count.saturating_add(pending.count)`、`last` 取较大值，保留未知键，再原子写入；因此面板与 CLI 等进程期间写入的同键计数会累加而不会被覆盖。保存失败（含锁超时）时 `restore_pending_batch` 把旧批次合并回 `pending`（不覆盖保存期间新产生的记录）并重新标脏，下次节流写回或 `flush_now` 重试；`remember_recent = false` 时不写也不删。
- **生命周期**：`set_enabled(enabled) -> Result<(), String>` 幂等；启用时若未运行则 `RecencyTracker::start() -> Result<Self, String>`（钩子安装且线程消息循环就绪才算成功，失败保持未启用、可重试），停用时 `stop()` 停止线程并最终写回、随后清空内存表（`current()` 变空），不删磁盘记录；`stop()` 最终写回失败时恢复批次并返回 `Err`。工作线程意外退出时 `finalize_worker` 清空活动表与生命周期状态（`enabled = false`），下次 `set_enabled(true)` 可重建。跟踪器未运行时 `record_use` 走磁盘读—改—写（`config::record_app_use`）。
- **单一写者**：面板（`src/ui/mod.rs`）与 CLI（`src/cli.rs`）都调用 `recency::record_use(exe_name)`，不再各自直写 `state.json`；跟踪器运行时只更新活动表，由跟踪器统一节流写回。CLI `jump` / `locate` 记录失败只向 stderr 写「记录最近使用失败：…」，退出码保持 0（`src/cli.rs` 的「退出码与 Python 版一致」契约不变，`4798f8b`）。配置保存时 `remember_recent` 变化会运行中启停跟踪线程（`src/app.rs`，失败回滚旧配置并提示），无需重启 GUI。排序：`rank_windows_with_recency` 只在空查询时使用 recency（30 天内使用过的应用，`last` 降序、`count` 降序、名称小写升序），非空查询不参与排序。
- **`win::icon`**（VISUAL）：缓存键见上；`size_px > 16` 的 `exe:` 键用 `PrivateExtractIconsW` 按目标尺寸提取源图标（`extract_icon_at_size`），失败回退 `SHGetFileInfoW` 的 Shell 小图标（窗口按 exe 路径不带 `USEFILEATTRIBUTES`，目录 / 文件按 `SHGFI_USEFILEATTRIBUTES` 与 `SHGFI_SMALLICON`），失败记负缓存（`Some(None)`）。目标尺寸 = `dpi::scale(16, dpi)`；DPI 变化或 `clear()` 整表清空并递增 `generation`。新键超出 `MAX_ICONS`（256）时清空整表再插入。后台 `prewarm` 线程按当前 `generation` 提取，完成后仅当代次与序号仍匹配时 `PostMessageW(WM_PAINT)` 通知面板重绘；绘制用 `with_cached` 在锁内取句柄，防止并发淘汰释放。UWP 窗口的 `exe_path` 来自真实进程（`src/win/window.rs` 的 `resolve_uwp_host`），取不到应用图标时显示宿主 / 通用图标（见 `known-issues.md` 第 25 条）。
- **热键与输入**（INPUT / PALETTE）：`double_modifier` 取 `ctrl` / `alt` / `shift` 之一，`DoubleCtrlDetector` 改为可配修饰键；热键解析放宽（`parse_hotkey` 支持更多键名与修饰键组合，详见 `src/hotkey.rs` 与其单测）。面板输入：拼音首字母搜索（`src/ui/model.rs` 内置常用应用名表）、Alt+数字直选（主键盘数字，小键盘留给 Alt 码输入，`0` = 第 10 项，带查询时同样生效）、输入法组字期间屏蔽面板动作、两行条目与图标、悬停选中、右键菜单（最小化 / 复制路径 / 定位，文件另有打开）。

## 6. 不变量（全部继承自 P0 复核，任何 pass 不得回退）

1. 钩子回调只做判定与入队。
2. 热键注册失败必须可见：启动错误框 + 日志，进程不留僵尸（互斥量、钩子、热键注册、托盘图标在所有退出路径按 §4 的顺序清理）。
3. 消息处理逐条隔离 panic；任何一条消息处理失败不影响后续（热键、托盘、搜索结果、退出）。
4. 面板显示后必须成为前台窗口且焦点在输入框：被拦住时按住 F24 再切，70ms、180ms 各重试一次。
5. 对外部进程的消息带超时且保证生效；启动路径不同步探测 Everything。
6. 自启只写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，命令行各段带引号。
7. `restart` 等控制窗口消失且互斥量释放后再启动新实例，最多等 5 秒（沿用 `oml/main.py:760-775`）。
8. 索引（Pass 2；Pass 3 修订）：扫描失败不删旧行；全表 `COUNT` 不进热路径（计数持久化在 `meta`）；watcher 停止先等未完成的 overlapped 读；监听溢出只丢弃该根的待处理变化并重扫该根（其他根不受影响，不全量重扫；扫描进行中溢出不重启扫描，等扫描结束再重扫该根）；全量扫描进行中维护不写索引（索引层对维护入口返回 `IndexError::Scanning`）；停用后重新启用走 `scan_requested` 标记的剪枝扫描（`rebuild` 与超过 24 小时仍是全量重建）；丢弃的变更批必须留持久化待补扫标记。
9. 配置写入原子化（临时文件 + rename），保留文件里的未知键；非法值回落默认并记日志（`hotkey` 除外：非法的热键字符串原样保留，由应用层解析失败后记 error 并禁用热键，不得回落成默认的 Ctrl+G 被意外注册）。
10. 启动常驻实例的 shell 命令必须以 0 退出（操作纪律：OpenCode 会清理非零退出命令的进程树）。
11. Everything 回复上限 16 MiB，且只接受 `dwData` 等于本次查询 cookie 的回复（`oml/everything.py:62`、473-526）。
12. 面板尺寸夹在鼠标所在显示器的工作区内。
13. 文件打开 / 定位失败必须可见（提示 + 日志），不静默吞掉。
14. 收到 `TaskbarCreated` 后重新添加托盘图标（`oml/main.py:323-326`、611）；当前没有托盘对象时改走带重试的 `create_tray`（成功记 info，失败记 warn），启动阶段重试耗尽则用消息框提示用户（`oml/main.py:383-387`）。
15. 控制窗口在所有工作线程退出前不得销毁；`PostMessageW` 投递失败的 `Box` 由发送方释放。
16. 持有窗口状态（`StateCell`）借用期间，不得调用任何可能同步重入窗口过程的 Win32 API（清单见 §5 的窗口状态所有权规则）。回调重入时外层借用必须已经释放：`dispatch` 遇到未释放的借用会丢弃该消息、记警告并累加 `dropped_messages`，正常运行期间这个计数恒为 0（冒烟脚本检查日志里没有「窗口回调重入」和「窗口过程发生 panic」）。
17. `FileIndex` 内部用一把 `Mutex` 保护 SQLite 连接；文件系统遍历不得持锁；每批写入一个事务。
18. `reconfigure` / `deactivate` / `shutdown` 必须使在途的 `ensure_open` / `ensure_ready` 失效，旧句柄不得在它们返回后被安装（以单调递增的 `generation` 校验，打开后的句柄仅在代际未变且未处于 stopping 时安装，否则在锁外关闭并返回错误）。
19. `auto` 模式下 Everything 恢复后，自建索引必须自动停用：不能让用户看不见的维护开销（监听、重扫、写入）在 Everything 可用时继续跑。
20. 输入法组字期间（`ImmGetContext` / `GCS_COMPSTR`）屏蔽面板动作（方向键、回车、数字选择等不触发行选择 / 打开），组字结束后恢复（Pass 3）。
21. `remember_recent = false` 时不记录、不写回 `state.json`，也不删除已有记录；`recency` 键归一化为小写 exe 文件名（去路径与标题，`normalize_recency_key`），旧 `u32` / `exe|title` 键加载时聚合，上限 256 条；多进程写回在 `state.json.lock` 内重读磁盘后按增量合并，不覆盖其他进程的记录。
22. `win::icon` 图标句柄只在持有缓存锁期间用于绘制（`with_cached`），淘汰 / 失效释放的句柄不会被正在进行的绘制使用。

## 7. 隔离与冒烟

- 已部署的 Python 实例持有 `Local\oh-my-listary`，窗口类 `omlTrayWindow` / 标题 `oh-my-listary-tray`。Rust 版未设置 `OML_DATA_DIR` 时与它完全同名，切换后无缝接管。
- 设置 `OML_DATA_DIR` 时，`instance_identity()` 对数据目录规范化（`std::path::absolute` → 转小写，`dir` 与 `dir\.` 得到同一身份）后计算自实现的 FNV-1a 64 位，互斥量名、窗口类名、窗口标题都追加 `-<16 位十六进制>`，隔离实例因此可与已部署实例并存。不用 `DefaultHasher`（算法不保证跨版本稳定），不为此引入依赖。
- 后缀只隔离互斥量与窗口查找，**不隔离全局输入**：并存的实例必须使用不同的注册热键，且隔离一侧设 `double_ctrl=false`，否则两个全局钩子都会唤出各自的面板。
- 对隔离实例执行 CLI 时必须带同一个 `OML_DATA_DIR`；`restart` 启动的新进程继承环境变量。
- 冒烟用隔离数据目录 + 冷门热键 + `double_ctrl=false`，避免与已部署实例抢热键。
- 需要真实桌面的测试标 `#[ignore]`，在解锁桌面上手动跑：`cargo test --release -- --ignored --nocapture --test-threads=1`。

## 8. 测试策略

- 纯逻辑：把 Python `tests/` 里对应用例逐条移植为 Rust 单测，用例名保留原名（`py_` 前缀）。重点：`test_search*`、`test_hotkey*`、`test_config*`、`test_filesearch*`、`test_everything*`、`test_indexer*`、`test_watcher*`、`test_settings_form*`、`test_ui*` 中不依赖 Tk 的部分。
- 需要替换系统调用的逻辑（前台切换重试、钩子线程状态机）通过注入闭包或小 trait 做单测。
- 真机冒烟移植 `smoke_hotkey.py`、`smoke_tray.py`、`smoke_everything.py`、`smoke_index.py`、`smoke_index_watch.py` 的检查项。
- Pass 3 新增的 `#[ignore]` 真机用例（完整清单与人工验证要点见 `docs/known-issues.md` 第 29、30 条）：`tests/recency_hook.rs`（真实前台切换记录）、`tests/panel_ops.rs`（真实输入法组字、右键菜单复制路径与最小化——空闲的已解锁桌面、`right_click_explorer_action_manually_explorer`——人工点击）、`tests/sys_window.rs` 的 `uwp_probe`（桌面上有打开的 UWP 窗口）、`tests/visual_snap.rs` / `tests/visual_layout.rs`（真机 BitBlt 截图与几何；无交互桌面下截图全黑，离屏渲染快照可用）。
- 每个 lane 交付前：`cargo test`、`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`（只对自己的文件）。
- 性能基准：`tests/index_search_bench.rs` 的 `bench_search_latency_and_recall`（`#[ignore]`）在合成百万行库上测自建索引检索的 p50 / p95 / 最大时延与 recall@50；运行 `cargo test --release --test index_search_bench -- --ignored --nocapture`（`OML_BENCH_ROWS`、`OML_BENCH_ITERS`、`OML_BENCH_DB`、`OML_BENCH_OUT` 可调）。2026-12-21 基线（release，100 万行，候选上限 1000）：`name_cf LIKE '%词%'` 用不上索引，需要扫全表的查询 p50 约 200 ms；命中数超过候选上限时 recall@50 只有 0–0.22（`report` 146472 命中 → 0，`合同` 9808 命中 → 0.10，`budget` 3909 命中 → 0.22），因为候选是按表顺序截取的任意 1000 行，真实 top-50 大多不在其中。
- 写入量（Pass 2h）：门槛测试 `tests/index_scan_delta.rs`、`tests/index_scan_group_commit.rs`（空库第一次建索引按组提交 < 2 MB；内容不变再扫只写 meta）、`tests/index_batch_commit.rs`（400 条操作一次调用 WAL < 1 MB，逐条 > 4 MB）、`tests/index_batch_service.rs`、`tests/index_overflow.rs`、`tests/app_auto_mode.rs`、`tests/index_oracle_fixes.rs`（缓冲代次、取消时级联删除、排除根清理、清理候选复核）、`tests/index_maint_scanning.rs`（扫描期间维护不写库、扫描结束后补上）；真实库副本上的量测 `tests/index_write_bench.rs`（`bench_scan_rescan_writes_on_real_db_copy`，`#[ignore]`）与 `tests/index_rescan_bench.rs`。整机对照用隔离实例量进程 I/O：真实库副本强制全量扫描，旧构建（24578f4）写 36.5 GB、340 秒，新构建写 1.7 GB（对应真实变更）约 70 秒；内容不变时再启动不触发全量扫描，每分钟写约 0.2 MB。空库第一次建索引（31,800 条）10 秒、写入约 30 MB（旧构建约 529 MB）。缩小根目录范围后的第一次全量扫描要删掉范围外的旧行：224 万行约 70 秒、写 9.2 GB（一次性，见 `known-issues.md` 第 19 条）。

## 9. Pass 计划

| Pass | 目标（一句话） | 收尾证据 |
| --- | --- | --- |
| R0 | 可编译的骨架：工程、全部模块桩、契约类型、冻结文件 | `cargo build`、`cargo test`、`cargo clippy` 全绿 |
| 1 Sketch | Rust 版能完成核心动作：托盘常驻、两种热键唤出面板、窗口实时筛选与切换、Everything 文件结果打开/定位；读 Python 版同一份配置 | 隔离实例真机走通 9 条冒烟；`cargo test` 全绿 |
| 2 Structure | 行为对等 P0：自建索引与监听、设置窗口、自启、全部 CLI、日志、启动失败可见、restart 竞态；`font_size`、`show_process` 生效；`autostart::RUN_VALUE` 统一为 `"oh-my-listary"`（与 `oml/autostart.py:11` 一致）。已知待解：CLI 请求确认；`locate → record_use` 与常驻实例之间的丢失更新（文件锁或交由主实例写入） | Python 版冒烟的 Rust 移植全部通过 |
| 3 Detail | P1 体验（图标、两行、高亮、最近使用排序、UWP 名称、窗口过滤、IME 组字、右键菜单）与 P2/P3 质量；双击触发前用 `GetAsyncKeyState` 复核修饰键 | Oracle 门禁 + 用户试用；Oracle 终审两轮（第一轮不放行：1 阻塞 + 4 应修 + 4 建议；第二轮 1 应修）已全部修复合入，`rust` = `fe4cb00`，696 通过 / 0 失败 / 28 ignored，待切换 |
| 切换 | 合并 `rust` → `main`，本机直接覆盖安装 Rust 版（exe 放在现部署目录 `D:\Code\Projects\oh-my-listary`，Run 键改指 `omlw.exe`），Python 版一并归档，README 重写 | 用户确认 |

已知问题（改造前就有的、Python 版也有同类做法的）单独记在 `docs/known-issues.md`，留给后续阶段一并修复；Pass 3 开工前先过一遍。

## 10. 部署、推送与归档（用户 2026-12-19 决定）

- **推送**：`rust` 分支按里程碑推送到 origin；合并到 `main` 之前仍须用户确认（对等并试用）。
- **部署**：不另建 `%LOCALAPPDATA%` 安装目录；切换时在现部署目录原地覆盖——放 `omlw.exe` / `oml.exe`，Run 键从 `pythonw.exe omlw.pyw` 改为 `omlw.exe`（命令行各段带引号，不变量 6）；数据目录 `%APPDATA%\oh-my-listary\` 不变，配置与状态直接沿用。
- **归档**：切换后本机 Python 版一并归档，不再保留可运行的 Python 入口；具体形式（移入 `legacy/python/` 或只留标签）切换时由用户定。
- 覆盖安装与归档替换了开机自启项和现用文件，执行前独立复核并覆盖真实启动路径（Run 键 → `omlw.exe` → 托盘 → 热键唤出）。
- **发布包**：免安装 zip `dist/oml-<版本>-win-x64.zip`，平铺 `omlw.exe`、`oml.exe`、`LICENSE`、`THIRD_PARTY_NOTICES.md`；打包命令 `powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1`（加 `-SkipBuild` 可跳过 release 构建）；第三方许可见 `THIRD_PARTY_NOTICES.md`。
