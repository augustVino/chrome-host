use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::json;

use super::json::AppJson;
use super::query::AppQuery;
use crate::application::instance_service::HostsRuntimeUpdate;
use crate::domain::environment::{CreateEnvironmentInput, Environment, UpdateEnvironmentInput};
use crate::domain::hosts::HostRules;
use crate::error::AppError;

use super::server::ApiState;

/// `POST /environments/{id}/hosts/refresh` 的响应体（REST handler 与 MCP `refresh_hosts`
/// 共用，避免两处手拼 JSON 漂移）：
/// - `rules`：本次解析出的 hosts 规则条数
/// - `updatedInstances`：规则表被替换的存活实例 id（未运行的不在内，下次 start 现拉）
/// - `skippedInstances`：存活但没有代理的实例（启动时环境没有 hosts）——新规则对它们不生效
pub(crate) fn refresh_hosts_response(
    env: &Environment,
    rules: &HostRules,
    rt: &HostsRuntimeUpdate,
) -> serde_json::Value {
    json!({
        "environmentId": env.id,
        "rules": rules.len(),
        "updatedInstances": rt.updated,
        "skippedInstances": rt.skipped,
    })
}

/// POST /api/v1/environments
pub async fn create(
    State(state): State<ApiState>,
    AppJson(input): AppJson<CreateEnvironmentInput>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let env = state.env_service.create(input).await?;
    Ok((StatusCode::CREATED, Json(json!(env))))
}

/// GET /api/v1/environments（含对账后的运行时摘要）
pub async fn list(State(state): State<ApiState>) -> Result<Json<serde_json::Value>, AppError> {
    let envs = state.env_service.list_summary().await?;
    Ok(Json(json!(envs)))
}

/// GET /api/v1/environments/{id}
pub async fn get(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    Ok(Json(json!(state.env_service.get(&id)?)))
}

/// PATCH /api/v1/environments/{id}。hosts 三字段变化时热更新运行中实例的代理规则表
///（清空 hosts → 空表 → 全未命中直连，同样即时生效；编排点在此：EnvironmentService 不持有
/// InstanceService，与 settings::put 调 tunnel.apply 同款）。
/// 响应直接返回 env（简洁优先）：热更新了几个实例不另加字段（hosts/refresh 端点有）；
/// 「启动时无 hosts、没有代理」的运行中实例对新规则不生效——这种情况记 Activity
/// warn 级 `hosts-update-skipped`（三条路径都能从 activity 看到）。
pub async fn patch(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(input): AppJson<UpdateEnvironmentInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (env, rules) = state.env_service.update(&id, input).await?;
    if let Some(rules) = rules {
        state.instance_service.update_hosts_runtime(&id, &rules).await;
    }
    Ok(Json(json!(env)))
}

/// POST /api/v1/environments/{id}/hosts/refresh：重拉 remote hosts 并热更新运行中实例。
/// `updatedInstances` 为本次规则表被替换的存活实例 id（未运行的不在内，下次 start 现拉）；
/// `skippedInstances` 为存活但没有代理的实例（启动时环境没有 hosts）——新规则对它们不生效，需重启。
pub async fn refresh_hosts(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (env, rules) = state.env_service.refresh_hosts(&id).await?;
    let rt = state.instance_service.update_hosts_runtime(&id, &rules).await;
    Ok(Json(refresh_hosts_response(&env, &rules, &rt)))
}

/// GET /api/v1/environments/{id}/status
pub async fn status(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let instances = state.instance_service.list_by_env(&id).await?;
    let (mut total, mut running, mut starting, mut stopped, mut error) =
        (0i64, 0i64, 0i64, 0i64, 0i64);
    for ins in instances {
        total += 1;
        match ins.status {
            crate::domain::instance::InstanceStatus::Running => running += 1,
            crate::domain::instance::InstanceStatus::Starting => starting += 1,
            crate::domain::instance::InstanceStatus::Stopped => stopped += 1,
            crate::domain::instance::InstanceStatus::Error
            | crate::domain::instance::InstanceStatus::Crashed => error += 1,
            _ => {}
        }
    }
    Ok(Json(json!({
        "environmentId": id,
        "instances": { "total": total, "running": running, "starting": starting, "stopped": stopped, "error": error }
    })))
}

/// DELETE /api/v1/environments/{id}
pub async fn delete(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.env_service.delete(&id).await?;
    Ok(Json(json!({ "ok": true })))
}

/// GET /api/v1/environments/{id}/activity?limit=50
pub async fn activity(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(params): AppQuery<std::collections::HashMap<String, i64>>,
) -> Result<Json<serde_json::Value>, AppError> {
    let limit = params.get("limit").copied().unwrap_or(50);
    let events = state.activity.list_by_env(&id, limit)?;
    Ok(Json(json!(events)))
}
