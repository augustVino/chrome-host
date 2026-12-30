//! Windows 系统调用封装：只处理系统调用本身，不含业务语义。

#[cfg(target_os = "windows")]
use std::{
    collections::HashSet,
    ffi::c_void,
    io,
    mem::{size_of, zeroed},
    net::{Ipv4Addr, SocketAddr},
    os::windows::ffi::OsStrExt,
    os::windows::io::AsRawSocket,
    path::{Path, PathBuf},
    ptr::null_mut,
    slice,
    time::{Duration, Instant},
};

#[cfg(target_os = "windows")]
use windows_sys::{
    core::BOOL,
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation},
    Win32::{
        Foundation::{
            CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER,
            ERROR_MORE_DATA, ERROR_SUCCESS, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
            STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Networking::WinSock::{setsockopt, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, SOCKET},
        Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            Registry::{
                RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
                RRF_SUBKEY_WOW6432KEY, RRF_SUBKEY_WOW6464KEY,
            },
            Threading::{
                OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            },
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW,
            SetForegroundWindow, ShowWindow, SwitchToThisWindow, SW_RESTORE, SW_SHOW, WM_CLOSE,
        },
    },
};

/// 子进程不创建控制台窗口。tokio 的 Command 直接用它设置 creation_flags。
#[cfg(target_os = "windows")]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ---------- 窗口唤出 / 优雅关闭（纯 Win32，不启动 PowerShell / taskkill 等控制台程序） ----------

struct WindowCtx {
    pid: u32,
    hwnd: HWND,
    count: usize,
}

unsafe extern "system" fn find_first_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut WindowCtx);
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == ctx.pid && IsWindowVisible(hwnd) != 0 {
        ctx.hwnd = hwnd;
        return 0;
    }
    1
}

unsafe extern "system" fn close_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut WindowCtx);
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == ctx.pid && IsWindowVisible(hwnd) != 0 {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
        ctx.count += 1;
    }
    1
}

/// 把 pid 的第一个可见顶层窗口带到前台（focus 的 CDP 失败回退路径）。
/// 纯 Win32：不启动 PowerShell，避免用户看到控制台窗口闪出。无可见窗口返回 false。
#[cfg(target_os = "windows")]
pub fn bring_window_to_front(pid: u32) -> bool {
    let mut ctx = WindowCtx {
        pid,
        hwnd: null_mut(),
        count: 0,
    };
    unsafe {
        EnumWindows(Some(find_first_window), &mut ctx as *mut WindowCtx as LPARAM);
        if ctx.hwnd.is_null() {
            return false;
        }
        if IsIconic(ctx.hwnd) != 0 {
            ShowWindow(ctx.hwnd, SW_RESTORE);
        } else {
            ShowWindow(ctx.hwnd, SW_SHOW);
        }
        if SetForegroundWindow(ctx.hwnd) == 0 {
            SwitchToThisWindow(ctx.hwnd, 1);
        }
    }
    true
}

/// 向 pid 的全部可见顶层窗口投递 WM_CLOSE（等价 Unix SIGTERM；不启动 taskkill）。
/// 返回投递的窗口数；0 = 没有可见窗口（可能无窗口/已最小化到托盘）。
#[cfg(target_os = "windows")]
pub fn close_windows_of_pid(pid: u32) -> usize {
    let mut ctx = WindowCtx {
        pid,
        hwnd: null_mut(),
        count: 0,
    };
    unsafe {
        EnumWindows(Some(close_window_cb), &mut ctx as *mut WindowCtx as LPARAM);
    }
    ctx.count
}

// ---------- 原生进程查询 / 等待 / 终止（第 2 批，不再启动 PowerShell） ----------

/// 进程快照条目（`CreateToolhelp32Snapshot`）。
#[cfg(target_os = "windows")]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    /// 可执行文件名（不含路径），如 `chrome.exe`
    pub name: String,
}

#[cfg(target_os = "windows")]
pub fn processes() -> io::Result<Vec<ProcessEntry>> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let name_len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            out.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..name_len]),
            });
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
        Ok(out)
    }
}

