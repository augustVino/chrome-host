//! proxy-set 命令组 —— 代理套组（本地目录映射 / 远程 URL 改写 / 套组级上游）。
//!
//! 固定 handler 结构与 cli/env.rs 一致：构造 [`OutputCtx`] → 调 [`AgentClient`] → 渲染，
//! 三步之外无他物；HTTP 细节止于 client.rs。本组特有的本地编排：
//! - `save` 的 `--local-map` / `--remote-map` 走既有 `read_json_arg`（支持 `@file`），
//!   本地先验 JSON 合法且为对象（exit 2，不建连）；
//! - `save` 是「新建或整组替换」的复合语义：`--id` 省略 = 新建，`--id` 给 = 替换且
//!   未传的类清空（与 REST PUT 同契约，不另造「只改一类」的局部语义——避免 CLI 与
//!   REST 两种替换口径）。

use clap::Subcommand;

use super::output::{OutputCtx, TableRow};
use super::GlobalArgs;
use crate::client::AgentClient;
use crate::error::CliError;
use crate::model::ProxySetView;

/// proxy-set 子命令树。
#[derive(Debug, Subcommand)]
pub enum ProxySetCommands {
    /// 列出全部代理套组
    #[command(about = "列出全部代理套组（ID NAME 本地 远程 上游）")]
    List,

    /// 新建（省略 --id）或整组替换（给 --id）代理套组
    #[command(
        about = "保存代理套组：省略 --id 新建；给 --id 整组替换（未传的类清空）。--local-map/--remote-map 为单条规则 JSON 或 @file，可重复；--upstream none 显式清空"
    )]
    Save {
        /// 套组名（1-64 字符，全局唯一）
        #[arg(long, value_name = "NAME")]
        name: String,
        /// 已有套组 id（给 = 整组替换）
        #[arg(long, value_name = "SET_ID")]
        id: Option<String>,
        /// 本地映射规则 JSON（或 @file），可重复：
        /// {"protocol":"http","host":"example.com","path":"/app/*","localDir":"/abs/dist"}
        /// 也接受 {"match":"http://example.com/app/*","targetDir":"/abs/dist"}
        #[arg(long = "local-map", value_name = "JSON|@FILE")]
        local_map: Vec<String>,
        /// 远程映射规则 JSON（或 @file），可重复：
        /// {"protocol":"https","host":"api.example.com","path":"/v1/*","targetHost":"staging.example.com","targetPath":"/v1/*"}
        /// 也接受 {"match":"https://api.example.com/v1/*","target":"https://staging.example.com/v1/$1"}
        #[arg(long = "remote-map", value_name = "JSON|@FILE")]
        remote_map: Vec<String>,
        /// 套组级上游 {"scheme":"http","host":"127.0.0.1","port":8899} 或 http://host[:port]；
        /// `none` 显式清空（跟随全局 upstreamProxy）
        #[arg(long, value_name = "JSON|URL|none")]
        upstream: Option<String>,
    },

    /// 删除代理套组（仍被实例绑定 → 409 PROXY_SET_IN_USE，先解绑）
    #[command(about = "删除代理套组（仍被实例绑定 → 409 PROXY_SET_IN_USE，先 instance proxy-set <ID> none 解绑）")]
    Delete {
        /// 套组 id
        id: String,
        /// 跳过确认（非交互环境必需）
        #[arg(long)]
        yes: bool,
    },
}

/// proxy-set 组分发入口。
pub fn run(
    cmd: &ProxySetCommands,
    globals: &GlobalArgs,
    client: &AgentClient,
) -> Result<(), CliError> {
    match cmd {
        ProxySetCommands::List => list(globals, client),
        ProxySetCommands::Save {
            name,
            id,
            local_map,
            remote_map,
            upstream,
        } => save(globals, client, name, id.as_deref(), local_map, remote_map, upstream.as_deref()),
        ProxySetCommands::Delete { id, yes } => delete(globals, client, id, *yes),
    }
}

