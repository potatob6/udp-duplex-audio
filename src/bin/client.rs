#![windows_subsystem = "windows"]

//! 客户端 client：
//!
//! 1. 采集本机麦克风（或 `--input` 指定的采集设备），按 5 ms/包通过 UDP 发给 server；
//! 2. 接收 server 发来的系统声音，经抖动缓冲后从默认播放设备（或 `--output`）播放；
//! 3. 只传未压缩 PCM（48 kHz / 立体声 / 16-bit）；
//! 4. 读取 client.exe 同目录的 `config.cfg`（只读，不存在也不会创建）；
//! 5. **不写磁盘**：不保存、不缓存、不创建配置文件，所有运行状态只在内存中。

use std::fmt::Write as _;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use udp_duplex_audio::audio::PcmRing;
use udp_duplex_audio::clipboard;
use udp_duplex_audio::config;
use udp_duplex_audio::device::{
    default_device_name, direction_label, init_com, list_devices, looks_like_virtual_mic,
    peak_dbfs_text, resolve_device, spawn_capture, spawn_render,
};
use udp_duplex_audio::hotkey::{self, Hotkey};
use udp_duplex_audio::hotkey_net;
use udp_duplex_audio::jitter::JitterBuffer;
use udp_duplex_audio::net;
use udp_duplex_audio::prompt::{self, PromptKind};
use udp_duplex_audio::protocol::{
    encode_audio, encode_control, new_session_id, parse, Packet, CHANNELS, FRAMES_PER_PACKET,
    KIND_HELLO, MAX_DATAGRAM, SAMPLES_PER_PACKET, SAMPLE_RATE,
};
use udp_duplex_audio::{log, logerr, logging, screenshot, tray};

const DEFAULT_PORT: u16 = 40_000;
const DEFAULT_BUFFER_MS: u32 = 80;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_MUTE_MIC: &str = "F9";
const DEFAULT_MUTE_SPEAKER: &str = "F10";
const PACKET_INTERVAL: Duration = Duration::from_millis(10);
/// 默认每个发送周期连续发 2 个 5 ms 包，减少定时唤醒次数，同时保持 200 包/秒。
const PACKETS_PER_WAKE: usize = 2;
/// 低 CPU 模式：每 20 ms 连续发 4 个 5 ms 包，唤醒次数再减半。
const LOW_CPU_PACKET_INTERVAL: Duration = Duration::from_millis(20);
const LOW_CPU_PACKETS_PER_WAKE: usize = 4;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

fn pacing(low_cpu: bool) -> (Duration, usize) {
    if low_cpu {
        (LOW_CPU_PACKET_INTERVAL, LOW_CPU_PACKETS_PER_WAKE)
    } else {
        (PACKET_INTERVAL, PACKETS_PER_WAKE)
    }
}

/// 上行麦克风环形缓冲允许的最大积压：0.5 秒。
const MAX_UPLINK_BACKLOG: usize = SAMPLE_RATE as usize * CHANNELS as usize / 2;
/// 超过积压时只保留 0.2 秒。
const KEEP_UPLINK: usize = SAMPLE_RATE as usize * CHANNELS as usize / 5;

