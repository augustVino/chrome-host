//! 状态对账：DB 存配置与最近状态，实时状态以真实进程为准。
//! 读路径惰性对账 + 应用启动全量对账，无后台轮询。
//!
//! 判定策略（防误判的三层防线）：
//! 1. pid 探活失败 ≠ 一定死亡：Chrome 可能 relaunch 换 pid / argv 变化——
//!    判死前必须 CDP 二次确认（CDP 端口有响应 = 浏览器必活着），并用 ps 重关联 pid
//! 2. 进程活着 + CDP page 数为 0（启动缓冲期后）= 用户关闭了全部窗口（macOS 关窗不退进程）
//!    → 视为用户主动关闭 → 优雅终止进程 + 置 stopped
//! 3. 退出事件由 reaper 回调直推（instance_service），对账只做兜底修正

use std::path::Path;
use std::sync::Arc;


use super::activity::Activity;
use super::diagnostics_service::DiagnosticsService;
use super::session_service::SessionService;
use crate::domain::instance::{Instance, InstanceStatus, RuntimeUpdate};
use crate::error::AppError;
use crate::infrastructure::cdp;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;
use crate::infrastructure::platform;
use crate::infrastructure::process::ProcessManager;
use crate::infrastructure::proxy::ProxyManager;

/// starting 状态超过该时长仍无 pid → 兜底置 error（launch 从未成功完成的遗留，
/// 如应用在内核下载期间崩溃；给足内核下载时间）
const STARTING_NO_PID_TIMEOUT_MS: i64 = 300_000;

/// starting 且已写入 pid 的在途宽限：pid 落库后启动流程还要走 CDP 等待(≤10s) + Cookie 注入 +
/// 扩展逐个 loadUnpacked + 启动页，期间不再刷 updated_at；一次探活失败不判死（探活失败≠死亡，
/// 防慢机 / 远程 hosts 源下状态闪“异常”，或用户此时点 start 二次 launch 同 profile）。
/// 覆盖上界 60s；Starting 阶段进程真正死亡由退出 watcher 事件驱动即时收尾，宽限只是兜底
const STARTING_PID_IN_FLIGHT_MS: i64 = 60_000;

/// 启动缓冲期：CDP 就绪后初始 tab 未必立即可见，此窗口内不做关窗判定
const TAB_CHECK_GRACE_MS: i64 = 10_000;

/// 关窗检测的连续确认：首次读到 0 个 page 只记录不动作，距首次 ≥2.5s 仍为空才动手，
/// 防 Chrome 启动瞬间 / CDP 瞬时异常导致的误杀
const TAB_EMPTY_CONFIRM_MS: i64 = 2_500;

static EMPTY_TAB_SINCE: once_cell::sync::Lazy<
    std::sync::Mutex<std::collections::HashMap<String, i64>>,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// starting 超时兜底的纯判定（便于单测覆盖各分支）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartingTimeoutAction {
    /// 仍在宽限期或无需动作
    Keep,
    /// 进程活着且 CDP 可达：补置 running
    MarkRunning,
    /// 启动已失联：置 error（活进程需回收）
    MarkError,
}

fn starting_timeout_action(
    alive: bool,
    pid_present: bool,
    elapsed_ms: i64,
    cdp_alive: bool,
) -> StartingTimeoutAction {
    if alive {
        if elapsed_ms < STARTING_PID_IN_FLIGHT_MS {
            return StartingTimeoutAction::Keep;
        }
        return if cdp_alive {
            StartingTimeoutAction::MarkRunning
        } else {
            StartingTimeoutAction::MarkError
        };
    }
    if !pid_present && elapsed_ms < STARTING_NO_PID_TIMEOUT_MS {
        return StartingTimeoutAction::Keep;
    }
    if pid_present && elapsed_ms < STARTING_PID_IN_FLIGHT_MS {
        return StartingTimeoutAction::Keep;
    }
    StartingTimeoutAction::MarkError
}

