import type {
  ApiError,
  AppEvent,
  DeleteProxySetResult,
  DiagnosticsMeta,
  Environment,
  ExtensionConfigView,
  HostsRefreshResult,
  HostsSourceType,
  Instance,
  InstanceConsoleEntry,
  InstanceExtensionsView,
  InstanceNetworkEntry,
  InstanceTab,
  LocalMapRule,
  LoginProfileView,
  ProxySetBinding,
  ProxySetView,
  ProxyStatsView,
  ProxySetUpstream,
  RemoteMapRule,
  SaveProxySetResult,
  SessionCapture,
  SessionStatusView,
} from './types';

const BASE = 'http://127.0.0.1:17890/api/v1';

/** 后端统一错误→ 前端错误对象；UI 依赖 code 做文案映射 */
export class RequestError extends Error {
  readonly code: string;
  constructor(err: ApiError) {
    super(err.message);
    this.code = err.code;
  }
}

/** 网络层错误的统一中文兑底：界面不出现 Failed to fetch / Load failed 这类英文堆栈 */
const NETWORK_ERROR_TEXT = '无法连接本地服务，请确认 Chrome Host 仍在运行';
const TIMEOUT_ERROR_TEXT = '读取超时，请稍后重试';
const CANCELLED_ERROR_TEXT = '请求已取消';
/** 仅当消息本身是中文（后端业务文案）时才直接展示 */
const CJK = /[\u4e00-\u9fff]/;

const ERROR_TEXT: Record<string, string> = {
  HOSTS_SOURCE_INVALID: 'hosts 配置源须为 http(s):// 开头的合法 URL',
  HOSTS_FETCH_FAILED: 'hosts 配置拉取失败（源不可达或服务异常）',
  HOSTS_EMPTY: 'hosts 配置中没有可生效的映射（127.0.0.1 / ::1 / 0.0.0.0 等回环/系统地址会被过滤）',
  KERNEL_NOT_READY: '未找到 Google Chrome（或 chromePath 失效）',
  INSTANCE_START_FAILED: '浏览器启动失败（CDP 未就绪）',
  INSTANCE_ALREADY_RUNNING: '实例已在运行',
  INSTANCE_NOT_RUNNING: '实例未在运行',
  ENVIRONMENT_HAS_RUNNING_INSTANCES: '环境仍有运行中的实例，请先停止',
  ENVIRONMENT_NOT_FOUND: '环境不存在（可能已被其它入口删除，请刷新）',
  PROFILE_IN_USE: '登录浏览器运行中，请先关闭再操作',
  PROFILE_SNAPSHOT_FAILED: '快照捕获失败',
  EXTENSION_SYSTEM_LOCKED: '系统扩展不可修改',
  EXTENSION_NOT_FOUND: '扩展不存在',
  EXTENSION_CONFIG_INVALID: '扩展配置不合法（仅声明 configFile 的内置扩展可配置；体 ≤64KB；须为 JSON 对象）',
  INVALID_REQUEST: '请求参数不合法',
  PROXY_SET_NOT_FOUND: '代理套组不存在（可能已被删除，请刷新）',
  PROXY_SET_IN_USE: '代理套组仍被实例绑定，请先在实例上解绑',
  PROXY_SET_NAME_CONFLICT: '代理套组名已存在',
  UPSTREAM_PROXY_INVALID: '上游代理无效（仅支持 http:// / socks5://，不接受账号密码与路径）',
  UNAUTHORIZED: '远程访问令牌缺失或不正确（Bearer token）',
  REMOTE_ACCESS_TARGET_INVALID: 'SSH 目标不能为空，且不能以 - 开头或包含空白字符',
  CLIENT_TIMEOUT: TIMEOUT_ERROR_TEXT,
};

/** 状态已变的冲突（Chrome 已退出/实例已不在）不是用户错误：静默刷新而非报错 */
export function isStaleConflict(e: unknown): boolean {
  return (
    e instanceof RequestError &&
    ['INSTANCE_NOT_RUNNING', 'INSTANCE_ALREADY_RUNNING', 'PROFILE_IN_USE'].includes(e.code)
  );
}

