//! 全局热键注册、低级键盘钩子与双击 Ctrl 检测（INPUT lane 实现）。
//!
//! 钩子回调只做双击判定并 `PostMessageW` 投递 `WM_APP_HOTKEY`，不做任何可能阻塞的事。

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, LLKHF_UP, MSG,
    PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN,
    WM_SYSKEYUP,
};

use crate::messages::{HotkeySource, WM_APP_HOTKEY};
use crate::win::error::WinError;

const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_WIN: u32 = 0x0008;
const MOD_NOREPEAT: u32 = 0x4000;

const HOTKEY_ID: i32 = 1;

const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_LSHIFT: u32 = 0xA0;
const VK_RSHIFT: u32 = 0xA1;
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;

const DOUBLE_CTRL_VKS: [u32; 3] = [0x11, VK_LCONTROL, VK_RCONTROL];
const DOUBLE_ALT_VKS: [u32; 3] = [0x12, VK_LMENU, VK_RMENU];
const DOUBLE_SHIFT_VKS: [u32; 3] = [0x10, VK_LSHIFT, VK_RSHIFT];
const MODIFIER_VKS: [u32; 8] = [
    0x10, 0x12, VK_LWIN, VK_RWIN, VK_LSHIFT, VK_RSHIFT, VK_LMENU, VK_RMENU,
];

/// 双击唤出所用的修饰键。
///
/// 不支持 `win`：单独按放 Win 会打开开始菜单，低级键盘钩子无法在不破坏 Win 组合键的前提下吞掉。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DoubleModifier {
    /// 双击 Ctrl（默认）。
    #[default]
    Ctrl,
    /// 双击 Alt。注意单独点按 Alt 会让许多应用进入菜单栏模式。
    Alt,
    /// 双击 Shift。
    Shift,
}

impl DoubleModifier {
    /// 从配置字符串解析；`alt`/`shift` 精确匹配，其余（含 `win` 与空白）回落 `ctrl`。
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "alt" => Self::Alt,
            "shift" => Self::Shift,
            _ => Self::Ctrl,
        }
    }

    /// 配置中保存的名称。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Alt => "alt",
            Self::Shift => "shift",
        }
    }

    /// 该修饰键的通用与左右键虚拟键码。
    #[must_use]
    pub fn vks(self) -> [u32; 3] {
        match self {
            Self::Ctrl => DOUBLE_CTRL_VKS,
            Self::Alt => DOUBLE_ALT_VKS,
            Self::Shift => DOUBLE_SHIFT_VKS,
        }
    }
}

fn modifier_bit(name: &str) -> Option<u32> {
    match name {
        "alt" => Some(MOD_ALT),
        "ctrl" => Some(MOD_CONTROL),
        "shift" => Some(MOD_SHIFT),
        "win" => Some(MOD_WIN),
        _ => None,
    }
}

fn key_vk(name: &str) -> Option<u32> {
    let vk = match name {
        "backspace" => 0x08,
        "tab" => 0x09,
        "enter" => 0x0D,
        "shift" => 0x10,
        "ctrl" => 0x11,
        "alt" => 0x12,
        "space" => 0x20,
        "esc" | "escape" => 0x1B,
        "home" => 0x24,
        "end" => 0x23,
        "pgup" => 0x21,
        "pgdn" => 0x22,
        "del" => 0x2E,
        "insert" => 0x2D,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "win" => 0x5B,
        // 标点 / OEM 键名称。
        "semicolon" => 0xBA,
        "equals" => 0xBB,
        "comma" => 0xBC,
        "minus" => 0xBD,
        "period" => 0xBE,
        "slash" => 0xBF,
        "backtick" => 0xC0,
        "lbracket" => 0xDB,
        "backslash" => 0xDC,
        "rbracket" => 0xDD,
        "quote" => 0xDE,
        // 小键盘。
        "numadd" => 0x6B,
        "numsub" => 0x6D,
        "nummul" => 0x6A,
        "numdiv" => 0x6F,
        "numdot" => 0x6E,
        "numenter" => 0x0D,
        _ => {
            if let Some(rest) = name.strip_prefix('f')
                && let Ok(n) = rest.parse::<u32>()
                && (1..=24).contains(&n)
            {
                0x6F + n
            } else if let Some(rest) = name.strip_prefix("num")
                && rest.len() == 1
                && let Some(digit) = rest.bytes().next().filter(u8::is_ascii_digit)
            {
                0x60 + u32::from(digit - b'0')
            } else {
                return None;
            }
        }
    };
    Some(vk)
}

