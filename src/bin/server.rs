//! 主机端 server：
//!
//! 1. 用 WASAPI 回环采集本机默认播放设备（或 `--loopback` 指定的设备）的系统声音；
//! 2. 把客户端通过 UDP 发来的麦克风 PCM 写入虚拟声卡的播放端（如 “CABLE Input”），
//!    其它软件即可从对应的录音端（如 “CABLE Output”）把它当麦克风使用；
//! 3. 两个方向都只传未压缩 PCM（48 kHz / 立体声 / 16-bit）。
//!
//! 同一时刻只服务一个客户端；新的 HELLO 会切换到新客户端。

#[path = "../server_store.rs"]
mod server_store;

use std::net::{SocketAddr, TcpListener};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use udp_duplex_audio::audio::PcmRing;
use udp_duplex_audio::clipboard;
use udp_duplex_audio::device::{
    auto_virtual_mic, default_device_name, direction_label, init_com, list_devices,
    looks_like_virtual_mic, peak_dbfs_text, resolve_device, spawn_capture,
    spawn_capture_following_default, spawn_render, CaptureMeter,
};
use udp_duplex_audio::hotkey;
use udp_duplex_audio::jitter::JitterBuffer;
use udp_duplex_audio::net;
use udp_duplex_audio::protocol::{
    encode_audio, encode_control, parse, Packet, CHANNELS, FRAMES_PER_PACKET, KIND_ACCEPT,
    MAX_DATAGRAM, SAMPLES_PER_PACKET, SAMPLE_RATE,
};
use udp_duplex_audio::{log, logerr};

const DEFAULT_PORT: u16 = 40_000;
const DEFAULT_BUFFER_MS: u32 = 60;
const PACKET_INTERVAL: Duration = Duration::from_millis(10);
/// 默认每个发送周期连续发 2 个 5 ms 包，减少定时唤醒次数，同时保持 200 包/秒。
const PACKETS_PER_WAKE: usize = 2;
/// 低 CPU 模式：每 20 ms 连续发 4 个 5 ms 包。
const LOW_CPU_PACKET_INTERVAL: Duration = Duration::from_millis(20);
const LOW_CPU_PACKETS_PER_WAKE: usize = 4;
/// 下行（系统声音）允许的最大积压：0.5 秒。
const MAX_DOWNLINK_BACKLOG: usize = SAMPLE_RATE as usize * CHANNELS as usize / 2;
/// 超过积压时只保留 0.2 秒，控制延迟。
const KEEP_DOWNLINK: usize = SAMPLE_RATE as usize * CHANNELS as usize / 5;

