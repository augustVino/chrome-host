//! 代理套组在页面层的执行：HTTPS 的 localMap / remoteMap 经 CDP `Fetch` 域生效。
//!
//! 为什么需要这一层：实例代理对 `CONNECT host:443` 只建 TCP 隧道，path/query 在
//! TLS 内不可见，明文代理层（`infrastructure/proxy`）的映射对 HTTPS 无能为力；
//! CDP `Fetch` 域在浏览器内按完整 URL pause 请求，是 HTTPS 唯一能改写的地方。
//! 两层共用 `domain::proxy_rules` 的同一份匹配 / 路径安全 / 改写语义，本文件只做
//! 「CDP 动作 + 文件读取」这一层 IO，不复制任何匹配逻辑。
//!
//! 动作分工：
//! - localMap → [`Fetch.fulfillRequest`] 直回文件字节。真机实测（Chrome 159）：
//!   `body` 字段正常交付、请求 URL 保持不变（相对路径资源照常解析、不占回环
//!   端口）；已废弃的 `binaryBody` 字段不交付——`fetch_mock.rs` 模块注释里
//!   「fulfillRequest 不交付响应体」的旧结论来自后者。
//! - remoteMap → [`Fetch.continueRequest`] `{url}` 改写，浏览器自行重发目标 URL，
//!   经代理 CONNECT 到新 host（新 host 的 hosts 查表在代理层自然生效）。
//! - 请求 host 命中 hosts → 裸放行。hosts 永远优先于映射：若这里先改写了，代理层
//!   根本看不到原始 URL，hosts 优先形同虚设。
//! - OPTIONS 预检命中映射 → 直接 204 + CORS，不转发。
//!
//! 优先级（与代理层同构）：agent 会话级 intercept 规则 > hosts > localMap >
//! remoteMap > 直连。agent 规则在 `intercept.rs` 先判，未命中才进这里。
//!
//! 不变量：
//! - 决策在事件流内进行（watch_loop 路径，不碰命令串行锁）；CDP 发送失败由调用方
//!   裸 continue 兜底（requestPaused 不回应 = 页面挂死）。
//! - `Fetch.enable` 的 patterns 是 **session 级整表替换**：agent 规则与 maps 必须
//!   并集下发（[`sync_fetch_enable`]），任一侧单独 enable 都会把另一侧冲掉。
//! - attach 链里 `Fetch.enable` 必须是**最后一条**命令：早于任何 renderer 依赖命令
//!   （Page/DOM/CSS.enable、Page.getFrameTree）会在导航中的会话上自锁 15s（不变量
//!   与真机证据见 `events::enable_session_domains`）。
//! - maps 状态按实例登记在 `PageService` 级（[`Watched`] 随断连被 watch_loop 从
//!   登记表摘除，状态不能只挂在它上面），establish 时复制进新 Watched；每个
//!   session 的 attach 钩子据此重新下发（新 tab / 重连 / 按需 attach 的帧会话同
//!   一入口）。
//! - 覆盖边界：只有 page 与 iframe session 被 attach，service worker / worker
//!   发起的请求不经映射；WebSocket 不在 Fetch 可 pause 的资源类型内。

use std::collections::HashSet;
use std::path::Path;

use serde_json::{json, Value};

use super::cdp_send;
use super::state::Watched;
use crate::domain::fetch_rules::InterceptRule;
use crate::domain::hosts::HostRules;
use crate::domain::proxy_rules::{
    cdp_url_patterns, first_local_map, first_remote_map, mime_for_ext, prefix_len,
    resolve_local_path, rewrite_remote, rule_matches, LocalMapRule, LocalResolution,
    RemoteMapRule, LOCAL_MAP_HEADER, LOCAL_MAP_MAX_BYTES, LOCAL_MAP_METHOD_NOT_ALLOWED_BODY,
    LOCAL_MAP_NOT_FOUND_BODY,
};
use crate::error::AppError;
use crate::infrastructure::cdp::page_cdp::SharedPageConn;

