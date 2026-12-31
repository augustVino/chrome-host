//! 代理套组规则：本地目录映射（localMap）/ 远程 URL 改写（remoteMap）的
//! 规范化、匹配、路径安全与改写——明文代理层（`infrastructure/proxy`）与
//! 页面层共用的**唯一语义来源**，两层不各自实现一份匹配逻辑。
//!
//! 零 IO 的纯函数模块（唯一例外 [`resolve_local_path`]：符号链接逃逸只能靠
//! `canonicalize` 判定，词法校验不够）。规则语义与竞品逐字对齐：
//!
//! - `path` 以 `*` 结尾 = 前缀通配（捕获余量），否则精确匹配；不以 `/` 开头补 `/`
//! - 远程映射的来源 `/` 或留空 ≡ `/*`（整站）
//! - 规则按前缀长度**降序**匹配（最长前缀优先，与数组顺序无关；等长保数组序）
//! - host 精确匹配（不支持通配：通配会把 CDP urlPattern 放大成全量 pause，
//!   且 hosts 表是精确查表，跨层语义会不一致）；`caseSensitive` 决定 host/path
//!   比较是否忽略大小写，缺省 `true`
//! - `protocol` 空串 = http / https 都匹配
//! - 本地文件：余量 `%XX` 解码 → 任一组件为 `..`/`.`/含 `\\`/含 NUL 即拒绝 →
//!   `canonicalize` 后必须仍在 `localDir` 内（符号链接逃逸防线）→ 目录取
//!   `index.html`；`localDir` 本身是文件时余量必须为空
//! - 远程改写保留请求 query、丢 fragment；`targetPath` 尾 `*` 用余量替换
//!
//! 输入兼容两种形态，落库一律规范成结构化字段：结构化（`protocol/host/path/
//! localDir`…）与 glob 形态（`match` + `targetDir` / `target`，`target` 里的 `$1`
//! 等价于 `targetPath` 尾部 `*`）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AppError;


/// 单套组本地映射条数上限（与 `fetch_rules::MAX_RULES` 同值）
pub const MAX_LOCAL_MAPS: usize = 32;
/// 单套组远程映射条数上限
pub const MAX_REMOTE_MAPS: usize = 32;
/// `match` / `path` / `host` 等字段的长度上限（字节）
pub const MAX_PATTERN_LEN: usize = 512;
/// 套组名长度上限（按字符数计，与实例名同口径）
pub const SET_NAME_MAX_CHARS: usize = 64;
/// localMap 单文件响应体上限：代理整文件读入内存后写出，必须有界
pub const LOCAL_MAP_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// 本地映射未命中文件时的 404 响应体（对外契约文案）
pub const LOCAL_MAP_NOT_FOUND_BODY: &str = "404 Not Found (chrome-host local map)";
/// localMap 命中时非 GET/HEAD 的 405 响应体
pub const LOCAL_MAP_METHOD_NOT_ALLOWED_BODY: &str =
    "405 Method Not Allowed (chrome-host local map)";
/// 披露响应头：命中本地映射时携带，便于 curl / 排障区分「文件来自本机」
pub const LOCAL_MAP_HEADER: &str = "X-Chrome-Host-Local-Map";

fn invalid(field: &str, reason: impl std::fmt::Display) -> AppError {
    AppError::invalid_request(format!("代理套组规则不合法（{field}）: {reason}"))
}

// ---------------------------------------------------------------------------
// 规范形态（落库 / wire 的唯一形态；camelCase）
// ---------------------------------------------------------------------------

/// 本地目录映射规则（规范形态）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalMapRule {
    /// 规则 id（套组内唯一；省略时由服务层生成）
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `http` / `https` / 空串（两者都匹配）
    #[serde(default)]
    pub protocol: String,
    /// 精确 host（小写归一），不支持通配
    pub host: String,
    /// 前缀通配（尾 `*`）或精确路径；空 → `/*`
    #[serde(default)]
    pub path: String,
    /// 本地绝对路径（目录或单文件）
    pub local_dir: String,
    #[serde(default = "default_true")]
    pub case_sensitive: bool,
}

/// 远程映射规则（规范形态）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteMapRule {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub protocol: String,
    pub host: String,
    #[serde(default)]
    pub path: String,
    /// 目标协议；空 → `https`
    #[serde(default)]
    pub target_protocol: String,
    pub target_host: String,
    /// 目标路径；尾 `*` 处用请求余量替换；空 → `/*`
    #[serde(default)]
    pub target_path: String,
    #[serde(default = "default_true")]
    pub case_sensitive: bool,
}

/// 套组级上游代理（每套组至多一份）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProxy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `http` / `socks5`；缺省 `http`
    #[serde(default = "default_scheme")]
    pub scheme: String,
    pub host: String,
    /// 缺省 80（http）/ 1080（socks5）；0 = 按缺省
    #[serde(default)]
    pub port: u16,
}

fn default_true() -> bool {
    true
}

fn default_scheme() -> String {
    "http".to_string()
}

// ---------------------------------------------------------------------------
// 输入解析：两种形态 → 规范形态
// ---------------------------------------------------------------------------

/// `match` 形态的 URL 拆解：`https://host/path` → 三段；`//host/path` 补 `https`。
/// host 含 `*` → 400；缺 `://` 且不以 `//` 开头 → 400（服务端拒绝含糊输入，
/// 「host.tld/」自动补 scheme 只是 GUI 的输入辅助）。
pub fn parse_match_url(raw: &str) -> Result<(String, String, String), AppError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(invalid("match", "不能为空"));
    }
    let with_scheme = if raw.starts_with("//") {
        format!("https:{raw}")
    } else if raw.contains("://") {
        raw.to_string()
    } else {
        return Err(invalid(
            "match",
            format!("须带 scheme（如 http://example.com/app/* 或 //example.com/app/*）: {raw:?}"),
        ));
    };
    let url = url::Url::parse(&with_scheme)
        .map_err(|e| invalid("match", format!("无法解析 {raw:?}: {e}")))?;
    let protocol = url.scheme().to_ascii_lowercase();
    if !matches!(protocol.as_str(), "http" | "https") {
        return Err(invalid("match", format!("protocol 只支持 http / https（实际 {protocol}）")));
    }
    let host_raw = url
        .host_str()
        .ok_or_else(|| invalid("match", format!("缺少 host: {raw:?}")))?;
    if host_raw.contains('*') {
        return Err(invalid("match", "host 不支持通配（* 只能出现在 path 尾部）"));
    }
    // 端口必须随 host 保留：丢掉端口会让 `http://localhost:3000/*` 退化成全端口
    // 命中，且与结构化 `{"host":"localhost:3000"}` 的语义不一致。
    // `url.port()` 对显式默认端口（http:80 / https:443）返回 None，须回看原始
    // authority 才能区分「写了 :80」与「未写端口」
    let port = url.port().or_else(|| explicit_port_in_url(&with_scheme));
    let host_with_port = match port {
        Some(p) => format!("{host_raw}:{p}"),
        None => host_raw.to_string(),
    };
    let path = url.path().to_string();
    let path = if path.is_empty() { "/*".to_string() } else { path };
    Ok((protocol, normalize_host(&host_with_port), normalize_path(&path)))
}

/// 从原始 URL 串的 authority 里取显式写出的端口（含默认端口）。
/// userinfo 可能含冒号，先取最后一个 `@` 之后的 host:port 段。
fn explicit_port_in_url(raw: &str) -> Option<u16> {
    let after_scheme = raw.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or(after_scheme);
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let port_str = if let Some(rest) = host_port.strip_prefix('[') {
        // IPv6 字面量：[::1]:8080 / [::1]
        rest.split_once(']')?.1.strip_prefix(':')?
    } else {
        host_port.rsplit_once(':')?.1
    };
    port_str.parse::<u16>().ok()
}

/// 规则 host（可能带端口）拆成 (host 本体, 端口)。支持形态：`example.com` /
/// `localhost:3000` / `[::1]:8080` / 裸 IPv6 `::1`（无端口）。括号或端口语法
/// 不合法 → None（解析期据此 400）。
fn split_authority(raw: &str) -> Option<(&str, Option<u16>)> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.is_empty() || host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let tail = &rest[end + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return (port > 0).then_some((host, Some(port)));
    }
    if raw.contains('[') || raw.contains(']') {
        return None;
    }
    if raw.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some((raw, None));
    }
    if let Some((host, port)) = raw.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = port.parse::<u16>().ok()?;
        return (port > 0).then_some((host, Some(port)));
    }
    Some((raw, None))
}

