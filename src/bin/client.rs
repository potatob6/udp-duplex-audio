//! 客户端 client：
//!
//! 1. 采集本机麦克风（或 `--input` 指定的采集设备），按 5 ms/包通过 UDP 发给 server；
//! 2. 接收 server 发来的系统声音，经抖动缓冲后从默认播放设备（或 `--output`）播放；
//! 3. 只传未压缩 PCM（48 kHz / 立体声 / 16-bit）；
//! 4. **不写磁盘**：不保存、不缓存、不读配置文件，所有状态只在内存中。

use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use udp_duplex_audio::audio::PcmRing;
use udp_duplex_audio::device::{
    default_device_name, direction_label, init_com, list_devices, peak_dbfs_text, resolve_device,
    spawn_capture, spawn_render,
};
use udp_duplex_audio::jitter::JitterBuffer;
use udp_duplex_audio::net;
use udp_duplex_audio::protocol::{
    encode_audio, encode_control, new_session_id, parse, Packet, CHANNELS, FRAMES_PER_PACKET,
    KIND_HELLO, MAX_DATAGRAM, SAMPLES_PER_PACKET, SAMPLE_RATE,
};
use udp_duplex_audio::{log, logerr};

const DEFAULT_PORT: u16 = 40_000;
const DEFAULT_BUFFER_MS: u32 = 80;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
const PACKET_INTERVAL: Duration = Duration::from_millis(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

/// 上行麦克风环形缓冲允许的最大积压：0.5 秒。
const MAX_UPLINK_BACKLOG: usize = SAMPLE_RATE as usize * CHANNELS as usize / 2;
/// 超过积压时只保留 0.2 秒。
const KEEP_UPLINK: usize = SAMPLE_RATE as usize * CHANNELS as usize / 5;

fn main() {
    if let Err(err) = run() {
        logerr!("{err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    udp_duplex_audio::begin_high_resolution_timer();
    let args = parse_args()?;
    if args.help {
        print_help();
        return Ok(());
    }
    if args.version {
        println!("udp-duplex-audio client {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.list {
        print_devices()?;
        return Ok(());
    }

    let server_text = args
        .server
        .as_deref()
        .ok_or("缺少 --server <IP:端口>（使用 --help 查看用法）")?;
    let server = net::parse_server_addr(server_text, DEFAULT_PORT)?;

    init_com()?;
    let input_name = match args.input.as_deref() {
        Some("default") | None => default_device_name(wasapi::Direction::Capture)?,
        Some(needle) => resolve_device(wasapi::Direction::Capture, needle)?,
    };
    let output_name = match args.output.as_deref() {
        Some("default") | None => default_device_name(wasapi::Direction::Render)?,
        Some(needle) => resolve_device(wasapi::Direction::Render, needle)?,
    };

    log!("=== UDP 双向音频 client（未压缩 PCM，不写磁盘） ===");
    log!("麦克风采集设备：{input_name}");
    log!("远端播放设备：{output_name}");
    log!("服务器：{server}");
    log!("正在握手…");

    let ipv6 = server.is_ipv6();
    let sock = net::bind_ephemeral(ipv6)
        .map_err(|e| format!("创建 UDP socket 失败：{e}"))?;
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|e| format!("设置 UDP 读超时失败：{e}"))?;

    let session = new_session_id();
    handshake(
        &sock,
        server,
        session,
        Duration::from_millis(args.connect_timeout_ms),
    )?;
    log!("握手成功（会话 {:08x}）", session);
    log!("开始双向传输：麦克风 → 服务器；服务器系统声音 → 本机播放");

    // 麦克风采集 -> 上行环形缓冲 -> 发送线程
    let uplink_ring = Arc::new(Mutex::new(PcmRing::new(MAX_UPLINK_BACKLOG)));
    let uplink_meter = spawn_capture(input_name, false, uplink_ring.clone());
    let send_sock = sock
        .try_clone()
        .map_err(|e| format!("克隆 UDP socket 失败：{e}"))?;
    spawn_uplink_sender(send_sock, server, session, uplink_ring);

    // 下行抖动缓冲 -> 播放
    let jitter = Arc::new(Mutex::new(JitterBuffer::new(
        args.buffer_ms,
        args.max_buffer_ms.max(args.buffer_ms + 100),
    )));
    let jitter_for_render = jitter.clone();
    spawn_render(output_name, move |frames, out| {
        jitter_for_render
            .lock()
            .expect("下行抖动缓冲锁中毒")
            .take(frames, out);
    });

    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|e| format!("设置 UDP 读超时失败：{e}"))?;

    let mut buf = [0u8; MAX_DATAGRAM];
    let mut last_server_seen = Instant::now();
    let mut warned_no_server = false;
    let mut last_stats = Instant::now();

    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) if src == server => {
                if let Some(packet) = parse(&buf[..n]) {
                    match packet {
                        Packet::Audio { header, pcm } if header.session == session => {
                            jitter
                                .lock()
                                .expect("下行抖动缓冲锁中毒")
                                .push(header.frame_start, pcm);
                            last_server_seen = Instant::now();
                            warned_no_server = false;
                        }
                        Packet::Accept(header) if header.session == session => {
                            last_server_seen = Instant::now();
                            warned_no_server = false;
                        }
                        _ => {}
                    }
                }
            }
            Ok(_) => {}
            Err(err) if net::is_timeout(&err) => {}
            Err(err) => {
                logerr!("接收 UDP 失败：{err}");
                thread::sleep(Duration::from_millis(200));
            }
        }

        if last_server_seen.elapsed() > Duration::from_secs(3) && !warned_no_server {
            warned_no_server = true;
            logerr!(
                "超过 3 秒没有收到服务器音频。服务器可能未运行、端口/防火墙不对，或网络中断；\n\
                 本程序会继续发送麦克风并等待恢复（不会退出）。"
            );
        }

        if args.stats && last_stats.elapsed() >= Duration::from_secs(5) {
            last_stats = Instant::now();
            print_stats(&jitter, last_server_seen.elapsed(), &uplink_meter);
        }
    }
}

