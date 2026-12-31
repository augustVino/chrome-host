import { api } from '../api/client';
import { confirm } from '../components/confirm';

/**
 * 环境删除确认流：
 * - 无运行中实例：单次确认
 * - 有运行中实例：二次确认（先自动 stop-all 再删，后端 DELETE 409 契约不变）
 * 返回 true = 用户确认，调用方执行删除。
 * 注意：确认 UI 走应用内 ConfirmDialog（Tauri WKWebView 不支持 window.confirm）。
 */
export async function confirmDeleteEnv(name: string, runningInstances: number): Promise<boolean> {
  const running = runningInstances > 0;
  return confirm({
    title: `删除环境「${name}」`,
    message: [
      ...(running ? [`该环境有 ${runningInstances} 个运行中实例，删除前将自动停止它们。`] : []),
      '登录快照与全部实例数据将被清除，不可恢复。',
    ],
    confirmText: running ? '停止并删除环境' : '删除环境',
  });
}

/** 确认后的执行体：先无条件 stop-all（后端 DELETE 会拒绝有存活实例的环境；stop-all 对无存活实例的环境幂等返回空）。
 *  环境本身已不存在（如被 CLI 删掉）时 stop-all 会 404 ENVIRONMENT_NOT_FOUND，由调用方的 fetchEnvs() 兜底切到空态。
 *  不再由前端判定 running 数：前端只数 running 会漏掉 starting，与后端预检（running + starting）不一致导致 409 */
export async function deleteEnv(envId: string): Promise<void> {
  await api.stopAll(envId);
  await api.deleteEnvironment(envId);
}
