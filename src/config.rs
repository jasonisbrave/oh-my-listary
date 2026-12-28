//! 配置与最近状态读写（INPUT lane 实现）。
//!
//! 持久化规则见 `docs/rust-design.md` §5：先读磁盘上的最新 JSON，只替换已知叶子键、
//! 保留其余键；同目录临时文件 → write + flush + sync_all → 原子替换，失败删除临时文件。

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_LOCK_VIOLATION, GENERIC_READ, GENERIC_WRITE, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, OPEN_ALWAYS, UnlockFileEx,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::core::PCWSTR;

use crate::messages::CONTROL_TITLE;

/// 文件搜索内置扫描配置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltinConfig {
    pub roots: Vec<String>,
    pub exclude_names: Vec<String>,
    pub exclude_paths: Vec<String>,
}

/// 文件搜索配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSearchConfig {
    /// `"auto"`、`"everything"` 或 `"builtin"`。
    pub mode: String,
    /// 最多展示的搜索结果数。
    pub max_results: usize,
    pub builtin: BuiltinConfig,
}

impl Default for FileSearchConfig {
    fn default() -> Self {
        Self {
            mode: "auto".to_string(),
            max_results: 8,
            builtin: BuiltinConfig {
                roots: Vec::new(),
                exclude_names: vec![
                    "$recycle.bin".to_string(),
                    "system volume information".to_string(),
                    "node_modules".to_string(),
                    ".git".to_string(),
                    "__pycache__".to_string(),
                ],
                exclude_paths: vec!["%WINDIR%".to_string()],
            },
        }
    }
}

/// 用户配置，对应 `%APPDATA%\oh-my-listary\config.json`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub hotkey: String,
    /// 双击修饰键唤出的开关（名称历史原因，实际修饰键见 `double_modifier`）。
    pub double_ctrl: bool,
    pub double_ctrl_ms: u32,
    /// 双击唤出使用的修饰键：`ctrl`（默认）/`alt`/`shift`，不支持 `win`。
    pub double_modifier: String,
    pub max_results: usize,
    pub width: i32,
    pub font_size: i32,
    pub show_process: bool,
    pub topmost: bool,
    pub remember_recent: bool,
    pub theme: String,
    pub file_search: FileSearchConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "ctrl+g".to_string(),
            double_ctrl: true,
            double_ctrl_ms: 350,
            double_modifier: "ctrl".to_string(),
            max_results: 12,
            width: 720,
            font_size: 14,
            show_process: true,
            topmost: true,
            remember_recent: true,
            theme: "dark".to_string(),
            file_search: FileSearchConfig::default(),
        }
    }
}

fn parse_int_value(value: &Value) -> Option<i128> {
    match value {
        Value::Number(number) => {
            if let Some(n) = number.as_i64() {
                Some(i128::from(n))
            } else if let Some(n) = number.as_u64() {
                Some(i128::from(n))
            } else {
                let n = number.as_f64()?;
                if n.is_finite() && n.fract() == 0.0 {
                    let low = i64::MIN as f64;
                    let high = i64::MAX as f64;
                    if n >= high {
                        Some(i128::from(i64::MAX))
                    } else if n <= low {
                        Some(i128::from(i64::MIN))
                    } else {
                        Some(n as i64 as i128)
                    }
                } else {
                    None
                }
            }
        }
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(n) = trimmed.parse::<i128>() {
                return Some(n);
            }
            let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Some(if trimmed.starts_with('-') {
                    i64::MIN as i128
                } else {
                    i64::MAX as i128
                });
            }
            None
        }
        _ => None,
    }
}

fn normalize_int(value: &Value, default: i64, low: i64, high: i64) -> i64 {
    match parse_int_value(value) {
        Some(n) => n.clamp(i128::from(low), i128::from(high)) as i64,
        None => default,
    }
}

fn normalize_bool(value: &Value, default: bool) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => match number.as_i64() {
            Some(0) => false,
            Some(1) => true,
            _ => default,
        },
        Value::String(text) => match text.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn normalize_hotkey(value: &Value, default: &str) -> String {
    match value {
        // 字符串（含空白串）去首尾空白后原样保留；解析与注册在应用层按实际值处理。
        // 显式空白串表示不注册全局热键，非法值则在启动时记错误，不静默回落默认值。
        Value::String(text) => text.trim().to_string(),
        _ => {
            crate::logging::warn(&format!("配置项 hotkey 的类型非法，已回落默认值 {default}"));
            default.to_string()
        }
    }
}