fn validate_rule_host(host: &str, at: &str) -> Result<(), AppError> {
    if split_authority(host).is_none() {
        return Err(invalid(at, format!("host 端口/字面量语法不合法: {host:?}")));
    }
    Ok(())
}

/// 规则 host 规范化：小写、去尾点；IPv6 带端口时保留方括号（裸 `::1:3000`
/// 与 IPv6 地址本身歧义），不带端口维持既有落库形态（去括号）。
fn normalize_host(host: &str) -> String {
    let trimmed = host.trim();
    let Some((host_only, port)) = split_authority(trimmed) else {
        return trimmed.to_ascii_lowercase();
    };
    let host_norm = host_only
        .strip_suffix('.')
        .unwrap_or(host_only)
        .to_ascii_lowercase();
    let shown = if host_norm.parse::<std::net::Ipv6Addr>().is_ok() && port.is_some() {
        format!("[{host_norm}]")
    } else {
        host_norm
    };
    match port {
        Some(p) => format!("{shown}:{p}"),
        None => shown,
    }
}

/// 规则 host 拼进 URL / CDP urlPattern 的 authority 形态：IPv6 字面量补方括号，
/// 端口保留在括号外；非 IPv6 的 host:port 原样。
fn authority_for_url(host: &str) -> String {
    let trimmed = host.trim();
    match split_authority(trimmed) {
        Some((host_only, port)) => {
            let shown = if host_only.parse::<std::net::Ipv6Addr>().is_ok() {
                format!("[{host_only}]")
            } else {
                host_only.to_string()
            };
            match port {
                Some(p) => format!("{shown}:{p}"),
                None => shown,
            }
        }
        None => trimmed.to_string(),
    }
}

/// `path` 规范化：不以 `/` 开头补 `/`；去 fragment / query（匹配只看路径）
fn normalize_path(path: &str) -> String {
    let path = path.split('#').next().unwrap_or("").split('?').next().unwrap_or("");
    if path.is_empty() {
        return "/*".to_string();
    }
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

/// 解析 localMaps 数组（兼容结构化与 `match`/`targetDir` 两种输入形态）。
/// 元素必须是对象；数量超 `MAX_LOCAL_MAPS` → 400。
pub fn parse_local_maps(items: &[Value]) -> Result<Vec<LocalMapRule>, AppError> {
    if items.len() > MAX_LOCAL_MAPS {
        return Err(invalid(
            "localMaps",
            format!("条数 {} 超上限 {MAX_LOCAL_MAPS}", items.len()),
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        out.push(parse_local_map(item, &format!("localMaps[{i}]"))?);
    }
    Ok(out)
}

/// 解析 remoteMaps 数组（同上；`match`/`target` 形态里的 `$1` → `targetPath` 尾 `*`）
pub fn parse_remote_maps(items: &[Value]) -> Result<Vec<RemoteMapRule>, AppError> {
    if items.len() > MAX_REMOTE_MAPS {
        return Err(invalid(
            "remoteMaps",
            format!("条数 {} 超上限 {MAX_REMOTE_MAPS}", items.len()),
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        out.push(parse_remote_map(item, &format!("remoteMaps[{i}]"))?);
    }
    Ok(out)
}

fn as_object<'a>(v: &'a Value, at: &str) -> Result<&'a serde_json::Map<String, Value>, AppError> {
    v.as_object()
        .ok_or_else(|| invalid(at, "必须是 JSON 对象"))
}

fn opt_str(obj: &serde_json::Map<String, Value>, key: &str, at: &str) -> Result<Option<String>, AppError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(at, format!("{key} 必须是字符串"))),
    }
}

fn opt_bool(obj: &serde_json::Map<String, Value>, key: &str, at: &str) -> Result<bool, AppError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(true),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(invalid(at, format!("{key} 必须是布尔值"))),
    }
}

fn opt_port(obj: &serde_json::Map<String, Value>, key: &str, at: &str) -> Result<u16, AppError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => n
            .as_u64()
            .filter(|p| *p <= u16::MAX as u64)
            .map(|p| p as u16)
            .ok_or_else(|| invalid(at, format!("{key} 必须是 0-65535 的整数"))),
        Some(_) => Err(invalid(at, format!("{key} 必须是整数"))),
    }
}

/// 取字符串字段：非字符串 → 400（`null` / 缺省 → 空串）
fn req_str(obj: &serde_json::Map<String, Value>, key: &str, at: &str) -> Result<String, AppError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_string()),
        Some(_) => Err(invalid(at, format!("{key} 必须是字符串"))),
    }
}

/// 校验 protocol 字段：空 / `http` / `https`（大小写不敏感）
fn parse_protocol(raw: &str, at: &str) -> Result<String, AppError> {
    let p = raw.trim().to_ascii_lowercase();
    match p.as_str() {
        "" | "http" | "https" => Ok(p),
        other => Err(invalid(at, format!("protocol 只支持 http / https / 空串（实际 {other:?}）"))),
    }
}

fn check_len(s: &str, at: &str, field: &str) -> Result<(), AppError> {
    if s.len() > MAX_PATTERN_LEN {
        return Err(invalid(at, format!("{field} 长度 {} 超上限 {MAX_PATTERN_LEN}", s.len())));
    }
    Ok(())
}

fn parse_local_map(v: &Value, at: &str) -> Result<LocalMapRule, AppError> {
    let obj = as_object(v, at)?;
    let (protocol, host, path) = if let Some(m) = opt_str(obj, "match", at)? {
        let (p, h, path) = parse_match_url(&m)?;
        (p, h, Some(path))
    } else {
        (
            parse_protocol(&req_str(obj, "protocol", at)?, at)?,
            req_str(obj, "host", at)?,
            opt_str(obj, "path", at)?.map(|p| normalize_path(&p)),
        )
    };
    if host.is_empty() {
        return Err(invalid(at, "host 不能为空"));
    }
    if host.contains('*') {
        return Err(invalid(at, "host 不支持通配（* 只能出现在 path 尾部）"));
    }
    validate_rule_host(&host, at)?;
    // 与 remoteMap 同口径：`/` 与空 ≡ `/*`（整站）
    let path = effective_rule_path(&path.unwrap_or_default());
    check_wildcard_tail(&path, at)?;
    let local_dir = match opt_str(obj, "localDir", at)? {
        Some(d) => d,
        None => opt_str(obj, "targetDir", at)?
            .ok_or_else(|| invalid(at, "localDir（或 targetDir）不能为空"))?,
    };
    let local_dir = local_dir.trim().to_string();
    if local_dir.is_empty() {
        return Err(invalid(at, "localDir 不能为空"));
    }
    if !Path::new(&local_dir).is_absolute() {
        return Err(invalid(at, format!("localDir 必须是绝对路径（实际 {local_dir:?}）")));
    }
    for (field, val) in [
        ("protocol", protocol.as_str()),
        ("host", host.as_str()),
        ("path", path.as_str()),
        ("localDir", local_dir.as_str()),
    ] {
        check_len(val, at, field)?;
    }
    Ok(LocalMapRule {
        id: opt_str(obj, "id", at)?.unwrap_or_default(),
        enabled: opt_bool(obj, "enabled", at)?,
        protocol,
        host: normalize_host(&host),
        path,
        local_dir,
        case_sensitive: opt_bool(obj, "caseSensitive", at)?,
    })
}