fn pacing(low_cpu: bool) -> (Duration, usize) {
    if low_cpu {
        (LOW_CPU_PACKET_INTERVAL, LOW_CPU_PACKETS_PER_WAKE)
    } else {
        (PACKET_INTERVAL, PACKETS_PER_WAKE)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Remote {
    addr: SocketAddr,
    session: u32,
}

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
        println!("udp-duplex-audio server {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.list {
        print_devices()?;
        return Ok(());
    }

    init_com()?;
    let output_name = resolve_output_device(&args)?;
    let loopback_name = resolve_loopback_device(&args)?;
    let follow_default =
        args.loopback.is_none() || args.loopback.as_deref() == Some("default");

    if output_name.eq_ignore_ascii_case(&loopback_name) {
        return Err(format!(
            "系统声音回环设备与虚拟麦克风输出相同（{output_name}）。\n\
             这会把客户端麦克风再采集回传给客户端，产生回授/啸叫。\n\
             请把 Windows 默认播放设备设为真实扬声器/耳机，或用 --loopback 指定真实播放设备。"
        ));
    }
    if follow_default && looks_like_virtual_mic(&loopback_name) {
        logerr!(
            "警告：系统默认播放设备是虚拟声卡“{loopback_name}”，系统声音回环会采集到\n\
             虚拟麦克风的内容。请把默认播放设备设为扬声器，或用 --loopback 指定。"
        );
    }

    let sock = net::bind_udp(args.port).map_err(|e| format!("绑定 UDP 0.0.0.0:{} 失败：{e}", args.port))?;
    let local = net::local_ipv4()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "<本机 IP>".to_string());
    log!("=== UDP 双向音频 server（未压缩 PCM） ===");
    if follow_default {
        log!("系统声音采集设备：{loopback_name}（默认播放设备，自动跟随切换）");
    } else {
        log!("系统声音采集设备：{loopback_name}");
    }
    log!("虚拟麦克风输出设备：{output_name}");
    log!("监听 UDP 0.0.0.0:{}；客户端可连接 {local}:{}", args.port, args.port);
    log!("等待客户端连接（客户端需先启动并指定本机地址）…");

    // 剪贴板同步 + 远程热键：TCP 与 UDP 使用同一个端口号。
    let clipboard_session: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    match TcpListener::bind(("0.0.0.0", args.port)) {
        Ok(listener) => {
            let writer = clipboard::spawn_writer(server_store::save_clipboard_files);
            let (hotkey_tx, hotkey_rx) = mpsc::channel::<String>();
            clipboard::spawn_tcp_server(
                listener,
                writer,
                clipboard_session.clone(),
                hotkey_tx,
            );
            spawn_hotkey_injector(hotkey_rx);
            log!("剪贴板/远程热键监听 TCP 0.0.0.0:{}", args.port);
        }
        Err(err) => logerr!(
            "绑定 TCP 0.0.0.0:{} 失败，剪贴板同步和远程热键不可用（音频不受影响）：{err}",
            args.port
        ),
    }

    // 系统声音 -> 下行环形缓冲 -> 发送线程
    let downlink_ring = Arc::new(Mutex::new(PcmRing::new(MAX_DOWNLINK_BACKLOG)));
    let downlink_meter = if follow_default {
        spawn_capture_following_default(
            loopback_name.clone(),
            downlink_ring.clone(),
            Some(output_name.clone()),
        )
    } else {
        spawn_capture(loopback_name.clone(), true, downlink_ring.clone())
    };

    // 上行抖动缓冲 -> 虚拟麦克风播放
    let uplink_jitter = Arc::new(Mutex::new(JitterBuffer::new(
        args.buffer_ms,
        (args.buffer_ms * 4).max(500),
    )));
    let jitter_for_render = uplink_jitter.clone();
    spawn_render(output_name, move |frames, out| {
        jitter_for_render
            .lock()
            .expect("上行抖动缓冲锁中毒")
            .take(frames, out);
    });

    let remote = Arc::new(Mutex::new(None));
    if let Ok(send_sock) = sock.try_clone() {
        spawn_downlink_sender(
            send_sock,
            downlink_ring.clone(),
            remote.clone(),
            args.low_cpu,
        );
    } else {
        logerr!("无法克隆 UDP socket，系统声音将无法发送");
    }

    let mut client: Option<Remote> = None;
    let mut last_client_seen = Instant::now();
    let mut buf = [0u8; MAX_DATAGRAM];
    let mut last_stats = Instant::now();

    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                let Some(packet) = parse(&buf[..n]) else {
                    continue;
                };
                match packet {
                    Packet::Hello(header) => {
                        let this = Remote {
                            addr: src,
                            session: header.session,
                        };
                        if client != Some(this) {
                            match client {
                                Some(old) => log!(
                                    "客户端切换：{} -> {}（会话 {:08x} -> {:08x}）",
                                    old.addr,
                                    src,
                                    old.session,
                                    header.session
                                ),
                                None => log!(
                                    "客户端已连接：{src}（会话 {:08x}）",
                                    header.session
                                ),
                            }
                            uplink_jitter.lock().expect("上行抖动缓冲锁中毒").reset();
                            downlink_ring.lock().expect("下行环形缓冲锁中毒").clear();
                            client = Some(this);
                            *remote.lock().expect("客户端槽锁中毒") = Some(this);
                            *clipboard_session.lock().expect("剪贴板会话锁中毒") =
                                Some(header.session);
                            last_client_seen = Instant::now();
                        }
                        let accept = encode_control(KIND_ACCEPT, header.session);
                        let _ = sock.send_to(&accept, src);
                    }
                    Packet::Audio { header, pcm } => {
                        if client
                            == Some(Remote {
                                addr: src,
                                session: header.session,
                            })
                        {
                            uplink_jitter
                                .lock()
                                .expect("上行抖动缓冲锁中毒")
                                .push(header.frame_start, pcm);
                            last_client_seen = Instant::now();
                        }
                    }
                    Packet::Bye(header) => {
                        if client
                            == Some(Remote {
                                addr: src,
                                session: header.session,
                            })
                        {
                            log!("客户端已断开：{src}");
                            client = None;
                            *remote.lock().expect("客户端槽锁中毒") = None;
                            *clipboard_session.lock().expect("剪贴板会话锁中毒") = None;
                            uplink_jitter.lock().expect("上行抖动缓冲锁中毒").reset();
                            downlink_ring.lock().expect("下行环形缓冲锁中毒").clear();
                        }
                    }
                    Packet::Accept(_) => {}
                }
            }
            Err(err) if net::is_timeout(&err) => {}
            Err(err) => {
                logerr!("接收 UDP 失败：{err}");
                thread::sleep(Duration::from_millis(200));
            }
        }

        if args.stats && last_stats.elapsed() >= Duration::from_secs(5) {
            last_stats = Instant::now();
            print_stats(client, &uplink_jitter, &downlink_ring, &downlink_meter);
        }

        // 客户端完全消失后停止发送，避免长期向一个不存在的地址打流。
        if let Some(r) = client {
            if last_client_seen.elapsed() > Duration::from_secs(10) {
                log!("客户端 {} 已 10 秒没有任何数据，停止发送并等待重连", r.addr);
                client = None;
                *remote.lock().expect("客户端槽锁中毒") = None;
                *clipboard_session.lock().expect("剪贴板会话锁中毒") = None;
                uplink_jitter.lock().expect("上行抖动缓冲锁中毒").reset();
                downlink_ring.lock().expect("下行环形缓冲锁中毒").clear();
            }
        }
    }
}

