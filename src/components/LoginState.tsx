import { useCallback, useEffect, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { api, errorText } from '../api/client';
import type { Instance, LoginProfileView, SessionCapture, SessionStatusView } from '../api/types';
import { useStore } from '../store';
import { confirm } from './confirm';
import { Seg, btnGhostSm, btnPrimary } from './ui';

export const SESSION_POLICY_LABEL: Record<SessionCapture, string> = {
  off: '不保存',
  'first-login': '首次登录',
  always: '每次退出',
};

const SESSION_POLICY_EXPLAIN: Record<SessionCapture, string> = {
  off: '不保存登录态：每个新实例都需要重新登录',
  'first-login': '环境尚无登录态时，首个退出的实例自动保存；此后不再自动更新',
  always: '每个实例退出时都保存（后关闭的实例覆盖前一个）',
};

const POLICY_OPTIONS = [
  ['off', SESSION_POLICY_LABEL.off],
  ['first-login', SESSION_POLICY_LABEL['first-login']],
  ['always', SESSION_POLICY_LABEL.always],
] as const;

const fmtDT = (ts: number | null | undefined) => (ts ? new Date(ts).toLocaleString('zh-CN') : '—');

function shortId(id: string): string {
  return id.length > 14 ? `${id.slice(0, 10)}…${id.slice(-4)}` : id;
}

/** 环境登录态（文件快照 + Cookie 保险库）：3s 轮询 + 事件驱动刷新；数据未变不触发重渲染 */
export function useEnvLoginState(envId: string) {
  const [profile, setProfile] = useState<LoginProfileView | null>(null);
  const [session, setSession] = useState<SessionStatusView | null>(null);

  const refresh = useCallback(async () => {
    if (!envId) return;
    try {
      const [p, s] = await Promise.all([
        api.getLoginProfile(envId),
        api.getSession(envId).catch((): null => null),
      ]);
      setProfile((prev) => (JSON.stringify(prev) === JSON.stringify(p) ? prev : p));
      if (s) setSession((prev) => (JSON.stringify(prev) === JSON.stringify(s) ? prev : s));
    } catch {
      /* 环境不存在等场景静默，由页面主数据提示 */
    }
  }, [envId]);

  useEffect(() => {
    void refresh();
    let alive = true;
    let unlisten: (() => void) | undefined;
    listen('login-profile-changed', () => {
      void refresh();
    }).then((fn) => {
      // resolve 时组件可能已卸载：卸载则立即解绑，避免监听泄漏
      if (alive) unlisten = fn;
      else fn();
    });
    const t = setInterval(() => {
      if (!document.hidden) void refresh();
    }, 3000);
    return () => {
      alive = false;
      unlisten?.();
      clearInterval(t);
    };
  }, [refresh]);

  return { profile, session, refresh };
}

export function loginProfileStatus(profile: LoginProfileView): { label: string; cls: string } {
  if (profile.status === 'capturing') {
    return { label: '保存中', cls: 'bg-amber-fill/15 text-amber' };
  }
  if (profile.status === 'error') {
    return { label: '保存失败', cls: 'bg-coral-fill/15 text-coral' };
  }
  if (profile.snapshotVersion > 0) {
    return { label: '已保存登录 ✓', cls: 'bg-mint/15 text-run-text' };
  }
  return { label: '尚未保存登录态', cls: 'bg-surface-inset text-ink-2' };
}

/**
 * 打开登录实例（P2-2）：起一个实例 → 打开 defaultStartUrl（仅合法 http/https）→ 提示关窗自动保存。
 * create 的失败提示由 useInstanceActions 统一 toast；openTab 失败不阻塞主流程。
 */
export function OpenLoginInstanceButton({
  envId,
  create,
  disabled,
  emphasis = 'primary',
}: {
  envId: string;
  create: (envId: string, name?: string) => Promise<Instance | null>;
  disabled?: boolean;
  /** primary = 尚未保存/保存失败时的唯一主动作；ghost = 已保存登录时的弱化入口 */
  emphasis?: 'primary' | 'ghost';
}) {
  const showToast = useStore((s) => s.showToast);
  const [busy, setBusy] = useState(false);

  const open = async () => {
    if (busy || disabled) return;
    setBusy(true);
    try {
      const created = await create(envId);
      if (!created) return;
      let settings = useStore.getState().settings;
      if (!settings) {
        await useStore.getState().fetchSettings();
        settings = useStore.getState().settings;
      }
      const url = settings?.defaultStartUrl?.trim() ?? '';
      if (/^https?:\/\//i.test(url)) {
        try {
          await api.openTab(created.id, url);
        } catch {
          /* 打开起始页失败不阻塞主流程：实例已启动，仍可手动导航登录 */
        }
      }
      showToast('ok', '已打开登录实例：登录完成后关闭窗口即自动保存');
    } catch {
      /* create 的失败已由其内部 toast；这里只兜底防止异常穿透 */
    } finally {
      setBusy(false);
    }
  };

  return (
    <button
      className={emphasis === 'primary' ? btnPrimary : btnGhostSm}
      disabled={busy || disabled}
      onClick={() => void open()}
    >
      {busy ? '打开中…' : '打开登录实例'}
    </button>
  );
}

/** 登录态两层摘要：文件快照信息 + Cookie 保险库（代 / 历史代） */
export function LoginStateSummary({
  profile,
  session,
}: {
  profile: LoginProfileView;
  session: SessionStatusView | null;
}) {
  return (
    <div className="space-y-1.5 text-xs text-ink-2">
      <p className="leading-5">
        <span className="text-ink-2">文件快照：</span>
        {profile.snapshotVersion > 0 ? (
          <>
            已登录 <span className="font-medium text-run-text">v{profile.snapshotVersion}</span>
            {' · '}最近捕获 {fmtDT(profile.lastCapturedAt)}
            {' · '}
            {profile.instancesUsing} 个实例使用
          </>
        ) : (
          '未保存（在任一实例中登录后关闭即可自动保存）'
        )}
      </p>
      {session ? (
        <>
          <p className="leading-5">
            <span className="text-ink-2">Cookie 保险库：</span>
            {session.cookieCount} 条 Cookie
            {' · '}第 {session.generation} 代
            {session.exportedAt ? ` · 导出于 ${fmtDT(session.exportedAt)}` : ''}
            {session.sourceInstanceId && (
              <>
                {' · '}来源实例 <span className="font-mono text-xs">{shortId(session.sourceInstanceId)}</span>
              </>
            )}
          </p>
          {session.history.length > 0 && (
            <div className="flex flex-wrap items-center gap-1.5 pt-0.5">
              <span className="text-xs text-ink-2">历史代：</span>
              {session.history.map((h) => (
                <span
                  key={h.generation}
                  className="rounded-full bg-surface-inset px-2 py-0.5 text-xs text-ink-2"
                  title={`来源实例：${h.sourceInstanceId ?? '—'} · 导出于 ${fmtDT(h.exportedAt)}`}
                >
                  第 {h.generation} 代 · {h.cookieCount} 条 Cookie · {fmtDT(h.exportedAt)}
                </span>
              ))}
            </div>
          )}
        </>
      ) : (
        <p className="leading-5">
          <span className="text-ink-2">Cookie 保险库：</span>读取中…
        </p>
      )}
      {profile.status === 'error' && (
        <p className="text-coral">上次登录态保存失败，重新登录一次即可恢复</p>
      )}
    </div>
  );
}

/** 登录态回写策略（PATCH 环境 sessionCapture）；解析说明见 SESSION_POLICY_EXPLAIN */
export function SessionPolicyControl({
  envId,
  value,
  onSaved,
}: {
  envId: string;
  value: SessionCapture;
  onSaved?: () => void;
}) {
  const fetchEnvs = useStore((s) => s.fetchEnvs);
  const showToast = useStore((s) => s.showToast);
  const [saving, setSaving] = useState(false);

  const change = async (next: SessionCapture) => {
    if (next === value || saving) return;
    setSaving(true);
    try {
      await api.updateEnvironment(envId, { sessionCapture: next });
      showToast('ok', `登录态策略已更新为「${SESSION_POLICY_LABEL[next]}」`);
      await fetchEnvs();
      onSaved?.();
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div>
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-xs font-medium text-ink">回写策略</span>
        <Seg<SessionCapture> ariaLabel="登录态回写策略" value={value} options={POLICY_OPTIONS} onChange={(v) => void change(v)} />
        {saving && <span className="text-xs text-ink-2">保存中…</span>}
      </div>
      <p className="mt-1.5 text-xs leading-4 text-ink-2">{SESSION_POLICY_EXPLAIN[value]}</p>
      <p className="mt-1 text-xs leading-4 text-ink-2">
        单会话站点多实例共享同一登录态可能互踢；需要独立会话时把策略设为「不保存」，或每环境只开一个实例。
      </p>
    </div>
  );
}

/** 重置环境登录态（文件快照 + Cookie 保险库） */
export function LoginResetButton({
  envId,
  disabled,
  onDone,
}: {
  envId: string;
  disabled?: boolean;
  onDone?: () => void | Promise<void>;
}) {
  const showToast = useStore((s) => s.showToast);
  const [busy, setBusy] = useState(false);

  const reset = async () => {
    if (
      !(await confirm({
        title: '重置登录态',
        message: ['环境登录态将被清空（Cookie 保险库 + 文件快照）。', '已创建实例不受影响。确定重置？'],
        confirmText: '重置',
      }))
    ) {
      return;
    }
    setBusy(true);
    try {
      await api.resetLoginProfile(envId);
      showToast('ok', '已重置');
      await onDone?.();
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <button className={btnGhostSm} disabled={disabled || busy} onClick={() => void reset()}>
      {busy ? '重置中…' : '重置登录态'}
    </button>
  );
}

/** 回滚 Cookie 保险库到历史代（仅 Cookie 层，文件快照保留当前） */
export function SessionRestoreControl({
  envId,
  history,
  onDone,
}: {
  envId: string;
  history: SessionStatusView['history'];
  onDone?: () => void | Promise<void>;
}) {
  const showToast = useStore((s) => s.showToast);
  const [gen, setGen] = useState<number | ''>('');
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (history.length === 0) {
      setGen('');
      return;
    }
    setGen((prev) => (prev !== '' && history.some((h) => h.generation === prev) ? prev : history[0].generation));
  }, [history]);

  if (history.length === 0) return null;

  const restore = async () => {
    if (gen === '' || busy) return;
    if (
      !(await confirm({
        title: `回滚 Cookie 第 ${gen} 代`,
        message: [
          `将把 Cookie 保险库回滚到第 ${gen} 代（${history.find((h) => h.generation === gen)?.cookieCount ?? 0} 条 Cookie）。`,
          '仅回滚 Cookie 层，文件快照保留当前；已创建实例不受影响。确定回滚？',
        ],
        confirmText: '回滚',
      }))
    ) {
      return;
    }
    setBusy(true);
    try {
      await api.restoreSession(envId, gen);
      showToast('ok', `已回滚到第 ${gen} 代 Cookie`);
      await onDone?.();
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-wrap items-center gap-1.5">
      <span className="text-xs text-ink-2">回滚 Cookie 历史代</span>
      <select
        className="rounded-xl bg-surface-inset px-2.5 py-1.5 text-xs font-semibold outline-none ring-1 ring-hairline"
        value={gen}
        onChange={(e) => setGen(Number(e.target.value))}
      >
        {history.map((h) => (
          <option key={h.generation} value={h.generation}>
            第 {h.generation} 代（{h.cookieCount} 条 Cookie · {fmtDT(h.exportedAt)}）
          </option>
        ))}
      </select>
      <button className={btnGhostSm} disabled={busy || gen === ''} onClick={() => void restore()}>
        {busy ? '回滚中…' : '回滚'}
      </button>
      <span className="text-xs text-ink-2">仅回滚 Cookie 层，文件层保留当前</span>
    </div>
  );
}
