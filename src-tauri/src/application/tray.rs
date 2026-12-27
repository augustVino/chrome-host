//! 托盘：菜单栏常驻入口 + macOS Popover 宿主。
//!
//! 纪律：托盘不直接操作进程，所有动作映射回服务层；
//! 菜单刷新由服务层事件驱动（instance-*/environment-*/login-profile-changed），500ms 防抖整体重建。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::menu::{MenuBuilder, SubmenuBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition};
#[cfg(target_os = "windows")]
use tauri::WebviewWindow;
use tauri::Listener;
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::application::environment_service::EnvironmentService;
use crate::application::instance_service::InstanceService;
use crate::domain::instance::{Instance, InstanceStatus};
use crate::error::AppError;

pub const TRAY_ID: &str = "main";
pub const POPOVER_LABEL: &str = "popover";

const REBUILD_DEBOUNCE_MS: u64 = 500;

/// 托盘动作所需的只读服务集合（managed state）
pub struct TrayState {
    pub env_service: Arc<EnvironmentService>,
    pub instance_service: Arc<InstanceService>,
}

/// 重建请求代数：每次事件 +1；worker 以「重建前后代数是否变化」判断期间有无新事件
static REBUILD_REVISION: AtomicU64 = AtomicU64::new(0);
/// 是否已有重建 worker 在跑（保证不并发重建）
static REBUILD_RUNNING: AtomicBool = AtomicBool::new(false);

/// Popover 上次上报的内容高度（显示前预设窗口尺寸，减少弹出后的跳变）
static LAST_POPOVER_HEIGHT: Mutex<f64> = Mutex::new(540.0);

/// 实例二级菜单动作表（纯映射，顺序即展示顺序）：
/// running → 聚焦/重启/复制 CDP/停止；starting → 停止；
/// stopped/error/crashed/created → 启动；stopping → 无可执行动作（调用方放灰置占位项）。
/// 删除含二次确认且属低频高危，不进托盘菜单，仍走主窗口的显式确认流程。
fn instance_actions(status: InstanceStatus) -> Vec<(&'static str, &'static str)> {
    match status {
        InstanceStatus::Running => vec![
            ("focus", "聚焦"),
            ("restart", "重启"),
            ("cdp", "复制 CDP"),
            ("stop", "停止"),
        ],
        InstanceStatus::Starting => vec![("stop", "停止")],
        InstanceStatus::Stopping => Vec::new(),
        InstanceStatus::Stopped
        | InstanceStatus::Error
        | InstanceStatus::Crashed
        | InstanceStatus::Created => vec![("start", "启动")],
    }
}

/// 实例菜单标题：有自定义名时显示「名称 · #序号」，无则显示「Chrome #序号」；
/// 序号与主窗口/Popover 的 Chrome #N 一一对应，可互相索引。前置存活标记 ●/○。
fn instance_label(ins: &Instance, index: usize) -> String {
    let seq = index + 1;
    let base = match ins.name.as_deref() {
        Some(n) if !n.is_empty() => format!("{n} · #{seq}"),
        _ => format!("Chrome #{seq}"),
    };
    let dot = if ins.status.is_alive_status() { '●' } else { '○' };
    format!("{dot} {base}")
}

/// Windows：popover 因失焦自动隐藏的时刻。点击托盘图标收起时，按下先触发失焦隐藏、
/// 松开才到达托盘 Click(Up)；toggle_popover 在短窗口内收到点击视为「收起」而非重新打开。
#[cfg(target_os = "windows")]
static POPOVER_HIDDEN_AT: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);
/// Windows：本次左键按下的时刻（区分「本次按下收起」与「刚隐藏又点击」）
#[cfg(target_os = "windows")]
static POPOVER_PRESS_AT: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);
#[cfg(target_os = "windows")]
const POPOVER_TOGGLE_GRACE: Duration = Duration::from_millis(300);

/// 记录 popover 因失焦自动隐藏（main.rs 失焦回调调用，仅 Windows）。
#[cfg(target_os = "windows")]
pub fn record_popover_hidden() {
    if let Ok(mut at) = POPOVER_HIDDEN_AT.lock() {
        *at = Some(std::time::Instant::now());
    }
}