/// 确认死亡后的 CAS 收尾（纯逻辑抽出便于用真实仓储 + ProxyRegistry 单测）：
/// 旧对账快照与库里当前行状态/pid 已变（并发 start/stop 推进了一代）→ 放弃，不覆盖；
/// 否则按状态走对应 CAS，只有抢到置位权的一方才 shutdown 代理并返回待发事件。
async fn finalize_dead(
    instances: &InstanceRepository,
    proxies: &dyn ProxyManager,
    id: &str,
    status: InstanceStatus,
    pid: Option<u32>,
    now: i64,
) -> Result<Option<&'static str>, AppError> {
    let latest = match instances.get(id) {
        Ok(row) => row,
        Err(_) => return Ok(None),
    };
    if latest.status != status || latest.pid != pid {
        return Ok(None);
    }
    if status == InstanceStatus::Starting {
        if !instances.mark_error_if_starting(id)? {
            return Ok(None);
        }
        proxies.shutdown(id).await;
        Ok(Some("instance-error"))
    } else {
        if !instances.mark_stopped_if_alive(id, now)? {
            return Ok(None);
        }
        proxies.shutdown(id).await;
        Ok(Some("instance-stopped"))
    }
}

/// starting 超时兜底补置 running 的 CAS 收尾：仅当行仍为 starting 且 pid 未变时置 running。
/// CDP 探活 await 期间用户 stop（行已 stopped）或重新 start（换了 pid）时返回 false，
/// 不允许旧对账把行写回 running 或发 instance-started / 挂 watcher。
fn mark_running_if_still_starting(
    instances: &InstanceRepository,
    id: &str,
    pid: Option<u32>,
    started_at: i64,
) -> Result<bool, AppError> {
    let latest = match instances.get(id) {
        Ok(row) => row,
        Err(_) => return Ok(false),
    };
    if latest.status != InstanceStatus::Starting || latest.pid != pid {
        return Ok(false);
    }
    instances.mark_running_if_starting(id, pid, started_at)
}

pub struct Reconciler {
    instances: Arc<InstanceRepository>,
    process: Arc<dyn ProcessManager>,
    /// 实例代理注册表：停止/判死路径置位成功后 shutdown 代理，避免端口继续 LISTEN
    proxies: Arc<dyn ProxyManager>,
    activity: Arc<Activity>,
    sessions: Arc<SessionService>,
    /// 常驻诊断 watcher：starting 超时被补置 running 时也要挂上（该路径不经过
    /// launch_and_wait，不补则 console/network 查询面永久假空）。
    diagnostics: Arc<DiagnosticsService>,
}

impl Reconciler {
    pub fn new(
        instances: Arc<InstanceRepository>,
        process: Arc<dyn ProcessManager>,
        proxies: Arc<dyn ProxyManager>,
        activity: Arc<Activity>,
        sessions: Arc<SessionService>,
        diagnostics: Arc<DiagnosticsService>,
    ) -> Self {
        Reconciler { instances, process, proxies, activity, sessions, diagnostics }
    }

    /// 单实例对账：以真实进程状态回写 DB，返回对账后的最新视图。
    pub async fn reconcile(&self, ins: &Instance) -> Instance {
        if !ins.status.is_alive_status() {
            // 已停止/失败的实例不再进入关窗检测：清掉可能残留的「首次读到空」时间戳
            //（stop 落在 2.5s 确认窗口内时留下的 key 否则永不清理）
            EMPTY_TAB_SINCE.lock().unwrap().remove(&ins.id);
            return ins.clone();
        }

        let alive = match ins.pid {
            Some(pid) => self
                .process
                .is_alive(pid, Path::new(&ins.profile_dir))
                .unwrap_or(false),
            None => false,
        };

        if ins.status == InstanceStatus::Starting {
            return self.reconcile_starting(ins, alive).await;
        }

        // status == Running
        if alive {
            // 关窗检测：用户关闭全部窗口（macOS 关窗不退进程）→ 视为主动关闭
            self.check_tabs_closed(ins).await;
            return self.fresh(ins);
        }

        // pid 探活失败 ≠ 一定死亡：CDP 二次确认（端口有响应 = 浏览器必活着）
        let port = match ins.cdp_port {
            Some(p) => p,
            None => return self.mark_dead(ins).await,
        };
        if cdp::client::version(port).await.is_ok() {
            // 浏览器活着：尝试 pid 重关联（Chrome relaunch 换 pid 的场景）
            match platform::scan_pid_by_profile(Path::new(&ins.profile_dir)) {
                Some(new_pid) if Some(new_pid) != ins.pid => {
                    tracing::info!(
                        "[reconcile] pid 漂移重关联: {} {} -> {}",
                        ins.id, ins.pid.unwrap_or_default(), new_pid
                    );
                    let _ = self.instances.update_runtime(
                        &ins.id,
                        RuntimeUpdate { pid: Some(new_pid), ..Default::default() },
                    );
                }
                _ => {}
            }
            return self.fresh(ins);
        }

        self.mark_dead(ins).await
    }