fn main() {
    logging::init(5000);
    if let Err(err) = run() {
        logerr!("{err}");
        tray::message_box("udp-duplex-audio client 错误", &err, true);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    udp_duplex_audio::begin_high_resolution_timer();
    let args = parse_args()?;
    if args.help {
        tray::message_box("udp-duplex-audio client", &help_text(), false);
        return Ok(());
    }
    if args.version {
        tray::message_box(
            "udp-duplex-audio client",
            &format!("udp-duplex-audio client {}", env!("CARGO_PKG_VERSION")),
            false,
        );
        return Ok(());
    }
    if args.list {
        let text = devices_text()?;
        tray::message_box("音频设备", &text, false);
        return Ok(());
    }

    let config_path = config::default_path();
    let file_config = match config::load_default() {
        Ok(Some(parsed)) => {
            for warning in parsed.warnings {
                logerr!("config.cfg：{warning}");
            }
            if let Ok(path) = &config_path {
                log!("已读取配置文件：{}", path.display());
            }
            Some(parsed.config)
        }
        Ok(None) => {
            if let Ok(path) = &config_path {
                log!("未找到配置文件 {}（不会创建）", path.display());
            }
            None
        }
        Err(err) => {
            logerr!("{err}（按未配置处理，且不会创建文件）");
            None
        }
    };
    let config_hint = config_path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "config.cfg".to_string());

    let (server_text, server_source) = if let Some(text) = args.server.as_deref() {
        (text, "命令行 --server")
    } else if let Some(text) = file_config.as_ref().and_then(|c| c.ip_port.as_deref()) {
        (text, "config.cfg 的 ip_port")
    } else {
        return Err(format!(
            "缺少服务器地址。请用 --server <IP:端口>，或在 {config_hint} 中配置 ip_port=...\n\
             示例：--server 192.168.1.31:41000"
        ));
    };
    let server = net::parse_server_addr(server_text, DEFAULT_PORT)
        .map_err(|e| format!("{server_source} 无效：{e}"))?;

    let (mic_hotkey, mic_source) = resolve_hotkey(
        args.mute_mic.as_deref(),
        file_config.as_ref().and_then(|c| c.mute_mic.as_deref()),
        DEFAULT_MUTE_MIC,
        "mute_mic",
    )?;
    let (speaker_hotkey, speaker_source) = resolve_hotkey(
        args.mute_speaker.as_deref(),
        file_config
            .as_ref()
            .and_then(|c| c.mute_speaker.as_deref()),
        DEFAULT_MUTE_SPEAKER,
        "mute_speaker",
    )?;
    log!(
        "热键：麦克风屏蔽 = {}（{}），扬声器屏蔽 = {}（{}）",
        mic_hotkey.display,
        mic_source,
        speaker_hotkey.display,
        speaker_source
    );
    let screenshot_hotkey = resolve_optional_hotkey(
        args.screenshot.as_deref(),
        file_config.as_ref().and_then(|c| c.screenshot.as_deref()),
        "screenshot",
    )?;
    if let Some(key) = &screenshot_hotkey {
        log!("热键：屏幕截图 = {}", key.display);
    } else {
        log!(
            "未配置 screenshot 快捷键，截图功能未启用（如需使用请在 config.cfg 添加 screenshot=Alt+X）"
        );
    }

    let mute_sound_path = resolve_sound_path(
        args.mute_sound.as_deref(),
        file_config.as_ref().and_then(|c| c.mute_sound.as_deref()),
    );
    let unmute_sound_path = resolve_sound_path(
        args.unmute_sound.as_deref(),
        file_config
            .as_ref()
            .and_then(|c| c.unmute_sound.as_deref()),
    );
    let loaded_prompts = prompt::load(mute_sound_path.as_deref(), unmute_sound_path.as_deref())?;
    log!(
        "麦克风提示音：静音 = {}；恢复 = {}",
        loaded_prompts.mute_source,
        loaded_prompts.unmute_source
    );
    let prompt_player = Arc::new(Mutex::new(loaded_prompts.player));
    let remote_hotkeys = load_remote_hotkeys();

    init_com()?;
    let input_name = match args.input.as_deref() {
        Some("default") | None => default_device_name(wasapi::Direction::Capture)?,
        Some(needle) => resolve_device(wasapi::Direction::Capture, needle)?,
    };
    let output_name = match args.output.as_deref() {
        Some("default") | None => default_device_name(wasapi::Direction::Render)?,
        Some(needle) => resolve_device(wasapi::Direction::Render, needle)?,
    };

    if args.input.is_none() && looks_like_virtual_mic(&input_name) {
        logerr!(
            "警告：系统默认录音设备是虚拟声卡“{input_name}”。\n\
             如果这不是你有意选择，请用 --input 指定真实麦克风；否则会把服务器声音\n\
             再次发回服务器，形成回授/啸叫。"
        );
    }
    if args.output.is_none() && looks_like_virtual_mic(&output_name) {
        logerr!(
            "警告：系统默认播放设备是虚拟声卡“{output_name}”。\n\
             远端声音会被写进虚拟声卡而不是扬声器；请用 --output 指定扬声器。"
        );
    }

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
    if args.low_cpu {
        log!("低 CPU 模式：上行每 20 ms 发送 4 个 5 ms 包");
    }
    clipboard::spawn_client(server, session);
    tray::spawn()?;
    if let Some(screenshot_key) = screenshot_hotkey {
        let prompt_for_screenshot = prompt_player.clone();
        hotkey::spawn_custom(vec![screenshot_key], move |_| {
            match screenshot::capture_to_clipboard() {
                Ok((width, height)) => {
                    log!("主屏幕截图已写入剪贴板：{width}x{height}");
                    if let Ok(mut player) = prompt_for_screenshot.lock() {
                        player.trigger(PromptKind::Screenshot);
                    }
                }
                Err(err) => logerr!("主屏幕截图失败：{err}"),
            }
        });
    }
    if !remote_hotkeys.is_empty() {
        let (hotkey_tx, hotkey_rx) = mpsc::channel::<Hotkey>();
        // server 注入的热键会再次触发 client 本机的同名热键；同一台机器运行时
        // 用一个短暂抑制窗口避免 TCP/注入回环。
        let suppress_until = Arc::new(AtomicU64::new(0));
        let suppress_for_callback = suppress_until.clone();
        hotkey::spawn_custom(remote_hotkeys, move |key| {
            let now = now_millis();
            if now < suppress_for_callback.load(Ordering::Relaxed) {
                return;
            }
            suppress_for_callback.store(now + 500, Ordering::Relaxed);
            let _ = hotkey_tx.send(key);
        });
        spawn_remote_hotkey_sender(server, session, hotkey_rx);
    }

    // 麦克风采集 -> 上行环形缓冲 -> 发送线程
    let prompt_for_hotkey = prompt_player.clone();
    let hotkeys = hotkey::spawn(mic_hotkey, speaker_hotkey, move |muted| {
        if let Ok(mut player) = prompt_for_hotkey.lock() {
            player.trigger(if muted {
                PromptKind::Mute
            } else {
                PromptKind::Unmute
            });
        }
    });
    let uplink_ring = Arc::new(Mutex::new(PcmRing::new(MAX_UPLINK_BACKLOG)));
    let uplink_meter = spawn_capture(input_name, false, uplink_ring.clone());
    let send_sock = sock
        .try_clone()
        .map_err(|e| format!("克隆 UDP socket 失败：{e}"))?;
    spawn_uplink_sender(
        send_sock,
        server,
        session,
        uplink_ring,
        hotkeys.mute_mic.clone(),
        args.low_cpu,
    );

    // 下行抖动缓冲 -> 播放（静音时仍然消费缓冲，只是不输出声音）
    let jitter = Arc::new(Mutex::new(JitterBuffer::new(
        args.buffer_ms,
        args.max_buffer_ms.max(args.buffer_ms + 100),
    )));
    let jitter_for_render = jitter.clone();
    let mute_speaker = hotkeys.mute_speaker.clone();
    let prompt_for_render = prompt_player.clone();
    spawn_render(output_name, move |frames, out| {
        jitter_for_render
            .lock()
            .expect("下行抖动缓冲锁中毒")
            .take(frames, out);
        // 先处理扬声器屏蔽，再混入提示音：提示音是本地操作反馈，
        // 即使屏蔽了扬声器，开关麦克风仍然能听到提示音。
        let mute_speaker = mute_speaker.load(Ordering::Relaxed);
        let mut player = prompt_for_render.lock().expect("提示音锁中毒");
        prompt::apply_to_output(out, mute_speaker, &mut player);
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
            print_stats(
                &jitter,
                last_server_seen.elapsed(),
                &uplink_meter,
                &hotkeys.mute_mic,
                &hotkeys.mute_speaker,
            );
        }
    }
}

