use super::cdp_send;
use crate::application::browser_kit::recording;
use crate::application::page_service::dialogs::on_dialog_opening;
use crate::application::page_service::downloads::{on_download_begin, on_download_progress};
use crate::application::page_service::intercept::on_request_paused;
use crate::application::page_service::maps::{agent_rules_of, ensure_journal_home, sync_fetch_enable};
use crate::application::page_service::snap::reset_sheet_registry;
use crate::application::page_service::state::{ProfilerState, Watched};
use crate::domain::page_control::{DialogBuffer, DialogInfo};
use crate::infrastructure::cdp::page_cdp::{PageCdp, SharedPageConn};
use crate::infrastructure::cdp::session::release_parked;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc::UnboundedReceiver;
// ============================================================================
// 2. watch_loop：事件消费
// ============================================================================

/// watcher 主循环：消费事件流直到通道关闭（= reader 结束 = 连接死亡，与
/// diagnostics 同信号）。退出时清理：连接槽置 None（仅当槽里仍是自己的
/// 连接）+ 从登记表移除（仅当仍是当前代且登记表仍指向本 Watched——双守卫
/// 防旧代误删新代状态：同 Watched 重建靠 generation，整体替换靠 ptr_eq）。
///
/// `my_conn` 持 **Weak**（F-E-10/F-E-16c）：连接的强引用只在槽位与在途
/// 命令手里。槽位被置 None（停滞自愈 / forget）后最后一个 Arc drop →
/// `CdpConnection::drop` abort reader → `tx` drop → `rx.recv()` None →
/// 本 loop 自然退场；若 loop 自己持 Arc，连接永远不会死、loop 永远不退。
/// 槽位身份核对改为 upgrade 后 ptr_eq（upgrade 失败 = 自己的连接已死，
/// 槽里必然不是自己，不清）。
pub(crate) async fn watch_loop(
    ins_id: String,
    registry: Arc<Mutex<HashMap<String, Arc<Watched>>>>,
    watched: Arc<Watched>,
    my_conn: std::sync::Weak<dyn PageCdp>,
    mut rx: UnboundedReceiver<Value>,
    gen: u64,
) {
    while let Some(event) = rx.recv().await {
        if watched.generation.load(Ordering::Relaxed) != gen {
            // 新一代已接管（断连后命令重建了连接）：本代即刻退场，
            // 状态与登记表归新一代所有，什么都不动
            return;
        }
        handle_event(&watched, &event).await;
        // 事件总线转发（browser_kit 订阅面）：在本代自己的事件处理后广播。
        // 无订阅者时 send 是廉价 no-op；Lagged 由订阅者自行消化
        if let Some(ev) = crate::application::browser_kit::cdp_event_from_frame(&event) {
            let _ = watched.event_bus.send(ev);
        }
    }
    // 核对与置空必须在同一锁窗口内：分两次加锁的话，中间若 establish 装入了
    // 新连接，会被本 loop 误清
    let mine = my_conn.upgrade();
    let mut slot = watched.conn.lock().unwrap();
    if mine.is_some_and(|m| slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &m))) {
        *slot = None;
    }
    drop(slot);
    if watched.generation.load(Ordering::Relaxed) == gen {
        let mut map = registry.lock().unwrap();
        if map
            .get(&ins_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, &watched))
        {
            map.remove(&ins_id);
        }
    }
}

