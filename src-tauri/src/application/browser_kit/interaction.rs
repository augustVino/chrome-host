// Vendored from vercel-labs/agent-browser (Apache-2.0), Copyright Vercel, Inc.
// Upstream: https://github.com/vercel-labs/agent-browser @e0c121a96d3a5412e2078e0c8eba3f4d2db2b616 cli/src/native/interaction.rs
// License text: LICENSES/Apache-2.0-agent-browser.txt
// CHROME-HOST ADAPTATIONS (M0 机械 vendor): import 路径改写到 browser_kit 模块布局，其余未改。
// 后续适配改动须在本文件继续登记。

// - 运行时字符串治理：CDP objectGroup 名 "agent-browser" → "chrome-host"（RemoteObject 组标签，无行为影响）。
// CHROME-HOST ADAPTATIONS (review E, F-E-01): named_key_info 补 F1–F12（上游缺失，vk=0 导致
//   Chrome 快捷键不匹配）；named_key_info/key_text 的单字符判定由 UTF-8 字节数（len()==1）
//   改为 Unicode 标量数（chars().count()==1）——多字节单字符（press 你）此前落 vk=0 且
//   key_text 为 None（不产生任何字符）。
// CHROME-HOST ADAPTATIONS (review E, F-E-07): select_option 原生 <select> 路径首轮回配多候选
//   时报 "Multiple options matched"（上游仅 whitespace 回退分支检查；value 与另一选项可见
//   文本重合时此前静默多选/错选）。
// CHROME-HOST ADAPTATIONS (review E, F-E-08): hover/tap_touch/check/uncheck 的元素解析改为
//   require_actionable=true——隐藏元素（display:none 等）此前解析到点击点 (0,0) 并派发真实
//   鼠标/触摸事件；改后 422 PAGE_ELEMENT_NOT_VISIBLE。check/uncheck 对 "is not visible" /
//   "outside the viewport" 回退 js_click_checkbox（DOM click），返回值增 js_fallback 标记。
// CHROME-HOST ADAPTATIONS (review E 遗留 N-01): check/uncheck 的 DOM click 回退判据扩为
//   "is not visible" **或** "outside the viewport"（CLICK_POINT_JS 两次 scrollIntoView 后仍
//   滚不进视口的目标——overflow:hidden 裁剪区等——此前被 422 拦截，而 DOM click 对视口外
//   元素本就有效）；disabled（DOM click 同样无效）仍 422 原样传播。

use std::collections::HashMap;

use serde_json::Value;

use crate::application::browser_kit::client::CdpClient;
use crate::application::browser_kit::types::*;
use super::element::{
    resolve_element_center, resolve_element_object_id, session_viewport_offset, RefMap,
};
use super::pointer::{ClickSpec, Modifiers, MouseButton};

/// Outcome of a click. `dialog_opened` is true if a JavaScript dialog opened
/// mid-sequence (the page is then blocked until `dialog accept`/`dismiss`).
/// `pending_release` is set only when the dialog opened after mousePressed but
/// before mouseReleased: the button is logically held until the caller
/// dispatches the release (done once the dialog is resolved), otherwise the
/// next click would register as a drag or double-click.
#[derive(Default)]
pub struct ClickResult {
    /// Final pointer position in the top-level page viewport, including dialogs.
    pub position: (f64, f64),
    pub dialog_opened: bool,
    pub pending_release: Option<PendingRelease>,
    pub x: f64,
    pub y: f64,
    pub button_pressed: bool,
}

pub struct PendingRelease {
    pub session_id: String,
    pub x: f64,
    pub y: f64,
    pub button: MouseButton,
    pub click_count: u8,
    pub modifiers: Modifiers,
}

