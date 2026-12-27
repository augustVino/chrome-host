use rusqlite::params;

use crate::domain::environment::{Environment, SessionCapture};
use crate::error::AppError;

use crate::infrastructure::db::client::DbPool;

pub struct EnvironmentRepository {
    pool: DbPool,
}

impl EnvironmentRepository {
    pub fn new(pool: DbPool) -> Self {
        EnvironmentRepository { pool }
    }

    pub fn insert(&self, env: &Environment) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO environments (id, name, hosts_source_type, hosts_local_text, hosts_source_url, icon, startup_args, keep_alive, created_at, updated_at, session_capture, color) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                env.id,
                env.name,
                env.hosts_source_type.as_str(),
                env.hosts_local_text,
                env.hosts_source_url,
                env.icon,
                env.startup_args,
                env.keep_alive as i64,
                env.created_at,
                env.updated_at,
                env.session_capture.as_str(),
                env.color,
            ],
        )?;
        Ok(())
    }

    /// 按列名显式 SELECT（不用 SELECT *）：旧库 ALTER 追加的两列在末尾，与新库
    /// CREATE 内联的列序不同，按位置读会错位。
    const SELECT_COLS: &'static str =
        "id, name, hosts_source_type, hosts_local_text, hosts_source_url, icon, startup_args, keep_alive, created_at, updated_at, session_capture, color";

    pub fn get(&self, id: &str) -> Result<Environment, AppError> {
        let conn = self.pool.get()?;
        let result = conn.query_row(
            &format!("SELECT {} FROM environments WHERE id = ?1", Self::SELECT_COLS),
            params![id],
            Self::map_row,
        );
        result.map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                AppError::not_found("ENVIRONMENT_NOT_FOUND", format!("环境不存在: {id}"))
            }
            other => other.into(),
        })
    }

    pub fn list(&self) -> Result<Vec<Environment>, AppError> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM environments ORDER BY created_at DESC",
            Self::SELECT_COLS
        ))?;
        let rows = stmt.query_map([], Self::map_row)?;
        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }
        Ok(result)
    }

    pub fn delete(&self, id: &str) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute("DELETE FROM environments WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// 全行更新（PATCH 后由服务层组装完整实体）
    pub fn update(&self, env: &Environment) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE environments SET name = ?1, hosts_source_type = ?2, hosts_local_text = ?3, hosts_source_url = ?4, icon = ?5, startup_args = ?6, keep_alive = ?7, updated_at = ?8, session_capture = ?9, color = ?10 WHERE id = ?11",
            params![
                env.name,
                env.hosts_source_type.as_str(),
                env.hosts_local_text,
                env.hosts_source_url,
                env.icon,
                env.startup_args,
                env.keep_alive as i64,
                env.updated_at,
                env.session_capture.as_str(),
                env.color,
                env.id,
            ],
        )?;
        Ok(())
    }

    fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Environment> {
        Ok(Environment {
            id: row.get(0)?,
            name: row.get(1)?,
            // NOT NULL 列，但用 Option 读取容错（与 session_capture 同款）：未知值回退 remote
            hosts_source_type: row
                .get::<_, Option<String>>(2)?
                .and_then(|s| crate::domain::environment::HostsSourceType::parse(&s))
                .unwrap_or_default(),
            hosts_local_text: row.get(3)?,
            hosts_source_url: row.get(4)?,
            icon: row.get(5)?,
            startup_args: row.get(6)?,
            keep_alive: row.get::<_, i64>(7)? != 0,
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
            // NOT NULL 列，但用 Option 读取容错：列序变动/NULL 时回退默认档而非报错
            session_capture: row
                .get::<_, Option<String>>(10)?
                .map(|s| SessionCapture::from_db(&s))
                .unwrap_or_default(),
            color: row.get(11)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::db::client;

    fn test_pool() -> DbPool {
        let dir = std::env::temp_dir().join(format!("cem-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = client::init_pool(&dir.join("test.db")).unwrap();
        crate::infrastructure::db::schema::init_schema(&pool).unwrap();
        pool
    }

    fn sample_env(id: &str) -> Environment {
        Environment {
            id: id.to_string(),
            name: "Staging".to_string(),
            hosts_source_type: Default::default(),
            hosts_local_text: None,
            hosts_source_url: None,
            icon: None,
            startup_args: None,
            keep_alive: false,
            session_capture: Default::default(),
            color: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn insert_get_delete_roundtrip() {
        let pool = test_pool();
        let repo = EnvironmentRepository::new(pool);
        repo.insert(&sample_env("env_a")).unwrap();

        let fetched = repo.get("env_a").unwrap();
        assert_eq!(fetched.name, "Staging");

        repo.delete("env_a").unwrap();
        assert!(repo.get("env_a").is_err_and(|e| e.code() == "ENVIRONMENT_NOT_FOUND"));
    }

    /// 两新列往返：local 类型 + 多行文本 + 同时残留 url，update 后再读一致
    #[test]
    fn hosts_source_columns_roundtrip() {
        use crate::domain::environment::HostsSourceType;
        let pool = test_pool();
        let repo = EnvironmentRepository::new(pool);
        let mut env = sample_env("env_local");
        env.hosts_source_type = HostsSourceType::Local;
        env.hosts_local_text = Some("192.0.2.1 api.example.com\n# 注释\n".into());
        env.hosts_source_url = Some("https://h/hosts".into());
        repo.insert(&env).unwrap();

        let fetched = repo.get("env_local").unwrap();
        assert_eq!(fetched.hosts_source_type, HostsSourceType::Local);
        assert_eq!(fetched.hosts_local_text.as_deref(), Some("192.0.2.1 api.example.com\n# 注释\n"));
        assert_eq!(fetched.hosts_source_url.as_deref(), Some("https://h/hosts"));
        assert_eq!(repo.list().unwrap()[0].id, "env_local", "list 同样读得到新列");

        env.hosts_source_type = HostsSourceType::Remote;
        env.hosts_local_text = None;
        env.color = Some("g3".into());
        repo.update(&env).unwrap();
        let fetched = repo.get("env_local").unwrap();
        assert_eq!(fetched.hosts_source_type, HostsSourceType::Remote);
        assert!(fetched.hosts_local_text.is_none());
        assert_eq!(fetched.color.as_deref(), Some("g3"), "update 写入 color 并回读");
        assert_eq!(repo.list().unwrap()[0].color.as_deref(), Some("g3"), "list 同样读得到 color");

        env.color = None;
        repo.update(&env).unwrap();
        assert_eq!(repo.get("env_local").unwrap().color, None, "显式置空回自动");
    }

    #[test]
    fn get_missing_returns_not_found_code() {
        let pool = test_pool();
        let repo = EnvironmentRepository::new(pool);
        let err = repo.get("nope").unwrap_err();
        assert_eq!(err.code(), "ENVIRONMENT_NOT_FOUND");
    }
}
