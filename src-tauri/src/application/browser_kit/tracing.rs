// Vendored from vercel-labs/agent-browser (Apache-2.0), Copyright Vercel, Inc.
// Upstream: https://github.com/vercel-labs/agent-browser @e0c121a96d3a5412e2078e0c8eba3f4d2db2b616 cli/src/native/tracing.rs
// License text: LICENSES/Apache-2.0-agent-browser.txt
// CHROME-HOST ADAPTATIONS (M0 机械 vendor): import 路径改写到 browser_kit 模块布局，其余未改。
// 后续适配改动须在本文件继续登记。
// - 运行时字符串治理：默认输出目录 ~/.agent-browser|<tmp>/agent-browser → chrome-host（本项目集成恒传显式 out 路径，此默认仅兜底）。
// - profiler_stop/trace_stop（review F-G-03）：broadcast Lagged 不再当作「收集完成」——记 lagged 后 continue 等 tracingComplete；
//   叠加「无进展超时」（距最后一次收到任何事件 > NO_PROGRESS_TIMEOUT → Err，文案固定形态供集成层映射 PAGE_PROFILER_INCOMPLETE）；
//   返回 JSON 增 "lagged"（有则写）。
// - profiler_stop（review F-G-06）：to_string + fs::write 包 spawn_blocking（大 trace 落盘不阻塞 runtime）。
// - MAX_PROFILE_EVENTS（review F-G-05）：5_000_000 → 500_000（内存护栏，warning 文案带 eventCount 与上限）。

use serde_json::{json, Value};
use std::path::PathBuf;

use crate::application::browser_kit::client::CdpClient;

const MAX_PROFILE_EVENTS: usize = 500_000;

/// stop 收集期的「无进展超时」（F-G-03）：距最后一次收到**任何**事件超过此时长
/// 即判事件流溢出吞掉了 tracingComplete——返回 Err 而非等满 30s（tracingComplete
/// 正常应在 Tracing.end 后数百 ms 内到达）。
const NO_PROGRESS_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(5);

/// stop 收集「无进展超时」的错误文案（集成层按 contains("事件流溢出") 映射
/// PAGE_PROFILER_INCOMPLETE——改动文案需同步 page_service/profiler.rs）。
pub const PROFILER_INCOMPLETE_MSG: &str =
    "Profiler stop: 事件流溢出，trace 不完整；请重新 profiler-start";

const DEFAULT_PROFILER_CATEGORIES: &[&str] = &[
    "devtools.timeline",
    "disabled-by-default-devtools.timeline",
    "disabled-by-default-devtools.timeline.frame",
    "disabled-by-default-devtools.timeline.stack",
    "v8.execute",
    "disabled-by-default-v8.cpu_profiler",
    "disabled-by-default-v8.cpu_profiler.hires",
    "v8",
    "disabled-by-default-v8.runtime_stats",
    "blink",
    "blink.user_timing",
    "latencyInfo",
    "renderer.scheduler",
    "sequence_manager",
    "toplevel",
];

pub struct TracingState {
    pub active: bool,
    pub events: Vec<Value>,
    pub events_dropped: bool,
}

impl TracingState {
    pub fn new() -> Self {
        Self {
            active: false,
            events: Vec::new(),
            events_dropped: false,
        }
    }
}

pub async fn trace_start(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
) -> Result<Value, String> {
    if tracing_state.active {
        return Err("Tracing already active".to_string());
    }

    client
        .send_command(
            "Tracing.start",
            Some(json!({
                "traceConfig": {
                    "recordMode": "recordContinuously",
                },
                "transferMode": "ReturnAsStream",
            })),
            Some(session_id),
        )
        .await?;

    tracing_state.active = true;
    tracing_state.events.clear();
    tracing_state.events_dropped = false;

    Ok(json!({ "started": true }))
}

