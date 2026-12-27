//! 常驻诊断服务：实例级 watcher 生命周期 + 查询投影。
//!
//! 形态：launch 置 running 后 spawn（不阻塞启动路径）；browser 级常驻 WS +
//! `Target.setAutoAttach(flatten)` —— console/network 事件都是 per-session 维度，
//! 按 target 归属环形缓冲（domain/diagnostics.rs，进程内态重启即清）。
//! 断线指数退避重连（1s 起步、15s 封顶、连上即重置）；实例退出/删除/重启由
//! 代际守卫（AtomicBool）+ 存活检查双路回收，退出即 drop 缓冲防泄漏。
//!
//! 共存纪律：常驻连接只订阅不操作（autoAttach/enable 之外仅截图的
//! Page.captureScreenshot 与 metrics 查询的只读 Runtime.evaluate），与 agent
//! 自建的 CDP 会话天然互不干扰。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use crate::domain::diagnostics::{
    build_har, settle_body, ApplyOutcome, BodyPayload, BodyState, DiagBuffer, NetworkBodyView,
    QueryResult, RingStats, SettledBody, TabMetrics, NETWORK_SCOPE_COMPLETED, REASON_NO_DATA,
    REASON_TIMEOUT,
};
use crate::domain::instance::InstanceStatus;
use crate::error::AppError;
use crate::infrastructure::cdp::session::release_parked;
use crate::infrastructure::cdp::ws::CdpConnection;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;
use crate::infrastructure::lock::lock_or_poison;

const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(15);
/// 查询投影的缺省/上限条数（防一次拖全环）
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1000;

/// body 拉取预算：并发 in-flight ≤4（CdpConnection::send 支持 &self 并发，
/// 常驻事件流不被拉取堵死）；排队上限（溢出即诚实归因 no-data，不堆积）；
/// 单条超时 ~2.5s（远低于命令通道 15s，防慢拉取占住并发槽）
const BODY_FETCH_CONCURRENCY: usize = 4;
const BODY_BACKLOG_CAP: usize = 64;
const BODY_FETCH_TIMEOUT: Duration = Duration::from_millis(2500);
/// body 分页读：offset/limit 以 UTF-16 code unit 计量（JS String 同构）
const BODY_READ_DEFAULT_LIMIT: usize = 8192;
const BODY_READ_MAX_LIMIT: usize = 65536;
/// metrics 现查预算：单页 evaluate 内含 LCP observer 150ms 收口；远低于命令通道 15s，
/// 慢页面/挂起的渲染进程不能把查询拖成十几秒
const METRICS_TIMEOUT: Duration = Duration::from_millis(2500);
/// 截图预算：后台/隐藏 tab 的 Page.captureScreenshot 可能挂到渲染可用；前端诊断抽屉
/// 三请求 Promise.all 任一慢即整体 loading，不能让它吃满命令通道 15s
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(5);
/// [`DiagnosticsService::await_live`] 的轮询间隔：远小于 autoStart 的等待上限，
/// 连接一建立就能放行，又不至于空转打满 registry 锁
const LIVE_POLL_INTERVAL: Duration = Duration::from_millis(40);

/// metrics 求值表达式：页内 Performance API 取绘制/导航里程碑（相对导航起点，整数 ms）。
/// 为什么不用 CDP Performance 域：真机 Chrome 158 实测 `Performance.enable` 后不上报
/// `Performance.metrics` 事件，`Performance.getMetrics` 的 36 项里也没有 FCP/LCP
/// （只有 FirstMeaningfulPaint/DomContentLoaded 且为单调时钟绝对秒）。本表达式与
/// 已退役的 page-diagnostics content.js 同源：paint entries 取 FCP，`buffered:true`
/// 的 PerformanceObserver 取 LCP（观察者回调异步，150ms 后统一收口）。未发生的
/// 里程碑不出现（loadEventEnd 为 0 = 尚未 load）
const PAINT_METRICS_JS: &str = r#"(() => new Promise((resolve) => {
  const out = {};
  try {
    for (const e of performance.getEntriesByType('paint')) {
      if (e.name === 'first-contentful-paint') out.FirstContentfulPaint = Math.round(e.startTime);
    }
    const n = performance.getEntriesByType('navigation')[0];
    if (n) {
      if (n.domContentLoadedEventEnd > 0) out.DomContentLoadedEventEnd = Math.round(n.domContentLoadedEventEnd);
      if (n.loadEventEnd > 0) out.LoadEventEnd = Math.round(n.loadEventEnd);
    }
    if (typeof PerformanceObserver !== 'function') return resolve(out);
    let done = false;
    const finish = () => { if (!done) { done = true; resolve(out); } };
    try {
      const po = new PerformanceObserver((l) => {
        const es = l.getEntries();
        if (es.length) out.LargestContentfulPaint = Math.round(es[es.length - 1].startTime);
      });
      po.observe({ type: 'largest-contentful-paint', buffered: true });
      setTimeout(() => { po.disconnect(); finish(); }, 150);
    } catch (e) { finish(); }
  } catch (e) { resolve(out); }
}))()"#;

fn unavailable(message: impl Into<String>) -> AppError {
    AppError::conflict("DIAGNOSTICS_UNAVAILABLE", message)
}

struct Watched {
    buffer: Arc<Mutex<DiagBuffer>>,
    /// 当前代连接（断线置 None，重连整体替换）；截图查询复用它发命令。
    /// send 为 &self 并发安全，裸 Arc 直发、无锁包裹。
    conn: Mutex<Option<Arc<CdpConnection>>>,
    /// body 拉取并发闸门（≤4 in-flight；排队 = acquire 等待）
    body_gate: Arc<tokio::sync::Semaphore>,
    /// body 拉取排队计数（含 in-flight；超上限溢出即归因 no-data）
    body_backlog: Arc<AtomicUsize>,
    /// 代际守卫：restart 产生新一代后旧代自行退出（防双 watcher 双缓冲）
    current: AtomicBool,
    /// 本代 watcher 挂载时刻（epoch ms）：响应 meta.since 的数据源——早于该
    /// 时刻的数据从未被采集（诚实声明窗口边界，而非留白让调用方误判为「无数据」）
    since_ms: i64,
}

impl Watched {
    fn new() -> Self {
        Watched {
            buffer: Arc::new(Mutex::new(DiagBuffer::default())),
            conn: Mutex::new(None),
            body_gate: Arc::new(tokio::sync::Semaphore::new(BODY_FETCH_CONCURRENCY)),
            body_backlog: Arc::new(AtomicUsize::new(0)),
            current: AtomicBool::new(true),
            since_ms: now_ms(),
        }
    }
}

pub struct DiagnosticsService {
    registry: Arc<Mutex<HashMap<String, Arc<Watched>>>>,
    repo: Arc<InstanceRepository>,
    version: String,
}

impl DiagnosticsService {
    pub fn new(repo: Arc<InstanceRepository>, version: String) -> Self {
        DiagnosticsService {
            registry: Arc::new(Mutex::new(HashMap::new())),
            repo,
            version,
        }
    }

    /// 实例置 running 后由 InstanceService 调用。同步部分只有登记 + spawn，
    /// 绝不阻塞启动路径。同实例重复调用（restart）触发代际切换。
    pub fn spawn(&self, ins_id: &str, port: u16) {
        let mut map = lock_or_poison(&self.registry);
        if let Some(old) = map.get(ins_id) {
            old.current.store(false, Ordering::Relaxed); // 旧代在下一个检查点退出
        }
        let watched = Arc::new(Watched::new());
        map.insert(ins_id.to_string(), Arc::clone(&watched));
        drop(map);

        let repo = Arc::clone(&self.repo);
        let registry = Arc::clone(&self.registry);
        let ins_id = ins_id.to_string();
        // tauri::async_runtime::spawn：调用方既有 async 启动路径，也有 main 的同步
        // 启动段（重启后重挂 watcher），tokio::spawn 在同步上下文会 panic（无 reactor）。
        // tauri runtime 全局常驻，任意线程可调度（与 exit watcher 钩子同款）
        tauri::async_runtime::spawn(async move {
            watch_loop(ins_id, port, repo, registry, watched).await
        });
    }

    fn alive(&self, ins_id: &str) -> bool {
        self.repo
            .get(ins_id)
            .map(|i| i.status != InstanceStatus::Stopped && i.status != InstanceStatus::Error)
            .unwrap_or(false)
    }

    /// 常驻连接是否在手（与响应 `meta.live` 同口径：实例活着 + watcher 登记在表 +
    /// 连接已建立）。退避重连窗口、watcher 刚 spawn 尚未连上、实例已停止均为 false
    pub fn is_live(&self, ins_id: &str) -> bool {
        match self.require(ins_id) {
            Ok(Some(watched)) => lock_or_poison(&watched.conn).is_some(),
            _ => false,
        }
    }

    /// 轮询等待常驻连接就绪，最长 `budget`；返回是否 live。
    /// 用于 autoStart 路径：ensure_running 只等到 CDP 就绪，而 watcher 是实例置
    /// running 之后异步拉起的——不等则首个诊断请求落在「刚启动」窗口（screenshot /
    /// network body 409，console/network 假空）。超时由调用方决定去向
    pub async fn await_live(&self, ins_id: &str, budget: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            if self.is_live(ins_id) {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            tokio::time::sleep_until((now + LIVE_POLL_INTERVAL).min(deadline)).await;
        }
    }