/// 记录托盘图标左键按下（仅 Windows）：长按后松开也按本次按下收起。
#[cfg(target_os = "windows")]
pub fn record_popover_press() {
    if let Ok(mut at) = POPOVER_PRESS_AT.lock() {
        *at = Some(std::time::Instant::now());
    }
}

/// 启动时构建托盘 + 注册事件桥。幂等保护：仅允许调用一次（main.rs setup 顺序保证）。
pub fn init(app: &AppHandle) -> Result<(), AppError> {
    // 数据就绪后首建菜单（init 在 reconcile_all 之后调用）
    schedule_rebuild(app);

    let tray = TrayIconBuilder::with_id(TRAY_ID)
        .icon(app.default_window_icon().expect("bundle 图标存在").clone())
        .tooltip("Chrome Host")
        .show_menu_on_left_click(false) // macOS 左键弹 Popover，右键出菜单
        .on_menu_event(|app, event| {
            let id = event.id().as_ref().to_string();
            dispatch_menu_action(app, &id);
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Down,
                ..
            } => {
                #[cfg(target_os = "windows")]
                record_popover_press();
            }
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => {
                if let Err(e) = toggle_popover(tray.app_handle()) {
                    tracing::warn!("托盘点击处理失败: {e}");
                }
            }
            _ => {}
        })
        .build(app)
        .map_err(|e| AppError::internal(format!("托盘构建失败: {e}")))?;

    // 事件桥：服务层 emit 的业务事件 → 防抖重建菜单
    let handle = app.clone();
    app.listen_any("instance-created", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("instance-started", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("instance-stopped", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("instance-error", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("instance-crashed", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("instance-deleted", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("environment-created", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("environment-updated", move |_| schedule_rebuild(&handle));
    let handle = app.clone();
    app.listen_any("environment-deleted", move |_| schedule_rebuild(&handle));

    // Popover 高度自适应：前端实测内容高度后上报，Rust 侧执行 set_size
    // （尺寸调整收敛在后端，避免前端权限/时序问题；宽限范围与前端常量一致）
    let handle = app.clone();
    app.listen_any("popover-height", move |event| {
        tracing::debug!("popover-height 事件: {}", event.payload());
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(event.payload()) else {
            return;
        };
        let Some(height) = payload["height"].as_f64() else {
            return;
        };
        let clamped = height.clamp(280.0, 540.0);
        if let Ok(mut last) = LAST_POPOVER_HEIGHT.lock() {
            *last = clamped;
        }
        let Some(pop) = handle.get_webview_window(POPOVER_LABEL) else {
            return;
        };
        let scale = pop.scale_factor().unwrap_or(1.0) as f64;
        let current = pop.outer_size().unwrap_or_default().to_logical::<f64>(scale);
        if (current.height - clamped).abs() < 1.0 {
            return; // 高度未变，跳过重复 set_size
        }
        match pop.set_size(LogicalSize::new(380.0, clamped)) {
            Ok(()) => {
                tracing::info!("popover 高度自适应: {:.0} → {:.0}", current.height, clamped);
                #[cfg(target_os = "windows")]
                if pop.is_visible().unwrap_or(false) {
                    position_popover_windows(&handle, &pop);
                }
            }
            Err(e) => tracing::warn!("popover 高度调整失败: {e}"),
        }
    });

    tracing::info!("托盘已就绪");
    let _ = tray; // TrayIcon 由 app 持有（tray_by_id 可取回）
    Ok(())
}

/// 菜单动作分发（同步上下文）：异步动作 spawn 到 runtime，失败仅留痕不阻塞 UI。
fn dispatch_menu_action(app: &AppHandle, id: &str) {
    let (action, target) = id.split_once(':').unwrap_or((id, ""));
    let st = app.state::<TrayState>();
    match action {
        "new" => {
            let svc = st.instance_service.clone();
            let env_id = target.to_string();
            tauri::async_runtime::spawn(async move {
                match svc.create(&env_id, None).await {
                    Ok(_) => tracing::info!("托盘新建实例成功: env={env_id}"),
                    Err(e) => tracing::warn!("托盘新建实例失败: {e}"),
                }
            });
        }
        "focus" => {
            let svc = st.instance_service.clone();
            let ins_id = target.to_string();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = svc.focus(&ins_id).await {
                    tracing::warn!("托盘唤出实例失败: {e}");
                }
            });
        }
        "stop" => {
            let svc = st.instance_service.clone();
            let ins_id = target.to_string();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = svc.stop(&ins_id).await {
                    tracing::warn!("托盘停止实例失败: {e}");
                }
            });
        }
        "start" => {
            let svc = st.instance_service.clone();
            let ins_id = target.to_string();
            tauri::async_runtime::spawn(async move {
                match svc.start(&ins_id).await {
                    Ok(_) => tracing::info!("托盘启动实例成功: {ins_id}"),
                    Err(e) => tracing::warn!("托盘启动实例失败: {e}"),
                }
            });
        }
        "restart" => {
            let svc = st.instance_service.clone();
            let ins_id = target.to_string();
            tauri::async_runtime::spawn(async move {
                match svc.restart(&ins_id).await {
                    Ok(_) => tracing::info!("托盘重启实例成功: {ins_id}"),
                    Err(e) => tracing::warn!("托盘重启实例失败: {e}"),
                }
            });
        }
        "cdp" => {
            let svc = st.instance_service.clone();
            let ins_id = target.to_string();
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                match svc.get_cdp(&ins_id).await {
                    Ok(cdp) => match handle.clipboard().write_text(cdp.http_url.clone()) {
                        Ok(()) => tracing::info!("托盘复制 CDP 成功: {}", cdp.http_url),
                        Err(e) => tracing::warn!("托盘复制 CDP 失败: {e}"),
                    },
                    Err(e) => tracing::warn!("托盘获取 CDP 失败: {e}"),
                }
            });
        }
        "open" => show_main(app),
        "quit" => {
            tracing::info!("托盘 Quit：应用退出");
            app.exit(0);
        }
        _ => {}
    }
}

