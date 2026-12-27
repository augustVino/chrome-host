---
name: chrome-host
description: chrome-host 桌面应用的完整 agent 技能：编排多环境隔离 Chrome 实例（查/建环境、实例命名锚定、启停实例、开标签页、登录态快照、hosts 注入、扩展与内核管理），并用 chrome-host page 命令族直接做页面操控（snap @eN 引用与 hover 提示、原生点击、表单填写 fill/press、hover/scroll/drag/select/check/tap 输入面、元素等待 wait、页内导航与历史回退、元素/视口截图、PDF 导出、设备仿真、eval、坐标点击、弹窗自动接管、录屏 record、性能采样 profiler、快照/像素 diff 回归比对、网络拦截 mock），以及排障取证（console/请求历史、脱敏响应体读取、HAR 导出）。只要用户提到"用 XX 环境打开/排查/测试"（qa、sandbox 等环境名）、需要独立 profile / hosts 注入 / 免登录的浏览器、在隔离浏览器里点按钮/填表单/提交/截图/读 DOM/看接口返回、或管理 chrome-host 的环境实例，就必须使用本 skill。与本机手动以 --remote-debugging-port 启动、与 chrome-host 无关的调试 Chrome 相关的纯页面操作不走本 skill。
---

# Chrome Host — 隔离 Chrome 编排 + 页面自动化

本 skill 通过 **chrome-host CLI**（桌面应用的官方命令行入口）完成全部工作：**instance 命令族**负责编排（隔离实例"起好、开好页、登好录"），**page 命令族**负责页面操控（snap 引用 → 点击/输入/等待，应用侧原生 CDP 通道）。

CLI 两个契约直接影响操作方式：**危险操作有确认闸门**（见「危险操作与确认闸门」），**退出码 0–10 语义冻结**（见 references/cli.md）。

## 前提自检

1. 桌面应用 Chrome Host 运行中（含托盘常驻）——CLI 是它的客户端，应用不在则一切不可用。
2. CLI 已安装：`command -v chrome-host`。缺失则引导用户在应用内安装：**设置 → 命令行工具 → 安装**（创建 /usr/local/bin 链接，需管理员授权；v0.1.7 起 CLI 随应用内置）。

## 第零步：健康检查（任何操作前）

```bash
chrome-host status
```

按退出码分支：

- **exit 0** → 应用可达且授权正常，直接开始。
- **exit 8**（不可达）→ 应用未启动，提示用户启动 Chrome Host。API 固定在 17890，连不上就是没起——不要猜端口、不要绕道 HTTP。
- **exit 10**（未授权）→ 本机是远程接入客户端（经 SSH 隧道连主机），`CHROME_HOST_TOKEN` 缺失/错误。隧道与应用均在线，只是凭证问题——勿按 exit 8 处置。核对令牌后 page/instance 命令直接用（API 经隧道可达，无需额外配置）。
- **其他**（多为 exit 1）→ 应用在跑但内部异常。错误行格式 `[CODE] message（HTTP status）`，把 CODE + message 原样转述给用户——应用自身故障 agent 修不了，不要建议"重试"掩盖问题，也不要编造数据。需要细节跑 `chrome-host doctor`。

> **判断 shell 与浏览器是否同机**：看 `chrome-host status` 的 `sameHost`（`--json` 同名字段）。`true` = 本机：本地文件路径可直接给 `page upload`，下载落在本机实例 profile。`false` = 远程 shell（经隧道接入）：`page upload` 的路径必须是**主机**上的路径、下载落在主机、首次登录需用户在主机操作；page/instance 命令本身远程同用，无需额外配置。`null` = 服务端过旧，按远程处理。不要用「去掉令牌再探活」之类的推理代替。

## 核心模型

