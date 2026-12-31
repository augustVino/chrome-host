import { useCallback } from 'react';
import type { KeyboardEvent as RKeyboardEvent, MouseEvent as RMouseEvent } from 'react';
import type { Instance } from '../api/types';
import type { InstanceAction, RunOptions } from '../hooks/useInstanceActions';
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

/** 实例行动作的统一中文文案（主窗口 / 环境详情 / Popover 共用，避免同一动作多名） */
export const INSTANCE_ROW_LABELS = {
  focus: '打开',
  stop: '停止',
  start: '启动此实例',
  restart: '重启',
  cdp: '复制 CDP',
  copyName: '复制实例名',
  copyCommand: '复制命令',
  diagnose: '诊断',
  detail: '实例详情',
  delete: '删除实例',
} as const;

export interface UseInstanceRowActionsOptions {
  ins: Instance;
  displayName: string;
  busy: boolean;
  onRun: (ins: Instance, action: InstanceAction, opts?: RunOptions) => void;
  onOpenDetail: (ins: Instance) => void;
  /** 紧凑入口（Popover）：start/stop/restart 静默不弹 toast（与 Popover 原行为一致） */
  quietLifecycle?: boolean;
}

/**
 * 实例行动作的唯一实现层：按钮 handler / 可用态 / 复制逻辑 / 删除确认 / `⋯` 菜单项。
 * InstanceRow（工作台 / 全部实例 / 环境详情）与 Popover 图标按钮行共用，保证同一动作同一实现与文案。
 */
export function useInstanceRowActions({
  ins,
  displayName,
  busy,
  onRun,
  onOpenDetail,
  quietLifecycle = false,
}: UseInstanceRowActionsOptions) {
  const showToast = useStore((s) => s.showToast);
  const defaultStartUrl = useStore((s) => s.settings?.defaultStartUrl);

  const running = ins.status === 'running';
  const canStart =
    ins.status === 'stopped' || ins.status === 'error' || ins.status === 'crashed' || ins.status === 'created';
  const canToggle = running || ins.status === 'stopped' || ins.status === 'error';
  const canDelete = !running && ins.status !== 'starting';

  const focus = useCallback(() => onRun(ins, 'focus'), [ins, onRun]);
  const start = useCallback(
    () => onRun(ins, 'start', quietLifecycle ? { okText: false } : undefined),
    [ins, onRun, quietLifecycle],
  );
  const stop = useCallback(
    () => onRun(ins, 'stop', quietLifecycle ? { okText: false } : undefined),
    [ins, onRun, quietLifecycle],
  );
  const restart = useCallback(
    () => onRun(ins, 'restart', quietLifecycle ? { okText: false } : undefined),
    [ins, onRun, quietLifecycle],
  );
  const cdp = useCallback(() => onRun(ins, 'cdp'), [ins, onRun]);
  const openDetail = useCallback(() => onOpenDetail(ins), [ins, onOpenDetail]);

  const copy = useCallback(
    async (text: string, ok: string) => {
      try {
        await copyText(text);
        showToast('ok', ok);
      } catch (e) {
        showToast('err', e instanceof Error ? e.message : String(e));
      }
    },
    [showToast],
  );

  const copyName = useCallback(() => {
    void copy(displayName, `已复制实例名「${displayName}」`);
  }, [copy, displayName]);

  const copyCommand = useCallback(() => {
    const target = ins.name?.trim() || ins.id;
    const cmd = `chrome-host instance open ${shellArg(target)} ${shellArg(commandUrl(defaultStartUrl))}`;
    void copy(cmd, '已复制打开实例命令');
  }, [copy, defaultStartUrl, ins.id, ins.name]);

  const remove = useCallback(async () => {
    if (busy) return;
    if (!(await confirmDeleteInstance(displayName))) return;
    onRun(ins, 'delete');
  }, [busy, displayName, ins, onRun]);

  const menuItems: OverflowMenuItem[] = running
    ? [
        { key: 'restart', label: INSTANCE_ROW_LABELS.restart, disabled: busy, onClick: restart },
        { key: 'cdp', label: INSTANCE_ROW_LABELS.cdp, disabled: busy, onClick: cdp },
        { key: 'name', label: INSTANCE_ROW_LABELS.copyName, onClick: copyName },
        { key: 'cmd', label: INSTANCE_ROW_LABELS.copyCommand, onClick: copyCommand },
        { key: 'diag', label: INSTANCE_ROW_LABELS.diagnose, onClick: openDetail },
      ]
    : [
        ...(canDelete
          ? [
              {
                key: 'delete',
                label: INSTANCE_ROW_LABELS.delete,
                danger: true,
                disabled: busy,
                onClick: (): void => {
                  void remove();
                },
              },
            ]
          : []),
        { key: 'name', label: INSTANCE_ROW_LABELS.copyName, onClick: copyName },
        { key: 'cmd', label: INSTANCE_ROW_LABELS.copyCommand, onClick: copyCommand },
      ];

  return {
    ins,
    busy,
    running,
    canStart,
    canToggle,
    canDelete,
    focus,
    start,
    stop,
    restart,
    cdp,
    copyName,
    copyCommand,
    remove,
    openDetail,
    menuItems,
  };
}

