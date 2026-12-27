//! 实例级 page / tabs / navigate 路由的可选自动拉起（`?autoStart=true`）。
//!
//! 仅挂在目标路由组上：解析 query bool，true 时先 `ensure_running` 再放行到原
//! handler；未传或 false 直接放行，行为与既有端点完全一致。错误走统一 AppError
//! 响应形状（`api/error.rs`），短路返回不进入 handler。

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::server::ApiState;
use crate::error::AppError;

/// 解析 `autoStart` / `auto_start` query 布尔值。
/// 支持 true/1/yes 与 false/0/no（大小写不敏感），缺省为 false；非法值显式 400。
pub fn parse_auto_start(query: Option<&str>) -> Result<bool, AppError> {
    let Some(query) = query else {
        return Ok(false);
    };
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if key != "autoStart" && key != "auto_start" {
            continue;
        }
        return match value.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" => Ok(false),
            _ => Err(AppError::invalid_request(format!(
                "autoStart 参数不合法: {value:?}（支持 true/1/yes/false/0/no）"
            ))),
        };
    }
    Ok(false)
}

/// 从实例路由路径中提取 id：`/api/v1/instances/{id}/...`。
/// 只取 instances 后的第一段，`/page/` 等后续段不参与。
pub fn instance_id_from_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/api/v1/instances/")?;
    let id = rest.split('/').next()?;
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

/// 目标路由组中间件：`autoStart=true` 时先确保实例运行中（含自动拉起并等待 CDP 就绪）。
pub async fn auto_start_middleware(
    State(state): State<ApiState>,
    req: Request,
    next: Next,
) -> Response {
    let enabled = match parse_auto_start(req.uri().query()) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    if !enabled {
        return next.run(req).await;
    }
    let Some(id) = instance_id_from_path(req.uri().path()).map(str::to_string) else {
        return AppError::invalid_request("无法从路径解析实例 id（autoStart）").into_response();
    };
    if let Err(e) = state.instance_service.ensure_running(&id).await {
        return e.into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_auto_start_accepts_truthy_falsy_default_and_rejects_invalid() {
        for raw in ["autoStart=true", "autoStart=1", "autoStart=yes", "autoStart=TRUE"] {
            assert!(parse_auto_start(Some(raw)).unwrap(), "{raw} 应为 true");
        }
        for raw in ["autoStart=false", "autoStart=0", "autoStart=no"] {
            assert!(!parse_auto_start(Some(raw)).unwrap(), "{raw} 应为 false");
        }
        assert!(!parse_auto_start(None).unwrap(), "缺省 false");
        assert!(!parse_auto_start(Some("tab=TAB&limit=3")).unwrap(), "无该参数时 false");
        assert!(
            parse_auto_start(Some("tab=TAB&auto_start=yes")).unwrap(),
            "兼容 snake_case 别名"
        );
        for raw in ["autoStart=maybe", "autoStart=", "autoStart"] {
            let err = parse_auto_start(Some(raw)).unwrap_err();
            assert_eq!(err.status(), 400, "{raw}");
            assert_eq!(err.code(), "INVALID_REQUEST", "{raw}");
        }
    }

    #[test]
    fn instance_id_from_path_ignores_trailing_page_segments() {
        assert_eq!(
            instance_id_from_path("/api/v1/instances/ins_abc/page/snap"),
            Some("ins_abc")
        );
        assert_eq!(
            instance_id_from_path("/api/v1/instances/ins_abc/tabs"),
            Some("ins_abc")
        );
        assert_eq!(
            instance_id_from_path("/api/v1/instances/ins_abc/page/record/start"),
            Some("ins_abc")
        );
        assert_eq!(instance_id_from_path("/api/v1/environments/env_1/open"), None);
        assert_eq!(instance_id_from_path("/api/v1/instances/"), None);
    }
}