fn resolve_hotkey(
    cli: Option<&str>,
    file: Option<&str>,
    default: &str,
    key: &str,
) -> Result<(Hotkey, &'static str), String> {
    let (text, source) = if let Some(value) = cli {
        (value, "命令行")
    } else if let Some(value) = file {
        (value, "config.cfg")
    } else {
        (default, "默认值")
    };
    let hotkey = hotkey::parse(text)
        .map_err(|err| format!("{key} 热键无效（来源：{source}）：{err}"))?;
    Ok((hotkey, source))
}

/// 可选热键：没有配置时返回 `None`，不注册任何默认快捷键。
fn resolve_optional_hotkey(
    cli: Option<&str>,
    file: Option<&str>,
    key: &str,
) -> Result<Option<Hotkey>, String> {
    let (text, source) = if let Some(value) = cli {
        (value, "命令行")
    } else if let Some(value) = file {
        (value, "config.cfg")
    } else {
        return Ok(None);
    };
    let hotkey = hotkey::parse(text)
        .map_err(|err| format!("{key} 热键无效（来源：{source}）：{err}"))?;
    Ok(Some(hotkey))
}

fn resolve_sound_path(cli: Option<&str>, file: Option<&str>) -> Option<PathBuf> {
    let value = cli.or(file)?.trim();
    if value.is_empty() {
        return None;
    }
    let path = PathBuf::from(value);
    if path.is_absolute() {
        return Some(path);
    }
    // 相对路径按 client.exe 所在目录解析，和 config.cfg 的位置保持一致。
    config::default_path()
        .ok()
        .and_then(|config_path| config_path.parent().map(|dir| dir.join(&path)))
        .or(Some(path))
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
    mute_mic: Arc<AtomicBool>,
    low_cpu: bool,
) {
    let (packet_interval, packets_per_wake) = pacing(low_cpu);
    let _ = thread::Builder::new()
        .name("udp-audio-uplink".to_string())
        .spawn(move || {
            let hello = encode_control(KIND_HELLO, session);
            let mut seq: u32 = 0;
            let mut frame_start: u64 = 0;
            let mut pcm: Vec<i16> = Vec::with_capacity(SAMPLES_PER_PACKET);
            let mut packet: Vec<u8> = Vec::with_capacity(1200);
            let mut next = Instant::now() + packet_interval;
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
                }

                for _ in 0..packets_per_wake {
                    {
                        let mut guard = ring.lock().expect("上行环形缓冲锁中毒");
                        guard.take(SAMPLES_PER_PACKET, &mut pcm);
                    }
                    pcm.resize(SAMPLES_PER_PACKET, 0);
                    if mute_mic.load(Ordering::Relaxed) {
                        // 仍然按 5 ms/包发包，但内容全是静音；采集数据照常丢弃，
                        // 避免取消屏蔽后把积压的旧声音一次性发出去。
                        pcm.fill(0);
                    }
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

fn load_remote_hotkeys() -> Vec<Hotkey> {
    let path = match std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("hotkeys.txt")))
    {
        Some(path) => path,
        None => {
            logerr!("无法定位 client.exe 目录，跳过 hotkeys.txt");
            return Vec::new();
        }
    };

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            log!("未找到 {}（只读；不存在也不会创建）", path.display());
            return Vec::new();
        }
        Err(err) => {
            logerr!("读取 {} 失败：{err}", path.display());
            return Vec::new();
        }
    };

    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut hotkeys = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match hotkey::parse(line) {
            Ok(key) => {
                if hotkeys.contains(&key) {
                    log!("hotkeys.txt 第 {} 行重复，忽略：{}", index + 1, key.display);
                } else {
                    hotkeys.push(key);
                }
            }
            Err(err) => logerr!(
                "hotkeys.txt 第 {} 行无效（{}）：{err}",
                index + 1,
                line
            ),
        }
    }
    if hotkeys.is_empty() {
        log!("{} 中没有有效热键", path.display());
    } else {
        log!(
            "已从 {} 加载 {} 个远程热键",
            path.display(),
            hotkeys.len()
        );
    }
    hotkeys
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn spawn_remote_hotkey_sender(
    server: SocketAddr,
    session: u32,
    rx: mpsc::Receiver<Hotkey>,
) {
    let _ = thread::Builder::new()
        .name("remote-hotkey-send".to_string())
        .spawn(move || {
            for key in rx {
                match hotkey_net::send(server, session, &key.display) {
                    Ok(()) => log!("远程热键已发送：{}", key.display),
                    Err(err) => logerr!("发送远程热键“{}”失败：{err}", key.display),
                }
            }
        });
}