/// 单个标点字符映射到 `VK_OEM_*` 虚拟键码。
fn punctuation_vk(ch: char) -> Option<u32> {
    let vk = match ch {
        ';' => 0xBA,
        '=' => 0xBB,
        ',' => 0xBC,
        '-' => 0xBD,
        '.' => 0xBE,
        '/' => 0xBF,
        '`' => 0xC0,
        '[' => 0xDB,
        '\\' => 0xDC,
        ']' => 0xDD,
        '\'' => 0xDE,
        _ => return None,
    };
    Some(vk)
}

/// 解析热键规格：`"ctrl+g"`、`"alt+space"` 转为 `(modifiers, vk)`。
///
/// 修饰键位使用 Win32 `MOD_*`，按键使用 `VK_*`；非法或保留键返回中文错误。
pub fn parse_hotkey(spec: &str) -> Result<(u32, u32), String> {
    let parts: Vec<String> = spec
        .split('+')
        .map(|part| part.trim().to_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("热键规格为空".to_string());
    }
    let mut mods = MOD_NOREPEAT;
    let mut key_part: Option<&str> = None;
    for part in &parts {
        if let Some(bit) = modifier_bit(part) {
            mods |= bit;
        } else {
            if key_part.is_some() {
                return Err(format!("热键包含多个按键：{spec}"));
            }
            key_part = Some(part);
        }
    }
    let key = key_part.ok_or_else(|| format!("热键缺少非修饰键：{spec}"))?;
    if key == "space" {
        return Err("空格已保留给快速预览，不能用作热键".to_string());
    }
    let vk = if let Some(vk) = key_vk(key) {
        vk
    } else {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) if ch.is_ascii_alphanumeric() => ch.to_ascii_uppercase() as u32,
            (Some(ch), None) if let Some(vk) = punctuation_vk(ch) => vk,
            _ => return Err(format!("不支持的热键按键：{key}")),
        }
    };
    Ok((mods, vk))
}

/// 双击修饰键状态机（只看低级键盘钩子的输入流）。默认目标为 Ctrl。
#[derive(Debug)]
pub struct DoubleCtrlDetector {
    window_ms: u32,
    target_vks: [u32; 3],
    held: HashSet<u32>,
    held_modifiers: HashSet<u32>,
    dirty: bool,
    last_tap_at: Option<u64>,
}

impl Default for DoubleCtrlDetector {
    fn default() -> Self {
        Self::new(0)
    }
}

impl DoubleCtrlDetector {
    /// `window_ms` 为一次 Ctrl 抬起之后允许下一次按下再抬起的毫秒窗口。
    pub fn new(window_ms: u32) -> Self {
        Self::for_modifier(window_ms, DoubleModifier::Ctrl)
    }

    /// 以指定修饰键为目标构造检测器。
    pub fn for_modifier(window_ms: u32, modifier: DoubleModifier) -> Self {
        Self {
            window_ms,
            target_vks: modifier.vks(),
            held: HashSet::new(),
            held_modifiers: HashSet::new(),
            dirty: false,
            last_tap_at: None,
        }
    }

    /// 清空未完成的半次按键。
    pub fn reset(&mut self) {
        self.held.clear();
        self.held_modifiers.clear();
        self.dirty = false;
        self.last_tap_at = None;
    }

