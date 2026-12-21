//! 麦克风静音/恢复提示音。
//!
//! - 优先使用用户通过命令行/配置指定的 WAV；
//! - 其次自动查找本机 TeamSpeak 3 安装目录里的女声包
//!   （`sound/default_female/sound_muted.wav`、`sound_resumed.wav`）；
//! - 都找不到时使用程序内置的两段短提示音，保证功能可用。
//!
//! **不打包、不复制 TeamSpeak 3 的音频文件**（版权归 TeamSpeak Systems）；
//! 只在本机存在 TS3 时按只读方式使用它的 WAV。提示音只在本地播放，
//! 不会进入上行音频流，也不会写磁盘。

use std::path::{Path, PathBuf};

use crate::audio::StreamResampler;
use crate::logerr;

const SAMPLE_RATE: u32 = 48_000;
const MAX_WAV_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROMPT_SECONDS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Mute,
    Unmute,
    Screenshot,
}

pub struct PromptPlayer {
    mute: Vec<i16>,
    unmute: Vec<i16>,
    screenshot: Vec<i16>,
    active: Option<PromptKind>,
    cursor: usize,
}

impl PromptPlayer {
    pub fn new(mute: Vec<i16>, unmute: Vec<i16>) -> Self {
        Self {
            mute,
            unmute,
            screenshot: built_in_screenshot(),
            active: None,
            cursor: 0,
        }
    }

    pub fn trigger(&mut self, kind: PromptKind) {
        self.active = Some(kind);
        self.cursor = 0;
    }

    /// 把当前提示音混入 48 kHz 立体声 i16 输出（饱和相加）。
    pub fn mix(&mut self, out: &mut [i16]) {
        let Some(kind) = self.active else {
            return;
        };
        let len = match kind {
            PromptKind::Mute => self.mute.len(),
            PromptKind::Unmute => self.unmute.len(),
            PromptKind::Screenshot => self.screenshot.len(),
        };
        if len == 0 || self.cursor >= len {
            self.active = None;
            self.cursor = 0;
            return;
        }
        let n = (len - self.cursor).min(out.len());
        for i in 0..n {
            let sample = match kind {
                PromptKind::Mute => self.mute[self.cursor + i],
                PromptKind::Unmute => self.unmute[self.cursor + i],
                PromptKind::Screenshot => self.screenshot[self.cursor + i],
            };
            out[i] = out[i].saturating_add(sample);
        }
        self.cursor += n;
        if self.cursor >= len {
            self.active = None;
            self.cursor = 0;
        }
    }
}

/// 生成最终播放数据：先处理扬声器屏蔽，再混入提示音。
///
/// 提示音是本地操作反馈，**必须放在扬声器静音之后**，这样屏蔽扬声器时
/// 开关麦克风仍然能听到提示音。
pub fn apply_to_output(out: &mut [i16], mute_speaker: bool, player: &mut PromptPlayer) {
    if mute_speaker {
        out.fill(0);
    }
    player.mix(out);
}

pub struct LoadedPrompts {
    pub player: PromptPlayer,
    pub mute_source: String,
    pub unmute_source: String,
}

/// 加载提示音；显式指定的文件无效时报错，自动探测的 TS3 文件无效时回退到内置提示音。
pub fn load(explicit_mute: Option<&Path>, explicit_unmute: Option<&Path>) -> Result<LoadedPrompts, String> {
    let ts3 = find_ts3_sounds();

    let (mute_path, mute_source) = if let Some(path) = explicit_mute {
        (
            Some(path.to_path_buf()),
            format!("指定文件 {}", path.display()),
        )
    } else if let Some((mute, _)) = &ts3 {
        (
            Some(mute.clone()),
            format!("TeamSpeak 3 女声 {}", mute.display()),
        )
    } else {
        (None, "内置提示音".to_string())
    };

    let (unmute_path, unmute_source) = if let Some(path) = explicit_unmute {
        (
            Some(path.to_path_buf()),
            format!("指定文件 {}", path.display()),
        )
    } else if let Some((_, unmute)) = &ts3 {
        (
            Some(unmute.clone()),
            format!("TeamSpeak 3 女声 {}", unmute.display()),
        )
    } else {
        (None, "内置提示音".to_string())
    };

    let mute = load_one(mute_path.as_deref(), true, explicit_mute.is_some())?;
    let unmute = load_one(unmute_path.as_deref(), false, explicit_unmute.is_some())?;

    Ok(LoadedPrompts {
        player: PromptPlayer::new(mute, unmute),
        mute_source,
        unmute_source,
    })
}

