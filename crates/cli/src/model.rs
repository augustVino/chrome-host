//! Agent API 响应 DTO（纯数据镜像层）。
//!
//! 规矩：
//! 1. 本文件只允许 serde 属性 + 字段，**零方法零逻辑** —— 行为只属于 client/cli 层；
//! 2. 每个结构体镜像 src-tauri 服务端的真实 serde 线上形态（来源文件见各条注释），
//!    服务端改字段时必须同步本文件，否则 tests/contract.rs 契约测试先红（防静默错解）；
//! 3. CLI 只消费响应，理论上只需 Deserialize；同时派生 Serialize 供
//!    output.rs 的 `--json` 模式把 DTO「服务端原样」回写 stdout（两种模式无信息差），
//!    serde 属性两侧一致时序列化是恒等往返，不会引入形状漂移。

use serde::{Deserialize, Serialize};

/// 来源：src-tauri/src/domain/environment.rs `HostsSourceType`（lowercase 两变体）。
/// `Unknown` 兜底（与 InstanceStatus 同理）：服务端未来新增类型时旧 CLI 反序列化为 Unknown
/// 而不是报错；命令层显示为 "unknown"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostsSourceType {
    Local,
    Remote,
    #[serde(other)]
    Unknown,
}

/// 来源：src-tauri/src/domain/environment.rs `Environment`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub id: String,
    pub name: String,
    /// hosts 源类型；旧服务端无此字段 → None（命令层回退恒按 remote 显示，与服务端存储缺省一致）
    #[serde(default)]
    pub hosts_source_type: Option<HostsSourceType>,
    /// local 源 hosts 文本，可空
    #[serde(default)]
    pub hosts_local_text: Option<String>,
    /// remote 源 URL，可空
    pub hosts_source_url: Option<String>,
    pub icon: Option<String>,
    /// 附加启动参数（高级逃生口）
    pub startup_args: Option<String>,
    pub keep_alive: bool,
    /// 登录态回写策略（off / first-login / always）；旧服务端无此字段 → None
    #[serde(default)]
    pub session_capture: Option<String>,
    /// 环境身份色覆盖（g1..g8）；None/null = 自动按 id 哈希派生；旧服务端无此字段 → None
    #[serde(default)]
    pub color: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 来源：POST /api/v1/environments/{id}/hosts/refresh 响应（api/environments.rs refresh_hosts）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostsRefreshResult {
    pub environment_id: String,
    pub rules: usize,
    pub updated_instances: Vec<String>,
    /// 存活但没有代理的实例（启动时环境没有 hosts）：新规则对它们不生效，需 restart。
    /// 旧服务端不返回该键 → 空
    #[serde(default)]
    pub skipped_instances: Vec<String>,
}

/// 来源：src-tauri/src/application/environment_service.rs `EnvironmentSummary`。
/// flatten 平铺 Environment 字段 + 运行摘要，与 GUI/MCP 消费的同源。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentSummary {
    #[serde(flatten)]
    pub environment: Environment,
    pub running_instances: i64,
    pub total_instances: i64,
}

/// 来源：src-tauri/src/domain/instance.rs `InstanceStatus`（lowercase 全集 7 变体）。
///
/// `Unknown` 兜底变体：服务端未来新增状态时，旧 CLI 反序列化为 Unknown 而**不是报错**
/// ——契约测试之外的运行期防线（CLI 不因服务端演进直接崩溃）。
/// 命令层渲染时应把 Unknown 显示为 "unknown"，且不参与「存活」（running/starting）判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstanceStatus {
    Created,
    Starting,
    Running,
    Stopping,
    Stopped,
    Error,
    Crashed,
    #[serde(other)]
    Unknown,
}

/// 来源：src-tauri/src/domain/instance.rs `Instance`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    pub id: String,
    /// 可选实例名（同环境唯一）；旧服务端无此字段 → None
    #[serde(default)]
    pub name: Option<String>,
    pub environment_id: String,
    pub login_profile_id: Option<String>,
    pub profile_dir: String,
    pub pid: Option<u32>,
    pub cdp_port: Option<u16>,
    /// 实例本地代理端口（hosts 注入通道，0.8.0）；旧服务端 → None。序列化保留 null 键：
    /// `--json` 形态与服务端一致（jq `has()` 与 `== null` 语义不分叉）
    #[serde(default)]
    pub proxy_port: Option<u16>,
    /// 实例覆盖色（g1..g8）；缺省/null = 继承环境身份色（旧服务端无此字段 → None）
    #[serde(default)]
    pub color: Option<String>,
    /// 绑定的代理套组 id；null = 未绑定（旧服务端无此字段 → None）
    #[serde(default)]
    pub proxy_set_id: Option<String>,
    pub status: InstanceStatus,
    /// 启动时固化的 hosts 映射快照 JSON（服务端原样字符串，CLI 不解析）
    pub host_rules: Option<String>,
    pub browser_version: Option<String>,
    pub started_at: Option<i64>,
    pub stopped_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 来源：src-tauri/src/application/instance_service.rs `InstanceView`（GET /api/v1/instances）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceView {
    #[serde(flatten)]
    pub instance: Instance,
    /// 孤儿实例（环境已删）时服务端回退为 environment_id
    pub environment_name: String,
}

