//! 远程接入隧道监督器：单条静态 SSH 反向转发（目标机 17890 → 本机 17891）。
//!
//! 设计要点：
//! - **守尸包裹**：ssh 经 `/bin/sh` 包裹 spawn，stdin 是 socketpair（app 持另一端）。
//!   app 无论怎么死（含 SIGKILL），内核关闭其 fd → 包裹层 `cat` 读到 EOF → kill ssh
//!   → 孤儿不产生。这是内核 fd 生命周期保证，与信号、清理代码无关。
//! - **状态机** disabled / connecting / connected / reconnecting，退避 3/6/12/30s 无限重试；
//!   非 unix 主机（Windows）无法运行守尸包裹，收敛为 `unsupported`（不 spawn、不重试）。
//! - **判活推理**：BatchMode（无交互挂起）+ ConnectTimeout（无 TCP 挂起）+
//!   ExitOnForwardFailure（无半通）⇒ 子进程存活 >20s 即 established。
//! - **启动对账**：spawn 前 pgrep 特征串清理孤儿（守尸机制之外的人祸兜底）。
//! - **stale 自愈**：stderr 命中 bind 失败特征 → 一次性 ssh 会话在远端杀 stale sshd。
//!
//! spawn 技术样板（进程组 / stderr 排水 / TERM→KILL）取自
//! `infrastructure/process/manager.rs` 平台实现段；不走 ProcessManager trait
//! （该 trait 为 Chrome 专属：LaunchSpec 携带 user-data-dir / cdp-port）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::Notify;

/// 远端转发端口（目标机侧监听）——与本地 Agent API 同号，远程客户端零配置。
pub const REMOTE_PORT: u16 = 17890;
/// 隧道落地监听端口（本机鉴权监听器，见 api::server）。
pub const LOCAL_LANDING_PORT: u16 = 17891;
/// `-R` 转发规格：既是 ssh 参数，也是孤儿对账的 pgrep 特征串。
pub const FORWARD_SPEC: &str = "17890:127.0.0.1:17891";

/// ssh 命令行参数（除 `-R` 与 target 外的全部），逐条依据见下。
///
/// `-F <净化配置>`：指向应用数据目录里剔除转发行后的用户配置副本——
/// ① 用户 ~/.ssh/config 的 RemoteForward（如代理转发 7890）不进入应用隧道，
///    其 bind 失败不会在 ExitOnForwardFailure 下杀死本隧道（真机实测）；
/// ② 别名/HostName/IdentityFile/ProxyJump 解析完整保留，目标仍可写 "user@example.com"。
/// 注意不能用 ClearAllForwardings：它连命令行 -R 一并清除（真机实测），
/// 隧道会零转发却零报错地"假活"。
///
/// `-o ControlMaster=no -o ControlPath=none`：隧道独占一条连接。用户 ~/.ssh/config 常配
/// `ControlMaster auto`（净化配置原样保留）：本机已有到目标的复用主连接时，本进程退化为
/// mux client——`ssh -N -R` 经主连接申请完转发后立即 exit 0 且无任何 stderr，与下方
/// 「子进程存活 >20s 即 established」的判活推理冲突，监督器会每 30s 误判重连一次
/// （真机实测 2 天 5,700+ 次）。命令行 -o 优先级高于 -F 配置，显式关闭后判活推理重新成立。
pub const SSH_OPTIONS: &[&str] = &[
    "-N",
    "-o",
    "ExitOnForwardFailure=yes",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=none",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=30",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    "StrictHostKeyChecking=accept-new",
];

/// 子进程存活该时长即判 established（2×ConnectTimeout 裕量，配合判活推理）。
const CONNECTED_GRACE_MS: i64 = 20_000;
/// 监控轮询间隔。
const MONITOR_TICK: Duration = Duration::from_millis(500);
/// 重连退避序列（封顶 30s）。
const BACKOFF_SECS: [u64; 4] = [3, 6, 12, 30];
/// stderr 环形缓冲上限（bind 失败等诊断信息足够）。
const STDERR_RING_CAP: usize = 4096;
/// stderr 中 bind 失败的特征串（触发远端 stale 自愈）。
const STALE_SIGNATURE: &str = "remote port forwarding failed for listen port";

/// 守尸包裹脚本（两次实测修正后的终版）：
/// - `exec 3<&0` 先备份 stdin：POSIX sh 对后台任务会把 stdin 重定向为 /dev/null，
///   EOF 观察子壳必须显式读 fd3 才能看到真实管道（否则秒读 EOF 误杀）；
/// - `( cat <&3; kill $p ) &`：stdin EOF（app 死亡）→ kill ssh（孤儿防护）；
/// - `wait $p`：ssh 死亡（任何原因）→ sh 随即退出（监督器 try_wait 秒级感知；
///   旧版 cat 在前台阻塞会掩盖 ssh 死亡，状态机盲停在 connected）。
///
/// 双向监控任一先发生均正确收敛。
const WRAPPER_SCRIPT: &str =
    "exec 3<&0; \"$@\" & p=$!; ( cat <&3 >/dev/null; kill $p ) & c=$!; wait $p; kill $c 2>/dev/null; wait $c 2>/dev/null";

/// 状态变更回调（TunnelService 落 Activity 审计；测试注入收集器）。
pub type EventSink = Arc<dyn Fn(&str) + Send + Sync>;

/// 对外状态快照（GET /api/v1/remote-access/status 响应体，camelCase）。
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStatus {
    pub enabled: bool,
    pub target: String,
    /// disabled | connecting | connected | reconnecting
    pub state: String,
    pub last_error: Option<String>,
    /// 进入当前 state 的时刻（epoch ms）
    pub since: i64,
    pub pid: Option<u32>,
    /// 重连次数（本次 enabled 会话累计）
    pub restarts: u32,
    /// 本机落地监听器 17891 是否已就绪（api::server::serve_remote 维护）。
    /// 隧道 connected 但此值为 false 时，远端流量会落到本机其它进程而非本应用
    pub landing_ready: bool,
}