export function errorText(e: unknown): string {
  if (e instanceof RequestError) {
    const known = ERROR_TEXT[e.code];
    if (known) return known;
    // 未入映射表：后端 message 可能是可读中文，否则用错误码兑底，不透传英文技术文案
    return CJK.test(e.message) ? e.message : `请求失败（${e.code}）`;
  }
  // setTimeout 超时已被 request 转成 CLIENT_TIMEOUT；此处剩下的是外部取消与浏览器网络层错误
  if (e instanceof Error) {
    if (e.name === 'AbortError') return CANCELLED_ERROR_TEXT;
    if (e.name === 'TimeoutError') return TIMEOUT_ERROR_TEXT;
    if (e instanceof TypeError) return NETWORK_ERROR_TEXT;
    return CJK.test(e.message) ? e.message : NETWORK_ERROR_TEXT;
  }
  if (typeof e === 'string') return CJK.test(e) ? e : NETWORK_ERROR_TEXT;
  return NETWORK_ERROR_TEXT;
}

/** 默认请求超时 15s：对账型 GET 在 CDP 探活卡住时不无限挂起（否则 busy 态永久锁死）；长操作调用处显式传 timeoutMs */
const DEFAULT_TIMEOUT_MS = 15_000;

/** 后端就绪门控：安装版 webview 加载本地文件极快，而 API server 在启动对账完成后才 spawn——
 * 首批请求会在启动窗口内连接失败（0.9.1 首启 toast 报错的根因）。这里以轻量探针等待就绪：
 * 就绪前所有业务请求挂起（Promise 缓存，只探测一轮），就绪后直通；探针超时上限 60s——后端
 * 真起不来（如端口被占降级禁用）时放行请求，让错误如实 toast 而非无限 loading。
 * 探活/调试页的裸 fetch（SettingsPage.checkApi / AgentApiPage）不走本门控——它们自身就是探测语义 */
let readyPromise: Promise<void> | null = null;
function waitForBackend(): Promise<void> {
  readyPromise ??= (async () => {
    const deadline = Date.now() + 60_000;
    while (Date.now() < deadline) {
      try {
        const ctl = new AbortController();
        const timer = setTimeout(() => ctl.abort(), 800);
        const resp = await fetch(`${BASE}/kernel/status`, { signal: ctl.signal });
        clearTimeout(timer);
        if (resp.ok) return;
      } catch {
        /* 启动期后端未就绪：静默重试 */
      }
      await new Promise((r) => setTimeout(r, 400));
    }
  })();
  return readyPromise;
}

/** request 的扩展参数：timeoutMs 覆盖默认超时；signal 为外部取消信号（与内部超时信号链接：任一 abort 即中止，外部取消透传 AbortError、不误报超时） */
type RequestOptions = RequestInit & { timeoutMs?: number };

async function request<T>(path: string, { timeoutMs = DEFAULT_TIMEOUT_MS, ...init }: RequestOptions = {}): Promise<T> {
  await waitForBackend();
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), timeoutMs);
  const external = init.signal;
  external?.addEventListener('abort', () => ctl.abort(), { once: true });
  let body: unknown;
  try {
    const resp = await fetch(`${BASE}${path}`, {
      headers: { 'content-type': 'application/json' },
      ...init,
      signal: ctl.signal,
    });
    // 2xx 空 body（如 DELETE 返回 204）→ null 当作成功；非 JSON 的 4xx/5xx 退化为 INTERNAL_ERROR。
    // body 读取阶段同样受 signal 约束：AbortError 不能被当成空 body 吞掉，需透传到下方超时判定
    body = await resp.json().catch((e: unknown): null => {
      if (ctl.signal.aborted) throw e;
      return null;
    });
    if (!resp.ok) {
      const err = (body as { error?: ApiError } | null)?.error;
      throw new RequestError(err ?? { code: 'INTERNAL_ERROR', message: `HTTP ${resp.status}` });
    }
  } catch (e) {
    // 超时 abort 抛的是 DOMException（AbortError），不是 RequestError：转成统一错误对象供 errorText 映射文案
    if (e instanceof RequestError) throw e;
    if (external?.aborted) throw e; // 调用方主动取消：透传 AbortError
    if (ctl.signal.aborted) throw new RequestError({ code: 'CLIENT_TIMEOUT', message: TIMEOUT_ERROR_TEXT });
    throw e;
  } finally {
    clearTimeout(timer);
  }
  return body as T;
}

