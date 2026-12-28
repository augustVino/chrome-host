//! axum HTTP 服务（Agent API）：双监听器共享同一路由集合。
//!
//! - 17890（本地）：免鉴权，现状不变——GUI / 本地 CLI / 本地 MCP 零回归；
//! - 17891（隧道落地）：全路由 Bearer token（`/cdp/` 会话路径豁免）。
//!
//! TCP 层无法区分本地与隧道流量（ssh 代连），监听端口是唯一判别器。
//! 端口被占时各自独立降级禁用并留痕，不 crash。
//! 路由为薄壳，业务全部走 application 服务层。

use std::sync::Arc;

use axum::routing::{get, patch, post};
use axum::Router;
use tower_http::cors::CorsLayer;

/// CORS 白名单：仅 GUI webview 与本地 dev vite 源。
/// 无 Origin 头的客户端（curl/CLI/agent/MCP）不进 CORS 评定，不受影响；
/// 本机任意网页（恶意 Origin）不再拿到 allow-origin 回包，浏览器端拦截成立。
/// （此前 AGENT-API 接入注意事项第 5 条的「CORS 放行任意 Origin」风险面就此收敛）
const ALLOWED_ORIGINS: [&str; 5] = [
    "tauri://localhost",      // macOS GUI webview
    "http://tauri.localhost", // Windows GUI webview
    "http://localhost",       // Linux webview Origin（无端口形态）
    "http://localhost:1420",  // dev vite（tauri.conf devUrl）
    "http://127.0.0.1:1420",  // vite 备用回环源
];

use crate::application::activity::Activity;
use crate::application::cdp_session::CdpSessionService;
use crate::application::diagnostics_service::DiagnosticsService;
use crate::application::environment_service::EnvironmentService;
use crate::application::extension_service::{ExtensionService, CONFIG_MAX_BYTES};
use crate::application::health_service::HealthService;
use crate::application::instance_service::InstanceService;
use crate::application::page_service::PageService;
use crate::application::profile_service::ProfileService;
use crate::application::proxy_set_service::ProxySetService;
use crate::application::session_service::SessionService;
use crate::application::settings_service::SettingsService;
use crate::application::tunnel::TunnelService;
use crate::infrastructure::kernel::ChromeLocator;

/// 大 body 路由上限（32 MiB）：baseline base64 PNG（4/3 膨胀）+ 大页 Retina
/// 全页截图会远超 axum 默认 2 MiB；32 MiB 覆盖 ~24 MiB 原始 PNG，同时仍是
/// 内存有界（整个 body 进 Json extractor）。挂载点见 routes()。
const LARGE_BODY_LIMIT: usize = 32 * 1024 * 1024;

pub const API_PORT: u16 = 17890;
/// 隧道落地监听端口（ssh -R 的本地目标，与应用层 FORWARD_SPEC 一致）
pub const REMOTE_API_PORT: u16 = 17891;

/// axum 共享状态（Arc 内部字段，clone 廉价）
#[derive(Clone)]
pub struct ApiState {
    pub env_service: Arc<EnvironmentService>,
    pub instance_service: Arc<InstanceService>,
    pub profile_service: Arc<ProfileService>,
    pub session_service: Arc<SessionService>,
    pub settings_service: Arc<SettingsService>,
    pub extension_service: Arc<ExtensionService>,
    /// 代理套组（localMaps / remoteMaps / 套组级上游）CRUD；热推送经 instance_service 编排
    pub proxy_set_service: Arc<ProxySetService>,
    /// 常驻诊断：console/network/screenshot/har 查询面
    pub diagnostics: Arc<DiagnosticsService>,
    /// page 控制：snap/click/fill/press/wait/dialogs 工具面
    pub page: Arc<PageService>,
    pub activity: Arc<Activity>,
    pub health: Arc<HealthService>,
    /// 系统 Chrome 定位器（实例启动前 locate；设置页/health 读 status）
    pub chrome: Arc<ChromeLocator>,
    pub tunnel: Arc<TunnelService>,
    pub sessions: Arc<CdpSessionService>,
}

fn cors() -> CorsLayer {
    // 前端 webview（tauri://localhost）与 dev vite 同源访问；回环服务仅本机可达。
    // 收敛为白名单（见 ALLOWED_ORIGINS 注释）；methods/headers 维持放行——
    // 鉴别面收敛在 Origin，方法/头枚举只增加无意义维护成本
    CorsLayer::new()
        .allow_origin(tower_http::cors::AllowOrigin::list(
            ALLOWED_ORIGINS
                .iter()
                .map(|o| o.parse().expect("常量 Origin 必可解析")),
        ))
        .allow_methods(tower_http::cors::Any)
        .allow_headers(tower_http::cors::Any)
}