// ---------------------------------------------------------------------------
// MapState
// ---------------------------------------------------------------------------

/// 一个实例在页面层生效的代理套组状态（已编译形态：已剔除 disabled）。
/// 由 `instance_service` 在套组绑定 / hosts 热更新时经 `set_proxy_maps` 推入；
/// `hosts` 是「跳过集合」：请求 host 在表中即裸放行，交给代理层的 hosts 查表。
#[derive(Debug, Clone)]
pub struct MapState {
    /// 已按最长前缀排序（`first_local_map` 的前置条件）
    pub local: Vec<LocalMapRule>,
    pub remote: Vec<RemoteMapRule>,
    pub hosts: HostRules,
    /// CDP Fetch urlPattern（全资源类型）；空 = 无规则
    patterns: Vec<String>,
    /// 下发时刻（epoch ms；GET intercept 披露）
    pub live_since_ms: i64,
}

impl MapState {
    /// 规则表在这里再排一次（幂等）：`first_*_map` 要求最长前缀序，调用方传编译
    /// 形态即可、不必关心顺序。生产构造点是 instance_service 的代理策略推送。
    pub fn new(mut local: Vec<LocalMapRule>, mut remote: Vec<RemoteMapRule>, hosts: HostRules) -> Self {
        local.sort_by_key(|r| std::cmp::Reverse(prefix_len(&r.path)));
        remote.sort_by_key(|r| std::cmp::Reverse(prefix_len(&r.path)));
        let patterns = cdp_url_patterns(&local, &remote);
        MapState { local, remote, hosts, patterns, live_since_ms: chrono::Utc::now().timestamp_millis() }
    }

