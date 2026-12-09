//! PCM 格式、采样率转换，以及采集→发送用的环形缓冲。
//!
//! 网络格式固定为 [`crate::protocol::SAMPLE_RATE`] / 立体声 / i16。设备混音格式
//! 可能是 f32 / i16 / i32 / 24-bit、单声道或多声道、44.1 kHz 或 48 kHz，
//! 这里统一做转换：
//!
//! - 采集：设备格式 → 立体声 f32 →（必要时线性重采样）→ 48 kHz i16；
//! - 播放：48 kHz i16 →（必要时线性重采样）→ 设备声道/采样格式。
//!
//! 线性重采样只用于设备采样率不是 48 kHz 的兜底场景；绝大多数 Windows
//! 共享模式设备都是 48 kHz，此时完全不重采样。

use std::collections::VecDeque;

use crate::protocol::{CHANNELS, SAMPLE_RATE};

/// 设备/网络 PCM 的采样格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    I16,
    I24,
    I32,
    F32,
}

impl SampleKind {
    pub fn bytes(self) -> usize {
        match self {
            SampleKind::I16 => 2,
            SampleKind::I24 => 3,
            SampleKind::I32 | SampleKind::F32 => 4,
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            SampleKind::I16 => "16-bit 整数",
            SampleKind::I24 => "24-bit 整数",
            SampleKind::I32 => "32-bit 整数",
            SampleKind::F32 => "32-bit 浮点",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u16,
    pub kind: SampleKind,
}

impl PcmFormat {
    pub const NET: Self = Self {
        rate: SAMPLE_RATE,
        channels: CHANNELS,
        kind: SampleKind::I16,
    };

    pub fn block_align(self) -> usize {
        self.channels as usize * self.kind.bytes()
    }
}

/// 采集线程写、发送线程读的交错 i16 环形缓冲。
pub struct PcmRing {
    buf: VecDeque<i16>,
    cap: usize,
}

impl PcmRing {
    pub fn new(cap_samples: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap_samples.min(96_000 * 2)),
            cap: cap_samples,
        }
    }

    pub fn push(&mut self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        self.buf.extend(samples.iter().copied());
        if self.buf.len() > self.cap {
            let drop = self.buf.len() - self.cap;
            self.buf.drain(..drop);
        }
    }

    /// 取最多 `want` 个采样，返回实际取到的数量；不足部分由调用方补静音。
    pub fn take(&mut self, want: usize, out: &mut Vec<i16>) -> usize {
        out.clear();
        let n = want.min(self.buf.len());
        out.extend(self.buf.drain(..n));
        n
    }

    pub fn trim_to(&mut self, keep: usize) {
        if self.buf.len() > keep {
            let drop = self.buf.len() - keep;
            self.buf.drain(..drop);
        }
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// 线性插值重采样器，维护跨回调的相位与样本。
pub struct StreamResampler {
    /// 每个输出帧对应的输入帧数。
    step: f64,
    /// 当前读取位置（相对于 `buf` 头部，单位：输入帧）。
    pos: f64,
    buf: VecDeque<[f32; 2]>,
}

impl StreamResampler {
    /// 输入输出采样率相同时返回 `None`。
    pub fn new(in_rate: u32, out_rate: u32) -> Option<Self> {
        if in_rate == out_rate || in_rate == 0 || out_rate == 0 {
            return None;
        }
        Some(Self {
            step: in_rate as f64 / out_rate as f64,
            pos: 0.0,
            buf: VecDeque::new(),
        })
    }

    pub fn push(&mut self, frames: &[[f32; 2]]) {
        self.buf.extend(frames.iter().copied());
    }

    fn interpolate(&self) -> [f32; 2] {
        let i = self.pos.floor().max(0.0) as usize;
        let a = *self.buf.get(i).unwrap_or(&[0.0, 0.0]);
        let b = *self.buf.get(i + 1).unwrap_or(&a);
        let frac = (self.pos - i as f64) as f32;
        [
            a[0] + (b[0] - a[0]) * frac,
            a[1] + (b[1] - a[1]) * frac,
        ]
    }

    fn drain_consumed(&mut self) {
        while self.pos >= 1.0 && !self.buf.is_empty() {
            self.buf.pop_front();
            self.pos -= 1.0;
        }
    }

    /// 为了生成 `out_frames` 个输出帧，当前还缺多少个输入帧。
    ///
    /// 注意这里返回“缺多少”而不是“总共要多少”：调用方只需向上游取这么多，
    /// 已有缓存会继续复用，因此不会每个回调都多消费固定几帧而造成长期漂移。
    pub fn input_frames_needed(&self, out_frames: usize) -> usize {
        if out_frames == 0 {
            return 0;
        }
        let last_pos = self.pos + (out_frames - 1) as f64 * self.step;
        let required = last_pos.floor() as usize + 2;
        required.saturating_sub(self.buf.len())
    }

    /// 生成恰好 `frames` 个输出帧；输入不足时用静音补齐。
    pub fn pull(&mut self, frames: usize, out: &mut Vec<[f32; 2]>) {
        out.clear();
        out.reserve(frames);
        for _ in 0..frames {
            while (self.buf.len() as f64) <= self.pos + 1.0 {
                self.buf.push_back([0.0, 0.0]);
            }
            out.push(self.interpolate());
            self.pos += self.step;
            self.drain_consumed();
        }
    }

    /// 把当前输入能产生的输出全部取出（用于采集侧，不需要固定帧数）。
    pub fn pull_available(&mut self, out: &mut Vec<[f32; 2]>) {
        out.clear();
        while (self.buf.len() as f64) > self.pos {
            out.push(self.interpolate());
            self.pos += self.step;
            self.drain_consumed();
        }
    }
}

fn decode_sample(bytes: &[u8], kind: SampleKind) -> f32 {
    match kind {
        SampleKind::I16 => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32_768.0,
        SampleKind::I24 => {
            let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]);
            let v = ((raw << 8) as i32) >> 8;
            v as f32 / 8_388_608.0
        }
        SampleKind::I32 => i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
            / 2_147_483_648.0,
        SampleKind::F32 => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
    }
}

