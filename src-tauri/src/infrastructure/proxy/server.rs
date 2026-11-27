//! 单条代理连接的协议处理：读首块 → 分流 CONNECT / 普通 HTTP → 建隧道。
//!
//! 协议范围对齐参考项目 <internal-app>，刻意不做（首版取舍，理由留痕）：
//! - mock / MITM：CONNECT 只做 TCP 隧道不解密，改写 https 内容需根证书注入，
//!   超出「hosts 注入」目标；页面级拦截已由 fetch_mock.rs（CDP agent）承担
//! - 上游代理 / SOCKS：未命中规则直接走系统 DNS 直连；内网经上游出口的场景
//!   由环境 startupArgs 覆盖 `--proxy-server`（逃生口已存在，不重复造）
//! - 规则语法：规则是上游已解析好的 HostRules，本层只做查表

use std::sync::Arc;
use std::time::Duration;

use std::sync::RwLock;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::domain::hosts::HostRules;

/// 读首块的目标大小：足以覆盖「请求行 + 头」的常见形态
const FIRST_CHUNK: usize = 8 * 1024;
/// 头部总量上限：超过仍未见到 `\r\n\r\n` 视为畸形/恶意，关闭连接
const MAX_HEAD: usize = 64 * 1024;
/// 建连超时（含规则命中后的映射 IP 与未命中的系统 DNS 解析）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 已完整到达的请求头
struct Head {
    /// 原始头部字节（含结尾 `\r\n\r\n`）：普通 HTTP 转发时改写后发上游
    raw: Vec<u8>,
    /// 头结束之后已读到的字节（body 前缀）。TCP 不保证头与 body 分段到达：
    /// POST/PUT 的几百字节头 + body 常在同一段里；读首块时必须把它们留下，
    /// 否则 body 字节丢失 → 上游等 body 到超时（表单提交 / XHR POST 全部挂起）
    body_prefix: Vec<u8>,
    /// 请求行三段：method、target、version
    method: String,
    target: String,
    /// `Host:` 头的值（无则空串；origin-form 时是唯一的目标线索）
    host_header: String,
}

/// 规则表：std 同步锁——查表是微秒级且从不跨 await 持有（lookup 结果在 await 前
/// 已 clone 成 String），同步锁避免 blocking_write 在 async 上下文的隐患
type Rules = Arc<RwLock<HostRules>>;

/// 处理一条入站连接。所有错误只记日志（连接级故障不应影响 accept loop）。
pub(super) async fn handle(mut client: TcpStream, rules: Rules) {
    let head = match read_head(&mut client).await {
        Ok(Some(h)) => h,
        Ok(None) => return, // 对端在发任何字节前关闭
        Err(e) => {
            tracing::debug!("[proxy] 读首块失败，关闭连接: {e}");
            return;
        }
    };

    if head.method.eq_ignore_ascii_case("CONNECT") {
        if let Err(e) = tunnel_connect(&mut client, &head.target, rules).await {
            tracing::debug!("[proxy] CONNECT {} 失败: {e}", head.target);
        }
        return;
    }

    // 普通 HTTP（absolute-form 或 origin-form + Host 头）
    if let Err(e) = plain_http(&mut client, &head, rules).await {
        tracing::debug!("[proxy] {} {} 转发失败: {e}", head.method, head.target);
    }
}

/// 读到 `\r\n\r\n` 为止；首块 8KiB 内未完整则继续读，总量超 64KiB 放弃。
/// 返回 None = 对端在发任何字节前关闭。
async fn read_head(client: &mut TcpStream) -> std::io::Result<Option<Head>> {
    let mut buf = Vec::with_capacity(FIRST_CHUNK);
    let mut chunk = [0u8; FIRST_CHUNK];
    loop {
        let n = client.read(&mut chunk).await?;
        if n == 0 {
            // 已读到部分字节但对端关闭：畸形请求，按「无请求」处理
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(head_len) = find_head_end(&buf) {
            // 头之后的字节是 body 前缀，必须随请求一起转发（见 Head.body_prefix）
            let body_prefix = buf.split_off(head_len);
            return Ok(Some(parse_head(buf, body_prefix)?));
        }
        if buf.len() >= MAX_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "请求头超过 64KiB 仍未结束",
            ));
        }
        // 尾部不足 3 字节时 `\r\n\r\n` 可能跨块：已读内容全部保留，继续读
    }
}

/// 头部结束偏移（`\r\n\r\n` 之后的下标）；未出现 None
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
}