    /// 两类规则都为空（`set_proxy_maps` 据此退化为 clear）
    pub fn is_empty(&self) -> bool {
        self.local.is_empty() && self.remote.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Fetch.enable 并集下发
// ---------------------------------------------------------------------------

/// 把 agent 规则与 maps 合成该 session 的 Fetch 状态：并集 → 去重 → 整表替换下发。
/// 任一存在即 `Fetch.enable{patterns}`；都空则 `Fetch.disable`（失败只记 debug：
/// 残留的 enable 随连接重建自然失效，不为此报错）。返回实际武装的 patterns
/// （空 = 已 disable）。
///
/// 不对并集套 `MAX_CDP_PATTERNS`：那是单侧（agent 规则展开 / 单套组规则数）的
/// 上限，两侧各自合法时并集超限只会让「用户规则本来没问题」的 intercept_set 在
/// 套组下发后莫名失败；CDP 侧对 patterns 数量没有硬限制。
pub(crate) async fn sync_fetch_enable(
    conn: &SharedPageConn,
    sid: &str,
    agent_rules: &[InterceptRule],
    maps: Option<&MapState>,
) -> Result<Vec<Value>, AppError> {
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    let mut push = |v: Value| {
        let key = (
            v["urlPattern"].as_str().unwrap_or_default().to_string(),
            v["resourceType"].as_str().map(str::to_string),
        );
        if seen.insert(key) {
            out.push(v);
        }
    };
    for p in crate::domain::fetch_rules::cdp_patterns(agent_rules)? {
        push(p);
    }
    if let Some(m) = maps {
        for p in &m.patterns {
            push(json!({ "urlPattern": p, "requestStage": "Request" }));
        }
    }
    if out.is_empty() {
        if let Err(e) = cdp_send(conn, "Fetch.disable", json!({}), Some(sid)).await {
            tracing::debug!("[page] session {sid} Fetch.disable 失败（忽略）: {e}");
        }
        return Ok(out);
    }
    cdp_send(conn, "Fetch.enable", json!({ "patterns": out }), Some(sid)).await?;
    Ok(out)
}

/// 该 session 的 agent 规则（per-tab InterceptState 里的；帧会话取归属 tab）。
/// 没有状态 = 空（并集里只有 maps）。
pub(crate) fn agent_rules_of(watched: &Watched, sid: &str) -> Vec<InterceptRule> {
    journal_home_tid(watched, sid)
        .and_then(|tid| watched.intercept.lock().unwrap().get(&tid).map(|st| st.rules.clone()))
        .unwrap_or_default()
}

/// journal 归属的 tab：page session 取自身 tid；帧会话取归属 tab（journal 按 tab
/// 分桶，帧内请求的记录落到所在页面）；孤儿帧 / 未知会话 → None（记录丢弃）。
pub(crate) fn journal_home_tid(watched: &Watched, sid: &str) -> Option<String> {
    if let Some(tid) = watched.tabs.lock().unwrap().target_of_session(sid) {
        return Some(tid.to_string());
    }
    super::events::frame_session_lookup(watched, sid).map(|(tab, _)| tab)
}

/// 保证 tab 有 InterceptState 作 journal 归宿（规则可空：maps-only 的 tab 也要能
/// 记录 `local-map` / `passed` 等条目，否则决策无证据面）。已有则不动。
pub(crate) fn ensure_journal_home(watched: &Watched, tid: &str) {
    watched
        .intercept
        .lock()
        .unwrap()
        .entry(tid.to_string())
        .or_insert_with(|| super::intercept::InterceptState::new(Vec::new()));
}

/// 当前已 attach **且握手已完成**的 session（page tab + 已归属帧 + 孤儿帧会话），去重稳定序。
/// `set_proxy_maps` / `clear_proxy_maps` 只对它们整表重下发：握手链还在跑的 session 不在
/// 此列（对导航中的会话武装 Fetch 会把其握手链挂到超时，见 Watched::handshake_done），
/// 它们由链尾自行武装。establish 刚回放完首批 attach 时多数 session 仍在握手中，此刻的
/// set_proxy_maps 对它们是空操作——这是刻意的。
pub(crate) fn attached_sessions(watched: &Watched) -> Vec<String> {
    let done = watched.handshake_done.lock().unwrap();
    let mut out: Vec<String> = watched
        .tabs
        .lock()
        .unwrap()
        .rows
        .iter()
        .filter(|(_, s)| done.contains(s))
        .map(|(_, s)| s.clone())
        .collect();
    for table in watched.frames.lock().unwrap().values() {
        for info in table.frames.values() {
            if let Some(s) = info.session_id.as_ref().filter(|s| done.contains(*s)) {
                out.push(s.clone());
            }
        }
    }
    out.extend(
        watched
            .orphan_frame_sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| done.contains(*s))
            .cloned(),
    );
    out.sort();
    out.dedup();
    out
}

// ---------------------------------------------------------------------------
// requestPaused 决策
// ---------------------------------------------------------------------------

/// 决策结果（供调用方入 journal）。
pub(crate) struct Decision {
    /// `local-map` | `remote-map` | `passed`（与代理层 ProxyKind 字面量同名）
    pub outcome: &'static str,
    /// 命中的规则 id（规则未命名 → None）
    pub rule: Option<String>,
    pub detail: String,
}

pub(crate) enum MapDecision {
    /// 无映射动作：调用方裸 continue 并按 detail 记 `passed`
    Pass(String),
    /// CDP 命令已发出，调用方只入 journal
    Handled(Decision),
}

/// requestPaused 的 maps 分支（agent 规则未命中后调用）。按 hosts → localMap →
/// remoteMap 求值，执行对应 CDP 动作；全部未命中 → [`MapDecision::Pass`]。
/// CDP 发送失败返回 Err（调用方裸 continue 兜底）；文件系统错误按 404 处理，
/// 不上抛（本地映射缺文件是用户可修正的配置问题，不是控制面故障）。
pub(crate) async fn apply_map_decision(
    conn: &SharedPageConn,
    sid: &str,
    params: &Value,
    maps: &MapState,
) -> Result<MapDecision, AppError> {
    let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
        return Ok(MapDecision::Pass("no requestId".into()));
    };
    let url = params.pointer("/request/url").and_then(Value::as_str).unwrap_or("");
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(MapDecision::Pass("url unparsable".into()));
    };
    let Some(host) = parsed.host_str() else {
        return Ok(MapDecision::Pass("no host (blob:/data:)".into()));
    };
    if maps.hosts.lookup(host).is_some() {
        return Ok(MapDecision::Pass("hosts hit (left to proxy layer)".into()));
    }
    let method = params
        .pointer("/request/method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let origin = header_ci(params, "Origin");
    let acah = header_ci(params, "Access-Control-Request-Headers");
    let rule_id = |id: &str| Some(id.to_string()).filter(|s| !s.is_empty());

    if let Some((rule, rest)) = first_local_map(&maps.local, &parsed) {
        if method == "OPTIONS" {
            // 预检不读文件：命中即 204 + CORS（与 mock 上游同款放行头）
            fulfill(conn, sid, request_id, 204, preflight_headers(origin, acah), b"").await?;
            return Ok(MapDecision::Handled(Decision {
                outcome: "local-map",
                rule: rule_id(&rule.id),
                detail: "204 preflight".into(),
            }));
        }
        let decision = serve_local(conn, sid, request_id, rule, &rest, &method, host, origin).await?;
        return Ok(MapDecision::Handled(decision));
    }
    if let Some(rule) = first_remote_map(&maps.remote, &parsed) {
        if method == "OPTIONS" {
            fulfill(conn, sid, request_id, 204, preflight_headers(origin, acah), b"").await?;
            return Ok(MapDecision::Handled(Decision {
                outcome: "remote-map",
                rule: rule_id(&rule.id),
                detail: "204 preflight".into(),
            }));
        }
        let rest = rule_matches(&rule.protocol, &rule.host, &rule.path, rule.case_sensitive, &parsed)
            .unwrap_or_default();
        let Some(target) = rewrite_remote(rule, &rest, &parsed) else {
            return Ok(MapDecision::Pass("remote target unparsable".into()));
        };
        cdp_send(
            conn,
            "Fetch.continueRequest",
            json!({ "requestId": request_id, "url": target }),
            Some(sid),
        )
        .await?;
        return Ok(MapDecision::Handled(Decision {
            outcome: "remote-map",
            rule: rule_id(&rule.id),
            detail: format!("→ {}", crate::domain::redact::redact_url(&target)),
        }));
    }
    Ok(MapDecision::Pass("no map matched".into()))
}