pub async fn trace_stop(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
    path: Option<&str>,
) -> Result<Value, String> {
    if !tracing_state.active {
        return Err("No tracing in progress".to_string());
    }
    // 入口即复位 active：下方任何 early-return（Tracing.end 失败 / 无进展超时 /
    // rx Closed / IO 流读取失败）都必须让会话可重新 start；否则永久 "already active"。
    // 正常出口再置一次幂等无害。
    tracing_state.active = false;

    // Subscribe to events before stopping
    let mut rx = client.subscribe();

    client
        .send_command_no_params("Tracing.end", Some(session_id))
        .await?;

    // Collect trace data with timeout
    let mut trace_events: Vec<Value> = Vec::new();
    // 唯一的 break 路径（tracingComplete）必然赋值；其余路径全部 return
    let stream_handle: Option<String>;
    let mut lagged: u64 = 0;

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);
    let mut last_progress = tokio::time::Instant::now();

    loop {
        let wait_until = deadline.min(last_progress + NO_PROGRESS_TIMEOUT);
        let result = tokio::time::timeout_at(wait_until, rx.recv()).await;

        match result {
            Ok(Ok(event)) => {
                last_progress = tokio::time::Instant::now();
                if event.session_id.as_deref() != Some(session_id) {
                    continue;
                }
                match event.method.as_str() {
                    "Tracing.dataCollected" => {
                        if let Some(arr) = event.params.get("value").and_then(|v| v.as_array()) {
                            trace_events.extend(arr.iter().cloned());
                        }
                    }
                    "Tracing.tracingComplete" => {
                        stream_handle = event
                            .params
                            .get("stream")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        break;
                    }
                    _ => {}
                }
            }
            // 慢订阅者丢旧帧：不等于收集完成（tracingComplete 可能仍在途），继续等
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                lagged = lagged.saturating_add(n as u64);
            }
            // 发送端已 drop（Watched 死亡）：不会再有 tracingComplete
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err(PROFILER_INCOMPLETE_MSG.to_string());
            }
            Err(_) => {
                if last_progress.elapsed() >= NO_PROGRESS_TIMEOUT {
                    // 无进展：事件流溢出大概率吞掉了 tracingComplete
                    return Err(PROFILER_INCOMPLETE_MSG.to_string());
                }
                return Err("Tracing stop timed out after 30s".to_string());
            }
        }
    }

    // If ReturnAsStream mode was used, read trace data from the IO stream
    if let Some(handle) = stream_handle {
        if trace_events.is_empty() {
            let stream_data = read_io_stream(client, session_id, &handle).await?;
            if let Ok(parsed) = serde_json::from_str::<Value>(&stream_data) {
                if let Some(events) = parsed.get("traceEvents").and_then(|v| v.as_array()) {
                    trace_events.extend(events.iter().cloned());
                }
            } else {
                // Try parsing as newline-delimited JSON
                for line in stream_data.lines() {
                    if let Ok(val) = serde_json::from_str::<Value>(line) {
                        if let Some(events) = val.get("traceEvents").and_then(|v| v.as_array()) {
                            trace_events.extend(events.iter().cloned());
                        } else {
                            trace_events.push(val);
                        }
                    }
                }
            }
        }
        // Close the IO stream
        let _ = client
            .send_command(
                "IO.close",
                Some(json!({ "handle": handle })),
                Some(session_id),
            )
            .await;
    }

    tracing_state.active = false;

    let save_path = match path {
        Some(p) => p.to_string(),
        None => {
            let dir = get_traces_dir();
            let _ = std::fs::create_dir_all(&dir);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            dir.join(format!("trace-{}.json", timestamp))
                .to_string_lossy()
                .to_string()
        }
    };

    let trace_json = json!({ "traceEvents": trace_events });
    let event_count = trace_events.len();
    let json_str = serde_json::to_string(&trace_json)
        .map_err(|e| format!("Failed to serialize trace: {}", e))?;
    std::fs::write(&save_path, json_str)
        .map_err(|e| format!("Failed to write trace to {}: {}", save_path, e))?;

    let mut result = json!({ "path": save_path, "eventCount": event_count });
    if lagged > 0 {
        result.as_object_mut().unwrap().insert("lagged".to_string(), json!(lagged));
    }
    Ok(result)
}

pub async fn profiler_start(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
    categories: Option<Vec<String>>,
) -> Result<Value, String> {
    if tracing_state.active {
        return Err("Profiling/tracing already active".to_string());
    }

    let cats: Vec<String> = categories.unwrap_or_else(|| {
        DEFAULT_PROFILER_CATEGORIES
            .iter()
            .map(|s| s.to_string())
            .collect()
    });

    client
        .send_command(
            "Tracing.start",
            Some(json!({
                "traceConfig": {
                    "includedCategories": cats,
                    "enableSampling": true,
                },
                "transferMode": "ReportEvents",
            })),
            Some(session_id),
        )
        .await?;

    tracing_state.active = true;
    tracing_state.events.clear();
    tracing_state.events_dropped = false;

    Ok(json!({ "started": true }))
}

