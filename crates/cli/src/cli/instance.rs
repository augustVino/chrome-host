//! instance 命令组 —— 实例全生命周期
//! （list/get/status/create/start/stop/restart/open/tabs/navigate/focus/cdp/delete）。
//!
//! 固定 handler 结构与 cli/env.rs 一致：构造 [`OutputCtx`] → 调 [`AgentClient`] → 渲染，
//! 三步之外无他物；HTTP 细节止于 client.rs（铁律见其模块注释）。本组特有的本地编排：
//! - `open`/`navigate` 共享的 URL 协议前缀校验（[`validate_url`]）：本地拦截最高频
//!   输入错误，请求绝不发出；
//! - `delete` 的 409 `INSTANCE_ALREADY_RUNNING` 编排：先 stop 再删。

use std::io::IsTerminal;

use clap::Subcommand;

use super::confirm_or_yes;
use super::output::{OutputCtx, PageOut, TableRow, print_out};
use super::GlobalArgs;
use crate::client::AgentClient;
use crate::error::CliError;
use crate::model::{
    CdpEndpoint, CdpSessionView, CdpTarget, ExtensionType, Instance, InstanceExtensionsView,
    InstanceStatus, InstanceStatusView, InstanceView, ProxySetApplied,
};

/// instance 子命令树。
#[derive(Debug, Subcommand)]
pub enum InstanceCommands {
    /// 列出实例（缺省全量；--env 只看指定环境）
    #[command(about = "列出实例（缺省全量；--env 只看指定环境）")]
    List {
        /// 只列出该环境的实例
        #[arg(long, value_name = "ENV_ID")]
        env: Option<String>,
    },

    /// 查看实例详情
    #[command(about = "查看实例详情")]
    Get {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 查看实例状态（轻量轮询视图；全量详情含 profileDir 用 get）
    #[command(about = "查看实例状态（轻量轮询视图；全量详情含 profileDir 用 get）")]
    Status {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 常驻订阅的 console 环（进程内态重启即清）
    #[command(
        about = "console 环形缓冲（500 条）：--level 过滤、--tab 按标签页过滤、--limit 尾部 N 条"
    )]
    Console {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 级别过滤：error/warning/info/debug/log
        #[arg(long)]
        level: Option<String>,
        /// 按标签页过滤（tab id，由 tabs 命令获得）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
        /// 尾部条数（缺省 100）
        #[arg(long)]
        limit: Option<usize>,
    },

    /// 常驻订阅的请求环（进程内态重启即清）
    #[command(
        about = "请求环形缓冲（1000 条）：--failed-only 只看失败/HTTP≥400、--tab 按标签页过滤"
    )]
    Network {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 只看失败请求或 HTTP ≥400
        #[arg(long = "failed-only")]
        failed_only: bool,
        /// 按标签页过滤（tab id，由 tabs 命令获得）
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
        /// 尾部条数（缺省 100）
        #[arg(long)]
        limit: Option<usize>,
    },

    /// 当前页面 png 截图（复用常驻诊断连接）
    #[command(about = "当前页面 png 截图：--out 写文件（缺省 <实例id>.png），quiet 输出路径")]
    Screenshot {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 输出文件路径
        #[arg(long = "out")]
        out: Option<String>,
    },

    /// 请求环生成 HAR 1.2 文档
    #[command(about = "生成 HAR 1.2：--out 写文件（缺省 <实例id>.har），quiet 输出路径")]
    Har {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 输出文件路径
        #[arg(long = "out")]
        out: Option<String>,
    },

    /// 页面 Performance 指标（LCP/FCP 等，整数 ms；接替 page-diagnostics）
    #[command(
        about = "Performance 指标水位（FCP/LCP/DomContentLoaded/Load 等，ms），按标签页分组；--tab 只看指定页"
    )]
    Metrics {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 只看指定标签页（tab id，由 tabs 命令获得）；缺省全部页面分组输出
        #[arg(long, value_name = "TAB_ID")]
        tab: Option<String>,
    },

    /// 读网络请求的响应体（脱敏后，分页）
    #[command(
        about = "读网络请求响应体（bodyState available/partial 才可读；--offset/--limit 为 UTF-16 单位）"
    )]
    NetworkBody {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 请求 id（network 命令的 REQUESTID 列）
        request_id: String,
        /// 窗口起点（UTF-16 code unit；缺省 0）
        #[arg(long)]
        offset: Option<usize>,
        /// 窗口长度（UTF-16 code unit；缺省 8192，上限 65536）
        #[arg(long)]
        limit: Option<usize>,
    },

    /// 代理归因观测（hosts 命中统计 + 请求日志尾部）
    #[command(
        about = "代理归因观测：hosts 命中统计 + 请求日志尾部（kind/method/host/url/status/durationMs/upstream）；未运行时回读落盘日志；--limit 默认 200；--kind 按类别过滤"
    )]
    ProxyStats {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 日志尾部条数（缺省 200，有效范围 1–1000，超出被钳制）
        #[arg(long)]
        limit: Option<usize>,
        /// 按 kind 过滤（逗号分隔：hosts,local-map,remote-map,upstream,direct,error）；不本地校验，非法值服务端 400
        #[arg(long, value_name = "KINDS")]
        kind: Option<String>,
    },

    /// 清空实例代理日志（内存环 + 落盘文件）
    #[command(about = "清空实例代理日志（内存环 + 落盘 JSONL 文件）")]
    ProxyLogs {
        #[command(subcommand)]
        action: ProxyLogsCommands,
    },

    /// 创建实例（创建即启动；需拉起本机 Google Chrome，稍慢属正常，无下载）
    #[command(about = "创建实例（创建即启动；需拉起本机 Google Chrome，稍慢属正常，无下载）")]
    Create {
        /// 环境 id
        env_id: String,
        /// 可选实例名（1-64 字符；同环境唯一，重名 → 409 exit 5）
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
    },

    /// 启动实例
    #[command(about = "启动实例")]
    Start {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 停止实例
    #[command(about = "停止实例")]
    Stop {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 重启实例
    #[command(about = "重启实例")]
    Restart {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 在实例中打开 URL（仅支持 http/https）
    #[command(about = "在实例中打开 URL（仅支持 http/https）")]
    Open {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 目标 URL（必须以 http:// 或 https:// 开头）
        url: String,
    },

    /// 列出实例当前标签页
    #[command(about = "列出实例当前标签页")]
    Tabs {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 将指定标签页导航到新 URL（仅支持 http/https）
    #[command(about = "将指定标签页导航到新 URL（仅支持 http/https）")]
    Navigate {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 目标标签页 id（由 tabs 获得）
        tab_id: String,
        /// 目标 URL（必须以 http:// 或 https:// 开头）
        url: String,
    },

    /// 聚焦实例窗口
    #[command(about = "聚焦实例窗口")]
    Focus {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 查看实例 CDP 端点
    #[command(about = "查看实例 CDP 端点")]
    Cdp {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 发放 CDP 会话（远程/代理访问用，30 分钟有效）；--quiet 输出完整代理 URL
    #[command(about = "发放 CDP 会话（远程/代理访问用，30 分钟有效）；--quiet 输出完整代理 URL")]
    CdpSession {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
    },

    /// 删除实例（同时删除其 profile 数据；运行中实例会先停止）
    #[command(about = "删除实例（同时删除其 profile 数据；运行中实例会先停止）")]
    Delete {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 跳过确认（非交互环境必需）
        #[arg(long)]
        yes: bool,
    },

    /// 设置实例覆盖色（g1..g8；auto = 继承环境身份色；下次启动/重启生效）
    #[command(
        about = "设置实例覆盖色：--color <g1..g8|auto>（auto = 清空覆盖、继承环境身份色；下次启动/重启生效）"
    )]
    SetColor {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 覆盖色 g1..g8，或 auto（继承环境身份色；其它值透传服务端校验，非法 → exit 7）
        #[arg(long, value_name = "COLOR")]
        color: String,
    },

    /// 绑定 / 解绑实例的代理套组（带代理的运行中实例立即全部热更新；未经代理的 https 立即生效、
    /// http 需 restart；未运行下次启动生效）
    #[command(
        about = "绑定/解绑实例的代理套组：`instance proxy-set <ID|NAME> <SET_ID|none>`；none = 解绑。带代理的运行中实例立即热更新（新连接生效，在途连接不重连）；运行中但未经代理的实例 HTTPS 映射立即生效、明文 HTTP 映射与套组上游需 instance restart（文本模式输出 proxySetApplied 行提示）；未运行下次 start 生效"
    )]
    ProxySet {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 代理套组 id（ps_ 前缀）或 none（解绑）
        #[arg(value_name = "SET_ID|none")]
        set: String,
    },

    /// 读写实例级扩展选择（system 扩展恒加载；user 扩展按实例选择，下一次 start/restart 生效）
    #[command(
        about = "读写实例级扩展选择：`instance extensions <ID|NAME>` 读；`instance extensions set <ID|NAME> (--extension-id EXT_ID... | --reset | --none)` 写",
        args_conflicts_with_subcommands = true
    )]
    Extensions {
        #[command(subcommand)]
        cmd: Option<InstanceExtensionsCommands>,
        #[command(flatten)]
        read: InstanceExtensionsReadArgs,
    },
}

/// `instance extensions <ID|NAME>` 的读参数（与 set 子命令互斥：写了 id 即读模式，
/// 写了 `set` 即写模式，二者不可混用）。
#[derive(Debug, clap::Args)]
pub struct InstanceExtensionsReadArgs {
    /// 实例 id 或 name（name 全局唯一命中时自动解析）
    id: Option<String>,
}

/// `instance extensions set` 子命令。
#[derive(Debug, Subcommand)]
pub enum InstanceExtensionsCommands {
    /// 设置实例级扩展选择（--extension-id 可重复；--reset/--none/--extension-id 互斥且至少一个）
    #[command(
        about = "设置实例级扩展选择：--extension-id <EXT_ID> 可重复；--reset 重置未配置；--none 明确不装用户扩展（三选一互斥）"
    )]
    Set {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 选中的用户扩展 id（可重复；服务端去重保序）
        #[arg(long = "extension-id", value_name = "EXT_ID")]
        extension_ids: Vec<String>,
        /// 重置为未配置（沿用库默认启用的用户扩展）
        #[arg(long)]
        reset: bool,
        /// 明确不装任何用户扩展
        #[arg(long)]
        none: bool,
    },
}

/// `instance proxy-logs` 子命令树
#[derive(Debug, Subcommand)]
pub enum ProxyLogsCommands {
    /// 清空指定实例的代理日志
    #[command(about = "清空指定实例的代理日志（内存环 + 落盘文件）；非交互环境需 --yes")]
    Clear {
        /// 实例 id 或 name（name 全局唯一命中时自动解析）
        id: String,
        /// 跳过确认（非交互环境必需）
        #[arg(long)]
        yes: bool,
    },
}

