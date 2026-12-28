# oh-my-listary

Windows 下的窗口查找与跳转工具：常驻托盘，按全局热键唤出面板，筛选并切换到已打开的窗口，也可以在同一个面板里搜索文件并打开或在资源管理器中定位。纯 Rust 实现，界面为原生 Win32。

## 特性

- **热键唤出**：默认注册全局热键 `Ctrl+G`，并支持双击 Ctrl 唤出面板；可在设置窗口修改热键、双击间隔，托盘菜单可暂停或恢复热键。
- **窗口搜索与切换**：枚举当前用户可切换的顶层窗口（过滤不可见、DWM cloaked、工具窗口与带 owner 的窗口），按标题和进程名做子序列匹配打分，结果按分数降序排列；回车把选中窗口切到前台。
- **文件搜索**：优先通过 Everything 查询；Everything 未运行时自动切换到自建索引。回车打开文件，`Ctrl+Enter` 在资源管理器中定位文件。
- **自建文件索引**：使用 SQLite 保存文件名与目录，首次全量扫描，之后由后台目录监听增量维护；可在设置窗口配置索引根目录、排除目录名和排除路径，并可重建索引。
- **设置窗口**：可调整热键、双击 Ctrl 开关与间隔、面板宽度、字体大小、主题、最多结果数、窗口置顶、是否显示进程名，以及文件搜索模式、最多显示条数和自建索引范围。
- **命令行与开机自启**：`oml.exe` 提供状态查询、窗口列表、跳转、定位以及启动/退出/重启常驻实例等子命令；`install` / `uninstall` 写入或删除当前用户的登录自启项。

## 安全与隐私

- 不向任何进程注入 DLL，也不修改其他程序的内存或窗口。
- 全局热键使用 `RegisterHotKey` 注册；双击 Ctrl 通过 `WH_KEYBOARD_LL` 低级键盘钩子检测，钩子只观察按键，不拦截也不转发其他输入。
- Everything 集成只向其窗口发送窗口消息做只读查询，不加载 Everything 的 DLL，也不读写其数据库文件。
- 自建索引只读扫描文件系统，索引数据只写入本工具的数据目录；配置、状态与日志也都在该目录内。
- 全部逻辑为 Rust 源码，依赖仅 `windows`、`rusqlite`（bundled）与 `serde_json`，可自行审阅和构建。

## 安装与运行

1. 构建（见下文）后，`target\release\` 下会得到两个可执行文件：
   - `omlw.exe`：常驻实例（托盘、热键、面板）；
   - `oml.exe`：命令行入口。
2. 将两者放在同一目录；`oml.exe start` 会启动同目录的 `omlw.exe`。
3. 首次使用可执行 `oml.exe install` 设置当前用户登录后自动启动，`oml.exe uninstall` 取消；也可以在托盘菜单里切换「开机自启」。
4. `oml.exe start` 以无控制台方式在后台启动常驻实例；不带参数的 `oml.exe` 等价于 `oml.exe run`，常驻运行并注册全局热键。
5. 常驻实例唯一：已有实例运行时，再次执行 `oml.exe run` 或再次启动 `omlw.exe` 都只会唤出已有实例的面板并退出（退出码 3），不会产生第二个实例。
6. 退出常驻实例：使用托盘菜单的「退出」，或执行 `oml.exe quit`。

## 构建

- Rust stable，edition 2024（需要 Rust 1.85 或更新）。
- MSVC 生成工具（Windows 上的默认工具链）。
- 在仓库根目录执行：

```powershell
cargo build --release
```

## 命令行

`oml.exe --help` 输出：

```
usage: oml [-h] {run,start,quit,restart,status,list,jump,locate,install,uninstall} ...

快速查找、定位并跳转到已打开的窗口（开源 Listary 风格快速切换工具）。

子命令：
  run                     在后台常驻运行并注册全局热键（默认命令）
  start                   以无控制台方式在后台启动常驻实例
  quit                    让正在运行的常驻实例退出
  restart                 重启正在运行的常驻实例
  status                  查看常驻实例是否正在运行
  list [query] [--limit LIMIT]
                          列出与模糊查询匹配的打开窗口
  jump query              跳转到最匹配的打开窗口
  locate query            闪烁并定位最匹配窗口对应的可执行文件
  install                 设置当前用户登录后自动启动 oh-my-listary
  uninstall               取消当前用户的开机自启设置

选项：
  -h, --help              显示帮助并退出

list 选项：
  --limit LIMIT           最多输出的窗口条数（默认 20）
```

## 配置与数据目录

数据目录默认为 `%APPDATA%\oh-my-listary`；设置环境变量 `OML_DATA_DIR` 可覆盖（空字符串视为未设置）。

| 文件 | 用途 |
|---|---|
| `config.json` | 用户配置：`hotkey`、`double_ctrl`、`double_ctrl_ms`、`max_results`、`width`、`font_size`、`show_process`、`topmost`、`theme`，以及 `file_search`（`mode`、`max_results`、`builtin` 下的 `roots` / `exclude_names` / `exclude_paths`） |
| `state.json` | 运行状态：窗口使用次数（`recency`），写回时保留未知键 |
| `index.sqlite3` | 自建文件索引数据库 |
| `oml.log` | 运行日志 |

## 自建索引说明

- 启用时机：文件搜索模式为 `builtin` 时始终使用自建索引；为 `auto` 时优先 Everything，Everything 未运行则自动切换到自建索引。
- 首次扫描：索引为空时对配置的索引根目录做全量扫描；根目录留空表示所有本地固定磁盘的根目录，也可在设置窗口或配置文件中指定。
- 增量维护：索引服务在后台监听目录变化，增量更新 SQLite 索引，无需手动重建。
- 设置窗口的「自建索引」区域可配置索引根目录、排除目录名、排除路径，显示索引状态，并提供「重建文件索引」按钮；托盘菜单在非 Everything 模式下也有「重建文件索引」。

## 测试与冒烟

```powershell
# 单元测试
cargo test

# 需要真实桌面的 ignored 测试（会短暂占用桌面）
cargo test --release -- --ignored --nocapture --test-threads=1

# 隔离实例冒烟（需要 Python 3，仅此脚本使用 Python）
python scripts\smoke_isolated.py target\release\omlw.exe

# 发布打包
powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1
```

冒烟脚本使用临时数据目录（`OML_DATA_DIR`）、冷门热键 `Ctrl+Alt+Shift+F12` 并关闭双击 Ctrl，不影响已部署的实例。

## 开发文档与许可

- 设计文档：`docs/rust-design.md`
- 已知问题：`docs/known-issues.md`
- 许可证：MIT，见 `LICENSE`

## 归档说明

Python 版已归档，不再维护。归档形式为标签 `python-final`（指向提交 `aa60a34`）；本仓库当前树中不再保留 Python 实现与 Python 测试。源码注释中「与 Python 一致」之类的表述，指的是该标签下的实现。
