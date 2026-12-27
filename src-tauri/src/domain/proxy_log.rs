//! 代理归因日志的纯数据结构：请求日志环、hosts 命中统计、条目形状。
//!
//! 零 IO：落盘与并发锁由 infrastructure 层承担，本模块只保证
//! 「环溢出诚实披露」「序列化字段形状」「URL 脱敏口径」三条不变量。
//!
//! `ts` / `last_hit_at` 统一使用 ISO 8601 UTC 毫秒（`2024-03-09T16:00:00.500Z`），
//! 与诊断 HAR `startedDateTime` 同口径，读日志的人无需区分数值时间戳单位。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::domain::hosts::normalize_host;

/// 内存日志环容量
pub const PROXY_LOG_CAPACITY: usize = 2000;
/// 落盘 JSONL 保留的最大行数（超出裁剪最旧行）
pub const PROXY_LOG_FILE_MAX_LINES: usize = 10000;
/// 错误摘要字符上限（避免把整段底层错误堆栈写进每行日志）
const ERROR_MAX_CHARS: usize = 300;

/// 归因类别（求值顺序即枚举声明序）：
/// - `hosts`：命中 hosts 规则，直连映射 IP
/// - `local-map`：命中代理套组的本地目录映射，由本机文件响应
/// - `remote-map`：命中代理套组的远程 URL 改写，按改写后的目标转发
/// - `upstream`：未命中规则，经上游代理（实例套组级或全局）
/// - `direct`：未命中规则且无上游，按原 host 直连
/// - `error`：建连失败（失败摘要见 `error`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyKind {
    Hosts,
    /// 字面量 `local-map`（serde 的 lowercase 只会小写不插连字符，显式 rename 钉住契约）
    #[serde(rename = "local-map")]
    LocalMap,
    #[serde(rename = "remote-map")]
    RemoteMap,
    Upstream,
    Direct,
    Error,
}

impl ProxyKind {
    /// 字面量形态（与 serde rename 一致）。生产路径经 serde 序列化落盘，本方法只给
    /// 单测做 parse/as_str 互逆断言用
    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            ProxyKind::Hosts => "hosts",
            ProxyKind::LocalMap => "local-map",
            ProxyKind::RemoteMap => "remote-map",
            ProxyKind::Upstream => "upstream",
            ProxyKind::Direct => "direct",
            ProxyKind::Error => "error",
        }
    }

    /// 解析查询参数里的 kind 字面量；未知值 → None
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hosts" => Some(ProxyKind::Hosts),
            "local-map" => Some(ProxyKind::LocalMap),
            "remote-map" => Some(ProxyKind::RemoteMap),
            "upstream" => Some(ProxyKind::Upstream),
            "direct" => Some(ProxyKind::Direct),
            "error" => Some(ProxyKind::Error),
            _ => None,
        }
    }
}

/// 单条代理请求日志（对外 JSON 形状即本结构，camelCase）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyLogEntry {
    /// ISO 8601 UTC 毫秒（条目结束时刻）
    pub ts: String,
    pub kind: ProxyKind,
    /// `CONNECT` 或 HTTP 方法原样
    pub method: String,
    /// 归一化后的请求主机（与 hosts 查表同口径：小写、去方括号/尾点）
    pub host: String,
    /// 链路归因 URL：只保留 `scheme://host[:port]/path`（去掉 query 与 fragment）；
    /// CONNECT 为 `https://host:port`；明文 HTTP 由原始 absolute/origin 形式拼出
    pub url: String,
    /// 明文 HTTP 的响应状态码；CONNECT 隧道无响应状态（None）
    pub status: Option<u16>,
    /// 从收到请求头到转发结束的耗时（毫秒）
    pub duration_ms: Option<u64>,
    /// 实际出口：命中 hosts 为 `映射IP:端口`；经上游为上游地址；直连为空串
    pub upstream: String,
    /// 失败摘要（建连失败/转发失败）；成功为 None
    pub error: Option<String>,
}

/// 单个 hosts 映射的命中统计（键为归一化 host；对外的 host 字段由展示层平铺）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHitStat {
    /// hosts 规则里配置的映射 IP
    pub configured_ip: String,
    /// 最近一次实际连接的 peer 地址（`ip:port`）
    pub last_peer_addr: String,
    /// 命中次数（只增；代理重建后归零）
    pub hits: u64,
    /// 最近命中时刻（ISO 8601 UTC 毫秒）
    pub last_hit_at: String,
}

