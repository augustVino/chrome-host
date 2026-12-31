//! page profiler：kit tracing.rs 的 Tracing.start/end 编排。
//!
//! 常驻任务特例（同 download_wait 模式，不走 command() 骨架）：
//! - **不占实例串行锁**（ensure 后 drop(serial)）：tracing 常驻期间其他
//!   page 命令必须能继续执行；
//! - **无 30s 命令预算**：stop 的事件收集（kit 内部 30s deadline）+ 落盘
//!   可能超预算——外层预算会在 kit 自身的收集窗口中途误杀（数据丢失且
//!   状态悬置），故由 kit 内部 deadline 兜底；
//! - dialogs_seen 不附（Tracing 期间对话框事件与 profiler 语义无关，
//!   page dialogs 可独立查询）。
//!
//! 状态：`Watched.profiler`（实例级单条——Chrome tracing 是实例级单会话
//! 资源）。start 带 TAB 路由会话；stop 无 TAB 入参，按 start 锚点路由。
//! 生命周期：establish 整清（连接死 → tracing session 失效）；锚点 tab
//! 关闭时废弃（drop_tab 补发 best-effort Tracing.end，见 events.rs）。
//!
//! 与录屏互斥（review F-G-03）：screencast 帧流（~30fps）会淹没事件总线，
//! 让 stop 收集期 broadcast Lagged——两者同时常驻是残缺 trace 的主要触发源。

use super::state::{ProfilerState, Watched};
use super::{kit_client, PageService};
use crate::application::browser_kit::tracing::{profiler_start, profiler_stop, TracingState};
use crate::domain::page_control::PageControlError;
use crate::error::AppError;
use serde_json::{json, Value};

impl PageService {
    /// page profiler start <tab> [--categories "a,b"]：kit profiler_start
    ///（Tracing.start ReportEvents 模式 + enableSampling）。categories 缺省
    /// = kit DEFAULT_PROFILER_CATEGORIES（devtools.timeline / v8 / blink 全家）。
    pub async fn profiler_start(
        &self,
        ins_id: &str,
        tab: &str,
        categories: Option<Vec<String>>,
    ) -> Result<Value, AppError> {
        let (watched, serial) = self.ensure(ins_id).await?;
        let (tid, sid) = super::resolve_target(&watched.tabs.lock().unwrap(), tab)?;
        // 常驻任务不占实例串行锁（download_wait 特例，见模块注释）
        drop(serial);
        let mut resp = profiler_start_tool(&watched, &tid, &sid, categories).await?;
        resp["instanceId"] = json!(ins_id);
        resp["targetId"] = json!(tid);
        Ok(resp)
    }

    /// page profiler stop [--out <f.json>]：kit profiler_stop（Tracing.end →
    /// 事件收集 → traceEvents JSON 落盘）。out 缺省 = `<实例id>-trace.json`
    ///（服务端 cwd，对齐 screenshot --full 的 `<id>-full.png` 命名风格；
    /// CLI 层另拼本地 cwd 缺省名后透传）。
    pub async fn profiler_stop(
        &self,
        ins_id: &str,
        out: Option<String>,
    ) -> Result<Value, AppError> {
        let (watched, serial) = self.ensure(ins_id).await?;
        drop(serial);
        let out = out.unwrap_or_else(|| format!("{ins_id}-trace.json"));
        let mut resp = profiler_stop_tool(&watched, &out).await?;
        resp["instanceId"] = json!(ins_id);
        Ok(resp)
    }
}

