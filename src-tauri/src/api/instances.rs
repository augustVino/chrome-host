use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use super::json::AppJson;
use super::query::AppQuery;
use serde_json::json;

use crate::error::AppError;

use super::server::ApiState;

#[derive(Deserialize)]
pub struct OpenTabBody {
    pub url: String,
}

/// POST .../instances 可选 body：无 body（GUI/旧客户端）与空对象均合法。
#[derive(Deserialize, Default)]
pub struct CreateInstanceBody {
    /// 可选实例名（1-64 字符、非纯空白；同环境唯一，冲突 → 409 INSTANCE_NAME_CONFLICT）
    #[serde(default)]
    pub name: Option<String>,
}

/// PATCH /api/v1/instances/{id}/extensions body 解析（纯函数，单测覆盖）：
/// 必须为 JSON 对象且含 `extensionIds` 字段——缺失 → 400 INVALID_REQUEST；
/// `null` → `Ok(None)`（重置为未配置）；字符串数组（含 `[]`）→ `Ok(Some(vec))`；
/// 非数组/非字符串元素 → 400。手写 bytes 解析避免 axum Json 提取器的
/// 非统一错误体（与 optional_json_body 同纪律）。
pub fn parse_extensions_patch_body(body: &[u8]) -> Result<Option<Vec<String>>, AppError> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| AppError::invalid_request(format!("请求 body 不是合法 JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| AppError::invalid_request("请求 body 必须是 JSON 对象"))?;
    let field = obj.get("extensionIds").ok_or_else(|| {
        AppError::invalid_request("缺少 extensionIds 字段（字符串数组或 null）")
    })?;
    match field {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                let s = item.as_str().ok_or_else(|| {
                    AppError::invalid_request(format!("extensionIds[{i}] 必须是字符串"))
                })?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        _ => Err(AppError::invalid_request(
            "extensionIds 必须是字符串数组或 null",
        )),
    }
}

/// PATCH /api/v1/instances/{id}/color body 解析（纯函数，单测覆盖）：
/// 必须为 JSON 对象且含 `color` 字段——缺失 → 400 INVALID_REQUEST；
/// `null` → `Ok(None)`（清空覆盖、继承环境身份色）；字符串原样透传（白名单校验在服务层，
/// 非法值/空串 → 400 列出 g1..g8）；非字符串/非 null → 400。
pub fn parse_color_patch_body(body: &[u8]) -> Result<Option<String>, AppError> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| AppError::invalid_request(format!("请求 body 不是合法 JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| AppError::invalid_request("请求 body 必须是 JSON 对象"))?;
    let field = obj.get("color").ok_or_else(|| {
        AppError::invalid_request(format!(
            "缺少 color 字段（{} 或 null；null = 继承环境色）",
            crate::domain::env_color::COLOR_KEYS.join(" / ")
        ))
    })?;
    match field {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => Ok(Some(s.clone())),
        _ => Err(AppError::invalid_request(format!(
            "color 必须为 {} 之一或 null",
            crate::domain::env_color::COLOR_KEYS.join(" / ")
        ))),
    }
}

/// PATCH /api/v1/instances/{id} body 解析（纯函数，单测覆盖）：必须为 JSON 对象且含
/// `proxySetId` 字段——缺失 → 400 INVALID_REQUEST（当前 PATCH 只认这一个字段，没有
/// 「全空 = 什么都不改」的合法语义）；`null` → `Ok(None)`（解绑）；字符串原样透传
/// （存在性校验在服务层，不存在 → 404 PROXY_SET_NOT_FOUND）；空串 → 400（与 null 双语义
/// 混淆，拒绝而非归一）；其它类型 → 400。未知字段忽略（与 patch_color 只读 color 同风格）
pub fn parse_proxy_set_patch_body(body: &[u8]) -> Result<Option<String>, AppError> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| AppError::invalid_request(format!("请求 body 不是合法 JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| AppError::invalid_request("请求 body 必须是 JSON 对象"))?;
    let field = obj.get("proxySetId").ok_or_else(|| {
        AppError::invalid_request("缺少 proxySetId 字段（代理套组 id 或 null；null = 解绑）")
    })?;
    match field {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) if s.trim().is_empty() => Err(AppError::invalid_request(
            "proxySetId 不能为空串（解绑请传 null）",
        )),
        serde_json::Value::String(s) => Ok(Some(s.trim().to_string())),
        _ => Err(AppError::invalid_request("proxySetId 必须是字符串或 null")),
    }
}

#[derive(Deserialize)]
pub struct NavigateBody {
    #[serde(rename = "tabId")]
    pub tab_id: String,
    pub url: String,
}

/// POST /api/v1/environments/{environmentId}/instances
/// body 可选（无 body / 空 / {"name": null} = 不命名；宽容解析见 optional_json_body）
pub async fn create(
    State(state): State<ApiState>,
    Path(environment_id): Path<String>,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let name =
        super::optional_json_body::<CreateInstanceBody>(&body)?.and_then(|b| b.name);
    let ins = state
        .instance_service
        .create(&environment_id, name.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(json!(ins))))
}

/// POST /api/v1/environments/{environmentId}/open（create 的别名，body 语义同）
pub async fn open(
    State(state): State<ApiState>,
    Path(environment_id): Path<String>,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let name =
        super::optional_json_body::<CreateInstanceBody>(&body)?.and_then(|b| b.name);
    let ins = state
        .instance_service
        .create(&environment_id, name.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(json!(ins))))
}

