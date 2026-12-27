//! 应用设置服务：Developer Mode 等开关，存 manager.db app_settings 表。

use std::path::Path;

use rusqlite::params;
use serde::Serialize;

use crate::error::AppError;
use crate::infrastructure::db::client::DbPool;

const KEY_DEVELOPER_MODE: &str = "developer_mode";
const KEY_ENV_LABEL_POSITION: &str = "env_label_position";
const KEY_ENV_LABEL_COLOR: &str = "env_label_color";
const KEY_DEFAULT_START_URL: &str = "default_start_url";
const KEY_REMOTE_ACCESS_ENABLED: &str = "remote_access_enabled";
const KEY_REMOTE_ACCESS_SSH_TARGET: &str = "remote_access_ssh_target";
const KEY_REMOTE_ACCESS_TOKEN: &str = "remote_access_token";
const KEY_CHROME_PATH: &str = "chrome_path";
const KEY_UPSTREAM_PROXY: &str = "upstream_proxy";
const KEY_INSTANCE_THEME_COLOR: &str = "instance_theme_color";
const KEY_HOSTS_STARTUP_POLICY: &str = "hosts_startup_policy";

/// 远程 hosts 启动失败时的策略（hostsStartupPolicy）取值白名单
pub const HOSTS_STARTUP_POLICIES: &[&str] = &["strict", "fallback-cache"];

/// 远程 hosts 启动降级策略：
/// - `Strict`（默认）：hosts 解析/拉取失败即启动失败（现状，不起「缺环境」实例）；
/// - `FallbackCache`：失败时回退到该实例 DB 的 host_rules 快照（无快照/快照空仍失败），
///   Activity 记 `hosts-fallback-used`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostsStartupPolicy {
    #[default]
    Strict,
    FallbackCache,
}

impl HostsStartupPolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "strict" => Some(Self::Strict),
            "fallback-cache" => Some(Self::FallbackCache),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::FallbackCache => "fallback-cache",
        }
    }
    /// DB 脏数据兼容：未知值回退默认（strict）
    pub fn from_db(s: &str) -> Self {
        Self::parse(s).unwrap_or_default()
    }
}

/// SSH 目标最大长度（user@host / ~/.ssh/config 别名）
const SSH_TARGET_MAX_LEN: usize = 255;

/// 全局默认起始页均未配置时实例/登录浏览器打开的页面
pub const FALLBACK_START_PAGE: &str = "about:blank";

/// 环境标识标签允许的位置/颜色（与扩展 content.js 的映射表一致）
pub const ENV_LABEL_POSITIONS: &[&str] = &["top-left", "top-right", "bottom-left", "bottom-right"];
pub const ENV_LABEL_COLORS: &[&str] = &["red", "blue", "green", "purple"];
/// 实例主题色开关（off = 不追加强制主题参数/不写 theme prefs，其它辨识照旧）
pub const INSTANCE_THEME_COLOR_VALUES: &[&str] = &["on", "off"];

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AppSettingsView {
    pub developer_mode: bool,
    pub env_label_position: String,
    pub env_label_color: String,
    /// 全局默认起始页（空 = 打开 about:blank）
    pub default_start_url: String,
    /// 远程接入开关（开启 = 应用守护一条 SSH 反向隧道，仅转发 17890）
    pub remote_access_enabled: bool,
    /// SSH 目标（user@host 或 ~/.ssh/config 别名；enabled=true 时恒非空）
    pub remote_access_ssh_target: String,
    /// 远程访问令牌（首次开启自动生成；17891 监听器 Bearer 校验基准）
    pub remote_access_token: String,
    /// 系统 Google Chrome 可执行文件路径（空 = 自动探测；非空须为已存在的文件）
    pub chrome_path: String,
    /// 上游代理（空 = 未命中 hosts 的流量直连、hosts 源直连拉取；非空形如
    /// `http://127.0.0.1:8899` / `socks5://127.0.0.1:1080`：实例代理未命中流量经它、
    /// hosts 源经它拉取；命中 hosts 的流量永远直连映射 IP）
    pub upstream_proxy: String,
    /// 实例主题色开关（"on" 默认 / "off"）：off 时不追加强制主题参数、不写 theme prefs
    pub instance_theme_color: String,
    /// 远程 hosts 启动降级策略：`strict`（默认，失败即失败）或 `fallback-cache`
    /// （失败时用实例 DB 的 host_rules 快照启动，Activity 记 `hosts-fallback-used`）
    pub hosts_startup_policy: String,
}

