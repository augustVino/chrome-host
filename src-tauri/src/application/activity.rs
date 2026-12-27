//! Activity 流：应用内事件日志。
//!
//! 铁律：emit 与落库走同一入口（防双写遗漏）——服务层禁止直接调 app.emit，
//! 统一经 `Activity::record`。target 为实例时 environment_id 自动回填（查实例所属环境）。
//! record 同点旁挂 SSE broadcast（[`SSE_CHANNEL_CAP`]）：REST `/api/v1/events`
//! 订阅者收到落库行同款富事件；无订阅者时 send 为 no-op，满 256 滞后仅丢该订阅者
//!（SSE 语义可接受，订阅侧以 lagged 注释行感知）。
//!
//! 落库失败（连接池不可用 / 写失败）只告警、不阻断 emit 与广播：Activity 是留痕面，
//! 不该让日志表的问题挡住业务事件通知。SQL 在 ActivityRepository。

use std::sync::Arc;
use tokio::sync::broadcast::{self, Receiver, Sender};

use tauri::{AppHandle, Emitter};

pub use crate::domain::activity::AppEvent;
use crate::error::AppError;
use crate::infrastructure::db::client::DbPool;
use crate::infrastructure::db::repositories::activity_repository::ActivityRepository;
use crate::infrastructure::db::repositories::instance_repository::InstanceRepository;

/// 超过该条数时启动清理旧行
const MAX_EVENTS: i64 = 5000;
/// 单次按环境查询的条数上限（调用方传更大值也只给这么多）
const MAX_LIST_LIMIT: i64 = 200;
/// SSE 旁挂通道容量：覆盖订阅者短暂停顿（如终端渲染）的突发；
/// 满则该订阅者滞后丢事件（不阻断 record 主路径）
const SSE_CHANNEL_CAP: usize = 256;

pub struct Activity {
    app: AppHandle,
    events: ActivityRepository,
    instances: InstanceRepository,
    sse: Arc<Sender<AppEvent>>,
}

impl Activity {
    pub fn new(app: AppHandle, pool: DbPool) -> Self {
        let (sse, _) = broadcast::channel(SSE_CHANNEL_CAP);
        Activity {
            app,
            events: ActivityRepository::new(pool.clone()),
            instances: InstanceRepository::new(pool),
            sse: Arc::new(sse),
        }
    }

    /// SSE 订阅入口：每次调用返回独立 Receiver（/api/v1/events 每连接一个；
    /// 连接断开随 stream drop 自动退订，无泄漏）
    pub fn subscribe(&self) -> Receiver<AppEvent> {
        self.sse.subscribe()
    }

    /// 统一入口：落库 + emit + SSE broadcast（三者同点，防双写遗漏）。
    /// environment_id 传 None 且 target 是实例时，自动回填其所属环境。
    pub fn record(
        &self,
        level: &str,
        event: &str,
        environment_id: Option<&str>,
        target_id: Option<&str>,
        message: &str,
    ) {
        let ts = chrono::Utc::now().timestamp_millis();
        let environment_id = match environment_id {
            Some(e) => Some(e.to_string()),
            // 回填失败（实例已删 / DB 瞬时错误）按「无环境」记，不阻断事件
            None => target_id.and_then(|t| self.resolve_environment_id(t).ok().flatten()),
        };
        let evt = AppEvent {
            ts,
            level: level.to_string(),
            event: event.to_string(),
            environment_id: environment_id.clone(),
            target_id: target_id.map(str::to_string),
            message: message.to_string(),
        };
        if let Err(e) = self.events.insert(&evt) {
            tracing::warn!("activity 落库失败（事件照常 emit/广播）: event={} {e}", evt.event);
        }
        // 无订阅者 = no-op；某订阅者滞后仅丢具（其 stream 会收到 lagged 标记）
        let _ = self.sse.send(evt.clone());
        if let Err(e) = self.app.emit(
            &evt.event,
            serde_json::json!({ "id": evt.target_id, "environmentId": evt.environment_id, "message": evt.message }),
        ) {
            tracing::error!("发送事件 {} 失败: {e}", evt.event);
        }
    }

    fn resolve_environment_id(&self, target_id: &str) -> Result<Option<String>, AppError> {
        self.instances.environment_id_of(target_id)
    }

    /// 启动清理：仅保留最近 5000 条
    pub fn cleanup(&self) {
        if let Err(e) = self.events.prune_keep_latest(MAX_EVENTS) {
            tracing::warn!("activity 启动清理失败（忽略，下次启动再试）: {e}");
        }
    }

    pub fn list_by_env(&self, environment_id: &str, limit: i64) -> Result<Vec<AppEvent>, AppError> {
        self.events
            .list_by_env(environment_id, limit.clamp(1, MAX_LIST_LIMIT))
    }
}