| 概念 | 含义 | id 形态 |
|------|------|---------|
| 环境 Environment | 一份配置：名称 + 可选 hosts 配置源 + keepAlive 开关 | `env_xxx` |
| 实例 Instance | 该环境的一次隔离运行：独立 user-data-dir + 动态 CDP 端口 + 进程级 hosts 注入 + 登录态克隆 | `ins_xxx` |

- 一个环境可并行多个实例，互不干扰（独立 profile）。
- 登录态在**实例启动时**固化，换登录态要重启实例；hosts 改动**热更新**带代理的运行中实例（刷新页面即生效），只有「启动时环境没有 hosts」的实例例外（它没有代理，需 `instance restart`）。
- hosts 注入走每实例本地代理（`--proxy-server`），不改系统 hosts；环境 hosts 源支持本地文本（`--hosts-text`/`--hosts-file`）与远程 URL（`--hosts-url`）两种，创建即校验；`env hosts refresh` 可热更新运行中实例（响应 `skippedInstances` 列出启动时无 hosts、需 restart 的实例）。hosts 源在内网且本机需代理出网时，先 `settings update --upstream-proxy http://127.0.0.1:<端口>`（hosts 拉取与未命中流量都经它）。

## 主工作流：用户指定环境排查问题

典型指令："用 qa12345 帮我打开 xxx 页面看看"。

### 1. 列环境

```bash
chrome-host env list --json
```

存在 → 记下 `id` 进入第 2 步。不存在 → 向用户确认新建，以及 hosts 配置源（返回 hosts 格式文本的 http(s) URL，qa 环境通常需要）：

```bash
chrome-host env create qa12345 --hosts-source-type remote --hosts-url "https://.../hosts" --quiet
```

不传 hosts 字段则不注入 hosts，域名解析与本机一致——内部域名可能指向错误地址。**用户没提 hosts 源而要访问内部域名时，主动问一句。**

### 2. 复用或创建实例

```bash
chrome-host instance list --env <envId> --json
```

- 有 `running` → **直接复用**（登录态、已开页面都在）。
- 有 `stopped` → `chrome-host instance start <insId>`（保留 profile，登录态还在）。
- 无 → `chrome-host instance create <envId> --name <任务名> --quiet`。

实例可命名（1-64 字符、同环境唯一、重名 409）：**多任务并行时务必命名**——后续命令按名引用（如 `instance stop qa任务A`），免得拿 uuid 锚错实例。同名实例存在于多个环境时按名引用会报错并列出候选，改用 id 消歧。

`instance create` 创建即启动、同步阻塞，CLI 对启动类长操作不设总超时；内核 = 本机 Google Chrome（无需下载），未找到时返回 KERNEL_NOT_READY，不会误判失败。想先确认内核：`chrome-host runtime version`（未找到 → 安装 Google Chrome 或在设置页 `chromePath` 指定可执行文件，改后需重启应用）。

### 3. 打开目标页面

```bash
chrome-host instance open <insId> "https://xxx.example.com/path"
```

URL 必须 http:// 或 https:// 开头（本地校验，非法 exit 2 且请求不发出）。查看已开页面：`chrome-host instance tabs <insId> --json`（返回 id/url/title；**title 带 `[环境名 #N] ` 前缀**——环境区分用，按标题匹配/断言时用 `contains`/`endsWith`，不要 `startsWith` 页面标题）。

### 4. 需要登录 → 停下等人工

判断依据：页面跳到登录页 / 统一认证，或任务依赖登录态。

1. 明确告知用户："已在 qa12345 环境的实例中打开登录页，请在浏览器窗口完成登录后告诉我。"
2. **等待用户回复**，不轮询猜测，不自动填表单——隔离 profile 里没有用户凭据，自动登录必然失败且可能触发风控。
3. 用户确认后验证：`instance tabs` 看 URL 是否已离开登录页，或用 `page snap` 确认页面内容。

**登录态会自动保存（默认 first-login 策略）**：用户在实例里登录后，**关闭该实例**（或告诉用户直接关窗口），Cookie 保险库自动落盘；同环境的下一个新实例自动免登录，无需任何 capture 命令。要点：

