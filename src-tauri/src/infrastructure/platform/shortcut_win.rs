//! Windows 任务栏辨识（仅 `cfg(windows)`）：
//! 1. 写环境色标 ICO 到 `<root>/icons/<ins_id>.ico`；
//! 2. 启动后轮询该 pid 的顶层窗口，用 `WM_SETICON` 设置大/小窗口图标。
//!
//! 历史版本还会用 PowerShell COM 写开始菜单 `.lnk`（AppUserModelID 归组）。该路径在
//! Windows 上每次启动实例都会拉起 powershell.exe，用户实测在默认终端/隐藏标志失效时
//! 反复弹出 PowerShell 窗口（打开应用/启动实例时尤其明显，应用几乎不可用），且该归组
//! 效果依赖 Windows/Chrome 行为、从未在真机验证——已整体移除，改为零子进程的原生
//! ICO + `WM_SETICON`；Profile 名/主题色/内置角标等其它辨识手段不受影响。
//!
//! 全部 best-effort：失败仅 warn，不阻断实例启动。

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible, LoadImageW, SendMessageW,
    ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_LOADFROMFILE, WM_SETICON,
};

use crate::infrastructure::platform::badge_icon;

/// ICO 落盘路径：`<root>/icons/<ins_id>.ico`
pub fn ico_path(root: &Path, ins_id: &str) -> PathBuf {
    root.join("icons")
        .join(format!("{}.ico", sanitize_file_name(ins_id)))
}

/// 文件名安全化：Windows 禁用字符替换为 `_`，并截断防超长
fn sanitize_file_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').trim();
    let name: String = trimmed.chars().take(120).collect();
    if name.is_empty() {
        "instance".to_string()
    } else {
        name
    }
}

/// 准备实例辨识产物：写色标 ICO（供启动后 `apply_window_icon` 原生 `WM_SETICON` 使用）。
/// 不再创建开始菜单快捷方式（PowerShell 启动会在 Windows 上弹控制台窗口，已移除）。
/// 返回 ICO 路径；写 ICO 失败返回 None。
pub fn prepare_instance_shortcut(
    root: &Path,
    ins_id: &str,
    _display_name: &str,
    rgb: (u8, u8, u8),
) -> Option<PathBuf> {
    let ico = ico_path(root, ins_id);
    if let Some(parent) = ico.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("[identity] 创建图标目录失败（跳过色标图标）: {e}");
            return None;
        }
    }
    if let Err(e) = std::fs::write(&ico, badge_icon::build_badge_ico(rgb)) {
        tracing::warn!("[identity] 写色标 ICO 失败: {e}");
        return None;
    }
    Some(ico)
}

struct EnumCtx {
    pid: u32,
    hwnd: HWND,
}

unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut EnumCtx);
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == ctx.pid && IsWindowVisible(hwnd) != 0 {
        ctx.hwnd = hwnd;
        return 0; // 找到即停
    }
    1
}

fn find_visible_window(pid: u32) -> HWND {
    let mut ctx = EnumCtx {
        pid,
        hwnd: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(enum_window_cb), &mut ctx as *mut EnumCtx as LPARAM);
    }
    ctx.hwnd
}

/// 启动后延迟轮询目标 pid 的顶层窗口并设置大/小窗口图标（best-effort，独立线程）。
pub fn apply_window_icon(pid: u32, ico: &Path) {
    if ico.to_string_lossy().is_empty() || !ico.is_file() {
        return;
    }
    let path = ico.to_path_buf();
    let spawn = std::thread::Builder::new()
        .name(format!("win-icon-{pid}"))
        .spawn(move || {
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            for _ in 0..15 {
                std::thread::sleep(Duration::from_millis(400));
                let hwnd = find_visible_window(pid);
                if hwnd.is_null() {
                    continue; // 窗口尚未创建（Chrome 启动中）
                }
                let hicon = unsafe {
                    LoadImageW(
                        std::ptr::null_mut(),
                        wide.as_ptr(),
                        IMAGE_ICON,
                        0,
                        0,
                        LR_LOADFROMFILE,
                    )
                };
                if hicon.is_null() {
                    tracing::warn!("[identity] LoadImageW 加载色标 ICO 失败: {}", path.display());
                    return;
                }
                unsafe {
                    SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, hicon as LPARAM);
                    SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, hicon as LPARAM);
                }
                tracing::debug!("[identity] 窗口图标已设置: pid={pid}");
                return;
            }
            tracing::debug!("[identity] 未在超时内找到 pid={pid} 的可见窗口（跳过窗口图标）");
        });
    if let Err(e) = spawn {
        tracing::warn!("[identity] 启动窗口图标线程失败（忽略）: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_file_name_strips_forbidden_chars() {
        assert_eq!(sanitize_file_name("staging · Chrome #1"), "staging · Chrome #1");
        assert_eq!(sanitize_file_name("a/b\\c:d*e?f\"g<h>i|j"), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(sanitize_file_name("  ..  "), "instance");
    }
}
