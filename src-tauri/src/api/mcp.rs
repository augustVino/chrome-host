//! MCP over Streamable HTTP：内嵌 axum `/mcp`，随 app 启动，与 REST 同端口同进程。
//!
//! 形态变更记录：原设计为独立 Node stdio 包（scripts/mcp/，已移除）——stdio 的 server 进程
//! 由客户端拉起，结构上无法"随 app 启动"；Streamable HTTP 让客户端只配一个 url，
//! 零 node 依赖、无版本漂移。协议细节（握手/会话/SSE/版本协商）由 rmcp 官方 SDK 兜底。
//!
//! 分层纪律：本模块是 REST 之外的另一个协议视图——tool 直接调用 application 服务层
//! （与 api/*.rs handler 同级同职责），不绕过服务层；业务错误经 `tool_error` 以
//! isError + 结构化 JSON 透传 REST 语义（code/message/status），AI 可据此自行决策。

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerInfo},
    schemars,
    serde_json::json,
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpService,
    },
    ErrorData, ServerHandler,
};
use serde::Deserialize;
use std::sync::Arc;

use crate::domain::environment::CreateEnvironmentInput;
use crate::error::AppError;

use super::server::ApiState;

/// MCP over Streamable HTTP 的 endpoint 路径（与 REST 同端口）
pub const MCP_PATH: &str = "/mcp";

/// AppError → tool 执行错误：isError 语义（tool 已执行但业务失败），
/// 非 JSON-RPC 协议错误；REST 错误码原样透传给 AI。
fn tool_error(e: AppError) -> CallToolResult {
    let (status, code, message) = match &e {
        AppError::Business(b) => (b.status, b.code.to_string(), b.message.clone()),
        other => (500u16, "INTERNAL_ERROR".to_string(), other.to_string()),
    };
    let body = json!({ "error": { "code": code, "message": message, "status": status } });
    CallToolResult::error(vec![ContentBlock::json(body).expect("序列化错误体必成功")])
}

/// MCP 工具的统一 auto_start 接线：false 时零开销直接通过；true 时自动拉起并等 CDP 就绪。
/// `await_diagnostics=true`（诊断类工具）再等常驻诊断 watcher 就绪——与 REST
/// autoStart 中间件走同一 helper/上限，否则拉起后首个诊断调用落在刚启动窗口。
async fn ensure_running_if(
    state: &ApiState,
    instance_id: &str,
    auto_start: bool,
    await_diagnostics: bool,
) -> Result<(), AppError> {
    if auto_start {
        state.instance_service.ensure_running(instance_id).await?;
        if await_diagnostics {
            crate::api::auto_start::await_diagnostics_live(state, instance_id).await;
        }
    }
    Ok(())
}

fn json_ok<T: serde::Serialize>(value: &T) -> Result<CallToolResult, ErrorData> {
    let block = ContentBlock::json(value)?;
    Ok(CallToolResult::success(vec![block]))
}

/// 统一包装：服务调用成功 → 文本化 JSON；业务失败 → Ok(tool_error)（isError 语义）
async fn run<T, F, Fut>(f: F) -> Result<CallToolResult, ErrorData>
where
    T: serde::Serialize,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, AppError>>,
{
    match f().await {
        Ok(v) => json_ok(&v),
        Err(e) => Ok(tool_error(e)),
    }
}

/// 同步服务调用版（extensions/settings 等非 async 路径）
fn run_sync<T, F>(f: F) -> Result<CallToolResult, ErrorData>
where
    T: serde::Serialize,
    F: FnOnce() -> Result<T, AppError>,
{
    match f() {
        Ok(v) => json_ok(&v),
        Err(e) => Ok(tool_error(e)),
    }
}

