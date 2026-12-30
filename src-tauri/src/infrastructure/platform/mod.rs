//! 平台差异：窗口唤出（focus 的 CDP 失败失败回退路径）
//!          + 进程重关联扫描（reconcile 判死前的 pid 漂移修正）
//!          + 开机自启 plist 自愈（autostart）

mod autostart;
pub mod badge_icon;

#[cfg(target_os = "windows")]
pub mod shortcut_win;

#[cfg(target_os = "windows")]
pub(crate) mod win32;

#[cfg_attr(debug_assertions, allow(unused_imports))] // 仅 release 由 main.rs 使用
pub use autostart::heal_stale_plist;

use std::path::Path;

use crate::error::AppError;

/// 把 pid 对应进程的主窗口带到前台（focus 的 CDP 失败回退路径）。
/// macOS 用 AXRaise；Windows/Linux 为 best-effort，失败仅报错不 panic。
pub fn bring_to_front(pid: u32) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        // AXRaise 可把最小化窗口弹回，且不需要辅助功能写权限；逐窗 try，失败静默
        let script = format!(
            r#"tell application "System Events"
  set p to first process whose unix id is {pid}
  repeat with w in windows of p
    try
      perform action "AXRaise" of w
    end try
  end repeat
  set frontmost of p to true
end tell"#
        );
        let output = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()?;
        if !output.status.success() {
            return Err(AppError::internal(format!(
                "唤出窗口失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        // 原生 Win32 唤出（不启动 PowerShell，避免控制台窗口闪出）
        if win32::bring_window_to_front(pid) {
            Ok(())
        } else {
            Err(AppError::internal("唤出窗口失败（未找到该实例的可见窗口）"))
        }
    }

    #[cfg(target_os = "linux")]
    {
        // 优先 wmctrl，回退 xdotool（两者均为 X11 工具，Wayland 下可能不可用）
        for cmd in [
            vec!["wmctrl".to_string(), "-i".to_string(), "-a".to_string(), pid.to_string()],
            vec!["xdotool".to_string(), "windowactivate".to_string(), pid.to_string()],
        ] {
            if let Ok(output) = std::process::Command::new(&cmd[0]).args(&cmd[1..]).output() {
                if output.status.success() {
                    return Ok(());
                }
            }
        }
        Err(AppError::internal(
            "唤出窗口失败（需要 wmctrl 或 xdotool，Wayland 下暂不支持）",
        ))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = pid;
        Err(AppError::internal("当前平台暂不支持窗口唤出"))
    }
}

/// 实例短 ID（文件名/标识符安全）：取 ins_id 的字母数字字符，去掉 `ins` 前缀，取前 8 位。
/// 用于 Windows 快捷方式 AUMID，确定性、无路径字符。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn instance_short_id(ins_id: &str) -> String {
    let alnum: String = ins_id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let body = alnum.strip_prefix("ins").unwrap_or(&alnum);
    let short: String = body.chars().take(8).collect();
    if short.is_empty() {
        "instance".to_string()
    } else {
        short
    }
}

/// 全进程扫描：找命令行包含指定 user-data-dir 的 Chrome 主进程 pid。
/// 用于 pid 漂移重关联（如 Chrome relaunch 换 pid 后，以 profile_dir 重新找到它）。
#[cfg(unix)]
pub fn scan_pid_by_profile(profile_dir: &Path) -> Option<u32> {
    let needle = profile_dir.to_string_lossy().to_string();
    let output = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,command="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        // 主进程特征：含 profile_dir 与 remote-debugging-port，排除 Helper/renderer
        if trimmed.contains(&needle)
            && trimmed.contains("remote-debugging-port")
            && !trimmed.contains("Helper")
            && !trimmed.contains("--type=")
        {
            let pid_str = trimmed.split_whitespace().next()?;
            return pid_str.parse::<u32>().ok();
        }
    }
    None
}

/// Windows 同语义实现：Toolhelp 进程快照 + 原生命令行查询，
/// 过滤特征与 unix 版一致（含 profile_dir + remote-debugging-port，排除 --type= 的子进程）。
#[cfg(target_os = "windows")]
pub fn scan_pid_by_profile(profile_dir: &Path) -> Option<u32> {
    let needle = profile_dir.to_string_lossy();
    let procs = win32::processes().ok()?;
    for p in procs {
        if !p.name.eq_ignore_ascii_case("chrome.exe") {
            continue;
        }
        let Ok(Some(command)) = win32::command_line(p.pid) else {
            continue; // 已退出 / 无权限的进程跳过，不视为命中
        };
        if command.contains(needle.as_ref())
            && command.contains("remote-debugging-port")
            && !command.contains("--type=")
        {
            return Some(p.pid);
        }
    }
    None
}

#[cfg(test)]
mod windows_spawn_guard {
    /// 回归守卫：Windows 运行期不得再启动 PowerShell / taskkill 等控制台辅助程序。
    /// 背景：Windows 11 默认终端 / CREATE_NO_WINDOW 失效场景下，这些进程会反复弹出控制台窗口
    /// （用户实证：打开应用/启动实例时 PowerShell 窗口连续闪出，应用几乎不可用）。
    /// 现全部改为原生 Win32（EnumWindows/PostMessageW/SetForegroundWindow/Shell Link 特性已移除）。
    #[test]
    fn windows_runtime_never_spawns_powershell_or_taskkill() {
        for (name, src) in [
            ("platform/mod.rs", include_str!("mod.rs")),
            ("platform/shortcut_win.rs", include_str!("shortcut_win.rs")),
            ("platform/win32.rs", include_str!("win32.rs")),
            ("process/manager.rs", include_str!("../process/manager.rs")),
        ] {
            // 运行期拼接 needle，避免守卫测试自身的源码命中
            let ps = "powershell";
            let tk = "taskkill";
            let banned = [
                format!("Command::new(\"{ps}\")"),
                format!("hidden_command(\"{ps}\")"),
                format!("win32::{ps}"),
                format!("Command::new(\"{tk}\")"),
                format!("hidden_command(\"{tk}\")"),
                format!("\"{ps}.exe\""),
            ];
            for needle in banned {
                assert!(
                    !src.contains(&needle),
                    "{name} 仍包含被禁止的控制台进程启动：{needle}"
                );
            }
        }
    }
}
