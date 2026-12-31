import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { openUrl } from '@tauri-apps/plugin-opener';
import { copyText } from '../lib/clipboard';
import { errorText } from '../api/client';
import { API_CATALOG, type CatalogItem } from '../api/catalog';
import { PageHeader, Seg, btnGhostSm, btnPrimary } from '../components/ui';
import { AccessWizard } from '../components/AccessWizard';
import { usePageEnter } from '../motion/hooks';

const BASE = 'http://127.0.0.1:17890/api/v1';

const METHOD_COLOR: Record<string, string> = {
  GET: 'mtag mtag-get',
  POST: 'mtag mtag-post',
  PUT: 'mtag mtag-put',
  PATCH: 'mtag mtag-patch',
  DELETE: 'mtag mtag-delete',
};

const TABS = [
  ['quick', '快速接入'],
  ['api', 'API 调试 / 参考'],
] as const;
type Tab = (typeof TABS)[number][0];

/**
 * 接入页（/access）：两个页签。
 * 「快速接入」默认：探活 → CLI → MCP 注册（人/Agent 的必经路径，三步都在首屏）。
 * 「API 调试 / 参考」次之：端点清单 + 最小 Explorer（97 个端点不该淹没默认入口），打开后支持搜索过滤。
 * 不做全功能 Postman，只做"可试"：点击条目 → 可编辑 path/body → 发起真实请求。
 */