    /// starting 状态的对账：pid 死 = 启动失败；无 pid 在宽限期内不动（内核下载中）；
    /// pid 活着但超过在途宽限（启动流程 future 被 drop / 应用重启遗留）同样兜底：
    /// CDP 探活成功补置 running，否则终止进程并置 error。
    async fn reconcile_starting(&self, ins: &Instance, alive: bool) -> Instance {
        let now = chrono::Utc::now().timestamp_millis();
        let elapsed = now - ins.updated_at;
        if !alive {
            if ins.pid.is_none() && elapsed < STARTING_NO_PID_TIMEOUT_MS {
                return ins.clone(); // create/start 流程仍在推进（如内核下载）。
                // 注意用 updated_at（每次 start 都刷新）而非 created_at，
                // 否则老实例重新 start 会被误判为启动失败（状态闪“异常”）
            }
            // 补充防线：pid 已写入（spawn 完成）但 CDP 未就绪的在途窗口，
            // 一次探活毛刺（ps 竞态 / ps spawn 失败 Err→false）不可判死——start() 在途
            // 会持续推进（mark_starting/pid 写入都刷 updated_at），宽限覆盖 CDP 超时(10s)
            // + 注入 + 扩展加载 + 启动页。否则快速 stop→start 衔接时会闪“异常”再变
            // “运行中”（用户实证，日志见 [reconcile] starting 兕底判失败）
            if ins.pid.is_some() && elapsed < STARTING_PID_IN_FLIGHT_MS {
                return ins.clone();
            }
        }
        // 进程活着且超过在途宽限：启动流程可能已丢失（应用被杀 / HTTP 客户端断开
        // future 被 drop），此时用 CDP 探活确认浏览器仍在工作，否则永不推进。
        let cdp_alive = if alive && elapsed >= STARTING_PID_IN_FLIGHT_MS {
            match ins.cdp_port {
                Some(port) => cdp::client::version(port).await.is_ok(),
                None => false,
            }
        } else {
            false
        };
        match starting_timeout_action(alive, ins.pid.is_some(), elapsed, cdp_alive) {
            StartingTimeoutAction::Keep => ins.clone(),
            StartingTimeoutAction::MarkRunning => {
                // CAS 置 InstanceStatus::Running（仅 starting 且 pid 未变）：CDP 探活 await
                // 期间被并发 stop / 新 start 抢先时不得覆盖、不发事件、不挂 watcher
                let won = mark_running_if_still_starting(
                    &self.instances,
                    &ins.id,
                    ins.pid,
                    ins.started_at.unwrap_or(now),
                )
                .unwrap_or(false);
                if won {
                    tracing::info!(
                        "[reconcile] starting 超时但进程存活且 CDP 可达，补置 running: ins={} pid={:?} updated_at 距今 {}ms",
                        ins.id,
                        ins.pid,
                        elapsed
                    );
                    self.emit("instance-started", &ins.id);
                    // 补挂常驻诊断 watcher：该路径绕过了 launch_and_wait 的 spawn，
                    // 不补则被救回的实例 console/network 查询面一直是假空数据/409
                    if let Some(port) = ins.cdp_port {
                        self.diagnostics.spawn(&ins.id, port);
                    }
                } else {
                    tracing::info!(
                        "[reconcile] starting 补置 running 的 CAS 输给并发状态变更，保留最新状态: ins={} status={:?}",
                        ins.id,
                        ins.status
                    );
                }
                self.fresh(ins)
            }
            StartingTimeoutAction::MarkError => {
                // CAS 仅 starting → error：并发的 start 已推进/重新拉起时不得覆盖，也不得发事件
                // 或 shutdown 代理（否则误关新代的代理）；只有抢到置位权才收尾。
                // 先落 InstanceStatus::Error 再 terminate：退出 watcher 的 is_alive_status 门卫
                // 看到 error 后自然跳过，避免 stopped 抢先覆盖 error 并丢掉 instance-error 事件
                let won = self.instances.mark_error_if_starting(&ins.id).unwrap_or(false);
                if won {
                    tracing::warn!(
                        "[reconcile] starting 兕底判失败: ins={} pid={:?} alive={} updated_at 距今 {}ms（宽限期外）",
                        ins.id,
                        ins.pid,
                        alive,
                        elapsed
                    );
                    self.emit("instance-error", &ins.id);
                    self.proxies.shutdown(&ins.id).await;
                    if alive {
                        if let Some(pid) = ins.pid {
                            let _ = self.process.terminate(pid);
                        }
                    }
                }
                self.fresh(ins)
            }
        }
    }

