//! 单条代理连接的协议处理：读首块 → 分流 CONNECT / 普通 HTTP → 建隧道。
//!
//! 协议范围刻意收窄（首版取舍，理由留痕）：
//! - mock / MITM：CONNECT 只做 TCP 隧道不解密，改写 https 内容需根证书注入，
//!   超出「hosts 注入」目标；页面级拦截已由 fetch_mock.rs（CDP agent）承担
//! - 规则语法：规则是上游已解析好的 HostRules，本层只做查表
//! - 上游代理（可选，全局）：命中规则的流量直连映射 IP、**永不经上游**；未命中的
//!   经上游（http CONNECT 隧道 / socks5 / 普通 HTTP 以 absolute-form 原样交 http
//!   上游）或直连（系统解析）。协议细节见 [`super::upstream`]
//!
//! 一条客户端连接只服务一个请求：Chrome 对同一目标主机会复用代理连接（keep-alive），
//! 复用连接上的后续请求是 absolute-form 且带 `Proxy-Connection`——本层只改写首个
//! 请求，后续请求若原样透传，Vite/Express 等按 `req.url` 路由的 Node 服务会 404
//! （真机实测：首个请求 origin-form、同连接后续请求 absolute-form）。处理：转发时
//! 以 `Connection: close` 请求上游，**并把上游响应头改写为 `Connection: close`**
//! 再交给 Chrome——后者才是决定 Chrome 不复用的依据，不能指望上游遵守请求侧声明
//! （真机实测：Node 服务显式回 keep-alive 时 Chrome 照样复用，后续请求撞到已关闭的
//! 上游得 400）。每个请求都经完整的改写路径；响应体帧（Content-Length/chunked）
//! 不解析，头之后原样双向透传

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::domain::hosts::HostRules;
use crate::domain::proxy_log::{
    normalize_log_host, now_iso, sanitize_url, summarize_error, HostHitStat, ProxyKind,
    ProxyLogEntry,
};

use super::log::ProxyLogStore;
use super::upstream::{connect_tcp, dial_via_upstream, Upstream, UpstreamScheme};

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
pub(super) type Rules = Arc<RwLock<HostRules>>;
/// 上游引用：全局一项，所有实例代理共享；建连时现读，set_upstream 即时生效
pub(super) type UpstreamRef = Arc<RwLock<Option<Upstream>>>;
/// hosts 命中统计：键为归一化 host；仅命中规则并成功建连的转发才更新
pub(super) type Hits = Arc<RwLock<HashMap<String, HostHitStat>>>;

/// 单实例代理的共享请求处理上下文（规则 / 上游 / 命中统计 / 日志存储）
pub(super) struct ProxyCtx {
    pub(super) rules: Rules,
    pub(super) upstream: UpstreamRef,
    pub(super) hits: Hits,
    pub(super) logs: Arc<ProxyLogStore>,
}

/// 处理一条入站连接。所有错误只记日志（连接级故障不应影响 accept loop）。
/// `self_port`：本代理监听端口，用于拒绝「回环上游指向自己」的回环建连（见 connect_upstream）。
pub(super) async fn handle(mut client: TcpStream, ctx: Arc<ProxyCtx>, self_port: u16) {
    let head = match read_head(&mut client).await {
        Ok(Some(h)) => h,
        Ok(None) => return, // 对端在发任何字节前关闭
        Err(e) => {
            // 头超限 / 对端中途断开：对端在讲 HTTP，给 502 让 Chrome 显示明确的错误页
            tracing::debug!("[proxy] 读请求头失败: {e}");
            let _ = client.write_all(BAD_GATEWAY).await;
            return;
        }
    };

    if head.method.eq_ignore_ascii_case("CONNECT") {
        if let Err(e) = tunnel_connect(&mut client, &head.target, &ctx, self_port).await {
            tracing::warn!("[proxy] CONNECT {} 失败: {e}", head.target);
        }
        return;
    }

    // 普通 HTTP（absolute-form 或 origin-form + Host 头）；日志只记 method + authority，不记 path/query
    let authority = authority_of(&head).unwrap_or_default();
    if let Err(e) = plain_http(client, &head, &ctx, self_port).await {
        tracing::warn!("[proxy] {} {authority} 转发失败: {e}", head.method);
    }
}

