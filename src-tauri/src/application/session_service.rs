//! 会话身份层服务：实例即登录源。
//!
//! 职责：
//! - 实例停止路径挂钩：terminate 前经 CDP 导出实例私有 Cookie（尽力而为，不阻塞停止）；
//! - `session_capture` 三档策略（off / first-login / always）决定何时把实例升级为环境身份；
//! - 显式从实例捕获（REST/CLI/MCP 入口）；
//! - 保险库状态查询与回滚；
//! - 在途 promote 登记（[`PromoteInflight`]）：停止路径与 start/create/delete 之间「等待而非竞争」。
//!
//! 分层：文件层快照固化复用 ProfileService（gate 串行 + capturing→ready 状态迁移）；
//! Cookie 层（保险库）由本服务持有。两层互补：文件层覆盖磁盘态（IndexedDB 等），
//! Cookie 层覆盖运行时 Cookie（含 Chrome 从不落盘的 session cookie）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::json;
use tokio::sync::watch;

use crate::domain::environment::SessionCapture;
use crate::domain::instance::Instance;
use crate::error::AppError;
use crate::infrastructure::cdp::ws::CdpConnection;
use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;
use crate::infrastructure::paths::AppPaths;
use crate::infrastructure::session_vault::{self, SessionVault};

use super::activity::Activity;
use super::profile_service::ProfileService;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatusView {
    pub environment_id: String,
    /// 回写策略（off / first-login / always）
    pub policy: SessionCapture,
    pub generation: i64,
    pub exported_at: Option<i64>,
    pub source_instance_id: Option<String>,
    pub cookie_count: usize,
    pub history: Vec<SessionGenerationView>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionGenerationView {
    pub generation: i64,
    pub exported_at: i64,
    pub source_instance_id: Option<String>,
    pub cookie_count: usize,
}

/// 登录态提升（promote）在途登记（P1 竞态修复，方案 D）。
///
/// 问题：正常 `stop` 路径里退出 watcher 几乎总是赢得 CAS，promote 被 spawn 异步执行；
/// `restart` / `start` / `delete` 紧随其后时，母本从**正在启动的 Chrome profile** 撕裂复制、
/// `delete` 抢先删源目录把 profile 置 error、新实例在保险库写入前注入旧代。
///
/// 修法：「terminate 之前预登记 + 计数 + watch 通道」——登记早于「进程可能退出」、
/// 注销晚于「promote 完成」，等待方（start/create/delete/inject）先等在途清空再动手：
/// - 登记时机：`stop` / `stop_all_for_env` / `reconciler::check_tabs_closed` 在 `terminate` **之前**
///   `begin`（用 Drop guard 保证 `?` 早退也 end）；watcher 赢得 CAS 后再 `begin` 一次（计数 +1），
///   spawn 的 promote 任务结束注销。**watcher CAS 输时不注销**——预登记属于 stop，由 stop 自己
///   注销；若 watcher 代为注销，会在 stop 内联 promote 尚未拿锁时打开窗口；
/// - 计数而非集合：并发两次 stop 同一实例（stop + stop-all）各登记一次，CAS 赢家的 promote 尚未
///   结束时输者注销不能把 id 整个删掉，第三个等待者（launch_and_wait）会看到空集误过；
/// - CAS 输者顺序：**先注销自己的预登记再 `wait_idle`**——反了会等自己，永久挂起；
/// - watch 而非 Notify：`changed()` 以 subscribe 时刻为基线，登记变更落在「检查为空」与
///   「开始等待」之间也不会丢唤醒（Notify 需 enable() 模式才正确，易写错）。
///
/// `wait_idle` 还要「拿-放」保险库锁：同步生产者（显式 capture / restore / reset 的 promote）
/// 不登记、只持 vault_lock，必须经锁才能看见它们在途。拿-放不与其它锁嵌套持有，
/// 全库锁序仍是 vault → gate（ProfileService），不成环。
#[derive(Default)]
pub struct PromoteInflight {
    /// 按 ins_id 的在途计数（begin +1 / end −1，减到 0 删除）
    inflight: Mutex<HashMap<String, usize>>,
    /// 每次登记变更 +1，唤醒等待者
    idle_tx: watch::Sender<u64>,
}

/// 预登记的 Drop guard：创建即 `begin`，drop 即 `end`（`?` 早退 / 分支返回都不会泄漏计数）
#[must_use]
pub struct InflightGuard {
    tracker: Arc<PromoteInflight>,
    ins_id: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.tracker.end(&self.ins_id);
    }
}