/// 当前时刻的 ISO 8601 UTC 毫秒字符串（统一时间口径的唯一入口）
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// URL 归一化入库口径：只保留 `scheme://host[:port]/path`，去掉 `?query` 与 `#fragment`。
/// 代理日志只用于链路归因（host 另有独立字段），query/fragment 对归因无价值；
/// query 常携带一次性令牌/密钥（如 `cup2key`），红名单词表存在漏网风险，
/// 因此在入库口直接截断，而不是依赖敏感词替换。
pub fn sanitize_url(raw: &str) -> String {
    let without_fragment = raw.split('#').next().unwrap_or(raw);
    without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment)
        .to_string()
}

/// 错误摘要：截断到固定字符数并追加标记，保留原始错误归因
pub fn summarize_error(msg: &str) -> String {
    let count = msg.chars().count();
    if count <= ERROR_MAX_CHARS {
        return msg.to_string();
    }
    let head: String = msg.chars().take(ERROR_MAX_CHARS).collect();
    format!("{head}…")
}

/// 归一化 host（与 hosts 查表同口径）
pub fn normalize_log_host(host: &str) -> String {
    normalize_host(host)
}

/// 固定容量日志环：溢出丢最旧并累计 `dropped`，`snapshot(limit, kinds)` 取最新 N 条
/// （时间正序，便于调用方直接倒序展示）。`clear()` 同时重置 dropped。
#[derive(Debug, Clone)]
pub struct ProxyLogRing {
    capacity: usize,
    dropped: u64,
    entries: VecDeque<ProxyLogEntry>,
}