pub struct SettingsService {
    pool: DbPool,
}

impl SettingsService {
    pub fn new(pool: DbPool) -> Self {
        SettingsService { pool }
    }

    fn get_str_with_default(&self, key: &str, default: &str) -> Result<String, AppError> {
        let conn = self.pool.get()?;
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        Ok(value.unwrap_or_else(|| default.to_string()))
    }

    fn set_str(&self, key: &str, value: &str) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = ?2, updated_at = ?3",
            params![key, value, chrono::Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    fn get_bool(&self, key: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        Ok(value.as_deref() == Some("true"))
    }

    fn set_bool(&self, key: &str, value: bool) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = ?2, updated_at = ?3",
            params![key, value.to_string(), chrono::Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    pub fn get(&self) -> Result<AppSettingsView, AppError> {
        Ok(AppSettingsView {
            developer_mode: self.get_bool(KEY_DEVELOPER_MODE)?,
            env_label_position: self
                .get_str_with_default(KEY_ENV_LABEL_POSITION, "bottom-left")?,
            env_label_color: self.get_str_with_default(KEY_ENV_LABEL_COLOR, "red")?,
            default_start_url: self.get_str_with_default(KEY_DEFAULT_START_URL, "")?,
            remote_access_enabled: self.get_bool(KEY_REMOTE_ACCESS_ENABLED)?,
            remote_access_ssh_target: self
                .get_str_with_default(KEY_REMOTE_ACCESS_SSH_TARGET, "")?,
            remote_access_token: self.get_str_with_default(KEY_REMOTE_ACCESS_TOKEN, "")?,
            chrome_path: self.get_str_with_default(KEY_CHROME_PATH, "")?,
            upstream_proxy: self.get_str_with_default(KEY_UPSTREAM_PROXY, "")?,
            instance_theme_color: self
                .get_str_with_default(KEY_INSTANCE_THEME_COLOR, "on")?,
            hosts_startup_policy: self
                .get_str_with_default(KEY_HOSTS_STARTUP_POLICY, "strict")?,
        })
    }

    /// 解析启动页（打开实例/登录浏览器时的初始链接）：全局默认起始页（Settings 页配置）
    /// 非空则用之，否则打开 about:blank。
    /// 由实例/登录浏览器启动流程调用，每次启动现读（改配置对之后的启动生效）。
    pub fn resolve_start_url(&self) -> Result<String, AppError> {
        let url = self.get()?.default_start_url;
        Ok(if url.is_empty() {
            FALLBACK_START_PAGE.to_string()
        } else {
            url
        })
    }

    /// PUT 部分更新：只更新传入字段；枚举值白名单校验，URL 非空时须 http(s)（非法 → 400）。
    /// 远程接入不变量：`enabled = true ⇒ target 非空`（开启前置校验 + 已开启时禁置空）；
    /// 首次开启自动生成令牌（幂等，已有则不覆盖）。
    /// chromePath 非空时须为已存在的文件（否则 400 CHROME_PATH_INVALID）：
    /// 保存时就拦下，而不是等到启动实例才报 KERNEL_NOT_READY。
    /// upstreamProxy 非空时须为 http:// 或 socks5:// 上游（否则 400
    /// UPSTREAM_PROXY_INVALID）；保存后的出口切换由 api handler 编排（同 tunnel.apply）。
    ///
    /// 顺序纪律：**全部校验先于第一次写入**。各 `set_*` 自取连接、逐条自动提交，没有跨连接
    /// 事务；校验若夹在写入之间，后置 400 会留下半套已落库的新值（api handler 的上游回滚
    /// 读到的也是已落库的新值，回滚形同虚设）。校验前置后剩余失败只有 IO 错误。
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        developer_mode: Option<bool>,
        env_label_position: Option<String>,
        env_label_color: Option<String>,
        default_start_url: Option<String>,
        remote_access_enabled: Option<bool>,
        remote_access_ssh_target: Option<String>,
        chrome_path: Option<String>,
        upstream_proxy: Option<String>,
        instance_theme_color: Option<String>,
        hosts_startup_policy: Option<String>,
    ) -> Result<AppSettingsView, AppError> {
        // ---- 校验段：只算终值，不落库；任何 400 都在这里返回 ----
        if let Some(pos) = &env_label_position {
            if !ENV_LABEL_POSITIONS.contains(&pos.as_str()) {
                return Err(AppError::invalid_request(format!(
                    "envLabelPosition 非法: {pos}（允许 {ENV_LABEL_POSITIONS:?}）"
                )));
            }
        }
        if let Some(color) = &env_label_color {
            if !ENV_LABEL_COLORS.contains(&color.as_str()) {
                return Err(AppError::invalid_request(format!(
                    "envLabelColor 非法: {color}（允许 {ENV_LABEL_COLORS:?}）"
                )));
            }
        }
        let default_start_url = default_start_url.as_deref().map(validate_start_url).transpose()?;
        let chrome_path = chrome_path.as_deref().map(validate_chrome_path).transpose()?;
        let upstream_proxy = upstream_proxy.as_deref().map(validate_upstream_proxy).transpose()?;
        if let Some(theme) = &instance_theme_color {
            if !INSTANCE_THEME_COLOR_VALUES.contains(&theme.as_str()) {
                return Err(AppError::invalid_request(format!(
                    "instanceThemeColor 非法: {theme}（允许 {INSTANCE_THEME_COLOR_VALUES:?}）"
                )));
            }
        }
        let hosts_startup_policy = hosts_startup_policy
            .as_deref()
            .map(|v| {
                HostsStartupPolicy::parse(v).ok_or_else(|| {
                    AppError::invalid_request(format!(
                        "hostsStartupPolicy 非法: {v}（允许 {HOSTS_STARTUP_POLICIES:?}）"
                    ))
                })
            })
            .transpose()?
            .map(|p| p.as_str().to_string());
        // 非 unix 主机无法运行守尸包裹（/bin/sh + socketpair + 进程组）：开启一律拒绝，
        // 而不是让 supervise 进入无限重连。已开启（数据目录迁移）时改 target 不受影响
        #[cfg(not(unix))]
        if remote_access_enabled == Some(true) {
            return Err(AppError::business(
                400,
                "REMOTE_ACCESS_UNSUPPORTED",
                "当前平台不支持远程接入隧道（仅 macOS/Linux 主机）",
            ));
        }
        let incoming_target = remote_access_ssh_target
            .as_deref()
            .map(validate_ssh_target)
            .transpose()?;
        // 本次开启（Some(true)），或保持开启状态下的任何更新：目标终值必须非空。
        // 终值语义：显式提交（含置空）即终值；未提交才回落库中值——
        // 否则「已开启时置空目标」会被旧值掩盖而绕过不变量
        let enabled_after = remote_access_enabled
            .unwrap_or_else(|| self.get_bool(KEY_REMOTE_ACCESS_ENABLED).unwrap_or(false));
        if remote_access_enabled == Some(true) || enabled_after {
            let final_target = match incoming_target.as_deref() {
                Some(t) => t.to_string(),
                None => self
                    .get_str_with_default(KEY_REMOTE_ACCESS_SSH_TARGET, "")
                    .unwrap_or_default(),
            };
            if final_target.is_empty() {
                return Err(AppError::business(
                    400,
                    "REMOTE_ACCESS_TARGET_INVALID",
                    "开启远程接入前必须配置 SSH 目标（user@host 或 ~/.ssh/config 别名），已开启时不可置空",
                ));
            }
        }

        // ---- 写入段：校验已全部通过，逐项落库（无跨连接事务，剩余失败只有 IO 错误）----
        if let Some(on) = developer_mode {
            self.set_bool(KEY_DEVELOPER_MODE, on)?;
        }
        if let Some(pos) = env_label_position {
            self.set_str(KEY_ENV_LABEL_POSITION, &pos)?;
        }
        if let Some(color) = env_label_color {
            self.set_str(KEY_ENV_LABEL_COLOR, &color)?;
        }
        if let Some(url) = default_start_url {
            self.set_str(KEY_DEFAULT_START_URL, &url)?;
        }
        if let Some(path) = chrome_path {
            self.set_str(KEY_CHROME_PATH, &path)?;
        }
        if let Some(raw) = upstream_proxy {
            self.set_str(KEY_UPSTREAM_PROXY, &raw)?;
        }
        if let Some(theme) = instance_theme_color {
            self.set_str(KEY_INSTANCE_THEME_COLOR, &theme)?;
        }
        if let Some(policy) = hosts_startup_policy {
            self.set_str(KEY_HOSTS_STARTUP_POLICY, &policy)?;
        }
        // 远程接入：校验已在前段完成，此处只写入
        if let Some(target) = incoming_target {
            self.set_str(KEY_REMOTE_ACCESS_SSH_TARGET, &target)?;
        }
        if let Some(on) = remote_access_enabled {
            self.set_bool(KEY_REMOTE_ACCESS_ENABLED, on)?;
            if on {
                // 首次开启惰性生成令牌（uuid v4，122bit 熵；不引新依赖）
                if self
                    .get_str_with_default(KEY_REMOTE_ACCESS_TOKEN, "")?
                    .is_empty()
                {
                    self.set_str(KEY_REMOTE_ACCESS_TOKEN, &uuid::Uuid::new_v4().to_string())?;
                }
            }
        }
        self.get()
    }

    /// 轮换远程访问令牌（旧令牌立即失效——比对基准换新）。
    /// 调用点：POST /api/v1/remote-access/token（Settings 页轮换按钮）。
    pub fn rotate_remote_token(&self) -> Result<String, AppError> {
        let token = uuid::Uuid::new_v4().to_string();
        self.set_str(KEY_REMOTE_ACCESS_TOKEN, &token)?;
        Ok(token)
    }

    /// 实例主题色是否开启（默认 on；任一非法存量值按 on 处理保守着色）
    pub fn instance_theme_color_enabled(&self) -> Result<bool, AppError> {
        Ok(self
            .get_str_with_default(KEY_INSTANCE_THEME_COLOR, "on")?
            != "off")
    }

    /// 读取远程访问令牌（17891 auth 中间件的比对基准；空 = 未配置 → 一律拒绝）
    pub fn remote_token(&self) -> Result<String, AppError> {
        self.get_str_with_default(KEY_REMOTE_ACCESS_TOKEN, "")
    }
}

/// 校验全局默认起始页：空值合法（= 未配置，启动时打开 about:blank）；非空须 http(s) URL。
fn validate_start_url(value: &str) -> Result<String, AppError> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    if !v.starts_with("http://") && !v.starts_with("https://") {
        return Err(AppError::invalid_request(
            "默认起始页必须为 http(s):// 开头的合法 URL",
        ));
    }
    Ok(v.to_string())
}

