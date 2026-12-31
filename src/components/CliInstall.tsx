import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { errorText } from '../api/client';
import { useStore } from '../store';
import { btnGhost, btnGhostSm, btnPrimary } from './ui';
import { confirm } from './confirm';

/** 后端 cli_tool_status 命令返回值（camelCase 序列化） */
export type CliToolStatus = {
  bundled: boolean;
  sidecarPath: string | null;
  installSupported: boolean;
  installedPath: string | null;
  symlinkTarget: string | null;
  upToDate: boolean;
};

/** 命令行工具状态与安装/卸载动作（Settings 完整卡与 /access 向导共用一套逻辑） */
export function useCliTool() {
  const showToast = useStore((s) => s.showToast);
  const [cliTool, setCliTool] = useState<CliToolStatus | null>(null);
  const [cliBusy, setCliBusy] = useState(false);

  const fetchCliTool = useCallback(() => {
    invoke<CliToolStatus>('cli_tool_status')
      .then(setCliTool)
      .catch(() => setCliTool(null));
  }, []);

  useEffect(() => {
    fetchCliTool();
  }, [fetchCliTool]);

  const installCli = useCallback(async () => {
    setCliBusy(true);
    try {
      setCliTool(await invoke<CliToolStatus>('cli_tool_install'));
      showToast('ok', '命令行工具已安装，终端里即可使用 chrome-host 命令');
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setCliBusy(false);
    }
  }, [showToast]);

  const uninstallCli = useCallback(async () => {
    const ok = await confirm({
      title: '卸载命令行工具',
      message: [
        `将从 ${cliTool?.installedPath ?? '/usr/local/bin'} 移除 chrome-host 链接。`,
        '不影响应用内 CLI 本体，之后可随时重新安装。',
      ],
      confirmText: '卸载',
    });
    if (!ok) return;
    setCliBusy(true);
    try {
      setCliTool(await invoke<CliToolStatus>('cli_tool_uninstall'));
      showToast('ok', '命令行工具已卸载');
    } catch (e) {
      showToast('err', errorText(e));
    } finally {
      setCliBusy(false);
    }
  }, [cliTool?.installedPath, showToast]);

  return { cliTool, cliBusy, installCli, uninstallCli };
}

/**
 * 命令行工具安装卡：
 * - 默认（Settings）：保留原有 gcard section 形态与全部说明/操作
 * - compact（/access 向导）：只展示状态行 + 安装/修复/卸载按钮，复用同一套状态与动作
 */
export function CliInstallCard({ compact = false }: { compact?: boolean }) {
  const { cliTool, cliBusy, installCli, uninstallCli } = useCliTool();

  if (compact) {
    return (
      <div className="min-w-0 text-xs">
        {cliTool === null ? (
          <span className="text-ink-2">检测中…</span>
        ) : !cliTool.bundled ? (
          <span className="text-ink-2">CLI 未随应用打包</span>
        ) : !cliTool.installSupported ? (
          <span className="text-ink-2">请手动将 CLI 加入 PATH</span>
        ) : (
          <div className="space-y-1">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="min-w-0">
                {cliTool.upToDate ? (
                  <p className="truncate text-run-text">
                    已安装 <span className="font-mono text-ink-2">{cliTool.installedPath}</span> ✓
                  </p>
                ) : cliTool.installedPath ? (
                  <p className="text-ink-2">
                    <span className="mr-1 inline-block size-1.5 rounded-full bg-amber-fill align-middle" aria-hidden />
                    已存在 <span className="break-all font-mono">{cliTool.installedPath}</span>
                    （<span className="text-amber">版本不一致或链接失效</span>）
                  </p>
                ) : (
                  <p className="text-ink-2">未安装</p>
                )}
              </div>
              <div className="flex shrink-0 items-center gap-2">
                {cliTool.installedPath && (
                  <button className={btnGhostSm} disabled={cliBusy} title={cliBusy ? '正在处理，请稍候' : undefined} onClick={uninstallCli}>
                    卸载
                  </button>
                )}
                {!cliTool.upToDate && (
                  <button className={btnPrimary} disabled={cliBusy} onClick={installCli}>
                    {cliBusy ? '处理中…' : cliTool.installedPath ? '修复' : '安装'}
                  </button>
                )}
              </div>
            </div>
            {!cliTool.upToDate && cliTool.symlinkTarget && (
              <p className="break-all text-xs text-ink-2">
                <span className="mr-1 inline-block size-1.5 rounded-full bg-amber-fill align-middle" aria-hidden />
                链接指向 <span className="font-mono">{cliTool.symlinkTarget}</span>（
                <span className="text-amber">旧版本或已失效</span>），安装后可修复
              </p>
            )}
          </div>
        )}
      </div>
    );
  }

  return (
    <section className="gcard row-in p-5">
      <div className="flex items-center justify-between gap-3">
        <div className="min-w-0">
          <h2 className="text-sm font-medium text-ink">命令行工具（chrome-host CLI）</h2>
          <p className="mt-0.5 text-xs text-ink-2">
            在终端与脚本中使用 chrome-host 命令管理环境与实例。安装即在
            /usr/local/bin 创建指向应用内 CLI 的链接，可能需要管理员授权；
            CLI 版本随应用升级自动同步。
          </p>
          {cliTool?.installedPath && (
            <p className="mt-1 text-xs text-ink-2">
              {cliTool.upToDate ? '已安装：' : '已存在：'}
              <span className="font-mono">{cliTool.installedPath}</span>
              {cliTool.upToDate ? ' ✓' : ''}
            </p>
          )}
          {!cliTool?.upToDate && cliTool?.symlinkTarget && (
            <p className="mt-1 text-xs break-all text-ink-2">
              <span className="mr-1 inline-block size-1.5 rounded-full bg-amber-fill align-middle" aria-hidden />
              链接指向 <span className="font-mono">{cliTool.symlinkTarget}</span>（
              <span className="text-amber">旧版本或已失效</span>），安装后可修复
            </p>
          )}
        </div>
        {cliTool === null ? (
          <span className="shrink-0 text-xs text-ink-2">—</span>
        ) : !cliTool.bundled ? (
          <span className="shrink-0 text-xs text-ink-2">CLI 未随应用打包</span>
        ) : !cliTool.installSupported ? (
          <span className="shrink-0 text-xs text-ink-2">请手动将 CLI 加入 PATH</span>
        ) : cliTool.upToDate ? (
          <button className={btnGhost} disabled={cliBusy} title={cliBusy ? '正在处理，请稍候' : undefined} onClick={uninstallCli}>
            卸载
          </button>
        ) : (
          <div className="flex shrink-0 gap-2">
            {cliTool.installedPath && (
              <button className={btnGhost} disabled={cliBusy} title={cliBusy ? '正在处理，请稍候' : undefined} onClick={uninstallCli}>
                卸载
              </button>
            )}
            <button className={btnPrimary} disabled={cliBusy} onClick={installCli}>
              {cliBusy ? '处理中…' : cliTool.installedPath ? '修复' : '安装'}
            </button>
          </div>
        )}
      </div>
    </section>
  );
}