/// 写入一条代理日志（不变量：日志写入的任何失败都不得影响转发行为）
#[allow(clippy::too_many_arguments)]
fn record_entry(
    ctx: &ProxyCtx,
    started: Instant,
    kind: ProxyKind,
    method: &str,
    host: &str,
    url: &str,
    status: Option<u16>,
    upstream: &str,
    error: Option<String>,
) {
    let entry = ProxyLogEntry {
        ts: now_iso(),
        kind,
        method: method.to_string(),
        host: normalize_log_host(host),
        url: sanitize_url(url),
        status,
        duration_ms: Some(started.elapsed().as_millis() as u64),
        upstream: upstream.to_string(),
        error: error.map(|e| summarize_error(&e)),
    };
    ctx.logs.record(entry);
}

/// 更新 hosts 命中统计（仅成功转发到映射 IP 的连接调用；键与查表同口径）
fn record_hit(ctx: &ProxyCtx, configured_ip: &str, host: &str, peer: std::io::Result<std::net::SocketAddr>) {
    let peer_addr = peer.map(|a| a.to_string()).unwrap_or_default();
    let now = now_iso();
    if let Ok(mut hits) = ctx.hits.write() {
        let stat = hits
            .entry(normalize_log_host(host))
            .or_insert_with(|| HostHitStat {
                configured_ip: configured_ip.to_string(),
                last_peer_addr: peer_addr.clone(),
                hits: 0,
                last_hit_at: String::new(),
            });
        stat.configured_ip = configured_ip.to_string();
        stat.last_peer_addr = peer_addr;
        stat.hits += 1;
        stat.last_hit_at = now;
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

/// 上游建连失败的应答：标准 502 让 Chrome 显示明确的代理/网关错误页。
/// 不写直接关连接时 Chrome 只报 `ERR_EMPTY_RESPONSE`（"目标未发送任何数据"），
/// 把「映射 IP 连不上 / 域名不存在」误显成「服务器挂了」，排查 hosts 时误导方向
const BAD_GATEWAY: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// `CONNECT host:port`：查表 → 连映射 IP:port（未命中直连）→ 回 200 → 双向透传。
/// 先写 200 再 copy：Chrome 收到 200 才开始 TLS ClientHello，顺序不能反。
/// 建连失败回 502（Chrome 显示 ERR_TUNNEL_CONNECTION_FAILED 类错误，而非空响应）
async fn tunnel_connect(
    client: &mut TcpStream,
    target: &str,
    ctx: &ProxyCtx,
    self_port: u16,
) -> std::io::Result<()> {
    let started = Instant::now();
    let (host, port) = match split_host_port(target) {
        Some(hp) => hp,
        None => {
            let _ = client.write_all(BAD_GATEWAY).await;
            let err = std::io::Error::new(std::io::ErrorKind::InvalidData, "CONNECT 目标缺端口");
            record_entry(
                ctx,
                started,
                ProxyKind::Error,
                "CONNECT",
                target,
                &format!("https://{target}"),
                None,
                "",
                Some(err.to_string()),
            );
            return Err(err);
        }
    };
    let url = format!("https://{host}:{port}");
    let route = match resolve_route(&host, port, &ctx.rules, &ctx.upstream, Dial::Tunnel, self_port) {
        Ok(r) => r,
        Err(e) => {
            let _ = client.write_all(BAD_GATEWAY).await;
            record_entry(
                ctx,
                started,
                ProxyKind::Error,
                "CONNECT",
                &host,
                &url,
                None,
                "",
                Some(e.to_string()),
            );
            return Err(e);
        }
    };
    let remote = match dial_route(&host, port, &route).await {
        Ok(c) => c,
        Err(e) => {
            let _ = client.write_all(BAD_GATEWAY).await;
            record_entry(
                ctx,
                started,
                ProxyKind::Error,
                "CONNECT",
                &host,
                &url,
                None,
                &route.upstream,
                Some(e.to_string()),
            );
            return Err(e);
        }
    };
    if let Some(ip) = &route.mapped_ip {
        record_hit(ctx, ip, &host, remote.stream.peer_addr());
    }
    if let Err(e) = client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
    {
        record_entry(
            ctx,
            started,
            route.kind,
            "CONNECT",
            &host,
            &url,
            None,
            &route.upstream,
            Some(e.to_string()),
        );
        return Err(e);
    }
    let result = copy(client, remote.stream).await;
    record_entry(
        ctx,
        started,
        route.kind,
        "CONNECT",
        &host,
        &url,
        None,
        &route.upstream,
        result.as_ref().err().map(|e| e.to_string()),
    );
    result
}

/// 非 CONNECT：目标来自 absolute-form 请求行（`http://host[:port]/path`）或
/// `Host:` 头（origin-form）。去逐跳头并以 `Connection: close` 转发：直连 / socks5
/// 上游 / 命中映射时请求行改 origin-form；经 http 上游时保持 absolute-form
/// （上游按目标主机路由，改写反而不合法）。上游响应头同样改写为 `Connection: close`
/// （Chrome 据此不复用本连接），之后进入双向 copy。
///
/// 请求体（client → 上游）必须与响应读取**并发**：服务端通常读完 body 才回响应头
/// （Nginx/Tomcat/Express 对 >首块的 POST 都如此，`Expect: 100-continue` 更是等
/// 100 才发 body），串行「先等响应头再 copy」会互相等待到超时。
/// WebSocket 升级（请求带 `Upgrade`）例外：头原样透传，101 之后两向持续到任一侧关闭。
fn request_url(head: &Head, authority: &str) -> String {
    let target = head.target.as_str();
    if target.starts_with("http://") || target.starts_with("https://") {
        return target.to_string();
    }
    let path = if target.starts_with('/') {
        target.to_string()
    } else {
        format!("/{target}")
    };
    if authority.is_empty() {
        format!("http://{path}")
    } else {
        format!("http://{authority}{path}")
    }
}

async fn plain_http(
    client: TcpStream,
    head: &Head,
    ctx: &ProxyCtx,
    self_port: u16,
) -> std::io::Result<()> {
    let started = Instant::now();
    let method = head.method.clone();
    let authority = match authority_of(head) {
        Some(a) => a,
        None => {
            let mut client = client;
            let _ = client.write_all(BAD_GATEWAY).await;
            let err = std::io::Error::new(std::io::ErrorKind::InvalidData, "普通 HTTP 请求无 Host");
            record_entry(
                ctx,
                started,
                ProxyKind::Error,
                &method,
                "",
                &request_url(head, ""),
                None,
                "",
                Some(err.to_string()),
            );
            return Err(err);
        }
    };
    let url = request_url(head, &authority);
    let (host, port) = match split_host_port(&authority)
        .or_else(|| split_host_port(&format!("{authority}:80")))
    {
        Some(hp) => hp,
        None => {
            let mut client = client;
            let _ = client.write_all(BAD_GATEWAY).await;
            let err = std::io::Error::new(std::io::ErrorKind::InvalidData, "HTTP 请求目标无法解析");
            record_entry(
                ctx,
                started,
                ProxyKind::Error,
                &method,
                &authority,
                &url,
                None,
                "",
                Some(err.to_string()),
            );
            return Err(err);
        }
    };
    let route = match resolve_route(&host, port, &ctx.rules, &ctx.upstream, Dial::PlainHttp, self_port) {
        Ok(r) => r,
        Err(e) => {
            let mut client = client;
            let _ = client.write_all(BAD_GATEWAY).await;
            record_entry(
                ctx,
                started,
                ProxyKind::Error,
                &method,
                &host,
                &url,
                None,
                "",
                Some(e.to_string()),
            );
            return Err(e);
        }
    };
    let connected = dial_route(&host, port, &route).await;
    let remote = match connected {
        Ok(c) => c,
        Err(e) => {
            let mut client = client;
            let _ = client.write_all(BAD_GATEWAY).await;
            record_entry(
                ctx,
                started,
                ProxyKind::Error,
                &method,
                &host,
                &url,
                None,
                &route.upstream,
                Some(e.to_string()),
            );
            return Err(e);
        }
    };
    if let Some(ip) = &route.mapped_ip {
        record_hit(ctx, ip, &host, remote.stream.peer_addr());
    }
    let via_http_upstream = remote.via_http_upstream;
    let (mut remote_rd, mut remote_wr) = remote.stream.into_split();
    // 头 + 已读到的 body 前缀一次写出（少一个 TCP 段，也避免对端只读到半截）
    let mut request = rewrite_request(head, via_http_upstream);
    request.extend_from_slice(&head.body_prefix);
    if let Err(e) = remote_wr.write_all(&request).await {
        let mut client = client;
        let _ = client.write_all(BAD_GATEWAY).await;
        record_entry(
            ctx,
            started,
            route.kind,
            &method,
            &host,
            &url,
            None,
            &route.upstream,
            Some(e.to_string()),
        );
        return Err(e);
    }
    let (mut client_rd, mut client_wr) = client.into_split();
    // 请求体 client → 上游（剩余 body；首块前缀已写）。结束时 shutdown 上游写半：
    // 读到 EOF 才响应的服务端依赖这个半关闭
    let body_pump = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut client_rd, &mut remote_wr).await;
        let _ = remote_wr.shutdown().await;
    });
    // 响应：头改写（1xx 透传 / 101 原样）→ body 直到上游 EOF（上游已 Connection: close）
    let forwarded = async {
        let (body_prefix, status) = forward_response_head(&mut remote_rd, &mut client_wr).await?;
        if !body_prefix.is_empty() {
            client_wr.write_all(&body_prefix).await?;
        }
        tokio::io::copy(&mut remote_rd, &mut client_wr).await?;
        client_wr.shutdown().await?;
        Ok::<u16, std::io::Error>(status)
    };
    let result = forwarded.await;
    // 响应结束即连接结束（普通 HTTP 一连接一请求；WebSocket 为对端关闭）：
    // 不等 client→上游那一向自然 EOF，否则 Chrome 不关连接时任务悬挂
    body_pump.abort();
    let status = result
        .as_ref()
        .ok()
        .copied()
        .and_then(|s| (s != 0).then_some(s));
    let error = result.as_ref().err().map(|e| e.to_string());
    record_entry(
        ctx,
        started,
        route.kind,
        &method,
        &host,
        &url,
        status,
        &route.upstream,
        error,
    );
    result.map(|_| ())
}

