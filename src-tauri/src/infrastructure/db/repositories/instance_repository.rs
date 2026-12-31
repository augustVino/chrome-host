use rusqlite::{params, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet};

use crate::domain::instance::{Instance, InstanceStatus, RuntimeUpdate};
use crate::error::AppError;

use crate::infrastructure::db::client::DbPool;

pub struct InstanceRepository {
    pool: DbPool,
}

impl InstanceRepository {
    pub fn new(pool: DbPool) -> Self {
        InstanceRepository { pool }
    }

    pub fn insert(&self, ins: &Instance) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO instances (id, environment_id, login_profile_id, profile_dir, pid, cdp_port, status, host_rules, browser_version, started_at, stopped_at, created_at, updated_at, name, proxy_port, color, proxy_set_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                ins.id,
                ins.environment_id,
                ins.login_profile_id,
                ins.profile_dir,
                ins.pid,
                ins.cdp_port,
                ins.status.as_str(),
                ins.host_rules,
                ins.browser_version,
                ins.started_at,
                ins.stopped_at,
                ins.created_at,
                ins.updated_at,
                ins.name,
                ins.proxy_port,
                ins.color,
                ins.proxy_set_id,
            ],
        )?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Instance, AppError> {
        let conn = self.pool.get()?;
        let result = conn.query_row(
            &format!("{} WHERE id = ?1", Self::SELECT),
            params![id],
            Self::map_row,
        );
        result.map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                AppError::not_found("INSTANCE_NOT_FOUND", format!("实例不存在: {id}"))
            }
            other => other.into(),
        })
    }

    pub fn list_by_env(&self, env_id: &str) -> Result<Vec<Instance>, AppError> {
        let conn = self.pool.get()?;
        let mut stmt =
            conn.prepare(&format!("{} WHERE environment_id = ?1 ORDER BY created_at ASC", Self::SELECT))?;
        let rows = stmt.query_map(params![env_id], Self::map_row)?;
        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }
        Ok(result)
    }

    pub fn list_all(&self) -> Result<Vec<Instance>, AppError> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(&format!("{} ORDER BY created_at ASC", Self::SELECT))?;
        let rows = stmt.query_map([], Self::map_row)?;
        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }
        Ok(result)
    }

    /// 动态更新运行时字段（仅写入提供的字段），同时刷新 updated_at。
    /// 全部使用匿名占位符，避免与 sqlite 参数索引机制混淆。
    pub fn update_runtime(&self, id: &str, patch: RuntimeUpdate) -> Result<(), AppError> {
        let mut sets: Vec<&'static str> = vec!["updated_at = ?"];
        let mut values: Vec<Box<dyn rusqlite::types::ToSql>> =
            vec![Box::new(chrono::Utc::now().timestamp_millis())];

        if let Some(pid) = patch.pid {
            sets.push("pid = ?");
            values.push(Box::new(pid as i64));
        }
        if let Some(status) = patch.status {
            sets.push("status = ?");
            values.push(Box::new(status.as_str().to_string()));
        }
        if let Some(ts) = patch.started_at {
            sets.push("started_at = ?");
            values.push(Box::new(ts));
        }
        if let Some(ts) = patch.stopped_at {
            sets.push("stopped_at = ?");
            values.push(Box::new(ts));
        }
        if let Some(v) = patch.browser_version {
            sets.push("browser_version = ?");
            values.push(Box::new(v));
        }
        if let Some(v) = patch.host_rules {
            sets.push("host_rules = ?");
            values.push(Box::new(v));
        }
        if let Some(v) = patch.proxy_port {
            sets.push("proxy_port = ?");
            values.push(Box::new(v as i64));
        }

        let sql = format!("UPDATE instances SET {} WHERE id = ?", sets.join(", "));
        values.push(Box::new(id.to_string()));

        let conn = self.pool.get()?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            values.iter().map(|v| v.as_ref()).collect();
        conn.execute(&sql, params_ref.as_slice())?;
        Ok(())
    }

    /// 持久化实例 CDP 端口（重分配自愈用）。未插入的 draft 行 UPDATE 匹配 0 行按
    /// no-op 处理（与 update_runtime 同语义）——create 路径的新端口由 `&mut draft` 带回。
    pub fn set_cdp_port(&self, id: &str, port: u16) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE instances SET cdp_port = ?1, updated_at = ?2 WHERE id = ?3",
            params![port as i64, chrono::Utc::now().timestamp_millis(), id],
        )?;
        Ok(())
    }

    /// 标记启动中并显式清空上一轮 pid。
    /// 专用方法的原因：update_runtime 的 RuntimeUpdate.Option 语义是"None = 不更新"，
    /// 无法表达"pid 置空"；而 start 必须清掉旧 pid，否则对账会看到
    /// "starting + 旧 pid 已死"误判为启动失败（状态闪"异常"的根因）。
    /// CAS：仅非存活态（非 starting/running）可进入 starting，返回是否抢到启动权——
    /// 用户 start 与 keepAlive 自动恢复并发时只有一方能 spawn
    pub fn mark_starting(&self, id: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET pid = NULL, status = 'starting', updated_at = ?1 \
             WHERE id = ?2 AND status NOT IN ('starting', 'running')",
            params![chrono::Utc::now().timestamp_millis(), id],
        )?;
        Ok(n > 0)
    }

    /// 启动超时兜底置 running 的 CAS：仅 starting 且 pid 未变 → running。
    /// reconciler 在 CDP 探活 await 期间用户 stop / 新 start 并发时，旧对账不得
    /// 把行写回 running（幽灵 running），也不得重复发 instance-started。
    pub fn mark_running_if_starting(
        &self,
        id: &str,
        pid: Option<u32>,
        started_at: i64,
    ) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let now = chrono::Utc::now().timestamp_millis();
        let n = conn.execute(
            "UPDATE instances SET status = 'running', started_at = ?1, updated_at = ?2 \
             WHERE id = ?3 AND status = 'starting' AND pid IS ?4",
            params![started_at, now, id, pid],
        )?;
        Ok(n > 0)
    }

    /// 启动失败置 error 的 CAS：仅 starting → error。启动流程的失败收尾与用户 stop /
    /// 退出 watcher 并发时，不覆盖它们抢先置的 stopped（用户显式停掉的实例不应显示异常）
    pub fn mark_error_if_starting(&self, id: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET status = 'error', updated_at = ?1 WHERE id = ?2 AND status = 'starting'",
            params![chrono::Utc::now().timestamp_millis(), id],
        )?;
        Ok(n > 0)
    }

    /// 停止置位 CAS：仅当行仍处存活态时置 stopped，返回是否本调用方
    /// 抢到置位权。停止有多条并发到达路径（stop 主路径 / 进程退出 watcher /
    /// reconciler 关窗），恰好一方成功——成功方持有 instance-stopped 事件与
    /// 身份层 promote 的唯一执行权，防双 promote 同一 Cookie 连升两代
    pub fn mark_stopped_if_alive(&self, id: &str, stopped_at: i64) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET status = 'stopped', stopped_at = ?1, updated_at = ?1 \
             WHERE id = ?2 AND status IN ('created', 'starting', 'running', 'stopping')",
            params![stopped_at, id],
        )?;
        Ok(n > 0)
    }

    /// 熔断置 error 的 CAS：仅当行仍处非存活态时置 error。keepAlive 熔断与
    /// 用户/其它路径 start 并发时，starting/running 不被硬覆盖成 error（UI 闪异常、
    /// 误导删除预检）；false = 已被抢先拉起，monitor 本轮放弃熔断置位
    pub fn mark_error_if_not_alive(&self, id: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET status = 'error', updated_at = ?1 \
             WHERE id = ?2 AND status NOT IN ('starting', 'running')",
            params![chrono::Utc::now().timestamp_millis(), id],
        )?;
        Ok(n > 0)
    }

    /// 读取实例级扩展选择列：`Ok(None)` = 未配置（NULL，沿用库默认启用的用户扩展），
    /// `Ok(Some(vec))` = 明确子集（`[]` = 不装任何用户扩展）。损坏 JSON 按未配置
    /// 降级并告警，避免脏数据阻断启动。实例不存在 → 404。
    pub fn extension_selection(&self, id: &str) -> Result<Option<Vec<String>>, AppError> {
        let conn = self.pool.get()?;
        let raw: Option<Option<String>> = conn
            .query_row(
                "SELECT extension_ids FROM instances WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let raw = raw.ok_or_else(|| {
            AppError::not_found("INSTANCE_NOT_FOUND", format!("实例不存在: {id}"))
        })?;
        match raw.as_deref() {
            None => Ok(None),
            Some(text) => match decode_extension_selection_json(text) {
                Ok(ids) => Ok(Some(ids)),
                Err(e) => {
                    tracing::warn!(
                        "[instances] 实例 {id} 的 extension_ids 非法 JSON，按未配置处理: {e}"
                    );
                    Ok(None)
                }
            },
        }
    }

    /// 写入实例级扩展选择列（None = 置 NULL 重置未配置；Some = 明确子集）。
    /// 专用方法的原因同 mark_starting：update_runtime 的 Option 语义是「不更新」，
    /// 无法表达「置 NULL」。实例不存在 → 404。
    pub fn set_extension_selection(
        &self,
        id: &str,
        selection: Option<&[String]>,
    ) -> Result<(), AppError> {
        let encoded = selection.map(encode_extension_selection_json);
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET extension_ids = ?1, updated_at = ?2 WHERE id = ?3",
            params![encoded, chrono::Utc::now().timestamp_millis(), id],
        )?;
        if n == 0 {
            return Err(AppError::not_found(
                "INSTANCE_NOT_FOUND",
                format!("实例不存在: {id}"),
            ));
        }
        Ok(())
    }

    /// 写入实例覆盖色列（None = 置 NULL 继承环境色；Some = g1..g8 覆盖）。
    /// 专用方法的原因同 set_extension_selection：update_runtime 的 Option 语义是「不更新」，
    /// 无法表达「置 NULL」。实例不存在 → 404。
    pub fn set_instance_color(&self, id: &str, color: Option<&str>) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET color = ?1, updated_at = ?2 WHERE id = ?3",
            params![color, chrono::Utc::now().timestamp_millis(), id],
        )?;
        if n == 0 {
            return Err(AppError::not_found(
                "INSTANCE_NOT_FOUND",
                format!("实例不存在: {id}"),
            ));
        }
        Ok(())
    }

    /// 写入绑定的代理套组 id（None = 置 NULL 解绑）。
    /// 专用方法的原因同 set_instance_color：update_runtime 的 Option 语义是「不更新」，
    /// 无法表达「置 NULL」。实例不存在 → 404
    pub fn set_proxy_set_id(&self, id: &str, set_id: Option<&str>) -> Result<(), AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET proxy_set_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![set_id, chrono::Utc::now().timestamp_millis(), id],
        )?;
        if n == 0 {
            return Err(AppError::not_found(
                "INSTANCE_NOT_FOUND",
                format!("实例不存在: {id}"),
            ));
        }
        Ok(())
    }

    /// 读取上一轮装入 Chrome 的扩展映射 `{registry_id: chrome_id}`。
    /// NULL / 损坏 JSON / 非对象一律按空对象处理（记录用途，不阻断启动）。实例不存在 → 404。
    pub fn installed_chrome_ids(&self, id: &str) -> Result<BTreeMap<String, String>, AppError> {
        let conn = self.pool.get()?;
        let raw: Option<Option<String>> = conn
            .query_row(
                "SELECT installed_chrome_ids FROM instances WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let raw = raw.ok_or_else(|| {
            AppError::not_found("INSTANCE_NOT_FOUND", format!("实例不存在: {id}"))
        })?;
        Ok(raw
            .as_deref()
            .map(decode_installed_chrome_ids_json)
            .unwrap_or_default())
    }

    /// 写回上一轮装入 Chrome 的扩展映射（序列化为 JSON 对象）。
    pub fn set_installed_chrome_ids(
        &self,
        id: &str,
        map: &BTreeMap<String, String>,
    ) -> Result<(), AppError> {
        let encoded = serde_json::to_string(map).map_err(|e| {
            AppError::internal(format!("installed_chrome_ids 序列化失败: {e}"))
        })?;
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE instances SET installed_chrome_ids = ?1, updated_at = ?2 WHERE id = ?3",
            params![encoded, chrono::Utc::now().timestamp_millis(), id],
        )?;
        if n == 0 {
            return Err(AppError::not_found(
                "INSTANCE_NOT_FOUND",
                format!("实例不存在: {id}"),
            ));
        }
        Ok(())
    }

    /// 扩展删除时清理各实例 `extension_ids` 中的该扩展引用（幂等）。
    /// 仅改写包含该 id 的行：保留子集顺序与配置态（`[]` 仍是 `[]`，不回落 NULL）；
    /// 损坏 JSON 跳过（不破坏原值）。返回实际更新行数。
    pub fn remove_extension_reference(&self, extension_id: &str) -> Result<usize, AppError> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, extension_ids FROM instances WHERE extension_ids IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        drop(stmt);
        let mut updated = 0usize;
        for (instance_id, raw) in candidates {
            match remove_id_from_selection_json(&raw, extension_id) {
                Ok(Some(next)) => {
                    conn.execute(
                        "UPDATE instances SET extension_ids = ?1, updated_at = ?2 WHERE id = ?3",
                        params![next, chrono::Utc::now().timestamp_millis(), instance_id],
                    )?;
                    updated += 1;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        "[instances] 实例 {instance_id} 的 extension_ids 非法 JSON，跳过扩展引用清理: {e}"
                    );
                }
            }
        }
        Ok(updated)
    }

    /// keepAlive 启动扫描：keepAlive 环境 + 处于 running/starting 的实例 id
    /// （应用重启后据此恢复监控；已停止/失败的实例不在列，不会被拉起）
    pub fn keep_alive_candidates(&self) -> Result<Vec<String>, AppError> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT i.id FROM instances i JOIN environments e ON i.environment_id = e.id
             WHERE e.keep_alive = 1 AND i.status IN ('running', 'starting')",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    /// 实例所属环境 id；实例不存在 → `Ok(None)`
    pub fn environment_id_of(&self, id: &str) -> Result<Option<String>, AppError> {
        let conn = self.pool.get()?;
        let env_id = conn
            .query_row(
                "SELECT environment_id FROM instances WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(env_id)
    }

    /// 条件删行：与 keepAlive 自动重启的 `mark_starting` CAS 互斥。
    /// delete 复查存活后、删行前的窗口内 monitor 可把 stopped 抢成 starting 并 spawn
    /// Chrome——无条件 DELETE 会把 starting 行删掉，进程 spawn 后 update_runtime 匹配
    /// 0 行、watcher get 失败 return，产生无主 Chrome（占 CDP/代理端口与 profile）。
    /// 仅当行仍处非存活态时删除；false = 已被并发 start 抢占，调用方必须响亮 409
    /// （两侧 CAS 在 SQLite 串行写下必有一方 0 行，不存在双双通过）
    pub fn delete_if_not_alive(&self, id: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "DELETE FROM instances WHERE id = ?1 AND status NOT IN ('starting', 'running')",
            params![id],
        )?;
        Ok(n > 0)
    }

    /// 按 env 条件删行：返回实际删除行数，供 environment_service::delete
    /// 与预检列表长度比对。无条件按 env 删会把窗口内被 keepAlive 拉起（starting）或并发
    /// create 的新行一并删掉——注释声称的 FK 防线（envs.delete 被instances 行挡住）会被
    /// 本删除自身绕过，只能靠行数比对响亮失败
    pub fn delete_by_env_if_not_alive(&self, env_id: &str) -> Result<usize, AppError> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "DELETE FROM instances WHERE environment_id = ?1 \
             AND status NOT IN ('starting', 'running')",
            params![env_id],
        )?;
        Ok(n)
    }

    /// 所有已登记实例占用的 CDP 端口（含已停止实例——端口保留）
    pub fn used_ports(&self) -> Result<BTreeSet<u16>, AppError> {
        let conn = self.pool.get()?;
        Self::collect_ports(conn, "SELECT cdp_port FROM instances WHERE cdp_port IS NOT NULL")
    }

    /// 所有已登记实例占用的代理端口（与 used_ports 同构：含已停止实例，重启复用）
    pub fn used_proxy_ports(&self) -> Result<BTreeSet<u16>, AppError> {
        let conn = self.pool.get()?;
        Self::collect_ports(
            conn,
            "SELECT proxy_port FROM instances WHERE proxy_port IS NOT NULL",
        )
    }

    fn collect_ports(
        conn: r2d2::PooledConnection<r2d2_sqlite::SqliteConnectionManager>,
        sql: &str,
    ) -> Result<BTreeSet<u16>, AppError> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |row: &rusqlite::Row| row.get::<_, i64>(0))?;
        let mut ports = BTreeSet::new();
        for row in rows {
            ports.insert(row? as u16);
        }
        Ok(ports)
    }

    pub fn count_running_by_env(&self, env_id: &str) -> Result<i64, AppError> {
        let conn = self.pool.get()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM instances WHERE environment_id = ?1 AND status IN ('running', 'starting')",
            params![env_id],
            |row: &rusqlite::Row| row.get(0),
        )?;
        Ok(count)
    }

    const SELECT: &'static str =
        "SELECT id, environment_id, login_profile_id, profile_dir, pid, cdp_port, status, host_rules, browser_version, started_at, stopped_at, created_at, updated_at, name, proxy_port, color, proxy_set_id
         FROM instances";

    fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Instance> {
        let pid: Option<i64> = row.get(4)?;
        let cdp_port: Option<i64> = row.get(5)?;
        let proxy_port: Option<i64> = row.get(14)?;
        Ok(Instance {
            id: row.get(0)?,
            name: row.get(13)?,
            environment_id: row.get(1)?,
            login_profile_id: row.get(2)?,
            profile_dir: row.get(3)?,
            pid: pid.map(|p| p as u32),
            cdp_port: cdp_port.map(|p| p as u16),
            proxy_port: proxy_port.map(|p| p as u16),
            color: row.get(15)?,
            proxy_set_id: row.get(16)?,
            status: InstanceStatus::from_db(&row.get::<_, String>(6)?),
            host_rules: row.get(7)?,
            browser_version: row.get(8)?,
            started_at: row.get(9)?,
            stopped_at: row.get(10)?,
            created_at: row.get(11)?,
            updated_at: row.get(12)?,
        })
    }

    /// 同环境内 name 是否已被占用（创建前冲突预检；并发窗口由 DB 唯一索引兜底）
    pub fn name_exists(&self, env_id: &str, name: &str) -> Result<bool, AppError> {
        let conn = self.pool.get()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM instances WHERE environment_id = ?1 AND name = ?2",
            params![env_id, name],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }
}

