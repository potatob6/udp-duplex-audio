//! 接收端抖动缓冲。
//!
//! 接收线程把网络包按 `frame_start` 放进 `BTreeMap`，播放线程按设备节奏调用
//! [`JitterBuffer::take`] 取固定帧数。特性：
//!
//! - 先缓存 `target_frames` 再开始播放，吸收网络抖动；
//! - 乱序包按帧号排序，重叠部分自动裁剪；
//! - 重复包、迟到包直接丢弃；
//! - 缺包时补静音，并继续按时间轴前进；
//! - 缓冲超过 `max_backlog_frames` 时丢弃旧数据，避免延迟越积越大；
//! - 时间轴以 48 kHz 帧号表示，`u64` 几乎不会回绕。

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitterStats {
    /// 收到的音频包（含重复/迟到）。
    pub received_packets: u64,
    /// 收到的音频帧（含重复/迟到）。
    pub received_frames: u64,
    /// 播放时间轴已经越过、被丢弃的迟到包。
    pub late_packets: u64,
    /// 帧号重复的包。
    pub duplicate_packets: u64,
    /// 因为丢包补进去的静音帧数。
    pub missing_frames: u64,
    /// 完全取不到数据而产生静音的播放次数。
    pub underruns: u64,
    /// 缓冲超限时主动丢弃的帧数。
    pub overflow_drops: u64,
    /// 因发送端跳变而重建缓冲的次数。
    pub resets: u64,
    /// 出现数据空洞的次数。
    pub gap_events: u64,
}

/// 最多保留的包数（每包 5 ms，4096 包约 20 秒），防止异常流量吃光内存。
const MAX_CHUNKS: usize = 4096;

pub struct JitterBuffer {
    target_frames: u64,
    max_backlog_frames: u64,
    buf: BTreeMap<u64, Vec<i16>>,
    start_frame: Option<u64>,
    next_frame: u64,
    primed: bool,
    /// 连续收到“远落后于播放时间轴”的包的数量。用于识别发送端重启后帧号归零，
    /// 避免把新流的包全部当成迟到包丢掉。
    far_behind: u32,
    stats: JitterStats,
}

impl JitterBuffer {
    /// `target_ms` 是开始播放前要缓存的音频时长；`max_backlog_ms` 是允许的最大积压。
    pub fn new(target_ms: u32, max_backlog_ms: u32) -> Self {
        let target_frames = (target_ms as u64 * 48).max(1);
        let max_backlog_frames = (max_backlog_ms as u64 * 48).max(target_frames + 48);
        Self {
            target_frames,
            max_backlog_frames,
            buf: BTreeMap::new(),
            start_frame: None,
            next_frame: 0,
            primed: false,
            far_behind: 0,
            stats: JitterStats::default(),
        }
    }

