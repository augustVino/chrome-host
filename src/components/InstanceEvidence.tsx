import { useCallback, useEffect, useRef, useState } from 'react';
import { api, errorText } from '../api/client';
import type { DiagnosticsMeta, InstanceConsoleEntry, InstanceNetworkEntry } from '../api/types';
import { btnGhostSm } from './ui';

const fmtTime = (ts: number | null | undefined) =>
  typeof ts === 'number' ? new Date(ts).toLocaleTimeString('zh-CN', { hour12: false }) : '—';

/** 单次查询上限（与观察条徽标 N+ 判据共用；后端环容量 console 500 / network 1000） */
export const EVIDENCE_LIMIT = 200;

/** 供观察条（异常徽标）消费的摘要：同一份 console/network 请求结果，避免两处重复请求 */
export interface EvidenceSummary {
  errors: number;
  failed: number;
  loading: boolean;
  loaded: boolean;
  err: string | null;
}

/** 证据边界（dropped / since / live）逐项披露：没采到 ≠ 没发生，不隐藏也不编造 0 */
function metaText(meta: DiagnosticsMeta, kind: 'console' | 'network'): string {
  const dropped = meta.dropped ?? 0;
  const parts: string[] = [
    meta.since == null
      ? '尚未开始采集（诊断监听未运行）'
      : `采集自 ${fmtTime(meta.since)}`,
    `环容量 ${meta.capacity ?? 0}`,
    `已丢弃 ${dropped} 条${dropped > 0 ? '（环溢出，历史证据不完整）' : ''}`,
  ];
  if (kind === 'network' && meta.scope) parts.push('仅含已完成请求');
  if (meta.live === false) parts.push('实时采集未就绪 / 已断开，当前数据可能为空');
  return `${kind === 'console' ? 'console' : 'network'} 证据边界：${parts.join(' · ')}`;
}

function metaWarn(meta: DiagnosticsMeta): boolean {
  return (meta.dropped ?? 0) > 0 || meta.live === false || meta.since == null;
}

/**
 * 浏览器侧进程内证据：console 错误 + 失败请求 + 当前页截图（按需加载）。
 * 数据源为三个常驻诊断端点，零新后端；实例重启即清，打开/刷新按钮重拉。
 *
 * 默认自持数据（环境详情页展开诊断沿用既有行为）；工作台「观察」段由观察条传入
 * refreshSignal 触发刷新、并订阅 onSummary 复用同一份结果渲染异常徽标（不重复请求）。
 */