    /// 查询前置：实例活着（否则 409）；watcher 尚未起来/刚重启 → 空数据而非错误
    fn require(&self, ins_id: &str) -> Result<Option<Arc<Watched>>, AppError> {
        if !self.alive(ins_id) {
            return Err(unavailable(format!(
                "实例 {ins_id} 未在运行，常驻诊断仅对运行中实例可用"
            )));
        }
        Ok(lock_or_poison(&self.registry).get(ins_id).cloned())
    }

    /// GET console?level=&limit=&tab=：level 精确匹配（error/warning/info/debug/log）；
    /// tab 按 targetId 归属过滤（环中存在无归属条目时降级全量，meta 标注）。
    /// 响应 meta 恒带证据边界（dropped/capacity/since/live，见 query_response）
    pub fn console(
        &self,
        ins_id: &str,
        level: Option<&str>,
        tab: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value, AppError> {
        let watched = self.require(ins_id)?;
        let limit = limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        let (result, stats, since, live) = match watched {
            Some(w) => {
                // 活采集 = 连接在手（先取后进 buffer 锁，两锁不嵌套）；断线退避重连
                // 窗口内 watcher 仍在登记表，但旧数据不再增长——必须如实声明非活采集
                let live = lock_or_poison(&w.conn).is_some();
                let buf = lock_or_poison(&w.buffer);
                (
                    buf.console_entries(level, tab, limit),
                    buf.console_stats(),
                    Some(w.since_ms),
                    live,
                )
            }
            // 无 watcher = 空投影，但 meta 必须如实声明（since:null + live:false）
            None => (
                empty_result(),
                DiagBuffer::default().console_stats(),
                None,
                false,
            ),
        };
        Ok(query_response(ins_id, result, &stats, since, live, None))
    }

    /// GET metrics?tab=：绘制/导航里程碑水位（FirstContentfulPaint /
    /// LargestContentfulPaint / DomContentLoadedEventEnd / LoadEventEnd，整数 ms，
    /// 相对导航起点），按 tab 分组——每个 page session 一项（attach 序）。多页面
    /// 不带 tab 时「当前页面」无法判定，任取一个是臆造，故全部返回由调用方选择。
    ///
    /// 查询时现查（事件驱动不成立，见 [`PAINT_METRICS_JS`]）：锁内只快照 session
    /// 列表与连接引用，逐 session `Runtime.evaluate` 在锁外进行，不阻塞事件泵。
    /// 单 session 读不到（已 detach / 渲染进程挂起 / 连接重连中）不计入 tabs，
    /// 数量以 `meta.unreadable` 诚实标注；无 page session / 无 watcher → `tabs: []`。
    pub async fn metrics(&self, ins_id: &str, tab: Option<&str>) -> Result<Value, AppError> {
        let watched = self.require(ins_id)?;
        let (tabs, unreadable, since, live) = match watched {
            Some(w) => {
                // 锁内微秒级：session 快照 + 连接引用，不跨 await 持锁
                let sessions = lock_or_poison(&w.buffer).page_sessions(tab);
                let conn = lock_or_poison(&w.conn).clone();
                let mut tabs = Vec::with_capacity(sessions.len());
                let mut unreadable = 0usize;
                // 并发求值：页内脚本有 setTimeout，隐藏标签页被节流到 1s，串行 N 页 ≈ N 秒
                let results = futures_util::future::join_all(sessions.iter().map(|(session_id, _)| async {
                    match &conn {
                        Some(conn) => fetch_paint_metrics(conn, session_id, METRICS_TIMEOUT).await,
                        None => None,
                    }
                }))
                .await;
                for ((session_id, info), metrics) in sessions.into_iter().zip(results) {
                    match metrics {
                        Some(metrics) => tabs.push(TabMetrics {
                            target_id: info.target_id,
                            target_url: info.target_url,
                            metrics,
                        }),
                        None => {
                            unreadable += 1;
                            tracing::debug!(
                                "[diagnostics] 实例 {ins_id} session {session_id} 里程碑读取失败（已 detach 或页面无响应）"
                            );
                        }
                    }
                }
                (tabs, unreadable, Some(w.since_ms), conn.is_some())
            }
            // 无 watcher = 无采集：tabs 空 + since null + live false（与 console 同款）
            None => (Vec::new(), 0, None, false),
        };
        let mut meta = json!({ "since": since, "live": live });
        if let Some(tab) = tab {
            meta["filteredByTab"] = json!(tab);
        }
        if unreadable > 0 {
            meta["unreadable"] = json!(unreadable);
        }
        Ok(json!({ "instanceId": ins_id, "tabs": tabs, "meta": meta }))
    }

    /// GET network?failedOnly=&limit=&tab=：failedOnly = 失败请求或 HTTP ≥400;
    /// tab 按 targetId 归属过滤（同上）。meta 另带 scope:"completed"——
    /// 进行中的请求不可见（完成/失败时才入环）
    pub fn network(
        &self,
        ins_id: &str,
        failed_only: bool,
        tab: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value, AppError> {
        let watched = self.require(ins_id)?;
        let limit = limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        let (result, stats, since, live) = match watched {
            Some(w) => {
                let live = lock_or_poison(&w.conn).is_some();
                let buf = lock_or_poison(&w.buffer);
                (
                    buf.network_entries(failed_only, tab, limit),
                    buf.network_stats(),
                    Some(w.since_ms),
                    live,
                )
            }
            None => (
                empty_result(),
                DiagBuffer::default().network_stats(),
                None,
                false,
            ),
        };
        Ok(query_response(
            ins_id,
            result,
            &stats,
            since,
            live,
            Some(NETWORK_SCOPE_COMPLETED),
        ))
    }

    /// GET har：network 环生成 HAR 1.2 文档原样返回（har-recorder 落地点）。
    /// 证据边界走 HAR 顶层 `_meta` 扩展键（HAR 规范允许 `_` 前缀自定义字段；
    /// 不用 {har, meta} 包裹——会破坏「API 返回 HAR 文档原样」的既有消费方）
    pub fn har(&self, ins_id: &str) -> Result<Value, AppError> {
        let watched = self.require(ins_id)?;
        // 锁内只取快照（条目克隆 + 统计，同一锁内获得 = 一致的点时视图）；
        // HAR 组装（含最高 ~8MiB body 的 base64 编码）在锁外——与 body 结算
        // 同纪律：重活不进 DiagBuffer Mutex，事件泵与查询不被 HAR 生成阻塞
        let (snapshot, stats, since, live) = match watched {
            Some(w) => {
                let live = lock_or_poison(&w.conn).is_some();
                let buf = lock_or_poison(&w.buffer);
                (
                    buf.har_snapshot(),
                    buf.network_stats(),
                    Some(w.since_ms),
                    live,
                )
            }
            None => (
                Vec::new(),
                DiagBuffer::default().network_stats(),
                None,
                false,
            ),
        };
        let mut har = build_har(&snapshot, &self.version);
        har["_meta"] = json!({
            "since": since,
            "live": live,
            "dropped": stats.dropped,
            "capacity": stats.capacity,
            "scope": NETWORK_SCOPE_COMPLETED,
            // 未采集字段的占位语义（HAR 1.2：-1 = not available；空集 = 未采集非确认为空）
            "uncollected": [
                "request/response 的 headersSize、bodySize = -1：未采集（HAR 规范 not available 语义）",
                "timings 的 send/wait/dns/connect/ssl = -1：仅记录总时长（receive），分阶段耗时未采集",
                "headers/queryString/cookies = 空数组：未采集，非确认为空",
                "request body 未采集：仅捕获响应体（文本类 mime 的 response.content.text，脱敏后嵌入）",
                "response.content.text / size：仅 bodyState available/partial 的条目携带 text（partial = 超 256KiB 截断；含非 ASCII 时 base64 + encoding），size = 脱敏+截断后的文本字节数（非原始传输字节）；evicted/unavailable 条目无 text 且 size = -1（body 未保留）——bodyState/bodyReason 见 network 查询",
            ],
        });
        Ok(har)
    }

    /// GET network/{requestId}/body?offset=&limit=：分页读响应体（UTF-16
    /// code unit 计量，不劈代理对）。仅环内 available/partial 条目可读；
    /// requestId 不在环 → 404 NETWORK_BODY_NOT_FOUND（环为进程内态，重启即清）；
    /// 状态不可读 → 409 NETWORK_BODY_UNAVAILABLE（message 携带 bodyState/bodyReason）。
    pub fn network_body(
        &self,
        ins_id: &str,
        request_id: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<Value, AppError> {
        let offset = offset.unwrap_or(0);
        let limit = limit
            .unwrap_or(BODY_READ_DEFAULT_LIMIT)
            .min(BODY_READ_MAX_LIMIT);
        let Some(watched) = self.require(ins_id)? else {
            return Err(AppError::not_found(
                "NETWORK_BODY_NOT_FOUND",
                format!("请求 {request_id} 不在诊断环内（常驻诊断未就绪：实例刚启动或已重启，环内无数据）"),
            ));
        };
        let view = {
            let buf = lock_or_poison(&watched.buffer);
            buf.network_body(request_id, offset, limit)
        };
        let Some(view) = view else {
            return Err(AppError::not_found(
                "NETWORK_BODY_NOT_FOUND",
                format!(
                    "请求 {request_id} 不在诊断环内（可能已被环容量挤出，或实例/应用重启；\
                     requestId 以 network 查询为准）"
                ),
            ));
        };
        if !matches!(view.state, BodyState::Available | BodyState::Partial) {
            let reason = view
                .reason
                .map(|r| format!("，bodyReason: {r}"))
                .unwrap_or_default();
            return Err(AppError::conflict(
                "NETWORK_BODY_UNAVAILABLE",
                format!(
                    "请求 {request_id} 的 body 不可读（bodyState: {}{}）",
                    view.state.as_str(),
                    reason
                ),
            ));
        }
        Ok(body_response(ins_id, request_id, offset, limit, &view))
    }

    /// GET screenshot：复用常驻连接对第一个 http(s) 页面 session 截图（png base64）。
    /// 连接未就绪/无页面/超时 → 409 DIAGNOSTICS_UNAVAILABLE（与查询端点同码同语义）。
    pub async fn screenshot(&self, ins_id: &str) -> Result<Value, AppError> {
        self.screenshot_with_timeout(ins_id, SCREENSHOT_TIMEOUT)
            .await
    }

    /// 超时参数化仅为单测提速（生产恒为 [`SCREENSHOT_TIMEOUT`]，与 body/metrics 同款）
    async fn screenshot_with_timeout(
        &self,
        ins_id: &str,
        timeout: Duration,
    ) -> Result<Value, AppError> {
        let watched = self
            .require(ins_id)?
            .ok_or_else(|| unavailable("常驻诊断连接未就绪（实例刚启动，稍后重试）"))?;
        let shared = lock_or_poison(&watched.conn)
            .clone()
            .ok_or_else(|| unavailable("常驻诊断连接断开重连中，稍后重试"))?;
        let session_id = lock_or_poison(&watched.buffer)
            .pick_page_session()
            .ok_or_else(|| unavailable("无可截图的 http(s) 页面目标"))?;
        let resp: Value = match tokio::time::timeout(
            timeout,
            shared.send(
                "Page.captureScreenshot",
                json!({ "format": "png" }),
                Some(&session_id),
            ),
        )
        .await
        {
            // 外层 timeout drop 掉 send future 是取消安全的（PendingGuard 即时清理）
            Err(_elapsed) => {
                return Err(unavailable("截图超时（页面可能处于后台未渲染）"));
            }
            Ok(Err(e)) => return Err(e),
            Ok(Ok(resp)) => resp,
        };
        let data = resp
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::internal("截图响应缺少 data 字段"))?
            .to_string();
        Ok(json!({ "instanceId": ins_id, "format": "png", "data": data }))
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// body 响应组装：truncated = 窗口未覆盖全文（offset+returned < total），
/// 分页继续读用 offset += returned。bodyReason 仅 unavailable 态携带。
fn body_response(
    ins_id: &str,
    request_id: &str,
    offset: usize,
    limit: usize,
    view: &NetworkBodyView,
) -> Value {
    let mut resp = json!({
        "instanceId": ins_id,
        "requestId": request_id,
        "bodyState": view.state,
        "body": view.slice.text,
        "offset": offset,
        "limit": limit,
        "returned": view.slice.returned,
        "totalLength": view.slice.total,
        "bodyBytes": view.stored_bytes,
        "truncated": offset.saturating_add(view.slice.returned) < view.slice.total,
    });
    if let Some(reason) = view.reason {
        resp["bodyReason"] = json!(reason);
    }
    resp
}

/// body 拉取调度：排队预算（防事件洪峰堆积；溢出即诚实归因 no-data）→
/// 并发闸门（≤4 in-flight）。连接断开（重连窗口）同样归因 no-data，
/// 条目不停畆在悬挂态。
fn dispatch_body_fetch(watched: &Arc<Watched>, session_id: String, request_id: String) {
    if watched.body_backlog.load(Ordering::Relaxed) >= BODY_BACKLOG_CAP {
        lock_or_poison(&watched.buffer).store_body(
            &request_id,
            SettledBody::Unavailable {
                reason: REASON_NO_DATA,
            },
        );
        return;
    }
    watched.body_backlog.fetch_add(1, Ordering::Relaxed);
    let gate = Arc::clone(&watched.body_gate);
    let backlog = Arc::clone(&watched.body_backlog);
    let buffer = Arc::clone(&watched.buffer);
    let conn = lock_or_poison(&watched.conn).clone();
    // 拉取完全异步：事件泵只登记不等待（诊断连接是常驻事件流，不能被 body 拉取堵死）
    tauri::async_runtime::spawn(async move {
        // 排队等待 permit（≤4 并发）；拿到 permit 即退出排队计数
        let _permit = gate.acquire().await;
        backlog.fetch_sub(1, Ordering::Relaxed);
        // 两段式结算（重活锁外化）：① 锁内 mime 快照（短锁）——目标条目
        // 已被并发结算/环溢出挤出则诚实丢弃，网络拉取与解码脱敏全部跳过
        let Some(mime) = lock_or_poison(&buffer).pending_body_mime(&request_id) else {
            return;
        };
        let payload = match conn {
            Some(conn) => {
                fetch_response_body(&conn, &session_id, &request_id, BODY_FETCH_TIMEOUT).await
            }
            None => BodyPayload::Unavailable {
                reason: REASON_NO_DATA,
            },
        };
        // ② 锁外重活：base64 解码 → UTF-8 校验 → 脱敏 → 单条截断。此前全部
        // 发生在 DiagBuffer Mutex 内——大 body 会串行卡死事件泵 apply() 与
        // console/network/har 全部查询，与「常驻事件流不被拉取堵死」相悖
        let settled = settle_body(mime.as_deref(), payload);
        // ③ 锁内轻活：终态入账 + 预算驱逐（最旧先驱；快照-计算-回锁提交
        // 期间账本可能被并发结算推进，驱逐基于锁内最新 body_bytes 重验）
        lock_or_poison(&buffer).store_body(&request_id, settled);
    });
}

/// 单条拉取：getResponseBody（per-session）+ 2.5s 超时预算 → 归因映射。
/// 外层 timeout drop 掉 send future 是取消安全的：ws.rs send 以 Drop guard
/// 即时清理 pending 表项，悬挂请求不再滞留至内层 15s 超时或连接
/// 关闭。timeout 参数化仅为单测提速（生产恒为 [`BODY_FETCH_TIMEOUT`]）。
async fn fetch_response_body(
    conn: &CdpConnection,
    session_id: &str,
    request_id: &str,
    timeout: Duration,
) -> BodyPayload {
    let fut = conn.send::<Value>(
        "Network.getResponseBody",
        json!({ "requestId": request_id }),
        Some(session_id),
    );
    match tokio::time::timeout(timeout, fut).await {
        Err(_elapsed) => BodyPayload::Unavailable {
            reason: REASON_TIMEOUT,
        },
        Ok(Err(_cdp)) => BodyPayload::Unavailable {
            // CDP 拒绝（如 No resource with given identifier）/连接中断：无数据
            reason: REASON_NO_DATA,
        },
        Ok(Ok(v)) => match v.get("body").and_then(Value::as_str) {
            None | Some("") => BodyPayload::Unavailable {
                reason: REASON_NO_DATA,
            },
            Some(body) => BodyPayload::Raw {
                body: body.to_string(),
                base64_encoded: v
                    .get("base64Encoded")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
        },
    }
}

/// 单个 page session 的里程碑现查：`Runtime.evaluate`（awaitPromise + returnByValue）
/// 页内 Performance API → 整数 ms 映射。失败/超时/求值异常 → None（调用方计入
/// meta.unreadable）。外层 timeout drop 掉 send future 是取消安全的（同 body 拉取）
async fn fetch_paint_metrics(
    conn: &CdpConnection,
    session_id: &str,
    timeout: Duration,
) -> Option<serde_json::Map<String, Value>> {
    let fut = conn.send::<Value>(
        "Runtime.evaluate",
        json!({
            "expression": PAINT_METRICS_JS,
            "awaitPromise": true,
            "returnByValue": true,
        }),
        Some(session_id),
    );
    // Runtime.evaluate 的 result = {result: {type, value}, exceptionDetails?}
    let resp = tokio::time::timeout(timeout, fut).await.ok()?.ok()?;
    let value = resp.pointer("/result/value")?;
    let mut metrics = serde_json::Map::new();
    for (k, v) in value.as_object()? {
        // 表达式已对未发生里程碑不出键；0/负值一律视为未发生，不脑补
        if let Some(n) = v.as_i64().filter(|n| *n > 0) {
            metrics.insert(k.clone(), json!(n));
        }
    }
    Some(metrics)
}

/// watcher 未就绪时的空投影（空环过滤任意 tab 结果仍为空，无需降级标注）
fn empty_result<T>() -> QueryResult<T> {
    QueryResult {
        entries: Vec::new(),
        meta: None,
    }
}

/// 查询响应组装：meta 恒在（证据边界契约）——dropped/capacity/since/live 必有，
/// network 另有 scope；请求了 tab 过滤时 TabFilterMeta 字段并入同一对象
fn query_response<T: Serialize>(
    ins_id: &str,
    result: QueryResult<T>,
    stats: &RingStats,
    since: Option<i64>,
    live: bool,
    scope: Option<&str>,
) -> Value {
    let QueryResult { entries, meta } = result;
    let mut m = json!({
        "dropped": stats.dropped,
        "capacity": stats.capacity,
        "since": since,
        "live": live,
    });
    if let Some(scope) = scope {
        m["scope"] = json!(scope);
    }
    if let Some(tf) = meta {
        // TabFilterMeta 为纯数据结构，序列化不会失败
        if let Value::Object(fields) = serde_json::to_value(tf).unwrap_or(Value::Null) {
            for (k, v) in fields {
                m[k] = v;
            }
        }
    }
    json!({ "instanceId": ins_id, "entries": entries, "meta": m })
}

/// watcher 主循环：连接 → 泵事件 → 死亡后退避重连；退出条件（代际失效或实例
/// 不再存活）满足后从登记表移除（仅当仍是当前代，防旧代误删新代条目）
async fn watch_loop(
    ins_id: String,
    port: u16,
    repo: Arc<InstanceRepository>,
    registry: Arc<Mutex<HashMap<String, Arc<Watched>>>>,
    watched: Arc<Watched>,
) {
    let mut backoff = BACKOFF_START;
    loop {
        if !watched.current.load(Ordering::Relaxed) {
            break;
        }
        if !alive(&repo, &ins_id) {
            break;
        }
        match start_session(port, &watched).await {
            Ok(mut rx) => {
                backoff = BACKOFF_START;
                // 重连成功即清账：旧连接的 session/pending 全部
                // 作废（连接私有 sessionId，旧代条目永不随 detach 事件清理），新连接
                // 的 setAutoAttach 会重新 attach + enable 存活页面，不丢数据
                lock_or_poison(&watched.buffer).reset_sessions();
                while let Some(event) = rx.recv().await {
                    if !watched.current.load(Ordering::Relaxed) {
                        break;
                    }
                    let outcome = lock_or_poison(&watched.buffer).apply(&event, now_ms());
                    match outcome {
                        ApplyOutcome::Attach(sid) => enable_session(&watched, &sid).await,
                        ApplyOutcome::BodyFetch {
                            session_id,
                            request_id,
                        } => dispatch_body_fetch(&watched, session_id, request_id),
                        ApplyOutcome::Detach(_) | ApplyOutcome::None => {}
                    }
                }
                // 通道关闭 = reader 结束 = 连接已死；清空连接引用后进入退避重连
                *lock_or_poison(&watched.conn) = None;
                // 退避窗口内 sessions 全是死代：同步清，避免查询端点在此窗口选中
                // 死 session（与重连成功后的清账双保险，也覆盖实例存活但长退避的场景）
                lock_or_poison(&watched.buffer).reset_sessions();
            }
            Err(e) => {
                tracing::warn!("[diagnostics] 实例 {ins_id} 常驻连接建立失败（退避重试）: {e}");
                // start_session 在 connect 成功后即写入 conn、setAutoAttach 失败才早退
                // ——不清会让整个退避窗口 live==true（报活采集却收不到数据）；
                // 与 Ok 路径同款清空，退避期间诚实报非活采集
                *lock_or_poison(&watched.conn) = None;
            }
        }
        if !watched.current.load(Ordering::Relaxed) || !alive(&repo, &ins_id) {
            break;
        }
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, BACKOFF_MAX);
    }
    let mut map = lock_or_poison(&registry);
    if map
        .get(&ins_id)
        .is_some_and(|cur| Arc::ptr_eq(cur, &watched))
    {
        map.remove(&ins_id);
    }
}

fn alive(repo: &InstanceRepository, ins_id: &str) -> bool {
    repo.get(ins_id)
        .map(|i| i.status != InstanceStatus::Stopped && i.status != InstanceStatus::Error)
        .unwrap_or(false)
}

/// 建立常驻连接并挂 autoAttach；事件通道由 reader 侧持有（连接死 → 通道 drop）
async fn start_session(
    port: u16,
    watched: &Watched,
) -> Result<tokio::sync::mpsc::UnboundedReceiver<Value>, AppError> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let conn = CdpConnection::connect_eventing(port, tx).await?;
    let shared = Arc::new(conn);
    *lock_or_poison(&watched.conn) = Some(Arc::clone(&shared));
    // waitForDebuggerOnStart 在 CfT 131 为必填参数（缺省即 -32602 Invalid parameters，
    // 实测确认）。注意 false **并不能**阻止 Chrome 158 对 window.open 弹窗的启动
    // 暂停（与取值无关，见 infrastructure/cdp/session.rs）——暂停由 enable_session
    // 首条的 release 解除；本连接仍是「只订阅不操作」，release 是恢复浏览器默认
    // 行为的例外
    let _: Value = shared
        .send(
            "Target.setAutoAttach",
            json!({ "autoAttach": true, "flatten": true, "waitForDebuggerOnStart": false }),
            None,
        )
        .await?;
    Ok(rx)
}

/// per-session 域启用（console/network/log）。best-effort：失败仅该 session
/// 缺数据，重连后自愈；不因单个 attach 失败拖垮 watcher。不在此重试：本函数在
/// 事件泵内被 .await，重试会让 unbounded 通道堆积、所有 tab 事件停摆（Chrome
/// 真挂了重试也无效），只留 warn 级痕迹。Performance 域不启用：绘制里程碑改为
/// 查询时经页内 Performance API 现查（见 PAINT_METRICS_JS）
async fn enable_session(watched: &Watched, session_id: &str) {
    let Some(shared) = lock_or_poison(&watched.conn).clone() else {
        return;
    };
    // 握手第一步：解除启动挂起（infrastructure/cdp/session.rs）。对 window.open
    // 弹出的 page 这是「opener 的 window.open 能否返回」的开关；其余 target 为
    // no-op。「只订阅不操作」的例外：不发则宿主自身把用户页面卡死。
    if let Err(e) = release_parked(shared.as_ref(), session_id).await {
        tracing::debug!(
            "[diagnostics] session {session_id} runIfWaitingForDebugger 未生效（忽略）: {e}"
        );
    }
    for method in ["Runtime.enable", "Network.enable", "Log.enable"] {
        if let Err(e) = shared.send::<Value>(method, (), Some(session_id)).await {
            let msg = e.to_string();
            // teardown 判定：①文案命中连接/会话消亡；②连接
            // 半开（写成功但不回包）时的超时形态「CDP 命令 X 超时」且连接已被重连/清空
            // （Arc 指针不同 = 本次 enable 所持连接已死，剩余域必然同样失败，逐域
            // 串行 15s 只会占住事件泵刷 WARN）——连接仍活着时的超时保持 WARN（真数据缺口）
            let teardown = is_teardown_error(&msg)
                || (msg.contains("超时（")
                    && lock_or_poison(&watched.conn)
                        .as_ref()
                        .is_none_or(|cur| !Arc::ptr_eq(cur, &shared)));
            if teardown {
                tracing::debug!("[diagnostics] session {session_id} 已随实例停止/连接关闭销毁，跳过 {method}");
                break;
            }
            tracing::warn!("[diagnostics] session {session_id} {method} 失败（该 session 此域缺数据，直到重连）: {e}");
        }
    }
}

/// enable 失败是否属于 teardown 竞态（连接已关闭 / 目标已销毁），见 [`enable_session`。
/// CDP 层错误是字符串形态（`infrastructure/cdp/ws.rs`），只能按文案匹配
fn is_teardown_error(e: &str) -> bool {
    e.contains("连接已关闭")
        || e.contains("closed connection")
        || e.contains("Session with given id not found")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::instance::Instance;
    use crate::infrastructure::cdp::session::RELEASE_PARKED_METHOD;
    use crate::infrastructure::db::client::init_pool;
    use crate::infrastructure::db::schema::init_schema;

    #[test]
    fn teardown_errors_are_classified() {
        // ws.rs 的两种关闭文案 + Chrome 的 session 不存在
        assert!(super::is_teardown_error("CDP 命令 Runtime.enable 被拒绝: CDP 连接已关闭"));
        assert!(super::is_teardown_error("CDP 命令发送失败: Trying to work with closed connection"));
        assert!(super::is_teardown_error("CDP 命令 Runtime.enable 被拒绝: -32001 Session with given id not found."));
        // 真正的数据缺口（连接活着、域被拒）不算 teardown，仍走 WARN
        assert!(!super::is_teardown_error("CDP 命令 Network.enable 被拒绝: -32000 Not allowed"));
    }

    fn setup() -> (Arc<InstanceRepository>, Instance) {
        let dir = std::env::temp_dir().join(format!("cem-diag-svc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = init_pool(&dir.join("test.db")).unwrap();
        init_schema(&pool).unwrap();
        // instances.environment_id 有 FK，先落一条环境行
        let now = chrono::Utc::now().timestamp_millis();
        pool.get()
            .unwrap()
            .execute(
                "INSERT INTO environments (id, name, keep_alive, created_at, updated_at) VALUES ('env_x', 'x', 0, ?1, ?1)",
                rusqlite::params![now],
            )
            .unwrap();
        let repo = Arc::new(InstanceRepository::new(pool));
        let ins = Instance {
            id: "ins_diag".into(),
            name: None,
            environment_id: "env_x".into(),
            login_profile_id: None,
            profile_dir: "/tmp/cem-diag-test-profile".into(),
            pid: None,
            cdp_port: Some(9333),
            proxy_port: None,
            color: None,
            proxy_set_id: None,
            status: InstanceStatus::Running,
            host_rules: None,
            browser_version: None,
            started_at: None,
            stopped_at: None,
            created_at: now,
            updated_at: now,
        };
        repo.insert(&ins).unwrap();
        (repo, ins)
    }

    /// 查询门卫：未运行 → 409；运行中但 watcher 未起（刚启动）→ 空数据而非错误
    #[test]
    fn require_gates_on_liveness_and_treats_missing_watcher_as_empty() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo.clone(), "0.2.3".into());

        let console = svc.console(&ins.id, None, None, None).unwrap();
        assert_eq!(
            console["entries"].as_array().unwrap().len(),
            0,
            "无 watcher = 空数据"
        );
        assert_eq!(
            console["meta"]["since"],
            Value::Null,
            "无 watcher 无窗口起点"
        );
        assert_eq!(
            console["meta"]["live"], false,
            "无 watcher 必须声明非活采集"
        );
        assert_eq!(console["meta"]["dropped"], 0);
        assert_eq!(console["meta"]["capacity"], 500);
        let network = svc.network(&ins.id, false, None, None).unwrap();
        assert_eq!(network["meta"]["scope"], "completed");
        let har = svc.har(&ins.id).unwrap();
        assert_eq!(har["log"]["entries"].as_array().unwrap().len(), 0);
        assert_eq!(har["_meta"]["since"], Value::Null);
        assert_eq!(har["_meta"]["live"], false);
        assert_eq!(har["_meta"]["scope"], "completed");
        assert!(har["_meta"]["uncollected"].as_array().unwrap().len() >= 3);

        repo.update_runtime(
            &ins.id,
            crate::domain::instance::RuntimeUpdate {
                status: Some(InstanceStatus::Stopped),
                ..Default::default()
            },
        )
        .unwrap();
        let err = svc.console(&ins.id, None, None, None).unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(err.code(), "DIAGNOSTICS_UNAVAILABLE");
    }

    /// 代际守卫的登记语义：spawn 同实例两次，旧代标记失效且登记表指向新代。
    /// watcher 内含 tokio::spawn，需在 runtime 内驱动（连接必然失败进入退避循环，
    /// 测试结束时随 runtime 一同丢弃）
    #[tokio::test]
    async fn spawn_replaces_generation() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo, "0.2.3".into());
        svc.spawn(&ins.id, 9333); // 无 CDP 可连：watcher 会退避循环，不影响登记语义
        let first = svc.registry.lock().unwrap().get(&ins.id).cloned().unwrap();
        svc.spawn(&ins.id, 9333);
        let second = svc.registry.lock().unwrap().get(&ins.id).cloned().unwrap();
        assert!(!Arc::ptr_eq(&first, &second), "登记表已指向新代");
        assert!(!first.current.load(Ordering::Relaxed), "旧代已失效");
        assert!(second.current.load(Ordering::Relaxed));
        // 实例停止后 watcher 自行退出并清理登记（这里直接驱动其退出路径）
        second.current.store(false, Ordering::Relaxed);
    }

    /// tab 过滤透传：直接登记 Watched 并喂事件（绕过 spawn 的网络路径），
    /// 验证 service 层的 tab 参数透传与 meta 组装（证据边界恒在 +
    /// filteredByTab/tabFilterUnavailable 并入同一 meta 对象）
    #[test]
    fn console_network_tab_filter_meta_surfaced() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo, "0.2.3".into());
        let watched = Arc::new(Watched::new());
        svc.registry
            .lock()
            .unwrap()
            .insert(ins.id.clone(), Arc::clone(&watched));