fn print_stats(
    jitter: &Arc<Mutex<JitterBuffer>>,
    since_server: Duration,
    meter: &udp_duplex_audio::device::CaptureMeter,
    mute_mic: &AtomicBool,
    mute_speaker: &AtomicBool,
) {
    let (stats, backlog_ms) = {
        let jb = jitter.lock().expect("下行抖动缓冲锁中毒");
        (
            jb.stats(),
            jb.backlog_frames() as f64 * 1000.0 / SAMPLE_RATE as f64,
        )
    };
    log!(
        "[统计] 麦克风 {}（{}） | 扬声器 {} | 下行收包 {} 迟到 {} 重复 {} 缺帧 {} 缓冲 {:.0} ms | 距上次收到服务器数据 {:.1} s",
        peak_dbfs_text(meter.take_peak()),
        if mute_mic.load(Ordering::Relaxed) {
            "发送静音"
        } else {
            "发送中"
        },
        if mute_speaker.load(Ordering::Relaxed) {
            "静音"
        } else {
            "播放中"
        },
        stats.received_packets,
        stats.late_packets,
        stats.duplicate_packets,
        stats.missing_frames,
        backlog_ms,
        since_server.as_secs_f32()
    );
}

fn devices_text() -> Result<String, String> {
    init_com()?;
    let mut out = String::new();
    for direction in [wasapi::Direction::Render, wasapi::Direction::Capture] {
        let _ = writeln!(out, "{}设备：", direction_label(direction));
        match list_devices(direction) {
            Ok(devices) if !devices.is_empty() => {
                for device in devices {
                    let _ = writeln!(
                        out,
                        "  {}{}",
                        device.name,
                        if device.is_default { "（默认）" } else { "" }
                    );
                }
            }
            Ok(_) => out.push_str("  （无）\n"),
            Err(err) => {
                let _ = writeln!(out, "  （枚举失败：{err}）");
            }
        }
    }
    Ok(out)
}