#[derive(Debug)]
struct Current {
    state: String,
    last_error: Option<String>,
    since: i64,
    pid: Option<u32>,
    restarts: u32,
}

#[derive(Debug, Clone, PartialEq)]
struct Desired {
    enabled: bool,
    target: String,
    /// 配置代数：变化即触发子进程重启（同值 apply 不 bump，幂等）
    generation: u64,
}

struct Shared {
    desired: Mutex<Desired>,
    current: Mutex<Current>,
    /// 进程组 id（= 包裹层 sh 的 pid，process_group(0) 使其为组长）
    pgid: Mutex<Option<u32>>,
    /// socketpair 的 app 侧：持有即存活前提；drop 触发包裹层 EOF 杀链
    #[cfg(unix)]
    pipe: Mutex<Option<std::os::unix::net::UnixStream>>,
    /// 非 unix 平台无 socketpair，占位保字段形态（恒 None）
    #[cfg(not(unix))]
    pipe: Mutex<Option<()>>,
    shutdown: AtomicBool,
    /// 落地监听器 17891 就绪标记（serve_remote 绑定成功置 true、serve 退出置 false）
    landing_ready: AtomicBool,
    stderr_ring: Mutex<Vec<u8>>,
    /// 守护的子进程程序名（生产 "ssh"；测试注入 sleep 等）
    child_program: String,
    /// 应用数据目录（净化配置写入位）；None = 不净化（测试）
    data_dir: Option<std::path::PathBuf>,
}

#[cfg_attr(not(test), allow(dead_code))]
fn new_shared(child_program: &str) -> Arc<Shared> {
    new_shared_with_dir(child_program, None, true)
}

fn new_shared_with_dir(
    child_program: &str,
    data_dir: Option<std::path::PathBuf>,
    landing_ready: bool,
) -> Arc<Shared> {
    Arc::new(Shared {
        desired: Mutex::new(Desired { enabled: false, target: String::new(), generation: 0 }),
        current: Mutex::new(Current {
            state: "disabled".into(),
            last_error: None,
            since: chrono::Utc::now().timestamp_millis(),
            pid: None,
            restarts: 0,
        }),
        pgid: Mutex::new(None),
        pipe: Mutex::new(None),
        shutdown: AtomicBool::new(false),
        landing_ready: AtomicBool::new(landing_ready),
        stderr_ring: Mutex::new(Vec::new()),
        child_program: child_program.to_string(),
        data_dir,
    })
}

/// 取文本末尾至多 `max_bytes` 字节的片段，起点落在字符边界上（字节切片切在
/// 多字节字符中间会 panic——ssh stderr 的远端 banner / 本地化输出常含非 ASCII）。
/// `len <= max_bytes` 原样返回。`take_stderr_tail` 与 remote_cli 的 `stderr_tail` 共用。
pub(crate) fn tail_chars(text: &str, max_bytes: usize) -> String {
    let start = text.len().saturating_sub(max_bytes);
    if start == 0 {
        return text.to_string();
    }
    // start 不是边界则向后（len 方向）退到最近边界（最多 +3 字节；len 处恒为边界，必命中）
    let start = (start..=text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    text[start..].to_string()
}

/// 组装 ssh 参数（不含程序名；target 恒为最后一个参数）。纯函数便于单测。
/// `config`：净化配置路径（Some 时插入 `-F <path>`，位于参数首部）。
pub fn build_ssh_args(target: &str, config: Option<&std::path::Path>) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(path) = config {
        args.push("-F".into());
        args.push(path.to_string_lossy().into_owned());
    }
    args.extend(SSH_OPTIONS.iter().map(|s| s.to_string()));
    args.push("-R".into());
    args.push(FORWARD_SPEC.into());
    args.push(target.to_string());
    args
}

