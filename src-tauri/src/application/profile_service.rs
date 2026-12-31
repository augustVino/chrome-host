//! Login Profile 生命周期（身份层文件路径）。
//!
//! v0.2.3 起「实例即登录源」：主路径 = 实例里登录 → 关闭实例 → 自动保存
//! （SessionService），本服务收敛为快照本体的文件层操作（capture_files_from /
//! consolidate_from / reset）与查询视图。母本 launch 浏览器子系统已删除
//! （0.3.0 breaking）：launch/reattach/关窗检测/内存判活等 ~400 行进程管理不再存在。
//!
//! 数据安全语义保留：capture/reset/克隆前仍按 ps 扫描检测遗留登录浏览器
//! （旧版本升级场景的孤儿进程）→ 409 / 降级，不 consolidate 一个活着的
//! Chrome 目录（Cookies SQLite 并发写会撕裂）。
//!
//! 纪律："清空"语义用仓储专用 SQL；capture_files_from 的母本互斥由 gate 保证
//!（同一目录上的 consolidate 原子换名不可并发，clone 以 try_lock 降级）。

use std::path::Path;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::domain::environment::Environment;
use crate::domain::login_profile::{LoginProfile, LoginProfileStatus};
use crate::error::AppError;
use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;
use crate::infrastructure::db::repositories::login_profile_repository::LoginProfileRepository;
use crate::infrastructure::paths::AppPaths;
use crate::infrastructure::platform;
use crate::infrastructure::process::ProcessManager;
use crate::infrastructure::profile::copier;

use std::sync::Arc;

/// REST 视图。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginProfileView {
    pub id: String,
    pub name: String,
    pub status: LoginProfileStatus,
    pub snapshot_version: i64,
    pub instances_using: i64,
    pub last_captured_at: Option<i64>,
}

/// Login Profiles 页视图（含环境名）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginProfileRow {
    pub id: String,
    pub environment_id: String,
    pub environment_name: String,
    pub name: String,
    pub status: LoginProfileStatus,
    pub snapshot_version: i64,
    pub instances_using: i64,
    pub last_captured_at: Option<i64>,
}

pub struct ProfileService {
    envs: Arc<EnvironmentRepository>,
    profiles: Arc<LoginProfileRepository>,
    process: Arc<dyn ProcessManager>,
    paths: AppPaths,
    app: AppHandle,
    /// 变更操作（capture/reset）串行闸门：同一母本目录上的 consolidate 原子
    /// 换名必须互斥；clone_for_instance 以 try_lock 检测「操作进行中」并降级。
    /// （launch 已删除，gate 的浏览器用途不复存在，母本互斥语义保留）
    gate: tokio::sync::Mutex<()>,
}

impl ProfileService {
    pub fn new(
        envs: Arc<EnvironmentRepository>,
        profiles: Arc<LoginProfileRepository>,
        process: Arc<dyn ProcessManager>,
        paths: AppPaths,
        app: AppHandle,
    ) -> Self {
        ProfileService { envs, profiles, process, paths, app, gate: tokio::sync::Mutex::new(()) }
    }

    // ---------- 查询 ----------

    /// 全量列表（Login Profiles 页）：仅返回已建行的环境
    pub async fn list(&self) -> Result<Vec<LoginProfileRow>, AppError> {
        let envs = self.envs.list()?;
        let mut rows = Vec::new();
        for env in &envs {
            let Some(profile) = self.profiles.find_by_env(&env.id)? else { continue };
            rows.push(LoginProfileRow {
                environment_name: env.name.clone(),
                instances_using: self.profiles.count_instances_using(&profile.id)?,
                id: profile.id,
                environment_id: profile.environment_id,
                name: profile.name,
                status: profile.status,
                snapshot_version: profile.snapshot_version,
                last_captured_at: profile.last_captured_at,
            });
        }
        Ok(rows)
    }

