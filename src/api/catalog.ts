/**
 * Agent API 目录：单一数据源。
 * REST 端点变更只需改这里；AgentApiPage 据此渲染清单与 Explorer。
 */

export interface CatalogItem {
  method: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';
  path: string;
  desc: string;
  /** 示例请求体（JSON 字符串），无请求体则省略 */
  body?: string;
  /** 语义备注（如 navigate 的组合近似） */
  note?: string;
}

export interface CatalogGroup {
  group: string;
  items: CatalogItem[];
}

export const API_CATALOG: CatalogGroup[] = [
  {
    group: 'Environments',
    items: [
      { method: 'GET', path: '/environments', desc: '环境列表（含运行摘要）' },
      {
        method: 'POST',
        path: '/environments',
        desc: '创建环境（hosts 源 local 文本 / remote URL，创建时前移校验一次，失败即 400/500；color 可选 g1..g8，null/省略 = 自动按 id 派生，非法值 → 400 INVALID_REQUEST；起始页缺省走 Settings 默认起始页）',
        body: '{ "name": "Staging", "hostsSourceType": "remote", "hostsSourceUrl": "https://example.com/hosts.txt", "color": "g1" }',
      },
      { method: 'GET', path: '/environments/:id', desc: '环境详情' },
      {
        method: 'PATCH',
        path: '/environments/:id',
        desc: '部分更新环境（hostsSourceType / hostsLocalText / hostsSourceUrl 变化时对终值前移校验；null 为显式置空；color 设 g1..g8 或 null 回自动，空串 → 400 INVALID_REQUEST）',
        body: '{ "name": "新名称", "hostsSourceType": "local", "hostsLocalText": "192.0.2.1  api.example.com", "color": "g3", "keepAlive": true }',
      },
      { method: 'DELETE', path: '/environments/:id', desc: '删除环境（运行中 → 409）' },
      { method: 'GET', path: '/environments/:id/status', desc: '运行时摘要' },
      { method: 'GET', path: '/environments/:id/activity', desc: 'Activity 流（?limit=50，1–200）' },
      {
        method: 'POST',
        path: '/environments/:id/hosts/refresh',
        desc: '重拉 remote hosts 并热更新运行中实例（local 源 → 400 HOSTS_SOURCE_INVALID）',
      },
      {
        method: 'POST',
        path: '/environments/:id/instances',
        desc: '创建并启动 Instance（可选 name，同环境唯一）',
        body: '{ "name": "checkout-e2e" }',
        note: 'body 可选：无 body / name=null = 不命名；name 1-64 字符、非纯空白，同环境内唯一，重名 → 409 INSTANCE_NAME_CONFLICT',
      },
      {
        method: 'GET',
        path: '/environments/:id/instances',
        desc: '该环境的实例列表（含运行摘要）',
        note: '与 GET /instances（全量平铺）相对；环境视角列表页用',
      },
      {
        method: 'POST',
        path: '/environments/:id/open',
        desc: '快捷创建实例（create 的别名端点）',
        body: '{ "name": "checkout-e2e" }',
        note: '⚠ 历史端点：语义是「创建并启动新实例」，不是「打开某 URL」；body 同 create（可选 name）',
      },
      { method: 'POST', path: '/environments/:id/stop-all', desc: '停止该环境全部实例' },
      {
        method: 'GET',
        path: '/environments/:id/login-profile',
        desc: '环境登录态视图（惰性创建）',
      },
      {
        method: 'POST',
        path: '/environments/:id/login-profile/capture',
        desc: '捕获快照（运行中 → 409）',
        body: '{ "fromInstanceId": "ins_..." }',
        note: 'body 可选；fromInstanceId 从指定已停止实例捕获（实例即登录源，推荐路径）',
      },
      { method: 'POST', path: '/environments/:id/login-profile/reset', desc: '重置快照' },
      {
        method: 'GET',
        path: '/login-profiles',
        desc: '全部登录态快照列表（含环境名）',
        note: '跨环境汇总视图；单环境视图用 GET /environments/:id/login-profile',
      },
      {
        method: 'GET',
        path: '/environments/:id/session',
        desc: '会话身份层状态',
        note: '策略（off/first-login/always）/当前代/来源实例/Cookie 数/历史代；restore 的回滚观测面',
      },
      {
        method: 'POST',
        path: '/environments/:id/session/restore',
        desc: '回滚 Cookie 保险库到历史代',
        body: '{ "generation": 2 }',
        note: '仅回滚 Cookie 层，文件快照保留当前；代号不存在 → 404 SESSION_GENERATION_NOT_FOUND',
      },
    ],
  },
  {
    group: 'Instances',
    items: [
      {
        method: 'GET',
        path: '/instances',
        desc: '全量实例列表（跨环境平铺）',
        note: 'Instance 平铺 + environmentName；环境视角用 GET /environments/:id/instances',
      },
      { method: 'GET', path: '/instances/:id', desc: '实例详情' },
      {
        method: 'PATCH',
        path: '/instances/:id',
        desc: '部分更新实例（当前仅 proxySetId：绑定代理套组或 null 解绑；带代理的运行中实例立即全部热更新，未经代理的 HTTPS 映射立即生效 / 明文 HTTP 需 restart，未运行下次启动生效）',
        body: '{ "proxySetId": "ps_…" }',
        note: '缺失 / 空串 / 非字符串 → 400 INVALID_REQUEST；套组不存在 → 404 PROXY_SET_NOT_FOUND；实例不存在 → 404 INSTANCE_NOT_FOUND；返回 { instance, proxySetApplied }：instance = 更新后的完整 Instance（含 proxySetId）；proxySetApplied 四态披露本次生效了多少——applied（代理在跑：明文 HTTP 的 maps + 套组级上游已热推，HTTPS 的 maps 已下发页面层）/ https-only（实例运行中但未经代理：启动时无 hosts 且未绑定套组，Chrome 不带 --proxy-server，HTTPS 映射已生效、明文 HTTP 映射与套组级上游 restart 后生效；同时记 Activity info 级 proxy-set-https-only）/ needs-restart（代理未运行且页面层无可下发或下发失败，restart 后生效；记 Activity info 级 proxy-set-needs-restart）/ not-running（下次 start 生效）。已在传输中的连接不重连',
      },
      { method: 'DELETE', path: '/instances/:id', desc: '删除实例（运行中 → 409）' },
      { method: 'GET', path: '/instances/:id/status', desc: '状态摘要' },
      { method: 'POST', path: '/instances/:id/start', desc: '启动' },
      { method: 'POST', path: '/instances/:id/stop', desc: '停止' },
      { method: 'POST', path: '/instances/:id/restart', desc: '重启（stop + start）' },
      { method: 'POST', path: '/instances/:id/focus', desc: '唤出窗口' },
      { method: 'GET', path: '/instances/:id/cdp', desc: 'CDP endpoint（含 WebSocket URL）' },
      {
        method: 'PATCH',
        path: '/instances/:id/color',
        desc: '设置实例覆盖色（g1..g8 覆盖环境身份色；null = 清空回继承环境色；缺失/空串/未知值 → 400 INVALID_REQUEST；返回更新后的 Instance；下次启动/重启生效）',
        body: '{ "color": "g5" }',
        note: '实例覆盖色驱动该实例的 Chrome 主题色/头像/系统色标/页面角标；null 恢复继承环境身份色',
      },
      {
        method: 'GET',
        path: '/instances/:id/extensions',
        desc: '实例级扩展选择视图（configured/extensionIds + 每项 selected/locked）',
        note: 'configured=false（extensionIds=null）表示未按实例配置、沿用库默认启用（enabled=true）的用户扩展；configured=true 时仅 extensionIds 列入的生效（不受库级 enabled 影响）；[] = 明确不装任何用户扩展；system 扩展恒 selected+locked；未知实例 → 404 INSTANCE_NOT_FOUND',
      },
      {
        method: 'PATCH',
        path: '/instances/:id/extensions',
        desc: '设置实例级扩展选择（列入即生效，[] = 不装用户扩展，null = 重置跟随默认启用）',
        body: '{ "extensionIds": ["ext_..."] }',
        note: '列入的用户扩展即生效（不受库级 enabled/默认启用影响）；省略/null = 重置未配置沿用库默认启用的用户扩展；字段缺失/非数组/非字符串 → 400 INVALID_REQUEST；未知扩展 id → 400 列出缺失 id；重复 id 去重保序；system 扩展 id 可传入但始终加载；运行中实例不即时生效，下一次 start/restart 生效',
      },
      {
        method: 'POST',
        path: '/instances/:id/cdp/sessions',
        desc: '发放 CDP 会话（远程/代理访问用，201）',
        note: '返回 { sessionId, baseUrl, expiresAt }，30 分钟有效；实例须运行中（否则 409）；经 17891 隧道访问需 Bearer token',
      },
      {
        method: 'GET',
        path: '/instances/:id/tabs',
        desc: '标签页列表（仅 page）',
        note: '新建页初始 url 可能显示 about:blank（导航未提交）',
      },
      {
        method: 'POST',
        path: '/instances/:id/tabs',
        desc: '新建标签页',
        body: '{ "url": "https://example.com" }',
      },
      {
        method: 'POST',
        path: '/instances/:id/navigate',
        desc: '导航（new + close 组合近似）',
        body: '{ "tabId": "<旧 tab id>", "url": "https://example.org" }',
        note: 'MVP 为组合近似：丢失旧页历史；保留历史的页内导航用 page/navigate（GUI 在用本端点）',
      },
      {
        method: 'GET',
        path: '/instances/:id/console',
        desc: 'console 环（?level=&limit=&tab=）',
        note: '常驻订阅的环形缓冲（500 条，重启即清），非 Chrome 查询接口：console API + 未捕获异常/unhandledrejection（source: "exception"，level=error）+ 页面日志；level 精确匹配，tab 按 targetId 归属过滤（只匹配该 target 自身，跨域 iframe/OOPIF 子 target 需不带 tab 全量查）；响应 meta 恒带 dropped/capacity/since/live（证据边界契约：溢出与采集窗口显式可见；live=false = watcher 未就绪/已断退避中，entries 为断连前旧数据）',
      },
      {
        method: 'GET',
        path: '/instances/:id/network',
        desc: '请求环（?failedOnly=&limit=&tab=），条目含 bodyState',
        note: '常驻订阅，请求完成/失败时入环（1000 条）；failedOnly = 失败或 HTTP≥400；meta 另带 scope:"completed"；条目携带 bodyState/bodyReason（available/partial/evicted/unavailable，响应体证据边界）',
      },
      {
        method: 'GET',
        path: '/instances/:id/network/:requestId/body',
        desc: '分页读响应体（脱敏后）',
        note: '?offset=&limit= 以 UTF-16 code unit 计量（缺省 8192/上限 65536，不劈代理对）；仅 bodyState available/partial 可读（404 不在环 / 409 不可读）；body 落环前已脱敏',
      },
      {
        method: 'GET',
        path: '/instances/:id/screenshot',
        desc: '当前页面 png 截图',
        note: 'base64，复用常驻诊断连接的第一个 http(s) 页面 session；已停止/错误/连接未就绪/无 http 页/后台页 5s 未渲染超时 → 409（超时可重试）',
      },
      {
        method: 'GET',
        path: '/instances/:id/proxy/stats',
        desc: '代理归因观测（?limit=，缺省 200 / 范围 1–1000；?kind= 逗号分隔 hosts,local-map,remote-map,upstream,direct,error 过滤，过滤后取尾部 limit）',
        note: '响应 { instanceId, running, proxyPort, hostsHits:[{host, configuredIp, lastPeerAddr, hits, lastHitAt}], logs:[{ts, kind, method, host, url, status, durationMs, upstream, error}], meta:{dropped, capacity, persisted, persistedLines, persistedFailedLines, truncatedLines} }；persistedFailedLines = 累计落盘失败行数（非零 = 文件比内存环缺行、落盘证据不完整；persistedLines 只计成功写入的行；清日志归零；代理未运行回读路径恒为 0）；kind = hosts/local-map/remote-map/upstream/direct/error（local-map = 命中代理套组本地目录映射由本机文件响应，remote-map = 命中套组远程 URL 改写）；url 只保留 scheme://host[:port]/path（去掉 query/fragment，防令牌泄漏）；未知 kind → 400 INVALID_REQUEST；仅命中 hosts 映射 IP 的成功转发计入 hostsHits；实例未运行 → running=false 并从落盘 JSONL 回读尾部日志（hostsHits 为空、persistedLines=文件总行数、跳过损坏行；文件不存在为空，不报错）；实例不存在 → 404 INSTANCE_NOT_FOUND',
      },
      {
        method: 'POST',
        path: '/instances/:id/proxy/logs/clear',
        desc: '清空实例代理归因日志（内存环 + 落盘 JSONL，计数归零）',
        note: '返回 { ok: true }；实例不存在 → 404 INSTANCE_NOT_FOUND；实例未运行但存在落盘日志文件时同样清空',
      },
      {
        method: 'GET',
        path: '/instances/:id/har',
        desc: '请求环生成 HAR 1.2',
        note: '未采集字段按规范 -1/空集占位（无请求/响应头、分阶段耗时）；_targetUrl 标注归属页面；顶层 _meta 扩展键声明占位语义与证据边界（dropped/capacity/since/live/scope）',
      },
      {
        method: 'GET',
        path: '/instances/:id/metrics',
        desc: '绘制/导航里程碑水位（FCP/LCP/DCL/Load，整数 ms），按标签页分组（?tab=）',
        note: '查询时经常驻连接对各 page 会话 Runtime.evaluate 页内 Performance API 现查，按标签页分组 tabs[]（每项 targetId/targetUrl/metrics，键 FirstContentfulPaint/LargestContentfulPaint/DomContentLoadedEventEnd/LoadEventEnd，未发生的键不出现）；接替已退役的 page-diagnostics LCP/FCP；tabs:[] = 尚无 page 会话，meta.since/live 同 console；?tab= 只看指定页；读取失败的会话数以 meta.unreadable 标注',
      },
    ],
  },
  {
    group: 'Page Control（页面操控）',
    items: [
      {
        method: 'POST',
        path: '/instances/:id/page/snap',
        desc: '可访问性树 + @eN 引用（操作循环起点）；响应含 text/refs_count/generation/hoverScan',
        body: '{ "tab": "<targetId 前缀，单标签可省>" }',
        note: '导航后 @eN 整表失效（PAGE_REF_STALE），重新 snap；跨域 iframe（OOPIF）内容以 [frame] 段内嵌（v0.7+，@eN 跨 frame 连续编号，click 走坐标投影 / fill/press 走帧会话；CSS 选择器仍只查主 frame，单帧导航只失效该帧引用）；hover 感知：行内 [hover] = hover 它会有效果，[hover-reveal] = hover 后才变化；hoverScan = ok|truncated|skipped|error（预算 32 表/2MiB/256 规则，帧内不扫）',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/click',
        desc: '原生输入点击：<sel|@eN>（v0.9+ kit 内核：settle + 可见/启用/遮挡 + 对话框竞速；double/right 透传）',
        body: '{ "target": "@e1", "double": false, "right": false, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/fill',
        desc: '表单填写：聚焦+清空+输入+回读校验；空 value = 仅清空',
        body: '{ "target": "@e2", "value": "文本", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/press',
        desc: '按键：命名键/单字符/组合键（Control+A）；target 先聚焦（v0.9+ keyDown+keyUp）',
        body: '{ "key": "Enter", "target": "@e1", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/hover',
        desc: '悬停（mouseMoved 到元素中心）：菜单展开后重 snap（v0.9+）',
        body: '{ "target": "@e1", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/scroll',
        desc: '滚动：有 target 滚元素、无 target 滚页面（dx/dy = CSS 像素可负）（v0.9+）',
        body: '{ "target": "#feed", "dx": 0, "dy": -600, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/drag',
        desc: '拖拽：<from> <to>（人类化弧线轨迹；两端点同帧，跨帧 → 422）（v0.9+）',
        body: '{ "from": "#thumb", "to": "#drop", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/select',
        desc: '下拉选择：value 按 option 的 value 或可见文本匹配（原生 select 与 combobox 组件）（v0.9+）',
        body: '{ "target": "#state", "value": "已上线", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/check',
        desc: '勾选/取消勾选复选框、单选钮（uncheck=true 取消；已处于目标态 no-op 成功）（v0.9+）',
        body: '{ "target": "#agree", "uncheck": false, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/tap',
        desc: '触摸轻点（touchStart/touchEnd）：移动端仿真页专用（v0.9+）',
        body: '{ "target": "#pay", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/wait',
        desc: '轮询等待元素状态：visible|hidden|attached|detached',
        body: '{ "selector": ".result", "state": "visible", "timeoutMs": 10000, "tab": null }',
      },
      {
        method: 'GET',
        path: '/instances/:id/page/dialogs',
        desc: '自动接管的弹窗历史（近 32 条；?tab=&since= 增量）',
        note: '缓冲 FIFO 逐出累计于 meta.dropped（诚实证据）；since 游标增量拉取，幸存首条 sequence > since+1 即中间有逐出',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/eval',
        desc: '任意 JS 求值（⚠ 高权限：优先 page 原语）',
        body: '{ "expression": "document.title", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/raw',
        desc: '任意 CDP 命令透传（⚠ 最高权限逃生舱）',
        body: '{ "method": "Target.getTargets", "params": {}, "tab": null, "browser": true }',
        note: 'browser=true 发 browser 级；缺省发 tab 的 page session',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/html',
        desc: '页面/元素 outerHTML（selector 缺省 = 整文档）',
        body: '{ "selector": "#main", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/clickxy',
        desc: '视口 CSS 像素坐标点击（无 hit-test；跨域 iframe 入口）',
        body: '{ "x": 100, "y": 200, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/type',
        desc: '当前焦点处输入（clickxy 点入跨域 iframe 后用它）',
        body: '{ "text": "输入内容", "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/intercept',
        desc: 'Fetch 会话层拦截：规则集整表替换（mock/setHeaders/block）',
        body: '{ "rules": [{ "id": "r1", "match": { "urlPattern": "*://api.foo.com/v1/*" }, "action": { "type": "mock", "status": 200, "body": "{}" } }], "tab": null }',
        note: '任务内动态规则（0.8.0 起唯一网络改写面，net-rules 已退役）；本地决策不逐请求往返；连接重建自动失效；resourceTypes 合法集 Document/Stylesheet/Image/Media/Font/Script/XHR/Fetch/Ping/Other（大小写不敏感；WebSocket/Manifest 等在 0.7.x 内核真机被拒、系统 Chrome 未复核）；未命中/失败一律放行',
      },
      {
        method: 'GET',
        path: '/instances/:id/page/intercept',
        desc: '拦截状态：规则命中计数/剩余/活跃 + 干预记录环（200 条，url 脱敏）',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/loadall',
        desc: '循环点击"加载更多"直到元素消失',
        body: '{ "selector": ".more", "intervalMs": 1500, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/navigate',
        desc: '页内导航（page session 上 Page.navigate，保留历史）',
        body: '{ "url": "https://example.com", "tab": null }',
        note: '等 load 至多 25s；未证实 → loaded:false（非失败）；导航失败 → 500 PAGE_NAV_FAILED',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/back',
        desc: '导航历史后退一步（无更早条目 → 409 PAGE_NAV_NO_HISTORY）',
        body: '{ "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/forward',
        desc: '导航历史前进一步（无更晚条目 → 409 PAGE_NAV_NO_HISTORY）',
        body: '{ "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/reload',
        desc: '重载当前页（ignoreCache 跳过缓存）',
        body: '{ "ignoreCache": true, "tab": null }',
        note: '等待语义同 page/navigate（等 load 至多 25s，未证实 → loaded:false）',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/screenshot',
        desc: '元素/视口/全页 png 截图：target = @eN 或 CSS 选择器（缺省 = 当前视口）；full = true 截发起时刻整文档（与 target 互斥）；返回 base64 png',
        body: '{ "target": "@e1", "full": false, "tab": null }',
        note: '元素路径与 click 同定位链，clip 取元素包围盒；未命中 → 404 PAGE_ELEMENT_NOT_FOUND。full：clip 全文档 + captureBeyondViewport（不滚动页面，fixed 元素只出现一次，懒加载未加载内容不在图）；单边超限截断标 truncated（上限 = 16384 设备像素 ÷ DPR，Retina = 8192 CSS px）；响应带 width/height（截取 CSS px）与 documentWidth/documentHeight（发起时刻原始读数）',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/pdf',
        desc: '整页 PDF（Page.printToPDF）：landscape/printBackground/纸张英寸可调，缺省 Letter 纵向带背景',
        body: '{ "landscape": false, "printBackground": true, "paperWidth": 8.5, "paperHeight": 11, "tab": null }',
        note: '纸张单位英寸；A4 = 8.27×11.69',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/diff',
        desc: '快照文本 diff：当前 snap ↔ 基线（无 baseline 用滚动基线并更新；baseline 给定只比较；首次全 added）（v0.7+）',
        body: '{ "baseline": null, "selector": null, "compact": false, "depth": null, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/diff-shot',
        desc: '像素 diff：base64 png 基线 ↔ 当前截图（阈值 0.1 容抗锯齿；尺寸不一致披露 dimensionMismatch）（v0.7+）',
        body: '{ "baseline": "<b64png>", "full": false, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/profiler/start',
        desc: '启动性能采样（Chrome tracing；categories 缺省全家桶；常驻不占串行锁；重复 → 409）（v0.7+）',
        body: '{ "categories": null, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/profiler/stop',
        desc: '停止采样落盘 traceEvents JSON（out 缺省 <id>-trace.json；收集至多 30s；无运行中 → 409）（v0.7+）',
        body: '{ "out": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/record/start',
        desc: '启动页录屏（screencast→ffmpeg；file 扩展名定容器；fps 1-60 缺省 30；cursor 合成光标；重复 → 409；无 ffmpeg → 422）（v0.7+）',
        body: '{ "file": "/tmp/demo.webm", "fps": 30, "cursor": true, "tab": null }',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/record/stop',
        desc: '停止录屏并落盘（编码收尾数秒；响应 path/frames/capturedFrames/fps；无运行中 → 409）（v0.7+）',
        body: '{ "status": false }',
        note: '按 start 锚点路由，无需 tab；无运行中（从未 start / 已 stop / 连接重建或锚点 tab 关闭致运行态废弃）→ 409 PAGE_RECORD_NOT_RUNNING；启动中调 stop → 409 PAGE_RECORD_ALREADY_ACTIVE「录制正在启动」；失败不回填（capture 任务已终结，诚实报错即终态）',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/emulate',
        desc: '设备仿真：preset（iphone-14 等 6 款，自带真实 UA）或 viewport+可选 userAgent/mobile/touch；off=true 恢复',
        body: '{ "preset": "iphone-14", "tab": null }',
        note: '仅作用该 tab 的 page session；重复 emulate = 覆盖；未知预设 → 422 PAGE_EMULATE_UNKNOWN_PRESET',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/extract',
        desc: '表格结构化提取：target = @eN 或 CSS 选择器（仅 table/[role=table|grid|treegrid]），缺省 = 主文档最大表格自动发现；返回 { columns, rows, coverage, meta }',
        body: '{ "target": "@e1", "tab": null }',
        note: 'null 单元格 = 被合并覆盖/空位、"" = 真实空单元格；coverage.datasetComplete 只有 unknown/incomplete（永不装作取全）；非表格目标 → 422 PAGE_EXTRACT_NOT_A_TABLE；单元格预算 10000 超限整行截断',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/download-wait',
        desc: '等待下一次下载完成（命令式：先调本端点再触发点击）；返回 filePath/fileName/bytes/mimeType',
        body: '{ "timeoutMs": 30000, "tab": null }',
        note: '落盘在实例 profile 的 downloads/ 目录（随实例删除清理）；失败/取消 → 500 PAGE_DOWNLOAD_FAILED；超时（无终态）→ 409 PAGE_DOWNLOAD_TIMEOUT；并发下载先到先得，其余进记录环',
      },
      {
        method: 'GET',
        path: '/instances/:id/page/downloads',
        desc: '下载终态记录环（最近 20 条，含已消费——matched 字段区分）',
      },
      {
        method: 'POST',
        path: '/instances/:id/page/upload',
        desc: '上传：主机文件设入页面 file input（DOM.setFileInputFiles，触发原生 change）',
        body: '{ "target": "input[type=file]", "filePath": "/abs/path/file.png", "tab": null }',
        note: 'filePath 必须绝对路径且拒符号链接（422）；不存在 → 404；超 100MB → 422；非 input[type=file] → 422 PAGE_TARGET_NOT_FILE_INPUT；不拷贝文件（CDP 引用主机路径）；drop 上传不支持',
      },
    ],
  },
  {
    group: 'Remote Access（远程接入）',
    items: [
      {
        method: 'GET',
        path: '/remote-access/status',
        desc: '隧道实时状态',
        note: '{ enabled, target, state: disabled/connecting/connected/reconnecting/unsupported, lastError, since, pid, restarts, landingReady }',
      },
      {
        method: 'POST',
        path: '/remote-access/token',
        desc: '轮换访问令牌',
        note: '旧令牌立即失效，同时清空全部活跃 CDP 会话；返回 { token }（settings 中 remoteAccessToken 只读呈现）',
      },
    ],
  },
  {
    group: 'Settings',
    items: [
      { method: 'GET', path: '/settings', desc: '应用设置' },
      {
        method: 'PUT',
        path: '/settings',
        desc: '更新设置（部分更新）',
        body: '{ "developerMode": true, "chromePath": "/usr/bin/google-chrome", "upstreamProxy": "http://127.0.0.1:8899" }',
      },
    ],
  },
  {
    group: 'Events',
    items: [
      {
        method: 'GET',
        path: '/events',
        desc: '业务事件 SSE 流（text/event-stream）',
        note: 'event: 为事件名（instance-started 等），data: 为落库行同款富 JSON；15s 心跳注释行；断开自动退订、历史不回放（走 activity 查询）',
      },
    ],
  },
  {
    group: 'Kernel',
    items: [
      {
        method: 'GET',
        path: '/kernel/status',
        desc: '浏览器内核状态（系统 Google Chrome 定位结果：found/version/path/source）',
      },
    ],
  },
  {
    group: 'Proxy Sets（代理套组）',
    items: [
      {
        method: 'GET',
        path: '/proxy-sets',
        desc: '代理套组列表（localMaps / remoteMaps / upstream；规则以规范形态回显，含 enabled:false 的条目）',
      },
      {
        method: 'PUT',
        path: '/proxy-sets',
        desc: '保存代理套组（id 缺 = 新建 201，有 = 整组替换 200；落库前规范化 + 校验；同名 → 409 PROXY_SET_NAME_CONFLICT；带 id 但不存在 → 404 PROXY_SET_NOT_FOUND）',
        body: '{ "name": "离线包", "localMaps": [{ "protocol": "http", "host": "example.com", "path": "/app/*", "localDir": "/abs/dist" }], "remoteMaps": [{ "protocol": "https", "host": "api.example.com", "path": "/v1/*", "targetProtocol": "https", "targetHost": "staging.example.com", "targetPath": "/v1/*" }], "upstream": { "enabled": true, "scheme": "http", "host": "127.0.0.1", "port": 8899 } }',
        note: '整组替换语义：未给的字段 = 清空。规则兼容 {match, targetDir} / {match, target}（含 $1）glob 形态输入，落库一律规范成结构化。path 尾部 * = 前缀通配（最长前缀优先）；host 不支持通配；localDir 须绝对路径；规则非法 → 400 INVALID_REQUEST 列字段；upstream 非法 → 400 UPSTREAM_PROXY_INVALID。响应 { set, appliedTo, httpsOnly, needsRestart }：appliedTo = 全部生效的运行中实例 id（代理在跑，两层都已推）；httpsOnly = 运行中但未经代理、HTTPS 映射已生效而明文 HTTP 映射与套组级上游 restart 后才生效的实例 id；needsRestart = 本次不生效、restart 后才生效的实例 id；三者互斥。优先级：hosts > localMap > remoteMap > 套组 upstream > 全局 upstream > 直连；明文 HTTP 的映射在代理层完成，HTTPS 的映射在页面层经 CDP Fetch 完成（同一份匹配语义；只覆盖 page / iframe 会话，service worker / worker 发起的请求不经映射）',
      },
      {
        method: 'DELETE',
        path: '/proxy-sets/:id',
        desc: '删除代理套组（仍被实例绑定 → 409 PROXY_SET_IN_USE，message 列实例 id；不存在 → 404 PROXY_SET_NOT_FOUND）',
        note: '返回 { deleted: true, id }；需先在各实例上 PATCH proxySetId: null 解绑',
      },
    ],
  },
  {
    group: 'Extensions',
    items: [
      { method: 'GET', path: '/extensions', desc: '扩展列表（含状态）' },
      {
        method: 'POST',
        path: '/extensions',
        desc: '注册扩展（服务端读 manifest 提取元数据）',
        body: '{ "path": "/absolute/path/to/extension-dir" }',
        note: '注册后库默认启用、未按实例配置的新实例自动加载；Agent 只能引用已注册资源，无按路径加载；path 须为绝对路径，同目录重复（含已禁用）→ 409 EXTENSION_ALREADY_EXISTS',
      },
      { method: 'GET', path: '/extensions/:id', desc: '扩展详情（manifest 元数据）' },
      {
        method: 'PATCH',
        path: '/extensions/:id',
        desc: '设置用户扩展库级默认启用/禁用（系统扩展 → 403）',
        body: '{ "enabled": false }',
        note: 'enabled 仅影响未按实例配置的实例与新建实例；实例工作台显式列入仍生效；变化只影响之后启动的实例（Chromium 机制）',
      },
      { method: 'DELETE', path: '/extensions/:id', desc: '移除注册项（不删源文件；系统扩展 → 403）' },
      {
        method: 'GET',
        path: '/extensions/:id/config',
        desc: '读扩展运行时配置（?environmentId=）',
        note: '省略 query = 全局默认；未配置 → config: null；未知 environmentId → 404。仅内置 system 扩展且声明 configFile 才可配置——当前内置扩展均未声明，暂无任何扩展可配置；用户注册的扩展为 Direct Mode，configurable 恒为 false。端点为未来内置可配置扩展预留',
      },
      {
        method: 'PUT',
        path: '/extensions/:id/config',
        desc: '写扩展运行时配置（?environmentId=）',
        body: '{}',
        note: 'body 即扩展自定义 JSON 对象（≤64KB，非法 → 400 EXTENSION_CONFIG_INVALID）；per-env 覆盖全局默认；对新启动实例生效；当前暂无任何扩展可配置（见 GET），语法参考见 extension get 的 configDocsUrl',
      },
    ],
  },
];