/// 读取目标进程命令行（`NtQueryInformationProcess(ProcessCommandLineInformation)`，Win 8.1+）。
///
/// 系统把命令行字符串一并写入调用方缓冲区，返回的 `UNICODE_STRING.Buffer` 指向本进程内存，
/// 直接读取即可，不需要 `PROCESS_VM_READ` / `ReadProcessMemory`（那是读 PEB 的旧方法）。
///
/// 返回 `Ok(None)` = 进程不存在、已退出或无权打开（同用户启动的实例 Chrome 不会无权，
/// 无权意味着这是系统/其他用户的 pid 或已被复用的旧 pid，不能当作「本实例存活」）；
/// `Err` = 其他查询失败，调用方不应视为已死亡。
#[cfg(target_os = "windows")]
pub fn command_line(pid: u32) -> io::Result<Option<String>> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let err = GetLastError();
            if err == ERROR_INVALID_PARAMETER || err == ERROR_ACCESS_DENIED {
                return Ok(None);
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let result = query_command_line(handle);
        CloseHandle(handle);
        result
    }
}

#[cfg(target_os = "windows")]
unsafe fn query_command_line(handle: HANDLE) -> io::Result<Option<String>> {
    match WaitForSingleObject(handle, 0) {
        WAIT_OBJECT_0 => return Ok(None), // 已退出（reaper 持句柄期间 pid 仍可能打开成功）
        WAIT_TIMEOUT => {}
        _ => return Err(io::Error::last_os_error()),
    }
    // u64 分配保证按指针大小对齐；缓冲区在读取期间保持存活
    // 初始 8KB，不足时最多扩到 128KB（Windows 命令行上限约 32K 字符）
    let mut buf: Vec<u64> = vec![0; 1024];
    for _ in 0..5 {
        let mut ret_len: u32 = 0;
        let status = NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * size_of::<u64>()) as u32,
            &mut ret_len,
        );
        if status == 0 {
            let us = &*(buf.as_ptr() as *const UNICODE_STRING);
            if us.Buffer.is_null() || us.Length == 0 {
                return Ok(Some(String::new()));
            }
            let start = buf.as_ptr() as usize;
            let end = start + buf.len() * size_of::<u64>();
            let ptr = us.Buffer as usize;
            let len_bytes = us.Length as usize;
            if ptr < start || ptr.saturating_add(len_bytes) > end || len_bytes % 2 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "命令行返回指针不在调用方缓冲区内",
                ));
            }
            let chars = slice::from_raw_parts(us.Buffer, len_bytes / 2);
            return Ok(Some(String::from_utf16_lossy(chars)));
        }
        if status == STATUS_BUFFER_TOO_SMALL || status == STATUS_INFO_LENGTH_MISMATCH {
            let needed = (ret_len as usize).max(buf.len() * size_of::<u64>() * 2);
            let words = needed.div_ceil(size_of::<u64>());
            if words > 1024 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "命令行缓冲区过大"));
            }
            buf = vec![0; words];
            continue;
        }
        return Err(io::Error::other(format!(
            "NtQueryInformationProcess 失败: {status:#x}"
        )));
    }
    Err(io::Error::other("命令行缓冲区多次扩容仍不足"))
}

