//! Agent API 契约测试（防服务端契约漂移的主力）。
//!
//! 覆盖点：DTO 反序列化（含 CJK / flatten / rename）、`{"error":{...}}` 错误解包、
//! 非 JSON 响应与 DTO 形状漂移 → Protocol、连接拒绝 → Unreachable、
//! 每个错误样本的 ExitCode 映射。
//!
//! # 为什么不用 `#[tokio::test]`（重要，改动前必读）
//!
//! `chrome-host-cli` 是纯 binary crate（无 lib target），集成测试无法 `use` 其内部
//! 模块 —— 用 `#[path]` 把 src/ 下被测模块直接挂载进本测试 crate；模块内部全部走
//! `crate::` 相对路径，因此**零改动被测文件**。
//!
//! 运行模型上，blocking 的 reqwest 若在 tokio runtime 上下文里发请求会直接 panic
//! （blocking 内部要起自己的单线程 runtime 等待响应，runtime 嵌套不被允许）。因此：
//! - server 侧：独立 `std::thread` + 私有 tokio runtime（axum 是 async 框架，必须
//!   跑在 runtime 里）；
//! - client 侧：留在测试主线程 —— 测试函数全部是普通 `#[test]`，主线程无 runtime，
//!   blocking 调用合法。两侧跨线程隔离，绝不把 blocking client 放进 tokio runtime。
//!
//! 挂载进来的 src 模块含有测试未触达的项（如 GlobalArgs 的多数字段），
//! 在测试 crate 的 dead_code 视角下会误报 —— 仅在本测试 crate 抑制，
//! 不影响被测代码本身的 lint 纪律。
#![allow(dead_code)]

#[path = "../src/cli/mod.rs"]
mod cli;
#[path = "../src/client.rs"]
mod client;
#[path = "../src/error.rs"]
mod error;
#[path = "../src/exit.rs"]
mod exit;
#[path = "../src/model.rs"]
mod model;

use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::json;

use crate::cli::page::SnapFlags;
use crate::client::{AgentClient, EnvHostsInput};
use crate::error::CliError;
use crate::model::{
    ExtensionStatus, ExtensionType, HostsSourceType, InstanceStatus, KernelStatus,
    LoginProfileStatus,
};

// ---------------------------------------------------------------------------
// canned 数据：与 src-tauri 服务端真实 serde 线上形态逐字段对齐（含 CJK、null、flatten）
// ---------------------------------------------------------------------------

fn error_body(code: &str) -> serde_json::Value {
    json!({ "error": { "code": code, "message": "x" } })
}

/// auto-start 端点 fixture：query 带 autoStart=true 才回 body，否则 400
/// （把「客户端必须附加 autoStart query」变成服务端可观测断言）
fn auto_start_json(
    q: &std::collections::HashMap<String, String>,
    body: serde_json::Value,
) -> axum::response::Response {
    if q.get("autoStart").map(String::as_str) == Some("true") {
        axum::response::IntoResponse::into_response(Json(body))
    } else {
        axum::response::IntoResponse::into_response((
            StatusCode::BAD_REQUEST,
            Json(error_body("AUTO_START_MISSING")),
        ))
    }
}

fn canned_env() -> serde_json::Value {
    json!({
        "id": "env_1",
        "name": "测试环境",
        "hostsSourceType": "remote",
        "hostsLocalText": null,
        "hostsSourceUrl": "https://example.com/hosts.txt",
        "icon": null,
        "startupArgs": "--lang=zh-CN",
        "keepAlive": false,
        "color": null,
        "createdAt": 1,
        "updatedAt": 2
    })
}

/// local 源环境的 canned（hostsLocalText 多行 + url 为 null）
fn canned_env_local() -> serde_json::Value {
    let mut v = canned_env();
    v["id"] = json!("env_local");
    v["hostsSourceType"] = json!("local");
    v["hostsLocalText"] = json!("192.0.2.1  api.example.com\n192.0.2.2  web.example.com");
    v["hostsSourceUrl"] = json!(null);
    v
}

fn canned_env_summary() -> serde_json::Value {
    // EnvironmentSummary = flatten(env) + 摘要计数（environment_service.rs）
    let mut v = canned_env();
    v["runningInstances"] = json!(1);
    v["totalInstances"] = json!(2);
    v
}

fn canned_instance() -> serde_json::Value {
    json!({
        "id": "ins_1",
        "name": "e2e-42",
        "environmentId": "env_1",
        "loginProfileId": null,
        "profileDir": "/tmp/chrome-host/env_1/ins_1",
        "pid": 4321,
        "cdpPort": 9333,
        "proxyPort": 18222,
        "color": "g5",
        "proxySetId": null,
        "status": "running",
        "hostRules": null,
        "browserVersion": "131.0.6778.204",
        "startedAt": 100,
        "stoppedAt": null,
        "createdAt": 1,
        "updatedAt": 2
    })
}

fn canned_instance_view() -> serde_json::Value {
    let mut v = canned_instance();
    v["environmentName"] = json!("测试环境");
    v
}

fn canned_proxy_set() -> serde_json::Value {
    json!({
        "id": "ps_1",
        "name": "离线包",
        "localMaps": [
            { "id": "lm_1", "enabled": true, "protocol": "http", "host": "example.com", "path": "/app/*", "localDir": "/tmp/dist", "caseSensitive": true }
        ],
        "remoteMaps": [],
        "upstream": { "enabled": true, "scheme": "http", "host": "127.0.0.1", "port": 8899 },
        "createdAt": 1,
        "updatedAt": 2
    })
}

fn canned_cdp_endpoint() -> serde_json::Value {
    json!({
        "instanceId": "ins_1",
        "host": "127.0.0.1",
        "port": 9333,
        "httpUrl": "http://127.0.0.1:9333",
        "webSocketUrl": null
    })
}

fn canned_target() -> serde_json::Value {
    // CDP Target：`type` 为服务端显式 rename，非 targetType（infrastructure/cdp/client.rs）
    json!({
        "id": "tab_1",
        "type": "page",
        "title": "标题页",
        "url": "https://example.com/"
    })
}

fn canned_extension() -> serde_json::Value {
    json!({
        "id": "ext_user",
        "name": "用户脚本助手",
        "description": null,
        "version": "1.0.0",
        "manifestVersion": 3,
        "type": "user",
        "sourcePath": "/tmp/extensions/user-helper",
        "enabled": true,
        "status": "ready",
        "configurable": false,
        "configDocsUrl": null,
        "createdAt": 1,
        "updatedAt": 2
    })
}

/// GET/PATCH /api/v1/instances/{id}/extensions 视图（api/instances.rs extensions handler 形状）：
/// system 恒 selected+locked；user 的 selected 由选择态决定（未配置 = 库默认 enabled）
fn canned_instance_extensions(selection: Option<&serde_json::Value>) -> serde_json::Value {
    // 服务端语义：extensionIds=null 即未配置（CLI 的 None 序列化为 null，键仍在）
    let selection = selection.filter(|v| !v.is_null());
    let listed = |id: &str| match selection {
        Some(serde_json::Value::Array(ids)) => ids.iter().any(|v| v.as_str() == Some(id)),
        _ => false,
    };
    let item = |id: &str, name: &str, ty: &str, enabled: bool, selected: bool, locked: bool| {
        json!({
            "id": id, "name": name, "version": "1.0.0", "manifestVersion": 3, "type": ty,
            "enabled": enabled, "status": "ready", "configurable": false, "configDocsUrl": null,
            "selected": selected, "locked": locked
        })
    };
    json!({
        "instanceId": "ins_1",
        "configured": selection.is_some(),
        "extensionIds": selection,
        "extensions": [
            item("ext_sys", "环境标签", "system", true, true, true),
            item("ext_user", "用户脚本助手", "user", true, if selection.is_some() { listed("ext_user") } else { true }, false),
            item("ext_off", "停用的扩展", "user", false, listed("ext_off"), false),
        ]
    })
}

fn canned_kernel_status() -> serde_json::Value {
    json!({
        "found": true,
        "path": "/usr/bin/google-chrome",
        "version": "142.0.7444.60",
        "source": "detected"
    })
}

fn canned_health() -> serde_json::Value {
    json!({
        "version": "0.0.0-test",
        "ok": true,
        "checks": [
            { "name": "kernel", "ok": true, "detail": "Google Chrome 142.0.7444.60 就绪: /usr/bin/google-chrome（来源：detected）", "suggestion": null },
            { "name": "database", "ok": true, "detail": "SQLite 完整性校验通过（integrity_check: ok）", "suggestion": null }
        ],
        "counts": { "environments": 1, "instances": 2, "running": 1, "extensions": 1 }
    })
}

// —— 扩展方法面端点的 canned 数据 ——

fn canned_instance_status() -> serde_json::Value {
    // GET /api/v1/instances/{id}/status 精简视图（api/instances.rs status handler 内联形状）
    json!({
        "id": "ins_x",
        "status": "running",
        "pid": 123,
        "cdpPort": 9333,
        "browserVersion": "131.0.6778.204",
        "color": null
    })
}

fn canned_activity_events() -> serde_json::Value {
    // AppEvent 数组：有值一例 + null 可空字段一例（孤儿事件的 environmentId/targetId 均 null）
    json!([
        {
            "ts": 1700000000000i64,
            "level": "info",
            "event": "instance.started",
            "environmentId": "env_1",
            "targetId": "tab_1",
            "message": "实例已启动"
        },
        {
            "ts": 1700000001000i64,
            "level": "warn",
            "event": "cdp.detached",
            "environmentId": null,
            "targetId": null,
            "message": "检测到崩溃（孤儿事件）"
        }
    ])
}

fn canned_env_status() -> serde_json::Value {
    json!({
        "environmentId": "env_1",
        "instances": { "total": 2, "running": 1, "starting": 0, "stopped": 1, "error": 0 }
    })
}

fn canned_settings() -> serde_json::Value {
    json!({
        "developerMode": false,
        "envLabelPosition": "top-left",
        "defaultStartUrl": "https://example.com/",
        "instanceThemeColor": "on",
        "hostsStartupPolicy": "fallback-cache"
    })
}

fn canned_session_status() -> serde_json::Value {
    json!({
        "environmentId": "env_1",
        "policy": "first-login",
        "generation": 3,
        "exportedAt": 1700000000000i64,
        "sourceInstanceId": "ins_9",
        "cookieCount": 12,
        "history": [
            { "generation": 2, "exportedAt": 1690000000000i64, "sourceInstanceId": "ins_4", "cookieCount": 9 },
            { "generation": 1, "exportedAt": 1680000000000i64, "sourceInstanceId": null, "cookieCount": 2 }
        ]
    })
}

fn canned_session_capture_result() -> serde_json::Value {
    json!({
        "environmentId": "env_2",
        "instanceId": "ins_7",
        "generation": 4,
        "cookieCount": 15
    })
}

fn canned_login_profile_view() -> serde_json::Value {
    // LoginProfileView：Ready 态 + 快照已捕获（0.3.0 起无 browserRunning/cdpPort）
    json!({
        "id": "env_1",
        "name": "env_1 母本",
        "status": "ready",
        "snapshotVersion": 3,
        "instancesUsing": 1,
        "lastCapturedAt": 1700000000000i64
    })
}

fn canned_login_profile_row() -> serde_json::Value {
    // LoginProfileRow：无 cdpPort 字段（列表视图），含环境名；lastCapturedAt=null = 从未捕获
    json!({
        "id": "env_2",
        "environmentId": "env_2",
        "environmentName": "第二环境",
        "name": "env_2 母本",
        "status": "not_configured",
        "snapshotVersion": 0,
        "instancesUsing": 0,
        "lastCapturedAt": null
    })
}

// ---------------------------------------------------------------------------
// fixture server：随机端口 + 独立线程私有 runtime（理由见文件头注释）
// ---------------------------------------------------------------------------

