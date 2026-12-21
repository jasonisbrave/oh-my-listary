//! 控制台版 CLI 入口（cli lane 实现）。

/// CLI 入口：读 std::env::args()。子命令、输出文案、退出码与 Python 版 `oml/main.py` 一致（run/start/quit/restart/status/list/jump/locate/install/uninstall；无参数 = run）。
pub fn main() -> i32 {
    todo!("Pass 2 未实现：cli::main")
}

/// 可测试入口，等价于 Python 的 `main(argv)`（args 不含程序名）。
pub fn run(_args: &[String]) -> i32 {
    todo!("Pass 2 未实现：cli::run")
}

/// `--help` 文本（中文）。
pub fn usage() -> String {
    todo!("Pass 2 未实现：cli::usage")
}
