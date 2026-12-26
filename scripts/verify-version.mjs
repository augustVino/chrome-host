#!/usr/bin/env node
/**
 * 发版守门：校验仓库内版本号与 tag 一致，不一致直接退出非零。
 * 由 .github/workflows/release.yml 在 build / cli-binaries 两个 job 调用：
 *   node scripts/verify-version.mjs 0.9.4
 *
 * 版本唯一来源是 chore(release) commit（AGENTS.md），CI 不改写只校验。
 * 此前按 tag 改写 Cargo.toml 但 Cargo.lock 不会同步，产物自报版本与 lock 脱节。
 *
 * 行尾无关：Windows runner 的 actions/checkout 默认 autocrlf=true，文件是 CRLF，
 * 解析不能假设 \n（v0.9.4 首跑 Windows job 因此误报 Cargo.lock 缺包）。
 */
import { readFileSync } from 'node:fs';

const want = process.argv[2];
if (!want) {
  console.error('usage: node scripts/verify-version.mjs <version>');
  process.exit(2);
}

const read = (f) => readFileSync(f, 'utf8').replace(/\r\n/g, '\n');

/** 文件 → 版本提取器；返回 undefined 表示文件格式异常 */
const FILES = {
  'package.json': (s) => JSON.parse(s).version,
  'src-tauri/tauri.conf.json': (s) => JSON.parse(s).version,
  'src-tauri/Cargo.toml': (s) => /^version = "(.*)"/m.exec(s)?.[1],
  'crates/cli/Cargo.toml': (s) => /^version = "(.*)"/m.exec(s)?.[1],
};

let bad = 0;
for (const [file, getVersion] of Object.entries(FILES)) {
  let got;
  try {
    got = getVersion(read(file));
  } catch (e) {
    console.error(`::error::${file} 解析失败：${e.message}`);
    bad++;
    continue;
  }
  if (got === undefined) {
    console.error(`::error::${file} 未找到 version`);
    bad++;
  } else if (got !== want) {
    console.error(`::error::${file} version=${got} ≠ tag ${want}`);
    bad++;
  }
}

// Cargo.lock 中两个 workspace 包的版本（cargo 默认会静默改写 lock，这里显式兜住）
const lock = read('Cargo.lock');
for (const pkg of ['chrome-host', 'chrome-host-cli']) {
  const m = new RegExp(`^\\[\\[package\\]\\]\\nname = "${pkg}"\\nversion = "([^"]+)"`, 'm').exec(lock);
  if (!m) {
    console.error(`::error::Cargo.lock 缺少 ${pkg}`);
    bad++;
  } else if (m[1] !== want) {
    console.error(`::error::Cargo.lock ${pkg} version=${m[1]} ≠ tag ${want}`);
    bad++;
  }
}

if (bad) process.exit(1);
console.log(`✓ 版本号 ${want} 五处对齐（package.json / tauri.conf.json / src-tauri/Cargo.toml / crates/cli/Cargo.toml / Cargo.lock×2）`);