fn fixture_router() -> Router {
    Router::new()
        // —— env ——
        .route(
            "/api/v1/environments",
            // POST 形状锁：三 hosts 字段恒发（None → null 不是缺键）且 name 原样 → 回 canned；
            // 否则 400 ECHO_SHAPE_MISMATCH，验证 client 恒发 {hostsSourceType, hostsSourceUrl, hostsLocalText}
            get(|| async { Json(json!([canned_env_summary()])) })
                .post(|body: Option<Json<serde_json::Value>>| async move {
                    let Some(Json(v)) = body.as_ref() else {
                        return axum::response::IntoResponse::into_response((
                            StatusCode::BAD_REQUEST,
                            Json(error_body("ECHO_SHAPE_MISMATCH")),
                        ));
                    };
                    let ok = v.get("hostsSourceType").is_some()
                        && v.get("hostsSourceUrl").is_some()
                        && v.get("hostsLocalText").is_some()
                        && v.get("color").is_some()
                        && v.get("name").and_then(|n| n.as_str()).is_some();
                    if ok {
                        axum::response::IntoResponse::into_response((
                            StatusCode::CREATED,
                            Json(canned_env()),
                        ))
                    } else {
                        axum::response::IntoResponse::into_response((
                            StatusCode::BAD_REQUEST,
                            Json(error_body("ECHO_SHAPE_MISMATCH")),
                        ))
                    }
                }),
        )
        .route(
            "/api/v1/environments/env_1",
            get(|| async { Json(canned_env()) })
                .patch(|| async { Json(canned_env()) })
                .delete(|| async { Json(json!({ "ok": true })) }),
        )
        .route(
            "/api/v1/environments/err_400",
            patch(|| async { (StatusCode::BAD_REQUEST, Json(error_body("INVALID_REQUEST"))) }),
        )
        .route(
            "/api/v1/environments/bad_shape",
            // 合法 JSON 但形状与 Environment DTO 不符 → decode 层的 Protocol（契约漂移样本）
            get(|| async { Json(json!({ "foo": 1 })) }),
        )
        .route(
            "/api/v1/environments/env_1/stop-all",
            post(|| async {
                Json(json!({ "environmentId": "env_1", "stopped": ["ins_1", "ins_2"] }))
            }),
        )
        .route(
            "/api/v1/environments/env_local",
            get(|| async { Json(canned_env_local()) }),
        )
        // hosts refresh：remote 环境回结果体；local 环境回 400（服务端语义：仅 remote 支持刷新）
        .route(
            "/api/v1/environments/env_1/hosts/refresh",
            post(|| async {
                Json(json!({
                    "environmentId": "env_1",
                    "rules": 3,
                    "updatedInstances": ["ins_1"]
                }))
            }),
        )
        .route(
            "/api/v1/environments/env_local/hosts/refresh",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(error_body("HOSTS_SOURCE_INVALID")),
                )
            }),
        )
        .route(
            "/api/v1/environments/env_1/instances",
            get(|| async { Json(json!([canned_instance()])) })
                .post(|| async { (StatusCode::CREATED, Json(canned_instance())) }),
        )
        // create body 形状锁：name 键存在且携带入参值 → 回 canned；
        // 否则（含 None 序列化的 null）→ 400 ECHO_NAME_MISMATCH，
        // 验证 client 恒发 {"name": ...} 且值原样透传
        .route(
            "/api/v1/environments/env_pg/instances",
            post(|body: Option<Json<serde_json::Value>>| async move {
                match body
                    .as_ref()
                    .and_then(|Json(v)| v.get("name"))
                    .and_then(|n| n.as_str())
                {
                    Some("e2e-42") => {
                        axum::response::IntoResponse::into_response((
                            StatusCode::CREATED,
                            Json(canned_instance()),
                        ))
                    }
                    _ => axum::response::IntoResponse::into_response((
                        StatusCode::BAD_REQUEST,
                        Json(error_body("ECHO_NAME_MISMATCH")),
                    )),
                }
            }),
        )
        // —— instance ——
        .route(
            "/api/v1/instances",
            get(|| async { Json(json!([canned_instance_view()])) }),
        )
        .route(
            "/api/v1/instances/ins_1",
            get(|| async { Json(canned_instance()) })
                // PATCH 形状锁：body 必须含 proxySetId 键（null 也要显式发，不能缺键）；值原样回写。
                // 响应 {instance, proxySetApplied}：canned 实例运行中但未经代理 → needs-restart（三态里最需点名的一态）
                .patch(|Json(body): Json<serde_json::Value>| async move {
                    let Some(pid) = body.get("proxySetId") else {
                        return axum::response::IntoResponse::into_response((
                            StatusCode::BAD_REQUEST,
                            Json(error_body("ECHO_SHAPE_MISMATCH")),
                        ));
                    };
                    let mut v = canned_instance();
                    v["proxySetId"] = pid.clone();
                    axum::response::IntoResponse::into_response(Json(json!({
                        "instance": v,
                        "proxySetApplied": "needs-restart",
                    })))
                })
                .delete(|| async { Json(json!({ "ok": true })) }),
        )
        // 四态里的半生效态：运行中但未经代理的实例绑定含 maps 的套组 → https-only（HTTPS 已生效、明文 HTTP 待 restart）
        .route(
            "/api/v1/instances/ins_2",
            patch(|Json(body): Json<serde_json::Value>| async move {
                let mut v = canned_instance();
                v["id"] = json!("ins_2");
                v["proxySetId"] = body["proxySetId"].clone();
                Json(json!({ "instance": v, "proxySetApplied": "https-only" }))
            }),
        )
        .route("/api/v1/instances/ins_1/start", post(|| async { Json(canned_instance()) }))
        .route("/api/v1/instances/ins_1/stop", post(|| async { Json(canned_instance()) }))
        .route("/api/v1/instances/ins_1/restart", post(|| async { Json(canned_instance()) }))
        .route(
            "/api/v1/instances/ins_1/color",
            patch(|Json(body): Json<serde_json::Value>| async move {
                let mut v = canned_instance();
                v["color"] = body["color"].clone();
                Json(v)
            }),
        )
        // —— proxy-sets ——
        .route(
            "/api/v1/proxy-sets",
            get(|| async { Json(json!([canned_proxy_set()])) })
                // PUT 形状锁：五键恒发（id/localMaps/remoteMaps/upstream 的 None → null 不是缺键）；
                // id 缺（null）→ 201 + 新套组；id 有 → 200 + 同 id
                .put(|Json(body): Json<serde_json::Value>| async move {
                    let ok = body.get("id").is_some()
                        && body.get("name").and_then(|n| n.as_str()).is_some()
                        && body.get("localMaps").is_some()
                        && body.get("remoteMaps").is_some()
                        && body.get("upstream").is_some();
                    if !ok {
                        return axum::response::IntoResponse::into_response((
                            StatusCode::BAD_REQUEST,
                            Json(error_body("ECHO_SHAPE_MISMATCH")),
                        ));
                    }
                    let mut set = canned_proxy_set();
                    match body["id"].as_str() {
                        None | Some("") => {
                            set["id"] = json!("ps_new");
                            set["name"] = body["name"].clone();
                            axum::response::IntoResponse::into_response((
                                StatusCode::CREATED,
                                Json(json!({ "set": set, "appliedTo": ["ins_1"], "httpsOnly": ["ins_3"], "needsRestart": ["ins_2"] })),
                            ))
                        }
                        Some(id) => {
                            set["id"] = json!(id);
                            set["name"] = body["name"].clone();
                            axum::response::IntoResponse::into_response((
                                StatusCode::OK,
                                Json(json!({ "set": set, "appliedTo": [], "httpsOnly": [], "needsRestart": [] })),
                            ))
                        }
                    }
                }),
        )
        .route(
            "/api/v1/proxy-sets/ps_1",
            delete(|| async { Json(json!({ "deleted": true, "id": "ps_1" })) }),
        )
        .route(
            "/api/v1/proxy-sets/ps_in_use",
            delete(|| async {
                (
                    StatusCode::CONFLICT,
                    Json(error_body("PROXY_SET_IN_USE")),
                )
            }),
        )
        .route(
            "/api/v1/proxy-sets/ps_gone",
            delete(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(error_body("PROXY_SET_NOT_FOUND")),
                )
            }),
        )
        .route(
            "/api/v1/instances/ins_1/tabs",
            post(|| async { (StatusCode::CREATED, Json(canned_target())) }),
        )
        .route("/api/v1/instances/ins_1/cdp", get(|| async { Json(canned_cdp_endpoint()) }))
        // —— instance extensions：GET 视图；PATCH 回显 extensionIds 进视图（body 形状锁：
        // extensionIds 键恒存在，None 序列化为 null 而非缺键；缺键 → 400）——
        .route(
            "/api/v1/instances/ins_1/extensions",
            get(|| async { Json(canned_instance_extensions(None)) }).patch(
                |Json(body): Json<serde_json::Value>| async move {
                    match body.get("extensionIds") {
                        Some(ids) => axum::response::IntoResponse::into_response(Json(
                            canned_instance_extensions(Some(ids)),
                        )),
                        None => axum::response::IntoResponse::into_response((
                            StatusCode::BAD_REQUEST,
                            Json(error_body("ECHO_EXTENSION_IDS_MISSING")),
                        )),
                    }
                },
            ),
        )
        // 未知扩展 id → 400 INVALID_REQUEST（exit 7）
        .route(
            "/api/v1/instances/ins_bad/extensions",
            patch(|| async { (StatusCode::BAD_REQUEST, Json(error_body("INVALID_REQUEST"))) }),
        )
        // 实例不存在 → 404（exit 3）
        .route(
            "/api/v1/instances/ins_gone/extensions",
            get(|| async { (StatusCode::NOT_FOUND, Json(error_body("INSTANCE_NOT_FOUND"))) }),
        )
        // 协议破坏样本：2xx 但响应体是纯文本（非 JSON）→ send() 层的 Protocol
        .route(
            "/api/v1/instances/plain",
            get(|| async { "THIS IS NOT JSON" }),
        )
        // —— 错误形状（四个代表样本）——
        .route(
            "/api/v1/instances/err_404",
            get(|| async { (StatusCode::NOT_FOUND, Json(error_body("INSTANCE_NOT_FOUND"))) }),
        )
        .route(
            "/api/v1/instances/err_409/start",
            post(|| async {
                (StatusCode::CONFLICT, Json(error_body("INSTANCE_ALREADY_RUNNING")))
            }),
        )
        // —— extension ——
        .route(
            "/api/v1/extensions",
            get(|| async { Json(json!([canned_extension()])) })
                .post(|| async { Json(canned_extension()) }),
        )
        .route(
            "/api/v1/extensions/ext_user",
            get(|| async { Json(canned_extension()) })
                .patch(|| async { Json(canned_extension()) })
                .delete(|| async { Json(json!({ "ok": true })) }),
        )
        .route(
            "/api/v1/extensions/ext_system",
            patch(|| async {
                (StatusCode::FORBIDDEN, Json(error_body("EXTENSION_SYSTEM_LOCKED")))
            }),
        )
        // —— extension config（可配置扩展的运行时配置读写）——
        .route(
            "/api/v1/extensions/ext_cfg/config",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({
                    "environmentId": q.get("environmentId"),
                    "config": {"block": ["a.com"]}
                }))
            })
                .put(|| async { Json(json!({ "ok": true })) }),
        )
        .route(
            "/api/v1/extensions/ext_bad/config",
            put(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(error_body("EXTENSION_CONFIG_INVALID")),
                )
            }),
        )
        // —— runtime / health ——
        .route("/api/v1/kernel/status", get(|| async { Json(canned_kernel_status()) }))
        .route("/api/v1/health", get(|| async { Json(canned_health()) }))
        // —— 扩展方法面端点 ——
        // instance 精简视图 + 标签页自动化（tabs 正常数组 / 空数组两路 + navigate + focus）
        .route(
            "/api/v1/instances/ins_x/status",
            get(|| async { Json(canned_instance_status()) }),
        )
        // —— 常驻诊断（M6）：console/network 环 + screenshot + har ——
        // console/network 的 tab 透传验证用 echo 路由（ins_tab，见下）
        .route(
            "/api/v1/instances/ins_x/console",
            get(|| async {
                Json(json!({ "instanceId": "ins_x", "entries": [
                    { "ts": 1, "level": "error", "text": "boom", "source": "console", "targetUrl": "https://a/" },
                    { "ts": 2, "level": "warning", "text": "w", "source": "network", "targetUrl": "https://a/" }
                ] }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/network",
            get(|| async {
                Json(json!({ "instanceId": "ins_x", "meta": { "dropped": 0, "capacity": 1000, "since": null, "live": true, "scope": "completed" }, "entries": [
                    { "ts": 1, "requestId": "r1", "method": "GET", "url": "https://a/404", "status": 404, "failed": false, "targetUrl": "https://a/", "bodyState": "available" },
                    { "ts": 2, "requestId": "r2", "method": "GET", "url": "https://a/img", "status": 200, "failed": false, "targetUrl": "https://a/", "bodyState": "unavailable", "bodyReason": "mime" }
                ] }))
            }),
        )
        // body 分页读：query（offset/limit）echo 进 meta，验证 client 拼参形状
        .route(
            "/api/v1/instances/ins_x/network/r1/body",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({
                    "instanceId": "ins_x",
                    "requestId": "r1",
                    "bodyState": "partial",
                    "body": "{\"data\":[1,2]}",
                    "offset": q.get("offset").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0),
                    "limit": q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(8192),
                    "returned": 14,
                    "totalLength": 4096,
                    "bodyBytes": 262144,
                    "truncated": true
                }))
            }),
        )
        // body 错误样本：404 不在环 / 409 状态不可读（message 携带归因）
        .route(
            "/api/v1/instances/ins_x/network/r_gone/body",
            get(|| async {
                (StatusCode::NOT_FOUND, Json(error_body("NETWORK_BODY_NOT_FOUND")))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/network/r_mime/body",
            get(|| async {
                (StatusCode::CONFLICT, Json(error_body("NETWORK_BODY_UNAVAILABLE")))
            }),
        )
        // tab 过滤透传验证：echo 收到的 query 为 meta（同 extension config 的 echo 先例）
        .route(
            "/api/v1/instances/ins_tab/console",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({
                    "instanceId": "ins_tab",
                    "entries": [],
                    "meta": {
                        "filteredByTab": q.get("tab").cloned().unwrap_or_default(),
                        "tabFilterUnavailable": false,
                        "before": 2,
                        "after": 1
                    }
                }))
            }),
        )
        .route(
            "/api/v1/instances/ins_tab/network",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({
                    "instanceId": "ins_tab",
                    "entries": [],
                    "meta": {
                        "filteredByTab": q.get("tab").cloned().unwrap_or_default(),
                        "tabFilterUnavailable": false,
                        "before": 0,
                        "after": 0
                    }
                }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/screenshot",
            get(|| async {
                // 1x1 透明 png（真实魔数，验证客户端解码校验链）
                Json(json!({ "instanceId": "ins_x", "format": "png", "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==" }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/har",
            get(|| async {
                Json(json!({ "log": { "version": "1.2", "creator": { "name": "chrome-host", "version": "0.2.3" }, "pages": [], "entries": [
                    { "request": { "method": "GET", "url": "https://a/x" }, "response": { "status": 200 } }
                ] } }))
            }),
        )
        // 绘制/导航里程碑水位（接替 page-diagnostics LCP/FCP）：整数 ms；meta 证据边界同 console
        .route(
            "/api/v1/instances/ins_x/metrics",
            get(|| async {
                Json(json!({
                    "instanceId": "ins_x",
                    "tabs": [
                        {
                            "targetId": "tab_a",
                            "targetUrl": "https://a.example/",
                            "metrics": {
                                "FirstContentfulPaint": 120,
                                "LargestContentfulPaint": 732,
                                "DomContentLoadedEventEnd": 320,
                                "LoadEventEnd": 500
                            }
                        },
                        {
                            "targetId": "tab_b",
                            "targetUrl": "https://b.example/",
                            "metrics": {
                                "FirstContentfulPaint": 200,
                                "LargestContentfulPaint": 900
                            }
                        }
                    ],
                    "meta": { "since": 1700000000000i64, "live": true, "unreadable": 1 }
                }))
            }),
        )
        // 代理归因观测：limit query 透传（缺省不传时回 null，验证 client 拼参形状）
        .route(
            "/api/v1/instances/ins_x/proxy/stats",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                if q.get("kind").map(String::as_str) == Some("bogus") {
                    return axum::response::IntoResponse::into_response((
                        StatusCode::BAD_REQUEST,
                        Json(error_body("INVALID_REQUEST")),
                    ));
                }
                axum::response::IntoResponse::into_response(Json(json!({
                    "instanceId": "ins_x",
                    "running": true,
                    "proxyPort": 18222,
                    "hostsHits": [
                        {
                            "host": "api.example.com",
                            "configuredIp": "192.0.2.10",
                            "lastPeerAddr": "192.0.2.10:443",
                            "hits": 2,
                            "lastHitAt": "2024-03-09T16:00:00.500Z"
                        }
                    ],
                    "logs": [
                        {
                            "ts": "2024-03-09T16:00:00.500Z",
                            "kind": "hosts",
                            "method": "CONNECT",
                            "host": "api.example.com",
                            "url": "https://api.example.com:443",
                            "status": null,
                            "durationMs": 12,
                            "upstream": "192.0.2.10:443",
                            "error": null
                        }
                    ],
                    "meta": {
                        "dropped": 0,
                        "capacity": 2000,
                        "persisted": true,
                        "persistedLines": 1,
                        "truncatedLines": 0,
                        "requestedLimit": q.get("limit").and_then(|v| v.parse::<usize>().ok()),
                        "requestedKind": q.get("kind").cloned()
                    }
                })))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/proxy/logs/clear",
            post(|| async { Json(json!({ "ok": true })) }),
        )
        .route(
            "/api/v1/instances/ins_gone/proxy/stats",
            get(|| async {
                (StatusCode::NOT_FOUND, Json(error_body("INSTANCE_NOT_FOUND")))
            }),
        )
        .route(
            "/api/v1/instances/ins_gone/proxy/logs/clear",
            post(|| async {
                (StatusCode::NOT_FOUND, Json(error_body("INSTANCE_NOT_FOUND")))
            }),
        )
        // tab 透传 echo（同 console/network 的 ins_tab 先例）；无快照样本：tabs 空数组 + live 区分原因
        .route(
            "/api/v1/instances/ins_tab/metrics",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({
                    "instanceId": "ins_tab",
                    "tabs": [],
                    "meta": {
                        "since": null,
                        "live": false,
                        "filteredByTab": q.get("tab").cloned().unwrap_or_default()
                    }
                }))
            }),
        )
        .route(
            "/api/v1/instances/err_409_diag/metrics",
            get(|| async {
                (
                    StatusCode::CONFLICT,
                    Json(error_body("DIAGNOSTICS_UNAVAILABLE")),
                )
            }),
        )
        .route(
            "/api/v1/instances/err_409_diag/console",
            get(|| async {
                (
                    StatusCode::CONFLICT,
                    Json(error_body("DIAGNOSTICS_UNAVAILABLE")),
                )
            }),
        )
        .route(
            "/api/v1/instances/ins_x/tabs",
            get(|| async { Json(json!([canned_target()])) }),
        )
        .route(
            "/api/v1/instances/ins_none/tabs",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/api/v1/instances/ins_1/navigate",
            post(|| async { Json(canned_target()) }),
        )
        .route(
            "/api/v1/instances/ins_1/focus",
            post(|| async { Json(canned_instance()) }),
        )
        // --auto-start：URL query 透传验证（支持端点必须带 autoStart=true，默认不带）
        .route(
            "/api/v1/instances/ins_auto/page/snap",
            post(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({ "targetId": "TAB9F", "query": q }))
            }),
        )
        .route(
            "/api/v1/instances/ins_auto/tabs",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                if q.get("autoStart").map(String::as_str) == Some("true") {
                    axum::response::IntoResponse::into_response(Json(json!([canned_target()])))
                } else {
                    axum::response::IntoResponse::into_response((
                        StatusCode::BAD_REQUEST,
                        Json(error_body("AUTO_START_MISSING")),
                    ))
                }
            })
            .post(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                if q.get("autoStart").map(String::as_str) == Some("true") {
                    axum::response::IntoResponse::into_response((
                        StatusCode::CREATED,
                        Json(canned_target()),
                    ))
                } else {
                    axum::response::IntoResponse::into_response((
                        StatusCode::BAD_REQUEST,
                        Json(error_body("AUTO_START_MISSING")),
                    ))
                }
            }),
        )
        .route(
            "/api/v1/instances/ins_auto/start",
            post(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                if q.contains_key("autoStart") {
                    axum::response::IntoResponse::into_response((
                        StatusCode::BAD_REQUEST,
                        Json(error_body("AUTO_START_UNEXPECTED")),
                    ))
                } else {
                    axum::response::IntoResponse::into_response(Json(canned_instance()))
                }
            }),
        )
        .route(
            "/api/v1/instances/ins_auto/navigate",
            post(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                if q.get("autoStart").map(String::as_str) == Some("true") {
                    axum::response::IntoResponse::into_response(Json(canned_target()))
                } else {
                    axum::response::IntoResponse::into_response((
                        StatusCode::BAD_REQUEST,
                        Json(error_body("AUTO_START_MISSING")),
                    ))
                }
            }),
        )
        // --auto-start：诊断实例端点同样必须带 autoStart=true
        .route(
            "/api/v1/instances/ins_auto/console",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                auto_start_json(
                    &q,
                    json!({ "instanceId": "ins_auto", "entries": [], "meta": {} }),
                )
            }),
        )
        .route(
            "/api/v1/instances/ins_auto/network",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                auto_start_json(
                    &q,
                    json!({ "instanceId": "ins_auto", "entries": [], "meta": {} }),
                )
            }),
        )
        .route(
            "/api/v1/instances/ins_auto/network/{request_id}/body",
            get(
                |axum::extract::Path(request_id): axum::extract::Path<String>,
                 Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    auto_start_json(
                        &q,
                        json!({
                            "instanceId": "ins_auto",
                            "requestId": request_id,
                            "body": "ok",
                            "totalLength": 2,
                            "returned": 2,
                            "truncated": false
                        }),
                    )
                },
            ),
        )
        .route(
            "/api/v1/instances/ins_auto/screenshot",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                auto_start_json(&q, json!({ "instanceId": "ins_auto", "imageBase64": "iVBORw0KGgo=" }))
            }),
        )
        .route(
            "/api/v1/instances/ins_auto/har",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                auto_start_json(&q, json!({ "log": { "version": "1.2", "entries": [] } }))
            }),
        )
        .route(
            "/api/v1/instances/ins_auto/metrics",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                auto_start_json(&q, json!({ "instanceId": "ins_auto", "tabs": [], "meta": {} }))
            }),
        )
        .route(
            "/api/v1/instances/err_409/focus",
            post(|| async { (StatusCode::CONFLICT, Json(error_body("INSTANCE_NOT_RUNNING"))) }),
        )
        // activity 唯一带 query 的 path（?limit=N 由 axum 路由自动忽略）+ env status
        .route(
            "/api/v1/environments/env_1/activity",
            get(|| async { Json(canned_activity_events()) }),
        )
        .route(
            "/api/v1/environments/env_1/status",
            get(|| async { Json(canned_env_status()) }),
        )
        // settings GET + PUT（fixture 是 canned 契约，PUT 不回显 body）
        .route(
            "/api/v1/settings",
            get(|| async { Json(canned_settings()) }).put(|| async { Json(canned_settings()) }),
        )
        // login-profile：列表 Row + 单环境 View + 三个动作（fixture 不回显 body，
        // 动作路径统一回 View canned；capture 的 409 子场景另用 env_1 路径）
        .route(
            "/api/v1/login-profiles",
            get(|| async { Json(json!([canned_login_profile_row()])) }),
        )
        .route(
            "/api/v1/environments/env_1/session",
            get(|| async { Json(canned_session_status()) }),
        )
        .route(
            "/api/v1/environments/env_1/session/restore",
            post(|| async { Json(canned_session_status()) }),
        )
        .route(
            "/api/v1/environments/env_1/login-profile",
            get(|| async { Json(canned_login_profile_view()) }),
        )
        .route(
            "/api/v1/environments/env_1/login-profile/capture",
            post(|| async { (StatusCode::CONFLICT, Json(error_body("PROFILE_IN_USE"))) }),
        )
        .route(
            "/api/v1/environments/env_2/login-profile/capture",
            // 按 body 分支：带 fromInstanceId → 从实例捕获结果；无 body → 传统母本 View
            post(|body: Option<Json<serde_json::Value>>| async move {
                match body {
                    Some(Json(v)) if v.get("fromInstanceId").is_some() => {
                        axum::response::IntoResponse::into_response(Json(canned_session_capture_result()))
                    }
                    _ => axum::response::IntoResponse::into_response(Json(canned_login_profile_view())),
                }
            }),
        )
        .route(
            "/api/v1/environments/env_2/login-profile/reset",
            post(|| async { Json(canned_login_profile_view()) }),
        )
        // —— page 控制命令族：正常响应 + 参数透传 echo + 错误样本 ——
        .route(
            "/api/v1/instances/ins_x/page/snap",
            post(|| async {
                Json(json!({
                    "instanceId": "ins_x",
                    "targetId": "TAB9F",
                    "text": "- button \"OK\" @e1\n- textbox \"q\" @e2",
                    "refs_count": 2,
                    "generation": 1,
                    "hoverScan": "skipped",
                    "removedRefs": ["@e9"]
                }))
            }),
        )
        // snap 参数透传（echo 路由）：flags 全集进 body
        .route(
            "/api/v1/instances/ins_pg/page/snap",
            post(|Json(body): Json<serde_json::Value>| async move {
                Json(json!({ "echo": body }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/click",
            post(|| async { Json(json!({ "result": "Clicked @e1 \"OK\" at CSS (100, 50)", "instanceId": "ins_x", "targetId": "TAB9F" })) }),
        )
        .route(
            "/api/v1/instances/ins_x/page/fill",
            post(|| async { Json(json!({ "result": "Filled <INPUT> \"q\" with \"\" (0 chars)", "instanceId": "ins_x", "targetId": "TAB9F" })) }),
        )
        .route(
            "/api/v1/instances/ins_x/page/press",
            post(|| async { Json(json!({ "result": "Pressed Enter", "instanceId": "ins_x", "targetId": "TAB9F", "dialogs_seen": [
                { "tab_id": "TAB9F", "type": "alert", "message": "hi", "handled": "accepted", "sequence": 1 }
            ] })) }),
        )
        .route(
            "/api/v1/instances/ins_x/page/wait",
            post(|| async { Json(json!({ "result": "Waited: .ready is visible (after 120ms, 1 polls)", "instanceId": "ins_x", "targetId": "TAB9F" })) }),
        )
        .route(
            "/api/v1/instances/ins_x/page/dialogs",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({
                    "instanceId": "ins_x",
                    "targetId": "TAB9F",
                    "cursor": 2,
                    "entries": [
                        { "tab_id": "TAB9F", "type": "prompt", "message": "名字？", "handled": "accepted", "sequence": 1, "default_prompt": "Bob" },
                        { "tab_id": "TAB9F", "type": "alert", "message": "m2", "handled": "accepted", "sequence": 2 }
                    ],
                    "meta": { "since": q.get("since"), "tab": q.get("tab") }
                }))
            }),
        )
        // —— page 控制命令族：eval/html/clickxy/loadall/type 正常响应 ——
        .route(
            "/api/v1/instances/ins_x/page/eval",
            post(|| async {
                Json(json!({ "result": "{\n  \"ok\": true\n}", "instanceId": "ins_x", "targetId": "TAB9F" }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/html",
            post(|| async {
                Json(json!({ "html": "<!DOCTYPE html><html></html>", "instanceId": "ins_x", "targetId": "TAB9F" }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/clickxy",
            post(|| async {
                Json(json!({ "result": "Clicked at CSS (150, 130)", "instanceId": "ins_x", "targetId": "TAB9F" }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/loadall",
            post(|| async {
                Json(json!({ "result": "Clicked \".more\" 3 time(s) until it disappeared", "instanceId": "ins_x", "targetId": "TAB9F" }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/type",
            post(|| async {
                Json(json!({ "result": "Typed 5 characters", "instanceId": "ins_x", "targetId": "TAB9F" }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/extract",
            post(|| async {
                Json(json!({
                    "columns": [
                        { "name": "订单号", "source": "header", "path": ["订单号"] },
                        { "name": "金额", "source": "header", "path": ["金额"] },
                    ],
                    "rows": [["A1", "12.5"], [null, "8"]],
                    "coverage": {
                        "datasetComplete": "incomplete", "hiddenRowsOmitted": 1,
                        "truncated": false,
                        "reasons": ["aria-rowcount 100 > 可见行 2（虚拟化未加载完？）"],
                    },
                    "meta": {
                        "format": "html", "caption": null, "headerRows": 1,
                        "rowCount": 2, "columnCount": 2, "cellCount": 4,
                        "spans": [{ "row": 1, "col": 0, "rowspan": 1, "colspan": 1 }],
                        "aria": { "rowCount": 100, "colCount": null },
                        "target": "(auto-discovered)",
                    },
                    "instanceId": "ins_x",
                    "targetId": "TAB9F",
                }))
            }),
        )
        // 参数透传 echo：请求体原样回显（验证 client 拼的 body 形状，同 capture_from 先例）
        .route(
            "/api/v1/instances/ins_pg/page/extract",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/eval",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/html",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/clickxy",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/loadall",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/type",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        // 参数透传 echo：请求体原样回显（验证 client 拼的 body 形状，同 capture_from 先例）
        .route(
            "/api/v1/instances/ins_pg/page/click",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/fill",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/press",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/wait",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        // W-shot：screenshot 透传 echo（full 进 body；与 target 互斥由服务层校验）
        .route(
            "/api/v1/instances/ins_pg/page/screenshot",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        // W-file：下载等待/记录环/上传——echo + 正常样本
        .route(
            "/api/v1/instances/ins_pg/page/download-wait",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/upload",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/download-wait",
            post(|| async {
                Json(json!({
                    "guid": "g-1", "state": "completed", "fileName": "hello.txt",
                    "filePath": "/tmp/p/downloads/hello.txt", "bytes": 1024, "mimeType": null,
                    "verified": true, "matched": true,
                    "instanceId": "ins_x", "targetId": "TAB9F"
                }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/downloads",
            get(|| async {
                Json(json!({
                    "downloads": [
                        { "guid": "g-1", "state": "completed", "fileName": "hello.txt", "bytes": 1024, "matched": true },
                        { "guid": "g-2", "state": "interrupted", "fileName": "big.zip", "bytes": 512, "matched": false }
                    ],
                    "capacity": 20,
                    "instanceId": "ins_x", "targetId": "TAB9F"
                }))
            }),
        )
        .route(
            "/api/v1/instances/ins_x/page/upload",
            post(|| async {
                Json(json!({ "result": "Set file \"a.png\" (3 bytes) on #f", "fileName": "a.png", "bytes": 3,
                    "instanceId": "ins_x", "targetId": "TAB9F" }))
            }),
        )
        // —— intercept（F-G-01）：set 的 body 形状锁（rules 数组 + tab 恒发）；get 正常样本 ——
        .route(
            "/api/v1/instances/ins_pg/page/intercept",
            post(|body: Option<Json<serde_json::Value>>| async move {
                match body.as_ref() {
                    Some(Json(v)) if v.get("rules").is_some_and(|r| r.is_array()) && v.get("tab").is_some() => {
                        axum::response::IntoResponse::into_response(Json(json!({ "result": "intercept active", "rules": v["rules"].as_array().unwrap().len(), "echo": v })))
                    }
                    _ => axum::response::IntoResponse::into_response((
                        StatusCode::BAD_REQUEST,
                        Json(error_body("ECHO_SHAPE_MISMATCH")),
                    ))
                }
            })
            .get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                Json(json!({
                    "rules": [
                        { "id": "r1", "urlPattern": "https://api.foo.com/v1/*", "action": {"type":"mock","status":200},
                          "times": 1, "hits": 1, "remaining": 0, "active": false },
                        { "id": "r2", "urlPattern": "*://*.foo.com/*", "action": {"type":"block"},
                          "times": 0, "hits": 0, "remaining": null, "active": true }
                    ],
                    "journal": [
                        { "requestId": "req-1", "url": "https://a.com/x", "rule": "r1", "outcome": "mocked", "detail": "", "ts": 1 }
                    ],
                    "liveSince": 1700000000000i64,
                    "meta": { "tab": q.get("tab") }
                }))
            }),
        )
        // 错误样本：page 族四类代表映射（404→3 / 409→5 / 422→7 / 504→5 运行时码表）
        .route(
            "/api/v1/instances/err_tab/page/click",
            post(|| async { (StatusCode::NOT_FOUND, Json(error_body("PAGE_TAB_NOT_FOUND"))) }),
        )
        .route(
            "/api/v1/instances/err_stale/page/click",
            post(|| async { (StatusCode::CONFLICT, Json(error_body("PAGE_REF_STALE"))) }),
        )
        .route(
            "/api/v1/instances/err_vis/page/click",
            post(|| async {
                (StatusCode::UNPROCESSABLE_ENTITY, Json(error_body("PAGE_ELEMENT_NOT_VISIBLE")))
            }),
        )
        .route(
            "/api/v1/instances/err_busy/page/click",
            post(|| async {
                (
                    StatusCode::from_u16(504).unwrap(),
                    Json(error_body("PAGE_TOOL_TIMEOUT")),
                )
            }),
        )
        // —— F-J-07：v0.7 新增 18 个 page 方法 + cdp-session 的请求形状锁 ——
        // echo 路由：请求体原样回显（同 ins_pg 先例），每个方法一条断言见
        // page_v07_body_shapes（服务端改字段名时 CI 先红）
        .route(
            "/api/v1/instances/ins_pg/page/hover",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/scroll",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/drag",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/select",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/check",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/tap",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/navigate",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/back",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/forward",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/reload",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/pdf",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/diff",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/diff-shot",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/profiler/start",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/profiler/stop",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/record/start",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/record/stop",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/emulate",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        .route(
            "/api/v1/instances/ins_pg/page/raw",
            post(|body: Option<Json<serde_json::Value>>| async move {
                Json(json!({ "echo": body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null) }))
            }),
        )
        // cdp-session：锁 CdpSessionView 字段名（sessionId/baseUrl/expiresAt）
        .route(
            "/api/v1/instances/ins_pg/cdp/sessions",
            post(|| async {
                Json(json!({ "sessionId": "sess_pg", "baseUrl": "/cdp/sess_pg", "expiresAt": 1700001800000i64 }))
            }),
        )
        // F-J-07 错误路径：非 2xx 且非 JSON（反向代理 502 HTML 页）→ send() Protocol exit 1
        .route(
            "/api/v1/instances/non_json_502",
            get(|| async {
                (
                    StatusCode::BAD_GATEWAY,
                    [("content-type", "text/html")],
                    "<html><body><h1>502 Bad Gateway</h1></body></html>",
                )
            }),
        )
        // F-J-07 错误路径：401 UNAUTHORIZED ErrorBody → exit 10
        .route(
            "/api/v1/instances/unauth",
            get(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(error_body("UNAUTHORIZED")),
                )
            }),
        )
}

/// 启动 fixture server 并阻塞等待其就绪（经 channel 传回实际绑定地址），返回基地址。
/// server 线程常驻到测试进程退出（JoinHandle drop 不会终止线程），多测试共享一个实例。
fn fixture_base_url() -> String {
    use std::sync::mpsc;
    use std::sync::OnceLock;

    static BASE_URL: OnceLock<String> = OnceLock::new();
    BASE_URL
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<String>();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("fixture tokio runtime 构建失败");
                rt.block_on(async move {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("fixture 端口绑定失败");
                    let addr = listener.local_addr().expect("fixture local_addr 失败");
                    tx.send(format!("http://{addr}"))
                        .expect("通知测试主线程失败");
                    axum::serve(listener, fixture_router())
                        .await
                        .expect("fixture server 运行失败");
                });
            });
            // 阻塞至就绪：拿到地址即 server 已可 accept，测试无需 sleep 轮询
            rx.recv().expect("fixture server 启动失败（channel 关闭）")
        })
        .clone()
}

fn test_client() -> AgentClient {
    AgentClient::new(&fixture_base_url()).expect("测试客户端构造失败")
}

// ---------------------------------------------------------------------------
// DTO 反序列化（含 CJK / flatten / rename）
// ---------------------------------------------------------------------------

/// env list：中文名 + flatten 平铺 + 摘要计数
#[test]
fn env_list_decodes_cjk_summary_and_flatten() {
    let list = test_client().env_list().expect("env_list 应成功");
    assert_eq!(list.len(), 1);
    let summary = &list[0];
    // flatten 验证：Environment 字段平铺在顶层（id 来自内层 environment）
    assert_eq!(summary.environment.id, "env_1");
    assert_eq!(summary.environment.name, "测试环境");
    assert_eq!(summary.environment.created_at, 1);
    assert_eq!(summary.running_instances, 1);
    assert_eq!(summary.total_instances, 2);
}

/// env CRUD 面：create / get / patch / stop-all / delete / hosts refresh
#[test]
fn env_crud_and_stop_all_contract() {
    let client = test_client();
    let env = client
        .env_create(EnvHostsInput {
            name: "测试环境",
            kind: Some("remote"),
            url: Some("https://example.com/hosts"),
            text: None,
            icon: None,
            session_capture: Some("first-login"),
            color: Some("g1"),
        })
        .expect("env_create 应成功");
    // fixture 是 canned 契约（不回显 body）：断言点在 DTO 的 Some/null 双向解码，
    // 即 Option<String> 对字符串值与 null 各自正确落位
    assert_eq!(env.id, "env_1");
    assert_eq!(env.name, "测试环境");
    assert_eq!(env.hosts_source_type, Some(HostsSourceType::Remote));
    assert!(env.hosts_local_text.is_none(), "null hostsLocalText → None");
    assert_eq!(
        env.hosts_source_url.as_deref(),
        Some("https://example.com/hosts.txt")
    );
    assert_eq!(env.startup_args.as_deref(), Some("--lang=zh-CN"));
    assert!(env.icon.is_none(), "null 应解码为 None");
    assert!(env.color.is_none(), "null color 应解码为 None（自动派生）");

    // create body 形状锁：三 hosts 字段恒发（None → null 不是缺键），fixture 对缺键返回 400
    client
        .env_create(EnvHostsInput {
            name: "echo",
            kind: None,
            url: None,
            text: None,
            icon: None,
            session_capture: None,
            color: None,
        })
        .expect("三 hosts 字段恒发为 null，fixture 应放行");

    let got = client.env_get("env_1").expect("env_get 应成功");
    assert_eq!(got.id, "env_1");

    // local 源 DTO：多行文本原样解码（含换行）、url 为 null、类型 local
    let local = client.env_get("env_local").expect("env_get local 应成功");
    assert_eq!(local.hosts_source_type, Some(HostsSourceType::Local));
    assert_eq!(
        local.hosts_local_text.as_deref(),
        Some("192.0.2.1  api.example.com\n192.0.2.2  web.example.com")
    );
    assert!(local.hosts_source_url.is_none());

    let patched = client
        .env_patch("env_1", json!({ "name": "改名" }))
        .expect("env_patch 应成功");
    assert_eq!(patched.id, "env_1");

    // hosts refresh：remote → 结果体三字段；local → 400 HOSTS_SOURCE_INVALID（Api 变体透传）
    let refreshed = client.env_hosts_refresh("env_1").expect("refresh 应成功");
    assert_eq!(refreshed.environment_id, "env_1");
    assert_eq!(refreshed.rules, 3);
    assert_eq!(refreshed.updated_instances, vec!["ins_1".to_string()]);
    match client.env_hosts_refresh("env_local").unwrap_err() {
        CliError::Api { status, code, .. } => {
            assert_eq!((status, code.as_str()), (400, "HOSTS_SOURCE_INVALID"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }

    let stopped = client.env_stop_all("env_1").expect("env_stop_all 应成功");
    assert_eq!(stopped, vec!["ins_1".to_string(), "ins_2".to_string()]);

    client.env_delete("env_1").expect("env_delete 应成功");
}

/// instance 全方法面：list / list_by_env / get / create / start / stop / restart /
/// open(tabs) / cdp / delete；name 字段双向解码（Some / null）与 create body 形状、
/// name 引用解析（唯一命中 / 零命中 → 404）
#[test]
fn instance_endpoints_full_surface() {
    let client = test_client();

    let views = client.instance_list().expect("instance_list 应成功");
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].environment_name, "测试环境");
    assert_eq!(views[0].instance.id, "ins_1");
    assert_eq!(
        views[0].instance.name.as_deref(),
        Some("e2e-42"),
        "name 字段解码"
    );
    assert_eq!(views[0].instance.status, InstanceStatus::Running);
    assert_eq!(views[0].instance.cdp_port, Some(9333));
    assert_eq!(views[0].instance.proxy_port, Some(18222), "proxyPort 解码（0.8.0 代理端口）");
    assert_eq!(views[0].instance.color.as_deref(), Some("g5"), "color 覆盖色解码");
    assert_eq!(views[0].instance.pid, Some(4321));

    let by_env = client.instance_list_by_env("env_1").expect("应成功");
    assert_eq!(by_env.len(), 1);
    assert_eq!(by_env[0].environment_id, "env_1");
    assert_eq!(by_env[0].name.as_deref(), Some("e2e-42"));

    let created = client
        .instance_create("env_1", None)
        .expect("instance_create 应成功");
    assert_eq!(created.id, "ins_1");

    // create body 形状：name 键携带入参值（fixture 分支锁形）；
    // None 序列化为 null（服务端 #[serde(default)] 兼容），不是缺键
    let echoed = client
        .instance_create("env_pg", Some("e2e-42"))
        .expect("create body 应携带 name=e2e-42");
    assert_eq!(echoed.name.as_deref(), Some("e2e-42"));
    let err = client.instance_create("env_pg", None).unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (400, "ECHO_NAME_MISMATCH"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }

    let got = client.instance_get("ins_1").expect("instance_get 应成功");
    assert_eq!(got.profile_dir, "/tmp/chrome-host/env_1/ins_1");
    assert_eq!(got.color.as_deref(), Some("g5"));

    // PATCH /instances/{id}/color：Some 覆盖与原样落位；None 序列化为 null（回继承）
    let colored = client
        .instance_set_color("ins_1", Some("g5"))
        .expect("instance_set_color 应成功");
    assert_eq!(colored.color.as_deref(), Some("g5"));
    let inherited = client
        .instance_set_color("ins_1", None)
        .expect("instance_set_color null 应成功");
    assert!(inherited.color.is_none(), "null 回继承环境色");

    // —— 代理套组：PATCH /instances/{id} 的 proxySetId 形状（null 显式发、不缺键）；响应 {instance, proxySetApplied} ——
    let bound = client
        .instance_set_proxy_set("ins_1", Some("ps_1"))
        .expect("instance_set_proxy_set Some 应成功");
    assert_eq!(bound.instance.proxy_set_id.as_deref(), Some("ps_1"), "响应回写绑定");
    assert_eq!(bound.proxy_set_applied, model::ProxySetApplied::NeedsRestart, "三态披露原样解出");
    let unbound = client
        .instance_set_proxy_set("ins_1", None)
        .expect("instance_set_proxy_set None 应成功（body 发 null 而非缺键）");
    assert!(unbound.instance.proxy_set_id.is_none(), "null 解绑");

    for status in [
        client.instance_start("ins_1").expect("start 应成功"),
        client.instance_stop("ins_1").expect("stop 应成功"),
        client.instance_restart("ins_1").expect("restart 应成功"),
    ] {
        assert_eq!(status.id, "ins_1");
        assert_eq!(status.status, InstanceStatus::Running);
    }

    let target = client
        .instance_open("ins_1", "https://example.com/")
        .expect("instance_open 应成功");
    assert_eq!(target.id, "tab_1");
    assert_eq!(target.target_type, "page"); // `type` 字段的显式 rename 契约
    assert_eq!(target.title, "标题页");
    assert_eq!(target.url, "https://example.com/");

    let endpoint = client.instance_cdp("ins_1").expect("instance_cdp 应成功");
    assert_eq!(endpoint.instance_id, "ins_1");
    assert_eq!(endpoint.port, 9333);
    assert_eq!(endpoint.web_socket_url, None);

    client
        .instance_delete("ins_1")
        .expect("instance_delete 应成功");
}

/// name 引用解析（CLI 层）：唯一命中 → id；零命中 → 404 INSTANCE_NOT_FOUND；
/// ins_ 前缀零额外请求直达。fixture 全量列表仅 1 个实例（name=e2e-42），
/// 多命中消歧路径由 cli/instance.rs 的 match_by_name 纯函数单测覆盖。
#[test]
fn instance_ref_resolution_by_name() {
    let client = test_client();

    // name 唯一命中 → 解析为 ins_1（内部走 GET /api/v1/instances）
    let resolved =
        cli::instance::resolve_instance_ref(&client, "e2e-42").expect("name 唯一命中应解析成功");
    assert_eq!(resolved, "ins_1");

    // 零命中 → 404 INSTANCE_NOT_FOUND（exit 3，与服务端 id 语义同构）
    let err = cli::instance::resolve_instance_ref(&client, "不存在的名字").unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 404);
            assert_eq!(code, "INSTANCE_NOT_FOUND");
        }
        other => panic!("零命中应为 Api 404，实际 {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 3);
}

/// extension 全方法面：list / get / register / set_enabled / delete；
/// 重点验证 `type` 字段（服务端显式 rename，非 camelCase 的 extensionType）
#[test]
fn extension_endpoints_and_type_rename() {
    let client = test_client();

    let list = client.extension_list().expect("extension_list 应成功");
    assert_eq!(list.len(), 1);
    let ext = &list[0];
    assert_eq!(ext.name, "用户脚本助手");
    assert_eq!(ext.extension_type, ExtensionType::User);
    assert_eq!(ext.status, ExtensionStatus::Ready);
    assert_eq!(ext.manifest_version, Some(3));
    assert!(ext.enabled);

    let got = client.extension_get("ext_user").expect("应成功");
    assert_eq!(got.id, "ext_user");

    let registered = client
        .extension_register("/tmp/extensions/user-helper")
        .expect("extension_register 应成功");
    assert_eq!(registered.id, "ext_user");

    let toggled = client
        .extension_set_enabled("ext_user", false)
        .expect("应成功");
    assert_eq!(toggled.id, "ext_user");

    client
        .extension_delete("ext_user")
        .expect("extension_delete 应成功");
}

/// extension config：GET 往返（含 environmentId query 路径）、PUT 成功、
/// 400 EXTENSION_CONFIG_INVALID 错误解包与 exit 映射（未知 400 码 → VALIDATION 兜底）
#[test]
fn extension_config_endpoints_roundtrip_and_error() {
    let client = test_client();

    let resp = client
        .extension_config_get("ext_cfg", None)
        .expect("全局默认配置读取应成功");
    assert_eq!(resp["environmentId"], serde_json::json!(null));
    assert_eq!(resp["config"]["block"][0], "a.com");

    let resp = client
        .extension_config_get("ext_cfg", Some("env_1"))
        .expect("per-env 配置读取应成功");
    assert_eq!(resp["environmentId"], "env_1");

    let config = serde_json::json!({"block": ["*.google-analytics.com"]});
    let ok = client
        .extension_config_set("ext_cfg", None, &config)
        .expect("写入应成功");
    assert_eq!(ok["ok"], true);

    let err = client
        .extension_config_set("ext_bad", None, &serde_json::json!({"block": [42]}))
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 400);
            assert_eq!(code, "EXTENSION_CONFIG_INVALID");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(
        exit::from_cli_error(&err).as_u8(),
        7,
        "400 未特判码 EXTENSION_CONFIG_INVALID → VALIDATION 兜底 exit 7"
    );
}

/// network 面：bodyState/bodyReason 字段解码（v0.6+ 契约）+ body 分页读端点
/// （query 透传 echo）+ 两类错误码的 exit 映射（404→3 / 409→5）
#[test]
fn network_body_state_and_paged_read_contract() {
    let client = test_client();

    // 环条目携带 bodyState；unavailable 必带 bodyReason，available 无该键
    let resp = client
        .instance_network("ins_x", false, None, None)
        .expect("network 应成功");
    let entries = resp["entries"].as_array().unwrap();
    assert_eq!(entries[0]["bodyState"], "available");
    assert!(entries[0].get("bodyReason").is_none());
    assert_eq!(entries[1]["bodyState"], "unavailable");
    assert_eq!(entries[1]["bodyReason"], "mime");
    assert_eq!(resp["meta"]["scope"], "completed", "meta 契约不变");

    // 分页读：offset/limit 透传（echo 验证），响应形状解码
    let body = client
        .instance_network_body("ins_x", "r1", Some(7), Some(14))
        .expect("body 读应成功");
    assert_eq!(body["bodyState"], "partial");
    assert_eq!(body["body"], "{\"data\":[1,2]}");
    assert_eq!(body["offset"], 7, "offset 透传");
    assert_eq!(body["limit"], 14, "limit 透传");
    assert_eq!(body["totalLength"], 4096);
    assert_eq!(body["truncated"], true);

    // 404：requestId 不在环 → exit 3
    let err = client
        .instance_network_body("ins_x", "r_gone", None, None)
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (404, "NETWORK_BODY_NOT_FOUND"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 3);

    // 409：bodyState 不可读 → exit 5
    let err = client
        .instance_network_body("ins_x", "r_mime", None, None)
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (409, "NETWORK_BODY_UNAVAILABLE"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 5);
}

/// 常驻诊断（M6）四方法面：console/network 环解包（含 query 透传）、
/// screenshot 的 base64+PNG 魔数解码链、har 文档解包、409 → exit 5、
/// page 族的 tab 过滤参数透传（echo 路由验证服务端确实收到 tab）
#[test]
fn resident_diagnostics_endpoints() {
    let client = test_client();

    let console = client
        .instance_console("ins_x", Some("error"), None, Some(10))
        .expect("console 应成功");
    assert_eq!(console["entries"].as_array().unwrap().len(), 2);

    let network = client
        .instance_network("ins_x", true, None, None)
        .expect("network 应成功");
    assert_eq!(network["entries"][0]["status"], 404);

    // tab 参数由 client 原样拼入 query（echo 路由回显为 meta.filteredByTab）
    let console = client
        .instance_console("ins_tab", None, Some("tab-9f"), None)
        .expect("console tab 透传应成功");
    assert_eq!(console["meta"]["filteredByTab"], "tab-9f");
    assert_eq!(console["meta"]["tabFilterUnavailable"], false);

    let network = client
        .instance_network("ins_tab", false, Some("tab-9f"), None)
        .expect("network tab 透传应成功");
    assert_eq!(network["meta"]["filteredByTab"], "tab-9f");

    let shot = client
        .instance_screenshot("ins_x")
        .expect("screenshot 应成功");
    assert_eq!(shot["format"], "png");
    // 客户端解码链（base64 + PNG 魔数）由截图命令内部使用，此处至少验 base64 可解
    let data = shot["data"].as_str().unwrap();
    assert!(data.len() > 40, "非空截图数据");

    let har = client.instance_har("ins_x").expect("har 应成功");
    assert_eq!(har["log"]["version"], "1.2");
    assert_eq!(har["log"]["entries"].as_array().unwrap().len(), 1);

    let err = client
        .instance_console("err_409_diag", None, None, None)
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 409);
            assert_eq!(code, "DIAGNOSTICS_UNAVAILABLE");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 5);
}

/// 绘制/导航里程碑水位（接替 page-diagnostics 的 LCP/FCP）：响应形状解码
/// （整数 ms 键 + meta 证据边界含 unreadable）、无 page 会话 = tabs 空数组且 meta.live 如实、
/// tab 透传（echo 路由验证服务端确实收到 tab）、409 DIAGNOSTICS_UNAVAILABLE → exit 5
#[test]
fn performance_metrics_endpoint() {
    let client = test_client();

    let resp = client
        .instance_metrics("ins_x", None)
        .expect("metrics 应成功");
    // 按 tab 分组：tabs 数组，每项 targetId/targetUrl/metrics
    let tabs = resp["tabs"].as_array().expect("tabs 应为数组");
    assert_eq!(tabs.len(), 2, "两个页面 session 各一项");
    assert_eq!(tabs[0]["targetId"], "tab_a");
    assert_eq!(tabs[0]["targetUrl"], "https://a.example/");
    let m = &tabs[0]["metrics"];
    assert_eq!(m["FirstContentfulPaint"], 120);
    assert_eq!(m["LargestContentfulPaint"], 732);
    assert_eq!(m["DomContentLoadedEventEnd"], 320);
    assert_eq!(m["LoadEventEnd"], 500);
    assert_eq!(tabs[1]["targetId"], "tab_b");
    assert_eq!(tabs[1]["metrics"]["LargestContentfulPaint"], 900, "tab 间不串值");
    assert!(
        tabs[1]["metrics"].get("DomContentLoadedEventEnd").is_none(),
        "未发生的键不脑补"
    );
    assert_eq!(resp["meta"]["live"], true);
    assert_eq!(resp["meta"]["unreadable"], 1, "读取失败的会话数诚实透出");
    assert!(resp["meta"]["since"].as_i64().is_some());

    // tab 由 client 原样拼入 query（echo 回显为 meta.filteredByTab）
    let resp = client
        .instance_metrics("ins_tab", Some("tab-9f"))
        .expect("metrics tab 透传应成功");
    assert_eq!(resp["meta"]["filteredByTab"], "tab-9f");
    assert!(
        resp["tabs"].as_array().map(|a| a.is_empty()).unwrap_or(false),
        "无快照 = 空数组而非缺键/空对象（防误读为全 0）"
    );
    assert_eq!(resp["meta"]["live"], false, "非活采集必须如实声明");

    // 不带 tab：无 query 串（URL 不带尾 ?）
    let resp = client
        .instance_metrics("ins_tab", None)
        .expect("无 tab 应成功");
    assert_eq!(resp["meta"]["filteredByTab"], "", "未请求 tab 则 echo 为空");

    let err = client.instance_metrics("err_409_diag", None).unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (409, "DIAGNOSTICS_UNAVAILABLE"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 5, "409 → RUNTIME exit 5");
}

/// runtime + health：KernelStatus（系统 Chrome 定位结果四键）/ HealthReport（checks + counts）
#[test]
fn kernel_status_and_health_decode() {
    let client = test_client();

    let kernel = client.kernel_status().expect("kernel_status 应成功");
    assert!(kernel.found);
    assert_eq!(kernel.version.as_deref(), Some("142.0.7444.60"));
    assert_eq!(kernel.path.as_deref(), Some("/usr/bin/google-chrome"));
    assert_eq!(kernel.source.as_deref(), Some("detected"));

    let report = client.health().expect("health 应成功");
    assert!(report.ok);
    assert_eq!(report.version, "0.0.0-test");
    assert_eq!(report.checks.len(), 2);
    assert_eq!(report.checks[0].name, "kernel");
    assert!(report.checks[0].suggestion.is_none());
    assert_eq!(report.counts.environments, 1);
    assert_eq!(report.counts.instances, 2);
    assert_eq!(report.counts.running, 1);
    assert_eq!(report.counts.extensions, 1);
    // F-J-07：fixture 无 hostId/dataDir（旧服务端形态）→ serde default 得 None，
    // diag::same_host 据此落 None（不做同机判定），不得因缺键而反序列化失败
    assert!(report.host_id.is_none(), "无 hostId 应为 None");
    assert!(report.data_dir.is_none(), "无 dataDir 应为 None");
}

// ---------------------------------------------------------------------------
// 扩展方法面：instance 轻量轮询/标签页自动化/activity/env status/
// settings/login-profile
// ---------------------------------------------------------------------------

/// instance 扩展面：status 精简视图 / tabs（正常 + 空数组）/ navigate / focus + 409
#[test]
fn instance_status_tabs_navigate_focus_contract() {
    let client = test_client();

    // 精简视图：与全量 Instance 的字段分工（轻量轮询 vs 完整详情）
    let status = client
        .instance_status("ins_x")
        .expect("instance_status 应成功");
    assert_eq!(status.id, "ins_x");
    assert_eq!(status.status, InstanceStatus::Running);
    assert_eq!(status.pid, Some(123));
    assert_eq!(status.cdp_port, Some(9333));
    assert_eq!(status.browser_version.as_deref(), Some("131.0.6778.204"));
    assert_eq!(status.color, None, "null color 解码为 None（继承环境色）");

    // tabs 正常数组
    let tabs = client.instance_tabs("ins_x").expect("instance_tabs 应成功");
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].id, "tab_1");
    assert_eq!(tabs[0].target_type, "page");

    // tabs 空数组：显式覆盖 Vec<T> 对 [] 的解码
    let empty = client.instance_tabs("ins_none").expect("空 tabs 应成功");
    assert!(empty.is_empty());

    // navigate：body serde key 是 tabId（服务端 NavigateBody 显式 rename）
    let navigated = client
        .instance_navigate("ins_1", "tab_1", "https://example.com/next")
        .expect("instance_navigate 应成功");
    assert_eq!(navigated.id, "tab_1");
    assert_eq!(navigated.url, "https://example.com/");

    // focus：返回全量 Instance
    let focused = client
        .instance_focus("ins_1")
        .expect("instance_focus 应成功");
    assert_eq!(focused.id, "ins_1");
    assert_eq!(focused.profile_dir, "/tmp/chrome-host/env_1/ins_1");

    // focus 对未运行实例 → 409 INSTANCE_NOT_RUNNING → exit 5
    let err = client.instance_focus("err_409").unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 409);
            assert_eq!(code, "INSTANCE_NOT_RUNNING");
        }
        other => panic!("focus 409 应解包为 CliError::Api，实际 {other:?}"),
    }
    assert_eq!(
        exit::from_cli_error(&err).as_u8(),
        5,
        "409 运行时冲突 → exit 5"
    );
}

/// env activity（含 null 可空字段一例）+ env status 计数视图
#[test]
fn env_activity_and_status_contract() {
    let client = test_client();

    let events = client
        .env_activity("env_1", 2)
        .expect("env_activity 应成功");
    assert_eq!(events.len(), 2);
    // 有值一例：可空字段落位
    assert_eq!(events[0].ts, 1_700_000_000_000);
    assert_eq!(events[0].event, "instance.started");
    assert_eq!(events[0].environment_id.as_deref(), Some("env_1"));
    assert_eq!(events[0].target_id.as_deref(), Some("tab_1"));
    // null 一例：Option 双向解码（孤儿事件）
    assert_eq!(events[1].level, "warn");
    assert!(events[1].environment_id.is_none(), "null 应解码为 None");
    assert!(events[1].target_id.is_none(), "null 应解码为 None");

    let status = client.env_status("env_1").expect("env_status 应成功");
    assert_eq!(status.environment_id, "env_1");
    assert_eq!(status.instances.total, 2);
    assert_eq!(status.instances.running, 1);
    assert_eq!(status.instances.starting, 0);
    assert_eq!(status.instances.stopped, 1);
    assert_eq!(status.instances.error, 0);
}

/// instance extensions：GET 视图解码（configured / extensionIds / 每项 selected+locked 语义）、
/// PATCH body 形状锁（extensionIds 恒发：[] / 列表 / null 三态）、未知 id 400 → exit 7、
/// 实例不存在 404 → exit 3；命令层经 clap 解析 → run：读三态渲染、set 三种模式、
/// --reset/--none/--extension-id 互斥与缺失 → Local → exit 2（fixture 对 ins_1 的 PATCH 恒成功，
/// 能拿到 Err 即证明没走到网络）。
#[test]
fn instance_extensions_view_and_set_contract() {
    let client = test_client();

    // —— GET：未配置态（extensionIds=null，user 按库默认 enabled 生效）——
    let view = client
        .instance_extensions("ins_1")
        .expect("instance_extensions 应成功");
    assert_eq!(view.instance_id, "ins_1");
    assert!(!view.configured);
    assert!(view.extension_ids.is_none(), "未配置 → extensionIds 解码为 None");
    assert_eq!(view.extensions.len(), 3);
    let by = |id: &str| view.extensions.iter().find(|e| e.id == id).expect("fixture 项存在");
    let sys = by("ext_sys");
    assert!(sys.selected && sys.locked, "system 恒 selected+locked");
    let on = by("ext_user");
    assert!(on.selected && !on.locked, "未配置：enabled 的用户扩展按默认启用生效");
    let off = by("ext_off");
    assert!(!off.selected && !off.locked, "未配置：disabled 的用户扩展不生效");

    // —— PATCH body 形状锁 ——
    let empty: Vec<String> = vec![];
    let cleared = client
        .instance_set_extensions("ins_1", Some(empty.as_slice()))
        .expect("[] 应成功");
    assert!(cleared.configured, "[] 是明确配置（非 None）");
    assert_eq!(cleared.extension_ids, Some(Vec::new()), "[] 原样回显");
    let ids = vec!["ext_user".to_string()];
    let listed = client
        .instance_set_extensions("ins_1", Some(ids.as_slice()))
        .expect("列表应成功");
    assert!(listed.configured);
    assert_eq!(listed.extension_ids, Some(ids.clone()));
    assert!(
        !listed
            .extensions
            .iter()
            .find(|e| e.id == "ext_off")
            .expect("fixture 项存在")
            .selected,
        "未列入的用户扩展不生效"
    );
    let reset = client
        .instance_set_extensions("ins_1", None)
        .expect("None 应成功（body 为 extensionIds: null，不是缺键）");
    assert!(!reset.configured, "null = 重置为未配置");
    assert!(reset.extension_ids.is_none());

    // —— 错误映射 ——
    let err = client
        .instance_set_extensions("ins_bad", Some(ids.as_slice()))
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 400);
            assert_eq!(code, "INVALID_REQUEST");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 7, "未知扩展 id 400 → exit 7");
    let err = client.instance_extensions("ins_gone").unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 404);
            assert_eq!(code, "INSTANCE_NOT_FOUND");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 3, "实例不存在 → exit 3");

    // —— 命令层：clap 解析 → run（输出走 OutputCtx，测试只断言退出码与错误形状）——
    let base = fixture_base_url();
    let globals = |json: bool, quiet: bool| cli::GlobalArgs {
        json,
        quiet,
        verbose: false,
        no_color: false,
        auto_start: false,
        yes: false,
        api_url: Some(base.clone()),
        token: None,
    };
    let parse = |args: &[&str]| -> cli::instance::InstanceCommands {
        match <cli::Cli as clap::Parser>::try_parse_from(args)
            .expect("clap 应解析成功")
            .command
            .expect("应有子命令")
        {
            cli::Commands::Instance { command } => command,
            other => panic!("应为 instance 子命令: {other:?}"),
        }
    };
    let read = || parse(&["chrome-host", "instance", "extensions", "ins_1"]);
    for (json, quiet) in [(false, false), (true, false), (false, true)] {
        cli::instance::run(&read(), &globals(json, quiet), &client)
            .expect("读三态（table/json/quiet）均应成功");
    }
    for set in [
        vec!["chrome-host", "instance", "extensions", "set", "ins_1", "--extension-id", "ext_user"],
        vec!["chrome-host", "instance", "extensions", "set", "ins_1", "--none"],
        vec!["chrome-host", "instance", "extensions", "set", "ins_1", "--reset"],
    ] {
        cli::instance::run(&parse(&set), &globals(false, false), &client)
            .expect("set 三种模式均应成功");
    }
    for bad in [
        vec!["chrome-host", "instance", "extensions", "set", "ins_1", "--reset", "--none"],
        vec!["chrome-host", "instance", "extensions", "set", "ins_1", "--reset", "--extension-id", "ext_user"],
        vec!["chrome-host", "instance", "extensions", "set", "ins_1", "--none", "--extension-id", "ext_user"],
        vec!["chrome-host", "instance", "extensions", "set", "ins_1"],
    ] {
        let err = cli::instance::run(&parse(&bad), &globals(false, false), &client)
            .expect_err("互斥 / 缺失模式必须在本地拒绝");
        assert!(matches!(err, CliError::Local(_)), "应为 Local: {err:?}");
        assert_eq!(exit::from_cli_error(&err).as_u8(), 2, "参数错误 → exit 2");
    }
    let err = cli::instance::run(
        &parse(&[
            "chrome-host",
            "instance",
            "extensions",
            "set",
            "ins_bad",
            "--extension-id",
            "ext_missing",
        ]),
        &globals(false, false),
        &client,
    )
    .expect_err("未知扩展 id 应失败");
    assert_eq!(exit::from_cli_error(&err).as_u8(), 7, "服务端 400 → exit 7");

    // 三态内容（纯函数）：quiet = extensionIds 逐行 / 未配置输出 all；table 带状态行与 SELECTED/LOCKED 列；
    // json 原样
    let quiet = cli::output::OutputCtx { json: false, quiet: true };
    let json_mode = cli::output::OutputCtx { json: true, quiet: false };
    let table = cli::output::OutputCtx { json: false, quiet: false };
    match cli::instance::extensions_out(&view, &quiet) {
        cli::output::PageOut::Quiet(s) => assert_eq!(s, "all"),
        other => panic!("{other:?}"),
    }
    match cli::instance::extensions_out(&listed, &quiet) {
        cli::output::PageOut::Quiet(s) => assert_eq!(s, "ext_user"),
        other => panic!("{other:?}"),
    }
    match cli::instance::extensions_out(&cleared, &quiet) {
        cli::output::PageOut::Quiet(s) => assert!(s.is_empty(), "[] 无输出"),
        other => panic!("{other:?}"),
    }
    match cli::instance::extensions_out(&view, &table) {
        cli::output::PageOut::Text(t) => {
            assert!(t.starts_with("configured: false"), "{t}");
            assert!(t.contains("ext_sys") && t.contains("SELECTED") && t.contains("LOCKED"), "{t}");
        }
        other => panic!("{other:?}"),
    }
    match cli::instance::extensions_out(&listed, &table) {
        cli::output::PageOut::Text(t) => assert!(t.starts_with("configured: true；extensionIds: ext_user"), "{t}"),
        other => panic!("{other:?}"),
    }
    match cli::instance::extensions_out(&view, &json_mode) {
        cli::output::PageOut::Json(v) => assert_eq!(v["instanceId"], "ins_1"),
        other => panic!("{other:?}"),
    }
}

/// settings GET + PUT（body 由调用方组装的透传契约，服务端是唯一校验源）
#[test]
fn settings_get_and_update_contract() {
    let client = test_client();

    let view = client.settings_get().expect("settings_get 应成功");
    assert!(!view.developer_mode);
    assert_eq!(view.env_label_position, "top-left");
    assert_eq!(view.default_start_url, "https://example.com/");
    // 0.8.0 新增字段：服务端未返回时 serde default 兜底为空（不破 decode）
    assert_eq!(view.chrome_path, "");
    assert_eq!(view.upstream_proxy, "");
    // 实例主题色 / 远程 hosts 启动策略：原样解码（fixture 给的是非默认值，证明不是 default 兜底）
    assert_eq!(view.instance_theme_color, "on");
    assert_eq!(view.hosts_startup_policy, "fallback-cache");
    // 旧版应用无这两个字段：serde default 兜底为 on / strict（CLI 兼容不破）
    let legacy: model::AppSettingsView = serde_json::from_value(json!({
        "developerMode": false, "envLabelPosition": "top-left", "defaultStartUrl": "https://example.com/"
    }))
    .expect("旧版 settings 形状应可解码");
    assert_eq!(legacy.instance_theme_color, "on");
    assert_eq!(legacy.hosts_startup_policy, "strict");

    // PUT body 由命令层组装，client 层只透传（fixture 是 canned 契约，不回显 body）
    let updated = client
        .settings_update(json!({ "defaultStartUrl": "https://example.net/" }))
        .expect("settings_update 应成功");
    assert_eq!(updated.default_start_url, "https://example.com/");
}

/// login-profile 全方法面：list(Row) / get(View) / launch / capture / reset + 409
#[test]
fn session_endpoints_contract() {
    let client = test_client();

    // 状态：policy/generation/历史代（新 → 旧），可空 sourceInstanceId=null 兜底
    let s = client
        .session_status("env_1")
        .expect("session_status 应成功");
    assert_eq!(s.policy, "first-login");
    assert_eq!(s.generation, 3);
    assert_eq!(s.cookie_count, 12);
    assert_eq!(s.source_instance_id.as_deref(), Some("ins_9"));
    assert_eq!(s.history.len(), 2);
    assert_eq!(s.history[0].generation, 2);
    assert!(s.history[1].source_instance_id.is_none());

    // 回滚：响应仍是 SessionStatus
    let restored = client.session_restore("env_1", 2).expect("restore 应成功");
    assert_eq!(restored.environment_id, "env_1");

    // 从实例捕获：独立响应形状（environmentId/instanceId/generation/cookieCount）
    let cap = client
        .login_profile_capture_from("env_2", "ins_7")
        .expect("capture_from 应成功");
    assert_eq!(cap.instance_id, "ins_7");
    assert_eq!(cap.generation, 4);
    assert_eq!(cap.cookie_count, 15);
}

#[test]
fn login_profile_endpoints_contract() {
    let client = test_client();

    // 列表 Row：含环境名、无 cdpPort 字段、lastCapturedAt=null（从未捕获）
    let rows = client
        .login_profile_list()
        .expect("login_profile_list 应成功");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].environment_id, "env_2");
    assert_eq!(rows[0].environment_name, "第二环境");
    assert_eq!(rows[0].status, LoginProfileStatus::NotConfigured);
    assert_eq!(rows[0].snapshot_version, 0);
    assert!(rows[0].last_captured_at.is_none());

    // 单环境 View（0.3.0 起 browserRunning/cdpPort 随 launch 移除而删除）
    let view = client.login_profile_get("env_1").expect("应成功");
    assert_eq!(view.status, LoginProfileStatus::Ready);
    assert_eq!(view.snapshot_version, 3);
    assert_eq!(view.instances_using, 1);
    assert_eq!(view.last_captured_at, Some(1_700_000_000_000));

    // 两个动作统一回 View（fixture 是 canned 契约，不回显请求语境）
    for view in [
        client
            .login_profile_capture("env_2")
            .expect("capture 应成功"),
        client.login_profile_reset("env_2").expect("reset 应成功"),
    ] {
        assert_eq!(view.id, "env_1");
        assert_eq!(view.status, LoginProfileStatus::Ready);
    }

    // capture 对「登录浏览器运行中」环境 → 409 PROFILE_IN_USE → exit 5
    // （该码有多个子场景，服务端 message 原样透传是命令层义务；client 层只保证解包）
    let err = client.login_profile_capture("env_1").unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 409);
            assert_eq!(code, "PROFILE_IN_USE");
        }
        other => panic!("capture 409 应解包为 CliError::Api，实际 {other:?}"),
    }
    assert_eq!(
        exit::from_cli_error(&err).as_u8(),
        5,
        "409 运行时冲突 → exit 5"
    );
}

/// LoginProfileStatus 的 snake_case 四值 + 未知值 #[serde(other)] 兜底回归
#[test]
fn login_profile_status_snake_case_and_unknown_fallback() {
    for (raw, expected) in [
        ("not_configured", LoginProfileStatus::NotConfigured),
        ("ready", LoginProfileStatus::Ready),
        ("capturing", LoginProfileStatus::Capturing),
        ("error", LoginProfileStatus::Error),
    ] {
        let decoded: LoginProfileStatus =
            serde_json::from_value(json!(raw)).expect("snake_case 值应可解码");
        assert_eq!(decoded, expected, "值 {raw} 应解码为 {expected:?}");
    }
    // 未知值兜底：服务端新增状态时旧 CLI 反序列化为 Unknown 而不是报错
    let unknown: LoginProfileStatus =
        serde_json::from_value(json!("migrating")).expect("未知值应落入兜底变体");
    assert_eq!(unknown, LoginProfileStatus::Unknown);
}

/// kernel/status 未找到形态：path/version/source 三键 null 必须可解码（Option 契约），
/// found=false 不是进程错误
#[test]
fn kernel_status_not_found_decodes_with_nulls() {
    let kernel: KernelStatus = serde_json::from_value(json!({
        "found": false, "path": null, "version": null, "source": null
    }))
    .expect("未找到形态应可解码");
    assert!(!kernel.found);
    assert!(kernel.path.is_none() && kernel.version.is_none() && kernel.source.is_none());
}

/// page 控制命令族全方法面：正常响应解包、请求体/query 透传
/// （echo 路由验证服务端确实收到 tab/target/value/key/timeout/since）、
/// 四类代表错误码的 exit 映射（404→3 / 409→5 / 422→7 / 504→5 运行时码表）
#[test]
fn page_endpoints_contract() {
    let client = test_client();

    // snap：文本树 + 引用计数 + 代次（@eN 操作循环的起点）+ removedRefs
    let snap = client
        .page_snap("ins_x", None, &SnapFlags::default())
        .expect("snap 应成功");
    assert_eq!(snap["targetId"], "TAB9F");
    assert_eq!(snap["refs_count"], 2);
    assert_eq!(snap["generation"], 1);
    assert!(snap["text"]
        .as_str()
        .unwrap()
        .contains("- button \"OK\" @e1"));
    assert_eq!(snap["removedRefs"], json!(["@e9"]));

    // snap flags 透传（全开形态：-c -i -d 3 -u -s "#main"）
    let echo = client
        .page_snap(
            "ins_pg",
            Some("TAB"),
            &SnapFlags {
                compact: true,
                interactive: true,
                depth: Some(3),
                urls: true,
                selector: Some("#main"),
            },
        )
        .expect("snap echo 应成功");
    assert_eq!(
        echo["echo"],
        json!({
            "tab": "TAB",
            "compact": true,
            "interactive": true,
            "depth": 3,
            "urls": true,
            "selector": "#main",
        })
    );

    // click：result 行 + 参数透传（target 与显式 tab 均进 body）
    let click = client
        .page_click("ins_x", "@e1", false, false, Some("TAB9F"))
        .expect("click 应成功");
    assert_eq!(click["result"], "Clicked @e1 \"OK\" at CSS (100, 50)");
    let echo = client
        .page_click("ins_pg", "#save", false, false, Some("TAB"))
        .expect("click echo 应成功");
    assert_eq!(echo["echo"]["target"], "#save");
    assert_eq!(echo["echo"]["tab"], "TAB");

    // fill：空串 value 必须原样透传（空串 = 仅清空的服务端语义）
    let echo = client
        .page_fill("ins_pg", "#q", "", None)
        .expect("fill echo 应成功");
    assert_eq!(echo["echo"]["target"], "#q");
    assert_eq!(echo["echo"]["value"], "");
    assert_eq!(
        echo["echo"]["tab"],
        serde_json::json!(null),
        "缺省 tab 序列化为 null 而非省略"
    );

    // press：key + 可选 target；wait：selector/state/timeout（时长字符串原样透传）
    let echo = client
        .page_press("ins_pg", "Control+A", Some("@e2"), Some("TAB"))
        .expect("press echo 应成功");
    assert_eq!(echo["echo"]["key"], "Control+A");
    assert_eq!(echo["echo"]["target"], "@e2");
    let echo = client
        .page_wait("ins_pg", ".ready", Some("visible"), Some("10s"), None)
        .expect("wait echo 应成功");
    assert_eq!(echo["echo"]["selector"], ".ready");
    assert_eq!(echo["echo"]["state"], "visible");
    assert_eq!(echo["echo"]["timeout"], "10s");

    // press 正常路径：dialogs_seen 附在成功响应（snake_case 条目，同 dialogs 端点）
    let press = client
        .page_press("ins_x", "Enter", None, None)
        .expect("应成功");
    assert_eq!(press["result"], "Pressed Enter");
    assert_eq!(press["dialogs_seen"][0]["type"], "alert");

    // wait 正常路径：人性化结果串
    let wait = client
        .page_wait("ins_x", ".ready", None, None, None)
        .expect("wait 应成功");
    assert!(wait["result"].as_str().unwrap().contains("is visible"));

    // dialogs：cursor/entries + query 透传（tab/since，同 console 的 meta echo 先例）
    let dialogs = client
        .page_dialogs("ins_x", Some("TAB9F"), Some(1))
        .expect("dialogs 应成功");
    assert_eq!(dialogs["cursor"], 2);
    let entries = dialogs["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["type"], "prompt");
    assert_eq!(entries[0]["default_prompt"], "Bob");
    assert_eq!(entries[1]["sequence"], 2);
    assert_eq!(dialogs["meta"]["tab"], "TAB9F");
    assert_eq!(dialogs["meta"]["since"], "1");

    // eval/html/clickxy/loadall/type 五件 —— 正常响应 + 透传 body 形状
    // （maxClicks 为首个多词 body 键，camelCase 对齐 tabId/failedOnly 先例）
    let eval = client
        .page_eval("ins_x", "({ok:true})", None)
        .expect("eval 应成功");
    assert_eq!(eval["result"], "{\n  \"ok\": true\n}");
    let html = client.page_html("ins_x", None, None).expect("html 应成功");
    assert_eq!(html["html"], "<!DOCTYPE html><html></html>");
    let clickxy = client
        .page_clickxy("ins_x", 150.0, 130.0, None)
        .expect("clickxy 应成功");
    assert_eq!(clickxy["result"], "Clicked at CSS (150, 130)");
    let loadall = client
        .page_loadall("ins_x", ".more", None, None, None)
        .expect("loadall 应成功");
    assert_eq!(
        loadall["result"],
        "Clicked \".more\" 3 time(s) until it disappeared"
    );
    let typed = client
        .page_type("ins_x", "hello", None)
        .expect("type 应成功");
    assert_eq!(typed["result"], "Typed 5 characters");

    // extract：{ columns, rows, coverage, meta } 原样透传（null 单元格保留）
    let extract = client
        .page_extract("ins_x", None, None)
        .expect("extract 应成功");
    assert_eq!(extract["targetId"], "TAB9F");
    assert_eq!(extract["columns"][0]["name"], "订单号");
    assert_eq!(
        extract["rows"][1][0],
        serde_json::json!(null),
        "null 保留（被合并覆盖）"
    );
    assert_eq!(extract["coverage"]["datasetComplete"], "incomplete");
    assert_eq!(extract["meta"]["spans"][0]["row"], 1);
    let echo = client
        .page_extract("ins_pg", Some("@e3"), Some("TAB"))
        .expect("extract echo 应成功");
    assert_eq!(echo["echo"]["target"], "@e3");
    assert_eq!(echo["echo"]["tab"], "TAB");
    let echo = client
        .page_extract("ins_pg", None, None)
        .expect("echo2 应成功");
    assert_eq!(
        echo["echo"]["target"],
        serde_json::json!(null),
        "缺省 target 序列化为 null 而非省略"
    );

    let echo = client
        .page_eval("ins_pg", "document.title", Some("TAB"))
        .expect("eval echo 应成功");
    assert_eq!(echo["echo"]["expression"], "document.title");
    assert_eq!(echo["echo"]["tab"], "TAB");
    let echo = client
        .page_html("ins_pg", Some("#main"), None)
        .expect("html echo 应成功");
    assert_eq!(echo["echo"]["selector"], "#main");
    let echo = client
        .page_clickxy("ins_pg", 1.5, 2.0, None)
        .expect("clickxy echo 应成功");
    assert_eq!(echo["echo"]["x"], 1.5);
    assert_eq!(echo["echo"]["y"], 2.0);
    let echo = client
        .page_loadall("ins_pg", ".more", Some("1500ms"), Some(50), None)
        .expect("loadall echo 应成功");
    assert_eq!(echo["echo"]["interval"], "1500ms");
    assert_eq!(echo["echo"]["maxClicks"], 50);
    let echo = client
        .page_type("ins_pg", "hi", None)
        .expect("type echo 应成功");
    assert_eq!(echo["echo"]["text"], "hi");

    // W-shot：screenshot 的 full 进 body（false 亦显式序列化，与服务端
    // Option<bool> 缺省对齐——调用方拼 body 不靠字段缺省）
    let echo = client
        .page_screenshot("ins_pg", None, false, None)
        .expect("screenshot echo 应成功");
    assert_eq!(echo["echo"]["target"], serde_json::json!(null));
    assert_eq!(echo["echo"]["full"], false);
    assert_eq!(echo["echo"]["tab"], serde_json::json!(null));
    let echo = client
        .page_screenshot("ins_pg", None, true, Some("TAB"))
        .expect("screenshot full echo 应成功");
    assert_eq!(echo["echo"]["full"], true);
    // W-file 三件：download-wait / downloads / upload —— 正常样本 + body 透传
    let dl = client
        .page_download_wait("ins_x", None, None)
        .expect("download-wait 应成功");
    assert_eq!(dl["fileName"], "hello.txt");
    assert_eq!(dl["bytes"], 1024);
    assert_eq!(dl["filePath"], "/tmp/p/downloads/hello.txt");
    let echo = client
        .page_download_wait("ins_pg", Some(5000), Some("TAB"))
        .expect("download-wait echo 应成功");
    assert_eq!(echo["echo"]["timeoutMs"], 5000);
    assert_eq!(echo["echo"]["tab"], "TAB");
    let echo = client
        .page_download_wait("ins_pg", None, None)
        .expect("download-wait 缺省 echo 应成功");
    assert_eq!(
        echo["echo"]["timeoutMs"],
        serde_json::json!(null),
        "timeoutMs 缺省序列化为 null"
    );
    let ring = client
        .page_downloads("ins_x", None)
        .expect("downloads 应成功");
    assert_eq!(ring["capacity"], 20);
    assert_eq!(ring["downloads"].as_array().unwrap().len(), 2);
    assert_eq!(ring["downloads"][1]["state"], "interrupted");
    let up = client
        .page_upload("ins_x", "#f", "/tmp/a.png", None)
        .expect("upload 应成功");
    assert_eq!(up["result"], "Set file \"a.png\" (3 bytes) on #f");
    assert_eq!(up["bytes"], 3);
    let echo = client
        .page_upload("ins_pg", "@e2", "/abs/x.bin", Some("TAB"))
        .expect("upload echo 应成功");
    assert_eq!(echo["echo"]["target"], "@e2");
    assert_eq!(echo["echo"]["filePath"], "/abs/x.bin");
    assert_eq!(echo["echo"]["tab"], "TAB");

    // 错误映射：404 tab 路由未命中 → exit 3
    let err = client
        .page_click("err_tab", "@e1", false, false, None)
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (404, "PAGE_TAB_NOT_FOUND"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 3);

    // 409 引用失效 → exit 5（重 snap 而非重试）
    let err = client
        .page_click("err_stale", "@e1", false, false, None)
        .unwrap_err();
    assert_eq!(exit::from_cli_error(&err).as_u8(), 5);

    // 422 元素不可见 → exit 7（未知 4xx → VALIDATION 兜底）
    let err = client
        .page_click("err_vis", ".x", false, false, None)
        .unwrap_err();
    assert_eq!(exit::from_cli_error(&err).as_u8(), 7);

    // 504 工具预算超时 → exit 5（RUNTIME_ERROR_CODES 显式条目，非 GENERAL 兜底）
    let err = client
        .page_click("err_busy", ".x", false, false, None)
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (504, "PAGE_TOOL_TIMEOUT"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 5);
}

/// intercept（F-G-01）：set 的 body 形状 = `{ rules: <数组>, tab }`（tab 恒发，
/// null = 缺省）；规则 JSON 原样嵌入（wire 形态 id + match 嵌套由服务端校验）；
/// get 解析规则表（hits/remaining null）与 journal。
#[test]
fn page_intercept_set_get_contract() {
    let client = test_client();
    let rules = r#"[{"id":"r1","match":{"urlPattern":"https://api.foo.com/v1/*"},"action":{"type":"mock","status":200,"headers":{"content-type":"application/json"},"body":"{\"ok\":true}"}}]"#;
    let resp = client
        .page_intercept_set("ins_pg", Some("TAB"), rules)
        .expect("intercept set 应成功");
    assert_eq!(resp["rules"], 1);
    assert_eq!(resp["echo"]["tab"], "TAB");
    assert_eq!(
        resp["echo"]["rules"][0]["match"]["urlPattern"],
        "https://api.foo.com/v1/*",
        "规则 JSON 原样嵌入（wire 形态透传）"
    );
    // tab 缺省 → null（恒发键，不缺键）
    let resp = client
        .page_intercept_set("ins_pg", None, "[]")
        .expect("清空形态应成功");
    assert_eq!(resp["echo"]["tab"], serde_json::json!(null));

    let got = client
        .page_intercept_get("ins_pg", Some("TAB"))
        .expect("intercept get 应成功");
    assert_eq!(got["meta"]["tab"], "TAB");
    assert_eq!(got["rules"].as_array().unwrap().len(), 2);
    assert_eq!(got["rules"][0]["hits"], 1);
    assert_eq!(got["rules"][0]["remaining"], 0);
    assert_eq!(got["rules"][1]["remaining"], serde_json::json!(null));
    assert_eq!(got["journal"][0]["outcome"], "mocked");
}

// ---------------------------------------------------------------------------
// F-J-07：v0.7 新增 page 方法 + cdp-session 的请求形状锁（此前零契约覆盖）
// ---------------------------------------------------------------------------

/// v0.7 新增 18 个 page 方法的 body 形状逐一锁定（camelCase 键名、Option 恒发 null、
/// 布尔显式序列化）——服务端改字段名时 CI 先红，而非静默错解为 400。
#[test]
fn page_v07_body_shapes() {
    let client = test_client();
    // 统一取 echo 体的辅助：每个方法调用返回 `{"echo": body}`
    let echo = |r: Result<serde_json::Value, CliError>| -> serde_json::Value {
        r.expect("ins_pg echo 应成功")["echo"].clone()
    };
    let null = serde_json::json!(null);

    // hover：{target, tab}
    let e = echo(client.page_hover("ins_pg", "@e1", Some("TAB")));
    assert_eq!(e, json!({ "target": "@e1", "tab": "TAB" }));
    let e = echo(client.page_hover("ins_pg", "#x", None));
    assert_eq!(e["tab"], null, "tab 缺省序列化为 null 而非省略");

    // scroll：{target?, dx, dy, tab}——有目标三参 / 无目标两参（target=null）
    let e = echo(client.page_scroll("ins_pg", Some("@e2"), 0.0, -600.0, None));
    assert_eq!(e, json!({ "target": "@e2", "dx": 0.0, "dy": -600.0, "tab": null }));
    let e = echo(client.page_scroll("ins_pg", None, 120.5, 0.0, Some("T")));
    assert_eq!(e["target"], null, "无目标滚动 target=null（整页滚动）");
    assert_eq!(e["dx"], json!(120.5));
    assert_eq!(e["tab"], "T");

    // drag：{from, to, tab}
    let e = echo(client.page_drag("ins_pg", "#a", "#b", None));
    assert_eq!(e, json!({ "from": "#a", "to": "#b", "tab": null }));

    // select：{target, value, tab}
    let e = echo(client.page_select("ins_pg", "#s", "opt-1", Some("T")));
    assert_eq!(e, json!({ "target": "#s", "value": "opt-1", "tab": "T" }));

    // check：{target, uncheck, tab}（布尔显式序列化，false 亦发）
    let e = echo(client.page_check("ins_pg", "#c", false, None));
    assert_eq!(e, json!({ "target": "#c", "uncheck": false, "tab": null }));
    let e = echo(client.page_check("ins_pg", "#c", true, None));
    assert_eq!(e["uncheck"], true);

    // tap：{target, tab}
    let e = echo(client.page_tap("ins_pg", "#t", None));
    assert_eq!(e, json!({ "target": "#t", "tab": null }));

    // navigate：{url, tab}
    let e = echo(client.page_navigate("ins_pg", "https://a.example/next", Some("T")));
    assert_eq!(e, json!({ "url": "https://a.example/next", "tab": "T" }));

    // back / forward：{tab}
    let e = echo(client.page_back("ins_pg", Some("T")));
    assert_eq!(e, json!({ "tab": "T" }));
    let e = echo(client.page_forward("ins_pg", None));
    assert_eq!(e, json!({ "tab": null }));

    // reload：{ignoreCache, tab}
    let e = echo(client.page_reload("ins_pg", true, None));
    assert_eq!(e, json!({ "ignoreCache": true, "tab": null }));

    // pdf：{tab, landscape, printBackground, paperWidth, paperHeight}（纸张可空）
    let e = echo(client.page_pdf("ins_pg", Some("T"), true, false, Some(8.5), Some(11.0)));
    assert_eq!(
        e,
        json!({ "tab": "T", "landscape": true, "printBackground": false, "paperWidth": 8.5, "paperHeight": 11.0 })
    );
    let e = echo(client.page_pdf("ins_pg", None, false, true, None, None));
    assert_eq!(e["paperWidth"], null, "纸张缺省 null（服务端 Letter 缺省）");
    assert_eq!(e["paperHeight"], null);
    assert_eq!(e["printBackground"], true);

    // diff：{tab, selector, compact, depth, baseline}
    let e = echo(client.page_diff("ins_pg", Some("T"), Some("#main"), true, Some(3), Some("- a\n- b")));
    assert_eq!(
        e,
        json!({ "tab": "T", "selector": "#main", "compact": true, "depth": 3, "baseline": "- a\n- b" })
    );
    let e = echo(client.page_diff("ins_pg", None, None, false, None, None));
    assert_eq!(e["baseline"], null, "无显式基线 → null（服务端滚动基线）");

    // diff-shot：{tab, full, baseline}（baseline = png base64）
    let e = echo(client.page_diff_shot("ins_pg", None, false, "iVBORw0KGgo="));
    assert_eq!(e, json!({ "tab": null, "full": false, "baseline": "iVBORw0KGgo=" }));

    // profiler start：{tab, categories}（categories 数组或 null）
    let e = echo(client.page_profiler_start("ins_pg", Some("T"), Some(vec!["devtools.timeline".into(), "disabled-by-default-v8.cpu_profile".into()])));
    assert_eq!(
        e,
        json!({ "tab": "T", "categories": ["devtools.timeline", "disabled-by-default-v8.cpu_profile"] })
    );
    let e = echo(client.page_profiler_start("ins_pg", None, None));
    assert_eq!(e["categories"], null, "缺省分类 null（服务端全家桶）");

    // profiler stop：{out}
    let e = echo(client.page_profiler_stop("ins_pg", Some("/abs/x-trace.json")));
    assert_eq!(e, json!({ "out": "/abs/x-trace.json" }));
    let e = echo(client.page_profiler_stop("ins_pg", None));
    assert_eq!(e["out"], null);

    // record start：{file, fps, cursor, tab}
    let e = echo(client.page_record_start("ins_pg", "/abs/a.webm", Some(60), true, Some("T")));
    assert_eq!(e, json!({ "file": "/abs/a.webm", "fps": 60, "cursor": true, "tab": "T" }));
    let e = echo(client.page_record_start("ins_pg", "/abs/b.webm", None, false, None));
    assert_eq!(e["fps"], null, "fps 缺省 null（服务端 30）");
    assert_eq!(e["cursor"], false);

    // record stop：{status}
    let e = echo(client.page_record_stop("ins_pg", true));
    assert_eq!(e, json!({ "status": true }));

    // emulate：CLI 侧按形态组装 body（preset / viewport+UA+mobile+touch / off），tab 恒发
    let e = echo(client.page_emulate("ins_pg", json!({ "preset": "iphone-14", "tab": "T" })));
    assert_eq!(e, json!({ "preset": "iphone-14", "tab": "T" }), "emulate 原样透传（形态在 cli/page.rs 组装）");

    // raw：{method, params, tab, browser}
    let e = echo(client.page_raw("ins_pg", "DOM.getDocument", json!({ "depth": 1 }), Some("T"), false));
    assert_eq!(e, json!({ "method": "DOM.getDocument", "params": { "depth": 1 }, "tab": "T", "browser": false }));
    let e = echo(client.page_raw("ins_pg", "Target.getTargets", json!({}), None, true));
    assert_eq!(e["browser"], true);
    assert_eq!(e["tab"], null);
}

/// F-J-07：cdp-session 解码锁 CdpSessionView 字段名（sessionId/baseUrl/expiresAt）；
/// fullUrl 拼接在 cli/instance.rs 纯函数单测，此处只锁 wire 形状。
#[test]
fn instance_cdp_session_decodes_view() {
    let view = test_client()
        .instance_cdp_session("ins_pg")
        .expect("cdp-session 应成功");
    assert_eq!(view.session_id, "sess_pg");
    assert_eq!(view.base_url, "/cdp/sess_pg");
    assert_eq!(view.expires_at, 1700001800000);
}

/// F-J-07：非 2xx 且非 JSON（反向代理 502 HTML 页 / SSH 隧道对端非 HTTP 服务）
/// → send() 层 Protocol（exit 1），此前该分支零 HTTP 级覆盖（只有 2xx 纯文本样本）。
#[test]
fn non_json_error_is_protocol() {
    let client = test_client();
    let err = client.instance_get("non_json_502").unwrap_err();
    assert!(
        matches!(err, CliError::Protocol(_)),
        "502 HTML 应得 Protocol，实际 {err:?}"
    );
    assert_eq!(exit::from_cli_error(&err).as_u8(), 1);
}

/// F-J-07：401 UNAUTHORIZED ErrorBody 经 HTTP 路径 → Api{401} → exit 10
///（exit.rs 码表已有，但此前无请求级覆盖）。
#[test]
fn unauthorized_exit_10() {
    let client = test_client();
    let err = client.instance_get("unauth").unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (401, "UNAUTHORIZED"));
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 10, "401 → exit 10");
}

