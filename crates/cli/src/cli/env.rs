//! env 命令组 —— 命令层模式样板（其余命令组照此结构实现）。
//!
//! 固定 handler 结构：构造 [`OutputCtx`] → 调 [`AgentClient`] → 渲染，三步之外无他物。
//! 本文件禁止出现 reqwest / StatusCode 等 HTTP 细节（铁律见 client.rs 模块注释）；
//! 唯一例外是请求 body 允许用 serde_json 组装 —— PATCH「传入才更新、置空传 null」
//! 的语义映射必须发生在参数侧（client.rs 不收长参数表，见其 env_patch 注释）。

use std::io::IsTerminal;

use clap::Subcommand;

use super::confirm_or_yes;
use super::output::{OutputCtx, TableRow};
use super::GlobalArgs;
use crate::client::{AgentClient, EnvHostsInput};
use crate::error::CliError;
use crate::model::{AppEvent, EnvStatus, Environment, EnvironmentSummary, HostsSourceType};

/// env 子命令树。
#[derive(Debug, Subcommand)]
pub enum EnvCommands {
    /// 列出全部环境
    #[command(about = "列出全部环境")]
    List,

    /// 查看环境详情
    #[command(about = "查看环境详情")]
    Get {
        /// 环境 id
        id: String,
    },

    /// 创建环境
    #[command(about = "创建环境")]
    Create {
        /// 环境名称
        name: String,
        /// hosts 源类型（local / remote；缺省推导：传了 --hosts-url → remote，否则 local）
        #[arg(long, value_name = "local|remote")]
        hosts_source_type: Option<String>,
        /// remote 源：hosts 格式文本的 http(s) URL（创建时拉一次校验；实例启动时现拉）
        #[arg(long, value_name = "URL")]
        hosts_url: Option<String>,
        /// local 源：hosts 文本（与 --hosts-file 二选一）
        #[arg(long, value_name = "TEXT")]
        hosts_text: Option<String>,
        /// local 源：从文件读 hosts 文本（与 --hosts-text 二选一）
        #[arg(long, value_name = "PATH")]
        hosts_file: Option<String>,
        /// 图标路径（可省略）
        #[arg(long, value_name = "PATH")]
        icon: Option<String>,
        /// 登录态回写策略：off / first-login / always（缺省 first-login）
        #[arg(long, value_name = "POLICY")]
        session_capture: Option<String>,
        /// 环境身份色：g1..g8；auto = 自动按环境 id 派生（缺省 auto）
        #[arg(long, value_name = "g1..g8|auto")]
        color: Option<String>,
    },

    /// 更新环境（只更新传入的 flag；值为空串表示显式置空）
    #[command(about = "更新环境（只更新传入的 flag；值为空串表示显式置空）")]
    Update {
        /// 环境 id
        id: String,
        /// 新名称
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// hosts 源类型（local / remote）；空串 → 回退缺省 remote
        #[arg(long, value_name = "local|remote")]
        hosts_source_type: Option<String>,
        /// remote 源 URL；空串显式置空
        #[arg(long, value_name = "URL")]
        hosts_url: Option<String>,
        /// local 源 hosts 文本；空串显式置空（与 --hosts-file 二选一）
        #[arg(long, value_name = "TEXT")]
        hosts_text: Option<String>,
        /// local 源：从文件读 hosts 文本；空串显式置空（与 --hosts-text 二选一）
        #[arg(long, value_name = "PATH")]
        hosts_file: Option<String>,
        /// 图标路径；空串显式置空
        #[arg(long, value_name = "PATH")]
        icon: Option<String>,
        /// 附加启动参数；空串显式置空
        #[arg(long, value_name = "ARGS")]
        startup_args: Option<String>,
        /// 实例常驻保留（true/false）
        #[arg(long, value_name = "BOOL", value_parser = clap::value_parser!(bool))]
        keep_alive: Option<bool>,
        /// 登录态回写策略：off / first-login / always
        #[arg(long, value_name = "POLICY")]
        session_capture: Option<String>,
        /// 环境身份色：g1..g8；auto = 显式置空回自动派生，其它值透传服务端校验
        #[arg(long, value_name = "g1..g8|auto")]
        color: Option<String>,
    },

