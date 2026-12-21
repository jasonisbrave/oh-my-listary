# 第三方组件许可说明

本发布包（`oml-<版本>-win-x64.zip`）包含 `omlw.exe`（常驻实例）、`oml.exe`（命令行）及本说明。

本说明覆盖两类内容：

1. **静态链接进 exe 的 Rust 依赖**：构建时由 Cargo 从 crates.io 拉取并编译进产物，表 1、表 2 分别列出参与 `cargo build --release` 的运行时依赖与构建期依赖。
2. **随包编译进来的 SQLite**：见「SQLite」一节。

本项目自身以 MIT 许可发布，完整许可条文见同包的 [`LICENSE`](LICENSE)（Copyright (c) 2026 jasonisbrave）。

> 表格依据仓库 `Cargo.lock` 与各 crate 自带的 `Cargo.toml` 元数据生成；新增或升级依赖时应同步更新本文件（`tests/third_party_notices.rs` 会检查 `Cargo.lock` 中每个包是否在本文件中出现）。

## 表 1：运行时依赖

按 `cargo tree -e normal` 的结果手工维护，按包名排序。

| crate | 版本 | 许可证 | 上游地址 |
| --- | --- | --- | --- |
| bitflags | 2.13.2 | MIT OR Apache-2.0 | https://github.com/bitflags/bitflags |
| fallible-iterator | 0.3.0 | MIT/Apache-2.0 | https://github.com/sfackler/rust-fallible-iterator |
| fallible-streaming-iterator | 0.1.9 | MIT/Apache-2.0 | https://github.com/sfackler/fallible-streaming-iterator |
| foldhash | 0.2.0 | Zlib | https://github.com/orlp/foldhash |
| hashbrown | 0.17.2 | MIT OR Apache-2.0 | https://github.com/rust-lang/hashbrown |
| hashlink | 0.12.3 | MIT OR Apache-2.0 | https://github.com/djc/hashlink |
| itoa | 1.0.19 | MIT OR Apache-2.0 | https://github.com/dtolnay/itoa |
| libsqlite3-sys | 0.41.0 | MIT | https://github.com/rusqlite/rusqlite |
| memchr | 2.8.4 | Unlicense OR MIT | https://github.com/BurntSushi/memchr |
| proc-macro2 | 1.0.107 | MIT OR Apache-2.0 | https://github.com/dtolnay/proc-macro2 |
| quote | 1.0.47 | MIT OR Apache-2.0 | https://github.com/dtolnay/quote |
| rusqlite | 0.44.0 | MIT | https://github.com/rusqlite/rusqlite |
| serde_core | 1.0.230 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| serde_json | 1.0.157 | MIT OR Apache-2.0 | https://github.com/serde-rs/json |
| smallvec | 1.16.7 | MIT OR Apache-2.0 | https://github.com/smallvec/smallvec |
| syn | 2.0.119 | MIT OR Apache-2.0 | https://github.com/dtolnay/syn |
| unicode-ident | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 | https://github.com/dtolnay/unicode-ident |
| windows | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-collections | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-core | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-future | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-implement | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-interface | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-link | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-numerics | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-reference | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-result | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-strings | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-threading | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| windows-time | 0.101.0 | MIT OR Apache-2.0 | https://github.com/microsoft/windows-rs |
| zmij | 1.0.23 | MIT | https://github.com/dtolnay/zmij |

## 表 2：构建期依赖

表 2 中的 crate 只在构建时运行（构建脚本、过程宏、编译期工具），不进入最终产物，仅为完整起见一并列出。

| crate | 版本 | 许可证 | 上游地址 |
| --- | --- | --- | --- |
| cc | 1.15.0 | MIT OR Apache-2.0 | https://github.com/rust-lang/cc-rs |
| find-msvc-tools | 0.1.18 | MIT OR Apache-2.0 | https://github.com/rust-lang/cc-rs |
| pkg-config | 0.3.34 | MIT OR Apache-2.0 | https://github.com/rust-lang/pkg-config-rs |
| rsqlite-vfs | 0.2.0 | MIT | https://github.com/Spxg/sqlite-wasm-rs |
| serde | 1.0.230 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| serde_derive | 1.0.230 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| shlex | 2.0.1 | MIT OR Apache-2.0 | https://github.com/comex/rust-shlex |
| sqlite-wasm-rs | 0.7.1 | MIT | https://github.com/Spxg/sqlite-wasm-rs |
| syn | 3.0.10 | MIT OR Apache-2.0 | https://github.com/dtolnay/syn |
| thiserror | 2.0.21 | MIT OR Apache-2.0 | https://github.com/dtolnay/thiserror |
| thiserror-impl | 2.0.21 | MIT OR Apache-2.0 | https://github.com/dtolnay/thiserror |
| vcpkg | 0.2.15 | MIT/Apache-2.0 | https://github.com/mcgoo/vcpkg-rs |

## SQLite

`rusqlite` 启用 `bundled` 特性，经 `libsqlite3-sys` 把 SQLite 的 C 源码（`sqlite3.c`）在构建时一并编译，静态链接进 `omlw.exe` 与 `oml.exe`。因此本发布包中的可执行文件内嵌了一份 SQLite 实现，运行时不需要系统安装的 `sqlite3.dll`。

SQLite 处于 **public domain**（公有领域），无强制署名要求；此处列出仅为说明来源与许可证：

- 官方版权与许可说明：https://www.sqlite.org/copyright.html
