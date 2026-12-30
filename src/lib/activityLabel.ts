/** 活动事件的中文标签（后端事件名是稳定契约标识，界面只展示中文；未知事件保留原标识符） */
const ACTIVITY_LABELS: Record<string, string> = {
  'environment-created': '环境已创建',
  'environment-updated': '环境已更新',
  'environment-deleted': '环境已删除',
  'instance-created': '实例已创建',
  'instance-started': '实例已启动',
  'instance-stopped': '实例已停止',
  'instance-crashed': '实例崩溃',
  'instance-error': '实例异常',
  'instance-deleted': '实例已删除',
  'hosts-refreshed': 'hosts 已刷新',
  'hosts-update-skipped': '部分实例需重启才生效',
  'hosts-fallback-used': 'hosts 拉取失败，已用快照降级启动',
  'hosts-fetch-failed': 'hosts 拉取失败',
  'hosts-resolved': 'hosts 解析完成',
  'extension-load-failed': '扩展加载失败',
  'extension-uninstalled': '扩展已卸载',
  'extension-uninstall-failed': '扩展卸载失败',
  'extension-uninstall-unsupported': '当前环境不支持卸载扩展',
  'extension-proxy-conflict': '扩展与代理冲突',
  'proxy-set-cdp-failed': '代理套组 CDP 下发失败',
  'proxy-set-push-failed': '代理套组热更新失败',
  'proxy-set-https-only': '代理套组 HTTPS 映射已生效（明文需重启）',
  'proxy-set-needs-restart': '代理套组需重启生效',
  'proxy-set-unavailable': '代理套组不可用',
  'session_cookies_exported': '登录 Cookie 已保存',
  'session_captured_from_instance': '已从实例固化登录态',
  'session_restored': '登录态历史代已回滚',
  'session_reset': '登录态已重置',
  'session_promote_failed': '登录态保存失败',
  'cdp_session_created': 'CDP 会话已创建',
  'cdp_session_expired': 'CDP 会话已过期',
  'login-clone-degraded': '登录态注入降级（可能需重新登录）',
};

export function activityLabel(event: string): string {
  return ACTIVITY_LABELS[event] ?? event;
}
