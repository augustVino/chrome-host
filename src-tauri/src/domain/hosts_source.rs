//! hosts 配置源解析（本地 / 远程同构）。
//! 纯函数零 IO，全部可单测；IO 在 infrastructure/hosts/resolver。
//!
//! 源文本支持两种形态（由首字符区分，单一入口 [`parse_source_body`]）：
//! - hosts 纯文本（沿用 [`HostRules::parse`] 的全部规则）；
//! - JSON 包装（首字符 `{` 或 `[`，[`parse_source_body`] 先做去 BOM + trim 再判定）。
//!
//! JSON 包装形态（明确文档契约）：
//! 1. 顶层条目数组：`[{"ip":"192.0.2.1","host":"a.example.com"}, ...]`
//! 2. `{ "content": "<hosts 文本>" }`
//! 3. `{ "hosts": "<hosts 文本>" }` 或 `{ "hosts": [entries] }`
//! 4. `{ "list": [entries] }`
//! 5. `{ "data": { "content?": "...", "hosts?": "...|[entries]", "list?": [entries] } }`
//! 条目字段别名：`ip|address`、`host|domain|hostname`；可选 `enabled`（仅布尔 `false` 跳过，
//! 缺省/其它形态按启用）；未知字段忽略。条目缺少必填字段、字段非字符串或为空串 → 跳过该条目
//! （不当作错误：整个包装解析出 0 条有效条目时由调用方按 `HOSTS_EMPTY` 处理）。
//! 同一对象里多个包装字段并存时按 content → hosts → list → data 顺序依次并入，后者同键覆盖。
//! 条目数与 hosts 文本条目行数合计上限 [`MAX_SOURCE_ENTRIES`]，超限明确报错（防御上限；
//! 响应体字节上限由 resolver 控制）。
//!
//! 安全红线：JSON 条目与 hosts 文本走同一套校验/归一化（[`HostRules::insert_validated`]：
//! IP 合法性 + 回环/系统 IP 剔除 + 主机名归一化 + 系统主机名剔除），不存在绕过路径。

use std::fmt;

use serde_json::Value;

use super::hosts::HostRules;

/// 单个 hosts 源最多接受的条目数（JSON 数组元素数 + hosts 文本条目行数）
pub const MAX_SOURCE_ENTRIES: usize = 50_000;

const SUPPORTED_SHAPES: &str = "支持的 JSON 包装：顶层条目数组 [..]、\
{\"content\":\"<hosts 文本>\"}、{\"hosts\":\"<hosts 文本>\" 或 \"hosts\":[条目]}、\
{\"list\":[条目]}、{\"data\":{\"content?\":...,\"hosts?\":...,\"list?\":...}}；\
条目字段 ip|address + host|domain|hostname，可选 enabled";

/// 源解析失败原因。调用方（resolver）统一映射为 400 `HOSTS_SOURCE_INVALID`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostsSourceParseError {
    /// JSON 语法错误
    InvalidJson(String),
    /// JSON 合法但无受支持包装 / 字段类型不符
    UnsupportedShape(String),
    /// 条目数超过 [`MAX_SOURCE_ENTRIES`]
    TooManyEntries,
}

impl fmt::Display for HostsSourceParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(reason) => write!(f, "hosts JSON 语法错误: {reason}"),
            Self::UnsupportedShape(reason) => {
                write!(f, "hosts JSON 结构不受支持: {reason}（{SUPPORTED_SHAPES}）")
            }
            Self::TooManyEntries => {
                write!(f, "hosts 条目数超过上限 {MAX_SOURCE_ENTRIES}")
            }
        }
    }
}

impl std::error::Error for HostsSourceParseError {}

/// 解析 hosts 源文本：去 UTF-8 BOM → trim → 空则空表；首字符 `{`/`[` 走 JSON 包装，
/// 否则按 hosts 文本复用 [`HostRules::parse`]。本地 Local 与远程 Remote 共用此唯一入口
pub fn parse_source_body(body: &str) -> Result<HostRules, HostsSourceParseError> {
    let trimmed = body.trim();
    let trimmed = trimmed.strip_prefix('\u{feff}').unwrap_or(trimmed).trim();
    if trimmed.is_empty() {
        return Ok(HostRules::default());
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        parse_json_source(trimmed)
    } else {
        let mut acc = Acc::default();
        acc.add_text(trimmed)?;
        Ok(acc.rules)
    }
}

