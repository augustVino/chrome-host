//! mock 上游：Fetch 会话层拦截的 mock 响应回源（application 组件）。
//!
//! 为什么需要它（真机实测定案）：CfT 131.0.6778.204 的
//! `Fetch.fulfillRequest` 接受 `binaryBody` 但**不交付响应体**（两条独立
//! 链路 + Request/Response 两阶段实测 bytes=0）；`continueRequest` 改写到
//! `data:` URL 被 Chrome 拒绝。mock 的可行路径 = **本地 loopback HTTP 上游**：
//! 拦截时把请求 `continueRequest` 改写到 `http://127.0.0.1:<port>/m/<token>`，
//! 由本组件按 spec 回任意 status/headers/body/delayMs。
//!
//! CORS 是跨源改写的必过关卡（页面源 ≠ 127.0.0.1 上游源）：缺省注入
//! `Access-Control-Allow-Origin`（回显请求 Origin，无 Origin 头回 `*`），
//! OPTIONS preflight 统一 204 放行——真机验证页面 fetch 可完整读取 mock
//! body。规则可选 `allowOrigin` 收紧：声明则仅请求 Origin 精确匹配
//! （尾 `/` 归一）才注入 ACAO + `Access-Control-Allow-Credentials: true`
//! （对齐上游 mocked_response 语义），不匹配则不注入（浏览器拒读）；
//! Content-Type 缺省推断（body 是合法 JSON → application/json，规则显式
//! 设置优先）。
//!
//! 生命周期：进程内全局惰性单例（首个 mock 命中时 bind 127.0.0.1:0），仅
//! 监听 loopback；token 一次性消费（每次拦截各注册一份，times>1 的规则逐次
//! 注册），不存在跨规则串台。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::infrastructure::lock::lock_or_poison;

/// 一次 mock 命中的响应规格（domain 规则的 Mock action 运行态）。
#[derive(Debug, Clone)]
pub struct MockSpec {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay_ms: u64,
    /// CORS 收紧：Some(origin) = 仅请求 Origin 精确匹配才注入 ACAO；
    /// None = 缺省宽松回显（见模块文档）。语义对齐上游参考 mocked_response
    /// 的 allowOrigin（vercel-labs/agent-browser，Apache-2.0）。
    pub allow_origin: Option<String>,
}

pub struct MockUpstream {
    port: u16,
    /// token → spec（一次性：listener 消费即移除；无人消费的 token 会留存至进程
    /// 退出——无过期/GC 机制，已知边界：loopback 进程级单例，页面在 continueRequest
    /// 改写后、命中 mock 前中止请求才泄漏一条，量级个位数，不为此引入过期机制）
    specs: Mutex<HashMap<String, MockSpec>>,
}

impl MockUpstream {
    /// 进程级惰性单例：首个调用时在 **tauri 全局 runtime 内** bind
    /// 127.0.0.1:0 并 spawn listener，端口经 oneshot 回传。
    /// why 同 runtime：tokio 的 IO 资源注册在**创建它的 runtime** 的 driver 上
    /// ——若在调用方 runtime bind（如测试的短命 current_thread runtime），
    /// 调用方 runtime 退出后 fd 注册随之失效，listener 在 tauri runtime 永不
    /// 唤醒（真机挂起根因）；bind/listen/accept 全部固定在进程级长命的
    /// tauri runtime，与调用方 runtime 生命周期解耦。
    pub async fn shared() -> Result<Arc<MockUpstream>, crate::error::AppError> {
        static CELL: tokio::sync::OnceCell<Arc<MockUpstream>> = tokio::sync::OnceCell::const_new();
        Ok(CELL
            .get_or_try_init(|| async {
                let (tx, rx) = tokio::sync::oneshot::channel();
                tauri::async_runtime::spawn(async move {
                    let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = tx.send(Err(crate::error::AppError::internal(format!(
                                "mock 上游 bind 失败: {e}"
                            ))));
                            return;
                        }
                    };
                    let port = match listener.local_addr() {
                        Ok(a) => a.port(),
                        Err(e) => {
                            let _ = tx.send(Err(crate::error::AppError::internal(format!(
                                "mock 上游端口获取失败: {e}"
                            ))));
                            return;
                        }
                    };
                    let instance = Arc::new(MockUpstream {
                        port,
                        specs: Mutex::new(HashMap::new()),
                    });
                    if tx.send(Ok(Arc::clone(&instance))).is_err() {
                        return; // 等待方已放弃（如初始化超时）：不留孤儿 listener
                    }
                    listener_loop(listener, instance).await;
                });
                rx.await
                    .map_err(|_| crate::error::AppError::internal("mock 上游初始化任务早退"))?
            })
            .await?
            .clone())
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// 注册一次性 spec，返回 mock URL（拦截侧 continueRequest 的改写目标）。
    pub fn register(&self, spec: MockSpec) -> String {
        let token = uuid::Uuid::new_v4().simple().to_string();
        lock_or_poison(&self.specs).insert(token.clone(), spec);
        format!("http://127.0.0.1:{}/m/{token}", self.port)
    }

    /// 一次性消费 token（listener 路径；重复/未知 token → None）。
    fn take(&self, token: &str) -> Option<MockSpec> {
        lock_or_poison(&self.specs).remove(token)
    }

    /// 只读查询 token 在册 spec 的 allowOrigin（不消费——preflight OPTIONS
    /// 不吃掉 token，真实请求到达时才 take；CORS 收紧需要 preflight
    /// 与正式响应同一口径）。
    fn peek_allow_origin(&self, token: &str) -> Option<Option<String>> {
        lock_or_poison(&self.specs)
            .get(token)
            .map(|s| s.allow_origin.clone())
    }
}