/// 单事件分派。flatten 模式：session 维度事件在顶层带 sessionId。
pub(crate) async fn handle_event(watched: &Watched, event: &Value) {
    let Some(method) = event.get("method").and_then(Value::as_str) else {
        return;
    };
    // 借用而非 clone：录制期 screencast 帧（~30fps × 数百 KB）等本层不处理
    // 的事件占绝大多数，match 前无条件 clone 是纯浪费；各分支只读，需要
    // owned 时在分支内局部 clone（F-E-13）。广播侧 cdp_event_from_frame 仍
    // 做一次 clone。
    const NULL: Value = Value::Null;
    let params = event.get("params").unwrap_or(&NULL);
    match method {
        // attach 映射 + OOPIF 帧登记
        "Target.attachedToTarget" => on_attached(watched, &params).await,
        "Target.detachedFromTarget" => on_detached(watched, &params),
        "Target.targetDestroyed" => {
            if let Some(tid) = params.get("targetId").and_then(Value::as_str) {
                drop_target(watched, tid);
            }
        }
        "Page.javascriptDialogOpening" => {
            if let Some(sid) = event.get("sessionId").and_then(Value::as_str) {
                on_dialog_opening(watched, sid, &params).await;
            }
        }
        // 导航命令族（navigate/reload/back/forward）的加载信号：等待者在命令
        // 发送前登记（见 register_load_waiter），load 事件到达即放行该 tab 全部
        // 等待者。Page.enable 在 attach 时已发（on_attached），事件必然可达。
        "Page.loadEventFired" => {
            if let Some(tid) = tab_of_session(watched, event) {
                if let Some(waiters) = watched.load_waiters.lock().unwrap().remove(&tid) {
                    for tx in waiters {
                        let _ = tx.send(());
                    }
                }
            }
        }
        // hover 扫描的样式表登记：CSS.enable（on_attached）后 Chrome 回放/增量
        // 推送 styleSheetAdded；Removed 按表撤销。读取侧才过滤 origin/disabled。
        // 扩展注入表（sourceURL 以 chrome-extension:// 开头）登记即排除：对
        // 页面 hover 语义无贡献，且取文本不稳定（真机复测：混入 regular 扫描
        // 会恒触发 truncated，狼来了效应压死 skipped）。
        "CSS.styleSheetAdded" => {
            if let Some(tid) = tab_of_session(watched, event) {
                let Some(header) = params.get("header") else {
                    return;
                };
                let (Some(id), Some(origin)) = (
                    header.get("styleSheetId").and_then(Value::as_str),
                    header.get("origin").and_then(Value::as_str),
                ) else {
                    return;
                };
                let source_url = header
                    .get("sourceURL")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if source_url.starts_with("chrome-extension://") {
                    tracing::debug!(
                        "[page] tab {tid} 跳过扩展样式表 {id}（sourceURL={source_url}，origin={origin}）"
                    );
                    return;
                }
                let disabled = header
                    .get("disabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                watched
                    .sheets
                    .lock()
                    .unwrap()
                    .entry(tid)
                    .or_default()
                    .insert(id.to_string(), (origin.to_string(), disabled));
            }
        }
        "CSS.styleSheetRemoved" => {
            if let Some(tid) = tab_of_session(watched, event) {
                if let Some(id) = params.get("styleSheetId").and_then(Value::as_str) {
                    if let Some(m) = watched.sheets.lock().unwrap().get_mut(&tid) {
                        m.remove(id);
                    }
                }
            }
        }
        // Fetch 拦截决策：requestPaused 在**事件流内**决策并回——
        // on_request_paused 不碰 per-instance 命令串行锁（watch_loop 天然不持
        // 锁），拦截响应命令走 conn 并发 send，与 in-flight 工具命令互不阻塞；
        // 否则规则拦截会堵死全部 page 命令。
        "Fetch.requestPaused" => {
            if let Some(sid) = event.get("sessionId").and_then(Value::as_str) {
                on_request_paused(watched, sid, &params).await;
            }
        }
        // browser 级下载事件（无 session 维度，establish 时
        // setDownloadBehavior{eventsEnabled} 开启）：WillBegin 登记、
        // Progress 终态结算 + 等待者放行（同步登记，不发命令，不碰串行锁）
        "Browser.downloadWillBegin" => on_download_begin(watched, &params),
        "Browser.downloadProgress" => on_download_progress(watched, &params),
        // 仅根 frame（parentId 为空）才换主文档。refs 不主动失效
        //（durable refs：stale 由解析时 is_detached / AX 唯一匹配恢复判定产生）；
        // 帧表维护保留：根导航 = 新文档的旧子帧全部死亡（frameDetached 不保证
        // 补发，整表重建），子帧导航无事可做。
        "Page.frameNavigated" => {
            if let Some(tid) = tab_of_session(watched, event) {
                let fid = params
                    .pointer("/frame/id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let child_frame = params
                    .pointer("/frame/parentId")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.is_empty());
                if !child_frame {
                    // 换文档：Chrome 在文档销毁时不保证逐张发
                    // styleSheetRemoved（真机实测：导航后登记表残留死表，
                    // getStyleSheetText 报 No style sheet with given id found →
                    // hoverScan 恒 truncated）。新文档的表由 styleSheetAdded
                    // 重新登记（CSS 域 session 级持续有效）。
                    reset_sheet_registry(watched, &tid);
                    // 帧登记整体重建：新文档的 frameAttached/attach 会重登记。
                    // root 必须在清表**之后**写入——先写后清会让 root 随整表
                    // 删除丢失（root 恒 None：主帧发起的下载无 tab 归属）。
                    let mut tables = watched.frames.lock().unwrap();
                    tables.remove(&tid);
                    if !fid.is_empty() {
                        tables.entry(tid.clone()).or_default().root = Some(fid);
                    }
                }
            }
        }
        // OOPIF 帧树维护（主 frame session 事件）：attach 登记（含父链），
        // detach → 摘除登记（不标记 ref 失效，durable refs 自判）
        "Page.frameAttached" => {
            if let Some(tid) = tab_of_session(watched, event) {
                let (Some(fid), Some(parent)) = (
                    params.get("frameId").and_then(Value::as_str),
                    params.get("parentFrameId").and_then(Value::as_str),
                ) else {
                    return;
                };
                if fid.is_empty() {
                    return;
                }
                let orphan = watched.orphan_frame_sessions.lock().unwrap().remove(fid);
                let claimed_sid = {
                    let mut tables = watched.frames.lock().unwrap();
                    let table = tables.entry(tid).or_default();
                    let info = table.frames.entry(fid.to_string()).or_default();
                    info.parent_frame_id = Some(parent.to_string());
                    if let Some(sid) = orphan {
                        info.session_id = Some(sid.clone());
                        Some(sid)
                    } else {
                        None
                    }
                };
                // 孤儿会话拿到归属 tab：此前 attach 链按「空规则 + maps」武装过
                // Fetch，这里补一次当前 agent 规则 ∪ maps 的下发（握手未完则跳过）
                if let Some(sid) = claimed_sid {
                    let conn = watched.conn.lock().unwrap().clone();
                    if let Some(conn) = conn {
                        super::snap::resync_fetch_if_handshaken(watched, &conn, &sid).await;
                    }
                }
            }
        }
        "Page.frameDetached" => {
            if let Some(tid) = tab_of_session(watched, event) {
                if let Some(fid) = params.get("frameId").and_then(Value::as_str) {
                    if !fid.is_empty() {
                        drop_frame(watched, &tid, fid);
                    }
                }
            }
        }
        "Page.documentOpened" => {
            if let Some(tid) = tab_of_session(watched, event) {
                // document.open() 同样换文档：旧样式表全部销毁且
                // styleSheetRemoved 不保证补发（与根导航同一死表形态）——
                // 清登记 + 重开结算窗口，新表由 styleSheetAdded 重放。
                // refs 不主动失效（durable 语义）。
                reset_sheet_registry(watched, &tid);
            }
        }
        _ => {}
    }
}

/// 录制 capture session 判定：该 (targetId, sessionId) 是否属于当前
/// 录制的专属 capture session。两层：豁免表（attach 响应后登记，含 stop
/// 后 slot 已清的窗口——detach 事件消费式摘除）；kit owns_attachment
///（attach in-flight：Chrome 先发 attachedToTarget 再回 attach 响应，
/// 该窗口 slot 里只有 target_id 无 session_id，按 target 匹配）。
fn is_capture_session(watched: &Watched, tid: &str, sid: &str) -> bool {
    if watched.capture_sessions.lock().unwrap().contains_key(sid) {
        return true;
    }
    watched
        .recording
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|slot| recording::owns_attachment(&slot.state.capture_session, tid, sid))
}

