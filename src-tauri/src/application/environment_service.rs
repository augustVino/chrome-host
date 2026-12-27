use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;
use uuid::Uuid;

use crate::domain::environment::{
    CreateEnvironmentInput, Environment, HostsSource, HostsSourceType, UpdateEnvironmentInput,
};
use crate::domain::hosts::{self, HostRules};
use crate::error::AppError;
use crate::infrastructure::hosts::resolver;
use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;
use crate::infrastructure::db::repositories::extension_config_repository::ExtensionConfigRepository;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;

use super::activity::Activity;
use super::keep_alive::KeepAliveWatcher;
use super::profile_service::ProfileService;
use super::reconciler::Reconciler;
use super::session_service::SessionService;

/// 环境列表视图：附带对账后的运行时摘要（运行摘要）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentSummary {
    #[serde(flatten)]
    pub environment: Environment,
    pub running_instances: i64,
    pub total_instances: i64,
}

pub struct EnvironmentService {
    envs: Arc<EnvironmentRepository>,
    instances: Arc<InstanceRepository>,
    reconciler: Arc<Reconciler>,
    profiles: Arc<ProfileService>,
    /// 删除前等待在途登录态保存（promote）：reconciler 关窗路径的 CAS 置 stopped 早于内联 promote，
    /// 预检三项全过时 promote 可能仍在从实例目录复制（见 [`Self::delete`]）
    sessions: Arc<SessionService>,
    /// 环境删除时级联清理 extension_configs 的 per-env 行
    extension_configs: Arc<ExtensionConfigRepository>,
    activity: Arc<Activity>,
    keep_alive: Arc<KeepAliveWatcher>,
    paths: crate::infrastructure::paths::AppPaths,
}

impl EnvironmentService {
    pub fn new(
        envs: Arc<EnvironmentRepository>,
        instances: Arc<InstanceRepository>,
        reconciler: Arc<Reconciler>,
        profiles: Arc<ProfileService>,
        sessions: Arc<SessionService>,
        extension_configs: Arc<ExtensionConfigRepository>,
        activity: Arc<Activity>,
        keep_alive: Arc<KeepAliveWatcher>,
        paths: crate::infrastructure::paths::AppPaths,
    ) -> Self {
        EnvironmentService { envs, instances, reconciler, profiles, sessions, extension_configs, activity, keep_alive, paths }
    }

    /// 创建。前移校验顺序：name → hostsSourceType 合法性 → hosts 终值 resolve
    ///（remote 真拉一次 / local 解析文本；失败即失败，环境不创建）→ 其余字段。
    /// resolve 不落结果：实例启动仍现拉（纪律不变），这里只保证「创建时能过」
    /// 与「启动时能起」是同一套语义。
    pub async fn create(&self, input: CreateEnvironmentInput) -> Result<Environment, AppError> {
        let (env, source) = build_create(input)?;
        resolver::resolve(&source).await?;
        self.envs.insert(&env)?;
        self.emit("environment-created", &env.id);
        tracing::info!("环境创建成功: {} ({})", env.name, env.id);
        Ok(env)
    }

    /// PATCH 部分更新。hosts 三字段变化时对终值前移校验（失败即 400/500，不落库），
    /// 并返回规则供 api handler 热更新运行中实例（编排点在 handler：本服务不持有
    /// InstanceService，后者已反向持有 env_repo；与 settings::put 调 tunnel.apply 同款）。
    /// 返回 rules 的三态：hosts 未动 → None（不触发热更新，PATCH 名称不该出网络）；
    /// 动了且终值为空（用户清空 hosts）→ Some(空表)，代理整表换空 → 全未命中 → 直连，
    /// 即时生效（否则运行中实例仍按旧规则走代理且 UI 无提示，是静默不一致）；
    /// 动了且非空 → Some(rules)。
    /// instances.host_rules 快照不动：那是启动时快照（证据语义），热更新不改它。
    /// 其他字段变化仅影响之后启动的 Instance。
    pub async fn update(
        &self,
        id: &str,
        input: UpdateEnvironmentInput,
    ) -> Result<(Environment, Option<HostRules>), AppError> {
        let current = self.envs.get(id)?;
        let (env, source_changed) = apply_patch(current, input)?;

        // 终值校验：只对应用 patch 后的 hosts_source() resolve，避免「改了 A 字段
        // 却因 B 字段存量问题被拦」；hosts 字段未动则不重拉
        let rules = rules_after_patch(source_changed, &env.hosts_source()).await?;

        self.envs.update(&env)?;

        // keepAlive 开关联动：开 → 为运行中实例注册监控（register 幂等）；关 → 取消该环境
        // **全部**实例的监控（不只存活实例：自动重启失败退避中的实例此刻是 error 态，
        // monitor 仍在，不 cancel 会在退避结束后把它拉起）
        let instances = self.instances.list_by_env(id)?;
        if env.keep_alive {
            for ins in instances.iter().filter(|i| i.status.is_alive_status()) {
                self.keep_alive.register(&ins.id);
            }
        } else {
            let all_ids: Vec<String> = instances.into_iter().map(|i| i.id).collect();
            self.keep_alive.cancel_all(&all_ids);
        }

        self.emit("environment-updated", id);
        Ok((env, rules))
    }