pub async fn click(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    spec: ClickSpec,
    iframe_sessions: &HashMap<String, String>,
) -> Result<ClickResult, String> {
    click_element(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        spec,
        iframe_sessions,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn click_element(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    spec: ClickSpec,
    iframe_sessions: &HashMap<String, String>,
    require_actionable: bool,
) -> Result<ClickResult, String> {
    let (x, y, effective_session_id) = resolve_element_center(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        require_actionable,
    )
    .await?;
    // A click-triggered dialog can fire on the frame's own session (OOPIF) or
    // on the top-level page session; both count as "ours". A dialog on any
    // other session belongs to a background tab and must not abort this click.
    let offset =
        session_viewport_offset(client, session_id, &effective_session_id, iframe_sessions).await?;
    let mut result = dispatch_click(
        client,
        &effective_session_id,
        &[effective_session_id.as_str(), session_id],
        x,
        y,
        spec,
    )
    .await?;
    // Compute before dispatch: a click may navigate or open a blocking dialog.
    result.position = (x + offset.0, y + offset.1);
    (result.x, result.y) = result.position;
    Ok(result)
}

pub async fn hover(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(f64, f64), String> {
    let (x, y, effective_session_id) = resolve_element_center(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        true,
    )
    .await?;
    let offset =
        session_viewport_offset(client, session_id, &effective_session_id, iframe_sessions).await?;
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchMouseEvent",
            &DispatchMouseEventParams {
                event_type: "mouseMoved".to_string(),
                x,
                y,
                button: None,
                buttons: None,
                click_count: None,
                delta_x: None,
                delta_y: None,
                modifiers: None,
            },
            Some(&effective_session_id),
        )
        .await?;
    Ok((x + offset.0, y + offset.1))
}

pub async fn fill(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    value: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    // Focus the element
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { this.focus(); }".to_string(),
                object_id: Some(object_id.clone()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    // Select all + delete to clear
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    this.select && this.select();
                    this.value = '';
                    this.dispatchEvent(new Event('input', { bubbles: true }));
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    // Insert text (keyboard input dispatched at page level, use parent session_id)
    client
        .send_command_typed::<_, Value>(
            "Input.insertText",
            &InsertTextParams {
                text: value.to_string(),
            },
            Some(session_id),
        )
        .await?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn type_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    text: &str,
    clear: bool,
    delay_ms: Option<u64>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    // Focus
    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { this.focus(); }".to_string(),
                object_id: Some(object_id.clone()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    if clear {
        client
            .send_command_typed::<_, Value>(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: r#"function() {
                        this.select && this.select();
                        this.value = '';
                        this.dispatchEvent(new Event('input', { bubbles: true }));
                    }"#
                    .to_string(),
                    object_id: Some(object_id),
                    arguments: None,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(&effective_session_id),
            )
            .await?;
    }

    type_text_into_active_context(client, session_id, text, delay_ms).await
}

pub async fn type_text_into_active_context(
    client: &CdpClient,
    session_id: &str,
    text: &str,
    delay_ms: Option<u64>,
) -> Result<(), String> {
    let delay = delay_ms.unwrap_or(0);

    for ch in text.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            let (key, code, key_code) = char_to_key_info(ch);
            let text_str = key_text(&key);
            client
                .send_command_typed::<_, Value>(
                    "Input.dispatchKeyEvent",
                    &DispatchKeyEventParams {
                        event_type: "keyDown".to_string(),
                        key: Some(key.clone()),
                        code: Some(code.clone()),
                        text: text_str.clone(),
                        unmodified_text: text_str,
                        windows_virtual_key_code: Some(key_code),
                        modifiers: None,
                    },
                    Some(session_id),
                )
                .await?;

            client
                .send_command_typed::<_, Value>(
                    "Input.dispatchKeyEvent",
                    &DispatchKeyEventParams {
                        event_type: "keyUp".to_string(),
                        key: Some(key),
                        code: Some(code),
                        text: None,
                        unmodified_text: None,
                        windows_virtual_key_code: Some(key_code),
                        modifiers: None,
                    },
                    Some(session_id),
                )
                .await?;
        } else {
            // VS Code/Electron webviews reject repeated dispatchKeyEvent calls
            // carrying printable `text`. Insert printable characters directly
            // and reserve key events for controls like Enter and Tab.
            client
                .send_command_typed::<_, Value>(
                    "Input.insertText",
                    &InsertTextParams {
                        text: ch.to_string(),
                    },
                    Some(session_id),
                )
                .await?;
        }

        if delay > 0 {
            tokio::time::sleep(tokio::time::Duration::from_millis(delay)).await;
        }
    }

    Ok(())
}

pub async fn press_key(client: &CdpClient, session_id: &str, key: &str) -> Result<(), String> {
    press_key_with_modifiers(client, session_id, key, None).await
}

/// Dispatch a keyDown+keyUp sequence for `key` with an optional CDP modifier bitmask.
///
/// Modifier values follow the CDP `Input.dispatchKeyEvent` spec:
/// 1 = Alt, 2 = Control, 4 = Meta (Cmd), 8 = Shift.
///
/// Callers that need a platform-appropriate modifier (e.g. Cmd on macOS,
/// Ctrl elsewhere) must choose the value themselves -- see `cfg!(target_os)`.
pub async fn press_key_with_modifiers(
    client: &CdpClient,
    session_id: &str,
    key: &str,
    modifiers: Option<i32>,
) -> Result<(), String> {
    let (key_name, code, key_code) = named_key_info(key);

    // Suppress text insertion when Control (2) or Meta (4) modifiers are active,
    // since these are command chords (e.g. Ctrl+A = select-all), not text input.
    let has_command_modifier = modifiers.is_some_and(|m| m & (2 | 4) != 0);
    let text = if has_command_modifier {
        None
    } else {
        key_text(&key_name)
    };

    client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: "keyDown".to_string(),
                key: Some(key_name.clone()),
                code: Some(code.clone()),
                text: text.clone(),
                unmodified_text: text.clone(),
                windows_virtual_key_code: Some(key_code),
                modifiers,
            },
            Some(session_id),
        )
        .await?;

    client
        .send_command_typed::<_, Value>(
            "Input.dispatchKeyEvent",
            &DispatchKeyEventParams {
                event_type: "keyUp".to_string(),
                key: Some(key_name),
                code: Some(code),
                text: None,
                unmodified_text: None,
                windows_virtual_key_code: Some(key_code),
                modifiers,
            },
            Some(session_id),
        )
        .await?;

    Ok(())
}