/// 剔除用户 ssh 配置中的全部转发指令行（Remote/Local/Dynamic Forward，
/// 大小写不敏感、容忍前导空白）。纯函数便于单测。
fn strip_forward_lines(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let first = line.split_whitespace().next().unwrap_or("");
            !(first.eq_ignore_ascii_case("RemoteForward")
                || first.eq_ignore_ascii_case("LocalForward")
                || first.eq_ignore_ascii_case("DynamicForward"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 生成/刷新净化配置副本（每次 spawn 前调用，跟进用户编辑）：
/// ~/.ssh/config → <data_dir>/ssh-tunnel-config（0600）。
/// 无用户配置或写入失败 → None（降级直用用户配置：仅当其中无冲突转发时可用，
/// 记 warn）。Include 指令引入的转发不在此净化范围（已知边界）。
/// 调用方：隧道每次 spawn 前；remote_cli 的一次性会话（同一份配置，别名/密钥解析一致）。
pub(crate) fn refresh_tunnel_config(data_dir: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let dir = data_dir?;
    // 同进程内两处调用（supervise 每次 spawn 前 / remote_cli 一次性会话前）在不同 worker 上
    // 真并发时会共用同一个 tmp-<pid>：后 rename 者失败、降级不带 -F。串行化整个写+rename
    static REFRESH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serialized = REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = std::env::var("HOME").ok()?;
    let source = std::path::Path::new(&home).join(".ssh").join("config");
    let text = std::fs::read_to_string(&source).ok()?;
    let dest = std::path::Path::new(dir).join("ssh-tunnel-config");
    let filtered = strip_forward_lines(&text);
    // 同目录临时文件 + rename 原子替换：并发调用方（supervise spawn 前 / remote_cli 会话前）
    // 与正在读取配置的 ssh 之间不会读到半写/空文件；临时名带 pid，并发调用各写各的
    let tmp = std::path::Path::new(dir).join(format!("ssh-tunnel-config.tmp-{}", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, filtered.as_bytes()) {
        tracing::warn!("[tunnel] 净化配置写入失败，降级直用用户 ssh 配置: {e}");
        return None;
    }
    // 权限在 rename 之前收紧：目标路径上不存在宽权限窗口（rename 保留权限）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!("[tunnel] 净化配置替换失败，降级直用用户 ssh 配置: {e}");
        return None;
    }
    Some(dest)
}

// ---------------------------------------------------------------------------
// 服务门面
// ---------------------------------------------------------------------------

pub struct TunnelService {
    shared: Arc<Shared>,
    notify: Arc<Notify>,
    sink: EventSink,
    supervisor_started: AtomicBool,
}

impl TunnelService {
    /// 生产构造：状态迁移落 Activity 审计流；data_dir 用于净化 ssh 配置副本。
    pub fn new(activity: Arc<super::activity::Activity>, data_dir: std::path::PathBuf) -> Self {
        let sink: EventSink = Arc::new(move |msg: &str| {
            // 事件名仅允许字母数字与 - / : : _（Tauri 校验），用下划线风格（同 env_alive 先例）
            activity.record("info", "tunnel_state_change", None, None, msg);
        });
        TunnelService {
            shared: new_shared_with_dir("ssh", Some(data_dir), false),
            notify: Arc::new(Notify::new()),
            sink,
            supervisor_started: AtomicBool::new(false),
        }
    }

    /// 注入自定义事件回调的构造（测试/诊断用：无 Activity 依赖）。
    /// 落地监听器标记默认 true：测试不经 serve_remote，按「无监听器也视为就绪」语义，
    /// 否则 connected 场景的 health 判定会被误判为未就绪（生产走 `new()`，默认 false）
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_sink(sink: EventSink) -> Self {
        TunnelService {
            shared: new_shared_with_dir("ssh", None, true),
            notify: Arc::new(Notify::new()),
            sink,
            supervisor_started: AtomicBool::new(false),
        }
    }

    /// 应用目标配置（幂等收敛）：同值 no-op；变化 → 杀旧子进程按新配置重启。
    /// 调用点：main.rs 启动装配、api::settings PUT 成功后（全项目唯一设置写路径的薄壳编排）。
    pub fn apply(&self, enabled: bool, target: &str) {
        // 先释放 desired 守卫再拿 current（不嵌套，与 status 的锁序一致）
        let (wake, was_disabled) = {
            let mut d = self.shared.desired.lock().unwrap();
            if d.enabled == enabled && d.target == target {
                (false, false)
            } else {
                let was_disabled = !d.enabled;
                d.enabled = enabled;
                d.target = target.to_string();
                d.generation += 1;
                (true, was_disabled)
            }
        };
        // restarts 语义是「本次 enabled 会话累计」：关闭再开启归零；
        // 同一会话内改 target 触发的重连不清零（仍是同一会话）
        if wake && was_disabled && enabled {
            self.shared.current.lock().unwrap().restarts = 0;
        }
        #[cfg(not(unix))]
        {
            // 守尸包裹依赖 /bin/sh + socketpair + 进程组，Windows 主机无法运行：
            // 如实报告不可用，不 spawn、不进入无限重连（设置写路径已拒绝开启，
            // 此处兼容数据目录迁移带来的 enabled=true）
            if enabled {
                set_state(
                    &self.shared,
                    &self.sink,
                    "unsupported",
                    None,
                    Some("当前平台不支持远程接入隧道（仅 macOS/Linux 主机）".into()),
                    false,
                );
            } else {
                set_state(&self.shared, &self.sink, "disabled", None, None, false);
            }
            return;
        }
        #[cfg(unix)]
        {
            if enabled && !self.supervisor_started.swap(true, Ordering::SeqCst) {
                tauri::async_runtime::spawn(supervise(
                    self.shared.clone(),
                    self.notify.clone(),
                    self.sink.clone(),
                ));
            }
            if wake {
                self.notify.notify_one();
            }
        }
    }

    /// 状态快照（status 端点 / health 检查共用）。
    pub fn status(&self) -> TunnelStatus {
        let d = self.shared.desired.lock().unwrap().clone();
        let c = self.shared.current.lock().unwrap();
        TunnelStatus {
            enabled: d.enabled,
            target: d.target,
            state: c.state.clone(),
            last_error: c.last_error.clone(),
            since: c.since,
            pid: c.pid,
            restarts: c.restarts,
            landing_ready: self.shared.landing_ready.load(Ordering::SeqCst),
        }
    }

    /// 落地监听器 17891 就绪标记（api::server::serve_remote 调用：绑定成功置 true，serve 退出置 false）。
    pub fn set_landing_ready(&self, ready: bool) {
        self.shared.landing_ready.store(ready, Ordering::SeqCst);
    }

    /// 测试钩子：直接写状态机（supervise 需 tauri runtime，health 判定分支单测不经它）
    #[cfg(test)]
    pub(crate) fn force_state_for_test(&self, state: &str, error: Option<String>) {
        set_state(&self.shared, &self.sink, state, None, error, false);
    }

    /// 测试钩子：直接置 enabled/target（不走 apply，不启动 supervise）
    #[cfg(test)]
    pub(crate) fn force_enabled_for_test(&self, target: &str) {
        let mut d = self.shared.desired.lock().unwrap();
        d.enabled = true;
        d.target = target.to_string();
    }

    /// 应用退出路径（RunEvent::ExitRequested）：置停机标记并**同步**杀进程组。
    /// 不等异步任务调度——退出窗口内监督任务可能不再被调度。
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.notify.notify_one();
        let pgid = *self.shared.pgid.lock().unwrap();
        if let Some(p) = pgid {
            signal_group(p as i32, SIG_TERM);
            std::thread::sleep(Duration::from_millis(200));
            signal_group(p as i32, SIG_KILL);
        }
        *self.shared.pipe.lock().unwrap() = None;
        let mut c = self.shared.current.lock().unwrap();
        c.state = "disabled".into();
        c.pid = None;
    }
}

// ---------------------------------------------------------------------------
// 监督循环
// ---------------------------------------------------------------------------

/// 监督主循环：独立于 TunnelService 生命周期（持 Shared/Notify/EventSink 克隆），
/// 测试可直接以 tokio 驱动（绕过 tauri runtime）。
async fn supervise(shared: Arc<Shared>, notify: Arc<Notify>, on_event: EventSink) {
    let mut last_gen: u64 = 0;
    // 已应用的配置代数：区分「配置驱动的主动重启」（退避清零）与
    // 「崩溃重生」（退避持续累计）——否则 3/6/12/30 序列永远停在第一档
    let mut config_seen: u64 = 0;
    let mut backoff_idx: usize = 0;
    let mut child: Option<std::process::Child> = None;

    loop {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let desired = shared.desired.lock().unwrap().clone();

        if !desired.enabled {
            if let Some(mut c) = child.take() {
                terminate_child(&shared, &mut c);
            } else {
                // 无子进程（含从未启动）：仅收敛状态
                kill_tracked(&shared);
            }
            set_state(&shared, &on_event, "disabled", None, None, false);
            // 等待下一次配置/停机信号（Notify 许可语义：先 notify 后 await 亦即时唤醒）
            notify.notified().await;
            continue;
        }

        // 配置变化（含退出后重生）：杀旧 → 对账 → 起新
        if desired.generation != last_gen {
            if let Some(mut c) = child.take() {
                terminate_child(&shared, &mut c);
            }
            kill_tracked(&shared);
            reconcile_orphans(&shared);
            let program = shared.child_program.clone();
            // 每次 spawn 前刷新净化配置（剔除用户 config 的转发指令，见模块注释）
            let config = refresh_tunnel_config(shared.data_dir.as_deref());
            match spawn_wrapped(&shared, &program, &build_ssh_args(&desired.target, config.as_deref())) {
                Ok(c) => {
                    let pid = c.id();
                    child = Some(c);
                    set_state(&shared, &on_event, "connecting", Some(pid), None, false);
                    last_gen = desired.generation;
                    if desired.generation != config_seen {
                        config_seen = desired.generation;
                        backoff_idx = 0; // 主动（配置驱动）重启不累计退避
                    }
                }
                Err(e) => {
                    set_state(
                        &shared,
                        &on_event,
                        "reconnecting",
                        None,
                        Some(format!("ssh 启动失败: {e}")),
                        true,
                    );
                    backoff_sleep(&notify, BACKOFF_SECS[backoff_idx]).await;
                    backoff_idx = (backoff_idx + 1).min(BACKOFF_SECS.len() - 1);
                    last_gen = 0; // 退避后强制重生
                    continue;
                }
            }
        }

        // 监控 tick：退出检测 / established 判定 / 配置变化响应
        tokio::select! {
            _ = notify.notified() => { /* 回到循环顶重评估（shutdown / 配置变化） */ }
            _ = tokio::time::sleep(MONITOR_TICK) => {
                let Some(c) = child.as_mut() else { last_gen = 0; continue };
                match c.try_wait() {
                    Ok(Some(_)) => {
                        child = None;
                        kill_tracked(&shared); // 清 pgid/pipe 登记
                        let tail = take_stderr_tail(&shared);
                        let stale = tail.contains(STALE_SIGNATURE);
                        let mut err = if tail.is_empty() {
                            format!("ssh 进程退出（目标 {}）", desired.target)
                        } else {
                            tail
                        };
                        if stale {
                            match stale_self_heal(&desired.target) {
                                StaleHeal::MuxCancelled => {
                                    // 本机复用主连接已受理撤销：端口应已释放，退避清零尽快重连
                                    err = format!("{err}；已请本机复用主连接撤销残留转发");
                                    backoff_idx = 0;
                                }
                                StaleHeal::Remote(out) => {
                                    err = format!("{err}；端口占用自愈：{out}");
                                }
                            }
                        }
                        set_state(&shared, &on_event, "reconnecting", None, Some(err), true);
                        backoff_sleep(&notify, BACKOFF_SECS[backoff_idx]).await;
                        backoff_idx = (backoff_idx + 1).min(BACKOFF_SECS.len() - 1);
                        last_gen = 0; // 退避后强制重生
                    }
                    Ok(None) => {
                        // 存活：connecting → connected（存活超过 CONNECTED_GRACE_MS）
                        let mut cur = shared.current.lock().unwrap();
                        if cur.state == "connecting"
                            && chrono::Utc::now().timestamp_millis() - cur.since >= CONNECTED_GRACE_MS
                        {
                            cur.state = "connected".into();
                            cur.last_error = None;
                            cur.pid = child.as_ref().map(|c| c.id());
                            drop(cur);
                            let msg = format!(
                                "隧道已建立: {} → 本机 127.0.0.1:{LOCAL_LANDING_PORT}",
                                desired.target
                            );
                            tracing::info!("[tunnel] {msg}");
                            on_event(&msg);
                        }
                    }
                    Err(e) => {
                        child = None;
                        kill_tracked(&shared);
                        set_state(
                            &shared,
                            &on_event,
                            "reconnecting",
                            None,
                            Some(format!("ssh 状态探测失败: {e}")),
                            true,
                        );
                        backoff_sleep(&notify, BACKOFF_SECS[backoff_idx]).await;
                        backoff_idx = (backoff_idx + 1).min(BACKOFF_SECS.len() - 1);
                        last_gen = 0;
                    }
                }
            }
        }
    }

    // 退出清理：确保无残留
    if let Some(mut c) = child.take() {
        terminate_child(&shared, &mut c);
    } else {
        kill_tracked(&shared);
    }
    set_state(&shared, &on_event, "disabled", None, None, false);
}

/// 退避等待（可被配置变化/停机信号打断，避免改配置要等满 30s）。
async fn backoff_sleep(notify: &Notify, secs: u64) {
    tokio::select! {
        _ = notify.notified() => {}
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
    }
}

// ---------------------------------------------------------------------------
// 子进程管理（守尸包裹 / 对账 / 自愈）
// ---------------------------------------------------------------------------

/// 以守尸包裹 spawn：`sh -c WRAPPER_SCRIPT proxy <program> <args...>`，
/// stdin 为 socketpair（app 侧持有另一端）。失败时管道与 pgid 不登记。
fn spawn_wrapped(
    shared: &Arc<Shared>,
    program: &str,
    args: &[String],
) -> Result<std::process::Child, String> {
    #[cfg(unix)]
    let (app_end, child_end) =
        std::os::unix::net::UnixStream::pair().map_err(|e| format!("socketpair 失败: {e}"))?;

    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(WRAPPER_SCRIPT)
        .arg("proxy")
        .arg(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // socketpair 作为 stdin：app 死亡 → 内核关闭 app 侧 fd → 包裹层 EOF → 杀 ssh。
        // UnixStream → OwnedFd → Stdio（std 无直接 From<UnixStream>）
        let fd: std::os::fd::OwnedFd = child_end.into();
        cmd.stdin(std::process::Stdio::from(fd));
        cmd.process_group(0); // 独立进程组：TERM/KILL 整组回收
    }
    #[cfg(not(unix))]
    {
        cmd.stdin(std::process::Stdio::null());
        tracing::warn!("[tunnel] 当前平台无守尸包裹（socketpair 不可用），孤儿防护降级");
    }

    let mut child = cmd.spawn().map_err(|e| format!("spawn 失败: {e}"))?;

    let pid = child.id();
    *shared.pgid.lock().unwrap() = Some(pid);
    #[cfg(unix)]
    {
        *shared.pipe.lock().unwrap() = Some(app_end);
    }
    shared.stderr_ring.lock().unwrap().clear();

    // stderr 排水线程：环形缓冲保留最近诊断信息（bind 失败/auth 失败都在 stderr）
    if let Some(stderr) = child.stderr.take() {
        let shared_for_ring = Arc::clone(shared);
        if let Err(e) = std::thread::Builder::new()
            .name("tunnel-stderr".into())
            .spawn(move || {
                use std::io::Read;
                let mut reader = stderr;
                let mut buf = [0u8; 512];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut ring = shared_for_ring.stderr_ring.lock().unwrap();
                            if ring.len() + n > STDERR_RING_CAP {
                                let overflow = ring.len() + n - STDERR_RING_CAP;
                                ring.drain(..overflow);
                            }
                            ring.extend_from_slice(&buf[..n]);
                        }
                    }
                }
            })
        {
            // 线程创建失败时 child 已 spawn、pgid/pipe 已登记——调用方按 spawn 失败
            // 处理不会 terminate 它。child.kill() 只杀守尸 sh（WRAPPER_SCRIPT fork
            // ssh 后 wait），组内 ssh 与子 shell 仍存活——补整组 SIGKILL；残余由
            // 下一轮 kill_tracked（drop app_end → EOF → 子 shell 杀 ssh）+
            // reconcile_orphans 特征串兜底收敛
            let pgid = *shared.pgid.lock().unwrap();
            if let Some(p) = pgid {
                signal_group(p as i32, SIG_KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "stderr 排水线程启动失败（已杀守尸 sh 并整组 SIGKILL，残余 ssh 由对账回收）: {e}"
            ));
        }
    }
    tracing::info!("[tunnel] ssh 已启动: pid={pid} target 见状态");
    Ok(child)
}