/// 来源：src-tauri/src/application/instance_service.rs `CdpEndpoint`（GET /api/v1/instances/{id}/cdp）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpEndpoint {
    pub instance_id: String,
    pub host: String,
    pub port: u16,
    pub http_url: String,
    pub web_socket_url: Option<String>,
}

/// 来源：src-tauri/src/infrastructure/cdp/client.rs `Target`
/// （POST /api/v1/instances/{id}/tabs、GET /api/v1/instances/{id}/tabs 的元素）。
/// 线上形态 `{id, type, title, url}`：`type` 是服务端显式 rename，**不是** camelCase 的
/// `targetType` —— 以服务端代码为准。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub title: String,
    pub url: String,
}

/// 来源：src-tauri/src/domain/extension.rs `ExtensionType`（lowercase）。
/// `Unknown` 兜底语义同 [`InstanceStatus`]：服务端加新类型时 CLI 不崩。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionType {
    System,
    User,
    #[serde(other)]
    Unknown,
}

/// 来源：src-tauri/src/domain/extension.rs `ExtensionStatus`（lowercase，读取时按文件系统惰性计算）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionStatus {
    Ready,
    Missing,
    Invalid,
    #[serde(other)]
    Unknown,
}

/// 来源：src-tauri/src/domain/extension.rs `Extension`。
/// 注意 `extension_type` 线上字段名是 `"type"`（服务端显式 rename），非 `extensionType`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Extension {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub manifest_version: Option<i64>,
    #[serde(rename = "type")]
    pub extension_type: ExtensionType,
    pub source_path: String,
    pub enabled: bool,
    pub status: ExtensionStatus,
    /// 仅声明 configFile 的内置物化扩展为 true（其余不可经 config API 写入；
    /// net-rules 已退役，当前无内置扩展声明 configFile）
    pub configurable: bool,
    /// 配置语法参考外链（chrome-host.json 的 configDocsUrl；仅 configurable 扩展非空）
    #[serde(default)]
    pub config_docs_url: Option<Vec<String>>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 来源：src-tauri/src/infrastructure/kernel/locator.rs `ChromeStatus`（GET /api/v1/kernel/status）。
/// 系统 Google Chrome 定位结果：`version` 由 `<binary> --version` 解析，探测失败为 null。
/// `source`："settings"（chromePath 覆盖）| "detected"（默认路径或 which）；未找到时全空。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KernelStatus {
    pub found: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    pub source: Option<String>,
}

/// 来源：src-tauri/src/application/health_service.rs `HealthCheck`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub suggestion: Option<String>,
}

/// 来源：src-tauri/src/application/health_service.rs `Counts`。
/// 服务端为 u64；CLI 统一 i64（计数值恒为非负小整数，反序列化兼容，
/// 避免无符号类型跨层传染到后续的表格/JSON 渲染）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub environments: i64,
    pub instances: i64,
    pub running: i64,
    pub extensions: i64,
}

/// 来源：src-tauri/src/application/health_service.rs `HealthReport`（GET /api/v1/health）。
/// `status` / `doctor` 两个命令共用的数据源。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthReport {
    /// chrome-host 应用版本
    pub version: String,
    /// 全部检查通过
    pub ok: bool,
    pub checks: Vec<HealthCheck>,
    pub counts: Counts,
    /// 主机标识：服务端数据目录 `host-id` 文件的内容（非凭证，随机 UUID）。旧服务端缺字段 → None
    #[serde(default)]
    pub host_id: Option<String>,
    /// 应用数据目录（主机侧路径）；CLI 据此读本地 `<dataDir>/host-id` 做同机判定（见 diag::same_host）
    #[serde(default)]
    pub data_dir: Option<String>,
}

// ---------------------------------------------------------------------------
// 能力补齐端点的响应 DTO（来源见各条注释）。
// ---------------------------------------------------------------------------

/// 来源：src-tauri/src/application/activity.rs `AppEvent`
/// （GET /api/v1/environments/{id}/activity 的元素）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppEvent {
    pub ts: i64,
    pub level: String,
    pub event: String,
    /// 孤儿事件（环境已删）时为 null
    pub environment_id: Option<String>,
    pub target_id: Option<String>,
    pub message: String,
}

