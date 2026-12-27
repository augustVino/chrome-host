//! CDP 客户端：HTTP 端点（version/list/activate/探活轮询）+ WS 短连接
//! （new/close target，复用 ws.rs 的 [`CdpConnection`]）。
//!
//! 变更类目标操作不走 HTTP 的原因：CfT pinned 131 忽略 /json/new 的 url
//! 参数（返回的 target 停在 about:blank），/json/close 亦不生效——WS 的
//! Target.createTarget/closeTarget 行为确定（真机验证）。

use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::json;

use super::ws::CdpConnection;
use crate::error::AppError;

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    // no_proxy：CDP 目标是本机回环地址，不能被终端代理环境变量劫持
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1500))
        .build()
        .expect("构建 CDP HTTP 客户端失败")
});

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionInfo {
    pub browser: String,
    /// /json/version 的 webSocketDebuggerUrl，透传给 Agent
    pub web_socket_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawVersion {
    #[serde(rename = "Browser")]
    browser: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: Option<String>,
}

/// 探测版本；不可达时返回错误（1.5s 超时）
pub async fn version(port: u16) -> Result<VersionInfo, AppError> {
    let resp = CLIENT
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await?
        .error_for_status()?;
    let raw: RawVersion = resp.json().await?;
    Ok(VersionInfo {
        browser: raw.browser.unwrap_or_default(),
        web_socket_url: raw.web_socket_debugger_url,
    })
}

/// Target / Tab
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub title: String,
    pub url: String,
    /// 该 target 的调试 WS 地址（仅内部使用：不进对外 API 响应形状）
    #[serde(skip_serializing)]
    pub web_socket_debugger_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTarget {
    id: String,
    #[serde(rename = "type")]
    target_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: Option<String>,
}

/// GET /json/list
pub async fn list_targets(port: u16) -> Result<Vec<Target>, AppError> {
    let resp = CLIENT
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await?
        .error_for_status()
        .map_err(|e| {
            AppError::business(
                500,
                "CDP_CONNECTION_FAILED",
                format!("CDP 目标列表获取失败: {e}"),
            )
        })?;
    let raw: Vec<RawTarget> = resp.json().await?;
    Ok(raw
        .into_iter()
        .map(|t| Target {
            id: t.id,
            target_type: t.target_type,
            title: t.title,
            url: t.url,
            web_socket_debugger_url: t.web_socket_debugger_url,
        })
        .collect())
}

/// Target.createTarget 响应
#[derive(Debug, Deserialize)]
struct CreateTargetResult {
    #[serde(rename = "targetId")]
    target_id: String,
}

/// Target.getTargetInfo 响应。字段名与 RawTarget（/json/list）不同
/// （targetId 而非 id），故独立定义
#[derive(Debug, Deserialize)]
struct GetTargetInfoResult {
    #[serde(rename = "targetInfo")]
    target_info: TargetInfo,
}

#[derive(Debug, Deserialize)]
struct TargetInfo {
    #[serde(rename = "targetId")]
    target_id: String,
    #[serde(rename = "type")]
    target_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
}

/// Target.closeTarget 响应
#[derive(Debug, Deserialize)]
struct CloseTargetResult {
    #[serde(default)]
    success: bool,
}

/// PUT /json/activate/{targetId}：把对应标签页/窗口带到前台
pub async fn activate_target(port: u16, target_id: &str) -> Result<bool, AppError> {
    let resp = CLIENT
        .put(format!("http://127.0.0.1:{port}/json/activate/{target_id}"))
        .send()
        .await?;
    Ok(resp.status().is_success())
}

/// WS Target.createTarget：新建标签页（browser 级短连接，命令毕即弃）。
/// createTarget 携带 url 完成导航；getTargetInfo 补全 type/title/url——
/// 刚建的 target title 为空、url 即请求 url，与旧 HTTP 版返回语义兼容
pub async fn new_target(port: u16, url: &str) -> Result<Target, AppError> {
    let conn = CdpConnection::connect(port).await?;
    let created: CreateTargetResult = conn
        .send("Target.createTarget", json!({ "url": url }), None)
        .await?;
    let info: GetTargetInfoResult = conn
        .send(
            "Target.getTargetInfo",
            json!({ "targetId": created.target_id }),
            None,
        )
        .await?;
    Ok(Target {
        id: info.target_info.target_id,
        target_type: info.target_info.target_type,
        title: info.target_info.title,
        url: info.target_info.url,
        web_socket_debugger_url: None,
    })
}

/// 单个 target 的 Page.reload 超时（连接 + 发送命令共用预算）
const PAGE_RELOAD_TIMEOUT: Duration = Duration::from_secs(2);

/// 可 reload 的 target 判定（纯函数）：仅 http(s) page target；about:blank、
/// 扩展页、service worker、iframe 等跳过（reload 它们没有意义或不属于页面）
fn is_reloadable_page_target(target: &Target) -> bool {
    target.target_type == "page"
        && (target.url.starts_with("http://") || target.url.starts_with("https://"))
}

/// 对当前已存在的 http(s) page target 逐个发 `Page.reload`，返回成功数。
///
/// 用途：恢复会话启动的老 profile，标签在扩展装入前已加载页面，新装入的
/// content script 不会自动注入既有文档——reload 一次让扩展生效。
/// 并发发起、每 target 2s 短超时；单 target 连接/命令失败只告警不阻断其它；
/// CDP 目标列表获取失败（连接失败）整体 Err，由调用方按 best-effort 降级。
pub async fn reload_page_targets(port: u16) -> Result<usize, AppError> {
    let targets = list_targets(port).await?;
    let ws_urls: Vec<String> = targets
        .into_iter()
        .filter(is_reloadable_page_target)
        .filter_map(|t| t.web_socket_debugger_url)
        .collect();
    let results = futures_util::future::join_all(ws_urls.iter().map(|ws_url| async move {
        let attempt = async {
            let conn = CdpConnection::connect_ws(ws_url, PAGE_RELOAD_TIMEOUT).await?;
            conn.send::<serde_json::Value>("Page.reload", json!({}), None)
                .await
                .map(|_| ())
        };
        match tokio::time::timeout(PAGE_RELOAD_TIMEOUT, attempt).await {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                tracing::warn!("[extensions] 恢复标签 Page.reload 失败（忽略）: {e}");
                false
            }
            Err(_) => {
                tracing::warn!(
                    "[extensions] 恢复标签 Page.reload 超时（{}ms，忽略）",
                    PAGE_RELOAD_TIMEOUT.as_millis()
                );
                false
            }
        }
    }))
    .await;
    Ok(results.into_iter().filter(|ok| *ok).count())
}

