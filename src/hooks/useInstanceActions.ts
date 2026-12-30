import { useCallback, useState } from 'react';
import { api, errorText, isStaleConflict } from '../api/client';
import type { Instance } from '../api/types';
import { copyText } from '../lib/clipboard';
import { useStore } from '../store';

/**
 * 实例生命周期操作统一入口：列表页 / 环境详情 / 工作台 / 托盘 Popover 共用。
 * 只维护一处：busy 键控、错误归一、成功提示、store 回正。
 * 不含任何确认弹窗：确认形态属于入口 UI（主窗口模态确认 / Popover 原按钮两段式），
 * 由调用方在调用 run 之前自行处理，避免把某一种交互强加给所有界面。
 * 页面特有的刷新（活动日志 / 代理 / 扩展）与跳转由 onChanged / onDeleted 回调衔接。
 */
export type InstanceAction = 'start' | 'stop' | 'restart' | 'focus' | 'cdp' | 'delete';

export interface RunOptions {
  /** 成功提示：缺省按 action 默认文案；传文案覆盖（如详情页统一「已完成」）；false 静默 */
  okText?: string | false;
}

export type RunInstance = (ins: Instance, action: InstanceAction, opts?: RunOptions) => Promise<void>;

interface Options {
  /** 状态可能已变（start/stop/restart/delete 成功或任何动作报错）后的额外刷新 */
  onChanged?: () => void;
  /** 删除成功后的额外处理（如工作台跳回列表） */
  onDeleted?: (ins: Instance) => void;
  /** stale 冲突归一为「实例状态已更新」而非报错（默认 true；列表/Popover 原为报错，显式关） */
  staleQuiet?: boolean;
}

async function snapshotVersion(envId: string): Promise<number> {
  try {
    return (await api.getLoginProfile(envId))?.snapshotVersion ?? 0;
  } catch {
    /* 登录态查询失败不阻塞停止结果提示 */
    return 0;
  }
}

export function useInstanceActions({ onChanged, onDeleted, staleQuiet = true }: Options = {}) {
  const showToast = useStore((s) => s.showToast);
  const [busy, setBusy] = useState<Set<string>>(() => new Set());

  const mark = useCallback((key: string, on: boolean) => {
    setBusy((prev) => {
      if (on) return prev.has(key) ? prev : new Set(prev).add(key);
      if (!prev.has(key)) return prev;
      const next = new Set(prev);
      next.delete(key);
      return next;
    });
  }, []);

  const report = useCallback(
    (e: unknown) => {
      if (staleQuiet && isStaleConflict(e)) showToast('ok', '实例状态已更新');
      else showToast('err', errorText(e));
    },
    [showToast, staleQuiet],
  );

  const run = useCallback<RunInstance>(
    async (ins, action, opts) => {
      const okText = opts?.okText;
      const ok = (fallback: string) => {
        if (okText === false) return;
        showToast('ok', okText ?? fallback);
      };
      mark(ins.id, true);
      /** 本地快照是否落后于后端：成功变更或任何报错都回正；focus/cdp 成功不刷 */
      let dirty = false;
      let deleted = false;
      try {
        switch (action) {
          case 'start':
            await api.startInstance(ins.id);
            ok('实例已启动');
            dirty = true;
            break;
          case 'stop': {
            // 仅默认提示做登录态快照版本对比（停止可能触发 promote），静默/自定义提示不多打两次查询
            if (okText === undefined) {
              const before = await snapshotVersion(ins.environmentId);
              await api.stopInstance(ins.id);
              const after = await snapshotVersion(ins.environmentId);
              showToast('ok', after > before ? `实例已停止 · 已保存为环境登录态 v${after}` : '实例已停止');
            } else {
              await api.stopInstance(ins.id);
              ok('实例已停止');
            }
            dirty = true;
            break;
          }
          case 'restart':
            await api.restartInstance(ins.id);
            ok('实例已重启');
            dirty = true;
            break;
          case 'focus':
            await api.focusInstance(ins.id);
            // 聚焦本身无提示（窗口切前台即反馈），仅显式传文案时才弹
            if (typeof okText === 'string') showToast('ok', okText);
            break;
          case 'cdp': {
            const cdp = await api.cdpEndpoint(ins.id);
            await copyText(cdp.httpUrl);
            ok('CDP Endpoint 已复制');
            break;
          }
          case 'delete':
            await api.deleteInstance(ins.id);
            ok('实例已删除');
            dirty = true;
            deleted = true;
            break;
        }
      } catch (e) {
        dirty = true;
        report(e);
      } finally {
        mark(ins.id, false);
        if (dirty) {
          const s = useStore.getState();
          void s.fetchEnvs();
          void s.fetchInstances(ins.environmentId);
          onChanged?.();
        }
        if (deleted) onDeleted?.(ins);
      }
    },
    [mark, report, showToast, onChanged, onDeleted],
  );

  /** 在环境内新建实例（busy 键为环境 id，与实例 id 命名空间不冲突）；可选实例名；返回创建的实例（失败/超时返回 null） */
  const create = useCallback(
    async (envId: string, name?: string) => {
      mark(envId, true);
      let created: Instance | null = null;
      try {
        created = await api.createInstance(envId, name?.trim() ? { name: name.trim() } : undefined);
        showToast('ok', '实例已启动');
      } catch (e) {
        showToast('err', errorText(e));
      } finally {
        mark(envId, false);
        const s = useStore.getState();
        void s.fetchEnvs();
        void s.fetchInstances(envId);
        onChanged?.();
      }
      return created;
    },
    [mark, showToast, onChanged],
  );

  return { busy, run, create };
}
