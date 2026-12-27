/**
 * 把用户粘贴的文本按 URL 拆成 protocol / host / port / path 四段（代理套组表单的
 * 「粘贴整条 URL 自动填三字段」辅助）。
 *
 * 规则刻意与浏览器 `new URL` 的宽松度对齐，但对「裸 host.tld/path」做一次 https 补全——
 * 用户从地址栏复制时经常丢 scheme：
 * - `//host/path` → 补 `https:`
 * - `host.tld/path`、`host.tld:port/path`、`host.tld`（含至少一个点）→ 补 `https://`
 * - `localhost:port/x`、`127.0.0.1/x`、`[::1]:x/` → 同样补 `https://`
 * - 解析不出 host（空串、纯路径、无点的单词）→ null，调用方按普通文本处理
 * - 只取 protocol / hostname / pathname；端口单独给出；query / hash 丢弃
 */
export interface UrlParts {
  protocol: 'http' | 'https';
  host: string;
  port: number | null;
  path: string;
}

const BARE_HOST_RE = /^(?:\[[^\]]+\]|[^/:?#]+)(?::\d+)?(?:[/?#]|$)/;

export function splitUrl(raw: string): UrlParts | null {
  const s = raw.trim();
  if (!s) return null;
  let candidate = s;
  if (s.startsWith('//')) {
    candidate = `https:${s}`;
  } else if (!/^[a-z][a-z0-9+.-]*:/i.test(s)) {
    // 无 scheme：只对「看起来像 host」的输入补 https（含点 / 回环字面量 / IPv6）
    const head = s.split(/[/?#]/)[0] ?? '';
    const hostish =
      head.includes('.') ||
      head.startsWith('localhost') ||
      head.startsWith('127.') ||
      head.startsWith('[');
    if (!hostish || !BARE_HOST_RE.test(s)) return null;
    candidate = `https://${s}`;
  }
  let u: URL;
  try {
    u = new URL(candidate);
  } catch {
    return null;
  }
  if (u.protocol !== 'http:' && u.protocol !== 'https:') return null;
  const host = u.hostname.toLowerCase();
  if (!host) return null;
  const path = u.pathname && u.pathname !== '/' ? u.pathname : '/*';
  return {
    protocol: u.protocol === 'https:' ? 'https' : 'http',
    host,
    port: u.port ? Number(u.port) : null,
    path,
  };
}
