//! CDP WebSocket 客户端：按需短连接（连上 → 若干命令 → 关闭丢弃）与常驻事件
//! 订阅（连上 → 事件透传 → 断线由调用方重连）两种形态同一实现：无 id 帧是否
//! 有消费方由 [`EventSink`] 决定，命令路径完全一致。
//!
//! 并发模型：`send` 为 `&self`——多条命令可同时 in-flight（写帧
//! 短锁 + id 关联的响应路由）。若「发送+等响应」全程独占连接（&mut self
//! 形态），in-flight 长命令（如 click 卡在被 alert 阻塞的页面至 15s 超时）
//! 会阻塞同连接上的对话框 handle 等一切并发命令（真机冒烟实测错过对话框
//! 黄金窗口）。
//!
//! 与 proxy.rs 的帧级桥共用 tokio-tungstenite；短连接面向 chrome-host 侧的
//! 一次性主动命令（Cookie 导出/注入、diagnostics evaluate），常驻形态面向
//! 诊断订阅（console/network 事件）。
//!
//! 纪律：
//! - 目标恒为本机回环的 CDP 端口，connect_async 直连 TCP、不经系统代理——
//!   与 client.rs 的 no_proxy 同源约定；
//! - `session_id` 参数服务于常驻 flatten 模式（Target.setAutoAttach）：
//!   Network/Runtime 的命令与事件都是 per-target session 维度（session 是
//!   连接级作用域，跨连接复用 sessionId 必 -32001 Session not found）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::error::AppError;

/// 单命令超时。CDP 命令通常是毫秒级；放宽到 15s 覆盖大批量 setCookies、
/// 截图等重命令（client.rs 的 1.5s 只够 HTTP 探活，不够 WS 命令）。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

/// CDP WS 单帧/单消息上限：默认 16 MiB / 64 MiB 会被大页面整树查询
///（Accessibility.getFullAXTree）、全页截图、outerHTML 的大响应帧触发 Error::Capacity，
/// 导致 reader_loop 退出并打断整条常驻连接。256 MiB 仍能抑制异常巨帧无界吃内存。
const CDP_WS_MAX_FRAME_SIZE: usize = 256 * 1024 * 1024;
const CDP_WS_MAX_MESSAGE_SIZE: usize = 256 * 1024 * 1024;

fn cdp_ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_frame_size(Some(CDP_WS_MAX_FRAME_SIZE))
        .max_message_size(Some(CDP_WS_MAX_MESSAGE_SIZE))
}

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>>>;
/// raw 响应通道的 pending 表：响应帧文本（不解析）回送等待者。browser_kit
/// 的 send_command_typed_raw 用它做 MB 级响应的单次反序列化（防双份内存）。
type RawPending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<String, String>>>>>;
/// 常驻连接的事件出口：无 id 帧（CDP 事件）透传给消费者
pub type EventSink = mpsc::UnboundedSender<serde_json::Value>;

/// pending 表项的取消安全守卫：send future 在任意 await 点被外层 drop
/// （如 diagnostics body 拉取的 2.5s 预算超时）时，由 Drop 即时移除表项。
/// 此前只有内层超时（15s）或响应到达才清理——被 drop 的悬挂请求会滞留
/// pending 表直到 Chrome 迟来响应被 reader 路由丢弃或连接关闭统一 drain。
/// 正常出口（响应/拒绝/内层超时/写失败）Drop 同样执行 remove，幂等无害：
/// id 单调不复用，reader 抢先移除时 remove 落空即 no-op。
struct PendingGuard {
    pending: Pending,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

/// raw 通道版取消安全守卫（语义同 [`PendingGuard`]）。
struct RawPendingGuard {
    pending: RawPending,
    id: u64,
}

impl Drop for RawPendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

/// 一次性 CDP 命令连接（可共享：`Arc<CdpConnection>` 直接发命令，无锁包裹）。
///
/// 生命周期：最后一个引用 drop 时发送 Close 帧并取消 reader 任务，底层
/// `WebSocketStream`（`split()` 的 `BiLock` Arc，两个半部都 drop 才释放）随即释放——
/// 否则 browser 级 WS 上 Chrome 持续推送 `Target.*` 事件，`read.next()` 永不返回 None，
/// 每次短连接都会泄漏 1 条 TCP/WS 连接 + 1 个 tokio 任务直到实例退出。
pub struct CdpConnection {
    /// 写半部短锁：只覆盖「写一帧」，不等响应——若把等响应也留在锁内，
    /// in-flight 长命令会重新串行化整条连接。
    write: tokio::sync::Mutex<SplitSink<WsStream, tokio_tungstenite::tungstenite::Message>>,
    /// reader 任务句柄：Drop 时 abort（取消即 drop `SplitStream`，见 [`CdpConnection::drop`]）
    reader: tokio::task::JoinHandle<()>,
    next_id: AtomicU64,
    pending: Pending,
    /// raw 响应表（send_raw 路径）：reader 优先于此表路由 id 帧
    raw_pending: RawPending,
    timeout: Duration,
}

impl CdpConnection {
    /// 连接实例的 browser 级 WS（经 /json/version 拿 webSocketDebuggerUrl）。
    /// 实例 Cookie 导出等生产路径使用。
    #[allow(dead_code)]
    pub async fn connect(port: u16) -> Result<Self, AppError> {
        let v = super::client::version(port).await?;
        let url = v.web_socket_url.ok_or_else(|| {
            AppError::business(
                500,
                "CDP_CONNECTION_FAILED",
                "CDP 未提供 webSocketDebuggerUrl",
            )
        })?;
        Self::connect_ws(&url, DEFAULT_TIMEOUT).await
    }

