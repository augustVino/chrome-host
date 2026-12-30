# 快速开始

## 安装

**方式一：下载发布版（推荐）**

从 [GitHub Releases](https://github.com/augustVino/chrome-host/releases) 下载最新版：macOS（`.dmg`）、Linux（`.deb` / `.rpm` / `.AppImage`）、Windows（`setup.exe`）均有提供。

**方式二：源码运行（开发者）**

```bash
pnpm install
pnpm tauri dev
```

## 首次启动

- 需本机已安装 **Google Chrome**（自动探测默认路径；未探测到时在 设置 → 浏览器内核 里填写 `chromePath`）。无需下载内核。
- 应用常驻托盘：关闭主窗口默认隐藏到托盘，Quit 入口在托盘菜单。
- 首次使用引导：工作台顶部在浏览器内核未就绪或 CLI 未安装 / 版本不一致时显示一条紧凑引导，点「去设置 / 去接入」1 步跳转；全部就绪时不占位。

## 开启命令行工具（CLI）

CLI 内置于桌面应用（v0.1.7 起），**不随安装自动可用**，在应用内开启一次即可：

1. 打开 chrome-host → **设置 → 系统集成 → 命令行工具（chrome-host CLI）→ 安装**（或 侧栏「接入」页里的 CLI 步骤直接安装）
2. 应用在 `/usr/local/bin` 创建指向应用内 CLI 的 `chrome-host` 链接（需要管理员授权）

> **使用前提**：chrome-host 桌面应用需处于运行状态（含托盘常驻）——CLI 是 Agent API 的薄客户端，应用未运行时所有命令返回 exit 8。AI Agent / CI 接入请先跑 `chrome-host status` 探活。

## 最小使用流程

GUI 与 CLI 均可完成：

1. **创建环境**：工作台（侧栏第一项）→「新建环境」；可选填 hosts 配置源（`http(s)://` URL，实例启动时现拉）
2. **启动实例**：工作台环境卡「启动实例」（1 击，可留空命名；也可先「命名启动」）或环境详情 →「启动实例」；弹出完全隔离的 Chrome 窗口（独立 Profile + 独立 CDP 端口）
3. **（可选）登录态**：环境详情 → 登录区徽标（已保存登录 ✓ / 需要登录 / 保存失败）+「打开登录实例」→ 在打开的 Chrome 里登录后关闭窗口即自动保存，之后创建的实例免登录（登录设置（高级）折叠在下方；需要登录 / 保存失败时恢复区自动展开），详见[核心概念](./concepts#登录态快照-login-profile)
4. **CLI 编排**（示例）：

```bash
chrome-host status                                      # 探活（应用运行中？exit 8 = 未运行）
chrome-host env list                                    # 环境列表（取一个 <envId>）
INS_ID=$(chrome-host instance create <envId> --quiet)    # 创建即启动，--quiet 输出实例 id（已运行，无需再 start）
chrome-host instance status "$INS_ID"                    # running
chrome-host page snap "$INS_ID"                         # 可访问性树 + @eN 引用（页面操控起点）
```

完整命令、`--json` / `--quiet` 输出模式与退出码契约见 [CLI 手册](/reference/cli)。

## 接入 AI Agent

REST 与 MCP 均只绑定 `127.0.0.1:17890`，随应用启动，无需额外配置：

- **GUI 接入向导**：侧栏「接入」页（`/access`）可看接口探活、一键复制 MCP 配置、查看 CLI 安装状态
- **Agent API（REST）**：`http://127.0.0.1:17890/api/v1` → [Agent API 手册](/reference/agent-api)（全部端点请求/响应形状、错误码总表）
- **MCP**：`http://127.0.0.1:17890/mcp` → [MCP 手册](/reference/mcp)（工具清单、各客户端配置）

Claude Code 一行接入：

```bash
claude mcp add --transport http chrome-host http://127.0.0.1:17890/mcp
```

## 下一步

- [单环境闭环演练](./walkthrough)：从建环境到页面操控收尾的完整流程
- [AI Agent Skills](./skills)：仓库自带的 agent 技能包（page 命令族操作循环与排障经验）
- [远程接入](./remote-access)：云桌面 / CI 上的 Agent 驱动本地浏览器