pub async fn scroll(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: Option<&str>,
    delta_x: f64,
    delta_y: f64,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    if let Some(sel) = selector_or_ref {
        let (object_id, effective_session_id) =
            resolve_element_object_id(client, session_id, ref_map, sel, iframe_sessions).await?;
        let js = "function(dx, dy) { this.scrollBy(dx, dy); }".to_string();
        client
            .send_command_typed::<_, Value>(
                "Runtime.callFunctionOn",
                &CallFunctionOnParams {
                    function_declaration: js,
                    object_id: Some(object_id),
                    arguments: Some(vec![
                        CallArgument {
                            value: Some(serde_json::json!(delta_x)),
                            object_id: None,
                        },
                        CallArgument {
                            value: Some(serde_json::json!(delta_y)),
                            object_id: None,
                        },
                    ]),
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(&effective_session_id),
            )
            .await?;
    } else {
        let js = format!("window.scrollBy({}, {})", delta_x, delta_y);
        client
            .send_command_typed::<_, Value>(
                "Runtime.evaluate",
                &EvaluateParams {
                    expression: js,
                    return_by_value: Some(true),
                    await_promise: Some(false),
                },
                Some(session_id),
            )
            .await?;
    }
    Ok(())
}

pub async fn select_option(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    values: &[String],
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    // Matching nothing must be an error, not a silent success: an agent that
    // selects a misspelled option otherwise sees "Done", and only discovers
    // the page state is wrong after more commands. List what was available.
    //
    // Native <select> keeps its own path. For a div-based ARIA combobox/listbox
    // (Radix, Headless UI, ui-sdk) there is no `this.options`, so open the widget
    // when it is not already expanded, wait for its role=option items, and click
    // the ones whose accessible name or value matches.
    let js = r#"async function(vals) {
            const normalize = (value) => String(value ?? '')
                .replace(/[\u200B\u200C\u200D\u2060\uFEFF]/g, '')
                .replace(/\s+/g, ' ')
                .trim();
            if (!(this instanceof HTMLSelectElement)) {
                const role = this.getAttribute('role');
                if (role !== 'combobox' && role !== 'listbox') {
                    return { error: 'select target <' + this.tagName.toLowerCase() + '> is not a <select> or a role=combobox/listbox element' };
                }
                const realClick = (el) => {
                    const r = el.getBoundingClientRect();
                    const o = { bubbles: true, cancelable: true, composed: true,
                                clientX: r.left + r.width / 2, clientY: r.top + r.height / 2,
                                button: 0, pointerId: 1, isPrimary: true };
                    el.dispatchEvent(new PointerEvent('pointerdown', o));
                    el.dispatchEvent(new MouseEvent('mousedown', o));
                    el.dispatchEvent(new PointerEvent('pointerup', o));
                    el.dispatchEvent(new MouseEvent('mouseup', o));
                    el.dispatchEvent(new MouseEvent('click', o));
                };
                // Clicking an open combobox toggles it shut, so only open when collapsed.
                if (role === 'combobox' && this.getAttribute('aria-expanded') !== 'true') {
                    realClick(this);
                }
                const collect = () => {
                    let scope = role === 'listbox' ? this : null;
                    if (!scope) {
                        const controls = this.getAttribute('aria-controls');
                        if (controls) {
                            // Radix sets aria-controls before the popup mounts, so a
                            // missing target means "not rendered yet": return nothing
                            // and let the wait loop retry, instead of collecting another
                            // listbox's options from the document.
                            scope = document.getElementById(controls);
                            if (!scope) return [];
                        }
                    }
                    const nodes = Array.from((scope || document).querySelectorAll('[role=option]'));
                    return nodes.filter((o) => o.getClientRects().length > 0);
                };
                let options = collect();
                for (let i = 0; i < 40 && options.length === 0; i++) {
                    await new Promise((r) => setTimeout(r, 50));
                    options = collect();
                }
                if (options.length === 0) {
                    return { error: 'combobox opened but no visible role=option elements were found' };
                }
                // Accessible name precedence: aria-labelledby, aria-label, text
                // content. Option rows often carry an indicator or a description
                // next to the label, so textContent alone misses their name.
                const nameOf = (o) => {
                    const labels = (o.getAttribute('aria-labelledby') || '').trim();
                    if (labels) {
                        const text = labels.split(/\s+/)
                            .map((id) => { const el = document.getElementById(id); return el ? el.textContent : ''; })
                            .join(' ');
                        if (normalize(text)) return normalize(text);
                    }
                    return normalize(o.getAttribute('aria-label')) || normalize(o.textContent);
                };
                const valueOf = (o) => normalize(o.getAttribute('data-value')) || normalize(o.getAttribute('value'));
                const wanted = new Set();
                for (const value of vals) {
                    const want = normalize(value);
                    const matches = options.filter((o) => nameOf(o) === want || (valueOf(o) && valueOf(o) === want));
                    if (matches.length === 0) {
                        const available = options.map((o) => '"' + nameOf(o) + '"').join(', ');
                        return { error: 'No option matched ' + JSON.stringify(vals) + '. Available options: ' + available };
                    }
                    if (matches.length > 1) {
                        return { error: 'Multiple options matched ' + JSON.stringify(value) };
                    }
                    // A disabled option swallows the click, so selecting it would
                    // report success with an unchanged widget.
                    if (matches[0].getAttribute('aria-disabled') === 'true') {
                        return { error: 'Option "' + nameOf(matches[0]) + '" is disabled' };
                    }
                    wanted.add(matches[0]);
                }
                // A click toggles selection in a multi-select listbox, so an option
                // that is already selected must be left alone.
                const multi = role === 'listbox' && this.getAttribute('aria-multiselectable') === 'true';
                for (const opt of wanted) {
                    if (multi && opt.getAttribute('aria-selected') === 'true') continue;
                    opt.scrollIntoView({ block: 'nearest' });
                    realClick(opt);
                }
                return { matched: wanted.size };
            }
            const options = Array.from(this.options);
            const wanted = new Set();
            for (const value of vals) {
                let matches = options.filter((opt) =>
                    value === opt.value ||
                    value === opt.label.trim() ||
                    value === opt.textContent.trim()
                );
                if (matches.length === 0) {
                    const normalizedValue = normalize(value);
                    matches = options.filter((opt) =>
                        normalize(opt.label) === normalizedValue
                    );
                    if (matches.length > 1) {
                        return { error: 'Multiple options matched ' + JSON.stringify(value) + ' after whitespace normalization' };
                    }
                }
                if (matches.length === 0) {
                    const available = options.map(o => o.value + ' ("' + normalize(o.label) + '")').join(', ');
                    return { error: 'No option matched ' + JSON.stringify(vals) + '. Available options: ' + available };
                }
                // chrome-host: value 命中与可见文本命中落在不同 option 上时必须报歧义
                // （如 <option value="1">一</option><option value="a">1</option>），
                // 否则单选 select 被后者静默覆盖、多选 select 两个都被选。
                if (matches.length > 1) {
                    return { error: 'Multiple options matched ' + JSON.stringify(value) };
                }
                for (const opt of matches) wanted.add(opt);
            }
            if (wanted.size === 0) {
                const available = options.map(o => o.value + ' ("' + normalize(o.label) + '")').join(', ');
                return { error: 'No option matched ' + JSON.stringify(vals) + '. Available options: ' + available };
            }
            for (const opt of options) opt.selected = wanted.has(opt);
            this.dispatchEvent(new Event('change', { bubbles: true }));
            return { matched: wanted.size };
        }"#
    .to_string();

    let result = client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js,
                object_id: Some(object_id),
                arguments: Some(vec![CallArgument {
                    value: Some(serde_json::json!(values)),
                    object_id: None,
                }]),
                return_by_value: Some(true),
                await_promise: Some(true),
            },
            Some(&effective_session_id),
        )
        .await?;

    // A thrown script error must surface instead of reporting success.
    if let Some(exc) = result.get("exceptionDetails") {
        let msg = exc
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(|d| d.as_str())
            .or_else(|| exc.get("text").and_then(|t| t.as_str()))
            .unwrap_or("select failed: script error");
        return Err(msg.to_string());
    }

    if let Some(error) = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.get("error"))
        .and_then(|e| e.as_str())
    {
        return Err(error.to_string());
    }

    Ok(())
}

