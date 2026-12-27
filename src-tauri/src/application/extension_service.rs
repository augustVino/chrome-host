//! Extension 服务：一级扩展资源的注册/启停/移除 + 运行时解析。
//!
//! 分层职责：
//! - 注册校验（manifest 可读）在此；仓储只做 CRUD
//! - `sync_system_extensions`：内置扩展目录自动发现（resources/extensions 即真相源，
//!   新增扩展无需改代码）+ prune 已移除目录的注册行
//! - `resolve_for_runtime` 是实例启动加载扩展的唯一入口，加载方式由目录内
//!   chrome-host.json 声明：static（缺省）直引源目录；materialize 统一哑管道
//!   （模板原样拷贝 + 写 config.js，配置组装见 assemble_config）；
//!   User 扩展恒为 Direct Mode（用户改代码，新实例即加载最新）
//! - 安全铁律：实例加载的扩展路径只能来自注册表，REST 不提供按任意路径加载

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::domain::environment::Environment;
use crate::domain::extension::{Extension, ExtensionStatus, ExtensionType};
use crate::domain::instance::Instance;
use crate::error::AppError;
use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;
use crate::infrastructure::db::repositories::extension_config_repository::{
    ExtensionConfigRepository, GLOBAL_ENV_ID,
};
use crate::infrastructure::db::repositories::extension_repository::ExtensionRepository;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;
use crate::infrastructure::extension;

use super::settings_service::SettingsService;

/// 扩展配置体大小上限（防滥用；扩展运行时配置实际场景几 KB 足够）。
/// 三处共用：service 校验、api handler 判长、路由级 DefaultBodyLimit（上限 + 1，
/// 让「恰好超限」的 body 进 handler 拿到统一 400 而非 axum 413 纯文本）
pub const CONFIG_MAX_BYTES: usize = 64 * 1024;

/// 配置体超限的错误：api handler 与 service 校验同码同文案，改一处即全改
pub fn config_too_large_error() -> AppError {
    AppError::business(
        400,
        "EXTENSION_CONFIG_INVALID",
        format!("配置体超过 {}KB 上限", CONFIG_MAX_BYTES / 1024),
    )
}

/// 运行时解析出的单个扩展：注册表 id（供 Chrome id 映射/差集卸载）+ 实际加载目录
/// （System 物化产物目录或 User 源目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeExtension {
    pub registry_id: String,
    pub path: PathBuf,
}

pub struct ExtensionService {
    repo: Arc<ExtensionRepository>,
    /// config 写入时的 envId 存在性校验（防拼写错误静默落库永不生效）
    envs: Arc<EnvironmentRepository>,
    /// 扩展删除时清理实例 extension_ids 引用（保持引用一致）
    instances: Arc<InstanceRepository>,
    config_repo: Arc<ExtensionConfigRepository>,
    settings: Arc<SettingsService>,
    /// app_data 根（generated-extensions 输出位置）
    data_root: PathBuf,
    /// resources 根（内置扩展目录所在）
    resource_root: PathBuf,
}

/// 纯函数：实例生效扩展过滤（便于单测）。
/// 规则：
/// - System 扩展恒生效（锁定语义不变，不受实例选择/库级 enabled 影响）；
/// - User 扩展：selection=None（未配置）时仅 enabled=true 的生效；
///   Some(list) 时仅列入的生效（不受库级 enabled 约束）；
///   未知/重复 id 自然忽略（按注册表顺序输出，不产生重复）。
pub fn select_runtime_extensions<'a>(
    extensions: &'a [Extension],
    selection: Option<&[String]>,
) -> Vec<&'a Extension> {
    let selected: Option<HashSet<&str>> = selection
        .map(|ids| ids.iter().map(|id| id.as_str()).collect());
    extensions
        .iter()
        .filter(|ext| match ext.extension_type {
            ExtensionType::System => true,
            ExtensionType::User => match &selected {
                Some(set) => set.contains(ext.id.as_str()),
                None => ext.enabled,
            },
        })
        .collect()
}

impl ExtensionService {
    pub fn new(
        repo: Arc<ExtensionRepository>,
        envs: Arc<EnvironmentRepository>,
        instances: Arc<InstanceRepository>,
        config_repo: Arc<ExtensionConfigRepository>,
        settings: Arc<SettingsService>,
        data_root: PathBuf,
        resource_root: PathBuf,
    ) -> Self {
        ExtensionService {
            repo,
            envs,
            instances,
            config_repo,
            settings,
            data_root,
            resource_root,
        }
    }

    /// 启动同步（自动发现 + prune，幂等）：扫描 `resources/extensions/*/manifest.json`
    /// 全部注册为 system 扩展；DB 中 source_path 已不在扫描结果内的 system 行删除
    /// （版本升级移除了内置目录）。生产只认编译期源清单 [`extension::BUILTIN_EXTENSION_DIRS`]，
    /// resources 拷贝产物里清单外的陈旧目录（幽灵）被直接无视。
    /// - 同源目录已注册（无论 system/user）→ 跳过，防重复插入/双重加载
    /// - 个别目录 manifest 损坏 → 告警跳过注册（行保留，读取时惰性标 invalid），不阻断启动
    /// - 资源根目录缺失 → Err（打包破损，快速失败）
    pub fn sync_system_extensions(&self) -> Result<(), AppError> {
        self.sync_system_extensions_with(extension::BUILTIN_EXTENSION_DIRS)
    }

    /// 清单可注入版（测试用自定义目录集；生产恒为编译期 BUILTIN_EXTENSION_DIRS）
    pub fn sync_system_extensions_with(&self, allowed: &[&str]) -> Result<(), AppError> {
        let bundled_root = self.resource_root.join(extension::BUNDLED_EXTENSIONS_DIR);
        let entries = std::fs::read_dir(&bundled_root).map_err(|e| {
            AppError::internal(format!(
                "内置扩展资源目录不可读（打包缺失？）: {} - {e}",
                bundled_root.display()
            ))
        })?;

        // 有效内置目录 = extensions/ 下含 manifest.json 的一级子目录（排序保证注册顺序稳定）；
        // 再按清单过滤——清单外目录即使残留（拷贝只增不删）也不注册不保留
        let mut dirs: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let dir_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !path.is_dir()
                || !path.join("manifest.json").is_file()
                || !allowed.contains(&dir_name.as_str())
            {
                continue;
            }
            dirs.push(path);
        }
        dirs.sort();
        let valid_sources: HashSet<String> =
            dirs.iter().map(|d| d.to_string_lossy().to_string()).collect();

