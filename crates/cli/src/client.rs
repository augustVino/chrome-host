//! Agent API 的类型化 HTTP 封装 —— CLI 进程内唯一的网络出口。
//!
//! # 同步义务（改动前必读）
//! 1. **新增服务端错误码时必须同步 exit.rs 映射表**，否则新码落入兜底分支
//!    （未知 4xx → 7 / 未知 5xx → 1），不崩但语义可能不准。
//! 2. 本文件的方法与 src-tauri/src/api/server.rs 路由**一一对应**，
//!    方法注释须引用路由原文；服务端改路由时 grep 本文件即可得全量受影响点。
//! 3. HTTP 细节（reqwest / Method / StatusCode）止于本文件，cli/ 命令层不得出现。
//!
//! 暂未被命令层调用的方法用逐方法的 `#[allow(dead_code)]` 抑制，不用 struct/impl
//! 级整块 `#[allow]`，避免掩盖真实死代码。
//!
//! # verbose 纪律（敏感信息不落日志）
//! `--verbose` 时 [`AgentClient::send`] 向 stderr 输出一行请求摘要：
//! `→ GET /api/v1/instances (23ms)` —— 只含 method、path、耗时三要素，
//! **不含 URL query、不含请求/响应 body**。path 由字面路由常量拼出，唯一例外是
//! activity 的 `?limit=N`（分页数字，非敏感）：verbose 行打印前
//! 已剥离 `?` 及之后内容（见 [`verbose_line`]），「verbose 不含 query」的承诺不破；
//! body 可能携带 hosts 源地址、扩展路径等敏感内容，从参数类型上就进不了日志行。
//! stderr 出口清单见 output.rs 模块注释。

use std::time::Duration;

use reqwest::Method;

use crate::error::CliError;
use crate::model::{
    AppEvent, AppSettingsView, CdpEndpoint, CdpSessionView, CdpTarget, EnvStatus,
    Environment, EnvironmentSummary, Extension, HealthReport, HostsRefreshResult, Instance,
    InstanceExtensionsView, InstanceStatusView, InstanceView, KernelStatus, LoginProfileRow,
    LoginProfileView, ProxySetBinding, ProxySetView, SessionCaptureResult, SessionStatus,
};

/// `env_create` 的 hosts 相关入参（与 clap flag 一一对应；收成结构体避免 7 参数长表，
/// 字段表只此一份——cli/env.rs 的 create 与本方法共用）。
#[derive(Debug, Default)]
pub struct EnvHostsInput<'a> {
    pub name: &'a str,
    pub kind: Option<&'a str>,
    pub url: Option<&'a str>,
    pub text: Option<&'a str>,
    pub icon: Option<&'a str>,
    pub session_capture: Option<&'a str>,
    /// 环境身份色（g1..g8）；None → null（自动派生），非白名单值交服务端校验
    pub color: Option<&'a str>,
}

/// TCP 连接超时：API 绑定本机回环地址，3s 足够；连不上即按「服务不可达」（exit 8）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// 常规请求总超时：GET / DELETE 等读操作的安全上限。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// 长操作总上限兜底：create/start/restart/stop/stop-all 与登录态保存类请求正常耗时随机器
/// 与 profile 体积而变（IndexedDB 可达数百 MB），不受 30s 约束；但不能完全无上限。
const LONG_OP_CEILING: Duration = Duration::from_secs(10 * 60);


/// Agent API 客户端。内部持有两个底层 HTTP 客户端，按次选用：
/// - `default_http`：带 30s 总超时，常规读写操作用；
/// - `long_op_http`：10 分钟总上限兜底，长操作（instance create/start/restart/stop、登录态保存）用。
pub struct AgentClient {
    /// 基地址，形如 `http://127.0.0.1:17890`（构造时去除尾部斜杠，拼接 path 永远安全）。
    base_url: String,
    /// verbose 开关（`--verbose`）：true 时每次请求向 stderr 追加一行摘要。
    verbose: bool,
    /// 远程访问令牌（`--token` / `CHROME_HOST_TOKEN`）：Some 时注入
    /// `Authorization: Bearer`。send() 此前无任何 header 注入路径，此为新增。
    token: Option<String>,
    /// 自动拉起（`--auto-start`）：true 时仅对 page 族与 instance tabs/navigate/open
    /// 请求附加 query `autoStart=true`；其余命令与默认 false 请求形状不变。
    auto_start: bool,
    /// 常规操作客户端（30s 总超时）。
    default_http: reqwest::blocking::Client,
    /// 长操作客户端（10 分钟总上限兜底）。
    long_op_http: reqwest::blocking::Client,
}

