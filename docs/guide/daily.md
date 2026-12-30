# 日常使用

## 托盘与窗口

- 应用常驻**托盘**：主窗口关闭默认隐藏到托盘（不退出），Quit 在托盘菜单；
- **Popover 快捷面板**：点击托盘图标弹出，快速查看与操作环境/实例，失焦自动收起；环境卡「启动实例」1 击启动，实例行与主窗口同一套操作（打开 / 停止 / 启动 / 实例详情 + `⋯`：重启、复制 CDP、复制实例名、复制命令、诊断、删除）；
- 支持开机自启（自启时仅托盘常驻，不弹窗口）；
- 工作台顶部常驻连接状态：「已连接后端 / 与后端失联（数据可能过期）」+「最后刷新 Ns 前」；失联时保留旧数据但降级显示，恢复后自动回正。

## 设置页

顶部 5 个分组锚点：偏好 / 浏览器内核 / 网络 / 系统集成 / 高级（默认只展开偏好，点分组标题展开并滚动到该组）：

| 分组 · 卡片 | 说明 |
|---|---|
| 浏览器内核 · 浏览器内核（Google Chrome） | 系统 Google Chrome 定位结果（版本/路径/来源）与 `chromePath` 覆盖 |
| 网络 · 上游代理 | 带 hosts 的实例不再走系统代理，**未命中 hosts 的流量**与 **hosts 源拉取**的出口：`http://host[:port]` / `socks5://host[:port]`，留空 = 直连。本机靠 Whistle/Clash 等代理工具、或 VPN 分域 DNS 出网时把它指到本机代理（如 `http://127.0.0.1:8899`）；命中 hosts 的流量永远直连映射 IP。保存即生效，运行中实例无需重启 |
| 偏好 · 默认起始页 | 实例打开的初始页面；留空 = `about:blank`；须 `http(s)://` |
| 偏好 · 动效档位 | 极光与动效档位：自动 / 完整 / 轻量 / 静态 |
| 网络 · 远程 hosts 启动策略 | `hostsStartupPolicy`：`strict`（默认，启动时 hosts 拉取失败即失败，不起缺环境的实例）/ `fallback-cache`（失败时改用该实例上次成功解析的快照启动，Activity 记 warn 级 `hosts-fallback-used`）。对之后的启动生效 |
| 偏好 · 环境标识（Environment Label） | 环境标识角标的位置（四角）；颜色跟随环境/实例**身份色**——在环境详情页「环境颜色」或创建表单选 `g1`..`g8`（不选则按环境 id 自动派生），实例可在实例详情「配置」段再覆盖。标签页标题同时带 `[环境名 #N]` 前缀（标签栏/窗口菜单/Mission Control 直接看到环境名），多环境并行时一眼区分。修改后对新启动的实例生效 |
| 偏好 · 实例主题色 | `instanceThemeColor`：开启（默认）时新启动的实例按有效身份色写 Chrome 主题（工具栏随环境色着色）；关闭则不追加强制主题参数，Profile 名/头像/系统色标照旧。对新启动的实例生效 |
| 系统集成 · 远程接入（云桌面 / CI） | SSH 目标 + 开关 + 访问令牌（复制/轮换）+ 隧道状态行 + 云桌面 CLI（探测版本 / 一键安装更新 / 令牌同步），详见[远程接入](./remote-access) |
| 系统集成 · 应用更新 | 版本检查与自动更新 |
| 系统集成 · 开机自启 | 登录时后台常驻（仅托盘） |
| 系统集成 · 命令行工具（chrome-host CLI） | CLI 安装 / 修复 / 卸载（PATH 链接管理） |
| 高级 · 开发者模式 | 开发者模式开关（开启后环境详情实例行显示进程 / 路径等调试信息） |
| 高级 · Agent 接口 | 接口地址与接入信息（新用户直接走侧栏「接入」页 `/access`） |

## 活动流（Activity）

环境的实例启停、崩溃自动恢复、登录态快照等关键事件均留痕：

- GUI：环境详情 →「活动记录」列表；
- CLI：`chrome-host env activity <envId>`；
- REST / MCP 同样可查（见对应手册）。

排障时先看活动流，再跑 `chrome-host doctor`。

## 页面排障：先查历史，再考虑复现

实例在后台持续记录 console 与全部请求（环形缓冲，实例重启即清）。页面报错/白屏/接口失败时，**先查历史再考虑刷新复现**——重新加载会破坏现场（SPA 状态丢失、错误可能不再复现）：