// ---------------------------------------------------------------------------
// 错误路径：Api 解包 / Protocol / Unreachable + ExitCode 映射
// ---------------------------------------------------------------------------

/// 四个标准错误形状 → `CliError::Api` 且 status/code 逐一正确，ExitCode 映射到位
#[test]
fn api_error_shapes_carry_status_code_and_exit() {
    let client = test_client();

    // 404：{error:{code:INSTANCE_NOT_FOUND}}
    let err = client.instance_get("err_404").unwrap_err();
    match &err {
        CliError::Api {
            status,
            code,
            message,
        } => {
            assert_eq!(*status, 404);
            assert_eq!(code, "INSTANCE_NOT_FOUND");
            assert_eq!(message, "x");
        }
        other => panic!("404 应解包为 CliError::Api，实际 {other:?}"),
    }
    assert_eq!(
        exit::from_cli_error(&err).as_u8(),
        3,
        "404 *_NOT_FOUND → exit 3"
    );

    // 403：EXTENSION_SYSTEM_LOCKED（对 system 扩展 set_enabled）
    let err = client
        .extension_set_enabled("ext_system", false)
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 403);
            assert_eq!(code, "EXTENSION_SYSTEM_LOCKED");
        }
        other => panic!("403 应解包为 CliError::Api，实际 {other:?}"),
    }
    assert_eq!(
        exit::from_cli_error(&err).as_u8(),
        6,
        "403 内置扩展锁定 → exit 6"
    );

    // 409：INSTANCE_ALREADY_RUNNING
    let err = client.instance_start("err_409").unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 409);
            assert_eq!(code, "INSTANCE_ALREADY_RUNNING");
        }
        other => panic!("409 应解包为 CliError::Api，实际 {other:?}"),
    }
    assert_eq!(
        exit::from_cli_error(&err).as_u8(),
        5,
        "409 运行时冲突 → exit 5"
    );

    // 400：INVALID_REQUEST
    let err = client.env_patch("err_400", json!({})).unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 400);
            assert_eq!(code, "INVALID_REQUEST");
        }
        other => panic!("400 应解包为 CliError::Api，实际 {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 7, "400 校验错 → exit 7");
}

