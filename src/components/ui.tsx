import type { ReactNode } from 'react';
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { gsap, useGSAP } from '../motion/gsap';
import { qMode, AMB } from '../motion/quality';
import { Icon } from './icons';

export { StatusDot } from './StatusDot';

/** 弹层内可聚焦元素（按 DOM 顺序） */
const FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

function focusableIn(panel: HTMLElement): HTMLElement[] {
  return Array.from(panel.querySelectorAll<HTMLElement>(FOCUSABLE));
}

/** 背景 inert：把弹层根节点之外的祖先兄弟节点全部置为不可交互/不可聚焦 */
function inertBackground(host: HTMLElement): { el: HTMLElement; prev: boolean }[] {
  const changed: { el: HTMLElement; prev: boolean }[] = [];
  for (let node: HTMLElement | null = host; node?.parentElement; node = node.parentElement) {
    for (const sib of Array.from(node.parentElement.children)) {
      if (sib === node || !(sib instanceof HTMLElement)) continue;
      const prev = sib.inert === true;
      if (prev) continue;
      sib.inert = true;
      changed.push({ el: sib, prev });
    }
  }
  return changed;
}

/**
 * 动画弹层壳（Modal 与 ConfirmDialog 共用，§5.8）：
 * 遮罩淡入 + 渐进模糊（--vb，仅 full 档）→ 面板 3D 翻入（back.out）→ 内容错峰；关闭时时间线倒放。
 * 同时是所有弹层的无障碍入口：dialog 语义、背景 inert、焦点进入/循环/归还、Escape 关闭。
 */
