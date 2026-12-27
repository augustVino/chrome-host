#!/usr/bin/env node
// 构建前把根目录三份 agent 向手册同步进 docs/reference/。
// 单一事实源保持在仓库根目录（远程/本地 agent 直接读根目录 md），
// 文档站只做渲染，构建时复制，避免双源漂移。docs:dev / docs:build 均先执行。
//
// 同步完立刻对生成物过一遍开源 denylist（scripts/check-open-source.mjs --only docs/reference）：
// 根目录手册里写进的真实路径 / 私网 IP 会原样上线，必须在构建前拦下——
// docs/reference/ 是 gitignored 的生成物，默认的「跟踪文件」扫描面看不见它。
// 只扫生成物不扫全仓：发布前检查的对象是站点内容；全仓扫描是 CI 的事，
// 本地构建不该被与站点无关的目录（如别处的测试夹具）的命中卡住。
import { spawnSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const MAPPING = [
  ['CLI.md', 'cli.md', 'CLI 手册'],
  ['AGENT-API.md', 'agent-api.md', 'Agent API'],
  ['MCP.md', 'mcp.md', 'MCP'],
];

const outDir = path.join(root, 'docs', 'reference');
mkdirSync(outDir, { recursive: true });

// 手册间互链（如 ](CLI.md)）复制进 docs/reference/ 后会死链，
// 改写为站点内路径；根目录源文件保持原样（仓库内 agent 直接读）
const SITE_LINKS = {
  'CLI.md': '/reference/cli',
  'AGENT-API.md': '/reference/agent-api',
  'MCP.md': '/reference/mcp',
};
const rewriteLinks = (md) =>
  md.replace(/\]\((?:\.?\/)?(CLI|AGENT-API|MCP)\.md(#[^)]*)?\)/g,
    (_, file, anchor = '') => `](${SITE_LINKS[`${file}.md`]}${anchor})`);

for (const [src, dst, title] of MAPPING) {
  const body = rewriteLinks(readFileSync(path.join(root, src), 'utf8'));
  writeFileSync(path.join(outDir, dst), `---\ntitle: ${title}\n---\n\n${body}`);
  console.log(`synced ${src} -> docs/reference/${dst}`);
}

// 与 CI / 本地 hook 同一脚本：命中即非零退出，&& 链上的 vitepress build 不会执行
const scan = spawnSync(
  process.execPath,
  [path.join(root, 'scripts/check-open-source.mjs'), '--only', 'docs/reference'],
  { stdio: 'inherit' },
);
if (scan.status !== 0) {
  console.error('sync-docs: docs/reference 同步物未通过开源 denylist，构建中止');
  process.exit(scan.status ?? 1);
}