    /// hosts 源操作
    #[command(about = "hosts 源操作")]
    Hosts {
        #[command(subcommand)]
        command: HostsCommands,
    },

    /// 删除环境（同时删除其实例数据；有运行中实例时先停止）
    #[command(about = "删除环境（同时删除其实例数据；有运行中实例时先停止）")]
    Delete {
        /// 环境 id
        id: String,
        /// 跳过确认（非交互环境必需）
        #[arg(long)]
        yes: bool,
    },

    /// 查看环境活动事件流
    #[command(about = "查看环境活动事件流")]
    Activity {
        /// 环境 id
        id: String,
        /// 返回条数上限（1–200；缺省 50 与服务端一致，越界值由服务端 clamp，CLI 不做本地校验）
        #[arg(long, value_name = "N")]
        limit: Option<i64>,
    },

    /// 查看环境实例状态计数
    #[command(about = "查看环境实例状态计数")]
    Status {
        /// 环境 id
        id: String,
    },

    /// 查看会话身份层（策略/当前代/Cookie 数/历史代）
    #[command(about = "查看会话身份层（策略/当前代/Cookie 数/历史代）")]
    Session {
        /// 环境 id
        id: String,
    },

    /// 回滚会话保险库到指定历史代（仅回滚 Cookie 层；文件快照保留当前）
    #[command(about = "回滚会话保险库到指定历史代（仅回滚 Cookie 层；文件快照保留当前）")]
    SessionRestore {
        /// 环境 id
        id: String,
        /// 要回滚到的历史代（env session 可查）
        generation: i64,
    },
}

/// `env hosts` 子命令树。
#[derive(Debug, Subcommand)]
pub enum HostsCommands {
    /// 重拉 remote hosts 并热更新运行中实例（local 源 → 400）
    #[command(about = "重拉 remote hosts 并热更新运行中实例（local 源 → 400）")]
    Refresh {
        /// 环境 id（直通服务端按 id 查找，不支持前缀/名称）
        id: String,
    },
}

/// env 组分发入口（main.rs dispatch 的唯一调用点）。
pub fn run(cmd: &EnvCommands, globals: &GlobalArgs, client: &AgentClient) -> Result<(), CliError> {
    match cmd {
        EnvCommands::List => list(globals, client),
        EnvCommands::Get { id } => get(globals, client, id),
        EnvCommands::Create {
            name,
            hosts_source_type,
            hosts_url,
            hosts_text,
            hosts_file,
            icon,
            session_capture,
            color,
        } => create(
            globals,
            client,
            name,
            hosts_source_type.as_deref(),
            hosts_url.as_deref(),
            hosts_text.as_deref(),
            hosts_file.as_deref(),
            icon.as_deref(),
            session_capture.as_deref(),
            color.as_deref(),
        ),
        EnvCommands::Update {
            id,
            name,
            hosts_source_type,
            hosts_url,
            hosts_text,
            hosts_file,
            icon,
            startup_args,
            keep_alive,
            session_capture,
            color,
        } => update(
            globals,
            client,
            id,
            name.as_deref(),
            hosts_source_type.as_deref(),
            hosts_url.as_deref(),
            hosts_text.as_deref(),
            hosts_file.as_deref(),
            icon.as_deref(),
            startup_args.as_deref(),
            *keep_alive,
            session_capture.as_deref(),
            color.as_deref(),
        ),
        EnvCommands::Hosts { command } => match command {
            HostsCommands::Refresh { id } => hosts_refresh(globals, client, id),
        },
        EnvCommands::Delete { id, yes } => delete(globals, client, id, *yes),
        EnvCommands::Activity { id, limit } => activity(globals, client, id, *limit),
        EnvCommands::Status { id } => status(globals, client, id),
        EnvCommands::Session { id } => session(globals, client, id),
        EnvCommands::SessionRestore { id, generation } => {
            session_restore(globals, client, id, *generation)
        }
    }
}