/// instance 组分发入口（main.rs dispatch 的唯一调用点）。
pub fn run(
    cmd: &InstanceCommands,
    globals: &GlobalArgs,
    client: &AgentClient,
) -> Result<(), CliError> {
    match cmd {
        InstanceCommands::List { env } => list(globals, client, env.as_deref()),
        InstanceCommands::Get { id } => get(globals, client, id),
        InstanceCommands::Status { id } => status(globals, client, id),
        InstanceCommands::Console {
            id,
            level,
            tab,
            limit,
        } => console(
            globals,
            client,
            id,
            level.as_deref(),
            tab.as_deref(),
            *limit,
        ),
        InstanceCommands::Network {
            id,
            failed_only,
            tab,
            limit,
        } => network(globals, client, id, *failed_only, tab.as_deref(), *limit),
        InstanceCommands::Screenshot { id, out } => screenshot(globals, client, id, out.as_deref()),
        InstanceCommands::Har { id, out } => har(globals, client, id, out.as_deref()),
        InstanceCommands::Metrics { id, tab } => metrics(globals, client, id, tab.as_deref()),
        InstanceCommands::NetworkBody {
            id,
            request_id,
            offset,
            limit,
        } => network_body(globals, client, id, request_id, *offset, *limit),
        InstanceCommands::ProxyStats { id, limit, kind } => {
            proxy_stats(globals, client, id, *limit, kind.as_deref())
        }
        InstanceCommands::ProxyLogs { action } => match action {
            ProxyLogsCommands::Clear { id, yes } => proxy_logs_clear(globals, client, id, *yes),
        },
        InstanceCommands::Create { env_id, name } => create(globals, client, env_id, name.as_deref()),
        InstanceCommands::Start { id } => start(globals, client, id),
        InstanceCommands::Stop { id } => stop(globals, client, id),
        InstanceCommands::Restart { id } => restart(globals, client, id),
        InstanceCommands::Open { id, url } => open(globals, client, id, url),
        InstanceCommands::Tabs { id } => tabs(globals, client, id),
        InstanceCommands::Navigate { id, tab_id, url } => {
            navigate(globals, client, id, tab_id, url)
        }
        InstanceCommands::Focus { id } => focus(globals, client, id),
        InstanceCommands::Cdp { id } => cdp(globals, client, id),
        InstanceCommands::CdpSession { id } => cdp_session(globals, client, id),
        InstanceCommands::Delete { id, yes } => delete(globals, client, id, *yes),
        InstanceCommands::SetColor { id, color } => set_color(globals, client, id, color),
        InstanceCommands::ProxySet { id, set } => proxy_set(globals, client, id, set),
        InstanceCommands::Extensions { cmd, read } => extensions(globals, client, cmd.as_ref(), read.id.as_deref()),
    }
}

/// `--color <g1..g8|auto>` → REST body 值（纯函数）：`auto` 映射 `None`（显式清空覆盖
/// 回继承环境色）；其它值原样透传，由服务端 g1..g8 白名单校验（非法 → 400 exit 7）。
fn color_arg_to_api(raw: &str) -> Option<&str> {
    if raw.trim() == "auto" {
        None
    } else {
        Some(raw)
    }
}

/// `instance set-color <ID|NAME> --color <g1..g8|auto>`：写实例覆盖色。
/// quiet 输出实例 id；table/json 输出更新后的完整 Instance（与 start/stop 同形状）。
fn set_color(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    color: &str,
) -> Result<(), CliError> {
    let id = resolve_instance_ref(client, id)?;
    let instance = client.instance_set_color(&id, color_arg_to_api(color))?;
    render_mutated(globals, instance)
}

/// `instance proxy-set <ID|NAME> <SET_ID|none>`：`none` → body `{"proxySetId":null}`（解绑）；
/// 其它值原样透传（存在性由服务端校验，不存在 → 404 exit 3）。响应 `{instance, proxySetApplied}`：
/// quiet 输出实例 id；table = Instance kv 行（与 set-color 同形状）+ 一行生效状态——
/// https-only / needs-restart 必须点名，否则 agent/用户会把运行中但未经代理的实例当成已热更新；
/// json 原样回写
fn proxy_set(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    set: &str,
) -> Result<(), CliError> {
    let id = resolve_instance_ref(client, id)?;
    let set_id = proxy_set_arg_to_api(set);
    let binding = client.instance_set_proxy_set(&id, set_id)?;
    if !globals.json {
        // quiet 只出 id（单行契约）；table 出 kv 行后再补生效状态行
        render_mutated(globals, binding.instance.clone())?;
        if !globals.quiet {
            OutputCtx::from(globals).render_text(proxy_set_applied_line(binding.proxy_set_applied).to_string());
        }
        return Ok(());
    }
    OutputCtx::from(globals).render_kv(
        &[],
        serde_json::to_value(&binding).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// 生效状态行（纯函数）：四态各给一句可执行的话；键名与 `--json` 字段一致，便于 grep
fn proxy_set_applied_line(applied: ProxySetApplied) -> &'static str {
    match applied {
        ProxySetApplied::Applied => "proxySetApplied: applied（运行中实例已热更新，新连接生效，在途连接不重连）",
        ProxySetApplied::HttpsOnly => {
            "proxySetApplied: https-only（HTTPS 映射已生效；实例运行中但未经代理，明文 HTTP 映射与套组上游需重启后生效：执行 instance restart）"
        }
        ProxySetApplied::NeedsRestart => {
            "proxySetApplied: needs-restart（需重启后生效：实例运行中但未经代理，执行 instance restart）"
        }
        ProxySetApplied::NotRunning => "proxySetApplied: not-running（实例未运行，下次 start 生效）",
    }
}

/// `<SET_ID|none>` → REST body 值（纯函数）：`none`（大小写不敏感）→ None（解绑）；
/// 空串拒绝（与 REST 的「空串 → 400」一致，不把拼写错误归一成解绑）；其它原样
fn proxy_set_arg_to_api(raw: &str) -> Option<&str> {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(t)
    }
}

/// `instance extensions` 分发：有 set 子命令走写路径，否则读路径要求位置 id。
fn extensions(
    globals: &GlobalArgs,
    client: &AgentClient,
    cmd: Option<&InstanceExtensionsCommands>,
    read_id: Option<&str>,
) -> Result<(), CliError> {
    match cmd {
        Some(InstanceExtensionsCommands::Set {
            id,
            extension_ids,
            reset,
            none,
        }) => set_extensions(globals, client, id, *reset, *none, extension_ids),
        None => {
            let id = read_id.ok_or_else(|| {
                CliError::Local(
                    "缺少实例 id（读用 `instance extensions <ID|NAME>`，写用 `instance extensions set <ID|NAME> ...`）".into(),
                )
            })?;
            show_extensions(globals, client, id)
        }
    }
}

/// `--reset` / `--none` / `--extension-id` 互斥且至少一个（纯函数，便于单测）：
/// - `--reset` → `Ok(None)`（重置为未配置 = 沿用库默认启用的用户扩展）；
/// - `--none` → `Ok(Some(vec![]))`（明确不装任何用户扩展）；
/// - `--extension-id ...` → `Ok(Some(ids))`（子集，服务端校验存在性并去重保序）。
fn extensions_selection_from_flags(
    reset: bool,
    none: bool,
    extension_ids: &[String],
) -> Result<Option<Vec<String>>, CliError> {
    let modes = usize::from(reset) + usize::from(none) + usize::from(!extension_ids.is_empty());
    if modes > 1 {
        return Err(CliError::Local(
            "--reset / --none / --extension-id 不能混用（三选一）".into(),
        ));
    }
    if modes == 0 {
        return Err(CliError::Local(
            "需要指定 --extension-id <EXT_ID>（可重复）、--reset 或 --none 之一".into(),
        ));
    }
    if reset {
        Ok(None)
    } else if none {
        Ok(Some(Vec::new()))
    } else {
        Ok(Some(extension_ids.to_vec()))
    }
}

/// `instance extensions <ID|NAME>`：table/json/quiet 三态渲染。
fn show_extensions(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let view = client.instance_extensions(&id)?;
    print_out(&out, extensions_out(&view, &out));
    Ok(())
}

/// `instance extensions set <ID|NAME> ...`：本地互斥校验先于网络请求（exit 2）。
fn set_extensions(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    reset: bool,
    none: bool,
    extension_ids: &[String],
) -> Result<(), CliError> {
    let selection = extensions_selection_from_flags(reset, none, extension_ids)?;
    let id = resolve_instance_ref(client, id)?;
    let view = client.instance_set_extensions(&id, selection.as_deref())?;
    let out = OutputCtx::from(globals);
    if out.quiet {
        out.print_id(&view.instance_id);
        return Ok(());
    }
    print_out(&out, extensions_out(&view, &out));
    Ok(())
}

fn bool_cell(value: bool) -> String {
    if value { "yes".into() } else { "no".into() }
}

fn extension_type_label(ty: ExtensionType) -> String {
    match ty {
        ExtensionType::System => "system".into(),
        ExtensionType::User => "user".into(),
        ExtensionType::Unknown => "unknown".into(),
    }
}

/// 三态纯函数：quiet = 配置的 extensionIds 每行一个（未配置输出 `all`，`[]` 无输出）；
/// json = 服务端响应原样；table = 配置状态行 + 扩展表（ID/NAME/TYPE/VERSION/
/// ENABLED/SELECTED/LOCKED）。pub(crate)：契约测试 crate 经 #[path] 挂载本模块后
/// 对 fixture 数据断言三态内容（同 `resolve_instance_ref` 的先例）。
pub(crate) fn extensions_out(view: &InstanceExtensionsView, out: &OutputCtx) -> PageOut {
    if out.quiet {
        return PageOut::Quiet(match &view.extension_ids {
            None => "all".to_string(),
            Some(ids) => ids.join("\n"),
        });
    }
    if out.json {
        return PageOut::Json(
            serde_json::to_value(view).expect("纯数据 DTO 的序列化不会失败"),
        );
    }
    let state_line = match &view.extension_ids {
        None => "configured: false（沿用库默认启用的用户扩展）".to_string(),
        Some(ids) => format!(
            "configured: true；extensionIds: {}",
            if ids.is_empty() {
                "[]".to_string()
            } else {
                ids.join(", ")
            }
        ),
    };
    let rows: Vec<TableRow> = view
        .extensions
        .iter()
        .map(|e| TableRow {
            id: e.id.clone(),
            cells: vec![
                e.id.clone(),
                e.name.clone(),
                extension_type_label(e.extension_type),
                e.version.clone().unwrap_or_else(|| "-".into()),
                bool_cell(e.enabled),
                bool_cell(e.selected),
                bool_cell(e.locked),
            ],
            json: serde_json::to_value(e).expect("纯数据 DTO 的序列化不会失败"),
        })
        .collect();
    let table = super::output::list_table_string(
        &["ID", "NAME", "TYPE", "VERSION", "ENABLED", "SELECTED", "LOCKED"],
        &rows,
    );
    PageOut::Text(format!("{state_line}\n{table}"))
}

