//! 云桌面 CLI（远程接入目标机上的 chrome-host CLI）：探测 / 安装更新 / 令牌同步。
//!
//! 复用隧道的 ssh 环境（净化 config + BatchMode 免交互），以一次性会话在远端执行 POSIX sh
//! 脚本（先例：tunnel::remote_stale_cleanup）：
//! - **探测**：平台（uname）+ CLI 路径/版本 + 远端 `chrome-host status` 退出码
//!   （0 隧道与令牌均正常 / 8 隧道不可达 / 10 令牌缺失或失效——CLI 退出码契约）；
//! - **安装/更新**：本机从 GitHub Release 下载**当前应用版本**的产物（与 Release 附带的 `.sha256`
//!   比对后才推送），经 ssh stdin 流到远端解包、`--version` 自检、原子替换。云桌面只需 sh + tar：
//!   不需要 curl/wget，也不需要能直连 GitHub（云桌面通常两者都没有）。下载出口与 hosts 拉取
//!   同策略——只由「上游代理」设置决定；
//! - **令牌**：经 stdin 写入 `~/.config/chrome-host/token`（0600），是 CLI 的第三级回退源
//!   （`--token` > `CHROME_HOST_TOKEN` > 令牌文件，见 crates/cli `GlobalArgs::token`）。
//!   轮换后需重新同步，**不自动推送**：轮换是吊销动作，自动把新令牌推回同一台机器会抵消吊销。
//!
//! 二进制与令牌都只走 stdin，不进 argv（两端 `ps` 均不可见）。
//! 脚本全部为 POSIX sh：经 `sh -c` 执行，不依赖远端登录 shell 的方言。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tauri::State;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::activity::Activity;
use super::settings_service::SettingsService;
use super::tunnel::{refresh_tunnel_config, tail_chars};
use crate::infrastructure::proxy::parse_upstream;

/// Release 产物下载基址（与 updater 同仓库；产物命名见 release.yml cli-binaries）。
const RELEASE_BASE: &str = "https://github.com/augustVino/chrome-host/releases/download";
/// 一次性会话的 -o 选项：免交互 + 有限连接超时 + 首连自动信任（与隧道一致，复用同一 known_hosts）。
const ONE_SHOT_SSH_OPTIONS: &[&str] = &[
    "BatchMode=yes",
    "ConnectTimeout=10",
    "StrictHostKeyChecking=accept-new",
];
/// 探测会话整体超时（含远端 `chrome-host status`，CLI 自身 3s 连接超时）。
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// 安装会话整体超时（含流式传输与解包）。
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
/// 产物下载超时。
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// stderr 尾部上限（字节；诊断够用，避免错误文案撑爆 Toast）。截取走 tunnel::tail_chars（字符边界安全）
const STDERR_TAIL: usize = 500;

/// 对外状态快照（Tauri command 返回值，camelCase）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCliStatus {
    /// 远端 OS（uname -s 小写）：linux / darwin / …
    pub os: String,
    /// 远端架构（uname -m 原文）：x86_64 / aarch64 / arm64 / …
    pub arch: String,
    /// 有 Release 产物的目标三元组；None = 该平台无 CLI 产物（如 Windows / Linux arm64）
    pub target_triple: Option<String>,
    /// 远端 CLI 路径（PATH 或常见用户目录）；None = 未安装
    pub installed_path: Option<String>,
    /// 远端 CLI 版本（`chrome-host --version` 末字段）
    pub version: Option<String>,
    /// 本应用版本（CARGO_PKG_VERSION，CI 自 tag 同步；CLI 版本同源）
    pub app_version: String,
    /// 远端版本与应用版本精确相等
    pub up_to_date: bool,
    /// 远端 `chrome-host status` 退出码：0 正常 / 8 隧道不可达 / 10 令牌缺失或失效；仅已安装时有值
    pub api_exit: Option<i32>,
}

// ---------------------------------------------------------------------------
// 纯函数：脚本生成 / 输出解析 / 映射（便于单测）
// ---------------------------------------------------------------------------

/// 目标三元组映射：仅这三个有 Release 产物（release.yml cli-binaries 矩阵）。
/// macOS `uname -m` 对 Apple Silicon 报 arm64 而非 aarch64，两者都收。
pub(crate) fn target_triple(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("darwin", "arm64" | "aarch64") => Some("aarch64-apple-darwin"),
        ("darwin", "x86_64") => Some("x86_64-apple-darwin"),
        _ => None,
    }
}

fn release_url(version: &str, triple: &str) -> String {
    format!("{RELEASE_BASE}/v{version}/chrome-host-cli-{version}.{triple}.tar.gz")
}

/// 版本号会被嵌进 URL 与远端脚本：只允许 semver 字符集（来源是编译期常量，此处是防御）。
fn is_safe_version(v: &str) -> bool {
    !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// shell 单引号字面量：POSIX sh / bash / zsh / fish 均按同一规则还原。
fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 路径的父目录（远端路径分隔符恒为 `/`）。无分隔符 → `.`（相对路径，相对远端 home）。
fn parent_dir(p: &str) -> String {
    match p.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((dir, _)) => dir.to_string(),
        None => ".".to_string(),
    }
}

