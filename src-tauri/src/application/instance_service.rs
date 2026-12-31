use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use uuid::Uuid;

use crate::domain::environment::Environment;
use crate::domain::extension::{Extension, ExtensionStatus, ExtensionType};
use crate::domain::hosts::HostRules;
use crate::domain::instance::{self as instance_domain, Instance, InstanceStatus, RuntimeUpdate};
use crate::domain::page_control::validate_http_url;
use crate::error::AppError;
use crate::infrastructure::cdp;
use crate::infrastructure::cdp::ws::CdpConnection;
use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;
use crate::infrastructure::db::repositories::extension_config_repository::ExtensionConfigRepository;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;
use crate::infrastructure::db::repositories::proxy_set_repository::ProxySetRepository;
use crate::infrastructure::hosts;
use crate::infrastructure::profile::{branding, lock};
use crate::infrastructure::kernel::ChromeLocator;
use crate::infrastructure::paths::AppPaths;
use crate::infrastructure::platform;
use crate::infrastructure::process::port_allocator;
use crate::infrastructure::process::{LaunchSpec, ProcessManager};
use crate::domain::proxy_log::{ProxyKind, ProxyLogEntry};
use crate::domain::proxy_rules::{compile_set, CompiledSet};
use crate::infrastructure::proxy::{
    HostHitView, InstanceProxyConfig, ProxyLogMeta, ProxyManager,
};
use crate::infrastructure::session_vault;

use super::activity::Activity;
use super::diagnostics_service::DiagnosticsService;
use super::extension_service::{ExtensionService, RuntimeExtension};
use super::keep_alive::KeepAliveWatcher;
use super::page_service::{MapState, PageService};
use super::profile_service::ProfileService;
use super::reconciler::Reconciler;
use super::session_service::SessionService;
use super::settings_service::{HostsStartupPolicy, SettingsService};

const CDP_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// 恢复会话标签补扩展（逐 target Page.reload）的总体预算：best-effort，
/// 超时即放弃剩余 target 继续启动，不让补扩展拖慢实例可用时间
const RESTORE_RELOAD_TIMEOUT: Duration = Duration::from_secs(3);
/// 代理日志查询默认尾部条数 / 上限（与 console/network 的 limit 口径一致）
const PROXY_LOG_DEFAULT_LIMIT: usize = 200;
const PROXY_LOG_MAX_LIMIT: usize = 1000;

/// 优雅关闭：CDP `Browser.close` 的等待上限（通常几百 ms 内断连），超时即降级 TERM/KILL
const CDP_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// 优雅关闭：发出 `Browser.close` 后轮询等进程退出的上限，超时回退 `terminate`
const GRACEFUL_EXIT_WAIT: Duration = Duration::from_secs(5);
/// 页面层下发只剩已死会话失败时的重试间隔：给它的 detach 事件落地留一拍（见 push_page_maps）
const PAGE_PUSH_RETRY_DELAY: Duration = Duration::from_millis(300);
/// 优雅关闭：进程探活轮询间隔
const GRACEFUL_EXIT_POLL: Duration = Duration::from_millis(200);
/// 等 CDP 就绪期间检查启动代次是否失主的轮询拍（与 wait_until_ready 同节奏）
const LAUNCH_GEN_POLL: Duration = Duration::from_millis(150);

/// create 路径等待母本在途固化的上限：超过则不再等、按 clone_for_instance 的 try_lock 降级，
/// 并记 Activity warn `login-clone-degraded`（gate 卡死时「实例永远能创建」的承诺仍成立）
const LOGIN_CLONE_WAIT: Duration = Duration::from_secs(60);

/// CDP endpoint 视图
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpEndpoint {
    pub instance_id: String,
    pub host: String,
    pub port: u16,
    pub http_url: String,
    pub web_socket_url: Option<String>,
}

/// 全量实例视图：Instance 平铺 + environmentName（对外契约）。
/// 视图结构放服务层（同 CdpEndpoint 先例），api 层只做 Json 包装。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceView {
    #[serde(flatten)]
    pub instance: Instance,
    pub environment_name: String,
}

/// 实例级扩展视图的单个扩展项（对齐 Extension DTO 精简，附实例生效态）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceExtensionItem {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub manifest_version: Option<i64>,
    #[serde(rename = "type")]
    pub extension_type: ExtensionType,
    pub enabled: bool,
    pub status: ExtensionStatus,
    pub configurable: bool,
    pub config_docs_url: Option<Vec<String>>,
    /// 下一次启动是否生效（system 恒 true；user = 已配置按列入 / 未配置按库默认 enabled）
    pub selected: bool,
    /// system 扩展锁定：不可禁停/移除，始终加载
    pub locked: bool,
}

/// GET/PATCH /instances/{id}/extensions 响应视图：
/// `configured=false`（extensionIds=null）= 未按实例配置，沿用库默认启用的用户扩展；
/// `configured=true` 且 `extensionIds=[]` = 明确不装任何用户扩展。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceExtensionsView {
    pub instance_id: String,
    pub configured: bool,
    pub extension_ids: Option<Vec<String>>,
    pub extensions: Vec<InstanceExtensionItem>,
}

/// 实例覆盖色白名单校验：g1..g8（trim 后）；空串/未知值统一 400 INVALID_REQUEST，
/// message 列出允许值（显式回继承环境色用 null）。与 environment_service::validate_color
/// 同源领域白名单 `domain::env_color::normalize_color`，校验留在服务层。
fn validate_instance_color(raw: &str) -> Result<String, AppError> {
    crate::domain::env_color::normalize_color(raw).ok_or_else(|| {
        AppError::invalid_request(format!(
            "color 必须为 {} 之一（显式继承环境色请用 null），实际: {raw:?}",
            crate::domain::env_color::COLOR_KEYS.join(" / ")
        ))
    })
}

/// 视图拼装纯函数：selection=None 未配置按库默认 enabled；Some(list) 仅列入生效
/// （不受库级 enabled 约束）；system 恒 selected+locked。
fn build_instance_extensions_view(
    instance_id: &str,
    selection: Option<Vec<String>>,
    extensions: &[Extension],
) -> InstanceExtensionsView {
    let configured = selection.is_some();
    let selected_ids: Option<HashSet<&str>> = selection
        .as_ref()
        .map(|ids| ids.iter().map(|id| id.as_str()).collect());
    let items = extensions
        .iter()
        .map(|ext| {
            let locked = ext.extension_type == ExtensionType::System;
            let selected = if locked {
                true
            } else {
                match &selected_ids {
                    Some(set) => set.contains(ext.id.as_str()),
                    None => ext.enabled,
                }
            };
            InstanceExtensionItem {
                id: ext.id.clone(),
                name: ext.name.clone(),
                version: ext.version.clone(),
                manifest_version: ext.manifest_version,
                extension_type: ext.extension_type,
                enabled: ext.enabled,
                status: ext.status,
                configurable: ext.configurable,
                config_docs_url: ext.config_docs_url.clone(),
                selected,
                locked,
            }
        })
        .collect();
    InstanceExtensionsView {
        instance_id: instance_id.to_string(),
        configured,
        extension_ids: selection,
        extensions: items,
    }
}

/// 一轮扩展同步的结果（纯数据；Activity/日志由 launch 调用方按字段落点）
#[derive(Debug, Default)]
struct RuntimeExtensionSync {
    /// 本轮实际装入 Chrome 的映射 `{registry_id: chrome_id}`（写回 DB 供下一轮差集卸载）
    installed: BTreeMap<String, String>,
    /// 成功卸载的 chrome 扩展 id
    uninstalled: Vec<String>,
    /// 单条卸载失败：(chrome_id, error)
    uninstall_failed: Vec<(String, String)>,
    /// Chrome 不支持 Extensions.uninstall 的明确标记
    uninstall_unsupported: Option<String>,
    /// 卸载连接级失败（CDP 不可达/超时）
    uninstall_connection_error: Option<String>,
    /// 单条加载失败：(registry_id, path, error)
    load_failed: Vec<(String, PathBuf, String)>,
    /// 加载连接级失败（CDP 不可达/超时）
    load_connection_error: Option<String>,
}

/// 代理归因观测视图（GET /api/v1/instances/{id}/proxy/stats 的对外契约）：
/// 实例上下文 + 代理运行态 + hosts 命中统计 + 日志尾部 + 证据边界 meta
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyStatsResponse {
    pub instance_id: String,
    pub running: bool,
    pub proxy_port: Option<u16>,
    pub hosts_hits: Vec<HostHitView>,
    pub logs: Vec<ProxyLogEntry>,
    pub meta: ProxyLogMeta,
}

pub struct InstanceService {
    envs: Arc<EnvironmentRepository>,
    instances: Arc<InstanceRepository>,
    chrome: Arc<ChromeLocator>,
    process: Arc<dyn ProcessManager>,
    /// 实例本地正向代理（hosts 注入通道，规则热更新即刻生效）
    proxies: Arc<dyn ProxyManager>,
    /// 代理套组仓储（读绑定套组并编译成代理策略；CRUD 在 ProxySetService，本服务只读）
    proxy_sets: Arc<ProxySetRepository>,
    reconciler: Arc<Reconciler>,
    profiles: Arc<ProfileService>,
    sessions: Arc<SessionService>,
    activity: Arc<Activity>,
    keep_alive: Arc<KeepAliveWatcher>,
    extensions: Arc<ExtensionService>,
    /// 常驻诊断：置 running 后 spawn watcher，不阻塞启动路径
    diagnostics: Arc<DiagnosticsService>,
    /// 扩展运行时配置装配（resolve_for_runtime 入参；读失败按空 map 降级）
    extension_configs: Arc<ExtensionConfigRepository>,
    settings: Arc<SettingsService>,
    paths: AppPaths,
    /// CDP/代理端口分配→落库串行闸门：端口探测（bind 即 drop）+ 唯一性靠 DB 查询，
    /// 并发 create 不串行会两个实例拿到同一端口（败者 409 且 wait_until_ready 可能
    /// 连到胜者 Chrome）。锁覆盖「used_ports 读取 → allocate → ensure_port_ready → insert」。
    cdp_port_lock: tokio::sync::Mutex<()>,
    /// page 控制运行态登记表：实例删除时同步丢弃其 Watched（F-E-16c），
    /// 否则反复建/删实例会让 PageService 的登记表缓慢累积（含 4096 容量
    /// 事件通道与命令锁）。main 里 page 先于本服务构造，无 Arc 循环。
    page: Arc<PageService>,
    /// 启动代次所有权：在途 launch 只对自己那一代负责（见 LaunchOwnership）
    launch: LaunchOwnership,
}

/// 启动代次所有权：stop/restart/delete 后仍在途的旧 launch 不得覆盖新代状态、
/// 不得关新代代理、不得发新代事件，只能回收自己 spawn 的 pid（否则孤儿 Chrome
/// 与新代共用同一 profile_dir，Cookies SQLite 撕裂）。纯内存（进程生命周期内有效），
/// 应用重启后的遗留 starting 行由 reconciler 兜底。
///
/// 单锁设计：current（当前启动代次）与 proxy_owner（代理归属代次）同一临界区，
/// 让「检查代次 + 同步写库」与「代次失效 / 新代接管」互斥（见 if_current）。
#[derive(Default)]
pub(crate) struct LaunchOwnership {
    next: AtomicU64,
    state: Mutex<LaunchOwnershipState>,
}

#[derive(Default)]
struct LaunchOwnershipState {
    /// 每实例当前启动代次；缺失 = 无在途启动或已被 stop / delete 失效
    current: HashMap<String, u64>,
    /// 最近一次接管实例代理的代次：只有它有权 shutdown 该实例代理。
    /// 新代 claim 之后旧代取不到 shutdown 权，防旧代收尾掐断新代刚起的端口
    proxy_owner: HashMap<String, u64>,
}

/// 启动失败收尾的结果（launch_abort 返回值，供行为测试断言与日志分流）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaunchAbort {
    /// 收尾时是否仍是当前代次（false = 旧代：不碰行、不发事件）
    pub current: bool,
    /// 是否由本次收尾把行从 starting CAS 成 error
    pub marked_error: bool,
}

impl LaunchOwnership {
    fn lock(&self) -> std::sync::MutexGuard<'_, LaunchOwnershipState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 开启新一代启动并返回代次 token（同时令上一代失主）
    fn begin(&self, id: &str) -> u64 {
        let gen = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.lock().current.insert(id.to_string(), gen);
        gen
    }

    /// 令在途启动失主。不动 proxy_owner：旧代收尾时仍要靠它判断自己是否还是
    /// 代理主人（在途的 proxies.start 可能在 stop 的 shutdown 之后才 bind 成功）
    fn invalidate(&self, id: &str) {
        self.lock().current.remove(id);
    }

    fn is_current(&self, id: &str, gen: u64) -> bool {
        self.lock().current.get(id) == Some(&gen)
    }

    /// 检查并接管实例代理（proxies.start 之前调用）：仍持有启动权才把代理归属
    /// 记到本代。接管先于 start 落定，旧代收尾时便拿不到 shutdown 权
    fn claim_proxy(&self, id: &str, gen: u64) -> bool {
        let mut st = self.lock();
        if st.current.get(id) != Some(&gen) {
            return false;
        }
        st.proxy_owner.insert(id.to_string(), gen);
        true
    }

    /// 起代理失败时回滚归属（仅当仍归本代）
    fn release_proxy(&self, id: &str, gen: u64) {
        let mut st = self.lock();
        if st.proxy_owner.get(id) == Some(&gen) {
            st.proxy_owner.remove(id);
        }
    }

    /// 原子取走 shutdown 权：仅当代理仍归本代才返回 true 并摘除归属。
    /// 新代一旦 claim 过，旧代在此拿不到权限，也就关不掉新代代理
    fn take_proxy(&self, id: &str, gen: u64) -> bool {
        let mut st = self.lock();
        if st.proxy_owner.get(id) == Some(&gen) {
            st.proxy_owner.remove(id);
            true
        } else {
            false
        }
    }

    /// 代理归属查询（单测断言用）
    #[cfg_attr(not(test), allow(dead_code))]
    fn owns_proxy(&self, id: &str, gen: u64) -> bool {
        self.lock().proxy_owner.get(id) == Some(&gen)
    }

    /// 在同一临界区内执行同步动作（仅当仍是当前代次）：使「检查代次」与「写库 /
    /// 置状态」原子，堵住「检查通过 → 并发 stop/start → 旧代写库」的 ABA 窗口。
    /// 闭包内不得再进本结构（同一把锁会自锁）
    fn if_current<T>(&self, id: &str, gen: u64, f: impl FnOnce() -> T) -> Option<T> {
        let st = self.lock();
        if st.current.get(id) != Some(&gen) {
            return None;
        }
        Some(f())
    }
}

/// 启动代次失主（启动过程中被 stop / delete / 新代 start 顶掉）的统一错误：
/// 对调用方表现为「启动被停止」，与旧实现 spawn 后复查分支的错误码一致
fn launch_lost_error(id: &str) -> AppError {
    AppError::conflict(
        "INSTANCE_NOT_RUNNING",
        format!("实例 {id} 在启动过程中已被停止"),
    )
}

/// hosts 热更新结果：`updated` = 规则表已替换的存活实例；`skipped` = 存活但没有代理的实例
/// （启动时环境没有 hosts），非空时代表新规则对它们不生效、需重启——调用方应让使用者看到
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HostsRuntimeUpdate {
    pub updated: Vec<String>,
    pub skipped: Vec<String>,
}

/// 代理套组热推的生效态（绑定/解绑与套组保存共用；REST `proxySetApplied` / MCP 同名字段 /
/// CLI、GUI 文案分流都以它为准）。映射分两层生效：明文 HTTP 在代理层（实例代理在跑才推得动），
/// HTTPS 在页面层（CDP Fetch，实例 Running 即可下发）；上游只在代理层。本枚举回答
/// 「本次对运行中的 Chrome 生效了多少」——`Applied` 之外的态都代表「有部分或全部没生效」，
/// 必须让使用者看见——否则三条入口都会把运行中实例报成「已热更新」
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyPolicyPush {
    /// 全部生效：代理在跑，maps（明文 HTTP）+ 实例级上游已热推，HTTPS 的 maps 已下发页面层
    /// （新连接 / 新请求生效，在途连接不重连）；解绑 / 空套组两层本就无事可做，同此态
    Applied,
    /// 实例运行中但代理未运行（启动时无 hosts 且未绑定套组，Chrome 不带 --proxy-server）：
    /// HTTPS 的 maps 已经页面层生效；明文 HTTP 的 maps 与套组级上游 restart 后才生效
    HttpsOnly,
    /// 本次对运行中的 Chrome 不生效：代理未运行，页面层也无可下发的（套组只有上游）或
    /// 下发失败——restart 后两层都生效
    NeedsRestart,
    /// 实例未运行：下次 start 生效（启动时代理层与页面层都按绑定现编译）
    NotRunning,
}

/// 生效态判定（纯函数）。代理层推成功（= 代理在跑）即全部生效——页面层即使下发失败也不
/// 降级（拍板：CDP 降级不进 PATCH 响应，只记 Activity warn，代理层结果不回滚）。代理未运行
/// 时只看页面层：套组含 maps 且下发成功 = 只剩明文 HTTP 待 restart；套组还有只有代理层能
/// 交付的部分（上游，或下发失败的 maps）= 需 restart；解绑 / 空套组两层都无事可做 = 已生效
/// （拍板：不按「代理未跑 → https-only」字面套用——对一次解绑说「https 已生效」是误导）
pub fn classify_proxy_push(
    ins_alive: bool,
    proxy_pushed: bool,
    set: Option<&CompiledSet>,
    page_pushed: bool,
) -> ProxyPolicyPush {
    if !ins_alive {
        ProxyPolicyPush::NotRunning
    } else if proxy_pushed || set.is_none_or(|s| s.is_empty()) {
        ProxyPolicyPush::Applied
    } else if set.is_some_and(set_has_maps) && page_pushed {
        ProxyPolicyPush::HttpsOnly
    } else {
        ProxyPolicyPush::NeedsRestart
    }
}

/// CDP `-32001 Session with given id not found`：该 session 在 Chrome 侧已不存在（target 已关闭 /
/// 已 detach），对它下发失败只说明这个会话没了，不代表其余会话没收到（见 push_page_maps）
fn is_dead_session_error(e: &AppError) -> bool {
    e.to_string().contains("-32001")
}

/// 套组含生效的 maps（页面层唯一关心的部分：上游不经页面层）
fn set_has_maps(s: &CompiledSet) -> bool {
    !s.local_maps.is_empty() || !s.remote_maps.is_empty()
}

/// 套组保存后批量热推的汇总（= `PUT /proxy-sets` / MCP `save_proxy_set` 响应的
/// `appliedTo` / `httpsOnly` / `needsRestart`）；三者互斥，未运行的不在任何一桶
#[derive(Debug, Default)]
pub struct ProxyPolicyUpdate {
    /// 全部生效的实例 id（代理在跑，两层都已推）
    pub applied_to: Vec<String>,
    /// HTTPS 已生效、明文 HTTP 与套组级上游 restart 后才生效的实例 id（代理未运行）
    pub https_only: Vec<String>,
    /// 本次不生效、restart 后才生效的实例 id（代理未运行且页面层无可下发 / 下发失败）
    pub needs_restart: Vec<String>,
}