    /// 清空缓冲与统计（新客户端/新会话时调用）。
    pub fn reset(&mut self) {
        self.buf.clear();
        self.start_frame = None;
        self.next_frame = 0;
        self.primed = false;
        self.far_behind = 0;
        self.stats = JitterStats::default();
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    /// 当前可播放的音频时长（帧）。
    pub fn backlog_frames(&self) -> u64 {
        let first = if self.primed {
            self.next_frame
        } else {
            self.start_frame.unwrap_or(0)
        };
        let Some((&last_start, last)) = self.buf.last_key_value() else {
            return 0;
        };
        let last_frames = (last.len() / 2) as u64;
        last_start.saturating_add(last_frames).saturating_sub(first)
    }

    /// 放入一个音频包。`pcm` 是交错立体声 i16，长度必须是偶数。
    pub fn push(&mut self, frame_start: u64, pcm: Vec<i16>) {
        if pcm.is_empty() || pcm.len() % 2 != 0 {
            return;
        }
        let frames = (pcm.len() / 2) as u64;
        self.stats.received_packets += 1;
        self.stats.received_frames += frames;

        let end = frame_start.saturating_add(frames);
        if self.start_frame.is_none() {
            self.start_frame = Some(frame_start);
            self.next_frame = frame_start;
        }

        if self.primed {
            if end <= self.next_frame {
                // 发送端重启后帧号会从 0 重新开始。连续多个包都远落后于当前时间轴，
                // 说明不是普通迟到，而是新流：重建缓冲，避免永远收不到声音。
                if frame_start.saturating_add(self.max_backlog_frames) < self.next_frame {
                    self.far_behind += 1;
                    if self.far_behind >= 10 {
                        self.rebase(frame_start, pcm);
                        return;
                    }
                } else {
                    self.far_behind = 0;
                }
                self.stats.late_packets += 1;
                return;
            }
            self.far_behind = 0;
            if frame_start < self.next_frame {
                // 部分迟到：只保留还没播到的尾部。
                let skip = (self.next_frame - frame_start) as usize;
                if skip >= frames as usize {
                    self.stats.late_packets += 1;
                    return;
                }
                let tail = pcm[skip * 2..].to_vec();
                self.insert_frame(self.next_frame, tail);
                return;
            }
            // 发送端时间轴突然跳到很远的未来（例如对端重启后会话号相同但帧号重置），
            // 重新预缓冲，而不是让延迟无限增长。
            if frame_start > self.next_frame.saturating_add(self.max_backlog_frames) {
                self.rebase(frame_start, pcm);
                return;
            }
        } else if frame_start < self.start_frame.unwrap_or(frame_start) {
            self.start_frame = Some(frame_start);
            // 还没开始播放，next_frame 也跟着新的最早帧走。
            self.next_frame = frame_start;
        }

        if self.buf.contains_key(&frame_start) {
            self.stats.duplicate_packets += 1;
            return;
        }
        self.insert_frame(frame_start, pcm);
    }

    /// 丢弃当前缓冲，以 `frame_start` 为新流起点重新预缓冲。
    fn rebase(&mut self, frame_start: u64, pcm: Vec<i16>) {
        self.buf.clear();
        self.start_frame = Some(frame_start);
        self.next_frame = frame_start;
        self.primed = false;
        self.far_behind = 0;
        self.stats.resets += 1;
        self.insert_frame(frame_start, pcm);
    }

    fn insert_frame(&mut self, frame_start: u64, pcm: Vec<i16>) {
        if pcm.is_empty() {
            return;
        }
        if self.buf.contains_key(&frame_start) {
            self.stats.duplicate_packets += 1;
            return;
        }
        self.buf.insert(frame_start, pcm);
        while self.buf.len() > MAX_CHUNKS {
            if let Some((_, dropped)) = self.buf.pop_first() {
                self.stats.overflow_drops += (dropped.len() / 2) as u64;
            }
        }
    }

    /// 取恰好 `frames` 帧交错立体声 i16 写入 `out`；没有数据时写静音。
    pub fn take(&mut self, frames: usize, out: &mut Vec<i16>) {
        out.clear();
        let wanted_samples = frames * 2;
        out.reserve(wanted_samples);
        if frames == 0 {
            return;
        }

        if !self.primed {
            if self.backlog_frames() < self.target_frames {
                out.resize(wanted_samples, 0);
                return;
            }
            self.primed = true;
            self.next_frame = self.start_frame.unwrap_or(0);
        }

        // 积压太多时丢掉旧数据，保持延迟有上限。
        let backlog = self.backlog_frames();
        if backlog > self.max_backlog_frames {
            let target = self
                .next_frame
                .saturating_add(backlog.saturating_sub(self.target_frames));
            self.drop_to(target);
        }

        while out.len() < wanted_samples {
            let need_frames = (wanted_samples - out.len()) / 2;
            let Some((&start, _)) = self.buf.first_key_value() else {
                out.extend(std::iter::repeat_n(0i16, need_frames * 2));
                self.next_frame = self.next_frame.saturating_add(need_frames as u64);
                self.stats.missing_frames += need_frames as u64;
                self.stats.underruns += 1;
                break;
            };

            let chunk_frames = (self.buf[&start].len() / 2) as u64;
            let end = start.saturating_add(chunk_frames);
            if end <= self.next_frame {
                self.buf.pop_first();
                continue;
            }
            if start > self.next_frame {
                let gap = (start - self.next_frame).min(need_frames as u64) as usize;
                if gap == 0 {
                    // 理论上不会发生；防御性退出，避免死循环。
                    out.extend(std::iter::repeat_n(0i16, need_frames * 2));
                    self.next_frame = self.next_frame.saturating_add(need_frames as u64);
                    break;
                }
                out.extend(std::iter::repeat_n(0i16, gap * 2));
                self.next_frame = self.next_frame.saturating_add(gap as u64);
                self.stats.missing_frames += gap as u64;
                self.stats.gap_events += 1;
                continue;
            }

            let skip = (self.next_frame - start) as usize;
            let available = (chunk_frames as usize) - skip;
            let take = available.min(need_frames);
            let mut chunk = self.buf.remove(&start).expect("chunk 刚刚还在");
            out.extend_from_slice(&chunk[skip * 2..(skip + take) * 2]);
            self.next_frame = self.next_frame.saturating_add(take as u64);
            if take < available {
                // 只消费了一部分，剩下的尾段保留到原帧号之后。
                let rest = chunk.split_off((skip + take) * 2);
                self.buf.insert(start + (skip + take) as u64, rest);
            }
        }
    }

    /// 把播放时间轴推进到 `target`，丢弃之前的数据。
    fn drop_to(&mut self, target: u64) {
        let target = target.max(self.next_frame);
        loop {
            let Some((&start, _)) = self.buf.first_key_value() else {
                break;
            };
            let chunk_frames = (self.buf[&start].len() / 2) as u64;
            let end = start.saturating_add(chunk_frames);
            if end <= target {
                self.buf.pop_first();
                self.stats.overflow_drops += chunk_frames;
            } else if start < target {
                let skip = (target - start) as usize;
                let mut chunk = self.buf.remove(&start).expect("chunk 刚刚还在");
                let rest = chunk.split_off(skip * 2);
                self.stats.overflow_drops += skip as u64;
                self.buf.insert(target, rest);
                break;
            } else {
                break;
            }
        }
        self.next_frame = target;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成 240 帧，帧号 n 的两声道采样都等于 n 的低 16 位，便于校验顺序。
    fn packet(frame_start: u64) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(480);
        for i in 0..240u64 {
            let v = (frame_start + i) as i16;
            pcm.push(v);
            pcm.push(v);
        }
        pcm
    }

    fn frame_values(out: &[i16]) -> Vec<i16> {
        out.chunks_exact(2).map(|c| c[0]).collect()
    }

    #[test]
    fn prebuffers_before_playing() {
        let mut jb = JitterBuffer::new(10, 500); // 480 帧
        let mut out = Vec::new();
        jb.take(240, &mut out);
        assert_eq!(out.len(), 480);
        assert!(out.iter().all(|&s| s == 0), "预缓冲期间应输出静音");

        jb.push(0, packet(0));
        jb.take(240, &mut out);
        assert!(out.iter().all(|&s| s == 0), "还差一包，继续静音");

        jb.push(240, packet(240));
        jb.take(240, &mut out);
        assert_eq!(frame_values(&out), (0..240).collect::<Vec<_>>());
    }

    #[test]
    fn reorders_packets() {
        let mut jb = JitterBuffer::new(10, 500);
        jb.push(240, packet(240));
        jb.push(0, packet(0));
        let mut out = Vec::new();
        jb.take(240, &mut out);
        assert_eq!(frame_values(&out), (0..240).collect::<Vec<_>>());
        jb.take(240, &mut out);
        assert_eq!(frame_values(&out), (240..480).collect::<Vec<_>>());
    }

    #[test]
    fn duplicates_are_ignored() {
        let mut jb = JitterBuffer::new(10, 500);
        jb.push(0, packet(0));
        jb.push(0, packet(0));
        jb.push(240, packet(240));
        assert_eq!(jb.stats().duplicate_packets, 1);
        let mut out = Vec::new();
        jb.take(480, &mut out);
        assert_eq!(frame_values(&out), (0..480).collect::<Vec<_>>());
    }

    #[test]
    fn missing_packet_becomes_silence_and_resyncs() {
        let mut jb = JitterBuffer::new(10, 500);
        jb.push(0, packet(0));
        jb.push(480, packet(480));
        let mut out = Vec::new();
        jb.take(240, &mut out);
        assert_eq!(frame_values(&out), (0..240).collect::<Vec<_>>());
        jb.take(240, &mut out);
        assert!(out.iter().all(|&s| s == 0), "缺失包应补静音");
        jb.take(240, &mut out);
        assert_eq!(frame_values(&out), (480..720).collect::<Vec<_>>());
        assert!(jb.stats().missing_frames >= 240);
        assert!(jb.stats().gap_events >= 1);
    }

    #[test]
    fn late_packet_is_dropped() {
        let mut jb = JitterBuffer::new(10, 500);
        jb.push(0, packet(0));
        jb.push(240, packet(240));
        let mut out = Vec::new();
        jb.take(480, &mut out);
        jb.push(0, packet(0));
        assert_eq!(jb.stats().late_packets, 1);
    }

    #[test]
    fn large_backlog_is_trimmed() {
        let mut jb = JitterBuffer::new(10, 50); // target 480, max 2400
        for i in 0..20 {
            jb.push(i * 240, packet(i * 240));
        }
        assert_eq!(jb.backlog_frames(), 4800);
        let mut out = Vec::new();
        jb.take(240, &mut out);
        assert!(jb.stats().overflow_drops > 0);
        assert!(jb.backlog_frames() <= 4800);
        // 播放时间轴应跳到接近最新的数据，而不是从 0 开始。
        assert!(frame_values(&out)[0] > 1000);
    }

    #[test]
    fn sender_restart_is_detected_after_far_behind_packets() {
        let mut jb = JitterBuffer::new(10, 50);
        let mut out = Vec::new();
        for i in 0..100 {
            jb.push(i * 240, packet(i * 240));
            jb.take(240, &mut out); // 实时播放：播完 100 包，next_frame = 24000
        }
        assert_eq!(jb.stats().late_packets, 0);

        // 发送端重启：帧号从 0 重新开始。连续 10 个“远落后”的包后应重建缓冲。
        for i in 0..10 {
            jb.push(i * 240, packet(i * 240));
        }
        assert_eq!(jb.stats().resets, 1);
        assert_eq!(jb.stats().late_packets, 9);

        jb.push(2400, packet(2400));
        jb.push(2640, packet(2640));
        jb.take(240, &mut out);
        assert_eq!(frame_values(&out), (2160..2400).collect::<Vec<_>>());
    }

    #[test]
    fn reset_clears_state_and_stats() {
        let mut jb = JitterBuffer::new(10, 500);
        jb.push(0, packet(0));
        jb.take(240, &mut Vec::new());
        jb.reset();
        assert_eq!(jb.stats(), JitterStats::default());
        assert_eq!(jb.backlog_frames(), 0);
        let mut out = Vec::new();
        jb.take(240, &mut out);
        assert!(out.iter().all(|&s| s == 0));
    }
}
