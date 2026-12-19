//! 打开文件、定位文件与打开所在文件夹（FILES lane 实现）。

use crate::filesearch::FileHit;

/// 用系统默认程序打开文件/文件夹。
pub fn open_file(_hit: &FileHit) -> Result<(), String> {
    Err("未实现：launcher".to_string())
}

/// 在资源管理器中选中指定文件/文件夹。
pub fn locate_file(_hit: &FileHit) -> Result<(), String> {
    Err("未实现：launcher".to_string())
}