/// CORS ACAO 值决策（纯函数）：
/// - 规则声明 `allowOrigin`：请求 Origin 精确匹配（尾 `/` 归一）才回显
///   该 Origin；不匹配 → None（不注入，浏览器拒读——收紧语义）。
/// - 未声明：宽松回显（请求 Origin，无 Origin 头用 `*`——loopback 跨源
///   改写的可读性契约，真机实测定案保持不变）。
fn acao_value(allow_origin: Option<&str>, req_origin: Option<&str>) -> Option<String> {
    fn norm(s: &str) -> &str {
        s.trim_end_matches('/')
    }
    match allow_origin {
        Some(allowed) => req_origin
            .filter(|o| norm(o) == norm(allowed))
            .map(str::to_string),
        None => Some(req_origin.unwrap_or("*").to_string()),
    }
}

/// Content-Type 缺省推断（纯函数，对齐上游 mocked_response）：规则
/// 未显式设置 Content-Type 且 body 是合法 JSON → application/json（页面
/// 与 HAR 捕获读到 JSON 形态而非默认 text/plain）；规则显式设置优先，
/// 非 JSON body / 空 body 不推断。
fn inferred_content_type(headers: &[(String, String)], body: &[u8]) -> Option<&'static str> {
    let has_ct = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    (!has_ct && serde_json::from_slice::<serde_json::Value>(body).is_ok())
        .then_some("application/json")
}

/// 读 HTTP 请求头的超时（F-G-11：对端连上后不发不关不得挂死任务）
const READ_HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// 请求 body drain 上限（F-G-11：mock 响应不依赖请求体，drain 只为让 Chrome
/// 把请求发完——超过此值不再读，直接回响应；64KB 丢弃缓冲循环，不积累）
const BODY_DRAIN_LIMIT: usize = 1024 * 1024;
/// chunked body drain 超时（无 Content-Length 时读到结束标记或此时长）
const CHUNKED_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// chunked 结束标记扫描器的单行上限（chunk-size 行 / trailer 行）：超过视为
/// 畸形流，停止识别、退回超时兜底（行缓冲不积累）
const CHUNKED_LINE_MAX: usize = 8 * 1024;

/// listener 主循环：逐连接 spawn（mock 并发量 = 页面并发请求，个位数量级）。
/// accept 失败退避（F-G-12）：100ms 起步，连续 ≥10 次失败退避到 1s（EMFILE /
/// listener fd 失效时不忙循环刷日志），成功后归零。
async fn listener_loop(listener: tokio::net::TcpListener, upstream: Arc<MockUpstream>) {
    let mut streak: u32 = 0;
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                streak = streak.saturating_add(1);
                let backoff = if streak >= 10 {
                    Duration::from_secs(1)
                } else {
                    Duration::from_millis(100)
                };
                tracing::warn!(
                    "[fetch-mock] accept 失败（连续 {streak} 次，{backoff:?} 后重试）: {e}"
                );
                tokio::time::sleep(backoff).await;
                continue;
            }
        };
        streak = 0;
        tauri::async_runtime::spawn(handle_conn(stream, Arc::clone(&upstream)));
    }
}

