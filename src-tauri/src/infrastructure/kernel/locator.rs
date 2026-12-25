//! 系统 Google Chrome 定位器（替代旧 CfT 下载体系）。
//!
//! 设计要点：
//! - 定位顺序：Settings.chromePath 覆盖 → 平台默认安装路径 → `which` 兜底。
//!   覆盖路径存在即为准：不做"覆盖失效则回退探测"——用户显式指定却静默换一个
//!   二进制，会让"我明明配了 X"的排查无从下手，宁可报错并指出具体路径。
//! - 版本探测不阻断：探测失败只让 version 为空，定位结果照常可用
//!   （非 Windows 执行 `--version`；Windows 读 exe 文件版本资源，不执行 Chrome，
//!   兼容脚本式转发二进制的 Linux 发行版与旧版 Chrome）。
//! - 状态与启动同源：`status()` 直接复用 `locate()`，避免"设置页显示就绪但
//!   启动报未找到"两套判定漂移。
//! - `locate()` 无缓存（启动路径，实时性要求高且频率低）；`status()` 有 10s TTL
//!   缓存（设置页/AgentApiPage 5s 轮询 + health + CLI status 共用，每次版本探测的
//!   代价被轮询放大），Chrome 被卸载/升级后 ≤10s 内反映。
//!   override_path 启动期一次读取、改动需重启，缓存不影响其时效

use std::path::{Path, PathBuf};
#[cfg(not(target_os = "windows"))]
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::AppError;

/// 定位结果（GET /api/v1/kernel/status 响应体；CLI runtime version 数据源）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeStatus {
    pub found: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    /// "settings"（chromePath 覆盖）| "detected"（默认路径或 which 探测到）
    pub source: Option<String>,
}

/// `status()` 缓存 TTL：平衡「轮询不反复 fork」与「卸载/升级后及时反映」
const STATUS_CACHE_TTL: Duration = Duration::from_secs(10);

pub struct ChromeLocator {
    /// 来自 Settings.chromePath；空 = 自动探测
    override_path: Option<PathBuf>,
    /// 平台默认候选路径。抽成字段仅为测试注入（CI 无 Chrome），生产恒为
    /// [`default_candidates`]
    candidates: Vec<PathBuf>,
    /// 测试注入时置 true：跳过 which 兜底。否则在装有 Chrome 的开发机上，
    /// 「候选全空 → 未找到」的测试会被 which 命中破坏（测试语义是"候选命中/全空"）
    skip_which: bool,
    /// `status()` 结果缓存（写入时间 + 快照）。std Mutex：临界区极短（判 TTL + 读写），
    /// 全程同步、不跨 await 持有
    status_cache: Mutex<Option<(Instant, ChromeStatus)>>,
}

/// 排查提示：CLI 用户看到 message 即知道怎么办，无需查文档
const NOT_FOUND_HINT: &str = "未找到 Google Chrome；请安装 Google Chrome，或在设置页 chromePath 指定可执行文件路径";

/// chromePath 失效的原因文案（设置保存 400 与启动定位 500 共用）。
/// 目录单独点名：macOS 用户最常填 `/Applications/Google Chrome.app`（它是目录，
/// 「文件不存在」会让人反驳"明明在"），直接给出包内二进制路径
pub fn describe_invalid_path(path: &Path) -> String {
    if path.is_dir() {
        let name = path.display().to_string();
        return format!(
            "chromePath 指向的是目录而非可执行文件：{name}；macOS 请填 .app 包内的 Contents/MacOS/Google Chrome"
        );
    }
    format!("chromePath 指向的文件不存在：{}", path.display())
}

