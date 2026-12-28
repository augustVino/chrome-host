import { useCallback, useEffect, useRef, useState } from 'react';
import { Link, useNavigate } from 'react-router-dom';
import type { Instance } from '../api/types';
import { useStore } from '../store';
import { EmptyState, PageHeader, StatusDot, btnGhostSm, btnQuietDanger } from '../components/ui';
import { usePageEnter } from '../motion/hooks';
import { useInstanceActions } from '../hooks/useInstanceActions';
import { confirmDeleteInstance } from '../lib/instanceDelete';

/** 全局实例视图（轻量列表，非重表格） */
export default function InstancesPage() {
  const { envs, instancesByEnv, fetchEnvs, fetchInstances } = useStore();
  const navigate = useNavigate();
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const root = useRef<HTMLDivElement>(null);
  usePageEnter(root);
  const { busy, run } = useInstanceActions({ staleQuiet: false });

  const remove = useCallback(
    async (ins: Instance, label: string) => {
      if (!(await confirmDeleteInstance(label))) return;
      await run(ins, 'delete');
    },
    [run],
  );

  useEffect(() => {
    fetchEnvs().then(() => {
      useStore.getState().envs.forEach((e) => fetchInstances(e.id));
    });
  }, [fetchEnvs, fetchInstances]);

  const rows = envs.flatMap((env) =>
    (instancesByEnv[env.id] ?? []).map((ins) => ({ env, ins })),
  );

  const toggle = (envId: string) => setExpanded((m) => ({ ...m, [envId]: !m[envId] }));

  return (
    <div ref={root} className="mx-auto max-w-4xl">
      <PageHeader
        title="All Instances"
        sub={`${rows.length} 个实例 · ${rows.filter((r) => r.ins.status === 'running').length} running`}
      />

      {rows.length === 0 ? (
        <EmptyState title="No instances" desc="还没有任何 Chrome 实例。前往 Environments 创建。" />
      ) : (
        <ul className="space-y-3">
          {envs.map((env) => {
            const list = instancesByEnv[env.id] ?? [];
            if (list.length === 0) return null;
            const open = expanded[env.id] ?? true;
            return (
              <li key={env.id} className="gcard row-in">
                <button
                  className="flex w-full items-center gap-2 px-4 py-2.5 text-left"
                  onClick={() => toggle(env.id)}
                >
                  <span className={`text-[10px] text-ink-3 transition ${open ? 'rotate-90' : ''}`}>▶</span>
                  <span className="text-sm font-medium text-ink">{env.name}</span>
                  <span className="text-xs text-ink-3">{list.length} instances</span>
                </button>
                {open && (
                  <ul className="border-t border-hairline-soft">
                    {list.map((ins, idx) => (
                      <li
                        key={ins.id}
                        className="flex cursor-pointer items-center gap-3 border-b border-hairline-soft px-4 py-2 last:border-0 hover:bg-ink/5"
                        onClick={(e) => {
                          if ((e.target as HTMLElement).closest('a,button,select,input,textarea')) return;
                          navigate(`/instances/${ins.id}`);
                        }}
                      >
                        <StatusDot status={ins.status} className="w-24" />
                        <Link
                          to={`/instances/${ins.id}`}
                          className="w-24 truncate text-sm text-ink hover:underline"
                        >
                          {ins.name || `Chrome #${idx + 1}`}
                        </Link>
                        <span className="text-xs text-ink-3">{env.name}</span>
                        <span className="ml-auto font-mono text-xs text-ink-3">
                          {ins.cdpPort ?? '—'}
                        </span>
                        <span className="flex items-center gap-1">
                          <Link to={`/instances/${ins.id}`} className={btnGhostSm}>
                            打开
                          </Link>
                          {ins.status === 'running' && (
                            <>
                              <button
                                className={btnGhostSm}
                                disabled={busy.has(ins.id)}
                                onClick={() => void run(ins, 'cdp')}
                              >
                                Copy CDP
                              </button>
                              <button
                                className={btnGhostSm}
                                disabled={busy.has(ins.id)}
                                onClick={() => void run(ins, 'restart', { okText: false })}
                              >
                                Restart
                              </button>
                              <button
                                className={btnGhostSm}
                                disabled={busy.has(ins.id)}
                                onClick={() => void run(ins, 'stop', { okText: false })}
                              >
                                Stop
                              </button>
                            </>
                          )}
                          {(ins.status === 'stopped' || ins.status === 'error') && (
                            <button
                              className={btnGhostSm}
                              disabled={busy.has(ins.id)}
                              onClick={() => void run(ins, 'start')}
                            >
                              Start
                            </button>
                          )}
                          {ins.status !== 'running' && ins.status !== 'starting' && (
                            <button
                              className={btnQuietDanger}
                              disabled={busy.has(ins.id)}
                              onClick={() =>
                                void remove(ins, ins.name?.trim() || `Chrome #${idx + 1}`)
                              }
                            >
                              删除
                            </button>
                          )}
                        </span>
                      </li>
                    ))}
                  </ul>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
