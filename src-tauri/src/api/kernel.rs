//! 内核端点：系统 Google Chrome 定位状态（0.8.0 起移除下载/取消）。
//! 路由沿用 /kernel/*：错误码 KERNEL_NOT_READY 与 CLI exit 映射不变，
//! 仅语义从"CfT 已安装"换为"系统 Chrome 可定位"。

use axum::extract::State;
use axum::Json;
use serde_json::json;

use super::server::ApiState;

/// GET /api/v1/kernel/status
/// status() 含外部探测（非 Windows 执行 `--version`；Windows 读 exe 文件版本资源）与 fs stat，
/// 经 spawn_blocking 移出 tokio worker；locator 内部 10s TTL 缓存，轮询场景不会反复探测
pub async fn status(State(state): State<ApiState>) -> Json<serde_json::Value> {
    let chrome = state.chrome.clone();
    let status = tokio::task::spawn_blocking(move || chrome.status()).await;
    match status {
        Ok(s) => Json(json!(s)),
        // JoinError（panic/取消）如实汇报为未找到，保持响应形状
        Err(_) => Json(json!({ "found": false, "path": null, "version": null, "source": null })),
    }
}
