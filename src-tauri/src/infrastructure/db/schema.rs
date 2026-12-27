//! Schema 初始化：直接创建最终形态的表结构（全新产品，无增量迁移历史）。
//! CREATE IF NOT EXISTS 幂等；已有库（表结构一致）不受影响。
//! 旧构建遗留列（environments.host / auto_start）由 drop_legacy_columns 在启动时幂等清理。

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::params;

use crate::error::AppError;

use super::client::DbPool;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS environments (
    id                TEXT PRIMARY KEY,
    name              TEXT NOT NULL,
    hosts_source_type TEXT NOT NULL DEFAULT 'remote',
    hosts_local_text  TEXT,
    hosts_source_url  TEXT,
    icon              TEXT,
    startup_args      TEXT,
    keep_alive        INTEGER NOT NULL DEFAULT 0,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    session_capture   TEXT NOT NULL DEFAULT 'first-login',
    color             TEXT
);

CREATE TABLE IF NOT EXISTS login_profiles (
    id                TEXT PRIMARY KEY,
    environment_id    TEXT NOT NULL REFERENCES environments(id),
    name              TEXT NOT NULL,
    profile_dir       TEXT NOT NULL,
    snapshot_version  INTEGER NOT NULL DEFAULT 0,
    status            TEXT NOT NULL DEFAULT 'not_configured',
    last_captured_at  INTEGER,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_login_profiles_env ON login_profiles(environment_id);

CREATE TABLE IF NOT EXISTS instances (
    id               TEXT PRIMARY KEY,
    environment_id   TEXT NOT NULL REFERENCES environments(id),
    login_profile_id TEXT REFERENCES login_profiles(id),
    profile_dir      TEXT NOT NULL,
    pid              INTEGER,
    cdp_port         INTEGER,
    status           TEXT NOT NULL DEFAULT 'created',
    host_rules       TEXT,
    browser_version  TEXT,
    started_at       INTEGER,
    stopped_at       INTEGER,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    name             TEXT,
    proxy_port       INTEGER,
    extension_ids    TEXT,
    installed_chrome_ids TEXT,
    color            TEXT,
    proxy_set_id     TEXT
);

-- 注意：instances 的同环境 name 唯一索引（partial，NULL 不参与）不在本 batch 内
-- 创建——旧库执行到此处时 name 列尚不存在（列由 ensure_instances_name_column
-- ALTER 追加），索引统一在该函数内建，新旧库路径收敛。proxy_port 同理由
-- ensure_instances_proxy_port 追加，固定在末尾以保持新旧库列序一致。

CREATE INDEX IF NOT EXISTS idx_instances_env ON instances(environment_id);
CREATE INDEX IF NOT EXISTS idx_instances_status ON instances(status);

CREATE TABLE IF NOT EXISTS app_settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

-- Extension 一级资源（Direct Mode：source_path 只存引用，不复制源码）
CREATE TABLE IF NOT EXISTS extensions (
    id               TEXT PRIMARY KEY,
    name             TEXT NOT NULL,
    description      TEXT,
    version          TEXT,
    manifest_version INTEGER,
    type             TEXT NOT NULL,
    source_path      TEXT NOT NULL,
    enabled          INTEGER NOT NULL DEFAULT 1,
    status           TEXT NOT NULL,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);

-- Extension 运行时配置（per-env 覆盖全局默认；env_id='' 为全局行。
-- 不建 FK：全局行 env_id 非真实环境；环境删除由 EnvironmentService 编排清理）
CREATE TABLE IF NOT EXISTS extension_configs (
    env_id       TEXT NOT NULL,
    extension_id TEXT NOT NULL,
    config_json  TEXT NOT NULL,
    updated_at   INTEGER NOT NULL,
    PRIMARY KEY (env_id, extension_id)
);

CREATE TABLE IF NOT EXISTS app_events (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    ts             INTEGER NOT NULL,
    level          TEXT NOT NULL,
    event          TEXT NOT NULL,
    environment_id TEXT,
    target_id      TEXT,
    message        TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_app_events_env ON app_events(environment_id, ts DESC);

-- 代理套组（本地目录映射 / 远程 URL 改写 / 套组级上游）。JSON 列在仓储边界原样存
-- 规范化后的字符串（解析/校验在 domain::proxy_rules，落库前已完成）。
-- 不建外键：实例经 instances.proxy_set_id 引用，删除保护在服务层（被引用 → 409），
-- 与 extension_ids / host_rules 同风格
CREATE TABLE IF NOT EXISTS proxy_sets (
    id               TEXT PRIMARY KEY,
    name             TEXT NOT NULL,
    local_maps_json  TEXT NOT NULL DEFAULT '[]',
    remote_maps_json TEXT NOT NULL DEFAULT '[]',
    upstream_json    TEXT,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
"#;

/// 建库（幂等）。已有库表结构一致时为 no-op；历史遗留列随后清理。
pub fn init_schema(pool: &DbPool) -> Result<(), AppError> {
    let conn: PooledConnection<_> = pool.get()?;
    conn.execute_batch(SCHEMA)?;
    drop_legacy_columns(&conn)?;
    drop_login_profile_cdp_port(&conn)?;
    ensure_session_capture_column(&conn)?;
    ensure_environments_hosts_source(&conn)?;
    ensure_environment_color_column(&conn)?;
    ensure_instances_name(&conn)?;
    ensure_instances_proxy_port(&conn)?;
    ensure_instances_extension_columns(&conn)?;
    ensure_instances_color_column(&conn)?;
    ensure_instances_proxy_set_column(&conn)?;
    ensure_proxy_sets_name_index(&conn);
    ensure_extensions_source_path_unique(&conn);
    Ok(())
}

/// 迁移：extensions.source_path 去重 + 唯一索引（服务层查重是主防线，索引是防御层）。
///
/// 历史上 register 不查重，存量库可能存在：
/// - (a) 用户对内置目录也 register 过 → user 行与 system 行同路径，双重加载；
/// - (b) 同一用户目录多次 register → 多条 user 行。
/// 步骤：① 删与 system 行同路径的 user 行（system 行才是正本，确定性清理；
/// 其 extension_configs 一并清理）；② 同 type 同路径保留 created_at 最早一条
/// （= list 顺序的首条，用户在 GUI 看到的第一条）；③ 建唯一索引。
/// 幂等：无重复时两步 DELETE 为 no-op；索引 IF NOT EXISTS。
/// **不传播错误**：索引创建失败（极端情况下仍有无法自动去重的重复）只 warn，
/// 不阻断启动——下次启动会重试（IF NOT EXISTS 本身幂等）。
fn ensure_extensions_source_path_unique(conn: &PooledConnection<SqliteConnectionManager>) {
    if let Err(e) = dedupe_extensions_source_path(conn) {
        tracing::warn!("[schema] extensions.source_path 去重迁移执行失败（跳过，不阻断启动）: {e}");
    }
    // ③ 唯一索引（防御层）：失败只 warn，不传播
    if let Err(e) = conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_extensions_source_path ON extensions(source_path)",
        [],
    ) {
        tracing::warn!(
            "[schema] extensions.source_path 唯一索引创建失败（存在无法自动去重的重复行，可用 chrome-host extension remove <id> 手动去重）: {e}"
        );
    }
}

/// 去重步骤 ①②（返回删除行数）。任一步失败即返回 Err——此时不做部分清理的留痕，
/// 下次启动重试（两步均幂等）
fn dedupe_extensions_source_path(
    conn: &PooledConnection<SqliteConnectionManager>,
) -> rusqlite::Result<(usize, usize)> {
    // ① user 行指向内置目录 = 误操作残留；system 行恒存在且 enabled
    let a = conn.execute(
        "DELETE FROM extensions WHERE type = 'user'\n         AND source_path IN (SELECT source_path FROM extensions WHERE type = 'system')",
        [],
    )?;
    // ② 同 type 同路径保留 created_at 最早一条（并列按 id 稳定排序，确保只留一条——
    //    毫秒级碰撞时 MIN(created_at) 会保留多条，导致 ③ 的唯一索引失败）
    let b = conn.execute(
        "DELETE FROM extensions WHERE id NOT IN (\n             SELECT id FROM extensions x\n             WHERE x.id = (\n                 SELECT id FROM extensions y\n                 WHERE y.type = x.type AND y.source_path = x.source_path\n                 ORDER BY created_at ASC, id ASC LIMIT 1\n             )\n         )",
        [],
    )?;
    if a + b > 0 {
        tracing::info!(
            "[schema] extensions.source_path 去重迁移：删除 {} 条指向内置目录的 user 行、{} 条同路径重复行",
            a,
            b
        );
        // 被删行的运行时配置随手清理（config 面当前不可达，严谨起见不留孤儿）
        conn.execute(
            "DELETE FROM extension_configs WHERE extension_id NOT IN (SELECT id FROM extensions)",
            [],
        )?;
    }
    Ok((a, b))
}

/// 迁移：删除 environments 表的历史遗留列（起始页已上收至全局设置 default_start_url）。
/// - `host`：环境专属起始页（v1 表单字段），功能由 Settings.defaultStartUrl 取代
/// - `auto_start`：旧构建遗留死列，现行代码零引用
/// 幂等：pragma_table_info 检查存在才 DROP（SQLite ≥3.35，rusqlite bundled 满足）；
/// 注意不支持降级——迁移后的库不能被旧版本二进制打开（INSERT 引用已删列会报错）。
fn drop_legacy_columns(conn: &PooledConnection<SqliteConnectionManager>) -> Result<(), AppError> {
    for column in ["host", "auto_start"] {
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('environments') WHERE name = ?1",
            params![column],
            |row| row.get(0),
        )?;
        if exists > 0 {
            conn.execute(&format!("ALTER TABLE environments DROP COLUMN {column}"), [])?;
            tracing::info!("[schema] 已删除 environments.{column} 列（历史遗留迁移）");
        }
    }
    Ok(())
}

/// 迁移：为旧库的 instances 补 proxy_set_id 列（绑定的代理套组 id；NULL = 未绑定）。
/// 与 ensure_instances_color_column 同款 pragma 检查 + 幂等；列固定追加在末尾
/// （color 之后），保证新库（CREATE 内联）与旧库（ALTER 追加）列序一致。
/// 存量行 NULL = 未绑定套组，启动链路按「无套组」处理，无需回填
fn ensure_instances_proxy_set_column(
    conn: &PooledConnection<SqliteConnectionManager>,
) -> Result<(), AppError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('instances') WHERE name = 'proxy_set_id'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute("ALTER TABLE instances ADD COLUMN proxy_set_id TEXT", [])?;
        tracing::info!("[schema] 已为 instances 增加 proxy_set_id 列（可空，NULL=未绑定代理套组）");
    }
    Ok(())
}

