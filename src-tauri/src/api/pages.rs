//! page 控制端点：`/api/v1/instances/{id}/page/*`。
//!
//! handler 只做参数解包与透传——tab 路由（targetId / 唯一前缀）、错误分类、
//! 对话框游标、超时预算全部在 [`crate::application::page_service::PageService`]。
//! 响应体为 service 返回原样（与 console/network/screenshot 等
//! 既有端点一致，无额外包裹层）。
//!
//! `tab` 缺省语义（service 侧 `resolve_target("")`）：唯一 page
//! target 时自动选中；多 target → 409 `PAGE_TAB_AMBIGUOUS`，message 列出全部
//! targetId 供显式指定（不猜活跃 tab，避免取错页面）。

use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use super::json::AppJson;
use super::query::AppQuery;
use serde_json::Value;

use crate::error::AppError;

use super::server::ApiState;

/// POST /api/v1/instances/{id}/page/snap —— kit 快照管线（durable refs）。
#[derive(Deserialize)]
pub struct SnapBody {
    /// 目标 tab（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签 409 列出全部）
    pub tab: Option<String>,
    /// --compact：压缩文本树（kit compact_tree）
    #[serde(default)]
    pub compact: Option<bool>,
    /// --interactive：只保留可交互节点
    #[serde(default)]
    pub interactive: Option<bool>,
    /// --depth：渲染深度上限
    #[serde(default)]
    pub depth: Option<u64>,
    /// --urls：link 节点附 url 属性
    #[serde(default)]
    pub urls: Option<bool>,
    /// --selector：只快照该 CSS 选择器命中的子树
    #[serde(default)]
    pub selector: Option<String>,
}

/// POST /api/v1/instances/{id}/page/click —— 原生输入点击（kit
/// interaction 内核；双击/右键经 ClickSpec 透传）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickBody {
    /// 点击目标：@eN ref（上次 snap 产生）或 CSS 选择器
    pub target: String,
    /// 双击（clickCount=2）；缺省 false
    pub double: Option<bool>,
    /// 右键（button=right）；缺省 false（left）
    pub right: Option<bool>,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/hover —— 悬停（mouseMoved）。
