# chrome-host CLI 接入指南

> `chrome-host` CLI 是 GUI 与 MCP 之外的第三个产品入口：一个不依赖 Tauri 的独立二进制，作为本机 Agent API（`127.0.0.1:17890`）的**薄客户端**，与 GUI / MCP 共享同一套服务层与业务契约。面向开发者终端、Shell 脚本、CI 流水线与 AI Agent。
>
> 本文档是命令参考与接入契约。

## 目录

- [前提条件](#前提条件)
- [安装](#安装)
- [快速上手](#快速上手)
- [全局参数](#全局参数)
- [输出模式](#输出模式)
- [Exit Code 契约](#exit-code-契约)
- [错误格式](#错误格式)
- [命令参考](#命令参考)
  - [env 环境管理](#env-环境管理)
  - [instance 实例管理](#instance-实例管理)
  - [page 页面控制](#page-页面控制)
  - [extension 扩展管理](#extension-扩展管理)
  - [proxy-set 代理套组](#proxy-set-代理套组)
  - [login-profile 登录态生命周期](#login-profile-登录态生命周期)
  - [settings 全局设置](#settings-全局设置)
  - [runtime 内核定位](#runtime-内核定位)
  - [status / doctor 诊断](#status-doctor-诊断)
- [AI Agent / CI 接入](#ai-agent-ci-接入)
- [安全边界](#安全边界)
- [故障排查](#故障排查)
- [兼容性承诺](#兼容性承诺)

---

## 前提条件

1. **chrome-host 桌面应用正在运行**（主窗口或托盘常驻均可）。CLI 自身无业务逻辑，全部能力来自本机 Agent API；应用未运行时所有命令返回 `exit 8`。
2. Agent API 可达：`127.0.0.1:17890`（可用 `CHROME_HOST_API_URL` / `--api-url` 改指其他地址）。
3. **版本要求**：v0.1.5 以下的应用仅支持部分命令（env CRUD、实例生命周期、扩展、runtime version），其余命令会报协议/404 类错误。

## 安装

**方式一：随桌面应用（推荐）**

v0.1.7 起 CLI 随桌面应用打包：打开 **设置 → 命令行工具 → 安装**，应用会在 `/usr/local/bin` 创建指向应用内 CLI 的符号链接（需要管理员授权）。CLI 版本随应用升级自动同步；升级后若链接失效，同页一键修复。

**方式二：从源码安装（开发者）**

```bash
cargo install --path crates/cli
```

验证：

```bash
chrome-host --version
```

## 快速上手

```bash
# 1. 创建环境（环境 = hosts 配置源 + 一组隔离 Chrome 实例的容器）
chrome-host env create staging --hosts-source-type remote --hosts-url https://example.com/hosts.txt
#    或本地源：--hosts-source-type local --hosts-text "192.0.2.1  api.example.com"

# 2. 创建并启动一个完全隔离的 Chrome 实例（独立 profile + hosts 注入 + 登录态克隆）
chrome-host instance create <env_id> --quiet        # 输出实例 id；创建即启动
chrome-host instance create <env_id> --name e2e-checkout --quiet   # 可选命名：同环境唯一，
#    之后命令可用 name 代替 id（如 instance stop e2e-checkout）
#    内核 = 本机 Google Chrome（自动探测；未找到时在设置页 chromePath 指定，无需下载）

# 3. 拿到 CDP 端点，即可用任意 CDP 客户端做页面自动化
chrome-host instance cdp <ins_id> --json | jq .webSocketUrl

# 4. 在实例中打开页面（等价于新开标签页并导航）
chrome-host instance open <ins_id> https://staging.example.com

# 5. 用完清理（运行中实例自动 stop → delete）
chrome-host instance delete <ins_id> --yes
chrome-host env delete <env_id> --yes
```

## 全局参数

所有命令支持以下参数（`--json` 等输出类 flag 可放在子命令之后）：

| 参数 | 说明 |
|---|---|
| `--json` | 机器可读输出：stdout 输出纯 JSON（错误体也走 stdout）。与 `--quiet` 互斥（同时使用 → exit 2） |
| `--quiet` | 安静模式：变更类命令仅输出主实体 id（每行一个），供 `$(...)` 捕获 |
| `--verbose` | 向 stderr 追加请求诊断行（`→ GET /api/v1/... (23ms)`）。不含 query 与 body，不落任何敏感数据 |
| `--no-color` | 禁用 ANSI 颜色。当前版本本就不输出颜色（纯文本 + 表格），管道/重定向下天然无转义符 |
| `--auto-start` | 自动拉起实例（默认 false）。**适用范围**：`page` 全族命令、`instance tabs/navigate/open` 与诊断命令（`instance console/network/network-body/screenshot/har/metrics`）；实例未运行（含启动中等待）时先自动 start 并等 CDP 就绪（上限 30s），再执行原命令；其它命令忽略。开启时仅在上述命令请求 URL 附加 query `autoStart=true`，不传时请求形状不变。诊断命令（`instance console/network/network-body/screenshot/har/metrics`）在实例就绪后还会再等常驻诊断连接就绪（上限 2s；常驻 watcher 是实例进入 running 后异步拉起的）；超时不新增错误，按原命令既有结果：`screenshot` → 409 exit 5、`network-body` → 404 exit 3、其余正常输出且 `meta.live=false`（结果可能为空，稍后重试）。失败复用既有错误码（如 `500 INSTANCE_START_FAILED` → exit 5） |
| `--yes` | 跳过危险操作确认。适用范围：`env/instance/extension delete(remove)`、`login-profile capture/reset`（覆盖已有快照/不可逆）等危险或覆盖性操作；非 TTY 环境（CI/脚本）执行此类操作时缺失则 exit 2，绝不静默执行。子命令级 `--yes` 与全局 `--yes` 等效，任一放行即跳过确认流 |
| `--api-url <URL>` | Agent API 基地址（隐藏参数）；环境变量 `CHROME_HOST_API_URL` 是其回退，优先级低于 flag |
| `--token <TOKEN>` | 远程访问令牌（隐藏参数）：经 SSH 隧道接入（目标机 127.0.0.1:17890 → 本机 17891 鉴权监听器）时必需；环境变量 `CHROME_HOST_TOKEN` 是其回退，两者皆无时读 `~/.config/chrome-host/token`（桌面应用「远程接入 → 云桌面 CLI」一键写入）。本地直连无需 |

环境变量优先级：`--api-url` > `CHROME_HOST_API_URL` > 默认 `http://127.0.0.1:17890`；
令牌同理：`--token` > `CHROME_HOST_TOKEN` > `~/.config/chrome-host/token` > 不携带（本地直连语义）。

**TTY 语义**：stdin 为终端时，危险操作交互询问 `[y/N]`（默认 N）；stdin 非 TTY（CI、管道、定时任务）时，缺 `--yes` 直接拒绝（exit 2），保证自动化环境零意外交互。

## 输出模式

同一命令的三种输出形态（信息等价，仅格式不同）：

```bash
$ chrome-host env list                      # table：人读表格（CJK 对齐安全）
ID                                       NAME    HOSTS-SOURCE        RUNNING  TOTAL
env_d4285b49-...                         Staging   http://...          0        1

$ chrome-host env list --json               # json：完整结构，字段冻结
[ { "id": "env_d4285b49-...", "name": "Staging", "hostsSourceUrl": "http://...",
    "runningInstances": 0, "totalInstances": 1, ... } ]

$ chrome-host env list --quiet              # quiet：每行一个 id
env_d4285b49-...
```

**stdout / stderr 纪律**：stdout 只有业务结果（管道另一侧永远拿到纯净数据），诊断与错误文案走 stderr。因此 `chrome-host instance list --json | jq .` 永远安全。

## Exit Code 契约

退出码是 CLI 的对外契约，脚本与 Agent 应依赖退出码而非解析文案：

| Exit | 语义 | 触发示例 |
|---:|---|---|
| 0 | 成功 | — |
| 1 | 一般错误 | 响应协议破坏、未知 5xx、doctor 存在失败检查项 |
| 2 | 参数错误 | clap 解析失败、`--json --quiet` 互斥、非 TTY 危险操作缺 `--yes`、本地校验失败（如 `instance open` 的 URL 缺协议） |
| 3 | 资源不存在 | `ENVIRONMENT_NOT_FOUND` / `INSTANCE_NOT_FOUND` / `EXTENSION_NOT_FOUND` / `PROXY_SET_NOT_FOUND` 等 404 族（含 page 族 `PAGE_TAB_NOT_FOUND` / `PAGE_REF_NOT_FOUND` / `PAGE_ELEMENT_NOT_FOUND`；`PAGE_REF_NOT_FOUND`：先 `page snap`） |
| 4 | 资源已存在 | `EXTENSION_ALREADY_EXISTS`（`extension add` 对同目录重复注册；也覆盖未来 `*_ALREADY_EXISTS` 后缀的新码——后缀规则优先于 status 分支） |
| 5 | 运行时状态冲突 / 运行时错误 | 409 族（`INSTANCE_ALREADY_RUNNING`、`INSTANCE_NOT_RUNNING`、`PROFILE_IN_USE`、`SESSION_CAPTURE_FAILED`、`ENVIRONMENT_HAS_RUNNING_INSTANCES`、`PROXY_SET_IN_USE`、`PROXY_SET_NAME_CONFLICT`、page 族 `PAGE_REF_STALE` / `PAGE_TAB_AMBIGUOUS` / `PAGE_WAIT_TIMEOUT` / `PAGE_NAV_NO_HISTORY` / `PAGE_PROFILER_ALREADY_ACTIVE` / `PAGE_RECORD_ALREADY_ACTIVE` 等）+ 500/504 运行时族（`KERNEL_NOT_READY`、`INSTANCE_START_FAILED`、`CDP_PORT_UNAVAILABLE`、`CDP_CONNECTION_FAILED`、`HOSTS_FETCH_FAILED`、`HOSTS_EMPTY`、`PROFILE_SNAPSHOT_FAILED`、`PAGE_DISPATCH_FAILED`、`PAGE_TOOL_TIMEOUT`、`PAGE_PROFILER_INCOMPLETE`、`PAGE_NAV_FAILED`、`PAGE_DOWNLOAD_FAILED`、`PAGE_RAW_FAILED`；`PROXY_PORT_UNAVAILABLE` 的两种形态——500 bind 失败 / 409 与上游代理端口冲突——**均 exit 5**） |
| 6 | 权限拒绝 | `EXTENSION_SYSTEM_LOCKED`（内置扩展锁定） |
| 7 | 请求校验失败 | 400 族（`INVALID_REQUEST`、`HOSTS_SOURCE_INVALID`、`CHROME_PATH_INVALID`、`UPSTREAM_PROXY_INVALID` 等；含 page 族非法 CSS 选择器——click/fill/hover/tap/wait 等的 `Invalid selector`，是语法错误不是元素不存在）与 422 族（page 族 `PAGE_ELEMENT_NOT_VISIBLE` / `PAGE_ELEMENT_DISABLED` / `PAGE_TARGET_NOT_FILLABLE` / `PAGE_SELECT_NO_OPTION`） |
| 8 | 服务不可达 | Agent API 连接拒绝 / 连接超时（桌面应用未运行） |
| 9 | CLI 侧等待超时 | 预留契约值（0.8.0 起无命令使用；原 `runtime install --timeout` 已随内核下载体系移除） |
| 10 | 未授权（401 `UNAUTHORIZED`） | 远程访问令牌缺失/错误。**隧道与桌面应用均在线**（仅凭证问题）——与 exit 8（不可达）构成三态诊断；0–9 冻结契约的追加项 |

## 错误格式

```text
# 人类模式（stderr）：带上下文与动作指引
Error: 无法连接 chrome-host Agent API（...）。请确认 chrome-host 桌面应用已运行。
Error: [EXTENSION_SYSTEM_LOCKED] 系统扩展不可禁用（HTTP 403）
```

```json
// --json 模式（stdout）：machine-readable code + message，退出码非 0
{
  "error": {
    "code": "INSTANCE_NOT_FOUND",
    "message": "实例 ins_xxx 不存在"
  }
}
```

`code` 来源：服务端业务错误透传服务端错误码（`*_NOT_FOUND` / `*_LOCKED` / `INVALID_REQUEST` …）；CLI 本地错误使用 `CLI_ERROR`（本地校验/取消）、`UNREACHABLE`（连不上）、`PROTOCOL_ERROR`（响应形状异常）。

## 命令参考

### env 环境管理

环境是核心资源：hosts 配置源 + 实例容器。删除环境会级联删除其全部实例数据。

| 命令 | 说明 |
|---|---|
| `env list` | 全部环境（含对账后的 running/total 计数） |
| `env get <ID>` | 环境详情 |
| `env create <NAME> [--hosts-source-type <local\|remote>] [--hosts-url <URL>] [--hosts-text <TEXT>\|--hosts-file <PATH>] [--icon <PATH>] [--session-capture <off\|first-login\|always>] [--color <g1..g8\|auto>]` | 创建环境（**创建即校验** hosts 源：remote 拉一次、local 解析一次，不合法拒绝）。`--hosts-url`（0.8.0 改名，原 `--hosts-source-url`）；local 源二选一 `--hosts-text`/`--hosts-file`（内容支持 hosts 文本或 JSON 包装，见下）；session-capture 身份层回写策略（默认 first-login：首个实例退出时保存登录态）；`--color` 环境身份色：`g1`..`g8` 或 `auto`（缺省 auto = null 自动按 id 派生；其它值透传服务端白名单校验，空串/非法 → 400 exit 7） |
| `env update <ID> [--name] [--hosts-source-type] [--hosts-url] [--hosts-text\|--hosts-file] [--icon] [--startup-args] [--keep-alive <true\|false>] [--session-capture <off\|first-login\|always>] [--color <g1..g8\|auto>]` | 部分更新：只更新传入的 flag；可空字段的**空串 = 显式置空**（如 `--hosts-url ""`）。`--color auto` = 显式置空回自动派生（body 发 null）；`--color g1`..`g8` 设置；其它值（含空串）原样透传服务端校验（非法 → 400 exit 7）。`env list` 的 COLOR 列与 `env get` 的 `color` 字段显示 `g1..g8` 或 `auto`（`--json` 原样 null） |
| `env delete <ID> [--yes]` | 删除环境。有运行中实例时自动 stop-all 后删除（`--yes` 直接执行；交互模式会二次确认）。stop-all 串行停止每个实例且含登录态保存，多实例 + 大 profile 时可能耗时数十秒到分钟 |
| `env activity <ID> [--limit <N>]` | 环境活动事件流（TIME/LEVEL/EVENT/TARGET/MESSAGE；`--limit` 1–200，越界由服务端 clamp） |
| `env status <ID>` | 环境实例状态计数（total/running/starting/stopped/error） |
| `env session <ID>` | 会话身份层状态：策略/当前代/来源实例/Cookie 数/历史代（回滚现测面） |
| `env session-restore <ID> <GEN>` | 回滚 Cookie 保险库到指定历史代（代号用 `env session` 查；仅回滚 Cookie 层，文件快照保留当前）。可能与在途的登录态保存串行，耗时数十秒属正常 |
| `env hosts refresh <ENV_ID>` | 重拉 remote 源 hosts 并热更新带代理的运行中实例（返回 rules 数、updatedInstances、skippedInstances——后者是启动时无 hosts、需 `instance restart` 的实例）；local 源 → 400 exit 7 |

```bash
chrome-host env create qa --hosts-source-type remote --hosts-url "https://cfg.example.com/hosts?env=qa"
chrome-host env create dev --hosts-source-type local --hosts-file ./my-hosts.txt   # 或 --hosts-text "..."
chrome-host env create prod --color g1
chrome-host env update <id> --name "QA 新名称" --keep-alive true --color g3
chrome-host env update <id> --color auto   # 恢复按环境 id 自动派生
chrome-host env delete <id> --yes
```

> hosts 源两种：**remote**（`--hosts-url`，返回 hosts 内容的 http(s) 地址，响应体 ≤ 2 MiB，实例每次启动现拉）/ **local**（`--hosts-text`/`--hosts-file`）。两者内容均支持 **hosts 纯文本** 或 **JSON 包装**（`[entries]` / `{"content"}` / `{"hosts"}` / `{"list"}` / `{"data":{...}}`，条目字段 `ip|address` + `host|domain|hostname`，可选 `enabled`；详见 AGENT-API.md）：同一套 IP/回环/系统主机名校验，坏 JSON / 不支持结构 → 400 `HOSTS_SOURCE_INVALID`，解析后无有效条目 → 500 `HOSTS_EMPTY`。远程默认失败即失败（`strict`），可在 `settings update --hosts-startup-policy fallback-cache` 下改用实例上次规则快照降级（Activity 记 `hosts-fallback-used`）。改 hosts 字段会同步校验并**热更新**带代理的运行中实例（刷新页面即生效；启动时环境无 hosts 的实例没有代理，需 `instance restart`）。`env hosts refresh <ENV_ID>` 可对 remote 源手动重拉。`keep-alive` 开启后实例意外退出会自动重启（60s 窗口 3 次熔断）。

### instance 实例管理

实例 = 独立 profile + 独立 CDP 端口 + 独立本地代理端口（始终分配；仅环境有 hosts 时监听）的系统 Google Chrome 进程。**`create` 是「创建即启动」的复合语义**（无独立的"创建不启动"模式），首次调用需拉起本机 Google Chrome，稍慢属正常（无下载）。

实例可命名（`create --name`，1-64 字符、同环境唯一，重名 → 409 exit 5）；**ID 参数支持 name 引用**：`ins_` 前缀按 id 直达；否则拉全量列表按 name 精确匹配——唯一命中即解析，零命中 → 404 exit 3，同名存在于多个环境 → exit 2 列出候选（改用 id 消歧）。未命名实例 name 为 null（表格显示 `-`）。

| 命令 | 说明 |
|---|---|
| `instance list [--env <ENV_ID>]` | 实例列表。缺省全量（含 `environmentName` 列，需 v0.1.5+ 应用）；`--env` 只看指定环境。列：ID NAME ENVIRONMENT STATUS PID CDP（NAME 列需 v0.6+ 应用，未命名显示 `-`）。`--json` 注意：缺省与 `--env` 走不同端点，行 JSON 分别为 `InstanceView`（含 `environmentName`）与 `Instance`（无该字段），jq 按 `.[].environmentName` 解析时对 `--env` 输出会得 null |
| `instance get <ID\|NAME>` | 实例详情（name/status/pid/cdpPort/proxyPort/color/browserVersion/profileDir；`proxyPort` 无代理时为 `-`/null；`color` 为实例覆盖色，继承环境色时显示 `-`/null） |
| `instance status <ID\|NAME>` | 轻量轮询视图（id/status/pid/cdpPort/browserVersion/color）；全量详情（含 proxyPort/profileDir）用 `get` |
| `instance set-color <ID\|NAME> --color <g1..g8\|auto>` | 设置实例覆盖色（用于同环境多实例并行区分；同时驱动 Chrome 主题色/头像/系统色标与页面角标）。`auto` = 显式清空覆盖、继承环境身份色（body 发 `{"color":null}`）；`g1`..`g8` 覆盖；其它值（含空串）原样透传服务端校验，非法 → 400 `INVALID_REQUEST` exit 7；实例不存在 → 404 exit 3。`--quiet` 输出实例 id；`--json` 输出更新后的完整 `Instance`。下次启动/重启生效 |
| `instance proxy-set <ID\|NAME> <SET_ID\|none>` | 绑定 / 解绑实例的代理套组（本地目录映射 / 远程 URL 改写 / 套组级上游）。`none` = 解绑（body 发 `{"proxySetId":null}`）；`ps_` id 原样透传，不存在 → 404 exit 3。带代理的运行中实例**立即热更新**（新连接生效，在途连接不重连）；**运行中但未经代理的实例**（启动时无 hosts 且未绑定套组，Chrome 不带 `--proxy-server`）HTTPS 映射立即生效（页面层 CDP Fetch），明文 HTTP 映射与套组上游需 `instance restart`（套组只有上游 / 页面层下发失败时整组都需 restart）；未运行下次 `start` 生效。`--quiet` 输出实例 id；table 含 `proxySetId` 行 + 一行 `proxySetApplied: applied\|https-only\|needs-restart\|not-running`（https-only 明确提示「HTTPS 映射已生效；明文 HTTP…需重启后生效」，needs-restart 明确提示「需重启后生效」）；`--json` 原样 `{instance, proxySetApplied}`。**脚本/agent 拿到 `https-only` / `needs-restart` 不要当作已全部生效** |
| `instance metrics <ID\|NAME> [--tab <TAB_ID>]` | 绘制/导航里程碑水位（`FirstContentfulPaint`/`LargestContentfulPaint`/`DomContentLoadedEventEnd`/`LoadEventEnd`，整数 ms，未发生的键不出现），按标签页分组（多页面每行 `[tabId]` 前缀）；`--json` 含 `tabs[]` 与 meta.since/live/unreadable。`tabs: []` 按 live 区分「尚无 page 会话」与「诊断未就绪」；已停止/错误 → 409 exit 5 |
| `instance console <ID\|NAME> [--level error] [--tab T] [--limit 50]` | 常驻 console 环（500 条，进程内态）：console API + 未捕获异常/unhandledrejection（SOURCE 列 `exception`）+ 页面日志；table 列 LEVEL/SOURCE/TEXT。`--tab` 按 targetId 过滤，**只匹配该 target 自身**——跨域 iframe（OOPIF）是独立子 target，其 console/network 需不带 `--tab` 全量查。`--json` 输出服务端完整响应对象 `{instanceId, entries[], meta}`（meta 含 dropped/capacity/since/live 证据边界） |
| `instance network <ID\|NAME> [--failed-only] [--tab T] [--limit 50]` | 常驻请求环（1000 条，完成/失败才入环，进行中不可见）；`--failed-only` 只看失败/HTTP≥400；`--tab` 同 console（只匹配该 target 自身，OOPIF 子 target 需不带 `--tab` 全量查）；`--json` 输出服务端完整响应对象 `{instanceId, entries[], meta}`（meta 另含 `scope:"completed"`）。table 列 METHOD/STATUS/URL/BODY（BODY = bodyState，unavailable 附归因）；`--quiet` 每行 `status\turl\trequestId`（requestId 供 network-body；重定向链各跳同 requestId，逐跳独立成行） |
| `instance proxy-stats <ID\|NAME> [--limit N] [--kind <KINDS>]` | 代理归因观测（本地 hosts 代理侧）：hosts 命中统计（HOST/CONFIGURED_IP/PEER_ADDR/HITS/LAST_HIT）+ 请求日志（TS/KIND/METHOD/STATUS/HOST/URL/MS/ERROR）；`KIND` = `hosts`/`local-map`/`remote-map`/`upstream`/`direct`/`error`（`local-map` = 套组本地目录映射由本机文件响应，`remote-map` = 套组远程 URL 改写）；URL 只保留 `scheme://host[:port]/path`（去掉 query/fragment，防令牌泄漏）；`--limit` 缺省 200（范围 1–1000）；`--kind` 可选逗号分隔列表（`hosts,local-map,remote-map,upstream,direct,error` 子集，如 `--kind hosts,error`），原样透传服务端（不本地校验，未知值 400 → exit 7），过滤后再取尾部 limit，`--json` 的 hostsHits/meta 仍反映全局。日志环容量 2000、落盘文件上限 10000 行。`--json` 输出服务端完整响应 `{instanceId, running, proxyPort, hostsHits[], logs[], meta}`（meta 含 dropped/capacity/persisted/persistedLines/persistedFailedLines/truncatedLines 证据边界；`persistedFailedLines` = 累计落盘失败行数，非零即文件比内存环缺行、落盘证据不完整——`persistedLines` 只计成功写入的行，清日志归零，回读路径恒为 0）；`--quiet` 每行 `ts\tkind\tmethod\tstatus\thost\turl`；实例未运行 → `running: false` + 回读落盘 JSONL 尾部日志（hostsHits 为空、persistedLines=文件总行数，文件不存在为空；不报错）；实例不存在 → 404 exit 3 |
| `instance proxy-logs clear <ID\|NAME> [--yes]` | 清空实例代理日志（内存环 + 落盘 JSONL 文件，`dropped`/`persistedLines`/`persistedFailedLines`/`truncatedLines` 归零）。清日志为破坏性证据操作：非交互环境需 `--yes`（动作前确认，先按 NAME 解析再确认）；`--json` 输出 `{"ok":true}`，`--quiet` 输出实例 id |
| `instance network-body <ID\|NAME> <REQUEST_ID> [--offset N] [--limit N]` | 分页读响应体（脱敏后；UTF-16 单位计量，不劈代理对；缺省 8192/上限 65536）。仅 bodyState available/partial 可读：404（不在环）exit 3、409（不可读，message 含 bodyState/bodyReason）exit 5；`--quiet` 输出 body 原文；`truncated=true` 时续读 `--offset += returned` |
| `instance screenshot <ID\|NAME> [--out <path>]` | 当前页面 png（base64 解码 + PNG 魔数校验后写文件，缺省 `<id>.png`；`--json` 输出响应原样）；目标 = attach 序最先的 http(s) page（跳过 SW/iframe）；后台/隐藏页 5s 未渲染 → 409 exit 5 |
| `instance har <ID\|NAME> [--out <path>]` | 请求环生成 HAR 1.2（缺省写 `<id>.har`；`--json` 输出文档原样） |
| `instance create <ENV_ID> [--name <NAME>]` | 创建并启动；`--name` 可选（1-64 字符，同环境唯一，重名 → 409 exit 5）。读操作族用 30s 超时，本命令无 30s 限制，客户端兜底 10 分钟（超过请用作业级超时） |
| `instance start <ID\|NAME>` / `instance stop <ID\|NAME>` | 启动已停止实例 / 优雅停止。`stop` **返回即代表登录态已按策略处理完毕**（服务端等实例 Cookie 导出 + profile 文件固化完成，大 IndexedDB 可达数十秒；随后的 start / delete 会等待进行中的保存），与 `start` / `restart` 同为无 30s 限制的长请求（客户端兜底 10 分钟） |
| `instance restart <ID\|NAME>` | 停止再启动（hosts 重新拉取最新） |
| `instance open <ID\|NAME> <URL>` | 新开标签页导航到 URL。**仅 http/https**，缺协议在本地即拒绝（exit 2，不发请求） |
| `instance tabs <ID\|NAME>` | 当前标签页列表（每项 id/type/title/url，tabId 供 navigate 使用） |
| `instance navigate <ID\|NAME> <TAB_ID> <URL>` | 将 `tabs` 中的指定标签页导航到新 URL（实现为新开页并关闭旧页，返回新页 target；仅 http/https） |
| `instance focus <ID\|NAME>` | 聚焦实例窗口 |
| `instance cdp <ID\|NAME>` | 输出 CDP 端点（host/port/httpUrl/webSocketUrl），可直接接入 Playwright / Puppeteer / puppeteer-core |
| `instance cdp-session <ID\|NAME>` | 发放 CDP 会话（远程/代理访问用，30 分钟有效）。`--quiet` 输出**完整代理 URL**（新契约，供 `CDP_BASE=$(...)` 直接捕获）；`--json` 含 sessionId/baseUrl/expiresAt/fullUrl。远程调用需 `CHROME_HOST_TOKEN` |
| `instance delete <ID\|NAME> [--yes]` | 删除实例（含 profile 数据）。运行中实例：`--yes` 自动 stop → delete；stop 失败则原样报错。name 引用在确认**之前**解析：不存在 → exit 3、不唯一 → exit 2 列候选（非 TTY 无 `--yes` 时同样先解析再拦，所以 name 不存在为 exit 3 而非「需要 --yes」的 exit 2） |
| `instance extensions <ID\|NAME>` | 读实例级扩展选择视图：table 带配置状态行（`configured: false（沿用库默认启用的用户扩展）` 或 `extensionIds: ...`）+ 扩展表（ID/NAME/TYPE/VERSION/ENABLED/SELECTED/LOCKED；`ENABLED` 为库默认启用状态，`SELECTED` 为下次启动是否生效）；`--json` 输出 `{ instanceId, configured, extensionIds, extensions[] }` 原样；`--quiet` 输出配置的 extensionIds（每行一个；未配置输出 `all`；明确 `[]` 无输出）。system 扩展恒 `selected=yes locked=yes` |
| `instance extensions set <ID\|NAME> (--extension-id <EXT_ID>... \| --reset \| --none)` | 设置实例级扩展选择（唯一生效权威）。`--extension-id` 可重复（列入的用户扩展即生效，不受库级 `enabled`/默认启用影响；服务端校验存在并去重保序）；`--reset` = 重置为未配置（沿用库默认启用的用户扩展）；`--none` = 明确不装任何用户扩展；**三者互斥且至少传一个（违规 exit 2，请求不发出）**。未知扩展 id → 400 `INVALID_REQUEST` 列出缺失 id（exit 7）；实例不存在 → 404（exit 3）。`--quiet` 输出实例 id。运行中实例不即时生效，下一次 `start` / `restart` 生效；本轮不再生效的上一轮扩展经 CDP `Extensions.uninstall` 卸载 |

实例状态机：`starting → running → stopped`，异常路径 `error`（`crashed` 为保留值，当前不写入）。读路径全部经过对账（以真实进程为准，不轻信数据库）。

### proxy-set 代理套组

套组 = 一组「本地目录映射 / 远程 URL 改写 / 套组级上游」规则，按实例绑定（`instance proxy-set`），保存即对绑定的运行中实例热更新。
求值顺序：`hosts > 本地映射 > 远程映射 > 套组上游 > 全局上游 > 直连`。明文 HTTP 的映射在代理层完成，HTTPS 的映射在页面层（CDP Fetch，只覆盖 page / iframe 会话；service worker / worker 与 WebSocket 不经映射；新开 tab / 启动页 / 恢复标签的**首个 document 请求**早于页面层武装、不经映射，同 tab 后续导航与子资源正常——要首个导航就命中，先开 tab、等页面层武装后再 `page navigate`）完成，两层同一份匹配语义；套组上游对 HTTP 与 HTTPS 都生效。

| 命令 | 说明 |
|---|---|
| `proxy-set list` | 全部套组。列：ID NAME LOCAL REMOTE UPSTREAM（LOCAL/REMOTE 为启用条数；UPSTREAM 为 `scheme://host[:port]`、`off`（配置了但关着）或 `-`（跟随全局））。`--quiet` 每行一个 id；`--json` 原样 |
| `proxy-set save --name <NAME> [--id <SET_ID>] [--local-map <JSON\|@FILE>]... [--remote-map <JSON\|@FILE>]... [--upstream <JSON\|URL\|none>]` | 新建（省略 `--id` → 201）或**整组替换**（给 `--id` → 200；未传的类清空）。`--local-map` / `--remote-map` 可重复，每条是单个规则 JSON 对象（或 `@file`；传数组 → exit 2，拆成多个 flag）：本地 `{"protocol":"http","host":"example.com","path":"/app/*","localDir":"/abs/dist"}`（也接受 `{"match":"http://example.com/app/*","targetDir":"/abs/dist"}`）；远程 `{"protocol":"https","host":"api.example.com","path":"/v1/*","targetHost":"staging.example.com","targetPath":"/v1/*"}`（也接受 `{"match":"…","target":"https://staging.example.com/v1/$1"}`）。`--upstream` 为 `{"scheme":"http","host":"127.0.0.1","port":8899}` 或 `http://host[:port]`；`none` 显式清空（跟随全局）。`--quiet` 输出套组 id；table 输出 `created/updated <id>` + 三类计数 + `appliedTo`（全部热更新成功的实例）+ `httpsOnly`（运行中但未经代理：HTTPS 映射已生效、明文 HTTP 映射与套组上游需 `instance restart` 的实例）+ `needsRestart`（运行中但未经代理、整组需 `instance restart` 的实例），后两行非空时才出；`--json` 原样 `{set, appliedTo, httpsOnly, needsRestart}`。规则非法 → 400 exit 7（message 列字段）；重名 → 409 exit 5；`--id` 不存在 → 404 exit 3 |
| `proxy-set delete <SET_ID> [--yes]` | 删除。仍被实例绑定 → 409 `PROXY_SET_IN_USE`（exit 5，message 列实例 id；先 `instance proxy-set <ID> none` 解绑）；不存在 → 404 exit 3。危险操作：非 TTY 缺 `--yes` → exit 2。`--quiet` 输出被删 id |

```bash
# 把线上 /app/* 映射到本地构建产物；API 改写到预发；未命中流量走本机代理
chrome-host proxy-set save --name "本地联调" \
  --local-map '{"protocol":"http","host":"example.com","path":"/app/*","localDir":"'$PWD'/dist"}' \
  --remote-map '{"match":"https://api.example.com/v1/*","target":"https://staging.example.com/v1/$1"}' \
  --upstream http://127.0.0.1:8899 --quiet          # → ps_xxx
chrome-host instance proxy-set e2e-task ps_xxx      # 带代理的运行中实例立即全部生效；回 https-only（实例启动时未经代理）= HTTPS 映射已生效、明文 HTTP 映射与上游需 instance restart；回 needs-restart = 整组需 instance restart
chrome-host instance proxy-set e2e-task none        # 解绑
chrome-host instance proxy-stats e2e-task --kind local-map   # 看归因：status 200 = 本地文件命中
chrome-host proxy-set delete ps_xxx --yes
```

### page 页面控制

页面操作面（默认仅运行中实例，否则 409 exit 5；全局 `--auto-start` 开启后先自动拉起/等待就绪，适用全部 `page` 命令、`instance tabs/navigate/open` 与诊断命令 `instance console/network/network-body/screenshot/har/metrics`）。**page 族 `<ID>` 仅接受实例 id**（`ins_` 前缀；name 引用仅 instance 族支持，传 name → 404 exit 3）。操作循环：`page snap` 拿
@eN 引用 → `page click/fill/press --target` 用引用操作 → 页面变化后重新 `snap`。
引用是 **durable** 的（v0.7+）：SPA 同文档更新（局部刷新/pushState）后旧
@eN 仍可用（同节点直接命中，节点失联时按 role/name 唯一匹配恢复）；只有解析
报 `PAGE_REF_STALE`（节点已随导航/替换死亡且恢复无果）时才**重 snap，不要对
旧引用重试**；`PAGE_REF_NOT_FOUND`（404 exit 3）= 从未 snap / 引用拼错 → 先 `page snap`。对话框（alert/confirm/prompt/beforeunload）会被自动
accept，命令期间新弹的对话框在结果行后附 `dialogs_seen` 提示行，历史用
`page dialogs` 查。导航四件套（navigate/back/forward/reload）在同一标签内
导航并**保留历史**（`instance navigate` 的 new+close 组合近似会丢历史，保留
给 GUI）；等待 load 至多 25s，未证实 → 结果行 `loaded:false`（已开始而非
失败，用 snap/wait 观察）。

| 命令 | 说明 |
|---|---|
| `page snap <ID> [TAB_ID] [-c] [-i] [-d N] [-u] [-s SEL]` | AX 树文本快照（上游风格行：`- button "Buy" @e1`，可交互节点内联 @e1..@eN 引用）+ 元信息行（targetId/refs/generation；cursor 扫描被跳过时附 `cursorScan: skipped`；引用有消失时附 `removed: @e2, @e5` 行）；行尾 `[hover]` = hover 触发器 / `[hover-reveal]` = hover 后才变化（meta `hoverScan`：ok/truncated/skipped/error，预算 32 表/2MiB/256 规则）；跨域 iframe 内容内嵌在 Iframe 节点行下（缩进子树，@eN 跨 frame 连续编号；click/fill/press 对帧内 @eN 直接可用，CSS 选择器仍只查主 frame）。flags（v0.7+，全缺省 = 完整树）：`-c/--compact` 压缩输出、`-i/--interactive` 只保留可交互节点、`-d/--depth N` 渲染深度上限、`-u/--urls` link 附 url（`url="…"`）、`-s/--selector SEL` 只渲染该选择器命中子树——**只裁剪渲染输出，@eN 表仍为全树，子树外引用保持可用**。`-d/-i/-c/-s` 只影响输出、不降低采集成本；任一帧（含跨域 iframe）元素 >20000 时 cursor 扫描自动跳过（连带不提升隐藏 input 的 label 为 radio/checkbox 行）；`--quiet` 输出 targetId |
| `page click <ID> <sel\|@eN> [--double] [--right] [--tab T]` | 原生输入点击（v0.7+ kit 内核：settle + 可见/启用/遮挡校验 + 对话框竞速）；--double 双击 / --right 右键 |
| `page fill <ID> <sel\|@eN> <value> [--tab T]` | 聚焦→清空→输入→回读校验（v0.7+ kit fill 主链 + 我方回读契约）；空 value = 仅清空；不可编辑 → 422 exit 7 |
| `page press <ID> <key> [--target <sel\|@eN>] [--tab T]` | 键盘事件（keyDown+keyUp，v0.7+）；key 支持 Enter/Tab/F1-F12（带正确 keyCode/code，页面 JS 可识别；**Chrome 浏览器级快捷键如 F5 刷新、F12 DevTools 不会被 CDP 合成键触发**，刷新请用 `page reload`/`page navigate`）/单字符（含多字节如 `你`）/组合键（`Control+A`）；`--target` 先聚焦 |
| `page hover <ID> <sel\|@eN> [--tab T]` | 悬停（mouseMoved）：菜单类页面展开 hover 菜单，展开后重 snap 拿新引用；目标不可见/disabled → 422 exit 7（v0.7+ 新增） |
| `page scroll <ID> [sel\|@eN] <dx> <dy> [--tab T]` | 滚动：有目标滚元素、无目标滚页面；dx/dy 单位 CSS 像素可负（v0.7+ 新增） |
| `page drag <ID> <from> <to> [--tab T]` | 拖拽（滑块/排序/拖放；人类化弧线轨迹）；两端点须同帧，跨帧 → 422（v0.7+ 新增） |
| `page select <ID> <sel\|@eN> <value> [--tab T]` | 下拉选择：value 按 option 的 value 或可见文本匹配（原生 select 与 combobox 组件）；未命中 → 422 且 message 列可用项；多候选 → 409 `[PAGE_SELECT_AMBIGUOUS]` exit 5（v0.7+ 新增） |
| `page check <ID> <sel\|@eN> [--uncheck] [--tab T]` | 勾选/取消勾选复选框、单选钮；已处于目标态 no-op 成功（结果串明示 already）；目标不可指针点击（如 display:none 的原生 input）时走 DOM click 回退（结果串明示 `via DOM click`）；disabled 目标 → exit 7 `[PAGE_ELEMENT_DISABLED]`（此前假报成功）（v0.7+ 新增） |
| `page tap <ID> <sel\|@eN> [--tab T]` | 触摸轻点（touchStart/touchEnd）：移动端仿真页只响应 touch 事件的控件用它替代 click；目标不可见/disabled → 422 exit 7（v0.7+ 新增） |
| `page wait <ID> <selector> [--state V] [--timeout 10s] [--tab T]` | 轮询等待（250ms 间隔）；state = visible（缺省）/hidden/attached/detached；选择器语法非法 → 立即 400 exit 7（不轮询到超时）；超时 → 409 exit 5。`--timeout` 由服务端解析、CLI 不校验，但客户端总上限 10 分钟——超过约 9m50s 会被客户端先超时（exit 8），更长等待请用作业级超时 |
| `page dialogs <ID> [--tab T] [--since N]` | 已自动应答的对话框日志（SEQ/TYPE/MESSAGE 表 + cursor 行；`--since` 增量拉取）；`--json` 输出服务端完整响应对象（含 `cursor`/`entries[]`/`meta`，`--since $(... --json \| jq .cursor)` 可闭环） |
| `page eval <ID> <expr> [--tab T]` | 任意 JS 求值（⚠ 高权限：优先 snap/click 等专用原语，仅在不够用时用）；普通对象/数组 = pretty JSON；BigInt/NaN/Infinity/-0 原样（`10n`/`NaN`）；`Symbol` 等 Chrome 拒绝按值返回的值 → `CDP_COMMAND_FAILED`（message 为 CDP 原文）；DOM 节点 / Map / Set / Date / RegExp / Promise 等宿主对象 Chrome 以 `{}` 返回（与空对象不可区分——已知边界，需要时取其可序列化字段）；`[unserializable type/subtype: description]` 标记仅当 Chrome 提供 subtype/description 时出现 |
| `page raw <ID> <method> [json] [--tab T] [--browser]` | 任意 CDP 命令透传（⚠ 最高权限逃生舱）；--browser 发 browser 级（Target 域等；不依赖 tab，--tab 可省或不存在也不报错，响应 targetId 为 null），缺省发 tab 的 page session；CDP 拒绝/发送失败 → 500 `PAGE_RAW_FAILED` exit 5（原文透传）；params 非法 JSON 本地 exit 2 |
| `page html <ID> [selector] [--tab T]` | 读 outerHTML（缺省 = 整文档；未命中 → 404 exit 3）；html 原样到 stdout，`--json` 包 `html` 字段 |
| `page clickxy <ID> <x> <y> [--tab T]` | 视口坐标点击（CSS 像素；无定位/遮挡校验，坐标即意图） |
| `page loadall <ID> <selector> [--interval 1500ms] [--max-clicks 200] [--tab T]` | 循环点击「加载更多」直到消失；达上限仍未消失时结果明示 still present |
| `page type <ID> <text> [--tab T]` | 向当前焦点元素输入文本（整段一次 insertText，换行/制表符走真按键事件 Enter/Tab；跨域 iframe 内坐标级兜底：@eN 已支持帧直达，selector 不可达帧内时先 clickxy 点入）；空文本 → 400 exit 7 |
| `page screenshot <ID> [sel\|@eN] [--full] [--tab T] [--out F]` | png 截图三形态：目标缺省 = 视口；@eN/选择器 = 元素；--full = 全页（截发起时刻整文档，懒加载未加载内容不在图；上限 16384 设备像素 ÷ DPR，超限**截断**并标 `truncated`）；--full 缺省 `<id>-full.png`；与 target 互斥 exit 2；元素超光栅面上限（超高长表格）→ 422 `PAGE_SCREENSHOT_TOO_LARGE` exit 7（元素路径不截断，诚实报错） |
| `page pdf <ID> [--landscape] [--no-print-background] [--paper-width 8.5] [--paper-height 11] [--tab T] [--out F]` | 整页 PDF（缺省 Letter 纵向带背景；缺省 `<id>.pdf`） |
| `page diff <ID> [TAB] [-s SEL] [-c] [-d N] [--baseline-file F]` | 快照文本 diff：当前 snap ↔ 上次基线（滚动更新，@eN 记号不剥——记号漂移即真实变化）；--baseline-file 显式基线只比较不更新；响应 `{changed, added, removed, counts, diff}`；快照超 2MiB 不入基线标 baselineCleared；首次无基线 = 全部 added；quiet = changed |
| `page diff-shot <ID> --baseline-file <png> [--full] [--tab T] [--out F]` | 像素 diff：基线 png（必填）↔ 当前截图（--full 全页，缺省视口）；响应 `{differing, ratio, image?, dimensionMismatch?}`（阈值 0.1 容忍抗锯齿）；--out 落差异图（差异红标 + 原图灰阶） |
| `page profiler-start <ID> [TAB] [--categories "a,b"]` | 启动性能采样（Chrome tracing ReportEvents + 采样；常驻不占实例串行锁；**与录屏互斥**——录制进行中 → 409 `PAGE_RECORD_ALREADY_ACTIVE`；categories 缺省 = 全家桶；重复 start → 409 `PAGE_PROFILER_ALREADY_ACTIVE`） |
| `page profiler-stop <ID> [--out F]` | 停止采样并落盘 traceEvents JSON（按 start 锚点路由无需 tab；事件收集至多 30s；--out 缺省 `<id>-trace.json`，**相对路径（含显式 --out）按 CLI 当前目录解析为绝对路径后上行**——建议直接传绝对路径，远程接入请给 app 主机绝对路径；无运行中 → 409 `PAGE_PROFILER_NOT_RUNNING`；响应 `warning?`（超 50 万事件丢弃）/`lagged?`（事件总线溢出跳过条数）= trace 残缺，table 模式打印；事件流溢出吞掉完成信号 → 504 `PAGE_PROFILER_INCOMPLETE` exit 5（本地状态已终结，重新 start 即可）；quiet = 落盘路径） |
| `page record-start <ID> <FILE> [--fps N] [--cursor] [--tab T]` | 启动页录屏（screencast 帧流 → ffmpeg 编码；常驻不占实例串行锁，录制期间其他 page 命令正常；**与 profiler 互斥**——采样进行中 → 409 `PAGE_PROFILER_ALREADY_ACTIVE`）。FILE 必填（app 主机路径，**相对路径按 CLI 当前目录解析为绝对路径后上行**——远程接入请直接给 app 主机绝对路径；扩展名定容器 .webm/.mp4/.mov…，无扩展名 → 400）；fps 1-60 缺省 30；--cursor 合成光标（页内覆盖层 + click/drag/clickxy 输入采样插值；大视口/高 DPR 下 CPU 不足会报 encoder lag 失败——降 fps / 缩视口 / 关 --cursor）；重复 start → 409 `PAGE_RECORD_ALREADY_ACTIVE`（启动中调 stop 同码「录制正在启动」）；无 ffmpeg → 422 `PAGE_RECORD_NO_FFMPEG`（带安装提示与已搜索路径：PATH、/opt/homebrew/bin、/usr/local/bin、/opt/local/bin、/snap/bin、~/.linuxbrew/bin、~/.local/bin、~/bin——GUI 启动的 app 不继承终端 PATH） |
| `page record-stop <ID> [--status]` | 停止录屏并结算产物（按 start 锚点路由无需 tab；编码收尾可能数秒——screencast teardown/ffmpeg flush）。响应 `{result, path, frames, capturedFrames, fps}`；--status 附完整终态（capture 模式/设备缩放）；无运行中 → 409 `PAGE_RECORD_NOT_RUNNING`（exit 5）；quiet = 产物路径（成功响应缺 `path` 字段 → exit 1 `PROTOCOL_ERROR`，属 CLI 与应用版本不匹配） |
| `page intercept-set <ID> --rules <JSON\|@FILE> [--tab T]` | Fetch 会话层拦截规则集整表下发（mock / setHeaders / block；wire 形态：每条带 `id`，`urlPattern` 在 `match` 嵌套下，详见 AGENT-API.md「Fetch 会话层拦截」）；`--rules '[]'` = 清空；`@file` 读文件（规则多/带转义时推荐）；非法 JSON / 非数组 → exit 2 不建连；连接重建即失效。响应 `{result, rules, patterns, mockUpstream}`；quiet = 规则数 |
| `page intercept-get <ID> [--tab T]` | 拦截状态：规则表 ID/URL_PATTERN/ACTION/HITS/REMAINING/ACTIVE（remaining `-` = 不限）+ 干预记录 journal 表（TIME/OUTCOME/RULE/URL/DETAIL，60 字符截断，全量走 --json）；无活跃拦截打印 note 行；quiet 每行 `id\thits\tremaining` |
| `page emulate <ID> --preset P \| --viewport WxH [--user-agent UA] [--mobile] [--touch] \| --off [--tab T]` | 设备仿真（仅作用该 tab；重复 = 覆盖，--off 恢复；预设：iphone-14/iphone-se/pixel-7/galaxy-s23/ipad-air/desktop-1080p） |
| `page navigate <ID> <url> [--tab T]` | 页内导航（page session 上 Page.navigate，保留历史）；等 load 至多 25s，未证实 → loaded:false；导航触发的是下载而非页面加载时页面不会 load——loaded:false 且下载在后台进行，改用 download-wait；导航失败（net::ERR_*）→ 500 exit 5；URL 非法 → 400 exit 7 |
| `page back <ID> [--tab T]` | 历史后退一步；无更早条目 → 409 `PAGE_NAV_NO_HISTORY` exit 5 |
| `page forward <ID> [--tab T]` | 历史前进一步；无更晚条目 → 409 `PAGE_NAV_NO_HISTORY` exit 5 |
| `page reload <ID> [--ignore-cache] [--tab T]` | 重载当前页（--ignore-cache 跳过缓存）；等待语义同 navigate |
| `page extract <ID> [sel\|@eN] [--tab T] [--out f.json]` | 表格结构化提取 → `{ columns, rows, coverage, meta }`（缺省目标 = 主文档最大表格自动发现；仅 table/[role=table\|grid\|treegrid]，非表格 → 422 exit 7；未命中 → 404 exit 3）。单元格 `null` = 被合并覆盖/空位、`""` = 真实空单元格；缺省模式摘要行 + 数据表（∅ 表 null），`--json` 全量 payload，`--out` 写 JSON 文件（quiet = 行数或文件路径）；CSV 未做（后续迭代） |
| `page download-wait <ID> [--timeout-ms 30000] [--tab T]` | 等待下一次下载完成（命令式：先调本命令，再另行 click 触发下载）；落盘在实例 profile 的 downloads/，filePath 优先取 Chrome 真实落盘路径（重名时为 `name (1).ext`）；只接收归属该 tab 的下载（其它 tab 的下载不结算本等待，归属未知时不过滤）；失败 → exit 5，超时 → exit 5（message 区分）；`--timeout-ms > 590000` 本地拒绝 exit 2（客户端总上限 10 分钟，更长等待请用作业级超时） |
| `page downloads <ID> [--tab T]` | 下载终态记录环（最近 20 条，含已消费；STATE/FILE/BYTES/MATCHED 表）；--tab 给定时只列归属该 tab 或归属未知的条目；`--json` 输出服务端完整响应对象（含 `downloads[]`/`capacity`/`targetId`） |
| `page upload <ID> <sel\|@eN> <主机绝对路径> [--tab T]` | 主机文件设入 input[type=file]（触发原生 change）；路径拒符号链接（422 exit 7，macOS /tmp→/private/tmp 类软链拒绝——改传物理路径）；不存在 → 404 exit 3；超 100MB → 422 exit 7 |

`tab` 取值 = targetId 或唯一前缀（`instance tabs` 获得）；省略 = 唯一页面标签
时自动选中，多标签 → 409 `PAGE_TAB_AMBIGUOUS` 且错误 message 列出全部
targetId（诚实语义：不猜活跃 tab，避免取错页面；真机复测后从「最近打开」
近似改为唯一性）。显式前缀仍是无匹配 404 / 多匹配 409（exit 5）。`--timeout`
与 `--interval` 接受 `10s` / `250ms` / 裸数字（= 毫秒），wait 缺省 10s，
loadall 缺省 1500ms。`page eval <ID> '--x'` 这类以 `-` 开头的表达式需 `--`
分隔。

错误看 `[PAGE_XXX]` 前缀分支处置（不解析文案）：`ref_stale` 重 snap（durable
语义下只在节点真正死亡时出现）；`ref_not_found` 先确认 snap 过/引用没拼错；
`element_blocked` 先处理遮挡；`element_not_visible`/`target_not_fillable`/`element_disabled`
检查页面状态；`fill_value_mismatch` 写入可能已部分生效，先观察再决定；
`dispatch_failed` 附 effect_state（`none`=未发出可重试 / `unknown`=已发出禁盲目
重试；v0.7+ click/drag 链一律保守 unknown）；`select_no_option` 检查选项拼写
（message 列出可用项）；`drag_cross_frame` 两端点改同帧目标；`tool_timeout`
连接停滞或页面无响应。

```bash
# 典型循环：snap → 引用操作 → 变化后重 snap（SPA 局部刷新后旧 @eN 仍可用）
chrome-host page snap ins_xxx
chrome-host page click ins_xxx @e3
chrome-host page fill ins_xxx '#search input' 'hello world'
chrome-host page press ins_xxx Enter --target @e2
chrome-host page wait ins_xxx '.result-item' --state visible --timeout 15s
chrome-host page dialogs ins_xxx --since 3

# 兜底五件（html/loadall/clickxy/type/eval）
chrome-host page html ins_xxx '#main'          # 读命中元素 outerHTML
chrome-host page loadall ins_xxx '.load-more' --interval 2s --max-clicks 50
# 跨域 iframe：坐标点入获得焦点 → 直接输入（selector 不可达 frame）
chrome-host page clickxy ins_xxx 320 240
chrome-host page type ins_xxx 'hello iframe'
chrome-host page eval ins_xxx 'document.title'   # 高权限，最后手段

# 输入面六新件（v0.7+：hover/scroll/drag/select/check/tap）
chrome-host page hover ins_xxx @e3              # 悬停展开菜单 → 重 snap 拿新引用
chrome-host page scroll ins_xxx '#feed' 0 -600  # 滚元素（省略目标滚整页）
chrome-host page drag ins_xxy '#thumb' '#drop'  # 拖拽（弧线轨迹）
chrome-host page select ins_xxx '#state' '已上线' # 按 value 或可见文本选择
chrome-host page check ins_xxx '#agree'         # 勾选（--uncheck 取消）
chrome-host page tap ins_xxx '#pay'             # 触摸轻点（仿真页专用）

# 表格提取（QA：订单列表/查询结果 → JSON）
chrome-host page extract ins_xxx                     # 主文档最大表格自动发现
chrome-host page extract ins_xxx '#orders' --json | jq '.rows'
chrome-host page extract ins_xxx @e3 --out orders.json   # 全量 payload 落文件
```

### extension 扩展管理

扩展是全局资产（不属于任何环境/实例）：注册/删除/系统锁定在扩展库；**库级 `enabled` = 默认启用**（仅作用于未按实例配置的实例与新建实例）；**实例选择 = 唯一生效权威**（列入即生效，不受库默认启用影响）。**配置变更只影响之后启动的实例**，不热加载到运行中实例。两类：

- `system`：随应用内置（目录自动发现注册），**锁定**——不可启停/移除（403 → exit 6）
- `user`：`extension add` 注册的本地目录（Direct Mode，只引用路径不复制；源目录改动后新实例即加载最新）

实例可选择启用哪些 user 扩展（`instance extensions <ID>` / `instance extensions set <ID> ...`；未配置 = 沿用库默认启用的用户扩展；已配置 = 仅列入的生效，不受库默认启用影响；system 扩展始终加载）。扩展删除会同步清理各实例选择中的该 id 引用；不再生效的上一轮扩展在实例下次启动时经 CDP 卸载。

| 命令 | 说明 |
|---|---|
| `extension list` | 全部扩展（type: system/user，status: ready/missing/invalid，configurable 标记可配置性） |
| `extension get <ID>` | 扩展详情（manifest 元数据） |
| `extension add <PATH>` | 注册用户扩展目录。本地先校验目录存在且含 `manifest.json`；路径会转为绝对路径存储。同目录已注册（含已禁用）→ 409 `EXTENSION_ALREADY_EXISTS`（exit 4，message 携带既有 id）；内置目录 → 400 |
| `extension enable <ID>` / `extension disable <ID>` | 设置库级默认启用/禁用（仅影响未按实例配置的实例与新建实例；实例显式选择列入仍生效）。仅 user 扩展可用；system 扩展 → exit 6 |
| `extension remove <ID> [--yes]` | 移除注册项（**不删除源目录文件**） |
| `extension config get <ID> [--env <ENV_ID>]` | 读运行时配置（未配置 → `config: null`；省略 `--env` = 全局默认；未知 env → 404 exit 3） |
| `extension config set <ID> <JSON> [--env <ENV_ID>]` | 写运行时配置（JSON 对象，整体覆盖；非法 → 400 exit 7）。**对新启动实例生效** |

```bash
chrome-host extension add ~/projects/my-dev-helper
chrome-host extension disable <ext_id>     # 只影响之后启动的实例
# config 命令：仅内置 system 扩展且声明 configFile 才可配置——当前内置扩展均未声明，暂无任何扩展可配置；
# 用户注册的扩展为 Direct Mode（直引源目录，不物化），不支持 configFile，configurable 恒为 false。
# 端点为未来内置可配置扩展预留，对现有任何扩展调用均 400 EXTENSION_CONFIG_INVALID（exit 7）
```

### login-profile 登录态生命周期

环境级登录态快照。**主路径 = 实例即登录源**：实例里人工登录 → 关闭实例 → 自动保存 → 该环境 `instance create` 自动克隆。`capture` 用于显式固化（`--from` 从指定已停止实例；0.3.0 起母本 `launch` 登录浏览器子系统已移除，breaking）。**无 `--from` 的传统 `capture` 是母本自我固化（不产生新登录态，兼容保留，不推荐）**：母本为空 / 从未保存过时返回 409 `SESSION_CAPTURE_FAILED`，不改任何状态——不会把空母本标成 ready。`capture` 仅在**覆盖已有快照**（snapshotVersion > 0）时要求确认，`reset` 总是确认（非 TTY 缺 `--yes` → exit 2）；快照操作进行中或遗留登录浏览器运行中返回 409 `PROFILE_IN_USE`（exit 5）。`capture --from` / `reset` 含 profile 文件复制与母本固化，可能耗时数十秒。

| 命令 | 说明 |
|---|---|
| `login-profile list` | 全部环境登录态（environmentName / status / snapshotVersion / instancesUsing） |
| `login-profile get <ENV_ID>` | 单环境登录态视图（status / snapshotVersion / instancesUsing / lastCapturedAt） |
| `login-profile capture <ENV_ID> [--from <INS_ID>] [--yes]` | 捕获登录态快照。`--from` 从指定**已停止实例**捕获（实例即登录源，推荐路径；复制实例 profile，大 IndexedDB 可达数十秒）。无 `--from` 为传统母本捕获：**母本自我固化，不产生新登录态**（兼容保留；母本为空 → 409 `SESSION_CAPTURE_FAILED`，exit 5），仅 snapshotVersion > 0 时确认 |
| `login-profile reset <ENV_ID> [--yes]` | 清空登录态快照（总是确认） |

### settings 全局设置

全局应用设置为单例资源（无 id 路由）。CLI 对取值**只透传不校验**：服务端是唯一校验源（position/color 白名单、start URL 须 http(s)），非法值 → 400 → exit 7。

| 命令 | 说明 |
|---|---|
| `settings get` | 查看全局设置（developerMode / envLabelPosition / defaultStartUrl / remoteAccessEnabled / remoteAccessSshTarget / remoteAccessToken / chromePath / upstreamProxy / instanceThemeColor / hostsStartupPolicy）。table 模式 `remoteAccessToken` 脱敏为 `***（已配置…）`；**`--json` 含令牌明文**（agent 配 SSH 隧道取值用） |
| `settings update [--developer-mode <BOOL>] [--env-label-position <POSITION>] [--start-url <URL>] [--chrome-path <PATH>] [--upstream-proxy <URL>] [--instance-theme-color <on\|off>] [--hosts-startup-policy <strict\|fallback-cache>]` | 部分更新：只更新传入的 flag（至少传一个）。`--upstream-proxy`：实例内未命中 hosts 的流量与 hosts 源拉取经该上游（`http://host[:port]` / `socks5://host[:port]`），命中 hosts 的永远直连映射 IP；空串 = 直连；保存即生效（非法 → 400 `UPSTREAM_PROXY_INVALID` exit 7）。`--instance-theme-color`：实例主题色开关（默认 `on`；`off` 时不追加强制主题参数/不写 theme prefs，Profile 名/头像/系统色标照旧），非法 → 400 exit 7。`--hosts-startup-policy`：远程 hosts 启动失败策略（默认 `strict` 失败即失败；`fallback-cache` 用实例规则快照降级），非法 → 400 exit 7。环境标签颜色已并入环境/实例身份色，不再有 `--env-label-color` flag（旧客户端传参由 clap 拒绝 exit 2）；旧数据库残留的 `env_label_color` 键不读不写、无害 |

### runtime 内核定位

内核 = 本机已安装的 **Google Chrome**（自动探测默认安装路径 + `which`；Settings `chromePath` 可指定）。`runtime install` 已移除（无需下载）。

| 命令 | 说明 |
|---|---|
| `runtime version` | 定位结果：found / version / path / source（`settings` = chromePath 指定，`detected` = 自动探测） |
| `runtime list` | 同数据源的列表渲染（兼容命令） |

未找到 Chrome 时 `instance create` 返回 `KERNEL_NOT_READY`（exit 5），`doctor` 的 kernel 项附排查建议。

### status / doctor 诊断

| 命令 | 说明 | 退出码 |
|---|---|---|
| `status` | 系统状态摘要：应用版本 / 内核 / 资源计数（environments、instances、running、extensions）/ `sameHost`（本机是否即应用所在主机：`true` 本地路径可直接用于 `page upload`；`false` 经隧道接入的远程 shell，上传路径须为主机路径、下载落主机；`null` 服务端过旧，按远程处理） | 0 / 错误码 |
| `doctor` | 全项诊断（五项，不短路）：database 完整性、内核就绪、目录可写、扩展注册表健康（status 按目录现状惰性刷新）、远程接入隧道。失败项附**建议动作**（suggestion） | 全过 → 0；存在失败项 → **1** |

```bash
$ chrome-host doctor
✓ database — SQLite 完整性校验通过（integrity_check: ok）
✓ kernel — Google Chrome 142.0.7444.60 就绪: /Applications/Google Chrome.app/Contents/MacOS/Google Chrome（来源：detected）
✓ directories — 2 个数据目录均存在且可写
✓ extensions — 共 1 个扩展注册，0 个状态非 ready
✓ remote_access — 未启用
No problems found.
```

扩展源目录被移走 / manifest 损坏时 `extensions` 项会如实报出（与 `extension list` 同口径，而不是只看注册表存储值）：

```bash
$ chrome-host doctor
...
✗ extensions — 共 1 个扩展注册，1 个状态非 ready
  suggestion: 运行 chrome-host extension list 查看状态异常的扩展
1 problem(s) found.
```

## AI Agent / CI 接入

CLI 从设计之初面向 Agent 与脚本。标准接入循环：

```bash
# 0. 探活：先判断服务可用性（exit 8 = 应用未运行）
chrome-host status --json >/dev/null 2>&1 || { echo "chrome-host 未运行"; exit 1; }

# 1. 找环境：按名取 id（--quiet 输出稳定可解析）
ENV_ID=$(chrome-host env list --json | jq -r '.[] | select(.name=="staging") | .id')

# 2. 创建实例并取 CDP（创建即启动；首次拉起 Chrome 稍慢）
INS_ID=$(chrome-host instance create "$ENV_ID" --quiet)
WS=$(chrome-host instance cdp "$INS_ID" --json | jq -r .webSocketUrl)

# 2.5（可选）需要登录态的环境：实例里人工登录后关闭实例即自动保存（first-login 默认策略），
#        之后该环境 create 的实例自动克隆登录态；无需任何 capture 命令
# chrome-host env session "$ENV_ID"   # 查看当前代/Cookie 数
# 快照过期需固化基准时：chrome-host login-profile capture "$ENV_ID" --from "$INS_ID" --yes   # 实例须已停止

# 3. 交给自动化（Playwright 连接 CDP）
playwright --browser "cdp://$WS" ...

# 4. 兜底清理（不管前序成败都执行；--yes 保证非交互）
chrome-host instance delete "$INS_ID" --yes || true
```

**编写脚本的规则**：

1. **依赖退出码，不解析人类文案**——这是 exit code 表存在的原因。
2. **危险操作必带 `--yes`**——CI/管道（非 TTY）缺 `--yes` 一律 exit 2，不会意外挂起等输入。
3. **`create` 不是幂等操作**——每次调用新增一个实例；重试逻辑需先 `instance list` / `get` 判重，或接受清理兜底。
4. **409 是状态冲突信号，不是错误**——`INSTANCE_ALREADY_RUNNING`（对运行中实例 start）、`INSTANCE_NOT_RUNNING`（对停止实例 open/stop）都应按状态机处理而非盲目重试。
5. **`instance create/start/restart` 无 30s 限制，客户端兜底 10 分钟**——首次拉起本机 Google Chrome 可能稍慢；超过 10 分钟的等待 CI 中请为这几条命令设置作业级超时，而非依赖 CLI 超时（CLI 超时会报 exit 8「应用不可达」，误导排障）。
6. **不要解析表格输出**——脚本一律 `--json`（结构稳定）或 `--quiet`（单列 id）。

## 安全边界

- Agent API 与 CDP 均只绑定 `127.0.0.1`，CLI 不提供任何改绑公网的参数。
- CLI 不接触、不输出任何会话数据（Cookie / LocalStorage / 密码）；也没有登录/凭证管理命令（认证由网站自身负责）。唯一例外：`settings get --json` 含远程访问令牌 `remoteAccessToken` 明文（agent 配 SSH 隧道取值的合法路径），table 模式脱敏——不要把 `--json` 输出贴进共享终端/日志。
- `--verbose` 的诊断行只含 method/path/耗时，**不含 query 与请求体**（URL query 可能携带敏感参数）。
- 扩展加载路径只能来自注册表；CLI/REST 均无"按任意路径加载扩展"的能力。

## 故障排查

| 现象 | exit | 处置 |
|---|---:|---|
| `无法连接 chrome-host Agent API` | 8 | 启动桌面应用（含托盘常驻）；或用 `CHROME_HOST_API_URL` 指向正确地址 |
| `非交互环境执行危险操作需要 --yes` | 2 | 脚本中补 `--yes`；交互终端中确认提示后输入 y |
| `系统扩展不可禁用/移除` | 6 | 内置扩展是应用功能的一部分，设计上锁定；如确需调整请用 GUI 意见反馈渠道 |
| `端口 xxx 已被占用，无法启动实例` | 5 | 该实例 CDP 端口被外部进程占用；释放端口或重启应用后重试 |
| `响应不是合法 JSON` / 响应格式异常 | 1 | 应用版本与 CLI 版本差异过大（如对旧版应用用 `status`）；升级应用后重试 |
| doctor 报内核未找到 Chrome（`KERNEL_NOT_READY`） | 1 | 安装 Google Chrome；非默认安装位置在 GUI 设置页 `chromePath` 填可执行文件路径（macOS 为 `.app` 内 `Contents/MacOS/Google Chrome`，不是 .app 目录本身），改后重启应用 |
| 页面点 `window.open` 入口后新标签页地址栏空白、原页弹「此网页无响应」、刷新极慢 | — | v0.9.1 及更早的已知问题：常驻 CDP 连接 autoAttach 触发 Chrome 158 对弹窗的启动暂停（机制见 AGENT-API.md「新 target 握手」）。升级到 v0.9.2+；临时绕过：`chrome-host page raw <ins> "Runtime.runIfWaitingForDebugger" '{}' --tab <新标签页 id>`，原页立即恢复 |

## 兼容性承诺

- **JSON 输出字段只增不删、不改名**（camelCase 稳定契约）。新增字段属于兼容变更；破坏性变更会伴随主版本升级并在本文件与 Release Notes 中公告。
- **已公告的形态修正（v0.8.x）**：`instance console/network --json` 与 `page dialogs/downloads --json` 的输出由「条目数组」改为「服务端完整响应对象」（含 `meta`/`cursor`/`capacity`/`targetId`）。此前数组形态与本文档「含 meta」的承诺及 SKILL 的 `jq .meta.dropped` 决策路径相悖，属兑现已承诺契约；脚本取条目请改用 `.entries[]` / `.downloads[]`。
- **Exit Code 表只增不改义**。预留的 4（Already Exists）已由 `EXTENSION_ALREADY_EXISTS` 启用（`*_ALREADY_EXISTS` 后缀规则）；9（Timeout）为预留契约值（原 `runtime install` 轮询超时启用，0.8.0 起该命令移除）。
- 服务端错误码新增时 CLI 同步映射表（有契约测试护栏）；未知错误码按兜底规则归类（未知 4xx → 7、未知 5xx → 1），不会出现未定义退出码。
- CLI 版本与桌面应用版本独立演进；接入方建议锁定 CLI 版本并跟进 Release Notes。
