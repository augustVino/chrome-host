//! ProxyRegistry：实例 → 代理的生命周期管理（注册表 + accept loop）。
//!
//! 端口由调用方（InstanceService）经 port_allocator 分配后传入，本层只负责在
//! 该端口 bind：端口分配策略与 CDP 端口同源（DB 已登记 + 本机可绑定），
//! 代理不重复造轮子；重启复用同一端口也与 CDP 端口策略一致。
//!
//! shutdown 只停 accept：已建立的连接不主动断——Chrome 退出时自然断开，
//! stop 瞬间主动断会让尚未关掉的页面报网络错误。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;

use crate::domain::hosts::HostRules;
use crate::domain::proxy_log::{
    HostHitStat, ProxyKind, ProxyLogEntry, PROXY_LOG_CAPACITY,
};
use crate::domain::proxy_rules::{LocalMapRule, RemoteMapRule};
use crate::error::AppError;
use crate::infrastructure::lock::lock_or_poison;
use crate::infrastructure::process::port_allocator;

use super::log::{ProxyLogMeta, ProxyLogStore};
use super::server::{self, ProxyCtx};
use super::upstream::Upstream;

/// bind 重试窗口：stop 后立即 start，上一代 listener 释放有瞬态延迟
const BIND_RETRY: Duration = Duration::from_millis(100);
const BIND_ATTEMPTS: usize = 10;
/// shutdown 后等端口释放：accept loop 退出由 reactor 调度，通常 1 个 tick 内完成；
/// 上限 1s 是防御性兜底（超时不报错——listener 必然随 task 退出释放，只是稍晚）
const RELEASE_WAIT_STEP: Duration = Duration::from_millis(10);
const RELEASE_WAIT_ATTEMPTS: usize = 100;

/// 手写 dyn-compatible 的 async trait（项目无 async-trait 依赖且不新增）：
/// `async fn` 在 trait 里不是 dyn compatible（返回匿名 future 无法建 vtable），
/// 以 `Pin<Box<dyn Future>>` 返回类型换取 `Arc<dyn ProxyManager>` 装配。
/// 实现体用私有 `async fn` 承载逻辑，trait 方法只做 Box::pin。
pub trait ProxyManager: Send + Sync {
    /// 在 port 上启动代理并以 config 初始化策略（hosts + maps + 实例级上游）。
    /// bind 失败 → PROXY_PORT_UNAVAILABLE；实例级回环上游指向任一运行中代理端口
    /// （含本实例）→ 400 UPSTREAM_PROXY_INVALID。同实例重复 start（未 shutdown）不报错、
    /// 不双 listener：同端口 → 整表替换策略后 Ok（幂等但吃到新策略）；端口不同 → warn 并 Ok
    /// （保持首代）。启动对账窗口内 reattach 与 launch 叠加是无害的幂等调用。
    fn start<'a>(
        &'a self,
        ins_id: &'a str,
        port: u16,
        config: InstanceProxyConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>>;
    /// 只换 hosts 子表（hosts 热更新路径；不覆盖 maps / 实例级上游）；无代理运行 → false
    fn update_hosts(&self, ins_id: &str, hosts: &HostRules) -> bool;
    /// 只换 maps 子表（套组切换 / 套组内容保存；不覆盖 hosts / 实例级上游）；
    /// 无代理运行 → false
    fn update_maps(
        &self,
        ins_id: &str,
        local: &[LocalMapRule],
        remote: &[RemoteMapRule],
    ) -> bool;
    /// 只换实例级上游（None = 交回全局）；回环端口撞任一运行中代理端口 → 400
    /// UPSTREAM_PROXY_INVALID（策略不变）；无代理运行 → Ok(false)
    fn update_instance_upstream(
        &self,
        ins_id: &str,
        upstream: Option<Upstream>,
    ) -> Result<bool, AppError>;
    /// 幂等停代理（停 accept；已建立连接不动）
    fn shutdown<'a>(&'a self, ins_id: &'a str) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
    /// 登记的代理端口（测试断言用；生产路径以 Instance.proxy_port 为准）
    #[allow(dead_code)]
    fn port_of(&self, ins_id: &str) -> Option<u16>;
    /// 整体切换上游代理（Settings 全局一项）：对全部实例代理即时生效——每条连接
    /// 建连时现读，已建立的连接不受影响。None = 未命中直连。
    /// 回环上游的端口与任一运行中代理端口相同 → 400 UPSTREAM_PROXY_INVALID（否则未命中
    /// 流量连回实例代理形成递归到 fd 耗尽）
    fn set_upstream(&self, upstream: Option<Upstream>) -> Result<(), AppError>;
    /// 全部需要避开的回环上游端口：全局 + 各实例代理的实例级上游（去重、升序）。
    /// 实例代理端口分配用它而不是 `reserved_port`——实例级上游同样会把未命中流量连回
    /// 某个代理端口
    fn reserved_ports(&self) -> Vec<u16>;
    fn is_running(&self, ins_id: &str) -> bool;
    /// 实例代理观测视图（hosts 命中统计 + 日志尾部 + 证据边界）；日志先按 kind 过滤
    /// （None = 不过滤）再取尾部，hostsHits 与 meta 仍为全局账本、不受过滤影响；
    /// 无运行中代理 → 回读落盘尾部（running=false，不报错）
    fn instance_stats_filtered(
        &self,
        ins_id: &str,
        limit: usize,
        kinds: Option<&[ProxyKind]>,
    ) -> ProxyStatsView;
    /// 清空实例的代理日志（内存环 + 落盘文件）；返回是否成功
    fn clear_logs<'a>(
        &'a self,
        ins_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>>;
}

/// hosts 命中统计的对外条目：host 键平铺 + 统计字段（camelCase）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHitView {
    pub host: String,
    #[serde(flatten)]
    pub stat: HostHitStat,
}

/// 代理观测视图（应用层包上 instanceId 即为 REST 响应）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyStatsView {
    pub running: bool,
    pub proxy_port: Option<u16>,
    pub hosts_hits: Vec<HostHitView>,
    pub logs: Vec<ProxyLogEntry>,
    pub meta: ProxyLogMeta,
}

/// 单实例代理的完整策略（hosts + maps + 实例级上游），`ProxyHandle` 与请求上下文
/// 共享同一个 `Arc<RwLock<…>>`：registry 侧字段级热替换，server 侧建连时现读
#[derive(Debug, Clone, Default)]
pub struct InstancePolicy {
    pub hosts: HostRules,
    /// 已按最长前缀排序、已剔除 disabled
    pub local_maps: Vec<LocalMapRule>,
    pub remote_maps: Vec<RemoteMapRule>,
    /// 实例级上游；None = 跟随全局 Settings.upstreamProxy
    pub upstream: Option<Upstream>,
}

/// 实例代理的初始配置（maps 用已编译形态：已排序、已剔除 disabled）
#[derive(Debug, Clone, Default)]
pub struct InstanceProxyConfig {
    pub hosts: HostRules,
    pub local_maps: Vec<LocalMapRule>,
    pub remote_maps: Vec<RemoteMapRule>,
    pub upstream: Option<Upstream>,
}

impl From<HostRules> for InstanceProxyConfig {
    fn from(hosts: HostRules) -> Self {
        InstanceProxyConfig { hosts, ..Default::default() }
    }
}

pub(super) type Policy = Arc<RwLock<InstancePolicy>>;

/// 在途连接计数 + 日志关闭意图。
///
/// shutdown 只停 accept（已建立连接不主动断——Chrome 退出时自然断开，主动断会让
/// 尚未关掉的页面报网络错误），所以日志关闭不能跟着 shutdown 立即发生：store 一关，
/// 这些连接上的 `record` 就变成 no-op，在途请求的日志与 `persistedFailedLines` 静默丢。
/// 由连接 guard 的生命周期触发：shutdown 记下关闭意图，无在途连接立即 close，否则等
/// 最后一个连接退出时 close/flush——「连接在，日志在；连接全部退出后收尾」。
pub(super) struct LogCloseGate {
    active: AtomicUsize,
    close_pending: AtomicBool,
    /// close 只执行一次（shutdown 与最后一个 guard 可能同时触发）
    closing: AtomicBool,
    logs: Arc<ProxyLogStore>,
}

/// 一条在途连接；drop（连接任务结束）时减计数，计数归零且已有关闭意图时触发 close
pub(super) struct ConnGuard(Arc<LogCloseGate>);

impl LogCloseGate {
    pub(super) fn new(logs: Arc<ProxyLogStore>) -> Arc<Self> {
        Arc::new(LogCloseGate {
            active: AtomicUsize::new(0),
            close_pending: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            logs,
        })
    }

    /// accept 时调用：在途连接 +1，返回的 guard 随连接任务结束而 drop
    pub(super) fn enter(self: &Arc<Self>) -> ConnGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        ConnGuard(Arc::clone(self))
    }

    /// shutdown 调用（端口释放后）：无在途连接立即 close；否则只记意图，由最后一个
    /// 连接退出时 close。调用方不等待连接结束——「返回即端口可释放」不受影响
    pub(super) async fn close_when_idle(self: &Arc<Self>) {
        self.close_pending.store(true, Ordering::SeqCst);
        if self.active.load(Ordering::SeqCst) == 0 {
            self.close_now().await;
        }
    }

    async fn close_now(&self) {
        if self.closing.swap(true, Ordering::SeqCst) {
            return;
        }
        self.logs.close().await;
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let remaining = self.0.active.fetch_sub(1, Ordering::SeqCst) - 1;
        if remaining == 0
            && self.0.close_pending.load(Ordering::SeqCst)
            && !self.0.closing.load(Ordering::SeqCst)
        {
            // 连接任务内 drop：异步 close/flush 不能在 drop 里 await，交给 runtime 收尾；
            // 无 runtime（同步单测）时留给 ProxyLogStore::drop 的同步刷盘兜底
            let gate = Arc::clone(&self.0);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move { gate.close_now().await });
            }
        }
    }
}

struct ProxyHandle {
    port: u16,
    policy: Policy,
    /// hosts 命中统计（仅命中规则并成功建连的转发更新）
    hits: server::Hits,
    /// 请求日志（内存环 + 可选 JSONL 落盘）
    logs: Arc<ProxyLogStore>,
    /// 日志关闭时机（与已建立连接的生命周期对齐）
    gate: Arc<LogCloseGate>,
    /// 显式发 true 通知 accept loop 退出；随 handle drop 关闭 channel 是第二道兜底
    /// （changed() 在 channel 关闭时同样返回 Err）
    cancel: watch::Sender<bool>,
}

pub struct ProxyRegistry {
    inner: std::sync::Mutex<HashMap<String, Arc<ProxyHandle>>>,
    /// 全局上游（Settings.upstreamProxy 解析值）；所有实例代理共享，连接建连时现读
    upstream: Arc<RwLock<Option<Upstream>>>,
    /// 代理日志落盘目录（None = 仅内存环，不落盘）
    log_dir: Option<PathBuf>,
}

impl ProxyRegistry {
    /// 不落盘（仅内存环）：单测与无数据目录场景
    pub fn new() -> Self {
        ProxyRegistry {
            inner: std::sync::Mutex::new(HashMap::new()),
            upstream: Arc::new(RwLock::new(None)),
            log_dir: None,
        }
    }

    /// 落盘到指定目录（生产：`AppPaths::proxy_log_dir()`）
    pub fn with_log_dir(log_dir: PathBuf) -> Self {
        ProxyRegistry {
            inner: std::sync::Mutex::new(HashMap::new()),
            upstream: Arc::new(RwLock::new(None)),
            log_dir: Some(log_dir),
        }
    }

    fn log_file(&self, ins_id: &str) -> Option<PathBuf> {
        self.log_dir.as_ref().map(|d| d.join(format!("{ins_id}.jsonl")))
    }

    fn handle(&self, ins_id: &str) -> Option<Arc<ProxyHandle>> {
        lock_or_poison(&self.inner).get(ins_id).cloned()
    }
}

