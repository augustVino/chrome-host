//! 健康检查服务：聚合数据库、内核、目录、扩展四类检查，产出单份快照。
//!
//! 设计要点：
//! - 健康检查语义属于应用服务（聚合多仓储 + 路径探测），不放 api 薄壳层
//! - 服务层不依赖 Tauri：app_version 由 main.rs 从 package_info 传入；
//!   counts 所需仓储以 Arc 直传构造器，不反向依赖其他服务
//! - snapshot 各项检查独立执行、不短路：doctor 场景要一次给出全部问题
//! - 目录可写用探测法（创建+删除临时文件），不假设具体权限模型

use std::sync::Arc;

use serde::Serialize;

use crate::domain::extension::{Extension, ExtensionStatus};
use crate::error::AppError;
use crate::infrastructure::db::client::DbPool;
use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;
use crate::infrastructure::kernel::ChromeLocator;
use crate::infrastructure::paths::AppPaths;

use super::extension_service::ExtensionService;
use super::tunnel::{TunnelService, LOCAL_LANDING_PORT, REMOTE_PORT};

/// 单项检查结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub suggestion: Option<String>,
}

/// 资源计数（CLI status 摘要行用）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub environments: u64,
    pub instances: u64,
    pub running: u64,
    pub extensions: u64,
}

/// 健康报告（GET /api/v1/health 响应体，CLI status/doctor 共用数据源）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthReport {
    /// chrome-host 应用版本
    pub version: String,
    /// 全部检查通过
    pub ok: bool,
    pub checks: Vec<HealthCheck>,
    pub counts: Counts,
    /// 主机标识（数据目录 host-id 文件的内容；写入失败 / 文件丢失 → None）。
    /// CLI 同机判定的依据：本地读到相同标识 = 与应用同机。非凭证，随机 UUID，可经隧道透出
    pub host_id: Option<String>,
    /// 应用数据目录（主机侧路径）。CLI 据此定位本地 host-id 文件
    pub data_dir: String,
}

pub struct HealthService {
    pool: DbPool,
    chrome: Arc<ChromeLocator>,
    paths: AppPaths,
    env_repo: Arc<EnvironmentRepository>,
    ins_repo: Arc<InstanceRepository>,
    /// 经 ExtensionService 而非仓储：status 按目录现状惰性刷新（与 `extension list` / doctor 同口径）
    extensions: Arc<ExtensionService>,
    app_version: String,
    tunnel: Arc<TunnelService>,
}

