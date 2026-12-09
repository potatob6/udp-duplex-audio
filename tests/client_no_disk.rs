//! 静态回归检查：client 代码路径不包含文件系统 API。
//!
//! 这不是“证明”运行时绝不写盘（Windows 加载 DLL、系统服务等不属于本程序），
//! 但可以防止以后有人不小心在 client 里加入保存/缓存/读配置的代码。

const CLIENT_SOURCES: &[(&str, &str)] = &[
    ("src/bin/client.rs", include_str!("../src/bin/client.rs")),
    ("src/lib.rs", include_str!("../src/lib.rs")),
    ("src/audio.rs", include_str!("../src/audio.rs")),
    ("src/device.rs", include_str!("../src/device.rs")),
    ("src/jitter.rs", include_str!("../src/jitter.rs")),
    ("src/net.rs", include_str!("../src/net.rs")),
    ("src/protocol.rs", include_str!("../src/protocol.rs")),
];

const FORBIDDEN: &[&str] = &[
    "std::fs",
    "File::",
    "OpenOptions",
    "fs::read",
    "fs::write",
    "create_dir",
    "tempfile",
    "NamedTempFile",
];

#[test]
fn client_does_not_touch_the_filesystem() {
    for (name, source) in CLIENT_SOURCES {
        for needle in FORBIDDEN {
            assert!(
                !source.contains(needle),
                "{name} 包含文件系统调用 {needle:?}；client 不允许写盘/读配置"
            );
        }
    }
}
