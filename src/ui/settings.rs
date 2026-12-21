//! Win32 设置对话框（settings-ui lane 实现）。

use std::sync::Arc;

use crate::config::Config;

#[allow(clippy::type_complexity)]
pub struct SettingsHooks {
    /// 用户点「保存」：参数是校验通过后的新配置；Ok 时对话框自行关闭，Err(中文原因) 显示在窗口里并保持打开。
    pub save: Arc<dyn Fn(&Config) -> Result<(), String> + Send + Sync>,
    pub rebuild_index: Arc<dyn Fn() + Send + Sync>,
    /// 自建索引状态一行文字（打开时取一次；保存/重建后各再取一次）。
    pub index_status: Arc<dyn Fn() -> String + Send + Sync>,
}

pub struct SettingsDialog;

impl SettingsDialog {
    /// 创建并显示非模态设置窗口（顶层窗口，owner = owner_hwnd）。同一时刻只应存在一个（由调用方保证）。
    pub fn open(
        owner_hwnd: isize,
        config: &Config,
        hooks: SettingsHooks,
    ) -> Result<SettingsDialog, String> {
        let _ = (owner_hwnd, config, hooks);
        Err("Pass 2 未实现：SettingsDialog::open".to_string())
    }

    pub fn hwnd(&self) -> isize {
        todo!("Pass 2 未实现：SettingsDialog::hwnd")
    }

    pub fn is_open(&self) -> bool {
        todo!("Pass 2 未实现：SettingsDialog::is_open")
    }

    pub fn focus(&self) {
        todo!("Pass 2 未实现：SettingsDialog::focus")
    }

    pub fn close(&self) {
        todo!("Pass 2 未实现：SettingsDialog::close")
    }
}

impl Drop for SettingsDialog {
    fn drop(&mut self) {
        self.close();
    }
}
