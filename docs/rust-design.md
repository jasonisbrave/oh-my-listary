# oh-my-listary Rust 版设计（`rust` 分支）

> 行为基线：`main` @ `aa60a34` 的 Python 实现（P0 全部 + 热修复）与其 `tests/`。本文是 Rust 版的模块边界、线程模型和跨模块契约；与 Python 源码冲突时，**行为以 Python 源码和测试为准，结构以本文为准**，并把差异报给 Orchestrator。
> 用户已确认的决定（2026-12-19）：界面用原生 Win32 自绘；同仓库 `rust` 分支开发，功能对等并试用确认后合并切换；重构时顺手做 P1。
> 评审修订（2026-12-19，Oracle Pass 1 attempt 1）：控制协议与 Python 对齐（§5 messages.rs）、控制窗口先于热键与面板创建（§4）、`FileResults` 所有权与清理顺序冻结（§4、§6）、持久化规则（§5 config.rs）、隔离边界（§7）、热键线程同步（§5 hotkey.rs）。
> 门禁修订（2026-12-19，Oracle Pass 1 门禁）：窗口状态改为 `StateCell` 并订立借用规则（§5 win/msg.rs、§6-16）；托盘菜单改为关联函数（§5 tray.rs）；热键配置的非法值不再回落默认值（§5 app.rs、§6-9）；需要真实桌面的测试一律 `#[ignore]`（§8）。
> Pass 1a 落地修订（2026-12-19，Orchestrator）：`EverythingClient::version()` 返回四元组（含 build）；`HotkeyThread` 增加 `stop_timeout(&mut self, Duration) -> bool`（`stop()` = 3 秒）；`filesearch` 增加纯函数 `split_terms` / `rank_file_hits`；`PaletteModel::PAGE_SIZE = 8`；`Painter` 缓存 GDI 资源（不再 `Copy`），另加 `paint_to_memory` 供快照测试；托盘按 `NOTIFYICON_VERSION_4` 语义回调（左键 `lParam = WM_LBUTTONUP`，右键 `lParam = WM_CONTEXTMENU`，坐标在 `wParam`，与 Python 的 legacy 语义不同，见 §5 tray.rs 备注）。

## 1. 目标

用 Rust 重写 Python 版并接续 P1–P3：托盘常驻、双击 Ctrl / 热键唤出面板、窗口筛选与切换、文件搜索（Everything 优先，自建索引可选）、设置、开机自启、CLI。

## 2. 技术选型

- 工具链：stable MSVC（本机 1.100.1），edition 2024，`cargo fmt` + `cargo clippy`。
- 依赖白名单（新增须 Orchestrator 同意）：
  - `windows`：微软官方 Win32 绑定，只开用到的 feature（当前 22 个，见 `Cargo.toml`；每新增一个都要在 `tests/api_probe.rs` 里加一条引用该 feature 符号的探针）。
  - `serde_json`：读写与 Python 版**同一份** `config.json` / `state.json`（手写规范化，不用 derive）。
  - `rusqlite`（`bundled`）：自建索引库，schema 与 Python 版兼容（`index.sqlite3`，`user_version=2`）。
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
| `src/hotkey.rs`、`config.rs`、`logging.rs`、`cli.rs`、`src/autostart.rs` | 热键与钩子线程、配置与状态、日志、CLI、自启 | INPUT |
| `src/ui/mod.rs`、`src/ui/model.rs`、`src/search.rs` | 面板窗口与输入、面板模型、打分 | PALETTE |
| `src/ui/theme.rs`、`src/ui/layout.rs`、`src/ui/paint.rs`、`tests/visual_snap.rs` | 主题、布局（纯函数）、GDI 绘制、视觉快照 | VISUAL |
| `src/everything.rs`、`src/filesearch.rs`、`src/launcher.rs` | Everything IPC、文件搜索与后台线程、打开/定位 | FILES |
| `src/indexer.rs`、`src/watcher.rs`、`src/index_service.rs`、`src/win/icon.rs`、`src/win/foreground_hook.rs`、`src/ui/settings.rs` | Pass 2/3 | 届时指定 |

