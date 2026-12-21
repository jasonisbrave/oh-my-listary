//! 单实例互斥、命名管道监听与命令行指令转发（SYS lane 实现）。

use std::ffi::c_void;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::PCWSTR;

use crate::config::InstanceIdentity;
use crate::win::error::WinError;
use crate::win::handle::OwnedHandle;
use crate::win::msg::wide;

/// 同名互斥量已存在时等待所有权的时限：用于区分瞬时探针/已退出实例与存活实例。
const EXISTING_MUTEX_WAIT_MS: u32 = 250;
/// 探测旧句柄是否已关闭时的轮询间隔。
const EXISTING_MUTEX_PROBE_INTERVAL: Duration = Duration::from_millis(10);

/// 创建或打开命名互斥量，并在任何其他可能改写 last error 的调用之前读取
/// `ERROR_ALREADY_EXISTS`。
fn create_named_mutex(name: &[u16]) -> Result<(OwnedHandle, bool), WinError> {
    // SAFETY: `name` 是以 NUL 结尾的 UTF-16 缓冲区，在调用期间保持存活；
    // 不请求初始所有权，随后用等待决定是否取得所有权。
    let raw = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }?;
    // 必须紧跟在 CreateMutexW 之后读取 last error：同名互斥量已存在时调用成功但设置
    // ERROR_ALREADY_EXISTS（Python 版只占名字、从不持有所有权，只能靠这个区分）。
    let already_exists = WinError::last().is_win32(ERROR_ALREADY_EXISTS.0);
    let handle = OwnedHandle::new(raw.0 as isize)?;
    Ok((handle, already_exists))
}

/// 等待互斥量所有权；返回原始等待结果。
fn wait_for_mutex(handle: &OwnedHandle, timeout_ms: u32) -> windows::Win32::Foundation::WAIT_EVENT {
    // SAFETY: `handle` 是有效的互斥量句柄且在等待期间保持存活，不无限阻塞。
    unsafe { WaitForSingleObject(HANDLE(handle.raw() as *mut c_void), timeout_ms) }
}

/// 释放本线程持有的所有权；句柄本身由 `OwnedHandle` 的 Drop 关闭。
fn release_ownership(handle: &OwnedHandle) {
    if handle.is_valid() {
        // SAFETY: 句柄有效且调用方持有其所有权（成功等待所得）。
        let _ = unsafe { ReleaseMutex(HANDLE(handle.raw() as *mut c_void)) };
    }
}

/// 单实例锁：持有一个已获得所有权的命名互斥量，Drop 时释放并关闭句柄。
#[derive(Debug)]
pub struct InstanceLock {
    handle: OwnedHandle,
}

impl InstanceLock {
    /// 按实例身份获取单实例锁；已有实例持有同一互斥量时返回 `ERROR_ALREADY_EXISTS`。
    pub fn acquire(identity: &InstanceIdentity) -> Result<InstanceLock, WinError> {
        let name = wide(&identity.mutex_name);
        let (handle, already_exists) = create_named_mutex(&name)?;
        // 已存在时不立即判定失败：对方可能是短暂打开同名互斥量的 CLI 探针或刚退出的旧实例，
        // 也可能是不持有所有权的 Python 版或仍运行中的 Rust 版；短超时等待能区分两者。
        let timeout_ms = if already_exists {
            EXISTING_MUTEX_WAIT_MS
        } else {
            0
        };
        let wait = wait_for_mutex(&handle, timeout_ms);
        if wait == WAIT_TIMEOUT {
            // 超时说明有人正持有所有权（运行中的 Rust 版）。
            return Err(WinError::from_win32(ERROR_ALREADY_EXISTS.0));
        }
        if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
            return Err(WinError::last());
        }
        if !already_exists || wait == WAIT_ABANDONED {
            // 新创建、刚被放弃的旧实例：正常取得所有权。
            return Ok(Self { handle });
        }

        // 互斥量已存在且无主（WAIT_OBJECT_0）：Python 版会长期打开句柄但从不持有所有权，
        // 而瞬时探针/刚退出的旧实例很快会关闭句柄。Windows 中无主的互斥量处于有信号状态，
        // 上面的等待会立即成功，因此这里释放所有权并关闭自己的句柄，在剩余时限内反复探测
        // 名字是否仍被其他句柄占用：持续占用则判为存活实例，否则重新创建并取得所有权。
        release_ownership(&handle);
        drop(handle);
        let deadline = Instant::now() + Duration::from_millis(EXISTING_MUTEX_WAIT_MS as u64);
        loop {
            let (candidate, candidate_exists) = create_named_mutex(&name)?;
            if !candidate_exists {
                let candidate_wait = wait_for_mutex(&candidate, 0);
                if candidate_wait == WAIT_OBJECT_0 || candidate_wait == WAIT_ABANDONED {
                    return Ok(Self { handle: candidate });
                }
                return if candidate_wait == WAIT_TIMEOUT {
                    Err(WinError::from_win32(ERROR_ALREADY_EXISTS.0))
                } else {
                    Err(WinError::last())
                };
            }
            drop(candidate);
            if Instant::now() >= deadline {
                return Err(WinError::from_win32(ERROR_ALREADY_EXISTS.0));
            }
            thread::sleep(EXISTING_MUTEX_PROBE_INTERVAL);
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // 本实例只会在成功取得所有权后构造；释放所有权后由 `OwnedHandle` 的 Drop 关闭句柄。
        release_ownership(&self.handle);
    }
}