- 保存发生在**实例停止时**（stop / 用户关窗口都算）；运行中的实例不会被读取。
- 查看保存状态与历史代：`chrome-host env session <envId>`（当前代 / Cookie 数 / 来源实例 / 历史代）。
- 回滚登录态到上一代：`chrome-host env session-restore <envId> <gen>`（gen 来自 env session 输出；仅回滚 Cookie 层）。
- 需要**显式固化某个实例**的登录态（如 always 策略下反复保存、或想把当前实例状态存为基准）：`chrome-host login-profile capture <envId> --from <insId> --yes`（实例须已停止）。
- 免登录判定链：新实例启动时注入保险库 Cookie（`start` / `create` 都注入；失败降级为空登录态，实例照常可用）；session cookie 由保险库保存并在每次实例启动时注入（不是「关浏览器即失效」），`off` 策略不保存；只有注入失败（CDP 不可达）时才降级为空登录态。
- 环境级策略可调：`env create/update --session-capture <off|first-login|always>`（默认 first-login：仅首个实例退出时保存）。

### 5. 页面操控（chrome-host page 命令族）

操控命令直连应用 API——**本地与远程接入（exit 10）均直接可用，无需拿 CDP 端口或代理凭证**。`<tab>` 是 `instance tabs` 输出的 targetId 唯一前缀（如 `6BE8AB81`）；单标签实例可省略，多标签缺省会报 `PAGE_TAB_AMBIGUOUS` 并列出全部 tab 供选择。