/// extension_ids 列解析（纯函数，单测覆盖）：仅接受 JSON 字符串数组。
pub(crate) fn decode_extension_selection_json(raw: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("JSON 解析失败: {e}"))?;
    let arr = value
        .as_array()
        .ok_or_else(|| "extension_ids 不是 JSON 数组".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| "extension_ids 数组元素不是字符串".to_string())?;
        out.push(s.to_string());
    }
    Ok(out)
}

/// extension_ids 列序列化（纯函数）：固定输出 JSON 数组字符串。
pub(crate) fn encode_extension_selection_json(ids: &[String]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string())
}

/// installed_chrome_ids 列解析（纯函数）：容忍缺省/损坏/非对象/非字符串值，
/// 一律按可解析部分或空对象处理——它只是记录用途，不能阻断启动。
pub(crate) fn decode_installed_chrome_ids_json(raw: &str) -> BTreeMap<String, String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        tracing::warn!("[instances] installed_chrome_ids 非法 JSON，按空映射处理");
        return BTreeMap::new();
    };
    let Some(obj) = value.as_object() else {
        tracing::warn!("[instances] installed_chrome_ids 不是 JSON 对象，按空映射处理");
        return BTreeMap::new();
    };
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            map.insert(k.clone(), s.to_string());
        }
    }
    map
}

