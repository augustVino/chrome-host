//! 内核端点：系统 Google Chrome 定位状态（0.8.0 起移除下载/取消）。
//! 路由沿用 /kernel/*：错误码 KERNEL_NOT_READY 与 CLI exit 映射不变，
//! 仅语义从"CfT 已安装"换为"系统 Chrome 可定位"。

use axum::extract::State;
use axum::Json;
use serde_json::json;

use super::server::ApiState;

/// GET /api/v1/kernel/status
pub async fn status(State(state): State<ApiState>) -> Json<serde_json::Value> {
    Json(json!(state.chrome.status()))
}