impl Default for ProxyRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyRegistry {
    /// start 的真实实现（trait 方法只做 Box::pin）
    async fn start_inner(&self, ins_id: &str, port: u16, config: InstanceProxyConfig) -> Result<(), AppError> {
        // 实例级回环上游指向任一运行中代理端口（含自己）→ 拒绝：未命中流量连回代理形成递归
        if let Some(u) = &config.upstream {
            // 本实例即将监听的端口也算：上游指向自己同样递归
            if u.is_loopback() && u.port == port {
                return Err(AppError::business(
                    400,
                    "UPSTREAM_PROXY_INVALID",
                    format!(
                        "实例 {ins_id} 的套组上游 {} 的端口与实例代理端口相同，未命中流量会连回实例代理形成回环",
                        u.to_url()
                    ),
                ));
            }
            self.check_loopback_collision(u)?;
        }
        if let Some(handle) = self.handle(ins_id) {
            if handle.port == port {
                // 同端口重复 start = 幂等调用（启动对账窗口内 reattach 与 launch 叠加），但策略
                // 要换成本次的：崩溃 → shutdown → start 衔接时，若 start 先于 shutdown 完成注册表
                // 移除，新 Chrome 进程会一直吃崩溃前的旧 hosts，与同时 emit 的 hosts-resolved 新条数矛盾
                *handle.policy.write().unwrap() = InstancePolicy {
                    hosts: config.hosts,
                    local_maps: config.local_maps,
                    remote_maps: config.remote_maps,
                    upstream: config.upstream,
                };
                tracing::info!("[proxy] 实例 {ins_id} 的代理已在运行（port={port}），重复 start 仅更新策略");
                return Ok(());
            }
            // 端口不同不是任何合法调用序会产生的状态（launch 用 ins.proxy_port；ensure_port_ready 重分配
            // 后会先 shutdown 旧代理），只可能是两个调用方对同一实例用了不同端口的编程错误——
            // warn 暴露它，不在这里悄悄换端口兜底
            tracing::warn!("[proxy] 实例 {ins_id} 的代理已在运行（port={}），忽略 port={port} 的重复 start", handle.port);
            return Ok(());
        }
        if self.reserved_ports().contains(&port) {
            return Err(AppError::conflict(
                "PROXY_PORT_UNAVAILABLE",
                format!("代理端口 {port} 与上游代理端口相同（会形成回环），无法为实例 {ins_id} 启动代理"),
            ));
        }
        // bind 带短重试：与 CDP 端口预检同理，上一代 listener 释放存在瞬态窗口
        let listener = bind_with_retry(port).await.ok_or_else(|| {
            AppError::business(
                500,
                "PROXY_PORT_UNAVAILABLE",
                format!("代理端口 {port} 无法绑定（实例 {ins_id}）"),
            )
        })?;
        let policy: Policy = Arc::new(RwLock::new(InstancePolicy {
            hosts: config.hosts,
            local_maps: config.local_maps,
            remote_maps: config.remote_maps,
            upstream: config.upstream,
        }));
        let hits: server::Hits = Arc::new(RwLock::new(HashMap::new()));
        let logs = ProxyLogStore::new(self.log_file(ins_id));
        let gate = LogCloseGate::new(Arc::clone(&logs));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let handle = Arc::new(ProxyHandle {
            port,
            policy: Arc::clone(&policy),
            hits: Arc::clone(&hits),
            logs: Arc::clone(&logs),
            gate: Arc::clone(&gate),
            cancel: cancel_tx,
        });
        lock_or_poison(&self.inner).insert(ins_id.to_string(), Arc::clone(&handle));

        // tokio::spawn 而非 tauri::async_runtime::spawn（与 diagnostics 不同）：
        // start 是 async fn，调用方必在 runtime 内；listener 由本 runtime 创建，
        // accept loop 必须跑在同一 runtime 上，否则 io 对象跨 runtime 驱动失效
        // （diagnostics 从 main 的同步 setup 调用，才需要 tauri 全局 runtime）
        let upstream = Arc::clone(&self.upstream);
        let ctx = ProxyCtx {
            policy,
            upstream,
            hits,
            logs: Arc::clone(&logs),
            gate,
        };
        tokio::spawn(logs.run_flusher(cancel_rx.clone()));
        tokio::spawn(accept_loop(listener, Arc::new(ctx), cancel_rx));
        tracing::info!("[proxy] 实例 {ins_id} 代理已启动: 127.0.0.1:{port}");
        Ok(())
    }

    /// shutdown 的真实实现：从注册表移除 → 关闭 accept 信号 → 等端口真正释放。
    /// 等待是契约的一部分：调用方（stop→start 紧凑衔接、ensure_port_ready 预检）
    /// 依赖「返回即端口可绑定」，不能靠 reactor 的下一次调度运气
    async fn shutdown_inner(&self, ins_id: &str) {
        let Some(handle) = lock_or_poison(&self.inner).remove(ins_id) else {
            return;
        };
        // 取出即从注册表移除：后续 connect 落到已释放端口会被拒绝（而非挂起）。
        // 显式发信号 → accept loop 的 changed() 唤醒 → break → drop listener
        let port = handle.port;
        let _ = handle.cancel.send(true);
        let gate = Arc::clone(&handle.gate);
        drop(handle);
        for _ in 0..RELEASE_WAIT_ATTEMPTS {
            if port_allocator::is_free(port).await {
                break;
            }
            tokio::time::sleep(RELEASE_WAIT_STEP).await;
        }
        // 端口已释放（accept in-flight 已全部计数）：日志关闭与已建立连接对齐，
        // 无在途连接立即刷盘关闭，否则记意图、由最后一个连接退出时 close（不等待连接，
        // 已建立连接不主动断，让 Chrome 自然断开）
        gate.close_when_idle().await;
        tracing::info!("[proxy] 实例 {ins_id} 代理已停止");
    }
}

impl ProxyManager for ProxyRegistry {
    fn start<'a>(
        &'a self,
        ins_id: &'a str,
        port: u16,
        config: InstanceProxyConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>> {
        Box::pin(self.start_inner(ins_id, port, config))
    }

    // 写锁只被「读首块后查表」的连接短暂持有（微秒级、不跨 await），字段级替换是
    // O(1) 指针/Vec 交换；同步签名天然适配 std 锁。三个 update_* 各自只动自己的字段，
    // hosts 热更新与套组切换互不覆盖

    fn update_hosts(&self, ins_id: &str, hosts: &HostRules) -> bool {
        let Some(handle) = self.handle(ins_id) else {
            return false;
        };
        handle.policy.write().unwrap().hosts = hosts.clone();
        true
    }

    fn update_maps(
        &self,
        ins_id: &str,
        local: &[LocalMapRule],
        remote: &[RemoteMapRule],
    ) -> bool {
        let Some(handle) = self.handle(ins_id) else {
            return false;
        };
        let mut policy = handle.policy.write().unwrap();
        policy.local_maps = local.to_vec();
        policy.remote_maps = remote.to_vec();
        true
    }

    fn update_instance_upstream(
        &self,
        ins_id: &str,
        upstream: Option<Upstream>,
    ) -> Result<bool, AppError> {
        let Some(handle) = self.handle(ins_id) else {
            return Ok(false);
        };
        if let Some(u) = &upstream {
            self.check_loopback_collision(u)?;
        }
        handle.policy.write().unwrap().upstream = upstream;
        Ok(true)
    }

    fn shutdown<'a>(&'a self, ins_id: &'a str) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(self.shutdown_inner(ins_id))
    }

    fn port_of(&self, ins_id: &str) -> Option<u16> {
        self.handle(ins_id).map(|h| h.port)
    }

    fn set_upstream(&self, upstream: Option<Upstream>) -> Result<(), AppError> {
        if let Some(u) = &upstream {
            self.check_loopback_collision(u)?;
        }
        *self.upstream.write().unwrap() = upstream;
        Ok(())
    }

    fn reserved_ports(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self
            .upstream
            .read()
            .unwrap()
            .as_ref()
            .filter(|u| u.is_loopback())
            .map(|u| u.port)
            .into_iter()
            .collect();
        for handle in lock_or_poison(&self.inner).values() {
            if let Some(u) = handle
                .policy
                .read()
                .unwrap()
                .upstream
                .as_ref()
                .filter(|u| u.is_loopback())
            {
                ports.push(u.port);
            }
        }
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    fn is_running(&self, ins_id: &str) -> bool {
        self.handle(ins_id).is_some()
    }

    fn instance_stats_filtered(
        &self,
        ins_id: &str,
        limit: usize,
        kinds: Option<&[ProxyKind]>,
    ) -> ProxyStatsView {
        let Some(handle) = self.handle(ins_id) else {
            // 代理未运行（或无 handle）：回读落盘 JSONL 尾部（持久化的意义所在），
            // 顺序与对外响应形状与运行态一致；文件不存在 → 空且 persistedLines=0。
            let (logs, persisted_lines) = match self.log_file(ins_id) {
                Some(path) => super::log::read_log_tail(&path, limit, kinds),
                None => (Vec::new(), 0),
            };
            return ProxyStatsView {
                running: false,
                proxy_port: None,
                hosts_hits: Vec::new(),
                logs,
                meta: ProxyLogMeta {
                    dropped: 0,
                    capacity: PROXY_LOG_CAPACITY,
                    persisted: self.log_dir.is_some(),
                    persisted_lines,
                    truncated_lines: 0,
                    // 回读历史文件：拿不到上一代进程内的失败计数
                    persisted_failed_lines: 0,
                },
            };
        };
        let mut hosts_hits: Vec<HostHitView> = handle
            .hits
            .read()
            .map(|m| {
                m.iter()
                    .map(|(host, stat)| HostHitView {
                        host: host.clone(),
                        stat: stat.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        // 稳定排序：按 host 字典序，避免 HashMap 迭代序导致响应抖动
        hosts_hits.sort_by(|a, b| a.host.cmp(&b.host));
        ProxyStatsView {
            running: true,
            proxy_port: Some(handle.port),
            hosts_hits,
            logs: handle.logs.snapshot(limit, kinds),
            meta: handle.logs.meta(),
        }
    }

    fn clear_logs<'a>(
        &'a self,
        ins_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>> {
        Box::pin(self.clear_logs_inner(ins_id))
    }
}

impl ProxyRegistry {
    /// 回环上游的端口撞任一运行中代理端口 → 400（指向别的实例代理同样递归，
    /// 不区分是不是自己）
    fn check_loopback_collision(&self, u: &Upstream) -> Result<(), AppError> {
        if !u.is_loopback() {
            return Ok(());
        }
        let colliding: Vec<String> = lock_or_poison(&self.inner)
            .iter()
            .filter(|(_, h)| h.port == u.port)
            .map(|(id, _)| id.clone())
            .collect();
        if !colliding.is_empty() {
            return Err(AppError::business(
                400,
                "UPSTREAM_PROXY_INVALID",
                format!(
                    "上游代理 {} 的端口与运行中实例代理相同（{}），未命中流量会连回实例代理形成回环",
                    u.to_url(),
                    colliding.join(", ")
                ),
            ));
        }
        Ok(())
    }

    async fn clear_logs_inner(&self, ins_id: &str) -> Result<(), AppError> {
        if let Some(handle) = self.handle(ins_id) {
            return handle
                .logs
                .clear()
                .await
                .map_err(|e| AppError::internal(format!("清空代理日志失败: {e}")));
        }
        if let Some(path) = self.log_file(ins_id) {
            super::log::truncate_log_file(path)
                .await
                .map_err(|e| AppError::internal(format!("清空代理日志失败: {e}")))?;
        }
        Ok(())
    }
}

async fn bind_with_retry(port: u16) -> Option<tokio::net::TcpListener> {
    for attempt in 1..=BIND_ATTEMPTS {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => return Some(l),
            Err(e) if attempt < BIND_ATTEMPTS => {
                tracing::debug!("[proxy] 端口 {port} 暂不可绑定，重试: {e}");
                tokio::time::sleep(BIND_RETRY).await;
            }
            Err(e) => {
                tracing::warn!("[proxy] 端口 {port} 绑定失败（重试 {BIND_ATTEMPTS} 次）: {e}");
                return None;
            }
        }
    }
    None
}

/// accept loop：每条连接独立 task；cancel 触发即退出（listener 随之释放）。
/// accept 失败（典型：fd 耗尽 EMFILE）退避后再试，避免忙循环把 CPU 打满
async fn accept_loop(
    listener: tokio::net::TcpListener,
    ctx: Arc<ProxyCtx>,
    mut cancel: watch::Receiver<bool>,
) {
    let self_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::warn!("[proxy] accept 失败（{}ms 后重试）: {e}", ACCEPT_BACKOFF.as_millis());
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                        continue;
                    }
                };
                let ctx = Arc::clone(&ctx);
                // 在途连接计数：guard 随连接任务结束 drop（计数归零 + 有关闭意图 → close）
                let guard = ctx.gate.enter();
                tokio::spawn(async move {
                    let _guard = guard;
                    server::handle(stream, ctx, self_port).await;
                });
            }
            _ = cancel.changed() => break,
        }
    }
}