    /// GET 视图：惰性建行（首次访问 login-profile API/UI 时）。
    /// 刻意不走 gate——3s 轮询不得被长操作阻塞。
    pub async fn view(&self, env_id: &str) -> Result<LoginProfileView, AppError> {
        let env = self.envs.get(env_id)?;
        let profile = self.get_or_create(&env)?;
        self.to_view(&profile)
    }

    /// 文件层身份是否有效（供 SessionService 的 first-login 判空）：
    /// ready 且至少固化过一次。无行（从未配置）视为无身份
    pub fn has_ready_snapshot(&self, env_id: &str) -> Result<bool, AppError> {
        Ok(self
            .profiles
            .find_by_env(env_id)?
            .map(|p| p.has_effective_snapshot())
            .unwrap_or(false))
    }

    /// 身份层不可逆操作（vault clear）前的预检：母本目录上是否有遗留登录浏览器
    /// （旧版 launch 升级遗留）。只读探测，不动文件、不拿 gate；与 reset 内部
    /// 检查同源，把「报错但已部分清空」的窗口压到微秒级 TOCTOU
    pub fn has_orphan_login_browser(&self, env_id: &str) -> Result<bool, AppError> {
        Ok(self
            .profiles
            .find_by_env(env_id)?
            .map(|p| self.orphan_pid(Path::new(&p.profile_dir)).is_some())
            .unwrap_or(false))
    }

    fn to_view(&self, profile: &LoginProfile) -> Result<LoginProfileView, AppError> {
        Ok(LoginProfileView {
            id: profile.id.clone(),
            name: profile.name.clone(),
            status: profile.status,
            snapshot_version: profile.snapshot_version,
            instances_using: self.profiles.count_instances_using(&profile.id)?,
            last_captured_at: profile.last_captured_at,
        })
    }