        let mut buffer = watched.buffer.lock().unwrap();
        buffer.apply(
            &json!({ "method": "Target.attachedToTarget",
                "params": { "sessionId": "s1", "targetInfo": { "targetId": "tab-1", "type": "page", "url": "https://a/" } } }),
            1,
        );
        buffer.apply(
            &json!({ "method": "Runtime.consoleAPICalled", "sessionId": "s1",
                "params": { "type": "error", "args": [{ "type": "string", "value": "boom" }] } }),
            2,
        );
        // 归属缺失样本：未登记 session 的迟到 console 帧
        buffer.apply(
            &json!({ "method": "Runtime.consoleAPICalled", "sessionId": "ghost",
                "params": { "type": "error", "args": [{ "type": "string", "value": "late" }] } }),
            3,
        );
        drop(buffer);

        // 带 tab 查询：降级全量 + meta 标注（domain 语义在 service 响应中如实透出）
        let resp = svc
            .console(&ins.id, Some("error"), Some("tab-1"), None)
            .unwrap();
        assert_eq!(resp["entries"].as_array().unwrap().len(), 2);
        assert_eq!(resp["meta"]["filteredByTab"], "tab-1");
        assert_eq!(resp["meta"]["tabFilterUnavailable"], true);
        assert_eq!(resp["meta"]["before"], 2);
        assert_eq!(resp["meta"]["after"], 2);
        // 证据边界与 tab 过滤字段同层：tab 过滤信息不得挤掉窗口/溢出声明
        assert_eq!(resp["meta"]["dropped"], 0);
        assert_eq!(resp["meta"]["capacity"], 500);
        assert!(
            resp["meta"]["since"].as_i64().is_some(),
            "watcher 在 = 有窗口起点"
        );
        assert_eq!(
            resp["meta"]["live"],
            false,
            "watcher 在但连接未就绪 = 非活采集（不是旧数据就是活数据）"
        );
        assert!(resp["meta"].get("scope").is_none(), "console 无 scope 语义");