fn normalize_double_modifier(value: &Value, default: &str) -> String {
    match value {
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "ctrl" => "ctrl".to_string(),
            "alt" => "alt".to_string(),
            "shift" => "shift".to_string(),
            "win" => {
                crate::logging::warn(
                    "配置项 double_modifier 不支持 win（单独按放 Win 会打开开始菜单），已回落 ctrl",
                );
                "ctrl".to_string()
            }
            other => {
                crate::logging::warn(&format!(
                    "配置项 double_modifier 取值非法（{other}），已回落默认值 {default}"
                ));
                default.to_string()
            }
        },
        _ => {
            crate::logging::warn(&format!(
                "配置项 double_modifier 的类型非法，已回落默认值 {default}"
            ));
            default.to_string()
        }
    }
}

fn clean_string_list(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    let mut cleaned = Vec::with_capacity(items.len());
    for item in items {
        let text = item.as_str()?.trim();
        if !text.is_empty() {
            cleaned.push(text.to_string());
        }
    }
    Some(cleaned)
}

fn normalize_builtin(value: Option<&Value>) -> BuiltinConfig {
    let mut result = FileSearchConfig::default().builtin;
    let Some(object) = value.and_then(Value::as_object) else {
        return result;
    };
    if let Some(cleaned) = object.get("roots").and_then(clean_string_list) {
        result.roots = cleaned;
    }
    if let Some(cleaned) = object.get("exclude_names").and_then(clean_string_list) {
        result.exclude_names = cleaned;
    }
    if let Some(cleaned) = object.get("exclude_paths").and_then(clean_string_list) {
        result.exclude_paths = cleaned;
    }
    result
}

fn normalize_file_search(value: Option<&Value>) -> FileSearchConfig {
    let mut result = FileSearchConfig::default();
    let Some(object) = value.and_then(Value::as_object) else {
        return result;
    };
    if let Some(Value::String(mode)) = object.get("mode")
        && matches!(mode.as_str(), "auto" | "everything" | "builtin")
    {
        result.mode = mode.clone();
    }
    if let Some(number) = object.get("max_results").and_then(Value::as_i64)
        && (3..=30).contains(&number)
    {
        result.max_results = number as usize;
    }
    result.builtin = normalize_builtin(object.get("builtin"));
    result
}

impl Config {
    /// 从数据目录读取配置；文件不存在或非法 JSON 时使用默认值（非法 JSON 记日志）。
    pub fn load() -> Self {
        let path = config_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                crate::logging::warn(&format!("读取配置失败，已使用默认配置：{err}"));
                return Self::default();
            }
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => Self::from_json_value(&value),
            Err(err) => {
                crate::logging::warn(&format!("配置文件 JSON 非法，已使用默认配置：{err}"));
                Self::default()
            }
        }
    }

    /// 原子写入数据目录；保留磁盘上 existing JSON 中的未知键（含 file_search 内未知键）。
    pub fn save(&self) -> io::Result<()> {
        let target = config_path();
        let mut root = read_json_object(&target);
        let known = self.to_json_value();
        if let Some(known_object) = known.as_object() {
            for (key, value) in known_object {
                if key == "file_search" {
                    merge_file_search(&mut root, value);
                } else {
                    root.insert(key.clone(), value.clone());
                }
            }
        }
        atomic_write_json(&target, &Value::Object(root))
    }

    /// 从 JSON 值规范化配置；未知键忽略，非法类型/范围回落默认值。
    ///
    /// `hotkey` 字符串去首尾空白后原样保留（空白串表示不注册全局热键，非法规格不静默回落）。
    pub fn from_json_value(value: &Value) -> Self {
        let defaults = Self::default();
        let Some(object) = value.as_object() else {
            return defaults;
        };
        let mut config = defaults.clone();

        if let Some(value) = object.get("hotkey") {
            config.hotkey = normalize_hotkey(value, &defaults.hotkey);
        }
        if let Some(value) = object.get("double_ctrl") {
            config.double_ctrl = normalize_bool(value, defaults.double_ctrl);
        }
        if let Some(value) = object.get("double_ctrl_ms") {
            config.double_ctrl_ms =
                normalize_int(value, i64::from(defaults.double_ctrl_ms), 100, 1000) as u32;
        }
        if let Some(value) = object.get("double_modifier") {
            config.double_modifier = normalize_double_modifier(value, &defaults.double_modifier);
        }
        if let Some(value) = object.get("max_results") {
            config.max_results = normalize_int(value, defaults.max_results as i64, 3, 50) as usize;
        }
        if let Some(value) = object.get("width") {
            config.width = normalize_int(value, i64::from(defaults.width), 400, 1600) as i32;
        }
        if let Some(value) = object.get("font_size") {
            config.font_size = normalize_int(value, i64::from(defaults.font_size), 8, 32) as i32;
        }
        if let Some(value) = object.get("show_process") {
            config.show_process = normalize_bool(value, defaults.show_process);
        }
        if let Some(value) = object.get("topmost") {
            config.topmost = normalize_bool(value, defaults.topmost);
        }
        if let Some(value) = object.get("remember_recent") {
            config.remember_recent = normalize_bool(value, defaults.remember_recent);
        }
        if let Some(Value::String(theme)) = object.get("theme") {
            config.theme = theme.clone();
        }
        if let Some(value) = object.get("file_search") {
            config.file_search = normalize_file_search(Some(value));
        }
        config
    }

    /// 序列化为 JSON 值（不含未知键）。
    pub fn to_json_value(&self) -> Value {
        json!({
            "hotkey": self.hotkey,
            "double_ctrl": self.double_ctrl,
            "double_ctrl_ms": self.double_ctrl_ms,
            "double_modifier": self.double_modifier,
            "max_results": self.max_results,
            "width": self.width,
            "font_size": self.font_size,
            "show_process": self.show_process,
            "topmost": self.topmost,
            "remember_recent": self.remember_recent,
            "theme": self.theme,
            "file_search": {
                "mode": self.file_search.mode,
                "max_results": self.file_search.max_results,
                "builtin": {
                    "roots": self.file_search.builtin.roots,
                    "exclude_names": self.file_search.builtin.exclude_names,
                    "exclude_paths": self.file_search.builtin.exclude_paths,
                }
            }
        })
    }
}