    /// 启动对账恢复：Capturing 卡死行按快照版本分流（v0 →
    /// not_configured 防 clone 放行空登录态；v>0 → ready 按旧版本号）；
    /// 并对全部母本目录执行换名残留处置（.old 是唯一母本时恢复回位，
    /// 不必等下次 capture 才发现）。main 启动编排调用
    pub fn recover_stale_capturing(&self) {
        match self.profiles.recover_stale_capturing() {
            Ok(0) => {}
            Ok(n) => tracing::warn!("[profile] 启动恢复：{n} 个 Capturing 卡死状态已按版本分流恢复"),
            Err(e) => tracing::warn!("[profile] Capturing 卡死恢复失败（不阻断启动）: {e}"),
        }
        match self.profiles.list_all() {
            Ok(rows) => {
                for row in rows {
                    let dir = std::path::Path::new(&row.profile_dir);
                    match copier::resolve_stale_swap(dir) {
                        Ok(true) => tracing::warn!(
                            "[profile] 启动恢复：母本目录从换名残留回位: {}",
                            dir.display()
                        ),
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!("[profile] 换名残留处置失败（继续）: {} - {e}", dir.display())
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("[profile] 读取 profile 行失败，跳过换名残留处置: {e}"),
        }
    }

    // ---------- 等待在途固化----------

    /// 等待母本目录上的在途文件层变更（传统 capture 的文件复制不持 SessionService
    /// 的 vault_lock，只在这里可见）：拿-放 gate。调用方：InstanceService 的
    /// launch_and_wait / delete / create（带超时降级）——让「复制中」对它们可见，
    /// 不再与固化的同步复制竞争母本目录。拿-放不与其它锁嵌套，全库锁序仍 vault → gate
    pub async fn wait_idle(&self) {
        drop(self.gate.lock().await);
    }

    // ---------- capture----------

    /// 停机捕获快照：遗留登录浏览器运行中 → 409；否则终止孤儿 →
    /// 原地固化（母本目录收敛为白名单文件，version+1）→ ready。
    /// 来源（母本自身）无任何白名单内容 → 409 SESSION_CAPTURE_FAILED，不改任何状态
    /// （旧版母本 launch 已删，空母本再「捕获」只会得到 ready v1 的空身份，永久阻塞
    /// first-login 自动捕获）。
    pub async fn capture(&self, env_id: &str) -> Result<LoginProfileView, AppError> {
        let env = self.envs.get(env_id)?;
        self.get_or_create(&env)?;
        let _gate = self.gate.lock().await;
        // 锁外旧行可能已被并发捕获置 Capturing / 推进版本号；状态判断与版本+1 都以锁内最新行为准
        let profile = fresh_profile_under_lock(&self.profiles, env_id)?;

        // 遗留登录浏览器（旧版本 launch 子系统升级前遗留）→ 代为终止。
        // terminate 内置 SIGTERM→SIGKILL+等待；返回后探活复核（不轻信单次读数）
        let dir = Path::new(&profile.profile_dir);
        if let Some(pid) = self.orphan_pid(dir) {
            tracing::info!("capture 前终止遗留登录浏览器: pid={pid}");
            self.process.terminate(pid)?;
            if self.process.is_alive(pid, dir)? {
                return Err(AppError::business(
                    500,
                    "PROFILE_SNAPSHOT_FAILED",
                    format!("遗留登录浏览器（pid {pid}）未能退出，快照未捕获"),
                ));
            }
        }

        // 来源预检（在 mark_capturing 之前，不改任何状态）：母本为空 / 不存在 → 拒做。
        // 已 ready 且有内容的母本照旧通过（自我固化 + 版本 +1 的遗留语义，兼容保留）
        ensure_source_has_content(dir)?;

        self.profiles.mark_capturing(&profile.id)?;
        self.emit(env_id);

        match self.consolidate_from(Path::new(&profile.profile_dir), &profile) {
            Ok(()) => {
                self.profiles.mark_ready(&profile.id, profile.snapshot_version + 1)?;
            }
            Err(e) => {
                self.profiles.mark_error(&profile.id)?;
                self.emit(env_id);
                return Err(e);
            }
        }
        self.emit(env_id);
        self.to_view(&self.profiles.find_by_env(env_id)?.expect("行已存在"))
    }

    /// 从指定来源目录固化文件层快照并迁移状态（gate 串行 + capturing→ready）。
    /// 来源可以是母本自身（传统捕获）或已停止实例的 profile 目录（实例即登录源）。
    /// 供 SessionService 调用；失败置 error 态（与显式捕获同语义，失败是准确状态）。
    pub async fn capture_files_from(
        &self,
        env_id: &str,
        source_dir: &Path,
    ) -> Result<LoginProfileView, AppError> {
        let env = self.envs.get(env_id)?;
        self.get_or_create(&env)?;
        let _gate = self.gate.lock().await;
        // 同 capture：拿到 gate 后重读最新行，防止旧 Ready 快照绕过并发捕获检查并把版本写回同值
        let profile = fresh_profile_under_lock(&self.profiles, env_id)?;

        // 母本上有遗留登录浏览器在写 → 文件层不可变约定，与 capture 一致拒做
        if self.orphan_pid(Path::new(&profile.profile_dir)).is_some() {
            return Err(AppError::conflict(
                "PROFILE_IN_USE",
                "遗留登录浏览器运行中（旧版本 launch 遗留），请先关闭该浏览器窗口",
            ));
        }

        // 来源预检（在 mark_capturing 之前，不改任何状态）：实例 profile 无白名单内容 → 拒做，
        // 不把空身份固化成 ready v+1（与 capture 同语义；已停止实例即使从未登录也有
        // Local State / Preferences / Cookies，plan 恒非空，不会误拒合法场景）
        ensure_source_has_content(source_dir)?;

        self.profiles.mark_capturing(&profile.id)?;
        self.emit(env_id);
        match self.consolidate_from(source_dir, &profile) {
            Ok(()) => {
                self.profiles.mark_ready(&profile.id, profile.snapshot_version + 1)?;
            }
            Err(e) => {
                self.profiles.mark_error(&profile.id)?;
                self.emit(env_id);
                return Err(e);
            }
        }
        self.emit(env_id);
        self.to_view(&self.profiles.find_by_env(env_id)?.expect("行已存在"))
    }

    /// 原地固化：母本目录 = 快照本体（简化决策）。
    /// 白名单文件从来源目录拷入同级临时目录 → 原子换名替换母本 → 删除旧目录。
    /// 效果：缓存等可再生内容出清（体积可控），失败可回滚不丢母本。
    /// 固化过程的 IO 失败统一映射 500 PROFILE_SNAPSHOT_FAILED（同一「固化失败」不出现
    /// INTERNAL_ERROR / PROFILE_SNAPSHOT_FAILED 两种码、两种退出码）。
    fn consolidate_from(&self, source: &Path, profile: &LoginProfile) -> Result<(), AppError> {
        let snapshot_failed = |step: &str, e: &dyn std::fmt::Display| {
            AppError::business(
                500,
                "PROFILE_SNAPSHOT_FAILED",
                format!("快照固化失败（{step}）: {e}"),
            )
        };
        let dir = Path::new(&profile.profile_dir);
        if !source.exists() {
            // 来源不存在（从未打开过浏览器）：固化即建空母本目录
            std::fs::create_dir_all(dir)?;
            return Ok(());
        }

        let plan = copier::build(source);
        let file_name = dir.file_name().expect("profile_dir 有文件名").to_string_lossy().to_string();
        let parent = dir.parent().expect("profile_dir 有父目录");
        let tmp = parent.join(format!(".{file_name}.capturing"));
        let old = parent.join(format!(".{file_name}.old"));
        // 换名区间崩溃残留处置（copier::resolve_stale_swap：old 是唯一母本时
        // 恢复回位，否则清除；此前开头无条件删 old 会把唯一母本删掉）
        if copier::resolve_stale_swap(dir)? {
            tracing::warn!("[profile] 发现上次固化中断残留，母本目录已恢复: {}", dir.display());
        }
        std::fs::create_dir_all(&tmp).map_err(|e| snapshot_failed("创建临时目录", &e))?;

        let bytes = copier::execute(&plan, source, &tmp)
            .map_err(|e| snapshot_failed("复制文件", &e))?;

        // 目标（母本）不存在（新环境首次从实例捕获）：无旧目录可归档，直接换名落位
        let archived = dir.exists();
        if archived {
            std::fs::rename(dir, &old)?;
        }
        if let Err(e) = std::fs::rename(&tmp, dir) {
            // 回滚：旧目录原位，母本维持 capture 前状态
            if archived {
                let _ = std::fs::rename(&old, dir);
            }
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(AppError::internal(format!("快照固化失败（已回滚）: {e}")));
        }
        let _ = std::fs::remove_dir_all(&old);
        tracing::info!(
            "快照固化完成: env={} {} 个文件 {} 字节（version → {}）",
            profile.environment_id,
            plan.len(),
            bytes,
            profile.snapshot_version + 1
        );
        Ok(())
    }

    // ---------- reset----------

    /// 清空母本回到 Not Configured。遗留浏览器运行中 → 409，不代杀。
    pub async fn reset(&self, env_id: &str) -> Result<LoginProfileView, AppError> {
        let env = self.envs.get(env_id)?;
        let profile = self.get_or_create(&env)?;
        let _gate = self.gate.lock().await;

        if self.orphan_pid(Path::new(&profile.profile_dir)).is_some() {
            return Err(AppError::conflict(
                "PROFILE_IN_USE",
                "遗留登录浏览器运行中（旧版本 launch 遗留），请先关闭该浏览器窗口",
            ));
        }

        let dir = Path::new(&profile.profile_dir);
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        std::fs::create_dir_all(dir)?;
        self.profiles.mark_reset(&profile.id)?;
        self.emit(env_id);
        tracing::info!("登录快照已重置: env={env_id}");
        self.to_view(&self.profiles.find_by_env(env_id)?.expect("行已存在"))
    }

    // ---------- clone----------

    /// 实例创建流程接入点：ready 时从母本选择性复制到实例 profile 目录。
    /// 返回 Ok(Some(profile_id)) = 已克隆（实例记录 login_profile_id）；Ok(None) = 空登录态。
    ///
    /// 降级而非报错：保证实例永远能创建。
    /// 遗留登录浏览器在写时不克隆——Chrome 正在写 Cookies 等 SQLite，
    /// 并发复制可能产出撕裂的登录库（比空登录态更糟，且用户无法排查）。
    pub fn clone_for_instance(&self, env_id: &str, ins_id: &str) -> Result<Option<String>, AppError> {
        // 有变更操作在跑（capture/reset）→ 母本目录不稳定，降级。
        // guard 必须持有到函数末尾：此前 `try_lock().is_err()` 的
        // 临时 guard 在语句结束即释放，后续长时间复制母本期间 gate 无保护——并发
        // promote 的 consolidate 会原子换名母本（dir→.old + tmp→dir），plan 中的
        // src 路径失效 → copy NotFound → create 500（「实例永远能创建」被破），
        // 或不失败但产出新旧混合的撕裂快照。clone 全同步不跨 await，guard 同步持有安全
        let _gate = match self.gate.try_lock() {
            Ok(g) => g,
            Err(_) => {
                tracing::info!("[clone] profile 操作进行中，实例 {ins_id} 以空登录态创建");
                return Ok(None);
            }
        };
        let Some(profile) = self.profiles.find_by_env(env_id)? else {
            return Ok(None); // 实例创建不触发惰性建行（仅 login-profile API/UI 触发）
        };
        if profile.status != LoginProfileStatus::Ready {
            return Ok(None);
        }
        if self.orphan_pid(Path::new(&profile.profile_dir)).is_some() {
            tracing::info!("[clone] 遗留登录浏览器运行中，实例 {ins_id} 以空登录态创建");
            return Ok(None);
        }

        let src = Path::new(&profile.profile_dir);
        let dest = self.paths.instance_profile(env_id, ins_id);
        std::fs::create_dir_all(&dest)?;
        let plan = copier::build(src);
        // 复制中途失败（磁盘满/权限/母本被并发换名）必须自清 dest：残留的半份
        // Cookies/Local State 是含登录态的孤儿目录（create 的回滚只挂端口预检失败
        // 与 insert 失败两分支，clone 的 Err 经 ? 直接上抛，覆盖不到这里）。
        // dest 是新 UUID 目录无并发共享，删除安全
        let bytes = match copier::execute(&plan, src, &dest) {
            Ok(b) => b,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dest);
                return Err(e);
            }
        };
        tracing::info!(
            "[clone] 快照 v{} 已克隆至实例 {ins_id}: {} 个文件 {} 字节",
            profile.snapshot_version,
            plan.len(),
            bytes
        );
        Ok(Some(profile.id))
    }

    // ---------- 环境级联删除----------

    /// 环境删除时联动：遗留登录浏览器运行中 → 409（与"运行中实例先停止"同语义）；
    /// 否则清理母本目录 + 删行。
    pub fn delete_for_env(&self, env_id: &str) -> Result<(), AppError> {
        let Some(profile) = self.profiles.find_by_env(env_id)? else {
            return Ok(());
        };
        // guard 必须活到函数末尾：此前 try_lock().is_err() 的临时 guard 在条件求值后
        // 即释放，后续 orphan 探测 / remove_dir_all / delete_by_env 全程无互斥——并发
        // capture/promote 会在母本换名或复制中途被删目录打断
        let _gate = try_acquire_gate(&self.gate)?;
        if self.orphan_pid(Path::new(&profile.profile_dir)).is_some() {
            return Err(AppError::conflict(
                "PROFILE_IN_USE",
                "遗留登录浏览器运行中（旧版本 launch 遗留），请先关闭该浏览器窗口",
            ));
        }
        let dir = Path::new(&profile.profile_dir);
        if let Err(e) = std::fs::remove_dir_all(dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("清理登录 profile 目录失败（继续删行）: {} - {e}", profile.profile_dir);
            }
        }
        self.profiles.delete_by_env(env_id)?;
        Ok(())
    }

