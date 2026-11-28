use axum::extract::State;
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::error::AppError;

use super::server::ApiState;

/// GET /api/v1/settings
pub async fn get(State(state): State<ApiState>) -> Result<Json<serde_json::Value>, AppError> {
    let view = state.settings_service.get()?;
    Ok(Json(json!(view)))
}

#[derive(Deserialize)]
pub struct UpdateSettingsBody {
    #[serde(rename = "developerMode")]
    pub developer_mode: Option<bool>,
    #[serde(rename = "envLabelPosition")]
    pub env_label_position: Option<String>,
    #[serde(rename = "envLabelColor")]
    pub env_label_color: Option<String>,
    #[serde(rename = "defaultStartUrl")]
    pub default_start_url: Option<String>,
    #[serde(rename = "remoteAccessEnabled")]
    pub remote_access_enabled: Option<bool>,
    #[serde(rename = "remoteAccessSshTarget")]
    pub remote_access_ssh_target: Option<String>,
    /// 系统 Google Chrome 可执行文件路径（空 = 自动探测）
    #[serde(rename = "chromePath")]
    pub chrome_path: Option<String>,
    /// 上游代理（空 = 直连；`http://host[:port]` / `socks5://host[:port]`）
    #[serde(rename = "upstreamProxy")]
    pub upstream_proxy: Option<String>,
}

/// PUT /api/v1/settings（部分更新：只更新传入字段）
pub async fn put(
    State(state): State<ApiState>,
    Json(body): Json<UpdateSettingsBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state.settings_service.update(
        body.developer_mode,
        body.env_label_position,
        body.env_label_color,
        body.default_start_url,
        body.remote_access_enabled,
        body.remote_access_ssh_target,
        body.chrome_path,
        body.upstream_proxy,
    )?;
    // 编排点：全项目唯一 settings 写路径，PUT 成功即收敛隧道。
    // 薄壳编排两个服务，不引入 SettingsService → TunnelService 依赖
    state
        .tunnel
        .apply(view.remote_access_enabled, &view.remote_access_ssh_target);
    // 上游代理：保存即切出口（运行中实例的新连接 + 之后的主机拉取），无需重启
    state
        .instance_service
        .apply_upstream_proxy(&view.upstream_proxy)?;
    Ok(Json(json!(view)))
}
