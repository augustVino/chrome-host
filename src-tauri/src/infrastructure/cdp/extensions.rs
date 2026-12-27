//! CDP Extensions 域：未打包扩展的运行时加载（`Extensions.loadUnpacked`）与卸载
//! （`Extensions.uninstall`）。
//!
//! 为什么不再用 `--load-extension`：命令行加载发生在 Chrome 进程启动前，
//! 启动页（start_url）也随之经命令行打开，content script 类扩展对首屏
//! 不生效（页面先于扩展就位）。改为 CDP 就绪后逐个 loadUnpacked，再经
//! `Target.createTarget` 打开启动页——扩展先于页面存在。
//! 前置：Chrome 必须带 `--enable-unsafe-extension-debugging` 启动，否则
//! loadUnpacked 回 "Missing extension debugee" 类错误。
//!
//! 卸载用于「上一轮已装、本轮生效列表不再包含」的扩展：按上一轮记录的
//! Chrome 扩展 id 精确 `Extensions.uninstall`，避免旧扩展残留接管代理/注入页面。
//!
//! 协议边界：
//! - browser 级短连接，**全部路径/扩展共用一条连接**（每项一次命令，命令毕
//!   即弃）；连接失败整体失败（CDP_CONNECTION_FAILED），单条失败不中断
//! - 用 [`CdpConnection::send_raw`] 而非 `send`：`send` 把 Chrome error 帧
//!   折叠成 CDP_COMMAND_FAILED 且只留拼接文本，而「扩展已加载」必须靠
//!   Chrome 原始 error.message 判定（见 [`classify_load_response`]），
//!   「方法不支持」也必须靠原始 error.code (-32601) 判定
//! - 已加载判定走 message 含 "already"（Chrome 原文形如
//!   "Extension is already loaded"）——视为成功但拿不到 id（Chrome 不回传）

use std::path::PathBuf;

use serde_json::Value;

use super::ws::CdpConnection;
use crate::error::AppError;

/// 加载目标：注册表 id（调用方用于记录 `installed_chrome_ids` 映射）+ 加载目录
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadTarget {
    pub registry_id: String,
    pub path: PathBuf,
}

/// 单个目标加载结果。三者互斥：`extension_id` 有值 = 本次加载成功；
/// 两者皆 None = 已加载（幂等成功，Chrome 不回传 id）；`error` 有值 = 失败（调用方告警）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadResult {
    pub registry_id: String,
    pub path: PathBuf,
    pub extension_id: Option<String>,
    pub error: Option<String>,
}

/// 单个 chrome 扩展 id 的卸载结果：`error` 为空 = 成功（含扩展本就不存在——
/// Chrome 不跨进程持久化 unpacked 扩展，重启后对旧 id 卸载必然未找到，视为成功移除）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallResult {
    pub chrome_id: String,
    pub error: Option<String>,
}

/// 卸载整体结果：Chrome 不支持该方法时返回 [`UninstallOutcome::Unsupported`]，
/// 调用方仅告警不阻断启动（不同 Chrome 版本对 browser 级 Extensions.uninstall 支持不一）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UninstallOutcome {
    /// 方法可用：每个 id 一条结果（单条失败不影响其它条）
    Completed(Vec<UninstallResult>),
    /// 方法不支持（-32601 / method not found 等），已停止后续调用
    Unsupported(String),
}

