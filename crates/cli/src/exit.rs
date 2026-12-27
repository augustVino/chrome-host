//! CliError → ExitCode 的唯一映射点（exit code 契约 × 服务端现有错误码全表）。
//!
//! 规矩：服务端新增错误码时必须同步本文件的映射规则，并在
//! `tests::exit_code_mapping_table` 中补一行断言（与 client.rs 模块注释的同步义务对应）。

use crate::error::CliError;

/// 进程退出码（冻结的 0–9 契约值，改值即破坏对外契约）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitCode(pub u8);

impl ExitCode {
    /// 一切正常。
    pub const SUCCESS: ExitCode = ExitCode(0);
    /// 未分类错误：协议破坏、未知 5xx、doctor 存在失败检查项。
    pub const GENERAL: ExitCode = ExitCode(1);
    /// 参数错误：clap 解析失败、非 TTY 危险操作缺 --yes、本地校验不通过。
    pub const INVALID_ARGUMENT: ExitCode = ExitCode(2);
    /// 目标资源不存在（*_NOT_FOUND）。
    pub const NOT_FOUND: ExitCode = ExitCode(3);
    /// 资源已存在（如 EXTENSION_ALREADY_EXISTS：`extension add` 对同目录重复注册）。
    pub const ALREADY_EXISTS: ExitCode = ExitCode(4);
    /// 运行时状态冲突 / 运行时错误（409 冲突族、500 运行时错误码族）。
    pub const RUNTIME: ExitCode = ExitCode(5);
    /// 权限拒绝（如内置扩展锁定 EXTENSION_SYSTEM_LOCKED）。
    pub const PERMISSION: ExitCode = ExitCode(6);
    /// 请求校验失败（400 族）。
    pub const VALIDATION: ExitCode = ExitCode(7);
    /// 服务不可达：Agent API 连接拒绝 / 超时（桌面应用未运行）。
    pub const UNAVAILABLE: ExitCode = ExitCode(8);
    /// CLI 侧等待超时（契约值 9 冻结；测试逐值断言保留）。0.8.0 移除 runtime install
    /// 后当前无命令显式返回本码，常量保留以免破坏对外退出码契约文档；
    /// dead_code 豁免是有意决策（删常量会让 exit 9 在文档/测试里失去定义点）。
    #[allow(dead_code)]
    pub const TIMEOUT: ExitCode = ExitCode(9);
    /// 未授权（401 UNAUTHORIZED）：远程接入令牌缺失/错误。**隧道与应用均在线**，
    /// 仅凭证问题——与 exit 8（不可达）形成三态诊断。0–9 冻结契约的**追加**项，
    /// 不改变既有语义。
    pub const UNAUTHORIZED: ExitCode = ExitCode(10);

    pub fn as_u8(self) -> u8 {
        self.0
    }
}

/// 5xx 中按「运行时错误」归类（→ 5）的服务端错误码表。
/// 其余 5xx（含 INTERNAL_ERROR 与未识别码）落 GENERAL（→ 1）兜底。
const RUNTIME_ERROR_CODES: &[&str] = &[
    "KERNEL_NOT_READY",
    "INSTANCE_START_FAILED",
    "CDP_PORT_UNAVAILABLE",
    "CDP_CONNECTION_FAILED",
    "HOSTS_FETCH_FAILED",
    // 实例本地代理 bind 失败（服务端 500 形态；409 形态与上游端口冲突走 status 分支）：
    // 与 CDP_PORT_UNAVAILABLE 同族，不能落到 GENERAL（exit 1）
    "PROXY_PORT_UNAVAILABLE",
    // hosts 源为空（Local 文本无有效行 / Remote 返回空 body）：环境配置问题而非内部错误，
    // 与 HOSTS_FETCH_FAILED 同属「可修配置后重试」的运行时错误
    "HOSTS_EMPTY",
    // page 控制族：Input 派发失败 / 工具预算超时 / 页内 eval 失败 /
    // CDP 发送失败——均为已知运行时故障，不落入 GENERAL 兜底；导航失败
    //（Page.navigate errorText，net::ERR_*）同为运行时故障
    "PAGE_DISPATCH_FAILED",
    "PAGE_TOOL_TIMEOUT",
    "PAGE_EVAL_FAILED",
    "PAGE_NAV_FAILED",
    // 下载已开始但终态失败/取消（与 PAGE_DOWNLOAD_TIMEOUT 超时=无
    // 终态严格区分；后者 409 走 status 分支 → 5，无需入表）
    "PAGE_DOWNLOAD_FAILED",
    // page raw 透传命令被 Chrome 拒绝或发送失败（原文透传，非 Input 派发
    // 语义——独立于 PAGE_DISPATCH_FAILED）
    "PAGE_RAW_FAILED",
    "CDP_COMMAND_FAILED",
    // page profiler stop 事件流溢出（504）：trace 不完整的运行时故障，本地状态
    // 已终结不回填——与 PAGE_TOOL_TIMEOUT 同族，不落 GENERAL 兜底
    "PAGE_PROFILER_INCOMPLETE",
    // 登录态文件层固化失败（母本自我固化 / 从实例固化时换名回滚、复制 IO 失败）：
    // 运行时故障而非内部错误，与 INSTANCE_START_FAILED 同族，不落 GENERAL 兜底
    "PROFILE_SNAPSHOT_FAILED",
];

