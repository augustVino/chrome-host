import type { Instance } from '../api/types';

/**
 * 实例显示名（全站唯一口径）：优先实例名 ins.name，无名回退环境内创建顺序「Chrome #N」
 * （列表按 created_at ASC 返回，见 EnvironmentDetailPage 原 displayName 注释）。
 * 环境卡 chip / 环境详情实例行 / All Instances / Popover / 工作台标题一律走这里，避免同名实例多处不同名。
 */
export function instanceDisplayName(list: Instance[], id: string): string {
  const idx = list.findIndex((i) => i.id === id);
  const ins = idx >= 0 ? list[idx] : undefined;
  const name = ins?.name?.trim();
  if (name) return name;
  return idx >= 0 ? `Chrome #${idx + 1}` : id.slice(0, 10);
}
