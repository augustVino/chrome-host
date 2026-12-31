import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Link, useNavigate, useParams } from 'react-router-dom';
import { api, errorText, isStaleConflict, RequestError } from '../api/client';
import type {
  AppEvent,
  Environment,
  Instance,
  InstanceExtensionItem,
  InstanceExtensionsView,
  ProxyLogEntry,
  ProxySetApplied,
  ProxySetView,
  ProxyStatsView,
} from '../api/types';
import { useStore } from '../store';
import { copyText } from '../lib/clipboard';
import { confirm } from '../components/confirm';
import { EnvColorPicker } from '../components/EnvColorPicker';
import { envGradient } from '../lib/envColor';
import {
  EmptyState,
  Field,
  Modal,
  Seg,
  StatusDot,
  btnGhost,
  btnGhostSm,
  btnPrimary,
  btnQuietDanger,
  inputCls,
} from '../components/ui';
import { OverflowMenu, type OverflowMenuItem } from '../components/OverflowMenu';
import { InstanceObserver } from '../components/InstanceObserver';
import { SESSION_POLICY_LABEL, useEnvLoginState } from '../components/LoginState';
import { usePageEnter } from '../motion/hooks';
import { useInstanceActions } from '../hooks/useInstanceActions';
import { INSTANCE_ROW_LABELS, useInstanceRowActions } from '../components/InstanceRow';
import { instanceDisplayName } from '../lib/instanceName';
import { activityLabel } from '../lib/activityLabel';

const fmtDT = (ts: number | null | undefined) => (ts ? new Date(ts).toLocaleString('zh-CN') : '—');
const fmtClock = (ts: string | number | null | undefined) => {
  if (ts === null || ts === undefined || ts === '') return '—';
  const d = new Date(ts);
  return Number.isNaN(d.getTime()) ? String(ts) : d.toLocaleTimeString('zh-CN', { hour12: false });
};
const fmtFull = (ts: string | number) => {
  const d = new Date(ts);
  return Number.isNaN(d.getTime()) ? String(ts) : d.toLocaleString('zh-CN');
};

function shortId(id: string): string {
  return id.length > 14 ? `${id.slice(0, 10)}…${id.slice(-4)}` : id;
}

function truncateMiddle(s: string, max = 56): string {
  if (s.length <= max) return s;
  const head = Math.ceil((max - 1) / 2);
  const tail = Math.floor((max - 1) / 2);
  return `${s.slice(0, head)}…${s.slice(-tail)}`;
}

function stripQuery(url: string): string {
  const i = url.indexOf('?');
  return i < 0 ? url : url.slice(0, i);
}

function methodClass(method: string): string {
  const key = method.toLowerCase();
  if (['get', 'post', 'put', 'patch', 'delete'].includes(key)) return `mtag mtag-${key}`;
  return 'mtag bg-surface-inset text-ink-2';
}

const KIND_LABEL: Record<ProxyLogEntry['kind'], string> = {
  hosts: 'hosts',
  'local-map': '本地映射',
  'remote-map': '远程映射',
  error: '错误',
  direct: '直连',
  upstream: '上游',
};

const KIND_CLASS: Record<ProxyLogEntry['kind'], string> = {
  hosts: 'badge on',
  'local-map': 'rounded-full bg-mint/15 px-1.5 py-0.5 text-xs font-bold text-run-text',
  'remote-map': 'rounded-full bg-amber-fill/15 px-1.5 py-0.5 text-xs font-bold text-amber',
  error: 'badge err',
  direct: 'badge',
  upstream: 'rounded-full bg-brand/15 px-1.5 py-0.5 text-xs font-bold text-brand',
};

const TAB_OPTIONS = [
  ['observe', '观察'],
  ['config', '配置'],
] as const;
type Tab = (typeof TAB_OPTIONS)[number][0];

const KIND_OPTIONS = [
  ['interesting', '重点（不含直连）'],
  ['all', '全部'],
  ['hosts', 'hosts'],
  ['local-map', '本地映射'],
  ['remote-map', '远程映射'],
  ['upstream', '上游'],
  ['direct', '直连'],
  ['error', '错误'],
] as const;
type KindFilter = (typeof KIND_OPTIONS)[number][0];

export default function InstanceWorkbenchPage() {
  const { id = '' } = useParams();
  const envs = useStore((s) => s.envs);
  const envsLoaded = useStore((s) => s.envsLoaded);
  const instancesByEnv = useStore((s) => s.instancesByEnv);
  const env = envs.find((e) => (instancesByEnv[e.id] ?? []).some((i) => i.id === id));
  const ins = env ? (instancesByEnv[env.id] ?? []).find((i) => i.id === id) : undefined;
  const allLoaded = envsLoaded && envs.every((e) => e.id in instancesByEnv);

  if (ins && env) return <Workbench key={ins.id} ins={ins} env={env} />;
  return <WorkbenchFallback loading={!allLoaded} />;
}

function WorkbenchFallback({ loading }: { loading: boolean }) {
  const root = useRef<HTMLDivElement>(null);
  usePageEnter(root);
  return (
    <div ref={root} className="mx-auto max-w-5xl">
      <Link to="/?view=all" className="rv inline-flex items-center gap-1 text-xs font-semibold text-ink-2 transition hover:text-ink-2">
        ← 实例列表
      </Link>
      {loading ? (
        <div className="mt-6 space-y-3" aria-busy="true">
          <div className="h-8 w-52 max-w-full animate-pulse rounded-xl bg-surface-inset" />
          <p className="text-xs text-ink-2">正在读取实例信息…</p>
          <div className="gcard space-y-2 p-4">
            <div className="h-4 w-44 max-w-full animate-pulse rounded-lg bg-surface-inset" />
            <div className="h-3 w-64 max-w-full animate-pulse rounded-lg bg-surface-inset" />
            <div className="flex gap-2 pt-1">
              <div className="h-8 w-20 animate-pulse rounded-full bg-surface-inset" />
              <div className="h-8 w-24 animate-pulse rounded-full bg-surface-inset" />
            </div>
          </div>
        </div>
      ) : (
        <EmptyState title="实例不存在" desc="可能已被删除或所属环境已移除。" />
      )}
    </div>
  );
}

function InfoRow({ label, value }: { label: string; value: React.ReactNode }) {
  return (
    <div className="flex min-w-0 items-baseline gap-2">
      <span className="w-20 shrink-0 text-xs text-ink-2">{label}</span>
      <span className="min-w-0 break-all text-xs text-ink-2">{value}</span>
    </div>
  );
}

