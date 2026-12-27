#!/usr/bin/env node
/**
 * check-open-source：开源泄漏 denylist 守护。
 *
 * 本仓库公开开源，任何入库内容随 push 公开——本脚本是 CI / 文档站构建 / 本地 hook 共用的
 * 唯一扫描入口：命中即打印 file:line 并非零退出。
 *
 * 扫描面：
 *   默认        git 跟踪文件（未跟踪 / 被忽略的内部文档天然不在扫描面）
 *   --staged    仅暂存区变更文件（pre-commit 用）
 *   --extra P   在默认扫描面之外追加未跟踪的文件或目录（可重复）
 *   --only P    只扫给定文件/目录、不扫跟踪文件（文档站构建前只查生成物 docs/reference：
 *               全量扫描是 CI 的事，本地构建不该被无关目录的命中卡住；可重复）
 * 二进制与超大文件跳过；目录遍历时跳过 node_modules / dist / target / .git / cache。
 *
 * 规则（R 编号即输出里的标签）：
 *   R1 local-user-path  含真实本机用户名的绝对路径 `/Users/<name>`、`/home/<name>`。
 *                       占位符（example / x / user / <name> 等）放行；≤2 字符放行（兼容 /home/a 一类夹具）
 *   R2 rfc1918          RFC 1918 私网 IP，仅文档面（docs/**、根目录 *.md、skills/**）：文档里的 IP
 *                       一律用 RFC 5737 的 192.0.2.x / 198.51.100.x。代码夹具不在本规则内（不是泄漏面）
 *   R3 email            非占位域的邮箱字面量（放行 example.com/org/net、example.invalid、cloud-desktop.internal）
 *   R4 local-identity   本机身份词：登录用户名、~/.ssh/config 的 Host 别名。只在开发机从系统派生，
 *                       CI 环境变量存在时不启用；脚本自身不含任何真实词
 *   R5 local-denylist   CHROME_HOST_DENYLIST_FILE 或 .githooks/denylist.local 里的扩展正则（每行一条，# 开头为注释）
 *
 * 为什么公司域 / 真实 SSH 别名不直接写进本脚本：脚本入库即公开，写进来等于自己泄漏。
 * 两条替代路径都不落盘到仓库——R4 从本机系统派生，R5 读被 *.local 忽略的本地文件。
 *
 * 用法：node scripts/check-open-source.mjs [--staged] [--extra <path>]...   （或 pnpm check:open-source）
 * 退出码：0 干净；1 存在命中；2 用法 / IO 错误。
 */
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const USAGE =
  '用法：node scripts/check-open-source.mjs [--staged] [--extra <path>]... [--only <path>]...';

const usage = (msg) => {
  console.error(`check-open-source: ${msg}\n${USAGE}`);
  process.exit(2);
};

// —— 参数 ——
let stagedOnly = false;
const extraPaths = [];
const onlyPaths = [];
for (let i = 2; i < process.argv.length; i++) {
  const a = process.argv[i];
  if (a === '--staged') stagedOnly = true;
  else if (a === '--extra' || a === '--only') {
    const v = process.argv[++i];
    if (!v) usage(`${a} 缺少路径`);
    (a === '--extra' ? extraPaths : onlyPaths).push(v);
  } else if (a === '-h' || a === '--help') {
    console.log(USAGE);
    process.exit(0);
  } else usage(`未知参数 ${a}`);
}

// —— 文件清单 ——
const SKIP_DIRS = new Set(['node_modules', 'dist', 'target', '.git', 'cache']);
const gitZ = (gitArgs) =>
  execFileSync('git', gitArgs, { cwd: root, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })
    .split('\0')
    .filter(Boolean);

function walk(abs, out) {
  for (const d of fs.readdirSync(abs, { withFileTypes: true })) {
    if (SKIP_DIRS.has(d.name)) continue;
    const p = path.join(abs, d.name);
    if (d.isDirectory()) walk(p, out);
    else if (d.isFile()) out.push(p);
  }
}

