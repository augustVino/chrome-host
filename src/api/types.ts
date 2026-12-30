/// 与后端 camelCase 序列化对齐的类型

/// hosts 源类型（domain/environment.rs HostsSourceType，lowercase）
export type HostsSourceType = 'local' | 'remote';

export interface Environment {
  id: string;
  name: string;
  /** v0.8.0 新增；旧版应用无此字段 */
  hostsSourceType: HostsSourceType;
  /** local 源的 hosts 格式文本；remote 源为 null */
  hostsLocalText: string | null;
  hostsSourceUrl: string | null;
  icon: string | null;
  startupArgs: string | null;
  keepAlive: boolean;
  /** 登录态回写策略（off / first-login / always） */
  sessionCapture: SessionCapture;
  /** 环境身份色覆盖（g1..g8）；null = 自动按 id 哈希派生 */
  color: string | null;
  createdAt: number;
  updatedAt: number;
}

export interface EnvironmentSummary extends Environment {
  runningInstances: number;
  totalInstances: number;
}

/** POST /environments/:id/hosts/refresh 响应 */
export interface HostsRefreshResult {
  environmentId: string;
  rules: number;
  updatedInstances: string[];
  /** 启动时环境无 hosts、未挂代理的存活实例：新规则对它们不生效，需重启才吃到（旧版应用无此字段） */
  skippedInstances?: string[];
}

export type InstanceStatus =
  | 'created'
  | 'starting'
  | 'running'
  | 'stopping'
  | 'stopped'
  | 'error'
  | 'crashed';

export interface Instance {
  id: string;
  /** 可选实例名（同环境内唯一）；旧版应用无此字段 */
  name?: string | null;
  environmentId: string;
  /** 实例本地代理端口（hosts 注入通道，0.8.0）；环境无 hosts / 旧版应用 → null/缺失 */
  proxyPort?: number | null;
  /** 实例覆盖色（g1..g8）；null = 继承环境身份色（同环境多实例并行区分用） */
  color: string | null;
  /** 绑定的代理套组 id；null = 未绑定（旧版应用无此字段） */
  proxySetId?: string | null;
  loginProfileId: string | null;
  profileDir: string;
  pid: number | null;
  cdpPort: number | null;
  status: InstanceStatus;
  /** hosts 映射快照 JSON（Record<host, ip>） */
  hostRules: string | null;
  browserVersion: string | null;
  startedAt: number | null;
  stoppedAt: number | null;
  createdAt: number;
}

export interface CdpEndpoint {
  instanceId: string;
  /** CDP 绑定地址（固定 127.0.0.1；网络地址语义，与环境起始页 host 无关） */
  host: string;
  port: number;
  httpUrl: string;
  webSocketUrl: string | null;
}

/** 登录态回写策略 */
export type SessionCapture = 'off' | 'first-login' | 'always';

/** 环境登录态文件快照视图 */
export interface LoginProfileView {
  id: string;
  name: string;
  status: 'not_configured' | 'ready' | 'capturing' | 'error';
  snapshotVersion: number;
  instancesUsing: number;
  lastCapturedAt: number | null;
}

/** 会话身份层历史代 */
export interface SessionGenerationView {
  generation: number;
  exportedAt: number;
  sourceInstanceId: string | null;
  cookieCount: number;
}

/** GET /environments/:id/session 与 restore 响应 */
export interface SessionStatusView {
  environmentId: string;
  policy: SessionCapture;
  generation: number;
  exportedAt: number | null;
  sourceInstanceId: string | null;
  cookieCount: number;
  history: SessionGenerationView[];
}

/** 浏览器内核（系统 Google Chrome）定位结果（GET /kernel/status） */
export interface KernelStatus {
  found: boolean;
  path: string | null;
  /** `<binary> --version` 解析的四段版本号；探测失败为 null */
  version: string | null;
  /** 'settings'（chromePath 覆盖）| 'detected'（默认路径 / which）| null（未找到） */
  source: 'settings' | 'detected' | null;
}

export interface EnvStatusSummary {
  environmentId: string;
  instances: { total: number; running: number; starting: number; stopped: number; error: number };
}

export interface ApiError {
  code: string;
  message: string;
}

/** 应用内事件（Activity 流） */
export interface AppEvent {
  ts: number;
  level: string;
  event: string;
  environmentId: string | null;
  targetId: string | null;
  message: string;
}