/// 协议破坏 · 形状一：2xx 但响应体是纯文本（非 JSON）→ send() 层的 `CliError::Protocol`
#[test]
fn plain_text_response_is_protocol_error() {
    let client = test_client();
    let err = client.instance_get("plain").unwrap_err();
    assert!(
        matches!(err, CliError::Protocol(_)),
        "纯文本应得 Protocol，实际 {err:?}"
    );
    assert_eq!(exit::from_cli_error(&err).as_u8(), 1);
}

/// 协议破坏 · 形状二：合法 JSON 但字段与 DTO 契约不符 → decode 层的 `CliError::Protocol`
/// （这是「服务端改字段、CLI 静默错解」防线在运行期的显式暴露点）
#[test]
fn dto_shape_drift_is_protocol_error() {
    let client = test_client();
    let err = client.env_get("bad_shape").unwrap_err();
    match &err {
        CliError::Protocol(msg) => assert!(
            msg.contains("契约不符"),
            "decode 层错误应说明契约漂移，实际 {msg}"
        ),
        other => panic!("形状漂移应得 CliError::Protocol，实际 {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 1);
}

/// 连接拒绝：无服务监听的随机端口 → `CliError::Unreachable`（exit 8）
///
/// 曾经的 flake 根因备忘：reqwest 在特定特性组合下会读 macOS 系统代理，把回环请求
/// 送进代理并拿到 502（误判为 Protocol）。client.rs build_http 的 no_proxy() 修复后
/// 本测试即确定性通过；若再红，优先怀疑代理劫持回归而非端口抢占。
#[test]
fn unreachable_when_no_server_listening() {
    // 先占一个随机端口再释放：拿到「几乎必然无人监听」的端口号，比硬编码抗撞车
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("探针端口绑定失败")
        .local_addr()
        .expect("探针 local_addr 失败")
        .port();
    let client = AgentClient::new(&format!("http://127.0.0.1:{port}")).expect("构造应成功");
    let err = client.env_list().unwrap_err();
    assert!(
        matches!(err, CliError::Unreachable(_)),
        "连接拒绝应得 Unreachable，实际 {err:?}"
    );
    assert_eq!(exit::from_cli_error(&err).as_u8(), 8, "不可达 → exit 8");
}

/// 代理归因观测契约：stats 形状解码（hostsHits/logs/meta camelCase）、limit query 透传、
/// clear 返回 {ok:true}、实例不存在走既有 404 INSTANCE_NOT_FOUND（exit 3，无新错误码）
#[test]
fn proxy_stats_and_clear_logs_contract() {
    let client = test_client();
    let stats = client
        .instance_proxy_stats("ins_x", Some(50), None)
        .expect("proxy stats 应成功");
    assert_eq!(stats["instanceId"], "ins_x");
    assert_eq!(stats["running"], true);
    assert_eq!(stats["proxyPort"], 18222);
    assert_eq!(stats["hostsHits"][0]["host"], "api.example.com");
    assert_eq!(stats["hostsHits"][0]["configuredIp"], "192.0.2.10");
    assert_eq!(stats["hostsHits"][0]["lastPeerAddr"], "192.0.2.10:443");
    assert_eq!(stats["hostsHits"][0]["hits"], 2);
    assert_eq!(stats["logs"][0]["kind"], "hosts");
    assert_eq!(stats["logs"][0]["method"], "CONNECT");
    assert_eq!(stats["logs"][0]["durationMs"], 12);
    assert_eq!(stats["logs"][0]["status"], serde_json::Value::Null);
    assert_eq!(stats["meta"]["capacity"], 2000);
    assert_eq!(stats["meta"]["persisted"], true);
    assert_eq!(stats["meta"]["dropped"], 0);
    assert_eq!(stats["meta"]["requestedLimit"], 50, "limit 经 query 透传");

    let no_limit = client
        .instance_proxy_stats("ins_x", None, None)
        .expect("无 limit 应成功");
    assert_eq!(no_limit["meta"]["requestedLimit"], serde_json::Value::Null);
    assert_eq!(no_limit["meta"]["requestedKind"], serde_json::Value::Null, "缺省不带 kind");

    // --kind 透传：逗号分隔值原样进 query（不本地校验）
    let filtered = client
        .instance_proxy_stats("ins_x", None, Some("hosts,error"))
        .expect("kind 过滤应成功");
    assert_eq!(filtered["meta"]["requestedKind"], "hosts,error");

    // 非法 kind：服务端 400 INVALID_REQUEST → exit 7
    let bad_kind = client
        .instance_proxy_stats("ins_x", None, Some("bogus"))
        .unwrap_err();
    match &bad_kind {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 400);
            assert_eq!(code, "INVALID_REQUEST");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&bad_kind).as_u8(), 7);

    let cleared = client
        .instance_proxy_logs_clear("ins_x")
        .expect("清日志应成功");
    assert_eq!(cleared["ok"], true);

    let err = client
        .instance_proxy_stats("ins_gone", None, None)
        .unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 404);
            assert_eq!(code, "INSTANCE_NOT_FOUND");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&err).as_u8(), 3);

    let err = client.instance_proxy_logs_clear("ins_gone").unwrap_err();
    match &err {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 404);
            assert_eq!(code, "INSTANCE_NOT_FOUND");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
}