impl InstanceService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        envs: Arc<EnvironmentRepository>,
        instances: Arc<InstanceRepository>,
        chrome: Arc<ChromeLocator>,
        process: Arc<dyn ProcessManager>,
        proxies: Arc<dyn ProxyManager>,
        proxy_sets: Arc<ProxySetRepository>,
        reconciler: Arc<Reconciler>,
        profiles: Arc<ProfileService>,
        sessions: Arc<SessionService>,
        activity: Arc<Activity>,
        keep_alive: Arc<KeepAliveWatcher>,
        extensions: Arc<ExtensionService>,
        diagnostics: Arc<DiagnosticsService>,
        extension_configs: Arc<ExtensionConfigRepository>,
        settings: Arc<SettingsService>,
        paths: AppPaths,
        page: Arc<PageService>,
    ) -> Self {
        InstanceService {
            envs,
            instances,
            chrome,
            process,
            proxies,
            proxy_sets,
            reconciler,
            profiles,
            sessions,
            activity,
            keep_alive,
            extensions,
            diagnostics,
            extension_configs,
            settings,
            paths,
            cdp_port_lock: tokio::sync::Mutex::new(()),
            page,
            launch: LaunchOwnership::default(),
        }
    }

    /// 开启新一代启动并返回代次 token：start / create 在拿到启动权
    /// （mark_starting 成功）之后调用，旧代（若有）随即失主
    fn begin_launch(&self, id: &str) -> u64 {
        self.launch.begin(id)
    }

    /// 令在途启动失主：stop / stop_all_for_env / delete 决定停止或删除后立即调用，
    /// 不等待旧 launch 结束（旧代随后在每个检查点自行退出并回收自身资源）
    fn invalidate_launch(&self, id: &str) {
        self.launch.invalidate(id);
    }

    fn is_current_launch(&self, id: &str, gen: u64) -> bool {
        self.launch.is_current(id, gen)
    }

    /// 代次守卫写（同步结果）：仍持有启动权才在同一临界区执行闭包并返回 Some；
    /// 失主返回 None（调用方决定如何收尾）
    fn write_if_current<T>(&self, id: &str, gen: u64, f: impl FnOnce() -> T) -> Option<T> {
        self.launch.if_current(id, gen, f)
    }

    /// 代次守卫写（失败语义）：同 write_if_current，失主按「启动被停止」冲突错误返回
    fn write_launch<T>(
        &self,
        id: &str,
        gen: u64,
        f: impl FnOnce() -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        self.write_if_current(id, gen, f)
            .unwrap_or_else(|| Err(launch_lost_error(id)))
    }

    /// 代次守卫检查点：仍持有启动权且行未被别的路径推向非存活态 → Ok；否则按失主收尾：
    /// 不写行、不发事件，只回收自己 spawn 的 pid（若有）与仍归本代的代理。
    /// 行允许 starting / running 两态：reconciler 的 starting 超时兜底可能已补置 running，
    /// 那不算失主（实例确实活着）
    async fn check_current(&self, id: &str, gen: u64, pid: Option<u32>) -> Result<(), AppError> {
        let owned = self.launch.is_current(id, gen)
            && matches!(
                self.instances.get(id),
                Ok(row)
                    if matches!(
                        row.status,
                        InstanceStatus::Starting | InstanceStatus::Running
                    )
            );
        if owned {
            return Ok(());
        }
        Err(self
            .fail_launch(id, gen, pid, launch_lost_error(id))
            .await)
    }

    /// 启动失败收尾（所有 launch 失败分支的唯一出口）：把原错误送回调用方之前完成
    /// 「置 error（仅当前代次）+ 回收自己 spawn 的 pid + 回收仍归本代的代理」
    async fn fail_launch(
        &self,
        id: &str,
        gen: u64,
        pid: Option<u32>,
        reason: AppError,
    ) -> AppError {
        let out = launch_abort(
            &self.instances,
            self.process.as_ref(),
            self.proxies.as_ref(),
            &self.launch,
            id,
            gen,
            pid,
        )
        .await;
        if out.current {
            tracing::warn!("[instance] 启动失败 {id}: {} {}", reason.code(), reason);
        } else {
            // 旧代已失主：失败原因只留日志，不记 error 级事件误导排查（行属于新代 / 用户 stopped）
            tracing::info!(
                "[instance] 启动代次已失主（{id} gen={gen}），只回收自身资源: {} {}",
                reason.code(),
                reason
            );
        }
        if out.marked_error {
            self.activity.record(
                "error",
                "instance-error",
                None,
                Some(id),
                &format!("{}: {}", reason.code(), reason),
            );
        }
        reason
    }

    /// 创建并启动 Instance。创建非幂等：每调用一次新增一个 Instance。
    /// name 可选（校验见 domain::normalize_name）；同环境内唯一，
    /// 先查后插预检 + DB 唯一索引兜底双路径。
    pub async fn create(&self, env_id: &str, name: Option<&str>) -> Result<Instance, AppError> {
        let env = self.envs.get(env_id)?;
        let name = instance_domain::normalize_name(name)?;
        if let Some(n) = &name {
            if self.instances.name_exists(env_id, n)? {
                return Err(AppError::conflict(
                    "INSTANCE_NAME_CONFLICT",
                    format!("实例名 {n} 在环境 {} 内已存在", env.name),
                ));
            }
        }

        // 1. 实例独立 profile 目录 + 登录态克隆（端口分配前——不占端口串行锁）。
        //    未配置/未就绪/降级 → None，实例照常创建。
        //    克隆前等母本上的在途固化（capture/reset/promote 的文件复制）完成，而不是 try_lock
        //    立即降级成空登录态；带 60s 上限兜底（gate 卡死时不能让「实例永远能创建」失效），
        //    超时则走 clone_for_instance 原有 try_lock 降级并留痕
        let id = format!("ins_{}", Uuid::new_v4());
        if tokio::time::timeout(LOGIN_CLONE_WAIT, self.profiles.wait_idle()).await.is_err() {
            tracing::warn!("[clone] 母本固化长时间未结束，实例 {id} 不再等待（克隆按 try_lock 降级）");
            self.activity.record(
                "warn",
                "login-clone-degraded",
                Some(env_id),
                Some(&id),
                "等待母本在途固化超时（60s），登录态克隆可能降级为空登录态",
            );
        }
        let login_profile_id = self.profiles.clone_for_instance(env_id, &id)?;
        let profile_dir = self.paths.instance_profile(env_id, &id);
        std::fs::create_dir_all(&profile_dir)?;

        // 2. 端口分配 → 端口预检 → 落库 全临界区持 cdp_port_lock 串行（并发 create 不会
        //    拿到同一 CDP/代理端口）。DB 唯一冲突（含窗口外写入）有限次重分配重试。
        let mut cdp_retries = 0u8;
        let draft = loop {
            let _port_guard = self.cdp_port_lock.lock().await;
            // 分配 ID 与 CDP 端口；代理端口同步分配（两段端口区间独立，重启复用）
            let used = self.instances.used_ports()?;
            let port = port_allocator::allocate(port_allocator::START_PORT, &used).await?;
            let mut used_proxy = self.instances.used_proxy_ports()?;
            // 回环上游的端口（全局 + 各实例套组级）不能分给实例代理（未命中流量会连回它形成回环）
            used_proxy.extend(self.proxies.reserved_ports());
            let proxy_port =
                port_allocator::allocate(port_allocator::PROXY_START_PORT, &used_proxy).await?;

            // 3. 先落 starting 审计记录，后续步骤失败可见
            let now = chrono::Utc::now().timestamp_millis();
            let mut draft = Instance {
                id: id.clone(),
                name: name.clone(),
                environment_id: env.id.clone(),
                login_profile_id: login_profile_id.clone(),
                profile_dir: profile_dir.to_string_lossy().to_string(),
                pid: None,
                cdp_port: Some(port),
                proxy_port: Some(proxy_port),
                color: None,
                proxy_set_id: None,
                status: InstanceStatus::Starting,
                host_rules: None,
                browser_version: None,
                started_at: None,
                stopped_at: None,
                created_at: now,
                updated_at: now,
            };
            // 3.5 落库前的端口预检（与 start 路径同构）：CDP 端口被外部进程占用 → 重分配
            //     （见 ensure_port_ready）；代理端口被占 / 与回环上游冲突 → 重分配。注意重分配
            //     分支调 update_runtime/set_cdp_port 对未插入的行是 no-op（UPDATE 匹配 0 行
            //     不报错），新端口靠 `&mut draft` 带回，随后的 insert 用新值
            if let Err(e) = self.ensure_port_ready(&mut draft).await {
                // 行未插入：没有任何实例行引用步骤 1 已落盘的 profile 克隆——回滚目录，避免孤儿
                //（含复制的登录态，可达数十 MB；prune 逻辑按 instances 表扫描，不会清它）
                let _ = std::fs::remove_dir_all(&profile_dir);
                return Err(e);
            }
            match self.instances.insert(&draft) {
                Ok(()) => {
                    self.emit("instance-created", &id);
                    break draft;
                }
                Err(e) if is_cdp_port_unique_violation(&e) && cdp_retries < 3 => {
                    cdp_retries += 1;
                    tracing::warn!(
                        "[create] 实例 {id} 落库撞 CDP 端口唯一约束（第 {cdp_retries} 次），重分配端口重试: {e}"
                    );
                    continue;
                }
                Err(e) => {
                    // 兜底：并发创建同名实例漏过预检窗口时由 DB 唯一索引拦下，
                    // 统一映射 409；FK 冲突按 extended_code 区分（环境被并发删除 → 404）
                    // 行未插入：与上方 ensure_port_ready 失败分支对齐回滚步骤 1 已落盘的 profile 克隆，
                    // 否则含登录态（Cookie / localStorage token）的目录永久残留且用户不可见
                    let _ = std::fs::remove_dir_all(&profile_dir);
                    return Err(map_insert_unique_violation(e, &draft.name, env_id, &self.envs));
                }
            }
        };

        // 4. 公共启动流程（内核 → hosts → spawn → CDP）
        let gen = self.begin_launch(&id);
        let running = self.launch_and_wait(&env, &draft, gen).await?;
        if self.is_current_launch(&running.id, gen)
            && self.keep_alive_enabled(&running.environment_id)
        {
            self.keep_alive.register(&running.id);
        }
        Ok(running)
    }

    /// 启动完成后决定是否注册 keepAlive 监控：重读环境当前值而不是启动开始时的快照——
    /// launch 可能耗时数十秒，期间用户可能已关闭开关（关闭会对全部实例 cancel，此时本实例
    /// 尚未注册、cancel 为 no-op，若仍按快照注册就会出现「开关已关却被拉起」）
    fn keep_alive_enabled(&self, env_id: &str) -> bool {
        self.envs.get(env_id).map(|e| e.keep_alive).unwrap_or(false)
    }

    /// start 前的端口预检：被占时先尝试清理本实例残留进程/代理并等待释放（Chrome 退出、
    /// listener drop 都是异步），仍被外部进程占用才报 409。
    async fn ensure_port_ready(&self, ins: &mut Instance) -> Result<(), AppError> {
        let port = ins
            .cdp_port
            .ok_or_else(|| AppError::internal("实例缺少 CDP 端口"))?;
        if !port_allocator::is_free(port).await {
            // 可能是本实例旧进程未退透：终止并等待端口释放（≤3s）
            let mut own_pid_alive = false;
            if let Some(pid) = ins.pid {
                if self
                    .process
                    .is_alive(pid, std::path::Path::new(&ins.profile_dir))?
                {
                    tracing::info!("[start] 端口 {port} 被本实例旧进程占用，先终止: pid={pid}");
                    self.process.terminate(pid)?;
                }
            }
            // 等待释放只对「本实例有旧进程」有意义（start 路径）；create 路径的 draft 尚无 pid，
            // 被占即外部进程抢占，不必空等 3s
            let mut free = false;
            if ins.pid.is_some() {
                for _ in 0..30 {
                    if port_allocator::is_free(port).await {
                        free = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                if let Some(pid) = ins.pid {
                    own_pid_alive = self
                        .process
                        .is_alive(pid, std::path::Path::new(&ins.profile_dir))
                        .unwrap_or(false);
                }
            }
            if !free {
                // 本实例旧进程仍存活：不得换端口再起第二个 Chrome 共用同一 profile
                if own_pid_alive {
                    return Err(AppError::conflict(
                        "CDP_PORT_UNAVAILABLE",
                        format!("端口 {port} 被本实例旧进程占用且未退出，无法启动实例 {}", ins.id),
                    ));
                }
                // 被外部进程 / 并发 create 抢占：重分配并持久化（端口是内部实现细节，
                // 与 proxy_port 对齐；否则该实例永久 409 无改端口入口）
                let fresh = reassign_cdp_port(
                    &self.instances,
                    ins,
                    port,
                    port_allocator::START_PORT,
                )
                .await?;
                tracing::info!(
                    "[start] CDP 端口 {port} 被占用，实例 {} 改用 {fresh}",
                    ins.id
                );
            }
        }
        // 代理端口预检同构：本实例上一代代理可能仍在注册表（stop 后残留），
        // 先 shutdown 再等；被外部进程占用 → 409 PROXY_PORT_UNAVAILABLE。
        // 无代理端口的实例（旧库存量行）跳过
        if let Some(proxy_port) = ins.proxy_port {
            // 与回环上游端口相同：Chrome 的流量会连回自己，换端口（端口是内部实现，可变）
            let reserved = self.proxies.reserved_ports();
            let mut taken = reserved.contains(&proxy_port);
            if !taken && !port_allocator::is_free(proxy_port).await {
                // 可能是本实例旧代理未退透：先停再等释放
                if self.proxies.is_running(&ins.id) {
                    tracing::info!(
                        "[start] 代理端口 {proxy_port} 被本实例旧代理占用，先关闭: ins={}",
                        ins.id
                    );
                    self.proxies.shutdown(&ins.id).await;
                }
                for _ in 0..30 {
                    if port_allocator::is_free(proxy_port).await {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                taken = !port_allocator::is_free(proxy_port).await;
            }
            if taken {
                // 被外部进程占用 / 并发 create 撞号 / 与上游冲突：重分配并落库，而不是让实例
                // 永久 409（proxy_port 对用户不可见，没有"必须保留"的理由）
                let reason = if reserved.contains(&proxy_port) { "与上游代理端口冲突" } else { "被占用" };
                let mut used = self.instances.used_proxy_ports()?;
                used.insert(proxy_port); // 被占的旧代理端口未必登记在表里（外部进程），显式排除，否则 allocate 可能把它原样分回
                used.extend(reserved);
                let fresh = port_allocator::allocate(port_allocator::PROXY_START_PORT, &used).await?;
                tracing::info!(
                    "[start] 代理端口 {proxy_port} {reason}，实例 {} 改用 {fresh}",
                    ins.id
                );
                // create 路径在 insert 之前调用：行尚未插入时 UPDATE 匹配 0 行、不报错（no-op），
                // 新端口靠 `&mut ins` 带回给随后的 insert；start 路径行已存在则正常落库
                self.instances.update_runtime(
                    &ins.id,
                    RuntimeUpdate {
                        proxy_port: Some(fresh),
                        ..Default::default()
                    },
                )?;
                ins.proxy_port = Some(fresh);
            }
        }
        Ok(())
    }

    /// 启动已停止/失败实例：按原配置重新拉起，hosts 现拉最新。
    pub async fn start(&self, id: &str) -> Result<Instance, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        match ins.status {
            InstanceStatus::Stopped | InstanceStatus::Error | InstanceStatus::Created => {}
            _ => {
                // 进程退出回调可能有毫秒级延迟：进程确实已死则视同已停，继续 start
                let alive = ins
                    .pid
                    .map(|p| {
                        self.process
                            .is_alive(p, std::path::Path::new(&ins.profile_dir))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if alive {
                    return Err(AppError::conflict(
                        "INSTANCE_ALREADY_RUNNING",
                        format!("实例 {id} 已在运行"),
                    ));
                }
            }
        }

        let mut ins = ins;
        {
            // 与 create 的端口分配共用串行闸门：start 路径重分配 CDP/代理端口与并发 create
            // 选端口不能交错（否则两者可选中同一 fresh 端口）
            let _port_guard = self.cdp_port_lock.lock().await;
            self.ensure_port_ready(&mut ins).await?;
        }

        // 0.7.5 存量实例（proxy_port NULL）：首次在代理体系下启动时补分配（schema
        // 注释承诺的「start 时视为无端口重新分配」在此落地）。分配与 create 同源：
        // 排除 DB 已登记端口 + 回环上游端口 + 本机可绑定。不补则带 hosts 的环境必 500
        if ins.proxy_port.is_none() {
            let mut used_proxy = self.instances.used_proxy_ports()?;
            used_proxy.extend(self.proxies.reserved_ports());
            let port =
                port_allocator::allocate(port_allocator::PROXY_START_PORT, &used_proxy).await?;
            self.instances.update_runtime(
                id,
                RuntimeUpdate {
                    proxy_port: Some(port),
                    ..Default::default()
                },
            )?;
            ins.proxy_port = Some(port);
        }

        let env = self.envs.get(&ins.environment_id)?;
        // 清残留 pid + 标 starting（pid 必须显式置 NULL，见 mark_starting 注释）。
        // CAS：只有非存活态能进入 starting——用户 start 与 keepAlive 自动恢复同时通过上方
        // 门卫时，只有一方拿到启动权（另一方 409），防双 spawn 同一 profile
        if !self.instances.mark_starting(id)? {
            let fresh = self.instances.get(id)?;
            return Err(AppError::conflict(
                "INSTANCE_ALREADY_RUNNING",
                if fresh.status == InstanceStatus::Starting {
                    format!("实例 {id} 启动流程进行中，稍后重试")
                } else {
                    format!("实例 {id} 已在运行")
                },
            ));
        }

        // 启动权已到手：开新一代 token（旧代若有随即失主），launch 全程只对本代负责
        let gen = self.begin_launch(id);
        let running = self.launch_and_wait(&env, &ins, gen).await?;
        // 收尾守卫：launch 返回前后 stop 可能已 cancel 掉 keepAlive——不得把已停实例重新登记
        // 进监控（monitor 看到未 cancel 的 stopped 实例会把它当崩溃自动拉起）
        if self.is_current_launch(&running.id, gen)
            && self.keep_alive_enabled(&running.environment_id)
        {
            // start 路径统一注册监控（restart / 手动 start / 熔断后再 start）；keepAlive monitor
            // 内部重启时 register 命中已存在 entry 为 no-op，熔断计数得以保留
            self.keep_alive.register(&running.id);
        }
        Ok(running)
    }

    /// 确保实例处于运行中：已运行直接返回；启动中等待 CDP 就绪；停止/失败态自动拉起。
    /// 并发调用依赖 start 的 CAS（mark_starting）：只有一个请求真正 spawn，竞争失败方
    /// 收到 409 INSTANCE_ALREADY_RUNNING 后回退重查并等待同一个启动流程完成。
    pub async fn ensure_running(&self, id: &str) -> Result<Instance, AppError> {
        ensure_running_with(
            self,
            id,
            ENSURE_RUNNING_POLL_INTERVAL,
            ENSURE_RUNNING_TIMEOUT,
        )
        .await
    }

    /// 公共启动流程：内核定位 → hosts 解析注入 → spawn → 等 CDP。
    /// 调用方保证实例记录已存在（starting 状态）且已通过 [Self::begin_launch] 拿到代次
    /// token；本方法全程受代次守卫：失主（stop / delete / 新代 start）后不写行、不发事件、
    /// 不关新代代理，只回收自己 spawn 的 pid。失败路径统一经 [Self::fail_launch] 置 error
    /// （仅当前代次）并把原因落到日志与 Activity（`instance-error`，error 级，`CODE: message`）。
    async fn launch_and_wait(
        &self,
        env: &Environment,
        ins: &Instance,
        gen: u64,
    ) -> Result<Instance, AppError> {
        // 等在途登录态保存完成：stop 返回后 watcher 的 promote 可能仍在
        // 异步复制本实例 profile → 母本，此时 spawn 同一 profile_dir 的新 Chrome 会撕裂母本；
        // 放在内核定位 / hosts 解析之前——那两步最长可达 30s，白等期间 promote 早已完成
        self.sessions.wait_idle().await;
        self.profiles.wait_idle().await;

        // 代次检查点 1：上面两段等待（秒级到十秒级）期间可能已被 stop / restart
        self.check_current(&ins.id, gen, None).await?;

        // 0. 内核定位最先做：Chrome 未安装 / 路径无效时不必先等 hosts 拉取（最长 30s）
        let executable = match self.chrome.locate() {
            Ok(path) => path,
            Err(e) => return Err(self.fail_launch(&ins.id, gen, None, e).await),
        };

        // 1. hosts 解析（在 spawn 之前）：strict（默认）失败即失败，不起"缺环境"的实例；
        //    fallback-cache 时可用实例 DB 的 host_rules 快照降级（见 fallback_snapshot_for）
        let resolved_hosts = hosts::resolver::resolve(&env.hosts_source()).await;
        // 代次检查点 2：hosts 解析是长 await（远程源最长 30s），期间可能被 stop / restart
        self.check_current(&ins.id, gen, None).await?;
        let rules = match resolved_hosts {
            Ok(r) => r,
            Err(e) => {
                let policy = self
                    .settings
                    .get()
                    .map(|v| HostsStartupPolicy::from_db(&v.hosts_startup_policy))
                    .unwrap_or_default();
                if let Some(snapshot_rules) =
                    fallback_snapshot_for(policy, ins.host_rules.as_deref())
                {
                    // 原错误 message 在 resolver 已脱敏（URL query 不落库/不回显）
                    let summary = format!("{}: {e}", e.code());
                    tracing::warn!(
                        "[hosts] 实例 {} 启动时 hosts 解析失败（{summary}），按 fallback-cache 策略改用实例快照（{} 条）",
                        ins.id,
                        snapshot_rules.len()
                    );
                    self.activity.record(
                        "warn",
                        "hosts-fallback-used",
                        Some(env.id.as_str()),
                        Some(ins.id.as_str()),
                        &format!(
                            "hosts 解析失败（{summary}），按 fallback-cache 策略使用实例快照（{} 条映射）",
                            snapshot_rules.len()
                        ),
                    );
                    Some(snapshot_rules)
                } else {
                    return Err(self.fail_launch(&ins.id, gen, None, e).await);
                }
            }
        };
        if let Some(rules) = &rules {
            // 代次守卫写：失主时既不写快照也不发事件，只收尾退出
            if let Err(e) = self.write_launch(&ins.id, gen, || {
                self.instances.update_runtime(
                    &ins.id,
                    RuntimeUpdate {
                        host_rules: Some(rules.to_snapshot_json()),
                        ..Default::default()
                    },
                )
            }) {
                return Err(self.fail_launch(&ins.id, gen, None, e).await);
            }
            if self.is_current_launch(&ins.id, gen) {
                self.emit_with(
                    "hosts-resolved",
                    &ins.id,
                    &format!("{} 条映射", rules.len()),
                );
            }
        }
        // 实例绑定的代理套组：读 → 编译（规则非法不阻断启动——落库前已校验过，损坏只可能
        // 是外部改库；按「无套组」降级并 warn，与「套组不存在按空处理」同口径）
        let bound_set = self.resolve_bound_proxy_set(ins);
        // 代理是否必须起：有 hosts ‖ 有生效 maps ‖ 有套组级上游。三者皆无时完全维持现状
        // （不启代理、Chrome 不带 --proxy-server）
        let proxy_needed =
            rules.is_some() || bound_set.as_ref().is_some_and(|s| !s.is_empty());
        if proxy_needed {
            // 端口在创建时已定，这里只 bind；bind 失败即失败（不起「缺 hosts」的实例，
            // 与 hosts 解析失败同纪律）。先于 spawn：Chrome 带 --proxy-server 启动，代理必须已在监听
            let Some(proxy_port) = ins.proxy_port else {
                let e = AppError::internal(format!("实例 {} 需要代理但缺少代理端口", ins.id));
                return Err(self.fail_launch(&ins.id, gen, None, e).await);
            };
            // 套组级上游：URL 串 → Upstream（缺省端口/合法性由 parse_upstream 兜底）
            let upstream = match bound_set.as_ref().and_then(|s| s.upstream_url.as_deref()) {
                None => None,
                Some(raw) => match crate::infrastructure::proxy::parse_upstream(raw) {
                    Ok(u) => u,
                    Err(m) => {
                        let e = AppError::business(400, "UPSTREAM_PROXY_INVALID", m);
                        return Err(self.fail_launch(&ins.id, gen, None, e).await);
                    }
                },
            };
            let config = InstanceProxyConfig {
                hosts: rules.clone().unwrap_or_default(),
                local_maps: bound_set.as_ref().map(|s| s.local_maps.clone()).unwrap_or_default(),
                remote_maps: bound_set.as_ref().map(|s| s.remote_maps.clone()).unwrap_or_default(),
                upstream,
            };
            // 代理接管先于 start 落定：新代一旦 claim，仍可能在途的旧代收尾时拿不到
            // shutdown 权，不会把新代刚起的端口关掉
            if !self.launch.claim_proxy(&ins.id, gen) {
                return Err(self
                    .fail_launch(&ins.id, gen, None, launch_lost_error(&ins.id))
                    .await);
            }
            if let Err(e) = self.proxies.start(&ins.id, proxy_port, config).await {
                // 起代理失败：归还归属（仅当仍归本代），随后统一失败收尾
                self.launch.release_proxy(&ins.id, gen);
                return Err(self.fail_launch(&ins.id, gen, None, e).await);
            }
            // 代次检查点 3：proxies.start 是 await——期间被 stop / restart 时，旧代
            // 在途 start 可能晚于 stop 的 shutdown 才 bind 成功，必须在此回收（尾行由
            // fail_launch 的 take_proxy 判定是否仍归本代）
            self.check_current(&ins.id, gen, None).await?;
        }
        // 3. 启动参数：hosts 注入改走本地代理（LaunchSpec.proxy_port），此处只剩
        //    startupArgs + 扩展调试开关。环境辨识由下方身份段统一装配：
        //    主题色（环境色，可经 instanceThemeColor 关）/ profile 名+头像 /
        //    Windows 色标 ICO+开始菜单快捷方式 / 老会话恢复
        let mut extra_args: Vec<String> = Vec::new();
        if let Some(args) = &env.startup_args {
            extra_args.extend(args.split_whitespace().map(str::to_string));
        }

        // 扩展加载：System（物化管道注入运行时配置）+ enabled 用户扩展，统一由
        // ExtensionService 解析为目录列表；加载改在 CDP 就绪后经
        // Extensions.loadUnpacked 逐个进行（见步骤 5b），这里只开调试开关。
        // 全部不可用时不开开关、不发命令，不阻断启动。
        // 配置查表失败 → 空 map 降级（扩展照常加载，仅无 per-env 配置）
        let chrome_index = self
            .instances
            .list_by_env(&env.id)?
            .iter()
            .position(|i| i.id == ins.id)
            .map(|p| p + 1)
            .unwrap_or(0);
        // Profile 显示名（best-effort：失败仅告警，品牌是体验项不是启动前提）。
        // 与 environment-label 角标/标题前缀文本同源（Profile 名只在不改装 Chrome 的
        // 前提下多一处显示环境名的地方；窗口级区分主要靠标题前缀）
        let display_name = format!("{} · Chrome #{}", env.name, chrome_index);
        // 实例有效身份色：实例覆盖色 > 环境色 > 环境 id 哈希（主题色 / 头像索引 /
        // 色标图标同源；页面角标由 extension_service 用同一纯函数取色）
        let env_rgb = crate::domain::env_color::rgb_for_instance(
            &env.id,
            env.color.as_deref(),
            ins.color.as_deref(),
        );
        let avatar_index = crate::domain::env_color::avatar_index_for_instance(
            &env.id,
            env.color.as_deref(),
            ins.color.as_deref(),
        );
        // instanceThemeColor 设置：off 时不追加强制主题参数、不写 theme prefs（名字/头像照旧）
        let theme_on = self.settings.instance_theme_color_enabled().unwrap_or(true);
        let theme_rgb = theme_on.then_some(env_rgb);
        if let Err(e) = branding::apply(
            PathBuf::from(&ins.profile_dir).as_path(),
            &display_name,
            avatar_index,
            theme_rgb,
        ) {
            tracing::warn!("[branding] 实例 {} Profile 辨识信息写入失败（忽略）: {e}", ins.id);
        }
        // 老 profile 判定：有历史/登录态/会话文件 → 恢复上次会话且不再 CDP 强开起始页
        let restore_session = crate::infrastructure::profile::profile_has_prior_session(
            std::path::Path::new(&ins.profile_dir),
        );

        // Windows 任务栏辨识（cfg(windows)）：色标 ICO + 开始菜单快捷方式（含 AppUserModelID）
        #[cfg(target_os = "windows")]
        let win_icon = platform::shortcut_win::prepare_instance_shortcut(
            &self.paths.root,
            &ins.id,
            &display_name,
            env_rgb,
        );

        let ext_configs = self
            .extension_configs
            .resolve_map_for_env(&env.id)
            .unwrap_or_else(|e| {
                tracing::warn!("扩展配置读取失败（按空配置继续）: {e}");
                Default::default()
            });
        // 实例级扩展选择：NULL（未配置）= 库默认启用的用户扩展；Some(list)=仅列入生效
        // （不受库级 enabled 约束）；system 扩展恒加载（锁定语义由 select_runtime_extensions 统一给出）
        let extension_selection = match self.instances.extension_selection(&ins.id) {
            Ok(selection) => selection,
            Err(e) => {
                tracing::warn!(
                    "[extensions] 实例 {} 读取扩展选择失败（按未配置处理）: {e}",
                    ins.id
                );
                None
            }
        };
        let resolved_exts = self.extensions.resolve_for_runtime(
            env,
            ins,
            extension_selection.as_deref(),
            chrome_index,
            &ext_configs,
        );
        // 冲突告警：声明 proxy 权限的扩展（ZeroOmega / SwitchyOmega 等）经 chrome.proxy.settings
        // 接管实例代理，优先级高于 --proxy-server——实例的 hosts 注入对它失效、流量按扩展
        // 自己的代理设置走（旧 profile 还会保留 0.7.x 时期在实例内配好的代理模式）。只告警
        // 不拦：用户可能有意让扩展接管；Activity 留痕供排查「hosts 不生效」
        for ext in &resolved_exts {
            if crate::infrastructure::extension::declares_proxy_permission(&ext.path) {
                self.activity.record(
                    "warn",
                    "extension-proxy-conflict",
                    Some(ins.environment_id.as_str()),
                    Some(ins.id.as_str()),
                    &format!("{} 声明了 proxy 权限，将覆盖实例代理（hosts 注入对该实例失效）", ext.path.display()),
                );
            }
        }
        // 上一轮装入 Chrome 的扩展映射：既用于步骤 5b 的差集卸载，也决定是否必须
        // 提前开启扩展调试开关——即使本轮 resolved_exts 为空（例如实例选择设为 [] /
        // 全部禁用），只要上一轮有已装映射就需要在本轮通过 CDP Extensions.uninstall
        // 卸载，新进程同样需要该开关（Chrome 会拒绝未开启时的 Extensions 命令）。
        let previous_installed = match self.instances.installed_chrome_ids(&ins.id) {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!(
                    "[extensions] 实例 {} 读取上一轮扩展映射失败（按空映射处理）: {e}",
                    ins.id
                );
                BTreeMap::new()
            }
        };
        if needs_extension_debugging_flag(&resolved_exts, &previous_installed) {
            // loadUnpacked / uninstall 的前置开关（无此开关 Chrome 拒绝 Extensions 命令）
            extra_args.push("--enable-unsafe-extension-debugging".to_string());
        }

        // 启动页不再走命令行：改在扩展就位后经 CDP 打开（步骤 5c），
        // 否则 content script 类扩展对首屏不生效。失败同样收尾（代理已启动）；
        // 老 profile 走 --restore-last-session，不经 CDP 强开起始页（否则恢复后多开一页）
        let start_url = if restore_session {
            None
        } else {
            match self.settings.resolve_start_url() {
                Ok(u) => Some(u),
                Err(e) => return Err(self.fail_launch(&ins.id, gen, None, e).await),
            }
        };

        let spec = LaunchSpec {
            executable,
            user_data_dir: PathBuf::from(&ins.profile_dir),
            cdp_port: ins.cdp_port.unwrap_or_default(),
            // 无 hosts 且无套组 → 不启代理、Chrome 不带 --proxy-server（按系统设置走）
            proxy_port: if proxy_needed { ins.proxy_port } else { None },
            extra_args,
            theme_rgb,
            restore_session,
        };

        // 清上轮导出残留：export 文件生命周期 = 本轮实例——崩溃场景（无新导出）
        // 不会把上轮 Cookie 当本轮新代提升。放在 spawn 之前：Starting 阶段进程死亡时退出
        // watcher 也会走 promote 判定，此时上轮 stop 留下的 export 必须已不存在
        let stale = self.paths.instance_cookies(&ins.environment_id, &ins.id);
        match std::fs::remove_file(&stale) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                "[session] 清理上轮导出残留失败（忽略）: {} - {e}",
                stale.display()
            ),
        }

        // 代次检查点 4：spawn 之前最后一次确认（之前的 branding / 扩展解析都是同步的，
        // 但预留一步，保证「旧代不得 spawn 第二个 Chrome 共用同一 profile」）
        self.check_current(&ins.id, gen, None).await?;

        // 4. spawn（detached，pid 落库）+ 挂退出监听（事件驱动的退出检测）
        let pid = match self.process.launch(&spec) {
            Ok(pid) => pid,
            Err(e) => return Err(self.fail_launch(&ins.id, gen, None, e).await),
        };
        // Windows：启动后延迟给 Chrome 顶层窗口设色标图标（best-effort，独立线程）
        #[cfg(target_os = "windows")]
        if let Some(ico) = &win_icon {
            platform::shortcut_win::apply_window_icon(pid, ico);
        }
        self.attach_exit_watcher(&ins.id, pid);
        // spawn 后复查（代次守卫）：spawn 之前（starting 且无 pid 的窗口）或 spawn 期间被
        // stop / restart / delete 顶掉 → 不再推进（不置新代 error、不发新代事件），但必须
        // 回收自己刚 spawn 的 pid（否则孤儿 Chrome 与新代共用同一 profile_dir 撕裂 Cookies）
        self.check_current(&ins.id, gen, Some(pid)).await?;
        // Chrome 已起：pid 落库同样受代次守卫（检查与写库原子，防检查后被 stop/start 插进）
        if let Err(e) = self.write_launch(&ins.id, gen, || {
            self.instances.update_runtime(
                &ins.id,
                RuntimeUpdate {
                    pid: Some(pid),
                    ..Default::default()
                },
            )
        }) {
            // Chrome 已起而 pid 没落库（或已失主）：回收进程，否则成为无主实例
            return Err(self.fail_launch(&ins.id, gen, Some(pid), e).await);
        }

        // 5. 等 CDP 就绪（不能仅凭 spawn 成功判断 Runtime 成功）。
        // 与「失主监视」select：stop/restart 后旧代下一拍就退出，不白等满 10s 超时，
        // 也不把「被停止」误报成 INSTANCE_START_FAILED
        let cdp_port = ins.cdp_port.unwrap_or_default();
        let version = tokio::select! {
            r = cdp::client::wait_until_ready(cdp_port, CDP_READY_TIMEOUT) => match r {
                Ok(v) => v,
                Err(e) => {
                    // 起了但 CDP 不可达：先置 error（防 watcher 抢先置 stopped），再杀进程 + 停代理
                    let err = AppError::business(
                        500,
                        "INSTANCE_START_FAILED",
                        format!("实例 {} 的 CDP 端口未在超时内就绪，已回收进程（{e}）", ins.id),
                    );
                    return Err(self.fail_launch(&ins.id, gen, Some(pid), err).await);
                }
            },
            _ = wait_launch_lost(&self.launch, &ins.id, gen) => {
                return Err(self
                    .fail_launch(&ins.id, gen, Some(pid), launch_lost_error(&ins.id))
                    .await);
            }
        };
        // 代次检查点 5：CDP 就绪与后续注入之间再确认一次（失主时回收进程，不往新代 Chrome 灌 Cookie）
        self.check_current(&ins.id, gen, Some(pid)).await?;

        // 身份层注入：CDP 就绪后、置 running 前灌入保险库 Cookie。
        // 必须先于 agent 看到.running 后的首次 open_tab；失败降级——
        // 实例照常启动，仅丢失免登录（保证「实例永远能创建」）
        if let Err(e) = self.inject_session_cookies(ins).await {
            tracing::warn!(
                "[session] 实例 {} Cookie 注入失败（降级为空登录态启动）: {e}",
                ins.id
            );
        }

        // 5b. 扩展同步（在启动页之前，content script 才能作用于首屏）：
        // 先按上一轮 installed_chrome_ids 差集卸载本轮不再生效的扩展，再加载本轮
        // 生效扩展并写回新映射。单条/连接级失败只告警 + Activity，不阻断启动
        // （个别扩展坏不应让实例起不来）；写回映射失败也仅 warn（记录用途）。
        let sync = reconcile_runtime_extensions(cdp_port, &previous_installed, &resolved_exts).await;
        // 代次检查点 6：扩展同步全是 CDP await——期间失主时不再把旧代的扩展结果
        // 写回 DB / 记 Activity（新代的映射不得被旧代覆盖）
        self.check_current(&ins.id, gen, Some(pid)).await?;
        if let Some(reason) = &sync.uninstall_unsupported {
            tracing::warn!(
                "[extensions] 实例 {} 当前 Chrome 不支持 Extensions.uninstall（跳过卸载，继续启动）: {reason}",
                ins.id
            );
            self.activity.record(
                "warn",
                "extension-uninstall-unsupported",
                Some(ins.environment_id.as_str()),
                Some(ins.id.as_str()),
                reason,
            );
        }
        if let Some(err) = &sync.uninstall_connection_error {
            tracing::warn!(
                "[extensions] 实例 {} 扩展卸载连接失败（跳过卸载，继续启动）: {err}",
                ins.id
            );
            self.activity.record(
                "warn",
                "extension-uninstall-failed",
                Some(ins.environment_id.as_str()),
                Some(ins.id.as_str()),
                &format!("CDP: {err}"),
            );
        }
        if !sync.uninstall_failed.is_empty() {
            for (chrome_id, err) in &sync.uninstall_failed {
                tracing::warn!(
                    "[extensions] 实例 {} 扩展卸载失败（跳过）: {chrome_id} - {err}",
                    ins.id
                );
            }
            let ids = sync
                .uninstall_failed
                .iter()
                .map(|(chrome_id, _)| chrome_id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            self.activity.record(
                "warn",
                "extension-uninstall-failed",
                Some(ins.environment_id.as_str()),
                Some(ins.id.as_str()),
                &format!("{} 个扩展卸载失败: {ids}", sync.uninstall_failed.len()),
            );
        }
        if !sync.uninstalled.is_empty() {
            tracing::info!(
                "[extensions] 实例 {} 已卸载 {} 个扩展",
                ins.id,
                sync.uninstalled.len()
            );
            self.activity.record(
                "info",
                "extension-uninstalled",
                Some(ins.environment_id.as_str()),
                Some(ins.id.as_str()),
                &format!("已卸载 {} 个扩展", sync.uninstalled.len()),
            );
        }
        for (_registry_id, path, err) in &sync.load_failed {
            tracing::warn!(
                "[extensions] 实例 {} 扩展加载失败（跳过）: {} - {err}",
                ins.id,
                path.display()
            );
            self.activity.record(
                "warn",
                "extension-load-failed",
                Some(ins.environment_id.as_str()),
                Some(ins.id.as_str()),
                &format!("{}: {err}", path.display()),
            );
        }
        if let Some(err) = &sync.load_connection_error {
            tracing::warn!(
                "[extensions] 实例 {} 扩展加载连接失败（全部跳过）: {err}",
                ins.id
            );
            self.activity.record(
                "warn",
                "extension-load-failed",
                Some(ins.environment_id.as_str()),
                Some(ins.id.as_str()),
                &format!("CDP: {err}"),
            );
        }
        match self.write_if_current(&ins.id, gen, || {
            self.instances
                .set_installed_chrome_ids(&ins.id, &sync.installed)
        }) {
            None => {
                return Err(self
                    .fail_launch(&ins.id, gen, Some(pid), launch_lost_error(&ins.id))
                    .await);
            }
            Some(Ok(())) => {}
            Some(Err(e)) => tracing::warn!(
                "[extensions] 实例 {} 写回已装扩展映射失败（忽略，不影响启动）: {e}",
                ins.id
            ),
        }

        // 恢复会话标签补扩展：老 profile 的恢复标签由 Chrome 在 spawn 阶段即创建并加载，
        // 早于本轮 Extensions.loadUnpacked；新装入的 content script 不会自动注入既有文档，
        // 需对当前 http(s) page target 逐个 Page.reload 才能让内置角标/标题前缀与用户扩展
        // 生效（只恢复会话且本轮有生效扩展时才做；新 profile 的启动页在扩展就位后经 CDP
        // 打开，本就有 content script）。best-effort：总体预算内完成，失败/超时只告警，
        // 不阻断启动也不回收实例。
        if restore_session && !resolved_exts.is_empty() {
            match tokio::time::timeout(
                RESTORE_RELOAD_TIMEOUT,
                cdp::client::reload_page_targets(cdp_port),
            )
            .await
            {
                Ok(Ok(reloaded)) => {
                    if reloaded > 0 {
                        tracing::info!(
                            "[extensions] 实例 {} 恢复会话标签已 reload {reloaded} 个",
                            ins.id
                        );
                    }
                }
                Ok(Err(e)) => tracing::warn!(
                    "[extensions] 实例 {} 恢复会话标签补扩展失败（忽略，继续启动）: {e}",
                    ins.id
                ),
                Err(_) => tracing::warn!(
                    "[extensions] 实例 {} 恢复会话标签补扩展超时（忽略，继续启动）",
                    ins.id
                ),
            }
        }

        // 代次检查点 7：恢复标签 reload（≤3s）与启动页之前再确认；失主时不往新代 Chrome 开页
        self.check_current(&ins.id, gen, Some(pid)).await?;

        // 5c. 启动页：扩展就位后再开。失败即启动失败（不能让实例 running
        // 却没有页面）——与 CDP 未就绪分支同款回收。老 profile 走会话恢复，跳过强开页
        if let Some(start_url) = &start_url {
            if let Err(e) = open_start_page(cdp_port, start_url).await {
                let err = AppError::business(
                    500,
                    "INSTANCE_START_FAILED",
                    format!("实例 {} 启动页 {start_url} 打开失败，已回收进程: {e}", ins.id),
                );
                return Err(self.fail_launch(&ins.id, gen, Some(pid), err).await);
            }
        }

        // 置 running 是启动流程最后一步，但同样可能失败（DB 写失败或已失主）：此时 Chrome
        // 已起、代理在跑、watcher 已挂，不能带着活进程返回 Err 留下无主实例——与 CDP 超时
        // 分支同款回收。代次守卫写：失主时不得把新代 / 已停的行写回 running
        let marked = self.write_launch(&ins.id, gen, || {
            self.instances.update_runtime(
                &ins.id,
                RuntimeUpdate {
                    status: Some(InstanceStatus::Running),
                    started_at: Some(chrono::Utc::now().timestamp_millis()),
                    browser_version: Some(version.browser),
                    ..Default::default()
                },
            )
        });
        if let Err(e) = marked {
            return Err(self.fail_launch(&ins.id, gen, Some(pid), e).await);
        }
        // 代次检查点 8：置 running 与事件之间（stop 紧接着到达时失主）：已失主则
        // 不发 instance-started / 不挂诊断 watcher / 不下发页面层 maps（那些属于新代）
        self.check_current(&ins.id, gen, Some(pid)).await?;
        self.emit("instance-started", &ins.id);
        // 常驻诊断 watcher：置 running 后 spawn，不阻塞启动返回路径；
        // 只订阅不操作，与外部 agent 的 CDP 会话共存
        self.diagnostics.spawn(&ins.id, cdp_port);
        // HTTPS 的 maps 在页面层生效，只能在置 running 之后下发（page 连接以 Running 为前置），
        // 所以启动页与恢复标签自身的首屏不经映射（重新加载即生效；新开 tab 的首个 document
        // 同理早于 attach 钩子的 Fetch.enable）。无 maps 时同样要调：上一代运行若下发过、之后在
        // 停止状态下解绑，服务级登记只在这里清掉。hosts 传代理启动时用的同一份（代理未起则为
        // 空：Chrome 直连，hosts 不在场）。失败只 warn + Activity（push_page_maps 内），不影响启动
        // 成功——明文 HTTP 已在代理层生效，且下次绑定 / 保存套组 / hosts 热更新都会重推
        let _ = self
            .push_page_maps(ins, bound_set.as_ref(), &rules.unwrap_or_default())
            .await;
        tracing::info!("实例启动成功: {} pid={pid} cdp={cdp_port}", ins.id);

        Ok(self.instances.get(&ins.id)?)
    }

    /// 读路径统一走对账
    pub async fn get(&self, id: &str) -> Result<Instance, AppError> {
        self.reconciler.reconciled(id).await
    }

    /// 实例级扩展选择视图（GET /instances/{id}/extensions）：
    /// 已注册扩展全集 + 每个扩展在下一轮启动是否生效（selected/locked），
    /// 以及实例是否已配置子集（configured/extensionIds；null = 未配置全量）。
    pub async fn instance_extensions(
        &self,
        id: &str,
    ) -> Result<InstanceExtensionsView, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        let selection = self.instances.extension_selection(&ins.id)?;
        let extensions = self.extensions.list()?;
        Ok(build_instance_extensions_view(
            &ins.id,
            selection,
            &extensions,
        ))
    }

    /// 设置实例级扩展选择（PATCH /instances/{id}/extensions）：
    /// `None` = 重置为未配置（沿用库默认启用的用户扩展）；`Some(vec)` = 校验 id 存在
    /// （未知 → 400 INVALID_REQUEST 列出缺失 id）后去重保序写入。system 扩展 id
    /// 允许传入并原样保存，但加载时始终生效（锁定语义）；运行中实例不即时生效，
    /// 下一次 start/restart 生效。
    pub async fn set_instance_extensions(
        &self,
        id: &str,
        extension_ids: Option<Vec<String>>,
    ) -> Result<InstanceExtensionsView, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        match extension_ids {
            None => self.instances.set_extension_selection(&ins.id, None)?,
            Some(ids) => {
                let normalized = self.extensions.validate_selection(&ids)?;
                self.instances
                    .set_extension_selection(&ins.id, Some(&normalized))?;
            }
        }
        self.instance_extensions(&ins.id).await
    }

    /// 设置实例覆盖色（PATCH /instances/{id}/color）：
    /// `None` = 清空覆盖置 NULL（继承环境身份色）；`Some(raw)` = 校验 g1..g8 白名单
    /// （未知/空串 → 400 INVALID_REQUEST 列出允许值）后落库。运行中实例不即时生效，
    /// 下一次 start/restart 生效。实例不存在 → 404。返回更新后的 `Instance`。
    pub async fn set_instance_color(
        &self,
        id: &str,
        color: Option<&str>,
    ) -> Result<Instance, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        let normalized = match color {
            None => None,
            Some(raw) => Some(validate_instance_color(raw)?),
        };
        self.instances
            .set_instance_color(&ins.id, normalized.as_deref())?;
        self.get(&ins.id).await
    }

    /// 读实例绑定的套组并编译成代理可用的策略快照（`Result` 版本给绑定路径用：
    /// 套组不存在/规则损坏对用户是可感知的错误，必须 404/400 而不是静默降级）。
    /// 未绑定 → Ok(None)
    fn compile_bound_set(&self, ins: &Instance) -> Result<Option<crate::domain::proxy_rules::CompiledSet>, AppError> {
        let Some(set_id) = ins.proxy_set_id.as_deref() else {
            return Ok(None);
        };
        let row = self.proxy_sets.get(set_id)?;
        let local: Vec<serde_json::Value> = serde_json::from_str(&row.local_maps_json)
            .map_err(|e| AppError::internal(format!("代理套组 {} 的 localMaps 损坏: {e}", row.id)))?;
        let remote: Vec<serde_json::Value> = serde_json::from_str(&row.remote_maps_json)
            .map_err(|e| AppError::internal(format!("代理套组 {} 的 remoteMaps 损坏: {e}", row.id)))?;
        let upstream: Option<serde_json::Value> = row
            .upstream_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| AppError::internal(format!("代理套组 {} 的 upstream 损坏: {e}", row.id)))?;
        Ok(Some(compile_set(Some(&local), Some(&remote), upstream.as_ref())?))
    }

    /// 启动 / 重挂路径用的降级版：套组不存在或损坏 → None + warn（Chrome 要能起来，
    /// 不因一条坏规则让实例永远启动失败；hosts 已在代理层生效，maps 降级为空）
    fn resolve_bound_proxy_set(&self, ins: &Instance) -> Option<crate::domain::proxy_rules::CompiledSet> {
        if ins.proxy_set_id.is_none() {
            return None;
        }
        match self.compile_bound_set(ins) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    "[proxy] 实例 {} 绑定的代理套组不可用（{}: {}），本次按无套组启动",
                    ins.id,
                    e.code(),
                    e
                );
                self.activity.record(
                    "warn",
                    "proxy-set-unavailable",
                    Some(ins.environment_id.as_str()),
                    Some(ins.id.as_str()),
                    &format!("绑定的代理套组不可用（{}），本次按无套组启动: {}", e.code(), e),
                );
                None
            }
        }
    }

    /// 绑定 / 解绑实例的代理套组（PATCH /instances/{id}、MCP set_instance_proxy_set、
    /// CLI instance proxy-set）。一次调用内完成：校验套组存在 → 落库 → 对存活实例热推
    /// （代理层 maps + 实例级上游，页面层 HTTPS maps）。`None` = 解绑。实例不存在 → 404
    /// INSTANCE_NOT_FOUND；套组不存在 → 404 PROXY_SET_NOT_FOUND。返回更新后的 Instance +
    /// 本次生效态（[`ProxyPolicyPush`]）：部分生效（HttpsOnly）与不生效（NeedsRestart）都记
    /// Activity 点名——不点名的话三条入口与 GUI 都会报「运行中实例已热更新」
    pub async fn set_instance_proxy_set(
        &self,
        id: &str,
        set_id: Option<&str>,
    ) -> Result<(Instance, ProxyPolicyPush), AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        if let Some(sid) = set_id {
            if !self.proxy_sets.exists(sid)? {
                return Err(AppError::not_found(
                    "PROXY_SET_NOT_FOUND",
                    format!("代理套组不存在: {sid}"),
                ));
            }
        }
        self.instances.set_proxy_set_id(&ins.id, set_id)?;
        let push = if ins.status.is_alive_status() {
            match self.push_proxy_policy(&ins.id).await {
                Ok(ProxyPolicyPush::NeedsRestart) => {
                    // 存活但没有代理 = 启动时环境无 hosts 且未绑定套组（Chrome 不带 --proxy-server），
                    // 热推无处可推；绑定已落库，restart 才会带代理起
                    tracing::info!(
                        "[proxy] 实例 {} 运行中但未经代理，代理套组 restart 后生效",
                        ins.id
                    );
                    self.activity.record(
                        "info",
                        "proxy-set-needs-restart",
                        Some(ins.environment_id.as_str()),
                        Some(ins.id.as_str()),
                        &format!("实例 {} 运行中但当前未经代理（启动时无 hosts 且未绑定套组），代理套组 restart 后生效", ins.id),
                    );
                    ProxyPolicyPush::NeedsRestart
                }
                Ok(ProxyPolicyPush::HttpsOnly) => {
                    // 代理未运行但页面层已吃到 maps：HTTPS 即时生效，明文 HTTP 与套组级上游
                    // 要 restart——半生效也要点名，否则用户会拿 http 页面验证然后困惑
                    tracing::info!(
                        "[proxy] 实例 {} 运行中但未经代理：HTTPS 映射已在页面层生效，明文 HTTP 映射与套组级上游 restart 后生效",
                        ins.id
                    );
                    self.activity.record(
                        "info",
                        "proxy-set-https-only",
                        Some(ins.environment_id.as_str()),
                        Some(ins.id.as_str()),
                        &format!("实例 {} 运行中但当前未经代理（启动时无 hosts 且未绑定套组）：HTTPS 映射已生效，明文 HTTP 映射与套组级上游 restart 后生效", ins.id),
                    );
                    ProxyPolicyPush::HttpsOnly
                }
                Ok(applied) => applied,
                Err(e) => {
                    // 落库已成功、热推失败：对运行中实例本次不生效，但不回滚绑定——下次
                    // start 会按新绑定现编译。记 warn 让用户知道要 restart
                    tracing::warn!("[proxy] 实例 {} 代理套组已落库但热推送失败（下次启动生效）: {e}", ins.id);
                    self.activity.record(
                        "warn",
                        "proxy-set-push-failed",
                        Some(ins.environment_id.as_str()),
                        Some(ins.id.as_str()),
                        &format!("代理套组已保存但热更新失败（下次启动生效）: {e}"),
                    );
                    // 同样要 restart 才生效，按同态披露
                    ProxyPolicyPush::NeedsRestart
                }
            }
        } else {
            ProxyPolicyPush::NotRunning
        };
        let updated = self.get(&ins.id).await?;
        Ok((updated, push))
    }

    /// 把实例当前绑定（套组 maps + 实例级上游）推到运行中的代理（hosts 不动——hosts 由
    /// update_hosts_runtime 单独推），再把 maps 下发到实例的页面层（HTTPS）。返回生效态
    /// （[`ProxyPolicyPush`]，判定见 [`classify_proxy_push`]）：代理在跑 → Applied；代理未跑
    /// 看页面层 → HttpsOnly / NeedsRestart；实例未运行 → NotRunning（下次 start 现编译）。
    /// 调用点：绑定/解绑、套组内容保存（push_proxy_policy_to_bound 逐个调用）
    pub async fn push_proxy_policy(&self, ins_id: &str) -> Result<ProxyPolicyPush, AppError> {
        let ins = self.instances.get(ins_id)?;
        let set = self.resolve_bound_proxy_set(&ins);
        let maps_pushed = self.proxies.update_maps(
            ins_id,
            set.as_ref().map(|s| s.local_maps.as_slice()).unwrap_or(&[]),
            set.as_ref().map(|s| s.remote_maps.as_slice()).unwrap_or(&[]),
        );
        let upstream = match set.as_ref().and_then(|s| s.upstream_url.as_deref()) {
            None => None,
            Some(raw) => crate::infrastructure::proxy::parse_upstream(raw)
                .map_err(|m| AppError::business(400, "UPSTREAM_PROXY_INVALID", m))?,
        };
        let upstream_pushed = self.proxies.update_instance_upstream(ins_id, upstream)?;
        let pushed = maps_pushed || upstream_pushed;
        if pushed {
            tracing::info!(
                "[proxy] 实例 {ins_id} 代理套组策略已热更新（set={}，本地 {} 条 / 远程 {} 条 / 上游 {}）",
                ins.proxy_set_id.as_deref().unwrap_or("none"),
                set.as_ref().map(|s| s.local_maps.len()).unwrap_or(0),
                set.as_ref().map(|s| s.remote_maps.len()).unwrap_or(0),
                set.as_ref().and_then(|s| s.upstream_url.as_deref()).unwrap_or("跟随全局")
            );
        }
        // 页面层只对 Running 实例下发（set_proxy_maps 经 ensure 建连，Starting / 未运行 → 409；
        // 启动路径置 running 后自行下发）。hosts 只经实例代理生效：代理未运行时 Chrome 直连、
        // hosts 不在场，跳过集合必须为空——DB 快照可能是上一代运行（当时有 hosts）的残留，
        // 照搬会让页面层放行本该映射的请求
        let page_pushed = if ins.status == InstanceStatus::Running {
            let hosts = if pushed {
                ins.host_rules
                    .as_deref()
                    .map(snapshot_rules_or_empty)
                    .unwrap_or_default()
            } else {
                HostRules::default()
            };
            self.push_page_maps(&ins, set.as_ref(), &hosts).await.is_ok()
        } else {
            false
        };
        Ok(classify_proxy_push(
            ins.status.is_alive_status(),
            pushed,
            set.as_ref(),
            page_pushed,
        ))
    }

    /// 把绑定套组的 maps 下发到实例的页面层（HTTPS 的 localMap / remoteMap；上游不经页面层）。
    /// 只对 Running 实例调用。套组含 maps → 整表下发；无 maps（含解绑）→ 清理（从未下发过
    /// 则不建连）。真失败只记 warn + Activity `proxy-set-cdp-failed` 并把错误返回给调用方，
    /// 是否影响生效态由调用方决定——代理层已推成功的结果不因此回滚。
    ///
    /// 「只剩已死会话失败」不算失败：启动页换页 / 用户关标签时 Chrome 对该会话回 -32001
    /// Session not found，而它的 detach 事件排在事件循环里尚未处理（循环是串行的，一条慢命令
    /// 能把它拖后数秒）——存活会话其实已吃到 patterns、状态也已登记。先等一拍重试一次给
    /// detach 事件机会，仍只剩 -32001 就按已下发处理（只记 info），不让一个已死会话把整次下发
    /// 判成失败（假 needs-restart + 假 warn）。拍板：已死会话不算失败
    async fn push_page_maps(
        &self,
        ins: &Instance,
        set: Option<&CompiledSet>,
        hosts: &HostRules,
    ) -> Result<(), AppError> {
        let mut result = self.push_page_maps_once(ins, set, hosts).await;
        if result.as_ref().err().is_some_and(is_dead_session_error) {
            tokio::time::sleep(PAGE_PUSH_RETRY_DELAY).await;
            result = self.push_page_maps_once(ins, set, hosts).await;
        }
        match result {
            Err(e) if is_dead_session_error(&e) => {
                tracing::info!(
                    "[proxy] 实例 {} 页面层代理套组已下发（个别已关闭会话跳过）: {e}",
                    ins.id
                );
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    "[proxy] 实例 {} 页面层代理套组下发失败（HTTPS 映射本次不生效，明文 HTTP 不受影响）: {e}",
                    ins.id
                );
                self.activity.record(
                    "warn",
                    "proxy-set-cdp-failed",
                    Some(ins.environment_id.as_str()),
                    Some(ins.id.as_str()),
                    &format!("页面层（HTTPS）代理套组下发失败，HTTPS 映射本次不生效: {e}"),
                );
                Err(e)
            }
            Ok(()) => Ok(()),
        }
    }

    /// 单次页面层下发（幂等：`Fetch.enable` 整表替换；`clear` 对未登记实例为空操作）
    async fn push_page_maps_once(
        &self,
        ins: &Instance,
        set: Option<&CompiledSet>,
        hosts: &HostRules,
    ) -> Result<(), AppError> {
        match set.filter(|s| set_has_maps(s)) {
            Some(s) => {
                self.page
                    .set_proxy_maps(
                        &ins.id,
                        MapState::new(s.local_maps.clone(), s.remote_maps.clone(), hosts.clone()),
                    )
                    .await
            }
            None => self.page.clear_proxy_maps(&ins.id).await,
        }
    }

    /// 套组保存后的批量热推：对绑定该套组的**全部**实例推策略，按生效态分桶——
    /// `applied_to` = 全部生效的实例 id（= 响应 appliedTo；代理在跑两层都已推，或解绑 / 空套组
    /// 无事可做；未运行的不在内）；
    /// `https_only` = HTTPS 已生效、明文 HTTP 待 restart 的实例 id（= 响应 httpsOnly）；
    /// `needs_restart` = 本次不生效、restart 后才生效的实例 id（= 响应 needsRestart）。
    /// 单个实例推送失败（Err）不算整体错误：记 warn、下次 start 现编译（不在此记 Activity——
    /// 套组页每次自动保存都会走到这里，逐实例点名会刷屏；单实例绑定路径已记）
    pub async fn push_proxy_policy_to_bound(&self, set_id: &str) -> Result<ProxyPolicyUpdate, AppError> {
        let mut out = ProxyPolicyUpdate::default();
        for id in self.proxy_sets.instance_ids_bound_to(set_id)? {
            match self.push_proxy_policy(&id).await {
                Ok(ProxyPolicyPush::Applied) => out.applied_to.push(id),
                Ok(ProxyPolicyPush::HttpsOnly) => out.https_only.push(id),
                Ok(ProxyPolicyPush::NeedsRestart) => out.needs_restart.push(id),
                Ok(ProxyPolicyPush::NotRunning) => {}
                Err(e) => tracing::warn!("[proxy] 套组 {set_id} 热推到实例 {id} 失败（下次启动生效）: {e}"),
            }
        }
        Ok(out)
    }

    pub async fn list_by_env(&self, env_id: &str) -> Result<Vec<Instance>, AppError> {
        self.envs.get(env_id)?;
        let all = self.instances.list_by_env(env_id)?;
        let mut result = Vec::with_capacity(all.len());
        for ins in &all {
            result.push(self.reconciler.reconcile(ins).await);
        }
        Ok(result)
    }

    /// 全量实例列表（GET /api/v1/instances）：对账循环与 list_by_env 同构；
    /// 环境名孤儿回退见 [`Self::resolve_environment_name`]。
    pub async fn list(&self) -> Result<Vec<InstanceView>, AppError> {
        let all = self.instances.list_all()?;
        let mut result = Vec::with_capacity(all.len());
        for ins in &all {
            let environment_name = Self::resolve_environment_name(&self.envs, &ins.environment_id);
            result.push(InstanceView {
                instance: self.reconciler.reconcile(ins).await,
                environment_name,
            });
        }
        Ok(result)
    }

    /// 环境名解析：环境已删（孤儿行）→ 回退 environment_id 字符串，不阻断全量列表。
    fn resolve_environment_name(envs: &EnvironmentRepository, environment_id: &str) -> String {
        envs.get(environment_id)
            .map(|e| e.name)
            .unwrap_or_else(|_| environment_id.to_string())
    }

    /// 实例进程的优雅终止：CDP `Browser.close` → 轮询等退出 → 回退 `terminate`（TERM→3s→KILL）
    /// → 确认进程已退出后清理 profile 的 Singleton 锁。
    ///
    /// 独立于 `self`（只依赖 [`ProcessManager`] 适配器）便于用 fake 进程管理器做行为单测。
    /// 调用约束（stop / stop_all_for_env 保证，源码守卫测试锁住）：
    /// - `sessions.on_instance_stopping`（CDP 导 Cookie）必须在之前完成——进程一走 CDP 即不可用；
    /// - `sessions.begin_promote` 必须在之前完成——close/terminate 都可能让进程立即退出，
    ///   退出 watcher 会抢 CAS 并 spawn promote。
    async fn shutdown_gracefully(
        process: &dyn ProcessManager,
        pid: u32,
        cdp_port: Option<u16>,
        profile_dir: &std::path::Path,
    ) -> Result<(), AppError> {
        // 探活失败按「仍存活」处理：宁可多走一次 terminate，也不在进程可能活着时删锁
        let alive = || process.is_alive(pid, profile_dir).unwrap_or(true);
        // 只有进程活着且有 CDP 端口才发 Browser.close：端口可能已被别的进程复用
        if let (Some(port), true) = (cdp_port, alive()) {
            if let Err(e) = cdp::client::close_browser(port, CDP_CLOSE_TIMEOUT).await {
                tracing::warn!(
                    "[process] CDP Browser.close 未能完成（pid={pid} port={port}），等待后按存活情况降级: {e}"
                );
            }
            let deadline = Instant::now() + GRACEFUL_EXIT_WAIT;
            while alive() && Instant::now() < deadline {
                tokio::time::sleep(GRACEFUL_EXIT_POLL).await;
            }
        }
        if alive() {
            process.terminate(pid)?;
        }
        if alive() {
            tracing::warn!(
                "[process] pid={pid} 终止后仍存活，跳过 Singleton 锁清理（进程活着时删锁会导致双开撕裂 profile）"
            );
        } else {
            // 只在确认已退出后清锁：强杀/崩溃残留的 Singleton 锁会挡住下次启动
            lock::clear_singleton_locks(profile_dir);
        }
        Ok(())
    }

    pub async fn stop(&self, id: &str) -> Result<Instance, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        match ins.status {
            InstanceStatus::Running | InstanceStatus::Starting => {}
            _ => {
                return Err(AppError::conflict(
                    "INSTANCE_NOT_RUNNING",
                    format!("实例 {id} 未在运行"),
                ))
            }
        }

        // 用户显式 stop：先令在途启动失主（不等旧 launch 结束——它随后在每个检查点
        // 失效并只回收自身资源），再取消 keepAlive 监控——monitor 新语义下
        // 「未被 cancel 却不在 running」即视为崩溃拉起，cancel 必须先于 terminate 触发的退出 watcher
        self.invalidate_launch(id);
        self.keep_alive.cancel(id);
        // 停代理（停 accept；已建立连接不动，Chrome 退出自然断）。在 terminate 之前：
        // stop 语义已定，无需再为将退出的 Chrome 接受新连接
        self.proxies.shutdown(id).await;
        if ins.pid.is_some() {
            // 身份层挂钩 A：终止前经 CDP 导出实例 Cookie（尽力而为，不阻塞停止）
            self.sessions.on_instance_stopping(&ins).await;
        }
        // 预登记（方案 D）：有 pid 才会有退出 watcher 竞争；终止动作（Browser.close/terminate）
        // 之后进程随时可能退出，watcher 赢得 CAS 后 spawn 异步 promote。登记必须早于
        // 「进程可能退出」，guard 保证 shutdown_gracefully 的 `?` 早退也注销
        let inflight = ins.pid.map(|_| self.sessions.begin_promote(id));
        if let Some(pid) = ins.pid {
            Self::shutdown_gracefully(
                self.process.as_ref(),
                pid,
                ins.cdp_port,
                std::path::Path::new(&ins.profile_dir),
            )
            .await?;
        }
        // CAS 停止置位：退出 watcher 可能已抢先（terminate 后 reaper 回调先到），
        // 抢不到则事件/promote 由 watcher 持有，本路径不重复执行
        if self
            .instances
            .mark_stopped_if_alive(id, chrono::Utc::now().timestamp_millis())?
        {
            self.emit("instance-stopped", id);
            tracing::info!("实例已停止: {id}");
            // 身份层挂钩 B：按 session_capture 策略升级环境身份（first-login/always）
            self.sessions
                .on_instance_stopped(&ins.environment_id, id)
                .await;
        } else if let Some(g) = inflight {
            // CAS 输给退出 watcher：promote 在其 spawn 的任务里异步进行。**先注销自己的
            // 预登记再等待**——顺序反了会等到自己的登记，永久挂起；等完再返回，
            // 调用方（restart / start / delete / CLI 脚本）不会撞上仍在复制的母本
            drop(g);
            self.sessions.wait_idle().await;
            self.profiles.wait_idle().await;
        }
        Ok(self.instances.get(id)?)
    }

    /// stop-all：停止该环境所有运行中实例。
    /// 幂等停止单元：对账/退出回调竞态导致的状态抖动跳过而非 409。
    pub async fn stop_all_for_env(&self, env_id: &str) -> Result<Vec<String>, AppError> {
        let list = self.list_by_env(env_id).await?;
        let mut stopped = Vec::new();
        for ins in list {
            if !ins.status.is_alive_status() {
                continue;
            }
            // 同 stop：先令在途启动失主，再取消监控 / 停代理 / 终止进程
            self.invalidate_launch(&ins.id);
            self.keep_alive.cancel(&ins.id);
            self.proxies.shutdown(&ins.id).await;
            // 身份层挂钩（同 stop：导出 → 停止 → 策略升级）；CAS 置位防与
            // 退出 watcher 双 promote（见 stop 的注释）。预登记 + CAS 输则等待的顺序
            // 与 stop 完全同构（方案 D）
            self.sessions.on_instance_stopping(&ins).await;
            let inflight = ins.pid.map(|_| self.sessions.begin_promote(&ins.id));
            if let Some(pid) = ins.pid {
                Self::shutdown_gracefully(
                    self.process.as_ref(),
                    pid,
                    ins.cdp_port,
                    std::path::Path::new(&ins.profile_dir),
                )
                .await?;
            }
            if self
                .instances
                .mark_stopped_if_alive(&ins.id, chrono::Utc::now().timestamp_millis())?
            {
                self.emit("instance-stopped", &ins.id);
                self.sessions
                    .on_instance_stopped(&ins.environment_id, &ins.id)
                    .await;
            } else if let Some(g) = inflight {
                // 先注销自己的预登记再等待（顺序反了会等自己）
                drop(g);
                self.sessions.wait_idle().await;
                self.profiles.wait_idle().await;
            }
            stopped.push(ins.id);
        }
        Ok(stopped)
    }

    /// restart = stop + start
    pub async fn restart(&self, id: &str) -> Result<Instance, AppError> {
        self.stop(id).await?;
        self.start(id).await
    }

    /// 身份层注入：把环境保险库 Cookie 灌入刚就绪的实例（browser 级，无需 page）。
    /// 分批防单帧超限；CookieRecord 与 Storage.setCookies 入参同构，
    /// session cookie 的 expires=-1 原样回传（这正是文件层拿不到的部分）。
    async fn inject_session_cookies(&self, ins: &Instance) -> Result<(), AppError> {
        let Some(port) = ins.cdp_port else {
            return Ok(());
        };
        // 读保险库前等在途 promote 落库：否则本实例会注入旧代（launch 开头已等过一次，
        // 这里是 CDP 就绪后的第二次——期间不应再有 promote，保留作为读前刷新，无害）
        self.sessions.wait_idle().await;
        let env_dir = self.paths.environment_dir(&ins.environment_id);
        let Some(vault) = session_vault::read_current(&env_dir) else {
            return Ok(()); // 从未捕获：空身份，正常路径
        };
        if vault.cookies.is_empty() {
            return Ok(());
        }
        let conn = CdpConnection::connect(port).await?;
        let params = session_vault::to_set_cookie_params(&vault.cookies);
        for chunk in params.chunks(100) {
            conn.send::<serde_json::Value>(
                "Storage.setCookies",
                serde_json::json!({ "cookies": chunk }),
                None,
            )
            .await?;
        }
        tracing::info!(
            "[session] 实例 {} 注入 {} 条身份 Cookie（gen={}）",
            ins.id,
            vault.cookies.len(),
            vault.generation
        );
        Ok(())
    }

    /// CDP endpoint：运行中才可获取；webSocketUrl 透传给 Agent
    pub async fn get_cdp(&self, id: &str) -> Result<CdpEndpoint, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        if ins.status != InstanceStatus::Running {
            return Err(AppError::conflict(
                "INSTANCE_NOT_RUNNING",
                format!("实例 {id} 未在运行"),
            ));
        }
        let port = ins
            .cdp_port
            .ok_or_else(|| AppError::internal("实例缺少 CDP 端口"))?;
        let version = cdp::client::version(port).await.map_err(|_| {
            AppError::business(
                500,
                "CDP_CONNECTION_FAILED",
                format!("CDP 端口 {port} 不可达"),
            )
        })?;
        Ok(CdpEndpoint {
            instance_id: ins.id,
            host: "127.0.0.1".to_string(),
            port,
            http_url: format!("http://127.0.0.1:{port}"),
            web_socket_url: version.web_socket_url,
        })
    }

    /// focus：运行中实例唤出窗口。CDP 激活优先（精准定位实例），失败回退平台 API。
    pub async fn focus(&self, id: &str) -> Result<Instance, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        if ins.status != InstanceStatus::Running {
            return Err(AppError::conflict(
                "INSTANCE_NOT_RUNNING",
                format!("实例 {id} 未在运行，无法唤出"),
            ));
        }
        let port = ins
            .cdp_port
            .ok_or_else(|| AppError::internal("实例缺少 CDP 端口"))?;

        let activated = (|| async {
            let targets = cdp::client::list_targets(port).await.ok()?;
            let page = targets.iter().find(|t| t.target_type == "page")?;
            cdp::client::activate_target(port, &page.id).await.ok()
        })()
        .await
        .unwrap_or(false);

        if !activated {
            if let Some(pid) = ins.pid {
                platform::bring_to_front(pid)?;
            }
        }
        Ok(ins)
    }

    // ---------- Tab / Navigate API----------

    /// 运行中实例的前置校验：返回 (实例, cdp 端口)
    async fn require_running(&self, id: &str) -> Result<(Instance, u16), AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        if ins.status != InstanceStatus::Running {
            return Err(AppError::conflict(
                "INSTANCE_NOT_RUNNING",
                format!("实例 {id} 未在运行"),
            ));
        }
        let port = ins
            .cdp_port
            .ok_or_else(|| AppError::internal("实例缺少 CDP 端口"))?;
        Ok((ins, port))
    }

    /// 会话代理用：对账 + running 校验 + 返回 CDP 端口。与 get_cdp 的差异：
    /// 不额外请求 /json/version（代理路径每请求都会调，省一次往返；
    /// 会话发放与代理路由共用，404/409 语义与 get_cdp 一致）。
    pub async fn require_cdp_port(&self, id: &str) -> Result<u16, AppError> {
        let (_, port) = self.require_running(id).await?;
        Ok(port)
    }

    /// GET tabs：仅返回 type == page 的目标
    pub async fn list_tabs(&self, id: &str) -> Result<Vec<cdp::client::Target>, AppError> {
        let (_, port) = self.require_running(id).await?;
        let targets = cdp::client::list_targets(port).await?;
        Ok(targets
            .into_iter()
            .filter(|t| t.target_type == "page")
            .collect())
    }

    /// POST tabs：新建标签页（URL 白名单 = domain 共享校验，与 page/navigate 同源）
    pub async fn open_tab(&self, id: &str, url: &str) -> Result<cdp::client::Target, AppError> {
        validate_http_url(url)?;
        let (_, port) = self.require_running(id).await?;
        cdp::client::new_target(port, url).await
    }

    /// POST navigate：MVP 用 new_target + close_target 组合近似（会丢失旧页历史，
    /// API 文档已明示语义差异；保留历史用 page/navigate——page session 直发
    /// Page.navigate，AGENT-API note 已指向）
    pub async fn navigate(
        &self,
        id: &str,
        tab_id: &str,
        url: &str,
    ) -> Result<cdp::client::Target, AppError> {
        validate_http_url(url)?;
        let (_, port) = self.require_running(id).await?;
        let new = cdp::client::new_target(port, url).await?;
        // 旧页关闭失败（已被用户关掉等）不影响新页已打开的事实
        let _ = cdp::client::close_target(port, tab_id).await;
        Ok(new)
    }

    /// 代理归因观测：先对账（读端点统一纪律），实例不存在 → 404；
    /// 实例存在但代理未运行/无代理 → running=false + 从落盘 JSONL 回读尾部日志
    /// （文件不存在为空），hostsHits 为空（内存态），不报错。
    pub async fn proxy_stats(
        &self,
        id: &str,
        limit: Option<usize>,
        kinds: Option<&[ProxyKind]>,
    ) -> Result<ProxyStatsResponse, AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        let limit = limit
            .unwrap_or(PROXY_LOG_DEFAULT_LIMIT)
            .clamp(1, PROXY_LOG_MAX_LIMIT);
        let view = self.proxies.instance_stats_filtered(&ins.id, limit, kinds);
        Ok(ProxyStatsResponse {
            instance_id: ins.id.clone(),
            running: view.running,
            // 未运行时 manager 不知端口，回退实例表登记的代理端口（历史分配值）
            proxy_port: view.proxy_port.or(ins.proxy_port),
            hosts_hits: view.hosts_hits,
            logs: view.logs,
            meta: view.meta,
        })
    }

    /// 清空实例代理日志（内存环 + 落盘文件）；实例不存在 → 404
    pub async fn clear_proxy_logs(&self, id: &str) -> Result<(), AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        self.proxies.clear_logs(&ins.id).await
    }

    /// 删除：运行中 → 409 必须先 stop；清理 profile 目录 + 记录。
    pub async fn delete(&self, id: &str) -> Result<(), AppError> {
        let ins = self.reconciler.reconciled(id).await?;
        if ins.status.is_alive_status() {
            return Err(AppError::conflict(
                "INSTANCE_ALREADY_RUNNING",
                format!("实例 {id} 运行中，必须先停止再删除"),
            ));
        }
        // 删除前不得在此失主：wait_idle 是全局等待（秒级到十秒级），期间并发 start(同一实例)
        // 完全可以通过 mark_starting 并开启新代——提前失主会把新代直接作废（行停在 starting
        // 直到 reconciler 兜底）。失主移到 wait_idle 之后的复检通过后才做（见 delete_row）
        self.keep_alive.cancel(id);
        // 代理随实例删除（停实例时已 shutdown；此处兼底 error/stopped 残留）
        self.proxies.shutdown(id).await;
        // 代理日志文件与实例同生命周期：shutdown 已刷盘，这里删文件
        self.paths.remove_proxy_log(id);
        // 删 profile 之前等在途登录态保存完成：promote 正从本目录
        // 同步复制到母本，抢先 remove_dir_all 会让 copier 中途 NotFound → 固化早退 → profile 置 error
        self.sessions.wait_idle().await;
        self.profiles.wait_idle().await;
        // wait_idle 是全局等待：其它实例在途 promote（秒级到十秒级）会让本实例在「已判 stopped」
        // 状态下挂起这段时间，期间并发 start(同一实例) 可通过 mark_starting 并 spawn Chrome 到
        // 同一 profile_dir。等待返回后、删目录前再查一次：存活则 409（与开头同码），
        // 不得删掉正在运行的 Chrome 的 profile。
        // 删行段（delete_row，同步、无 await）：活着复检 → 令在途启动失主 → 条件删行 CAS。
        // 失主只能在复检通过之后（见 delete_row 的注释与残余窗口说明）
        delete_row(&self.instances, &self.launch, id)?;
        let dir = std::path::Path::new(&ins.profile_dir);
        if let Err(e) = std::fs::remove_dir_all(dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    "清理实例 profile 失败（继续删除记录）: {} - {e}",
                    ins.profile_dir
                );
            }
        }
        // 物化扩展目录同步清理（与 profile 同生命周期；路径拼接与写入点同源）
        self.paths.remove_instance_generated_extensions(id);
        // 行已删，显式携带 environment_id：原顺序是「事件先于行删除」靠 Activity 按
        // target_id 查行回填（environmentId 恒 null 的旧 bug）；条件删行后行已不在，
        // 改为显式传值，回填语义不回归。emit 与 activity.record 同点（emit 只是薄壳），
        // 落库 + app.emit + SSE broadcast 均由 record 内部完成
        self.activity.record(
            "info",
            "instance-deleted",
            Some(&ins.environment_id),
            Some(id),
            "",
        );
        // page 控制运行态随实例丢弃（F-E-16c）：此前 establish 失败/实例删除后
        // Watched 永久残留在 PageService 登记表直到进程退出
        self.page.forget(id);
        tracing::info!("实例已删除: {id}");
        Ok(())
    }

    /// 启动对账兜底：清 generated-extensions 下不在 instances 表的孤儿目录
    /// （删除编排补齐前的历史残留）。main 启动编排（reconcile_all 后）调用；
    /// 表读失败仅告警（对账兜底不应阻断启动）
    pub fn prune_orphan_generated_extensions(&self) {
        let live: Vec<String> = match self.instances.list_all() {
            Ok(rows) => rows.into_iter().map(|i| i.id).collect(),
            Err(e) => {
                tracing::warn!("[extensions] 实例表读取失败，跳过孤儿物化目录对账: {e}");
                return;
            }
        };
        let removed = self.paths.prune_orphan_generated_extensions(&live);
        if removed > 0 {
            tracing::info!("[extensions] 启动对账清理孤儿物化目录 {} 个", removed);
        }
    }

    /// 启动重挂常驻诊断 watcher：应用重启丢进程内 registry，对账确认
    /// 存活的实例补挂，否则 console/network 查询面假空数据。
    /// main 启动编排（reconcile_all 后）调用
    pub fn reattach_diagnostics_watchers(&self) {
        let rows = match self.instances.list_all() {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("[diagnostics] 实例表读取失败，跳过 watcher 重挂: {e}");
                return;
            }
        };
        let mut n = 0;
        for ins in rows.iter().filter(|i| i.status.is_alive_status()) {
            if let Some(port) = ins.cdp_port {
                self.diagnostics.spawn(&ins.id, port);
                n += 1;
            }
        }
        if n > 0 {
            tracing::info!(
                "[diagnostics] 启动对账为 {} 个存活实例重挂常驻诊断 watcher",
                n
            );
        }
    }

    /// 启动重挂实例代理：应用重启丢进程内 ProxyRegistry，对账确认存活且带 hosts 规则
    /// 的实例重新起代理（Chrome 仍指向该端口的 --proxy-server，代理不在则全部
    /// 请求失败）。规则重新 resolve（现拉），失败仅告警并跳过——这是恢复已运行
    /// 实例的网络面而非启动实例，不改「拉取失败即失败」纪律。
    /// main 启动编排（reconcile_all、reattach_diagnostics_watchers 之后）调用
    /// 启动期代理重挂（`block_on` 在 setup 里同步调用，因此**不能有任何网络 I/O**——
    /// 见 tests::reattach_must_not_touch_network）：用 instances.host_rules 快照直接起代理，
    /// 毫秒级完成，窗口/托盘/API 的出现不再依赖 hosts 源可达；随后 spawn 一次后台刷新
    /// 把最新规则热更新进去（[`Self::refresh_hosts_after_reattach`]）。
    /// 快照 Some = Chrome 是带 --proxy-server 起的，代理必须在；快照损坏按空表（未命中直连/上游）
    pub async fn reattach_proxies(self: Arc<Self>) {
        let rows = match self.instances.list_all() {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("[proxy] 实例表读取失败，跳过代理重挂: {e}");
                return;
            }
        };
        let mut n = 0;
        let mut envs_to_refresh: Vec<String> = Vec::new();
        for ins in rows.iter().filter(|i| i.status.is_alive_status()) {
            // 与启动路径同口径：无 hosts 快照且未绑套组/套组编译后为空时从未启过代理
            //（Chrome 不带 --proxy-server），重挂必须同样跳过
            let snapshot = ins.host_rules.as_deref();
            let bound_set = self.resolve_bound_proxy_set(ins);
            if !proxy_needed_for_reattach(snapshot.is_some(), bound_set.as_ref()) {
                continue;
            }
            let Some(port) = ins.proxy_port else {
                tracing::warn!("[proxy] 实例 {} 需要代理但无代理端口，跳过重挂", ins.id);
                continue;
            };
            // hosts 来自 DB 快照（经 snapshot_rules_or_empty：损坏按空表起，后台刷新会换掉）；
            // 无快照只绑了套组的实例，hosts 为空表、只走套组规则
            let hosts = match snapshot {
                Some(json) => snapshot_rules_or_empty(json),
                None => HostRules::default(),
            };
            let upstream = match bound_set.as_ref().and_then(|s| s.upstream_url.as_deref()) {
                None => None,
                // 落库前已校验；此处失败只可能是内部损坏 → 按无上游重挂（hosts 仍生效）
                Some(raw) => crate::infrastructure::proxy::parse_upstream(raw).unwrap_or(None),
            };
            let config = InstanceProxyConfig {
                hosts,
                local_maps: bound_set.as_ref().map(|s| s.local_maps.clone()).unwrap_or_default(),
                remote_maps: bound_set.as_ref().map(|s| s.remote_maps.clone()).unwrap_or_default(),
                upstream,
            };
            match self.proxies.start(&ins.id, port, config).await
            {
                Ok(()) => {
                    n += 1;
                    if !envs_to_refresh.contains(&ins.environment_id) {
                        envs_to_refresh.push(ins.environment_id.clone());
                    }
                }
                Err(e) => tracing::warn!("[proxy] 实例 {} 代理重挂失败（端口 {port}）: {e}", ins.id),
            }
        }
        if n > 0 {
            tracing::info!("[proxy] 启动对账为 {} 个存活实例按快照重挂代理，后台刷新 {} 个环境的 hosts", n, envs_to_refresh.len());
        }
        if !envs_to_refresh.is_empty() {
            tauri::async_runtime::spawn(async move {
                self.refresh_hosts_after_reattach(envs_to_refresh).await;
            });
        }
    }

    /// 重挂后的后台刷新：按环境重拉 hosts（同环境只拉一次），成功则热更新到该环境带代理的
    /// 存活实例并写回快照；源已被清空 → 换空表；失败 → 代理继续用快照跑，记 warn Activity
    /// `hosts-fetch-failed`（应用关闭期间规则可能已变，所以启动后要收敛到最新）
    pub async fn refresh_hosts_after_reattach(self: &Self, env_ids: Vec<String>) {
        for env_id in &env_ids {
            let env = match self.envs.get(env_id) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("[proxy] 环境 {env_id} 读取失败，跳过启动后 hosts 刷新: {e}");
                    continue;
                }
            };
            match hosts::resolver::resolve(&env.hosts_source()).await {
                Ok(fresh) => {
                    let fresh = fresh.unwrap_or_default();
                    let rt = self.update_hosts_runtime_inner(env_id, &fresh, false).await;
                    tracing::info!(
                        "[proxy] 环境 {} 启动后 hosts 刷新完成：{} 条映射，热更新 {} 个实例",
                        env.name,
                        fresh.len(),
                        rt.updated.len()
                    );
                }
                Err(e) => {
                    tracing::warn!("[proxy] 环境 {} 启动后 hosts 刷新失败，代理继续使用快照: {e}", env.name);
                    self.activity.record(
                        "warn",
                        "hosts-fetch-failed",
                        Some(env_id.as_str()),
                        None,
                        &format!("启动后 hosts 刷新失败，代理继续使用上次快照: {e}"),
                    );
                }
            }
        }
    }

    /// 应用上游代理（Settings.upstreamProxy，全局一项）：实例代理的未命中流量出口 +
    /// hosts 源拉取出口同时切换。调用方：api settings PUT（保存即生效）、main 启动期
    /// （须早于 reattach_proxies——它会拉 hosts）。值已由 SettingsService 校验，
    /// 这里再解析一次只为拆出结构体；空串 = 直连
    pub fn apply_upstream_proxy(&self, raw: &str) -> Result<(), AppError> {
        let upstream = crate::infrastructure::proxy::parse_upstream(raw)
            .map_err(|m| AppError::business(400, "UPSTREAM_PROXY_INVALID", m))?;
        match &upstream {
            Some(u) => tracing::info!("[proxy] 上游代理: {}（未命中 hosts 的流量与 hosts 源拉取经它）", u.to_url()),
            None => tracing::info!("[proxy] 上游代理: 未配置（未命中 hosts 的流量直连）"),
        }
        // 回环上游指向运行中实例代理端口 → 400（否则未命中流量连回实例代理形成回环）
        self.proxies.set_upstream(upstream)?;
        hosts::resolver::set_fetch_upstream(Some(raw.to_string()).filter(|s| !s.trim().is_empty()));
        Ok(())
    }

    /// 是否还有运行在旧版（0.7.x CfT）内核上的实例：有则升级启动时不能删内核目录
    /// （它们的 Helper 进程仍在从该目录 exec，删了新开标签全部崩溃），留到下次清理
    pub fn legacy_kernel_instances_alive(&self, kernel_dir: &std::path::Path) -> bool {
        let needle = kernel_dir.to_string_lossy();
        self.instances
            .list_all()
            .map(|rows| {
                rows.iter()
                    .filter(|i| i.status.is_alive_status())
                    .filter_map(|i| i.pid)
                    .any(|pid| self.process.command_line_contains(pid, &needle))
            })
            .unwrap_or(false)
    }

    /// hosts 热更新：对该环境所有存活实例的代理整表替换规则，返回更新的实例 id。
    /// 新连接立即命中新规则（查表在代理内，不经 Chrome DNS 缓存）；未运行的实例
    /// 不在返回内（下次 start 时现拉，本就是既有语义）。调用方：api environments
    /// 的 patch / refresh_hosts handler 与 MCP refresh_hosts（handler 编排，服务层不互持）。
    pub async fn update_hosts_runtime(&self, env_id: &str, rules: &HostRules) -> HostsRuntimeUpdate {
        self.update_hosts_runtime_inner(env_id, rules, true).await
    }

    /// `report_skipped`：启动后的后台刷新传 false——实例启动时无 hosts 是当时的合法状态，
    /// 每次启动都重复告警只是噪音；PATCH / refresh 路径传 true（用户刚改了 hosts，应当知道
    /// 哪些实例没吃到）
    async fn update_hosts_runtime_inner(
        &self,
        env_id: &str,
        rules: &HostRules,
        report_skipped: bool,
    ) -> HostsRuntimeUpdate {
        let list = match self.instances.list_by_env(env_id) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("[proxy] 环境实例列表读取失败，跳过 hosts 热更新: {e}");
                return HostsRuntimeUpdate::default();
            }
        };
        let mut out = HostsRuntimeUpdate::default();
        let snapshot = rules.to_snapshot_json();
        for i in list.iter().filter(|i| i.status.is_alive_status()) {
            if self.proxies.update_hosts(&i.id, rules) {
                out.updated.push(i.id.clone());
                // 快照写回：启动重挂代理只认快照（见 reattach_proxies），热更新后不写回就会
                // 在下次启动时用旧规则起代理；只在内容变化时写，避免每次刷新都落库
                if i.host_rules.as_deref() != Some(snapshot.as_str()) {
                    if let Err(e) = self.instances.update_runtime(
                        &i.id,
                        RuntimeUpdate {
                            host_rules: Some(snapshot.clone()),
                            ..Default::default()
                        },
                    ) {
                        tracing::warn!("[proxy] 实例 {} hosts 快照写回失败: {e}", i.id);
                    }
                }
                // 页面层 maps 的 hosts 跳过集合跟着换：hosts 永远优先于映射，代理层整表已换而
                // 页面层仍按旧 hosts 放行的话，hosts 差异部分的主机会被错误地映射 / 放行。
                // 绑定的套组无 maps 时是空操作（不建连）；失败只 warn + Activity
                let set = self.resolve_bound_proxy_set(i);
                let _ = self.push_page_maps(i, set.as_ref(), rules).await;
            } else if !rules.is_empty() {
                // 存活但没有代理 = 启动时环境没有 hosts 且未绑定套组（Chrome 不带 --proxy-server）：
                // 新规则对它不生效，必须点名——否则三条路径都会以为"运行中实例已全部热更新"
                out.skipped.push(i.id.clone());
            }
        }
        if report_skipped && !out.skipped.is_empty() {
            let env = self.envs.get(env_id);
            let env_name = env.as_ref().map(|e| e.name.as_str()).unwrap_or(env_id);
            let msg = format!(
                "{} 个运行中实例启动时环境没有 hosts、没有代理，新 hosts 规则对它们不生效，需 instance restart: {}",
                out.skipped.len(),
                out.skipped.join(", ")
            );
            tracing::warn!("[proxy] 环境 {env_name} hosts 热更新：{msg}");
            self.activity.record("warn", "hosts-update-skipped", Some(env_id), None, &msg);
        }
        out
    }

    /// 进程退出监听：reaper 线程回收子进程（防僵尸）并事件化退出。
    /// 用户手动关闭 Chrome 窗口 → 此回调立即触发 → DB stopped + 事件 → UI 即时回正。
    /// pid 匹配防止旧实例的迟到回调污染 stop/restart 后的状态。
    fn attach_exit_watcher(&self, ins_id: &str, pid: u32) {
        let instances = self.instances.clone();
        let sessions = self.sessions.clone();
        let activity = self.activity.clone();
        let proxies = self.proxies.clone();
        let id = ins_id.to_string();
        let result = self.process.attach_exit_watcher(
            pid,
            Box::new(move |_code| {
                let Ok(row) = instances.get(&id) else { return };
                // Starting 阶段同样生效：spawn 到置 running 之间（CDP 等待 / 注入 / 扩展加载 /
                // 启动页）进程死掉也要立即收尾（关代理 + 置 stopped），否则要等满 CDP 超时。
                // pid 匹配即代次隔离：新代 start 的 mark_starting 会先清 pid（后续落新 pid），
                // 旧进程的迟到回调因 row.pid != Some(pid) 直接退场，不会把新代 starting/running
                // 置 stopped、也不会关新代代理
                if row.pid == Some(pid) && row.status.is_alive_status() {
                    // 实例已死：停本实例代理（停 accept），否则 listener 残留到应用退出
                    // （Chrome 已不在，无人再连）。keepAlive 重启路径会在同端口重新 bind。
                    // 同步 block_on 而非 spawn：spawn 只入队，若后续 start 先于 worker 取走任务执行
                    // remove，注册表里还是旧 handle，新 Chrome 进程会吃到崩溃前的旧 hosts 表。
                    // 代价是本回调最多多等 1s（RELEASE_WAIT_ATTEMPTS×STEP 的端口释放等待），
                    // 下方的 CAS 置 stopped 与 instance-stopped 事件相应推迟 ≤1s；stop 主路径
                    // 不依赖 watcher，不受影响。reaper 是独立 std 线程，不在 runtime 内，可 block_on
                    tauri::async_runtime::block_on(proxies.shutdown(&id));
                    let env_id = row.environment_id.clone();
                    // CAS 抢置位权：正常 stop 主路径可能已抢先（此时静默退场，
                    // 事件/promote 由主路径持有）；抢到 = 崩溃/用户关窗场景
                    let Ok(won) =
                        instances.mark_stopped_if_alive(&id, chrono::Utc::now().timestamp_millis())
                    else {
                        return;
                    };
                    if !won {
                        // CAS 输：不碰计数——预登记属于 stop 主路径，由它自己注销并等待；
                        // 若这里代为注销，会在 stop 内联 promote 尚未拿锁时打开窗口
                        return;
                    }
                    // 事件统一走 Activity.record（SSE/落库/Tauri 三路同点；
                    // 此前直接 app.emit 导致 SSE/审计缺退出路径的 instance-stopped）
                    activity.record(
                        "info",
                        "instance-stopped",
                        Some(env_id.as_str()),
                        Some(id.as_str()),
                        "进程退出（事件驱动检测）",
                    );
                    tracing::info!("实例进程退出（事件驱动检测）: {id} pid={pid}");
                    // 身份层挂钩：仅走 on_instance_stopped 的 promote 判定——
                    // 进程已死无法导出；旧 export 已在实例启动时清除（见 launch_and_wait），
                    // 此处读到文件必为本轮 stop 主路径刚写的（正常停止），promote 照常；
                    // 崩溃场景无 export 自然跳过。reaper 同步回调经 async_runtime 调度。
                    // 登记必须在 spawn 之前同步完成（方案 D）：spawn 只入队、worker 何时取走
                    // 不定，若在任务体内才 begin，stop 注销自己的预登记到任务被调度之间
                    // 计数为空，等待方会直接通过——窗口重现。guard 随任务 move、任务末 drop 注销
                    let inflight = sessions.begin_promote(&id);
                    // 状态已置 stopped、登记已生效，此时再等 Windows 上 chrome.exe 子进程释放 profile 文件。
                    // 不放在 reaper 的 on_exit 之前：那会拉长「主进程已退、DB 仍为 running」的窗口，
                    // 界面轮询对账可能抢先 mark_dead 置 stopped，使退出监听跳过 promote 而静默丢掉登录态保存。
                    // 回调在独立 reaper 线程上可阻塞；此时主进程句柄尚未释放，pid 不会被复用。
                    #[cfg(target_os = "windows")]
                    crate::infrastructure::platform::win32::wait_chrome_children_exit(
                        pid,
                        std::time::Duration::from_secs(3),
                    );
                    let env_id2 = row.environment_id.clone();
                    let id2 = id.clone();
                    tauri::async_runtime::spawn(async move {
                        let _inflight = inflight;
                        sessions.on_instance_stopped(&env_id2, &id2).await;
                    });
                }
            }),
        );
        if let Err(e) = result {
            tracing::error!("挂载退出监听失败（退化为轮询对账）: {e}");
        }
    }

    /// emit 与 Activity 落库同点：服务层禁止直接调 app.emit
    fn emit(&self, event: &str, id: &str) {
        self.emit_with(event, id, "");
    }

    fn emit_with(&self, event: &str, id: &str, message: &str) {
        self.activity.record("info", event, None, Some(id), message);
    }
}