    /// 关窗检测（macOS）：全部窗口关闭后进程仍在，视为用户主动关闭 → 优雅终止。
    /// CDP 查询失败（Chrome 忙/暂时不可达）→ 跳过本次判定，保守不动作。
    async fn check_tabs_closed(&self, ins: &Instance) {
        let Some(port) = ins.cdp_port else { return };
        let Some(started_at) = ins.started_at else { return };
        let now = chrono::Utc::now().timestamp_millis();
        if now - started_at < TAB_CHECK_GRACE_MS {
            return;
        }
        let pages = match cdp::client::list_targets(port).await {
            Ok(targets) => targets.iter().filter(|t| t.target_type == "page").count(),
            Err(_) => return, // 不可达不代表关窗，交给 pid 判死路径
        };
        if pages > 0 {
            EMPTY_TAB_SINCE.lock().unwrap().remove(&ins.id);
            return;
        }

        // 连续确认：距首次读到空 ≥2.5s 仍为空才动手
        let now = chrono::Utc::now().timestamp_millis();
        {
            let mut map = EMPTY_TAB_SINCE.lock().unwrap();
            match map.get(&ins.id) {
                None => {
                    map.insert(ins.id.clone(), now);
                    return;
                }
                Some(first) if now - first < TAB_EMPTY_CONFIRM_MS => return,
                Some(_) => {
                    map.remove(&ins.id);
                }
            }
        }

        tracing::info!("[reconcile] 实例 {} 的全部窗口已关闭（连续确认），优雅终止进程", ins.id);
        // 身份层挂钩：导出 Cookie 后再终止（进程活着 CDP 才可达）
        self.sessions.on_instance_stopping(ins).await;
        // 预登记（与 stop 同构，方案 D）：terminate 之前登记，guard 在本函数末尾注销；
        // CAS 输给退出 watcher 时**只注销、不等待**——本函数在 GET 读路径（对账）里执行，
        // 等待会让读请求阻塞数秒到十数秒；等待由后续的 start/create/delete 自己做
        let inflight = ins.pid.map(|_| self.sessions.begin_promote(&ins.id));
        if let Some(pid) = ins.pid {
            // terminate 失败且探活仍活时不得 CAS 置 stopped：DB=stopped 但
            // Chrome 活着会让 keepAlive 拉起第二个 Chrome 共用同一 profile_dir（Cookies
            // SQLite 并发写撕裂）——与 stop 主路径的 terminate 早退纪律对齐
            if self.process.terminate(pid).is_err()
                && self
                    .process
                    .is_alive(pid, Path::new(&ins.profile_dir))
                    .unwrap_or(false)
            {
                tracing::warn!(
                    "[reconcile] 实例 {} 关窗终止失败且进程仍存活，本轮跳过置位（避免双 Chrome 共用 profile）",
                    ins.id
                );
                drop(inflight);
                return;
            }
        }
        // CAS 置位：与 stop 主路径/退出 watcher 防双 promote（同 instance_service）
        if self
            .instances
            .mark_stopped_if_alive(&ins.id, chrono::Utc::now().timestamp_millis())
            .unwrap_or(false)
        {
            self.emit("instance-stopped", &ins.id);
            self.sessions.on_instance_stopped(&ins.environment_id, &ins.id).await;
            self.proxies.shutdown(&ins.id).await;
        }
        drop(inflight);
    }