/// 「资源已存在」错误码后缀：命中即 → 4，优先级高于 status 分支
/// （当前服务端有 EXTENSION_ALREADY_EXISTS；按后缀匹配，服务端新增同族码时 CLI 无需改映射）。
const ALREADY_EXISTS_SUFFIX: &str = "_ALREADY_EXISTS";

/// CliError → ExitCode 唯一入口。映射规则：
/// 未知 4xx → 7、未知 5xx → 1 兜底，保证服务端加码时 CLI 不崩、语义不错得离谱。
pub fn from_cli_error(e: &CliError) -> ExitCode {
    match e {
        CliError::Unreachable(_) => ExitCode::UNAVAILABLE,
        CliError::Protocol(_) => ExitCode::GENERAL,
        CliError::Local(_) => ExitCode::INVALID_ARGUMENT,
        CliError::Api { status, code, .. } => from_api(*status, code),
    }
}

/// (HTTP status, server code) → ExitCode。
/// 先查精确码表，再按 status 分支，最后落兜底 —— 顺序即优先级。
fn from_api(status: u16, code: &str) -> ExitCode {
    if (400..500).contains(&status) {
        // 后缀规则优先于 status 分支：409 + *_ALREADY_EXISTS 也应 → 4 而非 5
        if code.ends_with(ALREADY_EXISTS_SUFFIX) {
            return ExitCode::ALREADY_EXISTS;
        }
        return match status {
            401 => ExitCode::UNAUTHORIZED,
            403 => ExitCode::PERMISSION,
            404 => ExitCode::NOT_FOUND,
            409 => ExitCode::RUNTIME,
            // 400 与其余未知 4xx：一律按校验错误兜底
            _ => ExitCode::VALIDATION,
        };
    }
    if (500..600).contains(&status) {
        if RUNTIME_ERROR_CODES.contains(&code) {
            return ExitCode::RUNTIME;
        }
        // INTERNAL_ERROR 与未识别 5xx：兜底 General
        return ExitCode::GENERAL;
    }
    // 4xx/5xx 之外的状态（理论不应出现）：按未分类错误兜底
    ExitCode::GENERAL
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造 Api 错误样本的辅助函数。
    fn api(status: u16, code: &str) -> CliError {
        CliError::Api {
            status,
            code: code.to_string(),
            message: "msg".to_string(),
        }
    }

    /// 表驱动全分支覆盖：每个 (场景名, 错误样本, 期望退出码) 一行。
    /// 服务端新增错误码时必须在此补行（同步义务见模块注释）。
    #[test]
    fn exit_code_mapping_table() {
        let cases: &[(&str, CliError, ExitCode)] = &[
            // —— 传输层不可达 → 8 ——
            (
                "连接拒绝",
                CliError::Unreachable("connection refused".into()),
                ExitCode::UNAVAILABLE,
            ),
            (
                "connect timeout",
                CliError::Unreachable("operation timed out".into()),
                ExitCode::UNAVAILABLE,
            ),
            // —— 协议破坏 → 1 ——
            (
                "响应非合法 JSON",
                CliError::Protocol("not json".into()),
                ExitCode::GENERAL,
            ),
            // —— 本地失败 → 2 ——
            (
                "本地校验失败（缺 --yes）",
                CliError::Local("非交互环境需要 --yes".into()),
                ExitCode::INVALID_ARGUMENT,
            ),
            // —— Api 400：校验错 → 7 ——
            (
                "400 INVALID_REQUEST",
                api(400, "INVALID_REQUEST"),
                ExitCode::VALIDATION,
            ),
            (
                "400 HOSTS_SOURCE_INVALID",
                api(400, "HOSTS_SOURCE_INVALID"),
                ExitCode::VALIDATION,
            ),
            // —— 未知 4xx 兜底 → 7 ——
            (
                "418 未知 4xx 兜底",
                api(418, "SOME_FUTURE_CODE"),
                ExitCode::VALIDATION,
            ),
            // —— Api 401：未授权 → 10（远程接入令牌缺失/错误；应用与隧道均在线）——
            (
                "401 UNAUTHORIZED",
                api(401, "UNAUTHORIZED"),
                ExitCode::UNAUTHORIZED,
            ),
            // —— Api 403 → 6 ——
            (
                "403 EXTENSION_SYSTEM_LOCKED",
                api(403, "EXTENSION_SYSTEM_LOCKED"),
                ExitCode::PERMISSION,
            ),
            // —— Api 404 → 3（*_NOT_FOUND 全家族，按 status 映射）——
            (
                "404 ENVIRONMENT_NOT_FOUND",
                api(404, "ENVIRONMENT_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            (
                "404 INSTANCE_NOT_FOUND",
                api(404, "INSTANCE_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            (
                "404 EXTENSION_NOT_FOUND",
                api(404, "EXTENSION_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            // —— Api 409：运行时状态冲突 → 5 ——
            (
                "409 ENVIRONMENT_HAS_RUNNING_INSTANCES",
                api(409, "ENVIRONMENT_HAS_RUNNING_INSTANCES"),
                ExitCode::RUNTIME,
            ),
            (
                "409 INSTANCE_ALREADY_RUNNING",
                api(409, "INSTANCE_ALREADY_RUNNING"),
                ExitCode::RUNTIME,
            ),
            (
                "409 INSTANCE_NOT_RUNNING",
                api(409, "INSTANCE_NOT_RUNNING"),
                ExitCode::RUNTIME,
            ),
            // —— 常驻诊断 body 面（v0.6+）：状态码既有分支，码表同步义务 ——
            (
                "404 NETWORK_BODY_NOT_FOUND（requestId 不在环）",
                api(404, "NETWORK_BODY_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            (
                "409 NETWORK_BODY_UNAVAILABLE（bodyState 不可读）",
                api(409, "NETWORK_BODY_UNAVAILABLE"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PROFILE_IN_USE",
                api(409, "PROFILE_IN_USE"),
                ExitCode::RUNTIME,
            ),
            // —— 代理套组：被实例绑定不可删 / 重名（409 族 → 5）——
            (
                "409 PROXY_SET_IN_USE（套组仍被实例绑定）",
                api(409, "PROXY_SET_IN_USE"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PROXY_SET_NAME_CONFLICT（套组重名）",
                api(409, "PROXY_SET_NAME_CONFLICT"),
                ExitCode::RUNTIME,
            ),
            // —— 代理套组：不存在（404 族 → 3）——
            (
                "404 PROXY_SET_NOT_FOUND（套组不存在：带 id 保存 / 绑定 / 删除）",
                api(404, "PROXY_SET_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            // —— Api 500：运行时错误码族 → 5 ——
            (
                "500 KERNEL_NOT_READY",
                api(500, "KERNEL_NOT_READY"),
                ExitCode::RUNTIME,
            ),
            (
                "500 INSTANCE_START_FAILED",
                api(500, "INSTANCE_START_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "500 CDP_PORT_UNAVAILABLE",
                api(500, "CDP_PORT_UNAVAILABLE"),
                ExitCode::RUNTIME,
            ),
            (
                "500 CDP_CONNECTION_FAILED",
                api(500, "CDP_CONNECTION_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "500 HOSTS_FETCH_FAILED",
                api(500, "HOSTS_FETCH_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "500 HOSTS_EMPTY",
                api(500, "HOSTS_EMPTY"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PROXY_PORT_UNAVAILABLE（代理端口与上游冲突；按 409 族归类）",
                api(409, "PROXY_PORT_UNAVAILABLE"),
                ExitCode::RUNTIME,
            ),
            (
                "500 PROXY_PORT_UNAVAILABLE（代理端口 bind 失败；按运行时码表归类）",
                api(500, "PROXY_PORT_UNAVAILABLE"),
                ExitCode::RUNTIME,
            ),
            // —— page 控制族：按 status 归类（404→3 / 409→5 / 400·422→7）——
            (
                "404 PAGE_TAB_NOT_FOUND（tab 路由未命中）",
                api(404, "PAGE_TAB_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            (
                "404 PAGE_REF_NOT_FOUND（引用不在上次 snap 表中）",
                api(404, "PAGE_REF_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            (
                "404 PAGE_ELEMENT_NOT_FOUND（选择器未命中）",
                api(404, "PAGE_ELEMENT_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            (
                "409 PAGE_REF_STALE（导航后引用失效，重 snap）",
                api(409, "PAGE_REF_STALE"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PAGE_TAB_AMBIGUOUS（多 tab 且未指定）",
                api(409, "PAGE_TAB_AMBIGUOUS"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PAGE_ELEMENT_BLOCKED（点击点被遮挡）",
                api(409, "PAGE_ELEMENT_BLOCKED"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PAGE_FILL_VALUE_MISMATCH（回读不一致，先观察再重试）",
                api(409, "PAGE_FILL_VALUE_MISMATCH"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PAGE_WAIT_TIMEOUT（等待超时）",
                api(409, "PAGE_WAIT_TIMEOUT"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PAGE_NAV_NO_HISTORY（back/forward 已在历史边界）",
                api(409, "PAGE_NAV_NO_HISTORY"),
                ExitCode::RUNTIME,
            ),
            (
                "409 PAGE_SERVICE_UNAVAILABLE（实例未运行/无 CDP 端口）",
                api(409, "PAGE_SERVICE_UNAVAILABLE"),
                ExitCode::RUNTIME,
            ),
            (
                "400 PAGE_KEY_UNKNOWN（键名不识别）",
                api(400, "PAGE_KEY_UNKNOWN"),
                ExitCode::VALIDATION,
            ),
            (
                "422 PAGE_ELEMENT_NOT_VISIBLE（元素不可见）",
                api(422, "PAGE_ELEMENT_NOT_VISIBLE"),
                ExitCode::VALIDATION,
            ),
            (
                "422 PAGE_TARGET_NOT_FILLABLE（目标不可编辑）",
                api(422, "PAGE_TARGET_NOT_FILLABLE"),
                ExitCode::VALIDATION,
            ),
            (
                "422 PAGE_EMULATE_UNKNOWN_PRESET（未知仿真预设）",
                api(422, "PAGE_EMULATE_UNKNOWN_PRESET"),
                ExitCode::VALIDATION,
            ),
            (
                "422 PAGE_EXTRACT_NOT_A_TABLE（extract 目标非表格）",
                api(422, "PAGE_EXTRACT_NOT_A_TABLE"),
                ExitCode::VALIDATION,
            ),
            // —— 上传校验族（422/404）+ 下载超时/失败 ——
            (
                "422 PAGE_TARGET_NOT_FILE_INPUT（upload 目标非 file input）",
                api(422, "PAGE_TARGET_NOT_FILE_INPUT"),
                ExitCode::VALIDATION,
            ),
            (
                "422 PAGE_UPLOAD_PATH_INVALID（非绝对路径/符号链接/非普通文件）",
                api(422, "PAGE_UPLOAD_PATH_INVALID"),
                ExitCode::VALIDATION,
            ),
            (
                "422 PAGE_UPLOAD_FILE_TOO_LARGE（超 100MB 上限）",
                api(422, "PAGE_UPLOAD_FILE_TOO_LARGE"),
                ExitCode::VALIDATION,
            ),
            (
                "404 PAGE_UPLOAD_FILE_NOT_FOUND（主机文件不存在）",
                api(404, "PAGE_UPLOAD_FILE_NOT_FOUND"),
                ExitCode::NOT_FOUND,
            ),
            (
                "409 PAGE_DOWNLOAD_TIMEOUT（等待窗口内无下载终态）",
                api(409, "PAGE_DOWNLOAD_TIMEOUT"),
                ExitCode::RUNTIME,
            ),
            // —— page 控制族：5xx 运行时码表（非 GENERAL 兜底）——
            (
                "500 PAGE_DISPATCH_FAILED（Input 派发失败，附 effect_state）",
                api(500, "PAGE_DISPATCH_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "500 PAGE_NAV_FAILED（Page.navigate errorText，net::ERR_*）",
                api(500, "PAGE_NAV_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "500 PAGE_DOWNLOAD_FAILED（下载终态失败/取消/被拒）",
                api(500, "PAGE_DOWNLOAD_FAILED"),
                ExitCode::RUNTIME,
            ),
            // —— 登录态：固化失败按运行时码表归类（非 GENERAL 兜底）；409 族按 status ——
            (
                "500 PROFILE_SNAPSHOT_FAILED（登录态文件层固化失败）",
                api(500, "PROFILE_SNAPSHOT_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "409 SESSION_CAPTURE_FAILED（来源无登录数据 / 实例无导出）",
                api(409, "SESSION_CAPTURE_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "500 PAGE_RAW_FAILED（page raw 透传被 Chrome 拒绝/发送失败）",
                api(500, "PAGE_RAW_FAILED"),
                ExitCode::RUNTIME,
            ),
            (
                "504 PAGE_TOOL_TIMEOUT（工具预算超时）",
                api(504, "PAGE_TOOL_TIMEOUT"),
                ExitCode::RUNTIME,
            ),
            (
                "504 PAGE_PROFILER_INCOMPLETE（profiler stop 事件总线溢出，trace 不完整）",
                api(504, "PAGE_PROFILER_INCOMPLETE"),
                ExitCode::RUNTIME,
            ),
            (
                "422 PAGE_SCREENSHOT_TOO_LARGE（元素截图超光栅面上限）",
                api(422, "PAGE_SCREENSHOT_TOO_LARGE"),
                ExitCode::VALIDATION,
            ),
            // —— Api 500：INTERNAL_ERROR / 未知 5xx 兜底 → 1 ——
            (
                "500 INTERNAL_ERROR",
                api(500, "INTERNAL_ERROR"),
                ExitCode::GENERAL,
            ),
            (
                "503 未知 5xx 兜底",
                api(503, "SOME_FUTURE_CODE"),
                ExitCode::GENERAL,
            ),
            // —— *_ALREADY_EXISTS → 4（后缀规则优先于 status 分支；现网码是扩展目录重复注册）——
            (
                "409 EXTENSION_ALREADY_EXISTS（扩展目录重复注册）",
                api(409, "EXTENSION_ALREADY_EXISTS"),
                ExitCode::ALREADY_EXISTS,
            ),
            (
                "409 FUTURE_ALREADY_EXISTS（同族新码按后缀命中）",
                api(409, "FUTURE_ALREADY_EXISTS"),
                ExitCode::ALREADY_EXISTS,
            ),
            // —— 状态码越出 4xx/5xx 范围 → 1 兜底 ——
            (
                "302 非预期状态兜底",
                api(302, "REDIRECT"),
                ExitCode::GENERAL,
            ),
        ];

        for (name, err, expected) in cases {
            assert_eq!(from_cli_error(err), *expected, "case: {name}, err: {err:?}");
        }
    }

    /// 0–9 契约值冻结：防止无意改动破坏对外承诺。
    #[test]
    fn exit_code_values_match_prd() {
        assert_eq!(ExitCode::SUCCESS.as_u8(), 0);
        assert_eq!(ExitCode::GENERAL.as_u8(), 1);
        assert_eq!(ExitCode::INVALID_ARGUMENT.as_u8(), 2);
        assert_eq!(ExitCode::NOT_FOUND.as_u8(), 3);
        assert_eq!(ExitCode::ALREADY_EXISTS.as_u8(), 4);
        assert_eq!(ExitCode::RUNTIME.as_u8(), 5);
        assert_eq!(ExitCode::PERMISSION.as_u8(), 6);
        assert_eq!(ExitCode::VALIDATION.as_u8(), 7);
        assert_eq!(ExitCode::UNAVAILABLE.as_u8(), 8);
        assert_eq!(ExitCode::TIMEOUT.as_u8(), 9);
    }
}