/** 应用设置（Developer Mode） */
export interface AppSettings {
  developerMode: boolean;
  envLabelPosition: 'top-left' | 'top-right' | 'bottom-left' | 'bottom-right';
  /** 全局默认起始页（空 = about:blank） */
  defaultStartUrl: string;
  /** 远程接入：开启 = 应用守护 SSH 隧道（仅转发 17890） */
  remoteAccessEnabled: boolean;
  /** SSH 目标（user@host 或 ~/.ssh/config 别名） */
  remoteAccessSshTarget: string;
  /** 远程访问令牌（首次开启自动生成；隧道落地监听器 Bearer 校验用） */
  remoteAccessToken: string;
  /** 系统 Google Chrome 可执行文件路径（空 = 自动探测） */
  chromePath: string;
  /** 上游代理（空 = 直连；http://host[:port] / socks5://host[:port]）：实例内未命中 hosts 的流量
   *  与 hosts 源拉取经它；命中 hosts 的流量永远直连映射 IP。保存即生效，无需重启 */
  upstreamProxy: string;
  /** 实例主题色开关（'on' 默认 / 'off'：off 时不追加强制主题参数，profile 名/头像照旧） */
  instanceThemeColor: 'on' | 'off';
  /** 远程 hosts 启动策略：strict（默认，失败即失败）/ fallback-cache（失败时用实例规则快照降级） */
  hostsStartupPolicy: 'strict' | 'fallback-cache';
}

/** 远程接入隧道状态（GET /remote-access/status） */
export interface RemoteAccessStatus {
  enabled: boolean;
  target: string;
  /** unsupported：非 unix 主机（Windows）不支持隧道，不 spawn 不重试 */
  state: 'disabled' | 'connecting' | 'connected' | 'reconnecting' | 'unsupported';
  lastError: string | null;
  /** 进入当前状态的时刻（epoch ms） */
  since: number;
  pid: number | null;
  /** 重连次数（本次 enabled 会话累计；关闭再开启归零） */
  restarts: number;
  /** 本机落地监听器 17891 是否就绪：connected 但为 false 时远端流量不会到达本应用 */
  landingReady: boolean;
}


/** ：Extension 一级资源（status 由后端每次读取时惰性计算） */
export interface Extension {
  id: string;
  name: string;
  description: string | null;
  version: string | null;
  manifestVersion: number | null;
  type: 'system' | 'user';
  sourcePath: string;
  enabled: boolean;
  status: 'ready' | 'missing' | 'invalid';
  /** 声明了 configFile 的物化扩展为 true（0.8.0 内置无），可经 config API 写入 */
  configurable: boolean;
  /** 配置语法参考外链（仅 configurable 扩展非空） */
  configDocsUrl: string[] | null;
  createdAt: number;
  updatedAt: number;
}

/** GET /extensions/:id/config 响应（未配置 → config: null） */
export interface ExtensionConfigView {
  environmentId: string | null;
  config: unknown;
}

/** 实例级扩展配置项（GET/PATCH /instances/:id/extensions） */
export interface InstanceExtensionItem {
  id: string;
  name: string;
  version: string | null;
  manifestVersion: number | null;
  type: 'system' | 'user' | 'unknown';
  /** 库级默认启用状态（仅作用于未按实例配置的实例；已配置实例按 extensionIds 列入生效） */
  enabled: boolean;
  status: 'ready' | 'missing' | 'invalid';
  configurable: boolean;
  configDocsUrl: string[] | null;
  /** 下一次启动是否生效（system 恒 true；user 已配置按列入 / 未配置按 enabled） */
  selected: boolean;
  locked: boolean;
}

export interface InstanceExtensionsView {
  instanceId: string;
  configured: boolean;
  extensionIds: string[] | null;
  extensions: InstanceExtensionItem[];
}

/** 实例标签页目标（GET /instances/:id/tabs，仅 type="page"） */
export interface InstanceTab {
  id: string;
  type?: string;
  title: string;
  url: string;
}

/** 常驻诊断查询响应的证据边界 meta（console / network 查询恒带） */
export interface DiagnosticsMeta {
  /** 环溢出累计丢弃条数（只增不清零） */
  dropped: number;
  /** 环固定容量（console 500 / network 1000） */
  capacity: number;
  /** watcher 挂载时刻（epoch ms）；null = watcher 未运行，早于此的数据从未被采集 */
  since: number | null;
  /** 是否活采集（false = 实例运行中但 watcher 尚未就绪 / 已断） */
  live: boolean;
  /** network 查询恒为 "completed"：进行中请求不可见 */
  scope?: string;
}

/** 常驻诊断条目（console / network / screenshot） */
export interface InstanceConsoleEntry {
  ts: number;
  level: string;
  text: string;
  source: string;
  targetUrl: string;
}

export interface InstanceNetworkEntry {
  ts: number;
  method: string;
  url: string;
  status: number | null;
  error: string | null;
  durationMs: number | null;
  targetUrl: string;
}

