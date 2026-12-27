//! Windows 任务栏/开始菜单辨识（仅 `cfg(windows)`）：
//! 1. 写环境色标 ICO 到 `<root>/icons/<ins_id>.ico`；
//! 2. 用 PowerShell COM 在开始菜单建 `.lnk`（只进开始菜单，不建桌面快捷方式），
//!    写入 `IconLocation` 与 `PKEY_AppUserModel_ID`（`Chrome.{short_id}.Default`），
//!    期望（best-effort）让 Chrome 窗口归到该图标下；
//! 3. 启动后轮询该 pid 的顶层窗口，用 `WM_SETICON` 设置大/小窗口图标。
//!
//! 全部 best-effort：失败仅 warn，不阻断实例启动。AppUserModelID 归组与窗口图标
//! 效果依赖 Windows/Chrome 行为，尚未在 Windows 真机验证（仅保证代码可编译与
//! 失败不阻断）。

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible, LoadImageW, SendMessageW,
    ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_LOADFROMFILE, WM_SETICON,
};

use crate::infrastructure::platform::{badge_icon, win32};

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

/// PowerShell 单引号字符串转义
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 准备实例辨识产物：写 ICO + 创建开始菜单快捷方式（写入 AppUserModelID 属性，
/// 归组为 best-effort，Windows 真机未验证）。
/// 返回 ICO 路径（供后续 `apply_window_icon` 使用）；写 ICO 失败返回 None。
pub fn prepare_instance_shortcut(
    root: &Path,
    ins_id: &str,
    display_name: &str,
    rgb: (u8, u8, u8),
) -> Option<PathBuf> {
    let ico = ico_path(root, ins_id);
    if let Some(parent) = ico.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("[identity] 创建图标目录失败（跳过开始菜单快捷方式）: {e}");
            return None;
        }
    }
    if let Err(e) = std::fs::write(&ico, badge_icon::build_badge_ico(rgb)) {
        tracing::warn!("[identity] 写色标 ICO 失败（跳过开始菜单快捷方式）: {e}");
        return None;
    }

    if let Err(e) = create_start_menu_shortcut(root, ins_id, display_name, &ico) {
        tracing::warn!("[identity] 创建开始菜单快捷方式失败（忽略，后续启动仍带 WM_SETICON 图标）: {e}");
    }
    Some(ico)
}

fn create_start_menu_shortcut(
    root: &Path,
    ins_id: &str,
    display_name: &str,
    ico: &Path,
) -> Result<(), String> {
    let appdata = std::env::var_os("APPDATA")
        .ok_or_else(|| "APPDATA 未设置".to_string())?;
    let programs = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Chrome Host");
    let lnk_name = format!("Chrome Host - {}.lnk", sanitize_file_name(display_name));
    let lnk_path = programs.join(lnk_name);
    let target = std::env::current_exe().map_err(|e| format!("current_exe 失败: {e}"))?;
    let aumid = format!(
        "Chrome.{}.Default",
        crate::infrastructure::platform::instance_short_id(ins_id)
    );

    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$lnkPath = {lnk}
$target = {target}
$icon = {icon}
$aumid = {aumid}
$dir = Split-Path -Parent $lnkPath
if (-not (Test-Path -LiteralPath $dir)) {{ New-Item -ItemType Directory -Force -Path $dir | Out-Null }}
$ws = New-Object -ComObject WScript.Shell
$sc = $ws.CreateShortcut($lnkPath)
$sc.TargetPath = $target
$sc.IconLocation = "$icon,0"
$sc.Save()
$code = @'
using System;
using System.Runtime.InteropServices;

public static class ChromeHostLnk {{
    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    struct PropertyKey {{ public Guid fmtid; public uint pid; }}

    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    struct PropVariant {{ public ushort vt; public ushort r1; public ushort r2; public ushort r3; public IntPtr p; public IntPtr p2; }}

    [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore {{
        void GetCount(out uint count);
        void GetAt(uint index, out PropertyKey key);
        void GetValue(ref PropertyKey key, out PropVariant value);
        void SetValue(ref PropertyKey key, ref PropVariant value);
        void Commit();
    }}

    [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = false)]
    static extern void SHGetPropertyStoreFromParsingName(string path, IntPtr pbc, uint flags, ref Guid iid, out IPropertyStore store);
    [DllImport("propsys.dll", CharSet = CharSet.Unicode, PreserveSig = false)]
    static extern void PSGetPropertyKeyFromName(string name, out PropertyKey key);
    [DllImport("propsys.dll", CharSet = CharSet.Unicode)]
    static extern int InitPropVariantFromString(string value, out PropVariant pv);
    [DllImport("ole32.dll")]
    static extern int PropVariantClear(ref PropVariant pv);

    public static void SetAppUserModelId(string path, string aumid) {{
        Guid iid = new Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99");
        IPropertyStore store;
        SHGetPropertyStoreFromParsingName(path, IntPtr.Zero, 2, ref iid, out store);
        PropertyKey key;
        PSGetPropertyKeyFromName("System.AppUserModel.ID", out key);
        PropVariant pv;
        if (InitPropVariantFromString(aumid, out pv) != 0) throw new Exception("InitPropVariantFromString failed");
        store.SetValue(ref key, ref pv);
        store.Commit();
        PropVariantClear(ref pv);
        Marshal.ReleaseComObject(store);
    }}
}}
'@
Add-Type -TypeDefinition $code -ErrorAction Stop
[ChromeHostLnk]::SetAppUserModelId($lnkPath, $aumid)
"#,
        lnk = ps_quote(&lnk_path.to_string_lossy()),
        target = ps_quote(&target.to_string_lossy()),
        icon = ps_quote(&ico.to_string_lossy()),
        aumid = ps_quote(&aumid),
    );

    // 脚本写临时文件再 -File 执行：避免 -Command 长内联/引号转义问题
    let script_path = root
        .join("icons")
        .join(format!("shortcut-{}.ps1", sanitize_file_name(ins_id)));
    std::fs::write(&script_path, script).map_err(|e| format!("写临时脚本失败: {e}"))?;
    let output = win32::hidden_command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_path)
        .output();
    let _ = std::fs::remove_file(&script_path);
    match output {
        Ok(o) if o.status.success() => {
            tracing::info!("[identity] 开始菜单快捷方式已写入: {}", lnk_path.display());
            Ok(())
        }
        Ok(o) => Err(format!(
            "powershell 退出码 {:?}: {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Err(format!("powershell 启动失败: {e}")),
    }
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