> GUI：点实例行「实例详情」→「观察」段可看标签页列表、当前页截图、console 错误与网络失败计数徽标（按需加载，点「刷新」手动更新，不进轮询）；「配置」段改扩展 / 代理套组 / 基本信息。

```bash
chrome-host instance console  <insId> --level error     # JS 错误（含 unhandledrejection）
chrome-host instance network  <insId> --failed-only     # 失败/HTTP≥400 请求（BODY 列 = 响应体状态）
chrome-host instance network-body <insId> <requestId>   # 需要接口返回内容时：读脱敏响应体
```

network-body 的 requestId 从 `instance network --quiet`（每行第三列）或 `--json` 输出取（`--json` 是服务端完整响应对象，条目在 `.entries[]`，如 `jq '.entries[].requestId'`）；body 中的 `[redacted]` 是落环前脱敏的安全特性，不是数据损坏。完整排障决策见 [AI Agent Skills](./skills)。

## 数据目录与备份

全部数据集中在应用数据目录（Tauri 标准位置，按平台）：

| 平台 | 路径 |
|---|---|
| macOS | `~/Library/Application Support/com.chromehost.dev/` |
| Linux | `~/.config/com.chromehost.dev/` |
| Windows | `%APPDATA%\com.chromehost.dev\` |

目录内容：

```
manager.db                      # 数据库（环境/实例/扩展/设置/事件）
environments/<envId>/
├── login-profile/              # 登录态母本（文件层快照：Cookie 库 / Login Data / localStorage / IndexedDB）
├── session-vault.json          # Cookie 保险库当前代（0600，含 session cookie）
├── session-vault-history/      # Cookie 保险库历史代（gen-<n>.json，最近 5 代，0600）
└── instances/<insId>/          # 各实例独立 profile
    └── chrome-host-cookies.json  # 实例停止时导出的 Cookie（0600，随实例目录生命周期清理）
```

> 保险库与导出文件是**明文凭据**（HttpOnly Cookie、localStorage token），已按 0600 落盘；备份 / 迁移时注意不要把它们拷进不受控的位置，分享数据目录前先 `login-profile reset`。

**备份 / 迁移到新机器** = 退出应用后整目录拷贝。旧版本数据迁移见下方 FAQ（`scripts/migrate-legacy.js`）。

## 已知边界（FAQ）

- **实例里登录后没有免登录**：登录态在实例**停止时**保存（first-login 策略仅首次保存）。`env session <envId>` 看 generation 是否 > 0；仍是 0 说明首个实例退出时没有登录数据——在实例里登录后 `login-profile capture <envId> --from <insId> --yes` 显式固化（或环境详情「恢复登录态」区点「从停止实例固化」），或 `login-profile reset --yes` 后重来。session cookie 由保险库保存并在每次实例启动时注入，不受「重启即失效」影响；只有注入失败（实例刚启动时 CDP 不可达）才会降级为空登录态。
- **单 session 互踢**：内部系统若为单 session 策略，多个实例共用同一快照可能互相踢下线。
- **「正受自动测试软件控制」提示条**：正式版 Chrome 对 `--remote-debugging-port` 可能显示；`--test-type` 可抑制「不受支持的命令行标记」条，前者无法完全隐藏。
- **CLI 全部命令 exit 8**：桌面应用未运行。先启动应用（含托盘常驻），再 `chrome-host status` 探活。
- **实例起不来，活动流里是 `HOSTS_FETCH_FAILED`**：hosts 源拉不到。报错提到「域名解析失败」且本机用代理工具/VPN 出网时，在 设置 → 网络 → 上游代理 填本机代理地址（hosts 拉取也走它）；源本身不可达就修源。临时不想被源拖住：设置 → 网络 → 远程 hosts 启动策略 改 `fallback-cache`——拉不到时用该实例上次成功解析的快照启动（活动流会有 `hosts-fallback-used` 提醒，此时规则可能已过期）。
- **实例起来了但内网域名打不开**：带 hosts 的实例不走系统代理。未映射的域名需要经代理才可达时，同样配置「上游代理」（设置 → 网络）。
- **改了环境 hosts，某个运行中的实例没生效**：它是启动时环境还没有 hosts 的实例（没有代理），`instance restart` 一次即可；`env hosts refresh` 的 `skippedInstances` 会列出这类实例。
- **实例窗口的标签页标题带 `[环境名 #N] ` 前缀**：环境区分用（标签栏/窗口菜单/Mission Control 直接看到环境名），不是页面本身的标题。
- **旧数据迁移**：`node scripts/migrate-legacy.js <旧 chrome-host.db>`（按 name 幂等；hosts 映射 JSON 不迁移，实例启动时现拉）。