/// 请求行三段 + Host 头。请求行畸形（段数不为 3）→ InvalidData（关闭连接）。
fn parse_head(raw: Vec<u8>, body_prefix: Vec<u8>) -> std::io::Result<Head> {
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split("\r\n");
    let line: Vec<String> = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if line.len() != 3 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "请求行畸形",
        ));
    }
    let mut host_header = String::new();
    for l in lines {
        if let Some((name, value)) = l.split_once(':') {
            if name.trim().eq_ignore_ascii_case("host") {
                host_header = value.trim().to_string();
                break;
            }
        }
    }
    Ok(Head {
        raw,
        body_prefix,
        method: line[0].clone(),
        target: line[1].clone(),
        host_header,
    })
}

/// `CONNECT host:port`：查表 → 连映射 IP:port（未命中直连）→ 回 200 → 双向透传。
/// 先写 200 再 copy：Chrome 收到 200 才开始 TLS ClientHello，顺序不能反。
async fn tunnel_connect(
    client: &mut TcpStream,
    target: &str,
    rules: Rules,
) -> std::io::Result<()> {
    let (host, port) = split_host_port(target).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "CONNECT 目标缺端口")
    })?;
    let upstream = connect_upstream(&host, port, &rules).await?;
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    copy(client, upstream).await
}

/// 非 CONNECT：目标来自 absolute-form 请求行（`http://host[:port]/path`）或
/// `Host:` 头（origin-form）。请求行改 origin-form、去 `Proxy-Connection`，
/// 转发已读首块后进入双向 copy。
async fn plain_http(
    client: &mut TcpStream,
    head: &Head,
    rules: Rules,
) -> std::io::Result<()> {
    let authority = authority_of(head).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "普通 HTTP 请求无 Host",
        )
    })?;
    let (host, port) = split_host_port(&authority)
        .or_else(|| split_host_port(&format!("{authority}:80")))
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "HTTP 请求目标无法解析")
        })?;
    let mut upstream = connect_upstream(&host, port, &rules).await?;
    upstream.write_all(&rewrite_request(head)).await?;
    if !head.body_prefix.is_empty() {
        upstream.write_all(&head.body_prefix).await?;
    }
    copy(client, upstream).await
}

/// 请求目标 authority（`host[:port]`）：absolute-form 取请求行，否则取 Host 头
fn authority_of(head: &Head) -> Option<String> {
    let t = head.target.as_str();
    if let Some(rest) = t.strip_prefix("http://") {
        let end = rest.find('/').unwrap_or(rest.len());
        return Some(rest[..end].to_string());
    }
    // https 不会以 absolute-form 出现（走 CONNECT，TLS 在隧道里）；
    // origin-form 时 Host 头是唯一线索
    (!head.host_header.is_empty()).then(|| head.host_header.clone())
}

/// 规则查表 → 连映射 IP（未命中则按原 host 走系统 DNS）。建连整体限时 15s。
async fn connect_upstream(host: &str, port: u16, rules: &Rules) -> std::io::Result<TcpStream> {
    let mapped = rules.read().unwrap().lookup(host).map(str::to_string);
    let target = mapped.as_deref().unwrap_or(host);
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((target, port))).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(std::io::Error::new(
            e.kind(),
            format!("连接 {host}:{port}（→ {target}）失败: {e}"),
        )),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("连接 {host}:{port}（→ {target}）超时"),
        )),
    }
}

/// 双向透传。任一方向 EOF/错误即结束（Chrome 自会按需重连）；
/// 不设总超时——长连接 / SSE 必须活着
async fn copy(client: &mut TcpStream, upstream: TcpStream) -> std::io::Result<()> {
    let mut upstream = upstream;
    let _ = tokio::io::copy_bidirectional(client, &mut upstream).await;
    Ok(())
}