    /// 喂入一次按键事件，返回该事件是否构成双击目标修饰键（只在第二次抬起时返回一次 `true`）。
    pub fn feed(&mut self, vk: u32, is_down: bool, now_ms: u64) -> bool {
        if self.target_vks.contains(&vk) {
            if is_down {
                if self.held.contains(&vk) {
                    // 系统重复 KEYDOWN，不是新的按下。
                    return false;
                }
                if self.held.is_empty() {
                    // 全新的第一次按下。
                    self.dirty = false;
                } else {
                    // 一个目标修饰键还按住时又按下另一个同键：视为不干净。
                    self.dirty = true;
                }
                self.held.insert(vk);
                return false;
            }
            // KEYUP
            if !self.held.remove(&vk) {
                return false;
            }
            if !self.held.is_empty() {
                return false;
            }
            if self.dirty {
                self.dirty = false;
                self.last_tap_at = None;
                return false;
            }
            if !self.held_modifiers.is_empty() {
                // Shift/Alt/Win 还按住：这次抬起不参与双击。
                self.last_tap_at = None;
                return false;
            }
            if let Some(last) = self.last_tap_at
                && now_ms.saturating_sub(last) <= u64::from(self.window_ms)
            {
                self.last_tap_at = None;
                return true;
            }
            self.last_tap_at = Some(now_ms);
            return false;
        }
        // 非目标按键：修饰键更新按住状态；其他键取消待命并让半次按键变脏。
        if MODIFIER_VKS.contains(&vk) {
            if is_down {
                self.held_modifiers.insert(vk);
            } else {
                self.held_modifiers.remove(&vk);
            }
        }
        self.last_tap_at = None;
        if !self.held.is_empty() {
            self.dirty = true;
        }
        false
    }
}

/// 热键线程选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyOptions {
    pub hotkey: Option<(u32, u32)>,
    pub double_ctrl: bool,
    pub double_ctrl_ms: u32,
    pub double_modifier: DoubleModifier,
}

impl Default for HotkeyOptions {
    fn default() -> Self {
        Self {
            hotkey: None,
            double_ctrl: false,
            double_ctrl_ms: 350,
            double_modifier: DoubleModifier::Ctrl,
        }
    }
}

/// 热键线程启动/注册错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    Timeout,
    RegistrationFailed(String),
    Stopped,
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "热键线程启动超时"),
            Self::RegistrationFailed(message) => write!(f, "热键注册失败：{message}"),
            Self::Stopped => write!(f, "热键线程已停止"),
        }
    }
}

impl std::error::Error for HotkeyError {}

