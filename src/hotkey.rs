//! 全局热键注册、低级键盘钩子与双击 Ctrl 检测（INPUT lane 实现）。
//!
//! 钩子回调只做双击判定并 `PostMessageW` 投递 `WM_APP_HOTKEY`，不做任何可能阻塞的事。

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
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
const MODIFIER_VKS: [u32; 8] = [
    0x10, 0x12, VK_LWIN, VK_RWIN, VK_LSHIFT, VK_RSHIFT, VK_LMENU, VK_RMENU,
];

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
        _ => {
            if let Some(rest) = name.strip_prefix('f')
                && let Ok(n) = rest.parse::<u32>()
                && (1..=12).contains(&n)
            {
                0x6F + n
            } else {
                return None;
            }
        }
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
            _ => return Err(format!("不支持的热键按键：{key}")),
        }
    };
    Ok((mods, vk))
}

/// 双击 Ctrl 状态机（只看低级键盘钩子的输入流）。
#[derive(Debug, Default)]
pub struct DoubleCtrlDetector {
    window_ms: u32,
    held: HashSet<u32>,
    held_modifiers: HashSet<u32>,
    dirty: bool,
    last_tap_at: Option<u64>,
}

impl DoubleCtrlDetector {
    /// `window_ms` 为一次 Ctrl 抬起之后允许下一次按下再抬起的毫秒窗口。
    pub fn new(window_ms: u32) -> Self {
        Self {
            window_ms,
            ..Self::default()
        }
    }

    /// 清空未完成的半次按键。
    pub fn reset(&mut self) {
        self.held.clear();
        self.held_modifiers.clear();
        self.dirty = false;
        self.last_tap_at = None;
    }

    /// 喂入一次按键事件，返回该事件是否构成双击 Ctrl（只在第二次抬起时返回一次 `true`）。
    pub fn feed(&mut self, vk: u32, is_down: bool, now_ms: u64) -> bool {
        if DOUBLE_CTRL_VKS.contains(&vk) {
            if is_down {
                if self.held.contains(&vk) {
                    // 系统重复 KEYDOWN，不是新的按下。
                    return false;
                }
                if self.held.is_empty() {
                    // 全新的第一次按下。
                    self.dirty = false;
                } else {
                    // 一个 Ctrl 还按住时又按下另一个 Ctrl：视为不干净。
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
        // 非 Ctrl 按键：修饰键更新按住状态；其他键取消待命并让半次 Ctrl 变脏。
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
}

impl Default for HotkeyOptions {
    fn default() -> Self {
        Self {
            hotkey: None,
            double_ctrl: false,
            double_ctrl_ms: 350,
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

struct ExitGuard {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for ExitGuard {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.inner;
        let mut exited = lock.lock().unwrap_or_else(|err| err.into_inner());
        *exited = true;
        condvar.notify_all();
    }
}

fn worker_main(
    options: HotkeyOptions,
    notify_hwnd: isize,
    ready_tx: Sender<Result<(), HotkeyError>>,
    tid: Arc<AtomicU32>,
    exited: Arc<(Mutex<bool>, Condvar)>,
) {
    let exit_guard = ExitGuard {
        inner: Arc::clone(&exited),
    };
    let ready = ReadyGuard { tx: Some(ready_tx) };

    // SAFETY: GetCurrentThreadId 无参数且对任意线程安全。
    let current_tid = unsafe { GetCurrentThreadId() };
    // 先强制创建本线程的消息队列，再发布 tid，保证主线程 PostThreadMessageW 不会因队列未建立而失败。
    let mut peek_msg = MSG::default();
    // SAFETY: peek_msg 是有效可写 MSG，PM_NOREMOVE 不取走消息。
    let _ = unsafe { PeekMessageW(&mut peek_msg, None, 0, 0, PM_NOREMOVE) };
    tid.store(current_tid, Ordering::SeqCst);

    if options.double_ctrl {
        HOOK_STATE.with(|cell| {
            *cell.borrow_mut() = Some(HookState {
                detector: DoubleCtrlDetector::new(options.double_ctrl_ms),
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

    ready.send(Ok(()));

    let mut msg = MSG::default();
    loop {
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
    tid: Arc<AtomicU32>,
    exited: Arc<(Mutex<bool>, Condvar)>,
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
            tid: Arc::new(AtomicU32::new(0)),
            exited: Arc::new((Mutex::new(true), Condvar::new())),
            thread: None,
        }
    }
}

impl HotkeyThread {
    /// 启动热键线程；就绪或失败经 `wait_ready` 获取。
    pub fn start(options: HotkeyOptions, notify_hwnd: isize) -> Self {
        let (tx, rx) = mpsc::channel();
        let tid = Arc::new(AtomicU32::new(0));
        let exited = Arc::new((Mutex::new(false), Condvar::new()));

        let worker_tx = tx.clone();
        let worker_tid = Arc::clone(&tid);
        let worker_exited = Arc::clone(&exited);
        let spawned = thread::Builder::new()
            .name("oml-hotkey".to_string())
            .spawn(move || worker_main(options, notify_hwnd, worker_tx, worker_tid, worker_exited));

        match spawned {
            Ok(handle) => {
                drop(tx);
                Self {
                    ready: Mutex::new(ReadyWait { rx, cached: None }),
                    tid,
                    exited,
                    thread: Some(handle),
                }
            }
            Err(err) => {
                let _ = tx.send(Err(HotkeyError::RegistrationFailed(format!(
                    "无法创建热键线程：{err}"
                ))));
                let (lock, _) = &*exited;
                *lock.lock().unwrap_or_else(|err| err.into_inner()) = true;
                Self {
                    ready: Mutex::new(ReadyWait { rx, cached: None }),
                    tid,
                    exited,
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

    fn is_exited(&self) -> bool {
        let (lock, _) = &*self.exited;
        *lock.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn wait_exited(&self, timeout: Duration) -> bool {
        let (lock, condvar) = &*self.exited;
        let guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = condvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|err| err.into_inner());
        *guard
    }

    /// 请求线程退出并等待最多 `timeout`；`true` 表示线程已退出并完成 join。
    ///
    /// 超时记一条 `logging::error` 并保留线程句柄，不 join、返回 `false`。
    pub fn stop_timeout(&mut self, timeout: Duration) -> bool {
        let Some(thread) = self.thread.take() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        let mut tid = self.tid.load(Ordering::SeqCst);
        while tid == 0 && !self.is_exited() {
            let now = Instant::now();
            if now >= deadline {
                crate::logging::error("停止热键线程超时：线程尚未就绪");
                self.thread = Some(thread);
                return false;
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(1)),
            );
            tid = self.tid.load(Ordering::SeqCst);
        }
        if tid != 0 && !self.is_exited() {
            // SAFETY: tid 由工作线程在创建消息队列后发布，close 仍存活时 PostThreadMessageW 有效。
            if let Err(err) = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) } {
                crate::logging::warn(&format!(
                    "向热键线程投递 WM_QUIT 失败：{}",
                    WinError::from_core(&err)
                ));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if self.wait_exited(remaining) {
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
        self.stop();
    }
}