```bash
chrome-host page snap    <id> [tab] [-c|-i|-d N|-u|-s sel]  # 可访问性树 + @eN 引用 + [hover] 提示（操作循环起点；flags：-c 压缩 / -i 只看可交互 / -d 深度 / -u 链接 url / -s 只渲染某选择器子树——@eN 表仍为全树，子树外引用照常可用；flags 只影响输出不降成本）
chrome-host page click   <id> <sel|@eN> [--double|--right] [--tab t]  # 原生输入点击（非 el.click()；--double 双击 / --right 右键）
chrome-host page fill    <id> <sel|@eN> <value> [--tab t]  # 聚焦+清空+输入+回读校验（表单用它，别 eval 手写）
chrome-host page press   <id> <key> [--target <sel|@eN>] [--tab t]  # Enter/Tab/箭头/F1-F12/Control+A 组合键（F5 等浏览器快捷键不触发浏览器动作，刷新用 page reload）
chrome-host page hover   <id> <sel|@eN> [--tab t]      # 悬停（mouseMoved；展开后重 snap 拿新引用）
chrome-host page scroll  <id> [sel|@eN] <dx> <dy> [--tab t]  # 滚动：有目标滚元素，无目标滚页面（像素可负）
chrome-host page drag    <id> <from> <to> [--tab t]   # 拖拽（滑块/排序/拖放；弧线轨迹；两端点同帧）
chrome-host page select  <id> <sel|@eN> <value> [--tab t]  # 下拉选择（按 value 或可见文本；原生 select 与 combobox 组件）
chrome-host page check   <id> <sel|@eN> [--uncheck] [--tab t]  # 勾选/取消勾选（已处于目标态 no-op 成功）
chrome-host page tap     <id> <sel|@eN> [--tab t]     # 触摸轻点（移动端仿真页专用）
chrome-host page wait    <id> <sel> [--state visible|hidden|attached|detached] [--timeout 10s] [--tab t]  # SPA 渲染等待用它，别 sleep
chrome-host page navigate <id> <url> [--tab t]         # 页内导航（保留历史；等 load 至多 25s，未证实 → loaded:false）
chrome-host page back    <id> [--tab t]                # 历史后退（边界 → 409 PAGE_NAV_NO_HISTORY）
chrome-host page forward <id> [--tab t]               # 历史前进
chrome-host page reload  <id> [--ignore-cache] [--tab t]  # 重载当前页
chrome-host page screenshot <id> [sel|@eN] [--full] [--out f] [--tab t]  # 视口/元素/全页截图（--full 截发起时刻整文档，懒加载未加载内容不在图）
chrome-host page pdf     <id> [--out f] [--landscape] [--paper-width 8.5] [--paper-height 11] [--tab t]  # 整页 PDF
chrome-host page diff    <id> [t] [-s sel] [-c] [-d n] [--baseline-file f]  # 快照文本 diff：当前 snap ↔ 上次基线（滚动更新）；quiet 输出 changed 布尔
chrome-host page diff-shot <id> --baseline-file <png> [--full] [--tab t] [--out f]  # 像素 diff：基线 png ↔ 当前截图；--out 落差异图（红标+灰阶）
chrome-host page profiler-start <id> [t] [--categories "a,b"]  # 启动性能采样（Chrome tracing；不占串行锁；与录屏互斥；重复 → 409）
chrome-host page profiler-stop  <id> [--out f.json]  # 停止采样并落盘 traceEvents JSON（缺省 <id>-trace.json；相对路径按 CLI 当前目录解析；输出若带 warning/lagged 行 = trace 残缺）
chrome-host page record-start <id> <file> [--fps n] [--cursor] [--tab t]  # 启动录屏（file 扩展名定容器 .webm/.mp4，相对路径按 CLI 当前目录解析；缺 ffmpeg → 422；录制期间其他命令正常可用；与 profiler 互斥；--cursor 大视口/高 DPR 下 CPU 不足会报 encoder lag 失败）
chrome-host page record-stop  <id> [--status]  # 停止录屏落盘（编码收尾数秒；--cursor 时视频含合成光标轨迹）
chrome-host page intercept-set <id> --rules '<json>'|--rules @rules.json [--tab t]  # 拦截规则整表下发（mock/setHeaders/block；'[]' = 清空；连接重建即失效）
chrome-host page intercept-get <id> [--tab t]  # 拦截状态：规则命中/剩余/活跃表 + 干预记录 journal
chrome-host page emulate <id> --preset iphone-14|... | --viewport WxH [--user-agent UA] | --off [--tab t]  # 设备仿真（仅作用该 tab）
chrome-host page eval    <id> <expr> [--tab t]         # 执行 JS（优先用上面的原语，eval 是逃生舱）
chrome-host page raw     <id> <method> [json] [--tab t] [--browser]  # 任意 CDP 命令透传（最高权限逃生舱，未覆盖场景用）
chrome-host page html    <id> [selector] [--tab t]     # 页面/元素 HTML
chrome-host page clickxy <id> <x> <y> [--tab t]        # 视口 CSS 像素坐标点击（跨域 iframe 用它+type）
chrome-host page type    <id> <text> [--tab t]         # 焦点处输入（整段插入，换行/制表符走真按键；clickxy 点入跨域 iframe 后用它）
chrome-host page loadall <id> <sel> [--interval 1.5s] [--tab t]  # 反复点"加载更多"直到消失
chrome-host page dialogs <id> [--tab t] [--since N]    # 自动接管的弹窗历史（近 32 条）
chrome-host page download-wait <id> [--timeout-ms 30000] [--tab t]  # 等下一次下载完成（命令式：先调它再 click 触发；落盘实例 profile/downloads/）
chrome-host page downloads <id> [--tab t]             # 下载终态记录环（近 20 条，含失败与已消费）
chrome-host page upload <id> <sel|@eN> <主机绝对路径> [--tab t]  # 文件设入 input[type=file]（触发原生 change；拒符号链接/超100MB）
```

操作循环：**`snap → 用 @eN 操作 → 页面变化后重 snap`**。页内跳转用 `page navigate`（保留历史可 back/forward；实例级 `instance navigate` 是新开+关旧近似会丢历史，仅 GUI 兼容保留）。

