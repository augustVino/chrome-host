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
    /// 实例主题色开关（"on" 默认 / "off"）
    #[serde(rename = "instanceThemeColor")]
    pub instance_theme_color: Option<String>,
    /// 远程 hosts 启动策略：`strict`（默认，失败即失败）/ `fallback-cache`
    /// （失败时用实例 DB 的 host_rules 快照启动，Activity 记 `hosts-fallback-used`）
    #[serde(rename = "hostsStartupPolicy")]
    pub hosts_startup_policy: Option<String>,
}

/// PUT /api/v1/settings（部分更新：只更新传入字段）
pub async fn put(
    State(state): State<ApiState>,
    Json(body): Json<UpdateSettingsBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    // 上游代理：先切后存。切换可能被拒（回环上游指向运行中实例端口 → 400），此时不能让
    // 设置先落库——库里记着一个没生效的上游，重启后还会按它拉 hosts；存失败则切回旧值，
    // 保证「库里的 = 运行中的」始终成立。保存即切出口（运行中实例的新连接 + 之后的主机拉取）
    let upstream_changed = body.upstream_proxy.is_some();
    // 旧值快照必须在切换之前取：update() 会把新值写进库，失败后再读 get() 拿到的是新值，
    // 「回滚」就变成了再 apply 一遍新值
    let prev_upstream = if upstream_changed {
        state.settings_service.get().map(|s| s.upstream_proxy)?
    } else {
        String::new()
    };
    if let Some(raw) = &body.upstream_proxy {
        state.instance_service.apply_upstream_proxy(raw)?;
    }
    let view = match state.settings_service.update(
        body.developer_mode,
        body.env_label_position,
        body.env_label_color,
        body.default_start_url,
        body.remote_access_enabled,
        body.remote_access_ssh_target,
        body.chrome_path,
        body.upstream_proxy,
        body.instance_theme_color,
        body.hosts_startup_policy,
    ) {
        Ok(v) => v,
        Err(e) => {
            if upstream_changed {
                if let Err(re) = state.instance_service.apply_upstream_proxy(&prev_upstream) {
                    tracing::warn!("[settings] 保存失败后回滚上游代理出错（忽略）: {re}");
                }
            }
            return Err(e);
        }
    };
    // 编排点：全项目唯一 settings 写路径，PUT 成功即收敛隧道。
    // 薄壳编排两个服务，不引入 SettingsService → TunnelService 依赖
    state
        .tunnel
        .apply(view.remote_access_enabled, &view.remote_access_ssh_target);
    Ok(Json(json!(view)))
}
