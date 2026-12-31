import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Link, useNavigate, useParams } from 'react-router-dom';
import { api, errorText } from '../api/client';
import { confirmDeleteEnv, deleteEnv } from '../lib/deleteEnv';
import type { AppEvent, Environment, Instance } from '../api/types';
import { useStore } from '../store';
import { EmptyState, Seg, btnGhostSm, btnPrimary, inputCls } from '../components/ui';
import { InstanceRow } from '../components/InstanceRow';
import { OverflowMenu } from '../components/OverflowMenu';
import {
  LoginResetButton,
  LoginStateSummary,
  OpenLoginInstanceButton,
  SessionPolicyControl,
  SessionRestoreControl,
  loginProfileStatus,
  useEnvLoginState,
} from '../components/LoginState';
import { envGradient, envInitial, hostsBadge } from '../lib/envColor';
import { instanceDisplayName } from '../lib/instanceName';
import { activityLabel } from '../lib/activityLabel';
import { copyText } from '../lib/clipboard';
import { EnvColorPicker } from '../components/EnvColorPicker';
import { Flip, useGSAP } from '../motion/gsap';
import { qMode } from '../motion/quality';
import { usePageEnter } from '../motion/hooks';
import { useInstanceActions } from '../hooks/useInstanceActions';
import { markLaunch, peekPendingFlip } from '../motion/launch';

const SECTION_OPTIONS = [
  ['instances', '实例'],
  ['config', '配置'],
  ['activity', '活动'],
] as const;
type Section = (typeof SECTION_OPTIONS)[number][0];

const fmtDT = (ts: number | null | undefined) => (ts ? new Date(ts).toLocaleString('zh-CN') : '—');

