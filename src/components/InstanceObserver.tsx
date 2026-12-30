import { useCallback, useEffect, useRef, useState } from 'react';
import { api, errorText, RequestError } from '../api/client';
import type { Instance, InstanceTab } from '../api/types';
import { copyText } from '../lib/clipboard';
import { useStore } from '../store';
import { qMode } from '../motion/quality';
import { btnGhostSm } from './ui';
import { EVIDENCE_LIMIT, InstanceEvidence, type EvidenceSummary } from './InstanceEvidence';

const MAX_TABS = 5;
const EMPTY_SUMMARY: EvidenceSummary = {
  errors: 0,
  failed: 0,
  loading: false,
  loaded: false,
  err: null,
};

/** 截图 data URL：按后端返回的 format 拼 mime（png/jpeg…，未知值按 image/<format> 处理） */
function shotSrc(format: string | undefined, data: string): string {
  const f = (format ?? 'png').trim().toLowerCase();
  const mime = f === 'jpg' ? 'image/jpeg' : f.startsWith('image/') ? f : `image/${f}`;
  return `data:${mime};base64,${data}`;
}

/** 截图失败的中文说明：保留后端具体原因（超时 / 无 http 页面 / 未就绪），不裸抛英文错误码 */
function shotErrText(e: unknown): string {
  if (e instanceof RequestError) {
    if (e.code === 'DIAGNOSTICS_UNAVAILABLE') {
      return `截图不可用：${e.message || '实例未就绪或暂无 http 页面'}`;
    }
    if (e.code === 'INSTANCE_NOT_RUNNING') return '截图不可用：实例未运行';
  }
  return `截图不可用：${errorText(e)}`;
}

/**
 * 实例观察条（P2-3 / P2-4）：标签页列表 + 截图缩略图 + 异常徽标 + 浏览器证据区。
 * 仅在工作台「观察」段挂载时按需拉取一次，全部手动刷新，禁止轮询；
 * console / network 证据只由内部的 InstanceEvidence 请求一次，徽标复用其摘要（不重复请求）。
 */