function Workbench({ ins, env }: { ins: Instance; env: Environment }) {
  const navigate = useNavigate();
  const root = useRef<HTMLDivElement>(null);
  usePageEnter(root);
  const settings = useStore((s) => s.settings);
  const fetchEnvs = useStore((s) => s.fetchEnvs);
  const fetchInstances = useStore((s) => s.fetchInstances);
  const fetchSettings = useStore((s) => s.fetchSettings);
  const showToast = useStore((s) => s.showToast);

  const { profile, refresh: refreshLogin } = useEnvLoginState(env.id);
  const envInstances = useStore((s) => s.instancesByEnv[env.id]);
  // 默认段按实例状态决定：运行中看观察证据，未运行先落在配置
  const [tab, setTab] = useState<Tab>(() => (ins.status === 'running' ? 'observe' : 'config'));
  /** 仅打开标签页弹窗自身提交中的忙碌态（实例级操作忙碌在 useInstanceActions.busy） */
  const [tabBusy, setTabBusy] = useState(false);

  useEffect(() => {
    fetchEnvs();
    fetchInstances(env.id);
    fetchSettings();
  }, [env.id, fetchEnvs, fetchInstances, fetchSettings]);

  // ── 代理归因观测：2s 轮询 + inflight guard + 数据未变保持原引用 ──
  const [proxy, setProxy] = useState<ProxyStatsView | null>(null);
  const [proxyErr, setProxyErr] = useState<string | null>(null);
  const proxyInflight = useRef(false);
  const fetchProxy = useCallback(async () => {
    if (proxyInflight.current) return;
    proxyInflight.current = true;
    try {
      const next = await api.getProxyStats(ins.id, 200);
      setProxy((prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next));
      setProxyErr(null);
    } catch (e) {
      if (!(e instanceof RequestError && e.code === 'INSTANCE_NOT_FOUND')) setProxyErr(errorText(e));
    } finally {
      proxyInflight.current = false;
    }
  }, [ins.id]);

  useEffect(() => {
    void fetchProxy();
    const t = setInterval(() => {
      if (!document.hidden) void fetchProxy();
    }, 2000);
    return () => clearInterval(t);
  }, [fetchProxy]);

  // ── 实例级扩展选择 ──
  const [extView, setExtView] = useState<InstanceExtensionsView | null>(null);
  const [extErr, setExtErr] = useState<string | null>(null);
  const [extLoading, setExtLoading] = useState(true);
  const [extDraft, setExtDraft] = useState<Set<string>>(new Set());
  const [extSaving, setExtSaving] = useState(false);

  const loadExtensions = useCallback(async () => {
    setExtLoading(true);
    try {
      const v = await api.getInstanceExtensions(ins.id);
      setExtView((prev) => (JSON.stringify(prev) === JSON.stringify(v) ? prev : v));
      setExtErr(null);
    } catch (e) {
      setExtErr(errorText(e));
    } finally {
      setExtLoading(false);
    }
  }, [ins.id]);

  useEffect(() => {
    void loadExtensions();
  }, [loadExtensions]);

  // 可勾选的扩展（系统 / 锁定项恒生效、不出现在草稿里）
  const extUserExts = useMemo(
    () => (extView?.extensions ?? []).filter((e) => e.type !== 'system' && !e.locked),
    [extView],
  );
  // 基线直接取后端给出的 selected：选择规则（已配置按列入 / 未配置按库默认 enabled / system 恒生效）
  // 只在服务层实现一次，前端复刻一份只会在规则变化时静默分叉
  const extBaseIds = useMemo(
    () => extUserExts.filter((e) => e.selected).map((e) => e.id),
    [extUserExts],
  );
  useEffect(() => {
    if (extView) setExtDraft(new Set(extBaseIds));
  }, [extView, extBaseIds]);
  const extBaseKey = useMemo(() => [...extBaseIds].sort().join(','), [extBaseIds]);
  const extDraftIds = useMemo(
    () => extUserExts.filter((e) => extDraft.has(e.id)).map((e) => e.id),
    [extUserExts, extDraft],
  );
  const extDirty = useMemo(
    () => [...extDraftIds].sort().join(',') !== extBaseKey,
    [extDraftIds, extBaseKey],
  );

  const saveExtensionIds = useCallback(
    async (ids: string[] | null, okText: string) => {
      setExtSaving(true);
      try {
        const v = await api.setInstanceExtensions(ins.id, ids);
        setExtView(v);
        setExtErr(null);
        showToast('ok', okText);
      } catch (e) {
        showToast('err', errorText(e));
      } finally {
        setExtSaving(false);
      }
    },
    [ins.id, showToast],
  );

  const toggleExtension = useCallback((ext: InstanceExtensionItem) => {
    if (ext.type === 'system' || ext.locked) return;
    setExtDraft((prev) => {
      const next = new Set(prev);
      if (next.has(ext.id)) next.delete(ext.id);
      else next.add(ext.id);
      return next;
    });
  }, []);

  // ── 该实例最近 Activity ──
  const [activity, setActivity] = useState<AppEvent[] | null>(null);
  const fetchActivity = useCallback(async () => {
    try {
      const list = await api.getActivity(env.id, 200);
      const mine = list
        .filter((e) => e.targetId === ins.id)
        .sort((a, b) => b.ts - a.ts)
        .slice(0, 20);
      setActivity((prev) => (JSON.stringify(prev) === JSON.stringify(mine) ? prev : mine));
    } catch {
      /* 环境刚被删除等场景静默 */
    }
  }, [env.id, ins.id]);

  useEffect(() => {
    void fetchActivity();
  }, [fetchActivity, ins.status, ins.startedAt, ins.stoppedAt]);

  const refreshAll = useCallback(() => {
    void refreshLogin();
    fetchEnvs();
    fetchInstances(env.id);
    void fetchActivity();
    void fetchProxy();
    void loadExtensions();
  }, [refreshLogin, fetchEnvs, fetchInstances, env.id, fetchActivity, fetchProxy, loadExtensions]);

  const { busy, run } = useInstanceActions({
    onChanged: refreshAll,
    onDeleted: () => navigate('/instances'),
  });

  const displayName = envInstances?.some((i) => i.id === ins.id)
    ? instanceDisplayName(envInstances, ins.id)
    : ins.name?.trim() || shortId(ins.id);
  const stopped = ins.status === 'stopped';

  // 实例头动作复用共享动作层（与工作台/环境详情/Popover 同源：可用态、文案、确认逻辑一致）
  const rowActions = useInstanceRowActions({
    ins,
    displayName,
    busy: busy.has(ins.id) || tabBusy,
    onRun: (i, a, o) => void run(i, a, o),
    onOpenDetail: () => {},
  });

  // Open tab 弹窗：默认起始页合法才预填，否则留空由用户输入
  const [tabDialogOpen, setTabDialogOpen] = useState(false);
  const [tabUrlInput, setTabUrlInput] = useState('');
  const [tabUrlError, setTabUrlError] = useState<string | null>(null);

  const defaultTabUrl = useMemo(() => {
    const v = settings?.defaultStartUrl?.trim() ?? '';
    return /^https?:\/\//i.test(v) ? v : '';
  }, [settings?.defaultStartUrl]);

  const openTabDialog = () => {
    setTabUrlInput(defaultTabUrl);
    setTabUrlError(null);
    setTabDialogOpen(true);
  };

  const closeTabDialog = () => {
    if (tabBusy) return;
    setTabDialogOpen(false);
    setTabUrlError(null);
  };

  const submitOpenTab = async () => {
    const url = tabUrlInput.trim();
    if (!/^https?:\/\//i.test(url)) {
      setTabUrlError('URL 必须以 http:// 或 https:// 开头');
      return;
    }
    setTabUrlError(null);
    setTabBusy(true);
    try {
      await api.openTab(ins.id, url);
      showToast('ok', '已打开标签页');
      setTabDialogOpen(false);
    } catch (e) {
      if (isStaleConflict(e)) showToast('ok', '实例状态已更新');
      else showToast('err', errorText(e));
    } finally {
      setTabBusy(false);
    }
  };

  const clearProxyLogs = async () => {
    const ok = await confirm({
      title: '清空代理日志',
      message: ['将清空该实例的内存环与落盘 JSONL 代理日志（不影响 hosts 映射与浏览器证据）。', '确定清空？'],
      confirmText: '清空',
    });
    if (!ok) return;
    try {
      await api.clearProxyLogs(ins.id);
      showToast('ok', '已清空代理日志');
      await fetchProxy();
    } catch (e) {
      showToast('err', errorText(e));
    }
  };

  const hostsCount = useMemo(() => {
    if (!ins.hostRules) return 0;
    try {
      const parsed = JSON.parse(ins.hostRules) as unknown;
      return parsed && typeof parsed === 'object' ? Object.keys(parsed).length : 0;
    } catch {
      return 0;
    }
  }, [ins.hostRules]);

  const inherited = Boolean(ins.loginProfileId);
  const snapshotV = profile?.snapshotVersion ?? 0;
  const extSelectedCount = extView ? extView.extensions.filter((e) => e.selected).length : 0;
  const running = ins.status === 'running';
  const canStart = stopped || ins.status === 'error' || ins.status === 'crashed' || ins.status === 'created';
  const devMode = Boolean(settings?.developerMode);
  const actionBusy = busy.has(ins.id) || tabBusy;
  const hostRulesText = useMemo(() => {
    if (!ins.hostRules) return '';
    try {
      return JSON.stringify(JSON.parse(ins.hostRules), null, 2);
    } catch {
      return ins.hostRules;
    }
  }, [ins.hostRules]);

  const copyId = async () => {
    try {
      await copyText(ins.id);
      showToast('ok', '已复制实例 ID');
    } catch (e) {
      showToast('err', errorText(e));
    }
  };

  // 次级操作收进 ⋯：运行中只留 CDP / 复制类；未运行复用共享动作层（删除 + 复制类）
  const menuItems: OverflowMenuItem[] = running
    ? [
        { key: 'cdp', label: INSTANCE_ROW_LABELS.cdp, disabled: actionBusy, onClick: rowActions.cdp },
        { key: 'name', label: INSTANCE_ROW_LABELS.copyName, onClick: rowActions.copyName },
        { key: 'cmd', label: INSTANCE_ROW_LABELS.copyCommand, onClick: rowActions.copyCommand },
      ]
    : rowActions.menuItems.map((it) =>
        it.key === 'delete' ? { ...it, label: '删除实例' } : it,
      );

  return (
    <div ref={root} className="mx-auto max-w-5xl">
      <nav className="rv mb-3 flex flex-wrap items-center gap-1.5 text-xs text-ink-2">
        <Link to="/?view=all" className="font-semibold transition hover:text-ink">
          ← 实例列表
        </Link>
      </nav>

      {/* 标题行：实例名 + 环境名链接 + 状态（身份信息全页只在这里出现） */}
      <header className="ph rv mb-4">
        <div className="min-w-0">
          <h1 className="title truncate" style={{ fontSize: 26 }} title={displayName}>
            {displayName}
          </h1>
          <p className="sub flex flex-wrap items-center gap-2">
            <StatusDot status={ins.status} insId={ins.id} />
            <span>
              环境{' '}
              <Link to={`/environments/${env.id}`} className="text-brand hover:underline">
                {env.name}
              </Link>
            </span>
          </p>
        </div>
      </header>

      {/* 头部卡：主操作 + ⋯；实例 ID 只出现一次（中间省略 + 复制，不折行） */}
      <div className="gcard rv mb-4 p-4">
        <div className="flex flex-wrap items-center gap-2">
          <span className="select-all whitespace-nowrap font-mono text-xs text-ink-2" title={ins.id}>
            实例 ID：{shortId(ins.id)}
          </span>
          <button
            type="button"
            className={btnGhostSm}
            aria-label="复制完整实例 ID"
            title="复制完整实例 ID"
            onClick={() => void copyId()}
          >
            复制
          </button>
          <div className="ml-auto flex flex-wrap items-center gap-1.5">
            {running ? (
              <>
                <button className={btnPrimary} disabled={actionBusy} onClick={rowActions.focus}>
                  {INSTANCE_ROW_LABELS.focus}
                </button>
                <button className={btnGhostSm} disabled={actionBusy} onClick={rowActions.stop}>
                  {INSTANCE_ROW_LABELS.stop}
                </button>
                <button className={btnGhostSm} disabled={actionBusy} onClick={rowActions.restart}>
                  {INSTANCE_ROW_LABELS.restart}
                </button>
                <button
                  className={btnGhostSm}
                  disabled={actionBusy}
                  title="在新标签页打开 URL"
                  onClick={openTabDialog}
                >
                  打开标签页
                </button>
              </>
            ) : (
              canStart && (
                <button className={btnPrimary} disabled={actionBusy} onClick={rowActions.start}>
                  {actionBusy ? '处理中…' : '启动实例'}
                </button>
              )
            )}
            <OverflowMenu ariaLabel="实例更多操作" items={menuItems} />
          </div>
        </div>

        <div className="mt-3 flex flex-wrap items-center gap-1.5">
          <span className="badge text-xs">颜色：{ins.color ? '覆盖色' : '继承环境色'}</span>
          <span className={`badge text-xs ${inherited ? 'on' : ''}`}>
            登录态：{inherited ? (snapshotV > 0 ? `已继承（v${snapshotV}）` : '已继承') : '未继承'}
          </span>
          <span className="badge text-xs">扩展：{extSelectedCount} 个</span>
          <span className={`badge text-xs ${ins.proxySetId ? 'on' : ''}`}>
            代理套组：{ins.proxySetId ? '已绑定' : '未绑定'}
          </span>
          <span className={`badge text-xs ${ins.status === 'running' ? 'on' : ''}`}>
            网络日志：{ins.status === 'running' ? '运行中' : '已停止'}
          </span>
          {devMode && <span className="badge text-xs">hosts 规则：{hostsCount} 条</span>}
        </div>
      </div>

      {/* 技术信息：统一由开发者模式控制，关闭时整块不可见 */}
      {devMode && (
        <details className="gcard rv group mb-4 p-4">
          <summary className="flex cursor-pointer select-none list-none items-center gap-2 text-sm font-medium text-ink">
            <span className="text-xs text-ink-2 transition-transform group-open:rotate-90" aria-hidden>
              ▶
            </span>
            技术信息
            <span className="text-xs font-normal text-ink-2">时间 · PID · 端口 · Profile · hosts 规则</span>
          </summary>
          <div className="mt-3 grid grid-cols-1 gap-x-6 gap-y-2 sm:grid-cols-2">
            <InfoRow label="创建时间" value={fmtDT(ins.createdAt)} />
            <InfoRow label="启动时间" value={fmtDT(ins.startedAt)} />
            <InfoRow label="停止时间" value={fmtDT(ins.stoppedAt)} />
            <InfoRow label="PID" value={<span className="font-mono">{ins.pid ?? '—'}</span>} />
            <InfoRow label="CDP 端口" value={<span className="font-mono">{ins.cdpPort ?? '—'}</span>} />
            <InfoRow label="代理端口" value={<span className="font-mono">{ins.proxyPort ?? '—'}</span>} />
            <InfoRow label="Profile 目录" value={<span className="break-all font-mono">{ins.profileDir}</span>} />
            <InfoRow label="hosts 规则" value={`${hostsCount} 条`} />
          </div>
          <div className="mt-3">
            <p className="text-xs text-ink-2">hostRules（脱敏截断展示）</p>
            <pre className="mt-1 max-h-40 overflow-auto rounded-2xl bg-surface-inset p-3 font-mono text-xs leading-5 text-ink-2">
              {hostRulesText
                ? hostRulesText.length > 2000
                  ? `${hostRulesText.slice(0, 2000)}\n…（已截断）`
                  : hostRulesText
                : '—'}
            </pre>
          </div>
        </details>
      )}

      <div className="mb-4">
        <Seg<Tab> ariaLabel="实例视图" value={tab} options={TAB_OPTIONS} onChange={setTab} />
      </div>

      <Modal open={tabDialogOpen} title="打开标签页" onClose={closeTabDialog}>
        <form
          onSubmit={(e) => {
            e.preventDefault();
            if (tabBusy) return;
            void submitOpenTab();
          }}
        >
          <Field label="URL" hint="http/https 地址（新标签页）">
            <input
              className={inputCls}
              value={tabUrlInput}
              onChange={(e) => {
                setTabUrlInput(e.target.value);
                if (tabUrlError) setTabUrlError(null);
              }}
              placeholder="https://example.com/"
              spellCheck={false}
              autoFocus
            />
          </Field>
          {tabUrlError && <p className="mb-2 text-xs text-coral">{tabUrlError}</p>}
          <div className="mf">
            <button type="button" className={btnGhost} disabled={tabBusy} onClick={closeTabDialog}>
              取消
            </button>
            <button type="submit" className={btnPrimary} disabled={tabBusy}>
              {tabBusy ? '打开中…' : '打开'}
            </button>
          </div>
        </form>
      </Modal>

      {tab === 'observe' && (
        <ObserveTab
          ins={ins}
          devMode={devMode}
          activity={activity}
          proxy={proxy}
          proxyErr={proxyErr}
          onRefreshProxy={() => void fetchProxy()}
          onClearProxy={() => void clearProxyLogs()}
        />
      )}
      {tab === 'config' && (
        <ConfigTab
          ins={ins}
          env={env}
          profile={profile}
          extView={extView}
          onProxySetSaved={async () => {
            await fetchInstances(env.id);
            fetchEnvs();
          }}
        >
          <ExtensionsTab
            ins={ins}
            view={extView}
            error={extErr}
            loading={extLoading}
            draft={extDraft}
            dirty={extDirty}
            saving={extSaving}
            onToggle={toggleExtension}
            onReload={() => void loadExtensions()}
            onSave={() => void saveExtensionIds(extDraftIds, '实例扩展选择已保存（下次启动/重启生效）')}
            onReset={() => void saveExtensionIds(null, '已恢复跟随默认启用（下次启动/重启生效）')}
            onClearUser={() => setExtDraft(new Set())}
          />
        </ConfigTab>
      )}
    </div>
  );
}