/// JSON 包装累积器：统一计数（条目上限）与入表（复用同一校验入口）
#[derive(Default)]
struct Acc {
    rules: HostRules,
    entries: usize,
}

impl Acc {
    fn count_entry(&mut self) -> Result<(), HostsSourceParseError> {
        self.entries += 1;
        if self.entries > MAX_SOURCE_ENTRIES {
            return Err(HostsSourceParseError::TooManyEntries);
        }
        Ok(())
    }

    /// hosts 文本段：先按与 parse 相同的「有效条目行」口径计数，再复用 HostRules::parse
    fn add_text(&mut self, text: &str) -> Result<(), HostsSourceParseError> {
        let mut lines = 0usize;
        for raw_line in text.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut tokens = line.split_whitespace();
            if tokens.next().is_some() && tokens.next().is_some() {
                lines += 1;
            }
        }
        if self.entries + lines > MAX_SOURCE_ENTRIES {
            return Err(HostsSourceParseError::TooManyEntries);
        }
        self.entries += lines;
        self.rules.merge_from(HostRules::parse(text));
        Ok(())
    }

    /// 条目数组：逐项计数（含被跳过项，防御上限按原始元素数），有效条目走
    /// [`HostRules::insert_validated`] 与 hosts 文本完全同一套校验/归一化
    fn add_entries(&mut self, items: &[Value]) -> Result<(), HostsSourceParseError> {
        for item in items {
            self.count_entry()?;
            let Some(obj) = item.as_object() else { continue };
            if matches!(obj.get("enabled"), Some(Value::Bool(false))) {
                continue;
            }
            let ip = pick_str(obj, &["ip", "address"]);
            let host = pick_str(obj, &["host", "domain", "hostname"]);
            let (Some(ip), Some(host)) = (ip, host) else { continue };
            self.rules.insert_validated(ip, host);
        }
        Ok(())
    }

    fn add_wrapper(&mut self, obj: &serde_json::Map<String, Value>) -> Result<(), HostsSourceParseError> {
        let mut matched = false;
        if let Some(v) = obj.get("content") {
            matched = true;
            let text = v.as_str().ok_or_else(|| {
                HostsSourceParseError::UnsupportedShape("字段 content 须为 hosts 文本字符串".into())
            })?;
            self.add_text(text)?;
        }
        if let Some(v) = obj.get("hosts") {
            matched = true;
            match v {
                Value::String(text) => self.add_text(text)?,
                Value::Array(items) => self.add_entries(items)?,
                _ => {
                    return Err(HostsSourceParseError::UnsupportedShape(
                        "字段 hosts 须为 hosts 文本字符串或条目数组".into(),
                    ))
                }
            }
        }
        if let Some(v) = obj.get("list") {
            matched = true;
            let items = v.as_array().ok_or_else(|| {
                HostsSourceParseError::UnsupportedShape("字段 list 须为条目数组".into())
            })?;
            self.add_entries(items)?;
        }
        if let Some(v) = obj.get("data") {
            matched = true;
            let inner = v.as_object().ok_or_else(|| {
                HostsSourceParseError::UnsupportedShape("字段 data 须为对象".into())
            })?;
            self.add_wrapper(inner)?;
        }
        if !matched {
            return Err(HostsSourceParseError::UnsupportedShape(
                "未找到受支持的包装字段（content / hosts / list / data）".into(),
            ));
        }
        Ok(())
    }
}

fn parse_json_source(text: &str) -> Result<HostRules, HostsSourceParseError> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| HostsSourceParseError::InvalidJson(e.to_string()))?;
    let mut acc = Acc::default();
    match &value {
        Value::Array(items) => acc.add_entries(items)?,
        Value::Object(obj) => acc.add_wrapper(obj)?,
        _ => {
            return Err(HostsSourceParseError::UnsupportedShape(
                "顶层须为条目数组或包装对象".into(),
            ))
        }
    }
    Ok(acc.rules)
}

