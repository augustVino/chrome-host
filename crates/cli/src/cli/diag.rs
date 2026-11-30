//! 诊断命令 —— `chrome-host status` / `chrome-host doctor`。
//!
//! 数据源唯一：GET /api/v1/health（client::health）。
//! - `status`：人类可读摘要块（render_kv）；
//! - `doctor`：逐项 ✓/✗ 清单 + 修复建议（服务端已给 suggestion，CLI 不编文案）。
//!
//! 退出码语义（exit 契约：doctor 存在失败检查项 → 1）：doctor 的失败检查项
//! 是**命令的正常业务结果**而非进程错误 —— 不走 CliError（Local 会映射 exit 2，
//! 且会触发 print_error 的错误渲染，与「已输出完整诊断报告」的事实矛盾），而是
//! handler 显式返回 ExitCode 经 dispatch 带回 main。exit.rs 仍是 CliError →
//! ExitCode 的唯一映射点，本文件的退出码是命令层显式成功/失败码，不改映射规则。

use super::output::OutputCtx;
use super::GlobalArgs;
use crate::client::AgentClient;
use crate::error::CliError;
use crate::exit::ExitCode;
use crate::model::HealthReport;

// diag 命令在 clap 树中的形态：Status / Doctor 是 main.rs `Commands` 的独立无载荷臂
// （命令面就是裸的 `chrome-host status` / `chrome-host doctor`），本文件只提供
// 两个 handler，不需要组内子命令枚举（也就不需要 clap::Subcommand 导入）。

/// `chrome-host status`：健康摘要（table 模式 kv 块；json 模式 HealthReport 原样 + CLI 计算的 `sameHost`）。
pub fn run_status(globals: &GlobalArgs, client: &AgentClient) -> Result<(), CliError> {
    let out = OutputCtx::from(globals);
    let report: HealthReport = client.health()?;
    let same_host = same_host(&report);
    let mut json = serde_json::to_value(&report).expect("纯数据 DTO 的序列化不会失败");
    // sameHost 是 CLI 侧本地判定（服务端不知道客户端的文件系统），不进 DTO，只在 status 输出追加
    if let serde_json::Value::Object(map) = &mut json {
        map.insert("sameHost".into(), serde_json::Value::from(same_host));
    }
    out.render_kv(&status_kv_pairs(&report, same_host), json);
    Ok(())
}

/// `chrome-host doctor`：逐项诊断清单。
///
/// 返回值即命令退出码（见模块注释）：全过 → SUCCESS(0)，存在失败项 → GENERAL(1)。
pub fn run_doctor(globals: &GlobalArgs, client: &AgentClient) -> Result<ExitCode, CliError> {
    let out = OutputCtx::from(globals);
    let report: HealthReport = client.health()?;
    // 渲染收敛为纯函数（返回 String），打印统一走 [`OutputCtx::render_text`] 薄壳
    // （stdout 纪律：println! 只存在于 output.rs，本文件零直接打印）。
    let text = if out.json {
        // json 模式：HealthReport 服务端原样（pretty），结尾不追加文案 ——
        // 「N problem(s) found.」是给人读的结论，机器消费方从 ok/checks 字段自取
        serde_json::to_string_pretty(&report).expect("纯数据 DTO 的序列化不会失败")
    } else {
        doctor_report_string(&report)
    };
    out.render_text(text);
    Ok(doctor_exit_code(&report))
}

// ---------------------------------------------------------------------------
// 纯函数层（参考 output.rs 的 `*_string` 模式：只渲染不打印，单测直接断言）
// ---------------------------------------------------------------------------

/// status 摘要块的 kv 对。键名与 JSON 字段一致（camelCase 单词，两模式无信息差）；
/// kernel 行取 checks 中 name == "kernel" 项的 detail（服务端已拼好人类可读文案，
/// CLI 不二次组装）；该项缺失（契约漂移/未来改名）显示 `-` 占位而非 panic。
/// sameHost 行是 CLI 本地判定结果（true 同机 / false 远程 / null 未知），与 json 模式追加的键同名。
fn status_kv_pairs(report: &HealthReport, same_host: Option<bool>) -> Vec<(String, String)> {
    let same_host = match same_host {
        Some(true) => "true",
        Some(false) => "false",
        None => "null",
    };
    vec![
        ("version".into(), report.version.clone()),
        ("ok".into(), report.ok.to_string()),
        ("kernel".into(), check_detail(report, "kernel").to_string()),
        ("environments".into(), report.counts.environments.to_string()),
        ("instances".into(), report.counts.instances.to_string()),
        ("running".into(), report.counts.running.to_string()),
        ("extensions".into(), report.counts.extensions.to_string()),
        ("sameHost".into(), same_host.into()),
    ]
}