/// 终止受管子进程：TERM 整组 → wait 收割包裹层 → KILL 残余组员兜底 → 清登记。
fn terminate_child(shared: &Shared, child: &mut std::process::Child) {
    let pgid = *shared.pgid.lock().unwrap();
    if let Some(p) = pgid {
        signal_group(p as i32, SIG_TERM);
    }
    let _ = child.wait(); // TERM 后组员（cat/ssh）退出，sh 收尾随即退出
    if let Some(p) = pgid {
        signal_group(p as i32, SIG_KILL);
    }
    kill_tracked(shared);
}

/// 清理 pgid / pipe 登记（进程已死路径共用）。
fn kill_tracked(shared: &Shared) {
    *shared.pgid.lock().unwrap() = None;
    *shared.pipe.lock().unwrap() = None;
}

/// 取走 stderr 环形缓冲的尾部诊断文本（并清空）。
fn take_stderr_tail(shared: &Shared) -> String {
    let mut ring = shared.stderr_ring.lock().unwrap();
    let text = String::from_utf8_lossy(&ring).trim().to_string();
    ring.clear();
    // 仅保留最后 ~500 字节：诊断够用，避免 lastError 过长撑爆状态响应
    tail_chars(&text, 500)
}

/// 启动对账：清理特征串命中的孤儿 ssh（守尸包裹之外的人祸兜底）。
/// 逐个校验进程名为 ssh 后才杀——防 cmdline 撞车的无辜进程误杀。
fn reconcile_orphans(shared: &Shared) {
    let _ = shared; // 当前不读 shared；保留参数为将来留痕（事件走 on_event）
    let Ok(out) = std::process::Command::new("pgrep").arg("-f").arg(FORWARD_SPEC).output() else {
        return;
    };
    if !out.status.success() {
        return; // pgrep exit 1 = 无匹配
    }
    let pids = String::from_utf8_lossy(&out.stdout);
    for pid_str in pids.split_whitespace() {
        let Ok(pid) = pid_str.parse::<u32>() else { continue };
        // 进程名校验：仅杀确证为 ssh 的进程
        let Ok(comm) = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
        else {
            continue;
        };
        if String::from_utf8_lossy(&comm.stdout).trim() != "ssh" {
            continue;
        }
        tracing::warn!("[tunnel] 对账清理孤儿 ssh: pid={pid}");
        terminate_by_pid(pid);
    }
}

