//! 真正走 UDP 环回地址的端到端测试（不涉及音频设备）：
//! 发送端组包 → 本机 UDP → 解析 → 抖动缓冲 → 按播放节奏取帧，校验帧序。

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use udp_duplex_audio::jitter::JitterBuffer;
use udp_duplex_audio::net;
use udp_duplex_audio::protocol::{
    encode_audio, encode_control, new_session_id, parse, Packet, FRAMES_PER_PACKET,
    KIND_ACCEPT, KIND_HELLO, MAX_DATAGRAM,
};

fn packet_pcm(first_frame: u64) -> Vec<i16> {
    let mut pcm = Vec::with_capacity(FRAMES_PER_PACKET * 2);
    for i in 0..FRAMES_PER_PACKET as u64 {
        let value = (first_frame + i) as i16;
        pcm.push(value);
        pcm.push(value);
    }
    pcm
}

#[test]
fn hello_accept_over_udp() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let server_addr = server.local_addr().unwrap();
    let session = new_session_id();

    client
        .send_to(&encode_control(KIND_HELLO, session), server_addr)
        .unwrap();

    let mut buf = [0u8; MAX_DATAGRAM];
    let (n, src) = server.recv_from(&mut buf).unwrap();
    match parse(&buf[..n]).unwrap() {
        Packet::Hello(header) => assert_eq!(header.session, session),
        other => panic!("期待 HELLO，收到 {other:?}"),
    }

    server
        .send_to(&encode_control(KIND_ACCEPT, session), src)
        .unwrap();
    let (n, _) = client.recv_from(&mut buf).unwrap();
    match parse(&buf[..n]).unwrap() {
        Packet::Accept(header) => assert_eq!(header.session, session),
        other => panic!("期待 ACCEPT，收到 {other:?}"),
    }
}

#[test]
fn audio_packets_survive_udp_and_jitter_buffer() {
    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let receiver_addr = receiver.local_addr().unwrap();
    let session = new_session_id();

    // 50 包约 49 KB，低于 Windows 默认 UDP 接收缓冲，避免本地环回丢包干扰测试。
    const PACKETS: usize = 50;
    let mut packet = Vec::new();
    for i in 0..PACKETS {
        let first = (i * FRAMES_PER_PACKET) as u64;
        encode_audio(
            session,
            i as u32,
            first,
            &packet_pcm(first),
            &mut packet,
        );
        sender.send_to(&packet, receiver_addr).unwrap();
    }

    let mut jitter = JitterBuffer::new(20, 1000);
    let mut buf = [0u8; MAX_DATAGRAM];
    let mut received = 0usize;
    let deadline = Instant::now() + Duration::from_secs(3);
    while received < PACKETS && Instant::now() < deadline {
        match receiver.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(Packet::Audio { header, pcm }) = parse(&buf[..n]) {
                    assert_eq!(header.session, session);
                    jitter.push(header.frame_start, pcm);
                    received += 1;
                }
            }
            Err(err) if net::is_timeout(&err) => {}
            Err(err) => panic!("接收 UDP 失败：{err}"),
        }
    }
    assert_eq!(received, PACKETS, "本机 UDP 环回丢包");

    let total_frames = PACKETS * FRAMES_PER_PACKET;
    let mut recovered = Vec::with_capacity(total_frames * 2);
    let mut block = Vec::new();
    while recovered.len() < total_frames * 2 {
        jitter.take(480, &mut block);
        recovered.extend_from_slice(&block);
    }
    recovered.truncate(total_frames * 2);

    for (i, frame) in recovered.chunks_exact(2).enumerate() {
        let expected = i as i16;
        assert_eq!(frame[0], expected, "左声道第 {i} 帧错误");
        assert_eq!(frame[1], expected, "右声道第 {i} 帧错误");
    }
    let stats = jitter.stats();
    assert_eq!(stats.received_packets, PACKETS as u64);
    assert_eq!(stats.late_packets, 0);
    assert_eq!(stats.duplicate_packets, 0);
    assert_eq!(stats.missing_frames, 0);
}