/// 单连接处理：读一个 HTTP/1.1 请求头（5s 超时）→ 按 Content-Length /
/// chunked 把请求 body 读完（F-G-11：不读 body 即回响应并关闭，POST 大 body
/// 时 Chrome 可能判连接失败；drain 上限见 [`BODY_DRAIN_LIMIT`]，超限
/// `shutdown(Write)` 后仍回规则 status——不回 413 污染 mock 语义；chunked
/// 读到结束标记即回响应，不等超时，F-G-11 二轮），回 spec 后 Connection: close。
async fn handle_conn(mut stream: tokio::net::TcpStream, upstream: Arc<MockUpstream>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    // 读头：窗口 = 首字节起到头结束的整体上限（对端慢速发头不超过此时长）
    let head_deadline = tokio::time::Instant::now() + READ_HEAD_TIMEOUT;
    loop {
        let left = head_deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return;
        }
        match tokio::time::timeout(left, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
                    break;
                }
            }
        }
    }
    let req = String::from_utf8_lossy(&buf);
    let mut lines = req.lines();
    let first_line = lines.next().unwrap_or_default().to_string();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let header = |name: &str| -> Option<String> {
        req.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim().eq_ignore_ascii_case(name)).then(|| v.trim().to_string())
        })
    };
    let origin_hdr = header("origin");
    let acrh = header("access-control-request-headers");

    // 请求 body drain：头之后已到达的字节先算在内，再按 Content-Length /
    // chunked 继续读。超限或对端停滞即放弃 drain（回响应照常）。
    let body_truncated = drain_request_body(
        &mut stream,
        &buf,
        header("content-length").as_deref(),
        header("transfer-encoding").as_deref(),
    )
    .await;

    let token = path.strip_prefix("/m/").unwrap_or_default().to_string();
    if body_truncated {
        // 请求 body 超过 drain 上限（未读完即回响应）：trace 日志披露。journal
        // 条目在 continueRequest 改写时刻写入（早于上游 drain），拿不到该标志
        tracing::warn!("[fetch-mock] 请求 body 超过 {BODY_DRAIN_LIMIT} 字节未读完即响应（token 已脱敏）");
    }
    let (status, headers, body, delay_ms) = if method == "OPTIONS" {
        // CORS preflight 统一 204 空体放行（跨源改写 + 自定义请求头必经）；
        // token 在册且声明 allowOrigin 时同口径收紧（Origin 不匹配则
        // 不带 ACAO → 浏览器预检失败，收紧在 preflight 阶段即生效）
        let allow = upstream.peek_allow_origin(&token).flatten();
        let mut preflight = vec![
            (
                "Access-Control-Allow-Methods".to_string(),
                "GET, POST, PUT, DELETE, PATCH, HEAD, OPTIONS".to_string(),
            ),
            (
                "Access-Control-Allow-Headers".to_string(),
                acrh.unwrap_or_else(|| "*".to_string()),
            ),
            ("Access-Control-Max-Age".to_string(), "600".to_string()),
        ];
        match acao_value(allow.as_deref(), origin_hdr.as_deref()) {
            Some(acao) => {
                preflight.insert(0, ("Access-Control-Allow-Origin".to_string(), acao));
            }
            None => {
                // 收紧声明且不匹配：不带任何 CORS 放口头（浏览器拒预检）
                preflight.clear();
            }
        }
        (204, preflight, Vec::new(), 0)
    } else if !token.is_empty() {
        match upstream.take(&token) {
            Some(spec) => {
                // CORS 注入与规则头合并：规则同名覆盖注入（规则显式设置
                // CORS 头优先——黑名单不含响应侧 CORS 头，允许规则自控）。
                // Content-Type 缺省推断（JSON body）；allowOrigin 声明
                // 时 ACAO 精确匹配才注入 + 附 ACAC: true（对齐上游）
                let mut headers = vec![("Content-Length".to_string(), spec.body.len().to_string())];
                if let Some(ct) = inferred_content_type(&spec.headers, &spec.body) {
                    headers.push(("Content-Type".to_string(), ct.to_string()));
                }
                match acao_value(spec.allow_origin.as_deref(), origin_hdr.as_deref()) {
                    Some(acao) => {
                        headers.push(("Access-Control-Allow-Origin".to_string(), acao));
                        if spec.allow_origin.is_some() {
                            // 收紧路径对齐上游：回显具体 Origin 时声明凭据可用
                            headers.push((
                                "Access-Control-Allow-Credentials".to_string(),
                                "true".to_string(),
                            ));
                        }
                    }
                    None => {}
                }
                for (k, v) in &spec.headers {
                    headers.retain(|(hk, _)| !hk.eq_ignore_ascii_case(k));
                    headers.push((k.clone(), v.clone()));
                }
                (spec.status, headers, spec.body, spec.delay_ms)
            }
            None => (
                404,
                acao_value(None, origin_hdr.as_deref())
                    .map(|o| vec![("Access-Control-Allow-Origin".to_string(), o)])
                    .unwrap_or_default(),
                b"mock token consumed or unknown".to_vec(),
                0,
            ),
        }
    } else {
        (404, Vec::new(), b"not found".to_vec(), 0)
    };
    if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    let resp = http_response(status, &headers, &body);
    let _ = stream.write_all(&resp).await;
    let _ = stream.shutdown().await;
}

/// 请求 body drain（F-G-11）。`head_buf` 是读头阶段已收到的全部字节（含
/// 头结束后到达的 body 前缀）。Content-Length：按声明长度读满（受
/// [`BODY_DRAIN_LIMIT`] 封顶）；chunked：按 RFC 7230 逐 chunk 推进识别结束
/// 标记（last-chunk `0\r\n` + 空行，兼容 trailer 形态 `0\r\nX-Trailer: v\r\n\r\n`，
/// 见 [`ChunkedEndScanner`]），读到即返回，不等 [`CHUNKED_DRAIN_TIMEOUT`]；
/// 无两者：视为无 body。固定 64KB 丢弃缓冲循环，**不积累**。返回是否因超限
/// 放弃（true = 超限：Content-Length 超上限，或 chunked 读满上限仍未见结束
/// 标记；对端停滞/超时不算）。
async fn drain_request_body(
    stream: &mut tokio::net::TcpStream,
    head_buf: &[u8],
    content_length: Option<&str>,
    transfer_encoding: Option<&str>,
) -> bool {
    use tokio::io::AsyncReadExt;
    let head_end = head_buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(head_buf.len());
    let already = head_buf.len().saturating_sub(head_end);
    let chunked = transfer_encoding
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    // 本连接要 drain 的字节数（声明长度 / chunked 无上限 → 取 drain 上限）
    let declared = match content_length.and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(n) if !chunked => n,
        None if !chunked => return false,
        _ => BODY_DRAIN_LIMIT,
    };
    if declared > BODY_DRAIN_LIMIT {
        return true;
    }
    let mut remaining = declared.saturating_sub(already);
    let deadline = tokio::time::Instant::now() + CHUNKED_DRAIN_TIMEOUT;
    let mut sink = [0u8; 64 * 1024];
    // chunked：结束标记扫描器（跨 read 边界的半行 / 半 chunk 由其状态拼接）。
    // 读头阶段随头到达的 body 前缀先喂入——结束标记可能已在其中
    let mut scanner = chunked.then(ChunkedEndScanner::default);
    if scanner
        .as_mut()
        .is_some_and(|sc| sc.feed(&head_buf[head_end..]))
    {
        return false;
    }
    while remaining > 0 {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, stream.read(&mut sink)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => {
                remaining = remaining.saturating_sub(n);
                if scanner
                    .as_mut()
                    .is_some_and(|sc| sc.feed(&sink[..n]))
                {
                    return false;
                }
            }
        }
    }
    // chunked 读满上限仍未见结束标记 = 超限放弃（Content-Length 读满声明长度
    // = 已读完，不算）；EOF/错误/超时提前退出也不算
    chunked && remaining == 0
}