fn handshake(
    sock: &UdpSocket,
    server: SocketAddr,
    session: u32,
    timeout: Duration,
) -> Result<(), String> {
    let hello = encode_control(KIND_HELLO, session);
    let start = Instant::now();
    let mut last_hello = start - Duration::from_secs(1);
    let mut buf = [0u8; MAX_DATAGRAM];

    while start.elapsed() < timeout {
        if last_hello.elapsed() >= Duration::from_millis(250) {
            sock.send_to(&hello, server)
                .map_err(|e| format!("向 {server} 发送握手包失败：{e}"))?;
            last_hello = Instant::now();
        }
        match sock.recv_from(&mut buf) {
            Ok((n, src)) if src == server => {
                if let Some(Packet::Accept(header)) = parse(&buf[..n]) {
                    if header.session == session {
                        return Ok(());
                    }
                }
            }
            Ok(_) => {}
            Err(err) if net::is_timeout(&err) => {}
            Err(err) => return Err(format!("握手时接收 UDP 失败：{err}")),
        }
    }

    Err(format!(
        "服务器 {server} 在 {} ms 内没有回应。\n\
         请检查：服务器是否已启动；IP/端口是否正确；\n\
         Windows 防火墙是否放行 UDP {} 入站（服务器端）。",
        timeout.as_millis(),
        server.port()
    ))
}

fn spawn_uplink_sender(
    sock: UdpSocket,
    server: SocketAddr,
    session: u32,
    ring: Arc<Mutex<PcmRing>>,
) {
    let _ = thread::Builder::new()
        .name("udp-audio-uplink".to_string())
        .spawn(move || {
            let hello = encode_control(KIND_HELLO, session);
            let mut seq: u32 = 0;
            let mut frame_start: u64 = 0;
            let mut pcm: Vec<i16> = Vec::with_capacity(SAMPLES_PER_PACKET);
            let mut packet: Vec<u8> = Vec::with_capacity(1200);
            let mut next = Instant::now() + PACKET_INTERVAL;
            let mut last_hello = Instant::now();
            let mut last_error = String::new();

            loop {
                if last_hello.elapsed() >= HEARTBEAT_INTERVAL {
                    let _ = sock.send_to(&hello, server);
                    last_hello = Instant::now();
                }

                {
                    let mut guard = ring.lock().expect("上行环形缓冲锁中毒");
                    if guard.len() > MAX_UPLINK_BACKLOG {
                        guard.trim_to(KEEP_UPLINK);
                    }
                    guard.take(SAMPLES_PER_PACKET, &mut pcm);
                }
                pcm.resize(SAMPLES_PER_PACKET, 0);
                encode_audio(session, seq, frame_start, &pcm, &mut packet);
                if let Err(err) = sock.send_to(&packet, server) {
                    let message = err.to_string();
                    if message != last_error {
                        logerr!("发送麦克风数据失败：{err}");
                        last_error = message;
                    }
                } else {
                    last_error.clear();
                }
                seq = seq.wrapping_add(1);
                frame_start = frame_start.saturating_add(FRAMES_PER_PACKET as u64);

                next += PACKET_INTERVAL;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else if now.duration_since(next) > Duration::from_millis(200) {
                    next = now;
                }
            }
        });
}

