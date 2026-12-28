//! 代理套组服务：CRUD + 名称校验 + 引用保护 + 规范化编排。
//!
//! 分层职责：
//! - 规则解析/校验/规范化全部在 [`crate::domain::proxy_rules`]（纯函数），本层只做
//!   编排：把输入 JSON 编译成规范形态 → 序列化落库；
//! - 名称校验在本层（与 `domain::instance::normalize_name` 同哲学：trim、非空、
//!   长度上限、禁控制字符）；
//! - 删除保护在本层（被实例绑定 → 409 `PROXY_SET_IN_USE`，message 列出实例 id）；
//! - **不持有 InstanceService / 代理层**：保存后的热推送由调用方（api/mcp handler）
//!   用返回的 `bound_instance_ids` 编排——与 hosts 热更新「handler 编排，服务层不互持」
//!   同一惯例，避免服务间 Arc 循环。

use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use crate::domain::proxy_rules::{
    compile_set, parse_local_maps, parse_remote_maps, LocalMapRule, RemoteMapRule, RemoteProxy,
    SET_NAME_MAX_CHARS,
};
use crate::error::AppError;
use crate::infrastructure::db::repositories::proxy_set_repository::{
    is_unique_violation, ProxySetRepository, ProxySetRow,
};

/// 对外视图（REST / MCP / CLI / GUI 的唯一形态；camelCase）。
/// 规则以**规范形态的 JSON 数组**回显（含 `enabled:false` 的条目——GUI 要能显示
/// 并重新启用它们），与 `ProxySetRow` 的原始字符串列区分开
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySetView {
    pub id: String,
    pub name: String,
    pub local_maps: Vec<LocalMapRule>,
    pub remote_maps: Vec<RemoteMapRule>,
    /// `None` = 不用套组级上游（回退全局 Settings.upstreamProxy）
    pub upstream: Option<RemoteProxy>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 保存入参（PUT body / MCP save_proxy_set / CLI save 的统一形态；字段已是 JSON Value，
/// 由 domain 解析——本结构只负责把「哪些字段给了」区分清楚）
#[derive(Debug, Clone, Default)]
pub struct SaveProxySetInput {
    /// 有 id = 整组替换；None = 新建
    pub id: Option<String>,
    pub name: String,
    /// None = 该类无规则（与 `[]` 同义）
    pub local_maps: Option<Vec<Value>>,
    pub remote_maps: Option<Vec<Value>>,
    pub upstream: Option<Value>,
}

/// 保存结果：视图 + 当前绑定该套组的实例 id（供 handler 做热推送与响应 `appliedTo`）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveProxySetResult {
    pub set: ProxySetView,
    /// 绑定了该套组的实例（含未运行的——运行态由推送方判断）
    pub bound_instance_ids: Vec<String>,
}

/// 删除结果
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteProxySetResult {
    pub deleted: bool,
    pub id: String,
}

pub struct ProxySetService {
    repo: Arc<ProxySetRepository>,
}

