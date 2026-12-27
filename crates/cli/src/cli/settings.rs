//! settings 命令组 —— 全局应用设置（GET / PUT /api/v1/settings）。
//!
//! 与 env / instance 组的本质差异（组级约定）：settings 是**全局单例资源**
//! —— 一个 Agent 实例只有一份设置，API 无 id 路由（`/api/v1/settings` 不带
//! `{id}` 段），因此本组没有 `<ID>` 位置参数；quiet 的「变更类命令输出主实体
//! id」契约在此退化为固定字面量（见 update 的 quiet 分支注释）。
//!
//! 校验边界：`--env-label-position` /
//! `--env-label-color` / `--start-url` / `--chrome-path` / `--upstream-proxy` /
//! `--instance-theme-color` / `--hosts-startup-policy` 一律透传，
//! CLI 不做本地校验。服务端是唯一校验源（src-tauri/src/application/
//! settings_service.rs：position / color 白名单 + start URL 空值合法、非空须 http(s)
//! 前缀 + chromePath 须为已存在文件 + upstreamProxy 须 http/socks5 且不指向运行中
//! 实例的代理端口），非法 → 400（INVALID_REQUEST / CHROME_PATH_INVALID /
//! UPSTREAM_PROXY_INVALID）→ exit 7。理由：CLI 重复实现校验会形成双源规则漂移 ——
//! 服务端调整白名单后，旧 CLI 会误拦本已合法的请求；透传则天然跟随服务端
//! 演进，无需发版同步。
//!
//! 固定 handler 结构与 env 组一致：构造 [`OutputCtx`] → 调 [`AgentClient`] →
//! 渲染，三步之外无他物；本文件禁止出现 reqwest / StatusCode 等 HTTP 细节
//! （铁律见 client.rs 模块注释），请求 body 允许用 serde_json 组装（「传入
//! flag 才进 body」的语义映射必须发生在参数侧，与 env update 同理）。

use clap::Subcommand;

use super::output::OutputCtx;
use super::GlobalArgs;
use crate::client::AgentClient;
use crate::error::CliError;
use crate::model::AppSettingsView;

/// settings 子命令树。
#[derive(Debug, Subcommand)]
pub enum SettingsCommands {
    /// 查看全局设置
    #[command(about = "查看全局设置")]
    Get,

    /// 更新全局设置（只更新传入的 flag；至少传一个）
    #[command(about = "更新全局设置（只更新传入的 flag；至少传一个）")]
    Update {
        /// 开发者模式（true/false）
        #[arg(long, value_name = "BOOL", value_parser = clap::value_parser!(bool))]
        developer_mode: Option<bool>,
        /// 环境标签位置（取值白名单由服务端定义，非法 → exit 7）
        #[arg(long, value_name = "POSITION")]
        env_label_position: Option<String>,
        /// 环境标签颜色（取值白名单由服务端定义，非法 → exit 7）
        #[arg(long, value_name = "COLOR")]
        env_label_color: Option<String>,
        /// 全局默认起始页；空串合法（= 未配置，启动打开 about:blank）
        #[arg(long, value_name = "URL")]
        start_url: Option<String>,
        /// 系统 Google Chrome 可执行文件路径；空串 = 自动探测（改后需重启应用生效）
        #[arg(long, value_name = "PATH")]
        chrome_path: Option<String>,
        /// 上游代理（http://host[:port] 或 socks5://host[:port]）；空串 = 直连。未命中 hosts 的
        /// 实例流量与 hosts 源拉取经它，命中 hosts 的流量永远直连映射 IP；保存即生效
        #[arg(long, value_name = "URL")]
        upstream_proxy: Option<String>,
        /// 实例主题色开关（on / off，白名单由服务端定义，非法 → exit 7）；off 时不追加强制主题
        /// 参数/不写 theme prefs（Profile 名、头像与系统色标照旧）
        #[arg(long, value_name = "STATE")]
        instance_theme_color: Option<String>,
        /// 远程 hosts 启动策略（strict / fallback-cache，取自白名单由服务端定义，非法 → exit 7）；
        /// strict（默认）= 失败即失败；fallback-cache = 失败时用实例上次规则快照降级启动
        #[arg(long, value_name = "POLICY")]
        hosts_startup_policy: Option<String>,
    },
}