/// 代理套组名唯一索引。不在 SCHEMA batch 内创建、而是在独立 ensure 函数里建：
/// 与 instances 的 name 唯一索引同一考量——索引创建失败（存量库已有重名）不应
/// 阻断启动，只 warn；服务层保存前的查重是主防线，索引是并发兜底
fn ensure_proxy_sets_name_index(conn: &PooledConnection<SqliteConnectionManager>) {
    if let Err(e) = conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_proxy_sets_name ON proxy_sets(name)",
        [],
    ) {
        tracing::warn!("[schema] proxy_sets.name 唯一索引创建失败（存在重名套组，请在代理套组页合并）: {e}");
    }
}

/// 迁移：删除 login_profiles.cdp_port（0.3.0 移除登录浏览器 launch 子系统后，
/// 端口凭证不再存在）。与 drop_legacy_columns 同款 pragma 检查 + 幂等。
fn drop_login_profile_cdp_port(conn: &PooledConnection<SqliteConnectionManager>) -> Result<(), AppError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('login_profiles') WHERE name = 'cdp_port'",
        [],
        |row| row.get(0),
    )?;
    if exists > 0 {
        conn.execute("ALTER TABLE login_profiles DROP COLUMN cdp_port", [])?;
        tracing::info!("[schema] 已删除 login_profiles.cdp_port 列（launch 子系统移除迁移）");
    }
    Ok(())
}

