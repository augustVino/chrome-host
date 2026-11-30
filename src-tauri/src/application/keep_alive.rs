//! keepAlive 监控：环境开启后，实例不在 running 即自动拉起（用户显式 stop 除外）。
//!
//! 韧性语义：
//! - 实例异常退出（kill -9 / 崩溃 / 关窗被 reconciler 终止 / 自动重启失败置 error）→ 自动重启；
//! - 60s 窗口内重启（含失败）≥3 次 → 停止监控 + 置 error（防无限重启风暴）；
//! - 用户显式 stop / stop-all / delete / 关闭环境开关 先取消监控再杀进程（防误重启）；
//! - 应用重启后只恢复「重启时仍在运行/启动中」实例的监控（scan_register），已停止的不会被拉起。
//!
//! 退出检测以事件驱动 watcher（instance_service::attach_exit_watcher）为主：它毫秒级把行置为
//! stopped 并完成收尾（停代理 / promote 判定）。本监控读到 stopped / error 且自己未被 cancel，
//! 即视为「需要拉起」——不碰 session 钩子、不重复发 instance-stopped。
//! 判死三防线：Running 态探活失败 ≠ 死亡，CDP 二次确认后才处置。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::domain::instance::InstanceStatus;
use crate::infrastructure::cdp;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;
use crate::infrastructure::process::ProcessManager;

use super::activity::Activity;
use super::instance_service::InstanceService;

const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// 自动重启失败后的退避（可被 cancel 中断）；持续失败由滑动窗口熔断兜底
const RESTART_BACKOFF: Duration = Duration::from_secs(10);
const RESTART_WINDOW_MS: i64 = 60_000;
const MAX_RESTARTS_PER_WINDOW: usize = 3;

struct EntryInner {
    cancel: AtomicBool,
    /// 重启时间戳（60s 滑动窗口计数，成功与失败都计入）
    restart_at: Mutex<Vec<i64>>,
}

pub struct KeepAliveWatcher {
    instances: Arc<InstanceRepository>,
    process: Arc<dyn ProcessManager>,
    activity: Arc<Activity>,
    /// 监控注册表：**entry 存在 ⇔ 对应 monitor 任务在跑**（monitor 退出时自清、cancel 时
    /// 移除），register 据此幂等——env update 每次都会对运行中实例 register
    entries: Mutex<HashMap<String, Arc<EntryInner>>>,
    /// 回引 InstanceService 执行重启（Weak 打破循环依赖；main.rs 构造完成后注入）
    service: OnceLock<std::sync::Weak<InstanceService>>,
}

impl KeepAliveWatcher {
    pub fn new(
        instances: Arc<InstanceRepository>,
        process: Arc<dyn ProcessManager>,
        activity: Arc<Activity>,
    ) -> Self {
        KeepAliveWatcher {
            instances,
            process,
            activity,
            entries: Mutex::new(HashMap::new()),
            service: OnceLock::new(),
        }
    }

    /// main.rs 在 InstanceService 构造完成后注入（Weak，避免 Arc 循环引用）
    pub fn set_service(&self, service: std::sync::Weak<InstanceService>) {
        let _ = self.service.set(service);
    }