/** 代理归因日志条目（GET /instances/:id/proxy/stats 的 logs[]） */
export interface ProxyLogEntry {
  /** ISO 8601 UTC 毫秒（条目结束时刻） */
  ts: string;
  kind: 'hosts' | 'local-map' | 'remote-map' | 'upstream' | 'direct' | 'error';
  method: string;
  /** 归一化后的请求主机（与 hosts 查表同口径） */
  host: string;
  /** 归因 URL：只保留 scheme://host[:port]/path（去掉 query/fragment 防令牌泄漏） */
  url: string;
  /** 明文 HTTP 响应状态；CONNECT 隧道为 null */
  status: number | null;
  durationMs: number | null;
  /** 实际出口：映射 IP:端口 / 上游地址 / 直连为空串 */
  upstream: string;
  error: string | null;
}

/** hosts 命中统计（仅命中 hosts 映射 IP 的成功转发计数） */
export interface ProxyHostHit {
  host: string;
  configuredIp: string;
  lastPeerAddr: string;
  hits: number;
  lastHitAt: string;
}

/** 代理套组的本地目录映射规则（规范形态；PUT 时也接受 {match, targetDir} glob 输入） */
export interface LocalMapRule {
  id?: string;
  enabled?: boolean;
  /** http / https / 空串（两者都匹配） */
  protocol?: string;
  /** 精确 host，不支持通配 */
  host: string;
  /** 尾部 * = 前缀通配（最长前缀优先）；空 = /* */
  path?: string;
  /** 本地绝对路径（目录或单文件） */
  localDir: string;
  caseSensitive?: boolean;
}

/** 代理套组的远程 URL 改写规则 */
export interface RemoteMapRule {
  id?: string;
  enabled?: boolean;
  protocol?: string;
  host: string;
  path?: string;
  /** 空 → https */
  targetProtocol?: string;
  targetHost: string;
  /** 尾部 * 处替换请求余量；空 = /* */
  targetPath?: string;
  caseSensitive?: boolean;
}

/** 套组级上游代理 */
export interface ProxySetUpstream {
  enabled?: boolean;
  /** http / socks5 */
  scheme?: string;
  host: string;
  /** 0 / 缺省 = 按协议默认端口 */
  port?: number;
}

/** GET /proxy-sets 元素 / PUT /proxy-sets 响应的 set */
export interface ProxySetView {
  id: string;
  name: string;
  localMaps: LocalMapRule[];
  remoteMaps: RemoteMapRule[];
  /** null = 跟随全局 upstreamProxy */
  upstream: ProxySetUpstream | null;
  createdAt: number;
  updatedAt: number;
}

/** PUT /proxy-sets 响应 */
export interface SaveProxySetResult {
  set: ProxySetView;
  /** 全部生效的运行中实例 id（代理在跑：明文 HTTP 的 maps + 套组级上游已热推，HTTPS 的 maps 已下发页面层） */
  appliedTo: string[];
  /** 运行中但未经代理（启动时无 hosts 且未绑定套组，Chrome 不带 --proxy-server）、HTTPS 映射已生效而明文 HTTP 映射与套组级上游 restart 后才生效的实例 id */
  httpsOnly: string[];
  /** 本次不生效（代理未运行且页面层无可下发或下发失败）、restart 后才生效的实例 id；与 appliedTo / httpsOnly 互斥 */
  needsRestart: string[];
}

/** PATCH /instances/:id（proxySetId）响应的生效四态：运行中但未经代理的实例不能被报成「已热更新」，半生效要让用户看懂「https 已生效、http 需重启」 */
export type ProxySetApplied = 'applied' | 'https-only' | 'needs-restart' | 'not-running';

/** PATCH /instances/:id（绑定 / 解绑代理套组）响应 */
export interface ProxySetBinding {
  instance: Instance;
  /** applied = 代理在跑、两层都已热推；https-only = 实例运行中但未经代理：HTTPS 映射已生效，明文 HTTP 映射与套组级上游 restart 后生效；needs-restart = 本次不生效，restart 后生效；not-running = 下次启动生效 */
  proxySetApplied: ProxySetApplied;
}

/** DELETE /proxy-sets/:id 响应 */
export interface DeleteProxySetResult {
  deleted: boolean;
  id: string;
}

/** GET /instances/:id/proxy/stats 响应 */
export interface ProxyStatsView {
  instanceId: string;
  running: boolean;
  proxyPort: number | null;
  hostsHits: ProxyHostHit[];
  logs: ProxyLogEntry[];
  meta: {
    dropped: number;
    capacity: number;
    persisted: boolean;
    persistedLines: number;
    truncatedLines: number;
    /** 落盘失败的累计行数（磁盘满 / 权限变更等）；非零 = 文件里缺行且无标记，证据不完整。旧版应用无此字段 */
    persistedFailedLines?: number;
  };
}
