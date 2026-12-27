//! hosts 拉取与合并。
//!
//! 出口策略（Settings.upstreamProxy，进程级一项，由 InstanceService 在启动与保存
//! 设置时写入 [`set_fetch_upstream`]）：
//! - 非空 → 经该上游拉取（http / socks5，由上游解析域名）。为什么拉取也要走上游：
//!   实例代理未命中流量走上游而拉取不走，在「本机解析器解不出内网域名、靠本机代理
//!   工具出网」的机器上（VPN 分域 DNS + Whistle/Clash），配了上游实例照样起不来——
//!   两处同一出口才自洽
//! - 空 → 直连，且强制 `no_proxy()`（hosts 源常为内网地址，不能被终端代理环境变量劫持）
//! 双超时防挂起。客户端按上游缓存复用（连接池不因每次拉取重建）。

use std::collections::HashMap;
use std::time::Duration;

use once_cell::sync::Lazy;

use crate::domain::hosts::HostRules;
use crate::domain::hosts_source::{parse_source_body, HostsSourceParseError};
use crate::domain::environment::HostsSource;
use crate::domain::redact::redact_url;
use crate::error::AppError;
use crate::infrastructure::proxy::parse_upstream;

/// 当前上游（设置原值；None/空 = 直连）
static FETCH_UPSTREAM: Lazy<std::sync::RwLock<Option<String>>> =
    Lazy::new(|| std::sync::RwLock::new(None));
/// 按上游字符串缓存的客户端（"" = 直连）
static CLIENTS: Lazy<std::sync::Mutex<HashMap<String, reqwest::Client>>> =
    Lazy::new(|| std::sync::Mutex::new(HashMap::new()));

/// 切换拉取出口（Settings 保存 / 启动期读取后调用）。None = 直连
pub fn set_fetch_upstream(raw: Option<String>) {
    *FETCH_UPSTREAM.write().unwrap() = raw.filter(|s| !s.trim().is_empty());
}

fn current_upstream() -> Option<String> {
    FETCH_UPSTREAM.read().unwrap().clone()
}

/// 直连 / 经上游的客户端（按上游缓存）。上游值在保存时已校验，这里解析失败按内部错误
fn client_for(upstream: Option<&str>) -> Result<reqwest::Client, AppError> {
    let key = upstream.unwrap_or_default().to_string();
    if let Some(c) = CLIENTS.lock().unwrap().get(&key) {
        return Ok(c.clone());
    }
    let mut builder = reqwest::Client::builder()
        // 显式上游之外不受环境变量/系统代理干扰：出口只由设置决定，可复现
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    if let Some(parsed) = parse_upstream(&key).map_err(AppError::internal)? {
        let proxy = reqwest::Proxy::all(parsed.to_url())
            .map_err(|e| AppError::internal(format!("上游代理无效: {e}")))?;
        builder = builder.proxy(proxy);
    }
    let client = builder
        .build()
        .map_err(|e| AppError::internal(format!("构建 hosts HTTP 客户端失败: {e}")))?;
    CLIENTS.lock().unwrap().insert(key, client.clone());
    Ok(client)
}

