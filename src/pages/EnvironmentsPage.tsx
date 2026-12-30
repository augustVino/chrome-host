import { useEffect, useRef, useState } from 'react';
import { Link, useLocation, useNavigate } from 'react-router-dom';
import { api, errorText } from '../api/client';
import type { EnvironmentSummary, HostsSourceType } from '../api/types';
import { getLastEnvFetchAt, useStore } from '../store';
import { useFeed, type FeedItem } from '../feed';
import { confirmDeleteEnv, deleteEnv } from '../lib/deleteEnv';
import { envGradient, hostsBadge } from '../lib/envColor';
import { instanceDisplayName } from '../lib/instanceName';
import { EnvColorPicker } from '../components/EnvColorPicker';
import { EnvSummary } from '../components/EnvSummary';
import { InstanceRow } from '../components/InstanceRow';
import { useCliTool } from '../components/CliInstall';
import {
  EmptyState,
  Field,
  Icon,
  Modal,
  PageHeader,
  Seg,
  btnGhostSm,
  btnGhost,
  btnPrimary,
  inputCls,
} from '../components/ui';
import { Odometer } from '../components/Odometer';
import { gsap, useGSAP } from '../motion/gsap';
import { qMode } from '../motion/quality';
import { useFlipOnChange, useGhostList, usePageEnter } from '../motion/hooks';
import { useInstanceActions } from '../hooks/useInstanceActions';

/**
 * 从远程 hosts URL 的 query 取预填环境名：name 优先，其次 env / environment；
 * URL 解码用 URLSearchParams（%XX 与 + → 空格）。非法 URL / 无参数 → null
 */
function suggestedEnvNameFromUrl(raw: string): string | null {
  let url: URL;
  try {
    url = new URL(raw);
  } catch {
    return null;
  }
  for (const key of ['name', 'env', 'environment']) {
    const value = url.searchParams.get(key)?.trim();
    if (value) return value;
  }
  return null;
}

const COLORS: Record<FeedItem['kind'], string> = {
  ok: 'rgb(var(--mint))',
  warn: 'rgb(var(--amber))',
  err: 'rgb(var(--coral))',
  info: 'rgb(var(--brand))',
};

/* ───────────── Deck（折叠面板：卡片叠放，左右翻页） ───────────── */

function Deck({ envs }: { envs: EnvironmentSummary[] }) {
  const wrap = useRef<HTMLDivElement>(null);
  const [cur, setCur] = useState(0);
  const dir = useRef(1);
  const lastCur = useRef<number | null>(null);
  const n = envs.length;
  const idx = Math.min(cur, Math.max(0, n - 1));

  useGSAP(
    () => {
      const cards = gsap.utils.toArray<HTMLElement>('.dk', wrap.current!);
      if (!cards.length) return;
      const anim = lastCur.current !== null && lastCur.current !== idx && qMode() !== 'static';
      lastCur.current = idx;
      cards.forEach((c, i) => {
        const d = (i - idx + n) % n;
        const vars = {
          y: d * 17,
          scale: 1 - d * 0.065,
          autoAlpha: d > 2 ? 0 : 1 - d * 0.3,
          zIndex: 10 - d,
          rotationX: 0,
          x: 0,
          rotation: 0,
          duration: anim ? 0.6 : 0,
          ease: 'ch-out',
          overwrite: 'auto' as const,
        };
        if (anim && d === (dir.current > 0 ? n - 1 : 0) && n > 1) {
          if (dir.current > 0)
            gsap
              .timeline()
              .to(c, { x: -170, rotation: -10, autoAlpha: 0.5, duration: 0.26, ease: 'power2.in' })
              .set(c, { zIndex: 10 - d })
              .to(c, vars);
          else gsap.timeline().set(c, { x: 170, rotation: 10, zIndex: 10 }).to(c, { ...vars, autoAlpha: 1 });
        } else gsap.to(c, vars);
      });
    },
    { dependencies: [idx, n, envs.map((e) => e.id).join(',')], scope: wrap, revertOnUpdate: false },
  );

  const step = (d: number) => {
    if (n < 2) return;
    dir.current = d;
    setCur((idx + d + n) % n);
  };

  return (
    <div className="side-card deck-panel">
      <p className="eyebrow">
        环境卡片叠
        <span className="deck-nav">
          <button className="ib" aria-label="上一张" onClick={() => step(-1)}>
            <Icon name="back" />
          </button>
          <button className="ib" aria-label="下一张" style={{ transform: 'scaleX(-1)' }} onClick={() => step(1)}>
            <Icon name="back" />
          </button>
        </span>
      </p>
      <div className="deck-wrap" ref={wrap}>
        {envs.map((e) => (
          <div key={e.id} className={`dk g${envGradient(e.id, e.color)}`} data-env={e.id}>
            <div className="dk-top">
              <span className="dk-chip">环境</span>
              <svg className="dk-logo" viewBox="0 0 24 24">
                <path d="M12 3a9 9 0 1 1 0 18a9 9 0 1 1 0-18" />
                <circle cx="12" cy="12" r="3" fill="currentColor" stroke="none" />
              </svg>
            </div>
            <div className="dk-name">{e.name}</div>
            <div className="dk-row">
              <div>
                <small>运行中</small>
                <b>{String(e.runningInstances).padStart(2, '0')}</b>
              </div>
              <div>
                <small>总数</small>
                <b>{String(e.totalInstances).padStart(2, '0')}</b>
              </div>
              <div>
                <small>hosts</small>
                <b>{hostsBadge(e) === 'OFF' ? '未配置' : hostsBadge(e)}</b>
              </div>
            </div>
          </div>
        ))}
      </div>
      <div className="deck-dots">
        {envs.map((e, i) => (
          <i key={e.id} className={i === idx ? 'on' : ''} />
        ))}
      </div>
    </div>
  );
}