const files = new Set();
const addPaths = (list, flag) => {
  for (const e of list) {
    const abs = path.resolve(root, e);
    if (!fs.existsSync(abs)) usage(`${flag} 路径不存在：${e}`);
    if (fs.statSync(abs).isDirectory()) {
      const out = [];
      walk(abs, out);
      out.forEach((f) => files.add(f));
    } else files.add(abs);
  }
};
if (onlyPaths.length > 0) {
  addPaths(onlyPaths, '--only');
} else {
  if (stagedOnly) {
    for (const rel of gitZ(['diff', '--cached', '--name-only', '-z', '--diff-filter=ACM'])) files.add(path.join(root, rel));
  } else {
    for (const rel of gitZ(['ls-files', '-z', '--cached'])) files.add(path.join(root, rel));
  }
  addPaths(extraPaths, '--extra');
}

/** 读文本；工作区已删除的索引项 / 二进制 / 超大文件返回 null（不扫不报） */
const readText = (abs) => {
  let buf;
  try {
    buf = fs.readFileSync(abs);
  } catch {
    return null;
  }
  if (buf.length > 8 * 1024 * 1024) return null;
  if (buf.subarray(0, 8000).includes(0)) return null;
  return buf.toString('utf8');
};

// —— 规则 ——
const isDocSurface = (rel) =>
  rel.startsWith('docs/') || rel.startsWith('skills/') || /^[\w.-]+\.md$/i.test(rel);

/** R1 放行的用户名段：约定占位符 + 模板形态（<name> / {name} / $USER） */
const PLACEHOLDER_USER = /^(?:example|x|user|you|username|name|foo|bar|placeholder|<[^>]*>|\{[^}]*\}|\$.*)$/i;

const RFC1918 =
  /\b(?:10\.\d{1,3}\.\d{1,3}\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3}|192\.168\.\d{1,3}\.\d{1,3})\b/g;

/** R3 放行的邮箱域（含子域） */
const EMAIL_DOMAIN_ALLOW = ['example.com', 'example.org', 'example.net', 'example.invalid', 'cloud-desktop.internal'];
const EMAIL = /([A-Za-z0-9._%+-]+)@([A-Za-z][A-Za-z0-9-]*(?:\.[A-Za-z][A-Za-z0-9-]*)*\.[A-Za-z]{2,})/g;
const emailAllowed = (domain) => {
  const d = domain.toLowerCase();
  return EMAIL_DOMAIN_ALLOW.some((a) => d === a || d.endsWith(`.${a}`));
};

/** R4：本机身份词（登录用户名 + ~/.ssh/config 的 Host 别名），整词、忽略大小写匹配。
 *  常见通用词剔除——用户名叫 user/dev 时不能把全部占位示例打红；短于 3 字符的词信息量太低同样剔除。 */
const GENERIC_IDENTITY = new Set([
  'user', 'dev', 'test', 'runner', 'admin', 'root', 'host', 'mac', 'ubuntu', 'vagrant', 'git', 'ssh', 'local',
]);
function localIdentityTerms() {
  if (process.env.CI) return [];
  const terms = new Set();
  try {
    const u = os.userInfo().username;
    if (u) terms.add(u);
  } catch {
    /* 无用户信息系统：跳过 */
  }
  if (process.env.HOME) terms.add(path.basename(process.env.HOME));
  try {
    const cfg = fs.readFileSync(path.join(os.homedir(), '.ssh', 'config'), 'utf8');
    for (const m of cfg.matchAll(/^\s*Host\s+(.+)$/gm)) {
      for (const h of m[1].split(/\s+/)) {
        // 通配 / 带点的 Host 不是别名（*、*.corp、github.com）
        if (h && !/[*?.]/.test(h)) terms.add(h);
      }
    }
  } catch {
    /* 无 ssh config：跳过 */
  }
  return [...terms].filter((t) => t.length >= 3 && !GENERIC_IDENTITY.has(t.toLowerCase()));
}
const identityTerms = localIdentityTerms();
const identityRules = identityTerms.map((term) => {
  const t = term.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  // 左侧不吃连字符（augustXxx 这类拼接词不算出现），右侧允许连字符（alias-host 形态算出现）
  return new RegExp(`(?<![\\w-])${t}(?!\\w)`, 'gi');
});

