//! 上游代理：未命中 hosts 规则的流量
//! 转发到它；命中规则的仍直连映射 IP——hosts 映射永远优先、不经上游。
//!
//! 为什么需要：Chrome 带 `--proxy-server` 后不再使用系统代理设置，"未命中 → 直连"
//! 在有本机代理工具 / VPN 分域 DNS 的机器上会与本机 Chrome 行为不一致（实例打不开
//! 内网域名、hosts 源拉不到）。全局一项（Settings.upstreamProxy），空 = 直连；
//! 同时用于实例代理的未命中流量与 hosts 源拉取（两处同一出口，否则配了上游
//! 实例照样起不来——只给实例流量配出口、拉取仍直连是不完整的）。
//!
//! 协议：`http://host[:port]`（默认 80，CONNECT 隧道 / absolute-form 转发）、
//! `socks5://host[:port]`（默认 1080，无认证）。不做 PAC / 系统代理自动跟随。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamScheme {
    Http,
    Socks5,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    pub scheme: UpstreamScheme,
    pub host: String,
    pub port: u16,
}

impl Upstream {
    /// 回到设置里的规范字符串（日志 / 错误信息用）
    pub fn to_url(&self) -> String {
        let scheme = match self.scheme {
            UpstreamScheme::Http => "http",
            UpstreamScheme::Socks5 => "socks5",
        };
        // IPv6 字面量的 authority 必须带方括号（否则 `http://::1:8899` 不是合法 URL，
        // reqwest 的 hosts 拉取会报「上游代理无效」）
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{scheme}://{host}:{}", self.port)
    }

    /// 上游是否在本机回环。回环上游的端口若与某个实例代理端口相同，未命中流量会
    /// 连回实例代理自己（或另一个实例代理）形成递归直到 fd 耗尽——保存时与建连时
    /// 都要据此拦（见 ProxyRegistry::set_upstream / server::connect_upstream）
    pub fn is_loopback(&self) -> bool {
        if self.host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        if let Ok(ip) = self.host.parse::<std::net::Ipv4Addr>() {
            // 0.0.0.0 绑定所有本地接口，连回去仍是本机（含实例代理自身）
            return ip.is_loopback() || ip.is_unspecified();
        }
        if let Ok(ip) = self.host.trim_matches(['[', ']']).parse::<std::net::Ipv6Addr>() {
            return ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified());
        }
        false
    }
}

/// 解析设置值：空 / 全空白 → None（直连）；`http://` / `socks5://` + host + 可选端口。
/// 带账号密码的上游不支持（Err 点名）；其它 scheme（含 https）拒绝。
pub fn parse_upstream(raw: &str) -> Result<Option<Upstream>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let url = url::Url::parse(raw).map_err(|_| format!("无法解析 upstreamProxy: {raw}"))?;
    let scheme = match url.scheme() {
        "http" => UpstreamScheme::Http,
        "socks5" => UpstreamScheme::Socks5,
        other => {
            return Err(format!(
                "upstreamProxy 仅支持 http:// 或 socks5://（实际 {other}）: {raw}"
            ))
        }
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err("upstreamProxy 不支持带账号密码的上游".to_string());
    }
    let host = url.host_str().unwrap_or_default().trim().trim_matches(['[', ']']).to_string();
    if host.is_empty() {
        return Err(format!("upstreamProxy 缺少主机: {raw}"));
    }
    // 非特殊 scheme（socks5）的空路径是 ""，特殊 scheme 是 "/"
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(format!("upstreamProxy 只接受 scheme://host[:port]，不接受路径 / 查询串: {raw}"));
    }
    let port = url.port().unwrap_or(match scheme {
        UpstreamScheme::Http => 80,
        UpstreamScheme::Socks5 => 1080,
    });
    if port == 0 {
        return Err(format!("upstreamProxy 端口不能为 0: {raw}"));
    }
    Ok(Some(Upstream { scheme, host, port }))
}

/// 经上游建连到 `host:port`（上游负责解析域名——这正是上游存在的意义）。
/// 两类协议均返回一条已就绪的裸 TCP：调用方随后直接读写目标协议字节。
pub async fn dial_via_upstream(
    upstream: &Upstream,
    host: &str,
    port: u16,
    timeout: Duration,
) -> std::io::Result<TcpStream> {
    let mut stream = connect_tcp(upstream, timeout).await?;
    match upstream.scheme {
        UpstreamScheme::Http => http_connect_tunnel(&mut stream, host, port, timeout).await?,
        UpstreamScheme::Socks5 => socks5_handshake(&mut stream, host, port, timeout).await?,
    }
    Ok(stream)
}