    /// 重拉 remote hosts 并返回规则（handler 调 InstanceService::update_hosts_runtime 热更新）。
    /// local 源不支持：文本就在 DB 里，没有「重拉」语义，改文本走 PATCH。
    pub async fn refresh_hosts(&self, id: &str) -> Result<(Environment, HostRules), AppError> {
        let env = self.envs.get(id)?;
        if env.hosts_source_type != HostsSourceType::Remote {
            return Err(AppError::business(
                400,
                "HOSTS_SOURCE_INVALID",
                "仅 remote 源支持刷新",
            ));
        }
        let source = env.hosts_source();
        let rules = resolver::resolve(&source)
            .await?
            .ok_or_else(|| {
                // remote 但 url 为空：不是「刷新成功但空」，是源木身不可用
                AppError::business(
                    400,
                    "HOSTS_SOURCE_INVALID",
                    "remote 源未配置 hostsSourceUrl",
                )
            })?;
        self.emit_with(
            "hosts-refreshed",
            id,
            &format!("{} 条映射", rules.len()),
        );
        Ok((env, rules))
    }

    pub fn get(&self, id: &str) -> Result<Environment, AppError> {
        self.envs.get(id)
    }

    /// 列表 + 对账后的运行时摘要
    pub async fn list_summary(&self) -> Result<Vec<EnvironmentSummary>, AppError> {
        let envs = self.envs.list()?;
        let mut counts: HashMap<String, (i64, i64)> = HashMap::new();
        for ins in self.instances.list_all()? {
            let ins = self.reconciler.reconcile(&ins).await;
            let entry = counts.entry(ins.environment_id.clone()).or_insert((0, 0));
            entry.1 += 1;
            if ins.status.is_alive_status() {
                entry.0 += 1;
            }
        }
        Ok(envs
            .into_iter()
            .map(|environment| {
                let (running_instances, total_instances) =
                    counts.get(&environment.id).copied().unwrap_or((0, 0));
                EnvironmentSummary { environment, running_instances, total_instances }
            })
            .collect())
    }

    /// 删除：有运行中实例 → 409；否则级联删除实例记录与 profile 目录。
    ///
    /// 顺序纪律：「全部预检 → 删文件 → 删行」。删文件不可逆而删行可重试，所以所有可能 409
    /// 的条件（存活实例、遗留登录浏览器）必须在动任何文件之前全部通过；否则并发 create
    /// 撞上时会留下「目录已删、行仍在」的实例，用户 start 它会在空目录上重建 profile（登录态丢失）
    ///
    /// 预检之前先等在途登录态保存（方案 D 覆盖缺口）：reconciler 关窗路径
    /// （`check_tabs_closed`）在**内联 promote 之前**就已 CAS 置 stopped，所以 promote 进行中
    /// （持 vault_lock + gate，从实例 profile 目录复制，数秒到十秒级）时下方三项预检全部通过；
    /// 此时 `remove_dir_all(实例目录)` 会让 copier 中途 NotFound → 固化早退 → 母本置 error，
    /// 随后 `profiles.delete_for_env` 的 try_lock 撞上 gate → 409 PROFILE_IN_USE，留下
    /// 「实例目录与行已删、环境仍在、母本 error」的半完成态。等待放在 `count_running_by_env`
    /// 之前：预检看到的必须是等待结束后的状态
    pub async fn delete(&self, id: &str) -> Result<(), AppError> {
        self.envs.get(id)?;

        self.sessions.wait_idle().await;
        self.profiles.wait_idle().await;

        if self.instances.count_running_by_env(id)? > 0 {
            return Err(AppError::conflict(
                "ENVIRONMENT_HAS_RUNNING_INSTANCES",
                "环境仍有运行中的实例，请先停止",
            ));
        }
        // 预检 1：遗留登录浏览器（profiles.delete_for_env 的 409 条件）提前
        if self.profiles.has_orphan_login_browser(id)? {
            return Err(AppError::conflict(
                "PROFILE_IN_USE",
                "遗留登录浏览器运行中（旧版本 launch 遗留），请先关闭该浏览器窗口",
            ));
        }
        // 预检 2：逐行复查存活。上方 count 检查与目录删除之间可能插入并发
        // create（starting 也计入存活）——出现存活实例即中止，此时尚未动任何文件。
        // 并发 create 落在循环之后的残余窗口由 FK 拦住 envs.delete（删除响亮失败而非静默孤儿）
        let list = self.instances.list_by_env(id)?;
        for ins in &list {
            let fresh = match self.instances.get(&ins.id) {
                Ok(fresh) => fresh,
                Err(e) if e.code() == "INSTANCE_NOT_FOUND" => continue, // 行已被并发路径清理
                Err(e) => return Err(e),
            };
            if fresh.status.is_alive_status() {
                return Err(AppError::conflict(
                    "ENVIRONMENT_HAS_RUNNING_INSTANCES",
                    "环境仍有运行中的实例，请先停止",
                ));
            }
        }
        // 条件删行 + 行数比对**先于文件删除**（与
        // instance delete 同因）：CAS 先落定输赢，输 = 409 且文件未动；赢 = 行已删、
        // keepAlive monitor 后续 mark_starting 匹配 0 行不 spawn。keepAlive 环境
        // 的 stopped 实例在删文件窗口内可被 monitor 抢先拉起——本服务不在此处
        // cancel 是权衡而非能力缺失（入口存在：keep_alive.cancel_all）：mismatch
        // 409 后若 cancel，未删实例将失去监控且无再注册来源，代价大于保留监控
        let deleted = self.instances.delete_by_env_if_not_alive(id)?;
        if deleted != list.len() {
            return Err(AppError::conflict(
                "ENVIRONMENT_HAS_RUNNING_INSTANCES",
                "环境存在刚被拉起或新增的实例（并发竞争），请重试删除",
            ));
        }
        // 删文件（best effort）：profile 目录 + 物化扩展目录
        for ins in &list {
            let dir = std::path::Path::new(&ins.profile_dir);
            if let Err(e) = std::fs::remove_dir_all(dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("清理实例 profile 失败（继续）: {} - {e}", ins.profile_dir);
                }
            }
            self.paths.remove_instance_generated_extensions(&ins.id);
        }
        // 级联清理登录 profile（清目录 + 删行；409 条件已在预检 1 排除，仅剩 gate 瞬时占用）
        self.profiles.delete_for_env(id)?;
        // 级联清理扩展 per-env 配置行（全局默认行不受影响）
        self.extension_configs.delete_for_env(id)?;