/// 启动失败收尾（代次守卫，与 InstanceService 解耦便于并发行为单测）：
/// 1. 仍是当前代次 → 同一临界区内 CAS starting→error（先于 terminate，防退出 watcher
///    抢先置 stopped 吞掉 instance-error）；
/// 2. 已失主 → 不碰行（新代不得被旧代置 error、已停实例不得被旧代写状态）；
/// 3. 自己 spawn 的 pid 无论是否失主都要 terminate（否则孤儿 Chrome 与新代共用同一
///    profile_dir，Cookies SQLite 撕裂）；
/// 4. 只有代理仍归本代（新代未 claim）才 shutdown——旧代关掉新代代理会掐断新代启动。
async fn launch_abort(
    instances: &InstanceRepository,
    process: &dyn ProcessManager,
    proxies: &dyn ProxyManager,
    launch: &LaunchOwnership,
    id: &str,
    gen: u64,
    pid: Option<u32>,
) -> LaunchAbort {
    let marked_error = launch
        .if_current(id, gen, || {
            instances.mark_error_if_starting(id).unwrap_or(false)
        })
        .unwrap_or(false);
    let current = launch.is_current(id, gen);
    if let Some(pid) = pid {
        let _ = process.terminate(pid);
    }
    if launch.take_proxy(id, gen) {
        proxies.shutdown(id).await;
    }
    LaunchAbort {
        current,
        marked_error,
    }
}