/// WS Target.closeTarget：关闭标签页，成功返回 true。目标可能已被用户关闭：
/// Chrome 对不存在的 targetId 回协议错误，归一为 false 不报错（旧 HTTP 版
/// 对非 2xx 同样返回 false 的宽容语义）
pub async fn close_target(port: u16, target_id: &str) -> Result<bool, AppError> {
    let conn = CdpConnection::connect(port).await?;
    match conn
        .send::<CloseTargetResult>("Target.closeTarget", json!({ "targetId": target_id }), None)
        .await
    {
        Ok(r) => Ok(r.success),
        Err(_) => Ok(false),
    }
}

/// Browser.close：请求浏览器优雅退出（跳过 beforeunload、关掉全部窗口、把
/// cookie/本地状态落盘）。比直接 TERM/KILL 更能保住未刷盘的 cookie。
///
/// 语义边界：本函数只负责「送出关闭请求」，不保证进程已退出；Chrome 收到命令后
/// 通常直接断连、未必回响应帧（此时 `send` 报断连错误，对调用方等同「已尽力尝试」）。
/// 连接失败/发送失败/超时统一返回 Err，由调用方忽略并降级 TERM/KILL。
pub async fn close_browser(port: u16, timeout: Duration) -> Result<(), AppError> {
    let attempt = async {
        let conn = CdpConnection::connect(port).await?;
        conn.send::<serde_json::Value>("Browser.close", json!({}), None)
            .await
            .map(|_| ())
    };
    match tokio::time::timeout(timeout, attempt).await {
        Ok(result) => result,
        Err(_) => Err(AppError::business(
            500,
            "CDP_CLOSE_TIMEOUT",
            format!("Browser.close 超时（{}ms）", timeout.as_millis()),
        )),
    }
}