/// attachedToTarget：type=page 建 targetId→sessionId 映射并补域 enable；
/// type=iframe 登记 OOPIF 帧会话（enable 复用同一套——fill/press/
/// eval 的 DOM/Runtime 命令将路由到 frame session）。best-effort：enable/
/// 探测失败只缺对应能力，不影响命令路径。
/// 已知边界：enable 链（含探测 + 逐域 enable + 根帧补登记）在
/// 事件流内串行 await，单域最坏 15s 超时、整链最坏分钟级——renderer 挂死时
/// 会拖住同实例其它 tab 的事件消费（对话框黄金窗口/intercept 放行延迟）。
/// 不改造为锁外 spawn：enable 与 tabs 登记的顺序性是路由正确性的前提，
/// 异步化引入的竞态面大于收益（diagnostics 侧同类问题已有独立注释）。
async fn on_attached(watched: &Watched, params: &Value) {
    let ty = params
        .pointer("/targetInfo/type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(tid) = params
        .pointer("/targetInfo/targetId")
        .and_then(Value::as_str)
    else {
        return;
    };
    let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    // attach 豁免（关键）：kit 录制对锚点 page target 建第二个 flattened
    // capture session（screencast 专属），其 attach 事件 type=page——不豁免会
    // 被 tabs.attach 原位覆写锚点 tab 的 session（后续命令全部路由到 capture
    // session，路由全乱）。两层判定见 is_capture_session。
    if is_capture_session(watched, tid, sid) {
        return;
    }
    let Some(conn) = watched.conn.lock().unwrap().clone() else {
        return;
    };
    match ty {
        "page" => {
            watched.tabs.lock().unwrap().attach(tid, sid);
            enable_session_domains(watched, &conn, tid, sid, true).await;
        }
        // OOPIF：targetId == frameId（Chrome 不变式）。归属 tab 未知
        // 时先存孤儿会话（frameAttached 到达时认领）；enable 照发——frame
        // session 的 Page/DOM 域是 fill/press 跨 frame 的命令通道
        "iframe" => {
            let owner_tab = {
                let mut tables = watched.frames.lock().unwrap();
                let mut owner = None;
                for (tab_tid, table) in tables.iter_mut() {
                    if let Some(info) = table.frames.get_mut(tid) {
                        info.session_id = Some(sid.to_string());
                        owner = Some(tab_tid.clone());
                        break;
                    }
                }
                owner
            };
            // 事件流可能尚未带出该帧的归属（frameAttached 缺失/晚到，真机实测
            // 新 OOPIF 先 attachedToTarget 时常见）：不认领会让本会话在链尾按
            // 「空 agent 规则 + maps」武装 Fetch，且 requestPaused 记录因归属
            // 未知被丢弃。先做归属判定并把 session_id 落帧表，再走 enable 链。
            let owner_tab = match owner_tab {
                Some(tab) => Some(tab),
                None => {
                    let tabs_snapshot: Vec<(String, String)> =
                        watched.tabs.lock().unwrap().rows.clone();
                    if tabs_snapshot.len() == 1 {
                        // 单 tab 快路径：唯一 page tab 必为其宿主
                        let tab_tid = tabs_snapshot[0].0.clone();
                        let mut tables = watched.frames.lock().unwrap();
                        let table = tables.entry(tab_tid.clone()).or_default();
                        table
                            .frames
                            .entry(tid.to_string())
                            .or_default()
                            .session_id = Some(sid.to_string());
                        Some(tab_tid)
                    } else if tabs_snapshot.is_empty() {
                        None
                    } else {
                        // 多 tab：用 DOM.getFrameOwner 探测宿主文档（哪条候选会话
                        // 认领成功即该 tab）；探测期页面导航等失败 → 退回孤儿登记
                        let mut candidates: Vec<(String, Option<String>, String)> = Vec::new();
                        let frames_snapshot: Vec<(String, Vec<(String, String)>)> = watched
                            .frames
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|(tab, table)| {
                                (
                                    tab.clone(),
                                    table
                                        .frames
                                        .iter()
                                        .filter_map(|(fid, info)| {
                                            info.session_id.clone().map(|s| (fid.clone(), s))
                                        })
                                        .collect(),
                                )
                            })
                            .collect();
                        for (tab_tid, page_sid) in &tabs_snapshot {
                            candidates.push((tab_tid.clone(), None, page_sid.clone()));
                            if let Some((_, known)) =
                                frames_snapshot.iter().find(|(t, _)| t == tab_tid)
                            {
                                for (fid, fsid) in known {
                                    candidates.push((tab_tid.clone(), Some(fid.clone()), fsid.clone()));
                                }
                            }
                        }
                        let mut claimed = None;
                        for (tab_tid, host_frame, cand_sid) in candidates {
                            if let Ok(r) = cdp_send(
                                &conn,
                                "DOM.getFrameOwner",
                                json!({ "frameId": tid }),
                                Some(&cand_sid),
                            )
                            .await
                            {
                                if let Some(bni) = r.get("backendNodeId").and_then(Value::as_i64) {
                                    let mut tables = watched.frames.lock().unwrap();
                                    let table = tables.entry(tab_tid.clone()).or_default();
                                    let info = table.frames.entry(tid.to_string()).or_default();
                                    info.session_id = Some(sid.to_string());
                                    info.owner_backend_node_id = Some(bni);
                                    if info.parent_frame_id.is_none() {
                                        info.parent_frame_id = host_frame;
                                    }
                                    claimed = Some(tab_tid);
                                    break;
                                }
                            }
                        }
                        claimed
                    }
                }
            };
            let owner_tab = match owner_tab {
                Some(tab) => tab,
                None => {
                    watched
                        .orphan_frame_sessions
                        .lock()
                        .unwrap()
                        .insert(tid.to_string(), sid.to_string());
                    String::new()
                }
            };
            enable_session_domains(watched, &conn, &owner_tab, sid, false).await;
        }
        _ => {}
    }
}

