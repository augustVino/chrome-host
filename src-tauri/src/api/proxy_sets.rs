//! 代理套组的 REST 视图：4 条路由的薄壳 handler + body 解析纯函数。
//!
//! 分层纪律：业务（校验 / 规范化 / 引用保护）全在 `ProxySetService`；保存后的热推送
//! 由本层编排——`ProxySetService` 不持有 `InstanceService`（服务层不互持，与 hosts
//! 热更新「handler 编排」同一惯例），handler 拿服务返回的 bound_instance_ids 逐个推送。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

use crate::application::proxy_set_service::SaveProxySetInput;
use crate::error::AppError;

use super::server::ApiState;

/// PUT /api/v1/proxy-sets body 解析（纯函数，单测覆盖）：必须是 JSON 对象且含非空字符串
/// `name`；`id` 可选（缺 = 新建，有 = 整组替换）；`localMaps` / `remoteMaps` 必须是数组
/// 或 null/缺省；`upstream` 任意 JSON（形态校验在 domain）。手写 bytes 解析避免 axum
/// Json 提取器的非统一错误体（与 optional_json_body 同纪律）
pub fn parse_save_body(body: &[u8]) -> Result<SaveProxySetInput, AppError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| AppError::invalid_request(format!("请求 body 不是合法 JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| AppError::invalid_request("请求 body 必须是 JSON 对象"))?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::invalid_request("缺少 name 字段（字符串，代理套组名）"))?
        .to_string();
    let id = match obj.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(AppError::invalid_request("id 必须是字符串或 null")),
    };
    let arr = |key: &str| -> Result<Option<Vec<Value>>, AppError> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(items)) => Ok(Some(items.clone())),
            Some(_) => Err(AppError::invalid_request(format!("{key} 必须是数组或 null"))),
        }
    };
    Ok(SaveProxySetInput {
        id,
        name,
        local_maps: arr("localMaps")?,
        remote_maps: arr("remoteMaps")?,
        upstream: obj.get("upstream").cloned().filter(|v| !v.is_null()),
    })
}

/// 保存后的热推送编排：对绑定该套组的全部存活实例推 maps + 实例级上游（代理层）与
/// HTTPS maps（页面层）。返回 `{ set, appliedTo, httpsOnly, needsRestart }`——`appliedTo`
/// 是**全部生效**的实例 id（代理在跑；未运行的不在内）；`httpsOnly` 是运行中但未经代理、
/// HTTPS 已生效而明文 HTTP 待 restart 的实例 id；`needsRestart` 是本次不生效、restart
/// 后才生效的实例 id；三者互斥
async fn save_and_push(state: &ApiState, input: SaveProxySetInput) -> Result<Value, AppError> {
    let result = state.proxy_set_service.save(&input)?;
    let push = state
        .instance_service
        .push_proxy_policy_to_bound(&result.set.id)
        .await?;
    Ok(json!({
        "set": result.set,
        "appliedTo": push.applied_to,
        "httpsOnly": push.https_only,
        "needsRestart": push.needs_restart,
    }))
}

/// GET /api/v1/proxy-sets：全部套组（数组直接返回，与 /instances、/extensions 同风格）
pub async fn list(State(state): State<ApiState>) -> Result<Json<Value>, AppError> {
    Ok(Json(json!(state.proxy_set_service.list()?)))
}

/// PUT /api/v1/proxy-sets：新建（id 缺）或整组替换（id 有）。
/// 落库前规范化 + 校验；同名 → 409 PROXY_SET_NAME_CONFLICT；带 id 但不存在 →
/// 404 PROXY_SET_NOT_FOUND；规则非法 → 400 INVALID_REQUEST 列字段；upstream 非法 →
/// 400 UPSTREAM_PROXY_INVALID。响应 `{ set, appliedTo, httpsOnly, needsRestart }`（见 save_and_push）
pub async fn save(
    State(state): State<ApiState>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let input = parse_save_body(&body)?;
    let created = input.id.is_none();
    let value = save_and_push(&state, input).await?;
    let status = if created { StatusCode::CREATED } else { StatusCode::OK };
    Ok((status, Json(value)))
}

/// DELETE /api/v1/proxy-sets/{id}：被实例绑定 → 409 PROXY_SET_IN_USE（message 列实例 id）
pub async fn delete(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let result = state.proxy_set_service.delete(&id)?;
    Ok(Json(json!(result)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// body 解析矩阵：缺 name / name 非字符串 / 非对象 → 400；maps 非数组 → 400；
    /// id 数字 → 400；合法形态字段逐个透传
    #[test]
    fn parse_save_body_matrix() {
        let ok = parse_save_body(r#"{"name":"离线包","localMaps":[{"match":"http://example.com/app/*","targetDir":"/d"}],"remoteMaps":[],"upstream":{"scheme":"http","host":"127.0.0.1","port":8899}}"#.as_bytes()).unwrap();
        assert_eq!(ok.name, "离线包");
        assert!(ok.id.is_none());
        assert_eq!(ok.local_maps.as_ref().map(Vec::len), Some(1));
        assert_eq!(ok.remote_maps.as_ref().map(Vec::len), Some(0));
        assert!(ok.upstream.is_some());

        let with_id = parse_save_body(br#"{"id":"ps_1","name":"x"}"#).unwrap();
        assert_eq!(with_id.id.as_deref(), Some("ps_1"));
        assert!(with_id.local_maps.is_none() && with_id.upstream.is_none(), "缺省字段 = None");

        let null_up = parse_save_body(br#"{"name":"x","upstream":null}"#).unwrap();
        assert!(null_up.upstream.is_none(), "null upstream 等同缺省");

        for (name, body) in [
            ("非对象", &br#"[1,2]"#[..]),
            ("缺 name", &br#"{}"#[..]),
            ("name 非字符串", &br#"{"name":1}"#[..]),
            ("id 数字", &br#"{"name":"x","id":5}"#[..]),
            ("localMaps 非数组", &br#"{"name":"x","localMaps":{}}"#[..]),
            ("remoteMaps 字符串", &br#"{"name":"x","remoteMaps":"[]"}"#[..]),
            ("坏 JSON", &br#"{"name":"#[..]),
        ] {
            let err = parse_save_body(body).unwrap_err();
            assert_eq!(err.status(), 400, "{name}");
            assert_eq!(err.code(), "INVALID_REQUEST", "{name}");
        }
    }
}