export function InstanceObserver({ ins }: { ins: Instance }) {
  const showToast = useStore((s) => s.showToast);
  const running = ins.status === 'running';

  // ── 标签页（按需） ──
  const [tabs, setTabs] = useState<InstanceTab[] | null>(null);
  const [tabsLoading, setTabsLoading] = useState(false);
  const [tabsErr, setTabsErr] = useState<string | null>(null);
  const [tabsExpanded, setTabsExpanded] = useState(false);
  const tabsSeq = useRef(0);

  // ── 截图（按需 + 手动刷新） ──
  const [shot, setShot] = useState<{ format: string; data: string } | null>(null);
  const [shotLoading, setShotLoading] = useState(false);
  const [shotErr, setShotErr] = useState<string | null>(null);
  const shotSeq = useRef(0);

  // ── 异常徽标（复用 InstanceEvidence 的 console / network 结果） ──
  const [summary, setSummary] = useState<EvidenceSummary>(EMPTY_SUMMARY);
  const [refreshTick, setRefreshTick] = useState(0);

  const loadTabs = useCallback(async () => {
    if (!running) return;
    const seq = ++tabsSeq.current;
    setTabsLoading(true);
    setTabsErr(null);
    try {
      const list = await api.listTabs(ins.id);
      if (seq !== tabsSeq.current) return;
      setTabs(Array.isArray(list) ? list : []);
    } catch (e) {
      if (seq !== tabsSeq.current) return;
      setTabs(null);
      setTabsErr(errorText(e));
    } finally {
      if (seq === tabsSeq.current) setTabsLoading(false);
    }
  }, [ins.id, running]);

  const loadShot = useCallback(async () => {
    if (!running) return;
    const seq = ++shotSeq.current;
    setShotLoading(true);
    setShotErr(null);
    try {
      const s = await api.getInstanceScreenshot(ins.id);
      if (seq !== shotSeq.current) return;
      setShot({ format: s.format, data: s.data });
    } catch (e) {
      if (seq !== shotSeq.current) return;
      setShotErr(shotErrText(e));
    } finally {
      if (seq === shotSeq.current) setShotLoading(false);
    }
  }, [ins.id, running]);

  // 进入观察段 / 实例状态变化时重置：仅 running 时首次拉取；停止时清空并显示占位
  useEffect(() => {
    tabsSeq.current += 1;
    shotSeq.current += 1;
    setTabs(null);
    setTabsErr(null);
    setTabsLoading(false);
    setTabsExpanded(false);
    setShot(null);
    setShotErr(null);
    setShotLoading(false);
    setSummary(EMPTY_SUMMARY);
    if (running) {
      void loadTabs();
      void loadShot();
    }
  }, [ins.id, running, loadTabs, loadShot]);

  // 卸载 / 切换实例时作废在途响应
  useEffect(
    () => () => {
      tabsSeq.current += 1;
      shotSeq.current += 1;
    },
    [],
  );

  const handleSummary = useCallback((s: EvidenceSummary) => {
    setSummary((prev) =>
      prev.errors === s.errors &&
      prev.failed === s.failed &&
      prev.loading === s.loading &&
      prev.loaded === s.loaded &&
      prev.err === s.err
        ? prev
        : s,
    );
  }, []);

  const refreshCheck = () => {
    if (!running) return;
    setRefreshTick((v) => v + 1);
  };

  const scrollToEvidence = (kind: 'console' | 'network') => {
    const el = document.getElementById(`instance-evidence-${kind}-${ins.id}`);
    el?.scrollIntoView({
      block: 'center',
      behavior: qMode() === 'static' ? 'auto' : 'smooth',
    });
  };

  const copyUrl = async (url: string) => {
    try {
      await copyText(url);
      showToast('ok', '已复制 URL');
    } catch (e) {
      showToast('err', errorText(e));
    }
  };

  const showErrors = running && summary.errors > 0;
  const showFailed = running && summary.failed > 0;
  const errorsAtLimit = summary.errors >= EVIDENCE_LIMIT;
  const failedAtLimit = summary.failed >= EVIDENCE_LIMIT;
  const visibleTabs = tabs ? (tabsExpanded ? tabs : tabs.slice(0, MAX_TABS)) : [];

  return (
    <section className="gcard p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-sm font-medium text-ink">实例观察</h2>
        <span className="text-[11px] text-ink-3">最近数据 · 可手动刷新</span>
        {showErrors && (
          <button
            type="button"
            className="rounded-full bg-coral/15 px-2 py-0.5 text-[11px] font-bold text-coral transition hover:bg-coral/25"
            title={`站点自身 console error，不是 chrome-host 故障；${
              errorsAtLimit ? `至少 ${EVIDENCE_LIMIT} 条（已到查询上限）` : '点击查看证据'
            }`}
            onClick={() => scrollToEvidence('console')}
          >
            站点报错 {summary.errors}
            {errorsAtLimit ? '+' : ''}
          </button>
        )}
        {showFailed && (
          <button
            type="button"
            className="rounded-full bg-coral/15 px-2 py-0.5 text-[11px] font-bold text-coral transition hover:bg-coral/25"
            title={`站点自身失败请求（失败或 HTTP≥400），不是 chrome-host 故障；${
              failedAtLimit ? `至少 ${EVIDENCE_LIMIT} 条（已到查询上限）` : '点击查看证据'
            }`}
            onClick={() => scrollToEvidence('network')}
          >
            请求失败 {summary.failed}
            {failedAtLimit ? '+' : ''}
          </button>
        )}
        <div className="ml-auto flex items-center gap-1.5">
          <button className={btnGhostSm} disabled={!running || summary.loading} onClick={refreshCheck}>
            {summary.loading ? '检查中…' : '刷新检查'}
          </button>
        </div>
      </div>

      {!running ? (
        <div className="mt-3 rounded-2xl bg-surface-inset p-3 text-xs text-ink-3">
          实例未运行：截图不可用，标签页暂不可读取；启动后可查看。
        </div>
      ) : (
        <div className="mt-3 flex flex-wrap items-start gap-3">
          <div className="min-w-[16rem] flex-1 rounded-2xl bg-surface-inset p-3">
            <div className="flex items-center gap-2">
              <p className="text-[11px] font-medium text-ink-2">
                当前标签页{tabs ? `（${tabs.length}）` : ''}
              </p>
              <button
                type="button"
                className="ml-auto text-[11px] text-ink-3 transition hover:text-ink-2"
                disabled={tabsLoading}
                onClick={() => void loadTabs()}
              >
                {tabsLoading ? '读取中…' : '刷新标签页'}
              </button>
            </div>
            {tabsLoading && tabs === null ? (
              <p className="mt-1.5 text-xs text-ink-3">读取中…</p>
            ) : tabsErr ? (
              <p className="mt-1.5 text-xs text-ink-3" title={tabsErr}>
                读取失败
              </p>
            ) : tabs === null ? (
              <p className="mt-1.5 text-xs text-ink-3">尚未读取</p>
            ) : tabs.length === 0 ? (
              <p className="mt-1.5 text-xs text-ink-3">暂无页面标签</p>
            ) : (
              <>
                <ul className="mt-1.5 space-y-1.5">
                  {visibleTabs.map((t) => (
                    <li key={t.id} className="flex items-baseline gap-2">
                      <span className="min-w-0 flex-1">
                        <span className="block truncate text-xs text-ink" title={t.title}>
                          {t.title || '（无标题）'}
                        </span>
                        <span
                          className="block truncate font-mono text-[10.5px] text-ink-3"
                          title={t.url}
                        >
                          {t.url}
                        </span>
                      </span>
                      <button
                        type="button"
                        className="shrink-0 text-[10.5px] text-ink-3 transition hover:text-ink-2"
                        aria-label={`复制标签页 URL ${t.url}`}
                        onClick={() => void copyUrl(t.url)}
                      >
                        复制 URL
                      </button>
                    </li>
                  ))}
                </ul>
                {tabs.length > MAX_TABS && (
                  <button
                    type="button"
                    className="mt-1.5 text-[11px] text-brand hover:underline"
                    onClick={() => setTabsExpanded((v) => !v)}
                  >
                    {tabsExpanded ? '收起' : `展开全部（共 ${tabs.length} 个）`}
                  </button>
                )}
              </>
            )}
          </div>

          <div className="w-64 shrink-0 rounded-2xl bg-surface-inset p-3">
            <p className="text-[11px] font-medium text-ink-2">当前页面截图</p>
            <div className="mt-1.5">
              {shot ? (
                <img
                  src={shotSrc(shot.format, shot.data)}
                  alt="实例当前页面截图"
                  className="w-full rounded-xl ring-1 ring-hairline"
                />
              ) : (
                <div className="flex w-full min-h-24 items-center justify-center rounded-xl bg-surface-card px-2 py-6 text-center text-[11px] text-ink-3 ring-1 ring-hairline">
                  {shotLoading ? '截图加载中…' : shotErr ?? '尚未加载截图'}
                </div>
              )}
            </div>
            {shot && shotErr && <p className="mt-1.5 text-[10.5px] leading-4 text-coral">{shotErr}</p>}
            <button
              className={`${btnGhostSm} mt-1.5`}
              disabled={!running || shotLoading}
              onClick={() => void loadShot()}
            >
              {shotLoading ? '截图加载中…' : shot ? '刷新截图' : '加载截图'}
            </button>
          </div>
        </div>
      )}

      <InstanceEvidence
        insId={ins.id}
        running={running}
        refreshSignal={refreshTick}
        showScreenshot={false}
        hideRefresh
        onSummary={handleSummary}
      />
    </section>
  );
}
