import { useCallback, useEffect, useState } from 'react';
import { api, errorText } from '../api/client';
import type { InstanceConsoleEntry, InstanceNetworkEntry } from '../api/types';
import { btnGhostSm } from './ui';

const fmtTime = (ts: number) => new Date(ts).toLocaleTimeString();

/**
 * 浏览器侧进程内证据：console 错误 + 失败请求 + 当前页截图（按需加载）。
 * 数据源为三个常驻诊断端点，零新后端；实例重启即清，打开/刷新按钮重拉。
 */
export function InstanceEvidence({
  insId,
  running,
  onClose,
}: {
  insId: string;
  running: boolean;
  onClose?: () => void;
}) {
  const [loading, setLoading] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [errors, setErrors] = useState<InstanceConsoleEntry[]>([]);
  const [failed, setFailed] = useState<InstanceNetworkEntry[]>([]);
  const [err, setErr] = useState<string | null>(null);
  const [shot, setShot] = useState<string | null>(null);
  const [shotLoading, setShotLoading] = useState(false);
  const [shotErr, setShotErr] = useState<string | null>(null);

  const load = useCallback(async () => {
    if (!running) return;
    setLoading(true);
    setErr(null);
    try {
      const [c, n] = await Promise.all([
        api.getInstanceConsole(insId, 'error', 50),
        api.getInstanceNetwork(insId, true, 50),
      ]);
      setErrors(c.entries ?? []);
      setFailed(n.entries ?? []);
      setLoaded(true);
    } catch (e) {
      setErr(errorText(e));
    } finally {
      setLoading(false);
    }
  }, [insId, running]);

  useEffect(() => {
    setLoaded(false);
    setErrors([]);
    setFailed([]);
    setShot(null);
    setShotErr(null);
    setErr(null);
    if (running) void load();
  }, [insId, running, load]);

  const loadShot = useCallback(async () => {
    setShotLoading(true);
    setShotErr(null);
    try {
      const s = await api.getInstanceScreenshot(insId);
      setShot(s.data);
    } catch (e) {
      setShotErr(errorText(e));
    } finally {
      setShotLoading(false);
    }
  }, [insId]);

  return (
    <div className="mt-2 w-full rounded-2xl bg-surface-inset p-3">
      <div className="mb-2 flex flex-wrap items-center gap-2">
        <span className="text-xs font-medium text-ink">浏览器证据</span>
        <span className="text-[11px] text-ink-3">console 错误 / 失败请求 / 当前页截图（进程内态，实例重启即清）</span>
        <div className="ml-auto flex gap-1.5">
          {running && (
            <button className={btnGhostSm} disabled={loading} onClick={() => void load()}>
              {loading ? '读取中…' : '刷新'}
            </button>
          )}
          {onClose && (
            <button className={btnGhostSm} onClick={onClose}>
              收起
            </button>
          )}
        </div>
      </div>
      {!running ? (
        <p className="text-xs text-ink-3">实例未运行：进程内 console / 网络证据不可用（重启即清）。</p>
      ) : (
        <>
          {err && <p className="text-xs text-coral">{err}</p>}
          {loading && !loaded && <p className="text-xs text-ink-3">读取中…</p>}
          {!err && (loaded || !loading) && (
            <div className="flex flex-wrap items-start gap-3">
              <div className="w-64 shrink-0 space-y-1.5">
                {shot ? (
                  <img
                    src={`data:image/png;base64,${shot}`}
                    alt="实例当前页面截图"
                    className="w-full rounded-xl ring-1 ring-hairline"
                  />
                ) : (
                  <div className="flex w-full items-center justify-center rounded-xl bg-surface-card px-2 py-8 text-center text-[11px] text-ink-3 ring-1 ring-hairline">
                    {shotErr ?? '尚未加载截图'}
                  </div>
                )}
                <button className={btnGhostSm} disabled={shotLoading} onClick={() => void loadShot()}>
                  {shotLoading ? '截图加载中…' : shot ? '刷新截图' : '加载截图'}
                </button>
              </div>
              <div className="min-w-0 flex-1 space-y-2">
                <div>
                  <p className="text-[11px] font-medium text-ink-2">console 错误（最近 {errors.length} 条）</p>
                  {errors.length === 0 ? (
                    <p className="text-[11px] text-ink-3">无</p>
                  ) : (
                    <ul className="max-h-28 space-y-0.5 overflow-y-auto font-mono text-[11px] leading-4 text-ink-2">
                      {errors.map((e, i) => (
                        <li key={i} className="truncate" title={`${e.source}: ${e.text}`}>
                          {fmtTime(e.ts)} [{e.source}] {e.text}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
                <div>
                  <p className="text-[11px] font-medium text-ink-2">
                    失败请求（失败或 HTTP≥400，最近 {failed.length} 条）
                  </p>
                  {failed.length === 0 ? (
                    <p className="text-[11px] text-ink-3">无</p>
                  ) : (
                    <ul className="max-h-28 space-y-0.5 overflow-y-auto font-mono text-[11px] leading-4 text-ink-2">
                      {failed.map((f, i) => (
                        <li key={i} className="truncate" title={f.url}>
                          {fmtTime(f.ts)} {f.method} {f.status ?? `FAIL(${f.error ?? '?'})`} {f.url}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              </div>
            </div>
          )}
        </>
      )}
    </div>
  );
}
