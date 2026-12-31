import { useEffect, useRef, useState, type RefObject } from 'react';
import { Link, useLocation, useNavigate } from 'react-router-dom';
import { api, errorText, RequestError } from '../api/client';
import type { EnvironmentSummary, HostsSourceType } from '../api/types';
import { getLastEnvFetchAt, useStore } from '../store';
import { useFeed, type FeedItem } from '../feed';
import { deleteEnv } from '../lib/deleteEnv';
import { confirm } from '../components/confirm';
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
  ModalShell,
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

/** 相对时间：刚刚 / N 秒前 / N 分钟前（降低刷新频率后也不会显示得跳变） */
function formatAgo(seconds: number): string {
  if (seconds < 5) return '刚刚';
  if (seconds < 60) return `${seconds} 秒前`;
  return `${Math.floor(seconds / 60)} 分钟前`;
}

type HostsMode = 'none' | 'local' | 'remote';
interface CreateForm {
  name: string;
  hostsMode: HostsMode;
  hostsSourceUrl: string;
  hostsLocalText: string;
  color: string | null;
}
const EMPTY_CREATE_FORM: CreateForm = {
  name: '',
  hostsMode: 'none',
  hostsSourceUrl: '',
  hostsLocalText: '',
  color: null,
};
interface FormError {
  where: 'hosts' | 'form';
  text: string;
  detail?: string;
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
      <p className="eyebrow text-ink-2">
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
            <div className="dk-name" title={e.name}>
              {e.name}
            </div>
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
      <time className="text-xs text-ink-2">{f.t}</time>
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

/* ───────────── 运行概览（可选展示面板，保留 Hero 环与里程表动效） ───────────── */

function OverviewPanel({
  totalRun,
  totalIns,
  envCount,
  bad,
}: {
  totalRun: number;
  totalIns: number;
  envCount: number;
  bad: number;
}) {
  const scope = useRef<HTMLDivElement>(null);
  const ringP = useRef<SVGPathElement>(null);
  const pctEl = useRef<HTMLSpanElement>(null);
  const burstEl = useRef<HTMLElement>(null);
  const sheen = useRef<HTMLElement>(null);
  const first = useRef(true);
  const pct = totalIns ? Math.round((totalRun / totalIns) * 100) : 0;

  useGSAP(
    () => {
      const mode = qMode();
      if (mode === 'static') {
        if (ringP.current) gsap.set(ringP.current, { drawSVG: `0% ${pct}%` });
        if (pctEl.current) pctEl.current.textContent = String(pct);
        first.current = false;
        return;
      }
      if (first.current) {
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
      }
      first.current = false;
    },
    { dependencies: [pct, totalIns], scope, revertOnUpdate: false },
  );

  const runDigits = Math.max(1, String(totalRun).length);
  const totalDigits = Math.max(1, String(totalIns).length);
  return (
    <div ref={scope} className="hero">
      <i className="hero-sheen" ref={sheen} />
      <div className="relative z-[2]">
        <p className="eyebrow">运行概览</p>
        <div className="odo-row flex-wrap">
          <span className="text-xs font-bold" style={{ opacity: 0.8 }}>
            运行中
          </span>
          <Odometer value={totalRun} digits={runDigits} />
          <span className="odo-sep">/</span>
          <span className="text-xs font-bold" style={{ opacity: 0.8 }}>
            全部
          </span>
          <Odometer value={totalIns} digits={totalDigits} className="dim" />
        </div>
        <p className="hero-sub">
          {bad ? `⚠ ${bad} 个实例异常，请检查` : totalRun ? `${totalRun} 个实例在线，CDP 端口已就绪` : '暂无运行中的实例'}
        </p>
        <div className="hero-chips">
          <span>
            环境 <b>{envCount}</b>
          </span>
          {bad > 0 && (
            <span>
              异常 <b>{bad}</b>
            </span>
          )}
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
  );
}

function EventDrawer({ onClose, returnFocusRef }: { onClose: () => void; returnFocusRef?: RefObject<HTMLButtonElement> }) {
  const panel = useRef<HTMLDivElement>(null);
  const closeBtn = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const prev = document.activeElement as HTMLElement | null;
    closeBtn.current?.focus();
    return () => {
      const target = returnFocusRef?.current ?? prev;
      if (target && typeof target.focus === 'function') target.focus();
    };
  }, [returnFocusRef]);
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
      <aside
        ref={panel}
        className="drawer"
        role="dialog"
        aria-modal="true"
        aria-label="事件抽屉"
        onClick={(e) => e.stopPropagation()}
      >
        <header className="drawer-h">
          <div>
            <p className="eyebrow text-ink-2">事件抽屉</p>
            <h2 className="text-sm font-medium text-ink">实时事件</h2>
          </div>
          <button ref={closeBtn} type="button" className={btnGhostSm} onClick={onClose}>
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
  const [viewMenuOpen, setViewMenuOpen] = useState(false);
  const viewMenuRef = useRef<HTMLDivElement>(null);
  const [feedOpen, setFeedOpen] = useState(false);
  const feedBtnRef = useRef<HTMLButtonElement>(null);
  const [creating, setCreating] = useState(false);
  const nameInputRef = useRef<HTMLInputElement>(null);
  const [form, setForm] = useState<CreateForm>(EMPTY_CREATE_FORM);
  const [formError, setFormError] = useState<FormError | null>(null);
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

  // 降低刷新频率：正常连接时不必每秒重渲染，时间文案按「刚刚 / N 秒前 / N 分钟前」跳
  useEffect(() => {
    const t = setInterval(() => setTick((n) => n + 1), 5000);
    return () => clearInterval(t);
  }, []);

  // URL `?view=all` ↔ 视图切换（旧 /instances 重定向入口也走这里）
  useEffect(() => {
    setView(searchView);
  }, [searchView]);

  // 侧栏欢迎卡「新建环境」：跳回工作台并直接打开发起弹窗
  useEffect(() => {
    const st = location.state as { createEnv?: boolean } | null;
    if (!st?.createEnv) return;
    setCreating(true);
    navigate('/', { replace: true, state: null });
  }, [location.state, navigate]);

  // 弹窗打开后可靠聚焦名称输入（入场动画/挂载时序会吃掉 autoFocus）
  useEffect(() => {
    if (!creating) return;
    const tryFocus = () => {
      const el = nameInputRef.current;
      if (!el || document.activeElement === el) return;
      const active = document.activeElement;
      if (active instanceof HTMLElement && active !== document.body && el.closest('.panel')?.contains(active)) return;
      el.focus({ preventScroll: true });
      el.select();
    };
    const raf = requestAnimationFrame(tryFocus);
    const timers = [window.setTimeout(tryFocus, 60), window.setTimeout(tryFocus, 240), window.setTimeout(tryFocus, 520)];
    return () => {
      cancelAnimationFrame(raf);
      timers.forEach((t) => clearTimeout(t));
    };
  }, [creating]);

  // 视图菜单点外部 / Esc 关闭；全部实例视图不保留卡片叠入口
  useEffect(() => {
    if (!viewMenuOpen) return;
    const onDown = (e: PointerEvent) => {
      if (!viewMenuRef.current?.contains(e.target as Node)) setViewMenuOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setViewMenuOpen(false);
    };
    document.addEventListener('pointerdown', onDown, true);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('pointerdown', onDown, true);
      document.removeEventListener('keydown', onKey);
    };
  }, [viewMenuOpen]);

  useEffect(() => {
    if (view !== 'env' || envs.length === 0) {
      setDeckOpen(false);
      if (view !== 'env') setViewMenuOpen(false);
    }
    if (envs.length === 0) setHeroOpen(false);
  }, [view, envs.length]);

  // 概览 / 卡片叠模态的 Escape 关闭（统一弹层语义与焦点归还由 ModalShell 负责时仍可用）
  useEffect(() => {
    if (!heroOpen && !deckOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        setHeroOpen(false);
        setDeckOpen(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [heroOpen, deckOpen]);

  const changeView = (next: WsView) => {
    setView(next);
    navigate(next === 'all' ? '/?view=all' : '/', { replace: true });
  };

  const submit = async () => {
    if (!form.name.trim() || submitting) return;
    setSubmitting(true);
    setFormError(null);
    try {
      const payload = {
        name: form.name,
        color: form.color,
        // 不含 hosts 时不发送 hosts 字段：后端按 None 处理，不触发空源校验
        ...(form.hostsMode === 'none'
          ? {}
          : form.hostsMode === 'local'
            ? { hostsSourceType: 'local' as HostsSourceType, hostsLocalText: form.hostsLocalText || null, hostsSourceUrl: null }
            : { hostsSourceType: 'remote' as HostsSourceType, hostsSourceUrl: form.hostsSourceUrl || null, hostsLocalText: null }),
      };
      await api.createEnvironment(payload);
      setCreating(false);
      setForm(EMPTY_CREATE_FORM);
      setFormError(null);
      autoFilledName.current = '';
      showToast('ok', '环境已创建');
      fetchEnvs();
    } catch (e) {
      const message = errorText(e);
      const code = e instanceof RequestError ? e.code : '';
      const hostsError =
        form.hostsMode !== 'none' && ['HOSTS_SOURCE_INVALID', 'HOSTS_FETCH_FAILED', 'HOSTS_EMPTY'].includes(code);
      const detail = e instanceof RequestError && e.message && e.message !== message ? e.message : undefined;
      setFormError({ where: hostsError ? 'hosts' : 'form', text: message, detail });
      if (!hostsError) showToast('err', message);
    } finally {
      setSubmitting(false);
    }
  };

  const remove = async (id: string, name: string, running: number) => {
    // 计数用后端 list_summary 的 runningInstances（已含 starting）；执行体无条件 stop-all
    const confirmed = await confirm({
      title: `删除环境「${name}」`,
      message: [
        ...(running > 0 ? [`该环境有 ${running} 个运行中实例，删除前将自动停止它们。`] : []),
        '登录快照与全部实例数据将被清除，不可恢复。',
      ],
      confirmText: running > 0 ? '停止并删除环境' : '删除环境',
    });
    if (!confirmed) return;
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
  const stopped = Math.max(0, totalIns - totalRun - bad);
  const hasEnvs = envs.length > 0;

  // ── 连接诚实度（只读展示） ──
  const connected = !envsFetchFailed && !instancesFetchFailed;
  const lastFetchAt = getLastEnvFetchAt();
  const lastAgo = lastFetchAt ? Math.max(0, Math.floor((Date.now() - lastFetchAt) / 1000)) : null;
  const refreshText = lastAgo === null ? '尚未刷新' : `最后刷新 ${formatAgo(lastAgo)}`;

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

  // 状态筛选计数：按当前视图统计，让筛选后的空态更可预期
  const envErrorCount = envs.filter((e) =>
    (instancesByEnv[e.id] ?? []).some((i) => i.status === 'error' || i.status === 'crashed'),
  ).length;
  const envRunningCount = envs.filter((e) => e.runningInstances > 0).length;
  const allRunningCount = allRows.filter((r) => r.ins.status === 'running').length;
  const allErrorCount = allRows.filter((r) => r.ins.status === 'error' || r.ins.status === 'crashed').length;
  const statusCounts =
    view === 'env'
      ? { all: envs.length, running: envRunningCount, error: envErrorCount }
      : { all: allRows.length, running: allRunningCount, error: allErrorCount };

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
        sub={hasEnvs ? `${totalRun} 运行中 · ${stopped} 已停止 · ${bad} 异常` : undefined}
        right={
          <div className="flex flex-col items-end gap-2 max-[900px]:gap-1.5">
            <div className="ws-status">
              <span className={`pill ${connected ? 'ok' : 'err'}`} title={connected ? '后端连接正常' : '与后端失联'}>
                <i />
                {connected ? '已连接后端' : '与后端失联（数据可能过期）'}
              </span>
              <span className="ws-refresh mono text-ink-2 max-[900px]:hidden">{refreshText}</span>
              {kernel && (
                <span className={`pill max-[900px]:hidden ${pillOk ? 'ok' : 'err'}`}>
                  <i />
                  {pillOk ? `Chrome${major ? ` ${major}` : ''} · 就绪` : '未找到 Google Chrome'}
                </span>
              )}
            </div>
            <div className="flex items-center gap-2">
              {hasEnvs && (
                <>
                  <div className="relative" ref={viewMenuRef}>
                    <button
                      type="button"
                      className={btnGhostSm}
                      aria-haspopup="menu"
                      aria-expanded={viewMenuOpen}
                      onClick={() => setViewMenuOpen((v) => !v)}
                    >
                      视图
                      <span
                        aria-hidden
                        style={{
                          display: 'inline-block',
                          transition: 'transform 0.2s',
                          transform: viewMenuOpen ? 'rotate(180deg)' : undefined,
                        }}
                      >
                        ▾
                      </span>
                    </button>
                    {viewMenuOpen && (
                      <div
                        role="menu"
                        aria-label="视图"
                        className="absolute right-0 top-full z-40 mt-1.5 min-w-[190px] rounded-[14px] p-1.5"
                        style={{
                          background: 'var(--glass-solid)',
                          boxShadow: 'inset 0 0 0 1px var(--line), 0 18px 40px -14px rgb(var(--ink) / 0.32)',
                        }}
                      >
                        <button
                          type="button"
                          role="menuitemcheckbox"
                          aria-checked={heroOpen}
                          className="om-item flex w-full items-center justify-between gap-3"
                          onClick={() => {
                            setViewMenuOpen(false);
                            setHeroOpen(true);
                          }}
                        >
                          <span>运行概览</span>
                          {heroOpen && <span aria-hidden>✓</span>}
                        </button>
                        {view === 'env' && envs.length > 0 && (
                          <button
                            type="button"
                            role="menuitemcheckbox"
                            aria-checked={deckOpen}
                            className="om-item flex w-full items-center justify-between gap-3"
                            onClick={() => {
                              setViewMenuOpen(false);
                              setDeckOpen(true);
                            }}
                          >
                            <span>卡片叠（演示模式）</span>
                            {deckOpen && <span aria-hidden>✓</span>}
                          </button>
                        )}
                      </div>
                    )}
                  </div>
                  <button
                    ref={feedBtnRef}
                    type="button"
                    className={btnGhostSm}
                    title="查看实时事件"
                    onClick={() => setFeedOpen(true)}
                  >
                    事件
                  </button>
                </>
              )}
              <button type="button" className={`${btnPrimary} btn-lg`} onClick={() => setCreating(true)}>
                <Icon name="plus" /> 新建环境
              </button>
            </div>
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

      {hasEnvs && (
        <div className="ws-toolbar rv">
          <Seg<WsView>
            value={view}
            onChange={changeView}
            options={[
              ['env', `按环境 ${envs.length}`],
              ['all', `全部实例 ${allRows.length}`],
            ]}
          />
          <div className="ws-filter">
            <input
              className={`${inputCls} ws-search min-w-0 max-[900px]:max-w-[140px]`}
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder={view === 'env' ? '搜索环境名称' : '搜索环境名或实例名'}
              aria-label="搜索"
            />
            <Seg<StatusFilter>
              value={statusFilter}
              onChange={setStatusFilter}
              options={[
                ['all', `全部 ${statusCounts.all}`],
                ['running', `运行中 ${statusCounts.running}`],
                ['error', `异常 ${statusCounts.error}`],
              ]}
            />
          </div>
        </div>
      )}

      {view === 'env' ? (
        envs.length === 0 && !envsLoaded && !envsFetchFailed ? (
          <div className="env-grid" aria-busy="true" aria-label="正在加载环境">
            {[0, 1].map((i) => (
              <div
                key={i}
                className="animate-pulse rounded-[24px] p-4"
                style={{ background: 'var(--glass-2)', boxShadow: 'inset 0 0 0 1px var(--line)' }}
              >
                <div className="flex items-center gap-3">
                  <div className="h-11 w-11 rounded-[14px] bg-surface-inset" />
                  <div className="flex-1 space-y-2">
                    <div className="h-3.5 w-1/3 rounded bg-surface-inset" />
                    <div className="h-3 w-1/4 rounded bg-surface-inset" />
                  </div>
                </div>
                <div className="mt-4 h-8 rounded-xl bg-surface-inset" />
                <div className="mt-3 h-7 w-28 rounded-full bg-surface-inset" />
              </div>
            ))}
          </div>
        ) : envs.length === 0 && envsFetchFailed ? (
          <EmptyState title="暂时读不到环境" desc="与本地服务失联，恢复连接后会自动刷新。" />
        ) : envs.length === 0 ? (
          <div className="empty rv">
            <b>还没有环境</b>
            <p className="mt-2 max-w-md text-sm leading-6 text-ink-2">
              环境是一套隔离的浏览器配置，用来区分不同的登录态、hosts 映射和代理规则；一个环境可以启动多个互不干扰的 Chrome 实例。
            </p>
            <p className="mt-2 max-w-md text-xs leading-5 text-ink-2">
              需要按域名改 hosts？创建后可在环境详情里随时添加。
            </p>
            <div className="mt-5 flex flex-col items-center gap-2">
              <button type="button" className={btnPrimary} onClick={() => setCreating(true)}>
                <Icon name="plus" /> 新建环境
              </button>
              <span className="text-xs text-ink-2">1 新建环境 → 2 启动实例</span>
            </div>
          </div>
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
          <EmptyState title="暂无实例" desc="在「按环境」视图里点击「启动新实例」后，这里会跨环境平铺显示。" />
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

      {feedOpen && <EventDrawer onClose={() => setFeedOpen(false)} returnFocusRef={feedBtnRef} />}

      <ModalShell open={heroOpen} onBackdrop={() => setHeroOpen(false)} width="min(620px, 100%)">
        <div className="mb-3 flex items-start justify-between gap-3">
          <div>
            <p className="eyebrow text-ink-2">运行概览</p>
            <h2>
              运行中 {totalRun} / 全部 {totalIns}
            </h2>
          </div>
          <button type="button" className={btnGhostSm} onClick={() => setHeroOpen(false)}>
            关闭
          </button>
        </div>
        <OverviewPanel totalRun={totalRun} totalIns={totalIns} envCount={envs.length} bad={bad} />
      </ModalShell>

      <ModalShell
        open={deckOpen && view === 'env' && envs.length > 0}
        onBackdrop={() => setDeckOpen(false)}
        width="min(560px, 100%)"
      >
        <div className="mb-3 flex items-center justify-between gap-3">
          <div>
            <p className="eyebrow text-ink-2">演示模式</p>
            <h2>环境卡片叠</h2>
          </div>
          <button type="button" className={btnGhostSm} onClick={() => setDeckOpen(false)}>
            关闭
          </button>
        </div>
        <Deck envs={envs} />
      </ModalShell>

      <Modal
        open={creating}
        title="新建环境"
        onClose={() => {
          setCreating(false);
          setFormError(null);
        }}
      >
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
              ref={nameInputRef}
              name="env-name"
              className={inputCls}
              value={form.name}
              onChange={(e) => {
                autoFilledName.current = '';
                setForm({ ...form, name: e.target.value });
                if (formError?.where === 'form') setFormError(null);
              }}
              placeholder="例如：预发环境"
            />
          </Field>

          <Field label="hosts（可选）">
            <span className="mb-1.5 block text-xs leading-5 text-ink-2">
              可选。粘贴 hosts 内容，或填写远程地址在启动时拉取；保存前会先校验一次。
            </span>
            <Seg<HostsMode>
              value={form.hostsMode}
              onChange={(hostsMode) => {
                setForm({ ...form, hostsMode });
                setFormError(null);
              }}
              options={[
                ['none', '暂不配置'],
                ['local', '本地文本'],
                ['remote', '远程 URL'],
              ]}
            />
            {form.hostsMode === 'local' && (
              <textarea
                className={`${inputCls} mt-2 h-28 resize-y font-mono text-xs`}
                value={form.hostsLocalText}
                onChange={(e) => {
                  setForm({ ...form, hostsLocalText: e.target.value });
                  setFormError(null);
                }}
                placeholder={'192.0.2.1  api.example.com\n192.0.2.2  web.example.com'}
                spellCheck={false}
                aria-label="hosts 文本"
              />
            )}
            {form.hostsMode === 'remote' && (
              <input
                className={`${inputCls} mt-2`}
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
                  setFormError(null);
                }}
                placeholder="https://example.com/hosts?env=qa"
                aria-label="hosts 配置源 URL"
              />
            )}
            {form.hostsMode !== 'none' && (
              <span className="mt-1.5 block text-xs leading-4 text-ink-2">
                127.0.0.1 / ::1 / 0.0.0.0 等回环或系统地址会被过滤，不会生效。
              </span>
            )}
            {formError?.where === 'hosts' && (
              <div
                className="mt-2 rounded-xl px-3 py-2 text-xs"
                role="alert"
                style={{ background: 'rgb(var(--coral) / 0.12)', color: 'rgb(var(--coral))' }}
              >
                <p className="line-clamp-2" style={{ color: 'inherit' }}>
                  {formError.text}
                </p>
                {formError.detail && (
                  <details className="mt-1">
                    <summary className="cursor-pointer text-xs font-semibold" style={{ color: 'rgb(var(--ink-2))' }}>
                      展开详情
                    </summary>
                    <p className="mt-1 whitespace-pre-wrap text-xs" style={{ color: 'rgb(var(--ink-2))' }}>
                      {formError.detail}
                    </p>
                  </details>
                )}
              </div>
            )}
            <details className="mt-2 text-xs text-ink-2">
              <summary className="cursor-pointer select-none">? 支持的 hosts 格式</summary>
              <p className="mt-1 leading-5">
                hosts 文本每行「IP 域名…」，# 开头为注释；也支持 JSON 包装（content / hosts / list / data）。远程地址的 query 含 name / env
                时会在填写 URL 后自动预填环境名称。
              </p>
            </details>
          </Field>

          <Field label="颜色（可选）">
            <span className="mb-1.5 block text-xs leading-5 text-ink-2">不选就自动分配；选中的颜色会用于浏览器窗口和环境标识。</span>
            {/* 自动项走中性占位：环境 id 创建时才生成，用名称冒充 id 算出的预览色和创建后必然不同 */}
            <EnvColorPicker
              id="new-env"
              name={form.name}
              value={form.color}
              onChange={(color) => setForm({ ...form, color })}
              neutralAutoPreview
            />
          </Field>

          {formError?.where === 'form' && (
            <div
              className="mt-1 rounded-xl px-3 py-2 text-xs"
              role="alert"
              style={{ background: 'rgb(var(--coral) / 0.12)', color: 'rgb(var(--coral))' }}
            >
              <p className="line-clamp-2" style={{ color: 'inherit' }}>
                {formError.text}
              </p>
              {formError.detail && (
                <details className="mt-1">
                  <summary className="cursor-pointer text-xs font-semibold" style={{ color: 'rgb(var(--ink-2))' }}>
                    展开详情
                  </summary>
                  <p className="mt-1 whitespace-pre-wrap text-xs" style={{ color: 'rgb(var(--ink-2))' }}>
                    {formError.detail}
                  </p>
                </details>
              )}
            </div>
          )}

          <div className="mf">
            {!form.name.trim() && <span className="mr-auto self-center text-xs text-ink-2">先填写名称</span>}
            <button
              type="button"
              className={btnGhost}
              onClick={() => {
                setCreating(false);
                setFormError(null);
              }}
            >
              取消
            </button>
            <button
              type="submit"
              className={btnPrimary}
              disabled={!form.name.trim() || submitting}
              title={!form.name.trim() ? '先填写名称' : undefined}
            >
              {submitting ? '创建中…' : '创建'}
            </button>
          </div>
        </form>
      </Modal>
    </div>
  );
}
