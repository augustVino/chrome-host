# 核心概念

## 环境与实例

**环境（Environment）= 一份配置**：hosts 配置源、keepAlive 开关、启动参数、登录态快照、环境身份色。环境本身不运行浏览器。扩展库是**全局资产**（注册一次、所有环境可用），不属于环境或实例，见下文「扩展」。

**实例（Instance）= 环境的一次隔离运行**：

- 独立 `user-data-dir`（Profile、Cookie、localStorage 全隔离）；
- 独立 CDP 端口（本机 `9222` 起动态分配，实例重启可能变化——每次现查，不要缓存）；
- 可选名字（创建时传入，同环境内唯一；多任务并行时按名锚定，见下文「实例命名」）；
- 独立 Chrome 进程。实例数据随 profile 目录保留，直到显式删除实例。

同一环境可以同时开多个实例，互不串扰；停止实例释放进程与端口，数据保留。

### 实例命名

多任务并行时按名锚定实例，比记 `ins_` id 省心：

- **创建**：`instance create <envId> --name <任务名>`（REST body `{ "name": "checkout-e2e" }`）；名字 1-64 字符、非纯空白，**同环境内唯一**（重名 → 409 `INSTANCE_NAME_CONFLICT`）；不命名完全合法；
- **按名引用**：CLI 的实例命令吃 id **或** name（name 全局唯一命中时自动解析），如 `instance stop qa任务A`；
- **同名跨环境消歧**：按名引用命中多个环境的同名实例 → exit 2 列出候选，改用 id。

## 登录态快照（Login Profile）

针对「每个实例都要重新登录」的痛点，**实例即登录源**（0.2.3 起；独立「母本登录浏览器」已于 0.3.0 移除）：

1. 在该环境的**实例里完成登录**；
2. **停止实例**（`instance stop` 或直接关窗口）；
3. 登录态**自动保存**：实例 profile 里的文件层（Cookie 库 / Login Data / localStorage / IndexedDB）固化为环境母本，运行时 Cookie（含 Chrome 从不落盘的 **session cookie**）写入环境 Cookie 保险库；
4. 之后在该环境创建的每个实例启动时**自动克隆文件层 + 注入保险库 Cookie**，启动即免登录。

两层都可回滚：`env session-restore <envId> <gen>` 回滚 **Cookie 保险库**到历史代（仅保留最近 5 代；**只回滚 Cookie 层，文件层保留当前**）；整体清空用 `login-profile reset`。

回写策略 `sessionCapture`（`env create/update --session-capture`）：

- `first-login`（默认）：仅环境**首次**有登录数据时自动保存一次；之后的实例退出不再覆盖母本（防登出测试 / 并行实例污染）。要更新基准用 `login-profile capture <envId> --from <insId>` 显式固化某个已停止实例；
- `always`：每次实例退出都保存新代。注意两点：开启了 keepAlive 的环境，用户关窗 → 自动重启也会升一代（历史仅保留 5 代，易被无意义代际冲掉）；`always` 下一个**已登出**的实例退出会用登出态覆盖母本——只能 `session-restore` 回滚 Cookie 层，文件层不回滚；
- `off`：不保存。

**session cookie 由保险库保存、每次实例启动时注入**（`start` / `create` 都注入），不是「重启即失效」；只有 `off` 策略不保存，或注入失败（CDP 不可达）时降级为空登录态（实例照常启动，仅丢失免登录）。

相关：快照过期或被登出污染时，`first-login` 环境**不会**自动保存新代——需 `login-profile capture --from <insId>` 显式固化，或 `login-profile reset --yes` 后重来；`always` 环境重新登录并关闭实例即保存新代。

## hosts 注入

每个实例启动时附带一个**本地正向代理**（`127.0.0.1:<proxyPort>`，Chrome 经 `--proxy-server` 接入），环境的 hosts 源解析为映射表加载进代理：

