# 开发指南

## 环境要求

- Node 22+ / pnpm 10+（前端与文档站）
- Rust stable（Rust 应用与 CLI）

## 从源码运行

```bash
pnpm install
pnpm tauri dev     # beforeDevCommand 自动构建 CLI sidecar 到 src-tauri/binaries/
```

## 测试与冒烟

```bash
cargo test --workspace        # Rust 单测全量：桌面应用（服务层 / 仓储 / 进程管理 / CDP 客户端）+ crates/cli 单测与契约测试
                              # （只跑 cd src-tauri && cargo test 会漏掉 CLI 的契约测试）
bash scripts/smoke.sh         # 冒烟（需应用运行中；HOSTS_SOURCE=<url> 可验证 hosts 注入）
pnpm check:api                # API 目录守护：server.rs 路由 ↔ catalog.ts 目录 ↔ 手册/文档站里引用的路由，不一致非零退出
pnpm check:mcp                # MCP 守护：mcp.rs #[tool] ↔ MCP.md 总览 + 入参名代码→文档单向一致
pnpm check:colors             # 环境身份色 g1..g8 三方同源（main.css / envColor.ts / env_color.rs）
pnpm check:open-source        # 开源 denylist：非占位用户名路径 / 文档面私网 IP / 非占位邮箱；本地还会派生登录用户名与 SSH 别名
pnpm check                    # 以上四项一次跑完（CI 同款）
node evals/cli.mjs run        # 浏览器操控真机评估（page 命令族行为回归；需应用运行中，用法见 evals/README.md）
```

开源 denylist 也可挂成本地 pre-commit（与 CI 同一脚本、只扫暂存区）：`git config core.hooksPath .githooks` 一次性启用。公司域名、真实主机别名这类**不能写进公开仓库**的规则，放 `.githooks/denylist.local`（每行一条正则，已被 `.gitignore` 的 `*.local` 忽略）或经 `CHROME_HOST_DENYLIST_FILE` 指向仓库外文件；登录用户名与 `~/.ssh/config` 的 Host 别名由脚本在本机自动派生，不必手写。

evals 是顶级 `evals/` 目录的零依赖评估框架（fixture 页面本地起服、操作走 CLI 子进程、三类证据源三态判定）；修 page 命令族 bug 时应同步补 regression case。

## 目录速览

```
src/                  前端（React + Zustand + Tailwind，GUI 与 Popover）
src-tauri/src/
  api/                axum 路由薄壳（REST / MCP 挂载）+ 统一错误形状
  application/        服务层（环境/实例/快照/扩展/健康/活动/对账/keepAlive…）
  domain/             领域模型
  infrastructure/     db / 进程管理 / CDP 客户端 / 内核定位 / 实例本地代理 / 路径 / 平台
crates/cli/           chrome-host CLI（独立 bin，纯 HTTP 薄客户端）
skills/               AI Agent 技能包（见用户文档）
docs/                 本文档站（VitePress）
```

分层纪律：路由为薄壳、业务在服务层、技术设施在 infrastructure——详见仓库内 `architecture.svg` 与 `DESIGN.md`（UI 设计 token 与规范）。

## 前端请求超时

GUI 所有经 `src/api/client.ts#request()` 发出的请求默认 **15s 超时**（`AbortController`）：对账型 GET 在 CDP 探活卡住时不会无限挂起，超时后按钮 busy 态自动恢复并 toast「请求超时，请重试」。长操作（创建 / 启动 / 重启 / 停止实例、stop-all、删除实例 / 环境——可能等登录态固化或首次拉起 Chrome）在 `api` 调用处显式传 `timeoutMs: 120_000`。超时是**前端**行为，后端继续执行该操作；CLI 与 Agent API 调用方不受此限制，自行设置作业级超时。Agent API Explorer 不走默认超时（`page/wait`、`download-wait` 等合法长请求）。

## 文档站开发

```bash
pnpm docs:dev       # 本地预览（自动从根目录同步 CLI/AGENT-API/MCP 手册）
pnpm docs:build     # 构建产物在 docs/.vitepress/dist/
```

根目录的 `CLI.md` / `AGENT-API.md` / `MCP.md` 是**单一事实源**（agent 直接读它们），文档站构建时经 `scripts/sync-docs.mjs` 复制并改写互链——修改手册内容改根目录文件，不要改 `docs/reference/`（生成物）。同步完成后脚本会对生成物再跑一遍 `check-open-source`：手册里写进的真实路径会原样上线，命中即构建失败。

## 发布

- push `v*` tag 触发 `.github/workflows/release.yml`：多平台构建 → GitHub Release（Tauri updater 产物同源）；
- 版本号：按 `scripts/verify-version.mjs` 校验的 4 个文件同步——根 `package.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`crates/cli/Cargo.toml`——外加 `Cargo.lock` 里两个 workspace 包的版本（`cargo build` 会自动改写 lock，提交时一并带上）；发版 CI 对 tag 逐项校验，漏一处即失败。
