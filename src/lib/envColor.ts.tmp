import type { HostsSourceType } from '../api/types';

/** 环境渐变色：按 id 哈希确定性映射到 g1..g8（纯展示，不落库、不依赖后端字段） */
export function envGradient(id: string): number {
  let h = 0;
  for (let i = 0; i < id.length; i++) h = (h * 31 + id.charCodeAt(i)) >>> 0;
  return (h % 8) + 1;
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
