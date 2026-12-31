import { useCallback, useEffect, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { open } from '@tauri-apps/plugin-dialog';
import { api, errorText } from '../api/client';
import {
  type LocalMapRule,
  type ProxySetView,
  type ProxySetUpstream,
  type RemoteMapRule,
} from '../api/types';
import { useStore } from '../store';
import { confirm } from '../components/confirm';
import { StatusDot } from '../components/StatusDot';
import {
  EmptyState,
  PageHeader,
  Seg,
  Switch,
  btnGhostSm,
  btnPrimary,
  btnQuietDanger,
  inputCls,
} from '../components/ui';
import { splitUrl, type UrlParts } from '../lib/urlParts';
import { usePageEnter } from '../motion/hooks';

/** 自动保存防抖（PUT 会对绑定的运行中实例热推，略长于输入节奏） */
const AUTOSAVE_MS = 500;
const MAX_MAPS = 32;

/** 协议三态 ↔ 规则字段（空串 = http/https 都匹配） */
const PROTOCOL_OPTIONS = [
  ['', '任意'],
  ['https', 'https'],
  ['http', 'http'],
] as const;
type ProtocolKey = (typeof PROTOCOL_OPTIONS)[number][0];

const Uid = () => Math.random().toString(36).slice(2, 10);

function newLocalMap(): LocalMapRule {
  return { id: `lm_${Uid()}`, enabled: true, protocol: 'http', host: '', path: '/*', localDir: '', caseSensitive: true };
}

function newRemoteMap(): RemoteMapRule {
  return {
    id: `rm_${Uid()}`,
    enabled: true,
    protocol: 'https',
    host: '',
    path: '/*',
    targetProtocol: 'https',
    targetHost: '',
    targetPath: '/*',
    caseSensitive: true,
  };
}

const blankSet = (): ProxySetView => ({
  id: '',
  name: '',
  localMaps: [],
  remoteMaps: [],
  upstream: null,
  createdAt: 0,
  updatedAt: 0,
});

export default function ProxySetsPage() {
  const instancesByEnv = useStore((s) => s.instancesByEnv);
  const envs = useStore((s) => s.envs);
  const showToast = useStore((s) => s.showToast);

  const [sets, setSets] = useState<ProxySetView[] | null>(null);
  const [loadErr, setLoadErr] = useState<string | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  /** 草稿：键为套组 id（套组创建即落库，没有「未落库的草稿」形态） */
  const [drafts, setDrafts] = useState<Record<string, ProxySetView>>({});
  /** 最近一次成功保存的快照（JSON 串），用于 dirty 判定与保存后去抖 */
  const savedSnap = useRef<Record<string, string>>({});
  /** 草稿最新值：flush 在串行队列里执行时再读，避免闭包捕获旧 render 的 drafts */
  const draftsRef = useRef(drafts);
  draftsRef.current = drafts;
  /** 每个套组的防抖定时器：按 id 管理，切走 selectedId 不清旧 id 的待保存 */
  const timers = useRef<Record<string, ReturnType<typeof setTimeout>>>({});
  const [saveState, setSaveState] = useState<{ status: 'idle' | 'saving' | 'saved' | 'error'; msg?: string; appliedTo?: string[]; httpsOnly?: string[]; needsRestart?: string[] }>({ status: 'idle' });
  /** 规则优先级与生效范围：实现规则不进副标题，需要时才展开 */
  const [helpOpen, setHelpOpen] = useState(false);

  const root = useRef<HTMLDivElement>(null);
  usePageEnter(root);

  const load = useCallback(async () => {
    try {
      const list = await api.listProxySets();
      setSets(list);
      setLoadErr(null);
      setDrafts((prev) => {
        const next: Record<string, ProxySetView> = {};
        for (const s of list) {
          // 保留本地未保存的草稿（列表轮询不覆盖正在编辑的内容）
          next[s.id] = prev[s.id] ?? s;
        }
        return next;
      });
      for (const s of list) savedSnap.current[s.id] = JSON.stringify(s);
      setSelectedId((cur) => cur ?? list[0]?.id ?? null);
    } catch (e) {
      setLoadErr(errorText(e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const selected = selectedId ? drafts[selectedId] ?? null : null;

  /** 修改草稿；effect 按草稿变化安排防抖自动保存 */
  const mutate = useCallback(
    (fn: (d: ProxySetView) => void) => {
      if (!selectedId) return;
      setDrafts((prev) => {
        const cur = prev[selectedId] ?? blankSet();
        const next = { ...cur, localMaps: [...cur.localMaps], remoteMaps: [...cur.remoteMaps], upstream: cur.upstream ? { ...cur.upstream } : null };
        fn(next);
        return { ...prev, [selectedId]: next };
      });
    },
    [selectedId],
  );

  /** 创建空套组：先落库拿到 id，再进入编辑 */
  const create = useCallback(async () => {
    try {
      const r = await api.saveProxySet({ name: `新套组 ${new Date().toLocaleTimeString('zh-CN', { hour12: false })}`, localMaps: [], remoteMaps: [], upstream: null });
      setSets((prev) => [...(prev ?? []), r.set]);
      setDrafts((prev) => ({ ...prev, [r.set.id]: r.set }));
      savedSnap.current[r.set.id] = JSON.stringify(r.set);
      setSelectedId(r.set.id);
    } catch (e) {
      showToast('err', errorText(e));
    }
  }, [showToast]);

  const remove = useCallback(
    async (set: ProxySetView) => {
      // 引用预检（服务端 409 是最终防线，这里先拦住常见误操作）
      const referrers = envs.flatMap((e) => (instancesByEnv[e.id] ?? []).filter((i) => i.proxySetId === set.id).map((i) => i.name || i.id));
      if (referrers.length > 0) {
        showToast('err', `「${set.name}」仍被 ${referrers.length} 个实例绑定（${referrers.slice(0, 3).join('、')}${referrers.length > 3 ? '…' : ''}），请先在实例详情解绑`);
        return;
      }
      const ok = await confirm({
        title: '删除代理套组',
        message: [`将删除「${set.name}」及其全部规则。`, '已绑定该套组的实例会立即回到「只走 hosts + 全局上游」。'],
        confirmText: '删除',
      });
      if (!ok) return;
      try {
        await api.deleteProxySet(set.id);
        setSets((prev) => (prev ?? []).filter((s) => s.id !== set.id));
        setDrafts((prev) => {
          const { [set.id]: _, ...rest } = prev;
          return rest;
        });
        delete savedSnap.current[set.id];
        setSelectedId((cur) => (cur === set.id ? null : cur));
        showToast('ok', '已删除代理套组');
      } catch (e) {
        showToast('err', errorText(e));
      }
    },
    [envs, instancesByEnv, showToast],
  );

  /** 串行保存队列：同一时刻只有一个 PUT 在途；保存成功后比对快照决定是否继续 */
  const chain = useRef<Promise<void>>(Promise.resolve());

  const flush = useCallback((id: string) => {
    /** 当前仍需保存的草稿与快照（null = 无草稿/已删除或已与快照一致） */
    const pending = () => {
      const draft = draftsRef.current[id];
      if (!draft) return null;
      const snap = JSON.stringify(draft);
      if (savedSnap.current[id] === snap) return null;
      return { draft, snap };
    };
    if (!pending()) return;
    chain.current = chain.current.then(async () => {
      // 排队期间可能已被前一个 PUT 保存 / 用户又改了 / 套组被删：执行前重查，
      // 避免重复 PUT 或保存错内容
      const cur = pending();
      if (!cur) return;
      const { draft, snap } = cur;
      setSaveState({ status: 'saving' });
      try {
        const r = await api.saveProxySet({
          id: draft.id,
          name: draft.name.trim() || '未命名套组',
          localMaps: draft.localMaps,
          remoteMaps: draft.remoteMaps,
          upstream: draft.upstream,
        });
        // 服务端已知内容 = 实际发出的 draft（下次比对基准）
        savedSnap.current[id] = snap;
        setSets((prev) => (prev ?? []).map((s) => (s.id === id ? r.set : s)));
        setDrafts((prev) => {
          const latest = prev[id];
          if (!latest) return prev;
          // 请求在途期间用户又改了：保留新输入（只合并服务端回的 id）；
          // 仍等于发出的 draft 时才用 draft 回写（含服务端规范化后的 id）
          return { ...prev, [id]: { ...(latest === draft ? draft : latest), id: r.set.id } };
        });
        setSaveState({ status: 'saved', appliedTo: r.appliedTo, httpsOnly: r.httpsOnly, needsRestart: r.needsRestart });
      } catch (e) {
        // 失败不回滚草稿：用户改一下再触发下一次保存即可
        setSaveState({ status: 'error', msg: errorText(e) });
      }
    });
  }, []);

  /** 自动保存：草稿变化后 500ms 防抖。savedSnap 没有该 id = 套组尚未落库（理论不会发生），跳过 */
  useEffect(() => {
    if (!selectedId) return;
    if (!(selectedId in savedSnap.current)) return;
    const id = selectedId;
    const prev = timers.current[id];
    if (prev) clearTimeout(prev);
    timers.current[id] = setTimeout(() => {
      delete timers.current[id];
      flush(id);
    }, AUTOSAVE_MS);
  }, [selectedId, drafts, flush]);

  /** 离开页面：立即落库尚未到点的防抖编辑（clear 后直接 flush） */
  useEffect(
    () => () => {
      for (const id of Object.keys(timers.current)) {
        clearTimeout(timers.current[id]);
        delete timers.current[id];
        flush(id);
      }
    },
    [flush],
  );

  /** 左栏计数文案 */
  const countLine = (s: ProxySetView) =>
    `本地映射：${s.localMaps.filter((r) => r.enabled).length} · 远程映射：${s.remoteMaps.filter((r) => r.enabled).length} · 上游：${
      s.upstream?.enabled ? `${s.upstream.scheme}://${s.upstream.host}${s.upstream.port ? `:${s.upstream.port}` : ''}` : '跟随全局'
    }`;

  return (
    <div ref={root} className="mx-auto max-w-6xl">
      <PageHeader
        title="代理套组"
        sub="把线上资源换成本地文件，或把请求改到另一台主机。"
        right={
          <>
            <button className={btnGhostSm} aria-expanded={helpOpen} onClick={() => setHelpOpen((v) => !v)}>
              ? 规则优先级
            </button>
            {/* 空态时唯一主 CTA 在页面中间，避免两个一样的按钮并存 */}
            {sets !== null && sets.length > 0 && (
              <button className={`${btnPrimary} btn-lg`} onClick={() => void create()}>
                + 新建套组
              </button>
            )}
          </>
        }
      />

      {helpOpen && (
        <section className="gcard rv mb-4 p-4 text-xs leading-5 text-ink-2">
          <h2 className="text-sm font-medium text-ink">规则优先级与生效范围</h2>
          <p className="mt-1">
            命中顺序：hosts &gt; 本地映射 &gt; 远程映射 &gt; 套组上游 &gt; 全局上游 &gt; 直连。命中 hosts 的流量永远优先于映射、不经上游。
          </p>
          <p className="mt-1">
            保存后：已绑定且带代理的运行中实例立即热更新；HTTPS 映射在页面层（CDP Fetch）完成，随时生效，明文
            HTTP 映射在代理层完成，与套组上游一样需重启实例才生效；未运行的实例下次启动生效。
          </p>
          <p className="mt-1">
            映射只覆盖 page / iframe 会话：service worker / worker 发起的请求不经映射，WebSocket 不可映射。
          </p>
        </section>
      )}

      {loadErr && <p className="mb-3 text-xs text-coral">{loadErr}</p>}
      {sets === null && !loadErr && (
        <section className="gcard p-4" aria-busy="true">
          <p className="text-xs text-ink-2">加载中…</p>
          <div className="mt-3 space-y-2.5">
            <div className="h-4 w-1/3 animate-pulse rounded bg-ink/10" />
            <div className="h-4 w-1/4 animate-pulse rounded bg-ink/10" />
          </div>
        </section>
      )}

      {sets !== null && sets.length === 0 && (
        <section className="gcard rv flex flex-col items-center px-6 py-8 text-center">
          <EmptyState
            title="还没有套组"
            desc="把线上资源换成本地文件，或把请求改到另一台主机。"
            action={
              <button className={`${btnPrimary} btn-lg`} onClick={() => void create()}>
                + 新建套组
              </button>
            }
          />
          <button className="mt-3 text-xs font-semibold text-brand hover:underline" onClick={() => setHelpOpen(true)}>
            规则优先级与生效范围
          </button>
        </section>
      )}

      {sets !== null && sets.length > 0 && (
        <div className="grid grid-cols-1 gap-4 lg:grid-cols-[300px_1fr]">
          {/* 左：套组列表 */}
          <section className="gcard rv p-3">
            <ul className="space-y-1">
              {sets.map((s) => {
                const d = drafts[s.id] ?? s;
                const dirty = JSON.stringify(d) !== savedSnap.current[s.id];
                return (
                  <li key={s.id}>
                    <button
                      type="button"
                      onClick={() => setSelectedId(s.id)}
                      className={`flex w-full items-center gap-2 rounded-xl px-3 py-2 text-left transition hover:bg-ink/5 ${
                        selectedId === s.id ? 'bg-brand/15' : ''
                      }`}
                    >
                      <div className="min-w-0 flex-1">
                        <p className="truncate text-xs font-medium text-ink">{d.name || '未命名套组'}</p>
                        <p className="truncate text-xs text-ink-2">{countLine(d)}</p>
                      </div>
                      {dirty && <span className="badge warn">未保存</span>}
                    </button>
                  </li>
                );
              })}
            </ul>
          </section>

          {/* 右：规则表单 */}
          {selected ? (
            <section className="gcard rv p-5">
              <div className="flex flex-wrap items-start gap-3">
                <div className="min-w-0 flex-1">
                  <input
                    className={`${inputCls} text-sm font-medium`}
                    value={selected.name}
                    onChange={(e) => mutate((d) => (d.name = e.target.value))}
                    placeholder="套组名"
                    aria-label="套组名"
                  />
                  <div className="mt-2 flex flex-wrap items-center gap-2">
                    <SaveStatus state={saveState} />
                    <span className="text-xs text-ink-2">
                      修改后 0.5 秒自动保存；保存后立即热更新已绑定实例，明文 HTTP 映射与套组上游需重启后生效
                    </span>
                  </div>
                </div>
                <div className="flex shrink-0 items-center gap-1.5">
                  <Link to="/?view=all" className={btnGhostSm}>
                    绑定实例
                  </Link>
                  <button className={btnQuietDanger} onClick={() => void remove(selected)}>
                    删除套组
                  </button>
                </div>
              </div>

              <div className="mt-5 space-y-5">
                <RulesCard
                  title="本地映射"
                  hint="线上路径 → 本机目录。路径以 * 结尾表示该路径及其子路径（选文件夹）；填具体文件则必须精确匹配（选文件）。请求 /app/ 时自动取目录下的 index.html。"
                  addLabel="添加本地映射"
                  onAdd={() => mutate((d) => d.localMaps.push(newLocalMap()))}
                  canAdd={selected.localMaps.length < MAX_MAPS}
                >
                  {selected.localMaps.map((r, i) => (
                    <LocalMapCard key={r.id} rule={r} onChange={(nr) => mutate((d) => (d.localMaps[i] = nr))} onRemove={() => mutate((d) => void d.localMaps.splice(i, 1))} />
                  ))}
                </RulesCard>

                <RulesCard
                  title="远程映射"
                  hint="线上路径 → 另一主机的路径。来源路径 / 或留空表示整站；目标路径 * 处按请求余量替换；地址栏仍是来源网址，响应来自目标。保留请求 query。"
                  addLabel="添加远程映射"
                  onAdd={() => mutate((d) => d.remoteMaps.push(newRemoteMap()))}
                  canAdd={selected.remoteMaps.length < MAX_MAPS}
                >
                  {selected.remoteMaps.map((r, i) => (
                    <RemoteMapCard key={r.id} rule={r} onChange={(nr) => mutate((d) => (d.remoteMaps[i] = nr))} onRemove={() => mutate((d) => void d.remoteMaps.splice(i, 1))} />
                  ))}
                </RulesCard>

                <UpstreamCard
                  upstream={selected.upstream}
                  onChange={(u) => mutate((d) => (d.upstream = u))}
                />
              </div>
            </section>
          ) : (
            <section className="gcard rv flex items-center justify-center p-8">
              <p className="text-xs text-ink-2">在左侧选择一个套组</p>
            </section>
          )}
        </div>
      )}
    </div>
  );
}

function SaveStatus({ state }: { state: { status: 'idle' | 'saving' | 'saved' | 'error'; msg?: string; appliedTo?: string[]; httpsOnly?: string[]; needsRestart?: string[] } }) {
  if (state.status === 'saving') {
    return (
      <span className="flex items-center gap-1.5 text-xs text-ink-2">
        <StatusDot status="starting" />
        保存中…
      </span>
    );
  }
  if (state.status === 'error') {
    return (
      <span className="flex items-center gap-1.5 text-xs text-coral">
        <StatusDot status="error" />
        保存失败：{state.msg}
      </span>
    );
  }
  if (state.status === 'saved') {
    const n = state.appliedTo?.length ?? 0;
    // 运行中但未经代理的实例：HTTPS 映射已生效、明文 HTTP 待 restart（httpsOnly），或整组不生效
    // （needsRestart）——都必须点名，否则会被读成「已全部热更新」；半生效要说清哪一半生效了
    const h = state.httpsOnly?.length ?? 0;
    const m = state.needsRestart?.length ?? 0;
    return (
      <span className="flex items-center gap-1.5 text-xs text-ink-2">
        <StatusDot status="running" />
        已保存
        {n > 0 ? ` · 已热更新 ${n} 个实例` : h + m > 0 ? '' : ' · 无运行中实例绑定，下次启动生效'}
        {h > 0 && <span className="text-amber"> · {h} 个实例未经代理：HTTPS 映射已生效，明文 HTTP 映射与上游重启后生效</span>}
        {m > 0 && <span className="text-amber"> · {m} 个实例当前未经代理，重启后生效</span>}
      </span>
    );
  }
  return <span className="text-xs text-ink-2">已保存</span>;
}

function RulesCard({
  title,
  hint,
  addLabel,
  onAdd,
  canAdd,
  children,
}: {
  title: string;
  hint: string;
  addLabel: string;
  onAdd: () => void;
  canAdd: boolean;
  children: React.ReactNode;
}) {
  return (
    <div className="rounded-2xl bg-surface-inset p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 className="text-sm font-medium text-ink">{title}</h2>
        {canAdd && (
          <button className={btnGhostSm} onClick={onAdd}>
            + {addLabel}
          </button>
        )}
      </div>
      <p className="mt-1 text-xs leading-5 text-ink-2">{hint}</p>
      <div className="mt-3 space-y-3">
        {children}
        {!canAdd && <p className="text-xs text-amber">已达上限 {MAX_MAPS} 条</p>}
      </div>
    </div>
  );
}

/** 三字段输入 + 「粘贴整条 URL 自动拆」：任一字段粘贴出含 URL 形态的文本时，整侧三字段经 onApplyParts **一次**提交。
 *  不能分三次调 onProtocol/onHost/onPath：Card 的 onChange 以渲染时闭包里的旧 rule 展开，三次调用互相覆盖，
 *  最后一次会把前两次写入的字段冲回旧值（丢 host）。单字段输入仍走 onProtocol/onHost/onPath */
function UrlFields({
  protocol,
  host,
  path,
  onProtocol,
  onHost,
  onPath,
  onApplyParts,
  protocolOptions,
  idPrefix,
}: {
  protocol: ProtocolKey;
  host: string;
  path: string;
  onProtocol: (p: ProtocolKey) => void;
  onHost: (h: string) => void;
  onPath: (p: string) => void;
  onApplyParts: (p: UrlParts) => void;
  protocolOptions: readonly (readonly [ProtocolKey, string])[];
  idPrefix: string;
}) {
  const applyUrl = (raw: string): boolean => {
    const parts = splitUrl(raw);
    if (!parts) return false;
    onApplyParts(parts);
    return true;
  };
  const onPaste = (e: React.ClipboardEvent<HTMLInputElement>) => {
    const text = e.clipboardData.getData('text');
    if (applyUrl(text)) {
      e.preventDefault();
    }
  };
  return (
    <div className="grid grid-cols-1 gap-2 sm:grid-cols-[auto_1fr_1fr]">
      <Seg<ProtocolKey>
        ariaLabel="协议"
        value={protocol}
        options={protocolOptions}
        onChange={onProtocol}
        className="justify-self-start"
      />
      <input
        className={inputCls}
        value={host}
        onPaste={onPaste}
        onChange={(e) => onHost(e.target.value)}
        placeholder="host（如 example.com，不支持通配）"
        aria-label={`${idPrefix} host`}
        spellCheck={false}
      />
      <input
        className={`${inputCls} font-mono text-xs`}
        value={path}
        onPaste={onPaste}
        onChange={(e) => onPath(e.target.value)}
        placeholder="路径（如 /app/*）"
        aria-label={`${idPrefix}路径`}
        spellCheck={false}
      />
    </div>
  );
}

function LocalMapCard({ rule, onChange, onRemove }: { rule: LocalMapRule; onChange: (r: LocalMapRule) => void; onRemove: () => void }) {
  const set = (patch: Partial<LocalMapRule>) => onChange({ ...rule, ...patch });
  const pickDir = async (file: boolean) => {
    const selected = await open({ directory: !file, multiple: false, title: file ? '选择文件' : '选择本地目录' });
    if (typeof selected === 'string') set({ localDir: selected });
  };
  return (
    <div className="rounded-2xl bg-surface-card p-3">
      <div className="flex items-center gap-2">
        <Switch checked={rule.enabled} onClick={() => set({ enabled: !rule.enabled })} label="启用" />
        <span className="text-xs font-medium text-ink">{rule.enabled ? '启用' : '已停用'}</span>
        <div className="ml-auto flex items-center gap-1.5">
          <label className="flex items-center gap-1 text-xs text-ink-2">
            <input type="checkbox" className="size-3.5 accent-brand" checked={rule.caseSensitive} onChange={(e) => set({ caseSensitive: e.target.checked })} />
            区分大小写
          </label>
          <button className={btnQuietDanger} onClick={onRemove}>
            删除
          </button>
        </div>
      </div>
      <div className="mt-2">
        <UrlFields
          protocol={(rule.protocol ?? '') as ProtocolKey}
          host={rule.host}
          path={rule.path ?? ''}
          onProtocol={(p) => set({ protocol: p })}
          onHost={(h) => set({ host: h })}
          onPath={(p) => set({ path: p })}
          onApplyParts={(p) => onChange({ ...rule, protocol: p.protocol, host: p.host, path: p.path })}
          protocolOptions={PROTOCOL_OPTIONS}
          idPrefix="本地"
        />
      </div>
      <div className="mt-2 flex gap-1.5">
        <input
          className={`${inputCls} flex-1 font-mono text-xs`}
          value={rule.localDir}
          onChange={(e) => set({ localDir: e.target.value })}
          placeholder="/absolute/path/to/dist（app 主机上的绝对路径）"
          aria-label="本地目录"
          spellCheck={false}
        />
        <button className={btnGhostSm} onClick={() => void pickDir(false)}>
          选文件夹
        </button>
        <button className={btnGhostSm} onClick={() => void pickDir(true)}>
          选文件
        </button>
      </div>
    </div>
  );
}

function RemoteMapCard({ rule, onChange, onRemove }: { rule: RemoteMapRule; onChange: (r: RemoteMapRule) => void; onRemove: () => void }) {
  const set = (patch: Partial<RemoteMapRule>) => onChange({ ...rule, ...patch });
  return (
    <div className="rounded-2xl bg-surface-card p-3">
      <div className="flex items-center gap-2">
        <Switch checked={rule.enabled} onClick={() => set({ enabled: !rule.enabled })} label="启用" />
        <span className="text-xs font-medium text-ink">{rule.enabled ? '启用' : '已停用'}</span>
        <div className="ml-auto flex items-center gap-1.5">
          <label className="flex items-center gap-1 text-xs text-ink-2">
            <input type="checkbox" className="size-3.5 accent-brand" checked={rule.caseSensitive} onChange={(e) => set({ caseSensitive: e.target.checked })} />
            区分大小写
          </label>
          <button className={btnQuietDanger} onClick={onRemove}>
            删除
          </button>
        </div>
      </div>
      <p className="mt-2 text-xs font-medium text-ink-2">来源</p>
      <div className="mt-1">
        <UrlFields
          protocol={(rule.protocol ?? '') as ProtocolKey}
          host={rule.host}
          path={rule.path ?? ''}
          onProtocol={(p) => set({ protocol: p })}
          onHost={(h) => set({ host: h })}
          onPath={(p) => set({ path: p })}
          onApplyParts={(p) => onChange({ ...rule, protocol: p.protocol, host: p.host, path: p.path })}
          protocolOptions={PROTOCOL_OPTIONS}
          idPrefix="远程来源"
        />
      </div>
      <p className="mt-2 text-xs font-medium text-ink-2">目标</p>
      <div className="mt-1">
        <UrlFields
          protocol={(rule.targetProtocol || 'https') as ProtocolKey}
          host={rule.targetHost}
          path={rule.targetPath ?? ''}
          onProtocol={(p) => set({ targetProtocol: p === '' ? 'https' : p })}
          onHost={(h) => set({ targetHost: h })}
          onPath={(p) => set({ targetPath: p })}
          onApplyParts={(p) => onChange({ ...rule, targetProtocol: p.protocol, targetHost: p.host, targetPath: p.path })}
          protocolOptions={[
            ['https', 'https'],
            ['http', 'http'],
          ]}
          idPrefix="远程目标"
        />
      </div>
    </div>
  );
}

function UpstreamCard({ upstream, onChange }: { upstream: ProxySetUpstream | null; onChange: (u: ProxySetUpstream | null) => void }) {
  const enabled = !!upstream?.enabled;
  const scheme = upstream?.scheme ?? 'http';
  const setAll = (patch: Partial<ProxySetUpstream>) => onChange({ enabled: true, scheme: 'http', host: '', port: 0, ...(upstream ?? {}), ...patch });
  return (
    <div className="rounded-2xl bg-surface-inset p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-sm font-medium text-ink">上游代理</h2>
        <span className="text-xs text-ink-2">命中 hosts 的流量仍直连，不经上游；未命中流量优先走这里，其次全局上游</span>
      </div>
      <div className="mt-3 flex flex-wrap items-center gap-2">
        <Switch checked={enabled} onClick={() => (enabled ? onChange(null) : setAll({ enabled: true }))} label="启用套组级上游" />
        <span className="text-xs text-ink-2">{enabled ? '套组级（覆盖全局）' : '跟随全局设置'}</span>
      </div>
      {upstream && (
        <div className="mt-3 grid grid-cols-1 gap-2 sm:grid-cols-[auto_1fr_100px]">
          <Seg<'http' | 'socks5'>
            ariaLabel="上游代理协议"
            value={scheme === 'socks5' ? 'socks5' : 'http'}
            options={[
              ['http', 'http'],
              ['socks5', 'socks5'],
            ]}
            onChange={(s) => setAll({ scheme: s })}
            className="justify-self-start"
          />
          <input
            className={inputCls}
            value={upstream.host}
            onPaste={(e) => {
              const text = e.clipboardData.getData('text');
              const parts = splitUrl(text);
              if (parts) {
                e.preventDefault();
                setAll({ scheme: parts.protocol === 'https' ? 'http' : parts.protocol, host: parts.host, port: parts.port ?? 0 });
              }
            }}
            onChange={(e) => setAll({ host: e.target.value })}
            placeholder="上游主机（如 127.0.0.1）"
            aria-label="上游主机"
            spellCheck={false}
          />
          <input
            className={`${inputCls} font-mono text-xs`}
            type="number"
            min={0}
            max={65535}
            value={upstream.port || ''}
            onChange={(e) => setAll({ port: Number(e.target.value) || 0 })}
            placeholder="端口（空=默认）"
            aria-label="上游端口"
          />
        </div>
      )}
    </div>
  );
}