impl HealthService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool: DbPool,
        chrome: Arc<ChromeLocator>,
        paths: AppPaths,
        env_repo: Arc<EnvironmentRepository>,
        ins_repo: Arc<InstanceRepository>,
        extensions: Arc<ExtensionService>,
        app_version: String,
        tunnel: Arc<TunnelService>,
    ) -> Self {
        HealthService { pool, chrome, paths, env_repo, ins_repo, extensions, app_version, tunnel }
    }

    /// 产出健康快照。各项检查独立执行、不短路（doctor 要一次给出全部问题）
    pub fn snapshot(&self) -> HealthReport {
        // 扩展扫描单次共享（P3 一致性修复）：check 与 counts 各自全量扫描是双倍 fs
        // 成本，且两次调用间目录可被并发改动 → 「共 N 个、0 个非 ready」与
        // counts.extensions 互相矛盾。单次取行两处共用；失败降级语义不变
        //（Err → check ok=false / counts 0）
        let extensions = self.extensions.list();
        let checks = vec![
            self.check_database(),
            self.check_kernel(),
            self.check_directories(),
            self.check_extensions(extensions.as_deref()),
            self.check_remote_access(),
        ];
        let ok = checks.iter().all(|c| c.ok);
        HealthReport {
            version: self.app_version.clone(),
            ok,
            checks,
            counts: self.counts(extensions.as_ref().ok().map(|v| v.len() as u64)),
            host_id: self.paths.read_host_id(),
            data_dir: self.paths.root.to_string_lossy().into_owned(),
        }
    }

    /// 数据库：连接池可用 + 完整性校验（经 r2d2 连接执行 PRAGMA integrity_check）
    fn check_database(&self) -> HealthCheck {
        let failed = |detail: String| HealthCheck {
            name: "database".into(),
            ok: false,
            detail,
            suggestion: Some("数据库文件可能损坏，请备份应用数据目录后重装".into()),
        };
        match self.pool.get() {
            Ok(conn) => {
                match conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)) {
                    Ok(result) if result == "ok" => HealthCheck {
                        name: "database".into(),
                        ok: true,
                        detail: "SQLite 完整性校验通过（integrity_check: ok）".into(),
                        suggestion: None,
                    },
                    Ok(result) => failed(format!("SQLite 完整性校验异常: {result}")),
                    Err(e) => failed(format!("PRAGMA integrity_check 执行失败: {e}")),
                }
            }
            Err(e) => failed(format!("连接池获取连接失败: {e}")),
        }
    }

    /// 内核：系统 Google Chrome 可定位 → ok（附版本/路径/来源）；否则 ok=false 并给出
    /// 安装/配置指引。检查项名保留 "kernel"：CLI `status` 的 kernel 行按此名取 detail
    fn check_kernel(&self) -> HealthCheck {
        let status = self.chrome.status();
        if status.found {
            HealthCheck {
                name: "kernel".into(),
                ok: true,
                detail: format!(
                    "Google Chrome {} 就绪: {}（来源：{}）",
                    status.version.as_deref().unwrap_or("版本未知"),
                    status.path.as_deref().unwrap_or_default(),
                    status.source.as_deref().unwrap_or("detected")
                ),
                suggestion: None,
            }
        } else {
            HealthCheck {
                name: "kernel".into(),
                ok: false,
                detail: "未找到 Google Chrome".into(),
                suggestion: Some(
                    "安装 Google Chrome，或在设置页 chromePath 指定可执行文件路径".into(),
                ),
            }
        }
    }

    /// 目录：root / environments_root 存在且可写。
    /// 可写用探测法（创建+删除临时文件），不假设权限模型
    fn check_directories(&self) -> HealthCheck {
        let targets = [
            ("root", self.paths.root.clone()),
            ("environments", self.paths.environments_root()),
        ];
        let mut ok = true;
        let mut problems: Vec<String> = Vec::new();
        for (name, path) in &targets {
            if !path.is_dir() {
                ok = false;
                problems.push(format!("{name} 目录不存在: {}", path.display()));
                continue;
            }
            let probe = path.join(format!(".health-probe-{}", std::process::id()));
            match std::fs::write(&probe, b"") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&probe);
                }
                Err(e) => {
                    ok = false;
                    problems.push(format!("{name} 目录不可写: {} ({e})", path.display()));
                }
            }
        }
        if ok {
            HealthCheck {
                name: "directories".into(),
                ok: true,
                detail: format!("{} 个数据目录均存在且可写", targets.len()),
                suggestion: None,
            }
        } else {
            HealthCheck {
                name: "directories".into(),
                ok: false,
                detail: problems.join("; "),
                suggestion: Some("首次启动会自动创建所需目录；若持续出现请检查磁盘权限".into()),
            }
        }
    }

    /// 扩展：注册行计数 + 非 ready 状态行计数。
    /// status 经 ExtensionService 按目录现状惰性刷新（源目录丢失 → missing、manifest 损坏
    /// → invalid），与 `extension list` / `doctor` 同口径——直接读注册表会恒为 ready 而漏报
    fn check_extensions(&self, rows: Result<&[Extension], &AppError>) -> HealthCheck {
        match rows {
            Ok(rows) => {
                let not_ready =
                    rows.iter().filter(|e| e.status != ExtensionStatus::Ready).count();
                HealthCheck {
                    name: "extensions".into(),
                    ok: not_ready == 0,
                    detail: format!("共 {} 个扩展注册，{} 个状态非 ready", rows.len(), not_ready),
                    suggestion: (not_ready > 0)
                        .then(|| "运行 chrome-host extension list 查看状态异常的扩展".to_string()),
                }
            }
            Err(e) => HealthCheck {
                name: "extensions".into(),
                ok: false,
                detail: format!("扩展注册表读取失败: {e}"),
                suggestion: Some("运行 chrome-host extension list 检查注册表".into()),
            },
        }
    }

    /// 远程接入：disabled → ok（未启用）；connected 且落地监听器就绪 → ok（含目标）；
    /// 其余（connecting / reconnecting / unsupported / connected 但落地监听器未就绪）
    /// → 不 ok 并给出排查建议，使 `chrome-host doctor` 能报出隧道故障
    fn check_remote_access(&self) -> HealthCheck {
        let st = self.tunnel.status();
        if !st.enabled {
            return HealthCheck {
                name: "remote_access".into(),
                ok: true,
                detail: "未启用".into(),
                suggestion: None,
            };
        }
        match st.state.as_str() {
            "connected" if !st.landing_ready => HealthCheck {
                name: "remote_access".into(),
                ok: false,
                detail: format!(
                    "隧道已连接，但本机落地监听器 {LOCAL_LANDING_PORT} 未就绪（被占用或尚未启动）",
                ),
                suggestion: Some(format!(
                    "检查本机端口 {LOCAL_LANDING_PORT} 是否被其它进程占用，释放后重启应用"
                )),
            },
            "connected" => HealthCheck {
                name: "remote_access".into(),
                ok: true,
                detail: format!(
                    "SSH 隧道已连接: {}（目标机 {REMOTE_PORT} → 本机 {LOCAL_LANDING_PORT}）",
                    st.target
                ),
                suggestion: None,
            },
            "unsupported" => HealthCheck {
                name: "remote_access".into(),
                ok: false,
                detail: st.last_error.unwrap_or_else(|| "当前平台不支持远程接入隧道".into()),
                suggestion: Some("远程接入隧道当前仅支持 macOS/Linux 主机".into()),
            },
            state => HealthCheck {
                name: "remote_access".into(),
                ok: false,
                detail: format!(
                    "隧道状态 {state}: {}（重连 {} 次）",
                    st.last_error.unwrap_or_default(),
                    st.restarts
                ),
                suggestion: Some(
                    "检查 SSH 目标可达性与密钥配置（BatchMode 免交互）；持续失败可在设置页关闭后重新开启".into(),
                ),
            },
        }
    }

    /// 资源计数：仓储读取失败按 0 处理（计数是附加信息，不应让整份报告失败）。
    /// extensions 由 snapshot 的单次扫描传入（Option = 扫描失败 → 0，与原降级一致）
    fn counts(&self, extensions: Option<u64>) -> Counts {
        let environments = self.env_repo.list().map(|v| v.len()).unwrap_or(0) as u64;
        let instances = self.ins_repo.list_all().unwrap_or_default();
        // running 口径与全应用一致：is_alive_status（running/starting 均算存活）
        let running = instances.iter().filter(|i| i.status.is_alive_status()).count() as u64;
        Counts {
            environments,
            instances: instances.len() as u64,
            running,
            extensions: extensions.unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::settings_service::SettingsService;
    use crate::domain::environment::Environment;
    use crate::domain::extension::{Extension, ExtensionType};
    use crate::domain::instance::{Instance, InstanceStatus};
    use crate::infrastructure::db::client::init_pool;
    use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;
    use crate::infrastructure::db::repositories::extension_config_repository::ExtensionConfigRepository;
    use crate::infrastructure::db::repositories::extension_repository::ExtensionRepository;
    use crate::infrastructure::db::schema::init_schema;

    fn sample_env(id: &str) -> Environment {
        Environment {
            id: id.to_string(),
            name: "health-test".to_string(),
            hosts_source_type: Default::default(),
            hosts_local_text: None,
            hosts_source_url: None,
            icon: None,
            startup_args: None,
            keep_alive: false,
            session_capture: Default::default(),
            color: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn sample_instance(env_id: &str, id: &str, port: u16, status: InstanceStatus) -> Instance {
        Instance {
            id: id.to_string(),
            name: None,
            environment_id: env_id.to_string(),
            login_profile_id: None,
            profile_dir: format!("/tmp/health/{id}"),
            pid: None,
            cdp_port: Some(port),
            proxy_port: None,
            color: None,
            proxy_set_id: None,
            status,
            host_rules: None,
            browser_version: None,
            started_at: None,
            stopped_at: None,
            created_at: 100,
            updated_at: 100,
        }
    }

    fn sample_extension(source_path: &str) -> Extension {
        Extension {
            id: format!("ext_{}", uuid::Uuid::new_v4()),
            name: "Test Ext".into(),
            description: None,
            version: Some("1.0.0".into()),
            manifest_version: Some(3),
            extension_type: ExtensionType::User,
            source_path: source_path.to_string(),
            enabled: true,
            status: ExtensionStatus::Ready,
            configurable: false,
            config_docs_url: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    /// 公共装配：临时 DB + 临时目录（AppPaths 两目录就绪）+ 指定 ChromeLocator。
    /// 返回 pool 供测试用例插入数据（DbPool 是 Arc 包装，clone 廉价）。
    /// 扩展面经完整 ExtensionService（status 惰性刷新）；resource_root 指向不存在的目录即可
    /// ——HealthService 不调 sync_system_extensions，不会读它
    fn setup(chrome: Arc<ChromeLocator>) -> (HealthService, DbPool) {
        let dir = std::env::temp_dir().join(format!("cem-health-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = AppPaths::new(dir.clone());
        // 两个被检目录就绪（生产中分别由首次启动 init_pool / 创建环境时创建）
        std::fs::create_dir_all(paths.environments_root()).unwrap();

        let pool = init_pool(&paths.db_file()).unwrap();
        init_schema(&pool).unwrap();
        let extension_service = Arc::new(ExtensionService::new(
            Arc::new(ExtensionRepository::new(pool.clone())),
            Arc::new(EnvironmentRepository::new(pool.clone())),
            Arc::new(InstanceRepository::new(pool.clone())),
            Arc::new(ExtensionConfigRepository::new(pool.clone())),
            Arc::new(SettingsService::new(pool.clone())),
            dir.clone(),
            dir.join("resources"),
        ));
        let svc = HealthService::new(
            pool.clone(),
            chrome,
            paths,
            Arc::new(EnvironmentRepository::new(pool.clone())),
            Arc::new(InstanceRepository::new(pool.clone())),
            extension_service,
            "0.0.0-test".into(),
            Arc::new(TunnelService::with_sink(Arc::new(|_: &str| {}))),
        );
        (svc, pool)
    }

    /// 临时 DB + 临时目录 + Chrome 可定位 → 全部检查通过，counts 与数据一致；
    /// kernel 项 detail 含版本/路径/来源
    #[cfg(unix)]
    #[test]
    fn all_healthy_reports_full_counts() {
        // 可执行假二进制：status 会执行 --version 读版本，需 shebang + 执行权限
        let dir = std::env::temp_dir().join(format!("cem-health-chrome-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("chrome");
        std::fs::write(&bin, b"#!/bin/sh\necho \"Google Chrome 142.0.0.1\"\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (svc, pool) = setup(Arc::new(ChromeLocator::with_candidates_for_test(&[bin.clone()])));

        // 1 环境 + 2 实例（1 running / 1 stopped）+ 1 扩展（真实目录 + 合法 manifest：
        // status 经目录现状惰性刷新，指向不存在的路径会被正确报为 missing）
        let envs = EnvironmentRepository::new(pool.clone());
        let instances = InstanceRepository::new(pool.clone());
        let extensions = ExtensionRepository::new(pool.clone());
        envs.insert(&sample_env("env_1")).unwrap();
        instances
            .insert(&sample_instance("env_1", "ins_running", 9333, InstanceStatus::Running))
            .unwrap();
        instances
            .insert(&sample_instance("env_1", "ins_stopped", 9334, InstanceStatus::Stopped))
            .unwrap();
        let ext_dir = svc.paths.root.join("ext-a");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("manifest.json"), r#"{"name":"A"}"#).unwrap();
        extensions.insert(&sample_extension(ext_dir.to_str().unwrap())).unwrap();

        let report = svc.snapshot();
        assert!(report.ok, "全健康场景 report.ok 应为 true: {:?}", report.checks);
        assert!(report.checks.iter().all(|c| c.ok), "五项检查均通过: {:?}", report.checks);
        assert_eq!(report.version, "0.0.0-test");
        assert_eq!(report.counts.environments, 1);
        assert_eq!(report.counts.instances, 2);
        assert_eq!(
            report.counts.running, 1,
            "running 按 is_alive_status 口径（running/starting），stopped 不计入"
        );
        assert_eq!(report.counts.extensions, 1);
        let kernel = report.checks.iter().find(|c| c.name == "kernel").unwrap();
        let detail = &kernel.detail;
        assert!(detail.contains("142.0.0.1"), "detail 含版本: {detail}");
        assert!(detail.contains(&bin.display().to_string()), "detail 含路径: {detail}");
        assert!(detail.contains("detected"), "detail 含来源: {detail}");
    }

    /// 候选全空（未找到 Chrome）→ 仅 kernel 项 ok=false 且 suggestion 含 chromePath；
    /// 其余检查独立执行不受影响（不短路契约）
    #[test]
    fn missing_chrome_fails_isolated_check() {
        let ghost = std::env::temp_dir()
            .join(format!("cem-health-missing-{}", uuid::Uuid::new_v4()))
            .join("chrome");
        let (svc, _pool) = setup(Arc::new(ChromeLocator::with_candidates_for_test(&[ghost])));

        let report = svc.snapshot();
        assert!(!report.ok, "任一检查失败 → report.ok == false");
        let kernel = report.checks.iter().find(|c| c.name == "kernel").unwrap();
        assert!(!kernel.ok);
        assert!(
            kernel.suggestion.as_deref().unwrap().contains("chromePath"),
            "未找到时给出安装/配置指引: {kernel:?}"
        );

        for name in ["database", "directories", "extensions"] {
            let c = report.checks.iter().find(|c| c.name == name).unwrap();
            assert!(c.ok, "{name} 不应受 kernel 失败影响（不短路）: {c:?}");
        }
    }

    /// 快照携带主机身份：dataDir = 数据目录；hostId = 文件内容，未写入 / 空文件 → None。
    /// CLI 同机判定完全依赖这两个字段的一致性（本地 <dataDir>/host-id 与 hostId 比对）
    #[test]
    fn snapshot_exposes_host_identity_from_file() {
        let ghost = std::env::temp_dir()
            .join(format!("cem-health-host-{}", uuid::Uuid::new_v4()))
            .join("chrome");
        let (svc, _pool) = setup(Arc::new(ChromeLocator::with_candidates_for_test(&[ghost])));
        let report = svc.snapshot();
        assert_eq!(report.host_id, None, "启动未写入标识 → None（CLI 输出未知，而不是猜远程）");
        assert!(!report.data_dir.is_empty(), "dataDir 恒有值（目录由 setup 创建）");

        let id = svc.paths.write_host_id().unwrap();
        let report = svc.snapshot();
        assert_eq!(report.host_id.as_deref(), Some(id.as_str()));
        assert_eq!(report.data_dir, svc.paths.root.to_string_lossy());

        std::fs::write(svc.paths.host_id_file(), "").unwrap();
        assert_eq!(svc.snapshot().host_id, None, "文件被清空 → None，不缓存旧值");
    }

    /// 注册行 status 经目录现状惰性刷新（F-I-02）：注册后源目录被删 → extensions 项
    /// ok=false 且 detail 点名「1 个状态非 ready」（直接读注册表会恒为 ready 漏报）；
    /// manifest 损坏同样被报出；目录恢复后 ok。其余检查不受影响（不短路）
    #[test]
    fn extensions_check_refreshes_status_from_filesystem() {
        let ghost = std::env::temp_dir()
            .join(format!("cem-health-ext-{}", uuid::Uuid::new_v4()))
            .join("chrome");
        let (svc, pool) = setup(Arc::new(ChromeLocator::with_candidates_for_test(&[ghost])));

        // 注册一个临时目录（经仓储插入，与 register 落库形态一致），然后删掉目录
        let ext_dir = svc.paths.root.join("ext-a");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("manifest.json"), r#"{"name":"A"}"#).unwrap();
        ExtensionRepository::new(pool.clone()).insert(&sample_extension(ext_dir.to_str().unwrap())).unwrap();
        let ext_check = |svc: &HealthService| {
            svc.snapshot().checks.into_iter().find(|c| c.name == "extensions").unwrap()
        };
        assert!(ext_check(&svc).ok, "目录在 → ok");

        std::fs::remove_dir_all(&ext_dir).unwrap();
        let c = ext_check(&svc);
        assert!(!c.ok, "源目录丢失 → 不 ok（与 extension list 同口径）: {c:?}");
        assert!(c.detail.contains("1 个状态非 ready"), "{}", c.detail);
        assert!(!svc.snapshot().ok, "doctor 整体应为不健康");

        // 目录回来但 manifest 坏 → invalid，同样被报出
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("manifest.json"), "{").unwrap();
        assert!(!ext_check(&svc).ok, "manifest 损坏 → 不 ok");

        // 修复 → ok
        std::fs::write(ext_dir.join("manifest.json"), r#"{"name":"A"}"#).unwrap();
        assert!(ext_check(&svc).ok, "修复后 ok");
    }

    /// 远程接入 health 判定：enabled=false 恒 ok；connected 但落地监听器未就绪 → 不 ok
    /// （detail 点名 17891）；unsupported → 不 ok 且 suggestion 点明平台限制。
    /// 状态由 force_state_for_test 直接写入（supervise 需 tauri runtime，此处只测判定分支）
    #[test]
    fn remote_access_check_covers_landing_and_unsupported() {
        let ghost = std::env::temp_dir()
            .join(format!("cem-health-ra-{}", uuid::Uuid::new_v4()))
            .join("chrome");
        let (svc, _pool) = setup(Arc::new(ChromeLocator::with_candidates_for_test(&[ghost])));
        let tunnel = &svc.tunnel;
        let remote = |svc: &HealthService| {
            svc.snapshot().checks.into_iter().find(|c| c.name == "remote_access").unwrap()
        };

        // 未启用：恒 ok（先判 enabled，再判 state——disabled 态的 connected 残留不影响）
        tunnel.force_state_for_test("connected", None);
        assert!(remote(&svc).ok, "未启用 → ok");

        // enabled + connected + 落地就绪 → ok
        tunnel.force_enabled_for_test("user@example.com");
        tunnel.set_landing_ready(true);
        let c = remote(&svc);
        assert!(c.ok, "connected + landing_ready → ok: {c:?}");
        assert!(c.detail.contains("user@example.com"));

        // enabled + connected + 落地未就绪 → 不 ok，detail 点名端口
        tunnel.set_landing_ready(false);
        let c = remote(&svc);
        assert!(!c.ok, "connected 但落地未就绪 → 不 ok: {c:?}");
        assert!(c.detail.contains("17891"), "{c:?}");
        assert!(c.suggestion.is_some());

        // unsupported → 不 ok，suggestion 点明平台限制
        tunnel.force_state_for_test(
            "unsupported",
            Some("当前平台不支持远程接入隧道（仅 macOS/Linux 主机）".into()),
        );
        let c = remote(&svc);
        assert!(!c.ok && c.detail.contains("不支持"), "{c:?}");
        assert!(c.suggestion.as_deref().unwrap().contains("macOS/Linux"), "{c:?}");

        // 其余状态仍走原分支
        tunnel.force_state_for_test("reconnecting", Some("ssh 启动失败".into()));
        let c = remote(&svc);
        assert!(!c.ok && c.detail.contains("ssh 启动失败"), "{c:?}");
    }
}
