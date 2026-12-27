use serde::{Deserialize, Serialize};

/// 实例登录态回写环境身份层的策略（session_capture）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SessionCapture {
    /// 全手动：实例关闭不回写身份层（跑登出测试/多账号轮换的环境）
    Off,
    /// 默认：身份层为空时，第一个带有效 Cookie 关闭的实例自动升级为身份
    #[default]
    FirstLogin,
    /// 每次实例关闭都回写（单账号、单人使用、明确知道自己在干嘛的环境）
    Always,
}

impl SessionCapture {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "first-login" => Some(Self::FirstLogin),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::FirstLogin => "first-login",
            Self::Always => "always",
        }
    }
    /// DB 脏数据兼容：未知值回退默认档
    pub fn from_db(s: &str) -> Self {
        Self::parse(s).unwrap_or_default()
    }
}

/// hosts 配置源类型：本地文本 / 远程 URL
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostsSourceType {
    Local,
    /// 旧客户端不传 hostsSourceType 时的缺省档（与 DB 列默认 'remote' 一致）
    #[default]
    Remote,
}

impl HostsSourceType {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "local" => Some(Self::Local),
            "remote" => Some(Self::Remote),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// hosts 解析输入（由 `Environment::hosts_source` 派生，见 resolver）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostsSource {
    None,
    Local(String),
    Remote(String),
}

/// Environment
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub id: String,
    pub name: String,
    pub hosts_source_type: HostsSourceType,
    /// 本地 hosts 格式文本（type=local 时有值）
    pub hosts_local_text: Option<String>,
    /// 远程 hosts 源 URL（type=remote 时有值）
    pub hosts_source_url: Option<String>,
    pub icon: Option<String>,
    /// 附加启动参数（高级逃生口）
    pub startup_args: Option<String>,
    pub keep_alive: bool,
    /// 登录态回写策略（见 SessionCapture）
    pub session_capture: SessionCapture,
    /// 环境身份色覆盖（g1..g8）；None = 自动按 id 哈希取色
    pub color: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateEnvironmentInput {
    pub name: String,
    #[serde(default)]
    pub hosts_source_url: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    /// 登录态回写策略（off / first-login / always；缺省 first-login）。
    /// 以字符串接收、服务层白名单校验，保证错误进统一 ErrorBody 而非 axum 反序列化 422
    #[serde(default)]
    pub session_capture: Option<String>,
    /// hosts 源类型。兼容推导（服务层 `derive_hosts_source_type`）：缺省时传了
    /// hostsSourceUrl → remote，否则 local（local 且文本为空 → 实际不注入）。
    /// 以字符串接收，非法值由服务层 400 HOSTS_SOURCE_INVALID（同 sessionCapture 理由）
    #[serde(default)]
    pub hosts_source_type: Option<String>,
    #[serde(default)]
    pub hosts_local_text: Option<String>,
    /// 环境身份色（g1..g8）；缺省/null = 自动按 id 哈希取色。以字符串接收，
    /// 服务层白名单校验（非法值 → 400 INVALID_REQUEST，不进 axum 反序列化 422）
    #[serde(default)]
    pub color: Option<String>,
}

/// 支持 `"x" | null`（缺省不参与更新；null 显式置空）
macro_rules! deserialize_nullable_string {
    () => {
        fn deserialize_nullable_string<'de, D>(
            deserializer: D,
        ) -> Result<Option<Option<String>>, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let v: Option<String> = Option::deserialize(deserializer)?;
            Ok(Some(v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())))
        }
    };
}
deserialize_nullable_string!();

/// `"x" | null` 但原样保留（不 trim、空串不过滤）：hostsLocalText 用。
/// 与 `deserialize_nullable_string` 分开而不是加参数：宏本身只服务一处，
/// 为另一处加开关会让两个调用点两个语义共用一个定义，不如两个函数各管各的。
fn deserialize_nullable_raw_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<String> = Option::deserialize(deserializer)?;
    Ok(Some(v))
}

/// PATCH 部分更新输入：只更新传入字段；`Some(None)` = 显式置空
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdateEnvironmentInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable_string")]
    pub hosts_source_url: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_string")]
    pub icon: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_string")]
    pub startup_args: Option<Option<String>>,
    #[serde(default)]
    pub keep_alive: Option<bool>,
    #[serde(default)]
    pub session_capture: Option<String>,
    /// 与 Create 同款字符串接收；null = 显式回退缺省档 remote
    #[serde(default, deserialize_with = "deserialize_nullable_string")]
    pub hosts_source_type: Option<Option<String>>,
    /// 本地文本不做 trim-to-empty 过滤（见下方反序列化器注释）：`null` = Some(None) 显式置空
    #[serde(default, deserialize_with = "deserialize_nullable_raw_string")]
    pub hosts_local_text: Option<Option<String>>,
    /// 环境身份色：缺省不动 / null = Some(None) 显式置空回自动 / 值原样交服务层白名单校验。
    /// 复用 raw 反序列化器：空串保留为 Some(Some("")）由服务层拒绝（显式置空只能用 null）
    #[serde(default, deserialize_with = "deserialize_nullable_raw_string")]
    pub color: Option<Option<String>>,
}

