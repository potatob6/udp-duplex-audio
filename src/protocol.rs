//! UDP 报文格式。
//!
//! 所有报文共用一个 24 字节头（小端）：
//!
//! ```text
//! 偏移  长度  字段
//! 0     4     magic = b"RTAU"
//! 4     1     version = 1
//! 5     1     kind（1=HELLO, 2=ACCEPT, 3=AUDIO, 4=BYE）
//! 6     2     flags（保留，必须为 0）
//! 8     4     session（客户端随机生成的会话号）
//! 12    4     seq（每个方向独立递增）
//! 16    8     frame_start（该包第一帧在 48 kHz 时间轴上的绝对帧号）
//! ```
//!
//! AUDIO 报文在头后还有 4 字节：`frames: u16` + 保留 `u16`，随后是
//! `frames * 2` 个交错立体声 i16 采样（小端）。一包固定 240 帧 = 5 ms，
//! PCM 960 字节，整包 988 字节，小于常见 MTU，避免 IP 分片。
//!
//! HELLO/ACCEPT/BYE 只带 24 字节头，没有载荷。

use std::time::{SystemTime, UNIX_EPOCH};

pub const MAGIC: [u8; 4] = *b"RTAU";
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 24;
pub const AUDIO_HEADER_LEN: usize = HEADER_LEN + 4;

pub const KIND_HELLO: u8 = 1;
pub const KIND_ACCEPT: u8 = 2;
pub const KIND_AUDIO: u8 = 3;
pub const KIND_BYE: u8 = 4;

/// 网络音频格式：48 kHz / 立体声 / 16-bit 交错。
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BYTES_PER_SAMPLE: usize = 2;
pub const BYTES_PER_FRAME: usize = CHANNELS as usize * BYTES_PER_SAMPLE;

/// 每包 240 帧 = 5 ms。
pub const FRAMES_PER_PACKET: usize = 240;
pub const SAMPLES_PER_PACKET: usize = FRAMES_PER_PACKET * CHANNELS as usize;
pub const PCM_BYTES_PER_PACKET: usize = SAMPLES_PER_PACKET * BYTES_PER_SAMPLE;

/// 解析时允许的单包最大帧数；正常发包固定 240，留出余量。
pub const MAX_FRAMES_PER_PACKET: usize = 1024;
/// 接收缓冲区大小，足够容纳任何合法报文。
pub const MAX_DATAGRAM: usize = AUDIO_HEADER_LEN + MAX_FRAMES_PER_PACKET * BYTES_PER_FRAME;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: u8,
    pub flags: u16,
    pub session: u32,
    pub seq: u32,
    pub frame_start: u64,
}

impl Header {
    pub fn new(kind: u8, session: u32, seq: u32, frame_start: u64) -> Self {
        Self {
            kind,
            flags: 0,
            session,
            seq,
            frame_start,
        }
    }

    fn write_to(&self, out: &mut Vec<u8>) {
        out.clear();
        out.reserve(HEADER_LEN);
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push(self.kind);
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.session.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.frame_start.to_le_bytes());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    Hello(Header),
    Accept(Header),
    Audio { header: Header, pcm: Vec<i16> },
    Bye(Header),
}

