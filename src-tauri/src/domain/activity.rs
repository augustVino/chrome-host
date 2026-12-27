//! 应用内事件（Activity 流）值对象：落库行、SSE 帧与前端 payload 的同一形状。
//! 纯数据无 IO；落库/查询在 infrastructure/db/repositories/activity_repository.rs，
//! 编排（emit + 广播）在 application/activity.rs。

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppEvent {
    pub ts: i64,
    pub level: String,
    pub event: String,
    pub environment_id: Option<String>,
    pub target_id: Option<String>,
    pub message: String,
}