impl Environment {
    /// 派生 hosts 解析输入。只看终值：
    /// - remote → url 非空才 Remote(url)，否则 None
    /// - local → text 非空才 Local(text)，否则 None
    ///
    /// 由此「remote 但没填 url」与「local 但没填文本」都退化为不注入，
    /// 实例启动走 Ok(None)，与旧客户端不传 hosts 字段的行为一致。
    pub fn hosts_source(&self) -> HostsSource {
        match self.hosts_source_type {
            HostsSourceType::Remote => self
                .hosts_source_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| HostsSource::Remote(s.to_string()))
                .unwrap_or(HostsSource::None),
            HostsSourceType::Local => self
                .hosts_local_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| HostsSource::Local(s.to_string()))
                .unwrap_or(HostsSource::None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(kind: HostsSourceType, url: Option<&str>, text: Option<&str>) -> Environment {
        Environment {
            id: "env_t".into(),
            name: "t".into(),
            hosts_source_type: kind,
            hosts_local_text: text.map(ToString::to_string),
            hosts_source_url: url.map(ToString::to_string),
            icon: None,
            startup_args: None,
            keep_alive: false,
            session_capture: SessionCapture::FirstLogin,
            color: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    /// 派生只看终值：有值才产生解析输入，否则 None（= 不注入）
    #[test]
    fn hosts_source_derives_from_type_and_value() {
        assert_eq!(
            env(HostsSourceType::Remote, Some("https://h/hosts"), None).hosts_source(),
            HostsSource::Remote("https://h/hosts".into())
        );
        // remote 没填 url / 只填空白 → None，不制造一个指向空串的 URL 拉取
        assert_eq!(env(HostsSourceType::Remote, None, None).hosts_source(), HostsSource::None);
        assert_eq!(env(HostsSourceType::Remote, Some("  "), None).hosts_source(), HostsSource::None);
        // remote 类型下残留的本地文本不参与（切类型后旧文本不污染）
        assert_eq!(
            env(HostsSourceType::Remote, None, Some("192.0.2.1 a.com")).hosts_source(),
            HostsSource::None
        );

        assert_eq!(
            env(HostsSourceType::Local, None, Some("192.0.2.1 a.com")).hosts_source(),
            HostsSource::Local("192.0.2.1 a.com".into())
        );
        assert_eq!(env(HostsSourceType::Local, None, None).hosts_source(), HostsSource::None);
        assert_eq!(env(HostsSourceType::Local, None, Some(" \n")).hosts_source(), HostsSource::None);
    }

    /// 兼容推导：旧客户端不传 hostsSourceType —— 传了 url → remote；否则 local。
    /// 这是 v0.8.0 前唯一存在的字段形态，推导保证存量客户端行为不变。
    #[test]
    fn create_input_derives_type_for_legacy_clients() {
        let legacy_url: CreateEnvironmentInput =
            serde_json::from_str(r#"{"name":"a","hostsSourceUrl":"https://h/hosts"}"#).unwrap();
        assert_eq!(legacy_url.hosts_source_type, None);
        assert_eq!(legacy_url.hosts_source_url.as_deref(), Some("https://h/hosts"));

        let legacy_bare: CreateEnvironmentInput = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        assert_eq!(legacy_bare.hosts_source_type, None);
        assert!(legacy_bare.hosts_source_url.is_none());
        assert!(legacy_bare.hosts_local_text.is_none());

        let explicit: CreateEnvironmentInput =
            serde_json::from_str(r#"{"name":"a","hostsSourceType":"local","hostsLocalText":"192.0.2.1 a.com"}"#)
                .unwrap();
        assert_eq!(explicit.hosts_source_type.as_deref(), Some("local"));
        assert_eq!(explicit.hosts_local_text.as_deref(), Some("192.0.2.1 a.com"));
    }

    /// PATCH 三字段语义：缺省不动 / null 显式置空 / 值原样。
    /// hostsSourceType 的 null 走 nullable_string → Some(None)；hostsLocalText 的 null
    /// 走 Option::deserialize → Some(None) 且非 null 值不做 trim（保留用户文本原貌）。
    #[test]
    fn update_input_partial_semantics_for_hosts_fields() {
        let none: UpdateEnvironmentInput = serde_json::from_str(r#"{"name":"x"}"#).unwrap();
        assert_eq!(none.hosts_source_type, None);
        assert_eq!(none.hosts_local_text, None);

        let cleared: UpdateEnvironmentInput =
            serde_json::from_str(r#"{"hostsSourceType":null,"hostsLocalText":null}"#).unwrap();
        assert_eq!(cleared.hosts_source_type, Some(None));
        assert_eq!(cleared.hosts_local_text, Some(None));

        let set: UpdateEnvironmentInput = serde_json::from_str(
            r#"{"hostsSourceType":"remote","hostsLocalText":"  192.0.2.1 a.com\n"}"#,
        )
        .unwrap();
        assert_eq!(set.hosts_source_type, Some(Some("remote".into())));
        assert_eq!(
            set.hosts_local_text,
            Some(Some("  192.0.2.1 a.com\n".into())),
            "本地文本原样保留，不 trim"
        );
    }

    #[test]
    fn hosts_source_type_parse_roundtrip() {
        for s in ["local", "remote"] {
            assert_eq!(HostsSourceType::parse(s).unwrap().as_str(), s);
        }
        assert_eq!(HostsSourceType::parse("Local"), None, "不做大小写宽容：服务层统一 400");
        assert_eq!(HostsSourceType::default(), HostsSourceType::Remote);
    }
}