/// 对 `targets` 逐个发 `Extensions.loadUnpacked { path }`。
/// 连接失败（CDP 不可达 / 无 webSocketDebuggerUrl）→ `CDP_CONNECTION_FAILED`
/// 整体失败；Chrome 对个别路径回 error 不中断其余路径，落在该路径的 `error`。
/// 命令级失败（超时/断连，`CDP_COMMAND_FAILED`）同样整体失败——连接已不可信，
/// 后续路径的结果没有意义。
pub async fn load_unpacked(
    port: u16,
    targets: &[LoadTarget],
) -> Result<Vec<LoadResult>, AppError> {
    // connect 内部的 HTTP 探活失败是 reqwest 错误（默认落 INTERNAL_ERROR），
    // 按约定归一为 CDP_CONNECTION_FAILED（与 get_cdp 的映射同款）
    let conn = CdpConnection::connect(port).await.map_err(|e| {
        AppError::business(
            500,
            "CDP_CONNECTION_FAILED",
            format!("扩展加载前连接 CDP 端口 {port} 失败: {e}"),
        )
    })?;
    let mut results = Vec::with_capacity(targets.len());
    for target in targets {
        let raw = conn
            .send_raw(
                "Extensions.loadUnpacked",
                serde_json::json!({ "path": target.path.to_string_lossy() }),
                None,
            )
            .await?;
        results.push(classify_load_response(target, &raw));
    }
    Ok(results)
}

/// 对 `chrome_ids` 逐个发 `Extensions.uninstall { id }`（browser 级）。
/// 连接失败 → `CDP_CONNECTION_FAILED`；单个 id 被拒不影响后续；
/// 第一条返回「方法不支持」即整体标记 Unsupported 并停止（后续必然同样不支持）。
pub async fn uninstall(port: u16, chrome_ids: &[String]) -> Result<UninstallOutcome, AppError> {
    let conn = CdpConnection::connect(port).await.map_err(|e| {
        AppError::business(
            500,
            "CDP_CONNECTION_FAILED",
            format!("扩展卸载前连接 CDP 端口 {port} 失败: {e}"),
        )
    })?;
    let mut results = Vec::with_capacity(chrome_ids.len());
    for chrome_id in chrome_ids {
        let raw = conn
            .send_raw(
                "Extensions.uninstall",
                serde_json::json!({ "id": chrome_id }),
                None,
            )
            .await?;
        match classify_uninstall_response(&raw) {
            // 扩展已不存在（如跨进程重启后旧 id 本就不在新 Chrome 中）：无需卸载，
            // 按成功移除处理，不产生 failed/warn Activity
            UninstallFrame::Ok | UninstallFrame::Absent => results.push(UninstallResult {
                chrome_id: chrome_id.clone(),
                error: None,
            }),
            UninstallFrame::Unsupported(reason) => {
                return Ok(UninstallOutcome::Unsupported(reason));
            }
            UninstallFrame::Failed(error) => results.push(UninstallResult {
                chrome_id: chrome_id.clone(),
                error: Some(error),
            }),
        }
    }
    Ok(UninstallOutcome::Completed(results))
}

/// 原始响应帧 → [`LoadResult`]（纯函数，单测直接覆盖）。
/// - `result.id` 存在 → 成功；
/// - `error` 且 message 含 "already"（大小写不敏感）→ 已加载，视为成功；
/// - 其余 `error` → 失败，`error` = `"<code> <message>"`（与 ws.rs 对 error 帧
///   的文本拼接同款，日志可对照）；
/// - 帧既无 result.id 也无 error → 按 "id" 缺失归为失败（显式暴露，不猜成功）
pub fn classify_load_response(target: &LoadTarget, raw: &str) -> LoadResult {
    let frame: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let make = |extension_id: Option<String>, error: Option<String>| LoadResult {
        registry_id: target.registry_id.clone(),
        path: target.path.clone(),
        extension_id,
        error,
    };
    if let Some(id) = frame
        .get("result")
        .and_then(|r| r.get("id"))
        .and_then(|v| v.as_str())
    {
        return make(Some(id.to_string()), None);
    }
    if let Some(err) = frame.get("error") {
        let message = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
        if message.to_ascii_lowercase().contains("already") {
            return make(None, None);
        }
        let code = err.get("code").map(|c| c.to_string()).unwrap_or_default();
        return make(None, Some(format!("{code} {message}")));
    }
    make(None, Some("loadUnpacked 响应缺少 result.id 与 error".to_string()))
}

enum UninstallFrame {
    Ok,
    /// 扩展本就不存在/未安装（无需卸载，视为成功移除）
    Absent,
    Unsupported(String),
    Failed(String),
}

