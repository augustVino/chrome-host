#!/usr/bin/env node
/**
 * check-color-palette：环境身份色 g1..g8 三方同源守护。
 *
 * 同一组首色在三处各写一份，改一处不改另两处就是「环境卡是 g3、Chrome 主题却是 g5」的静默分叉：
 *   1. src/main.css                       `.g1 { --ga: #6c71e0; ... }`       前端渐变首色
 *   2. src/lib/envColor.ts                ENV_COLOR_SWATCHES[].color        前端色板 / 选择器色块
 *   3. src-tauri/src/domain/env_color.rs  GRADIENT_PRIMARY[(u8,u8,u8);8]    后端取色（主题色 / 头像 / 色标）
 * 另校验 env_color.rs 的 COLOR_KEYS 顺序恰为 g1..g8（服务层白名单）。
 *
 * 用正则读源码、不编译：秒级、零 Rust 依赖，可进 CI。任何一侧解析不到 8 项视为脚本失明直接报错
 * （解析失败不能表现为「一致」）。
 *
 * 用法：node scripts/check-color-palette.mjs   （或 pnpm check:colors）
 * 退出码：0 三方一致；1 存在差异 / 解析失败。
 */
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const read = (rel) => fs.readFileSync(path.join(root, rel), 'utf8');

const HEX = /#([0-9a-fA-F]{6})\b/;
const lower = (hex) => hex.toLowerCase();
const fail = (msg) => {
  console.error(`check-color-palette: ${msg}`);
  process.exit(1);
};

/** 期望形态：{ g1: '#6c71e0', ... g8 }；缺项 / 多项 / 乱序都在这里统一判 */
function expectFull(map, side) {
  for (let i = 1; i <= 8; i++) {
    if (!map[`g${i}`]) fail(`${side} 缺少 g${i}——色板必须恰好 g1..g8`);
  }
  const extra = Object.keys(map).filter((k) => !/^g[1-8]$/.test(k));
  if (extra.length) fail(`${side} 出现未知色号 ${extra.join('、')}`);
  return Object.fromEntries(Object.entries(map).map(([k, v]) => [k, lower(v)]));
}

// 1. main.css：`.g1 { --ga: #6c71e0; --gb: ...; }`
function parseCss(src) {
  const map = {};
  for (const m of src.matchAll(/\.g([1-8])\s*\{[^}]*?--ga:\s*(#[0-9a-fA-F]{6})/g)) map[`g${m[1]}`] = m[2];
  if (Object.keys(map).length === 0) fail('src/main.css 未解析到 .g1-.g8 的 --ga——正则失明，请修脚本');
  return expectFull(map, 'src/main.css');
}

// 2. envColor.ts：`{ key: 'g1', color: '#6c71e0' }`
function parseSwatches(src) {
  const map = {};
  for (const m of src.matchAll(/\{\s*key:\s*'(g[1-8])'\s*,\s*color:\s*'(#[0-9a-fA-F]{6})'\s*\}/g)) map[m[1]] = m[2];
  if (Object.keys(map).length === 0) fail('src/lib/envColor.ts 未解析到 ENV_COLOR_SWATCHES——正则失明，请修脚本');
  return expectFull(map, 'src/lib/envColor.ts');
}

// 3. env_color.rs：`const GRADIENT_PRIMARY: [(u8, u8, u8); 8] = [ (0x6c, 0x71, 0xe0), ... ];`
function parseRust(src) {
  const head = src.match(/const\s+GRADIENT_PRIMARY\s*:\s*\[\(u8,\s*u8,\s*u8\);\s*8\]\s*=\s*\[([\s\S]*?)\];/);
  if (!head) fail('env_color.rs 未找到 GRADIENT_PRIMARY 数组——正则失明，请修脚本');
  const map = {};
  let i = 0;
  for (const m of head[1].matchAll(/\(\s*0x([0-9a-fA-F]{2})\s*,\s*0x([0-9a-fA-F]{2})\s*,\s*0x([0-9a-fA-F]{2})\s*\)/g)) {
    i += 1;
    map[`g${i}`] = `#${m[1]}${m[2]}${m[3]}`;
  }
  if (i === 0) fail('env_color.rs GRADIENT_PRIMARY 未解析到任何 (u8,u8,u8) 三元组——正则失明，请修脚本');
  const normalized = expectFull(map, 'src-tauri/src/domain/env_color.rs');

  // COLOR_KEYS：服务层白名单，顺序必须与色板一致
  const keys = src.match(/const\s+COLOR_KEYS\s*:\s*\[&str;\s*8\]\s*=\s*\[([^\]]*)\]/);
  if (!keys) fail('env_color.rs 未找到 COLOR_KEYS——正则失明，请修脚本');
  const list = [...keys[1].matchAll(/"([^"]+)"/g)].map((m) => m[1]);
  const want = Array.from({ length: 8 }, (_, k) => `g${k + 1}`);
  if (list.join(',') !== want.join(',')) {
    fail(`env_color.rs COLOR_KEYS 顺序须为 ${want.join(',')}，实际 ${list.join(',')}`);
  }
  return normalized;
}

const sides = {
  'src/main.css': parseCss(read('src/main.css')),
  'src/lib/envColor.ts': parseSwatches(read('src/lib/envColor.ts')),
  'src-tauri/src/domain/env_color.rs': parseRust(read('src-tauri/src/domain/env_color.rs')),
};

const diffs = [];
for (let i = 1; i <= 8; i++) {
  const k = `g${i}`;
  const values = Object.entries(sides).map(([side, map]) => `${side}=${map[k]}`);
  if (new Set(values.map((v) => v.split('=')[1])).size > 1) diffs.push(`${k}: ${values.join('  ')}`);
}

if (diffs.length) {
  console.error('check-color-palette: g1..g8 三方首色不一致\n');
  diffs.forEach((d) => console.error(`  ${d}`));
  console.error('\n  三处必须同源同序：改色时 src/main.css / src/lib/envColor.ts / env_color.rs 一起改。');
  process.exit(1);
}
console.log(
  `check-color-palette: OK · g1..g8 三方同源（${Array.from({ length: 8 }, (_, k) => sides['src/main.css'][`g${k + 1}`]).join(' ')}）`,
);