        // network 透传：空环 + tab 过滤 → 空 entries，meta 正常（不降级）+ scope 声明
        let resp = svc.network(&ins.id, false, Some("tab-1"), None).unwrap();
        assert_eq!(resp["entries"].as_array().unwrap().len(), 0);
        assert_eq!(resp["meta"]["tabFilterUnavailable"], false);
        assert_eq!(resp["meta"]["scope"], "completed");
        assert_eq!(resp["meta"]["capacity"], 1000);

        // 未请求 tab：meta 恒在（证据边界契约），只是无 tab 过滤字段
        let resp = svc.console(&ins.id, None, None, None).unwrap();
        assert_eq!(resp["entries"].as_array().unwrap().len(), 2);
        assert_eq!(resp["meta"]["capacity"], 500);
        assert!(resp["meta"].get("filteredByTab").is_none());

        // har：HAR 本体不动，顶层 _meta 带同一套证据边界 + uncollected 占位语义
        let har = svc.har(&ins.id).unwrap();
        assert!(har["_meta"]["since"].as_i64().is_some());
        assert_eq!(har["_meta"]["live"], false, "连接未就绪 = 非活采集");
        assert_eq!(har["_meta"]["dropped"], 0);
        assert_eq!(har["_meta"]["capacity"], 1000);
        assert_eq!(har["_meta"]["scope"], "completed");
        assert!(har["_meta"]["uncollected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s.as_str().unwrap_or("").contains("timings")));
    }

    // ---------- body 读取端点与拉取编排 ----------

    /// 事件喂入工具：完整走完一个请求（指定 mime）并返回 requestId
    fn finish_request(buf: &mut std::sync::MutexGuard<'_, DiagBuffer>, rid: &str, mime: &str) {
        buf.apply(
            &json!({ "method": "Network.requestWillBeSent", "sessionId": "s1",
                "params": { "requestId": rid, "wallTime": 1.0, "timestamp": 1.0,
                    "request": { "method": "GET", "url": format!("https://a/{rid}") } } }),
            0,
        );
        buf.apply(
            &json!({ "method": "Network.responseReceived", "sessionId": "s1",
                "params": { "requestId": rid, "response": { "status": 200, "mimeType": mime } } }),
            0,
        );
        buf.apply(
            &json!({ "method": "Network.loadingFinished", "sessionId": "s1",
                "params": { "requestId": rid, "timestamp": 1.0 } }),
            0,
        );
    }

    /// body 端点语义与契约字段：available 可读（分页 + truncated）、
    /// 不可读状态 → 409 NETWORK_BODY_UNAVAILABLE、不在环 → 404、
    /// network 列表条目携带 bodyState/bodyReason（meta 契约不变）
    #[test]
    fn network_body_endpoint_semantics() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(Arc::clone(&repo), "0.6.0".into());
        let watched = Arc::new(Watched::new());
        svc.registry
            .lock()
            .unwrap()
            .insert(ins.id.clone(), Arc::clone(&watched));
        watched.buffer.lock().unwrap().apply(
            &json!({ "method": "Target.attachedToTarget",
                "params": { "sessionId": "s1", "targetInfo": { "targetId": "tab-1", "type": "page", "url": "https://a/" } } }),
            0,
        );
        {
            let mut buf = watched.buffer.lock().unwrap();
            finish_request(&mut buf, "r1", "application/json");
            finish_request(&mut buf, "r2", "image/png");
            finish_request(&mut buf, "r3", "application/json");
            // 两段式结算（生产同构）：mime 快照 → 锁外结算 → 锁内提交
            let mime = buf.pending_body_mime("r1").unwrap();
            buf.store_body(
                "r1",
                settle_body(
                    mime.as_deref(),
                    BodyPayload::Raw {
                        body: "{\"token\":\"x\",\"data\":[1,2,3]}".into(),
                        base64_encoded: false,
                    },
                ),
            );
            // r3 超时终态（直接提交，无重活）
            buf.store_body(
                "r3",
                SettledBody::Unavailable {
                    reason: crate::domain::diagnostics::REASON_TIMEOUT,
                },
            );
        }

        // 列表契约：条目携带 bodyState/bodyReason；meta 结构不变（无新增键语义）
        let list = svc.network(&ins.id, false, None, None).unwrap();
        let e0 = &list["entries"][0];
        assert_eq!(e0["bodyState"], "available");
        assert!(
            e0.get("bodyReason").is_none(),
            "非 unavailable 无 bodyReason"
        );
        assert_eq!(list["entries"][1]["bodyState"], "unavailable");
        assert_eq!(list["entries"][1]["bodyReason"], "mime");
        assert_eq!(list["meta"]["scope"], "completed");

        // 可读：全文一次返回
        let body = svc.network_body(&ins.id, "r1", None, None).unwrap();
        assert_eq!(body["bodyState"], "available");
        assert_eq!(body["body"], "{\"token\":\"[redacted]\",\"data\":[1,2,3]}");
        assert_eq!(body["returned"], 37);
        assert_eq!(body["totalLength"], 37);
        assert_eq!(body["bodyBytes"], 37);
        assert_eq!(body["truncated"], false);

        // 分页：limit=10 → 前半 + truncated=true；续读 offset=10
        let page = svc.network_body(&ins.id, "r1", Some(0), Some(10)).unwrap();
        assert_eq!(page["returned"], 10);
        assert_eq!(page["truncated"], true);
        assert_eq!(page["offset"], 0);
        let next = svc.network_body(&ins.id, "r1", Some(10), Some(10)).unwrap();
        assert_eq!(next["offset"], 10);

        // 不可读（mime）→ 409 NETWORK_BODY_UNAVAILABLE，message 携带归因
        let err = svc.network_body(&ins.id, "r2", None, None).unwrap_err();
        assert_eq!(
            (err.status(), err.code()),
            (409, "NETWORK_BODY_UNAVAILABLE")
        );
        assert!(err.to_string().contains("mime"));
        let err = svc.network_body(&ins.id, "r3", None, None).unwrap_err();
        assert!(err.to_string().contains("timeout"));

        // 不在环 → 404 NETWORK_BODY_NOT_FOUND
        let err = svc.network_body(&ins.id, "ghost", None, None).unwrap_err();
        assert_eq!((err.status(), err.code()), (404, "NETWORK_BODY_NOT_FOUND"));

        // offset 极值：饱和加法，不 panic、空切片、truncated 不因 wrap 翻转为 true
        let page = svc.network_body(&ins.id, "r1", Some(usize::MAX), Some(1)).unwrap();
        assert_eq!(page["returned"], 0);
        assert_eq!(page["truncated"], false);
        assert_eq!(page["offset"], usize::MAX as u64);

        // 实例停止 → 409 DIAGNOSTICS_UNAVAILABLE（与 network 查询同门卫）
        repo.update_runtime(
            &ins.id,
            crate::domain::instance::RuntimeUpdate {
                status: Some(InstanceStatus::Stopped),
                ..Default::default()
            },
        )
        .unwrap();
        let err = svc.network_body(&ins.id, "r1", None, None).unwrap_err();
        assert_eq!(err.code(), "DIAGNOSTICS_UNAVAILABLE");
    }