/// 原始响应帧 → 卸载单条判定（纯函数）。无 error 且有 result → 成功；
/// 错误码 -32601 或 message 表达「方法不支持」→ Unsupported；
/// 错误表达「扩展不存在/未安装」→ Absent（Chrome 不跨进程持久化 unpacked 扩展，
/// 重启后对新进程卸载上一轮 chrome id 会返 `-32000 ... could not find extension`，
/// 此时扩展功能上已不存在，不得记成卸载失败）；其余 error → Failed。
fn classify_uninstall_response(raw: &str) -> UninstallFrame {
    let Ok(frame) = serde_json::from_str::<Value>(raw) else {
        return UninstallFrame::Failed("uninstall 响应不是合法 JSON".to_string());
    };
    if let Some(err) = frame.get("error") {
        let code = err.get("code").and_then(|c| c.as_i64());
        let message = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
        let lower = message.to_ascii_lowercase();
        // 先判「方法不支持」：'-32601 method not found' 也含 not found，不能误归 Absent
        let unsupported = code == Some(-32601)
            || lower.contains("method not found")
            || lower.contains("wasn't found")
            || lower.contains("not supported")
            || lower.contains("unsupported");
        let text = format!(
            "{} {}",
            code.map(|c| c.to_string()).unwrap_or_default(),
            message
        )
        .trim()
        .to_string();
        if unsupported {
            return UninstallFrame::Unsupported(text);
        }
        let absent = lower.contains("could not find extension")
            || lower.contains("not found")
            || lower.contains("not installed")
            || lower.contains("no such extension");
        return if absent {
            UninstallFrame::Absent
        } else {
            UninstallFrame::Failed(text)
        };
    }
    if frame.get("result").is_some() {
        return UninstallFrame::Ok;
    }
    UninstallFrame::Failed("uninstall 响应缺少 result 与 error".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::routing::get;
    use axum::Router;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    fn target(name: &str) -> LoadTarget {
        LoadTarget {
            registry_id: format!("ext_{name}"),
            path: PathBuf::from("/x").join(name),
        }
    }

    fn targets(names: &[&str]) -> Vec<LoadTarget> {
        names.iter().map(|n| target(n)).collect()
    }

    /// 分类纯函数三分支 + 缺 id 兜底
    #[test]
    fn classify_load_response_three_outcomes() {
        let p = target("ext-a");
        let ok = classify_load_response(
            &p,
            r#"{"id":0,"result":{"id":"abcdefghijklmnopabcdefghijklmnop"}}"#,
        );
        assert_eq!(ok.extension_id.as_deref(), Some("abcdefghijklmnopabcdefghijklmnop"));
        assert_eq!(ok.registry_id, "ext_ext-a");
        assert_eq!(ok.error, None);

        let already = classify_load_response(
            &p,
            r#"{"id":0,"error":{"code":-32000,"message":"Extension is already loaded."}}"#,
        );
        assert_eq!((already.extension_id, already.error), (None, None), "已加载 = 幂等成功");

        let failed = classify_load_response(
            &p,
            r#"{"id":0,"error":{"code":-32000,"message":"Failed to fetch manifest."}}"#,
        );
        assert_eq!(failed.extension_id, None);
        assert_eq!(failed.error.as_deref(), Some("-32000 Failed to fetch manifest."));

        let malformed = classify_load_response(&p, r#"{"id":0,"result":{}}"#);
        assert!(malformed.error.is_some(), "缺 result.id 不得猜成功");
        assert!(classify_load_response(&p, "not json").error.is_some());
    }

    /// 卸载分类纯函数：成功 / 单条失败 / 方法不支持（-32601）；畸形帧不猜成功
    #[test]
    fn classify_uninstall_response_outcomes() {
        assert!(matches!(
            classify_uninstall_response(r#"{"id":1,"result":{}}"#),
            UninstallFrame::Ok
        ));
        match classify_uninstall_response(
            r#"{"id":1,"error":{"code":-32000,"message":"Failed to uninstall extension"}}"#,
        ) {
            UninstallFrame::Failed(msg) => assert!(msg.contains("Failed to uninstall")),
            _ => panic!("单条失败应为 Failed"),
        }
        match classify_uninstall_response(
            r#"{"id":1,"error":{"code":-32601,"message":"'Extensions.uninstall' wasn't found"}}"#,
        ) {
            UninstallFrame::Unsupported(msg) => assert!(msg.contains("-32601")),
            _ => panic!("-32601 应判方法不支持（不得因 message 含 not found 误归 Absent）"),
        }
        // 扩展已不存在/未安装 → Absent（视为成功移除，不告警）；大小写不敏感、多措辞
        for msg in [
            "Uninstall failed. Reason: could not find extension.",
            "Extension NOT FOUND",
            "Extension is not installed",
            "No such extension",
        ] {
            let frame = serde_json::json!({
                "id": 1,
                "error": { "code": -32000, "message": msg }
            })
            .to_string();
            assert!(
                matches!(classify_uninstall_response(&frame), UninstallFrame::Absent),
                "{msg} 应判 Absent"
            );
        }
        assert!(matches!(
            classify_uninstall_response("not json"),
            UninstallFrame::Failed(_)
        ));
    }

    /// mock CDP：同端口 HTTP /json/version + WS /ws（与 client.rs 测试同构，
    /// 覆盖 CdpConnection::connect 的完整生产路径）。loadUnpacked 按路径尾名
    /// 分流：ok → 回 id；dup → 回 already 错误；bad → 回其它错误。
    /// Extensions.uninstall 按 id 分流：unsupported → -32601；bad → -32000；
    /// 其余 → 成功。并记录全部命令帧供序列断言
    type CommandLog = Arc<Mutex<Vec<Value>>>;

    async fn ext_socket(mut socket: WebSocket, log: CommandLog) {
        while let Some(Ok(msg)) = socket.recv().await {
            let Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                continue;
            };
            log.lock().unwrap().push(v.clone());
            let reply = match v["method"].as_str() {
                Some("Extensions.loadUnpacked") => {
                    let path = v["params"]["path"].as_str().unwrap_or_default().to_string();
                    match path.rsplit('/').next().unwrap_or_default() {
                        "ok" => json!({ "id": id, "result": { "id": "extok" } }),
                        "dup" => json!({ "id": id, "error": {
                            "code": -32000, "message": "Extension is already loaded.",
                        }}),
                        "bad" => json!({ "id": id, "error": {
                            "code": -32000, "message": "Failed to fetch manifest.",
                        }}),
                        _ => continue,
                    }
                }
                Some("Extensions.uninstall") => {
                    let ext_id = v["params"]["id"].as_str().unwrap_or_default();
                    match ext_id {
                        "unsupported" => json!({ "id": id, "error": {
                            "code": -32601, "message": "'Extensions.uninstall' wasn't found",
                        }}),
                        "bad" => json!({ "id": id, "error": {
                            "code": -32000, "message": "Failed to uninstall extension",
                        }}),
                        "absent" => json!({ "id": id, "error": {
                            "code": -32000, "message": "Uninstall failed. Reason: could not find extension.",
                        }}),
                        _ => json!({ "id": id, "result": {} }),
                    }
                }
                _ => continue,
            };
            let _ = socket.send(Message::Text(reply.to_string().into())).await;
        }
    }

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
                        "Browser": "Chrome/142",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws"),
                    }))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |s| ext_socket(s, log_ws))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, log)
    }

    /// 单路径失败不中断后续路径；成功/已加载/失败三类逐项落位；
    /// 全部路径共用一条连接（只建一次 TCP/WS，mock 只会收到一个连接）
    #[tokio::test]
    async fn load_unpacked_continues_past_failures_on_one_connection() {
        let (port, log) = spawn_mock_cdp().await;
        let results = load_unpacked(port, &targets(&["ok", "bad", "dup"])).await.unwrap();

        assert_eq!(results.len(), 3, "每个路径一条结果，失败不截断");
        assert_eq!(results[0].path, PathBuf::from("/x/ok"));
        assert_eq!(results[0].registry_id, "ext_ok");
        assert_eq!(results[0].extension_id.as_deref(), Some("extok"));
        assert_eq!(results[0].error, None);

        assert_eq!(results[1].path, PathBuf::from("/x/bad"));
        assert_eq!(results[1].extension_id, None);
        assert!(results[1].error.as_deref().unwrap().contains("Failed to fetch manifest"));

        assert_eq!(results[2].path, PathBuf::from("/x/dup"));
        assert!(results[2].extension_id.is_none() && results[2].error.is_none(), "已加载视为成功");

        let cmds = log.lock().unwrap().clone();
        assert_eq!(cmds.len(), 3);
        assert!(cmds.iter().all(|c| c["method"] == "Extensions.loadUnpacked"));
        assert_eq!(cmds[0]["params"]["path"], "/x/ok");
        assert!(cmds.iter().all(|c| c.get("sessionId").is_none()), "browser 级不带 session");
    }

    /// CDP 不可达 → CDP_CONNECTION_FAILED（已有码，与 get_cdp 同源）
    #[tokio::test]
    async fn load_unpacked_connection_failure_maps_to_cdp_connection_failed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = load_unpacked(dead_port, &targets(&["ok"])).await.unwrap_err();
        assert_eq!(err.code(), "CDP_CONNECTION_FAILED");
    }

    /// 卸载：成功与单条失败并存，后续条继续发（顺序保持）；browser 级不带 session
    #[tokio::test]
    async fn uninstall_continues_past_single_failure() {
        let (port, log) = spawn_mock_cdp().await;
        let ids = vec![
            "id1".to_string(),
            "bad".to_string(),
            "absent".to_string(),
            "id2".to_string(),
        ];
        let outcome = uninstall(port, &ids).await.unwrap();
        let UninstallOutcome::Completed(results) = outcome else {
            panic!("应支持 Extensions.uninstall");
        };
        assert_eq!(results.len(), 4);
        assert_eq!(results[0].error, None);
        assert!(results[1].error.as_deref().unwrap().contains("Failed to uninstall"));
        assert_eq!(results[2].error, None, "扩展不存在视为成功移除（不记 failed）");
        assert_eq!(results[3].error, None, "单条失败不影响后续条");

        let cmds = log.lock().unwrap().clone();
        let cmds: Vec<&Value> = cmds
            .iter()
            .filter(|c| c["method"] == "Extensions.uninstall")
            .collect();
        assert_eq!(cmds.len(), 4, "每条都发");
        assert_eq!(cmds[0]["params"]["id"], "id1");
        assert_eq!(cmds[3]["params"]["id"], "id2");
        assert!(cmds.iter().all(|c| c.get("sessionId").is_none()), "browser 级不带 session");
    }

    /// 方法不支持（-32601）→ 明确 Unsupported 标记并停止后续调用
    #[tokio::test]
    async fn uninstall_reports_unsupported_method() {
        let (port, log) = spawn_mock_cdp().await;
        let ids = vec!["unsupported".to_string(), "id2".to_string()];
        let outcome = uninstall(port, &ids).await.unwrap();
        match outcome {
            UninstallOutcome::Unsupported(reason) => assert!(reason.contains("-32601"), "{reason}"),
            other => panic!("应返回 Unsupported: {other:?}"),
        }
        let cmds = log.lock().unwrap().clone();
        assert_eq!(cmds.len(), 1, "不支持时不再发后续命令");
    }

    #[tokio::test]
    async fn uninstall_connection_failure_maps_to_cdp_connection_failed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = uninstall(dead_port, &["x".to_string()]).await.unwrap_err();
        assert_eq!(err.code(), "CDP_CONNECTION_FAILED");
    }
}