    /// 直连指定 wsUrl（测试入口；生产路径走 [`CdpConnection::connect`]）。
    pub async fn connect_ws(ws_url: &str, timeout: Duration) -> Result<Self, AppError> {
        Self::connect_ws_eventing(ws_url, timeout, None).await
    }

    /// 连接实例 browser 级 WS 并把事件帧透传给 `events`（常驻订阅形态）：
    /// 无 id 帧路由到事件通道，命令路径与短连接完全一致。
    pub async fn connect_eventing(port: u16, events: EventSink) -> Result<Self, AppError> {
        let v = super::client::version(port).await?;
        let url = v.web_socket_url.ok_or_else(|| {
            AppError::business(
                500,
                "CDP_CONNECTION_FAILED",
                "CDP 未提供 webSocketDebuggerUrl",
            )
        })?;
        Self::connect_ws_eventing(&url, DEFAULT_TIMEOUT, Some(events)).await
    }

    pub async fn connect_ws_eventing(
        ws_url: &str,
        timeout: Duration,
        events: Option<EventSink>,
    ) -> Result<Self, AppError> {
        let (ws, _resp) = match tokio::time::timeout(
            timeout,
            tokio_tungstenite::connect_async_with_config(ws_url, Some(cdp_ws_config()), false),
        )
        .await
        {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                return Err(AppError::business(
                    500,
                    "CDP_CONNECTION_FAILED",
                    format!("CDP WS 连接失败: {e}"),
                ))
            }
            Err(_) => {
                return Err(AppError::business(
                    500,
                    "CDP_CONNECTION_FAILED",
                    format!("CDP WS 握手超时（{}ms）", timeout.as_millis()),
                ))
            }
        };
        let (write, read) = ws.split();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let raw_pending: RawPending = Arc::new(Mutex::new(HashMap::new()));
        let reader = tokio::spawn(reader_loop(read, Arc::clone(&pending), Arc::clone(&raw_pending), events));
        Ok(Self {
            write: tokio::sync::Mutex::new(write),
            reader,
            next_id: AtomicU64::new(0),
            pending,
            raw_pending,
            timeout,
        })
    }

