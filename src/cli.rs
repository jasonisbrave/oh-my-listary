//! 控制台入口 `oml`（INPUT lane 实现）。

/// 执行 CLI 命令并返回退出码。
///
/// `argv` 为程序名之后的参数；主程序负责把返回值传给 `std::process::exit`。
pub fn main(_argv: Vec<String>) -> i32 {
    eprintln!("未实现：cli");
    1
}