/// 单进程 TERM → ≤1s 轮询 → KILL（manager.rs terminate 同款节拍）。
fn terminate_by_pid(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    for _ in 0..10 {
        if !alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
}

fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// 端口占用自愈结果（bind 失败时）
enum StaleHeal {
    /// 本机复用主连接已受理撤销请求：端口应已释放，可尽快重连
    MuxCancelled,
    /// 已走远端兜底，结果见文案；端口未必释放，按退避重试
    Remote(String),
}

/// 端口占用自愈，按侵入性从低到高：
/// ① 本机复用主连接撤销残留转发——最常见的占用来源就在本机：≤0.9.2 的隧道经用户
///    ControlMaster 申请转发，升级为独占连接后该监听仍挂在主连接上（主连接不退出就不释放）。
///    `ssh -O cancel` 让主连接自己撤掉它，不影响任何会话（真机验证：执行后 30s 内 connected）。
/// ② 远端杀 stale sshd（兜底）：客户端非正常死亡后远端残留的监听。注意非 root 下
///    `ss -tlnp` 看不到 sshd 的 pid（/proc/<pid>/fd 对同用户亦 DENIED，真机验证），此路通常
///    定位不到；残留监听会随 TCP keepalive 在约 2h 内自行释放。
fn stale_self_heal(target: &str) -> StaleHeal {
    tracing::warn!("[tunnel] 检测到远端端口占用（bind 失败），尝试自愈: {target}");
    let out = std::process::Command::new("ssh")
        .args(mux_cancel_args(target))
        .output();
    if let Ok(o) = out {
        let stderr = String::from_utf8_lossy(&o.stderr);
        if mux_cancel_accepted(o.status.success(), &stderr) {
            tracing::info!("[tunnel] 本机复用主连接已受理撤销 {FORWARD_SPEC} 的请求");
            return StaleHeal::MuxCancelled;
        }
        tracing::info!(
            "[tunnel] 本机复用主连接无该转发或撤销未受理: {}",
            stderr.trim()
        );
    }
    StaleHeal::Remote(remote_stale_cleanup(target))
}

/// `ssh -O cancel` 是否被复用主连接受理。退出码不可信：主连接未持有该转发时 ssh 仍以 0 退出，
/// 只在 stderr 打 "forwarding request failed: port not forwarded"（真机验证）——必须看 stderr。
/// 只看退出码会把「没撤成」误判成功：不再走远端兜底，且 health 谎报已撤销。
fn mux_cancel_accepted(success: bool, stderr: &str) -> bool {
    success && !stderr.contains("request failed")
}

/// `ssh -O cancel` 参数。不带 -F：必须走用户默认配置才能连上其 ControlPath 的复用主连接
/// （净化配置只用于隧道自身的独占连接）
fn mux_cancel_args(target: &str) -> Vec<String> {
    vec![
        "-O".into(),
        "cancel".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-R".into(),
        FORWARD_SPEC.into(),
        target.into(),
    ]
}

/// 兜底路径（仅 bind 失败特征触发）：
/// 经一次性 ssh 会话在远端定位占用 17890 的进程，**确证为 sshd 才杀**，
/// 否则不乱动（占用者可能是目标机上的真实服务）。不引入常驻远端组件。
/// 返回结果文案（供 health 展示）
fn remote_stale_cleanup(target: &str) -> String {
    let script = "pid=$(ss -tlnp 2>/dev/null | grep ':17890 ' | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2); \
                  if [ -n \"$pid\" ] && [ \"$(ps -p \"$pid\" -o comm= 2>/dev/null)\" = \"sshd\" ]; then \
                  kill \"$pid\" && echo KILLED $pid; else echo NOOP; fi";
    let out = std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
        .arg(target)
        .arg(script)
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let res = String::from_utf8_lossy(&o.stdout).trim().to_string();
            tracing::info!("[tunnel] 远端自愈结果: {res}");
            if res.starts_with("KILLED") {
                format!("远端已清理残留 sshd（{res}）")
            } else {
                "远端未定位到占用进程（非 root 看不到 sshd 的 pid；残留监听通常 ≤2h 自行释放）"
                    .into()
            }
        }
        Ok(o) => {
            let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
            tracing::warn!("[tunnel] 远端自愈失败: {e}");
            format!("远端会话失败：{e}")
        }
        Err(e) => {
            tracing::warn!("[tunnel] 远端自愈会话建立失败: {e}");
            format!("远端会话建立失败：{e}")
        }
    }
}