/// 读取 requestPaused 请求头（大小写不敏感）：CDP headers 键的大小写不作
/// 保证，不能依赖 JSON pointer 精确键名（否则小写 origin 退化成 `*`）。
fn header_ci<'a>(params: &'a Value, name: &str) -> Option<&'a str> {
    params
        .pointer("/request/headers")?
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.as_str())
}

/// 预检放行头（对齐 mock 上游）：回显 Origin、放行常用方法、回显请求头清单
fn preflight_headers(origin: Option<&str>, acah: Option<&str>) -> Vec<Value> {
    vec![
        json!({ "name": "Access-Control-Allow-Origin", "value": origin.unwrap_or("*") }),
        json!({ "name": "Access-Control-Allow-Methods", "value": "GET, POST, PUT, DELETE, PATCH, HEAD, OPTIONS" }),
        json!({ "name": "Access-Control-Allow-Headers", "value": acah.unwrap_or("*") }),
        json!({ "name": "Access-Control-Max-Age", "value": "600" }),
    ]
}

/// 披露头 + CORS（本机文件可能被跨源页面引用；请求 Origin 回显，无则 `*`）
fn base_headers(origin: Option<&str>) -> Vec<Value> {
    vec![
        json!({ "name": LOCAL_MAP_HEADER, "value": "1" }),
        json!({ "name": "Access-Control-Allow-Origin", "value": origin.unwrap_or("*") }),
    ]
}

