import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Link, useNavigate, useParams } from 'react-router-dom';
import { api, errorText, RequestError } from '../api/client';
import { copyText } from '../lib/clipboard';
import { confirmDeleteEnv, deleteEnv } from '../lib/deleteEnv';
import type { AppEvent, Environment, Instance } from '../api/types';
import { useStore } from '../store';
import { EmptyState, StatusDot, btnGhostSm, btnPrimary, btnQuietDanger, inputCls } from '../components/ui';
import { InstanceEvidence } from '../components/InstanceEvidence';
import {
  LoginResetButton,
  LoginStateSummary,
  SessionPolicyControl,
  SessionRestoreControl,
  loginProfileStatus,
  useEnvLoginState,
} from '../components/LoginState';
import { envGradient, envInitial } from '../lib/envColor';
import { EnvColorPicker } from '../components/EnvColorPicker';
import { Flip, useGSAP } from '../motion/gsap';
import { qMode } from '../motion/quality';
import { usePageEnter } from '../motion/hooks';
import { markLaunch, peekPendingFlip } from '../motion/launch';

/** 状态已变的冲突（Chrome 已退出/实例已不在）不是用户错误：静默刷新而非报错 */
function isStaleConflict(e: unknown): boolean {
  return (
    e instanceof RequestError &&
    ['INSTANCE_NOT_RUNNING', 'INSTANCE_ALREADY_RUNNING', 'PROFILE_IN_USE'].includes(e.code)
  );
}

/** 实例显示名：环境内创建顺序序号（列表已按 created_at ASC 返回） */
function displayName(list: Instance[], id: string): string {
  const idx = list.findIndex((i) => i.id === id);
  return `Chrome #${idx + 1}`;
}

/** Hosts Mapping 卡片（按源类型分流）：
 *  - local：文本可编辑 + 保存 → PATCH（服务端对终值解析校验，全无效 → HOSTS_EMPTY）；
 *  - remote：URL 只读 + 「刷新 hosts」→ POST hosts/refresh，toast 显示热更新实例数；
 *  - 无源：提示。 */
function HostsMappingCard({ env, hostsCount, onSaved }: { env: Environment; hostsCount: number | null; onSaved: () => void }) {
  const { showToast } = useStore();
  const [text, setText] = useState(env.hostsLocalText ?? '');
  const [saving, setSaving] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  /** 上次与服务端对齐的基线：dirty 判定基于它而非 env.hostsLocalText（否则外部改动会被误判为本地脏数据） */
  const lastSynced = useRef(env.hostsLocalText ?? '');
  const dirty = text !== lastSynced.current;
  // 外部入口（CLI / Agent API）改了 hosts：用户未编辑（text 仍是上次基线）时跟随服务端；正在编辑则不覆盖
  useEffect(() => {
    const server = env.hostsLocalText ?? '';
    if (server !== lastSynced.current && text === lastSynced.current) {
      lastSynced.current = server;
      setText(server);
    }
  }, [env.hostsLocalText, text]);

  const save = async () => {
    setSaving(true);
    try {
      await api.updateEnvironment(env.id, { hostsLocalText: text || null });
      // 基线推进到已保存值：否则轮询回写新值后 text !== 旧基线，保存按钮永久可点
      lastSynced.current = text;
      showToast('ok', 'hosts 文本已保存');
      onSaved();
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setSaving(false);
    }
  };

  const refresh = async () => {
    setRefreshing(true);
    try {
      const r = await api.refreshHosts(env.id);
      // 被跳过的实例（启动时无 hosts）必须让用户看见：否则会误以为全部实例都已吃到新规则
      const skipped = r.skippedInstances?.length ?? 0;
      showToast(
        'ok',
        `已刷新 ${r.rules} 条映射，热更新 ${r.updatedInstances.length} 个实例` +
          (skipped > 0 ? `，${skipped} 个实例启动时无 hosts 需重启` : ''),
      );
      onSaved();
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setRefreshing(false);
    }
  };

  return (
    <div className="gcard rv p-5">
      <h2 className="text-sm font-medium text-ink">Hosts Mapping</h2>
      {env.hostsSourceType === 'local' ? (
        <div className="mt-1.5 space-y-1.5">
          <p className="text-xs text-ink-2">
            {hostsCount !== null ? (
              <>
                已映射 <span className="font-medium text-ink">{hostsCount}</span> 个域名 · 来源 <b>本地文本</b>
              </>
            ) : (
              '尚未有运行实例固化映射 · 来源 本地文本'
            )}
          </p>
          <textarea
            className={`${inputCls} h-32 resize-y font-mono text-xs`}
            value={text}
            onChange={(e) => setText(e.target.value)}
            placeholder={'192.0.2.1  api.example.com\n192.0.2.2  web.example.com'}
            spellCheck={false}
          />
          <div className="flex items-center gap-1.5">
            <button className={btnGhostSm} disabled={!dirty || saving} onClick={save}>
              {saving ? '保存中…' : '保存'}
            </button>
            <p className="text-[11px] text-ink-3">实例启动时与系统 hosts 合并注入；保存后热更新运行中实例</p>
          </div>
        </div>
      ) : env.hostsSourceType === 'remote' && env.hostsSourceUrl ? (
        <div className="mt-1.5 space-y-1 text-xs text-ink-2">
          <p>
            {hostsCount !== null ? (
              <>
                已映射 <span className="font-medium text-ink">{hostsCount}</span> 个域名
              </>
            ) : (
              '尚未有运行实例固化映射'
            )}
            {' · 来源 '}
            <span className="font-mono text-[11px]">{env.hostsSourceUrl}</span>
          </p>
          <div className="flex items-center gap-1.5">
            <button className={btnGhostSm} disabled={refreshing} onClick={refresh}>
              {refreshing ? '刷新中…' : '刷新 hosts'}
            </button>
            <p className="text-[11px] text-ink-3">实例启动时现拉最新配置，经实例本地代理注入，不改系统 hosts</p>
          </div>
        </div>
      ) : (
        <p className="mt-1.5 text-xs text-ink-3">未配置 hosts 源（实例使用系统 DNS）</p>
      )}
    </div>
  );
}