**并行纪律**：每个 lane 在自己的 git worktree 和子分支（Pass 1 用 `p1/<lane>`，如 `p1/sys`；`rust` 本身是分支名，不能用 `rust/<lane>`）上工作，只改归属表里自己的文件；需要动别人的文件或冻结文件时停下报给 Orchestrator。完成后在子分支提交（不推送），由 Orchestrator 合并进 `rust`。

## 4. 线程模型

| 线程 | 拥有 | 规则 |
| --- | --- | --- |
| 主线程（UI） | **控制窗口**（隐藏顶层窗口，兼作托盘回调窗口；类名 `omlTrayWindow`、标题 `oh-my-listary-tray`）、面板窗口、设置窗口；`GetMessageW` 循环 | 窗口枚举、绘制、配置读写、前台切换都在这里。热键、托盘、文件结果、外部控制消息**一律投递控制窗口**，由主线程直接路由给当前面板。Python 的 `after()` 轮询一律换成消息（`PostMessageW` / `PostThreadMessageW`）和 `SetTimer`。 |
| 钩子线程 | `WH_KEYBOARD_LL` 钩子、`RegisterHotKey(hwnd=NULL)`；自带消息循环 | **回调里只做双击判定和入队** `PostMessageW(控制窗口, WM_APP_HOTKEY, source, 0)`，不做任何可能阻塞的事。就绪 / 失败原因经 `mpsc` 回传，不依赖主线程的消息循环；停止 = `PostThreadMessageW(tid, WM_QUIT)` + join。 |
| 文件搜索线程 | 防抖、查询序号、`FileSearch::search`、Everything 查询窗口与消息泵 | 结果 `Box::into_raw` 后 `PostMessageW(控制窗口, WM_APP_FILE_RESULT, 0, ptr)` 回传；所有权规则见下。 |
| 索引线程（Pass 2） | 扫描线程、每个根目录一个 watcher 线程（overlapped）、维护线程 | 状态放 `Arc<Mutex<..>>`，变化时给托盘窗口投递通知消息。 |
| 前台事件钩子（Pass 3） | `SetWinEventHook(EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT)`，装在主线程 | 回调只记录「exe → 最近激活时间」，写入内存，定期落盘。 |

约定：
- 所有 `extern "system"` 回调（WndProc、钩子、定时器）统一经过 `win::msg` 的分发包装：内部 `std::panic::catch_unwind`，记日志后返回安全默认值，**绝不让 panic 穿过 FFI**（Rust 会直接 abort）。这对应 P0 复核的阻塞 1。
- 跨线程只传 POD、`Box` 裸指针或 `Arc`；HWND 一律用 `isize`，不跨 lane 暴露 `windows` crate 类型。
- 不用 `SMTO_NOTIMEOUTIFNOTHUNG`；对外部进程发消息一律带超时且保证生效。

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
pub struct InstanceLock;  // acquire(identity: &InstanceIdentity) -> Result<InstanceLock, WinError>；已有实例 → Err（ERROR_ALREADY_EXISTS）；被放弃的互斥量视为可获取；Drop 释放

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
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run"; pub const RUN_VALUE: &str = "OhMyListary";  // 只写 HKCU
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
pub struct Theme;  pub fn theme_for(name: &str, dpi: u32) -> Theme;  // dark | light（未知名称回落 dark）；96 DPI 为基准按 dpi/96 缩放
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
pub struct Painter;  // new(dpi), paint(hwnd, &PaletteModel, &Theme)（处理 WM_PAINT，双缓冲）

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

## 6. 不变量（全部继承自 P0 复核，任何 pass 不得回退）