/// reqwest 错误链里是否是 DNS 解析失败（hyper-util 的 "dns error: failed to lookup
/// address information" 等）。用于把 HOSTS_FETCH_FAILED 的 message 变成能自解释的：
/// 用户看到 "error sending request" 根本想不到是解析器/VPN 的事
fn is_dns_failure(err: &reqwest::Error) -> bool {
    let mut cur: Option<&dyn std::error::Error> = Some(err);
    while let Some(e) = cur {
        let text = e.to_string().to_ascii_lowercase();
        if text.contains("dns error")
            || text.contains("failed to lookup address")
            || text.contains("nodename nor servname")
            || text.contains("failed to resolve")
            || text.contains("getaddrinfo")
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// HOSTS_FETCH_FAILED 的 message：基础原因 + 当前出口 + DNS 失败提示。
/// URL 经 `redact_url`（内网 hosts 源常以 query 携带凭据/环境标识，message 会落 Activity 与
/// CLI 输出）；`err` 已由调用方 `without_url()` 剥掉 reqwest 自带的 URL 回显
fn fetch_failed_message(url: &str, err: &reqwest::Error, upstream: Option<&str>) -> String {
    let mut msg = format!("拉取 DNS 配置失败({}): {err}", redact_url(url));
    if let Some(u) = upstream {
        msg.push_str(&format!("（经上游代理 {u}）"));
    }
    if is_dns_failure(err) {
        msg.push_str(
            "。域名解析失败：系统解析器无法解析该主机——VPN/分域 DNS 未覆盖此域名时，请在设置页配置上游代理（或修正 VPN 的 DNS 配置）",
        );
    }
    msg
}

const LOCAL_HOSTS_PATH: &str = "/etc/hosts";

/// hosts 源响应体字节上限（2 MiB）：防上游返回超大/无限响应体把内存吃满。
/// 流式 chunk 累计，超限即中止并报 HOSTS_FETCH_FAILED（与读取失败同码，消息说明上限）
pub const MAX_SOURCE_BODY_BYTES: usize = 2 * 1024 * 1024;

/// 源文本解析统一映射：hosts 文本与 JSON 包装同入口（[`parse_source_body`]）；
/// JSON 语法错误 / 不支持的 JSON 结构 → 400 HOSTS_SOURCE_INVALID（不静默当文本）。
/// message 不含 URL：远程源 query 常携凭据，不能借解析错误回显
fn parse_source_text(body: &str, origin: &str) -> Result<HostRules, AppError> {
    parse_source_body(body).map_err(|e: HostsSourceParseError| {
        AppError::business(
            400,
            "HOSTS_SOURCE_INVALID",
            format!("hosts 源解析失败（{origin}）: {e}"),
        )
    })
}

/// 读取本地 hosts 打底；读不到（权限/平台差异）返回空映射，不阻断启动
pub fn read_local_hosts() -> HostRules {
    std::fs::read_to_string(LOCAL_HOSTS_PATH)
        .map(|text| HostRules::parse(&text))
        .unwrap_or_default()
}

/// 拉取远程 hosts；非 2xx 显式报错。出口 = 当前设置的上游（见模块文档）
pub async fn fetch_remote(url: &str) -> Result<HostRules, AppError> {
    fetch_remote_via(url, current_upstream().as_deref()).await
}

/// [`fetch_remote`] 的参数化形态（测试直接指定出口，不动进程级设置）
pub async fn fetch_remote_via(url: &str, upstream: Option<&str>) -> Result<HostRules, AppError> {
    let client = client_for(upstream)?;
    // 三处失败分支的 reqwest::Error 一律 without_url()：reqwest 的 Display 自带完整 URL
    // （`error sending request for url (http://...?token=x)`），原样拼入 message 会把 query 里的
    // 凭据写进 Activity / API 错误体 / CLI 输出。without_url 只剥 URL、不改 source 链，
    // is_dns_failure 的遍历判定不受影响
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| {
            let e = e.without_url();
            AppError::business(500, "HOSTS_FETCH_FAILED", fetch_failed_message(url, &e, upstream))
        })?
        .error_for_status()
        .map_err(|e| {
            let e = e.without_url();
            AppError::business(500, "HOSTS_FETCH_FAILED", format!("HTTP 请求失败: {e}"))
        })?;
    // body 中途断连同样归 HOSTS_FETCH_FAILED（否则走 From<reqwest::Error> 变 INTERNAL_ERROR：
    // CLI exit 1、MCP 得内部错误，与连接失败同因不同码）。
    // 流式累计带上限：不能用 resp.text()（无大小上界，恶意/错配源可返回 GB 级 body）
    let mut raw: Vec<u8> = Vec::new();
    loop {
        let chunk = resp.chunk().await.map_err(|e| {
            let e = e.without_url();
            AppError::business(500, "HOSTS_FETCH_FAILED", format!("读取 hosts 源响应体失败: {e}"))
        })?;
        let Some(chunk) = chunk else { break };
        if raw.len() + chunk.len() > MAX_SOURCE_BODY_BYTES {
            return Err(AppError::business(
                500,
                "HOSTS_FETCH_FAILED",
                format!(
                    "hosts 源响应体超过上限 {} MiB，已中止拉取",
                    MAX_SOURCE_BODY_BYTES / 1024 / 1024
                ),
            ));
        }
        raw.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&raw);
    parse_source_text(&text, "remote")
}

/// 解析实例要注入的 HostRules（local / remote 同构：源自身非空才继续，本地 /etc/hosts 打底，源同名覆盖）：
/// - None → Ok(None)（不注入）
/// - Local(text) → 解析（hosts 文本或 JSON 包装同入口）后为空（全注释/全无效）→ HOSTS_EMPTY；
///   JSON 语法/结构不受支持 → 400 HOSTS_SOURCE_INVALID；否则与 /etc/hosts 合并
/// - Remote(url) → 现拉后同解析同判空（HOSTS_EMPTY / HOSTS_SOURCE_INVALID）；拉取失败 →
///   HOSTS_FETCH_FAILED（本层不接受缓存降级；启动降级策略由 InstanceService 按设置决定）
///
/// 「源自身为空」独立于「合并后为空」判定（why）：/etc/hosts 打底是代理必须承担的
/// （走 --proxy-server 后 Chrome 不再查系统 hosts），但它不是用户配的源——用户填了空文本
/// 却靠打底通过创建校验，启动时才发现没规则，违背前移校验目的。原代码只判合并后非空，
/// 本机 /etc/hosts 有非回环条目时空源也能过，v0.8.0 一并修（remote 同样适用）。
///
/// 创建/编辑环境时的前移校验也走本函数（environment_service），保证「创建时能过」
/// 与「启动时能起」是同一套语义，不会出现校验通过但启动失败的裂缝。
pub async fn resolve(source: &HostsSource) -> Result<Option<HostRules>, AppError> {
    let source_rules = match source {
        HostsSource::None => return Ok(None),
        HostsSource::Local(text) => parse_source_text(text, "local")?,
        HostsSource::Remote(url) => fetch_remote(url).await?,
    };

    merge_or_empty(&read_local_hosts(), &source_rules, source)
}

/// 源自身判空 + 合并（纯函数，便于不依赖本机 /etc/hosts 地单测）。
/// 源自身为空 → HOSTS_EMPTY，不管 local_base 是否有内容（见 resolve 注释 why）。
/// 源非空时合并结果必非空，无需再判合并后空。
fn merge_or_empty(
    local_base: &HostRules,
    source_rules: &HostRules,
    source: &HostsSource,
) -> Result<Option<HostRules>, AppError> {
    if source_rules.is_empty() {
        let what = match source {
            HostsSource::Local(_) => "本地文本".to_string(),
            // URL 同 fetch_failed_message：Activity 落库不留 query 里的凭据
            HostsSource::Remote(url) => format!("源: {}", redact_url(url)),
            HostsSource::None => unreachable!("resolve 对 None 已提前返回"),
        };
        return Err(AppError::business(
            500,
            "HOSTS_EMPTY",
            format!("hosts 配置为空（源无有效记录）: {what}"),
        ));
    }
    Ok(Some(HostRules::merge(local_base, source_rules)))
}

#[cfg(test)]
mod tests {
       use super::*;
    use crate::domain::hosts::HostRules;

    /// None → 不注入（不出网络、不读文件）
    #[tokio::test]
    async fn none_source_yields_none() {
        assert!(matches!(resolve(&HostsSource::None).await, Ok(None)));
    }

    /// Local：文本解析后与 /etc/hosts 合并（本地打底、文本覆盖）。
    /// 断言「文本里的条目一定在」而不是具体条数——/etc/hosts 因机器而异，
    /// 但文本条目丢失就是 bug；再断言文本条目的 IP 是文本给的（同名覆盖方向）。
    #[tokio::test]
    async fn local_text_merges_over_etc_hosts() {
        let rules = resolve(&HostsSource::Local(
            "# 内网映射\n10.7.7.7 p4-local.test\n10.7.7.8 p4-other.test\n".into(),
        ))
        .await
        .unwrap()
        .expect("有有效条目 → Some");
        let json = rules.to_snapshot_json();
        assert!(json.contains("p4-local.test") && json.contains("10.7.7.7"));
        assert!(json.contains("p4-other.test"));
        // 合并而不是替换：结果不应少于文本自身的条目数
        assert!(rules.len() >= HostRules::parse("10.7.7.7 p4-local.test\n10.7.7.8 p4-other.test\n").len());
    }

    /// Local 空文本（全注释/全无效）→ HOSTS_EMPTY，**即使 /etc/hosts 打底非空也拒绝**。
    /// 这是前移校验的核心价值：用户填了空文本就不能创建成功，不能靠打底蒙混。
    /// 直接调 merge_or_empty 传构造的 base：不依赖本机 /etc/hosts（走 resolve 整体会被
    /// 本机打底内容影响，测试结果随机器变）。
    #[test]
    fn local_empty_text_is_hosts_empty_even_with_local_base() {
        let empty = HostRules::parse("# 只有注释\n\n");
        let err = merge_or_empty(&HostRules::default(), &empty, &HostsSource::Local("".into()))
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_EMPTY");

        let base = HostRules::parse("10.9.9.9 base.test\n");
        let err = merge_or_empty(&base, &empty, &HostsSource::Local("".into())).unwrap_err();
        assert_eq!(err.code(), "HOSTS_EMPTY", "打底非空不掩盖源为空");
    }

    /// 非空源 + 打底 → 合并结果含两者（打底条目不丢，源条目在）
    #[test]
    fn nonempty_source_merges_with_local_base() {
        let base = HostRules::parse("10.9.9.9 base.test\n");
        let src = HostRules::parse("10.5.5.5 src.test\n");
        let merged = merge_or_empty(&base, &src, &HostsSource::Local("x".into()))
            .unwrap()
            .unwrap();
        assert_eq!(merged.len(), 2);
        let json = merged.to_snapshot_json();
        assert!(json.contains("base.test") && json.contains("src.test"));
    }

    /// Remote 返回纯注释（源自身为空）→ HOSTS_EMPTY，与 local 同构（原代码只判合并后非空，
    /// 本机 /etc/hosts 有条目时空内容也能过——v0.8.0 一并修）
    #[tokio::test]
    async fn remote_comment_only_body_is_hosts_empty() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = "# 没有任何映射\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        });
        let err = resolve(&HostsSource::Remote(format!("http://{addr}/hosts")))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_EMPTY");
    }

    /// Remote 拉取失败 → HOSTS_FETCH_FAILED（假上游直接关连接），不接受缓存降级
    #[tokio::test]
    async fn remote_unreachable_is_fetch_failed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // 收到连接即丢弃：客户端读响应失败
            let _ = listener.accept().await;
        });
        let err = resolve(&HostsSource::Remote(format!("http://{addr}/hosts")))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED");
    }

    /// DNS 解析失败（.invalid 顶级域保证无记录）→ HOSTS_FETCH_FAILED，message 点名
    /// 「域名解析失败」并指向上游代理设置；用户不必再猜 "error sending request" 是什么
    #[tokio::test]
    async fn dns_failure_message_explains_resolver_and_upstream() {
        let err = fetch_remote_via("http://no-such-host.invalid/hosts", None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED");
        let msg = err.to_string();
        assert!(msg.contains("域名解析失败"), "{msg}");
        assert!(msg.contains("上游代理"), "{msg}");
        assert!(!msg.contains("经上游代理"), "直连不标注上游: {msg}");
    }

    /// 配置了 http 上游 → 拉取经上游：假上游不解析目标，直接按 absolute-form 回 hosts 文本
    /// （目标主机名故意不可解析，证明域名交给了上游）；失败时 message 标注出口
    #[tokio::test]
    async fn fetch_via_http_upstream_delegates_resolution() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: std::sync::Arc<std::sync::Mutex<String>> = Default::default();
        let seen2 = seen.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let n = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await.unwrap();
            *seen2.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = "10.5.5.6 via-upstream.test\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        });
        let upstream = format!("http://{addr}");
        let rules = fetch_remote_via("http://intranet-only.test/hosts", Some(&upstream))
            .await
            .unwrap();
        assert!(rules.to_snapshot_json().contains("via-upstream.test"));
        let got = seen.lock().unwrap().clone();
        assert!(
            got.starts_with("GET http://intranet-only.test/hosts HTTP/1.1\r\n"),
            "absolute-form 交上游: {got:?}"
        );
        // 上游连不上 → 失败 message 标注出口
        let dead_port = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let dead = format!("http://127.0.0.1:{dead_port}");
        let err = fetch_remote_via("http://x.test/hosts", Some(&dead))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED");
        assert!(err.to_string().contains(&dead), "标注上游: {err}");
    }

    /// Remote 正常路径：本地 TcpListener 假上游回 hosts 文本 → 合并结果含其条目
    #[tokio::test]
    async fn remote_fetch_merges_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = "10.5.5.5 p4-remote.test\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        });
        let rules = resolve(&HostsSource::Remote(format!("http://{addr}/hosts")))
            .await
            .unwrap()
            .expect("有有效条目 → Some");
        let json = rules.to_snapshot_json();
        assert!(json.contains("p4-remote.test") && json.contains("10.5.5.5"));
    }

    /// 本地源允许粘贴 JSON 包装（与远程同构）：hosts 文本 / JSON 包装都走 parse_source_body
    #[tokio::test]
    async fn local_source_accepts_json_wrapper() {
        let rules = resolve(&HostsSource::Local(
            r#"{"hosts":[{"ip":"10.7.7.7","host":"json-local.example.com"}]}"#.into(),
        ))
        .await
        .unwrap()
        .expect("有效 JSON 条目 → Some");
        assert_eq!(rules.lookup("json-local.example.com"), Some("10.7.7.7"));
    }

    /// 本地源坏 JSON / 未知结构 → 400 HOSTS_SOURCE_INVALID（显式报错，不当 hosts 文本静默）
    #[tokio::test]
    async fn local_source_invalid_json_is_source_invalid() {
        let err = resolve(&HostsSource::Local("{ \"hosts\": ".into())).await.unwrap_err();
        assert_eq!((err.status(), err.code()), (400, "HOSTS_SOURCE_INVALID"));
        assert!(err.to_string().contains("语法错误"), "{err}");

        let err = resolve(&HostsSource::Local(r#"{"foo":1}"#.into())).await.unwrap_err();
        assert_eq!((err.status(), err.code()), (400, "HOSTS_SOURCE_INVALID"));
        assert!(err.to_string().contains("content"), "消息列出支持的包装: {err}");
    }

    /// 一次性 HTTP 假上游：先读掉请求再回指定 body（不读请求就关连接会因接收缓冲有
    /// 未读数据发 RST，客户端可能拿不到完整 body），写完 shutdown 优雅发 FIN
    async fn serve_body(body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = vec![0u8; 2048];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, head.as_bytes()).await;
            // 客户端可能在超限时提前断连，写失败忽略
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, &body).await;
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut sock).await;
        });
        format!("http://{addr}/hosts")
    }

    /// 远程源回 JSON 包装（数组 / content / data）→ 同构解析入表
    #[tokio::test]
    async fn remote_json_wrappers_are_parsed() {
        let url = serve_body(
            br#"{"data":{"list":[{"ip":"10.5.5.10","host":"remote-json.example.com"},{"ip":"127.0.0.1","host":"loop.example.com"}]}}"#
                .to_vec(),
        )
        .await;
        let rules = fetch_remote_via(&url, None).await.unwrap();
        assert_eq!(rules.lookup("remote-json.example.com"), Some("10.5.5.10"));
        assert_eq!(rules.lookup("loop.example.com"), None, "JSON 条目不得绕过回环过滤");

        let url = serve_body(b"[{\"ip\":\"10.5.5.11\",\"host\":\"array-json.example.com\"}]".to_vec()).await;
        let rules = fetch_remote_via(&url, None).await.unwrap();
        assert_eq!(rules.lookup("array-json.example.com"), Some("10.5.5.11"));
    }

    /// 远程源坏 JSON / 未知结构 → 400 HOSTS_SOURCE_INVALID（不静默当文本），
    /// message 不含 query 凭据
    #[tokio::test]
    async fn remote_invalid_json_is_source_invalid() {
        let url = serve_body(b"{ \"hosts\": ".to_vec()).await;
        let url = format!("{url}?token=abc");
        let err = fetch_remote_via(&url, None).await.unwrap_err();
        assert_eq!((err.status(), err.code()), (400, "HOSTS_SOURCE_INVALID"));
        let msg = err.to_string();
        assert!(msg.contains("语法错误"), "{msg}");
        assert!(!msg.contains("abc"), "不泄露 query 凭据: {msg}");

        let url = serve_body(br#"{"nope":1}"#.to_vec()).await;
        let err = fetch_remote_via(&url, None).await.unwrap_err();
        assert_eq!((err.status(), err.code()), (400, "HOSTS_SOURCE_INVALID"));
        assert!(err.to_string().contains("list"), "列出支持包装: {err}");
    }

    /// 响应体超 2MiB → HOSTS_FETCH_FAILED，message 说明上限（流式累计，不读满内存）
    #[tokio::test]
    async fn remote_body_over_limit_is_fetch_failed() {
        let mut body = vec![b'#'; MAX_SOURCE_BODY_BYTES + 1024];
        body.extend_from_slice(b"\n192.0.2.1 over.example.com\n");
        let url = serve_body(body).await;
        let err = fetch_remote_via(&url, None).await.unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED");
        assert!(err.to_string().contains("上限"), "{err}");
    }

    /// 拉取失败 message 不回显含 query 的原始 URL（hosts 源常以 `?token=` 携带凭据，message 会落
    /// Activity / API 错误体 / CLI 输出）。用「连得上但 404」的假上游：reqwest 对 `error_for_status`
    /// 的 Display 自带 `for url (http://...?token=x)`，必须 `without_url()` 剥掉；`fetch_failed_message`
    /// 里的 URL 则经 `redact_url`。连接被拒的用例（127.0.0.1:1）Display 本来就不含 URL，证明不了脱敏生效
    #[tokio::test]
    async fn fetch_failure_message_never_leaks_query_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // 回 404：走 error_for_status 分支（reqwest Display 含完整 URL 的那条路径）
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut sock,
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        });
        let err = fetch_remote_via(&format!("http://{addr}/hosts?token=abc&env=qa"), None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED");
        let msg = err.to_string();
        assert!(msg.contains("404"), "保留状态码便于排查: {msg}");
        assert!(!msg.contains("abc"), "token 值不得进 message: {msg}");
        assert!(!msg.contains("token=abc"), "原始 query 不得回显: {msg}");

        // send() 阶段失败（连接被拒）同样不带 URL；is_dns_failure 的链遍历不受 without_url 影响
        let err = fetch_remote_via("http://127.0.0.1:1/hosts?token=abc", None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED");
        assert!(!err.to_string().contains("abc"), "{}", err);

        // HOSTS_EMPTY（拉成功但源无有效记录）的 message 同样不留 query 凭据
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut sock,
                b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\n# only comment\n",
            )
            .await;
        });
        let err = resolve(&HostsSource::Remote(format!("http://{addr}/hosts?token=abc")))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_EMPTY");
        assert!(!err.to_string().contains("abc"), "HOSTS_EMPTY message 不回显凭据: {err}");
    }
}