fn print_stats(
    jitter: &Arc<Mutex<JitterBuffer>>,
    since_server: Duration,
    meter: &udp_duplex_audio::device::CaptureMeter,
) {
    let (stats, backlog_ms) = {
        let jb = jitter.lock().expect("下行抖动缓冲锁中毒");
        (
            jb.stats(),
            jb.backlog_frames() as f64 * 1000.0 / SAMPLE_RATE as f64,
        )
    };
    log!(
        "[统计] 麦克风 {} | 下行收包 {} 迟到 {} 重复 {} 缺帧 {} 缓冲 {:.0} ms | 距上次收到服务器数据 {:.1} s",
        peak_dbfs_text(meter.take_peak()),
        stats.received_packets,
        stats.late_packets,
        stats.duplicate_packets,
        stats.missing_frames,
        backlog_ms,
        since_server.as_secs_f32()
    );
}

fn print_devices() -> Result<(), String> {
    init_com()?;
    for direction in [wasapi::Direction::Render, wasapi::Direction::Capture] {
        println!("{}设备：", direction_label(direction));
        match list_devices(direction) {
            Ok(devices) if !devices.is_empty() => {
                for device in devices {
                    println!(
                        "  {}{}",
                        device.name,
                        if device.is_default { "（默认）" } else { "" }
                    );
                }
            }
            Ok(_) => println!("  （无）"),
            Err(err) => println!("  （枚举失败：{err}）"),
        }
    }
    Ok(())
}

struct Args {
    server: Option<String>,
    input: Option<String>,
    output: Option<String>,
    buffer_ms: u32,
    max_buffer_ms: u32,
    connect_timeout_ms: u64,
    stats: bool,
    list: bool,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        server: None,
        input: None,
        output: None,
        buffer_ms: DEFAULT_BUFFER_MS,
        max_buffer_ms: 500,
        connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
        stats: false,
        list: false,
        help: false,
        version: false,
    };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--server" => {
                args.server = Some(it.next().ok_or("--server 需要一个地址")?);
            }
            "--input" => {
                args.input = Some(it.next().ok_or("--input 需要一个设备名子串")?);
            }
            "--output" => {
                args.output = Some(it.next().ok_or("--output 需要一个设备名子串")?);
            }
            "--buffer-ms" => {
                let value = it.next().ok_or("--buffer-ms 需要一个毫秒数")?;
                args.buffer_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("无效的 --buffer-ms：{value}"))?
                    .clamp(20, 500);
            }
            "--max-buffer-ms" => {
                let value = it.next().ok_or("--max-buffer-ms 需要一个毫秒数")?;
                args.max_buffer_ms = value
                    .parse::<u32>()
                    .map_err(|_| format!("无效的 --max-buffer-ms：{value}"))?
                    .clamp(100, 2000);
            }
            "--connect-timeout-ms" => {
                let value = it.next().ok_or("--connect-timeout-ms 需要一个毫秒数")?;
                args.connect_timeout_ms = value
                    .parse::<u64>()
                    .map_err(|_| format!("无效的 --connect-timeout-ms：{value}"))?
                    .clamp(500, 60_000);
            }
            "--stats" => args.stats = true,
            "--list-devices" | "--list" => args.list = true,
            "-h" | "--help" => args.help = true,
            "--version" | "-V" => args.version = true,
            other if other.starts_with('-') => {
                return Err(format!("未知参数：{other}（使用 --help 查看用法）"));
            }
            other => {
                // 允许把服务器地址直接写成第一个位置参数。
                if args.server.is_none() {
                    args.server = Some(other.to_string());
                } else {
                    return Err(format!("多余的参数：{other}"));
                }
            }
        }
    }
    Ok(args)
}

fn print_help() {
    println!(
        r#"udp-duplex-audio client {}

用法：client --server <IP[:端口]> [选项]

选项：
  --server <地址>        服务器地址，端口默认 {DEFAULT_PORT}，例如 192.168.1.10:40000
  --input <名称子串>     麦克风采集设备，默认系统默认录音设备
  --output <名称子串>    远端声音的播放设备，默认系统默认播放设备
  --buffer-ms <毫秒>     下行抖动缓冲，默认 {DEFAULT_BUFFER_MS}（20..500）
  --max-buffer-ms <毫秒> 下行最大积压，默认 500（100..2000）
  --connect-timeout-ms <毫秒> 握手超时，默认 {DEFAULT_CONNECT_TIMEOUT_MS}
  --stats                每 5 秒打印一次统计
  --list-devices         列出所有活动音频设备后退出
  -h, --help             显示本帮助
  -V, --version          显示版本

说明：
  客户端不写任何文件（不保存、不缓存、不读配置），只使用内存和网络。

示例：
  client --server 192.168.1.10:40000
  client 192.168.1.10 --input 麦克风 --output 扬声器 --stats"#,
        env!("CARGO_PKG_VERSION")
    );
}