/// 读上游响应头直到 `\r\n\r\n`（上限同 MAX_HEAD），返回 (头部原始字节含结尾, 之后的 body 前缀)
async fn read_upstream_head<R: AsyncRead + Unpin>(
    upstream: &mut R,
) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(FIRST_CHUNK);
    let mut chunk = [0u8; FIRST_CHUNK];
    loop {
        let n = upstream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "上游在响应头结束前关闭连接",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(head_len) = find_head_end(&buf) {
            let body_prefix = buf.split_off(head_len);
            return Ok((buf, body_prefix));
        }
        if buf.len() >= MAX_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "响应头超过 64KiB 仍未结束",
            ));
        }
    }
}

/// 上游响应头 → 客户端：1xx 过渡响应原样透传并继续读；101 Switching Protocols
/// 原样透传（`Connection: Upgrade` 必须保留，否则客户端拒绝升级）；其余最终响应头
/// 改写为 `Connection: close`（去 Connection/Keep-Alive/Proxy-Connection）。返回 body 前缀。
/// 这是「一条连接一个请求」的落点：Chrome 只认响应头的 Connection 决定是否复用
async fn forward_response_head<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    upstream: &mut R,
    client: &mut W,
) -> std::io::Result<(Vec<u8>, u16)> {
    loop {
        let (raw, body_prefix) = read_upstream_head(upstream).await?;
        let status = response_status(&raw);
        if status == 101 {
            client.write_all(&raw).await?;
            return Ok((body_prefix, status));
        }
        if (100..200).contains(&status) {
            client.write_all(&raw).await?;
            continue;
        }
        client.write_all(&rewrite_response_head(&raw)).await?;
        return Ok((body_prefix, status));
    }
}