/// delete 的删行段（同步、无 await，与 InstanceService 解耦便于用真实仓储 +
/// LaunchOwnership 做并发交错行为测试）：活着复检 → 令在途启动失主 → 条件删行 CAS。
///
/// 失主必须在这里（复检通过之后、删行 CAS 之前）：
/// - 太早（如 wait_idle 之前）：wait_idle 期间并发 start 已 mark_starting + begin_launch
///   的新代会被误作废，行停在 starting 直到 reconciler 兜底；
/// - 删行段内三步均为同步 DB / 内存操作、中间无 await，且先于后续文件删除
///   （CAS 在删目录之前落定输赢：赢 = 行已删，keepAlive monitor / 并发 start 的
///   mark_starting 必匹配 0 行，不会 spawn Chrome 到即将被清空的目录；输 = 409 且文件未动）。
///
/// 残余窗口：虽然三步无 await，并发 start 仍可能在另一线程插进「复检看到非存活」与
/// 「失主」之间完成 mark_starting + begin_launch；此时删行 CAS 必输（行已 starting →
/// 返回 409 INSTANCE_ALREADY_RUNNING），但新代已被失主（只能靠 reconciler 兜底）。
/// 量级为几条同步语句的指令窗口（纳秒级），且仅在「删除与启动同一实例同时按下」的
/// 误用场景出现；彻底关闭需把三步收进 LaunchOwnership 临界区。
fn delete_row(
    instances: &InstanceRepository,
    launch: &LaunchOwnership,
    id: &str,
) -> Result<(), AppError> {
    if instances.get(id)?.status.is_alive_status() {
        return Err(AppError::conflict(
            "INSTANCE_ALREADY_RUNNING",
            format!("实例 {id} 运行中，必须先停止再删除"),
        ));
    }
    // 复检通过：此后删行若赢，旧代不得再写行 / 发事件，只回收自己 spawn 的 pid 与代理
    launch.invalidate(id);
    if instances.delete_if_not_alive(id)? {
        return Ok(());
    }
    // 行已被并发路径删除 → INSTANCE_NOT_FOUND 原样上抛
    let fresh = instances.get(id)?;
    Err(AppError::conflict(
        "INSTANCE_ALREADY_RUNNING",
        if fresh.status == InstanceStatus::Starting {
            format!("实例 {id} 启动流程进行中，稍后重试")
        } else {
            format!("实例 {id} 已在运行")
        },
    ))
}

