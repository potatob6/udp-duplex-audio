//! Windows WASAPI 设备访问：枚举、采集（含系统回环）、播放。
//!
//! 所有设备统一使用它的 **混音格式（mix format）** 打开，然后在本程序里转换到
//! 48 kHz 立体声 i16，或从 48 kHz 立体声 i16 转回设备格式。这样不依赖
//! `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`（回环采集下不保证可用），也能处理
//! 单声道麦克风、44.1 kHz 设备、5.1 声道等常见情况。

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wasapi::{
    AudioCaptureClient, AudioClient, AudioRenderClient, BufferFlags, DeviceEnumerator, Direction,
    Handle, SampleType, StreamMode, WasapiError, WaveFormat,
};

use crate::audio::{CaptureConverter, PcmFormat, PcmRing, RenderConverter, SampleKind};
use crate::log;
use crate::logerr;

/// 采集电平表：记录上次读取以来的峰值，用于 `--stats` 诊断“麦克风/系统声音有没有数据”。
#[derive(Default)]
pub struct CaptureMeter {
    peak: AtomicI32,
}

impl CaptureMeter {
    fn observe(&self, samples: &[i16]) {
        let peak = samples
            .iter()
            .map(|s| s.unsigned_abs() as i32)
            .max()
            .unwrap_or(0);
        self.peak.fetch_max(peak, Ordering::Relaxed);
    }

    /// 取出并清零峰值。
    pub fn take_peak(&self) -> i32 {
        self.peak.swap(0, Ordering::Relaxed)
    }
}

/// 把峰值格式化成 dBFS 文本。
pub fn peak_dbfs_text(peak: i32) -> String {
    if peak <= 0 {
        "静音".to_string()
    } else {
        let db = 20.0 * (peak as f32 / 32_768.0).log10();
        format!("{db:.1} dBFS")
    }
}

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub name: String,
    pub is_default: bool,
}

/// 初始化 COM（MTA）。每个使用 WASAPI 的线程都要调用一次。
pub fn init_com() -> Result<(), String> {
    if wasapi::initialize_mta().is_err() {
        return Err("COM(MTA) 初始化失败".to_string());
    }
    Ok(())
}

/// 枚举指定方向的**活动**设备（WASAPI 的 DeviceCollection 本身只返回活动设备）。
pub fn list_devices(direction: Direction) -> Result<Vec<DeviceInfo>, String> {
    init_com()?;
    let enumerator = DeviceEnumerator::new().map_err(|e| format!("创建设备枚举器失败：{e}"))?;
    let default_name = enumerator
        .get_default_device(direction)
        .ok()
        .and_then(|d| d.get_friendlyname().ok());
    let collection = enumerator
        .get_device_collection(direction)
        .map_err(|e| format!("枚举音频设备失败：{e}"))?;
    let count = collection
        .get_nbr_devices()
        .map_err(|e| format!("读取设备数量失败：{e}"))?;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let device = collection
            .get_device_at_index(i)
            .map_err(|e| format!("读取第 {i} 个设备失败：{e}"))?;
        let name = device
            .get_friendlyname()
            .unwrap_or_else(|_| "<无法读取设备名>".to_string());
        out.push(DeviceInfo {
            is_default: default_name.as_deref() == Some(name.as_str()),
            name,
        });
    }
    Ok(out)
}

pub fn default_device_name(direction: Direction) -> Result<String, String> {
    init_com()?;
    let enumerator = DeviceEnumerator::new().map_err(|e| format!("创建设备枚举器失败：{e}"))?;
    enumerator
        .get_default_device(direction)
        .map_err(|e| format!("没有默认{}设备：{e}", direction_label(direction)))?
        .get_friendlyname()
        .map_err(|e| format!("读取默认设备名失败：{e}"))
}

pub fn direction_label(direction: Direction) -> &'static str {
    match direction {
        Direction::Render => "播放",
        Direction::Capture => "采集",
    }
}