        let existing: HashSet<String> =
            self.repo.list()?.into_iter().map(|e| e.source_path).collect();
        for dir in &dirs {
            let source = dir.to_string_lossy().to_string();
            if existing.contains(&source) {
                continue;
            }
            match extension::read_manifest(dir) {
                Ok(manifest) => {
                    let now = chrono::Utc::now().timestamp_millis();
                    self.repo.insert(&Extension {
                        id: format!("ext_{}", uuid::Uuid::new_v4()),
                        name: manifest.name.clone(),
                        description: manifest.description,
                        version: manifest.version,
                        manifest_version: manifest.manifest_version,
                        extension_type: ExtensionType::System,
                        source_path: source,
                        enabled: true,
                        status: ExtensionStatus::Ready,
                        configurable: false,
                        config_docs_url: None,
                        created_at: now,
                        updated_at: now,
                    })?;
                    tracing::info!("内置扩展已注册: {} ({})", manifest.name, dir.display());
                }
                Err(e) => {
                    tracing::warn!("内置扩展 {} manifest 不可读，跳过注册: {e}", dir.display());
                }
            }
        }

        // prune：只删 system 行（user 行绝不触碰）；目录仍在（哪怕 manifest 暂时损坏）的行保留
        for row in self.repo.list()? {
            if row.extension_type == ExtensionType::System
                && !valid_sources.contains(&row.source_path)
            {
                tracing::info!(
                    "[extensions] 内置扩展目录已移除，清理注册行: {} ({})",
                    row.name,
                    row.source_path
                );
                self.repo.delete(&row.id)?;
            }
        }
        Ok(())
    }

    /// 注册用户扩展：读取 manifest 提取元数据（Direct Mode，只存路径引用）。
    /// 校验（任一失败 → 4xx，不产生半注册状态）：
    /// - 须为绝对路径（服务端进程 cwd 与调用方不同，相对路径无法解析）→ 400
    /// - 内置目录（resources/extensions 下）由 sync 自动注册，无需手动注册 → 400
    /// - 同一目录（规范化后）已有注册行（无论 enabled/disabled）→ 409
    ///   `EXTENSION_ALREADY_EXISTS`（message 携带既有 id；CLI 按后缀映射 exit 4）
    /// 存在目录落库前 canonicalize（消解 `..`/符号链接变体，与 CLI add 对齐），
    /// 从源头避免同一目录多种写法形成多行
    pub fn register(&self, path: &str) -> Result<Extension, AppError> {
        let dir = PathBuf::from(path);
        if !dir.is_absolute() {
            return Err(AppError::invalid_request(format!(
                "扩展目录须为绝对路径（服务端进程 cwd 与调用方不同，相对路径无法解析）: {path}"
            )));
        }
        // 目录不存在 → read_manifest 的既有 400（文案点名路径）
        let manifest = extension::read_manifest(&dir)?;
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if self.is_bundled_dir(&canonical) {
            return Err(AppError::invalid_request(format!(
                "内置扩展无需注册（应用启动时自动发现并注册）: {}",
                canonical.display()
            )));
        }
        if let Some(existing) = self.find_registered_by_path(&canonical)? {
            return Err(AppError::conflict(
                "EXTENSION_ALREADY_EXISTS",
                format!(
                    "扩展目录已注册: {}（{}）",
                    existing.id, existing.source_path
                ),
            ));
        }
        let source_path = canonical.to_string_lossy().to_string();
        let now = chrono::Utc::now().timestamp_millis();
        let ext = Extension {
            id: format!("ext_{}", uuid::Uuid::new_v4()),
            name: manifest.name,
            description: manifest.description,
            version: manifest.version,
            manifest_version: manifest.manifest_version,
            extension_type: ExtensionType::User,
            source_path,
            enabled: true,
            status: ExtensionStatus::Ready,
            configurable: false,
            config_docs_url: None,
            created_at: now,
            updated_at: now,
        };
        // 并发同路径 register 的竞态窗口：查-插非原子，唯一索引兜底——
        // 冲突时改抛 409 EXTENSION_ALREADY_EXISTS（重新查行填充文案，与上方预检同形），
        // 不让唯一索引错误走 AppError::Db → 500
        if let Err(e) = self.repo.insert(&ext) {
            if is_source_path_unique_violation(&e) {
                let existing = self
                    .find_registered_by_path(&canonical)?
                    .ok_or_else(|| AppError::internal("唯一索引冲突但查不到已注册行（异常状态）"))?;
                return Err(AppError::conflict(
                    "EXTENSION_ALREADY_EXISTS",
                    format!(
                        "扩展目录已注册: {}（{}）",
                        existing.id, existing.source_path
                    ),
                ));
            }
            return Err(e);
        }
        tracing::info!("扩展已注册: {} → {}", ext.name, ext.source_path);
        Ok(self.with_fresh_status(ext))
    }

    /// 路径是否位于内置扩展目录（`<resource_root>/extensions/`）下。
    /// 两侧都 canonicalize：dev 模式 resource_root 可能经 `target/debug` 符号链接或
    /// 含 `..` 形态，与用户传入的规范路径直接做前缀比较会漏判
    fn is_bundled_dir(&self, canonical: &Path) -> bool {
        let bundled_root = self.resource_root.join(extension::BUNDLED_EXTENSIONS_DIR);
        let bundled_root = bundled_root.canonicalize().unwrap_or(bundled_root);
        canonical.starts_with(&bundled_root)
    }

    /// 注册表内是否已有同一目录（规范化后）的行。已落库的旧行可能是相对/带 `..`
    /// 的原串（canonicalize 前的历史数据）：目录仍存在则 canonicalize 比对，
    /// 否则回退原串比较
    fn find_registered_by_path(&self, canonical: &Path) -> Result<Option<Extension>, AppError> {
        for row in self.repo.list()? {
            let registered = Path::new(&row.source_path);
            let registered = registered.canonicalize().unwrap_or_else(|_| registered.to_path_buf());
            if registered == canonical {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    pub fn list(&self) -> Result<Vec<Extension>, AppError> {
        Ok(self
            .repo
            .list()?
            .into_iter()
            .map(|ext| self.with_fresh_status(ext))
            .collect())
    }

    pub fn get(&self, id: &str) -> Result<Extension, AppError> {
        Ok(self.with_fresh_status(self.repo.get(id)?))
    }

    /// 设置用户扩展库级默认启用/禁用（仅作用于未按实例配置的实例与新建实例，
    /// 实例显式选择列入即生效）。System 扩展锁定：不可启停。
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<Extension, AppError> {
        let ext = self.repo.get(id)?;
        if ext.extension_type == ExtensionType::System {
            return Err(AppError::business(403, "EXTENSION_SYSTEM_LOCKED", "系统扩展不可禁用"));
        }
        self.repo.set_enabled(id, enabled)?;
        Ok(self.with_fresh_status(self.repo.get(id)?))
    }

    /// 移除注册项。System 锁定；绝不删除用户源文件（Direct Mode 只删引用）。
    /// 同时清理各实例 extension_ids 中的该 id 引用（幂等，保持引用一致避免悬空 id）。
    pub fn delete(&self, id: &str) -> Result<(), AppError> {
        let ext = self.repo.get(id)?;
        if ext.extension_type == ExtensionType::System {
            return Err(AppError::business(403, "EXTENSION_SYSTEM_LOCKED", "系统扩展不可移除"));
        }
        // 先清理实例引用再删注册行：任一步失败都由调用方感知，不产生「已删除但实例仍引用」的静默脏态
        let cleaned = self.instances.remove_extension_reference(id)?;
        self.repo.delete(id)?;
        tracing::info!(
            "扩展注册项已移除（源文件保留）: {}（清理 {cleaned} 个实例引用）",
            ext.source_path
        );
        Ok(())
    }

    /// 校验并规范化实例扩展选择（去重保序）。未知 id → 400 INVALID_REQUEST
    /// 并在 message 列出全部缺失 id；system 扩展 id 允许传入（解析时始终生效）。
    pub fn validate_selection(&self, extension_ids: &[String]) -> Result<Vec<String>, AppError> {
        let rows = self.repo.list()?;
        let known: HashSet<&str> = rows.iter().map(|e| e.id.as_str()).collect();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut normalized = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        let mut missing_seen: HashSet<&str> = HashSet::new();
        for id in extension_ids {
            if !known.contains(id.as_str()) {
                if missing_seen.insert(id.as_str()) {
                    missing.push(id.clone());
                }
                continue;
            }
            if seen.insert(id.as_str()) {
                normalized.push(id.clone());
            }
        }
        if !missing.is_empty() {
            return Err(AppError::invalid_request(format!(
                "未知扩展 id: {}",
                missing.join(", ")
            )));
        }
        Ok(normalized)
    }

    /// 实例启动时解析加载列表。
    /// `selection`：实例级扩展选择（None = 未配置沿用库默认启用 enabled 用户扩展；
    /// Some(list) = 仅列入的用户扩展，不受库级 enabled 约束；system 扩展恒加载锁定语义不变）。
    /// `chrome_index`：实例在环境内的序号（1 起，与 UI 命名一致，由持有 instances 仓储的
    /// 调用方计算——服务间不互相依赖仓储）；`configs`：extension_id → 生效配置 JSON
    /// （调用方查 extension_configs 表装配，读失败按空 map 不阻断启动）。
    /// 加载方式按目录元数据分派：static（缺省）直引；materialize 统一走
    /// config.js 哑管道（物化器无 per-consumer 分支，配置组装的少量分派见
    /// [`Self::assemble_config`]）。返回 `{registry_id, path}` 列表，调用方决定加载方式
    /// （经 CDP Extensions.loadUnpacked 逐个加载）；个别扩展失败不阻断启动（仅告警跳过）。
    pub fn resolve_for_runtime(
        &self,
        env: &Environment,
        ins: &Instance,
        selection: Option<&[String]>,
        chrome_index: usize,
        configs: &HashMap<String, String>,
    ) -> Vec<RuntimeExtension> {
        let mut paths = Vec::new();
        let rows = match self.repo.list() {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("扩展列表读取失败（跳过全部扩展加载）: {e}");
                return paths;
            }
        };

        for row in select_runtime_extensions(&rows, selection) {
            let dir = PathBuf::from(&row.source_path);
            // 元数据仅对内置（system）扩展生效；user 扩展恒为 Direct Mode
            let meta = if row.extension_type == ExtensionType::System {
                match extension::read_bundle_meta(&dir) {
                    Ok(meta) => meta,
                    Err(e) => {
                        tracing::warn!("扩展 {} 元数据不可读（跳过）: {e}", row.name);
                        continue;
                    }
                }
            } else {
                Default::default()
            };
            match meta.mode {
                extension::ExtensionLoadMode::Static => match extension::read_manifest(&dir) {
                    Ok(_) => paths.push(RuntimeExtension {
                        registry_id: row.id.clone(),
                        path: dir,
                    }),
                    Err(e) => tracing::warn!("扩展 {} 不可加载（跳过）: {e}", row.name),
                },
                extension::ExtensionLoadMode::Materialize => {
                    let leaf = dir
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let out =
                        crate::infrastructure::paths::generated_extensions_dir(&self.data_root, &ins.id)
                            .join(&leaf);
                    let config_file = meta.config_file.as_deref().unwrap_or(extension::DEFAULT_CONFIG_FILE);
                    let result = self
                        .assemble_config(&leaf, &row.id, env, ins, chrome_index, configs)
                        .and_then(|config| {
                            extension::materialize_with_config(&dir, &out, config_file, &config)
                        });
                    match result {
                        Ok(path) => paths.push(RuntimeExtension {
                            registry_id: row.id.clone(),
                            path,
                        }),
                        Err(e) => tracing::warn!("扩展 {} 物化失败（跳过）: {e}", row.name),
                    }
                }
            }
        }
        paths
    }

    /// 物化管道唯一的 per-consumer 分派（配置组装；物化器本身是哑管道）：
    /// - environment-label：文本 = `<环境名> · Chrome #N`，位置来自全局设置，
    ///   颜色 = 实例有效身份色 key（g1..g8：实例覆盖 > 环境色 > 环境 id 哈希，
    ///   与环境主题色/头像/系统色标同源）；`titlePrefix` = `[<环境名> #N] `
    ///   （标签页标题前缀——标签栏/窗口菜单/Mission Control/Dock 窗口列表里直接
    ///   看到环境名，多实例并行时按颜色分不出来时的窗口级区分）
    ///   （未声明 configFile → 不读配置表，也不可经 config API 写入）
    /// - 其他声明了 configFile 的物化扩展：表内原始配置原样透传
    ///   （net-rules 已退役：曾在此把表配置编译为 DNR 规则）
    fn assemble_config(
        &self,
        leaf: &str,
        extension_id: &str,
        env: &Environment,
        ins: &Instance,
        chrome_index: usize,
        configs: &HashMap<String, String>,
    ) -> Result<serde_json::Value, AppError> {
        match leaf {
            "environment-label" => {
                let settings = self.settings.get()?;
                let color_index = crate::domain::env_color::effective_index(
                    &env.id,
                    env.color.as_deref(),
                    ins.color.as_deref(),
                );
                Ok(serde_json::json!({
                    "text": format!("{} · Chrome #{}", env.name, chrome_index),
                    "titlePrefix": format!("[{} #{}] ", env.name, chrome_index),
                    "position": settings.env_label_position,
                    "color": format!("g{color_index}"),
                }))
            }
            other => {
                let config = configs
                    .get(extension_id)
                    .map(|s| serde_json::from_str::<serde_json::Value>(s))
                    .transpose()
                    .map_err(|e| {
                        AppError::business(
                            400,
                            "EXTENSION_CONFIG_INVALID",
                            format!("扩展 {other} 配置非法 JSON: {e}"),
                        )
                    })?
                    .unwrap_or_else(|| serde_json::json!({}));
                Ok(config)
            }
        }
    }

    /// 读取扩展运行时配置（environmentId 缺省 = 全局默认行；未配置 → null）。
    /// 未知 environmentId → 404（与 set_config 同款：拼写错误立即暴露，而不是返回
    /// `config: null` 让调用方误以为「该环境未配置」）
    pub fn get_config(
        &self,
        extension_id: &str,
        environment_id: Option<&str>,
    ) -> Result<serde_json::Value, AppError> {
        let env_key = self.config_scope(extension_id, environment_id)?;
        if let Some(env) = environment_id {
            self.envs.get(env)?;
        }
        let config = self
            .config_repo
            .get(&env_key, extension_id)?
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        Ok(serde_json::json!({
            "environmentId": environment_id,
            "config": config,
        }))
    }

    /// 写入扩展运行时配置（整体覆盖；environmentId 缺省 = 全局默认行）。
    /// 校验：仅声明了 configFile 的 system 物化扩展可配置；体 ≤64KB；合法 JSON 对象。
    /// 对新启动实例生效。
    pub fn set_config(
        &self,
        extension_id: &str,
        environment_id: Option<&str>,
        body: &str,
    ) -> Result<(), AppError> {
        let env_key = self.config_scope(extension_id, environment_id)?;
        if let Some(env) = environment_id {
            self.envs.get(env)?; // 拼写错误立即 404，不静默落库永不生效
        }
        if body.len() > CONFIG_MAX_BYTES {
            return Err(config_too_large_error());
        }
        let config: serde_json::Value = serde_json::from_str(body).map_err(|e| {
            AppError::business(400, "EXTENSION_CONFIG_INVALID", format!("配置非合法 JSON: {e}"))
        })?;
        if !config.is_object() {
            return Err(AppError::business(
                400,
                "EXTENSION_CONFIG_INVALID",
                "配置必须是 JSON 对象",
            ));
        }
        self.config_repo.put(&env_key, extension_id, &config.to_string())?;
        tracing::info!(
            "扩展配置已更新: {extension_id} scope={}",
            environment_id.unwrap_or("<global>")
        );
        Ok(())
    }

    /// config 读写前置：扩展存在 + 可配置（system + materialize + 声明 configFile）。
    /// 返回落库的 env key（全局行哨兵或真实 env id）
    fn config_scope(
        &self,
        extension_id: &str,
        environment_id: Option<&str>,
    ) -> Result<String, AppError> {
        let ext = self.repo.get(extension_id)?;
        if !self.is_configurable(&ext) {
            return Err(AppError::business(
                400,
                "EXTENSION_CONFIG_INVALID",
                format!("扩展 {} 不支持运行时配置（仅声明 configFile 的内置物化扩展可配置）", ext.name),
            ));
        }
        Ok(environment_id.unwrap_or(GLOBAL_ENV_ID).to_string())
    }

    fn is_configurable(&self, ext: &Extension) -> bool {
        ext.extension_type == ExtensionType::System
            && extension::read_bundle_meta(Path::new(&ext.source_path))
                .map(|m| {
                    m.mode == extension::ExtensionLoadMode::Materialize && m.config_file.is_some()
                })
                .unwrap_or(false)
    }

    /// 状态惰性刷新：目录没了 → missing；manifest 坏了 → invalid；否则保持 ready；
    /// configurable/configDocsUrl 同步按目录元数据重算（仅 system 扩展有资格）
    fn with_fresh_status(&self, mut ext: Extension) -> Extension {
        let dir = PathBuf::from(&ext.source_path);
        ext.status = if !dir.is_dir() {
            ExtensionStatus::Missing
        } else if extension::read_manifest(&dir).is_err() {
            ExtensionStatus::Invalid
        } else {
            ExtensionStatus::Ready
        };
        let meta_ok = ext.extension_type == ExtensionType::System
            && extension::read_bundle_meta(&dir)
                .map(|m| m.mode == extension::ExtensionLoadMode::Materialize && m.config_file.is_some())
                .unwrap_or(false);
        ext.configurable = meta_ok;
        ext.config_docs_url = if meta_ok {
            extension::read_bundle_meta(&dir).ok().and_then(|m| m.config_docs_url)
        } else {
            None
        };
        ext
    }
}

/// UNIQUE 约束冲突判定：查-插非原子，双请求同目录并发时
/// 双双查空、第二个撞 idx_extensions_source_path 唯一索引（此前 AppError::Db →
/// 500 INTERNAL_ERROR 破坏错误码契约，CLI 按 code 映射 exit 4 失效）。extensions
/// 表的唯一索引只有 source_path（id 为新 uuid 不会撞），ConstraintViolation 即它
fn is_source_path_unique_violation(e: &AppError) -> bool {
    matches!(
        e,
        AppError::Db(rusqlite::Error::SqliteFailure(err, _))
            if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::instance::InstanceStatus;
    use crate::infrastructure::db::client::init_pool;
    use crate::infrastructure::db::schema::init_schema;
    use std::path::Path;

    /// 测试清单：setup 造的两个模板目录（sample-static 仅存在于测试资源树，
    /// 不在编译期 BUILTIN_EXTENSION_DIRS——由 _with 注入才可见）
    const TPL_LIST: &[&str] = &["environment-label", "sample-static"];

    struct Ctx {
        svc: ExtensionService,
        settings: Arc<SettingsService>,
        templates: PathBuf,
        config_repo: Arc<ExtensionConfigRepository>,
        instances: Arc<InstanceRepository>,
        pool: crate::infrastructure::db::client::DbPool,
        /// 用户扩展目录的父目录（不能在 resource_root/extensions 下，否则被判为内置目录）
        user_root: PathBuf,
    }

    fn setup() -> Ctx {
        let dir = std::env::temp_dir().join(format!("cem-ext-svc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = init_pool(&dir.join("test.db")).unwrap();
        init_schema(&pool).unwrap();
        let settings = Arc::new(SettingsService::new(pool.clone()));
        // resource_root 下存放模板（extensions/<name>），与真实 bundle 布局一致
        let templates = dir.join("templates").join("extensions").join("environment-label");
        std::fs::create_dir_all(&templates).unwrap();
        std::fs::write(
            templates.join("manifest.json"),
            r#"{"name":"Environment Label","manifest_version":3}"#,
        )
        .unwrap();
        std::fs::write(templates.join("content.js"), "// reads self.__CHROME_HOST_CONFIG__").unwrap();
        // env-label 声明为物化型且不声明 configFile（配置由全局设置组装，不可经 API 写入）
        std::fs::write(templates.join("chrome-host.json"), r#"{"mode":"materialize"}"#).unwrap();
        let static_ext = dir.join("templates").join("extensions").join("sample-static");
        std::fs::create_dir_all(&static_ext).unwrap();
        std::fs::write(
            static_ext.join("manifest.json"),
            r#"{"name":"Sample Static","version":"1.0","manifest_version":3}"#,
        )
        .unwrap();
        std::fs::write(static_ext.join("content.js"), "// static").unwrap();
        // sample-static 承担「可配置物化扩展」角色（net-rules 退役后唯一的
        // configFile 声明者）：config API 面的校验矩阵全落在它身上
        std::fs::write(
            static_ext.join("chrome-host.json"),
            r#"{"mode":"materialize","configFile":"config.js","configDocsUrl":["https://dev.example/config"]}"#,
        )
        .unwrap();
        // set_config 的 envId 校验需要一条真实环境
        crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository::new(
            pool.clone(),
        )
        .insert(&sample_env())
        .unwrap();
        let config_repo = Arc::new(ExtensionConfigRepository::new(pool.clone()));
        let instances = Arc::new(InstanceRepository::new(pool.clone()));
        let svc = ExtensionService::new(
            Arc::new(ExtensionRepository::new(pool.clone())),
            Arc::new(
                crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository::new(pool.clone()),
            ),
            instances.clone(),
            config_repo.clone(),
            settings.clone(),
            dir.clone(),
            dir.join("templates"),
        );
        Ctx {
            svc,
            settings,
            templates,
            config_repo,
            instances,
            pool,
            user_root: dir.clone(),
        }
    }

    fn sample_ins(env_id: &str) -> Instance {
        Instance {
            id: "ins_test".into(),
            name: None,
            environment_id: env_id.into(),
            login_profile_id: None,
            profile_dir: "/tmp/cem-extension-test-profile".into(),
            pid: None,
            cdp_port: Some(9333),
            proxy_port: None,
            color: None,
            proxy_set_id: None,
            status: InstanceStatus::Starting,
            host_rules: None,
            browser_version: None,
            started_at: None,
            stopped_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn sample_env() -> Environment {
        let now = chrono::Utc::now().timestamp_millis();
        Environment {
            id: "env_test".into(),
            name: "staging".into(),
            hosts_source_type: Default::default(),
            hosts_local_text: None,
            hosts_source_url: None,
            icon: None,
            startup_args: None,
            keep_alive: false,
            session_capture: Default::default(),
            color: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn write_user_ext(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            format!(r#"{{"name":"{name}","version":"1.0.0","manifest_version":3}}"#),
        )
        .unwrap();
    }

    /// 目录自动发现：sync 幂等；system 锁定；目录移除 → prune 清理注册行
    #[test]
    fn sync_is_idempotent_prunes_and_locks_system() {
        let ctx = setup();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap(); // 二次幂等
        let list = ctx.svc.list().unwrap();
        assert_eq!(list.len(), 2, "目录自动发现两个内置 system 扩展");
        assert!(list.iter().all(|e| e.extension_type == ExtensionType::System));
        assert!(list.iter().all(|e| e.status == ExtensionStatus::Ready));

        for e in &list {
            let err = ctx.svc.delete(&e.id).unwrap_err();
            assert_eq!(err.status(), 403, "System 不可删");
            let err = ctx.svc.set_enabled(&e.id, false).unwrap_err();
            assert_eq!(err.status(), 403, "System 不可禁用");
        }

        // prune：目录被移除（模拟升级删除内置扩展）→ 行清理；其余保留
        std::fs::remove_dir_all(ctx.templates.parent().unwrap().join("sample-static")).unwrap();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let names: Vec<String> =
            ctx.svc.list().unwrap().into_iter().map(|e| e.name).collect();
        assert!(names.contains(&"Environment Label".to_string()));
        assert!(
            !names.contains(&"Sample Static".to_string()),
            "目录移除 → 注册行被 prune: {names:?}"
        );
    }

    /// 清单外目录（resources 拷贝残留的幽灵）被无视：不注册；已有 DB 行被 prune
    /// ——修复 devtools-unlock 幽灵的根因语义
    #[test]
    fn dirs_outside_builtin_list_are_ignored_and_pruned() {
        let ctx = setup();
        // 幽灵目录：完整可解析的 manifest，但不在注入清单内
        let ghost = ctx.templates.parent().unwrap().join("devtools-unlock");
        std::fs::create_dir_all(&ghost).unwrap();
        std::fs::write(
            ghost.join("manifest.json"),
            r#"{"name":"Devtools Unlock","manifest_version":3}"#,
        )
        .unwrap();

        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let names: Vec<String> = ctx.svc.list().unwrap().into_iter().map(|e| e.name).collect();
        assert!(!names.contains(&"Devtools Unlock".to_string()), "清单外目录不注册: {names:?}");

        // 残留行自愈：模拟旧版本已注册（绕过 sync 直接插行），prune 按「有效扫描集」删除
        let now = chrono::Utc::now().timestamp_millis();
        (ctx.svc.repo).insert(&Extension {
            id: "ext_ghost".into(),
            name: "Devtools Unlock".into(),
            description: None,
            version: None,
            manifest_version: Some(3),
            extension_type: ExtensionType::System,
            source_path: ghost.to_string_lossy().to_string(),
            enabled: true,
            status: ExtensionStatus::Ready,
            configurable: false,
            config_docs_url: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let names: Vec<String> = ctx.svc.list().unwrap().into_iter().map(|e| e.name).collect();
        assert!(!names.contains(&"Devtools Unlock".to_string()), "幽灵行被 prune: {names:?}");
        assert_eq!(names.len(), 2, "清单内两个不受影响: {names:?}");
    }

    #[test]
    fn register_validates_manifest_and_rejects_bad_path() {
        let ctx = setup();
        let err = ctx.svc.register("/nonexistent/dir").unwrap_err();
        assert_eq!(err.status(), 400, "目录不存在 → 400");

        let bad = ctx.user_root.join("bad-ext");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("manifest.json"), "not-json").unwrap();
        let err = ctx.svc.register(bad.to_str().unwrap()).unwrap_err();
        assert_eq!(err.status(), 400, "manifest 非法 → 400");

        let good = ctx.user_root.join("good-ext");
        write_user_ext(&good, "My Ext");
        let ext = ctx.svc.register(good.to_str().unwrap()).unwrap();
        assert_eq!(ext.name, "My Ext");
        assert_eq!(ext.extension_type, ExtensionType::User);
        assert!(ext.enabled, "注册默认启用");
        assert_eq!(ext.status, ExtensionStatus::Ready);
    }

    /// register 查重与路径校验（F-I-01 / F-I-07）：
    /// - 相对路径 → 400 且文案含「绝对路径」（服务端 cwd 与调用方不同）
    /// - 同目录二次 register → 409 EXTENSION_ALREADY_EXISTS（message 携带既有 id）；
    ///   禁用行同样算已注册；`..`/多余分隔符变体经 canonicalize 后也识别为同目录
    /// - 内置目录（resource_root/extensions 下）→ 400「内置扩展无需注册」
    /// - 落库路径为规范化的绝对路径
    #[test]
    fn register_rejects_relative_duplicate_and_bundled() {
        let ctx = setup();

        // 相对路径
        let err = ctx.svc.register("./relative-ext").unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "INVALID_REQUEST");
        assert!(err.to_string().contains("绝对路径"), "{}", err);

        // 同目录二次
        let good = ctx.user_root.join("good-ext");
        write_user_ext(&good, "My Ext");
        let first = ctx.svc.register(good.to_str().unwrap()).unwrap();
        let err = ctx.svc.register(good.to_str().unwrap()).unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(err.code(), "EXTENSION_ALREADY_EXISTS", "命中 CLI *_ALREADY_EXISTS → exit 4");
        assert!(err.to_string().contains(&first.id), "message 携带既有 id: {err}");

        // `..` 变体 + 禁用行同样命中
        ctx.svc.set_enabled(&first.id, false).unwrap();
        let variant = good.join("..").join("good-ext");
        let err = ctx.svc.register(variant.to_str().unwrap()).unwrap_err();
        assert_eq!(err.status(), 409, "canonicalize 后同目录: {err}");

        // 落库为规范路径（macOS temp_dir 是 /var → /private/var 符号链接，canonicalize 会展开）
        let stored = ctx.svc.repo.get(&first.id).unwrap().source_path;
        assert_eq!(stored, good.canonicalize().unwrap().to_string_lossy(), "source_path 规范化存储");
        assert_eq!(ctx.svc.repo.list().unwrap().len(), 1, "重复注册不产生新行");

        // 内置目录：sync 后对 system 行同目录 register → 400
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let err = ctx.svc.register(ctx.templates.to_str().unwrap()).unwrap_err();
        assert_eq!(err.status(), 400, "内置扩展无需注册");
        assert_eq!(err.code(), "INVALID_REQUEST");
        assert!(err.to_string().contains("内置"), "{}", err);
    }

    #[test]
    fn status_refreshes_lazily_and_delete_keeps_source() {
        let ctx = setup();
        let good = ctx.user_root.join("good-ext");
        write_user_ext(&good, "My Ext");
        let ext = ctx.svc.register(good.to_str().unwrap()).unwrap();

        // 禁用 → 启用 roundtrip
        assert!(!ctx.svc.set_enabled(&ext.id, false).unwrap().enabled);
        assert!(ctx.svc.set_enabled(&ext.id, true).unwrap().enabled);

        // 源目录被移走 → missing；恢复后 manifest 坏 → invalid
        std::fs::remove_dir_all(&good).unwrap();
        assert_eq!(ctx.svc.get(&ext.id).unwrap().status, ExtensionStatus::Missing);
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(good.join("manifest.json"), "{").unwrap();
        assert_eq!(ctx.svc.get(&ext.id).unwrap().status, ExtensionStatus::Invalid);

        // 删除注册项不删源文件
        std::fs::write(good.join("manifest.json"), r#"{"name":"X"}"#).unwrap();
        ctx.svc.delete(&ext.id).unwrap();
        assert!(good.is_dir(), "源目录保留");
        assert!(ctx.svc.list().unwrap().iter().all(|e| e.id != ext.id));
    }

    /// 加载方式按目录元数据分派：static 直引 / materialize 统一哑管道；
    /// user 扩展恒为直引（误配元数据不生效）；禁用/manifest 损坏均跳过不阻断。
    /// 物化配置按 consumer 组装：env-label = 设置公式；声明 configFile 的目录 =
    /// 表内原始配置透传（per-env 覆盖全局）
    #[test]
    fn resolve_dispatches_by_metadata() {
        let ctx = setup();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let static_id = ctx
            .svc
            .list()
            .unwrap()
            .into_iter()
            .find(|e| e.name == "Sample Static")
            .unwrap()
            .id;

        let on = ctx.user_root.join("ext-on");
        let off = ctx.user_root.join("ext-off");
        let broken = ctx.user_root.join("ext-broken");
        write_user_ext(&on, "On");
        write_user_ext(&off, "Off");
        write_user_ext(&broken, "Broken");

        ctx.svc.register(on.to_str().unwrap()).unwrap();
        let e_off = ctx.svc.register(off.to_str().unwrap()).unwrap();
        let _ = ctx.svc.register(broken.to_str().unwrap()).unwrap();
        ctx.svc.set_enabled(&e_off.id, false).unwrap();
        // user 扩展即使误配 materialize 元数据也走直引（元数据仅对 system 生效）
        std::fs::write(on.join("chrome-host.json"), r#"{"mode":"materialize","configFile":"config.js"}"#).unwrap();
        // 注册后源目录损坏（manifest 被删）：resolve 时应跳过而非阻断启动
        std::fs::remove_file(broken.join("manifest.json")).unwrap();

        // 可配置扩展：全局默认 + per-env 覆盖
        ctx.svc.set_config(&static_id, None, r#"{"k":"global"}"#).unwrap();
        ctx.svc.set_config(&static_id, Some("env_test"), r#"{"k":"v"}"#).unwrap();

        let env = sample_env();
        let ins = sample_ins(&env.id);
        let configs = ctx.config_repo.resolve_map_for_env(&env.id).unwrap();
        let resolved = ctx.svc.resolve_for_runtime(&env, &ins, None, 1, &configs);
        let paths: Vec<PathBuf> = resolved.iter().map(|r| r.path.clone()).collect();
        let strs: Vec<String> =
            paths.iter().map(|p| p.to_string_lossy().to_string()).collect();

        let label = paths
            .iter()
            .find(|p| p.to_string_lossy().contains("environment-label"))
            .expect("env-label 按元数据物化");
        let copy = paths
            .iter()
            .find(|p| p.to_string_lossy().contains("sample-static"))
            .expect("声明 configFile 的物化扩展按元数据物化");
        assert!(
            strs.iter().any(|p| p.ends_with("ext-on")),
            "user 直引（meta 对 user 不生效）: {strs:?}"
        );
        assert_eq!(paths.len(), 3, "off（禁用）/broken（损坏）排除: {strs:?}");

        // env-label 配置 = 设置公式烘入 config.js
        let js = std::fs::read_to_string(label.join("config.js")).unwrap();
        assert!(js.contains("staging · Chrome #1"), "标签文本烘焙: {js}");
        assert!(js.contains("bottom-left"), "位置取全局设置默认: {js}");
        assert!(js.contains("\"[staging #1] \""), "标题前缀与角标文本同源: {js}");
        let expected_color = crate::domain::env_color::effective_index("env_test", None, None);
        assert!(
            js.contains(&format!("\"color\":\"g{expected_color}\"")),
            "角标颜色取实例有效身份色: {js}"
        );

        // 统一管道：无专门组装逻辑的物化目录 → 表内原始配置透传（per-env 覆盖全局）
        let js = std::fs::read_to_string(copy.join("config.js")).unwrap();
        assert!(js.contains("\"k\":\"v\""), "per-env 配置透传: {js}");
        assert!(!js.contains("global"), "全局默认被 per-env 覆盖: {js}");
        assert!(copy.join("content.js").exists(), "模板文件随目录拷贝");
    }

    /// 角标颜色 = 实例有效身份色：环境色覆盖生效；实例覆盖色压过环境色；
    /// 与 Settings 的 env_label_color 无关（该全局色已移除）。
    #[test]
    fn environment_label_color_follows_effective_identity_color() {
        let ctx = setup();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let configs = HashMap::new();

        let render_color = |env: &Environment, ins: &Instance| -> String {
            let resolved = ctx.svc.resolve_for_runtime(env, ins, None, 1, &configs);
            let label = resolved
                .iter()
                .find(|r| r.path.to_string_lossy().contains("environment-label"))
                .expect("environment-label 应被物化");
            let js = std::fs::read_to_string(label.path.join("config.js")).unwrap();
            let start = js.find("\"color\":\"").expect("config.js 应含 color 字段") + 9;
            js[start..start + 2].to_string()
        };

        let mut env = sample_env();
        let ins = sample_ins(&env.id);
        env.color = Some("g2".into());
        assert_eq!(render_color(&env, &ins), "g2", "仅环境色时角标取环境色");

        let mut overridden = sample_ins(&env.id);
        overridden.color = Some("g5".into());
        assert_eq!(render_color(&env, &overridden), "g5", "实例覆盖色优先于环境色");

        env.color = None;
        assert_eq!(
            render_color(&env, &overridden),
            "g5",
            "无环境色时实例覆盖色仍生效"
        );
        let hash_color = format!(
            "g{}",
            crate::domain::env_color::gradient_index(&env.id)
        );
        assert_eq!(
            render_color(&env, &ins),
            hash_color,
            "都未显式指定时角标颜色回退环境 id 哈希"
        );
    }

    /// config API 面：get/set 往返、可配置标记、校验拒绝矩阵
    #[test]
    fn config_crud_and_validation() {
        let ctx = setup();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let list = ctx.svc.list().unwrap();
        let by_name = |n: &str| list.iter().find(|e| e.name == n).unwrap().clone();
        let static_id = by_name("Sample Static").id;
        let env_label_id = by_name("Environment Label").id;

        // configurable 惰性标记：仅声明 configFile 的物化 system 扩展为 true
        assert!(by_name("Sample Static").configurable);
        assert_eq!(
            by_name("Sample Static").config_docs_url.as_deref(),
            Some(["https://dev.example/config".to_string()].as_slice()),
            "configDocsUrl 惰性透出（仅 configurable 扩展）"
        );
        assert!(!by_name("Environment Label").configurable, "未声明 configFile 不可配置");
        assert_eq!(by_name("Environment Label").config_docs_url, None, "非 configurable 无文档链接");

        // 未配置 → null；set/get 往返（全局 + per-env）
        assert_eq!(
            ctx.svc.get_config(&static_id, None).unwrap()["config"],
            serde_json::json!(null)
        );
        ctx.svc.set_config(&static_id, None, r#"{"k":"a"}"#).unwrap();
        assert_eq!(
            ctx.svc.get_config(&static_id, None).unwrap()["config"],
            serde_json::json!({"k":"a"})
        );
        ctx.svc.set_config(&static_id, Some("env_test"), r#"{"k":"b"}"#).unwrap();
        assert_eq!(
            ctx.svc.get_config(&static_id, Some("env_test")).unwrap()["config"],
            serde_json::json!({"k":"b"})
        );
        assert_eq!(
            ctx.svc.get_config(&static_id, None).unwrap()["config"],
            serde_json::json!({"k":"a"}),
            "全局行不被 per-env 写入影响"
        );

        // 拒绝矩阵：均 400 EXTENSION_CONFIG_INVALID
        let rejects: [(&String, Option<&str>, &str, u16); 3] = [
            (&static_id, None, "[1,2]", 400),
            (&static_id, None, "{bad", 400),
            (&static_id, None, &"x".repeat(64 * 1024 + 1), 400),
        ];
        for (id, env, body, status) in rejects {
            let err = ctx.svc.set_config(id, env, body).unwrap_err();
            assert_eq!(err.status(), status, "拒绝 body={:.20}...", body);
            assert_eq!(err.code(), "EXTENSION_CONFIG_INVALID");
        }
        // 未声明 configFile 的物化扩展不可配置
        let err = ctx.svc.set_config(&env_label_id, None, "{}").unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "EXTENSION_CONFIG_INVALID");
        // user 扩展不可配置
        let good = ctx.user_root.join("good-ext");
        write_user_ext(&good, "My Ext");
        let user_ext = ctx.svc.register(good.to_str().unwrap()).unwrap();
        let err = ctx.svc.set_config(&user_ext.id, None, "{}").unwrap_err();
        assert_eq!(err.status(), 400);
        // 未知环境：防拼写错误静默落库
        let err = ctx.svc.set_config(&static_id, Some("env_missing"), "{}").unwrap_err();
        assert_eq!(err.status(), 404);
        assert_eq!(err.code(), "ENVIRONMENT_NOT_FOUND");
        // GET 同样校验（F-I-08）：未知 env → 404，而不是 200 + config:null
        // （否则 Agent 无法区分「该环境未配置」与「该环境不存在」）
        let err = ctx.svc.get_config(&static_id, Some("env_missing")).unwrap_err();
        assert_eq!(err.status(), 404, "GET 未知 env → 404");
        assert_eq!(err.code(), "ENVIRONMENT_NOT_FOUND");
        // 已知 env 正常返回（此处 env_test 已配置 {k:b}；未配置的 env 同样 200 + null）
        assert_eq!(
            ctx.svc.get_config(&static_id, Some("env_test")).unwrap()["config"],
            serde_json::json!({"k":"b"}),
            "已配置的 env 正常返回"
        );
        // 拒绝后表内无脏数据
        assert_eq!(ctx.config_repo.get("", &env_label_id).unwrap(), None);
    }

    /// 纯函数过滤矩阵：System 恒生效（不受选择与 enabled 影响）；User 按
    /// NULL（未配置=仅 enabled）/ [] / 子集 / 未知 id / 显式选中 disabled 判定。
    #[test]
    fn select_runtime_extensions_matrix() {
        let mk = |id: &str, ty: ExtensionType, enabled: bool| Extension {
            id: id.into(),
            name: id.into(),
            description: None,
            version: None,
            manifest_version: Some(3),
            extension_type: ty,
            source_path: format!("/tmp/{id}"),
            enabled,
            status: ExtensionStatus::Ready,
            configurable: false,
            config_docs_url: None,
            created_at: 0,
            updated_at: 0,
        };
        let exts = vec![
            mk("ext_sys", ExtensionType::System, false),
            mk("ext_a", ExtensionType::User, true),
            mk("ext_b", ExtensionType::User, true),
            mk("ext_off", ExtensionType::User, false),
        ];
        let ids = |sel: Option<&[String]>| -> Vec<String> {
            select_runtime_extensions(&exts, sel)
                .into_iter()
                .map(|e| e.id.clone())
                .collect()
        };
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        assert_eq!(
            ids(None),
            vec!["ext_sys", "ext_a", "ext_b"],
            "NULL = system 恒加载 + 全部 enabled user"
        );
        assert_eq!(
            ids(Some(&s(&[]))),
            vec!["ext_sys"],
            "[] = 明确不装任何用户扩展，system 仍锁定生效"
        );
        assert_eq!(
            ids(Some(&s(&["ext_b", "ext_sys"]))),
            vec!["ext_sys", "ext_b"],
            "子集：保持注册表顺序、system 去重（不会重复加载）"
        );
        assert_eq!(
            ids(Some(&s(&["ext_missing", "ext_a", "ext_a"]))),
            vec!["ext_sys", "ext_a"],
            "未知 id 忽略、重复 id 不重复"
        );
        assert_eq!(
            ids(Some(&s(&["ext_off"]))),
            vec!["ext_sys", "ext_off"],
            "实例显式列入的 disabled 用户扩展生效（不再受库级 enabled 约束）"
        );
        assert_eq!(
            ids(Some(&s(&["ext_a"]))),
            vec!["ext_sys", "ext_a"],
            "已配置实例未列入的 user 扩展不加载（无论 enabled）"
        );
    }

    /// 选择校验：未知 id → 400 INVALID_REQUEST 列出缺失项；重复去重保序；
    /// system id 允许传入（解析恒生效）。
    #[test]
    fn validate_selection_rejects_unknown_and_dedups() {
        let ctx = setup();
        ctx.svc.sync_system_extensions_with(TPL_LIST).unwrap();
        let system_id = ctx.svc.list().unwrap()[0].id.clone();
        let on = ctx.user_root.join("val-on");
        write_user_ext(&on, "Val On");
        let user = ctx.svc.register(on.to_str().unwrap()).unwrap();

        let normalized = ctx
            .svc
            .validate_selection(&[
                user.id.clone(),
                system_id.clone(),
                user.id.clone(),
            ])
            .unwrap();
        assert_eq!(normalized, vec![user.id.clone(), system_id.clone()], "去重保序，system 原样存放");

        let err = ctx
            .svc
            .validate_selection(&["ext_missing_1".into(), user.id.clone(), "ext_missing_2".into()])
            .unwrap_err();
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), "INVALID_REQUEST");
        let msg = err.to_string();
        assert!(msg.contains("ext_missing_1") && msg.contains("ext_missing_2"), "{msg}");
    }

    /// 扩展删除清理各实例 extension_ids 引用：保留其它 id 顺序、NULL 不动、
    /// `[]` 保持配置态；重复删除幂等。
    #[test]
    fn delete_cleans_instance_extension_references() {
        let ctx = setup();
        let ext_a = ctx.user_root.join("del-a");
        let ext_b = ctx.user_root.join("del-b");
        write_user_ext(&ext_a, "Del A");
        write_user_ext(&ext_b, "Del B");
        let a = ctx.svc.register(ext_a.to_str().unwrap()).unwrap();
        let b = ctx.svc.register(ext_b.to_str().unwrap()).unwrap();

        let mut ins1 = sample_ins("env_test");
        ins1.id = "ins_ref_1".into();
        let mut ins2 = sample_ins("env_test");
        ins2.id = "ins_ref_2".into();
        let mut ins3 = sample_ins("env_test");
        ins3.id = "ins_ref_3".into();
        for ins in [&ins1, &ins2, &ins3] {
            ctx.instances.insert(ins).unwrap();
        }
        let sel = vec![a.id.clone(), b.id.clone()];
        ctx.instances
            .set_extension_selection("ins_ref_1", Some(&sel))
            .unwrap();
        ctx.instances
            .set_extension_selection("ins_ref_2", Some(&[a.id.clone()]))
            .unwrap();
        // ins3 保持 NULL 未配置

        ctx.svc.delete(&a.id).unwrap();
        assert_eq!(
            ctx.instances.extension_selection("ins_ref_1").unwrap(),
            Some(vec![b.id.clone()]),
            "删 a 保留 b（保序）"
        );
        assert_eq!(
            ctx.instances.extension_selection("ins_ref_2").unwrap(),
            Some(vec![]),
            "删空后仍是明确配置的 []，不回落 NULL"
        );
        assert_eq!(
            ctx.instances.extension_selection("ins_ref_3").unwrap(),
            None,
            "未配置行不受影响"
        );
        // 幂等：再次清理不再改行
        assert_eq!(ctx.instances.remove_extension_reference(&a.id).unwrap(), 0);
        let _ = ctx.pool;
    }
}