        // 并发 create 的新行落在条件删行之后（create 含秒级端口探测，落点随机）：
        // 新 starting 行不被命中 → envs.delete 撞 FK——裸 Db 500 改为语义 409
        //（与 create 的同名 UNIQUE → 409 映射同手法），用户重试得正确预检结果
        if let Err(e) = self.envs.delete(id) {
            if matches!(
                &e,
                AppError::Db(rusqlite::Error::SqliteFailure(err, _))
                    if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
            ) {
                return Err(AppError::conflict(
                    "ENVIRONMENT_HAS_RUNNING_INSTANCES",
                    "环境存在刚被创建的实例（并发竞争），请重试删除",
                ));
            }
            return Err(e);
        }
        // 环境根目录收尾清理（best-effort）：实例/母本子目录已清，残留的只有
        // 空目录骨架与会话保险库文件，不制留下孤儿目录
        let _ = std::fs::remove_dir_all(self.paths.environment_dir(id));
        self.emit("environment-deleted", id);
        tracing::info!("环境已删除: {id}");
        Ok(())
    }

    fn emit(&self, event: &str, id: &str) {
        self.emit_with(event, id, "");
    }

    fn emit_with(&self, event: &str, id: &str, message: &str) {
        self.activity.record("info", event, Some(id), Some(id), message);
    }
}

/// 兼容推导：旧客户端不传 hostsSourceType 时，传了 hostsSourceUrl → remote，否则 local。
/// 显式传入则以传入为准（非法值 400，不静默回退——静默会把用户拼错的 "remot"
/// 变成 local 且不注入，比报错难排查得多）。
fn derive_hosts_source_type(input: &CreateEnvironmentInput) -> Result<HostsSourceType, AppError> {
    match input.hosts_source_type.as_deref().map(str::trim) {
        None => Ok(if input.hosts_source_url.is_some() {
            HostsSourceType::Remote
        } else {
            HostsSourceType::Local
        }),
        Some(s) => HostsSourceType::parse(s)
            .ok_or_else(|| AppError::business(400, "HOSTS_SOURCE_INVALID", format!("hostsSourceType 必须为 local / remote，实际: {s}"))),
    }
}

