import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent as RKeyboardEvent,
  type MouseEvent as RMouseEvent,
} from 'react';
import { useNavigate } from 'react-router-dom';
import type { EnvironmentSummary, Instance } from '../api/types';
import { useInstanceActions, type InstanceAction } from '../hooks/useInstanceActions';
import { envColorLabel, envGradient, envInitial, hostsBadge } from '../lib/envColor';
import { instanceDisplayName } from '../lib/instanceName';
import { InstanceRow } from './InstanceRow';
import { OverflowMenu } from './OverflowMenu';
import { Icon, btnGhostSm, btnMint, inputCls } from './ui';
import { Flip, gsap, useGSAP } from '../motion/gsap';
import { AMB, qMode } from '../motion/quality';
import { enterDelay, useFlipOnChange, useGhostList, useTilt, type GhostItem } from '../motion/hooks';
import { markLaunch, setPendingFlip } from '../motion/launch';

const INTERACTIVE = 'button, a, input, textarea, select, form, [role="menu"], .ins-row';

/** 幽灵实例行：入场 pop / 退场折叠消失，配合列表 Flip 位移 */
function InstanceRowGhost({
  ins,
  displayName,
  busy,
  enter,
  leaving,
  onRun,
  onOpenDetail,
  onGone,
}: {
  ins: Instance;
  displayName: string;
  busy: boolean;
  enter: GhostItem<Instance>['enter'];
  leaving: boolean;
  onRun: (ins: Instance, action: InstanceAction) => void;
  onOpenDetail: (ins: Instance) => void;
  onGone: () => void;
}) {
  const ref = useRef<HTMLLIElement>(null);
  useGSAP(
    () => {
      const el = ref.current;
      if (!el || qMode() === 'static') return;
      if (enter.mode === 'pop') gsap.from(el, { scale: 0.9, autoAlpha: 0, y: -6, duration: 0.5, ease: 'back.out(2)' });
      else if (enter.mode === 'stagger')
        gsap.from(el, { scale: 0.9, autoAlpha: 0, duration: 0.5, delay: enterDelay() + 0.5 + enter.i * 0.05, ease: 'back.out(2)' });
    },
    { scope: ref },
  );
  useGSAP(
    () => {
      const el = ref.current;
      if (!leaving || !el) return;
      if (qMode() === 'static') {
        onGone();
        return;
      }
      gsap.to(el, {
        scale: 0.92,
        autoAlpha: 0,
        height: 0,
        marginTop: 0,
        marginBottom: 0,
        paddingTop: 0,
        paddingBottom: 0,
        duration: 0.28,
        ease: 'power2.in',
        overflow: 'hidden',
        onComplete: onGone,
      });
    },
    { dependencies: [leaving], scope: ref },
  );
  return (
    <li ref={ref} className="env-ins-li" data-leaving={leaving || undefined}>
      <InstanceRow
        ins={ins}
        displayName={displayName}
        busy={busy}
        onRun={onRun}
        onOpenDetail={onOpenDetail}
        compact
      />
    </li>
  );
}

export interface EnvSummaryProps {
  env: EnvironmentSummary;
  instances: Instance[];
  loaded: boolean;
  busy: boolean;
  onLaunch: (envId: string, name?: string) => void;
  onDelete: (env: EnvironmentSummary) => void;
  onOpenDetail: (envId: string) => void;
  /** 列表层幽灵退场与入场序号（可选） */
  leaving?: boolean;
  enter?: GhostItem<EnvironmentSummary>['enter'];
  onLeaveDone?: () => void;
}

/**
 * 环境卡/环境行（工作台主体）：环境名 + hosts 摘要 + 状态徽标 + 内联实例行 + 启动/命名启动/删除。
 * 保留原环境卡动效：tilt、运行中光环旋转（AMB）、sheen、badge 弹跳、幽灵列表 + FLIP、
 * 启动光点飞行 + 粒子（markLaunch → StatusDot flyFromEnv）、hover drawSVG。
 */
