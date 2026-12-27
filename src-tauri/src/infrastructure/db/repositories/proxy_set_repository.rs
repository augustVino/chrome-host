//! 代理套组仓储：proxy_sets 表 CRUD + 实例引用查询。
//!
//! 仅数据访问，不做业务校验（规则解析 / 名称校验 / 引用保护都在服务层）。
//! JSON 列（local_maps_json / remote_maps_json / upstream_json）在仓储边界
//! **原样存取字符串**：落库前已由 domain::proxy_rules 规范化，仓储不二次解析
//! （与 environments.hosts_local_text 同风格——避免仓储层复制一份校验逻辑）。

use rusqlite::{params, OptionalExtension};

use crate::error::AppError;

use crate::infrastructure::db::client::DbPool;

/// 一行 proxy_sets 的原始形态（JSON 列仍是字符串；解析成规则是服务层的事）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySetRow {
    pub id: String,
    pub name: String,
    /// 规范化后的 localMaps JSON 数组字符串；缺省 `[]`
    pub local_maps_json: String,
    /// 规范化后的 remoteMaps JSON 数组字符串
    pub remote_maps_json: String,
    /// 规范化后的 upstream 对象 JSON 字符串；NULL = 不用上游
    pub upstream_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub struct ProxySetRepository {
    pool: DbPool,
}

const SELECT: &str = "SELECT id, name, local_maps_json, remote_maps_json, upstream_json, created_at, updated_at FROM proxy_sets";

impl ProxySetRepository {
    pub fn new(pool: DbPool) -> Self {
        ProxySetRepository { pool }
    }

