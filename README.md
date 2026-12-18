# oh-my-listary

一个开源、可审计的 Windows 窗口「查找 / 定位 / 跳转」工具，用来替代闭源的 Listary QuickSwitch。

它不向任何进程注入 DLL：全局热键用 `RegisterHotKey`，双击 Ctrl 用 `WH_KEYBOARD_LL` 低级键盘钩子。低级钩子由系统装到全局（否则收不到其他进程里的按键），但钩子回调只在本进程的消息循环里执行，不会进入其他进程。Everything 集成只用窗口消息发送只读查询，不加载它的 DLL，也不改它的数据库。全部逻辑为 Python 标准库 + `ctypes`，源码可直接审阅。

## 背景：为什么替代 Listary

用 REA（`rea-dotnet-static`）对 `Listary.exe` 做过静态分析（仅读取元数据，不加载目标代码）：

- .NET Framework 4.8 / WPF 程序，程序集 6.2.0.42，1331 个类型、5962 个方法
- 引用 `Sentry` / `NLog`（遥测），并带 `ListaryHook32/64.dll`、`ListaryHookHost*.exe` 及约 65 个 `Hook` / `HookedWindows` 类型，即通过注入式钩子捕获按键——这是信任风险的来源
- 热键线索：`ListarySettings` 含 `QuickSwitchHotkey`、`ShowListaryHotkey`、`OpenPreviewHotkey` 等；跳转原语为 `WindowUtils.ForceForegroundWindow`
- 用户配置里没有热键覆盖项，因此实际使用的是默认值：双击 Ctrl 显示、Ctrl+G 快速切换
- `OpenPreviewHotkey`（空格预览）会与 QuickLook 的空格预览冲突

切换前可以先备份 Listary 的配置（`Preferences.json`，含 Pro 许可密钥）；备份不要放进 git 仓库。

## 功能

- **查找**：输入即模糊过滤，匹配窗口标题、进程名、窗口类名；支持直接子串匹配加分与子序列匹配
- **跳转**：Enter 强制把目标窗口切到前台（含 `AttachThreadInput` 规避前台锁定），最小化窗口自动还原
- **定位**：Ctrl+Enter 闪烁目标窗口，并在资源管理器中选中其 exe
- **热键复用**：双击 Ctrl 和 Ctrl+G 都能唤出面板，沿用 Listary 的肌肉记忆
- **QuickLook 保护**：空格不可能被注册为热键；面板关闭时完全不截获空格

## 快速开始

需要 Python 3（已在 3.14 验证），不依赖任何第三方包。在仓库目录下：

```bat
oml.bat          :: 带控制台启动，便于看启动输出
```

等价于 `python -m oml run`，启动后常驻后台。按 `双击 Ctrl` 或 `Ctrl+G` 唤出面板。

日常使用建议无控制台方式：双击 `omlw.pyw`，或执行 `python -m oml start`。

## 使用

面板内按键：

| 按键 | 作用 |
| --- | --- |
| 输入字符 | 模糊过滤窗口 |
| ↑ / ↓ | 选择结果 |
| Enter | 跳转到选中窗口 |
| Ctrl+Enter | 定位：闪烁窗口并在资源管理器显示其 exe |
| Esc | 关闭面板 |

面板里不提供关闭窗口的操作，Esc 只关闭面板本身。

### 托盘与设置

常驻后通知区域（托盘）有图标，提示文字显示热键状态和文件索引状态。右键菜单：

- **唤出面板**
- **暂停热键 / 恢复热键**：暂停后双击 Ctrl 和 `Ctrl+G` 都不生效
- **开机自启**（勾选项）：只写当前用户的 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，不弹 UAC
- **设置…**：可视化修改热键、双击 Ctrl、面板外观和文件搜索，保存后立即生效
- **重建文件索引**：文件搜索不是「仅 Everything」模式时出现，立即做一次全量重扫

### 命令行

便于脚本或调试：

```bat
python -m oml list [查询]        :: 列出匹配窗口及分数、hwnd、pid
python -m oml jump <查询>        :: 直接跳到最佳匹配窗口
python -m oml locate <查询>      :: 直接定位最佳匹配窗口
python -m oml run                :: 在当前控制台常驻运行（默认命令）
python -m oml start              :: 无控制台启动一个常驻实例
python -m oml status             :: 查看常驻实例是否在运行
python -m oml quit               :: 让常驻实例退出
python -m oml restart            :: 重启常驻实例
python -m oml install            :: 登录后自动启动
python -m oml uninstall          :: 取消开机自启
```