fn text_headers(mut hs: Vec<Value>) -> Vec<Value> {
    hs.push(json!({ "name": "Content-Type", "value": "text/plain; charset=utf-8" }));
    hs
}

/// localMap 命中：路径解析（`resolve_local_path` 含 `..`/编码穿越/符号链接防线）
/// → 读文件 → fulfill。HTTP 形态与代理层 `serve_local_file` 同构：
/// - `GET` → 200 + 扩展名 Content-Type + 披露头 + `Cache-Control: no-store`
/// - `HEAD` → 只发头（不读文件）
/// - 其它方法 → 405；`Miss` / `Rejected` → 404 固定文案（Rejected 另记 warn，不含绝对路径）
/// - 文件超过 `LOCAL_MAP_MAX_BYTES` → 413（整文件进内存必须有界）
///
/// fulfill 发送失败上抛（调用方裸 continue 兜底）：本地分支任何一步的 CDP 失败都不能
/// 让请求挂着。
async fn serve_local(
    conn: &SharedPageConn,
    sid: &str,
    request_id: &str,
    rule: &LocalMapRule,
    rest: &str,
    method: &str,
    host: &str,
    origin: Option<&str>,
) -> Result<Decision, AppError> {
    let rule_id = || Some(rule.id.clone()).filter(|s| !s.is_empty());
    if !matches!(method, "GET" | "HEAD") {
        let mut hs = text_headers(base_headers(origin));
        hs.push(json!({ "name": "Allow", "value": "GET, HEAD" }));
        fulfill(conn, sid, request_id, 405, hs, LOCAL_MAP_METHOD_NOT_ALLOWED_BODY.as_bytes()).await?;
        return Ok(Decision { outcome: "local-map", rule: rule_id(), detail: format!("405 {method}") });
    }
    match resolve_local_path(rule, rest) {
        LocalResolution::Hit(path) => {
            let meta = match tokio::fs::metadata(&path).await {
                Ok(m) => m,
                Err(_) => return not_found(conn, sid, request_id, origin, rule_id(), "vanished").await,
            };
            if meta.len() > LOCAL_MAP_MAX_BYTES {
                tracing::warn!(
                    "[page] localMap 文件超过 {} MiB 上限，拒绝响应（{} 字节）",
                    LOCAL_MAP_MAX_BYTES / 1024 / 1024,
                    meta.len()
                );
                fulfill(
                    conn,
                    sid,
                    request_id,
                    413,
                    text_headers(base_headers(origin)),
                    b"413 Payload Too Large (chrome-host local map)",
                )
                .await?;
                return Ok(Decision { outcome: "local-map", rule: rule_id(), detail: format!("413 too-large ({} bytes)", meta.len()) });
            }
            let body = if method == "HEAD" {
                Vec::new()
            } else {
                match tokio::fs::read(&path).await {
                    Ok(b) => b,
                    Err(_) => return not_found(conn, sid, request_id, origin, rule_id(), "read-failed").await,
                }
            };
            let mut hs = base_headers(origin);
            hs.push(json!({ "name": "Content-Type", "value": mime_for_ext(&path) }));
            hs.push(json!({ "name": "Cache-Control", "value": "no-store" }));
            fulfill(conn, sid, request_id, 200, hs, &body).await?;
            Ok(Decision { outcome: "local-map", rule: rule_id(), detail: format!("200 {}", rel_path(rule, &path)) })
        }
        LocalResolution::Miss => not_found(conn, sid, request_id, origin, rule_id(), "miss").await,
        LocalResolution::Rejected(reason) => {
            tracing::warn!("[page] localMap 请求路径被拒绝（{reason}），host={host}");
            not_found(conn, sid, request_id, origin, rule_id(), &format!("rejected: {reason}")).await
        }
    }
}

