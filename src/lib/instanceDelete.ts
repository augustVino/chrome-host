import { confirm } from '../components/confirm';

/**
 * 主窗口删除实例的确认流（应用内 ConfirmDialog；Tauri WKWebView 不支持 window.confirm）。
 * 只负责确认，不执行删除——执行体是 useInstanceActions.run(ins, 'delete')。
 *
 * 确认形态属于入口 UI，不放进 hook：
 *  - 主窗口（列表 / 环境详情 / 工作台）：本函数弹模态确认；
 *  - 托盘 Popover 等紧凑界面：原按钮两段式确认（arm → 再点）后直接调执行体，不经本函数。
 */
export async function confirmDeleteInstance(name: string): Promise<boolean> {
  return confirm({
    title: '删除实例',
    message: [`将删除实例「${name}」及其本地 profile 数据，不可恢复。`, '确定删除？'],
    confirmText: '删除实例',
  });
}