fn merge_file_search(root: &mut Map<String, Value>, new_value: &Value) {
    let Some(new_object) = new_value.as_object() else {
        return;
    };
    if !matches!(root.get("file_search"), Some(Value::Object(_))) {
        root.insert("file_search".to_string(), Value::Object(Map::new()));
    }
    let Some(target) = root.get_mut("file_search").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(mode) = new_object.get("mode") {
        target.insert("mode".to_string(), mode.clone());
    }
    if let Some(max_results) = new_object.get("max_results") {
        target.insert("max_results".to_string(), max_results.clone());
    }
    let Some(new_builtin) = new_object.get("builtin").and_then(Value::as_object) else {
        return;
    };
    if !matches!(target.get("builtin"), Some(Value::Object(_))) {
        target.insert("builtin".to_string(), Value::Object(Map::new()));
    }
    let Some(builtin_target) = target.get_mut("builtin").and_then(Value::as_object_mut) else {
        return;
    };
    for key in ["roots", "exclude_names", "exclude_paths"] {
        if let Some(value) = new_builtin.get(key) {
            builtin_target.insert(key.to_string(), value.clone());
        }
    }
}

fn read_json_object(path: &Path) -> Map<String, Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn atomic_write_json(target: &Path, value: &Value) -> io::Result<()> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let dir = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base_name = target.file_name().and_then(OsStr::to_str).unwrap_or("oml");

    let (temp_path, file) = loop {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{base_name}.{}-{counter}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    let data = match serde_json::to_vec_pretty(value) {
        Ok(data) => data,
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            return Err(io::Error::other(err));
        }
    };
    let write_result = (|| -> io::Result<()> {
        let mut file = file;
        file.write_all(&data)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, target)
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    Ok(())
}

fn oml_data_dir_override() -> Option<OsString> {
    std::env::var_os("OML_DATA_DIR").filter(|value| !value.is_empty())
}

fn expand_user(input: &str) -> String {
    if let Some(rest) = input.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/'))
    {
        let home = std::env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let drive = std::env::var_os("HOMEDRIVE")?;
                let path = std::env::var_os("HOMEPATH")?;
                let mut combined = drive;
                combined.push(path);
                (!combined.is_empty()).then_some(combined)
            });
        if let Some(home) = home {
            return format!("{}{rest}", home.to_string_lossy());
        }
    }
    input.to_string()
}

fn expand_percent_vars(input: &str) -> String {
    let mut output = String::new();
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            break;
        };
        let name = &after[..end];
        if !name.is_empty()
            && let Some(value) = std::env::var_os(name)
            && let Some(value) = value.to_str()
        {
            output.push_str(&rest[..start]);
            output.push_str(value);
            rest = &after[end + 1..];
            continue;
        }
        output.push_str(&rest[..start + 1]);
        rest = after;
    }
    output.push_str(rest);
    output
}