/// `--local-map` / `--remote-map` 入参：`@path` 读文件；否则原样。先验 JSON 合法 + **对象**
/// （规则是单条对象而不是数组——可重复 flag 即数组，传数组会把两层数组混在一起）。
fn read_rule_arg(flag: &str, raw: &str) -> Result<serde_json::Value, CliError> {
    let text = match raw.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| CliError::Local(format!("读规则文件失败 {path}: {e}")))?,
        None => raw.to_string(),
    };
    let parsed: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| CliError::Local(format!("{flag} 不是合法 JSON: {e}")))?;
    if !parsed.is_object() {
        return Err(CliError::Local(format!(
            "{flag} 必须是单条规则 JSON 对象（可重复 flag 传多条；数组请拆成多个 --flag）"
        )));
    }
    Ok(parsed)
}

/// `--upstream` 入参 → body 值（纯函数，便于单测）：`none` / 空 → null（清空）；
/// 形如 `scheme://host[:port]` → 原样字符串；否则按 JSON 对象解析（非法 → exit 2）
pub(crate) fn upstream_arg_to_api(raw: Option<&str>) -> Result<Option<serde_json::Value>, CliError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.eq_ignore_ascii_case("none") {
        return Ok(Some(serde_json::Value::Null));
    }
    if raw.contains("://") && !raw.starts_with('{') {
        return Ok(Some(serde_json::Value::String(raw.to_string())));
    }
    let parsed: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| CliError::Local(format!("--upstream 不是合法 JSON 对象或 URL: {e}")))?;
    if !parsed.is_object() {
        return Err(CliError::Local("--upstream 必须是 JSON 对象或 scheme://host[:port]".into()));
    }
    Ok(Some(parsed))
}

/// `proxy-set list`：table ID NAME LOCAL REMOTE UPSTREAM；quiet = id 每行；json 原样。
fn list(globals: &GlobalArgs, client: &AgentClient) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let sets: Vec<ProxySetView> = client.proxy_set_list()?;
    let rows: Vec<TableRow> = sets
        .iter()
        .map(|s| TableRow {
            id: s.id.clone(),
            cells: vec![
                s.id.clone(),
                s.name.clone(),
                s.local_maps.len().to_string(),
                s.remote_maps.len().to_string(),
                upstream_cell(s),
            ],
            json: serde_json::to_value(s).expect("纯数据 DTO 的序列化不会失败"),
        })
        .collect();
    out.render_list(&["ID", "NAME", "LOCAL", "REMOTE", "UPSTREAM"], &rows);
    Ok(())
}

/// UPSTREAM 列：启用的上游 → `scheme://host[:port]`；配置了但关着 → `off`；无 → `-`
fn upstream_cell(s: &ProxySetView) -> String {
    match &s.upstream {
        None => "-".into(),
        Some(u) if !u.enabled => "off".into(),
        Some(u) => {
            if u.port == 0 {
                format!("{}://{}", u.scheme, u.host)
            } else {
                format!("{}://{}:{}", u.scheme, u.host, u.port)
            }
        }
    }
}