/// 轮询直到 CDP 就绪或超时
pub async fn wait_until_ready(port: u16, timeout: Duration) -> Result<VersionInfo, AppError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(v) = version(port).await {
            return Ok(v);
        }
        if Instant::now() >= deadline {
            return Err(AppError::business(
                500,
                "CDP_NOT_READY",
                format!("CDP 端口 {port} 在超时时间内未就绪"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::extract::Path;
    use axum::routing::get;
    use axum::Router;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};

    /// 收到的 WS 命令帧（含 id/method/params），供序列断言
    type CommandLog = Arc<Mutex<Vec<Value>>>;

    /// mock CDP server 的 WS 侧：Target.createTarget/getTargetInfo/closeTarget
    /// 最小语义。getTargetInfo 回本连接上一次 createTarget 的 url——与真实
    /// Chrome「创建即导航」一致；closeTarget 对未知 id 回协议错误（真实
    /// Chrome 对已关 target 的行为）
    async fn cdp_socket(mut socket: WebSocket, log: CommandLog) {
        let mut created_url = "about:blank".to_string();
        while let Some(Ok(msg)) = socket.recv().await {
            let Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                continue;
            };
            log.lock().unwrap().push(v.clone());
            let reply = match v["method"].as_str() {
                Some("Target.createTarget") => {
                    created_url = v["params"]["url"].as_str().unwrap_or_default().to_string();
                    json!({ "id": id, "result": { "targetId": "T1" } })
                }
                Some("Target.getTargetInfo") => json!({ "id": id, "result": {
                    "targetInfo": {
                        "targetId": "T1", "type": "page", "title": "", "url": created_url,
                    }
                }}),
                Some("Target.closeTarget") => {
                    if v["params"]["targetId"] == "T1" {
                        json!({ "id": id, "result": { "success": true } })
                    } else {
                        json!({ "id": id, "error": {
                            "code": -32000, "message": "No target with given id found",
                        }})
                    }
                }
                Some("Browser.close") => json!({ "id": id, "result": {} }),
                _ => continue,
            };
            let _ = socket.send(Message::Text(reply.to_string().into())).await;
        }
    }

    /// reload 测试用 mock：/json/list 返回混合 type/url 的 target 列表，
    /// /ws/{name} 记录命令并按 name 决定行为（normal 回成功、close 立即断开、hang 不回）
    type ReloadLog = Arc<Mutex<Vec<(String, Value)>>>;

    async fn spawn_reload_mock(targets: Vec<Value>) -> (u16, ReloadLog) {
        let log: ReloadLog = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let list: Vec<Value> = targets
            .into_iter()
            .map(|mut t| {
                let name = t["name"].as_str().unwrap().to_string();
                t.as_object_mut().unwrap().remove("name");
                t["webSocketDebuggerUrl"] = json!(format!("ws://127.0.0.1:{port}/ws/{name}"));
                t
            })
            .collect();
        let log_ws = Arc::clone(&log);
        let list_body = list.clone();
        let app = Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    axum::Json(json!({
                        "Browser": "Chrome/131",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws/browser"),
                    }))
                }),
            )
            .route(
                "/json/list",
                get(move || {
                    let body = list_body.clone();
                    async move { axum::Json(body) }
                }),
            )
            .route(
                "/ws/{name}",
                get(move |Path(name): Path<String>, ws: WebSocketUpgrade| async move {
                    let log = Arc::clone(&log_ws);
                    ws.on_upgrade(move |s| reload_socket(s, name, log))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, log)
    }

    async fn reload_socket(mut socket: WebSocket, name: String, log: ReloadLog) {
        if name == "close" {
            // 连接建立后立即关闭：模拟 target 已消失/调试端口拒绝
            drop(socket);
            return;
        }
        while let Some(Ok(msg)) = socket.recv().await {
            let Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(&text).unwrap();
            if name == "hang" {
                // 不回响应：触发单 target 超时降级路径
                log.lock().unwrap().push((name.clone(), v));
                continue;
            }
            let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                continue;
            };
            log.lock().unwrap().push((name.clone(), v.clone()));
            let reply = json!({ "id": id, "result": {} });
            let _ = socket.send(Message::Text(reply.to_string().into())).await;
        }
    }

    fn reload_target(name: &str, target_type: &str, url: &str) -> Value {
        json!({ "id": name, "type": target_type, "title": "", "url": url, "name": name })
    }

    /// 恢复会话标签补扩展：只对 http(s) page target 发 Page.reload（about:blank、
    /// service worker、扩展页跳过），命令走 target 自身 WS 且不带 session
    #[tokio::test]
    async fn reload_page_targets_only_targets_http_pages() {
        let (port, log) = spawn_reload_mock(vec![
            reload_target("page1", "page", "https://example.com/a?token=abc"),
            reload_target("page2", "page", "http://plain.example.com/"),
            reload_target("about", "page", "about:blank"),
            reload_target("sw", "service_worker", "https://example.com/sw.js"),
            reload_target("ext", "page", "chrome-extension://abc/page.html"),
        ])
        .await;
        let n = reload_page_targets(port).await.unwrap();
        assert_eq!(n, 2, "只有两个 http(s) page target 被 reload");
        let cmds = log.lock().unwrap().clone();
        let mut names: Vec<&str> = cmds.iter().map(|(name, _)| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["page1", "page2"], "about:blank/SW/扩展页都不得收到 reload");
        for (_, c) in &cmds {
            assert_eq!(c["method"], "Page.reload");
            assert!(c.get("sessionId").is_none(), "target 级连接不带 session");
        }
    }

    /// 单 target 失败/超时降级：失败与挂起的 target 被忽略，其余仍成功，整体不 Err
    #[tokio::test]
    async fn reload_page_targets_ignores_failing_and_hanging_targets() {
        let (port, log) = spawn_reload_mock(vec![
            reload_target("good", "page", "https://example.com/"),
            reload_target("close", "page", "https://closed.example.com/"),
            reload_target("hang", "page", "https://hang.example.com/"),
        ])
        .await;
        let started = Instant::now();
        let n = reload_page_targets(port).await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(n, 1, "仅 good 成功，close/hang 失败被忽略而非整体 Err");
        assert!(
            elapsed < Duration::from_secs(3),
            "挂起 target 在单 target 2s 预算内降级，实际 {:?}",
            elapsed
        );
        let cmds = log.lock().unwrap().clone();
        assert!(cmds.iter().any(|(name, c)| name == "good" && c["method"] == "Page.reload"));
        assert!(cmds.iter().any(|(name, c)| name == "hang" && c["method"] == "Page.reload"));
    }

    /// CDP 不可达（/json/list 拉取失败）→ 整体 Err，由调用方按 best-effort 降级
    #[tokio::test]
    async fn reload_page_targets_returns_err_when_cdp_unreachable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert!(reload_page_targets(port).await.is_err());
    }

    /// 同端口起 HTTP /json/version（指向同端口 /ws）+ WS /ws：CdpConnection::connect
    /// 的完整生产路径（HTTP 探 url → WS 连接）全链路可测
    async fn spawn_mock_cdp() -> (u16, CommandLog) {
        let log: CommandLog = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log_ws = Arc::clone(&log);
        let app = Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    axum::Json(json!({
                        "Browser": "Chrome/131",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws"),
                    }))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |s| cdp_socket(s, log_ws))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, log)
    }

    /// 修复主断言：新建标签页必须经 WS createTarget 携带 url 导航（HTTP
    /// /json/new 被 CfT 131 忽略 url 的替代路径），返回值映射自 getTargetInfo
    #[tokio::test]
    async fn new_target_navigates_via_ws_create_target() {
        let (port, log) = spawn_mock_cdp().await;
        let t = new_target(port, "https://example.com/").await.unwrap();

        assert_eq!(t.id, "T1");
        assert_eq!(t.target_type, "page");
        assert_eq!(t.url, "https://example.com/");
        assert_eq!(
            t.title, "",
            "刚建的 target title 为空，与旧 HTTP 版语义一致"
        );

        let cmds = log.lock().unwrap().clone();
        assert_eq!(cmds.len(), 2, "恰好两条命令：createTarget + getTargetInfo");
        assert_eq!(cmds[0]["method"], "Target.createTarget");
        assert_eq!(cmds[0]["params"]["url"], "https://example.com/");
        assert!(
            cmds[0].get("sessionId").is_none(),
            "browser 级命令不带 session"
        );
        assert_eq!(cmds[1]["method"], "Target.getTargetInfo");
        assert_eq!(cmds[1]["params"]["targetId"], "T1");
    }

    /// 关闭标签页走 WS closeTarget 并透传 success
    #[tokio::test]
    async fn close_target_sends_ws_close_target() {
        let (port, log) = spawn_mock_cdp().await;
        assert!(close_target(port, "T1").await.unwrap());

        let cmds = log.lock().unwrap().clone();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0]["method"], "Target.closeTarget");
        assert_eq!(cmds[0]["params"]["targetId"], "T1");
    }

    /// 目标已被用户关闭（Chrome 回协议错误）时归一为 false，不向上报错——
    /// navigate 流程不能因旧 tab 先一步被关而整体失败
    #[tokio::test]
    async fn close_target_tolerates_already_closed_target() {
        let (port, _log) = spawn_mock_cdp().await;
        assert!(!close_target(port, "gone").await.unwrap());
    }

    /// Browser.close 走 WS 且不带 session（browser 级命令）：优雅关闭的落点
    #[tokio::test]
    async fn close_browser_sends_ws_browser_close() {
        let (port, log) = spawn_mock_cdp().await;
        close_browser(port, Duration::from_secs(2)).await.unwrap();

        let cmds = log.lock().unwrap().clone();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0]["method"], "Browser.close");
        assert!(cmds[0].get("sessionId").is_none(), "browser 级命令不带 session");
    }

    /// 端口不可达时必须在传入 timeout 内返回 Err（不是一直挂到内部 1.5s/10s 超时），
    /// 否则 stop 会为已经不存在的 CDP 白白拖慢
    #[tokio::test]
    async fn close_browser_returns_err_within_timeout_on_unreachable_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let started = Instant::now();
        close_browser(port, Duration::from_millis(200))
            .await
            .expect_err("不可达端口必须报错");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "必须在短超时内返回，实际 {:?}",
            started.elapsed()
        );
    }
}
