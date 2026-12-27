#!/usr/bin/env node
/**
 * check-api-catalog：GUI Agent API 目录一致性守护。
 *
 * 对比两侧并打印差异、不一致时非零退出（可进 CI）：
 *   - 路由真源：src-tauri/src/api/server.rs 的 .route("<path>", <method>(...)) 注册
 *   - 目录：    src/api/catalog.ts 的 API_CATALOG 条目（method/path 字段）
 *
 * 第 3 方：文档面——AGENT-API.md 与 docs/guide/*.md 里以反引号写出的 `METHOD /api/v1/...` 路由，
 *   每条都必须真实存在于 server.rs（文档不能教 Agent 调一个不存在的端点）。只做单向 ⊆：
 *   文档没列全某路由不算错（手册按需收录），文档写了服务端没有才算漂移。
 *
 * 规范化规则（两侧统一后比较，写清防再犯）：
 *   1. path 去掉 /api/v1 前缀（catalog 无前缀，server 有）；
 *   2. 路径参数形态统一为单个 ":" 占位符——server 的 {id}/{environment_id}/
 *      {*rest} 与 catalog 的 :id/:envId 全部归一为 ":"（参数命名差异不是
 *      遗漏，路径结构差异才是）；
 *   3. method 统一大写。
 *
 * 豁免清单（EXEMPT）：**有意不进 GUI 目录**的路由。修改前先在 git 历史/
 *      AGENT-API.md 里确认「不进目录」仍是有效约定，并维护理由注释。
 *
 * 用法：node scripts/check-api-catalog.mjs   （或 pnpm check:api）
 * 退出码：0 一致；1 存在差异。
 */
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const SERVER_RS = path.join(root, 'src-tauri/src/api/server.rs');
const CATALOG_TS = path.join(root, 'src/api/catalog.ts');
/** 文档面：反引号里出现的 `METHOD /api/v1/...` 路由必须真实存在（docs/reference/ 是生成物，随根目录手册走） */
const DOC_FILES = [
  'AGENT-API.md',
  ...fs
    .readdirSync(path.join(root, 'docs/guide'))
    .filter((f) => f.endsWith('.md'))
    .map((f) => path.join('docs/guide', f)),
];

/**
 * 有意不进 GUI 目录的路由（规范化后的 METHOD path 形态）：
 * - 'GET /cdp/:/:/:/'：CDP 代理透传面（ws/http 代理内部通道），不是给
 *   agent 消费的 REST 资源——AGENT-API.md 也未收录该原始路径；
 * - 'GET /health'：进程级存活探针（evals 框架/运维用），目录定位是
 *   「Agent 业务 API」，已有 /events 之外的基础设施面一并豁免。
 *   如后续目录想收基础设施端点，删掉对应豁免行即可（脚本会要求补条目）。
 */
const EXEMPT = new Set(['GET /cdp/:/:/:', 'GET /health']);

// —— 规范化 ——
const normPath = (p) =>
  p
    .replace(/^\/api\/v1(?=\/)/, '')
    .replace(/\{\*?[A-Za-z_]+\}/g, ':') // server 的 {id} / {environment_id} / {*rest}
    .replace(/:[A-Za-z_]+/g, ':') // catalog 的 :id / :envId
    .replace(/\/+$/, ''); // 尾斜杠差异

/** server.rs → [["GET", "/environments"], ...]（解析失败 = 脚本失明，直接报错）。
 *  注意方法链：同一路径可 `get(..).post(..).delete(..)` 链式注册多个方法，
 * 必须收齐整段 handler 链（只看第一个方法 = 漏拍 — 本脚本第一版就犯过）。
 * `.route_service(`（/mcp 的 rmcp 挂载）不是 REST 路由：不比对，由 MCP.md
 * 管辖（见头部注释与豁免清单）。 */
function parseServerRoutes(src) {
  // 段分割：每个 .route("path", <handler链>) 到下一个 .route(/.route_service/
  // /.layer/.with_state 或文末；段内收全部方法 token（fn 路径如 ::get 后无括号，
  // 不会误命中 \bget\(）
  const re = /\.route\(\s*"([^"]+)"\s*,([\s\S]*?)(?=\.route\(|\.route_service\(|\.layer\(|\.with_state\(|$)/g;
  const methodRe = /\b(get|post|put|patch|delete)\(/g;
  const out = [];
  let m;
  while ((m = re.exec(src))) {
    let mm;
    while ((mm = methodRe.exec(m[2]))) out.push([mm[1].toUpperCase(), normPath(m[1])]);
  }
  if (out.length === 0) throw new Error('server.rs 未解析到任何 .route 注册——正则失明，请修脚本');
  return out;
}