fn encode_sample(sample: f32, kind: SampleKind, out: &mut [u8]) {
    let s = sample.clamp(-1.0, 1.0);
    match kind {
        SampleKind::I16 => {
            let v = (s * 32_767.0).round() as i16;
            out[0..2].copy_from_slice(&v.to_le_bytes());
        }
        SampleKind::I24 => {
            let v = (s * 8_388_607.0).round() as i32;
            let b = v.to_le_bytes();
            out[0..3].copy_from_slice(&b[..3]);
        }
        SampleKind::I32 => {
            let v = (s * 2_147_483_647.0).round() as i32;
            out[0..4].copy_from_slice(&v.to_le_bytes());
        }
        SampleKind::F32 => {
            out[0..4].copy_from_slice(&s.to_le_bytes());
        }
    }
}

fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

/// 采集侧转换：设备原始字节 → 48 kHz 立体声 i16。
pub struct CaptureConverter {
    format: PcmFormat,
    resampler: Option<StreamResampler>,
    stereo: Vec<[f32; 2]>,
    resampled: Vec<[f32; 2]>,
}

impl CaptureConverter {
    pub fn new(format: PcmFormat) -> Self {
        Self {
            resampler: StreamResampler::new(format.rate, SAMPLE_RATE),
            format,
            stereo: Vec::new(),
            resampled: Vec::new(),
        }
    }

    /// `data` 可以比 `frames * block_align` 长，多余部分忽略。
    pub fn convert(&mut self, data: &[u8], frames: usize, out: &mut Vec<i16>) {
        let block = self.format.block_align();
        let frames = if block == 0 {
            0
        } else {
            frames.min(data.len() / block)
        };
        let channels = self.format.channels.max(1) as usize;
        let bytes_per_sample = self.format.kind.bytes();

        self.stereo.clear();
        self.stereo.reserve(frames);
        for f in 0..frames {
            let base = f * block;
            let left = decode_sample(
                &data[base..base + bytes_per_sample],
                self.format.kind,
            );
            let right = if channels > 1 {
                let offset = base + bytes_per_sample;
                decode_sample(
                    &data[offset..offset + bytes_per_sample],
                    self.format.kind,
                )
            } else {
                left
            };
            self.stereo.push([left, right]);
        }

        let source: &[[f32; 2]] = if let Some(resampler) = &mut self.resampler {
            resampler.push(&self.stereo);
            resampler.pull_available(&mut self.resampled);
            &self.resampled
        } else {
            &self.stereo
        };

        out.clear();
        out.reserve(source.len() * 2);
        for frame in source {
            out.push(to_i16(frame[0]));
            out.push(to_i16(frame[1]));
        }
    }
}

/// 播放侧转换：48 kHz 立体声 i16 → 设备混音格式。
pub struct RenderConverter {
    format: PcmFormat,
    resampler: Option<StreamResampler>,
    stereo: Vec<[f32; 2]>,
    resampled: Vec<[f32; 2]>,
}