/// 迁移：为旧库的 instances 补 name 列（实例可选名，同环境唯一）。
/// 与 ensure_session_capture_column 同款 pragma 检查 + 幂等；列固定加在末尾，
/// 保证新库（CREATE 内联）与旧库（ALTER 追加）的列序一致。
/// 唯一索引随列远迁在本函数内统一创建（不在 SCHEMA batch 内，原因见
/// instances 表旁注释）：partial unique index，NULL name 不参与约束。
fn ensure_instances_name(conn: &PooledConnection<SqliteConnectionManager>) -> Result<(), AppError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('instances') WHERE name = 'name'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute("ALTER TABLE instances ADD COLUMN name TEXT", [])?;
        tracing::info!("[schema] 已为 instances 增加 name 列（可空，同环境唯一）");
    }
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_instances_env_name \
         ON instances(environment_id, name) WHERE name IS NOT NULL",
    )?;
    Ok(())
}

/// 迁移：为旧库的 instances 补 proxy_port 列（实例本地代理端口，hosts 注入通道）。
/// 与 ensure_instances_name 同款 pragma 检查 + 幂等；列固定加在末尾（name 之后），
/// 保证新库（CREATE 内联）与旧库（ALTER 追加）的列序一致——map_row 按下标读列。
/// 存量行 NULL = 该实例从未在代理模式下启动，start 时视为「无端口」重新分配
/// 的语义由 InstanceService 负责（本层只补列）。
fn ensure_instances_proxy_port(
    conn: &PooledConnection<SqliteConnectionManager>,
) -> Result<(), AppError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('instances') WHERE name = 'proxy_port'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute("ALTER TABLE instances ADD COLUMN proxy_port INTEGER", [])?;
        tracing::info!("[schema] 已为 instances 增加 proxy_port 列（可空，实例本地代理端口）");
    }
    Ok(())
}

