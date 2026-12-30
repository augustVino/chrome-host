import { useCallback, useEffect, useState } from 'react';
import { Link } from 'react-router-dom';
import { openUrl } from '@tauri-apps/plugin-opener';
import { copyText } from '../lib/clipboard';
import { errorText } from '../api/client';
import { useStore } from '../store';
import { btnGhostSm } from './ui';
import { CliInstallCard } from './CliInstall';

const ROOT = 'http://127.0.0.1:17890';
const MCP_URL = `${ROOT}/mcp`;
const MCP_CMD = `claude mcp add --transport http chrome-host ${MCP_URL}`;
/** 与 MCP.md 保持一致的最小客户端配置（Claude Desktop / Cursor 等） */
const MCP_JSON = `{
  "mcpServers": {
    "chrome-host": {
      "type": "http",
      "url": "${MCP_URL}"
    }
  }
}`;

function StepHead({ n, title }: { n: number; title: string }) {
  return (
    <div className="flex items-center gap-2">
      <span className="flex size-5 shrink-0 items-center justify-center rounded-full bg-brand/10 text-[10px] font-bold text-brand">
        {n}
      </span>
      <h3 className="text-xs font-semibold text-ink">{title}</h3>
    </div>
  );
}

/**
 * 接入向导（/access 顶部）：
 * 探活（复用页内现有 apiUp）→ CLI 安装状态（复用 Settings 的 CliInstallCard）→ MCP 复制
 * → 远程 / 云桌面状态与 Settings 链接。不新增轮询，不搬 Settings 的远程接入查询逻辑。
 */