impl AgentClient {
    /// 基础构造：同时准备「常规 30s 总超时」与「长操作 10 分钟上限」两个底层客户端。
    ///
    /// 为什么长操作不能用 30s 总超时：`instance create` 是「创建即启动」的复合语义，
    /// 服务端要现拉 hosts、spawn 浏览器并等 CDP 就绪，耗时随网络与机器而变，
    /// 30s 总超时会把慢启动误判为失败。是否用长超时由每次调用的 `long` 参数决定。
    /// （历史缘由是首次调用可能阻塞于 CfT 内核下载；0.8.0 换系统 Chrome 后该因素消失）
    ///
    /// 基地址由调用方传入（main.rs 用 `GlobalArgs::api_url()` 解析：flag > env > 默认）。
    pub fn new(base_url: &str) -> Result<Self, CliError> {
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            verbose: false,
            token: None,
            auto_start: false,
            default_http: Self::build_http(true)?,
            long_op_http: Self::build_http(false)?,
        })
    }

    /// verbose 开关：消费式 builder，main.rs 以 `globals.verbose` 注入
    /// （`AgentClient::new(...)?.with_verbose(globals.verbose)`）。true 时每次请求
    /// 向 stderr 追加一行请求摘要（见模块注释「verbose 纪律」）；默认 false，
    /// tests/contract.rs 走裸 [`AgentClient::new`] 不受影响。
    /// 基地址只读访问（cdp-session 组合完整代理 URL：base + baseUrl 路径）。
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    /// 令牌注入：消费式 builder，main.rs 以 `globals.token()` 注入
    /// （`AgentClient::new(...)?.with_verbose(...).with_token(...)`）。
    /// Some 时所有请求携带 `Authorization: Bearer <token>`（远程接入的 17891
    /// 鉴权监听器要求）；None = 本地直连语义，不注入。
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    /// auto-start 开关：main.rs 以 `globals.auto_start` 注入；默认 false。
    pub fn with_auto_start(mut self, auto_start: bool) -> Self {
        self.auto_start = auto_start;
        self
    }

    /// 构建底层 blocking 客户端。连接超时恒为 3s；总超时按用途可选。
    ///
    /// 为什么 `no_proxy()`：Agent API 目标恒为本机回环地址（127.0.0.1），任何系统/环境
    /// 代理都不得劫持 —— 否则在配了系统代理的机器上，服务未运行时用户拿到的是代理的
    /// 502（被误判为协议错误）而非 exit 8 的「桌面应用未运行」指引。与 src-tauri
    /// CDP 客户端（infrastructure/cdp/client.rs）的 no_proxy 取舍同源。
    /// 另：reqwest 若因 workspace 特性合并启用 macos-system-configuration，会读系统代理，
    /// 此行是唯一可靠防线（tests/contract.rs 的 Unreachable 用例即靶点）。
    ///
    /// 长操作客户端设 10 分钟总上限兜底：服务端的登录态保存会等母本在途固化完成
    /// （见 InstanceService 的 wait_idle），极端情况下（固化卡死）不能让 stop / stop-all
    /// 在客户端无限挂起；10 分钟远大于正常「串行导出 + terminate + 文件复制」耗时
    fn build_http(with_total_timeout: bool) -> Result<reqwest::blocking::Client, CliError> {
        let builder = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT);
        let builder = if with_total_timeout {
            builder.timeout(DEFAULT_TIMEOUT)
        } else {
            builder.timeout(LONG_OP_CEILING)
        };
        // 固定参数构造失败仅可能是 TLS 后端等环境级问题，归为本地失败（exit 2）
        builder
            .build()
            .map_err(|e| CliError::Local(format!("HTTP 客户端构造失败: {e}")))
    }

    /// 统一请求出口：所有 HTTP 调用必须经此方法，错误在此集中解包为 CliError。
    ///
    /// 解包规则（tests/contract.rs 契约测试的靶点）：
    /// - 传输层失败（连接拒绝 / 超时等 reqwest 错误）→ `CliError::Unreachable`（exit 8）；
    /// - 响应体为 `{"error":{"code","message"}}` 形状 → `CliError::Api`（携带 status）。
    ///   解包**不限于非 2xx**：2xx 带错误形状同样视为服务端业务错误（防御性）；
    /// - 响应非合法 JSON，或非 2xx 却无标准错误形状 → `CliError::Protocol`（exit 1）；
    /// - 2xx 且无错误形状 → 原样返回 JSON。
    ///
    /// `long`: 是否走长操作客户端。GET/DELETE 与轻量写传 false；create/start/restart/stop 与
    /// 登录态保存类（stop-all / capture --from / reset / restore）传 true。
    fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<serde_json::Value>,
        long: bool,
    ) -> Result<serde_json::Value, CliError> {
        // --auto-start 仅作用于支持自动拉起的端点：在统一出口拼 query，
        // 40+ 个 page 方法与默认关闭路径均不受影响
        let path = if self.auto_start && supports_auto_start(path) {
            with_auto_start_query(path)
        } else {
            path.to_string()
        };
        let http = if long {
            &self.long_op_http
        } else {
            &self.default_http
        };
        // method 字符串先取走（转为 owned，借用随语句结束）：Method 会被 request()
        // 移动，verbose 行在响应后还要用
        let method_str = method.to_string();
        let mut request = http.request(method, format!("{}{}", self.base_url, path));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if let Some(json) = body {
            request = request.json(&json);
        }

        // 本机 HTTP 传输层只有「连不上」一种合理归类，统一按不可达处理（exit 8）。
        // verbose 行在错误解包**之前**打印：传输失败恰恰是 verbose 最该诊断的时刻。
        // F-J-10：reqwest::Error 的 Display 含完整 URL，`--api-url` 若带 userinfo
        //（`http://user:pass@proxy`）密码会随文案进 stderr/stdout（--json）/Activity；
        // `without_url()` 去掉 URL 后仍保留 kind 前缀与 source 链（connection refused /
        // operation timed out），exit 8 文案可读性不变。
        let start = std::time::Instant::now();
        let response = request.send();
        if self.verbose {
            // stderr 纪律：只输出 method/path/耗时，不含 query 与
            // body —— 敏感信息（hosts 源、扩展路径等）不落日志。query 剥离在
            // verbose_line 内做（本行传入的 path 可能是 activity 的带 query 版本）。
            let elapsed = start.elapsed();
            eprintln!("{}", verbose_line(&method_str, &path, elapsed));
        }
        let response = response.map_err(|e| CliError::Unreachable(transport_error_message(e)))?;
        let status = response.status().as_u16();

        let text = response.text().map_err(|e| {
            // 与 send 失败路径同纪律：reqwest Display 含 " for url (...)"，--api-url 带
            // userinfo 时会把凭证打进输出（F-J-10 只堵了 send 一条路，这里是残留路径）
            CliError::Protocol(format!("读取响应体失败: {}", transport_error_message(e)))
        })?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| CliError::Protocol(format!("响应不是合法 JSON: {e}")))?;

        // 错误解包：形状与 src-tauri/src/api/error.rs 的 ErrorBody 严格对齐
        if let Some(err) = value.get("error").filter(|e| e.is_object()) {
            if let (Some(code), Some(message)) = (
                err.get("code").and_then(|v| v.as_str()),
                err.get("message").and_then(|v| v.as_str()),
            ) {
                return Err(CliError::Api {
                    status,
                    code: code.to_string(),
                    message: message.to_string(),
                });
            }
        }

        if (200..300).contains(&status) {
            Ok(value)
        } else {
            // 非 2xx 却不带标准错误形状：契约破坏，按协议错误处理（exit 1）
            Err(CliError::Protocol(format!(
                "HTTP {status} 响应缺少 {{\"error\":{{\"code\",\"message\"}}}} 形状"
            )))
        }
    }

    /// `send()` 之后的 JSON → 类型化 DTO 收口：数组/对象形状的反序列化失败在此
    /// **显式暴露**为 `CliError::Protocol`（exit 1）—— 契约漂移（字段改名/类型变更）
    /// 不允许静默错解，另由 tests/contract.rs 在 CI 阶段拦截。
    fn decode<T: serde::de::DeserializeOwned>(
        response: Result<serde_json::Value, CliError>,
    ) -> Result<T, CliError> {
        serde_json::from_value(response?).map_err(|e| {
            CliError::Protocol(format!("响应与 DTO 契约不符（服务端可能已改字段）: {e}"))
        })
    }
}