/// 主窗口唤出（托盘菜单 Open Manager / Popover 底部按钮的兜底路径）
pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// macOS Popover 开关：定位到托盘图标下方并显示；已可见则隐藏。
fn toggle_popover(app: &AppHandle) -> Result<(), AppError> {
    let Some(pop) = app.get_webview_window(POPOVER_LABEL) else {
        return Err(AppError::internal("popover 窗口不存在"));
    };
    if pop.is_visible().unwrap_or(false) {
        let _ = pop.hide();
        return Ok(());
    }
    // 显示前按上次高度预设，避免"先 540 再收缩"的跳变（内容高度由前端实测上报）
    let last = LAST_POPOVER_HEIGHT.lock().map(|l| *l).unwrap_or(540.0);
    if (last - 540.0).abs() >= 1.0 {
        let _ = pop.set_size(LogicalSize::new(380.0, last));
    }
    // 定位：水平居中于托盘图标、顶部贴图标下缘，左右 clamp 留 8px 边距
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(tray) = app.tray_by_id(TRAY_ID) {
            if let Ok(Some(rect)) = tray.rect() {
                let size = pop.outer_size().unwrap_or(tauri::PhysicalSize::new(380, 540));
                // tray rect 可能是 Physical 或 Logical，统一换算成物理坐标
                let scale = pop.scale_factor().unwrap_or(1.0) as f64;
                let (rx, ry, rw, rh) = match (rect.position, rect.size) {
                    (tauri::Position::Physical(p), tauri::Size::Physical(s)) => {
                        (p.x as f64, p.y as f64, s.width as f64, s.height as f64)
                    }
                    (tauri::Position::Logical(p), tauri::Size::Logical(s)) => {
                        (p.x * scale, p.y * scale, s.width * scale, s.height * scale)
                    }
                    _ => return Ok(()), // 混合坐标系不出现在实际平台，保守不定位
                };
                let mut x = rx + (rw - size.width as f64) / 2.0;
                let y = ry + rh + 6.0;
                if let Ok(Some(monitor)) = pop.current_monitor() {
                    let mw = monitor.size().width as f64;
                    x = x.clamp(8.0, (mw - size.width as f64 - 8.0).max(8.0));
                }
                let _ = pop.set_position(PhysicalPosition::new(x as i32, y as i32));
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        // 失焦刚隐藏又收到点击（按下先失焦、松开才 Click(Up)）：视为收起，不再打开。
        // 用按下时刻判断：无论按住多久，只要隐藏发生在本次按下附近，都算本次点击收起
        if let Ok(mut at) = POPOVER_HIDDEN_AT.lock() {
            let hidden = at.take();
            let press = POPOVER_PRESS_AT.lock().ok().and_then(|mut p| p.take());
            if let Some(t) = hidden {
                let pressed_during = press
                    .is_some_and(|p| t + Duration::from_millis(100) >= p);
                if pressed_during || t.elapsed() < POPOVER_TOGGLE_GRACE {
                    return Ok(());
                }
            }
        }
        position_popover_windows(app, &pop);
    }
    let _ = pop.show();
    let _ = pop.set_focus();
    Ok(())
}

/// Popover 物理坐标计算（纯函数，便于跨平台单测）：
/// 图标在工作区下半部则向上弹，否则向下弹，最后夹到工作区内。
/// 参数均为物理像素：tray / work = (x, y, w, h)，size = (w, h)。
#[cfg(any(target_os = "windows", test))]
fn popover_origin(
    tray: (f64, f64, f64, f64),
    size: (f64, f64),
    work: (f64, f64, f64, f64),
) -> (f64, f64) {
    const GAP: f64 = 6.0;
    const MARGIN: f64 = 8.0;
    let (tx, ty, tw, th) = tray;
    let (w, h) = size;
    let (wx, wy, ww, wh) = work;
    let x = tx + (tw - w) / 2.0;
    let y = if ty + th / 2.0 > wy + wh / 2.0 {
        ty - h - GAP
    } else {
        ty + th + GAP
    };
    let fit = |v: f64, lo: f64, len: f64, s: f64| v.min(lo + len - s - MARGIN).max(lo + MARGIN);
    (fit(x, wx, ww, w), fit(y, wy, wh, h))
}

/// Windows popover 定位：按托盘所在显示器工作区弹在图标上方/下方并夹在工作区内。
/// Windows 托盘 rect 来自 tray-icon，为物理像素（Logical 仅作兜底）。
#[cfg(target_os = "windows")]
fn position_popover_windows(app: &AppHandle, pop: &WebviewWindow) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let Ok(Some(rect)) = tray.rect() else {
        return;
    };
    let fallback_scale = pop.scale_factor().unwrap_or(1.0) as f64;
    let (tx, ty, tw, th) = match (rect.position, rect.size) {
        (tauri::Position::Physical(p), tauri::Size::Physical(s)) => {
            (p.x as f64, p.y as f64, s.width as f64, s.height as f64)
        }
        (tauri::Position::Logical(p), tauri::Size::Logical(s)) => (
            p.x * fallback_scale,
            p.y * fallback_scale,
            s.width * fallback_scale,
            s.height * fallback_scale,
        ),
        _ => return,
    };
    let cx = tx + tw / 2.0;
    let cy = ty + th / 2.0;
    let monitor = app
        .monitor_from_point(cx, cy)
        .ok()
        .flatten()
        .or_else(|| app.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else {
        return;
    };
    let area = monitor.work_area();
    let work = (
        area.position.x as f64,
        area.position.y as f64,
        area.size.width as f64,
        area.size.height as f64,
    );
    // 窗口当前物理尺寸是在原屏幕缩放下得到的；移到目标屏后系统会按目标屏缩放调整物理尺寸，
    // 先换回逻辑尺寸再乘目标屏 scale_factor，否则跨不同 DPI 屏会按错误高度夹紧而越界
    let target_scale = monitor.scale_factor();
    let target_scale = if target_scale > 0.0 { target_scale } else { fallback_scale };
    let base_scale = if fallback_scale > 0.0 { fallback_scale } else { 1.0 };
    let (lw, lh) = pop
        .outer_size()
        .map(|s| (s.width as f64 / base_scale, s.height as f64 / base_scale))
        .unwrap_or((380.0, 540.0));
    let size = (lw * target_scale, lh * target_scale);
    let (x, y) = popover_origin((tx, ty, tw, th), size, work);
    let _ = pop.set_position(PhysicalPosition::new(x as i32, y as i32));
}

/// 防抖调度：事件只递增代数；worker 起来后固定等 500ms 再重建一次（固定延迟，非 trailing-edge），
/// 重建期间到达的事件（代数变化）触发再一轮，不丢也不并发（旧实现把标志清在重建之前，
/// 重建耗时 >500ms 时会并发多次 set_menu，且注释承诺的「500ms 内只重建一次」不成立）
fn schedule_rebuild(app: &AppHandle) {
    REBUILD_REVISION.fetch_add(1, Ordering::SeqCst);
    if REBUILD_RUNNING.swap(true, Ordering::SeqCst) {
        return; // 已有 worker：它会在重建后比对代数决定是否再来一轮
    }
    let a = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut seen;
        loop {
            tokio::time::sleep(Duration::from_millis(REBUILD_DEBOUNCE_MS)).await;
            seen = REBUILD_REVISION.load(Ordering::SeqCst);
            if let Err(e) = rebuild_menu(&a).await {
                tracing::warn!("托盘菜单刷新失败: {e}");
            }
            if REBUILD_REVISION.load(Ordering::SeqCst) == seen {
                break; // 重建期间没有新事件
            }
        }
        REBUILD_RUNNING.store(false, Ordering::SeqCst);
        // 退出窗口期（上面比对之后、标志清零之前）到达的事件会被 running=true 挡下，补一次调度
        if REBUILD_REVISION.load(Ordering::SeqCst) != seen {
            schedule_rebuild(&a);
        }
    });
}