/// 等 `parent_pid` 的 chrome.exe 子进程（带 `--type=`）全部退出，超时即返回。
/// 用于退出监听：主进程退出后子进程可能仍占着 profile 文件（Cookies 等），
/// 等它们退出后再触发 on_exit（复制 profile / promote），避免文件占用失败。
#[cfg(target_os = "windows")]
pub fn wait_chrome_children_exit(parent_pid: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let Ok(procs) = processes() else { return };
        let alive = procs.iter().any(|p| {
            p.pid != parent_pid
                && p.parent_pid == parent_pid
                && p.name.eq_ignore_ascii_case("chrome.exe")
                && matches!(command_line(p.pid), Ok(Some(cmd)) if cmd.contains("--type="))
        });
        if !alive || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 主进程及其 `chrome.exe` 后代的句柄集合：先持句柄再操作，防 pid 复用，
/// 等待/强杀都针对已持句柄的进程，且不误杀用户从 Chrome 打开的其他程序。
#[cfg(target_os = "windows")]
pub struct ChromeTree {
    handles: Vec<HANDLE>,
}

#[cfg(target_os = "windows")]
impl ChromeTree {
    /// 打开进程树。`Ok(None)` = 主进程不存在 / 已退出；其他错误返回 `Err`。
    pub fn open(pid: u32) -> io::Result<Option<Self>> {
        unsafe {
            let main = OpenProcess(
                PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if main.is_null() {
                let err = GetLastError();
                if err == ERROR_INVALID_PARAMETER {
                    return Ok(None);
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            if WaitForSingleObject(main, 0) == WAIT_OBJECT_0 {
                CloseHandle(main);
                return Ok(None);
            }
            let mut handles = vec![main];
            let procs = match processes() {
                Ok(p) => p,
                Err(e) => {
                    for h in &handles {
                        CloseHandle(*h);
                    }
                    return Err(e);
                }
            };
            // 收集 chrome.exe 后代（按 parent 传递闭包）。
            // 父 pid 可能被系统复用、或旧进程退出后子进程仍保留旧父 pid：
            // 再要求命令行含 `--type=`（Chrome 子进程都有，主进程没有）限定为真正的子进程。
            let mut targets: HashSet<u32> = HashSet::new();
            targets.insert(pid);
            loop {
                let mut added = false;
                for p in &procs {
                    if targets.contains(&p.pid) {
                        continue;
                    }
                    if !p.name.eq_ignore_ascii_case("chrome.exe")
                        || !targets.contains(&p.parent_pid)
                    {
                        continue;
                    }
                    if let Ok(Some(cmd)) = command_line(p.pid) {
                        if cmd.contains("--type=") {
                            targets.insert(p.pid);
                            added = true;
                        }
                    }
                }
                if !added {
                    break;
                }
            }
            targets.remove(&pid);
            for p in targets {
                let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, p);
                if !h.is_null() {
                    handles.push(h); // 打不开（已退出/权限）的后代跳过
                }
            }
            Ok(Some(ChromeTree { handles }))
        }
    }

    /// 等待全部已持句柄的进程退出；超时返回 false。
    pub fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let all_exited = self
                .handles
                .iter()
                .all(|&h| unsafe { WaitForSingleObject(h, 0) == WAIT_OBJECT_0 });
            if all_exited {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 强制终止全部已持句柄的进程。
    pub fn kill(&self) {
        for &h in &self.handles {
            unsafe {
                TerminateProcess(h, 1);
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for ChromeTree {
    fn drop(&mut self) {
        for &h in &self.handles {
            unsafe {
                CloseHandle(h);
            }
        }
    }
}

/// 读可执行文件的 `ProductVersion` 版本资源（不执行目标程序）。
/// 失败 / 无版本资源 → None。
#[cfg(target_os = "windows")]
pub fn file_version(path: &Path) -> Option<String> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut handle: u32 = 0;
        let size = GetFileVersionInfoSizeW(wide.as_ptr(), &mut handle);
        if size == 0 {
            return None;
        }
        let mut data: Vec<u64> = vec![0; ((size as usize) + 7) / 8];
        if GetFileVersionInfoW(
            wide.as_ptr(),
            handle,
            size,
            data.as_mut_ptr() as *mut c_void,
        ) == 0
        {
            return None;
        }
        let mut langs: Vec<(u16, u16)> = Vec::new();
        let translation: Vec<u16> = "\\VarFileInfo\\Translation"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut ptr: *mut c_void = null_mut();
        let mut len: u32 = 0;
        if VerQueryValueW(
            data.as_ptr() as *const c_void,
            translation.as_ptr(),
            &mut ptr,
            &mut len,
        ) != 0
            && !ptr.is_null()
            && len >= 4
        {
            let words = slice::from_raw_parts(ptr as *const u16, (len as usize) / 2);
            for pair in words.chunks_exact(2) {
                langs.push((pair[0], pair[1]));
            }
        }
        if langs.is_empty() {
            langs.push((0x0409, 0x04b0));
        }
        for (lang, codepage) in langs {
            let key = format!("\\StringFileInfo\\{lang:04x}{codepage:04x}\\ProductVersion");
            let key_w: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
            let mut p: *mut c_void = null_mut();
            let mut l: u32 = 0;
            if VerQueryValueW(
                data.as_ptr() as *const c_void,
                key_w.as_ptr(),
                &mut p,
                &mut l,
            ) != 0
                && !p.is_null()
                && l > 0
            {
                let raw = slice::from_raw_parts(p as *const u16, l as usize);
                let n = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
                let v = String::from_utf16_lossy(&raw[..n]).trim().to_string();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }
}

/// App Paths\chrome.exe 注册表默认值读取（HKCU 优先，其次 HKLM；每处先 64 位视图后 32 位）。
/// 返回注册表登记的 chrome.exe 路径（可能不存在，交由候选过滤）。
#[cfg(target_os = "windows")]
pub fn registered_chrome_paths() -> Vec<PathBuf> {
    const APP_PATHS: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\chrome.exe";
    let mut out = Vec::new();
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Some(value) = registry_default_string(hive, APP_PATHS) {
            let path = PathBuf::from(value);
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn registry_default_string(hive: HKEY, subkey: &str) -> Option<String> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    for wow in [RRF_SUBKEY_WOW6464KEY, RRF_SUBKEY_WOW6432KEY] {
        // RRF_RT_REG_EXPAND_SZ 不带 RRF_NOEXPAND 不合规（Wine/Win8 实测报错）；
        // RRF_RT_REG_SZ 已覆盖并自动展开 REG_EXPAND_SZ
        let flags = RRF_RT_REG_SZ | wow;
        let mut size: u32 = 0;
        let rc = unsafe {
            RegGetValueW(
                hive,
                subkey_w.as_ptr(),
                std::ptr::null(),
                flags,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if (rc != ERROR_SUCCESS && rc != ERROR_MORE_DATA) || size == 0 {
            continue;
        }
        let mut buf: Vec<u16> = vec![0; (size as usize).div_ceil(2)];
        let rc = unsafe {
            RegGetValueW(
                hive,
                subkey_w.as_ptr(),
                std::ptr::null(),
                flags,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS {
            continue;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let value = String::from_utf16_lossy(&buf[..n]);
        let value = value.trim().trim_matches('"').trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

/// 端口是否未被任何进程占用：`SO_EXCLUSIVEADDRUSE` 独占绑定 `0.0.0.0:port`。
/// 只 bind 不 listen（避免触发 Windows 防火墙提示）。
#[cfg(target_os = "windows")]
pub fn port_unclaimed(port: u16) -> bool {
    use socket2::{Domain, Protocol, Socket, Type};

    let Ok(sock) = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)) else {
        return false;
    };
    let yes: i32 = 1;
    let rc = unsafe {
        setsockopt(
            sock.as_raw_socket() as SOCKET,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            &yes as *const i32 as *const u8,
            size_of::<i32>() as i32,
        )
    };
    if rc != 0 {
        return false;
    }
    let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    sock.bind(&addr.into()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_command_line_is_readable() {
        let pid = std::process::id();
        let cmd = command_line(pid).expect("查询自身进程不应失败").expect("自身进程存在");
        assert!(!cmd.is_empty(), "自身进程命令行应非空");
    }

    #[test]
    fn process_snapshot_contains_current_process() {
        let pid = std::process::id();
        let procs = processes().expect("进程快照成功");
        assert!(procs.iter().any(|p| p.pid == pid), "快照应包含当前进程");
    }

    #[test]
    fn port_zero_is_unclaimed() {
        // 0 号端口由系统分配临时端口，独占绑定必成功
        assert!(port_unclaimed(0));
    }

    /// 实机有默认安装的 Chrome 时，App Paths 应能读到；未安装则跳过
    #[test]
    fn registered_chrome_path_is_readable_when_installed() {
        let default = Path::new(r"C:\Program Files\Google\Chrome\Application\chrome.exe");
        if !default.is_file() {
            eprintln!("skip: 未安装 Chrome");
            return;
        }
        assert!(
            !registered_chrome_paths().is_empty(),
            "已安装 Chrome 时应能读到 App Paths"
        );
    }
}