pub async fn profiler_stop(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
    path: Option<&str>,
) -> Result<Value, String> {
    if !tracing_state.active {
        return Err("No profiling in progress".to_string());
    }
    // 入口即复位 active：early-return 路径（Tracing.end 失败 / 无进展超时 /
    // rx Closed）不再把会话卡死在 "already active"
    tracing_state.active = false;

    let mut rx = client.subscribe();

    client
        .send_command_no_params("Tracing.end", Some(session_id))
        .await?;

    let mut events: Vec<Value> = Vec::new();
    let mut dropped = false;
    let mut lagged: u64 = 0;
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);
    let mut last_progress = tokio::time::Instant::now();

    loop {
        let wait_until = deadline.min(last_progress + NO_PROGRESS_TIMEOUT);
        let result = tokio::time::timeout_at(wait_until, rx.recv()).await;

        match result {
            Ok(Ok(event)) => {
                last_progress = tokio::time::Instant::now();
                if event.session_id.as_deref() != Some(session_id) {
                    continue;
                }
                match event.method.as_str() {
                    "Tracing.dataCollected" => {
                        if let Some(arr) = event.params.get("value").and_then(|v| v.as_array()) {
                            if events.len() + arr.len() > MAX_PROFILE_EVENTS {
                                dropped = true;
                            } else {
                                events.extend(arr.iter().cloned());
                            }
                        }
                    }
                    "Tracing.tracingComplete" => {
                        break;
                    }
                    _ => {}
                }
            }
            // 慢订阅者丢旧帧（如录屏帧洪峰）：不等于收集完成——tracingComplete
            // 可能仍在途，记 lagged 后继续等；交给无进展超时兜底
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                lagged = lagged.saturating_add(n as u64);
            }
            // 发送端已 drop（Watched 死亡）：不会再有 tracingComplete
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err(PROFILER_INCOMPLETE_MSG.to_string());
            }
            Err(_) => {
                if last_progress.elapsed() >= NO_PROGRESS_TIMEOUT {
                    // 无进展：事件流溢出大概率吞掉了 tracingComplete
                    return Err(PROFILER_INCOMPLETE_MSG.to_string());
                }
                return Err("Profiler stop timed out after 30s".to_string());
            }
        }
    }

    // 先终结本地状态再落盘（spawn_blocking 失败也不悬置）
    tracing_state.active = false;

    let save_path = match path {
        Some(p) => p.to_string(),
        None => {
            let dir = get_profiles_dir();
            let _ = std::fs::create_dir_all(&dir);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            dir.join(format!("profile-{}.json", timestamp))
                .to_string_lossy()
                .to_string()
        }
    };

    let clock_domain = get_clock_domain();
    let mut profile = json!({ "traceEvents": events });
    if let Some(cd) = clock_domain {
        profile
            .as_object_mut()
            .unwrap()
            .insert("metadata".to_string(), json!({ "clock-domain": cd }));
    }

    let event_count = event_count_of(&profile);
    let save_path_for_task = save_path.clone();
    tokio::task::spawn_blocking(move || {
        let json_str = serde_json::to_string(&profile)
            .map_err(|e| format!("Failed to serialize profile: {}", e))?;
        std::fs::write(&save_path_for_task, json_str).map_err(|e| {
            format!(
                "Failed to write profile to {}: {}",
                save_path_for_task, e
            )
        })?;
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("profile write task failed: {}", e))??;

    let mut result = json!({ "path": save_path, "eventCount": event_count });
    if dropped {
        result.as_object_mut().unwrap().insert(
            "warning".to_string(),
            Value::String(format!(
                "Events exceeded {} limit; some dropped (eventCount={event_count})",
                MAX_PROFILE_EVENTS
            )),
        );
    }
    if lagged > 0 {
        result.as_object_mut().unwrap().insert("lagged".to_string(), json!(lagged));
    }

    Ok(result)
}

