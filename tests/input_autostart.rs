//! 开机自启测试：只在 `HKCU\Software\oh-my-listary-test-<pid>` 临时键下读写删，
//! 绝不触碰真实 Run 键。

use std::sync::Mutex;

use oml::autostart::{
    command_line, delete_registry_key, delete_registry_value, read_registry_value,
    write_registry_value,
};

static REG_LOCK: Mutex<()> = Mutex::new(());
const TEST_VALUE: &str = "OhMyListaryTestValue";

struct RegGuard {
    key: String,
    values: Vec<String>,
}

impl Drop for RegGuard {
    fn drop(&mut self) {
        for value in &self.values {
            let _ = delete_registry_value(&self.key, value);
        }
        let _ = delete_registry_key(&self.key);
    }
}

fn test_key() -> String {
    format!(r"Software\oh-my-listary-test-{}", std::process::id())
}

#[test]
fn py_roundtrip_on_test_key() {
    let _lock = REG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = test_key();
    let _guard = RegGuard {
        key: key.clone(),
        values: vec![TEST_VALUE.to_string()],
    };

    // 清理可能残留的临时键/值（仅限本进程测试键）。
    let _ = delete_registry_value(&key, TEST_VALUE);
    let _ = delete_registry_key(&key);

    assert_eq!(read_registry_value(&key, TEST_VALUE), Ok(None));

    let command = r#""C:\fake\pythonw.exe" "D:\proj\omlw.pyw""#;
    assert_eq!(write_registry_value(&key, TEST_VALUE, command), Ok(()));
    assert_eq!(
        read_registry_value(&key, TEST_VALUE),
        Ok(Some(command.to_string()))
    );

    assert_eq!(write_registry_value(&key, TEST_VALUE, command), Ok(()));
    assert_eq!(
        read_registry_value(&key, TEST_VALUE),
        Ok(Some(command.to_string()))
    );

    assert_eq!(delete_registry_value(&key, TEST_VALUE), Ok(true));
    assert_eq!(read_registry_value(&key, TEST_VALUE), Ok(None));
    assert_eq!(delete_registry_value(&key, TEST_VALUE), Ok(false));

    // 清理临时键本身也应成功（键内已无值、无子键）。
    assert_eq!(delete_registry_key(&key), Ok(true));
}

#[test]
fn py_default_command_points_to_launcher() {
    let _lock = REG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let command = command_line();
    assert!(
        command.starts_with('"') && command.ends_with('"'),
        "命令必须整体加双引号: {command}"
    );
    assert_eq!(
        command.matches('"').count(),
        2,
        "命令应恰好有两个双引号: {command}"
    );
    let inner = &command[1..command.len() - 1];
    let current_name = std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    assert!(
        inner.ends_with("omlw.exe") || (!current_name.is_empty() && inner.ends_with(&current_name)),
        "命令应指向 omlw.exe 或当前 exe: {command}"
    );
}