export function ModalShell({
  open,
  onBackdrop,
  children,
  width,
  labelledBy,
}: {
  open: boolean;
  onBackdrop: () => void;
  children: ReactNode;
  width?: number | string;
  /** 标题元素 id（aria-labelledby）；ConfirmDialog 与 Modal 各自传入 */
  labelledBy?: string;
}) {
  const [mounted, setMounted] = useState(open);
  const root = useRef<HTMLDivElement>(null);
  const tl = useRef<gsap.core.Timeline | null>(null);
  /** 已触发过关闭：退场动画期间避免重复回调（否则 Confirm 会被连点成两次 answer） */
  const closing = useRef(false);
  /** 回调走 ref：调用方多传内联箭头函数，进 effect 依赖会让每次重渲染都拆装 inert/焦点 */
  const onBackdropRef = useRef(onBackdrop);
  onBackdropRef.current = onBackdrop;
  /** 打开前的聚焦元素（关闭后归还）。必须在渲染期抓：React 的 autoFocus 在 commit
   *  阶段就把焦点移进了面板，等到 effect 里再读已经是面板内的输入框了 */
  const returnFocus = useRef<HTMLElement | null>(null);
  // 初值为 false：ConfirmDialog 的 ModalShell 是“已打开才挂载”，首次挂载就必须抓触发点
  const wasOpen = useRef(false);
  if (open && !wasOpen.current && document.activeElement instanceof HTMLElement) {
    returnFocus.current = document.activeElement;
  }
  wasOpen.current = open;

  // open=true 时 mounted 必为 true：即使退场已把 mounted 置 false（或读取到
  // 旧状态），下一拍也回到挂载态；open 不变时 mounted 不会卡在 false
  useEffect(() => {
    if (open && !mounted) setMounted(true);
  }, [open, mounted]);

  // 入场
  useGSAP(
    () => {
      if (!open || !mounted || !root.current) return;
      // 退场期间重开：旧时间线可能仍在倒放且挂着 onReverseComplete 卸载
      // 回调，稍后会把刚重开的弹窗 setMounted(false)（open 不变 → 永不
      // 恢复挂载，confirm Promise 永久挂起）。先摘回调并杀掉旧时间线
      const prev = tl.current;
      if (prev) {
        prev.eventCallback('onReverseComplete', null);
        prev.kill();
      }
      const el = root.current;
      const mode = qMode();
      const t = gsap.timeline();
      t.fromTo(
        el.querySelector('.veil'),
        { autoAlpha: 0, '--vb': 0 },
        { autoAlpha: 1, '--vb': mode === 'full' ? 14 : 0, duration: 0.4, ease: 'power2.out' },
        0,
      ).fromTo(
        el.querySelector('.panel'),
        { autoAlpha: 0, y: 26, scale: 0.92, rotationX: -9, transformOrigin: '50% 100%' },
        { autoAlpha: 1, y: 0, scale: 1, rotationX: 0, duration: 0.7, ease: 'back.out(1.6)' },
        0.04,
      );
      const inner = el.querySelectorAll('.panel > *');
      if (inner.length)
        t.from(inner, { y: 12, autoAlpha: 0, duration: 0.4, stagger: 0.05, clearProps: 'transform,opacity,visibility' }, 0.18);
      const strokes = el.querySelectorAll('.m-ic path');
      if (strokes.length) t.fromTo(strokes, { drawSVG: '0%' }, { drawSVG: '100%', duration: 0.6 }, 0.25);
      if (mode === 'static') t.timeScale(4);
      tl.current = t;
    },
    { dependencies: [open, mounted], scope: root, revertOnUpdate: false },
  );

  // 退场：倒放入场时间线，结束后卸载
  useLayoutEffect(() => {
    if (open || !mounted) return;
    const t = tl.current;
    if (!t) {
      setMounted(false);
      return;
    }
    t.eventCallback('onReverseComplete', () => setMounted(false));
    t.timeScale(qMode() === 'static' ? 6 : 1.7).reverse();
    return () => {
      // 退场被打断（重开 / 卸载 / StrictMode 复跑）：撤销卸载回调，防旧
      // 时间线在 open 已变 true 后仍把 mounted 置 false
      t.eventCallback('onReverseComplete', null);
    };
  }, [open, mounted]);

  // 无障碍：背景 inert + 焦点进入面板 + Tab 循环 + Escape + 关闭归还焦点
  // mounted 必须进依赖：open 翻 true 的那次提交里 mounted 仍为 false（面板未渲染、root 为空），
  // 等 setMounted(true) 重新提交后才拿得到 .panel
  useEffect(() => {
    if (!open || !mounted) return;
    const host = root.current;
    const panel = host?.querySelector<HTMLElement>('.panel');
    if (!host || !panel) return;
    closing.current = false;
    const prevFocus = returnFocus.current;
    const inerted = inertBackground(host);

    // 首选显式标记的元素（如 Confirm 的取消按钮、表单首个输入），否则面板内首个可聚焦元素
    const target = (): HTMLElement =>
      panel.querySelector<HTMLElement>('[data-autofocus]') ?? focusableIn(panel)[0] ?? panel;

    // 入场动画把面板从 visibility:hidden 翻上来，期间浏览器会把落在面板内的焦点甩回 body
    // （React 的 autoFocus 也逃不掉）：在入场窗口内持续兜底——焦点掉回 body 就重新落位，
    // 已经移到面板内其它元素时不抢焦点，边得到窗口结束（≈50 帧）后停止
    let raf = 0;
    let frames = 0;
    const grab = () => {
      const active = document.activeElement;
      const inside = active instanceof HTMLElement && panel.contains(active);
      if (!inside && (active === document.body || active === null)) {
        target().focus({ preventScroll: true });
      }
      if (++frames < 50) raf = requestAnimationFrame(grab);
    };
    raf = requestAnimationFrame(grab);

    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        if (closing.current) return;
        closing.current = true;
        onBackdropRef.current();
        return;
      }
      if (e.key !== 'Tab') return;
      const list = focusableIn(panel);
      const active = document.activeElement;
      if (!list.length) {
        e.preventDefault();
        panel.focus({ preventScroll: true });
        return;
      }
      const first = list[0];
      const last = list[list.length - 1];
      if (!(active instanceof HTMLElement) || !panel.contains(active) || active === panel) {
        e.preventDefault();
        (e.shiftKey ? last : first).focus({ preventScroll: true });
      } else if (e.shiftKey && active === first) {
        e.preventDefault();
        last.focus({ preventScroll: true });
      } else if (!e.shiftKey && active === last) {
        e.preventDefault();
        first.focus({ preventScroll: true });
      }
    };
    window.addEventListener('keydown', onKey);

    return () => {
      cancelAnimationFrame(raf);
      window.removeEventListener('keydown', onKey);
      for (const { el, prev } of inerted.reverse()) el.inert = prev;
      // 焦点归还到触发元素（退场动画不影响：先把 inert 拆掉再聚焦）
      if (prevFocus?.isConnected) prevFocus.focus({ preventScroll: true });
    };
  }, [open, mounted]);

  if (!mounted) return null;
  return (
    <div ref={root} className="modal" aria-hidden={!open} onClick={onBackdrop}>
      <div className="veil" />
      <div
        className="panel"
        role="dialog"
        aria-modal="true"
        aria-labelledby={labelledBy}
        tabIndex={-1}
        style={width ? { width } : undefined}
        onClick={(e) => e.stopPropagation()}
      >
        {children}
      </div>
    </div>
  );
}