/// 等启动代次失主（轮询拍）：与 `wait_until_ready` select 使用，让 stop / restart 后的
/// 旧 launch 在下一拍就退出，不白等满 CDP 超时
async fn wait_launch_lost(launch: &LaunchOwnership, id: &str, gen: u64) {
    loop {
        if !launch.is_current(id, gen) {
            return;
        }
        tokio::time::sleep(LAUNCH_GEN_POLL).await;
    }
}

/// hostsStartupPolicy 降级决策（纯函数，便于单测）：
/// - `Strict`（默认）→ None（保留原错误，失败即失败）；
/// - `FallbackCache` → 仅当实例 DB 的 host_rules 快照非空且可解析时返回 Some(快照规则)；
///   无快照/空快照/损坏快照 → None（仍按原错误失败，不静默起"缺环境"实例）。
/// 是否为本轮启动追加 `--enable-unsafe-extension-debugging`：本轮有扩展要加载，
/// 或上一轮已装映射非空（本轮要通过 CDP `Extensions.uninstall` 卸载不再生效的扩展，
/// 包括实例选择置空/全部禁用导致本轮 resolved 为空的场景）。
fn needs_extension_debugging_flag(
    resolved: &[RuntimeExtension],
    previous_installed: &BTreeMap<String, String>,
) -> bool {
    !resolved.is_empty() || !previous_installed.is_empty()
}

/// 一轮扩展同步（差集卸载 → 加载本轮 → 产出新映射）。独立成函数便于 mock CDP 单测。
/// 映射策略（写清并测试）：
/// - 本轮生效集合 = `resolved` 的 registry id（过滤/物化失败的不在列，其上一轮映射按已移除处理）；
/// - 上一轮有而本轮无的 registry id → 调 `Extensions.uninstall` 传对应 chrome id；
/// - 加载成功（返回 chrome id）→ 写入新映射；
/// - 已加载（Chrome 回 "already" 不给 id）→ 仅当上一轮映射里仍有该 registry id 时保留该 id，
///   否则无法确认 chrome id 故省略（避免下次误卸载）；
/// - 加载失败 → 不写入新映射（即便上一轮有也移除，避免下次误卸载）；
/// - 卸载不支持/失败不影响加载与映射写回（仅记录字段供调用方告警）。
async fn reconcile_runtime_extensions(
    port: u16,
    previous: &BTreeMap<String, String>,
    resolved: &[RuntimeExtension],
) -> RuntimeExtensionSync {
    let mut sync = RuntimeExtensionSync::default();
    let effective_ids: HashSet<&str> = resolved.iter().map(|e| e.registry_id.as_str()).collect();

    // BTreeMap 按 registry id 排序 → 卸载顺序确定性
    let to_uninstall: Vec<String> = previous
        .iter()
        .filter(|(registry_id, _)| !effective_ids.contains(registry_id.as_str()))
        .map(|(_, chrome_id)| chrome_id.clone())
        .collect();
    if !to_uninstall.is_empty() {
        match cdp::extensions::uninstall(port, &to_uninstall).await {
            Ok(cdp::extensions::UninstallOutcome::Unsupported(reason)) => {
                sync.uninstall_unsupported = Some(reason);
            }
            Ok(cdp::extensions::UninstallOutcome::Completed(results)) => {
                for result in results {
                    match result.error {
                        None => sync.uninstalled.push(result.chrome_id),
                        Some(err) => sync.uninstall_failed.push((result.chrome_id, err)),
                    }
                }
            }
            Err(e) => sync.uninstall_connection_error = Some(e.to_string()),
        }
    }

    if !resolved.is_empty() {
        let targets: Vec<cdp::extensions::LoadTarget> = resolved
            .iter()
            .map(|ext| cdp::extensions::LoadTarget {
                registry_id: ext.registry_id.clone(),
                path: ext.path.clone(),
            })
            .collect();
        match cdp::extensions::load_unpacked(port, &targets).await {
            Ok(results) => {
                for result in results {
                    if let Some(err) = result.error {
                        sync.load_failed
                            .push((result.registry_id, result.path, err));
                        continue;
                    }
                    match result.extension_id {
                        Some(chrome_id) => {
                            sync.installed.insert(result.registry_id, chrome_id);
                        }
                        None => {
                            // already loaded：Chrome 不回传 id，仅沿用上一轮同 registry 的映射
                            if let Some(prev) = previous.get(&result.registry_id) {
                                sync.installed
                                    .insert(result.registry_id, prev.clone());
                            }
                        }
                    }
                }
            }
            Err(e) => sync.load_connection_error = Some(e.to_string()),
        }
    }
    sync
}

/// 重挂路径与启动路径（launch_and_wait 的 proxy_needed）同口径的纯判定：
/// 有 hosts 快照，或绑定套组编译后非空（有效 maps / 实例级 upstream）才需要代理。
/// 绑定空套组且无 hosts 快照的实例启动时没带 --proxy-server，重挂若起了代理会让
/// update_hosts 把实际直连的更新误计为 updated，且规则在重启前永不生效。
fn proxy_needed_for_reattach(has_hosts_snapshot: bool, bound_set: Option<&CompiledSet>) -> bool {
    has_hosts_snapshot || bound_set.is_some_and(|s| !s.is_empty())
}

/// 启动重挂代理时的快照解析：损坏 → 告警并按空表起（代理照常起来，未命中直连/
/// 上游，后台刷新会把它换掉）。与 fallback_snapshot_for 的「损坏即失败」不同：
/// 重挂发生在应用启动的同步路径，缺环境实例优于实例无代理
fn snapshot_rules_or_empty(snapshot_json: &str) -> HostRules {
    HostRules::from_snapshot_json(snapshot_json).unwrap_or_else(|e| {
        tracing::warn!("[hosts] 实例规则快照损坏，代理按空表重挂: {e}");
        HostRules::default()
    })
}

/// 快照字节来自本实例上次启动时解析并通过校验的规则（to_snapshot_json），
/// 与 reattach_proxies 同源同用法，不额外重算
fn fallback_snapshot_for(
    policy: HostsStartupPolicy,
    snapshot_json: Option<&str>,
) -> Option<HostRules> {
    if policy != HostsStartupPolicy::FallbackCache {
        return None;
    }
    let snapshot = snapshot_json?;
    match HostRules::from_snapshot_json(snapshot) {
        Ok(rules) => (!rules.is_empty()).then_some(rules),
        Err(e) => {
            tracing::warn!("[hosts] 实例规则快照损坏，fallback-cache 降级不可用: {e}");
            None
        }
    }
}

/// 是否为 `instances.cdp_port` 唯一约束冲突（留给未来 unique index 窗口兜底：
/// create 落库撞端口 → 重分配重试有限次）
fn is_cdp_port_unique_violation(e: &AppError) -> bool {
    matches!(
        e,
        AppError::Db(rusqlite::Error::SqliteFailure(err, Some(msg)))
            if err.code == rusqlite::ErrorCode::ConstraintViolation
                && err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                && msg.contains("cdp_port")
    )
}

/// CDP 端口冲突重分配：排除被占端口与 DB 已登记端口，分配新端口并同步实例对象
/// 与持久化。create 路径行未插入时 set_cdp_port 为 no-op（新端口靠 `&mut ins` 带回 INSERT）。
async fn reassign_cdp_port(
    instances: &InstanceRepository,
    ins: &mut Instance,
    occupied_port: u16,
    start: u16,
) -> Result<u16, AppError> {
    let mut used = instances.used_ports()?;
    used.insert(occupied_port);
    let fresh = port_allocator::allocate(start, &used).await?;
    instances.set_cdp_port(&ins.id, fresh)?;
    ins.cdp_port = Some(fresh);
    Ok(fresh)
}

/// insert 约束错误映射：按 extended_code 区分
/// - FOREIGNKEY（787）：instances.environment_id/login_profile_id 指向的行被并发删除 →
///   查 environments 是否存在，不存在返回 404 ENVIRONMENT_NOT_FOUND（而非误导的同名冲突）
/// - UNIQUE（2067）：同环境实例名唯一索引 → 409 INSTANCE_NAME_CONFLICT（冻结契约码）
/// 独立成函数供单测：并发竞态兜底语义不依赖完整服务装配即可验证。
fn map_insert_unique_violation(
    e: AppError,
    name: &Option<String>,
    env_id: &str,
    envs: &EnvironmentRepository,
) -> AppError {
    let AppError::Db(rusqlite::Error::SqliteFailure(err, _)) = &e else {
        return e;
    };
    if err.code != rusqlite::ErrorCode::ConstraintViolation {
        return e;
    }
    match err.extended_code {
        rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY => match envs.get(env_id) {
            Err(env_err) if env_err.code() == "ENVIRONMENT_NOT_FOUND" => env_err,
            _ => AppError::conflict(
                "ENVIRONMENT_NOT_FOUND",
                format!("环境 {env_id} 不存在或已被删除，无法创建实例"),
            ),
        },
        rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE => {
            let which = name.as_deref().unwrap_or("");
            AppError::conflict(
                "INSTANCE_NAME_CONFLICT",
                format!("实例名 {which} 在该环境内已存在"),
            )
        }
        _ => e,
    }
}

/// 启动页：记下现有 page target → `Target.createTarget(start_url)` → 关掉先前的
/// page target（Chrome 启动自带的 about:blank 等，用户不应看到两个窗口）。
///
/// 为什么先 create 后 close：先全关再开，中间存在零窗口瞬间——macOS 关最后
/// 一窗不退进程，但 Windows/Linux 上 Chrome 会在最后一个窗口关闭时退出，
/// 实例直接死掉。先开后关则始终有窗口存活。
///
/// - `about:blank`：不开新页也不关初始页（用户看到的就是空白页，关了反而
///   可能触发上述退出）；
/// - 旧页关闭失败忽略（用户可能已手动关）；
/// - createTarget 失败原样上抛（调用方按启动失败回收）。
async fn open_start_page(port: u16, start_url: &str) -> Result<(), AppError> {
    if start_url == super::settings_service::FALLBACK_START_PAGE {
        return Ok(());
    }
    let existing: Vec<String> = cdp::client::list_targets(port)
        .await?
        .into_iter()
        .filter(|t| t.target_type == "page")
        .map(|t| t.id)
        .collect();
    cdp::client::new_target(port, start_url).await?;
    for id in existing {
        let _ = cdp::client::close_target(port, &id).await;
    }
    Ok(())
}

/// 自动拉起等待 CDP 就绪的轮询间隔与总上限
const ENSURE_RUNNING_POLL_INTERVAL: Duration = Duration::from_millis(200);
const ENSURE_RUNNING_TIMEOUT: Duration = Duration::from_secs(30);

/// ensure_running 的最小依赖面（对账 + 启动）：真实实现走 InstanceService，
/// 单测用脚本化的 Fake 覆盖 Running/Starting/Stopped/并发 409 等状态分支。
trait EnsureOps {
    fn reconcile<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Instance, AppError>> + Send + 'a>>;
    fn start<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Instance, AppError>> + Send + 'a>>;
}

impl EnsureOps for InstanceService {
    fn reconcile<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Instance, AppError>> + Send + 'a>> {
        Box::pin(async move { self.reconciler.reconciled(id).await })
    }

    fn start<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Instance, AppError>> + Send + 'a>> {
        Box::pin(async move { InstanceService::start(self, id).await })
    }
}

fn auto_start_failed(id: &str, status: InstanceStatus) -> AppError {
    AppError::business(
        500,
        "INSTANCE_START_FAILED",
        format!(
            "实例 {id} 自动拉起失败：等待 CDP 就绪期间状态变为 {}",
            status.as_str()
        ),
    )
}

fn auto_start_timeout(id: &str, timeout: Duration) -> AppError {
    AppError::business(
        500,
        "INSTANCE_START_FAILED",
        format!(
            "实例 {id} 自动拉起等待 CDP 就绪超时（{}s）",
            timeout.as_secs()
        ),
    )
}

async fn wait_until_running<O: EnsureOps + ?Sized>(
    ops: &O,
    id: &str,
    poll_interval: Duration,
    timeout: Duration,
) -> Result<Instance, AppError> {
    let deadline = Instant::now() + timeout;
    loop {
        let ins = ops.reconcile(id).await?;
        match ins.status {
            InstanceStatus::Running => return Ok(ins),
            InstanceStatus::Starting => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(auto_start_timeout(id, timeout));
                }
                let remaining = deadline.saturating_duration_since(now);
                tokio::time::sleep(poll_interval.min(remaining)).await;
            }
            other => return Err(auto_start_failed(id, other)),
        }
    }
}