struct HookState {
    detector: DoubleCtrlDetector,
    notify_hwnd: isize,
    started: Instant,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

fn clear_hook_state() {
    HOOK_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

fn post_hotkey(notify_hwnd: isize, source: HotkeySource) {
    let _ = crate::win::msg::post_message(notify_hwnd, WM_APP_HOTKEY, source.as_u32() as usize, 0);
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    crate::win::msg::catch_panic((), || {
        let msg = wparam.0;
        let is_key_event = msg == WM_KEYDOWN as usize
            || msg == WM_SYSKEYDOWN as usize
            || msg == WM_KEYUP as usize
            || msg == WM_SYSKEYUP as usize;
        if code >= 0 && is_key_event && lparam.0 != 0 {
            // SAFETY: WH_KEYBOARD_LL 钩子的 lParam 指向系统提供的 KBDLLHOOKSTRUCT，
            // 在本次回调期间有效且只读。
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let is_down = (msg == WM_KEYDOWN as usize || msg == WM_SYSKEYDOWN as usize)
                && (kb.flags.0 & LLKHF_UP.0) == 0;
            HOOK_STATE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut()
                    && let Some(state) = guard.as_mut()
                {
                    let now_ms = state
                        .started
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64;
                    if state.detector.feed(kb.vkCode, is_down, now_ms) {
                        post_hotkey(state.notify_hwnd, HotkeySource::DoubleCtrl);
                    }
                }
            });
        }
    });
    // SAFETY: 简单转发钩子链；即使上面的判定发生 panic 也必须继续调用下一个钩子。
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn cleanup_hook(hook: &mut Option<HHOOK>, registered: bool) {
    if let Some(hook) = hook.take() {
        // SAFETY: hook 由本线程 SetWindowsHookExW 成功返回，且只释放一次。
        if let Err(err) = unsafe { UnhookWindowsHookEx(hook) } {
            crate::logging::warn(&format!("卸载键盘钩子失败：{}", WinError::from_core(&err)));
        }
    }
    if registered {
        // SAFETY: 对应本线程 RegisterHotKey(None, HOTKEY_ID, ...) 的成功注册。
        if let Err(err) = unsafe { UnregisterHotKey(None, HOTKEY_ID) } {
            crate::logging::warn(&format!("注销热键失败：{}", WinError::from_core(&err)));
        }
    }
}

struct ReadyGuard {
    tx: Option<Sender<Result<(), HotkeyError>>>,
}

impl ReadyGuard {
    fn send(mut self, result: Result<(), HotkeyError>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(result);
        }
    }
}

impl Drop for ReadyGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Err(HotkeyError::Stopped));
        }
    }
}

/// 热键线程的停止协调状态：主线程置停止标记（并在 tid 已发布时投递 `WM_QUIT`），
/// 工作线程在创建队列、安装钩子、注册热键、进入消息循环前后都检查标记并退出。
#[doc(hidden)]
pub struct StopSignal {
    stop_requested: AtomicBool,
    tid: AtomicU32,
    exited: (Mutex<bool>, Condvar),
}

impl StopSignal {
    fn with_exited(exited: bool) -> Self {
        Self {
            stop_requested: AtomicBool::new(false),
            tid: AtomicU32::new(0),
            exited: (Mutex::new(exited), Condvar::new()),
        }
    }

    /// 新建（线程尚未退出）的停止信号。
    pub fn new() -> Self {
        Self::with_exited(false)
    }

    /// 由工作线程在创建消息队列后发布线程 id，供 `PostThreadMessageW(WM_QUIT)` 使用。
    pub fn publish_tid(&self, tid: u32) {
        self.tid.store(tid, Ordering::SeqCst);
    }

    /// 置停止标记；返回应投递 `WM_QUIT` 的线程 id（尚未发布时为 0）。
    pub fn request_stop(&self) -> u32 {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.tid.load(Ordering::SeqCst)
    }