#[derive(Deserialize)]
pub struct HoverBody {
    /// 悬停目标：@eN ref 或 CSS 选择器
    pub target: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/scroll —— 滚动（有 target
/// 滚元素、无 target 滚页面；dx/dy 单位 CSS 像素，可负）。
#[derive(Deserialize)]
pub struct ScrollBody {
    /// 滚动目标：@eN ref 或 CSS 选择器；缺省 = 整页滚动
    pub target: Option<String>,
    pub dx: f64,
    pub dy: f64,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/drag —— 拖拽（轨迹插值链，
/// LCG 弧线 + smoothstep，人类化轨迹）。
#[derive(Deserialize)]
pub struct DragBody {
    /// 拖拽起点：@eN ref 或 CSS 选择器
    pub from: String,
    /// 拖拽终点：@eN ref 或 CSS 选择器（与 from 同帧）
    pub to: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/select —— 下拉选择（按
/// value 或可见文本匹配；原生 select 与 role=combobox/listbox 控件）。
#[derive(Deserialize)]
pub struct SelectBody {
    /// 选择目标：@eN ref 或 CSS 选择器
    pub target: String,
    /// 选项 value 或可见文本（label）；空串 = 选中空值选项
    pub value: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/check —— 勾选/取消勾选
///（已处于目标态 = no-op 成功）。复选框/单选钮与关联 label 控件。
#[derive(Deserialize)]
pub struct CheckBody {
    /// 勾选目标：@eN ref 或 CSS 选择器（input 或关联 label）
    pub target: String,
    /// true = 取消勾选；缺省 false = 勾选
    pub uncheck: Option<bool>,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/tap —— 触摸轻点
///（touchStart/touchEnd，移动端仿真页面用 tap 而非 click）。
#[derive(Deserialize)]
pub struct TapBody {
    /// 轻点目标：@eN ref 或 CSS 选择器
    pub target: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/fill —— 聚焦 + 清空 + 输入 + 回读校验。
#[derive(Deserialize)]
pub struct FillBody {
    /// 填写目标：@eN ref 或 CSS 选择器
    pub target: String,
    /// 填入文本；空串 = 仅清空
    pub value: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/press —— 键盘事件（keyDown+keyUp 两段，
/// 可打印键 keyDown 带 text；Ctrl/Meta 组合抑制 text）。
#[derive(Deserialize)]
pub struct PressBody {
    /// 键名：Enter/Tab/单字符/组合键（Control+A 等）；未知 → 400 PAGE_KEY_UNKNOWN
    pub key: String,
    /// 可选聚焦目标：@eN ref 或 CSS 选择器（先 focus 再按键）
    pub target: Option<String>,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/wait —— 轮询等待元素状态。
#[derive(Deserialize)]
pub struct WaitBody {
    pub selector: String,
    /// visible（缺省）/ hidden / attached / detached
    pub state: Option<String>,
    /// 时长字符串："10s" / "250ms" / "500"（裸数字 = ms）；缺省 10s
    pub timeout: Option<String>,
    pub tab: Option<String>,
}

/// GET /api/v1/instances/{id}/page/dialogs —— 对话框缓冲查询（已被自动 accept）。
#[derive(Deserialize)]
pub struct DialogsQuery {
    pub tab: Option<String>,
    /// 游标：只返回 sequence 严格大于 N 的条目；缺省 0 = 全部
    pub since: Option<u64>,
}

/// POST /api/v1/instances/{id}/page/eval —— 任意 JS 求值。
/// ⚠ 高权限：可执行任意 JS，仅在 page 原语
/// 不够用时使用（契约文档已披露）。
#[derive(Deserialize)]
pub struct EvalBody {
    pub expression: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/html —— 读 outerHTML。
#[derive(Deserialize)]
pub struct HtmlBody {
    /// CSS 选择器；缺省 = 整文档 documentElement.outerHTML。未命中 → 404
    pub selector: Option<String>,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/clickxy —— 视口坐标点击。
#[derive(Deserialize)]
pub struct ClickxyBody {
    /// 视口 CSS 像素横/纵坐标（无 locate/hit-test，坐标即意图）
    pub x: f64,
    pub y: f64,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/loadall —— 循环点击直到选择器消失。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadallBody {
    pub selector: String,
    /// 轮询间隔时长字符串："1500ms" / "1.5s" / 裸数字 = ms；缺省 1500ms
    pub interval: Option<String>,
    /// 点击上限；缺省 200（预算 = interval × maxClicks + 30s）
    pub max_clicks: Option<u32>,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/type —— 向当前焦点元素输入文本。
/// 跨域 iframe 输入的唯一路径（eval/fill 的 selector 均不可达跨域 frame）。
#[derive(Deserialize)]
pub struct TypeBody {
    /// 非空文本（空串 → 400）
    pub text: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/navigate —— 页内导航（保留历史）。
/// 与实例级 navigate（new+close 组合，丢历史）的差异见 AGENT-API。
#[derive(Deserialize)]
pub struct NavigateBody {
    /// 目标 URL（http/https 白名单，与实例级 tabs/navigate 同源；非法 → 400）
    pub url: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/back|forward —— 导航历史回退/前进。
#[derive(Deserialize)]
pub struct NavHistoryBody {
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/reload —— 重载当前页。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReloadBody {
    /// true = 跳过缓存（Page.reload ignoreCache）；缺省 false
    pub ignore_cache: Option<bool>,
    /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签 409 列出全部）
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/screenshot —— 元素/视口/全页 png 截图
/// （full 形态即全页截图）。
#[derive(Deserialize)]
pub struct ScreenshotBody {
    /// 截图目标：@eN ref（上次 snap 产生）或 CSS 选择器；缺省 = 当前视口整幅。
    /// 元素路径（kit screenshot.rs）：不滚动页面，clip 文档坐标 +
    /// captureBeyondViewport（可截屏外元素）
    pub target: Option<String>,
    /// true = 全页截图：截发起时刻的整文档（clip 全文档 + captureBeyondViewport，
    /// 不滚动页面）；与 target 互斥（同给 → 400）。单边超限截断并标 truncated
    /// （上限 = 16384 设备像素 ÷ DPR，Retina DPR2 = 8192 CSS px）；响应带
    /// width/height/documentWidth/documentHeight（尺寸源 = getLayoutMetrics
    /// cssContentSize，与 kit clip 同源）。
    pub full: Option<bool>,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/pdf —— 整页 PDF。
/// camelCase 纸张参数（paperWidth/paperHeight 英寸），缺省 Letter 8.5×11。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfBody {
    pub tab: Option<String>,
    /// 横向打印；缺省 false
    pub landscape: Option<bool>,
    /// 打印背景；缺省 true
    pub print_background: Option<bool>,
    /// 纸宽英寸；缺省 8.5
    pub paper_width: Option<f64>,
    /// 纸高英寸；缺省 11
    pub paper_height: Option<f64>,
}

/// POST /api/v1/instances/{id}/page/emulate 的 viewport 子对象。
#[derive(Deserialize)]
pub struct ViewportBody {
    /// 视口宽（CSS 像素，正整数）
    pub width: i64,
    /// 视口高（CSS 像素，正整数）
    pub height: i64,
}

/// POST /api/v1/instances/{id}/page/emulate —— 设备仿真。
/// 三形态互斥：preset（预设名，未知 → 422 PAGE_EMULATE_UNKNOWN_PRESET）/
/// viewport+可选 userAgent/mobile/touch / off=true 清除。仿真只作用于
/// 指定 tab 的 page session（与实例级无关）；重复 emulate = 覆盖。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmulateBody {
    pub preset: Option<String>,
    pub viewport: Option<ViewportBody>,
    pub user_agent: Option<String>,
    /// 自定义视口缺省 false（预设形态自带表值）
    pub mobile: Option<bool>,
    pub touch: Option<bool>,
    /// true = 清除全部仿真（viewport / UA / touch）
    #[serde(default)]
    pub off: bool,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/download-wait —— 等待下一次下载完成。
/// 命令式等待：先调本端点再触发点击。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadWaitBody {
    /// 等待窗口（毫秒）；缺省 30s
    pub timeout_ms: Option<u64>,
    pub tab: Option<String>,
}

/// GET /api/v1/instances/{id}/page/downloads —— 下载终态记录环查询。
#[derive(Deserialize)]
pub struct DownloadsQuery {
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/upload —— 主机文件设入 file input。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadBody {
    /// file input 目标：@eN ref 或 CSS 选择器（非 file input → 422）
    pub target: String,
    /// 主机本地绝对路径（拒符号链接；≤100MB；不存在 → 404）
    pub file_path: String,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/diff —— 快照文本 diff：当前
/// snap ↔ 基线的行级 unified diff。无 baseline = 与 per-tab 滚动基线
///（上次无显式 baseline 的 diff 快照）比较并更新之；有 baseline = 显式
/// 基线文本，只比较不更新。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffBody {
    pub tab: Option<String>,
    /// 只快照该 CSS 选择器命中子树（与 snap --selector 同源）
    pub selector: Option<String>,
    /// 压缩输出（与 snap --compact 同源）
    pub compact: Option<bool>,
    /// 渲染深度上限
    pub depth: Option<usize>,
    /// 显式基线文本：上次 diff --json 的 diff 输入方（或自备）；给定则
    /// 只比较不更新滚动基线。缺省 = 与服务端滚动基线比较
    pub baseline: Option<String>,
}

/// POST /api/v1/instances/{id}/page/diff-shot —— 像素 diff：base64
/// png 基线 ↔ 服务端当前截图 → kit 像素 diff。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffShotBody {
    pub tab: Option<String>,
    /// true = 当前侧用全页截图（缺省视口）
    pub full: Option<bool>,
    /// 基线截图（base64 png，必填；尺寸与当前不一致 → differing + 100%
    /// + dimensionMismatch 披露）
    pub baseline: String,
}

/// POST /api/v1/instances/{id}/page/profiler/start —— 启动性能采样。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilerStartBody {
    pub tab: Option<String>,
    /// 追踪分类（数组；缺省 = kit 全家桶：devtools.timeline/v8/blink 等）
    pub categories: Option<Vec<String>>,
}

/// POST /api/v1/instances/{id}/page/profiler/stop —— 停止采样并落盘。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilerStopBody {
    /// 落盘路径（服务端主机；缺省 <实例id>-trace.json）
    pub out: Option<String>,
}

/// POST /api/v1/instances/{id}/page/record/start —— 启动页录屏。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordStartBody {
    /// 输出文件路径（服务端主机；扩展名定容器：.webm/.mp4/.mov…；
    /// 无扩展名 → 400）
    pub file: String,
    /// 采样率（1-60；缺省 30）
    pub fps: Option<u32>,
    /// 合成光标覆盖层（页内 JS 动画 + Rust 侧输入采样插值）
    pub cursor: Option<bool>,
    pub tab: Option<String>,
}

/// POST /api/v1/instances/{id}/page/record/stop —— 停止录屏并结算产物。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordStopBody {
    /// 附 kit 完整终态（capture 模式/设备缩放等披露字段）
    pub status: Option<bool>,
}

pub async fn snap(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<SnapBody>,
) -> Result<Json<Value>, AppError> {
    let depth = match body.depth {
        Some(d) if d > usize::MAX as u64 => {
            return Err(AppError::invalid_request(format!(
                "depth 超出上限（got {d}）"
            )))
        }
        d => d.map(|d| d as usize),
    };
    let params = crate::application::page_service::SnapParams {
        compact: body.compact.unwrap_or(false),
        interactive: body.interactive.unwrap_or(false),
        depth,
        urls: body.urls.unwrap_or(false),
        selector: body.selector,
    };
    let resp = state
        .page
        .snap(&id, body.tab.as_deref().unwrap_or(""), params)
        .await?;
    Ok(Json(resp))
}

pub async fn click(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ClickBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .click(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.target,
            body.double.unwrap_or(false),
            body.right.unwrap_or(false),
        )
        .await?;
    Ok(Json(resp))
}

pub async fn hover(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<HoverBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .hover(&id, body.tab.as_deref().unwrap_or(""), &body.target)
        .await?;
    Ok(Json(resp))
}

pub async fn scroll(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ScrollBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .scroll(
            &id,
            body.tab.as_deref().unwrap_or(""),
            body.target.as_deref(),
            body.dx,
            body.dy,
        )
        .await?;
    Ok(Json(resp))
}

pub async fn drag(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<DragBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .drag(&id, body.tab.as_deref().unwrap_or(""), &body.from, &body.to)
        .await?;
    Ok(Json(resp))
}

pub async fn select(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<SelectBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .select(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.target,
            &body.value,
        )
        .await?;
    Ok(Json(resp))
}

pub async fn check(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<CheckBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .check(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.target,
            body.uncheck.unwrap_or(false),
        )
        .await?;
    Ok(Json(resp))
}

pub async fn tap(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<TapBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .tap(&id, body.tab.as_deref().unwrap_or(""), &body.target)
        .await?;
    Ok(Json(resp))
}

pub async fn fill(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<FillBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .fill(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.target,
            &body.value,
        )
        .await?;
    Ok(Json(resp))
}

pub async fn press(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<PressBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .press(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.key,
            body.target.as_deref(),
        )
        .await?;
    Ok(Json(resp))
}

pub async fn wait(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<WaitBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .wait(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.selector,
            body.state.as_deref(),
            body.timeout.as_deref(),
        )
        .await?;
    Ok(Json(resp))
}

pub async fn dialogs(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<DialogsQuery>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .dialogs(&id, q.tab.as_deref().unwrap_or(""), q.since)
        .await?;
    Ok(Json(resp))
}

pub async fn eval(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<EvalBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .eval(&id, body.tab.as_deref().unwrap_or(""), &body.expression)
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/raw —— 任意 CDP 命令透传（逃生舱）。
/// ⚠ 最高权限：可发任意 CDP 命令（含 Input/Emulation 等域），仅排查未覆盖
/// 场景时使用。CDP 拒绝/透传失败 → 500 PAGE_RAW_FAILED（原文透传）。
#[derive(Deserialize)]
pub struct RawBody {
    /// CDP 方法名（如 "Emulation.setDeviceMetricsOverride"）
    pub method: String,
    /// 命令参数；缺省 = 空对象
    pub params: Option<Value>,
    pub tab: Option<String>,
    /// true = 发 browser 级（Target.getTargets 等）；缺省 false = tab 的 page session。
    /// browser 级不依赖 tab：tab 可省或不存在也不报错（响应 targetId 为 null）
    #[serde(default)]
    pub browser: bool,
}

pub async fn raw(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<RawBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .raw(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.method,
            body.params.unwrap_or(serde_json::json!({})),
            body.browser,
        )
        .await?;
    Ok(Json(resp))
}

pub async fn html(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<HtmlBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .html(
            &id,
            body.tab.as_deref().unwrap_or(""),
            body.selector.as_deref(),
        )
        .await?;
    Ok(Json(resp))
}

pub async fn clickxy(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ClickxyBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .clickxy(&id, body.tab.as_deref().unwrap_or(""), body.x, body.y)
        .await?;
    Ok(Json(resp))
}

pub async fn loadall(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<LoadallBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .loadall(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.selector,
            body.interval.as_deref(),
            body.max_clicks,
        )
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/intercept —— Fetch 会话层拦截规则集
/// 整表替换。body 即规则集 `{ "rules": [...], "tab?": ... }`（空 rules = 清空）。
/// 生命周期绑定 page 控制连接：重建后自动失效（GET 披露 liveSince=null）。
pub async fn intercept_set(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<Value>,
) -> Result<Json<Value>, AppError> {
    let tab = body.get("tab").and_then(Value::as_str).unwrap_or("");
    let resp = state.page.intercept_set(&id, tab, &body).await?;
    Ok(Json(resp))
}

/// GET /api/v1/instances/{id}/page/intercept —— 规则状态 + 干预记录环。
#[derive(Deserialize)]
pub struct InterceptQuery {
    pub tab: Option<String>,
}

pub async fn intercept_get(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<InterceptQuery>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .intercept_get(&id, q.tab.as_deref().unwrap_or(""))
        .await?;
    Ok(Json(resp))
}

pub async fn r#type(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<TypeBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .r#type(&id, body.tab.as_deref().unwrap_or(""), &body.text)
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/navigate —— 页内导航（page session 上
/// Page.navigate，保留历史；等待 load 事件，窗口内未见 → loaded:false）。
pub async fn navigate(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<NavigateBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .navigate(&id, body.tab.as_deref().unwrap_or(""), &body.url)
        .await?;
    Ok(Json(resp))
}

pub async fn screenshot(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ScreenshotBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .screenshot(
            &id,
            body.tab.as_deref().unwrap_or(""),
            body.target.as_deref(),
            body.full.unwrap_or(false),
        )
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/back —— 历史后退（无更早条目 → 409
/// PAGE_NAV_NO_HISTORY）。
pub async fn back(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<NavHistoryBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .back(&id, body.tab.as_deref().unwrap_or(""))
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/forward —— 历史前进（无更晚条目 → 409
/// PAGE_NAV_NO_HISTORY）。
pub async fn forward(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<NavHistoryBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .forward(&id, body.tab.as_deref().unwrap_or(""))
        .await?;
    Ok(Json(resp))
}

pub async fn pdf(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<PdfBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .pdf(
            &id,
            body.tab.as_deref().unwrap_or(""),
            body.landscape,
            body.print_background,
            body.paper_width,
            body.paper_height,
        )
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/diff —— 快照文本 diff。
pub async fn diff(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<DiffBody>,
) -> Result<Json<Value>, AppError> {
    let params = crate::application::page_service::SnapParams {
        compact: body.compact.unwrap_or(false),
        interactive: false,
        depth: body.depth,
        urls: false,
        selector: body.selector,
    };
    let resp = state
        .page
        .diff(
            &id,
            body.tab.as_deref().unwrap_or(""),
            params,
            body.baseline,
        )
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/diff-shot —— 像素 diff。
pub async fn diff_shot(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<DiffShotBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .diff_shot(
            &id,
            body.tab.as_deref().unwrap_or(""),
            body.full.unwrap_or(false),
            &body.baseline,
        )
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/profiler/start —— 启动性能采样。
pub async fn profiler_start(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ProfilerStartBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .profiler_start(&id, body.tab.as_deref().unwrap_or(""), body.categories)
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/profiler/stop —— 停止采样并落盘。
pub async fn profiler_stop(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ProfilerStopBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state.page.profiler_stop(&id, body.out).await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/record/start —— 启动页录屏。
pub async fn record_start(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<RecordStartBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .record_start(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.file,
            body.fps,
            body.cursor.unwrap_or(false),
        )
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/record/stop —— 停止录屏并结算产物。
pub async fn record_stop(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<RecordStopBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .record_stop(&id, body.status.unwrap_or(false))
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/reload —— 重载（等待语义同 navigate）。
pub async fn reload(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ReloadBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .reload(
            &id,
            body.tab.as_deref().unwrap_or(""),
            body.ignore_cache.unwrap_or(false),
        )
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/extract —— 表格结构化提取。
#[derive(Deserialize)]
pub struct ExtractBody {
    /// 表格目标：@eN 引用或 CSS 选择器；缺省 = 主文档内最大表格自动发现。
    ///命中但非 table/[role=table|grid|treegrid] → 422 PAGE_EXTRACT_NOT_A_TABLE
    pub target: Option<String>,
    pub tab: Option<String>,
}

pub async fn extract(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<ExtractBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .extract(
            &id,
            body.tab.as_deref().unwrap_or(""),
            body.target.as_deref(),
        )
        .await?;
    Ok(Json(resp))
}

pub async fn emulate(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<EmulateBody>,
) -> Result<Json<Value>, AppError> {
    let req = crate::domain::emulate::EmulateRequest {
        preset: body.preset,
        viewport: body.viewport.map(|v| crate::domain::emulate::Viewport {
            width: v.width,
            height: v.height,
        }),
        user_agent: body.user_agent,
        mobile: body.mobile,
        touch: body.touch,
        off: body.off,
    };
    let resp = state
        .page
        .emulate(&id, body.tab.as_deref().unwrap_or(""), req)
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/download-wait —— 等待下一次下载完成。
/// 语义：命令式等待（从调用时刻起算，先调 wait 再触发点击）；返回
/// { filePath, fileName, bytes, mimeType, ... }；失败/取消 → 500
/// PAGE_DOWNLOAD_FAILED，超时（无终态）→ 409 PAGE_DOWNLOAD_TIMEOUT。
pub async fn download_wait(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<DownloadWaitBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .download_wait(&id, body.tab.as_deref().unwrap_or(""), body.timeout_ms)
        .await?;
    Ok(Json(resp))
}

/// GET /api/v1/instances/{id}/page/downloads —— 下载终态记录环（最近 20 条）。
pub async fn downloads(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppQuery(q): AppQuery<DownloadsQuery>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .downloads_list(&id, q.tab.as_deref().unwrap_or(""))
        .await?;
    Ok(Json(resp))
}

/// POST /api/v1/instances/{id}/page/upload —— 主机文件设入 file input。
/// DOM.setFileInputFiles（chooser 模式），不拷贝文件（CDP 直接引用主机路径）。
pub async fn upload(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    AppJson(body): AppJson<UploadBody>,
) -> Result<Json<Value>, AppError> {
    let resp = state
        .page
        .upload(
            &id,
            body.tab.as_deref().unwrap_or(""),
            &body.target,
            &body.file_path,
        )
        .await?;
    Ok(Json(resp))
}