/// journal 里的相对路径（不落绝对路径）：path 与 root 都用 canonicalize 后的形态
/// 才能 strip（macOS 的 /var → /private/var）
fn rel_path(rule: &LocalMapRule, path: &Path) -> String {
    Path::new(&rule.local_dir)
        .canonicalize()
        .ok()
        .and_then(|root| path.strip_prefix(root).ok())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

async fn not_found(
    conn: &SharedPageConn,
    sid: &str,
    request_id: &str,
    origin: Option<&str>,
    rule_id: Option<String>,
    tag: &str,
) -> Result<Decision, AppError> {
    fulfill(conn, sid, request_id, 404, text_headers(base_headers(origin)), LOCAL_MAP_NOT_FOUND_BODY.as_bytes()).await?;
    Ok(Decision { outcome: "local-map", rule: rule_id, detail: format!("404 {tag}") })
}

/// `Fetch.fulfillRequest`：body 以 base64 交付（CDP 字段语义），头值剔除 CR/LF
/// 防响应拆分（与 mock 上游同款兜底）。
async fn fulfill(
    conn: &SharedPageConn,
    sid: &str,
    request_id: &str,
    status: u16,
    headers: Vec<Value>,
    body: &[u8],
) -> Result<Value, AppError> {
    fn clean(s: &str) -> String {
        s.chars().filter(|c| *c != '\r' && *c != '\n').collect()
    }
    let headers: Vec<Value> = headers
        .into_iter()
        .map(|h| json!({
            "name": clean(h["name"].as_str().unwrap_or_default()),
            "value": clean(h["value"].as_str().unwrap_or_default()),
        }))
        .collect();
    cdp_send(
        conn,
        "Fetch.fulfillRequest",
        json!({
            "requestId": request_id,
            "responseCode": status,
            "responseHeaders": headers,
            "body": base64_std(body),
        }),
        Some(sid),
    )
    .await
}

/// 标准 base64（无第三方依赖：字母表 + padding；与 fetch_rules 的解码器对称）
fn base64_std(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_map(path: &str, dir: &str) -> LocalMapRule {
        crate::domain::proxy_rules::parse_local_maps(&[json!({"protocol": "https", "host": "example.com", "path": path, "localDir": dir})])
            .unwrap()
            .remove(0)
    }

    fn remote_map(path: &str, target_host: &str) -> RemoteMapRule {
        crate::domain::proxy_rules::parse_remote_maps(&[json!({"protocol": "https", "host": "api.example.com", "path": path, "targetHost": target_host, "targetPath": "/*"})])
            .unwrap()
            .remove(0)
    }

    /// base64 编码器：与标准实现逐字节一致（含 1/2 字节尾部 padding）
    #[test]
    fn base64_std_matches_standard() {
        assert_eq!(base64_std(b""), "");
        assert_eq!(base64_std(b"f"), "Zg==");
        assert_eq!(base64_std(b"fo"), "Zm8=");
        assert_eq!(base64_std(b"foo"), "Zm9v");
        assert_eq!(base64_std(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_std(&[0, 255, 16]), "AP8Q");
    }

    /// MapState::new 重排序（最长前缀优先）+ patterns 由规则表生成
    #[test]
    fn map_state_sorts_and_compiles_patterns() {
        let state = MapState::new(
            vec![local_map("/*", "/d"), local_map("/app/*", "/d")],
            vec![remote_map("/*", "b.com"), remote_map("/v1/*", "c.com")],
            HostRules::default(),
        );
        assert_eq!(state.local[0].path, "/app/*", "最长前缀排前");
        assert_eq!(state.remote[0].path, "/v1/*");
        assert_eq!(
            state.patterns,
            vec!["https://example.com/app/*", "https://example.com/*", "https://api.example.com/v1/*", "https://api.example.com/*"]
        );
        assert!(!state.is_empty());
        assert!(MapState::new(vec![], vec![], HostRules::default()).is_empty());
    }
}