/// per-session 域启用（page 与 iframe attach 共用）：
/// 启动挂起释放先行 → 对话框盲探测（悬挂对话框时唯一不被阻塞的命令）→ Page/DOM/CSS
/// enable → session 级 setAutoAttach → 根帧补登记 → **最后**才武装代理套组的 Fetch。
/// `is_page`：仅 page target 记 css_since（hover 结算窗口起点）并补登记根帧
/// （下载归属）——frame target 不记（hover 扫描不进 frame，其样式表事件无 tab 可归属）。
pub(crate) async fn enable_session_domains(
    watched: &Watched,
    conn: &SharedPageConn,
    tid: &str,
    sid: &str,
    is_page: bool,
) {
    // 握手第一步：解除启动挂起（infrastructure/cdp/session.rs）。必须先于盲探测
    // 与 Page/DOM/CSS.enable：popup 被挂起时这些命令逐个挂到 15s 超时，串行事件
    // 泵被拖住分钟级——正是 on_attached「已知边界」描述的病灶之一。frame 会话
    // 同样下发（no-op，一条链路一种顺序）。
    if let Err(e) = release_parked(conn.as_ref(), sid).await {
        tracing::debug!("[page] session {sid} runIfWaitingForDebugger 未生效（忽略）: {e}");
    }
    // 盲探测必须**先于** enable 发出——对话框悬挂时唯一不被 renderer
    // 阻塞的命令就是 handleJavaScriptDialog（Page/Runtime.enable 等都会挂起
    // 至超时）；若 alert 挂着，先探测 accept 再 enable 才能全部成功。探测
    // 与常规事件驱动路径互不干扰（无对话框时 -32602 静默）。frame 会话
    // 归属未知（孤儿）时跳过：无 tid 可归档，frame 内 alert 走事件驱动。
    if !tid.is_empty() {
        probe_reconnected_dialog(watched, conn, tid, sid).await;
    }
    // CSS.enable 与 Page/DOM 同点位：hover 扫描的 styleSheetAdded 回放从
    // attach 起积累（snap 时按需 enable 无法同步拿到回放——事件异步，注册
    // 表会是空）。成功时刻入 css_since：hover 扫描的结算窗口以此为起点。
    let mut css_enabled = false;
    for method in ["Page.enable", "DOM.enable", "CSS.enable"] {
        let ok = match cdp_send(conn, method, json!({}), Some(sid)).await {
            Ok(_) => true,
            Err(e) => {
                tracing::debug!("[page] session {sid} {method} 失败: {e}");
                false
            }
        };
        if method == "CSS.enable" {
            css_enabled = ok;
        }
    }
    // session 级 auto-attach：browser 级 setAutoAttach 只覆盖顶层
    // target，OOPIF（type=iframe）的 attachedToTarget 由 page/帧 session 自己
    // 的 autoAttach 产生（flatten：事件发到父 session，params.sessionId =
    // 新帧会话——on_attached 按 params 处理，天然兼容）。帧会话同样下发，
    // 支持嵌套 iframe。best-effort：失败只缺帧能力，不影响主路径。
    // （真机矩阵：session 级 autoAttach 本身不触发 Chrome 158 的启动暂停；
    // 暂停的解除统一由本函数首条的 release 保证。）
    if let Err(e) = cdp_send(
        conn,
        "Target.setAutoAttach",
        json!({ "autoAttach": true, "flatten": true, "waitForDebuggerOnStart": false }),
        Some(sid),
    )
    .await
    {
        tracing::debug!("[page] session {sid} 级 setAutoAttach 失败: {e}");
    }
    if css_enabled && is_page {
        watched
            .css_since
            .lock()
            .unwrap()
            .insert(tid.to_string(), Instant::now());
    }
    // 根帧补登记（仅 page 会话）：`frames[tid].root` 平日只在根帧
    // frameNavigated 时写入，attach 前已加载完成的 tab、以及导航触发下载
    // （下载不产生 frameNavigated）的 tab 都没有 root → 主帧发起的下载归属不到
    // tab（记录 tab:null，download-wait/downloads 的按 tab 过滤退化为不过滤）。
    // 这里向帧树要一次根帧 id，仅在 root 尚未登记时写入（不覆盖已有——根导航
    // 重建的表以 frameNavigated 为准）。best-effort：失败只 debug 日志。
    if is_page && !tid.is_empty() {
        register_root_frame(watched, conn, tid, sid).await;
    }
    // Fetch 拦截随 session 建立武装（新 tab / 重连 / 按需 attach 的帧会话同一入口）：
    // 下发的 patterns = 归属 tab 的 agent 规则 ∪ 实例 maps（与 intercept_set /
    // push_maps 同源并集）——新加入的 iframe 也继承该 tab 已设的拦截规则。
    // **不变量：Fetch.enable 必须是本链的最后一条命令，不得提前到任何 renderer 依赖
    // 命令（Page/DOM/CSS.enable、Page.getFrameTree）之前。** 会话正处在导航中时
    // （重启后恢复的标签、release 后的 popup、新 tab 的首个导航），Fetch 一武装其
    // document / 子资源请求即被 pause，renderer 在文档提交前不处理 inspector 命令 →
    // 这些命令逐个挂到 15s 超时，而能解开 pause 的 Fetch.requestPaused 又排在本串行
    // 事件循环之后——自锁 15s × 标签数（真机 restart 实测：恢复标签挂起、新开 tab
    // 13～28s 内不可寻址）。失败只 warn：该会话请求不经映射/拦截，不阻塞 attach 链。
    // 代价：武装前（毫秒级）已发出的请求逃逸——但 Target.createTarget 的首个 document
    // 本就早于 attachedToTarget，逃逸不是本顺序引入的，不构成劣化。
    // 先标记握手完成、再读状态：push_maps 反向「先写状态、再读标记」，两边任意交错下
    // 每个 session 至少武装一次；标记若放在读状态之后，中间窗口会让该 session 两头落空
    watched.handshake_done.lock().unwrap().insert(sid.to_string());
    // 锁内 clone 出 Arc 再放锁（锁内不 await 的模块纪律；if let 直接持临时 guard 会跨 await）
    let maps = watched.proxy_maps.lock().unwrap().clone();
    let agent_rules = agent_rules_of(watched, sid);
    if maps.is_some() || !agent_rules.is_empty() {
        match sync_fetch_enable(conn, sid, &agent_rules, maps.as_deref()).await {
            Ok(_) if !tid.is_empty() => ensure_journal_home(watched, tid),
            Ok(_) => {}
            Err(e) => tracing::warn!(
                "[page] session {sid} 下发 Fetch patterns 失败（该会话请求不经映射/拦截）: {e}"
            ),
        }
    }
}

