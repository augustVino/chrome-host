//! app_events 仓储：Activity 流的落库与查询（SQL 唯一落点）。
//!
//! emit / SSE 广播等编排在 application/activity.rs；本层只做行 ↔ 值对象映射。

use rusqlite::params;

use crate::domain::activity::AppEvent;
use crate::error::AppError;

use crate::infrastructure::db::client::DbPool;

pub struct ActivityRepository {
    pool: DbPool,
}

impl ActivityRepository {
    pub fn new(pool: DbPool) -> Self {
        ActivityRepository { pool }
    }

    /// 落库一条事件（id 自增由 DB 生成）
    pub fn insert(&self, evt: &AppEvent) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO app_events (ts, level, event, environment_id, target_id, message)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                evt.ts,
                evt.level,
                evt.event,
                evt.environment_id,
                evt.target_id,
                evt.message
            ],
        )?;
        Ok(())
    }

    /// 某环境最近 `limit` 条（时间倒序）
    pub fn list_by_env(&self, environment_id: &str, limit: i64) -> Result<Vec<AppEvent>, AppError> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT ts, level, event, environment_id, target_id, message
             FROM app_events WHERE environment_id = ?1
             ORDER BY ts DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![environment_id, limit], |row| {
            Ok(AppEvent {
                ts: row.get(0)?,
                level: row.get(1)?,
                event: row.get(2)?,
                environment_id: row.get(3)?,
                target_id: row.get(4)?,
                message: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 只保留最近 `keep` 条，删除更旧的行；返回删除行数
    pub fn prune_keep_latest(&self, keep: i64) -> Result<usize, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "DELETE FROM app_events WHERE id NOT IN (SELECT id FROM app_events ORDER BY ts DESC LIMIT ?1)",
            params![keep],
        )?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::db::client::init_pool;
    use crate::infrastructure::db::schema::init_schema;

    fn event(ts: i64, env: Option<&str>, msg: &str) -> AppEvent {
        AppEvent {
            ts,
            level: "info".into(),
            event: "instance-started".into(),
            environment_id: env.map(str::to_string),
            target_id: Some("ins_1".into()),
            message: msg.into(),
        }
    }

    /// 落库 → 按环境倒序读取 → 按 ts 裁剪保留最新
    #[test]
    fn insert_list_and_prune_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cem-activity-repo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = init_pool(&dir.join("test.db")).unwrap();
        init_schema(&pool).unwrap();
        let repo = ActivityRepository::new(pool);

        for i in 0..5 {
            repo.insert(&event(i, Some("env_a"), &format!("a{i}"))).unwrap();
        }
        repo.insert(&event(9, Some("env_b"), "b9")).unwrap();
        repo.insert(&event(10, None, "no-env")).unwrap();

        let rows = repo.list_by_env("env_a", 200).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].message, "a4", "时间倒序");
        assert_eq!(rows[0].target_id.as_deref(), Some("ins_1"));
        assert_eq!(repo.list_by_env("env_b", 200).unwrap().len(), 1);
        assert!(repo.list_by_env("env_missing", 200).unwrap().is_empty());
        assert_eq!(repo.list_by_env("env_a", 2).unwrap().len(), 2, "limit 生效");

        assert_eq!(repo.prune_keep_latest(3).unwrap(), 4, "7 条只留最新 3 条");
        assert!(repo.list_by_env("env_a", 200).unwrap().len() <= 3);
    }
}