fn expand_data_dir(raw: &OsStr) -> PathBuf {
    match raw.to_str() {
        Some(text) => PathBuf::from(expand_percent_vars(&expand_user(text))),
        None => PathBuf::from(raw),
    }
}

/// 数据目录：`OML_DATA_DIR`（空串视为未设置），否则 `%APPDATA%\oh-my-listary`，再否则 `.`。
pub fn data_dir() -> PathBuf {
    if let Some(raw) = oml_data_dir_override() {
        return expand_data_dir(&raw);
    }
    if let Some(appdata) = std::env::var_os("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("oh-my-listary");
    }
    PathBuf::from(".")
}

/// 配置文件路径：`<data_dir>/config.json`。
pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

/// 状态文件路径：`<data_dir>/state.json`。
pub fn state_path() -> PathBuf {
    data_dir().join("state.json")
}

/// `state.json` 跨进程写锁文件名。
fn state_lock_path() -> PathBuf {
    data_dir().join("state.json.lock")
}

/// 跨进程写锁与进程内串行锁的总等待上限。
const STATE_WRITE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// 进程内串行化 `state.json` 的读—改—写，避免同进程多线程绕过文件锁竞争。
static RECENCY_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 持有 `state.json.lock` 的独占字节范围锁；`Drop` 时解锁并关闭句柄。
struct StateFileLock {
    handle: HANDLE,
    overlapped: OVERLAPPED,
}