关键约定（断链几乎都出在这里）：

- **元素定位优先 @eN 引用**：snap 给可交互节点（button/link/textbox/checkbox…）编号输出 `- button "提交" @e3`，click/fill/press 直接吃引用，比 CSS 选择器稳（不受 CSS-in-JS hash、动态列表位移影响）。引用是 **durable** 的：SPA 同文档局部刷新/pushState 后旧 @eN 仍可用（同节点直接命中，节点换新时按 role/name 唯一匹配恢复）；只有报 `PAGE_REF_STALE`（节点已随导航/替换死亡且恢复无果）才需要重新 snap——此时重 snap 再操作，不要对旧引用重试。`-s sel` 子树快照**只裁剪渲染输出**，@eN 表仍为全树，之前拿到的子树外引用照常可用，不必为此重 snap。快照 meta 有 `removedRefs`（本次消失的旧引用）时说明页面删了节点，旧引用需对表；`cursorScan: skipped`（任一帧——含跨域 iframe——元素 >20000）说明超大页面跳过了 cursor 扫描，display:none 的原生 checkbox/radio 的 label 不会被提升为可点行——这类控件此时要用 CSS 选择器而非依赖 snap 行。
- **[hover] / [hover-reveal] 提示（菜单类页面必看）**：snap 会静态扫描页面 CSS 的 :hover 规则，在行尾标记两类元素——`- button "菜单" @e1 [hover]` = 悬停它有反应（用 `page hover @e1` 悬停），`- button "子项" @e2 [hover-reveal]` = 它藏在某 hover 展开区里（先 `page hover` 触发器再重 snap 拿展开后的新引用）。没有标记 ≠ 确认无 hover（响应 meta 的 hoverScan: ok|truncated|skipped|error 披露扫描完整性，truncated=可能漏看）。
- **截图/PDF/仿真/diff/profiler**：`page screenshot` 带选择器或 @eN 截该元素（不滚动页面，跨行元素取完整包围盒），不带截当前视口；`page pdf` 整页导出（默认 Letter 纵向带背景）；`page emulate --preset iphone-14` 模拟设备视口+UA+触控（仅该 tab，`--off` 恢复，重复 emulate=覆盖）。回归比对用 diff 族：`page diff` 比较两次访问的快照文本（无 --baseline-file 时自动滚基线，@eN 记号漂移也算变化），`page diff-shot --baseline-file png.png` 做像素级比对（尺寸不一致会披露 dimensionMismatch）。页面卡顿排查用 `page profiler-start` → 操作页面 → `page profiler-stop --out trace.json`（Perfetto 可打开；采样期间其他命令正常可用；**与录屏互斥**——两者同时跑会让 trace 收集溢出，先停一个再起另一个；stop 输出若带 `warning`/`lagged` 行说明 trace 残缺；报 `PAGE_PROFILER_INCOMPLETE`（exit 5）= 事件流溢出吞掉完成信号、本地运行态已终结，直接重新 start 即可，勿反复 stop）。
- **弹窗已自动接管**：页面 alert/confirm/prompt/beforeunload 由应用自动 accept（beforeunload=放行离开，prompt 提交默认文本），不阻塞命令；命令期间弹过的窗以 `dialogs_seen` 附在输出里，`page dialogs` 查历史。
- **错误看 [PAGE_*] 前缀分支处置**，不解析文案：`PAGE_ELEMENT_BLOCKED`（被浮层遮挡，先处理遮挡）/ `PAGE_ELEMENT_NOT_VISIBLE`（目标不可见，hover/tap/check 同码）/ `PAGE_ELEMENT_DISABLED` / `INVALID_REQUEST` 且 message 为 `Invalid selector` / `selector 非法`（**选择器语法错误，不是元素不存在**——修选择器，不要反复 snap 找）/ `PAGE_REF_NOT_FOUND`·`PAGE_REF_STALE`（重 snap）/ `PAGE_TARGET_NOT_FILLABLE` / `PAGE_FILL_VALUE_MISMATCH`（写入可能部分生效，先观察再重试）/ `PAGE_WAIT_TIMEOUT` / `PAGE_DISPATCH_FAILED`（press/type/tap/click 的 Input 派发失败同码；附 effect_state：none=未发出可重试，unknown=已发出禁盲目重试；kit 链一律保守 unknown）/ `PAGE_SELECT_NO_OPTION`（检查选项拼写，message 列出可用项）/ `PAGE_SELECT_AMBIGUOUS`（value 与另一选项文本重合，换唯一 value）/ `PAGE_DRAG_CROSS_FRAME`（drag 两端点改同帧目标）/ `PAGE_TAB_AMBIGUOUS`（message 列出候选 targetId，带列表重选）。
- **跨域 iframe（OOPIF）**：snap 已内嵌帧内容（Iframe 节点行下的缩进子树，@eN 跨帧连续编号），click/fill/press 对帧内 @eN 直接可用（kit 解析链自动路由到帧会话）；CSS 选择器仍只查主 frame，帧内 selector 找不到时改用 @eN；帧内容换掉后旧帧内 ref 解析失败报 `PAGE_REF_STALE`（重新 snap）；坐标级兑底（clickxy+type）仍可用。
- **文件下载/上传**：下载是**命令式等待**——先 `page download-wait` 挂住，再另行 `page click` 点下载链接（等待不阻塞 click），返回落盘路径/大小（目录 = 实例 profile 的 `downloads/`，随实例删除清理）；`page downloads` 查终态记录环（失败/已消费都在）。上传 `page upload` 吃 @eN 或选择器，主机路径**必须物理绝对路径**（macOS 的 /tmp、/var 是软链会被拒，改传 /private/tmp/... 形态）；非 input[type=file] → 422。超时（409 PAGE_DOWNLOAD_TIMEOUT）= 无下载发生，与失败（500 PAGE_DOWNLOAD_FAILED）严格区分；drop 拖拽上传不支持。
- **无主对话框卡死（罕见）**：对话框在应用无连接期间弹出（如应用重启前埋的 setTimeout alert）时，CDP 通道不认识它——命令大面积超时但 `page dialogs` 无记录。恢复：`chrome-host page raw <id> "Page.navigate" '{"url":"<当前页>"}' --tab <t>`（强制导航丢弃对话框），或让用户在浏览器窗口点掉。
- **首条命令偶发 PAGE_TAB_NOT_FOUND**：连接刚建立的 attach 竞态，提示语含 retry——直接重试同一命令即可。
- **多实例调试互不干扰**：page 命令经应用持有的独立 CDP 通道，与其他工具（DevTools、Playwright 直连）并存无冲突。