/// 迁移：为旧库的 instances 补实例级扩展选择列。
/// - `extension_ids`：JSON 数组字符串；NULL = 未配置（沿用库默认启用的用户扩展），
///   `[]` = 明确不装任何用户扩展，`["ext_..."]` = 子集
/// - `installed_chrome_ids`：JSON 对象 `{registry_id: chrome_id}`，记录上一轮实际
///   装入 Chrome 的映射，供下一轮按差集调用 `Extensions.uninstall`
/// 与 ensure_instances_proxy_port 同款 pragma 检查 + 幂等；逐列独立检查，
/// 列固定追加在末尾（proxy_port 之后），保证新旧库列序一致。
fn ensure_instances_extension_columns(
    conn: &PooledConnection<SqliteConnectionManager>,
) -> Result<(), AppError> {
    let column_exists = |name: &str| -> Result<bool, AppError> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('instances') WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    };
    if !column_exists("extension_ids")? {
        conn.execute("ALTER TABLE instances ADD COLUMN extension_ids TEXT", [])?;
        tracing::info!("[schema] 已为 instances 增加 extension_ids 列（实例级扩展选择，NULL=未配置）");
    }
    if !column_exists("installed_chrome_ids")? {
        conn.execute(
            "ALTER TABLE instances ADD COLUMN installed_chrome_ids TEXT",
            [],
        )?;
        tracing::info!("[schema] 已为 instances 增加 installed_chrome_ids 列（上一轮加载映射）");
    }
    Ok(())
}

/// 迁移：为旧库的 instances 补 color 列（实例覆盖色，g1..g8；NULL = 继承环境色）。
/// 与 ensure_instances_extension_columns 同款 pragma 检查 + 幂等；列固定追加在末尾
/// （installed_chrome_ids 之后），保证新库（CREATE 内联）与旧库（ALTER 追加）列序一致。
fn ensure_instances_color_column(conn: &PooledConnection<SqliteConnectionManager>) -> Result<(), AppError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('instances') WHERE name = 'color'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute("ALTER TABLE instances ADD COLUMN color TEXT", [])?;
        tracing::info!("[schema] 已为 instances 增加 color 列（可空，NULL=继承环境色）");
    }
    Ok(())
}

/// 迁移：为旧库的 environments 补 session_capture 列（身份层回写策略）。
/// 与 drop_legacy_columns 同款 pragma 检查 + 幂等；列固定加在末尾，
/// 保证新库（CREATE 内联）与旧库（ALTER 追加）的 SELECT * 列序一致。
fn ensure_session_capture_column(conn: &PooledConnection<SqliteConnectionManager>) -> Result<(), AppError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('environments') WHERE name = 'session_capture'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute(
            "ALTER TABLE environments ADD COLUMN session_capture TEXT NOT NULL DEFAULT 'first-login'",
            [],
        )?;
        tracing::info!("[schema] 已为 environments 增加 session_capture 列（默认 first-login）");
    }
    Ok(())
}

/// 迁移：为旧库的 environments 补 color 列（环境身份色覆盖，g1..g8；NULL = 自动派生）。
/// 与 ensure_session_capture_column 同款 pragma 检查 + 幂等；列固定加在末尾，
/// 保证新库（CREATE 内联）与旧库（ALTER 追加）列序一致。
fn ensure_environment_color_column(conn: &PooledConnection<SqliteConnectionManager>) -> Result<(), AppError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('environments') WHERE name = 'color'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute("ALTER TABLE environments ADD COLUMN color TEXT", [])?;
        tracing::info!("[schema] 已为 environments 增加 color 列（可空，NULL=自动派生）");
    }
    Ok(())
}