export default function EnvironmentDetailPage() {
  const { id = '' } = useParams();
  const navigate = useNavigate();
  const { envs, instancesByEnv, fetchEnvs, fetchInstances, showToast, settings, fetchSettings } = useStore();
  const env = envs.find((e) => e.id === id);
  const instances = instancesByEnv[id] ?? [];
  const [busyId, setBusyId] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [diagId, setDiagId] = useState<string | null>(null);
  const { profile, session, refresh: refreshProfile } = useEnvLoginState(id);
  const [captureIns, setCaptureIns] = useState('');
  const [captureBusy, setCaptureBusy] = useState(false);
  const [colorBusy, setColorBusy] = useState(false);
  const [activity, setActivity] = useState<AppEvent[]>([]);
  const root = useRef<HTMLDivElement>(null);
  // 卡片 → 详情共享元素（tile / 名称）：有 Flip 状态时标题跳过 SplitText 入场
  const hadFlip = useRef(peekPendingFlip() !== null);
  usePageEnter(root, { skipTitle: hadFlip.current });
  useGSAP(
    () => {
      const st = peekPendingFlip<ReturnType<typeof Flip.getState>>();
      if (st && qMode() !== 'static') Flip.from(st, { duration: 0.9, ease: 'ch-out', scale: true });
    },
    { scope: root },
  );

  const fetchActivity = useCallback(async () => {
    try {
      setActivity((await api.getActivity(id)) as AppEvent[]);
    } catch {
      /* 环境刚被删除等场景静默 */
    }
  }, [id]);

  useEffect(() => {
    fetchEnvs();
    fetchInstances(id);
    fetchActivity();
    fetchSettings();
  }, [id, fetchEnvs, fetchInstances, fetchActivity, fetchSettings]);

  const refresh = useCallback(() => {
    fetchEnvs();
    fetchInstances(id);
  }, [id, fetchEnvs, fetchInstances]);

  const refreshAfterLoginChange = useCallback(async () => {
    await refreshProfile();
    fetchEnvs();
    fetchInstances(id);
    fetchActivity();
  }, [id, refreshProfile, fetchEnvs, fetchInstances, fetchActivity]);

  const hostsCount = useMemo(() => {
    const withRules = instances.find((i) => i.hostRules);
    if (withRules?.hostRules) return Object.keys(JSON.parse(withRules.hostRules)).length;
    return null;
  }, [instances]);

  const createInstance = async () => {
    setCreating(true);
    try {
      await api.createInstance(id);
      showToast('ok', '实例已启动');
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setCreating(false);
      refresh();
    }
  };

  const act = async (insId: string, action: 'focus' | 'stop' | 'restart' | 'delete' | 'start') => {
    setBusyId(insId);
    try {
      if (action === 'delete') await api.deleteInstance(insId);
      else if (action === 'start') await api.startInstance(insId);
      else if (action === 'focus') await api.focusInstance(insId);
      else if (action === 'stop') await api.stopInstance(insId);
      else await api.restartInstance(insId);
      if (action === 'stop' || action === 'delete') showToast('ok', '已完成');
    } catch (e) {
      if (isStaleConflict(e)) {
        showToast('ok', '实例状态已更新');
      } else {
        showToast('err', errorText(e));
      }
    } finally {
      setBusyId(null);
      refresh();
      fetchActivity();
    }
  };

  const copyCdp = async (insId: string) => {
    try {
      const cdp = (await api.cdpEndpoint(insId)) as { httpUrl: string };
      await copyText(cdp.httpUrl);
      showToast('ok', 'CDP Endpoint 已复制');
    } catch (e) {
      if (isStaleConflict(e)) {
        showToast('ok', '实例状态已更新');
      } else {
        showToast('err', errorText(e));
      }
      refresh();
    }
  };

  const stoppedInstances = useMemo(() => instances.filter((i) => i.status === 'stopped'), [instances]);
  const stoppedSig = stoppedInstances.map((i) => i.id).join(',');

  useEffect(() => {
    if (!stoppedSig) {
      setCaptureIns('');
      return;
    }
    const ids = stoppedSig.split(',');
    setCaptureIns((prev) => (prev && ids.includes(prev) ? prev : ids[0]));
  }, [stoppedSig]);

  const changeColor = async (color: string | null) => {
    if (colorBusy || color === env?.color) return;
    setColorBusy(true);
    try {
      await api.updateEnvironment(id, { color });
      await fetchEnvs();
      showToast('ok', color ? `环境颜色已设为 ${color}` : '环境颜色已恢复自动派生');
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setColorBusy(false);
    }
  };

  const captureFromInstance = async () => {
    if (!captureIns) return;
    setCaptureBusy(true);
    try {
      await api.captureLoginProfile(id, captureIns);
      showToast('ok', '已从实例固化登录态');
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setCaptureBusy(false);
      await refreshAfterLoginChange();
    }
  };

  if (!env) {
    return (
      <div className="mx-auto max-w-2xl">
        <EmptyState title="环境不存在" desc="可能已被删除。" />
      </div>
    );
  }

  return (
    <div ref={root} className="mx-auto max-w-3xl">
      <Link to="/" className="rv inline-flex items-center gap-1 text-xs font-semibold text-ink-3 transition hover:text-ink-2">
        ← Environments
      </Link>
      <header className="ph rv mb-6 mt-3">
        <div className="flex min-w-0 items-center gap-4">
          <span className={`tile g${envGradient(env.id, env.color)}`} style={{ width: 52, height: 52, fontSize: 22 }} data-flip-id={`tile-${env.id}`}>
            {envInitial(env.name)}
          </span>
          <div className="min-w-0">
            <h1 className="title truncate" style={{ fontSize: 26 }} data-flip-id={`name-${env.id}`}>
              {env.name}
            </h1>
            <p className="sub">
              {instances.filter((i) => i.status === 'running').length} running / {instances.length} instances
            </p>
          </div>
        </div>
        <button
          className={btnQuietDanger}
          onClick={async () => {
            // 含 starting：与后端 DELETE 预检口径一致（启动中的实例也要先停止）
            const alive = instances.filter((i) => i.status === 'running' || i.status === 'starting').length;
            if (!(await confirmDeleteEnv(env.name, alive))) return;
            try {
              await deleteEnv(env.id);
              showToast('ok', '环境已删除');
              navigate('/');
            } catch (e) {
              showToast('err', errorText(e));
              // 环境可能已被其它入口删除：同时重拉环境列表，避免页面继续显示旧 env
              fetchEnvs();
              fetchInstances(id);
            }
          }}
        >
          删除环境
        </button>
      </header>

      {/* Instances */}
      <div className="rv mb-6">
        <div className="mb-3 flex items-center justify-between">
          <h2 className="text-sm font-medium text-ink">
            Instances
            {instances.length > 0 && (
              <span className="ml-2 text-xs font-normal text-ink-3">
                {instances.filter((i) => i.status === 'running').length} running / {instances.length}
              </span>
            )}
          </h2>
          <button
            className={btnPrimary}
            disabled={creating}
            onClick={(e) => {
              markLaunch(id, e.currentTarget);
              void createInstance();
            }}
          >
            {creating ? 'Creating…' : '+ New Instance'}
          </button>
        </div>

        {instances.length === 0 ? (
          <EmptyState title="No Chrome instances" desc="为此环境启动一个隔离的浏览器实例。" />
        ) : (
          <ul className="gcard divide-y divide-hairline-soft">
            {instances.map((ins) => (
              <li key={ins.id} className="flex flex-wrap items-center gap-3 px-4 py-2.5">
                <StatusDot status={ins.status} insId={ins.id} flyFromEnv={id} />
                <span className="w-24 truncate text-sm text-ink">
                  {displayName(instances, ins.id)}
                </span>
                <span className="font-mono text-xs text-ink-3">{ins.cdpPort ?? '—'}</span>
                {profile?.status === 'ready' && !ins.loginProfileId && (
                  <span className="text-xs text-ink-3" title="创建时快照不可用，未克隆登录态">
                    ○ 未登录
                  </span>
                )}
                {diagId === ins.id && (
                  <div className="w-full">
                    <InstanceEvidence
                      insId={ins.id}
                      running={ins.status === 'running'}
                      onClose={() => setDiagId(null)}
                    />
                  </div>
                )}
                {settings?.developerMode && (
                  <div className="w-full font-mono text-[10px] leading-4 text-ink-3">
                    pid {ins.pid ?? '—'} · cdp {ins.cdpPort ?? '—'} · {ins.profileDir}
                  </div>
                )}
                <div className="ml-auto flex items-center gap-1.5">
                  <button
                    className={btnGhostSm}
                    onClick={() => navigate(`/instances/${ins.id}`)}
                  >
                    工作台
                  </button>
                  {ins.status === 'running' && (
                    <button
                      className={btnGhostSm}
                      onClick={() => setDiagId(diagId === ins.id ? null : ins.id)}
                    >
                      {diagId === ins.id ? '收起诊断' : '诊断'}
                    </button>
                  )}
                  {ins.status === 'running' && (
                    <>
                      <button
                        className={btnGhostSm}
                        disabled={busyId === ins.id}
                        onClick={() => act(ins.id, 'focus')}
                      >
                        Focus
                      </button>
                      <button
                        className={btnGhostSm}
                        disabled={busyId === ins.id}
                        onClick={() => copyCdp(ins.id)}
                      >
                        Copy CDP
                      </button>
                      <button
                        className={btnGhostSm}
                        disabled={busyId === ins.id}
                        onClick={() => act(ins.id, 'restart')}
                      >
                        Restart
                      </button>
                      <button
                        className={btnGhostSm}
                        disabled={busyId === ins.id}
                        onClick={() => act(ins.id, 'stop')}
                      >
                        Stop
                      </button>
                    </>
                  )}
                  {(ins.status === 'stopped' || ins.status === 'error') && (
                    <>
                      <button
                        className={btnGhostSm}
                        disabled={busyId === ins.id}
                        onClick={() => act(ins.id, 'start')}
                      >
                        Start
                      </button>
                      <button
                        className={btnGhostSm}
                        disabled={busyId === ins.id}
                        onClick={() => act(ins.id, 'delete')}
                      >
                        Delete
                      </button>
                    </>
                  )}
                </div>
              </li>
            ))}
          </ul>
        )}
      </div>

      {/* 环境登录态（实例即登录源：在实例里登录 → 关闭，登录态自动保存） */}
      <div className="gcard rv mb-6 p-5">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div>
            <h2 className="text-sm font-medium text-ink">环境登录态</h2>
            <p className="mt-1 text-xs text-ink-3">在实例里登录 → 关闭实例 → 新实例自动免登录</p>
          </div>
          {profile && (
            <span
              className={`shrink-0 rounded-full px-2.5 py-0.5 text-[10.5px] font-bold ${loginProfileStatus(profile).cls}`}
            >
              {loginProfileStatus(profile).label}
            </span>
          )}
        </div>
        {profile ? (
          <div className="mt-3 space-y-4">
            <LoginStateSummary profile={profile} session={session} />
            {profile.snapshotVersion === 0 && (
              <p className="text-xs text-ink-3">在任一实例中登录后关闭，之后新实例自动免登。</p>
            )}
            <SessionPolicyControl
              envId={id}
              value={env.sessionCapture}
              onSaved={() => void refreshProfile()}
            />
            <div className="flex flex-wrap items-center gap-2">
              <div className="flex flex-wrap items-center gap-1.5">
                <select
                  className="rounded-xl bg-surface-inset px-2.5 py-1.5 text-xs font-semibold outline-none ring-1 ring-hairline"
                  value={captureIns}
                  onChange={(e) => setCaptureIns(e.target.value)}
                  disabled={stoppedInstances.length === 0 || captureBusy}
                  title={stoppedInstances.length === 0 ? '先停止一个实例，再从它固化登录态' : undefined}
                >
                  {stoppedInstances.length === 0 ? (
                    <option value="">无已停止实例</option>
                  ) : (
                    stoppedInstances.map((i) => {
                      const idx = instances.findIndex((x) => x.id === i.id);
                      return (
                        <option key={i.id} value={i.id}>
                          {i.name || `Chrome #${idx + 1}`}（{i.id.slice(0, 10)}）
                        </option>
                      );
                    })
                  )}
                </select>
                <button
                  className={btnGhostSm}
                  disabled={!captureIns || captureBusy || profile.status === 'capturing'}
                  onClick={() => void captureFromInstance()}
                >
                  {captureBusy ? '固化中…' : '从停止实例固化'}
                </button>
                {stoppedInstances.length === 0 && (
                  <span className="text-[11px] text-ink-3">先停止一个实例再固化</span>
                )}
              </div>
              <LoginResetButton
                envId={id}
                disabled={profile.status === 'capturing'}
                onDone={refreshAfterLoginChange}
              />
            </div>
            <SessionRestoreControl
              envId={id}
              history={session?.history ?? []}
              onDone={refreshAfterLoginChange}
            />
            <p className="text-[11px] leading-4 text-ink-3">
              在实例里登录 → 关闭实例 → 之后创建的实例自动免登录（含 Cookie 与本地存储）；也可用 CLI{' '}
              <code className="font-mono">login-profile capture --from</code> 从指定实例固化
            </p>
          </div>
        ) : (
          <p className="mt-3 text-xs text-ink-3">加载中…</p>
        )}
      </div>

      {/* Activity 流 */}
      <div className="gcard rv mb-6 p-5">
        <h2 className="text-sm font-medium text-ink">Activity</h2>
        {activity.length === 0 ? (
          <p className="mt-2 text-xs text-ink-3">暂无事件</p>
        ) : (
          <ul className="mt-2 max-h-60 space-y-1 overflow-y-auto">
            {activity.map((e, i) => (
              <li key={i} className="flex items-baseline gap-2 text-xs">
                <span className="shrink-0 font-mono text-[10px] text-ink-3">
                  {new Date(e.ts).toLocaleTimeString()}
                </span>
                <span
                  className={
                    e.event.includes('error') || e.event.includes('crashed')
                      ? 'text-status-error'
                      : e.event.includes('started')
                        ? 'text-run-text'
                        : 'text-ink-2'
                  }
                >
                  {e.event}
                </span>
                {e.message && <span className="truncate text-ink-3">{e.message}</span>}
              </li>
            ))}
          </ul>
        )}
      </div>

      {/* 环境颜色 */}
      <div className="gcard rv mb-6 p-5">
        <h2 className="text-sm font-medium text-ink">环境颜色</h2>
        <p className="mt-1 text-xs text-ink-3">
          当前：
          {env.color
            ? `指定 ${env.color}`
            : `自动（按环境派生，当前 g${envGradient(env.id, null)}）`}
          {' · '}实例下次启动生效
        </p>
        <div className="mt-3">
          <EnvColorPicker
            id={env.id}
            name={env.name}
            value={env.color}
            onChange={(color) => void changeColor(color)}
            disabled={colorBusy}
          />
        </div>
      </div>

      {/* Hosts Mapping */}
      <HostsMappingCard env={env} hostsCount={hostsCount} onSaved={refresh} />
    </div>
  );
}