/// POST /api/v1/environments/{environmentId}/stop-all
pub async fn stop_all(
    State(state): State<ApiState>,
    Path(environment_id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let stopped = state
        .instance_service
        .stop_all_for_env(&environment_id)
        .await?;
    Ok(Json(
        json!({ "environmentId": environment_id, "stopped": stopped }),
    ))
}

/// GET /api/v1/environments/{environmentId}/instances
pub async fn list_by_env(
    State(state): State<ApiState>,
    Path(environment_id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let list = state.instance_service.list_by_env(&environment_id).await?;
    Ok(Json(json!(list)))
}

/// GET /api/v1/instances：全量实例列表，含 environmentName
pub async fn list_all(State(state): State<ApiState>) -> Result<Json<serde_json::Value>, AppError> {
    let list = state.instance_service.list().await?;
    Ok(Json(json!(list)))
}

/// GET /api/v1/instances/{id}
pub async fn get(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    Ok(Json(json!(state.instance_service.get(&id).await?)))
}

/// GET /api/v1/instances/{id}/status
pub async fn status(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let ins = state.instance_service.get(&id).await?;
    Ok(Json(json!({
        "id": ins.id,
        "status": ins.status,
        "pid": ins.pid,
        "cdpPort": ins.cdp_port,
        "browserVersion": ins.browser_version,
        "color": ins.color,
    })))
}

/// POST /api/v1/instances/{id}/start
pub async fn start(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    Ok(Json(json!(state.instance_service.start(&id).await?)))
}

/// POST /api/v1/instances/{id}/stop
pub async fn stop(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let ins = state.instance_service.stop(&id).await?;
    Ok(Json(json!(ins)))
}

/// POST /api/v1/instances/{id}/restart
pub async fn restart(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    Ok(Json(json!(state.instance_service.restart(&id).await?)))
}

/// POST /api/v1/instances/{id}/focus
pub async fn focus(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let ins = state.instance_service.focus(&id).await?;
    Ok(Json(json!(ins)))
}

/// GET /api/v1/instances/{id}/extensions：实例级扩展选择视图
pub async fn extensions(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    Ok(Json(json!(
        state.instance_service.instance_extensions(&id).await?
    )))
}

/// PATCH /api/v1/instances/{id}/extensions：设置/重置实例级扩展选择。
/// 列入即生效（不受库级 enabled 影响）；null 重置为跟随库默认启用。
/// body `{"extensionIds": [...] | null}`；缺失字段 → 400 INVALID_REQUEST；
/// 未知扩展 id → 400 INVALID_REQUEST；实例不存在 → 404 INSTANCE_NOT_FOUND。
/// 运行中实例不即时生效（下一次 start/restart 生效）。
pub async fn patch_extensions(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let selection = parse_extensions_patch_body(&body)?;
    Ok(Json(json!(
        state
            .instance_service
            .set_instance_extensions(&id, selection)
            .await?
    )))
}

/// PATCH /api/v1/instances/{id}/color：设置实例覆盖色。
/// body `{"color": "g5" | null}`；缺失字段/非法值/空串 → 400 INVALID_REQUEST（列出 g1..g8）；
/// null = 清空覆盖回继承环境身份色；实例不存在 → 404 INSTANCE_NOT_FOUND。
/// 返回更新后的完整 `Instance`（与 start/stop/focus 同形状）。运行中实例不即时生效，
/// 下一次 start/restart 生效。
pub async fn patch_color(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let color = parse_color_patch_body(&body)?;
    Ok(Json(json!(
        state
            .instance_service
            .set_instance_color(&id, color.as_deref())
            .await?
    )))
}

/// PATCH /api/v1/instances/{id}：部分更新实例（当前仅 `proxySetId`）。
/// body `{"proxySetId": "ps_…" | null}`；缺失/空串/非字符串 → 400 INVALID_REQUEST；
/// null = 解绑；套组不存在 → 404 PROXY_SET_NOT_FOUND；实例不存在 → 404 INSTANCE_NOT_FOUND。
/// 绑定/解绑**立即热更新**到运行中实例（代理层：明文 HTTP 的 maps + 实例级上游；页面层：
/// HTTPS 的 maps 经 CDP Fetch 下发，对已开的 page/iframe 会话整表重下发，之后新开的 tab
/// 自动生效；已在传输中的连接不重连）。响应 `{ instance, proxySetApplied }`：`instance` =
/// 更新后的完整 Instance；`proxySetApplied` 四态披露本次是否真的生效——`applied`（代理在跑，
/// 两层都已推）/ `https-only`（实例运行中但未经代理，Chrome 不带 --proxy-server：HTTPS 的
/// maps 已生效，明文 HTTP 的 maps 与套组级上游 restart 后生效；记 Activity
/// `proxy-set-https-only`）/ `needs-restart`（代理未运行且页面层无可下发或下发失败，
/// restart 后生效；记 Activity `proxy-set-needs-restart`）/ `not-running`（下次 start 生效）
pub async fn patch_proxy_set(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let set_id = parse_proxy_set_patch_body(&body)?;
    let (instance, applied) =
        state.instance_service.set_instance_proxy_set(&id, set_id.as_deref()).await?;
    Ok(Json(json!({ "instance": instance, "proxySetApplied": applied })))
}

/// GET /api/v1/instances/{id}/cdp
pub async fn cdp(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let endpoint = state.instance_service.get_cdp(&id).await?;
    Ok(Json(json!(endpoint)))
}

#[derive(Deserialize)]
pub struct ConsoleQuery {
    /// error / warning / info / debug / log（缺省全量）
    pub level: Option<String>,
    /// 缺省 100，上限 1000
    pub limit: Option<usize>,
    /// 按 tab 过滤（targetId，由 GET tabs 获得）；环中存在无归属条目时降级全量。
    /// 只匹配该 target 自身：跨域 iframe（OOPIF）是独立子 target，其 console/network
    /// 需不带 tab 全量查
    pub tab: Option<String>,
}

/// GET /api/v1/instances/{id}/console：常驻订阅的 console 环（500 条，进程内态）
pub async fn console(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<ConsoleQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state
        .diagnostics
        .console(&id, q.level.as_deref(), q.tab.as_deref(), q.limit)?;
    Ok(Json(view))
}

#[derive(Deserialize)]
pub struct NetworkQuery {
    /// "true" = 只看失败请求或 HTTP ≥400
    #[serde(rename = "failedOnly", default)]
    pub failed_only: bool,
    pub limit: Option<usize>,
    /// 按 tab 过滤（targetId，由 GET tabs 获得）；环中存在无归属条目时降级全量。
    /// 只匹配该 target 自身：跨域 iframe（OOPIF）是独立子 target，其 console/network
    /// 需不带 tab 全量查
    pub tab: Option<String>,
}

/// GET /api/v1/instances/{id}/network：常驻订阅的请求环（1000 条，完成/失败时入环）
pub async fn network(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<NetworkQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state
        .diagnostics
        .network(&id, q.failed_only, q.tab.as_deref(), q.limit)?;
    Ok(Json(view))
}

#[derive(Deserialize)]
pub struct NetworkBodyQuery {
    /// 窗口起点（UTF-16 code unit；缺省 0）
    pub offset: Option<usize>,
    /// 窗口长度（UTF-16 code unit；缺省 8192，上限 65536）
    pub limit: Option<usize>,
}

/// GET /api/v1/instances/{id}/network/{requestId}/body：分页读响应体（脱敏后）。
/// 404 NETWORK_BODY_NOT_FOUND = requestId 不在环；409 NETWORK_BODY_UNAVAILABLE =
/// 条目在但 bodyState 不可读（mime/timeout/...，message 携带归因）
pub async fn network_body(
    State(state): State<ApiState>,
    Path((id, request_id)): Path<(String, String)>,
    AppQuery(q): AppQuery<NetworkBodyQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state
        .diagnostics
        .network_body(&id, &request_id, q.offset, q.limit)?;
    Ok(Json(view))
}

#[derive(Deserialize)]
pub struct MetricsQuery {
    /// 按 tab 过滤（targetId，由 GET tabs 获得）。可选：不带时返回全部 page session
    /// 的指标（每个 tab 一项，含 targetUrl），由调用方自选，不臆造「当前页面」
    pub tab: Option<String>,
}

/// GET /api/v1/instances/{id}/metrics：绘制/导航里程碑水位（FCP/LCP/DCL/Load，整数 ms，
/// 查询时经页内 Performance API 现查）。实例未运行 → 409 DIAGNOSTICS_UNAVAILABLE
///（与 console/network 同门卫）
pub async fn metrics(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<MetricsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state.diagnostics.metrics(&id, q.tab.as_deref()).await?;
    Ok(Json(view))
}

/// GET /api/v1/instances/{id}/screenshot：当前页面 png 截图（base64，
/// 复用常驻诊断连接；实例未运行/连接未就绪/无 http 页 → 409）
pub async fn screenshot(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state.diagnostics.screenshot(&id).await?;
    Ok(Json(view))
}

/// GET /api/v1/instances/{id}/har：从请求环生成 HAR 1.2 文档
pub async fn har(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = state.diagnostics.har(&id)?;
    Ok(Json(view))
}

#[derive(Deserialize)]
pub struct ProxyStatsQuery {
    /// 日志尾部条数（缺省 200，clamp 1..1000）
    pub limit: Option<usize>,
    /// 逗号分隔 kind 列表（hosts,local-map,remote-map,upstream,direct,error 的子集）；未知值 → 400
    pub kind: Option<String>,
}

/// 解析 `kind` 过滤参数（纯函数，单测覆盖）：缺省 → None（不过滤）；
/// 逗号分隔逐个解析，空项或未知值 → 400 INVALID_REQUEST。
pub fn parse_proxy_kind_filter(
    raw: Option<&str>,
) -> Result<Option<Vec<crate::domain::proxy_log::ProxyKind>>, AppError> {
    use crate::domain::proxy_log::ProxyKind;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut kinds = Vec::new();
    for token in raw.split(',') {
        let token = token.trim();
        let kind = ProxyKind::parse(token).ok_or_else(|| {
            AppError::invalid_request(format!(
                "kind 参数不合法: {token:?}（支持 hosts/local-map/remote-map/upstream/direct/error，逗号分隔）"
            ))
        })?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    if kinds.is_empty() {
        return Err(AppError::invalid_request(
            "kind 参数不能为空（支持 hosts/local-map/remote-map/upstream/direct/error，逗号分隔）",
        ));
    }
    Ok(Some(kinds))
}

/// GET /api/v1/instances/{id}/proxy/stats：代理归因观测（hosts 命中统计 + 请求日志尾部
/// + 证据边界 meta）。`kind` 可选过滤日志（过滤后取尾部 limit；hostsHits 与 meta
/// 仍反映全局）。实例不存在 → 404 INSTANCE_NOT_FOUND；实例存在但代理未运行 →
/// running=false + 从落盘 JSONL 回读日志尾部（hostsHits 为空、persistedLines 为文件
/// 总行数；文件不存在为空，不报错）
pub async fn proxy_stats(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<ProxyStatsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let kinds = parse_proxy_kind_filter(q.kind.as_deref())?;
    let view = state
        .instance_service
        .proxy_stats(&id, q.limit, kinds.as_deref())
        .await?;
    Ok(Json(json!(view)))
}

/// POST /api/v1/instances/{id}/proxy/logs/clear：清空实例代理日志（内存环 + 落盘文件）
pub async fn clear_proxy_logs(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.instance_service.clear_proxy_logs(&id).await?;
    Ok(Json(json!({ "ok": true })))
}

/// GET /api/v1/instances/{id}/tabs
pub async fn tabs(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let tabs = state.instance_service.list_tabs(&id).await?;
    Ok(Json(json!(tabs)))
}

/// POST /api/v1/instances/{id}/tabs
pub async fn open_tab(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<OpenTabBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let target = state.instance_service.open_tab(&id, &body.url).await?;
    Ok((StatusCode::CREATED, Json(json!(target))))
}

/// POST /api/v1/instances/{id}/navigate
pub async fn navigate(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<NavigateBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let target = state
        .instance_service
        .navigate(&id, &body.tab_id, &body.url)
        .await?;
    Ok(Json(json!(target)))
}

/// DELETE /api/v1/instances/{id}
pub async fn delete(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    state.instance_service.delete(&id).await?;
    Ok(Json(json!({ "ok": true })))
}

/// POST /api/v1/instances/{id}/cdp/sessions —— 发放 CDP 会话。
/// 17891 上需 Bearer token；会话 key 是 token 的下级凭证（单实例作用域 + 30 分钟），
/// 用于 /cdp/{ins}/{sid}/* 代理路径（含 WS，无法携带 header）。
pub async fn create_cdp_session(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    // 发放前置：实例须运行中（404/409 语义与 get_cdp 一致）
    state.instance_service.require_cdp_port(&id).await?;
    let view = state.sessions.create(&id);
    Ok((StatusCode::CREATED, Json(json!(view))))
}

#[cfg(test)]
mod tests {
    use super::{parse_color_patch_body, parse_extensions_patch_body, parse_proxy_kind_filter, parse_proxy_set_patch_body};
    use crate::domain::proxy_log::ProxyKind;

    #[test]
    fn patch_body_missing_field_is_400_invalid_request() {
        let err = parse_extensions_patch_body(b"{}").unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "INVALID_REQUEST");

        let err = parse_extensions_patch_body(b"").unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "INVALID_REQUEST");

        let err = parse_extensions_patch_body(b"{\"extensionIds\":\"ext_a\"}").unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "INVALID_REQUEST");

        let err = parse_extensions_patch_body(b"{\"extensionIds\":[1]}").unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "INVALID_REQUEST");
    }

    #[test]
    fn patch_body_null_empty_and_subset() {
        assert_eq!(
            parse_extensions_patch_body(b"{\"extensionIds\":null}").unwrap(),
            None,
            "null = 重置未配置（沿用库默认启用的用户扩展）"
        );
        assert_eq!(
            parse_extensions_patch_body(b"{\"extensionIds\":[]}").unwrap(),
            Some(vec![]),
            "[] = 明确不装任何用户扩展"
        );
        assert_eq!(
            parse_extensions_patch_body(b"{\"extensionIds\":[\"ext_a\",\"ext_b\"]}").unwrap(),
            Some(vec!["ext_a".to_string(), "ext_b".to_string()])
        );
    }

    #[test]
    fn color_patch_body_missing_null_and_string() {
        assert_eq!(
            parse_color_patch_body(br#"{"color":null}"#).unwrap(),
            None,
            "null = 清空覆盖回继承环境色"
        );
        assert_eq!(
            parse_color_patch_body(br#"{"color":"g5"}"#).unwrap(),
            Some("g5".to_string())
        );
        // 非法值/空串透传到服务层校验（保持校验单源）
        assert_eq!(
            parse_color_patch_body(br#"{"color":""}"#).unwrap(),
            Some(String::new())
        );

        for bad in [&b"{}"[..], b"", b"not-json", b"[]", br#"{"color":5}"#] {
            let err = parse_color_patch_body(bad).unwrap_err();
            assert_eq!(err.status(), 400, "{bad:?}");
            assert_eq!(err.code(), "INVALID_REQUEST", "{bad:?}");
        }
        let err = parse_color_patch_body(br#"{"color":5}"#).unwrap_err();
        assert!(err.to_string().contains("g1"), "message 列出白名单: {err}");
        let err = parse_color_patch_body(b"{}").unwrap_err();
        assert!(err.to_string().contains("g1"), "缺失字段 message 说明允许值: {err}");
    }

    /// proxySetId：null → 解绑；字符串 trim 后透传（存在性在服务层校验）；缺失 / 空串 /
    /// 非字符串 / 非对象 / 坏 JSON → 400。空串被拒而非归一成 null：两种写法表达同一
    /// 意图会让 agent 误以为「传空串也安全」，掩盖拼写错误
    #[test]
    fn proxy_set_patch_body_null_string_and_rejections() {
        assert_eq!(
            parse_proxy_set_patch_body(br#"{"proxySetId":null}"#).unwrap(),
            None,
            "null = 解绑"
        );
        assert_eq!(
            parse_proxy_set_patch_body(br#"{"proxySetId":" ps_abc "}"#).unwrap(),
            Some("ps_abc".to_string()),
            "字符串 trim 后透传"
        );
        // 未知字段忽略
        assert_eq!(
            parse_proxy_set_patch_body(br#"{"proxySetId":"ps_1","color":"g1"}"#).unwrap(),
            Some("ps_1".to_string())
        );
        for bad in [
            &b"{}"[..],
            b"",
            b"not-json",
            b"[]",
            br#"{"proxySetId":""}"#,
            br#"{"proxySetId":"   "}"#,
            br#"{"proxySetId":5}"#,
            br#"{"proxySetId":["ps_1"]}"#,
        ] {
            let err = parse_proxy_set_patch_body(bad).unwrap_err();
            assert_eq!(err.status(), 400, "{bad:?}");
            assert_eq!(err.code(), "INVALID_REQUEST", "{bad:?}");
        }
        let err = parse_proxy_set_patch_body(br#"{"proxySetId":""}"#).unwrap_err();
        assert!(err.to_string().contains("null"), "空串的 message 指引传 null: {err}");
    }

    #[test]
    fn proxy_kind_filter_parses_subset_and_rejects_unknown() {
        assert_eq!(parse_proxy_kind_filter(None).unwrap(), None, "缺省不过滤");
        assert_eq!(
            parse_proxy_kind_filter(Some("hosts")).unwrap(),
            Some(vec![ProxyKind::Hosts])
        );
        assert_eq!(
            parse_proxy_kind_filter(Some("hosts,error")).unwrap(),
            Some(vec![ProxyKind::Hosts, ProxyKind::Error]),
            "逗号分隔多值"
        );
        assert_eq!(
            parse_proxy_kind_filter(Some("hosts, hosts")).unwrap(),
            Some(vec![ProxyKind::Hosts]),
            "重复值去重保序"
        );
        for bad in ["bogus", "hosts,bogus", "", "hosts,", "HOSTS", " hosts , "] {
            let err = parse_proxy_kind_filter(Some(bad)).unwrap_err();
            assert_eq!(err.status(), 400, "{bad:?}");
            assert_eq!(err.code(), "INVALID_REQUEST", "{bad:?}");
        }
    }
}