/* ───────────── Live Feed（事件抽屉） ───────────── */

function FeedRow({ f, initial }: { f: FeedItem; initial: boolean }) {
  const ref = useRef<HTMLLIElement>(null);
  useGSAP(
    () => {
      if (!initial && ref.current && qMode() !== 'static') gsap.from(ref.current, { autoAlpha: 0, x: -24, duration: 0.6 });
    },
    { scope: ref },
  );
  return (
    <li ref={ref} data-flip>
      <i style={{ background: COLORS[f.kind] }} />
      <span>{f.text}</span>
      <time>{f.t}</time>
    </li>
  );
}

function FeedPane() {
  const items = useFeed((s) => s.items);
  const ul = useRef<HTMLUListElement>(null);
  const initial = useRef(new Set(items.map((i) => i.id)));
  useFlipOnChange(ul, items[0]?.id ?? '');
  useGSAP(
    () => {
      if (qMode() === 'static' || !ul.current) return;
      gsap.from(ul.current.children, { autoAlpha: 0, y: 16, stagger: 0.04, duration: 0.45, clearProps: 'transform,opacity,visibility' });
    },
    { scope: ul },
  );
  return (
    <ul className="feed" ref={ul}>
      {items.map((f) => (
        <FeedRow key={f.id} f={f} initial={initial.current.has(f.id)} />
      ))}
    </ul>
  );
}

function EventDrawer({ onClose }: { onClose: () => void }) {
  const panel = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && onClose();
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);
  useGSAP(
    () => {
      if (!panel.current || qMode() === 'static') return;
      gsap.from(panel.current, { y: 60, autoAlpha: 0, duration: 0.5, ease: 'ch-out' });
    },
    { scope: panel },
  );
  return (
    <div className="drawer-host" onClick={onClose}>
      <div className="drawer-veil" />
      <aside ref={panel} className="drawer" role="dialog" aria-label="事件抽屉" onClick={(e) => e.stopPropagation()}>
        <header className="drawer-h">
          <div>
            <p className="eyebrow">事件抽屉</p>
            <h2 className="text-sm font-medium text-ink">实时事件</h2>
          </div>
          <button type="button" className={btnGhostSm} onClick={onClose}>
            关闭
          </button>
        </header>
        <div className="drawer-body">
          <FeedPane />
        </div>
      </aside>
    </div>
  );
}

/* ───────────── 页面 ───────────── */

type WsView = 'env' | 'all';
type StatusFilter = 'all' | 'running' | 'error';