/**
 * 单一实例行实现（工作台按环境内联 / 全部实例视图 / 环境详情共用；Popover 图标行复用同一 `useInstanceRowActions`）。
 * 动作全集：running = 打开 / 停止 / 实例详情 + ⋯(重启、复制 CDP、复制实例名、复制命令、诊断)；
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
  onRun: (ins: Instance, action: InstanceAction, opts?: RunOptions) => void;
  onOpenDetail: (ins: Instance) => void;
  compact?: boolean;
}) {
  const actions = useInstanceRowActions({ ins, displayName, busy, onRun, onOpenDetail });
  const developerMode = useStore((s) => s.settings?.developerMode);

  const open = (e: RMouseEvent | RKeyboardEvent) => {
    if ((e.target as HTMLElement).closest('button, a, input, textarea, select, [role="menu"]')) return;
    e.stopPropagation();
    actions.openDetail();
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
      {envName && (
        <span className="ins-env text-xs text-ink-2" title={envName}>
          {envName}
        </span>
      )}
      {developerMode && (
        <span className="ins-port mono text-xs text-ink-2 max-[900px]:hidden">
          CDP：{ins.cdpPort ?? '—'}
          {ins.proxyPort ? ` · 代理：${ins.proxyPort}` : ''}
        </span>
      )}
      <span className="ins-actions">
        {actions.running && (
          <>
            <button
              type="button"
              className={btnGhostSm}
              disabled={busy}
              title={busy ? '操作进行中，请稍候' : undefined}
              onClick={(e) => {
                e.stopPropagation();
                actions.focus();
              }}
            >
              {INSTANCE_ROW_LABELS.focus}
            </button>
            <button
              type="button"
              className={btnGhostSm}
              disabled={busy}
              title={busy ? '操作进行中，请稍候' : undefined}
              onClick={(e) => {
                e.stopPropagation();
                actions.stop();
              }}
            >
              {INSTANCE_ROW_LABELS.stop}
            </button>
          </>
        )}
        {actions.canStart && (
          <button
            type="button"
            className={`${btnMint} btn-xs`}
            disabled={busy}
            title={busy ? '操作进行中，请稍候' : undefined}
            onClick={(e) => {
              e.stopPropagation();
              actions.start();
            }}
          >
            {INSTANCE_ROW_LABELS.start}
          </button>
        )}
        <button
          type="button"
          className={btnGhostSm}
          onClick={(e) => {
            e.stopPropagation();
            actions.openDetail();
          }}
        >
          {INSTANCE_ROW_LABELS.detail}
        </button>
        <OverflowMenu items={actions.menuItems} ariaLabel={`更多操作：${displayName}`} />
      </span>
    </div>
  );
}