    /// 写一帧命令并受 timeout 约束：锁获取 + 发送都在 timeout 内（Chrome 卡死 /
    /// TCP 窗口打满时写锁永不释放会拖死整条连接所有并发命令）。超时文案与读超时
    /// 同形（「CDP 命令 X 超时（Nms）」），page_service 的停滞自愈依赖该前缀形态。
    async fn write_frame(&self, method: &str, payload: &serde_json::Value) -> Result<(), AppError> {
        let text = payload.to_string();
        let outcome = tokio::time::timeout(self.timeout, async {
            let mut write = self.write.lock().await;
            write
                .send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
                .await
        })
        .await;
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                format!("CDP 命令发送失败: {e}"),
            )),
            Err(_elapsed) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                format!("CDP 命令 {method} 超时（{}ms）", self.timeout.as_millis()),
            )),
        }
    }

    /// raw 形态：发送命令并把**完整响应帧文本**回送（不解析成 Value）。供
    /// browser_kit 的 typed_raw 路径做大响应单次反序列化（getFullAXTree 的
    /// MB 级 AX 树，防 Value 中间树的双份内存峰值）。
    ///
    /// 错误语义与 [`CdpConnection::send`] 一致（Chrome error/超时/断连统一
    /// CDP_COMMAND_FAILED）；错误帧也以文本回送，由调用方解析后自行识别
    /// error 字段（信封式消费，见 browser_kit::client::RawEnvelope）。
    pub async fn send_raw(
        &self,
        method: &str,
        params: impl Serialize,
        session_id: Option<&str>,
    ) -> Result<String, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        let mut payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": serde_json::to_value(params).unwrap_or(serde_json::Value::Null),
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = serde_json::Value::String(sid.to_string());
        }

        let (tx, rx) = oneshot::channel();
        self.raw_pending.lock().unwrap().insert(id, tx);
        let _guard = RawPendingGuard {
            pending: Arc::clone(&self.raw_pending),
            id,
        };

        self.write_frame(method, &payload).await?;

        let outcome = tokio::time::timeout(self.timeout, rx).await;
        match outcome {
            Err(_elapsed) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                format!("CDP 命令 {method} 超时（{}ms）", self.timeout.as_millis()),
            )),
            Ok(Err(_closed)) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                "CDP 连接在命令完成前关闭",
            )),
            Ok(Ok(Err(message))) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                format!("CDP 命令 {method} 失败: {message}"),
            )),
            Ok(Ok(Ok(text))) => Ok(text),
        }
    }

    /// 发送命令并等待响应（`&self`：多条命令可并发 in-flight，见模块注释）。
    ///
    /// - `params` 传 `()` 表示无参数命令（序列化为 null，Chrome 接受）；
    /// - `session_id` 供 flatten 模式的 per-target 命令；browser 级命令传 None；
    /// - Chrome 侧返回 error、命令超时、连接中断统一归为
    ///   `CDP_COMMAND_FAILED`（调用方按可降级路径处理，区分码无消费方）；
    /// - 取消安全：future 在任意 await 点被 drop 时 pending 表项由
    ///   [`PendingGuard`] 即时移除——外层包 timeout 取消不再依赖内层超时兜底。
    pub async fn send<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
        session_id: Option<&str>,
    ) -> Result<T, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        let mut payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": serde_json::to_value(params).unwrap_or(serde_json::Value::Null),
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = serde_json::Value::String(sid.to_string());
        }

        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        // 插入即布防：本函数所有出口（写帧失败/响应/拒绝/内层超时/被外层
        // drop）统一经 Drop 清理 pending——取代原先散落的手动 remove
        let _guard = PendingGuard {
            pending: Arc::clone(&self.pending),
            id,
        };

        // 写帧短锁：发送完成即释放，等响应不持锁（并发 in-flight 的前提）；
        // 锁获取 + 发送都受 timeout 约束（见 write_frame）
        self.write_frame(method, &payload).await?;

        let outcome = tokio::time::timeout(self.timeout, rx).await;
        match outcome {
            // 超时：表项由 _guard Drop 移除（reader 只在收到响应时移除）
            Err(_elapsed) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                format!("CDP 命令 {method} 超时（{}ms）", self.timeout.as_millis()),
            )),
            // reader 在连接关闭时会把所有 pending 置为 Err
            Ok(Err(_closed)) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                "CDP 连接在命令完成前关闭",
            )),
            Ok(Ok(Err(message))) => Err(AppError::business(
                500,
                "CDP_COMMAND_FAILED",
                format!("CDP 命令 {method} 被拒绝: {message}"),
            )),
            Ok(Ok(Ok(result))) => serde_json::from_value(result).map_err(|e| {
                AppError::business(
                    500,
                    "CDP_COMMAND_FAILED",
                    format!("CDP 命令 {method} 响应解析失败: {e}"),
                )
            }),
        }
    }
}

/// Drop 约束（硬性，改动前先读）：**全程非阻塞、不 await、不重入任何 `std::sync::Mutex`**。
/// 最后一个 `Arc<CdpConnection>` 的 drop 点可能在 `std::sync::Mutex` 守卫内执行
/// （diagnostics_service 的 `*watched.conn.lock().unwrap() = None`），此处一旦阻塞/await
/// 或再拿同把 std 锁就是死锁。因此：Close 帧用 `now_or_never()` 尽力而为（写缓冲满则放弃，
/// abort 后 TCP 关闭对端同样能感知）；`abort()` 只是同步打标记，任务在下一个 yield 点才取消。
///
/// 语义：reader 被 abort 时不走末尾的 pending drain，pending 表随任务 drop → oneshot sender
/// drop → 在途等待者收到 `RecvError` → `send` 返回「CDP 连接在命令完成前关闭」。`send` 借 `&self`，
/// 有在途命令时 Arc 计数 > 0、Drop 不会触发，两者一致。
impl Drop for CdpConnection {
    fn drop(&mut self) {
        // 写半部可能被在途 send 持有（不可能：见上），try_lock 失败即跳过 Close
        if let Some(mut write) = self.write.try_lock().ok() {
            let _ = SinkExt::close(&mut *write).now_or_never();
        }
        self.reader.abort();
    }
}