/// 套组名规范化：trim、非空、≤64 字符、禁控制字符（名称进 CLI 表格与 GUI 列表）
pub fn normalize_set_name(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid_request("代理套组名不能为空"));
    }
    if trimmed.chars().count() > SET_NAME_MAX_CHARS {
        return Err(AppError::invalid_request(format!(
            "代理套组名最长 {SET_NAME_MAX_CHARS} 字符（按字符计）"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(AppError::invalid_request("代理套组名不允许包含控制字符"));
    }
    Ok(trimmed.to_string())
}

/// 缺省规则 id（输入未给 id 时生成，套组内唯一即可）
fn gen_rule_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

/// 输入规则 → 规范形态（含 disabled），并为缺 id 的条目补 id。
/// 不做 disabled 剔除——落库保留全部条目，运行时才剔除（GUI 需要看到并重新启用）
fn normalize_local_rules(items: Option<&[Value]>) -> Result<Vec<LocalMapRule>, AppError> {
    let empty: Vec<Value> = Vec::new();
    let mut rules = parse_local_maps(items.unwrap_or(&empty))?;
    let mut seen = std::collections::HashSet::new();
    for r in &mut rules {
        if r.id.trim().is_empty() {
            r.id = gen_rule_id("lm");
        }
        if !seen.insert(r.id.clone()) {
            return Err(AppError::invalid_request(format!(
                "localMaps 内 id 重复（{}）",
                r.id
            )));
        }
    }
    Ok(rules)
}

fn normalize_remote_rules(items: Option<&[Value]>) -> Result<Vec<RemoteMapRule>, AppError> {
    let empty: Vec<Value> = Vec::new();
    let mut rules = parse_remote_maps(items.unwrap_or(&empty))?;
    let mut seen = std::collections::HashSet::new();
    for r in &mut rules {
        if r.id.trim().is_empty() {
            r.id = gen_rule_id("rm");
        }
        if !seen.insert(r.id.clone()) {
            return Err(AppError::invalid_request(format!(
                "remoteMaps 内 id 重复（{}）",
                r.id
            )));
        }
    }
    Ok(rules)
}

/// upstream 输入 → 规范化对象（`enabled:false` 原样保留——它表达「配置了但关着」，
/// GUI 需要能显示；运行时由 compile_set 判 None）
fn normalize_upstream(v: Option<&Value>) -> Result<Option<RemoteProxy>, AppError> {
    let Some(v) = v else { return Ok(None) };
    if v.is_null() {
        return Ok(None);
    }
    // 先经 domain 的校验（scheme/host/port 形态），再反序列化成对象
    crate::domain::proxy_rules::upstream_url_from_json(Some(v))?;
    if let Value::Object(obj) = v {
        // 字符串形态的 upstream 没有 enabled 字段；对象形态缺省 enabled=true
        let mut obj = obj.clone();
        obj.entry("enabled").or_insert(Value::Bool(true));
        obj.entry("scheme").or_insert(Value::String("http".into()));
        obj.entry("port").or_insert(Value::Number(0.into()));
        let proxy: RemoteProxy = serde_json::from_value(Value::Object(obj))
            .map_err(|e| AppError::invalid_request(format!("upstream 不合法: {e}")))?;
        return Ok(Some(proxy));
    }
    // 字符串形态：`scheme://host[:port]` → 拆成对象（缺 port → 0，由 parse_upstream 补缺省）
    let s = v.as_str().unwrap_or_default().trim();
    let url = url::Url::parse(s).map_err(|_| AppError::business(400, "UPSTREAM_PROXY_INVALID", format!("无法解析 upstream: {s:?}")))?;
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']).to_string();
    Ok(Some(RemoteProxy {
        enabled: true,
        scheme: url.scheme().to_string(),
        host,
        port: url.port().unwrap_or(0),
    }))
}

impl ProxySetService {
    pub fn new(repo: Arc<ProxySetRepository>) -> Self {
        ProxySetService { repo }
    }

    pub fn list(&self) -> Result<Vec<ProxySetView>, AppError> {
        self.repo.list()?.iter().map(row_to_view).collect()
    }

    /// 新建（id=None）或整组替换（id=Some）。校验失败 → 400 `INVALID_REQUEST` /
    /// `UPSTREAM_PROXY_INVALID`；带 id 但不存在 → 404 `PROXY_SET_NOT_FOUND`；重名 →
    /// 409 `PROXY_SET_NAME_CONFLICT`。替换时保留 created_at
    pub fn save(&self, input: &SaveProxySetInput) -> Result<SaveProxySetResult, AppError> {
        let name = normalize_set_name(&input.name)?;
        let local_maps = normalize_local_rules(input.local_maps.as_deref())?;
        let remote_maps = normalize_remote_rules(input.remote_maps.as_deref())?;
        let upstream = normalize_upstream(input.upstream.as_ref())?;
        // 整体编译一次：验证 enabled 规则之间无冲突（如上游 scheme 合法性），
        // 且 disabled 规则的字段同样过校验（parse_* 已做）；compile_set 另校验 upstream
        compile_set(
            Some(&to_values(&local_maps)),
            Some(&to_values(&remote_maps)),
            input.upstream.as_ref(),
        )?;

        let now = chrono::Utc::now().timestamp_millis();
        let (id, created_at) = match input.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                let existing = self.repo.get(id)?;
                if existing.name != name && self.repo.name_exists(&name, Some(id))? {
                    return Err(name_conflict(&name));
                }
                (id.to_string(), existing.created_at)
            }
            None => {
                if self.repo.name_exists(&name, None)? {
                    return Err(name_conflict(&name));
                }
                (format!("ps_{}", uuid::Uuid::new_v4()), now)
            }
        };
        let row = ProxySetRow {
            id: id.clone(),
            name,
            local_maps_json: serde_json::to_string(&local_maps).unwrap_or_else(|_| "[]".into()),
            remote_maps_json: serde_json::to_string(&remote_maps).unwrap_or_else(|_| "[]".into()),
            upstream_json: upstream.as_ref().map(|u| serde_json::to_string(u).unwrap_or_else(|_| "null".into())),
            created_at,
            updated_at: now,
        };
        self.repo.upsert(&row).map_err(|e| {
            if is_unique_violation(&e) {
                name_conflict(&row.name)
            } else {
                e
            }
        })?;
        let bound_instance_ids = self.repo.instance_ids_bound_to(&id)?;
        Ok(SaveProxySetResult {
            set: row_to_view(&row)?,
            bound_instance_ids,
        })
    }

    /// 删除：不存在 → 404；仍被实例绑定 → 409 `PROXY_SET_IN_USE`（message 列出最多 5 个
    /// 实例 id + 总数）。引用保护在服务层而非 DB 外键：套组是全局资源，实例删除只是解绑，
    /// 外键会让「删实例」反向依赖套组表
    pub fn delete(&self, id: &str) -> Result<DeleteProxySetResult, AppError> {
        self.repo.get(id)?;
        let bound = self.repo.instance_ids_bound_to(id)?;
        if !bound.is_empty() {
            let shown: Vec<String> = bound.iter().take(5).cloned().collect();
            let more = bound.len().saturating_sub(shown.len());
            let mut msg = format!("代理套组仍被 {} 个实例绑定，请先在实例上解绑: {}", bound.len(), shown.join(", "));
            if more > 0 {
                msg.push_str(&format!(" …（另 {more} 个）"));
            }
            return Err(AppError::conflict("PROXY_SET_IN_USE", msg));
        }
        let deleted = self.repo.delete(id)?;
        Ok(DeleteProxySetResult { deleted, id: id.to_string() })
    }
}