1. 钩子回调只做判定与入队。
2. 热键注册失败必须可见：启动错误框 + 日志，进程不留僵尸（互斥量、钩子、热键注册、托盘图标在所有退出路径按 §4 的顺序清理）。
3. 消息处理逐条隔离 panic；任何一条消息处理失败不影响后续（热键、托盘、搜索结果、退出）。
4. 面板显示后必须成为前台窗口且焦点在输入框：被拦住时按住 F24 再切，70ms、180ms 各重试一次。
5. 对外部进程的消息带超时且保证生效；启动路径不同步探测 Everything。
6. 自启只写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，命令行各段带引号。
7. `restart` 等控制窗口消失且互斥量释放后再启动新实例，最多等 5 秒（沿用 `oml/main.py:760-775`）。
8. 索引（Pass 2）：扫描失败不删旧行；全表 `COUNT` 不进热路径；watcher 停止先等未完成的 overlapped 读；扫描进行中溢出只置标志不重启；停用后重新启用全量扫描。
9. 配置写入原子化（临时文件 + rename），保留文件里的未知键；非法值回落默认并记日志（`hotkey` 除外：非法的热键字符串原样保留，由应用层解析失败后记 error 并禁用热键，不得回落成默认的 Ctrl+G 被意外注册）。
10. 启动常驻实例的 shell 命令必须以 0 退出（操作纪律：OpenCode 会清理非零退出命令的进程树）。
11. Everything 回复上限 16 MiB，且只接受 `dwData` 等于本次查询 cookie 的回复（`oml/everything.py:62`、473-526）。
12. 面板尺寸夹在鼠标所在显示器的工作区内。
13. 文件打开 / 定位失败必须可见（提示 + 日志），不静默吞掉。
14. 收到 `TaskbarCreated` 后重新添加托盘图标（`oml/main.py:323-326`、611）。
15. 控制窗口在所有工作线程退出前不得销毁；`PostMessageW` 投递失败的 `Box` 由发送方释放。
16. 持有窗口状态（`StateCell`）借用期间，不得调用任何可能同步重入窗口过程的 Win32 API（清单见 §5 的窗口状态所有权规则）。回调重入时外层借用必须已经释放：`dispatch` 遇到未释放的借用会丢弃该消息、记警告并累加 `dropped_messages`，正常运行期间这个计数恒为 0（冒烟脚本检查日志里没有「窗口回调重入」和「窗口过程发生 panic」）。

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
- 每个 lane 交付前：`cargo test`、`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`（只对自己的文件）。

## 9. Pass 计划

| Pass | 目标（一句话） | 收尾证据 |
| --- | --- | --- |
| R0 | 可编译的骨架：工程、全部模块桩、契约类型、冻结文件 | `cargo build`、`cargo test`、`cargo clippy` 全绿 |
| 1 Sketch | Rust 版能完成核心动作：托盘常驻、两种热键唤出面板、窗口实时筛选与切换、Everything 文件结果打开/定位；读 Python 版同一份配置 | 隔离实例真机走通 9 条冒烟；`cargo test` 全绿 |
| 2 Structure | 行为对等 P0：自建索引与监听、设置窗口、自启、全部 CLI、日志与 doctor、启动失败可见、restart 竞态。已知待解：CLI 请求确认；`locate → record_use` 与常驻实例之间的丢失更新（文件锁或交由主实例写入） | Python 版冒烟的 Rust 移植全部通过 |
| 3 Detail | P1 体验（图标、两行、高亮、最近使用排序、UWP 名称、窗口过滤、IME 组字、右键菜单）与 P2/P3 质量；双击触发前用 `GetAsyncKeyState` 复核修饰键 | Oracle 门禁 + 用户试用 |
| 切换 | 合并 `rust` → `main`，本机直接覆盖安装 Rust 版（exe 放在现部署目录 `D:\Code\Projects\oh-my-listary`，Run 键改指 `omlw.exe`），Python 版一并归档，README 重写 | 用户确认 |

## 10. 部署、推送与归档（用户 2026-12-19 决定）

- **推送**：`rust` 分支按里程碑推送到 origin；合并到 `main` 之前仍须用户确认（对等并试用）。
- **部署**：不另建 `%LOCALAPPDATA%` 安装目录；切换时在现部署目录原地覆盖——放 `omlw.exe` / `oml.exe`，Run 键从 `pythonw.exe omlw.pyw` 改为 `omlw.exe`（命令行各段带引号，不变量 6）；数据目录 `%APPDATA%\oh-my-listary\` 不变，配置与状态直接沿用。
- **归档**：切换后本机 Python 版一并归档，不再保留可运行的 Python 入口；具体形式（移入 `legacy/python/` 或只留标签）切换时由用户定。
- 覆盖安装与归档替换了开机自启项和现用文件，执行前独立复核并覆盖真实启动路径（Run 键 → `omlw.exe` → 托盘 → 热键唤出）。