/// 探测脚本（POSIX sh；stdout 为 key=value 行，解析见 [`parse_probe`]）。
///
/// CLI 查找：先 PATH（`command -v`），再常见用户目录——非交互 ssh 的 PATH 不含
/// `~/.local/bin` 等，只靠 command -v 会把「已安装」误报成「未安装」。
/// 取版本用 for 循环取末字段而非 awk/sed：不依赖远端有它们。
/// `chrome-host status` 的退出码即隧道可达性 + 令牌有效性的一次性校验（CLI 退出码契约）。
pub(crate) fn probe_script() -> String {
    r#"os=$(uname -s 2>/dev/null | tr '[:upper:]' '[:lower:]')
arch=$(uname -m 2>/dev/null)
bin=$(command -v chrome-host 2>/dev/null)
if [ -z "$bin" ]; then
  for d in "$HOME/.local/bin" "$HOME/.cargo/bin" "$HOME/bin"; do
    if [ -x "$d/chrome-host" ]; then bin="$d/chrome-host"; break; fi
  done
fi
ver=''
api=''
if [ -n "$bin" ]; then
  for ver in $("$bin" --version 2>/dev/null); do :; done
  "$bin" status >/dev/null 2>&1
  api=$?
fi
printf 'os=%s\narch=%s\npath=%s\nversion=%s\napi=%s\n' "$os" "$arch" "$bin" "$ver" "$api"
"#
    .to_string()
}

/// 探测输出的原始字段（缺键为空串；api 非数字为 None）。
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ProbeRaw {
    pub os: String,
    pub arch: String,
    pub path: String,
    pub version: String,
    pub api: Option<i32>,
}

/// 解析探测输出：只认已知的 5 个键，重复键取最后一次。空输出得到全空结构
/// （远端脚本异常时 stdout 可能为空，但那种情况 exit code 非 0，由调用方先行判失败）。
pub(crate) fn parse_probe(stdout: &str) -> Result<ProbeRaw, String> {
    let mut raw = ProbeRaw::default();
    let mut seen = 0usize;
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        match key {
            "os" => raw.os = value.trim().to_string(),
            "arch" => raw.arch = value.trim().to_string(),
            "path" => raw.path = value.trim().to_string(),
            "version" => raw.version = value.trim().to_string(),
            "api" => raw.api = value.trim().parse().ok(),
            _ => continue,
        }
        seen += 1;
    }
    if seen == 0 {
        return Err("远端探测输出无法解析（ssh 可能输出了非预期内容）".into());
    }
    Ok(raw)
}

fn status_from(raw: ProbeRaw, app_version: &str) -> RemoteCliStatus {
    let installed_path = (!raw.path.is_empty()).then(|| raw.path.clone());
    let version = (!raw.version.is_empty()).then(|| raw.version.clone());
    RemoteCliStatus {
        target_triple: target_triple(&raw.os, &raw.arch).map(str::to_string),
        up_to_date: version.as_deref() == Some(app_version),
        os: raw.os,
        arch: raw.arch,
        installed_path,
        version,
        app_version: app_version.to_string(),
        api_exit: raw.api,
    }
}

/// 安装脚本（stdin = tar.gz 产物；成功后 stdout 为探测输出，与 [`probe_script`] 同形）。
/// `dir_expr`：安装目录的 shell 表达式（已 [`shq`] 的绝对路径，或 `"$HOME/.local/bin"`）。
///
/// 流程：落盘 → 解包 → **`--version` 自检**（架构错配 / 截断在此暴露，旧二进制不受影响）
/// → 临时文件 + 原子 `mv` 替换。每步失败以 `ERR_<阶段>` 标记写 stderr 后退出，
/// 不依赖 `set -e`（显式失败，且不假设远端 shell 方言）。
/// 临时名带 `$$`：UI 的 busy 态只在一次挂载内有效（安装中途离开设置页再回来可再次触发），
/// 并发安装不能争抢同一个临时文件；EXIT trap 清理半成品。
pub(crate) fn install_script(version: &str, dir_expr: &str) -> Result<String, String> {
    if !is_safe_version(version) {
        return Err(format!("应用版本号非法，无法拼出下载地址：{version:?}"));
    }
    let expect = shq(&format!("chrome-host {version}"));
    Ok(format!(
        r#"dir={dir_expr}
tmp=$(mktemp -d 2>/dev/null) || {{ echo 'ERR_MKTEMP' >&2; exit 1; }}
trap 'rm -f "$dir/.chrome-host.new.$$"; rm -rf "$tmp"' EXIT
cat > "$tmp/cli.tgz" || {{ echo 'ERR_STREAM' >&2; exit 1; }}
tar -xzf "$tmp/cli.tgz" -C "$tmp" 2>/dev/null || {{ echo 'ERR_EXTRACT' >&2; exit 1; }}
chmod 755 "$tmp/chrome-host" 2>/dev/null
got=$("$tmp/chrome-host" --version 2>/dev/null) || {{ echo 'ERR_RUN' >&2; exit 1; }}
[ "$got" = {expect} ] || {{ echo "ERR_VERSION:$got" >&2; exit 1; }}
mkdir -p "$dir" 2>/dev/null || {{ echo 'ERR_MKDIR' >&2; exit 1; }}
cp "$tmp/chrome-host" "$dir/.chrome-host.new.$$" && chmod 755 "$dir/.chrome-host.new.$$" && mv -f "$dir/.chrome-host.new.$$" "$dir/chrome-host" || {{ echo 'ERR_INSTALL' >&2; exit 1; }}
{}"#,
        probe_script()
    ))
}