/// 只连到上游本身（不做协议握手）：普通 HTTP 经 http 上游时直接在这条连接上
/// 以 absolute-form 发请求（标准 HTTP 代理转发，不 CONNECT——部分代理只放行 443 的 CONNECT）
pub async fn connect_tcp(upstream: &Upstream, timeout: Duration) -> std::io::Result<TcpStream> {
    let stream = tokio::time::timeout(
        timeout,
        TcpStream::connect((upstream.host.as_str(), upstream.port)),
    )
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("连接上游代理 {} 超时", upstream.to_url()),
        )
    })?
    .map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("连接上游代理 {} 失败: {e}", upstream.to_url()),
        )
    })?;
    Ok(stream)
}

/// HTTP 上游：`CONNECT host:port` → 读到响应头 → 必须 200。
/// 逐字节读到 `\r\n\r\n`：CONNECT 200 之后隧道内不会有上游先发的字节，不存在残留
async fn http_connect_tunnel(
    stream: &mut TcpStream,
    host: &str,
    port: u16,
    timeout: Duration,
) -> std::io::Result<()> {
    // IPv6 字面量的 authority 必须带方括号（split_host_port 已去掉），否则 `CONNECT 2606::1:443` 非法
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    stream
        .write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await?;
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    tokio::time::timeout(timeout, async {
        while buf.len() < 8 * 1024 {
            let n = stream.read(&mut byte).await?;
            if n == 0 {
                break;
            }
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        Ok::<_, std::io::Error>(())
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "等待上游代理 CONNECT 应答超时"))??;
    let head = String::from_utf8_lossy(&buf);
    let status_line = head.lines().next().unwrap_or_default().to_string();
    // 状态行第二段必须是 200（"200 Connection established"）；逐字节读无越界风险
    if status_line.split_whitespace().nth(1) != Some("200") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("上游代理拒绝 CONNECT {host}:{port}: {status_line}"),
        ));
    }
    Ok(())
}

/// SOCKS5 上游（无认证）：问候 `05 01 00` → `05 00`；CONNECT（域名 / IPv4 / IPv6 按字面量
/// 选 ATYP）→ 成功应答。整个握手与 http 上游同构地整体限时：上游 accept 后假死
/// 不能让每条连接挂到 Chrome 自己放弃
async fn socks5_handshake(
    stream: &mut TcpStream,
    host: &str,
    port: u16,
    timeout: Duration,
) -> std::io::Result<()> {
    let host = host.trim_matches(['[', ']']).to_string();
    let host_bytes = host.as_bytes();
    if host_bytes.len() > 255 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "目标主机名过长（SOCKS5 域名型上限 255）",
        ));
    }
    tokio::time::timeout(timeout, socks5_exchange(stream, &host, host_bytes, port))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "等待上游 SOCKS5 代理应答超时")
        })?
}