/// attach 时补登记根帧：`Page.getFrameTree` 取 `frameTree.frame.id`，当
/// `frames[tid].root` 尚为空时写入。不覆盖已有登记；命令失败/响应形态异常
/// 一律静默（best-effort，归属仍可能未知——记录诚实留 tab:null）。
async fn register_root_frame(
    watched: &Watched,
    conn: &SharedPageConn,
    tid: &str,
    sid: &str,
) {
    let resp = match cdp_send(conn, "Page.getFrameTree", json!({}), Some(sid)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("[page] tab {tid} attach 后 Page.getFrameTree 失败（root 未补登记）: {e}");
            return;
        }
    };
    let Some(fid) = resp.pointer("/frameTree/frame/id").and_then(Value::as_str) else {
        tracing::debug!("[page] tab {tid} Page.getFrameTree 响应无 frameTree.frame.id（root 未补登记）");
        return;
    };
    if fid.is_empty() {
        return;
    }
    let mut tables = watched.frames.lock().unwrap();
    let table = tables.entry(tid.to_string()).or_default();
    if table.root.is_none() {
        table.root = Some(fid.to_string());
    }
}

/// 重连对话框盲探测：CDP 断连重连后**不重播** javascriptDialogOpening——
/// 重连前已挂着的 JS 对话框对 PageService 失明（无事件可驱动
/// [`on_dialog_opening`]，该 tab 的全部 CDP 命令被阻塞至超时、永久卡死）。
/// 故每个新 page session 在 Page.enable 后盲发一次 handleJavaScriptDialog
///（accept）充当探测：
/// - 成功 = 真有挂着的历史对话框，已被本探测接管——无事件参数可得，用保守
///   默认构造 DialogInfo（type=alert、message 固定文案）入缓冲，sequence 随
///   [`DialogBuffer::record`] 顺延；
/// - 失败（无对话框时 Chrome 回 -32602 No dialog is showing，或其他错误）→
///   debug 日志静默忽略（首连/无对话框的常态路径，不 Warning 刷屏）。
async fn probe_reconnected_dialog(watched: &Watched, conn: &SharedPageConn, tid: &str, sid: &str) {
    match cdp_send(
        conn,
        "Page.handleJavaScriptDialog",
        json!({ "accept": true }),
        Some(sid),
    )
    .await
    {
        Ok(_) => {
            tracing::debug!("[page] session {sid} 探测接管了重连前挂着的历史对话框（tab {tid}）");
            watched
                .dialogs
                .lock()
                .unwrap()
                .entry(tid.to_string())
                .or_insert_with(|| DialogBuffer::new(tid.to_string()))
                .record(DialogInfo {
                    r#type: "alert".to_string(),
                    message: "reconnected dialog (auto-accepted)".to_string(),
                    url: None,
                    default_prompt: None,
                    has_browser_handler: None,
                });
        }
        Err(e) => {
            tracing::debug!("[page] session {sid} 无挂着的历史对话框（探测静默）: {e}");
        }
    }
}