/// 令牌同步脚本（stdin = 令牌字节；成功后 stdout 为探测输出）。
/// 路径必须与 CLI 侧 `token_file_path` 一致：`$HOME/.config/chrome-host/token`。
/// `umask 077` + 临时文件（名带 `$$`，与 install 同理防并发争抢）+ 原子 `mv`：
/// 任何时刻远端只有完整的旧值或新值，且恒为 0600；EXIT trap 清理半成品。
pub(crate) fn token_script() -> String {
    format!(
        r#"umask 077
d="$HOME/.config/chrome-host"
mkdir -p "$d" 2>/dev/null || {{ echo 'ERR_MKDIR' >&2; exit 1; }}
trap 'rm -f "$d/token.new.$$"' EXIT
cat > "$d/token.new.$$" || {{ echo 'ERR_STREAM' >&2; exit 1; }}
[ -s "$d/token.new.$$" ] || {{ echo 'ERR_EMPTY' >&2; exit 1; }}
mv -f "$d/token.new.$$" "$d/token" || {{ echo 'ERR_INSTALL' >&2; exit 1; }}
{}"#,
        probe_script()
    )
}

/// 组装一次性会话的 ssh 参数：`[-F 净化配置] -o … <target> sh -c '<script>'`。
/// 远端命令串是**单个 argv**：ssh 会把命令段原样交给远端登录 shell 解析，
/// 所以脚本必须以 `sh -c` + 单引号字面量包起来，否则引号在传递中丢失。
pub(crate) fn ssh_command_args(target: &str, config: Option<&Path>, script: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(path) = config {
        args.push("-F".into());
        args.push(path.to_string_lossy().into_owned());
    }
    for opt in ONE_SHOT_SSH_OPTIONS {
        args.push("-o".into());
        args.push((*opt).to_string());
    }
    args.push(target.to_string());
    args.push(format!("sh -c {}", shq(script)));
    args
}

/// 远端脚本的阶段标记 → 用户可读文案。
fn marker_message(marker: &str) -> Option<&'static str> {
    Some(match marker {
        "ERR_MKTEMP" => "云桌面无法创建临时目录",
        "ERR_STREAM" => "数据传输中断（ssh 会话异常结束）",
        "ERR_EXTRACT" => "云桌面解包失败（缺少 tar 或数据损坏）",
        "ERR_RUN" => "CLI 无法在云桌面运行（架构不匹配、缺少执行权限或产物内容异常）",
        "ERR_MKDIR" => "无法创建安装目录（权限不足？）",
        "ERR_INSTALL" => {
            "无法写入安装目录（权限不足？）。可删除该目录下的旧版 chrome-host 后重试，应用会改装到 ~/.local/bin"
        }
        "ERR_EMPTY" => "令牌为空，未写入",
        _ => return None,
    })
}

/// 失败文案：远端脚本的阶段标记优先（精确、可行动）；否则按 ssh 层失败附 stderr 尾部
/// （255 = 连接 / 认证失败，原文如 `Permission denied (publickey)` 即诊断信息）。
fn remote_failure(stderr: &str, code: Option<i32>) -> String {
    for line in stderr.lines().rev() {
        let line = line.trim();
        if let Some(got) = line.strip_prefix("ERR_VERSION:") {
            return format!("解包后 CLI 自检失败（--version 输出 {got:?}），旧版本未改动");
        }
        if let Some(msg) = marker_message(line) {
            return msg.to_string();
        }
    }
    let tail = tail_chars(stderr.trim(), STDERR_TAIL);
    let tail = if tail.is_empty() { "（无输出）".to_string() } else { tail };
    match code {
        Some(255) => format!("SSH 连接失败：{tail}"),
        Some(c) => format!("远端执行失败（exit {c}）：{tail}"),
        None => format!("ssh 会话被信号终止：{tail}"),
    }
}

// ---------------------------------------------------------------------------
// 服务门面
// ---------------------------------------------------------------------------

pub struct RemoteCliService {
    settings: Arc<SettingsService>,
    activity: Arc<Activity>,
    /// 应用数据目录：隧道净化 ssh 配置的所在（与隧道同一份，别名/密钥解析一致）
    data_dir: PathBuf,
}

