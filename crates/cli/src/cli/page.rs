//! page 命令组 —— 页面控制：snap / click / fill / press / wait / dialogs /
//! eval / html / clickxy / loadall / type / navigate / back / forward /
//! reload / screenshot / pdf / emulate。
//!
//! 行为语义全部在服务层 page_service：本组只做参数透传 + 渲染。
//! 核心循环（对齐 SKILL.md 教学）：`snap` 拿 @eN 引用 → `click`/`fill`/
//! `press --target` 用引用操作 → 页面变化后重新 `snap`。引用是
//! durable 的：SPA 同文档更新后旧 @eN 仍可用；收到 PAGE_REF_STALE 时重
//! snap（而非对旧引用重试）。
//!
//! 渲染约定：
//! - snap：文本树（@eN 内联在行内，本身就是主产物）+ 一行元信息；
//! - click/fill/press/wait/eval/clickxy/loadall/type：一行 `result`（服务端
//!   人性化结果串，如 `Clicked <BUTTON> "Save" (native input @150,130)`）；
//!   命令期间自动应答了对话框时追加一行提示（dialogs_seen）；
//! - html：主产物在 `html` 字段（可能很大），text/quiet 原样到 stdout
//!   （不加元信息——dialogs_seen 只在 --json 里可见）；
//! - dialogs：SEQ TYPE MESSAGE 表 + cursor 行（增量拉取的 --since 值）；
//! - screenshot/pdf：解码 base64 落盘（--out，缺省 <实例id>.png/.pdf；
//!   screenshot --full 缺省 <实例id>-full.png，文本输出附 size 与截断标注），
//!   quiet 输出路径（与 instance screenshot/har 同先例）；emulate：一行 result；
//! - diff：摘要行（changed + counts）+ unified diff 文本，quiet =
//!   changed 布尔串；diff-shot：differing/ratio 行 + --out 落差异图，quiet =
//!   differing；profiler start/stop：result 型（stop 附 path/eventCount，
//!   quiet = 落盘路径；warning/lagged 残缺披露透传）；intercept-set/get：
//!   result 型 / 规则表 + journal 表（quiet = 规则数 / `id\thits\tremaining` 行）。
//! - 三态：`--json` 响应原样透传（分流收敛在 [`snap_out`]/[`result_out`]
//!   纯函数——文本树不得直接打到 stdout，管道侧要拿到合法 JSON）；
//!   `--quiet` 输出单行主结果（snap = targetId，其余 = result 行），
//!   供 `$(...)` 捕获。

use clap::Subcommand;

use super::output::{OutputCtx, PageOut, TableRow};
use super::GlobalArgs;
use crate::client::AgentClient;
use crate::error::CliError;