/// start 工具：活跃互斥检查（锁内同步，无 await）→ kit profiler_start 用
/// 本地新 state → 成功才写回锚点（干净失败 = 状态区不残留）。并发双 start
/// 的竞态由 Chrome 兜底（第二次 Tracing.start 报 already started → 409）。
pub(crate) async fn profiler_start_tool(
    watched: &Watched,
    tid: &str,
    sid: &str,
    categories: Option<Vec<String>>,
) -> Result<Value, AppError> {
    // 互斥检查（锁内同步，无 await）：槽位存在即互斥——含占位条目（
    // 此前只判 tracing.active，profiler-start 自身的 CDP 往返窗口内槽仍为 None，
    // record-start 与并发 profiler-start 的槽检查可穿透，两者同时常驻，正是互斥
    // 要消灭的场景；Chrome 兜底只覆盖 profiler-vs-profiler，Tracing×Screencast 无兜底）
    let slot_msg = {
        let slot = watched.profiler.lock().unwrap();
        match slot.as_ref() {
            Some(p) if p.tracing.active => Some("profiler 已在运行（先 profiler stop 落盘再重新 start）".to_string()),
            Some(_) => Some("另一 profiler 启动流程进行中，稍后重试".to_string()),
            None => None,
        }
    };
    if let Some(msg) = slot_msg {
        return Err(AppError::conflict("PAGE_PROFILER_ALREADY_ACTIVE", msg));
    }
    // 与录屏互斥（screencast 帧流会让 stop 收集期 Lagged，见模块注释）
    if watched.recording.lock().unwrap().is_some() {
        return Err(PageControlError::record_already_active(
            "录制进行中：screencast 帧流会让 trace 收集溢出，先 record stop 再 profiler start",
        )
        .into());
    }
    let client = kit_client(watched)?;
    // 占位槽：检查通过即在锁内写入（active=false = starting），封住
    // CDP 往返窗口——期间 record-start 与并发 profiler-start 的槽检查都会看到占位。
    // 失败按身份撤槽（take_if），防连接重建整清槽后新 start 写入的新槽被误删
    // （与 recording_tool 的 discard 同纪律）
    *watched.profiler.lock().unwrap() = Some(ProfilerState {
        tracing: TracingState::new(),
        tid: tid.to_string(),
        sid: sid.to_string(),
    });
    // 写入后复核对方槽（R3 竞态收口）：check-check-write-write 的指令级交错窗口
    // 由「写后复核」归零——双方各自的 verify 在自己 write 之后，后写方的占位必被
    // 先写方的复核看到，任何交错下恰好一方让位
    if watched.recording.lock().unwrap().is_some() {
        watched
            .profiler
            .lock()
            .unwrap()
            .take_if(|p| !p.tracing.active && p.tid == tid && p.sid == sid);
        return Err(PageControlError::record_already_active(
            "录制进行中：screencast 帧流会让 trace 收集溢出，先 record stop 再 profiler start",
        )
        .into());
    }
    let mut tracing_state = TracingState::new();
    let cats_desc = categories
        .as_ref()
        .map(|c| c.join(","))
        .unwrap_or_else(|| "kit defaults".to_string());
    if let Err(e) = profiler_start(&client, sid, &mut tracing_state, categories).await {
        watched
            .profiler
            .lock()
            .unwrap()
            .take_if(|p| !p.tracing.active && p.tid == tid && p.sid == sid);
        return Err(map_profiler_error(&e, "start"));
    }
    *watched.profiler.lock().unwrap() = Some(ProfilerState {
        tracing: tracing_state,
        tid: tid.to_string(),
        sid: sid.to_string(),
    });
    Ok(json!({ "result": format!("profiler started (categories: {cats_desc})") }))
}

