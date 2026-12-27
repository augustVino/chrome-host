//! HostRules 值对象与 hosts 解析。
//! 纯函数无 IO，全部可单测；IO 在 infrastructure/hosts。
//!
//! 解析规则（逐条对应单测）：
//! - 行内注释剔除：`#` 之后内容全部去除
//! - `IP host1 host2 ...` 每行一条；不足两段跳过
//! - IP 校验：IPv4 正则；含 `:` 视为 IPv6 放行
//! - 剔除系统/回环条目（localhost、127.* 等），防止实例内 localhost 被劫持
//! - 同名 host 后者覆盖前者

use std::collections::BTreeMap;

pub(crate) const SYSTEM_HOSTNAMES: [&str; 4] =
    ["localhost", "broadcasthost", "ip6-localhost", "ip6-loopback"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRules(BTreeMap<String, String>);

impl Default for HostRules {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl HostRules {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 解析 hosts 格式文本（本地与远程同构）
    pub fn parse(text: &str) -> Self {
        let mut rules = HostRules::default();
        for raw_line in text.lines() {
            // 行内注释：# 之后全部剔除
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                continue;
            }
            let ip = parts[0];
            for host in &parts[1..] {
                rules.insert_validated(ip, host);
            }
        }
        rules
    }

    /// 单条入表：IP 校验 + 系统/回环剔除 + 主机名归一化 + 系统主机名剔除。
    /// hosts 文本与 JSON 包装（`domain::hosts_source`）共用此唯一入口——两条路径不得
    /// 各自实现校验，否则任一处遗漏都会让回环/系统条目绕过过滤（注入劫持风险）
    pub(crate) fn insert_validated(&mut self, raw_ip: &str, raw_host: &str) {
        let ip = raw_ip.trim();
        if !is_valid_ip(ip) || is_system_ip(ip) {
            return;
        }
        // 写入侧与查询侧（lookup）同款归一化：/etc/hosts 里 `host.` 这种
        // 绝对名写法合法，不归一化会导致 lookup 永远查不到
        let host = normalize_host(raw_host);
        if host.is_empty() || SYSTEM_HOSTNAMES.contains(&host.as_str()) {
            return;
        }
        self.0.insert(host, ip.to_string()); // 同名后者覆盖
    }

    /// 已校验规则并入本表（同键覆盖）。JSON 包装里的 hosts 文本段用
    pub(crate) fn merge_from(&mut self, other: HostRules) {
        self.0.extend(other.0);
    }

    /// 合并：local 打底，remote 同名覆盖（远程为准）
    pub fn merge(local: &HostRules, remote: &HostRules) -> Self {
        let mut map = local.0.clone();
        for (k, v) in &remote.0 {
            map.insert(k.clone(), v.clone());
        }
        HostRules(map)
    }

    /// 直接以映射构造（不经 parse 的回环/系统条目过滤）：代理单测需要把
    /// host 指向 127.0.0.1 的本地假上游，生产路径不得使用（cfg(test) 防误用）
    #[cfg(test)]
    pub fn from_map(map: BTreeMap<String, String>) -> Self {
        HostRules(map)
    }

    /// 代理查表：host 归一化（trim、去 `[]`、去尾 `.`、小写）后精确匹配。
    /// 归一化放在查表侧而非写入侧：规则表由 parse 保证已是小写，但请求行里
    /// 的 host 来自浏览器（`[v6.test]:443`、`Example.COM.`），形态不受控。
    pub fn lookup(&self, host: &str) -> Option<&str> {
        let host = normalize_host(host);
        self.0.get(host.as_str()).map(String::as_str)
    }

    /// 固化快照 JSON（落库 instances.host_rules）
    pub fn to_snapshot_json(&self) -> String {
        serde_json::to_string(&self.0).unwrap_or_else(|_| "{}".to_string())
    }

    /// 快照反序列化（启动重挂代理直接用它，不碰网络）。损坏时把解析错误交给
    /// 调用方决定降级方式（重挂代理按空表起 / fallback-cache 启动失败）并留痕——
    /// domain 不记日志
    pub fn from_snapshot_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str::<BTreeMap<String, String>>(json).map(HostRules)
    }
}

