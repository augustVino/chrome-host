import { create } from 'zustand';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { api, RequestError, errorText } from './api/client';
import type {
  AppSettings,
  EnvironmentSummary,
  Extension,
  Instance,
  KernelStatus,
} from './api/types';

/**
 * 单一 store：环境 + 实例 + 内核状态。
 * 状态变化由后端事件（instance-* / environment-*）驱动重拉，
 * 前端不自行推断状态（对账真相在后端）。
 */

interface AppStore {
  envs: EnvironmentSummary[];
  /** 按环境 id 缓存的实例列表（含对账后状态） */
  instancesByEnv: Record<string, Instance[]>;
  envsLoading: boolean;
  /** 首拉完成标记：此后轮询静默刷新，loading 骨架不再出现（修复空环境页 3s 闪动） */
  envsLoaded: boolean;
  kernel: KernelStatus | null;
  toast: { kind: 'ok' | 'err'; text: string } | null;
  /** 轮询失败标记：仅在“成功↔失败”翻转时变更，避免 API 故障期每 3s 闪红条；
   *  失联期间界面由常驻失联条说明，不再重复弹 Toast */
  envsFetchFailed: boolean;
  instancesFetchFailed: boolean;
  settings: AppSettings | null;
  showToast: (kind: 'ok' | 'err', text: string) => void;
  fetchEnvs: () => Promise<void>;
  fetchInstances: (envId: string) => Promise<void>;
  fetchSettings: () => Promise<void>;
  extensions: Extension[];
  fetchExtensions: () => Promise<void>;
  updateSettings: (patch: { developerMode?: boolean; envLabelPosition?: string; defaultStartUrl?: string; remoteAccessEnabled?: boolean; remoteAccessSshTarget?: string; chromePath?: string; upstreamProxy?: string; instanceThemeColor?: 'on' | 'off'; hostsStartupPolicy?: string }) => Promise<boolean>;
  fetchKernel: () => Promise<void>;
  initEvents: () => Promise<() => void>;
}

let toastTimer: ReturnType<typeof setTimeout> | undefined;
/** 每个环境实例列表请求的最新序号：重叠轮询乱序落地时丢弃旧响应 */
const instancesReqSeq = new Map<string, number>();
/** 最近一次环境列表拉取成功时刻（epoch ms，非响应式模块级时钟：展示用，不触发 store 通知/轮询重渲染） */
let envFetchAt: number | null = null;
export function getLastEnvFetchAt(): number | null {
  return envFetchAt;
}