/// 传输层错误 → `Unreachable` 文案（F-J-10）：去掉 reqwest Display 尾部的
/// ` for url (…)`（`--api-url` 可带 userinfo 密码），其余 kind 前缀与 source 链原样
///（`error sending request` / `connection refused` / `operation timed out`）。
fn transport_error_message(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

/// 判断请求路径是否属于支持 `autoStart` 的端点：实例级 page/*、tabs/navigate
/// （CLI 的 instance open 复用 POST tabs）与诊断端点（console/network/network body/
/// screenshot/har/metrics）。其它端点不附加 query。
fn supports_auto_start(path: &str) -> bool {
    let clean = path.split('?').next().unwrap_or(path);
    let Some(rest) = clean.strip_prefix("/api/v1/instances/") else {
        return false;
    };
    let mut segs = rest.split('/');
    let Some(id) = segs.next() else { return false };
    if id.is_empty() {
        return false;
    }
    match (segs.next(), segs.next()) {
        (Some("page"), _) => true,
        (Some("tabs") | Some("navigate"), None) => true,
        (Some("console") | Some("screenshot") | Some("har") | Some("metrics"), None) => true,
        // GET network 与 network/{requestId}/body 同一族
        (Some("network"), _) => true,
        _ => false,
    }
}

/// 在已有 path（可能带 query）上追加 `autoStart=true`。
fn with_auto_start_query(path: &str) -> String {
    if path.contains('?') {
        format!("{path}&autoStart=true")
    } else {
        format!("{path}?autoStart=true")
    }
}

/// extension config 端点路径：可选 environmentId query（env id 为 `env_` 前缀安全字符集，
/// 无需 URL 编码；同 activity 的 limit 直拼先例）
fn config_path(id: &str, env: Option<&str>) -> String {    match env {
        Some(e) => format!("/api/v1/extensions/{id}/config?environmentId={e}"),
        None => format!("/api/v1/extensions/{id}/config"),
    }
}

/// 可选 query 参数拼接：任一 Some → `?a=x&b=y`，全 None → 空串。
/// 参数值需先经 [`q`] 编码（诊断命令的 level/tab/requestId 为用户输入）；数字类
/// （limit/offset/since）为 usize/u64 格式化，天然安全。verbose 请求行的 query 剥离
/// 纪律由 [`verbose_line`] 统一守护。
fn join_query(parts: [Option<String>; 3]) -> String {
    let joined: Vec<String> = parts.into_iter().flatten().collect();
    if joined.is_empty() {
        String::new()
    } else {
        format!("?{}", joined.join("&"))
    }
}

/// query / path 段的 percent-encode（RFC 3986 unreserved：alphanumeric / `-._~` 原样，
/// 其余按 UTF-8 字节 `%XX`）。用户输入的 `--level "error&limit=1"` 直拼会被服务端
/// 拆成两个参数；requestId 在 path 段，若含 `/` 会路由到别的端点
fn q(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// verbose 请求行的纯格式化：`→ {method} {path} ({ms}ms)`。
/// 抽成纯函数以便单测（stderr 是进程级全局资源，打印薄壳不测 —— 与 output.rs 同一取舍）。
/// path 带过 query 的调用（activity 的 `?limit=N`、extension config 的 `?environmentId=`
/// 均非敏感）：打印前剥离 `?` 及之后内容，守住「verbose 不含 query」承诺（limit
/// 虽非敏感但纪律不开口子）；本函数签名只收 method/path/elapsed，
/// body 从类型上就进不来。
fn verbose_line(method: &str, path: &str, elapsed: Duration) -> String {
    let path = path.split('?').next().unwrap_or(path);
    format!("→ {method} {path} ({}ms)", elapsed.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbose_line_formats_method_path_and_elapsed() {
        let line = verbose_line("GET", "/api/v1/instances", Duration::from_millis(23));
        assert_eq!(line, "→ GET /api/v1/instances (23ms)");
    }

    #[test]
    fn verbose_line_zero_elapsed_renders_zero_ms() {
        let line = verbose_line(
            "POST",
            "/api/v1/instances/ins_x/start",
            Duration::from_micros(400),
        );
        assert_eq!(line, "→ POST /api/v1/instances/ins_x/start (0ms)");
    }

    #[test]
    fn verbose_line_strips_query_string() {
        // activity 是全 client 唯一带 query 的 path，verbose 行必须剥离 query：
        // 若摘要行泄漏 query，本用例先红，守住「verbose 不含 query」承诺
        let line = verbose_line(
            "GET",
            "/api/v1/environments/env_1/activity?limit=5",
            Duration::from_millis(12),
        );
        assert_eq!(line, "→ GET /api/v1/environments/env_1/activity (12ms)");
    }

    #[test]
    fn q_percent_encodes_reserved_and_non_ascii() {
        // unreserved 原样（targetId hex / requestId 数字.数字 / level 枚举不受影响）
        assert_eq!(q("error"), "error");
        assert_eq!(q("ABCDEF1234.-_~"), "ABCDEF1234.-_~");
        // 分隔符/保留字：`&`/`=` 不再能拆解 query，`/` 不再能穿越 path 段
        assert_eq!(q("error&limit=1"), "error%26limit%3D1");
        assert_eq!(q("a/b?c#d"), "a%2Fb%3Fc%23d");
        assert_eq!(q("a b"), "a%20b");
        // 非 ASCII 按 UTF-8 字节编码
        assert_eq!(q("错"), "%E9%94%99");
        assert_eq!(q(""), "");
    }

    #[test]
    fn auto_start_scope_covers_page_tabs_navigate_and_diagnostics() {
        assert!(supports_auto_start("/api/v1/instances/ins_1/page/snap"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/page/dialogs?tab=t"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/tabs"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/navigate"));
        // 诊断实例端点同样自动拉起
        assert!(supports_auto_start("/api/v1/instances/ins_1/console"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/console?level=error"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/network"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/network/r1/body"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/network/r1/body?offset=0"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/screenshot"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/har"));
        assert!(supports_auto_start("/api/v1/instances/ins_1/metrics?tab=t"));
        // 非自动拉起端点不附加 query
        assert!(!supports_auto_start("/api/v1/instances/ins_1/start"));
        assert!(!supports_auto_start("/api/v1/instances/ins_1/cdp"));
        assert!(!supports_auto_start("/api/v1/instances/ins_1/proxy/stats"));
        assert!(!supports_auto_start("/api/v1/instances/ins_1/extensions"));
        assert!(!supports_auto_start("/api/v1/environments/env_1/open"));
        assert!(!supports_auto_start("/api/v1/instances"));
        assert_eq!(
            with_auto_start_query("/api/v1/instances/ins_1/page/snap"),
            "/api/v1/instances/ins_1/page/snap?autoStart=true"
        );
        assert_eq!(
            with_auto_start_query("/api/v1/instances/ins_1/page/dialogs?tab=t"),
            "/api/v1/instances/ins_1/page/dialogs?tab=t&autoStart=true"
        );
    }

    /// F-J-10：传输层失败的 Unreachable 文案不得含 URL（`--api-url` 可带 userinfo 密码）。
    /// 经真实连接拒绝路径取 reqwest::Error（随机已释放端口），断言文案既无 `http://`
    /// 也无密码片段，且仍保留 kind/source 可读信息。
    #[test]
    fn unreachable_message_drops_url_and_credentials() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("探针端口绑定失败")
            .local_addr()
            .expect("探针 local_addr 失败")
            .port();
        let client = AgentClient::new(&format!("http://user:s3cret-pass@127.0.0.1:{port}"))
            .expect("构造应成功");
        let err = client.env_list().unwrap_err();
        match &err {
            CliError::Unreachable(msg) => {
                assert!(!msg.contains("http://"), "文案不得含 URL: {msg}");
                assert!(!msg.contains("s3cret-pass"), "文案不得含密码: {msg}");
                assert!(!msg.contains("127.0.0.1"), "文案不得含 host:port: {msg}");
                assert!(
                    msg.contains("error sending request"),
                    "仍保留 reqwest kind 前缀（exit 8 文案可读性）: {msg}"
                );
            }
            other => panic!("连接拒绝应得 Unreachable，实际 {other:?}"),
        }
    }
}

impl AgentClient {
    // -----------------------------------------------------------------------
    // env 命令组
    // -----------------------------------------------------------------------

    /// GET /api/v1/environments
    pub fn env_list(&self) -> Result<Vec<EnvironmentSummary>, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/environments", None, false))
    }

    /// GET /api/v1/environments/{id}
    pub fn env_get(&self, id: &str) -> Result<Environment, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/environments/{id}"),
            None,
            false,
        ))
    }

    /// POST /api/v1/environments —— body 镜像 `CreateEnvironmentInput`（camelCase）。
    /// 轻操作，走 30s 总超时客户端（long = false）。但注意：v0.8.0 起 remote 源在
    /// 服务端会前移拉一次校验（最多 10s 连接 + 30s 总超时），正常网络下仍在 30s 内。
    pub fn env_create(&self, input: EnvHostsInput<'_>) -> Result<Environment, CliError> {
        let body = serde_json::json!({
            "name": input.name,
            // type 恒发（None → null）：服务端对 null 走兼容推导，与缺键同义
            "hostsSourceType": input.kind,
            "hostsSourceUrl": input.url,
            "hostsLocalText": input.text,
            "icon": input.icon,
            "sessionCapture": input.session_capture,
            // color 恒发（None → null）：与服务端 Create 的白名单校验契约一致
            "color": input.color,
        });
        Self::decode(self.send(Method::POST, "/api/v1/environments", Some(body), false))
    }

    /// POST /api/v1/environments/{id}/hosts/refresh —— 响应 `{environmentId, rules, updatedInstances}`。
    /// remote 源现拉一次，服务端最多 10s 连接 + 30s 总超时。**long = true**（F-J-05）：
    /// 服务端 fetch 自身 30s 总超时与 30s 默认客户端恰好相等，CLI 时钟先启动必先
    /// 超时（边界下误报 exit 8）；热更新本身是 O(1) 指针交换，改 long 只消除该竞速。
    pub fn env_hosts_refresh(&self, id: &str) -> Result<HostsRefreshResult, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/environments/{id}/hosts/refresh"),
            None,
            true,
        ))
    }

    /// PATCH /api/v1/environments/{id} —— body 由调用方（cli/env.rs）按「传入才进 body、
    /// 置空传 null」组装（PATCH 部分更新语义），避免本层长参数表。
    pub fn env_patch(&self, id: &str, body: serde_json::Value) -> Result<Environment, CliError> {
        Self::decode(self.send(
            Method::PATCH,
            &format!("/api/v1/environments/{id}"),
            Some(body),
            false,
        ))
    }

    /// DELETE /api/v1/environments/{id} —— 响应 `{"ok": true}`，CLI 契约只关心成败，body 丢弃。
    /// **long = true**：服务端 delete 先等在途 promote（wait_idle，秒级到十秒级）再删整个
    /// profile 目录，30s 总超时会把它误判为传输层超时（exit 8「应用未运行」）——与 stop
    /// / stop-all 的修复同因
    pub fn env_delete(&self, id: &str) -> Result<(), CliError> {
        self.send(
            Method::DELETE,
            &format!("/api/v1/environments/{id}"),
            None,
            true,
        )?;
        Ok(())
    }

    /// POST /api/v1/environments/{id}/stop-all —— 响应 `{environmentId, stopped: [instanceId]}`，
    /// CLI 只消费 `stopped`（env delete 409 编排流用）。**long = true**：服务端串行 stop 每个实例，
    /// 且 stop 返回即登录态已按策略保存完毕（含 profile 文件复制，大 IndexedDB 可达数十秒）
    pub fn env_stop_all(&self, id: &str) -> Result<Vec<String>, CliError> {
        let value = self.send(
            Method::POST,
            &format!("/api/v1/environments/{id}/stop-all"),
            None,
            true,
        )?;
        let stopped = value
            .get("stopped")
            .ok_or_else(|| CliError::Protocol("stop-all 响应缺少 stopped 字段".into()))?
            .clone();
        serde_json::from_value(stopped)
            .map_err(|e| CliError::Protocol(format!("stop-all 响应与 DTO 契约不符: {e}")))
    }

    // -----------------------------------------------------------------------
    // instance 命令组
    // -----------------------------------------------------------------------

    /// GET /api/v1/instances —— 全量实例列表
    pub fn instance_list(&self) -> Result<Vec<InstanceView>, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/instances", None, false))
    }

    /// GET /api/v1/environments/{environment_id}/instances
    pub fn instance_list_by_env(&self, env_id: &str) -> Result<Vec<Instance>, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/environments/{env_id}/instances"),
            None,
            false,
        ))
    }

    /// GET /api/v1/instances/{id}
    pub fn instance_get(&self, id: &str) -> Result<Instance, CliError> {
        Self::decode(self.send(Method::GET, &format!("/api/v1/instances/{id}"), None, false))
    }

    /// POST /api/v1/environments/{environment_id}/instances —— 创建即启动的复合语义，
    /// 首次可能阻塞于内核下载，**long = true**（长操作客户端，见 [`AgentClient::new`]）。
    /// body `{"name": <name>}`（None 序列化为 null = 不命名；无 body 也兼容，
    /// 这里恒发 body 保证形状稳定）。409 INSTANCE_NAME_CONFLICT → exit 5。
    pub fn instance_create(&self, env_id: &str, name: Option<&str>) -> Result<Instance, CliError> {
        let body = serde_json::json!({ "name": name });
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/environments/{env_id}/instances"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/start —— 启动含内核/CDP 等待，**long = true**。
    pub fn instance_start(&self, id: &str) -> Result<Instance, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/start"),
            None,
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/stop —— 优雅退出。**long = true**（0.8.x 修复）：服务端 stop
    /// 返回即登录态已按策略保存完毕（等待 promote 的 profile 文件复制，大 IndexedDB 可达数十秒），
    /// 30s 总超时会把它误判为传输层超时（exit 8「应用未运行」，误导）
    pub fn instance_stop(&self, id: &str) -> Result<Instance, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/stop"),
            None,
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/restart —— stop + start 复合，**long = true**。
    pub fn instance_restart(&self, id: &str) -> Result<Instance, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/restart"),
            None,
            true,
        ))
    }

    /// DELETE /api/v1/instances/{id} —— 运行中实例服务端返回 409（env delete 编排流据此先 stop 再 delete）。
    /// **long = true**：服务端 delete 先等在途 promote（wait_idle）再删 profile 目录，
    /// 30s 总超时会误判为 exit 8「应用未运行」（与 env_delete 同因）
    pub fn instance_delete(&self, id: &str) -> Result<(), CliError> {
        self.send(
            Method::DELETE,
            &format!("/api/v1/instances/{id}"),
            None,
            true,
        )?;
        Ok(())
    }

    /// POST /api/v1/instances/{id}/tabs —— body `{url}`，返回新建标签页 Target。
    /// auto_start 开启时可能触发实例启动（含等 CDP 就绪），走长操作客户端。
    pub fn instance_open(&self, id: &str, url: &str) -> Result<CdpTarget, CliError> {
        let body = serde_json::json!({ "url": url });
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/tabs"),
            Some(body),
            self.auto_start,
        ))
    }

    /// GET /api/v1/instances/{id}/cdp
    pub fn instance_cdp(&self, id: &str) -> Result<CdpEndpoint, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/cdp"),
            None,
            false,
        ))
    }

    /// POST /api/v1/instances/{id}/cdp/sessions —— 发放 CDP 会话（30 分钟有效）。
    /// 远程（经隧道 17891）需 Bearer token；本地直连免鉴权。
    pub fn instance_cdp_session(&self, id: &str) -> Result<CdpSessionView, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/cdp/sessions"),
            None,
            false,
        ))
    }

    // -----------------------------------------------------------------------
    // extension 命令组
    // -----------------------------------------------------------------------

    /// GET /api/v1/extensions
    pub fn extension_list(&self) -> Result<Vec<Extension>, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/extensions", None, false))
    }

    /// GET /api/v1/extensions/{id}
    pub fn extension_get(&self, id: &str) -> Result<Extension, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/extensions/{id}"),
            None,
            false,
        ))
    }

    /// POST /api/v1/extensions —— body `{path}`（服务端读 manifest 提取元数据）。
    pub fn extension_register(&self, path: &str) -> Result<Extension, CliError> {
        let body = serde_json::json!({ "path": path });
        Self::decode(self.send(Method::POST, "/api/v1/extensions", Some(body), false))
    }

    /// PATCH /api/v1/extensions/{id} —— body `{enabled}`；system 扩展服务端返回 403。
    pub fn extension_set_enabled(&self, id: &str, enabled: bool) -> Result<Extension, CliError> {
        let body = serde_json::json!({ "enabled": enabled });
        Self::decode(self.send(
            Method::PATCH,
            &format!("/api/v1/extensions/{id}"),
            Some(body),
            false,
        ))
    }

    /// DELETE /api/v1/extensions/{id} —— 仅移除注册项，不删源文件；system 扩展返回 403。
    pub fn extension_delete(&self, id: &str) -> Result<(), CliError> {
        self.send(
            Method::DELETE,
            &format!("/api/v1/extensions/{id}"),
            None,
            false,
        )?;
        Ok(())
    }

    /// GET /api/v1/extensions/{id}/config —— 可选 `?environmentId=`（省略 = 全局默认）。
    /// 返回 `{environmentId, config}`（未配置 → config null）。
    pub fn extension_config_get(
        &self,
        id: &str,
        env: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let path = config_path(id, env);
        Self::decode(self.send(Method::GET, &path, None, false))
    }

    /// PUT /api/v1/extensions/{id}/config —— body 为配置 JSON 对象（整体覆盖）；
    /// 非法配置 → 400 EXTENSION_CONFIG_INVALID。对新启动实例生效。
    pub fn extension_config_set(
        &self,
        id: &str,
        env: Option<&str>,
        config: &serde_json::Value,
    ) -> Result<serde_json::Value, CliError> {
        let path = config_path(id, env);
        Self::decode(self.send(Method::PUT, &path, Some(config.clone()), false))
    }

    // -----------------------------------------------------------------------
    // runtime / status / doctor
    // -----------------------------------------------------------------------

    /// GET /api/v1/kernel/status（系统 Chrome 定位结果）
    pub fn kernel_status(&self) -> Result<KernelStatus, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/kernel/status", None, false))
    }

    /// GET /api/v1/health
    pub fn health(&self) -> Result<HealthReport, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/health", None, false))
    }

    // -----------------------------------------------------------------------
    // 能力补齐组（instance 轻量轮询 / 标签页自动化 / activity /
    // env status / settings / login-profile）
    // -----------------------------------------------------------------------

    /// GET /api/v1/instances/{id}/status —— 精简视图（轻量轮询用，区别于全量
    /// [`AgentClient::instance_get`]）。
    pub fn instance_status(&self, id: &str) -> Result<InstanceStatusView, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/status"),
            None,
            false,
        ))
    }

    /// GET /api/v1/instances/{id}/console —— 常驻订阅 console 环。
    /// query：可选 level（精确匹配）、tab（targetId 归属过滤）、limit；level/tab 为
    /// 用户输入经 [`q`] 编码
    pub fn instance_console(
        &self,
        id: &str,
        level: Option<&str>,
        tab: Option<&str>,
        limit: Option<usize>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([
            level.map(|l| format!("level={}", q(l))),
            tab.map(|t| format!("tab={}", q(t))),
            limit.map(|n| format!("limit={n}")),
        ]);
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/console{query}"),
            None,
            self.auto_start,
        ))
    }

    /// GET /api/v1/instances/{id}/network —— 常驻订阅请求环
    /// （failedOnly / tab / limit 可选 query；tab 经 [`q`] 编码）
    pub fn instance_network(
        &self,
        id: &str,
        failed_only: bool,
        tab: Option<&str>,
        limit: Option<usize>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([
            (failed_only).then(|| "failedOnly=true".to_string()),
            tab.map(|t| format!("tab={}", q(t))),
            limit.map(|n| format!("limit={n}")),
        ]);
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/network{query}"),
            None,
            self.auto_start,
        ))
    }

    /// GET /api/v1/instances/{id}/network/{requestId}/body —— 分页读响应体
    /// （UTF-16 unit 计量；404 NETWORK_BODY_NOT_FOUND → exit 3，
    /// 409 NETWORK_BODY_UNAVAILABLE → exit 5，均状态码既有映射，无新码）
    pub fn instance_network_body(
        &self,
        id: &str,
        request_id: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([
            offset.map(|n| format!("offset={n}")),
            limit.map(|n| format!("limit={n}")),
            None,
        ]);
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/network/{}/body{query}", q(request_id)),
            None,
            self.auto_start,
        ))
    }

    /// GET /api/v1/instances/{id}/screenshot —— png base64（复用常驻诊断连接）
    pub fn instance_screenshot(&self, id: &str) -> Result<serde_json::Value, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/screenshot"),
            None,
            self.auto_start,
        ))
    }

    /// GET /api/v1/instances/{id}/har —— 请求环生成的 HAR 1.2 文档
    pub fn instance_har(&self, id: &str) -> Result<serde_json::Value, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/har"),
            None,
            self.auto_start,
        ))
    }

    /// GET /api/v1/instances/{id}/metrics —— Performance 指标水位（自由形状 JSON：
    /// 白名单键 → 整数 ms，不建 DTO，同 diagnostics 先例）；tab 可选 query（经 [`q`] 编码）。
    pub fn instance_metrics(
        &self,
        id: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([tab.map(|t| format!("tab={}", q(t))), None, None]);
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/metrics{query}"),
            None,
            self.auto_start,
        ))
    }

    /// GET /api/v1/instances/{id}/proxy/stats —— 代理归因观测（hosts 命中统计 +
    /// 请求日志尾部 + 证据边界 meta）；limit 可选 query（缺省 200，服务端 clamp 1..1000）；
    /// kind 可选（逗号分隔 kind 列表，原样透传，不本地校验——非法值由服务端 400 拒绝）
    pub fn instance_proxy_stats(
        &self,
        id: &str,
        limit: Option<usize>,
        kind: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([
            limit.map(|n| format!("limit={n}")),
            kind.map(|k| format!("kind={}", q(k))),
            None,
        ]);
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/proxy/stats{query}"),
            None,
            false,
        ))
    }

    /// POST /api/v1/instances/{id}/proxy/logs/clear —— 清空实例代理日志
    /// （内存环 + 落盘 JSONL 文件；返回 `{ok:true}`）
    pub fn instance_proxy_logs_clear(&self, id: &str) -> Result<serde_json::Value, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/proxy/logs/clear"),
            None,
            false,
        ))
    }

    /// GET /api/v1/instances/{id}/tabs —— 当前标签页列表（与 POST 同路径不同 method）。
    pub fn instance_tabs(&self, id: &str) -> Result<Vec<CdpTarget>, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/tabs"),
            None,
            self.auto_start,
        ))
    }

    /// POST /api/v1/instances/{id}/navigate —— body `{tabId, url}`（serde key 是 tabId，
    /// 服务端 NavigateBody 显式 rename，非 camelCase 默认的 tab_id）。
    pub fn instance_navigate(
        &self,
        id: &str,
        tab_id: &str,
        url: &str,
    ) -> Result<CdpTarget, CliError> {
        let body = serde_json::json!({ "tabId": tab_id, "url": url });
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/navigate"),
            Some(body),
            self.auto_start,
        ))
    }

    /// POST /api/v1/instances/{id}/focus —— 聚焦窗口；实例未运行 → 409
    /// INSTANCE_NOT_RUNNING（exit 5，非破坏性不确认）。
    pub fn instance_focus(&self, id: &str) -> Result<Instance, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/instances/{id}/focus"),
            None,
            false,
        ))
    }

    /// GET /api/v1/instances/{id}/extensions —— 实例级扩展选择视图
    /// （configured/extensionIds + 每项 selected/locked）。
    pub fn instance_extensions(&self, id: &str) -> Result<InstanceExtensionsView, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/instances/{id}/extensions"),
            None,
            false,
        ))
    }

    /// PATCH /api/v1/instances/{id}/extensions —— body `{extensionIds: [...] | null}`。
    /// None = 重置为未配置（沿用库默认启用的用户扩展）；Some([]) = 明确不装任何用户扩展。
    pub fn instance_set_extensions(
        &self,
        id: &str,
        extension_ids: Option<&[String]>,
    ) -> Result<InstanceExtensionsView, CliError> {
        let body = serde_json::json!({ "extensionIds": extension_ids });
        Self::decode(self.send(
            Method::PATCH,
            &format!("/api/v1/instances/{id}/extensions"),
            Some(body),
            false,
        ))
    }

    /// PATCH /api/v1/instances/{id}/color —— body `{color: "gN" | null}`。
    /// None = 清空覆盖回继承环境身份色；响应为更新后的完整 Instance。
    pub fn instance_set_color(
        &self,
        id: &str,
        color: Option<&str>,
    ) -> Result<Instance, CliError> {
        let body = serde_json::json!({ "color": color });
        Self::decode(self.send(
            Method::PATCH,
            &format!("/api/v1/instances/{id}/color"),
            Some(body),
            false,
        ))
    }

    /// GET /api/v1/proxy-sets —— 代理套组列表。
    pub fn proxy_set_list(&self) -> Result<Vec<ProxySetView>, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/proxy-sets", None, false))
    }

    /// PUT /api/v1/proxy-sets —— body `{id?, name, localMaps, remoteMaps, upstream}`；
    /// 三类字段恒发（None → null），与 REST「整组替换、未给即清空」语义一致。
    /// 响应 `{set, appliedTo, httpsOnly, needsRestart}` 原样 Value（appliedTo = 全部生效的实例 id；
    /// httpsOnly = 运行中但未经代理、HTTPS 已生效而明文 HTTP 待 restart 的实例 id；
    /// needsRestart = 本次不生效、restart 后才生效的实例 id）
    pub fn proxy_set_save(
        &self,
        name: &str,
        id: Option<&str>,
        local_maps: &[serde_json::Value],
        remote_maps: &[serde_json::Value],
        upstream: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({
            "id": id,
            "name": name,
            "localMaps": local_maps,
            "remoteMaps": remote_maps,
            "upstream": upstream,
        });
        Self::decode(self.send(Method::PUT, "/api/v1/proxy-sets", Some(body), false))
    }

    /// DELETE /api/v1/proxy-sets/{id} —— 被 409 PROXY_SET_IN_USE（exit 5）/ 404（exit 3）。
    pub fn proxy_set_delete(&self, id: &str) -> Result<serde_json::Value, CliError> {
        Self::decode(self.send(
            Method::DELETE,
            &format!("/api/v1/proxy-sets/{id}"),
            None,
            false,
        ))
    }

    /// PATCH /api/v1/instances/{id} —— body `{proxySetId: "ps_…" | null}`；
    /// None = 解绑（显式发 null，不是缺键）。响应 `{instance, proxySetApplied}`：更新后的完整
    /// Instance + 本次对运行中实例生效了多少（https-only = 未经代理：HTTPS 已生效、明文 HTTP
    /// 待 restart；needs-restart = 不生效，restart 后才生效）
    pub fn instance_set_proxy_set(
        &self,
        id: &str,
        proxy_set_id: Option<&str>,
    ) -> Result<ProxySetBinding, CliError> {
        let body = serde_json::json!({ "proxySetId": proxy_set_id });
        Self::decode(self.send(
            Method::PATCH,
            &format!("/api/v1/instances/{id}"),
            Some(body),
            false,
        ))
    }

    /// GET /api/v1/environments/{id}/activity?limit=N —— **全 client 唯一带 query 的
    /// path**：limit 是分页数字非敏感，但「verbose 不含 query」纪律不开口子，
    /// verbose 行由 [`verbose_line`] 剥离 query。
    pub fn env_activity(&self, id: &str, limit: i64) -> Result<Vec<AppEvent>, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/environments/{id}/activity?limit={limit}"),
            None,
            false,
        ))
    }

    /// GET /api/v1/environments/{id}/status —— 实例状态计数视图。
    pub fn env_status(&self, id: &str) -> Result<EnvStatus, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/environments/{id}/status"),
            None,
            false,
        ))
    }

    /// GET /api/v1/settings
    pub fn settings_get(&self) -> Result<AppSettingsView, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/settings", None, false))
    }

    /// PUT /api/v1/settings —— body 由命令层按「传入 flag 才进 body」组装（与
    /// env_patch 同模式）；本层不校验，服务端是唯一校验源。
    pub fn settings_update(&self, body: serde_json::Value) -> Result<AppSettingsView, CliError> {
        Self::decode(self.send(Method::PUT, "/api/v1/settings", Some(body), false))
    }

    /// GET /api/v1/login-profiles —— Login Profiles 页全量列表（含环境名）。
    pub fn login_profile_list(&self) -> Result<Vec<LoginProfileRow>, CliError> {
        Self::decode(self.send(Method::GET, "/api/v1/login-profiles", None, false))
    }

    /// GET /api/v1/environments/{id}/login-profile —— 单环境登录态视图。
    pub fn login_profile_get(&self, env_id: &str) -> Result<LoginProfileView, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/environments/{env_id}/login-profile"),
            None,
            false,
        ))
    }

    /// POST /api/v1/environments/{id}/login-profile/capture —— 传统母本自我固化
    /// （不产生新登录态，兼容保留）。**long = true**：对 ready v>0 母本仍执行完整白名单文件复制
    /// （含 IndexedDB，可达数百 MB）且 gate 要等在途固化，与 `--from` 路径耗时同量级。
    /// 409 PROFILE_IN_USE 有多个子场景（登录浏览器运行中 / 捕获已在进行），
    /// 服务端 message 由命令层**原样透传不覆写**（统一翻译会误导）。
    pub fn login_profile_capture(&self, env_id: &str) -> Result<LoginProfileView, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/environments/{env_id}/login-profile/capture"),
            None,
            true,
        ))
    }

    /// POST /api/v1/environments/{id}/login-profile/reset —— 清空母本
    /// （破坏性，命令层总是确认）。**long = true**：文件层清空 + 保险库清空。
    pub fn login_profile_reset(&self, env_id: &str) -> Result<LoginProfileView, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/environments/{env_id}/login-profile/reset"),
            None,
            true,
        ))
    }

    /// POST /api/v1/environments/{id}/login-profile/capture {fromInstanceId}
    /// —— 从已停止实例捕获登录态（实例即登录源；实例须已停止，运行中 → 409）。
    /// **long = true**：文件层固化要复制实例 profile（IndexedDB 可达数百 MB）。
    pub fn login_profile_capture_from(
        &self,
        env_id: &str,
        ins_id: &str,
    ) -> Result<SessionCaptureResult, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/environments/{env_id}/login-profile/capture"),
            Some(serde_json::json!({ "fromInstanceId": ins_id })),
            true,
        ))
    }

    /// GET /api/v1/environments/{id}/session —— 身份层状态（策略/当前代/历史）。
    pub fn session_status(&self, env_id: &str) -> Result<SessionStatus, CliError> {
        Self::decode(self.send(
            Method::GET,
            &format!("/api/v1/environments/{env_id}/session"),
            None,
            false,
        ))
    }

    /// POST /api/v1/environments/{id}/session/restore {generation}
    /// —— 回滚 Cookie 保险库到指定历史代（仅 Cookie 层；文件快照保留当前）。**long = true**：
    /// 与 reset 同族的登录态写操作，与 vault_lock / gate 串行化，极端情况下等待在途固化
    pub fn session_restore(
        &self,
        env_id: &str,
        generation: i64,
    ) -> Result<SessionStatus, CliError> {
        Self::decode(self.send(
            Method::POST,
            &format!("/api/v1/environments/{env_id}/session/restore"),
            Some(serde_json::json!({ "generation": generation })),
            true,
        ))
    }

    // -----------------------------------------------------------------------
    // page 命令组
    // -----------------------------------------------------------------------

    /// page 命令族统一 **long = true（长操作客户端）**，why：服务端有自己的预算
    /// （工具 30s；wait = 用户 timeout + 5s，可远超 30s），客户端 30s 总超时
    /// 与服务端预算赛跑会在边界把 PAGE_TOOL_TIMEOUT 误判成传输层超时
    /// （reqwest 总超时归类 Unreachable → exit 8「应用未运行」，误导）；
    /// 连接超时 3s 仍保护真正的「应用未运行」场景。
    ///
    /// tab 缺省（None → 服务端空串）= 唯一页面标签时自动选中；多标签 → 409
    /// PAGE_TAB_AMBIGUOUS（message 列出全部 targetId 供显式指定；
    /// 显式前缀仍是无匹配 404 / 多匹配 409）。响应为服务端
    /// 原样 JSON（result/instanceId/targetId，snap 另含 text/refs_count/generation）。
    fn page_path(id: &str, tool: &str) -> String {
        format!("/api/v1/instances/{id}/page/{tool}")
    }

    /// POST /api/v1/instances/{id}/page/snap —— body `{tab?}`
    pub fn page_snap(
        &self,
        id: &str,
        tab: Option<&str>,
        flags: &crate::cli::page::SnapFlags,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({
            "tab": tab,
            "compact": flags.compact,
            "interactive": flags.interactive,
            "depth": flags.depth,
            "urls": flags.urls,
            "selector": flags.selector,
        });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "snap"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/click —— body `{target, double?, right?, tab?}`
    pub fn page_click(
        &self,
        id: &str,
        target: &str,
        double: bool,
        right: bool,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body =
            serde_json::json!({ "target": target, "double": double, "right": right, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "click"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/hover —— body `{target, tab?}`
    pub fn page_hover(
        &self,
        id: &str,
        target: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "hover"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/scroll —— body `{target?, dx, dy, tab?}`
    ///（dx/dy = CSS 像素可负；target 缺省 = 整页滚动）
    pub fn page_scroll(
        &self,
        id: &str,
        target: Option<&str>,
        dx: f64,
        dy: f64,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "dx": dx, "dy": dy, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "scroll"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/drag —— body `{from, to, tab?}`
    pub fn page_drag(
        &self,
        id: &str,
        from: &str,
        to: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "from": from, "to": to, "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "drag"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/select —— body `{target, value, tab?}`
    ///（value 按 option 的 value 或可见文本匹配）
    pub fn page_select(
        &self,
        id: &str,
        target: &str,
        value: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "value": value, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "select"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/check —— body `{target, uncheck?, tab?}`
    pub fn page_check(
        &self,
        id: &str,
        target: &str,
        uncheck: bool,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "uncheck": uncheck, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "check"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/tap —— body `{target, tab?}`
    pub fn page_tap(
        &self,
        id: &str,
        target: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "tap"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/fill —— body `{target, value, tab?}`
    /// （value 空串 = 仅清空，服务端语义）
    pub fn page_fill(
        &self,
        id: &str,
        target: &str,
        value: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "value": value, "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "fill"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/press —— body `{key, target?, tab?}`
    pub fn page_press(
        &self,
        id: &str,
        key: &str,
        target: Option<&str>,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "key": key, "target": target, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "press"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/wait —— body `{selector, state?, timeout?, tab?}`
    /// （timeout 为时长字符串："10s"/"250ms"/裸数字=ms，服务端解析，CLI 不做本地解析）
    pub fn page_wait(
        &self,
        id: &str,
        selector: &str,
        state: Option<&str>,
        timeout: Option<&str>,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "selector": selector, "state": state, "timeout": timeout, "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "wait"), Some(body), true))
    }

    /// GET /api/v1/instances/{id}/page/dialogs —— query `tab?&since=`（GET 查询面）
    pub fn page_dialogs(
        &self,
        id: &str,
        tab: Option<&str>,
        since: Option<u64>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([
            tab.map(|t| format!("tab={}", q(t))),
            since.map(|n| format!("since={n}")),
            None,
        ]);
        Self::decode(self.send(
            Method::GET,
            &format!("{}{query}", Self::page_path(id, "dialogs")),
            None,
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/eval —— body `{expression, tab?}`
    /// （高权限原语：任意 JS 求值，仅在 page 原语不够用时用）
    pub fn page_eval(
        &self,
        id: &str,
        expression: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "expression": expression, "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "eval"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/raw —— body `{method, params?, tab?, browser?}`
    pub fn page_raw(
        &self,
        id: &str,
        method: &str,
        params: serde_json::Value,
        tab: Option<&str>,
        browser: bool,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "method": method, "params": params, "tab": tab, "browser": browser });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "raw"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/html —— body `{selector?, tab?}`
    /// （selector 缺省 = 整文档 outerHTML；响应主产物在 html 字段，可能很大）
    pub fn page_html(
        &self,
        id: &str,
        selector: Option<&str>,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "selector": selector, "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "html"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/clickxy —— body `{x, y, tab?}`
    pub fn page_clickxy(
        &self,
        id: &str,
        x: f64,
        y: f64,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "x": x, "y": y, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "clickxy"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/loadall —— body `{selector, interval?, maxClicks?, tab?}`
    /// （interval 时长字符串服务端解析；maxClicks 缺省 200）
    pub fn page_loadall(
        &self,
        id: &str,
        selector: &str,
        interval: Option<&str>,
        max_clicks: Option<u32>,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "selector": selector, "interval": interval, "maxClicks": max_clicks, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "loadall"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/type —— body `{text, tab?}`
    /// （对当前焦点元素输入；跨域 iframe 输入唯一路径）
    pub fn page_type(
        &self,
        id: &str,
        text: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "text": text, "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "type"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/navigate —— body `{url, tab?}`
    /// （page session 内导航，保留历史；响应含 loaded：false = 窗口内未证实
    /// 加载完成，非失败）
    pub fn page_navigate(
        &self,
        id: &str,
        url: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "url": url, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "navigate"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/back —— body `{tab?}`
    /// （历史后退；无更早条目 → 409 PAGE_NAV_NO_HISTORY）
    pub fn page_back(&self, id: &str, tab: Option<&str>) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "tab": tab });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "back"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/forward —— body `{tab?}`
    /// （历史前进；无更晚条目 → 409 PAGE_NAV_NO_HISTORY）
    pub fn page_forward(&self, id: &str, tab: Option<&str>) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "forward"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/reload —— body `{ignoreCache?, tab?}`
    /// （重载；响应含 loaded，语义同 navigate）
    pub fn page_reload(
        &self,
        id: &str,
        ignore_cache: bool,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "ignoreCache": ignore_cache, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "reload"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/screenshot —— body `{target?, full?, tab?}`
    /// （target 缺省 = 当前视口；full=true 截整文档；响应 data 为 base64 png）
    pub fn page_screenshot(
        &self,
        id: &str,
        target: Option<&str>,
        full: bool,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "full": full, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "screenshot"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/extract —— body `{target?, tab?}`
    /// （target 缺省 = 主文档内最大表格自动发现；响应 {columns, rows, coverage, meta}）
    pub fn page_extract(
        &self,
        id: &str,
        target: Option<&str>,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "extract"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/pdf —— body `{tab?, landscape?, printBackground?,
    /// paperWidth?, paperHeight?}`（纸张单位英寸；缺省 Letter 纵向带背景）
    pub fn page_pdf(
        &self,
        id: &str,
        tab: Option<&str>,
        landscape: bool,
        print_background: bool,
        paper_width: Option<f64>,
        paper_height: Option<f64>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({
            "tab": tab,
            "landscape": landscape,
            "printBackground": print_background,
            "paperWidth": paper_width,
            "paperHeight": paper_height,
        });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "pdf"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/emulate —— body 三形态：
    /// `{preset}` / `{viewport:{width,height}, userAgent?, mobile?, touch?}` /
    /// `{off:true}`（CLI 侧已归一为枚举，未知预设由服务端 422）
    pub fn page_emulate(
        &self,
        id: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, CliError> {
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "emulate"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/download-wait —— body `{timeoutMs?, tab?}`
    ///（命令式等待：先调本命令再 click 触发下载；服务端等待期间不占实例
    /// 串行锁，click 可并发执行）。long = true 同 page 族——等待窗口可远超
    /// 客户端 30s 总超时
    pub fn page_download_wait(
        &self,
        id: &str,
        timeout_ms: Option<u64>,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "timeoutMs": timeout_ms, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "download-wait"),
            Some(body),
            true,
        ))
    }

    /// GET /api/v1/instances/{id}/page/downloads?tab= —— 下载终态记录环（最近 20 条）
    pub fn page_downloads(
        &self,
        id: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([tab.map(|t| format!("tab={}", q(t))), None, None]);
        Self::decode(self.send(
            Method::GET,
            &format!("{}{query}", Self::page_path(id, "downloads")),
            None,
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/upload —— body `{target, filePath, tab?}`
    ///（filePath 主机绝对路径；拒符号链接/超 100MB 由服务端校验，CLI 不做
    /// 本地预检——服务端是唯一校验源）
    pub fn page_upload(
        &self,
        id: &str,
        target: &str,
        file_path: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "target": target, "filePath": file_path, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "upload"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/diff —— body `{tab?, selector?, compact?,
    /// depth?, baseline?}`（快照文本 diff：无 baseline = 与服务端滚动基线
    /// 比较并更新；响应 {changed, added, removed, counts, diff}）
    pub fn page_diff(
        &self,
        id: &str,
        tab: Option<&str>,
        selector: Option<&str>,
        compact: bool,
        depth: Option<usize>,
        baseline: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({
            "tab": tab,
            "selector": selector,
            "compact": compact,
            "depth": depth,
            "baseline": baseline,
        });
        Self::decode(self.send(Method::POST, &Self::page_path(id, "diff"), Some(body), true))
    }

    /// POST /api/v1/instances/{id}/page/diff-shot —— body `{tab?, full?, baseline}`
    ///（像素 diff：baseline = 基线 png 的 base64；响应 {differing, ratio,
    /// image?, dimensionMismatch?}）
    pub fn page_diff_shot(
        &self,
        id: &str,
        tab: Option<&str>,
        full: bool,
        baseline: &str,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "tab": tab, "full": full, "baseline": baseline });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "diff-shot"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/profiler/start —— body `{tab?, categories?}`
    ///（常驻采样：不占实例串行锁；重复 start → 409）
    pub fn page_profiler_start(
        &self,
        id: &str,
        tab: Option<&str>,
        categories: Option<Vec<String>>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "tab": tab, "categories": categories });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "profiler/start"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/profiler/stop —— body `{out?}`
    ///（停止采样并落盘 traceEvents JSON；out 缺省 <id>-trace.json 服务端 cwd）
    pub fn page_profiler_stop(
        &self,
        id: &str,
        out: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "out": out });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "profiler/stop"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/record/start —— body `{file, fps?, cursor?, tab?}`
    ///（录屏常驻不占实例串行锁；重复 start → 409；无 ffmpeg → 422）
    pub fn page_record_start(
        &self,
        id: &str,
        file: &str,
        fps: Option<u32>,
        cursor: bool,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "file": file, "fps": fps, "cursor": cursor, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "record/start"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/record/stop —— body `{status?}`
    ///（编码收尾可能数秒；响应 { result, path, frames, capturedFrames, fps }）
    pub fn page_record_stop(&self, id: &str, status: bool) -> Result<serde_json::Value, CliError> {
        let body = serde_json::json!({ "status": status });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "record/stop"),
            Some(body),
            true,
        ))
    }

    /// POST /api/v1/instances/{id}/page/intercept —— body `{ rules: [...], tab? }`
    ///（Fetch 会话层拦截规则集整表替换；空数组 = 清空；rules_json 原样嵌入——
    /// 形态校验在服务端 domain 层）
    pub fn page_intercept_set(
        &self,
        id: &str,
        tab: Option<&str>,
        rules_json: &str,
    ) -> Result<serde_json::Value, CliError> {
        let rules: serde_json::Value = serde_json::from_str(rules_json).map_err(|e| {
            CliError::Local(format!("--rules 不是合法 JSON 数组: {e}"))
        })?;
        if !rules.is_array() {
            return Err(CliError::Local(
                "--rules 必须是 JSON 数组（清空传 '[]'）".into(),
            ));
        }
        let body = serde_json::json!({ "rules": rules, "tab": tab });
        Self::decode(self.send(
            Method::POST,
            &Self::page_path(id, "intercept"),
            Some(body),
            // long = true：服务端工具预算 30s，客户端时钟先启动（含连接
            // 建立）——30s 总超时会先到，把服务端 504 PAGE_TOOL_TIMEOUT（exit 5，正确
            // 语义）吞成 exit 8「应用未运行」（与 page 族其余命令的 long=true 同因）
            true,
        ))
    }

    /// GET /api/v1/instances/{id}/page/intercept?tab= —— 规则命中/剩余/活跃 +
    /// 干预记录环 + liveSince
    pub fn page_intercept_get(
        &self,
        id: &str,
        tab: Option<&str>,
    ) -> Result<serde_json::Value, CliError> {
        let query = join_query([tab.map(|t| format!("tab={}", q(t))), None, None]);
        let path = format!("{}{query}", Self::page_path(id, "intercept"));
        Self::decode(self.send(Method::GET, &path, None, false))
    }
}
