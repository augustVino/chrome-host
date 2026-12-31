#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod application;
mod domain;
mod error;
mod infrastructure;

use std::sync::{Arc, OnceLock};

use tauri::{Manager, WebviewUrl};

use api::server::ApiState;
use application::cdp_session::CdpSessionService;
use application::diagnostics_service::DiagnosticsService;
use application::environment_service::EnvironmentService;
use application::extension_service::ExtensionService;
use application::health_service::HealthService;
use application::instance_service::InstanceService;
use application::keep_alive::KeepAliveWatcher;
use application::page_service::PageService;
use application::profile_service::ProfileService;
use application::proxy_set_service::ProxySetService;
use application::activity::Activity;
use application::reconciler::Reconciler;
use application::remote_cli::{self, RemoteCliService};
use application::session_service::SessionService;
use application::settings_service::SettingsService;
use application::tray::{self, TrayState};
use application::tunnel::TunnelService;
use error::AppError;
use infrastructure::db::client::DbPool;
use infrastructure::db::repositories::environment_repository::EnvironmentRepository;
use infrastructure::db::repositories::extension_config_repository::ExtensionConfigRepository;
use infrastructure::db::repositories::extension_repository::ExtensionRepository;
use infrastructure::db::repositories::instance_repository::InstanceRepository;
use infrastructure::db::repositories::proxy_set_repository::ProxySetRepository;
use infrastructure::db::repositories::login_profile_repository::LoginProfileRepository;
use infrastructure::kernel::{ChromeLocator, prune_legacy_kernel_dir};
use infrastructure::paths::AppPaths;
use infrastructure::process::DefaultProcessManager;
use infrastructure::proxy::ProxyRegistry;
use infrastructure::settings;

/// 本机集成自愈（仅 release）：应用升级换包后修复失效的自启 plist 与 PATH 符号链接。
/// dev 模式跳过，避免把用户生产配置指到 target/debug。
#[cfg(not(debug_assertions))]
fn startup_self_heal(app: &tauri::AppHandle) {
    infrastructure::platform::heal_stale_plist(app);
    infrastructure::cli_tool::heal_stale_link();
}

#[cfg(debug_assertions)]
fn startup_self_heal(_app: &tauri::AppHandle) {}