export function EnvSummary({
  env,
  instances,
  loaded,
  busy,
  onLaunch,
  onDelete,
  onOpenDetail,
  leaving = false,
  enter = { mode: 'none' },
  onLeaveDone,
}: EnvSummaryProps) {
  const navigate = useNavigate();
  const { busy: actionBusy, run } = useInstanceActions();
  const li = useRef<HTMLLIElement>(null);
  const card = useRef<HTMLElement>(null);
  const edge = useRef<HTMLElement>(null);
  const badge = useRef<HTMLSpanElement>(null);
  const drawRing = useRef<SVGPathElement>(null);
  const insList = useRef<HTMLUListElement>(null);
  const [naming, setNaming] = useState(false);
  const [nameVal, setNameVal] = useState('');
  const [launchMenuOpen, setLaunchMenuOpen] = useState(false);
  const launchMenuRef = useRef<HTMLDivElement>(null);
  /** 常驻主启动按钮：命名启动提交后输入区会卸载，光点起点仍必须指向常驻元素 */
  const launchBtn = useRef<HTMLButtonElement>(null);
  const runCount = env.runningInstances;
  const stoppedCount = Math.max(0, env.totalInstances - runCount);
  const bad = instances.filter((i) => i.status === 'error' || i.status === 'crashed').length;
  const gi = envGradient(env.id, env.color);
  useTilt(card);

  // 入场（首批错峰上浮 / 运行期新增弹出）
  useGSAP(
    () => {
      const el = li.current;
      if (!el || qMode() === 'static') return;
      if (enter.mode === 'stagger')
        gsap.from(el, { autoAlpha: 0, y: 30, scale: 0.94, duration: 0.75, delay: enterDelay() + 0.3 + enter.i * 0.06, clearProps: 'transform,opacity,visibility' });
      else if (enter.mode === 'pop')
        gsap.from(el, { autoAlpha: 0, scale: 0.8, y: 30, duration: 0.8, ease: 'back.out(1.6)', clearProps: 'transform,opacity,visibility' });
    },
    { scope: li },
  );
  // 退场（数据已删除 → 幽灵播完退场再释放）
  useGSAP(
    () => {
      const el = li.current;
      if (!leaving || !el) return;
      if (qMode() === 'static') {
        onLeaveDone?.();
        return;
      }
      gsap.to(el, {
        autoAlpha: 0,
        scale: 0.88,
        y: 20,
        rotationX: -12,
        duration: 0.35,
        ease: 'power2.in',
        onComplete: () => onLeaveDone?.(),
      });
    },
    { dependencies: [leaving], scope: li },
  );
  // 运行中：描边光环旋转（无限 tween 挂 AMB：失焦 / 隐藏 / static 随常驻时间线暂停，DESIGN §3.2）
  useGSAP(
    () => {
      const c = card.current;
      const e = edge.current;
      if (!c || !e) return;
      const staticMode = qMode() === 'static';
      if (runCount > 0) {
        gsap.to(e, { autoAlpha: 1, duration: staticMode ? 0 : 0.7 });
        if (!staticMode) AMB.fromTo(c, { '--ang': '0deg' }, { '--ang': '360deg', duration: 7, repeat: -1, ease: 'none' }, 0);
      } else {
        gsap.to(e, { autoAlpha: 0, duration: staticMode ? 0 : 0.7 });
      }
    },
    { dependencies: [runCount > 0], scope: card },
  );

  // 运行数徽标弹跳
  const prevRun = useRef(runCount);
  useLayoutEffect(() => {
    if (runCount > prevRun.current && badge.current && qMode() !== 'static')
      gsap.fromTo(badge.current, { scale: 0.8 }, { scale: 1, duration: 0.55, ease: 'back.out(3)' });
    prevRun.current = runCount;
  }, [runCount]);

  const chips = useGhostList(instances, (i) => i.id, loaded);
  useFlipOnChange(insList, chips.list.map((c) => c.key + (c.leaving ? '~' : '')).join(','), '.env-ins-li:not([data-leaving])');
  const displayList = chips.list.map((c) => c.item);

  const launch = (name: string | undefined, el: Element | null) => {
    markLaunch(env.id, el);
    onLaunch(env.id, name);
  };
  const launchNamed = (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    const trimmed = nameVal.trim();
    launch(trimmed || undefined, launchBtn.current);
    setNaming(false);
    setNameVal('');
  };

  useEffect(() => {
    if (!launchMenuOpen) return;
    const onDown = (e: PointerEvent) => {
      if (!launchMenuRef.current?.contains(e.target as Node)) setLaunchMenuOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setLaunchMenuOpen(false);
    };
    document.addEventListener('pointerdown', onDown, true);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('pointerdown', onDown, true);
      document.removeEventListener('keydown', onKey);
    };
  }, [launchMenuOpen]);

  const open = (e: RMouseEvent | RKeyboardEvent) => {
    if ((e.target as HTMLElement).closest(INTERACTIVE)) return;
    if (leaving) return;
    const el = card.current;
    if (el) setPendingFlip(Flip.getState(el.querySelectorAll('[data-flip-id]')));
    onOpenDetail(env.id);
  };

  const onCardEnter = () => {
    if (qMode() === 'static' || !drawRing.current) return;
    gsap.fromTo(drawRing.current, { drawSVG: '0%' }, { drawSVG: '100%', duration: 0.7, ease: 'power2.out', overwrite: true });
  };

  const total = env.totalInstances;
  const hosts = hostsBadge(env);
  const badgeCls = bad ? 'err' : runCount ? 'on' : '';
  const badgeText = bad
    ? `${bad} 异常`
    : runCount
      ? `${runCount} 运行中`
      : total
        ? `0 运行 / ${stoppedCount} 已停止`
        : '暂无实例';

  return (
    <li ref={li} className="env-li" data-flip data-leaving={leaving || undefined}>
      <article
        ref={card}
        className={`env-card g${gi}`}
        role="link"
        tabIndex={0}
        onClick={open}
        onKeyDown={(e) => e.key === 'Enter' && e.target === e.currentTarget && open(e)}
        onPointerEnter={onCardEnter}
      >
        <i className="edge" ref={edge} />
        <i className="shine" />
        <header className="env-h">
          <span className="tile-wrap">
            <span className="tile" data-flip-id={`tile-${env.id}`}>
              {envInitial(env.name)}
            </span>
            <svg className="tile-draw" viewBox="0 0 44 44" aria-hidden>
              <path
                ref={drawRing}
                d="M14 2h16a12 12 0 0 1 12 12v16a12 12 0 0 1-12 12H14A12 12 0 0 1 2 26V14A12 12 0 0 1 14 2z"
              />
            </svg>
          </span>
          <div className="env-t">
            <h3 data-flip-id={`name-${env.id}`} className="line-clamp-2" title={env.name} style={{ whiteSpace: 'normal' }}>
              {env.name}
            </h3>
            <p className="meta text-xs text-ink-2 max-[900px]:hidden">
              {hosts !== 'OFF' ? `hosts：${hosts} · ` : ''}
              {total} 个实例 · 颜色：{envColorLabel(gi)}
            </p>
          </div>
          <span ref={badge} className={`badge shrink-0 text-xs ${badgeCls || 'text-ink-2'}`}>
            {badgeText}
          </span>
          <OverflowMenu
            ariaLabel={`环境操作：${env.name}`}
            items={[
              { key: 'delete-env', label: '删除环境', danger: true, onClick: () => onDelete(env) },
            ]}
          />
        </header>

        <ul className="env-instances" ref={insList}>
          {chips.list.length === 0 && !loaded && total > 0 && (
            <li className="h-8 animate-pulse rounded-xl bg-surface-inset" aria-hidden />
          )}
          {chips.list.length === 0 && (loaded || total === 0) && (
            <li className="chip-empty text-xs text-ink-2">还没有实例 — 点击「启动新实例」启动一个</li>
          )}
          {chips.list.map((c) => (
            <InstanceRowGhost
              key={c.key}
              ins={c.item}
              displayName={instanceDisplayName(displayList, c.item.id)}
              busy={actionBusy.has(c.item.id)}
              enter={c.enter}
              leaving={c.leaving}
              onRun={run}
              onOpenDetail={(ins) => navigate(`/instances/${ins.id}`)}
              onGone={() => chips.release(c.key)}
            />
          ))}
        </ul>

        <footer className="env-f">
          <div className="env-f-main">
            <div ref={launchMenuRef} className="relative flex items-center gap-1.5">
              <button
                ref={launchBtn}
                type="button"
                className={`${btnMint} btn-xs`}
                disabled={busy}
                onClick={(e) => {
                  e.stopPropagation();
                  setLaunchMenuOpen(false);
                  launch(undefined, launchBtn.current);
                }}
              >
                <Icon name="plus" /> {busy ? '启动中…' : '启动新实例'}
              </button>
              <button
                type="button"
                className={`${btnGhostSm} px-2`}
                aria-label="更多启动方式"
                aria-haspopup="menu"
                aria-expanded={launchMenuOpen}
                title="更多启动方式"
                onClick={(e) => {
                  e.stopPropagation();
                  setLaunchMenuOpen((v) => !v);
                }}
              >
                ▾
              </button>
              {launchMenuOpen && (
                <div
                  role="menu"
                  aria-label="更多启动方式"
                  className="absolute bottom-full left-0 z-30 mb-1.5 min-w-[168px] rounded-[14px] p-1.5"
                  style={{
                    background: 'var(--glass-solid)',
                    boxShadow: 'inset 0 0 0 1px var(--line), 0 18px 40px -14px rgb(var(--ink) / 0.32)',
                  }}
                  onClick={(e) => e.stopPropagation()}
                >
                  <button
                    type="button"
                    role="menuitem"
                    className="om-item w-full"
                    onClick={(e) => {
                      e.stopPropagation();
                      setLaunchMenuOpen(false);
                      setNaming(true);
                    }}
                  >
                    命名后启动…
                  </button>
                </div>
              )}
            </div>
          </div>
        </footer>

        {naming && (
          <form className="name-launch" onSubmit={launchNamed} onClick={(e) => e.stopPropagation()}>
            <input
              className={`${inputCls} name-launch-input text-xs`}
              value={nameVal}
              onChange={(e) => setNameVal(e.target.value)}
              placeholder="实例名（可选，留空直接启动）"
              autoFocus
            />
            <button type="submit" className={`${btnMint} btn-xs`} disabled={busy} title={busy ? '正在启动，请稍候' : undefined}>
              {busy ? '启动中…' : '创建并启动'}
            </button>
            <button
              type="button"
              className={btnGhostSm}
              onClick={() => {
                setNaming(false);
                setNameVal('');
              }}
            >
              取消
            </button>
          </form>
        )}
      </article>
    </li>
  );
}