fn load_one(path: Option<&Path>, is_mute: bool, explicit: bool) -> Result<Vec<i16>, String> {
    let Some(path) = path else {
        return Ok(if is_mute {
            built_in_mute()
        } else {
            built_in_unmute()
        });
    };
    match load_wav(path) {
        Ok(samples) => Ok(samples),
        Err(err) if explicit => Err(format!("提示音 {} 无效：{err}", path.display())),
        Err(err) => {
            logerr!("自动探测的提示音 {} 无效（{err}），改用内置提示音", path.display());
            Ok(if is_mute {
                built_in_mute()
            } else {
                built_in_unmute()
            })
        }
    }
}

/// 查找本机 TeamSpeak 3 女声提示音，返回 `(mute, unmute)` 两个文件。
pub fn find_ts3_sounds() -> Option<(PathBuf, PathBuf)> {
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            bases.push(dir.to_path_buf());
        }
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(dir) = std::env::var_os(var) {
            bases.push(PathBuf::from(dir).join("TeamSpeak 3 Client").join("sound"));
        }
    }
    if let Some(dir) = std::env::var_os("APPDATA") {
        bases.push(PathBuf::from(dir).join("TS3Client").join("sound"));
    }

    for base in bases {
        // 用户把两个 WAV 放在 client.exe 同目录也可以直接用。
        for (mute_name, unmute_name) in [
            ("sound_muted.wav", "sound_resumed.wav"),
            ("mute.wav", "unmute.wav"),
        ] {
            let mute = base.join(mute_name);
            let unmute = base.join(unmute_name);
            if mute.is_file() && unmute.is_file() {
                return Some((mute, unmute));
            }
        }
        // TS3 的声音包目录：优先女声，其次默认包。
        for pack in ["default_female", "default", "default_speech"] {
            let mute = base.join(pack).join("sound_muted.wav");
            let unmute = base.join(pack).join("sound_resumed.wav");
            if mute.is_file() && unmute.is_file() {
                return Some((mute, unmute));
            }
        }
    }
    None
}

fn load_wav(path: &Path) -> Result<Vec<i16>, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_WAV_BYTES as u64 {
        return Err(format!("文件过大（{} 字节）", meta.len()));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_WAV_BYTES {
        return Err(format!("文件过大（{} 字节）", bytes.len()));
    }
    decode_wav(&bytes)
}

/// 解码 PCM/浮点 WAV 为 48 kHz 立体声 i16。
pub fn decode_wav(bytes: &[u8]) -> Result<Vec<i16>, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("不是 RIFF/WAVE 文件".to_string());
    }

    let mut format = None;
    let mut data: Option<&[u8]> = None;
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + size > bytes.len() {
            return Err("WAV 块长度越界".to_string());
        }
        let chunk = &bytes[pos..pos + size];
        if id == b"fmt " {
            format = Some(parse_format(chunk)?);
        } else if id == b"data" {
            data = Some(chunk);
        }
        pos += size + (size & 1);
    }

    let format = format.ok_or("WAV 缺少 fmt 块")?;
    let data = data.ok_or("WAV 缺少 data 块")?;
    decode_samples(&format, data)
}

struct WavFormat {
    tag: u16,
    channels: u16,
    rate: u32,
    bits: u16,
}