async fn ensure_running_with<O: EnsureOps + ?Sized>(
    ops: &O,
    id: &str,
    poll_interval: Duration,
    timeout: Duration,
) -> Result<Instance, AppError> {
    let ins = ops.reconcile(id).await?;
    match ins.status {
        InstanceStatus::Running => Ok(ins),
        InstanceStatus::Starting => wait_until_running(ops, id, poll_interval, timeout).await,
        InstanceStatus::Stopped
        | InstanceStatus::Created
        | InstanceStatus::Error
        | InstanceStatus::Crashed => match ops.start(id).await {
            Ok(ins) => Ok(ins),
            Err(e) if e.code() == "INSTANCE_ALREADY_RUNNING" => {
                // 并发请求已拿到启动权：重新对账，Running 直接返回，Starting 等同一个
                // 启动流程完成；其他状态按自动拉起失败上抛，不把竞争当失败
                let fresh = ops.reconcile(id).await?;
                match fresh.status {
                    InstanceStatus::Running => Ok(fresh),
                    InstanceStatus::Starting => {
                        wait_until_running(ops, id, poll_interval, timeout).await
                    }
                    other => Err(auto_start_failed(id, other)),
                }
            }
            Err(e) => Err(e),
        },
        InstanceStatus::Stopping => Err(AppError::conflict(
            "INSTANCE_NOT_RUNNING",
            format!("实例 {id} 正在停止，无法自动拉起"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 架构守卫：`reattach_proxies` 在 setup 里被 `block_on` 同步调用，函数体内不得出现任何
    /// 网络 I/O（hosts 拉取 / 上游建连），否则窗口、托盘、Agent API 的出现会依赖 hosts 源可达
    /// （源不可达时最长 30s × 环境数，应用像没启动）。刷新必须走 spawn 的
    /// `refresh_hosts_after_reattach`。用源码文本锁住而不是靠 review 记性
    #[test]
    fn reattach_must_not_touch_network() {
        let src = include_str!("instance_service.rs");
        let start = src
            .find("pub async fn reattach_proxies(")
            .expect("reattach_proxies 存在");
        let body = &src[start..];
        let end = body[1..]
            .find("pub async fn refresh_hosts_after_reattach(")
            .map(|i| i + 1)
            .expect("reattach 之后紧跟后台刷新函数");
        let body = &body[..end];
        let network_calls = ["resolver::resolve", "fetch_remote", "dial_via_upstream", "connect_tcp"];
        for forbidden in network_calls {
            assert!(
                !body.contains(forbidden),
                "reattach_proxies 不得调用 {forbidden}（它是同步阻塞启动路径，刷新请放到 refresh_hosts_after_reattach）"
            );
        }
        assert!(body.contains("spawn"), "刷新必须在后台任务里");
        // 重挂必须只用 DB 快照：规则经 snapshot_rules_or_empty 解析，helper 本身同样不得碰网络
        assert!(body.contains("snapshot_rules_or_empty("), "重挂必须只用 DB 快照");
        let helper = &src[src.find("fn snapshot_rules_or_empty(").expect("snapshot_rules_or_empty 存在")..];
        let helper = &helper[..helper.find("\n}").expect("helper 有结尾") + 2];
        assert!(helper.contains("from_snapshot_json"), "helper 解析的是 DB 快照");
        for forbidden in network_calls {
            assert!(!helper.contains(forbidden), "snapshot_rules_or_empty 不得调用 {forbidden}");
        }
    }

    /// 源码守卫：reattach_proxies 的「是否需要代理」判据必须与启动路径同口径——
    /// 无 hosts 快照且未绑套组/套组为空（规则全 disabled 且无 upstream）时跳过重挂。
    #[test]
    fn reattach_proxy_needed_matches_launch_criteria() {
        let src = include_str!("instance_service.rs");
        let f = method_block(src, "pub async fn reattach_proxies(");
        assert!(
            !f.contains("snapshot.is_none() && bound_set.is_none()"),
            "旧判据把绑定了空套组的实例也重挂代理，与启动路径不一致"
        );
        assert!(
            f.contains("proxy_needed_for_reattach("),
            "重挂必须用与启动路径同口径的纯函数判据"
        );

        let empty = compiled_set(None, None, None);
        let non_empty = compiled_set(
            Some(&[serde_json::json!({"protocol": "https", "host": "example.com", "path": "/*", "localDir": "/tmp/dist"})]),
            None,
            None,
        );
        assert!(empty.is_empty() && !non_empty.is_empty());
        assert!(
            !proxy_needed_for_reattach(false, Some(&empty)),
            "无 hosts 快照 + 空套组：与启动路径一致不重挂"
        );
        assert!(!proxy_needed_for_reattach(false, None), "无快照未绑套组不重挂");
        assert!(
            proxy_needed_for_reattach(false, Some(&non_empty)),
            "无 hosts 快照 + 非空套组：启动会起代理，重挂也必须重挂"
        );
        assert!(proxy_needed_for_reattach(true, Some(&empty)), "有 hosts 快照始终需要代理");
        assert!(proxy_needed_for_reattach(true, None), "有 hosts 快照未绑套组需要代理");
    }

    /// 架构守卫：绑定/解绑代理套组的顺序不变量——① 套组存在性校验必须早于落库（不能把
    /// 实例指向一个不存在的套组）；② 落库必须早于热推送（推送读的是 DB 里的绑定）；
    /// ③ 热推送只在实例存活时做；④ 推送失败不回滚落库（记 warn，下次 start 现编译）。
    /// 这些顺序靠 review 记性很容易被后续改动破坏，用源码文本锁住
    #[test]
    fn set_instance_proxy_set_orders_validation_persist_then_push() {
        let src = include_str!("instance_service.rs");
        let s = src.find("pub async fn set_instance_proxy_set(").expect("方法存在");
        let body = &src[s..];
        let e = body[1..].find("pub async fn push_proxy_policy(").map(|i| i + 1).expect("之后紧跟 push_proxy_policy");
        let f = &body[..e];
        let validate = f.find("self.proxy_sets.exists(sid)").expect("套组存在性校验");
        let not_found = f.find("\"PROXY_SET_NOT_FOUND\"").expect("404 码");
        let persist = f.find("set_proxy_set_id(&ins.id, set_id)").expect("落库");
        let alive_gate = f.find("if ins.status.is_alive_status()").expect("存活门控");
        let push = f.find("push_proxy_policy(&ins.id)").expect("热推送");
        let warn = f.find("\"proxy-set-push-failed\"").expect("推送失败记 warn");
        assert!(validate < not_found && not_found < persist, "校验早于落库");
        assert!(persist < alive_gate && alive_gate < push, "落库早于推送，且推送受存活门控");
        assert!(push < warn, "推送失败分支记 warn，不回滚（无 set_proxy_set_id 二次调用）");
        assert_eq!(f.matches("set_proxy_set_id(").count(), 1, "失败不回滚绑定：只写一次");
    }

    /// 测试用套组：maps / 上游按需组合（经编译入口构造，与生产同源）
    fn compiled_set(
        local: Option<&[serde_json::Value]>,
        remote: Option<&[serde_json::Value]>,
        upstream: Option<&serde_json::Value>,
    ) -> CompiledSet {
        compile_set(local, remote, upstream).expect("测试套组合法")
    }

    /// 生效态判定矩阵（存活 × 代理层是否推成 × 套组形态 × 页面层是否推成）：
    /// 未运行 → NotRunning；代理在跑 → Applied（页面层失败不降级）；代理未跑时只看页面层——
    /// 套组含 maps 且页面层推成 → HttpsOnly（https 已生效、明文 HTTP 待 restart），推不成 →
    /// NeedsRestart；套组只有上游（页面层无可下发）→ NeedsRestart；解绑 / 空套组两层都无事
    /// 可做 → Applied。这是「运行中但未经代理的实例不能被报成已热更新」的唯一判定点
    #[test]
    fn classify_proxy_push_matrix() {
        let local_rule = serde_json::json!({"protocol": "https", "host": "example.com", "path": "/*", "localDir": "/tmp/dist"});
        let upstream = serde_json::json!({"scheme": "http", "host": "192.0.2.10", "port": 8899});
        let unbind: Option<&CompiledSet> = None;
        let empty = compiled_set(None, None, None);
        let maps_only = compiled_set(Some(&[local_rule.clone()]), None, None);
        let upstream_only = compiled_set(None, None, Some(&upstream));
        let maps_upstream = compiled_set(Some(&[local_rule]), None, Some(&upstream));
        assert!(empty.is_empty() && !maps_only.is_empty() && !upstream_only.is_empty());

        // 未运行：与套组 / 推送结果无关
        for set in [unbind, Some(&maps_only)] {
            for proxy_pushed in [true, false] {
                for page_pushed in [true, false] {
                    assert_eq!(
                        classify_proxy_push(false, proxy_pushed, set, page_pushed),
                        ProxyPolicyPush::NotRunning,
                        "未运行 → NotRunning"
                    );
                }
            }
        }
        // 代理在跑：全部生效，页面层失败也不降级（只记 Activity warn）
        for set in [unbind, Some(&empty), Some(&maps_only), Some(&upstream_only), Some(&maps_upstream)] {
            for page_pushed in [true, false] {
                assert_eq!(
                    classify_proxy_push(true, true, set, page_pushed),
                    ProxyPolicyPush::Applied,
                    "代理在跑 → Applied（页面层结果不降级）"
                );
            }
        }
        // 代理未跑、解绑 / 空套组：两层都无事可做
        for set in [unbind, Some(&empty)] {
            for page_pushed in [true, false] {
                assert_eq!(classify_proxy_push(true, false, set, page_pushed), ProxyPolicyPush::Applied);
            }
        }
        // 代理未跑、套组含 maps：页面层推成 = 只剩明文 HTTP 待 restart；推不成 = 什么都不生效
        for set in [&maps_only, &maps_upstream] {
            assert_eq!(classify_proxy_push(true, false, Some(set), true), ProxyPolicyPush::HttpsOnly);
            assert_eq!(classify_proxy_push(true, false, Some(set), false), ProxyPolicyPush::NeedsRestart);
        }
        // 代理未跑、套组只有上游：页面层无可下发，restart 才生效
        for page_pushed in [true, false] {
            assert_eq!(classify_proxy_push(true, false, Some(&upstream_only), page_pushed), ProxyPolicyPush::NeedsRestart);
        }
        // 披露字符串 = REST / MCP / CLI 共用的契约值
        assert_eq!(serde_json::to_value(ProxyPolicyPush::Applied).unwrap(), "applied");
        assert_eq!(serde_json::to_value(ProxyPolicyPush::HttpsOnly).unwrap(), "https-only");
        assert_eq!(serde_json::to_value(ProxyPolicyPush::NeedsRestart).unwrap(), "needs-restart");
        assert_eq!(serde_json::to_value(ProxyPolicyPush::NotRunning).unwrap(), "not-running");
    }

    /// 方法源码片段：从 `start`（签名片段）到方法自身的收尾 `    }`（4 空格缩进 = impl 内
    /// 一级成员的闭合；嵌套块缩进更深不会被误认），供架构守卫按文本锁顺序
    fn method_block<'a>(src: &'a str, start: &str) -> &'a str {
        let s = src.find(start).unwrap_or_else(|| panic!("{start} 存在"));
        let body = &src[s..];
        let e = body.find("\n    }\n").expect("方法收尾存在");
        &body[..e + "\n    }\n".len()]
    }

    /// 架构守卫：热推生效态必须一路披露到使用者——① push_proxy_policy 以 classify_proxy_push
    /// 收尾（不能把 pushed 布尔直接返回，否则运行中无代理的实例会被当成「无需处理」），页面层
    /// 只对 Running 实例下发、其失败不中断（`.is_ok()` 而非 `?`：代理层结果不回滚），代理未跑时
    /// 跳过集合为空（hosts 不在场，DB 快照可能是残留）；② set_instance_proxy_set 的半生效
    /// （HttpsOnly）与不生效（NeedsRestart）分支都记 Activity + tracing；③ push_proxy_policy_to_bound
    /// 三桶各归各位（= 响应 appliedTo / httpsOnly / needsRestart），Err 记 warn 而非静默丢弃
    #[test]
    fn proxy_policy_push_states_are_disclosed() {
        let src = include_str!("instance_service.rs");
        // ①
        let f = method_block(src, "pub async fn push_proxy_policy(");
        let classify = f.find("Ok(classify_proxy_push(").expect("以判定函数收尾");
        let tail = &f[classify..];
        for arg in ["ins.status.is_alive_status(),", "pushed,", "set.as_ref(),", "page_pushed,"] {
            assert!(tail.contains(arg), "四态由 存活 × 代理层 × 套组形态 × 页面层 判定，缺 {arg}");
        }
        assert!(!f.contains("Ok(maps_pushed || upstream_pushed)"), "不能把布尔直接当结果返回");
        let gate = f.find("if ins.status == InstanceStatus::Running {").expect("页面层只对 Running 实例下发（ensure 的 Running 前置）");
        let no_proxy_hosts = f.find("HostRules::default()").expect("代理未跑 → 跳过集合为空");
        let push = f.find("self.push_page_maps(&ins, set.as_ref(), &hosts).await.is_ok()").expect("页面层下发");
        assert!(gate < no_proxy_hosts && no_proxy_hosts < push, "hosts 取值与下发都在 Running 门控之内，取值在下发之前");
        // ②
        let f = method_block(src, "pub async fn set_instance_proxy_set(");
        for (branch, activity, trace) in [
            ("Ok(ProxyPolicyPush::NeedsRestart) =>", "\"proxy-set-needs-restart\"", "[proxy] 实例 {} 运行中但未经代理，"),
            ("Ok(ProxyPolicyPush::HttpsOnly) =>", "\"proxy-set-https-only\"", "[proxy] 实例 {} 运行中但未经代理：HTTPS"),
        ] {
            let b = f.find(branch).unwrap_or_else(|| panic!("{branch} 分支"));
            let a = f.find(activity).expect("记 Activity");
            let t = f.find(trace).expect("tracing::info!");
            assert!(b < a && b < t, "Activity 与 tracing 都在 {branch} 分支内");
        }
        // ③
        let f = method_block(src, "pub async fn push_proxy_policy_to_bound(");
        assert!(
            f.contains("Ok(ProxyPolicyPush::Applied) => out.applied_to.push(id)"),
            "appliedTo 只含全部生效的实例"
        );
        assert!(
            f.contains("Ok(ProxyPolicyPush::HttpsOnly) => out.https_only.push(id)"),
            "httpsOnly 单独分桶"
        );
        assert!(
            f.contains("Ok(ProxyPolicyPush::NeedsRestart) => out.needs_restart.push(id)"),
            "needsRestart 单独分桶"
        );
        assert!(!f.contains("unwrap_or(false)"), "Err / 推不动不能一律折成 false 静默丢弃");
    }

    /// 已死会话错误的识别（纯函数）：只有 CDP -32001（Chrome 侧 session 已不存在）算——
    /// 连接级 / 前置条件失败必须仍按真失败处理
    #[test]
    fn dead_session_error_is_recognized_narrowly() {
        let dead = AppError::business(500, "CDP_COMMAND_FAILED", "CDP 命令 Fetch.enable 被拒绝: -32001 Session with given id not found.");
        assert!(is_dead_session_error(&dead));
        for alive in [
            AppError::business(500, "CDP_COMMAND_FAILED", "CDP 命令发送失败: Trying to work with closed connection"),
            AppError::conflict("PAGE_SERVICE_UNAVAILABLE", "实例未在运行"),
            AppError::business(500, "CDP_COMMAND_FAILED", "CDP 命令 CSS.enable 超时（15000ms）"),
        ] {
            assert!(!is_dead_session_error(&alive), "不得把真失败当成已死会话: {alive}");
        }
    }

    /// 架构守卫：页面层下发失败的纪律——单次下发（push_page_maps_once）只做 maps → set /
    /// 无 maps → clear；push_page_maps 对「只剩已死会话」的错误等一拍重试一次，仍只剩已死会话
    /// 就按已下发处理（info，不记 warn）；其它错误才记 warn + Activity `proxy-set-cdp-failed`
    /// 并把错误原样返回（不吞）；三个调用点都不得用 `?` 把它变成整体失败：绑定/保存路径
    /// （push_proxy_policy）按 `.is_ok()` 参与判态、代理层结果不回滚；启动路径与 hosts 热更新
    /// 路径 `let _ =` 忽略（启动必须成功、hosts 已生效的事实不因页面层失败而回滚）
    #[test]
    fn page_push_failure_is_recorded_and_never_fails_the_caller() {
        let src = include_str!("instance_service.rs");
        let once = method_block(src, "async fn push_page_maps_once(");
        assert!(
            once.contains(".set_proxy_maps(") && once.contains(".clear_proxy_maps(&ins.id).await"),
            "maps → set_proxy_maps，无 maps → clear_proxy_maps"
        );
        assert!(!once.contains("?;"), "单次下发不得对结果用 ?（失败交给外层记录 / 重试）");
        let f = method_block(src, "async fn push_page_maps(");
        let first = f.find("self.push_page_maps_once(ins, set, hosts).await").expect("首次下发");
        let retry_gate = f.find("if result.as_ref().err().is_some_and(is_dead_session_error) {").expect("只剩已死会话才重试");
        let delay = f.find("tokio::time::sleep(PAGE_PUSH_RETRY_DELAY).await").expect("给 detach 事件落地留一拍");
        let retry = f.rfind("self.push_page_maps_once(ins, set, hosts).await").expect("重试一次");
        let dead_arm = f.find("Err(e) if is_dead_session_error(&e) =>").expect("已死会话分支");
        let info = dead_arm + f[dead_arm..].find("tracing::info!(").expect("已死会话只记 info");
        let dead_ok = dead_arm + f[dead_arm..].find("Ok(())").expect("已死会话按已下发处理");
        let err_arm = f.find("Err(e) => {").expect("真失败分支");
        let warn = f.find("tracing::warn!(").expect("记 warn");
        let activity = f.find("\"proxy-set-cdp-failed\"").expect("记 Activity");
        assert!(
            first < retry_gate && retry_gate < delay && delay < retry && retry < dead_arm && dead_arm < dead_ok && dead_ok < err_arm,
            "顺序：首推 → 只剩已死会话 → 等待 → 重试 → 已死会话分支（info + Ok）→ 真失败分支"
        );
        assert!(dead_arm < info && info < dead_ok, "已死会话分支内 info 在前、Ok 在后");
        assert!(err_arm < warn && err_arm < activity, "warn 与 Activity 都在真失败分支内");
        assert_eq!(f.matches("push_page_maps_once(").count(), 2, "恰好重试一次（不无限重试）");
        assert!(f.contains("\n                Err(e)\n            }"), "真失败把错误原样返回，不在 helper 内吞掉");
        // 调用点（只看生产代码，测试文本里的字面量不算）：恰好三处（绑定/保存、启动、hosts 热更新），
        // 均不以 ? 传播
        let prod = &src[..src.find("#[cfg(test)]").expect("tests 模块边界")];
        let mut ignored_sites = 0;
        let mut judged_sites = 0;
        for (i, _) in prod.match_indices(".push_page_maps(") {
            // 语句尾部 = `.await` 之后到首个空白：`.await.is_ok()`（判态）或 `.await;`（丢弃）
            let rest = &prod[i..];
            let awaited = &rest[rest.find(".await").expect("调用点必须 await")..];
            let tail_end = awaited.find(char::is_whitespace).unwrap_or(awaited.len());
            let (call, tail) = (&rest[..rest.len() - awaited.len() + tail_end], &awaited[..tail_end]);
            assert!(!call.contains('?'), "调用点不得用 ? 传播页面层失败: {call}");
            if tail == ".await.is_ok()" {
                judged_sites += 1;
            } else {
                assert_eq!(tail, ".await;", "调用点要么按 is_ok() 判态、要么丢弃结果");
                assert!(prod[..i].trim_end().ends_with("let _ = self"), "启动与 hosts 路径显式 let _ = 丢弃结果");
                ignored_sites += 1;
            }
        }
        assert_eq!((judged_sites, ignored_sites), (1, 2), "绑定/保存路径判态 1 处；启动与 hosts 热更新路径忽略结果 2 处");
    }

    /// 架构守卫：启动路径的页面层下发必须在置 running **之后**（page 连接以 Running 为前置，
    /// 早于它必 409），且不受 `proxy_needed` 门控——https 的 maps 恰恰在「无 hosts、无代理」
    /// 的实例上也要生效（Chrome 不带 --proxy-server 也能在页面层命中）；下发之后不得再有
    /// 失败回收（return Err / mark_error / cleanup_failed_launch）：启动成功不因 CDP 失败而回滚
    #[test]
    fn launch_pushes_page_maps_after_running_mark_without_failing_launch() {
        let src = include_str!("instance_service.rs");
        let f = method_block(src, "async fn launch_and_wait(");
        let running = f.find("status: Some(InstanceStatus::Running),").expect("置 running");
        let push = f.find(".push_page_maps(ins, bound_set.as_ref(), &rules.unwrap_or_default())").expect("启动后下发页面层");
        assert!(running < push, "页面层下发在置 running 之后");
        let head = f[..push].trim_end();
        assert!(head.ends_with("let _ = self"), "下发结果被忽略（let _ =），不以 ? 影响启动结果");
        let tail = &f[push..];
        for forbidden in ["return Err", "mark_error(", "cleanup_failed_launch(", "terminate("] {
            assert!(!tail.contains(forbidden), "页面层下发之后不得再有失败回收: {forbidden}");
        }
        // 无条件：下发前紧邻的是诊断 watcher 的 spawn（函数收尾段），两者之间没有任何分支
        let diagnostics = f.find("self.diagnostics.spawn(&ins.id, cdp_port);").expect("诊断 watcher");
        assert!(diagnostics < push, "下发在置 running 之后的收尾段");
        assert!(!f[diagnostics..push].contains("if "), "下发不受任何条件门控（含 proxy_needed）");
    }

    /// 架构守卫：hosts 热更新成功替换后对存活实例重推页面层 maps（hosts 跳过集合随之更换），
    /// 且 skipped 的判定不变——仍是「无代理」（Chrome 不带 --proxy-server 的新规则对它不生效）
    #[test]
    fn hosts_update_resyncs_page_maps_and_keeps_skipped_semantics() {
        let src = include_str!("instance_service.rs");
        let f = method_block(src, "async fn update_hosts_runtime_inner(");
        let update = f.find("if self.proxies.update_hosts(&i.id, rules) {").expect("代理层整表替换");
        let snapshot = f.find("host_rules: Some(snapshot.clone()),").expect("快照写回");
        let push = f.find(".push_page_maps(i, set.as_ref(), rules).await;").expect("页面层重推");
        let skipped = f.find("} else if !rules.is_empty() {").expect("skipped 判定");
        assert!(
            update < snapshot && snapshot < push && push < skipped,
            "重推在代理层替换与快照写回之后、skipped 分支之前（即只在替换成功的分支内）"
        );
        let set = f.find("let set = self.resolve_bound_proxy_set(i);").expect("按实例当前绑定的套组重推");
        assert!(set < push, "先读绑定套组再下发");
        assert!(f[update..skipped].contains("let _ = self"), "页面层失败不改变 hosts 已生效的事实");
    }

    /// 架构守卫：实例删除不清页面层套组登记的理由——PageService::forget 已顺手清掉服务级
    /// 登记表（否则反复建/删实例会让登记表累积）。锁住 delete 调 forget、forget 清 proxy_maps
    /// 两端，任一端被改掉都要重新审视另一端
    #[test]
    fn delete_clears_page_proxy_maps_via_forget() {
        let src = include_str!("instance_service.rs");
        let delete = method_block(src, "pub async fn delete(");
        let row = delete
            .find("delete_row(&self.instances, &self.launch, id)?;")
            .expect("delete 走 delete_row（活着复检 + 失主 + CAS 删行）");
        let forget = delete.find("self.page.forget(id);").expect("delete 调 PageService::forget");
        assert!(row < forget, "forget 在删行之后（删行成功才丢弃运行态）");
        let f = { 
            let s = src.find("fn delete_row(").expect("delete_row 存在");
            let rest = &src[s..];
            let e = rest.find("\n}\n").expect("delete_row 收尾");
            &rest[..e]
        };
        assert!(f.contains("instances.delete_if_not_alive(id)?"), "delete_row 内含 CAS 删行");
        let page = include_str!("page_service/mod.rs");
        let f = method_block(page, "pub fn forget(");
        let watched = f.find("self.watched.lock().unwrap().remove(ins_id)").expect("摘 Watched");
        let maps = f.find("self.proxy_maps.lock().unwrap().remove(ins_id)").expect("清页面层套组登记");
        assert!(watched < maps, "forget 内同时清 Watched 与 proxy_maps");
    }

    /// 架构守卫：启动链路里「代理是否必须起」= 有 hosts ‖ 有套组；且 LaunchSpec.proxy_port
    /// 与 proxies.start 必须用同一个判定，不能一个看 hosts 一个看套组（否则 Chrome 不带
    /// --proxy-server 而代理在跑，或反之）
    #[test]
    fn launch_proxy_decision_is_single_sourced() {
        let src = include_str!("instance_service.rs");
        let s = src.find("async fn launch_and_wait(").expect("launch_and_wait 存在");
        let body = &src[s..];
        let e = body[1..].find("pub async fn get(").map(|i| i + 1).expect("函数边界");
        let f = &body[..e];
        let decision = f.find("let proxy_needed =").expect("单一判定");
        assert!(f[decision..].contains("rules.is_some() || bound_set.as_ref().is_some_and(|s| !s.is_empty())"), "判定 = hosts ‖ 套组非空");
        assert!(f.contains("proxy_port: if proxy_needed { ins.proxy_port } else { None }"), "LaunchSpec 用同一判定");
        let gate = f.find("if proxy_needed {").expect("start 受同一判定门控");
        let start = f.find("self.proxies.start(&ins.id, proxy_port, config)").expect("proxies.start");
        assert!(decision < gate && gate < start, "start 在判定与门控之后");
        // 代理先于 spawn：Chrome 带 --proxy-server 启动，代理必须已在监听
        let spawn = f.find("self.process.launch(&spec)").expect("spawn");
        assert!(start < spawn, "proxies.start 必须早于 process.launch");
    }

    /// hosts 启动降级策略（纯函数分支）：strict 失败即失败；fallback-cache 用非空快照；
    /// 无快照 / 空快照 / 损坏快照仍失败（不静默起「缺环境」实例）
    #[test]
    fn hosts_startup_policy_fallback_uses_snapshot_only_when_valid() {
        let snapshot = HostRules::parse("10.1.1.1 fallback.example.com\n").to_snapshot_json();
        assert!(
            fallback_snapshot_for(HostsStartupPolicy::Strict, Some(&snapshot)).is_none(),
            "strict 失败即失败，即使有快照也不用"
        );
        let rules = fallback_snapshot_for(HostsStartupPolicy::FallbackCache, Some(&snapshot))
            .expect("fallback-cache 且快照非空 → 用快照");
        assert_eq!(rules.lookup("fallback.example.com"), Some("10.1.1.1"));
        assert!(fallback_snapshot_for(HostsStartupPolicy::FallbackCache, None).is_none(), "无快照仍失败");
        assert!(
            fallback_snapshot_for(HostsStartupPolicy::FallbackCache, Some("{}")).is_none(),
            "空快照仍失败"
        );
        assert!(
            fallback_snapshot_for(HostsStartupPolicy::FallbackCache, Some("not json")).is_none(),
            "损坏快照仍失败"
        );
    }

    /// 架构守卫：launch_and_wait 的 hosts 失败分支必须接上策略并用快照降级时打标
    #[test]
    fn launch_fallback_is_wired_and_tagged() {
        let src = include_str!("instance_service.rs");
        let start = src.find("async fn launch_and_wait(").expect("launch_and_wait 存在");
        let body = &src[start..];
        let end = body[1..]
            .find("pub async fn get(")
            .map(|i| i + 1)
            .expect("launch_and_wait 之后紧跟 get");
        let body = &body[..end];
        assert!(body.contains("fallback_snapshot_for("), "失败分支需走策略决策");
        assert!(body.contains("\"hosts-fallback-used\""), "用快照时需记 Activity 打标");
        assert!(body.contains("tracing::warn!"), "用快照时需 warn 日志");
        assert!(body.contains("HostsStartupPolicy::from_db"), "策略从设置读取");
    }

    /// 架构守卫（方案 D 的死锁关键顺序）：stop / stop_all_for_env / 退出 watcher 回调里
    /// 「预登记」必须早于「进程可能退出」（terminate / spawn 之后由 watcher 登记），
    /// CAS 输者必须「先注销（drop guard）再 wait_idle」——反了会等自己永久挂起；
    /// watcher 回调里 begin_promote 必须在 spawn 之前（spawn 只入队，任务体内才登记会开窗口）。
    /// 这些顺序靠 review 记性很容易在后续改动中被破坏，用源码文本锁住
    #[test]
    fn stop_paths_register_before_terminate_and_unregister_before_wait() {
        let src = include_str!("instance_service.rs");
        let body = |start: &str, end: &str| {
            let s = src.find(start).unwrap_or_else(|| panic!("{start} 存在"));
            let body = &src[s..];
            let e = body.find(end).expect("函数边界存在");
            &body[..e]
        };
        for (name, start, end) in [
            ("stop", "pub async fn stop(", "pub async fn stop_all_for_env("),
            ("stop_all_for_env", "pub async fn stop_all_for_env(", "pub async fn restart("),
        ] {
            let f = body(start, end);
            let begin = f.find("begin_promote").expect("终止前预登记");
            let shutdown = f.find("shutdown_gracefully(").expect("优雅关闭调用");
            assert!(begin < shutdown, "{name}: 预登记必须早于终止动作（shutdown_gracefully）");
            let stopping = f.find("on_instance_stopping(").expect("Cookie 导出");
            assert!(stopping < begin, "{name}: Cookie 导出必须早于终止（进程一走 CDP 就不可用）");
            let cas = f.find("mark_stopped_if_alive").unwrap();
            let drop_guard = f.find("drop(").unwrap();
            let wait = f.find("wait_idle()").unwrap();
            assert!(cas < drop_guard, "{name}: 先 CAS 判定输赢");
            assert!(drop_guard < wait, "{name}: CAS 输者必须先注销自己的预登记再 wait_idle（反了会等自己）");
            assert!(f.matches("wait_idle()").count() >= 2, "{name}: sessions 与 profiles 两个 wait_idle 都要等");
            // `drop(g)` 只能出现在 CAS 输的 else-if 分支里，且只出现一次：若有人在 CAS 赢的分支
            // （内联 on_instance_stopped 持 vault_lock 期间）误加 drop(g)，上方「第一个 drop( 在 wait 之前」
            // 照样成立，但等待方会在内联 promote 拿锁前通过——窗口重现
            let else_if = f.find("else if let Some(g) = inflight").expect("{name}: CAS 输的 else-if 分支存在");
            assert_eq!(f.matches("drop(g)").count(), 1, "{name}: drop(g) 只允许出现一次");
            assert!(else_if < f.find("drop(g)").unwrap(), "{name}: drop(g) 必须在 CAS 输的 else-if 分支内，CAS 赢的分支不得注销");
        }
        // 优雅关闭 helper 内部：CDP Browser.close 早于 TERM/KILL 回退，锁清理在 terminate 之后
        // （且只在确认已退出后清——alive() 分支见下方行为测试）
        let graceful = body("async fn shutdown_gracefully(", "pub async fn stop(");
        let close = graceful.find("close_browser(").expect("CDP 优雅关闭");
        let terminate = graceful.find("terminate(pid)").expect("TERM/KILL 回退");
        let clear = graceful.find("clear_singleton_locks(").expect("Singleton 锁清理");
        assert!(close < terminate, "Browser.close 必须先于 terminate 尝试");
        assert!(terminate < clear, "锁清理必须在 terminate 之后");
        assert!(graceful.find("alive()").is_some(), "锁清理必须受存活检查守护");
        // 退出 watcher 回调：begin_promote 在 spawn 之前；CAS 输的分支直接 return、不碰登记
        let watcher = body("fn attach_exit_watcher(", "async fn launch_abort(");
        let cas_lost_return = watcher.find("if !won").unwrap();
        let begin = watcher.find("begin_promote").unwrap();
        let spawn = watcher.find("tauri::async_runtime::spawn").unwrap();
        assert!(cas_lost_return < begin, "watcher: CAS 输的分支在登记之前 return（不注销 stop 的预登记）");
        assert!(begin < spawn, "watcher: 登记必须同步早于 spawn");
        // reconciler：预登记早于 terminate，且只注销不等待
        let reconciler = include_str!("reconciler.rs");
        let s = reconciler.find("async fn check_tabs_closed(").unwrap();
        let f = &reconciler[s..];
        let e = f[1..].find("fn mark_dead(").map(|i| i + 1).unwrap();
        let f = &f[..e];
        assert!(f.find("begin_promote").unwrap() < f.find("terminate(pid)").unwrap(), "reconciler: 预登记早于 terminate");
        assert!(!f.contains("wait_idle()"), "reconciler 在 GET 读路径里只注销、不等待");
        assert!(f.contains("drop(inflight)"), "reconciler: 结束前注销预登记");
        // launch_and_wait / delete：wait_idle 在内核定位 / remove_dir_all 之前
        let launch = body("async fn launch_and_wait(", "pub async fn get(");
        assert!(launch.find("wait_idle()").unwrap() < launch.find("chrome.locate()").unwrap(), "launch_and_wait: 等待在内核定位之前");
        let delete = body("pub async fn delete(", "pub fn prune_orphan_generated_extensions(");
        assert!(delete.find("wait_idle()").unwrap() < delete.find("remove_dir_all(dir)").unwrap(), "delete: 等待在删目录之前");
        // 环境删除是另一条删实例 profile 目录的路径（F-D-01 覆盖缺口）：reconciler 关窗路径在
        // 内联 promote 之前就已 CAS 置 stopped，三项预检全过时 promote 可能仍在复制。
        // wait_idle 必须在 count_running_by_env 预检之前（预检看到的是等待后的状态）且早于 remove_dir_all；
        // 函数必须是 async——同步 fn 里的 wait_idle 没有 .await 等于没等
        let env_service = include_str!("environment_service.rs");
        let s = env_service.find("pub async fn delete(").expect("environment_service::delete 必须是 async fn");
        let env_delete = &env_service[s..];
        let e = env_delete[1..].find("fn emit(").map(|i| i + 1).expect("delete 之后的函数边界存在");
        let env_delete = &env_delete[..e];
        let sessions_wait = env_delete.find("sessions.wait_idle().await").expect("env delete: 等在途 promote");
        let profiles_wait = env_delete.find("profiles.wait_idle().await").expect("env delete: 等在途固化");
        assert!(sessions_wait < env_delete.find("count_running_by_env").unwrap(), "env delete: 等待必须在 count_running_by_env 预检之前");
        assert!(profiles_wait < env_delete.find("remove_dir_all").unwrap(), "env delete: 等待在删实例目录之前");
        assert!(env_delete.matches("remove_dir_all").count() >= 2, "env delete: 实例 profile 目录与环境根目录都要删（边界识别正确）");
    }
    use crate::infrastructure::db::client::{init_pool, DbPool};
    use crate::infrastructure::db::schema::init_schema;

    /// 最小装配：仅仓储层（临时 DB），不构造 InstanceService。
    /// 取舍说明：InstanceService → Reconciler → Activity 依赖 tauri AppHandle（进程
    /// 事件出口），单元测试拿不到；因此收敛为
    /// 「list_all + 孤儿环境名回退」的等价验证。resolve_environment_name 即
    /// list() 内联使用的生产代码，非测试副本；对账循环与 list_by_env 同构、无新增分支。
    struct Ctx {
        pool: DbPool,
        envs: EnvironmentRepository,
        instances: InstanceRepository,
    }

    fn setup() -> Ctx {
        let dir = std::env::temp_dir().join(format!("cem-ins-svc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = init_pool(&dir.join("test.db")).unwrap();
        init_schema(&pool).unwrap();
        Ctx {
            pool: pool.clone(),
            envs: EnvironmentRepository::new(pool.clone()),
            instances: InstanceRepository::new(pool),
        }
    }

    fn sample_ins(id: &str, env_id: &str, created_at: i64) -> Instance {
        Instance {
            id: id.into(),
            name: None,
            environment_id: env_id.into(),
            login_profile_id: None,
            profile_dir: "/tmp/cem-instance-test-profile".into(),
            pid: None,
            cdp_port: Some(9333),
            proxy_port: None,
            color: None,
            proxy_set_id: None,
            status: InstanceStatus::Stopped,
            host_rules: None,
            browser_version: None,
            started_at: None,
            stopped_at: None,
            created_at,
            updated_at: created_at,
        }
    }

    fn sample_env(id: &str, name: &str) -> Environment {
        Environment {
            id: id.into(),
            name: name.into(),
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
        }
    }

    /// 孤儿行回退：一个实例指向已删环境 → 全量 2 条，孤儿行 environment_name == env_id。
    /// 注意：DB 开了外键约束，且生产删环境走应用层级联（environment_service::delete
    /// 先清实例行），孤儿行只可能来自异常路径/历史数据——故测试在持连接上临时关 FK
    /// 直接制造孤儿行（用后恢复），验证的是 list() 的防御性回退而非常规删除路径。
    #[test]
    fn list_resolves_names_with_orphan_fallback() {
        let ctx = setup();
        ctx.envs.insert(&sample_env("env_alive", "qa-a")).unwrap();
        ctx.envs.insert(&sample_env("env_gone", "qa-b")).unwrap();
        ctx.instances
            .insert(&sample_ins("ins_a", "env_alive", 1))
            .unwrap();
        ctx.instances
            .insert(&sample_ins("ins_b", "env_gone", 2))
            .unwrap();
        // 绕过外键直接删环境行，复现「实例行的 environment_id 悬挂」的孤儿场景
        let guard = ctx.pool.get().unwrap();
        guard.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        guard
            .execute("DELETE FROM environments WHERE id = 'env_gone'", [])
            .unwrap();
        guard.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        drop(guard);

        let all = ctx.instances.list_all().unwrap();
        assert_eq!(all.len(), 2, "环境删除不清实例行，全量列表应返回 2 条");
        let names: Vec<(String, String)> = all
            .iter()
            .map(|ins| {
                (
                    ins.id.clone(),
                    InstanceService::resolve_environment_name(&ctx.envs, &ins.environment_id),
                )
            })
            .collect();
        assert_eq!(names[0], ("ins_a".into(), "qa-a".into()), "正常行取环境名");
        assert_eq!(
            names[1],
            ("ins_b".into(), "env_gone".into()),
            "孤儿行回退 env_id"
        );
    }

    /// InstanceView 序列化契约：flatten 平铺 + environmentName camelCase
    #[test]
    fn instance_view_serializes_flat_camel_case() {
        let view = InstanceView {
            instance: sample_ins("ins_a", "env_alive", 1),
            environment_name: "qa-a".into(),
        };
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["environmentName"], "qa-a");
        assert_eq!(
            json["environmentId"], "env_alive",
            "Instance 字段平铺且 camelCase"
        );
        assert!(json.get("instance").is_none(), "不得出现嵌套 instance 键");
        assert_eq!(json["name"], serde_json::Value::Null, "未命名实例 name 序列化为 null");
    }

    /// 兜底映射：UNIQUE（2067）→ 409 INSTANCE_NAME_CONFLICT；
    /// FK（787）→ 查环境是否存在 → 404 ENVIRONMENT_NOT_FOUND；
    /// 非约束的 DB 错误原样透传（不吞错、不误归类）。
    #[test]
    fn insert_unique_violation_maps_to_409_conflict() {
        let ctx = setup();
        ctx.envs.insert(&sample_env("env_a", "qa-a")).unwrap();
        let constraint = AppError::Db(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::ConstraintViolation,
                extended_code: rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE,
            },
            Some("UNIQUE constraint failed: instances.environment_id, instances.name".into()),
        ));
        let mapped = map_insert_unique_violation(
            constraint,
            &Some("task-1".into()),
            "env_a",
            &ctx.envs,
        );
        assert_eq!(mapped.status(), 409);
        assert_eq!(mapped.code(), "INSTANCE_NAME_CONFLICT");
        assert!(mapped.to_string().contains("task-1"), "message 携带冲突名");

        let other = AppError::Db(rusqlite::Error::InvalidColumnName("x".into()));
        let passed = map_insert_unique_violation(
            other,
            &Some("task-1".into()),
            "env_a",
            &ctx.envs,
        );
        assert_eq!(passed.status(), 500, "非约束错误原样透传（Db 默认 500）");
    }

    /// FK 冲突（环境被并发删除）不得误映射为同名 409：走真实 DB 制造 FK 失败，
    /// 验证映射为 404 ENVIRONMENT_NOT_FOUND。
    #[test]
    fn insert_fk_violation_maps_to_environment_not_found() {
        let ctx = setup();
        ctx.envs.insert(&sample_env("env_gone", "gone")).unwrap();
        ctx.envs.delete("env_gone").unwrap();
        let mut ins = sample_ins("ins_fk", "env_gone", 1);
        ins.name = Some("task-1".into());
        let raw = ctx.instances.insert(&ins).unwrap_err();
        let mapped =
            map_insert_unique_violation(raw, &ins.name, "env_gone", &ctx.envs);
        assert_eq!(mapped.status(), 404);
        assert_eq!(mapped.code(), "ENVIRONMENT_NOT_FOUND");
        assert_ne!(mapped.code(), "INSTANCE_NAME_CONFLICT");
    }

    /// 并发 create 端口分配回归：同一把 cdp_port_lock 串行「读 used → allocate → insert」
    /// 时两个并发任务拿到不同端口且都落库（无锁时两者会读到同一 used 集 → 同端口）。
    #[tokio::test]
    async fn concurrent_port_allocation_under_lock_yields_distinct_ports() {
        let ctx = Arc::new(setup());
        ctx.envs.insert(&sample_env("env_c", "concurrency")).unwrap();
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let mut handles = Vec::new();
        for i in 0..2 {
            let ctx = Arc::clone(&ctx);
            let lock = Arc::clone(&lock);
            handles.push(tokio::spawn(async move {
                let _guard = lock.lock().await;
                let used = ctx.instances.used_ports().unwrap();
                let port = port_allocator::allocate(42222, &used).await.unwrap();
                let mut ins = sample_ins(&format!("ins_c{i}"), "env_c", 100);
                ins.cdp_port = Some(port);
                ctx.instances.insert(&ins).unwrap();
                port
            }));
        }
        let p0 = handles.remove(0).await.unwrap();
        let p1 = handles.remove(0).await.unwrap();
        assert_ne!(p0, p1, "并发 create 不得拿到同一 CDP 端口");
        let ports = ctx.instances.used_ports().unwrap();
        assert!(ports.contains(&p0) && ports.contains(&p1));
        // 源码守卫：create 的锁必须覆盖 used_ports → ensure_port_ready → insert
        let src = include_str!("instance_service.rs");
        let cd = src.find("pub async fn create(").unwrap();
        let body = &src[cd..];
        let lock_at = body.find("self.cdp_port_lock.lock().await").expect("create 持锁");
        let used_at = body.find("self.instances.used_ports()").expect("读 used_ports");
        let ensure_at = body.find("self.ensure_port_ready(&mut draft)").expect("端口预检");
        let insert_at = body.find("self.instances.insert(&draft)").expect("落库");
        assert!(lock_at < used_at && used_at < ensure_at && ensure_at < insert_at);
    }

    /// 端口被他人占用时重分配并持久化：新端口 != 被占端口，实例对象与 DB 同步更新；
    /// draft（未落库行）只更新内存对象的 cdp_port。
    #[tokio::test]
    async fn reassign_cdp_port_skips_occupied_and_persists() {
        let ctx = setup();
        ctx.envs.insert(&sample_env("env_r", "reassign")).unwrap();
        let mut ins = sample_ins("ins_r", "env_r", 1);
        ins.cdp_port = Some(44222);
        ctx.instances.insert(&ins).unwrap();
        let fresh = reassign_cdp_port(&ctx.instances, &mut ins, 44222, 44222)
            .await
            .unwrap();
        assert_ne!(fresh, 44222, "必须避开被占端口");
        assert_eq!(ins.cdp_port, Some(fresh), "实例对象同步新端口");
        assert_eq!(
            ctx.instances.get("ins_r").unwrap().cdp_port,
            Some(fresh),
            "已存在行持久化新端口"
        );
        // create 草稿路径：行未插入，UPDATE 为 no-op，仅带回内存对象
        let mut draft = sample_ins("ins_draft", "env_r", 1);
        draft.cdp_port = Some(44222);
        let fresh2 = reassign_cdp_port(&ctx.instances, &mut draft, 44222, 44222)
            .await
            .unwrap();
        assert_eq!(draft.cdp_port, Some(fresh2));
        assert_ne!(fresh2, fresh, "used_ports 含已落库的新端口，不能重分");
    }

    /// 失败收尾顺序的行为不变量：先 mark_error_if_starting 置 error 后，退出 watcher
    /// 的 mark_stopped_if_alive 必须抢不到（error 不在存活态白名单），状态保持 error。
    #[test]
    fn mark_error_wins_over_watcher_stop_cas() {
        let ctx = setup();
        ctx.envs.insert(&sample_env("env_e", "errors")).unwrap();
        let mut ins = sample_ins("ins_err", "env_e", 1);
        ins.status = InstanceStatus::Starting;
        ins.pid = Some(4242);
        ctx.instances.insert(&ins).unwrap();
        assert!(
            ctx.instances.mark_error_if_starting("ins_err").unwrap(),
            "starting → error CAS 成功"
        );
        assert!(
            !ctx.instances.mark_stopped_if_alive("ins_err", 999).unwrap(),
            "error 非存活态，watcher 不得覆盖成 stopped"
        );
        let got = ctx.instances.get("ins_err").unwrap();
        assert_eq!(got.status, InstanceStatus::Error);
        assert_eq!(got.stopped_at, None, "watcher 的 stopped_at 未写入");
    }

    /// 源码守卫：启动失败/失主的收尾只允许走 fail_launch（→ launch_abort）这一条路：
    /// - 所有失败分支统一 `self.fail_launch(&ins.id, gen, ...)`，launch_and_wait 内不再有裸的
    ///   mark_error / proxies.shutdown / cleanup_failed_launch / process.terminate（否则必有一条
    ///   分支忘加代次守卫，旧代就能破坏新代）；
    /// - launch_abort 内顺序：置 error（同一临界区内判代次 + CAS）→ terminate 自己 spawn 的
    ///   pid（失主时也必须回收，否则孤儿 Chrome 与新代共用 profile）→ 仅当代理仍归本代
    ///   （take_proxy 原子取权）才 shutdown（不关新代代理）。
    #[test]
    fn launch_failure_paths_stop_proxy_and_mark_error_before_terminate() {
        let src = include_str!("instance_service.rs");
        let s = src.find("async fn launch_and_wait(").unwrap();
        let body = &src[s..];
        let e = body[1..].find("pub async fn get(").map(|i| i + 1).unwrap();
        let body = &body[..e];

        for forbidden in [
            "self.mark_error(",
            "cleanup_failed_launch(",
            "self.proxies.shutdown(&ins.id).await",
            "self.process.terminate(",
        ] {
            assert!(
                !body.contains(forbidden),
                "launch_and_wait 不得绕过代次守卫直接调用 {forbidden}（统一走 fail_launch）"
            );
        }
        assert!(
            body.matches("self.fail_launch(&ins.id, gen,").count() >= 8,
            "失败分支（含失主分支）统一经 fail_launch 收尾"
        );

        let abort_start = src.find("async fn launch_abort(").expect("launch_abort 存在");
        let abort_rest = &src[abort_start..];
        let abort_end = abort_rest.find("\n}\n").expect("launch_abort 收尾");
        let abort = &abort_rest[..abort_end];
        let guard = abort.find(".if_current(id, gen,").expect("置 error 前判代次");
        let mark = abort.find("instances.mark_error_if_starting(id)").expect("CAS 置 error");
        let term = abort.find("process.terminate(pid)").expect("回收自己 spawn 的 pid");
        let take = abort.find("if launch.take_proxy(id, gen) {").expect("代理归属判定");
        let shut = abort.find("proxies.shutdown(id).await").expect("停代理");
        assert!(guard < mark, "置 error 必须在代次临界区内（失主时不碰行）");
        assert!(mark < term, "先置 error 再 terminate（防 watcher 抢先置 stopped 吞掉 instance-error）");
        assert!(term < shut, "terminate 早于代理回收");
        assert!(take < shut, "shutdown 只在 take_proxy 取到归属时执行（不关新代代理）");
        assert_eq!(abort.matches("if launch.take_proxy(id, gen) {").count(), 1, "shutdown 只有一个受归属门控的出口");
        assert!(
            abort.contains("if let Some(pid) = pid {\n        let _ = process.terminate(pid);\n    }"),
            "terminate 不受代次门控（失主时自己 spawn 的 pid 也必须回收）"
        );
    }

    /// 源码守卫：代次守卫的覆盖面——
    /// ① start 在 mark_starting 成功之后才 begin_launch，create 也取 gen 并传给 launch；
    /// ② stop / stop_all_for_env 决定停止后尽早 invalidate_launch（早于取消监控 / 停代理 /
    ///    终止），不等待旧 launch 结束；
    /// ③ delete 不提前失主（wait_idle 期间并发 start 的新代会被误作废），失主在删行段
    ///    delete_row 内：活着复检之后、delete_if_not_alive 之前（同步、无 await）；
    /// ④ launch_and_wait 的状态写（host_rules / pid / running / 扩展映射）全部走
    ///    write_launch / write_if_current（判代次与写库同一临界区），不再裸调 update_runtime；
    /// ⑤ 事件与运行期资源（instance-started / diagnostics / push_page_maps / keep_alive register）
    ///    都受代次守卫。
    #[test]
    fn launch_checkpoints_are_generation_guarded() {
        let src = include_str!("instance_service.rs");

        // ① start / create
        let start = method_block(src, "pub async fn start(");
        let marking = start.find("self.instances.mark_starting(id)?").expect("start 走 mark_starting CAS");
        let begin = start.find("let gen = self.begin_launch(id);").expect("start 取启动代次");
        let launch = start.find("self.launch_and_wait(&env, &ins, gen)").expect("代次传入 launch");
        assert!(marking < begin && begin < launch, "start: 拿到启动权之后才取 gen，再传入 launch");
        let create = method_block(src, "pub async fn create(");
        let begin = create.find("let gen = self.begin_launch(&id);").expect("create 取启动代次");
        let launch = create.find("self.launch_and_wait(&env, &draft, gen)").expect("代次传入 launch");
        assert!(begin < launch, "create: 取 gen 后传入 launch");
        for (name, m) in [("start", &start), ("create", &create)] {
            let register = m.find("self.keep_alive.register(").expect("keepAlive 注册");
            let gate = m.find("self.is_current_launch(&running.id, gen)").expect("注册前判代次");
            assert!(gate < register, "{name}: keepAlive 注册必须受代次守卫（不得重登记已停实例）");
        }

        // ② stop / stop_all_for_env：决定停止后立即失主（早于取消监控 / 停代理 / 终止）
        for (name, start_str, end_str, teardown) in [
            ("stop", "pub async fn stop(", "pub async fn stop_all_for_env(", "self.proxies.shutdown(id).await;"),
            ("stop_all_for_env", "pub async fn stop_all_for_env(", "pub async fn restart(", "self.proxies.shutdown(&ins.id).await;"),
        ] {
            let s = src.find(start_str).unwrap_or_else(|| panic!("{name} 存在"));
            let body = &src[s..];
            let e = body.find(end_str).expect("{name} 边界");
            let body = &body[..e];
            let inv = body.find("self.invalidate_launch(").unwrap_or_else(|| panic!("{name}: 必须 invalidate_launch"));
            let cancel = body.find("self.keep_alive.cancel(").expect("cancel keepAlive");
            let td = body.find(teardown).expect("收尾动作");
            assert!(inv < cancel, "{name}: 先令在途启动失主，再取消 keepAlive");
            assert!(inv < td, "{name}: invalidate 必须早于资源/行收尾");
        }

        // ③ delete：不提前失主；失主在 wait_idle 之后的复检与删行 CAS 之间（delete_row 内）
        let delete = method_block(src, "pub async fn delete(");
        assert!(
            !delete.contains("invalidate_launch("),
            "delete 不得在 wait_idle 之前失主（会把期间并发 start 的新代误作废，行停在 starting）"
        );
        let wait = delete.find("profiles.wait_idle().await").expect("等完在途固化");
        let row = delete.find("delete_row(&self.instances, &self.launch, id)?;").expect("delete 走 delete_row");
        let rm = delete.find("remove_dir_all(dir)").expect("删 profile 目录");
        assert!(wait < row, "delete: 删行段必须在 wait_idle 之后（等待期间并发 start 不得被误作废）");
        assert!(row < rm, "delete: 删行段（含失主与 CAS）在删目录之前");
        let dr_start = src.find("fn delete_row(").expect("delete_row 存在");
        let dr_rest = &src[dr_start..];
        let dr = &dr_rest[..dr_rest.find("\n}\n").expect("delete_row 收尾")];
        let recheck = dr.find("if instances.get(id)?.status.is_alive_status()").expect("活着复检");
        let inv = dr.find("launch.invalidate(id);").expect("令在途启动失主");
        let cas = dr.find("instances.delete_if_not_alive(id)?").expect("CAS 删行");
        assert!(recheck < inv, "失主必须在活着复检通过之后（复检 409 时不得碰新代）");
        assert!(inv < cas, "失主必须在删行 CAS 之前");
        assert!(
            !dr.contains(".await"),
            "活着复检 → 失主 → 删行 CAS 三步之间不得有 await（残余窗口限在几条同步语句内）"
        );

        // ④ launch 内的状态写全部走代次守卫
        let s = src.find("async fn launch_and_wait(").unwrap();
        let body = &src[s..];
        let e = body[1..].find("pub async fn get(").map(|i| i + 1).unwrap();
        let body = &body[..e];
        assert_eq!(
            body.matches("self.instances.update_runtime(").count(),
            body.matches("self.write_launch(&ins.id, gen, || {").count(),
            "launch 里的 update_runtime 必须全部包在 write_launch 里（检查代次与写库原子）"
        );
        assert_eq!(
            body.matches("self.instances.update_runtime(").count(),
            3,
            "launch 的状态写：host_rules / pid / running 三处"
        );
        assert!(
            body.contains("self.write_if_current(&ins.id, gen, || {"),
            "扩展映射写回同样受代次守卫"
        );

        // ⑤ 事件与运行期资源受代次守卫
        let emit = body.find("self.emit(\"instance-started\", &ins.id);").expect("发 instance-started");
        let guard = body[..emit]
            .rfind("self.check_current(&ins.id, gen, Some(pid)).await?;")
            .expect("发事件前判代次");
        let running = body.find("status: Some(InstanceStatus::Running),").expect("置 running");
        assert!(running < guard && guard < emit, "置 running → 判代次 → 发 instance-started");
        let diag = body.find("self.diagnostics.spawn(&ins.id, cdp_port);").expect("诊断 watcher");
        let push = body.find(".push_page_maps(ins, bound_set.as_ref(), &rules.unwrap_or_default())").expect("页面层下发");
        assert!(emit < diag && diag < push, "事件 → watcher → 页面层下发同属代次守卫后的收尾段");
        // 失主时 CDP 等待提前退出（不白等 10s 超时）
        assert!(body.contains("wait_launch_lost(&self.launch, &ins.id, gen)"), "CDP 等待需 select 失主监视");
        // 代理接管先于 start（旧代收尾时拿不到 shutdown 权）
        let claim = body.find("self.launch.claim_proxy(&ins.id, gen)").expect("代理接管");
        let proxy_start = body.find("self.proxies.start(&ins.id, proxy_port, config)").expect("proxies.start");
        assert!(claim < proxy_start, "claim_proxy 必须早于 proxies.start");
        let release = body.find("self.launch.release_proxy(&ins.id, gen);").expect("起代理失败归还归属");
        assert!(proxy_start < release, "代理起失败后归还归属");
    }

    /// 启动页编排：about:blank 零 CDP 往返；其它 URL 先 createTarget 再逐个
    /// closeTarget 先前的 page（顺序由 mock 的命令日志验证），非 page 目标
    /// （service_worker 等）不被关；createTarget 失败上抛
    #[tokio::test]
    async fn open_start_page_creates_before_closing_initial_pages() {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        type CommandLog = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

        async fn socket(mut s: WebSocket, log: CommandLog) {
            while let Some(Ok(msg)) = s.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else { continue };
                log.lock().unwrap().push(v.clone());
                let reply = match v["method"].as_str() {
                    Some("Target.createTarget") => {
                        serde_json::json!({ "id": id, "result": { "targetId": "T_NEW" } })
                    }
                    Some("Target.getTargetInfo") => serde_json::json!({ "id": id, "result": {
                        "targetInfo": { "targetId": "T_NEW", "type": "page", "title": "", "url": v["params"]["targetId"] }
                    }}),
                    Some("Target.closeTarget") => {
                        serde_json::json!({ "id": id, "result": { "success": true } })
                    }
                    _ => continue,
                };
                let _ = s.send(Message::Text(reply.to_string().into())).await;
            }
        }

        let log: CommandLog = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log_ws = std::sync::Arc::clone(&log);
        // /json/list：Chrome 启动自带的 about:blank page + 一个 service worker
        let app = axum::Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    axum::Json(serde_json::json!({
                        "Browser": "Chrome/142",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws"),
                    }))
                }),
            )
            .route(
                "/json/list",
                get(|| async move {
                    axum::Json(serde_json::json!([
                        { "id": "T_SW", "type": "service_worker", "title": "", "url": "chrome-extension://x/sw.js" },
                        { "id": "T_INIT", "type": "page", "title": "", "url": "about:blank" }
                    ]))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| async move { ws.on_upgrade(move |s| socket(s, log_ws)) }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        open_start_page(port, "about:blank").await.unwrap();
        assert!(log.lock().unwrap().is_empty(), "about:blank 不发任何 CDP 命令");

        open_start_page(port, "https://example.com/").await.unwrap();
        let cmds = log.lock().unwrap().clone();
        let methods: Vec<&str> = cmds.iter().map(|c| c["method"].as_str().unwrap()).collect();
        assert_eq!(
            methods,
            ["Target.createTarget", "Target.getTargetInfo", "Target.closeTarget"],
            "先 create 后 close；且只关 page（service_worker 不在列）"
        );
        assert_eq!(cmds[0]["params"]["url"], "https://example.com/");
        assert_eq!(cmds[2]["params"]["targetId"], "T_INIT");
    }

    /// 老 profile 会话恢复与 CDP 启动页互斥：restore 时不经 CDP 强开起始页
    /// （否则恢复会话后又多开一页），新 profile 仍走原启动页逻辑
    #[test]
    fn restore_session_skips_cdp_start_page() {
        let src = include_str!("instance_service.rs");
        let s = src.find("async fn launch_and_wait(").unwrap();
        let e = src[s..].find("pub async fn get(").unwrap() + s;
        let body = &src[s..e];
        let restore = body.find("profile_has_prior_session").expect("老会话判定");
        let gate = body
            .find("let start_url = if restore_session")
            .expect("恢复会话时不解析起始页并置 None");
        assert!(restore < gate, "先判定 restore_session 再决定是否处理启动页");
        assert!(
            body.contains("if let Some(start_url) = &start_url"),
            "仅新 profile（start_url=Some）才 open_start_page"
        );
    }

    /// 恢复会话补扩展守卫：仅 restore_session 且本轮有生效扩展时，在扩展同步之后、
    /// 启动页之前 best-effort reload 已恢复标签，并用总体超时预算包住（失败不阻断启动）
    #[test]
    fn restore_session_reloads_pages_after_extension_sync() {
        let src = include_str!("instance_service.rs");
        let s = src.find("async fn launch_and_wait(").unwrap();
        let e = src[s..].find("pub async fn get(").unwrap() + s;
        let body = &src[s..e];
        let sync = body
            .find("reconcile_runtime_extensions(cdp_port")
            .expect("扩展同步调用");
        let reload = body
            .find("reload_page_targets(cdp_port)")
            .expect("恢复会话标签补扩展调用");
        let start_page = body.find("open_start_page(cdp_port").expect("启动页打开");
        assert!(sync < reload, "reload 必须在扩展装入之后（content script 已安装）");
        assert!(reload < start_page, "reload 位于扩展同步与启动页之间");
        assert!(
            body.contains("if restore_session && !resolved_exts.is_empty()"),
            "只在恢复会话且本轮有生效扩展时才 reload"
        );
        assert!(
            body.contains("RESTORE_RELOAD_TIMEOUT"),
            "整体 reload 必须套总体超时预算，超时降级不阻断启动"
        );
    }

    /// 启动顺序守卫：扩展同步（卸载 + loadUnpacked + 映射写回）必须先于启动页
    /// 与 Running 置位——API 返回 running 时本轮扩展已就位，此后页面 reload 可命中。
    /// （老 profile 的已恢复标签由 Chrome 在 spawn 阶段自行创建并加载，早于 CDP 扩展同步，
    /// 首屏 content script 可能未注入，需 reload；此处锁定扩展同步顺序不被后续改动挪后）
    #[test]
    fn extensions_sync_precedes_start_page_and_running_mark() {
        let src = include_str!("instance_service.rs");
        let s = src.find("async fn launch_and_wait(").unwrap();
        let e = src[s..].find("pub async fn get(").unwrap() + s;
        let body = &src[s..e];
        let sync = body
            .find("reconcile_runtime_extensions(cdp_port")
            .expect("扩展同步调用");
        let start_page = body
            .find("open_start_page(cdp_port")
            .expect("启动页打开");
        let running = body
            .find("status: Some(InstanceStatus::Running)")
            .expect("Running 置位");
        assert!(sync < start_page, "扩展同步必须先于启动页打开");
        assert!(sync < running, "扩展同步必须先于 Running 置位");
    }

    /// 启动参数守卫：只要本轮有扩展要加载，或上一轮有已装映射需要差集卸载
    /// （含 resolved 为空的选择置空/全禁用场景），都必须追加扩展调试开关；
    /// 且 launch_and_wait 中必须在组装 extra_args 前读取上一轮映射。
    #[test]
    fn extension_debugging_flag_covers_uninstall_only_launch() {
        let none_resolved: Vec<RuntimeExtension> = vec![];
        let empty_prev = BTreeMap::new();
        assert!(!needs_extension_debugging_flag(&none_resolved, &empty_prev));

        let resolved = vec![rt_ext("ext_a", "ok")];
        assert!(needs_extension_debugging_flag(&resolved, &empty_prev));

        let prev = BTreeMap::from([("ext_old".to_string(), "chrome-old".to_string())]);
        assert!(
            needs_extension_debugging_flag(&none_resolved, &prev),
            "选择置空/全部禁用：resolved 为空但上一轮有映射，需开关支持 Extensions.uninstall"
        );
        assert!(needs_extension_debugging_flag(&resolved, &prev));

        let src = include_str!("instance_service.rs");
        let s = src.find("async fn launch_and_wait(").unwrap();
        let e = src[s..].find("pub async fn get(").unwrap() + s;
        let body = &src[s..e];
        let read_prev = body
            .find("installed_chrome_ids(&ins.id)")
            .expect("launch 内读取上一轮映射");
        let push_flag = body
            .find("--enable-unsafe-extension-debugging")
            .expect("追加扩展调试开关");
        assert!(read_prev < push_flag, "必须先读上一轮映射再组装 extra_args 开关");
        assert!(
            body.contains("needs_extension_debugging_flag(&resolved_exts, &previous_installed)"),
            "开关条件必须覆盖 resolved 为空但上一轮有映射的场景"
        );
    }

    /// 可编程进程管理器：记录 terminate 调用，按需模拟「terminate 后退出」或「terminate 后仍存活」
    struct FakeProcess {
        alive: std::sync::atomic::AtomicBool,
        terminate_clears_alive: bool,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeProcess {
        fn new(alive: bool, terminate_clears_alive: bool) -> Self {
            Self {
                alive: std::sync::atomic::AtomicBool::new(alive),
                terminate_clears_alive,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ProcessManager for FakeProcess {
        fn launch(&self, _spec: &LaunchSpec) -> Result<u32, AppError> {
            unreachable!("shutdown_gracefully 不启动进程")
        }

        fn attach_exit_watcher(
            &self,
            _pid: u32,
            _on_exit: Box<dyn FnOnce(Option<i32>) + Send + Sync>,
        ) -> Result<(), AppError> {
            unreachable!("shutdown_gracefully 不挂 watcher")
        }

        fn terminate(&self, pid: u32) -> Result<(), AppError> {
            self.calls.lock().unwrap().push(format!("terminate:{pid}"));
            if self.terminate_clears_alive {
                self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }

        fn is_alive(&self, _pid: u32, _profile_dir: &std::path::Path) -> Result<bool, AppError> {
            Ok(self.alive.load(std::sync::atomic::Ordering::SeqCst))
        }

        fn command_line_contains(&self, _pid: u32, _needle: &str) -> bool {
            false
        }
    }

    fn temp_profile_with_locks() -> (std::path::PathBuf, Vec<&'static str>) {
        let dir = std::env::temp_dir().join(format!("cem-ins-graceful-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let locks = vec!["lockfile", "SingletonLock", "SingletonCookie", "SingletonSocket"];
        for name in &locks {
            std::fs::write(dir.join(name), "stale").unwrap();
        }
        std::fs::write(dir.join("Local State"), "{}").unwrap();
        (dir, locks)
    }

    /// 最小 mock CDP：/json/version 指向同端口 /ws，收到 Browser.close 时回响应并触发 on_close
    /// （模拟 Chrome：确认关闭请求后开始退出）
    async fn spawn_mock_cdp_graceful(on_close: std::sync::Arc<dyn Fn() + Send + Sync>) -> u16 {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        use axum::Router;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    axum::Json(serde_json::json!({
                        "Browser": "Chrome/131",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws"),
                    }))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| {
                    let on_close = std::sync::Arc::clone(&on_close);
                    async move {
                        ws.on_upgrade(move |mut socket: WebSocket| async move {
                            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                                    continue;
                                };
                                if v["method"] == "Browser.close" {
                                    if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
                                        let reply = serde_json::json!({ "id": id, "result": {} });
                                        let _ = socket
                                            .send(Message::Text(reply.to_string().into()))
                                            .await;
                                    }
                                    on_close();
                                }
                            }
                        })
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    /// 优雅关闭主路径：Browser.close 生效后进程自行退出 → 不再回退 terminate → 清锁
    #[tokio::test]
    async fn shutdown_gracefully_via_cdp_close_skips_terminate_and_clears_locks() {
        let (dir, locks) = temp_profile_with_locks();
        let fake = std::sync::Arc::new(FakeProcess::new(true, true));
        let fake_for_cdp = std::sync::Arc::clone(&fake);
        let port = spawn_mock_cdp_graceful(std::sync::Arc::new(move || {
            fake_for_cdp
                .alive
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }))
        .await;

        InstanceService::shutdown_gracefully(fake.as_ref(), 4242, Some(port), &dir)
            .await
            .unwrap();

        assert!(
            !fake.calls().iter().any(|c| c.starts_with("terminate")),
            "Browser.close 已让进程退出，不得再 TERM/KILL: {:?}",
            fake.calls()
        );
        for name in &locks {
            assert!(!dir.join(name).exists(), "{name} 应在确认退出后被清理");
        }
        assert!(dir.join("Local State").exists(), "非锁文件不得被删");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// CDP 端口缺失时直接回退 terminate，进程退掉后清锁
    #[tokio::test]
    async fn shutdown_gracefully_falls_back_to_terminate_and_clears_locks() {
        let (dir, locks) = temp_profile_with_locks();
        let fake = FakeProcess::new(true, true);

        InstanceService::shutdown_gracefully(&fake, 4243, None, &dir)
            .await
            .unwrap();

        assert_eq!(fake.calls(), vec!["terminate:4243".to_string()]);
        for name in &locks {
            assert!(!dir.join(name).exists(), "{name} 应在 terminate 确认退出后清理");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 进程始终存活（清理失败）→ 绝不删锁：进程活着时删锁会让第二个 Chrome 共用 profile
    #[tokio::test]
    async fn shutdown_gracefully_keeps_locks_when_process_survives_terminate() {
        let (dir, locks) = temp_profile_with_locks();
        let fake = FakeProcess::new(true, false);

        InstanceService::shutdown_gracefully(&fake, 4244, None, &dir)
            .await
            .unwrap();

        assert!(fake.calls().iter().any(|c| c == "terminate:4244"));
        for name in &locks {
            assert!(dir.join(name).exists(), "{name} 不得在进程仍存活时被删");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 实例级扩展视图拼装（纯函数）：未配置按库默认 enabled、`[]` 仅 system 生效、
    /// 已配置仅列入生效（不受 enabled 约束）、system 恒 selected+locked。
    #[test]
    fn instance_extensions_view_matrix() {
        let mk = |id: &str, ty: ExtensionType, enabled: bool| Extension {
            id: id.into(),
            name: id.into(),
            description: None,
            version: None,
            manifest_version: Some(3),
            extension_type: ty,
            source_path: format!("/tmp/{id}"),
            enabled,
            status: ExtensionStatus::Ready,
            configurable: false,
            config_docs_url: None,
            created_at: 0,
            updated_at: 0,
        };
        let exts = vec![
            mk("ext_sys", ExtensionType::System, false),
            mk("ext_a", ExtensionType::User, true),
            mk("ext_b", ExtensionType::User, true),
            mk("ext_off", ExtensionType::User, false),
        ];
        let ids = |v: &InstanceExtensionsView| -> Vec<(String, bool, bool)> {
            v.extensions
                .iter()
                .map(|e| (e.id.clone(), e.selected, e.locked))
                .collect()
        };

        let v = build_instance_extensions_view("ins_1", None, &exts);
        assert!(!v.configured);
        assert_eq!(v.extension_ids, None);
        assert_eq!(
            ids(&v),
            vec![
                ("ext_sys".into(), true, true),
                ("ext_a".into(), true, false),
                ("ext_b".into(), true, false),
                ("ext_off".into(), false, false),
            ]
        );

        let v = build_instance_extensions_view("ins_1", Some(vec![]), &exts);
        assert!(v.configured);
        assert_eq!(
            ids(&v),
            vec![
                ("ext_sys".into(), true, true),
                ("ext_a".into(), false, false),
                ("ext_b".into(), false, false),
                ("ext_off".into(), false, false),
            ],
            "[] = 仅 system 生效"
        );

        let v = build_instance_extensions_view(
            "ins_1",
            Some(vec!["ext_b".into(), "ext_off".into(), "ext_missing".into()]),
            &exts,
        );
        assert_eq!(
            ids(&v),
            vec![
                ("ext_sys".into(), true, true),
                ("ext_a".into(), false, false),
                ("ext_b".into(), true, false),
                ("ext_off".into(), true, false),
            ],
            "已配置仅列入生效（disabled 的 user 显式列入也生效）；未知 id 无副作用"
        );
        assert_eq!(
            v.extensions.iter().find(|e| e.id == "ext_off").unwrap().enabled,
            false,
            "enabled 字段保留库默认启用状态供 UI 展示"
        );
    }

    type ExtMockLog = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

    /// 最小 mock CDP：/json/version + /ws，支持 Extensions.loadUnpacked 与
    /// Extensions.uninstall 分流（路径尾名 new/bad/dup；id 前缀 unsupported/ubad）。
    async fn spawn_ext_mock_cdp() -> (u16, ExtMockLog) {
        use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
        use axum::routing::get;
        async fn socket(mut s: WebSocket, log: ExtMockLog) {
            while let Some(Ok(msg)) = s.recv().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else { continue };
                log.lock().unwrap().push(v.clone());
                let reply = match v["method"].as_str() {
                    Some("Extensions.loadUnpacked") => {
                        let path = v["params"]["path"].as_str().unwrap_or_default();
                        match path.rsplit('/').next().unwrap_or_default() {
                            "new" => serde_json::json!({ "id": id, "result": { "id": "chrome-new" } }),
                            "dup" => serde_json::json!({ "id": id, "error": {
                                "code": -32000, "message": "Extension is already loaded."
                            }}),
                            "bad" => serde_json::json!({ "id": id, "error": {
                                "code": -32000, "message": "Failed to fetch manifest."
                            }}),
                            _ => continue,
                        }
                    }
                    Some("Extensions.uninstall") => {
                        let chrome_id = v["params"]["id"].as_str().unwrap_or_default();
                        if chrome_id.starts_with("unsupported") {
                            serde_json::json!({ "id": id, "error": {
                                "code": -32601, "message": "'Extensions.uninstall' wasn't found"
                            }})
                        } else if chrome_id.starts_with("ubad") {
                            serde_json::json!({ "id": id, "error": {
                                "code": -32000, "message": "Failed to uninstall extension"
                            }})
                        } else if chrome_id.starts_with("absent") {
                            serde_json::json!({ "id": id, "error": {
                                "code": -32000,
                                "message": "Uninstall failed. Reason: could not find extension."
                            }})
                        } else {
                            serde_json::json!({ "id": id, "result": {} })
                        }
                    }
                    _ => continue,
                };
                let _ = s.send(Message::Text(reply.to_string().into())).await;
            }
        }
        let log: ExtMockLog = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let log_ws = std::sync::Arc::clone(&log);
        let app = axum::Router::new()
            .route(
                "/json/version",
                get(move || async move {
                    axum::Json(serde_json::json!({
                        "Browser": "Chrome/142",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/ws"),
                    }))
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |s| socket(s, log_ws))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, log)
    }

    fn rt_ext(registry_id: &str, path: &str) -> RuntimeExtension {
        RuntimeExtension {
            registry_id: registry_id.into(),
            path: PathBuf::from("/x").join(path),
        }
    }

    /// 差集卸载 → 加载本轮 → 新映射：上一轮有而本轮无的按 chrome id 卸载；本轮新加载
    /// 记录返回 id；already 仅在上一轮已有映射时沿用（不猜 chrome id）；顺序先卸后装。
    #[tokio::test]
    async fn reconcile_uninstalls_removed_and_records_mapping() {
        let (port, log) = spawn_ext_mock_cdp().await;
        let mut previous = BTreeMap::new();
        previous.insert("ext_old".to_string(), "chrome-old".to_string());
        previous.insert("ext_keep".to_string(), "chrome-keep".to_string());
        let resolved = vec![rt_ext("ext_keep", "dup"), rt_ext("ext_new", "new")];

        let sync = reconcile_runtime_extensions(port, &previous, &resolved).await;
        assert_eq!(sync.uninstalled, vec!["chrome-old"]);
        assert!(sync.uninstall_failed.is_empty());
        assert!(sync.uninstall_unsupported.is_none());
        assert!(sync.load_failed.is_empty(), "{:?}", sync.load_failed);
        let mut expected = BTreeMap::new();
        expected.insert("ext_keep".to_string(), "chrome-keep".to_string());
        expected.insert("ext_new".to_string(), "chrome-new".to_string());
        assert_eq!(sync.installed, expected, "already 沿用上一轮、new 记录新 id");

        let cmds = log.lock().unwrap().clone();
        let methods: Vec<&str> = cmds.iter().map(|c| c["method"].as_str().unwrap()).collect();
        assert_eq!(
            methods,
            ["Extensions.uninstall", "Extensions.loadUnpacked", "Extensions.loadUnpacked"],
            "先卸载本轮不再生效的扩展，再加载本轮生效扩展"
        );
        assert_eq!(cmds[0]["params"]["id"], "chrome-old");
    }

    /// 不支持 Extensions.uninstall（-32601）→ 明确标记且不阻断后续加载；
    /// 单条卸载失败不影响其它条。
    #[tokio::test]
    async fn reconcile_uninstall_unsupported_and_single_failure() {
        let (port, _log) = spawn_ext_mock_cdp().await;
        let mut previous = BTreeMap::new();
        previous.insert("ext_a".to_string(), "unsupported-1".to_string());
        let sync = reconcile_runtime_extensions(port, &previous, &[rt_ext("ext_new", "new")]).await;
        assert!(
            sync.uninstall_unsupported.as_deref().unwrap_or("").contains("-32601"),
            "{:?}",
            sync.uninstall_unsupported
        );
        assert_eq!(sync.installed.get("ext_new").map(String::as_str), Some("chrome-new"));

        let (port, log) = spawn_ext_mock_cdp().await;
        let mut previous = BTreeMap::new();
        previous.insert("ext_a".to_string(), "ubad-1".to_string());
        previous.insert("ext_b".to_string(), "chrome-b".to_string());
        let sync = reconcile_runtime_extensions(port, &previous, &[]).await;
        assert_eq!(sync.uninstalled, vec!["chrome-b"], "单条失败不影响后续条");
        assert_eq!(sync.uninstall_failed.len(), 1);
        assert_eq!(sync.uninstall_failed[0].0, "ubad-1");
        assert!(sync.installed.is_empty(), "本轮无生效扩展 → 映射清空");
        let cmds = log.lock().unwrap().clone();
        let uninstalls: Vec<&serde_json::Value> = cmds
            .iter()
            .filter(|c| c["method"] == "Extensions.uninstall")
            .collect();
        assert_eq!(uninstalls.len(), 2, "两条卸载都发出");
    }

    /// 加载失败不入映射；already 且上一轮无映射时不猜 id（省略，避免下次误卸载）。
    #[tokio::test]
    async fn reconcile_load_failures_and_already_without_previous() {
        let (port, _log) = spawn_ext_mock_cdp().await;
        let previous = BTreeMap::new();
        let resolved = vec![
            rt_ext("ext_bad", "bad"),
            rt_ext("ext_dup", "dup"),
            rt_ext("ext_new", "new"),
        ];
        let sync = reconcile_runtime_extensions(port, &previous, &resolved).await;
        assert_eq!(sync.load_failed.len(), 1);
        assert_eq!(sync.load_failed[0].0, "ext_bad");
        assert_eq!(
            sync.installed,
            BTreeMap::from([("ext_new".to_string(), "chrome-new".to_string())]),
            "失败与无上一轮映射的 already 都不写入（不猜 chrome id）"
        );
    }

    /// 连接级失败：卸载/加载各自记录错误字段，不 panic、不产生映射。
    #[tokio::test]
    async fn reconcile_connection_failure_is_recorded() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);
        let previous = BTreeMap::from([("ext_old".to_string(), "chrome-old".to_string())]);
        let sync =
            reconcile_runtime_extensions(dead_port, &previous, &[rt_ext("ext_new", "new")]).await;
        assert!(sync.uninstall_connection_error.is_some());
        assert!(sync.load_connection_error.is_some());
        assert!(sync.installed.is_empty());
    }

    /// Chrome 重启后 unpacked 扩展不持久化：对新进程卸载上一轮 chrome id 返回
    /// could not find extension → 视为成功移除，不进入 uninstall_failed / Unsupported。
    #[tokio::test]
    async fn reconcile_absent_extension_is_treated_as_removed() {
        let (port, _log) = spawn_ext_mock_cdp().await;
        let previous = BTreeMap::from([("ext_gone".to_string(), "absent-1".to_string())]);
        let sync = reconcile_runtime_extensions(port, &previous, &[]).await;
        assert_eq!(sync.uninstalled, vec!["absent-1"]);
        assert!(sync.uninstall_failed.is_empty(), "不存在不得记为卸载失败");
        assert!(sync.uninstall_unsupported.is_none());
        assert!(sync.installed.is_empty());
    }

    /// ensure_running 的可编程假实现：按脚本依次返回对账/启动结果，
    /// sticky 用于「一直保持 starting 直到超时」场景。
    struct FakeEnsureOps {
        reconciles: std::sync::Mutex<std::collections::VecDeque<Result<Instance, AppError>>>,
        starts: std::sync::Mutex<std::collections::VecDeque<Result<Instance, AppError>>>,
        sticky: Option<Instance>,
        reconcile_calls: std::sync::atomic::AtomicUsize,
        start_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeEnsureOps {
        fn new(
            reconciles: Vec<Result<Instance, AppError>>,
            starts: Vec<Result<Instance, AppError>>,
        ) -> Self {
            Self {
                reconciles: std::sync::Mutex::new(reconciles.into()),
                starts: std::sync::Mutex::new(starts.into()),
                sticky: None,
                reconcile_calls: std::sync::atomic::AtomicUsize::new(0),
                start_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn with_sticky(mut self, ins: Instance) -> Self {
            self.sticky = Some(ins);
            self
        }

        fn reconcile_calls(&self) -> usize {
            self.reconcile_calls.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn start_calls(&self) -> usize {
            self.start_calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl EnsureOps for FakeEnsureOps {
        fn reconcile<'a>(
            &'a self,
            _id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Instance, AppError>> + Send + 'a>> {
            Box::pin(async move {
                self.reconcile_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(r) = self.reconciles.lock().unwrap().pop_front() {
                    return r;
                }
                match &self.sticky {
                    Some(ins) => Ok(ins.clone()),
                    None => panic!("reconcile 调用次数超出脚本"),
                }
            })
        }

        fn start<'a>(
            &'a self,
            _id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Instance, AppError>> + Send + 'a>> {
            Box::pin(async move {
                self.start_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.starts
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| panic!("start 调用次数超出脚本"))
            })
        }
    }

    fn ensure_test_ins(status: InstanceStatus) -> Instance {
        let mut ins = sample_ins("ins_test", "env_test", 1);
        ins.status = status;
        ins
    }

    #[tokio::test]
    async fn ensure_running_returns_running_without_starting() {
        let ops = FakeEnsureOps::new(
            vec![Ok(ensure_test_ins(InstanceStatus::Running))],
            vec![],
        );
        let ins = ensure_running_with(&ops, "ins_test", Duration::from_millis(1), Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(ins.status, InstanceStatus::Running);
        assert_eq!(ops.start_calls(), 0, "已运行不得重复 start");
        assert_eq!(ops.reconcile_calls(), 1);
    }

    #[tokio::test]
    async fn ensure_running_starts_stopped_and_propagates_start_errors() {
        let ops = FakeEnsureOps::new(
            vec![Ok(ensure_test_ins(InstanceStatus::Stopped))],
            vec![Ok(ensure_test_ins(InstanceStatus::Running))],
        );
        let ins = ensure_running_with(&ops, "ins_test", Duration::from_millis(1), Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(ins.status, InstanceStatus::Running);
        assert_eq!(ops.start_calls(), 1, "停止态必须拉起");

        let ops = FakeEnsureOps::new(
            vec![Ok(ensure_test_ins(InstanceStatus::Error))],
            vec![Err(AppError::business(500, "HOSTS_FETCH_FAILED", "源不可达"))],
        );
        let err = ensure_running_with(&ops, "ins_test", Duration::from_millis(1), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOSTS_FETCH_FAILED", "start 的既有错误原样上抛");
    }

    #[tokio::test]
    async fn ensure_running_waits_for_starting_to_become_running() {
        let ops = FakeEnsureOps::new(
            vec![
                Ok(ensure_test_ins(InstanceStatus::Starting)),
                Ok(ensure_test_ins(InstanceStatus::Starting)),
                Ok(ensure_test_ins(InstanceStatus::Running)),
            ],
            vec![],
        );
        let ins = ensure_running_with(&ops, "ins_test", Duration::from_millis(1), Duration::from_millis(200))
            .await
            .unwrap();
        assert_eq!(ins.status, InstanceStatus::Running);
        assert_eq!(ops.reconcile_calls(), 3, "启动中应轮询直到 running");
        assert_eq!(ops.start_calls(), 0, "等待方不得重复 spawn");
    }

    #[tokio::test]
    async fn ensure_running_starting_to_error_or_stopped_fails_explicitly() {
        for bad in [InstanceStatus::Error, InstanceStatus::Crashed, InstanceStatus::Stopped] {
            let ops = FakeEnsureOps::new(
                vec![
                    Ok(ensure_test_ins(InstanceStatus::Starting)),
                    Ok(ensure_test_ins(bad)),
                ],
                vec![],
            );
            let err = ensure_running_with(&ops, "ins_test", Duration::from_millis(1), Duration::from_millis(200))
                .await
                .unwrap_err();
            assert_eq!(err.code(), "INSTANCE_START_FAILED");
            assert_eq!(err.status(), 500);
            assert!(
                err.to_string().contains(bad.as_str()),
                "错误消息需说明自动拉起失败状态: {err}"
            );
        }
    }

    #[tokio::test]
    async fn ensure_running_times_out_waiting_for_cdp() {
        let ops = FakeEnsureOps::new(vec![], vec![])
            .with_sticky(ensure_test_ins(InstanceStatus::Starting));
        let start = Instant::now();
        let err = ensure_running_with(&ops, "ins_test", Duration::from_millis(2), Duration::from_millis(15))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "INSTANCE_START_FAILED");
        assert!(err.to_string().contains("超时"), "超时消息需明示: {err}");
        assert!(start.elapsed() < Duration::from_millis(500), "超时必须按上限退出");
        assert_eq!(ops.start_calls(), 0, "等待路径不得重复 spawn");
    }

    #[tokio::test]
    async fn ensure_running_concurrent_start_conflict_reconciles_and_waits() {
        let ops = FakeEnsureOps::new(
            vec![
                Ok(ensure_test_ins(InstanceStatus::Stopped)),
                Ok(ensure_test_ins(InstanceStatus::Starting)),
                Ok(ensure_test_ins(InstanceStatus::Running)),
            ],
            vec![Err(AppError::conflict(
                "INSTANCE_ALREADY_RUNNING",
                "实例 ins_test 启动流程进行中，稍后重试",
            ))],
        );
        let ins = ensure_running_with(&ops, "ins_test", Duration::from_millis(1), Duration::from_millis(200))
            .await
            .unwrap();
        assert_eq!(ins.status, InstanceStatus::Running);
        assert_eq!(ops.start_calls(), 1, "并发竞争只尝试一次 start");
        assert_eq!(ops.reconcile_calls(), 3, "409 后回退重查并等待对方启动完成");
    }

    /// 实例覆盖色服务层校验：g1..g8（允许首尾空白）通过并归一化；空串/未知值 400 列出白名单
    #[test]
    fn validate_instance_color_enforces_whitelist() {
        for key in crate::domain::env_color::COLOR_KEYS {
            assert_eq!(validate_instance_color(key).unwrap(), key);
        }
        assert_eq!(validate_instance_color("  g5 ").unwrap(), "g5", "trim 后落库规范 key");
        for bad in ["", "   ", "g0", "g9", "G1", "auto", "red"] {
            let err = validate_instance_color(bad).unwrap_err();
            assert_eq!(err.status(), 400, "{bad:?}");
            assert_eq!(err.code(), "INVALID_REQUEST", "{bad:?}");
            assert!(err.to_string().contains("g1"), "message 列出白名单: {err}");
        }
    }

    #[tokio::test]
    async fn ensure_running_not_found_propagates_404() {
        let ops = FakeEnsureOps::new(
            vec![Err(AppError::not_found(
                "INSTANCE_NOT_FOUND",
                "实例 ins_missing 不存在",
            ))],
            vec![],
        );
        let err = ensure_running_with(&ops, "ins_missing", Duration::from_millis(1), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(err.status(), 404);
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
    }

    /// 代次状态机（单测）：begin 开启代次 → invalidate 立即失主；新代 begin 后旧代
    /// is_current 为 false / 新代为 true；代理归属只归最近一次 claim 的代次，take 原子
    /// 取权后旧代拿不到 shutdown 权（否则会关掉新代刚起的代理）。
    #[test]
    fn launch_ownership_generation_and_proxy_owner_state_machine() {
        let own = LaunchOwnership::default();
        let g1 = own.begin("ins_a");
        assert!(own.is_current("ins_a", g1), "begin 后当前代次持有启动权");
        assert!(!own.is_current("ins_a", g1 + 1), "未使用的代次不是当前代次");
        assert!(own.claim_proxy("ins_a", g1), "当前代次可接管代理");
        assert!(own.owns_proxy("ins_a", g1));
        assert!(own
            .if_current("ins_a", g1, || "wrote")
            .is_some(), "临界区内可执行同步写");

        own.invalidate("ins_a");
        assert!(!own.is_current("ins_a", g1), "stop/delete 后旧代立即失主");
        assert!(
            own.if_current("ins_a", g1, || "wrote").is_none(),
            "失主后守卫写必须拒绝（旧代不得写库）"
        );
        assert!(!own.claim_proxy("ins_a", g1), "失主代次不得再接管代理");
        assert!(
            own.owns_proxy("ins_a", g1),
            "invalidate 不清代理归属：在途 proxies.start 仍需自己收尾"
        );

        let g2 = own.begin("ins_a");
        assert_ne!(g2, g1, "代次单调递增，不复用（防 ABA）");
        assert!(!own.is_current("ins_a", g1), "新代 begin 后旧代 false");
        assert!(own.is_current("ins_a", g2), "新代 begin 后新代 true");
        assert!(own.claim_proxy("ins_a", g2), "新代接管代理（覆盖 owner）");
        assert!(own.owns_proxy("ins_a", g2));
        assert!(
            !own.take_proxy("ins_a", g1),
            "旧代已取不到 shutdown 权（不关新代代理）"
        );
        assert!(!own.owns_proxy("ins_a", g1));
        assert!(own.take_proxy("ins_a", g2), "当前主人可原子取走 shutdown 权");
        assert!(!own.owns_proxy("ins_a", g2), "take 后归属摘除（不重复 shutdown）");
        assert!(!own.take_proxy("ins_a", g2), "again 取不到 → 幂等");

        // 起代理失败回滚归属（仅当仍归本代）
        let g3 = own.begin("ins_a");
        assert!(own.claim_proxy("ins_a", g3));
        own.release_proxy("ins_a", g1);
        assert!(own.owns_proxy("ins_a", g3), "非本代的 release 不得动当前归属");
        own.release_proxy("ins_a", g3);
        assert!(!own.owns_proxy("ins_a", g3));
        assert!(!own.take_proxy("ins_a", g3), "已归还的代理无 shutdown 权");

        // 实例间互不影响
        let other = own.begin("ins_b");
        assert!(own.is_current("ins_b", other));
        assert!(!own.is_current("ins_a", other));
        own.invalidate("ins_a");
        assert!(own.is_current("ins_b", other), "invalidate 只作用目标实例");
    }

    /// 可编程进程管理器（代次行为测试用）：只记录 terminate，不 spawn 真进程
    struct GenTestProcess {
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl GenTestProcess {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ProcessManager for GenTestProcess {
        fn launch(&self, _spec: &LaunchSpec) -> Result<u32, AppError> {
            unreachable!("代次行为测试不 spawn 真实进程")
        }

        fn attach_exit_watcher(
            &self,
            _pid: u32,
            _on_exit: Box<dyn FnOnce(Option<i32>) + Send + Sync>,
        ) -> Result<(), AppError> {
            Ok(())
        }

        fn terminate(&self, pid: u32) -> Result<(), AppError> {
            self.calls.lock().unwrap().push(format!("terminate:{pid}"));
            Ok(())
        }

        fn is_alive(&self, _pid: u32, _profile_dir: &std::path::Path) -> Result<bool, AppError> {
            Ok(false)
        }

        fn command_line_contains(&self, _pid: u32, _needle: &str) -> bool {
            false
        }
    }

    /// 代次行为测试：在真实实例行上起一个真监听代理（ProxyRegistry 登记，is_running 可断言）
    async fn start_test_proxy(proxy: &crate::infrastructure::proxy::ProxyRegistry, id: &str) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        proxy
            .start(
                id,
                port,
                crate::infrastructure::proxy::InstanceProxyConfig::default(),
            )
            .await
            .unwrap();
    }

    /// 代次行为测试的最小环境：一个环境 + 一个 starting 实例行
    fn gen_setup() -> (Ctx, String) {
        let ctx = setup();
        ctx.envs.insert(&sample_env("env_g", "gen")).unwrap();
        let mut ins = sample_ins("ins_g", "env_g", 1);
        ins.status = InstanceStatus::Starting;
        ins.proxy_port = Some(18299);
        ctx.instances.insert(&ins).unwrap();
        (ctx, ins.id)
    }

    /// 并发复现（R1 核心）：旧 launch 在途（已起代理、已 spawn 并落 pid）→ stop → 新 start
    /// 在途（新代理、新 pid，仍 starting）→ 旧 launch 失败收尾。
    /// 断言：新代状态不被置 error（旧实现 mark_error_if_starting 会命中新行）、新 pid 不被
    /// 覆盖、新代代理不被 shutdown（旧实现无条件 shutdown 会掉新代理）、旧代自己 spawn 的
    /// pid 被 terminate。
    #[tokio::test]
    async fn stale_launch_failure_does_not_touch_new_generation() {
        use crate::infrastructure::proxy::ProxyRegistry;

        let (ctx, id) = gen_setup();
        let own = LaunchOwnership::default();
        let process = GenTestProcess::new();
        let proxy = ProxyRegistry::new();

        // 旧代 gen1：接管代理、spawn 出 pid=1111 并落库（还没置 running）
        let g1 = own.begin(&id);
        assert!(own.claim_proxy(&id, g1));
        start_test_proxy(&proxy, &id).await;
        ctx.instances
            .update_runtime(
                &id,
                RuntimeUpdate {
                    pid: Some(1111),
                    ..Default::default()
                },
            )
            .unwrap();

        // 用户 stop：立即失主 + 停代理 + 置 stopped（不等在途旧 launch 结束）
        own.invalidate(&id);
        proxy.shutdown(&id).await;
        assert!(ctx.instances.mark_stopped_if_alive(&id, 10).unwrap());

        // 用户立刻 start：CAS 拿到启动权 → 新代 gen2 接管代理、落新 pid，但仍在途（starting）
        assert!(ctx.instances.mark_starting(&id).unwrap());
        let g2 = own.begin(&id);
        assert!(own.claim_proxy(&id, g2));
        start_test_proxy(&proxy, &id).await;
        ctx.instances
            .update_runtime(
                &id,
                RuntimeUpdate {
                    pid: Some(2222),
                    ..Default::default()
                },
            )
            .unwrap();

        // 旧 launch 这时才走到失败分支（CDP 超时 / 启动页失败 / 写库失败）：统一走 launch_abort
        let out = launch_abort(&ctx.instances, &process, &proxy, &own, &id, g1, Some(1111)).await;
        assert!(!out.current, "旧代已失主");
        assert!(!out.marked_error, "失主代次不得把新代行置 error");
        let row = ctx.instances.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Starting, "新代 starting 不被旧代置 error");
        assert_eq!(row.pid, Some(2222), "新 pid 不被旧 pid 覆盖");
        assert!(proxy.is_running(&id), "新代代理不得被旧代 shutdown");
        assert_eq!(
            process.calls(),
            vec!["terminate:1111".to_string()],
            "旧代自己 spawn 的 pid 必须被回收（否则孤儿 Chrome 共用同一 profile）"
        );
        assert!(own.owns_proxy(&id, g2), "新代代理归属仍在（旧代没取走 shutdown 权）");

        // 旧代即使继续推进到下一次写库（置 running），也被同一临界区的代次守卫拒绝
        let stale_write = own.if_current(&id, g1, || {
            ctx.instances
                .update_runtime(
                    &id,
                    RuntimeUpdate {
                        status: Some(InstanceStatus::Running),
                        pid: Some(1111),
                        ..Default::default()
                    },
                )
                .unwrap()
        });
        assert!(stale_write.is_none(), "失主代次的写库必须在临界区内被拒");
        let row = ctx.instances.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Starting, "新代状态不被旧代推进");
        assert_eq!(row.pid, Some(2222), "新 pid 不被旧 pid 覆盖");
    }

    /// 失主代次不得复活已停实例：stop 之后旧 launch 即使走到「写 running」的代码点，
    /// 代次守卫也拒绝，行保持 stopped（否则用户停掉的实例会变成幽灵 running）
    #[tokio::test]
    async fn stale_launch_write_cannot_resurrect_stopped_instance() {
        let (ctx, id) = gen_setup();
        let own = LaunchOwnership::default();
        let g1 = own.begin(&id);
        ctx.instances
            .update_runtime(
                &id,
                RuntimeUpdate {
                    pid: Some(1111),
                    ..Default::default()
                },
            )
            .unwrap();

        // 用户 stop（无新 start）：失主 + 置 stopped
        own.invalidate(&id);
        assert!(ctx.instances.mark_stopped_if_alive(&id, 10).unwrap());

        let stale = own.if_current(&id, g1, || {
            ctx.instances
                .update_runtime(
                    &id,
                    RuntimeUpdate {
                        status: Some(InstanceStatus::Running),
                        started_at: Some(1),
                        ..Default::default()
                    },
                )
                .unwrap()
        });
        assert!(stale.is_none(), "失主代次写 running 必须被拒");
        let row = ctx.instances.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Stopped, "已停实例不得被旧代复活");
        assert_eq!(row.stopped_at, Some(10));
        assert_eq!(row.started_at, None);
    }

    /// 旧 launch spawn 后才发现失主（stop → 新 start 顶掉，pid 从未落库）：
    /// 必须回收自己 spawn 的 pid（否则孤儿 Chrome 与新代共用 profile_dir），
    /// 但不得碰新代状态、不得关新代代理。
    #[tokio::test]
    async fn lost_launch_after_spawn_reclaims_own_pid_without_shutting_new_proxy() {
        use crate::infrastructure::proxy::ProxyRegistry;

        let (ctx, id) = gen_setup();
        let own = LaunchOwnership::default();
        let process = GenTestProcess::new();
        let proxy = ProxyRegistry::new();

        // 旧代 gen1 接管代理并 spawn 出 pid=1111，但写 pid 前就被 stop + restart 顶掉
        let g1 = own.begin(&id);
        assert!(own.claim_proxy(&id, g1));
        start_test_proxy(&proxy, &id).await;

        own.invalidate(&id);
        proxy.shutdown(&id).await;
        assert!(ctx.instances.mark_stopped_if_alive(&id, 10).unwrap());
        // 新代 start：mark_starting 清 pid → gen2 接管代理并起新代理
        assert!(ctx.instances.mark_starting(&id).unwrap());
        let g2 = own.begin(&id);
        assert!(own.claim_proxy(&id, g2));
        start_test_proxy(&proxy, &id).await;

        // 旧代 spawn 后复查失主 → launch_abort
        let out = launch_abort(&ctx.instances, &process, &proxy, &own, &id, g1, Some(1111)).await;
        assert!(!out.current && !out.marked_error);
        assert_eq!(
            process.calls(),
            vec!["terminate:1111".to_string()],
            "自己 spawn 的 pid 必须被回收"
        );
        assert!(proxy.is_running(&id), "不得关新代代理");
        let row = ctx.instances.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Starting, "新代 starting 不被旧代污染");
        assert_eq!(row.pid, None);
        assert!(own.owns_proxy(&id, g2));
    }

    /// 失主但新代尚未接管代理：在途 proxies.start 可能晚于 stop 的 shutdown 才 bind 成功，
    /// 旧代收尾必须把自己起的旧代理关掉（否则端口残留 LISTEN），但不得写行
    #[tokio::test]
    async fn stale_launch_reclaims_own_proxy_when_new_generation_has_not_claimed() {
        use crate::infrastructure::proxy::ProxyRegistry;

        let (ctx, id) = gen_setup();
        let own = LaunchOwnership::default();
        let process = GenTestProcess::new();
        let proxy = ProxyRegistry::new();

        let g1 = own.begin(&id);
        assert!(own.claim_proxy(&id, g1));
        own.invalidate(&id);
        assert!(ctx.instances.mark_stopped_if_alive(&id, 10).unwrap());
        // 旧代在途 start 晚于 stop 的 shutdown 才 bind 成功：旧代理此刻还在 LISTEN
        start_test_proxy(&proxy, &id).await;

        let out = launch_abort(&ctx.instances, &process, &proxy, &own, &id, g1, None).await;
        assert!(!out.current && !out.marked_error, "失主不碰行（保持用户 stopped）");
        assert!(!proxy.is_running(&id), "仍归本代的旧代理必须回收");
        assert_eq!(
            ctx.instances.get(&id).unwrap().status,
            InstanceStatus::Stopped
        );
        assert!(process.calls().is_empty(), "未 spawn 过进程则不得 terminate");
    }

    /// 当前代次的正常失败路径不变：CAS starting→error、回收自己 spawn 的 pid、
    /// 回收自己接管的代理；行已是 error 时再收尾不再置位（幂等）
    #[tokio::test]
    async fn current_launch_failure_marks_error_reclaims_pid_and_own_proxy() {
        use crate::infrastructure::proxy::ProxyRegistry;

        let (ctx, id) = gen_setup();
        let own = LaunchOwnership::default();
        let process = GenTestProcess::new();
        let proxy = ProxyRegistry::new();

        let g1 = own.begin(&id);
        assert!(own.claim_proxy(&id, g1));
        start_test_proxy(&proxy, &id).await;
        ctx.instances
            .update_runtime(
                &id,
                RuntimeUpdate {
                    pid: Some(1111),
                    ..Default::default()
                },
            )
            .unwrap();

        let out = launch_abort(&ctx.instances, &process, &proxy, &own, &id, g1, Some(1111)).await;
        assert!(out.current && out.marked_error, "当前代次失败照旧置 error");
        assert_eq!(ctx.instances.get(&id).unwrap().status, InstanceStatus::Error);
        assert_eq!(process.calls(), vec!["terminate:1111".to_string()]);
        assert!(!proxy.is_running(&id), "当前代次也要回收自己起的代理");
        assert!(!own.owns_proxy(&id, g1), "take 后归属摘除，不重复 shutdown");

        // 再收尾一次（幂等）：行已 error，CAS 不得再置位
        let again = launch_abort(&ctx.instances, &process, &proxy, &own, &id, g1, None).await;
        assert!(again.current && !again.marked_error, "行已 error，CAS 不得再置位");
    }

    /// 行为测试：delete 在 wait_idle 期间被并发 start 插入——start 拿到新代并已接管代理，
    /// delete 的删行段复检必须看到 starting → 409，且**不得**失主新代（否则新代被误作废，
    /// 行停在 starting 直到 reconciler 兜底）。
    #[tokio::test]
    async fn delete_row_does_not_revoke_generation_started_while_waiting() {
        let (ctx, id) = gen_setup();
        let own = LaunchOwnership::default();
        // delete 开头门卫通过：行非存活（用户已 stop）
        assert!(ctx.instances.mark_stopped_if_alive(&id, 10).unwrap());

        // delete 在 wait_idle（全局等母本固化）期间，并发 start 拿到启动权并开启新代
        assert!(ctx.instances.mark_starting(&id).unwrap());
        let g2 = own.begin(&id);
        assert!(own.claim_proxy(&id, g2));

        // delete 走到删行段：复检看到 starting → 409（不删行、不失主新代）
        let err = delete_row(&ctx.instances, &own, &id).unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(err.code(), "INSTANCE_ALREADY_RUNNING");
        assert!(err.to_string().contains("必须先停止再删除"), "复检 409 与原开头门卫同码同文案: {err}");
        assert!(own.is_current(&id, g2), "新代不得被 delete 误作废");
        assert!(own.owns_proxy(&id, g2), "新代代理归属仍在");
        let row = ctx.instances.get(&id).unwrap();
        assert_eq!(row.status, InstanceStatus::Starting, "新代行未被删除也未被作废");
    }

    /// 行为测试：删行段赢家（行非存活且无并发 start）——先失主旧代再 CAS 删行；
    /// 旧代随后收尾不得再写行（行已不存在）但仍回收自己接管的代理
    #[tokio::test]
    async fn delete_row_revokes_stale_generation_and_removes_row() {
        use crate::infrastructure::proxy::ProxyRegistry;

        let (ctx, id) = gen_setup();
        let own = LaunchOwnership::default();
        let process = GenTestProcess::new();
        let proxy = ProxyRegistry::new();

        // 在途旧代：已接管代理，但行已被 reconciler starting 超时兑底置 error
        let g1 = own.begin(&id);
        assert!(own.claim_proxy(&id, g1));
        start_test_proxy(&proxy, &id).await;
        assert!(ctx.instances.mark_error_if_starting(&id).unwrap());

        delete_row(&ctx.instances, &own, &id).unwrap();
        assert!(!own.is_current(&id, g1), "CAS 删行之前必须令在途启动失主");
        assert!(
            ctx.instances.get(&id).unwrap_err().code() == "INSTANCE_NOT_FOUND",
            "行已删除"
        );

        // 旧代随后收尾：行不存在 → 不写行/不发事件；仍归本代的代理必须回收
        let out = launch_abort(&ctx.instances, &process, &proxy, &own, &id, g1, None).await;
        assert!(!out.current && !out.marked_error);
        assert!(!proxy.is_running(&id), "自己接管的代理仍要被回收");
    }
}