/// page 子命令树。tab 参数（targetId 或唯一前缀）缺省 = 唯一页面标签自动
/// 选中，多标签 → 409 PAGE_TAB_AMBIGUOUS 且 message 列出全部 targetId
///（显式前缀仍是无匹配 404 / 多匹配 409）。
#[derive(Debug, Subcommand)]
pub enum PageCommands {
    /// 可访问性树快照 + @eN 引用（操作循环起点；引用 durable：报
    /// PAGE_REF_STALE 时重 snap，SPA 同文档更新后旧引用仍可用）
    #[command(about = "可访问性树快照：可交互节点带 @e1..@eN 引用（操作循环起点）")]
    Snap {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀，由 instance tabs 获得；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(value_name = "TAB_ID")]
        tab: Option<String>,
        /// 压缩输出（去掉空行/冗余层级）
        #[arg(short = 'c', long)]
        compact: bool,
        /// 只保留可交互节点（带 @eN 引用的行）
        #[arg(short = 'i', long)]
        interactive: bool,
        /// 渲染深度上限（缩进层级）
        #[arg(short = 'd', long, value_name = "N")]
        depth: Option<usize>,
        /// link 节点附 url= 属性
        #[arg(short = 'u', long)]
        urls: bool,
        /// 只快照该 CSS 选择器命中的子树
        #[arg(short = 's', long, value_name = "SEL")]
        selector: Option<String>,
    },

    /// 原生输入点击（选择器或 @eN 引用；双击/右键经 ClickSpec 透传）
    #[command(
        about = "原生输入点击：<sel|@eN>（kit ClickPhase 三段，settle + 可见/遮挡校验；--double 双击 / --right 右键）"
    )]
    Click {
        /// 实例 id
        id: String,
        /// 点击目标：@eN 引用（上次 snap 产生）或 CSS 选择器
        target: String,
        /// 双击（clickCount=2）
        #[arg(long)]
        double: bool,
        /// 右键（button=right）
        #[arg(long)]
        right: bool,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 聚焦 + 清空 + 输入 + 回读校验（表单填写用它，别 eval 手写）
    #[command(
        about = "填写输入框：<sel|@eN> <value>（聚焦→清空→输入→回读校验；空 value = 仅清空）"
    )]
    Fill {
        /// 实例 id
        id: String,
        /// 填写目标：@eN 引用或 CSS 选择器
        target: String,
        /// 填入文本（空串 = 仅清空）
        value: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 按键（三段键盘事件；--target 先聚焦）
    #[command(about = "按键：<key>（如 Enter / Control+A；--target 先聚焦再按）")]
    Press {
        /// 实例 id
        id: String,
        /// 键名：Enter/Tab/单字符/组合键（Control+A 等）
        key: String,
        /// 可选聚焦目标：@eN 引用或 CSS 选择器
        #[arg(long, value_name = "SEL|@eN")]
        target: Option<String>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 悬停（菜单展开类页面的 hover 触发）
    #[command(about = "悬停：<sel|@eN>（mouseMoved；展开后重 snap 拿新引用）")]
    Hover {
        /// 实例 id
        id: String,
        /// 悬停目标：@eN 引用或 CSS 选择器
        target: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 滚动（有目标滚元素、无目标滚页面）
    #[command(about = "滚动：[sel|@eN] <dx> <dy>（有目标滚元素，无目标滚页面；像素可负）")]
    Scroll {
        /// 实例 id
        id: String,
        /// 可选滚动目标 + 滚动量：`<dx> <dy>`（滚页面）或 `<sel|@eN> <dx> <dy>`（滚元素）
        #[arg(value_name = "[SEL|@eN] DX DY", num_args = 2..=3, allow_negative_numbers = true)]
        args: Vec<String>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 拖拽（滑块/排序/拖放；人类化轨迹）
    #[command(about = "拖拽：<from> <to>（弧线缓动轨迹；两端点同帧）")]
    Drag {
        /// 实例 id
        id: String,
        /// 拖拽起点：@eN 引用或 CSS 选择器
        from: String,
        /// 拖拽终点：@eN 引用或 CSS 选择器
        to: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 下拉选择（原生 select 与 combobox 组件）
    #[command(about = "下拉选择：<sel|@eN> <value>（按 value 或可见文本匹配）")]
    Select {
        /// 实例 id
        id: String,
        /// 选择目标：@eN 引用或 CSS 选择器
        target: String,
        /// 选项 value 或可见文本（label）
        value: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 勾选/取消勾选复选框或单选钮
    #[command(about = "勾选：<sel|@eN> [--uncheck 取消勾选]（已处于目标态 = no-op 成功）")]
    Check {
        /// 实例 id
        id: String,
        /// 勾选目标：@eN 引用或 CSS 选择器（input 或关联 label）
        target: String,
        /// 取消勾选（缺省 = 勾选）
        #[arg(long)]
        uncheck: bool,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 触摸轻点（移动端仿真页面）
    #[command(about = "触摸轻点：<sel|@eN>（touchStart/touchEnd，仿真页专用）")]
    Tap {
        /// 实例 id
        id: String,
        /// 轻点目标：@eN 引用或 CSS 选择器
        target: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 轮询等待元素状态
    #[command(
        about = "等待元素状态：<selector>（--state visible|hidden|attached|detached，缺省 visible）"
    )]
    Wait {
        /// 实例 id
        id: String,
        /// CSS 选择器
        selector: String,
        /// 等待状态：visible（缺省）/ hidden / attached / detached
        #[arg(long)]
        state: Option<String>,
        /// 超时时长：10s / 250ms / 裸数字=ms（缺省 10s）。客户端总上限 10 分钟，
        /// 超过约 9m50s 会被客户端先超时（exit 8）——更长等待请用作业级超时
        #[arg(long)]
        timeout: Option<String>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 已自动应答的对话框日志（增量游标拉取）
    #[command(
        about = "对话框日志：alert/confirm/prompt/beforeunload 均已自动 accept（--since 增量拉取）"
    )]
    Dialogs {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
        /// 游标：只返回 sequence 严格大于 N 的条目（缺省全部）
        #[arg(long)]
        since: Option<u64>,
    },

    /// 任意 JS 求值（高权限，最后手段）
    #[command(
        about = "任意 JS 求值：<expr>（⚠ 高权限：优先 snap/click 等专用原语，仅在不够用时用）"
    )]
    Eval {
        /// 实例 id
        id: String,
        /// JS 表达式（开头是 - 时需用 -- 分隔）
        expression: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 任意 CDP 命令透传（最高权限逃生舱）
    #[command(
        about = "CDP 命令透传：<method> [json params]（⚠ 最高权限逃生舱：仅在 page 原语不够用时用；--browser 发 browser 级）"
    )]
    Raw {
        /// 实例 id
        id: String,
        /// CDP 方法名（如 "Emulation.setDeviceMetricsOverride"）
        method: String,
        /// 命令参数 JSON（缺省 = {}；开头是 - 时需用 -- 分隔）
        params: Option<String>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
        /// 发 browser 级（Target.getTargets 等）；缺省发到 tab 的 page session。browser 级不依赖 tab：--tab 可省，传了但不存在也不报错（响应 targetId 为 null）
        #[arg(long)]
        browser: bool,
    },

    /// 读页面 HTML（整文档或选择器命中元素）
    #[command(about = "读 HTML：[selector]（缺省 = 整文档 outerHTML；未命中 → 404 exit 3）")]
    Html {
        /// 实例 id
        id: String,
        /// CSS 选择器（缺省 = 整文档 documentElement.outerHTML）
        selector: Option<String>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 视口坐标点击（无定位/遮挡校验，坐标即意图）
    #[command(about = "坐标点击：<x> <y>（视口 CSS 像素；无校验，点错不拦）")]
    Clickxy {
        /// 实例 id
        id: String,
        /// 视口 CSS 像素横坐标
        x: f64,
        /// 视口 CSS 像素纵坐标
        y: f64,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 循环点击「加载更多」类按钮直到消失
    #[command(
        about = "循环点击：<selector>（直到消失；--interval 缺省 1500ms，--max-clicks 缺省 200）"
    )]
    Loadall {
        /// 实例 id
        id: String,
        /// CSS 选择器（待循环点击的按钮）
        selector: String,
        /// 轮询间隔：1500ms / 1.5s / 裸数字=ms（缺省 1500ms）
        #[arg(long)]
        interval: Option<String>,
        /// 点击上限（缺省 200；达上限仍未消失时结果明示 still present）
        #[arg(long)]
        max_clicks: Option<u32>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 向当前焦点元素输入文本（跨域 iframe 唯一输入路径）
    #[command(
        about = "输入文本到当前焦点元素：<text>（跨域 iframe 输入唯一路径；先 clickxy 点入）"
    )]
    Type {
        /// 实例 id
        id: String,
        /// 非空文本（空串 → 400 exit 7）
        text: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 页内导航（保留历史；与 instance navigate 的区别见 CLI.md）
    #[command(
        about = "页内导航：<url>（同一标签内 Page.navigate，保留历史；等 load 至多 25s，未证实 → loaded:false）"
    )]
    Navigate {
        /// 实例 id
        id: String,
        /// 目标 URL（http/https，与 instance navigate 同白名单；非法 → 400 exit 7）
        url: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 历史后退（无更早条目 → 409 exit 5）
    #[command(about = "历史后退一步（无更早条目 → 409 PAGE_NAV_NO_HISTORY）")]
    Back {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 历史前进（无更晚条目 → 409 exit 5）
    #[command(about = "历史前进一步（无更晚条目 → 409 PAGE_NAV_NO_HISTORY）")]
    Forward {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 重载当前页（--ignore-cache 跳过缓存）
    #[command(
        about = "重载当前页（--ignore-cache 跳过缓存；等 load 至多 25s，未证实 → loaded:false）"
    )]
    Reload {
        /// 实例 id
        id: String,
        /// 跳过缓存（Page.reload ignoreCache）
        #[arg(long)]
        ignore_cache: bool,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 元素/视口 png 截图
    #[command(
        about = "png 截图：[sel|@eN] 缺省 = 当前视口；--out 写文件（缺省 <实例id>.png），quiet 输出路径"
    )]
    Screenshot {
        /// 实例 id
        id: String,
        /// 截图目标：@eN 引用（上次 snap 产生）或 CSS 选择器；缺省 = 当前视口整幅
        target: Option<String>,
        /// 全页截图：截发起时刻的整文档（懒加载未加载内容不在图中；与 target 互斥）
        #[arg(long, conflicts_with = "target")]
        full: bool,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
        /// 输出文件路径（--full 缺省 <实例id>-full.png，普通缺省 <实例id>.png）
        #[arg(long = "out")]
        out: Option<String>,
    },

    /// 整页 PDF
    #[command(
        about = "整页 PDF：--out 写文件（缺省 <实例id>.pdf）；--landscape 横向；--no-print-background 去背景；--paper-width/--paper-height 英寸（缺省 Letter 8.5×11）"
    )]
    Pdf {
        /// 实例 id
        id: String,
        /// 横向打印（缺省纵向）
        #[arg(long)]
        landscape: bool,
        /// 不打印背景色/背景图（缺省打印）
        #[arg(long = "no-print-background")]
        no_print_background: bool,
        /// 纸宽（英寸；缺省 8.5）
        #[arg(long)]
        paper_width: Option<f64>,
        /// 纸高（英寸；缺省 11）
        #[arg(long)]
        paper_height: Option<f64>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
        /// 输出文件路径
        #[arg(long = "out")]
        out: Option<String>,
    },

    /// 快照文本 diff：当前 snap ↔ 基线的行级 diff
    #[command(
        about = "快照 diff：[TAB]（当前 snap ↔ 上次基线；无变化 quiet 输出 false；快照超 2MiB 不入基线标 baselineCleared）"
    )]
    Diff {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(value_name = "TAB_ID")]
        tab: Option<String>,
        /// 只快照该 CSS 选择器命中的子树（与 snap --selector 同源）
        #[arg(short = 's', long, value_name = "SEL")]
        selector: Option<String>,
        /// 压缩快照输出（与 snap --compact 同源）
        #[arg(short = 'c', long)]
        compact: bool,
        /// 渲染深度上限（缩进层级）
        #[arg(short = 'd', long, value_name = "N")]
        depth: Option<usize>,
        /// 基线快照文本文件（上次 diff --json 的基线或自备；给定 = 只比较不更新滚动基线）
        #[arg(long, value_name = "PATH")]
        baseline_file: Option<String>,
    },

    /// 像素 diff：基线 png ↔ 当前截图
    #[command(
        about = "像素 diff：<--baseline-file PNG>（必填）↔ 当前截图；--full 当前侧全页；--out 写差异图"
    )]
    DiffShot {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(value_name = "TAB_ID")]
        tab: Option<String>,
        /// 基线截图文件（png；必填——像素 diff 无默认基线）
        #[arg(long, value_name = "PNG")]
        baseline_file: String,
        /// 当前侧用全页截图（缺省当前视口）
        #[arg(long)]
        full: bool,
        /// 差异图落盘路径（仅 differing 时有图；缺省不落盘，--json 可取 base64）
        #[arg(long = "out")]
        out: Option<String>,
    },

    /// 启动性能采样（常驻，不占实例串行锁）
    #[command(
        about = "启动性能采样：[TAB] [--categories \"a,b\"]（缺省全家桶；重复 start → 409；stop 落盘）"
    )]
    ProfilerStart {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(value_name = "TAB_ID")]
        tab: Option<String>,
        /// 追踪分类（逗号分割；缺省 = devtools.timeline/v8/blink 全家桶）
        #[arg(long, value_name = "CATS")]
        categories: Option<String>,
    },

    /// 停止采样并落盘（按 start 锚点路由，无需 tab）
    #[command(about = "停止采样并落盘：[--out F]（缺省 <实例id>-trace.json；traceEvents JSON）")]
    ProfilerStop {
        /// 实例 id
        id: String,
        /// 落盘路径（app 主机；缺省 <实例id>-trace.json）
        #[arg(long = "out")]
        out: Option<String>,
    },

    /// 启动页录屏（常驻，不占实例串行锁）
    #[command(
        about = "启动页录屏：<FILE> [--fps N] [--cursor]（扩展名定容器；重复 start → 409；无 ffmpeg → 422；stop 结算）"
    )]
    RecordStart {
        /// 实例 id
        id: String,
        /// 输出文件路径（app 主机；扩展名定容器：.webm/.mp4/.mov…；无扩展名 → 400）
        #[arg(value_name = "FILE")]
        file: String,
        /// 采样率（1-60；缺省 30）
        #[arg(long, value_name = "N")]
        fps: Option<u32>,
        /// 合成光标（页内覆盖层 + 输入采样插值）
        #[arg(long)]
        cursor: bool,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 停止录屏并结算产物（按 start 锚点路由，无需 tab）
    #[command(
        about = "停止录屏：[--status]（编码收尾可能数秒；quiet = 产物路径；无运行中 → 409）"
    )]
    RecordStop {
        /// 实例 id
        id: String,
        /// 附完整终态（capture 模式/设备缩放等披露字段）
        #[arg(long)]
        status: bool,
    },

    /// Fetch 会话层拦截规则集整表下发（空数组 = 清空）
    #[command(
        about = "拦截规则整表下发：<ID> --rules <json|@file> [--tab T]（mock/setHeaders/block；'[]' = 清空；连接重建即失效）"
    )]
    InterceptSet {
        /// 实例 id
        id: String,
        /// 规则集 JSON 数组（或 @file 读文件）：[{"id","match":{"urlPattern"},"action":{...}}]，wire 形态见 AGENT-API.md「Fetch 会话层拦截」
        #[arg(long, value_name = "JSON|@FILE")]
        rules: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 拦截状态：各规则命中/剩余/活跃 + 干预记录环
    #[command(
        about = "拦截状态：<ID> [--tab T]（规则命中/剩余表 + 干预记录 journal）"
    )]
    InterceptGet {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 表格结构化提取（表格/网格 → JSON；CSV 未做）
    #[command(
        about = "表格提取：[sel|@eN] 缺省 = 主文档最大表格；输出 { columns, rows, coverage, meta }；--out 写 JSON 文件"
    )]
    Extract {
        /// 实例 id
        id: String,
        /// 表格目标：@eN 引用（上次 snap 产生）或 CSS 选择器（仅 table/[role=table|grid|treegrid]）；
        /// 缺省 = 主文档内最大表格自动发现
        target: Option<String>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
        /// 输出 JSON 文件路径（全量 payload pretty 写入；缺省仅打印；quiet 时输出路径）
        #[arg(long = "out")]
        out: Option<String>,
    },

    /// 设备仿真
    #[command(
        about = "设备仿真：--preset 预设（iphone-14 等）| --viewport WxH [--user-agent UA] [--mobile] [--touch] | --off 恢复；仅作用该 tab"
    )]
    Emulate {
        /// 实例 id
        id: String,
        /// 预设名：iphone-14 / iphone-se / pixel-7 / galaxy-s23 / ipad-air / desktop-1080p
        #[arg(
            long,
            conflicts_with_all = ["viewport", "user_agent", "mobile", "touch", "off"]
        )]
        preset: Option<String>,
        /// 自定义视口，如 390x844（CSS 像素）
        #[arg(long, value_name = "WxH", conflicts_with_all = ["off"])]
        viewport: Option<String>,
        /// 覆盖 UA（仅 viewport 形态）
        #[arg(long)]
        user_agent: Option<String>,
        /// mobile 语义（viewport 形态缺省关闭）
        #[arg(long)]
        mobile: bool,
        /// 触摸仿真（viewport 形态缺省关闭）
        #[arg(long)]
        touch: bool,
        /// 清除全部仿真（viewport / UA / touch）
        #[arg(long)]
        off: bool,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 等待下一次下载完成（命令式等待：先调它再 click 触发）
    #[command(
        about = "等待下载完成：[--timeout-ms 30000]（命令式：先调本命令，再另行 click 触发下载；落盘在实例 profile 的 downloads/ 目录）"
    )]
    DownloadWait {
        /// 实例 id
        id: String,
        /// 等待窗口毫秒数（缺省 30000；> 590000 本地拒绝 exit 2——客户端总上限 10 分钟，
        /// 更长等待请用作业级超时）
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 下载终态记录环查询（最近 20 条，含已消费）
    #[command(about = "下载记录：最近 20 条终态（完成/取消/中断，含已消费——matched 列区分）")]
    Downloads {
        /// 实例 id
        id: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 上传：主机文件设入 file input
    #[command(
        about = "上传：<sel|@eN> <主机绝对路径>（设入 input[type=file]；路径拒符号链接；≤100MB）"
    )]
    Upload {
        /// 实例 id
        id: String,
        /// file input 目标：@eN 引用或 CSS 选择器
        target: String,
        /// 主机本地绝对路径（拒符号链接；不存在 → 404 exit 3；超 100MB → 422 exit 7）
        file_path: String,
        /// 目标标签页（targetId 或唯一前缀；缺省 = 唯一页面标签自动选中，多标签报错列出全部）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },
}