impl RenderConverter {
    pub fn new(format: PcmFormat) -> Self {
        Self {
            resampler: StreamResampler::new(SAMPLE_RATE, format.rate),
            format,
            stereo: Vec::new(),
            resampled: Vec::new(),
        }
    }

    /// 为了生成 `out_frames` 个设备帧，需要向上游索取多少个 48 kHz 帧。
    pub fn input_frames_for(&self, out_frames: usize) -> usize {
        match &self.resampler {
            Some(resampler) => resampler.input_frames_needed(out_frames),
            None => out_frames,
        }
    }

    /// 把 `net`（48 kHz 立体声 i16）转换成设备格式，写入 `out`。
    /// `out` 的长度总是 `out_frames * block_align`。
    pub fn convert(&mut self, net: &[i16], out_frames: usize, out: &mut Vec<u8>) {
        self.stereo.clear();
        self.stereo.reserve(net.len() / 2);
        for chunk in net.chunks_exact(2) {
            self.stereo.push([
                chunk[0] as f32 / 32_768.0,
                chunk[1] as f32 / 32_768.0,
            ]);
        }

        let source: &[[f32; 2]] = if let Some(resampler) = &mut self.resampler {
            resampler.push(&self.stereo);
            resampler.pull(out_frames, &mut self.resampled);
            &self.resampled
        } else {
            if self.stereo.len() < out_frames {
                self.stereo.resize(out_frames, [0.0, 0.0]);
            } else {
                self.stereo.truncate(out_frames);
            }
            &self.stereo
        };

        let block = self.format.block_align();
        let bytes_per_sample = self.format.kind.bytes();
        let channels = self.format.channels.max(1) as usize;
        out.clear();
        out.resize(out_frames * block, 0);

        for (frame_index, frame) in source.iter().take(out_frames).enumerate() {
            let base = frame_index * block;
            match channels {
                1 => {
                    let mono = (frame[0] + frame[1]) * 0.5;
                    encode_sample(mono, self.format.kind, &mut out[base..base + bytes_per_sample]);
                }
                _ => {
                    encode_sample(
                        frame[0],
                        self.format.kind,
                        &mut out[base..base + bytes_per_sample],
                    );
                    encode_sample(
                        frame[1],
                        self.format.kind,
                        &mut out[base + bytes_per_sample..base + 2 * bytes_per_sample],
                    );
                    // 其余声道保持 0（共享模式混音器会把它们当作静音）。
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i16_bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn ring_keeps_latest_and_drops_overflow() {
        let mut ring = PcmRing::new(4);
        ring.push(&[1, 2, 3]);
        ring.push(&[4, 5, 6]);
        assert_eq!(ring.len(), 4);
        let mut out = Vec::new();
        assert_eq!(ring.take(10, &mut out), 4);
        assert_eq!(out, vec![3, 4, 5, 6]);
    }

    #[test]
    fn capture_i16_stereo_48k_is_identity() {
        let mut conv = CaptureConverter::new(PcmFormat {
            rate: 48_000,
            channels: 2,
            kind: SampleKind::I16,
        });
        let input = [1000i16, -1000, 2000, -2000];
        let mut out = Vec::new();
        conv.convert(&i16_bytes(&input), 2, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn capture_f32_mono_is_duplicated_to_stereo() {
        let mut conv = CaptureConverter::new(PcmFormat {
            rate: 48_000,
            channels: 1,
            kind: SampleKind::F32,
        });
        let mut data = Vec::new();
        for v in [0.5f32, -0.5] {
            data.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        conv.convert(&data, 2, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], out[1]);
        assert!((out[0] as i32 - 16_384).abs() <= 1);
        assert!((out[2] as i32 + 16_384).abs() <= 1);
    }

    #[test]
    fn capture_i24_is_decoded() {
        let mut conv = CaptureConverter::new(PcmFormat {
            rate: 48_000,
            channels: 1,
            kind: SampleKind::I24,
        });
        // 0x400000 = 0.5；0xC00000 = -0.5（24-bit 补码）
        let data = vec![0x00, 0x00, 0x40, 0x00, 0x00, 0xC0];
        let mut out = Vec::new();
        conv.convert(&data, 2, &mut out);
        assert_eq!(out.len(), 4);
        assert!((out[0] as i32 - 16_384).abs() <= 1);
        assert!((out[2] as i32 + 16_384).abs() <= 1);
    }

    #[test]
    fn capture_44100_resamples_to_48k() {
        let mut conv = CaptureConverter::new(PcmFormat {
            rate: 44_100,
            channels: 1,
            kind: SampleKind::I16,
        });
        let frames = 4410;
        let data = i16_bytes(&vec![1000i16; frames]);
        let mut out = Vec::new();
        conv.convert(&data, frames, &mut out);
        let out_frames = out.len() / 2;
        assert!(
            (out_frames as i64 - 4800).abs() <= 2,
            "4410 帧 44.1k 应约等于 4800 帧 48k，实际 {out_frames}"
        );
        assert!(out.iter().all(|&s| (s as i32 - 1000).abs() <= 2));
    }

    #[test]
    fn render_i16_stereo_48k_is_identity() {
        let mut conv = RenderConverter::new(PcmFormat::NET);
        let input = [1000i16, -1000, 2000, -2000];
        let mut out = Vec::new();
        conv.convert(&input, 2, &mut out);
        assert_eq!(out, i16_bytes(&input));
    }

    #[test]
    fn render_to_mono_mixes_channels() {
        let mut conv = RenderConverter::new(PcmFormat {
            rate: 48_000,
            channels: 1,
            kind: SampleKind::I16,
        });
        let input = [1000i16, 3000];
        let mut out = Vec::new();
        conv.convert(&input, 1, &mut out);
        assert_eq!(out.len(), 2);
        let v = i16::from_le_bytes([out[0], out[1]]);
        assert!((v as i32 - 2000).abs() <= 1);
    }

    #[test]
    fn render_to_f32_stereo() {
        let mut conv = RenderConverter::new(PcmFormat {
            rate: 48_000,
            channels: 2,
            kind: SampleKind::F32,
        });
        let input = [16_384i16, -16_384];
        let mut out = Vec::new();
        conv.convert(&input, 1, &mut out);
        assert_eq!(out.len(), 8);
        let left = f32::from_le_bytes(out[0..4].try_into().unwrap());
        let right = f32::from_le_bytes(out[4..8].try_into().unwrap());
        assert!((left - 0.5).abs() < 0.001);
        assert!((right + 0.5).abs() < 0.001);
    }

    #[test]
    fn render_44100_produces_exact_frame_count() {
        let mut conv = RenderConverter::new(PcmFormat {
            rate: 44_100,
            channels: 2,
            kind: SampleKind::I16,
        });
        let out_frames = 441;
        let need = conv.input_frames_for(out_frames);
        assert!(need >= 480);
        let input = vec![500i16; need * 2];
        let mut out = Vec::new();
        conv.convert(&input, out_frames, &mut out);
        assert_eq!(out.len(), out_frames * 4);
    }

    #[test]
    fn resampler_handles_more_input_than_output() {
        let mut r = StreamResampler::new(96_000, 48_000).unwrap();
        r.push(&vec![[0.5, 0.5]; 960]);
        let mut out = Vec::new();
        r.pull(240, &mut out);
        assert_eq!(out.len(), 240);
    }

    #[test]
    fn render_resampler_does_not_drift_or_insert_silence() {
        let mut r = StreamResampler::new(48_000, 44_100).unwrap();
        let mut out = Vec::new();
        let mut consumed = 0usize;
        for callback in 0..1000 {
            let need = r.input_frames_needed(441);
            consumed += need;
            r.push(&vec![[0.5, 0.5]; need]);
            r.pull(441, &mut out);
            assert_eq!(out.len(), 441);
            assert!(
                out.iter().all(|f| (f[0] - 0.5).abs() < 1e-6),
                "第 {callback} 次回调出现了补零/漂移（need={need}, 已消费={consumed}）"
            );
        }
        // 1000 次 441 帧回调共 44100 帧输出，应恰好消费约 48000 * 10 帧输入。
        assert!(
            (consumed as i64 - 480_000).abs() <= 2,
            "1000 次 441 帧回调消费了 {consumed} 帧，应该约 480000"
        );
    }

    #[test]
    fn capture_resampler_does_not_lose_frames_over_time() {
        let mut r = StreamResampler::new(44_100, 48_000).unwrap();
        let mut out = Vec::new();
        let mut total = 0usize;
        for _ in 0..100 {
            r.push(&vec![[0.25, 0.25]; 441]);
            r.pull_available(&mut out);
            total += out.len();
        }
        assert!(
            (total as i64 - 48_000).abs() <= 4,
            "44100 帧输入应产生约 48000 帧输出，实际 {total}"
        );
    }
}