常驻实例只能有一个：再次启动不会产生第二个实例，而是唤出面板。退出用托盘菜单「退出」或 `python -m oml quit`。

## 配置

配置文件：`%APPDATA%\oh-my-listary\config.json`，首次运行自动生成。

```json
{
  "hotkey": "ctrl+g",
  "double_ctrl": true,
  "double_ctrl_ms": 350,
  "max_results": 12,
  "width": 720,
  "font_size": 14,
  "show_process": true,
  "topmost": true,
  "theme": "dark",
  "file_search": {
    "mode": "auto",
    "max_results": 8,
    "builtin": {
      "roots": [],
      "exclude_names": ["$recycle.bin", "system volume information", "node_modules", ".git", "__pycache__"],
      "exclude_paths": ["%WINDIR%"]
    }
  }
}
```

- `hotkey`：系统级注册热键，默认 `ctrl+g`。不支持以空格为主键（会拒绝并报错），以免抢占 QuickLook。
- `double_ctrl` / `double_ctrl_ms`：双击 Ctrl 唤出面板及其判定时间窗。
- `max_results` / `width` / `font_size` / `show_process` / `topmost`：面板外观与结果数量。

最近跳转过的窗口会记录权重，排序时优先出现；状态存于 `%APPDATA%\oh-my-listary\state.json`。

## 文件搜索

面板在「窗口」结果之后显示「文件」组（`file_search.max_results` 控制最多显示条数，默认 8）。文件搜索有三种模式：

- `auto`（默认）：本机 Everything 正在运行且数据库已加载时用 Everything；否则自动回退到自建索引。
- `everything`：只用 Everything，不建立自建索引。
- `builtin`：只用自建索引。

可在设置窗口的「文件搜索」分区切换模式，并配置自建索引：

- `roots`：要索引的目录列表，每行一个；留空表示所有本地固定磁盘的根目录。
- `exclude_names`：按目录名排除（不区分大小写，例如 `node_modules`），命中的目录整棵子树不索引。
- `exclude_paths`：按路径前缀排除，支持 `%ENV%` 环境变量（例如 `%WINDIR%`）。
- 面板的 `Enter` 打开文件，`Ctrl+Enter` 在资源管理器中定位；文件索引状态（条目数、是否扫描中）显示在托盘提示、托盘右键菜单和设置窗口中，可随时「重建文件索引」。

自建索引查询只按**文件名**做不区分大小写的子串匹配，不搜索文件内容。索引保存在数据目录的 `index.sqlite3`。首次启用（或上次全量扫描超过 24 小时）时会在后台全量扫描，期间面板仍显示已入库的结果并标注「索引中」。扫描完成后通过 `ReadDirectoryChangesW` 监听索引根目录，新建、删除、重命名通常在约 1 秒内反映到索引；监听缓冲溢出会自动触发一次全量重扫。

已知局限：只搜文件名不搜内容；程序未运行期间的改动要等下次启动的全量扫描（或手动重建）才会进入索引；超过 260 字符的路径在未开启系统长路径支持时会被跳过；条目达到百万级时检索会变慢。

## 已知限制

- 双击 Ctrl 使用低级键盘钩子，需保持 oh-my-listary 进程常驻；进程退出后热键失效。
- 低级钩子在 UAC 提升的高完整性进程窗口中可能收不到按键，这是 Windows 的常规限制。
- 只列出顶层可见、且没有被系统隐藏（`DWMWA_CLOAKED`）的窗口；其他虚拟桌面上的窗口不会出现。
- 窗口标题为空、带所有者窗口（对话框）或工具窗口（带 `WS_EX_TOOLWINDOW` 且非 `WS_EX_APPWINDOW`）会被忽略。
- 跳转时如果系统不允许直接切换前台，会先模拟一次按下并松开 Alt 再重试（`AttachThreadInput` 对权限更高的窗口无效）。个别应用会拒绝被切到前台，这时面板关闭但目标窗口不切换。
- 双击 Ctrl 来自键盘钩子，Windows 不会因此允许本进程直接取得前台。面板显示时如果被系统拦住，会模拟按下并松开 F24（没有动作的键）再切换，这样面板一出来就能直接输入；按下的那一下会先送到当时的前台窗口，个别程序给 F24 绑定了功能的话可能被触发。
- 面板里不能关闭窗口。

## 许可证

以 [MIT 许可证](LICENSE) 开源，可自由使用、修改和分发。