/// 组装待插入的 Environment（name/type/sessionCapture 校验 + url 合法性），并返回
/// hosts 解析输入供前移 resolve。纯函数：校验语义不依赖完整服务装配即可单测
///（与 instance_service 的 insert 唯一约束映射同款取舍）。
/// 非空 hostsSourceUrl 无论 type 都校验（与 apply_patch 同纪律）：local 环境也能存下一个
/// 非法 url，之后切 remote 时才在启动期爆 HOSTS_FETCH_FAILED，不如创建时就拦
fn build_create(input: CreateEnvironmentInput) -> Result<(Environment, HostsSource), AppError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(AppError::invalid_request("环境名称不能为空"));
    }
    let hosts_source_type = derive_hosts_source_type(&input)?;
    let hosts_source_url = normalize_optional(&input.hosts_source_url);
    if let Some(url) = &hosts_source_url {
        if !hosts::is_valid_source_url(url) {
            return Err(source_url_invalid(url));
        }
    }

    let now = chrono::Utc::now().timestamp_millis();
    let session_capture = parse_session_capture(input.session_capture.as_deref())?;
    let color = match input.color.as_deref() {
        None => None,
        Some(raw) => Some(validate_color(raw)?),
    };
    let env = Environment {
        id: format!("env_{}", Uuid::new_v4()),
        name: name.to_string(),
        hosts_source_type,
        hosts_local_text: input.hosts_local_text,
        hosts_source_url,
        icon: input.icon,
        startup_args: None,
        keep_alive: false,
        session_capture,
        color,
        created_at: now,
        updated_at: now,
    };
    Ok((env.clone(), env.hosts_source()))
}

/// 应用 PATCH 到终值；返回 (终值, hosts 三字段是否变化)。纯函数，理由同 build_create。
/// url 合法性两层：① 本次提供的非空 hostsSourceUrl 一律校验（无论 type，不合法 → 400）——
/// 否则 local 环境能落库一个非法 url，之后切 remote 时才在启动期爆 HOSTS_FETCH_FAILED；
/// ② 终值校验保留：PATCH 传 {hostsSourceType: local} 把 remote 改 local 时，库里残留的
/// url 不再参与解析，不因它非法而拦（它已经被架空，且不是本次提供的）
fn apply_patch(
    mut env: Environment,
    input: UpdateEnvironmentInput,
) -> Result<(Environment, bool), AppError> {
    let before = env.hosts_source();
    let type_before = env.hosts_source_type;

    if let Some(name) = input.name {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::invalid_request("环境名称不能为空"));
        }
        env.name = name.to_string();
    }
    if let Some(t) = input.hosts_source_type {
        env.hosts_source_type = match t {
            None => HostsSourceType::default(),
            Some(s) => HostsSourceType::parse(s.trim()).ok_or_else(|| {
                AppError::business(
                    400,
                    "HOSTS_SOURCE_INVALID",
                    format!("hostsSourceType 必须为 local / remote，实际: {s}"),
                )
            })?,
        };
    }
    if let Some(t) = input.hosts_local_text {
        env.hosts_local_text = t;
    }
    if let Some(hs) = input.hosts_source_url {
        // 显式置空（null）/ 空白 = 清除，不校验；非空值无论当前 type 都必须是 http(s) URL
        if let Some(url) = normalize_optional(&hs) {
            if !hosts::is_valid_source_url(&url) {
                return Err(source_url_invalid(&url));
            }
        }
        env.hosts_source_url = hs;
    }
    if let Some(icon) = input.icon {
        env.icon = icon;
    }
    if let Some(args) = input.startup_args {
        env.startup_args = args;
    }
    if let Some(on) = input.keep_alive {
        env.keep_alive = on;
    }
    if let Some(s) = input.session_capture {
        env.session_capture = parse_session_capture(Some(&s))?;
    }
    if let Some(color) = input.color {
        env.color = match color {
            None => None,
            Some(raw) => Some(validate_color(&raw)?),
        };
    }

    // 终值 url 合法性：只看会真正参与解析的那一份
    if let HostsSource::Remote(url) = env.hosts_source() {
        if !hosts::is_valid_source_url(&url) {
            return Err(source_url_invalid(&url));
        }
    }

    let after = env.hosts_source();
    // 变化判定看解析输入而非三个原始字段：remote→local 且两者给同一套映射时
    // 规则实质未变，不触发热更新（少一次代理表重写，无副作用）
    let source_changed = type_before != env.hosts_source_type || before != after;
    env.updated_at = chrono::Utc::now().timestamp_millis();
    Ok((env, source_changed))
}

/// PATCH 后的热更新规则三态（纯函数供单测，update 内联调用）：
/// - hosts 未动 → None（handler 不调 update_hosts_runtime）
/// - 动了且终值为空 → Some(空表)：resolve 对 None 返回 Ok(None)，unwrap_or_default 得空表，
///   代理整表换空 → 全未命中 → 直连，清空即时生效
/// - 动了且非空 → Some(rules)
async fn rules_after_patch(
    source_changed: bool,
    source: &HostsSource,
) -> Result<Option<HostRules>, AppError> {
    if !source_changed {
        return Ok(None);
    }
    Ok(Some(resolver::resolve(source).await?.unwrap_or_default()))
}

fn parse_session_capture(s: Option<&str>) -> Result<crate::domain::environment::SessionCapture, AppError> {
    match s {
        None => Ok(crate::domain::environment::SessionCapture::FirstLogin),
        Some(s) => crate::domain::environment::SessionCapture::parse(s).ok_or_else(|| {
            AppError::invalid_request(format!(
                "sessionCapture 必须为 off / first-login / always，实际: {s}"
            ))
        }),
    }
}