export const api = {
  // environments
  listEnvironments: () => request('/environments'),
  createEnvironment: (body: {
    name: string;
    hostsSourceType?: HostsSourceType;
    hostsSourceUrl?: string | null;
    hostsLocalText?: string | null;
    color?: string | null;
  }) => request<Environment>('/environments', { method: 'POST', body: JSON.stringify(body) }),
  updateEnvironment: (
    id: string,
    body: Partial<{
      name: string;
      hostsSourceType: HostsSourceType | null;
      hostsSourceUrl: string | null;
      hostsLocalText: string | null;
      startupArgs: string | null;
      sessionCapture: SessionCapture;
      color: string | null;
    }>,
  ) => request<Environment>(`/environments/${id}`, { method: 'PATCH', body: JSON.stringify(body) }),
  deleteEnvironment: (id: string) => request(`/environments/${id}`, { method: 'DELETE', timeoutMs: 120_000 }),
  envStatus: (id: string) => request(`/environments/${id}/status`),
  stopAll: (id: string) => request<{ environmentId: string; stopped: string[] }>(`/environments/${id}/stop-all`, { method: 'POST', timeoutMs: 120_000 }),
  /** 重拉 remote hosts（local 源 → 400 HOSTS_SOURCE_INVALID） */
  refreshHosts: (id: string) => request<HostsRefreshResult>(`/environments/${id}/hosts/refresh`, { method: 'POST' }),

  // instances
  listInstances: (envId: string) => request<Instance[]>(`/environments/${envId}/instances`),
  createInstance: (envId: string, opts?: { name?: string }) =>
    request<Instance>(`/environments/${envId}/instances`, {
      method: 'POST',
      timeoutMs: 120_000,
      ...(opts?.name ? { body: JSON.stringify({ name: opts.name }) } : {}),
    }),
  getInstance: (id: string) => request<Instance>(`/instances/${id}`),
  startInstance: (id: string) => request(`/instances/${id}/start`, { method: 'POST', timeoutMs: 120_000 }),
  stopInstance: (id: string) => request(`/instances/${id}/stop`, { method: 'POST', timeoutMs: 120_000 }),
  restartInstance: (id: string) => request(`/instances/${id}/restart`, { method: 'POST', timeoutMs: 120_000 }),
  focusInstance: (id: string) => request(`/instances/${id}/focus`, { method: 'POST' }),
  cdpEndpoint: (id: string) => request<{ httpUrl: string; webSocketUrl?: string | null }>(`/instances/${id}/cdp`),
  listTabs: (id: string) => request<InstanceTab[]>(`/instances/${id}/tabs`),
  openTab: (id: string, url: string) =>
    request<{ id: string; url: string }>(`/instances/${id}/tabs`, { method: 'POST', body: JSON.stringify({ url }) }),
  deleteInstance: (id: string) => request(`/instances/${id}`, { method: 'DELETE', timeoutMs: 120_000 }),
  getProxyStats: (id: string, limit = 200) =>
    request<ProxyStatsView>(`/instances/${id}/proxy/stats?limit=${limit}`),
  getInstanceHar: (id: string) =>
    request<{ log?: { entries?: unknown[] } } & Record<string, unknown>>(`/instances/${id}/har`),
  clearProxyLogs: (id: string) =>
    request<{ ok: boolean }>(`/instances/${id}/proxy/logs/clear`, { method: 'POST' }),
  getInstanceExtensions: (id: string) =>
    request<InstanceExtensionsView>(`/instances/${id}/extensions`),
  // 列入即生效（不受库默认启用影响）；null = 重置为未配置（跟随库默认启用）
  setInstanceExtensions: (id: string, extensionIds: string[] | null) =>
    request<InstanceExtensionsView>(`/instances/${id}/extensions`, {
      method: 'PATCH',
      body: JSON.stringify({ extensionIds }),
    }),
  /** 设置实例覆盖色（g1..g8）；null = 清空覆盖、继承环境身份色。返回更新后的 Instance */
  setInstanceColor: (id: string, color: string | null) =>
    request<Instance>(`/instances/${id}/color`, {
      method: 'PATCH',
      body: JSON.stringify({ color }),
    }),
  /** 绑定 / 解绑实例的代理套组（null = 解绑）。返回 { instance, proxySetApplied }：带代理的运行中实例立即全部热更新；
   *  运行中但未经代理的实例 https-only（HTTPS 映射已生效、明文 HTTP restart 后生效）或 needs-restart（restart 后生效）；未运行 not-running（下次启动生效） */
  setInstanceProxySet: (id: string, proxySetId: string | null) =>
    request<ProxySetBinding>(`/instances/${id}`, {
      method: 'PATCH',
      body: JSON.stringify({ proxySetId }),
    }),

  // proxy sets（本地目录映射 / 远程 URL 改写 / 套组级上游）
  listProxySets: () => request<ProxySetView[]>('/proxy-sets'),
  /** 新建（无 id）或整组替换（有 id：未给字段清空）。返回 { set, appliedTo, httpsOnly, needsRestart } */
  saveProxySet: (body: {
    id?: string | null;
    name: string;
    localMaps?: LocalMapRule[];
    remoteMaps?: RemoteMapRule[];
    upstream?: ProxySetUpstream | null;
  }) =>
    request<SaveProxySetResult>('/proxy-sets', { method: 'PUT', body: JSON.stringify(body) }),
  deleteProxySet: (id: string) =>
    request<DeleteProxySetResult>(`/proxy-sets/${id}`, { method: 'DELETE' }),

  // login profile / session
  getLoginProfile: (envId: string) =>
    request<LoginProfileView>(`/environments/${envId}/login-profile`),
  captureLoginProfile: (envId: string, fromInstanceId?: string) =>
    request<unknown>(
      `/environments/${envId}/login-profile/capture`,
      fromInstanceId
        ? { method: 'POST', body: JSON.stringify({ fromInstanceId }) }
        : { method: 'POST' },
    ),
  resetLoginProfile: (envId: string) =>
    request<unknown>(`/environments/${envId}/login-profile/reset`, { method: 'POST' }),
  getSession: (envId: string) => request<SessionStatusView>(`/environments/${envId}/session`),
  restoreSession: (envId: string, generation: number) =>
    request<SessionStatusView>(`/environments/${envId}/session/restore`, {
      method: 'POST',
      body: JSON.stringify({ generation }),
    }),

  // settings
  getSettings: () => request('/settings'),
  updateSettings: (body: { developerMode?: boolean; envLabelPosition?: string; defaultStartUrl?: string; remoteAccessEnabled?: boolean; remoteAccessSshTarget?: string; chromePath?: string; upstreamProxy?: string; instanceThemeColor?: 'on' | 'off'; hostsStartupPolicy?: string }) =>
    request('/settings', { method: 'PUT', body: JSON.stringify(body) }),

  // remote access
  getRemoteStatus: () => request('/remote-access/status'),
  rotateRemoteToken: () => request<{ token: string }>('/remote-access/token', { method: 'POST' }),

  // activity
  getActivity: (envId: string, limit = 50) =>
    request<AppEvent[]>(`/environments/${envId}/activity?limit=${limit}`),

  // kernel（系统 Google Chrome 定位；0.8.0 起无下载/取消）
  kernelStatus: () => request('/kernel/status'),

  // extensions
  listExtensions: () => request('/extensions'),
  registerExtension: (path: string) =>
    request('/extensions', { method: 'POST', body: JSON.stringify({ path }) }),
  updateExtension: (id: string, enabled: boolean) =>
    request(`/extensions/${id}`, { method: 'PATCH', body: JSON.stringify({ enabled }) }),
  deleteExtension: (id: string) => request(`/extensions/${id}`, { method: 'DELETE' }),
  getExtensionConfig: (id: string, envId?: string) =>
    request<ExtensionConfigView>(`/extensions/${id}/config${envId ? `?environmentId=${envId}` : ''}`),
  setExtensionConfig: (id: string, config: unknown, envId?: string) =>
    request(`/extensions/${id}/config${envId ? `?environmentId=${envId}` : ''}`, {
      method: 'PUT',
      body: JSON.stringify(config),
    }),
  // 常驻诊断（M6，GUI 消费面 0.3.0 起）
  getInstanceConsole: (id: string, level?: string, limit?: number) => {
    const q = [level && `level=${level}`, limit && `limit=${limit}`].filter(Boolean).join('&');
    return request<{ instanceId?: string; entries: InstanceConsoleEntry[]; meta?: DiagnosticsMeta }>(
      `/instances/${id}/console${q ? `?${q}` : ''}`,
    );
  },
  getInstanceNetwork: (id: string, failedOnly?: boolean, limit?: number) => {
    const q = [failedOnly && 'failedOnly=true', limit && `limit=${limit}`].filter(Boolean).join('&');
    return request<{ instanceId?: string; entries: InstanceNetworkEntry[]; meta?: DiagnosticsMeta }>(
      `/instances/${id}/network${q ? `?${q}` : ''}`,
    );
  },
  getInstanceScreenshot: (id: string) =>
    request<{ instanceId: string; format: string; data: string }>(`/instances/${id}/screenshot`),
};