/// 校验 chromePath：空合法（= 自动探测）；非空去首尾空白后须为已存在的普通文件。
/// 只校验存在性不校验"是不是 Chrome"：各平台可执行文件形态不一（Mac 的 app 包内
/// 二进制、Linux 的转发脚本），执行验真留给定位器的版本探测（失败不阻断）
fn validate_chrome_path(value: &str) -> Result<String, AppError> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    if !Path::new(v).is_file() {
        return Err(AppError::business(
            400,
            "CHROME_PATH_INVALID",
            crate::infrastructure::kernel::locator::describe_invalid_path(Path::new(v)),
        ));
    }
    Ok(v.to_string())
}

/// 校验 upstreamProxy：空合法（= 直连）；非空经 `parse_upstream`（http/socks5 + host + 可选端口），
/// 不合法 400 UPSTREAM_PROXY_INVALID——拼错 scheme 却静默直连比报错难排查
fn validate_upstream_proxy(value: &str) -> Result<String, AppError> {
    let trimmed = value.trim();
    if let Err(reason) = crate::infrastructure::proxy::parse_upstream(trimmed) {
        return Err(AppError::business(400, "UPSTREAM_PROXY_INVALID", reason));
    }
    Ok(trimmed.to_string())
}

/// 校验 SSH 目标：空合法（= 未配置，置空受 update 不变量约束）；非空时
/// 不可以 - 开头（防被解析为 ssh 选项）、不可含空白（防多参数注入）、长度 ≤ 255。
fn validate_ssh_target(value: &str) -> Result<String, AppError> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    if v.len() > SSH_TARGET_MAX_LEN {
        return Err(AppError::business(
            400,
            "REMOTE_ACCESS_TARGET_INVALID",
            format!("SSH 目标过长（>{SSH_TARGET_MAX_LEN} 字符）"),
        ));
    }
    if v.starts_with('-') || v.chars().any(char::is_whitespace) {
        return Err(AppError::business(
            400,
            "REMOTE_ACCESS_TARGET_INVALID",
            "SSH 目标不能以 - 开头或包含空白字符（形如 user@host 或 ~/.ssh/config 别名）",
        ));
    }
    Ok(v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> SettingsService {
        let dir = std::env::temp_dir().join(format!("cem-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        crate::infrastructure::db::schema::init_schema(&pool).unwrap();
        SettingsService::new(pool)
    }

    #[test]
    fn developer_mode_roundtrip() {
        let s = setup();
        assert!(!s.get().unwrap().developer_mode, "默认关闭");
        s.update(Some(true), None, None, None, None, None, None, None, None, None).unwrap();
        assert!(s.get().unwrap().developer_mode);
        s.update(Some(false), None, None, None, None, None, None, None, None, None).unwrap();
        assert!(!s.get().unwrap().developer_mode);
    }

    /// 环境标签位置/颜色：默认值 + 合法值写入 + 白名单拒绝
    #[test]
    fn env_label_position_and_color() {
        let s = setup();
        let view = s.get().unwrap();
        assert_eq!(view.env_label_position, "bottom-left", "默认位置");
        assert_eq!(view.env_label_color, "red", "默认颜色");

        s.update(None, Some("top-right".into()), Some("purple".into()), None, None, None, None, None, None, None).unwrap();
        let view = s.get().unwrap();
        assert_eq!(view.env_label_position, "top-right");
        assert_eq!(view.env_label_color, "purple");

        let err = s.update(None, Some("middle".into()), None, None, None, None, None, None, None, None).unwrap_err();
        assert_eq!(err.status(), 400, "非法位置 → 400");
        let err = s.update(None, None, Some("pink".into()), None, None, None, None, None, None, None).unwrap_err();
        assert_eq!(err.status(), 400, "非法颜色 → 400");
    }

    /// 默认起始页：默认空 + 写入/清除 roundtrip + URL 校验 + 启动页解析
    #[test]
    fn default_start_url_and_resolve() {
        let s = setup();
        assert_eq!(s.get().unwrap().default_start_url, "", "默认为空");
        assert_eq!(s.resolve_start_url().unwrap(), FALLBACK_START_PAGE, "未配置 → about:blank");

        s.update(None, None, None, Some("https://home.example.com".into()), None, None, None, None, None, None).unwrap();
        assert_eq!(s.get().unwrap().default_start_url, "https://home.example.com");
        assert_eq!(s.resolve_start_url().unwrap(), "https://home.example.com");

        // 空串 = 清除（回退 about:blank）；非法 URL → 400；校验失败不清空已有配置
        s.update(None, None, None, Some("".into()), None, None, None, None, None, None).unwrap();
        assert_eq!(s.get().unwrap().default_start_url, "");
        s.update(None, None, None, Some("https://a.example.com".into()), None, None, None, None, None, None).unwrap();
        let err = s.update(None, None, None, Some("not-a-url".into()), None, None, None, None, None, None).unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(s.get().unwrap().default_start_url, "https://a.example.com");
    }

    /// 远程接入设置生命周期：默认关/空 → 开启前置校验 → 令牌自动生成/保留/轮换 → 不变量
    #[test]
    fn remote_access_settings_lifecycle() {
        let s = setup();
        let view = s.get().unwrap();
        assert!(!view.remote_access_enabled, "默认关闭");
        assert_eq!(view.remote_access_ssh_target, "");
        assert_eq!(view.remote_access_token, "");

        // 未配目标直接开启 → 400，且 enabled 不落库
        let err = s.update(None, None, None, None, Some(true), None, None, None, None, None).unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "REMOTE_ACCESS_TARGET_INVALID");
        assert!(!s.get().unwrap().remote_access_enabled, "失败不落任何状态");

        // 非法目标（空白 / - 开头 / 超长）→ 400
        for bad in ["a b".to_string(), "-x".to_string(), "a".repeat(256)] {
            let err = s.update(None, None, None, None, None, Some(bad), None, None, None, None).unwrap_err();
            assert_eq!(err.status(), 400, "非法目标应被拒绝");
        }

        // 先配目标（未开启）再开启：令牌自动生成
        s.update(None, None, None, None, None, Some("user@example.com".into()), None, None, None, None).unwrap();
        s.update(None, None, None, None, Some(true), None, None, None, None, None).unwrap();
        let view = s.get().unwrap();
        assert!(view.remote_access_enabled);
        assert_eq!(view.remote_access_ssh_target, "user@example.com");
        assert!(!view.remote_access_token.is_empty(), "开启时自动生成令牌");

        // 已开启时置空目标 → 拒绝（不变量保护）
        let err = s.update(None, None, None, None, None, Some("".into()), None, None, None, None).unwrap_err();
        assert_eq!(err.status(), 400);

        // 同一次调用内 target + enable：合法（先校验终值再写入）
        s.update(None, None, None, None, Some(true), Some("other@host".into()), None, None, None, None).unwrap();
        assert_eq!(s.get().unwrap().remote_access_ssh_target, "other@host");

        // 关闭后允许清空目标；令牌保留，再次开启不换发
        s.update(None, None, None, None, Some(false), None, None, None, None, None).unwrap();
        s.update(None, None, None, None, None, Some("".into()), None, None, None, None).unwrap();
        let token_before = s.get().unwrap().remote_access_token;
        assert!(!token_before.is_empty(), "关闭不清令牌");
        s.update(None, None, None, None, Some(true), Some("user@example.com".into()), None, None, None, None).unwrap();
        assert_eq!(s.get().unwrap().remote_access_token, token_before, "再次开启不换发");

        // 轮换换发，remote_token 同步
        let rotated = s.rotate_remote_token().unwrap();
        assert_ne!(rotated, token_before);
        assert_eq!(s.remote_token().unwrap(), rotated);
    }

    /// upstreamProxy：默认空 = 直连；http/socks5 回路存原文；非法 scheme / 带认证 400 不落库
    #[test]
    fn upstream_proxy_validation_and_roundtrip() {
        let s = setup();
        assert_eq!(s.get().unwrap().upstream_proxy, "", "默认空 = 直连");
        s.update(None, None, None, None, None, None, None, Some("  http://127.0.0.1:8899 ".into()), None, None)
            .unwrap();
        assert_eq!(s.get().unwrap().upstream_proxy, "http://127.0.0.1:8899", "去首尾空白后存原文");
        s.update(None, None, None, None, None, None, None, Some("socks5://127.0.0.1:1080".into()), None, None)
            .unwrap();
        assert_eq!(s.get().unwrap().upstream_proxy, "socks5://127.0.0.1:1080");
        for bad in ["127.0.0.1:8899", "https://127.0.0.1:8899", "http://u:p@127.0.0.1:8899"] {
            let err = s.update(None, None, None, None, None, None, None, Some(bad.into()), None, None).unwrap_err();
            assert_eq!((err.status(), err.code()), (400, "UPSTREAM_PROXY_INVALID"), "{bad}: {err}");
            assert_eq!(s.get().unwrap().upstream_proxy, "socks5://127.0.0.1:1080", "失败不落库");
        }
        s.update(None, None, None, None, None, None, None, Some("".into()), None, None).unwrap();
        assert_eq!(s.get().unwrap().upstream_proxy, "", "空串 = 清除回直连");
    }

    /// hostsStartupPolicy：默认 strict；白名单 roundtrip；非法值 400 且不落库（同请求其他字段也不落）
    #[test]
    fn hosts_startup_policy_validation_and_roundtrip() {
        let s = setup();
        assert_eq!(s.get().unwrap().hosts_startup_policy, "strict", "默认 strict");
        s.update(None, None, None, None, None, None, None, None, None, Some("fallback-cache".into()))
            .unwrap();
        assert_eq!(s.get().unwrap().hosts_startup_policy, "fallback-cache");

        // 非法值 400，且同一次请求的其他字段不得先落库
        let err = s
            .update(Some(true), None, None, None, None, None, None, None, None, Some("sometimes".into()))
            .unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(s.get().unwrap().hosts_startup_policy, "fallback-cache", "失败不落库");
        assert!(!s.get().unwrap().developer_mode, "前置字段也不得先落库");

        s.update(None, None, None, None, None, None, None, None, None, Some("strict".into())).unwrap();
        assert_eq!(s.get().unwrap().hosts_startup_policy, "strict");
    }

    /// 多字段 PUT 的后置校验失败（远程接入不变量排在 upstream 写入之后）：任一 400 都不得
    /// 留下半套状态——developerMode / upstreamProxy 必须仍是旧值。此前校验夹在写入之间，
    /// 前置字段先落库、api handler 的上游回滚读到的也是新值，回滚形同虚设
    #[test]
    fn validation_failure_leaves_no_partial_state() {
        let s = setup();
        s.update(Some(false), None, None, None, None, None, None, None, None, None).unwrap();
        s.update(None, None, None, None, None, None, None, Some("http://127.0.0.1:8899".into()), None, None)
            .unwrap();
        let before = s.get().unwrap();

        // 同一次请求：developerMode + upstreamProxy + 开启远程接入但未配 sshTarget
        let err = s.update(
            Some(true),
            None,
            None,
            None,
            Some(true),
            None,
            None,
            Some("http://127.0.0.1:9999".into()),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!((err.status(), err.code()), (400, "REMOTE_ACCESS_TARGET_INVALID"));
        let after = s.get().unwrap();
        assert!(!after.developer_mode, "前置字段不得先落库");
        assert_eq!(after.upstream_proxy, "http://127.0.0.1:8899", "upstream 不得落新值");
        assert_eq!(after, before, "整份设置与请求前一致");

        // 已开启远程接入时置空目标（唯一后置 400 点）同样不得动其他字段
        s.update(None, None, None, None, Some(true), Some("user@example.com".into()), None, None, None, None)
            .unwrap();
        let before = s.get().unwrap();
        let err = s.update(
            Some(false),
            Some("top-right".into()),
            None,
            None,
            None,
            Some("".into()),
            None,
            Some("socks5://127.0.0.1:1080".into()),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), "REMOTE_ACCESS_TARGET_INVALID");
        assert_eq!(s.get().unwrap(), before, "置空目标被拒时其他字段一律不变");
    }

    /// chromePath：默认空（= 自动探测）→ 已存在文件可写入并去空白 → 目录/不存在路径
    /// 被拒（400 CHROME_PATH_INVALID）且不覆盖已有值 → 空串清除回自动探测
    #[test]
    fn chrome_path_validation_and_roundtrip() {
        let s = setup();
        assert_eq!(s.get().unwrap().chrome_path, "", "默认空 = 自动探测");

        let dir = std::env::temp_dir().join(format!("cem-settings-chrome-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("chrome");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();

        s.update(None, None, None, None, None, None, Some(format!("  {}  ", bin.display())), None, None, None)
            .unwrap();
        assert_eq!(s.get().unwrap().chrome_path, bin.display().to_string(), "去首尾空白后存原文");

        // 不存在的路径：拒绝且不覆盖已存值
        let ghost = dir.join("ghost");
        let err = s.update(None, None, None, None, None, None, Some(ghost.display().to_string()), None, None, None)
            .unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "CHROME_PATH_INVALID");
        assert!(err.to_string().contains(&ghost.display().to_string()), "message 点名失效路径");
        assert_eq!(s.get().unwrap().chrome_path, bin.display().to_string(), "失败不落库");

        // 目录不是可执行文件
        let err = s.update(None, None, None, None, None, None, Some(dir.display().to_string()), None, None, None)
            .unwrap_err();
        assert_eq!(err.code(), "CHROME_PATH_INVALID");

        // 空串 / 纯空白 = 清除，回自动探测
        s.update(None, None, None, None, None, None, Some("   ".into()), None, None, None).unwrap();
        assert_eq!(s.get().unwrap().chrome_path, "");
    }

    /// instanceThemeColor：默认 on → off 写入 → 非白名单 400 且不落库；enabled 判定同步
    #[test]
    fn instance_theme_color_validation_and_roundtrip() {
        let s = setup();
        assert_eq!(s.get().unwrap().instance_theme_color, "on", "默认 on");
        assert!(s.instance_theme_color_enabled().unwrap());

        s.update(None, None, None, None, None, None, None, None, Some("off".into()), None).unwrap();
        assert_eq!(s.get().unwrap().instance_theme_color, "off");
        assert!(!s.instance_theme_color_enabled().unwrap());

        let err = s
            .update(None, None, None, None, None, None, None, None, Some("auto".into()), None)
            .unwrap_err();
        assert_eq!(err.status(), 400, "非 on/off 白名单 → 400");
        assert_eq!(s.get().unwrap().instance_theme_color, "off", "失败不落库");

        s.update(None, None, None, None, None, None, None, None, Some("on".into()), None).unwrap();
        assert!(s.instance_theme_color_enabled().unwrap());
    }

}