export default function EnvironmentsPage() {
  const {
    envs,
    envsLoading,
    envsLoaded,
    instancesByEnv,
    kernel,
    fetchEnvs,
    showToast,
    envsFetchFailed,
    instancesFetchFailed,
  } = useStore();
  const navigate = useNavigate();
  const location = useLocation();
  const searchView: WsView = new URLSearchParams(location.search).get('view') === 'all' ? 'all' : 'env';
  const [view, setView] = useState<WsView>(searchView);
  const [statusFilter, setStatusFilter] = useState<StatusFilter>('all');
  const [search, setSearch] = useState('');
  const [heroOpen, setHeroOpen] = useState(false);
  const [deckOpen, setDeckOpen] = useState(false);
  const [feedOpen, setFeedOpen] = useState(false);
  const [creating, setCreating] = useState(false);
  const [form, setForm] = useState<{
    name: string;
    hostsType: HostsSourceType;
    hostsSourceUrl: string;
    hostsLocalText: string;
    color: string | null;
  }>({
    name: '',
    hostsType: 'remote',
    hostsSourceUrl: '',
    hostsLocalText: '',
    color: null,
  });
  const emptyForm = {
    name: '',
    hostsType: 'remote' as HostsSourceType,
    hostsSourceUrl: '',
    hostsLocalText: '',
    color: null as string | null,
  };
  const [submitting, setSubmitting] = useState(false);
  /** 上次自动预填的名称：仅当名称仍为空或仍等于它（用户未手动改过）时，URL 变化才重填 */
  const autoFilledName = useRef('');
  const root = useRef<HTMLDivElement>(null);
  const grid = useRef<HTMLUListElement>(null);
  usePageEnter(root);
  const { busy, create, run } = useInstanceActions();
  /** 首次使用引导：CLI 状态复用接入向导同一套查询（仅挂载时拉一次，无新轮询） */
  const { cliTool } = useCliTool();
  const [, setTick] = useState(0);

  useEffect(() => {
    fetchEnvs();
  }, [fetchEnvs]);

  // 每秒只驱动「最后刷新 Ns 前」展示
  useEffect(() => {
    const t = setInterval(() => setTick((n) => n + 1), 1000);
    return () => clearInterval(t);
  }, []);

  // URL `?view=all` ↔ 视图切换（旧 /instances 重定向入口也走这里）
  useEffect(() => {
    setView(searchView);
  }, [searchView]);

  const changeView = (next: WsView) => {
    setView(next);
    navigate(next === 'all' ? '/?view=all' : '/', { replace: true });
  };

  const submit = async () => {
    setSubmitting(true);
    try {
      await api.createEnvironment({
        name: form.name,
        hostsSourceType: form.hostsType,
        // 只发当前类型的那个源，另一字段置 null（避免切类型后残留值被服务端当终值）
        hostsSourceUrl: form.hostsType === 'remote' ? form.hostsSourceUrl || null : null,
        hostsLocalText: form.hostsType === 'local' ? form.hostsLocalText || null : null,
        color: form.color,
      });
      setCreating(false);
      setForm(emptyForm);
      autoFilledName.current = '';
      showToast('ok', '环境已创建');
      fetchEnvs();
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setSubmitting(false);
    }
  };

  const remove = async (id: string, name: string, running: number) => {
    // 计数用后端 list_summary 的 runningInstances（已含 starting）；执行体无条件 stop-all
    if (!(await confirmDeleteEnv(name, running))) return;
    try {
      await deleteEnv(id);
      showToast('ok', '环境已删除');
    } catch (e) {
      showToast('err', errorText(e));
    }
    fetchEnvs();
  };

  /** 启动实例：光点飞入动画属页面行为（EnvSummary 内 markLaunch），创建/错误提示/刷新由 useInstanceActions 统一 */
  const launch = (envId: string, name?: string) => {
    void create(envId, name);
  };

  // ── 汇总（只读派生） ──
  const totalRun = envs.reduce((a, e) => a + e.runningInstances, 0);
  const totalIns = envs.reduce((a, e) => a + e.totalInstances, 0);
  const bad = Object.values(instancesByEnv).reduce((a, l) => a + l.filter((i) => i.status === 'error' || i.status === 'crashed').length, 0);
  const pct = totalIns ? Math.round((totalRun / totalIns) * 100) : 0;

  // ── 连接诚实度（只读展示） ──
  const connected = !envsFetchFailed && !instancesFetchFailed;
  const lastFetchAt = getLastEnvFetchAt();
  const lastAgo = lastFetchAt ? Math.max(0, Math.floor((Date.now() - lastFetchAt) / 1000)) : null;

  // ── 搜索 / 状态过滤（纯前端） ──
  const q = search.trim().toLowerCase();
  const envRows = envs.filter((e) => {
    const matchQ = !q || e.name.toLowerCase().includes(q);
    const matchStatus =
      statusFilter === 'all'
        ? true
        : statusFilter === 'running'
          ? e.runningInstances > 0
          : (instancesByEnv[e.id] ?? []).some((i) => i.status === 'error' || i.status === 'crashed');
    return matchQ && matchStatus;
  });

  const allRows = envs.flatMap((env) => {
    const list = instancesByEnv[env.id] ?? [];
    return list.map((ins) => ({ env, ins, displayName: instanceDisplayName(list, ins.id) }));
  });
  const filteredAllRows = allRows.filter(({ env, ins, displayName }) => {
    const hay = `${env.name} ${displayName} ${ins.name ?? ''}`.toLowerCase();
    const matchQ = !q || hay.includes(q);
    const matchStatus =
      statusFilter === 'all' ? true : statusFilter === 'running' ? ins.status === 'running' : ins.status === 'error' || ins.status === 'crashed';
    return matchQ && matchStatus;
  });

  // Hero 环与百分比（概览条展开时完整播放 drawSVG / 数字滚动 / 100% 迸发 / sheen）
  const ringP = useRef<SVGPathElement>(null);
  const pctEl = useRef<HTMLSpanElement>(null);
  const burstEl = useRef<HTMLElement>(null);
  const sheen = useRef<HTMLElement>(null);
  const wasHeroOpen = useRef(false);
  const prevRun = useRef(0);
  useGSAP(
    () => {
      if (!heroOpen) {
        wasHeroOpen.current = false;
        prevRun.current = totalRun;
        return;
      }
      const expanded = !wasHeroOpen.current;
      wasHeroOpen.current = true;
      const mode = qMode();
      if (mode === 'static') {
        if (ringP.current) gsap.set(ringP.current, { drawSVG: `0% ${pct}%` });
        if (pctEl.current) pctEl.current.textContent = String(pct);
        prevRun.current = totalRun;
        return;
      }
      if (expanded) {
        if (ringP.current) gsap.set(ringP.current, { drawSVG: '0%' });
        if (pctEl.current) pctEl.current.textContent = '0';
        gsap.to(ringP.current, { drawSVG: `0% ${pct}%`, duration: 1.3, ease: 'power2.inOut', overwrite: 'auto' });
        const o = { v: 0 };
        gsap.to(o, {
          v: pct,
          duration: 1,
          ease: 'power2.out',
          onUpdate: () => {
            if (pctEl.current) pctEl.current.textContent = String(Math.round(o.v));
          },
        });
        if (mode === 'full' && sheen.current)
          gsap.fromTo(sheen.current, { x: '-160%' }, { x: '520%', duration: 1.3, ease: 'power2.inOut' });
        if (pct === 100 && totalIns && burstEl.current)
          gsap.fromTo(
            burstEl.current,
            { scale: 1, autoAlpha: 0.8 },
            { scale: 1.4, autoAlpha: 0, duration: 0.9, ease: 'power2.out', delay: 0.9 },
          );
      } else {
        gsap.to(ringP.current, { drawSVG: `0% ${pct}%`, duration: 0.9, ease: 'power2.inOut', overwrite: 'auto' });
        const o = { v: Number(pctEl.current?.textContent) || 0 };
        gsap.to(o, {
          v: pct,
          duration: 0.9,
          ease: 'power2.out',
          onUpdate: () => {
            if (pctEl.current) pctEl.current.textContent = String(Math.round(o.v));
          },
        });
        if (pct === 100 && totalIns && burstEl.current)
          gsap.fromTo(burstEl.current, { scale: 1, autoAlpha: 0.8 }, { scale: 1.4, autoAlpha: 0, duration: 0.9, ease: 'power2.out' });
        if (totalRun > prevRun.current && mode === 'full' && sheen.current)
          gsap.fromTo(sheen.current, { x: '-160%' }, { x: '520%', duration: 1.3, ease: 'power2.inOut' });
      }
      prevRun.current = totalRun;
    },
    { dependencies: [heroOpen, pct, totalRun, totalIns], scope: root, revertOnUpdate: false },
  );

  const { list: envGhostList, release } = useGhostList(envRows, (e) => e.id, envsLoaded);
  useFlipOnChange(grid, envGhostList.map((g) => g.key + (g.leaving ? '~' : '')).join(','));

  const pillOk = kernel?.found;
  const major = kernel?.version?.split('.')[0];

  // ── 首次使用引导（只读状态，不新增轮询）──
  // 浏览器内核 / CLI 任一未就绪时显示紧凑条；全部就绪时不渲染（不占位）。
  // MCP 没有可查状态，作为「接入 AI Agent」入口与未就绪提示同条展示，最多 2 项。
  const onboard: { key: string; text: string; link: string; linkText: string }[] = [];
  if (kernel === null ? envsLoaded : !kernel.found) {
    onboard.push({
      key: 'kernel',
      text: kernel ? '未找到 Google Chrome 内核' : '浏览器内核状态不可用',
      link: '/settings',
      linkText: '去设置',
    });
  }
  if (cliTool && (!cliTool.upToDate || !cliTool.installSupported)) {
    onboard.push({
      key: 'cli',
      text: !cliTool.installSupported
        ? 'CLI 需手动加入 PATH'
        : cliTool.installedPath
          ? 'CLI 版本不一致'
          : 'CLI 未安装',
      link: '/access',
      linkText: '去接入',
    });
  }
  if (onboard.length > 0 && onboard.length < 2) {
    onboard.push({ key: 'mcp', text: '接入 AI Agent', link: '/access', linkText: '复制 MCP 配置' });
  }

  return (
    <div ref={root} className={`mx-auto max-w-[1060px] ${connected ? '' : 'workspace-offline'}`}>
      <PageHeader
        title="工作台"
        sub={`${envs.length} 个环境 · ${totalRun} 个运行中实例${bad ? ` · ${bad} 个异常` : ''}`}
        right={
          <div className="ws-status">
            <span className={`pill ${connected ? 'ok' : 'err'}`} title={connected ? '后端连接正常' : '与后端失联'}>
              <i />
              {connected ? '已连接后端' : '与后端失联（数据可能过期）'}
            </span>
            <span className="ws-refresh mono">{lastAgo === null ? '尚未刷新' : `最后刷新 ${lastAgo}s 前`}</span>
            {kernel && (
              <span className={`pill ${pillOk ? 'ok' : 'err'}`}>
                <i />
                {pillOk ? `Chrome${major ? ` ${major}` : ''} · 就绪` : '未找到 Google Chrome'}
              </span>
            )}
          </div>
        }
      />

      {!connected && (
        <div className="offline-banner" role="status">
          与后端失联，显示的数据可能已过期；恢复连接后会自动刷新。
        </div>
      )}

      {onboard.length > 0 && (
        <div className="onboard-bar rv" role="status">
          {onboard.map((o) => (
            <span key={o.key} className="onboard-item">
              <i className="onboard-dot" aria-hidden />
              {o.text}
              <Link to={o.link} className="onboard-link">
                {o.linkText}
              </Link>
            </span>
          ))}
        </div>
      )}

      <div className="ws-toolbar rv">
        <Seg<WsView>
          value={view}
          onChange={changeView}
          options={[
            ['env', '按环境'],
            ['all', '全部实例'],
          ]}
        />
        <div className="ws-filter">
          <input
            className={`${inputCls} ws-search`}
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder={view === 'env' ? '搜索环境名称' : '搜索环境名或实例名'}
            aria-label="搜索"
          />
          <Seg<StatusFilter>
            value={statusFilter}
            onChange={setStatusFilter}
            options={[
              ['all', '全部'],
              ['running', '运行中'],
              ['error', '异常'],
            ]}
          />
        </div>
        <div className="ws-actions">
          <button type="button" className={btnGhostSm} onClick={() => setFeedOpen(true)}>
            事件
          </button>
          <button type="button" className={`${btnPrimary} btn-lg`} onClick={() => setCreating(true)}>
            <Icon name="plus" /> 新建环境
          </button>
        </div>
      </div>

      <div className="ws-overview-row rv">
        <button
          type="button"
          className={`hero-summary ${heroOpen ? 'open' : ''}`}
          aria-expanded={heroOpen}
          onClick={() => setHeroOpen((v) => !v)}
        >
          <span className="hero-summary-text">
            运行 <b>{totalRun}</b> 个实例 / 异常 <b className={bad ? 'coral' : ''}>{bad}</b>
          </span>
          <span className="hero-summary-act">{heroOpen ? '收起概览' : '展开概览'} ▾</span>
        </button>
        {envs.length > 0 && (
          <button type="button" className="deck-toggle" aria-expanded={deckOpen} onClick={() => setDeckOpen((v) => !v)}>
            {deckOpen ? '收起环境卡片叠' : '展开环境卡片叠'}
          </button>
        )}
      </div>

      <div className={heroOpen ? 'ws-hero' : 'ws-hero hidden'}>
        <div className="hero">
          <i className="hero-sheen" ref={sheen} />
          <div className="relative z-[2]">
            <p className="eyebrow">运行概览</p>
            <div className="odo-row">
              <Odometer value={heroOpen ? totalRun : 0} />
              <span className="odo-sep">/</span>
              <Odometer value={heroOpen ? totalIns : 0} className="dim" />
            </div>
            <p className="hero-sub">{bad ? `⚠ ${bad} 个实例异常，请检查` : totalRun ? `${totalRun} 个实例在线，CDP 端口已就绪` : '暂无运行中的实例'}</p>
            <div className="hero-chips">
              <span>
                环境 <b>{envs.length}</b>
              </span>
              <span>
                接入地址 <b>127.0.0.1:17890</b>
              </span>
            </div>
          </div>
          <div className="hero-ring relative z-[2]">
            <svg viewBox="0 0 128 128">
              <path className="t" d="M64 10a54 54 0 1 1 0 108a54 54 0 1 1 0-108" />
              <path className="p" ref={ringP} d="M64 10a54 54 0 1 1 0 108a54 54 0 1 1 0-108" />
            </svg>
            <i className="ring-burst" ref={burstEl} />
            <div className="ring-pct">
              <span>
                <span ref={pctEl}>0</span>
                <small>%</small>
              </span>
            </div>
          </div>
        </div>
      </div>

      {deckOpen && envs.length > 0 && (
        <div className="deck-panel-wrap">
          <Deck envs={envs} />
        </div>
      )}

      {view === 'env' ? (
        envsLoading && envs.length === 0 ? (
          <p className="py-20 text-center text-xs text-ink-3">加载中…</p>
        ) : envs.length === 0 ? (
          <EmptyState
            title="还没有环境"
            desc="创建你的第一个 Chrome 环境。环境可携带 hosts 配置源，实现实例级域名映射。"
            action={
              <button type="button" className={btnPrimary} onClick={() => setCreating(true)}>
                <Icon name="plus" /> 新建环境
              </button>
            }
          />
        ) : envRows.length === 0 ? (
          <EmptyState title="没有匹配的环境" desc="换个关键词或状态过滤试试。" />
        ) : (
          <ul className="env-grid" ref={grid}>
            {envGhostList.map((g) => (
              <EnvSummary
                key={g.key}
                env={g.item}
                instances={instancesByEnv[g.key] ?? []}
                loaded={g.key in instancesByEnv}
                busy={busy.has(g.key)}
                onLaunch={launch}
                onDelete={(e) => remove(e.id, e.name, e.runningInstances)}
                onOpenDetail={(id) => navigate(`/environments/${id}`)}
                leaving={g.leaving}
                enter={g.enter}
                onLeaveDone={() => release(g.key)}
              />
            ))}
          </ul>
        )
      ) : filteredAllRows.length === 0 ? (
        allRows.length === 0 ? (
          <EmptyState title="暂无实例" desc="在「按环境」视图里点击「启动实例」后，这里会跨环境平铺显示。" />
        ) : (
          <EmptyState title="没有匹配的实例" desc="换个关键词或状态过滤试试。" />
        )
      ) : (
        <ul className="all-ins-list">
          {filteredAllRows.map(({ env, ins, displayName }) => (
            <li key={ins.id} className="row-in">
              <InstanceRow
                ins={ins}
                displayName={displayName}
                envName={env.name}
                busy={busy.has(ins.id)}
                onRun={run}
                onOpenDetail={(i) => navigate(`/instances/${i.id}`)}
              />
            </li>
          ))}
        </ul>
      )}

      {feedOpen && <EventDrawer onClose={() => setFeedOpen(false)} />}

      <Modal open={creating} title="新建环境" onClose={() => setCreating(false)}>
        {/* 包 form：名称框按 Enter 即可提交（隐式提交），与鼠标点「创建」等价 */}
        <form
          onSubmit={(e) => {
            e.preventDefault();
            if (!form.name.trim() || submitting) return;
            void submit();
          }}
        >
          <Field label="名称">
            <input
              className={inputCls}
              value={form.name}
              onChange={(e) => {
                autoFilledName.current = '';
                setForm({ ...form, name: e.target.value });
              }}
              placeholder="例如：预发环境"
              autoFocus
            />
          </Field>
          <Field
            label="环境颜色"
            hint="不选则创建后按环境自动派生（创建前不预览具体色号，避免与创建后不一致）；选中色块即预览，新启动的实例按此色上主题/头像/色标"
          >
            {/* 自动项走中性占位：环境 id 创建时才生成，用名称冒充 id 算出的预览色和创建后必然不同 */}
            <EnvColorPicker id="new-env" name={form.name} value={form.color} onChange={(color) => setForm({ ...form, color })} neutralAutoPreview />
          </Field>
          <Field label="hosts 来源">
            <Seg<HostsSourceType>
              value={form.hostsType}
              onChange={(hostsType) => setForm({ ...form, hostsType })}
              options={[
                ['local', '本地文本'],
                ['remote', '远程 URL'],
              ]}
            />
          </Field>
          {form.hostsType === 'local' ? (
            <Field
              label="hosts 文本（可选）"
              hint="支持 hosts 文本或 JSON 包装（content / hosts / list / data）。hosts 文本每行「IP 域名…」，# 注释；创建时解析一次校验（全无效 → 拒绝）；实例启动时与系统 hosts 合并注入"
            >
              <textarea
                className={`${inputCls} h-28 resize-y font-mono text-xs`}
                value={form.hostsLocalText}
                onChange={(e) => setForm({ ...form, hostsLocalText: e.target.value })}
                placeholder={'192.0.2.1  api.example.com\n192.0.2.2  web.example.com'}
                spellCheck={false}
              />
            </Field>
          ) : (
            <Field
              label="hosts 配置源 URL（可选）"
              hint="返回 hosts 文本或 JSON 包装的 http(s) URL；创建时拉一次校验，实例启动时现拉最新配置并注入。query 含 name / env 时自动预填环境名称"
            >
              <input
                className={inputCls}
                value={form.hostsSourceUrl}
                onChange={(e) => {
                  const url = e.target.value;
                  const suggested = suggestedEnvNameFromUrl(url);
                  setForm((prev) => {
                    // 不覆盖用户已填值：仅当名称为空，或仍为上次自动预填的值
                    if (!suggested || (prev.name !== '' && prev.name !== autoFilledName.current)) {
                      return { ...prev, hostsSourceUrl: url };
                    }
                    autoFilledName.current = suggested;
                    return { ...prev, hostsSourceUrl: url, name: suggested };
                  });
                }}
                placeholder="https://example.com/hosts?env=qa"
              />
            </Field>
          )}
          <div className="mf">
            <button type="button" className={btnGhost} onClick={() => setCreating(false)}>
              取消
            </button>
            <button type="submit" className={btnPrimary} disabled={!form.name.trim() || submitting}>
              {submitting ? '创建中…' : '创建'}
            </button>
          </div>
        </form>
      </Modal>
    </div>
  );
}
