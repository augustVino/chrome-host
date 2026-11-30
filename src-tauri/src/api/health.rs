//! 健康检查端点：CLI status/doctor 共用数据源。
//! snapshot() 含阻塞 IO（PRAGMA integrity_check / fs 探针 / 内核 --version fork），
//! 经 spawn_blocking 移出 tokio worker，不占用其它请求的执行线程

use axum::extract::State;
use axum::Json;
use serde_json::json;

use super::server::ApiState;

/// GET /api/v1/health
pub async fn get(State(state): State<ApiState>) -> Json<serde_json::Value> {
    let health = state.health.clone();
    // JoinError 只可能是阻塞任务 panic/取消：保持响应形状（version/counts 齐全 +
    // ok=false + 单条失败项），不让 CLI 的解码因形状变化而报 Protocol 错误
    //（CLI HealthReport 的 version/counts 无 serde default，缺字段即反序列化
    // 失败，review I N-03）
    let report = match tokio::task::spawn_blocking(move || health.snapshot()).await {
        Ok(r) => json!(r),
        Err(e) => json!({
            "version": env!("CARGO_PKG_VERSION"),
            "ok": false,
            "checks": [{
                "name": "health",
                "ok": false,
                "detail": format!("健康检查任务异常终止: {e}"),
                "suggestion": "请重试；持续出现请重启应用",
            }],
            // 计数未知：显式置零而非省略（形状与 HealthReport 一致，CLI 可解码）
            "counts": {
                "environments": 0,
                "instances": 0,
                "running": 0,
                "extensions": 0,
            },
        }),
    };
    Json(report)
}