fn parse_format(chunk: &[u8]) -> Result<WavFormat, String> {
    if chunk.len() < 16 {
        return Err("fmt 块太短".to_string());
    }
    let mut tag = u16::from_le_bytes([chunk[0], chunk[1]]);
    let channels = u16::from_le_bytes([chunk[2], chunk[3]]);
    let rate = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
    let bits = u16::from_le_bytes([chunk[14], chunk[15]]);
    if tag == 0xFFFE {
        if chunk.len() < 40 {
            return Err("WAVEFORMATEXTENSIBLE 块太短".to_string());
        }
        tag = u16::from_le_bytes([chunk[24], chunk[25]]);
    }
    if channels == 0 || channels > 8 {
        return Err(format!("不支持的声道数：{channels}"));
    }
    if rate == 0 {
        return Err("采样率为 0".to_string());
    }
    if !matches!((tag, bits), (1, 8 | 16 | 24 | 32) | (3, 32 | 64)) {
        return Err(format!("不支持的 WAV 格式：tag={tag}, {bits} bit"));
    }
    Ok(WavFormat {
        tag,
        channels,
        rate,
        bits,
    })
}

fn decode_samples(format: &WavFormat, data: &[u8]) -> Result<Vec<i16>, String> {
    let bytes_per_sample = (format.bits / 8) as usize;
    let block = format.channels as usize * bytes_per_sample;
    if block == 0 {
        return Err("无效的 WAV 块对齐".to_string());
    }
    let max_frames = (format.rate as usize)
        .saturating_mul(MAX_PROMPT_SECONDS)
        .max(1);
    let frames = (data.len() / block).min(max_frames);

    let mut stereo: Vec<[f32; 2]> = Vec::with_capacity(frames);
    for f in 0..frames {
        let base = f * block;
        let left = sample_at(&data[base..], format.tag, format.bits);
        let right = if format.channels > 1 {
            sample_at(&data[base + bytes_per_sample..], format.tag, format.bits)
        } else {
            left
        };
        stereo.push([left, right]);
    }
    if stereo.is_empty() {
        return Err("WAV 没有音频数据".to_string());
    }

    let resampled: Vec<[f32; 2]> = if format.rate == SAMPLE_RATE {
        stereo
    } else {
        let mut resampler = StreamResampler::new(format.rate, SAMPLE_RATE)
            .ok_or_else(|| "无法创建重采样器".to_string())?;
        resampler.push(&stereo);
        let mut out = Vec::new();
        resampler.pull_available(&mut out);
        out
    };
    if resampled.is_empty() {
        return Err("重采样后没有音频数据".to_string());
    }

    let mut pcm = Vec::with_capacity(resampled.len() * 2);
    for frame in resampled {
        for channel in frame {
            let v = (channel.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            pcm.push(v);
        }
    }
    Ok(pcm)
}

fn sample_at(data: &[u8], tag: u16, bits: u16) -> f32 {
    match (tag, bits) {
        (1, 8) => (data[0] as f32 - 128.0) / 128.0,
        (1, 16) => i16::from_le_bytes([data[0], data[1]]) as f32 / 32_768.0,
        (1, 24) => {
            let raw = u32::from_le_bytes([data[0], data[1], data[2], 0]);
            let v = ((raw << 8) as i32) >> 8;
            v as f32 / 8_388_608.0
        }
        (1, 32) => {
            i32::from_le_bytes([data[0], data[1], data[2], data[3]]) as f32 / 2_147_483_648.0
        }
        (3, 32) => f32::from_le_bytes([data[0], data[1], data[2], data[3]]),
        (3, 64) => {
            f64::from_le_bytes([
                data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
            ]) as f32
        }
        _ => 0.0,
    }
}

fn built_in_mute() -> Vec<i16> {
    tones(&[(880.0, 90), (660.0, 130)])
}

fn built_in_unmute() -> Vec<i16> {
    tones(&[(660.0, 90), (880.0, 130)])
}

/// 截图提示音：单音、比静音/恢复提示音短，避免与两者重复。
fn built_in_screenshot() -> Vec<i16> {
    tones(&[(1320.0, 80)])
}

fn tones(notes: &[(f32, u32)]) -> Vec<i16> {
    let mut out = Vec::new();
    let mut phase = 0.0f32;
    let amplitude = 0.22f32;
    for &(freq, ms) in notes {
        let samples = (SAMPLE_RATE as u64 * ms as u64 / 1000) as usize;
        let fade = ((SAMPLE_RATE as f32 * 0.005) as usize).min(samples / 4).max(1);
        for i in 0..samples {
            let envelope = if i < fade {
                i as f32 / fade as f32
            } else if i + fade >= samples {
                (samples - i) as f32 / fade as f32
            } else {
                1.0
            };
            let value = (phase.sin() * amplitude * envelope * 32_767.0) as i16;
            out.push(value);
            out.push(value);
            phase += std::f32::consts::TAU * freq / SAMPLE_RATE as f32;
            if phase > std::f32::consts::TAU {
                phase -= std::f32::consts::TAU;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_prompts_are_nonempty_and_different() {
        let mute = built_in_mute();
        let unmute = built_in_unmute();
        let screenshot = built_in_screenshot();
        assert!(!mute.is_empty());
        assert_eq!(mute.len(), unmute.len());
        assert_ne!(mute, unmute);
        assert!(!screenshot.is_empty());
        assert_ne!(mute, screenshot);
        assert_ne!(unmute, screenshot);
        assert!(screenshot.len() < mute.len());
        assert!(mute.iter().any(|s| *s != 0));
    }

    #[test]
    fn player_mixes_and_finishes() {
        let mut player = PromptPlayer::new(vec![1000; 4], vec![2000; 4]);
        let mut out = vec![10i16; 4];
        player.trigger(PromptKind::Mute);
        player.mix(&mut out);
        assert_eq!(out, vec![1010, 1010, 1010, 1010]);
        let mut out2 = vec![0i16; 4];
        player.mix(&mut out2);
        assert_eq!(out2, vec![0; 4], "提示音播放完应停止混音");
    }

    #[test]
    fn prompt_is_audible_even_when_speaker_is_muted() {
        let mut player = PromptPlayer::new(vec![1000; 4], vec![2000; 4]);
        player.trigger(PromptKind::Mute);
        let mut out = vec![5000i16; 4];

        apply_to_output(&mut out, true, &mut player);

        // 远端音频被清零，但提示音仍然被混入。
        assert_eq!(out, vec![1000, 1000, 1000, 1000]);
    }

    #[test]
    fn remote_audio_is_zeroed_when_speaker_muted() {
        let mut player = PromptPlayer::new(vec![0; 4], vec![0; 4]);
        let mut out = vec![5000i16; 4];
        apply_to_output(&mut out, true, &mut player);
        assert_eq!(out, vec![0; 4]);
    }

    #[test]
    fn decodes_16bit_mono_wav_and_resamples() {
        let data = vec![0u8; 800]; // 400 帧 16-bit 单声道，8 kHz
        let wav = make_wav(1, 8000, 16, 1, &data);
        let pcm = decode_wav(&wav).unwrap();
        assert!(!pcm.is_empty());
        assert_eq!(pcm.len() % 2, 0);
    }

    #[test]
    fn decodes_16bit_stereo_wav_at_48k() {
        let mut data = Vec::new();
        for (l, r) in [(1000i16, -1000i16), (2000, -2000)] {
            data.extend_from_slice(&l.to_le_bytes());
            data.extend_from_slice(&r.to_le_bytes());
        }
        let wav = make_wav(1, 48_000, 16, 2, &data);
        let pcm = decode_wav(&wav).unwrap();
        assert_eq!(pcm.len(), 4);
        assert_eq!(pcm[0], 1000);
        assert_eq!(pcm[1], -1000);
    }

    #[test]
    fn rejects_non_wav() {
        assert!(decode_wav(b"not a wav").is_err());
        assert!(decode_wav(b"").is_err());
    }

    fn make_wav(tag: u16, rate: u32, bits: u16, channels: u16, data: &[u8]) -> Vec<u8> {
        let block = channels * bits / 8;
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&tag.to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&(rate * block as u32).to_le_bytes());
        fmt.extend_from_slice(&block.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }
}