/// 实例引用解析：ID 直达 / name 匹配（CLI 层解析，API 路径参数恒为 id）。
/// - `ins_` 前缀 → 视为 id 原样使用（零额外请求；实例 id 恒为 ins_ 前缀，
///   name 撞前缀时 id 优先）；
/// - 其余 → GET /api/v1/instances 全量列表按 name 精确匹配（服务端唯一性
///   是环境级的，全局匹配唯一即可安全解析）：唯一命中 → 该实例 id；
///   零命中 → 404 INSTANCE_NOT_FOUND（exit 3，与服务端语义同构）；
///   多命中（同名实例存在于多个环境）→ Local 错误列出候选（exit 2，改用 id 消歧）。
pub(crate) fn resolve_instance_ref(client: &AgentClient, id_or_name: &str) -> Result<String, CliError> {
    if id_or_name.starts_with("ins_") {
        return Ok(id_or_name.to_string());
    }
    let views = client.instance_list()?;
    let matched = match_by_name(&views, id_or_name);
    match matched.len() {
        0 => Err(CliError::Api {
            status: 404,
            code: "INSTANCE_NOT_FOUND".into(),
            message: format!(
                "没有名为「{id_or_name}」的实例（name 引用需实例已命名；也可使用 ins_ 前缀的 id）"
            ),
        }),
        1 => Ok(matched[0].instance.id.clone()),
        _ => Err(CliError::Local(format!(
            "实例名「{id_or_name}」不唯一（存在 {} 个环境的同名实例），请改用 id：{}",
            matched.len(),
            matched
                .iter()
                .map(|v| format!("{}（{}）", v.instance.id, v.environment_name))
                .collect::<Vec<_>>()
                .join("、")
        ))),
    }
}

/// name 精确匹配（纯函数，供单测）；未命名实例（None）不参与匹配。
fn match_by_name<'a>(views: &'a [InstanceView], name: &str) -> Vec<&'a InstanceView> {
    views
        .iter()
        .filter(|v| v.instance.name.as_deref() == Some(name))
        .collect()
}

/// `chrome-host instance list [--env <env_id>]`。table 列集：
/// ID NAME ENVIRONMENT STATUS PID CDP（NAME 列随实例命名能力 v0.6+ 加入，
/// 可空显示 `-`；此前为五列冻结集的显式扩展，json 模式不变）。
///
/// 两种数据源形状不同（服务端契约）：
/// - 缺省走全量端点 GET /api/v1/instances → `InstanceView`（含 environmentName，
///   孤儿实例服务端已回退为 env_id）；
/// - `--env` 走 GET /api/v1/environments/{id}/instances → `Instance`（响应无环境名
///   字段，ENVIRONMENT 列直接回显过滤参数 —— 环境上下文即用户输入）。
///
/// 行 JSON 始终是各自端点的服务端原样（View 含 environmentName），两模式无信息差。
fn list(globals: &GlobalArgs, client: &AgentClient, env: Option<&str>) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let rows: Vec<TableRow> = match env {
        Some(env_id) => {
            let instances: Vec<Instance> = client.instance_list_by_env(env_id)?;
            instances
                .iter()
                .map(|ins| TableRow {
                    id: ins.id.clone(),
                    cells: instance_cells(ins, env_id),
                    json: serde_json::to_value(ins).expect("纯数据 DTO 的序列化不会失败"),
                })
                .collect()
        }
        None => {
            let views: Vec<InstanceView> = client.instance_list()?;
            views
                .iter()
                .map(|view| TableRow {
                    id: view.instance.id.clone(),
                    cells: instance_cells(&view.instance, &view.environment_name),
                    json: serde_json::to_value(view).expect("纯数据 DTO 的序列化不会失败"),
                })
                .collect()
        }
    };
    out.render_list(&["ID", "NAME", "ENVIRONMENT", "STATUS", "PID", "CDP"], &rows);
    Ok(())
}

/// table 六列单元格（ID NAME ENVIRONMENT STATUS PID CDP）。ENVIRONMENT 列取值由调用方注入
/// （理由见 [`list`]）；name 可空显示 `-`（同 PID/CDP 占位约定，json 原样保留 null）；
/// PID/CDP 空值显示 `-` —— 仅 table 占位，json 原样保留 null
/// （两模式无信息差）。
fn instance_cells(instance: &Instance, environment: &str) -> Vec<String> {
    vec![
        instance.id.clone(),
        instance.name.clone().unwrap_or_else(|| "-".into()),
        environment.to_string(),
        status_label(&instance.status),
        option_cell(instance.pid),
        option_cell(instance.cdp_port),
    ]
}

