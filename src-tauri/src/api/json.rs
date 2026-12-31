//! Json 提取器的 ErrorBody 包装：axum 内建 `Json<T>` 在 body 非法 JSON / 缺必填字段 /
//! content-type 不对时由 JsonRejection 直接回 400/422 **纯文本**，偏离「所有业务错误返回
//! `{error:{code,message}}`」的契约口径（CLI/agent 按 code 分流，纯文本会退化成 Protocol
//! 处理）。委托内建提取器、rejection 统一映射为 400 INVALID_REQUEST 的结构化 ErrorBody。

use axum::extract::{FromRequest, Json, Request};
use serde::de::DeserializeOwned;

use crate::error::AppError;

/// [`Json`] 的 ErrorBody 包装：类型签名与内建 `Json<T>` 完全同形（`AppJson(body)` 解构），
/// handler 侧只换提取器名，业务逻辑不动
pub struct AppJson<T>(pub T);

impl<S, T> FromRequest<S> for AppJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(AppJson(v)),
            Err(e) => Err(AppError::invalid_request(format!(
                "请求 body 不合法: {}",
                e.body_text()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AppJson;
    use crate::domain::environment::CreateEnvironmentInput;
    use axum::routing::post;
    use axum::Router;

    /// 与真实 handler 同形的探针端点：请求体提取器换成 AppJson 后，缺字段/坏 JSON 必须
    /// 走统一 ErrorBody（此前 axum Json 提取器回 422/400 纯文本，CLI 会退化成 Protocol）
    async fn probe(AppJson(input): AppJson<CreateEnvironmentInput>) -> String {
        input.name
    }

    async fn serve() -> (String, tokio::task::JoinHandle<()>) {
        let router = Router::new().route("/probe", post(probe));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}"), server)
    }

    /// 非法 JSON / 缺必填字段 / content-type 不对：一律 400 INVALID_REQUEST 的结构化
    /// ErrorBody，且 message 带 rejection 原因（不再有纯文本响应）
    #[tokio::test]
    async fn bad_json_body_is_structured_400_error_body() {
        let (base, server) = serve().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (body, what) in [
            ("{oops", "非法 JSON"),
            ("{}", "缺必填字段"),
            ("[]", "形态不对"),
        ] {
            let resp = client
                .post(format!("{base}/probe"))
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 400, "{what}");
            let text = resp.text().await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("{what}: 响应不是 JSON（纯文本 {text:?}）: {e}"));
            assert_eq!(v["error"]["code"], "INVALID_REQUEST", "{what}: {text}");
            let msg = v["error"]["message"].as_str().expect("message 必须是字符串");
            assert!(!msg.is_empty(), "{what}: message 需带 rejection 原因");
        }
        // content-type 不是 JSON：原内建提取器回 415 纯文本，同样归一为 400 INVALID_REQUEST
        let resp = client
            .post(format!("{base}/probe"))
            .header("content-type", "text/plain")
            .body("{\"name\":\"x\"}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400);
        let v: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        assert_eq!(v["error"]["code"], "INVALID_REQUEST");
        // 合法 body 照常解析（包装不改变正常路径）
        let resp = client
            .post(format!("{base}/probe"))
            .json(&serde_json::json!({ "name": "qa-probe" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(resp.text().await.unwrap(), "qa-probe");
        server.abort();
    }

    /// 源码级守卫：api 层请求体提取器必须全部是 AppJson（残留 `Json(x): Json<..>` 即
    /// 说明某个端点仍会回非结构化纯文本）。返回类型 `Json(...)` / `Json<T>` 不受影响
    #[test]
    fn no_plain_json_body_extractor_left_in_api() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/api");
        let mut app_json = 0usize;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs")
                || path.file_name().and_then(|n| n.to_str()) == Some("json.rs")
            {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            for line in src.lines() {
                let t = line.trim();
                if t.starts_with("//") {
                    continue;
                }
                // 提取器参数行形如 `Json(body): Json<T>,`（返回类型是 `-> Json<...>`，
                // 不含 `(` 形参）
                if t.contains("): Json<") {
                    let lhs = t.split("): Json<").next().unwrap_or("");
                    assert!(
                        !lhs.starts_with("Json("),
                        "{}: 请求体提取器残留内建 Json: {t}",
                        path.display()
                    );
                }
                if t.starts_with("AppJson(") && t.contains("): AppJson<") {
                    app_json += 1;
                }
            }
        }
        assert!(app_json >= 40, "AppJson 请求体提取器数量异常: {app_json}");
    }
}