/// 平台默认安装路径（不含 snap/flatpak 沙箱路径；
/// 这类环境由 chromePath 覆盖或 `which` 兜底承接）。
/// Windows 还读 `%ProgramFiles%`/`%ProgramFiles(x86)%`/`%LOCALAPPDATA%` 与注册表 App Paths。
/// linux 只认 google-chrome*：chromium 不是 Chrome（扩展/品牌行为有差异），
/// /snap/bin/chromium 刻意不在列。
pub fn default_candidates() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut v = vec![PathBuf::from(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        )];
        // 用户级安装（Chrome 安装器默认落 ~/Applications）；`which google-chrome` 对 .app 无效
        if let Some(home) = std::env::var_os("HOME") {
            v.push(PathBuf::from(home).join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
        }
        v
    }
    #[cfg(target_os = "windows")]
    {
        let mut v: Vec<PathBuf> = Vec::new();
        // Program Files 位置不一定是 C 盘、也可能被改到自定义目录，取环境变量
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(dir) = std::env::var_os(env_key) {
                v.push(
                    PathBuf::from(dir)
                        .join(r"Google\Chrome\Application\chrome.exe"),
                );
            }
        }
        // 注册表 App Paths：自定义安装位置（先 HKCU 后 HKLM）。
        // Chromium 的 exe 也叫 chrome.exe 且写同一个键，路径含 chromium 的过滤掉
        v.extend(
            crate::infrastructure::platform::win32::registered_chrome_paths()
                .into_iter()
                .filter(|p| !p.to_string_lossy().to_lowercase().contains("chromium")),
        );
        let mut seen = std::collections::HashSet::new();
        v.retain(|p| !p.as_os_str().is_empty() && seen.insert(p.clone()));
        v
    }
    #[cfg(target_os = "linux")]
    {
        vec![
            PathBuf::from("/usr/bin/google-chrome"),
            PathBuf::from("/usr/bin/google-chrome-stable"),
            PathBuf::from("/opt/google/chrome/chrome"),
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// `which` 兜底：按序尝试命令名，全部失败即 None（不报错——探测是尽力而为）。
/// Windows 没有 `which`，但 Git/MSYS 等可能把 `which.exe` 放进 PATH：
/// GUI 进程执行控制台程序会新建控制台窗口，且 Chrome 也不在 PATH，直接返回 None。
#[cfg(target_os = "windows")]
pub fn which_lookup() -> Option<PathBuf> {
    None
}

/// `which` 兜底：按序尝试命令名，全部失败即 None（不报错——探测是尽力而为）
#[cfg(not(target_os = "windows"))]
pub fn which_lookup() -> Option<PathBuf> {
    which_bin("google-chrome").or_else(|| which_bin("google-chrome-stable"))
}

#[cfg(not(target_os = "windows"))]
fn which_bin(name: &str) -> Option<PathBuf> {
    let output = Command::new("which").arg(name).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout).lines().next()?.trim().to_string();
    // which 对"找不到"可能 exit 0 但输出空（极少见实现），空行不算命中
    if line.is_empty() {
        return None;
    }
    let path = PathBuf::from(&line);
    path.is_file().then_some(path)
}

impl ChromeLocator {
    pub fn new(override_path: Option<PathBuf>) -> Self {
        ChromeLocator {
            override_path,
            candidates: default_candidates(),
            skip_which: false,
            status_cache: Mutex::new(None),
        }
    }

    /// 测试注入：用给定候选路径替换整个探测链（含 which 兜底）。
    /// 语义是"候选命中/全空"，与开发机是否装有 Chrome 无关
    #[cfg(test)]
    pub fn with_candidates_for_test(candidates: &[PathBuf]) -> Self {
        ChromeLocator {
            override_path: None,
            candidates: candidates.to_vec(),
            skip_which: true,
            status_cache: Mutex::new(None),
        }
    }

    /// 定位 Chrome 可执行文件。调用点：实例启动前、健康检查。
    /// 找不到 → 500 KERNEL_NOT_READY（错误码沿用旧内核体系，CLI exit 5 映射不变）
    pub fn locate(&self) -> Result<PathBuf, AppError> {
        // 1. 覆盖路径：必须是已存在的普通文件（目录/损坏的符号链接都算失效）
        if let Some(p) = &self.override_path {
            if p.is_file() {
                return Ok(p.clone());
            }
            return Err(AppError::business(
                500,
                "KERNEL_NOT_READY",
                describe_invalid_path(p),
            ));
        }
        // 2. 平台默认路径
        if let Some(p) = self.candidates.iter().find(|c| c.is_file()) {
            return Ok(p.clone());
        }
        // 3. which 兜底（候选全空才调：避免每次启动多起子进程；测试注入时跳过）
        let found = if self.skip_which { None } else { which_lookup() };
        found.ok_or_else(|| AppError::business(500, "KERNEL_NOT_READY", NOT_FOUND_HINT))
    }

    /// 定位状态（设置页 / CLI / health 共用）。未找到时各字段为空而非 Err：
    /// 状态查询是"如实汇报"，找不到本身不是错误。结果缓存 STATUS_CACHE_TTL；
    /// `locate()` 不受缓存影响（启动路径实时探测）
    pub fn status(&self) -> ChromeStatus {
        if let Some((at, cached)) = self.status_cache.lock().ok().and_then(|g| g.clone()) {
            if at.elapsed() < STATUS_CACHE_TTL {
                return cached;
            }
        }
        let status = self.probe_status();
        if let Ok(mut slot) = self.status_cache.lock() {
            *slot = Some((Instant::now(), status.clone()));
        }
        status
    }

    /// 现探（无缓存）：`status()` 的实际探测体
    fn probe_status(&self) -> ChromeStatus {
        let path = match self.locate() {
            Ok(p) => p,
            Err(_) => {
                return ChromeStatus { found: false, path: None, version: None, source: None }
            }
        };
        let source = if self.override_path.is_some() { "settings" } else { "detected" };
        ChromeStatus {
            found: true,
            version: read_version(&path),
            path: Some(path.to_string_lossy().to_string()),
            source: Some(source.to_string()),
        }
    }
}

/// 非 Windows：`<binary> --version` 首行解析四段版本号（如 "Google Chrome 142.0.7444.60" → "142.0.7444.60"）。
/// 执行失败 / 输出无匹配 → None（不阻断：版本是展示信息，不是启动前提）
#[cfg(not(target_os = "windows"))]
pub fn read_version(binary: &Path) -> Option<String> {
    let output = Command::new(binary).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_version_line(String::from_utf8_lossy(&output.stdout).lines().next()?).map(String::from)
}

/// Windows 版 Chrome 157 之前不处理 --version，会真正启动浏览器且不退出，
/// 因此读 exe 的版本资源（原生 API），不执行它。
#[cfg(target_os = "windows")]
pub fn read_version(binary: &Path) -> Option<String> {
    let raw = crate::infrastructure::platform::win32::file_version(binary)?;
    parse_version_line(&raw).map(String::from)
}

/// 从一行文本里取第一个 `\d+\.\d+\.\d+\.\d+`。手写扫描而非 regex：
/// 项目未依赖 regex crate，四段数字匹配用状态机足够，不值得为此加依赖。
/// 要求四段全为数字且以点分隔，避免把 "Chrome 142.0" 这类截断串当完整版本。
fn parse_version_line(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        // 找到数字起点：尝试从这里匹配四段
        let start = i;
        let mut seg = 0; // 已匹配的完整段数
        let mut j = i;
        loop {
            // 跳过当前段的数字
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j == start {
                break; // 空段，不可能（起点是数字）
            }
            seg += 1;
            if seg == 4 {
                // 第四段后面必须不是数字/点（防止"1.2.3.4.5"被截成前四段）
                if j >= bytes.len() || !(bytes[j] == b'.' || bytes[j].is_ascii_digit()) {
                    return Some(&line[start..j]);
                }
                break;
            }
            if j < bytes.len() && bytes[j] == b'.' {
                // 点后必须是数字才继续；"1.2.3." 尾随点不算
                if j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit() {
                    j += 1;
                    continue;
                }
            }
            break;
        }
        // 本起点匹配失败：跳过整个「数字/点」连串再重试。只跳数字不行——
        // "1.2.3.4.5" 失败后若停在第一个点，下一个数字 2 重新起步就会误命中 "2.3.4.5"
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
    }
    None
}

