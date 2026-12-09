//! UDP socket 与地址辅助。

use std::io;
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

/// 绑定一个 IPv4 UDP 监听 socket，并设置读超时，便于主循环周期性做统计。
pub fn bind_udp(port: u16) -> io::Result<UdpSocket> {
    let sock = UdpSocket::bind(("0.0.0.0", port))?;
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    Ok(sock)
}

/// 绑定一个临时 UDP socket；`ipv6` 决定地址族。
pub fn bind_ephemeral(ipv6: bool) -> io::Result<UdpSocket> {
    if ipv6 {
        UdpSocket::bind("[::]:0")
    } else {
        UdpSocket::bind(("0.0.0.0", 0))
    }
}

/// 判断 socket 错误是否应当当作“暂时没有数据”处理。
///
/// Windows 上向已关闭的 UDP 端口发包后，下一次 `recv_from` 可能返回
/// `WSAECONNRESET`（对端 ICMP 端口不可达），这不是本程序的错误；
/// 上层会根据自己的超时逻辑提示“服务器无响应”。
pub fn is_timeout(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
    )
}

/// 取本机用于对外通信的 IPv4 地址（不实际发包）。
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    // UDP connect 只查路由表，不会产生网络流量。
    sock.connect(("8.8.8.8", 80)).ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(addr) => Some(*addr.ip()),
        SocketAddr::V6(_) => None,
    }
}

/// 解析客户端命令行里的服务器地址。
///
/// 支持 `192.168.1.10`、`192.168.1.10:40000`、`[::1]:40000` 和主机名。
/// 主机名同时解析出 IPv4/IPv6 时优先 IPv4（server 默认只监听 IPv4），
/// 避免 `localhost` 被解析成 `::1` 后连不上。
pub fn parse_server_addr(input: &str, default_port: u16) -> Result<SocketAddr, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("服务器地址为空".to_string());
    }

    if let Ok(addr) = input.parse::<SocketAddr>() {
        return Ok(addr);
    }

    // 主机名:端口（IPv6 字面量必须带方括号，已经在上面处理）。
    if let Some((host, port)) = input.rsplit_once(':') {
        if !host.contains(':') {
            if let Ok(port) = port.parse::<u16>() {
                if let Ok(addrs) = (host, port).to_socket_addrs() {
                    if let Some(addr) = prefer_ipv4(addrs) {
                        return Ok(addr);
                    }
                }
                return Err(format!("无法解析服务器地址：{input}"));
            }
        }
    }

    if let Ok(addrs) = (input, default_port).to_socket_addrs() {
        if let Some(addr) = prefer_ipv4(addrs) {
            return Ok(addr);
        }
    }

    Err(format!(
        "无法解析服务器地址：{input}（示例：192.168.1.10:40000）"
    ))
}

fn prefer_ipv4(addrs: impl Iterator<Item = SocketAddr>) -> Option<SocketAddr> {
    let all: Vec<SocketAddr> = addrs.collect();
    all.iter()
        .find(|addr| addr.is_ipv4())
        .copied()
        .or_else(|| all.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ipv4_with_and_without_port() {
        assert_eq!(
            parse_server_addr("192.168.1.10:41000", 40000).unwrap(),
            "192.168.1.10:41000".parse().unwrap()
        );
        assert_eq!(
            parse_server_addr("192.168.1.10", 40000).unwrap(),
            "192.168.1.10:40000".parse().unwrap()
        );
        assert_eq!(
            parse_server_addr("127.0.0.1", 1234).unwrap(),
            "127.0.0.1:1234".parse().unwrap()
        );
    }

    #[test]
    fn parses_ipv6_with_port() {
        assert_eq!(
            parse_server_addr("[::1]:40000", 1).unwrap(),
            "[::1]:40000".parse().unwrap()
        );
    }

    #[test]
    fn prefers_ipv4_when_host_has_both() {
        let addrs = vec![
            "[::1]:40000".parse::<SocketAddr>().unwrap(),
            "127.0.0.1:40000".parse::<SocketAddr>().unwrap(),
        ];
        assert!(prefer_ipv4(addrs.into_iter()).unwrap().is_ipv4());
    }

    #[test]
    fn rejects_empty() {
        assert!(parse_server_addr("   ", 40000).is_err());
    }
}