/// chunked 结束标记增量扫描器（F-G-11 二轮）。按 RFC 7230 §4.1 逐 chunk 推进：
/// chunk-size 行（十六进制，`;` 后的扩展忽略）→ 按计数跳过 chunk 数据与尾
/// CRLF → size==0（last-chunk）后进入 trailer 段，逐行读到空行即结束（兼容
/// `0\r\nX-Trailer: v\r\n\r\n`）。**不积累 body**：行缓冲只收 size/trailer 行
///（超过 [`CHUNKED_LINE_MAX`] 视为畸形 → 停止识别，drain 退回超时兜底），
/// chunk 数据按计数跳过；半行 / 半 chunk 跨 read 边界由状态保留拼接（含
/// 上一 read 末尾孤立 `\r` 与下一 read 开头 `\n` 拼成 CRLF）。
#[derive(Default)]
struct ChunkedEndScanner {
    /// 当前未收尾的 size/trailer 行（不含 CRLF）
    line: Vec<u8>,
    /// 当前 chunk 剩余字节数（数据 + 尾 CRLF）
    data_left: usize,
    /// 已读到 last-chunk（size==0）：此后逐行找空行
    last_chunk: bool,
    /// 已见到结束（last-chunk 后的空行）
    done: bool,
    /// 畸形（size 行不可解析 / 行超长）：不再识别
    broken: bool,
    /// 是否已开始解析 chunk（容忍 head 后的游离空行——RFC 7230 禁止但个别
    /// 客户端会发）
    started: bool,
    /// 上一 read 末尾是孤立的 `\r`（可能是跨 read 的 CRLF 前半），暂不入行
    pending_cr: bool,
}

impl ChunkedEndScanner {
    /// 喂入新收到的字节；返回 true = 已见到结束标记
    fn feed(&mut self, mut buf: &[u8]) -> bool {
        while !buf.is_empty() && !self.done && !self.broken {
            if self.data_left > 0 {
                let n = buf.len().min(self.data_left);
                buf = &buf[n..];
                self.data_left -= n;
                continue;
            }
            if self.pending_cr {
                self.pending_cr = false;
                if buf[0] == b'\n' {
                    buf = &buf[1..];
                    self.on_line();
                    continue;
                }
                // 孤立 CR 不是行结束：归入行内容
                self.line.push(b'\r');
            }
            match buf.windows(2).position(|w| w == b"\r\n") {
                Some(pos) => {
                    self.line.extend_from_slice(&buf[..pos]);
                    buf = &buf[pos + 2..];
                    self.on_line();
                }
                None => {
                    // 末尾若为 `\r`，留到下一 read 再判定是否 CRLF
                    let (body, cr) = match buf.last() {
                        Some(b'\r') => (&buf[..buf.len() - 1], true),
                        _ => (buf, false),
                    };
                    self.line.extend_from_slice(body);
                    self.pending_cr = cr;
                    if self.line.len() > CHUNKED_LINE_MAX {
                        self.broken = true;
                    }
                    break;
                }
            }
        }
        self.done
    }

    /// 一个完整行（不含 CRLF）到达：size 行 → 跳过 chunk 数据 / 进入 trailer
    /// 段；trailer 段的空行 = 结束
    fn on_line(&mut self) {
        let line = std::mem::take(&mut self.line);
        if self.last_chunk {
            if line.is_empty() {
                self.done = true;
            }
            return;
        }
        if line.is_empty() && !self.started {
            return;
        }
        self.started = true;
        let size_part = line.split(|b| *b == b';').next().unwrap_or_default();
        match std::str::from_utf8(size_part)
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
        {
            Some(0) => self.last_chunk = true,
            Some(n) => self.data_left = n.saturating_add(2),
            None => self.broken = true,
        }
    }
}