- hosts 源两种：**本地**（hosts 格式文本，`hostsLocalText`）/ **远程**（`http(s)://` URL，`hostsSourceUrl`），`hostsSourceType` 指定；创建环境时即校验（远程源拉一次、本地源解析一次），不合法拒绝创建；
- 实例**每次启动现解析**（远程源现拉）。失败时怎么办由设置页 `hostsStartupPolicy` 决定：默认 `strict`——失败即 `HOSTS_FETCH_FAILED`，不起"缺环境"的实例；可选 `fallback-cache`——改用该实例上次成功解析的规则快照启动，并在 Activity 记 warn 级 `hosts-fallback-used`（快照为空/损坏仍按原错误失败）。策略修改对之后的启动生效；
- **热更新**：`POST /api/v1/environments/{id}/hosts/refresh`（远程重拉）或 PATCH 本地文本，对运行中实例的代理整表替换，刷新页面即生效（代理查表绕过了 Chrome 的 DNS 缓存）；清空 hosts = 整表换空，实例直连；
- 只影响该实例进程，不改系统 hosts；代理只绑回环，不进远程接入隧道；
- 回环/系统条目（`127.*`、`::1`、`localhost` 等）在解析时剔除——不能把域名映射到本机回环地址（需映射请用非回环的内网 IP）；
- 代理对每个请求独立建连（转发时向上游声明 `Connection: close`，Chrome 不复用代理连接），映射 IP 连不上/域名不存在时回标准 `502 Bad Gateway`，Chrome 显示明确的网关错误而非「目标未发送数据」；
- 启动时无 hosts 规则的运行中实例没有代理（Chrome 未带 `--proxy-server`）：之后给该环境添加 hosts 不会对它生效，需重启实例；
- **上游代理**（设置页，全局）：带 hosts 的实例不再使用系统代理设置，未命中 hosts 的流量默认直连——本机用 Whistle/Clash 出网、或 VPN 分域 DNS 让系统解析器解不出内网域名时，把上游指到本机代理（如 `http://127.0.0.1:8899`），未命中流量与 hosts 源拉取都经它；命中 hosts 的流量永远直连映射 IP。保存即生效。

## keepAlive

环境级开关，开启后该环境的实例不在运行时自动拉起：

- 触发：进程崩溃 / 被 kill、用户关闭全部窗口（reconciler 判关窗终止后同样拉起）、自动重启失败置 error 后退避 10s 重试；
- 判死有防线：探活失败 ≠ 死亡，CDP 端口二次确认后才处置（防误杀）；
- 熔断：60 秒窗口内重启（含失败）3 次 → 停止自动重启并标记 error，防重启风暴；之后用户手动 `instance start` 成功即重新监控；
- 用户显式 `instance stop` / `stop-all` / `delete` / 关闭环境开关的实例不会被拉起；
- 应用重启后只恢复「重启时仍在运行/启动中」实例的监控，已停止的实例不会被拉起。

## 扩展（Extensions）

扩展库是**全局资产**，分两类：

- **系统扩展**：应用内置，随启动自动同步，锁定不可禁用/移除（`EXTENSION_SYSTEM_LOCKED`）。当前内置 **Environment Label**（环境标签角标 + 标题前缀）：document_start 即在每个实例窗口叠加环境名角标（不等页面加载完成，慢页面/白屏期间即可区分环境），位置在 Settings 页配置、颜色跟随实例有效身份色（环境 `color` > 环境 id 哈希，实例可再覆盖）；同时给标签页标题加 `[环境名 #N] ` 前缀——标签栏每个标签、Chrome「窗口」菜单、Mission Control 缩略图、Dock 图标右键的窗口列表里都直接看到环境名（多实例并行时按颜色分不出环境的窗口级解法；text/plain、JSON 响应等无标题文档以 URL 兜底）。错误页/崩溃页/about:blank 不运行 content script，无角标也无前缀；
- **用户扩展**：任意本地扩展目录，GUI Extensions 页选目录注册，或 CLI `extension add`；可删除（只删注册项，不删源文件）。

### 哪些扩展会生效：实例选择是唯一权威

- 库级 `enabled` 只是**默认启用**——仅对未按实例配置的实例与新建实例起作用；
- 实例级选择（实例工作台「扩展」页签，CLI `instance extensions set`，REST `PATCH /instances/{id}/extensions`）是**唯一生效权威**：一旦配置，只有列入的用户扩展生效，**不受库级 `enabled` 约束**（库里禁用的扩展显式列入照样生效；`[]` = 明确不装任何用户扩展；重置 = 回到跟随默认启用）；
- 只影响之后启动的实例：运行中实例不热生效，`instance restart` 后生效；
- 加载与卸载闭环：实例启动时经 CDP `Extensions.loadUnpacked` 加载本轮生效的扩展（正式版 Chrome 已移除 `--load-extension`），对本轮不再生效的扩展按上一轮记录的 chrome id 调 CDP `Extensions.uninstall`——所以把某扩展从实例选择里移掉并重启，它就真的从该实例消失；单扩展加载失败仅告警（Activity `extension-load-failed`），不阻断启动。

### 常驻诊断（非扩展）

