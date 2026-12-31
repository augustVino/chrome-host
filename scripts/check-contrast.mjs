#!/usr/bin/env node
/**
 * check-contrast：设计 token 的文字可读性守护（亮 / 暗双主题）。
 *
 * 为什么要有这个脚本：走查里最刺眼的可读性问题都来自 token 数值（辅助灰 2.21:1、成功绿 3.87:1、
 * 危险按钮白字 2.99:1），而这类回归在肉眼评审里几乎必然漏掉。这里直接解析 src/main.css 的
 * `:root` 与暗色 `@media (prefers-color-scheme: dark)` 的 token，按 WCAG 相对亮度公式算出
 * 承载信息的关键组合的对比度，低于 AA（正文 4.5:1）即失败——改坏任何一个 token 都会红。
 *
 * 覆盖的组合（每个主题各算一份）：
 *   正文 / 辅助说明 / 元信息（ink、ink-2、ink-3）在卡片底与 inset 底上
 *   状态文字（run-text、coral、amber、brand）在卡片底与各自的淡色底（徽标 / 横幅）上
 *   淡色底的底色来自 *-fill 装饰 token（界面实际如此），文字仍用文字 token（coral / amber）
 *   白字在品牌填充（brand-fill ×2）、危险填充（danger-fill）、Toast 底上
 *   Hero 白字 / 半透明白字在 brand-fill ×2 上（运行概览模态把 Hero 放进了 .panel）
 *   薄荷主按钮的深绿字（.btn-mint 的 color）在 mint 上
 * 渐变按钮只查基准色：渐变另一端若朝更深处（见 main.css 注释）只会提高白字对比度；
 * 若哪天有人把另一端改成朝白色混色，需在下方补一条「最亮 stop」的检查。
 *
 * 另查字号底线：main.css 中任何 font-size < 12px 都判失败（10–11px 的信息文字在 1080×720 上不可读）。
 *
 * 用法：node scripts/check-contrast.mjs   （或 pnpm check:contrast）
 * 退出码：0 全部达标；1 存在不达标组合 / 解析失败。
 */
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const cssPath = path.join(root, 'src/main.css');
const css = fs.readFileSync(cssPath, 'utf8').replace(/\/\*[\s\S]*?\*\//g, (m) => m.replace(/[^\n]/g, ' '));

const MIN_RATIO = 4.5;
const MIN_FONT_PX = 12;
const fail = (msg) => {
  console.error(`check-contrast: ${msg}`);
  process.exit(1);
};

// ───────── CSS 解析：token 与规则块 ─────────

/** 顺序扫描出每个规则块（支持 @media 嵌套）：{ selector, decls } */
function parseRules(src) {
  const rules = [];
  const stack = [];
  let buf = '';
  let line = 1;
  let bufLine = 1;
  for (let i = 0; i < src.length; i++) {
    const ch = src[i];
    if (ch === '\n') line += 1;
    if (ch === '{') {
      stack.push({ sel: buf.trim(), line: bufLine });
      buf = '';
      bufLine = line;
    } else if (ch === '}') {
      const top = stack[stack.length - 1];
      rules.push({ parents: stack.slice(0, -1).map((s) => s.sel), selector: top?.sel ?? '', decls: buf, line: top?.line ?? line });
      stack.pop();
      buf = '';
      bufLine = line;
    } else {
      buf += ch;
    }
  }
  return rules;
}

const rules = parseRules(css);

/** 从声明块里提取 `--x: value` */
function parseTokens(decls) {
  const out = {};
  for (const m of decls.matchAll(/(--[a-z0-9-]+)\s*:\s*([^;]+);/gi)) out[m[1]] = m[2].trim();
  return out;
}

const rootRules = rules.filter((r) => r.selector === ':root' || r.selector === 'html');
const lightDecls = rootRules.filter((r) => !r.parents.some((p) => p.includes('prefers-color-scheme: dark')));
const darkDecls = rootRules.filter((r) => r.parents.some((p) => p.includes('prefers-color-scheme: dark')));
if (!lightDecls.length || !darkDecls.length) fail('src/main.css 未解析到亮色或暗色 :root token——正则/解析器失明，请修脚本');

const rawLight = Object.assign({}, ...lightDecls.map((r) => parseTokens(r.decls)));
const rawDark = { ...rawLight, ...Object.assign({}, ...darkDecls.map((r) => parseTokens(r.decls))) };

/** rgb 三元组 / #hex / rgba() 统一成 [r,g,b]（可带 alpha） */
function parseColor(value, tokens, depth = 0) {
  if (depth > 8) fail(`token 变量引用成环：${value}`);
  const v = value.trim();
  const ref = v.match(/^var\(\s*(--[a-z0-9-]+)\s*\)$/i);
  if (ref) {
    if (!(ref[1] in tokens)) fail(`引用了未定义的 token ${ref[1]}`);
    return parseColor(tokens[ref[1]], tokens, depth + 1);
  }
  const hex = v.match(/^#([0-9a-f]{6})$/i);
  if (hex) {
    const n = parseInt(hex[1], 16);
    return [(n >> 16) & 255, (n >> 8) & 255, n & 255, 1];
  }
  const fn = v.match(/^rgba?\(\s*([\d.]+)[ ,]+([\d.]+)[ ,]+([\d.]+)(?:[ ,/]+([\d.%]+))?\s*\)$/i);
  if (fn) {
    const a = fn[4] === undefined ? 1 : fn[4].endsWith('%') ? parseFloat(fn[4]) / 100 : parseFloat(fn[4]);
    return [Number(fn[1]), Number(fn[2]), Number(fn[3]), a];
  }
  const tr = v.match(/^([\d.]+)\s+([\d.]+)\s+([\d.]+)$/);
  if (tr) return [Number(tr[1]), Number(tr[2]), Number(tr[3]), 1];
  fail(`无法解析颜色值：${value}`);
}

// ───────── WCAG 对比度 ─────────

const channel = (v) => {
  const s = v / 255;
  return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
};
const luminance = ([r, g, b]) => 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
const contrast = (a, b) => {
  const [l1, l2] = [luminance(a), luminance(b)];
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
};
/** 半透明前景叠在不透明底上（徽标 / 横幅的淡色底） */
const over = (fg, bg, alpha = fg[3]) => [
  Math.round(fg[0] * alpha + bg[0] * (1 - alpha)),
  Math.round(fg[1] * alpha + bg[1] * (1 - alpha)),
  Math.round(fg[2] * alpha + bg[2] * (1 - alpha)),
  1,
];

// ───────── 逐个主题核对关键组合 ─────────

// `.btn-mint` 的深绿文字是字面量（不随主题变），从规则里读出来，避免脚本与样式各写一份
const mintBtn = rules.find((r) => r.selector === '.btn-mint');
const mintBtnText = mintBtn?.decls.match(/(?:^|[;\s])color:\s*(#[0-9a-fA-F]{6})/)?.[1];
if (!mintBtnText) fail('未解析到 .btn-mint 的文字颜色——规则改名后请同步脚本');

const WHITE = [255, 255, 255, 1];
const MINT_BTN_TEXT = parseColor(mintBtnText, {});

/** @param {Record<string,string>} raw @param {'light'|'dark'} name */
function buildChecks(raw, name) {
  const t = (k) => {
    if (!(`--${k}` in raw)) fail(`${name} 缺少 token --${k}`);
    return parseColor(raw[`--${k}`], raw);
  };
  const card = t('glass-solid');
  const inset = over(t('inset'), card);
  const mint = t('mint');
  const coral = t('coral');
  const amber = t('amber');
  // 非文字装饰色（圆点 / 徽标淡底 / 光晕）：缺任何一个都直接 fail（t() 内部检查）
  const coralFill = t('coral-fill');
  const amberFill = t('amber-fill');
  const brand = t('brand');
  const brandFill = t('brand-fill');
  const brandFill2 = t('brand-fill-2');
  const heroChip = t('hero-chip');
  const tint = (c, a, base = card) => over(c, base, a);
  return [
    { label: '正文 ink on 卡片底', fg: t('ink'), bg: card },
    { label: '正文 ink-2 on 卡片底', fg: t('ink-2'), bg: card },
    { label: '辅助说明 ink-3 on 卡片底', fg: t('ink-3'), bg: card },
    { label: '辅助说明 ink-3 on inset 底', fg: t('ink-3'), bg: inset },
    { label: '运行/成功 run-text on 卡片底', fg: t('run-text'), bg: card },
    { label: '运行/成功 run-text on mint 18% 徽标底', fg: t('run-text'), bg: tint(mint, 0.18) },
    { label: '错误 coral on 卡片底', fg: coral, bg: card },
    { label: '错误 coral on coral-fill 15% 淡底', fg: coral, bg: tint(coralFill, 0.15) },
    { label: '错误 coral on coral-fill 16% 淡底', fg: coral, bg: tint(coralFill, 0.16) },
    { label: '警示 amber on 卡片底', fg: amber, bg: card },
    { label: '警示 amber on amber-fill 16% 淡底', fg: amber, bg: tint(amberFill, 0.16) },
    { label: '警示 amber on amber-fill 18% 淡底', fg: amber, bg: tint(amberFill, 0.18) },
    { label: '链接 brand on 卡片底', fg: brand, bg: card },
    { label: '链接 brand on brand 15% 淡底', fg: brand, bg: tint(brand, 0.15) },
    { label: '按钮白字 on brand-fill', fg: WHITE, bg: brandFill },
    { label: '按钮白字 on brand-fill-2', fg: WHITE, bg: brandFill2 },
    { label: 'Hero 副标题白字 on brand-fill', fg: WHITE, bg: brandFill },
    { label: 'Hero 副标题白字 on brand-fill-2', fg: WHITE, bg: brandFill2 },
    { label: 'Hero 次要白字 95% on brand-fill-2', fg: over(WHITE, brandFill2, 0.95), bg: brandFill2 },
    {
      label: 'Hero 徽标白字 on hero-chip 淡底叠 brand-fill-2',
      fg: WHITE,
      bg: over(heroChip, brandFill2, heroChip[3]),
    },
    { label: '危险按钮白字 on danger-fill', fg: WHITE, bg: t('danger-fill') },
    { label: 'Toast 白字 on toast 底', fg: WHITE, bg: t('toast') },
    { label: '薄荷按钮深绿字 on mint', fg: MINT_BTN_TEXT, bg: mint },
  ];
}

const fmt = (c) => `rgb(${c[0]}, ${c[1]}, ${c[2]})`;
let failures = 0;
for (const [name, raw] of [
  ['亮色', rawLight],
  ['暗色', rawDark],
]) {
  console.log(`\n[${name}] WCAG AA 文字对比度（阈值 ${MIN_RATIO}:1）`);
  for (const { label, fg, bg } of buildChecks(raw, name)) {
    const ratio = contrast(fg, bg);
    const ok = ratio >= MIN_RATIO;
    if (!ok) failures += 1;
    console.log(`${ok ? '  ok  ' : ' FAIL '}  ${ratio.toFixed(2).padStart(5)}:1  ${label}  (${fmt(fg)} on ${fmt(bg)})`);
  }
}

// ───────── 字号底线 ─────────

console.log(`\n字号底线（≥ ${MIN_FONT_PX}px）`);
const smalls = [];
for (const r of rules) {
  for (const m of r.decls.matchAll(/font-size\s*:\s*([\d.]+)px/g)) {
    const px = Number(m[1]);
    if (px < MIN_FONT_PX) smalls.push({ selector: r.selector, px, line: r.line });
  }
}
if (smalls.length) {
  failures += smalls.length;
  for (const s of smalls) console.error(` FAIL  ${s.selector} 声明了 font-size: ${s.px}px（main.css:${s.line}）`);
} else {
  console.log(`  ok    main.css 中所有 font-size 均 ≥ ${MIN_FONT_PX}px`);
}

if (failures > 0) {
  console.error(`\ncheck-contrast: ${failures} 项不达标`);
  process.exit(1);
}
console.log('\ncheck-contrast: 全部达标');