/// detachedFromTarget / targetDestroyed 的共同清理：page target → 整 tab
/// 摘除（映射 + RefMap / DialogBuffer / load 等待者一起删——会话已死，
/// 状态随之作废；等待中的导航命令各自走到自己的超时分支）；
/// frame target → 摘除该帧登记并把帧内 ref 条目一并作废（帧已死，帧内
/// backendNodeId 属于已销毁的渲染上下文，留在表里会回退主会话解析）。
pub(crate) fn drop_target(watched: &Watched, tid: &str) {
    if watched.tabs.lock().unwrap().contains_target(tid) {
        drop_tab(watched, tid);
        return;
    }
    let mut removed = false;
    {
        let mut tables = watched.frames.lock().unwrap();
        for (_tab_tid, table) in tables.iter_mut() {
            if table.frames.remove(tid).is_some() {
                removed = true;
                break;
            }
        }
    }
    // 帧登记了才清 ref（未登记的孤儿帧本就没有 ref 条目；墓碑留给解析
    // 链报 stale）
    if removed {
        for refs in watched.refs.lock().unwrap().values_mut() {
            refs.remove_frame(tid);
        }
    }
    watched.orphan_frame_sessions.lock().unwrap().remove(tid);
}

/// 摘除单个 OOPIF 帧登记（frameDetached / drop_target 共用）：帧表摘除 +
/// 帧内 ref 条目一并清理。不清会让帧内 @eN 解析时落回主 page session（
/// 跨域 backendNodeId 丢给主进程 DOM agent 会撞号点到主文档同号元素）
fn drop_frame(watched: &Watched, tab_tid: &str, fid: &str) {
    watched
        .frames
        .lock()
        .unwrap()
        .get_mut(tab_tid)
        .map(|t| t.frames.remove(fid));
    if let Some(refs) = watched.refs.lock().unwrap().get_mut(tab_tid) {
        refs.remove_frame(fid);
    }
}