/// 整体重建菜单（实例量级小，重建成本可忽略，计划 ）。
/// 数据走服务层对账路径（list_summary / list_by_env），与 UI 同源。
pub async fn rebuild_menu(app: &AppHandle) -> Result<(), AppError> {
    let st = app.state::<TrayState>();
    let envs = st.env_service.list_summary().await?;

    let mut menu = MenuBuilder::new(app);
    for env in &envs {
        let instances = st.instance_service.list_by_env(&env.environment.id).await?;
        let mut submenu = SubmenuBuilder::new(app, &env.environment.name);
        if instances.is_empty() {
            // 仅空环境（与是否打开无关）提供 New Instance；已有实例（含全停止）走实例二级菜单
            submenu = submenu.text(format!("new:{}", env.environment.id), "New Instance");
        } else {
            for (idx, ins) in instances.iter().enumerate() {
                let label = instance_label(ins, idx);
                let actions = instance_actions(ins.status);
                let mut ins_menu = SubmenuBuilder::new(app, &label);
                if actions.is_empty() {
                    // stopping 等过渡态：灰置占位项，避免空子菜单无法展示
                    let placeholder = tauri::menu::MenuItemBuilder::with_id(
                        format!("noop:{}", ins.id),
                        "停止中…",
                    )
                    .enabled(false)
                    .build(app)
                    .map_err(|e| AppError::internal(format!("托盘子菜单项构建失败: {e}")))?;
                    ins_menu = ins_menu.item(&placeholder);
                } else {
                    for (action, text) in actions {
                        ins_menu = ins_menu.text(format!("{action}:{}", ins.id), text);
                    }
                }
                let ins_sub = ins_menu
                    .build()
                    .map_err(|e| AppError::internal(format!("托盘子菜单构建失败: {e}")))?;
                submenu = submenu.item(&ins_sub);
            }
        }
        let sub = submenu
            .build()
            .map_err(|e| AppError::internal(format!("托盘子菜单构建失败: {e}")))?;
        menu = menu.item(&sub);
    }
    if !envs.is_empty() {
        menu = menu.item(
            &tauri::menu::PredefinedMenuItem::separator(app).map_err(|e| AppError::internal(e.to_string()))?,
        );
    }
    let menu = menu
        .text("open", "Open Manager")
        .text("quit", "Quit")
        .build()
        .map_err(|e| AppError::internal(format!("托盘菜单构建失败: {e}")))?;

    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        tray.set_menu(Some(menu))
            .map_err(|e| AppError::internal(format!("托盘菜单替换失败: {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{instance_actions, instance_label, popover_origin};
    use crate::domain::instance::{Instance, InstanceStatus};

    fn ins(status: InstanceStatus, name: Option<&str>) -> Instance {
        Instance {
            id: "ins_test".into(),
            name: name.map(|s| s.to_string()),
            environment_id: "env_test".into(),
            login_profile_id: None,
            profile_dir: String::new(),
            pid: None,
            cdp_port: None,
            proxy_port: None,
            color: None,
            proxy_set_id: None,
            status,
            host_rules: None,
            browser_version: None,
            started_at: None,
            stopped_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn running_instance_actions_order() {
        let actions = instance_actions(InstanceStatus::Running);
        let keys: Vec<&str> = actions.iter().map(|(a, _)| *a).collect();
        assert_eq!(keys, vec!["focus", "restart", "cdp", "stop"]);
    }

    #[test]
    fn starting_only_offers_stop() {
        assert_eq!(instance_actions(InstanceStatus::Starting), vec![("stop", "停止")]);
    }

    #[test]
    fn stopping_has_no_actions() {
        assert!(instance_actions(InstanceStatus::Stopping).is_empty());
    }

    #[test]
    fn inactive_instances_only_offer_start() {
        for status in [
            InstanceStatus::Stopped,
            InstanceStatus::Error,
            InstanceStatus::Crashed,
            InstanceStatus::Created,
        ] {
            assert_eq!(instance_actions(status), vec![("start", "启动")], "{status:?}");
        }
    }

    #[test]
    fn instance_label_combines_custom_name_with_sequence_and_status_dot() {
        assert_eq!(instance_label(&ins(InstanceStatus::Running, None), 0), "● Chrome #1");
        assert_eq!(instance_label(&ins(InstanceStatus::Stopped, None), 2), "○ Chrome #3");
        assert_eq!(
            instance_label(&ins(InstanceStatus::Starting, Some("工作")), 2),
            "● 工作 · #3"
        );
        assert_eq!(instance_label(&ins(InstanceStatus::Error, Some("")), 1), "○ Chrome #2");
    }

    const WORK: (f64, f64, f64, f64) = (0.0, 0.0, 1920.0, 1040.0);

    #[test]
    fn pops_up_when_tray_at_bottom() {
        // 底部任务栏图标（位于工作区下方）：向上弹；结果需夹在工作区内（不再越界）
        let (_, y) = popover_origin((900.0, 1050.0, 24.0, 24.0), (380.0, 540.0), WORK);
        assert_eq!(y, 1040.0 - 540.0 - 8.0);
    }

    #[test]
    fn pops_up_above_tray_within_work_area() {
        // 工作区足够高时，直接贴在图标上方（间隔 6）
        let work = (0.0, 0.0, 1920.0, 1080.0);
        let (_, y) = popover_origin((900.0, 1050.0, 24.0, 24.0), (380.0, 540.0), work);
        assert_eq!(y, 1050.0 - 540.0 - 6.0);
    }

    #[test]
    fn pops_down_when_tray_at_top() {
        let (_, y) = popover_origin((900.0, 4.0, 24.0, 24.0), (380.0, 540.0), WORK);
        assert_eq!(y, 4.0 + 24.0 + 6.0);
    }

    #[test]
    fn clamps_inside_work_area_with_margin() {
        // 贴左边缘 → x 夹到边距 8；贴右边缘 → 右边留 8
        let (x, _) = popover_origin((0.0, 1050.0, 24.0, 24.0), (380.0, 540.0), WORK);
        assert_eq!(x, 8.0);
        let (x, _) = popover_origin((1900.0, 1050.0, 24.0, 24.0), (380.0, 540.0), WORK);
        assert_eq!(x, 1920.0 - 380.0 - 8.0);
    }

    #[test]
    fn respects_negative_monitor_origin() {
        // 左侧副屏原点为负：工作区内夹紧不能回到主屏坐标
        let work = (-1920.0, 0.0, 1920.0, 1040.0);
        let (x, _) = popover_origin((-1930.0, 1050.0, 24.0, 24.0), (380.0, 540.0), work);
        assert_eq!(x, -1920.0 + 8.0);
    }

    #[test]
    fn oversized_popover_clamps_to_work_area_margin() {
        // 窗口比工作区高：结果仍落在工作区左上边距（不出现负值溢出）
        let work = (0.0, 0.0, 1920.0, 300.0);
        let (_, y) = popover_origin((0.0, 1050.0, 24.0, 24.0), (380.0, 540.0), work);
        assert_eq!(y, 8.0);
    }
}