/// 极简 HTTP/1.1 响应拼装（字节精确：body 原样字节，头值防御性剔除 CR/LF
/// ——domain 校验未限头值字符集，此处兜底防响应拆分）。
fn http_response(status: u16, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200..=299 => "OK",
        400..=499 => "Client Error",
        500..=599 => "Server Error",
        _ => "Status",
    };
    let mut out = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n").into_bytes();
    for (k, v) in headers {
        let clean = |s: &str| {
            s.chars()
                .filter(|c| *c != '\r' && *c != '\n')
                .collect::<String>()
        };
        out.extend_from_slice(format!("{}: {}\r\n", clean(k), clean(v)).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// 读 HTTP 响应的极简客户端（Connection: close 读到 EOF）。
    async fn http_get(port: u16, path: &str, extra: &[(&str, &str)]) -> Vec<u8> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect mock upstream");
        let mut req =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        for (k, v) in extra {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        buf
    }

    /// 端到端：注册 → 请求 → status/headers/body/CORS/一次性/延迟全链
    ///（真实 listener + 真实 loopback TCP，组件本身即被测对象）。
    #[tokio::test]
    async fn mock_upstream_serves_spec_once_with_cors_and_delay() {
        let upstream = MockUpstream::shared().await.unwrap();
        let port = upstream.port();
        let url = upstream.register(MockSpec {
            status: 201,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: b"{\"ok\":true}".to_vec(),
            delay_ms: 120,
            allow_origin: None,
        });
        let token = url.rsplit('/').next().unwrap().to_string();

        let t0 = Instant::now();
        let resp = http_get(
            port,
            &format!("/m/{token}"),
            &[("Origin", "http://page.example")],
        )
        .await;
        let elapsed = t0.elapsed();
        let head = String::from_utf8_lossy(&resp[..resp.len().min(200)]);
        assert!(
            head.starts_with("HTTP/1.1 201"),
            "status: {}",
            &head[..head.len().min(40)]
        );
        assert!(head.contains("Content-Type: application/json"));
        assert!(
            head.contains("Access-Control-Allow-Origin: http://page.example"),
            "CORS 回显 Origin"
        );
        assert!(resp.ends_with(b"{\"ok\":true}"), "body 字节精确");
        assert!(
            elapsed >= Duration::from_millis(100),
            "延迟生效（{elapsed:?}）"
        );

        // 一次性：同 token 二次请求 → 404
        let resp2 = http_get(port, &format!("/m/{token}"), &[]).await;
        assert!(resp2.starts_with(b"HTTP/1.1 404"), "token 已消费");

        // 未知路径 404
        let resp3 = http_get(port, "/other", &[]).await;
        assert!(resp3.starts_with(b"HTTP/1.1 404"));
    }

    /// 二进制 body 字节精确（base64 通道的 mock 语义）。
    #[tokio::test]
    async fn mock_upstream_binary_body_exact() {
        let upstream = MockUpstream::shared().await.unwrap();
        let bin: Vec<u8> = vec![0, 1, 2, 255, 254, 0xDE, 0xAD];
        let url = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: bin.clone(),
            delay_ms: 0,
            allow_origin: None,
        });
        let token = url.rsplit('/').next().unwrap();
        let resp = http_get(upstream.port(), &format!("/m/{token}"), &[]).await;
        assert!(resp.ends_with(&bin), "二进制 body 原样字节");
        let head = String::from_utf8_lossy(&resp[..resp.len() - bin.len()]);
        assert!(head.contains(&format!("Content-Length: {}", bin.len())));
    }

    /// CORS preflight：OPTIONS → 204 + 放行头（回显 ACRH）。
    #[tokio::test]
    async fn mock_upstream_answers_preflight() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upstream = MockUpstream::shared().await.unwrap();
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", upstream.port()))
            .await
            .unwrap();
        s.write_all(
            b"OPTIONS /m/whatever HTTP/1.1\r\nHost: x\r\nOrigin: http://page.example\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: x-custom\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf);
        assert!(
            resp.starts_with("HTTP/1.1 204"),
            "{}",
            &resp[..resp.len().min(40)]
        );
        assert!(resp.contains("Access-Control-Allow-Origin: http://page.example"));
        assert!(resp.contains("Access-Control-Allow-Headers: x-custom"));
    }

    /// 规则头覆盖 CORS 注入（同名 ACAO 显式设置优先）。
    #[tokio::test]
    async fn mock_upstream_rule_headers_override_cors_injection() {
        let upstream = MockUpstream::shared().await.unwrap();
        let url = upstream.register(MockSpec {
            status: 200,
            headers: vec![("Access-Control-Allow-Origin".to_string(), "*".to_string())],
            body: Vec::new(),
            delay_ms: 0,
            allow_origin: None,
        });
        let token = url.rsplit('/').next().unwrap();
        let resp = http_get(
            upstream.port(),
            &format!("/m/{token}"),
            &[("Origin", "http://x")],
        )
        .await;
        let head = String::from_utf8_lossy(&resp);
        assert!(head.contains("Access-Control-Allow-Origin: *"));
        assert!(!head.contains("Access-Control-Allow-Origin: http://x"));
    }

    /// 头值 CR/LF 防御（响应拆分兜底）：值被剔除换行后原样响应。
    #[tokio::test]
    async fn mock_upstream_strips_crlf_in_header_values() {
        let upstream = MockUpstream::shared().await.unwrap();
        let url = upstream.register(MockSpec {
            status: 200,
            headers: vec![("X-Evil".to_string(), "a\r\nX-Injected: 1".to_string())],
            body: Vec::new(),
            delay_ms: 0,
            allow_origin: None,
        });
        let token = url.rsplit('/').next().unwrap();
        let resp = http_get(upstream.port(), &format!("/m/{token}"), &[]).await;
        let head = String::from_utf8_lossy(&resp);
        assert!(
            head.contains("X-Evil: aX-Injected: 1"),
            "换行剔除后并入值: {head}"
        );
        // 无响应拆分：注入内容不构成独立头行（无 CRLF 前导的 X-Injected 头）
        assert!(!head.contains("\r\nX-Injected:"), "无独立注入头行");
    }

    // ---------------- allowOrigin 收紧 / Content-Type 推断 ----------------

    /// acao_value 纯函数矩阵：声明精确匹配（尾 / 归一）/ 不匹配拒 / 缺省宽松。
    #[test]
    fn acao_value_matrix() {
        // 缺省：回显任意 Origin；无 Origin 头 → *
        assert_eq!(
            acao_value(None, Some("https://evil.example")),
            Some("https://evil.example".to_string())
        );
        assert_eq!(acao_value(None, None), Some("*".to_string()));
        // 声明：精确匹配（含尾 / 归一）才回显请求 Origin
        assert_eq!(
            acao_value(Some("http://page.example/"), Some("http://page.example")),
            Some("http://page.example".to_string())
        );
        assert_eq!(
            acao_value(Some("http://page.example"), Some("http://page.example/")),
            Some("http://page.example/".to_string())
        );
        // 不匹配（含子域/scheme 变体）→ None（不注入）
        assert_eq!(
            acao_value(Some("http://page.example"), Some("https://page.example")),
            None
        );
        assert_eq!(
            acao_value(Some("http://page.example"), Some("http://sub.page.example")),
            None
        );
        assert_eq!(acao_value(Some("http://page.example"), None), None);
    }

    /// Content-Type 缺省推断矩阵：JSON body → application/json；显式设置
    /// 优先（含大小写变体）；非 JSON / 空 body 不推断。
    #[test]
    fn inferred_content_type_matrix() {
        assert_eq!(
            inferred_content_type(&[], b"{\"a\":1}"),
            Some("application/json")
        );
        assert_eq!(
            inferred_content_type(&[], b"null"),
            Some("application/json")
        );
        assert_eq!(inferred_content_type(&[], b"42"), Some("application/json"));
        // 非 JSON / 空 → 不推断
        assert_eq!(inferred_content_type(&[], b"<html>hi</html>"), None);
        assert_eq!(inferred_content_type(&[], b""), None);
        assert_eq!(inferred_content_type(&[], &[0, 1, 255]), None);
        // 规则显式设置优先（大小写不敏感检测，不重复注入）
        assert_eq!(
            inferred_content_type(&[("Content-Type".into(), "text/html".into())], b"{}"),
            None
        );
        assert_eq!(
            inferred_content_type(&[("content-type".into(), "text/plain".into())], b"{}"),
            None
        );
    }

    /// 端到端：allowOrigin 声明且匹配 → 回显 + ACAC；不匹配 → 无 ACAO。
    #[tokio::test]
    async fn mock_upstream_allow_origin_tightens_cors() {
        let upstream = MockUpstream::shared().await.unwrap();
        // 匹配：ACAO 回显请求 Origin + ACAC true
        let url = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            delay_ms: 0,
            allow_origin: Some("http://page.example".to_string()),
        });
        let token = url.rsplit('/').next().unwrap();
        let resp = http_get(
            upstream.port(),
            &format!("/m/{token}"),
            &[("Origin", "http://page.example")],
        )
        .await;
        let head = String::from_utf8_lossy(&resp);
        assert!(
            head.contains("Access-Control-Allow-Origin: http://page.example"),
            "{head}"
        );
        assert!(
            head.contains("Access-Control-Allow-Credentials: true"),
            "{head}"
        );
        // 同 token 二次请求已消费 → 404；换新 token 验证不匹配拒
        let url2 = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            delay_ms: 0,
            allow_origin: Some("http://page.example".to_string()),
        });
        let token2 = url2.rsplit('/').next().unwrap();
        let resp2 = http_get(
            upstream.port(),
            &format!("/m/{token2}"),
            &[("Origin", "https://evil.example")],
        )
        .await;
        let head2 = String::from_utf8_lossy(&resp2);
        assert!(
            !head2.contains("Access-Control-Allow-Origin"),
            "不匹配不注入: {head2}"
        );
        assert!(
            !head2.contains("Access-Control-Allow-Credentials"),
            "{head2}"
        );
        // 规则仍可显式自控 CORS（同名覆盖注入，收紧声明下也优先）
        let url3 = upstream.register(MockSpec {
            status: 200,
            headers: vec![(
                "Access-Control-Allow-Origin".to_string(),
                "https://custom.example".to_string(),
            )],
            body: b"".to_vec(),
            delay_ms: 0,
            allow_origin: Some("http://page.example".to_string()),
        });
        let token3 = url3.rsplit('/').next().unwrap();
        let resp3 = http_get(
            upstream.port(),
            &format!("/m/{token3}"),
            &[("Origin", "https://evil.example")],
        )
        .await;
        let head3 = String::from_utf8_lossy(&resp3);
        assert!(
            head3.contains("Access-Control-Allow-Origin: https://custom.example"),
            "{head3}"
        );
    }

    /// 端到端：Content-Type 缺省推断——JSON body 自动 application/json；
    /// 显式 Content-Type / 非 JSON body 不推断。
    #[tokio::test]
    async fn mock_upstream_infers_json_content_type() {
        let upstream = MockUpstream::shared().await.unwrap();
        // JSON body 无显式 CT → 推断
        let url = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: b"{\"ok\":true}".to_vec(),
            delay_ms: 0,
            allow_origin: None,
        });
        let token = url.rsplit('/').next().unwrap();
        let resp = http_get(upstream.port(), &format!("/m/{token}"), &[]).await;
        let head = String::from_utf8_lossy(&resp);
        assert!(head.contains("Content-Type: application/json"), "{head}");
        // 显式优先（规则设 text/csv，JSON body 不覆盖）
        let url2 = upstream.register(MockSpec {
            status: 200,
            headers: vec![("content-type".to_string(), "text/csv".to_string())],
            body: b"a,b\"1\",2".to_vec(),
            delay_ms: 0,
            allow_origin: None,
        });
        let token2 = url2.rsplit('/').next().unwrap();
        let resp2 = http_get(upstream.port(), &format!("/m/{token2}"), &[]).await;
        let head2 = String::from_utf8_lossy(&resp2);
        assert!(head2.contains("content-type: text/csv"), "{head2}");
        assert!(
            !head2.to_lowercase().contains("application/json"),
            "{head2}"
        );
        // 非 JSON body 无显式 CT → 不推断（二进制通道不受影响）
        let url3 = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: vec![0xDE, 0xAD, 0xBE, 0xEF],
            delay_ms: 0,
            allow_origin: None,
        });
        let token3 = url3.rsplit('/').next().unwrap();
        let resp3 = http_get(upstream.port(), &format!("/m/{token3}"), &[]).await;
        let head3 = String::from_utf8_lossy(&resp3);
        assert!(!head3.to_lowercase().contains("content-type"), "{head3}");
    }

    /// preflight 收紧：token 在册且声明 allowOrigin 时，不匹配 Origin 的
    /// OPTIONS 不带任何 CORS 放口头（浏览器拒预检）；未声明的 token 维持
    /// 204 放行；未知 token 也维持 204（token 无关的探测不炸）。
    #[tokio::test]
    async fn mock_upstream_preflight_respects_allow_origin() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upstream = MockUpstream::shared().await.unwrap();
        async fn raw_options(port: u16, path: &str, origin: Option<&str>) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let mut req = format!(
                "OPTIONS {path} HTTP/1.1\r\nHost: x\r\nAccess-Control-Request-Method: POST\r\nConnection: close\r\n"
            );
            if let Some(o) = origin {
                req.push_str(&format!("Origin: {o}\r\n"));
            }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).to_string()
        }
        let port = upstream.port();
        // 在册收紧 token：不匹配 Origin → 204 但零 CORS 头
        let url = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: b"".to_vec(),
            delay_ms: 0,
            allow_origin: Some("http://page.example".to_string()),
        });
        let token = url.rsplit('/').next().unwrap().to_string();
        let resp = raw_options(port, &format!("/m/{token}"), Some("https://evil.example")).await;
        assert!(
            resp.starts_with("HTTP/1.1 204"),
            "仍 204 空体: {}",
            &resp[..resp.len().min(30)]
        );
        assert!(
            !resp.contains("Access-Control-Allow-"),
            "不匹配零放口头: {resp}"
        );
        // 匹配 Origin → 完整放口头（ACAO 回显 + ACAM/ACRH）
        let url2 = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: b"".to_vec(),
            delay_ms: 0,
            allow_origin: Some("http://page.example".to_string()),
        });
        let token2 = url2.rsplit('/').next().unwrap().to_string();
        let resp2 = raw_options(port, &format!("/m/{token2}"), Some("http://page.example")).await;
        assert!(
            resp2.contains("Access-Control-Allow-Origin: http://page.example"),
            "{resp2}"
        );
        assert!(resp2.contains("Access-Control-Allow-Methods"), "{resp2}");
        // 注意：preflight 不消费 token（上方两次 OPTIONS 后 spec 仍在）
        let url3 = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: b"".to_vec(),
            delay_ms: 0,
            allow_origin: None,
        });
        let token3 = url3.rsplit('/').next().unwrap().to_string();
        let resp3 = raw_options(port, &format!("/m/{token3}"), Some("https://any.example")).await;
        assert!(
            resp3.contains("Access-Control-Allow-Origin: https://any.example"),
            "未声明维持宽松: {resp3}"
        );
        // 未知 token：维持 204 放行（token 无关探测）
        let resp4 = raw_options(port, "/m/nonexistent", Some("https://any.example")).await;
        assert!(resp4.starts_with("HTTP/1.1 204"));
        assert!(
            resp4.contains("Access-Control-Allow-Origin: https://any.example"),
            "{resp4}"
        );
    }

    // ---------------- 请求 body drain（F-G-11 / 二轮 N-1）----------------

    /// 测试用 loopback TCP 连接对：(client, server)
    async fn tcp_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    /// drain 结束后 stream 无残留字节（声明长度 / 结束标记内的字节已全部消费）：
    /// 短超时读应超时而非读到数据
    async fn assert_no_leftover(stream: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut probe = [0u8; 16];
        let r = tokio::time::timeout(Duration::from_millis(100), stream.read(&mut probe)).await;
        assert!(r.is_err(), "drain 后仍有残留字节未消费: {r:?}");
    }

    const CHUNKED_HEAD: &[u8] =
        b"POST /m/x HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    /// 结束标记到达后 drain 的返回时限（远小于 2s 超时兜底：旧实现无结束标记
    /// 识别，每个 chunked 请求固定等满 2s）
    const DRAIN_BUDGET: Duration = Duration::from_millis(1500);

    /// ① 单个 read 含完整结束标记（`5\r\nhello\r\n0\r\n\r\n`）→ 立即返回，
    /// 不等 2s 超时；全部字节被消费
    #[tokio::test]
    async fn drain_chunked_end_marker_in_single_read_returns_without_waiting() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tcp_pair().await;
        client.write_all(b"5\r\nhello\r\n0\r\n\r\n").await.unwrap();
        let t0 = Instant::now();
        let truncated = tokio::time::timeout(
            DRAIN_BUDGET,
            drain_request_body(&mut server, CHUNKED_HEAD, None, Some("chunked")),
        )
        .await
        .expect("结束标记已到达，drain 不得等到 2s 超时");
        assert!(!truncated);
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        assert_no_leftover(&mut server).await;
    }

    /// ② 结束标记跨 read 边界：A. last-chunk 行半截 `0\r` 随头到达、`\n\r\n`
    /// 下一 read 到达（孤立 CR 拼接）；B. chunk 数据半截跨 read（按计数跳过）
    /// ——扫描器均能拼接识别，不等 2s
    #[tokio::test]
    async fn drain_chunked_end_marker_split_across_reads_is_stitched() {
        use tokio::io::AsyncWriteExt;
        // 场景 A：head_buf 已含 `5\r\nhello\r\n0\r`，stream 送 `\n\r\n`
        let (mut client, mut server) = tcp_pair().await;
        let mut head = CHUNKED_HEAD.to_vec();
        head.extend_from_slice(b"5\r\nhello\r\n0\r");
        client.write_all(b"\n\r\n").await.unwrap();
        let truncated = tokio::time::timeout(
            DRAIN_BUDGET,
            drain_request_body(&mut server, &head, None, Some("chunked")),
        )
        .await
        .expect("跨 read 的 CRLF 须拼接识别，不得等到 2s 超时");
        assert!(!truncated);
        assert_no_leftover(&mut server).await;
        // 场景 B：head_buf 含 `5\r\nhe`，stream 送 `llo\r\n0\r\n\r\n`
        let (mut client, mut server) = tcp_pair().await;
        let mut head = CHUNKED_HEAD.to_vec();
        head.extend_from_slice(b"5\r\nhe");
        client.write_all(b"llo\r\n0\r\n\r\n").await.unwrap();
        let truncated = tokio::time::timeout(
            DRAIN_BUDGET,
            drain_request_body(&mut server, &head, None, Some("chunked")),
        )
        .await
        .expect("chunk 数据半截跨 read 须按计数跳过，不得等到 2s 超时");
        assert!(!truncated);
        assert_no_leftover(&mut server).await;
    }

    /// ③ trailer 形态 `0\r\nX-Trailer: v\r\n\r\n`：读到 last-chunk 行后继续读到
    /// 空行即结束，不等 2s
    #[tokio::test]
    async fn drain_chunked_end_marker_with_trailers_returns_without_waiting() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tcp_pair().await;
        client
            .write_all(b"3\r\nabc\r\n0\r\nX-Trailer: v\r\n\r\n")
            .await
            .unwrap();
        let truncated = tokio::time::timeout(
            DRAIN_BUDGET,
            drain_request_body(&mut server, CHUNKED_HEAD, None, Some("chunked")),
        )
        .await
        .expect("trailer 后的空行即结束，不得等到 2s 超时");
        assert!(!truncated);
        assert_no_leftover(&mut server).await;
    }

    /// ④ 超限截断：无结束标记的 chunked body 超过 1MB → 读满上限即放弃并
    /// 如实返回 true（超限；不等 2s、不等对端发完）。旧实现此时返回 false
    ///（读满上限却按「未超限」披露，与 Content-Length 分支及函数文档相悖）
    #[tokio::test]
    async fn drain_chunked_over_limit_is_truncated_and_reported() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tcp_pair().await;
        // 对端持续发送 64KB chunk 不结束（总量 >1MB + 余量）；写入放后台任务
        //（服务端读满 1MB 后不再读，剩余字节留在内核缓冲，不得阻塞测试）
        let writer = tokio::spawn(async move {
            let chunk = format!("{:x}\r\n{}\r\n", 64 * 1024, "x".repeat(64 * 1024));
            for _ in 0..20 {
                if client.write_all(chunk.as_bytes()).await.is_err() {
                    break;
                }
            }
            let _ = client.shutdown().await;
        });
        let t0 = Instant::now();
        let truncated = tokio::time::timeout(
            DRAIN_BUDGET,
            drain_request_body(&mut server, CHUNKED_HEAD, None, Some("chunked")),
        )
        .await
        .expect("读满上限即返回，不等 2s");
        assert!(truncated, "chunked 读满 1MB 仍未见结束标记 = 超限放弃，须如实返回");
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        writer.abort();
    }

    /// ⑤ Content-Length 上游 POST：按声明长度读满即返回（未超限），字节全部消费
    #[tokio::test]
    async fn drain_content_length_post_reads_declared_bytes() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tcp_pair().await;
        let head = b"POST /m/x HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\n";
        client.write_all(b"hello world").await.unwrap();
        let truncated = tokio::time::timeout(
            DRAIN_BUDGET,
            drain_request_body(&mut server, head, Some("11"), None),
        )
        .await
        .expect("声明长度读满即返回");
        assert!(!truncated);
        assert_no_leftover(&mut server).await;
    }

    /// ⑥ 端到端：经真实 listener 的 chunked POST mock 请求，结束标记到达即回
    /// 规则 status（旧实现每个 chunked mock 请求固定 +2s）
    #[tokio::test]
    async fn mock_upstream_answers_chunked_post_without_drain_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upstream = MockUpstream::shared().await.unwrap();
        let url = upstream.register(MockSpec {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            delay_ms: 0,
            allow_origin: None,
        });
        let token = url.rsplit('/').next().unwrap();
        let port = upstream.port();
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        s.write_all(
            format!(
                "POST /m/{token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let t0 = Instant::now();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        assert!(
            buf.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&buf[..buf.len().min(40)])
        );
        assert!(
            t0.elapsed() < DRAIN_BUDGET,
            "结束标记到达即响应，不得等满 2s: {:?}",
            t0.elapsed()
        );
    }
}
