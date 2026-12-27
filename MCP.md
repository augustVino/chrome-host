# chrome-host MCP 接入指南

> chrome-host 内嵌 **MCP（Model Context Protocol）over Streamable HTTP** server，随应用启动，与 REST API 同端口同进程。面向 AI 客户端（Claude / Cursor 等）：零 node 依赖，客户端只配一个 URL，无版本漂移。
>
> 工具与 REST API / CLI 业务语义完全一致（同一服务层），错误码同源。REST 参考见 [AGENT-API.md](AGENT-API.md)，命令行见 [CLI.md](CLI.md)。

## 目录

- [连接配置](#连接配置)
- [通用行为约定](#通用行为约定)
- [工具总览（79 个）](#工具总览-79-个)
- [内核](#内核)
- [环境](#环境)
- [实例](#实例)
- [标签页](#标签页)
- [页面控制](#页面控制)
- [登录态](#登录态)
- [扩展](#扩展)
- [代理套组](#代理套组)
- [典型编排闭环](#典型编排闭环)

---

## 连接配置

**端点**：`http://127.0.0.1:17890/mcp`（Streamable HTTP；应用未启动时不可达）

Claude Code：

```bash
claude mcp add --transport http chrome-host http://127.0.0.1:17890/mcp
```

Claude Desktop（`claude_desktop_config.json`）：

```json
{
  "mcpServers": {
    "chrome-host": {
      "type": "http",
      "url": "http://127.0.0.1:17890/mcp"
    }
  }
}
```

其他支持 Streamable HTTP 的 MCP 客户端（Cursor、Cline 等）同理：类型 HTTP、地址 `http://127.0.0.1:17890/mcp`。

远程接入（云桌面，经 SSH 隧道）：客户端需携带访问令牌——

```bash
claude mcp add --transport http --header "Authorization: Bearer <token>" chrome-host http://127.0.0.1:17890/mcp
```

> 握手后 server name = `chrome-host`，版本随应用包版本。协议细节（initialize/会话/SSE/版本协商）由 rmcp 官方 SDK 处理，客户端无需关心。

## 通用行为约定

1. **业务错误不是协议错误**：tool 调用返回 `isError: true` + 结构化 JSON，携带 REST 同源的三元组——AI 可据此自行决策重试或换路径：

```json
{ "error": { "code": "INSTANCE_ALREADY_RUNNING", "message": "...", "status": 409 } }
```

2. **字段 camelCase**，与 REST 完全一致（`auto_start` 例外：snake_case，兼容 `autoStart` 别名）；`id` 前缀约定：环境 `env_`、实例 `ins_`、扩展 `ext_`。
   **可选 `auto_start`**：全部 `page_*` 工具、`list_tabs` / `open_tab` / `navigate` 与诊断工具 `get_console` / `get_network` / `get_network_body` / `get_screenshot` / `get_har` / `get_metrics` 支持，默认 false；true 时先自动拉起 stopped 实例并等 CDP 就绪（starting 等待；失败返回 `INSTANCE_START_FAILED`），再执行原工具。其中六个诊断工具在实例就绪后还会再等**常驻诊断连接**就绪（上限 2s）：常驻 watcher 是实例进入 running 后异步拉起的，只等 CDP 就绪会让首个请求落在「刚启动」窗口；超时不新增错误，仍按各工具既有响应——`get_screenshot` → 409 `DIAGNOSTICS_UNAVAILABLE`、`get_network_body` → 404 `NETWORK_BODY_NOT_FOUND`（环内无数据）、其余 200 且 `meta.live:false`（结果为空，稍后重试）。
3. **时间戳**为 Unix epoch 毫秒。
4. **内核 = 本机 Google Chrome**（自动探测或 Settings `chromePath` 指定）——找不到时 `create_instance` 返回 `KERNEL_NOT_READY`，复杂任务可先调 `kernel_status` 预判。
5. 扩展库级 `enabled` 为「默认启用」（`set_extension_enabled`，仅影响未按实例配置的实例与新建实例）；实例级选择是唯一生效权威（`set_instance_extensions` 列入即生效，不受库默认启用影响）；两者与实例级选择均只影响**之后启动的实例**；实例创建非幂等（每次新增一个）。可选 `name` 在同环境内唯一——重名创建会得到 409，可先 `list_instances` 查名再建。
6. **MCP 不暴露 Settings**（`upstreamProxy` / `chromePath` 等）：改上游代理请走 REST `PUT /api/v1/settings`、CLI `settings update` 或 GUI。hosts 文本的修改也只有 REST `PATCH /environments/{id}` / CLI `env update`（`refresh_hosts` 只重拉不改文本）。MCP 亦不暴露会话级 Fetch 拦截（REST `page/intercept` / CLI `page intercept-set/get`）：需要 mock / block / setHeaders 走 REST 或 CLI。

## 工具总览（79 个）

| 分组 | 工具 |
|---|---|
| 内核（1） | `kernel_status` |
| 环境（7） | `list_environments` · `create_environment` · `delete_environment` · `set_keep_alive` · `stop_all_for_environment` · `refresh_hosts` · `activity` |
| 实例（13） | `create_instance` · `list_instances` · `get_instance` · `start_instance` · `stop_instance` · `restart_instance` · `delete_instance` · `get_cdp` · `create_cdp_session` · `get_instance_extensions` · `set_instance_extensions` · `set_instance_color` · `set_instance_proxy_set` |
| 常驻诊断（8） | `get_console` · `get_network` · `get_network_body` · `get_metrics` · `get_screenshot` · `get_har` · `get_proxy_stats` · `clear_proxy_logs` |
| 标签页（3） | `list_tabs` · `open_tab` · `navigate` |
| 页面控制（35） | `page_snap` · `page_click` · `page_fill` · `page_press` · `page_hover` · `page_scroll` · `page_drag` · `page_select` · `page_check` · `page_tap` · `page_wait` · `page_dialogs` · `page_eval` · `page_raw` · `page_html` · `page_clickxy` · `page_loadall` · `page_type` · `page_navigate` · `page_back` · `page_forward` · `page_reload` · `page_screenshot` · `page_pdf` · `page_diff` · `page_diff_shot` · `page_profiler_start` · `page_profiler_stop` · `page_record_start` · `page_record_stop` · `page_emulate` · `page_extract` · `page_download_wait` · `page_downloads` · `page_upload` |
| 登录态（2） | `login_profile`（action: get / capture / reset） · `session_status` |
| 扩展（7） | `list_extensions` · `get_extension` · `register_extension` · `set_extension_enabled` · `delete_extension` · `get_extension_config` · `set_extension_config` |
| 代理套组（3） | `list_proxy_sets` · `save_proxy_set` · `delete_proxy_set` |

## 内核

### `kernel_status`

查询浏览器内核状态（**无参数**）。

返回 `{ found, path, version, source }`（系统 Google Chrome 定位结果：`source` 为 `"settings"`（chromePath 指定）或 `"detected"`；未找到时各字段 `null/false`）。
`create_instance` 前置判断：`found: false` 时创建会返回 `KERNEL_NOT_READY`（未找到 Google Chrome 或 chromePath 失效；无下载流程）。

## 环境

| 工具 | 输入 | 说明 |
|---|---|---|
| `list_environments` | — | 全部环境（含运行中实例摘要 runningInstances/totalInstances） |
| `create_environment` | `name`；可选 `hostsSourceType`（`local`/`remote`，缺省按传了哪个字段推导：有 `hostsSourceUrl` → remote）、`hostsSourceUrl`（remote：返回 hosts 格式文本的 http(s) URL）、`hostsLocalText`（local：hosts 格式文本）、`color`（环境身份色 `g1`..`g8`，省略/null = 自动按 id 派生；非法值 → 400 `INVALID_REQUEST`）；hosts 两者都不传则不做 hosts 注入 | 创建环境。**创建即校验**：remote 源会拉一次、local 源解析一次，不合法拒绝（`HOSTS_SOURCE_INVALID` / `HOSTS_FETCH_FAILED` / `HOSTS_EMPTY`） |
| `delete_environment` | `environmentId` | 删除环境（有运行中实例 → 409，可先 `stop_all_for_environment`） |
| `set_keep_alive` | `environmentId`, `keepAlive: bool` | 实例意外退出自动重启（60s 窗口 3 次熔断） |
| `stop_all_for_environment` | `environmentId` | 停止环境全部运行中实例（删除环境前置操作），返回停止的 id 列表 |
| `refresh_hosts` | `environmentId` | 重拉 remote 源 hosts 并**热更新**该环境带代理的运行中实例（刷新页面即生效，无需重启；启动时无 hosts 的实例没有代理，不在 `updatedInstances` 内，需重启实例）；返回 `{environmentId, rules, updatedInstances, skippedInstances}`（`skippedInstances` = 启动时无 hosts、没有代理的运行中实例，新规则对它们不生效，需 `restart_instance`）。local 源 → 400 `HOSTS_SOURCE_INVALID`；拉取失败 → `HOSTS_FETCH_FAILED`，运行中实例保持旧规则 |
| `activity` | `environmentId`；可选 `limit`（默认 50，有效范围 1–200，超出被钳制） | 环境最近事件流（创建/启动/停止/hosts 解析/快照等审计记录） |

## 实例

| 工具 | 输入 | 说明 |
|---|---|---|
| `create_instance` | `environmentId`；可选 `name`（1-64 字符、非纯空白；同环境唯一，重名 → 409 `INSTANCE_NAME_CONFLICT`） | 创建并启动完全隔离的 Chrome 实例（独立 profile + hosts 注入 + 登录态克隆）。内核即本机 Google Chrome（首次拉起稍慢属正常）；出错先查 `kernel_status`。多任务并行时建议命名，便于按任务锚定（返回体与 list 均携带 name） |
| `list_instances` | `environmentId` | 环境下全部实例（name/状态/端口/pid） |
| `get_instance` | `instanceId` | 单实例详情（name/状态/pid/CDP 端口/profile 目录） |
| `get_instance_extensions` | `instanceId` | 实例级扩展选择视图：`{ instanceId, configured, extensionIds, extensions[] }`。`configured=false`（`extensionIds=null`）= 未按实例配置、沿用库默认启用（`enabled=true`）的用户扩展；`configured=true` 时仅 `extensionIds` 列入的生效（不受库级 `enabled` 影响）；`extensionIds=[]` = 明确不装任何用户扩展；`extensions[]` 每项含 id/name/version/type/enabled/status/configurable/selected/locked（`enabled` = 库默认启用状态；`selected` = 下一次启动是否生效；system 恒 selected+locked）。未知实例 → 404 |
| `set_instance_extensions` | `instanceId`；可选 `extensionIds`（字符串数组，列入即生效，含 `[]` = 明确不装任何用户扩展） | 设置实例级扩展选择（唯一生效权威）：列入的用户扩展即生效，**不受库级 `enabled`/默认启用影响**（库级禁用也可通过显式列入启用）；**省略或 `null` = 重置为未配置（沿用库默认启用的用户扩展）**。system 扩展锁定始终加载（id 可传入但恒生效）；未知 id → 400 `INVALID_REQUEST` 列出缺失 id；重复 id 去重保序。运行中实例不即时生效，下一次 `start_instance` / `restart_instance` 生效 |
| `set_instance_color` | `instanceId`；可选 `color`（`g1`..`g8` 覆盖色；省略或 `null` = 清空覆盖、继承环境身份色） | 设置实例覆盖色（用于同环境多实例并行区分；有效色优先级：实例覆盖色 > 环境色 > 环境 id 哈希，驱动该实例的 Chrome 主题色/头像/系统色标与页面角标）。非法值（含空串/未知 key）→ 400 `INVALID_REQUEST` 列出 `g1..g8`；实例不存在 → 404 `INSTANCE_NOT_FOUND`；运行中实例不即时生效，下一次 `start_instance` / `restart_instance` 生效 |
| `set_instance_proxy_set` | `instanceId`；可选 `proxySetId`（`ps_` 前缀套组 id；省略 / `null` / 空串 = 解绑） | 绑定 / 解绑实例的代理套组。套组不存在 → 404 `PROXY_SET_NOT_FOUND`；实例不存在 → 404 `INSTANCE_NOT_FOUND`。响应 `{instance, proxySetApplied}`：`instance` = 更新后的完整 Instance（含 `proxySetId`）；`proxySetApplied` 四态——`applied` = 带代理的运行中实例已热更新（明文 HTTP 的 maps + 套组级上游在代理层、HTTPS 的 maps 在页面层；新连接生效，在途连接不重连）；`https-only` = 实例运行中但未经代理（启动时无 hosts 且未绑定套组，Chrome 不带 `--proxy-server`），**HTTPS 映射已生效，明文 HTTP 映射与套组级上游需 `restart_instance`**；`needs-restart` = **本次不生效**（代理未运行且套组只有上游、或页面层下发失败），需 `restart_instance`；`not-running` = 未运行，下次 `start_instance` 生效。拿到 `https-only` / `needs-restart` 不要当作已全部生效 |
| `start_instance` | `instanceId` | 启动已停止实例（重复 start → 409 INSTANCE_ALREADY_RUNNING） |
| `stop_instance` | `instanceId` | 优雅终止 Chrome 进程 |
| `restart_instance` | `instanceId` | stop + start，hosts 重新拉取 |
| `delete_instance` | `instanceId` | 删除实例（运行中 → 409，须先停止） |
| `create_cdp_session` | `instanceId` | 发放 CDP 会话（远程/代理访问用，30 分钟有效）→ `{ sessionId, baseUrl, expiresAt }`。远程客户端以 baseUrl 代理访问 CDP（`/json/version` 与 `/devtools/*` WS，webSocketDebuggerUrl 已改写）；本地直连场景优先 `get_cdp` |
| `get_cdp` | `instanceId` | CDP endpoint（含 WebSocket URL，可直接连 Chrome DevTools Protocol 做页面自动化） |
| `get_console` | `instanceId`；可选 `auto_start`（默认 false）、`level`、`tab`、`limit` | 常驻 console 环（500 条，进程内态重启即清）：console API + 未捕获异常/unhandledrejection（`source: "exception"`）+ 页面日志。`tab` 只匹配该 target 自身（跨域 iframe/OOPIF 是独立子 target，需不带 tab 全量查）；响应 meta 带证据边界（dropped/capacity/since/live）；`auto_start=true` 时先等常驻诊断连接就绪（≤2s），超时仍 200 且 `meta.live:false` |
| `get_network` | `instanceId`；可选 `auto_start`（默认 false）、`failedOnly`、`tab`、`limit` | 常驻请求环（1000 条，完成/失败时入环，进行中不可见——meta `scope:"completed"`；`tab` 边界同 get_console）。条目含 `remoteAddress`（`ip:port`，来自 CDP responseReceived 的 remoteIPAddress/remotePort，缺失为 null，不编造）。完整时序用 `get_har`；`auto_start=true` 时先等常驻诊断连接就绪（≤2s），超时仍 200 且 `meta.live:false` |
| `get_network_body` | `instanceId`, `requestId`；可选 `auto_start`（默认 false）、`offset`、`limit` | 分页读响应体（脱敏后；UTF-16 单位计量不劈代理对，limit 缺省 8192/上限 65536，truncated=true 时 offset+=returned 续读）。仅 bodyState available/partial 可读：404 = requestId 不在环（进程内态重启即清）；409 = 状态不可读（message 携带 bodyState/bodyReason，如 mime/timeout/no-data/not-text/not-finished/redact-failed/evicted）；`auto_start=true` 时先等常驻诊断连接就绪（≤2s），超时 → 404（环内无数据） |
| `get_screenshot` | `instanceId`；可选 `auto_start`（默认 false） | 当前页面 png 截图（base64，复用常驻连接；已停止/错误/未就绪/无 http 页/后台页 5s 未渲染超时 → 409）；`auto_start=true` 时先等常驻诊断连接就绪（≤2s），超时 → 409 |
| `get_proxy_stats` | `instanceId`；可选 `limit`（缺省 200，范围 1–1000，超出被钳制）、`kind`（逗号分隔 `hosts`/`local-map`/`remote-map`/`upstream`/`direct`/`error` 子集，如 `hosts,error`） | 实例本地代理的归因观测：`{instanceId, running, proxyPort, hostsHits[], logs[], meta}`。`hostsHits` 每项 `{host, configuredIp, lastPeerAddr, hits, lastHitAt}`（仅命中 hosts 映射 IP 的成功转发计数）；`logs` 每项 `{ts, kind, method, host, url, status, durationMs, upstream, error}`（`kind` 为 `hosts`/`local-map`/`remote-map`/`upstream`/`direct`/`error`；（`local-map` = 命中代理套组本地目录映射由本机文件响应；`remote-map` = 命中套组远程 URL 改写）；`url` 只保留 `scheme://host[:port]/path`，去掉 query/fragment 防令牌泄漏；CONNECT 的 url 为 `https://host:port`、status 为 null）；`kind` 过滤在取尾部 `limit` 前应用（`hostsHits` 与 `meta` 仍反映全局；未知 kind → 400 `INVALID_REQUEST`）；`meta` 为证据边界 `{dropped, capacity, persisted, persistedLines, persistedFailedLines, truncatedLines}`（环容量 2000 / 落盘文件裁剪上限 10000 行）；`persistedFailedLines` = 累计落盘失败行数，非零即文件比内存环缺行、落盘证据不完整（`persistedLines` 只计成功写入的行；清日志归零；回读路径拿不到进程内计数，恒为 0；`persisted` 仍只表示是否配置了落盘）。实例存在但代理未运行 → `running: false` + 从落盘 JSONL 回读尾部（`hostsHits` 为空、`dropped` 0、`persistedLines` 为文件总行数、`logs` 时间正序且跳过损坏行；文件不存在为空，不报错）；实例不存在 → 404 `INSTANCE_NOT_FOUND` |
| `clear_proxy_logs` | `instanceId` | 清空实例的代理归因日志（内存环 + 落盘 JSONL 文件，`dropped`/`persistedLines`/`persistedFailedLines`/`truncatedLines` 归零）；返回 `{ok: true}`。实例不存在 → 404 `INSTANCE_NOT_FOUND`；实例未运行但有残留日志文件时同样清空 |
| `get_har` | `instanceId`；可选 `auto_start`（默认 false） | 请求环生成 HAR 1.2 文档（`_targetUrl` 标注归属页面；未采集字段按规范占位，语义见顶层 `_meta.uncollected`）；`auto_start=true` 时先等常驻诊断连接就绪（≤2s），超时仍 200 且 `_meta.live:false` |
| `get_metrics` | `instanceId`；可选 `auto_start`（默认 false）、`tab`（targetId） | 绘制/导航里程碑水位（`FirstContentfulPaint`/`LargestContentfulPaint`/`DomContentLoadedEventEnd`/`LoadEventEnd`，整数 ms，相对导航起点，未发生的键不出现；查询时经页内 Performance API 现查），按标签页分组返回 `tabs[]`（每项 `targetId/targetUrl/metrics`）；多页面全部返回，不臆造当前页。无 page 会话 → `tabs: []`；读取失败的会话数以 `meta.unreadable` 标注；已停止/错误 → 409 `DIAGNOSTICS_UNAVAILABLE`；`auto_start=true` 时先等常驻诊断连接就绪（≤2s），超时仍 200、`tabs: []` 且 `meta.live:false` |

## 标签页

| 工具 | 输入 | 说明 |
|---|---|---|
| `list_tabs` | `instanceId` | 全部页面标签（id/url/title，仅 page 类型；title 带 `[环境名 #N] ` 环境前缀，按标题匹配用 contains） |
| `open_tab` | `instanceId`, `url`（须含协议） | 新开标签页并导航 |
| `navigate` | `instanceId`, `tabId`, `url` | 导航既有标签页（new+close 组合近似：丢失旧页历史；**推荐改用 `page_navigate`**——同 tab 内导航保留历史，本工具保留给兼容） |

> MCP 读页面内容优先 `page_snap`（AX 文本树 + @eN 引用）；页内求值/读 HTML
> 已内建为 `page_eval` / `page_html`（实例级常驻连接，无需自建 WS）；需要完全
> 自由的 CDP 会话（Network 域等）时走 `get_cdp` 拿 WebSocket URL 由客户端连接，
> 或结合 `list_tabs` 的 title/url 做轻量判断。

## 页面控制

实例级常驻连接上的页面操作面（与 CLI `page` 命令族、REST `/instances/{id}/page/*`
同源）。操作循环：`page_snap` 拿 @eN 引用 → `page_click`/`page_fill`/`page_press`
用引用操作 → 页面变化后重新 `page_snap`。引用是 durable 的（v0.7+）：SPA 同文档
局部刷新后旧 @eN 仍可用；收到 409 `PAGE_REF_STALE`（节点死亡且恢复无果）时重
snap，而非对旧引用重试。**跨域 iframe（OOPIF）**：snap 的 Iframe 节点行下内嵌
iframe 内可交互元素（@eN 跨 frame 连续编号），click 走坐标投影、fill/press 走
帧会话——帧内 @eN 直接可用；单帧导航/移除只失效该帧内引用（主 frame 引用
不受影响）；CSS 选择器仍只查主 frame；帧内 hover 标记不适用（迭代边界）。
对话框（alert/confirm/prompt/beforeunload）自动
accept，命令期间新弹的附在成功响应 `dialogs_seen`，历史查 `page_dialogs`。
`page_eval`/`page_html`/`page_clickxy`/`page_loadall`/`page_type` 为兜底
五件：eval 是高权限原语（可执行任意 JS——仅在 page 原语不够用时使用）；跨域 iframe（OOPIF）内元素已支持：snap 在 Iframe 节点行下内嵌帧内容、@eN 跨 frame 连续编号，click/fill/press 对帧内 @eN 直接可用（kit 解析链帧会话路由）；CSS 选择器仍只查主 frame，帧内坐标级兜底仍可用（`page_clickxy` 点入获得焦点 → `page_type` 输入）。
`page_navigate`/`page_back`/`page_forward`/`page_reload` 为导航四件套：同一
标签的 page session 内导航/历史回退/重载，**保留历史**（实例级 `navigate` 的
new+close 组合近似会丢历史）；等待 load 至多 25s，未证实 → 响应 `loaded:false`
（已开始而非失败，用 `page_snap`/`page_wait` 观察）。若导航触发的是下载而非
页面加载，页面不会 load——`loaded:false` 且下载在后台进行，改用
`page_download_wait`。SPA 路由切换（pushState）
不触发 load，同文档历史条目以历史索引 + readyState 为完成信号。

| 工具 | 输入 | 说明 |
|---|---|---|
| `page_snap` | `instanceId`；可选 `tab`、`compact`、`interactive`、`depth`、`urls`、`selector` | AX 树快照（v0.7+ kit 管线）：上游风格文本树（`- button "Buy" @e1`）+ `refs_count` + `generation` + `removedRefs`（有旧引用消失时）+ `cursorScan`（ok / skipped=任一帧（含跨域 iframe）元素 >20000 时 cursor 扫描整段跳过，连带不提升隐藏 input 的 label）+ `hintsTruncated`（hint 节点 >200 被截断时）+ hover 感知（行尾 `[hover]` = hover 触发器 / `[hover-reveal]` = hover 后才变化；meta `hoverScan`：ok/truncated(预算截断 32 表/2MiB/256 规则)/skipped(无 hover 规则)/error）；`-d/-i/-c/selector` 只影响输出、不降低采集成本，`selector` 只裁剪渲染输出（@eN 表仍为全树）；跨域 iframe 内容内嵌在 Iframe 节点行下 |
| `page_click` | `instanceId`, `target`；可选 `double`, `right`, `tab` | 原生输入点击（v0.7+ kit 内核：settle + 可见/启用/遮挡校验全开 + 对话框竞速）；target 支持 @eN 引用（durable：同文档更新仍可用，报 409 `PAGE_REF_STALE` 时重 snap）与 CSS 选择器；double=true 双击、right=true 右键 |
| `page_fill` | `instanceId`, `target`, `value`；可选 `tab` | 聚焦→清空→输入→回读校验；空 value = 仅清空 |
| `page_press` | `instanceId`, `key`；可选 `target`, `tab` | 键盘事件（keyDown+keyUp，可打印键带 text；F1-F12 带正确 keyCode（页面 JS 可识别；浏览器级快捷键如 F5 刷新不被 CDP 合成键触发，用 page_reload），多字节单字符可输入；组合键如 Control+A）；target 先聚焦；未知键名 → 400 PAGE_KEY_UNKNOWN |
| `page_hover` | `instanceId`, `target`；可选 `tab` | 悬停（mouseMoved 到元素中心）：菜单类页面展开 hover 菜单，展开后重 `page_snap` 拿新引用；目标不可见/disabled → 422 PAGE_ELEMENT_NOT_VISIBLE / PAGE_ELEMENT_DISABLED；被遮挡 → 409 PAGE_ELEMENT_BLOCKED |
| `page_scroll` | `instanceId`, `dx`, `dy`；可选 `target`, `tab` | 滚动：有 target（@eN/选择器）滚该元素，省略滚整页；dx/dy 单位 CSS 像素可负 |
| `page_drag` | `instanceId`, `from`, `to`；可选 `tab` | 拖拽（滑块/排序/拖放）：人类化弧线轨迹；两端点须同帧（跨帧 → 422 `PAGE_DRAG_CROSS_FRAME`） |
| `page_select` | `instanceId`, `target`, `value`；可选 `tab` | 下拉选择：value 按 option 的 value 或可见文本任一匹配；原生 `<select>` 与 role=combobox/listbox 组件；未命中 → 422 `PAGE_SELECT_NO_OPTION`（message 列可用项）；多候选 → 409 `PAGE_SELECT_AMBIGUOUS` |
| `page_check` | `instanceId`, `target`；可选 `uncheck`, `tab` | 勾选复选框/单选钮（uncheck=true 取消）；已处于目标态 no-op 成功（结果串明示 already）；目标不可指针点击（display:none 的原生 input）时走 DOM click 回退（结果串明示 via DOM click）；disabled 目标 → 422 PAGE_ELEMENT_DISABLED |
| `page_tap` | `instanceId`, `target`；可选 `tab` | 触摸轻点（touchStart/touchEnd）：移动端仿真页只响应 touch 事件的控件用它替代 click；目标不可见/disabled → 422 PAGE_ELEMENT_NOT_VISIBLE / PAGE_ELEMENT_DISABLED；被遮挡 → 409 PAGE_ELEMENT_BLOCKED |
| `page_wait` | `instanceId`, `selector`；可选 `state`, `timeout`, `tab` | 轮询等待（250ms）；timeout 如 `"10s"`（裸数字 = ms），缺省 10s；选择器语法非法 → 立即 400 INVALID_REQUEST（不轮询到超时）；超时 → 409 PAGE_WAIT_TIMEOUT |
| `page_dialogs` | `instanceId`；可选 `tab`, `since` | 已自动应答的对话框日志（cursor + entries；since 游标增量拉取，缓冲 32 条） |
| `page_eval` | `instanceId`, `expression`；可选 `tab` | ⚠ 高权限：任意 JS 求值，仅在 page 原语不够用时用；普通对象/数组 = pretty JSON 字符串；BigInt/NaN/Infinity/-0 → 原样（`10n`/`NaN`）；`Symbol` 等 Chrome 拒绝按值返回的值 → `CDP_COMMAND_FAILED`（message 为 CDP 原文）；DOM 节点 / Map / Set / Date / RegExp / Promise 等宿主对象 Chrome 以 `{}` 返回（与空对象不可区分——已知边界，需要时取其可序列化字段）；`[unserializable type/subtype: description]` 标记仅当 Chrome 提供 subtype/description 时出现；页面抛错 → 500 `PAGE_EVAL_FAILED`（message 为异常描述） |
| `page_raw` | `instanceId`, `method`；可选 `params`（对象，缺省 {}）、`tab`、`browser`（bool，true = browser 级） | 任意 CDP 命令透传（⚠ 最高权限逃生舱）：返回 CDP 原始 result。browser=true 不依赖 tab（tab 可省或不存在也不报错，响应 targetId 为 null）；CDP 拒绝/透传失败 → 500 `PAGE_RAW_FAILED`（message 附方法名与原文）。仅 page 原语不够用时使用 |
| `page_html` | `instanceId`；可选 `selector`, `tab` | 读 outerHTML（selector 缺省 = 整文档；未命中 → 404）；大页面响应很大，优先 snap 定位后缩小范围 |
| `page_clickxy` | `instanceId`, `x`, `y`；可选 `tab` | 视口坐标点击（CSS 像素；无定位/遮挡校验，坐标即意图）；跨域 iframe 元素兜底 |
| `page_loadall` | `instanceId`, `selector`；可选 `interval`, `maxClicks`, `tab` | 循环点击直到消失（interval 缺省 `"1500ms"`，maxClicks 缺省 200）；达上限仍未消失时结果明示 still present |
| `page_type` | `instanceId`, `text`；可选 `tab` | 向当前焦点元素直接输入（整段一次 insertText，不逐字符往返；`\n`/`\r`/`\t` 走真按键事件 Enter/Tab；无定位无校验）；跨域 iframe 内坐标级兜底（@eN 已支持帧直达，selector 不可达帧内时先 `page_clickxy` 点入）；空文本 → 400 |
| `page_navigate` | `instanceId`, `url`；可选 `tab` | 页内导航（同一 tab 的 page session 上 Page.navigate，保留历史——区别于实例级 `navigate` 的 new+close 组合近似）：等待 load 事件至多 25s，窗口内未见 → `loaded:false`（导航已开始而非失败，用 page_snap/wait 观察）；若导航触发的是下载而非页面加载，页面不会 load——`loaded:false` 且下载在后台进行，改用 `page_download_wait`；同文档导航（#fragment）不触发 load，立即 `loaded:true`；导航失败（net::ERR_*）→ 500 `PAGE_NAV_FAILED`；URL 非法 → 400 |
| `page_back` | `instanceId`；可选 `tab` | 导航历史后退一步：已在最早条目 → 409 `PAGE_NAV_NO_HISTORY`。新文档条目等 load 事件；同文档（SPA pushState）条目以历史索引提交 + readyState 为完成信号 |
| `page_forward` | `instanceId`；可选 `tab` | 导航历史前进一步：已在最新条目 → 409 `PAGE_NAV_NO_HISTORY`。完成信号双轨同 `page_back` |
| `page_reload` | `instanceId`；可选 `ignoreCache`、`tab` | 重载当前页（Page.reload）：ignoreCache=true 跳过缓存；等待 load 事件至多 25s，窗口内未见 → `loaded:false`（重载已开始而非失败，用 page_snap/wait 观察） |
| `page_screenshot` | `instanceId`；可选 `target`、`full`、`tab` | png 截图三形态：target 省略 = 当前视口整幅；target 为 @eN 引用或 CSS 选择器时截该元素（不滚动页面，clip 文档坐标 + captureBeyondViewport）；full=true 截发起时刻的整文档（懒加载/虚拟列表未加载内容不在图——响应 documentHeight 供判断；单边超 16384 设备像素 ÷ DPR **截断**并标 `truncated`）。响应 data 为 base64 png；未命中 → 404 `PAGE_ELEMENT_NOT_FOUND`，full 与 target 同给 → 400；**元素区域超光栅面上限（超高长表格）→ 422 `PAGE_SCREENSHOT_TOO_LARGE`**（元素路径不截断、诚实报错；全页路径超限是截断 + `truncated`，语义不同——缩小选择器范围或改用 full） |
| `page_pdf` | `instanceId`；可选 `landscape`、`printBackground`、`paperWidth`、`paperHeight`、`tab` | 整页 PDF（Page.printToPDF）：landscape 缺省纵向、printBackground 缺省 true、纸张缺省 Letter 8.5×11 英寸（paperWidth/paperHeight 可调，如 A4 = 8.27×11.69）。响应 data 为 base64 pdf |
| `page_download_wait` | `instanceId`；可选 `timeoutMs`（缺省 30000）、`tab` | 等待**下一次**下载完成（命令式：先调本工具再另行 `page_click` 触发；等待期不阻塞其他命令；只接收归属该 tab 的下载终态——按 frameId 归属，归属未知时不过滤）。返回 filePath/fileName/bytes（落盘在实例 profile 的 downloads/；filePath 优先取 Chrome 真实落盘路径，重名时含 ` (1)`）；失败/取消 → 500 PAGE_DOWNLOAD_FAILED；超时 → 409 PAGE_DOWNLOAD_TIMEOUT |
| `page_downloads` | `instanceId`；可选 `tab` | 下载终态记录环（最近 20 条，含已消费——matched 区分；按 tab 归属过滤，只列归属该 tab 或归属未知的条目；并发下载未被等待者拿走的在此可查） |
| `page_upload` | `instanceId`, `target`, `filePath`；可选 `tab` | 主机文件设入 input[type=file]（触发原生 change；React 受控表单同常收到）。filePath 绝对路径且拒符号链接（422，macOS /tmp 类软链拒绝）、不存在 → 404、超 100MB → 422；非 file input → 422 PAGE_TARGET_NOT_FILE_INPUT |
| `page_extract` | `instanceId`；可选 `target`（@eN / CSS，缺省 = 最大表格自动发现）、`tab` | 表格 → 结构化 JSON：columns（name/path/source）/rows（null = 被合并覆盖，"" = 真实空单元格）/meta（spans 锚点）/coverage（datasetComplete 只有 unknown/incomplete，永不装作取全）。非表格目标 → 422 PAGE_EXTRACT_NOT_A_TABLE |
| `page_diff` | `instanceId`；可选 `tab`、`selector`、`compact`、`depth`、`baseline` | 快照文本 diff：当前 snap（与 page_snap 同管线，@eN 正常演进）↔ 基线的行级 unified diff。无 baseline = 与该 tab 上次 diff 的快照（滚动基线）比较并更新之；有 = 只比较不更新。响应 `{changed, added[], removed[], counts, diff, baselineCleared?}`；@eN 记号不剥（记号漂移即真实变化）；首次无基线 = 全部 added；快照超 2MiB 不入基线并标 baselineCleared |
| `page_diff_shot` | `instanceId`, `baseline`（base64 png，必填）；可选 `tab`、`full` | 像素 diff：基线 png ↔ 当前截图（full=true 全页，缺省视口；与 page_screenshot 同管线）。响应 `{differing, ratio（差异像素百分比）, image?（差异图 base64：红标 + 灰阶，仅 differing）, dimensionMismatch?（尺寸不一致，此时 ratio=100）}`；颜色距离阈值 0.1（容忍抗锯齿噪声） |
| `page_profiler_start` | `instanceId`；可选 `tab`、`categories`（数组） | 启动性能采样（Chrome tracing ReportEvents + 采样；常驻不占实例串行锁，采样期间其他 page 命令正常）。categories 缺省 = 全家桶（devtools.timeline/v8/blink 等）。同一实例同时只允许一个：重复 → 409 PAGE_PROFILER_ALREADY_ACTIVE；**与录屏互斥**：录制进行中 → 409 PAGE_RECORD_ALREADY_ACTIVE（screencast 帧流会让 trace 收集溢出） |
| `page_profiler_stop` | `instanceId`；可选 `out`（app 主机落盘路径，缺省 <实例id>-trace.json） | 停止采样并落盘（按 start 锚点路由，无需 tab）。事件收集至多 30s → traceEvents JSON。响应 `{result, path, eventCount, warning?, lagged?}`——`warning`（事件超 50 万上限丢弃）/ `lagged`（事件总线溢出跳过条数）任一存在即 trace 残缺；无运行中 → 409 PAGE_PROFILER_NOT_RUNNING；收集超时 → 504 PAGE_TOOL_TIMEOUT 可重试（tracing 仍 active）；事件流溢出吞掉完成信号 → 504 PAGE_PROFILER_INCOMPLETE（本地状态已终结，重新 start 即可） |
| `page_record_start` | `instanceId`, `file`（app 主机路径，必填）；可选 `fps`（1-60，缺省 30）、`cursor`、`tab` | 启动页录屏（screencast 帧流 → ffmpeg 编码；常驻不占实例串行锁，录制期间其他 page 命令正常）。file 扩展名定容器（.webm/.mp4/.mov…，无扩展名 → 400）；cursor=true 合成光标（页内覆盖层动画 + click/drag/clickxy 输入采样帧间插值；大视口/高 DPR 下 CPU 不足会报 encoder lag 失败——降 fps / 缩视口 / 关 cursor）；重复 → 409 PAGE_RECORD_ALREADY_ACTIVE（启动中调 stop 同码「录制正在启动」）；**与 profiler 互斥**：采样进行中 → 409 PAGE_PROFILER_ALREADY_ACTIVE；无 ffmpeg → 422 PAGE_RECORD_NO_FFMPEG（message 带安装提示与已搜索路径） |
| `page_record_stop` | `instanceId`；可选 `status` | 停止录屏并结算产物（按 start 锚点路由，无需 tab；编码收尾可能数秒）。响应 `{result, path, frames, capturedFrames, fps}`；status=true 附 kit 完整终态（capture 模式/设备缩放）；无运行中 → 409 PAGE_RECORD_NOT_RUNNING（含连接重建/锚点 tab 关闭致废弃，message 披露） |
| `page_emulate` | `instanceId`；可选 `preset`、`viewport`（`{width, height}`）、`userAgent`、`mobile`、`touch`、`off`、`tab` | 设备仿真：preset（iphone-14/iphone-se/pixel-7/galaxy-s23/ipad-air/desktop-1080p，自带真实 UA 与 mobile/touch；未知 → 422 `PAGE_EMULATE_UNKNOWN_PRESET`）或 viewport+可选 userAgent/mobile/touch；off=true 恢复。只作用于该 tab 的 page session；同一 tab 重复 emulate = 覆盖（未给字段恢复默认）；连接重建/实例重启自然清除；仿真后 viewport 截图尺寸随之变化，page_pdf 输出也按仿真视口排页 |

`tab` = targetId 或唯一前缀（`list_tabs` 获得）；省略 = 唯一页面标签自动选中，
多标签 409 并在 message 列出全部 targetId。错误处置看 code 分支：`PAGE_REF_STALE`/
`PAGE_REF_NOT_FOUND` 重 snap；`PAGE_ELEMENT_BLOCKED` 先处理遮挡；
`PAGE_FILL_VALUE_MISMATCH` 写入可能已部分生效，先观察再决定；
`PAGE_DISPATCH_FAILED` 附 effect_state（none 可重试 / unknown 禁盲目重试
——kit click/drag 链一律 conservative unknown）；`PAGE_RAW_FAILED` 是 raw
透传被 Chrome 拒绝/发送失败（500，原文透传，无 effect_state）；`PAGE_SELECT_NO_OPTION`
检查选项值/文本拼写（message 列出可用项）；`PAGE_DRAG_CROSS_FRAME` 两端
点改同帧目标。

## 登录态

### `login_profile`

输入：`environmentId` + `action`（三选一）。环境登录态生命周期管理：

| action | 行为 | 前置/错误 |
|---|---|---|
| `get` | 查状态/快照版本/实例引用数 | — |
| `capture` | 显式固化快照（主路径「实例里登录→关闭→自动保存」无需 capture；可选 `fromInstanceId` 从已停止实例捕获）。**缺省（无 `fromInstanceId`）= 传统母本自我固化，不产生新登录态**（兼容保留，不推荐） | 快照操作进行中或遗留浏览器运行中 → 409 PROFILE_IN_USE；无 `fromInstanceId` 且母本为空 / 从未保存过 → 409 SESSION_CAPTURE_FAILED（不改任何状态）；带 `fromInstanceId` 时实例无导出 / 导出为空 → 409 SESSION_CAPTURE_FAILED |
| `reset` | 清空快照回到 not_configured（先清文件层再清保险库；失败时报错且保险库不会被半清） | 快照操作进行中或遗留浏览器运行中 → 409 PROFILE_IN_USE |

> 母本 `launch` 登录浏览器 action 已于 0.3.0 移除（breaking；登录主路径 = 实例即登录源）。

典型闭环：`create_instance` →（实例里人工登录）→ 关闭实例（自动保存）→ 新 `create_instance` 即带登录态；需要固化基准时 `capture(fromInstanceId)`。

### `session_status`

输入：`environmentId`。查环境会话身份层：当前策略（off / first-login / always）、当前代、
来源实例、Cookie 数、历史代列表（回滚观测面）。

## 扩展

| 工具 | 输入 | 说明 |
|---|---|---|
| `list_extensions` | — | 已注册扩展（status: ready/missing/invalid；type: system=内置锁定 / user=用户注册） |
| `get_extension` | `extensionId` | manifest 元数据详情 |
| `register_extension` | `path`（**绝对路径**，须含合法 manifest.json） | 注册用户扩展（注册后默认启用）；安全边界：只接受显式注册，无按任意路径加载。内置目录 → 400 INVALID_REQUEST；同目录已注册（含已禁用行）→ 409 `EXTENSION_ALREADY_EXISTS` |
| `set_extension_enabled` | `extensionId`, `enabled: bool` | 设置库级**默认启用**/禁用（仅影响未按实例配置的实例与新建实例；实例显式选择列入仍生效；system → 403 EXTENSION_SYSTEM_LOCKED；只影响之后启动的实例） |
| `delete_extension` | `extensionId` | 移除注册项（不删源文件；system → 403） |
| `get_extension_config` | `extensionId`；可选 `environmentId` | 读运行时配置（未配置 → `config: null`；省略 `environmentId` = 全局默认；未知 environmentId → 404）。仅 `configurable: true` 的扩展可读（见下） |
| `set_extension_config` | `extensionId`, `config`（JSON 对象）；可选 `environmentId` | 写运行时配置（整体覆盖，对新启动实例生效）。仅内置 system 扩展且声明 `configFile` 才可配置——**当前内置扩展均未声明，暂无任何扩展可配置**；用户注册的扩展为 Direct Mode，`configurable` 恒为 `false`。非法 → 400 `EXTENSION_CONFIG_INVALID`（含对不可配置扩展调用） |

## 代理套组

套组 = 一组「本地目录映射 / 远程 URL 改写 / 套组级上游」规则，**按实例绑定**（一个实例至多一个套组），
保存即对绑定的运行中实例热更新。与 REST `/proxy-sets`、CLI `proxy-set` 同源。

**求值顺序**（对外契约）：`hosts 命中 > localMap > remoteMap > 套组 upstream > 全局 upstreamProxy > 直连`。
hosts 永远优先于映射；remoteMap 改写后的目标 host 仍会查 hosts，但不再匹配 map（防环）。

**HTTP 与 HTTPS 的执行层**：明文 HTTP 的 localMap / remoteMap 在代理层完成；HTTPS 走 CONNECT 隧道、代理看不到 path，
由页面层 CDP Fetch 完成（与代理层同一份匹配语义）。页面层只覆盖 page / iframe 会话：**service worker / worker 发起的
请求不经映射**，WebSocket 不可映射；新开的 tab / 启动页 / 恢复的会话标签的**首个 document 请求**早于页面层武装、
不经映射（同 tab 的后续导航与子资源正常——要首个导航就命中，先开 tab、等页面层武装后再 `page navigate`）；实例未运行 /
页面层下发失败只记 Activity warn `proxy-set-cdp-failed`，不影响代理层已生效的 HTTP 映射。套组级 upstream 对
HTTP 与 HTTPS 都生效（只在代理层）。

| 工具 | 输入 | 说明 |
|---|---|---|
| `list_proxy_sets` | — | 全部套组（`[{id, name, localMaps[], remoteMaps[], upstream, createdAt, updatedAt}]`）。规则以规范形态回显（含 `enabled:false` 的条目） |
| `save_proxy_set` | `name`；可选 `id`（省略 = 新建，有 = 整组替换且未给字段清空）、`localMaps`（数组）、`remoteMaps`（数组）、`upstream` | 保存。localMaps 每项 `{protocol?, host, path?, localDir, enabled?, caseSensitive?}`（`protocol` 空 = http/https 都匹配；`path` 尾部 `*` = 前缀通配、**最长前缀优先**、空 = `/*`；`host` 不支持通配；`localDir` 须 app 主机绝对路径，可为单文件；目录请求自动取 `index.html`）；remoteMaps 每项 `{protocol?, host, path?, targetProtocol?, targetHost, targetPath?, caseSensitive?}`（保留请求 query；`targetPath` 尾部 `*` 处替换请求余量；`targetProtocol` 空 → https）。两类都兼容 `{match, targetDir}` / `{match, target}`（含 `$1`）glob 形态输入，落库一律规范成结构化。`upstream` 为 `{enabled?, scheme: http\|socks5, host, port?}` 或 `"scheme://host[:port]"`；启用时覆盖全局，`enabled:false` / 省略 = 跟随全局。错误：规则非法 → 400 `INVALID_REQUEST`（message 列字段）；upstream 非法 → 400 `UPSTREAM_PROXY_INVALID`；重名 → 409 `PROXY_SET_NAME_CONFLICT`；带 id 但不存在 → 404 `PROXY_SET_NOT_FOUND`。响应 `{set, appliedTo, httpsOnly, needsRestart}`：`appliedTo` = 全部生效的运行中实例 id（代理在跑，两层都已推）；`httpsOnly` = 运行中但未经代理的实例 id（Chrome 不带 `--proxy-server`）：HTTPS 映射已生效、明文 HTTP 映射与套组 upstream 需 `restart_instance` 才生效；`needsRestart` = 本次不生效、需 `restart_instance` 的实例 id；三者互斥 |
| `delete_proxy_set` | `proxySetId` | 删除。仍被实例绑定 → 409 `PROXY_SET_IN_USE`（message 列出实例 id，先 `set_instance_proxy_set` 解绑）；不存在 → 404 `PROXY_SET_NOT_FOUND`。返回 `{deleted: true, id}` |
| `set_instance_proxy_set` | `instanceId`；可选 `proxySetId` | 绑定 / 解绑（见上「实例」表）。响应 `{instance, proxySetApplied}`：`applied` 已热更新 / `https-only` HTTPS 已生效、明文 HTTP 需 `restart_instance` / `needs-restart` 需 `restart_instance` / `not-running` 下次 `start_instance` 生效 |

典型闭环：`save_proxy_set(name="离线包", localMaps=[{protocol:"http", host:"example.com", path:"/app/*", localDir:"/abs/dist"}])` →
`set_instance_proxy_set(instanceId, proxySetId)` → 在实例里打开 `http://example.com/app/index.html` →
`get_proxy_stats(kind="local-map")` 看到 `status: 200` 的归因条目。排查「没走本地文件」先看 kind：
`hosts` = 被 hosts 规则截胡（契约内优先级），`direct`/`upstream` = 没命中（检查 host/path 拼写与协议）。

## 典型编排闭环

应用内嵌的 server instructions 已向 AI 声明标准路径：

```text
1. kernel_status                       # 预判内核（未找到 Google Chrome 则提示安装/指定 chromePath）
2. list_environments                   # 选定/确认环境（没有则 create_environment）
3. create_instance                     # 创建并启动（返回 cdpPort 与完整实例）
4. open_tab → list_tabs                # 打开目标页 → 读 title/url 确认到达
5. 需要深度自动化：get_cdp 取 WebSocket URL，客户端接 CDP
6. delete_instance                     # 收尾清理（运行中先 stop_instance）
```

需要登录态的场景在第 4 步后：实例里人工登录 → 关闭实例（Cookie 自动保存，first-login 默认策略）→ 新实例免登录；需固化基准时 `login_profile(capture, fromInstanceId)`。

> 与 CLI 的取舍：MCP 适合 AI 多轮编排（工具发现 + 结构化错误自决策）；CLI 适合脚本一行式调用与 CI（退出码契约）。两者可混用，状态完全互通。
