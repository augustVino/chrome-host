import type { HostsSourceType } from '../api/types';

/**
 * 与 `src/main.css` 的 `.g1-.g8` 首色一一对应的色块展示色板
 * （顺序与后端 domain/env_color.rs GRADIENT_PRIMARY 一致，不可改）
 */
export const ENV_COLOR_SWATCHES: ReadonlyArray<{ key: string; color: string }> = [
  { key: 'g1', color: '#6c71e0' },
  { key: 'g2', color: '#62a3e0' },
  { key: 'g3', color: '#dd97ab' },
  { key: 'g4', color: '#5bb3c0' },
  { key: 'g5', color: '#d283a2' },
  { key: 'g6', color: '#e0a67f' },
  { key: 'g7', color: '#84b6e0' },
  { key: 'g8', color: '#8591b0' },
];

const ENV_COLOR_NAME_LIST = ['靛蓝', '天蓝', '珊瑚', '湖青', '玫瑰', '杏橙', '雾蓝', '灰蓝'] as const;

/** 色号 → 人类可读色名（界面展示与无障碍名称用，gN 只作为内部值） */
export const ENV_COLOR_NAMES: Readonly<Record<string, string>> = Object.fromEntries(
  ENV_COLOR_SWATCHES.map((c, i) => [c.key, ENV_COLOR_NAME_LIST[i]]),
);

/** 1..8 色号 → 色名 */
export function envColorLabel(index: number): string {
  return ENV_COLOR_NAMES[`g${index}`] ?? `颜色 ${index}`;
}

/** 环境渐变色：显式 g1..g8 覆盖优先，否则按 id 哈希确定性映射到 g1..g8 */
export function envGradient(id: string, colorOverride?: string | null): number {
  if (colorOverride) {
    const idx = ENV_COLOR_SWATCHES.findIndex((c) => c.key === colorOverride);
    if (idx >= 0) return idx + 1;
  }
  let h = 0;
  for (let i = 0; i < id.length; i++) h = (h * 31 + id.charCodeAt(i)) >>> 0;
  return (h % 8) + 1;
}

/** 实例有效色（1..8）：实例覆盖色 > 环境色 > 环境 id 哈希；与后端
 *  `domain/env_color.rs::effective_index` 同源（覆盖主题色/头像/页面角标） */
export function resolveInstanceGradient(
  envId: string,
  envColor?: string | null,
  insColor?: string | null,
): number {
  if (insColor) {
    const idx = ENV_COLOR_SWATCHES.findIndex((c) => c.key === insColor.trim());
    if (idx >= 0) return idx + 1;
  }
  return envGradient(envId, envColor);
}

/** 环境首字母（支持中文/emoji） */
export function envInitial(name: string): string {
  return (Array.from(name.trim())[0] ?? '?').toUpperCase();
}

/** 环境 hosts 源短标签（卡片/deck/详情页共用）：本地 / 远程 / OFF。
 *  「有源」判定与服务端 Environment::hosts_source 同规则：类型对应字段非空才算。 */
export function hostsBadge(env: {
  hostsSourceType: HostsSourceType;
  hostsLocalText: string | null;
  hostsSourceUrl: string | null;
}): '本地' | '远程' | 'OFF' {
  const has =
    env.hostsSourceType === 'local'
      ? !!env.hostsLocalText && env.hostsLocalText.trim() !== ''
      : !!env.hostsSourceUrl && env.hostsSourceUrl.trim() !== '';
  return has ? (env.hostsSourceType === 'local' ? '本地' : '远程') : 'OFF';
}