/// `env activity` 的 `--limit` 缺省值：与服务端缺省一致；服务端对显式传入值会
/// clamp 到 [1, 200]，CLI 不重复校验（服务端是唯一校验源，沿 settings 同款透传原则）。
const ACTIVITY_DEFAULT_LIMIT: i64 = 50;

/// `chrome-host env activity <id> [--limit n]`：环境活动事件流（只读）。
///
/// table 列集冻结：TIME LEVEL EVENT TARGET MESSAGE。
/// TIME 输出原始 epoch 毫秒、不转可读时间（why）：① chrono 不在依赖清单，
/// 不为本地格式化加依赖；② json 模式输出的同样是原始毫秒值——两模式
/// 展示同一原始值、无信息差，可读化交给消费侧（jq / date）。
/// TARGET = targetId，空值显示 `-`（占位仅 table 模式，json 原样保留 null）。
fn activity(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    limit: Option<i64>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let events: Vec<AppEvent> = client.env_activity(id, limit.unwrap_or(ACTIVITY_DEFAULT_LIMIT))?;
    let rows: Vec<TableRow> = events
        .iter()
        .map(|e| TableRow {
            // quiet 的既有契约是列表类命令「每行一个 id」，但 AppEvent 无业务 id 字段
            // ——取 ts 作行标识：事件流里时间戳（epoch ms）即该条事件的锚点，脚本仍可
            // 按行捕获。这是 quiet 语义在无 id 数据上的最小妥协，不为此新开输出形态。
            id: e.ts.to_string(),
            cells: vec![
                e.ts.to_string(),
                e.level.clone(),
                e.event.clone(),
                e.target_id.clone().unwrap_or_else(|| "-".into()),
                e.message.clone(),
            ],
            json: serde_json::to_value(e).expect("纯数据 DTO 的序列化不会失败"),
        })
        .collect();
    // 空事件流：render_list 的 table 分支输出 (empty) 占位、json 分支输出 []
    out.render_list(&["TIME", "LEVEL", "EVENT", "TARGET", "MESSAGE"], &rows);
    Ok(())
}