/// 环境色白名单校验：g1..g8（trim 后）；空串/未知值统一 400 INVALID_REQUEST，
/// message 列出允许值（显式回自动用 null；不能用空串，避免两种置空写法分叉）
fn validate_color(raw: &str) -> Result<String, AppError> {
    crate::domain::env_color::normalize_color(raw).ok_or_else(|| {
        AppError::invalid_request(format!(
            "color 必须为 {} 之一（显式置空请用 null），实际: {raw:?}",
            crate::domain::env_color::COLOR_KEYS.join(" / ")
        ))
    })
}

fn normalize_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn source_url_invalid(url: &str) -> AppError {
    AppError::business(
        400,
        "HOSTS_SOURCE_INVALID",
        format!(
            "hostsSourceUrl 必须为 http(s):// 开头的合法 URL，实际: {url}"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::environment::SessionCapture;

    fn create_input(json: &str) -> CreateEnvironmentInput {
        serde_json::from_str(json).expect("测试输入应为合法 JSON")
    }

    fn patch_input(json: &str) -> UpdateEnvironmentInput {
        serde_json::from_str(json).expect("测试输入应为合法 JSON")
    }

    /// 本地 TcpListener 假上游：回固定 hosts 文本（用于前移校验的「能过」路径）
    async fn spawn_hosts_upstream(body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        });
        format!("http://{addr}/hosts")
    }

    // ---------- build_create：兼容推导 + 校验顺序 ----------

    /// 旧客户端只传 url → 推导 remote；不传任何 hosts 字段 → local（文本空 → 不注入）
    #[test]
    fn create_derives_type_for_legacy_clients() {
        let (env, source) = build_create(create_input(
            r#"{"name":"a","hostsSourceUrl":"https://h/hosts"}"#,
        ))
        .unwrap();
        assert_eq!(env.hosts_source_type, HostsSourceType::Remote);
        assert_eq!(source, HostsSource::Remote("https://h/hosts".into()));

        let (env, source) = build_create(create_input(r#"{"name":"a"}"#)).unwrap();
        assert_eq!(env.hosts_source_type, HostsSourceType::Local);
        assert_eq!(source, HostsSource::None, "local 且文本为空 → 不注入");

        let (env, source) = build_create(create_input(
            r#"{"name":"a","hostsSourceType":"local","hostsLocalText":"192.0.2.1 a.com"}"#,
        ))
        .unwrap();
        assert_eq!(env.hosts_source_type, HostsSourceType::Local);
        assert_eq!(source, HostsSource::Local("192.0.2.1 a.com".into()));
    }

    /// 校验顺序（任务书冻结）：name → hostsSourceType → url 合法性 → 其余。
    /// 非法 type 必须先于非法 url 报出（两者同时错时报 type），保证错误可预期。
    #[test]
    fn create_validation_order_is_name_then_type_then_url() {
        let e = build_create(create_input(
            r#"{"name":"  ","hostsSourceType":"bogus","hostsSourceUrl":"ftp://x"}"#,
        ))
        .unwrap_err();
        assert_eq!(e.code(), "INVALID_REQUEST", "空 name 最先报");

        let e = build_create(create_input(
            r#"{"name":"a","hostsSourceType":"bogus","hostsSourceUrl":"ftp://x"}"#,
        ))
        .unwrap_err();
        assert_eq!(e.code(), "HOSTS_SOURCE_INVALID");
        assert!(e.to_string().contains("bogus"), "type 错误先于 url 错误: {e}");

        let e = build_create(create_input(
            r#"{"name":"a","hostsSourceType":"remote","hostsSourceUrl":"ftp://x"}"#,
        ))
        .unwrap_err();
        assert_eq!(e.code(), "HOSTS_SOURCE_INVALID");
        assert!(e.to_string().contains("ftp://x"), "{e}");
    }

    /// 非空 url 无论 type 都校验（F-B-11，与 apply_patch 同纪律）：local 类型传非法 url → 400，
    /// 不再因「被架空」而放行落库；合法 url 在 local 下正常接受（残留不参与解析）
    #[test]
    fn create_local_type_still_validates_provided_url() {
        let e = build_create(create_input(
            r#"{"name":"a","hostsSourceType":"local","hostsSourceUrl":"ftp://ignored","hostsLocalText":"192.0.2.1 a.com"}"#,
        ))
        .unwrap_err();
        assert_eq!((e.status(), e.code()), (400, "HOSTS_SOURCE_INVALID"), "{e}");
        assert!(e.to_string().contains("ftp://ignored"), "message 点名非法值: {e}");

        let (env, source) = build_create(create_input(
            r#"{"name":"a","hostsSourceType":"local","hostsSourceUrl":"https://h/hosts","hostsLocalText":"192.0.2.1 a.com"}"#,
        ))
        .unwrap();
        assert_eq!(env.hosts_source_type, HostsSourceType::Local);
        assert_eq!(env.hosts_source_url.as_deref(), Some("https://h/hosts"), "合法 url 原样保留");
        assert_eq!(source, HostsSource::Local("192.0.2.1 a.com".into()), "local 下 url 仍不参与解析");

        // 空串 / 空白 = 未配置，不校验（normalize 后为 None）
        let (env, _) = build_create(create_input(
            r#"{"name":"a","hostsSourceType":"local","hostsSourceUrl":"   "}"#,
        ))
        .unwrap();
        assert_eq!(env.hosts_source_url, None);
    }

    // ---------- 前移校验：resolve 走真网络（假上游） ----------

    /// 创建时前移 resolve：remote 可达且非空 → 通过；这就是 create 里那一行的语义，
    /// 不装配整个服务也能验证（Activity/Reconciler 需 AppHandle，测试拿不到）
    #[tokio::test]
    async fn create_precheck_remote_ok() {
        let url = spawn_hosts_upstream("10.5.5.5 pre.test\n").await;
        let (_, source) = build_create(create_input(&format!(
            r#"{{"name":"a","hostsSourceType":"remote","hostsSourceUrl":"{url}"}}"#
        )))
        .unwrap();
        let rules = resolver::resolve(&source).await.unwrap().expect("非空 → Some");
        assert!(rules.to_snapshot_json().contains("pre.test"));
    }

    /// 创建时前移 resolve：local 全注释文本（源自身为空）→ HOSTS_EMPTY，环境不创建。
    /// 即使本机 /etc/hosts 有非回环条目也不靠打底蒙混（review 打回点）。
    #[tokio::test]
    async fn create_precheck_local_comment_only_rejected() {
        let (_, source) = build_create(create_input(
            // raw string 用 r## 包裹：body 里的 hosts 文本以 # 开头，`"#` 会提前终止 r#"…"#
            r##"{"name":"a","hostsSourceType":"local","hostsLocalText":"# 还没填\n\n"}"##,
        ))
        .unwrap();
        // 派生会 trim 首尾空白（domain 测试已锁），注释行本身仍在 → 源自身为空
        assert_eq!(source, HostsSource::Local("# 还没填".into()));
        let e = resolver::resolve(&source).await.unwrap_err();
        assert_eq!(e.code(), "HOSTS_EMPTY");
    }

    /// 创建时前移 resolve：remote 不可达 → HOSTS_FETCH_FAILED，环境不创建（create 内先 resolve 再 insert）
    #[tokio::test]
    async fn create_precheck_remote_unreachable_fails() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener); // 端口已释放，连接必拒
        let (_, source) = build_create(create_input(&format!(
            r#"{{"name":"a","hostsSourceType":"remote","hostsSourceUrl":"http://{addr}/hosts"}}"#
        )))
        .unwrap();
        let e = resolver::resolve(&source).await.unwrap_err();
        assert_eq!(e.code(), "HOSTS_FETCH_FAILED");
    }

    // ---------- apply_patch：终值校验 + 变化判定 ----------

    fn base_env() -> Environment {
        build_create(create_input(r#"{"name":"base","hostsSourceType":"remote","hostsSourceUrl":"https://h/hosts"}"#))
            .unwrap()
            .0
    }

    /// 不动 hosts 字段 → source_changed=false（PATCH 名称不该出网络/热更新）
    #[test]
    fn patch_unrelated_fields_does_not_flag_hosts_change() {
        let (env, changed) = apply_patch(base_env(), patch_input(r#"{"name":"new","keepAlive":true}"#))
            .unwrap();
        assert!(!changed);
        assert_eq!(env.name, "new");
        assert!(env.keep_alive);
    }

    /// 三字段任一变化 → changed；remote→local 且 url 残留时终值取 local 文本（url 架空）
    #[test]
    fn patch_hosts_fields_flag_change_and_derive_final_value() {
        let (_, changed) =
            apply_patch(base_env(), patch_input(r#"{"hostsSourceUrl":"https://h2/hosts"}"#)).unwrap();
        assert!(changed, "url 变 → 热");

        let (env, changed) = apply_patch(
            base_env(),
            patch_input(r#"{"hostsSourceType":"local","hostsLocalText":"192.0.2.1 a.com"}"#),
        )
        .unwrap();
        assert!(changed, "type 变 → 热");
        assert_eq!(env.hosts_source_type, HostsSourceType::Local);
        assert_eq!(env.hosts_source(), HostsSource::Local("192.0.2.1 a.com".into()));
        assert_eq!(env.hosts_source_url.as_deref(), Some("https://h/hosts"), "残留 url 不删，只是不参与");
    }

    /// 终值 url 合法性：改成非法 url → 400；但 remote→local 架空的是**库里残留**的非法 url（本次未提供）→ 放行。
    /// 本次提供的 url 无论 type 都校验，见 patch_validates_provided_url_regardless_of_type
    #[test]
    fn patch_validates_only_final_source() {
        let e = apply_patch(base_env(), patch_input(r#"{"hostsSourceUrl":"ftp://bad"}"#)).unwrap_err();
        assert_eq!(e.code(), "HOSTS_SOURCE_INVALID");

        let mut env = base_env();
        env.hosts_source_url = Some("ftp://bad".into());
        let (env, changed) = apply_patch(env, patch_input(r#"{"hostsSourceType":"local","hostsLocalText":"192.0.2.1 a.com"}"#))
            .unwrap();
        assert!(changed);
        assert_eq!(env.hosts_source(), HostsSource::Local("192.0.2.1 a.com".into()));
    }

    /// 本次提供的非空 hostsSourceUrl 无论 type 都校验（F-B-11）：local 环境 PATCH 非法 url → 400，
/// 不得 200 落库（smoke 第 2 步：POST 不带 type → 推导 local，再 PATCH url）；合法 url → 正常
    /// 接受并标记热更新。显式置空 / 空白 = 清除，不校验
    #[test]
    fn patch_validates_provided_url_regardless_of_type() {
        // 不带 type 创建 → 推导 local（smoke 第 2 步的形态）
        let local_env = build_create(create_input(r#"{"name":"local-env"}"#)).unwrap().0;
        assert_eq!(local_env.hosts_source_type, HostsSourceType::Local);

        let e = apply_patch(local_env.clone(), patch_input(r#"{"hostsSourceUrl":"notaurl"}"#))
            .unwrap_err();
        assert_eq!((e.status(), e.code()), (400, "HOSTS_SOURCE_INVALID"), "{e}");
        assert!(e.to_string().contains("notaurl"), "message 点名非法值: {e}");
        // 协议非 http(s) 同样拒
        for bad in ["ftp://bad/hosts", "example.com/hosts", "javascript:alert(1)"] {
            let e = apply_patch(local_env.clone(), patch_input(&format!(r#"{{"hostsSourceUrl":"{bad}"}}"#)))
                .unwrap_err();
            assert_eq!(e.code(), "HOSTS_SOURCE_INVALID", "{bad}");
        }

        // 合法 url 在 local 环境上也正常接受（残留不参与解析，但值本身必须合法）
        let (env, changed) = apply_patch(
            local_env,
            patch_input(r#"{"hostsSourceUrl":"https://cfg.example.com/hosts?env=qa"}"#),
        )
        .unwrap();
        assert_eq!(
            env.hosts_source_url.as_deref(),
            Some("https://cfg.example.com/hosts?env=qa")
        );
        assert_eq!(env.hosts_source_type, HostsSourceType::Local, "只改 url 不动 type");
        assert_eq!(env.hosts_source(), HostsSource::None, "local 无文本且 url 不参与 → None");
        // 变化判定看解析输入：local 下 url 不参与，before/after 都是 None → 不触发热更新（既有设计）
        assert!(!changed, "url 被 local 架空，解析输入未变 → 不热更新");

        // 显式置空 / 空白 = 清除，不走校验（空白在反序列化阶段已 trim → None）
        let (env, _) = apply_patch(base_env(), patch_input(r#"{"hostsSourceUrl":null}"#)).unwrap();
        assert_eq!(env.hosts_source_url, None);
        let (env, _) = apply_patch(base_env(), patch_input(r#"{"hostsSourceUrl":"   "}"#)).unwrap();
        assert_eq!(env.hosts_source_url, None, "空白 = 清除");
        assert_eq!(env.hosts_source(), HostsSource::None);
    }

    /// 原样重传（url / 文本）→ 解析输入未变 → 不触发热更新（少一次代理表重写）
    #[test]
    fn patch_unchanged_source_not_flagged() {
        let (_, changed) =
            apply_patch(base_env(), patch_input(r#"{"hostsSourceUrl":"https://h/hosts"}"#)).unwrap();
        assert!(!changed, "url 原样重传不触发热更新");

        let (local, _) = build_create(create_input(
            r#"{"name":"l","hostsSourceType":"local","hostsLocalText":"192.0.2.1 a.com"}"#,
        ))
        .unwrap();
        let (_, changed) = apply_patch(
            local,
            patch_input(r#"{"hostsLocalText":"192.0.2.1 a.com"}"#),
        )
        .unwrap();
        assert!(!changed, "文本原样重传不触发热更新");
    }

    /// 清空 hosts（显式置空 → 终值 None）：changed=true 且 rules=Some(空表)，
    /// handler 用空表调 update_hosts_runtime → 代理整表换空 → 运行中实例直连（即时生效，
    /// 不是「保留旧规则直至重启」——那是静默不一致，review 二轮打回点）。
    /// resolve 对 None 返回 Ok(None)，不报 HOSTS_EMPTY
    #[tokio::test]
    async fn patch_clearing_hosts_yields_empty_rules() {
        let (env, changed) = apply_patch(
            base_env(),
            patch_input(r#"{"hostsSourceUrl":null}"#),
        )
        .unwrap();
        assert!(changed);
        assert_eq!(env.hosts_source(), HostsSource::None);
        let rules = rules_after_patch(changed, &env.hosts_source()).await.unwrap();
        assert!(rules.as_ref().is_some_and(|r| r.is_empty()), "清空 → Some(空表)而非 None");
    }

    /// hosts 未动 → None；动了且非空 → Some(非空表)：三态的另两态
    #[tokio::test]
    async fn rules_after_patch_three_states() {
        let url = spawn_hosts_upstream("10.5.5.5 t.test\n").await;
        let (_, source) = build_create(create_input(&format!(
            r#"{{"name":"a","hostsSourceType":"remote","hostsSourceUrl":"{url}"}}"#
        )))
        .unwrap();
        assert_eq!(rules_after_patch(false, &source).await.unwrap(), None, "未动 → None");
        let some = rules_after_patch(true, &source).await.unwrap().expect("动了非空 → Some");
        assert!(some.to_snapshot_json().contains("t.test"));
    }

    /// 环境色：create 接受 g1..g8 并在白名单内归一化；缺省/null = 自动
    #[test]
    fn create_accepts_valid_color_and_defaults_to_auto() {
        let (env, _) = build_create(create_input(r#"{"name":"prod","color":"g1"}"#)).unwrap();
        assert_eq!(env.color.as_deref(), Some("g1"));

        let (env, _) = build_create(create_input(r#"{"name":"prod","color":" g8 "}"#)).unwrap();
        assert_eq!(env.color.as_deref(), Some("g8"), "trim 后落库规范 key");

        let (env, _) = build_create(create_input(r#"{"name":"prod"}"#)).unwrap();
        assert_eq!(env.color, None, "缺省 = 自动派生");
        let (env, _) = build_create(create_input(r#"{"name":"prod","color":null}"#)).unwrap();
        assert_eq!(env.color, None, "null = 自动派生");
    }

    /// 非法环境色（含空串/空白/大小写变体）→ 400 INVALID_REQUEST，message 列出允许值
    #[test]
    fn create_and_patch_reject_invalid_color() {
        for bad in ["", "  ", "g0", "g9", "G1", "red", "auto"] {
            let e = build_create(create_input(&format!(r#"{{"name":"a","color":"{bad}"}}"#))).unwrap_err();
            assert_eq!((e.status(), e.code()), (400, "INVALID_REQUEST"), "{bad:?}");
            assert!(e.to_string().contains("g1"), "message 应列出允许值: {e}");
        }

        // PATCH：缺省不动 / null 置空回自动 / Some 设置 / 非法与空串拒绝
        let base = base_env();
        let (env, changed) = apply_patch(base.clone(), patch_input(r#"{"color":"g5"}"#)).unwrap();
        assert_eq!(env.color.as_deref(), Some("g5"));
        assert!(!changed, "改色不影响 hosts 热更新标记");

        let (env, _) = apply_patch(env, patch_input(r#"{"color":null}"#)).unwrap();
        assert_eq!(env.color, None, "null 显式置空回自动");

        let (env, _) = apply_patch(base.clone(), patch_input(r#"{"name":"n"}"#)).unwrap();
        assert_eq!(env.color, None, "缺省不动");

        // 空串不是置空：必须 400（显式置空传 null）
        let e = apply_patch(base.clone(), patch_input(r#"{"color":""}"#)).unwrap_err();
        assert_eq!((e.status(), e.code()), (400, "INVALID_REQUEST"), "{e}");
        let e = apply_patch(base, patch_input(r#"{"color":"g9"}"#)).unwrap_err();
        assert_eq!((e.status(), e.code()), (400, "INVALID_REQUEST"), "{e}");
    }

    /// 非法 hostsSourceType / sessionCapture → 明确 400 码
    #[test]
    fn patch_rejects_invalid_enums() {
        let e = apply_patch(base_env(), patch_input(r#"{"hostsSourceType":"remot"}"#)).unwrap_err();
        assert_eq!(e.code(), "HOSTS_SOURCE_INVALID");
        let e = apply_patch(base_env(), patch_input(r#"{"sessionCapture":"never"}"#)).unwrap_err();
        assert_eq!(e.code(), "INVALID_REQUEST");
        // hostsSourceType:null → 回退 remote
        let (env, _) = apply_patch(
            build_create(create_input(r#"{"name":"l","hostsSourceType":"local","hostsLocalText":"x.com 1.1.1.1"}"#))
                .unwrap()
                .0,
            patch_input(r#"{"hostsSourceType":null}"#),
        )
        .unwrap();
        assert_eq!(env.hosts_source_type, HostsSourceType::Remote);
        assert_eq!(env.session_capture, SessionCapture::FirstLogin);
    }
}