/// TERM/KILL 信号常量：libc 仅在 unix 目标可用（Cargo.toml cfg 门控），
/// Windows 侧占位值走 no-op signal_group
#[cfg(unix)]
const SIG_TERM: libc::c_int = libc::SIGTERM;
#[cfg(unix)]
const SIG_KILL: libc::c_int = libc::SIGKILL;
#[cfg(not(unix))]
const SIG_TERM: i32 = 0;
#[cfg(not(unix))]
const SIG_KILL: i32 = 9;

#[cfg(unix)]
fn signal_group(pgid: i32, sig: libc::c_int) {
    unsafe {
        libc::kill(-pgid, sig);
    }
}
#[cfg(not(unix))]
fn signal_group(_pgid: i32, _sig: i32) {}

/// 状态迁移 + 事件留痕（状态不变时不重复记录）。
fn set_state(
    shared: &Shared,
    on_event: &EventSink,
    state: &str,
    pid: Option<u32>,
    error: Option<String>,
    inc_restarts: bool,
) {
    let prev = {
        let mut c = shared.current.lock().unwrap();
        let prev = c.state.clone();
        c.state = state.to_string();
        c.since = chrono::Utc::now().timestamp_millis();
        c.pid = pid;
        c.last_error = error;
        if inc_restarts {
            c.restarts += 1;
        }
        prev
    };
    if prev != state {
        let msg = format!("隧道状态: {prev} → {state}");
        tracing::info!("[tunnel] {msg}");
        on_event(&msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机观察（OpenSSH_10.0 客户端）：主连接未持有该转发 → exit 0 + "port not forwarded"；
    /// 本机无复用主连接 → exit 255。只看退出码会把「没撤成」误判成功。
    #[test]
    fn mux_cancel_acceptance_reads_stderr_not_exit_code() {
        assert!(mux_cancel_accepted(true, ""), "exit 0 且无报错 = 已受理");
        assert!(
            !mux_cancel_accepted(
                true,
                "mux_client_forward: forwarding request failed: port not forwarded\nmuxclient: master cancel forward request failed"
            ),
            "主连接未持有该转发：exit 0 但未受理"
        );
        assert!(
            !mux_cancel_accepted(
                false,
                "Control socket connect(/nonexistent/cm-x): No such file or directory"
            ),
            "本机无复用主连接：exit 255"
        );
    }

    #[test]
    fn mux_cancel_args_shape() {
        let args = mux_cancel_args("user@example.com");
        assert_eq!(args[0], "-O");
        assert_eq!(args[1], "cancel", "必须是控制命令，不得开新会话");
        let r = args.iter().position(|a| a == "-R").unwrap();
        assert_eq!(
            args[r + 1],
            FORWARD_SPEC,
            "撤销的必须是隧道自己的转发规格（防漂移）"
        );
        assert_eq!(args.last().unwrap(), "user@example.com", "target 恒为末位");
        // 与隧道独占连接相反：撤销命令必须走用户默认配置去连其 ControlPath 的复用主连接
        assert!(!args.iter().any(|a| a == "-F"), "撤销命令不得使用净化配置");
        assert!(
            !args
                .iter()
                .any(|a| a.contains("ControlMaster") || a.contains("ControlPath")),
            "撤销命令不得关闭连接复用"
        );
    }

    #[test]
    fn ssh_args_shape() {
        let args = build_ssh_args("user@example.com", None);
        assert_eq!(args.last().unwrap(), "user@example.com", "target 恒为末位");
        assert!(args.contains(&"-N".to_string()));
        assert!(!args.iter().any(|a| a.contains("ClearAllForwardings")),
            "ClearAllForwardings 会连带清除命令行 -R（实测踩坑 B），禁止使用");
        assert_eq!(
            args.iter().filter(|a| *a == "-R").count(),
            1,
            "仅一条转发规则"
        );
        let r = args.iter().position(|a| a == "-R").unwrap();
        assert_eq!(
            args[r + 1],
            format!("{REMOTE_PORT}:127.0.0.1:{LOCAL_LANDING_PORT}"),
            "转发规格与端口常量一致（防漂移）"
        );
        for opt in [
            "ExitOnForwardFailure=yes",
            "BatchMode=yes",
            "ConnectTimeout=10",
            "ServerAliveInterval=30",
            "ServerAliveCountMax=3",
            "StrictHostKeyChecking=accept-new",
        ] {
            assert!(args.contains(&opt.to_string()), "缺少 -o {opt}");
        }
        // 隧道必须独占连接：用户 config 的 ControlMaster=auto 会让本进程退化为 mux client，
        // `ssh -N -R` 申请完转发立即 exit 0（无 stderr），监督器据「进程退出」误判失败并无限重连
        assert!(
            args.contains(&"ControlMaster=no".to_string()),
            "隧道 ssh 必须关闭 ControlMaster"
        );
        assert!(
            args.contains(&"ControlPath=none".to_string()),
            "隧道 ssh 必须禁用 ControlPath"
        );

        // 净化配置：-F 位于参数首部，路径原样透传
        let with_cfg = build_ssh_args("t", Some(std::path::Path::new("/tmp/ssh-tunnel-config")));
        assert_eq!(with_cfg[0], "-F");
        assert_eq!(with_cfg[1], "/tmp/ssh-tunnel-config");
    }

    /// 净化函数：转发指令行（三种、大小写不敏感、容忍缩进）剔除，其余原样保留
    #[test]
    fn strip_forward_lines_removes_only_forwards() {
        let src = "Host yun\n  HostName 10.0.0.1\n  RemoteForward 7890 127.0.0.1:7890\n  remoteforward 9222 x\n  LocalForward 1 2\n  DynamicForward 1080\n  IdentityFile ~/.ssh/k\n";
        let out = strip_forward_lines(src);
        assert!(out.contains("Host yun"));
        assert!(out.contains("HostName 10.0.0.1"));
        assert!(out.contains("IdentityFile"));
        assert!(!out.to_lowercase().contains("forward 7890"));
        assert!(!out.to_lowercase().contains("forward 9222"));
        assert!(!out.contains("LocalForward"));
        assert!(!out.contains("DynamicForward"));
    }

    /// 守尸机制核心验证：socketpair app 侧 drop（模拟 app 死亡）→ 包裹层秒级杀子进程。
    /// 用 sleep 替身验证包裹层语义本身，不依赖真实 ssh。
    #[test]
    fn wrapper_kills_child_on_pipe_drop() {
        let shared = new_shared("sleep");
        let mut child =
            spawn_wrapped(&shared, "sleep", &["30".to_string()]).expect("spawn 守尸包裹");
        assert!(shared.pipe.lock().unwrap().is_some(), "app 侧持有管道");
        std::thread::sleep(Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_none(), "管道在持时子进程存活");

        // 模拟 app 死亡：内核关闭 app 侧 fd → EOF → 包裹层 kill
        *shared.pipe.lock().unwrap() = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(child.try_wait().unwrap().is_some(), "EOF 后子进程应死亡（无孤儿）");
    }

    /// 监督可见性回归（真机实测）：子进程自然死亡 → 包裹层应随之退出，
    /// 否则 try_wait 盲区导致状态机停在 connected（包裹层 cat 前台阻塞即此形态）。
    #[test]
    fn wrapper_exits_when_child_dies() {
        let shared = new_shared("sleep");
        let mut child =
            spawn_wrapped(&shared, "sleep", &["0.3".to_string()]).expect("spawn");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "子进程死亡后包裹层应退出（监督可见性）"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // app 侧管道仍在持有，但包裹层已退出——正常，EOF 观察者已被清理
    }

    /// 对账安全边界：特征串命中但进程名非 ssh → 不杀（防 cmdline 撞车误杀）。
    #[cfg(unix)]
    #[test]
    fn reconcile_skips_non_ssh_process() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 5", FORWARD_SPEC]) // 特征串在 argv → pgrep -f 命中
            .process_group(0)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        reconcile_orphans(&new_shared("ssh"));
        let survived = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(survived, "非 ssh 进程（sh）不应被对账清理");
    }

    /// stderr 尾部截取：超长仅保留末段，取后清空。
    #[test]
    fn stderr_tail_truncates_and_clears() {
        let shared = new_shared("ssh");
        shared.stderr_ring.lock().unwrap().extend_from_slice(&vec![b'a'; 2000]);
        let tail = take_stderr_tail(&shared);
        assert!(tail.len() <= 500, "截取后不超过 500 字节");
        assert!(shared.stderr_ring.lock().unwrap().is_empty(), "取后清空");
    }

    /// 字节切片回归：尾部 500 字节窗口内含多字节字符且 `len - 500` 落在字符中间时，
    /// 旧实现 `text[len-500..]` 直接 panic（杀掉 supervise 任务，隧道永久失联）。
    /// 样本：10 ASCII + 200 个「中」（610 字节），`610 - 500 = 110` 落在第 34 个「中」内部。
    #[test]
    fn tail_chars_never_splits_multibyte_char() {
        let text = format!("{}{}", "a".repeat(10), "中".repeat(200));
        assert_eq!(text.len(), 610);
        assert!(!text.is_char_boundary(110), "样本前提：110 不是字符边界");
        let tail = tail_chars(&text, 500);
        assert!(tail.len() <= 500);
        assert!(tail.starts_with('中'), "首字符必须完整：{:?}", &tail[..3]);
        assert!(tail.chars().all(|c| c == '中'), "不得混入残缺字节");
        // 原样路径
        assert_eq!(tail_chars("abc", 500), "abc");
        assert_eq!(tail_chars("", 500), "");
        // 恰好等长：原样
        assert_eq!(tail_chars("日本語", 9), "日本語");
        // take_stderr_tail 走同一路径（环形缓冲 → lossy → trim → tail_chars）
        let shared = new_shared("ssh");
        shared.stderr_ring.lock().unwrap().extend_from_slice(text.as_bytes());
        let tail = take_stderr_tail(&shared);
        assert!(tail.starts_with('中') && tail.len() <= 500);
    }

    /// restarts 语义「本次 enabled 会话累计」：关闭再开启归零；同一会话内改 target 不清零。
    /// 预先置停机标记：apply 启动的 supervise 首轮即退出，不 spawn 真实 ssh；
    /// 以 set_state 模拟重连计数
    #[cfg(unix)]
    #[test]
    fn restarts_reset_only_on_disabled_to_enabled() {
        let svc = TunnelService::with_sink(Arc::new(|_: &str| {}));
        svc.shared.shutdown.store(true, Ordering::SeqCst);
        let bump = |n: u32| {
            for _ in 0..n {
                set_state(&svc.shared, &svc.sink, "reconnecting", None, None, true);
            }
        };
        svc.apply(true, "user@example.com");
        bump(3);
        assert_eq!(svc.status().restarts, 3);
        // 同一会话内改 target：不归零
        svc.apply(true, "other@host");
        assert_eq!(svc.status().restarts, 3, "同一会话内重连计数保留");
        // 关闭 → 开启：归零
        svc.apply(false, "other@host");
        assert_eq!(svc.status().restarts, 3, "关闭本身不清零");
        svc.apply(true, "other@host");
        assert_eq!(svc.status().restarts, 0, "新会话从 0 开始");
    }

    /// 落地监听器标记：new() 默认 false（生产由 serve_remote 置位）；with_sink 测试默认 true；
    /// set_landing_ready 双向可写并经 status 透出
    #[test]
    fn landing_ready_flag_roundtrip() {
        let svc = TunnelService::with_sink(Arc::new(|_: &str| {}));
        assert!(svc.status().landing_ready, "测试构造默认就绪");
        svc.set_landing_ready(false);
        assert!(!svc.status().landing_ready);
        svc.set_landing_ready(true);
        assert!(svc.status().landing_ready);
        // 生产构造：需要 Activity（DB），这里只验证 with_sink 之外的默认值来源
        assert!(new_shared_with_dir("ssh", None, false).landing_ready.load(Ordering::SeqCst) == false);
        assert!(new_shared_with_dir("ssh", None, true).landing_ready.load(Ordering::SeqCst));
    }

    /// 净化配置原子写：目标文件 0600、内容为剔除转发后的文本、不残留临时文件
    #[cfg(unix)]
    #[test]
    fn refresh_tunnel_config_writes_atomically_with_0600() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("ch-tunnel-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("data");
        let home = base.join("home/.ssh");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config"),
            "Host yun\n  HostName 10.0.0.1\n  RemoteForward 7890 127.0.0.1:7890\n",
        )
        .unwrap();
        // refresh_tunnel_config 读 HOME 环境变量：测试内临时改写（单测进程串行跑 tunnel 模块，
        // 结束后恢复）
        let prev = std::env::var("HOME").ok();
        std::env::set_var("HOME", base.join("home"));
        let dest = refresh_tunnel_config(Some(&data_dir));
        if let Some(p) = &prev {
            std::env::set_var("HOME", p);
        }
        let dest = dest.expect("应生成净化配置");
        assert_eq!(dest, data_dir.join("ssh-tunnel-config"));
        let text = std::fs::read_to_string(&dest).unwrap();
        assert!(text.contains("Host yun") && !text.contains("RemoteForward"));
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "权限须在 rename 前收紧");
        let leftovers: Vec<String> = std::fs::read_dir(&data_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("ssh-tunnel-config.tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时文件：{leftovers:?}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
