//! 新 session 握手原语：解除 Chrome 对「启动即暂停」target 的挂起。
//!
//! 背景（Chrome 158.0.8127.38 真机实测；面向接入方的说明见 AGENT-API.md「新 target 握手与
//! Chrome 启动暂停」）：
//! 只要任一 CDP 客户端在 browser 级开启了 `Target.setAutoAttach`，页面经
//! `window.open()`（保留 opener 关系）新建的 target 就以「等待调试器」态创建：
//! 初始导航不启动（`targetInfo.url` 停在 `""`，地址栏空白），opener 的
//! `window.open`（渲染进程内同步 Mojo 调用）不返回 → opener 主线程卡死（Chrome
//! 弹「页面无响应」，此时刷新也提交不进去）。该行为与 `waitForDebuggerOnStart`
//! 的取值无关（`false` 同样暂停），且 `Target.attachedToTarget.waitingForDebugger`
//! 如实报 `false`——因此 release 必须**无条件**发，不能按该标志判定。
//!
//! 契约：对每个新 attach 的 session，**先**发本命令，再发任何其它命令（两条常驻
//! 连接的 per-session enable 链首条）。target 未挂起时这是浏览器侧 no-op（不依赖
//! renderer，毫秒级返回），对全部 Chrome 版本与 target 类型（page / iframe /
//! worker / …）安全；对其它客户端造成的挂起同样有效（任一 session 发都放行）。

use serde_json::{json, Value};

use super::page_cdp::PageCdp;
use crate::error::AppError;

/// CDP 方法名（单测以 `calls_of` 断言调用顺序时引用，避免字面量散落）。
pub const RELEASE_PARKED_METHOD: &str = "Runtime.runIfWaitingForDebugger";

/// 解除新 session 的启动挂起。best-effort 语义由调用方决定：失败只代表「本次
/// 未解除」（target 已死 / 会话已换代），调用方记 debug 日志即可，不重试——
/// 挂起态下重发无害，target 已死时重试无意义。
pub async fn release_parked(conn: &dyn PageCdp, session_id: &str) -> Result<Value, AppError> {
    conn.send_value(RELEASE_PARKED_METHOD, json!({}), Some(session_id))
        .await
}