/// 全量业务路由（无鉴权层）：两个监听器共享，仅中间件差异。
fn routes(state: ApiState) -> Router {
    // 实例级 page / tabs / navigate 与诊断端点（console/network/network body/
    // screenshot/har/metrics）：可选 ?autoStart=true 自动拉起（仅挂这些路由）
    let auto_start_routes = Router::new()
        .route(
            "/api/v1/instances/{id}/tabs",
            get(crate::api::instances::tabs).post(crate::api::instances::open_tab),
        )
        .route(
            "/api/v1/instances/{id}/navigate",
            post(crate::api::instances::navigate),
        )
        // page 控制命令族：handler 薄透传，语义全在 page_service
        .route(
            "/api/v1/instances/{id}/page/snap",
            post(crate::api::pages::snap),
        )
        .route(
            "/api/v1/instances/{id}/page/click",
            post(crate::api::pages::click),
        )
        // hover/scroll/drag/select/check/tap（input 族 kit 化随行）
        .route(
            "/api/v1/instances/{id}/page/hover",
            post(crate::api::pages::hover),
        )
        .route(
            "/api/v1/instances/{id}/page/scroll",
            post(crate::api::pages::scroll),
        )
        .route(
            "/api/v1/instances/{id}/page/drag",
            post(crate::api::pages::drag),
        )
        .route(
            "/api/v1/instances/{id}/page/select",
            post(crate::api::pages::select),
        )
        .route(
            "/api/v1/instances/{id}/page/check",
            post(crate::api::pages::check),
        )
        .route(
            "/api/v1/instances/{id}/page/tap",
            post(crate::api::pages::tap),
        )
        .route(
            "/api/v1/instances/{id}/page/fill",
            post(crate::api::pages::fill),
        )
        .route(
            "/api/v1/instances/{id}/page/press",
            post(crate::api::pages::press),
        )
        .route(
            "/api/v1/instances/{id}/page/wait",
            post(crate::api::pages::wait),
        )
        .route(
            "/api/v1/instances/{id}/page/dialogs",
            get(crate::api::pages::dialogs),
        )
        // page 控制命令族：eval/html/clickxy/loadall/type——handler 薄透传
        .route(
            "/api/v1/instances/{id}/page/eval",
            post(crate::api::pages::eval),
        )
        .route(
            "/api/v1/instances/{id}/page/raw",
            post(crate::api::pages::raw),
        )
        .route(
            "/api/v1/instances/{id}/page/html",
            post(crate::api::pages::html),
        )
        .route(
            "/api/v1/instances/{id}/page/clickxy",
            post(crate::api::pages::clickxy),
        )
        .route(
            "/api/v1/instances/{id}/page/loadall",
            post(crate::api::pages::loadall),
        )
        .route(
            "/api/v1/instances/{id}/page/type",
            post(crate::api::pages::r#type),
        )
        // page 导航命令族：navigate/back/forward/reload——page session 内
        // Page.navigate / 导航历史 / Page.reload，保留历史（实例级 navigate 的
        // new+close 组合近似会丢历史，该端点保留给 GUI，文档已指向本族）
        .route(
            "/api/v1/instances/{id}/page/navigate",
            post(crate::api::pages::navigate),
        )
        .route(
            "/api/v1/instances/{id}/page/back",
            post(crate::api::pages::back),
        )
        .route(
            "/api/v1/instances/{id}/page/forward",
            post(crate::api::pages::forward),
        )
        .route(
            "/api/v1/instances/{id}/page/reload",
            post(crate::api::pages::reload),
        )
        // Fetch 会话层拦截（W-fetch）：规则集整表下发 + 状态/干预记录查询。
        // 决策在事件流内（不碰串行锁）；生命周期绑定 page 控制连接
        .route(
            "/api/v1/instances/{id}/page/intercept",
            post(crate::api::pages::intercept_set).get(crate::api::pages::intercept_get),
        )
        // page 控制命令族：元素截图 / PDF / 设备仿真——薄透传
        //（screenshot 内核为 browser_kit screenshot.rs）
        .route(
            "/api/v1/instances/{id}/page/screenshot",
            post(crate::api::pages::screenshot),
        )
        .route(
            "/api/v1/instances/{id}/page/pdf",
            post(crate::api::pages::pdf),
        )
        // page 控制命令族：快照/像素 diff + profiler——薄透传，
        // 语义在 page_service（diff_tool / profiler）
        .route(
            "/api/v1/instances/{id}/page/diff",
            post(crate::api::pages::diff)
                .layer(axum::extract::DefaultBodyLimit::max(LARGE_BODY_LIMIT)),
        )
        .route(
            "/api/v1/instances/{id}/page/diff-shot",
            post(crate::api::pages::diff_shot)
                .layer(axum::extract::DefaultBodyLimit::max(LARGE_BODY_LIMIT)),
        )
        .route(
            "/api/v1/instances/{id}/page/profiler/start",
            post(crate::api::pages::profiler_start),
        )
        .route(
            "/api/v1/instances/{id}/page/profiler/stop",
            post(crate::api::pages::profiler_stop),
        )
        // page 控制命令族：页录屏 start/stop——薄透传，语义在
        // page_service（recording_tool）
        .route(
            "/api/v1/instances/{id}/page/record/start",
            post(crate::api::pages::record_start),
        )
        .route(
            "/api/v1/instances/{id}/page/record/stop",
            post(crate::api::pages::record_stop),
        )
        .route(
            "/api/v1/instances/{id}/page/emulate",
            post(crate::api::pages::emulate),
        )
        // 文件传输：下载等待（命令式，browser 级事件）+ 终态环查询
        // + 主机文件设入 file input
        .route(
            "/api/v1/instances/{id}/page/download-wait",
            post(crate::api::pages::download_wait),
        )
        .route(
            "/api/v1/instances/{id}/page/downloads",
            get(crate::api::pages::downloads),
        )
        .route(
            "/api/v1/instances/{id}/page/upload",
            post(crate::api::pages::upload),
        )
        .route(
            "/api/v1/instances/{id}/page/extract",
            post(crate::api::pages::extract),
        )
        // 诊断实例端点：与 page 族同一自动拉起语义（console/network/network body/
        // screenshot/har/metrics）。network/{request_id}/body 的实例 id 仍取
        // instances 后第一段，{request_id} 不参与解析
        .route(
            "/api/v1/instances/{id}/console",
            get(crate::api::instances::console),
        )
        .route(
            "/api/v1/instances/{id}/network",
            get(crate::api::instances::network),
        )
        .route(
            "/api/v1/instances/{id}/network/{request_id}/body",
            get(crate::api::instances::network_body),
        )
        .route(
            "/api/v1/instances/{id}/screenshot",
            get(crate::api::instances::screenshot),
        )
        .route(
            "/api/v1/instances/{id}/har",
            get(crate::api::instances::har),
        )
        .route(
            "/api/v1/instances/{id}/metrics",
            get(crate::api::instances::metrics),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::api::auto_start::auto_start_middleware,
        ));
    Router::new()
        // MCP：rmcp Streamable HTTP，客户端配 http://127.0.0.1:17890/mcp 即用
        .route_service(
            crate::api::mcp::MCP_PATH,
            crate::api::mcp::mcp_service(state.clone()),
        )
        .route(
            "/api/v1/environments",
            get(crate::api::environments::list)
                .post(crate::api::environments::create)
                .layer(axum::extract::DefaultBodyLimit::max(LARGE_BODY_LIMIT)),
        )
        .route(
            "/api/v1/environments/{id}",
            get(crate::api::environments::get)
                .patch(crate::api::environments::patch)
                .delete(crate::api::environments::delete),
        )
        .route(
            "/api/v1/environments/{id}/status",
            get(crate::api::environments::status),
        )
        .route(
            "/api/v1/environments/{id}/hosts/refresh",
            post(crate::api::environments::refresh_hosts),
        )
        .route(
            "/api/v1/environments/{id}/login-profile",
            get(crate::api::login_profiles::get),
        )
        .route(
            "/api/v1/environments/{id}/login-profile/capture",
            post(crate::api::login_profiles::capture),
        )
        .route(
            "/api/v1/environments/{id}/login-profile/reset",
            post(crate::api::login_profiles::reset),
        )
        .route(
            "/api/v1/environments/{id}/session",
            get(crate::api::session::status),
        )
        .route(
            "/api/v1/environments/{id}/session/restore",
            post(crate::api::session::restore),
        )
        .route(
            "/api/v1/environments/{environment_id}/instances",
            get(crate::api::instances::list_by_env).post(crate::api::instances::create),
        )
        .route(
            "/api/v1/environments/{environment_id}/open",
            post(crate::api::instances::open),
        )
        .route(
            "/api/v1/environments/{environment_id}/stop-all",
            post(crate::api::instances::stop_all),
        )
        .route("/api/v1/instances", get(crate::api::instances::list_all))
        .route(
            "/api/v1/instances/{id}",
            get(crate::api::instances::get)
                .patch(crate::api::instances::patch_proxy_set)
                .delete(crate::api::instances::delete),
        )
        .route(
            "/api/v1/instances/{id}/status",
            get(crate::api::instances::status),
        )
        .route(
            "/api/v1/instances/{id}/start",
            post(crate::api::instances::start),
        )
        .route(
            "/api/v1/instances/{id}/stop",
            post(crate::api::instances::stop),
        )
        .route(
            "/api/v1/instances/{id}/restart",
            post(crate::api::instances::restart),
        )
        .route(
            "/api/v1/instances/{id}/focus",
            post(crate::api::instances::focus),
        )
        .route(
            "/api/v1/instances/{id}/cdp",
            get(crate::api::instances::cdp),
        )
        .route(
            "/api/v1/instances/{id}/color",
            patch(crate::api::instances::patch_color),
        )
        .route(
            "/api/v1/instances/{id}/extensions",
            get(crate::api::instances::extensions)
                .patch(crate::api::instances::patch_extensions),
        )
        .route(
            "/api/v1/instances/{id}/proxy/stats",
            get(crate::api::instances::proxy_stats),
        )
        .route(
            "/api/v1/instances/{id}/proxy/logs/clear",
            post(crate::api::instances::clear_proxy_logs),
        )
        // 代理套组：列表 / 新建或整组替换 / 删除（被实例绑定 → 409 PROXY_SET_IN_USE）
        .route(
            "/api/v1/proxy-sets",
            get(crate::api::proxy_sets::list).put(crate::api::proxy_sets::save),
        )
        .route(
            "/api/v1/proxy-sets/{id}",
            axum::routing::delete(crate::api::proxy_sets::delete),
        )
        .route(
            "/api/v1/login-profiles",
            get(crate::api::login_profiles::list),
        )
        .route(
            "/api/v1/settings",
            get(crate::api::settings::get).put(crate::api::settings::put),
        )
        .route(
            "/api/v1/extensions",
            get(crate::api::extensions::list).post(crate::api::extensions::register),
        )
        .route(
            "/api/v1/extensions/{id}",
            get(crate::api::extensions::get)
                .patch(crate::api::extensions::patch)
                .delete(crate::api::extensions::delete),
        )
        // config PUT：路由级 body 上限 = CONFIG_MAX_BYTES + 1（配合 handler 的 Bytes
        // 判长，让「恰好超限」的 body 也能进 handler 返回统一形状的 400
        // EXTENSION_CONFIG_INVALID，而不是 axum 默认 2MB 的 413 纯文本；再大的 body
        // 由本层拦下，不读入内存）。
        // layer 挂在 MethodRouter 上，只作用于本 route 的两个方法（GET 无 body 不受影响）
        .route(
            "/api/v1/extensions/{id}/config",
            get(crate::api::extensions::get_config)
                .put(crate::api::extensions::put_config)
                .layer(axum::extract::DefaultBodyLimit::max(CONFIG_MAX_BYTES + 1)),
        )
        .route(
            "/api/v1/environments/{id}/activity",
            get(crate::api::environments::activity),
        )
        .route("/api/v1/kernel/status", get(crate::api::kernel::status))
        // 远程接入：隧道状态与令牌轮换（17891 上受 token 中间件保护）
        .route(
            "/api/v1/remote-access/status",
            get(crate::api::remote_access::status),
        )
        .route(
            "/api/v1/remote-access/token",
            post(crate::api::remote_access::rotate_token),
        )
        // CDP 会话代理（两个监听器都挂：17890 免鉴权本地可用，17891 豁免 Bearer、
        // 会话 key 即凭证——见 auth.rs；非 /api/v1 前缀：与改写后的 WS 路径一致）
        .route(
            "/cdp/{instance_id}/{session_id}/{*rest}",
            get(crate::api::cdp_proxy::proxy),
        )
        // CDP 会话发放（需 token，17891 上）
        .route(
            "/api/v1/instances/{id}/cdp/sessions",
            post(crate::api::instances::create_cdp_session),
        )
        // 业务事件 SSE 流（17890 免鉴权；17891 全路由 Bearer 天然覆盖）
        .route("/api/v1/events", get(crate::api::events::events))
        // CLI status/doctor 共用健康快照
        .route("/api/v1/health", get(crate::api::health::get))
        .merge(auto_start_routes)
        .layer(cors())
        .with_state(state)
}