### 6. 页面排障：先查历史，不要 reload 重放

页面报错/白屏/接口失败时，**实例在后台持续记录 console 与全部请求**（环形缓冲，进程内态）——直接查历史即可，重新加载页面会破坏现场（spa 状态丢失、错误可能不再复现）：

```bash
chrome-host instance console  <insId> --level error        # JS 错误（含未捕获异常/unhandledrejection，SOURCE=exception）
chrome-host instance network  <insId> --failed-only        # 失败请求或 HTTP ≥400（table 含 BODY 列 = bodyState）
chrome-host instance network-body <insId> <requestId> [--offset N]  # 读响应体（已脱敏；分页续读看 truncated）
chrome-host instance screenshot <insId> --out /tmp/now.png # 不动页面看当前现场（png）
chrome-host instance har      <insId> --out /tmp/trace.har # 完整时序导出（HAR 1.2，可直接给 LLM 分析）
chrome-host instance metrics <insId>                       # Performance 水位：LCP/FCP/DCL/Load（ms），按标签页分组
chrome-host instance proxy-stats <insId>                   # 代理侧归因：hosts 命中统计 + 请求日志（kind=hosts/local-map/remote-map/upstream/direct/error，URL 去 query/fragment；--kind 可按类别过滤）
```

**代理套组**（本地目录映射 / 远程 URL 改写 / 套组级上游，按实例绑定、保存即热更新）——需要「线上页面加载本机构建产物」「把接口改写到另一台主机」「给某实例单独配上游」时用；优先级 `hosts > 本地映射 > 远程映射 > 套组上游 > 全局上游 > 直连`；明文 HTTP 的映射在代理层完成、HTTPS 的映射在页面层（CDP Fetch）完成，两层同一份匹配语义（页面层只覆盖 page / iframe 会话）：