    /// 排队溢出：backlog 打满时新拉取同步归因 no-data（不停畆在 not-finished）
    #[test]
    fn body_fetch_dispatch_sheds_when_backlog_full() {
        let watched = Arc::new(Watched::new());
        watched
            .buffer
            .lock()
            .unwrap()
            .apply(
                &json!({ "method": "Target.attachedToTarget",
                    "params": { "sessionId": "s1", "targetInfo": { "targetId": "t", "type": "page", "url": "https://a/" } } }),
                0,
            );
        let mut buf = watched.buffer.lock().unwrap();
        finish_request(&mut buf, "r1", "application/json");
        drop(buf);
        watched
            .body_backlog
            .store(BODY_BACKLOG_CAP, Ordering::Relaxed);
        dispatch_body_fetch(&watched, "s1".into(), "r1".into()); // 同步溢出路径，不 spawn
        let e = &watched
            .buffer
            .lock()
            .unwrap()
            .network_entries(false, None, 10)
            .entries[0];
        assert_eq!(
            (e.body_state, e.body_reason),
            (
                BodyState::Unavailable,
                Some(crate::domain::diagnostics::REASON_NO_DATA)
            )
        );
    }

    /// 拉取路径（FakeCdp）：mock ws server 脚本化 getResponseBody 三种应答——
    /// 正常文本（base64 与否）、CDP 拒绝、悬挂（超时）。事件驱动链路的 IO 段
    /// 在此验证；mock 形态与 infrastructure/cdp/ws.rs 测试同源。
    #[tokio::test]
    async fn fetch_response_body_against_mock_cdp() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::response::Response;
        use axum::routing::get;
        use axum::Router;