    /// 注册监控（实例进入 running 后调用）。幂等：已有 monitor 在跑则不重复起
    /// （env update 会反复 register 运行中实例；monitor 内部重启后 start 路径再 register
    /// 命中已存在 entry → no-op，熔断计数得以保留）。
    pub fn register(self: &Arc<Self>, ins_id: &str) {
        let entry = {
            let mut entries = match self.entries.lock() {
                Ok(m) => m,
                Err(_) => return,
            };
            match entries.entry(ins_id.to_string()) {
                std::collections::hash_map::Entry::Occupied(_) => return,
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(Arc::new(EntryInner {
                        cancel: AtomicBool::new(false),
                        restart_at: Mutex::new(Vec::new()),
                    }))
                    .clone()
                }
            }
        };
        tauri::async_runtime::spawn(self.clone().monitor(entry, ins_id.to_string()));
    }

    /// 取消监控（用户 stop / 删除实例 / 环境关闭 keepAlive）
    pub fn cancel(&self, ins_id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.remove(ins_id) {
                entry.cancel.store(true, Ordering::SeqCst);
            }
        }
    }

    pub fn cancel_all(&self, ins_ids: &[String]) {
        for id in ins_ids {
            self.cancel(id);
        }
    }

    /// 启动扫描：keepAlive 环境 + running/starting 实例 → 恢复监控（应用重启后监控不丢）。
    /// 已停止/失败的实例不注册：用户重启前显式 stop 的实例不会被拉起
    pub fn scan_register(self: &Arc<Self>) {
        let Ok(conn) = self.instances.pool().get() else { return };
        let Ok(ids) = conn
            .prepare(
                "SELECT i.id FROM instances i JOIN environments e ON i.environment_id = e.id
                 WHERE e.keep_alive = 1 AND i.status IN ('running', 'starting')",
            )
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(0))
                    .map(|rows| rows.filter_map(|r| r.ok()).collect::<Vec<String>>())
            })
        else {
            return;
        };
        for id in ids {
            self.register(&id);
        }
    }

    /// 监控主循环（每个被监控实例一个任务）。
    async fn monitor(self: Arc<Self>, entry: Arc<EntryInner>, ins_id: String) {
        let cancelled = || entry.cancel.load(Ordering::SeqCst);
        loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            if cancelled() {
                return;
            }
            let ins = match self.instances.get(&ins_id) {
                Ok(ins) => ins,
                // 行已删除：监控结束
                Err(e) if e.code() == "INSTANCE_NOT_FOUND" => break,
                // 瞬时错误（连接池等）：下轮重试，不放弃监控
                Err(_) => continue,
            };
            match ins.status {
                // 等启动流程收尾
                InstanceStatus::Starting => continue,
                InstanceStatus::Created | InstanceStatus::Stopping => break,
                // crashed 为保留值（当前无写入点）：与 stopped/error 同样视为需要拉起
                InstanceStatus::Running | InstanceStatus::Stopped | InstanceStatus::Error | InstanceStatus::Crashed => {}
            }
            if ins.status == InstanceStatus::Running {
                // 判死三防线（watcher 可能还没来得及置 stopped）
                let Some(pid) = ins.pid else { continue };
                let dir = std::path::Path::new(&ins.profile_dir);
                if self.process.is_alive(pid, dir).unwrap_or(false) {
                    continue;
                }
                // 探活失败 ≠ 死亡：CDP 二次确认（端口有响应 = 活着，探活误报）
                if let Some(port) = ins.cdp_port {
                    if cdp::client::version(port).await.is_ok() {
                        continue;
                    }
                }
                if cancelled() {
                    return;
                }
                // 确认崩溃：标记 stopped（start 流程要求非 running）。正常情况 watcher 已抢先
                // 完成收尾（事件 / promote / 停代理）；能走到这里说明 watcher 未挂上（退化为轮询），
                // 补一条 stopped 事件留痕
                // CAS 置位（P2-9 同源纪律）：退出 watcher / stop 主路径可能已抢先置
                // stopped——false = 事件由抢先方发出，本轮不重复 instance-stopped，
                // 继续走拉起判断（stopped 即需拉起，不因置位输家跳过）
                let marked = self
                    .instances
                    .mark_stopped_if_alive(&ins_id, chrono::Utc::now().timestamp_millis())
                    .unwrap_or(false);
                if marked {
                    self.activity.record(
                        "info",
                        "instance-stopped",
                        Some(&ins.environment_id),
                        Some(&ins_id),
                        "进程退出（keepAlive 轮询检测）",
                    );
                }
            }
            if cancelled() {
                return;
            }
            // 需要拉起：Activity 留痕。error 态 = 上次自动重启失败，mark_error 已记
            // instance-error，不重复
            if ins.status != InstanceStatus::Error {
                let pid_text = ins.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into());
                self.activity.record(
                    "warn",
                    "instance-crashed",
                    Some(&ins.environment_id),
                    Some(&ins_id),
                    &format!("实例未在运行（pid {pid_text}），keepAlive 自动恢复"),
                );
            }

            // 恢复前复查（P2-9：先于熔断计数）：用户 / 其它路径可能已 start
            // （starting/running）→ 不重复拉起，也不给已被拉起的实例计入重启窗口
            // （此前计数在前：抢占窗口内熔断会命中并把 starting 硬覆盖成 error）
            match self.instances.get(&ins_id) {
                Ok(fresh) if matches!(fresh.status, InstanceStatus::Stopped | InstanceStatus::Error) => {}
                Ok(_) => continue,
                Err(e) if e.code() == "INSTANCE_NOT_FOUND" => break,
                Err(_) => continue,
            }

            // 60s 滑动窗口重启计数（成功与失败都计入）：≥3 次 → 停止监控 + 置 error
            let now_ms = chrono::Utc::now().timestamp_millis();
            let over_limit = {
                let mut at = entry.restart_at.lock().unwrap_or_else(|e| e.into_inner());
                at.retain(|t| now_ms - *t < RESTART_WINDOW_MS);
                let over_limit = at.len() + 1 >= MAX_RESTARTS_PER_WINDOW;
                at.push(now_ms);
                over_limit
            };
            if over_limit {
                // CAS 置位（P2-9）：复查之后仍可能被并发 start 抢先——starting/running
                // 不被硬覆盖成 error（UI 闪异常、误导删除预检）。false = 已被拉起，
                // 监控对象已存活，break 退出由 start 侧重新 register
                if self.instances.mark_error_if_not_alive(&ins_id).unwrap_or(false) {
                    self.activity.record(
                        "error",
                        "instance-error",
                        Some(&ins.environment_id),
                        Some(&ins_id),
                        "keepAlive：60s 内连续重启 3 次，停止自动重启",
                    );
                }
                break;
            }

            // 重启（start 流程：reconcile 回正状态 → hosts 现拉 → spawn → CDP）
            let Some(svc) = self.service.get().and_then(|w| w.upgrade()) else { break };
            match svc.start(&ins_id).await {
                Ok(_) => {
                    self.activity.record(
                        "info",
                        "instance-started",
                        Some(&ins.environment_id),
                        Some(&ins_id),
                        "keepAlive 自动重启成功",
                    );
                    tracing::info!("[keepAlive] 实例 {ins_id} 已自动重启");
                }
                Err(e) => {
                    // 409 INSTANCE_ALREADY_RUNNING：用户/删除路径在恢复前复查之后抢先
                    // start（CAS 输家），属正常竞争非故障——不记 instance-error（误导
                    // UI 且会误导删除预检），debug 留痕；继续监控与退避重试
                    if e.code() == "INSTANCE_ALREADY_RUNNING" {
                        tracing::debug!(
                            "[keepAlive] 实例 {ins_id} 重启被并发 start 抢先（CAS 输家），跳过本次"
                        );
                    } else {
                        tracing::warn!("[keepAlive] 实例 {ins_id} 自动重启失败: {e}");
                        self.activity.record(
                            "error",
                            "instance-error",
                            Some(&ins.environment_id),
                            Some(&ins_id),
                            &format!("keepAlive 自动重启失败: {e}"),
                        );
                    }
                    // 不放弃监控：退避后重试（本次尝试已计入熔断窗口），持续失败由熔断兜底
                    if backoff_sleep(&entry, RESTART_BACKOFF).await {
                        return;
                    }
                }
            }
        }
        // 监控结束：自清注册表（cancel 路径 entry 已被移除，此处 no-op）。之后 instance start
        // 可重新 register——熔断计数随之重置，视为用户显式重置
        self.release(&ins_id, &entry);
    }

    fn release(&self, ins_id: &str, entry: &Arc<EntryInner>) {
        if let Ok(mut entries) = self.entries.lock() {
            if entries.get(ins_id).is_some_and(|e| Arc::ptr_eq(e, entry)) {
                entries.remove(ins_id);
            }
        }
    }
}

/// 可中断退避：返回 true 表示监控已被 cancel
async fn backoff_sleep(entry: &EntryInner, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if entry.cancel.load(Ordering::SeqCst) {
            return true;
        }
    }
    false
}