/// 解析一个 UDP 报文；格式不合法（magic/版本/长度/帧数）时返回 `None`。
pub fn parse(buf: &[u8]) -> Option<Packet> {
    if buf.len() < HEADER_LEN {
        return None;
    }
    if buf[0..4] != MAGIC {
        return None;
    }
    if buf[4] != VERSION {
        return None;
    }
    let kind = buf[5];
    let flags = u16::from_le_bytes([buf[6], buf[7]]);
    let session = u32::from_le_bytes(buf[8..12].try_into().ok()?);
    let seq = u32::from_le_bytes(buf[12..16].try_into().ok()?);
    let frame_start = u64::from_le_bytes(buf[16..24].try_into().ok()?);
    let header = Header {
        kind,
        flags,
        session,
        seq,
        frame_start,
    };

    match kind {
        KIND_HELLO if buf.len() == HEADER_LEN => Some(Packet::Hello(header)),
        KIND_ACCEPT if buf.len() == HEADER_LEN => Some(Packet::Accept(header)),
        KIND_BYE if buf.len() == HEADER_LEN => Some(Packet::Bye(header)),
        KIND_AUDIO => {
            if buf.len() < AUDIO_HEADER_LEN {
                return None;
            }
            let frames = u16::from_le_bytes([buf[HEADER_LEN], buf[HEADER_LEN + 1]]) as usize;
            if frames == 0 || frames > MAX_FRAMES_PER_PACKET {
                return None;
            }
            let expected = AUDIO_HEADER_LEN + frames * BYTES_PER_FRAME;
            if buf.len() != expected {
                return None;
            }
            let mut pcm = Vec::with_capacity(frames * CHANNELS as usize);
            for chunk in buf[AUDIO_HEADER_LEN..].chunks_exact(2) {
                pcm.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            Some(Packet::Audio { header, pcm })
        }
        _ => None,
    }
}

/// 组一个控制报文（HELLO / ACCEPT / BYE）。
pub fn encode_control(kind: u8, session: u32) -> Vec<u8> {
    assert!(
        matches!(kind, KIND_HELLO | KIND_ACCEPT | KIND_BYE),
        "不是控制报文类型"
    );
    let mut out = Vec::with_capacity(HEADER_LEN);
    Header::new(kind, session, 0, 0).write_to(&mut out);
    out
}

/// 组一个 AUDIO 报文；`pcm` 是交错立体声 i16。
pub fn encode_audio(
    session: u32,
    seq: u32,
    frame_start: u64,
    pcm: &[i16],
    out: &mut Vec<u8>,
) {
    assert!(pcm.len() % CHANNELS as usize == 0, "PCM 采样数必须是声道的整数倍");
    let frames = pcm.len() / CHANNELS as usize;
    assert!(
        frames > 0 && frames <= MAX_FRAMES_PER_PACKET,
        "每包帧数必须在 1..={MAX_FRAMES_PER_PACKET} 之间"
    );
    Header::new(KIND_AUDIO, session, seq, frame_start).write_to(out);
    out.extend_from_slice(&(frames as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.reserve(pcm.len() * 2);
    for sample in pcm {
        out.extend_from_slice(&sample.to_le_bytes());
    }
}

/// 生成一个非零的随机会话号（不依赖 rand，也不读写任何文件）。
pub fn new_session_id() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ ((std::process::id() as u64) << 32);
    // splitmix64 的混淆步骤，保证相邻时间也能得到差异较大的值
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z as u32) | 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pcm(frames: usize) -> Vec<i16> {
        (0..frames * CHANNELS as usize)
            .map(|i| (i as i32 - 100) as i16)
            .collect()
    }

    #[test]
    fn control_packets_roundtrip() {
        for kind in [KIND_HELLO, KIND_ACCEPT, KIND_BYE] {
            let pkt = encode_control(kind, 0x1234_5678);
            assert_eq!(pkt.len(), HEADER_LEN);
            match parse(&pkt).unwrap() {
                Packet::Hello(h) | Packet::Accept(h) | Packet::Bye(h) => {
                    assert_eq!(h.kind, kind);
                    assert_eq!(h.session, 0x1234_5678);
                    assert_eq!(h.flags, 0);
                }
                Packet::Audio { .. } => panic!("控制包被解析成音频包"),
            }
        }
    }

    #[test]
    fn audio_packet_roundtrip() {
        let pcm = sample_pcm(FRAMES_PER_PACKET);
        let mut pkt = Vec::new();
        encode_audio(7, 42, 96_000, &pcm, &mut pkt);
        assert_eq!(pkt.len(), AUDIO_HEADER_LEN + PCM_BYTES_PER_PACKET);
        assert!(pkt.len() <= 1200, "整包必须能放进常见 MTU");

        match parse(&pkt).unwrap() {
            Packet::Audio { header, pcm: got } => {
                assert_eq!(header.kind, KIND_AUDIO);
                assert_eq!(header.session, 7);
                assert_eq!(header.seq, 42);
                assert_eq!(header.frame_start, 96_000);
                assert_eq!(got, pcm);
            }
            _ => panic!("音频包解析类型错误"),
        }
    }

    #[test]
    fn rejects_corrupt_packets() {
        let pcm = sample_pcm(FRAMES_PER_PACKET);
        let mut pkt = Vec::new();
        encode_audio(1, 0, 0, &pcm, &mut pkt);

        let mut bad_magic = pkt.clone();
        bad_magic[0] = b'X';
        assert!(parse(&bad_magic).is_none());

        let mut bad_version = pkt.clone();
        bad_version[4] = 99;
        assert!(parse(&bad_version).is_none());

        assert!(parse(&pkt[..HEADER_LEN]).is_none());
        assert!(parse(&pkt[..pkt.len() - 1]).is_none());
        assert!(parse(&[]).is_none());

        let mut trailing = pkt.clone();
        trailing.push(0);
        assert!(parse(&trailing).is_none());

        // frames 字段被改大，实际数据不够
        let mut bad_frames = pkt.clone();
        bad_frames[HEADER_LEN..HEADER_LEN + 2]
            .copy_from_slice(&(FRAMES_PER_PACKET as u16 + 1).to_le_bytes());
        assert!(parse(&bad_frames).is_none());
    }

    #[test]
    fn session_id_nonzero_and_varies() {
        let a = new_session_id();
        let b = new_session_id();
        assert_ne!(a, 0);
        assert_ne!(b, 0);
        assert_ne!(a, b);
    }

    #[test]
    fn max_audio_packet_fits_buffer() {
        let pcm = sample_pcm(MAX_FRAMES_PER_PACKET);
        let mut pkt = Vec::new();
        encode_audio(0, 0, 0, &pcm, &mut pkt);
        assert_eq!(pkt.len(), MAX_DATAGRAM);
        assert!(parse(&pkt).is_some());
    }
}