/// `chrome-host env status <id>`：环境实例状态计数视图（只读）。
///
/// kv 键名与 JSON 字段一致（camelCase 原样，两模式无信息差）；total/running/
/// starting/stopped/error 是服务端嵌套 counts 对象的平面展开，单对象 kv 风格与
/// `env get` 一致（该命令定位是计数速览，嵌套结构在 json 模式仍原样保留）。
fn status(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let status: EnvStatus = client.env_status(id)?;
    let counts = &status.instances;
    out.render_kv(
        &[
            ("environmentId".into(), status.environment_id.clone()),
            ("total".into(), counts.total.to_string()),
            ("running".into(), counts.running.to_string()),
            ("starting".into(), counts.starting.to_string()),
            ("stopped".into(), counts.stopped.to_string()),
            ("error".into(), counts.error.to_string()),
        ],
        serde_json::to_value(&status).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host env list`。table 列集：
/// ID NAME HOSTS-SOURCE COLOR RUNNING TOTAL（HOSTS-SOURCE：local / remote / `-`；
/// COLOR：g1..g8 / `auto`）；
/// json 模式输出 EnvironmentSummary 数组原样；quiet 模式每行一个 id。
fn list(globals: &GlobalArgs, client: &AgentClient) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let summaries: Vec<EnvironmentSummary> = client.env_list()?;
    let rows: Vec<TableRow> = summaries
        .iter()
        .map(|s| TableRow {
            id: s.environment.id.clone(),
            cells: vec![
                s.environment.id.clone(),
                s.environment.name.clone(),
                // `-` 仅是 table 模式的占位显示；json 原样保留 null（两模式无信息差）
                hosts_source_label(&s.environment),
                s.environment.color.clone().unwrap_or_else(|| "auto".into()),
                s.running_instances.to_string(),
                s.total_instances.to_string(),
            ],
            // json 字段 = 该行完整 JSON：DTO 的 serde 属性两侧一致，序列化是恒等往返，
            // 即服务端原样（含 CJK 原文）
            json: serde_json::to_value(s).expect("纯数据 DTO 的序列化不会失败"),
        })
        .collect();
    out.render_list(&["ID", "NAME", "HOSTS-SOURCE", "COLOR", "RUNNING", "TOTAL"], &rows);
    Ok(())
}

/// `chrome-host env get <id>`：单对象渲染 —— json 原样；table 模式 key: value。
/// quiet 对单对象无冻结语义（见 output.rs render_kv 注释），按缺省 kv 输出。
fn get(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let env = client.env_get(id)?;
    out.render_kv(
        &env_kv_pairs(&env),
        serde_json::to_value(&env).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// env get / create / update 共用的单对象 key: value 对，键名与 JSON 字段一致
/// （两模式无信息差）。
/// 时间戳输出原始 epoch 毫秒：chrono 不在依赖清单（不为本地格式化加依赖），
/// 且服务端 created_at/updated_at 本就是毫秒值（domain/environment.rs）。
/// hostsLocalText 是多行文本：kv 一行一个值，换行会破坏 table 对齐，显示为
/// `<N 行>` 摘要（完整内容 json 模式原样）。
fn env_kv_pairs(env: &Environment) -> Vec<(String, String)> {
    vec![
        ("id".into(), env.id.clone()),
        ("name".into(), env.name.clone()),
        ("hostsSourceType".into(), hosts_source_type_label(env).to_string()),
        (
            "hostsLocalText".into(),
            env.hosts_local_text
                .as_ref()
                .map(|t| format!("<{} 行>", t.lines().count()))
                .unwrap_or_else(|| "-".into()),
        ),
        (
            "hostsSourceUrl".into(),
            env.hosts_source_url.clone().unwrap_or_else(|| "-".into()),
        ),
        ("icon".into(), env.icon.clone().unwrap_or_else(|| "-".into())),
        (
            "color".into(),
            env.color.clone().unwrap_or_else(|| "auto".into()),
        ),
        ("keepAlive".into(), env.keep_alive.to_string()),
        (
            "sessionCapture".into(),
            env.session_capture.clone().unwrap_or_else(|| "first-login".into()),
        ),
        ("createdAt".into(), env.created_at.to_string()),
        ("updatedAt".into(), env.updated_at.to_string()),
    ]
}

/// list 列的 HOSTS-SOURCE 单元格：配置了有效源 → 类型（local/remote），否则 `-`。
/// 「有效源」按服务端派生规则（Environment::hosts_source）同款判断：类型对应字段非空。
/// 行为放命令层不放 model.rs（该文件零方法铁律）。
fn hosts_source_label(env: &Environment) -> String {
    let kind = hosts_source_type(env);
    let configured = match kind {
        HostsSourceType::Local => env.hosts_local_text.as_deref().is_some_and(|t| !t.trim().is_empty()),
        HostsSourceType::Remote => env.hosts_source_url.as_deref().is_some_and(|t| !t.trim().is_empty()),
        HostsSourceType::Unknown => false,
    };
    if configured { hosts_source_type_label_inner(kind).to_string() } else { "-".into() }
}

/// kv 行的类型标签（不判断是否配置了源，原样展示类型）
fn hosts_source_type_label(env: &Environment) -> &'static str {
    hosts_source_type_label_inner(hosts_source_type(env))
}

/// 服务端类型缺省（旧服务端无 hostsSourceType 字段）时恒按 remote 显示：服务端 `HostsSourceType::default()`
/// 与 DB 列默认都是 remote，且该列与 `HostsSourceType::Local` 同一提交引入——旧服务端不存在 local
/// 环境。此前按 url 有无推导（无 url → local）会让存量 remote 环境显示成与服务端相反的类型
fn hosts_source_type(env: &Environment) -> HostsSourceType {
    env.hosts_source_type.unwrap_or(HostsSourceType::Remote)
}

fn hosts_source_type_label_inner(kind: HostsSourceType) -> &'static str {
    match kind {
        HostsSourceType::Local => "local",
        HostsSourceType::Remote => "remote",
        HostsSourceType::Unknown => "unknown",
    }
}

/// `chrome-host env create <name>`：POST /environments；quiet 只输出新 env_id。
#[allow(clippy::too_many_arguments)] // 参数与 clap flag 一一对应；为消参数再造 struct 会引入第二份字段表（漂移面）
fn create(
    globals: &GlobalArgs,
    client: &AgentClient,
    name: &str,
    hosts_source_type: Option<&str>,
    hosts_url: Option<&str>,
    hosts_text: Option<&str>,
    hosts_file: Option<&str>,
    icon: Option<&str>,
    session_capture: Option<&str>,
    color: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let hosts_text = resolve_local_text(hosts_text, hosts_file)?;
    // `auto` = 自动派生（body 发 null）；其它值（含空串）原样透传服务端白名单校验
    let color = color.filter(|c| *c != "auto");
    let env = client.env_create(EnvHostsInput {
        kind: hosts_source_type,
        url: hosts_url,
        text: hosts_text.as_deref(),
        icon,
        session_capture,
        color,
        name,
    })?;
    if out.quiet {
        out.print_id(&env.id);
        return Ok(());
    }
    out.render_kv(
        &env_kv_pairs(&env),
        serde_json::to_value(&env).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host env update <id>`：只把用户传入的 flag 放进 PATCH body。
///
/// PATCH 语义锚定（src-tauri/src/domain/environment.rs `UpdateEnvironmentInput`）：
/// - 字段缺省 = 不更新（`#[serde(default)]` 的 `Option<T>`）；
/// - `Some(None)` = 显式置空（服务端自定义反序列化接受 `"x" | null`）。
///
/// CLI 侧映射约定：flag 未传 → 字段不出现在 body；flag 传了空串（`--xxx ""`）→
/// JSON `null` → 服务端 `Some(None)` → 置空；其余传值原样。
#[allow(clippy::too_many_arguments)] // 参数与 clap flag 一一对应；为消参数再造 struct 会引入第二份字段表（漂移面）
fn update(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    name: Option<&str>,
    hosts_source_type: Option<&str>,
    hosts_url: Option<&str>,
    hosts_text: Option<&str>,
    hosts_file: Option<&str>,
    icon: Option<&str>,
    startup_args: Option<&str>,
    keep_alive: Option<bool>,
    session_capture: Option<&str>,
    color: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let mut body = serde_json::Map::new();
    if let Some(v) = name {
        body.insert("name".into(), serde_json::Value::String(v.to_string()));
    }
    if let Some(v) = hosts_source_type {
        body.insert("hostsSourceType".into(), nullable(v));
    }
    if let Some(v) = hosts_url {
        body.insert("hostsSourceUrl".into(), nullable(v));
    }
    if let Some(v) = resolve_local_text(hosts_text, hosts_file)? {
        body.insert("hostsLocalText".into(), nullable(&v));
    }
    if let Some(v) = icon {
        body.insert("icon".into(), nullable(v));
    }
    if let Some(v) = startup_args {
        body.insert("startupArgs".into(), nullable(v));
    }
    if let Some(v) = keep_alive {
        body.insert("keepAlive".into(), serde_json::Value::Bool(v));
    }
    if let Some(v) = session_capture {
        body.insert("sessionCapture".into(), serde_json::Value::String(v.to_string()));
    }
    if let Some(v) = color {
        // 只认 `auto` 为显式置空（null）；其它值（含空串）透传服务端校验，不做本地兜底
        body.insert(
            "color".into(),
            if v == "auto" {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(v.to_string())
            },
        );
    }

    let env = client.env_patch(id, serde_json::Value::Object(body))?;
    if out.quiet {
        // update 属变更类命令，quiet 输出主实体 id（与 create/delete 同约定）
        out.print_id(&env.id);
        return Ok(());
    }
    out.render_kv(
        &env_kv_pairs(&env),
        serde_json::to_value(&env).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// PATCH 可空字符串字段的 CLI → JSON 映射：空串 → `null`（显式置空，对应服务端
/// `Some(None)`），否则原值。
fn nullable(v: &str) -> serde_json::Value {
    if v.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(v.to_string())
    }
}

/// `--hosts-text` / `--hosts-file` 二选一：两个都传 → exit 2（不精测哪个优先，
/// 多行文本从 shell 传与从文件传同时出现几乎必是误操作）；都没传 → None。
/// `--hosts-file ""` 与 `--hosts-text ""` 语义对齐：空串 = 显式置空（Some("")）
/// 走 nullable → null，而不是「去读空路径」报一个难懂的 NotFound。
fn resolve_local_text(
    text: Option<&str>,
    file: Option<&str>,
) -> Result<Option<String>, CliError> {
    match (text, file) {
        (Some(_), Some(_)) => Err(CliError::Local(
            "--hosts-text 与 --hosts-file 只能传一个".into(),
        )),
        (Some(t), None) => Ok(Some(t.to_string())),
        (None, Some("")) => Ok(Some(String::new())),
        (None, Some(path)) => std::fs::read_to_string(path)
            .map(Some)
            .map_err(|e| CliError::Local(format!("读取 hosts 文件失败 {path}: {e}"))),
        (None, None) => Ok(None),
    }
}

/// `chrome-host env hosts refresh <id>`：POST /environments/{id}/hosts/refresh。
/// 服务端对 local 源返回 400 HOSTS_SOURCE_INVALID（原样透传为 exit 7 + 错误体）。
/// quiet 输出 environmentId（变更类命令主实体 id 约定）。
fn hosts_refresh(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let r = client.env_hosts_refresh(id)?;
    if out.quiet {
        out.print_id(&r.environment_id);
        return Ok(());
    }
    out.render_kv(
        &[
            ("environmentId".into(), r.environment_id.clone()),
            ("rules".into(), r.rules.to_string()),
            (
                "updatedInstances".into(),
                if r.updated_instances.is_empty() {
                    "-".into()
                } else {
                    r.updated_instances.join(",")
                },
            ),
            (
                "skippedInstances".into(),
                if r.skipped_instances.is_empty() {
                    "-".into()
                } else {
                    format!("{}（启动时无 hosts，需 instance restart）", r.skipped_instances.join(","))
                },
            ),
        ],
        serde_json::to_value(&r).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host env delete <id> [--yes]`：确认流 + 409 复合编排。
///
/// 409 编排（服务端语义 `ENVIRONMENT_HAS_RUNNING_INSTANCES` = 有运行中实例必须先停）：
/// - `--yes`：直接 stop-all → 重试 DELETE；
/// - 交互 TTY：增量确认「停止全部并删除?」后 stop-all → 重试；
/// - 非 TTY 无 `--yes`：已在第一步确认流被拦（exit 2），此分支兜底防御，绝不静默级联；
/// - stop-all 或重试 DELETE 失败 → 错误原样上抛（保留 409/运行时语义，绝不 SIGKILL 兜底）。
fn delete(globals: &GlobalArgs, client: &AgentClient, id: &str, sub_yes: bool) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    // 子命令级 --yes 与全局 --yes 等效：任一放行即跳过确认流
    let yes = sub_yes || globals.yes;

    // 顺序决策（why 确认在请求之前）：若先 DELETE 再在 409 分支补确认，交互用户会被
    // 连问两次（「删除?」→ 409 →「停止并删除?」），体验割裂；且非交互场景会在许可
    // 校验完成前就发出请求。先确认 + 缺 --yes 即拦（exit 2）保证：请求发出前完成全部
    // 授权；409 后的二次确认只承载「停止实例」这一增量语义，不重复问删除。
    if !yes {
        confirm_or_yes(globals, "删除环境将同时删除其全部实例数据，继续?")?;
    }

    match client.env_delete(id) {
        Ok(()) => {}
        // 原 409 错误在此臂不透传：确认流取消 → exit 2「已取消」，否则重试 DELETE
        // （重试失败原样上抛），都携带比原始 409 更明确的终态信息
        Err(CliError::Api { status: 409, code, .. })
            if code == "ENVIRONMENT_HAS_RUNNING_INSTANCES" =>
        {
            if yes {
                // 已显式授权级联操作
            } else if std::io::stdin().is_terminal() {
                confirm_or_yes(globals, "环境有运行中实例，停止全部并删除?")?;
            } else {
                // 正常流程不可达：非 TTY 无 --yes 已在第一步被拦。保留兜底：
                // 极端时序（如确认后终端被挂起转后台）下也绝不静默执行级联停止
                return Err(CliError::Local(
                    "环境存在运行中实例，非交互环境需要 --yes 才能停止全部实例并删除".into(),
                ));
            }
            client.env_stop_all(id)?;
            client.env_delete(id)?;
        }
        Err(err) => return Err(err),
    }

    if out.quiet {
        out.print_id(id);
    }
    Ok(())
}

/// `chrome-host env session <ID>`：会话身份层状态。
/// table/kv：当前代五行 + 历史代计数；json：顶层 SessionStatus 对象（history 数组完整保留，
/// 不用 render_list——那会把 json 输出变成 TableRow 数组，对 agent 不友好）。
fn session(globals: &GlobalArgs, client: &AgentClient, id: &str) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let s = client.session_status(id)?;
    if out.quiet {
        out.print_id(&s.environment_id);
        return Ok(());
    }
    out.render_kv(
        &vec![
            ("environmentId".into(), s.environment_id.clone()),
            ("policy".into(), s.policy.clone()),
            ("generation".into(), s.generation.to_string()),
            ("cookieCount".into(), s.cookie_count.to_string()),
            (
                "exportedAt".into(),
                s.exported_at.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            ),
            (
                "sourceInstanceId".into(),
                s.source_instance_id.clone().unwrap_or_else(|| "-".into()),
            ),
            ("historyGenerations".into(), s.history.len().to_string()),
        ],
        serde_json::to_value(&s).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host env session-restore <ID> <GEN>`：回滚保险库到历史代。
/// 可逆（旧当前自动入档，restore 回去即可），不做确认流。
fn session_restore(
    globals: &GlobalArgs,
    client: &AgentClient,
    id: &str,
    generation: i64,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let s = client.session_restore(id, generation)?;
    if out.quiet {
        out.print_id(&s.environment_id);
        return Ok(());
    }
    out.render_kv(
        &vec![
            ("environmentId".into(), s.environment_id.clone()),
            ("generation".into(), s.generation.to_string()),
            ("cookieCount".into(), s.cookie_count.to_string()),
            (
                "sourceInstanceId".into(),
                s.source_instance_id.clone().unwrap_or_else(|| "-".into()),
            ),
        ],
        serde_json::to_value(&s).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(type_: Option<HostsSourceType>, url: Option<&str>) -> Environment {
        Environment {
            id: "env_1".into(),
            name: "e".into(),
            hosts_source_type: type_,
            hosts_local_text: None,
            hosts_source_url: url.map(str::to_string),
            icon: None,
            startup_args: None,
            keep_alive: false,
            session_capture: None,
            color: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    /// 旧服务端（无 hostsSourceType 字段）的环境必然是 remote：服务端 default 与 DB 列默认
    /// 都是 remote，local 变体与该列同一提交引入。此前按 url 有无推导，存量 remote 环境
    /// （url 为空）会被显示成 local——与服务端相反（F-B-07）
    #[test]
    fn missing_type_falls_back_to_remote() {
        let no_url = env_with(None, None);
        assert_eq!(hosts_source_type(&no_url), HostsSourceType::Remote);
        assert_eq!(hosts_source_type_label(&no_url), "remote", "env get 行按 remote 显示");
        assert_eq!(hosts_source_label(&no_url), "-", "未配源 list 列仍为 -");
        let with_url = env_with(None, Some("http://cfg.example.com/hosts"));
        assert_eq!(hosts_source_label(&with_url), "remote", "有 url 的 remote 不退化为 -");

        // 新服务端显式类型不受影响
        let local = env_with(Some(HostsSourceType::Local), None);
        assert_eq!(hosts_source_type_label(&local), "local");
        let unknown = env_with(Some(HostsSourceType::Unknown), Some("http://x/hosts"));
        assert_eq!(hosts_source_label(&unknown), "-", "Unknown 保留给服务端未来新增类型");
    }
}
