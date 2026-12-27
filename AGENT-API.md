# chrome-host Agent API 接入指南

> 内嵌于 chrome-host 桌面应用的 REST API（axum，随应用启动），是 GUI / MCP / CLI 三个门面共享的同一套服务层的 HTTP 视图。面向本机程序化集成：前端、脚本、Agent Runtime、CI。
>
> MCP 接入见 [MCP.md](MCP.md)；命令行见 [CLI.md](CLI.md)。三者业务语义一致，错误码同源。

## 目录

- [通用约定](#通用约定)
- [Environments 环境](#environments-环境)
- [Login Profile 登录态快照](#login-profile-登录态快照)
- [Instances 实例](#instances-实例)
- [Extensions 扩展](#extensions-扩展)
- [Proxy Sets 代理套组](#proxy-sets-代理套组)
- [Settings 应用设置](#settings-应用设置)
- [内核（系统 Google Chrome）](#内核-系统-google-chrome)
- [Events 事件流（SSE）](#events-事件流-sse)
- [Health 健康检查](#health-健康检查)
- [错误码总表](#错误码总表)
- [接入注意事项](#接入注意事项)

---

## 通用约定

| 项 | 值 |
|---|---|
| Base URL | 本地 `http://127.0.0.1:17890`；远程接入另设隧道落地监听器 `127.0.0.1:17891`（同路由集 + Bearer 鉴权，见 [远程接入](#远程接入-remote-access)）。**均仅回环绑定**，无任何改绑公网的配置项 |
| 编码 | 请求/响应均为 `application/json`；字段 camelCase |
| 时间戳 | 均为 Unix epoch **毫秒**（`i64`） |
| 鉴权 | 17890 无鉴权（本机回环即信任边界）；17891 全路由要求 `Authorization: Bearer <token>`（`/cdp/` 会话路径除外——会话 key 即凭证） |

## 证据边界契约（Evidence Bounds）

任何观察类端点（console/network/screenshot/har/metrics/dialogs 等）在数据缺失、截断、超限、降级时，**必须以显式字段或 meta 标注，不允许静默**——宁可报 `unknown/partial/overflowed`，不编造成功、不静默截断。新端点设计的验收问题：**「数据缺失/截断/超限/迟到时返回什么？」**

现有范式：`effect_state`（none=未发出可重试 / unknown=禁盲目重试）、`tab_filter_unavailable`（禁止臆造归属时显式降级标注）、console/network 响应的 `meta`（见下）。

### console / network / har 响应 meta 字段（冻结契约）

| 字段 | 类型 | 出现于 | 语义 |
|---|---|---|---|
| `meta.dropped` | number（u64） | console / network 查询、HAR `_meta` | 环溢出累计丢弃条数，自本代 watcher 挂载起算，只增不清零；≠0 即历史证据不完整 |
| `meta.capacity` | number | 同上 | 环固定容量（console 500 / network 1000） |
| `meta.since` | number \| null | 同上 | 本代 watcher 挂载时刻（epoch ms）；早于该时刻的数据从未被采集；未挂载时 null |
| `meta.live` | boolean | 同上 | true=常驻连接在手（`conn` 已建立且 `Target.setAutoAttach` 成功）、采集进行中；false=无 watcher（entries 是空投影，≠ 无日志）或 watcher 在但连接未就绪/已断退避中（entries 为断连前旧数据，since 之后不再增长） |
| `meta.scope` | string 常量 | network 查询、HAR `_meta` | 恒 `"completed"`：完成/失败才入环，进行中请求不可见 |
| `_meta.uncollected` | string[] | 仅 HAR | -1/空集占位语义简述（headersSize/bodySize=-1、timings 分阶段=-1 仅 receive=总时长、空数组=未采集非确认为空） |
| `meta.filteredByTab` / `meta.tabFilterUnavailable` / `meta.before` / `meta.after` | — | console / network（仅请求 tab 过滤时） | tab 过滤执行情况；`tabFilterUnavailable: true` = 存在无归属条目，已降级为全量。**`--tab` 只匹配该 target 自身**：跨域 iframe（OOPIF）是独立子 target（targetId ≠ 父页面），其 console/network 事件需不带 tab 全量查 |
| `meta.dropped` / `meta.capacity`（dialogs） | number | page/dialogs | 对话框 FIFO 逐出累计 / 容量（32）；幸存首条 sequence > since+1 ⇒ 中间有逐出 |
| 幂等性 | `POST .../instances` 与 `POST .../open` **非幂等**——每次调用新增一个实例 |
| 版本要求 | `GET /api/v1/instances` 与 `GET /api/v1/health` 为 v0.1.5+ 新增；其余端点历史版本可用 |

**错误格式**（所有业务错误，HTTP 状态码 + 结构化体；客户端应依赖 `code` 而非 `message`）：

```json
{ "error": { "code": "INSTANCE_NOT_RUNNING", "message": "实例 ins_xxx 未运行" } }
```

状态码语义：`400` 请求体校验失败 · `403` 权限（内置扩展锁定）· `404` 资源不存在 · `409` 运行时状态冲突 · `422` 请求语义校验失败（page 族可见性/可编辑性）· `500` 运行时错误 · `504` 工具预算超时（page 族）。完整错误码见[错误码总表](#错误码总表)。

## Environments 环境

环境是核心资源：hosts 配置源 + 实例容器。删除环境会级联删除其全部实例记录与 profile 目录。

### `GET /api/v1/environments` — 列表（含运行摘要）

```json
[
  {
    "id": "env_d4285b49-...", "name": "Staging",
    "hostsSourceType": "remote", "hostsSourceUrl": "http://cfg.example.com/hosts?env=qa", "hostsLocalText": null,
    "icon": null, "startupArgs": null, "keepAlive": false, "color": "g3",
    "createdAt": 1789298923396, "updatedAt": 1789298923396,
    "runningInstances": 0, "totalInstances": 1
  }
]
```

> 列表项是 `Environment` 平铺 + `runningInstances` / `totalInstances` 两个摘要字段（已对账，以真实进程为准）。

### `POST /api/v1/environments` — 创建（`201 Created`）

```json
// 请求
{ "name": "staging", "hostsSourceType": "remote", "hostsSourceUrl": "https://cfg.example.com/hosts?env=staging", "color": "g1" }

// 本地源
{ "name": "dev", "hostsSourceType": "local", "hostsLocalText": "192.0.2.1  api.example.com\n192.0.2.1  static.example.com" }
```

hosts 源三字段（0.8.0）：`hostsSourceType`（`local` / `remote`；缺省按传了哪个字段推导——有 `hostsSourceUrl` → remote，否则 local）、`hostsSourceUrl`（remote：返回 hosts 内容的 http(s) 地址，响应体最大 2 MiB）、`hostsLocalText`（local：hosts 内容）。两者都不传则不做 hosts 注入。

**源内容形态（本地 / 远程同构解析）**：支持 **hosts 纯文本** 与 **JSON 包装**（首字符 `{` 或 `[` 按 JSON 解析，编码可带 UTF-8 BOM）：
- 包装形态：① 顶层条目数组 `[{"ip":"192.0.2.1","host":"a.example.com"}]`；② `{"content":"<hosts 文本>"}`；③ `{"hosts":"<hosts 文本>"}` 或 `{"hosts":[条目]}`；④ `{"list":[条目]}`；⑤ `{"data":{"content?":"...","hosts?":"...|[条目]","list?":[条目]}}`（多包装字段并存按 content→hosts→list→data 依次并入，同名后者覆盖）。
- 条目字段别名：`ip|address`、`host|domain|hostname`；可选 `enabled`（仅布尔 `false` 跳过）；未知字段忽略；缺必填字段 / 非字符串 / 空串的条目跳过（整个包装 0 条有效条目按 `HOSTS_EMPTY` 处理）。条目数与 hosts 文本条目行数合计上限 50,000，超限报 `400 HOSTS_SOURCE_INVALID`。
- JSON 条目与 hosts 文本走**同一套校验/归一化**（IP 合法性、回环/系统 IP `127.*`/`::1`/`::ffff:127.0.0.1`/`0.0.0.0`/`169.254.*`/`fe80::` 剔除、`localhost` 等系统主机名剔除、同名后者覆盖），无法绕过。
- JSON 语法错误 / JSON 合法但无受支持包装 → `400 HOSTS_SOURCE_INVALID`（消息含原因与支持形态，不会静默当文本解析）。

**创建即校验**：remote 源会拉取一次、local 源解析一次（`/etc/hosts` 打底合并后源自身为空 → `HOSTS_EMPTY`）；非法 URL / 坏 JSON / 不支持结构 → `400 HOSTS_SOURCE_INVALID`；拉取失败或响应体超 2 MiB → `500 HOSTS_FETCH_FAILED`。校验不落结果，实例每次启动仍现解析（`hostsStartupPolicy=strict` 默认下失败即失败，不接受缓存降级；`fallback-cache` 见 Settings 小节）。

`sessionCapture`（可选，默认 `first-login`）：身份层回写策略——`off` 不保存；`first-login` 身份层为空时（**文件快照与 Cookie 保险库两层均无内容**）首个退出的实例自动保存，此后不再自动更新；`always` 每个实例退出都保存（详见下方 Login Profile 小节）。

`color`（可选，`g1`..`g8`；缺省 / `null` = 自动按环境 id 哈希派生）：环境身份色覆盖，用于实例主题色（`instanceThemeColor=on` 时）、Chrome profile 头像索引、Windows 色标 ICO/快捷方式与页面角标；实例可另设覆盖色（`instances.color`，默认继承环境色）用于同环境多实例并行区分。非法值（含空串 / 空白 / 未知 key）→ `400 INVALID_REQUEST`（message 列出允许值）；显式回自动请传 `null`，不能用空串。仅影响之后启动（或 `instance restart`）的实例。

### `GET /api/v1/environments/{id}` — 详情

返回单个 `Environment`（同上，无摘要字段）。

### `PATCH /api/v1/environments/{id}` — 部分更新

```json
// 只更新传入字段；可空字段传 null = 显式置空（与「缺省不更新」区分）
{ "name": "新名称", "hostsSourceUrl": null, "keepAlive": true }
```

| 字段 | 说明 |
|---|---|
| `name` | 改名 |
| `hostsSourceType` / `hostsSourceUrl` / `hostsLocalText` | hosts 源。不传 = 不动；`hostsSourceType` 传 `null` = **回退缺省 `remote`**（不是置空；`hostsSourceUrl` 残留时会被重新使用）。**改了任一字段且终值非空 → 同步校验 + 热更新该环境带代理的运行中实例**（刷新页面即生效）；终值为空 = 整表换空，运行中实例直连。只改名等无关字段不触发热更新。**边界**：实例启动时环境没有 hosts → 该实例没有代理（Chrome 不带 `--proxy-server`），之后加 hosts 对它不生效，需 `instance restart`；PATCH 响应不区分这类实例，`hosts/refresh` 的 `updatedInstances` 只含真正换表的 |
| `icon` / `startupArgs` | 同上置空语义；`startupArgs` 是附加 Chrome 启动参数（高级逃生口） |
| `keepAlive` | true = 该环境实例意外退出自动重启（60s 窗口 3 次熔断），开关联动运行中实例的监控注册 |
| `sessionCapture` | 身份层回写策略：`off` / `first-login` / `always` |
| `color` | 环境身份色：`g1`..`g8` 设置；`null` 显式置空回自动派生；不传 = 不动。空白/非法值（含空串）→ `400 INVALID_REQUEST`。仅影响之后启动/重启的实例（主题色、profile 头像、Windows 色标） |

### `POST /api/v1/environments/{id}/hosts/refresh` — 重拉 remote hosts 并热更新

```json
// 响应
{ "environmentId": "env_...", "rules": 12,
  "updatedInstances": ["ins_..."], "skippedInstances": [] }
```

仅 `hostsSourceType = remote` 的环境可用（local → `400 HOSTS_SOURCE_INVALID`「仅 remote 源支持刷新」）；重拉失败 → `500 HOSTS_FETCH_FAILED`，运行中实例保持旧规则。`updatedInstances` 为本次热更新命中的运行中实例（代理整表替换，Chrome 不重启）。`skippedInstances`（0.8.0 新增）为存活但**没有代理**的实例——它们启动时环境没有 hosts，Chrome 不带 `--proxy-server`，新规则对它们不生效，需 `instance restart`；非空时同时记 Activity warn 级 `hosts-update-skipped`（PATCH 路径同样记此事件，PATCH 响应仍只回 env）。Activity 另记录 `hosts-refreshed`。

### `DELETE /api/v1/environments/{id}` — 删除

有运行中实例 → `409 ENVIRONMENT_HAS_RUNNING_INSTANCES`（先调 stop-all；清理途中检测到并发启动的实例同样中止并返回 409，停止后重试即收敛）。成功返回 `{ "ok": true }`。

### `GET /api/v1/environments/{id}/status` — 运行时摘要

```json
{ "environmentId": "env_...", "instances": { "total": 3, "running": 1, "starting": 0, "stopped": 2, "error": 0 } }
```

### `GET /api/v1/environments/{id}/activity?limit=50` — 审计事件流

```json
[ { "ts": 1789298923396, "level": "info", "event": "instance-created",
    "environmentId": "env_...", "targetId": "ins_...", "message": "..." } ]
```

`event` 取值：`environment-created/updated/deleted`、`instance-created/started/stopped/deleted`、hosts 解析、快照操作等；`limit` 默认 50，有效范围 1–200（超出被钳制到边界值）。

### `POST /api/v1/environments/{id}/open` — 快捷创建

`create` 的别名（历史快捷端点）：同样**创建并启动一个新实例**，非"打开某 URL"；可选 body 同 create（`{ "name": ... }`）。

### `POST /api/v1/environments/{id}/stop-all` — 停止全部运行中实例

串行停止该环境全部运行中实例（单实例 stop 语义：每个实例返回前完成登录态保存；多实例 + 大 profile 时可能耗时数分钟）。

```json
{ "environmentId": "env_...", "stopped": ["ins_a", "ins_b"] }
```

## Login Profile 登录态快照

每个环境至多一个登录态母本（快照本体目录）。**主路径 = 实例即登录源**（0.2.3 起）：实例里人工登录 → 关闭实例 → SessionService 自动保存；`capture` 用于显式固化（可选 `fromInstanceId`）。母本 `launch` 登录浏览器子系统已于 0.3.0 **移除**（breaking）。**状态机**：`not_configured → ready → capturing`，失败 `error`。

| 端点 | 说明 |
|---|---|
| `GET /api/v1/login-profiles` | 全部快照列表（含环境名，供列表页） |
| `GET /api/v1/environments/{id}/login-profile` | 单环境视图（惰性建行，从未配置过也返回） |
| `POST /api/v1/environments/{id}/login-profile/capture` | 捕获快照。**登录浏览器必须已关闭**，运行中 → `409 PROFILE_IN_USE`；可选 body `{ "fromInstanceId": "ins_..." }` 从指定**已停止实例**捕获（实例即登录源，推荐路径）。无 body 的传统捕获 = 母本自我固化（不产生新登录态，兼容保留）：来源无登录数据（母本为空 / 不存在）→ `409 SESSION_CAPTURE_FAILED`，不改任何状态。含 profile 文件复制，可能耗时数十秒 |
| `POST /api/v1/environments/{id}/login-profile/reset` | 清空身份层两层（Cookie 保险库含历史 + 文件快照，回到 not_configured）。遗留登录浏览器运行中 → `409 PROFILE_IN_USE`（校验先于任何清空动作）。先清文件层再清保险库：文件层失败时保险库不动；保险库清理自身中途失败会如实报错（不再静默报成功），重试 reset 即收敛 |
| `GET /api/v1/environments/{id}/session` | 会话身份层状态：策略（off/first-login/always）/当前代/来源实例/Cookie 数/历史代列表 |
| `POST /api/v1/environments/{id}/session/restore` | 回滚 Cookie 保险库到历史代：body `{ "generation": <n> }`。不存在 → `404 SESSION_GENERATION_NOT_FOUND`；仅回滚 Cookie 层，文件快照保留当前 |

视图结构：

```json
{ "id": "lp_...", "name": "...", "status": "ready", "snapshotVersion": 3,
  "instancesUsing": 2, "lastCapturedAt": 1789298923396 }
```

## Instances 实例

实例 = 独立 profile + 独立 CDP 端口 + 独立本地代理端口的系统 Google Chrome 进程（`proxyPort` 仅在有 hosts 规则时使用）。状态机：`starting → running → stopped`，异常 `error`（`crashed` 为保留值，当前不写入；keepAlive 捕获的崩溃以 `stopped` + 事件 `instance-crashed` 表达）。**所有读端点经过对账**（探活真实进程后回写，不轻信数据库）。

### 创建与生命周期

| 端点 | 说明 |
|---|---|
| `POST /api/v1/environments/{envId}/instances` | **创建并启动**（非幂等）。流程：校验 name（可选）→ 分配 CDP/代理端口 → 克隆登录态 → hosts 现拉 → 起实例本地代理 → spawn → 等 CDP 就绪（≤10s）→ 扩展同步（按上一轮映射差集 `Extensions.uninstall` → 本轮生效扩展 `Extensions.loadUnpacked` → 写回映射）→ 开启动页。内核即本机 Google Chrome，无下载。`201` 返回实例。可选 body `{ "name": "..." }`（1-64 字符、同环境唯一，重名 → `409 INSTANCE_NAME_CONFLICT`；NULL 不参与唯一约束） |
| `POST /api/v1/environments/{envId}/instances` + `GET` | 同路径 GET = 按环境列实例 |
| `GET /api/v1/instances` | **全量实例列表**（v0.1.5+）：`Instance` 平铺 + `environmentName` |
| `GET /api/v1/instances/{id}` | 详情 |
| `PATCH /api/v1/instances/{id}/color` | 设置实例覆盖色。body `{ "color": "g5" | null }`：`g1`..`g8` 覆盖环境身份色（用于同环境多实例并行区分，同时驱动该实例的 Chrome 主题色/头像/系统色标与页面角标）；`null` = 清空覆盖、继承环境身份色。**字段缺失** / 空串 / 未知值 → `400 INVALID_REQUEST`（message 列出 `g1..g8`）；实例不存在 → `404 INSTANCE_NOT_FOUND`。返回更新后的完整 `Instance`。运行中实例不即时生效，下一次 `start` / `restart` 生效 |
| `POST /api/v1/instances/{id}/start` | 启动已停止实例（重复 start → `409 INSTANCE_ALREADY_RUNNING`；hosts 重新拉取） |
| `POST /api/v1/instances/{id}/stop` | 优雅停止（SIGTERM→等待→兜底）。**返回即代表登录态已按策略处理完毕**（terminate 前导出实例 Cookie，terminate 后按 `sessionCapture` 策略固化文件层 + 写保险库，含 profile 文件复制，大 IndexedDB 可达数十秒）；随后的 start / restart / delete 会等待进行中的保存，不会与它竞争。崩溃 / 导出失败路径按策略判定后跳过，不算错误 |
| `POST /api/v1/instances/{id}/restart` | stop + start |
| `POST /api/v1/instances/{id}/focus` | 唤出窗口（CDP 激活优先，回退平台 API；未运行 → 409） |
| `DELETE /api/v1/instances/{id}` | 删除（运行中 → `409 INSTANCE_ALREADY_RUNNING`，须先 stop；清理 profile 目录） |
| `GET /api/v1/instances/{id}/extensions` | 实例级扩展选择视图：`{ instanceId, configured, extensionIds, extensions[] }`。`configured=false`（`extensionIds=null`）= 未按实例配置、沿用库默认启用（`enabled=true`）的用户扩展；`configured=true` 时仅 `extensionIds` 列入的生效（**不受库级 `enabled` 影响**）；`extensionIds=[]` = 明确不装任何用户扩展；`extensions[]` 每项含 `id/name/version/manifestVersion/type/enabled/status/configurable/configDocsUrl/selected/locked`（`enabled` = 库默认启用状态，供展示；`selected` = 下一次启动是否生效：system 恒 true，user 已配置按列入 / 未配置按 `enabled`；system 恒 selected+locked）。实例不存在 → `404 INSTANCE_NOT_FOUND` |
| `PATCH /api/v1/instances/{id}/extensions` | 设置实例级扩展选择（实例选择是唯一生效权威）。body `{ "extensionIds": ["ext_..."] }`：数组（列入即生效，不受库级 `enabled` 影响；可含 `[]` = 明确不装任何用户扩展）或 `null`（重置为未配置 = 沿用库默认启用的用户扩展）；**字段缺失**/非数组/非字符串元素 → `400 INVALID_REQUEST`；未知扩展 id → `400 INVALID_REQUEST` 列出缺失 id；重复 id 去重保序；system 扩展 id 可传入但加载时恒生效。运行中实例不即时生效，下一次 start/restart 生效。响应同 GET 视图 |

创建可选 body（无 body / 空 / `name: null` = 不命名）：

```json
// 请求
{ "name": "checkout-e2e" }
```

`name`（可选实例名）：trim 后 1-64 字符（按字符计）、不允许纯空白与控制字符，
否则 `400 INVALID_REQUEST`；**同环境内唯一**（可空的 NULL 不参与唯一约束），
重名 → `409 INSTANCE_NAME_CONFLICT`（先查后插 + DB 唯一索引兜底，并发安全）。
多任务并行时建议命名，便于按任务锚定实例（CLI 支持按 name 引用）。

实例对象：

```json
{ "id": "ins_9b198afd-...", "name": "checkout-e2e", "environmentId": "env_...", "loginProfileId": null,
  "profileDir": "~/Library/.../instances/ins_...", "pid": 18231, "cdpPort": 9333,
  "status": "running", "hostRules": "...", "proxyPort": 18222, "color": null,
  "browserVersion": "158.0.8127.38",
  "startedAt": 1789298923396, "stoppedAt": null,
  "createdAt": 1789298923396, "updatedAt": 1789298923396 }
```

（未命名实例 `name` 为 `null`；列表/详情响应均携带该字段。`color` 为实例覆盖色（`g1`..`g8`），`null` = 继承环境身份色；有效色优先级：实例覆盖色 > 环境 `color` > 环境 id 哈希，驱动该实例的 Chrome 主题色/头像/系统色标/页面角标；修改仅对之后启动（或 `instance restart`）的实例生效。`proxyPort` 0.8.0 新增：实例本地代理端口，启动预检被占用时会自动换端口；旧版实例为 `null`，首次 `start` 时补分配。环境无 hosts 时端口也已分配但没有监听。）

`GET /instances/{id}/status` 返回精简视图：`{ "id", "status", "pid", "cdpPort", "browserVersion", "color" }`。

### CDP 与标签页自动化

| 端点 | 说明 |
|---|---|
| `GET /api/v1/instances/{id}/cdp` | CDP 端点。CDP 仅绑定 `127.0.0.1` |
| `GET /api/v1/instances/{id}/console?level=&limit=&tab=` | 常驻订阅 console 环（500 条）：console API + 未捕获异常/unhandledrejection（`source: "exception"`）+ 页面日志。level 精确匹配，limit 缺省 100。响应 meta 恒带证据边界（见[证据边界契约](#证据边界契约-evidence-bounds)）；`tab` 只匹配该 target 自身，OOPIF 子 target 需不带 tab 全量查；支持 `?autoStart=true`（行为见下） |
| `GET /api/v1/instances/{id}/network?failedOnly=&limit=&tab=` | 常驻订阅请求环（1000 条，请求完成/失败时入环，进行中不可见——meta `scope:"completed"` 声明）。failedOnly = 失败或 HTTP≥400；条目携带 `bodyState`/`bodyReason`（见[证据边界契约](#证据边界契约-evidence-bounds)）与 `remoteAddress`（`ip:port`，来自 CDP `responseReceived` 的 `remoteIPAddress`/`remotePort`，缺失为 null 不编造；HAR `response.serverIPAddress` 取其中 IP 部分）；支持 `?autoStart=true` |
| `GET /api/v1/instances/{id}/network/{requestId}/body?offset=&limit=` | **分页读响应体**（脱敏后；UTF-16 code unit 计量）。仅 `bodyState` available/partial 可读；404 `NETWORK_BODY_NOT_FOUND` = requestId 不在环；409 `NETWORK_BODY_UNAVAILABLE` = 状态不可读（message 携带归因）；支持 `?autoStart=true` |
| `PATCH /api/v1/instances/{id}` | **部分更新实例**（当前仅 `proxySetId`）。body `{"proxySetId": "ps_…" \| null}`：绑定代理套组 / `null` 解绑。缺失字段、空串、非字符串 → 400 `INVALID_REQUEST`（空串被拒而非归一成 null：两种写法表达同一意图会掩盖拼写错误）；未知字段忽略；套组不存在 → 404 `PROXY_SET_NOT_FOUND`；实例不存在 → 404 `INSTANCE_NOT_FOUND`。带代理的运行中实例**立即热更新**（代理层：明文 HTTP 的 maps + 套组级上游；页面层：HTTPS 的 maps 经 CDP Fetch 对已开的 page / iframe 会话整表重下发，之后新开的 tab 自动生效；新连接生效，已在传输中的连接不重连）；**运行中但未经代理的实例**（启动时无 hosts 且未绑定套组，Chrome 不带 `--proxy-server`）代理层推不动，但页面层照常下发——套组含 maps 时 HTTPS 映射即时生效、明文 HTTP 映射与套组级上游 `restart` 后才生效；未运行实例只落库、下次 `start` 生效。响应 `{ instance, proxySetApplied }`：`instance` = 更新后的完整 `Instance`（含 `proxySetId`）；`proxySetApplied` 四态披露本次生效了多少——`applied`（本次变更对运行中实例已全部生效：代理在跑、两层都已热推；解绑 / 空套组在未经代理的实例上无事可做，也回它）/ `https-only`（代理未运行：HTTPS 映射已生效、明文 HTTP 映射与套组级上游需 restart，同时记 Activity info 级 `proxy-set-https-only`）/ `needs-restart`（代理未运行且页面层无可下发——套组只有上游——或下发失败，restart 后生效，记 Activity info 级 `proxy-set-needs-restart`）/ `not-running`（下次 start 生效）。**拿到 `https-only` / `needs-restart` 不要当作已全部生效**。页面层下发失败只记 Activity warn `proxy-set-cdp-failed`、不改变 `applied`（代理层已生效的事实不回滚） |
| `GET /api/v1/instances/{id}/proxy/stats?limit=&kind=` | **代理归因观测**（本地 hosts 代理侧证据，与浏览器侧 console/network 互补）：响应 `{instanceId, running, proxyPort, hostsHits:[{host, configuredIp, lastPeerAddr, hits, lastHitAt}], logs:[{ts, kind, method, host, url, status, durationMs, upstream, error}], meta:{dropped, capacity, persisted, persistedLines, persistedFailedLines, truncatedLines}}`。`kind` = `hosts`（命中 hosts 映射）/`local-map`（命中代理套组本地目录映射，由本机文件响应；`upstream` 字段记相对路径、未命中记 `miss`、被拒记 `rejected`、方法不允许记 `method-not-allowed`、超限记 `too-large`）/`remote-map`（命中套组远程 URL 改写，按改写后目标转发；`url` 仍记来源 URL）/`upstream`（未命中经上游）/`direct`（未命中直连）/`error`（建连失败 + error 摘要）；`hostsHits` 仅统计命中 hosts 映射 IP 的**成功**转发；`url` 只保留 `scheme://host[:port]/path`（**去掉 `?query` 与 `#fragment`**——归因不需要 query，且 query 常携带令牌/密钥如 `cup2key`，避免红名单漏网；CONNECT 为 `https://host:port`、status=null）；`limit` 缺省 200、范围 1–1000；`kind` 可选，逗号分隔 kind 列表（`hosts,local-map,remote-map,upstream,direct,error` 的子集），只返回匹配 kind 的日志（**过滤后**再取尾部 `limit`；`hostsHits` 与 `meta.persistedLines`/`dropped` 仍反映全局账本，不伪造成过滤后的数字）；未知 kind → 400 `INVALID_REQUEST`。日志环容量 2000（溢出累计 `meta.dropped`），落盘 JSONL `logs/proxy/<id>.jsonl` 每行一条、超 10000 行裁剪最旧（`truncatedLines` 披露）；落盘失败的行累计 `persistedFailedLines`（非零 = 文件比内存环缺行、落盘证据不完整；`persistedLines` 只计成功写入的行；清日志归零；代理未运行时的回读路径拿不到进程内计数，恒为 0；`persisted` 仍只表示是否配置了落盘，不随失败变化）。实例存在但代理未运行 → `running:false` + 从落盘 JSONL 回读尾部（`hostsHits` 为空、`dropped:0`、`persistedLines`=文件总行数、`logs` 时间正序并跳过损坏行；文件不存在为空，不报错）；实例不存在 → 404 `INSTANCE_NOT_FOUND`；实例删除时日志文件一并清理 |
| `POST /api/v1/instances/{id}/proxy/logs/clear` | 清空实例代理归因日志（内存环 + 落盘文件，计数归零），返回 `{ "ok": true }`；实例不存在 → 404 `INSTANCE_NOT_FOUND` |
| `GET /api/v1/instances/{id}/metrics?tab=` | **绘制/导航里程碑水位**（`FirstContentfulPaint` / `LargestContentfulPaint` / `DomContentLoadedEventEnd` / `LoadEventEnd`，整数 ms，相对导航起点），按标签页分组 `tabs[]`（每项 `targetId/targetUrl/metrics`，attach 序，仅 page 目标）；多页面全部返回，`?tab=` 只看指定页。无 page 会话 → `tabs: []`；读取失败的会话数以 `meta.unreadable` 标注；已停止/错误 → 409；支持 `?autoStart=true` |
| `GET /api/v1/instances/{id}/screenshot` | 当前页面 png 截图（base64，复用常驻连接）。已停止/错误/连接未就绪/无 http 页/超时（5s，页面可能处于后台未渲染）→ 409；支持 `?autoStart=true` |
| `GET /api/v1/instances/{id}/har` | 请求环生成 HAR 1.2 文档（未采集字段按规范 -1/空集占位，语义见顶层 `_meta.uncollected`；`_targetUrl` 标注归属页面；body 可用条目的 `response.content.text` 嵫脱敏后内容，含非 ASCII 时 base64+encoding）；支持 `?autoStart=true` |
| `GET /api/v1/instances/{id}/tabs` | 页面标签列表（仅 `type: "page"`）；支持 `?autoStart=true`（行为见下） |
| `POST /api/v1/instances/{id}/tabs` | 新开标签页并导航。请求体 `{ "url": "https://…" }`（须含协议）；支持 `?autoStart=true` |
| `POST /api/v1/instances/{id}/navigate` | 导航既有标签页。请求体 `{ "tabId": "...", "url": "..." }`（new+close 组合近似，旧页历史丢失；**推荐改用 `page/navigate`**——同 tab 内导航保留历史，本端点保留给 GUI）；支持 `?autoStart=true` |
| `POST /api/v1/instances/{id}/cdp/sessions` | **发放 CDP 会话**（远程/代理访问用，`201`）：`{ sessionId, baseUrl, expiresAt }`，30 分钟有效。实例须运行中（否则 409）。经 17891 访问需 Bearer token |

```json
// GET .../cdp 响应
{ "instanceId": "ins_...", "host": "127.0.0.1", "port": 9333,
  "httpUrl": "http://127.0.0.1:9333", "webSocketUrl": "ws://127.0.0.1:9333/devtools/browser/..." }

// 标签页对象（title 带 environment-label 注入的环境前缀 `[环境名 #N] `——窗口级环境区分用；
// 按标题匹配时用 contains / endsWith，不要把前缀当成页面标题的一部分）
{ "id": "ABC123", "type": "page", "title": "[staging #1] Example Domain", "url": "https://example.com" }

// GET .../metrics 响应（0.8.0：接替已退役的 page-diagnostics 扩展；按 tab 分组，不臆造"当前页面"）
{ "instanceId": "ins_...", 
  "tabs": [
    { "targetId": "ABC123", "targetUrl": "https://app.example.com/home",
      "metrics": { "FirstContentfulPaint": 120, "LargestContentfulPaint": 732,
                   "DomContentLoadedEventEnd": 320, "LoadEventEnd": 500 } }
  ],
  "meta": { "since": 1710000000000, "live": true } }
```

metrics 在**查询时**经常驻连接对各 page session `Runtime.evaluate` 页内 Performance API 现查（paint entries 取 FCP、`PerformanceObserver` buffered 取 LCP、Navigation Timing 取 DCL/Load）；尚未发生的里程碑不出键（不脑补 0）。`tabs: []` + `live: false` = 常驻诊断未就绪，`tabs: []` + `live: true` = 尚无 page 会话。某个会话读取失败（已 detach / 页面无响应）不计入 tabs，数量以 `meta.unreadable` 标注。

**常驻诊断（console/network/screenshot/har/metrics）**：实例启动后 chrome-host 保持一条 browser 级
CDP 连接（`Target.setAutoAttach` flatten），**只订阅不操作**（唯一例外见下节「新 target 握手」），与外部 agent 自建的 CDP 会话
互不干扰；console 环 500 条 / 请求环 1000 条，均为**进程内态，chrome-host 重启或实例重启
即清空**；请求在完成/失败时入环（in-flight 不可见）。截图取第一个 http(s) 页面 session
（隐藏页面可能拍到空白帧，与浏览器行为一致）。

### 新 target 握手与 Chrome 启动暂停（v0.9.2 起）

Chrome 158（真机实测 158.0.8127.38）的机制：只要**任一** CDP 客户端在 browser 级开了
`Target.setAutoAttach`（**与 `waitForDebuggerOnStart` 取值无关**），页面经 `window.open()`
新建且**保留 opener 关系**的 target 就以「等待调试器」态创建——初始导航不启动（地址栏空白），
且 opener 的 `window.open`（渲染进程内同步调用）**不返回** → 原页主线程卡死，Chrome 弹
「此网页无响应」，此时刷新也提交不进去（表现为「刷新极慢」）。不受影响：`<a target="_blank">`
（隐式 noopener）、`window.open(...,'noopener')`、`Target.createTarget` / Ctrl+T、跨域 iframe、
Worker、Service Worker。

chrome-host 的两条常驻连接（诊断 + page 命令族）都开了 browser 级 autoAttach，因此对**每个新
attach 的 session**，第一条命令固定是 `Runtime.runIfWaitingForDebugger`（`infrastructure/cdp/session.rs`）
——非挂起 target 上是浏览器侧毫秒级 no-op，对所有 Chrome 版本安全。这是「只订阅不操作」的唯一
例外：不发则宿主自身会把用户页面卡死。**对外部 agent 的含义**：经 `get_cdp` / 裸端口接入的
Playwright / Puppeteer 无需再自己放行 popup；若你**故意**用 `waitForDebuggerOnStart:true` 把 popup
停在启动前（如先注册 `addInitScript` 再放行），会被 chrome-host 抢先放行——这是 Chrome 行为逼出的
取舍（不 release 则所有 popup 对所有人不可用）；确有「停在启动前」的需求时再评估显式让路机制。

### 证据边界契约（常驻诊断）

观察数据**永远显式声明边界**——缺失/截断/驱逐可见，而非静默少数据：

**响应 meta 恒在**（console/network 查询与 HAR 顶层 `_meta`）：

| 字段 | 语义 |
|---|---|
| `dropped` | 环溢出累计丢弃条数（只增不清零；结构证据被挤出的唯一信号） |
| `capacity` | 环容量（console 500 / network 1000） |
| `since` | watcher 挂载时刻（epoch ms）；早于此的数据**从未被采集**（非「无数据」）。`null` = watcher 未运行 |
| `live` | 是否活采集（false = 实例运行中但 watcher 尚未就绪/已断） |
| `scope` | network/HAR 恒为 `"completed"`：进行中请求不可见 |

**响应体捕获与 `bodyState`**（network 条目字段；多态从第一天就存在）：

| bodyState | 语义 |
|---|---|
| `available` | 全量可用（脱敏后；单条 ≤256 KiB） |
| `partial` | 超单条 256 KiB 上限被截断（`bodyBytes` = 实际保留量；分页读可读已保留部分） |
| `evicted` | 环级 body 总预算（8 MiB）超限，**最旧**条目的 body 被回收——元数据永不驱逐（分层驱逐：结构证据完整，重的 body 可回收） |
| `unavailable` | 不可读；`bodyReason` 必填：`mime`（非文本类 mime，不拉取）/ `timeout`（拉取超 2.5s 预算）/ `no-data`（CDP 无资源/排队溢出/连接断/空响应）/ `not-text`（非 UTF-8 文本或 base64 非法）/ `not-finished`（请求失败或拉取尚未结算——事件驱动，最终一致）/ `redact-failed`（无法安全定界敏感内容，整体拒绝保留） |

拉取预算：并发 in-flight ≤4、排队上限 64（溢出归因 `no-data`）、单条超时 ~2.5s——常驻
事件流不被 body 拉取堵死。URL 与 body **落环前脱敏**（原始内容不进进程内存）：query
敏感参数值与敏感字段名（token/key/secret/password/auth/signature/session 等类别词，
camelCase/复数/HTML 实体归一匹配）的字符串值 → `[redacted]`；JSON 走源码区间替换
（64 位大数、空白、键序字节级原样）；超 2048 字符的 URL 截断并标记。

**body 分页读**：`offset`/`limit` 以 **UTF-16 code unit** 计量（JS String 同构；边界落入
代理对时向外取整，不劈开）；`limit` 缺省 8192、上限 65536。响应：

```json
{ "instanceId": "ins_...", "requestId": "1000123456.7",
  "bodyState": "partial", "body": "{\"data\":[1,2]}",
  "offset": 0, "limit": 8192, "returned": 14, "totalLength": 4096,
  "bodyBytes": 262144, "truncated": true }
```

`truncated = offset + returned < totalLength`（窗口未覆盖全文；续读 `offset += returned`）。
requestId 以 network 查询为准；跨 tab 同名 requestId 时读最新命中条目。

**HAR**：`response.content.text` 仅 available/partial 条目携带（脱敏后；含非 ASCII 时
base64 + `encoding: "base64"`，HAR 惯例）；`_meta.uncollected` 逐行声明未采集面。

拿到 `webSocketUrl` 后可直接接入 Playwright（`connectOverCDP`）/ Puppeteer / chrome-remote-interface。

**可选自动拉起（`?autoStart=true`）**：实例级 `tabs`（GET/POST）、`navigate` 与诊断端点（`console`、`network`、`network/{requestId}/body`、`screenshot`、`har`、`metrics`）支持；缺省或 `false` 时行为与既有完全一致。为 `true` 时先确保实例运行——`running` 直接放行；`starting` 轮询等待 CDP 就绪（上限 30s）；`stopped/created/error/crashed` 自动 `start` 并等待就绪；并发启动竞争由启动 CAS 收口（不双开 Chrome）。参数值支持 `true/1/yes` 与 `false/0/no`（大小写不敏感），非法值 → `400 INVALID_REQUEST`；实例不存在 → `404 INSTANCE_NOT_FOUND`；自动拉起失败/等待就绪超时 → `500 INSTANCE_START_FAILED`（message 说明状态/超时）；`start` 的其它错误（如 `HOSTS_FETCH_FAILED`、`KERNEL_NOT_READY`）原样复用。

诊断端点（`console`、`network`、`network/{requestId}/body`、`screenshot`、`har`、`metrics`）在实例就绪后还会再等**常驻诊断连接**就绪（上限 2s）：常驻 watcher 是实例进入 running 后异步拉起的，只等 CDP 就绪会让首个诊断请求落在「刚启动」窗口。超时不新增错误码与文案，仍按各端点既有响应——`screenshot` → 409 `DIAGNOSTICS_UNAVAILABLE`；`network/{requestId}/body` → 404 `NETWORK_BODY_NOT_FOUND`（环内无数据）；`console` / `network` / `har` / `metrics` → 200 且 `meta.live:false`（entries / tabs 可能为空，稍后重试）。`tabs` / `navigate` 不经过这一步等待。

### 页面控制（Page Control）

实例级常驻 CDP 连接上的页面操作面：`snap` 产生 @eN 引用，`click`/`fill`/
`press`/`hover`/`scroll`/`drag`/`select`/`check`/`tap` 消费引用或 CSS 选择器
（v0.7+：input 族内核 = browser_kit interaction——settle + actionability
全开 + 对话框竞速），`wait` 轮询等待（我方自有实现），`dialogs` 读自动应答的
对话框日志；`eval`/`html`/`clickxy`/`loadall`/`type` 为兜底五件；`navigate`/`back`/`forward`/`reload` 为导航
四件套（page session 内导航/历史回退/重载，保留历史——实例级 `navigate`
的 new+close 组合近似会丢历史，保留给 GUI）。连接惰性建立（实例首次 page
命令时），与常驻诊断连接互不干扰；默认仅对运行中实例可用（否则 `409
PAGE_SERVICE_UNAVAILABLE`）。

**可选自动拉起（`?autoStart=true`）**：所有 `/api/v1/instances/{id}/page/*`
端点均支持该 query（缺省或 `false` 行为不变）。为 `true` 时先确保实例运行再进入
原 handler：`running` 直接放行；`starting` 轮询等待 CDP 就绪（上限 30s）；
`stopped/created/error/crashed` 自动 `start` 并等待就绪；并发启动竞争由启动 CAS
收口（不双开 Chrome）。参数值支持 `true/1/yes` 与 `false/0/no`（大小写不敏感），
非法值 → `400 INVALID_REQUEST`；实例不存在 → `404 INSTANCE_NOT_FOUND`；自动拉起
失败/等待就绪超时 → `500 INSTANCE_START_FAILED`（message 说明状态/超时）；
`start` 的其它错误（如 `HOSTS_FETCH_FAILED`、`KERNEL_NOT_READY`）原样复用。

| 端点 | 说明 |
|---|---|
| `POST /api/v1/instances/{id}/page/snap` | kit 快照管线 + durable @eN refs + hover 感知标记（行尾 `[hover]` / `[hover-reveal]`，meta `hoverScan`）。body `{ "tab?", "compact?", "interactive?", "depth?", "urls?", "selector?" }`（全缺省 = 完整树）；`-d/-i/-c`/`selector` 只影响输出、不降低采集成本；`selector` 只裁剪渲染输出，@eN 表仍为全树（子树外引用保持可用）；元素 >20000 时 cursor 扫描自动跳过（meta `cursorScan: skipped`，连带不提升隐藏 input 的 label；任一帧（含跨域 iframe）超限即为 skipped）；跨域 iframe 内容内嵌在 Iframe 节点行下（@eN 跨 frame 连续编号）；响应含 `removedRefs`（本次快照消失的旧引用，非空时才有）、`cursorScan`（ok/skipped）、`hintsTruncated`（hint 节点 >200 被截断时才有） |
| `POST /api/v1/instances/{id}/page/click` | 原生输入点击（v0.7+ kit 内核：三段 ClickPhase + settle + 可见/启用/遮挡 + 对话框竞速；press→release 间弹框自动 accept 后补发 release）。body `{ "target", "double?", "right?", "tab?" }` |
| `POST /api/v1/instances/{id}/page/hover` | 悬停（mouseMoved 到元素中心；菜单展开后重 snap）。body `{ "target", "tab?" }` |
| `POST /api/v1/instances/{id}/page/scroll` | 滚动：有 target 滚元素、无 target 滚页面；dx/dy 单位 CSS 像素可负。body `{ "target?", "dx", "dy", "tab?" }` |
| `POST /api/v1/instances/{id}/page/drag` | 拖拽（人类化弧线轨迹；两端点须同帧，跨帧 → 422 `PAGE_DRAG_CROSS_FRAME`）。body `{ "from", "to", "tab?" }` |
| `POST /api/v1/instances/{id}/page/select` | 下拉选择（原生 select 与 role=combobox/listbox；value 按 value 或可见文本匹配）。body `{ "target", "value", "tab?" }` |
| `POST /api/v1/instances/{id}/page/check` | 勾选/取消勾选复选框、单选钮（已处于目标态 no-op 成功）。目标不可指针点击（如 display:none 的原生 input）时走 DOM click 回退（结果串明示 `via DOM click`）；disabled 目标 → `422 PAGE_ELEMENT_DISABLED`（此前坐标点击被浏览器忽略后假报成功）。body `{ "target", "uncheck?", "tab?" }` |
| `POST /api/v1/instances/{id}/page/tap` | 触摸轻点（touchStart/touchEnd，移动端仿真页）。body `{ "target", "tab?" }` |
| `POST /api/v1/instances/{id}/page/fill` | 聚焦→全选清空→insertText→回读校验。body `{ "target", "value", "tab?" }` |
| `POST /api/v1/instances/{id}/page/press` | 键盘事件（v0.7+：keyDown+keyUp 两段，可打印键 keyDown 带 text，Ctrl/Meta 组合抑制 text；F1-F12 带正确 `windowsVirtualKeyCode`/`code`（页面 JS 可识别；Chrome 浏览器级快捷键 F5/F12 不被 CDP 合成键触发，刷新用 `page reload`），多字节单字符可输入；--target 先聚焦，统一 kit 解析链）。body `{ "key", "target?", "tab?" }` |
| `POST /api/v1/instances/{id}/page/wait` | 轮询等待元素状态（250ms 间隔）。body `{ "selector", "state?", "timeout?", "tab?" }` |
| `GET /api/v1/instances/{id}/page/dialogs` | 已自动应答的对话框日志。query `tab?&since=` |
| `POST /api/v1/instances/{id}/page/eval` | 任意 JS 求值（⚠ 高权限，见下）。body `{ "expression", "tab?" }` |
| `POST /api/v1/instances/{id}/page/raw` | 任意 CDP 命令透传（⚠ 最高权限逃生舱）。body `{ "method", "params?", "tab?", "browser?" }`；browser=true 发 browser 级（不依赖 tab：tab 可省或不存在也不报错，响应 `targetId` 为 null），缺省发 tab 的 page session；响应 = CDP 原始 result 原样透传；CDP 拒绝/发送失败 → `500 PAGE_RAW_FAILED`（message 附方法名与原文） |
| `POST /api/v1/instances/{id}/page/html` | 读 outerHTML（selector 缺省 = 整文档；未命中 → 404）。body `{ "selector?", "tab?" }` |
| `POST /api/v1/instances/{id}/page/clickxy` | 视口坐标点击（CSS 像素，无定位/遮挡校验）。body `{ "x", "y", "tab?" }` |
| `POST /api/v1/instances/{id}/page/loadall` | 循环点击直到选择器消失。body `{ "selector", "interval?", "maxClicks?", "tab?" }` |
| `POST /api/v1/instances/{id}/page/type` | 向当前焦点元素输入文本（整段一次 insertText，`\n`/`\r`/`\t` 走真按键事件 Enter/Tab；跨域 iframe 唯一输入路径）。body `{ "text", "tab?" }` |
| `POST /api/v1/instances/{id}/page/navigate` | 页内导航（page session 上 `Page.navigate`，保留历史；区别于实例级 navigate 的 new+close 近似）。body `{ "url", "tab?" }`；等 load 至多 25s，未证实 → `loaded:false`（非失败）。若导航触发的是下载而非页面加载（Content-Disposition: attachment 等），页面不会 load：`loaded:false` 且下载在后台进行——改用 `download-wait` |
| `POST /api/v1/instances/{id}/page/back` | 导航历史后退一步（无更早条目 → `409 PAGE_NAV_NO_HISTORY`）。body `{ "tab?" }` |
| `POST /api/v1/instances/{id}/page/forward` | 导航历史前进一步（无更晚条目 → `409 PAGE_NAV_NO_HISTORY`）。body `{ "tab?" }` |
| `POST /api/v1/instances/{id}/page/reload` | 重载当前页（等待语义同 navigate）。body `{ "ignoreCache?", "tab?" }` |
| `POST /api/v1/instances/{id}/page/intercept` | **Fetch 会话层拦截**：规则集整表替换（空 `rules` = 清空 + `Fetch.disable`）。body `{ "rules": [...], "tab?" }`，规则模型见下。CLI：`page intercept-set <ID> --rules <json\|@file>` |
| `GET /api/v1/instances/{id}/page/intercept?tab=` | 拦截状态：各规则命中计数/剩余/活跃 + 干预记录环（最近 200 条，url 已脱敏）+ `liveSince`。CLI：`page intercept-get <ID>` |
| `POST /api/v1/instances/{id}/page/screenshot` | 元素/视口/全页 png 截图（base64）。body `{ "target?", "full?", "tab?" }`；full 与 target 互斥 |
| `POST /api/v1/instances/{id}/page/pdf` | 整页 PDF（base64）。body `{ "landscape?", "printBackground?", "paperWidth?", "paperHeight?", "tab?" }`（英寸，缺省 Letter 8.5×11） |
| `POST /api/v1/instances/{id}/page/diff` | 快照文本 diff：当前 snap ↔ 基线的行级 unified diff。body `{ "tab?", "selector?", "compact?", "depth?", "baseline?" }`——无 baseline = 与该 tab 上次 diff 的快照（滚动基线）比较并更新之；有 = 只比较不更新。响应 `{changed, added[], removed[], counts:{added,removed,unchanged}, diff, baselineCleared?}`；快照超 2MiB 不入基线并标 baselineCleared |
| `POST /api/v1/instances/{id}/page/diff-shot` | 像素 diff。body `{ "tab?", "full?", "baseline" }`（baseline = 基线 png 的 base64，必填）→ 响应 `{differing, ratio, image?, dimensionMismatch?}`；尺寸不一致 → differing + ratio=100 + dimensionMismatch |
| `POST /api/v1/instances/{id}/page/profiler/start` | 启动性能采样（Chrome tracing；常驻不占实例串行锁；**与录屏互斥**——录制进行中 → 409 `PAGE_RECORD_ALREADY_ACTIVE`）。body `{ "tab?", "categories?" }`（数组，缺省全家桶）；重复 → 409 |
| `POST /api/v1/instances/{id}/page/profiler/stop` | 停止采样并落盘 traceEvents JSON（按 start 锚点路由，无 tab 入参）。body `{ "out?" }`（app 主机路径，缺省 `<实例id>-trace.json`）；响应 `{result, path, eventCount, warning?, lagged?}`——`warning` = 事件超 50 万上限丢弃、`lagged` = 事件总线溢出跳过条数，任一存在即 trace 残缺；事件流溢出吞掉完成信号 → 504 `PAGE_PROFILER_INCOMPLETE`（本地状态已终结，重新 start 即可） |
| `POST /api/v1/instances/{id}/page/record/start` | 启动页录屏（screencast 帧流 → ffmpeg 编码；常驻不占实例串行锁；**与 profiler 互斥**——采样进行中 → 409 `PAGE_PROFILER_ALREADY_ACTIVE`）。body `{ "file", "fps?", "cursor?", "tab?" }`——file 必填（app 主机路径，扩展名定容器 .webm/.mp4/.mov…，无扩展名 → 400）；fps 1-60 缺省 30；cursor 合成光标（大视口/高 DPR 下 CPU 不足会报 encoder lag 失败，message 附降 fps/缩视口/关 cursor 提示）；重复 → 409（启动中调 stop 同码「录制正在启动」）；无 ffmpeg → 422（message 附已搜索路径：PATH 与 homebrew/local/snap/linuxbrew/.local/bin 常见目录） |
| `POST /api/v1/instances/{id}/page/record/stop` | 停止录屏并结算产物（按 start 锚点路由，无 tab 入参；编码收尾可能数秒）。body `{ "status?" }`；响应 `{result, path, frames, capturedFrames, fps}`（status=true 附完整终态）；无运行中 → 409 |
| `POST /api/v1/instances/{id}/page/emulate` | 设备仿真（preset / viewport / off 三形态互斥）。body `{ "preset?" \| "viewport"+"userAgent?"+"mobile?"+"touch?" \| "off", "tab?" }` |
| `POST /api/v1/instances/{id}/page/extract` | 表格结构化提取 → `{ columns, rows, coverage, meta }`。body `{ "target?", "tab?" }`（target 缺省 = 主文档最大表格自动发现；详见下文「表格提取」） |
| `GET /api/v1/instances/{id}/page/downloads` | 下载终态记录环（最近 20 条，含已消费——matched 字段区分）；`tab` 给定时按归属过滤：只列归属该 tab 或归属未知（`tab` 为 null）的条目 |
| `POST /api/v1/instances/{id}/page/download-wait` | 等待**下一次**下载完成（命令式等待：先调本端点再触发点击）。body `{ "timeoutMs?"（缺省 30000）, "tab?" }`；只接收归属该 tab 的下载终态（归属 = 触发帧 frameId → tab，归属未知时不过滤），其它 tab 的下载只入环不结算；`filePath` 优先取 Chrome 真实落盘路径（重名时为 `name (1).ext`） |
| `POST /api/v1/instances/{id}/page/upload` | 主机文件设入页面 file input。body `{ "target", "filePath", "tab?" }` |

参数语义：

- **`tab`**：targetId 或唯一前缀（由 `GET .../tabs` 获得）；省略 = 唯一页面
  标签时自动选中，多标签 → `409 PAGE_TAB_AMBIGUOUS`（message 列出全部
  targetId 供显式指定——不猜活跃 tab，避免取错页面）；显式前缀未命中
  → `404 PAGE_TAB_NOT_FOUND`。
- **`hoverScan`**（snap 响应字段）+ 行内 `[hover]` / `[hover-reveal]` 标记（snap
  hover 感知）：被动扫描页面 CSS 规则中的 `:hover` 选择器并静态标记——
  `[hover]` = 该元素是 hover 触发器（hover 它会有效果，菜单类页面优先关注）；
  `[hover-reveal]` = 该元素是 hover 后才显示/变化的可见目标。状态：
  `ok`（完整扫描）/ `truncated`（预算截断：样式表 >32 张、单表 >2MiB、
  提取规则 >256 条、单选择器命中 >1000——部分标记，宁可不完整不静默）/
  `skipped`（无 hover 规则或无样式表）/ `error`（标记桥接等基础设施故障，
  snap 主体不受影响）。已知边界：OOPIF 内样式表不在扫描范围；
  `display:none` 隐藏的 reveal 目标不在 AX 树（hover 后出现，重新 snap 可见）；
  CSS 解析为启发式（`@keyframes`/注释/`:not(:hover)` 已排除，误报由 DOM
  求值兜底——查不到元素的选择器自然无标记）。
- **`target`**：`@eN` 引用（durable，v0.7+：SPA 同文档更新后旧引用仍可用
  ——同节点直接命中，失联时按 role/name 唯一匹配恢复；导航/文档替换后节点死亡
  → `PAGE_REF_STALE`，重 snap 而非对旧引用重试）或 CSS 选择器两种形态。
- **跨域 iframe（OOPIF）**：snap 的 AX 树包含跨域 iframe 内的可交互元素
  （Iframe 节点行下的缩进子树，@eN 连续编号）；@eN 指向帧内元素时 kit 解析链
  自动路由到帧会话（click 的 Input 派发发帧会话，坐标为帧本地；fill/press 的
  DOM/Runtime 命令同路由）。**CSS 选择器仍只查主 frame**（与 BrowserSkill 一致）；
  帧内容换掉后旧帧内 ref 解析失败报 `PAGE_REF_STALE`（durable：不整表失效，
  重 snap）；帧内 hover 标记不适用（后续迭代边界）。同源 iframe 内容本就在
  主树中，无需特殊处理。
- **`state`**：`visible`（缺省）/ `hidden` / `attached` / `detached`；非法 → `400 INVALID_REQUEST`。
- **`timeout`**：时长字符串（`"10s"` / `"250ms"`，裸数字 = 毫秒），缺省 10s；工具级
  预算 = timeout + 5s。
- **`since`**：对话框游标，只返回 `sequence` 严格大于 N 的条目；缓冲上限 32 条。
- **`expression`**（eval）：⚠ **高权限**——可执行任意 JS，仅在 page 原语
  （snap/click/fill/press/wait/html）无法表达时使用。结果序列化：普通对象/数组 →
  pretty JSON 字符串、字符串原样、`undefined`/`null` → `"undefined"`/`"null"`、
  数字/布尔 → JS String 形态。**不可序列化值**不冒充 null/undefined：BigInt/NaN/
  Infinity/-0 → 原样（`"10n"`/`"NaN"`）；`Symbol` 等 Chrome 拒绝按值返回的值 →
  `CDP_COMMAND_FAILED`（message 为 CDP 原文 `… Object couldn't be returned by value`，
  非 `PAGE_EVAL_FAILED`）；DOM 节点 / Map / Set / Date / RegExp / Promise 等宿主对象
  Chrome 以 `{}` 返回（无 subtype/description），与空对象不可区分——已知边界，需要时用
  `page eval` 取其可序列化字段（如 `x.tagName` / `[...m]` / `x instanceof Element`）。
  `[unserializable <type/subtype>: <description>]` 标记仅在 Chrome 提供 subtype/description
  时出现（函数等无 value 的值）；页面抛错 → `500 PAGE_EVAL_FAILED`（message 为异常描述）。
- **`browser`**（raw）：true = 发 browser 级命令（`Target.getTargets`/`Target.createTarget`
  等），不依赖 tab——`tab` 可省或不存在也不报错（实例刚启动/所有 tab 已关闭时
  仍可用），响应 `targetId` 为 null；传了有效 tab 则回显。CDP 拒绝/发送失败 →
  `500 PAGE_RAW_FAILED`。
- **`x` / `y`**（clickxy）：视口 CSS 像素坐标，直接三段鼠标派发，无 locate /
  hit-test（坐标即意图，点错不拦）；非有限数 → `400`。
- **`interval` / `maxClicks`**（loadall）：轮询间隔时长字符串（缺省 `1500ms`）与
  点击上限（缺省 200；预算 = interval × maxClicks + 30s）。达上限仍未消失时
  result 明示 `still present`，由调用方决定是否继续。
- **`text`**（type）：非空文本，直接输入到当前焦点元素（无定位、无校验）——
  整段一次 `Input.insertText`（不逐字符往返，长文本不触工具预算；页面收到 1 次
  `input` 事件），`\n`/`\r`/`\t` 切段处走真按键事件 Enter/Tab（可触发表单
  提交/焦点切换）。

#### Fetch 会话层拦截（intercept）

agent 任务内动态规则（0.8.0 起唯一的网络改写面——原 net-rules 扩展已随 hosts 改走本地代理退役；
跨任务持久的 block/redirect/headers 需求暂无内置支持，`startupArgs` 逃生口可接外部扩展）。**一次性
整表下发、应用本地决策**（requestPaused 事件流内匹配并回应，不逐请求往返
调用方）。规则模型：

```json
{ "rules": [
  { "id": "r1", "match": { "urlPattern": "https://api.foo.com/v1/*", "resourceTypes": ["xhr","fetch"] },
    "action": { "type": "mock", "status": 200, "headers": {"X-Source":"mock"},
                "body": "{\"ok\":true}", "delayMs": 0,
                "allowOrigin": "http://page.example" }, "times": 1 },
  { "id": "r2", "match": { "urlPattern": "*://*.foo.com/*" },
    "action": { "type": "setHeaders", "headers": {"X-Debug-Uid":"42"} } },
  { "id": "r3", "match": { "urlPattern": "https://ads.example.com/*" },
    "action": { "type": "block" } }
] }
```

- **`urlPattern`**：glob（`*` 通配）；须含 scheme
  （`https://…` 或 `*://…`）。透传 CDP `Fetch.enable` patterns 并在应用层
  同 pattern 二次匹配。连续 `*` 编译期折叠（`**` ≡ `*`——折叠后存储
  与下发，CDP urlPattern 对 `**` 行为未定义）；无 `*` 时全串字面匹配
  （`?` 是 query 分隔符不是单字符通配）。
- **`action.type`**：`mock`（不发出真实请求，本地回任意 status/headers/body/
  delay）、`setHeaders`（改写请求头：原头全保留 + 规则头同名覆盖——
  `Fetch.continueRequest` 是替换语义，合并后整体下发）、`block`
  （`Fetch.failRequest` BlockedByClient，页面表现为网络错误）。
- **`action.allowOrigin`**（mock 可选）：CORS 收紧——声明则仅当请求
  `Origin` **精确匹配**（尾 `/` 归一）时 mock 上游才注入
  `Access-Control-Allow-Origin`（回显请求 Origin）+
  `Access-Control-Allow-Credentials: true`；不匹配则不注入（浏览器拒读，
  preflight 也拒绝）。**缺省不声明 = 宽松回显任意 Origin**（loopback 改写
  的跨源可读契约，保持旧行为）。规则显式设置 CORS 头（同名）优先于注入。
- **`action` 的 Content-Type 缺省推断**（mock）：规则未显式设置
  `Content-Type` 且 body 是合法 JSON（含 `null`/数字/字符串字面量）→
  自动 `application/json`（页面与诊断捕获读到 JSON 形态）；显式设置
  优先，非 JSON / 二进制 body 不推断。
- **校验**（`400 INVALID_REQUEST`，message 带规则路径）：`status` 限 2xx ∪
  4xx-599（3xx 重定向/304 不允许——mock 是终态响应）；`delayMs` 0-10000；
  headers **须为对象**（`{"Name":"value"}`；字符串/数组形态显式 400，缺省/null =
  无头）且黑名单（cookie/authorization/origin/content-length/host/`sec-*`/
  `proxy-*`——防规则窃取凭据/破坏连接语义）；`allowOrigin` 须为非空字符串
  （origin 形态，如 `http://page.example`）；`resourceTypes` 白名单见下；
  规则 ≤32、展开 patterns ≤64；`body`（UTF-8 文本）或 `bodyBase64`（二进制）
  二选一。
- **`resourceTypes` 枚举（真机实测口径，务必注意）**：合法值
  `Document / Stylesheet / Image / Media / Font / Script / XHR / Fetch /
  Ping / Other`（输入**大小写不敏感**，内部规范化为 CDP 形态后下发——
  CDP 校验大小写敏感，直接传小写会被 `Fetch.enable` 拒 -32602）。**XHR 与
  Fetch 是合法值且行为级实测可拦 fetch/XHR API 请求**（拦全部请求类型则
  省略 `resourceTypes`）。**勿用 `WebSocket`/`Manifest`/`EventSource`/
  `CSPReport`/`Preflight`/`SignedExchange`**：这些在协议文档的枚举里存在，
  但 0.7.x 内核（CfT 131）真机拒绝（-32602 Unknown resource type）——系统 Chrome 上
  未复核，按同集合保守使用；domain 校验直接 400 并在 message 列合法集。
- **`times`**：命中次数上限，默认 1；`0` = 不限。耗尽后规则失效但可查询
  （GET 披露 hits/remaining/active）。**计数在决策时、执行失败不回滚**：
  `times=1` 的 mock 若 mock 上游初始化失败，journal 记 `failed-then-passed`
  且规则视为已用（重新下发规则集可重置计数）。
- **生命周期**：绑定 page 控制连接——实例重启/断连重连后规则**自动失效**
  （`Fetch.enable` 是 session 级），GET 返回空表 + `liveSince: null` + 提示；
  需要时重新 POST 下发。无规则时零开销（不 `Fetch.enable`，清空即 disable）。
- **决策路径与放行保证**：requestPaused 在事件流内本地决策（不占命令串行
  锁，与 in-flight page 命令并发）；**未命中/耗尽的请求一律 continueRequest
  放行，决策命令失败也裸放行兜底**——启用拦截绝不悬挂页面请求。
- **mock 实现披露**：mock 经本地 loopback 上游改写（`Fetch.continueRequest`
  → `http://127.0.0.1:<port>/m/<token>`，上游注入 CORS 头使跨源可读；
  `allowOrigin` 声明时收紧为精确匹配才注入）——页面 JS 读到的
  `response.url` 是 mock 上游 URL 而非原 URL；0.7.x 内核（CfT 131）上
  `Fetch.fulfillRequest` 存在响应体不交付缺陷（真机实测，系统 Chrome 未复核），故不走该路径。
  preflight OPTIONS 一律 204 空体（`allowOrigin` 不匹配时不带 CORS 放口头，
  预检在收紧声明下同样生效）。
- **干预记录**（GET `journal`）：被 pause 的每个请求一条——`requestId`、
  `url`（脱敏）、`rule`、`outcome`（`mocked` / `headers-set` / `blocked` /
  `passed` / `failed-then-passed` / `stranded`）、`detail`、`ts`；环 200 条。
  放行条目的 `detail` 按最接近命中的维度披露：
  `times exhausted`（url+类型均中但次数耗尽）> `resourceType filtered
  (event=…)`（url 中但事件类型不在规则类型集）> `url unmatched …`
  （CDP pattern 命中但本地 glob 二次匹配未中）；GET 规则表新增
  `action.allowOrigin` 披露（缺省 null）。

```json
// POST .../page/snap 响应（v0.7+ 上游风格行 + @eN 后处理；hoverScan 见下；
// removedRefs 仅在本次快照有旧引用消失时出现）
{ "instanceId": "ins_...", "targetId": "ABC123",
  "text": "- link \"More information...\" @e1 [hover]\n- heading \"Example Domain\"",
  "refs_count": 1, "generation": 2, "hoverScan": "ok", "removedRefs": ["@e3"] }

// POST .../page/click 响应（v0.7+：selector 路径无 tag/text 可供回显，
// 结果串改为选择器 + 顶层视口坐标；fill/press/wait 等同为 result 单行形态）
{ "result": "Clicked \"#save\" at CSS (150, 130)",
  "instanceId": "ins_...", "targetId": "ABC123" }

// 命令期间自动应答了对话框时，成功响应附 dialogs_seen（snake_case 条目，同 dialogs 端点）
{ "result": "Pressed Enter", "instanceId": "ins_...", "targetId": "ABC123",
  "dialogs_seen": [ { "tab_id": "ABC123", "type": "prompt", "message": "名称?",
    "handled": "accepted", "sequence": 1, "default_prompt": "Bob" } ] }

// GET .../page/dialogs?since=1 响应
{ "cursor": 2, "entries": [ { "tab_id": "ABC123", "type": "alert", "message": "m2",
    "handled": "accepted", "sequence": 2 } ],
  "instanceId": "ins_...", "targetId": "ABC123" }

// POST .../page/eval 响应（对象结果 = pretty JSON 字符串形态）
{ "result": "{\n  \"ok\": true\n}", "instanceId": "ins_...", "targetId": "ABC123" }

// POST .../page/html 响应（主产物在 html 字段，可能非常大）
{ "html": "<!DOCTYPE html><html>…</html>", "instanceId": "ins_...", "targetId": "ABC123" }

// POST .../page/clickxy / loadall / type 响应（result 单行形态）
{ "result": "Clicked at CSS (150, 130)", "instanceId": "ins_...", "targetId": "ABC123" }
{ "result": "Clicked \".load-more\" 3 time(s) until it disappeared", ... }
{ "result": "Typed 12 characters", ... }

```

#### 表格提取（extract）的语义契约

- **null ≠ 空串**：`rows` 单元格为 `null` = 该逻辑位无值（被 rowspan/colspan
  合并覆盖，或 aria-colindex 稀疏网格的空位）；`""` = 真实空单元格。
  合并锚点（原始 rowspan/colspan 位置，输出坐标）记录在 `meta.spans`。
- **列名解析**：thead th 优先 → 无 thead 时首行全 th 提升为表头（source=
  `first-row`）→ 生成 `col_N`（source=`generated`）；跨行 thead 产出
  `headerPath`（`path` 字段，如 `["基本信息", "姓名"]`，colspan 组标签继承到
  被覆盖列，rowspan 续行不重复）。
- **coverage 诚实证据**：`datasetComplete` **永不为 true**——`unknown`（无 aria
  行列声明，完整性不可判定）| `incomplete`（aria-rowcount/colcount 超出实际、
  单元格预算 10000 超限整行截断、空 tbody/无数据行——不装作空表，reasons
  给出归因）。`hiddenRowsOmitted` = display:none 被跳过的行数（单独披露，
  不改变 datasetComplete 判定）。
- **aria 表格**：role=table/grid/treegrid 的行按 aria-rowindex 逻辑序输出
 （全部行都声明 rowindex 才排序，部分声明保持 DOM 序）；单元格按
  aria-colindex 放置，缺失列不编造（仅披露 aria-colcount 差值）。
- **嵌套表格**：单元格文本取 textContent（嵌套内表文本会并入外层单元格，
  不再展开内表结构）；CSS 选择器可显式指定内层表格提取。

对话框接管：alert/confirm/prompt/beforeunload 一律自动 `accept: true`（prompt 提交
默认文本，beforeunload = 放行离开）；应答成功才入档，缓冲按 tab 隔离、上限 32 条
FIFO。响应为服务层原样（与 console/network 等端点一致，无额外包裹层）。

## Extensions 扩展

**加载方式（0.8.0）**：正式版 Chrome 已移除 `--load-extension`。实例带 `--enable-unsafe-extension-debugging` 启动，CDP 就绪后经 `Extensions.loadUnpacked` 逐个加载已启用扩展，再经 `Target.createTarget` 打开启动页（content script 对首屏生效）。单扩展失败仅 Activity `extension-load-failed` 告警，不阻断启动。

**实例级扩展选择与卸载闭环**：`system` 扩展始终加载（锁定语义不变，不受实例选择/库级 `enabled` 影响）；`user` 扩展按实例 `extension_ids` 解析——`NULL`（未配置）= 库默认启用（`enabled=true`）的全部用户扩展，`[]` = 不装任何用户扩展，`["ext_..."]` = 仅列入的子集（列入即生效，**不受库级 `enabled` 影响**，即使库级禁用也加载）。实例显式选择是唯一生效权威；库级 `enabled` 收窄为「默认启用」语义，仅作用于未配置实例与新建实例。实例启动时先读上一轮记录的 `installed_chrome_ids` 映射 `{ registryId: chromeId }`，对本轮不再生效的扩展按 chrome id 调 CDP `Extensions.uninstall`（browser 级）：成功记 Activity `extension-uninstalled`（info，摘要数量）；扩展本就不存在（Chrome 不跨进程持久化 unpacked 扩展，重启后对新进程卸载上一轮 chrome id 返回 `could not find extension` / `not found` / `not installed`）视为成功移除，不记失败；其它单条失败记 `extension-uninstall-failed`（warn）；Chrome 不支持该方法（-32601 等）记 `extension-uninstall-unsupported`（warn）并跳过卸载；均不阻断启动。随后加载本轮生效扩展并写回新映射（加载成功记录返回的 chrome id；`already loaded` 仅在上一轮已有同 registry 映射时沿用，否则不猜 id 省略；加载失败不写入）。映射写回失败仅告警，不影响已启动实例。扩展删除时同步清理各实例 `extension_ids` 中的该 id 引用（保留子集顺序与明确 `[]` 配置态，幂等）。**冲突告警**：扩展 manifest 声明了 `proxy` 权限（ZeroOmega / SwitchyOmega 等）时记 Activity `warn` 级 `extension-proxy-conflict`——这类扩展经 `chrome.proxy.settings` 接管实例代理，优先级高于 `--proxy-server`，实例的 hosts 注入对它失效、流量按扩展自己的代理设置走（旧 profile 还会保留 0.7.x 时期在实例内配好的代理模式）；只告警不拦。内置扩展现仅 `environment-label`（页面角标 + 标签页标题前缀 `[环境名 #N] `，窗口级直接看到环境名；角标颜色 = 实例有效身份色（`g1..g8`：实例覆盖色 > 环境色 > 环境 id 哈希，与主题色/头像/系统色标同源；不再有独立全局角标颜色设置），位置仍由 Settings `envLabelPosition` 控制；`net-rules` / `page-diagnostics` 已退役；需要跨任务持久的 block/redirect/headers 可经 `startupArgs` 自行加载扩展）。

全局资源，不属于环境/实例。扩展库 = 全局资产（注册/删除/系统锁定）；**库级 `enabled` = 默认启用**（仅影响未按实例配置的实例与新建实例；实例工作台里可显式勾选覆盖，列入即生效）；**注册/启停只影响之后启动的实例**，不热加载。两类：`system`（内置，锁定）与 `user`（注册本地目录，Direct Mode 只引用路径）。

| 端点 | 说明 |
|---|---|
| `GET /api/v1/extensions` | 列表 |
| `GET /api/v1/extensions/{id}` | 详情 |
| `POST /api/v1/extensions` | 注册：`{ "path": "/abs/path/to/ext" }`（目录须为绝对路径且含合法 `manifest.json`，服务端读出元数据；注册后默认启用；`400` = 相对路径 / 目录不存在 / manifest 非法 / 内置目录；同目录已注册（含已禁用行）→ `409 EXTENSION_ALREADY_EXISTS`，message 携带既有 id；落库为规范化路径） |
| `PATCH /api/v1/extensions/{id}` | `{ "enabled": false }` 设置库级**默认启用**/禁用（仅影响未按实例配置的实例与新建实例；已配置实例显式列入仍生效）。system → `403 EXTENSION_SYSTEM_LOCKED` |
| `DELETE /api/v1/extensions/{id}` | 移除注册项（**不删源文件**；同时清理各实例 `extension_ids` 中的该 id 引用，保留其余顺序与 `[]` 配置态）。system → 403 |
| `GET /api/v1/extensions/{id}/config?environmentId=` | 读运行时配置 → `{ environmentId, config }`（未配置 → `config: null`；省略 query = 全局默认；未知 environmentId → 404）。仅 `configurable: true` 的扩展可读（见下） |
| `PUT /api/v1/extensions/{id}/config?environmentId=` | 写运行时配置（body 即 JSON 对象，整体覆盖；体 ≤64KB；未知 environmentId → 404）。**对新启动实例生效**。仅 `configurable: true` 的扩展可写（见下） |

```json
{ "id": "ext_...", "name": "My Dev Helper", "description": "...", "version": "0.3.1",
  "manifestVersion": 3, "type": "user", "sourcePath": "/Users/x/projects/my-dev-helper",
  "enabled": true, "status": "ready", "configurable": false, "createdAt": ..., "updatedAt": ... }
```

`status` 是读取时按文件系统现状惰性计算的展示值：`ready` / `missing`（目录没了）/ `invalid`（manifest 损坏）。

**config 端点的可用范围（诚实说明）**：仅**内置（system）扩展**可配置，且须在其 `chrome-host.json` 声明 `configFile`；**当前内置扩展均未声明（仅 `environment-label`，配置由全局设置组装），暂无任何扩展可配置**。用户注册的扩展为 Direct Mode（直引源目录，不物化），不支持 `configFile`，`configurable` 恒为 `false`。config 端点为未来内置可配置扩展预留——对现有任何扩展调用都会得到 `400 EXTENSION_CONFIG_INVALID`。

配置形状由扩展自身定义（声明 `configFile` 的物化型扩展把 body 原样写入其 config 文件）；非法 JSON / 非对象 / >64KB（至 64KB+1 字节）→ `400 EXTENSION_CONFIG_INVALID`；超过 64KB+1 字节由 HTTP 层 413 拒绝（非统一 ErrorBody，CLI 报 Protocol → exit 1）。

## Proxy Sets 代理套组

套组 = 一组「本地目录映射（localMap）/ 远程 URL 改写（remoteMap）/ 套组级上游」规则，**按实例绑定**
（`Instance.proxySetId`，一个实例至多一个套组），保存即对绑定的运行中实例热更新。REST / MCP / CLI / GUI 同源。

**求值顺序（对外契约）**：`hosts 命中 > localMap > remoteMap > 套组 upstream > 全局 Settings.upstreamProxy > 直连`。
hosts 永远优先于映射；remoteMap 改写后的目标 host 仍会查 hosts，但不再匹配 map（防环）。

**规则语义**（服务端落库前规范化，两类都兼容 `{match, targetDir}` / `{match, target}`（含 `$1`）glob 形态输入，落库一律规范成结构化）：
- `path` 尾部 `*` = 前缀通配（捕获余量），否则精确匹配；空 = `/*`；不以 `/` 开头补 `/`；远程映射的来源 `/` ≡ `/*`
- **最长前缀优先**（与数组顺序无关；等长保数组序；精确路径比同前缀通配更具体）
- `host` 精确匹配（不支持通配，含 `*` → 400）；`protocol` 空串 = http/https 都匹配；`caseSensitive` 缺省 `true`（host 比较恒不区分大小写，只放宽 path）
- localMap：余量 `%XX` 解码 → 拒 `..` / `.` / `\` / NUL 组件 → `canonicalize` 后必须仍在 `localDir` 内（符号链接逃逸防线）→ 目录取 `index.html`；`localDir` 须 app 主机**绝对路径**，可为单文件（此时余量必须为空）；单文件 ≤ 64 MiB
- remoteMap：保留请求 query、丢 fragment；`targetPath` 尾 `*` 处替换余量；来源通配但 `targetPath` 不以 `*` 结尾 → 目录拼接；`targetProtocol` 空 → `https`
- `upstream`：`{enabled?, scheme: http|socks5, host, port?}` 或 `"scheme://host[:port]"`；缺 port 按 80/1080；启用时覆盖全局（命中 hosts 的流量仍直连不经上游）；`enabled:false` / `null` = 跟随全局

**HTTP 与 HTTPS 的执行层（诚实披露）**：明文 HTTP 的 localMap / remoteMap 在**代理层**完成；HTTPS 走 CONNECT 隧道，
代理看不到 path，由**页面层 CDP Fetch** 完成（与代理层共用同一份 `domain::proxy_rules` 匹配语义，两层行为一致）。
页面层的边界：只覆盖 page 与 iframe 会话，**service worker / worker 发起的请求不经映射**；WebSocket 不在 Fetch
可 pause 的资源类型内；实例必须 Running 且 page 控制连接可建（未运行 / CDP 下发失败只记 Activity warn
`proxy-set-cdp-failed`，不影响代理层已生效的 HTTP 映射）。**首个 document 的逃逸**：新开的 tab（`POST /tabs` 带 url、
`window.open`）、启动页与重启后恢复的会话标签，其首个 document 请求早于页面层武装（attach 钩子要等
Page/DOM/CSS.enable 等整条链跑完才 `Fetch.enable`——早武装会让导航中的会话自锁 15s），不经映射；同一 tab 的后续导航 / 刷新与子资源正常——要让首个导航就命中，
先开 tab、等页面层武装（attach 握手在毫秒级，标签仍在加载时可能稍慢）再 `page navigate`。
remoteMap 改写后浏览器重发目标 URL（`response.url` 变为改写后 URL，地址栏仍是来源 URL）；localMap 命中时
**URL 保持不变**（`Fetch.fulfillRequest` 直回文件字节，相对路径资源照常解析，不走回环端口）；命中请求的响应带
`X-Chrome-Host-Local-Map: 1`。套组级 upstream 对 HTTP 与 HTTPS 都生效（只在代理层）。清空套组（解绑）= 对已开会话
即时清掉页面层映射、新连接即时回到 hosts + 全局上游；已在传输中的连接不重连。页面层的决策证据在
`GET /page/intercept` 的 `journal`（`outcome` = `local-map` / `remote-map` / `passed`）与 `proxyMaps` 披露块。

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET /api/v1/proxy-sets` | 套组列表（数组直接返回，与 `/instances` 同风格）。元素 `{id, name, localMaps[], remoteMaps[], upstream, createdAt, updatedAt}`，规则以**规范形态**回显（含 `enabled:false` 的条目，供 GUI 重新启用） |
| `PUT /api/v1/proxy-sets` | 新建（`id` 缺 → `201`）或**整组替换**（`id` 有 → `200`；未给的字段 = 清空，没有「只改一类」的局部语义）。body `{id?, name, localMaps?, remoteMaps?, upstream?}`。响应 `{set, appliedTo, httpsOnly, needsRestart}`，`appliedTo` = 本次变更已全部生效的运行中实例 id（代理在跑、两层都已推；未运行的不在内）；`httpsOnly` = 运行中但未经代理的实例 id（启动时无 hosts 且未绑定套组，Chrome 不带 `--proxy-server`）：HTTPS 映射已生效、明文 HTTP 映射与套组级上游 restart 后才生效；`needsRestart` = 本次不生效、restart 后才生效的实例 id（代理未运行且页面层无可下发或下发失败）；三者互斥。错误：规则非法 → 400 `INVALID_REQUEST`（message 列字段路径如 `localMaps[0]`）；`upstream` 非法 → 400 `UPSTREAM_PROXY_INVALID`；同名 → 409 `PROXY_SET_NAME_CONFLICT`；带 id 但不存在 → 404 `PROXY_SET_NOT_FOUND` |
| `DELETE /api/v1/proxy-sets/{id}` | 删除。仍被实例绑定 → 409 `PROXY_SET_IN_USE`（message 列出实例 id，最多 5 个 + 剩余计数；先在各实例 `PATCH proxySetId: null` 解绑）。不存在 → 404 `PROXY_SET_NOT_FOUND`。返回 `{deleted: true, id}` |

`Instance` 增加 `proxySetId: string | null`（`null` = 未绑定）。

```json
// PUT /api/v1/proxy-sets
{
  "name": "离线包 + CDN",
  "localMaps": [{ "protocol": "http", "host": "example.com", "path": "/app/*", "localDir": "/abs/dist", "caseSensitive": true }],
  "remoteMaps": [{ "protocol": "https", "host": "api.example.com", "path": "/v1/*", "targetProtocol": "https", "targetHost": "staging.example.com", "targetPath": "/v1/*" }],
  "upstream": { "enabled": true, "scheme": "http", "host": "127.0.0.1", "port": 8899 }
}
// → 201 { "set": { "id": "ps_…", … }, "appliedTo": ["ins_a"], "httpsOnly": ["ins_b"], "needsRestart": [] }

// PATCH /api/v1/instances/ins_b  body { "proxySetId": "ps_…" }
// → 200 { "instance": { … }, "proxySetApplied": "https-only" }   // ins_b 运行中但未经代理：https 映射已生效，明文 http 映射与上游 → instance restart 后生效
```

**热更新语义**：保存套组 → 对绑定该套组的运行中实例推 maps + 套组级上游（代理层，hosts 不动）与 HTTPS maps（页面层）；
`PATCH /instances/{id}` 改绑定 → 同一推送路径；hosts 热更新（`PATCH /environments/{id}` / `hosts/refresh`）只换 hosts、
不碰 maps，但对绑了套组的实例会把新的 hosts 跳过集合重推到页面层（hosts 永远优先于映射）。三者字段级独立，互不覆盖。
实例 `start` / `restart` 时代理层与页面层都按当前绑定现编译（置 running 后下发页面层）。
**「运行中」≠「已热更新」**：启动时环境无 hosts 且未绑定套组的实例不起代理（Chrome 不带 `--proxy-server`），代理层推不动——
套组含 maps 时 HTTPS 映射已在页面层生效，进 `httpsOnly` / 回 `proxySetApplied: "https-only"`（记 Activity
`proxy-set-https-only`）；套组只有上游、或页面层下发失败时什么都不生效，进 `needsRestart` / 回 `"needs-restart"`
（记 Activity `proxy-set-needs-restart`）。要让它吃到明文 HTTP 映射与套组级上游必须 `restart`。
代理端口分配会避开全局与各实例级回环上游端口；实例级回环上游指向任一运行中代理端口（含自己）→ 400 `UPSTREAM_PROXY_INVALID`。

## Settings 应用设置

| 端点 | 说明 |
|---|---|
| `GET /api/v1/settings` | 读取。0.8.0 新增 `chromePath`（空 = 自动探测；非空须为已存在的文件，改后需重启应用生效）与 `upstreamProxy`（上游代理，见下） |
| `PUT /api/v1/settings` | 部分更新（只更新传入字段） |

```json
{ "developerMode": true, "envLabelPosition": "top-right",
  "defaultStartUrl": "https://example.com",
  "remoteAccessEnabled": false, "remoteAccessSshTarget": "", "remoteAccessToken": "",
  "chromePath": "", "upstreamProxy": "http://127.0.0.1:8899",
  "instanceThemeColor": "on", "hostsStartupPolicy": "strict" }
```

**环境标识（`environment-label`）**：位置由 `envLabelPosition` 控制；角标颜色不再有独立全局设置，跟随环境/实例身份色（见上方 `color` 与 `PATCH /instances/{id}/color`）。旧客户端仍传 `envLabelColor` 会被忽略（不报错）；旧版本数据库残留的 `env_label_color` 键不读不写、无害。

**`upstreamProxy`（0.8.0，上游代理）**：实例带 hosts 规则启动时 Chrome 以 `--proxy-server` 接入实例本地代理，**未命中 hosts 的流量**与 **hosts 源拉取**经该上游出去（`http://host[:port]` / `socks5://host[:port]`，由上游解析域名）；**命中 hosts 的流量永远直连映射 IP，不经上游**。为空 = 直连（系统代理设置不自动跟随——带 hosts 的实例不再使用系统代理，这是与无 hosts 实例的行为差异；本机靠代理工具/VPN 分域 DNS 出网时配置此项）。PUT 保存即生效：运行中实例的新连接与之后的 hosts 拉取立即切换，无需重启。非法值 → `400 UPSTREAM_PROXY_INVALID`。

**`instanceThemeColor`（`"on"` 默认 / `"off"`）**：实例级辨识主题色开关；`on` 时按实例有效身份色（实例覆盖色 > 环境 `color` > 环境 id 哈希派生）写入 Chrome 主题（`--install-autogenerated-theme` + profile `autogenerated.theme.color`），`off` 时不追加强制主题参数/不写 theme prefs（Profile 名、头像与系统色标照旧）。非法值 → 400。

**`hostsStartupPolicy`（远程 hosts 启动策略）**：`strict`（默认）| `fallback-cache`，白名单校验（非法 → `400 INVALID_REQUEST`）。`strict`：实例启动时 remote hosts 拉取/解析失败（`HOSTS_FETCH_FAILED` / `HOSTS_EMPTY` / `HOSTS_SOURCE_INVALID`）即启动失败（现状）；`fallback-cache`：改用该实例 DB 中上次成功解析的 `host_rules` 快照启动，Activity 记 warn 级 `hosts-fallback-used`（message 含原错误摘要，经脱敏不含凭据），若快照为空/损坏仍按原错误失败。修改对之后的启动生效。

远程接入三字段（v0.2+）：`remoteAccessEnabled` 开关（开启 ⇒ `remoteAccessSshTarget` 恒非空，服务端校验）；`remoteAccessToken` 只读呈现（首次开启自动生成，轮换走 `POST /api/v1/remote-access/token`，不接受 PUT 写入）。

## 内核（系统 Google Chrome）

0.8.0 起应用**不自管内核**：使用本机已安装的 Google Chrome（自动探测默认安装路径 + `which`；Settings `chromePath` 可指定可执行文件，覆盖路径不存在时直接报错不回退探测）。旧版 `<app_data>/kernel/` 目录首次启动自动清理。

| 端点 | 说明 |
|---|---|
| `GET /api/v1/kernel/status` | 定位结果（沿旧路径名，`kernel/*` 下载/取消端点已移除） |

```json
{ "found": true, "path": "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "version": "142.0.7444.60", "source": "detected" }
```

`source`：`settings`（chromePath 指定）/ `detected`（默认路径或 which 探测到）；未找到 → `{ "found": false, "path": null, "version": null, "source": null }`，此时创建实例返回 `500 KERNEL_NOT_READY`（message 含排查提示）。`version` 由 `<binary> --version` 解析，执行失败为 `null`（不阻断）。

## Events 事件流（SSE）

`GET /api/v1/events`（`text/event-stream`）：服务端推送业务事件——与 `GET /environments/{id}/activity`
同源（`Activity::record` 落库行），但为**订阅**形态：事件发生即推送，无需轮询。

| 端点 | 说明 |
|---|---|
| `GET /api/v1/events` | 事件流。`event:` 为事件名（下表），`data:` 为落库行同款富 JSON（比 Tauri 事件多 `level`/`ts`/`targetId`） |

```json
// data 载荷（AppEvent 行）
{ "ts": 1710000000000, "level": "info", "event": "instance-started",
  "environmentId": "env_...", "targetId": "ins_...", "message": "" }
```

```bash
curl -N http://127.0.0.1:17890/api/v1/events      # 挂住订阅（-N 禁用缓冲）
# 另一终端 create instance 后依次收到：
# event: instance-created
# data: {"ts":...,"level":"info","event":"instance-created",...}
# event: instance-started
# data: {...}
```

事件清单（`event:` 值）：

| 类别 | 事件 |
|---|---|
| 环境 | `environment-created` · `environment-updated` · `environment-deleted` · `hosts-resolved`（实例启动时，message 为映射条数） · `hosts-refreshed` · `hosts-fetch-failed`（warn：应用启动后的后台 hosts 刷新失败，代理继续用上次快照；或启动重挂时源不可达） · `hosts-update-skipped`（warn：热更新有存活实例因启动时无 hosts 而未生效，需 restart） · `hosts-fallback-used`（warn：`hostsStartupPolicy=fallback-cache` 下启动时 hosts 解析失败，改用实例快照启动，message 含原错误摘要） |
| 实例 | `instance-created` · `instance-started` · `instance-stopped` · `instance-error`（**error 级**，message 为 `CODE: 原因`，如 `HOSTS_FETCH_FAILED: …`） · `instance-deleted` · `instance-crashed`（keep-alive 捕获） · `extension-load-failed`（warn） · `extension-proxy-conflict`（warn：加载的扩展声明了 proxy 权限，会覆盖实例代理） |
| 登录态 | `login-profile-changed` · `session_cookies_exported`（实例停止时导出 N 条） · `session_captured_from_instance`（按策略/显式固化新代） · `session_promote_failed`（自动升级失败，warn） · `session_restored`（回滚到历史代） · `session_reset`（清空身份层） |
| 远程接入 | `tunnel_state_change` · `remote_access_token_rotated`（令牌轮换） |
| CDP 会话 | `cdp_session_created` · `cdp_session_expired` |

行为语义：

- **心跳**：空闲时每 15s 发 `: ping` 注释行（SSH 隧道/代理空闲掐连的兜底）。
- **滞后**：订阅者消费过慢（服务端环形缓冲 256 条被冲掉）时收到 `: lagged n` 注释行，
  丢弃的只是该订阅者的追赶窗口，不影响其他订阅者与事件落库。
- **断开**：客户端断开即自动退订（无泄漏）；重连后从当下开始接收，**历史不回放**
  （需要历史走 activity 查询）。
- **鉴权**：17890 免鉴权；17891 与其余 API 相同的 Bearer token 中间件覆盖。

## Health 健康检查

`GET /api/v1/health`（v0.1.5+）：探活 + 诊断数据源。

```json
{
  "version": "0.1.5", "ok": true,
  "checks": [
    { "name": "database", "ok": true, "detail": "SQLite 完整性校验通过（integrity_check: ok）", "suggestion": null },
    { "name": "kernel", "ok": true, "detail": "Google Chrome 142.0.7444.60 就绪: /Applications/Google Chrome.app/Contents/MacOS/Google Chrome（来源：detected）", "suggestion": null },
    { "name": "directories", "ok": true, "detail": "2 个数据目录均存在且可写", "suggestion": null },
    { "name": "extensions", "ok": true, "detail": "共 1 个扩展注册，0 个状态非 ready", "suggestion": null },
    { "name": "remote_access", "ok": true, "detail": "未启用", "suggestion": null }
  ],
  "counts": { "environments": 2, "instances": 1, "running": 0, "extensions": 1 },
  "hostId": "6f1c2d8e-3b7a-4c55-9d21-0a8e7f6b5c4d",
  "dataDir": "/Users/example/Library/Application Support/com.chromehost.dev"
}
```

五项检查（固定顺序）独立执行不短路；失败项 `ok: false` 且 `suggestion` 给出建议动作：

| name | ok 条件 | 不 ok 的典型场景 |
|---|---|---|
| `database` | 连接池可用 + `PRAGMA integrity_check` = ok | 库文件损坏 |
| `kernel` | 系统 Google Chrome 可定位（detail 含版本/路径/来源 `settings`/`detected`） | 未安装 / `chromePath` 指向失效 |
| `directories` | 数据根目录 + environments 目录存在且可写（探测写删临时文件） | 权限/磁盘问题 |
| `extensions` | 全部注册行 status = ready（status 按目录现状惰性刷新，与 `GET /extensions` 同口径） | 源目录被移走（missing）/ manifest 损坏（invalid） |
| `remote_access` | 未启用 → ok；已启用且 `connected` 且本机落地监听器就绪 → ok | connecting / reconnecting / unsupported / connected 但 17891 未就绪 |

**同机判定**：`hostId` 是应用数据目录内 `host-id` 文件的内容（每次启动重生成的随机 UUID，非凭证）；客户端读**本地** `<dataDir>/host-id`，与 `hostId` 相等即为与应用同机（本地文件路径可直接用于 `page upload` 等主机侧操作），读不到或不等即为远程；读不到也包括数据目录对当前用户不可读——同样按远程处置（路径不可互换）。`chrome-host status` 把这个比对结果输出为 `sameHost`（`--json` 同名字段）。

## 远程接入（Remote Access）

面向云桌面 / 远程机器上的 AI Agent：应用守护一条 SSH 反向隧道（唯一转发
`-R 17890 → 本机 17891`），远程机器上的客户端访问**自己的** `127.0.0.1:17890`
即等价于访问本机 API。凭证两级：

| 层 | 凭证 | 作用域 |
|---|---|---|
| 控制面（REST / MCP） | Bearer token（Settings 页生成/轮换） | 全部 API |
| 数据面（CDP 代理 `/cdp/*`） | 会话 key（URL 路径内） | 单实例 + 30 分钟 |

| 端点 | 说明 |
|---|---|
| `GET /api/v1/remote-access/status` | 隧道实时状态：`{ enabled, target, state: disabled/connecting/connected/reconnecting/unsupported, lastError, since, pid, restarts, landingReady }`。`unsupported` = 主机平台不支持隧道（Windows，不 spawn 不重试）；`landingReady=false` 且 `connected` = 本机 17891 落地监听器未就绪（被占用），远端流量不会到达本应用 |
| `POST /api/v1/remote-access/token` | 轮换访问令牌（旧令牌立即失效；同时清空全部活跃 CDP 会话） |
| `POST /api/v1/instances/{id}/cdp/sessions` | 发放 CDP 会话（见 Instances 节） |
| `GET /cdp/{ins}/{sid}/json*`、`WS /cdp/{ins}/{sid}/devtools/*` | CDP 会话代理（白名单端点；变更类不代理。`devtools/` 路径段含空段/`.`/`..`/`%` 一律 400） |

主机平台：隧道守尸包裹依赖 `/bin/sh` + socketpair + 进程组，**仅 macOS / Linux 主机**可开启远程接入（Windows 主机 `PUT settings remoteAccessEnabled=true` → 400 `REMOTE_ACCESS_UNSUPPORTED`；数据目录迁移带来的已开启状态在 status 中如实报 `unsupported`）。云桌面 / 远程机器侧平台不限。

安全边界注意：实例自身的 CDP 端口（`--remote-debugging-port`，带 `--remote-allow-origins=*`）仅绑本机回环，但对**本机进程与网页不设防**——远程接入的 Bearer / 会话 key 保护的是 17890/17891 这一层，不覆盖本机直连实例 CDP。

远程探活三态（CLI 退出码）：连接拒绝 = 隧道断或应用停（exit 8）；`401 UNAUTHORIZED` = **隧道与应用均在线**、仅凭证问题（CLI exit 10）；正常 = exit 0。

典型远程闭环（目标机器上）：

```bash
export CHROME_HOST_TOKEN=<Settings 页令牌>   # 经桌面应用「云桌面 CLI」安装的 CLI 已自带令牌文件，此行可省
chrome-host status                                          # exit 0 = 隧道+应用在线
chrome-host instance cdp-session <ins_id> --quiet           # 输出代理 URL
CDP_BASE=$(chrome-host instance cdp-session <ins_id> --quiet) # 交给任意 CDP 客户端使用
```

## 错误码总表

| HTTP | code | 场景 |
|---|---|---|
| 400 | `INVALID_REQUEST` | 请求体校验失败（含非代理端点访问 `/cdp/*`；含代理套组规则非法：host 通配 / `localDir` 非绝对路径 / `path` 中间 `*` / 条数超 32 / `$2` 及以上 / `proxySetId` 空串或缺失）；page 族非法 CSS/XPath 选择器（click/fill/press/hover/scroll/drag/select/check/tap 的 `Invalid selector`、wait 的 `selector 非法`——语法错误 ≠ 元素不存在，修选择器而非重 snap） |
| 400 | `HOSTS_SOURCE_INVALID` | hosts 配置非法：`hostsSourceType` 非 local/remote、remote 源缺 url / url 非法、local 源调用 refresh（含 remote 源未配 url 时调用 refresh）；**源内容为坏 JSON 语法 / JSON 无受支持包装 / 条目数超 50,000**（本地与远程同码，创建、更新、启动、refresh 同语义） |
| 400 | `REMOTE_ACCESS_TARGET_INVALID` | 开启远程接入时 SSH 目标缺失/非法（含空白、`-` 开头、超长；已开启时置空） |
| 400 | `REMOTE_ACCESS_UNSUPPORTED` | 主机平台不支持远程接入隧道（Windows 主机开启 `remoteAccessEnabled=true`；隧道仅支持 macOS / Linux 主机） |
| 400 | `EXTENSION_CONFIG_INVALID` | 扩展配置写入非法（非 configFile 扩展 / 非 JSON 对象 / >64KB） |
| 400 | `CHROME_PATH_INVALID` | Settings `chromePath` 指向的文件不存在或是目录 |
| 400 | `UPSTREAM_PROXY_INVALID` | Settings `upstreamProxy` 或套组 `upstream` 非 http/socks5、缺主机、端口 0、带路径/查询串或账号密码；回环上游指向运行中实例的代理端口（会形成回环） |
| 500 | `HOSTS_EMPTY` | hosts 源自身为空（local 文本无有效行 / remote 返回空 body / JSON 包装解析后 0 条有效条目）；创建、更新、启动、refresh 同码 |
| 500 / 409 | `PROXY_PORT_UNAVAILABLE` | 实例本地代理端口 bind 失败（500）；端口与上游代理端口冲突（409）。启动预检被占用时**自动换端口**不再报错 |
| 401 | `UNAUTHORIZED` | 17891 访问缺少/错误 Bearer token（隧道与应用均在线的信号） |
| 404 | `SESSION_NOT_FOUND` | CDP 会话不存在或已过期（30 分钟），或实例与会话不匹配 |
| 403 | `EXTENSION_SYSTEM_LOCKED` | 内置扩展不可启停/移除 |
| 409 | `EXTENSION_ALREADY_EXISTS` | 扩展目录已注册（`POST /extensions` 对同目录重复注册；含已禁用行。CLI `extension add` → exit 4） |
| 404 | `ENVIRONMENT_NOT_FOUND` / `INSTANCE_NOT_FOUND` / `EXTENSION_NOT_FOUND` | 资源不存在 |
| 409 | `ENVIRONMENT_HAS_RUNNING_INSTANCES` | 删环境前须 stop-all |
| 409 | `INSTANCE_NAME_CONFLICT` | 创建实例时 `name` 与同环境既有实例重名（NULL 不参与唯一约束） |
| 404 | `PROXY_SET_NOT_FOUND` | 代理套组不存在：`PUT /proxy-sets` 带 id 但不存在 / `PATCH /instances/{id}` 绑定不存在的套组 / 删除不存在的套组 |
| 409 | `PROXY_SET_IN_USE` | `DELETE /proxy-sets/{id}` 时仍有实例绑定该套组（message 列实例 id；先解绑） |
| 409 | `PROXY_SET_NAME_CONFLICT` | 代理套组重名（新建 / 替换改名撞已有名） |
| 409 | `INSTANCE_ALREADY_RUNNING` | 重复 start；删除运行中实例 |
| 409 | `INSTANCE_NOT_RUNNING` | 对停止实例 open/stop/焦点操作 |
| 409 | `DIAGNOSTICS_UNAVAILABLE` | 诊断查询（console/network/network-body/screenshot/har/metrics）：实例已停止/错误（启动中返回空投影且 `live: false`）、常驻连接未就绪、截图超时（页面可能处于后台未渲染），或无 http(s) 页面目标 |
| 404 | `NETWORK_BODY_NOT_FOUND` | body 分页读：requestId 不在诊断环内（可能被环容量挤出，或实例/应用重启；环为进程内态） |
| 409 | `NETWORK_BODY_UNAVAILABLE` | body 分页读：条目在环内但 bodyState 不可读（mime/timeout/no-data/not-text/not-finished/redact-failed/evicted） |
| 409 | `PROFILE_IN_USE` | 快照操作进行中，或遗留登录浏览器（旧版本 launch 遗留）运行中 |
| 409 | `SESSION_CAPTURE_FAILED` | 从实例捕获登录态失败（实例目录无导出文件，或导出 Cookie 为空）；或来源无登录数据（传统 capture 的母本为空 / 不存在，实例 profile 无白名单文件） |
| 500 | `PROFILE_SNAPSHOT_FAILED` | 登录态文件层固化失败：复制 / 临时目录 IO 失败（已回滚，母本维持固化前状态），或遗留登录浏览器未能退出 |
| 404 | `SESSION_GENERATION_NOT_FOUND` | session/restore 目标历史代不存在 |
| 400 | `PAGE_KEY_UNKNOWN` | page press 键名不认识（支持命名键/单字符/组合键） |
| 404 | `PAGE_TAB_NOT_FOUND` / `PAGE_REF_NOT_FOUND` / `PAGE_ELEMENT_NOT_FOUND` | page 族：tab 路由未命中 / @eN 引用不在上次 snap 表 / 选择器未命中 |
| 409 | `PAGE_TAB_AMBIGUOUS` / `PAGE_SERVICE_UNAVAILABLE` | page 族：tab 前缀多匹配，或省略 tab 且存在多个页面标签（message 列出全部 targetId）/ 实例未运行或无 CDP 端口或 downloads 目录不可创建（message 披露路径与原因） |
| 409 | `PAGE_REF_STALE` / `PAGE_TARGET_MOVED` | @eN 引用节点死亡且恢复无果（durable 语义，重 snap）/ 引用节点不再可解析 |
| 409 | `PAGE_ELEMENT_BLOCKED` / `PAGE_FILL_VALUE_MISMATCH` / `PAGE_WAIT_TIMEOUT` | 点击点被遮挡 / fill 回读不一致（写入可能已部分生效，先观察再决定）/ 等待超时 |
| 409 | `PAGE_NAV_NO_HISTORY` | page back/forward 已在导航历史边界（无更早/更晚条目） |
| 409 | `PAGE_PROFILER_ALREADY_ACTIVE` / `PAGE_PROFILER_NOT_RUNNING` | profiler 重复 start / 录制进行中时 start（两者互斥）/ stop 时无运行中采样（含从未 start、已 stop、连接重建或锚点 tab 关闭致运行态废弃——message 披露具体路径） |
| 409 | `PAGE_RECORD_ALREADY_ACTIVE` / `PAGE_RECORD_NOT_RUNNING` | record 重复 start（含启动中调 stop「录制正在启动」）/ 采样进行中时 start（两者互斥）/ stop 时无运行中录制（废弃路径同 profiler，message 披露） |
| 409 | `PAGE_FOCUS_FAILED` / `PAGE_FILL_FOCUS_LOST` | page press/fill 焦点失败 / 页面在 fill 过程中抢走焦点 |
| 504 | `PAGE_PROFILER_INCOMPLETE` | profiler stop 事件收集期事件总线溢出吞掉完成信号——trace 不完整未落盘，本地运行态已终结（重新 start 即可；与 `PAGE_TOOL_TIMEOUT` 超时=tracing 仍 active 可重试严格区分）。边界：若 tracingComplete 被溢出吞掉后页面仍持续产生 CDP 事件（动画/滚动页），无进展超时不触发，stop 会以 30s `PAGE_TOOL_TIMEOUT` 结束并**保留运行态**，可重试 stop |
| 422 | `PAGE_ELEMENT_NOT_VISIBLE` / `PAGE_ELEMENT_DISABLED` / `PAGE_TARGET_NOT_FILLABLE` | 元素不可见 / 元素被禁用（v0.7+ kit 解析链） / fill 目标不可编辑 |
| 422 | `PAGE_RECORD_NO_FFMPEG` | 录制前置 ffmpeg 探测失败（message 带安装提示 brew/apt install ffmpeg + 已搜索路径） |
| 422 | `PAGE_SCREENSHOT_TOO_LARGE` | 元素截图区域超 Chrome 光栅面上限（16384 设备像素 ÷ DPR）——元素路径不截断（全页路径超限是截断 + `truncated:true`，语义不同），缩小选择器范围或改用全页 |
| 500 | `PAGE_ACTION_FAILED` | page 工具链未分类失败（v0.7+ kit String 错误兜底，message 原文透传） |
| 422 | `PAGE_EMULATE_UNKNOWN_PRESET` / `PAGE_EXTRACT_NOT_A_TABLE` | 未知仿真预设 / extract 目标非表格（仅接受 table/[role=table\|grid\|treegrid]） |
| 422 | `PAGE_TARGET_NOT_FILE_INPUT` / `PAGE_UPLOAD_PATH_INVALID` / `PAGE_UPLOAD_FILE_TOO_LARGE` | upload 目标非 input[type=file] / filePath 非绝对路径或经符号链接或非普通文件 / 超 100MB 上限 |
| 404 | `PAGE_UPLOAD_FILE_NOT_FOUND` | upload 的主机文件不存在 |
| 409 | `PAGE_DOWNLOAD_TIMEOUT` | download-wait 窗口耗尽且无终态证据（有下载在进行中会在 message 披露；与失败严格区分） |
| 500 | `PAGE_DOWNLOAD_FAILED` | 下载终态 = interrupted/canceled（或文件名不安全被拒）——下载了但失败 |
| 500 | `PAGE_DISPATCH_FAILED` | Input 派发失败——MouseEvent（click/drag）/ KeyEvent（press）/ TouchEvent（tap）/ insertText（fill/type）全部同码（message 附 effect_state：`none`=未发出可重试 / `unknown`=已发出禁盲目重试；kit 链不外露失败相位，一律保守 unknown；`page type` 中途失败披露「已插入 N/M 段」） |
| 500 | `PAGE_RAW_FAILED` | page raw 透传命令被 Chrome 拒绝或发送失败（message 附方法名与 CDP 原文；不是 Input 派发语义，无 effect_state） |
| 422 | `PAGE_SELECT_NO_OPTION` / `PAGE_SELECT_NOT_SELECT` | select：选项未命中（message 列出可用项） / 目标非 select 或 role=combobox/listbox 控件 |
| 409 | `PAGE_SELECT_AMBIGUOUS` / `PAGE_DRAG_CROSS_FRAME` | select 多候选匹配 / drag 两端点在不同帧 |
| 500 | `PAGE_EVAL_FAILED` / `CDP_COMMAND_FAILED` | page 工具页内 eval 失败 / CDP 发送失败 |
| 500 | `PAGE_NAV_FAILED` | page navigate 导航失败（`Page.navigate` 响应 errorText，`net::ERR_*` 族——与 `loaded:false`「已开始未证实」严格区分） |
| 504 | `PAGE_TOOL_TIMEOUT` | page 工具超出预算（常规 30s；wait = 用户 timeout + 5s） |
| 409 | `CDP_PORT_UNAVAILABLE` | 实例 start 时 CDP 端口被外部进程占用；create 时落库前预检被占同样返回 409（不留实例行） |
| 500 | `CDP_PORT_UNAVAILABLE` | 创建实例时端口窗口耗尽（9222–9421 全部不可用） |
| 500 | `KERNEL_NOT_READY` | 未找到系统 Google Chrome（默认路径与 `which` 均未命中），或 `chromePath` 指向的路径不存在/是目录 |
| 500 | `INSTANCE_START_FAILED` | 启动失败且进程已回收：CDP 端口未在超时内就绪 / 启动页打开失败 / 置 running 落库失败（Activity `instance-error` 为 error 级，message 含 `CODE: 原因`） |
| 500 | `CDP_CONNECTION_FAILED` / `HOSTS_FETCH_FAILED` / `HOSTS_EMPTY` | CDP 连接失败 / hosts 拉取失败 / hosts 源为空（同上留痕） |
| 500 | `INTERNAL_ERROR` | 未分类（附 message） |

## 接入注意事项

1. **依赖 `code` 不解析 `message`**——message 是给人看的，措辞可能调整；code 与 HTTP 状态码是稳定契约。
2. **`POST .../instances` 非幂等**——重试前先 `GET /instances/{id}` 或按环境列表判重，否则会堆积实例。
3. **409 是状态机信号**——按语义处理（先 stop 再删、先关浏览器再 capture），不是可盲目重试的错误。
4. **创建实例可能长阻塞**——首次拉起 Chrome + CDP 就绪等待（≤10s）；集成方设置作业级超时。
5. **CORS 为 Origin 白名单**（仅 GUI webview 与本地 dev vite 源）——本机网页不再能跨源读此 API；无 Origin 头的客户端（curl/CLI/MCP）不受影响。仍请勿将 17890/17891 端口做端口转发/容器映射暴露到本机之外；远程接入只经应用自身守护的 SSH 隧道（目标机器回环 ≡ 本机回环，与手工隧道同语义）。
6. **前端即第一接入方**——chrome-host GUI 自身全部走这套 API（Tauri IPC 只做窗口/托盘壳），遇到行为疑问可直接参照前端 `src/api/` 的调用方式。GUI 对 create/start/restart/stop/delete 类长操作等待上限 2 分钟、其余请求 15 秒（前端超时，后端操作照常执行）；其它接入方不受此限制。