/// 状态行第二段（`HTTP/1.1 200 OK` → 200）；畸形 → 0
fn response_status(raw: &[u8]) -> u16 {
    String::from_utf8_lossy(raw)
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// 响应头改写：状态行与其余头原样，逐跳头（Connection/Keep-Alive/Proxy-Connection）
/// 剔除，追加 `Connection: close`，结尾恰好一个空行
fn rewrite_response_head(raw: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut out = Vec::with_capacity(raw.len() + 16);
    out.extend_from_slice(status_line.as_bytes());
    out.extend_from_slice(b"\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let name = line.split(':').next().unwrap_or("").trim();
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "proxy-connection" | "connection" | "keep-alive"
        ) {
            continue;
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out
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

/// 建连方式：CONNECT 隧道（HTTPS）/ 普通 HTTP 请求
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dial {
    Tunnel,
    PlainHttp,
}

/// 建连结果：裸 TCP + 是否"直连到 http 上游"（普通 HTTP 请求行须保持 absolute-form）
#[derive(Debug)]
struct Connected {
    stream: TcpStream,
    via_http_upstream: bool,
}

/// 路由归因：与建连解耦，建连失败时仍能把「本该走哪条路」写进日志
#[derive(Debug, Clone)]
struct Route {
    kind: ProxyKind,
    /// 命中 hosts → `映射IP:端口`；上游 → 上游地址；直连 → 空串
    upstream: String,
    mapped_ip: Option<String>,
    target: DialTarget,
}

#[derive(Debug, Clone)]
enum DialTarget {
    MappedIp(String),
    /// 普通 HTTP 经 http 上游：只连上游、请求行保持 absolute-form
    HttpUpstream(Upstream),
    /// 经上游 CONNECT 隧道 / socks5 握手到目标
    UpstreamTunnel(Upstream),
    Direct,
}

/// 规则查表与归因：命中 → 映射 IP（永不经上游）；未命中 → 上游（有配置）或直连。
/// `self_port`：回环上游指向本代理自身端口时拒绝（否则递归到 fd 耗尽）。
fn resolve_route(
    host: &str,
    port: u16,
    rules: &Rules,
    upstream: &UpstreamRef,
    dial: Dial,
    self_port: u16,
) -> std::io::Result<Route> {
    let mapped = rules.read().unwrap().lookup(host).map(str::to_string);
    if let Some(ip) = mapped {
        return Ok(Route {
            kind: ProxyKind::Hosts,
            upstream: format!("{ip}:{port}"),
            mapped_ip: Some(ip.clone()),
            target: DialTarget::MappedIp(ip),
        });
    }
    let current = upstream.read().unwrap().clone();
    if let Some(u) = &current {
        if u.is_loopback() && u.port == self_port {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("上游代理 {} 指向本实例代理自身端口，拒绝回环", u.to_url()),
            ));
        }
    }
    Ok(match current {
        Some(u) => {
            let target = if dial == Dial::PlainHttp && u.scheme == UpstreamScheme::Http {
                DialTarget::HttpUpstream(u.clone())
            } else {
                DialTarget::UpstreamTunnel(u.clone())
            };
            Route {
                kind: ProxyKind::Upstream,
                upstream: u.to_url(),
                mapped_ip: None,
                target,
            }
        }
        None => Route {
            kind: ProxyKind::Direct,
            upstream: String::new(),
            mapped_ip: None,
            target: DialTarget::Direct,
        },
    })
}

async fn dial_route(host: &str, port: u16, route: &Route) -> std::io::Result<Connected> {
    match &route.target {
        DialTarget::MappedIp(ip) => tcp_connect(ip, port)
            .await
            .map(|stream| Connected { stream, via_http_upstream: false }),
        DialTarget::HttpUpstream(u) => connect_tcp(u, CONNECT_TIMEOUT)
            .await
            .map(|stream| Connected { stream, via_http_upstream: true }),
        DialTarget::UpstreamTunnel(u) => dial_via_upstream(u, host, port, CONNECT_TIMEOUT)
            .await
            .map(|stream| Connected { stream, via_http_upstream: false }),
        DialTarget::Direct => tcp_connect(host, port)
            .await
            .map(|stream| Connected { stream, via_http_upstream: false }),
    }
}

/// 规则查表 → 建连（resolve_route + dial_route 的组合；保留给单测与语义清晰的调用点）
#[cfg(test)]
async fn connect_upstream(
    host: &str,
    port: u16,
    rules: &Rules,
    upstream: &UpstreamRef,
    dial: Dial,
    self_port: u16,
) -> std::io::Result<Connected> {
    let route = resolve_route(host, port, rules, upstream, dial, self_port)?;
    dial_route(host, port, &route).await
}

/// 直连 `target:port`（IP 字面量或走系统 DNS 的主机名），整体限时 15s
async fn tcp_connect(target: &str, port: u16) -> std::io::Result<TcpStream> {
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((target, port))).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(std::io::Error::new(
            e.kind(),
            format!("连接 {target}:{port} 失败: {e}"),
        )),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("连接 {target}:{port} 超时"),
        )),
    }
}