export function Modal({
  open,
  title,
  onClose,
  children,
}: {
  open: boolean;
  title: string;
  onClose: () => void;
  children: ReactNode;
}) {
  const titleId = useId();
  return (
    <ModalShell open={open} onBackdrop={onClose} labelledBy={titleId}>
      <h2 id={titleId}>{title}</h2>
      <div className="mt-3">{children}</div>
    </ModalShell>
  );
}

export function Field({ label, children, hint }: { label: string; children: ReactNode; hint?: string }) {
  return (
    <label className="mb-3 block">
      <span className="mb-1.5 block text-xs font-bold text-ink-2">{label}</span>
      {children}
      {hint && <span className="mt-1.5 block text-xs leading-4 text-ink-2">{hint}</span>}
    </label>
  );
}

export const inputCls = 'input';

/** 空态：描边环 + 轨道光点循环（SVG 内联，无外部资源；光点公转挂 AMB，失焦 / 隐藏时暂停） */
export function EmptyState({ title, desc, action }: { title: string; desc: string; action?: ReactNode }) {
  const ref = useRef<SVGSVGElement>(null);
  useGSAP(
    () => {
      const svg = ref.current;
      if (!svg || qMode() === 'static') return;
      const ring = svg.querySelector('.e-ring');
      const orb = svg.querySelector('.e-orb');
      gsap.fromTo(ring, { drawSVG: '0%' }, { drawSVG: '100%', duration: 1.2, ease: 'power2.inOut' });
      AMB.to(orb, {
        motionPath: { path: ring as SVGPathElement, align: ring as SVGPathElement, alignOrigin: [0.5, 0.5] },
        duration: 6,
        repeat: -1,
        ease: 'none',
      }, 0);
    },
    { scope: ref },
  );
  return (
    <div className="empty rv">
      <svg ref={ref} viewBox="0 0 120 120" aria-hidden>
        <path className="e-ring" d="M60 20a40 40 0 1 1 0 80a40 40 0 1 1 0-80" />
        <circle cx="60" cy="60" r="14" opacity=".35" />
        <circle className="e-orb" r="4.5" cx="0" cy="0" style={{ fill: 'rgb(var(--mint))', stroke: 'none' }} />
      </svg>
      <b>{title}</b>
      <p className="mt-1.5 max-w-xs text-xs text-ink-2">{desc}</p>
      {action && <div className="mt-5">{action}</div>}
    </div>
  );
}

/** 页头：大标题（入场 SplitText 行遮罩）+ 副标题 + 右侧操作区 */
export function PageHeader({ title, sub, right }: { title: string; sub?: ReactNode; right?: ReactNode }) {
  return (
    <header className="ph rv">
      <div className="min-w-0">
        <h1 className="title">{title}</h1>
        {sub != null && <p className="sub">{sub}</p>}
      </div>
      {right && <div className="ph-r">{right}</div>}
    </header>
  );
}

/** 果冻开关：旋钮 back.out 过冲 + 挤压（static 档瞬时） */
export function Switch({
  checked,
  onClick,
  disabled,
  label,
}: {
  checked: boolean;
  onClick: () => void;
  disabled?: boolean;
  label?: string;
}) {
  const knob = useRef<HTMLElement>(null);
  const first = useRef(true);
  useLayoutEffect(() => {
    const k = knob.current;
    if (!k) return;
    const x = checked ? 18 : 0;
    if (first.current || qMode() === 'static') {
      gsap.set(k, { x });
    } else {
      gsap
        .timeline()
        .to(k, { x, duration: 0.55, ease: 'back.out(2.2)' }, 0)
        .to(k, { scaleX: 1.3, duration: 0.12, yoyo: true, repeat: 1 }, 0);
    }
    first.current = false;
  }, [checked]);
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      className={`sw ${checked ? 'on' : ''} disabled:opacity-50`}
      onClick={onClick}
    >
      <i ref={knob} />
    </button>
  );
}