    /// 工作线程是否已被要求退出。
    pub fn should_exit(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// 标记工作线程已退出并唤醒等待者（由退出守卫调用）。
    pub fn mark_exited(&self) {
        let (lock, condvar) = &self.exited;
        let mut exited = lock.lock().unwrap_or_else(|err| err.into_inner());
        *exited = true;
        condvar.notify_all();
    }

    /// 工作线程是否已退出。
    pub fn is_exited(&self) -> bool {
        let (lock, _) = &self.exited;
        *lock.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// 等待工作线程退出最多 `timeout`。
    pub fn wait_exited(&self, timeout: Duration) -> bool {
        let (lock, condvar) = &self.exited;
        let guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = condvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|err| err.into_inner());
        *guard
    }
}

impl Default for StopSignal {
    fn default() -> Self {
        Self::new()
    }
}

struct ExitGuard {
    signal: Arc<StopSignal>,
}

impl Drop for ExitGuard {
    fn drop(&mut self) {
        self.signal.mark_exited();
    }
}

fn worker_main(
    options: HotkeyOptions,
    notify_hwnd: isize,
    ready_tx: Sender<Result<(), HotkeyError>>,
    signal: Arc<StopSignal>,
    gate: Option<Receiver<()>>,
) {
    let exit_guard = ExitGuard {
        signal: Arc::clone(&signal),
    };
    let ready = ReadyGuard { tx: Some(ready_tx) };

    // 测试接缝：等待放行信号（或发送端被丢弃）后再开始创建消息队列。
    if let Some(gate) = gate {
        let _ = gate.recv();
    }
    if signal.should_exit() {
        return;
    }

    // SAFETY: GetCurrentThreadId 无参数且对任意线程安全。
    let current_tid = unsafe { GetCurrentThreadId() };
    // 先强制创建本线程的消息队列，再发布 tid，保证主线程 PostThreadMessageW 不会因队列未建立而失败。
    let mut peek_msg = MSG::default();
    // SAFETY: peek_msg 是有效可写 MSG，PM_NOREMOVE 不取走消息。
    let _ = unsafe { PeekMessageW(&mut peek_msg, None, 0, 0, PM_NOREMOVE) };
    signal.publish_tid(current_tid);
    // 发布 tid 之前已收到停止请求：直接退出，不安装钩子也不注册热键。
    if signal.should_exit() {
        return;
    }

    if options.double_ctrl {
        HOOK_STATE.with(|cell| {
            *cell.borrow_mut() = Some(HookState {
                detector: DoubleCtrlDetector::for_modifier(
                    options.double_ctrl_ms,
                    options.double_modifier,
                ),
                notify_hwnd,
                started: Instant::now(),
            });
        });
    }

    let mut hook = None;
    if options.double_ctrl {
        // SAFETY: 回调是符合 HOOKPROC 签名的 extern "system" 函数；低级键盘钩子全局有效，
        // WH_KEYBOARD_LL 的 hMod 可为 NULL。
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0) } {
            Ok(installed) => hook = Some(installed),
            Err(err) => {
                clear_hook_state();
                ready.send(Err(HotkeyError::RegistrationFailed(format!(
                    "无法安装双击 Ctrl 键盘钩子：{}",
                    WinError::from_core(&err)
                ))));
                drop(exit_guard);
                return;
            }
        }
    }
    if signal.should_exit() {
        cleanup_hook(&mut hook, false);
        clear_hook_state();
        return;
    }

    let mut registered = false;
    if let Some((mods, vk)) = options.hotkey {
        if vk == 0 {
            cleanup_hook(&mut hook, registered);
            clear_hook_state();
            ready.send(Err(HotkeyError::RegistrationFailed(format!(
                "无法注册热键：按键码为 0 非法（mods=0x{mods:X}）"
            ))));
            drop(exit_guard);
            return;
        }
        // SAFETY: 在当前线程注册全局热键 id=1，成功后会向本线程队列投递 WM_HOTKEY。
        match unsafe { RegisterHotKey(None, HOTKEY_ID, HOT_KEY_MODIFIERS(mods), vk) } {
            Ok(()) => registered = true,
            Err(err) => {
                cleanup_hook(&mut hook, registered);
                clear_hook_state();
                ready.send(Err(HotkeyError::RegistrationFailed(format!(
                    "无法注册热键（组合可能已被占用，mods=0x{mods:X}，vk=0x{vk:X}）：{}",
                    WinError::from_core(&err)
                ))));
                drop(exit_guard);
                return;
            }
        }
    }
    if signal.should_exit() {
        cleanup_hook(&mut hook, registered);
        clear_hook_state();
        return;
    }

    ready.send(Ok(()));

    let mut msg = MSG::default();
    loop {
        if signal.should_exit() {
            break;
        }
        // SAFETY: msg 是有效可写 MSG；GetMessageW 返回值 0 为 WM_QUIT，-1 为错误。
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 <= 0 {
            if result.0 < 0 {
                let err = WinError::last();
                crate::logging::error(&format!("热键线程消息循环失败：{err}"));
            }
            break;
        }
        if msg.message == WM_HOTKEY && msg.wParam.0 == HOTKEY_ID as usize {
            post_hotkey(notify_hwnd, HotkeySource::Hotkey);
        }
        // SAFETY: msg 由 GetMessageW 填充，在本轮内有效。
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    cleanup_hook(&mut hook, registered);
    clear_hook_state();
    drop(exit_guard);
}