/// stop 工具：take-out 模式（锁内不 await，跨 await 持有 owned 状态）→
/// kit profiler_stop → 成功 = 终结（不回填）；失败（如 Tracing.end 被拒 /
/// 超时等 Chrome 侧可能仍在 tracing 的情形）= 回填且 active 复原为 true，
/// 调用方可重试 stop。两类例外不回填：事件流溢出
///（PAGE_PROFILER_INCOMPLETE）——本地状态与 Chrome 侧大概率已 complete 的
/// 事实对齐，避免「超时→回填→重试→再超时」死循环；以及
/// PAGE_PROFILER_NOT_RUNNING——Chrome 侧本就无 tracing，回填只会留下
/// active=false 的 Some 占位导致 start/stop 永久互锁。
pub(crate) async fn profiler_stop_tool(watched: &Watched, out: &str) -> Result<Value, AppError> {
    // 占位守卫（R3 对齐 record 的 starting 纪律）：占位期 take→kit Err→回填虽然
    // 当前恰巧安全（依赖 kit 检查早于一切 await 的实现细节），显式拒绝消除该依赖
    if watched
        .profiler
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|p| !p.tracing.active)
    {
        return Err(AppError::conflict(
            "PAGE_PROFILER_ALREADY_ACTIVE",
            "profiler 启动流程进行中，稍后重试 stop",
        ));
    }
    let taken = watched.profiler.lock().unwrap().take();
    let Some(mut state) = taken else {
        return Err(AppError::conflict(
            "PAGE_PROFILER_NOT_RUNNING",
            "无运行中的 profiler（从未 start / 已 stop / 连接重建或 profiler 所在 tab 已关闭致运行态废弃）",
        ));
    };
    let client = match kit_client(watched) {
        Ok(c) => c,
        Err(e) => {
            // 连接槽 None（ensure 之后被清：watch_loop 退场 / 停滞自愈）：取出的
            // 状态回填——tracing 仍在 Chrome 侧运行，连接在手时可重试 stop（不回填
            // 会让运行态凭空丢失，stop 只能报 NOT_RUNNING、Chrome 侧 tracing 无人停；
            // review R2 观察）
            watched.profiler.lock().unwrap().replace(state);
            return Err(e);
        }
    };
    match profiler_stop(&client, &state.sid, &mut state.tracing, Some(out)).await {
        Ok(v) => {
            let mut resp = json!({
                "result": "profiler stopped",
                "path": v.get("path").cloned().unwrap_or(Value::Null),
                "eventCount": v.get("eventCount").cloned().unwrap_or(Value::Null),
            });
            // kit 的残缺披露（超限丢弃 / Lagged）透传——调用方不得把「成功 +
            // eventCount=N」误读为完整 trace
            for key in ["warning", "lagged"] {
                if let Some(val) = v.get(key) {
                    resp[key] = val.clone();
                }
            }
            Ok(resp)
        }
        Err(e) => {
            let mapped = map_profiler_error(&e, "stop");
            if mapped.code() == "PAGE_PROFILER_NOT_RUNNING" {
                // Chrome 侧本就无 tracing（本地状态与 Chrome 事实已脱节）：
                // 丢弃槽位不回填——active=false 的 Some 会被 start/stop 的占位
                // 守卫判成「另一启动流程进行中」，永久 409 互锁
            } else if mapped.code() != "PAGE_PROFILER_INCOMPLETE" {
                // 回填：kit profiler_stop 入口即把 active 置 false（为让 early-return
                // 后能重新 start），但除 NOT_RUNNING/INCOMPLETE 外的失败（超时 /
                // Tracing.end 被拒等）Chrome 侧可能仍在 tracing——回填时须把 active
                // 复原为 true，重试 stop 才能通过占位守卫并走完整收集
                state.tracing.active = true;
                watched.profiler.lock().unwrap().replace(state);
            }
            Err(mapped)
        }
    }
}

/// kit tracing 的 String 错误 → chrome-host 错误码（集成层契约；不复用
/// refs::map_kit_error——其 not found/visible 规则针对元素链文案，会误伤
/// tracing 文案）。
fn map_profiler_error(raw: &str, op: &str) -> AppError {
    let m = raw.to_lowercase();
    if m.contains("already active") || m.contains("already started") || m.contains("tracing is already") {
        AppError::conflict(
            "PAGE_PROFILER_ALREADY_ACTIVE",
            format!("{raw}（Chrome 侧 tracing 仍在运行；若本地无运行态，重启实例可恢复）"),
        )
    } else if m.contains("no profiling in progress") {
        AppError::conflict("PAGE_PROFILER_NOT_RUNNING", raw.to_string())
    } else if m.contains("事件流溢出") {
        AppError::business(504, "PAGE_PROFILER_INCOMPLETE", raw.to_string())
    } else if m.contains("timed out") {
        AppError::business(
            504,
            "PAGE_TOOL_TIMEOUT",
            format!("profiler {op} {raw}（可重试；tracing 仍 active）"),
        )
    } else {
        crate::domain::page_control::PageControlError::action_failed(format!(
            "profiler {op}: {raw}"
        ))
        .into()
    }
}