/// --auto-start：page 族、instance tabs/navigate/open 与诊断实例端点
/// （console/network/network body/screenshot/har/metrics）请求附带 `autoStart=true`，
/// 未开启时请求形状不变；全局 flag 默认为 false。
#[test]
fn auto_start_flag_appends_query_to_supported_endpoints() {
    // 全局 flag 解析：前置/后置含默认关闭
    let cli = <crate::cli::Cli as clap::Parser>::try_parse_from([
        "chrome-host",
        "--auto-start",
        "page",
        "snap",
        "ins_x",
    ])
    .expect("--auto-start 全局 flag 应可解析");
    assert!(cli.globals.auto_start);
    let cli = <crate::cli::Cli as clap::Parser>::try_parse_from([
        "chrome-host",
        "page",
        "snap",
        "ins_x",
    ])
    .expect("无 flag 应可解析");
    assert!(!cli.globals.auto_start, "默认关闭");

    let client = test_client().with_auto_start(true);
    let snap = client
        .page_snap("ins_auto", None, &SnapFlags::default())
        .expect("snap autoStart 应成功");
    assert_eq!(snap["query"]["autoStart"], "true", "page 族请求必须带 autoStart=true");

    let tabs = client.instance_tabs("ins_auto").expect("tabs autoStart 应成功");
    assert_eq!(tabs.len(), 1, "GET tabs 带 autoStart=true 时服务端放行");

    let opened = client
        .instance_open("ins_auto", "https://example.com/")
        .expect("open（POST tabs）autoStart 应成功");
    assert_eq!(opened.id, "tab_1");

    let nav = client
        .instance_navigate("ins_auto", "tab_1", "https://example.com/next")
        .expect("navigate autoStart 应成功");
    assert_eq!(nav.id, "tab_1");

    // 诊断实例端点同样附加 autoStart=true
    let console = client
        .instance_console("ins_auto", None, None, None)
        .expect("console autoStart 应成功");
    assert_eq!(console["instanceId"], "ins_auto");
    let network = client
        .instance_network("ins_auto", false, None, None)
        .expect("network autoStart 应成功");
    assert_eq!(network["instanceId"], "ins_auto");
    let network_body = client
        .instance_network_body("ins_auto", "r1", None, None)
        .expect("network body autoStart 应成功");
    assert_eq!(network_body["requestId"], "r1");
    let screenshot = client
        .instance_screenshot("ins_auto")
        .expect("screenshot autoStart 应成功");
    assert_eq!(screenshot["instanceId"], "ins_auto");
    let har = client.instance_har("ins_auto").expect("har autoStart 应成功");
    assert!(har["log"].is_object());
    let metrics = client
        .instance_metrics("ins_auto", None)
        .expect("metrics autoStart 应成功");
    assert_eq!(metrics["instanceId"], "ins_auto");

    // 默认客户端（--auto-start 未传）：page 请求形状不变，不附带 autoStart
    let plain = test_client();
    let snap = plain
        .page_snap("ins_auto", None, &SnapFlags::default())
        .expect("默认 snap 应成功");
    assert!(
        snap["query"].get("autoStart").is_none(),
        "未开启时不得出现 autoStart query: {}",
        snap["query"]
    );
    // 未开启时诊断端点不带 autoStart（fixture 缺 query 回 400）
    let plain_diag = plain
        .instance_metrics("ins_auto", None)
        .expect_err("默认客户端不得附带 autoStart");
    match &plain_diag {
        CliError::Api { status, code, .. } => {
            assert_eq!(*status, 400);
            assert_eq!(code, "AUTO_START_MISSING");
        }
        other => panic!("应为 Api 变体: {other:?}"),
    }
    // 非支持端点即使开启 --auto-start 也不附加 query（ins_auto/start 收到 query 会 400）
    let client = test_client().with_auto_start(true);
    let started = client
        .instance_start("ins_auto")
        .expect("非支持端点不得附加 autoStart query");
    assert_eq!(started.id, "ins_1");
}

