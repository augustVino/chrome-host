#!/usr/bin/env node
/**
 * check-mcp-tools：MCP 工具清单三方一致性守护（mcp.rs ↔ MCP.md ↔ skill/docs 站）。
 *
 *   - 代码真源：src-tauri/src/api/mcp.rs 的 `#[tool(` 属性个数与紧随其后的 fn 名
 *   - 文档：MCP.md「工具总览」表内反引号工具名集合 + 标题括号里的声明数字
 *   - 派生文案：docs/guide/skills.md、skills/chrome-host/SKILL.md、references/cli.md 里
 *     硬编码的「N 个 tools / N 个工具」计数（历史上曾漂移为 57 未被发现）
 *
 * 检查项（任一不符即非零退出）：
 *   1. 代码 #[tool( 个数 == MCP.md 总览标题声明数字
 *   2. 代码工具名集合 == MCP.md 总览表反引号工具名集合（集合比对：能抓「多一个少一个恰好抵消」）
 *   3. 代码 #[tool( 个数 == skill/docs 各处「N 个 tools/工具」声明（每处都必须等于代码数）
 *   4. 参数名粗校验（代码 → 文档单向）：每个工具的 Parameters<XxxArgs> 字段（serde camelCase，
 *      显式 rename 优先）必须在该工具的「输入」列或 `### \`tool\`` 小节里以反引号出现。
 *      只做单向 ⊆：文档多写值字面量不算错，代码加了参数文档没提才算漂移。
 *      `auto_start` 全局参数（MCP.md「调用约定」统一说明，逐行不重复）在文档含该说明时豁免。
 *
 * 用法：node scripts/check-mcp-tools.mjs   （或经 CI 调用）
 * 退出码：0 一致；1 存在差异。
 */
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const MCP_RS = path.join(root, 'src-tauri/src/api/mcp.rs');
const MCP_MD = path.join(root, 'MCP.md');
/** 除 MCP.md 外还硬编码了 MCP 工具计数的文案（「N 个 tools」/「N 个工具」两种写法） */
const COUNT_DOCS = [
  'docs/guide/skills.md',
  'skills/chrome-host/SKILL.md',
  'skills/chrome-host/references/cli.md',
];

/** mcp.rs → 工具列表：每个 `#[tool(...)]`（可跨行）之后到 `async fn <name>(...) ->` 取名，
 *  同时记下签名的 `Parameters<XxxArgs>` 结构体名（无参数工具为 null）。
 *  `#[tool_router]` / `#[tool_handler]` 不含 `(` 紧跟 `tool`，不会被 `#\[tool\(` 误命中 */
function parseMcpRs(src) {
  const tools = [];
  const re = /#\[tool\([\s\S]*?\)\]\s*(?:pub\s+)?async fn\s+([a-z_0-9]+)\s*\(([\s\S]*?)\)\s*->/g;
  let m;
  while ((m = re.exec(src))) {
    const args = /Parameters<(\w+)>/.exec(m[2]);
    tools.push({ name: m[1], args: args ? args[1] : null });
  }
  if (tools.length === 0) throw new Error('mcp.rs 未解析到任何 #[tool] —— 正则失明，请修脚本');
  return tools;
}

/** 参数结构体 → 对外字段名列表：字段 snake_case 按 struct 级 rename_all = "camelCase" 转；
 *  字段级 `#[serde(rename = "x", alias = "y")]` 以 rename 为准（alias 不算文档必须写的名字）。
 *  属性可跨多行（#[schemars(description = "...")] 很长），回溯收集到属性行块起点再找 serde(...)。 */
function parseArgsFields(src, structName) {
  const start = src.indexOf(`struct ${structName} {`);
  if (start === -1) throw new Error(`mcp.rs 未找到参数结构体 ${structName} —— 正则失明，请修脚本`);
  const body = src.slice(start, src.indexOf('\n}', start));
  const lines = body.split('\n');
  const out = [];
  for (let i = 0; i < lines.length; i++) {
    const field = /^\s+(?:pub\s+)?([a-z_][a-z0-9_]*)\s*:/.exec(lines[i]);
    if (!field) continue;
    let attrs = '';
    for (let j = i - 1; j >= 0; j--) {
      const l = lines[j];
      if (/^\s*#\[/.test(l)) {
        attrs = l + attrs;
        if (/\]\s*$/.test(l)) break;
      } else if (attrs) {
        attrs = l + attrs;
        if (/\]\s*$/.test(l)) break;
      } else break;
    }
    const rename = /serde\([^)]*\brename\s*=\s*"([^"]+)"/.exec(attrs);
    out.push(rename ? rename[1] : field[1].replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase()));
  }
  if (out.length === 0) throw new Error(`${structName} 未解析到任何字段 —— 正则失明，请修脚本`);
  return out;
}

/** 文档里「全局参数」：MCP.md 在调用约定里统一说明、各工具行不重复写的参数名。
 *  文档删掉统一说明则豁免失效（下面的检查会要求逐行出现）。 */
const GLOBAL_DOC_PARAMS = new Set(['auto_start', 'autoStart']);
const GLOBAL_DOC_MARK = '可选 `auto_start`';