/// 握手报文交换（由 socks5_handshake 整体限时）
async fn socks5_exchange(
    stream: &mut TcpStream,
    host: &str,
    host_bytes: &[u8],
    port: u16,
) -> std::io::Result<()> {
    // 问候：VER=5 NMETHODS=1 METHODS=00（无认证）→ 应答 05 00
    stream.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut greet = [0u8; 2];
    stream.read_exact(&mut greet).await?;
    if greet != [0x05, 0x00] {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "上游 SOCKS5 代理不接受无认证连接",
        ));
    }
    // CONNECT：地址字段按字面量类型选 ATYP——IP 字面量送 0x01/0x04 字节（交给上游按域名
    // "解析"一个 IP 字面量并不可靠），域名才用 0x03 由上游解析
    let mut req = Vec::with_capacity(22);
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&v4.octets());
    } else if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&v6.octets());
    } else {
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[1] != 0x00 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("上游 SOCKS5 连接 {host}:{port} 失败，代码 {}", head[1]),
        ));
    }
    let addr_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => stream.read_u8().await? as usize,
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("上游 SOCKS5 返回了未知地址类型 {other}"),
            ))
        }
    };
    let mut rest = vec![0u8; addr_len + 2];
    stream.read_exact(&mut rest).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_http_and_socks5_with_default_ports() {
        assert_eq!(
            parse_upstream("http://127.0.0.1:8899").unwrap(),
            Some(Upstream { scheme: UpstreamScheme::Http, host: "127.0.0.1".into(), port: 8899 })
        );
        assert_eq!(
            parse_upstream(" socks5://localhost ").unwrap(),
            Some(Upstream { scheme: UpstreamScheme::Socks5, host: "localhost".into(), port: 1080 }),
            "空白裁剪 + socks5 默认端口 1080"
        );
        assert_eq!(
            parse_upstream("http://proxy.corp").unwrap().unwrap().port,
            80,
            "http 默认端口 80"
        );
        assert_eq!(
            parse_upstream("socks5://[::1]:1081").unwrap().unwrap().host,
            "::1",
            "IPv6 字面量去方括号（TcpStream::connect 直接可用）"
        );
    }

    /// 空串 = 直连；非法值逐一可解释（不静默回退成直连——配置拼错却悄悄直连比报错难排查）
    #[test]
    fn parse_rejects_invalid_and_empty_means_direct() {
        assert_eq!(parse_upstream("").unwrap(), None);
        assert_eq!(parse_upstream("   ").unwrap(), None);
        assert!(parse_upstream("127.0.0.1:8899").is_err(), "缺 scheme");
        assert!(parse_upstream("https://127.0.0.1:8899").is_err(), "不支持 https 上游");
        assert!(parse_upstream("http://user:pw@127.0.0.1:8899").is_err(), "不支持认证");
        assert!(parse_upstream("http://").is_err(), "缺主机");
    }

    /// socks5 握手端到端（假 SOCKS5 服务端）：无认证 + 域名型地址，握手后裸字节直达目标
    #[tokio::test]
    async fn socks5_dial_handshake_end_to_end() {
        let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = echo.accept().await else { break };
                tokio::spawn(async move {
                    let mut b = [0u8; 64];
                    let Ok(n) = s.read(&mut b).await else { return };
                    let _ = s.write_all(&b[..n]).await;
                });
            }
        });
        let srv = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let srv_port = srv.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = srv.accept().await else { break };
                tokio::spawn(async move {
                    let mut g = [0u8; 2];
                    if c.read_exact(&mut g).await.is_err() { return; }
                    // 问候 = VER + NMETHODS + METHODS[NMETHODS]：方法列表字节必须读掉，否则后续错位
                    let mut methods = vec![0u8; g[1] as usize];
                    if c.read_exact(&mut methods).await.is_err() { return; }
                    let _ = c.write_all(&[0x05, 0x00]).await;
                    let mut h = [0u8; 4];
                    if c.read_exact(&mut h).await.is_err() { return; }
                    let mut len = [0u8; 1];
                    let _ = c.read_exact(&mut len).await;
                    let mut host = vec![0u8; len[0] as usize];
                    let _ = c.read_exact(&mut host).await;
                    let mut pb = [0u8; 2];
                    let _ = c.read_exact(&mut pb).await;
                    let Ok(mut up) = tokio::net::TcpStream::connect(("127.0.0.1", u16::from_be_bytes(pb))).await else { return };
                    let _ = c.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
                });
            }
        });
        let u = Upstream { scheme: UpstreamScheme::Socks5, host: "127.0.0.1".into(), port: srv_port };
        let mut s = match dial_via_upstream(&u, "whatever.test", echo_port, Duration::from_secs(3)).await {
            Ok(s) => s,
            Err(e) => panic!("dial failed: {e}"),
        };
        s.write_all(b"ping\n").await.unwrap();
        let mut got = [0u8; 8];
        let n = s.read(&mut got).await.unwrap();
        assert_eq!(&got[..n], b"ping\n", "握手后裸字节直达目标并原样返回");
    }

    /// 回环判定必须覆盖 unspecified 与 IPv4-mapped IPv6：0.0.0.0 / [::] /
    /// [::ffff:127.0.0.1] 若误判非回环，可绕过 check_loopback_collision / reserved_ports /
    /// server 自连防护，未命中流量连回实例代理递归直到 fd 耗尽。
    #[test]
    fn is_loopback_covers_unspecified_and_mapped_ipv6() {
        let upstream = |host: &str| Upstream {
            scheme: UpstreamScheme::Http,
            host: host.to_string(),
            port: 8899,
        };
        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "127.0.0.53",
            "0.0.0.0",
            "::1",
            "[::1]",
            "::",
            "[::]",
            "::ffff:127.0.0.1",
            "[::ffff:127.0.0.1]",
            "::ffff:0.0.0.0",
            "[::ffff:0.0.0.0]",
        ] {
            assert!(upstream(host).is_loopback(), "{host} 应判定为回环");
        }
        for host in [
            "192.0.2.10",
            "198.51.100.7",
            "example.com",
            "::ffff:192.0.2.10",
            "[2001:db8::1]",
        ] {
            assert!(!upstream(host).is_loopback(), "{host} 不应判定为回环");
        }
    }

    /// 回写设置字符串（错误信息里能让用户一眼看出用的哪个上游）
    #[test]
    fn to_url_round_trips() {
        let u = parse_upstream("socks5://127.0.0.1:1080").unwrap().unwrap();
        assert_eq!(u.to_url(), "socks5://127.0.0.1:1080");
    }
}