/// page 组分发入口（main.rs dispatch 的唯一调用点）。
pub fn run(cmd: &PageCommands, globals: &GlobalArgs, client: &AgentClient) -> Result<(), CliError> {
    match cmd {
        PageCommands::Snap {
            id,
            tab,
            compact,
            interactive,
            depth,
            urls,
            selector,
        } => snap(
            globals,
            client,
            id,
            tab.as_deref(),
            &SnapFlags {
                compact: *compact,
                interactive: *interactive,
                depth: *depth,
                urls: *urls,
                selector: selector.as_deref(),
            },
        ),
        PageCommands::Click {
            id,
            target,
            double,
            right,
            tab,
        } => click(globals, client, id, target, *double, *right, tab.as_deref()),
        PageCommands::Fill {
            id,
            target,
            value,
            tab,
        } => fill(globals, client, id, target, value, tab.as_deref()),
        PageCommands::Press {
            id,
            key,
            target,
            tab,
        } => press(globals, client, id, key, target.as_deref(), tab.as_deref()),
        PageCommands::Hover { id, target, tab } => {
            hover(globals, client, id, target, tab.as_deref())
        }
        PageCommands::Scroll { id, args, tab } => scroll(globals, client, id, args, tab.as_deref()),
        PageCommands::Drag { id, from, to, tab } => {
            drag(globals, client, id, from, to, tab.as_deref())
        }
        PageCommands::Select {
            id,
            target,
            value,
            tab,
        } => select(globals, client, id, target, value, tab.as_deref()),
        PageCommands::Check {
            id,
            target,
            uncheck,
            tab,
        } => check(globals, client, id, target, *uncheck, tab.as_deref()),
        PageCommands::Tap { id, target, tab } => tap(globals, client, id, target, tab.as_deref()),
        PageCommands::Wait {
            id,
            selector,
            state,
            timeout,
            tab,
        } => wait(
            globals,
            client,
            id,
            selector,
            state.as_deref(),
            timeout.as_deref(),
            tab.as_deref(),
        ),
        PageCommands::Dialogs { id, tab, since } => {
            dialogs(globals, client, id, tab.as_deref(), *since)
        }
        PageCommands::Eval {
            id,
            expression,
            tab,
        } => eval(globals, client, id, expression, tab.as_deref()),
        PageCommands::Raw {
            id,
            method,
            params,
            tab,
            browser,
        } => raw(
            globals,
            client,
            id,
            method,
            params.as_deref(),
            tab.as_deref(),
            *browser,
        ),
        PageCommands::Html { id, selector, tab } => {
            html(globals, client, id, selector.as_deref(), tab.as_deref())
        }
        PageCommands::Clickxy { id, x, y, tab } => {
            clickxy(globals, client, id, *x, *y, tab.as_deref())
        }
        PageCommands::Loadall {
            id,
            selector,
            interval,
            max_clicks,
            tab,
        } => loadall(
            globals,
            client,
            id,
            selector,
            interval.as_deref(),
            *max_clicks,
            tab.as_deref(),
        ),
        PageCommands::Type { id, text, tab } => r#type(globals, client, id, text, tab.as_deref()),
        PageCommands::Navigate { id, url, tab } => {
            navigate(globals, client, id, url, tab.as_deref())
        }
        PageCommands::Back { id, tab } => back(globals, client, id, tab.as_deref()),
        PageCommands::Forward { id, tab } => forward(globals, client, id, tab.as_deref()),
        PageCommands::Reload {
            id,
            ignore_cache,
            tab,
        } => reload(globals, client, id, *ignore_cache, tab.as_deref()),
        PageCommands::Screenshot {
            id,
            target,
            full,
            tab,
            out,
        } => screenshot(
            globals,
            client,
            id,
            target.as_deref(),
            *full,
            tab.as_deref(),
            out.as_deref(),
        ),
        PageCommands::Pdf {
            id,
            landscape,
            no_print_background,
            paper_width,
            paper_height,
            tab,
            out,
        } => pdf(
            globals,
            client,
            id,
            *landscape,
            !*no_print_background,
            *paper_width,
            *paper_height,
            tab.as_deref(),
            out.as_deref(),
        ),
        PageCommands::Diff {
            id,
            tab,
            selector,
            compact,
            depth,
            baseline_file,
        } => diff(
            globals,
            client,
            id,
            tab.as_deref(),
            selector.as_deref(),
            *compact,
            *depth,
            baseline_file.as_deref(),
        ),
        PageCommands::DiffShot {
            id,
            tab,
            baseline_file,
            full,
            out,
        } => diff_shot(
            globals,
            client,
            id,
            tab.as_deref(),
            baseline_file,
            *full,
            out.as_deref(),
        ),
        PageCommands::ProfilerStart {
            id,
            tab,
            categories,
        } => profiler_start(
            globals,
            client,
            id,
            tab.as_deref(),
            categories.as_deref().unwrap_or(""),
        ),
        PageCommands::ProfilerStop { id, out } => {
            profiler_stop(globals, client, id, out.as_deref())
        }
        PageCommands::RecordStart {
            id,
            file,
            fps,
            cursor,
            tab,
        } => record_start(globals, client, id, file, *fps, *cursor, tab.as_deref()),
        PageCommands::RecordStop { id, status } => record_stop(globals, client, id, *status),
        PageCommands::InterceptSet { id, rules, tab } => {
            intercept_set(globals, client, id, rules, tab.as_deref())
        }
        PageCommands::InterceptGet { id, tab } => {
            intercept_get(globals, client, id, tab.as_deref())
        }
        PageCommands::Extract {
            id,
            target,
            tab,
            out,
        } => extract(
            globals,
            client,
            id,
            target.as_deref(),
            tab.as_deref(),
            out.as_deref(),
        ),
        PageCommands::Emulate {
            id,
            preset,
            viewport,
            user_agent,
            mobile,
            touch,
            off,
            tab,
        } => emulate(
            globals,
            client,
            id,
            preset.as_deref(),
            viewport.as_deref(),
            user_agent.as_deref(),
            *mobile,
            *touch,
            *off,
            tab.as_deref(),
        ),
        PageCommands::DownloadWait {
            id,
            timeout_ms,
            tab,
        } => download_wait(globals, client, id, *timeout_ms, tab.as_deref()),
        PageCommands::Downloads { id, tab } => downloads(globals, client, id, tab.as_deref()),
        PageCommands::Upload {
            id,
            target,
            file_path,
            tab,
        } => upload(globals, client, id, target, file_path, tab.as_deref()),
    }
}

/// snap 的选项集（CLI 解析 → client body；与 API/MCP 的 SnapParams 同源）
#[derive(Default)]
pub(crate) struct SnapFlags<'a> {
    pub(crate) compact: bool,
    pub(crate) interactive: bool,
    pub(crate) depth: Option<usize>,
    pub(crate) urls: bool,
    pub(crate) selector: Option<&'a str>,
}

/// `page snap <ID> [TAB_ID]`：文本树 + 元信息行（非空时附 removed: 行）。
/// quiet 输出 targetId（后续命令 `--tab $(...)` 的取值源）；json 响应原样
/// 透传（F3）。
fn snap(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
    flags: &SnapFlags,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_snap(id, tab, flags)?;
    print_page_out(&out, snap_out(&resp, &out));
    Ok(())
}

/// click/fill/press/wait 共用渲染：quiet 输出 result 行（变更类无 id 可捕获，
/// 结果串即主产物）；json 响应原样透传；table = result 行 + 可选
/// dialogs_seen 提示行。
fn render_result(out: &OutputCtx, resp: &serde_json::Value) {
    print_page_out(out, result_out(resp, out));
}

