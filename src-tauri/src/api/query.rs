//! Query 提取器的 ErrorBody 包装（P3 契约修复）：axum 内建 `Query<T>` 在 query 参数
//! 非法（limit=abc、offset=-1 等）时由 QueryRejection 直接回 400 **纯文本**，偏离
//! 「所有业务错误返回 `{error:{code,message}}`」的契约口径（CLI/agent 按 code 分流，
//! 纯文本会被归为 Protocol 处理）。委托内建提取器、rejection 映射为 400
//! INVALID_REQUEST 的结构化 ErrorBody。

use axum::extract::{FromRequestParts, Query};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;

use crate::error::AppError;

/// [`Query`] 的 ErrorBody 包装：类型签名与内建 `Query<T>` 完全同形（`AppQuery(q)` 解构），
/// handler 侧只换提取器名，业务逻辑不动
pub struct AppQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for AppQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(q)) => Ok(AppQuery(q)),
            Err(e) => Err(AppError::invalid_request(format!(
                "query 参数不合法: {}",
                e.body_text()
            ))),
        }
    }
}