/// 一次性会话结果。
struct RemoteOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl RemoteCliService {
    pub fn new(settings: Arc<SettingsService>, activity: Arc<Activity>, data_dir: PathBuf) -> Self {
        RemoteCliService { settings, activity, data_dir }
    }

    /// 远程接入配置（目标 / 令牌 / 上游代理）。未开启 → Err（命令层前置条件）。
    fn remote(&self) -> Result<(String, String, String), String> {
        let view = self.settings.get().map_err(|e| e.to_string())?;
        if !view.remote_access_enabled || view.remote_access_ssh_target.is_empty() {
            return Err("远程接入未开启".into());
        }
        Ok((
            view.remote_access_ssh_target,
            view.remote_access_token,
            view.upstream_proxy,
        ))
    }

    pub async fn probe(&self) -> Result<RemoteCliStatus, String> {
        let (target, _, _) = self.remote()?;
        Ok(status_from(self.probe_raw(&target).await?, env!("CARGO_PKG_VERSION")))
    }

    /// 安装 / 更新（同一动作：把当前应用版本的 CLI 放到远端）并同步令牌。
    ///
    /// 安装目录 = 现有 CLI 所在目录（原目录覆盖：装到别处会在 PATH 里留下新旧两份互相遮蔽，
    /// 探测永远报旧版本）；不存在则 `~/.local/bin`。目录不可写时显式失败，不静默换目录。
    pub async fn install(&self) -> Result<RemoteCliStatus, String> {
        let (target, _, upstream) = self.remote()?;
        let version = env!("CARGO_PKG_VERSION");
        let raw = self.probe_raw(&target).await?;
        let triple = target_triple(&raw.os, &raw.arch).ok_or_else(|| {
            format!("云桌面平台（{}-{}）没有 CLI 产物，请手动安装", raw.os, raw.arch)
        })?;
        let url = release_url(version, triple);
        let bytes = download_asset(&url, &upstream, version).await?;
        let dir_expr = if raw.path.is_empty() {
            "\"$HOME/.local/bin\"".to_string()
        } else {
            shq(&parent_dir(&raw.path))
        };
        let script = install_script(version, &dir_expr)?;
        let out = run_remote(&self.data_dir, &target, &script, &bytes, INSTALL_TIMEOUT).await?;
        ensure_ok(&out)?;
        // 令牌随安装一并写入（stdin 只能承载一路字节流，故第二个会话）。二进制已就位，
        // 令牌失败必须如实区分，否则用户看到报错会以为什么都没装。
        // 写入前重读：探测 + 下载 + 推送最长可达数分钟，期间用户可能已轮换令牌，
        // 用开工时的快照会把已失效的旧令牌推回云桌面（目标仍取开工时的值，与二进制落点一致）
        let (_, token, _) = self.remote()?;
        let status = self
            .write_token(&target, token.as_bytes())
            .await
            .map_err(|e| format!("CLI 已安装到云桌面，但令牌同步失败：{e}"))?;
        self.activity.record(
            "info",
            "remote_cli_installed",
            None,
            None,
            &format!("云桌面 CLI 已安装/更新至 v{version}：{target}"),
        );
        Ok(status)
    }

    /// 仅同步令牌（轮换后调用；返回写入后的探测状态）。
    pub async fn sync_token(&self) -> Result<RemoteCliStatus, String> {
        let (target, token, _) = self.remote()?;
        if token.is_empty() {
            return Err("访问令牌尚未生成".into());
        }
        let status = self.write_token(&target, token.as_bytes()).await?;
        self.activity.record(
            "warn",
            "remote_token_synced",
            None,
            None,
            &format!("访问令牌已同步到云桌面：{target}"),
        );
        Ok(status)
    }

    async fn probe_raw(&self, target: &str) -> Result<ProbeRaw, String> {
        let out =
            run_remote(&self.data_dir, target, &probe_script(), &[], PROBE_TIMEOUT).await?;
        ensure_ok(&out)?;
        parse_probe(&out.stdout)
    }

    async fn write_token(&self, target: &str, token: &[u8]) -> Result<RemoteCliStatus, String> {
        let out = run_remote(&self.data_dir, target, &token_script(), token, PROBE_TIMEOUT).await?;
        ensure_ok(&out)?;
        Ok(status_from(parse_probe(&out.stdout)?, env!("CARGO_PKG_VERSION")))
    }
}

fn ensure_ok(out: &RemoteOutput) -> Result<(), String> {
    if out.code == Some(0) {
        Ok(())
    } else {
        Err(remote_failure(&out.stderr, out.code))
    }
}