/// 服务端数据目录内的主机标识文件名（与 src-tauri `paths::HOST_ID_FILE` 一致）。
const HOST_ID_FILE: &str = "host-id";
/// 读取上限（与服务端 paths.rs `HOST_ID_MAX_LEN` 一致）：路径来自 API 响应，属不可信输入
const HOST_ID_MAX_LEN: u64 = 256;

/// 同机判定：本机能否读到与服务端自报一致的主机标识。
/// - `None`：服务端未提供 hostId / dataDir（旧版本）——未知，不猜；
/// - `Some(false)`：读不到（文件不存在 / 无权限 / 非普通文件 / 超限 / 内容不一致）。
///   对使用者而言「读不到主机文件」与「不是同一台机器」后果相同：本地路径不可用于 page upload。
///
/// 回答的其实是「我的文件系统是不是主机的」，与鉴权模型 / 端口 / 隧道方式无关：
/// 旧做法 `env -u CHROME_HOST_TOKEN status` 用「免鉴权能否通」做代理指标，令牌文件与手工 -L 隧道都会让它误判。
fn same_host(report: &HealthReport) -> Option<bool> {
    let id = report.host_id.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
    let dir = report.data_dir.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
    Some(read_host_id(std::path::Path::new(dir)).as_deref() == Some(id))
}

/// 读 `<data_dir>/host-id`（服务端 paths.rs `read_host_id_from` 的镜像，格式契约必须一致）：
/// 仅普通文件、至多 HOST_ID_MAX_LEN 字节、trim 后非空；任何失败 → None。
/// 先 stat 再 open：FIFO 的 open 会阻塞到有写者为止；限长读则防伪造响应把 CLI 指向 /dev/zero 之类读爆内存。
/// 只返回比对结果，不回显文件内容。
fn read_host_id(data_dir: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let path = data_dir.join(HOST_ID_FILE);
    let md = std::fs::metadata(&path).ok()?;
    if !md.is_file() || md.len() > HOST_ID_MAX_LEN {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(&path)
        .ok()?
        .take(HOST_ID_MAX_LEN + 1)
        .read_to_string(&mut text)
        .ok()?;
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// 按 name 查检查项 detail，查不到返回 `-`（防御：服务端检查项改名时不让 status 崩）。
fn check_detail<'a>(report: &'a HealthReport, name: &str) -> &'a str {
    report
        .checks
        .iter()
        .find(|c| c.name == name)
        .map(|c| c.detail.as_str())
        .unwrap_or("-")
}

/// doctor 清单渲染（table 模式全文）：
/// - ok 项：`✓ {name} — {detail}`
/// - 失败项：`✗ {name} — {detail}`，若服务端给了 suggestion，下一行缩进两格
///   `  suggestion: {suggestion}`（建议文案属服务端职责，CLI 原样转述不编造）
/// - 结尾：全过 → `No problems found.`；有失败 → `{N} problem(s) found.`
///
/// stdout 纪律注：本函数是纯渲染（返回 String），打印统一经
/// [`OutputCtx::render_text`] 薄壳，diag.rs 无任何直接 println!。
fn doctor_report_string(report: &HealthReport) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut failures = 0usize;
    for check in &report.checks {
        if check.ok {
            lines.push(format!("✓ {} — {}", check.name, check.detail));
        } else {
            failures += 1;
            lines.push(format!("✗ {} — {}", check.name, check.detail));
            if let Some(suggestion) = &check.suggestion {
                lines.push(format!("  suggestion: {suggestion}"));
            }
        }
    }
    if failures == 0 {
        lines.push("No problems found.".into());
    } else {
        lines.push(format!("{failures} problem(s) found."));
    }
    lines.join("\n")
}