// ---------------------------------------------------------------------------
// 代理套组（proxy-set 组 + instance proxy-set）：请求形状锁 + handler 分发 + exit 映射
// 三态渲染的分 流逻辑在各 handler 内（output 走 println!，与既有 contract 测试同范式：
// client 方法级 + run() 分发级断言，不起 bin 进程）
// ---------------------------------------------------------------------------

fn test_globals(json: bool, quiet: bool, yes: bool) -> cli::GlobalArgs {
    cli::GlobalArgs {
        json,
        quiet,
        verbose: false,
        no_color: false,
        auto_start: false,
        yes,
        api_url: None,
        token: None,
    }
}

/// `proxy-set list`：canned 数组 → DTO 反序列化（规则数组与 upstream 对象逐字段）+ 三态分发
#[test]
fn proxy_set_list_contract() {
    let base = fixture_base_url();
    let client = AgentClient::new(&base).unwrap();
    let sets = client.proxy_set_list().expect("proxy_set_list 应成功");
    assert_eq!(sets.len(), 1);
    let s = &sets[0];
    assert_eq!(s.id, "ps_1");
    assert_eq!(s.name, "离线包", "CJK 套组名往返");
    assert_eq!(s.local_maps.len(), 1);
    assert_eq!(s.local_maps[0]["path"], "/app/*", "规则以规范形态回显");
    assert_eq!(s.remote_maps.len(), 0);
    let up = s.upstream.as_ref().expect("upstream 对象");
    assert!(up.enabled && up.scheme == "http" && up.host == "127.0.0.1" && up.port == 8899);

    for (json, quiet) in [(false, false), (true, false), (false, true)] {
        let g = test_globals(json, quiet, false);
        cli::proxy_set::run(&cli::proxy_set::ProxySetCommands::List, &g, &client)
            .expect("list 三态分发都应成功");
    }
}