/// profile JSON 的 traceEvents 条数（events 已 move 进 profile 后的计数来源）
fn event_count_of(profile: &Value) -> usize {
    profile
        .get("traceEvents")
        .and_then(|v| v.as_array())
        .map(Vec::len)
        .unwrap_or(0)
}

/// Read all data from a CDP IO stream handle.
async fn read_io_stream(
    client: &CdpClient,
    session_id: &str,
    handle: &str,
) -> Result<String, String> {
    let mut data = String::new();
    loop {
        let result = client
            .send_command(
                "IO.read",
                Some(json!({
                    "handle": handle,
                    "size": 1024 * 1024,
                })),
                Some(session_id),
            )
            .await?;

        if let Some(chunk) = result.get("data").and_then(|v| v.as_str()) {
            data.push_str(chunk);
        }

        let eof = result.get("eof").and_then(|v| v.as_bool()).unwrap_or(true);
        if eof {
            break;
        }
    }
    Ok(data)
}

fn get_clock_domain() -> Option<&'static str> {
    if cfg!(target_os = "linux") {
        Some("LINUX_CLOCK_MONOTONIC")
    } else if cfg!(target_os = "macos") {
        Some("MAC_MACH_ABSOLUTE_TIME")
    } else {
        None
    }
}

fn get_traces_dir() -> PathBuf {
    if let Some(home) = std::env::home_dir() {
        home.join(".chrome-host").join("tmp").join("traces")
    } else {
        std::env::temp_dir().join("chrome-host").join("traces")
    }
}

fn get_profiles_dir() -> PathBuf {
    if let Some(home) = std::env::home_dir() {
        home.join(".chrome-host").join("tmp").join("profiles")
    } else {
        std::env::temp_dir().join("chrome-host").join("profiles")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AppError;
    use crate::infrastructure::cdp::page_cdp::{PageCdp, PageCdpFuture};
    use std::sync::{Arc, Mutex};

    struct FakeConn {
        fail_method: &'static str,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl PageCdp for FakeConn {
        fn send_value<'a>(
            &'a self,
            method: &'a str,
            _params: Value,
            _session_id: Option<&'a str>,
        ) -> PageCdpFuture<'a> {
            let calls = Arc::clone(&self.calls);
            let method_s = method.to_string();
            let fail_method = self.fail_method;
            Box::pin(async move {
                calls.lock().unwrap().push(method_s.clone());
                if method_s == fail_method {
                    Err(AppError::business(500, "CDP_COMMAND_FAILED", "simulated failure"))
                } else {
                    Ok(json!({}))
                }
            })
        }
    }

    fn fake_client(fail_method: &'static str) -> CdpClient {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let conn = Arc::new(FakeConn { fail_method, calls });
        let (bus, _) = tokio::sync::broadcast::channel(16);
        CdpClient::new(conn, bus)
    }

    /// trace_stop 的 early-return（这里用 Tracing.end 失败触发）必须复位 active，
    /// 之后 trace_start 可再次成功（不再报 already active）。
    #[tokio::test]
    async fn trace_stop_failure_resets_active_and_allows_restart() {
        let client = fake_client("Tracing.end");
        let mut st = TracingState::new();
        trace_start(&client, "S1", &mut st).await.unwrap();
        assert!(st.active);
        let err = trace_stop(&client, "S1", &mut st, None).await.unwrap_err();
        assert!(err.contains("simulated failure"), "{err}");
        assert!(!st.active, "early-return 后 active 必须复位");
        trace_start(&client, "S1", &mut st)
            .await
            .expect("失败路径后重新 trace_start 必须成功");
        assert!(st.active);
    }

    /// profiler_stop 同款：Tracing.end 失败后 active 复位、profiler_start 可重来。
    #[tokio::test]
    async fn profiler_stop_failure_resets_active_and_allows_restart() {
        let client = fake_client("Tracing.end");
        let mut st = TracingState::new();
        profiler_start(&client, "S1", &mut st, None).await.unwrap();
        assert!(st.active);
        let err = profiler_stop(&client, "S1", &mut st, None).await.unwrap_err();
        assert!(err.contains("simulated failure"), "{err}");
        assert!(!st.active, "early-return 后 active 必须复位");
        profiler_start(&client, "S1", &mut st, None)
            .await
            .expect("失败路径后重新 profiler_start 必须成功");
    }
}
