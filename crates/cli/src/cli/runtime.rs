//! runtime 命令组 —— 浏览器内核（系统 Google Chrome）定位状态查询。
//!
//! 数据源唯一：GET /api/v1/kernel/status（client::kernel_status → [`KernelStatus`]）。
//! 0.8.0 起内核由 pinned Chrome for Testing 改为定位系统已安装的 Google Chrome，
//! 不再有下载/安装/取消，`runtime install` 及其轮询逻辑随之移除。
//!
//! `runtime list` 与 `runtime version` 同源同形：Chrome 是单二进制、无多版本表，
//! list 只是 version 的语义别名（列表位 vs 查询位），共享同一实现。

use clap::Subcommand;

use super::output::OutputCtx;
use super::GlobalArgs;
use crate::client::AgentClient;
use crate::error::CliError;
use crate::exit::ExitCode;
use crate::model::KernelStatus;

/// runtime 子命令树。
#[derive(Debug, Subcommand)]
pub enum RuntimeCommands {
    /// 当前内核状态（系统 Google Chrome 是否可定位：版本 / 路径 / 来源）
    #[command(about = "当前内核状态（系统 Google Chrome 是否可定位：版本 / 路径 / 来源）")]
    Version,

    /// 内核版本列表（单二进制无多版本表，详见 runtime version）
    #[command(about = "内核版本列表（单二进制无多版本表，详见 runtime version）")]
    List,
}

/// runtime 组分发入口（main.rs dispatch 的唯一调用点）。
/// 整组 handler 统一返回 `Result<ExitCode, CliError>`，末尾 `Ok(ExitCode::SUCCESS)`
/// 与 doctor 等显式带回 ExitCode 的组同型，main.rs 的 Runtime 臂零适配透传。
pub fn run(
    cmd: &RuntimeCommands,
    globals: &GlobalArgs,
    client: &AgentClient,
) -> Result<ExitCode, CliError> {
    match cmd {
        // 单二进制策略下 list 与 version 同数据源同渲染，
        // list 只是 version 的语义别名（列表位 vs 查询位）
        RuntimeCommands::Version | RuntimeCommands::List => version(globals, client),
    }
}

/// `chrome-host runtime version`（及 `runtime list`）。
///
/// table 模式先给一行人类可读摘要（「Chrome <版本>（来源：…）<路径>」或「未找到」），
/// 再逐键输出：键名用 JSON 字段的 camelCase 原样 —— 「两模式无信息差」的字面执行。
/// 四键：found/version/path/source。json 模式输出服务端 KernelStatus 原样。
/// 未找到不是进程错误（exit 0）：状态查询是如实汇报，调用方按 found 判定。
fn version(globals: &GlobalArgs, client: &AgentClient) -> Result<ExitCode, CliError> {
    let out = OutputCtx::from(globals);
    let status: KernelStatus = client.kernel_status()?;
    if !out.json {
        out.render_text(summary_line(&status));
    }
    out.render_kv(
        &status_kv_pairs(&status),
        serde_json::to_value(&status).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(ExitCode::SUCCESS)
}

/// 一行摘要：已定位 → 「Chrome <版本>（来源：settings|detected）<路径>」；
/// 未定位 → 「未找到 Google Chrome」。版本探测失败时省略版本段而非显示占位符
/// （摘要行给人看，"版本未知"比 "-" 更直白）
fn summary_line(status: &KernelStatus) -> String {
    if !status.found {
        return "未找到 Google Chrome".into();
    }
    let version = status.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
    let source = status.source.as_deref().unwrap_or("detected");
    let path = status.path.as_deref().unwrap_or("-");
    format!("Chrome{version}（来源：{source}）{path}")
}

/// KernelStatus → kv 对。bool 输出 true/false；Option 空值显示 `-`
/// （仅 table 占位，json 模式原样保留 null —— 两模式无信息差）。
fn status_kv_pairs(status: &KernelStatus) -> Vec<(String, String)> {
    vec![
        ("found".into(), status.found.to_string()),
        ("version".into(), status.version.clone().unwrap_or_else(|| "-".into())),
        ("path".into(), status.path.clone().unwrap_or_else(|| "-".into())),
        ("source".into(), status.source.clone().unwrap_or_else(|| "-".into())),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(version: Option<&str>, source: &str) -> KernelStatus {
        KernelStatus {
            found: true,
            path: Some("/usr/bin/google-chrome".into()),
            version: version.map(String::from),
            source: Some(source.into()),
        }
    }

    fn not_found() -> KernelStatus {
        KernelStatus { found: false, path: None, version: None, source: None }
    }

    /// kv 四键 camelCase 原样、顺序冻结：table 键与 json 字段零信息差
    #[test]
    fn kv_uses_camel_case_keys_in_frozen_order() {
        let pairs = status_kv_pairs(&found(Some("142.0.7444.60"), "detected"));
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["found", "version", "path", "source"]);
        assert_eq!(pairs[0], ("found".into(), "true".into()));
        assert_eq!(pairs[1], ("version".into(), "142.0.7444.60".into()));
    }

    /// Option 空值在 table 模式显示 `-`（json 模式保留 null，见 render_kv）
    #[test]
    fn kv_option_none_renders_dash() {
        let pairs = status_kv_pairs(&not_found());
        assert_eq!(pairs[0], ("found".into(), "false".into()));
        assert_eq!(pairs[1], ("version".into(), "-".into()));
        assert_eq!(pairs[2], ("path".into(), "-".into()));
        assert_eq!(pairs[3], ("source".into(), "-".into()));
    }

    /// 摘要行：已定位含版本 + 来源 + 路径；版本探测失败省略版本段；
    /// 未定位给固定文案（不显示路径占位）
    #[test]
    fn summary_line_shapes() {
        assert_eq!(
            summary_line(&found(Some("142.0.7444.60"), "detected")),
            "Chrome 142.0.7444.60（来源：detected）/usr/bin/google-chrome"
        );
        assert_eq!(
            summary_line(&found(Some("140.0.0.1"), "settings")),
            "Chrome 140.0.0.1（来源：settings）/usr/bin/google-chrome"
        );
        assert_eq!(
            summary_line(&found(None, "detected")),
            "Chrome（来源：detected）/usr/bin/google-chrome"
        );
        assert_eq!(summary_line(&not_found()), "未找到 Google Chrome");
    }
}