/// 来源：src-tauri/src/api/environments.rs `status` handler 内联的计数对象
/// （GET /api/v1/environments/{id}/status）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvInstanceCounts {
    pub total: i64,
    pub running: i64,
    pub starting: i64,
    pub stopped: i64,
    /// 服务端把 Error 与 Crashed 合并计入本档（match 分支即如此）
    pub error: i64,
}

/// 来源：src-tauri/src/api/environments.rs `status` handler 的响应形状
/// （GET /api/v1/environments/{id}/status）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvStatus {
    pub environment_id: String,
    pub instances: EnvInstanceCounts,
}

/// 来源：src-tauri/src/application/settings_service.rs `AppSettingsView`
/// （GET / PUT /api/v1/settings）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettingsView {
    pub developer_mode: bool,
    pub env_label_position: String,
    /// 全局默认起始页（空 = 打开 about:blank）
    pub default_start_url: String,
    /// 远程接入（v2 新增；旧版应用无此字段 → serde default 保证 CLI 兼容不破）
    #[serde(default)]
    pub remote_access_enabled: bool,
    #[serde(default)]
    pub remote_access_ssh_target: String,
    #[serde(default)]
    pub remote_access_token: String,
    /// 系统 Google Chrome 可执行文件路径（空 = 自动探测；非空须为已存在的文件）。
    /// 0.8.0 新增，旧版应用无此字段 → serde default 保证 CLI 兼容不破
    #[serde(default)]
    pub chrome_path: String,
    /// 上游代理（空 = 直连；`http://host[:port]` / `socks5://host[:port]`，未命中 hosts
    /// 的流量与 hosts 源拉取经它）。0.8.0 新增，serde default 保证旧版应用兼容
    #[serde(default)]
    pub upstream_proxy: String,
    /// 实例主题色开关：on（默认）/ off（off 时不追加强制主题参数/不写 theme prefs）。
    /// 旧版应用无此字段 → serde default 兜底为 on（不破 CLI 兼容）
    #[serde(default = "default_instance_theme_color")]
    pub instance_theme_color: String,
    /// 远程 hosts 启动策略：strict（默认）/ fallback-cache。旧版应用无此字段 → serde default
    /// 兜底为 strict（不破 CLI 兼容）
    #[serde(default = "default_hosts_startup_policy")]
    pub hosts_startup_policy: String,
}

fn default_instance_theme_color() -> String {
    "on".to_string()
}

fn default_hosts_startup_policy() -> String {
    "strict".to_string()
}

/// 来源：POST /api/v1/instances/{id}/cdp/sessions（v2 远程接入）。
/// baseUrl 为代理路径前缀，客户端拼上自身可达的 scheme://host:port 使用。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpSessionView {
    pub session_id: String,
    pub base_url: String,
    /// 过期时刻（epoch ms）
    pub expires_at: i64,
}

/// 来源：src-tauri/src/domain/login_profile.rs `LoginProfileStatus`（snake_case 全集 4 变体）。
/// `Unknown` 兜底语义同 [`InstanceStatus`]：服务端未来新增状态时旧 CLI 反序列化为
/// Unknown 而**不是报错**（服务端演进不直接击穿 CLI 进程）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginProfileStatus {
    NotConfigured,
    Ready,
    Capturing,
    Error,
    #[serde(other)]
    Unknown,
}

/// 来源：src-tauri/src/application/profile_service.rs `LoginProfileView`
/// （GET/POST /api/v1/environments/{id}/login-profile[/launch|/capture|/reset]）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginProfileView {
    pub id: String,
    pub name: String,
    pub status: LoginProfileStatus,
    pub snapshot_version: i64,
    pub instances_using: i64,
    pub last_captured_at: Option<i64>,
}

/// 来源：src-tauri/src/application/profile_service.rs `LoginProfileRow`
/// （GET /api/v1/login-profiles 的元素）。与 [`LoginProfileView`] 的差异：
/// 多环境名、**无 cdpPort**（列表页不需要自动化入口字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginProfileRow {
    pub id: String,
    pub environment_id: String,
    pub environment_name: String,
    pub name: String,
    pub status: LoginProfileStatus,
    pub snapshot_version: i64,
    pub instances_using: i64,
    pub last_captured_at: Option<i64>,
}

/// 来源：src-tauri/src/api/instances.rs `status` handler 的精简视图
/// （GET /api/v1/instances/{id}/status）。与全量 [`Instance`] 的分工：
/// 轻量轮询（本视图无 profileDir 等重字段）vs 完整详情（instance_get）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceStatusView {
    pub id: String,
    /// 与全量 Instance 同源的 lowercase 状态枚举（复用而非另立，防双源漂移）
    pub status: InstanceStatus,
    pub pid: Option<u32>,
    pub cdp_port: Option<u16>,
    pub browser_version: Option<String>,
    /// 实例覆盖色（g1..g8）；null/缺失 = 继承环境身份色（旧服务端无此字段 → None）
    #[serde(default)]
    pub color: Option<String>,
}

