import { useCallback, useEffect, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { invoke } from '@tauri-apps/api/core';
import { api, errorText } from '../api/client';
import type { RemoteAccessStatus } from '../api/types';
import { copyText } from '../lib/clipboard';
import { useStore } from '../store';
import { PageHeader, Seg, Switch, btnGhost, btnPrimary, inputCls } from '../components/ui';
import { usePageEnter } from '../motion/hooks';
import { useQuality, type QualityPref } from '../motion/quality';
import { confirm } from '../components/confirm';
import { CliInstallCard } from '../components/CliInstall';
import { disable as autostartDisable, enable as autostartEnable, isEnabled as autostartIsEnabled } from '@tauri-apps/plugin-autostart';
import {
  checkExplicitly,
  downloadAndInstall,
  relaunchApp,
  type UpdateState,
} from '../lib/updater';

/** 后端 remote_cli_* 命令返回值（camelCase 序列化；src-tauri application/remote_cli.rs） */
type RemoteCliStatus = {
  os: string;
  arch: string;
  /** 有 Release 产物的目标三元组；null = 该平台无 CLI 产物 */
  targetTriple: string | null;
  installedPath: string | null;
  version: string | null;
  appVersion: string;
  upToDate: boolean;
  /** 远端 `chrome-host status` 退出码：0 正常 / 8 隧道不可达 / 10 令牌缺失或失效；未安装为 null */
  apiExit: number | null;
};

type RemoteCliBusy = 'probe' | 'install' | 'token';

/** 云桌面 CLI 状态行：版本判断优先于令牌（版本不一致时点「更新」即顺带同步令牌） */
function RemoteCliIndicator({
  s,
  busy,
  error,
}: {
  s: RemoteCliStatus | null;
  busy: RemoteCliBusy | null;
  error: string | null;
}) {
  if (error) {
    return (
      <span className="truncate text-status-error" title={error}>
        {error}
      </span>
    );
  }
  if (!s) return <span className="text-ink-2">{busy ? '处理中…' : '尚未检测'}</span>;
  const dot = (cls: string) => <span className={`size-2 shrink-0 rounded-full ${cls}`} />;
  const platform = `${s.os}-${s.arch}`;
  if (!s.targetTriple) {
    return (
      <>
        {dot('bg-status-stopped')}
        <span className="text-ink-2">该平台（{platform}）暂无 CLI 产物，请手动安装</span>
      </>
    );
  }
  if (!s.installedPath) {
    return (
      <>
        {dot('bg-status-stopped')}
        <span className="text-ink-2">未安装（{platform}）</span>
      </>
    );
  }
  const path = (
    <span className="truncate font-mono text-ink-2" title={s.installedPath}>
      {s.installedPath}
    </span>
  );
  if (!s.upToDate) {
    return (
      <>
        {dot('bg-amber-fill')}
        {/* 警示只落在短标签上，正文用 ink-2：整段深棕在长句上观感重 */}
        <span className="text-ink-2">
          <span className="text-amber">版本不一致</span>：已安装 v{s.version}，应用 v{s.appVersion}
        </span>
        {path}
      </>
    );
  }
  // 退出码契约（crates/cli exit.rs）：0 正常 / 8 隧道不可达 / 10 令牌缺失或失效；其余码不是令牌问题，
  // 「同步令牌」解决不了，给排查指引而不是误导性的按钮
  const [dotCls, textCls, text] =
    s.apiExit === 0
      ? ['bg-status-running', 'text-run-text', '隧道与令牌正常']
      : s.apiExit === 10
        ? ['bg-amber-fill', 'text-amber', '令牌未同步或已失效']
        : s.apiExit === 8
          ? ['bg-status-stopped', 'text-ink-2', '隧道未就绪，暂无法校验令牌']
          : s.apiExit === null
            ? ['bg-status-stopped', 'text-ink-2', '远端校验结果未知']
            : [
                'bg-status-stopped',
                'text-ink-2',
                `远端校验异常（exit ${s.apiExit}，非令牌问题），请在云桌面执行 chrome-host status 排查`,
              ];
  return (
    <>
      {dot(dotCls)}
      <span className={textCls}>v{s.version}</span>
      <span className="text-ink-2">· {text}</span>
      {path}
    </>
  );
}

/** 隧道 lastError 是后端透传的 SSH stderr 原文，直接铺在界面上既难懂又会撑破行宽；
 *  展示层收敛为中文摘要，原文只出现在 title 与「详情」里（后端契约不变）。 */
function sshErrorSummary(raw: string): string {
  // 后端在非 unix 主机上把 lastError 直接设成中文原因，中文即人话，原样返回才不会丢掉真实原因
  if (/[\u4e00-\u9fff]/.test(raw)) return raw;
  const s = raw.toLowerCase();
  if (/connection closed|closed by remote host|broken pipe|unknown port/.test(s)) return 'SSH 连接被远端关闭';
  if (/timed out/.test(s)) return 'SSH 连接超时';
  if (/permission denied|publickey|host key verification failed/.test(s)) return 'SSH 认证失败（请检查密钥或目标）';
  if (/could not resolve hostname|name or service not known|nodename nor servname/.test(s))
    return '无法解析 SSH 目标主机名';
  if (/connection refused/.test(s)) return '目标主机拒绝连接';
  if (/no route to host|network is unreachable/.test(s)) return '网络不可达';
  return '隧道连接中断';
}

/** 隧道错误行：中文摘要 + 可展开原文（等宽小字 break-all，长英文不撑破布局） */
function TunnelError({ raw }: { raw: string }) {
  const summary = sshErrorSummary(raw);
  // 原文就是中文原因（摘要与原文等价）时不展开原文，避免「详情」重复同一句话
  if (summary === raw) {
    return (
      <span className="min-w-0 truncate text-status-error" title={raw}>
        {summary}
      </span>
    );
  }
  return (
    <details className="min-w-0 flex-1">
      <summary className="flex cursor-pointer select-none list-none items-center gap-1.5" title={raw}>
        <span className="min-w-0 truncate text-status-error">{summary}</span>
        <span className="shrink-0 text-ink-3">详情</span>
      </summary>
      <p className="mt-1 break-all font-mono text-xs leading-4 text-ink-2">{raw}</p>
    </details>
  );
}

const GROUP_TABS = [
  ['preferences', '偏好'],
  ['kernel', '浏览器内核'],
  ['network', '网络'],
  ['system', '系统集成'],
  ['advanced', '高级'],
] as const;
type GroupKey = (typeof GROUP_TABS)[number][0];

export default function SettingsPage() {
  const { kernel, fetchKernel, showToast, settings, fetchSettings, updateSettings } = useStore();
  const root = useRef<HTMLDivElement>(null);
  usePageEnter(root);
  const { pref: motionPref, mode: motionMode, setPref: setMotionPref } = useQuality();
  /** 当前设置分组：单组可见（tab 切换），sticky 导航始终高亮当前组 */
  const [group, setGroup] = useState<GroupKey>('preferences');
  const tabRefs = useRef<Partial<Record<GroupKey, HTMLButtonElement | null>>>({});
  const onTabKeyDown = useCallback(
    (e: React.KeyboardEvent<HTMLDivElement>) => {
      const idx = GROUP_TABS.findIndex(([k]) => k === group);
      let next = idx;
      if (e.key === 'ArrowRight') next = (idx + 1) % GROUP_TABS.length;
      else if (e.key === 'ArrowLeft') next = (idx - 1 + GROUP_TABS.length) % GROUP_TABS.length;
      else if (e.key === 'Home') next = 0;
      else if (e.key === 'End') next = GROUP_TABS.length - 1;
      else return;
      e.preventDefault();
      const key = GROUP_TABS[next][0];
      setGroup(key);
      tabRefs.current[key]?.focus();
    },
    [group],
  );
  /** 开机自启：null=读取中，true/false=OS LoginItem 实际状态 */
  const [autoStart, setAutoStart] = useState<boolean | null>(null);
  /** 应用更新状态机：dev 模式下检查会静默失败，不影响其余功能 */
  const [updateState, setUpdateState] = useState<UpdateState>({ phase: 'idle' });
  /** Agent API 真实健康态：null=检测中，true=可达，false=不可达（不做静态渲染） */
  const [apiUp, setApiUp] = useState<boolean | null>(null);
  /** 默认起始页本地草稿：加载后从 settings 同步；空串合法（= about:blank） */
  const [startUrl, setStartUrl] = useState<string | null>(null);
  const [savingStartUrl, setSavingStartUrl] = useState(false);
  /** chromePath 本地草稿：加载后从 settings 同步；空串合法（= 自动探测） */
  const [chromePath, setChromePath] = useState<string | null>(null);
  const [savingChromePath, setSavingChromePath] = useState(false);
  /** 上游代理本地草稿：空串合法（= 未命中 hosts 直连） */
  const [upstreamProxy, setUpstreamProxy] = useState<string | null>(null);
  const [savingUpstream, setSavingUpstream] = useState(false);
  /** 远程接入：SSH 目标本地草稿（加载后从 settings 同步，点保存才 PUT） */
  const [remoteTarget, setRemoteTarget] = useState<string | null>(null);
  const [savingRemote, setSavingRemote] = useState(false);
  /** 隧道实时状态：页面挂载期间 5s 轮询；null = 未加载 */
  const [remoteStatus, setRemoteStatus] = useState<RemoteAccessStatus | null>(null);
  /** 云桌面 CLI 状态：null = 尚未检测成功（失败原因单独存 remoteCliError） */
  const [remoteCli, setRemoteCli] = useState<RemoteCliStatus | null>(null);
  const [remoteCliBusy, setRemoteCliBusy] = useState<RemoteCliBusy | null>(null);
  const [remoteCliError, setRemoteCliError] = useState<string | null>(null);
  /** 已自动探测过的远程接入配置（开关|SSH 目标）：同一配置只自动探测一次，配置变化后允许再探 */
  const probedRef = useRef<string | null>(null);

  useEffect(() => {
    if (settings && startUrl === null) setStartUrl(settings.defaultStartUrl);
  }, [settings, startUrl]);

  useEffect(() => {
    if (settings && chromePath === null) setChromePath(settings.chromePath ?? '');
  }, [settings, chromePath]);

  useEffect(() => {
    if (settings && upstreamProxy === null) setUpstreamProxy(settings.upstreamProxy ?? '');
  }, [settings, upstreamProxy]);

  useEffect(() => {
    if (settings && remoteTarget === null) setRemoteTarget(settings.remoteAccessSshTarget);
  }, [settings, remoteTarget]);

  // 隧道状态轮询：挂载期间每 5s（cleanup 清 interval）；失败静默保持上次值
  useEffect(() => {
    let alive = true;
    const poll = () =>
      api
        .getRemoteStatus()
        .then((s) => {
          if (alive) setRemoteStatus(s as RemoteAccessStatus);
        })
        .catch(() => {});
    poll();
    const timer = setInterval(poll, 5000);
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, []);

  const saveStartUrl = useCallback(async () => {
    if (startUrl === null) return;
    setSavingStartUrl(true);
    // 错误由 store.updateSettings 统一 Toast；成功才正向反馈
    if (await updateSettings({ defaultStartUrl: startUrl.trim() })) {
      showToast('ok', '默认起始页已保存');
    }
    setSavingStartUrl(false);
  }, [startUrl, updateSettings, showToast]);

  const saveChromePath = useCallback(async () => {
    if (chromePath === null) return;
    setSavingChromePath(true);
    // 错误（如路径不存在 400 CHROME_PATH_INVALID）由 store.updateSettings 统一 Toast；成功才正向提示
    if (await updateSettings({ chromePath: chromePath.trim() })) {
      showToast('ok', chromePath.trim() ? 'Chrome 路径已保存，重启应用后生效' : '已恢复自动探测，重启应用后生效');
    }
    setSavingChromePath(false);
  }, [chromePath, updateSettings, showToast]);

  const saveUpstreamProxy = useCallback(async () => {
    if (upstreamProxy === null) return;
    setSavingUpstream(true);
    // 错误（非法 scheme / 带认证 / 指向实例代理端口 400 UPSTREAM_PROXY_INVALID）由 store 统一 Toast
    if (await updateSettings({ upstreamProxy: upstreamProxy.trim() })) {
      showToast('ok', upstreamProxy.trim() ? '上游代理已生效（运行中实例无需重启）' : '已改为直连（运行中实例无需重启）');
    }
    setSavingUpstream(false);
  }, [upstreamProxy, updateSettings, showToast]);

  const changeHostsStartupPolicy = useCallback(
    async (policy: 'strict' | 'fallback-cache') => {
      // 错误由 store.updateSettings 统一 Toast；成功才正向反馈
      if (await updateSettings({ hostsStartupPolicy: policy })) {
        showToast(
          'ok',
          policy === 'fallback-cache'
            ? '远程 hosts 启动策略已设为「降级：使用规则快照」'
            : '远程 hosts 启动策略已设为「严格：拉取失败就不启动」',
        );
      }
    },
    [updateSettings, showToast],
  );

  const toggleAutoStart = useCallback(async () => {
    const next = !(autoStart ?? false);
    try {
      // 先调 OS 再更新状态：失败时不撒谎；OS LoginItem 是唯一真相源，不入 app_settings
      if (next) {
        await autostartEnable();
      } else {
        await autostartDisable();
      }
      setAutoStart(next);
    } catch (e) {
      showToast('err', `开机自启设置失败：${String(e)}`);
    }
  }, [autoStart, showToast]);

  const saveRemoteTarget = useCallback(async () => {
    if (remoteTarget === null) return;
    setSavingRemote(true);
    // 错误（如目标为空 400）由 store.updateSettings 统一 Toast；按钮仅在值变化时可点，成功即反馈
    if (await updateSettings({ remoteAccessSshTarget: remoteTarget.trim() })) {
      showToast('ok', 'SSH 目标已保存');
    }
    setSavingRemote(false);
  }, [remoteTarget, updateSettings, showToast]);

  const toggleRemote = useCallback(() => {
    // 错误（如目标为空 400）由 store.updateSettings 统一 Toast
    updateSettings({ remoteAccessEnabled: !settings?.remoteAccessEnabled });
  }, [settings, updateSettings]);

  // 令牌是 17891 全路由 Bearer 凭证：默认脱敏，只在显式「显示」后短暂明文（截屏 / 共享屏幕 /
  // 翻译插件都能读到明文），复制走剪贴板不经过展示层；轮换 / 关闭开关后立即回到脱敏
  const [tokenRevealed, setTokenRevealed] = useState(false);
  const remoteOn = settings?.remoteAccessEnabled ?? false;
  useEffect(() => {
    if (!tokenRevealed) return;
    const t = setTimeout(() => setTokenRevealed(false), 30_000);
    return () => clearTimeout(t);
  }, [tokenRevealed]);
  useEffect(() => {
    if (!remoteOn) setTokenRevealed(false);
  }, [remoteOn]);

  const rotateToken = useCallback(async () => {
    const ok = await confirm({
      title: '轮换访问令牌',
      message: [
        '现有令牌立即失效，使用旧令牌的远程客户端将全部掉线，需更新配置后重连。',
        '云桌面上的 CLI 令牌同样失效，轮换后请在下方「云桌面 CLI」重新同步。',
      ],
      confirmText: '轮换',
    });
    if (!ok) return;
    try {
      await api.rotateRemoteToken();
      await fetchSettings();
      setTokenRevealed(false);
      showToast('ok', '访问令牌已轮换');
    } catch (e) {
      showToast('err', errorText(e));
    }
  }, [fetchSettings, showToast]);

  const copyToken = useCallback(async () => {
    const token = settings?.remoteAccessToken;
    if (!token) return;
    try {
      await copyText(token);
      showToast('ok', '令牌已复制');
    } catch (e) {
      showToast('err', `令牌复制失败：${errorText(e)}`);
    }
  }, [settings, showToast]);

  const runRemoteCli = useCallback(
    async (kind: RemoteCliBusy) => {
      setRemoteCliBusy(kind);
      setRemoteCliError(null);
      try {
        const cmd =
          kind === 'probe' ? 'remote_cli_probe' : kind === 'install' ? 'remote_cli_install' : 'remote_cli_sync_token';
        const s = await invoke<RemoteCliStatus>(cmd);
        setRemoteCli(s);
        if (kind === 'install') showToast('ok', `云桌面 CLI 已安装 v${s.appVersion}，访问令牌已同步`);
        if (kind === 'token') showToast('ok', '访问令牌已同步到云桌面');
      } catch (e) {
        setRemoteCliError(String(e));
      } finally {
        setRemoteCliBusy(null);
      }
    },
    [showToast],
  );

  /** 当前远程接入配置键：开关或 SSH 目标任一变化即视为新配置（保存后才变，输入框草稿不算） */
  const remoteKey = settings
    ? `${settings.remoteAccessEnabled ? 1 : 0}|${settings.remoteAccessSshTarget}`
    : null;

  // 配置变化 → 清掉旧目标的探测结果（否则状态行会显示上一台机器的 CLI / 令牌状态）。
  // 必须声明在自动探测 effect 之前：初次加载时先清空再探测，不会被后声明的 effect 重置 ref
  useEffect(() => {
    setRemoteCli(null);
    setRemoteCliError(null);
  }, [remoteKey]);

  // 隧道 connected 后自动探测一次：探测只需 SSH 可达，但隧道没起来时装好了也用不了，不必提前打扰。
  // 切换目标时状态行可能尚未刷新（≤5s 轮询窗口，仍是旧进程的 connected），会立即对新目标探测——无误，
  // 探测走独立 ssh 会话、按 settings 里的当前目标执行
  useEffect(() => {
    if (
      remoteStatus?.state === 'connected' &&
      settings?.remoteAccessEnabled &&
      remoteKey &&
      probedRef.current !== remoteKey
    ) {
      probedRef.current = remoteKey;
      void runRemoteCli('probe');
    }
  }, [remoteStatus?.state, settings?.remoteAccessEnabled, remoteKey, runRemoteCli]);

  const checkApi = useCallback(async () => {
    try {
      const ctl = new AbortController();
      const timer = setTimeout(() => ctl.abort(), 2500);
      await fetch('http://127.0.0.1:17890/api/v1/kernel/status', { signal: ctl.signal });
      clearTimeout(timer);
      setApiUp(true);
    } catch {
      setApiUp(false);
    }
  }, []);

  useEffect(() => {
    fetchKernel();
    fetchSettings();
    void checkApi();
    autostartIsEnabled()
      .then(setAutoStart)
      .catch(() => setAutoStart(false));
    const t = setInterval(checkApi, 3000);
    return () => clearInterval(t);
  }, [fetchKernel, fetchSettings, checkApi]);

  /** 手动检查更新 → 有新版则保持 available 态等待用户确认安装 */
  const checkUpdate = useCallback(async () => {
    setUpdateState({ phase: 'checking' });
    try {
      const update = await checkExplicitly();
      setUpdateState(update ? { phase: 'available', update } : { phase: 'up-to-date' });
    } catch (e) {
      // 透传真实错误：常见为网络不可达 github.com（内网/无代理环境），需可诊断
      setUpdateState({ phase: 'failed', message: String(e).slice(0, 200) });
    }
  }, []);

  const installUpdate = useCallback(async () => {
    if (updateState.phase !== 'available') return;
    setUpdateState({ phase: 'downloading', received: 0, total: null });
    try {
      await downloadAndInstall(updateState.update, (received, total) =>
        setUpdateState({ phase: 'downloading', received, total }),
      );
      setUpdateState({ phase: 'ready' });
    } catch (e) {
      setUpdateState({ phase: 'failed', message: String(e) });
    }
  }, [updateState]);

  return (
    <div ref={root} className="mx-auto max-w-3xl">
      <PageHeader title="设置" sub="偏好、内核、网络、系统集成与高级选项" />

      {/* sticky 分组 Tab：滚动时始终可见，当前分组高亮；左右方向键可切换 */}
      <div
        role="tablist"
        aria-label="设置分组"
        className="gcard rv sticky top-2 z-20 mb-4 flex flex-wrap items-center gap-1 p-1.5"
        style={{ backdropFilter: 'blur(14px)', WebkitBackdropFilter: 'blur(14px)' }}
        onKeyDown={onTabKeyDown}
      >
        {GROUP_TABS.map(([key, label]) => {
          const on = group === key;
          return (
            <button
              key={key}
              ref={(el) => {
                tabRefs.current[key] = el;
              }}
              id={`settings-tab-${key}`}
              type="button"
              role="tab"
              aria-selected={on}
              aria-controls={`settings-panel-${key}`}
              tabIndex={on ? 0 : -1}
              className={`rounded-full px-3 py-1.5 text-xs font-semibold transition ${
                on
                  ? 'bg-gradient-to-br from-brand to-brand-2 text-white shadow-[0_8px_18px_-6px_rgb(var(--brand)/0.42)]'
                  : 'text-ink-2 hover:bg-ink/5 hover:text-ink'
              }`}
              onClick={() => setGroup(key)}
            >
              {label}
            </button>
          );
        })}
      </div>

      <div
        id="settings-panel-preferences"
        role="tabpanel"
        aria-labelledby="settings-tab-preferences"
        hidden={group !== 'preferences'}
        className="space-y-3"
      >
        <section className="gcard row-in p-5">
                <h2 className="text-sm font-medium text-ink">默认起始页</h2>
                <p className="mt-0.5 text-xs text-ink-2">
                  实例与登录浏览器打开时使用此地址；留空则打开 about:blank。环境配置了专属 Host URL 时优先用环境配置，修改对之后的启动生效。
                </p>
                <div className="mt-3 flex gap-2">
                  <input
                    className={`${inputCls} flex-1`}
                    value={startUrl ?? ''}
                    onChange={(e) => setStartUrl(e.target.value)}
                    placeholder="https://home.example.com（留空 = about:blank）"
                    disabled={startUrl === null}
                  />
                  <button
                    className={btnPrimary}
                    disabled={startUrl === null || savingStartUrl || startUrl.trim() === (settings?.defaultStartUrl ?? '')}
                    onClick={saveStartUrl}
                  >
                    {savingStartUrl ? '保存中…' : '保存'}
                  </button>
                </div>
                {startUrl === null && (
                  <p className="mt-2 text-xs text-status-error">设置未加载（Agent 接口未连接）</p>
                )}
              </section>
        <section className="gcard row-in p-5">
                <div className="flex items-center justify-between gap-4">
                  <div>
                    <h2 className="text-sm font-medium text-ink">动效档位</h2>
                    <p className="mt-0.5 text-xs text-ink-2">
                      自动按帧率降级；轻量关闭视差 / 倾斜 / 粒子；静态无环境动画与模糊。系统开启「减少动态效果」时强制静态。当前生效：
                      {motionMode === 'full' ? '完整' : motionMode === 'lite' ? '轻量' : '静态'}
                    </p>
                  </div>
                  <Seg<QualityPref>
                    ariaLabel="动效档位"
                    value={motionPref}
                    onChange={setMotionPref}
                    options={[
                      ['auto', '自动'],
                      ['full', '完整'],
                      ['lite', '轻量'],
                      ['static', '静态'],
                    ]}
                  />
                </div>
              </section>
        <section className="gcard row-in p-5">
                <h2 className="text-sm font-medium text-ink">环境标识</h2>
                <p className="mt-0.5 text-xs text-ink-2">
                  实例页面角落显示环境标识（Environment Label），便于区分多实例；颜色跟随环境 / 实例身份色。修改后对新启动的实例生效。
                </p>
                <div className="mt-3 space-y-3 text-xs">
                  <div>
                    <p className="mb-1.5 text-ink-2">位置</p>
                    <div className="flex gap-1.5">
                      {([
                        ['top-left', '左上'],
                        ['top-right', '右上'],
                        ['bottom-left', '左下'],
                        ['bottom-right', '右下'],
                      ] as const).map(([value, label]) => (
                        <button
                          key={value}
                          type="button"
                          aria-pressed={settings?.envLabelPosition === value}
                          className={`rounded-full px-3.5 py-1.5 font-semibold transition ${
                            settings?.envLabelPosition === value
                              ? 'bg-gradient-to-br from-brand to-brand-2 text-white shadow-[0_8px_18px_-6px_rgb(var(--brand)/0.42)]'
                              : 'bg-surface-inset text-ink-2 hover:text-ink'
                          }`}
                          onClick={() => updateSettings({ envLabelPosition: value })}
                        >
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
                  <div>
                    <p className="mb-1.5 text-ink-2">实例主题色（Chrome 窗口按环境色着色）</p>
                    <div className="flex gap-1.5">
                      {([
                        ['on', '开启'],
                        ['off', '关闭'],
                      ] as const).map(([value, label]) => (
                        <button
                          key={value}
                          type="button"
                          aria-pressed={(settings?.instanceThemeColor ?? 'on') === value}
                          className={`rounded-full px-3.5 py-1.5 font-semibold transition ${
                            (settings?.instanceThemeColor ?? 'on') === value
                              ? 'bg-gradient-to-br from-brand to-brand-2 text-white shadow-[0_8px_18px_-6px_rgb(var(--brand)/0.42)]'
                              : 'bg-surface-inset text-ink-2 hover:text-ink'
                          }`}
                          onClick={() => updateSettings({ instanceThemeColor: value })}
                        >
                          {label}
                        </button>
                      ))}
                    </div>
                    <p className="mt-1 text-ink-2">修改后对新启动的实例生效；关闭仍保留 Profile 名/头像与系统色标。</p>
                  </div>
                </div>
              </section>
      </div>

      <div
        id="settings-panel-kernel"
        role="tabpanel"
        aria-labelledby="settings-tab-kernel"
        hidden={group !== 'kernel'}
        className="space-y-3"
      >
        <section className="gcard row-in p-5">
                <h2 className="text-sm font-medium text-ink">浏览器内核（Google Chrome）</h2>
                <p className="mt-0.5 text-xs text-ink-2">
                  使用本机已安装的 Google Chrome；自动探测默认安装路径，未命中时可在下方指定可执行文件（chromePath）。
                </p>
                {!kernel ? (
                  <p className="mt-2 text-xs text-ink-2">Agent 接口未连接，无法读取内核状态。</p>
                ) : kernel.found ? (
                  <>
                    <p className="mt-2 text-run-text">✓ Chrome {kernel.version ?? '(版本未知)'} 已就绪</p>
                    <div className="mt-1 flex flex-wrap gap-x-8 gap-y-1 text-xs text-ink-2">
                      <span>
                        来源：<span className="font-mono text-ink">{kernel.source === 'settings' ? 'chromePath 指定' : '自动探测'}</span>
                      </span>
                      <span className="min-w-0 break-all">
                        路径：<span className="font-mono text-ink">{kernel.path}</span>
                      </span>
                    </div>
                  </>
                ) : (
                  <p className="mt-2 text-coral">未找到 Google Chrome，请安装或在下方指定 chromePath。</p>
                )}
                <div className="mt-3 flex gap-2">
                  <input
                    className={`${inputCls} flex-1`}
                    value={chromePath ?? ''}
                    onChange={(e) => setChromePath(e.target.value)}
                    placeholder="/usr/bin/google-chrome（留空 = 自动探测）"
                    disabled={chromePath === null}
                    spellCheck={false}
                  />
                  <button
                    className={btnPrimary}
                    disabled={
                      chromePath === null ||
                      savingChromePath ||
                      chromePath.trim() === (settings?.chromePath ?? '')
                    }
                    onClick={saveChromePath}
                  >
                    {savingChromePath ? '保存中…' : '保存'}
                  </button>
                </div>
                <p className="mt-1.5 text-xs text-ink-2">须为已存在的可执行文件；修改后重启应用生效。</p>
                {chromePath === null && (
                  <p className="mt-2 text-xs text-status-error">设置未加载（Agent 接口未连接）</p>
                )}
              </section>
      </div>

      <div
        id="settings-panel-network"
        role="tabpanel"
        aria-labelledby="settings-tab-network"
        hidden={group !== 'network'}
        className="space-y-3"
      >
        <section className="gcard row-in p-5">
                <h2 className="text-sm font-medium text-ink">上游代理</h2>
                <p className="mt-0.5 text-xs text-ink-2">
                  未命中 hosts 的流量与 hosts 源拉取经这台代理（命中 hosts 的流量直连映射 IP）；留空 = 直连，保存即生效，运行中实例无需重启。本机用 Whistle / Clash 或 VPN 分域 DNS 导致内网域名解析失败时配置。
                </p>
                <div className="mt-3 flex gap-2">
                  <input
                    className={`${inputCls} flex-1`}
                    value={upstreamProxy ?? ''}
                    onChange={(e) => setUpstreamProxy(e.target.value)}
                    placeholder="http://127.0.0.1:8899（留空 = 直连；支持 http:// 与 socks5://）"
                    disabled={upstreamProxy === null}
                    spellCheck={false}
                  />
                  <button
                    className={btnPrimary}
                    disabled={
                      upstreamProxy === null ||
                      savingUpstream ||
                      upstreamProxy.trim() === (settings?.upstreamProxy ?? '')
                    }
                    onClick={saveUpstreamProxy}
                  >
                    {savingUpstream ? '保存中…' : '保存'}
                  </button>
                </div>
                {upstreamProxy === null && (
                  <p className="mt-2 text-xs text-status-error">设置未加载（Agent 接口未连接）</p>
                )}
              </section>
        <section className="gcard row-in p-5">
                <h2 className="text-sm font-medium text-ink">远程 hosts 启动策略</h2>
                <p className="mt-0.5 text-xs text-ink-2">
                  远程 hosts 拉取或解析失败时：<b>严格</b>（默认）不启动；<b>降级</b>用该实例上次成功的规则快照启动（规则可能不是最新）。修改对之后的启动生效。
                </p>
                <div className="mt-3">
                  <Seg<'strict' | 'fallback-cache'>
                    ariaLabel="远程 hosts 启动策略"
                    value={settings?.hostsStartupPolicy ?? 'strict'}
                    onChange={(v) => void changeHostsStartupPolicy(v)}
                    options={[
                      ['strict', '严格（默认）'],
                      ['fallback-cache', '降级用快照'],
                    ]}
                  />
                </div>
                <details className="mt-2 group">
                  <summary className="flex cursor-pointer select-none list-none items-center gap-1.5 text-xs text-ink-2">
                    <span className="text-xs transition-transform group-open:rotate-90" aria-hidden>
                      ▶
                    </span>
                    帮助：策略说明
                  </summary>
                  <p className="mt-1.5 text-xs leading-5 text-ink-2">
                    严格（strict）：拉取失败就不启动，避免用过期规则开浏览器。降级（fallback-cache）：使用上次成功的规则快照启动；无快照或快照为空时仍会启动失败，活动记录中会标记「hosts 拉取失败，已用快照降级启动」。
                  </p>
                </details>
                {settings === null && (
                  <p className="mt-2 text-xs text-status-error">设置未加载（Agent 接口未连接）</p>
                )}
              </section>
      </div>

      <div
        id="settings-panel-system"
        role="tabpanel"
        aria-labelledby="settings-tab-system"
        hidden={group !== 'system'}
        className="space-y-3"
      >
        <section className="gcard row-in p-5">
                <div className="flex items-center justify-between">
                  <div>
                    <h2 className="text-sm font-medium text-ink">远程接入（云桌面 / CI）</h2>
                    <p className="mt-0.5 text-xs text-ink-2">
                      把 Agent 接口端口经 SSH 隧道转发到目标机器（应用自动守护）；远程访问需持访问令牌，实例 CDP 由会话代理提供，不开放额外端口。
                    </p>
                  </div>
                  <Switch
                    checked={settings?.remoteAccessEnabled ?? false}
                    onClick={toggleRemote}
                    disabled={settings === null}
                    label="远程接入"
                  />
                </div>
                <div className="mt-3 flex gap-2">
                  <input
                    className={`${inputCls} flex-1`}
                    value={remoteTarget ?? ''}
                    onChange={(e) => setRemoteTarget(e.target.value)}
                    placeholder="user@host 或 ~/.ssh/config 别名"
                    disabled={remoteTarget === null}
                  />
                  <button
                    className={btnPrimary}
                    disabled={
                      remoteTarget === null ||
                      savingRemote ||
                      remoteTarget.trim() === (settings?.remoteAccessSshTarget ?? '')
                    }
                    onClick={saveRemoteTarget}
                  >
                    {savingRemote ? '保存中…' : '保存'}
                  </button>
                </div>
                {settings && settings.remoteAccessEnabled && settings.remoteAccessToken && (
                  <div className="mt-3 flex items-center gap-2 text-xs">
                    <span className="shrink-0 text-ink-2">访问令牌：</span>
                    <span className="truncate font-mono text-ink" aria-label={tokenRevealed ? '访问令牌（明文显示中）' : '访问令牌（已脱敏）'}>
                      {tokenRevealed ? settings.remoteAccessToken : '••••••••'}
                    </span>
                    <button className={`${btnGhost} shrink-0`} onClick={copyToken}>
                      复制
                    </button>
                    <button className={`${btnGhost} shrink-0`} onClick={() => setTokenRevealed((v) => !v)} aria-pressed={tokenRevealed}>
                      {tokenRevealed ? '隐藏' : '显示'}
                    </button>
                    <button className={`${btnGhost} shrink-0`} onClick={rotateToken}>
                      轮换
                    </button>
                  </div>
                )}
                {remoteStatus && (
                  <div className="mt-3 flex items-center gap-2 text-xs">
                    {!remoteStatus.enabled ? (
                      <>
                        <span className="size-2 shrink-0 rounded-full bg-status-stopped" />
                        <span className="text-ink-2">未启用</span>
                      </>
                    ) : remoteStatus.state === 'unsupported' ? (
                      // 非 unix 主机：后端不 spawn 不重试，红点 + 原因（不再落入「重连中」分支）
                      <>
                        <span className="size-2 shrink-0 rounded-full bg-coral-fill" />
                        {remoteStatus.lastError ? (
                          <TunnelError raw={remoteStatus.lastError} />
                        ) : (
                          <span className="truncate text-status-error">当前平台不支持远程接入隧道</span>
                        )}
                      </>
                    ) : remoteStatus.state === 'connected' ? (
                      // connected 但本机落地监听器未就绪（17891 被占/尚未启动）：远端流量到不了本应用，黄点提示
                      remoteStatus.landingReady === false ? (
                        <>
                          <span className="size-2 shrink-0 rounded-full bg-amber-fill" />
                          <span className="text-ink-2">已连接 {remoteStatus.target}，但本机落地监听器未就绪</span>
                        </>
                      ) : (
                        <>
                          <span className="size-2 shrink-0 rounded-full bg-status-running" />
                          <span className="text-run-text">已连接 {remoteStatus.target}</span>
                        </>
                      )
                    ) : (
                      <>
                        <span className="size-2 shrink-0 animate-pulse rounded-full bg-amber-fill" />
                        <span className="shrink-0 text-ink-2">
                          {remoteStatus.state === 'connecting'
                            ? '连接中…'
                            : `重连中（第 ${remoteStatus.restarts} 次）`}
                        </span>
                        {remoteStatus.state === 'reconnecting' && remoteStatus.lastError && (
                          <TunnelError raw={remoteStatus.lastError} />
                        )}
                      </>
                    )}
                  </div>
                )}
                {/* 云桌面 CLI：探测 / 安装更新 / 令牌同步（后端 remote_cli_*；仅远程接入开启时显示） */}
                {settings?.remoteAccessEnabled && (
                  <div className="mt-3 space-y-1.5 text-xs">
                    <div className="flex items-center gap-2">
                      <span className="shrink-0 text-ink-2">云桌面 CLI：</span>
                      <RemoteCliIndicator s={remoteCli} busy={remoteCliBusy} error={remoteCliError} />
                      <button
                        className={`${btnGhost} shrink-0`}
                        disabled={remoteCliBusy !== null}
                        onClick={() => void runRemoteCli('probe')}
                      >
                        {remoteCliBusy === 'probe' ? '检测中…' : '检测'}
                      </button>
                      {remoteCli?.targetTriple && (!remoteCli.installedPath || !remoteCli.upToDate) && (
                        <button
                          className={`${btnPrimary} shrink-0`}
                          disabled={remoteCliBusy !== null}
                          onClick={() => void runRemoteCli('install')}
                        >
                          {remoteCliBusy === 'install'
                            ? '安装中…'
                            : remoteCli.installedPath
                              ? `更新至 v${remoteCli.appVersion}`
                              : `安装 v${remoteCli.appVersion}`}
                        </button>
                      )}
                      {/* 同步令牌只对 exit 10（令牌问题）与 null（结果未知，尝试无害）开放；其余退出码同步解决不了 */}
                      {remoteCli?.targetTriple &&
                        remoteCli.upToDate &&
                        (remoteCli.apiExit === 10 || remoteCli.apiExit === null) && (
                        <button
                          className={`${btnPrimary} shrink-0`}
                          disabled={remoteCliBusy !== null}
                          onClick={() => void runRemoteCli('token')}
                        >
                          {remoteCliBusy === 'token' ? '同步中…' : '同步令牌'}
                        </button>
                      )}
                    </div>
                    <p className="text-xs text-ink-2">
                      安装会把与本应用同版本的 CLI 推送到云桌面并写入访问令牌，云桌面终端可直接使用 chrome-host；仅 MCP / curl 直调需要上方的令牌文本。
                    </p>
                  </div>
                )}
              </section>
        <section className="gcard row-in p-5">
                <div className="flex items-center justify-between">
                  <div>
                    <h2 className="text-sm font-medium text-ink">应用更新</h2>
                    <p className="mt-0.5 text-xs text-ink-2">
                      {updateState.phase === 'ready'
                        ? '新版本已安装，重启应用后生效'
                        : updateState.phase === 'downloading'
                          ? `下载中 ${updateState.total ? `${Math.round((updateState.received / updateState.total) * 100)}%` : `${(updateState.received / 1024 / 1024).toFixed(1)} MB`}`
                          : updateState.phase === 'available'
                            ? `发现新版本 v${updateState.update.version}，可下载安装`
                            : updateState.phase === 'up-to-date'
                              ? '当前已是最新版本'
                              : updateState.phase === 'failed'
                                ? `检查失败：${updateState.message}`
                                : '应用启动时每 6 小时自动检查一次'}
                    </p>
                  </div>
                  {updateState.phase === 'available' ? (
                    <button className={btnPrimary} onClick={installUpdate}>
                      下载并安装
                    </button>
                  ) : updateState.phase === 'ready' ? (
                    <button className={btnPrimary} onClick={() => void relaunchApp()}>
                      重启应用
                    </button>
                  ) : (
                    <button className={btnGhost} disabled={updateState.phase === 'checking' || updateState.phase === 'downloading'} onClick={checkUpdate}>
                      {updateState.phase === 'checking' ? '检查中…' : '检查更新'}
                    </button>
                  )}
                </div>
                {updateState.phase === 'downloading' && updateState.total !== null && (
                  <div className="mt-2 h-1.5 overflow-hidden rounded-full bg-surface-inset">
                    <div
                      className="h-full rounded-full bg-accent transition-all"
                      style={{ width: `${Math.round((updateState.received / updateState.total) * 100)}%` }}
                    />
                  </div>
                )}
              </section>
        <section className="gcard row-in p-5">
                <div className="flex items-center justify-between">
                  <div>
                    <h2 className="text-sm font-medium text-ink">开机自启</h2>
                    <p className="mt-0.5 text-xs text-ink-2">
                      登录系统后自动启动 Chrome Host：主窗口隐藏，仅托盘常驻
                    </p>
                  </div>
                  <Switch
                    checked={autoStart === true}
                    onClick={toggleAutoStart}
                    disabled={autoStart === null}
                    label="开机自启"
                  />
                </div>
              </section>
        <CliInstallCard />
      </div>

      <div
        id="settings-panel-advanced"
        role="tabpanel"
        aria-labelledby="settings-tab-advanced"
        hidden={group !== 'advanced'}
        className="space-y-3"
      >
        <section className="gcard row-in p-5">
                <div className="flex items-center justify-between">
                  <div>
                    <h2 className="text-sm font-medium text-ink">开发者模式</h2>
                    <p className="mt-0.5 text-xs text-ink-2">
                      显示 PID / CDP 端口 / Profile 目录等技术信息
                    </p>
                  </div>
                  <Switch
                    checked={settings?.developerMode ?? false}
                    disabled={settings === null}
                    label="开发者模式"
                    onClick={() => updateSettings({ developerMode: !settings?.developerMode })}
                  />
                </div>
              </section>
        <section className="gcard row-in p-5">
                <div className="flex items-center justify-between gap-3">
                  <h2 className="text-sm font-medium text-ink">Agent 接口</h2>
                  <Link to="/access" className={btnPrimary}>打开接入向导 →</Link>
                </div>
                <div className="mt-3 space-y-1.5 text-xs text-ink-2">
                  <p className="flex items-center gap-2">
                    <span
                      className={`size-2 rounded-full ${
                        apiUp === false ? 'bg-coral-fill' : apiUp === null ? 'bg-status-stopped' : 'bg-status-running'
                      }`}
                    />
                    {apiUp === false ? (
                      <span className="text-status-error">未连接（应用内 API 未启动或端口被占用）</span>
                    ) : (
                      <>
                        {apiUp === null ? '检测中 · ' : '运行中 · '}
                        <span className="font-mono">http://127.0.0.1:17890</span>
                      </>
                    )}
                    <button
                      className={btnGhost}
                      onClick={async () => {
                        await copyText('http://127.0.0.1:17890');
                        showToast('ok', 'API 地址已复制');
                      }}
                    >
                      复制
                    </button>
                  </p>
                  {apiUp === false && (
                    <p className="text-xs text-status-error">
                      请完全退出应用后重新启动；若仍失败，检查 17890 端口是否被其他程序占用。
                    </p>
                  )}
                  <p className="text-xs text-ink-2">仅绑定本机回环地址；Agent 通过 REST 管环境与实例，经 CDP 直连浏览器。</p>
                </div>
              </section>
      </div>
    </div>
  );
}