// ---------- 参数结构（camelCase 暴露，与 REST 字段一致） ----------

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct EnvironmentArgs {
    #[schemars(description = "环境 id（env_ 前缀）")]
    environment_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct InstanceArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SetInstanceExtensionsArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(
        description = "要启用的用户扩展 id 列表（ext_ 前缀）；列入即生效（不受库级 enabled/默认启用影响）；[] = 明确不装任何用户扩展；省略或 null = 重置为未配置（沿用库默认启用的用户扩展）。system 扩展锁定始终加载；未知 id → 400 INVALID_REQUEST 列出缺失 id。运行中实例不即时生效，下一次 start/restart 生效"
    )]
    extension_ids: Option<Vec<String>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SetInstanceColorArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(
        description = "实例覆盖色：g1 / g2 / g3 / g4 / g5 / g6 / g7 / g8；省略或 null = 清空覆盖、继承环境身份色。其它值（含空串）→ 400 INVALID_REQUEST"
    )]
    color: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ProxyStatsArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = "日志尾部条数（缺省 200，有效范围 1–1000，超出被钳制）")]
    limit: Option<usize>,
    #[schemars(
        description = "按 kind 过滤日志：逗号分隔列表（hosts/local-map/remote-map/upstream/direct/error 的子集，如 \"hosts,error\"）；过滤后取尾部 limit，hostsHits 与 meta 仍反映全局；出现未知值 → 400 INVALID_REQUEST"
    )]
    kind: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CreateInstanceArgs {
    #[schemars(description = "环境 id（env_ 前缀）")]
    environment_id: String,
    #[schemars(
        description = "可选实例名：1-64 字符、非纯空白；同环境内唯一，重名 → 409 INSTANCE_NAME_CONFLICT。多任务并行时建议命名，便于后续按名锚定"
    )]
    name: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CreateEnvironmentArgs {
    #[schemars(description = "环境名，如 staging")]
    name: String,
    #[schemars(
        description = "hosts 源类型：local（hostsLocalText 文本）或 remote（hostsSourceUrl 现拉）。不传则按旧语义推导：传了 hostsSourceUrl → remote，否则 local"
    )]
    hosts_source_type: Option<String>,
    #[schemars(description = "local 源：hosts 文本（每行 `IP host1 host2`，# 注释）或 JSON 包装（[entries] / {content} / {hosts} / {list} / {data}，条目 ip|address + host|domain|hostname，可选 enabled）。创建时解析一次校验；坏 JSON / 不支持结构 → 400 HOSTS_SOURCE_INVALID；全无效 → 500 HOSTS_EMPTY")]
    hosts_local_text: Option<String>,
    #[schemars(
        description = "remote 源：返回 hosts 文本或 JSON 包装（同 local 支持的形态）的 http(s) URL，响应体 ≤ 2 MiB。创建时拉一次仅校验（失败 → 500 HOSTS_FETCH_FAILED；坏 JSON / 不支持结构 → 400 HOSTS_SOURCE_INVALID）；实例启动时现拉"
    )]
    hosts_source_url: Option<String>,
    #[schemars(
        description = "可选环境身份色：g1 / g2 / g3 / g4 / g5 / g6 / g7 / g8；省略或 null = 自动按环境 id 哈希派生。其它值（含空串）→ 400 INVALID_REQUEST"
    )]
    color: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct RefreshHostsArgs {
    #[schemars(description = "环境 id（env_ 前缀）")]
    environment_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SetKeepAliveArgs {
    environment_id: String,
    #[schemars(description = "开启后实例意外退出自动重启（60s 窗口 3 次熔断）")]
    keep_alive: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ActivityArgs {
    environment_id: String,
    #[schemars(description = "返回条数，默认 50，有效范围 1–200（超出被钳制）")]
    limit: Option<i64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct OpenTabArgs {
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "目标地址（须含协议）")]
    url: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct NavigateArgs {
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "被替换的标签页 id")]
    tab_id: String,
    url: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ListTabsArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct LoginProfileArgs {
    environment_id: String,
    #[schemars(description = "get=查状态/快照版本; capture=捕获快照; reset=清空快照")]
    action: LoginProfileAction,
    #[schemars(
        description = "capture 可选：从指定实例捕获登录态（实例即登录源，实例须已停止）。缺省 = 传统母本自我固化（不产生新登录态，兼容保留，不推荐；母本为空 → 409 SESSION_CAPTURE_FAILED）"
    )]
    from_instance_id: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum LoginProfileAction {
    Get,
    Capture,
    Reset,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ExtensionIdArgs {
    #[schemars(description = "扩展 id（ext_ 前缀）")]
    extension_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ExtensionConfigArgs {
    #[schemars(description = "扩展 id（ext_ 前缀）")]
    extension_id: String,
    #[schemars(description = "环境 id；省略 = 全局默认配置（被 per-env 配置覆盖）")]
    environment_id: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ConsoleArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "级别过滤：error/warning/info/debug/log；省略全量")]
    level: Option<String>,
    #[schemars(
        description = "按标签页过滤（targetId，由 tabs 获得）；环中存在无归属条目时不过滤并以 meta.tabFilterUnavailable 标注。只匹配该 target 自身：跨域 iframe（OOPIF）是独立子 target，其 console/network 需不带 tab 全量查"
    )]
    tab: Option<String>,
    #[schemars(description = "尾部条数；缺省 100，上限 1000")]
    limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct MetricsArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "按标签页过滤（targetId，由 tabs 获得）；多页面实例不带 tab 返回全部页面的 tabs[]（不臆造当前页），带 tab 只看指定页"
    )]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ScreenshotArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct HarArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct NetworkArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "true = 只看失败请求或 HTTP≥400")]
    failed_only: Option<bool>,
    #[schemars(
        description = "按标签页过滤（targetId，由 tabs 获得）；环中存在无归属条目时不过滤并以 meta.tabFilterUnavailable 标注。只匹配该 target 自身：跨域 iframe（OOPIF）是独立子 target，其 console/network 需不带 tab 全量查"
    )]
    tab: Option<String>,
    #[schemars(description = "尾部条数；缺省 100，上限 1000")]
    limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct NetworkBodyArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "请求 id（network 工具的 entries[].requestId）")]
    request_id: String,
    #[schemars(description = "窗口起点，UTF-16 code unit（JS String 同构）；缺省 0")]
    offset: Option<usize>,
    #[schemars(
        description = "窗口长度（UTF-16 unit）；缺省 8192，上限 65536。truncated=true 时用 offset+=returned 续读"
    )]
    limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SetExtensionConfigArgs {
    #[schemars(description = "扩展 id（ext_ 前缀）")]
    extension_id: String,
    #[schemars(description = "环境 id；省略 = 全局默认配置（被 per-env 配置覆盖）")]
    environment_id: Option<String>,
    #[schemars(description = "配置 JSON 对象（整体覆盖；形状由扩展目录 chrome-host.json 声明的 configFile 消费方定义）")]
    config: serde_json::Value,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct RegisterExtensionArgs {
    #[schemars(description = "扩展源目录的绝对路径（须含合法 manifest.json）")]
    path: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SetExtensionEnabledArgs {
    extension_id: String,
    #[schemars(description = "库级默认启用/禁用（仅影响未按实例配置的实例与新建实例；实例显式选择列入仍生效）；变化只影响之后启动的实例")]
    enabled: bool,
}

// ---------- page 控制参数（与 REST /instances/{id}/page/* 对齐） ----------

/// tab 路由参数的统一描述：targetId 或唯一前缀；省略 = 唯一 page target
/// 自动选中，多 target 409 并在 message 列出全部 targetId（不猜
/// 活跃 tab）。targetId 由 list_tabs 获得。
const TAB_ARG_DESC: &str =
    "目标标签页（targetId 或唯一前缀，由 list_tabs 获得）；省略 = 唯一页面标签自动选中，多标签时报错列出全部";

/// auto_start 参数统一描述：默认关闭以保持既有行为，显式开启才自动 start 并等就绪。
const AUTO_START_ARG_DESC: &str =
    "auto_start: 默认 false；true 时自动拉起 stopped 实例并等 CDP 就绪（running 直接通过；starting 等待；失败返回 INSTANCE_START_FAILED）";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageSnapArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
    #[schemars(description = "压缩输出（kit compact_tree：去掉空行/冗余层级），默认 false")]
    compact: Option<bool>,
    #[schemars(description = "只保留可交互节点（带 @eN 引用的行），默认 false。只影响输出，不降低采集成本")]
    interactive: Option<bool>,
    #[schemars(description = "渲染深度上限（缩进层级），默认不限。只影响输出，不降低采集成本")]
    depth: Option<usize>,
    #[schemars(description = "link 节点附 url= 属性，默认 false")]
    urls: Option<bool>,
    #[schemars(
        description = "只快照该 CSS 选择器命中子树（选择器语法非法 → 400 INVALID_REQUEST；合法但未命中 → 500 PAGE_ACTION_FAILED 带原因）"
    )]
    selector: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageClickArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "点击目标：@eN 引用（上次 page_snap 产生，durable：同文档更新仍可用，报 409 PAGE_REF_STALE 时重 snap）或 CSS 选择器"
    )]
    target: String,
    #[schemars(description = "true = 双击（clickCount=2）；缺省 false")]
    double: Option<bool>,
    #[schemars(description = "true = 右键（button=right）；缺省 false（左键）")]
    right: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageFillArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "填写目标：@eN 引用（上次 page_snap 产生，durable：同文档更新仍可用，报 409 PAGE_REF_STALE 时重 snap）或 CSS 选择器"
    )]
    target: String,
    #[schemars(description = "填入文本；空串 = 仅清空")]
    value: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PagePressArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "键名：Enter/Tab/Escape/单字符/组合键（Control+A、Meta+V 等）；未知 → 400 PAGE_KEY_UNKNOWN"
    )]
    key: String,
    #[schemars(description = "可选聚焦目标：@eN 引用或 CSS 选择器（先 focus 再按键）")]
    target: Option<String>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageHoverArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "悬停目标：@eN 引用（上次 page_snap 产生）或 CSS 选择器（菜单类页面的 hover 展开）"
    )]
    target: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageScrollArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "滚动目标：@eN 引用或 CSS 选择器；省略 = 整页滚动（window.scrollBy）"
    )]
    target: Option<String>,
    #[schemars(description = "水平滚动量（CSS 像素，可负；0 = 不动）")]
    dx: f64,
    #[schemars(description = "垂直滚动量（CSS 像素，可负；负值向上滚）")]
    dy: f64,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageDragArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "拖拽起点：@eN 引用或 CSS 选择器（可见/启用/未被遮挡，否则 422/409）"
    )]
    from: String,
    #[schemars(
        description = "拖拽终点：@eN 引用或 CSS 选择器（须与 from 同帧；跨帧拖拽 → 422 PAGE_DRAG_CROSS_FRAME）"
    )]
    to: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageSelectArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "选择目标：@eN 引用或 CSS 选择器（原生 <select> 或 role=combobox/listbox 控件；非此类 → 422 PAGE_SELECT_NOT_SELECT）"
    )]
    target: String,
    #[schemars(
        description = "选项的 value 或可见文本（label），两者任一匹配即选中；空串 = 选中空值选项。未命中 → 422 PAGE_SELECT_NO_OPTION（message 列出可用项）；多候选 → 409 PAGE_SELECT_AMBIGUOUS"
    )]
    value: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageCheckArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "勾选目标：@eN 引用或 CSS 选择器（input[type=checkbox/radio]、关联 label 或内嵌 input 的容器）"
    )]
    target: String,
    #[schemars(
        description = "true = 取消勾选；缺省 false = 勾选。已处于目标态时 no-op 成功（结果串明示 already）"
    )]
    uncheck: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageTapArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "轻点目标：@eN 引用或 CSS 选择器（触摸序列 touchStart/touchEnd——移动端仿真页面用 tap 而非 click）"
    )]
    target: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageWaitArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "CSS 选择器")]
    selector: String,
    #[schemars(description = "等待状态：visible（缺省）/ hidden / attached / detached")]
    state: Option<String>,
    #[schemars(description = "超时时长字符串：如 \"10s\"、\"250ms\"，裸数字 = 毫秒；缺省 10s")]
    timeout: Option<String>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageDialogsArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
    #[schemars(
        description = "游标：只返回 sequence 严格大于 N 的条目；缺省 0 = 全部（缓冲上限 32 条）"
    )]
    since: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageEvalArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "任意 JS 表达式（Runtime.evaluate，returnByValue + awaitPromise）。⚠ 高权限：可执行任意 JS——仅在 page 原语（snap/click/fill/press/wait/html）不够用时使用"
    )]
    expression: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageRawArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "CDP 方法名（如 \"Emulation.setDeviceMetricsOverride\"、\"Target.getTargets\"）。⚠ 最高权限逃生舱：仅在 page 原语不够用时使用"
    )]
    method: String,
    #[schemars(description = "命令参数对象；缺省 = {}")]
    params: Option<serde_json::Value>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
    #[schemars(
        description = "true = 发 browser 级（Target 域等）；缺省 false = 发到 tab 的 page session（Runtime/DOM/Input/Emulation）"
    )]
    browser: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageHtmlArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "CSS 选择器：命中元素的 outerHTML；省略 = 整文档 documentElement.outerHTML。未命中 → 404 PAGE_ELEMENT_NOT_FOUND"
    )]
    selector: Option<String>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageClickxyArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "视口 CSS 像素横坐标")]
    x: f64,
    #[schemars(description = "视口 CSS 像素纵坐标")]
    y: f64,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageLoadallArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "CSS 选择器：待循环点击的「加载更多」类按钮（每次点击前带可见性/遮挡校验）"
    )]
    selector: String,
    #[schemars(
        description = "轮询间隔时长字符串：如 \"1500ms\"、\"1.5s\"，裸数字 = 毫秒；缺省 1500ms"
    )]
    interval: Option<String>,
    #[schemars(description = "点击上限；缺省 200。达上限仍未消失时结果串明示 still present")]
    max_clicks: Option<u32>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageTypeArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "非空文本（空串 → 400）：直接输入到当前焦点元素（Input.insertText，无定位无校验）"
    )]
    text: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageNavigateArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "目标 URL（http/https 白名单，非法 → 400）")]
    url: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageScreenshotArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "截图目标：@eN 引用（上次 page_snap 产生）或 CSS 选择器；省略 = 当前视口整幅。元素路径不滚动页面（文档坐标 clip + captureBeyondViewport 可截屏外元素）"
    )]
    target: Option<String>,
    #[schemars(
        description = "true = 全页截图：截发起时刻的整文档（不滚动页面、fixed 元素只出现一次）；与 target 互斥。响应带 width/height（实际截取 CSS 像素）、documentWidth/documentHeight（发起时刻文档原始尺寸）、truncated（单边超限截断时 true；上限 = 16384 设备像素 ÷ DPR，Retina = 8192 CSS px）"
    )]
    full: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageNavHistoryArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PagePdfArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "横向打印；缺省 false（纵向）")]
    landscape: Option<bool>,
    #[schemars(description = "打印背景色/背景图；缺省 true")]
    print_background: Option<bool>,
    #[schemars(description = "纸宽（英寸）；缺省 8.5（Letter）")]
    paper_width: Option<f64>,
    #[schemars(description = "纸高（英寸）；缺省 11（Letter）")]
    paper_height: Option<f64>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageDiffArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
    #[schemars(description = "只快照该 CSS 选择器命中子树（与 page_snap 的 selector 同源）。只裁剪渲染输出：@eN 表仍为全树，子树外的引用保持可用")]
    selector: Option<String>,
    #[schemars(description = "压缩快照输出（与 page_snap 的 compact 同源），默认 false")]
    compact: Option<bool>,
    #[schemars(description = "渲染深度上限（缩进层级），默认不限。只影响输出，不降低采集成本")]
    depth: Option<usize>,
    #[schemars(
        description = "显式基线快照文本：给定则只比较不更新服务端滚动基线；省略 = 与该 tab 上次 diff 的快照（滚动基线）比较并更新之。首次无基线 → 与空比较（全部计为 added）"
    )]
    baseline: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageDiffShotArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
    #[schemars(
        description = "基线截图（base64 png，必填）：与当前截图做像素 diff。尺寸不一致 → differing=true + ratio=100 + dimensionMismatch 披露"
    )]
    baseline: String,
    #[schemars(description = "true = 当前侧用全页截图；缺省当前视口")]
    full: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageProfilerStartArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
    #[schemars(
        description = "追踪分类数组；缺省 = 全家桶（devtools.timeline/v8.execute/blink/latencyInfo 等，kit 默认）。同一实例同时只允许一个 profiler，重复 start → 409 PAGE_PROFILER_ALREADY_ACTIVE；与录屏互斥（录制进行中 → 409 PAGE_RECORD_ALREADY_ACTIVE）"
    )]
    categories: Option<Vec<String>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageProfilerStopArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "traceEvents JSON 落盘路径（app 主机；缺省 <实例id>-trace.json）。停止按 start 时的 tab 路由，无需 tab 参数；无运行中 profiler → 409 PAGE_PROFILER_NOT_RUNNING；收集超时 → 504 PAGE_TOOL_TIMEOUT 可重试（tracing 仍 active）；事件流溢出吞掉完成信号 → 504 PAGE_PROFILER_INCOMPLETE（本地状态已终结，重新 start 即可）；响应 warning?/lagged? 任一存在即 trace 残缺"
    )]
    out: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageRecordStartArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
    #[schemars(
        description = "输出文件路径（app 主机；扩展名定容器：.webm/.mp4/.mov…，无扩展名 → 400）。录制期间其他 page 命令正常执行；click/drag/clickxy 的输入自动采样（--cursor 时合成光标）"
    )]
    file: String,
    #[schemars(description = "采样率 1-60，缺省 30")]
    fps: Option<u32>,
    #[schemars(
        description = "合成光标覆盖层（页内 JS 动画 + Rust 侧输入采样帧间插值）；缺省 false。同一实例同时只允许一路录制：重复 → 409 PAGE_RECORD_ALREADY_ACTIVE；ffmpeg 不可用 → 422 PAGE_RECORD_NO_FFMPEG"
    )]
    cursor: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageRecordStopArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "附 kit 完整终态（capture 模式/设备缩放等披露字段）。停止按 start 锚点路由，无需 tab 参数；编码收尾可能数秒。无运行中录制 → 409 PAGE_RECORD_NOT_RUNNING"
    )]
    status: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageReloadArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = "true = 跳过缓存；缺省 false")]
    ignore_cache: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageEmulateViewport {
    #[schemars(description = "视口宽（CSS 像素，正整数）")]
    width: i64,
    #[schemars(description = "视口高（CSS 像素，正整数）")]
    height: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageEmulateArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "预设名：iphone-14 / iphone-se / pixel-7 / galaxy-s23 / ipad-air / desktop-1080p；未知 → 422 PAGE_EMULATE_UNKNOWN_PRESET"
    )]
    preset: Option<String>,
    #[schemars(description = "自定义视口（与 preset 互斥；mobile/touch 缺省 false）")]
    viewport: Option<PageEmulateViewport>,
    #[schemars(description = "覆盖 UA（仅 viewport 形态可配；预设自带真实 UA）")]
    user_agent: Option<String>,
    #[schemars(description = "mobile 语义；viewport 形态缺省 false")]
    mobile: Option<bool>,
    #[schemars(description = "触摸仿真；viewport 形态缺省 false")]
    touch: Option<bool>,
    #[schemars(description = "true = 清除全部仿真（viewport / UA / touch），与其他字段互斥")]
    off: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageExtractArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "表格目标：@eN 引用（上次 page_snap 产生）或 CSS 选择器；省略 = 主文档内最大表格自动发现"
    )]
    target: Option<String>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageDownloadWaitArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "等待窗口毫秒数；缺省 30000。命令式等待：先调本工具再触发点击（click 另行调用）"
    )]
    timeout_ms: Option<u64>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageDownloadsArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PageUploadArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(description = AUTO_START_ARG_DESC)]
    #[serde(rename = "auto_start", alias = "autoStart")]
    auto_start: Option<bool>,
    #[schemars(
        description = "file input 目标：@eN 引用（上次 page_snap 产生）或 CSS 选择器（input[type=file]）"
    )]
    target: String,
    #[schemars(
        description = "主机本地绝对路径（API 侧主机；拒符号链接；不存在 → 404；超 100MB → 422）"
    )]
    file_path: String,
    #[schemars(description = TAB_ARG_DESC)]
    tab: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SaveProxySetArgs {
    /// 有 id = 整组替换；省略 = 新建
    #[schemars(description = "套组 id（ps_ 前缀）。省略 = 新建；有 = 整组替换该套组（未给的字段清空）")]
    id: Option<String>,
    #[schemars(description = "套组名（1-64 字符，全局唯一；重名 → 409 PROXY_SET_NAME_CONFLICT）")]
    name: String,
    #[schemars(
        description = "本地目录映射数组（每项 {id?, enabled?, protocol?, host, path?, localDir, caseSensitive?}；也接受 {match, targetDir} 形态）。protocol 空 = http/https 都匹配；path 尾部 * = 前缀通配（最长前缀优先），空 = /*；host 不支持通配；localDir 须 app 主机绝对路径（可为单文件）。非法 → 400 INVALID_REQUEST 列字段；省略 = 该类无规则"
    )]
    local_maps: Option<Vec<serde_json::Value>>,
    #[schemars(
        description = "远程 URL 改写数组（每项 {id?, enabled?, protocol?, host, path?, targetProtocol?, targetHost, targetPath?, caseSensitive?}；也接受 {match, target} 形态，target 里的 $1 = 请求余量）。保留请求 query；targetPath 尾部 * 处替换余量。非法 → 400 INVALID_REQUEST"
    )]
    remote_maps: Option<Vec<serde_json::Value>>,
    #[schemars(
        description = "套组级上游代理 {enabled?, scheme: http|socks5, host, port?}（也接受 \"scheme://host[:port]\" 字符串）。启用时覆盖全局 upstreamProxy（命中 hosts 的流量仍直连不经上游）；enabled:false 或省略 = 跟随全局。非法 → 400 UPSTREAM_PROXY_INVALID"
    )]
    upstream: Option<serde_json::Value>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ProxySetArgs {
    #[schemars(description = "代理套组 id（ps_ 前缀）")]
    proxy_set_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SetInstanceProxySetArgs {
    #[schemars(description = "实例 id（ins_ 前缀）")]
    instance_id: String,
    #[schemars(
        description = "要绑定的代理套组 id（ps_ 前缀）；省略 / null / 空串 = 解绑（实例回到只走 hosts + 全局上游）。套组不存在 → 404 PROXY_SET_NOT_FOUND"
    )]
    proxy_set_id: Option<String>,
}