struct ReadyWait {
    rx: mpsc::Receiver<Result<(), HotkeyError>>,
    cached: Option<Result<(), HotkeyError>>,
}

/// 热键线程句柄。
pub struct HotkeyThread {
    ready: Mutex<ReadyWait>,
    signal: Arc<StopSignal>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for HotkeyThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HotkeyThread")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

impl Default for HotkeyThread {
    fn default() -> Self {
        let (_tx, rx) = mpsc::channel();
        Self {
            ready: Mutex::new(ReadyWait {
                rx,
                cached: Some(Err(HotkeyError::Stopped)),
            }),
            signal: Arc::new(StopSignal::with_exited(true)),
            thread: None,
        }
    }
}

impl HotkeyThread {
    /// 启动热键线程；就绪或失败经 `wait_ready` 获取。
    pub fn start(options: HotkeyOptions, notify_hwnd: isize) -> Self {
        Self::spawn_inner(options, notify_hwnd, None)
    }

    /// 测试接缝：启动热键线程，并在创建消息队列前等待 `gate` 收到信号（或发送端被丢弃）。
    #[doc(hidden)]
    pub fn start_with_gate(
        options: HotkeyOptions,
        notify_hwnd: isize,
        gate: mpsc::Receiver<()>,
    ) -> Self {
        Self::spawn_inner(options, notify_hwnd, Some(gate))
    }

    fn spawn_inner(
        options: HotkeyOptions,
        notify_hwnd: isize,
        gate: Option<mpsc::Receiver<()>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let signal = Arc::new(StopSignal::new());

        let worker_tx = tx.clone();
        let worker_signal = Arc::clone(&signal);
        let spawned = thread::Builder::new()
            .name("oml-hotkey".to_string())
            .spawn(move || worker_main(options, notify_hwnd, worker_tx, worker_signal, gate));

        match spawned {
            Ok(handle) => {
                drop(tx);
                Self {
                    ready: Mutex::new(ReadyWait { rx, cached: None }),
                    signal,
                    thread: Some(handle),
                }
            }
            Err(err) => {
                let _ = tx.send(Err(HotkeyError::RegistrationFailed(format!(
                    "无法创建热键线程：{err}"
                ))));
                signal.mark_exited();
                Self {
                    ready: Mutex::new(ReadyWait { rx, cached: None }),
                    signal,
                    thread: None,
                }
            }
        }
    }

    /// 等待线程完成初始化/热键注册；重复调用返回同一结果。
    pub fn wait_ready(&self, timeout: Duration) -> Result<(), HotkeyError> {
        let mut wait = self.ready.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(cached) = &wait.cached {
            return cached.clone();
        }
        match wait.rx.recv_timeout(timeout) {
            Ok(result) => {
                wait.cached = Some(result.clone());
                result
            }
            Err(RecvTimeoutError::Timeout) => Err(HotkeyError::Timeout),
            Err(RecvTimeoutError::Disconnected) => {
                let result = Err(HotkeyError::Stopped);
                wait.cached = Some(result.clone());
                result
            }
        }
    }