fn spawn_downlink_sender(
    sock: std::net::UdpSocket,
    ring: Arc<Mutex<PcmRing>>,
    remote: Arc<Mutex<Option<Remote>>>,
    low_cpu: bool,
) {
    let (packet_interval, packets_per_wake) = pacing(low_cpu);
    let _ = thread::Builder::new()
        .name("udp-audio-downlink".to_string())
        .spawn(move || {
            let mut seq: u32 = 0;
            let mut frame_start: u64 = 0;
            let mut current: Option<Remote> = None;
            let mut pcm: Vec<i16> = Vec::with_capacity(SAMPLES_PER_PACKET);
            let mut packet: Vec<u8> = Vec::with_capacity(1200);
            let mut next = Instant::now() + packet_interval;

            loop {
                let desired = *remote.lock().expect("客户端槽锁中毒");
                if desired != current {
                    current = desired;
                    seq = 0;
                    frame_start = 0;
                    ring.lock().expect("下行环形缓冲锁中毒").clear();
                    if let Some(r) = current {
                        log!(
                            "开始发送系统声音到 {}（会话 {:08x}，{}）",
                            r.addr,
                            r.session,
                            if low_cpu {
                                "低 CPU 模式，每 20 ms 发 4 个 5 ms 包"
                            } else {
                                "每 10 ms 发 2 个 5 ms 包"
                            }
                        );
                    }
                    next = Instant::now() + packet_interval;
                }

                if let Some(r) = current {
                    {
                        let mut guard = ring.lock().expect("下行环形缓冲锁中毒");
                        if guard.len() > MAX_DOWNLINK_BACKLOG {
                            guard.trim_to(KEEP_DOWNLINK);
                        }
                    }
                    for _ in 0..packets_per_wake {
                        {
                            let mut guard = ring.lock().expect("下行环形缓冲锁中毒");
                            guard.take(SAMPLES_PER_PACKET, &mut pcm);
                        }
                        pcm.resize(SAMPLES_PER_PACKET, 0);
                        encode_audio(r.session, seq, frame_start, &pcm, &mut packet);
                        let _ = sock.send_to(&packet, r.addr);
                        seq = seq.wrapping_add(1);
                        frame_start = frame_start.saturating_add(FRAMES_PER_PACKET as u64);
                    }
                }

                next += packet_interval;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else if now.duration_since(next) > Duration::from_millis(200) {
                    next = now;
                }
            }
        });
}

fn spawn_hotkey_injector(rx: mpsc::Receiver<String>) {
    let _ = thread::Builder::new()
        .name("remote-hotkey-inject".to_string())
        .spawn(move || {
            while let Ok(text) = rx.recv() {
                match hotkey::inject(&text) {
                    Ok(()) => log!("已向系统注入远程热键：{text}"),
                    Err(err) => logerr!("注入远程热键“{text}”失败：{err}"),
                }
            }
        });
}

fn print_stats(
    client: Option<Remote>,
    jitter: &Arc<Mutex<JitterBuffer>>,
    downlink: &Arc<Mutex<PcmRing>>,
    meter: &CaptureMeter,
) {
    let (stats, backlog_ms) = {
        let jb = jitter.lock().expect("上行抖动缓冲锁中毒");
        let backlog = jb.backlog_frames() as f64 * 1000.0 / SAMPLE_RATE as f64;
        (jb.stats(), backlog)
    };
    let down_ms = downlink.lock().expect("下行环形缓冲锁中毒").len() as f64
        / (SAMPLE_RATE as f64 * CHANNELS as f64)
        * 1000.0;
    let level = peak_dbfs_text(meter.take_peak());
    match client {
        Some(r) => log!(
            "[统计] 客户端 {} | 上行收包 {} 迟到 {} 重复 {} 缺帧 {} 缓冲 {:.0} ms | 系统声音 {} | 下行缓冲 {:.0} ms",
            r.addr,
            stats.received_packets,
            stats.late_packets,
            stats.duplicate_packets,
            stats.missing_frames,
            backlog_ms,
            level,
            down_ms
        ),
        None => log!("[统计] 等待客户端连接；系统声音 {level}"),
    }
}