// ---------- MCP Server ----------

#[derive(Clone)]
pub struct ChromeHostMcp {
    tool_router: ToolRouter<Self>,
    state: ApiState,
}

/// 挂载到 axum `/mcp` 的 Streamable HTTP 服务（rmcp tower Service，Error=Infallible）
pub type ChromeHostMcpService = StreamableHttpService<ChromeHostMcp, LocalSessionManager>;

pub fn mcp_service(state: ApiState) -> ChromeHostMcpService {
    StreamableHttpService::new(
        move || Ok(ChromeHostMcp::new(state.clone())),
        Arc::new(LocalSessionManager::default()),
        Default::default(),
    )
}

#[tool_router]
impl ChromeHostMcp {
    pub fn new(state: ApiState) -> Self {
        Self {
            tool_router: Self::tool_router(),
            state,
        }
    }

    // ── 内核 ────────────────────────────────────────────────────────────

    /// create_instance 的前置判断：未找到系统 Chrome 时实例创建会失败（KERNEL_NOT_READY）
    #[tool(description = "查询浏览器内核状态（系统 Google Chrome 是否可定位：版本/路径/来源）")]
    async fn kernel_status(&self) -> Result<CallToolResult, ErrorData> {
        // status() 阻塞（fork --version），移出 tokio worker；JoinError → INTERNAL_ERROR 语义
        let chrome = self.state.chrome.clone();
        run(|| async move {
            tokio::task::spawn_blocking(move || chrome.status())
                .await
                .map_err(|e| AppError::internal(format!("内核状态探测任务异常终止: {e}")))
        })
        .await
    }

    // ── 环境 ────────────────────────────────────────────────────────────