export default function AgentApiPage() {
  const [tab, setTab] = useState<Tab>('quick');
  const [selected, setSelected] = useState<CatalogItem>(API_CATALOG[0].items[0]);
  const [path, setPath] = useState(selected.path);
  const [body, setBody] = useState(selected.body ?? '');
  const [resp, setResp] = useState<{ status: number; text: string } | null>(null);
  const [running, setRunning] = useState(false);
  const [apiUp, setApiUp] = useState<boolean | null>(null);
  const [query, setQuery] = useState('');
  const root = useRef<HTMLDivElement>(null);
  usePageEnter(root);

  useEffect(() => {
    const check = () =>
      fetch(`${BASE}/kernel/status`)
        .then((r) => setApiUp(r.ok))
        .catch(() => setApiUp(false));
    check();
    const t = setInterval(check, 5000);
    return () => clearInterval(t);
  }, []);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return API_CATALOG;
    return API_CATALOG.map((g) => ({
      group: g.group,
      items: g.items.filter((it) =>
        `${it.method} ${it.path} ${it.desc} ${g.group}`.toLowerCase().includes(q),
      ),
    })).filter((g) => g.items.length > 0);
  }, [query]);

  const pick = (item: CatalogItem) => {
    setSelected(item);
    setPath(item.path);
    setBody(item.body ?? '');
    setResp(null);
  };

  const run = useCallback(async () => {
    setRunning(true);
    setResp(null);
    try {
      const hasBody = selected.method !== 'GET' && selected.method !== 'DELETE' && body.trim();
      const res = await fetch(`${BASE}${path}`, {
        method: selected.method,
        headers: hasBody ? { 'content-type': 'application/json' } : undefined,
        body: hasBody ? body : undefined,
      });
      const text = await res.text();
      let pretty = text;
      try {
        pretty = JSON.stringify(JSON.parse(text), null, 2);
      } catch {
        /* 非 JSON 响应原样展示 */
      }
      setResp({ status: res.status, text: pretty });
    } catch (e) {
      // 与界面其它错误一致：不让 Failed to fetch 这类英文技术文案出现在响应区
      setResp({ status: 0, text: errorText(e) });
    } finally {
      setRunning(false);
    }
  }, [selected, path, body]);

  const openDoc = (file: string) => {
    void openUrl(`https://github.com/augustVino/chrome-host/blob/main/${file}`).catch(() => {});
  };

  return (
    <div ref={root} className="mx-auto max-w-5xl">
      <PageHeader
        title="接入"
        sub="让本机的 AI Agent 通过 CLI 或 MCP 管理 Chrome Host；端点调试与参考收在第二个页签。"
        right={
          <span className={`pill ${apiUp === false ? 'err' : apiUp === null ? '' : 'ok'}`}>
            <i />
            {apiUp === false ? 'API 未连接' : apiUp === null ? '检测中…' : '运行中'}
          </span>
        }
      />

      <div className="mb-4">
        <Seg<Tab> value={tab} options={TABS} onChange={setTab} ariaLabel="接入视图" />
      </div>

      {tab === 'quick' && <AccessWizard apiUp={apiUp} />}

      {tab === 'api' && (
        <section className="gcard rv p-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="min-w-0">
              <h2 className="text-sm font-medium text-ink">本地 API 调试</h2>
              <p className="mt-0.5 text-xs text-ink-2">
                所有端点都在同一个本机地址下，修改 path 后可直接试运行；不改变任何契约与返回。
              </p>
            </div>
            <div className="flex shrink-0 flex-wrap items-center gap-2">
              <code className="max-w-[240px] truncate font-mono text-xs text-ink-2">{BASE}</code>
              <button className={btnGhostSm} onClick={() => void copyText(BASE)}>
                复制地址
              </button>
              <button className={btnGhostSm} onClick={() => openDoc('AGENT-API.md')}>
                查看 AGENT-API 文档
              </button>
            </div>
          </div>

          <div className="mt-3 flex flex-wrap items-center gap-2">
            <input
              className="input max-w-xs"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="搜索端点（路径 / 方法 / 说明）"
              aria-label="搜索端点"
              spellCheck={false}
            />
            <span className="text-xs text-ink-2">
              {filtered.reduce((n, g) => n + g.items.length, 0)} /{' '}
              {API_CATALOG.reduce((n, g) => n + g.items.length, 0)} 个端点
            </span>
          </div>

          <div className="mt-3 flex gap-4">
            {/* 分组清单 */}
            <div className="w-72 shrink-0 space-y-3">
              {filtered.length === 0 && <p className="text-xs text-ink-2">没有匹配的端点</p>}
              {filtered.map((g) => (
                <div key={g.group}>
                  <p className="sticky top-0 z-10 -mx-1 mb-1 bg-surface px-1 py-1 text-xs font-semibold uppercase tracking-wide text-ink-2">
                    {g.group}
                  </p>
                  <ul className="space-y-0.5">
                    {g.items.map((item) => {
                      const key = `${item.method} ${item.path}`;
                      const active = selected === item;
                      return (
                        <li key={key + item.desc}>
                          <button
                            className={`flex w-full items-center gap-1.5 rounded-lg px-2 py-1 text-left text-xs transition ${
                              active ? 'bg-brand/10 text-brand' : 'text-ink-2 hover:bg-ink/5'
                            }`}
                            onClick={() => pick(item)}
                          >
                            <span className={`w-14 shrink-0 ${METHOD_COLOR[item.method]}`}>{item.method}</span>
                            <span className="truncate font-mono">{item.path}</span>
                          </button>
                        </li>
                      );
                    })}
                  </ul>
                </div>
              ))}
            </div>

            {/* Explorer */}
            <div className="min-w-0 flex-1 space-y-3">
              <div>
                <div className="flex items-center gap-2">
                  <span className={METHOD_COLOR[selected.method]}>{selected.method}</span>
                  <p className="truncate text-sm text-ink">{selected.desc}</p>
                </div>
                <input
                  className="input mono mt-2"
                  value={path}
                  onChange={(e) => setPath(e.target.value)}
                  aria-label="请求路径"
                  spellCheck={false}
                />
              </div>

              {(selected.method === 'POST' || selected.method === 'PUT' || selected.method === 'PATCH') && (
                <textarea
                  className="input mono h-24"
                  value={body}
                  onChange={(e) => setBody(e.target.value)}
                  placeholder="{}"
                  aria-label="请求体"
                  spellCheck={false}
                />
              )}

              <div className="flex items-center gap-2">
                <button className={btnPrimary} disabled={running} onClick={run}>
                  {running ? '请求中…' : '运行'}
                </button>
                {selected.note && <p className="text-xs text-amber">{selected.note}</p>}
              </div>

              {resp && (
                <div>
                  <p className="mb-1 text-xs text-ink-2">
                    响应状态：
                    <span className={resp.status >= 200 && resp.status < 300 ? 'text-run-text' : 'text-coral'}>
                      {resp.status || '网络错误'}
                    </span>
                  </p>
                  <pre className="code max-h-80 overflow-auto">{resp.text}</pre>
                </div>
              )}
            </div>
          </div>
        </section>
      )}
    </div>
  );
}