        async fn mock_socket(mut socket: WebSocket) {
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                    continue;
                };
                let reply = match v["params"]["requestId"].as_str() {
                    Some("r-ok") => serde_json::json!({
                        "id": id,
                        "result": { "body": "Bearer sec.ret", "base64Encoded": false }
                    }),
                    Some("r-b64") => serde_json::json!({
                        "id": id,
                        "result": {
                            "body": base64::Engine::encode(
                                &base64::engine::general_purpose::STANDARD, "plain text"),
                            "base64Encoded": true
                        }
                    }),
                    Some("r-deny") => serde_json::json!({
                        "id": id,
                        "error": { "code": -32000, "message": "No resource with given identifier" }
                    }),
                    Some("r-hang") => continue, // 不应答：超时路径
                    _ => continue,
                };
                let _ = socket.send(Message::Text(reply.to_string().into())).await;
            }
        }
        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(mock_socket) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let conn = CdpConnection::connect_ws(
            &format!("ws://127.0.0.1:{}/ws", addr.port()),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        // 正常：文本（脱敏在域层，此处只验取回）
        match fetch_response_body(&conn, "sess", "r-ok", Duration::from_secs(2)).await {
            BodyPayload::Raw {
                body,
                base64_encoded,
            } => {
                assert_eq!(body, "Bearer sec.ret");
                assert!(!base64_encoded);
            }
            other => panic!("应为 Raw: {other:?}"),
        }
        // base64 形态透传（解码在域层 settle_body）
        match fetch_response_body(&conn, "sess", "r-b64", Duration::from_secs(2)).await {
            BodyPayload::Raw {
                body: _,
                base64_encoded,
            } => assert!(base64_encoded),
            other => panic!("应为 Raw: {other:?}"),
        }
        // CDP 拒绝 → no-data
        match fetch_response_body(&conn, "sess", "r-deny", Duration::from_secs(2)).await {
            BodyPayload::Unavailable { reason } => {
                assert_eq!(reason, crate::domain::diagnostics::REASON_NO_DATA)
            }
            other => panic!("应为 Unavailable: {other:?}"),
        }
        // 悬挂 → 超时（预算 300ms，验证不等待命令通道 15s）
        let start = std::time::Instant::now();
        match fetch_response_body(&conn, "sess", "r-hang", Duration::from_millis(300)).await {
            BodyPayload::Unavailable { reason } => {
                assert_eq!(reason, crate::domain::diagnostics::REASON_TIMEOUT)
            }
            other => panic!("应为 Unavailable: {other:?}"),
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "超时预算生效，非命令通道 15s"
        );
    }

    // ---------- Performance metrics（LCP/FCP 接替 page-diagnostics，查询时现查） ----------

    /// 无 watcher：实例运行中但 watcher 未起 → tabs 空数组 + live false（诚实证据，
    /// 与 console 同款，而非伪装成「采到了」）；实例停止 → 409 同门卫。
    /// 有 watcher 但无 page session（或 tab 无命中）→ tabs 空；live 取决于连接是否
    /// 在手（手工登记的 Watched 无连接 → false；真实连接的正向覆盖见
    /// watch_loop_reads_paint_metrics_via_runtime_evaluate_on_query）
    #[tokio::test]
    async fn metrics_empty_without_watcher_and_gated_on_liveness() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo.clone(), "0.8.0".into());
        let resp = svc.metrics(&ins.id, None).await.unwrap();
        assert_eq!(resp["instanceId"], "ins_diag");
        assert_eq!(resp["tabs"].as_array().unwrap().len(), 0, "无 watcher = 空数组");
        assert_eq!(resp["meta"]["since"], Value::Null);
        assert_eq!(resp["meta"]["live"], false);
        assert!(
            resp["meta"].get("filteredByTab").is_none(),
            "未请求 tab 不出过滤字段"
        );

        // 有 watcher 但尚无 page session
        let watched = Arc::new(Watched::new());
        svc.registry
            .lock()
            .unwrap()
            .insert(ins.id.clone(), Arc::clone(&watched));
        let resp = svc.metrics(&ins.id, Some("tab-1")).await.unwrap();
        assert_eq!(resp["tabs"].as_array().unwrap().len(), 0, "无 page session 仍为空数组");
        assert_eq!(resp["meta"]["live"], false, "watcher 在但连接未就绪 = 非活采集");
        assert!(resp["meta"]["since"].as_i64().is_some());
        assert_eq!(resp["meta"]["filteredByTab"], "tab-1", "请求了 tab 则回显");

        repo.update_runtime(
            &ins.id,
            crate::domain::instance::RuntimeUpdate {
                status: Some(InstanceStatus::Stopped),
                ..Default::default()
            },
        )
        .unwrap();
        let err = svc.metrics(&ins.id, None).await.unwrap_err();
        assert_eq!((err.status(), err.code()), (409, "DIAGNOSTICS_UNAVAILABLE"));
    }

    /// 端到端（mock CDP）：attach 后**不**发 `Performance.enable`（真机 Chrome 158
    /// 不上报该域事件，启用无意义且对 service_worker 回 -32601）；查询时对每个
    /// page session 发 `Runtime.evaluate`（awaitPromise）读页内 Performance API →
    /// 整数 ms；service_worker 等非 page 目标不进 tabs；tab 过滤只看命中项；
    /// 求值失败的 session 计入 meta.unreadable；指标查询不污染 console/network 环
    #[tokio::test]
    async fn watch_loop_reads_paint_metrics_via_runtime_evaluate_on_query() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        use axum::Router;

        // 服务端收到的全部命令帧（验证 enable 域列表与 evaluate 的 session 归属）
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_ws = Arc::clone(&seen);
        async fn mock_socket(mut socket: WebSocket, seen: Arc<Mutex<Vec<(String, String)>>>) {
            // 一个 page + 一个 service_worker 同时 attach，触发 client 侧 enable_session
            for (sid, tid, ty, url) in [
                ("s1", "tab-1", "page", "https://a/"),
                ("s2", "tab-2", "page", "https://b/"),
                ("s_sw", "sw-1", "service_worker", "chrome-extension://x/sw.js"),
            ] {
                let _ = socket
                    .send(Message::Text(
                        json!({ "method": "Target.attachedToTarget",
                            "params": { "sessionId": sid, "targetInfo": { "targetId": tid, "type": ty, "url": url } } })
                        .to_string()
                        .into(),
                    ))
                    .await;
            }
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else { continue };
                let method = v.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                let sid = v.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
                seen.lock().unwrap().push((method.clone(), sid.clone()));
                let reply = match (method.as_str(), sid.as_str()) {
                    // tab-2 的页面：求值抛异常（无 performance 的环境等）→ unreadable
                    ("Runtime.evaluate", "s2") => json!({ "id": id, "result": {
                        "result": {}, "exceptionDetails": { "text": "Uncaught" } } }),
                    ("Runtime.evaluate", _) => json!({ "id": id, "result": { "result": {
                        "type": "object",
                        "value": { "FirstContentfulPaint": 120, "LargestContentfulPaint": 732,
                                   "DomContentLoadedEventEnd": 312, "LoadEventEnd": 0 }
                    } } }),
                    _ => json!({ "id": id, "result": {} }),
                };
                let _ = socket.send(Message::Text(reply.to_string().into())).await;
            }
        }
        let app = Router::new()
            .route(
                "/json/version",
                get(|| async {
                    axum::Json(json!({
                        "Browser": "Chrome/158.0.0.0",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/ws", PORT_HOLDER.load(Ordering::Relaxed))
                    }))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| {
                    let seen = Arc::clone(&seen_ws);
                    async move { ws.on_upgrade(move |s| mock_socket(s, seen)) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        PORT_HOLDER.store(port, Ordering::Relaxed);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo.clone(), "0.8.0".into());
        svc.spawn(&ins.id, port);
        // watcher 经 tauri 全局 runtime 跑，与测试 runtime 不同：轮询等待而非固定 sleep
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let resp = loop {
            let resp = svc.metrics(&ins.id, None).await.unwrap();
            if !resp["tabs"].as_array().unwrap().is_empty() || std::time::Instant::now() > deadline {
                break resp;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(resp["meta"]["live"], true);
        let tabs = resp["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 1, "按 tab 分组：可读的 page session 一项，求值失败项不入列");
        assert_eq!(tabs[0]["targetId"], "tab-1");
        assert_eq!(tabs[0]["targetUrl"], "https://a/");
        assert_eq!(tabs[0]["metrics"]["FirstContentfulPaint"], 120);
        assert_eq!(tabs[0]["metrics"]["LargestContentfulPaint"], 732);
        assert_eq!(tabs[0]["metrics"]["DomContentLoadedEventEnd"], 312);
        assert!(
            tabs[0]["metrics"].get("LoadEventEnd").is_none(),
            "未发生（0）的里程碑不出现，不脑补"
        );
        assert_eq!(resp["meta"]["unreadable"], 1, "求值失败的 session 数诚实标注");

        // 带 tab 过滤形状一致；无命中 tab → 空集
        let filtered = svc.metrics(&ins.id, Some("tab-1")).await.unwrap();
        assert_eq!(filtered["tabs"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["meta"]["filteredByTab"], "tab-1");
        assert!(filtered["meta"].get("unreadable").is_none(), "过滤后无失败项则不标注");
        let miss = svc.metrics(&ins.id, Some("tab-zzz")).await.unwrap();
        assert_eq!(miss["tabs"].as_array().unwrap().len(), 0, "无命中 tab → 空集，不张冠李戴");

        let seen = seen.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|(m, _)| m == "Performance.enable"),
            "不得再启用 Performance 域（真机不上报且 SW 回 -32601）: {seen:?}"
        );
        assert!(
            seen.iter().any(|(m, sid)| m == "Runtime.evaluate" && sid == "s1"),
            "查询对 page session 发 Runtime.evaluate: {seen:?}"
        );
        assert!(
            !seen.iter().any(|(m, sid)| m == "Runtime.evaluate" && sid == "s_sw"),
            "service_worker 不是 page，不求值: {seen:?}"
        );
        // 指标查询不进 console/network 环
        let console = svc.console(&ins.id, None, None, None).unwrap();
        assert_eq!(console["entries"].as_array().unwrap().len(), 0);
        let network = svc.network(&ins.id, false, None, None).unwrap();
        assert_eq!(network["entries"].as_array().unwrap().len(), 0);
    }

    /// mock 服务的端口（/json/version 需回 ws url，而端口在 bind 后才知；
    /// 测试内 bind → store → spawn server，单测试独占，无并发写）
    static PORT_HOLDER: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

    /// 截图端点（mock CDP）：目标选择跳过 service_worker 只取 page；
    /// captureScreenshot 不应答 → 预算内 409 DIAGNOSTICS_UNAVAILABLE（不吃满命令通道
    /// 15s）；正常应答 → data 原样透出。watcher 为手工登记 + 真实 ws 连接
    #[tokio::test]
    async fn screenshot_times_out_to_409_and_skips_service_workers() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        use axum::Router;

        /// mock ws：记录收到的 (method, sessionId)；hang = captureScreenshot 不应答
        async fn mock_socket(mut socket: WebSocket, seen: Arc<Mutex<Vec<(String, String)>>>, hang: bool) {
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else { continue };
                let method = v.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                let sid = v.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
                seen.lock().unwrap().push((method.clone(), sid));
                if hang && method == "Page.captureScreenshot" {
                    continue; // 后台/隐藏页：悬挂
                }
                let reply = match method.as_str() {
                    "Page.captureScreenshot" => json!({ "id": id, "result": { "data": "iVBORw0KGgo=" } }),
                    _ => json!({ "id": id, "result": {} }),
                };
                let _ = socket.send(Message::Text(reply.to_string().into())).await;
            }
        }
        async fn serve(hang: bool) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
            let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
            let seen_ws = Arc::clone(&seen);
            let app = Router::new().route(
                "/ws",
                get(move |ws: WebSocketUpgrade| {
                    let seen = Arc::clone(&seen_ws);
                    async move { ws.on_upgrade(move |s| mock_socket(s, seen, hang)) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("ws://127.0.0.1:{}/ws", addr.port()), seen)
        }

        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo, "0.8.0".into());
        let watched = Arc::new(Watched::new());
        {
            let mut buf = watched.buffer.lock().unwrap();
            // SW 先 attach（旧实现按 url 前缀会选中它 → Page.captureScreenshot 被拒）
            buf.apply(
                &json!({ "method": "Target.attachedToTarget",
                    "params": { "sessionId": "s_sw", "targetInfo": { "targetId": "sw-1", "type": "service_worker", "url": "https://app.example.com/sw.js" } } }),
                0,
            );
            buf.apply(
                &json!({ "method": "Target.attachedToTarget",
                    "params": { "sessionId": "s_page", "targetInfo": { "targetId": "tab-1", "type": "page", "url": "https://app.example.com/" } } }),
                0,
            );
        }
        svc.registry.lock().unwrap().insert(ins.id.clone(), Arc::clone(&watched));

        // 场景 1：正常应答——截图发往 page session，data 原样透出
        let (url, seen) = serve(false).await;
        let conn = CdpConnection::connect_ws(&url, Duration::from_secs(5)).await.unwrap();
        *watched.conn.lock().unwrap() = Some(Arc::new(conn));
        let resp = svc.screenshot_with_timeout(&ins.id, Duration::from_secs(5)).await.unwrap();
        assert_eq!(resp["data"], "iVBORw0KGgo=");
        let seen = seen.lock().unwrap().clone();
        assert!(
            seen.iter().any(|(m, sid)| m == "Page.captureScreenshot" && sid == "s_page"),
            "截图发往 page session: {seen:?}"
        );
        assert!(
            !seen.iter().any(|(m, sid)| m == "Page.captureScreenshot" && sid == "s_sw"),
            "不得对 service_worker 截图: {seen:?}"
        );

        // 场景 2：不应答 → 预算内 409（300ms 验证不等命令通道 15s）
        let (url, _) = serve(true).await;
        let conn = CdpConnection::connect_ws(&url, Duration::from_secs(5)).await.unwrap();
        *watched.conn.lock().unwrap() = Some(Arc::new(conn));
        let start = std::time::Instant::now();
        let err = svc.screenshot_with_timeout(&ins.id, Duration::from_millis(300)).await.unwrap_err();
        assert_eq!((err.status(), err.code()), (409, "DIAGNOSTICS_UNAVAILABLE"));
        assert!(err.to_string().contains("超时"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2), "预算生效，非命令通道 15s");
    }

    /// start_session 在 WS 成功后即写 conn、Target.setAutoAttach 被拒才早退——
    /// watch_loop 的 Err 分支须清 conn，否则整个退避窗口（首个 ≥1s）live==true
    /// （报活采集却收不到数据）。mock 对 setAutoAttach 回 error；首个失败
    /// 回复后、退避窗口内采样 console().meta.live 必须恒为 false（旧实现恒 true）。
    /// mock 先 bind 再建 Router：/json/version 直接回真实端口，不依赖 PORT_HOLDER
    ///（与其它用它的测试并发不串）
    #[tokio::test]
    async fn set_auto_attach_failure_clears_conn_so_live_is_false_during_backoff() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        use axum::Router;

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_ws = Arc::clone(&seen);
        async fn mock_socket(mut socket: WebSocket, seen: Arc<Mutex<Vec<String>>>) {
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else { continue };
                let method = v.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                seen.lock().unwrap().push(method.clone());
                let reply = match method.as_str() {
                    // Chrome 关闭中 / browser 命令处理器已停：setAutoAttach 被拒
                    "Target.setAutoAttach" => json!({ "id": id, "error": {
                        "code": -32000, "message": "mock: setAutoAttach rejected" } }),
                    _ => json!({ "id": id, "result": {} }),
                };
                let _ = socket.send(Message::Text(reply.to_string().into())).await;
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    axum::Json(json!({
                        "Browser": "Chrome/158.0.0.0",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws")
                    }))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| {
                    let seen = Arc::clone(&seen_ws);
                    async move { ws.on_upgrade(move |s| mock_socket(s, seen)) }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo.clone(), "0.8.0".into());
        svc.spawn(&ins.id, port);
        // watcher 在 tauri runtime：轮询等首个 setAutoAttach 到达 mock
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if !seen.lock().unwrap().is_empty() || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !seen.lock().unwrap().is_empty(),
            "watcher 应已连上 mock 并发 setAutoAttach"
        );
        // 等 watcher 收到错误回复并进入退避（首个退避 1s），再在窗口内采样
        tokio::time::sleep(Duration::from_millis(150)).await;
        for _ in 0..15 {
            let resp = svc.console(&ins.id, None, None, None).unwrap();
            assert_eq!(
                resp["meta"]["live"], false,
                "setAutoAttach 失败后的退避窗口不得报活采集（conn 须清）"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Chrome 158 启动暂停（infrastructure/cdp/session.rs）：常驻连接 autoAttach 后
    /// 对每个新 session 必须**先**发 Runtime.runIfWaitingForDebugger 再 enable 各域
    /// ——否则 window.open 弹出的 page 停在 url=""，opener 的 window.open 永不返回
    /// （机制见 AGENT-API.md「新 target 握手与 Chrome 启动暂停」）。mock 在 setAutoAttach 成功后推一帧
    /// attachedToTarget（真机形态：既有/新建 target 逐个 attach），断言 mock 收到的
    /// (method, sessionId) 序列里 release 带同一 sessionId 且位于三个 enable 之前。
    #[tokio::test]
    async fn attached_session_releases_park_before_enabling_domains() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        use axum::Router;

        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_ws = Arc::clone(&seen);
        async fn mock_socket(mut socket: WebSocket, seen: Arc<Mutex<Vec<(String, String)>>>) {
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else { continue };
                let method = v.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                let sid = v.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
                seen.lock().unwrap().push((method.clone(), sid));
                let reply = json!({ "id": id, "result": {} });
                let _ = socket.send(Message::Text(reply.to_string().into())).await;
                if method == "Target.setAutoAttach" {
                    let ev = json!({ "method": "Target.attachedToTarget", "params": {
                        "sessionId": "SES_P",
                        "targetInfo": { "targetId": "TID_P", "type": "page", "url": "" }
                    } });
                    let _ = socket.send(Message::Text(ev.to_string().into())).await;
                }
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    axum::Json(json!({
                        "Browser": "Chrome/158.0.0.0",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws")
                    }))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| {
                    let seen = Arc::clone(&seen_ws);
                    async move { ws.on_upgrade(move |s| mock_socket(s, seen)) }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo.clone(), "0.9.2".into());
        svc.spawn(&ins.id, port);
        // watcher 在 tauri runtime：轮询等 enable 链走完（Log.enable 是链尾）
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if seen.lock().unwrap().iter().any(|(m, s)| m == "Log.enable" && s == "SES_P")
                || std::time::Instant::now() > deadline
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let seq: Vec<(String, String)> = seen.lock().unwrap().clone();
        let pos = |m: &str| seq.iter().position(|(mm, s)| mm == m && s == "SES_P");
        let release = pos(RELEASE_PARKED_METHOD).expect("新 session 须发 runIfWaitingForDebugger");
        for later in ["Runtime.enable", "Network.enable", "Log.enable"] {
            let i = pos(later).unwrap_or_else(|| panic!("{later} 应已发出: {seq:?}"));
            assert!(release < i, "runIfWaitingForDebugger 必须先于 {later}: {seq:?}");
        }
    }

    // ---------- autoStart 放行前的 live 等待 ----------

    /// mock ws：对任何带 id 的命令回 `{id, result:{}}`——只为拿到一条真实连接
    async fn serve_echo_ws() -> String {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        use axum::Router;
        async fn echo(mut socket: WebSocket) {
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                let Some(id) = v.get("id").cloned() else { continue };
                let reply = json!({ "id": id, "result": {} });
                let _ = socket.send(Message::Text(reply.to_string().into())).await;
            }
        }
        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(echo) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("ws://127.0.0.1:{}/ws", addr.port())
    }

    /// 连接已就绪 → 立即放行，不空等一个轮询周期（autoStart 路径不能给已就绪实例加延迟）
    #[tokio::test]
    async fn await_live_returns_immediately_when_connected() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo, "0.9.4".into());
        let watched = Arc::new(Watched::new());
        svc.registry
            .lock()
            .unwrap()
            .insert(ins.id.clone(), Arc::clone(&watched));
        let conn = CdpConnection::connect_ws(&serve_echo_ws().await, Duration::from_secs(5))
            .await
            .unwrap();
        *watched.conn.lock().unwrap() = Some(Arc::new(conn));
        assert!(svc.is_live(&ins.id));
        let start = std::time::Instant::now();
        assert!(svc.await_live(&ins.id, Duration::from_secs(2)).await);
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "已连接不得空等: {:?}",
            start.elapsed()
        );
    }

    /// 连接延迟建立（watcher 异步拉起的真实形态）：等待期内连上即放行，不吃满预算
    #[tokio::test]
    async fn await_live_passes_when_connection_arrives_within_budget() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo, "0.9.4".into());
        let watched = Arc::new(Watched::new());
        svc.registry
            .lock()
            .unwrap()
            .insert(ins.id.clone(), Arc::clone(&watched));
        assert!(!svc.is_live(&ins.id), "watcher 已登记但连接未建立 = 非 live");
        let url = serve_echo_ws().await;
        let late = Arc::clone(&watched);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let conn = CdpConnection::connect_ws(&url, Duration::from_secs(5)).await.unwrap();
            *late.conn.lock().unwrap() = Some(Arc::new(conn));
        });
        let start = std::time::Instant::now();
        assert!(
            svc.await_live(&ins.id, Duration::from_secs(2)).await,
            "200ms 后连上，预算内应放行"
        );
        assert!(
            start.elapsed() >= Duration::from_millis(150) && start.elapsed() < Duration::from_secs(1),
            "确实等到了连接、且连上即返回: {:?}",
            start.elapsed()
        );
    }

    /// 超时返回 false 且耗时受上限约束；随后照常进 handler，拿到的是既有的
    /// 409 DIAGNOSTICS_UNAVAILABLE（autoStart 路径不新造错误码与文案）。
    /// 无 watcher、实例已停止同样 false
    #[tokio::test]
    async fn await_live_times_out_and_handler_keeps_existing_409() {
        let (repo, ins) = setup();
        let svc = DiagnosticsService::new(repo.clone(), "0.9.4".into());
        // 无 watcher（spawn 之前的窗口）
        assert!(!svc.await_live(&ins.id, Duration::from_millis(120)).await);
        // 有 watcher 但连接一直未建立（CDP 不可达 → 退避重连）
        let watched = Arc::new(Watched::new());
        svc.registry
            .lock()
            .unwrap()
            .insert(ins.id.clone(), Arc::clone(&watched));
        let start = std::time::Instant::now();
        assert!(!svc.await_live(&ins.id, Duration::from_millis(120)).await);
        assert!(
            start.elapsed() >= Duration::from_millis(100) && start.elapsed() < Duration::from_secs(1),
            "上限生效: {:?}",
            start.elapsed()
        );
        let err = svc
            .screenshot_with_timeout(&ins.id, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!((err.status(), err.code()), (409, "DIAGNOSTICS_UNAVAILABLE"));
        // 既有两种文案：无 watcher「实例刚启动」/ 有 watcher 未连上「断开重连中」
        assert!(
            err.to_string().contains("稍后重试"),
            "沿用既有文案（不新造）: {err}"
        );
        // 实例停止 → 恒 false（与 require 同门卫）
        repo.update_runtime(
            &ins.id,
            crate::domain::instance::RuntimeUpdate {
                status: Some(InstanceStatus::Stopped),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!svc.await_live(&ins.id, Duration::from_millis(50)).await);
    }
}