/** 绑定/解绑结果文案：按服务端披露的四态分流。运行中但未经代理的实例（启动时无 hosts 且未绑定套组，
 *  Chrome 不带 --proxy-server）推不动代理层，但 HTTPS 映射已在页面层生效——要让用户看懂「https 已生效、
 *  http 需重启」，不点名的话用户会以为已全部热更新，或反过来拿 http 页面验证后误判整套组没生效 */
function bindResultText(verb: string, applied: ProxySetApplied): string {
  switch (applied) {
    case 'applied':
      return `${verb}，运行中实例已热更新（新连接生效，在途连接不重连）`;
    case 'https-only':
      return `${verb}；该实例当前未经代理：HTTPS 映射已生效，明文 HTTP 映射与套组上游重启后生效`;
    case 'needs-restart':
      return `${verb}；该实例当前未经代理，重启后生效`;
    case 'not-running':
      return `${verb}（下次启动生效）`;
  }
}

/** 概览「绑定摘要」第三块：代理套组（下拉选 + 保存/清空；只读规则计数；规则编辑去 /proxy-sets） */
function ProxySetCard({
  ins,
  onSaved,
}: {
  ins: Instance;
  onSaved: () => Promise<void>;
}) {
  const showToast = useStore((s) => s.showToast);
  const [sets, setSets] = useState<ProxySetView[] | null>(null);
  const [draft, setDraft] = useState<string>(ins.proxySetId ?? '');
  const [busy, setBusy] = useState(false);
  const bound = (sets ?? []).find((s) => s.id === ins.proxySetId) ?? null;

  useEffect(() => {
    let alive = true;
    api
      .listProxySets()
      .then((l) => {
        if (alive) setSets(l);
      })
      .catch((e) => showToast('err', errorText(e)));
    return () => {
      alive = false;
    };
  }, [showToast]);

  // 实例绑定变化（保存/清空后 refresh）时同步草稿
  useEffect(() => {
    setDraft(ins.proxySetId ?? '');
  }, [ins.proxySetId]);

  const dirty = draft !== (ins.proxySetId ?? '');
  const save = async () => {
    setBusy(true);
    try {
      const r = await api.setInstanceProxySet(ins.id, draft || null);
      await onSaved();
      showToast('ok', draft ? bindResultText('已绑定代理套组', r.proxySetApplied) : bindResultText('已解绑代理套组', r.proxySetApplied));
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setBusy(false);
    }
  };
  const clear = async () => {
    setBusy(true);
    try {
      const r = await api.setInstanceProxySet(ins.id, null);
      await onSaved();
      showToast('ok', bindResultText('已解绑代理套组', r.proxySetApplied));
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const running = ins.status === 'running';
  return (
    <div className="rounded-2xl bg-surface-inset p-3">
      <p className="text-xs font-medium text-ink-2">代理套组</p>
      {ins.proxySetId && !sets ? (
        <p className="mt-1 text-xs text-ink-2">加载中…</p>
      ) : ins.proxySetId && sets && !bound ? (
        <p className="mt-1 text-xs text-coral">套组已删除（绑定已失效，运行中实例仍按已加载规则走，下次启动回直连）</p>
      ) : bound ? (
        <>
          <p className="mt-1 truncate text-xs text-ink-2" title={bound.name}>
            {bound.name}
            {' · '}本地 {bound.localMaps.filter((r) => r.enabled).length} · 远程 {bound.remoteMaps.filter((r) => r.enabled).length}
            {' · '}
            {bound.upstream?.enabled ? `上游 ${bound.upstream.scheme}://${bound.upstream.host}${bound.upstream.port ? `:${bound.upstream.port}` : ''}` : '上游跟随全局'}
          </p>
        </>
      ) : (
        <p className="mt-1 text-xs text-ink-2">未绑定（已绑定的 hosts 仍生效）</p>
      )}
      <div className="mt-2 flex flex-wrap items-center gap-1.5">
        <select
          className="rounded-xl bg-surface-raised px-2.5 py-1.5 text-xs outline-none ring-1 ring-hairline"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          disabled={busy || sets === null}
          aria-label="选择代理套组"
        >
          <option value="">不使用套组</option>
          {(sets ?? []).map((s) => (
            <option key={s.id} value={s.id}>
              {s.name}
            </option>
          ))}
        </select>
        <button className={btnGhostSm} disabled={busy || !dirty} onClick={() => void save()}>
          保存
        </button>
        <button className={btnGhostSm} disabled={busy || !ins.proxySetId} onClick={() => void clear()}>
          清空
        </button>
        <Link to="/proxy-sets" className={`${btnGhostSm} ml-auto`}>
          修改规则去代理套组页
        </Link>
      </div>
      <p className="mt-1.5 text-xs text-ink-2">
        {running ? '保存即热更新（新连接生效，在途连接不重连）；启动时未经代理的实例 HTTPS 映射立即生效、明文 HTTP 映射与套组上游重启后生效' : '下次启动生效'}
        {' · '}明文 HTTP 的映射在代理层完成，HTTPS 的映射在页面层完成（仅页面 / iframe 会话）
      </p>
    </div>
  );
}

function ObserveTab({
  ins,
  devMode,
  activity,
  proxy,
  proxyErr,
  onRefreshProxy,
  onClearProxy,
}: {
  ins: Instance;
  devMode: boolean;
  activity: AppEvent[] | null;
  proxy: ProxyStatsView | null;
  proxyErr: string | null;
  onRefreshProxy: () => void;
  onClearProxy: () => void;
}) {
  // 未运行时观察段只留一行提示，避免把内部证据完整性文案铺到停止态首屏
  if (ins.status !== 'running') {
    return (
      <section className="gcard p-5 text-xs text-ink-2">
        启动后可观察截图、标签页与 console / 网络证据。
      </section>
    );
  }

  return (
    <div className="space-y-4">
      <InstanceObserver ins={ins} />
      <NetworkTab
        ins={ins}
        devMode={devMode}
        proxy={proxy}
        proxyErr={proxyErr}
        onRefresh={onRefreshProxy}
        onClear={onClearProxy}
      />
      <section className="gcard p-5">
        <h2 className="text-sm font-medium text-ink">最近活动</h2>
        {activity === null ? (
          <p className="mt-2 text-xs text-ink-2">加载中…</p>
        ) : activity.length === 0 ? (
          <p className="mt-2 text-xs text-ink-2">该实例暂无事件</p>
        ) : (
          <ul className="mt-2 max-h-60 space-y-1 overflow-y-auto">
            {activity.map((e, i) => (
              <li key={`${e.ts}-${i}`} className="flex items-baseline gap-2 text-xs">
                <span className="shrink-0 font-mono text-xs text-ink-2">
                  {new Date(e.ts).toLocaleTimeString('zh-CN', { hour12: false })}
                </span>
                <span
                  className={
                    e.event.includes('error') || e.event.includes('crashed')
                      ? 'text-coral'
                      : e.event.includes('started')
                        ? 'text-run-text'
                        : 'text-ink-2'
                  }
                >
                  {activityLabel(e.event)}
                </span>
                {e.message && <span className="truncate text-ink-2">{e.message}</span>}
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}

function ConfigTab({
  ins,
  env,
  profile,
  extView,
  onProxySetSaved,
  children,
}: {
  ins: Instance;
  env: Environment;
  profile: ReturnType<typeof useEnvLoginState>['profile'];
  extView: InstanceExtensionsView | null;
  onProxySetSaved: () => Promise<void>;
  children?: React.ReactNode;
}) {
  const fetchInstances = useStore((s) => s.fetchInstances);
  const showToast = useStore((s) => s.showToast);
  const [colorBusy, setColorBusy] = useState(false);
  const envColorIndex = envGradient(env.id, env.color);
  const changeInstanceColor = async (next: string | null) => {
    setColorBusy(true);
    try {
      await api.setInstanceColor(ins.id, next);
      await fetchInstances(env.id);
      showToast(
        'ok',
        next ? '实例颜色已保存（下次启动/重启生效）' : '已恢复继承环境色（下次启动/重启生效）',
      );
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setColorBusy(false);
    }
  };

  const selectedExts = extView ? extView.extensions.filter((e) => e.selected) : [];
  const systemExts = extView ? extView.extensions.filter((e) => e.type === 'system') : [];
  const userSelected = selectedExts.filter((e) => e.type !== 'system');

  return (
    <div className="space-y-4">
      <section className="gcard p-5">
        <h2 className="text-sm font-medium text-ink">实例颜色</h2>
        <p className="mt-1 text-xs text-ink-2">
          当前：{ins.color ? '覆盖色' : '继承环境色'}
          {' · '}颜色用于 Chrome 主题色 / 头像 / 系统色标 / 页面角标
          {' · '}下次启动/重启生效
        </p>
        <div className="mt-3">
          <EnvColorPicker
            id={env.id}
            name={env.name}
            value={ins.color}
            autoLabel="继承环境色"
            autoIndex={envColorIndex}
            onChange={(color) => void changeInstanceColor(color)}
            disabled={colorBusy}
          />
        </div>
      </section>

      <section className="gcard p-5">
        <h2 className="text-sm font-medium text-ink">绑定摘要</h2>
        <div className="mt-2 grid grid-cols-1 gap-3 sm:grid-cols-2 xl:grid-cols-3">
          <div className="rounded-2xl bg-surface-inset p-3">
            <p className="text-xs font-medium text-ink-2">登录态继承</p>
            <p className={`mt-1 text-xs ${ins.loginProfileId ? 'text-run-text' : 'text-ink-2'}`}>
              {ins.loginProfileId ? '创建时继承环境登录态' : '未继承（创建时无可用快照或策略）'}
            </p>
            <p className="mt-1 text-xs text-ink-2">
              {profile ? `快照：v${profile.snapshotVersion}` : '快照：读取中'}
              {' · '}回写策略：{SESSION_POLICY_LABEL[env.sessionCapture]}
            </p>
            <Link to={`/environments/${env.id}`} className={`${btnGhostSm} mt-2`}>
              查看登录态
            </Link>
          </div>
          <div className="rounded-2xl bg-surface-inset p-3">
            <p className="text-xs font-medium text-ink-2">实例扩展绑定</p>
            {extView ? (
              <>
                <p className="mt-1 text-xs text-ink-2">
                  {extView.configured ? '已按实例配置' : '未按实例配置（跟随默认启用）'}
                  {' · '}已选 {selectedExts.length} 个（用户 {userSelected.length} · 系统 {systemExts.length}）
                </p>
                <p className="mt-1 truncate text-xs text-ink-2" title={selectedExts.map((e) => e.name).join('、')}>
                  系统扩展：{systemExts.length > 0 ? systemExts.map((e) => e.name).join('、') : '无'}
                </p>
                <button
                  className={`${btnGhostSm} mt-2`}
                  onClick={() =>
                    document
                      .getElementById('instance-extensions-section')
                      ?.scrollIntoView({ block: 'start' })
                  }
                >
                  查看扩展
                </button>
              </>
            ) : (
              <p className="mt-1 text-xs text-ink-2">加载中…</p>
            )}
          </div>
          <ProxySetCard ins={ins} onSaved={onProxySetSaved} />
        </div>
      </section>

      {children && <div id="instance-extensions-section">{children}</div>}
    </div>
  );
}

interface LogAgg {
  key: string;
  method: string;
  path: string;
  count: number;
  entries: ProxyLogEntry[];
  kinds: Set<string>;
  statuses: Set<string>;
  upstreams: Set<string>;
  latestTs: number;
}

interface HostGroup {
  host: string;
  entries: ProxyLogEntry[];
  aggs: LogAgg[];
  latestTs: number;
}

function NetworkTab({
  ins,
  devMode,
  proxy,
  proxyErr,
  onRefresh,
  onClear,
}: {
  ins: Instance;
  devMode: boolean;
  proxy: ProxyStatsView | null;
  proxyErr: string | null;
  onRefresh: () => void;
  onClear: () => void;
}) {
  const [kindFilter, setKindFilter] = useState<KindFilter>('interesting');
  const [harBusy, setHarBusy] = useState(false);
  const showToast = useStore((s) => s.showToast);
  const [keyword, setKeyword] = useState('');
  const [order, setOrder] = useState<'desc' | 'asc'>('desc');
  const [collapsedHosts, setCollapsedHosts] = useState<Set<string>>(new Set());
  const [expandedAggs, setExpandedAggs] = useState<Set<string>>(new Set());

  const filtered = useMemo(() => {
    const src = proxy?.logs ?? [];
    const kw = keyword.trim().toLowerCase();
    const out = src.filter((e) => {
      if (kindFilter === 'interesting') {
        if (e.kind === 'direct') return false;
      } else if (kindFilter !== 'all' && e.kind !== kindFilter) {
        return false;
      }
      if (!kw) return true;
      return [e.host, e.url, e.upstream, e.method].some((v) => (v ?? '').toLowerCase().includes(kw));
    });
    return out.sort((a, b) => {
      const cmp = a.ts.localeCompare(b.ts);
      return order === 'desc' ? -cmp : cmp;
    });
  }, [proxy?.logs, kindFilter, keyword, order]);

  const groups = useMemo<HostGroup[]>(() => {
    const byHost = new Map<string, HostGroup & { aggMap: Map<string, LogAgg> }>();
    for (const e of filtered) {
      let g = byHost.get(e.host);
      if (!g) {
        g = { host: e.host, entries: [], aggs: [], latestTs: 0, aggMap: new Map() };
        byHost.set(e.host, g);
      }
      g.entries.push(e);
      const ts = Date.parse(e.ts) || 0;
      if (ts > g.latestTs) g.latestTs = ts;
      const path = stripQuery(e.url);
      const key = `${e.method} ${path}`;
      let agg = g.aggMap.get(key);
      if (!agg) {
        agg = {
          key,
          method: e.method,
          path,
          count: 0,
          entries: [],
          kinds: new Set(),
          statuses: new Set(),
          upstreams: new Set(),
          latestTs: 0,
        };
        g.aggMap.set(key, agg);
      }
      agg.count += 1;
      agg.entries.push(e);
      if (ts > agg.latestTs) agg.latestTs = ts;
      agg.kinds.add(e.kind);
      agg.statuses.add(e.status === null ? '-' : String(e.status));
      agg.upstreams.add(e.upstream || '-');
    }
    return [...byHost.values()].map(({ aggMap, ...g }) => ({ ...g, aggs: [...aggMap.values()] }));
  }, [filtered]);

  const directCount = useMemo(
    () => (proxy?.logs ?? []).filter((e) => e.kind === 'direct').length,
    [proxy?.logs],
  );

  const copyHar = async () => {
    if (harBusy) return;
    setHarBusy(true);
    try {
      const har = await api.getInstanceHar(ins.id);
      const entries = Array.isArray(har?.log?.entries) ? har.log.entries : [];
      const text = JSON.stringify(har, null, 2);
      const sizeMb = new Blob([text]).size / 1024 / 1024;
      // 无剪贴板环境（headless / 权限被拒）copyText 三层降级后抛错：给出可走的替代路径而不是裸错误
      try {
        await copyText(text);
      } catch (e) {
        showToast('err', `HAR 已生成（${entries.length} 条请求）但复制失败：${errorText(e)}；请经 Agent API GET /instances/${ins.id}/har 获取`);
        return;
      }
      showToast(
        'ok',
        `已复制 HAR（${entries.length} 条请求，约 ${sizeMb < 0.1 ? `${Math.max(1, Math.round(sizeMb * 1024))} KB` : `${sizeMb.toFixed(1)} MB`}${
          sizeMb > 4 ? '；体积较大，剪贴板可能截断，建议经 Agent API 获取' : ''
        }）`,
      );
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setHarBusy(false);
    }
  };

  const toggleHost = (host: string) => {
    setCollapsedHosts((prev) => {
      const next = new Set(prev);
      if (next.has(host)) next.delete(host);
      else next.add(host);
      return next;
    });
  };
  const toggleAgg = (key: string) => {
    setExpandedAggs((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const statusText = (agg: LogAgg) =>
    agg.statuses.size === 1
      ? [...agg.statuses][0]
      : [...agg.statuses].sort().join('/');
  const upstreamText = (agg: LogAgg) =>
    agg.upstreams.size === 1 ? [...agg.upstreams][0] : [...agg.upstreams].join(' / ');

  return (
    <div className="space-y-4">
      <section className="gcard p-5">
        <div className="flex flex-wrap items-center gap-2">
          <h2 className="text-sm font-medium text-ink">链路归因</h2>
          {proxy && (
            <span className={`badge ${proxy.running ? 'on' : ''}`}>
              {proxy.running ? '运行中（写内存 + 落盘）' : '已停止（从落盘回读）'}
            </span>
          )}
          {devMode && proxy && proxy.proxyPort != null && (
            <span className="font-mono text-xs text-ink-2">代理端口 {proxy.proxyPort}</span>
          )}
          <div className="ml-auto flex gap-1.5">
            <button className={btnGhostSm} onClick={onRefresh}>
              刷新
            </button>
            <button className={btnQuietDanger} onClick={onClear}>
              清空日志
            </button>
          </div>
        </div>

        {proxyErr && <p className="mt-2 text-xs text-coral">{proxyErr}</p>}
        {!proxy && !proxyErr && <p className="mt-2 text-xs text-ink-2">加载中…</p>}

        {proxy && (
          <>
            {/* 证据边界属于排障细节：默认折叠，摘要行只在确实有缺口时提示 */}
            <details className="group mt-2">
              <summary className="flex cursor-pointer select-none list-none items-center gap-1.5 text-xs text-ink-2">
                <span className="text-xs transition-transform group-open:rotate-90" aria-hidden>
                  ▶
                </span>
                诊断详情
                {(proxy.meta.dropped > 0 ||
                  proxy.meta.truncatedLines > 0 ||
                  (proxy.meta.persistedFailedLines ?? 0) > 0) && (
                  <span className="text-amber">证据不完整</span>
                )}
              </summary>
              <div className="mt-1.5 space-y-1 text-xs leading-5 text-ink-2">
                {proxy.meta.dropped > 0 ||
                proxy.meta.truncatedLines > 0 ||
                (proxy.meta.persistedFailedLines ?? 0) > 0 ? (
                  <p className="text-amber">
                    证据不完整：
                    {[
                      proxy.meta.dropped > 0 ? `内存环溢出丢弃 ${proxy.meta.dropped} 条` : '',
                      proxy.meta.truncatedLines > 0 ? `落盘文件裁剪 ${proxy.meta.truncatedLines} 条` : '',
                      (proxy.meta.persistedFailedLines ?? 0) > 0
                        ? `落盘失败 ${proxy.meta.persistedFailedLines} 行（磁盘满 / 权限变更，文件里缺这些行且无标记）`
                        : '',
                    ]
                      .filter(Boolean)
                      .join('；')}
                    （环形容量 {proxy.meta.capacity}）。仅展示已保留的尾部证据。
                  </p>
                ) : (
                  <p>证据完整：无内存溢出丢弃、无落盘裁剪、无落盘失败（环形容量 {proxy.meta.capacity}）。</p>
                )}
                {!proxy.running && (
                  <p>
                    已从落盘回读尾部 {proxy.meta.persistedLines} 行（当前展示 {proxy.logs.length} 条
                    {proxy.meta.persisted ? '' : ' · 落盘未启用'}）。
                  </p>
                )}
              </div>
            </details>

            <h3 className="mt-4 text-xs font-medium text-ink-2">hosts 命中</h3>
            {proxy.hostsHits.length === 0 ? (
              <p className="mt-1.5 text-xs text-ink-2">暂无 hosts 命中</p>
            ) : (
              <div className="mt-1.5 overflow-x-auto rounded-2xl bg-surface-inset">
                <table className="w-full min-w-[560px] text-left text-xs">
                  <thead className="text-ink-2">
                    <tr>
                      <th className="px-3 py-2 font-medium">主机</th>
                      <th className="px-3 py-2 font-medium">配置 IP</th>
                      <th className="px-3 py-2 font-medium">对端地址</th>
                      <th className="px-3 py-2 font-medium">命中数</th>
                      <th className="px-3 py-2 font-medium">最近命中</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-hairline-soft font-mono text-ink-2">
                    {proxy.hostsHits.map((h) => (
                      <tr key={h.host}>
                        <td className="px-3 py-2">{h.host}</td>
                        <td className="px-3 py-2">{h.configuredIp}</td>
                        <td className="px-3 py-2">{h.lastPeerAddr}</td>
                        <td className="px-3 py-2">{h.hits}</td>
                        <td className="px-3 py-2" title={fmtFull(h.lastHitAt)}>
                          {fmtClock(h.lastHitAt)}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}

            <div className="mt-4 flex flex-wrap items-center gap-2">
              <h3 className="text-xs font-medium text-ink-2">请求日志</h3>
              <Seg<KindFilter> ariaLabel="请求日志筛选" value={kindFilter} options={KIND_OPTIONS} onChange={setKindFilter} />
              <div className="w-48">
                <input
                  className={inputCls}
                  value={keyword}
                  onChange={(e) => setKeyword(e.target.value)}
                  placeholder="搜索主机 / URL / 上游 / 方法"
                  spellCheck={false}
                />
              </div>
              <button className={btnGhostSm} onClick={() => setOrder((o) => (o === 'desc' ? 'asc' : 'desc'))}>
                时间：{order === 'desc' ? '最新在前' : '最早在前'}
              </button>
              <span className="ml-auto text-xs text-ink-2">
                匹配 {filtered.length} / {proxy.logs.length} 条
              </span>
            </div>
            {kindFilter === 'interesting' && directCount > 0 && (
              <p className="mt-1.5 text-xs text-ink-2">
                已隐藏 {directCount} 条直连（浏览器后台）请求，切换「全部」查看
              </p>
            )}

            {filtered.length === 0 ? (
              <p className="mt-2 text-xs text-ink-2">暂无请求日志</p>
            ) : (
              <div className="mt-2 space-y-2">
                {groups.map((g) => {
                  const collapsed = collapsedHosts.has(g.host);
                  return (
                    <div key={g.host} className="rounded-2xl bg-surface-inset">
                      <button
                        type="button"
                        className="flex w-full items-center gap-2 px-3 py-2 text-left"
                        onClick={() => toggleHost(g.host)}
                      >
                        <span className={`text-xs text-ink-2 transition ${collapsed ? '' : 'rotate-90'}`}>▶</span>
                        <span className="truncate font-mono text-xs text-ink">{g.host}</span>
                        <span className="text-xs text-ink-2">{g.entries.length} 条</span>
                        <span className="ml-auto font-mono text-xs text-ink-2" title={fmtFull(g.latestTs)}>
                          {fmtClock(g.latestTs)}
                        </span>
                      </button>
                      {!collapsed && (
                        <ul className="border-t border-hairline-soft">
                          {g.aggs.map((agg) => {
                            const aggKey = `${g.host}\0${agg.key}`;
                            const open = expandedAggs.has(aggKey);
                            const diff =
                              agg.kinds.size > 1 || agg.statuses.size > 1 || agg.upstreams.size > 1;
                            const errSummary = agg.entries.find((e) => e.error)?.error ?? null;
                            return (
                              <li key={agg.key} className="border-b border-hairline-soft last:border-0">
                                <button
                                  type="button"
                                  className="flex w-full flex-wrap items-center gap-2 px-3 py-1.5 text-left hover:bg-ink/5"
                                  onClick={() => agg.count > 1 && toggleAgg(aggKey)}
                                >
                                  <span className={methodClass(agg.method)}>{agg.method}</span>
                                  <span
                                    className="min-w-0 flex-1 truncate font-mono text-xs text-ink-2"
                                    title={agg.entries[0] ? stripQuery(agg.entries[0].url) : undefined}
                                  >
                                    {truncateMiddle(agg.path, 64)}
                                  </span>
                                  {agg.count > 1 && (
                                    <span className="shrink-0 text-xs font-bold text-ink-2">×{agg.count}</span>
                                  )}
                                  <span className="shrink-0 font-mono text-xs text-ink-2">{statusText(agg)}</span>
                                  <span className="flex shrink-0 flex-wrap gap-1">
                                    {[...agg.kinds].map((k) => (
                                      <span key={k} className={KIND_CLASS[k as ProxyLogEntry['kind']]}>
                                        {KIND_LABEL[k as ProxyLogEntry['kind']]}
                                      </span>
                                    ))}
                                  </span>
                                  <span
                                    className="max-w-[160px] shrink-0 truncate font-mono text-xs text-ink-2"
                                    title={upstreamText(agg)}
                                  >
                                    {upstreamText(agg)}
                                  </span>
                                  {errSummary && (
                                    <span
                                      className="max-w-[160px] shrink-0 truncate text-xs text-coral"
                                      title={errSummary}
                                    >
                                      {errSummary}
                                    </span>
                                  )}
                                  {diff && (
                                    <span className="shrink-0 rounded-full bg-amber-fill/15 px-1.5 py-0.5 text-xs font-bold text-amber">
                                      有差异
                                    </span>
                                  )}
                                  <span
                                    className="shrink-0 font-mono text-xs text-ink-2"
                                    title={fmtFull(agg.latestTs)}
                                  >
                                    {fmtClock(agg.latestTs)}
                                  </span>
                                </button>
                                {agg.count > 1 && open && (
                                  <ul className="bg-surface-card px-3 pb-2 font-mono text-xs text-ink-2">
                                    {agg.entries.map((e, i) => (
                                      <li
                                        key={`${e.ts}-${i}`}
                                        className="flex flex-wrap items-baseline gap-2 border-t border-hairline-soft py-1"
                                      >
                                        <span title={fmtFull(e.ts)}>{fmtClock(e.ts)}</span>
                                        <span className={KIND_CLASS[e.kind]}>{KIND_LABEL[e.kind]}</span>
                                        <span>{e.status ?? '-'}</span>
                                        <span>{e.durationMs != null ? `${e.durationMs} 毫秒` : '-'}</span>
                                        <span className="min-w-0 flex-1 break-all" title={stripQuery(e.url)}>
                                          {stripQuery(e.url)}
                                        </span>
                                        <span>{e.upstream || '-'}</span>
                                        {e.error && (
                                          <span className="w-full break-all text-coral" title={e.error}>
                                            {e.error}
                                          </span>
                                        )}
                                      </li>
                                    ))}
                                  </ul>
                                )}
                              </li>
                            );
                          })}
                        </ul>
                      )}
                    </div>
                  );
                })}
              </div>
            )}

            <p className="mt-3 text-xs leading-4 text-ink-2">
              运行中写内存 + 落盘 <code className="font-mono">&lt;数据目录&gt;/logs/proxy/{ins.id}.jsonl</code>
              ；已停止 / 重启后从落盘回读尾部。URL 已由后端脱敏（敏感 query 值为 [redacted]）。
            </p>
          </>
        )}
      </section>

      <section className="gcard p-5">
        <h2 className="text-sm font-medium text-ink">HAR 导出</h2>
        <div className="mt-2 flex flex-wrap items-center gap-1.5">
          <button className={btnGhostSm} disabled={harBusy} onClick={() => void copyHar()}>
            {harBusy ? '读取中…' : '复制 HAR'}
          </button>
          <p className="text-xs text-ink-2">
            复制走系统剪贴板（无剪贴板的环境会提示改走 API）；需要落成 .har 文件或 HAR 很大时经{' '}
            <Link to="/access" className="text-brand hover:underline">
              Agent API
            </Link>{' '}
            获取：<code className="font-mono">GET /instances/{ins.id}/har</code>
          </p>
        </div>
      </section>
    </div>
  );
}

function ExtensionsTab({
  ins,
  view,
  error,
  loading,
  draft,
  dirty,
  saving,
  onToggle,
  onReload,
  onSave,
  onReset,
  onClearUser,
}: {
  ins: Instance;
  view: InstanceExtensionsView | null;
  error: string | null;
  loading: boolean;
  draft: Set<string>;
  dirty: boolean;
  saving: boolean;
  onToggle: (ext: InstanceExtensionItem) => void;
  onReload: () => void;
  onSave: () => void;
  onReset: () => void;
  onClearUser: () => void;
}) {
  return (
    <section className="gcard space-y-3 p-5">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-sm font-medium text-ink">实例级扩展</h2>
        {view && <span className="badge">{view.configured ? '已按实例配置' : '跟随默认启用（默认）'}</span>}
        {ins.status === 'running' && <span className="badge warn">运行中实例：需重启后生效</span>}
        <div className="ml-auto flex gap-1.5">
          <button className={btnGhostSm} disabled={loading} onClick={onReload}>
            {loading ? '读取中…' : '刷新'}
          </button>
          <button className={btnGhostSm} disabled={saving || !view?.configured} onClick={onReset}>
            恢复跟随默认启用
          </button>
        </div>
      </div>

      <p className="text-xs leading-4 text-ink-2">
        当前配置仅在下次启动 / 重启实例后生效；系统扩展始终加载，不可取消勾选；用户扩展以本页选择为准（列入即生效，不受库默认启用影响）。
      </p>

      {error && <p className="text-xs text-coral">{error}</p>}

      {!view ? (
        loading ? (
          <p className="text-xs text-ink-2">加载中…</p>
        ) : null
      ) : view.extensions.length === 0 ? (
        <p className="text-xs text-ink-2">暂无已注册扩展</p>
      ) : (
        <>
          <ul className="divide-y divide-hairline-soft rounded-2xl bg-surface-inset">
            {view.extensions.map((ext) => {
              const system = ext.type === 'system' || ext.locked;
              const checked = system ? true : ext.type === 'user' && draft.has(ext.id);
              return (
                <li key={ext.id} className="flex items-center gap-2.5 px-3 py-2">
                  <input
                    type="checkbox"
                    className="size-4 shrink-0 accent-brand"
                    checked={checked}
                    disabled={system || ext.type !== 'user' || saving}
                    onChange={() => onToggle(ext)}
                    aria-label={`选择扩展 ${ext.name}`}
                  />
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="truncate text-xs font-medium text-ink">{ext.name}</span>
                      {ext.version && <span className="font-mono text-xs text-ink-2">版本 {ext.version}</span>}
                      <span className="badge">{system ? '系统' : ext.type === 'user' ? '用户' : '未知'}</span>
                      <span className={`badge ${ext.enabled ? 'on' : ''}`}>{ext.enabled ? '已启用' : '已禁用'}</span>
                      {ext.status !== 'ready' && <span className="badge err">{ext.status === 'missing' ? '缺失' : ext.status === 'invalid' ? '无效' : '异常'}</span>}
                    </div>
                    {system && <p className="mt-0.5 text-xs text-ink-2">系统扩展始终加载</p>}
                    {!system && !ext.enabled && (
                      <p className="mt-0.5 text-xs text-ink-2">库默认禁用（实例显式选择仍生效）</p>
                    )}
                  </div>
                </li>
              );
            })}
          </ul>

          <div className="flex flex-wrap items-center gap-2">
            <button
              className={btnGhostSm}
              disabled={saving || !view.extensions.some((e) => e.type === 'user')}
              onClick={onClearUser}
            >
              全不选用户扩展
            </button>
            <button className={btnGhostSm} disabled={!dirty || saving} onClick={onSave}>
              {saving ? '保存中…' : '保存'}
            </button>
            {dirty && <span className="text-xs text-amber">有未保存的改动</span>}
            {view.configured && view.extensionIds && (
              <span className="ml-auto text-xs text-ink-2">
                已选用户扩展 {view.extensionIds.length} 个
              </span>
            )}
          </div>
        </>
      )}
    </section>
  );
}