export function InstanceEvidence({
  insId,
  running,
  onClose,
  refreshSignal = 0,
  showScreenshot = true,
  hideRefresh = false,
  onSummary,
}: {
  insId: string;
  running: boolean;
  onClose?: () => void;
  /** 外部手动刷新信号：值变化时重拉 console / network（初始值不触发，避免挂载重复请求） */
  refreshSignal?: number;
  /** 工作台观察条已单独展示截图时置 false，避免重复拉取 / 重复展示 */
  showScreenshot?: boolean;
  /** 由外部（观察条「刷新检查」）接管刷新时隐藏本块自带的刷新按钮 */
  hideRefresh?: boolean;
  /** 结果摘要回调：异常徽标复用同一份数据 */
  onSummary?: (s: EvidenceSummary) => void;
}) {
  const [loading, setLoading] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [errors, setErrors] = useState<InstanceConsoleEntry[]>([]);
  const [failed, setFailed] = useState<InstanceNetworkEntry[]>([]);
  const [errorsMeta, setErrorsMeta] = useState<DiagnosticsMeta | null>(null);
  const [failedMeta, setFailedMeta] = useState<DiagnosticsMeta | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [shot, setShot] = useState<string | null>(null);
  const [shotLoading, setShotLoading] = useState(false);
  const [shotErr, setShotErr] = useState<string | null>(null);

  // 过期响应忽略：每次请求递增序号，卸载 / 切换实例 / 状态变化时旧响应自动作废
  const loadSeq = useRef(0);
  const shotSeq = useRef(0);
  const lastRefresh = useRef(refreshSignal);

  const load = useCallback(async () => {
    if (!running) return;
    const seq = ++loadSeq.current;
    setLoading(true);
    setErr(null);
    try {
      const [c, n] = await Promise.all([
        api.getInstanceConsole(insId, 'error', EVIDENCE_LIMIT),
        api.getInstanceNetwork(insId, true, EVIDENCE_LIMIT),
      ]);
      if (seq !== loadSeq.current) return;
      setErrors(c.entries ?? []);
      setErrorsMeta(c.meta ?? null);
      setFailed(n.entries ?? []);
      setFailedMeta(n.meta ?? null);
      setLoaded(true);
    } catch (e) {
      if (seq !== loadSeq.current) return;
      setErr(errorText(e));
    } finally {
      if (seq === loadSeq.current) setLoading(false);
    }
  }, [insId, running]);

  useEffect(() => {
    loadSeq.current += 1;
    shotSeq.current += 1;
    setLoaded(false);
    setErrors([]);
    setFailed([]);
    setErrorsMeta(null);
    setFailedMeta(null);
    setShot(null);
    setShotErr(null);
    setErr(null);
    setLoading(false);
    setShotLoading(false);
    if (running) void load();
  }, [insId, running, load]);

  // 外部刷新信号（观察条「刷新检查」）：初始值不触发，避免挂载时双请求
  useEffect(() => {
    if (refreshSignal === lastRefresh.current) return;
    lastRefresh.current = refreshSignal;
    if (running) void load();
  }, [refreshSignal, running, load]);

  // 卸载时作废在途响应
  useEffect(
    () => () => {
      loadSeq.current += 1;
      shotSeq.current += 1;
    },
    [],
  );

  useEffect(() => {
    onSummary?.({
      errors: errors.length,
      failed: failed.length,
      loading,
      loaded,
      err,
    });
  }, [errors, failed, loading, loaded, err, onSummary]);

  const loadShot = useCallback(async () => {
    if (!running) return;
    const seq = ++shotSeq.current;
    setShotLoading(true);
    setShotErr(null);
    try {
      const s = await api.getInstanceScreenshot(insId);
      if (seq !== shotSeq.current) return;
      setShot(s.data);
    } catch (e) {
      if (seq !== shotSeq.current) return;
      setShotErr(errorText(e));
    } finally {
      if (seq === shotSeq.current) setShotLoading(false);
    }
  }, [insId, running]);

  return (
    <div className="mt-2 w-full rounded-2xl bg-surface-inset p-3">
      <div className="mb-2 flex flex-wrap items-center gap-2">
        <span className="text-xs font-medium text-ink">浏览器证据</span>
        <span className="text-xs text-ink-2">
          console 错误 / 失败请求{showScreenshot ? ' / 当前页截图' : ''}（进程内态，实例重启即清）
        </span>
        <div className="ml-auto flex gap-1.5">
          {running && !hideRefresh && (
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
        <p className="text-xs text-ink-2">启动后可观察 console / 网络证据。</p>
      ) : (
        <>
          {err && <p className="text-xs text-coral">{err}</p>}
          {loading && !loaded && <p className="text-xs text-ink-2">读取中…</p>}
          {!err && (loaded || !loading) && (
            <div className="flex flex-wrap items-start gap-3">
              {showScreenshot && (
                <div className="w-64 shrink-0 space-y-1.5">
                  {shot ? (
                    <img
                      src={`data:image/png;base64,${shot}`}
                      alt="实例当前页面截图"
                      className="w-full rounded-xl ring-1 ring-hairline"
                    />
                  ) : (
                    <div className="flex w-full items-center justify-center rounded-xl bg-surface-card px-2 py-8 text-center text-xs text-ink-2 ring-1 ring-hairline">
                      {shotErr ?? '尚未加载截图'}
                    </div>
                  )}
                  <button className={btnGhostSm} disabled={shotLoading} onClick={() => void loadShot()}>
                    {shotLoading ? '截图加载中…' : shot ? '刷新截图' : '加载截图'}
                  </button>
                </div>
              )}
              <div className="min-w-0 flex-1 space-y-2">
                <div id={`instance-evidence-console-${insId}`}>
                  <p className="text-xs font-medium text-ink-2">
                    console 错误（最近 {errors.length} 条{errors.length >= EVIDENCE_LIMIT ? '，已达查询上限' : ''}）
                  </p>
                  {errorsMeta && (
                    <details className="mt-0.5 group">
                      <summary className="flex cursor-pointer select-none list-none items-center gap-1 text-xs text-ink-2">
                        <span className="text-xs transition-transform group-open:rotate-90" aria-hidden>
                          ▶
                        </span>
                        诊断详情
                        {metaWarn(errorsMeta) && <span className="text-amber">证据边界异常</span>}
                      </summary>
                      <p
                        className={`mt-1 text-xs leading-5 ${
                          metaWarn(errorsMeta) ? 'text-amber' : 'text-ink-2'
                        }`}
                      >
                        {metaText(errorsMeta, 'console')}
                      </p>
                    </details>
                  )}
                  {errors.length === 0 ? (
                    <p className="text-xs text-ink-2">无</p>
                  ) : (
                    <ul className="max-h-28 space-y-0.5 overflow-y-auto font-mono text-xs leading-4 text-ink-2">
                      {errors.map((e, i) => (
                        <li key={i} className="truncate" title={`${e.source}: ${e.text}`}>
                          {fmtTime(e.ts)} [{e.source}] {e.text}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
                <div id={`instance-evidence-network-${insId}`}>
                  <p className="text-xs font-medium text-ink-2">
                    失败请求（失败或 HTTP≥400，最近 {failed.length} 条
                    {failed.length >= EVIDENCE_LIMIT ? '，已达查询上限' : ''}）
                  </p>
                  {failedMeta && (
                    <details className="mt-0.5 group">
                      <summary className="flex cursor-pointer select-none list-none items-center gap-1 text-xs text-ink-2">
                        <span className="text-xs transition-transform group-open:rotate-90" aria-hidden>
                          ▶
                        </span>
                        诊断详情
                        {metaWarn(failedMeta) && <span className="text-amber">证据边界异常</span>}
                      </summary>
                      <p
                        className={`mt-1 text-xs leading-5 ${
                          metaWarn(failedMeta) ? 'text-amber' : 'text-ink-2'
                        }`}
                      >
                        {metaText(failedMeta, 'network')}
                      </p>
                    </details>
                  )}
                  {failed.length === 0 ? (
                    <p className="text-xs text-ink-2">无</p>
                  ) : (
                    <ul className="max-h-28 space-y-0.5 overflow-y-auto font-mono text-xs leading-4 text-ink-2">
                      {failed.map((f, i) => (
                        <li key={i} className="truncate" title={f.url}>
                          {fmtTime(f.ts)} {f.method} {f.status ?? `失败(${f.error ?? '?'})`} {f.url}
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
