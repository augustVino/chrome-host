use crate::application::browser_kit::element::RefEntry;
use crate::application::page_service::state::Watched;
use crate::domain::page_control::{normalize_ref, PageControlError};
use crate::error::AppError;

/// ref 目标形态判定：'@…' 宽松（CSS 选择器不可能以 @ 开头）、
/// 裸 'e<digits>' 严格；'E3'/'@E3' 走 ref 路径后大小写敏感失配，
/// 而不是被误读成选择器。
pub(crate) fn is_ref_target(target: &str) -> bool {
    if target.starts_with('@') {
        return true;
    }
    let rest = target.strip_prefix('e').unwrap_or("");
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

/// 帧内 ref 的存活前置判定（纯函数，便于单测）：`frame_id = Some(fid)` 的
/// 条目要求该帧仍在帧表登记（同源 iframe 在表中但 session 为 None；OOPIF
/// 带自身 session）。帧已分离/根导航重建后不得落回主 page session——外域
/// backendNodeId 丢给主进程 DOM agent 会撞号点到主文档同号元素。主文档
/// ref（frame_id = None）恒通过。
fn frame_ref_gate(
    frame_id: Option<&str>,
    is_live: impl Fn(&str) -> bool,
    raw_ref: &str,
) -> Result<(), AppError> {
    match frame_id {
        None => Ok(()),
        Some(fid) if is_live(fid) => Ok(()),
        Some(fid) => Err(PageControlError::ref_stale(Some(&format!(
            "Element ref @{} belonged to frame {fid} which is no longer attached; run snapshot again and use fresh refs",
            normalize_ref(raw_ref)
        )))
        .into()),
    }
}

/// ref 路径的前置查表（RefMap 语义）。ref 不在表 → 404 PAGE_REF_NOT_FOUND
/// （无表 = 从未 snap 同码）；但帧分离时随帧摘除的条目留墓碑 → 409
/// PAGE_REF_STALE（曾存在、已随帧死亡，语义区别于拼错/从未 snap）。导航
/// 不主动失效其它 ref（stale 由本层帧存活判定 + kit 解析链的 is_detached /
/// AX 唯一匹配恢复判定产生）。查中返回条目 clone（name 供结果文案用）。
/// '@E3' 等大小写形态在这里自然失配 → 404，不会被 kit 误读成 CSS 选择器。
pub(crate) fn require_ref(
    watched: &Watched,
    tid: &str,
    raw_ref: &str,
) -> Result<RefEntry, AppError> {
    let key = normalize_ref(raw_ref);
    let (entry, lost) = {
        let tabs = watched.refs.lock().unwrap();
        match tabs.get(tid) {
            Some(m) => (m.get(key).cloned(), m.was_lost(key)),
            None => (None, false),
        }
    };
    let Some(entry) = entry else {
        return Err(if lost {
            PageControlError::ref_stale(Some(&format!(
                "Element ref @{key} belonged to a frame that was detached; run snapshot again and use fresh refs"
            )))
            .into()
        } else {
            // 无表 = 从未 snap → ref_not_found
            PageControlError::ref_not_found(raw_ref).into()
        });
    };
    // 帧内 ref 存活前置判定：帧表无此帧（分离竞态 / 根导航重建帧表）→
    // stale，绝不回退主会话解析
    let frames = watched.frames.lock().unwrap();
    frame_ref_gate(
        entry.frame_id.as_deref(),
        |fid| frames.get(tid).is_some_and(|t| t.frames.contains_key(fid)),
        raw_ref,
    )?;
    Ok(entry)
}

/// browser_kit 的 String 错误 → chrome-host 错误码体系（集成层契约，kit/mod.rs
/// 头注释约定的映射责任落点）。kit 原文
/// 透传不吞信息。两条为保全既有契约所必需的扩展规则：
/// - "unknown ref"（kit map miss 文案）→ PAGE_REF_NOT_FOUND——保留
///   404 ref 未命中语义（否则沦为 500）；
/// - "could not locate element"（kit 唯一匹配恢复无果的文案，仅出现在
///   stale 恢复路径）→ PAGE_REF_STALE——导航后旧 ref 报 stale。
///
/// 次序约束（防页面可控文本误触发）：
/// - "Invalid selector" 与 select 族（no option matched / multiple options
///   matched / is not a <select> / no visible role=option）**前移**——kit 的
///   select 错误文案把页面所有 option 的可访问名拼进 message，含 "is stale" /
///   "not visible" / "disabled" 字样的选项文本会误命中后置规则；
/// - stale 族先于 not found（恢复不可判定文案里同时含两类关键词）。
pub(crate) fn map_kit_error(raw: &str, tool: &str) -> AppError {
    let m = raw.to_lowercase();
    if m.contains("invalid selector") {
        // 非法 CSS/XPath 选择器（kit 五处选择器解析点的 exceptionDetails
        // 分支）：语法错误 ≠ 元素不存在，400 可修正而非 404 让人重 snap
        AppError::invalid_request(raw.to_string())
    } else if m.contains("no option matched") || m.contains("no visible role=option") {
        // select：选项未命中（kit 原文列出可用项，透传不吞）；combobox
        // 展开但无可选项同码
        AppError::business(422, "PAGE_SELECT_NO_OPTION", raw.to_string())
    } else if m.contains("multiple options matched") {
        AppError::business(409, "PAGE_SELECT_AMBIGUOUS", raw.to_string())
    } else if m.contains("is not a <select>") {
        AppError::business(422, "PAGE_SELECT_NOT_SELECT", raw.to_string())
    } else if m.contains("is stale")
        || m.contains("cannot be recovered")
        || m.contains("could not locate element")
        // 失帧兜底：帧在 require_ref 与 kit 解析之间分离时，CDP 用死
        // frameId 调 AX（getFullAXTree）会报这类错——按 stale 处理而不是
        // 未分类 500（提示重 snap）
        || m.contains("frame with the given id was not found")
        || m.contains("no frame with given id")
        || m.contains("no frame with the given id")
    {
        PageControlError::ref_stale(Some(raw)).into()
    } else if m.contains("is covered by") {
        AppError::business(409, "PAGE_ELEMENT_BLOCKED", raw.to_string())
    } else if m.contains("not visible") || m.contains("outside the viewport") {
        AppError::business(422, "PAGE_ELEMENT_NOT_VISIBLE", raw.to_string())
    } else if m.contains("disabled") {
        PageControlError::element_disabled(raw).into()
    } else if m.contains("not fillable") || m.contains("not editable") {
        AppError::business(422, "PAGE_TARGET_NOT_FILLABLE", raw.to_string())
    } else if m.contains("unknown ref") {
        PageControlError::ref_not_found(raw).into()
    } else if m.contains("input.dispatch") || m.contains("input.inserttext") {
        // Input 派发失败：MouseEvent（click/drag）、KeyEvent（press）、
        // TouchEvent（tap）、insertText（fill/type）——真实链路错误文案含
        // 方法名（如 "CDP 命令 Input.dispatchTouchEvent 被拒绝: …"），按
        // 方法族匹配（此前只认 dispatchMouseEvent，press/type/tap 落成未分类
        // 500）。kit 不外露失败相位——effect 语义按保守 unknown 处理（绝不
        // 标 none：盲目重试 = 二次输入）。
        AppError::business(
            500,
            "PAGE_DISPATCH_FAILED",
            format!(
                "{tool}: input dispatch failed mid-sequence: {raw} \
                 (effect_state: unknown — an input event may have been dispatched; observe the page before retrying)"
            ),
        )
    } else if m.contains("not found") {
        AppError::business(404, "PAGE_ELEMENT_NOT_FOUND", raw.to_string())
    } else {
        PageControlError::action_failed(format!("{tool}: {raw}")).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(e: AppError) -> (String, u16) {
        (e.code().to_string(), e.status())
    }

    fn code_ref(e: &AppError) -> (String, u16) {
        (e.code().to_string(), e.status())
    }

    /// 帧内 ref 存活前置判定：主文档 ref 恒通过；活帧 ref 放行；失帧 →
    /// 409 PAGE_REF_STALE（提示重 snap），不回落主会话
    #[test]
    fn frame_ref_gate_rejects_detached_frames() {
        let live = ["FRM_LIVE"];
        let gate = |fid: Option<&str>| frame_ref_gate(fid, |f| live.contains(&f), "@e5");
        assert!(gate(None).is_ok(), "主文档 ref 不受影响");
        assert!(gate(Some("FRM_LIVE")).is_ok(), "活帧 ref 放行");
        let err = gate(Some("FRM_GONE")).unwrap_err();
        assert_eq!(code(err), ("PAGE_REF_STALE".to_string(), 409));
        let msg = gate(Some("FRM_GONE")).unwrap_err().to_string();
        assert!(msg.contains("FRM_GONE"), "message 带失帧 id: {msg}");
        assert!(msg.contains("snapshot"), "message 提示重 snap: {msg}");
    }

    /// 失帧 CDP 错误（死 frameId 调 AX）→ stale 而不是未分类 500
    #[test]
    fn map_kit_error_dead_frame_cdp_error_is_stale() {
        for raw in [
            "CDP 命令 Accessibility.getFullAXTree 被拒绝: Frame with the given id was not found.",
            "No frame with given id found",
            "CDP 命令 Accessibility.getFullAXTree 被拒绝: No frame with the given id",
        ] {
            let e = map_kit_error(raw, "click");
            assert_eq!(code_ref(&e), ("PAGE_REF_STALE".to_string(), 409), "{raw}");
            assert!(e.to_string().contains("snap <target>"), "提示重 snap: {raw}");
        }
    }

    /// map_kit_error 全模式矩阵（含单测全模式）——每条规则取 kit
    /// element.rs 的真实文案形态，防启发式自嗨
    #[test]
    fn map_kit_error_covers_all_kit_messages() {
        // stale 族：ref 精确失效 + AX 恢复不可判定 + 恢复无果
        for raw in [
            "Element ref e3 is stale",
            "Stale ref for role=button name=Buy cannot be recovered: the snapshot had several matching elements. Run snapshot again and use a fresh ref.",
            "Could not locate element with role=button name=Buy",
        ] {
            assert_eq!(code_ref(&map_kit_error(raw, "click")), ("PAGE_REF_STALE".to_string(), 409), "{raw}");
        }
        // 遮挡（kit intercepted_error 原文）
        assert_eq!(
            code_ref(&map_kit_error(
                "Element '@e1' is covered by <div.banner> at its click point, so the input would land on that element instead.",
                "click"
            )),
            ("PAGE_ELEMENT_BLOCKED".to_string(), 409)
        );
        // 可见性族（ACTIONABILITY_JS 的 reason 两个值）
        for raw in [
            "Element '@e1' is not visible, so the click would not reach it",
            "Element '@e1' is outside the viewport, so the click would not reach it",
        ] {
            assert_eq!(
                code_ref(&map_kit_error(raw, "click")),
                ("PAGE_ELEMENT_NOT_VISIBLE".to_string(), 422),
                "{raw}"
            );
        }
        // 禁用
        assert_eq!(
            code_ref(&map_kit_error(
                "Element '@e1' is disabled, so the click would not reach it",
                "click"
            )),
            ("PAGE_ELEMENT_DISABLED".to_string(), 422)
        );
        // fill 链不可编辑
        assert_eq!(
            code_ref(&map_kit_error("Element '@e1' is not editable", "fill")),
            ("PAGE_TARGET_NOT_FILLABLE".to_string(), 422)
        );
        assert_eq!(
            code_ref(&map_kit_error(
                "target is not fillable: input type \"checkbox\"",
                "fill"
            )),
            ("PAGE_TARGET_NOT_FILLABLE".to_string(), 422)
        );
        // 未知 ref（kit map miss 文案；契约保全扩展）
        assert_eq!(
            code_ref(&map_kit_error("Unknown ref: e5", "click")),
            ("PAGE_REF_NOT_FOUND".to_string(), 404)
        );
        // not found 族（resolve 链的元素未命中）
        for raw in [
            "Element not found: @e1",
            "Element not found in the selected frame: #x",
        ] {
            assert_eq!(
                code_ref(&map_kit_error(raw, "click")),
                ("PAGE_ELEMENT_NOT_FOUND".to_string(), 404),
                "{raw}"
            );
        }
        // 兜底：500 PAGE_ACTION_FAILED，tool 前缀 + 原文透传
        let e = map_kit_error("CDP error (DOM.enable): boom", "snap");
        assert_eq!(code_ref(&e), ("PAGE_ACTION_FAILED".to_string(), 500));
        assert!(e.to_string().contains("snap"), "tool 上下文在前缀");
        assert!(e.to_string().contains("boom"), "原文不吞");
    }

    /// select 族规则（选项未命中/多匹配/非 select 目标）与 Input
    /// 派发失败（保守 unknown）
    #[test]
    fn map_kit_error_covers_i2_select_and_dispatch_rules() {
        // select：选项未命中（kit 原文含可用项列表，透传不吞）
        let e = map_kit_error(
            "No option matched [\"2\"]. Available options: 1 (\"一\"), 2x (\"二\")",
            "select",
        );
        assert_eq!(code_ref(&e), ("PAGE_SELECT_NO_OPTION".to_string(), 422));
        assert!(e.to_string().contains("Available options"));
        // combobox 展开但无可选项
        assert_eq!(
            code_ref(&map_kit_error(
                "combobox opened but no visible role=option elements were found",
                "select"
            )),
            ("PAGE_SELECT_NO_OPTION".to_string(), 422)
        );
        // 多匹配（归一化后仍多候选）
        assert_eq!(
            code_ref(&map_kit_error(
                "Multiple options matched \"a\" after whitespace normalization",
                "select"
            )),
            ("PAGE_SELECT_AMBIGUOUS".to_string(), 409)
        );
        // 非 select/combobox/listbox 目标
        assert_eq!(
            code_ref(&map_kit_error(
                "select target <div> is not a <select> or a role=combobox/listbox element",
                "select"
            )),
            ("PAGE_SELECT_NOT_SELECT".to_string(), 422)
        );
        // 禁用选项：命中既有 disabled 规则（422 PAGE_ELEMENT_DISABLED，不落
        // select 新规则——次序验证）
        assert_eq!(
            code_ref(&map_kit_error("Option \"b\" is disabled", "select")),
            ("PAGE_ELEMENT_DISABLED".to_string(), 422)
        );
        // Input 派发失败：真实链路文案含方法名 → 保守 unknown 的
        // PAGE_DISPATCH_FAILED（绝不标 none——盲重试 = 二次点击）
        let e = map_kit_error(
            "CDP 命令 Input.dispatchMouseEvent 被拒绝: bad target",
            "click",
        );
        assert_eq!(code_ref(&e), ("PAGE_DISPATCH_FAILED".to_string(), 500));
        assert!(e.to_string().contains("effect_state: unknown"));
        assert!(!e.to_string().contains("effect_state: none"));
    }

    /// 规则次序不误伤：stale 优先于 not found（恢复不可判定文案里同时含两类关键词）
    #[test]
    fn map_kit_error_order_stale_beats_not_found() {
        let e = map_kit_error(
            "Stale ref for role=x cannot be recovered: several elements now match. Run snapshot again and use a fresh ref.",
            "click",
        );
        assert_eq!(code(e), ("PAGE_REF_STALE".to_string(), 409));
    }

    /// F-E-02：非法选择器 → 400 INVALID_REQUEST（语法错误 ≠ 元素不存在，
    /// 不得落 404 让 agent 误以为页面上没有）
    #[test]
    fn map_kit_error_invalid_selector_is_400() {
        let e = map_kit_error(
            "Invalid selector 'div[': SyntaxError: Failed to execute 'querySelector' on 'Document': 'div[' is not a valid selector.",
            "click",
        );
        assert_eq!(code_ref(&e), ("INVALID_REQUEST".to_string(), 400));
        assert!(e.to_string().contains("div["), "选择器原文透传");
        // kit 其它文案里的 "not found" 不得被误吞（Invalid selector 前置，
        // 但 "Selector 'x' did not match any element" 不是 Invalid selector）
        assert_eq!(
            code_ref(&map_kit_error(
                "Selector '#x' did not match any element",
                "snap"
            )),
            ("PAGE_ACTION_FAILED".to_string(), 500),
            "snap 的 selector 未命中保持原兜底（本轮不改其契约）"
        );
    }

    /// F-E-03：Input 派发失败按方法族匹配——KeyEvent（press）/ TouchEvent
    /// （tap）/ insertText（fill/type）全部落 PAGE_DISPATCH_FAILED（保守
    /// unknown），不再落未分类 500 PAGE_ACTION_FAILED（CLI exit 1）
    #[test]
    fn map_kit_error_input_dispatch_family_is_dispatch_failed() {
        for raw in [
            "CDP 命令 Input.dispatchMouseEvent 被拒绝: bad target",
            "CDP 命令 Input.dispatchKeyEvent 超时（15000ms）",
            "CDP 命令 Input.dispatchTouchEvent 被拒绝: Touch emulation is not enabled",
            "CDP 命令 Input.insertText 超时（15000ms）",
        ] {
            let e = map_kit_error(raw, "tool-x");
            assert_eq!(
                code_ref(&e),
                ("PAGE_DISPATCH_FAILED".to_string(), 500),
                "{raw}"
            );
            assert!(e.to_string().contains("tool-x"), "tool 上下文在前缀");
            assert!(e.to_string().contains("effect_state: unknown"));
            assert!(!e.to_string().contains("effect_state: none"));
        }
    }

    /// F-E-18：select 错误文案嵌入了页面 option 文本（不可信），选项名里
    /// 恰含 "is stale" / "not visible" / "disabled" 字样不得误命中后置规则
    #[test]
    fn map_kit_error_select_rules_beat_embedded_option_text() {
        let e = map_kit_error(
            "No option matched [\"x\"]. Available options: \"a\", \"is stale option\", \"not visible one\"",
            "select",
        );
        assert_eq!(code_ref(&e), ("PAGE_SELECT_NO_OPTION".to_string(), 422));
        // 多候选文案本身不含页面文本，但同样前移（与回退分支同文案）
        assert_eq!(
            code_ref(&map_kit_error(
                "Multiple options matched \"1\"",
                "select"
            )),
            ("PAGE_SELECT_AMBIGUOUS".to_string(), 409)
        );
    }
}