fn on_detached(watched: &Watched, params: &Value) {
    let tid = params.get("targetId").and_then(Value::as_str);
    let sid = params.get("sessionId").and_then(Value::as_str);
    if let Some(s) = sid {
        watched.handshake_done.lock().unwrap().remove(s);
    }
    // detach 豁免：capture session 的 detachedFromTarget 带**锚点 targetId**
    //（capture session 挂在同一 page target 上）——不豁免会被 drop_target
    // 当作锚点 tab 关闭误删整 tab。豁免表按 sessionId 消费式摘除（条目
    // 生命周期终点；stop 后在途事件依豁免此层，见 state.rs 注释）；kit
    // owns_attachment 兼容豁免表登记前的窗口（attach 事件先于响应）。
    if let Some(s) = sid {
        if watched.capture_sessions.lock().unwrap().remove(s).is_some() {
            return;
        }
    }
    if let (Some(t), Some(s)) = (tid, sid) {
        if watched
            .recording
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|slot| recording::owns_attachment(&slot.state.capture_session, t, s))
        {
            return;
        }
    }
    match (tid, sid) {
        (Some(t), _) => drop_target(watched, t),
        (None, Some(s)) => {
            let target = watched
                .tabs
                .lock()
                .unwrap()
                .target_of_session(s)
                .map(str::to_string);
            if let Some(t) = target {
                drop_tab(watched, &t);
                return;
            }
            // frame session：按会话反查帧
            if let Some((tab_tid, fid)) = frame_session_lookup(watched, s) {
                drop_frame(watched, &tab_tid, &fid);
            }
        }
        (None, None) => {}
    }
}