/** catalog.ts → [["GET", "/environments"], ...]。只认 API_CATALOG 数组段内的条目 */
function parseCatalog(src) {
  const start = src.indexOf('API_CATALOG');
  if (start === -1) throw new Error('catalog.ts 缺 API_CATALOG 导出');
  const seg = src.slice(start);
  // method: 'GET', path: '/environments' —— 引号单双均可，method 与 path
  // 可同行或跨行（历史上两种排版并存，漏一种 = 假阳性）
  const re = /method:\s*['"](GET|POST|PUT|PATCH|DELETE)['"]\s*,\s*path:\s*['"]([^'"]+)['"]/g;
  const out = [];
  let m;
  while ((m = re.exec(seg))) out.push([m[1], normPath(m[2])]);
  if (out.length === 0) throw new Error('catalog.ts 未解析到任何条目——正则失明，请修脚本');
  return out;
}

/** 文档 → [["GET", "/environments/{id}/activity"], ...]：只认反引号内「METHOD + /api/v1/ 路径」，
 *  query string 剥掉（?limit=50 是用法说明不是路由结构）。同一文件内重复引用只记一次。 */
function parseDocRoutes(src) {
  const out = [];
  const re = /`(GET|POST|PUT|PATCH|DELETE)\s+(\/api\/v1\/[^`\s?]+)/g;
  let m;
  while ((m = re.exec(src))) out.push([m[1], m[2]]);
  return out;
}

const serverRoutes = parseServerRoutes(fs.readFileSync(SERVER_RS, 'utf8'));
const catalogItems = parseCatalog(fs.readFileSync(CATALOG_TS, 'utf8'));
// 文档路由：file → [[METHOD, 原样路径], ...]；规范化后再与 server 集合比对
const docRoutes = DOC_FILES.flatMap((rel) =>
  parseDocRoutes(fs.readFileSync(path.join(root, rel), 'utf8')).map(([method, p]) => ({ rel, method, p })),
);
if (docRoutes.length === 0) throw new Error('文档面未解析到任何 /api/v1 路由——正则失明，请修脚本');

const key = ([m, p]) => `${m} ${p}`;
const serverSet = new Set(serverRoutes.map(key));
const catalogSet = new Set(catalogItems.map(key));

const missing = [...serverSet].filter((k) => !catalogSet.has(k) && !EXEMPT.has(k)).sort();
const stale = [...catalogSet].filter((k) => !serverSet.has(k)).sort();
const exempted = [...serverSet].filter((k) => EXEMPT.has(k) && !catalogSet.has(k)).sort();
const dupServer = serverRoutes.map(key).filter((k, i, a) => a.indexOf(k) !== i);
const dupCatalog = catalogItems.map(key).filter((k, i, a) => a.indexOf(k) !== i);
// 文档写了、server 没有：豁免清单里的基础设施端点（GET /health）允许在文档里出现
const known = new Set([...serverSet, ...EXEMPT]);
const docStaleSeen = new Set();
const docStale = docRoutes.filter(({ method, p }) => {
  const k = `${method} ${normPath(p)}`;
  if (known.has(k) || docStaleSeen.has(k)) return false;
  docStaleSeen.add(k);
  return true;
});
const docCount = new Set(docRoutes.map(({ method, p }) => `${method} ${normPath(p)}`)).size;

if (
  missing.length === 0 &&
  stale.length === 0 &&
  dupServer.length === 0 &&
  dupCatalog.length === 0 &&
  docStale.length === 0
) {
  console.log(
    `check-api-catalog: OK · server ${serverSet.size} 路由 = catalog ${catalogSet.size} 条目` +
      `（豁免 ${exempted.length} 条：${[...EXEMPT].filter((k) => !catalogSet.has(k)).join('、') || '无'}）` +
      ` · 文档面 ${docCount} 条路由均存在`,
  );
  process.exit(0);
}

console.error('check-api-catalog: 发现目录不一致\n');
if (missing.length) {
  console.error(`  [缺失] server.rs 有、catalog.ts 无（${missing.length} 条）——补条目或加豁免：`);
  missing.forEach((k) => console.error(`    - ${k}`));
}
if (stale.length) {
  console.error(`  [多余] catalog.ts 有、server.rs 无（${stale.length} 条）——过期条目应删除：`);
  stale.forEach((k) => console.error(`    - ${k}`));
}
if (dupServer.length) console.error(`  [重复] server.rs 重复注册：${[...new Set(dupServer)].join('、')}`);
if (dupCatalog.length) console.error(`  [重复] catalog.ts 重复条目：${[...new Set(dupCatalog)].join('、')}`);
if (docStale.length) {
  console.error(`  [文档漂移] AGENT-API.md / docs/guide 写了 server.rs 没有的路由（${docStale.length} 条）：`);
  docStale.forEach(({ rel, method, p }) => console.error(`    - ${rel}: ${method} ${p}`));
}
process.exit(1);