/// 本地监听器路由（17890，免鉴权——现状不变）
pub fn router(state: ApiState) -> Router {
    routes(state)
}

/// 隧道落地监听器路由（17891，全路由 Bearer token；`/cdp/` 豁免见 auth.rs）
pub fn remote_router(state: ApiState) -> Router {
    let auth = axum::middleware::from_fn_with_state(state.clone(), crate::api::auth::require_token);
    routes(state).layer(auth)
}

/// 带重试的端口绑定：dev watcher 重启窗口期老进程释放有延迟，立即降级会让本进程
/// 永久无 API。≤30s 后仍失败返回 None（调用方降级禁用并留痕，不 crash）。
async fn bind_with_retry(port: u16) -> Option<tokio::net::TcpListener> {
    const MAX_ATTEMPTS: usize = 60;
    for attempt in 1..=MAX_ATTEMPTS {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => return Some(l),
            Err(e) if attempt < MAX_ATTEMPTS => {
                if attempt == 1 || attempt % 20 == 0 {
                    tracing::warn!(
                        "端口 {port} 暂被占用（第 {attempt}/{MAX_ATTEMPTS} 次），500ms 后重试: {e}"
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(e) => {
                tracing::error!("端口 {port} 监听失败（重试 {MAX_ATTEMPTS} 次仍占用）: {e}");
                return None;
            }
        }
    }
    None
}

/// 启动本地 Agent API（127.0.0.1:17890）。失败 → false（降级禁用，调用方留痕）。
pub async fn serve(state: ApiState) -> bool {
    let Some(listener) = bind_with_retry(API_PORT).await else {
        return false;
    };
    tracing::info!("Agent API 已启动: http://127.0.0.1:{API_PORT}");
    let _ = axum::serve(listener, router(state)).await;
    true
}

/// 启动隧道落地监听器（127.0.0.1:17891）。失败 → false：仅远程接入不可用，
/// 本地 17890 不受影响（独立降级）。
/// 与隧道状态联动：绑定成功即置 `landing_ready=true`（否则隧道 connected 时远端流量
/// 会落到本机其它进程而 status/doctor 仍显示正常）；serve 退出（任何原因）置回 false。
pub async fn serve_remote(state: ApiState) -> bool {
    let Some(listener) = bind_with_retry(REMOTE_API_PORT).await else {
        return false;
    };
    tracing::info!("远程接入监听器已启动: http://127.0.0.1:{REMOTE_API_PORT}（需 Bearer token）");
    let tunnel = state.tunnel.clone();
    tunnel.set_landing_ready(true);
    if let Err(e) = axum::serve(listener, remote_router(state)).await {
        tracing::error!("远程接入监听器异常退出: {e}");
    }
    // serve 已返回（正常或异常）：监听器不复存在，标记同步回落，
    // health/状态行不再把「隧道已连但落地口已失守」误报为正常
    tunnel.set_landing_ready(false);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::extract::DefaultBodyLimit;
    use axum::routing::post;

    /// 路由层大 body 上限：超过 axum 默认 2 MiB、低于 LARGE_BODY_LIMIT 的
    /// 请求必须进 handler（413 回归探针；实际三条路由见下方源码守卫）。
    #[tokio::test]
    async fn large_body_limit_accepts_body_over_axum_default() {
        async fn echo(body: Bytes) -> String {
            body.len().to_string()
        }
        async fn probe(limit: Option<usize>) -> u16 {
            // 路径放变量：避免被 check-api-catalog 的 .route("<path>" 正则当成真实路由
            let probe_path = String::from("/probe");
            let mut router = Router::new().route(&probe_path, post(echo));
            if let Some(limit) = limit {
                router = router.layer(DefaultBodyLimit::max(limit));
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            let body = vec![b'a'; 3 * 1024 * 1024];
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let resp = client
                .post(format!("http://{addr}/probe"))
                .body(body)
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            if status == 200 {
                assert_eq!(resp.text().await.unwrap(), (3 * 1024 * 1024).to_string());
            }
            server.abort();
            status
        }
        assert_eq!(probe(None).await, 413, "axum 默认 2 MiB 拦截");
        assert_eq!(
            probe(Some(LARGE_BODY_LIMIT)).await,
            200,
            "显式放宽后大 body 进入 handler"
        );
    }

    /// 三条大 body 路由必须挂上 LARGE_BODY_LIMIT（防止日后误删 layer 回归）。
    #[test]
    fn oversized_routes_attach_large_body_limit() {
        let src = include_str!("server.rs");
        let mounted = concat!("DefaultBodyLimit::max(", "LARGE_BODY_LIMIT)");
        assert_eq!(
            src.matches(mounted).count(),
            3,
            "diff / diff-shot / POST environments 三条路由各自挂载"
        );
    }
}