/// 从 GitHub Release 下载产物并与 Release 附带的 `.sha256` 比对。出口只由「上游代理」设置决定
/// （`.no_proxy()` 排除环境变量 / 系统代理干扰，与 hosts 拉取同策略）。
/// 校验和与产物同源：拦的是 CDN / 代理吐错产物、缓存串包这类事故（拦不住 Release 本身被替换，
/// 那不在威胁模型内——产物会在云桌面以用户身份执行，校验缺失就显式失败）。
async fn download_asset(url: &str, upstream: &str, version: &str) -> Result<Vec<u8>, String> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(DOWNLOAD_TIMEOUT);
    let parsed = parse_upstream(upstream).map_err(|e| format!("上游代理设置无效：{e}"))?;
    if let Some(u) = parsed {
        let proxy = reqwest::Proxy::all(u.to_url()).map_err(|e| format!("上游代理无效：{e}"))?;
        builder = builder.proxy(proxy);
    }
    let client = builder.build().map_err(|e| format!("构建 HTTP 客户端失败：{e}"))?;
    let bytes = http_get(
        &client,
        url,
        &format!("Release 中没有 v{version} 的 CLI 产物（该版本尚未发布？）"),
    )
    .await?;
    if bytes.len() < 2 || bytes[0] != 0x1f || bytes[1] != 0x8b {
        return Err("下载内容不是 gzip 产物（代理返回了错误页？）".into());
    }
    let sum_url = format!("{url}.sha256");
    let sum = http_get(
        &client,
        &sum_url,
        "Release 缺少产物校验和文件，无法验证完整性",
    )
    .await?;
    let expected = parse_sha256_file(&String::from_utf8_lossy(&sum))?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        return Err(format!(
            "产物 sha256 校验不一致，已中止安装（期望 {expected}，实际 {actual}）"
        ));
    }
    Ok(bytes)
}

/// HTTP GET → 全部字节；非 2xx 显式失败（404 用调用方的语义化提示）。
async fn http_get(client: &reqwest::Client, url: &str, not_found_hint: &str) -> Result<Vec<u8>, String> {
    let resp = client.get(url).send().await.map_err(|e| format!("下载失败：{e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            404 => format!("{not_found_hint}（HTTP 404）：{url}"),
            s => format!("下载失败（HTTP {s}）：{url}"),
        });
    }
    resp.bytes().await.map(|b| b.to_vec()).map_err(|e| format!("下载中断：{e}"))
}

/// 解析 `shasum -a 256` / `sha256sum` 格式（`<hex>  <文件名>`）：取首个空白分隔字段，
/// 大小写不敏感；长度 / 字符集不对视为格式错误（而不是拿错值去比对）。
fn parse_sha256_file(text: &str) -> Result<String, String> {
    let hex = text.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("校验和文件格式无法解析：{text:?}"));
    }
    Ok(hex)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// 一次性 ssh 会话：`stdin` 写完即关闭（EOF），stdout/stderr 与 wait 并发收集
/// （不并发读会在输出超过管道缓冲时死锁）。
/// 超时 → drop child → `kill_on_drop` **只杀本地 ssh 客户端**：无 tty 时 sshd 不向远端发 SIGHUP，
/// 远端脚本不会随之中止——`cat` 随 stdin EOF 退出后脚本以 ERR_* 结束，`chrome-host status`
/// 有自身 3s 连接 / 30s 总超时，终会自行结束；不会留下常驻进程。
async fn run_remote(
    data_dir: &Path,
    target: &str,
    script: &str,
    stdin: &[u8],
    timeout: Duration,
) -> Result<RemoteOutput, String> {
    let config = refresh_tunnel_config(Some(data_dir));
    let args = ssh_command_args(target, config.as_deref(), script);
    let mut cmd = tokio::process::Command::new("ssh");
    #[cfg(target_os = "windows")]
    cmd.creation_flags(crate::infrastructure::platform::win32::CREATE_NO_WINDOW);
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 ssh：{e}"))?;
    let mut stdin_h = child.stdin.take().ok_or("ssh stdin 未管道化")?;
    let mut stdout_h = child.stdout.take().ok_or("ssh stdout 未管道化")?;
    let mut stderr_h = child.stderr.take().ok_or("ssh stderr 未管道化")?;

    let payload = stdin.to_vec();
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    // 写入失败（ssh 提前退出导致断管）不单独报错：真正的退出原因在 stderr / exit code
    let write = async move {
        let _ = stdin_h.write_all(&payload).await;
    };
    let joined = tokio::time::timeout(timeout, async {
        let (_, (out, err), status) = tokio::join!(
            write,
            async {
                tokio::join!(stdout_h.read_to_end(&mut out_buf), stderr_h.read_to_end(&mut err_buf))
            },
            child.wait()
        );
        (out.is_ok(), err.is_ok(), status)
    })
    .await;
    match joined {
        Ok((out_ok, err_ok, status)) => {
            if !out_ok || !err_ok {
                tracing::warn!("[remote-cli] 读取 ssh 输出中断（stdout ok={out_ok}, stderr ok={err_ok}）");
            }
            let status = status.map_err(|e| format!("ssh 会话异常：{e}"))?;
            Ok(RemoteOutput {
                code: status.code(),
                stdout: String::from_utf8_lossy(&out_buf).into_owned(),
                stderr: String::from_utf8_lossy(&err_buf).into_owned(),
            })
        }
        Err(_) => Err(format!(
            "操作超时（{} 秒），已终止 ssh 会话；请检查网络与云桌面可达性",
            timeout.as_secs()
        )),
    }
}