/// 双向透传。任一方向 EOF/错误即结束（Chrome 自会按需重连）；
/// 不设总超时——长连接 / SSE 必须活着
async fn copy(client: &mut TcpStream, upstream: TcpStream) -> std::io::Result<()> {
    let mut upstream = upstream;
    // 隧道两端的 EOF / reset 都是正常收尾（Chrome 关标签、服务端 keep-alive 超时），只记 trace
    if let Err(e) = tokio::io::copy_bidirectional(client, &mut upstream).await {
        tracing::trace!("[proxy] 隧道结束: {e}");
    }
    Ok(())
}

/// 改写后的请求：请求行换 origin-form（保留 method/version；`absolute=true` 时
/// 保持 Chrome 发来的 absolute-form 目标——经 http 上游时上游按它路由），去逐跳头
/// `Proxy-Connection` / `Connection` / `Keep-Alive`（上游收到会误以为本代理与它
/// 之间还有一跳），统一以 `Connection: close` 收尾——上游响应随之 `Connection: close`，
/// Chrome 不复用本代理连接，每个请求都走完整的改写路径（见模块文档）；
/// 响应体不受影响（Content-Length/chunked 帧由上游照常产出）
fn rewrite_request(head: &Head, absolute: bool) -> Vec<u8> {
    let text = String::from_utf8_lossy(&head.raw);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    let method = parts.first().copied().unwrap_or("");
    let version = parts.get(2).copied().unwrap_or("HTTP/1.1");
    let target = if absolute { head.target.as_str() } else { request_path(&head.target) };
    // 升级请求（WebSocket 等）：`Connection: Upgrade` 是服务端触发 upgrade 事件的必要条件
    // （Node/Nginx 只认 Connection 含 upgrade），整段原样转发，不追加 close
    let upgrade = has_header(&head.raw, "upgrade");

    let mut out = Vec::with_capacity(head.raw.len());
    out.extend_from_slice(format!("{method} {target} {version}\r\n").as_bytes());
    for line in lines {
        // raw 以 `\r\n\r\n` 结尾，split 后尾部有两个空串（两个分隔符各产一个）：
        // 全部跳过，结束空行由循环后统一补一个——否则上游收到多余空行会当作
        // body 首字节
        if line.is_empty() {
            continue;
        }
        let name = line.split(':').next().unwrap_or("").trim();
        let hop_by_hop = matches!(
            name.to_ascii_lowercase().as_str(),
            "proxy-connection" | "connection" | "keep-alive"
        ) && !(upgrade && name.eq_ignore_ascii_case("connection"));
        if hop_by_hop {
            continue;
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(if upgrade { b"\r\n" } else { b"Connection: close\r\n\r\n" });
    out
}

/// 请求头里是否有指定名称的头（大小写不敏感，只看头区不看 body）
fn has_header(raw: &[u8], name: &str) -> bool {
    String::from_utf8_lossy(raw)
        .split("\r\n")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .any(|l| l.split(':').next().is_some_and(|n| n.trim().eq_ignore_ascii_case(name)))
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

    /// 回环上游指向本代理端口 → 拒绝建连（否则连回自己递归到 fd 耗尽）；非自身端口放行
    #[tokio::test]
    async fn connect_upstream_refuses_loopback_self_port() {
        let rules: Rules = Arc::new(RwLock::new(HostRules::default()));
        let upstream: UpstreamRef =
            Arc::new(RwLock::new(super::super::parse_upstream("http://127.0.0.1:18222").unwrap()));
        let err = connect_upstream("unmatched.test", 80, &rules, &upstream, Dial::Tunnel, 18222)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("回环"), "{err}");
        // 非自身端口：会真的去连 18222（本机大概率无人监听 → 连接错误，而不是回环拒绝）
        let err = connect_upstream("unmatched.test", 80, &rules, &upstream, Dial::Tunnel, 18223)
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("回环"), "{err}");
    }

    /// 升级请求保留 Connection 头且不追加 close；普通请求剔除并追加 close
    #[test]
    fn rewrite_request_keeps_upgrade_connection() {
        let ws = head("GET /ws HTTP/1.1\r\nHost: a.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\r\n");
        let out = String::from_utf8(rewrite_request(&ws, false)).unwrap();
        assert!(out.contains("Connection: Upgrade\r\n"), "{out}");
        assert!(!out.contains("Connection: close"), "{out}");
        assert!(out.ends_with("Sec-WebSocket-Version: 13\r\n\r\n"), "恰好一个空行: {out:?}");
        let plain = head("GET / HTTP/1.1\r\nHost: a.test\r\nConnection: keep-alive\r\n\r\n");
        let out = String::from_utf8(rewrite_request(&plain, false)).unwrap();
        assert!(!out.contains("keep-alive") && out.ends_with("Connection: close\r\n\r\n"), "{out}");
    }

    /// 101 响应头原样透传（Connection: Upgrade 保留）；普通 200 改写为 close
    #[tokio::test]
    async fn response_head_101_passes_through() {
        for (raw, expect_upgrade) in [
            (&b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"[..], true),
            (&b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: keep-alive\r\n\r\n"[..], false),
        ] {
            // duplex 对：up_peer 扮演"上游 socket 的对端"（上游写入），out_peer 收本函数写给客户端的字节
            let (mut up_side, mut up_peer) = tokio::io::duplex(1024);
            let (mut out, mut out_peer) = tokio::io::duplex(1024);
            up_peer.write_all(raw).await.unwrap();
            forward_response_head(&mut up_side, &mut out).await.unwrap();
            drop(out);
            let mut got = String::new();
            out_peer.read_to_string(&mut got).await.unwrap();
            assert_eq!(got.contains("Connection: Upgrade"), expect_upgrade, "{got}");
            assert_eq!(got.contains("Connection: close"), !expect_upgrade, "{got}");
        }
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

    /// 改写：absolute-form → origin-form（path+query 保留），逐跳头
    /// Proxy-Connection/Connection/Keep-Alive 剔除并以 Connection: close 收尾
    /// （Chrome 不复用代理连接 → 每个请求都经改写），其余头原样，结尾恰好一个空行
    ///（raw 尾部的两个空串必须跳过，再多补一行上游就会把空行当 body 首字节）
    #[test]
    fn rewrite_to_origin_form_drop_hop_by_hop_and_force_close() {
        let h = head(
            "GET http://a.test/p?q=1 HTTP/1.1\r\nHost: a.test\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nX-K: v\r\n\r\n",
        );
        let out = String::from_utf8(rewrite_request(&h, false)).unwrap();
        assert_eq!(
            out,
            "GET /p?q=1 HTTP/1.1\r\nHost: a.test\r\nX-K: v\r\nConnection: close\r\n\r\n",
            "origin-form + 剔除逐跳头 + Connection: close + 单空行结尾"
        );
        // 经 http 上游：请求行保持 absolute-form（上游按目标主机路由），其余处理相同
        let abs = String::from_utf8(rewrite_request(&h, true)).unwrap();
        assert!(abs.starts_with("GET http://a.test/p?q=1 HTTP/1.1\r\n"), "{abs:?}");
        // 响应头改写：状态行/其余头原样，逐跳头剔除并追加 Connection: close；1xx 识别
        assert_eq!(
            String::from_utf8(rewrite_response_head(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\n\r\n")).unwrap(),
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(response_status(b"HTTP/1.1 103 Early Hints\r\n\r\n"), 103);
        assert_eq!(response_status(b"garbage\r\n\r\n"), 0);
        // origin-form 原样
        let o = head("POST /api HTTP/1.1\r\nHost: a.test\r\nContent-Length: 0\r\n\r\n");
        assert!(String::from_utf8(rewrite_request(&o, false)).unwrap().starts_with("POST /api HTTP/1.1\r\n"));
        // absolute-form 无 path → "/"
        let bare = head("GET http://a.test HTTP/1.1\r\nHost: a.test\r\n\r\n");
        assert!(String::from_utf8(rewrite_request(&bare, false)).unwrap().starts_with("GET / HTTP/1.1\r\n"));
        assert_eq!(request_path("/x"), "/x");
    }
}
