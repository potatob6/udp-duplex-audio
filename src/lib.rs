//! 双向 UDP 音频传输：server 把系统声音发给 client，client 把麦克风发给
//! server 的虚拟麦克风。两端都只传未压缩 PCM（48 kHz / 立体声 / 16-bit）。
//!
//! 模块划分：
//! - [`protocol`]：UDP 报文（握手/音频）编解码；
//! - [`jitter`]：接收端抖动缓冲（乱序、丢包、重复包处理）；
//! - [`audio`]：PCM 格式、采样率转换、采集/播放环形缓冲；
//! - [`device`]：WASAPI 设备枚举、采集/播放线程（Windows）；
//! - [`net`]：UDP socket 与地址解析辅助。

pub mod audio;
pub mod clipboard;
pub mod config;
pub mod device;
pub mod hotkey;
pub mod hotkey_net;
pub mod jitter;
pub mod logging;
pub mod net;
pub mod prompt;
pub mod protocol;
pub mod screenshot;
pub mod tray;

pub use protocol::{CHANNELS, FRAMES_PER_PACKET, SAMPLE_RATE};

use std::sync::OnceLock;
use std::time::Instant;

/// Windows 默认的定时器精度约 15.6 ms，会让发送节奏变成“睡 15 ms 再连发”。
/// 提高到 2 ms 已足够 10 ms 一批的发送节奏，同时把系统定时器中断次数减半；
/// 进程退出时系统会回收该设置。
#[cfg(windows)]
pub fn begin_high_resolution_timer() {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
    }
    // 失败也没关系，只是节奏会粗一些；不因为计时器精度拒绝启动。
    unsafe {
        let _ = timeBeginPeriod(2);
    }
}

#[cfg(not(windows))]
pub fn begin_high_resolution_timer() {}


/// 从进程启动开始计算的秒数，用于给日志加时间戳。
pub fn elapsed_stamp() -> String {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    format!("{:>8.3}s", elapsed.as_secs_f64())
}

/// 普通日志（未启用内存日志时走 stdout）。
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        $crate::logging::emit(
            false,
            format!("[{}] {}", $crate::elapsed_stamp(), format!($($arg)*)),
        );
    }};
}

/// 错误/警告日志（未启用内存日志时走 stderr）。
#[macro_export]
macro_rules! logerr {
    ($($arg:tt)*) => {{
        $crate::logging::emit(
            true,
            format!("[{}] {}", $crate::elapsed_stamp(), format!($($arg)*)),
        );
    }};
}