/// 读循环：响应（带 id）路由回 pending 等待者；事件（无 id）——短连接无消费方
/// 丢弃，常驻连接透传给事件通道。事件通道随 reader 结束而 drop，
/// 消费侧 recv 返回 None 即连接已死的信号。
async fn reader_loop(
    read: SplitStream<WsStream>,
    pending: Pending,
    raw_pending: RawPending,
    events: Option<EventSink>,
) {
    let mut read = read;
    while let Some(msg) = read.next().await {
        match msg {
            Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => {
                // raw 通道优先：命中 raw_pending 的 id 直接回送帧文本（不解析）。
                // 快路径代价：非 raw 场景多做一次 HashMap::remove（miss），可忽略
                if let Some(id) = fast_id_probe(&text) {
                    if let Some(tx) = raw_pending.lock().unwrap().remove(&id) {
                        let _ = tx.send(Ok(text.to_string()));
                        continue;
                    }
                }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                    if let Some(tx) = &events {
                        // unbounded 是权衡后的选择：诊断消费端是纯内存
                        // 解析 + 定长环形，速率远高于事件到达；连接断开 reader 结束、
                        // 通道整体 drop，无累积泄漏路径。若未来接重消费者再改
                        // bounded + try_send 丢弃计数（诊断数据可丢，连接保活优先）
                        let _ = tx.send(v);
                    }
                    continue;
                };
                // raw 兜底：fast_id_probe 未命中（id 不在前缀的帧序）但确实在等
                // raw 响应——原文本回送后继续（不进入 pending 路径）
                if let Some(tx) = raw_pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(Ok(text.to_string()));
                    continue;
                }
                let tx = pending.lock().unwrap().remove(&id);
                if let Some(tx) = tx {
                    let result = match v.get("error") {
                        Some(err) => Err(format!(
                            "{} {}",
                            err.get("code").map(|c| c.to_string()).unwrap_or_default(),
                            err.get("message").and_then(|m| m.as_str()).unwrap_or("")
                        )),
                        None => Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null)),
                    };
                    let _ = tx.send(result);
                }
            }
            // Ping/Pong 由 tungstenite 读循环内部应答；Binary/Close 不属于命令通道
            Ok(_) => {}
            Err(_) => break,
        }
    }
    // 连接结束：唤醒全部等待者，避免悬挂到超时
    let stranded: Vec<_> = pending.lock().unwrap().drain().collect();
    for (_, tx) in stranded {
        let _ = tx.send(Err("CDP 连接已关闭".to_string()));
    }
    let stranded_raw: Vec<_> = raw_pending.lock().unwrap().drain().collect();
    for (_, tx) in stranded_raw {
        // 明确错误文本：此前发 String::new() 被调用方报成「Failed to deserialize … EOF」，
        // 与真正的协议解析错误不可区分
        let _ = tx.send(Err("CDP 连接已关闭".to_string()));
    }
}