/// host 归一化：去首尾空白、去 IPv6 字面量方括号、去绝对名尾点、转小写。
/// ASCII 小写即可：DNS 名字里非 ASCII 只可能是 punycode 后的 ASCII。
pub(crate) fn normalize_host(host: &str) -> String {
    let host = host.trim();
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.strip_suffix(']').unwrap_or(host);
    let host = host.strip_suffix('.').unwrap_or(host);
    host.to_ascii_lowercase()
}

/// IP 校验：严格按 std 解析（IPv4 点分 / IPv6）。之前 IPv4 段只判 u16 范围会放行
/// `192.0.2.256`，含 `:` 一律放行会把任意串当地址——两者都通过创建校验、运行时代理 502，
/// 与前移校验的目标相悖
pub fn is_valid_ip(value: &str) -> bool {
    value.parse::<std::net::Ipv4Addr>().is_ok() || value.parse::<std::net::Ipv6Addr>().is_ok()
}

/// 剔除系统/回环地址：注入会把实例内 localhost 等劫持到错误地址。
/// 按解析后的地址判定而非字符串前缀：`::ffff:127.0.0.1`（IPv4-mapped IPv6 回环）、`::`（unspecified）
/// 此前都能绕过 `127.` / `::1` 前缀匹配入表。私网段（10./192.168./fc00::/7 等）继续放行——
/// 内网映射正是 hosts 注入的用途；multicast 不扩大语义
pub(crate) fn is_system_ip(ip: &str) -> bool {
    if let Ok(v4) = ip.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback() || v4.is_unspecified() || v4.is_broadcast() || v4.is_link_local();
    }
    ip.parse::<std::net::Ipv6Addr>().is_ok_and(|v6| match v6.to_ipv4_mapped() {
        // IPv4-mapped（::ffff:a.b.c.d）按内嵌的 IPv4 判定，与直写 IPv4 同一副除标准
        Some(v4) => v4.is_loopback() || v4.is_unspecified() || v4.is_broadcast() || v4.is_link_local(),
        None => v6.is_loopback() || v6.is_unspecified() || v6.is_unicast_link_local(),
    })
}