```bash
chrome-host proxy-set list                                # 全部套组（ID NAME LOCAL REMOTE UPSTREAM）
chrome-host proxy-set save --name "本地联调" \
  --local-map '{"protocol":"http","host":"example.com","path":"/app/*","localDir":"/abs/dist"}' \
  --remote-map '{"match":"https://api.example.com/v1/*","target":"https://staging.example.com/v1/$1"}' \
  --upstream http://127.0.0.1:8899 --quiet               # 新建 → ps_xxx；--id <ps_> 为整组替换
chrome-host instance proxy-set <insId> ps_xxx            # 绑定；none 解绑。回 proxySetApplied: https-only = 实例运行中但未经代理：HTTPS 映射已生效、明文 HTTP 映射与套组上游需 instance restart；回 needs-restart = 整组需 instance restart（两者都不要当作已全部热更新）
chrome-host proxy-set delete ps_xxx --yes                # 被实例绑定 → 409 exit 5，先解绑
```

排查「没走本地文件 / 没改写」先看 `proxy-stats --kind local-map,remote-map,direct,hosts`：`hosts` = 被 hosts 规则截胡（契约内优先级，不是 bug）；`direct`/`upstream` = 没命中（核对 host 拼写、`protocol` 是否空串、path 前缀）；`local-map` + `status:404` + `upstream: rejected` = 路径穿越被拒或 `localDir` 下无该文件。

选择顺序：console/network 先定位直接证据 → 怀疑 hosts 映射/上游出口/代理建连失败时看 `proxy-stats`（hosts 命中次数、实际出口 upstream、error 摘要；代理未运行返回空统计）→ 需要看接口返回内容时 `network-body`（requestId 从 network 输出拿；仅 bodyState=available/partial 可读，响应已自动脱敏——敏感字段值变 [redacted] 是安全特性不是 bug）→ screenshot 看视觉现场 → metrics 拿绘制里程碑（FCP/LCP/DCL/Load）→ har 导出做完整时序分析。

**`--tab` 的边界**：console/network 的 `--tab` **只匹配该 target 自身**。跨域 iframe（OOPIF）在 CDP 里是独立子 target（targetId ≠ 父页面），它发出的请求/异常归属到子 target——用父页面的 tab 过滤看不到。排「支付弹窗/广告/第三方登录 iframe 里的接口 500 或报错」时**不带 `--tab` 全量查**，按条目 `targetUrl` 分辨来源。

**证据边界意识（诚实证据）**：console/network 的 `--json` 输出带 meta（dropped=环溢出丢弃数、since=采集窗口起点、live=采集是否存活、scope="completed"=进行中请求不可见）；条目的 bodyState 披露响应体可用性（available/partial/evicted/unavailable + reason）。**meta 里 dropped≠0 或 since 晚于事发时刻时，明确告知用户"证据不完整"而不是当作"没有问题"**——这不是额外负担，是防止把"没采到"误读成"没发生"。缓冲随实例重启清空；har 未采集字段以 -1/空集占位（语义见 har 顶层 _meta）。

### 7. 拦截/改写网络（Fetch 会话层动态规则）

任务内需要 mock 接口、改请求头、按需 block 时，用 `page` 命令族的 Fetch 拦截（0.8.0 起唯一的内置网络改写面；原 net-rules 持久层扩展已随 hosts 改走本地代理退役）：