/// 响应帧 id 的快速探测（raw 通道路由用）：轻量扫描 `{"id":N` 前缀，避免
/// 全帧解析。事件帧（无 id）与畸形帧返回 None，走完整解析路径。
fn fast_id_probe(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 8 || bytes[0] != b'{' {
        return None;
    }
    // serde_json 序列化的帧文本格式固定：{"id":N,...}（payload 由本模块构造）。
    // 扫描前 32 字节内 "id": 后的十进制数。切片起点取 ≤32 内最大的字符边界
    //（前 32 字节含多字节字符时裸 `[..32]` 会 panic，杀死 reader 并让在途命令挂到超时）
    let head = &text[..(0..=text.len().min(32)).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0)];
    let pos = head.find("\"id\":")?;
    let rest = &head[pos + 5..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::response::Response;
    use axum::routing::get;
    use axum::Router;
    use serde_json::json;

    /// mock CDP server：Echo.ok 原样回传 params；Echo.fail 回 error；
    /// Echo.hang 永不响应（测超时）；Echo.session 回传请求里的 sessionId。
    async fn mock_socket(mut socket: WebSocket) {
        while let Some(Ok(msg)) = socket.recv().await {
            let Message::Text(text) = msg else { continue };
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                continue;
            };
            let reply = match v["method"].as_str() {
                Some("Echo.ok") => json!({ "id": id, "result": v["params"] }),
                Some("Echo.session") => json!({
                    "id": id,
                    "result": { "sessionId": v.get("sessionId").cloned().unwrap_or(Value::Null) }
                }),
                Some("Echo.fail") => {
                    json!({ "id": id, "error": { "code": -32000, "message": "boom" } })
                }
                Some("Echo.close") => break, // 直接断开：验证等待者立即失败而非等到超时
                _ => continue,               // Echo.hang 等：不响应
            };
            let _ = socket.send(Message::Text(reply.to_string().into())).await;
        }
    }

    async fn mock_handler(ws: WebSocketUpgrade) -> Response {
        ws.on_upgrade(mock_socket)
    }

    use serde_json::Value;

    async fn spawn_mock() -> String {
        let app = Router::new().route("/ws", get(mock_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("ws://127.0.0.1:{}/ws", addr.port())
    }

    #[tokio::test]
    async fn command_roundtrip_deserializes_response() {
        let url = spawn_mock().await;
        let conn = CdpConnection::connect_ws(&url, DEFAULT_TIMEOUT)
            .await
            .unwrap();
        let out: Value = conn
            .send("Echo.ok", json!({ "hello": "world", "n": 42 }), None)
            .await
            .unwrap();
        assert_eq!(out["hello"], "world");
        assert_eq!(out["n"], 42);
    }

    /// fast_id_probe 的 head 切片必须落在字符边界：前 32 字节含多字节字符时
    /// 旧实现 `&text[..32]` panic，会杀死 reader 并让在途命令挂到超时。
    /// 样本枚举前缀长度找「32 落在字符中间」的输入，断言不 panic 且 id 解析正确
    #[test]
    fn fast_id_probe_never_splits_multibyte_char() {
        // 前缀 `{"id":1,"result":{"k":"` 为 ASCII，后续填多字节；32 字节处落在字符内部即命中 panic 样本
        let prefix = "{\"id\":1,\"result\":{\"k\":\"";
        let mut hit_split = false;
        for pad in 0..prefix.len() {
            let text = format!("{}{}", &prefix[..pad], "中".repeat(40));
            if text.len() > 32 && !text.is_char_boundary(32) {
                hit_split = true;
            }
            let id = fast_id_probe(&text);
            if prefix[..pad].contains("\"id\":") {
                // id 后尚未跟数字（截断在冒号后）→ None；至少完整 `{"id":1` 才能解析
                if pad >= 7 {
                    assert_eq!(id, Some(1), "pad={pad}");
                }
            }
        }
        assert!(hit_split, "样本集应覆盖「32 字节落在多字节字符内部」的情形");
        // 正常形态回归
        assert_eq!(fast_id_probe("{\"id\":1,\"result\":{}}"), Some(1));
        assert_eq!(fast_id_probe("{\"method\":\"X\"}"), None);
        assert_eq!(fast_id_probe("{}"), None);
    }

    /// 短连接生命周期回归：`CdpConnection` drop 后应向对端发送 Close 并取消 reader，
    /// mock 服务端观察到连接关闭（recv 返回 None 或 Close）——不再泄漏到实例退出。
    /// abort 是异步取消，用 timeout(1s) 等待而非即时断言
    #[tokio::test]
    async fn drop_closes_connection_and_cancels_reader() {
        // mock：回显命令；连接关闭（Close 帧 / TCP 断开）时通过 oneshot 通知测试侧
        async fn closing_socket(mut socket: WebSocket, closed: oneshot::Sender<()>) {
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { break };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else { continue };
                let _ = socket
                    .send(Message::Text(json!({ "id": id, "result": v["params"] }).to_string().into()))
                    .await;
            }
            let _ = closed.send(());
        }
        let tx_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<oneshot::Sender<()>>));
        let handler_slot = tx_slot.clone();
        let app = Router::new().route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let tx_slot = handler_slot.clone();
                async move {
                    let tx = std::mem::replace(&mut *tx_slot.lock().unwrap(), None).unwrap();
                    ws.on_upgrade(move |s| closing_socket(s, tx))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("ws://127.0.0.1:{}/ws", addr.port());

        let (tx, rx) = oneshot::channel();
        *tx_slot.lock().unwrap() = Some(tx);
        let conn = CdpConnection::connect_ws(&url, DEFAULT_TIMEOUT).await.unwrap();
        let out: Value = conn.send("Echo.ok", json!({ "n": 1 }), None).await.unwrap();
        assert_eq!(out["n"], 1, "关闭前命令正常");
        drop(conn);
        tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .expect("drop 后 1s 内 mock 应观察到连接关闭（Close 帧或 TCP 关闭）")
            .unwrap();
    }

    #[tokio::test]
    async fn sequential_commands_no_cross_talk() {
        let url = spawn_mock().await;
        let conn = CdpConnection::connect_ws(&url, DEFAULT_TIMEOUT)
            .await
            .unwrap();
        let a: Value = conn
            .send("Echo.ok", json!({ "seq": 1 }), None)
            .await
            .unwrap();
        let b: Value = conn
            .send("Echo.ok", json!({ "seq": 2 }), None)
            .await
            .unwrap();
        assert_eq!(a["seq"], 1);
        assert_eq!(b["seq"], 2);
    }

    #[tokio::test]
    async fn chrome_error_maps_to_command_failed() {
        let url = spawn_mock().await;
        let conn = CdpConnection::connect_ws(&url, DEFAULT_TIMEOUT)
            .await
            .unwrap();
        let err = conn.send::<Value>("Echo.fail", (), None).await.unwrap_err();
        assert_eq!(err.code(), "CDP_COMMAND_FAILED");
        assert!(err.to_string().contains("boom"));
    }

    #[tokio::test]
    async fn timeout_maps_to_command_failed() {
        let url = spawn_mock().await;
        let conn = CdpConnection::connect_ws(&url, Duration::from_millis(300))
            .await
            .unwrap();
        let err = conn.send::<Value>("Echo.hang", (), None).await.unwrap_err();
        assert_eq!(err.code(), "CDP_COMMAND_FAILED");
        assert!(err.to_string().contains("超时"));
    }

    /// 取消安全回归：外层 timeout drop 掉 send future 时，pending
    /// 表项必须被 Drop guard 即时移除——否则悬挂请求会滞留 pending 表
    /// 直到连接关闭（只有内层超时或响应到达才清理）
    #[tokio::test]
    async fn dropped_send_removes_pending_entry() {
        let url = spawn_mock().await;
        // 内层超时 10s：若 drop 不清理，表项将滞留至 10s 内层超时——直接断言 0
        let conn = CdpConnection::connect_ws(&url, Duration::from_secs(10))
            .await
            .unwrap();
        let _ = tokio::time::timeout(
            Duration::from_millis(100),
            conn.send::<Value>("Echo.hang", (), None),
        )
        .await; // Elapsed：send future 在此被 drop
        assert_eq!(
            conn.pending.lock().unwrap().len(),
            0,
            "drop 后 pending 表项必须即时清理"
        );
        // 后续命令不受残留表项影响（id 递增不冲突）
        let out: Value = conn.send("Echo.ok", json!({ "n": 1 }), None).await.unwrap();
        assert_eq!(out["n"], 1);
    }

    #[tokio::test]
    async fn session_id_passthrough() {
        let url = spawn_mock().await;
        let conn = CdpConnection::connect_ws(&url, DEFAULT_TIMEOUT)
            .await
            .unwrap();
        let out: Value = conn
            .send("Echo.session", (), Some("target-session-1"))
            .await
            .unwrap();
        assert_eq!(out["sessionId"], "target-session-1");
    }

    #[tokio::test]
    async fn early_disconnect_fails_waiters_immediately() {
        let url = spawn_mock().await;
        // 超时设 10s：若断开路径失效，本测试会挂满 10s 才超时失败——断言快速失败即证明
        // reader 的 pending 清理逻辑生效
        let conn = CdpConnection::connect_ws(&url, Duration::from_secs(10))
            .await
            .unwrap();
        let err = conn
            .send::<Value>("Echo.close", (), None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "CDP_COMMAND_FAILED");
        assert!(err.to_string().contains("关闭"));
    }

    /// send 并发 in-flight 回归：gated 命令响应被服务端扣住期间，
    /// 同连接另一条命令必须能正常完成。任何把「等响应」留在锁内的实现，
    /// 第二条要等第一条超时（15s），500ms 预算直接判负。
    #[tokio::test]
    async fn concurrent_sends_do_not_serialize_on_inflight_response() {
        // mock：Echo.gated 扣住响应；Echo.release 到达后补发 gated 的响应
        async fn gated_socket(mut socket: WebSocket) {
            let mut stashed: Option<u64> = None;
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                    continue;
                };
                match v["method"].as_str() {
                    Some("Echo.gated") => stashed = Some(id),
                    Some("Echo.release") => {
                        if let Some(gid) = stashed.take() {
                            let _ = socket
                                .send(Message::Text(
                                    json!({ "id": gid, "result": { "released": true } })
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        }
                        let _ = socket
                            .send(Message::Text(
                                json!({ "id": id, "result": {} }).to_string().into(),
                            ))
                            .await;
                    }
                    _ => {
                        let _ = socket
                            .send(Message::Text(
                                json!({ "id": id, "result": v["params"].clone() })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
            }
        }
        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(gated_socket) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("ws://127.0.0.1:{}/ws", addr.port());

        let conn = Arc::new(
            CdpConnection::connect_ws(&url, DEFAULT_TIMEOUT)
                .await
                .unwrap(),
        );
        // gated 后台 in-flight：spawn 后留一拍（current_thread runtime 下 sleep
        // 让任务跑到等响应处），确保它已发出且响应被扣住
        let c = Arc::clone(&conn);
        let gated = tokio::spawn(async move {
            c.send::<Value>("Echo.gated", json!({ "slow": true }), None)
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let ok = tokio::time::timeout(
            Duration::from_millis(500),
            conn.send::<Value>("Echo.ok", json!({ "n": 7 }), None),
        )
        .await
        .expect("in-flight 命令不得阻塞同连接的其他 send")
        .unwrap();
        assert_eq!(ok["n"], 7);

        // 放行：gated 收到补发响应（id 路由正确性）
        conn.send::<Value>("Echo.release", (), None).await.unwrap();
        let gated_out = tokio::time::timeout(Duration::from_secs(2), gated)
            .await
            .expect("release 后 gated 应收到补发响应")
            .unwrap()
            .unwrap();
        assert_eq!(gated_out["released"], true);
    }

    /// 常驻形态：事件帧（无 id）透传给 EventSink，命令路径不变；
    /// reader 结束时通道 drop → 消费侧 recv None 即「连接已死」信号
    #[tokio::test]
    async fn eventing_routes_events_and_signals_close() {
        // mock：收到 Echo.event 命令后先推一个事件帧（无 id）再回命令响应；
        // Echo.close 断开连接
        async fn event_socket(mut socket: WebSocket) {
            while let Some(Ok(msg)) = socket.recv().await {
                let Message::Text(text) = msg else { continue };
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                    continue;
                };
                match v["method"].as_str() {
                    Some("Echo.event") => {
                        let event = json!({ "method": "Test.event", "params": { "n": 7 }, "sessionId": "sess-1" });
                        let _ = socket.send(Message::Text(event.to_string().into())).await;
                        let _ = socket
                            .send(Message::Text(
                                json!({ "id": id, "result": {} }).to_string().into(),
                            ))
                            .await;
                    }
                    Some("Echo.close") => break,
                    _ => {}
                }
            }
        }
        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(event_socket) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("ws://127.0.0.1:{}/ws", addr.port());

        let (tx, mut rx) = mpsc::unbounded_channel();
        let conn = CdpConnection::connect_ws_eventing(&url, DEFAULT_TIMEOUT, Some(tx))
            .await
            .unwrap();

        // 命令仍可用（同一连接双通道）
        conn.send::<Value>("Echo.event", (), None).await.unwrap();
        let event = rx.recv().await.expect("事件帧应透传");
        assert_eq!(event["method"], "Test.event");
        assert_eq!(event["params"]["n"], 7);
        assert_eq!(
            event["sessionId"], "sess-1",
            "session 维度保留（常驻订阅核心）"
        );

        // 连接关闭 → 通道 drop → recv None（重连循环的退出信号）
        let _ = conn.send::<Value>("Echo.close", (), None).await;
        let mut none_count = 0;
        for _ in 0..3 {
            if rx.recv().await.is_none() {
                none_count += 1;
                break;
            }
        }
        assert_eq!(none_count, 1, "连接死后通道应终止");
    }

    /// 写路径超时：写锁被外部长时间持有时，send 必须在 timeout 内返回
    /// CDP_COMMAND_FAILED（此前 lock().await 不设上限，整条连接永久挂死）。
    #[tokio::test]
    async fn write_lock_wait_is_bounded_by_timeout() {
        let url = spawn_mock().await;
        let conn = CdpConnection::connect_ws(&url, Duration::from_millis(200))
            .await
            .unwrap();
        // 模拟另一条发送卡在写帧（持写锁不释放）
        let held = conn.write.lock().await;
        let t0 = tokio::time::Instant::now();
        let err = conn.send::<Value>("Echo.ok", json!({}), None).await.unwrap_err();
        assert_eq!(err.code(), "CDP_COMMAND_FAILED");
        assert!(err.to_string().contains("超时"), "{err}");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "写锁等待必须受 timeout 约束: {:?}",
            t0.elapsed()
        );
        drop(held);
        // 连接仍可用
        let out: Value = conn.send("Echo.ok", json!({ "ok": 1 }), None).await.unwrap();
        assert_eq!(out["ok"], 1);
    }

    /// 握手超时：TCP 已连但 WS 服务端不回应握手时 connect_ws 必须按 timeout 返回，
    /// 不得永久悬挂。
    #[tokio::test]
    async fn handshake_is_bounded_by_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // 接受连接但永不回复 HTTP upgrade（持有到测试结束）
        let _hold = Arc::new(Mutex::new(Vec::new()));
        let hold = Arc::clone(&_hold);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                hold.lock().unwrap().push(stream);
            }
        });
        let t0 = tokio::time::Instant::now();
        let err = CdpConnection::connect_ws(
            &format!("ws://127.0.0.1:{port}/ws"),
            Duration::from_millis(200),
        )
        .await
        .err()
        .expect("握手无响应应超时返回错误");
        assert_eq!(err.code(), "CDP_CONNECTION_FAILED");
        assert!(err.to_string().contains("超时"), "{err}");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "握手必须在 timeout 内返回: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn ws_config_raises_limits_above_tungstenite_defaults() {
        let cfg = cdp_ws_config();
        assert_eq!(cfg.max_frame_size, Some(CDP_WS_MAX_FRAME_SIZE));
        assert_eq!(cfg.max_message_size, Some(CDP_WS_MAX_MESSAGE_SIZE));
        assert!(
            cfg.max_frame_size.unwrap() > 16 * 1024 * 1024,
            "max_frame_size 必须高于 tungstenite 默认 16 MiB"
        );
        assert!(
            cfg.max_message_size.unwrap() > 64 * 1024 * 1024,
            "max_message_size 必须高于 tungstenite 默认 64 MiB"
        );
    }

    /// 超大响应帧（> tungstenite 默认 16 MiB 单帧上限）不得触发 Error::Capacity
    /// 打断整条连接：本地 listener 回一个超限帧，应完整收到
    #[tokio::test]
    async fn large_response_frame_over_default_limit_is_received() {
        const BIG_LEN: usize = 16 * 1024 * 1024 + 4096;
        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(msg)) = socket.recv().await {
                        let Message::Text(text) = msg else { continue };
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let Some(id) = v.get("id").and_then(|x| x.as_u64()) else {
                            continue;
                        };
                        let data = "x".repeat(BIG_LEN);
                        let reply = json!({ "id": id, "result": { "data": data } }).to_string();
                        let _ = socket.send(Message::Text(reply.into())).await;
                    }
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("ws://127.0.0.1:{}/ws", addr.port());
        let conn = CdpConnection::connect_ws(&url, Duration::from_secs(30))
            .await
            .unwrap();
        let raw = tokio::time::timeout(
            Duration::from_secs(30),
            conn.send_raw("Echo.big", json!({}), None),
        )
        .await
        .expect("大帧响应不应超时")
        .expect("超过默认 16MiB 的响应帧必须能完整接收");
        assert!(raw.len() > BIG_LEN, "收到完整大响应（{} 字节）", raw.len());
        assert!(raw.contains("\"data\":\"xxx"), "响应内容完整");
    }

    /// raw 通道关闭 drain：必须返回明确错误文本（CDP 连接已关闭），而非空串导致
    /// 调用方解析出误导性的「Failed to deserialize … EOF」。
    #[tokio::test]
    async fn raw_pending_drain_reports_explicit_closed_error() {
        let url = spawn_mock().await;
        let conn = CdpConnection::connect_ws(&url, Duration::from_secs(10))
            .await
            .unwrap();
        let err = conn
            .send_raw("Echo.close", json!({}), None)
            .await
            .expect_err("连接关闭时 send_raw 应返回明确错误");
        assert_eq!(err.code(), "CDP_COMMAND_FAILED");
        assert!(err.to_string().contains("CDP 连接已关闭"), "{err}");
    }
}