    /// 全量列表，按创建时间 + id 稳定排序（GUI 左栏与 CLI 表格的顺序不抖动）
    pub fn list(&self) -> Result<Vec<ProxySetRow>, AppError> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(&format!("{SELECT} ORDER BY created_at ASC, id ASC"))?;
        let rows = stmt.query_map([], Self::map_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get(&self, id: &str) -> Result<ProxySetRow, AppError> {
        let conn = self.pool.get()?;
        conn.query_row(&format!("{SELECT} WHERE id = ?1"), params![id], Self::map_row)
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    AppError::not_found("PROXY_SET_NOT_FOUND", format!("代理套组不存在: {id}"))
                }
                other => other.into(),
            })
    }

    /// 按 id 是否存在（绑定前校验用；不构造整行）
    pub fn exists(&self, id: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_sets WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }

    /// 同名套组是否已存在（排除自身 id，用于重命名）
    pub fn name_exists(&self, name: &str, exclude_id: Option<&str>) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_sets WHERE name = ?1 AND (?2 IS NULL OR id <> ?2)",
            params![name, exclude_id],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }

    /// 插入或整行替换（id 由服务层生成）。并发重名由 DB 唯一索引兜底，
    /// 调用方把 `SqliteFailure` 的 UNIQUE 冲突映射为 409
    pub fn upsert(&self, row: &ProxySetRow) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO proxy_sets (id, name, local_maps_json, remote_maps_json, upstream_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               local_maps_json = excluded.local_maps_json,
               remote_maps_json = excluded.remote_maps_json,
               upstream_json = excluded.upstream_json,
               updated_at = excluded.updated_at",
            params![
                row.id,
                row.name,
                row.local_maps_json,
                row.remote_maps_json,
                row.upstream_json,
                row.created_at,
                row.updated_at,
            ],
        )?;
        Ok(())
    }

    /// 删除；返回是否真的删了（false = 不存在）
    pub fn delete(&self, id: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute("DELETE FROM proxy_sets WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    /// 绑定了该套组的实例 id 列表（删除保护 + 保存后热推送的目标集）。
    /// 按创建时间稳定排序，message 里列实例时顺序可预期
    pub fn instance_ids_bound_to(&self, set_id: &str) -> Result<Vec<String>, AppError> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id FROM instances WHERE proxy_set_id = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![set_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 读某实例当前绑定的套组 id（NULL → None）。实例不存在 → 404
    pub fn instance_binding(&self, instance_id: &str) -> Result<Option<String>, AppError> {
        let conn = self.pool.get()?;
        let raw: Option<Option<String>> = conn
            .query_row(
                "SELECT proxy_set_id FROM instances WHERE id = ?1",
                params![instance_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.ok_or_else(|| {
            AppError::not_found("INSTANCE_NOT_FOUND", format!("实例不存在: {instance_id}"))
        })
    }

    fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProxySetRow> {
        Ok(ProxySetRow {
            id: row.get(0)?,
            name: row.get(1)?,
            local_maps_json: row.get(2)?,
            remote_maps_json: row.get(3)?,
            upstream_json: row.get(4)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
        })
    }
}

/// 判断 upsert 的错误是否为 name 唯一索引冲突（并发重名兜底）
pub fn is_unique_violation(e: &AppError) -> bool {
    matches!(e, AppError::Db(rusqlite::Error::SqliteFailure(err, _))
        if err.code == rusqlite::ErrorCode::ConstraintViolation
            && (err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pool() -> DbPool {
        let dir = std::env::temp_dir().join(format!("ps-repo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        crate::infrastructure::db::schema::init_schema(&pool).unwrap();
        pool
    }

    fn row(id: &str, name: &str) -> ProxySetRow {
        ProxySetRow {
            id: id.into(),
            name: name.into(),
            local_maps_json: "[]".into(),
            remote_maps_json: "[]".into(),
            upstream_json: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn seed_instance(conn: &rusqlite::Connection, id: &str, set: Option<&str>) {
        conn.execute(
            "INSERT INTO environments (id, name, created_at, updated_at) VALUES ('env_1', 'A', 1, 1)",
            [],
        )
        .ok();
        conn.execute(
            "INSERT INTO instances (id, environment_id, profile_dir, status, created_at, updated_at, proxy_set_id)
             VALUES (?1, 'env_1', '/tmp/x', 'stopped', 1, 1, ?2)",
            params![id, set],
        )
        .unwrap();
    }

    /// CRUD 往返 + 列表稳定排序 + 不存在 → PROXY_SET_NOT_FOUND
    #[test]
    fn crud_roundtrip() {
        let pool = test_pool();
        let repo = ProxySetRepository::new(pool);
        let mut a = row("ps_b", "B");
        a.created_at = 2;
        let b = row("ps_a", "A");
        repo.upsert(&a).unwrap();
        repo.upsert(&b).unwrap();
        let list = repo.list().unwrap();
        assert_eq!(
            list.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["ps_a", "ps_b"],
            "按 created_at 稳定排序，与插入顺序无关"
        );
        assert!(repo.exists("ps_a").unwrap());
        assert!(!repo.exists("ps_zzz").unwrap());
        let got = repo.get("ps_a").unwrap();
        assert_eq!(got.name, "A");
        assert_eq!(got.local_maps_json, "[]", "DB 缺省值原样读回");
        assert!(got.upstream_json.is_none());
        // 整行替换：改名 + 写 JSON 列
        let mut updated = got.clone();
        updated.name = "A2".into();
        updated.local_maps_json = r#"[{"protocol":"http"}]"#.into();
        updated.upstream_json = Some(r#"{"enabled":true}"#.into());
        updated.updated_at = 99;
        repo.upsert(&updated).unwrap();
        let got = repo.get("ps_a").unwrap();
        assert_eq!(got.name, "A2");
        assert_eq!(got.local_maps_json, r#"[{"protocol":"http"}]"#, "JSON 列原样存取不解析");
        assert_eq!(got.upstream_json.as_deref(), Some(r#"{"enabled":true}"#));
        assert_eq!(got.updated_at, 99);
        assert_eq!(got.created_at, 1, "upsert 不动 created_at");
        assert!(repo.delete("ps_a").unwrap());
        assert!(!repo.delete("ps_a").unwrap(), "二次删除返回 false");
        let err = repo.get("ps_a").unwrap_err();
        assert_eq!(err.code(), "PROXY_SET_NOT_FOUND");
        assert_eq!(err.status(), 404);
    }

    /// 重名：预检 name_exists 排除自身；DB 唯一索引兜底并发窗口
    #[test]
    fn name_uniqueness_precheck_and_index_backstop() {
        let pool = test_pool();
        let repo = ProxySetRepository::new(pool);
        repo.upsert(&row("ps_1", "离线包")).unwrap();
        assert!(repo.name_exists("离线包", None).unwrap());
        assert!(!repo.name_exists("离线包", Some("ps_1")).unwrap(), "排除自身");
        assert!(!repo.name_exists("别的", None).unwrap());
        // 并发窗口兜底：直接 upsert 同名 → UNIQUE 冲突（Db 错误），可被 is_unique_violation 识别
        let err = repo.upsert(&row("ps_2", "离线包")).unwrap_err();
        assert!(is_unique_violation(&err), "{err:?}");
    }

    /// 实例引用：instance_ids_bound_to 列出绑定者；instance_binding 读单实例绑定
    #[test]
    fn instance_binding_queries() {
        let pool = test_pool();
        let repo = ProxySetRepository::new(pool.clone());
        repo.upsert(&row("ps_1", "S1")).unwrap();
        {
            let conn = pool.get().unwrap();
            seed_instance(&conn, "ins_x", Some("ps_1"));
            seed_instance(&conn, "ins_y", None);
            seed_instance(&conn, "ins_z", Some("ps_1"));
        }
        assert_eq!(repo.instance_ids_bound_to("ps_1").unwrap(), vec!["ins_x".to_string(), "ins_z".to_string()]);
        assert!(repo.instance_ids_bound_to("ps_none").unwrap().is_empty());
        assert_eq!(repo.instance_binding("ins_x").unwrap().as_deref(), Some("ps_1"));
        assert_eq!(repo.instance_binding("ins_y").unwrap(), None);
        let err = repo.instance_binding("ins_gone").unwrap_err();
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
    }
}