/// 取别名中第一个非空字符串字段；缺失/非字符串/空串 → None
fn pick_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hosts 文本路径与 HostRules::parse 同构（含注释、多域名、坏 IP、同名后者覆盖）
    #[test]
    fn text_body_reuses_hosts_parse() {
        let body = "# 注释\n192.0.2.1  a.example.com  b.example.com # 行内\n192.0.2.2  a.example.com\nbad_ip x.example.com\n";
        let rules = parse_source_body(body).unwrap();
        assert_eq!(rules.lookup("a.example.com"), Some("192.0.2.2"), "同名后者覆盖");
        assert_eq!(rules.lookup("b.example.com"), Some("192.0.2.1"));
        assert_eq!(rules.lookup("x.example.com"), None, "坏 IP 不入表");
    }

    /// 空 / 纯空白 / BOM-only → 空表（调用方按 HOSTS_EMPTY 处理）
    #[test]
    fn empty_body_yields_empty_rules() {
        for body in ["", "   \n\t ", "\u{feff}", "\u{feff}  \n"] {
            let rules = parse_source_body(body).unwrap();
            assert!(rules.is_empty(), "{body:?} 应为空表");
        }
    }

    /// BOM 开头 + JSON / hosts 文本均可解析（BOM 不得影响首字符判定）
    #[test]
    fn bom_is_stripped_before_shape_detection() {
        let json = "\u{feff}  {\"hosts\": \"192.0.2.1 bom-json.example.com\"}";
        assert_eq!(
            parse_source_body(json).unwrap().lookup("bom-json.example.com"),
            Some("192.0.2.1")
        );
        let text = "\u{feff}192.0.2.2 bom-text.example.com";
        assert_eq!(
            parse_source_body(text).unwrap().lookup("bom-text.example.com"),
            Some("192.0.2.2")
        );
    }

    /// 五类 JSON 包装全部受支持，且字段别名都认
    #[test]
    fn json_wrappers_all_supported() {
        // 1. 顶层数组
        let top_array = r#"[{"ip":"192.0.2.1","host":"a.example.com"}]"#;
        assert_eq!(parse_source_body(top_array).unwrap().lookup("a.example.com"), Some("192.0.2.1"));

        // 2. content 文本
        let content = r#"{"content":"192.0.2.2 content.example.com"}"#;
        assert_eq!(parse_source_body(content).unwrap().lookup("content.example.com"), Some("192.0.2.2"));

        // 3a. hosts 文本
        let hosts_text = r#"{"hosts":"192.0.2.3 hosts-text.example.com"}"#;
        assert_eq!(parse_source_body(hosts_text).unwrap().lookup("hosts-text.example.com"), Some("192.0.2.3"));

        // 3b. hosts 数组（含别名 address / domain / hostname）
        let hosts_array = r#"{"hosts":[{"address":"192.0.2.4","domain":"hosts-array.example.com"},{"ip":"192.0.2.5","hostname":"alias3.example.com"}]}"#;
        let rules = parse_source_body(hosts_array).unwrap();
        assert_eq!(rules.lookup("hosts-array.example.com"), Some("192.0.2.4"));
        assert_eq!(rules.lookup("alias3.example.com"), Some("192.0.2.5"));

        // 4. list 数组
        let list = r#"{"list":[{"ip":"192.0.2.6","host":"list.example.com"}]}"#;
        assert_eq!(parse_source_body(list).unwrap().lookup("list.example.com"), Some("192.0.2.6"));

        // 5. data 包装（content / hosts / list 三种内层）
        let data = r#"{"data":{"content":"192.0.2.7 data-content.example.com","hosts":[{"ip":"192.0.2.8","host":"data-hosts.example.com"}],"list":[{"ip":"192.0.2.9","host":"data-list.example.com"}]}}"#;
        let rules = parse_source_body(data).unwrap();
        assert_eq!(rules.lookup("data-content.example.com"), Some("192.0.2.7"));
        assert_eq!(rules.lookup("data-hosts.example.com"), Some("192.0.2.8"));
        assert_eq!(rules.lookup("data-list.example.com"), Some("192.0.2.9"));
    }

    /// enabled:false 跳过；缺省 / true / 非布尔形态按启用；未知字段忽略；
    /// 缺必填字段 / 非字符串 / 空串条目跳过
    #[test]
    fn json_entries_enabled_and_malformed_fields() {
        let body = r#"{"list":[
            {"ip":"192.0.2.1","host":"on.example.com"},
            {"ip":"192.0.2.2","host":"off.example.com","enabled":false},
            {"ip":"192.0.2.3","host":"on2.example.com","enabled":true,"extra":123},
            {"ip":"192.0.2.4","host":"str-enabled.example.com","enabled":"false"},
            {"ip":"192.0.2.5"},
            {"host":"no-ip.example.com"},
            {"ip":123,"host":"non-string-ip.example.com"},
            {"ip":"192.0.2.6","host":""},
            "not-an-object",
            42
        ]}"#;
        let rules = parse_source_body(body).unwrap();
        assert_eq!(rules.lookup("on.example.com"), Some("192.0.2.1"));
        assert_eq!(rules.lookup("off.example.com"), None, "enabled:false 跳过");
        assert_eq!(rules.lookup("on2.example.com"), Some("192.0.2.3"));
        assert_eq!(rules.lookup("str-enabled.example.com"), Some("192.0.2.4"), "非布尔 enabled 按缺省启用");
        assert_eq!(rules.lookup("no-ip.example.com"), None);
        assert_eq!(rules.lookup("non-string-ip.example.com"), None);
        assert_eq!(rules.len(), 3, "仅 3 条有效条目");
    }

    /// JSON 条目与 hosts 文本同一套校验：回环 / 系统 IP / 系统主机名 / 非法 IP 全部剔除
    #[test]
    fn json_entries_apply_same_loopback_and_system_filters() {
        let body = r#"{"hosts":[
            {"ip":"127.0.0.1","host":"loop-v4.example.com"},
            {"ip":"::1","host":"loop-v6.example.com"},
            {"ip":"::ffff:127.0.0.1","host":"mapped.example.com"},
            {"ip":"0.0.0.0","host":"unspecified.example.com"},
            {"ip":"169.254.1.1","host":"linklocal.example.com"},
            {"ip":"fe80::1","host":"linklocal-v6.example.com"},
            {"ip":"192.0.2.1","host":"localhost"},
            {"ip":"192.0.2.2","host":"ip6-loopback"},
            {"ip":"not-an-ip","host":"badip.example.com"},
            {"ip":"192.0.2.3","host":"ok.example.com"}
        ]}"#;
        let rules = parse_source_body(body).unwrap();
        assert_eq!(rules.len(), 1, "只有 ok.example.com 入表: {}", rules.to_snapshot_json());
        assert_eq!(rules.lookup("ok.example.com"), Some("192.0.2.3"));
        for filtered in [
            "loop-v4.example.com",
            "loop-v6.example.com",
            "mapped.example.com",
            "unspecified.example.com",
            "linklocal.example.com",
            "linklocal-v6.example.com",
            "localhost",
            "ip6-loopback",
            "badip.example.com",
        ] {
            assert_eq!(rules.lookup(filtered), None, "{filtered} 必须被剔除");
        }
    }

    /// 同名覆盖：JSON 数组后者覆盖前者；对象多包装字段并存按 content→hosts→list→data 后者覆盖
    #[test]
    fn json_same_name_last_wins() {
        let body = r#"[{"ip":"192.0.2.1","host":"dup.example.com"},{"ip":"192.0.2.2","host":"dup.example.com"}]"#;
        assert_eq!(parse_source_body(body).unwrap().lookup("dup.example.com"), Some("192.0.2.2"));

        let multi = r#"{"content":"192.0.2.1 multi.example.com","hosts":"192.0.2.2 multi.example.com","list":[{"ip":"192.0.2.3","host":"multi.example.com"}]}"#;
        assert_eq!(parse_source_body(multi).unwrap().lookup("multi.example.com"), Some("192.0.2.3"));
    }

    /// JSON 合法但为空包装 / 全被过滤 → Ok 空表（由 resolver 映射 HOSTS_EMPTY）
    #[test]
    fn json_empty_result_is_ok_empty() {
        assert!(parse_source_body("[]").unwrap().is_empty());
        assert!(parse_source_body(r##"{"content":"# only comment"}"##).unwrap().is_empty());
        assert!(parse_source_body(r#"{"list":[]}"#).unwrap().is_empty());
        assert!(parse_source_body(r#"{"list":[{"ip":"127.0.0.1","host":"loop.example.com"}]}"#)
            .unwrap()
            .is_empty());
        // 未知结构是错误而不是空表
        assert!(matches!(
            parse_source_body("{}"),
            Err(HostsSourceParseError::UnsupportedShape(_))
        ));
    }

    /// 坏 JSON 语法 → InvalidJson（显式报错，不静默当 hosts 文本）；
    /// 未知结构 / 字段类型不符 → UnsupportedShape 且消息列出支持的包装字段
    #[test]
    fn json_errors_are_explicit() {
        let err = parse_source_body("{ \"hosts\": ").unwrap_err();
        assert!(matches!(err, HostsSourceParseError::InvalidJson(_)), "{err}");
        assert!(err.to_string().contains("语法错误"), "{err}");

        let err = parse_source_body(r#"{"foo":"bar"}"#).unwrap_err();
        assert!(matches!(err, HostsSourceParseError::UnsupportedShape(_)), "{err}");
        let msg = err.to_string();
        for field in ["content", "hosts", "list", "data", "ip|address", "enabled"] {
            assert!(msg.contains(field), "消息应列出 {field}: {msg}");
        }

        let err = parse_source_body(r#"{"hosts":123}"#).unwrap_err();
        assert!(matches!(err, HostsSourceParseError::UnsupportedShape(_)), "{err}");
        let err = parse_source_body(r#"{"list":{"ip":"192.0.2.1"}}"#).unwrap_err();
        assert!(matches!(err, HostsSourceParseError::UnsupportedShape(_)), "{err}");
        let err = parse_source_body(r#"{"data":[]}"#).unwrap_err();
        assert!(matches!(err, HostsSourceParseError::UnsupportedShape(_)), "{err}");
        let err = parse_source_body(r#"{"data":{"other":1}}"#).unwrap_err();
        assert!(matches!(err, HostsSourceParseError::UnsupportedShape(_)), "{err}");
    }

    /// 条目上限：JSON 数组元素数、hosts 文本条目行数分别与合计都受 MAX_SOURCE_ENTRIES 约束
    #[test]
    fn entry_limit_is_enforced() {
        let entries: Vec<String> = (0..=MAX_SOURCE_ENTRIES)
            .map(|i| format!(r#"{{"ip":"192.0.2.1","host":"h{i}.example.com"}}"#))
            .collect();
        let at_limit = format!("[{}]", entries[..MAX_SOURCE_ENTRIES].join(","));
        assert_eq!(parse_source_body(&at_limit).unwrap().len(), MAX_SOURCE_ENTRIES, "恰好上限可过");
        let over_limit = format!("[{}]", entries.join(","));
        assert_eq!(parse_source_body(&over_limit).unwrap_err(), HostsSourceParseError::TooManyEntries);

        // hosts 文本（本地 / content 内嵌）同口径
        let text: String = (0..=MAX_SOURCE_ENTRIES)
            .map(|i| format!("192.0.2.1 h{i}.example.com\n"))
            .collect();
        assert_eq!(parse_source_body(&text).unwrap_err(), HostsSourceParseError::TooManyEntries);
        let content = serde_json::json!({ "content": text }).to_string();
        assert_eq!(parse_source_body(&content).unwrap_err(), HostsSourceParseError::TooManyEntries);
    }

    /// 合计上限：content 文本 + list 数组条目共享同一计数
    #[test]
    fn entry_limit_counts_across_wrappers() {
        let text: String = (0..MAX_SOURCE_ENTRIES / 2 + 1)
            .map(|i| format!("192.0.2.1 t{i}.example.com\n"))
            .collect();
        let list: Vec<String> = (0..MAX_SOURCE_ENTRIES / 2)
            .map(|i| format!(r#"{{"ip":"192.0.2.2","host":"l{i}.example.com"}}"#))
            .collect();
        let body = serde_json::json!({ "content": text, "list": list }).to_string();
        assert_eq!(parse_source_body(&body).unwrap_err(), HostsSourceParseError::TooManyEntries);
    }

}