    /// 确认死亡：running → stopped；starting → error。CAS 输（并发已推进新状态）时不覆盖、
    /// 不重复发事件，返回最新行视图
    async fn mark_dead(&self, ins: &Instance) -> Instance {
        let now = chrono::Utc::now().timestamp_millis();
        match finalize_dead(&self.instances, self.proxies.as_ref(), &ins.id, ins.status, ins.pid, now).await {
            Ok(Some(event)) => {
                tracing::warn!("[reconcile] 确认死亡: ins={} status={:?} pid={:?} → {event}", ins.id, ins.status, ins.pid);
                self.emit(event, &ins.id);
            }
            Ok(None) => {
                tracing::info!(
                    "[reconcile] 死亡置位 CAS 输给并发状态变更，保留最新状态: ins={} status={:?}",
                    ins.id,
                    ins.status
                );
            }
            Err(e) => tracing::warn!("[reconcile] 死亡置位失败: ins={} {e}", ins.id),
        }
        self.fresh(ins)
    }

    /// 启动时对账全部实例
    pub async fn reconcile_all(&self) {
        match self.instances.list_all() {
            Ok(all) => {
                for ins in &all {
                    self.reconcile(ins).await;
                }
                tracing::info!("启动对账完成: {} 个实例", all.len());
            }
            Err(e) => tracing::error!("启动对账失败: {e}"),
        }
    }

    /// 读取对账后的实例（供 Service 读路径使用）
    pub async fn reconciled(&self, id: &str) -> Result<Instance, AppError> {
        let ins = self.instances.get(id)?;
        Ok(self.reconcile(&ins).await)
    }

    fn fresh(&self, ins: &Instance) -> Instance {
        self.instances.get(&ins.id).unwrap_or_else(|_| ins.clone())
    }