/** R5：本地扩展 denylist。每行一条正则源（忽略大小写），空行与 # 注释跳过 */
function localDenylist() {
  const file = process.env.CHROME_HOST_DENYLIST_FILE || path.join(root, '.githooks', 'denylist.local');
  let text;
  try {
    text = fs.readFileSync(file, 'utf8');
  } catch {
    return [];
  }
  const out = [];
  for (const raw of text.split('\n')) {
    const line = raw.trim();
    if (!line || line.startsWith('#')) continue;
    try {
      out.push(new RegExp(line, 'gi')); // matchAll 需要全局正则
    } catch (e) {
      usage(`denylist 正则非法（${file}）：${line} → ${e.message}`);
    }
  }
  return out;
}
const denylist = localDenylist();

const rules = [
  {
    id: 'R1 local-user-path',
    scope: () => true,
    scan: (line) =>
      [...line.matchAll(/[\\/]Users[\\/]([A-Za-z0-9._-]+)/g), ...line.matchAll(/\/home\/([A-Za-z0-9._-]+)/g)]
        .filter((m) => !(m[1].length <= 2 || PLACEHOLDER_USER.test(m[1])))
        .map((m) => `路径含非占位用户名「${m[1]}」，请改 /Users/example、/Users/x`),
  },
  {
    id: 'R2 rfc1918',
    scope: isDocSurface,
    scan: (line) =>
      [...line.matchAll(RFC1918)].map(() => '文档面出现私网 IP，占位请用 192.0.2.x / 198.51.100.x'),
  },
  {
    id: 'R3 email',
    scope: () => true,
    scan: (line) =>
      [...line.matchAll(EMAIL)]
        .filter((m) => !emailAllowed(m[2]))
        .map((m) => `邮箱域「${m[2]}」不在占位白名单，请用 user@example.com`),
  },
  {
    id: 'R4 local-identity',
    // LICENSE 的版权署名是作者有意公开的身份，不在此规则内
    scope: (rel) => rel !== 'LICENSE',
    scan: (line) =>
      identityRules.flatMap((re) => {
        re.lastIndex = 0;
        return [...line.matchAll(re)].map(() => '出现本机身份词（登录用户名 / SSH 别名）');
      }),
  },
  {
    id: 'R5 local-denylist',
    scope: () => true,
    scan: (line) =>
      denylist.flatMap((re) => {
        re.lastIndex = 0;
        return [...line.matchAll(re)].map(() => '命中本地扩展 denylist');
      }),
  },
];

// —— 扫描 ——
const hits = []; // { rel, line, rule, why, excerpt }
const count = new Map();
const seen = new Set(); // 同一行只报第一条命中的规则（R1 比 R4 更具体，先报先得）
for (const abs of files) {
  const text = readText(abs);
  if (text === null) continue;
  const rel = path.relative(root, abs).split(path.sep).join('/');
  const lines = text.split('\n');
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].replace(/\r$/, '');
    for (const rule of rules) {
      if (!rule.scope(rel)) continue;
      for (const why of rule.scan(line)) {
        if (seen.has(`${rel}:${i + 1}`)) continue;
        seen.add(`${rel}:${i + 1}`);
        hits.push({ rel, line: i + 1, rule: rule.id, why, excerpt: line.trim().slice(0, 120) });
        count.set(rule.id, (count.get(rule.id) ?? 0) + 1);
      }
    }
  }
}

if (hits.length === 0) {
  const scope =
    onlyPaths.length > 0
      ? `指定路径 ${files.size} 个文件（${onlyPaths.join(' ')}）`
      : stagedOnly
        ? `暂存区 ${files.size} 个文件`
        : `跟踪文件 ${files.size} 个`;
  const extraNote = extraPaths.length ? ` + --extra ${extraPaths.join(' ')}` : '';
  const local = identityRules.length ? `；本机身份词 ${identityRules.length} 个已加载` : '';
  const deny = denylist.length ? `；本地扩展 denylist ${denylist.length} 条已加载` : '';
  console.log(`check-open-source: OK · ${scope}${extraNote}（R1 路径 / R2 私网 IP / R3 邮箱${local}${deny}）`);
  process.exit(0);
}

console.error(`check-open-source: ${hits.length} 处命中\n`);
for (const h of hits) {
  console.error(`  ${h.rel}:${h.line}: [${h.rule}] ${h.why}\n      ${h.excerpt}`);
}
console.error('\n  修法：改占位符（/Users/example、user@example.com、192.0.2.x、Host cloud-desktop）；');
console.error('  确属误报：本地提交可 git commit --no-verify 越过，但 CI 同一脚本与 gitleaks 仍会兜底。');
process.exit(1);