    /// 请求线程退出并等待最多 `timeout`；`true` 表示线程已退出并完成 join。
    ///
    /// 无论 tid 是否已发布都会先置停止标记：工作线程在创建队列、安装钩子、注册热键与
    /// 进入消息循环前都会检查该标记，已发布 tid 时再补投 `WM_QUIT` 唤醒消息循环。
    /// 超时只记一条 `logging::error` 并保留线程句柄返回 `false`；线程已被要求退出，
    /// 后续 `stop_timeout` 或 `Drop` 会继续 join，不会留下仍持有钩子的游离线程。
    pub fn stop_timeout(&mut self, timeout: Duration) -> bool {
        let Some(thread) = self.thread.take() else {
            return true;
        };
        let tid = self.signal.request_stop();
        if tid != 0 && !self.signal.is_exited() {
            // SAFETY: tid 由工作线程在创建消息队列后发布，线程仍存活时 PostThreadMessageW 有效；
            // 线程已退出时调用失败，忽略。
            if let Err(err) = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }
                && !self.signal.is_exited()
            {
                crate::logging::warn(&format!(
                    "向热键线程投递 WM_QUIT 失败：{}",
                    WinError::from_core(&err)
                ));
            }
        }
        if self.signal.wait_exited(timeout) {
            if thread.join().is_err() {
                crate::logging::error("热键线程退出时发生 panic");
            }
            true
        } else {
            crate::logging::error("停止热键线程超时，线程未在时限内退出");
            self.thread = Some(thread);
            false
        }
    }

    /// 停止线程（3 秒超时）。
    pub fn stop(&mut self) {
        let _ = self.stop_timeout(Duration::from_secs(3));
    }
}

impl Drop for HotkeyThread {
    fn drop(&mut self) {
        if self.stop_timeout(Duration::from_secs(3)) {
            return;
        }
        // 停止标记与 WM_QUIT 已发出，工作线程不会再安装/保留钩子或停留在消息循环；
        // 阻塞 join 防止留下仍持有键盘钩子的游离线程。
        if let Some(thread) = self.thread.take() {
            crate::logging::error("热键线程停止超时，Drop 阻塞等待其退出");
            if thread.join().is_err() {
                crate::logging::error("热键线程退出时发生 panic");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_alt_tap_triggers_without_other_keys() {
        let mut detector = DoubleCtrlDetector::for_modifier(350, DoubleModifier::Alt);
        assert!(!detector.feed(VK_LMENU, true, 0));
        assert!(!detector.feed(VK_LMENU, false, 30));
        assert!(!detector.feed(VK_LMENU, true, 100));
        assert!(
            detector.feed(VK_LMENU, false, 130),
            "两次干净的 Alt 点按应触发"
        );
    }

    #[test]
    fn double_alt_tap_is_cancelled_by_digit_pressed_while_alt_held() {
        // Alt+数字直选：Alt 按住期间按下数字属于"中间出现其他键"，双击检测应作废。
        let mut detector = DoubleCtrlDetector::for_modifier(350, DoubleModifier::Alt);
        assert!(!detector.feed(VK_LMENU, true, 0));
        assert!(!detector.feed(0x31, true, 10));
        assert!(!detector.feed(0x31, false, 20));
        assert!(!detector.feed(VK_LMENU, false, 30));
        assert!(!detector.feed(VK_LMENU, true, 100));
        assert!(
            !detector.feed(VK_LMENU, false, 130),
            "Alt 按下→数字按下→Alt 松开后，紧接着的 Alt 点按不应触发双击"
        );
    }

    #[test]
    fn double_alt_tap_is_cancelled_by_numpad_key_pressed_while_alt_held() {
        // Alt+小键盘数字（Alt 码输入）同样属于"中间出现其他键"，双击检测应作废。
        let mut detector = DoubleCtrlDetector::for_modifier(350, DoubleModifier::Alt);
        assert!(!detector.feed(VK_LMENU, true, 0));
        assert!(!detector.feed(0x60, true, 10)); // VK_NUMPAD0
        assert!(!detector.feed(0x60, false, 20));
        assert!(!detector.feed(VK_LMENU, false, 30));
        assert!(!detector.feed(VK_LMENU, true, 100));
        assert!(
            !detector.feed(VK_LMENU, false, 130),
            "Alt 按下→小键盘数字按下→Alt 松开后，紧接着的 Alt 点按不应触发双击"
        );
    }
}