    #[tool(description = "列出全部环境（含运行中实例摘要）")]
    async fn list_environments(&self) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.env_service.list_summary()).await
    }

    #[tool(
        description = "创建环境（name + hosts 源：local 文本或 remote URL，均支持 hosts 文本或 JSON 包装，创建时前移校验一次）。实例起始页由 Settings 默认起始页决定，未配置则打开 about:blank"
    )]
    async fn create_environment(
        &self,
        Parameters(a): Parameters<CreateEnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let input = CreateEnvironmentInput {
            name: a.name,
            hosts_source_type: a.hosts_source_type,
            hosts_local_text: a.hosts_local_text,
            hosts_source_url: a.hosts_source_url,
            icon: None,
            session_capture: None,
            color: a.color,
        };
        run(|| self.state.env_service.create(input)).await
    }

    #[tool(description = "重拉 remote hosts 并热更新该环境带代理的运行中实例（local 源 → 400 HOSTS_SOURCE_INVALID；本工具不改 hosts 文本，改文本/源请走 REST PATCH /environments/{id} 或 CLI env update；启动时无 hosts 的实例没有代理、不在 updatedInstances 内，需重启实例）")]
    async fn refresh_hosts(
        &self,
        Parameters(a): Parameters<RefreshHostsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            let (env, rules) = self.state.env_service.refresh_hosts(&a.environment_id).await?;
            let rt = self
                .state
                .instance_service
                .update_hosts_runtime(&a.environment_id, &rules)
                .await;
            // 与 REST handler 共用同一响应组装（api 层纯函数），不手拼第二份 JSON
            Ok(super::environments::refresh_hosts_response(&env, &rules, &rt))
        })
        .await
    }

    #[tool(description = "删除环境（有运行中实例时 409，可先 stop_all_for_environment）")]
    async fn delete_environment(
        &self,
        Parameters(a): Parameters<EnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.env_service.delete(&a.environment_id)).await
    }

    #[tool(description = "设置环境 keepAlive：实例意外退出自动重启（60s 窗口 3 次熔断）")]
    async fn set_keep_alive(
        &self,
        Parameters(a): Parameters<SetKeepAliveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        // 只改 keepAlive，hosts 三字段不动 → rules 必为 None，不触发热更新，只取 env
        run(|| async {
            let (env, _) = self
                .state
                .env_service
                .update(
                    &a.environment_id,
                    crate::domain::environment::UpdateEnvironmentInput {
                        keep_alive: Some(a.keep_alive),
                        ..Default::default()
                    },
                )
                .await?;
            Ok(env)
        })
        .await
    }

    #[tool(description = "停止环境全部运行中实例（删除环境前置操作）")]
    async fn stop_all_for_environment(
        &self,
        Parameters(a): Parameters<EnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| {
            self.state
                .instance_service
                .stop_all_for_env(&a.environment_id)
        })
        .await
    }

    #[tool(description = "查询环境最近事件流（创建/启动/停止/hosts 解析/快照等审计记录）")]
    async fn activity(
        &self,
        Parameters(a): Parameters<ActivityArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| {
            self.state
                .activity
                .list_by_env(&a.environment_id, a.limit.unwrap_or(50))
        })
    }

    // ── 实例 ────────────────────────────────────────────────────────────

    #[tool(
        description = "为环境创建并启动完全隔离的 Chrome 实例（独立 profile + hosts 注入 + 登录态克隆）。未找到 Google Chrome 时返回 KERNEL_NOT_READY，可先查 kernel_status。可选 name（1-64 字符，同环境唯一，重名 → 409 INSTANCE_NAME_CONFLICT）"
    )]
    async fn create_instance(
        &self,
        Parameters(a): Parameters<CreateInstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| {
            self.state
                .instance_service
                .create(&a.environment_id, a.name.as_deref())
        })
        .await
    }

    #[tool(
        description = "列出环境下的全部实例（含 name/状态/端口/pid；name 在同环境内唯一，可用于任务锚定）"
    )]
    async fn list_instances(
        &self,
        Parameters(a): Parameters<EnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.list_by_env(&a.environment_id)).await
    }

    #[tool(description = "查询单个实例详情（状态/pid/CDP 端口/profile 目录）")]
    async fn get_instance(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.get(&a.instance_id)).await
    }

    #[tool(
        description = "查询实例级扩展选择：返回 {instanceId, configured, extensionIds, extensions[]}；configured=false（extensionIds=null）= 未按实例配置、沿用库默认启用（enabled=true）的用户扩展；configured=true 时仅 extensionIds 列入的生效（不受库级 enabled 影响）；extensionIds=[] = 明确不装任何用户扩展；extensions 每项含 id/name/version/type/enabled/status/configurable/selected/locked（enabled=库默认启用状态；system 扩展恒 selected+locked）"
    )]
    async fn get_instance_extensions(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.instance_extensions(&a.instance_id)).await
    }

    #[tool(
        description = "设置实例级扩展选择（PATCH /instances/{id}/extensions）：extensionIds=字符串数组（列入即生效，不受库级 enabled/默认启用影响；[] = 明确不装任何用户扩展）；省略或 null = 重置为未配置（沿用库默认启用的用户扩展）。system 扩展锁定始终加载；未知 id → 400 INVALID_REQUEST 列出缺失 id；运行中实例不即时生效，下一次 start/restart 生效"
    )]
    async fn set_instance_extensions(
        &self,
        Parameters(a): Parameters<SetInstanceExtensionsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| {
            self.state
                .instance_service
                .set_instance_extensions(&a.instance_id, a.extension_ids)
        })
        .await
    }

    #[tool(
        description = "设置实例覆盖色（PATCH /instances/{id}/color）：color = g1..g8（覆盖环境身份色，用于同环境多实例并行区分；同时驱动 Chrome 主题色/头像/系统色标与页面角标）；省略或 null = 清空覆盖、继承环境身份色。非法值（含空串/未知 key）→ 400 INVALID_REQUEST 列出 g1..g8；运行中实例不即时生效，下一次 start/restart 生效"
    )]
    async fn set_instance_color(
        &self,
        Parameters(a): Parameters<SetInstanceColorArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| {
            self.state
                .instance_service
                .set_instance_color(&a.instance_id, a.color.as_deref())
        })
        .await
    }

    #[tool(description = "列出全部代理套组（localMaps / remoteMaps / upstream，规则以规范形态回显）；无参数")]
    async fn list_proxy_sets(&self) -> Result<CallToolResult, ErrorData> {
        run_sync(|| self.state.proxy_set_service.list()).map_err(Into::into)
    }

    #[tool(description = "保存代理套组（省略 id = 新建；有 id = 整组替换，未给的字段清空）。语义同 REST PUT /proxy-sets：规则落库前规范化 + 校验（非法 → 400 INVALID_REQUEST 列字段；upstream 非法 → 400 UPSTREAM_PROXY_INVALID；重名 → 409 PROXY_SET_NAME_CONFLICT；带 id 但不存在 → 404 PROXY_SET_NOT_FOUND）。兼容 {match, targetDir} / {match, target}（含 $1）glob 形态输入。保存后对绑定该套组的运行中实例热推（明文 HTTP 的 maps 与 upstream 在代理层、HTTPS 的 maps 经 CDP Fetch 在页面层，两层同一份匹配语义）：响应 { set, appliedTo, httpsOnly, needsRestart }——appliedTo = 全部生效的实例 id（代理在跑）；httpsOnly = 运行中但未经代理的实例 id（启动时无 hosts 且未绑定套组，Chrome 不带 --proxy-server），HTTPS 映射已生效、明文 HTTP 映射与套组 upstream 需 restart_instance 才生效；needsRestart = 本次不生效、需 restart_instance 的实例 id；三者互斥。优先级：hosts > localMap > remoteMap > 套组 upstream > 全局 upstream > 直连。页面层边界：只覆盖 page / iframe 会话（service worker / worker 发起的请求不经映射），WebSocket 不可映射")]
    async fn save_proxy_set(
        &self,
        Parameters(a): Parameters<SaveProxySetArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let input = crate::application::proxy_set_service::SaveProxySetInput {
            id: a.id,
            name: a.name,
            local_maps: a.local_maps,
            remote_maps: a.remote_maps,
            upstream: a.upstream,
        };
        // 与 REST handler 共用同一编排（保存 → 对绑定实例热推 → {set, appliedTo, httpsOnly, needsRestart}）
        run(|| async {
            let result = self.state.proxy_set_service.save(&input)?;
            let push = self
                .state
                .instance_service
                .push_proxy_policy_to_bound(&result.set.id)
                .await?;
            Ok(serde_json::json!({
                "set": result.set,
                "appliedTo": push.applied_to,
                "httpsOnly": push.https_only,
                "needsRestart": push.needs_restart,
            }))
        })
        .await
    }

    #[tool(description = "删除代理套组。仍被实例绑定 → 409 PROXY_SET_IN_USE（message 列出实例 id，先用 set_instance_proxy_set 解绑）；不存在 → 404 PROXY_SET_NOT_FOUND。返回 { deleted: true, id }")]
    async fn delete_proxy_set(
        &self,
        Parameters(a): Parameters<ProxySetArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| self.state.proxy_set_service.delete(&a.proxy_set_id)).map_err(Into::into)
    }

    #[tool(description = "绑定 / 解绑实例的代理套组（proxySetId 省略 / null / 空串 = 解绑）。套组不存在 → 404 PROXY_SET_NOT_FOUND；实例不存在 → 404 INSTANCE_NOT_FOUND。响应 { instance, proxySetApplied }：instance = 更新后的完整 Instance（含 proxySetId）；proxySetApplied 四态——applied = 代理在跑，明文 HTTP 的 maps + 套组级上游已热更新、HTTPS 的 maps 已在页面层生效（新连接生效，在途连接不重连）；https-only = 实例运行中但未经代理（启动时无 hosts 且未绑定套组，Chrome 不带 --proxy-server），HTTPS 映射已生效、明文 HTTP 映射与套组级上游需 restart_instance 才生效；needs-restart = 本次不生效（代理未运行且页面层无可下发或下发失败），需 restart_instance；not-running = 未运行，下次 start_instance 生效。拿到 https-only / needs-restart 不要当作已全部生效")]
    async fn set_instance_proxy_set(
        &self,
        Parameters(a): Parameters<SetInstanceProxySetArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let set_id = a.proxy_set_id.filter(|s| !s.trim().is_empty());
        run(|| async {
            let (instance, applied) = self
                .state
                .instance_service
                .set_instance_proxy_set(&a.instance_id, set_id.as_deref())
                .await?;
            Ok(serde_json::json!({ "instance": instance, "proxySetApplied": applied }))
        })
        .await
    }


    #[tool(description = "启动已停止的实例（重复 start → 409 INSTANCE_ALREADY_RUNNING）")]
    async fn start_instance(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.start(&a.instance_id)).await
    }

    #[tool(description = "停止实例（优雅终止 Chrome 进程）")]
    async fn stop_instance(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.stop(&a.instance_id)).await
    }

    #[tool(description = "重启实例（stop + start，hosts 重新拉取）")]
    async fn restart_instance(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.restart(&a.instance_id)).await
    }

    #[tool(description = "删除实例（运行中 → 409，先停止）")]
    async fn delete_instance(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.delete(&a.instance_id)).await
    }

    #[tool(
        description = "获取实例 CDP endpoint（含 WebSocket URL，可直接连 Chrome DevTools Protocol 做页面自动化）"
    )]
    async fn get_cdp(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| self.state.instance_service.get_cdp(&a.instance_id)).await
    }

    #[tool(
        description = "发放实例的 CDP 会话（远程/代理访问用，30 分钟有效）：返回 sessionId 与 baseUrl。远程客户端以 baseUrl 代理访问 CDP（GET /json/version 与 /devtools/* WebSocket，webSocketDebuggerUrl 已改写指向代理）；本地直连场景优先 get_cdp。实例须运行中（否则 409）"
    )]
    async fn create_cdp_session(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            self.state
                .instance_service
                .require_cdp_port(&a.instance_id)
                .await?;
            Ok(self.state.sessions.create(&a.instance_id))
        })
        .await
    }

    // ── 标签页 ──────────────────────────────────────────────────────────

    #[tool(description = "列出实例的全部页面标签（id/url/title，仅 page 类型）")]
    async fn list_tabs(
        &self,
        Parameters(a): Parameters<ListTabsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.instance_service.list_tabs(&a.instance_id).await
        })
        .await
    }

    #[tool(description = "在实例中新开标签页并导航到指定 URL")]
    async fn open_tab(
        &self,
        Parameters(a): Parameters<OpenTabArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.instance_service.open_tab(&a.instance_id, &a.url).await
        })
        .await
    }

    #[tool(description = "导航既有标签页到新 URL（new+close 组合近似：丢失旧页历史）")]
    async fn navigate(
        &self,
        Parameters(a): Parameters<NavigateArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .instance_service
                .navigate(&a.instance_id, &a.tab_id, &a.url)
            .await
        })
        .await
    }

    // ── 常驻诊断 ──────────────────────────────────────────────────

    #[tool(
        description = "常驻订阅的 console 环形缓冲（500 条，进程内态重启即清）：console API 输出 + 未捕获异常/unhandledrejection（source: \"exception\"，level=error）+ 页面日志（含资源加载失败）。可选 level（error/warning/info/debug/log）、tab（targetId 按标签页过滤，由 tabs 获得）与 limit（缺省 100）；响应 meta.live=false 表示连接未就绪/已断（entries 为断连前旧数据）"
    )]
    async fn get_console(
        &self,
        Parameters(a): Parameters<ConsoleArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), true).await?;
            self.state.diagnostics.console(
                &a.instance_id,
                a.level.as_deref(),
                a.tab.as_deref(),
                a.limit,
            )
        })
        .await
    }

    #[tool(
        description = "常驻订阅的请求环（1000 条，进程内态重启即清；请求完成/失败时入环）。可选 failedOnly（失败或 HTTP≥400）、tab（targetId 按标签页过滤，由 tabs 获得）与 limit；完整时序与耗时用 get_har"
    )]
    async fn get_network(
        &self,
        Parameters(a): Parameters<NetworkArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), true).await?;
            self.state.diagnostics.network(
                &a.instance_id,
                a.failed_only.unwrap_or(false),
                a.tab.as_deref(),
                a.limit,
            )
        })
        .await
    }

    #[tool(
        description = "读取网络请求的响应体（脱敏后，分页）：仅 bodyState available/partial 的条目可读（404 = requestId 不在环，环为进程内态重启即清；409 = 状态不可读，message 携带 bodyState/bodyReason）。offset/limit 以 UTF-16 code unit 计量且不劈代理对，响应含 totalLength/returned/truncated；body 落环前已脱敏（敏感字段值/Bearer/k=v → [redacted]）"
    )]
    async fn get_network_body(
        &self,
        Parameters(a): Parameters<NetworkBodyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), true).await?;
            self.state
                .diagnostics
                .network_body(&a.instance_id, &a.request_id, a.offset, a.limit)
        })
        .await
    }

    #[tool(
        description = "当前页面 png 截图（base64，复用常驻诊断连接的第一个 http(s) 页面 session）。实例已停止/错误/连接未就绪/无 http 页/后台页 5s 未渲染超时 → 409 DIAGNOSTICS_UNAVAILABLE（超时可重试）"
    )]
    async fn get_screenshot(
        &self,
        Parameters(a): Parameters<ScreenshotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), true).await?;
            self.state.diagnostics.screenshot(&a.instance_id).await
        })
        .await
    }

    #[tool(
        description = "从请求环生成 HAR 1.2 文档（har-recorder 落地点，可直接存档/回放分析）；未采集字段按规范以 -1/空集占位，_targetUrl 标注条目归属页面"
    )]
    async fn get_har(
        &self,
        Parameters(a): Parameters<HarArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), true).await?;
            self.state.diagnostics.har(&a.instance_id)
        })
        .await
    }

    #[tool(
        description = "读取页面绘制/导航里程碑水位（接替已退役的 page-diagnostics LCP/FCP）：按标签页分组返回 tabs[]，每项 {targetId, targetUrl, metrics}，metrics 为 FirstContentfulPaint/LargestContentfulPaint/DomContentLoadedEventEnd/LoadEventEnd 的整数 ms（相对导航起点，尚未发生的键不出现）。多页面时全部返回（不臆造当前页），可用 tab 参数（targetId，由 list_tabs 获得）只看指定页；无 page 会话 → tabs:[]；读不到的会话数以 meta.unreadable 标注。实例已停止/错误 → 409 DIAGNOSTICS_UNAVAILABLE"
    )]
    async fn get_metrics(
        &self,
        Parameters(a): Parameters<MetricsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), true).await?;
            self.state
                .diagnostics
                .metrics(&a.instance_id, a.tab.as_deref())
                .await
        })
        .await
    }

    #[tool(
        description = "实例本地代理的归因观测：hosts 命中统计（host/configuredIp/lastPeerAddr/hits/lastHitAt，仅命中 hosts 映射 IP 的成功转发计数）+ 请求日志尾部（ts/kind/method/host/url/status/durationMs/upstream/error；kind 为 hosts/local-map/remote-map/upstream/direct/error；url 只保留 scheme://host[:port]/path，去掉 query/fragment 防令牌泄漏）+ 证据边界 meta（dropped/capacity/persisted/persistedLines/truncatedLines）。可选 limit（缺省 200，范围 1–1000）与 kind（逗号分隔 hosts/local-map/remote-map/upstream/direct/error 子集，过滤后取尾部 limit；hostsHits 与 meta 仍反映全局）；实例存在但代理未运行 → running=false，并从落盘 JSONL 回读尾部日志（hostsHits 为空、dropped=0、persistedLines=文件总行数；文件不存在为空，不报错）；实例不存在 → 404 INSTANCE_NOT_FOUND。完整证据面请配合 get_network/get_har 使用"
    )]
    async fn get_proxy_stats(
        &self,
        Parameters(a): Parameters<ProxyStatsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            let kinds = crate::api::instances::parse_proxy_kind_filter(a.kind.as_deref())?;
            self.state
                .instance_service
                .proxy_stats(&a.instance_id, a.limit, kinds.as_deref())
                .await
        })
        .await
    }

    #[tool(
        description = "清空实例的代理归因日志（内存环 + 落盘 JSONL 文件，计数归零）；实例不存在 → 404 INSTANCE_NOT_FOUND。实例未运行但存在残留日志文件时也会清空"
    )]
    async fn clear_proxy_logs(
        &self,
        Parameters(a): Parameters<InstanceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            self.state
                .instance_service
                .clear_proxy_logs(&a.instance_id)
                .await
                .map(|_| serde_json::json!({ "ok": true }))
        })
        .await
    }

    // ── 登录态 ──────────────────────────────────────────────────────────

    #[tool(
        description = "环境登录态管理（查询/捕获/重置）。登录主路径 = 实例里登录后关闭实例自动保存（SessionService）；capture 用于显式固化（可选 fromInstanceId 从已停止实例捕获；无 fromInstanceId = 传统母本自我固化，不推荐，母本为空 → 409 SESSION_CAPTURE_FAILED）"
    )]
    async fn login_profile(
        &self,
        Parameters(a): Parameters<LoginProfileArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        match a.action {
            LoginProfileAction::Get => {
                run(|| self.state.profile_service.view(&a.environment_id)).await
            }
            LoginProfileAction::Capture => match a.from_instance_id {
                Some(ins) => {
                    let env = a.environment_id.clone();
                    run(move || async move {
                        self.state
                            .session_service
                            .capture_from_instance(&env, &ins)
                            .await
                    })
                    .await
                }
                None => run(|| self.state.profile_service.capture(&a.environment_id)).await,
            },
            LoginProfileAction::Reset => {
                run(|| self.state.session_service.reset(&a.environment_id)).await
            }
        }
    }

    #[tool(description = "查环境会话身份层：策略/当前代/来源实例/Cookie 数/历史代（回滚观测面）")]
    async fn session_status(
        &self,
        Parameters(a): Parameters<EnvironmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| self.state.session_service.status(&a.environment_id))
    }

    // ── 扩展 ────────────────────────────────────────────────────────────

    #[tool(
        description = "列出已注册扩展（含状态 ready/missing/invalid；system=内置锁定，user=用户注册）"
    )]
    async fn list_extensions(&self) -> Result<CallToolResult, ErrorData> {
        run_sync(|| self.state.extension_service.list())
    }

    #[tool(description = "查询单个扩展详情（manifest 元数据）")]
    async fn get_extension(
        &self,
        Parameters(a): Parameters<ExtensionIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| self.state.extension_service.get(&a.extension_id))
    }

    #[tool(
        description = "注册用户扩展（服务端读 manifest 提取元数据；注册后对新启动实例生效）。path 须为绝对路径；内置目录 → 400 INVALID_REQUEST；同目录已注册（含已禁用行）→ 409 EXTENSION_ALREADY_EXISTS。安全边界：只接受显式注册，无按任意路径加载"
    )]
    async fn register_extension(
        &self,
        Parameters(a): Parameters<RegisterExtensionArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| self.state.extension_service.register(&a.path))
    }

    #[tool(
        description = "设置扩展库级默认启用/禁用（仅影响未按实例配置的实例与新建实例；实例显式选择列入仍生效；system 内置 → 403 EXTENSION_SYSTEM_LOCKED；变化只影响之后启动的实例）"
    )]
    async fn set_extension_enabled(
        &self,
        Parameters(a): Parameters<SetExtensionEnabledArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| {
            self.state
                .extension_service
                .set_enabled(&a.extension_id, a.enabled)
        })
    }

    #[tool(description = "移除扩展注册项（不删源文件；system 内置 → 403）")]
    async fn delete_extension(
        &self,
        Parameters(a): Parameters<ExtensionIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| self.state.extension_service.delete(&a.extension_id))
    }

    #[tool(
        description = "读取扩展运行时配置（可选 environmentId，省略 = 全局默认；未配置 → config: null；未知 environmentId → 404）。仅内置 system 扩展且声明 configFile 才可配置——当前内置扩展均未声明，暂无任何扩展可配置；用户注册的扩展为 Direct Mode，configurable 恒为 false（list_extensions 的 configurable 字段）"
    )]
    async fn get_extension_config(
        &self,
        Parameters(a): Parameters<ExtensionConfigArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| {
            self.state
                .extension_service
                .get_config(&a.extension_id, a.environment_id.as_deref())
        })
    }

    #[tool(
        description = "写入扩展运行时配置（整体覆盖；可选 environmentId 省略 = 全局默认；对新启动实例生效）。config 即扩展自定义 JSON 对象，语法参考 list_extensions 透出的 configDocsUrl。仅内置 system 扩展且声明 configFile 才可配置——当前内置扩展均未声明，暂无任何扩展可配置；用户注册的扩展为 Direct Mode。非法（非对象 / 超 64KB / 扩展不可配置）→ 400 EXTENSION_CONFIG_INVALID"
    )]
    async fn set_extension_config(
        &self,
        Parameters(a): Parameters<SetExtensionConfigArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run_sync(|| {
            let body = a.config.to_string();
            self.state.extension_service.set_config(
                &a.extension_id,
                a.environment_id.as_deref(),
                &body,
            )
        })
    }

    // ── 页面控制 ─────────────────────────────────────────────

    #[tool(
        description = "可访问性树快照（上游风格文本树：- role \"name\" @eN，可交互节点带 @e1..@eN 引用）+ refs_count + generation + hoverScan + cursorScan + removedRefs（本次快照消失的旧引用）。引用是 durable 的：SPA 同文档更新后旧 @eN 仍可用（同 backendNodeId 或按 role/name 唯一匹配恢复）；导航/文档替换后旧引用报 409 PAGE_REF_STALE 时重 snap。跨域 iframe 内容内嵌在 Iframe 节点行下（kit 帧递归，@eN 跨帧连续）；CSS 选择器仍只查主 frame。-d/-i/-c/selector 只影响输出，不降低采集成本；任一帧（含跨域 iframe）元素 >20000 时 cursor 扫描自动跳过（cursorScan: skipped，连带不提升隐藏 input 的 label）。操作循环：snap → 用 @eN 引用 click/fill/press → 页面变化后重 snap（或旧引用报 STALE 时再 snap）"
    )]
    async fn page_snap(
        &self,
        Parameters(a): Parameters<PageSnapArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            let params = crate::application::page_service::SnapParams {
                compact: a.compact.unwrap_or(false),
                interactive: a.interactive.unwrap_or(false),
                depth: a.depth,
                urls: a.urls.unwrap_or(false),
                selector: a.selector.clone(),
            };
            self.state
                .page
                .snap(&a.instance_id, a.tab.as_deref().unwrap_or(""), params)
            .await
        })
        .await
    }

    #[tool(
        description = "原生输入点击（kit ClickPhase：mouseMoved→mousePressed→mouseReleased，非 el.click()；settle + 可见/启用/遮挡校验全开 + 对话框竞速）：target 支持 @eN 引用（上次 page_snap 产生，durable：同文档更新仍可用，报 409 PAGE_REF_STALE 时重 snap）与 CSS 选择器；double=true 双击、right=true 右键（ClickSpec 透传）。不可见/被遮挡 → 422 PAGE_ELEMENT_NOT_VISIBLE / 409 PAGE_ELEMENT_BLOCKED；press 与 release 间弹对话框会自动 accept 并补发 release（结果串标注）。实例须运行中（409 PAGE_SERVICE_UNAVAILABLE）"
    )]
    async fn page_click(
        &self,
        Parameters(a): Parameters<PageClickArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.click(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.target,
                a.double.unwrap_or(false),
                a.right.unwrap_or(false),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "填写输入框：target 支持 @eN 引用（上次 page_snap 产生，durable：同文档更新仍可用，报 409 PAGE_REF_STALE 时重 snap）与 CSS 选择器；聚焦→全选清空→Input.insertText→回读校验，value 空串 = 仅清空。不可编辑 → 422 PAGE_TARGET_NOT_FILLABLE；回读不一致 → 409 PAGE_FILL_VALUE_MISMATCH（写入可能已部分生效，先观察再决定）"
    )]
    async fn page_fill(
        &self,
        Parameters(a): Parameters<PageFillArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.fill(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.target,
                &a.value,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "按键（kit keyDown+keyUp 两段，可打印键 keyDown 带 text）：key 支持 Enter/Tab/Escape/Backspace/Delete/Home/End/PageUp/PageDown/ArrowUp…/Space/F1-F12、单字符、组合键（Control+A / Meta+V / Shift+ArrowDown）；未知键名 → 400 PAGE_KEY_UNKNOWN。F1-F12 带正确 keyCode/code 供页面 JS 识别，但 Chrome 浏览器级快捷键（F5 刷新 / F12 DevTools）不会被 CDP 合成键触发——刷新用 page_reload。可选 target 先聚焦（@eN 引用或 CSS 选择器，统一 kit 解析链）再按键"
    )]
    async fn page_press(
        &self,
        Parameters(a): Parameters<PagePressArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.press(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.key,
                a.target.as_deref(),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "悬停（mouseMoved 到元素中心）：菜单类页面展开 hover 菜单用它，展开后重 page_snap 拿新引用。target 支持 @eN 引用与 CSS 选择器；不可见/disabled → 422 PAGE_ELEMENT_NOT_VISIBLE / PAGE_ELEMENT_DISABLED，被遮挡 → 409 PAGE_ELEMENT_BLOCKED"
    )]
    async fn page_hover(
        &self,
        Parameters(a): Parameters<PageHoverArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .hover(&a.instance_id, a.tab.as_deref().unwrap_or(""), &a.target)
            .await
        })
        .await
    }

    #[tool(
        description = "滚动：target 给 @eN 引用/选择器时滚该元素（scrollBy），省略时滚整页（window.scrollBy）。dx/dy 单位 CSS 像素可负（如 dy=-600 向上滚 600px；dy=0 dx=500 横向滚）。懒加载页面滚动后用 page_wait 等新内容"
    )]
    async fn page_scroll(
        &self,
        Parameters(a): Parameters<PageScrollArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.scroll(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.target.as_deref(),
                a.dx,
                a.dy,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "拖拽（滑块/排序/拖放）：from/to 支持 @eN 引用与 CSS 选择器；轨迹为人类化插值（弧线 + 缓动，非直线瞬移）。两端点须在同一帧内（跨帧 → 422 PAGE_DRAG_CROSS_FRAME）；端点不可见/被遮挡同 click 错误码"
    )]
    async fn page_drag(
        &self,
        Parameters(a): Parameters<PageDragArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.drag(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.from,
                &a.to,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "下拉选择：value 按 option 的 value 或可见文本（label）任一匹配（空串 = 选中空值选项）。原生 <select> 与 role=combobox/listbox 组件（Radix/Headless UI 等）都支持；未命中 → 422 PAGE_SELECT_NO_OPTION（message 列出可用项）；多候选 → 409 PAGE_SELECT_AMBIGUOUS；非选择控件 → 422 PAGE_SELECT_NOT_SELECT"
    )]
    async fn page_select(
        &self,
        Parameters(a): Parameters<PageSelectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.select(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.target,
                &a.value,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "勾选复选框/单选钮：uncheck=true 取消勾选。已处于目标态时 no-op 成功（结果串明示 already）。目标支持 input 本体、关联 label 或内嵌 input 的容器（@eN 引用或 CSS 选择器）。目标不可指针点击（如 display:none 的原生 input）时走 DOM click 回退（结果串明示 via DOM click）；disabled 目标 → 422 PAGE_ELEMENT_DISABLED"
    )]
    async fn page_check(
        &self,
        Parameters(a): Parameters<PageCheckArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.check(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.target,
                a.uncheck.unwrap_or(false),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "触摸轻点（touchStart/touchEnd）：移动端仿真（page_emulate）页面上某些控件只响应 touch 事件时用它替代 page_click。target 支持 @eN 引用与 CSS 选择器；不可见/disabled → 422 PAGE_ELEMENT_NOT_VISIBLE / PAGE_ELEMENT_DISABLED，被遮挡 → 409 PAGE_ELEMENT_BLOCKED"
    )]
    async fn page_tap(
        &self,
        Parameters(a): Parameters<PageTapArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .tap(&a.instance_id, a.tab.as_deref().unwrap_or(""), &a.target)
            .await
        })
        .await
    }

    #[tool(
        description = "轮询等待元素状态（250ms 间隔）：state = visible（缺省）/ hidden / attached / detached，timeout 时长字符串（如 \"10s\"、\"250ms\"，裸数字 = 毫秒，缺省 10s）。选择器语法非法 → 400 INVALID_REQUEST（首轮即报、不轮询）；超时 → 409 PAGE_WAIT_TIMEOUT（附最后观察态与轮询数）"
    )]
    async fn page_wait(
        &self,
        Parameters(a): Parameters<PageWaitArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.wait(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.selector,
                a.state.as_deref(),
                a.timeout.as_deref(),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "查询已自动应答的对话框日志（alert/confirm/prompt/beforeunload 均无条件 accept，prompt 提交默认文本）：返回 cursor + entries（sequence/type/message/handled）；since 游标增量拉取，缓冲上限 32 条。命令期间新弹的对话框会附在成功响应的 dialogs_seen 字段"
    )]
    async fn page_dialogs(
        &self,
        Parameters(a): Parameters<PageDialogsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .dialogs(&a.instance_id, a.tab.as_deref().unwrap_or(""), a.since)
            .await
        })
        .await
    }

    #[tool(
        description = "任意 JS 求值（Runtime.evaluate，returnByValue + awaitPromise）：普通对象/数组 → pretty JSON 字符串，字符串原样，undefined/null → \"undefined\"/\"null\"，数字/布尔 → JS String 形态；BigInt/NaN/Infinity/-0 → 原样（\"10n\"/\"NaN\"）；Symbol 等 Chrome 拒绝按值返回的值 → CDP_COMMAND_FAILED（message 为 CDP 原文）；DOM 节点 / Map / Set / Date / RegExp / Promise 等宿主对象 Chrome 以 {} 返回（与空对象不可区分——已知边界，需要时取其可序列化字段）；\"[unserializable type/subtype: description]\" 标记仅当 Chrome 提供 subtype/description 时出现；页面抛错 → 500 PAGE_EVAL_FAILED（message 为异常描述）。⚠ 高权限：可执行任意 JS——仅在 page 原语（snap/click/fill/press/wait/html）不够用时使用，优先用专用原语"
    )]
    async fn page_eval(
        &self,
        Parameters(a): Parameters<PageEvalArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.eval(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.expression,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "任意 CDP 命令透传（D5 逃生舱）：method + params 原样发送，返回 CDP 原始 result。browser=true 发 browser 级（Target.getTargets 等；不依赖 tab——tab 可省或不存在也不报错，响应 targetId 为 null），缺省发到 tab 的 page session（Runtime/DOM/Input/Emulation 全域可达）。CDP 拒绝/透传失败 → 500 PAGE_RAW_FAILED（message 附方法名与 CDP 原文）。⚠ 最高权限：仅在 page 原语不够用时使用"
    )]
    async fn page_raw(
        &self,
        Parameters(a): Parameters<PageRawArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.raw(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.method,
                a.params.clone().unwrap_or(serde_json::json!({})),
                a.browser.unwrap_or(false),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "读页面 HTML：selector 省略 = 整文档 documentElement.outerHTML；有 = querySelector 命中元素的 outerHTML（未命中 → 404 PAGE_ELEMENT_NOT_FOUND）。大页面响应会很大——优先 page_snap 定位后用 selector 缩小范围"
    )]
    async fn page_html(
        &self,
        Parameters(a): Parameters<PageHtmlArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.html(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.selector.as_deref(),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "视口坐标点击（CSS 像素，三段原生鼠标事件）：无定位/可见性/遮挡校验——坐标即意图，点错不拦。跨域 iframe 内元素（selector/@eN 均不可达）的兜底点击路径，配合 page_type 输入"
    )]
    async fn page_clickxy(
        &self,
        Parameters(a): Parameters<PageClickxyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .clickxy(&a.instance_id, a.tab.as_deref().unwrap_or(""), a.x, a.y)
            .await
        })
        .await
    }

    #[tool(
        description = "循环点击「加载更多」类按钮：selector 存在 → 原生 click（带可见性/遮挡校验）→ 等间隔（缺省 1500ms）→ 直到消失或达 maxClicks（缺省 200）；达上限仍未消失时结果串明示 still present，由调用方决定是否继续"
    )]
    async fn page_loadall(
        &self,
        Parameters(a): Parameters<PageLoadallArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.loadall(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.selector,
                a.interval.as_deref(),
                a.max_clicks,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "向当前焦点元素输入文本（整段一次 insertText，不逐字符往返；\\n/\\r/\\t 走真按键事件 Enter/Tab，无定位无校验）：跨域 iframe 输入的唯一路径（eval/fill 的 selector 均不可达跨域 frame）——先用 page_clickxy 点入 iframe 获得焦点再 type；空文本 → 400"
    )]
    async fn page_type(
        &self,
        Parameters(a): Parameters<PageTypeArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .r#type(&a.instance_id, a.tab.as_deref().unwrap_or(""), &a.text)
            .await
        })
        .await
    }

    #[tool(
        description = "页内导航（同一 tab 的 page session 上 Page.navigate，保留历史——区别于实例级 navigate 的 new+close 组合近似）：等待 load 事件至多 25s，窗口内未见 → loaded:false（导航已开始而非失败，用 page_snap/wait 观察）；若导航触发的是下载而非页面加载，页面不会 load——loaded:false 且下载在后台进行，改用 page_download_wait；同文档导航（#fragment）不触发 load，立即 loaded:true；导航失败（net::ERR_*）→ 500 PAGE_NAV_FAILED；URL 非法 → 400"
    )]
    async fn page_navigate(
        &self,
        Parameters(a): Parameters<PageNavigateArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .navigate(&a.instance_id, a.tab.as_deref().unwrap_or(""), &a.url)
            .await
        })
        .await
    }

    #[tool(
        description = "png 截图：target 省略 = 当前视口整幅；target 为 @eN 引用或 CSS 选择器时截该元素（不滚动页面，clip 文档坐标 + captureBeyondViewport）；full=true 截发起时刻的整文档（captureBeyondViewport，懒加载/虚拟列表未加载内容不在图中——响应 documentHeight 供判断；单边超限截断标 truncated，上限 = 16384 设备像素 ÷ DPR，Retina = 8192 CSS px）。响应 data 为 base64 png；未命中 → 404 PAGE_ELEMENT_NOT_FOUND，full 与 target 同给 → 400；元素区域超光栅面上限（超高长表格）→ 422 PAGE_SCREENSHOT_TOO_LARGE（元素路径不截断、诚实报错；全页路径超限是截断 + truncated，语义不同）"
    )]
    async fn page_screenshot(
        &self,
        Parameters(a): Parameters<PageScreenshotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.screenshot(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.target.as_deref(),
                a.full.unwrap_or(false),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "导航历史后退一步（Page.getNavigationHistory 偏移 + navigateToHistoryEntry）：已在最早条目 → 409 PAGE_NAV_NO_HISTORY。新文档条目等 load 事件；同文档（SPA pushState）条目以历史索引提交 + readyState 为完成信号"
    )]
    async fn page_back(
        &self,
        Parameters(a): Parameters<PageNavHistoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .back(&a.instance_id, a.tab.as_deref().unwrap_or(""))
            .await
        })
        .await
    }

    #[tool(
        description = "导航历史前进一步：已在最新条目 → 409 PAGE_NAV_NO_HISTORY。完成信号双轨同 page_back"
    )]
    async fn page_forward(
        &self,
        Parameters(a): Parameters<PageNavHistoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .forward(&a.instance_id, a.tab.as_deref().unwrap_or(""))
            .await
        })
        .await
    }

    #[tool(
        description = "重载当前页（Page.reload）：ignoreCache=true 跳过缓存；等待 load 事件至多 25s，窗口内未见 → loaded:false（重载已开始而非失败，用 page_snap/wait 观察）"
    )]
    async fn page_reload(
        &self,
        Parameters(a): Parameters<PageReloadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.reload(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.ignore_cache.unwrap_or(false),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "整页 PDF（Page.printToPDF）：landscape 缺省纵向、printBackground 缺省 true、纸张缺省 Letter 8.5×11 英寸（paperWidth/paperHeight 可调，如 A4 = 8.27×11.69）。响应 data 为 base64 pdf"
    )]
    async fn page_pdf(
        &self,
        Parameters(a): Parameters<PagePdfArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.pdf(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.landscape,
                a.print_background,
                a.paper_width,
                a.paper_height,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "快照文本 diff：当前 snap（与 page_snap 同管线，@eN 引用正常演进）↔ 基线的行级 unified diff。响应 { changed, added（新增行数组）, removed（删除行数组）, counts: {added,removed,unchanged}, diff（unified 文本） }；快照超 2MiB 不入滚动基线并标 baselineCleared。diff 不剥 @eN 记号（durable refs 下同文档 ref 稳定，记号漂移即真实变化）；基线给 baseline 参数则只比较不更新滚动基线；首次无基线 = 与空比较（全部 added）"
    )]
    async fn page_diff(
        &self,
        Parameters(a): Parameters<PageDiffArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let params = crate::application::page_service::SnapParams {
            compact: a.compact.unwrap_or(false),
            interactive: false,
            depth: a.depth,
            urls: false,
            selector: a.selector,
        };
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.diff(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                params,
                a.baseline,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "像素 diff：baseline（base64 png）↔ 当前截图（full=true 全页，缺省视口；与 page_screenshot 同管线）。响应 { differing, ratio（差异像素百分比 0-100）, image?（差异图 base64 png：差异红标 + 原图灰阶，仅 differing 时）, dimensionMismatch?（尺寸不一致披露，此时 ratio=100） }；颜色距离阈值 0.1（容忍抗锯齿噪声）"
    )]
    async fn page_diff_shot(
        &self,
        Parameters(a): Parameters<PageDiffShotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.diff_shot(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.full.unwrap_or(false),
                &a.baseline,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "启动性能采样（Chrome tracing，Tracing.start ReportEvents + 采样）：常驻任务不占实例串行锁，采样期间其他 page 命令可正常执行。categories 缺省 = 全家桶（devtools.timeline/v8/blink 等）。同一实例同时只允许一个：重复 → 409 PAGE_PROFILER_ALREADY_ACTIVE；与录屏互斥（录制进行中 → 409 PAGE_RECORD_ALREADY_ACTIVE）。停止用 page_profiler_stop（无需 tab，按 start 锚点路由）"
    )]
    async fn page_profiler_start(
        &self,
        Parameters(a): Parameters<PageProfilerStartArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.profiler_start(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.categories,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "停止采样并落盘：收集 tracing 事件（至多 30s）→ traceEvents JSON 写 out 路径（app 主机；缺省 <实例id>-trace.json）。响应 { result, path, eventCount, warning?, lagged? }——warning（事件超 50 万上限丢弃）/ lagged（事件总线溢出跳过条数）任一存在即 trace 残缺。无运行中 profiler → 409 PAGE_PROFILER_NOT_RUNNING；收集超时 → 504 PAGE_TOOL_TIMEOUT 可重试（tracing 仍 active）；事件流溢出吞掉完成信号 → 504 PAGE_PROFILER_INCOMPLETE（本地状态已终结，重新 start 即可）"
    )]
    async fn page_profiler_stop(
        &self,
        Parameters(a): Parameters<PageProfilerStopArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.profiler_stop(&a.instance_id, a.out).await
        })
        .await
    }

    #[tool(
        description = "启动页录屏（screencast 帧流 → ffmpeg 编码）：file 路径扩展名定容器（.webm/.mp4/.mov…，无扩展名 → 400）；fps 1-60 缺省 30；cursor=true 合成光标（页内覆盖层动画 + click/drag/clickxy 输入采样插值；大视口/高 DPR 下 CPU 不足会报 encoder lag 失败——降 fps / 缩视口 / 关 cursor）。常驻任务不占实例串行锁，录制期间其他 page 命令正常执行。前置 ffmpeg 探测：不可用 → 422 PAGE_RECORD_NO_FFMPEG（message 带安装提示与已搜索路径）；同实例重复 start → 409 PAGE_RECORD_ALREADY_ACTIVE（启动中调 stop 同码「录制正在启动」）；与 profiler 互斥（采样进行中 → 409 PAGE_PROFILER_ALREADY_ACTIVE）。停止用 page_record_stop"
    )]
    async fn page_record_start(
        &self,
        Parameters(a): Parameters<PageRecordStartArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.record_start(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.file,
                a.fps,
                a.cursor.unwrap_or(false),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "停止录屏并结算产物：编码收尾（screencast teardown + ffmpeg flush，可能数秒）→ 响应 { result, path, frames, capturedFrames, fps }；status=true 附 kit 完整终态。无运行中录制 → 409 PAGE_RECORD_NOT_RUNNING（含连接重建/锚点 tab 关闭致废弃，message 披露）"
    )]
    async fn page_record_stop(
        &self,
        Parameters(a): Parameters<PageRecordStopArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .record_stop(&a.instance_id, a.status.unwrap_or(false))
            .await
        })
        .await
    }

    #[tool(
        description = "设备仿真：preset（iphone-14/iphone-se/pixel-7/galaxy-s23/ipad-air/desktop-1080p，自带真实 UA 与 mobile/touch）或 viewport+可选 userAgent/mobile/touch；off=true 恢复。只作用于该 tab 的 page session（与实例级无关）；同一 tab 重复 emulate = 覆盖（未给字段恢复默认）；连接重建/实例重启自然清除。仿真后 viewport 截图尺寸随之变化；page_pdf 输出也按仿真视口排页"
    )]
    async fn page_emulate(
        &self,
        Parameters(a): Parameters<PageEmulateArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let req = crate::domain::emulate::EmulateRequest {
            preset: a.preset,
            viewport: a.viewport.map(|v| crate::domain::emulate::Viewport {
                width: v.width,
                height: v.height,
            }),
            user_agent: a.user_agent,
            mobile: a.mobile,
            touch: a.touch,
            off: a.off.unwrap_or(false),
        };
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .emulate(&a.instance_id, a.tab.as_deref().unwrap_or(""), req)
            .await
        })
        .await
    }

    #[tool(
        description = "表格结构化提取（QA 常用：订单列表/查询结果 → JSON）：target 省略 = 主文档内最大表格自动发现，也支持 @eN 引用与 CSS 选择器（仅 table/[role=table|grid|treegrid]，非表格 → 422 PAGE_EXTRACT_NOT_A_TABLE）。响应 { columns, rows, coverage, meta }：rows 单元格 null = 被合并覆盖/空位、\"\" = 真实空单元格；coverage.datasetComplete 只有 unknown/incomplete（永不装作取全——aria-rowcount 超出可见行/预算 10000 截断/空 tbody 均标 incomplete 并给 reasons）；合并单元格锚点在 meta.spans"
    )]
    async fn page_extract(
        &self,
        Parameters(a): Parameters<PageExtractArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.extract(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.target.as_deref(),
            )
            .await
        })
        .await
    }

    #[tool(
        description = "等待下一次下载完成（命令式等待：先调本工具，再另行 click 触发下载；只接收归属该 tab 的下载终态——按 frameId 归属，归属未知时不过滤）：返回 { filePath, fileName, bytes, mimeType, state, url, tab, startedAt, completedAt, verified }（落盘在实例 profile 的 downloads/ 目录；filePath 优先取 Chrome 真实落盘路径，重名时含 \" (1)\"）。失败/取消 → 500 PAGE_DOWNLOAD_FAILED；超时（窗口内无终态）→ 409 PAGE_DOWNLOAD_TIMEOUT；等待期间连接重建 → 409 可重试"
    )]
    async fn page_download_wait(
        &self,
        Parameters(a): Parameters<PageDownloadWaitArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.download_wait(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                a.timeout_ms,
            )
            .await
        })
        .await
    }

    #[tool(
        description = "查询下载终态记录环（最近 20 条：完成/取消/中断均入环，含已被 download-wait 消费的——matched 字段区分；按 tab 归属过滤，只列归属该 tab 或归属未知的条目）；并发下载未被等待者拿走的也在此可查"
    )]
    async fn page_downloads(
        &self,
        Parameters(a): Parameters<PageDownloadsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state
                .page
                .downloads_list(&a.instance_id, a.tab.as_deref().unwrap_or(""))
            .await
        })
        .await
    }

    #[tool(
        description = "上传：把主机文件设入页面 file input（DOM.setFileInputFiles，不拷贝文件，会触发原生 change 事件）。target 非输入框或非 type=file → 422 PAGE_TARGET_NOT_FILE_INPUT；路径非绝对/含符号链接 → 422 PAGE_UPLOAD_PATH_INVALID；不存在 → 404；超 100MB → 422 PAGE_UPLOAD_FILE_TOO_LARGE"
    )]
    async fn page_upload(
        &self,
        Parameters(a): Parameters<PageUploadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        run(|| async {
            ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), false).await?;
            self.state.page.upload(
                &a.instance_id,
                a.tab.as_deref().unwrap_or(""),
                &a.target,
                &a.file_path,
            )
            .await
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ChromeHostMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new(
                "chrome-host",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "chrome-host：为 AI Agent 提供完全隔离的 Chrome 实例编排。\
                 典型闭环：create_instance → open_tab → list_tabs 读页面标题；\
                 需要登录态时在实例里人工登录后关闭实例即自动保存。\
                 业务错误以 isError + {code,message,status} 结构化返回，可据此重试或换路径。",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 工具清单与参数默认：内含实例扩展读写、实例覆盖色、代理套组四工具；extensionIds 省略/null 均
    /// 反序列化为 None（重置为未配置），数组（含 []）原样保留；代理套组参数 camelCase 且可选字段缺省 None。
    #[test]
    fn tool_router_includes_instance_extensions_and_args_default() {
        let tools = ChromeHostMcp::tool_router().list_all();
        assert_eq!(tools.len(), 79, "MCP 工具总数须与 MCP.md / skill 计数一致");
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(names.contains(&"get_instance_extensions"), "{names:?}");
        assert!(names.contains(&"set_instance_extensions"), "{names:?}");
        assert!(names.contains(&"set_instance_color"), "{names:?}");
        for t in ["list_proxy_sets", "save_proxy_set", "delete_proxy_set", "set_instance_proxy_set"] {
            assert!(names.contains(&t), "{t} 须注册: {names:?}");
        }
        // 代理套组参数：camelCase；可选项缺省 / null 均 None（= 清空 / 解绑）
        let save_min: SaveProxySetArgs = serde_json::from_value(json!({ "name": "离线包" })).unwrap();
        assert!(save_min.id.is_none() && save_min.local_maps.is_none() && save_min.upstream.is_none());
        let save_null: SaveProxySetArgs = serde_json::from_value(
            json!({ "name": "x", "localMaps": null, "remoteMaps": null, "upstream": null }),
        )
        .unwrap();
        assert!(save_null.local_maps.is_none() && save_null.remote_maps.is_none() && save_null.upstream.is_none());
        let save_maps: SaveProxySetArgs = serde_json::from_value(json!({
            "name": "x",
            "localMaps": [{ "match": "http://example.com/app/*", "targetDir": "/d" }],
            "upstream": { "scheme": "http", "host": "127.0.0.1", "port": 8899 }
        }))
        .unwrap();
        assert_eq!(save_maps.local_maps.as_ref().map(Vec::len), Some(1), "glob 形态对象原样透传到 domain");
        assert!(save_maps.upstream.is_some());
        let unbind: SetInstanceProxySetArgs = serde_json::from_value(json!({ "instanceId": "ins_1" })).unwrap();
        assert_eq!(unbind.proxy_set_id, None, "省略 proxySetId = 解绑");
        let bind: SetInstanceProxySetArgs =
            serde_json::from_value(json!({ "instanceId": "ins_1", "proxySetId": "ps_1" })).unwrap();
        assert_eq!(bind.proxy_set_id.as_deref(), Some("ps_1"));
        let del: ProxySetArgs = serde_json::from_value(json!({ "proxySetId": "ps_1" })).unwrap();
        assert_eq!(del.proxy_set_id, "ps_1");

        let color_missing: SetInstanceColorArgs =
            serde_json::from_value(json!({ "instanceId": "ins_1" })).unwrap();
        assert_eq!(color_missing.color, None, "省略 color = 继承环境身份色");
        let color_null: SetInstanceColorArgs =
            serde_json::from_value(json!({ "instanceId": "ins_1", "color": null })).unwrap();
        assert_eq!(color_null.color, None, "null = 继承环境身份色");
        let color_set: SetInstanceColorArgs =
            serde_json::from_value(json!({ "instanceId": "ins_1", "color": "g5" })).unwrap();
        assert_eq!(color_set.color.as_deref(), Some("g5"));

        let missing: SetInstanceExtensionsArgs =
            serde_json::from_value(json!({ "instanceId": "ins_1" })).unwrap();
        assert_eq!(missing.extension_ids, None, "省略 extensionIds = 重置未配置");
        let null: SetInstanceExtensionsArgs =
            serde_json::from_value(json!({ "instanceId": "ins_1", "extensionIds": null })).unwrap();
        assert_eq!(null.extension_ids, None, "null = 重置未配置");
        let empty: SetInstanceExtensionsArgs =
            serde_json::from_value(json!({ "instanceId": "ins_1", "extensionIds": [] })).unwrap();
        assert_eq!(empty.extension_ids, Some(vec![]), "[] 是明确不装（非 None）");
        let subset: SetInstanceExtensionsArgs = serde_json::from_value(
            json!({ "instanceId": "ins_1", "extensionIds": ["ext_a", "ext_b"] }),
        )
        .unwrap();
        assert_eq!(
            subset.extension_ids,
            Some(vec!["ext_a".to_string(), "ext_b".to_string()])
        );
    }

    #[test]
    fn auto_start_arg_accepts_snake_and_camel_and_defaults_off() {
        let a: PageSnapArgs =
            serde_json::from_value(serde_json::json!({"instanceId": "ins_1", "auto_start": true}))
                .unwrap();
        assert_eq!(a.auto_start, Some(true), "JSON 字段 auto_start 必须生效");

        let a: PageSnapArgs =
            serde_json::from_value(serde_json::json!({"instanceId": "ins_1", "autoStart": true}))
                .unwrap();
        assert_eq!(a.auto_start, Some(true), "兼容 camelCase 别名");

        let a: OpenTabArgs =
            serde_json::from_value(serde_json::json!({"instanceId": "ins_1", "url": "https://example.com"}))
                .unwrap();
        assert_eq!(a.auto_start, None, "未传 auto_start 默认关闭");

        let a: NavigateArgs = serde_json::from_value(serde_json::json!({
            "instanceId": "ins_1", "tabId": "tab_1", "url": "https://example.com", "auto_start": false
        }))
        .unwrap();
        assert_eq!(a.auto_start, Some(false));

        assert!(
            serde_json::from_value::<ListTabsArgs>(
                serde_json::json!({"instanceId": "ins_1", "auto_start": 1})
            )
            .is_err(),
            "非 bool 值必须被拒绝而不是静默 false"
        );

        // 诊断工具 auto_start 参数：snake/camel 都接受，缺省默认关闭
        let c: ConsoleArgs = serde_json::from_value(
            serde_json::json!({"instanceId": "ins_1", "auto_start": true}),
        )
        .unwrap();
        assert_eq!(c.auto_start, Some(true));
        let n: NetworkArgs = serde_json::from_value(
            serde_json::json!({"instanceId": "ins_1", "autoStart": true}),
        )
        .unwrap();
        assert_eq!(n.auto_start, Some(true));
        let b: NetworkBodyArgs = serde_json::from_value(
            serde_json::json!({"instanceId": "ins_1", "requestId": "r1", "auto_start": false}),
        )
        .unwrap();
        assert_eq!(b.auto_start, Some(false));
        let sc: ScreenshotArgs =
            serde_json::from_value(serde_json::json!({"instanceId": "ins_1"})).unwrap();
        assert_eq!(sc.auto_start, None, "诊断工具缺省不自动拉起");
        let h: HarArgs = serde_json::from_value(
            serde_json::json!({"instanceId": "ins_1", "autoStart": true}),
        )
        .unwrap();
        assert_eq!(h.auto_start, Some(true));
        let m: MetricsArgs =
            serde_json::from_value(serde_json::json!({"instanceId": "ins_1"})).unwrap();
        assert_eq!(m.auto_start, None);

        // proxy stats kind 可选参数反序列化
        let p_default: ProxyStatsArgs =
            serde_json::from_value(serde_json::json!({"instanceId": "ins_1"})).unwrap();
        assert_eq!(p_default.kind, None);
        let p_kind: ProxyStatsArgs = serde_json::from_value(
            serde_json::json!({"instanceId": "ins_1", "kind": "hosts,error"}),
        )
        .unwrap();
        assert_eq!(p_kind.kind.as_deref(), Some("hosts,error"));
    }

    /// 接线守卫：35 个 page 工具 + list_tabs/open_tab/navigate + 6 个诊断工具都必须
    /// 在执行原操作前调用 ensure_running_if；工具总数为 74（代理观测与实例扩展工具
    /// 不涉及 autoStart）。
    #[test]
    fn auto_start_is_wired_into_all_page_and_tab_tools() {
        let src = include_str!("mcp.rs");
        assert_eq!(
            src.matches("\n    #[tool(").count(),
            79,
            "MCP 工具总数：72 个既有工具 + 代理归因观测 get_proxy_stats/clear_proxy_logs + 实例扩展 get_instance_extensions/set_instance_extensions + 实例覆盖色 set_instance_color + 代理套组 list_proxy_sets/save_proxy_set/delete_proxy_set/set_instance_proxy_set"
        );
        let tools = [
            "page_snap", "page_click", "page_fill", "page_press", "page_hover", "page_scroll",
            "page_drag", "page_select", "page_check", "page_tap", "page_wait", "page_dialogs",
            "page_eval", "page_raw", "page_html", "page_clickxy", "page_loadall", "page_type",
            "page_navigate", "page_back", "page_forward", "page_reload", "page_screenshot",
            "page_pdf", "page_diff", "page_diff_shot", "page_profiler_start",
            "page_profiler_stop", "page_record_start", "page_record_stop", "page_emulate",
            "page_extract", "page_download_wait", "page_downloads", "page_upload",
            "list_tabs", "open_tab", "navigate",
            "get_console", "get_network", "get_network_body", "get_screenshot", "get_har",
            "get_metrics",
        ];
        let diagnostics = [
            "get_console",
            "get_network",
            "get_network_body",
            "get_screenshot",
            "get_har",
            "get_metrics",
        ];
        for tool in tools {
            let sig = format!("async fn {tool}(");
            let start = src.find(&sig).unwrap_or_else(|| panic!("{tool} 存在"));
            let rest = &src[start..];
            let end = rest.find("\n    #[tool").unwrap_or(rest.len());
            let body = &rest[..end];
            let want_live = diagnostics.contains(&tool);
            let expected = format!(
                "ensure_running_if(&self.state, &a.instance_id, a.auto_start.unwrap_or(false), {want_live})"
            );
            assert!(
                body.contains(&expected),
                "{tool} 必须在执行原操作前调用 ensure_running_if（诊断工具 await_diagnostics={want_live}）"
            );
        }
        // 诊断工具与 REST autoStart 中间件共用同一等待实现/上限，不复制参数
        let auto = include_str!("auto_start.rs");
        assert!(
            auto.contains("pub(crate) async fn await_diagnostics_live")
                && auto.contains("await_live(instance_id, DIAGNOSTICS_LIVE_WAIT)")
                && src.contains("crate::api::auto_start::await_diagnostics_live(state, instance_id)"),
            "MCP 诊断工具与 REST 必须复用同一 await_live 实现与 DIAGNOSTICS_LIVE_WAIT"
        );
        assert!(
            AUTO_START_ARG_DESC.contains("默认 false") && AUTO_START_ARG_DESC.contains("自动拉起"),
            "参数描述需写明默认关闭与自动拉起语义"
        );
    }
}