/** MCP.md 总览：{ declared: 目录锚点「工具总览（N 个）」里的数字, names: 表内反引号工具名 }。
 *  总览表 = 从 `| 分组 | 工具 |` 表头起到下一个 `## ` 标题前（锚点在正文多处重复——统一取第一处） */
function parseMcpMd(src) {
  const head = src.match(/^\s*-?\s*\[工具总览（(\d+) 个）\]/m);
  if (!head) throw new Error('MCP.md 缺「工具总览（N 个）」锚点——请修脚本');
  const start = src.indexOf('| 分组 | 工具 |');
  if (start === -1) throw new Error('MCP.md 缺总览表表头「| 分组 | 工具 |」');
  const rest = src.slice(start);
  const end = rest.search(/^## /m);
  const table = end === -1 ? rest : rest.slice(0, end);
  const names = [...table.matchAll(/`([a-z_0-9]+)`/g)].map((m) => m[1]);
  if (names.length === 0) throw new Error('MCP.md 总览表未解析到任何工具名 —— 正则失明，请修脚本');
  return { declared: Number(head[1]), names };
}

const mcpRs = fs.readFileSync(MCP_RS, 'utf8');
const mcpMd = fs.readFileSync(MCP_MD, 'utf8');
const codeTools = parseMcpRs(mcpRs);
const codeNames = codeTools.map((t) => t.name);
const doc = parseMcpMd(mcpMd);
const globalParamsDocced = mcpMd.includes(GLOBAL_DOC_MARK);
const codeSet = new Set(codeNames);
const docSet = new Set(doc.names);
const onlyInCode = [...codeSet].filter((n) => !docSet.has(n)).sort();
const onlyInDoc = [...docSet].filter((n) => !codeSet.has(n)).sort();
const dupCode = codeNames.filter((n, i, a) => a.indexOf(n) !== i);

const problems = [];
if (codeNames.length !== doc.declared) {
  problems.push(`计数不符：mcp.rs #[tool( ${codeNames.length} 个 ≠ MCP.md 总览标题声明 ${doc.declared} 个`);
}
if (onlyInCode.length) problems.push(`代码有、文档无：${onlyInCode.join('、')}`);
if (onlyInDoc.length) problems.push(`文档有、代码无：${onlyInDoc.join('、')}`);
if (dupCode.length) problems.push(`mcp.rs 工具名重复：${[...new Set(dupCode)].join('、')}`);

// —— 4. 参数名粗校验（代码 → 文档单向）——
// 文档侧每个工具的「输入」文本：优先总览/分组表里 `| `tool` | 输入 | 说明 |` 的输入列；
// 表里没有的工具（login_profile / session_status）取 `### `tool`` 小节正文到下一个标题前。
const docRows = new Map();
for (const line of mcpMd.split('\n')) {
  const m = /^\|\s*`([a-z_0-9]+)`\s*\|/.exec(line);
  if (m) docRows.set(m[1], (docRows.get(m[1]) ?? '') + line.split('|')[2]);
}
const docSection = (name) => {
  const start = mcpMd.search(new RegExp(`^###\\s+\`${name}\`\\s*$`, 'm'));
  if (start === -1) return '';
  // 跳过标题行本身再找下一个标题，否则小节标题自己就把范围截成 0
  const body = mcpMd.slice(mcpMd.indexOf('\n', start) + 1);
  const end = body.search(/^#{2,3}\s/m);
  return end === -1 ? body : body.slice(0, end);
};
const mentionsParam = (text, n) => text.includes(`\`${n}\``) || text.includes(`\`${n}:`);
for (const { name, args } of codeTools) {
  if (!args) continue;
  const input = docRows.get(name) ?? docSection(name);
  if (!input) continue; // 文档缺整行已由上面「代码有、文档无」报过，不重复
  for (const field of parseArgsFields(mcpRs, args)) {
    if (GLOBAL_DOC_PARAMS.has(field) && globalParamsDocced) continue;
    if (!mentionsParam(input, field)) {
      problems.push(`参数未入文档：${name} 的入参 \`${field}\`（${args}）未在该工具的「输入」列 / 小节出现`);
    }
  }
}

for (const rel of COUNT_DOCS) {
  const counts = [...fs.readFileSync(path.join(root, rel), 'utf8').matchAll(/(\d+)\s*个\s*(?:tools|工具)/g)].map((m) => Number(m[1]));
  if (counts.length === 0) problems.push(`${rel} 未找到「N 个 tools/工具」计数——文案已改写请同步脚本 COUNT_DOCS`);
  for (const n of counts) {
    if (n !== codeNames.length) problems.push(`计数不符：${rel} 声明 ${n} 个 ≠ mcp.rs #[tool( ${codeNames.length} 个`);
  }
}

if (problems.length === 0) {
  console.log(
    `check-mcp-tools: OK · mcp.rs ${codeNames.length} 个 #[tool] = MCP.md 总览 ${doc.declared} 个（集合一致）` +
      ` · 入参名代码→文档单向一致`,
  );
  process.exit(0);
}
console.error('check-mcp-tools: 发现 MCP 工具清单不一致\n');
problems.forEach((p) => console.error(`  - ${p}`));
process.exit(1);