```bash
# 规则集整表下发（对当前 page 连接生效，连接重建即失效）；mock 经本地 loopback 上游回源
# 规则 JSON 是**服务端 wire 形态**：每条带 id，urlPattern 在 match 嵌套下（不是扁平）
chrome-host page intercept-set <insId> --rules '[{"id":"r1","match":{"urlPattern":"https://api.foo.com/v1/*"},"action":{"type":"mock","status":200,"headers":{"content-type":"application/json"},"body":"{\"ok\":true}"}}]'
# 规则多/带转义时写文件更稳：
#   cat > rules.json <<'EOF'
#   [{"id":"r1","match":{"urlPattern":"https://api.foo.com/v1/*"},"action":{"type":"mock","status":200,"body":"{\"ok\":true}"}},
#    {"id":"r2","match":{"urlPattern":"*://ads.example.com/*"},"action":{"type":"block"}}]
#   EOF
chrome-host page intercept-set <insId> --rules @rules.json
chrome-host page intercept-get <insId>       # 规则命中/剩余/活跃表 + 干预记录 journal（--json 全量）
chrome-host page intercept-set <insId> --rules '[]'  # 清空
```
要点：一次性整表替换、应用本地决策（requestPaused 事件流内匹配，不逐请求往返）；`times` 计数在决策时、mock 上游初始化失败不回滚（journal 记 failed-then-passed 且规则视为已用）；跨任务持久的 block/redirect/headers 需求请经环境 `startupArgs` 自行加载扩展。语法与 `times`/`allowOrigin` 见 AGENT-API.md「Fetch 会话层拦截」。

### 8. 收尾

排查完成后**询问用户**是否停止实例：`chrome-host instance stop <insId>`。不默认停止（用户可能还要用），也不默认保留（长期挂着占内存）。开启 keepAlive 的环境由应用自管，无需干预。

## 危险操作与确认闸门

带确认流的命令：`env delete`、`instance delete`、`extension remove`、`login-profile capture`（仅覆盖已有快照时）、`login-profile reset`。

agent 的 shell 是非交互环境（非 TTY），缺 `--yes` 时这些命令直接 exit 2 拒绝，请求不发出。规则：

- 先向用户说明后果，拿到明确同意后再带 `--yes` 执行。exit 2 的"需要 --yes"提示是闸门不是障碍——它强制破坏性操作先过用户授权。
- **绝不为绕过确认而静默加 `--yes`**。
- `--yes` 是显式授权级联语义：`env delete --yes` 连带停止并删除全部实例数据；`instance delete --yes` 连带停止运行中实例。

## 深入细节（references/cli.md）

| 场景 | 章节 |
|------|------|
| 完整命令与全局 flag 速查 | references/cli.md「命令速查」 |
| exit 0–10 全表与处置 | references/cli.md「退出码契约」 |
| exit 非 3/6/8 时按 `[CODE]` 细分 | references/cli.md「错误码细分决策表」 |
| page 命令族全量速查与 PAGE_* 错误码表 | references/cli.md「页面操控（page 命令族）」 |
| 登录态自动保存 / 显式固化 / 回滚 | references/cli.md「登录态」 |
| 远程接入原理与隧道排障 | references/cli.md「远程接入」 |
| MCP 入口（79 个 tools，含 page_* 族）与安全边界 | references/cli.md 末尾两章 |

## 评估与回归（evals/）

项目内置浏览器能力评估框架（顶级 `evals/` 目录，node 零依赖）：`cargo build -p chrome-host-cli && node evals/cli.mjs run`（CLI 自动探测 `target/debug/chrome-host`，或 `--cli <path>` 指定）跑三类证据源（页面事件/CLI 输出标记/外部事实）× 三态判定（证据缺失 ≠ 通过）。修 page 命令族 bug 时应同步补 regression case——详见 evals/README.md。
