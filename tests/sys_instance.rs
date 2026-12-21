//! 单实例互斥锁的平台测试（SYS lane）。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oml::config::InstanceIdentity;
use oml::single_instance::InstanceLock;
use oml::win::handle::OwnedHandle;
use oml::win::msg::wide;
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::PCWSTR;

static NEXT_NAME: AtomicU32 = AtomicU32::new(0);

fn unique_identity(tag: &str) -> InstanceIdentity {
    let seq = NEXT_NAME.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    InstanceIdentity {
        mutex_name: format!(
            "Local\\oml-rust-test-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ),
        window_class: format!("omlRustTestClass{tag}{seq}"),
        window_title: "oml rust test".to_string(),
    }
}

#[test]
fn same_identity_fails_on_another_thread_with_183() {
    let identity = unique_identity("same");
    let lock = InstanceLock::acquire(&identity).expect("首次获取单实例锁应成功");

    let other = identity.clone();
    let (tx, rx) = mpsc::channel();
    let joiner = std::thread::spawn(move || {
        let result = InstanceLock::acquire(&other);
        let code = result.err().map(|err| {
            assert!(err.is_win32(183), "错误应为 ERROR_ALREADY_EXISTS: {err}");
            err.win32_code()
        });
        tx.send(code).expect("发送线程结果失败");
    });

    let code = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("等待其他线程获取结果超时");
    joiner.join().expect("获取线程不应 panic");
    assert_eq!(code, Some(Some(183)));
    drop(lock);
}

#[test]
fn different_identities_both_succeed() {
    let first = unique_identity("first");
    let second = unique_identity("second");
    assert_ne!(first.mutex_name, second.mutex_name);

    let _lock_first = InstanceLock::acquire(&first).expect("第一个身份应获取成功");
    let _lock_second = InstanceLock::acquire(&second).expect("第二个身份应获取成功");
}

/// 模拟 Python 版：只创建并占住同名互斥量、从不调用 `WaitForSingleObject` 持有所有权。
#[test]
fn existing_unowned_mutex_is_treated_as_running_instance() {
    let identity = unique_identity("unowned");
    let name = wide(&identity.mutex_name);
    // SAFETY: `name` 是以 NUL 结尾的 UTF-16 缓冲区且在调用期间存活；不请求初始所有权。
    let raw = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .expect("测试创建同名互斥量应成功");
    let _holder = OwnedHandle::new(raw.0 as isize).expect("接管测试互斥量句柄应成功");

    let err =
        InstanceLock::acquire(&identity).expect_err("同名互斥量已存在但无人持有时应判定已有实例");
    assert!(err.is_win32(183), "错误应为 ERROR_ALREADY_EXISTS: {err}");
}

#[test]
fn mutex_held_by_another_thread_fails_with_183() {
    let identity = unique_identity("held-other");
    let holder_identity = identity.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let lock = InstanceLock::acquire(&holder_identity).expect("持有线程应取得单实例锁");
        ready_tx.send(()).expect("发送已持有信号失败");
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
        drop(lock);
    });

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("等待持有线程就绪超时");
    let err = InstanceLock::acquire(&identity).expect_err("互斥量被其他线程持有时应判定已有实例");
    assert!(err.is_win32(183), "错误应为 ERROR_ALREADY_EXISTS: {err}");

    release_tx.send(()).expect("通知持有线程释放失败");
    holder.join().expect("持有线程不应 panic");
}

#[test]
fn unused_identity_acquires_successfully() {
    let identity = unique_identity("unused");
    let lock = InstanceLock::acquire(&identity).expect("名字未被占用时应获取成功");
    drop(lock);
    // 释放后同一名字可再次获取。
    let _again = InstanceLock::acquire(&identity).expect("释放后同一名字应可再次获取");
}