export function AccessWizard({ apiUp }: { apiUp: boolean | null }) {
  const showToast = useStore((s) => s.showToast);
  const settings = useStore((s) => s.settings);
  const fetchSettings = useStore((s) => s.fetchSettings);
  const [remoteOpen, setRemoteOpen] = useState(false);

  useEffect(() => {
    if (settings === null) void fetchSettings();
  }, [settings, fetchSettings]);

  const copy = useCallback(
    async (text: string, okMsg: string) => {
      try {
        await copyText(text);
        showToast('ok', okMsg);
      } catch (e) {
        showToast('err', `复制失败：${errorText(e)}`);
      }
    },
    [showToast],
  );

  const openDoc = (file: string) => {
    void openUrl(`https://github.com/augustVino/chrome-host/blob/main/${file}`).catch(() => {});
  };

  const remoteEnabled = settings?.remoteAccessEnabled ?? false;
  const remoteTarget = settings?.remoteAccessSshTarget?.trim() ?? '';

  return (
    <section className="gcard rv mb-4 p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="min-w-0">
          <h2 className="text-sm font-medium text-ink">接入向导</h2>
          <p className="mt-0.5 text-[11px] text-ink-3">
            AI Agent / CLI / MCP 接入：依次确认应用探活、安装 CLI、配置 MCP，全部走本机回环地址。
          </p>
        </div>
        <div className="flex shrink-0 flex-wrap gap-2">
          <button className={btnGhostSm} onClick={() => openDoc('AGENT-API.md')}>
            查看 AGENT-API 文档
          </button>
          <button className={btnGhostSm} onClick={() => openDoc('MCP.md')}>
            查看 MCP 文档
          </button>
        </div>
      </div>

      <div className="mt-3 grid grid-cols-1 gap-2 sm:grid-cols-2">
        {/* 步骤 1：应用探活（沿用 AgentApiPage 现有 5s 探活状态） */}
        <div className="rounded-2xl bg-surface-inset p-3">
          <StepHead n={1} title="应用探活" />
          <div className="mt-2 flex flex-wrap items-center gap-2 text-xs">
            <span
              className={`size-2 shrink-0 rounded-full ${
                apiUp === false ? 'bg-status-error' : apiUp === null ? 'bg-status-stopped' : 'bg-status-running'
              }`}
            />
            <span
              className={
                apiUp === false
                  ? 'text-status-error'
                  : apiUp === null
                    ? 'text-ink-3'
                    : 'text-run-text'
              }
            >
              {apiUp === false ? '未连接' : apiUp === null ? '检测中…' : '已连接'}
            </span>
            <span className="truncate font-mono text-ink-3">{ROOT}</span>
            <button className={btnGhostSm} onClick={() => void copy(ROOT, 'API 地址已复制')}>
              复制地址
            </button>
          </div>
          <p className="mt-1.5 text-[11px] text-ink-3">
            应用启动后本地 API 自动监听；未连接时请确认应用正在运行且 17890 端口未被占用。
          </p>
        </div>

        {/* 步骤 2：CLI 安装（复用 Settings 同一套 cli_tool_* 状态与操作） */}
        <div className="rounded-2xl bg-surface-inset p-3">
          <StepHead n={2} title="CLI 安装" />
          <div className="mt-2">
            <CliInstallCard compact />
          </div>
          <p className="mt-1.5 text-[11px] text-ink-3">
            安装后可在终端用 chrome-host 命令管理环境与实例，版本随应用升级同步。
          </p>
        </div>

        {/* 步骤 3：MCP 接入（Claude Code 注册命令 + JSON 配置 + 端点复制） */}
        <div className="rounded-2xl bg-surface-inset p-3 sm:col-span-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <StepHead n={3} title="MCP 接入" />
            <div className="flex min-w-0 items-center gap-2">
              <code className="truncate font-mono text-[10px] text-ink-3">{MCP_URL}</code>
              <button className={btnGhostSm} onClick={() => void copy(MCP_URL, 'MCP 端点已复制')}>
                复制端点
              </button>
            </div>
          </div>
          <div className="mt-2 grid grid-cols-1 gap-2">
            <div className="flex items-center gap-2 rounded-xl bg-surface-card px-2.5 py-1.5">
              <code className="min-w-0 flex-1 truncate font-mono text-[11px] text-ink">{MCP_CMD}</code>
              <button className={`${btnGhostSm} shrink-0`} onClick={() => void copy(MCP_CMD, 'Claude Code 注册命令已复制')}>
                复制注册命令
              </button>
            </div>
            <div className="flex items-start gap-2 rounded-xl bg-surface-card px-2.5 py-1.5">
              <pre className="min-w-0 flex-1 overflow-x-auto font-mono text-[10.5px] leading-4 text-ink-2">
                {MCP_JSON}
              </pre>
              <button className={`${btnGhostSm} shrink-0`} onClick={() => void copy(MCP_JSON, 'MCP JSON 配置已复制')}>
                复制 JSON 配置
              </button>
            </div>
          </div>
          <details className="mt-2 text-[11px] text-ink-3">
            <summary className="cursor-pointer select-none list-none [&::-webkit-details-marker]:hidden">
              客户端与工具覆盖范围
            </summary>
            <p className="mt-1.5 leading-5 text-ink-2">
              内嵌 MCP（Streamable HTTP 协议），随应用启动。工具覆盖环境/实例/标签页/CDP/登录态/扩展管理，以及页面操控
              page_* 全族（snap @eN 引用、点击/双击/右键、hover/scroll/drag/select/check/tap、fill/press/wait、弹窗接管、eval/CDP
              透传、截图/PDF/仿真、diff 与 diff-shot 回归比对、profiler 性能采样、record 录屏），业务错误结构化透传。支持
              Claude Code / Claude Desktop / Cursor 等 Streamable HTTP 客户端。
            </p>
          </details>
        </div>

        {/* 步骤 4：远程 / 云桌面（可选折叠；状态只读，配置在 Settings） */}
        <details
          open={remoteOpen}
          onToggle={(e) => setRemoteOpen(e.currentTarget.open)}
          className="rounded-2xl bg-surface-inset p-3 sm:col-span-2"
        >
          <summary className="flex cursor-pointer list-none items-center justify-between gap-2 [&::-webkit-details-marker]:hidden">
            <StepHead n={4} title="远程 / 云桌面（可选）" />
            <span className="flex items-center gap-2 text-[11px] text-ink-3">
              {settings === null ? '读取中…' : remoteEnabled ? '已开启' : '未开启'}
              <span aria-hidden>{remoteOpen ? '▾' : '▸'}</span>
            </span>
          </summary>
          <div className="mt-2 space-y-1.5 text-xs text-ink-2">
            <p>
              远程接入：
              {settings === null
                ? '读取中…'
                : remoteEnabled
                  ? `已开启${remoteTarget ? `（SSH 目标 ${remoteTarget}）` : ''}`
                  : '未开启'}
            </p>
            <p className="text-[11px] text-ink-3">
              远程接入隧道的开关、SSH 目标、访问令牌与云桌面 CLI 安装/更新都在设置页的「远程接入（云桌面 / CI）」中配置。
            </p>
            <Link to="/settings" className={btnGhostSm}>
              去设置页配置远程接入
            </Link>
          </div>
        </details>
      </div>
    </section>
  );
}
