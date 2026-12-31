use super::{cdp_send, require_conn};
use crate::application::page_service::state::Watched;
use crate::domain::page_control::PageControlError;
use crate::error::AppError;
use crate::infrastructure::cdp::page_cdp::SharedPageConn;
use serde_json::{json, Value};
/// JS Number 的 toString 形态（150.0 → "150"）：结果文案里的坐标格式基准。
/// 仅当 n 在 i64 可表示范围内才转整数；i64::MAX as f64 恰等于 2^63（不可
/// 表示），故上界用严格小于 2^63：超出范围时 `as i64` 会饱和成 i64::MAX/MIN
/// （2**70 变成 9223372036854775807，伪装成合法但错误的数值），改走 f64 字符串。
pub(crate) fn js_num(n: f64) -> String {
    const I64_MIN_F: f64 = -9223372036854775808.0; // -2^63，可精确表示
    const I64_MAX_EXCLUSIVE: f64 = 9223372036854775808.0; // 2^63，可精确表示
    if n.is_finite() && n.fract() == 0.0 && n >= I64_MIN_F && n < I64_MAX_EXCLUSIVE {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

/// 截断：40 字符 + '…'（fill 回读摘要用）
pub(crate) fn truncate40(s: &str) -> String {
    if s.chars().count() > 40 {
        let mut t: String = s.chars().take(40).collect();
        t.push('…');
        t
    } else {
        s.to_string()
    }
}

// ============================================================================
// 4. 页内 eval 基件
// ============================================================================

/// Runtime.evaluate 的完整 result RemoteObject（eval 取值 / eval 工具序列化 /
/// html 共用基件；每次先 Runtime.enable（幂等），
/// returnByValue + awaitPromise）。页面异常 → 500 PAGE_EVAL_FAILED。
async fn eval_remote_object(
    conn: &SharedPageConn,
    sid: &str,
    expression: &str,
) -> Result<Value, AppError> {
    let _: Value = cdp_send(conn, "Runtime.enable", json!({}), Some(sid)).await?;
    let resp = cdp_send(
        conn,
        "Runtime.evaluate",
        json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
        Some(sid),
    )
    .await?;
    if let Some(d) = resp.get("exceptionDetails") {
        // description 优先（真机形态：text 恒为 "Uncaught"，异常原文在
        // exception.description）；text 兜底（无 exception 对象的形态，如
        // "Uncaught"仅有的 compile 错误/部分旧版 Chrome）
        let text = d
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| d.get("text").and_then(Value::as_str))
            .unwrap_or("unknown error");
        return Err(AppError::business(
            500,
            "PAGE_EVAL_FAILED",
            text.to_string(),
        ));
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}

/// eval + 值提取：returnByValue 下 undefined 与 null 都坍缩为 Value::Null
/// （需要区分二者的工具直接用 [`eval_remote_object`] 读 result.type）。
pub(crate) async fn eval_raw(
    conn: &SharedPageConn,
    sid: &str,
    expression: &str,
) -> Result<Value, AppError> {
    Ok(eval_remote_object(conn, sid, expression)
        .await?
        .get("value")
        .cloned()
        .unwrap_or(Value::Null))
}

/// eval + JSON.parse：页内脚本约定返回 JSON 字符串；
/// 垃圾返回 → 500（wait 把一切 eval 错误都当 detached 继续轮询）。
pub(crate) async fn eval_json(
    conn: &SharedPageConn,
    sid: &str,
    expression: &str,
    tool: &str,
) -> Result<Value, AppError> {
    let raw = eval_raw(conn, sid, expression).await?;
    let s = match raw.as_str() {
        Some(s) => s.to_string(),
        None => raw.to_string(),
    };
    let brief = s.chars().take(200).collect::<String>();
    serde_json::from_str(&s).map_err(|_| {
        AppError::business(
            500,
            "PAGE_EVAL_FAILED",
            format!("{tool}: unexpected eval result: {brief}"),
        )
    })
}

/// Runtime.callFunctionOn（this = objectId 的页内函数调用，fill/几何回退用）。
/// 页面异常 → 500 PAGE_EVAL_FAILED（消息带 fill 前缀）。
pub(crate) async fn call_fn(
    conn: &SharedPageConn,
    sid: &str,
    object_id: &str,
    declaration: &str,
    args: Vec<Value>,
) -> Result<Value, AppError> {
    let resp = cdp_send(
        conn,
        "Runtime.callFunctionOn",
        json!({
            "objectId": object_id,
            "functionDeclaration": declaration,
            "arguments": args.into_iter().map(|v| json!({ "value": v })).collect::<Vec<_>>(),
            "returnByValue": true,
        }),
        Some(sid),
    )
    .await?;
    if let Some(d) = resp.get("exceptionDetails") {
        // description 优先（与 eval_remote_object 同口径：Chrome 的 text 恒为
        // "Uncaught"，异常原文在 exception.description）；text 仅兜底
        let text = d
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| d.get("text").and_then(Value::as_str))
            .unwrap_or("unknown error");
        return Err(AppError::business(
            500,
            "PAGE_EVAL_FAILED",
            format!("fill: page script failed: {text}"),
        ));
    }
    Ok(resp
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

// ============================================================================
// 6b. 工具编排续：eval / html / clickxy / type / loadall
// （复用既有 eval 基件与 click 派发链）
// ============================================================================

/// eval 的结果序列化：普通对象/数组 → pretty JSON 字符串（
/// JSON.stringify(v, null, 2) 的 2 空格缩进）、字符串原样、
/// undefined/null → "undefined"/"null"、数字/布尔 → JS String
/// 形态（undefined 取字面量而非空串——空串与「无返回」
/// 不可区分，字面量更诚实）。
/// 不可序列化值（returnByValue 下无 JSON 表示）不冒充 null/undefined：
/// - `unserializableValue`（BigInt/NaN/Infinity/-0）→ 原样（"5n"/"NaN"…）；
/// - 真 undefined（type）/ null（协议 `subtype == "null"`）→ 字面量（不依赖
///   value 键存在性）；
/// - 其余 type==object 且 subtype 非空且非 array/null（node/map/set/date…
///   ——含 value 缺失的循环引用/DOM 节点）→ `[unserializable object/<subtype>: <description>]`；
/// - 无 subtype、无 value 的 object（循环引用）→ `[unserializable object: <description>]`；
/// - symbol/function/bigint → `[unserializable <type>: <description>]`。
///
/// 真机边界（Chrome 158 实测）：returnByValue 下 DOM 节点 / Map / Set / Date /
/// RegExp / Promise 等**宿主对象**以 `{"type":"object","value":{}}` 返回（无
/// subtype/description）→ 走上方 pretty JSON 分支得 `"{}"`，与真空对象不可区分；
/// 函数为 `{"type":"undefined"}`；`Symbol()` 被 Chrome 直接拒绝（CDP error →
/// CDP_COMMAND_FAILED，不进本函数）。标记形态只在 Chrome 提供 subtype/description
/// 时出现——文档按此如实描述，调用方需要类型信息时 eval 可序列化字段。
fn eval_str_from_remote(result: &Value) -> String {
    let subtype = || result.get("subtype").and_then(Value::as_str);
    match result.get("value") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => js_num(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => b.to_string(),
        // 普通对象/数组（无 subtype 或 subtype=array）→ pretty JSON
        Some(v) if matches!(subtype(), None | Some("array")) => {
            serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".into())
        }
        // 其余（value 缺失 / JSON null / 降级空壳 value:{}）
        _ => {
            if let Some(u) = result
                .get("unserializableValue")
                .and_then(Value::as_str)
            {
                return u.to_string();
            }
            let ty = result.get("type").and_then(Value::as_str).unwrap_or("unknown");
            // 真 undefined / null：协议 type/subtype 判定（与既有契约
            // \"undefined\"/\"null\" 字面量一致；returnByValue 下两者均无可用 value）
            if ty == "undefined" {
                return "undefined".to_string();
            }
            if ty == "object" && subtype() == Some("null") {
                return "null".to_string();
            }
            let sub = subtype().map(|s| format!("/{s}")).unwrap_or_default();
            let desc = result
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("[unserializable {ty}{sub}: {desc}]")
        }
    }
}

pub(crate) async fn eval_tool(
    watched: &Watched,
    sid: &str,
    expression: &str,
) -> Result<Value, AppError> {
    let conn = require_conn(watched)?;
    let result = eval_remote_object(&conn, sid, expression).await?;
    Ok(json!({ "result": eval_str_from_remote(&result) }))
}

/// raw <method> [json]：任意 CDP 命令透传（逃生舱，权限等价 eval）。
/// browser=true 发 browser 级（Target.getTargets 等），
/// 否则发到 tab 的 page session（Runtime/DOM/Input/Emulation 全域可达）。
/// 响应 = CDP 原始 result 对象，原样透传不裁剪。
/// 失败（Chrome 拒绝 -32602 等 / 连接关闭 / 超时）→ 500 PAGE_RAW_FAILED，
/// message 附方法名 + CDP 原文。不借 PAGE_DISPATCH_FAILED：那是 Input
/// 派发失败码（effect_state 语义），对「已被 Chrome 拒绝的任意命令」
/// 标 none 会误导重试。
pub(crate) async fn raw_tool(
    watched: &Watched,
    sid: &str,
    method: &str,
    params: Value,
    browser: bool,
) -> Result<Value, AppError> {
    let conn = require_conn(watched)?;
    let result: Value = cdp_send(
        &conn,
        method,
        params,
        if browser { None } else { Some(sid) },
    )
    .await
    .map_err(|e| {
        AppError::business(500, "PAGE_RAW_FAILED", format!("{method}: {e}"))
    })?;
    Ok(json!({ "result": result }))
}

/// html：selector 缺省 = 整文档 outerHTML；命中元素 → outerHTML。
/// 未命中报 404 PAGE_ELEMENT_NOT_FOUND——与 click/locate
/// 的未命中语义一致，调用方按码分支而非解析文案。
pub(crate) async fn html_tool(
    watched: &Watched,
    sid: &str,
    selector: Option<&str>,
) -> Result<Value, AppError> {
    let conn = require_conn(watched)?;
    let expr = match selector {
        None => "document.documentElement.outerHTML".to_string(),
        Some(sel) => format!(
            "(function() {{ const el = document.querySelector({sel}); return el ? el.outerHTML : null; }})()",
            sel = crate::domain::page_control::json_escape(sel)
        ),
    };
    let result = eval_remote_object(&conn, sid, &expr).await?;
    match result.get("value") {
        Some(Value::String(html)) => Ok(json!({ "html": html })),
        // selector 路径的 null = 页内脚本显式回的未命中（区别于 eval 异常）
        _ if selector.is_some() => {
            Err(PageControlError::element_not_found(selector.unwrap_or("")).into())
        }
        // 整文档路径不会返回 null；防御空串（不装作成功也不 panic）
        _ => Ok(json!({ "html": "" })),
    }
}

#[cfg(test)]
mod tests {
    use super::js_num;

    /// 超出 i64 可表示范围的大整数不得 `as i64` 饱和（2**70 会变成
    /// 9223372036854775807，伪装成合法但错误的整数）；应走 f64 字符串形态，
    /// 且输出可解析回原值。
    #[test]
    fn js_num_does_not_saturate_integers_outside_i64_range() {
        let big = 2f64.powi(70);
        let s = js_num(big);
        assert_ne!(s, i64::MAX.to_string(), "不得饱和为 i64::MAX");
        assert_eq!(s.parse::<f64>().unwrap(), big, "输出可无损解析回原值");
        let neg = -2f64.powi(70);
        let sn = js_num(neg);
        assert_ne!(sn, i64::MIN.to_string(), "不得饱和为 i64::MIN");
        assert_eq!(sn.parse::<f64>().unwrap(), neg);
        // 2^63 恰等于 i64::MAX as f64（不可表示边界），同样不得饱和
        let edge = i64::MAX as f64;
        let se = js_num(edge);
        assert_ne!(se, i64::MAX.to_string());
        assert_eq!(se.parse::<f64>().unwrap(), edge);
    }

    #[test]
    fn js_num_integers_within_i64_stay_plain() {
        assert_eq!(js_num(150.0), "150");
        assert_eq!(js_num(-3.0), "-3");
        assert_eq!(js_num(0.0), "0");
        assert_eq!(js_num(1.5), "1.5");
    }
}