    // ---------- 内部 ----------

    fn get_or_create(&self, env: &Environment) -> Result<LoginProfile, AppError> {
        self.profiles.get_or_create(
            &env.id,
            &format!("{} Login", env.name),
            &self.paths.login_profile_dir(&env.id).to_string_lossy(),
        )
    }

    /// 遗留登录浏览器探活（旧版本 launch 子系统升级前遗留的孤儿进程）：
    /// ps 按母本目录扫主进程 pid。无内存态、无收养、无 watcher——
    /// 只做数据安全判定（活目录不 consolidate/不克隆），不做生命周期管理。
    fn orphan_pid(&self, dir: &Path) -> Option<u32> {
        platform::scan_pid_by_profile(dir)
    }

    fn emit(&self, env_id: &str) {
        if let Err(e) = self
            .app
            .emit("login-profile-changed", serde_json::json!({ "environmentId": env_id }))
        {
            tracing::error!("发送事件 login-profile-changed 失败: {e}");
        }
    }
}

/// 锁内重读母本最新行并做 Capturing 冲突检查。锁外读到的行可能被并发捕获置
/// capturing 或推进版本号；所有状态判断、consolidate 与版本 +1 必须以锁内最新行为准，
/// 否则并发第二次捕获会用旧 Ready 绕过 409 并把版本写回同值（丢一代）。
fn fresh_profile_under_lock(
    profiles: &LoginProfileRepository,
    env_id: &str,
) -> Result<LoginProfile, AppError> {
    let profile = profiles
        .find_by_env(env_id)?
        .ok_or_else(|| AppError::internal(format!("登录 profile 行不存在: {env_id}")))?;
    if profile.status == LoginProfileStatus::Capturing {
        return Err(AppError::conflict("PROFILE_IN_USE", "快照捕获已在进行中"));
    }
    Ok(profile)
}

