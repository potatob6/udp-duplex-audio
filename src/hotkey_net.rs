//! 远程热键的 TCP 帧。
//!
//! 复用剪贴板使用的 TCP 端口（与 UDP 音频同端口），但使用独立的 `HKEY` magic，
//! 和剪贴板的 `CLIP` 帧区分开。UDP 仍然只承载音频。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::logerr;

const VERSION: u8 = 1;
const HEADER_LEN: usize = 16;
const MAX_TEXT_BYTES: usize = 512;

pub const MAGIC: u32 = u32::from_le_bytes(*b"HKEY");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyFrame {
    pub session: u32,
    pub text: String,
}

/// client 每次触发热键时建立一次短 TCP 连接发送。
pub fn send(server: SocketAddr, session: u32, text: &str) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&server, Duration::from_secs(3))
        .map_err(|e| format!("连接热键 TCP {} 失败：{e}", server))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let bytes = encode(session, text)?;
    stream
        .write_all(&bytes)
        .map_err(|e| format!("发送热键 TCP 失败：{e}"))?;
    stream
        .flush()
        .map_err(|e| format!("刷新热键 TCP 失败：{e}"))
}

pub fn encode(session: u32, text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("远程热键为空".to_string());
    }
    let bytes = text.as_bytes();
    if bytes.len() > MAX_TEXT_BYTES {
        return Err(format!(
            "远程热键过长（{} 字节，最大 {MAX_TEXT_BYTES}）",
            bytes.len()
        ));
    }

    let mut out = Vec::with_capacity(HEADER_LEN + bytes.len());
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.push(VERSION);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&session.to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(out)
}

pub fn decode<R: Read>(reader: &mut R) -> Result<HotkeyFrame, String> {
    let mut header = [0u8; HEADER_LEN];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("读取热键帧头失败：{e}"))?;
    if u32::from_le_bytes(header[0..4].try_into().unwrap()) != MAGIC {
        return Err("热键帧 magic 不匹配".to_string());
    }
    if header[4] != VERSION {
        return Err(format!("不支持的热键协议版本：{}", header[4]));
    }
    let session = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
    if len == 0 || len > MAX_TEXT_BYTES {
        return Err(format!("热键帧长度非法：{len}"));
    }
    let mut text = vec![0u8; len];
    reader
        .read_exact(&mut text)
        .map_err(|e| format!("读取热键文本失败：{e}"))?;
    let text = String::from_utf8(text).map_err(|e| format!("热键文本不是 UTF-8：{e}"))?;
    Ok(HotkeyFrame { session, text })
}

/// server 端处理一个已接受的热键 TCP 连接。
pub fn handle_connection(
    mut stream: TcpStream,
    session: Arc<Mutex<Option<u32>>>,
    tx: mpsc::Sender<String>,
) {
    let peer = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "<未知>".to_string());
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let frame = match decode(&mut stream) {
        Ok(frame) => frame,
        Err(err) => {
            logerr!("读取远程热键失败（{peer}）：{err}");
            return;
        }
    };
    let current = *session.lock().unwrap_or_else(|e| e.into_inner());
    if current != Some(frame.session) {
        logerr!(
            "远程热键会话不匹配（连接 {:08x}，当前 {:?}），断开 {peer}",
            frame.session,
            current
        );
        return;
    }
    if tx.send(frame.text.clone()).is_err() {
        logerr!("远程热键注入线程已退出，丢弃：{}", frame.text);
        return;
    }
    crate::log!("收到远程热键：{}", frame.text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_roundtrip() {
        let bytes = encode(0x1234_5678, "Ctrl+Alt+P").unwrap();
        let frame = decode(&mut Cursor::new(bytes)).unwrap();
        assert_eq!(frame.session, 0x1234_5678);
        assert_eq!(frame.text, "Ctrl+Alt+P");
    }

    #[test]
    fn rejects_bad_magic_and_empty() {
        let mut bytes = encode(1, "Ctrl+P").unwrap();
        bytes[0] = 0;
        assert!(decode(&mut Cursor::new(bytes)).is_err());
        assert!(encode(1, "   ").is_err());
    }

    #[test]
    fn rejects_oversized_text() {
        let text = "x".repeat(MAX_TEXT_BYTES + 1);
        assert!(encode(1, &text).is_err());
    }
}