/** shell 单引号转义：' → '\''（hosts 文本可含换行/单引号，单引号内换行是合法字面量） */
function shellSingleQuote(value: string): string {
  return `'${value.replace(/'/g, `'\\''`)}'`;
}

/** 与 CLI.md 的 env create 参数一致的一行可执行命令（无 hosts 则不带 hosts 参数） */
function envCreateCommand(env: Environment): string {
  const parts = ['chrome-host', 'env', 'create', shellSingleQuote(env.name)];
  if (env.hostsSourceType === 'remote' && env.hostsSourceUrl) {
    parts.push('--hosts-source-type', 'remote', '--hosts-url', shellSingleQuote(env.hostsSourceUrl));
  } else if (env.hostsSourceType === 'local' && env.hostsLocalText) {
    parts.push('--hosts-source-type', 'local', '--hosts-text', shellSingleQuote(env.hostsLocalText));
  }
  return parts.join(' ');
}

/** 从已停止实例保存登录态（展开区使用） */
function CaptureFromStoppedControl({
  instances,
  stoppedInstances,
  value,
  onChange,
  busy,
  disabled,
  onCapture,
}: {
  instances: Instance[];
  stoppedInstances: Instance[];
  value: string;
  onChange: (id: string) => void;
  busy: boolean;
  disabled?: boolean;
  onCapture: () => Promise<void>;
}) {
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      <select
        className="rounded-xl bg-surface-inset px-2.5 py-1.5 text-xs font-semibold outline-none ring-1 ring-hairline"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        disabled={stoppedInstances.length === 0 || busy || disabled}
        title={stoppedInstances.length === 0 ? '先停止一个实例，再从它保存登录态' : undefined}
        aria-label="选择已停止实例"
      >
        {stoppedInstances.length === 0 ? (
          <option value="">无已停止实例</option>
        ) : (
          stoppedInstances.map((i) => (
            <option key={i.id} value={i.id}>
              {instanceDisplayName(instances, i.id)}（{i.id.slice(0, 10)}）
            </option>
          ))
        )}
      </select>
      <button
        className={btnGhostSm}
        disabled={!value || busy || disabled}
        onClick={() => void onCapture()}
      >
        {busy ? '保存中…' : '保存登录态'}
      </button>
      {stoppedInstances.length === 0 && (
        <span className="text-xs text-ink-2">先停止一个实例再保存</span>
      )}
    </div>
  );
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
    <section id="env-hosts-card" className="gcard rv scroll-mt-4 p-5">
      <h2 className="text-sm font-medium text-ink">hosts 映射</h2>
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
            aria-label="hosts 文本"
          />
          <div className="flex flex-wrap items-center gap-1.5">
            <button className={btnGhostSm} disabled={!dirty || saving} onClick={save}>
              {saving ? '保存中…' : '保存'}
            </button>
            <p className="text-xs text-ink-2">
              {!dirty && (
                <span className="font-medium text-ink">
                  {text.trim() === '' ? '先填写内容' : '无修改'}
                  {' · '}
                </span>
              )}
              实例启动时与系统 hosts 合并注入；保存后热更新运行中实例
            </p>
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
            <span className="break-all font-mono">{env.hostsSourceUrl}</span>
          </p>
          <div className="flex flex-wrap items-center gap-1.5">
            <button className={btnGhostSm} disabled={refreshing} onClick={refresh}>
              {refreshing ? '刷新中…' : '刷新 hosts'}
            </button>
            <p className="text-xs text-ink-2">实例启动时现拉最新配置，经实例本地代理注入，不改系统 hosts</p>
          </div>
        </div>
      ) : (
        <p className="mt-1.5 text-xs text-ink-2">未配置 hosts 源（实例使用系统 DNS）</p>
      )}
    </section>
  );
}

export default function EnvironmentDetailPage() {
  const { id = '' } = useParams();
  const navigate = useNavigate();
  const { envs, instancesByEnv, fetchEnvs, fetchInstances, showToast, settings, fetchSettings } = useStore();
  const env = envs.find((e) => e.id === id);
  const instances = instancesByEnv[id] ?? [];
  const { profile, session, refresh: refreshProfile } = useEnvLoginState(id);
  const [section, setSection] = useState<Section>('instances');
  const [captureIns, setCaptureIns] = useState('');
  const [captureBusy, setCaptureBusy] = useState(false);
  const [colorBusy, setColorBusy] = useState(false);
  const [nameDraft, setNameDraft] = useState(env?.name ?? '');
  const [nameSaving, setNameSaving] = useState(false);
  /** 点「hosts 摘要 → 编辑」后需要在切到配置段再滚到 hosts 卡片 */
  const [hostsFocusTick, setHostsFocusTick] = useState(0);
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

  // 服务端名称变化（其它入口改名）时同步草稿
  useEffect(() => {
    setNameDraft(env?.name ?? '');
  }, [env?.name]);

  const { busy, run, create } = useInstanceActions({ onChanged: () => void fetchActivity() });

  /** hosts 表单保存后的页面级刷新（实例操作过的刷新在 useInstanceActions 内部） */
  const refresh = useCallback(() => {
    fetchEnvs();
    fetchInstances(id);
  }, [fetchEnvs, fetchInstances, id]);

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

  /** 首屏 hosts 摘要 → 切到配置段、滚到 hosts 卡片并聚焦输入框 */
  const openHostsEditor = useCallback(() => {
    setSection('config');
    setHostsFocusTick((v) => v + 1);
  }, []);
  useEffect(() => {
    if (hostsFocusTick === 0 || section !== 'config') return;
    const card = document.getElementById('env-hosts-card');
    if (!card) return;
    card.scrollIntoView({ block: 'start', behavior: qMode() === 'static' ? 'auto' : 'smooth' });
    card.querySelector('textarea')?.focus();
  }, [hostsFocusTick, section]);

  const changeColor = async (color: string | null) => {
    if (colorBusy || color === env?.color) return;
    setColorBusy(true);
    try {
      await api.updateEnvironment(id, { color });
      await fetchEnvs();
      showToast('ok', color ? '环境颜色已保存' : '环境颜色已恢复自动派生');
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setColorBusy(false);
    }
  };

  const saveName = async () => {
    const next = nameDraft.trim();
    if (!env || !next || next === env.name || nameSaving) return;
    setNameSaving(true);
    try {
      await api.updateEnvironment(id, { name: next });
      await fetchEnvs();
      showToast('ok', '环境名称已保存');
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setNameSaving(false);
    }
  };

  const captureFromInstance = async () => {
    if (!captureIns) return;
    setCaptureBusy(true);
    try {
      await api.captureLoginProfile(id, captureIns);
      showToast('ok', '已保存登录态');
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

  const copyEnvCommand = async () => {
    try {
      await copyText(envCreateCommand(env));
      showToast('ok', '已复制环境创建命令');
    } catch (e) {
      showToast('err', errorText(e));
    }
  };

  const removeEnv = async () => {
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
  };

  const runningCount = instances.filter((i) => i.status === 'running').length;
  const loginStatus = profile ? loginProfileStatus(profile) : null;
  const capturing = profile?.status === 'capturing';
  const notInherited = profile?.status === 'ready' ? instances.filter((i) => !i.loginProfileId) : [];
  const sourceBadge = hostsBadge(env);
  const hostsSourceLabel = sourceBadge === '本地' ? '本地文本' : sourceBadge === '远程' ? '远程 URL' : '未配置';
  const hostsSummary =
    sourceBadge === 'OFF'
      ? 'hosts：未配置'
      : `hosts：${hostsSourceLabel} · ${hostsCount !== null ? `${hostsCount} 条映射` : '尚无运行实例固化映射'}`;

  return (
    <div ref={root} className="mx-auto max-w-3xl">
      <Link to="/" className="rv inline-flex items-center gap-1 text-xs font-semibold text-ink-2 transition hover:text-ink">
        ← 环境列表
      </Link>
      <header className="ph rv mb-4 mt-3">
        <div className="flex min-w-0 items-center gap-4">
          <span className={`tile g${envGradient(env.id, env.color)}`} style={{ width: 52, height: 52, fontSize: 22 }} data-flip-id={`tile-${env.id}`}>
            {envInitial(env.name)}
          </span>
          <div className="min-w-0">
            <h1 className="title truncate" style={{ fontSize: 26 }} data-flip-id={`name-${env.id}`}>
              {env.name}
            </h1>
            <p className="sub">
              {runningCount} 个运行中 · 共 {instances.length} 个实例
            </p>
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          <button
            className={btnPrimary}
            disabled={busy.has(id)}
            onClick={(e) => {
              markLaunch(id, e.currentTarget);
              void create(id);
            }}
          >
            {busy.has(id) ? '创建中…' : '启动新实例'}
          </button>
          <OverflowMenu
            ariaLabel="环境更多操作"
            items={[
              { key: 'copy-cmd', label: '复制启动命令', onClick: () => void copyEnvCommand() },
              { key: 'delete', label: '删除环境', danger: true, onClick: () => void removeEnv() },
            ]}
          />
        </div>
      </header>

      {/* hosts 摘要：不切段也能看到核心配置状态并直达编辑 */}
      <div className="rv mb-4 flex flex-wrap items-center gap-x-2 gap-y-1 rounded-2xl bg-surface-inset px-4 py-2.5 text-xs text-ink-2">
        <span className="text-ink">{hostsSummary}</span>
        <button
          type="button"
          className="ml-auto font-semibold text-brand transition hover:underline"
          onClick={openHostsEditor}
        >
          编辑
        </button>
      </div>

      <div className="rv mb-4">
        <Seg<Section> ariaLabel="环境详情分段" value={section} options={SECTION_OPTIONS} onChange={setSection} />
      </div>

      {section === 'instances' && (
        <div className="rv mb-6">
          {instances.length === 0 ? (
            <EmptyState title="暂无 Chrome 实例" desc="点击右上角「启动新实例」为此环境打开一个隔离浏览器。" />
          ) : (
            <ul className="env-detail-ins">
              {instances.map((ins) => (
                <li key={ins.id}>
                  <InstanceRow
                    ins={ins}
                    displayName={instanceDisplayName(instances, ins.id)}
                    busy={busy.has(ins.id)}
                    onRun={run}
                    onOpenDetail={(i) => navigate(`/instances/${i.id}`)}
                  />
                  {settings?.developerMode && (
                    <div className="mt-1 px-2 font-mono text-xs leading-5 text-ink-2">
                      进程 {ins.pid ?? '—'} · CDP {ins.cdpPort ?? '—'} · {ins.profileDir}
                    </div>
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      {section === 'config' && (
        <div className="space-y-4">
          {/* 1) hosts 映射（核心，第一位） */}
          <HostsMappingCard env={env} hostsCount={hostsCount} onSaved={refresh} />

          {/* 2) 外观与名称 */}
          <section className="gcard rv p-5">
            <h2 className="text-sm font-medium text-ink">外观与名称</h2>
            <div className="mt-3 flex flex-wrap items-center gap-2">
              <input
                className={`${inputCls} min-w-[12rem] flex-1`}
                value={nameDraft}
                onChange={(e) => setNameDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    void saveName();
                  }
                }}
                aria-label="环境名称"
                spellCheck={false}
              />
              <button
                className={btnGhostSm}
                disabled={nameSaving || !nameDraft.trim() || nameDraft.trim() === env.name}
                onClick={() => void saveName()}
              >
                {nameSaving ? '保存中…' : '保存名称'}
              </button>
              {!nameDraft.trim() ? (
                <span className="text-xs text-ink-2">名称不能为空</span>
              ) : nameDraft.trim() === env.name ? (
                <span className="text-xs text-ink-2">无修改</span>
              ) : null}
            </div>
            <p className="mt-4 text-xs text-ink-2">
              颜色：{env.color ? '已指定' : '自动（按环境派生）'} · 实例下次启动生效
            </p>
            <div className="mt-2">
              <EnvColorPicker
                id={env.id}
                name={env.name}
                value={env.color}
                onChange={(color) => void changeColor(color)}
                disabled={colorBusy}
              />
            </div>
          </section>

          {/* 3) 登录态（低优先，默认一行摘要） */}
          <section className="gcard rv p-5">
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div>
                <h2 className="text-sm font-medium text-ink">登录态</h2>
                <p className="mt-1 text-xs text-ink-2">在实例里登录并关闭后自动保存，新实例免登录。</p>
              </div>
              {profile && loginStatus && (
                <span className={`shrink-0 rounded-full px-2.5 py-0.5 text-xs font-bold ${loginStatus.cls}`}>
                  {loginStatus.label}
                </span>
              )}
            </div>
            {profile ? (
              <>
                <div className="mt-3 flex flex-wrap items-center gap-2 text-xs text-ink-2">
                  <span>
                    登录态：{profile.snapshotVersion > 0 ? `已保存（v${profile.snapshotVersion}）` : '尚未保存'}
                    {profile.status === 'error' && ' · 上次保存失败，请重新登录一次'}
                  </span>
                  <OpenLoginInstanceButton
                    envId={id}
                    create={create}
                    disabled={busy.has(id) || capturing}
                    emphasis={profile.snapshotVersion > 0 ? 'ghost' : 'primary'}
                  />
                  {capturing && <span>保存中…</span>}
                </div>
                <details className="group mt-3 border-t border-hairline-soft pt-3">
                  <summary className="flex cursor-pointer select-none list-none items-center gap-1.5 text-xs font-medium text-ink-2 transition hover:text-ink">
                    <span className="text-xs text-ink-2 transition-transform group-open:rotate-90" aria-hidden>
                      ▶
                    </span>
                    {profile.status === 'error' ? '恢复登录态' : '保存 / 重置 / 详情'}
                  </summary>
                  <div className="mt-3 space-y-4">
                    {profile.lastCapturedAt && (
                      <p className="text-xs text-ink-2">最近保存：{fmtDT(profile.lastCapturedAt)}</p>
                    )}
                    <div className="space-y-3 rounded-2xl bg-surface-inset p-3">
                      {profile.status === 'error' && (
                        <p className="text-xs text-coral">上次登录态保存失败，重新登录一次即可恢复</p>
                      )}
                      <CaptureFromStoppedControl
                        instances={instances}
                        stoppedInstances={stoppedInstances}
                        value={captureIns}
                        onChange={setCaptureIns}
                        busy={captureBusy}
                        disabled={capturing}
                        onCapture={captureFromInstance}
                      />
                      <SessionRestoreControl
                        envId={id}
                        history={session?.history ?? []}
                        onDone={refreshAfterLoginChange}
                      />
                      <div className="flex flex-wrap items-center gap-2">
                        <LoginResetButton envId={id} disabled={capturing} onDone={refreshAfterLoginChange} />
                      </div>
                    </div>
                    <LoginStateSummary profile={profile} session={session} />
                    {notInherited.length > 0 && (
                      <p className="text-xs text-ink-2">
                        未继承登录态：
                        {notInherited.map((i) => instanceDisplayName(instances, i.id)).join('、')}
                      </p>
                    )}
                  </div>
                </details>
              </>
            ) : (
              <p className="mt-3 text-xs text-ink-2">正在读取登录态…</p>
            )}
          </section>

          {/* 4) 高级：登录态回写策略与 CLI 用法 */}
          <details className="gcard rv group p-5">
            <summary className="flex cursor-pointer select-none list-none items-center gap-2 text-sm font-medium text-ink">
              <span className="text-xs text-ink-2 transition-transform group-open:rotate-90" aria-hidden>
                ▶
              </span>
              高级
              <span className="text-xs font-normal text-ink-2">登录态回写策略 · CLI 用法</span>
            </summary>
            <div className="mt-3 space-y-3">
              <SessionPolicyControl
                envId={id}
                value={env.sessionCapture}
                onSaved={() => void refreshProfile()}
              />
              <p className="text-xs leading-5 text-ink-2">
                在实例里登录 → 关闭实例 → 之后创建的实例自动免登录（含 Cookie 与本地存储）；也可用 CLI{' '}
                <code className="font-mono">login-profile capture --from</code> 从指定实例保存。
              </p>
            </div>
          </details>
        </div>
      )}

      {section === 'activity' && (
        <section className="gcard rv mb-6 p-5">
          <h2 className="text-sm font-medium text-ink">最近活动</h2>
          {activity.length === 0 ? (
            <p className="mt-2 text-xs text-ink-2">暂无事件</p>
          ) : (
            <ul className="mt-2 max-h-80 space-y-1 overflow-y-auto">
              {activity.map((e, i) => (
                <li key={i} className="flex items-baseline gap-2 text-xs">
                  <span className="shrink-0 font-mono text-xs text-ink-2">
                    {new Date(e.ts).toLocaleTimeString('zh-CN', { hour12: false })}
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
                    {activityLabel(e.event)}
                  </span>
                  {e.message && <span className="truncate text-ink-2">{e.message}</span>}
                </li>
              ))}
            </ul>
          )}
        </section>
      )}
    </div>
  );
}