export const useStore = create<AppStore>((set, get) => ({
  envs: [],
  instancesByEnv: {},
  envsLoading: false,
  envsLoaded: false,
  kernel: null,
  toast: null,
  envsFetchFailed: false,
  instancesFetchFailed: false,
  settings: null,

  showToast: (kind, text) => {
    set({ toast: { kind, text } });
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => set({ toast: null }), 3200);
  },

  fetchEnvs: async () => {
    // loading 骨架仅首次尝试出现（成功/失败都只一次），此后 3s 轮询静默刷新
    // （修复：空环境页"骨架↔空态"周期闪动 + 失败态误导为"暂无环境"）
    const firstLoad = !get().envsLoaded && !get().envsFetchFailed;
    if (firstLoad) set({ envsLoading: true });
    try {
      const envs = (await api.listEnvironments()) as EnvironmentSummary[];
      envFetchAt = Date.now();
      const recovered = get().envsFetchFailed;
      set((s) => {
        const same = JSON.stringify(s.envs) === JSON.stringify(envs);
        // 数据与标志位均未变化：返回原 state（同一引用，zustand 不通知），避免 3s 轮询的无谓重渲染
        if (same && s.envsLoaded && !s.envsFetchFailed && !s.envsLoading) return s;
        return {
          // 数据未变化时保持原引用
          ...(same ? {} : { envs }),
          envsLoading: false,
          envsLoaded: true,
          envsFetchFailed: false,
        };
      });
      if (recovered) get().showToast('ok', '已恢复连接');
    } catch (e) {
      // 失联条已常驻提示，首轮失败不再弹重复 Toast，只留日志
      if (!get().envsFetchFailed) console.warn('[chrome-host] 环境列表拉取失败', e);
      set({ envsFetchFailed: true, envsLoading: false });
    }
  },

  fetchInstances: async (envId) => {
    // 后端对账探活可能超过 3s 轮询间隔：为每个环境记录最新请求序号，
    // 重叠的两轮响应乱序落地时丢弃旧快照（否则会把 running 刷回旧状态）
    const seq = (instancesReqSeq.get(envId) ?? 0) + 1;
    instancesReqSeq.set(envId, seq);
    const isLatest = () => instancesReqSeq.get(envId) === seq;
    try {
      const list = (await api.listInstances(envId)) as Instance[];
      if (!isLatest()) return;
      const recovered = get().instancesFetchFailed;
      set((s) => {
        if (JSON.stringify(s.instancesByEnv[envId]) === JSON.stringify(list)) {
          // 数据未变且无失败标记待清除：返回原 state，避免 3s 轮询的无谓重渲染
          if (!s.instancesFetchFailed) return s;
          return { instancesFetchFailed: false };
        }
        return { instancesByEnv: { ...s.instancesByEnv, [envId]: list }, instancesFetchFailed: false };
      });
      if (recovered) get().showToast('ok', '已恢复连接');
    } catch (e) {
      // 旧请求的失败晚到同样丢弃：不得覆盖新结果或清掉新状态
      if (!isLatest()) return;
      // 环境已删除：清掉缓存键，轮询自然停止（否则每 3s 报一次"环境不存在"）
      if (e instanceof RequestError && e.code === 'ENVIRONMENT_NOT_FOUND') {
        set((s) => {
          const next = { ...s.instancesByEnv };
          delete next[envId];
          return { instancesByEnv: next, instancesFetchFailed: false };
        });
        return;
      }
      if (!get().instancesFetchFailed) console.warn('[chrome-host] 实例列表拉取失败', e);
      set({ instancesFetchFailed: true });
    }
  },

  fetchSettings: async () => {
    try {
      set({ settings: (await api.getSettings()) as AppSettings });
    } catch {
      /* API 未连接时静默 */
    }
  },

  extensions: [],
  fetchExtensions: async () => {
    try {
      set({ extensions: (await api.listExtensions()) as Extension[] });
    } catch {
      /* API 未连接时静默 */
    }
  },

  updateSettings: async (patch: { developerMode?: boolean; envLabelPosition?: string; defaultStartUrl?: string; remoteAccessEnabled?: boolean; remoteAccessSshTarget?: string; chromePath?: string; upstreamProxy?: string; instanceThemeColor?: 'on' | 'off'; hostsStartupPolicy?: string }) => {
    // 返回是否成功：错误已在此统一 Toast，调用方只需在成功时给正向反馈
    try {
      set({ settings: (await api.updateSettings(patch)) as AppSettings });
      return true;
    } catch (e) {
      get().showToast('err', errorText(e));
      return false;
    }
  },

  fetchKernel: async () => {
    try {
      set({ kernel: (await api.kernelStatus()) as KernelStatus });
    } catch {
      /* API 未启动时静默，Settings 页展示禁用态 */
    }
  },

  initEvents: async () => {
    const unlistens: UnlistenFn[] = [];
    const refreshAll = () => {
      // 遍历全部环境（而非 instancesByEnv 已有 key）：首拉失败的环境没有 key，否则永远不会被重试
      get().fetchEnvs();
      get().envs.forEach((e) => get().fetchInstances(e.id));
    };
    for (const evt of [
      'instance-created',
      'instance-started',
      'instance-stopped',
      'instance-error',
      'instance-deleted',
      'instance-crashed',
      'environment-created',
      'environment-updated',
      'environment-deleted',
      'hosts-resolved',
    ]) {
      unlistens.push(await listen(evt, refreshAll));
    }
    return () => unlistens.forEach((u) => u());
  },
}));