/// settings 组分发入口（main.rs dispatch 的唯一调用点）。
pub fn run(
    cmd: &SettingsCommands,
    globals: &GlobalArgs,
    client: &AgentClient,
) -> Result<(), CliError> {
    match cmd {
        SettingsCommands::Get => get(globals, client),
        SettingsCommands::Update {
            developer_mode,
            env_label_position,
            env_label_color,
            start_url,
            chrome_path,
            upstream_proxy,
            instance_theme_color,
            hosts_startup_policy,
        } => update(
            globals,
            client,
            *developer_mode,
            env_label_position.as_deref(),
            env_label_color.as_deref(),
            start_url.as_deref(),
            chrome_path.as_deref(),
            upstream_proxy.as_deref(),
            instance_theme_color.as_deref(),
            hosts_startup_policy.as_deref(),
        ),
    }
}

/// get / update 共用的单对象 key: value 对，键名与 JSON 字段一致（camelCase
/// 原样，两模式无信息差）。唯一例外：`remoteAccessToken` **table 模式脱敏**
///（F-J-04：该令牌是远程接入 17891 监听器的唯一鉴权凭证，table 输出会进终端
/// scrollback / 录屏 / agent 转述；`--json` 保留明文——agent 取令牌配隧道是合法
/// 需求，经 [`serde_json::to_value`] 直出不经本函数）。空令牌显示 `-`（同其它空值）。
fn settings_kv_pairs(s: &AppSettingsView) -> Vec<(String, String)> {
    vec![
        ("developerMode".into(), s.developer_mode.to_string()),
        ("envLabelPosition".into(), s.env_label_position.clone()),
        ("envLabelColor".into(), s.env_label_color.clone()),
        ("defaultStartUrl".into(), s.default_start_url.clone()),
        ("remoteAccessEnabled".into(), s.remote_access_enabled.to_string()),
        ("remoteAccessSshTarget".into(), s.remote_access_ssh_target.clone()),
        (
            "remoteAccessToken".into(),
            mask_token(s.remote_access_token.as_str()),
        ),
        ("chromePath".into(), s.chrome_path.clone()),
        ("upstreamProxy".into(), s.upstream_proxy.clone()),
        ("instanceThemeColor".into(), s.instance_theme_color.clone()),
        ("hostsStartupPolicy".into(), s.hosts_startup_policy.clone()),
    ]
}

/// `remoteAccessToken` 的 table 占位（F-J-04）：非空 → 固定脱敏文案（不含令牌任何
/// 片段，防长度/前缀侧信道）；空 → `-`（同其它空值约定）。取真值走 `--json`。
fn mask_token(token: &str) -> String {
    if token.is_empty() {
        "-".into()
    } else {
        "***（已配置，经 GUI 复制；取值用 --json）".into()
    }
}