/// accept 失败后的退避（fd 耗尽时给在途连接释放的时间）
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::super::parse_upstream;

    fn rules(host: &str, ip: &str) -> HostRules {
        HostRules::from_map(std::collections::BTreeMap::from([(
            host.to_string(),
            ip.to_string(),
        )]))
    }

    /// 本地假上游：接受一条连接，回显收到的首块，并把上行数据原样回给客户端
    async fn upstream_echo() -> (u16, tokio::task::JoinHandle<String>) {
        upstream_echo_on("127.0.0.1").await
    }

    /// 绑定指定回环 IP 的假上游（热更新测试用两个 IP 区分新旧规则落点）。
    /// macOS 默认只有 127.0.0.1（127.0.0.2 需手工 ifconfig alias），第二个回环用
    /// IPv6 `::1`——macOS/Linux 的 lo 都自带，CI 与开发机行为一致
    async fn upstream_echo_on(
        ip: &'static str,
    ) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let got = String::from_utf8_lossy(&buf[..n]).to_string();
            sock.write_all(b"pong\n").await.unwrap();
            got
        });
        (port, task)
    }

    /// 经代理发一次 CONNECT：收到 200 后往隧道写 payload，并等上游回包。
    /// 返回是否走通（200 + 有回包）；客户端在函数末 drop，上游 accept 侧另行断言
    async fn connect_through(port: u16, host: &str, up_port: u16, payload: &[u8]) -> bool {
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(format!("CONNECT {host}:{up_port} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut b = vec![0u8; 64];
        let n = c.read(&mut b).await.unwrap();
        if !std::str::from_utf8(&b[..n]).unwrap().starts_with("HTTP/1.1 200") {
            return false;
        }
        c.write_all(payload).await.unwrap();
        let mut got = vec![0u8; 64];
        matches!(tokio::time::timeout(Duration::from_secs(2), c.read(&mut got)).await, Ok(Ok(_)))
    }

    /// 读满请求的假上游：累积读到「头结束 + Content-Length 字节 body」后回一行
    /// 确认，返回收到的全部字节。对头/body 分段到达鲁棒——body_prefix 回归测试
    /// 必须用它而非 upstream_echo（后者只读一次，分段到达时自己就会漏）
    async fn upstream_collect_body() -> (u16, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "上游在收满请求前被关闭");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(head_len) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4) {
                    let head = String::from_utf8_lossy(&buf[..head_len]).to_ascii_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map(|v| v.trim().parse().unwrap())
                        .unwrap_or(0);
                    if buf.len() >= head_len + len {
                        break;
                    }
                }
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nok\n").await.unwrap();
            String::from_utf8_lossy(&buf).to_string()
        });
        (port, task)
    }

    /// 普通 HTTP 用假上游：读首块后回一个合法 HTTP 响应（`pong\n`）。
    /// 普通 HTTP 路径会解析并改写响应头（强制 Connection: close），上游必须说 HTTP
    async fn upstream_http_echo() -> (u16, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let got = String::from_utf8_lossy(&buf[..n]).to_string();
            sock.write_all(b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 5\r\n\r\npong\n")
                .await
                .unwrap();
            got
        });
        (port, task)
    }

    /// 多连接 HTTP 回显上游：每个连接读首块（记录）→ 回一个 `Connection: close` 的
    /// HTTP 响应 → 关闭（遵守 close 语义的真实服务端行为）。上游路径测试要连多次
    /// （CONNECT + GET / 切换前后），单连接的 upstream_echo 不够用
    async fn upstream_echo_multi() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let seen = seen2.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    seen.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\npong\n")
                        .await;
                    // drop 即关闭：Connection: close 的服务端发完就关，EOF 沿链路回到客户端
                });
            }
        });
        (port, seen)
    }

    /// 读到对端关闭为止（代理改写后的响应头与 body 可能分两段到达）
    async fn read_until_closed(s: &mut tokio::net::TcpStream) -> String {
        let mut got = Vec::new();
        let mut chunk = vec![0u8; 1024];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut chunk))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&got).to_string()
    }

    /// 可绑定端口（与 port_allocator 同款探测，用完即关）
    async fn free_port() -> u16 {
        // 内核分配的临时端口：测试并行时 port_allocator 的「第一个空闲」语义会让两个
        // 测试拿到同一候选（bind 时撞 PROXY_PORT_UNAVAILABLE），临时端口天然唯一
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    }

    /// 端到端：CONNECT 命中规则 → 200 + 双向透传。
    /// 规则把 api.test 指到本地假上游（from_map 允许回环），验证的是
    /// 「查表后的映射 IP 被真正用于建连」而非仅查表返回值。
    #[tokio::test]
    async fn connect_tunnel_maps_host_and_relays_bidirectionally() {
        let (up_port, up) = upstream_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy
            .start("ins_a", port, rules("api.test", "127.0.0.1").into())
            .await
            .unwrap();
        assert!(proxy.is_running("ins_a"));
        assert_eq!(proxy.port_of("ins_a"), Some(port));

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(format!("CONNECT api.test:{up_port} HTTP/1.1\r\nHost: api.test:{up_port}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut buf = vec![0u8; 1024];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(
            &buf[..n],
            b"HTTP/1.1 200 Connection Established\r\n\r\n",
            "CONNECT 先回 200"
        );
        // 隧道内上行数据透传到映射 IP 的上游
        client.write_all(b"ping\n").await.unwrap();
        let mut got = vec![0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut got)).await.unwrap().unwrap();
        assert_eq!(&got[..n], b"pong\n", "上游回包透传回客户端");
        let seen = up.await.unwrap();
        assert!(!seen.contains("CONNECT api.test"), "上游不应收到 CONNECT 请求行");
        assert!(seen.contains("ping"), "上游收到隧道内的裸数据: {seen:?}");
        drop(client);
        proxy.shutdown("ins_a").await;
    }

    /// 未命中 host：直连真实回环地址（走系统 DNS/字面 IP），不经规则改写
    #[tokio::test]
    async fn connect_tunnel_unmatched_host_connects_directly() {
        let (up_port, up) = upstream_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_b", port, HostRules::default().into()).await.unwrap();

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(format!("CONNECT 127.0.0.1:{up_port} HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut buf = vec![0u8; 1024];
        let n = client.read(&mut buf).await.unwrap();
        assert!(std::str::from_utf8(&buf[..n]).unwrap().starts_with("HTTP/1.1 200"));
        client.write_all(b"hello\n").await.unwrap();
        let seen = up.await.unwrap();
        assert!(seen.contains("hello"), "未命中直连: {seen:?}");
        proxy.shutdown("ins_b").await;
    }

    /// absolute-form GET：上游收到的请求行已改 origin-form、逐跳头被剔除；客户端收到的
    /// 响应头已强制 Connection: close（上游回的是 keep-alive）
    #[tokio::test]
    async fn plain_http_rewrites_request_and_drops_proxy_connection() {
        let (up_port, up) = upstream_http_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_c", port, rules("web.test", "127.0.0.1").into()).await.unwrap();

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(
                format!(
                    "GET http://web.test:{up_port}/index.html?q=1 HTTP/1.1\r\nHost: web.test:{up_port}\r\nProxy-Connection: keep-alive\r\nX-Keep: yes\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let resp = read_until_closed(&mut client).await;
        assert!(resp.ends_with("\r\n\r\npong\n"), "上游响应透传回客户端: {resp:?}");
        assert!(resp.contains("\r\nConnection: close\r\n"), "响应头强制 close: {resp:?}");
        drop(client);
        let seen = up.await.unwrap();
        assert!(seen.starts_with("GET /index.html?q=1 HTTP/1.1\r\n"), "请求行改 origin-form: {seen:?}");
        assert!(seen.contains("\r\nConnection: close\r\n"), "请求侧也以 close 声明: {seen:?}");
        assert!(seen.contains("Host: web.test"), "Host 头保留: {seen:?}");
        assert!(!seen.contains("Proxy-Connection"), "逐跳头剔除: {seen:?}");
        assert!(seen.contains("X-Keep: yes"), "其余头原样: {seen:?}");
        proxy.shutdown("ins_c").await;
    }

    /// 回归锁定：头与 body 在同一 TCP 段到达时，body 不得随 truncate 丢失。
    /// read_head 曾把 `\r\n\r\n` 之后的字节丢掉，导致带 body 的 http 请求
    /// （表单提交、XHR POST）上游永远等不到 body → 挂起。头几百字节 + body 紧随
    /// 其后在同一段是常态，不是边界情况。
    #[tokio::test]
    async fn plain_http_forwards_body_prefix_arriving_with_head() {
        let (up_port, up) = upstream_collect_body().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_h", port, rules("web.test", "127.0.0.1").into()).await.unwrap();

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // 头 + body 一次 write 发出：模拟 Chrome 把整个请求写进一个段
        client
            .write_all(
                format!(
                    "POST http://web.test:{up_port}/api HTTP/1.1\r\nHost: web.test:{up_port}\r\nContent-Length: 5\r\nContent-Type: text/plain\r\n\r\nhello"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let resp = read_until_closed(&mut client).await;
        assert!(resp.ends_with("\r\n\r\nok\n"), "上游收满请求后才回包——代理没丢 body: {resp:?}");

        let seen = up.await.unwrap();
        assert!(seen.starts_with("POST /api HTTP/1.1\r\n"), "请求行改 origin-form: {seen:?}");
        assert!(seen.ends_with("\r\n\r\nhello"), "body 原样紧跟头部到达上游: {seen:?}");
        proxy.shutdown("ins_h").await;
    }

    /// 回归（真机）：上游无视请求侧 `Connection: close`、响应头回 keep-alive 时，
    /// 代给客户端的响应头必须仍是 `Connection: close`——Chrome 只认响应头决定是否
    /// 复用代理连接；若原样透传 keep-alive，Chrome 复用后第二个请求（absolute-form）
    /// 会撞到已按 close 关闭的上游。假上游显式回 keep-alive 并保持连接 2s
    #[tokio::test]
    async fn plain_http_response_head_forces_connection_close_even_if_upstream_keeps_alive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok").await.unwrap();
            // 上游保持连接不关（模拟 keep-alive 服务端），等客户端先关
            let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf)).await;
        });
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_k", port, rules("web.test", "127.0.0.1").into()).await.unwrap();

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(format!("GET http://web.test:{up_port}/x HTTP/1.1\r\nHost: web.test:{up_port}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut got = vec![0u8; 1024];
        let mut total = 0;
        loop {
            let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut got[total..])).await.unwrap().unwrap();
            total += n;
            if n == 0 || got[..total].ends_with(b"ok") {
                break;
            }
        }
        let resp = String::from_utf8_lossy(&got[..total]).to_string();
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp:?}");
        assert!(resp.contains("\r\nConnection: close\r\n"), "响应头强制 close: {resp:?}");
        assert!(!resp.contains("keep-alive"), "上游 keep-alive 不得透出: {resp:?}");
        assert!(resp.ends_with("\r\n\r\nok"), "body 原样: {resp:?}");
        proxy.shutdown("ins_k").await;
    }

    // ---------- 上游代理（热切换：对新连接即时生效） ----------

    /// 假 HTTP 上游：CONNECT → 连目标回 200 后裸转发；absolute-form 请求 → 连目标后
    /// 首块原样转给目标再裸转发（上游按目标主机路由）。记录收到的请求行
    async fn fake_http_proxy() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let log2 = log.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = listener.accept().await else { break };
                let log = log2.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let Ok(n) = c.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = head.lines().next().unwrap_or("").to_string();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let target = parts.next().unwrap_or("").to_string();
                    log.lock().unwrap().push(first);
                    let (host, port) = if method == "CONNECT" {
                        let (h, p) = target.rsplit_once(':').unwrap();
                        (h.to_string(), p.parse::<u16>().unwrap())
                    } else {
                        let u = url::Url::parse(&target).unwrap();
                        (u.host_str().unwrap().to_string(), u.port_or_known_default().unwrap())
                    };
                    let Ok(mut up) = tokio::net::TcpStream::connect((host.as_str(), port)).await
                    else {
                        let _ = c
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return;
                    };
                    if method == "CONNECT" {
                        let _ = c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                    } else {
                        let _ = up.write_all(&buf[..n]).await;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
                });
            }
        });
        (port, log)
    }

    /// 假 SOCKS5 上游（无认证，域名型地址）：记录收到的 host:port
    async fn fake_socks5_proxy() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let log2 = log.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = listener.accept().await else { break };
                let log = log2.clone();
                tokio::spawn(async move {
                    let mut greet = [0u8; 2];
                    if c.read_exact(&mut greet).await.is_err() {
                        return;
                    }
                    // 问候 = VER + NMETHODS + METHODS[NMETHODS]：方法列表字节必须读掉，否则后续错位
                    let mut methods = vec![0u8; greet[1] as usize];
                    if c.read_exact(&mut methods).await.is_err() {
                        return;
                    }
                    let _ = c.write_all(&[0x05, 0x00]).await;
                    let mut head = [0u8; 4];
                    if c.read_exact(&mut head).await.is_err() {
                        return;
                    }
                    // ATYP：0x03 域名（上游解析）/ 0x01 IPv4 / 0x04 IPv6（字面量直送字节）
                    let host = match head[3] {
                        0x03 => {
                            let mut len = [0u8; 1];
                            let _ = c.read_exact(&mut len).await;
                            let mut h = vec![0u8; len[0] as usize];
                            let _ = c.read_exact(&mut h).await;
                            String::from_utf8_lossy(&h).to_string()
                        }
                        0x01 => {
                            let mut b = [0u8; 4];
                            let _ = c.read_exact(&mut b).await;
                            std::net::Ipv4Addr::from(b).to_string()
                        }
                        0x04 => {
                            let mut b = [0u8; 16];
                            let _ = c.read_exact(&mut b).await;
                            std::net::Ipv6Addr::from(b).to_string()
                        }
                        other => format!("unknown-atyp-{other}"),
                    };
                    let mut pb = [0u8; 2];
                    let _ = c.read_exact(&mut pb).await;
                    let port = u16::from_be_bytes(pb);
                    log.lock().unwrap().push(format!("{host}:{port}"));
                    let Ok(mut up) = tokio::net::TcpStream::connect((host.as_str(), port)).await
                    else {
                        let _ = c.write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
                        return;
                    };
                    let _ = c.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
                });
            }
        });
        (port, log)
    }

    /// 命中规则 → 直连映射 IP，永不经上游。上游假代理收到的连接数必须为 0
    #[tokio::test]
    async fn mapped_hosts_bypass_upstream() {
        let (up_port, _up) = upstream_echo().await;
        let (px_port, px_log) = fake_http_proxy().await;
        let proxy = ProxyRegistry::new();
        proxy.set_upstream(parse_upstream(&format!("http://127.0.0.1:{px_port}")).unwrap()).unwrap();
        let port = free_port().await;
        proxy
            .start("ins_m", port, rules("api.test", "127.0.0.1").into())
            .await
            .unwrap();
        assert!(connect_through(port, "api.test", up_port, b"direct\n").await, "命中规则直连映射 IP");
        assert!(
            tokio::time::timeout(Duration::from_secs(2), _up).await.unwrap().unwrap().contains("direct")
        );
        // 负向断言需给假上游时间：它的 log.push 在 accept/read 之后异步发生，立即断言恒真
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            px_log.lock().unwrap().is_empty(),
            "命中规则不得经过上游: {:?}",
            px_log.lock().unwrap()
        );
        proxy.shutdown("ins_m").await;
    }

    /// 未命中 + http 上游：CONNECT 经上游隧道；普通 HTTP 请求行保持 absolute-form
    /// 一路到源站（http 上游按目标主机路由，改写成 origin-form 反而不合法）
    #[tokio::test]
    async fn unmatched_via_http_upstream_connect_and_absolute_form() {
        // 目标主机用回环字面量：假上游要真的连得上它（真实上游负责解析任意域名）
        let (up_port, up_seen) = upstream_echo_multi().await;
        let (px_port, px_log) = fake_http_proxy().await;
        let proxy = ProxyRegistry::new();
        proxy.set_upstream(parse_upstream(&format!("http://127.0.0.1:{px_port}")).unwrap()).unwrap();
        let port = free_port().await;
        proxy.start("ins_u", port, HostRules::default().into()).await.unwrap();

        // CONNECT：经上游 CONNECT 隧道 → 200 → 裸数据到目标
        assert!(connect_through(port, "127.0.0.1", up_port, b"via-http\n").await, "经 http 上游的 CONNECT 走通");
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(
                format!(
                    "GET http://127.0.0.1:{up_port}/index.html HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let resp = read_until_closed(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "普通 HTTP 经上游拿到响应: {resp:?}");
        drop(client);
        let seen = up_seen.lock().unwrap().clone();
        assert!(
            seen[1].starts_with(&format!("GET http://127.0.0.1:{up_port}/index.html HTTP/1.1\r\n")),
            "absolute-form 原样到源站: {seen:?}"
        );
        assert!(seen[1].contains("Connection: close"), "逐跳头处理仍然生效: {seen:?}");
        let px = px_log.lock().unwrap().clone();
        assert_eq!(px[0], format!("CONNECT 127.0.0.1:{up_port} HTTP/1.1"), "上游收到的是 CONNECT: {px:?}");
        assert!(px[1].starts_with(&format!("GET http://127.0.0.1:{up_port}/index.html")), "{px:?}");
        proxy.shutdown("ins_u").await;
    }

    /// 未命中 + socks5 上游：握手（无认证）→ 裸隧道；域名走 ATYP 0x03 由上游解析，
    /// IP 字面量走 0x01/0x04 直送字节；上游记录到目标 host:port
    #[tokio::test]
    async fn unmatched_via_socks5_upstream() {
        let (up_port, _seen) = upstream_echo_multi().await;
        let (px_port, px_log) = fake_socks5_proxy().await;
        let proxy = ProxyRegistry::new();
        proxy
            .set_upstream(parse_upstream(&format!("socks5://127.0.0.1:{px_port}")).unwrap())
            .unwrap();
        let port = free_port().await;
        proxy.start("ins_s", port, HostRules::default().into()).await.unwrap();
        assert!(connect_through(port, "localhost", up_port, b"via-socks\n").await, "经 socks5 上游走通（域名型）");
        assert!(
            connect_through(port, "127.0.0.1", up_port, b"via-socks\n").await,
            "经 socks5 上游走通（IPv4 字面量型）"
        );
        assert_eq!(
            px_log.lock().unwrap().as_slice(),
            &[format!("localhost:{up_port}"), format!("127.0.0.1:{up_port}")],
            "域名交上游解析；IPv4 字面量按 ATYP 0x01 直送"
        );
        proxy.shutdown("ins_s").await;
    }

    /// 读到 `\r\n\r\n` 为止（客户端侧读响应头；EOF 前未出现 → None）
    async fn read_response_head(c: &mut tokio::net::TcpStream) -> Option<String> {
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        while buf.len() < 16 * 1024 {
            let n = c.read(&mut b).await.ok()?;
            if n == 0 {
                break;
            }
            buf.push(b[0]);
            if buf.ends_with(b"\r\n\r\n") {
                return Some(String::from_utf8_lossy(&buf).to_string());
            }
        }
        None
    }

    /// 明文 POST 的 body 大于首块（8KiB）：源站读完 body 才响应（Nginx/Tomcat/Express 的
    /// 常规行为）——代理必须并发转发请求体，串行「先等响应头再 copy」会互相等待到超时
    #[tokio::test]
    async fn plain_http_large_post_body_is_pumped_concurrently() {
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = origin.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = vec![0u8; 8192];
                    let head_end = loop {
                        let Ok(n) = s.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    let mut have = buf.len() - head_end;
                    while have < len {
                        let Ok(n) = s.read(&mut chunk).await else { return };
                        if n == 0 {
                            return;
                        }
                        have += n;
                    }
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{}",
                                "y".repeat(len)
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_p", port, HostRules::default().into()).await.unwrap();
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let body = vec![b'x'; 64 * 1024];
        c.write_all(
            format!(
                "POST http://127.0.0.1:{origin_port}/upload HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        c.write_all(&body).await.unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(5), read_until_closed(&mut c))
            .await
            .expect("大于首块的 POST 不能死锁");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp:?}");
        assert!(resp.ends_with(&"y".repeat(body.len())), "源站读到完整 body 才回包: len={}", resp.len());
        proxy.shutdown("ins_p").await;
    }

    /// 明文 WebSocket 升级：`Connection: Upgrade` 必须原样到源站（Node/Nginx 只认它触发
    /// upgrade 事件），101 响应头原样回客户端（不能被改成 close），之后双向透传
    #[tokio::test]
    async fn plain_websocket_upgrade_passes_through() {
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        let seen: std::sync::Arc<std::sync::Mutex<String>> = Default::default();
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = origin.accept().await else { break };
                let seen = seen2.clone();
                tokio::spawn(async move {
                    let Some(head) = read_response_head(&mut s).await else { return };
                    *seen.lock().unwrap() = head.clone();
                    let lower = head.to_ascii_lowercase();
                    if !lower.contains("connection: upgrade") || !lower.contains("upgrade: websocket") {
                        let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
                        return;
                    }
                    let _ = s
                        .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
                        .await;
                    let mut b = [0u8; 64];
                    loop {
                        let Ok(n) = s.read(&mut b).await else { return };
                        if n == 0 || s.write_all(&b[..n]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_w", port, HostRules::default().into()).await.unwrap();
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(
            format!(
                "GET http://127.0.0.1:{origin_port}/ws HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let head = tokio::time::timeout(Duration::from_secs(3), read_response_head(&mut c))
            .await
            .expect("升级握手不能挂起")
            .expect("收到响应头");
        assert!(head.starts_with("HTTP/1.1 101"), "{head:?}");
        assert!(head.to_ascii_lowercase().contains("connection: upgrade"), "101 头原样: {head}");
        assert!(!head.to_ascii_lowercase().contains("connection: close"), "不得改写成 close: {head}");
        c.write_all(b"\x81\x05hello").await.unwrap();
        let mut b = [0u8; 7];
        tokio::time::timeout(Duration::from_secs(3), c.read_exact(&mut b)).await.unwrap().unwrap();
        assert_eq!(&b, b"\x81\x05hello", "升级后双向透传");
        let seen = seen.lock().unwrap().to_ascii_lowercase();
        assert!(seen.contains("connection: upgrade"), "源站收到 Connection: Upgrade: {seen}");
        proxy.shutdown("ins_w").await;
    }

    /// 读到请求头后的失败一律 502（不再静默关连接让 Chrome 报 ERR_EMPTY_RESPONSE）：
    /// 普通 HTTP 无 Host / CONNECT 缺端口
    #[tokio::test]
    async fn malformed_requests_after_head_get_502() {
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_m", port, HostRules::default().into()).await.unwrap();
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"GET /path HTTP/1.1\r\n\r\n").await.unwrap();
        let resp = read_until_closed(&mut c).await;
        assert!(resp.starts_with("HTTP/1.1 502"), "无 Host: {resp:?}");
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"CONNECT a.test HTTP/1.1\r\nHost: a.test\r\n\r\n").await.unwrap();
        let resp = read_until_closed(&mut c).await;
        assert!(resp.starts_with("HTTP/1.1 502"), "CONNECT 缺端口: {resp:?}");
        proxy.shutdown("ins_m").await;
    }

    /// 回环上游指向运行中实例代理端口 → set_upstream 拒绝（400 UPSTREAM_PROXY_INVALID），
    /// 运行中的上游不变；指向非代理端口 / 非回环主机放行
    #[tokio::test]
    async fn set_upstream_rejects_loopback_port_of_running_proxy() {
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_l", port, HostRules::default().into()).await.unwrap();
        let err = proxy
            .set_upstream(parse_upstream(&format!("http://127.0.0.1:{port}")).unwrap())
            .unwrap_err();
        assert_eq!(err.code(), "UPSTREAM_PROXY_INVALID");
        assert!(err.to_string().contains("ins_l"), "点名冲突实例: {err}");
        assert!(err.to_string().contains("回环"), "说明原因: {err}");
        assert!(proxy.reserved_ports().is_empty(), "拒绝后上游不变（未配置）");

        let other = free_port().await;
        proxy.set_upstream(parse_upstream(&format!("http://127.0.0.1:{other}")).unwrap()).unwrap();
        assert_eq!(proxy.reserved_ports(), vec![other], "非冲突回环端口放行并登记为保留端口");
        proxy
            .set_upstream(parse_upstream("http://proxy.corp:8080").unwrap())
            .unwrap();
        assert!(proxy.reserved_ports().is_empty(), "非回环上游不占端口");
        proxy.shutdown("ins_l").await;
    }

    /// set_upstream 热切换：同一条代理，切换后新连接立即走新上游；置 None 回直连
    #[tokio::test]
    async fn set_upstream_applies_to_new_connections_immediately() {
        let (up_port, _up) = upstream_echo_multi().await;
        let (px_port, px_log) = fake_http_proxy().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_h", port, HostRules::default().into()).await.unwrap();

        // 无上游：直连（目标就是回环字面量，直连可达）
        assert!(connect_through(port, "127.0.0.1", up_port, b"direct\n").await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(px_log.lock().unwrap().is_empty(), "无上游不经上游");

        proxy.set_upstream(parse_upstream(&format!("http://127.0.0.1:{px_port}")).unwrap()).unwrap();
        assert!(connect_through(port, "127.0.0.1", up_port, b"via\n").await);
        assert_eq!(px_log.lock().unwrap().len(), 1, "切换后新连接立即走上游");

        proxy.set_upstream(None).unwrap();
        assert!(connect_through(port, "127.0.0.1", up_port, b"direct2\n").await);
        assert_eq!(px_log.lock().unwrap().len(), 1, "置 None 回直连，不再经上游");
        proxy.shutdown("ins_h").await;
    }

    /// CONNECT 无 body：请求行 + 头之后不发任何字节，200 之后才进入隧道。
    /// 确认 read_head 的 split_off 对 CONNECT 零影响：上游收到的第一个字节
    /// 必须是隧道内的裸数据，而非 CONNECT 请求的任何残留
    #[tokio::test]
    async fn connect_has_no_body_prefix() {
        let (up_port, up) = upstream_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_i", port, rules("api.test", "127.0.0.1").into()).await.unwrap();

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(format!("CONNECT api.test:{up_port} HTTP/1.1\r\nHost: api.test:{up_port}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut b = vec![0u8; 128];
        let n = client.read(&mut b).await.unwrap();
        assert_eq!(&b[..n], b"HTTP/1.1 200 Connection Established\r\n\r\n", "CONNECT 先回 200");
        // 隧道内发一个字节，让假上游的 read 返回
        client.write_all(b"\x16").await.unwrap();
        let seen = up.await.unwrap();
        assert_eq!(seen, "\x16", "上游收到的恰好是隧道内数据，无 CONNECT 头残留: {seen:?}");
        proxy.shutdown("ins_i").await;
    }

    /// 热更新：update_hosts 整表替换后，新连接立即命中新规则（查表在代理内，
    /// 不经 Chrome DNS 缓存——这正是改用代理替代启动期 resolver 规则注入的原因）。
    /// 两个假上游绑不同回环 IP（127.0.0.1 / ::1），规则 v1/v2 把同一 host 指向不同 IP：
    /// 以「连到谁」验证规则替换，不依赖未命中时的系统 DNS 行为
    #[tokio::test]
    async fn update_hosts_applies_to_new_connections_immediately() {
        let (a_port, a) = upstream_echo_on("127.0.0.1").await;
        let (b_port, b) = upstream_echo_on("::1").await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy
            .start("ins_d", port, rules("api.test", "127.0.0.1").into())
            .await
            .unwrap();
        assert!(!proxy.update_hosts("ins_none", &HostRules::default()), "无代理 → false");

        // v1：api.test → 127.0.0.1
        assert!(connect_through(port, "api.test", a_port, b"v1\n").await, "v1 规则下 CONNECT 走通");
        assert!(tokio::time::timeout(Duration::from_secs(2), a).await.unwrap().unwrap().contains("v1"));

        // 整表替换为 v2：api.test → ::1。已建立的旧连接不受影响（无），新连接走新表
        assert!(proxy.update_hosts("ins_d", &rules("api.test", "::1")));
        assert!(connect_through(port, "api.test", b_port, b"v2\n").await, "v2 规则下 CONNECT 走通");
        assert!(
            tokio::time::timeout(Duration::from_secs(2), b).await.unwrap().unwrap().contains("v2"),
            "同一 host 的新连接落到更新后的映射 IP"
        );
        proxy.shutdown("ins_d").await;
    }

    /// shutdown：is_running 立即 false；重复 shutdown 幂等；port_of 清空
    #[tokio::test]
    async fn shutdown_is_idempotent_and_clears_registry() {
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_e", port, HostRules::default().into()).await.unwrap();
        assert!(proxy.is_running("ins_e"));
        proxy.shutdown("ins_e").await;
        proxy.shutdown("ins_e").await;
        assert!(!proxy.is_running("ins_e"));
        assert_eq!(proxy.port_of("ins_e"), None);
        assert!(!proxy.update_hosts("ins_e", &HostRules::default()));
        // 端口随 listener 释放：停代理后可重新分配
        assert!(port_allocator::is_free(port).await, "listener 应已释放");
    }

    /// bind 失败 → PROXY_PORT_UNAVAILABLE（端口被占的真实 TCP 场景）
    #[tokio::test]
    async fn start_on_occupied_port_returns_proxy_port_unavailable() {
        let holder = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = holder.local_addr().unwrap().port();
        let proxy = ProxyRegistry::new();
        let err = proxy.start("ins_f", port, HostRules::default().into()).await.unwrap_err();
        assert_eq!(err.code(), "PROXY_PORT_UNAVAILABLE");
        assert_eq!(err.status(), 500);
        assert!(!proxy.is_running("ins_f"), "失败不登记");
    }

    /// 同实例重复 start 不覆盖、不双 listener（port_of 保持首代端口）
    #[tokio::test]
    async fn duplicate_start_keeps_first_generation() {
        let proxy = ProxyRegistry::new();
        let p1 = free_port().await;
        // p2 取内核分配的临时端口后立即释放：与 p1 必不同，且测试并行时不受
        // 其他测试占用 28222 段的干扰（allocate 是「第一个空闲」语义，并行下
        // 两次调用可能返回同一候选）
        let p2 = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        proxy.start("ins_g", p1, HostRules::default().into()).await.unwrap();
        proxy.start("ins_g", p2, HostRules::default().into()).await.unwrap();
        assert_eq!(proxy.port_of("ins_g"), Some(p1), "重复 start 保持首代端口");
        assert!(
            port_allocator::is_free(p2).await,
            "第二代未 bind（p1={p1} p2={p2}）"
        );
        proxy.shutdown("ins_g").await;
    }

    /// 同端口重复 start 不起第二个 listener，但规则表必须换成本次的：崩溃 → shutdown → start
    /// 衔接时，start 可能先于 shutdown 的注册表移除执行；若此分支只 return Ok 不换规则，
    /// 新 Chrome 进程会一直吃崩溃前的旧 hosts（F-B-06）
    #[tokio::test]
    async fn duplicate_start_same_port_replaces_policy() {
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let mut rules_a = std::collections::BTreeMap::new();
        rules_a.insert("api.test".to_string(), "192.0.2.1".to_string());
        proxy
            .start("ins_r", port, HostRules::from_map(rules_a).into())
            .await
            .unwrap();
        let mut rules_b = std::collections::BTreeMap::new();
        rules_b.insert("api.test".to_string(), "192.0.2.2".to_string());
        proxy
            .start("ins_r", port, HostRules::from_map(rules_b).into())
            .await
            .unwrap();
        assert_eq!(proxy.port_of("ins_r"), Some(port), "同端口重复 start 不换端口");
        let handle = proxy.handle("ins_r").expect("代理仍在注册表");
        assert_eq!(
            handle.policy.read().unwrap().hosts.lookup("api.test"),
            Some("192.0.2.2"),
            "重复 start 后规则表是本次传入的"
        );
        drop(handle);
        proxy.shutdown("ins_r").await;
    }

    // ---------- 归因观测（hosts 命中 / 请求日志 / 落盘 / 清空） ----------

    use crate::domain::proxy_log::{ProxyKind, ProxyLogEntry};

    async fn wait_logs(proxy: &ProxyRegistry, ins: &str, n: usize) -> ProxyStatsView {
        for _ in 0..100 {
            let v = proxy.instance_stats_filtered(ins, 50, None);
            if v.logs.len() >= n {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        proxy.instance_stats_filtered(ins, 50, None)
    }

    /// 命中 hosts：CONNECT 成功转发更新 hits（configured_ip / peer addr / 次数 / 时刻），
    /// 日志归因 kind=hosts、upstream=映射 IP:端口、url=https://host:port、status=None
    #[tokio::test]
    async fn hosts_hit_updates_stats_and_attributes_log() {
        let (up_port, up) = upstream_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy
            .start("ins_stats", port, rules("api.test", "127.0.0.1").into())
            .await
            .unwrap();
        assert!(connect_through(port, "api.test", up_port, b"ping\n").await);
        let _ = up.await.unwrap();
        let v = wait_logs(&proxy, "ins_stats", 1).await;
        assert!(v.running);
        assert_eq!(v.proxy_port, Some(port));
        assert_eq!(v.hosts_hits.len(), 1);
        let hit = &v.hosts_hits[0];
        assert_eq!(hit.host, "api.test");
        assert_eq!(hit.stat.configured_ip, "127.0.0.1");
        assert_eq!(hit.stat.hits, 1);
        assert!(
            hit.stat.last_peer_addr.starts_with("127.0.0.1:"),
            "peer 地址含端口: {}",
            hit.stat.last_peer_addr
        );
        assert!(!hit.stat.last_hit_at.is_empty());
        let log = &v.logs[0];
        assert_eq!(log.kind, ProxyKind::Hosts);
        assert_eq!(log.method, "CONNECT");
        assert_eq!(log.host, "api.test");
        assert_eq!(log.url, format!("https://api.test:{up_port}"));
        assert_eq!(log.upstream, format!("127.0.0.1:{up_port}"));
        assert_eq!(log.status, None, "隧道无响应状态");
        assert!(log.duration_ms.is_some());
        assert!(log.error.is_none());

        // 第二次命中：同一 host 累计 hits
        let (up_port2, up2) = upstream_echo().await;
        assert!(connect_through(port, "API.TEST.", up_port2, b"pong\n").await);
        let _ = up2.await.unwrap();
        let v = wait_logs(&proxy, "ins_stats", 2).await;
        assert_eq!(v.logs.len(), 2);
        assert_eq!(v.hosts_hits.len(), 1, "归一化 host 归并到同一键");
        assert_eq!(v.hosts_hits[0].stat.hits, 2);
        proxy.shutdown("ins_stats").await;
    }

    /// 未命中且无上游：直连归因 kind=direct、upstream 空串、不计 hosts 命中
    #[tokio::test]
    async fn direct_route_is_attributed_without_hosts_hit() {
        let (up_port, up) = upstream_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy.start("ins_direct", port, HostRules::default().into()).await.unwrap();
        assert!(connect_through(port, "127.0.0.1", up_port, b"hello\n").await);
        let _ = up.await.unwrap();
        let v = wait_logs(&proxy, "ins_direct", 1).await;
        let log = &v.logs[0];
        assert_eq!(log.kind, ProxyKind::Direct);
        assert_eq!(log.upstream, "");
        assert_eq!(log.host, "127.0.0.1");
        assert_eq!(log.url, format!("https://127.0.0.1:{up_port}"));
        assert!(v.hosts_hits.is_empty(), "直连不算 hosts 命中");
        proxy.shutdown("ins_direct").await;
    }

    /// 未命中且配置上游：归因 kind=upstream、upstream=上游地址
    #[tokio::test]
    async fn upstream_route_is_attributed() {
        let (up_port, _seen) = upstream_echo_multi().await;
        let (px_port, _px_log) = fake_http_proxy().await;
        let proxy = ProxyRegistry::new();
        proxy
            .set_upstream(parse_upstream(&format!("http://127.0.0.1:{px_port}")).unwrap())
            .unwrap();
        let port = free_port().await;
        proxy.start("ins_up", port, HostRules::default().into()).await.unwrap();
        assert!(connect_through(port, "127.0.0.1", up_port, b"via\n").await);
        let v = wait_logs(&proxy, "ins_up", 1).await;
        let log = &v.logs[0];
        assert_eq!(log.kind, ProxyKind::Upstream);
        assert_eq!(log.upstream, format!("http://127.0.0.1:{px_port}"));
        assert!(v.hosts_hits.is_empty());
        proxy.shutdown("ins_up").await;
    }

    /// 建连失败：kind=error + error 摘要，仍回 502 不改变转发行为，不计 hosts 命中
    #[tokio::test]
    async fn connect_failure_is_attributed_as_error() {
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy
            .start("ins_err", port, rules("dead.test", "127.0.0.1").into())
            .await
            .unwrap();
        let dead_port = free_port().await;
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(
            format!("CONNECT dead.test:{dead_port} HTTP/1.1\r\nHost: dead.test:{dead_port}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut b = [0u8; 64];
        let n = c.read(&mut b).await.unwrap();
        assert!(
            std::str::from_utf8(&b[..n]).unwrap().starts_with("HTTP/1.1 502"),
            "建连失败仍回 502"
        );
        let v = wait_logs(&proxy, "ins_err", 1).await;
        let log = &v.logs[0];
        assert_eq!(log.kind, ProxyKind::Error);
        assert_eq!(log.upstream, format!("127.0.0.1:{dead_port}"));
        assert!(log.error.as_deref().is_some_and(|e| !e.is_empty()));
        assert!(v.hosts_hits.is_empty(), "失败不计命中");
        proxy.shutdown("ins_err").await;
    }

    /// 明文 HTTP：日志记录 method/host/status/duration，URL 去掉 query/fragment
    /// （令牌不进日志，防红名单漏网）
    #[tokio::test]
    async fn plain_http_log_strips_query_and_records_status() {
        let (up_port, up) = upstream_http_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy
            .start("ins_http", port, rules("web.test", "127.0.0.1").into())
            .await
            .unwrap();
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(
                format!(
                    "GET http://web.test:{up_port}/x?token=secret123&q=1 HTTP/1.1\r\nHost: web.test:{up_port}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let resp = read_until_closed(&mut client).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp:?}");
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(2), up).await;
        let v = wait_logs(&proxy, "ins_http", 1).await;
        let log = &v.logs[0];
        assert_eq!(log.kind, ProxyKind::Hosts);
        assert_eq!(log.method, "GET");
        assert_eq!(log.host, "web.test");
        assert_eq!(log.status, Some(200), "从响应状态行解析");
        assert_eq!(
            log.url,
            format!("http://web.test:{up_port}/x"),
            "query 整段丢弃（只留 scheme://host[:port]/path）"
        );
        assert!(!log.url.contains("secret123"), "原始凭据不落日志");
        assert!(!log.url.contains("token"), "敏感参数名也不进日志");
        assert_eq!(log.upstream, format!("127.0.0.1:{up_port}"));
        assert_eq!(v.hosts_hits[0].stat.hits, 1);
        assert_eq!(v.hosts_hits[0].stat.configured_ip, "127.0.0.1");
        proxy.shutdown("ins_http").await;
    }

    /// 落盘：shutdown 刷盘后文件为合法 JSONL；clear_logs 清空内存环与文件并归零计数
    #[tokio::test]
    async fn logs_persist_to_jsonl_and_clear_wipes_ring_and_file() {
        let dir = std::env::temp_dir().join(format!("cem-proxy-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let proxy = ProxyRegistry::with_log_dir(dir.clone());
        let (up_port, up) = upstream_echo().await;
        let port = free_port().await;
        proxy
            .start("ins_file", port, rules("api.test", "127.0.0.1").into())
            .await
            .unwrap();
        assert!(connect_through(port, "api.test", up_port, b"x\n").await);
        let _ = up.await.unwrap();
        let v = wait_logs(&proxy, "ins_file", 1).await;
        assert!(v.meta.persisted);
        proxy.shutdown("ins_file").await;
        let path = dir.join("ins_file.jsonl");
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1, "shutdown 已刷盘");
        let parsed: serde_json::Value =
            serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["kind"], "hosts");
        assert_eq!(parsed["host"], "api.test");

        let (up_port2, up2) = upstream_echo().await;
        let port2 = free_port().await;
        proxy
            .start("ins_file", port2, rules("api.test", "127.0.0.1").into())
            .await
            .unwrap();
        assert!(connect_through(port2, "api.test", up_port2, b"y\n").await);
        let _ = up2.await.unwrap();
        wait_logs(&proxy, "ins_file", 1).await;
        proxy.clear_logs("ins_file").await.unwrap();
        let v = proxy.instance_stats_filtered("ins_file", 50, None);
        assert!(v.logs.is_empty(), "内存环清空");
        assert_eq!(v.meta.dropped, 0);
        assert_eq!(v.meta.persisted_lines, 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 0, "文件截断");
        proxy.shutdown("ins_file").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// shutdown 只停 accept（已建立连接不主动断）：这些连接上的请求日志必须仍被记录，
    /// 日志关闭推迟到最后一个连接退出——否则 shutdown 立即 close 后 `record` 变 no-op，
    /// 在途请求日志与 persistedFailedLines 静默丢失。同时验证 shutdown 仍「返回即端口释放」
    #[tokio::test]
    async fn shutdown_keeps_logging_live_connections_until_last_exits() {
        let dir = std::env::temp_dir().join(format!("cem-proxy-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ins_live.jsonl");
        let proxy = ProxyRegistry::with_log_dir(dir.clone());

        // 受控上游：接受两条连接，各读完请求后等自己的 release 再回响应——两个请求
        // 都能稳定地「跳越 shutdown」
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = listener.local_addr().unwrap().port();
        let (got_tx, mut got_rx) = tokio::sync::mpsc::channel::<()>(2);
        let (rel_a_tx, rel_a_rx) = tokio::sync::oneshot::channel::<()>();
        let (rel_b_tx, rel_b_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            for rel in [rel_a_rx, rel_b_rx] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let got = got_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    got.send(()).await.unwrap();
                    let _ = rel.await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                        .await;
                });
            }
        });

        let port = free_port().await;
        proxy.start("ins_live", port, rules("api.test", "127.0.0.1").into()).await.unwrap();

        async fn open_client(port: u16, up_port: u16, suffix: &str) -> tokio::net::TcpStream {
            let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c.write_all(
                format!("GET http://api.test:{up_port}{suffix} HTTP/1.1\r\nHost: api.test:{up_port}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
            c
        }
        let mut client_a = open_client(port, up_port, "/a").await;
        let mut client_b = open_client(port, up_port, "/b").await;
        // 两个请求都已到上游：连接在途
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(3), got_rx.recv()).await.unwrap().unwrap();
        }

        proxy.shutdown("ins_live").await;
        assert!(port_allocator::is_free(port).await, "shutdown 返回即端口可释放");

        // 连接 A 结束：B 仍在途 → 日志未关闭，A 的日志仍在内存/待写队列里不丢
        rel_a_tx.send(()).unwrap();
        assert!(read_until_closed(&mut client_a).await.starts_with("HTTP/1.1 200"));
        drop(client_a);
        let lines = || {
            std::fs::read_to_string(&path)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(lines(), 0, "还有在途连接时不 close/不刷盘");

        // 最后一个连接退出：才 close/flush
        rel_b_tx.send(()).unwrap();
        assert!(read_until_closed(&mut client_b).await.starts_with("HTTP/1.1 200"));
        drop(client_b);
        for _ in 0..200 {
            if lines() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("日志未在最后一个连接退出后 close/刷盘（{path:?}）: {e}"));
        assert_eq!(
            content.lines().count(),
            2,
            "shutdown 后才完成的请求日志全部落盘: {content}"
        );
        for line in content.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["host"], "api.test");
            assert_eq!(v["status"], 200);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn file_entry(host: &str, ts: &str) -> ProxyLogEntry {
        file_entry_kind(host, ts, ProxyKind::Hosts)
    }

    fn file_entry_kind(host: &str, ts: &str, kind: ProxyKind) -> ProxyLogEntry {
        ProxyLogEntry {
            ts: ts.into(),
            kind,
            method: "CONNECT".into(),
            host: host.into(),
            url: format!("https://{host}:443"),
            status: None,
            duration_ms: Some(3),
            upstream: "127.0.0.1:443".into(),
            error: None,
        }
    }

    /// 代理未运行/无 handle：回读落盘尾部（时间正序、跳过损坏行、limit 截断），
    /// meta 披露 persisted/persistedLines/dropped/capacity；clear 后为空
    #[tokio::test]
    async fn stopped_instance_reads_persisted_log_tail() {
        let dir = std::env::temp_dir().join(format!("cem-proxy-tail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let proxy = ProxyRegistry::with_log_dir(dir.clone());
        let path = dir.join("ins_off.jsonl");
        let mut text = String::new();
        for i in 0..5 {
            text.push_str(
                &serde_json::to_string(&file_entry(
                    &format!("h{i}.example.com"),
                    &format!("2024-03-09T16:00:0{i}.000Z"),
                ))
                .unwrap(),
            );
            text.push('\n');
        }
        text.push_str("{corrupt\n");
        std::fs::write(&path, text).unwrap();

        let v = proxy.instance_stats_filtered("ins_off", 2, None);
        assert!(!v.running, "无运行中代理");
        assert_eq!(v.proxy_port, None);
        assert!(v.hosts_hits.is_empty(), "内存命中统计不保留");
        assert_eq!(v.logs.len(), 2, "limit 截断尾部");
        assert_eq!(v.logs[0].host, "h3.example.com");
        assert_eq!(v.logs[1].host, "h4.example.com");
        assert_eq!(v.logs[0].ts, "2024-03-09T16:00:03.000Z", "时间正序");
        assert!(v.meta.persisted);
        assert_eq!(v.meta.persisted_lines, 6, "文件总行数含损坏行");
        assert_eq!(v.meta.dropped, 0);
        assert_eq!(v.meta.capacity, PROXY_LOG_CAPACITY);
        assert_eq!(v.meta.truncated_lines, 0);

        let all = proxy.instance_stats_filtered("ins_off", 100, None);
        assert_eq!(all.logs.len(), 5, "损坏行跳过、其余全读");
        assert_eq!(all.logs[4].host, "h4.example.com");

        // 未知实例但存在日志文件：同样回读（分层：manager 不要求 handle）
        std::fs::copy(&path, dir.join("ins_orphan.jsonl")).unwrap();
        let orphan = proxy.instance_stats_filtered("ins_orphan", 100, None);
        assert!(!orphan.running);
        assert_eq!(orphan.logs.len(), 5);
        assert!(orphan.meta.persisted);
        assert_eq!(orphan.meta.persisted_lines, 6);

        // 文件不存在 → 空、persistedLines=0、persisted 仍披露落盘已配置
        let missing = proxy.instance_stats_filtered("ins_missing", 10, None);
        assert!(missing.logs.is_empty());
        assert_eq!(missing.meta.persisted_lines, 0);
        assert!(missing.meta.persisted);

        // clear 后为空
        proxy.clear_logs("ins_off").await.unwrap();
        let cleared = proxy.instance_stats_filtered("ins_off", 10, None);
        assert!(cleared.logs.is_empty());
        assert_eq!(cleared.meta.persisted_lines, 0);
        assert!(cleared.meta.persisted);

        // 真实运行 → stop 后仍可回读
        let (up_port, up) = upstream_echo().await;
        let port = free_port().await;
        proxy
            .start("ins_off2", port, rules("api.test", "127.0.0.1").into())
            .await
            .unwrap();
        assert!(connect_through(port, "api.test", up_port, b"z\n").await);
        let _ = up.await.unwrap();
        wait_logs(&proxy, "ins_off2", 1).await;
        proxy.shutdown("ins_off2").await;
        let stopped = proxy.instance_stats_filtered("ins_off2", 10, None);
        assert!(!stopped.running);
        assert_eq!(stopped.logs.len(), 1, "shutdown 刷盘后可回读");
        assert_eq!(stopped.logs[0].kind, ProxyKind::Hosts);
        assert_eq!(stopped.logs[0].host, "api.test");
        assert!(stopped.meta.persisted);
        assert_eq!(stopped.meta.persisted_lines, 1);
        assert!(stopped.hosts_hits.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// kind 过滤在 manager 视图上生效：运行态内存环与离线文件回读都先过滤再取尾部；
    /// hostsHits / meta.persistedLines 仍反映全局，不伪造成过滤后的数字
    #[tokio::test]
    async fn filtered_stats_apply_kind_on_running_and_offline() {
        // 运行态：直接往 handle 的日志环写入混合 kind 条目
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        proxy
            .start("ins_kind", port, HostRules::from_map(std::collections::BTreeMap::new()).into())
            .await
            .unwrap();
        let handle = proxy.handle("ins_kind").unwrap();
        for (i, kind) in [
            ProxyKind::Direct,
            ProxyKind::Hosts,
            ProxyKind::Direct,
            ProxyKind::Error,
        ]
        .into_iter()
        .enumerate()
        {
            handle.logs.record(file_entry_kind(
                &format!("h{i}.example.com"),
                &format!("2024-03-09T16:00:0{i}.000Z"),
                kind,
            ));
        }
        let direct = proxy.instance_stats_filtered("ins_kind", 1, Some(&[ProxyKind::Direct]));
        assert!(direct.running);
        assert_eq!(direct.logs.len(), 1, "过滤后取尾部");
        assert_eq!(direct.logs[0].host, "h2.example.com");
        assert!(direct.hosts_hits.is_empty());
        assert_eq!(direct.meta.capacity, PROXY_LOG_CAPACITY);
        let hosts = proxy.instance_stats_filtered("ins_kind", 10, Some(&[ProxyKind::Hosts]));
        assert_eq!(hosts.logs.len(), 1);
        assert_eq!(hosts.logs[0].host, "h1.example.com");
        drop(handle);
        proxy.shutdown("ins_kind").await;

        // 离线态：落盘文件回读同样按 kind 过滤，persistedLines 仍报物理总行数
        let dir = std::env::temp_dir().join(format!("cem-proxy-kind-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let proxy = ProxyRegistry::with_log_dir(dir.clone());
        let path = dir.join("ins_offkind.jsonl");
        let mut text = String::new();
        for (host, kind) in [
            ("a.example.com", ProxyKind::Hosts),
            ("b.example.com", ProxyKind::Direct),
            ("c.example.com", ProxyKind::Hosts),
            ("d.example.com", ProxyKind::Error),
        ] {
            text.push_str(
                &serde_json::to_string(&file_entry_kind(host, "2024-03-09T16:00:00.000Z", kind))
                    .unwrap(),
            );
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
        let v = proxy.instance_stats_filtered("ins_offkind", 1, Some(&[ProxyKind::Hosts]));
        assert!(!v.running);
        assert_eq!(v.logs.len(), 1);
        assert_eq!(v.logs[0].host, "c.example.com", "离线回读过滤后取尾部");
        assert_eq!(v.meta.persisted_lines, 4, "persistedLines 是全局物理行数");
        let all = proxy.instance_stats_filtered("ins_offkind", 10, None);
        assert_eq!(all.logs.len(), 4, "无过滤返回全部");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无运行中代理且无落盘目录 → 空统计（running=false、不报错）
    #[tokio::test]
    async fn stats_for_unknown_instance_returns_empty_view() {
        let proxy = ProxyRegistry::new();
        let v = proxy.instance_stats_filtered("ghost", 10, None);
        assert!(!v.running);
        assert_eq!(v.proxy_port, None);
        assert!(v.hosts_hits.is_empty());
        assert!(v.logs.is_empty());
        assert_eq!(v.meta.capacity, PROXY_LOG_CAPACITY);
        assert!(!v.meta.persisted);
        // 清不存在的日志也成功（幂等）
        proxy.clear_logs("ghost").await.unwrap();
    }

    // ---------------- 代理套组：localMap / remoteMap / 实例级上游 / 优先级 ----------------

    use crate::domain::proxy_rules::{LocalMapRule, RemoteMapRule};

    fn local_rule(host: &str, path: &str, dir: &std::path::Path) -> LocalMapRule {
        LocalMapRule {
            id: "lm_t".into(),
            enabled: true,
            protocol: String::new(),
            host: host.into(),
            path: path.into(),
            local_dir: dir.to_string_lossy().to_string(),
            case_sensitive: true,
        }
    }

    /// 目标端口拼进 `target_host`（`host:port`）——remoteMap 的目标就是 URL 的 authority
    fn remote_rule(host: &str, path: &str, target_host: &str, target_path: &str) -> RemoteMapRule {
        RemoteMapRule {
            id: "rm_t".into(),
            enabled: true,
            protocol: String::new(),
            host: host.into(),
            path: path.into(),
            target_protocol: "http".into(),
            target_host: target_host.into(),
            target_path: target_path.into(),
            case_sensitive: true,
        }
    }

    /// 经代理发一条明文 GET，读到对端关闭为止，返回原始响应字节
    async fn http_get(proxy_port: u16, target: &str, host: &str) -> String {
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        c.write_all(format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).await.unwrap();
        read_until_closed(&mut c).await
    }

    /// 本地 HTTP 回显服务：记录收到的请求头原文，回显 path 到响应体
    async fn http_echo() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let seen = seen2.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    seen.lock().unwrap().push(req.clone());
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let body = format!("echo {path}");
                    let _ = sock
                        .write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                        .await;
                });
            }
        });
        (port, seen)
    }

    /// 等日志环里出现指定 kind 的条目（请求处理与日志写入异步，给 2s 窗口）
    async fn wait_kind(proxy: &ProxyRegistry, ins: &str, kind: ProxyKind) -> ProxyLogEntry {
        for _ in 0..100 {
            let logs = proxy.instance_stats_filtered(ins, 50, None).logs;
            if let Some(e) = logs.iter().rev().find(|e| e.kind == kind) {
                return e.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("未等到 kind={:?} 的日志: {:?}", kind, proxy.instance_stats_filtered(ins, 50, None).logs);
    }

    /// localMap 明文命中：200 + 按扩展名 Content-Type + 文件字节 + 披露头；嵌套 index.html；
    /// HEAD 只发头；未命中 → 404 固定文案；穿越 → 404 + rejected；非 GET/HEAD → 405
    #[tokio::test]
    async fn local_map_serves_files_with_mime_and_404_contract() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dist");
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/index.html"), b"<h1>LOCAL-MAP-OK</h1>").unwrap();
        std::fs::write(root.join("app/app.js"), b"console.log(1)".to_vec()).unwrap();
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let mut cfg = InstanceProxyConfig::default();
        cfg.local_maps = vec![local_rule("example.com", "/*", &root)];
        proxy.start("ins_lm", port, cfg).await.unwrap();

        let resp = http_get(port, "http://example.com/app/index.html", "example.com").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("Content-Type: text/html; charset=utf-8"), "{resp}");
        assert!(resp.contains("X-Chrome-Host-Local-Map: 1"), "{resp}");
        assert!(resp.contains("Cache-Control: no-store"), "{resp}");
        assert!(resp.ends_with("<h1>LOCAL-MAP-OK</h1>"), "{resp}");
        // 嵌套目录 → index.html；JS 扩展名 MIME
        let resp = http_get(port, "http://example.com/app/", "example.com").await;
        assert!(resp.ends_with("<h1>LOCAL-MAP-OK</h1>"), "目录取 index.html: {resp}");
        let resp = http_get(port, "http://example.com/app/app.js", "example.com").await;
        assert!(resp.contains("Content-Type: text/javascript; charset=utf-8"), "{resp}");
        // HEAD 只发头
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"HEAD http://example.com/app/index.html HTTP/1.1\r\nHost: example.com\r\n\r\n").await.unwrap();
        let resp = read_until_closed(&mut c).await;
        assert!(resp.starts_with("HTTP/1.1 200") && !resp.contains("LOCAL-MAP-OK"), "HEAD 无体: {resp}");
        // 未命中文件 → 404 固定文案
        let resp = http_get(port, "http://example.com/app/missing.js", "example.com").await;
        assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"), "{resp}");
        assert!(resp.ends_with(crate::domain::proxy_rules::LOCAL_MAP_NOT_FOUND_BODY), "{resp}");
        // 穿越被拒 → 404（不泄露存在性）
        let resp = http_get(port, "http://example.com/app/..%2F..%2Fetc%2Fpasswd", "example.com").await;
        assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
        // 非 GET/HEAD → 405
        let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"POST http://example.com/app/index.html HTTP/1.1\r\nHost: example.com\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        let resp = read_until_closed(&mut c).await;
        assert!(resp.starts_with("HTTP/1.1 405"), "{resp}");
        // 归因日志 kind=local-map，status 200/404/405 都记；200 那条的 upstream 是相对路径
        wait_kind(&proxy, "ins_lm", ProxyKind::LocalMap).await;
        let logs = proxy.instance_stats_filtered("ins_lm", 50, None).logs;
        let ok = logs.iter().find(|e| e.kind == ProxyKind::LocalMap && e.status == Some(200) && e.url.ends_with("/app/index.html")).expect("200 local-map 条目");
        assert_eq!(ok.host, "example.com");
        assert_eq!(ok.upstream, "app/index.html", "upstream 记相对路径不落绝对路径: {}", ok.upstream);
        assert!(logs.iter().any(|e| e.kind == ProxyKind::LocalMap && e.status == Some(405)), "405 也记 local-map");
        let stats = proxy.instance_stats_filtered("ins_lm", 50, Some(&[ProxyKind::LocalMap]));
        assert!(stats.logs.iter().all(|e| e.kind == ProxyKind::LocalMap));
        assert!(stats.logs.iter().any(|e| e.status == Some(404)));
        assert!(stats.logs.iter().any(|e| e.upstream == "rejected"), "穿越被拒记 rejected");
        proxy.shutdown("ins_lm").await;
    }

    /// remoteMap 明文改写：Host 头换成目标 authority、path+query 保留、响应来自目标；
    /// hosts 优先于 remoteMap；改写后的目标 host 仍查 hosts
    #[tokio::test]
    async fn remote_map_rewrites_host_and_path_keeping_query() {
        let (echo_port, seen) = http_echo().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let mut cfg = InstanceProxyConfig::default();
        cfg.remote_maps = vec![remote_rule("example.com", "/*", &format!("127.0.0.1:{echo_port}"), "/mirror/*")];
        proxy.start("ins_rm", port, cfg).await.unwrap();

        let resp = http_get(port, "http://example.com/v1/ping?x=1", "example.com").await;
        assert!(resp.contains("echo /mirror/v1/ping"), "余量替换到 targetPath 的 * 处: {resp}");
        let req = seen.lock().unwrap()[0].clone();
        assert!(req.starts_with("GET /mirror/v1/ping?x=1 HTTP/1.1\r\n"), "origin-form + 保留 query: {req}");
        assert!(req.contains(&format!("Host: 127.0.0.1:{echo_port}\r\n")), "Host 头换成目标 authority: {req}");
        assert!(req.contains("Connection: close") && !req.contains("Proxy-Connection"), "{req}");
        let hit = wait_kind(&proxy, "ins_rm", ProxyKind::RemoteMap).await;
        assert_eq!(hit.status, Some(200));
        assert_eq!(hit.url, "http://example.com/v1/ping", "日志归因仍用原 URL（去 query）");

        // hosts 优先于 remoteMap：example.com 映射到 echo → 不改写，直接打到映射 IP（path 原样）
        seen.lock().unwrap().clear();
        let mut hosts = HostRules::default();
        hosts.merge_from(HostRules::from_map(std::collections::BTreeMap::from([(
            "example.com".to_string(),
            "127.0.0.1".to_string(),
        )])));
        assert!(proxy.update_hosts("ins_rm", &hosts));
        // hosts 只换 IP 不换端口：URL 带上 echo 端口才能打通
        let resp = http_get(port, &format!("http://example.com:{echo_port}/v1/ping?x=1"), &format!("example.com:{echo_port}")).await;
        assert!(resp.contains("echo /v1/ping"), "命中 hosts 不经 remoteMap: {resp}");
        let hit = wait_kind(&proxy, "ins_rm", ProxyKind::Hosts).await;
        assert_eq!(hit.url, format!("http://example.com:{echo_port}/v1/ping"));
        // 清空 hosts → 又回到 remoteMap（URL 不带端口 → 不命中 hosts 查表？host 查表只看 host 名，端口无关；
        // 这里 hosts 已清空，所以一定走 remoteMap）
        assert!(proxy.update_hosts("ins_rm", &HostRules::default()));
        let resp = http_get(port, "http://example.com/v1/ping", "example.com").await;
        assert!(resp.contains("echo /mirror/v1/ping"), "{resp}");

        // 改写后的目标 host 仍查 hosts：target.test 映射到 127.0.0.1 → 打到 echo 端口所在 IP
        proxy.shutdown("ins_rm").await;
        let port3 = free_port().await;
        let mut cfg3 = InstanceProxyConfig::default();
        cfg3.hosts = HostRules::from_map(std::collections::BTreeMap::from([("target.test".to_string(), "127.0.0.1".to_string())]));
        cfg3.remote_maps = vec![remote_rule("src.test", "/*", &format!("target.test:{echo_port}"), "/t/*")];
        proxy.start("ins_rm3", port3, cfg3).await.unwrap();
        let resp = http_get(port3, "http://src.test/x", "src.test").await;
        assert!(resp.contains("echo /t/x"), "目标 host 命中 hosts → 打到映射 IP: {resp}");
        let hit = wait_kind(&proxy, "ins_rm3", ProxyKind::Hosts).await;
        assert_eq!(hit.kind, ProxyKind::Hosts, "remoteMap 目标命中 hosts 时归因为 hosts");
        proxy.shutdown("ins_rm3").await;
    }

    /// hosts 优先于 localMap；清空 hosts 后同一请求变 localMap（kind 从 hosts 变 local-map）
    #[tokio::test]
    async fn hosts_wins_over_local_map_until_hosts_cleared() {
        let (echo_port, _seen) = http_echo().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), b"<h1>LOCAL</h1>").unwrap();
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let mut cfg = InstanceProxyConfig::default();
        cfg.hosts = HostRules::from_map(std::collections::BTreeMap::from([("example.com".to_string(), "127.0.0.1".to_string())]));
        cfg.local_maps = vec![local_rule("example.com", "/*", dir.path())];
        proxy.start("ins_prio", port, cfg).await.unwrap();
        // 端口随请求 URL 走（hosts 只换 IP 不换端口）：指向 echo 服务
        let target = format!("http://example.com:{echo_port}/index.html");

        let resp = http_get(port, &target, "example.com").await;
        assert!(resp.contains("echo /index.html"), "hosts 优先: {resp}");
        assert!(!resp.contains("<h1>LOCAL</h1>"));
        wait_kind(&proxy, "ins_prio", ProxyKind::Hosts).await;

        assert!(proxy.update_hosts("ins_prio", &HostRules::default()));
        let resp = http_get(port, &target, &format!("example.com:{echo_port}")).await;
        assert!(resp.ends_with("<h1>LOCAL</h1>"), "清空 hosts 后落到 localMap: {resp}");
        wait_kind(&proxy, "ins_prio", ProxyKind::LocalMap).await;
        proxy.shutdown("ins_prio").await;
    }

    /// 最长前缀优先：/app/v2/* 比 /app/* 具体，乱序给出也命中 v2
    #[tokio::test]
    async fn longest_prefix_wins_across_local_maps() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("x.js"), b"from-app").unwrap();
        std::fs::write(b.join("x.js"), b"from-v2").unwrap();
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let mut cfg = InstanceProxyConfig::default();
        cfg.local_maps = vec![
            local_rule("example.com", "/app/*", &a),
            local_rule("example.com", "/app/v2/*", &b),
        ];
        // 模拟服务层的编译：按最长前缀排序
        cfg.local_maps = crate::domain::proxy_rules::sort_local_maps(cfg.local_maps);
        proxy.start("ins_lp", port, cfg).await.unwrap();
        let resp = http_get(port, "http://example.com/app/v2/x.js", "example.com").await;
        assert!(resp.ends_with("from-v2"), "{resp}");
        let resp = http_get(port, "http://example.com/app/x.js", "example.com").await;
        assert!(resp.ends_with("from-app"), "{resp}");
        proxy.shutdown("ins_lp").await;
    }

    /// 清空即时生效：update_maps(&[]) 后同一端口的新连接不再由 localMap 响应
    #[tokio::test]
    async fn update_maps_clears_rules_immediately() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.js"), b"local").unwrap();
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let mut cfg = InstanceProxyConfig::default();
        cfg.local_maps = vec![local_rule("example.com", "/*", dir.path())];
        proxy.start("ins_clr", port, cfg).await.unwrap();
        let resp = http_get(port, "http://example.com/x.js", "example.com").await;
        assert!(resp.ends_with("local"), "{resp}");
        assert!(proxy.update_maps("ins_clr", &[], &[]));
        // 直连一个不存在的域名：解析失败 → 502；关键是响应不再是本地文件
        let resp = http_get(port, "http://does-not-exist.invalid/x.js", "does-not-exist.invalid").await;
        assert!(resp.starts_with("HTTP/1.1 502"), "规则已撤除、直连解析失败: {resp}");
        assert!(!resp.contains("X-Chrome-Host-Local-Map"), "不再带 localMap 披露头: {resp}");
        wait_kind(&proxy, "ins_clr", ProxyKind::Error).await;
        proxy.shutdown("ins_clr").await;
    }

    /// 实例级上游覆盖全局：全局 None 时未命中流量走实例上游；update_instance_upstream(None) 回直连；
    /// 回环端口撞任一代理端口 → UPSTREAM_PROXY_INVALID
    #[tokio::test]
    async fn instance_upstream_overrides_global_and_validates_loopback() {
        // 假 http 上游（absolute-form 直连上游）
        let (up_port, seen) = upstream_echo_multi().await;
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let up = super::super::parse_upstream(&format!("http://127.0.0.1:{up_port}")).unwrap();
        let mut cfg = InstanceProxyConfig::default();
        cfg.upstream = up.clone();
        proxy.start("ins_up", port, cfg).await.unwrap();

        let resp = http_get(port, "http://unmatched.test/p", "unmatched.test").await;
        assert!(resp.contains("pong"), "经实例级上游: {resp}");
        assert!(seen.lock().unwrap()[0].starts_with("GET http://unmatched.test/p HTTP/1.1"), "经 http 上游保持 absolute-form");
        wait_kind(&proxy, "ins_up", ProxyKind::Upstream).await;

        // 回交全局（None）→ 直连 unmatched.test（解析失败 → 502）
        assert!(proxy.update_instance_upstream("ins_up", None).unwrap());
        let resp = http_get(port, "http://unmatched.test/p", "unmatched.test").await;
        assert!(resp.starts_with("HTTP/1.1 502"), "无上游直连解析失败: {resp}");

        // 回环上游指向自己端口 → 400
        let self_up = super::super::parse_upstream(&format!("http://127.0.0.1:{port}")).unwrap().unwrap();
        let err = proxy.update_instance_upstream("ins_up", Some(self_up)).unwrap_err();
        assert_eq!(err.code(), "UPSTREAM_PROXY_INVALID");
        // reserved_ports 含全局与实例级
        proxy.set_upstream(super::super::parse_upstream("http://127.0.0.1:1").unwrap()).unwrap();
        let inst_up = super::super::parse_upstream(&format!("http://127.0.0.1:{up_port}")).unwrap().unwrap();
        proxy.update_instance_upstream("ins_up", Some(inst_up)).unwrap();
        let ports = proxy.reserved_ports();
        assert!(ports.contains(&1) && ports.contains(&up_port), "全局 + 实例级: {ports:?}");
        proxy.shutdown("ins_up").await;
    }

    /// 字段级热替换互不覆盖：update_hosts 不清 maps，update_maps 不清 hosts 与 upstream
    #[tokio::test]
    async fn field_level_updates_do_not_clobber_each_other() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.js"), b"local").unwrap();
        let proxy = ProxyRegistry::new();
        let port = free_port().await;
        let mut cfg = InstanceProxyConfig::default();
        cfg.local_maps = vec![local_rule("example.com", "/*", dir.path())];
        // 实例级上游指向一个本机无人监听的端口：建连立刻被拒（不是 15s 超时）
        let dead_port = free_port().await;
        cfg.upstream = super::super::parse_upstream(&format!("http://127.0.0.1:{dead_port}")).unwrap();
        proxy.start("ins_mix", port, cfg).await.unwrap();
        // 换 hosts：maps 与 upstream 仍在
        proxy.update_hosts("ins_mix", &HostRules::from_map(std::collections::BTreeMap::from([("h.test".to_string(), "127.0.0.1".to_string())])));
        let resp = http_get(port, "http://example.com/x.js", "example.com").await;
        assert!(resp.ends_with("local"), "update_hosts 不清 maps: {resp}");
        // 换 maps：upstream 仍在（经实例上游建连被拒 → 502 而不是 localMap 响应）
        proxy.update_maps("ins_mix", &[], &[]);
        let resp = http_get(port, "http://example.com/x.js", "example.com").await;
        assert!(resp.starts_with("HTTP/1.1 502") && !resp.contains("X-Chrome-Host-Local-Map"), "maps 已清、仍走实例上游: {resp}");
        // 上游建连失败按既有口径归因 Error，upstream 字段记上游地址——它非空即证明走的还是实例级上游
        let hit = wait_kind(&proxy, "ins_mix", ProxyKind::Error).await;
        assert_eq!(hit.upstream, format!("http://127.0.0.1:{dead_port}"), "实例级上游仍在（update_maps 没清它）");
        proxy.shutdown("ins_mix").await;
    }
}
