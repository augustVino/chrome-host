//! CDP Extensions 域：未打包扩展的运行时加载（`Extensions.loadUnpacked`）。
//!
//! 为什么不再用 `--load-extension`：命令行加载发生在 Chrome 进程启动前，
//! 启动页（start_url）也随之经命令行打开，content script 类扩展对首屏
//! 不生效（页面先于扩展就位）。改为 CDP 就绪后逐个 loadUnpacked，再经
//! `Target.createTarget` 打开启动页——扩展先于页面存在。
//! 前置：Chrome 必须带 `--enable-unsafe-extension-debugging` 启动，否则
//! loadUnpacked 回 "Missing extension debugee" 类错误。
//!
//! 协议边界：
//! - browser 级短连接，**全部路径共用一条连接**（每路径一次命令，命令毕
//!   即弃）；连接失败整体失败（CDP_CONNECTION_FAILED），单路径失败不中断
//! - 用 [`CdpConnection::send_raw`] 而非 `send`：`send` 把 Chrome error 帧
//!   折叠成 CDP_COMMAND_FAILED 且只留拼接文本，而「扩展已加载」必须靠
//!   Chrome 原始 error.message 判定（见 [`classify_load_response`]）
//! - 已加载判定走 message 含 "already"（Chrome 原文形如
//!   "Extension is already loaded"）——视为成功但拿不到 id（Chrome 不回传）

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::ws::CdpConnection;
use crate::error::AppError;

/// 单路径加载结果。三者互斥：`extension_id` 有值 = 本次加载成功；
/// 两者皆 None = 已加载（幂等成功）；`error` 有值 = 失败（调用方告警）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadResult {
    pub path: PathBuf,
    pub extension_id: Option<String>,
    pub error: Option<String>,
}

/// 对 `paths` 逐个发 `Extensions.loadUnpacked { path }`。
/// 连接失败（CDP 不可达 / 无 webSocketDebuggerUrl）→ `CDP_CONNECTION_FAILED`
/// 整体失败；Chrome 对个别路径回 error 不中断其余路径，落在该路径的 `error`。
/// 命令级失败（超时/断连，`CDP_COMMAND_FAILED`）同样整体失败——连接已不可信，
/// 后续路径的结果没有意义。
pub async fn load_unpacked(port: u16, paths: &[PathBuf]) -> Result<Vec<LoadResult>, AppError> {
    // connect 内部的 HTTP 探活失败是 reqwest 错误（默认落 INTERNAL_ERROR），
    // 按约定归一为 CDP_CONNECTION_FAILED（与 get_cdp 的映射同款）
    let conn = CdpConnection::connect(port).await.map_err(|e| {
        AppError::business(
            500,
            "CDP_CONNECTION_FAILED",
            format!("扩展加载前连接 CDP 端口 {port} 失败: {e}"),
        )
    })?;
    let mut results = Vec::with_capacity(paths.len());
    for path in paths {
        let raw = conn
            .send_raw(
                "Extensions.loadUnpacked",
                serde_json::json!({ "path": path.to_string_lossy() }),
                None,
            )
            .await?;
        results.push(classify_load_response(path, &raw));
    }
    Ok(results)
}

/// 原始响应帧 → [`LoadResult`]（纯函数，单测直接覆盖）。
/// - `result.id` 存在 → 成功；
/// - `error` 且 message 含 "already"（大小写不敏感）→ 已加载，视为成功；
/// - 其余 `error` → 失败，`error` = `"<code> <message>"`（与 ws.rs 对 error 帧
///   的文本拼接同款，日志可对照）；
/// - 帧既无 result.id 也无 error → 按 "id" 缺失归为失败（显式暴露，不猜成功）
pub fn classify_load_response(path: &Path, raw: &str) -> LoadResult {
    let frame: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let make = |extension_id: Option<String>, error: Option<String>| LoadResult {
        path: path.to_path_buf(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::routing::get;
    use axum::Router;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// 分类纯函数三分支 + 缺 id 兜底
    #[test]
    fn classify_load_response_three_outcomes() {
        let p = Path::new("/tmp/ext-a");
        let ok = classify_load_response(
            p,
            r#"{"id":0,"result":{"id":"abcdefghijklmnopabcdefghijklmnop"}}"#,
        );
        assert_eq!(ok.extension_id.as_deref(), Some("abcdefghijklmnopabcdefghijklmnop"));
        assert_eq!(ok.error, None);

        let already = classify_load_response(
            p,
            r#"{"id":0,"error":{"code":-32000,"message":"Extension is already loaded."}}"#,
        );
        assert_eq!((already.extension_id, already.error), (None, None), "已加载 = 幂等成功");

        let failed = classify_load_response(
            p,
            r#"{"id":0,"error":{"code":-32000,"message":"Failed to fetch manifest."}}"#,
        );
        assert_eq!(failed.extension_id, None);
        assert_eq!(failed.error.as_deref(), Some("-32000 Failed to fetch manifest."));

        let malformed = classify_load_response(p, r#"{"id":0,"result":{}}"#);
        assert!(malformed.error.is_some(), "缺 result.id 不得猜成功");
        assert!(classify_load_response(p, "not json").error.is_some());
    }

    /// mock CDP：同端口 HTTP /json/version + WS /ws（与 client.rs 测试同构，
    /// 覆盖 CdpConnection::connect 的完整生产路径）。loadUnpacked 按路径尾名
    /// 分流：ok → 回 id；dup → 回 already 错误；bad → 回其它错误；并记录
    /// 收到的全部命令帧供序列断言
    type CommandLog = Arc<Mutex<Vec<Value>>>;

    async fn ext_socket(mut socket: WebSocket, log: CommandLog) {
        while let Some(Ok(msg)) = socket.recv().await {
            let Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                continue;
            };
            log.lock().unwrap().push(v.clone());
            let path = v["params"]["path"].as_str().unwrap_or_default().to_string();
            let reply = match path.rsplit('/').next().unwrap_or_default() {
                "ok" => json!({ "id": id, "result": { "id": "extok" } }),
                "dup" => json!({ "id": id, "error": {
                    "code": -32000, "message": "Extension is already loaded.",
                }}),
                "bad" => json!({ "id": id, "error": {
                    "code": -32000, "message": "Failed to fetch manifest.",
                }}),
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

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(|n| PathBuf::from("/x").join(n)).collect()
    }

    /// 单路径失败不中断后续路径；成功/已加载/失败三类逐项落位；
    /// 全部路径共用一条连接（只建一次 TCP/WS，mock 只会收到一个连接）
    #[tokio::test]
    async fn load_unpacked_continues_past_failures_on_one_connection() {
        let (port, log) = spawn_mock_cdp().await;
        let results = load_unpacked(port, &paths(&["ok", "bad", "dup"])).await.unwrap();

        assert_eq!(results.len(), 3, "每个路径一条结果，失败不截断");
        assert_eq!(results[0].path, PathBuf::from("/x/ok"));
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
        let err = load_unpacked(dead_port, &paths(&["ok"])).await.unwrap_err();
        assert_eq!(err.code(), "CDP_CONNECTION_FAILED");
    }
}