/// 固化来源预检（纯函数，不改任何状态）：来源目录不存在或白名单清单为空 → 409
/// SESSION_CAPTURE_FAILED。入口：传统 capture（母本自身）与 capture_files_from（实例目录）
/// 均在 mark_capturing 之前调用。
///
/// 为什么必须拒空：0.3.0 删母本 launch 后，对空母本 capture 只是「空 → 空」自我复制 +
/// mark_ready(v+1)，得到 ready v1 的**空身份**；`has_effective_snapshot` 随即为真，first-login
/// 的判空直接 return，自动捕获从此永不触发（只能 reset）。
/// 已停止实例即使从未登录也有 Local State / Preferences / Network/Cookies，plan 恒非空，不会误拒。
fn ensure_source_has_content(source: &Path) -> Result<(), AppError> {
    if source.exists() && !copier::build(source).is_empty() {
        return Ok(());
    }
    Err(AppError::conflict(
        "SESSION_CAPTURE_FAILED",
        "来源无登录数据：母本为空，请在实例里登录后停止实例自动保存，或 capture --from <ins>",
    ))
}

/// 同步变更操作用的非阻塞闸门获取：guard 由调用方绑到函数末尾。返回 Err 时
/// 表示 capture/reset/promote 正在操作母本目录，调用方应立即返回 409 PROFILE_IN_USE。
fn try_acquire_gate(
    gate: &tokio::sync::Mutex<()>,
) -> Result<tokio::sync::MutexGuard<'_, ()>, AppError> {
    match gate.try_lock() {
        Ok(guard) => Ok(guard),
        Err(_) => Err(AppError::conflict(
            "PROFILE_IN_USE",
            "登录 profile 操作进行中，稍后重试",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 来源预检：不存在 / 空目录 → 409 SESSION_CAPTURE_FAILED；只有非白名单文件也算空；
    /// 有白名单内容才通过（已停止实例的最低形态：Local State + Network/Cookies）
    #[test]
    fn ensure_source_has_content_rejects_empty_and_accepts_real_profile() {
        let root = std::env::temp_dir().join(format!("cem-profile-src-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        // 不存在
        let missing = root.join("missing");
        let err = ensure_source_has_content(&missing).unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(err.code(), "SESSION_CAPTURE_FAILED");

        // 空目录 / 只有非白名单文件
        let empty = root.join("empty");
        std::fs::create_dir_all(empty.join("Default/Cache")).unwrap();
        std::fs::write(empty.join("Default/Cache/data_1"), b"x").unwrap();
        std::fs::write(empty.join("Default/History"), b"x").unwrap();
        let err = ensure_source_has_content(&empty).unwrap_err();
        assert_eq!(err.code(), "SESSION_CAPTURE_FAILED", "只有黑名单/非白名单文件 = 无登录数据");

        // 已停止实例的最低形态（从未登录 Chrome 也会写）
        let real = root.join("real");
        std::fs::create_dir_all(real.join("Default/Network")).unwrap();
        std::fs::write(real.join("Local State"), b"{}").unwrap();
        std::fs::write(real.join("Default/Network/Cookies"), b"sqlite").unwrap();
        ensure_source_has_content(&real).unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 闸门互斥回归：gate 被持有时 delete_for_env 的 try_lock 路径返回 409
    /// PROFILE_IN_USE；获取到的 guard 存活期间再次 try_lock 必然失败（证明 guard
    /// 不是条件求值后立即释放的临时值），释放后恢复可获取。
    #[test]
    fn gate_guard_stays_held_and_conflicts_when_busy() {
        let gate = tokio::sync::Mutex::new(());
        {
            let _held = gate.try_lock().unwrap();
            let err = try_acquire_gate(&gate).unwrap_err();
            assert_eq!(err.status(), 409);
            assert_eq!(err.code(), "PROFILE_IN_USE");
        }
        // 获取 guard 后必须持续持有到作用域结束
        {
            let _guard = try_acquire_gate(&gate).unwrap();
            assert!(gate.try_lock().is_err(), "guard 存活期间 gate 保持互斥");
        }
        assert!(try_acquire_gate(&gate).is_ok(), "释放后可再次获取");
    }

    /// 源码守卫：capture / capture_files_from 必须在拿到 gate 之后按 env 重读最新行，
    /// 不能拿锁外读到的旧快照判断 Capturing 或作为版本号基线（并发第二次捕获会用
    /// 旧 Ready 绕过检查并把版本号写回同值）。
    #[test]
    fn capture_refreshes_profile_after_gate() {
        let src = include_str!("profile_service.rs");
        for (fn_name, next_fn) in [
            ("pub async fn capture(", "pub async fn capture_files_from("),
            ("pub async fn capture_files_from(", "fn consolidate_from("),
        ] {
            let start = src.find(fn_name).unwrap_or_else(|| panic!("{fn_name} 存在"));
            let end = src.find(next_fn).unwrap();
            let body = &src[start..end];
            let gate = body
                .find("let _gate = self.gate.lock().await;")
                .unwrap_or_else(|| panic!("{fn_name}: 必须先拿 gate"));
            let fresh = body
                .find("fresh_profile_under_lock(&self.profiles, env_id)")
                .unwrap_or_else(|| panic!("{fn_name}: 锁内必须按 env 重读最新行"));
            let capturing = body.find("mark_capturing").unwrap();
            let mark_ready = body.find("mark_ready").unwrap();
            assert!(gate < fresh, "{fn_name}: 重读在拿 gate 之后");
            assert!(fresh < capturing, "{fn_name}: 重读先于 mark_capturing");
            assert!(fresh < mark_ready, "{fn_name}: 版本基线来自锁内最新行");
            assert!(
                !body.contains("let profile = self.get_or_create(&env)?;"),
                "{fn_name}: 锁外旧快照不得作为后续状态/版本依据"
            );
        }
    }

    fn profile_repo_fixture() -> (LoginProfileRepository, EnvironmentRepository, String) {
        use crate::domain::environment::Environment;
        use crate::infrastructure::db::client;
        use crate::infrastructure::db::schema;
        use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;

        let dir = std::env::temp_dir().join(format!("cem-profile-svc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = client::init_pool(&dir.join("test.db")).unwrap();
        schema::init_schema(&pool).unwrap();
        let envs = EnvironmentRepository::new(pool.clone());
        let profiles = LoginProfileRepository::new(pool);
        let env = Environment {
            id: "env_a".into(),
            name: "qa".into(),
            hosts_source_type: Default::default(),
            hosts_local_text: None,
            hosts_source_url: None,
            icon: None,
            startup_args: None,
            keep_alive: false,
            session_capture: Default::default(),
            color: None,
            created_at: 0,
            updated_at: 0,
        };
        envs.insert(&env).unwrap();
        profiles
            .get_or_create(&env.id, "qa Login", &dir.join("profile").to_string_lossy())
            .unwrap();
        (profiles, envs, env.id)
    }

    /// 锁内最新行已 Capturing → 第二次捕获必须 409 PROFILE_IN_USE，且不改状态/版本
    #[test]
    fn fresh_profile_under_lock_rejects_concurrent_capturing_without_touching_state() {
        let (profiles, _envs, env_id) = profile_repo_fixture();
        let row = profiles.find_by_env(&env_id).unwrap().unwrap();
        profiles.mark_ready(&row.id, 2).unwrap();
        profiles.mark_capturing(&row.id).unwrap();

        let err = fresh_profile_under_lock(&profiles, &env_id).unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(err.code(), "PROFILE_IN_USE");
        let after = profiles.find_by_env(&env_id).unwrap().unwrap();
        assert_eq!(after.status, LoginProfileStatus::Capturing, "并发捕获状态不被旧快照覆盖");
        assert_eq!(after.snapshot_version, 2, "版本号保持不变");
    }

    /// 版本基线取自锁内最新行：并发已推进到 v5 时下一次 ready 必须 +1 → v6
    #[test]
    fn fresh_profile_under_lock_uses_latest_version_as_baseline() {
        let (profiles, _envs, env_id) = profile_repo_fixture();
        let row = profiles.find_by_env(&env_id).unwrap().unwrap();
        profiles.mark_ready(&row.id, 5).unwrap();
        let fresh = fresh_profile_under_lock(&profiles, &env_id).unwrap();
        assert_eq!(fresh.snapshot_version, 5, "读到锁内最新版本号而非锁外旧值");
        profiles.mark_ready(&fresh.id, fresh.snapshot_version + 1).unwrap();
        let after = profiles.find_by_env(&env_id).unwrap().unwrap();
        assert_eq!(after.status, LoginProfileStatus::Ready);
        assert_eq!(after.snapshot_version, 6, "版本号落在最新值 +1");
    }

    /// 源码守卫：delete_for_env 必须把 guard 绑定到函数作用域（而非只判 is_err）
    #[test]
    fn delete_for_env_binds_gate_guard_to_scope() {
        let src = include_str!("profile_service.rs");
        let s = src.find("pub fn delete_for_env(").unwrap();
        let body = &src[s..];
        let e = body.find("// ---------- 内部 ----------").expect("delete_for_env 函数边界");
        let body = &body[..e];
        let gate = body.find("let _gate = try_acquire_gate(&self.gate)?;").expect("guard 必须绑定变量");
        assert!(
            !body.contains("if self.gate.try_lock().is_err()"),
            "不得再用条件求值即 drop 的临时 guard"
        );
        assert!(gate < body.find("self.profiles.delete_by_env").unwrap(), "guard 覆盖到函数末尾删行");
    }
}