/// `proxy-set save`：本地校验先于网络请求（exit 2）。quiet 输出套组 id；table = id/name/三类
/// 计数 + appliedTo 行（+ httpsOnly / needsRestart 行，非空时）；json = 响应原样
/// `{set, appliedTo, httpsOnly, needsRestart}`。
fn save(
    globals: &GlobalArgs,
    client: &AgentClient,
    name: &str,
    id: Option<&str>,
    local_map: &[String],
    remote_map: &[String],
    upstream: Option<&str>,
) -> Result<(), CliError> {
    if name.trim().is_empty() {
        return Err(CliError::Local("--name 不能为空".into()));
    }
    let local: Vec<serde_json::Value> = local_map
        .iter()
        .map(|r| read_rule_arg("--local-map", r))
        .collect::<Result<_, _>>()?;
    let remote: Vec<serde_json::Value> = remote_map
        .iter()
        .map(|r| read_rule_arg("--remote-map", r))
        .collect::<Result<_, _>>()?;
    let upstream = upstream_arg_to_api(upstream)?;
    let resp = client.proxy_set_save(name, id, &local, &remote, upstream.as_ref())?;
    let out = OutputCtx::from(globals);
    if out.quiet {
        out.print_id(
            resp.get("set")
                .and_then(|s| s.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        );
        return Ok(());
    }
    if out.json {
        out.render_kv(&[], resp.clone());
        return Ok(());
    }
    let set = &resp["set"];
    let counts = format!(
        "localMaps: {} · remoteMaps: {} · upstream: {}",
        set["localMaps"].as_array().map(Vec::len).unwrap_or(0),
        set["remoteMaps"].as_array().map(Vec::len).unwrap_or(0),
        if set["upstream"].is_null() { "跟随全局".to_string() } else { "套组级".to_string() }
    );
    let ids_of = |key: &str| -> Vec<&str> {
        resp.get(key)
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default()
    };
    let applied = ids_of("appliedTo");
    let applied_line = if applied.is_empty() {
        "appliedTo: （无运行中实例绑定，下次启动生效）".to_string()
    } else {
        format!("appliedTo: {}", applied.join(", "))
    };
    // 运行中但未经代理的实例（Chrome 不带 --proxy-server）：HTTPS 映射已生效、明文 HTTP 待 restart
    // （httpsOnly），或整组不生效（needsRestart）——都必须点名让使用者 restart，否则会被读成已全部热更新
    let https_only = ids_of("httpsOnly");
    let https_line = if https_only.is_empty() {
        String::new()
    } else {
        format!(
            "\nhttpsOnly: {}（HTTPS 映射已生效；实例运行中但未经代理，明文 HTTP 映射与套组上游需 instance restart 后生效）",
            https_only.join(", ")
        )
    };
    let needs_restart = ids_of("needsRestart");
    let restart_line = if needs_restart.is_empty() {
        String::new()
    } else {
        format!("\nneedsRestart: {}（运行中但未经代理，需 instance restart 后生效）", needs_restart.join(", "))
    };
    out.render_text(format!(
        "{} {}\n{counts}\n{applied_line}{https_line}{restart_line}",
        if id.is_some() { "updated" } else { "created" },
        set["id"].as_str().unwrap_or("?")
    ));
    Ok(())
}

/// `proxy-set delete`：危险操作，非 TTY 需 --yes；quiet 输出被删 id。
fn delete(globals: &GlobalArgs, client: &AgentClient, id: &str, sub_yes: bool) -> Result<(), CliError> {
    // 子命令级 --yes 与全局 --yes 等效：任一放行即跳过确认流；确认在请求之前
    if !(sub_yes || globals.yes) {
        super::confirm_or_yes(globals, &format!("删除代理套组 {id}（仍被实例绑定时服务端会 409 拒绝），继续?"))?;
    }
    let resp = client.proxy_set_delete(id)?;
    let out = OutputCtx::from(globals);
    if out.quiet {
        out.print_id(id);
        return Ok(());
    }
    if out.json {
        out.render_kv(&[], resp.clone());
        return Ok(());
    }
    out.render_text(format!("deleted {}", resp["id"].as_str().unwrap_or(id)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_arg_forms() {
        assert_eq!(upstream_arg_to_api(None).unwrap(), None, "未传 = 不动该字段");
        assert_eq!(upstream_arg_to_api(Some("")).unwrap(), None);
        assert_eq!(upstream_arg_to_api(Some("none")).unwrap(), Some(serde_json::Value::Null), "none = 显式清空");
        assert_eq!(
            upstream_arg_to_api(Some("http://127.0.0.1:8899")).unwrap(),
            Some(serde_json::json!("http://127.0.0.1:8899")),
            "URL 形态原样字符串"
        );
        assert_eq!(
            upstream_arg_to_api(Some(r#"{"scheme":"socks5","host":"192.0.2.1"}"#)).unwrap(),
            Some(serde_json::json!({"scheme":"socks5","host":"192.0.2.1"}))
        );
        for bad in ["[1]", "{oops", "42"] {
            assert!(upstream_arg_to_api(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rule_arg_requires_object() {
        assert!(read_rule_arg("--local-map", r#"{"host":"a.com","localDir":"/d"}"#).is_ok());
        assert!(read_rule_arg("--local-map", r#"[{"host":"a.com"}]"#).is_err(), "数组拒绝：拆成多个 flag");
        assert!(read_rule_arg("--local-map", "not json").is_err());
        assert!(read_rule_arg("--local-map", "@/definitely/not/here.json").is_err(), "@file 不存在 → exit 2");
    }
}
