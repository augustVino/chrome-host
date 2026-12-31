import { useRef } from 'react';
import { useNavigate } from 'react-router-dom';
import { useStore } from '../store';
import { AMB, qMode } from '../motion/quality';
import { useGSAP } from '../motion/gsap';

/**
 * 侧栏下方的欢迎卡：轻量插图 + 欢迎语 + 状态摘要 + 引导入口（纯展示，数据只读自 store）。
 * 插图的漂浮动画挂在 AMB 常驻时间线上（失焦 / static 自动暂停或跳过）。
 */
export function SideHello() {
  const root = useRef<HTMLDivElement>(null);
  const navigate = useNavigate();
  const envs = useStore((s) => s.envs);
  const envCount = envs.length;
  const running = envs.reduce((a, e) => a + e.runningInstances, 0);
  const total = envs.reduce((a, e) => a + e.totalInstances, 0);
  const stopped = Math.max(0, total - running);
  const state =
    envCount === 0
      ? 'empty'
      : total === 0
        ? 'ready'
        : stopped > 0
          ? 'stopped'
          : 'running';
  const title = state === 'empty' ? '开始使用' : state === 'ready' ? '环境已就绪' : '欢迎回来';
  const desc =
    state === 'empty'
      ? '先新建一个环境，再启动浏览器'
      : state === 'ready'
        ? '点「启动新实例」打开浏览器'
        : state === 'stopped'
          ? `有 ${stopped} 个实例已停止，可随时启动`
          : `${running} 个实例正在运行，一切就绪`;
  const openCreate = () => navigate('/', { state: { createEnv: true } });
  const goWorkbench = () => navigate('/');

  useGSAP(
    () => {
      if (qMode() === 'static') return;
      AMB.to('.sh-win', { y: -5, duration: 3.2, ease: 'sine.inOut', yoyo: true, repeat: -1 }, 0);
      AMB.to('.sh-o1', { y: 6, x: -2, duration: 2.6, ease: 'sine.inOut', yoyo: true, repeat: -1 }, 0.4);
      AMB.to('.sh-o2', { y: -6, x: 2, duration: 3.6, ease: 'sine.inOut', yoyo: true, repeat: -1 }, 0.9);
      AMB.to('.sh-ring', { rotation: 360, svgOrigin: '80 62', duration: 14, ease: 'none', repeat: -1 }, 0);
    },
    { scope: root },
  );

  return (
    <div className="side-hello" ref={root}>
      <svg viewBox="0 0 160 112" aria-hidden>
        <defs>
          <linearGradient id="sh-g" x1="0" y1="0" x2="1" y2="1">
            <stop offset="0" style={{ stopColor: 'rgb(var(--brand))' }} />
            <stop offset="1" style={{ stopColor: 'rgb(var(--brand-2))' }} />
          </linearGradient>
          <linearGradient id="sh-m" x1="0" y1="0" x2="1" y2="1">
            <stop offset="0" style={{ stopColor: 'rgb(var(--mint))' }} />
            <stop offset="1" style={{ stopColor: 'rgb(var(--sky))' }} />
          </linearGradient>
        </defs>
        <ellipse cx="80" cy="102" rx="46" ry="5" style={{ fill: 'rgb(var(--brand) / 0.16)' }} />
        <g className="sh-win">
          <rect x="28" y="16" width="104" height="76" rx="14" style={{ fill: 'var(--glass-2)', stroke: 'rgb(var(--brand) / 0.35)' }} strokeWidth="1.2" />
          <circle cx="42" cy="29" r="2.6" style={{ fill: 'rgb(var(--coral-fill))' }} />
          <circle cx="51" cy="29" r="2.6" style={{ fill: 'rgb(var(--amber-fill))' }} />
          <circle cx="60" cy="29" r="2.6" style={{ fill: 'rgb(var(--mint))' }} />
          <line x1="28" y1="40" x2="132" y2="40" style={{ stroke: 'rgb(var(--brand) / 0.18)' }} strokeWidth="1" />
          <circle cx="80" cy="62" r="15" fill="none" style={{ stroke: 'rgb(var(--brand) / 0.18)' }} strokeWidth="5" />
          <path
            className="sh-ring"
            d="M80 47a15 15 0 0 1 15 15"
            fill="none"
            stroke="url(#sh-g)"
            strokeWidth="5"
            strokeLinecap="round"
          />
          <circle cx="80" cy="62" r="4" fill="url(#sh-m)" />
          <rect x="44" y="80" width="30" height="4" rx="2" style={{ fill: 'rgb(var(--brand) / 0.22)' }} />
          <rect x="82" y="80" width="34" height="4" rx="2" style={{ fill: 'rgb(var(--brand) / 0.12)' }} />
        </g>
        <circle className="sh-o1" cx="138" cy="26" r="8" fill="url(#sh-m)" />
        <circle className="sh-o2" cx="22" cy="78" r="6" style={{ fill: 'rgb(var(--peach))' }} />
        <path d="M144 70l2.2 5 5 2.2-5 2.2-2.2 5-2.2-5-5-2.2 5-2.2z" style={{ fill: 'rgb(var(--brand-2) / 0.8)' }} />
      </svg>
      <b>{title}</b>
      <p className="text-xs">{desc}</p>
      {state === 'empty' ? (
        <button type="button" className="btn btn-brand btn-xs" onClick={openCreate}>
          新建环境
        </button>
      ) : (
        <button type="button" className="btn btn-ghost btn-xs" onClick={goWorkbench}>
          去工作台
        </button>
      )}
    </div>
  );
}