/// `chrome-host settings get`：读全局设置；json 模式输出 AppSettingsView 原样。
fn get(globals: &GlobalArgs, client: &AgentClient) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let settings = client.settings_get()?;
    out.render_kv(
        &settings_kv_pairs(&settings),
        serde_json::to_value(&settings).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// `chrome-host settings update`：只把传入 flag 组进 PUT body（serde_json::Map
/// 按需组装，env update 同款模式）。
///
/// 「一个 flag 都没传」在本地拦截（→ exit 2，请求不发出）：PUT 空 body 虽可被
/// 服务端解释为「无更新」，但对 CLI 调用方而言几乎必然是意图错误（flag 名打错
/// 会被 clap 拦截，能走到这里的空跑没有业务意义），显式报错优于静默成功。
fn update(
    globals: &GlobalArgs,
    client: &AgentClient,
    developer_mode: Option<bool>,
    env_label_position: Option<&str>,
    env_label_color: Option<&str>,
    start_url: Option<&str>,
    chrome_path: Option<&str>,
    upstream_proxy: Option<&str>,
    instance_theme_color: Option<&str>,
    hosts_startup_policy: Option<&str>,
) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let body = build_update_body(
        developer_mode,
        env_label_position,
        env_label_color,
        start_url,
        chrome_path,
        upstream_proxy,
        instance_theme_color,
        hosts_startup_policy,
    )?;

    // 透传不校验，非法值由服务端 400（INVALID_REQUEST / CHROME_PATH_INVALID / UPSTREAM_PROXY_INVALID）→ exit 7
    let settings = client.settings_update(serde_json::Value::Object(body))?;
    if out.quiet {
        // quiet 契约「变更类命令输出主实体 id」在无 id 资源上的退化：settings
        // 全局单例、无 id 语义，输出固定字面量 "settings" —— 保证脚本 $(...)
        // 捕获不空、成功失败按退出码判定、quiet 的单行输出契约不破
        out.print_id("settings");
        return Ok(());
    }
    // 成功渲染更新后的完整 AppSettingsView（服务端 PUT 响应即更新后全量视图）
    out.render_kv(
        &settings_kv_pairs(&settings),
        serde_json::to_value(&settings).expect("纯数据 DTO 的序列化不会失败"),
    );
    Ok(())
}

