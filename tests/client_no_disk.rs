//! 静态回归检查：client 代码路径只允许读取 `config.cfg`，不允许任何写盘操作。
//!
//! 这不是“证明”运行时绝不写盘（Windows 加载 DLL、系统服务等不属于本程序），
//! 但可以防止以后有人不小心在 client 里加入保存、缓存或创建配置文件的代码。

const CLIENT_SOURCES: &[(&str, &str)] = &[
    ("src/bin/client.rs", include_str!("../src/bin/client.rs")),
    ("src/lib.rs", include_str!("../src/lib.rs")),
    ("src/audio.rs", include_str!("../src/audio.rs")),
    ("src/clipboard.rs", include_str!("../src/clipboard.rs")),
    ("src/config.rs", include_str!("../src/config.rs")),
    ("src/device.rs", include_str!("../src/device.rs")),
    ("src/hotkey.rs", include_str!("../src/hotkey.rs")),
    ("src/hotkey_net.rs", include_str!("../src/hotkey_net.rs")),
    ("src/jitter.rs", include_str!("../src/jitter.rs")),
    ("src/logging.rs", include_str!("../src/logging.rs")),
    ("src/net.rs", include_str!("../src/net.rs")),
    ("src/prompt.rs", include_str!("../src/prompt.rs")),
    ("src/protocol.rs", include_str!("../src/protocol.rs")),
    ("src/screenshot.rs", include_str!("../src/screenshot.rs")),
    ("src/tray.rs", include_str!("../src/tray.rs")),
];

/// 写文件/改文件/创建目录相关的 API；读文件（`read_to_string`、`File::open`）允许。
const FORBIDDEN: &[&str] = &[
    "std::fs::write",
    "fs::write",
    "File::create",
    "File::append",
    "OpenOptions",
    "fs::create_dir",
    "create_dir_all",
    "fs::remove_file",
    "fs::rename",
    "fs::copy",
    "set_len",
    "set_permissions",
    "tempfile",
    "NamedTempFile",
];

#[test]
fn client_only_reads_config_and_never_writes_files() {
    for (name, source) in CLIENT_SOURCES {
        for needle in FORBIDDEN {
            assert!(
                !source.contains(needle),
                "{name} 包含写盘相关调用 {needle:?}；client 只允许读取 config.cfg，不允许写入/创建文件"
            );
        }
    }
}