/// 改写后的请求：请求行换 origin-form（保留 method/version），去逐跳头
/// `Proxy-Connection`（上游收到会误以为本代理与它之间还有一跳），其余原样
fn rewrite_request(head: &Head) -> Vec<u8> {
    let text = String::from_utf8_lossy(&head.raw);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    let method = parts.first().copied().unwrap_or("");
    let version = parts.get(2).copied().unwrap_or("HTTP/1.1");
    let path = request_path(&head.target);

    let mut out = Vec::with_capacity(head.raw.len());
    out.extend_from_slice(format!("{method} {path} {version}\r\n").as_bytes());
    for line in lines {
        // raw 以 `\r\n\r\n` 结尾，split 后尾部有两个空串（两个分隔符各产一个）：
        // 全部跳过，结束空行由循环后统一补一个——否则上游收到多余空行会当作
        // body 首字节
        if line.is_empty() {
            continue;
        }
        let name = line.split(':').next().unwrap_or("").trim();
        if name.eq_ignore_ascii_case("proxy-connection") {
            continue;
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// 请求行 target → path（absolute-form 去 scheme+authority；origin-form 原样）
fn request_path(target: &str) -> &str {
    match target.find("://") {
        Some(i) => {
            let rest = &target[i + 3..];
            match rest.find('/') {
                Some(j) => &rest[j..],
                None => "/",
            }
        }
        None => target,
    }
}

/// `host:port` → (host, port)。IPv6 字面量 `[::1]:443` 的方括号一并去掉；
/// 不带端口 → None（由调用方决定默认端口）
fn split_host_port(s: &str) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let port = rest[end + 1..].strip_prefix(':')?;
        return Some((host.to_string(), port.parse().ok()?));
    }
    let (host, port) = s.rsplit_once(':')?;
    Some((host.to_string(), port.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(raw: &str) -> Head {
        parse_head(raw.as_bytes().to_vec(), Vec::new()).unwrap()
    }

    /// 请求头跨首块边界仍能拼回：`\r\n\r\n` 落在两个 read 之间不丢字节
    #[test]
    fn head_end_spans_chunks() {
        let buf = b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\nbody";
        // 14（请求行）+ 2 + 12（Host 行）+ 2 + 2（空行）= 32，指向 body 首字节
        assert_eq!(find_head_end(buf), Some(32));
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n"), None, "未到空行");
        assert!(find_head_end(b"GET / HTTP/1.1\r\nHost: a.test\r\n").is_none());
        assert!(find_head_end(b"").is_none());
    }

    /// 畸形请求行（段数不为 3）必须拒绝：否则后续 split_host_port 会把空串当 host
    #[test]
    fn malformed_request_line_rejected() {
        assert!(parse_head(b"GET /\r\n\r\n".to_vec(), Vec::new()).is_err());
        assert!(parse_head(b"\r\n\r\n".to_vec(), Vec::new()).is_err());
        let h = head("GET http://a.test/x HTTP/1.1\r\nHost: a.test\r\nProxy-Connection: keep-alive\r\n\r\n");
        assert_eq!(h.method, "GET");
        assert_eq!(h.target, "http://a.test/x");
        assert_eq!(h.host_header, "a.test", "Host 头大小写不敏感匹配");
    }

    /// authority 提取：absolute-form 优先请求行；origin-form 回退 Host 头；
    /// 两者皆无 → None（调用方关闭连接）。https 的 absolute-form 不存在，
    /// 出现也只按 Host 头处理（不会误把它当 authority）
    #[test]
    fn authority_prefers_absolute_form() {
        let abs = head("GET http://abs.test:8080/p?q HTTP/1.1\r\nHost: ignored.test\r\n\r\n");
        assert_eq!(authority_of(&abs).as_deref(), Some("abs.test:8080"));
        let origin = head("GET /p HTTP/1.1\r\nHost: origin.test\r\n\r\n");
        assert_eq!(authority_of(&origin).as_deref(), Some("origin.test"));
        let none = head("GET /p HTTP/1.1\r\n\r\n");
        assert!(authority_of(&none).is_none());
    }

    /// host:port 拆分：IPv6 字面量、裸 host（调用方补默认端口）、非法端口
    #[test]
    fn split_host_port_forms() {
        assert_eq!(
            split_host_port("a.test:443"),
            Some(("a.test".into(), 443))
        );
        assert_eq!(
            split_host_port("[2606:4700::1]:8443"),
            Some(("2606:4700::1".into(), 8443)),
            "IPv6 字面量去方括号"
        );
        assert!(split_host_port("a.test").is_none(), "无端口由调用方补默认");
        assert!(split_host_port("a.test:abc").is_none());
    }

    /// 改写：absolute-form → origin-form（path+query 保留），Proxy-Connection 剔除，
    /// 其余头原样，结尾恰好一个空行（raw 尾部的两个空串必须跳过，再多补一行
    /// 上游就会把空行当 body 首字节）
    #[test]
    fn rewrite_to_origin_form_and_drop_hop_by_hop() {
        let h = head(
            "GET http://a.test/p?q=1 HTTP/1.1\r\nHost: a.test\r\nProxy-Connection: keep-alive\r\nX-K: v\r\n\r\n",
        );
        let out = String::from_utf8(rewrite_request(&h)).unwrap();
        assert_eq!(
            out,
            "GET /p?q=1 HTTP/1.1\r\nHost: a.test\r\nX-K: v\r\n\r\n",
            "origin-form + 剔除 Proxy-Connection + 单空行结尾"
        );
        // origin-form 原样
        let o = head("POST /api HTTP/1.1\r\nHost: a.test\r\nContent-Length: 0\r\n\r\n");
        assert!(String::from_utf8(rewrite_request(&o)).unwrap().starts_with("POST /api HTTP/1.1\r\n"));
        // absolute-form 无 path → "/"
        let bare = head("GET http://a.test HTTP/1.1\r\nHost: a.test\r\n\r\n");
        assert!(String::from_utf8(rewrite_request(&bare)).unwrap().starts_with("GET / HTTP/1.1\r\n"));
        assert_eq!(request_path("/x"), "/x");
    }
}
