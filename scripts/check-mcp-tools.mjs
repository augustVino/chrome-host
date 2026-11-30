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

/** mcp.rs → 工具名列表：每个 `#[tool(...)]`（可跨行）之后到下一个 `async fn <name>(` 取名。
 *  `#[tool_router]` / `#[tool_handler]` 不含 `(` 紧跟 `tool`，不会被 `#\[tool\(` 误命中 */
function parseMcpRs(src) {
  const names = [];
  const re = /#\[tool\([\s\S]*?\)\]\s*(?:pub\s+)?async fn\s+([a-z_0-9]+)\s*(?:<|\()/g;
  let m;
  while ((m = re.exec(src))) names.push(m[1]);
  if (names.length === 0) throw new Error('mcp.rs 未解析到任何 #[tool] —— 正则失明，请修脚本');
  return names;
}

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

const codeNames = parseMcpRs(fs.readFileSync(MCP_RS, 'utf8'));
const doc = parseMcpMd(fs.readFileSync(MCP_MD, 'utf8'));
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

for (const rel of COUNT_DOCS) {
  const counts = [...fs.readFileSync(path.join(root, rel), 'utf8').matchAll(/(\d+)\s*个\s*(?:tools|工具)/g)].map((m) => Number(m[1]));
  if (counts.length === 0) problems.push(`${rel} 未找到「N 个 tools/工具」计数——文案已改写请同步脚本 COUNT_DOCS`);
  for (const n of counts) {
    if (n !== codeNames.length) problems.push(`计数不符：${rel} 声明 ${n} 个 ≠ mcp.rs #[tool( ${codeNames.length} 个`);
  }
}

if (problems.length === 0) {
  console.log(`check-mcp-tools: OK · mcp.rs ${codeNames.length} 个 #[tool] = MCP.md 总览 ${doc.declared} 个（集合一致）`);
  process.exit(0);
}
console.error('check-mcp-tools: 发现 MCP 工具清单不一致\n');
problems.forEach((p) => console.error(`  - ${p}`));
process.exit(1);