fn parse_remote_map(v: &Value, at: &str) -> Result<RemoteMapRule, AppError> {
    let obj = as_object(v, at)?;
    let (protocol, host, path) = if let Some(m) = opt_str(obj, "match", at)? {
        let (p, h, path) = parse_match_url(&m)?;
        (p, h, Some(path))
    } else {
        (
            parse_protocol(&req_str(obj, "protocol", at)?, at)?,
            req_str(obj, "host", at)?,
            opt_str(obj, "path", at)?.map(|p| normalize_path(&p)),
        )
    };
    if host.is_empty() {
        return Err(invalid(at, "host 不能为空"));
    }
    if host.contains('*') {
        return Err(invalid(at, "host 不支持通配（* 只能出现在 path 尾部）"));
    }
    validate_rule_host(&host, at)?;
    let path = effective_rule_path(&path.unwrap_or_default());
    check_wildcard_tail(&path, at)?;
    let (target_protocol, target_host, target_path) = if let Some(t) = opt_str(obj, "target", at)? {
        let (p, h, path) = parse_match_url(&t)?;
        (p, h, path)
    } else {
        let tp = req_str(obj, "targetProtocol", at)?;
        let tp = if tp.is_empty() { "https".to_string() } else { parse_protocol(&tp, at)? };
        let th = req_str(obj, "targetHost", at)?;
        let tpath = opt_str(obj, "targetPath", at)?
            .map(|p| normalize_path(&p))
            .unwrap_or_else(|| "/*".to_string());
        (tp, th, tpath)
    };
    if target_host.is_empty() {
        return Err(invalid(at, "targetHost 不能为空"));
    }
    if target_host.contains('*') {
        return Err(invalid(at, "targetHost 不支持通配"));
    }
    validate_rule_host(&target_host, at)?;
    // glob 形态的 `$1` = 请求余量占位，等价于 targetPath 尾部 `*`；path 只有一个
    // 捕获段，`$2` 及以上无处可取
    if let Some(n) = capture_index(&target_path) {
        if n != 1 {
            return Err(invalid(at, format!("target 只支持 $1（path 只有一个捕获段），实际 ${n}")));
        }
    }
    let target_path = target_path.replace("$1", "*");
    check_wildcard_tail(&target_path, at)?;
    for (field, val) in [
        ("protocol", protocol.as_str()),
        ("host", host.as_str()),
        ("path", path.as_str()),
        ("targetProtocol", target_protocol.as_str()),
        ("targetHost", target_host.as_str()),
        ("targetPath", target_path.as_str()),
    ] {
        check_len(val, at, field)?;
    }
    Ok(RemoteMapRule {
        id: opt_str(obj, "id", at)?.unwrap_or_default(),
        enabled: opt_bool(obj, "enabled", at)?,
        protocol,
        host: normalize_host(&host),
        path,
        target_protocol,
        target_host: normalize_host(&target_host),
        target_path,
        case_sensitive: opt_bool(obj, "caseSensitive", at)?,
    })
}

/// `*` 只允许出现在末尾（前缀通配）；中间出现 → 400
fn check_wildcard_tail(path: &str, at: &str) -> Result<(), AppError> {
    if path.contains('*') && !path.ends_with('*') {
        return Err(invalid(at, "path 的 * 只能出现在尾部（前缀通配）"));
    }
    Ok(())
}

/// `target` 字符串里 `$N` 的 N（不存在 → None）
fn capture_index(s: &str) -> Option<u32> {
    let i = s.find('$')?;
    s[i + 1..].chars().next()?.to_digit(10)
}

// ---------------------------------------------------------------------------
// 编译：剔除 disabled + 最长前缀优先排序（服务层与两层执行前的唯一入口）
// ---------------------------------------------------------------------------

/// 编译后的套组：只含 enabled 规则，已按最长前缀排序
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompiledSet {
    pub local_maps: Vec<LocalMapRule>,
    pub remote_maps: Vec<RemoteMapRule>,
    /// 规范化后的上游 URL（`scheme://host[:port]`）；None = 不用上游（回退全局设置）
    pub upstream_url: Option<String>,
}

impl CompiledSet {
    pub fn is_empty(&self) -> bool {
        self.local_maps.is_empty() && self.remote_maps.is_empty() && self.upstream_url.is_none()
    }

}

/// 一次编译：解析两种输入形态 → 校验 → 剔除 disabled → 最长前缀优先排序 →
/// upstream 规范化成 URL 串。空数组 / `null` 合法（= 该类无规则）。
pub fn compile_set(
    local_maps: Option<&[Value]>,
    remote_maps: Option<&[Value]>,
    upstream: Option<&Value>,
) -> Result<CompiledSet, AppError> {
    let empty: Vec<Value> = Vec::new();
    let local = parse_local_maps(local_maps.unwrap_or(&empty))?;
    let remote = parse_remote_maps(remote_maps.unwrap_or(&empty))?;
    Ok(CompiledSet {
        local_maps: sort_local_maps(local.into_iter().filter(|r| r.enabled).collect()),
        remote_maps: sort_remote_maps(remote.into_iter().filter(|r| r.enabled).collect()),
        upstream_url: upstream_url_from_json(upstream)?,
    })
}

/// 按规则 path 的匹配前缀长度降序稳定排序（等长保数组顺序）。
/// 为什么不按数组顺序：用户在 GUI 里调整规则顺序不应改变命中结果，且
/// 「更具体的路径优先」是可解释的直觉。精确路径比同前缀的通配规则更具体，
/// 竞争时胜出（见 [`prefix_len`]）
pub fn sort_local_maps(mut rules: Vec<LocalMapRule>) -> Vec<LocalMapRule> {
    rules.sort_by_key(|r| std::cmp::Reverse(prefix_len(&r.path)));
    rules
}

/// 同 [`sort_local_maps`]
pub fn sort_remote_maps(mut rules: Vec<RemoteMapRule>) -> Vec<RemoteMapRule> {
    rules.sort_by_key(|r| std::cmp::Reverse(prefix_len(&r.path)));
    rules
}

/// 远程映射的来源 path 语义：`/` 与空 ≡ `/*`（整站）
pub fn effective_rule_path(path: &str) -> String {
    let p = normalize_path(path);
    if p == "/" {
        "/*".to_string()
    } else {
        p
    }
}

/// 规则 path 的匹配前缀与是否通配（`/app/*` → (`/app/`, true)；`/a/b` → (`/a/b`, false)；
/// 远程映射的 `/` 已在解析期规范成 `/*`，不在这里二次处理）
pub fn rule_pattern(path: &str) -> (&str, bool) {
    match path.strip_suffix('*') {
        Some(prefix) => (prefix, true),
        None => (path, false),
    }
}

/// 单条规则的匹配前缀长度（排序键；通配时为前缀长度，精确时为整串长度 + 1，
/// 让「精确路径」在与同前缀通配规则竞争时胜出——更具体者优先）
pub fn prefix_len(path: &str) -> usize {
    let (prefix, wild) = rule_pattern(path);
    if wild {
        prefix.len()
    } else {
        path.len() + 1
    }
}

// ---------------------------------------------------------------------------
// 匹配
// ---------------------------------------------------------------------------

/// host 比较规则：host 恒不区分大小写（DNS 名字大小写不敏感，与 hosts 查表同口径）；
/// `caseSensitive=false` 只放宽 path 比较。URL 的 `host_str()` 对 IPv6 返回带
/// 方括号的 `[::1]`，规则侧归一化后是 `::1`：比较前两侧统一去方括号
fn host_eq(a: &str, b: &str) -> bool {
    a.trim_matches(['[', ']'])
        .eq_ignore_ascii_case(b.trim_matches(['[', ']']))
}

fn protocol_match(rule_protocol: &str, request_protocol: &str) -> bool {
    rule_protocol.is_empty() || rule_protocol.eq_ignore_ascii_case(request_protocol)
}

/// path 匹配：尾部 `*` → 前缀匹配并返回余量；否则精确匹配返回 `""`；不命中 → None
pub fn match_path<'a>(rule_path: &str, pathname: &'a str, case_sensitive: bool) -> Option<&'a str> {
    let (prefix, wild) = rule_pattern(rule_path);
    let starts_with = |p: &str| {
        if case_sensitive {
            pathname.starts_with(p)
        } else {
            pathname.len() >= p.len() && pathname[..p.len()].eq_ignore_ascii_case(p)
        }
    };
    if !starts_with(prefix) {
        return None;
    }
    if wild {
        return Some(&pathname[prefix.len()..]);
    }
    // 精确匹配：`caseSensitive=false` 用 ASCII 大小写无关比较（长度相等由上方
    // starts_with + 此处的 len 判定共同保证）
    let exact = pathname.len() == prefix.len()
        && (case_sensitive || pathname.eq_ignore_ascii_case(prefix));
    exact.then_some("")
}

/// 请求是否命中规则（protocol + host + path 三者都比较）。规则 host 显式带端口
/// 时要求 URL 端口一致（`localhost:3000` 只命中 3000）；不带端口维持既有语义——
/// 该 host 的任意端口都命中。
pub fn rule_matches(rule_protocol: &str, rule_host: &str, rule_path: &str, case_sensitive: bool, url: &url::Url) -> Option<String> {
    if !protocol_match(rule_protocol, url.scheme()) {
        return None;
    }
    let url_host = url.host_str()?;
    let (rule_host_only, rule_port) = split_authority(rule_host)?;
    if !host_eq(rule_host_only, url_host) {
        return None;
    }
    if let Some(want) = rule_port {
        if url.port_or_known_default() != Some(want) {
            return None;
        }
    }
    match_path(rule_path, url.path(), case_sensitive).map(str::to_string)
}

/// 首个命中的本地映射（规则表须已按最长前缀排序）
pub fn first_local_map<'a>(rules: &'a [LocalMapRule], url: &url::Url) -> Option<(&'a LocalMapRule, String)> {
    rules.iter().find_map(|r| {
        rule_matches(&r.protocol, &r.host, &r.path, r.case_sensitive, url)
            .map(|rest| (r, rest))
    })
}