    fn emit(&self, event: &str, id: &str) {
        self.activity.record("warn", event, None, Some(id), "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// starting 兜底判定：进程活着 + 超宽限 + CDP 可达 → 补置 running；
    /// CDP 不可达 → 置 error（并回收进程）；宽限期内保持 starting。
    #[test]
    fn starting_timeout_action_covers_alive_probe_and_grace() {
        assert_eq!(
            starting_timeout_action(true, true, STARTING_PID_IN_FLIGHT_MS - 1, true),
            StartingTimeoutAction::Keep,
            "在途宽限内（即使 CDP 当前探活成功）保持 starting"
        );
        assert_eq!(
            starting_timeout_action(true, true, STARTING_PID_IN_FLIGHT_MS, true),
            StartingTimeoutAction::MarkRunning,
            "超过宽限且 CDP 可达 → 补置 running"
        );
        assert_eq!(
            starting_timeout_action(true, true, STARTING_PID_IN_FLIGHT_MS, false),
            StartingTimeoutAction::MarkError,
            "超过宽限且 CDP 探活失败 → 置 error/terminate"
        );
        assert_eq!(
            starting_timeout_action(true, false, STARTING_PID_IN_FLIGHT_MS, false),
            StartingTimeoutAction::MarkError,
            "alive 但 pid 缺失也按超时判定"
        );
        assert_eq!(
            starting_timeout_action(false, false, STARTING_NO_PID_TIMEOUT_MS - 1, false),
            StartingTimeoutAction::Keep,
            "无 pid 且内核下载宽限内保持 starting"
        );
        assert_eq!(
            starting_timeout_action(false, false, STARTING_NO_PID_TIMEOUT_MS, false),
            StartingTimeoutAction::MarkError,
            "无 pid 超宽限 → error"
        );
        assert_eq!(
            starting_timeout_action(false, true, STARTING_PID_IN_FLIGHT_MS, false),
            StartingTimeoutAction::MarkError,
            "pid 已死且超宽限 → error"
        );
    }

    /// 源码守卫：alive 分支超时后必须做 CDP 探活，且 MarkError 分支先落 error 再 terminate
    #[test]
    fn reconcile_starting_alive_timeout_probes_cdp_and_marks_error_first() {
        let src = include_str!("reconciler.rs");
        let start = src.find("async fn reconcile_starting(").unwrap();
        let body = &src[start..];
        let probe = body.find("cdp::client::version(port)").expect("alive 超时需 CDP 探活");
        let mark_error = body.find("StartingTimeoutAction::MarkError").expect("MarkError 分支");
        let update_error = body[mark_error..].find("InstanceStatus::Error").unwrap() + mark_error;
        let emit = body[mark_error..].find("instance-error").unwrap() + mark_error;
        let terminate = body[mark_error..].find("terminate(pid)").unwrap() + mark_error;
        let action_call = body.find("starting_timeout_action(").unwrap();
        assert!(probe < action_call, "CDP 探活发生在超时判定之前");
        assert!(update_error < terminate, "先置 error 再 terminate，防 watcher 抢先置 stopped");
        assert!(emit < terminate, "instance-error 事件在 terminate 之前");
        assert!(body.contains("instance-started"), "CDP 探活成功时补置 running 并记录事件");
    }

    /// 源码守卫：Reconciler 必须注入 ProxyManager，并在三条置死/停止路径成功收尾时
    /// shutdown 实例代理（否则 macOS 关全部窗口 / 启动兜底判死后代理端口仍 LISTEN）。
    /// main 装配必须传入 proxies.clone()。
    #[test]
    fn reconciler_shuts_down_proxy_on_dead_paths_and_main_injects_it() {
        let src = include_str!("reconciler.rs");
        let st = src.find("pub struct Reconciler").expect("Reconciler 定义");
        let st_end = src[st..].find('}').unwrap() + st;
        assert!(
            src[st..st_end].contains("proxies: Arc<dyn ProxyManager>"),
            "Reconciler 持有 ProxyManager"
        );

        let check = src.find("async fn check_tabs_closed(").expect("check_tabs_closed");
        let check_end = src[check..].find("fn mark_dead(").map(|i| i + check).expect("mark_dead 边界");
        let check_body = &src[check..check_end];
        let cas = check_body.find("mark_stopped_if_alive").expect("关窗停止走 CAS");
        let shutdown = check_body.find("self.proxies.shutdown(&ins.id).await").expect("关窗停止后 shutdown 代理");
        assert!(cas < shutdown, "check_tabs_closed 仅在 CAS 成功后 shutdown");

        let mark_error = src.find("StartingTimeoutAction::MarkError =>").expect("MarkError 分支");
        let mark_error_end = src[mark_error..]
            .find("async fn check_tabs_closed(")
            .map(|i| i + mark_error)
            .expect("MarkError 边界");
        let branch = &src[mark_error..mark_error_end];
        assert!(branch.contains("mark_error_if_starting"), "starting 判死走 CAS");
        assert!(branch.contains("self.proxies.shutdown(&ins.id).await"), "starting 判死后 shutdown 代理");

        let md = src.find("fn mark_dead(").expect("mark_dead");
        let md_end = src[md..].find("pub async fn reconcile_all(").map(|i| i + md).expect("mark_dead 边界");
        let md_body = &src[md..md_end];
        assert!(!md_body.contains("update_runtime"), "mark_dead 不得再用无条件 update_runtime 覆盖并发新状态");

        let finalize = src.find("async fn finalize_dead(").expect("finalize_dead CAS 收尾");
        let finalize_end = src[finalize..].find("impl Reconciler").or_else(|| src[finalize..].find("pub struct Reconciler")).map(|i| i + finalize).unwrap();
        let fbody = &src[finalize..finalize_end];
        assert!(fbody.contains("mark_error_if_starting") && fbody.contains("mark_stopped_if_alive"));
        assert!(fbody.contains("proxies.shutdown(id).await"), "CAS 成功后 shutdown 代理");

        let main_src = include_str!("../main.rs");
        let s = main_src.find("Reconciler::new(").expect("main 装配 Reconciler");
        let call = &main_src[s..s + 400.min(main_src.len() - s)];
        assert!(call.contains("proxies.clone()"), "main 必须把 ProxyManager 注入 Reconciler");
    }

    /// MarkRunning 兜底路径必须补挂常驻诊断 watcher（与 launch_and_wait 的
    /// diagnostics.spawn 对齐），且 main 装配把 DiagnosticsService 注入 Reconciler。
    #[test]
    fn mark_running_respawns_diagnostics_watcher() {
        let src = include_str!("reconciler.rs");
        let start = src.find("StartingTimeoutAction::MarkRunning =>").expect("MarkRunning 分支");
        let end = src[start..]
            .find("StartingTimeoutAction::MarkError =>")
            .map(|i| i + start)
            .expect("MarkError 边界");
        let branch = &src[start..end];
        let running = branch.find("InstanceStatus::Running").expect("置 running");
        let spawn = branch
            .find("self.diagnostics.spawn(&ins.id, port)")
            .expect("MarkRunning 必须调用 diagnostics.spawn");
        assert!(running < spawn, "先落 running 再挂诊断 watcher");
        let main_src = include_str!("../main.rs");
        let s = main_src.find("Reconciler::new(").expect("main 装配 Reconciler");
        let call = &main_src[s..s + 400.min(main_src.len() - s)];
        assert!(
            call.contains("diagnostics.clone()"),
            "main 必须把 Arc<DiagnosticsService> 注入 Reconciler"
        );
    }

    fn setup_instance(status: InstanceStatus, pid: Option<u32>) -> (InstanceRepository, String) {
        use crate::domain::environment::Environment;
        use crate::infrastructure::db::client;
        use crate::infrastructure::db::schema;
        use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;

        let dir = std::env::temp_dir().join(format!("cem-reconciler-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = client::init_pool(&dir.join("test.db")).unwrap();
        schema::init_schema(&pool).unwrap();
        let envs = EnvironmentRepository::new(pool.clone());
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "qa".into(),
            hosts_source_type: Default::default(),
            hosts_local_text: None,
            hosts_source_url: None,
            icon: None,
            startup_args: None,
            keep_alive: false,
            session_capture: Default::default(),
            color: None,
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();
        let instances = InstanceRepository::new(pool);
        let ins = Instance {
            id: "ins_a".into(),
            name: None,
            environment_id: "env_a".into(),
            login_profile_id: None,
            profile_dir: "/tmp/cem-reconciler-profile".into(),
            pid,
            cdp_port: Some(9333),
            proxy_port: Some(18299),
            color: None,
            proxy_set_id: None,
            status,
            host_rules: None,
            browser_version: None,
            started_at: Some(1),
            stopped_at: None,
            created_at: 1,
            updated_at: 1,
        };
        instances.insert(&ins).unwrap();
        (instances, ins.id)
    }

    async fn start_proxy_for(proxy: &crate::infrastructure::proxy::ProxyRegistry, id: &str) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        proxy
            .start(id, port, crate::infrastructure::proxy::InstanceProxyConfig::default())
            .await
            .unwrap();
    }

    /// 死亡置位成功：状态落库且代理 shutdown（端口不再 LISTEN）
    #[tokio::test]
    async fn finalize_dead_marks_state_and_shuts_down_proxy_on_cas_win() {
        use crate::infrastructure::proxy::ProxyRegistry;

        let (repo, id) = setup_instance(InstanceStatus::Running, Some(4001));
        let proxy = ProxyRegistry::new();
        start_proxy_for(&proxy, &id).await;
        let event = finalize_dead(&repo, &proxy, &id, InstanceStatus::Running, Some(4001), 1_700_000_000_123)
            .await
            .unwrap();
        assert_eq!(event, Some("instance-stopped"));
        let row = repo.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Stopped);
        assert_eq!(row.stopped_at, Some(1_700_000_000_123));
        assert!(!proxy.is_running(&id), "运行中判死后代理必须 shutdown");
        assert_eq!(proxy.port_of(&id), None);

        let (repo2, id2) = setup_instance(InstanceStatus::Starting, Some(4002));
        let proxy2 = ProxyRegistry::new();
        start_proxy_for(&proxy2, &id2).await;
        let event = finalize_dead(&repo2, &proxy2, &id2, InstanceStatus::Starting, Some(4002), 99)
            .await
            .unwrap();
        assert_eq!(event, Some("instance-error"));
        assert_eq!(repo2.get(&id2).unwrap().status, InstanceStatus::Error);
        assert!(!proxy2.is_running(&id2), "starting 判死后代理必须 shutdown");
    }

    /// 并发新代（starting/running）已落到行上时，旧对账不得覆盖状态、不得发事件、
    /// 也不得误关新一代的代理
    #[tokio::test]
    async fn finalize_dead_keeps_concurrent_state_and_skips_shutdown() {
        use crate::infrastructure::proxy::ProxyRegistry;

        let (repo, id) = setup_instance(InstanceStatus::Starting, Some(5001));
        repo.update_runtime(
            &id,
            RuntimeUpdate {
                status: Some(InstanceStatus::Running),
                pid: Some(5002),
                ..Default::default()
            },
        )
        .unwrap();
        let proxy = ProxyRegistry::new();
        start_proxy_for(&proxy, &id).await;
        let event = finalize_dead(&repo, &proxy, &id, InstanceStatus::Starting, Some(5001), 1)
            .await
            .unwrap();
        assert_eq!(event, None, "旧 starting 对账不得覆盖已成 running 的新代");
        let row = repo.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Running);
        assert_eq!(row.pid, Some(5002));
        assert!(proxy.is_running(&id), "不得误关新代代理");

        let (repo2, id2) = setup_instance(InstanceStatus::Running, Some(6001));
        repo2
            .update_runtime(
                &id2,
                RuntimeUpdate {
                    status: Some(InstanceStatus::Starting),
                    pid: Some(6002),
                    ..Default::default()
                },
            )
            .unwrap();
        let proxy2 = ProxyRegistry::new();
        start_proxy_for(&proxy2, &id2).await;
        let event = finalize_dead(&repo2, &proxy2, &id2, InstanceStatus::Running, Some(6001), 1)
            .await
            .unwrap();
        assert_eq!(event, None, "旧 running 对账不得覆盖并发 start 的 starting 新代");
        let row2 = repo2.get(&id2).unwrap();
        assert_eq!(row2.status, InstanceStatus::Starting);
        assert_eq!(row2.pid, Some(6002));
        assert!(proxy2.is_running(&id2), "不得误关新代代理");
    }

    /// MarkRunning CAS：CDP 探活 await 期间并发 stop 把行置 stopped → CAS 失败、
    /// 状态保持 stopped、不发事件；pid 被新代换掉同样失败；只有仍 starting 且
    /// pid 未变时才置 running
    #[tokio::test]
    async fn mark_running_if_still_starting_loses_to_concurrent_stop_and_pid_change() {
        let (repo, id) = setup_instance(InstanceStatus::Starting, Some(7001));
        assert!(repo.mark_stopped_if_alive(&id, 123).unwrap());
        let won = mark_running_if_still_starting(&repo, &id, Some(7001), 456).unwrap();
        assert!(!won, "并发 stop 后 MarkRunning CAS 必须输");
        let row = repo.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Stopped, "不得把 stopped 写回 running（幽灵 running）");
        assert_eq!(row.stopped_at, Some(123));

        let (repo2, id2) = setup_instance(InstanceStatus::Starting, Some(7002));
        repo2
            .update_runtime(
                &id2,
                RuntimeUpdate { pid: Some(7003), ..Default::default() },
            )
            .unwrap();
        let won = mark_running_if_still_starting(&repo2, &id2, Some(7002), 456).unwrap();
        assert!(!won, "pid 已换（新 start）时旧对账不得补置 running");
        let row = repo2.get(&id2).unwrap();
        assert_eq!(row.status, InstanceStatus::Starting);
        assert_eq!(row.pid, Some(7003));

        let (repo3, id3) = setup_instance(InstanceStatus::Starting, Some(7004));
        let won = mark_running_if_still_starting(&repo3, &id3, Some(7004), 456).unwrap();
        assert!(won, "仍 starting 且 pid 未变 → 抢到置位权");
        let row = repo3.get(&id3).unwrap();
        assert_eq!(row.status, InstanceStatus::Running);
        assert_eq!(row.started_at, Some(456));
    }