/// 在指定方向的设备里按名称子串查找唯一设备。
pub fn resolve_device(direction: Direction, needle: &str) -> Result<String, String> {
    let needle = needle.trim();
    if needle.is_empty() {
        return Err("设备名不能为空".to_string());
    }
    let devices = list_devices(direction)?;
    if devices.is_empty() {
        return Err(format!(
            "系统里没有活动的{}设备（检查声音设置 / 音频服务）",
            direction_label(direction)
        ));
    }
    let lower = needle.to_lowercase();
    let matches: Vec<&DeviceInfo> = devices
        .iter()
        .filter(|d| d.name.to_lowercase().contains(&lower))
        .collect();
    match matches.len() {
        0 => Err(format!(
            "找不到名称包含“{needle}”的{}设备。\n可用设备：\n{}",
            direction_label(direction),
            format_device_list(&devices)
        )),
        1 => Ok(matches[0].name.clone()),
        _ => Err(format!(
            "“{needle}”匹配到多个{}设备，请写得更具体：\n{}",
            direction_label(direction),
            matches
                .iter()
                .map(|d| format!("  - {}", d.name))
                .collect::<Vec<_>>()
                .join("\n")
        )),
    }
}

fn format_device_list(devices: &[DeviceInfo]) -> String {
    devices
        .iter()
        .map(|d| {
            format!(
                "  - {}{}",
                d.name,
                if d.is_default { "（默认）" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 虚拟声卡的播放端名称模式（优先级从高到低，全部小写匹配）。
const VIRTUAL_MIC_PATTERNS: &[&str] = &[
    "cable input",         // VB-Audio Virtual Cable
    "vb-audio virtual cable",
    "voicemeeter input",   // VoiceMeeter
    "voicemeeter vaio",
    "virtual audio cable", // VAC
    "virtual mic",
    "虚拟麦克风",
    "虚拟声卡",
];

/// 自动寻找虚拟麦克风对应的**播放**设备（例如 VB-Cable 的 “CABLE Input”）。
pub fn auto_virtual_mic() -> Result<String, String> {
    let devices = list_devices(Direction::Render)?;
    if devices.is_empty() {
        return Err("系统里没有活动的播放设备".to_string());
    }
    for pattern in VIRTUAL_MIC_PATTERNS {
        let matches: Vec<&DeviceInfo> = devices
            .iter()
            .filter(|d| d.name.to_lowercase().contains(pattern))
            .collect();
        if matches.is_empty() {
            continue;
        }
        if matches.len() > 1 {
            log!(
                "警告：模式“{pattern}”匹配到多个播放设备，选用第一个：{}",
                matches[0].name
            );
        }
        return Ok(matches[0].name.clone());
    }
    Err(format!(
        "没有找到虚拟麦克风设备。\n\
         请先安装虚拟声卡（推荐 VB-Cable：https://vb-audio.com/Cable/），\n\
         安装后把本程序的输出设备指定为 “CABLE Input”，\n\
         其它软件选择 “CABLE Output” 作为麦克风。\n\
         也可以用 --output <名称子串> 指定任意播放设备，或 --output default 使用默认播放设备。\n\
         当前播放设备：\n{}",
        format_device_list(&devices)
    ))
}

/// 判断设备名看起来是不是虚拟声卡的播放端。
pub fn looks_like_virtual_mic(name: &str) -> bool {
    let lower = name.to_lowercase();
    VIRTUAL_MIC_PATTERNS.iter().any(|p| lower.contains(p))
}

fn pcm_format_from_wave(wf: &WaveFormat) -> Result<PcmFormat, String> {
    let bits = wf.get_bitspersample();
    let sample_type = wf
        .get_subformat()
        .map_err(|e| format!("无法识别设备采样格式（{bits} bit）：{e}"))?;
    let kind = match (sample_type, bits) {
        (SampleType::Float, 32) => SampleKind::F32,
        (SampleType::Int, 16) => SampleKind::I16,
        (SampleType::Int, 24) => SampleKind::I24,
        (SampleType::Int, 32) => SampleKind::I32,
        _ => {
            return Err(format!(
                "暂不支持设备格式：{bits} bit / {sample_type:?}（仅支持 16/24/32-bit 整数与 32-bit 浮点）"
            ));
        }
    };
    Ok(PcmFormat {
        rate: wf.get_samplespersec(),
        channels: wf.get_nchannels(),
        kind,
    })
}

struct CaptureConn {
    _client: AudioClient,
    capture: AudioCaptureClient,
    event: Handle,
    format: PcmFormat,
    block_align: usize,
    converter: CaptureConverter,
}

fn open_capture(name: &str, loopback: bool) -> Result<CaptureConn, String> {
    init_com()?;
    let endpoint_dir = if loopback {
        Direction::Render
    } else {
        Direction::Capture
    };
    let enumerator = DeviceEnumerator::new().map_err(|e| format!("创建设备枚举器失败：{e}"))?;
    let collection = enumerator
        .get_device_collection(endpoint_dir)
        .map_err(|e| format!("枚举设备失败：{e}"))?;
    let device = collection
        .get_device_with_name(name)
        .map_err(|e| format!("找不到采集设备“{name}”：{e}"))?;
    let mut client = device
        .get_iaudioclient()
        .map_err(|e| format!("打开采集设备“{name}”失败：{e}"))?;
    let wave_format = client
        .get_mixformat()
        .map_err(|e| format!("读取设备混音格式失败：{e}"))?;
    let format = pcm_format_from_wave(&wave_format)?;
    let (default_period, min_period) = client
        .get_device_period()
        .map_err(|e| format!("读取设备周期失败：{e}"))?;
    let buffer_duration = if default_period > 0 {
        default_period
    } else {
        min_period.max(10 * 10_000)
    };
    let mode = StreamMode::EventsShared {
        autoconvert: false,
        buffer_duration_hns: buffer_duration,
    };
    client
        .initialize_client(&wave_format, Direction::Capture, mode, None)
        .map_err(|e| format!("初始化采集流失败：{e}"))?;
    let event = client
        .set_get_eventhandle()
        .map_err(|e| format!("创建采集事件失败：{e}"))?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|e| format!("获取采集客户端失败：{e}"))?;
    client
        .start_stream()
        .map_err(|e| format!("启动采集流失败：{e}"))?;

    Ok(CaptureConn {
        _client: client,
        capture,
        event,
        format,
        block_align: format.block_align(),
        converter: CaptureConverter::new(format),
    })
}

/// 采集线程：设备打开失败或运行中断开时，每 2 秒重试。
/// 没有数据时发送端会自动补静音，主程序不受影响。
/// 返回的电平表可用于诊断采集是否真的有声音。
pub fn spawn_capture(name: String, loopback: bool, sink: Arc<Mutex<PcmRing>>) -> Arc<CaptureMeter> {
    spawn_capture_with(name, loopback, sink, false, None)
}

/// 采集默认播放设备的回环，并在 Windows 默认播放设备切换时自动重建采集。
///
/// `avoid` 通常是虚拟麦克风输出设备（如 CABLE Input）。如果默认播放设备切换到它，
/// 继续跟随会把客户端麦克风再采集回传，因此会保留当前设备并记录警告。
pub fn spawn_capture_following_default(
    initial: String,
    sink: Arc<Mutex<PcmRing>>,
    avoid: Option<String>,
) -> Arc<CaptureMeter> {
    spawn_capture_with(initial, true, sink, true, avoid)
}

fn spawn_capture_with(
    name: String,
    loopback: bool,
    sink: Arc<Mutex<PcmRing>>,
    follow_default: bool,
    avoid: Option<String>,
) -> Arc<CaptureMeter> {
    let meter = Arc::new(CaptureMeter::default());
    let meter_for_thread = meter.clone();
    let _ = thread::Builder::new()
        .name("udp-audio-capture".to_string())
        .spawn(move || {
            capture_loop(
                name,
                loopback,
                sink,
                meter_for_thread,
                follow_default,
                avoid,
            )
        });
    meter
}

fn capture_loop(
    mut name: String,
    loopback: bool,
    sink: Arc<Mutex<PcmRing>>,
    meter: Arc<CaptureMeter>,
    follow_default: bool,
    avoid: Option<String>,
) {
    let mut last_error = String::new();
    loop {
        match capture_once(
            &name,
            loopback,
            &sink,
            &meter,
            follow_default,
            avoid.as_deref(),
        ) {
            Ok(Some(new_name)) => {
                log!("默认播放设备已切换：{name} -> {new_name}，正在重建系统声音回环采集");
                name = new_name;
                sink.lock().expect("采集环形缓冲锁中毒").clear();
                last_error.clear();
                // 不等待 2 秒，立即打开新设备。
                continue;
            }
            Ok(None) => return,
            Err(err) => {
                if err != last_error {
                    logerr!("采集不可用（2 秒后重试）：{err}");
                    last_error = err;
                }
            }
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn capture_once(
    name: &str,
    loopback: bool,
    sink: &Arc<Mutex<PcmRing>>,
    meter: &CaptureMeter,
    follow_default: bool,
    avoid: Option<&str>,
) -> Result<Option<String>, String> {
    // 打开设备前先确认默认设备没有变化，避免先打开旧设备再立即重建。
    if follow_default {
        if let Ok(current) = default_device_name(Direction::Render) {
            if !current.eq_ignore_ascii_case(name) {
                match avoid {
                    Some(avoid) if current.eq_ignore_ascii_case(avoid) => {
                        logerr!(
                            "默认播放设备切换到虚拟麦克风输出“{current}”，\
                             为避免回授继续使用“{name}”；请把默认播放设备设为扬声器。"
                        );
                    }
                    _ => return Ok(Some(current)),
                }
            }
        }
    }

    let mut conn = open_capture(name, loopback)?;
    log!(
        "已打开{}设备：{}（{} Hz / {} 声道 / {}）",
        if loopback { "系统回环采集" } else { "麦克风采集" },
        name,
        conn.format.rate,
        conn.format.channels,
        conn.format.kind.describe()
    );

    let mut raw: Vec<u8> = Vec::new();
    let mut net: Vec<i16> = Vec::new();
    let mut next_default_check = Instant::now() + Duration::from_secs(1);
    let mut last_avoid_warning: Option<String> = None;
    let mut last_default_error = String::new();
    loop {
        let timed_out = match conn.event.wait_for_event(200) {
            Ok(()) => false,
            Err(WasapiError::EventTimeout) => true,
            Err(err) => return Err(format!("等待采集事件失败：{err}")),
        };

        if follow_default && Instant::now() >= next_default_check {
            next_default_check = Instant::now() + Duration::from_secs(1);
            match default_device_name(Direction::Render) {
                Ok(current) if !current.eq_ignore_ascii_case(name) => {
                    match avoid {
                        Some(avoid) if current.eq_ignore_ascii_case(avoid) => {
                            if last_avoid_warning.as_deref() != Some(current.as_str()) {
                                logerr!(
                                    "默认播放设备切换到虚拟麦克风输出“{current}”，\
                                     为避免回授继续使用“{name}”；请把默认播放设备设为扬声器。"
                                );
                                last_avoid_warning = Some(current);
                            }
                        }
                        _ => return Ok(Some(current)),
                    }
                }
                Ok(_) => {
                    last_avoid_warning = None;
                    last_default_error.clear();
                }
                Err(err) => {
                    if err != last_default_error {
                        logerr!("检查默认播放设备失败：{err}");
                        last_default_error = err;
                    }
                }
            }
        }

        if timed_out {
            continue;
        }

        loop {
            let frames = match conn.capture.get_next_packet_size() {
                Ok(Some(n)) => n,
                Ok(None) => 0,
                Err(err) => return Err(format!("读取采集包大小失败：{err}")),
            };
            if frames == 0 {
                break;
            }
            let need = frames as usize * conn.block_align;
            if raw.len() < need {
                raw.resize(need, 0);
            }
            let (got, _info) = conn
                .capture
                .read_from_device(&mut raw[..need])
                .map_err(|e| format!("读取采集数据失败：{e}"))?;
            if got == 0 {
                break;
            }
            conn.converter
                .convert(&raw[..got as usize * conn.block_align], got as usize, &mut net);
            if !net.is_empty() {
                meter.observe(&net);
                sink.lock().expect("采集环形缓冲锁中毒").push(&net);
            }
        }
    }
}

struct RenderConn {
    client: AudioClient,
    render: AudioRenderClient,
    event: Handle,
    format: PcmFormat,
    block_align: usize,
    converter: RenderConverter,
}

fn open_render(name: &str) -> Result<RenderConn, String> {
    init_com()?;
    let enumerator = DeviceEnumerator::new().map_err(|e| format!("创建设备枚举器失败：{e}"))?;
    let collection = enumerator
        .get_device_collection(Direction::Render)
        .map_err(|e| format!("枚举播放设备失败：{e}"))?;
    let device = collection
        .get_device_with_name(name)
        .map_err(|e| format!("找不到播放设备“{name}”：{e}"))?;
    let mut client = device
        .get_iaudioclient()
        .map_err(|e| format!("打开播放设备“{name}”失败：{e}"))?;
    let wave_format = client
        .get_mixformat()
        .map_err(|e| format!("读取设备混音格式失败：{e}"))?;
    let format = pcm_format_from_wave(&wave_format)?;
    let (default_period, min_period) = client
        .get_device_period()
        .map_err(|e| format!("读取设备周期失败：{e}"))?;
    let buffer_duration = if default_period > 0 {
        default_period
    } else {
        min_period.max(10 * 10_000)
    };
    let mode = StreamMode::EventsShared {
        autoconvert: false,
        buffer_duration_hns: buffer_duration,
    };
    client
        .initialize_client(&wave_format, Direction::Render, mode, None)
        .map_err(|e| format!("初始化播放流失败：{e}"))?;
    let event = client
        .set_get_eventhandle()
        .map_err(|e| format!("创建播放事件失败：{e}"))?;
    let render = client
        .get_audiorenderclient()
        .map_err(|e| format!("获取播放客户端失败：{e}"))?;

    let block_align = format.block_align();
    // 启动前先把整个缓冲填成静音，避免设备刚启动时播放未初始化的内存。
    let space = client
        .get_available_space_in_frames()
        .map_err(|e| format!("读取播放缓冲空间失败：{e}"))? as usize;
    if space > 0 {
        let silence = vec![0u8; space * block_align];
        render
            .write_to_device(&silence, Some(BufferFlags::new(0x2)))
            .map_err(|e| format!("预填充播放缓冲失败：{e}"))?;
    }
    client
        .start_stream()
        .map_err(|e| format!("启动播放流失败：{e}"))?;

    Ok(RenderConn {
        client,
        render,
        event,
        format,
        block_align,
        converter: RenderConverter::new(format),
    })
}

/// 播放线程：从 `source` 按设备节奏取 48 kHz 立体声 i16 并播放。
/// `source(frames, out)` 必须把 `out` 填成恰好 `frames * 2` 个 i16（没有数据时补零）。
pub fn spawn_render<S>(name: String, mut source: S)
where
    S: FnMut(usize, &mut Vec<i16>) + Send + 'static,
{
    let _ = thread::Builder::new()
        .name("udp-audio-render".to_string())
        .spawn(move || render_loop(&name, &mut source));
}

fn render_loop<S>(name: &str, source: &mut S)
where
    S: FnMut(usize, &mut Vec<i16>),
{
    let mut last_error = String::new();
    loop {
        match render_once(name, source) {
            Ok(()) => {}
            Err(err) => {
                if err != last_error {
                    logerr!("播放不可用（2 秒后重试）：{err}");
                    last_error = err;
                }
            }
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn render_once<S>(name: &str, source: &mut S) -> Result<(), String>
where
    S: FnMut(usize, &mut Vec<i16>),
{
    let mut conn = open_render(name)?;
    log!(
        "已打开播放设备：{}（{} Hz / {} 声道 / {}）",
        name,
        conn.format.rate,
        conn.format.channels,
        conn.format.kind.describe()
    );

    let mut net: Vec<i16> = Vec::new();
    let mut out: Vec<u8> = Vec::new();
    loop {
        match conn.event.wait_for_event(200) {
            Ok(()) => {}
            Err(WasapiError::EventTimeout) => continue,
            Err(err) => return Err(format!("等待播放事件失败：{err}")),
        }

        let frames = conn
            .client
            .get_available_space_in_frames()
            .map_err(|e| format!("读取播放缓冲空间失败：{e}"))? as usize;
        if frames == 0 {
            continue;
        }

        let input_frames = conn.converter.input_frames_for(frames);
        source(input_frames, &mut net);
        conn.converter.convert(&net, frames, &mut out);
        debug_assert_eq!(out.len(), frames * conn.block_align);
        conn.render
            .write_to_device(&out, None)
            .map_err(|e| format!("写入播放数据失败：{e}"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direction_labels() {
        assert_eq!(direction_label(Direction::Render), "播放");
        assert_eq!(direction_label(Direction::Capture), "采集");
    }

    #[test]
    fn virtual_mic_name_detection() {
        assert!(looks_like_virtual_mic("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(looks_like_virtual_mic("VoiceMeeter Input"));
        assert!(!looks_like_virtual_mic("扬声器 (Realtek)"));
    }
}