/// PUT body 组装（纯函数，便于单测）：只放传入的 flag；空串原样透传
/// （服务端语义「空 = 未配置/直连/自动探测」：AppSettings 字段是非 Option String，
/// 空串本身即合法值，无需 null 中转）。一个 flag 都没传 → 本地拦截（见 update 注释）
fn build_update_body(
    developer_mode: Option<bool>,
    env_label_position: Option<&str>,
    env_label_color: Option<&str>,
    start_url: Option<&str>,
    chrome_path: Option<&str>,
    upstream_proxy: Option<&str>,
    instance_theme_color: Option<&str>,
    hosts_startup_policy: Option<&str>,
) -> Result<serde_json::Map<String, serde_json::Value>, CliError> {
    if developer_mode.is_none()
        && env_label_position.is_none()
        && env_label_color.is_none()
        && start_url.is_none()
        && chrome_path.is_none()
        && upstream_proxy.is_none()
        && instance_theme_color.is_none()
        && hosts_startup_policy.is_none()
    {
        return Err(CliError::Local(
            "至少提供一个要更新的字段：--developer-mode / --env-label-position / \
             --env-label-color / --start-url / --chrome-path / --upstream-proxy / \
             --instance-theme-color / --hosts-startup-policy"
                .into(),
        ));
    }
    let str = |v: &str| serde_json::Value::String(v.to_string());
    let mut body = serde_json::Map::new();
    if let Some(v) = developer_mode {
        body.insert("developerMode".into(), serde_json::Value::Bool(v));
    }
    if let Some(v) = env_label_position {
        body.insert("envLabelPosition".into(), str(v));
    }
    if let Some(v) = env_label_color {
        body.insert("envLabelColor".into(), str(v));
    }
    if let Some(v) = start_url {
        body.insert("defaultStartUrl".into(), str(v));
    }
    if let Some(v) = chrome_path {
        body.insert("chromePath".into(), str(v));
    }
    if let Some(v) = upstream_proxy {
        body.insert("upstreamProxy".into(), str(v));
    }
    if let Some(v) = instance_theme_color {
        body.insert("instanceThemeColor".into(), str(v));
    }
    if let Some(v) = hosts_startup_policy {
        body.insert("hostsStartupPolicy".into(), str(v));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// F-J-04：table 模式 `remoteAccessToken` 脱敏（非空 → 固定文案，不含令牌任何片段；
    /// 空 → `-`）；其余键值原样；**`--json` 路径（`serde_json::to_value(&view)`）必须
    /// 仍含明文**——agent 取令牌配隧道是合法路径，不得顺手把 json 也脱敏。
    #[test]
    fn settings_kv_masks_token_in_table_but_json_keeps_plaintext() {
        let mut view: AppSettingsView = serde_json::from_value(json!({
            "developerMode": false,
            "envLabelPosition": "top-left",
            "envLabelColor": "red",
            "defaultStartUrl": "https://example.com/",
            "remoteAccessEnabled": true,
            "remoteAccessSshTarget": "user@cloud",
            "remoteAccessToken": "s3cret-token-abcdef",
            "chromePath": "",
            "upstreamProxy": ""
        }))
        .expect("AppSettingsView 构造");

        let pairs = settings_kv_pairs(&view);
        let get = |k: &str| {
            pairs
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
                .expect("键存在")
        };
        let token_cell = get("remoteAccessToken");
        assert!(token_cell.contains("***"), "{token_cell}");
        assert!(token_cell.contains("--json"), "必须提示取值路径: {token_cell}");
        assert!(
            !token_cell.contains("s3cret") && !token_cell.contains("abcdef"),
            "不得含令牌任何片段: {token_cell}"
        );
        // 其余键不受脱敏影响
        assert_eq!(get("remoteAccessSshTarget"), "user@cloud");
        assert_eq!(get("defaultStartUrl"), "https://example.com/");

        // json 路径仍含明文（get/update 的 render_kv 第二参数即此序列化）
        let v = serde_json::to_value(&view).expect("序列化");
        assert_eq!(v["remoteAccessToken"], "s3cret-token-abcdef", "--json 不得脱敏");

        // 空令牌 → `-`
        view.remote_access_token = String::new();
        assert_eq!(
            settings_kv_pairs(&view)
                .into_iter()
                .find(|(k, _)| k == "remoteAccessToken")
                .map(|(_, v)| v)
                .unwrap(),
            "-"
        );
        // 脱敏文案本身不含控制字符（F-J-08 语义一致性）
        assert!(!mask_token("x").chars().any(|c| (c as u32) < 0x20));
    }

    /// 一个 flag 都没传 → 本地 exit 2；传了的 flag 以 camelCase 键落位、没传的不出现；
    /// `--upstream-proxy ""` 是「清空 = 直连」的合法路径，键必须在且为空串
    #[test]
    fn update_body_only_contains_passed_flags() {
        assert!(build_update_body(None, None, None, None, None, None, None, None).is_err(), "空更新本地拦截");

        let body = build_update_body(None, None, None, None, None, Some(""), None, None).unwrap();
        let policy_only = build_update_body(None, None, None, None, None, None, None, Some("fallback-cache")).unwrap();
        assert_eq!(policy_only["hostsStartupPolicy"], serde_json::json!("fallback-cache"), "策略键 camelCase 落位");
        assert_eq!(body.len(), 1, "只含传入字段: {body:?}");
        assert_eq!(body["upstreamProxy"], serde_json::json!(""), "空串 = 清空为直连，原样透传");

        let body = build_update_body(
            Some(true),
            Some("top-right"),
            Some("red"),
            None,
            Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            Some("socks5://127.0.0.1:1080"),
            Some("off"),
            Some("strict"),
        )
        .unwrap();
        assert_eq!(body["developerMode"], serde_json::json!(true));
        assert_eq!(body["envLabelPosition"], serde_json::json!("top-right"));
        assert_eq!(body["envLabelColor"], serde_json::json!("red"));
        assert!(!body.contains_key("defaultStartUrl"), "未传的 flag 不出现");
        assert_eq!(body["chromePath"], serde_json::json!("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
        assert_eq!(body["upstreamProxy"], serde_json::json!("socks5://127.0.0.1:1080"));
        assert_eq!(body["instanceThemeColor"], serde_json::json!("off"));
        assert_eq!(body["hostsStartupPolicy"], serde_json::json!("strict"));
    }
}