/// 首个命中的远程映射（规则表须已按最长前缀排序）
pub fn first_remote_map<'a>(rules: &'a [RemoteMapRule], url: &url::Url) -> Option<&'a RemoteMapRule> {
    rules.iter().find(|r| {
        rule_matches(&r.protocol, &r.host, &r.path, r.case_sensitive, url).is_some()
    })
}

// ---------------------------------------------------------------------------
// 本地文件解析（路径安全）
// ---------------------------------------------------------------------------

/// 本地映射的解析结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalResolution {
    /// 命中：可读文件
    Hit(PathBuf),
    /// 路径合法但文件不存在 / 目录无 index.html / localDir 为文件但余量非空
    Miss,
    /// 请求路径试图逃出 localDir（`..`、编码穿越、符号链接、反斜杠、NUL）
    Rejected(String),
}

/// 手写百分号解码（`%XX`）；遇非法序列原样保留该字符（与浏览器的
/// `decodeURIComponent` 抛错不同：这里宁可按字面路径找不到 → 404，也不
/// 把畸形编码变成 500）
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 请求余量 → localDir 内的目标路径。任一组件为 `..` / `.` / 含 `\\` / 含 NUL →
/// Rejected；随后 `canonicalize` 目标与 localDir，目标不在 localDir 内（符号链接
/// 逃逸）→ Rejected。目录 → `index.html`。
pub fn resolve_local_path(rule: &LocalMapRule, rest: &str) -> LocalResolution {
    let decoded = percent_decode(rest);
    if decoded.contains('\0') {
        return LocalResolution::Rejected("路径含 NUL".into());
    }
    if decoded.contains('\\') {
        return LocalResolution::Rejected("路径含反斜杠".into());
    }
    let rel: PathBuf = decoded
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return LocalResolution::Rejected("路径含 .. 组件".into());
    }
    let root = Path::new(&rule.local_dir);
    let Ok(root_canon) = root.canonicalize() else {
        return LocalResolution::Miss;
    };
    let is_file_root = root_canon.is_file();
    if is_file_root && !decoded.trim_matches('/').is_empty() {
        return LocalResolution::Miss;
    }
    let candidate = if is_file_root {
        root_canon.clone()
    } else {
        let joined = root_canon.join(&rel);
        // 不存在 → Miss（`..` 等词法穿越已在上方组件检查拦下；canonicalize 失败只说明
        // 路径不存在或无权限，不是逃逸）
        match joined.canonicalize() {
            Ok(c) => c,
            Err(_) => return LocalResolution::Miss,
        }
    };
    if !candidate.starts_with(&root_canon) {
        return LocalResolution::Rejected("目标路径超出 localDir".into());
    }
    if candidate.is_dir() {
        let index = candidate.join("index.html");
        // 目录 index.html 与普通文件分支同口径：canonicalize 后必须仍在 localDir
        // 内，否则 index.html -> /etc/passwd 的符号链接可绕过本地目录边界
        let Ok(index_canon) = index.canonicalize() else {
            return LocalResolution::Miss;
        };
        if !index_canon.starts_with(&root_canon) {
            return LocalResolution::Rejected("目标路径超出 localDir".into());
        }
        return if index_canon.is_file() {
            LocalResolution::Hit(index_canon)
        } else {
            LocalResolution::Miss
        };
    }
    if candidate.is_file() {
        return LocalResolution::Hit(candidate)
    }
    LocalResolution::Miss
}