struct Args {
    server: Option<String>,
    input: Option<String>,
    output: Option<String>,
    mute_mic: Option<String>,
    mute_speaker: Option<String>,
    mute_sound: Option<String>,
    unmute_sound: Option<String>,
    screenshot: Option<String>,
    buffer_ms: u32,
    max_buffer_ms: u32,
    connect_timeout_ms: u64,
    stats: bool,
    low_cpu: bool,
    list: bool,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        server: None,
        input: None,
        output: None,
        mute_mic: None,
        mute_speaker: None,
        mute_sound: None,
        unmute_sound: None,
        screenshot: None,
        buffer_ms: DEFAULT_BUFFER_MS,
        max_buffer_ms: 500,
        connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
        stats: false,
        low_cpu: false,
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
            "--mute-mic" => {
                args.mute_mic = Some(it.next().ok_or("--mute-mic 需要一个热键，例如 F9")?);
            }
            "--mute-speaker" => {
                args.mute_speaker =
                    Some(it.next().ok_or("--mute-speaker 需要一个热键，例如 F10")?);
            }
            "--mute-sound" => {
                args.mute_sound =
                    Some(it.next().ok_or("--mute-sound 需要一个 WAV 文件路径")?);
            }
            "--unmute-sound" => {
                args.unmute_sound =
                    Some(it.next().ok_or("--unmute-sound 需要一个 WAV 文件路径")?);
            }
            "--screenshot" => {
                args.screenshot =
                    Some(it.next().ok_or("--screenshot 需要一个热键，例如 Alt+X")?);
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
            "--low-cpu" => args.low_cpu = true,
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

fn help_text() -> String {
    format!(
        r#"udp-duplex-audio client {}

用法：client [--server <IP[:端口]>] [选项]

选项：
  --server <地址>        服务器地址，端口默认 {DEFAULT_PORT}；也可由 config.cfg 的 ip_port 提供
  --input <名称子串>     麦克风采集设备，默认系统默认录音设备
  --output <名称子串>    远端声音的播放设备，默认系统默认播放设备
  --mute-mic <热键>      切换屏蔽麦克风发送（仍然发送静音包），默认 {DEFAULT_MUTE_MIC}
  --mute-speaker <热键>  切换屏蔽扬声器播放（仍然接收音频流），默认 {DEFAULT_MUTE_SPEAKER}
  --mute-sound <WAV>     麦克风屏蔽提示音文件（默认自动找 TS3 女声，找不到用内置提示音）
  --unmute-sound <WAV>   麦克风恢复提示音文件（同上）
  --screenshot <热键>    主屏幕截图快捷键，例如 Alt+X；未配置则不启用截图（无默认值）
  --buffer-ms <毫秒>     下行抖动缓冲，默认 {DEFAULT_BUFFER_MS}（20..500）
  --max-buffer-ms <毫秒> 下行最大积压，默认 500（100..2000）
  --connect-timeout-ms <毫秒> 握手超时，默认 {DEFAULT_CONNECT_TIMEOUT_MS}
  --stats                每 5 秒记录一次统计（在托盘“显示信息”窗口查看）
  --low-cpu              低 CPU 模式：每 20 ms 批量发送 4 个 5 ms 包（默认关闭）
  --list-devices         列出所有活动音频设备后退出
  -h, --help             显示本帮助
  -V, --version          显示版本

配置文件：
  程序会读取 client.exe 同目录的 config.cfg（只读；不存在也不会创建）：
    mute_mic=F9
    mute_speaker=F10
    ip_port=192.168.1.31:41000
    # 可选：自定义提示音（相对路径按 exe 所在目录解析）
    # mute_sound=sound_muted.wav
    # unmute_sound=sound_resumed.wav
    # 可选：主屏幕截图快捷键；不配置就没有截图功能
    # screenshot=Alt+X
  优先级：显式命令行参数 > config.cfg。
  热键未配置时默认 {DEFAULT_MUTE_MIC} / {DEFAULT_MUTE_SPEAKER}；screenshot 没有默认值；
  ip_port 必须由命令行 --server 或 config.cfg 提供，否则会报错提示。

说明：
  客户端以系统托盘方式运行，不显示控制台窗口。托盘图标右键可“显示信息”或“退出”。
  客户端不写任何文件（不保存、不缓存、不创建配置），只读取 config.cfg、hotkeys.txt、
  提示音 WAV 和网络/音频设备。提示音只在本地播放，不受扬声器屏蔽影响，也不会发送到服务器。
  剪贴板同步：自动把本机复制的文字/图像发送到服务器（事件驱动，仅 client → server）。
  屏幕截图：配置 screenshot 热键后，按快捷键截取主屏幕并写入剪贴板，同时播放截图提示音；
  截图只写入剪贴板，不写盘，随后由剪贴板同步发送给 server。
  远程热键：exe 同目录可选 hotkeys.txt（只读，不存在不会创建），每行一个热键，
  例如 Ctrl+Alt+P。client 注册后按键经 TCP 发给 server 注入本机全局热键。

示例：
  client --server 192.168.1.10:40000
  client 192.168.1.10 --mute-mic F9 --mute-speaker F10 --stats
  client --help"#,
        env!("CARGO_PKG_VERSION")
    )
}