fn name_conflict(name: &str) -> AppError {
    AppError::conflict("PROXY_SET_NAME_CONFLICT", format!("代理套组名 {name} 已存在"))
}

fn to_values<T: Serialize>(rules: &[T]) -> Vec<Value> {
    rules.iter().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).collect()
}

fn row_to_view(row: &ProxySetRow) -> Result<ProxySetView, AppError> {
    let local_maps: Vec<LocalMapRule> = serde_json::from_str(&row.local_maps_json).unwrap_or_default();
    let remote_maps: Vec<RemoteMapRule> = serde_json::from_str(&row.remote_maps_json).unwrap_or_default();
    let upstream: Option<RemoteProxy> = row
        .upstream_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    Ok(ProxySetView {
        id: row.id.clone(),
        name: row.name.clone(),
        local_maps,
        remote_maps,
        upstream,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn service() -> ProxySetService {
        let dir = std::env::temp_dir().join(format!("ps-svc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        crate::infrastructure::db::schema::init_schema(&pool).unwrap();
        ProxySetService::new(Arc::new(ProxySetRepository::new(pool)))
    }

    fn sample(name: &str) -> SaveProxySetInput {
        SaveProxySetInput {
            id: None,
            name: name.into(),
            local_maps: Some(vec![json!({"protocol": "http", "host": "example.com", "path": "/app/*", "localDir": "/tmp/dist"})]),
            remote_maps: None,
            upstream: Some(json!({"enabled": true, "scheme": "http", "host": "127.0.0.1", "port": 8899})),
        }
    }

    /// 新建：id 生成、规则规范化、缺 id 的规则补 id、视图回显含 upstream
    #[test]
    fn create_normalizes_and_assigns_ids() {
        let svc = service();
        let r = svc.save(&sample("离线包")).unwrap();
        assert!(r.set.id.starts_with("ps_"));
        assert_eq!(r.set.name, "离线包");
        assert_eq!(r.set.local_maps.len(), 1);
        assert!(r.set.local_maps[0].id.starts_with("lm_"), "缺 id 的规则自动补 id");
        assert_eq!(r.set.local_maps[0].path, "/app/*");
        assert_eq!(r.set.upstream.as_ref().map(|u| u.port), Some(8899));
        assert!(r.bound_instance_ids.is_empty());
        // 再读一致（无单条 GET 路由：契约是 list / PUT / DELETE）
        let got = svc.list().unwrap().remove(0);
        assert_eq!(got, r.set);
    }

    /// 整组替换：保留 id 与 created_at；改名撞已有名 → 409；未绑定的套组可删
    #[test]
    fn replace_keeps_id_and_rejects_name_conflict() {
        let svc = service();
        let a = svc.save(&sample("A")).unwrap();
        let b = svc.save(&sample("B")).unwrap();
        let mut repl = sample("B");
        repl.id = Some(a.set.id.clone());
        let err = svc.save(&repl).unwrap_err();
        assert_eq!(err.code(), "PROXY_SET_NAME_CONFLICT");
        assert_eq!(err.status(), 409);
        // 同名替换自己（名字没变）合法
        let mut same = sample("A");
        same.id = Some(a.set.id.clone());
        same.local_maps = None;
        let replaced = svc.save(&same).unwrap();
        assert_eq!(replaced.set.id, a.set.id);
        assert_eq!(replaced.set.created_at, a.set.created_at, "替换保留 created_at");
        assert!(replaced.set.local_maps.is_empty(), "整组替换：未给 localMaps 即清空");
        // 新建重名 → 409
        assert_eq!(svc.save(&sample("B")).unwrap_err().code(), "PROXY_SET_NAME_CONFLICT");
        // 带 id 但不存在 → 404
        let mut ghost = sample("C");
        ghost.id = Some("ps_gone".into());
        assert_eq!(svc.save(&ghost).unwrap_err().code(), "PROXY_SET_NOT_FOUND");
        // 删除
        let d = svc.delete(&b.set.id).unwrap();
        assert!(d.deleted);
        assert_eq!(svc.delete(&b.set.id).unwrap_err().code(), "PROXY_SET_NOT_FOUND");
    }

    /// 校验：规则非法 → 400 INVALID_REQUEST 列字段；upstream 非法 → UPSTREAM_PROXY_INVALID；
    /// 名字空白/超长/控制字符 → 400；规则 id 重复 → 400
    #[test]
    fn validation_errors() {
        let svc = service();
        let mut bad = sample("X");
        bad.local_maps = Some(vec![json!({"protocol": "http", "host": "*.example.com", "localDir": "/d"})]);
        let err = svc.save(&bad).unwrap_err();
        assert_eq!(err.code(), "INVALID_REQUEST");
        assert!(err.to_string().contains("localMaps[0]"), "message 点名字段: {err}");
        let mut bad_up = sample("X");
        bad_up.upstream = Some(json!({"scheme": "https", "host": "127.0.0.1"}));
        assert_eq!(svc.save(&bad_up).unwrap_err().code(), "UPSTREAM_PROXY_INVALID");
        for name in ["", "   ", "a\u{0}b"] {
            let mut n = sample("X");
            n.name = name.into();
            assert_eq!(svc.save(&n).unwrap_err().code(), "INVALID_REQUEST", "{name:?}");
        }
        let mut long = sample("X");
        long.name = "n".repeat(SET_NAME_MAX_CHARS + 1);
        assert_eq!(svc.save(&long).unwrap_err().code(), "INVALID_REQUEST");
        let mut dup = sample("X");
        dup.local_maps = Some(vec![
            json!({"id": "lm_same", "protocol": "http", "host": "a.com", "localDir": "/d"}),
            json!({"id": "lm_same", "protocol": "http", "host": "b.com", "localDir": "/d"}),
        ]);
        assert!(svc.save(&dup).unwrap_err().to_string().contains("id 重复"));
    }

    /// 字符串形态 upstream 与对象形态同口径校验：非法值保存期即 400
    /// UPSTREAM_PROXY_INVALID（不再保存 200、运行期降级丢掉整套规则）
    #[test]
    fn save_rejects_invalid_upstream_string_form() {
        let svc = service();
        for raw in [
            "https://proxy.example.com:8080",
            "ftp://proxy.example.com",
            "http://user:pw@proxy.example.com:1",
            "http://192.0.2.1:8080/path",
            "http://192.0.2.1:8080?q=1",
        ] {
            let mut input = sample("UP");
            input.upstream = Some(json!(raw));
            let err = svc.save(&input).unwrap_err();
            assert_eq!(err.status(), 400, "{raw}");
            assert_eq!(err.code(), "UPSTREAM_PROXY_INVALID", "{raw}");
        }
        // 合法字符串形态：正常落库并可读回（对象形态规范化）
        let mut ok = sample("UP-OK");
        ok.upstream = Some(json!("http://192.0.2.1:8080"));
        let saved = svc.save(&ok).unwrap();
        let up = saved.set.upstream.expect("字符串形态 upstream 应保存为对象");
        assert_eq!((up.scheme.as_str(), up.host.as_str(), up.port), ("http", "192.0.2.1", 8080));
        assert_eq!(svc.list().unwrap().remove(0).upstream, Some(up));
    }

    /// disabled 规则落库保留（GUI 可重新启用）；upstream enabled:false 也保留为对象
    #[test]
    fn disabled_rules_are_persisted_not_dropped() {
        let svc = service();
        let mut input = sample("D");
        input.local_maps = Some(vec![json!({"protocol": "http", "host": "a.com", "localDir": "/d", "enabled": false})]);
        input.upstream = Some(json!({"enabled": false, "scheme": "http", "host": "127.0.0.1", "port": 1}));
        let r = svc.save(&input).unwrap();
        assert_eq!(r.set.local_maps.len(), 1);
        assert!(!r.set.local_maps[0].enabled);
        assert!(!r.set.upstream.unwrap().enabled);
        // match 形态输入 → 结构化落库
        let mut m = sample("M");
        m.local_maps = Some(vec![json!({"match": "http://example.com/app/*", "targetDir": "/d"})]);
        let r = svc.save(&m).unwrap();
        assert_eq!(r.set.local_maps[0].protocol, "http");
        assert_eq!(r.set.local_maps[0].host, "example.com");
        assert_eq!(r.set.local_maps[0].path, "/app/*");
        assert_eq!(r.set.local_maps[0].local_dir, "/d");
    }

    /// 引用保护：被实例绑定 → 409 PROXY_SET_IN_USE，message 列出实例 id；解绑后可删
    #[test]
    fn delete_blocked_while_bound() {
        let dir = std::env::temp_dir().join(format!("ps-svc-del-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::infrastructure::db::client::init_pool(&dir.join("test.db")).unwrap();
        crate::infrastructure::db::schema::init_schema(&pool).unwrap();
        let svc = ProxySetService::new(Arc::new(ProxySetRepository::new(pool.clone())));
        let set = svc.save(&sample("绑定中")).unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO environments (id, name, created_at, updated_at) VALUES ('env_1', 'A', 1, 1)",
                [],
            )
            .unwrap();
            for (i, _) in (0..7).enumerate() {
                conn.execute(
                    "INSERT INTO instances (id, environment_id, profile_dir, status, created_at, updated_at, proxy_set_id)
                     VALUES (?1, 'env_1', '/tmp/x', 'stopped', ?2, 1, ?3)",
                    rusqlite::params![format!("ins_{i}"), i as i64, set.set.id],
                )
                .unwrap();
            }
        }
        let err = svc.delete(&set.set.id).unwrap_err();
        assert_eq!(err.code(), "PROXY_SET_IN_USE");
        assert_eq!(err.status(), 409);
        let msg = err.to_string();
        assert!(msg.contains("7 个实例") && msg.contains("ins_0") && msg.contains("ins_4"), "最多列 5 个: {msg}");
        assert!(msg.contains("另 2 个"), "剩余计数披露: {msg}");
        assert!(!msg.contains("ins_5"), "超出 5 个的不逐个列: {msg}");
        // 解绑全部后可删
        let conn = pool.get().unwrap();
        conn.execute("UPDATE instances SET proxy_set_id = NULL", []).unwrap();
        assert!(svc.delete(&set.set.id).unwrap().deleted);
    }
}