/** 分段控件：滑动指示器 */
export function Seg<T extends string>({
  value,
  options,
  onChange,
  className = '',
  ariaLabel,
}: {
  value: T;
  options: readonly (readonly [T, string])[];
  onChange: (v: T) => void;
  className?: string;
  /** radiogroup 的可访问名称（无可见标题的分段控件必须给） */
  ariaLabel?: string;
}) {
  const wrap = useRef<HTMLDivElement>(null);
  const first = useRef(true);
  const move = useCallback(() => {
    const w = wrap.current;
    const on = w?.querySelector<HTMLElement>('button.on');
    const ind = w?.querySelector('.seg-ind');
    if (!on || !ind) return;
    gsap.to(ind, {
      x: on.offsetLeft,
      width: on.offsetWidth,
      duration: first.current || qMode() === 'static' ? 0 : 0.55,
      ease: 'back.out(1.4)',
      overwrite: 'auto',
    });
    first.current = false;
  }, []);
  // options 通常是 JSX 内联字面量（每次渲染新引用）：压成原始值签名再进依赖。
  // 否则 effect 每次渲染都触发 → 每次都新建 tween；窗口隐藏（rAF 暂停）时 tween 只积压不消化
  const optSig = options.map(([v, l]) => `${v}\u0000${l}`).join('\u0001');
  useLayoutEffect(move, [value, move, optSig]);
  useEffect(() => {
    // 字体加载完成后宽度会变化，重新对齐
    document.fonts?.ready.then(() => {
      first.current = true;
      move();
    });
  }, [move]);
  useEffect(() => {
    // 隐藏挂载（如设置页各 tab 的 hidden 面板）时 offsetWidth 与 offsetLeft 都是 0，
    // value/options 不会再变，切出来后必须靠尺寸变化重测，否则指示器停在 width:0
    const w = wrap.current;
    if (!w || typeof ResizeObserver === 'undefined') return;
    let prevW = w.offsetWidth;
    const ro = new ResizeObserver(() => {
      const width = w.offsetWidth;
      if (width === prevW) return;
      const revealed = prevW === 0 && width > 0;
      prevW = width;
      if (width === 0) return;
      // 从隐藏到可见：瞬时落到正确位置，不从 0 宽度做动画
      if (revealed) first.current = true;
      move();
    });
    ro.observe(w);
    return () => ro.disconnect();
  }, [move]);
  // radiogroup 习惯：左右方向键切项并跟随焦点（roving tabindex，Tab 只停在选中项）
  const onKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (!['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown'].includes(e.key)) return;
    const i = options.findIndex(([v]) => v === value);
    if (i < 0) return;
    const step = e.key === 'ArrowLeft' || e.key === 'ArrowUp' ? -1 : 1;
    const next = (i + step + options.length) % options.length;
    e.preventDefault();
    onChange(options[next][0]);
    wrap.current?.querySelectorAll<HTMLButtonElement>('button')[next]?.focus();
  };
  return (
    <div className={`seg ${className}`} ref={wrap} role="radiogroup" aria-label={ariaLabel} onKeyDown={onKeyDown}>
      <i className="seg-ind" aria-hidden />
      {options.map(([v, label]) => (
        <button
          key={v}
          type="button"
          role="radio"
          aria-checked={v === value}
          tabIndex={v === value ? 0 : -1}
          className={v === value ? 'on' : ''}
          onClick={() => onChange(v)}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

export { Icon };

export const btn = 'btn';
export const btnPrimary = 'btn btn-brand';
/** 行内小号幽灵按钮（列表行操作） */
export const btnGhostSm = 'btn btn-ghost btn-xs';
export const btnGhost = 'btn btn-ghost';
export const btnMint = 'btn btn-mint';
export const btnDanger = 'btn btn-danger';
/** 低强调破坏性文字按钮（删除环境/移除扩展等） */
export const btnQuietDanger = 'btn btn-quiet-danger btn-xs';
