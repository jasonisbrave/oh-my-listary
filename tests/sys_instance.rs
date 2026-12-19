//! 单实例互斥锁的平台测试（SYS lane）。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use oml::config::InstanceIdentity;
use oml::single_instance::InstanceLock;

static NEXT_NAME: AtomicU32 = AtomicU32::new(0);

fn unique_identity(tag: &str) -> InstanceIdentity {
    let seq = NEXT_NAME.fetch_add(1, Ordering::Relaxed);
    InstanceIdentity {
        mutex_name: format!("Local\\oml-rust-test-{tag}-{}-{seq}", std::process::id()),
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