/// 按扩展名给 Content-Type（未知 → `application/octet-stream`；大小写不敏感）
pub fn mime_for_ext(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("json") | Some("map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("eot") => "application/vnd.ms-fontobject",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        Some("wasm") => "application/wasm",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// CDP Fetch urlPattern（页面层拦截 HTTPS 用；明文代理层不需要）
// ---------------------------------------------------------------------------

/// 单条规则 → CDP Fetch urlPattern（全资源类型，由调用方补 `requestStage`）。
///
/// CDP 对**完整 URL（含 query）**做 `*` 通配匹配，而 [`rule_matches`] 只看 path：
/// - 精确路径（无尾 `*`）追加 `*`：不加会漏掉 `?x=1` 形态的请求（代理层能命中、页面层
///   却不 pause 的跨层不一致）；多拦下的（`/a/b` 也 pause 了 `/a/bc`）由本地二次匹配放行；
/// - `caseSensitive=false`：path 大小写无关，CDP pattern 表达不了 → 放宽到 host 级
///   `scheme://host/*`，同样交本地二次匹配裁决（宁可多 pause，不可漏）；
/// - `protocol` 空串 → `*://`；IPv6 字面量补方括号（URL 形态）；连续 `*` 折叠复用
///   `fetch_rules::collapse_wildcards`（CDP 对 `**` 行为未定义）。
fn cdp_url_pattern(protocol: &str, host: &str, path: &str, case_sensitive: bool) -> String {
    let scheme = if protocol.is_empty() { "*" } else { protocol };
    // 只在合法 IPv6 字面量加方括号（`localhost:3000` 的冒号是端口，不能包成
    // `[localhost:3000]` 畸形 pattern）；端口原样跟在 host 后
    let host = authority_for_url(host);
    let path_part = if !case_sensitive {
        "/*".to_string()
    } else if path.ends_with('*') {
        path.to_string()
    } else {
        format!("{path}*")
    };
    crate::domain::fetch_rules::collapse_wildcards(&format!("{scheme}://{host}{path_part}"))
}

/// 把 map 规则表编译成 CDP Fetch urlPattern 列表（local 先、remote 后，各按传入顺序；
/// 去重）。规则表应已剔除 disabled（编译后的形态）；host 不支持通配是解析期保证的。
pub fn cdp_url_patterns(local: &[LocalMapRule], remote: &[RemoteMapRule]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in local {
        let p = cdp_url_pattern(&r.protocol, &r.host, &r.path, r.case_sensitive);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    for r in remote {
        let p = cdp_url_pattern(&r.protocol, &r.host, &r.path, r.case_sensitive);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 远程改写
// ---------------------------------------------------------------------------

/// 远程映射改写：保留请求 query、丢 fragment。`targetPath` 尾 `*` → 用余量替换；
/// 来源通配但 `targetPath` 不以 `*` 结尾 → 目录拼接（目标路径 + 余量）。
/// 结果只允许 http / https。
pub fn rewrite_remote(rule: &RemoteMapRule, rest: &str, url: &url::Url) -> Option<String> {
    let target_path = if let Some(prefix) = rule.target_path.strip_suffix('*') {
        format!("{prefix}{rest}")
    } else if rule.path.ends_with('*') {
        // 来源通配、目标不以 * 结尾 = 目录拼接：余量是去掉前缀后的相对段（无前导 /），
        // 像 path.join 一样在目录与余量间补分隔符
        let base = rule.target_path.trim_end_matches('/');
        if rest.is_empty() {
            base.to_string()
        } else {
            format!("{base}/{rest}")
        }
    } else {
        rule.target_path.clone()
    };
    let target_path = if target_path.starts_with('/') { target_path } else { format!("/{target_path}") };
    // 余量是原始（未解码）路径切片：直接拼串再 parse，避免 set_path 的二次编码歧义；
    // 目标主机构建 authority 时对 IPv6 补方括号并保留端口（`[::1]:8080`），
    // 否则 `http://::1/path` 解析失败恒放行；parse 同时承担「目标只允许
    // http/https」与非法字节的兜底校验
    let authority = authority_for_url(&rule.target_host);
    let mut out = url::Url::parse(&format!("{}://{}{}", rule.target_protocol, authority, target_path)).ok()?;
    out.set_query(url.query());
    if !matches!(out.scheme(), "http" | "https") {
        return None;
    }
    Some(out.to_string())
}

/// 字符串形态 upstream 与对象形态同口径校验：scheme 仅 http / socks5、拒
/// userinfo / 路径 / query / fragment、端口非 0，返回规范串 `scheme://host[:port]`。
/// 不校验就会保存 200 而运行期读回对象形态报错 → 整套规则被降级丢弃
fn upstream_url_from_string(raw: &str) -> Result<String, AppError> {
    let invalid_up = |reason: String| AppError::business(400, "UPSTREAM_PROXY_INVALID", reason);
    let url = url::Url::parse(raw)
        .map_err(|_| invalid_up(format!("无法解析 upstream: {raw:?}")))?;
    let scheme = url.scheme();
    if !matches!(scheme, "http" | "socks5") {
        return Err(invalid_up(format!(
            "套组 upstream.scheme 只支持 http / socks5（实际 {scheme:?}）"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid_up("套组 upstream 不支持带账号密码".into()));
    }
    let host = url
        .host_str()
        .map(|h| h.trim_matches(['[', ']']).to_string())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| invalid_up("套组 upstream 缺少 host".into()))?;
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid_up(
            "套组 upstream 只接受 scheme://host[:port]，不接受路径 / 查询串".into(),
        ));
    }
    if url.port() == Some(0) {
        return Err(invalid_up("套组 upstream 端口不能为 0".into()));
    }
    let host = if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]")
    } else {
        host
    };
    Ok(match url.port() {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    })
}

/// 套组 upstream 字段 → 规范 URL 串（`http://host:port`）。纯校验，不认识
/// `Upstream` 类型（那是 infrastructure 层的；应用层拿 URL 串再交给
/// `parse_upstream` 补缺省端口与二次校验）。`enabled=false` / `null` → None。
pub fn upstream_url_from_json(v: Option<&Value>) -> Result<Option<String>, AppError> {
    let Some(v) = v else { return Ok(None) };
    match v {
        Value::Null => Ok(None),
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            upstream_url_from_string(s).map(Some)
        }
        Value::Object(obj) => {
            if !opt_bool(obj, "enabled", "upstream")? {
                return Ok(None);
            }
            let scheme = obj.get("scheme").and_then(Value::as_str).unwrap_or("http").trim();
            if !matches!(scheme, "http" | "socks5") {
                return Err(AppError::business(
                    400,
                    "UPSTREAM_PROXY_INVALID",
                    format!("套组 upstream.scheme 只支持 http / socks5（实际 {scheme:?}）"),
                ));
            }
            let host = obj
                .get("host")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .ok_or_else(|| {
                    AppError::business(400, "UPSTREAM_PROXY_INVALID", "套组 upstream 缺少 host")
                })?;
            let port = opt_port(obj, "port", "upstream")?;
            let host = if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
                format!("[{host}]")
            } else {
                host.to_string()
            };
            // 拼出规范串后交给字符串形态同一校验入口：对象形态的 host 同样可能
            // 夹带路径 / userinfo / 查询串，保存期不拒就会出现「保存 200、启动
            // parse_upstream 拒绝 → 整套规则不可用」的分叉
            let raw = if port == 0 {
                format!("{scheme}://{host}")
            } else {
                format!("{scheme}://{host}:{port}")
            };
            upstream_url_from_string(&raw).map(Some)
        }
        _ => Err(AppError::business(
            400,
            "UPSTREAM_PROXY_INVALID",
            "套组 upstream 必须是对象或字符串",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn url(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    fn local(rule: &Value) -> LocalMapRule {
        parse_local_maps(&[rule.clone()]).unwrap().remove(0)
    }

    fn remote(rule: &Value) -> RemoteMapRule {
        parse_remote_maps(&[rule.clone()]).unwrap().remove(0)
    }

    // 1. 形态兼容：结构化与 match/targetDir 逐字段相等；$1 → 尾部 *
    #[test]
    fn structured_and_match_forms_compile_identically() {
        let a = local(&json!({"match": "http://example.com/app/*", "targetDir": "/d/dist"}));
        let b = local(&json!({"protocol": "http", "host": "example.com", "path": "/app/*", "localDir": "/d/dist"}));
        assert_eq!(a, b, "两种输入形态落库形态必须一致");
        assert_eq!(a.protocol, "http");
        assert_eq!(a.path, "/app/*");
        assert_eq!(a.local_dir, "/d/dist");
        assert!(a.enabled && a.case_sensitive, "缺省 enabled/caseSensitive 为 true");

        let r = remote(&json!({"match": "http://example.com/app/*", "target": "http://127.0.0.1:8899/$1"}));
        assert_eq!(r.target_protocol, "http");
        assert_eq!(r.target_host, "127.0.0.1:8899", "target 形态的端口必须保留（丢掉会改写到默认端口）");
        assert_eq!(r.target_path, "/*", "$1 等价于 targetPath 尾部 *");
        // `//host/path` 补 https；无 scheme 的裸 host.tld 形态被服务端拒绝
        let (p, h, path) = parse_match_url("//Example.com/app/x").unwrap();
        assert_eq!((p.as_str(), h.as_str(), path.as_str()), ("https", "example.com", "/app/x"));
        assert!(parse_match_url("example.com/app/").is_err());
    }

    /// match 形态必须保留显式写出的默认端口（:80 / :443）：`url.port()` 对默认端口
    /// 返回 None，丢了端口就变成「任意端口命中」，与结构化 host 语义不一致
    #[test]
    fn match_url_keeps_explicit_default_port() {
        let (_, host, path) = parse_match_url("http://example.com:80/app/*").unwrap();
        assert_eq!(host, "example.com:80");
        assert_eq!(path, "/app/*");
        let rule = local(&json!({"match": "http://example.com:80/app/*", "targetDir": "/d"}));
        assert!(
            rule_matches(&rule.protocol, &rule.host, &rule.path, rule.case_sensitive, &url("http://example.com/app/x")).is_some(),
            "命中 80 端口"
        );
        assert!(
            rule_matches(&rule.protocol, &rule.host, &rule.path, rule.case_sensitive, &url("http://example.com:8123/app/x")).is_none(),
            "不得命中 8123"
        );
        // https 默认端口同理
        let (_, host, _) = parse_match_url("https://example.com:443/*").unwrap();
        assert_eq!(host, "example.com:443");
        // userinfo 里的冒号不是端口；显式端口仍要保留
        let (_, host, _) = parse_match_url("http://user:pw@example.com:80/*").unwrap();
        assert_eq!(host, "example.com:80");
        // 未写端口：保持不带端口（任意端口命中）
        let (_, host, _) = parse_match_url("http://example.com/app/*").unwrap();
        assert_eq!(host, "example.com");
    }

    /// localMap 的 match 形态裸 origin（无路径）：`/` 必须与 `/*` 归一，否则
    /// 精确路径 `/` 不命中 `/a.js`，与结构化缺省 path / remoteMap 口径不一致
    #[test]
    fn local_map_match_bare_origin_normalizes_root_to_wildcard() {
        let r = local(&json!({"match": "http://example.com", "targetDir": "/d"}));
        assert_eq!(r.path, "/*", "裸 origin 归一为整站通配");
        assert!(
            rule_matches(&r.protocol, &r.host, &r.path, r.case_sensitive, &url("http://example.com/a.js")).is_some(),
            "裸 origin 必须能命中任意路径"
        );
        // 结构化显式 path 语义不变
        let exact = local(&json!({"protocol": "http", "host": "example.com", "path": "/x", "localDir": "/d"}));
        assert_eq!(exact.path, "/x");
        assert!(
            rule_matches(&exact.protocol, &exact.host, &exact.path, exact.case_sensitive, &url("http://example.com/x")).is_some(),
            "精确路径仍能命中自身"
        );
        assert!(
            rule_matches(&exact.protocol, &exact.host, &exact.path, exact.case_sensitive, &url("http://example.com/y")).is_none(),
            "精确路径不得退化成整站通配"
        );
    }

    // 2. 校验拒绝矩阵
    #[test]
    fn rejects_invalid_rules() {
        let bad: Vec<(&str, Value)> = vec![
            ("host 含 *", json!({"protocol": "http", "host": "*.example.com", "path": "/app/*", "localDir": "/d"})),
            ("match 的 host 含 *", json!({"match": "https://*.example.com/app/*", "targetDir": "/d"})),
            ("localDir 相对路径", json!({"protocol": "http", "host": "a.com", "localDir": "dist"})),
            ("localDir 缺失", json!({"protocol": "http", "host": "a.com", "path": "/*"})),
            ("protocol ftp", json!({"protocol": "ftp", "host": "a.com", "localDir": "/d"})),
            ("path 中间 *", json!({"protocol": "http", "host": "a.com", "path": "/a/*/b", "localDir": "/d"})),
            ("$2", json!({"match": "http://a.com/*", "target": "http://b.com/$2"})),
            ("host 数字", json!({"protocol": "http", "host": 123, "localDir": "/d"})),
            ("enabled 非布尔", json!({"protocol": "http", "host": "a.com", "localDir": "/d", "enabled": "yes"})),
        ];
        for (name, v) in bad {
            let err = match (parse_local_maps(std::slice::from_ref(&v)), parse_remote_maps(std::slice::from_ref(&v))) {
                (Err(e), _) | (Ok(_), Err(e)) => e,
                (Ok(_), Ok(_)) => panic!("{name}: 应被拒绝"),
            };
            assert_eq!(err.status(), 400, "{name}");
            assert_eq!(err.code(), "INVALID_REQUEST", "{name}");
        }
        let long = "x".repeat(MAX_PATTERN_LEN + 1);
        let err = parse_local_maps(&[json!({"protocol": "http", "host": "a.com", "path": format!("/{long}"), "localDir": "/d"})]).unwrap_err();
        assert_eq!(err.code(), "INVALID_REQUEST", "path 超长");
        let many: Vec<Value> = (0..MAX_LOCAL_MAPS + 1)
            .map(|i| json!({"protocol": "http", "host": "a.com", "path": format!("/p{i}"), "localDir": "/d"}))
            .collect();
        assert!(parse_local_maps(&many).unwrap_err().to_string().contains("超上限"));
        // 远程缺省：targetProtocol 空 → https；targetPath 空 → /*
        let r = remote(&json!({"protocol": "http", "host": "a.com", "targetHost": "b.com"}));
        assert_eq!(r.target_protocol, "https");
        assert_eq!(r.target_path, "/*");
        assert_eq!(r.path, "/*");
    }

    // 3. path 匹配矩阵
    #[test]
    fn match_path_matrix() {
        assert_eq!(match_path("/app/*", "/app/x.js", true), Some("x.js"));
        assert_eq!(match_path("/app/*", "/app/", true), Some(""));
        assert_eq!(match_path("/app/*", "/application/x", true), None, "/app/* 的前缀是 /app/");
        assert_eq!(match_path("/a/b", "/a/b", true), Some(""));
        assert_eq!(match_path("/a/b", "/a/b/c", true), None, "精确匹配不匹配子路径");
        assert_eq!(match_path("/*", "/", true), Some(""));
        assert_eq!(match_path("/App/*", "/app/x", false), Some("x"), "caseSensitive=false 忽略大小写");
        assert_eq!(match_path("/App/*", "/app/x", true), None);
        assert_eq!(match_path("/APP/x.js", "/app/x.js", false), Some(""), "精确匹配大小写无关");
        // 远程映射的来源 / 与空 ≡ /*（解析期规范化）
        assert_eq!(effective_rule_path("/"), "/*");
        assert_eq!(effective_rule_path(""), "/*");
        assert_eq!(effective_rule_path("/v1/*"), "/v1/*");
    }

    // 4. 最长前缀优先 + 稳定排序
    #[test]
    fn longest_prefix_wins_regardless_of_array_order() {
        let rules = parse_remote_maps(&[
            json!({"protocol": "http", "host": "a.com", "path": "/app/*", "targetHost": "b.com", "targetPath": "/b/*"}),
            json!({"protocol": "http", "host": "a.com", "path": "/app/v2/*", "targetHost": "c.com", "targetPath": "/c/*"}),
            json!({"protocol": "http", "host": "a.com", "path": "/*", "targetHost": "d.com", "targetPath": "/d/*"}),
        ])
        .unwrap();
        let sorted = sort_remote_maps(rules);
        assert_eq!(sorted[0].target_host, "c.com", "最长前缀排最前");
        assert_eq!(sorted[2].target_host, "d.com", "最短前缀排最后");
        assert_eq!(first_remote_map(&sorted, &url("http://a.com/app/v2/a")).unwrap().target_host, "c.com");
        assert_eq!(first_remote_map(&sorted, &url("http://a.com/app/x")).unwrap().target_host, "b.com");
        assert_eq!(first_remote_map(&sorted, &url("http://a.com/other")).unwrap().target_host, "d.com");
        // 等长保数组序；精确路径比同前缀通配更具体，优先
        let same = sort_local_maps(parse_local_maps(&[
            json!({"protocol": "http", "host": "a.com", "path": "/x/*", "localDir": "/d1"}),
            json!({"protocol": "http", "host": "a.com", "path": "/y/*", "localDir": "/d2"}),
            json!({"protocol": "http", "host": "a.com", "path": "/x/*", "localDir": "/d3"}),
        ]).unwrap());
        assert_eq!((same[0].local_dir.as_str(), same[1].local_dir.as_str(), same[2].local_dir.as_str()), ("/d1", "/d2", "/d3"), "稳定排序");
        let exact = sort_local_maps(parse_local_maps(&[
            json!({"protocol": "http", "host": "a.com", "path": "/x/*", "localDir": "/d1"}),
            json!({"protocol": "http", "host": "a.com", "path": "/x/exact", "localDir": "/d2"}),
        ]).unwrap());
        assert_eq!(exact[0].local_dir, "/d2");
        assert_eq!(first_local_map(&exact, &url("http://a.com/x/exact")).unwrap().0.local_dir, "/d2");
        assert_eq!(first_local_map(&exact, &url("http://a.com/x/other")).unwrap().0.local_dir, "/d1");
    }

    // 5. 与 fetch_rules::glob_match 的等价性：path 通配是 glob 的严格子集
    #[test]
    fn match_path_is_consistent_with_fetch_rules_glob() {
        use crate::domain::fetch_rules::glob_match;
        let rules = ["/app/*", "/app/v2/*", "/a/b", "/*", "/App/*", "/x/exact"];
        let urls = [
            "http://a.com/app/x.js", "http://a.com/app/v2/a", "http://a.com/a/b", "http://a.com/a/b/c",
            "http://a.com/other", "http://a.com/app/", "http://a.com/App/x", "http://a.com/x/exact",
            "http://a.com/x/other", "http://a.com/", "http://a.com/application/x", "http://a.com/x/EXACT",
        ];
        for rule in rules {
            for u in urls {
                let parsed = url(u);
                let mine = match_path(rule, parsed.path(), true).is_some();
                let glob = glob_match(&format!("http://a.com{rule}"), &format!("http://a.com{}", parsed.path()));
                assert_eq!(mine, glob, "rule={rule} url={u}");
            }
        }
    }

    // 6. 路径穿越拒绝
    #[test]
    fn path_traversal_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dist");
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/index.html"), b"<h1>ok</h1>").unwrap();
        std::fs::write(root.join("ok.js"), b"1").unwrap();
        // 指向 root 外的符号链接（Windows 上建符号链接需开发者模式/管理员，
        // 无法建时只跳过链接相关断言；纯词法穿越用例跨平台必跑）
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("leak")).unwrap();
        let rule = LocalMapRule {
            id: String::new(), enabled: true, protocol: String::new(), host: "a.com".into(),
            path: "/*".into(), local_dir: root.to_string_lossy().to_string(), case_sensitive: true,
        };
        for rest in ["../../../etc/passwd", "%2e%2e%2f%2e%2e%2fetc%2fpasswd", "a/%2E%2E/b", "a\\..\\b", "a\0b"] {
            assert!(matches!(resolve_local_path(&rule, rest), LocalResolution::Rejected(_)), "{rest:?} 必须被拒绝");
        }
        // 符号链接逃逸：仅 unix 可建链接时断言（上面的词法穿越已覆盖跨平台部分）
        #[cfg(unix)]
        assert!(
            matches!(resolve_local_path(&rule, "leak/secret.txt"), LocalResolution::Rejected(_)),
            "指向 localDir 外的符号链接必须被拒绝"
        );
        assert!(matches!(resolve_local_path(&rule, "/abs"), LocalResolution::Miss) || matches!(resolve_local_path(&rule, "/abs"), LocalResolution::Hit(_)), "/abs 以 / 开头只是余量里的普通段，不是逃逸");
        // localDir 为单文件且余量非空 → Miss
        let file_rule = LocalMapRule { local_dir: root.join("ok.js").to_string_lossy().to_string(), path: "/ok.js".into(), ..rule.clone() };
        assert_eq!(resolve_local_path(&file_rule, ""), LocalResolution::Hit(root.join("ok.js").canonicalize().unwrap()));
        assert_eq!(resolve_local_path(&file_rule, "sub"), LocalResolution::Miss);
    }

    // 7. SPA 目录回退
    #[test]
    fn directory_resolves_to_index_html() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dist");
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/index.html"), b"<h1>ok</h1>").unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        let rule = LocalMapRule {
            id: String::new(), enabled: true, protocol: String::new(), host: "a.com".into(),
            path: "/*".into(), local_dir: root.to_string_lossy().to_string(), case_sensitive: true,
        };
        assert_eq!(resolve_local_path(&rule, "app/"), LocalResolution::Hit(root.join("app/index.html").canonicalize().unwrap()));
        assert_eq!(resolve_local_path(&rule, "app"), LocalResolution::Hit(root.join("app/index.html").canonicalize().unwrap()));
        assert_eq!(resolve_local_path(&rule, "empty/"), LocalResolution::Miss, "无 index.html → Miss");
        assert_eq!(resolve_local_path(&rule, ""), LocalResolution::Miss, "根目录无 index.html → Miss");
        // 余量带 query 形态的普通文件
        std::fs::write(root.join("a.js"), b"1").unwrap();
        assert!(matches!(resolve_local_path(&rule, "a.js"), LocalResolution::Hit(_)));
        assert!(matches!(resolve_local_path(&rule, "missing.js"), LocalResolution::Miss));
    }

    // 8. MIME 表
    #[test]
    fn mime_table() {
        let cases = [
            ("a.html", "text/html; charset=utf-8"), ("a.htm", "text/html; charset=utf-8"), ("a.css", "text/css; charset=utf-8"),
            ("a.js", "text/javascript; charset=utf-8"), ("a.mjs", "text/javascript; charset=utf-8"), ("a.json", "application/json"),
            ("a.map", "application/json"), ("a.svg", "image/svg+xml"), ("a.png", "image/png"), ("a.jpg", "image/jpeg"),
            ("a.jpeg", "image/jpeg"), ("a.gif", "image/gif"), ("a.webp", "image/webp"), ("a.ico", "image/x-icon"),
            ("a.woff", "font/woff"), ("a.woff2", "font/woff2"), ("a.ttf", "font/ttf"), ("a.otf", "font/otf"),
            ("a.txt", "text/plain; charset=utf-8"), ("a.xml", "application/xml"), ("a.wasm", "application/wasm"),
            ("a.mp4", "video/mp4"), ("a.webm", "video/webm"), ("a.mp3", "audio/mpeg"), ("a.wav", "audio/wav"), ("a.pdf", "application/pdf"),
        ];
        for (f, want) in cases {
            assert_eq!(mime_for_ext(Path::new(f)), want, "{f}");
        }
        assert_eq!(mime_for_ext(Path::new("x.PNG")), "image/png", "扩展名大小写不敏感");
        assert_eq!(mime_for_ext(Path::new("x.unknownext")), "application/octet-stream");
        assert_eq!(mime_for_ext(Path::new("noext")), "application/octet-stream");
    }

    // 9. 远程改写
    #[test]
    fn rewrite_remote_keeps_query_and_substitutes_rest() {
        let r = remote(&json!({"protocol": "https", "host": "api.example.com", "path": "/v1/*", "targetHost": "staging.example.com", "targetPath": "/v1/*"}));
        // 余量来自 rule_matches（url.path() 切片，不含 query/fragment）；生产调用链：
        // rule_matches 取余量 → rewrite_remote 用原 url 的 query 重建
        let src = url("https://api.example.com/v1/users?q=1#frag");
        let rest = rule_matches(&r.protocol, &r.host, &r.path, r.case_sensitive, &src).unwrap();
        assert_eq!(rest, "users", "余量是 path 切片");
        let out = rewrite_remote(&r, &rest, &src).unwrap();
        assert_eq!(out, "https://staging.example.com/v1/users?q=1", "保留 query 丢 fragment");
        // 来源通配 + targetPath 不以 * 结尾 → 目录拼接
        let dir_rule = remote(&json!({"protocol": "https", "host": "api.example.com", "path": "/v1/*", "targetHost": "staging.example.com", "targetPath": "/mirror"}));
        assert_eq!(rewrite_remote(&dir_rule, "users", &url("https://api.example.com/v1/users?x=1")).unwrap(), "https://staging.example.com/mirror/users?x=1");
        // 来源精确 → 目标原样
        let exact = remote(&json!({"protocol": "https", "host": "a.com", "path": "/x", "targetHost": "b.com", "targetPath": "/y"}));
        assert_eq!(rewrite_remote(&exact, "", &url("https://a.com/x")).unwrap(), "https://b.com/y");
        // 协议切换 + 缺省 targetProtocol
        let downgrade = remote(&json!({"protocol": "https", "host": "a.com", "path": "/*", "targetProtocol": "http", "targetHost": "127.0.0.1:8899", "targetPath": "/*"}));
        assert_eq!(rewrite_remote(&downgrade, "p/q", &url("https://a.com/p/q")).unwrap(), "http://127.0.0.1:8899/p/q");
    }

    // 10. upstream JSON
    #[test]
    fn upstream_url_from_json_forms() {
        assert_eq!(upstream_url_from_json(Some(&json!({"enabled": true, "scheme": "http", "host": "127.0.0.1", "port": 8899}))).unwrap().as_deref(), Some("http://127.0.0.1:8899"));
        assert_eq!(upstream_url_from_json(Some(&json!({"scheme": "socks5", "host": "192.0.2.1"}))).unwrap().as_deref(), Some("socks5://192.0.2.1"), "缺 port → 由 parse_upstream 补缺省");
        assert_eq!(upstream_url_from_json(Some(&json!("http://127.0.0.1:8899"))).unwrap().as_deref(), Some("http://127.0.0.1:8899"), "字符串形态");
        assert_eq!(upstream_url_from_json(Some(&json!({"enabled": false, "scheme": "http", "host": "127.0.0.1"}))).unwrap(), None, "enabled=false → 不用上游");
        assert_eq!(upstream_url_from_json(Some(&Value::Null)).unwrap(), None);
        assert_eq!(upstream_url_from_json(None).unwrap(), None);
        let err = upstream_url_from_json(Some(&json!({"scheme": "https", "host": "127.0.0.1"}))).unwrap_err();
        assert_eq!(err.code(), "UPSTREAM_PROXY_INVALID");
        assert_eq!(upstream_url_from_json(Some(&json!({"scheme": "http", "host": "::1", "port": 1}))).unwrap().as_deref(), Some("http://[::1]:1"), "IPv6 字面量带方括号");
    }

    // 11. 编译剔除 disabled；空套组
    #[test]
    fn compile_set_drops_disabled_and_reports_emptiness() {
        let set = compile_set(
            Some(&[json!({"protocol": "http", "host": "a.com", "localDir": "/d", "enabled": false}), json!({"protocol": "http", "host": "a.com", "path": "/x/*", "localDir": "/d"})]),
            Some(&[]),
            Some(&json!({"scheme": "http", "host": "127.0.0.1", "port": 1, "enabled": false})),
        )
        .unwrap();
        assert_eq!(set.local_maps.len(), 1, "disabled 不进编译结果");
        assert!(!set.local_maps.is_empty(), "enabled 规则进入编译结果");
        assert!(set.upstream_url.is_none());
        let empty = compile_set(None, None, None).unwrap();
        assert!(empty.is_empty());
        let only_upstream = compile_set(None, None, Some(&json!({"scheme": "http", "host": "127.0.0.1", "port": 1}))).unwrap();
        assert!(!only_upstream.is_empty(), "只有上游也算非空套组");
        assert!(only_upstream.local_maps.is_empty() && only_upstream.remote_maps.is_empty());
    }

    // 13. CDP urlPattern：形态、精确路径追加 *、大小写无关放宽到 host 级、去重
    #[test]
    fn cdp_url_patterns_shape_and_dedup() {
        let local = parse_local_maps(&[
            json!({"protocol": "https", "host": "example.com", "path": "/app/*", "localDir": "/d"}),
            json!({"protocol": "http", "host": "example.com", "path": "/exact/file.js", "localDir": "/d"}),
            json!({"protocol": "", "host": "cdn.example.com", "path": "/lib/*", "localDir": "/d"}),
            json!({"protocol": "https", "host": "example.com", "path": "/app/*", "localDir": "/other"}),
            json!({"protocol": "https", "host": "mixed.example.com", "path": "/App/*", "localDir": "/d", "caseSensitive": false}),
        ]).unwrap();
        let remote = parse_remote_maps(&[
            json!({"protocol": "https", "host": "api.example.com", "path": "/v1/*", "targetHost": "staging.example.com", "targetPath": "/v1/*"}),
            json!({"protocol": "https", "host": "example.com", "path": "/app/*", "targetHost": "b.com", "targetPath": "/b/*"}),
        ]).unwrap();
        assert_eq!(
            cdp_url_patterns(&local, &remote),
            vec![
                "https://example.com/app/*",
                "http://example.com/exact/file.js*",
                "*://cdn.example.com/lib/*",
                "https://mixed.example.com/*",
                "https://api.example.com/v1/*",
            ],
            "local 先 remote 后；同 pattern 跨规则/跨类去重；精确路径追加 *；空 protocol → *://；caseSensitive=false 放宽到 host 级"
        );
        assert!(cdp_url_patterns(&[], &[]).is_empty());
        // 与本地二次匹配的一致性：每条 pattern 至少能 pause 其规则 path 下的带 query 请求
        // （glob_match 是 CDP `*` 语义的本地等价）
        use crate::domain::fetch_rules::glob_match;
        assert!(glob_match("https://example.com/exact/file.js*", "https://example.com/exact/file.js?v=2"));
        assert!(glob_match("https://mixed.example.com/*", "https://mixed.example.com/app/x"), "大小写无关规则靠 host 级 pattern 兜住");
        // IPv6 host 字面量补方括号
        let v6 = parse_local_maps(&[json!({"protocol": "http", "host": "::1", "path": "/x", "localDir": "/d"})]).unwrap();
        assert_eq!(cdp_url_patterns(&v6, &[]), vec!["http://[::1]/x*"]);
    }

    #[test]
    fn percent_decode_edge_cases() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%E4%BD%A0"), "你");
        assert_eq!(percent_decode("100%"), "100%", "孤立 % 原样保留");
        assert_eq!(percent_decode("%zz"), "%zz", "非法序列原样保留");
        assert_eq!(percent_decode("%2"), "%2", "截断序列原样保留");
    }

    /// 目录分支的 index.html 符号链接必须同样受 localDir 边界约束：
    /// index.html -> /etc/passwd 不得被读走
    #[cfg(unix)]
    #[test]
    fn directory_index_html_symlink_escape_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dist");
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/index.html"), b"<h1>ok</h1>").unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.html");
        std::fs::write(&secret, b"secret").unwrap();
        std::fs::create_dir_all(root.join("leak")).unwrap();
        std::os::unix::fs::symlink(&secret, root.join("leak/index.html")).unwrap();
        let rule = LocalMapRule {
            id: String::new(), enabled: true, protocol: String::new(), host: "a.com".into(),
            path: "/*".into(), local_dir: root.to_string_lossy().to_string(), case_sensitive: true,
        };
        // 正常目录 index.html 命中
        assert_eq!(
            resolve_local_path(&rule, "app/"),
            LocalResolution::Hit(root.join("app/index.html").canonicalize().unwrap())
        );
        // 符号链接逃到 localDir 外 → Rejected（与普通文件分支同口径）
        assert!(matches!(resolve_local_path(&rule, "leak/"), LocalResolution::Rejected(_)));
        assert!(matches!(resolve_local_path(&rule, "leak"), LocalResolution::Rejected(_)));
    }

    /// 字符串形态 upstream 与对象形态同口径校验：非法输入保存期即 400
    /// UPSTREAM_PROXY_INVALID（否则保存 200、运行期降级丢掉整套规则）
    #[test]
    fn upstream_string_form_validates_like_object_form() {
        let bad = [
            "https://proxy.example.com:8080",
            "ftp://proxy.example.com:21",
            "http://user:pw@proxy.example.com:8080",
            "http://192.0.2.1:8080/path",
            "http://192.0.2.1:8080/?q=1",
            "http://192.0.2.1:8080/#frag",
            "http://192.0.2.1:0",
            "not-a-url",
        ];
        for raw in bad {
            let err = upstream_url_from_json(Some(&json!(raw))).unwrap_err();
            assert_eq!(err.status(), 400, "{raw}");
            assert_eq!(err.code(), "UPSTREAM_PROXY_INVALID", "{raw}");
        }
        assert_eq!(
            upstream_url_from_json(Some(&json!("http://192.0.2.1:8080"))).unwrap().as_deref(),
            Some("http://192.0.2.1:8080")
        );
        assert_eq!(
            upstream_url_from_json(Some(&json!("socks5://[::1]:1081"))).unwrap().as_deref(),
            Some("socks5://[::1]:1081")
        );
    }

    /// 对象形态必须与字符串形态同口径：host 里塞路径 / 凭据 / 查询串在保存期
    /// 就要 400 UPSTREAM_PROXY_INVALID（否则保存 200、实例启动 parse_upstream
    /// 拒绝路径 → 整套规则不可用）
    #[test]
    fn upstream_object_form_validates_like_string_form() {
        let bad_hosts = [
            "proxy.example.com/path",
            "user:pw@proxy.example.com",
            "proxy.example.com?x=1",
        ];
        for host in bad_hosts {
            let err = upstream_url_from_json(Some(&json!({
                "scheme": "http", "host": host, "port": 8080
            })))
            .unwrap_err();
            assert_eq!(err.status(), 400, "{host}");
            assert_eq!(err.code(), "UPSTREAM_PROXY_INVALID", "{host}");
        }
        assert_eq!(
            upstream_url_from_json(Some(&json!({
                "scheme": "http", "host": "proxy.example.com", "port": 8080
            })))
            .unwrap()
            .as_deref(),
            Some("http://proxy.example.com:8080"),
            "合法对象仍返回规范串"
        );
    }

    /// IPv6：规则命中（host_str 带方括号）、remoteMap 目标拼 URL（补方括号 + 保留端口）
    #[test]
    fn ipv6_rule_match_and_remote_rewrite() {
        let r = remote(&json!({
            "protocol": "http", "host": "[::1]", "path": "/*",
            "targetHost": "[2001:db8::1]:8080", "targetProtocol": "http", "targetPath": "/m/*"
        }));
        assert_eq!(r.host, "::1", "规则 host 保持既有去括号落库形态");
        assert_eq!(r.target_host, "[2001:db8::1]:8080", "带端口的 IPv6 目标保留方括号");
        let u = url("http://[::1]/api/x");
        let rest = rule_matches(&r.protocol, &r.host, &r.path, r.case_sensitive, &u).unwrap();
        assert_eq!(rest, "api/x");
        assert_eq!(
            rewrite_remote(&r, &rest, &u).unwrap(),
            "http://[2001:db8::1]:8080/m/api/x",
            "IPv6 目标拼 URL 必须补方括号且保留端口"
        );
        // 裸 IPv6 目标（无端口）同样补方括号
        let bare = remote(&json!({
            "protocol": "http", "host": "::1", "path": "/*",
            "targetHost": "::1", "targetPath": "/*"
        }));
        assert_eq!(
            rewrite_remote(&bare, "p", &url("http://[::1]/p")).unwrap(),
            "https://[::1]/p"
        );
        // cdp pattern 仅在合法 IPv6 补方括号
        let v6 = parse_local_maps(&[json!({"protocol": "http", "host": "[::1]:3000", "path": "/x", "localDir": "/d"})]).unwrap();
        assert_eq!(v6[0].host, "[::1]:3000");
        assert_eq!(cdp_url_patterns(&v6, &[]), vec!["http://[::1]:3000/x*"]);
    }

    /// 规则 host 带端口：只命中该端口；不带端口保持「该 host 任意端口」既有语义
    #[test]
    fn rule_host_with_port_matches_only_that_port() {
        // 结构化形态
        let structured = local(&json!({"protocol": "http", "host": "localhost:3000", "path": "/*", "localDir": "/d"}));
        assert_eq!(structured.host, "localhost:3000");
        assert!(rule_matches(&structured.protocol, &structured.host, &structured.path, true, &url("http://localhost:3000/a")).is_some());
        assert!(rule_matches(&structured.protocol, &structured.host, &structured.path, true, &url("http://localhost:8080/a")).is_none());
        // match 形态同样保留端口（不再静默丢端口 → 全端口命中）
        let matched = local(&json!({"match": "http://localhost:3000/*", "targetDir": "/d"}));
        assert_eq!(matched.host, "localhost:3000");
        assert!(rule_matches(&matched.protocol, &matched.host, &matched.path, true, &url("http://localhost:3000/a")).is_some());
        assert!(rule_matches(&matched.protocol, &matched.host, &matched.path, true, &url("http://localhost:8080/a")).is_none());
        // cdp pattern 合法（不包成 [localhost:3000]）
        assert_eq!(cdp_url_patterns(&[structured], &[]), vec!["http://localhost:3000/*"]);
        // 不带端口：保持任意端口命中的既有语义（跨层既有规则依赖）
        let no_port = local(&json!({"protocol": "http", "host": "example.com", "path": "/*", "localDir": "/d"}));
        assert!(rule_matches(&no_port.protocol, &no_port.host, &no_port.path, true, &url("http://example.com:8080/a")).is_some());
        // 非法端口语法 → 400
        for bad in ["localhost:abc", "localhost:0", "[::1]:x", "[localhost]:80"] {
            let v = json!({"protocol": "http", "host": bad, "localDir": "/d"});
            assert_eq!(parse_local_maps(&[v]).unwrap_err().status(), 400, "{bad}");
        }
    }
}
