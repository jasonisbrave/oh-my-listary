//! 热键线程停止测试：用确定性信号（gate 通道）控制工作线程进度，不依赖 sleep 碰运气。

use std::sync::mpsc;
use std::time::{Duration, Instant};

use oml::hotkey::{HotkeyError, HotkeyOptions, HotkeyThread};

#[test]
fn stop_joins_cleanly_with_default_options() {
    let mut thread = HotkeyThread::start(HotkeyOptions::default(), 0);
    assert_eq!(thread.wait_ready(Duration::from_secs(5)), Ok(()));
    assert!(thread.stop_timeout(Duration::from_secs(5)));
    // 已停止的线程再次停止立即返回 true。
    assert!(thread.stop_timeout(Duration::ZERO));
}

#[test]
fn stop_timeout_returns_false_while_thread_is_gated_then_joins_after_release() {
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let mut thread = HotkeyThread::start_with_gate(HotkeyOptions::default(), 0, gate_rx);

    // 工作线程阻塞在 gate 上：请求停止但未放行，线程不可能退出，超时确定返回 false。
    assert!(!thread.stop_timeout(Duration::ZERO));

    // 放行后线程看到停止标记直接退出；再次 stop 完成 join 返回 true。
    drop(gate_tx);
    assert!(thread.stop_timeout(Duration::from_secs(5)));
    // 从未就绪就退出：就绪结果为 Stopped。
    assert_eq!(thread.wait_ready(Duration::ZERO), Err(HotkeyError::Stopped));
}

#[test]
fn drop_after_timed_out_stop_joins_without_leaving_thread_behind() {
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let mut thread = HotkeyThread::start_with_gate(HotkeyOptions::default(), 0, gate_rx);
    assert!(!thread.stop_timeout(Duration::ZERO));

    drop(gate_tx);
    let started = Instant::now();
    drop(thread);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "放行后 Drop 应迅速 join 工作线程，实际耗时 {:?}",
        started.elapsed()
    );
}