/// 从 extension_ids 原始 JSON 中移除一个 id（纯函数，幂等）。
/// 返回 `Ok(Some(new_json))` = 有变更需写回；`Ok(None)` = 不包含该 id / 无需变更；
/// `Err` = 原值损坏（调用方跳过，不破坏存量数据）。
pub(crate) fn remove_id_from_selection_json(
    raw: &str,
    extension_id: &str,
) -> Result<Option<String>, String> {
    let ids = decode_extension_selection_json(raw)?;
    if !ids.iter().any(|id| id == extension_id) {
        return Ok(None);
    }
    let filtered: Vec<String> = ids
        .into_iter()
        .filter(|id| id != extension_id)
        .collect();
    Ok(Some(encode_extension_selection_json(&filtered)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::environment::Environment;
    use crate::infrastructure::db::client;
    use crate::infrastructure::db::schema;
    use crate::infrastructure::db::repositories::environment_repository::EnvironmentRepository;

    fn setup() -> (DbPool, EnvironmentRepository, InstanceRepository) {
        let dir = std::env::temp_dir().join(format!("cem-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = client::init_pool(&dir.join("test.db")).unwrap();
        schema::init_schema(&pool).unwrap();
        let envs = EnvironmentRepository::new(pool.clone());
        let instances = InstanceRepository::new(pool.clone());
        (pool, envs, instances)
    }

    fn sample_instance(env_id: &str, id: &str, port: u16) -> Instance {
        Instance {
            id: id.to_string(),
            name: None,
            environment_id: env_id.to_string(),
            login_profile_id: None,
            profile_dir: format!("/tmp/instances/{id}"),
            pid: None,
            cdp_port: Some(port),
            status: InstanceStatus::Starting,
            host_rules: None,
            browser_version: None,
            started_at: None,
            stopped_at: None,
            created_at: 100,
            updated_at: 100,
            proxy_port: None,
            color: None,
            proxy_set_id: None,
        }
    }

    /// delete_if_not_alive：非存活态可删；starting/running 被 CAS 拒绝且行保留
    /// （与 keepAlive mark_starting 互斥，删不掉必须让调用方响亮 409）
    #[test]
    fn delete_if_not_alive_rejects_alive_rows() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        let mut a = sample_instance("env_a", "ins_1", 9222);
        a.status = InstanceStatus::Stopped;
        instances.insert(&a).unwrap();
        assert!(instances.delete_if_not_alive("ins_1").unwrap());
        assert!(instances.get("ins_1").is_err(), "stopped 行应被删除");

        // starting 行（monitor 抢先 mark_starting 成功的形态）：条件删行必须拒绝
        let mut b = sample_instance("env_a", "ins_2", 9223);
        b.status = InstanceStatus::Starting;
        instances.insert(&b).unwrap();
        assert!(!instances.delete_if_not_alive("ins_2").unwrap());
        assert!(instances.get("ins_2").is_ok(), "starting 行必须保留（无主进程防线）");

        let mut c = sample_instance("env_a", "ins_3", 9224);
        c.status = InstanceStatus::Running;
        instances.insert(&c).unwrap();
        assert!(!instances.delete_if_not_alive("ins_3").unwrap());
    }

    /// delete_by_env_if_not_alive：只删非存活行并返回实际删除数，供与预检列表长度比对
    #[test]
    fn delete_by_env_if_not_alive_skips_alive_rows() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        let mut stopped = sample_instance("env_a", "ins_1", 9222);
        stopped.status = InstanceStatus::Stopped;
        instances.insert(&stopped).unwrap();
        let mut starting = sample_instance("env_a", "ins_2", 9223);
        starting.status = InstanceStatus::Starting;
        instances.insert(&starting).unwrap();
        assert_eq!(instances.delete_by_env_if_not_alive("env_a").unwrap(), 1);
        assert!(instances.get("ins_1").is_err(), "stopped 行已删");
        assert!(instances.get("ins_2").is_ok(), "starting 行不被静默删（409 响亮失败的前提）");
    }

    /// proxy_port 与 cdp_port 同构：insert 往返、update_runtime 可改、used_proxy_ports
    /// 含已停止实例（重启复用端口的前提）
    #[test]
    fn proxy_port_roundtrip_and_used_set() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        let mut a = sample_instance("env_a", "ins_1", 9222);
        a.proxy_port = Some(18222);
        instances.insert(&a).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().proxy_port, Some(18222));

        let mut stopped = sample_instance("env_a", "ins_2", 9223);
        stopped.proxy_port = Some(18223);
        stopped.status = InstanceStatus::Stopped;
        instances.insert(&stopped).unwrap();
        instances
            .update_runtime("ins_1", RuntimeUpdate { proxy_port: Some(18299), ..Default::default() })
            .unwrap();
        assert_eq!(instances.get("ins_1").unwrap().proxy_port, Some(18299), "update_runtime 可改代理端口");

        let used = instances.used_proxy_ports().unwrap();
        assert_eq!(used.into_iter().collect::<Vec<_>>(), vec![18223, 18299], "含已停止实例，升序");
        assert!(instances.used_ports().unwrap().contains(&9222), "CDP 端口集合不受影响");
    }

    /// proxy_set_id：insert 带绑定往返、set_proxy_set_id 的 None 必须能置 NULL（不能复用
    /// update_runtime 的「None = 不更新」语义）、实例不存在 → 404
    #[test]
    fn proxy_set_id_roundtrip_and_clear() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        let mut a = sample_instance("env_a", "ins_1", 9222);
        a.proxy_set_id = Some("ps_1".into());
        instances.insert(&a).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().proxy_set_id.as_deref(), Some("ps_1"), "insert 带绑定往返");

        instances.set_proxy_set_id("ins_1", Some("ps_2")).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().proxy_set_id.as_deref(), Some("ps_2"));
        instances.set_proxy_set_id("ins_1", None).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().proxy_set_id, None, "None 置 NULL 解绑");
        assert_eq!(instances.list_by_env("env_a").unwrap()[0].proxy_set_id, None, "list 路径同样读到 NULL");
        let err = instances.set_proxy_set_id("ins_gone", None).unwrap_err();
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
        assert_eq!(err.status(), 404);
    }

    /// insert 必须写入 updated_at 而非误用 created_at：两者不同时读回应保留输入值
    #[test]
    fn insert_persists_distinct_updated_at() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        let mut ins = sample_instance("env_a", "ins_ts", 9222);
        ins.created_at = 111;
        ins.updated_at = 222;
        instances.insert(&ins).unwrap();
        let got = instances.get("ins_ts").unwrap();
        assert_eq!(got.created_at, 111);
        assert_eq!(got.updated_at, 222, "updated_at 不得被 created_at 覆盖");
    }

    /// set_cdp_port：已存在行落库；不存在行 no-op（create 草稿路径兼容）
    #[test]
    fn set_cdp_port_persists_and_is_noop_for_missing_row() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        instances.insert(&sample_instance("env_a", "ins_p", 9222)).unwrap();
        instances.set_cdp_port("ins_p", 9333).unwrap();
        assert_eq!(instances.get("ins_p").unwrap().cdp_port, Some(9333));
        instances.set_cdp_port("ins_missing", 9444).unwrap();
    }

    #[test]
    fn insert_update_runtime_roundtrip() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        instances.insert(&sample_instance("env_a", "ins_1", 9222)).unwrap();

        // 模拟启动成功
        instances
            .update_runtime(
                "ins_1",
                RuntimeUpdate {
                    pid: Some(4321),
                    status: Some(InstanceStatus::Running),
                    started_at: Some(200),
                    browser_version: Some("131.0.6778.204".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let got = instances.get("ins_1").unwrap();
        assert_eq!(got.status, InstanceStatus::Running);
        assert_eq!(got.pid, Some(4321));
        assert_eq!(got.browser_version.as_deref(), Some("131.0.6778.204"));
    }

    #[test]
    fn used_ports_includes_stopped_and_counts_running() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();

        instances.insert(&sample_instance("env_a", "ins_1", 9222)).unwrap();
        let mut stopped = sample_instance("env_a", "ins_2", 9223);
        stopped.status = InstanceStatus::Stopped;
        instances.insert(&stopped).unwrap();

        let ports = instances.used_ports().unwrap();
        assert!(ports.contains(&9222) && ports.contains(&9223), "已停止实例端口仍保留");

        instances
            .update_runtime("ins_1", RuntimeUpdate { status: Some(InstanceStatus::Running), ..Default::default() })
            .unwrap();
        assert_eq!(instances.count_running_by_env("env_a").unwrap(), 1);
    }

    /// name 唯一约束的仓储层验证：先查后插的预检（name_exists）与
    /// DB 唯一索引兜底（同环境同名 insert 报错）双路径部到位。
    #[test]
    fn name_roundtrip_uniqueness_and_precheck() {
        let (_pool, envs, instances) = setup();
        envs.insert(&Environment {
            id: "env_a".into(),
            name: "A".into(),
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
        })
        .unwrap();
        envs.insert(&Environment {
            id: "env_b".into(),
            name: "B".into(),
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
        })
        .unwrap();

        // 写入与回读：Some/None 均往返
        let mut named = sample_instance("env_a", "ins_1", 9222);
        named.name = Some("task-1".into());
        instances.insert(&named).unwrap();
        instances.insert(&sample_instance("env_a", "ins_2", 9223)).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().name.as_deref(), Some("task-1"));
        assert_eq!(instances.get("ins_2").unwrap().name, None);

        // 预检：同环境已占用 / 未占用；跨环境同名不占用（唯一性是环境级的）
        assert!(instances.name_exists("env_a", "task-1").unwrap());
        assert!(!instances.name_exists("env_a", "task-2").unwrap());
        assert!(!instances.name_exists("env_b", "task-1").unwrap());

        // 兜底：同环境同名 insert 被唯一索引拒绝（以 Sqlite 唯一约束错误形态上抛，
        // 409 语义映射在 service 层）；两个 NULL name 共存合法已由 ins_2 覆盖
        let mut dup = sample_instance("env_a", "ins_3", 9224);
        dup.name = Some("task-1".into());
        let err = instances.insert(&dup).unwrap_err();
        assert!(
            matches!(&err, AppError::Db(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::ConstraintViolation),
            "唯一约束错误原样上抛供 service 映射 409: {err:?}"
        );
    }

    fn insert_env(envs: &EnvironmentRepository, id: &str) {
        envs.insert(&Environment {
            id: id.into(),
            name: id.into(),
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
        })
        .unwrap();
    }

    /// extension_ids 列：默认 NULL（未配置），None/Some([])/Some(list) 往返；
    /// 损坏 JSON / 非数组 / 非字符串元素按未配置降级；实例不存在 → 404。
    #[test]
    fn extension_selection_roundtrip_and_corrupt_fallback() {
        let (pool, envs, instances) = setup();
        insert_env(&envs, "env_a");
        instances.insert(&sample_instance("env_a", "ins_1", 9222)).unwrap();

        assert_eq!(instances.extension_selection("ins_1").unwrap(), None, "新实例默认未配置");

        let ids = vec!["ext_a".to_string(), "ext_b".to_string()];
        instances
            .set_extension_selection("ins_1", Some(&ids))
            .unwrap();
        assert_eq!(instances.extension_selection("ins_1").unwrap(), Some(ids.clone()));

        instances.set_extension_selection("ins_1", Some(&[])).unwrap();
        assert_eq!(
            instances.extension_selection("ins_1").unwrap(),
            Some(vec![]),
            "[] 是明确不装（不能回落 NULL）"
        );

        instances.set_extension_selection("ins_1", None).unwrap();
        assert_eq!(instances.extension_selection("ins_1").unwrap(), None, "重置置 NULL");

        // 损坏数据：直接改裸列值模拟脏库
        let conn = pool.get().unwrap();
        for bad in ["not-json", "{}", "[1,2]", "\"ext_a\""] {
            conn.execute(
                "UPDATE instances SET extension_ids = ?1 WHERE id = 'ins_1'",
                params![bad],
            )
            .unwrap();
            assert_eq!(
                instances.extension_selection("ins_1").unwrap(),
                None,
                "损坏值 {bad} 按未配置降级"
            );
        }
        drop(conn);

        let err = instances.set_extension_selection("ins_missing", None).unwrap_err();
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
        let err = instances.extension_selection("ins_missing").unwrap_err();
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
    }

    /// color 列：默认 NULL（继承环境色）；insert 写入可往返；set_instance_color 支持
    /// Some 覆盖 / None 置空；实例不存在 → 404。
    #[test]
    fn color_roundtrip_and_set_instance_color() {
        let (_pool, envs, instances) = setup();
        insert_env(&envs, "env_a");
        let mut ins = sample_instance("env_a", "ins_1", 9222);
        ins.color = Some("g5".into());
        instances.insert(&ins).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().color.as_deref(), Some("g5"));

        instances.set_instance_color("ins_1", None).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().color, None, "None 置空回继承");
        instances.set_instance_color("ins_1", Some("g2")).unwrap();
        assert_eq!(instances.get("ins_1").unwrap().color.as_deref(), Some("g2"));

        let err = instances.set_instance_color("ins_missing", None).unwrap_err();
        assert_eq!(err.status(), 404);
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
    }

    /// installed_chrome_ids 列：NULL/损坏/非对象/非字符串元素一律按空映射/可解析部分；
    /// 映射写入往返；实例不存在 → 404。
    #[test]
    fn installed_chrome_ids_roundtrip_and_corrupt_fallback() {
        let (pool, envs, instances) = setup();
        insert_env(&envs, "env_a");
        instances.insert(&sample_instance("env_a", "ins_1", 9222)).unwrap();

        assert!(instances.installed_chrome_ids("ins_1").unwrap().is_empty(), "默认 NULL = 空");

        let mut map = BTreeMap::new();
        map.insert("ext_a".to_string(), "chrome-aaa".to_string());
        map.insert("ext_b".to_string(), "chrome-bbb".to_string());
        instances.set_installed_chrome_ids("ins_1", &map).unwrap();
        assert_eq!(instances.installed_chrome_ids("ins_1").unwrap(), map);

        let conn = pool.get().unwrap();
        for bad in ["not-json", "[]", "\"x\"", "42"] {
            conn.execute(
                "UPDATE instances SET installed_chrome_ids = ?1 WHERE id = 'ins_1'",
                params![bad],
            )
            .unwrap();
            assert!(
                instances.installed_chrome_ids("ins_1").unwrap().is_empty(),
                "损坏/非对象值 {bad} 按空映射处理"
            );
        }
        conn.execute(
            "UPDATE instances SET installed_chrome_ids = '{\"ext_a\":\"chrome-aaa\",\"ext_b\":7}' WHERE id = 'ins_1'",
            [],
        )
        .unwrap();
        drop(conn);
        let partial = instances.installed_chrome_ids("ins_1").unwrap();
        assert_eq!(partial.len(), 1);
        assert_eq!(partial.get("ext_a").map(String::as_str), Some("chrome-aaa"));

        let err = instances.set_installed_chrome_ids("ins_missing", &map).unwrap_err();
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
        let err = instances.installed_chrome_ids("ins_missing").unwrap_err();
        assert_eq!(err.code(), "INSTANCE_NOT_FOUND");
    }

    /// extension_ids 纯函数解析/序列化/移除引用：合法往返、损坏报错、移除保序且幂等。
    #[test]
    fn extension_selection_pure_helpers() {
        assert_eq!(decode_extension_selection_json("[]").unwrap(), Vec::<String>::new());
        assert_eq!(
            decode_extension_selection_json("[\"a\",\"b\"]").unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(decode_extension_selection_json("{}").unwrap_err().contains("不是 JSON 数组"));
        assert!(decode_extension_selection_json("[1]").unwrap_err().contains("不是字符串"));
        assert!(decode_extension_selection_json("oops").is_err());

        let ids = vec!["a".to_string(), "b".to_string()];
        let encoded = encode_extension_selection_json(&ids);
        assert_eq!(encoded, "[\"a\",\"b\"]");

        // 移除引用：保留其它 id 顺序；不包含 → None；空数组不误报；损坏值返回 Err
        assert_eq!(
            remove_id_from_selection_json("[\"a\",\"b\",\"c\"]", "b").unwrap(),
            Some("[\"a\",\"c\"]".to_string())
        );
        assert_eq!(
            remove_id_from_selection_json("[\"a\",\"b\",\"a\"]", "a").unwrap(),
            Some("[\"b\"]".to_string())
        );
        assert_eq!(remove_id_from_selection_json("[\"a\"]", "b").unwrap(), None);
        assert_eq!(remove_id_from_selection_json("[]", "a").unwrap(), None);
        assert!(remove_id_from_selection_json("bad", "a").is_err());
    }
}
