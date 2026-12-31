use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use super::json::AppJson;
use super::query::AppQuery;
use serde_json::json;

use crate::application::extension_service::{config_too_large_error, CONFIG_MAX_BYTES};
use crate::error::AppError;

use super::server::ApiState;

/// GET /api/v1/extensions
pub async fn list(State(state): State<ApiState>) -> Result<Json<serde_json::Value>, AppError> {
    let list = state.extension_service.list()?;
    Ok(Json(json!(list)))
}

/// GET /api/v1/extensions/:id
pub async fn get(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let ext = state.extension_service.get(&id)?;
    Ok(Json(json!(ext)))
}

#[derive(Deserialize)]
pub struct RegisterBody {
    pub path: String,
}

/// POST /api/v1/extensions：注册用户扩展（服务端读 manifest 提取元数据）。
/// 安全边界：注册是用户主动行为；实例加载只引用注册表，无按路径加载。
pub async fn register(
    State(state): State<ApiState>,
    AppJson(body): AppJson<RegisterBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    if body.path.trim().is_empty() {
        return Err(AppError::invalid_request("path 不能为空"));
    }
    let ext = state.extension_service.register(body.path.trim())?;
    Ok(Json(json!(ext)))
}

#[derive(Deserialize)]
pub struct PatchBody {
    pub enabled: bool,
}

/// PATCH /api/v1/extensions/:id：设置库级默认启用/禁用（仅影响未按实例配置的实例与新建实例；System → 403）
pub async fn patch(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<PatchBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let ext = state.extension_service.set_enabled(&id, body.enabled)?;
    Ok(Json(json!(ext)))
}

/// DELETE /api/v1/extensions/:id：移除注册项，不删源文件（System → 403）
pub async fn delete(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.extension_service.delete(&id)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct ConfigQuery {
    /// 省略 = 全局默认配置（被 per-env 配置覆盖）
    #[serde(rename = "environmentId")]
    pub environment_id: Option<String>,
}

/// GET /api/v1/extensions/:id/config?environmentId=
/// 返回 `{environmentId, config}`；未配置 → config 为 null
pub async fn get_config(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<ConfigQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state.extension_service.get_config(&id, q.environment_id.as_deref())?;
    Ok(Json(view))
}

/// PUT /api/v1/extensions/:id/config?environmentId=：body 即配置 JSON 对象（整体覆盖）。
/// 仅声明 configFile 的 system 物化扩展可配置（否则 400 EXTENSION_CONFIG_INVALID）；
/// 体 ≤64KB：路由级 DefaultBodyLimit 放行到 64KB+1 字节，此处判长 → 400 统一
/// ErrorBody（CLI exit 7）；**>64KB+1 字节仍由 axum 层 413 纯文本拒绝**（非
/// ErrorBody，CLI 报 Protocol → exit 1）——路由层限制只让「恰好超限」这一个
/// 字节进 handler，该区间的差异已在 AGENT-API.md 披露，不改路由。
/// 对新启动实例生效。
pub async fn put_config(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<ConfigQuery>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    // handler 先拦（进 service 之前就给出统一 400）；service 层校验仍保留作兜底
    if body.len() > CONFIG_MAX_BYTES {
        return Err(config_too_large_error());
    }
    let body = String::from_utf8(body.to_vec()).map_err(|_| {
        AppError::business(400, "EXTENSION_CONFIG_INVALID", "配置体不是合法 UTF-8 文本")
    })?;
    state.extension_service.set_config(&id, q.environment_id.as_deref(), &body)?;
    Ok(Json(json!({ "ok": true })))
}