/// 迁移：为旧库的 environments 补 hosts_source_type / hosts_local_text 两列
/// （v0.8.0 hosts 源本地/远程双形态）。与 ensure_session_capture_column 同款 pragma
/// 检查 + 幂等；逐列独立检查（不假设两列同时存在，半迁移库也能收敛）。
/// 注意列序：新库 CREATE 内联为 type → local_text → url（见 SCHEMA），旧库 ALTER 只能
/// 追加到末尾——repository 一律按列名显式 SELECT，不用 SELECT *，列序差异不影响读取。
/// hosts_source_type 默认 'remote'：存量行只有 hosts_source_url 一种形态，回退 remote
/// 保持旧行为（url 为 NULL 的行派生为不注入，同样不变）。
fn ensure_environments_hosts_source(conn: &PooledConnection<SqliteConnectionManager>) -> Result<(), AppError> {
    let column_exists = |name: &str| -> Result<bool, AppError> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('environments') WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    };
    if !column_exists("hosts_source_type")? {
        conn.execute(
            "ALTER TABLE environments ADD COLUMN hosts_source_type TEXT NOT NULL DEFAULT 'remote'",
            [],
        )?;
        tracing::info!("[schema] 已为 environments 增加 hosts_source_type 列（默认 remote）");
    }
    if !column_exists("hosts_local_text")? {
        conn.execute("ALTER TABLE environments ADD COLUMN hosts_local_text TEXT", [])?;
        tracing::info!("[schema] 已为 environments 增加 hosts_local_text 列");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧构建的表结构（含 host / auto_start），用于迁移测试
    const LEGACY_SCHEMA: &str = r#"
        CREATE TABLE IF NOT EXISTS environments (
            id               TEXT PRIMARY KEY,
            name             TEXT NOT NULL,
            host             TEXT NOT NULL,
            hosts_source_url TEXT,
            icon             TEXT,
            startup_args     TEXT,
            auto_start       INTEGER NOT NULL DEFAULT 0,
            keep_alive       INTEGER NOT NULL DEFAULT 0,
            created_at       INTEGER NOT NULL,
            updated_at       INTEGER NOT NULL
        );
    "#;

    /// 旧构建的 instances 表结构（无 name 列），用于 name 迁移测试
    const LEGACY_INSTANCES_SCHEMA: &str = r#"
        CREATE TABLE IF NOT EXISTS environments (
            id               TEXT PRIMARY KEY,
            name             TEXT NOT NULL,
            hosts_source_url TEXT,
            icon             TEXT,
            startup_args     TEXT,
            keep_alive       INTEGER NOT NULL DEFAULT 0,
            created_at       INTEGER NOT NULL,
            updated_at       INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS login_profiles (
            id                TEXT PRIMARY KEY,
            environment_id    TEXT NOT NULL REFERENCES environments(id),
            name              TEXT NOT NULL,
            profile_dir       TEXT NOT NULL,
            snapshot_version  INTEGER NOT NULL DEFAULT 0,
            status            TEXT NOT NULL DEFAULT 'not_configured',
            last_captured_at  INTEGER,
            created_at        INTEGER NOT NULL,
            updated_at        INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS instances (
            id               TEXT PRIMARY KEY,
            environment_id   TEXT NOT NULL REFERENCES environments(id),
            login_profile_id TEXT REFERENCES login_profiles(id),
            profile_dir      TEXT NOT NULL,
            pid              INTEGER,
            cdp_port         INTEGER,
            status           TEXT NOT NULL DEFAULT 'created',
            host_rules       TEXT,
            browser_version  TEXT,
            started_at       INTEGER,
            stopped_at       INTEGER,
            created_at       INTEGER NOT NULL,
            updated_at       INTEGER NOT NULL
        );
    "#;

    fn column_names(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// 迁移：旧库（含遗留列 + 数据）→ init_schema 后列被删除、其余数据完整保留。
    /// 表达迁移的核心价值：升级不丢环境。
    #[test]
    fn legacy_columns_dropped_and_data_preserved() {
        let dir = std::env::temp_dir().join(format!("cem-mig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(LEGACY_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO environments (id, name, host, keep_alive, created_at, updated_at)
             VALUES ('env_old', '老环境', 'https://legacy.example.com', 1, 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        let cols = column_names(&conn, "environments");
        assert!(!cols.contains(&"host".to_string()), "host 列已删除: {cols:?}");
        assert!(!cols.contains(&"auto_start".to_string()), "auto_start 列已删除: {cols:?}");
        assert!(cols.contains(&"session_capture".to_string()), "旧库自动补 session_capture 列: {cols:?}");
        assert!(cols.contains(&"color".to_string()), "旧库自动补 color 列: {cols:?}");
        let (name, keep_alive): (String, bool) = conn
            .query_row(
                "SELECT name, keep_alive FROM environments WHERE id = 'env_old'",
                [],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .unwrap();
        assert_eq!(name, "老环境");
        assert!(keep_alive, "其余列数据完整");
        let sc: String = conn
            .query_row(
                "SELECT session_capture FROM environments WHERE id = 'env_old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sc, "first-login", "存量行自动取默认档");
        let color: Option<String> = conn
            .query_row("SELECT color FROM environments WHERE id = 'env_old'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(color, None, "存量行 color 为 NULL（自动派生）");
    }

    /// 迁移：v0.7.5 库（有 hosts_source_url、无 hosts_source_type/hosts_local_text）→
    /// init_schema 后两列补上；存量 url 行落 remote + local_text NULL + 原 url 保留；
    /// 再次 init 幂等（不重复 ALTER 报错）。
    /// 表达迁移核心价值：升级后旧环境仍是 remote 语义，不会因为类型缺省错位变成不注入。
    #[test]
    fn legacy_hosts_source_url_migrates_to_remote_type() {
        let dir = std::env::temp_dir().join(format!("cem-mig4-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(LEGACY_INSTANCES_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO environments (id, name, hosts_source_url, created_at, updated_at)
             VALUES ('env_url', '有源', 'https://h/hosts.txt', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO environments (id, name, hosts_source_url, created_at, updated_at)
             VALUES ('env_nourl', '无源', NULL, 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);

        init_schema(&pool).unwrap();
        init_schema(&pool).unwrap(); // 幂等

        let conn = pool.get().unwrap();
        let cols = column_names(&conn, "environments");
        assert!(cols.contains(&"hosts_source_type".to_string()), "{cols:?}");
        assert!(cols.contains(&"hosts_local_text".to_string()), "{cols:?}");

        let row = |id: &str| -> (String, Option<String>, Option<String>) {
            conn.query_row(
                "SELECT hosts_source_type, hosts_local_text, hosts_source_url FROM environments WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(
            row("env_url"),
            ("remote".into(), None, Some("https://h/hosts.txt".into())),
            "存量 url 行：类型 remote、本地文本 NULL、url 保留"
        );
        assert_eq!(
            row("env_nourl"),
            ("remote".into(), None, None),
            "无源行同样落 remote，url NULL 派生为不注入（行为不变）"
        );
    }

    /// 幂等：新库重复 init_schema 为 no-op（迁移对新库/已迁移库不动作）
    #[test]
    fn migration_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("cem-mig2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        init_schema(&pool).unwrap();
        init_schema(&pool).unwrap();
    }

    /// 迁移：extensions.source_path 去重 + 唯一索引（历史上 register 不查重）。
    /// 存量形态：① user 行指向内置目录（与 system 行同路径）→ 删 user 行；
    /// ② 同目录多条 user 行 → 保留 created_at 最早一条；③ 唯一索引立即生效
    /// （二次注册同路径被索引拒绝）；被删行的 extension_configs 孤儿一并清理；幂等。
    #[test]
    fn legacy_extensions_deduped_and_unique_index_enforced() {
        let dir = std::env::temp_dir().join(format!("cem-mig5-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        // 模拟「旧版本已建表（无唯一索引）且有重复行」的存量库：先建表再插数据
        conn.execute_batch(SCHEMA).unwrap();
        let ins = |id: &str, ty: &str, path: &str, created: i64| {
            format!(
                "INSERT INTO extensions (id, name, type, source_path, enabled, status, created_at, updated_at)\n                 VALUES ('{id}', 'n', '{ty}', '{path}', 1, 'ready', {created}, {created})"
            )
        };
        // (a) 内置目录被误 register：system + user 同路径
        conn.execute(&ins("ext_sys", "system", "/res/extensions/environment-label", 1), []).unwrap();
        conn.execute(&ins("ext_user_dup_sys", "user", "/res/extensions/environment-label", 2), []).unwrap();
        // (b) 同一用户目录三次 register（created_at 递增）
        conn.execute(&ins("ext_u3", "user", "/home/x/ext", 30), []).unwrap();
        conn.execute(&ins("ext_u1", "user", "/home/x/ext", 10), []).unwrap();
        conn.execute(&ins("ext_u2", "user", "/home/x/ext", 20), []).unwrap();
        // 无关行不受影响
        conn.execute(&ins("ext_other", "user", "/home/x/other", 5), []).unwrap();
        // 被删行的配置（孤儿）与保留行的配置（应留）
        conn.execute(
            "INSERT INTO extension_configs (env_id, extension_id, config_json, updated_at) VALUES ('', 'ext_u3', '{}', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO extension_configs (env_id, extension_id, config_json, updated_at) VALUES ('', 'ext_u1', '{}', 1)",
            [],
        )
        .unwrap();
        drop(conn);

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        let ids = |conn: &rusqlite::Connection| -> Vec<String> {
            conn.prepare("SELECT id FROM extensions ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(
            ids(&conn),
            vec!["ext_other".to_string(), "ext_sys".to_string(), "ext_u1".to_string()],
            "删指向内置目录的 user 行 + 同路径保最早（ext_u1），其余不动"
        );
        let cfg_ids: Vec<String> = conn
            .prepare("SELECT extension_id FROM extension_configs ORDER BY extension_id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(cfg_ids, vec!["ext_u1".to_string()], "被删行配置被清、保留行配置留");
        // ③ 唯一索引：同路径再插被拒（不同路径正常）
        assert!(
            conn.execute(&ins("ext_u4", "user", "/home/x/ext", 40), []).is_err(),
            "唯一索引应拒绝同路径二次插入"
        );
        assert!(conn.execute(&ins("ext_new", "user", "/home/x/new", 40), []).is_ok());
        drop(conn);

        init_schema(&pool).unwrap(); // 幂等：去重后二次 no-op
        let conn = pool.get().unwrap();
        assert_eq!(ids(&conn).len(), 4);
    }

    /// 迁移：旧库 instances（无 name 列 + 数据）→ init_schema 后 name 列补上、
    /// 存量行 name 为 NULL、数据完整，且同环境唯一索引立即生效。
    /// 表达迁移核心价值：升级不丢实例，唯一约束在旧库上立即兜底。
    #[test]
    fn legacy_instances_get_name_column_and_unique_index() {
        let dir = std::env::temp_dir().join(format!("cem-mig3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(LEGACY_INSTANCES_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO environments (id, name, created_at, updated_at) VALUES ('env_a', 'A', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO instances (id, environment_id, profile_dir, status, created_at, updated_at)
             VALUES ('ins_old', 'env_a', '/tmp/ins_old', 'stopped', 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);

        init_schema(&pool).unwrap();

        let conn = pool.get().unwrap();
        let cols = column_names(&conn, "instances");
        assert!(cols.contains(&"name".to_string()), "旧库自动补 name 列: {cols:?}");
        let (status, name): (String, Option<String>) = conn
            .query_row(
                "SELECT status, name FROM instances WHERE id = 'ins_old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "stopped", "存量行数据完整");
        assert_eq!(name, None, "存量行 name 为 NULL（不参与唯一约束）");

        // 唯一索引语义：同环境同名拒绝、同环境多个 NULL 允许、跨环境同名允许
        let ins = |id: &str, env: &str, name: Option<&str>| {
            format!(
                "INSERT INTO instances (id, environment_id, profile_dir, status, created_at, updated_at, name)
                 VALUES ('{id}', '{env}', '/tmp/{id}', 'created', 1, 1, {})",
                name.map(|n| format!("'{n}'")).unwrap_or_else(|| "NULL".into())
            )
        };
        assert!(conn.execute(&ins("ins_n1", "env_a", Some("task-1")), []).is_ok());
        assert!(
            conn.execute(&ins("ins_n2", "env_a", Some("task-1")), []).is_err(),
            "同环境同名 → 唯一索引拒绝"
        );
        assert!(
            conn.execute(&ins("ins_n3", "env_a", None), []).is_ok(),
            "同环境多个 NULL name 允许"
        );
        // 跨环境同名：需第二个环境行（FK）
        conn.execute(
            "INSERT INTO environments (id, name, created_at, updated_at) VALUES ('env_b', 'B', 1, 1)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(&ins("ins_n4", "env_b", Some("task-1")), []).is_ok(),
            "跨环境同名允许（唯一性是环境级的）"
        );
    }

    /// 迁移：v0.7.5 真实形态的旧库（instances 已有 name 列、无 proxy_port 列）
    /// → init_schema 后 proxy_port 补在末尾、存量行 NULL、其余数据完整、幂等；
    /// 且新旧库列序一致（map_row 按下标读列，错位即静默读错字段）。
    #[test]
    fn legacy_instances_get_proxy_port_column() {
        let dir = std::env::temp_dir().join(format!("cem-mig4-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(LEGACY_INSTANCES_SCHEMA).unwrap();
        conn.execute("ALTER TABLE instances ADD COLUMN name TEXT", []).unwrap();
        conn.execute(
            "INSERT INTO environments (id, name, created_at, updated_at) VALUES ('env_a', 'A', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO instances (id, environment_id, profile_dir, cdp_port, status, created_at, updated_at, name)
             VALUES ('ins_old', 'env_a', '/tmp/ins_old', 9333, 'stopped', 1, 1, 'task-1')",
            [],
        )
        .unwrap();
        drop(conn);

        init_schema(&pool).unwrap();
        init_schema(&pool).unwrap(); // 幂等：第二次不动作

        let conn = pool.get().unwrap();
        let cols = column_names(&conn, "instances");
        assert!(cols.contains(&"proxy_port".to_string()), "旧库自动补 proxy_port 列: {cols:?}");
        assert_eq!(
            &cols[cols.len() - 5..],
            ["proxy_port", "extension_ids", "installed_chrome_ids", "color", "proxy_set_id"],
            "列固定按序加在末尾（proxy_port → extension_ids → installed_chrome_ids → color → proxy_set_id）: {cols:?}"
        );
        let ps: Option<String> = conn
            .query_row("SELECT proxy_set_id FROM instances WHERE id = 'ins_old'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ps, None, "存量行 proxy_set_id 为 NULL（未绑定）");
        let color: Option<String> = conn
            .query_row("SELECT color FROM instances WHERE id = 'ins_old'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(color, None, "存量行 color 为 NULL（继承环境色）");
        let (status, name, cdp, proxy): (String, Option<String>, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT status, name, cdp_port, proxy_port FROM instances WHERE id = 'ins_old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "stopped", "存量行数据完整");
        assert_eq!(name.as_deref(), Some("task-1"));
        assert_eq!(cdp, Some(9333));
        assert_eq!(proxy, None, "存量行 proxy_port 为 NULL");

        // 新库（CREATE 内联）与旧库（ALTER 追加）列序必须一致
        let fresh_dir = std::env::temp_dir().join(format!("cem-mig4-fresh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&fresh_dir).unwrap();
        let fresh = crate::infrastructure::db::client::init_pool(&fresh_dir.join("test.db")).unwrap();
        init_schema(&fresh).unwrap();
        let fresh_cols = column_names(&fresh.get().unwrap(), "instances");
        assert_eq!(cols, fresh_cols, "新旧库 instances 列序一致");
    }

    /// 迁移：旧库（无 proxy_sets 表、无 instances.proxy_set_id 列）→ init_schema 后表与列都在、
    /// 再跑一次幂等；proxy_sets.name 唯一索引在旧库上立即生效。表达的是「升级后能直接
    /// 保存套组、存量实例不被误判为绑定了套组」
    #[test]
    fn legacy_db_gets_proxy_sets_table_and_column() {
        let dir = std::env::temp_dir().join(format!("cem-mig-ps-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        conn.execute_batch(LEGACY_INSTANCES_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO environments (id, name, created_at, updated_at) VALUES ('env_a', 'A', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO instances (id, environment_id, profile_dir, status, created_at, updated_at)
             VALUES ('ins_old', 'env_a', '/tmp/ins_old', 'stopped', 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);

        init_schema(&pool).unwrap();
        init_schema(&pool).unwrap(); // 幂等

        let conn = pool.get().unwrap();
        assert!(column_names(&conn, "instances").contains(&"proxy_set_id".to_string()));
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'proxy_sets'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(tables, vec!["proxy_sets".to_string()], "proxy_sets 表已创建");
        let ins = |id: &str, name: &str| {
            format!("INSERT INTO proxy_sets (id, name, created_at, updated_at) VALUES ('{id}', '{name}', 1, 1)")
        };
        assert!(conn.execute(&ins("ps_a", "离线包"), []).is_ok());
        assert!(
            conn.execute(&ins("ps_b", "离线包"), []).is_err(),
            "套组名唯一索引在旧库上立即生效"
        );
        assert!(conn.execute(&ins("ps_c", "另一套组"), []).is_ok());
    }
}