    /// 源码守卫：MarkRunning 的 emit("instance-started") 与 diagnostics.spawn 必须在
    /// CAS 成功分支内（CAS 输时不发事件、不挂 watcher），且不再用无条件 update_runtime
    #[test]
    fn mark_running_branch_emits_and_spawns_only_after_cas_win() {
        let src = include_str!("reconciler.rs");
        let start = src.find("StartingTimeoutAction::MarkRunning =>").expect("MarkRunning 分支");
        let end = src[start..]
            .find("StartingTimeoutAction::MarkError =>")
            .map(|i| i + start)
            .expect("MarkError 边界");
        let branch = &src[start..end];
        assert!(!branch.contains("update_runtime"), "MarkRunning 不得再无条件覆盖并发状态");
        let cas = branch
            .find("let won = mark_running_if_still_starting(")
            .expect("走 CAS");
        let gate = branch.find("if won {").expect("CAS 成功门控");
        let emit = branch.find("self.emit(\"instance-started\"").expect("发 instance-started");
        let spawn = branch
            .find("self.diagnostics.spawn(&ins.id, port)")
            .expect("补挂诊断 watcher");
        assert!(cas < gate, "先 CAS 再门控");
        assert!(gate < emit && gate < spawn, "emit 与 spawn 只在 CAS 成功分支内");
    }
}