/// Windows release 日志写入器：setup 拿到 app_data_dir 后切到日志文件；
/// 切文件前（启动最早期）写 stdout。启动时按大小轮转，保留一份 `.log.old`。
#[cfg(all(target_os = "windows", not(debug_assertions)))]
mod file_log {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Write};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

    #[derive(Clone)]
    pub struct SharedLog(Arc<Mutex<Sink>>);

    enum Sink {
        Stdout,
        File(File),
    }

    impl SharedLog {
        pub fn new() -> Self {
            SharedLog(Arc::new(Mutex::new(Sink::Stdout)))
        }

        pub fn switch_to_file(&self, path: &Path) -> io::Result<()> {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            // 轮转失败（文件被占用/权限）不阻断：继续向原文件追加，避免整次运行无日志
            let _ = rotate_if_needed(path);
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            let mut sink = self.0.lock().unwrap_or_else(|e| e.into_inner());
            *sink = Sink::File(file);
            Ok(())
        }
    }

    fn rotate_if_needed(path: &Path) -> io::Result<()> {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if meta.len() < MAX_LOG_BYTES {
            return Ok(());
        }
        let old = path.with_extension("log.old");
        let _ = fs::remove_file(&old);
        fs::rename(path, &old)
    }

    impl Write for SharedLog {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut sink = self.0.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *sink {
                Sink::Stdout => io::stdout().write(buf),
                Sink::File(f) => f.write(buf),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut sink = self.0.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *sink {
                Sink::Stdout => io::stdout().flush(),
                Sink::File(f) => f.flush(),
            }
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLog {
        type Writer = SharedLog;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }
}

fn main() {
    #[cfg(all(target_os = "windows", not(debug_assertions)))]
    let log_writer = {
        let writer = file_log::SharedLog::new();
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .with_writer(writer.clone())
            // 文件日志不写 ANSI 颜色控制码（记事本/编辑器直接可读）
            .with_ansi(false)
            .init();
        writer
    };
    // Windows release：setup 早期失败（DB 初始化等）会 panic，stderr 无控制台不可见；写入日志文件
    #[cfg(all(target_os = "windows", not(debug_assertions)))]
    {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            tracing::error!("panic: {info}");
            default_hook(info);
        }));
    }
    #[cfg(not(all(target_os = "windows", not(debug_assertions))))]
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    // 退出钩子通道：tauri 2 的 build() 不执行 setup（延迟到 run()），
    // app.state() 在此处取不到 managed state——改用 OnceLock 从 setup 传出 Arc，
    // 与 tauri 生命周期解耦，exit 路径同步可用
    let tunnel_slot: Arc<OnceLock<Arc<TunnelService>>> = Arc::new(OnceLock::new());
    let tunnel_slot_for_setup = tunnel_slot.clone();

    let app = tauri::Builder::default()
        // 单实例保护：二次启动时唤起已有实例的主窗口并退出当前进程。
        // 必须最先注册；否则双开时后者 API 永久禁用（端口已被前者占用），行为令人困惑
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            use tauri::Manager;
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        // 应用级开机自启。自启拉起时进程带 --hidden 参数 → 主窗口不显示，仅托盘常驻
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]),
        ))
        // Extensions 页的目录选择与 Finder 定位
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        // updater 自动更新（检查/下载/安装）+ 安装后 relaunch
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .setup(move |app| {
            let handle = app.handle().clone();

            // 路径 + 数据库
            let root = handle.path().app_data_dir()?;
            let paths = AppPaths::new(root);
            // 历史残留清理：旧版本启动时生成的 macOS 每实例 .app 产物在 Dock 辨识上无效
            // （Chrome 启动后向 LaunchServices 重注册），已停止生成；这里 best-effort 清掉自有目录
            let _ = std::fs::remove_dir_all(paths.root.join("mac-apps"));
            // Windows release：日志落盘（启动时轮转，保留一份旧文件）
            #[cfg(all(target_os = "windows", not(debug_assertions)))]
            match log_writer.switch_to_file(&paths.log_file()) {
                Ok(()) => tracing::info!("日志写入 {}", paths.log_file().display()),
                Err(e) => tracing::warn!("日志文件初始化失败（继续输出到 stdout）: {e}"),
            }
            let pool: DbPool = infrastructure::db::client::init_pool(&paths.db_file())?;
            infrastructure::db::schema::init_schema(&pool)?;
            // 主机标识（CLI 同机判定依据）：须早于 API 起来落盘，保证 API 能返回 hostId 时文件必已存在。
            // 失败不阻塞启动：health 返回 hostId=null，CLI 显示「未知」而不是误判为远程
            if let Err(e) = paths.write_host_id() {
                tracing::warn!("写入主机标识失败（{}）：CLI 同机判定将显示未知 - {e}", paths.host_id_file().display());
            }

            // 仓储
            let env_repo = Arc::new(EnvironmentRepository::new(pool.clone()));
            let ins_repo = Arc::new(InstanceRepository::new(pool.clone()));
            let lp_repo = Arc::new(LoginProfileRepository::new(pool.clone()));
            let service_pool = pool.clone(); // Activity / SettingsService 共用

            // 代理套组仓储：InstanceService（读绑定套组编译策略）与 ProxySetService（CRUD）共享
            let proxy_set_repo = Arc::new(ProxySetRepository::new(service_pool.clone()));

            // 基础设施服务
            let process: Arc<dyn infrastructure::process::ProcessManager> =
                Arc::new(DefaultProcessManager::new());
            // 实例本地正向代理注册表（进程内态；启动对账后为存活实例重挂）
            let proxies: Arc<dyn infrastructure::proxy::ProxyManager> =
                Arc::new(ProxyRegistry::with_log_dir(paths.proxy_log_dir()));
            let settings_service = Arc::new(SettingsService::new(service_pool.clone()));
            // Chrome 定位器：覆盖路径读 Settings.chromePath（空 → None 自动探测）。
            // 须在 SettingsService 之后构造。覆盖路径为启动期一次读取：保存新 chromePath
            // 后需重启应用才生效（定位器无状态通知机制；Settings 页已明示）
            let chrome_path = settings_service.get()?.chrome_path;
            // 上游代理（启动期一次读取；保存时 api handler 即时切换）：须早于 reattach_proxies
            // 生效，后者在后台刷新 hosts 时要用它做出口
            let initial_upstream = settings_service.get()?.upstream_proxy;
            let chrome = Arc::new(ChromeLocator::new(
                (!chrome_path.is_empty()).then(|| std::path::PathBuf::from(chrome_path)),
            ));

            // 应用服务（reconciler 先行，env/instance 服务共享）
            let activity = Arc::new(Activity::new(handle.clone(), service_pool.clone()));
            activity.cleanup(); // app_events 超 5000 条清理旧行

            // 远程接入隧道监督器（先于 health 构造：check_remote_access 依赖）。
            // 同时注册进 managed state：退出钩子在 setup 闭包外经 app.state 取用
            let tunnel = Arc::new(TunnelService::new(
                activity.clone(),
                paths.root.clone(),
            ));
            // 同时写入退出钩子通道（见 main 尾部 tunnel_slot 说明）
            let _ = tunnel_slot_for_setup.set(tunnel.clone());

            // 云桌面 CLI 探测/安装/令牌同步（设置页「远程接入」）：与隧道共用净化 ssh 配置，
            // 须在 settings_service move 进 ApiState 之前注册
            handle.manage(RemoteCliService::new(
                settings_service.clone(),
                activity.clone(),
                paths.root.clone(),
            ));

            // CDP 会话服务（token 下级凭证：单实例作用域 + TTL；后台清扫过期项）
            let sessions = Arc::new(CdpSessionService::new(activity.clone()));
            sessions.start_sweeper();

            // 装配顺序：profile（身份层文件层）→ session（策略/保险库）→ reconciler（关窗挂钩依赖 session）。
            // reconciler 原先先于 profile 构造；身份层落地后关窗路径需要 session，顺序调整无循环依赖
            let profile_service = Arc::new(ProfileService::new(
                env_repo.clone(),
                lp_repo,
                process.clone(),
                paths.clone(),
                handle.clone(),
            ));
            let session_service = Arc::new(SessionService::new(
                env_repo.clone(),
                ins_repo.clone(),
                profile_service.clone(),
                paths.clone(),
                activity.clone(),
            ));
            let app_version = handle.package_info().version.to_string();
            // 常驻诊断（M6）：实例级 watcher 注册表，仅作诊断查询面。
            // 须先于 reconciler 构造——starting 超时补置 running 的兜底路径也要挂 watcher
            let diagnostics = Arc::new(DiagnosticsService::new(
                ins_repo.clone(),
                app_version.clone(),
            ));
            let reconciler = Arc::new(Reconciler::new(
                ins_repo.clone(),
                process.clone(),
                proxies.clone(),
                activity.clone(),
                session_service.clone(),
                diagnostics.clone(),
            ));
            let extension_service = Arc::new(ExtensionService::new(
                Arc::new(ExtensionRepository::new(service_pool.clone())),
                env_repo.clone(),
                ins_repo.clone(),
                Arc::new(ExtensionConfigRepository::new(service_pool.clone())),
                settings_service.clone(),
                paths.root.clone(),
                handle
                    .path()
                    .resource_dir()
                    .map_err(|e| AppError::internal(format!("resource_dir 不可用: {e}")))?,
            ));
            // 内置 system 扩展同步：目录自动发现注册 + prune 已移除目录（幂等）
            extension_service.sync_system_extensions()?;
            let keep_alive = Arc::new(KeepAliveWatcher::new(
                ins_repo.clone(),
                process.clone(),
                activity.clone(),
            ));
            // CLI 健康检查：聚合仓储计数与路径探测，仓储以 Arc 直传（服务层不反向依赖其他服务）；
            // 扩展面经 ExtensionService（status 惰性刷新，与 extension list / doctor 同口径）；
            // env_repo 随后 move 进 InstanceService，必须在此之前装配
            // page 控制：实例级常驻 CDP 连接 + per-tab ref/对话框状态。
            // 连接惰性建立（首次 page 命令时），无构造期副作用
            let page = Arc::new(PageService::new(ins_repo.clone()));
            let health = Arc::new(HealthService::new(
                pool.clone(),
                chrome.clone(),
                paths.clone(),
                env_repo.clone(),
                ins_repo.clone(),
                extension_service.clone(),
                app_version,
                tunnel.clone(),
            ));
            let env_service = Arc::new(EnvironmentService::new(
                env_repo.clone(),
                ins_repo.clone(),
                reconciler.clone(),
                profile_service.clone(),
                session_service.clone(),
                Arc::new(ExtensionConfigRepository::new(service_pool.clone())),
                activity.clone(),
                keep_alive.clone(),
                paths.clone(),
            ));
            let instance_service = Arc::new(InstanceService::new(
                env_repo,
                ins_repo.clone(),
                chrome.clone(),
                process,
                proxies,
                proxy_set_repo.clone(),
                reconciler.clone(),
                profile_service.clone(),
                session_service.clone(),
                activity.clone(),
                keep_alive.clone(),
                extension_service.clone(),
                diagnostics.clone(),
                Arc::new(ExtensionConfigRepository::new(service_pool.clone())),
                settings_service.clone(),
                paths.clone(),
                page.clone(),
            ));

            // 打破 Arc 循环：watcher 通过 Weak 回引服务执行重启
            keep_alive.set_service(Arc::downgrade(&instance_service));
            if let Err(e) = instance_service.apply_upstream_proxy(&initial_upstream) {
                tracing::warn!("应用上游代理设置失败（按直连继续）: {e}");
            }

            // 启动全量对账
            // 登录浏览器不在 instances 表，单独 reattach
            tauri::async_runtime::block_on(reconciler.reconcile_all());
            keep_alive.scan_register();
            // 孤儿物化目录对账（删除编排补齐前的历史残留，一次清）
            instance_service.prune_orphan_generated_extensions();
            // 旧版 CfT 内核目录（~150MB+）清理：0.8.0 起内核换系统 Chrome，不再需要
            // 升级瞬间若还有 0.7.x 内核实例在跑，这次不删（见 prune_legacy_kernel_dir）
            let legacy_alive = instance_service.legacy_kernel_instances_alive(&paths.root.join("kernel"));
            if prune_legacy_kernel_dir(&paths.root, legacy_alive) {
                tracing::info!("已清理旧版 Chrome for Testing 内核目录");
            }
            // 存活实例重挂常驻诊断 watcher（应用重启丢进程内 registry）
            instance_service.reattach_diagnostics_watchers();
            // 存活实例重挂代理（Chrome 仍指向 --proxy-server 端口，代理不在则全部请求失败）。
            // 按 DB 快照起代理、不做网络 I/O（窗口/托盘/API 的出现不依赖 hosts 源可达），
            // 最新规则由它在后台刷新 + 热更新收敛
            tauri::async_runtime::block_on(Arc::clone(&instance_service).reattach_proxies());
            // Capturing 卡死状态恢复（mark_capturing 与 mark_ready 之间崩溃遗留）
            profile_service.recover_stale_capturing();

            // 自启模式（--hidden）→ 启动即隐藏主窗口，仅托盘常驻
            if std::env::args().any(|a| a == "--hidden") {
                if let Some(main) = handle.get_webview_window("main") {
                    let _ = main.hide();
                    tracing::info!("自启模式：主窗口已隐藏，仅托盘常驻");
                }
            }

            // hide-to-tray（主窗口关闭 = 隐藏，Quit 仅在托盘菜单）
            let app_settings = settings::load(&paths.root);
            if let Some(main) = handle.get_webview_window("main") {
                let minimize_to_tray = app_settings.minimize_to_tray;
                let win = main.clone();
                main.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        if minimize_to_tray {
                            api.prevent_close();
                            let _ = win.hide();
                            tracing::info!("主窗口已隐藏到托盘（config.minimize_to_tray=true）");
                        }
                    }
                });
            }

            // 托盘（菜单数据走服务层对账路径，事件驱动防抖重建）。
            // 降级：托盘不可用（如 Linux 无 AppIndicator 环境）时主窗口入口不丢，应用照常运行
            handle.manage(TrayState {
                env_service: env_service.clone(),
                instance_service: instance_service.clone(),
            });
            if let Err(e) = tray::init(&handle) {
                tracing::warn!("托盘初始化失败（降级为主窗口入口，不影响其他功能）: {e}");
            }

            // Popover 窗口（隐藏常驻，JS 持续轮询保证弹出即最新；点击托盘图标时定位显示）。
            // 原生 Popover 材质（NSVisualEffectView）+ radius 圆角：CSS backdrop-blur 在透明窗上
            // 渲染不稳定，改用系统材质；shadow 关闭消除透明圆角处的黑边
            let popover = tauri::webview::WebviewWindowBuilder::new(
                &handle,
                tray::POPOVER_LABEL,
                WebviewUrl::App("index.html#/popover".into()),
            )
            .title("Chrome Host")
            .inner_size(380.0, 540.0)
            .resizable(false)
            .decorations(false)
            .transparent(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .visible(false)
            .shadow(false)
            .on_page_load(|_window, payload| {
                if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                    tracing::info!("popover webview 加载完成");
                }
            })
            .effects(
                tauri::window::EffectsBuilder::new()
                    .effect(tauri::window::Effect::Popover)
                    .radius(12.0)
                    .build(),
            )
            .build()?;
            {
                let pop = popover.clone();
                popover.on_window_event(move |event| {
                    if let tauri::WindowEvent::Focused(false) = event {
                        #[cfg(target_os = "windows")]
                        tray::record_popover_hidden();
                        let _ = pop.hide(); // 失焦自动隐藏
                    }
                });
            }

            // Agent API（axum，127.0.0.1:17890；端口占用时降级禁用）
            // （自愈放在启动收尾：失败仅记日志，不阻塞主流程）
            startup_self_heal(&handle);

            // 远程接入：按持久化配置收敛隧道（apply 幂等；disabled 时仅记录状态，
            // 不启动监督任务）。托盘常驻（--hidden）模式下同样生效。
            // 读配置须在 settings_service move 进 ApiState 之前
            let settings_view = settings_service.get()?;
            tunnel.apply(
                settings_view.remote_access_enabled,
                &settings_view.remote_access_ssh_target,
            );

            let api_state = ApiState {
                env_service,
                instance_service,
                profile_service,
                session_service,
                settings_service,
                extension_service,
                proxy_set_service: Arc::new(ProxySetService::new(proxy_set_repo)),
                diagnostics,
                page,
                activity,
                health,
                chrome,
                tunnel: tunnel.clone(),
                sessions: sessions.clone(),
            };
            tauri::async_runtime::spawn({
                let state = api_state.clone();
                async move {
                    let started = api::server::serve(state).await;
                    if !started {
                        tracing::warn!("Agent API 未启动，可在释放端口后重启应用");
                    }
                }
            });
            tauri::async_runtime::spawn({
                let state = api_state;
                async move {
                    let started = api::server::serve_remote(state).await;
                    if !started {
                        tracing::warn!(
                            "远程接入监听器（17891）未启动，远程访问不可用；本地功能不受影响"
                        );
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            infrastructure::cli_tool::cli_tool_status,
            infrastructure::cli_tool::cli_tool_install,
            infrastructure::cli_tool::cli_tool_uninstall,
            remote_cli::remote_cli_probe,
            remote_cli::remote_cli_install,
            remote_cli::remote_cli_sync_token,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // 退出钩子：ExitRequested（含托盘 Quit）→ 同步终止隧道子进程。
    // 必须显式杀：进程退出不连带杀独立进程组的子进程，孤儿 ssh 会持续占用
    // 目标机转发端口，下次启动 ExitOnForwardFailure 必然死循环（方案 §4.6）
    let tunnel_slot = tunnel_slot;
    app.run(move |_app_handle, event| {
        if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
            tracing::info!("应用退出：终止远程接入隧道");
            if let Some(tunnel) = tunnel_slot.get() {
                tunnel.shutdown();
            }
        }
    });
}