impl PromoteInflight {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一次在途（同步、短临界区；可在 reaper 线程调用）。返回 guard，drop 即注销。
    pub fn begin(self: &Arc<Self>, ins_id: &str) -> InflightGuard {
        {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            *map.entry(ins_id.to_string()).or_insert(0) += 1;
        }
        self.idle_tx.send_modify(|v| *v += 1);
        InflightGuard { tracker: self.clone(), ins_id: ins_id.to_string() }
    }

    /// 注销一次在途（guard drop 调用；spawn 的 promote 任务末尾经 guard drop 执行）
    fn end(&self, ins_id: &str) {
        {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = map.get_mut(ins_id) {
                if *n <= 1 {
                    map.remove(ins_id);
                } else {
                    *n -= 1;
                }
            }
        }
        self.idle_tx.send_modify(|v| *v += 1);
    }

    fn is_empty(&self) -> bool {
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// 等待全部在途 promote 完成。
    /// 循环：先 subscribe（基线），再查空；为空时拿-放 `vault_lock`（覆盖不登记的同步生产者）
    /// 后再查一次仍空才返回；否则 `changed().await` 直到下一次登记变更。
    /// subscribe 先于检查：若变更落在检查与等待之间，`changed()` 立刻就绪，不会睡死。
    pub async fn wait_idle(&self, vault_lock: &tokio::sync::Mutex<()>) {
        loop {
            let mut rx = self.idle_tx.subscribe();
            if self.is_empty() {
                drop(vault_lock.lock().await);
                if self.is_empty() {
                    return;
                }
            }
            // 发送端由本结构体持有、随服务常驻，changed 只会在发送端 drop 时出错；
            // 真到那一步也只剩退出循环，不能空转
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

pub struct SessionService {
    envs: Arc<EnvironmentRepository>,
    instances: Arc<InstanceRepository>,
    profiles: Arc<ProfileService>,
    paths: AppPaths,
    activity: Arc<Activity>,
    /// 保险库写互斥（P1）：三条停止路径（stop/stop-all/退出回调/reconciler 关窗）
    /// 并发触发 promote 时串行化 read_current→write_new 全程，保证代际单调不互覆。
    /// 进程内锁足够：单实例应用，vault 文件无跨进程写者
    vault_lock: Arc<tokio::sync::Mutex<()>>,
    /// 在途 promote 登记（见 [`PromoteInflight`]）：start/create/delete/inject 前 `wait_idle`，
    /// 不再与异步 promote 竞争母本目录与保险库
    inflight: Arc<PromoteInflight>,
}

impl SessionService {
    pub fn new(
        envs: Arc<EnvironmentRepository>,
        instances: Arc<InstanceRepository>,
        profiles: Arc<ProfileService>,
        paths: AppPaths,
        activity: Arc<Activity>,
    ) -> Self {
        SessionService {
            envs,
            instances,
            profiles,
            paths,
            activity,
            vault_lock: Arc::new(tokio::sync::Mutex::new(())),
            inflight: Arc::new(PromoteInflight::new()),
        }
    }

    /// 预登记一次「即将 terminate，watcher 可能 promote」（方案 D：登记必须早于进程可能退出）。
    /// 调用方持有返回的 guard 直到本路径的 promote 结束 / 确定由 watcher 持有后再注销。
    pub fn begin_promote(&self, ins_id: &str) -> InflightGuard {
        self.inflight.begin(ins_id)
    }

    /// 等待全部在途 promote（异步 watcher 路径 + 不登记的同步路径）完成。
    /// 调用点：stop CAS 输给 watcher 后、launch_and_wait 开头、inject 读保险库前。
    pub async fn wait_idle(&self) {
        self.inflight.wait_idle(&self.vault_lock).await;
    }

    /// 停止路径挂钩 A：terminate 之前调用（此时 CDP 仍可达），导出实例私有 Cookie。
    /// 尽力而为：任何失败仅告警，绝不阻塞停止流程。
    pub async fn on_instance_stopping(&self, ins: &Instance) {
        let Some(port) = ins.cdp_port else { return };
        match self
            .export_instance_cookies(port, &ins.environment_id, &ins.id)
            .await
        {
            Ok(n) if n > 0 => {
                tracing::info!("[session] 实例 {} 导出 {} 条 Cookie", ins.id, n);
                self.activity.record(
                    "info",
                    "session_cookies_exported",
                    Some(ins.environment_id.as_str()),
                    Some(ins.id.as_str()),
                    &format!("{n} 条"),
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    "[session] 实例 {} Cookie 导出失败（忽略，继续停止）: {e}",
                    ins.id
                );
                // 旧导出文件（上一轮停止遗留）必须删除：promote/显式捕获按文件
                // 存在性判定，残留会让过期 Cookie 被当成本轮新代提升。
                // 已知边界（P3-20 残余窗口）：并发双导出时若本侧因**真实 IO 错误**
                // 失败而并发侧已 rename 成功，此处删的 final 路径是对方刚落好的
                // 导出 → 本轮 promote 无导出跳过（session cookie 不入保险库，
                // 文件快照仍在）。彻底封死需把 tmp 路径从 vault 层穿透回错误方，
                // API 复杂度不值窗口概率（同实例双路径并发 + 真实 IO 错误叠加）
                let stale = self.paths.instance_cookies(&ins.environment_id, &ins.id);
                match std::fs::remove_file(&stale) {
                    Ok(()) => tracing::info!("[session] 已删除过期导出: {}", stale.display()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!("[session] 删除过期导出失败: {} - {e}", stale.display())
                    }
                }
            }
        }
    }

    /// 停止路径挂钩 B：实例已置 stopped 后调用，按策略升级身份层。
    /// 自动路径失败仅告警（首登引导不应因一次失败打断停止流程的返回）。
    pub async fn on_instance_stopped(&self, env_id: &str, ins_id: &str) {
        if let Err(e) = self.promote_by_policy(env_id, ins_id).await {
            tracing::warn!("[session] 实例 {} 身份层升级失败（忽略）: {e}", ins_id);
            self.activity.record(
                "warn",
                "session_promote_failed",
                Some(env_id),
                Some(ins_id),
                &e.to_string(),
            );
        }
    }

    async fn promote_by_policy(&self, env_id: &str, ins_id: &str) -> Result<(), AppError> {
        let env_dir = self.paths.environment_dir(env_id);
        let env = self.envs.get(env_id)?;
        match env.session_capture {
            SessionCapture::Off => return Ok(()),
            SessionCapture::FirstLogin | SessionCapture::Always => {}
        }

        // 全程持锁：FirstLogin 判空与写入同窗口——若判空在锁外，
        // 并发双 promote（两实例同时首登退出）都判空通过、同一身份连升两代
        let _vault_guard = self.vault_lock.lock().await;
        if env.session_capture == SessionCapture::FirstLogin {
            // 身份层已有有效内容 → 不再自动更新（防登出测试/并行实例污染）。
            // 两层任一有内容即视为已有身份：仅查 Cookie 层时，
            // 「文件层有登录、vault 为空」的环境会被一个零操作实例的停止
            // 占用首登槽位（其导出的持久 Cookie 来自克隆的文件层），
            // 之后的真实首登不再自动捕获
            let vault_has = session_vault::read_current(&env_dir)
                .map(|v| !v.cookies.is_empty())
                .unwrap_or(false);
            let file_has = self.profiles.has_ready_snapshot(env_id)?;
            if vault_has || file_has {
                return Ok(());
            }
        }

        let Some(export) =
            session_vault::read_instance_export(&self.paths.instance_cookies(env_id, ins_id))
        else {
            return Ok(()); // 无导出（崩溃路径/导出失败）：跳过，不算错误
        };
        if export.cookies.is_empty() {
            return Ok(()); // 空 Cookie 不升级（避免把空身份写进保险库）
        }

        self.capture_inner_locked(env_id, ins_id, &export.cookies)
            .await?;
        self.activity.record(
            "info",
            "session_captured_from_instance",
            Some(env_id),
            Some(ins_id),
            if env.session_capture == SessionCapture::Always {
                "策略 always"
            } else {
                "首登引导"
            },
        );
        Ok(())
    }

    /// 显式从已停止实例捕获身份（四入口的捕获动作）。
    /// 实例须属于该环境且已停止（文件层快照要求进程退出）。
    pub async fn capture_from_instance(
        &self,
        env_id: &str,
        ins_id: &str,
    ) -> Result<serde_json::Value, AppError> {
        let ins = self.instances.get(ins_id)?;
        if ins.environment_id != env_id {
            return Err(AppError::not_found(
                "INSTANCE_NOT_FOUND",
                "该实例不属于此环境",
            ));
        }
        if ins.status.is_alive_status() {
            return Err(AppError::conflict(
                "INSTANCE_ALREADY_RUNNING",
                "实例运行中，请先停止再捕获（文件层快照要求进程退出）",
            ));
        }
        let export =
            session_vault::read_instance_export(&self.paths.instance_cookies(env_id, ins_id))
                .ok_or_else(|| {
                    AppError::conflict(
                        "SESSION_CAPTURE_FAILED",
                        "该实例没有已导出的 Cookie（可能异常退出）；先正常停止实例后再捕获",
                    )
                })?;
        if export.cookies.is_empty() {
            return Err(AppError::conflict(
                "SESSION_CAPTURE_FAILED",
                "该实例导出的 Cookie 为空，无法构成有效登录态",
            ));
        }
        let vault = self.capture_inner(env_id, ins_id, &export.cookies).await?;
        Ok(json!({
            "environmentId": env_id,
            "instanceId": ins_id,
            "generation": vault.generation,
            "cookieCount": vault.cookies.len(),
        }))
    }

    /// 两层固化的公共内核：文件层（ProfileService，gate 串行）→ Cookie 层（保险库）
    /// 捕获入口：拿 vault 锁（显式捕获/restore 等锁外调用方使用）。
    /// 已持锁的 promote_by_policy 直接走 [`Self::capture_inner_locked`]
    /// （tokio Mutex 不可重入，重复拿锁会死锁）
    async fn capture_inner(
        &self,
        env_id: &str,
        ins_id: &str,
        cookies: &[session_vault::CookieRecord],
    ) -> Result<SessionVault, AppError> {
        let _vault_guard = self.vault_lock.lock().await;
        self.capture_inner_locked(env_id, ins_id, cookies).await
    }

    /// 锁内实现：调用方保证已持有 vault_lock
    async fn capture_inner_locked(
        &self,
        env_id: &str,
        ins_id: &str,
        cookies: &[session_vault::CookieRecord],
    ) -> Result<SessionVault, AppError> {
        let ins = self.instances.get(ins_id)?;
        let source_dir = std::path::PathBuf::from(&ins.profile_dir);

        // 文件层：白名单固化进母本目录 + 状态机迁移
        self.profiles
            .capture_files_from(env_id, &source_dir)
            .await?;

        // Cookie 层：写保险库（旧版自动入档）。失败时文件层已成功——如实报错，
        // 身份层处于"文件已固化但 Cookie 未更新"的部分成功态，重试捕获即可收敛
        let env_dir = self.paths.environment_dir(env_id);
        session_vault::write_new(&env_dir, cookies.to_vec(), Some(ins_id.to_string()))
    }

    /// GET /environments/:id/session：身份层状态（当前代 + 历史 + 策略）
    pub fn status(&self, env_id: &str) -> Result<SessionStatusView, AppError> {
        let env = self.envs.get(env_id)?;
        let env_dir = self.paths.environment_dir(env_id);
        let current = session_vault::read_current(&env_dir);
        let history = session_vault::list_history(&env_dir)
            .into_iter()
            .map(|v| SessionGenerationView {
                generation: v.generation,
                exported_at: v.exported_at,
                source_instance_id: v.source_instance_id,
                cookie_count: v.cookies.len(),
            })
            .collect();
        Ok(SessionStatusView {
            environment_id: env_id.to_string(),
            policy: env.session_capture,
            generation: current.as_ref().map(|v| v.generation).unwrap_or(0),
            exported_at: current.as_ref().map(|v| v.exported_at),
            source_instance_id: current.as_ref().and_then(|v| v.source_instance_id.clone()),
            cookie_count: current.as_ref().map(|v| v.cookies.len()).unwrap_or(0),
            history,
        })
    }

    /// POST /environments/:id/session/restore：回滚 Cookie 保险库到指定历史代。
    /// 边界（文档披露）：仅回滚 Cookie 层；文件层快照（IndexedDB/localStorage）
    /// 保留当前版本——多数站点的登录态以 Cookie 为主，此覆盖足够恢复典型污染。
    pub async fn restore(
        &self,
        env_id: &str,
        generation: i64,
    ) -> Result<SessionStatusView, AppError> {
        self.envs.get(env_id)?;
        let env_dir = self.paths.environment_dir(env_id);
        let _vault_guard = self.vault_lock.lock().await;
        session_vault::restore(&env_dir, generation)?;
        self.activity.record(
            "warn",
            "session_restored",
            Some(env_id),
            None,
            &format!("回滚到第 {generation} 代 Cookie 保险库"),
        );
        Ok(self.status(env_id)?)
    }

    /// 清空身份层两层：Cookie 保险库（含历史）+ 文件快照母本（回到 not_configured）。
    /// 登录浏览器运行中 → 409，不代杀（由 ProfileService.reset 保证）。
    /// 顺序：先文件层（可重建）再保险库（不可逆）——反过来的话 profiles.reset 的 IO 失败
    /// 会留下「响应 500 但保险库已清」的部分成功态，且落在不可恢复的一侧；
    /// 文件层先清时失败只是「文件已清、保险库还在」，重试 reset 即收敛。
    pub async fn reset(&self, env_id: &str) -> Result<serde_json::Value, AppError> {
        // 前置可失败检查：vault clear 不可逆，404/409 必须发生在任何
        // 变更之前——否则「报错但保险库已清」的部分成功态会让用户误以为未重置，
        // 下个实例静默空登录态启动。预检与 reset 内部检查同源，双保险
        self.envs.get(env_id)?;
        if self.profiles.has_orphan_login_browser(env_id)? {
            return Err(AppError::conflict(
                "PROFILE_IN_USE",
                "遗留登录浏览器运行中（旧版本 launch 遗留），请先关闭该浏览器窗口",
            ));
        }
        let env_dir = self.paths.environment_dir(env_id);
        // 持锁：clear 与并发 promote 的 write_new 互斥，防清空后被迟到的
        // promote 回写旧身份。锁序 vault → gate 与 promote/reset 既有顺序一致
        let _vault_guard = self.vault_lock.lock().await;
        let view = self.profiles.reset(env_id).await?;
        session_vault::clear(&env_dir)?;
        self.activity.record(
            "warn",
            "session_reset",
            Some(env_id),
            None,
            "身份层已清空（文件快照 + Cookie 保险库）",
        );
        Ok(json!(view))
    }

    async fn export_instance_cookies(
        &self,
        port: u16,
        env_id: &str,
        ins_id: &str,
    ) -> Result<usize, AppError> {
        let conn = CdpConnection::connect(port).await?;
        let result: serde_json::Value = conn.send("Storage.getCookies", json!({}), None).await?;
        let cookies = session_vault::parse_cdp_cookies(&result);
        let path = self.paths.instance_cookies(env_id, ins_id);
        session_vault::write_instance_export(&path, ins_id, &cookies)?;
        Ok(cookies.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空 → 立刻返回（基线：无在途、锁空闲）
    #[tokio::test]
    async fn wait_idle_returns_immediately_when_nothing_inflight() {
        let tracker = Arc::new(PromoteInflight::new());
        let vault = Arc::new(tokio::sync::Mutex::new(()));
        tokio::time::timeout(std::time::Duration::from_secs(1), tracker.wait_idle(&vault))
            .await
            .expect("无在途应立即返回");
    }

    /// 核心：在途登记期间 wait_idle 阻塞；guard drop 后被唤醒并返回。
    /// 同时覆盖「watcher 赢 CAS → begin → 异步任务末 end」与「stop 输 CAS → 先注销再等」
    /// 两个生产者/消费者的协作语义。
    #[tokio::test]
    async fn wait_idle_blocks_until_inflight_end() {
        let tracker = Arc::new(PromoteInflight::new());
        let vault = Arc::new(tokio::sync::Mutex::new(()));

        // watcher 侧：登记 + 模拟异步 promote（持锁一段时间后结束）
        let watcher_guard = tracker.begin("ins_a");
        let vault2 = vault.clone();
        let promote = tokio::spawn(async move {
            let _g = watcher_guard;
            let _vl = vault2.lock().await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        // 等待方：此刻必须阻塞（在途计数 1）
        let tracker3 = tracker.clone();
        let vault3 = vault.clone();
        let waiter = tokio::spawn(async move {
            tracker3.wait_idle(&vault3).await;
            tokio::time::Instant::now()
        });

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "在途期间 wait_idle 不得返回");

        // promote 结束（guard drop → end → watch 通知）；等待方应随之返回
        tokio::time::timeout(std::time::Duration::from_secs(2), promote)
            .await
            .expect("模拟 promote 应自行结束")
            .unwrap();
        let finished_at = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("end 后 wait_idle 应被唤醒返回")
            .unwrap();
        assert!(tracker.is_empty());
        assert!(finished_at.elapsed() < std::time::Duration::from_secs(2));
    }

    /// 计数语义（非集合）：同一实例两次登记，一次注销后仍在途；再次注销才清空——
    /// 并发 stop + stop-all 时输者的注销不能让第三方等待者误以为已空闲
    #[tokio::test]
    async fn begin_is_counted_not_set_semantics() {
        let tracker = Arc::new(PromoteInflight::new());
        let vault = Arc::new(tokio::sync::Mutex::new(()));
        let g1 = tracker.begin("ins_a");
        let g2 = tracker.begin("ins_a");
        drop(g1); // stop 输 CAS，注销自己的预登记
        let tracker2 = tracker.clone();
        let vault2 = vault.clone();
        let waiter = tokio::spawn(async move { tracker2.wait_idle(&vault2).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "CAS 赢家的 promote 仍在途，等待方不得通过");
        drop(g2); // watcher 的 promote 结束
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("计数归零后返回")
            .unwrap();
        assert!(tracker.is_empty());
    }

    /// 同步生产者（不登记、只持 vault_lock）也必须被看见：持锁期间 wait_idle 阻塞
    #[tokio::test]
    async fn wait_idle_sees_sync_producer_holding_vault_lock() {
        let tracker = Arc::new(PromoteInflight::new());
        let vault = Arc::new(tokio::sync::Mutex::new(()));
        let held = vault.clone();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _g = held.lock().await;
            let _ = release_rx.await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let tracker2 = tracker.clone();
        let vault2 = vault.clone();
        let waiter = tokio::spawn(async move { tracker2.wait_idle(&vault2).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "同步生产者持 vault_lock 期间应等待");
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("锁释放后返回")
            .unwrap();
    }

    /// 丢唤醒防线（「end 发生在 waiter 已订阅之后」路径）：waiter 已在途非空时进入 `changed().await`，
    /// 随后 end 必须把它唤醒——换成会丢唤醒的 `Notify::notified()`（无 enable 模式）实现，
    /// end 落在「检查为空」与「开始等待」之间时 waiter 会永久睡死，本测试超时失败。
    /// 注意：真正的「检查与等待之间」竞态（waiter 在 is_empty()==false 之后、changed().await 之前
    /// 被调度出去，恰好此时 end）需要注入调度钩子才能确定性复现，单测不覆盖；它由 `watch` 的
    /// version 语义保证（`changed()` 以 subscribe 时刻为基线，subscribe 先于检查），靠代码结构而非测试。
    /// 与 wait_idle_blocks_until_inflight_end 的区别：那个靠 vault_lock 挡住等待方，这里不持锁，
    /// 纯验证「已订阅的 waiter 被 end 唤醒」
    #[tokio::test]
    async fn no_lost_wakeup_when_change_lands_before_wait() {
        let tracker = Arc::new(PromoteInflight::new());
        let vault = Arc::new(tokio::sync::Mutex::new(()));
        // 先制造在途，waiter 才会进入等待而非在 is_empty() 直接返回
        let g = tracker.begin("ins_x");
        let tracker2 = tracker.clone();
        let waiter = tokio::spawn(async move { tracker2.wait_idle(&vault).await });
        // 等 waiter 进入 changed().await（在途仍非空，它不可能提前返回）
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "在途未清，waiter 应仍在等待");
        drop(g); // end：唤醒已订阅的 waiter
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("end 后已订阅的 waiter 必须被唤醒（丢唤醒则此处超时）")
            .unwrap();
        assert!(tracker.is_empty());
    }
}