// ---- Tauri commands（GUI 设置页调用；机器级操作，不走 Agent API 公开契约——同 cli_tool）----

#[tauri::command]
pub async fn remote_cli_probe(state: State<'_, RemoteCliService>) -> Result<RemoteCliStatus, String> {
    state.probe().await
}

#[tauri::command]
pub async fn remote_cli_install(
    state: State<'_, RemoteCliService>,
) -> Result<RemoteCliStatus, String> {
    state.install().await
}

#[tauri::command]
pub async fn remote_cli_sync_token(
    state: State<'_, RemoteCliService>,
) -> Result<RemoteCliStatus, String> {
    state.sync_token().await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn app_version() -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    #[test]
    fn triple_mapping_matches_release_matrix() {
        assert_eq!(target_triple("linux", "x86_64"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(target_triple("darwin", "arm64"), Some("aarch64-apple-darwin"));
        assert_eq!(target_triple("darwin", "aarch64"), Some("aarch64-apple-darwin"));
        assert_eq!(target_triple("darwin", "x86_64"), Some("x86_64-apple-darwin"));
        // 无产物的平台必须显式为 None：安装按钮据此隐藏，而不是下载 404 后才报错
        assert_eq!(target_triple("windows", "x86_64"), None);
        assert_eq!(target_triple("linux", "aarch64"), None);
    }

    #[test]
    fn release_url_only_accepts_safe_version() {
        assert!(is_safe_version("0.8.3"));
        assert!(is_safe_version("1.0.0-beta.1"));
        // 版本会嵌进 URL 与远端脚本：含 shell 元字符 / 路径分隔符必须拒绝
        assert!(!is_safe_version("0.8.3'; rm -rf /"));
        assert!(!is_safe_version("../evil"));
        assert!(!is_safe_version(""));
        assert!(install_script("0.8.3'; x", "'/tmp'").is_err());
        assert_eq!(
            release_url("0.8.3", "x86_64-unknown-linux-musl"),
            "https://github.com/augustVino/chrome-host/releases/download/v0.8.3/chrome-host-cli-0.8.3.x86_64-unknown-linux-musl.tar.gz"
        );
    }

    /// ssh 把命令段原样交给远端登录 shell：脚本必须是单个 argv 且经 sh -c 单引号包裹，
    /// 否则脚本内的引号在传递中丢失。一次性会话不得携带 -N / -R（那是隧道的参数）。
    #[test]
    fn ssh_args_wrap_script_in_single_argv() {
        let script = "echo 'hi there';\nprintf 'os=%s\\n' linux";
        let args = ssh_command_args("user@example.com", Some(Path::new("/tmp/cfg")), script);
        assert_eq!(args[0], "-F");
        assert_eq!(args[1], "/tmp/cfg");
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"ConnectTimeout=10".to_string()));
        assert!(!args.iter().any(|a| a == "-N" || a == "-R"), "一次性会话不能带隧道参数");
        let target_idx = args.iter().position(|a| a == "user@example.com").unwrap();
        assert_eq!(args.len(), target_idx + 2, "target 之后只有一个命令 argv");
        let cmd = args.last().unwrap();
        assert!(cmd.starts_with("sh -c '"), "实际：{cmd}");
        assert!(cmd.contains("'\\''"), "脚本内单引号必须转义，实际：{cmd}");
        assert!(cmd.ends_with('\''));
    }

    #[test]
    fn shq_round_trips_quotes() {
        assert_eq!(shq("plain"), "'plain'");
        assert_eq!(shq("a'b"), "'a'\\''b'");
    }

    #[test]
    fn parent_dir_handles_root_and_relative() {
        assert_eq!(parent_dir("/usr/local/bin/chrome-host"), "/usr/local/bin");
        assert_eq!(parent_dir("/chrome-host"), "/");
        assert_eq!(parent_dir("bin/chrome-host"), "bin");
        assert_eq!(parent_dir("chrome-host"), ".");
    }

    #[test]
    fn parse_probe_reads_known_keys_only() {
        let out = "os=linux\narch=x86_64\npath=/home/a/.local/bin/chrome-host\nversion=0.8.3\napi=10\nnoise=ignored\n";
        let raw = parse_probe(out).unwrap();
        assert_eq!(raw, ProbeRaw {
            os: "linux".into(),
            arch: "x86_64".into(),
            path: "/home/a/.local/bin/chrome-host".into(),
            version: "0.8.3".into(),
            api: Some(10),
        });
        let st = status_from(raw, "0.8.3");
        assert!(st.up_to_date);
        assert_eq!(st.api_exit, Some(10), "令牌失效必须原样透出退出码，由 UI 决定文案");

        let raw = parse_probe("os=darwin\narch=arm64\npath=\nversion=\napi=\n").unwrap();
        assert_eq!(raw.path, "");
        assert!(raw.api.is_none(), "未安装时 api 为空串 → None");
        let st = status_from(raw, "0.8.3");
        assert!(st.installed_path.is_none() && !st.up_to_date);
        assert_eq!(st.target_triple.as_deref(), Some("aarch64-apple-darwin"));

        assert!(parse_probe("").is_err(), "空输出不是合法探测结果");
        assert!(parse_probe("Warning: Permanently added 'cloud-desktop' to the list of known hosts.\n").is_err());
    }

    #[test]
    fn failure_messages_prefer_stage_markers() {
        assert!(remote_failure("ERR_INSTALL\n", Some(1)).contains("无法写入安装目录"));
        assert!(remote_failure("x\nERR_VERSION:chrome-host 0.8.1\n", Some(1)).contains("0.8.1"));
        let ssh_err = remote_failure("user@example.com: Permission denied (publickey).\n", Some(255));
        assert!(ssh_err.starts_with("SSH 连接失败") && ssh_err.contains("Permission denied"), "{ssh_err}");
        assert!(remote_failure("", Some(255)).contains("无输出"));
    }

    /// stderr 尾部截取不得切在多字节字符中间（旧 `stderr_tail` 按字节切片会 panic，
    /// 在 #[tauri::command] 内被捕获成 "TODO: panic" 丢失真实诊断）。远端登录 banner / 
    /// ERR_VERSION 的 `--version` 输出均可含非 ASCII
    #[test]
    fn failure_tail_never_splits_multibyte_char() {
        let stderr = format!("{}{}", "a".repeat(10), "中".repeat(200));
        assert!(!stderr.trim().is_char_boundary(stderr.trim().len() - STDERR_TAIL), "样本前提：切点非边界");
        let msg = remote_failure(&stderr, Some(255));
        assert!(msg.starts_with("SSH 连接失败："));
        let tail = msg.strip_prefix("SSH 连接失败：").unwrap();
        assert!(tail.starts_with('中') && tail.len() <= STDERR_TAIL, "首字符完整且不超限");
    }

    /// 在本机以隔离环境（HOME / PATH 指向临时目录）真跑脚本：验证 POSIX 合法性与安装语义——
    /// 解包 → 自检 → 原子替换；自检失败时旧二进制原样保留。
    fn run_local(script: &str, stdin: &[u8], home: &Path, path_prefix: &str) -> (bool, String, String) {
        use std::io::Write as _;
        use std::process::Command;
        let mut child = Command::new("/bin/sh")
            .args(["-c", script])
            .env_clear()
            .env("HOME", home)
            .env("PATH", format!("{path_prefix}:/usr/bin:/bin"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// 造一个假 CLI：`--version` 输出 `chrome-host <ver>`，`status` 退出 7（任意可识别值）。
    fn fake_cli(dir: &Path, ver: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("chrome-host");
        std::fs::write(
            &p,
            format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'chrome-host {ver}'; exit 0; fi\nexit 7\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }

    fn tgz_of(file: &Path) -> Vec<u8> {
        let out = std::process::Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(file.parent().unwrap())
            .arg(file.file_name().unwrap())
            .output()
            .expect("本机 tar");
        assert!(out.status.success(), "tar 失败: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    struct TempHome(PathBuf);
    impl TempHome {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("ch-remote-cli-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempHome(p)
        }
    }
    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn install_script_installs_into_given_dir_and_reports() {
        let home = TempHome::new("install");
        let payload = tgz_of(&fake_cli(&home.0.join("payload"), "9.9.9"));
        let bin = home.0.join("bin");
        let script = install_script("9.9.9", &shq(&bin.to_string_lossy())).unwrap();
        let (ok, stdout, stderr) = run_local(&script, &payload, &home.0, &bin.to_string_lossy());
        assert!(ok, "{stderr}");
        let raw = parse_probe(&stdout).unwrap();
        assert_eq!(raw.path, bin.join("chrome-host").to_string_lossy());
        assert_eq!(raw.version, "9.9.9", "安装后探测必须看到新版本");
        assert_eq!(raw.api, Some(7), "status 退出码原样透出");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(bin.join("chrome-host")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
        assert!(!bin.join(".chrome-host.new").exists(), "临时文件不得残留");
        assert_no_leftover(&bin, ".chrome-host.new");
    }

    #[test]
    fn install_script_keeps_old_binary_when_self_check_fails() {
        let home = TempHome::new("selfcheck");
        // 产物版本与期望不符（模拟架构错配 / 错误产物）：自检必须拦下，旧版本不动
        let payload = tgz_of(&fake_cli(&home.0.join("payload"), "0.0.1"));
        let bin = home.0.join("bin");
        let old = fake_cli(&bin, "1.1.1");
        let before = std::fs::read_to_string(&old).unwrap();
        let script = install_script("9.9.9", &shq(&bin.to_string_lossy())).unwrap();
        let (ok, _, stderr) = run_local(&script, &payload, &home.0, &bin.to_string_lossy());
        assert!(!ok);
        assert!(stderr.contains("ERR_VERSION:chrome-host 0.0.1"), "{stderr}");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), before, "旧二进制必须原样保留");
    }

    #[test]
    fn probe_script_falls_back_to_user_dirs_off_path() {
        let home = TempHome::new("probe");
        fake_cli(&home.0.join(".local/bin"), "2.2.2");
        // PATH 里没有 chrome-host（模拟非交互 ssh 的最小 PATH）：靠目录回退找到
        let (ok, stdout, stderr) = run_local(&probe_script(), &[], &home.0, &home.0.join("nowhere").to_string_lossy());
        assert!(ok, "{stderr}");
        let raw = parse_probe(&stdout).unwrap();
        assert_eq!(raw.path, home.0.join(".local/bin/chrome-host").to_string_lossy());
        assert_eq!(raw.version, "2.2.2");
        assert_eq!(raw.api, Some(7));
        assert!(!raw.os.is_empty() && !raw.arch.is_empty(), "平台字段必须非空");

        // 未安装：path/version 空、api 空
        let home2 = TempHome::new("probe-none");
        let (ok, stdout, _) = run_local(&probe_script(), &[], &home2.0, &home2.0.join("nowhere").to_string_lossy());
        assert!(ok);
        let raw = parse_probe(&stdout).unwrap();
        assert!(raw.path.is_empty() && raw.version.is_empty() && raw.api.is_none());
    }

    #[test]
    fn token_script_writes_0600_file_at_cli_path_and_rotates() {
        let home = TempHome::new("token");
        let (ok, _, stderr) = run_local(&token_script(), b"first-token", &home.0, &home.0.join("nowhere").to_string_lossy());
        assert!(ok, "{stderr}");
        let file = home.0.join(".config/chrome-host/token");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first-token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "令牌文件必须仅属主可读写");
        }
        // 轮换 = 覆盖，不追加、不留 .new
        let (ok, _, stderr) = run_local(&token_script(), b"second-token", &home.0, &home.0.join("nowhere").to_string_lossy());
        assert!(ok, "{stderr}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second-token");
        assert!(!home.0.join(".config/chrome-host/token.new").exists());
        assert_no_leftover(&home.0.join(".config/chrome-host"), "token.new");
        // 空令牌必须被拒绝（否则远端拿着空凭证 401 却查不出原因）
        let (ok, _, stderr) = run_local(&token_script(), b"", &home.0, &home.0.join("nowhere").to_string_lossy());
        assert!(!ok && stderr.contains("ERR_EMPTY"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second-token", "空写入不得破坏现有令牌");
        assert_no_leftover(&home.0.join(".config/chrome-host"), "token.new");
    }

    /// 目录内不得残留任何以 prefix 开头的临时文件（临时名带 $$：并发安装不争抢，失败由 EXIT trap 清理）
    fn assert_no_leftover(dir: &Path, prefix: &str) {
        let leftovers: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(prefix))
            .collect();
        assert!(leftovers.is_empty(), "{prefix}* 残留：{leftovers:?}");
    }

    /// 临时名必须带 $$：两次并发安装各写各的临时文件，末尾 mv 原子替换，互不覆盖半成品
    #[test]
    fn temp_names_are_pid_suffixed_and_cleaned_by_trap() {
        assert!(install_script("1.0.0", "'/tmp/x'").unwrap().contains("\"$dir/.chrome-host.new.$$\""));
        assert!(token_script().contains("\"$d/token.new.$$\""));
        assert!(token_script().contains("trap 'rm -f \"$d/token.new.$$\"' EXIT"), "失败路径靠 trap 清半成品");
    }

    /// Release 校验和文件格式（shasum -a 256 / sha256sum 都是 `<hex>  <文件名>`）：只取首字段、
    /// 大小写不敏感；长度 / 字符集不对必须报格式错误，而不是拿错值去比对
    #[test]
    fn sha256_file_parsing_and_known_vectors() {
        let full = format!("{}  chrome-host-cli-1.0.0.x86_64-unknown-linux-musl.tar.gz", "ab".repeat(32));
        assert_eq!(parse_sha256_file(&full).unwrap(), "ab".repeat(32), "取首字段，忽略文件名");
        assert_eq!(
            parse_sha256_file(&format!("{}\n", "AB".repeat(32))).unwrap(),
            "ab".repeat(32),
            "大小写不敏感、无文件名、尾随换行都合法"
        );
        assert!(parse_sha256_file("").is_err(), "空文件");
        assert!(parse_sha256_file(&"ab".repeat(31)).is_err(), "长度不对");
        assert!(parse_sha256_file(&format!("{}  x", "zz".repeat(32))).is_err(), "非十六进制");
        // 标准向量：空串与 "abc" 的 SHA-256
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn app_version_constant_is_embeddable() {
        // 版本会进 URL 与脚本：编译期常量也必须通过白名单（CI 注入异常值时在此暴露）
        assert!(is_safe_version(app_version()));
    }
}