/// `page click <ID> <sel|@eN> [--double] [--right] [--tab T]`
fn click(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: &str,
    double: bool,
    right: bool,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_click(id, target, double, right, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page fill <ID> <sel|@eN> <value> [--tab T]`
fn fill(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: &str,
    value: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_fill(id, target, value, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page press <ID> <key> [--target <sel|@eN>] [--tab T]`
fn press(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    key: &str,
    target: Option<&str>,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_press(id, key, target, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page hover <ID> <sel|@eN> [--tab T]`
fn hover(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_hover(id, target, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page scroll <ID> [sel|@eN] <dx> <dy> [--tab T]`：位置参数 2 或 3 个
///（负数被 clap 当 flag，故整组收集后本地解析定形）。非法形态/非数字
/// 本地 exit 2。
fn scroll(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    args: &[String],
    tab: Option<&str>,
) -> Result<(), CliError> {
    let (target, dx_s, dy_s) = match args {
        [dx, dy] => (None, dx, dy),
        [t, dx, dy] => (Some(t.as_str()), dx, dy),
        _ => {
            return Err(CliError::Local(
                "scroll 参数为 <dx> <dy> 或 <sel|@eN> <dx> <dy>（像素可负）".into(),
            ))
        }
    };
    let bad = |what: &str| CliError::Local(format!("scroll {what} 必须为数字（CSS 像素，可负）"));
    let dx: f64 = dx_s.parse().map_err(|_| bad("dx"))?;
    let dy: f64 = dy_s.parse().map_err(|_| bad("dy"))?;
    let resp = client.page_scroll(id, target, dx, dy, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page drag <ID> <from> <to> [--tab T]`
fn drag(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    from: &str,
    to: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_drag(id, from, to, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page select <ID> <sel|@eN> <value> [--tab T]`
fn select(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: &str,
    value: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_select(id, target, value, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page check <ID> <sel|@eN> [--uncheck] [--tab T]`
fn check(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: &str,
    uncheck: bool,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_check(id, target, uncheck, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page tap <ID> <sel|@eN> [--tab T]`
fn tap(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_tap(id, target, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page wait <ID> <selector> [--state V] [--timeout 10s] [--tab T]`
fn wait(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    selector: &str,
    state: Option<&str>,
    timeout: Option<&str>,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_wait(id, selector, state, timeout, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page eval <ID> <expr> [--tab T]`：result 型渲染（对象结果 = pretty JSON
/// 多行串）。高权限工具，服务端语义已由契约文档披露。
fn eval(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    expression: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_eval(id, expression, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page raw <ID> <method> [json] [--tab T] [--browser]`：CDP 透传，result
/// 原样 pretty JSON。params 非法 JSON 在本地报参数错。
fn raw(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    method: &str,
    params: Option<&str>,
    tab: Option<&str>,
    browser: bool,
) -> Result<(), CliError> {
    let params: serde_json::Value = match params {
        None => serde_json::json!({}),
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| CliError::Local(format!("params 不是合法 JSON: {e}")))?,
    };
    let resp = client.page_raw(id, method, params, tab, browser)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page html <ID> [selector] [--tab T]`：html 原样到 stdout（主产物即输出物）；
/// --json 响应原样（dialogs_seen 只在该分支可见）。
fn html(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    selector: Option<&str>,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_html(id, selector, tab)?;
    print_page_out(&out, html_out(&resp, &out));
    Ok(())
}

/// `page clickxy <ID> <x> <y> [--tab T]`
fn clickxy(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    x: f64,
    y: f64,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_clickxy(id, x, y, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page loadall <ID> <selector> [--interval 1500ms] [--max-clicks 200] [--tab T]`
fn loadall(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    selector: &str,
    interval: Option<&str>,
    max_clicks: Option<u32>,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_loadall(id, selector, interval, max_clicks, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page type <ID> <text> [--tab T]`
fn r#type(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    text: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_type(id, text, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page navigate <ID> <url> [--tab T]`：result 型渲染（result 行内含加载
/// 证据：load complete / not confirmed / same-document navigation）。
fn navigate(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    url: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_navigate(id, url, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page back <ID> [--tab T]`
fn back(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_back(id, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page forward <ID> [--tab T]`
fn forward(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_forward(id, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page screenshot <ID> [sel|@eN] [--full] [--tab T] [--out F]`：解码 base64
/// 写 png（与 instance screenshot 同模式：缺省 <实例id>.png，--full 缺省
/// <实例id>-full.png，quiet 输出路径，json 模式响应原样不落盘）。魔数校验
/// 失败显式报错，不写坏文件。--full 时文本输出附 size（实际截取 CSS 像素）
/// 与截断标注（超 16384px 诚实提示，不静默丢尾巴）。
fn screenshot(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: Option<&str>,
    full: bool,
    tab: Option<&str>,
    out_path: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_screenshot(id, target, full, tab)?;
    let data = resp.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let bytes = decode_base64(data, PNG_MAGIC, "截图")?;
    if !out.json {
        let path = out_path
            .map(str::to_string)
            .unwrap_or_else(|| format!("{id}{}.png", if full { "-full" } else { "" }));
        std::fs::write(&path, &bytes)
            .map_err(|e| CliError::Local(format!("写截图文件失败 {path}: {e}")))?;
        if out.quiet {
            out.print_id(&path);
        } else {
            let mut rows = vec![
                ("file".into(), path.clone()),
                ("bytes".into(), bytes.len().to_string()),
            ];
            let mut payload =
                serde_json::json!({ "file": path, "bytes": bytes.len(), "format": "png" });
            if full {
                let size = format!(
                    "{}x{}",
                    resp.get("width").and_then(|v| v.as_i64()).unwrap_or(0),
                    resp.get("height").and_then(|v| v.as_i64()).unwrap_or(0)
                );
                rows.push(("size".into(), size.clone()));
                payload["size"] = serde_json::json!(size);
                if resp
                    .get("truncated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    rows.push(("truncated".into(), "true".into()));
                    payload["truncated"] = serde_json::json!(true);
                }
            }
            out.render_kv(&rows, payload);
        }
    } else {
        out.render_kv(&[], resp);
    }
    Ok(())
}

/// `page pdf <ID> [--tab T] [--out F] [--landscape] [--no-print-background]
/// [--paper-width W] [--paper-height H]`：解码 base64 写 pdf（缺省
/// <实例id>.pdf）。--landscape / --no-print-background 为开关形态，发送前
/// 归一为服务端语义（缺省纵向 + 打印背景）。
fn pdf(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    landscape: bool,
    print_background: bool,
    paper_width: Option<f64>,
    paper_height: Option<f64>,
    tab: Option<&str>,
    out_path: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_pdf(
        id,
        tab,
        landscape,
        print_background,
        paper_width,
        paper_height,
    )?;
    let data = resp.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let bytes = decode_base64(data, PDF_MAGIC, "PDF")?;
    if !out.json {
        let path = out_path
            .map(str::to_string)
            .unwrap_or_else(|| format!("{id}.pdf"));
        std::fs::write(&path, &bytes)
            .map_err(|e| CliError::Local(format!("写 PDF 文件失败 {path}: {e}")))?;
        if out.quiet {
            out.print_id(&path);
        } else {
            out.render_kv(
                &[
                    ("file".into(), path.clone()),
                    ("bytes".into(), bytes.len().to_string()),
                ],
                serde_json::json!({ "file": path, "bytes": bytes.len(), "format": "pdf" }),
            );
        }
    } else {
        out.render_kv(&[], resp);
    }
    Ok(())
}

/// `page diff <ID> [TAB] [-s SEL] [-c] [-d N] [--baseline-file F]`：
/// 当前 snap ↔ 基线的行级 diff。--baseline-file 读文本文件（缺本地文件
/// → exit 2，不建连；本地校验失败 = Local，与 --hosts-file 读失败同族）；无则用
/// 服务端滚动基线。table = 摘要行 + diff 文本
//（无变化时省略）；quiet = changed 布尔串；json 原样。
fn diff(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
    selector: Option<&str>,
    compact: bool,
    depth: Option<usize>,
    baseline_file: Option<&str>,
) -> Result<(), CliError> {
    let baseline = match baseline_file {
        Some(p) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| CliError::Local(format!("读基线文件失败 {p}: {e}")))?,
        ),
        None => None,
    };
    let resp = client.page_diff(id, tab, selector, compact, depth, baseline.as_deref())?;
    print_page_out(
        &OutputCtx::from(globals),
        diff_out(&resp, &OutputCtx::from(globals)),
    );
    Ok(())
}

/// `page diff-shot <ID> --baseline-file <png> [--full] [--tab T] [--out F]`
//：像素 diff。CLI 读 png 转 base64 上行；--out 在 differing 时写
/// 差异图（quiet = 路径）；无 --out 的 quiet = differing 布尔串。
fn diff_shot(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
    baseline_file: &str,
    full: bool,
    out_path: Option<&str>,
) -> Result<(), CliError> {
    use base64::Engine;
    let png_bytes = std::fs::read(baseline_file)
        .map_err(|e| CliError::Local(format!("读基线截图失败 {baseline_file}: {e}")))?;
    if !png_bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(CliError::Local(format!(
            "基线文件不是 png（魔数校验失败）: {baseline_file}"
        )));
    }
    let baseline_b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    let out = OutputCtx::from(globals);
    let resp = client.page_diff_shot(id, tab, full, &baseline_b64)?;
    // --out：仅 differing（有差异图）时落盘；给了 --out 但 identical → 提示行
    if let Some(p) = out_path {
        if let Some(img) = resp.get("image").and_then(|v| v.as_str()) {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(img)
                .map_err(|e| CliError::Local(format!("差异图 base64 解码失败: {e}")))?;
            std::fs::write(p, &bytes)
                .map_err(|e| CliError::Local(format!("写差异图失败 {p}: {e}")))?;
        } else if !out.quiet && !out.json {
            out.render_text(format!("no diff image (identical) — {p} not written"));
            return Ok(());
        }
    }
    print_page_out(&out, diff_shot_out(&resp, &out, out_path));
    Ok(())
}

/// `page profiler start <ID> [TAB] [--categories "a,b"]`：result 型
/// 渲染。categories 逗号分割（trim 空项）。
fn profiler_start(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
    categories: &str,
) -> Result<(), CliError> {
    let cats: Option<Vec<String>> = if categories.is_empty() {
        None
    } else {
        Some(
            categories
                .split(',')
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .collect(),
        )
    };
    let resp = client.page_profiler_start(id, tab, cats)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page profiler stop <ID> [--out F]`：result 行含落盘路径；
/// --out 缺省本地拼 <id>-trace.json（与 screenshot 缺省名同风格，CLI cwd）；
/// 相对路径按 CLI 当前目录解析为绝对路径后上行（F-G-10：服务端落盘的 cwd
/// 是 app 进程 cwd，与终端 cwd 不同；远程接入请直接给 app 主机绝对路径）；
/// table 无条件附「app 主机路径」提示行；warning/lagged（kit 残缺披露）透传
/// 打印（F-G-13）；quiet = 落盘路径（响应缺 path → Protocol，不污染管道）。
fn profiler_stop(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    out_path: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let path = resolve_server_out_path(
        out_path.unwrap_or(&format!("{id}-trace.json")),
        "--out",
    )?;
    let resp = client.page_profiler_stop(id, Some(&path))?;
    if out.quiet {
        out.print_id(&require_path(&resp, "profiler stop")?);
        return Ok(());
    }
    if out.json {
        out.render_kv(&[], resp);
        return Ok(());
    }
    out.render_text(format!(
        "{}\npath: {} · events: {}{}\n{}",
        resp.get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("(响应缺少 result 字段)"),
        resp.get("path").and_then(|v| v.as_str()).unwrap_or("?"),
        resp.get("eventCount")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
        incomplete_note(&resp),
        SERVER_PATH_NOTE
    ));
    Ok(())
}

/// table 模式的服务端落盘路径提示行（F-G-10）：同机场景下「服务端 cwd ≠ CLI
/// cwd」的提示同样有价值，不以 sameHost 为条件。
const SERVER_PATH_NOTE: &str =
    "（app 主机路径；相对路径已按 CLI 当前目录解析；远程接入请直接给 app 主机绝对路径）";

/// kit 残缺披露 → table 附注（F-G-13）：warning（超限丢弃）/ lagged（总线
/// 溢出跳过条数）任一存在即追加一行，调用方不得把「成功 + eventCount=N」
/// 误读为完整 trace。
fn incomplete_note(resp: &serde_json::Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(w) = resp.get("warning").and_then(|v| v.as_str()) {
        parts.push(format!("warning: {w}"));
    }
    if let Some(n) = resp.get("lagged").and_then(|v| v.as_u64()) {
        parts.push(format!("lagged: {n}（事件总线溢出跳过 {n} 条，trace 可能不完整）"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("\n{}", parts.join("\n"))
    }
}

/// quiet 模式的 path 取值（F-G-15）：响应缺 path 字段 = 协议形状异常 →
/// `CliError::Protocol`（exit 1），不把错误文案打进 stdout 污染 `$(...)` 管道。
fn require_path(resp: &serde_json::Value, what: &str) -> Result<String, CliError> {
    resp.get("path")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| CliError::Protocol(format!("{what} 响应缺少 path 字段")))
}

/// `page record start <ID> <FILE> [--fps N] [--cursor] [--tab T]`：
/// result 型渲染（path/fps/cursor 详情行）。FILE 必填（app 主机路径，
/// 扩展名定容器——不设缺省名，静默写 <id>.webm 到未知位置比报 400 差）；
/// 相对路径按 CLI 当前目录解析为绝对路径后上行（F-G-10）。
fn record_start(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    file: &str,
    fps: Option<u32>,
    cursor: bool,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let file = resolve_server_out_path(file, "FILE")?;
    let resp = client.page_record_start(id, &file, fps, cursor, tab)?;
    if out.quiet {
        out.print_id(&resp.get("path").and_then(|v| v.as_str()).unwrap_or(&file));
        return Ok(());
    }
    if out.json {
        out.render_kv(&[], resp);
        return Ok(());
    }
    let cursor_desc = if resp
        .get("cursor")
        .and_then(|v| v.as_bool())
        .unwrap_or(cursor)
    {
        "on"
    } else {
        "off"
    };
    out.render_text(format!(
        "{}\npath: {}{} · fps: {} · cursor: {}",
        resp.get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("(响应缺少 result 字段)"),
        resp.get("path").and_then(|v| v.as_str()).unwrap_or(&file),
        SERVER_PATH_NOTE,
        resp.get("fps")
            .map(|v| v.to_string())
            .unwrap_or_else(|| fps.map(|f| f.to_string()).unwrap_or_else(|| "30".into())),
        cursor_desc,
    ));
    Ok(())
}

/// `page record stop <ID> [--status]`：quiet = 产物路径（缺 path → Protocol，
/// F-G-15）；table = result + path/frames 详情行（--status 时 json 分支自然
/// 携带完整终态）。
fn record_stop(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    status: bool,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_record_stop(id, status)?;
    if out.quiet {
        out.print_id(&require_path(&resp, "record stop")?);
        return Ok(());
    }
    if out.json {
        out.render_kv(&[], resp);
        return Ok(());
    }
    out.render_text(format!(
        "{}\npath: {} · frames: {} · captured: {}",
        resp.get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("(响应缺少 result 字段)"),
        resp.get("path").and_then(|v| v.as_str()).unwrap_or("?"),
        resp.get("frames")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
        resp.get("capturedFrames")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
    ));
    Ok(())
}

/// `page intercept-set <ID> --rules <json|@file> [--tab T]`：规则集整表
/// 下发。`@` 前缀 = 读文件（规则 JSON 在 shell 里带引号转义极易写错，文件
/// 形态是 skill 推荐用法）；本地先验 JSON 合法且为数组（exit 2，不建连）。
/// table = result 行 + 规则数/patterns/mockUpstream；quiet = 规则数；json 原样。
fn intercept_set(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    rules: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let rules_json = read_json_arg(rules)?;
    let out = OutputCtx::from(globals);
    let resp = client.page_intercept_set(id, tab, &rules_json)?;
    print_page_out(&out, intercept_set_out(&resp, &out));
    Ok(())
}

/// `page intercept-get <ID> [--tab T]`：规则命中/剩余/活跃表 + 干预记录环
/// （journal 截断 60 字符，全量走 --json）。table = 规则表 + journal 表；
/// 无活跃拦截时打印 note 行；quiet = 每行 `id\thits\tremaining`；json 原样。
fn intercept_get(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_intercept_get(id, tab)?;
    if out.quiet {
        for row in intercept_rules_rows(&resp) {
            out.print_id(&format!("{}\t{}\t{}", row.cells[0], row.cells[3], row.cells[4]));
        }
        return Ok(());
    }
    if out.json {
        out.render_kv(&[], resp);
        return Ok(());
    }
    if let Some(note) = resp.get("note").and_then(|v| v.as_str()) {
        out.render_text(format!("note: {note}"));
        return Ok(());
    }
    out.render_text(format!(
        "liveSince: {} · rules: {}",
        resp.get("liveSince").map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        resp.get("rules").and_then(|v| v.as_array()).map(Vec::len).unwrap_or(0)
    ));
    out.render_list(
        &["ID", "URL_PATTERN", "ACTION", "HITS", "REMAINING", "ACTIVE"],
        &intercept_rules_rows(&resp),
    );
    let journal = intercept_journal_rows(&resp);
    if !journal.is_empty() {
        out.render_text(format!("journal ({}):", journal.len()));
        out.render_list(&["TIME", "OUTCOME", "RULE", "URL", "DETAIL"], &journal);
    }
    Ok(())
}

/// `--rules` 入参：`@path` 读文件；否则原样。先验 JSON 合法 + 数组（否则 exit 2）。
fn read_json_arg(raw: &str) -> Result<String, CliError> {
    let text = match raw.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| CliError::Local(format!("读规则文件失败 {path}: {e}")))?,
        None => raw.to_string(),
    };
    let parsed: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| CliError::Local(format!("--rules 不是合法 JSON: {e}")))?;
    if !parsed.is_array() {
        return Err(CliError::Local(
            "--rules 必须是 JSON 数组（清空传 '[]'）".into(),
        ));
    }
    Ok(text)
}

/// 服务端落盘路径归一（F-G-10）：相对路径按 CLI 当前目录解析为绝对路径再上行
///（record-start <file> / profiler-stop --out）。父目录必须存在（否则 exit 2 并
/// 提示远程接入须给 app 主机绝对路径；不探测可写性——写入权限错误由服务端
/// 落盘时披露）——远程接入时本机绝对路径在 app 主机上多半不存在，服务端报错
/// message 含完整路径能立即看出；远程请直接给 app 主机绝对路径。
fn resolve_server_out_path(raw: &str, flag: &str) -> Result<String, CliError> {
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        return Ok(raw.to_string());
    }
    let cwd = std::env::current_dir()
        .map_err(|e| CliError::Local(format!("读取当前目录失败: {e}")))?;
    let abs = cwd.join(p);
    match abs.parent().map(std::fs::metadata) {
        Some(Ok(m)) if m.is_dir() => {}
        Some(Ok(_)) | None => {
            return Err(CliError::Local(format!(
                "{flag} 的父目录不存在或不是目录：{}（相对路径按 CLI 当前目录解析；远程接入请给 app 主机绝对路径）",
                abs.display()
            )));
        }
        Some(Err(e)) => {
            return Err(CliError::Local(format!(
                "{flag} 的父目录不可访问 {}：{e}（相对路径按 CLI 当前目录解析；远程接入请给 app 主机绝对路径）",
                abs.display()
            )));
        }
    }
    Ok(abs.to_string_lossy().into_owned())
}

/// `page emulate <ID> (--preset P | --viewport WxH [--user-agent UA] [--mobile]
/// [--touch] | --off) [--tab T]`：三形态互斥在 clap 层拦（preset 冲突
/// viewport/UA/mobile/touch/off；viewport 冲突 off），服务端仍独立校验。
/// 开关型 flag（mobile/touch）只在置位时随 body 发送，未置位走服务端缺省
/// （viewport 形态两者缺省 false）。
fn emulate(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    preset: Option<&str>,
    viewport: Option<&str>,
    user_agent: Option<&str>,
    mobile: bool,
    touch: bool,
    off: bool,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let body = if off {
        serde_json::json!({ "off": true, "tab": tab })
    } else if let Some(p) = preset {
        serde_json::json!({ "preset": p, "tab": tab })
    } else {
        let Some(v) = viewport else {
            return Err(CliError::Local(
                "需要 --preset、--viewport WxH 或 --off 之一（clap 冲突检查应已拦住此路径）".into(),
            ));
        };
        let (w, h) = parse_viewport(v)?;
        serde_json::json!({
            "viewport": { "width": w, "height": h },
            "userAgent": user_agent,
            "mobile": mobile.then_some(true),
            "touch": touch.then_some(true),
            "tab": tab,
        })
    };
    let resp = client.page_emulate(id, body)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page download-wait <ID> [--timeout-ms N] [--tab T]`：命令式等待
/// 下一次下载完成。quiet = filePath；table = 文件行 + 落盘路径（未核证时
/// 标注）；json 原样。
///
/// F-J-05：`--timeout-ms` 走 page 族 long 客户端（总上限 10 分钟），用户给的超时
/// 若超过客户端上限，CLI 会先于服务端超时并被误归 exit 8「应用未运行」
///（应用正在运行且仍在等待）。此处对整数毫秒做本地校验（零解析成本，不违
/// 「时长字符串服务端解析」纪律）：> 590_000 → Local exit 2，提示缩小或用
/// 作业级超时。`page wait --timeout` 是时长字符串，不校验（文档/--help 注明）。
fn download_wait(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    timeout_ms: Option<u64>,
    tab: Option<&str>,
) -> Result<(), CliError> {
    check_download_wait_timeout(timeout_ms)?;
    let out = OutputCtx::from(globals);
    let resp = client.page_download_wait(id, timeout_ms, tab)?;
    if out.quiet {
        out.print_id(resp.get("filePath").and_then(|v| v.as_str()).unwrap_or(""));
        return Ok(());
    }
    if out.json {
        out.render_kv(&[], resp);
        return Ok(());
    }
    out.render_text(download_wait_text(&resp));
    Ok(())
}

/// download-wait 的本地超时上限校验（F-J-05，纯函数供单测）：page 族客户端总上限
/// 10 分钟（client.rs LONG_OP_CEILING），留约 10s 给连接/服务端/响应，超出即
/// 客户端先超时 → exit 8 误导。阈值取 590_000（对 download_wait 偏保守但无害）。
/// `None` / 阈值内放行；> 阈值 → `CliError::Local`（exit 2，不建连）。
fn check_download_wait_timeout(timeout_ms: Option<u64>) -> Result<(), CliError> {
    const MAX_TIMEOUT_MS: u64 = 590_000;
    match timeout_ms {
        Some(ms) if ms > MAX_TIMEOUT_MS => Err(CliError::Local(format!(
            "--timeout-ms {ms} 超过客户端 10 分钟兜底（上限 {MAX_TIMEOUT_MS}ms）：会被客户端先超时并误报为应用不可达，请缩小 --timeout-ms 或用作业级超时"
        ))),
        _ => Ok(()),
    }
}

/// `page downloads <ID> [--tab T]`：终态记录环。json = 服务端完整响应（含
/// capacity/targetId，F-J-01，分流在 [`downloads_out`]）。
fn downloads(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_downloads(id, tab)?;
    print_page_out(&out, downloads_out(&resp, &out));
    Ok(())
}

/// `page upload <ID> <sel|@eN> <绝对路径> [--tab T]`：result 型渲染。
fn upload(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: &str,
    file_path: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_upload(id, target, file_path, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page reload <ID> [--ignore-cache] [--tab T]`
fn reload(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    ignore_cache: bool,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let resp = client.page_reload(id, ignore_cache, tab)?;
    render_result(&OutputCtx::from(globals), &resp);
    Ok(())
}

/// `page extract <ID> [sel|@eN] [--tab T] [--out F]`：表格 → 结构化 JSON。
/// --out 两模式都写全量 payload（与 screenshot 的「json 模式忽略 --out」不同：
/// 这里文件内容 = stdout payload，无歧义）；缺省模式打摘要 + 数据表
///（单元格列 60 字符截断，全量走 --out/--json）；quiet = 行数（--out 时路径）。
fn extract(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    target: Option<&str>,
    tab: Option<&str>,
    out_path: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_extract(id, target, tab)?;
    if let Some(p) = out_path {
        let pretty = serde_json::to_string_pretty(&resp)
            .map_err(|e| CliError::Local(format!("序列化 JSON 失败: {e}")))?;
        std::fs::write(p, pretty)
            .map_err(|e| CliError::Local(format!("写 JSON 文件失败 {p}: {e}")))?;
    }
    print_page_out(&out, extract_out(&resp, &out, out_path));
    Ok(())
}

/// "390x844"（x/X 均可）→ (390, 844)；格式/正整数校验本地拦（exit 2）。
fn parse_viewport(s: &str) -> Result<(i64, i64), CliError> {
    let bad = || CliError::Local(format!("--viewport 格式为 WxH（如 390x844），got \"{s}\""));
    let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let w: i64 = w.parse().map_err(|_| bad())?;
    let h: i64 = h.parse().map_err(|_| bad())?;
    if w <= 0 || h <= 0 {
        return Err(bad());
    }
    Ok((w, h))
}

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const PDF_MAGIC: &[u8] = b"%PDF-";

/// base64 解码 + 魔数校验（png/pdf 共用）：数据非预期格式显式报协议错
/// （exit 1），不静默写坏文件。与 instance.rs 的 decode_base64_png 同策略，
/// 因 pdf 需不同魔数在此参数化（不顺手重构 instance 侧）。
fn decode_base64(data: &str, magic: &[u8], label: &str) -> Result<Vec<u8>, CliError> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| CliError::Local(format!("{label} base64 解码失败: {e}")))?;
    if !bytes.starts_with(magic) {
        return Err(CliError::Protocol(format!(
            "{label} 数据格式不符（魔数校验失败）"
        )));
    }
    Ok(bytes)
}

/// `page dialogs <ID> [--tab T] [--since N]`：SEQ TYPE MESSAGE 表；
/// 表前一行 cursor（下次 --since 增量值）。quiet 每行 `seq\ttype\tmessage`。
/// 三态分流收敛在 [`dialogs_out`]（F-J-01）：json = 服务端完整响应（含
/// cursor/meta），不再拆 entries 成数组而丢顶层键。
fn dialogs(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
    since: Option<u64>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let resp = client.page_dialogs(id, tab, since)?;
    print_page_out(&out, dialogs_out(&resp, &out));
    Ok(())
}

// ---------------------------------------------------------------------------
// 渲染纯函数（`*_text` / `*_rows` / `*_note`：只渲染不打印，单测直接断言；
// 服务端响应为自由形状 Value，提取全部防御式缺省）
// ---------------------------------------------------------------------------

/// page 组三态分流薄壳：按模式落 stdout（println 仍收敛在 output.rs）。
/// 产物类型 [`PageOut`] 与落盘逻辑已提到 output.rs（instance 组 console/network
/// 共用，F-J-01），此处保留本组调用点的既有名字。
fn print_page_out(out: &OutputCtx, rendered: PageOut) {
    super::output::print_out(out, rendered)
}

/// snap 三态：quiet → targetId；json → 响应原样；table → 元信息 + 文本树。
fn snap_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    if out.quiet {
        return PageOut::Quiet(
            resp.get("targetId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    PageOut::Text(snap_text(resp))
}

/// result 型命令（click/fill/press/wait/eval/clickxy/loadall/type）三态：json
/// 原样（dialogs_seen 已在响应体内，透传自然携带）；table = result 行 +
/// 附注行（单字符串两行，与逐行 println 字节等价）。
fn result_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    if out.quiet {
        return PageOut::Quiet(result_line(resp));
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let mut text = result_line(resp);
    if let Some(note) = dialogs_seen_note(resp) {
        text.push('\n');
        text.push_str(&note);
    }
    PageOut::Text(text)
}

/// html 三态：text/quiet = html 字段原样到 stdout（html 本身就是主产物，
/// 不加元信息行；dialogs_seen 只在 json 分支可见）；json =
/// 响应原样。缺字段时不装作成功（空串落 stdout 便于发现契约漂移）。
fn html_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    let html = || {
        resp.get("html")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    if out.quiet {
        return PageOut::Quiet(html());
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    PageOut::Text(html())
}

/// snap 的 table 模式输出：元信息行 + 文本树。树是主产物（@eN 引用内联），
/// 元信息行放前面供脚本 grep（targetId / refs_count / generation / cursorScan）。
/// cursorScan 非 ok 时（超大页面跳过了 cursor 扫描，隐藏 input 的 label 不提升）
/// 追加到 meta 行——agent 不看 --json 也能知道快照为何少了这些控件。
fn snap_text(resp: &serde_json::Value) -> String {
    let str_or = |key: &str| {
        resp.get(key)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into())
    };
    let removed = resp
        .get("removedRefs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    // cursorScan：仅非 ok 时披露（默认 ok 是常态，不占用 meta 行）
    let cursor_scan_note = match resp.get("cursorScan").and_then(|v| v.as_str()) {
        Some("ok") | None => String::new(),
        Some(other) => format!(" · cursorScan: {other}"),
    };
    let hints_note = if resp.get("hintsTruncated").and_then(|v| v.as_bool()) == Some(true) {
        " · hints: truncated".to_string()
    } else {
        String::new()
    };
    let meta = format!(
        "targetId: {} · refs: {} · generation: {}{}{}",
        str_or("targetId"),
        str_or("refs_count"),
        str_or("generation"),
        cursor_scan_note,
        hints_note
    );
    let tree = resp.get("text").and_then(|v| v.as_str()).unwrap_or("");
    if removed.is_empty() {
        format!("{meta}\n{tree}")
    } else {
        format!("{meta}\nremoved: {removed}\n{tree}")
    }
}

/// diff 三态：quiet = changed 布尔串；json = 响应原样；table = 摘要行
//（changed + counts + baselineCleared 披露）+ diff 文本（无变化省略；
/// 首次无基线时全部计为 added——文档披露语义）。
fn diff_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    if out.quiet {
        return PageOut::Quiet(
            resp.get("changed")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let counts = |key: &str| {
        resp.pointer(&format!("/counts/{key}"))
            .and_then(|v| v.as_u64())
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into())
    };
    let changed = resp
        .get("changed")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "?".into());
    let mut summary = format!(
        "changed: {changed} · added: {} · removed: {} · unchanged: {}",
        counts("added"),
        counts("removed"),
        counts("unchanged"),
    );
    if resp
        .get("baselineCleared")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        summary.push_str("\nbaselineCleared: 快照超 2MiB 未入基线（下次 diff 与空基线比较）");
    }
    let diff_text = resp.get("diff").and_then(|v| v.as_str()).unwrap_or("");
    if diff_text.is_empty() {
        PageOut::Text(summary)
    } else {
        PageOut::Text(format!("{summary}\n{diff_text}"))
    }
}

/// diff-shot 三态：quiet = differing 布尔串（--out 落差异图时路径优先，
/// 落盘在 diff_shot 命令层已处理）；json 原样；table = differing/ratio 行
//（+ 尺寸不一致披露 + 落盘路径行）。
fn diff_shot_out(resp: &serde_json::Value, out: &OutputCtx, out_path: Option<&str>) -> PageOut {
    if out.quiet {
        return PageOut::Quiet(
            resp.get("differing")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let differing = resp
        .get("differing")
        .and_then(|v| v.as_bool())
        .map(|b| b.to_string())
        .unwrap_or_else(|| "?".into());
    let ratio = resp
        .get("ratio")
        .and_then(|v| v.as_f64())
        .map(|r| format!("{r:.2}%"))
        .unwrap_or_else(|| "?".into());
    let mut text = format!("differing: {differing} · ratio: {ratio}");
    if let Some(dm) = resp.get("dimensionMismatch") {
        text.push_str(&format!("\ndimensionMismatch: {}", dm));
    }
    if let Some(p) = out_path {
        text.push_str(&format!("\ndiff image: {p}"));
    }
    PageOut::Text(text)
}

/// click/fill/press/wait/eval/clickxy/loadall/type 的主结果行（服务端 result
/// 字段；缺字段时不装作成功）。raw 的 result 是对象（CDP 原始 result 透传）
/// → pretty JSON 多行串；其余命令 result 恒为字符串。
fn result_line(resp: &serde_json::Value) -> String {
    match resp.get("result") {
        // 字符串结果内嵌页面元素名（click/fill 的 subject）——字段级清洗；
        // 对象/数组分支是 pretty JSON（主产物），清洗会把它变非法 JSON
        Some(serde_json::Value::String(s)) => crate::cli::output::sanitize_line(s),
        Some(v @ serde_json::Value::Object(_) | v @ serde_json::Value::Array(_)) => {
            serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
        }
        Some(other) => other.to_string(),
        None => "(响应缺少 result 字段)".to_string(),
    }
}

/// 命令期间自动应答了对话框时的提示行（仅 table 模式调用；None = 无附注）。
/// 服务端仅在成功响应且确有新对话框时附 dialogs_seen（snake_case 条目同
/// dialogs 端点）。
fn dialogs_seen_note(resp: &serde_json::Value) -> Option<String> {
    let seen = resp.get("dialogs_seen")?.as_array()?;
    if seen.is_empty() {
        return None;
    }
    let parts: Vec<String> = seen
        .iter()
        .map(|e| {
            format!(
                "{}: {}",
                e.get("type").and_then(|v| v.as_str()).unwrap_or("?"),
                // message 是页面对话框文本（页面可控），字段级清洗
                crate::cli::output::sanitize_line(&truncate(
                    e.get("message").and_then(|v| v.as_str()).unwrap_or(""),
                    60,
                ))
            )
        })
        .collect();
    Some(format!(
        "dialogs_seen: {} 个对话框已被自动应答（{}）；历史详见 page dialogs",
        seen.len(),
        parts.join(" / ")
    ))
}

/// extract 三态：quiet = 行数（--out 时路径，供 $(...) 捕获）；json = 响应
/// 原样（--out 已另落文件）；table = 摘要行 + 数据表。
fn extract_out(resp: &serde_json::Value, out: &OutputCtx, out_path: Option<&str>) -> PageOut {
    if out.quiet {
        return PageOut::Quiet(match out_path {
            Some(p) => p.to_string(),
            None => resp
                .pointer("/meta/rowCount")
                .and_then(|v| v.as_u64())
                .unwrap_or_default()
                .to_string(),
        });
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    PageOut::Text(extract_text(resp, out_path))
}

/// extract 的 table 模式输出：摘要行（脚本可 grep）+ comfy-table 数据表。
/// null 单元格渲染为 ∅（与空串区分）；单元格 60 字符截断（全量走 --out）。
fn extract_text(resp: &serde_json::Value, out_path: Option<&str>) -> String {
    let num = |p: &str| {
        resp.pointer(p)
            .and_then(|v| v.as_u64())
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into())
    };
    let mut summary = format!(
        "rows: {} · cols: {} · datasetComplete: {} · hiddenRowsOmitted: {} · truncated: {}",
        num("/meta/rowCount"),
        num("/meta/columnCount"),
        resp.pointer("/coverage/datasetComplete")
            .and_then(|v| v.as_str())
            .unwrap_or("?"),
        num("/coverage/hiddenRowsOmitted"),
        resp.pointer("/coverage/truncated")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
    );
    if let Some(p) = out_path {
        summary.push_str(&format!("\nfile: {p}"));
    }
    let headers: Vec<String> = resp
        .get("columns")
        .and_then(|v| v.as_array())
        .map(|cols| {
            cols.iter()
                .map(|c| {
                    let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                    let src = c.get("source").and_then(|v| v.as_str()).unwrap_or("");
                    if src == "generated" {
                        format!("{name}*")
                    } else {
                        name.to_string()
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    let rows: Vec<TableRow> = resp
        .get("rows")
        .and_then(|v| v.as_array())
        .map(|rs| {
            rs.iter()
                .enumerate()
                .map(|(i, r)| TableRow {
                    id: i.to_string(),
                    cells: r
                        .as_array()
                        .map(|cs| {
                            cs.iter()
                                .map(|c| match c {
                                    serde_json::Value::String(s) => truncate(s, 60),
                                    _ => "∅".to_string(), // null = 被合并覆盖/空位
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    json: r.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return summary;
    }
    format!(
        "{summary}\n{}",
        crate::cli::output::list_table_string(&headers, &rows)
    )
}

/// dialogs 表行：SEQ TYPE MESSAGE（与 JSON 字段同源；message 截断 80 列，
/// json 模式完整保留——同 console 的 TEXT 列约定）。
fn dialogs_rows(resp: &serde_json::Value) -> Vec<TableRow> {
    resp.get("entries")
        .and_then(|v| v.as_array())
        .map(|entries| {
            entries
                .iter()
                .map(|e| TableRow {
                    id: e
                        .get("sequence")
                        .and_then(|v| v.as_u64())
                        .unwrap_or_default()
                        .to_string(),
                    cells: vec![
                        e.get("sequence")
                            .and_then(|v| v.as_u64())
                            .unwrap_or_default()
                            .to_string(),
                        e.get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string(),
                        truncate(e.get("message").and_then(|v| v.as_str()).unwrap_or(""), 80),
                    ],
                    json: e.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// intercept-set 三态：quiet = 规则数；json = 响应原样；table = result 行 +
/// 规则数/patterns/mockUpstream 披露行（mock 命中会被改写到该 loopback 源，
/// 页面侧 response.url 随之变化——诚实披露）。
fn intercept_set_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    if out.quiet {
        return PageOut::Quiet(
            resp.get("rules")
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let mut text = result_line(resp);
    text.push_str(&format!(
        "\nrules: {} · patterns: {}",
        resp.get("rules").map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        resp.get("patterns").map(|v| v.to_string()).unwrap_or_else(|| "?".into())
    ));
    if let Some(u) = resp.get("mockUpstream").and_then(|v| v.as_str()) {
        text.push_str(&format!("\nmockUpstream: {u}"));
    }
    PageOut::Text(text)
}

/// intercept 规则表行：ID / URL_PATTERN(60) / ACTION / HITS / REMAINING / ACTIVE
///（remaining 为 null = 不限，渲染 `-`；防御式缺省同 dialogs_rows）。
fn intercept_rules_rows(resp: &serde_json::Value) -> Vec<TableRow> {
    resp.get("rules")
        .and_then(|v| v.as_array())
        .map(|rules| {
            rules
                .iter()
                .map(|r| {
                    let action = r
                        .pointer("/action/type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?");
                    let status = r
                        .pointer("/action/status")
                        .and_then(|v| v.as_u64())
                        .map(|s| format!(" {s}"))
                        .unwrap_or_default();
                    TableRow {
                        id: r.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        cells: vec![
                            r.get("id").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
                            truncate(
                                r.get("urlPattern").and_then(|v| v.as_str()).unwrap_or("?"),
                                60,
                            ),
                            format!("{action}{status}"),
                            r.get("hits").and_then(|v| v.as_u64()).unwrap_or_default().to_string(),
                            r.get("remaining")
                                .and_then(|v| v.as_u64())
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "-".into()),
                            r.get("active")
                                .and_then(|v| v.as_bool())
                                .map(|b| if b { "yes" } else { "no" })
                                .unwrap_or("?")
                                .to_string(),
                        ],
                        json: r.clone(),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// intercept 干预记录环行：TIME(ts) / OUTCOME / RULE / URL(60 脱敏后) / DETAIL(60)
fn intercept_journal_rows(resp: &serde_json::Value) -> Vec<TableRow> {
    resp.get("journal")
        .and_then(|v| v.as_array())
        .map(|entries| {
            entries
                .iter()
                .map(|e| TableRow {
                    id: e
                        .get("requestId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    cells: vec![
                        e.get("ts").and_then(|v| v.as_i64()).unwrap_or_default().to_string(),
                        e.get("outcome").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
                        e.get("rule").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                        truncate(e.get("url").and_then(|v| v.as_str()).unwrap_or(""), 60),
                        truncate(e.get("detail").and_then(|v| v.as_str()).unwrap_or(""), 60),
                    ],
                    json: e.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// download-wait 文本渲染：`文件名 (bytes) → 路径`；verified=false 时
/// 标注（bytes 来自事件而非实测，路径为预期值）。
fn download_wait_text(resp: &serde_json::Value) -> String {
    let name = resp.get("fileName").and_then(|v| v.as_str()).unwrap_or("?");
    let bytes = resp.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    let path = resp.get("filePath").and_then(|v| v.as_str()).unwrap_or("");
    // 文件名/路径页面可控（suggestedFilename），字段级清洗
    let mut line = format!(
        "Downloaded \"{}\" ({} bytes) → {}",
        crate::cli::output::sanitize_line(name),
        bytes,
        crate::cli::output::sanitize_line(path)
    );
    if !resp
        .get("verified")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        line.push_str("  [unverified: bytes 来自事件，路径未实测]");
    }
    line
}

/// dialogs 三态（F-J-01）：quiet = 每行 `seq\ttype\tmessage`（多行以 \n 拼接，
/// 与逐行 println 字节等价）；json = **服务端完整响应**（含 cursor/meta，修复前
/// 只输出 entries 数组而丢 cursor，`--since $(... --json | jq .cursor)` 无法闭环）；
/// table = cursor 行 + SEQ/TYPE/MESSAGE 表（空表时 comfy-table 占位）。
fn dialogs_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    let rows = dialogs_rows(resp);
    if out.quiet {
        return PageOut::Quiet(
            rows.iter()
                .map(|r| {
                    // 逐列清洗（message 列页面可控）：分隔符 \t/\n 由 join 控制，
                    // 字段内控制符被中和——整行清洗会把分隔符当内容（P1 回归）
                    r.cells
                        .iter()
                        .map(|c| crate::cli::output::sanitize_line(c))
                        .collect::<Vec<_>>()
                        .join("\t")
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let cursor = resp.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0);
    PageOut::Text(format!(
        "cursor: {cursor}（下次增量拉取：--since {cursor}）\n{}",
        crate::cli::output::list_table_string(&["SEQ", "TYPE", "MESSAGE"], &rows)
    ))
}

/// downloads 三态（F-J-01）：quiet = 每行四列 tab 拼接；json = **服务端完整响应**
///（含 capacity/targetId）；table = STATE/FILE/BYTES/MATCHED 表。
fn downloads_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    let rows = downloads_rows(resp);
    if out.quiet {
        return PageOut::Quiet(
            rows.iter()
                .map(|r| {
                    // 逐列清洗（FILE 列来自页面 suggestedFilename）
                    r.cells
                        .iter()
                        .map(|c| crate::cli::output::sanitize_line(c))
                        .collect::<Vec<_>>()
                        .join("\t")
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    PageOut::Text(crate::cli::output::list_table_string(
        &["STATE", "FILE", "BYTES", "MATCHED"],
        &rows,
    ))
}

/// downloads 记录环行：STATE/FILE/BYTES/MATCHED（防御式缺省，同 dialogs_rows）。
fn downloads_rows(resp: &serde_json::Value) -> Vec<TableRow> {
    resp.get("downloads")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .map(|e| TableRow {
                    id: e
                        .get("guid")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    cells: vec![
                        e.get("state")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string(),
                        truncate(e.get("fileName").and_then(|v| v.as_str()).unwrap_or(""), 40),
                        e.get("bytes")
                            .and_then(|v| v.as_u64())
                            .unwrap_or_default()
                            .to_string(),
                        e.get("matched")
                            .and_then(|v| v.as_bool())
                            .map(|b| if b { "yes" } else { "no" })
                            .unwrap_or("?")
                            .to_string(),
                    ],
                    json: e.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// table 列截断（按字符数，同 instance.rs 的 truncate 约定）
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// snap 渲染：元信息行在前（脚本 grep targetId/refs/generation），树体原样。
    /// refs_count 是数字字段（to_string 呈现，非 as_str）——数字与字符串两种
    /// 服务端形态都不得丟失。
    #[test]
    fn snap_text_leads_with_meta_then_tree() {
        let resp = json!({
            "instanceId": "ins_1",
            "targetId": "TAB9F",
            "text": "- button \"OK\" @e1",
            "refs_count": 2,
            "generation": 1
        });
        let text = snap_text(&resp);
        assert!(
            text.starts_with("targetId: \"TAB9F\" · refs: 2 · generation: 1"),
            "{text}"
        );
        assert!(
            !text.contains("removed:"),
            "无 removedRefs 不输出 removed 行: {text}"
        );
        assert!(
            text.contains("- button \"OK\" @e1"),
            "树体必须原样保留: {text}"
        );
    }

    /// removedRefs 非空 → meta 行后附 `removed: @e2, @e5` 行（文本模式）
    #[test]
    fn snap_text_appends_removed_line_when_refs_dropped() {
        let resp = json!({
            "instanceId": "ins_1",
            "targetId": "TAB9F",
            "text": "- button \"OK\" @e1",
            "refs_count": 1,
            "generation": 2,
            "removedRefs": ["@e2", "@e5"]
        });
        let text = snap_text(&resp);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "targetId: \"TAB9F\" · refs: 1 · generation: 2");
        assert_eq!(lines[1], "removed: @e2, @e5");
        assert_eq!(lines[2], "- button \"OK\" @e1");
    }

    /// F-E-11：cursorScan 非 ok / hints 截断必须进 meta 行（agent 非 --json 也能看到
    /// 「隐藏 input 的 label 未提升」的原因）；ok 时 meta 行形态不变（既有 grep 不受影响）
    #[test]
    fn snap_text_discloses_cursor_scan_state_only_when_not_ok() {
        let base = json!({
            "instanceId": "ins_1",
            "targetId": "TAB9F",
            "text": "- button \"OK\" @e1",
            "refs_count": 1,
            "generation": 1,
            "cursorScan": "ok"
        });
        assert_eq!(
            snap_text(&base).lines().next().unwrap(),
            "targetId: \"TAB9F\" · refs: 1 · generation: 1",
            "ok 不占 meta 行"
        );
        let mut skipped = base.clone();
        skipped["cursorScan"] = json!("skipped");
        skipped["hintsTruncated"] = json!(true);
        assert_eq!(
            snap_text(&skipped).lines().next().unwrap(),
            "targetId: \"TAB9F\" · refs: 1 · generation: 1 · cursorScan: skipped · hints: truncated"
        );
        // 老服务端无 cursorScan 字段 → 不炸、不输出
        let mut legacy = base.clone();
        legacy.as_object_mut().unwrap().remove("cursorScan");
        assert_eq!(
            snap_text(&legacy).lines().next().unwrap(),
            "targetId: \"TAB9F\" · refs: 1 · generation: 1"
        );
    }

    /// F3（真机冒烟修复）：snap 三态分流——json 模式必须是响应原样 JSON
    ///（`--json | jq` 可用），修复前 shell 无 --json 分支，输出的是元信息行 +
    /// 文本树（非合法 JSON，管道侧表现为拿不到数据）。
    #[test]
    fn snap_out_routes_three_modes() {
        let resp = json!({
            "instanceId": "ins_1",
            "targetId": "TAB9F",
            "text": "[WebArea] Home\n  @e1 [button] OK",
            "refs_count": 1,
            "generation": 1
        });
        match snap_out(
            &resp,
            &OutputCtx {
                json: true,
                quiet: false,
            },
        ) {
            PageOut::Json(v) => assert_eq!(v, resp, "json 模式 = 响应原样透传"),
            other => panic!("json 模式应走 Json 分支: {other:?}"),
        }
        match snap_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: true,
            },
        ) {
            PageOut::Quiet(line) => assert_eq!(line, "TAB9F", "quiet = targetId"),
            other => panic!("quiet 模式应输出 targetId: {other:?}"),
        }
        match snap_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: false,
            },
        ) {
            PageOut::Text(t) => assert!(
                t.starts_with("targetId: \"TAB9F\"") && t.contains("@e1 [button] OK"),
                "table = 元信息 + 树: {t}"
            ),
            other => panic!("table 模式应输出文本树: {other:?}"),
        }
    }

    /// result 型命令同补三态：json 原样（dialogs_seen 在响应体内自然携带）；
    /// table = result 行 + 附注行两行（与逐行 println 字节等价）；quiet =
    /// result 行。
    #[test]
    fn result_out_routes_json_and_merges_note() {
        let resp = json!({
            "result": "Pressed Enter",
            "dialogs_seen": [ { "type": "alert", "message": "hi" } ]
        });
        match result_out(
            &resp,
            &OutputCtx {
                json: true,
                quiet: false,
            },
        ) {
            PageOut::Json(v) => assert_eq!(v, resp, "json 模式 = 响应原样透传"),
            other => panic!("json 模式应走 Json 分支: {other:?}"),
        }
        match result_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: false,
            },
        ) {
            PageOut::Text(t) => {
                assert!(t.starts_with("Pressed Enter"), "{t}");
                assert!(t.contains("dialogs_seen: 1"), "{t}");
                assert_eq!(t.lines().count(), 2, "result + 附注两行: {t}");
            }
            other => panic!("table 模式应输出 result + 附注: {other:?}"),
        }
        match result_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: true,
            },
        ) {
            PageOut::Quiet(line) => assert_eq!(line, "Pressed Enter"),
            other => panic!("quiet 模式应输出 result 行: {other:?}"),
        }
    }

    /// result 行：正常提取；缺 result 字段时显式暴露而非空串（防契约漂移静默）。
    #[test]
    fn result_line_extracts_and_flags_missing() {
        let resp = json!({ "result": "Clicked <BUTTON> \"Save\" (native input @150,130)" });
        assert_eq!(
            result_line(&resp),
            "Clicked <BUTTON> \"Save\" (native input @150,130)"
        );
        assert_eq!(
            result_line(&json!({ "instanceId": "ins_1" })),
            "(响应缺少 result 字段)"
        );
    }

    /// extract 三态：quiet = 行数（--out 时路径）；json = 原样；
    /// table = 摘要行（含 coverage 四元组）+ 数据表（∅ 表 null、* 表生成列名）。
    #[test]
    fn extract_out_routes_three_modes_and_renders_null_distinctly() {
        let resp = json!({
            "columns": [
                { "name": "姓名", "source": "header" },
                { "name": "col_2", "source": "generated" },
            ],
            "rows": [
                [ "张三", null ],
                [ "", "备注" ],
            ],
            "coverage": {
                "datasetComplete": "incomplete",
                "hiddenRowsOmitted": 2,
                "truncated": false,
            },
            "meta": { "rowCount": 2, "columnCount": 2 },
        });
        match extract_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: true,
            },
            None,
        ) {
            PageOut::Quiet(n) => assert_eq!(n, "2", "quiet = 行数"),
            other => panic!("quiet 应输出行数: {other:?}"),
        }
        match extract_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: true,
            },
            Some("t.json"),
        ) {
            PageOut::Quiet(p) => assert_eq!(p, "t.json", "--out + quiet = 路径"),
            other => panic!("quiet 应输出路径: {other:?}"),
        }
        match extract_out(
            &resp,
            &OutputCtx {
                json: true,
                quiet: false,
            },
            None,
        ) {
            PageOut::Json(v) => assert_eq!(v, resp),
            other => panic!("json 模式 = 响应原样: {other:?}"),
        }
        match extract_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: false,
            },
            None,
        ) {
            PageOut::Text(t) => {
                assert!(
                    t.starts_with("rows: 2 · cols: 2 · datasetComplete: incomplete · hiddenRowsOmitted: 2 · truncated: false"),
                    "{t}"
                );
                assert!(t.contains("∅"), "null 单元格渲染为 ∅: {t}");
                assert!(t.contains("col_2*"), "生成列名带 * 标记: {t}");
                assert!(t.contains("张三"), "{t}");
            }
            other => panic!("table 模式应输出摘要+表: {other:?}"),
        }
    }

    /// dialogs_seen：条目拼装 + 截断；无字段 / 空数组 → None（table 模式不输出）。
    #[test]
    fn dialogs_seen_note_formats_entries() {
        let resp = json!({
            "result": "Pressed Enter",
            "dialogs_seen": [
                { "type": "prompt", "message": "你的名字？" },
                { "type": "alert", "message": "a very long message that should be truncated at sixty characters indeed" }
            ]
        });
        let note = dialogs_seen_note(&resp).expect("应生成提示");
        assert!(
            note.starts_with("dialogs_seen: 2 个对话框已被自动应答"),
            "{note}"
        );
        assert!(note.contains("prompt: 你的名字？"), "{note}");
        assert!(note.contains("…"), "超长 message 截断: {note}");

        assert!(dialogs_seen_note(&json!({ "result": "ok" })).is_none());
        assert!(dialogs_seen_note(&json!({ "dialogs_seen": [] })).is_none());
    }

    /// dialogs 行：SEQ/TYPE/MESSAGE 三列同源，长 message 截断，json 原样。
    #[test]
    fn dialogs_rows_map_entries_to_table() {
        let resp = json!({
            "cursor": 2,
            "entries": [
                { "tab_id": "T1", "type": "alert", "message": "m1", "handled": "accepted", "sequence": 1 },
                { "tab_id": "T1", "type": "prompt", "message": "很长的消息".repeat(30), "sequence": 2 }
            ]
        });
        let rows = dialogs_rows(&resp);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cells, vec!["1", "alert", "m1"]);
        assert_eq!(rows[0].id, "1");
        assert!(
            rows[1].cells[2].ends_with('…'),
            "长消息截断: {}",
            rows[1].cells[2]
        );
        assert_eq!(rows[0].json["type"], "alert", "行 json 原样保留");

        assert!(dialogs_rows(&json!({ "cursor": 0, "entries": [] })).is_empty());
        assert!(
            dialogs_rows(&json!({})).is_empty(),
            "缺 entries 键防御为空表"
        );
    }

    /// F-J-01：dialogs/downloads 的 --json 必须是服务端完整响应（含 cursor/capacity），
    /// 不能只输出 entries 数组；quiet 仍逐行；table 仍带 cursor 行。
    #[test]
    fn dialogs_out_and_downloads_out_json_keeps_top_level_keys() {
        let json_mode = OutputCtx {
            json: true,
            quiet: false,
        };
        let table_mode = OutputCtx {
            json: false,
            quiet: false,
        };
        let quiet_mode = OutputCtx {
            json: false,
            quiet: true,
        };

        let dialogs = json!({
            "instanceId": "ins_x",
            "targetId": "TAB9F",
            "cursor": 2,
            "entries": [
                { "tab_id": "TAB9F", "type": "prompt", "message": "名字？", "sequence": 1 },
                { "tab_id": "TAB9F", "type": "alert", "message": "m2", "sequence": 2 }
            ],
            "meta": { "since": "1", "tab": "TAB9F" }
        });
        match dialogs_out(&dialogs, &json_mode) {
            PageOut::Json(v) => {
                assert_eq!(v, dialogs, "json = 服务端完整响应");
                assert_eq!(v["cursor"], 2, "cursor 不得丢失");
                assert!(v["meta"].is_object(), "meta 不得丢失");
                assert_eq!(v["entries"].as_array().unwrap().len(), 2);
            }
            other => panic!("{other:?}"),
        }
        match dialogs_out(&dialogs, &quiet_mode) {
            PageOut::Quiet(lines) => assert_eq!(lines, "1\tprompt\t名字？\n2\talert\tm2"),
            other => panic!("{other:?}"),
        }
        match dialogs_out(&dialogs, &table_mode) {
            PageOut::Text(t) => {
                assert!(
                    t.starts_with("cursor: 2（下次增量拉取：--since 2）\n"),
                    "{t}"
                );
                assert!(t.contains("MESSAGE"), "{t}");
            }
            other => panic!("{other:?}"),
        }

        let downloads = json!({
            "downloads": [
                { "guid": "g-1", "state": "completed", "fileName": "hello.txt", "bytes": 1024, "matched": true }
            ],
            "capacity": 20,
            "instanceId": "ins_x",
            "targetId": "TAB9F"
        });
        match downloads_out(&downloads, &json_mode) {
            PageOut::Json(v) => {
                assert_eq!(v, downloads);
                assert_eq!(v["capacity"], 20, "capacity 不得丢失");
                assert_eq!(v["targetId"], "TAB9F", "targetId 不得丢失");
            }
            other => panic!("{other:?}"),
        }
        match downloads_out(&downloads, &quiet_mode) {
            PageOut::Quiet(lines) => assert_eq!(lines, "completed\thello.txt\t1024\tyes"),
            other => panic!("{other:?}"),
        }
        match downloads_out(&downloads, &table_mode) {
            PageOut::Text(t) => assert!(t.contains("MATCHED") && t.contains("hello.txt"), "{t}"),
            other => panic!("{other:?}"),
        }
        // 空环：quiet 静默（空串），table 为 (empty) 占位
        let empty = json!({ "downloads": [], "capacity": 20 });
        assert!(matches!(
            downloads_out(&empty, &quiet_mode),
            PageOut::Quiet(s) if s.is_empty()
        ));
        assert!(matches!(
            downloads_out(&empty, &table_mode),
            PageOut::Text(s) if s == "(empty)"
        ));
    }

    /// html 三态：text/quiet = html 字段原样（不加元信息行——html 本身就是
    /// 输出物，$(...) 捕获不受污染）；json = 响应原样。
    #[test]
    fn html_out_routes_three_modes_pure_payload() {
        let payload = "<!DOCTYPE html><html><body>hi</body></html>";
        let resp = json!({
            "instanceId": "ins_1",
            "targetId": "TAB9F",
            "html": payload,
            "dialogs_seen": [ { "type": "alert", "message": "x" } ]
        });
        match html_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: false,
            },
        ) {
            PageOut::Text(t) => assert_eq!(t, payload, "table 模式 = html 原样，无任何前缀行"),
            other => panic!("table 模式应输出 html 原样: {other:?}"),
        }
        match html_out(
            &resp,
            &OutputCtx {
                json: false,
                quiet: true,
            },
        ) {
            PageOut::Quiet(line) => assert_eq!(line, payload),
            other => panic!("quiet 模式应输出 html 原样: {other:?}"),
        }
        match html_out(
            &resp,
            &OutputCtx {
                json: true,
                quiet: false,
            },
        ) {
            PageOut::Json(v) => {
                assert_eq!(v, resp, "json 模式 = 响应原样（dialogs_seen 在此可见）")
            }
            other => panic!("json 模式应原样透传: {other:?}"),
        }
        // 缺 html 字段防御：空串而非装作成功
        match html_out(
            &json!({ "instanceId": "ins_1" }),
            &OutputCtx {
                json: false,
                quiet: false,
            },
        ) {
            PageOut::Text(t) => assert_eq!(t, ""),
            other => panic!("缺字段防御路径: {other:?}"),
        }
    }

    /// --viewport 解析：x/X 分隔均可；非 WxH / 非正整数 → 本地参数错（exit 2）
    /// 而非等服务端 400——格式错误在 CLI 层就拦住。
    #[test]
    fn parse_viewport_accepts_wxh_forms() {
        assert_eq!(parse_viewport("390x844").unwrap(), (390, 844));
        assert_eq!(parse_viewport("1920X1080").unwrap(), (1920, 1080));
        for bad in ["390", "ax844", "390x", "0x844", "390x-1", "390*844"] {
            assert!(parse_viewport(bad).is_err(), "应拒绝 {bad}");
        }
    }

    /// base64 + 魔数校验：合法 png/pdf 通过；魔数不符 → 协议错（exit 1，
    /// 不写坏文件）；非法 base64 → 本地错。魔数区分是 pdf 与 png 共用一条
    /// 解码路径的全部差异。
    #[test]
    fn decode_base64_checks_magic_per_format() {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let png = decode_base64(&b64(PNG_MAGIC), PNG_MAGIC, "截图").unwrap();
        assert_eq!(png, PNG_MAGIC);
        let pdf = decode_base64(&b64(b"%PDF-1.7 rest"), PDF_MAGIC, "PDF").unwrap();
        assert!(pdf.starts_with(b"%PDF-1.7"));
        assert!(decode_base64(&b64(b"%PDF-not-png"), PNG_MAGIC, "截图").is_err());
        assert!(decode_base64("!!not-base64!!", PNG_MAGIC, "截图").is_err());
    }

    /// intercept 渲染：set 的 quiet = 规则数、table = result + rules/patterns +
    /// mockUpstream；get 的规则表列（remaining null → `-`）与 journal 截断。
    #[test]
    fn intercept_out_and_rows_render_three_modes() {
        let set_resp = json!({
            "result": "intercept active", "rules": 2, "patterns": 3,
            "mockUpstream": "http://127.0.0.1:40000"
        });
        let quiet = OutputCtx {
            json: false,
            quiet: true,
        };
        let table = OutputCtx {
            json: false,
            quiet: false,
        };
        match intercept_set_out(&set_resp, &quiet) {
            PageOut::Quiet(line) => assert_eq!(line, "2"),
            other => panic!("{other:?}"),
        }
        match intercept_set_out(&set_resp, &table) {
            PageOut::Text(t) => {
                assert!(t.contains("rules: 2 · patterns: 3"), "{t}");
                assert!(t.contains("mockUpstream: http://127.0.0.1:40000"), "{t}");
            }
            other => panic!("{other:?}"),
        }
        let get_resp = json!({
            "rules": [
                { "id": "r1", "urlPattern": "https://api.foo.com/v1/*", "action": {"type":"mock","status":200},
                  "times": 1, "hits": 1, "remaining": 0, "active": false },
                { "id": "r2", "urlPattern": "*://*.foo.com/*", "action": {"type":"block"},
                  "times": 0, "hits": 3, "remaining": null, "active": true }
            ],
            "journal": [
                { "requestId": "req-1", "url": "https://a.com/x", "rule": "r1", "outcome": "mocked", "detail": "", "ts": 1 }
            ],
            "liveSince": 123
        });
        let rows = intercept_rules_rows(&get_resp);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cells, vec!["r1", "https://api.foo.com/v1/*", "mock 200", "1", "0", "no"]);
        assert_eq!(rows[1].cells[3..], vec!["3", "-", "yes"], "remaining null → -");
        let journal = intercept_journal_rows(&get_resp);
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].cells[1], "mocked");
        assert_eq!(journal[0].cells[3], "https://a.com/x");
    }

    /// F-G-13：profiler stop 的 warning/lagged 残缺披露在 table 模式追加行；
    /// 两者皆无时不追加（不占输出）。
    #[test]
    fn incomplete_note_appends_warning_and_lagged_only_when_present() {
        assert_eq!(incomplete_note(&json!({ "eventCount": 3 })), "");
        let n = incomplete_note(&json!({ "warning": "Events exceeded 500000 limit", "lagged": 12 }));
        assert!(n.contains("warning: Events exceeded 500000"), "{n}");
        assert!(n.contains("lagged: 12"), "{n}");
    }

    /// F-G-15：quiet 模式缺 path → Protocol（exit 1，不把文案打进 stdout）；
    /// 有 path 原样返回。
    #[test]
    fn require_path_returns_protocol_error_when_missing() {
        assert_eq!(require_path(&json!({ "path": "/tmp/t.json" }), "x").unwrap(), "/tmp/t.json");
        match require_path(&json!({ "result": "x" }), "profiler stop") {
            Err(CliError::Protocol(m)) => assert!(m.contains("profiler stop"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    /// F-J-05：download-wait 的 --timeout-ms 本地校验：None / 阈值内放行；
    /// > 590_000 → Local exit 2（不建连），文案含「10 分钟兜底」指引。
    #[test]
    fn check_download_wait_timeout_rejects_over_ceiling() {
        assert!(check_download_wait_timeout(None).is_ok());
        assert!(check_download_wait_timeout(Some(0)).is_ok());
        assert!(check_download_wait_timeout(Some(30_000)).is_ok());
        assert!(check_download_wait_timeout(Some(590_000)).is_ok(), "阈值本身放行");
        let err = check_download_wait_timeout(Some(590_001)).unwrap_err();
        assert!(matches!(err, CliError::Local(_)), "{err:?}");
        assert!(err.to_string().contains("10 分钟"), "{err}");
        assert!(err.to_string().contains("590001"), "文案回显原值: {err}");
        let err = check_download_wait_timeout(Some(700_000)).unwrap_err();
        assert!(matches!(err, CliError::Local(_)), "{err:?}");
    }

    /// F-G-10：服务端落盘路径归一——绝对路径原样；相对路径 → cwd 拼接；
    /// 父目录不存在 → 本地错（exit 2）且提示含远程接入指引。
    #[test]
    fn resolve_server_out_path_normalizes_relative_and_rejects_missing_parent() {
        assert_eq!(
            resolve_server_out_path("/tmp/abs.webm", "FILE").unwrap(),
            "/tmp/abs.webm"
        );
        let cwd = std::env::current_dir().unwrap();
        let rel = resolve_server_out_path("rel-out.webm", "FILE").unwrap();
        assert_eq!(rel, cwd.join("rel-out.webm").to_string_lossy());
        let err = resolve_server_out_path("no-such-dir-xyz/out.webm", "FILE").unwrap_err();
        assert!(matches!(err, CliError::Local(_)));
        assert!(err.to_string().contains("远程接入"), "{err}");
    }

    /// `--rules` 入参：非法 JSON / 非数组 → 本地错（exit 2）；合法数组原样。
    #[test]
    fn read_json_arg_validates_array_shape() {
        assert_eq!(read_json_arg("[]").unwrap(), "[]");
        assert!(read_json_arg("{}").is_err(), "非数组拒绝");
        assert!(read_json_arg("not json").is_err(), "非法 JSON 拒绝");
    }
}