/// `InstanceStatus` → 线上小写字符串（STATUS 列「小写原样」）。经 serde 序列化取值：
/// 与 DTO 的 `#[serde(rename_all = "lowercase")]` 同一来源，服务端加状态变体时
/// 本函数零改动不漂移；`Unknown` 兜底变体同样序列化为 "unknown"。
fn status_label(status: &InstanceStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

/// Option 数值字段的 table 占位：None → `-`（json 模式不受影响，保留 null）。
fn option_cell<T: ToString>(value: Option<T>) -> String {
    value.map(|v| v.to_string()).unwrap_or_else(|| "-".into())
}

/// `chrome-host instance get <id|name>`：单对象渲染 —— json 原样；table 模式 key: value。
/// quiet 对单对象无冻结语义（同 env get），按缺省 kv 输出。
fn get(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let instance = client.instance_get(&id)?;
    out.render_kv(
        &instance_kv_pairs(&instance),
        serde_json::to_value(&instance).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// instance get/create/start/stop/restart 共用的单对象 key: value 对，键名与
/// JSON 字段一致（两模式无信息差）。字段集：
/// id/name/status/pid/cdpPort/browserVersion/profileDir/createdAt/updatedAt
/// （name 随实例命名能力 v0.6+ 加入，与 json 字段同步——不进 kv 会造成两模式信息差）。
/// 时间戳输出原始 epoch 毫秒（同 env_kv_pairs：不为本地格式化加 chrono 依赖）；
/// Option 字段 table 模式空值显示 `-`，json 原样保留 null。
fn instance_kv_pairs(instance: &Instance) -> Vec<(String, String)> {
    vec![
        ("id".into(), instance.id.clone()),
        (
            "name".into(),
            instance.name.clone().unwrap_or_else(|| "-".into()),
        ),
        ("status".into(), status_label(&instance.status)),
        ("pid".into(), option_cell(instance.pid)),
        ("cdpPort".into(), option_cell(instance.cdp_port)),
        ("proxyPort".into(), option_cell(instance.proxy_port)),
        (
            "color".into(),
            instance.color.clone().unwrap_or_else(|| "-".into()),
        ),
        (
            "proxySetId".into(),
            instance.proxy_set_id.clone().unwrap_or_else(|| "-".into()),
        ),
        (
            "browserVersion".into(),
            instance
                .browser_version
                .clone()
                .unwrap_or_else(|| "-".into()),
        ),
        ("profileDir".into(), instance.profile_dir.clone()),
        ("createdAt".into(), instance.created_at.to_string()),
        ("updatedAt".into(), instance.updated_at.to_string()),
    ]
}

/// `chrome-host instance status <id>`：轻量轮询视图（与 get 的分工已写入 about：
/// status 只含 id/status/pid/cdpPort/browserVersion 五键，无 profileDir 等重字段，
/// 适合脚本高频轮询；get 是全量详情）。
fn status(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let view = client.instance_status(&id)?;
    out.render_kv(
        &status_kv_pairs(&view),
        serde_json::to_value(&view).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host instance console <ID> [--level] [--tab] [--limit]`：console 环渲染。
/// table：LEVEL SOURCE TEXT 列表（TEXT 截断到 80 列，json 模式完整保留）；
/// quiet：每行一条 `level\ttext`；tab 过滤条件在列表前标注（仅 table 模式）。
/// 三态分流收敛在 [`console_out`]（F-J-01）：json = 服务端完整响应（含 meta
/// 证据边界 dropped/capacity/since/live），不再只输出 entries 数组。
fn console(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    level: Option<&str>,
    tab: Option<&str>,
    limit: Option<usize>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let resp = client.instance_console(&id, level, tab, limit)?;
    print_out(&out, console_out(&resp, &out));
    Ok(())
}

/// console 三态纯函数：quiet = `level\ttext` 逐行；json = 响应原样；table = tab 过滤
/// 标注行 + LEVEL/SOURCE/TEXT 表（TEXT 截断 80 列，json 模式完整保留）。
fn console_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    let entries = resp
        .get("entries")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if out.quiet {
        return PageOut::Quiet(
            entries
                .iter()
                .map(|e| {
                    format!(
                        "{}\t{}",
                        e.get("level").and_then(|v| v.as_str()).unwrap_or("?"),
                        // 页面可控字段逐字段清洗（\t→空格、\n 转义、剥 ESC）：保住
                        // `level\ttext` 分列契约；整行出口清洗会把分隔符当内容、破坏分列
                        crate::cli::output::sanitize_line(e.get("text").and_then(|v| v.as_str()).unwrap_or(""))
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let rows: Vec<TableRow> = entries
        .iter()
        .map(|e| TableRow {
            id: e
                .get("ts")
                .and_then(|v| v.as_i64())
                .map(|v| v.to_string())
                .unwrap_or_default(),
            cells: vec![
                e.get("level")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string(),
                e.get("source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string(),
                truncate(e.get("text").and_then(|v| v.as_str()).unwrap_or(""), 80),
            ],
            json: e.clone(),
        })
        .collect();
    let mut text = String::new();
    if let Some(note) = tab_filter_note(resp) {
        text.push_str(&note);
        text.push('\n');
    }
    text.push_str(&super::output::list_table_string(
        &["LEVEL", "SOURCE", "TEXT"],
        &rows,
    ));
    PageOut::Text(text)
}

/// `chrome-host instance network <ID> [--failed-only] [--tab] [--limit]`：请求环渲染。
/// table：METHOD STATUS URL BODY 列表（BODY = bodyState，缺省 `-` 兼容旧服务端，
/// unavailable 时附 reason 如 `unavailable(mime)`；v0.6+ 列集）；quiet：每行
/// `status\turl\trequestId`（requestId 供 network-body 取用）；tab 过滤条件同 console。
/// 三态分流收敛在 [`network_out`]（F-J-01）：json = 服务端完整响应（含 meta，
/// 另含 `scope:"completed"`）。
fn network(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    failed_only: bool,
    tab: Option<&str>,
    limit: Option<usize>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let resp = client.instance_network(&id, failed_only, tab, limit)?;
    print_out(&out, network_out(&resp, &out));
    Ok(())
}

/// network 三态纯函数：quiet = `status\turl\trequestId` 逐行；json = 响应原样；
/// table = tab 过滤标注行 + METHOD/STATUS/URL/BODY 表（URL 截断 60 列）。
fn network_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    let entries = resp
        .get("entries")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if out.quiet {
        return PageOut::Quiet(
            entries
                .iter()
                .map(|e| {
                    format!(
                        "{}\t{}\t{}",
                        e.get("status")
                            .and_then(|v| v.as_i64())
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "FAIL".into()),
                        // url 防御性清洗（合法 URL 字符不动，仅中和控制符）
                        crate::cli::output::sanitize_line(e.get("url").and_then(|v| v.as_str()).unwrap_or("")),
                        e.get("requestId").and_then(|v| v.as_str()).unwrap_or(""),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let rows: Vec<TableRow> = entries
        .iter()
        .map(|e| TableRow {
            id: e
                .get("ts")
                .and_then(|v| v.as_i64())
                .map(|v| v.to_string())
                .unwrap_or_default(),
            cells: vec![
                e.get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string(),
                e.get("status")
                    .and_then(|v| v.as_i64())
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| {
                        e.get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("FAIL")
                            .to_string()
                    }),
                truncate(e.get("url").and_then(|v| v.as_str()).unwrap_or(""), 60),
                body_state_cell(e),
            ],
            json: e.clone(),
        })
        .collect();
    let mut text = String::new();
    if let Some(note) = tab_filter_note(resp) {
        text.push_str(&note);
        text.push('\n');
    }
    text.push_str(&super::output::list_table_string(
        &["METHOD", "STATUS", "URL", "BODY"],
        &rows,
    ));
    PageOut::Text(text)
}

/// BODY 列单元格：bodyState（旧服务端无此字段 → `-`）；unavailable 附归因
fn body_state_cell(e: &serde_json::Value) -> String {
    let Some(state) = e.get("bodyState").and_then(|v| v.as_str()) else {
        return "-".into();
    };
    match state {
        "unavailable" => format!(
            "unavailable({})",
            e.get("bodyReason").and_then(|v| v.as_str()).unwrap_or("?")
        ),
        other => other.to_string(),
    }
}

/// tab 过滤条件标注（仅 table 模式；json 模式响应原样含 meta，quiet 保持纯行输出）。
/// 服务端过滤降级（存在无归属条目）时明确告知，避免「过滤了但没完全过滤」的误读。
/// 返回 None = 无 meta 或无过滤条件，调用方不输出标注行。
fn tab_filter_note(resp: &serde_json::Value) -> Option<String> {
    let m = resp.get("meta")?;
    let tab = m
        .get("filteredByTab")
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    if m.get("tabFilterUnavailable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        Some(format!("tab 过滤 {tab} 不可用（存在无归属条目），返回全量"))
    } else {
        let before = m.get("before").and_then(|v| v.as_u64()).unwrap_or(0);
        let after = m.get("after").and_then(|v| v.as_u64()).unwrap_or(0);
        Some(format!("tab 过滤 {tab}：{before} → {after} 条"))
    }
}

/// `chrome-host instance screenshot <ID> [--out]`：解码 base64 写 png。
/// json 模式输出响应原样（含 data），不落盘——落盘路径仅 table 模式输出。
fn screenshot(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    out_path: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let resp = client.instance_screenshot(&id)?;
    let data = resp.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let bytes = decode_base64_png(data)?;
    if !out.json {
        let path = out_path
            .map(str::to_string)
            .unwrap_or_else(|| format!("{id}.png"));
        std::fs::write(&path, &bytes)
            .map_err(|e| CliError::Local(format!("写截图文件失败 {path}: {e}")))?;
        if out.quiet {
            out.print_id(&path);
        } else {
            out.render_kv(
                &[
                    ("file".into(), path.clone()),
                    ("bytes".into(), bytes.len().to_string()),
                ],
                serde_json::json!({ "file": path, "bytes": bytes.len(), "format": "png" }),
            );
        }
    } else {
        out.render_kv(&[], resp);
    }
    Ok(())
}

/// `chrome-host instance har <ID> [--out]`：HAR 1.2 文档。
/// json 模式输出 HAR 原样；table 模式写文件 + 摘要（条目数）。
fn har(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    out_path: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let resp = client.instance_har(&id)?;
    if out.json {
        out.render_kv(&[], resp);
        return Ok(());
    }
    let path = out_path
        .map(str::to_string)
        .unwrap_or_else(|| format!("{id}.har"));
    let pretty = serde_json::to_string_pretty(&resp)
        .map_err(|e| CliError::Local(format!("HAR 序列化失败: {e}")))?;
    std::fs::write(&path, pretty)
        .map_err(|e| CliError::Local(format!("写 HAR 文件失败 {path}: {e}")))?;
    let entries = resp
        .pointer("/log/entries")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if out.quiet {
        out.print_id(&path);
    } else {
        out.render_kv(
            &[
                ("file".into(), path.clone()),
                ("entries".into(), entries.to_string()),
            ],
            serde_json::json!({ "file": path, "entries": entries }),
        );
    }
    Ok(())
}

/// `chrome-host instance network-body <ID> <REQUEST_ID> [--offset N] [--limit N]`：
/// 分页读响应体（脱敏后）。table：元信息 kv + body 文本块；quiet：仅 body 原文
/// （供管道/重定向）；json：响应原样（含 bodyState/totalLength/truncated 等）。
/// 404（不在环）→ exit 3；409（状态不可读，message 含 bodyState/bodyReason）→ exit 5。
fn network_body(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    request_id: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let resp = client.instance_network_body(&id, request_id, offset, limit)?;
    if out.quiet {
        out.print_id(resp.get("body").and_then(|v| v.as_str()).unwrap_or(""));
        return Ok(());
    }
    let body = resp.get("body").and_then(|v| v.as_str()).unwrap_or("");
    if out.json {
        out.render_kv(&[], resp);
        return Ok(());
    }
    let mut kv = vec![
        ("bodyState".into(), body_state_cell(&resp)),
        ("offset".into(), resp["offset"].to_string()),
        ("returned".into(), resp["returned"].to_string()),
        ("totalLength".into(), resp["totalLength"].to_string()),
        ("bodyBytes".into(), resp["bodyBytes"].to_string()),
        ("truncated".into(), resp["truncated"].to_string()),
    ];
    if let Some(reason) = resp.get("bodyReason").and_then(|v| v.as_str()) {
        kv.insert(1, ("bodyReason".into(), reason.to_string()));
    }
    out.render_kv(&kv, serde_json::Value::Null);
    if !body.is_empty() {
        out.render_text(body.to_string());
    }
    Ok(())
}

/// base64 解码 + PNG 魔数校验（服务端形状漂移在客户端拦下，不写坏文件）
fn decode_base64_png(data: &str) -> Result<Vec<u8>, CliError> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| CliError::Local(format!("截图 base64 解码失败: {e}")))?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(CliError::Protocol(
            "截图数据不是 PNG（魔数校验失败）".into(),
        ));
    }
    Ok(bytes)
}

/// table 列截断（ascii 截断即可：中文按字符数截，不追求显示宽度对齐）
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}
/// `chrome-host instance metrics <ID> [--tab T]`：Performance 指标水位。
/// 响应为自由形状 JSON（白名单键 → 整数 ms），不建 DTO（同 diagnostics 先例）。
/// table：kv 列出全部已发生的里程碑（`Nms`）；无 page 会话时明示原因而非输出空；
/// quiet：每行 `name\tms`（供管道）；json：响应原样（含 meta.since/live/unreadable）。
fn metrics(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let resp = client.instance_metrics(&id, tab)?;
    if out.quiet {
        for (k, v) in metrics_pairs(&resp) {
            out.print_id(&format!("{k}\t{v}"));
        }
        return Ok(());
    }
    out.render_kv(&metrics_pairs(&resp), resp);
    Ok(())
}

/// metrics 渲染：按 tab 分组，每个页面一组 kv（固定键序，table 输出稳定可 diff）。
/// 多页面时行键前缀 `[tabId]`；单页面不加前缀（常见场景输出简洁）。
/// 尚未发生的里程碑不渲染（不脑补 0）；无 page 会话明示原因（live=false = 诊断未就绪）；
/// 读不到的会话数（meta.unreadable）在 table 里可见。
fn metrics_pairs(resp: &serde_json::Value) -> Vec<(String, String)> {
    const ORDER: [&str; 4] = [
        "FirstContentfulPaint",
        "LargestContentfulPaint",
        "DomContentLoadedEventEnd",
        "LoadEventEnd",
    ];
    let Some(tabs) = resp.get("tabs").and_then(|t| t.as_array()) else {
        return vec![("tabs".into(), "null（旧服务端无此端点）".into())];
    };
    if tabs.is_empty() {
        let live = resp
            .pointer("/meta/live")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let why = if live {
            "尚无 page 会话（实例刚启动，页面尚未 attach）"
        } else {
            "常驻诊断未就绪（实例刚启动或已重启）"
        };
        return vec![("tabs".into(), format!("[]：{why}"))];
    }
    let single = tabs.len() == 1;
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (i, tab) in tabs.iter().enumerate() {
        let label: String = match tab.get("targetId").and_then(|v| v.as_str()) {
            Some(_) if single => String::new(),
            Some(id) => format!("[{id}] "),
            // 服务端契约 targetId 恒有值；缺键兜底用序号，不脑造 id
            None => format!("[tab#{}] ", i + 1),
        };
        if let Some(url) = tab.get("targetUrl").and_then(|v| v.as_str()) {
            pairs.push((format!("{label}url"), url.to_string()));
        }
        if let Some(m) = tab.get("metrics").and_then(|v| v.as_object()) {
            for name in ORDER {
                // 0 = 尚未发生（服务端不出键；旧服务端若回 0 同样不脑补成「0ms 绘制完成」）
                if let Some(v) = m.get(name).and_then(|v| v.as_i64()).filter(|v| *v > 0) {
                    pairs.push((format!("{label}{name}"), format!("{v}ms")));
                }
            }
        }
    }
    if let Some(n) = resp.pointer("/meta/unreadable").and_then(|v| v.as_u64()) {
        pairs.push((
            "meta.unreadable".into(),
            format!("{n}（读取失败的 page 会话数：已 detach 或页面无响应）"),
        ));
    }
    pairs
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 构造测试用 InstanceView（仅 name / id / 环境名参与匹配与提示）
    fn view(id: &str, env: &str, name: Option<&str>) -> InstanceView {
        InstanceView {
            instance: Instance {
                id: id.into(),
                name: name.map(str::to_string),
                environment_id: env.into(),
                login_profile_id: None,
                profile_dir: String::new(),
                pid: None,
                cdp_port: None,
                proxy_port: None,
                color: None,
                proxy_set_id: None,
                status: crate::model::InstanceStatus::Stopped,
                host_rules: None,
                browser_version: None,
                started_at: None,
                stopped_at: None,
                created_at: 0,
                updated_at: 0,
            },
            environment_name: env.to_string(),
        }
    }

    /// name 解析的匹配语义：精确匹配、未命名不参与、同名多命中保留全部候选。
    /// 解析消费方（resolve_instance_ref）据此保证「唯一命中才解析」的安全前提。
    #[test]
    fn match_by_name_exact_and_excludes_unnamed() {
        let views = vec![
            view("ins_1", "env_a", Some("task-1")),
            view("ins_2", "env_a", None),
            view("ins_3", "env_b", Some("task-1")),
            view("ins_4", "env_b", Some("task-1x")),
        ];
        assert_eq!(match_by_name(&views, "task-1").len(), 2, "同名路多环境 → 多命中待消歧");
        let unique = match_by_name(&views, "task-1x");
        assert_eq!(unique.len(), 1);
        assert_eq!(unique[0].instance.id, "ins_4");
        assert!(match_by_name(&views, "task-2").is_empty(), "零命中");
        assert!(match_by_name(&views, "").is_empty(), "空串不匹配任何（含未命名）");
    }

    /// F-J-07/F-J-11：cdp-session kv 拼装——fullUrl = base + baseUrl（baseUrl 自带前导 /
    /// 不重复补）；expiresInMin 钳位 ≥ 0（本地时钟快于服务端时不为负）、正常值取整分。
    #[test]
    fn cdp_session_kv_pairs_clamps_expires_in_and_joins_full_url() {
        let view = CdpSessionView {
            session_id: "sess_1".into(),
            base_url: "/cdp/abc".into(),
            expires_at: 1_700_000_000_000,
        };
        fn get<'p>(pairs: &'p [(String, String)], k: &str) -> &'p str {
            pairs
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
                .expect("键存在")
        }
        // 30 分钟后过期
        let pairs = cdp_session_kv_pairs(&view, "http://127.0.0.1:17890", 1_700_000_000_000 - 30 * 60_000);
        assert_eq!(get(&pairs, "fullUrl"), "http://127.0.0.1:17890/cdp/abc");
        assert_eq!(get(&pairs, "expiresInMin"), "30");
        assert_eq!(get(&pairs, "sessionId"), "sess_1");
        assert_eq!(get(&pairs, "expiresAt"), "1700000000000");
        // 本地时钟快于服务端（NTP 偏差）→ 负值钳位为 0，不输出负数
        let pairs = cdp_session_kv_pairs(&view, "http://h", 1_700_000_000_000 + 5 * 60_000);
        assert_eq!(get(&pairs, "expiresInMin"), "0");
        assert_eq!(expires_in_min(0, 1_000_000), 0);
        assert_eq!(expires_in_min(60_000, 0), 1);
        assert_eq!(cdp_session_full_url("http://h", "/x"), "http://h/x");
    }

    /// F-J-01：console/network 的 --json 必须是服务端完整响应（含 meta 证据边界
    /// dropped/capacity/since/live/scope），不能只输出 entries 数组；table 仍带
    /// tab 过滤标注行；quiet 仍逐行。
    #[test]
    fn console_out_and_network_out_json_keeps_meta() {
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

        let console_resp = json!({
            "instanceId": "ins_x",
            "entries": [
                { "ts": 1, "level": "error", "text": "boom", "source": "console" },
                { "ts": 2, "level": "warning", "text": "w", "source": "network" }
            ],
            "meta": { "dropped": 3, "capacity": 500, "since": 10, "live": true }
        });
        match console_out(&console_resp, &json_mode) {
            PageOut::Json(v) => {
                assert_eq!(v, console_resp, "json = 服务端完整响应");
                assert_eq!(v["meta"]["dropped"], 3, "meta.dropped 是 SKILL 证据完整性的判定依据");
                assert_eq!(v["meta"]["live"], true);
                assert!(v["entries"].is_array());
            }
            other => panic!("{other:?}"),
        }
        match console_out(&console_resp, &quiet_mode) {
            PageOut::Quiet(lines) => assert_eq!(lines, "error\tboom\nwarning\tw"),
            other => panic!("{other:?}"),
        }

        // 字段级清洗：页面可控字段（console text / network url）内的 \t/\n/ESC
        // 被中和，但 quiet 的分列（\t）与逐行（\n）分隔符原样保留——整行出口清洗
        // 会把分隔符当内容（回归教训：`level\ttext` 分列被破坏、pretty JSON 被单行化）
        let hostile = json!({
            "instanceId": "ins_x",
            "entries": [
                { "ts": 1, "level": "error", "text": "a\tb\tc\u{1b}]0;pwned\u{07}\nx", "source": "console" }
            ],
            "meta": { "dropped": 0, "capacity": 500, "since": 10, "live": true }
        });
        match console_out(&hostile, &quiet_mode) {
            PageOut::Quiet(lines) => {
                let row = lines.lines().next().expect("单行");
                let cols: Vec<&str> = row.split('\t').collect();
                assert_eq!(cols.len(), 2, "分列契约保持：{row:?}");
                assert_eq!(cols[0], "error");
                assert_eq!(cols[1], "a b c]0;pwned\\nx", "字段内 \t→空格、ESC/C0 剥除、\\n→字面两字符");
            }
            other => panic!("{other:?}"),
        }
        let hostile_net = json!({
            "instanceId": "ins_x",
            "entries": [
                { "status": 200, "url": "https://x.test/a\tb?c=\u{1b}[31m1", "requestId": "r1" }
            ],
            "meta": { "dropped": 0, "capacity": 1000, "since": 10, "live": true }
        });
        match network_out(&hostile_net, &quiet_mode) {
            PageOut::Quiet(lines) => {
                let cols: Vec<&str> = lines.split('\t').collect();
                assert_eq!(cols.len(), 3, "三列契约保持：{lines:?}");
                assert_eq!(cols[0], "200");
                assert_eq!(cols[1], "https://x.test/a b?c=[31m1", "url 控制符被中和、合法字符不动");
                assert_eq!(cols[2], "r1");
            }
            other => panic!("{other:?}"),
        }
        match console_out(&console_resp, &table_mode) {
            PageOut::Text(t) => {
                // meta 存在但无 filteredByTab → 原行为：标注行用 ? 占位（保持不变）
                assert!(t.starts_with("tab 过滤 ?：0 → 0 条\n"), "{t}");
                assert!(t.contains("SOURCE") && t.contains("boom"), "{t}");
            }
            other => panic!("{other:?}"),
        }
        // 无 meta（旧服务端）：table 无标注行
        let no_meta = json!({ "entries": [{ "ts": 1, "level": "error", "text": "x", "source": "s" }] });
        match console_out(&no_meta, &table_mode) {
            PageOut::Text(t) => assert!(!t.contains("tab 过滤"), "{t}"),
            other => panic!("{other:?}"),
        }

        let network_resp = json!({
            "instanceId": "ins_x",
            "meta": { "dropped": 0, "capacity": 1000, "live": true, "scope": "completed",
                      "filteredByTab": "TAB9F", "before": 5, "after": 1 },
            "entries": [
                { "ts": 1, "requestId": "r1", "method": "GET", "url": "https://a/404", "status": 404, "bodyState": "available" },
                { "ts": 2, "requestId": "r2", "method": "GET", "url": "https://a/x", "error": "net::ERR", "bodyState": "unavailable", "bodyReason": "mime" }
            ]
        });
        match network_out(&network_resp, &json_mode) {
            PageOut::Json(v) => {
                assert_eq!(v, network_resp);
                assert_eq!(v["meta"]["scope"], "completed", "scope 不得丢失（区分进行中不可见与无请求）");
                assert_eq!(v["meta"]["capacity"], 1000);
            }
            other => panic!("{other:?}"),
        }
        match network_out(&network_resp, &quiet_mode) {
            PageOut::Quiet(lines) => {
                assert_eq!(lines, "404\thttps://a/404\tr1\nFAIL\thttps://a/x\tr2", "{lines}")
            }
            other => panic!("{other:?}"),
        }
        match network_out(&network_resp, &table_mode) {
            PageOut::Text(t) => {
                assert!(t.starts_with("tab 过滤 TAB9F：5 → 1 条\n"), "{t}");
                assert!(t.contains("unavailable(mime)"), "{t}");
            }
            other => panic!("{other:?}"),
        }
        // 空环 quiet 静默（空串）
        let empty = json!({ "entries": [] });
        assert!(matches!(
            network_out(&empty, &quiet_mode),
            PageOut::Quiet(s) if s.is_empty()
        ));
    }

    /// metrics 渲染：单页面不加前缀、固定键序（服务端键序不保证，输出需可 diff）；
    /// 多页面每行加 [tabId] 前缀；已退役键（NavigationStart）不渲染；未发生键不脑补；
    /// tabs 空按 meta.live 区分原因；meta.unreadable 在 table 里可见
    #[test]
    fn metrics_pairs_grouped_by_tab_with_stable_order() {
        let resp = json!({
            "instanceId": "ins_1",
            "tabs": [
                { "targetId": "tab-a", "targetUrl": "https://a/",
                  "metrics": { "LargestContentfulPaint": 732, "FirstContentfulPaint": 120,
                               "DomContentLoadedEventEnd": 312, "LoadEventEnd": 0 } }
            ],
            "meta": { "since": 1, "live": true }
        });
        let pairs = metrics_pairs(&resp);
        // 单页面：无前缀；固定序 FCP → LCP → DCL；LoadEventEnd 0 = 未发生不渲染；url 行在前
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["url", "FirstContentfulPaint", "LargestContentfulPaint", "DomContentLoadedEventEnd"]);
        assert_eq!(pairs[0].1, "https://a/");
        assert_eq!(pairs[1].1, "120ms");
        assert_eq!(pairs[2].1, "732ms");
        assert_eq!(pairs[3].1, "312ms");

        // 多页面：[tabId] 前缀区分；targetId 缺键兜底序号；unreadable 可见
        let multi = json!({
            "tabs": [
                { "targetId": "tab-b", "targetUrl": "https://b/", "metrics": { "FirstContentfulPaint": 200 } },
                { "targetId": null, "targetUrl": null, "metrics": { "FirstContentfulPaint": 50 } }
            ],
            "meta": { "live": true, "unreadable": 2 }
        });
        let pairs = metrics_pairs(&multi);
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["[tab-b] url", "[tab-b] FirstContentfulPaint", "[tab#2] FirstContentfulPaint", "meta.unreadable"]
        );
        assert_eq!(pairs[1].1, "200ms");
        assert!(pairs[3].1.starts_with("2"), "{:?}", pairs[3]);

        // tabs 空 + live：页面尚未上报（可重试）；非 live：watcher 未起
        let live_empty = json!({ "tabs": [], "meta": { "live": true } });
        assert!(metrics_pairs(&live_empty)[0].1.contains("尚无 page 会话"));
        let dead_empty = json!({ "tabs": [], "meta": { "live": false } });
        assert!(metrics_pairs(&dead_empty)[0].1.contains("未就绪"));
        // 旧服务端（无 tabs 键）
        let legacy = json!({ "instanceId": "x" });
        assert!(metrics_pairs(&legacy)[0].1.contains("旧服务端"));
    }


    /// CLI 参数互斥校验：--reset / --none / --extension-id 只能三选一且至少一个，
    /// 违规 → CliError::Local（exit 2）。
    #[test]
    fn extensions_selection_flags_mutex_and_semantics() {
        let err = extensions_selection_from_flags(true, false, &[]).unwrap();
        assert_eq!(err, None, "--reset = 重置未配置");

        let none = extensions_selection_from_flags(false, true, &[]).unwrap();
        assert_eq!(none, Some(vec![]), "--none = 明确不装任何用户扩展");

        let ids = vec!["ext_a".to_string(), "ext_b".to_string()];
        assert_eq!(
            extensions_selection_from_flags(false, false, &ids).unwrap(),
            Some(ids.clone())
        );

        for (reset, none, list) in [
            (true, true, vec![]),
            (true, false, ids.clone()),
            (false, true, ids.clone()),
            (true, true, ids.clone()),
            (false, false, vec![]),
        ] {
            let err = extensions_selection_from_flags(reset, none, &list).unwrap_err();
            assert!(matches!(err, CliError::Local(_)), "{err:?}");
        }
    }

    /// clap 解析：`instance extensions <ID>`（读）与 `instance extensions set <ID> ...`
    /// （写）两种形态都能解析；`set` 缺实例 id 报错；`--extension-id` 可重复。
    #[test]
    fn extensions_command_parses_read_and_set_forms() {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from([
            "chrome-host",
            "instance",
            "extensions",
            "task-1",
        ])
        .expect("读形态可解析");
        match cli.command {
            Some(crate::cli::Commands::Instance {
                command: InstanceCommands::Extensions { cmd, read },
            }) => {
                assert!(cmd.is_none());
                assert_eq!(read.id.as_deref(), Some("task-1"));
            }
            other => panic!("{other:?}"),
        }

        let cli = crate::cli::Cli::try_parse_from([
            "chrome-host",
            "instance",
            "extensions",
            "set",
            "ins_1",
            "--extension-id",
            "ext_a",
            "--extension-id",
            "ext_b",
        ])
        .expect("写形态可解析");
        match cli.command {
            Some(crate::cli::Commands::Instance {
                command: InstanceCommands::Extensions { cmd, .. },
            }) => match cmd {
                Some(InstanceExtensionsCommands::Set {
                    id,
                    extension_ids,
                    reset,
                    none,
                }) => {
                    assert_eq!(id, "ins_1");
                    assert_eq!(extension_ids, vec!["ext_a", "ext_b"]);
                    assert!(!reset && !none);
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }

        assert!(crate::cli::Cli::try_parse_from([
            "chrome-host",
            "instance",
            "extensions",
            "set",
        ])
        .is_err());
    }

    /// 三态渲染：quiet 对未配置输出 `all`、`[]` 无输出、子集逐行；table 带配置状态行
    /// 与扩展表；json 原样返回响应。
    #[test]
    fn extensions_out_three_modes() {
        use crate::model::{ExtensionStatus, InstanceExtensionItem};
        let mk_item = |id: &str, ty: ExtensionType, selected: bool, locked: bool| {
            InstanceExtensionItem {
                id: id.into(),
                name: format!("Name {id}"),
                version: Some("1.0.0".into()),
                manifest_version: Some(3),
                extension_type: ty,
                enabled: true,
                status: ExtensionStatus::Ready,
                configurable: false,
                config_docs_url: None,
                selected,
                locked,
            }
        };
        let mut view = InstanceExtensionsView {
            instance_id: "ins_1".into(),
            configured: false,
            extension_ids: None,
            extensions: vec![
                mk_item("ext_sys", ExtensionType::System, true, true),
                mk_item("ext_a", ExtensionType::User, true, false),
            ],
        };
        let quiet = OutputCtx { json: false, quiet: true };
        let json_mode = OutputCtx { json: true, quiet: false };
        let table = OutputCtx { json: false, quiet: false };

        match extensions_out(&view, &quiet) {
            PageOut::Quiet(s) => assert_eq!(s, "all"),
            other => panic!("{other:?}"),
        }
        match extensions_out(&view, &table) {
            PageOut::Text(t) => {
                assert!(t.starts_with("configured: false"), "{t}");
                assert!(t.contains("ext_sys") && t.contains("system"), "{t}");
                assert!(t.contains("SELECTED") && t.contains("LOCKED"), "{t}");
            }
            other => panic!("{other:?}"),
        }
        match extensions_out(&view, &json_mode) {
            PageOut::Json(v) => assert_eq!(v["instanceId"], "ins_1", "json 原样"),
            other => panic!("{other:?}"),
        }

        view.configured = true;
        view.extension_ids = Some(vec!["ext_a".into()]);
        match extensions_out(&view, &quiet) {
            PageOut::Quiet(s) => assert_eq!(s, "ext_a"),
            other => panic!("{other:?}"),
        }
        view.extension_ids = Some(vec![]);
        match extensions_out(&view, &quiet) {
            PageOut::Quiet(s) => assert!(s.is_empty(), "[] 无输出"),
            other => panic!("{other:?}"),
        }
        match extensions_out(&view, &table) {
            PageOut::Text(t) => assert!(t.contains("extensionIds: []"), "{t}"),
            other => panic!("{other:?}"),
        }
    }

    /// proxy-stats 三态：json 保留完整响应（含 meta/logs/hostsHits）；quiet 逐行
    /// `ts\tkind\tmethod\tstatus\thost\turl`（字段级清洗，分列不被破坏）；table 含摘要与两张表
    #[test]
    fn proxy_stats_out_three_modes_and_sanitization() {
        let resp = json!({
            "instanceId": "ins_x",
            "running": true,
            "proxyPort": 18222,
            "hostsHits": [
                { "host": "api.example.com", "configuredIp": "192.0.2.10",
                  "lastPeerAddr": "192.0.2.10:443", "hits": 3,
                  "lastHitAt": "2024-03-09T16:00:00.500Z" }
            ],
            "logs": [
                { "ts": "2024-03-09T16:00:00.500Z", "kind": "hosts", "method": "CONNECT",
                  "host": "api.example.com", "url": "https://api.example.com:443",
                  "status": null, "durationMs": 12, "upstream": "192.0.2.10:443", "error": null },
                { "ts": "2024-03-09T16:00:01.000Z", "kind": "error", "method": "GET",
                  "host": "bad.example.com", "url": "http://bad.example.com/x\t??\u{001b}[2J",
                  "status": null, "durationMs": 3, "upstream": "", "error": "连接失败" }
            ],
            "meta": { "dropped": 2, "capacity": 1000, "persisted": true,
                      "persistedLines": 5, "truncatedLines": 1 }
        });
        let json_mode = OutputCtx { json: true, quiet: false };
        let quiet_mode = OutputCtx { json: false, quiet: true };
        let table_mode = OutputCtx { json: false, quiet: false };

        match proxy_stats_out(&resp, &json_mode) {
            PageOut::Json(v) => {
                assert_eq!(v, resp, "json = 服务端完整响应");
                assert_eq!(v["meta"]["dropped"], 2);
                assert_eq!(v["hostsHits"][0]["configuredIp"], "192.0.2.10");
            }
            other => panic!("{other:?}"),
        }
        match proxy_stats_out(&resp, &quiet_mode) {
            PageOut::Quiet(lines) => {
                let rows: Vec<&str> = lines.split('\n').collect();
                assert_eq!(rows.len(), 2);
                assert!(rows[0].starts_with("2024-03-09T16:00:00.500Z\thosts\tCONNECT\t-\tapi.example.com\thttps://api.example.com:443"), "{lines:?}");
                assert!(rows[1].contains("\terror\tGET\t-\tbad.example.com\t"), "分列保留：{lines:?}");
                assert!(!rows[1].contains('\u{1b}'), "ESC 被剥离");
                assert!(rows[1].split('\t').count() == 6, "字段内 \\t 清洗后仍是 6 列: {lines:?}");
            }
            other => panic!("{other:?}"),
        }
        match proxy_stats_out(&resp, &table_mode) {
            PageOut::Text(text) => {
                assert!(text.contains("instanceId: ins_x"));
                assert!(text.contains("running: true"));
                assert!(text.contains("proxyPort: 18222"));
                assert!(text.contains("dropped=2") && text.contains("truncatedLines=1"));
                assert!(text.contains("HOSTS HITS") && text.contains("LOGS"));
                assert!(text.contains("api.example.com") && text.contains("192.0.2.10"));
            }
            other => panic!("{other:?}"),
        }
        // 未运行（空统计）：table 仍显式 running=false 与空表占位
        let empty = json!({
            "instanceId": "ins_x", "running": false, "proxyPort": null,
            "hostsHits": [], "logs": [],
            "meta": { "dropped": 0, "capacity": 1000, "persisted": false,
                      "persistedLines": 0, "truncatedLines": 0 }
        });
        match proxy_stats_out(&empty, &table_mode) {
            PageOut::Text(text) => {
                assert!(text.contains("running: false") && text.contains("proxyPort: -"));
                assert!(text.contains("(empty)"));
            }
            other => panic!("{other:?}"),
        }
        match proxy_stats_out(&empty, &quiet_mode) {
            PageOut::Quiet(s) => assert!(s.is_empty(), "空日志不输出空行"),
            other => panic!("{other:?}"),
        }
    }

    /// 命令解析：proxy-stats（--limit 可省）与 proxy-logs clear（--yes）落在正确变体
    #[test]
    fn proxy_commands_parse() {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from([
            "chrome-host", "instance", "proxy-stats", "ins_x", "--limit", "50",
        ])
        .expect("proxy-stats 应可解析");
        match cli.command {
            Some(crate::cli::Commands::Instance {
                command: InstanceCommands::ProxyStats { id, limit, kind },
            }) => {
                assert_eq!(id, "ins_x");
                assert_eq!(limit, Some(50));
                assert_eq!(kind, None, "--kind 缺省不过滤");
            }
            other => panic!("{other:?}"),
        }
        // --kind 逗号分隔值原样接收（不本地校验，交给服务端）
        let cli = crate::cli::Cli::try_parse_from([
            "chrome-host", "instance", "proxy-stats", "ins_x", "--kind", "hosts,error",
        ])
        .expect("proxy-stats --kind 应可解析");
        match cli.command {
            Some(crate::cli::Commands::Instance {
                command: InstanceCommands::ProxyStats { id, limit, kind },
            }) => {
                assert_eq!(id, "ins_x");
                assert_eq!(limit, None);
                assert_eq!(kind.as_deref(), Some("hosts,error"));
            }
            other => panic!("{other:?}"),
        }
        let cli = crate::cli::Cli::try_parse_from([
            "chrome-host", "instance", "proxy-logs", "clear", "ins_y", "--yes",
        ])
        .expect("proxy-logs clear 应可解析");
        match cli.command {
            Some(crate::cli::Commands::Instance {
                command: InstanceCommands::ProxyLogs {
                    action: ProxyLogsCommands::Clear { id, yes },
                },
            }) => {
                assert_eq!(id, "ins_y");
                assert!(yes);
            }
            other => panic!("{other:?}"),
        }
    }

    /// `instance set-color <ID|NAME> --color <g1..g8|auto>`：auto 映射 null 回继承，
    /// 其它值原样透传服务端校验；--color 必填。
    #[test]
    fn set_color_arg_maps_auto_to_null_and_passes_through_others() {
        use clap::Parser;
        assert_eq!(color_arg_to_api("auto"), None);
        assert_eq!(color_arg_to_api(" auto "), None);
        assert_eq!(color_arg_to_api("g5"), Some("g5"));
        assert_eq!(color_arg_to_api("g9"), Some("g9"), "非法值透传服务端 400 exit 7");
        assert_eq!(color_arg_to_api(""), Some(""), "空串透传服务端 400");

        let cli = crate::cli::Cli::try_parse_from([
            "chrome-host", "instance", "set-color", "ins_x", "--color", "g5",
        ])
        .expect("set-color 应可解析");
        match cli.command {
            Some(crate::cli::Commands::Instance {
                command: InstanceCommands::SetColor { id, color },
            }) => {
                assert_eq!(id, "ins_x");
                assert_eq!(color, "g5");
            }
            other => panic!("{other:?}"),
        }
        assert!(
            crate::cli::Cli::try_parse_from([
                "chrome-host", "instance", "set-color", "ins_x",
            ])
            .is_err(),
            "--color 必填"
        );
    }

    /// `instance proxy-set` 的生效状态行：四态各有一句、键名与 `--json` 字段同名（grep 得到）；
    /// needs-restart 必须含「需重启」与 restart 动作——这是要披露给 agent/用户的核心信息；
    /// https-only 必须同时说清「HTTPS 已生效」与「明文 HTTP 需重启」，否则用户会拿 http 页面
    /// 验证然后误判整套组没生效，或反过来以为 http 也生效了
    #[test]
    fn proxy_set_applied_line_names_restart_for_partial_states() {
        let applied = proxy_set_applied_line(ProxySetApplied::Applied);
        let https_only = proxy_set_applied_line(ProxySetApplied::HttpsOnly);
        let restart = proxy_set_applied_line(ProxySetApplied::NeedsRestart);
        let idle = proxy_set_applied_line(ProxySetApplied::NotRunning);
        for line in [applied, https_only, restart, idle] {
            assert!(line.starts_with("proxySetApplied: "), "键名与 --json 字段一致: {line}");
        }
        assert!(applied.contains("applied（") && applied.contains("已热更新") && !applied.contains("restart"));
        assert!(
            https_only.contains("https-only（")
                && https_only.contains("HTTPS 映射已生效")
                && https_only.contains("明文 HTTP")
                && https_only.contains("需重启后生效")
                && https_only.contains("instance restart"),
            "https-only 必须同时点名已生效的一半与待重启的一半: {https_only}"
        );
        assert!(
            restart.contains("needs-restart（") && restart.contains("需重启后生效") && restart.contains("instance restart"),
            "needs-restart 必须点名需重启与动作: {restart}"
        );
        assert!(idle.contains("not-running（") && idle.contains("下次 start 生效"));
    }
}

/// status 的单对象 kv：键名与 `InstanceStatusView` JSON 字段一致（两模式无信息差）。
/// status 复用 [`status_label`]（与全量 Instance 同一 serde 来源，状态枚举不双源漂移）；
/// Option 字段空值 `-`，json 原样保留 null（同 [`instance_kv_pairs`] 约定）。
fn status_kv_pairs(view: &InstanceStatusView) -> Vec<(String, String)> {
    vec![
        ("id".into(), view.id.clone()),
        ("status".into(), status_label(&view.status)),
        ("pid".into(), option_cell(view.pid)),
        ("cdpPort".into(), option_cell(view.cdp_port)),
        (
            "browserVersion".into(),
            view.browser_version.clone().unwrap_or_else(|| "-".into()),
        ),
        (
            "color".into(),
            view.color.clone().unwrap_or_else(|| "-".into()),
        ),
    ]
}

/// `chrome-host instance create <env_id> [--name <name>]`：创建即启动 —— 服务端内部走完
/// 内核定位 → hosts → spawn → CDP 等待全链路后才返回；hosts 现拉与浏览器启动耗时
/// 随环境而变（本调用在 client.rs 走无总超时客户端）。未找到 Google Chrome →
/// KERNEL_NOT_READY exit 5。quiet 输出新实例 id，table 模式
/// 输出创建后快照 kv。name 可选：同环境唯一，重名 → 409 exit 5。
fn create(
    globals: &GlobalArgs,
    client: &AgentClient,
    env_id: &str,
    name: Option<&str>,
) -> Result<(), CliError> {
    let instance = client.instance_create(env_id, name)?;
    render_mutated(globals, instance)
}

/// `chrome-host instance start <id|name>`：启动含内核/CDP 等待，长操作。
fn start(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let id = resolve_instance_ref(client, id)?;
    let instance = client.instance_start(&id)?;
    render_mutated(globals, instance)
}

/// `chrome-host instance stop <id|name>`：优雅退出，长操作（服务端等 Cookie 导出 +
/// profile 文件固化，走 long 客户端，与 client.rs instance_stop 一致）。
fn stop(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let id = resolve_instance_ref(client, id)?;
    let instance = client.instance_stop(&id)?;
    render_mutated(globals, instance)
}

/// `chrome-host instance restart <id|name>`：stop + start 复合，长操作。
fn restart(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let id = resolve_instance_ref(client, id)?;
    let instance = client.instance_restart(&id)?;
    render_mutated(globals, instance)
}

/// 变更类命令（create/start/stop/restart）共用渲染：服务端返回操作后的 Instance
/// 快照 —— quiet 仅输出实例 id（供 `$(...)` 捕获）；table 模式输出操作后快照 kv。
fn render_mutated(globals: &GlobalArgs, instance: Instance) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    if out.quiet {
        out.print_id(&instance.id);
        return Ok(());
    }
    out.render_kv(
        &instance_kv_pairs(&instance),
        serde_json::to_value(&instance).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// URL 协议前缀本地校验（`open` 与 `navigate` 共享，why：同一规则收敛为一个函数，
/// 防两份内联校验随迭代漂移）。仅放行 http/https —— CDP 建页/导航语义就是网页
/// 导航，file:// 等协议不在服务端支持面内。校验失败 → `CliError::Local`
/// （本地校验不通过，请求绝不发出），不发请求。
fn validate_url(url: &str) -> Result<(), CliError> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(CliError::Local(format!(
            "URL 必须以 http:// 或 https:// 开头（收到: {url}）"
        )));
    }
    Ok(())
}

/// `chrome-host instance open <id> <url>`：在实例中新开标签页。
///
/// 协议前缀本地校验优先于请求（why：协议缺失是本命令最高频输入错误，提前拦截
/// 省一次注定失败的网络往返，错误即时反馈），规则见 [`validate_url`]。
fn open(globals: &GlobalArgs, client: &AgentClient, id: &str, url: &str) -> Result<(), CliError> {
    validate_url(url)?;
    let id = resolve_instance_ref(client, id)?;
    let out = OutputCtx::from(globals);
    let target = client.instance_open(&id, url)?;
    out.render_kv(
        &target_kv_pairs(&target),
        serde_json::to_value(&target).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host instance tabs <id>`：标签页列表。table 列集冻结 ID TITLE URL
/// （cells 复用 [`target_kv_pairs`]：三键 id/title/url 与三列同源同序，防两处
/// 漂移）；空列表由 output.rs 的 `(empty)` 占位机制兜底（list_table_string）。
/// json 原样 Vec&lt;CdpTarget&gt;；quiet 每行 tab id（供 navigate `$(...)` 取用）。
fn tabs(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let targets = client.instance_tabs(&id)?;
    let rows: Vec<TableRow> = targets
        .iter()
        .map(|t| TableRow {
            id: t.id.clone(),
            cells: target_kv_pairs(t).into_iter().map(|(_, v)| v).collect(),
            json: serde_json::to_value(t).expect("纯数据 DTO 的序列化不会失败"),
        })
        .collect();
    out.render_list(&["ID", "TITLE", "URL"], &rows);
    Ok(())
}

/// `chrome-host instance navigate <id> <tab_id> <url>`：标签页导航。协议前缀校验
/// 复用 [`validate_url`]（与 open 同一规则）；成功渲染导航后标签页快照 kv（同
/// open 的三键形态，服务端返回的就是目标标签页的最新状态）。
fn navigate(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    tab_id: &str,
    url: &str,
) -> Result<(), CliError> {
    validate_url(url)?;
    let id = resolve_instance_ref(client, id)?;
    let out = OutputCtx::from(globals);
    let target = client.instance_navigate(&id, tab_id, url)?;
    out.render_kv(
        &target_kv_pairs(&target),
        serde_json::to_value(&target).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host instance focus <id>`：聚焦窗口。非破坏性操作不确认；
/// 实例未运行 → 409 `INSTANCE_NOT_RUNNING` 由 client 原样上抛为 `CliError::Api`
/// （exit 5，无翻译义务——该码语义单一），CLI 不做二次包装。成功走
/// [`render_mutated`]：服务端返回操作后实例快照，与 start/stop 同为变更类渲染。
fn focus(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let id = resolve_instance_ref(client, id)?;
    let instance = client.instance_focus(&id)?;
    render_mutated(globals, instance)
}

/// open 成功后的单对象 kv：冻结三键 id/title/url（`type` 字段在新开标签页场景
/// 恒为 page，无信息量，不进 CLI 输出）。
fn target_kv_pairs(target: &CdpTarget) -> Vec<(String, String)> {
    vec![
        ("id".into(), target.id.clone()),
        ("title".into(), target.title.clone()),
        ("url".into(), target.url.clone()),
    ]
}

/// `chrome-host instance cdp <id>`：CDP 端点信息。table 模式 key: value，
/// webSocketUrl 可空显示 `-`（json 原样保留 null）。
fn cdp(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let endpoint = client.instance_cdp(&id)?;
    out.render_kv(
        &cdp_kv_pairs(&endpoint),
        serde_json::to_value(&endpoint).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host instance cdp-session <id>`：发放 CDP 会话。
/// **quiet 新契约**：输出完整代理 URL（base + baseUrl 路径，供 `CDP_BASE=$(...)` 直接捕获；
/// render_kv 的 quiet 对单对象无冻结语义，此处按变更类命令 print_id 先例显式定义）。
/// json 模式在服务端 DTO 基础上补 fullUrl 字段，与 kv 无信息差。kv 的拼装收敛在
/// [`cdp_session_kv_pairs`]（纯函数供单测）。
fn cdp_session(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let view = client.instance_cdp_session(&id)?;
    let full_url = cdp_session_full_url(client.base_url(), &view.base_url);
    if out.quiet {
        out.print_id(&full_url);
        return Ok(());
    }
    let mut value = serde_json::to_value(&view).expect("纯数据 DTO 的序列化不会失败");
    value["fullUrl"] = serde_json::Value::String(full_url);
    out.render_kv(&cdp_session_kv_pairs(&view, client.base_url(), chrono_now_ms()), value);
    Ok(())
}

/// cdp-session 的 kv 对（F-J-07/F-J-11）：sessionId/baseUrl/expiresAt 原值；fullUrl =
/// base + baseUrl（缺 `/` 不补——服务端 baseUrl 自带前导 `/`，此处仅拼接）；
/// expiresInMin = (expiresAt - now) / 60_000 并 **钳位 ≥ 0**（远程接入时云桌面与主机
/// NTP 不同步，本地时钟减服务端 expiresAt 可为负）。json 模式无 expiresInMin（派生键，
/// fullUrl 已在 json 补齐）。
fn cdp_session_kv_pairs(view: &CdpSessionView, base_url: &str, now_ms: i64) -> Vec<(String, String)> {
    vec![
        ("sessionId".into(), view.session_id.clone()),
        ("baseUrl".into(), view.base_url.clone()),
        ("expiresAt".into(), view.expires_at.to_string()),
        (
            "expiresInMin".into(),
            expires_in_min(view.expires_at, now_ms).to_string(),
        ),
        ("fullUrl".into(), cdp_session_full_url(base_url, &view.base_url)),
    ]
}

/// 剩余分钟（钳位 ≥ 0；F-J-11）。毫秒级 i64 相减不会溢出，无需 saturating_sub。
fn expires_in_min(expires_at: i64, now_ms: i64) -> i64 {
    ((expires_at - now_ms) / 60_000).max(0)
}

/// 完整代理 URL = 客户端可达基地址 + 服务端代理路径前缀（F-J-07：提成纯函数供单测）。
fn cdp_session_full_url(base_url: &str, base_url_path: &str) -> String {
    format!("{base_url}{base_url_path}")
}

/// 当前时刻（epoch ms）。CLI 侧只为呈现「剩余分钟」，精度无要求。
fn chrono_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// cdp 的单对象 kv：键名与 `CdpEndpoint` JSON 字段一致（两模式无信息差）。
fn cdp_kv_pairs(endpoint: &CdpEndpoint) -> Vec<(String, String)> {
    vec![
        ("instanceId".into(), endpoint.instance_id.clone()),
        ("host".into(), endpoint.host.clone()),
        ("port".into(), endpoint.port.to_string()),
        ("httpUrl".into(), endpoint.http_url.clone()),
        (
            "webSocketUrl".into(),
            endpoint
                .web_socket_url
                .clone()
                .unwrap_or_else(|| "-".into()),
        ),
    ]
}

/// `chrome-host instance proxy-stats <ID|NAME> [--limit N] [--kind KINDS]`：代理归因观测。
/// quiet：每行 `ts\tkind\tmethod\tstatus\thost\turl`；json：服务端完整响应；
/// table：运行态/证据边界摘要 + HOSTS HITS 表 + LOGS 表（URL 截断 60 列）。
/// `--kind` 原样透传（服务端校验并过滤，非法值 400 → exit 7）；输出为过滤后结果。
fn proxy_stats(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    limit: Option<usize>,
    kind: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let id = resolve_instance_ref(client, id)?;
    let resp = client.instance_proxy_stats(&id, limit, kind)?;
    print_out(&out, proxy_stats_out(&resp, &out));
    Ok(())
}

/// proxy-stats 三态纯函数（单测直接断言）
fn proxy_stats_out(resp: &serde_json::Value, out: &OutputCtx) -> PageOut {
    let logs = resp
        .get("logs")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if out.quiet {
        return PageOut::Quiet(
            logs.iter()
                .map(|e| {
                    let field = |k: &str| {
                        crate::cli::output::sanitize_line(
                            e.get(k).and_then(|v| v.as_str()).unwrap_or("-"),
                        )
                    };
                    let status = e
                        .get("status")
                        .and_then(|v| v.as_u64())
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into());
                    format!(
                        "{}\t{}\t{}\t{}\t{}\t{}",
                        field("ts"),
                        field("kind"),
                        field("method"),
                        status,
                        field("host"),
                        field("url")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if out.json {
        return PageOut::Json(resp.clone());
    }
    let meta = resp.get("meta").cloned().unwrap_or(serde_json::Value::Null);
    let meta_line = format!(
        "meta: dropped={} capacity={} persisted={} persistedLines={} truncatedLines={}",
        meta.get("dropped").and_then(|v| v.as_u64()).unwrap_or(0),
        meta.get("capacity").and_then(|v| v.as_u64()).unwrap_or(0),
        meta.get("persisted").and_then(|v| v.as_bool()).unwrap_or(false),
        meta.get("persistedLines").and_then(|v| v.as_u64()).unwrap_or(0),
        meta.get("truncatedLines").and_then(|v| v.as_u64()).unwrap_or(0),
    );
    let summary = format!(
        "instanceId: {}\nrunning: {}\nproxyPort: {}\n{}",
        resp.get("instanceId").and_then(|v| v.as_str()).unwrap_or("-"),
        resp.get("running").and_then(|v| v.as_bool()).unwrap_or(false),
        resp.get("proxyPort")
            .and_then(|v| v.as_u64())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        meta_line,
    );
    let hit_rows: Vec<TableRow> = resp
        .get("hostsHits")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|h| TableRow {
            id: h.get("host").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
            cells: vec![
                h.get("host").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                h.get("configuredIp").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                h.get("lastPeerAddr").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                h.get("hits").and_then(|v| v.as_u64()).unwrap_or(0).to_string(),
                h.get("lastHitAt").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
            ],
            json: h,
        })
        .collect();
    let log_rows: Vec<TableRow> = logs
        .iter()
        .map(|e| TableRow {
            id: e.get("ts").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
            cells: vec![
                e.get("ts").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                e.get("kind").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                e.get("method").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                e.get("status")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".into()),
                e.get("host").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
                truncate(e.get("url").and_then(|v| v.as_str()).unwrap_or("-"), 60),
                e.get("durationMs")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".into()),
                e.get("error").and_then(|v| v.as_str()).unwrap_or("-").to_string(),
            ],
            json: e.clone(),
        })
        .collect();
    let text = format!(
        "{summary}\nHOSTS HITS\n{}\nLOGS\n{}",
        super::output::list_table_string(
            &["HOST", "CONFIGURED_IP", "PEER_ADDR", "HITS", "LAST_HIT"],
            &hit_rows
        ),
        super::output::list_table_string(
            &["TS", "KIND", "METHOD", "STATUS", "HOST", "URL", "MS", "ERROR"],
            &log_rows
        ),
    );
    PageOut::Text(text)
}

/// `chrome-host instance proxy-logs clear <ID|NAME> [--yes]`：清空实例代理日志。
/// 动作前确认（遵循危险操作闸门：非交互环境需 --yes；先解析 name 再确认）
fn proxy_logs_clear(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    sub_yes: bool,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let yes = sub_yes || globals.yes;
    let id = resolve_instance_ref(client, id)?;
    if !yes {
        confirm_or_yes(
            globals,
            &format!("清空实例 {id} 的代理日志（内存环 + 落盘文件），继续?"),
        )?;
    }
    let resp = client.instance_proxy_logs_clear(&id)?;
    if out.quiet {
        out.print_id(&id);
    } else if out.json {
        out.render_kv(&[], resp);
    } else {
        out.render_text("ok".to_string());
    }
    Ok(())
}

/// `chrome-host instance delete <id> [--yes]`：确认流 + 409 复合编排。
///
/// 409 编排（服务端语义 `INSTANCE_ALREADY_RUNNING` = 运行中实例不允许直接删除）：
/// - `--yes`：直接 stop → 重试 DELETE；
/// - 交互 TTY：增量确认「实例运行中，先停止并删除?」后 stop → 重试；
/// - 非 TTY 无 `--yes`：已在第一步确认流被拦（exit 2），此分支兜底防御，绝不静默级联；
/// - stop 或重试 DELETE 失败 → 错误原样上抛（保留 409/运行时语义，绝不 SIGKILL 兜底）。
///
/// 顺序（F-J-12）：**只读解析先于授权**——`resolve_instance_ref` 对 `ins_` 前缀零请求，
/// 对 name 只发一次 GET /instances（无副作用）；交互用户输入 y 之前就知道 name 不唯一
/// （exit 2 列候选）/不存在（exit 3），不再「问一次 y 后才被告知」；确认文案带解析后的
/// 真实 id。写请求（DELETE/stop）仍在授权之后。非 TTY 无 `--yes` 的副作用：name 不存在
/// 从 exit 2「需要 --yes」变为 exit 3「重新 list 核对 id」——name 错是资源问题而非授权
/// 问题，语义更准（CLI.md 已注明）。
fn delete(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    sub_yes: bool,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    // 子命令级 --yes 与全局 --yes 等效：任一放行即跳过确认流
    let yes = sub_yes || globals.yes;

    // 只读解析在确认之前（理由见函数注释）；确认文案带解析后的 id
    let id = resolve_instance_ref(client, id)?;

    // 顺序决策同 env delete（why 确认在写请求之前）：若先 DELETE 再在 409 分支补确认，
    // 交互用户会被连问两次（「删除?」→ 409 →「停止并删除?」），体验割裂；先确认 +
    // 缺 --yes 即拦（exit 2）保证写请求发出前完成全部授权，409 后的二次确认只承载
    // 「停止实例」这一增量语义，不重复问删除。
    if !yes {
        confirm_or_yes(
            globals,
            &format!("删除实例 {id} 将同时删除其 profile 数据，继续?"),
        )?;
    }

    match client.instance_delete(&id) {
        Ok(()) => {}
        // 原 409 错误在此臂不透传：确认流取消 → exit 2「已取消」，否则 stop 后重试
        // DELETE（失败原样上抛），都携带比原始 409 更明确的终态信息
        Err(CliError::Api {
            status: 409, code, ..
        }) if code == "INSTANCE_ALREADY_RUNNING" => {
            if yes {
                // 已显式授权级联操作（stop → delete）
            } else if std::io::stdin().is_terminal() {
                confirm_or_yes(globals, "实例运行中，先停止并删除?")?;
            } else {
                // 正常流程不可达：非 TTY 无 --yes 已在第一步被拦。保留兜底：
                // 极端时序（如确认后终端被挂起转后台）下也绝不静默执行级联停止
                return Err(CliError::Local(
                    "实例运行中，非交互环境需要 --yes 才能停止并删除".into(),
                ));
            }
            client.instance_stop(&id)?;
            client.instance_delete(&id)?;
        }
        Err(err) => return Err(err),
    }

    if out.quiet {
        out.print_id(&id);
    }
    Ok(())
}