/// check/uncheck 复用 click_element 的结果收尾：若对话框在 mousePressed 之后
/// 弹出，click 会返回 pending_release（按钮滞留按下态）——此前 check/uncheck
/// 丢弃整个 ClickResult，导致后续点击被识别为拖拽/双击；这里补发 release，
/// 并把 dialog_opened 一并回传，供工具层文案披露（与 click 口径一致）。
async fn settle_check_click(
    client: &CdpClient,
    result: ClickResult,
) -> Result<((f64, f64), bool), String> {
    if let Some(release) = &result.pending_release {
        dispatch_pending_release(client, release).await?;
    }
    Ok((result.position, result.dialog_opened))
}

pub async fn check(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(Option<(f64, f64)>, bool, bool), String> {
    let mut position = None;
    let mut js_fallback = false;
    let mut dialog_opened = false;
    let is_checked = super::element::is_element_checked(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    if !is_checked {
        match click_element(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            ClickSpec::default(),
            iframe_sessions,
            true,
        )
        .await
        {
            Ok(result) => {
                let (pos, dialog) = settle_check_click(client, result).await?;
                position = Some(pos);
                dialog_opened = dialog;
            }
            // chrome-host: 目标不可指针点击（自定义复选框常把原生 input
            // display:none，坐标点击会落到 (0,0)）→ 走 DOM click 回退；视口外
            // （滚不进视口）同理——DOM click 对视口外元素有效。其它错误（遮挡/
            // disabled）DOM click 同样无效，原样传播。
            Err(e) if checkbox_click_falls_back_to_dom(&e) => {
                js_fallback = true;
            }
            Err(e) => return Err(e),
        }

        // Verify the click changed the state (Playwright parity: _setChecked re-checks).
        // If the coordinate-based click missed (e.g. hidden input, overlay), retry
        // with a JS .click() on the element and its associated input.
        if !super::element::is_element_checked(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?
        {
            js_click_checkbox(
                client,
                session_id,
                ref_map,
                selector_or_ref,
                iframe_sessions,
            )
            .await?;
            js_fallback = true;
        }
    }
    Ok((position, js_fallback, dialog_opened))
}

pub async fn uncheck(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(Option<(f64, f64)>, bool, bool), String> {
    let mut position = None;
    let mut js_fallback = false;
    let mut dialog_opened = false;
    let is_checked = super::element::is_element_checked(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;
    if is_checked {
        match click_element(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            ClickSpec::default(),
            iframe_sessions,
            true,
        )
        .await
        {
            Ok(result) => {
                let (pos, dialog) = settle_check_click(client, result).await?;
                position = Some(pos);
                dialog_opened = dialog;
            }
            Err(e) if checkbox_click_falls_back_to_dom(&e) => {
                js_fallback = true;
            }
            Err(e) => return Err(e),
        }

        // Same verify-and-retry as check().
        if super::element::is_element_checked(
            client,
            session_id,
            ref_map,
            selector_or_ref,
            iframe_sessions,
        )
        .await?
        {
            js_click_checkbox(
                client,
                session_id,
                ref_map,
                selector_or_ref,
                iframe_sessions,
            )
            .await?;
            js_fallback = true;
        }
    }
    Ok((position, js_fallback, dialog_opened))
}

/// check/uncheck 的 DOM click 回退判据（chrome-host）：kit `not_actionable_error`
/// 的文案 `Element 'x' is <reason>, so the click would not reach it`，reason 取
/// not visible / disabled / outside the viewport 三者之一。只认前两者中 DOM click
/// 能生效的——not visible 与 outside the viewport；disabled 走 DOM click 同样无效，
/// 必须原样上抛（422 PAGE_ELEMENT_DISABLED），不得吞掉。
fn checkbox_click_falls_back_to_dom(err: &str) -> bool {
    err.ends_with("is not visible, so the click would not reach it")
        || err.ends_with("is outside the viewport, so the click would not reach it")
}

/// Fallback for when the coordinate-based CDP click did not toggle the
/// checkbox/radio state. This mirrors how Playwright dispatches clicks
/// through the DOM rather than via raw Input.dispatchMouseEvent coordinates.
///
/// Uses the same follow-label resolution as `is_element_checked`:
/// 1. If the element is a native input → `.click()` it directly.
/// 2. If the element is inside a `<label>` → `.click()` the label's `.control`.
/// 3. If the element has a nested `<input>` → `.click()` that input.
/// 4. Otherwise → `.click()` the element itself (handles ARIA role controls).
async fn js_click_checkbox(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let js = r#"function() {
            var el = this;
            var tag = el.tagName && el.tagName.toUpperCase();
            // 1. Native input — click it directly
            if (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {
                el.click();
                return;
            }
            // 2. Follow label → control association
            var label = tag === 'LABEL' ? el : (el.closest && el.closest('label'));
            if (label && label.tagName && label.tagName.toUpperCase() === 'LABEL' && label.control) {
                label.control.click();
                return;
            }
            // 3. Nested native input
            var input = el.querySelector && el.querySelector('input[type="checkbox"], input[type="radio"]');
            if (input) {
                input.click();
                return;
            }
            // 4. ARIA role control — click the element itself
            el.click();
        }"#;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js.to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn focus(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { this.focus(); }".to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn clear(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    this.focus();
                    this.value = '';
                    this.dispatchEvent(new Event('input', { bubbles: true }));
                    this.dispatchEvent(new Event('change', { bubbles: true }));
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn select_all(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    this.focus();
                    if (typeof this.select === 'function') {
                        this.select();
                    } else {
                        const range = document.createRange();
                        range.selectNodeContents(this);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                    }
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn scroll_into_view(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration:
                    "function() { this.scrollIntoView({ block: 'center', inline: 'center' }); }"
                        .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn dispatch_event(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    event_type: &str,
    event_init: Option<&Value>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let init_json = event_init
        .map(|v| serde_json::to_string(v).unwrap_or("{}".to_string()))
        .unwrap_or_else(|| "{ bubbles: true }".to_string());

    let js = format!(
        "function() {{ this.dispatchEvent(new Event({}, {})); }}",
        serde_json::to_string(event_type).unwrap_or_default(),
        init_json
    );

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: js,
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn highlight(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    client
        .send_command_typed::<_, Value>(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: r#"function() {
                    this.style.outline = '2px solid red';
                    this.style.outlineOffset = '2px';
                    const el = this;
                    setTimeout(() => {
                        el.style.outline = '';
                        el.style.outlineOffset = '';
                    }, 3000);
                }"#
                .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

pub async fn tap_touch(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let (x, y, effective_session_id) = resolve_element_center(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
        true,
    )
    .await?;

    client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(serde_json::json!({
                "type": "touchStart",
                "touchPoints": [{ "x": x, "y": y }],
            })),
            Some(&effective_session_id),
        )
        .await?;

    client
        .send_command(
            "Input.dispatchTouchEvent",
            Some(serde_json::json!({
                "type": "touchEnd",
                "touchPoints": [],
            })),
            Some(&effective_session_id),
        )
        .await?;

    Ok(())
}

/// Dispatches one mouse event and waits for the browser to ack it, but
/// returns Ok(true) if a JavaScript dialog opens first. A synchronous dialog
/// (confirm/prompt/alert in the event handler) blocks the renderer's main
/// thread, so the input ack cannot arrive until the dialog is resolved;
/// without this the command hangs until the client read timeout and the agent
/// never sees the pending-dialog warning.
async fn dispatch_mouse_or_dialog(
    client: &CdpClient,
    session_id: &str,
    accept_sessions: &[&str],
    params: &DispatchMouseEventParams,
) -> Result<bool, String> {
    use tokio::sync::broadcast::error::RecvError;

    // Subscribe before sending so the dialog event cannot slip past us.
    let mut events = client.subscribe();
    let send =
        client.send_command_typed::<_, Value>("Input.dispatchMouseEvent", params, Some(session_id));
    tokio::pin!(send);
    loop {
        tokio::select! {
            res = &mut send => {
                res?;
                return Ok(false);
            }
            event = events.recv() => {
                match event {
                    Ok(e) if e.method == "Page.javascriptDialogOpening" => {
                        // Only a dialog on this click's frame/page session
                        // aborts it; a background-tab dialog must not. A
                        // session-less event has no flat session and is
                        // treated as the top-level page (i.e. ours).
                        let ours = match e.session_id.as_deref() {
                            Some(sid) => accept_sessions.contains(&sid),
                            None => true,
                        };
                        if ours {
                            return Ok(true);
                        }
                        continue;
                    }
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => {
                        (&mut send).await?;
                        return Ok(false);
                    }
                }
            }
        }
    }
}

/// One step of a click: the pointer moves to the target, then each click presses and releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickPhase {
    Move,
    Press(u8),
    Release(u8),
}

impl ClickPhase {
    /// The phase that follows this one, or None when the last click is released.
    fn next(self, spec: &ClickSpec) -> Option<Self> {
        match self {
            Self::Move => Some(Self::Press(1)),
            Self::Press(n) => Some(Self::Release(n)),
            Self::Release(n) if n < spec.count => Some(Self::Press(n + 1)),
            Self::Release(_) => None,
        }
    }

    /// The CDP mouse event this phase dispatches.
    fn event(self, spec: &ClickSpec, x: f64, y: f64) -> DispatchMouseEventParams {
        let modifiers = spec.modifiers.cdp();
        match self {
            Self::Move => DispatchMouseEventParams {
                event_type: "mouseMoved".to_string(),
                x,
                y,
                button: None,
                buttons: None,
                click_count: None,
                delta_x: None,
                delta_y: None,
                modifiers,
            },
            Self::Press(n) => DispatchMouseEventParams {
                event_type: "mousePressed".to_string(),
                x,
                y,
                button: Some(spec.button.name().to_string()),
                buttons: Some(spec.button.mask()),
                click_count: Some(i32::from(n)),
                delta_x: None,
                delta_y: None,
                modifiers,
            },
            Self::Release(n) => DispatchMouseEventParams {
                event_type: "mouseReleased".to_string(),
                x,
                y,
                button: Some(spec.button.name().to_string()),
                buttons: Some(0),
                click_count: Some(i32::from(n)),
                delta_x: None,
                delta_y: None,
                modifiers,
            },
        }
    }
}

async fn dispatch_click(
    client: &CdpClient,
    session_id: &str,
    accept_sessions: &[&str],
    x: f64,
    y: f64,
    spec: ClickSpec,
) -> Result<ClickResult, String> {
    let mut phase = Some(ClickPhase::Move);
    let mut button_pressed = false;
    while let Some(current) = phase {
        if matches!(current, ClickPhase::Press(_)) {
            button_pressed = true;
        }
        if dispatch_mouse_or_dialog(
            client,
            session_id,
            accept_sessions,
            &current.event(&spec, x, y),
        )
        .await?
        {
            return Ok(ClickResult {
                position: (x, y),
                dialog_opened: true,
                pending_release: match current {
                    ClickPhase::Press(n) => Some(PendingRelease {
                        session_id: session_id.to_string(),
                        x,
                        y,
                        button: spec.button,
                        click_count: n,
                        modifiers: spec.modifiers,
                    }),
                    _ => None,
                },
                x,
                y,
                button_pressed,
            });
        }
        phase = current.next(&spec);
    }
    Ok(ClickResult {
        position: (x, y),
        dialog_opened: false,
        pending_release: None,
        x,
        y,
        button_pressed: true,
    })
}

/// Best-effort mouseReleased to clear a button left logically down when a
/// dialog opened mid-click. Called after the dialog is resolved.
pub async fn dispatch_pending_release(
    client: &CdpClient,
    release: &PendingRelease,
) -> Result<(), String> {
    client
        .send_command_typed::<_, Value>(
            "Input.dispatchMouseEvent",
            &DispatchMouseEventParams {
                event_type: "mouseReleased".to_string(),
                x: release.x,
                y: release.y,
                button: Some(release.button.name().to_string()),
                buttons: Some(0),
                click_count: Some(i32::from(release.click_count)),
                delta_x: None,
                delta_y: None,
                modifiers: release.modifiers.cdp(),
            },
            Some(&release.session_id),
        )
        .await?;
    Ok(())
}

/// 单字符 → (key, code, windowsVirtualKeyCode)。非 ASCII 且不在 US 布局标点表内的
/// 字符（如 `你`）code 为**空串**、vk 为 0，text 仍为该字符（见 key_text）：页面 JS 按
/// `event.key` 判键正常，按 `event.code` 判键会落空（`KeyboardEvent.code === ""`）。
fn char_to_key_info(ch: char) -> (String, String, i32) {
    match ch {
        '\n' | '\r' => ("Enter".to_string(), "Enter".to_string(), 13),
        '\t' => ("Tab".to_string(), "Tab".to_string(), 9),
        ' ' => (" ".to_string(), "Space".to_string(), 32),
        _ => {
            let key = ch.to_string();
            if ch.is_ascii_alphabetic() {
                // For letters the Windows VK code equals the uppercase ASCII value.
                let upper = ch.to_ascii_uppercase();
                let code = format!("Key{}", upper);
                let key_code = upper as i32;
                (key, code, key_code)
            } else if ch.is_ascii_digit() {
                let code = format!("Digit{}", ch);
                let key_code = ch as i32;
                (key, code, key_code)
            } else {
                let (code, key_code) = punctuation_key_info(ch);
                (key, code.to_string(), key_code)
            }
        }
    }
}

/// Return the DOM `KeyboardEvent.code` value and Windows virtual-key code for
/// a punctuation / symbol character assuming a US keyboard layout.
///
/// The Windows virtual-key codes (VK_OEM_*) differ from ASCII values for
/// punctuation.  Using the raw ASCII code would misidentify characters – e.g.
/// '.' (ASCII 46) collides with VK_DELETE (0x2E = 46), causing the period to
/// be swallowed.
fn punctuation_key_info(ch: char) -> (&'static str, i32) {
    match ch {
        // VK_OEM_1 (0xBA = 186) — ";:" key on US layout
        ';' | ':' => ("Semicolon", 186),
        // VK_OEM_PLUS (0xBB = 187) — "=+" key
        '=' | '+' => ("Equal", 187),
        // VK_OEM_COMMA (0xBC = 188) — ",<" key
        ',' | '<' => ("Comma", 188),
        // VK_OEM_MINUS (0xBD = 189) — "-_" key
        '-' | '_' => ("Minus", 189),
        // VK_OEM_PERIOD (0xBE = 190) — ".>" key
        '.' | '>' => ("Period", 190),
        // VK_OEM_2 (0xBF = 191) — "/?" key
        '/' | '?' => ("Slash", 191),
        // VK_OEM_3 (0xC0 = 192) — "`~" key
        '`' | '~' => ("Backquote", 192),
        // VK_OEM_4 (0xDB = 219) — "[{" key
        '[' | '{' => ("BracketLeft", 219),
        // VK_OEM_5 (0xDC = 220) — "\\|" key
        '\\' | '|' => ("Backslash", 220),
        // VK_OEM_6 (0xDD = 221) — "]}" key
        ']' | '}' => ("BracketRight", 221),
        // VK_OEM_7 (0xDE = 222) — "'\""" key
        '\'' | '"' => ("Quote", 222),
        _ => ("", 0),
    }
}

/// Return the `text` value that CDP `Input.dispatchKeyEvent` needs on the
/// `keyDown` event so that Chrome performs the default action for the key.
/// For example Enter needs `"\r"` to actually submit a form, and Tab needs
/// `"\t"` to move focus.  Non-printable / navigation keys return `None`.
fn key_text(key_name: &str) -> Option<String> {
    match key_name {
        "Enter" => Some("\r".to_string()),
        "Tab" => Some("\t".to_string()),
        " " => Some(" ".to_string()),
        _ => {
            // Single printable characters carry themselves as text（按 Unicode
            // 标量计：多字节单字符同样是单字符，与 named_key_info 对称）。
            if key_name.chars().count() == 1 {
                Some(key_name.to_string())
            } else {
                None
            }
        }
    }
}

fn named_key_info(key: &str) -> (String, String, i32) {
    match key.to_lowercase().as_str() {
        "enter" | "return" => ("Enter".to_string(), "Enter".to_string(), 13),
        "tab" => ("Tab".to_string(), "Tab".to_string(), 9),
        "escape" | "esc" => ("Escape".to_string(), "Escape".to_string(), 27),
        "backspace" => ("Backspace".to_string(), "Backspace".to_string(), 8),
        "delete" => ("Delete".to_string(), "Delete".to_string(), 46),
        "arrowup" | "up" => ("ArrowUp".to_string(), "ArrowUp".to_string(), 38),
        "arrowdown" | "down" => ("ArrowDown".to_string(), "ArrowDown".to_string(), 40),
        "arrowleft" | "left" => ("ArrowLeft".to_string(), "ArrowLeft".to_string(), 37),
        "arrowright" | "right" => ("ArrowRight".to_string(), "ArrowRight".to_string(), 39),
        "home" => ("Home".to_string(), "Home".to_string(), 36),
        "end" => ("End".to_string(), "End".to_string(), 35),
        "pageup" => ("PageUp".to_string(), "PageUp".to_string(), 33),
        "pagedown" => ("PageDown".to_string(), "PageDown".to_string(), 34),
        "space" | " " => (" ".to_string(), "Space".to_string(), 32),
        "f1" => ("F1".to_string(), "F1".to_string(), 112),
        "f2" => ("F2".to_string(), "F2".to_string(), 113),
        "f3" => ("F3".to_string(), "F3".to_string(), 114),
        "f4" => ("F4".to_string(), "F4".to_string(), 115),
        "f5" => ("F5".to_string(), "F5".to_string(), 116),
        "f6" => ("F6".to_string(), "F6".to_string(), 117),
        "f7" => ("F7".to_string(), "F7".to_string(), 118),
        "f8" => ("F8".to_string(), "F8".to_string(), 119),
        "f9" => ("F9".to_string(), "F9".to_string(), 120),
        "f10" => ("F10".to_string(), "F10".to_string(), 121),
        "f11" => ("F11".to_string(), "F11".to_string(), 122),
        "f12" => ("F12".to_string(), "F12".to_string(), 123),
        _ => {
            if key.chars().count() == 1 {
                let ch = key.chars().next().unwrap();
                char_to_key_info(ch)
            } else {
                (key.to_string(), key.to_string(), 0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify that `char_to_key_info` returns the correct (key, code,
    /// windowsVirtualKeyCode) triple for every character in Playwright's
    /// USKeyboardLayout.  The expected values below are taken verbatim from
    /// playwright-core/lib/server/usKeyboardLayout.js so that any drift from
    /// Playwright's behaviour is caught immediately.
    #[test]
    fn test_char_to_key_info_matches_playwright_layout() {
        // (character, expected_code, expected_vk_code)
        let cases: &[(char, &str, i32)] = &[
            // Letters – VK code must equal the uppercase ASCII value.
            ('a', "KeyA", 65),
            ('z', "KeyZ", 90),
            ('A', "KeyA", 65),
            // Digits
            ('0', "Digit0", 48),
            ('9', "Digit9", 57),
            // Punctuation – these are the values from Playwright's layout.
            // The bug that prompted this test sent '.' as VK 46 (= VK_DELETE).
            ('.', "Period", 190),
            (',', "Comma", 188),
            ('/', "Slash", 191),
            (';', "Semicolon", 186),
            ('\'', "Quote", 222),
            ('[', "BracketLeft", 219),
            (']', "BracketRight", 221),
            ('\\', "Backslash", 220),
            ('`', "Backquote", 192),
            ('-', "Minus", 189),
            ('=', "Equal", 187),
            // Shifted variants produced by the same physical keys.
            ('>', "Period", 190),
            ('<', "Comma", 188),
            ('?', "Slash", 191),
            (':', "Semicolon", 186),
            ('"', "Quote", 222),
            ('{', "BracketLeft", 219),
            ('}', "BracketRight", 221),
            ('|', "Backslash", 220),
            ('~', "Backquote", 192),
            ('_', "Minus", 189),
            ('+', "Equal", 187),
            // Whitespace / control
            (' ', "Space", 32),
            ('\n', "Enter", 13),
            ('\t', "Tab", 9),
        ];

        for &(ch, expected_code, expected_vk) in cases {
            let (key, code, vk) = char_to_key_info(ch);
            assert_eq!(
                code, expected_code,
                "char {:?}: expected code {:?}, got {:?}",
                ch, expected_code, code
            );
            assert_eq!(
                vk, expected_vk,
                "char {:?}: expected VK {}, got {} (ASCII would be {})",
                ch, expected_vk, vk, ch as i32
            );
            // key should be the character itself (except control chars).
            if !ch.is_control() {
                assert_eq!(key, ch.to_string(), "char {:?}: key mismatch", ch);
            }
        }
    }

    /// Regression test: period must NEVER map to VK 46 (VK_DELETE).
    #[test]
    fn test_period_is_not_vk_delete() {
        let (_, _, vk) = char_to_key_info('.');
        assert_ne!(
            vk, 46,
            "Period must not use VK code 46 (VK_DELETE); expected 190 (VK_OEM_PERIOD)"
        );
        assert_eq!(vk, 190);
    }

    /// Characters outside the US keyboard layout should return (key, "", 0)
    /// so that `type_text` falls back to `Input.insertText`.
    #[test]
    fn test_unmapped_chars_return_zero_keycode() {
        for ch in ['@', '#', '$', '%', '^', '&', '*', '(', ')', '€', '£', '你'] {
            let (key, code, vk) = char_to_key_info(ch);
            assert_eq!(
                code, "",
                "char {:?}: unmapped char should have empty code, got {:?}",
                ch, code
            );
            assert_eq!(
                vk, 0,
                "char {:?}: unmapped char should have VK 0, got {}",
                ch, vk
            );
            assert_eq!(key, ch.to_string());
        }
    }

    #[test]
    fn click_phase_walks_move_press_release_for_each_click() {
        let spec = ClickSpec {
            button: MouseButton::Right,
            count: 2,
            modifiers: Modifiers::parse_list("ctrl+shift").unwrap(),
        };
        let mut phases = Vec::new();
        let mut phase = Some(ClickPhase::Move);
        while let Some(current) = phase {
            phases.push(current);
            phase = current.next(&spec);
        }
        assert_eq!(
            phases,
            [
                ClickPhase::Move,
                ClickPhase::Press(1),
                ClickPhase::Release(1),
                ClickPhase::Press(2),
                ClickPhase::Release(2),
            ]
        );

        let press = ClickPhase::Press(2).event(&spec, 10.0, 20.0);
        assert_eq!(press.event_type, "mousePressed");
        assert_eq!(press.button.as_deref(), Some("right"));
        assert_eq!(press.buttons, Some(2));
        assert_eq!(press.click_count, Some(2));
        assert_eq!(press.modifiers, Some(10));
    }

    #[test]
    fn test_key_text_returns_correct_text_for_special_keys() {
        assert_eq!(key_text("Enter"), Some("\r".to_string()));
        assert_eq!(key_text("Tab"), Some("\t".to_string()));
        assert_eq!(key_text(" "), Some(" ".to_string()));
        // Single printable characters carry themselves.
        assert_eq!(key_text("a"), Some("a".to_string()));
        assert_eq!(key_text("Z"), Some("Z".to_string()));
        // Non-printable named keys return None.
        assert_eq!(key_text("Escape"), None);
        assert_eq!(key_text("ArrowUp"), None);
        assert_eq!(key_text("Backspace"), None);
        assert_eq!(key_text("Delete"), None);
    }

    /// F 键（上游缺失）：vk = 112..=123，code 与 key 同为 "F<n>"；不带 text。
    #[test]
    fn test_named_key_info_function_keys_carry_windows_vk() {
        for (i, n) in (1..=12).enumerate() {
            let (key, code, vk) = named_key_info(&format!("f{n}"));
            assert_eq!(key, format!("F{n}"));
            assert_eq!(code, format!("F{n}"));
            assert_eq!(vk, 112 + i as i32);
        }
        assert_eq!(named_key_info("F5").2, 116, "大小写不敏感");
        assert_eq!(key_text("F5"), None, "功能键不带 text");
    }

    /// 多字节单字符（press 你）：按 Unicode 标量计为单字符，key_text 必须给出
    /// 该字符（此前 UTF-8 字节数判定 → None → 不产生任何字符）。
    #[test]
    fn test_multibyte_single_char_is_a_single_key_with_text() {
        let (key, code, vk) = named_key_info("你");
        assert_eq!((key.as_str(), code.as_str(), vk), ("你", "", 0));
        assert_eq!(key_text("你"), Some("你".to_string()));
        assert_eq!(key_text("é"), Some("é".to_string()));
        // 多字符仍不是单键
        assert_eq!(key_text("ab"), None);
    }

    /// N-01：check/uncheck 的 DOM click 回退判据——not visible 与 outside the viewport
    /// （kit `not_actionable_error` 文案）均回退；disabled 与遮挡文案不得被吞。
    #[test]
    fn checkbox_dom_click_fallback_covers_not_visible_and_outside_viewport_only() {
        let fallback = |reason: &str| {
            checkbox_click_falls_back_to_dom(&format!(
                "Element '#cb' is {reason}, so the click would not reach it"
            ))
        };
        assert!(fallback("not visible"), "display:none 的原生 input 走 DOM click");
        assert!(
            fallback("outside the viewport"),
            "滚不进视口的目标走 DOM click（此前被 422 拦截，N-01）"
        );
        assert!(
            !fallback("disabled"),
            "disabled 的 DOM click 同样无效，必须 422 原样传播"
        );
        assert!(
            !checkbox_click_falls_back_to_dom(
                "Element '#cb' is covered by <div> at its click point, so the input would land on that element instead."
            ),
            "遮挡文案不回退（409 语义不变）"
        );
        assert!(
            !checkbox_click_falls_back_to_dom("Element not found: #cb"),
            "not found 文案不回退"
        );
    }

    struct RecordingConn {
        calls: std::sync::Arc<std::sync::Mutex<Vec<(String, Value, Option<String>)>>>,
    }

    impl crate::infrastructure::cdp::page_cdp::PageCdp for RecordingConn {
        fn send_value<'a>(
            &'a self,
            method: &'a str,
            params: Value,
            session_id: Option<&'a str>,
        ) -> crate::infrastructure::cdp::page_cdp::PageCdpFuture<'a> {
            let calls = std::sync::Arc::clone(&self.calls);
            let method = method.to_string();
            let sid = session_id.map(str::to_string);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params, sid));
                Ok(Value::Null)
            })
        }
    }

    /// check 路径收尾：click 返回 pending_release 时必须补发 mouseReleased，
    /// 且保留坐标返回值；无 pending_release 时不发多余命令。
    #[tokio::test]
    async fn check_settles_pending_release_after_dialog_interrupted_click() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (bus, _) = tokio::sync::broadcast::channel(8);
        let client = CdpClient::new(
            std::sync::Arc::new(RecordingConn { calls: std::sync::Arc::clone(&calls) }),
            bus,
        );
        let result = ClickResult {
            position: (12.5, 34.5),
            dialog_opened: true,
            pending_release: Some(PendingRelease {
                session_id: "S1".into(),
                x: 12.5,
                y: 34.5,
                button: MouseButton::Left,
                click_count: 1,
                modifiers: Modifiers::default(),
            }),
            x: 12.5,
            y: 34.5,
            button_pressed: true,
        };
        let (pos, dialog) = settle_check_click(&client, result).await.unwrap();
        assert_eq!(pos, (12.5, 34.5));
        assert!(dialog, "dialog_opened 必须随返回值回传（工具层文案披露）");
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "应补发一条 mouseReleased: {recorded:?}");
        assert_eq!(recorded[0].0, "Input.dispatchMouseEvent");
        assert_eq!(recorded[0].1["type"], "mouseReleased");
        assert_eq!(recorded[0].1["buttons"], 0);
        assert_eq!(recorded[0].2.as_deref(), Some("S1"));

        // 无 pending_release：不发任何命令
        let clean = ClickResult { position: (1.0, 2.0), ..Default::default() };
        let (pos, dialog) = settle_check_click(&client, clean).await.unwrap();
        assert_eq!(pos, (1.0, 2.0));
        assert!(!dialog, "无对话框时不误报 dialog_opened");
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    /// 源码守卫：check / uncheck 的 click 结果必须走 settle_check_click（不回退为
    /// 只取 result.position 丢弃 pending_release）。
    #[test]
    fn check_and_uncheck_route_click_result_through_settle() {
        let src = include_str!("interaction.rs");
        let check_start = src.find("pub async fn check(").unwrap();
        let uncheck_start = src.find("pub async fn uncheck(").unwrap();
        let helper_start = src.find("async fn settle_check_click(").unwrap();
        let check_body = &src[check_start..uncheck_start];
        let uncheck_end = src[uncheck_start..].find("fn checkbox_click_falls_back_to_dom").unwrap() + uncheck_start;
        let uncheck_body = &src[uncheck_start..uncheck_end];
        assert!(helper_start < check_start);
        assert!(check_body.contains("settle_check_click(client, result)"), "check 必须处理 pending_release");
        assert!(uncheck_body.contains("settle_check_click(client, result)"), "uncheck 必须处理 pending_release");
        assert!(!check_body.contains("position = Some(result.position)"), "不得丢弃 ClickResult 收尾");
        assert!(!uncheck_body.contains("position = Some(result.position)"), "不得丢弃 ClickResult 收尾");
    }
}
