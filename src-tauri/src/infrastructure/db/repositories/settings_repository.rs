//! app_settings 仓储：键值读写的 SQL 唯一落点。
//!
//! 键名、默认值与业务校验都在 application/settings_service.rs；这里不认识任何键。

use rusqlite::{params, OptionalExtension};

use crate::error::AppError;

use crate::infrastructure::db::client::DbPool;

pub struct SettingsRepository {
    pool: DbPool,
}

impl SettingsRepository {
    pub fn new(pool: DbPool) -> Self {
        SettingsRepository { pool }
    }

    /// 读键值；无行 → `None`（默认值由调用方决定）
    pub fn get(&self, key: &str) -> Result<Option<String>, AppError> {
        let conn = self.pool.get()?;
        let value = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    /// 写键值（存在即覆盖），同时刷新 updated_at
    pub fn set(&self, key: &str, value: &str) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = ?2, updated_at = ?3",
            params![key, value, chrono::Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::db::client::init_pool;
    use crate::infrastructure::db::schema::init_schema;

    /// 缺省 None → 写入可读回 → 覆盖写
    #[test]
    fn get_missing_then_set_and_overwrite() {
        let dir = std::env::temp_dir().join(format!("cem-settings-repo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = init_pool(&dir.join("test.db")).unwrap();
        init_schema(&pool).unwrap();
        let repo = SettingsRepository::new(pool);

        assert_eq!(repo.get("k").unwrap(), None, "无行 = None（默认值由调用方决定）");
        repo.set("k", "v1").unwrap();
        assert_eq!(repo.get("k").unwrap().as_deref(), Some("v1"));
        repo.set("k", "v2").unwrap();
        assert_eq!(repo.get("k").unwrap().as_deref(), Some("v2"), "UPSERT 覆盖而非重复插入");

        let conn = repo.pool.get().unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM app_settings WHERE key = 'k'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }
}