fn resolve_output_device(args: &Args) -> Result<String, String> {
    match args.output.as_deref() {
        Some("default") => {
            let name = default_device_name(wasapi::Direction::Render)?;
            logerr!(
                "警告：--output default 使用默认播放设备“{name}”，它通常不是虚拟麦克风；\n\
                 客户端发来的麦克风会从扬声器播放。"
            );
            Ok(name)
        }
        Some(needle) => {
            let name = resolve_device(wasapi::Direction::Render, needle)?;
            if !looks_like_virtual_mic(&name) {
                logerr!("警告：“{name}”看起来不是虚拟声卡，客户端麦克风会从该设备播放。");
            }
            Ok(name)
        }
        None => auto_virtual_mic(),
    }
}

fn resolve_loopback_device(args: &Args) -> Result<String, String> {
    match args.loopback.as_deref() {
        Some("default") => default_device_name(wasapi::Direction::Render),
        Some(needle) => resolve_device(wasapi::Direction::Render, needle),
        None => default_device_name(wasapi::Direction::Render),
    }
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
    port: u16,
    output: Option<String>,
    loopback: Option<String>,
    buffer_ms: u32,
    stats: bool,
    low_cpu: bool,
    list: bool,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        port: DEFAULT_PORT,
        output: None,
        loopback: None,
        buffer_ms: DEFAULT_BUFFER_MS,
        stats: false,
        low_cpu: false,
        list: false,
        help: false,
        version: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => {
                let value = it.next().ok_or("--port 需要一个端口号")?;
                args.port = value
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| format!("无效端口：{value}"))?;
            }
            "--output" => {
                args.output = Some(it.next().ok_or("--output 需要一个设备名子串")?);
            }
            "--loopback" => {
                args.loopback = Some(it.next().ok_or("--loopback 需要一个设备名子串")?);
            }
            "--buffer-ms" => {
                let value = it.next().ok_or("--buffer-ms 需要一个毫秒数")?;
                let parsed = value
                    .parse::<u32>()
                    .map_err(|_| format!("无效的 --buffer-ms：{value}"))?;
                args.buffer_ms = parsed.clamp(20, 500);
            }
            "--stats" => args.stats = true,
            "--low-cpu" => args.low_cpu = true,
            "--list-devices" | "--list" => args.list = true,
            "-h" | "--help" => args.help = true,
            "--version" | "-V" => args.version = true,
            other => return Err(format!("未知参数：{other}（使用 --help 查看用法）")),
        }
    }
    Ok(args)
}

fn print_help() {
    println!(
        r#"udp-duplex-audio server {}

用法：server [选项]

选项：
  --port <端口>          监听 UDP 端口，默认 {DEFAULT_PORT}
  --output <名称子串>    虚拟麦克风的播放设备，默认自动查找 “CABLE Input” 等
                         特殊值 default 表示使用系统默认播放设备
  --loopback <名称子串>  要采集系统声音的播放设备；默认跟随 Windows 默认播放设备，
                         默认设备切换时自动重建采集。指定名称后固定使用该设备
  --buffer-ms <毫秒>     客户端麦克风的抖动缓冲，默认 {DEFAULT_BUFFER_MS}（20..500）
  --stats                每 5 秒打印一次收发统计
  --low-cpu              低 CPU 模式：系统声音每 20 ms 批量发送 4 个 5 ms 包（默认关闭）
  --list-devices         列出所有活动音频设备后退出
  -h, --help             显示本帮助
  -V, --version          显示版本

虚拟麦克风：
  安装 VB-Cable 后，本程序默认写入 “CABLE Input”；
  其它软件把麦克风选为 “CABLE Output”。

剪贴板：
  自动接收 client 复制的文字/图像并写入本机剪贴板；
  同时在 %USERPROFILE%\Documents\udp-duplex-audio 保存 text-<时间戳>.txt 和 image-<时间戳>.png；
  使用 TCP 端口（与 UDP 音频相同，默认 {DEFAULT_PORT}），防火墙需同时放行 UDP/TCP。

远程热键：
  接收 client 的 hotkeys.txt 触发的热键，通过 SendInput 注入本机系统，
  本机注册了该热键的程序会收到；同样使用 TCP 端口，UDP 只传音频。

示例：
  server --port 40000
  server --output "CABLE Input" --loopback "扬声器" --stats"#,
        env!("CARGO_PKG_VERSION")
    );
}