/// hostsSourceUrl 合法性：任意 http(s) URL（响应体按 hosts 文本格式解析）。
pub fn is_valid_source_url(raw: &str) -> bool {
    match url::Url::parse(raw) {
        Ok(u) => u.scheme() == "http" || u.scheme() == "https",
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
# 整行注释
10.1.1.1  a.internal.com  b.internal.com   # 行内注释
10.1.1.2  a.internal.com               # 同名后者覆盖
# 被剔除的条目
127.0.0.1  danger.com
::ffff:127.0.0.1  mapped.test
0:0:0:0:0:ffff:7f00:1  mapped-hextet.test
0.0.0.0    ads.com
::    unspecified.test
::ffff:0.0.0.0  mapped-unspecified.test
255.255.255.255  broadcast.test
169.254.1.1  linklocal-v4.test
localhost  mine.com
10.1.1.3  localhost
bad_ip     x.com
10.1.1.4  onlyip.local
"#;

    #[test]
    fn parse_extracts_dedupes_and_filters() {
        let rules = HostRules::parse(SAMPLE);
        assert_eq!(rules.len(), 3, "a/b 覆盖合并 + onlyip，共 3 条");
        let json = rules.to_snapshot_json();
        assert!(json.contains("a.internal.com"));
        assert!(json.contains("10.1.1.4"), "系统条目/坏 IP 行不入映射");
        assert!(!json.contains("danger.com"));
        assert!(!json.contains("ads.com"));
        assert!(!json.contains("mine.com"));
        assert!(!json.contains("x.com"));
        // IPv4-mapped IPv6 回环 / unspecified：此前按字符串前缀匹配可绕过入表
        assert!(!json.contains("mapped.test"), "::ffff:127.0.0.1 不得入表");
        assert!(!json.contains("mapped-hextet.test"), "0:0:0:0:0:ffff:7f00:1 不得入表");
        assert!(!json.contains("unspecified.test"), ":: 不得入表");
        assert!(!json.contains("mapped-unspecified.test"), "::ffff:0.0.0.0 不得入表");
        assert!(!json.contains("broadcast.test"), "255.255.255.255 不得入表");
        assert!(!json.contains("linklocal-v4.test"), "169.254.x.x 链路本地不得入表");
    }

    /// 查表归一化：大小写、IPv6 方括号、绝对名尾点均命中同一条；未命中 None。
    /// 这是代理热更新的查询面——规则键由 parse 小写化，而 host 来自浏览器请求行。
    #[test]
    fn lookup_normalizes_host() {
        let rules = HostRules::parse("192.0.2.1 Alpha.test\n2600:cb00::1 v6.test\n");
        assert_eq!(rules.lookup("alpha.test"), Some("192.0.2.1"));
        assert_eq!(rules.lookup("ALPHA.TEST"), Some("192.0.2.1"), "大小写不敏感");
        assert_eq!(rules.lookup(" alpha.test. "), Some("192.0.2.1"), "尾点与空白");
        assert_eq!(rules.lookup("[v6.test]"), Some("2600:cb00::1"), "IPv6 字面量方括号");
        assert_eq!(rules.lookup("beta.test"), None, "未命中");
        // 写入侧同款归一化：/etc/hosts 的绝对名写法 `host.` 必须能被 lookup 命中
        let dotted = HostRules::parse("192.0.2.9  dotted.test.\n");
        assert_eq!(dotted.lookup("dotted.test"), Some("192.0.2.9"), "尾点写入侧归一化");
    }

    /// from_map 绕过 parse 的回环过滤：代理单测把 host 指向本地假上游的前提
    #[test]
    fn from_map_keeps_loopback() {
        let mut map = BTreeMap::new();
        map.insert("api.test".to_string(), "127.0.0.1".to_string());
        let rules = HostRules::from_map(map);
        assert_eq!(rules.lookup("api.test"), Some("127.0.0.1"));
        assert!(HostRules::parse("127.0.0.1 api.test").lookup("api.test").is_none(), "parse 路径仍剔除回环");
    }

    #[test]
    fn merge_remote_overrides_local() {
        let local = HostRules::parse("10.9.9.9 shared.com\n10.9.9.8 local-only.com\n");
        let remote = HostRules::parse("10.1.1.1 shared.com\n");
        let merged = HostRules::merge(&local, &remote);
        assert_eq!(merged.len(), 2);
        let json = merged.to_snapshot_json();
        assert!(json.contains("10.1.1.1"), "远程覆盖同名");
        assert!(json.contains("local-only.com"), "本地独有保留");
    }

    #[test]
    fn ipv6_entries_pass_but_linklocal_and_loopback_filtered() {
        let rules = HostRules::parse("2400:cb00::1 v6.local\nfe80::1 link.local\n::1 loop.v6\n");
        assert!(rules.to_snapshot_json().contains("v6.local"), "全球单播 IPv6 放行");
        assert!(!rules.to_snapshot_json().contains("link.local"), "链路本地 fe80:: 剧除");
        assert!(!rules.to_snapshot_json().contains("loop.v6"), "回环 ::1 剧除");
    }

    /// 快照往返：启动重挂代理只靠快照、不碰网络，反序列化必须无损；损坏返回 Err
    /// 而非吞成空表（降级与留痕由调用方决定），不 panic
    #[test]
    fn snapshot_json_roundtrip() {
        let rules = HostRules::parse("10.1.1.1 a.internal.com\n10.1.1.2 b.internal.com\n");
        let back = HostRules::from_snapshot_json(&rules.to_snapshot_json()).unwrap();
        assert_eq!(back, rules);
        assert_eq!(back.lookup("a.internal.com"), Some("10.1.1.1"));
        assert!(HostRules::from_snapshot_json("not json").is_err(), "损坏快照交给调用方降级");
        assert!(HostRules::from_snapshot_json("[1,2]").is_err(), "形状不对同样是损坏");
        assert_eq!(
            HostRules::from_snapshot_json("{}").unwrap(),
            HostRules::default(),
            "空对象 = 合法的空快照"
        );
    }

    /// 任意 http(s) URL 合法（响应体按 hosts 文本解析）；其他协议/非 URL 拒绝
    #[test]
    fn source_url_accepts_any_http_url() {
        assert!(is_valid_source_url("https://example.com/hosts.txt"));
        assert!(is_valid_source_url("https://example.com/hosts/qa.txt"));
        assert!(!is_valid_source_url("ftp://example.com/hosts"));
        assert!(!is_valid_source_url("not-a-url"));
    }
}