/// `proxy-set save` 请求形状锁：五键恒发（None → null 不是缺键）；缺键 → 400 ECHO_SHAPE_MISMATCH；
/// `--upstream none` → null；规则对象透传；本地校验先于请求（exit 2）
#[test]
fn proxy_set_save_contract() {
    let base = fixture_base_url();
    let client = AgentClient::new(&base).unwrap();
    let rule = serde_json::json!({"protocol": "http", "host": "example.com", "path": "/app/*", "localDir": "/tmp/dist"});
    let created = client
        .proxy_set_save("离线包", None, &[rule.clone()], &[], None)
        .expect("新建应成功");
    assert_eq!(created["set"]["id"], "ps_new");
    assert_eq!(created["appliedTo"], serde_json::json!(["ins_1"]), "appliedTo = 实际热更新成功的实例");
    assert_eq!(created["needsRestart"], serde_json::json!(["ins_2"]), "needsRestart = 运行中但未经代理的实例，与 appliedTo 互斥");
    assert_eq!(created["httpsOnly"], serde_json::json!(["ins_3"]), "httpsOnly = 运行中但未经代理、HTTPS 已生效而明文 HTTP 待 restart 的实例（第三桶）");
    let replaced = client
        .proxy_set_save("改名", Some("ps_1"), &[], &[], Some(&serde_json::Value::Null))
        .expect("替换应成功");
    assert_eq!(replaced["set"]["id"], "ps_1");
    assert_eq!(replaced["set"]["name"], "改名");
    assert_eq!(replaced["appliedTo"], serde_json::json!([]), "无运行中绑定实例 → 空");
    assert_eq!(replaced["needsRestart"], serde_json::json!([]), "无未经代理的运行中实例 → 空");
    assert_eq!(replaced["httpsOnly"], serde_json::json!([]), "无半生效的运行中实例 → 空");

    // handler 分发：--upstream none → null；glob 形态规则对象原样透传；三态都成功
    for (json, quiet) in [(false, false), (true, false), (false, true)] {
        let g = test_globals(json, quiet, false);
        cli::proxy_set::run(
            &cli::proxy_set::ProxySetCommands::Save {
                name: "离线包".into(),
                id: None,
                local_map: vec![r#"{"match":"http://example.com/app/*","targetDir":"/tmp/dist"}"#.into()],
                remote_map: vec![r#"{"match":"https://api.example.com/v1/*","target":"https://staging.example.com/v1/$1"}"#.into()],
                upstream: Some("none".into()),
            },
            &g,
            &client,
        )
        .expect("save 三态分发都应成功");
    }
    // 带 --id 的替换
    cli::proxy_set::run(
        &cli::proxy_set::ProxySetCommands::Save {
            name: "改名".into(),
            id: Some("ps_1".into()),
            local_map: vec![],
            remote_map: vec![],
            upstream: Some(r#"{"scheme":"http","host":"127.0.0.1","port":8899}"#.into()),
        },
        &test_globals(false, false, false),
        &client,
    )
    .expect("替换分发应成功");

    // 本地校验先于请求：规则传数组 → Local（exit 2）；--name 空白 → Local
    let err = cli::proxy_set::run(
        &cli::proxy_set::ProxySetCommands::Save {
            name: "x".into(),
            id: None,
            local_map: vec!["[{}]".into()],
            remote_map: vec![],
            upstream: None,
        },
        &test_globals(false, false, false),
        &client,
    )
    .unwrap_err();
    assert!(matches!(err, CliError::Local(_)), "数组规则本地拒绝: {err:?}");
    assert!(exit::from_cli_error(&err) == exit::ExitCode::INVALID_ARGUMENT);
    let err = cli::proxy_set::run(
        &cli::proxy_set::ProxySetCommands::Save {
            name: "   ".into(),
            id: None,
            local_map: vec![],
            remote_map: vec![],
            upstream: None,
        },
        &test_globals(false, false, false),
        &client,
    )
    .unwrap_err();
    assert!(matches!(err, CliError::Local(_)), "--name 空白本地拒绝");
    // --upstream 非法 → Local
    let err = cli::proxy_set::run(
        &cli::proxy_set::ProxySetCommands::Save {
            name: "x".into(),
            id: None,
            local_map: vec![],
            remote_map: vec![],
            upstream: Some("[1]".into()),
        },
        &test_globals(false, false, false),
        &client,
    )
    .unwrap_err();
    assert!(matches!(err, CliError::Local(_)));
}

/// `proxy-set delete`：409 PROXY_SET_IN_USE → exit 5；404 → exit 3；成功（需 --yes）三态
#[test]
fn proxy_set_delete_exit_codes() {
    let base = fixture_base_url();
    let client = AgentClient::new(&base).unwrap();
    match client.proxy_set_delete("ps_in_use").unwrap_err() {
        CliError::Api { status, code, .. } => assert_eq!((status, code.as_str()), (409, "PROXY_SET_IN_USE")),
        other => panic!("应为 Api 变体: {other:?}"),
    }
    assert_eq!(exit::from_cli_error(&client.proxy_set_delete("ps_in_use").unwrap_err()), exit::ExitCode::RUNTIME);
    assert_eq!(
        exit::from_cli_error(&client.proxy_set_delete("ps_gone").unwrap_err()),
        exit::ExitCode::NOT_FOUND
    );
    for (json, quiet) in [(false, false), (true, false), (false, true)] {
        cli::proxy_set::run(
            &cli::proxy_set::ProxySetCommands::Delete { id: "ps_1".into(), yes: true },
            &test_globals(json, quiet, false),
            &client,
        )
        .expect("delete 三态分发都应成功");
    }
    // 409 经 handler 透出为 Api 错误（exit 5）
    let err = cli::proxy_set::run(
        &cli::proxy_set::ProxySetCommands::Delete { id: "ps_in_use".into(), yes: true },
        &test_globals(false, false, false),
        &client,
    )
    .unwrap_err();
    assert_eq!(exit::from_cli_error(&err), exit::ExitCode::RUNTIME);
    // 缺 --yes 的拒绝路径不在此断言：confirm_or_yes 按进程 stdin 判 TTY，真实终端下会阻塞等输入
    // （整套契约测试挂起）；非交互拒绝与交互 y/N 由 confirm_with_reader 单测（注入 BufRead）覆盖
}

/// 半生效态 `https-only` 必须原样解出（serde kebab-case 四态）：运行中但未经代理的实例绑了含 maps
/// 的套组时服务端回它——CLI 若把它解成未知值，用户会把「HTTPS 已生效、HTTP 待 restart」误读成失败
#[test]
fn instance_proxy_set_decodes_https_only() {
    let base = fixture_base_url();
    let client = AgentClient::new(&base).unwrap();
    let bound = client.instance_set_proxy_set("ins_2", Some("ps_1")).unwrap();
    assert_eq!(bound.instance.id, "ins_2");
    assert_eq!(bound.proxy_set_applied, model::ProxySetApplied::HttpsOnly, "https-only 原样解出");
    assert_eq!(
        serde_json::to_value(model::ProxySetApplied::HttpsOnly).unwrap(),
        "https-only",
        "回写形态与服务端一致"
    );
    cli::instance::run(
        &cli::instance::InstanceCommands::ProxySet { id: "ins_2".into(), set: "ps_1".into() },
        &test_globals(false, false, false),
        &client,
    )
    .expect("半生效态 table 分发应成功");
}

/// `instance proxy-set <ID> none` → body `{"proxySetId":null}`；ps_ id → 原样；响应 `{instance, proxySetApplied}`
/// （instance 为完整 Instance，proxySetApplied 四态原样解出）；name 引用经 resolve_instance_ref 解析
#[test]
fn instance_proxy_set_none_sends_null() {
    let base = fixture_base_url();
    let client = AgentClient::new(&base).unwrap();
    let bound = client.instance_set_proxy_set("ins_1", Some("ps_1")).unwrap();
    assert_eq!(bound.instance.proxy_set_id.as_deref(), Some("ps_1"));
    assert_eq!(bound.proxy_set_applied, model::ProxySetApplied::NeedsRestart, "fixture 回 needs-restart → 原样解出");
    let unbound = client.instance_set_proxy_set("ins_1", None).unwrap();
    assert_eq!(unbound.instance.proxy_set_id, None, "fixture 把 null 回写 → 解绑");

    for (json, quiet) in [(false, false), (true, false), (false, true)] {
        cli::instance::run(
            &cli::instance::InstanceCommands::ProxySet { id: "ins_1".into(), set: "ps_1".into() },
            &test_globals(json, quiet, false),
            &client,
        )
        .expect("绑定三态分发都应成功");
    }
    // none → null；name 引用（canned name=e2e-42）解析到 ins_1
    cli::instance::run(
        &cli::instance::InstanceCommands::ProxySet { id: "e2e-42".into(), set: "none".into() },
        &test_globals(false, false, false),
        &client,
    )
    .expect("name 引用 + none 解绑应成功");
}

/// 服务端新错误码的 exit 映射钉住：
/// 409 PROXY_SET_IN_USE / PROXY_SET_NAME_CONFLICT → 5；404 PROXY_SET_NOT_FOUND → 3；
/// 400 UPSTREAM_PROXY_INVALID → 7
#[test]
fn proxy_set_error_codes_map_to_exits() {
    let cases = [
        (409, "PROXY_SET_IN_USE", exit::ExitCode::RUNTIME),
        (409, "PROXY_SET_NAME_CONFLICT", exit::ExitCode::RUNTIME),
        (404, "PROXY_SET_NOT_FOUND", exit::ExitCode::NOT_FOUND),
        (400, "UPSTREAM_PROXY_INVALID", exit::ExitCode::VALIDATION),
    ];
    for (status, code, want) in cases {
        let e = CliError::Api { status, code: code.into(), message: String::new() };
        assert_eq!(exit::from_cli_error(&e), want, "{code}");
    }
}
