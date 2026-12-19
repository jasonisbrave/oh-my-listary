//! 单实例互斥、命名管道监听与命令行指令转发（SYS lane 实现）。

use std::ffi::c_void;

use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::PCWSTR;

use crate::config::InstanceIdentity;
use crate::win::error::WinError;
use crate::win::handle::OwnedHandle;
use crate::win::msg::wide;

/// 单实例锁：持有一个已获得所有权的命名互斥量，Drop 时释放并关闭句柄。
#[derive(Debug)]
pub struct InstanceLock {
    handle: OwnedHandle,
}

impl InstanceLock {
    /// 按实例身份获取单实例锁；已有实例持有同一互斥量时返回 `ERROR_ALREADY_EXISTS`。
    pub fn acquire(identity: &InstanceIdentity) -> Result<InstanceLock, WinError> {
        let name = wide(&identity.mutex_name);
        // SAFETY: `name` 是本函数栈上以 NUL 结尾的 UTF-16 缓冲区，在调用期间保持存活；
        // 不请求初始所有权，随后用零超时等待决定是否取得所有权。
        let raw = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }?;
        let handle = OwnedHandle::new(raw.0 as isize)?;
        // SAFETY: `handle` 是刚创建的互斥量句柄且在等待期间保持存活；
        // 零超时只尝试立即取得所有权，不阻塞调用线程。
        let wait = unsafe { WaitForSingleObject(HANDLE(handle.raw() as *mut c_void), 0) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self { handle })
        } else if wait == WAIT_TIMEOUT {
            Err(WinError::from_win32(ERROR_ALREADY_EXISTS.0))
        } else {
            Err(WinError::last())
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if self.handle.is_valid() {
            // SAFETY: 句柄仍有效，且本实例只会在成功取得所有权后构造；
            // 释放所有权后由 `OwnedHandle` 的 Drop 关闭句柄。
            let _ = unsafe { ReleaseMutex(HANDLE(self.handle.raw() as *mut c_void)) };
        }
    }
}