实例启动后 chrome-host 维持一条只订阅的 CDP 连接（console 500 条 / 请求 1000 条环形缓冲，进程内态重启即清；唯一例外：对新 attach 的 session 首条发 `Runtime.runIfWaitingForDebugger`，解除 Chrome 158 对 `window.open` 弹窗的启动暂停，见 AGENT-API.md「新 target 握手」），提供 console/network/screenshot/HAR/**metrics**（Performance 指标 LCP/FCP 等，按标签页分组）查询（`GET /instances/:id/console|network|screenshot|har|metrics`，CLI/MCP 同名能力）；响应按「证据边界契约」（AGENT-API.md）自带 meta：`dropped`（环溢出累计丢弃）/`capacity`/`since`（watcher 挂载时刻，更早数据从未采集）/`live`，network 与 HAR 另声明 `scope:"completed"`（进行中的请求不可见），HAR 顶层 `_meta` 同时标注 -1 占位语义；网络条目另携带 `bodyState`/`bodyReason`（available/partial/evicted/unavailable 多态）：文本类 mime 的响应体自动拉取（单条 ≤256KiB、环级 8MiB 分层驱逐）、**落环前脱敏**（敏感 query/字段值 → `[redacted]`），可经 `GET /instances/:id/network/:requestId/body` 分页读（UTF-16 单位计量）。

## 诚实证据（证据边界）

常驻诊断的 console / network / HAR 查询遵守同一条设计哲学：**「没采到」≠「没发生」**——宁可明说不完整，不静默装作完整。每份响应的 meta 自带证据边界：

| meta 字段 | 含义 | 防的误读 |
|---|---|---|
| `dropped` | 环形缓冲溢出累计丢弃条数 | dropped ≠ 0 → 早于窗口的事件已丢失，别当「没有报错」 |
| `since` | 采集窗口起点（watcher 挂载时刻） | 更早的数据**从未被采集**，不是「没查到」 |
| `live` | 采集是否存活 | false = 已停止采集，数据是残照 |
| `scope: "completed"` | 只见已完成的请求 | 进行中的请求不可见，等完成再查 |

响应体另有 `bodyState`（available / partial / evicted / unavailable + reason）逐条披露 body 可用性（机制见上文「常驻诊断」）。排障读历史时先看 meta：**证据不完整时明说「证据不完整」，而不是把「没采到」误报成「没问题」**。缓冲是进程内态，实例重启即清；HAR 未采集字段以 -1/空集占位（占位语义在 HAR 顶层 `_meta` 声明）。

## 内核（系统 Google Chrome）

应用**不自管内核**：直接使用本机已安装的 Google Chrome（自动探测默认安装路径 + `which`；Settings 页 `chromePath` 可指定可执行文件）。实例启动时若找不到 → `KERNEL_NOT_READY`；`GET /kernel/status` 与 CLI `runtime version` 给出定位结果（版本 / 路径 / 来源 settings|detected）。

内核不再 pinned 意味着 Chrome 会随用户自动升级；page 命令族等依赖 CDP 行为的能力以 `evals/` 真机评估为回归基线。

## 扩展加载（CDP Extensions.loadUnpacked）

正式版 Chrome 已移除 `--load-extension` 支持。实例带 `--enable-unsafe-extension-debugging` 启动，CDP 就绪后经 `Extensions.loadUnpacked` 逐个加载扩展，**再**经 `Target.createTarget` 打开启动页——content script 类扩展对首屏生效。单扩展失败仅告警（Activity `extension-load-failed`），不阻断启动。

环境区分（多实例在 Dock/任务栏全是 "Google Chrome"）：每个实例的 Chrome Profile 写入显示名 `<环境名> · Chrome #N`；窗口级靠 `environment-label` 的**标题前缀** `[环境名 #N] 页面标题`（标签栏 / 窗口菜单 / Mission Control / Dock 窗口列表直接显示环境名），页面级靠角标。**实例主题色**默认开启（设置页「实例主题色」，`instanceThemeColor=on`）：启动时按实例有效身份色（实例覆盖色 > 环境 `color` > 环境 id 哈希）写入 Chrome 主题（`--install-autogenerated-theme` + profile 主题色），让工具栏随环境色着色；不需要可设 `instanceThemeColor=off` 关闭（不再追加强制主题参数，Profile 名/头像/系统色标照旧）。Dock / 应用级区分仍靠 profile 名 + 标题前缀。扩展主题路线不可行——`chrome.theme` API 对普通扩展不开放，manifest 带 `theme` 键的扩展是纯主题、不带 content script。

## 四入口共享服务层

GUI、Agent API（REST）、MCP、CLI 四个入口调用**同一套服务层**，行为与错误码完全一致：

| 入口 | 地址 | 适用 |
|---|---|---|
| GUI | 桌面应用 | 人工管理 |
| REST | `http://127.0.0.1:17890/api/v1` | 自动化脚本 / 任意语言客户端 |
| MCP | `http://127.0.0.1:17890/mcp` | AI Agent（Claude Code 等） |
| CLI | `chrome-host` 命令 | 终端 / CI / Agent 编排 |

所有入口仅绑定本机回环地址（`127.0.0.1`），API 不会暴露到网络。