/// doctor 退出码（exit 契约：doctor 存在失败检查项 → 1）。
/// 以 `report.ok` 为准 —— 它是服务端对全部检查项的聚合结论，与逐项计数互为印证；
/// 本地不重算 failures，避免与服务端聚合语义出现第二事实源。
fn doctor_exit_code(report: &HealthReport) -> ExitCode {
    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::GENERAL
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Counts, HealthCheck};

    /// 构造 HealthReport 样本：四项检查（database/kernel/directories/extensions，
    /// name 取值与 health_service.rs 一致）按传入覆盖 ok/detail/suggestion。
    fn report(checks: Vec<HealthCheck>) -> HealthReport {
        HealthReport {
            version: "0.4.2".into(),
            ok: checks.iter().all(|c| c.ok),
            checks,
            counts: Counts {
                environments: 2,
                instances: 3,
                running: 1,
                extensions: 5,
            },
            host_id: None,
            data_dir: None,
        }
    }

    fn check(name: &str, ok: bool, detail: &str, suggestion: Option<&str>) -> HealthCheck {
        HealthCheck {
            name: name.into(),
            ok,
            detail: detail.into(),
            suggestion: suggestion.map(str::to_string),
        }
    }

    fn all_ok() -> HealthReport {
        report(vec![
            check("database", true, "SELECT 1 + integrity_check 通过", None),
            check("kernel", true, "Google Chrome 142.0.7444.60 就绪: /usr/bin/google-chrome（来源：detected）", None),
            check("directories", true, "3 个目录存在且可写", None),
            check("extensions", true, "5 个扩展全部就绪", None),
        ])
    }

    #[test]
    fn doctor_all_ok_renders_check_marks_and_clean_ending() {
        let s = doctor_report_string(&all_ok());
        let expected = "\
✓ database — SELECT 1 + integrity_check 通过
✓ kernel — Google Chrome 142.0.7444.60 就绪: /usr/bin/google-chrome（来源：detected）
✓ directories — 3 个目录存在且可写
✓ extensions — 5 个扩展全部就绪
No problems found.";
        assert_eq!(s, expected);
    }

    #[test]
    fn doctor_failures_render_cross_suggestion_and_count() {
        let r = report(vec![
            check("database", true, "SELECT 1 + integrity_check 通过", None),
            check(
                "kernel",
                false,
                "未找到 Google Chrome",
                Some("安装 Google Chrome，或在设置页 chromePath 指定可执行文件路径"),
            ),
            check("directories", true, "3 个目录存在且可写", None),
            check(
                "extensions",
                false,
                "1 个扩展状态异常",
                Some("运行 chrome-host extension list 查看具体项"),
            ),
        ]);
        let s = doctor_report_string(&r);
        let expected = "\
✓ database — SELECT 1 + integrity_check 通过
✗ kernel — 未找到 Google Chrome
  suggestion: 安装 Google Chrome，或在设置页 chromePath 指定可执行文件路径
✓ directories — 3 个目录存在且可写
✗ extensions — 1 个扩展状态异常
  suggestion: 运行 chrome-host extension list 查看具体项
2 problem(s) found.";
        assert_eq!(s, expected);
    }

    #[test]
    fn doctor_failure_without_suggestion_omits_indented_line() {
        let r = report(vec![check(
            "kernel",
            false,
            "未找到 Google Chrome",
            None, // 服务端未给建议 → 不渲染空 suggestion 行
        )]);
        let s = doctor_report_string(&r);
        assert!(s.contains("✗ kernel — 未找到 Google Chrome\n1 problem(s) found."), "实际:\n{s}");
        assert!(!s.contains("suggestion:"), "无建议时不应出现 suggestion 行:\n{s}");
        assert_eq!(s.lines().count(), 2, "失败行 + 结论行，仅两行:\n{s}");
    }

    #[test]
    fn doctor_exit_code_follows_report_ok() {
        assert_eq!(doctor_exit_code(&all_ok()), ExitCode::SUCCESS);
        let failed = report(vec![check("kernel", false, "未找到", None)]);
        assert_eq!(doctor_exit_code(&failed), ExitCode::GENERAL);
    }

    #[test]
    fn status_kv_pairs_shape_and_kernel_detail() {
        let pairs = status_kv_pairs(&all_ok(), Some(true));
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["version", "ok", "kernel", "environments", "instances", "running", "extensions", "sameHost"]
        );
        // kernel 行取 checks 中 kernel 项的 detail
        assert_eq!(pairs[2], ("kernel".into(), "Google Chrome 142.0.7444.60 就绪: /usr/bin/google-chrome（来源：detected）".into()));
        assert_eq!(pairs[3], ("environments".into(), "2".into()));
        assert_eq!(pairs[5], ("running".into(), "1".into()));
    }

    /// sameHost 行三态的表格呈现：与 json 模式的 true / false / null 字面一致（两模式无信息差）
    #[test]
    fn status_kv_same_host_tri_state_matches_json_literals() {
        let r = all_ok();
        let row = |v: Option<bool>| {
            status_kv_pairs(&r, v)
                .into_iter()
                .find(|(k, _)| k == "sameHost")
                .map(|(_, v)| v)
                .unwrap()
        };
        assert_eq!(row(Some(true)), "true");
        assert_eq!(row(Some(false)), "false");
        assert_eq!(row(None), "null");
    }

    #[test]
    fn status_kv_missing_kernel_check_falls_back_to_dash() {
        // 契约漂移防御：checks 里没有 kernel 项时不 panic，占位 `-`
        let r = report(vec![check("database", true, "ok", None)]);
        let pairs = status_kv_pairs(&r, None);
        assert_eq!(pairs[2], ("kernel".into(), "-".into()));
    }

    // ---- 同机判定（same_host）----

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ch-cli-same-host-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn with_host(mut r: HealthReport, id: &str, dir: std::path::PathBuf) -> HealthReport {
        r.host_id = Some(id.to_string());
        r.data_dir = Some(dir.to_string_lossy().into_owned());
        r
    }

    /// 旧服务端缺字段 / 空白字段 → 未知（None），不能猜成远程：
    /// 否则本地 CLI 会被引导去走「远程」处置（上传路径换成主机路径等）
    #[test]
    fn same_host_unknown_without_server_fields() {
        let base = report(vec![]);
        assert_eq!(same_host(&base), None, "旧服务端无 hostId/dataDir");
        assert_eq!(same_host(&with_host(base.clone(), "  ", temp_dir("blank"))), None, "空白 id 视同未提供");
        let mut no_dir = base.clone();
        no_dir.host_id = Some("abc".into());
        assert_eq!(same_host(&no_dir), None, "缺 dataDir 无法定位文件 → 未知");
    }

    /// 本机文件与 API 自报一致 → 同机；不一致 → 远程（克隆的数据目录会带上旧 id，但不等于运行中主机的新 id）
    #[test]
    fn same_host_true_only_when_local_file_matches() {
        let dir = temp_dir("match");
        std::fs::write(dir.join(HOST_ID_FILE), "  abc\n").unwrap();
        let base = report(vec![]);
        assert_eq!(same_host(&with_host(base.clone(), "abc", dir.clone())), Some(true), "两侧以 trim 后的值比对");
        assert_eq!(same_host(&with_host(base, "xyz", dir)), Some(false));
    }

    /// 读不到就是远程：文件不存在 / 空文件 / 超限 / 路径是目录——对使用者后果相同（本地路径不可用于 upload）
    #[test]
    fn same_host_false_when_local_proof_missing_or_invalid() {
        let base = report(vec![]);
        let missing = temp_dir("missing");
        assert_eq!(same_host(&with_host(base.clone(), "abc", missing.clone())), Some(false));

        let empty = temp_dir("empty");
        std::fs::write(empty.join(HOST_ID_FILE), "").unwrap();
        assert_eq!(same_host(&with_host(base.clone(), "abc", empty)), Some(false));

        let big = temp_dir("big");
        std::fs::write(big.join(HOST_ID_FILE), "x".repeat(300)).unwrap();
        assert_eq!(same_host(&with_host(base.clone(), "abc", big)), Some(false), "超限不读");

        let is_dir = temp_dir("is-dir");
        std::fs::create_dir(is_dir.join(HOST_ID_FILE)).unwrap();
        assert_eq!(same_host(&with_host(base, "abc", is_dir)), Some(false), "非普通文件不读");
    }

    /// 路径来自 API 响应（不可信）：FIFO 的 open 会阻塞到有写者为止，必须 stat 在前按类型拒绝。
    /// 读在子线程里跑并限时——若实现回退成先 open，此处超时失败而不是挂死测试进程。
    #[cfg(unix)]
    #[test]
    fn same_host_does_not_block_on_fifo() {
        let dir = temp_dir("fifo");
        let ok = std::process::Command::new("mkfifo")
            .arg(dir.join(HOST_ID_FILE))
            .status()
            .expect("mkfifo");
        assert!(ok.success());
        let r = with_host(report(vec![]), "abc", dir);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(same_host(&r));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("读取阻塞：实现先 open 后判类型");
        assert_eq!(got, Some(false));
    }
}