/// detachedFromTarget（page target）的整 tab 清理（原 drop_tab，语义不变）
pub(crate) fn drop_tab(watched: &Watched, tid: &str) {
    watched.tabs.lock().unwrap().detach(tid);
    watched.refs.lock().unwrap().remove(tid);
    watched.snap_gen.lock().unwrap().remove(tid);
    watched.dialogs.lock().unwrap().remove(tid);
    watched.load_waiters.lock().unwrap().remove(tid);
    watched.sheets.lock().unwrap().remove(tid);
    watched.css_since.lock().unwrap().remove(tid);
    watched.frames.lock().unwrap().remove(tid);
    // Fetch 拦截运行态随 tab 摘除（F-E-16a）：on_request_paused /
    // intercept_get 均按 tid 查表，tab 已死时本就落空，残留只会占内存
    // （≤32 规则 + 200 条 journal）
    watched.intercept.lock().unwrap().remove(tid);
    // diff 滚动基线随 tab 摘除；profiler 锚点匹配时废弃（session 死后
    // 事件流无处可收，trace 不可回收——stop 将报 NOT_RUNNING 并在 message
    // 披露废弃原因，不装作可继续）
    watched.last_snap.lock().unwrap().remove(tid);
    // profiler 锚点匹配时废弃（session 死后事件流无处可收，trace 不可回收——
    // stop 将报 NOT_RUNNING 并在 message 披露废弃原因，不装作可继续）。
    // Chrome tracing 是 browser 级资源，tab 关闭不会自动停——补发 best-effort
    // Tracing.end（review F-G-04，见 discard_profiler）
    discard_profiler(watched, |p| p.tid == tid);
    // 录制随锚点 tab 关闭废弃（同 profiler 语义——capture session 死于
    // 同一 target，帧流不可回收，保留只会让 stop 报误导性错误）。锁内同步
    // best-effort：发 cancel 让常驻任务自行收尾（stopScreencast/detach 由
    // 任务内部 best-effort，client clone 在任务闭包内）；JoinHandle 随 state
    // drop = detached。豁免表指向本锚点的条目一并摘（capture session 同死）。
    if let Some(mut slot) = watched.recording.lock().unwrap().take_if(|r| r.tid == tid) {
        if let Some(tx) = slot.state.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
    watched
        .capture_sessions
        .lock()
        .unwrap()
        .retain(|_, anchor| anchor.as_str() != tid);
}

/// 废弃 profiler 运行态并 best-effort 停掉 Chrome 侧 tracing（锚点 tab
/// 关闭 / 实例删除共用）。Tracing 是 **browser 级**资源：tab 关闭不会自动
/// 停，不发 Tracing.end 会让高频类别（cpu_profiler.hires 等）一直跑到实例
/// 退出。take 后 spawn 一个 best-effort 任务：**browser 级直发** Tracing.end
///（session=None——start 经锚点 page session 发只是路由，Tracing.end 不依赖
/// 该 session；drop_tab 的调用时机是 target 已销毁、flattened session 已不
/// 存在，带该 session 发会被 CDP 路由拒绝、修复形同虚设，review F-G-04
/// 二轮；连接已死则发不出，忽略结果）；trace 本就不可回收，不等事件收集。
/// `pred` 按锚点匹配（drop_tab 传 `|p| p.tid == tid`，forget 传 `|_| true`）。
/// 锁内不 await（模块纪律）。
pub(crate) fn discard_profiler(watched: &Watched, pred: impl Fn(&ProfilerState) -> bool) {
    let taken = watched
        .profiler
        .lock()
        .unwrap()
        .take_if(|p| pred(p));
    if taken.is_none() {
        return;
    }
    let Ok(conn) = super::require_conn(watched) else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        let _ = super::cdp_send(&conn, "Tracing.end", json!({}), None).await;
    });
}

/// frame session → (tab tid, frame tid)；未登记返回 None
pub(crate) fn frame_session_lookup(watched: &Watched, sid: &str) -> Option<(String, String)> {
    let tables = watched.frames.lock().unwrap();
    for (tab_tid, table) in tables.iter() {
        for (fid, info) in table.frames.iter() {
            if info.session_id.as_deref() == Some(sid) {
                return Some((tab_tid.clone(), fid.clone()));
            }
        }
    }
    None
}

/// 顶层 sessionId → targetId（session 维度事件定位 tab 用）。
fn tab_of_session(watched: &Watched, event: &Value) -> Option<String> {
    let sid = event.get("sessionId").and_then(Value::as_str)?;
    watched
        .tabs
        .lock()
        .unwrap()
        .target_of_session(sid)
        .map(str::to_string)
}