/// 旧版遗留目录清理：`<app_data>/kernel/`（CfT 下载落点，约 150MB+）整目录删除。
/// 幂等：不存在视为已清理返回 false；删除失败只告警不阻断启动（旧目录留着
/// 只占磁盘，不影响功能）。`skip` = true 时本次跳过：升级瞬间若还有 0.7.x 的 CfT
/// 实例在运行，删掉内核目录会让它们新开标签全部崩溃（Helper 已不存在）——
/// 留到下次没有存活实例的启动再清
pub fn prune_legacy_kernel_dir(root: &Path, skip: bool) -> bool {
    if skip {
        if root.join("kernel").is_dir() {
            tracing::info!("[chrome] 仍有 0.7.x 内核实例在运行，本次跳过旧内核目录清理");
        }
        return false;
    }
    let dir = root.join("kernel");
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            tracing::warn!("[chrome] 清理旧版内核目录失败（忽略）: {} - {e}", dir.display());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 临时可执行文件（unix 写 shebang 脚本 + chmod +x），模拟 chrome 二进制
    fn fake_binary(dir: &Path, name: &str, version_output: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\necho \"{version_output}\"\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cem-locator-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 候选首项不存在、次项存在 → 跳过失效项命中次项；status 给出版本/路径/来源 detected
    #[cfg(unix)]
    #[test]
    fn locate_picks_first_existing_candidate() {
        let dir = temp_dir("pick");
        let missing = dir.join("missing");
        let hit = fake_binary(&dir, "chrome", "Google Chrome 142.0.1.2");
        let locator = ChromeLocator::with_candidates_for_test(&[missing, hit.clone()]);

        assert_eq!(locator.locate().unwrap(), hit);
        let status = locator.status();
        assert!(status.found);
        assert_eq!(status.version.as_deref(), Some("142.0.1.2"));
        assert_eq!(status.path.as_deref(), Some(hit.to_string_lossy().as_ref()));
        assert_eq!(status.source.as_deref(), Some("detected"));
    }

    /// 覆盖路径有效：优先于一切默认候选，来源标记 settings
    #[cfg(unix)]
    #[test]
    fn override_takes_precedence_and_reports_settings_source() {
        let dir = temp_dir("override");
        let explicit = fake_binary(&dir, "explicit-chrome", "Google Chrome 140.0.0.1");
        let locator = ChromeLocator::new(Some(explicit.clone()));

        assert_eq!(locator.locate().unwrap(), explicit);
        let status = locator.status();
        assert_eq!(status.source.as_deref(), Some("settings"));
        assert_eq!(status.version.as_deref(), Some("140.0.0.1"));
    }

    /// 覆盖路径不存在 → KERNEL_NOT_READY，message 点名该路径（不回退探测，
    /// 不吞掉用户的显式配置）；status 则如实汇报未找到
    #[test]
    fn missing_override_is_kernel_not_ready() {
        let dir = temp_dir("missing-override");
        let ghost = dir.join("ghost-chrome");
        let locator = ChromeLocator::new(Some(ghost.clone()));

        let err = locator.locate().unwrap_err();
        assert_eq!(err.status(), 500);
        assert_eq!(err.code(), "KERNEL_NOT_READY");
        assert!(err.to_string().contains(&ghost.display().to_string()), "message 须点名失效路径");
        assert!(!locator.status().found);
    }

    /// 覆盖路径是目录（is_file=false）同样视为失效：目录不是可执行文件；
    /// 文案点名「目录」并给出 .app 包内路径提示（不误导成「文件不存在」）
    #[test]
    fn override_pointing_to_directory_is_rejected() {
        let dir = temp_dir("dir-override");
        let locator = ChromeLocator::new(Some(dir.clone()));
        let err = locator.locate().unwrap_err();
        assert_eq!(err.code(), "KERNEL_NOT_READY");
        let msg = err.to_string();
        assert!(msg.contains("目录"), "目录与不存在必须可区分: {msg}");
        assert!(msg.contains("Contents/MacOS/Google Chrome"), "给出 macOS 正确填法: {msg}");
    }

    /// 候选全空 → KERNEL_NOT_READY + 排查提示含 chromePath
    #[test]
    fn no_candidates_is_kernel_not_ready_with_hint() {
        let dir = temp_dir("empty");
        let missing = dir.join("nope");
        let locator = ChromeLocator::with_candidates_for_test(&[missing]);

        let err = locator.locate().unwrap_err();
        assert_eq!(err.status(), 500);
        assert_eq!(err.code(), "KERNEL_NOT_READY");
        assert!(err.to_string().contains("chromePath"), "提示须指向设置项: {err}");
    }

    /// status() TTL 缓存：TTL 内重复调用不重新 fork（假二进制每次执行向计数文件追加一行），
    /// locate() 始终现探；缓存对 Chrome 被删除的反映 ≤TTL（此处用直接构造过期项验证）
    #[cfg(unix)]
    #[test]
    fn status_is_cached_within_ttl_but_locate_is_not() {
        let dir = temp_dir("cache");
        let counter = dir.join("runs.txt");
        // 假 chrome：输出版本并向计数文件追加一行（每次 fork 一行）
        let bin = dir.join("chrome");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\necho \"Google Chrome 1.2.3.4\"\necho x >> {}\n", counter.display()),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let locator = ChromeLocator::with_candidates_for_test(&[bin.clone()]);

        let runs = || std::fs::read_to_string(&counter).map(|s| s.lines().count()).unwrap_or(0);

        let s1 = locator.status();
        assert_eq!(s1.version.as_deref(), Some("1.2.3.4"));
        assert_eq!(runs(), 1, "首次 status fork 一次");
        let s2 = locator.status();
        assert_eq!(s2, s1, "TTL 内返回同快照");
        assert_eq!(runs(), 1, "TTL 内不重新 fork");
        // locate 不走缓存：每次现探（不 fork --version，但会 stat）
        assert_eq!(locator.locate().unwrap(), bin);
        assert_eq!(runs(), 1, "locate 不读版本");

        // 过期：把缓存项改成「很久以前写入」，下次 status 重新 fork
        if let Ok(mut slot) = locator.status_cache.lock() {
            let (_, snap) = slot.take().unwrap();
            *slot = Some((Instant::now() - STATUS_CACHE_TTL - Duration::from_secs(1), snap));
        }
        let s3 = locator.status();
        assert_eq!(s3.version.as_deref(), Some("1.2.3.4"));
        assert_eq!(runs(), 2, "过期后重新 fork");

        // 未找到的结果同样被缓存（候选全空时不反复 which/fork）
        let ghost = ChromeLocator::with_candidates_for_test(&[dir.join("nope")]);
        assert!(!ghost.status().found);
        assert!(!ghost.status().found);
    }

    /// 序列化契约：camelCase 四键，未找到时为 null/false（CLI/前端按此解码）
    #[test]
    fn status_serializes_camel_case_with_nulls() {
        let dir = temp_dir("serde");
        let missing = dir.join("nope");
        let json = serde_json::to_value(ChromeLocator::with_candidates_for_test(&[missing]).status())
            .unwrap();
        assert_eq!(json["found"], false);
        assert_eq!(json["path"], serde_json::Value::Null);
        assert_eq!(json["version"], serde_json::Value::Null);
        assert_eq!(json["source"], serde_json::Value::Null);
        assert!(json.get("binaryPath").is_none(), "旧键不得残留");
    }

    /// 版本行解析：标准形态 / 带前缀 / 多余段落 / 非四段 / 尾随点 / 无数字
    #[test]
    fn parse_version_line_handles_real_world_shapes() {
        assert_eq!(parse_version_line("Google Chrome 142.0.7444.60"), Some("142.0.7444.60"));
        assert_eq!(parse_version_line("Chromium 131.0.6778.204 official"), Some("131.0.6778.204"));
        assert_eq!(parse_version_line("131.0.6778.204"), Some("131.0.6778.204"));
        // 五段串不算合法四段版本（不截断），且失败起点不得从段中间重新起步
        // （曾出现 "1.2.3.4.5" → "2.3.4.5" 的回归：跳过起点时只跳数字会停在点上）
        assert_eq!(parse_version_line("1.2.3.4.5"), None);
        assert_eq!(parse_version_line("1.2.3.4.5 6.7.8.9"), Some("6.7.8.9"));
        // 段数不足
        assert_eq!(parse_version_line("142.0"), None);
        assert_eq!(parse_version_line("1.2.3."), None);
        // 前面的失败起点不阻碍后续命中："v9 1.2.3.4"
        assert_eq!(parse_version_line("v9 1.2.3.4"), Some("1.2.3.4"));
        assert_eq!(parse_version_line("no digits here"), None);
        assert_eq!(parse_version_line(""), None);
    }

    /// read_version：可执行文件 → 版本；不存在/不可执行 → None（不 panic）
    #[cfg(unix)]
    #[test]
    fn read_version_executes_binary_or_returns_none() {
        let dir = temp_dir("version");
        let ok = fake_binary(&dir, "chrome", "Google Chrome 142.0.1.2");
        assert_eq!(read_version(&ok).as_deref(), Some("142.0.1.2"));

        // 无执行权限：Command 启动失败 → None
        let noexec = dir.join("noexec");
        std::fs::write(&noexec, "#!/bin/sh\necho x\n").unwrap();
        assert_eq!(read_version(&noexec), None);

        // 不存在
        assert_eq!(read_version(&dir.join("ghost")), None);

        // exit 非 0 → None（即便 stdout 有版本串）
        let failing = fake_binary(&dir, "failing", "Google Chrome 1.2.3.4");
        std::fs::write(&failing, "#!/bin/sh\necho \"Google Chrome 1.2.3.4\"; exit 1\n").unwrap();
        assert_eq!(read_version(&failing), None, "非 0 退出不采信输出");
    }

    /// 旧版 kernel 目录清理：存在 → 删除返回 true；再次调用 false（幂等）；
    /// root 下其他内容不受影响
    #[test]
    fn prune_legacy_kernel_dir_is_idempotent_and_scoped() {
        let root = temp_dir("prune");
        let kernel = root.join("kernel").join("chrome-for-testing").join("131.0.6778.204");
        std::fs::create_dir_all(&kernel).unwrap();
        std::fs::write(kernel.join("chrome"), b"bin").unwrap();
        let keep = root.join("manager.db");
        std::fs::write(&keep, b"db").unwrap();

        assert!(prune_legacy_kernel_dir(&root, false), "首次清理应删除");
        assert!(!root.join("kernel").exists(), "kernel 目录整体移除");
        assert!(keep.exists(), "root 下其他文件不受影响");

        assert!(!prune_legacy_kernel_dir(&root, false), "二次调用：目录已不存在 → false");
        // root 本身不存在也不 panic
        assert!(!prune_legacy_kernel_dir(&root.join("nonexistent"), false));
    }

    /// 真机冒烟（本机装了 google-chrome 才跑，否则跳过）：生产默认候选 + which 链路
    /// 能定位到真实二进制，且 read_version 对真实 Chrome 的 --version 输出解析出四段版本。
    /// 不依赖具体路径/版本号，只断言「定位成功 + 版本形如 N.N.N.N」
    #[test]
    fn smoke_locate_real_chrome_when_installed() {
        let locator = ChromeLocator::new(None);
        let Ok(path) = locator.locate() else {
            eprintln!("skip: 本机未安装 google-chrome");
            return;
        };
        assert!(path.is_file(), "定位结果须是普通文件: {}", path.display());
        let status = locator.status();
        assert!(status.found);
        assert_eq!(status.source.as_deref(), Some("detected"));
        let version = status.version.expect("真实 Chrome 的 --version 应可解析");
        assert_eq!(version.split('.').count(), 4, "四段版本: {version}");
        assert!(version.chars().all(|c| c.is_ascii_digit() || c == '.'), "{version}");
    }

    /// 默认候选：平台分支各自非空且不含 chromium（只认 Google Chrome）
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn default_candidates_are_chrome_not_chromium() {
        let cands = default_candidates();
        assert!(!cands.is_empty(), "受支持平台须有默认候选");
        for c in &cands {
            let s = c.to_string_lossy().to_lowercase();
            assert!(!s.contains("chromium"), "chromium 不是 Chrome: {s}");
            assert!(s.contains("chrome"), "候选须是 chrome 路径: {s}");
        }
    }
}
