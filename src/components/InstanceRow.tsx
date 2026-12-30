import type { KeyboardEvent as RKeyboardEvent, MouseEvent as RMouseEvent } from 'react';
import type { Instance } from '../api/types';
import type { InstanceAction } from '../hooks/useInstanceActions';
import { useStore } from '../store';
import { copyText } from '../lib/clipboard';
import { confirmDeleteInstance } from '../lib/instanceDelete';
import { StatusDot, btnGhostSm, btnMint } from './ui';
import { OverflowMenu, type OverflowMenuItem } from './OverflowMenu';

/** 复制命令里的 url：仅 http/https 可执行（CLI instance open 缺协议/非 http 会被拒），否则占位 */
function commandUrl(defaultStartUrl?: string): string {
  const u = defaultStartUrl?.trim();
  return u && /^https?:\/\//i.test(u) ? u : 'https://example.com';
}

/** 命令参数含空白 / shell 特殊字符时用单引号包裹，保证复制出来可直接执行 */
function shellArg(raw: string): string {
  return /^[A-Za-z0-9_./:@%+=,-]+$/.test(raw) ? raw : `'${raw.replace(/'/g, `'\\''`)}'`;
}

/**
 * 单一实例行实现（工作台按环境内联 / 全部实例视图共用；后续 W4 复用）。
 * 动作全集：running = 打开(focus) / 停止 / 实例详情 + ⋯(重启、复制 CDP、复制实例名、复制命令、诊断)；
 * 非运行 = 启动 / 实例详情 + ⋯(删除、复制实例名、复制命令)。诊断与实例详情同为进入实例页。
 */
export function InstanceRow({
  ins,
  displayName,
  envName,
  busy = false,
  onRun,
  onOpenDetail,
  compact = false,
}: {
  ins: Instance;
  displayName: string;
  envName?: string;
  busy?: boolean;
  onRun: (ins: Instance, action: InstanceAction) => void;
  onOpenDetail: (ins: Instance) => void;
  compact?: boolean;
}) {
  const showToast = useStore((s) => s.showToast);
  const defaultStartUrl = useStore((s) => s.settings?.defaultStartUrl);

  const running = ins.status === 'running';
  const canStart = ins.status === 'stopped' || ins.status === 'error' || ins.status === 'crashed' || ins.status === 'created';
  const canDelete = !running && ins.status !== 'starting';

  const copy = async (text: string, ok: string) => {
    try {
      await copyText(text);
      showToast('ok', ok);
    } catch (e) {
      showToast('err', e instanceof Error ? e.message : String(e));
    }
  };

  const copyName = (): void => {
    void copy(displayName, `已复制实例名「${displayName}」`);
  };
  const copyCommand = () => {
    const target = ins.name?.trim() || ins.id;
    const cmd = `chrome-host instance open ${shellArg(target)} ${shellArg(commandUrl(defaultStartUrl))}`;
    void copy(cmd, '已复制打开实例命令');
  };
  const remove = async () => {
    if (busy) return;
    if (!(await confirmDeleteInstance(displayName))) return;
    onRun(ins, 'delete');
  };

  const menuItems: OverflowMenuItem[] = running
    ? [
        { key: 'restart', label: '重启', disabled: busy, onClick: () => onRun(ins, 'restart') },
        { key: 'cdp', label: '复制 CDP', disabled: busy, onClick: () => onRun(ins, 'cdp') },
        { key: 'name', label: '复制实例名', onClick: copyName },
        { key: 'cmd', label: '复制命令', onClick: copyCommand },
        { key: 'diag', label: '诊断', onClick: () => onOpenDetail(ins) },
      ]
    : [
        ...(canDelete
          ? [
              {
                key: 'delete',
                label: '删除',
                danger: true,
                disabled: busy,
                onClick: (): void => {
                  void remove();
                },
              },
            ]
          : []),
        { key: 'name', label: '复制实例名', onClick: copyName },
        { key: 'cmd', label: '复制命令', onClick: copyCommand },
      ];

  const open = (e: RMouseEvent | RKeyboardEvent) => {
    if ((e.target as HTMLElement).closest('button, a, input, textarea, select, [role="menu"]')) return;
    e.stopPropagation();
    onOpenDetail(ins);
  };

  return (
    <div
      className={`ins-row ${compact ? 'compact' : ''}`}
      role="link"
      tabIndex={0}
      onClick={open}
      onKeyDown={(e) => {
        if (e.key === 'Enter' && e.target === e.currentTarget) open(e);
      }}
    >
      <StatusDot status={ins.status} label={false} insId={ins.id} flyFromEnv={ins.environmentId} />
      <span className="ins-name" title={displayName}>
        {displayName}
      </span>
      {envName && <span className="ins-env">{envName}</span>}
      <span className="ins-port mono">
        CDP {ins.cdpPort ?? '—'}
        {ins.proxyPort ? ` · 代理 ${ins.proxyPort}` : ''}
      </span>
      <span className="ins-actions">
        {running && (
          <>
            <button
              type="button"
              className={btnGhostSm}
              disabled={busy}
              onClick={(e) => {
                e.stopPropagation();
                onRun(ins, 'focus');
              }}
            >
              打开
            </button>
            <button
              type="button"
              className={btnGhostSm}
              disabled={busy}
              onClick={(e) => {
                e.stopPropagation();
                onRun(ins, 'stop');
              }}
            >
              停止
            </button>
          </>
        )}
        {canStart && (
          <button
            type="button"
            className={`${btnMint} btn-xs`}
            disabled={busy}
            onClick={(e) => {
              e.stopPropagation();
              onRun(ins, 'start');
            }}
          >
            启动
          </button>
        )}
        <button
          type="button"
          className={btnGhostSm}
          onClick={(e) => {
            e.stopPropagation();
            onOpenDetail(ins);
          }}
        >
          实例详情
        </button>
        <OverflowMenu items={menuItems} ariaLabel={`更多操作：${displayName}`} />
      </span>
    </div>
  );
}