impl ProxyLogRing {
    pub fn new(capacity: usize) -> Self {
        ProxyLogRing {
            capacity: capacity.max(1),
            dropped: 0,
            entries: VecDeque::new(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 入环：容量满时丢最旧一条并累计 dropped
    pub fn push(&mut self, entry: ProxyLogEntry) {
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.dropped += 1;
        }
        self.entries.push_back(entry);
    }

    /// 最新 `limit` 条（时间正序）；可选 kind 过滤在取尾部前应用；limit = 0 → 空
    pub fn snapshot(
        &self,
        limit: usize,
        kinds: Option<&[ProxyKind]>,
    ) -> Vec<ProxyLogEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let mut tail: Vec<ProxyLogEntry> = self
            .entries
            .iter()
            .rev()
            .filter(|e| kinds.map_or(true, |ks| ks.contains(&e.kind)))
            .take(limit)
            .cloned()
            .collect();
        tail.reverse();
        tail
    }

    /// 清空条目并重置 dropped（清日志语义）
    pub fn clear(&mut self) {
        self.entries.clear();
        self.dropped = 0;
    }
}

impl Default for ProxyLogRing {
    fn default() -> Self {
        ProxyLogRing::new(PROXY_LOG_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(host: &str) -> ProxyLogEntry {
        ProxyLogEntry {
            ts: "2024-03-09T16:00:00.500Z".into(),
            kind: ProxyKind::Hosts,
            method: "GET".into(),
            host: host.into(),
            url: "https://a.test/x".into(),
            status: Some(200),
            duration_ms: Some(12),
            upstream: "127.0.0.1:80".into(),
            error: None,
        }
    }

    #[test]
    fn ring_overflow_drops_oldest_and_accumulates_dropped() {
        let mut ring = ProxyLogRing::new(3);
        for i in 0..5 {
            let mut e = entry(&format!("h{i}.test"));
            e.error = Some(format!("{i}"));
            ring.push(e);
        }
        assert_eq!(ring.snapshot(usize::MAX, None).len(), 3, "容量固定");
        let snap = ring.snapshot(10, None);
        let hosts: Vec<&str> = snap.iter().map(|e| e.host.as_str()).collect();
        assert_eq!(hosts, vec!["h2.test", "h3.test", "h4.test"], "丢最旧保留最新，时间正序");
        assert_eq!(ring.dropped(), 2, "dropped 累计");
        assert_eq!(ring.capacity(), 3);
    }

    #[test]
    fn snapshot_returns_tail_and_respects_limit() {
        let mut ring = ProxyLogRing::default();
        for i in 0..5 {
            ring.push(entry(&format!("h{i}.test")));
        }
        assert_eq!(
            ring.snapshot(2, None).iter().map(|e| e.host.clone()).collect::<Vec<_>>(),
            vec!["h3.test", "h4.test"]
        );
        assert!(ring.snapshot(0, None).is_empty());
        assert_eq!(ring.snapshot(100, None).len(), 5);
        assert_eq!(ring.capacity(), PROXY_LOG_CAPACITY);
    }

    #[test]
    fn snapshot_filters_by_kind_then_takes_tail() {
        let mut ring = ProxyLogRing::new(10);
        for (i, kind) in [
            ProxyKind::Direct,
            ProxyKind::Hosts,
            ProxyKind::Direct,
            ProxyKind::Error,
            ProxyKind::Hosts,
        ]
        .into_iter()
        .enumerate()
        {
            let mut e = entry(&format!("h{i}.test"));
            e.kind = kind;
            ring.push(e);
        }
        let hosts = ring.snapshot(10, Some(&[ProxyKind::Hosts]));
        assert_eq!(
            hosts.iter().map(|e| e.host.as_str()).collect::<Vec<_>>(),
            vec!["h1.test", "h4.test"],
            "只保留命中 kind，时间正序"
        );
        let tail = ring.snapshot(1, Some(&[ProxyKind::Direct]));
        assert_eq!(
            tail.iter().map(|e| e.host.as_str()).collect::<Vec<_>>(),
            vec!["h2.test"],
            "limit 在过滤后取尾部（不是先取尾部再过滤）"
        );
        let multi = ring.snapshot(2, Some(&[ProxyKind::Error, ProxyKind::Hosts]));
        assert_eq!(
            multi.iter().map(|e| e.host.as_str()).collect::<Vec<_>>(),
            vec!["h3.test", "h4.test"]
        );
        assert!(ring
            .snapshot(10, Some(&[ProxyKind::Upstream]))
            .is_empty());
        assert_eq!(ring.snapshot(3, None).len(), 3, "None 不过滤");
    }

    #[test]
    fn clear_resets_entries_and_dropped() {
        let mut ring = ProxyLogRing::new(1);
        ring.push(entry("a.test"));
        ring.push(entry("b.test"));
        assert_eq!(ring.dropped(), 1);
        ring.clear();
        assert!(ring.snapshot(usize::MAX, None).is_empty());
        assert_eq!(ring.dropped(), 0);
        assert_eq!(ring.capacity(), 1, "容量不因 clear 变化");
    }

    #[test]
    fn serializes_camel_case_shape() {
        let e = entry("api.example.com");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "hosts");
        assert_eq!(v["durationMs"], 12);
        assert_eq!(v["upstream"], "127.0.0.1:80");
        assert!(v["url"].is_string());
        assert!(v.get("duration_ms").is_none(), "禁止 snake_case 泄漏");
        let kinds: Vec<String> = [
            ProxyKind::Hosts, ProxyKind::LocalMap, ProxyKind::RemoteMap, ProxyKind::Upstream,
            ProxyKind::Direct, ProxyKind::Error,
        ]
        .iter()
        .map(|k| serde_json::to_value(k).unwrap().as_str().unwrap().to_string())
        .collect();
        assert_eq!(kinds, vec!["hosts", "local-map", "remote-map", "upstream", "direct", "error"]);
        for k in ["hosts", "local-map", "remote-map", "upstream", "direct", "error"] {
            assert_eq!(ProxyKind::parse(k).map(|k| k.as_str()), Some(k), "parse/as_str 互逆");
        }
        assert_eq!(ProxyKind::parse("bogus"), None);

        let hit = HostHitStat {
            configured_ip: "192.0.2.10".into(),
            last_peer_addr: "192.0.2.10:443".into(),
            hits: 3,
            last_hit_at: now_iso(),
        };
        let hv = serde_json::to_value(&hit).unwrap();
        assert_eq!(hv["configuredIp"], "192.0.2.10");
        assert_eq!(hv["lastPeerAddr"], "192.0.2.10:443");
        assert_eq!(hv["hits"], 3);
        assert!(hv["lastHitAt"].is_string());
    }

    #[test]
    fn url_and_error_sanitization_are_bounded() {
        assert_eq!(
            sanitize_url("https://api.example.com/x?token=abc&q=1"),
            "https://api.example.com/x",
            "query 整段丢弃（令牌不进日志）"
        );
        assert_eq!(
            sanitize_url("https://api.example.com/x?token=abc#frag"),
            "https://api.example.com/x",
            "query 与 fragment 都丢弃"
        );
        assert_eq!(
            sanitize_url("https://api.example.com/path#access_token=abc"),
            "https://api.example.com/path",
            "fragment 里的令牌同样不落日志"
        );
        assert_eq!(
            sanitize_url("https://h:443"),
            "https://h:443",
            "CONNECT 形态（无 path/query）原样保留"
        );
        let long = "x".repeat(ERROR_MAX_CHARS + 10);
        let summary = summarize_error(&long);
        assert_eq!(summary.chars().count(), ERROR_MAX_CHARS + 1, "截断并追加省略号");
        assert_eq!(summarize_error("short"), "short");
    }

    #[test]
    fn host_normalization_matches_lookup() {
        assert_eq!(normalize_log_host("[Example.COM]"), "example.com");
        assert_eq!(normalize_log_host("Example.COM."), "example.com");
        assert_eq!(normalize_log_host(" ::1 "), "::1");
    }
}