/// 来源：src-tauri/src/application/instance_service.rs `InstanceExtensionItem`
/// （GET/PATCH /api/v1/instances/{id}/extensions 响应 extensions[] 元素）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceExtensionItem {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub manifest_version: Option<i64>,
    /// 线上字段名是 `"type"`（服务端显式 rename），非 extensionType
    #[serde(rename = "type")]
    pub extension_type: ExtensionType,
    pub enabled: bool,
    pub status: ExtensionStatus,
    pub configurable: bool,
    #[serde(default)]
    pub config_docs_url: Option<Vec<String>>,
    /// 下一次启动是否生效（system 恒 true；user = 已配置按列入 / 未配置按库默认 enabled）
    pub selected: bool,
    /// system 扩展锁定：不可禁停/移除，始终加载
    pub locked: bool,
}

/// 来源：src-tauri/src/application/instance_service.rs `InstanceExtensionsView`
/// （GET/PATCH /api/v1/instances/{id}/extensions）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceExtensionsView {
    pub instance_id: String,
    /// false（extensionIds=null）= 未按实例配置，沿用库默认启用的用户扩展；
    /// true 且 extensionIds=[] = 明确不装任何用户扩展
    pub configured: bool,
    pub extension_ids: Option<Vec<String>>,
    pub extensions: Vec<InstanceExtensionItem>,
}

// ===== Session 身份层（实例即登录源）=====

/// GET /api/v1/environments/{id}/session 响应。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    pub environment_id: String,
    /// off / first-login / always
    pub policy: String,
    pub generation: i64,
    pub exported_at: Option<i64>,
    pub source_instance_id: Option<String>,
    pub cookie_count: i64,
    #[serde(default)]
    pub history: Vec<SessionGeneration>,
}

/// 保险库历史代（新 → 旧）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionGeneration {
    pub generation: i64,
    pub exported_at: i64,
    pub source_instance_id: Option<String>,
    pub cookie_count: i64,
}

/// POST .../login-profile/capture {fromInstanceId} 响应。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCaptureResult {
    pub environment_id: String,
    pub instance_id: String,
    pub generation: i64,
    pub cookie_count: i64,
}

/// 来源：src-tauri/src/application/proxy_set_service.rs `ProxySetView`（GET /proxy-sets 元素、
/// PUT /proxy-sets 响应的 set）。规则以规范形态回显；旧服务端无这些端点 → 请求 404（路由不存在）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySetView {
    pub id: String,
    pub name: String,
    /// 规范形态规则（CLI 只计数与 --json 回写，不解析字段）
    pub local_maps: Vec<serde_json::Value>,
    pub remote_maps: Vec<serde_json::Value>,
    /// 套组级上游；null = 跟随全局 upstreamProxy
    pub upstream: Option<ProxySetUpstream>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 来源：src-tauri/src/domain/proxy_rules.rs `RemoteProxy`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySetUpstream {
    /// false = 配置了但关着（跟随全局）
    pub enabled: bool,
    /// http / socks5
    pub scheme: String,
    pub host: String,
    /// 0 = 按缺省（http 80 / socks5 1080）
    #[serde(default)]
    pub port: u16,
}

/// 来源：src-tauri/src/application/instance_service.rs `ProxyPolicyPush`（PATCH /instances/{id}
/// 响应的 proxySetApplied）。绑定/解绑代理套组对运行中实例生效了多少——`applied` 之外
/// 三种都代表「有部分或全部没生效」，CLI 文案必须据此分流，不能一律报「已热更新」
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxySetApplied {
    /// 代理在跑：明文 HTTP 的 maps + 套组级上游已热更新，HTTPS 的 maps 已在页面层生效
    /// （新连接生效，在途连接不重连）
    Applied,
    /// 实例运行中但未经代理（启动时无 hosts 且未绑定套组，Chrome 不带 --proxy-server）：
    /// HTTPS 的 maps 已在页面层生效；明文 HTTP 的 maps 与套组级上游 restart 后生效
    HttpsOnly,
    /// 本次不生效（代理未运行且页面层无可下发或下发失败）：restart 后生效
    NeedsRestart,
    /// 实例未运行：下次 start 生效
    NotRunning,
}

/// 来源：PATCH /api/v1/instances/{id}（proxySetId）响应 `{ instance, proxySetApplied }`。
/// table 模式渲染 instance 的 kv 行 + 一行生效状态；`--json` 原样回写整个结构
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySetBinding {
    pub instance: Instance,
    pub proxy_set_applied: ProxySetApplied,
}