impl Drop for StateFileLock {
    fn drop(&mut self) {
        // SAFETY: 句柄由本结构独占，`overlapped` 与加锁时使用同一块内存且仍然有效。
        unsafe {
            let _ = UnlockFileEx(self.handle, None, 1, 0, &mut self.overlapped);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 在 `deadline` 前反复尝试对锁文件加独占锁；超时返回 `Ok(None)`。
fn acquire_state_file_lock(path: &Path, deadline: Instant) -> io::Result<Option<StateFileLock>> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` 以 NUL 结尾且在本调用期间存活；打开/创建锁文件后由本函数或
    // `StateFileLock` 负责关闭。
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|err| io::Error::other(format!("打开 state.json.lock 失败：{err}")))?;
    let mut overlapped = OVERLAPPED::default();
    loop {
        // SAFETY: `handle` 有效，`overlapped` 在重试期间地址稳定且由系统写入。
        let locked = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                None,
                1,
                0,
                &mut overlapped,
            )
        };
        match locked {
            Ok(()) => {
                return Ok(Some(StateFileLock { handle, overlapped }));
            }
            Err(err) if err.code() == ERROR_LOCK_VIOLATION.to_hresult() => {
                if Instant::now() >= deadline {
                    // SAFETY: 加锁失败，句柄仍由本函数独占。
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(err) => {
                // SAFETY: 同上。
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(io::Error::other(format!(
                    "锁定 state.json.lock 失败：{err}"
                )));
            }
        }
    }
}

/// 锁超时错误：明确区别于写盘失败，调用方可据此重试或提示。
fn state_lock_timeout_error(detail: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("获取最近使用状态写入锁超时（{detail}）"),
    )
}

/// 获取 `state.json` 的进程内串行锁与跨进程文件锁后执行写操作。
///
/// 总等待超过 2 秒时返回 `ErrorKind::TimedOut`，不会把未执行的写入当成成功。
fn with_state_write_lock<T>(write: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + STATE_WRITE_LOCK_TIMEOUT;
    let _guard = loop {
        match RECENCY_WRITE_LOCK.try_lock() {
            Ok(guard) => break guard,
            Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(state_lock_timeout_error("进程内"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    };
    let Some(file_lock) = acquire_state_file_lock(&state_lock_path(), deadline)? else {
        return Err(state_lock_timeout_error("跨进程 state.json.lock"));
    };
    let result = write();
    drop(file_lock);
    result
}

/// 实例身份（互斥量名、窗口类名、窗口标题）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceIdentity {
    pub mutex_name: String,
    pub window_class: String,
    pub window_title: String,
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 14695981039346656037;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(1099511628211);
    }
    hash
}

fn normalize_path_for_hash(path: &Path) -> String {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        normalized.push(component.as_os_str());
    }
    normalized.to_string_lossy().to_lowercase()
}

/// 当前实例的身份：未设 `OML_DATA_DIR` 时沿用已发布的 Python 名称；
/// 设置了则对绝对化后的数据目录做 FNV-1a 64 并追加 `-<16 位小写十六进制>`。
pub fn instance_identity() -> InstanceIdentity {
    let Some(raw) = oml_data_dir_override() else {
        return InstanceIdentity {
            mutex_name: "Local\\oh-my-listary".to_string(),
            window_class: "omlTrayWindow".to_string(),
            window_title: CONTROL_TITLE.to_string(),
        };
    };
    let dir = expand_data_dir(&raw);
    let absolute = std::path::absolute(&dir).unwrap_or(dir);
    let normalized = normalize_path_for_hash(&absolute);
    let suffix = format!("-{:016x}", fnv1a64(normalized.as_bytes()));
    InstanceIdentity {
        mutex_name: format!("Local\\oh-my-listary{suffix}"),
        window_class: format!("omlTrayWindow{suffix}"),
        window_title: format!("{CONTROL_TITLE}{suffix}"),
    }
}

/// `state.json` 中 `recency` 对象的条目上限。
pub const MAX_RECENCY_ENTRIES: usize = 256;

/// 单个应用的使用记录：累计次数与最近一次作为前台应用的时间（Unix 毫秒）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecencyEntry {
    pub count: u32,
    pub last: u64,
}

/// 使用频次状态，对应 `state.json`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppState {
    /// 小写 exe 文件名到使用记录的映射。
    pub recency: HashMap<String, RecencyEntry>,
}

/// 当前 Unix 时间（毫秒）；系统时钟异常时返回 0。
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn parse_recency_count(value: &Value) -> Option<u32> {
    match value {
        Value::Bool(_) => None,
        Value::Number(number) => {
            if let Some(n) = number.as_i64() {
                u32::try_from(n).ok()
            } else if let Some(n) = number.as_u64() {
                u32::try_from(n).ok()
            } else {
                let n = number.as_f64()?;
                if n.is_finite() && n.trunc() >= 0.0 && n.trunc() <= f64::from(u32::MAX) {
                    Some(n.trunc() as u32)
                } else {
                    None
                }
            }
        }
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|n| u32::try_from(n).ok()),
        _ => None,
    }
}

fn parse_recency_last(value: &Value) -> Option<u64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(number) => {
            if let Some(n) = number.as_i64() {
                u64::try_from(n).ok()
            } else if let Some(n) = number.as_u64() {
                Some(n)
            } else {
                let n = number.as_f64()?;
                if n.is_finite() && n.trunc() >= 0.0 && n.trunc() <= u64::MAX as f64 {
                    Some(n.trunc() as u64)
                } else {
                    None
                }
            }
        }
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_recency_entry(value: &Value) -> Option<RecencyEntry> {
    if let Some(object) = value.as_object() {
        if !object.contains_key("count") && !object.contains_key("last") {
            return None;
        }
        let count = match object.get("count") {
            Some(raw) => parse_recency_count(raw)?,
            None => 0,
        };
        let last = object.get("last").and_then(parse_recency_last).unwrap_or(0);
        Some(RecencyEntry { count, last })
    } else {
        parse_recency_count(value).map(|count| RecencyEntry { count, last: 0 })
    }
}

/// 把记录键归一化为小写 exe 文件名：丢弃 `|` 之后的旧标题部分与任何路径前缀。
pub fn normalize_recency_key(key: &str) -> Option<String> {
    let before_title = key.split('|').next().unwrap_or(key).trim();
    let file_name = before_title
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(before_title)
        .trim();
    if file_name.is_empty() {
        None
    } else {
        Some(file_name.to_lowercase())
    }
}

/// 超过上限时淘汰 `(last, count)` 最小的条目（并列时淘汰字典序更小的键）。
pub(crate) fn cap_recency_entries(entries: &mut HashMap<String, RecencyEntry>) {
    if entries.len() <= MAX_RECENCY_ENTRIES {
        return;
    }
    let mut keys: Vec<String> = entries.keys().cloned().collect();
    keys.sort_by(|a, b| {
        let ea = entries[a];
        let eb = entries[b];
        (ea.last, ea.count, a.as_str()).cmp(&(eb.last, eb.count, b.as_str()))
    });
    let excess = entries.len() - MAX_RECENCY_ENTRIES;
    for key in keys.into_iter().take(excess) {
        entries.remove(&key);
    }
}

fn parse_recency_map(value: Option<&Value>) -> HashMap<String, RecencyEntry> {
    let mut entries: HashMap<String, RecencyEntry> = HashMap::new();
    let Some(object) = value.and_then(Value::as_object) else {
        return entries;
    };
    for (key, value) in object {
        let Some(entry) = parse_recency_entry(value) else {
            continue;
        };
        let Some(normalized) = normalize_recency_key(key) else {
            continue;
        };
        let merged = entries.entry(normalized).or_default();
        merged.count = merged.count.saturating_add(entry.count);
        merged.last = merged.last.max(entry.last);
    }
    cap_recency_entries(&mut entries);
    entries
}

fn recency_to_json(entries: &HashMap<String, RecencyEntry>) -> Value {
    let mut keys: Vec<&String> = entries.keys().collect();
    keys.sort();
    let mut object = Map::new();
    for key in keys {
        let entry = entries[key];
        object.insert(
            key.clone(),
            json!({
                "count": entry.count,
                "last": entry.last,
            }),
        );
    }
    Value::Object(object)
}

/// 读取状态文件；文件不存在、非法 JSON 或结构不对时返回空状态。
///
/// 兼容旧的 `"key": count` 写法与 `exe|title` 键：按 exe 聚合次数，标题在下次写回时消失。
pub fn load_state() -> AppState {
    let path = state_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return AppState::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return AppState::default();
    };
    let Some(root) = value.as_object() else {
        return AppState::default();
    };
    AppState {
        recency: parse_recency_map(root.get("recency")),
    }
}

/// 记录一次应用使用（按小写 exe 文件名）并原子写回 `state.json`，保留根对象中的未知键。
///
/// 读—改—写全程持有跨进程锁 `state.json.lock`；2 秒内拿不到锁时返回
/// `ErrorKind::TimedOut`，由调用方决定重试或提示。
/// `remember_recent` 为 `false` 时不写回，也不删除已有数据。
pub fn record_app_use(exe: &str) -> io::Result<()> {
    if !Config::load().remember_recent {
        return Ok(());
    }
    let Some(exe) = normalize_recency_key(exe) else {
        return Ok(());
    };
    with_state_write_lock(|| {
        let target = state_path();
        let mut root = read_json_object(&target);
        let mut entries = parse_recency_map(root.get("recency"));
        let entry = entries.entry(exe).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.last = now_unix_ms();
        cap_recency_entries(&mut entries);
        root.insert("recency".to_string(), recency_to_json(&entries));
        atomic_write_json(&target, &Value::Object(root))
    })?;
    Ok(())
}

fn normalize_recency_entries(
    entries: &HashMap<String, RecencyEntry>,
) -> HashMap<String, RecencyEntry> {
    let mut normalized: HashMap<String, RecencyEntry> = HashMap::new();
    for (key, entry) in entries {
        let Some(key) = normalize_recency_key(key) else {
            continue;
        };
        let merged = normalized.entry(key).or_default();
        merged.count = merged.count.saturating_add(entry.count);
        merged.last = merged.last.max(entry.last);
    }
    normalized
}

/// 把本写者自上次成功写回以来尚未落盘的增量原子写入 `state.json`，保留根对象中的未知键。
///
/// `pending` 中每个 `count` 是待叠加到磁盘的增量，而不是累计快照：写回前在跨进程锁内
/// 重新读取磁盘上的 `state.json`，对每个键执行 `disk.count + pending.count`（新键从 0 开始），
/// `last` 取较大值。因此 CLI 等其它进程期间写入的同键计数会累加而不会被覆盖或少算；
/// 调用方只有在本函数返回 `Ok` 后才能丢弃对应增量。
///
/// 2 秒内拿不到 `state.json.lock` 时返回 `ErrorKind::TimedOut`；
/// `remember_recent` 为 `false` 时不写回，也不删除已有数据。
pub fn save_recency(pending: &HashMap<String, RecencyEntry>) -> io::Result<()> {
    if !Config::load().remember_recent {
        return Ok(());
    }
    let incoming = normalize_recency_entries(pending);
    with_state_write_lock(|| {
        let target = state_path();
        let mut root = read_json_object(&target);
        let mut merged = parse_recency_map(root.get("recency"));
        for (key, entry) in incoming {
            let disk = merged.entry(key).or_default();
            disk.count = disk.count.saturating_add(entry.count);
            disk.last = disk.last.max(entry.last);
        }
        cap_recency_entries(&mut merged);
        root.insert("recency".to_string(), recency_to_json(&merged));
        atomic_write_json(&target, &Value::Object(root))
    })?;
    Ok(())
}
