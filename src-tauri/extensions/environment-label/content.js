// 环境标签角标：document_start 立即渲染（不等 load——慢页面/白屏期间即可区分环境）。
// 配置由 chrome-host 物化管道写入同目录 config.js（先于本文件执行）：
//   { text: "环境名 · Chrome #N", titlePrefix: "[环境名 #N] ", position: "top-right", color: "g1" }
// color 是实例有效身份色 key（g1..g8：实例覆盖色 > 环境色 > 环境 id 哈希），
// 与环境卡片/Chrome 主题色/头像/系统色标同源（见 src/lib/envColor.ts 与
// src-tauri/src/domain/env_color.rs）。
// 已知边界（产品决策接受）：错误页/崩溃页/about:blank 不运行 content script，无标签。

// 标题前缀：窗口级的环境区分。角标只在页面内可见，多实例并行时窗口层（标签栏每个标签、
// Chrome「窗口」菜单、Mission Control 缩略图、Dock 图标右键的窗口列表）看到的仍是页面标题，
// 按颜色分不出环境；给标题加环境名前缀后这些地方都直接显示 `[Staging #1] 登录页`。
// 只在顶层框架生效（iframe 的 document.title 不进标签栏）。

const cfg = self.__CHROME_HOST_CONFIG__ || {};
const environmentName = cfg.text || '';
const titlePrefix = cfg.titlePrefix || '';
const labelPosition = cfg.position || 'bottom-left';
const labelColor = cfg.color || 'g1';

/** 给当前标题加前缀；空标题（加载中）等有了再加，已带前缀不动（幂等，SPA 改标题后再触发） */
function applyTitlePrefix() {
    if (!titlePrefix || window.top !== window) return;
    const t = document.title;
    if (!t || t.startsWith(titlePrefix)) return;
    document.title = titlePrefix + t;
}

/** 节点是否为 <title>（SVG/XHTML 文档里 nodeName 是小写，用 localName） */
function isTitleNode(n) {
    return !!n && n.localName === 'title';
}

/** 本次 DOM 变更是否碰了 <title>：元素增删 / 文本改动 / 整段 head 被替换（子树里带 title） */
function touchesTitle(records) {
    for (const r of records) {
        if (isTitleNode(r.target) || isTitleNode(r.target.parentNode)) return true;
        for (const n of r.addedNodes) {
            if (isTitleNode(n)) return true;
            // document.head.outerHTML = '<head><title>…' / head.replaceWith(newHead)：
            // addedNodes 是整个 head，title 在其子树里
            if (n.nodeType === 1 && n.querySelector && n.querySelector('title')) return true;
        }
        if (r.removedNodes.length && [...r.removedNodes].some(isTitleNode)) return true;
    }
    return false;
}

/** 'top-left' | 'top-right' | 'bottom-left' | 'bottom-right' → 定位样式 */
function getPositionStyle(pos) {
    const [v = 'bottom', h = 'left'] = pos.split('-');
    return `${v}: 10px; ${h}: 10px;`;
}

// g1..g8 色板（与 src/main.css `.g1-.g8` / envColor.ts ENV_COLOR_SWATCHES 首色一致，
// 顺序不可改）。这些首色均为浅色调（亮度高），角标文字固定用深色并降低不透明度到
// rgba(15,23,42,.95) 以保证对比度（WCAG 对比度远高于原先白字配深色底的反向组合）。
const COLOR_MAP = {
    g1: '#6c71e0',
    g2: '#62a3e0',
    g3: '#dd97ab',
    g4: '#5bb3c0',
    g5: '#d283a2',
    g6: '#e0a67f',
    g7: '#84b6e0',
    g8: '#8591b0',
};

let labelEl = null;
/** 角标守护：只看 documentElement 的直接子节点增删（角标被移除 / head 被整体替换）——不带 subtree，
 *  重 DOM 页面每秒数千条变更不会给它分配 MutationRecord */
let guardObserver = null;
/** 标题观察：挂在 document.head 子树（页面骨架解析出 head 之前临时挂 documentElement） */
let titleObserver = null;
let titleTarget = null;

function createLabel() {
    const el = document.createElement('div');
    el.textContent = environmentName;
    el.setAttribute('data-environment-label', '');
    el.style.cssText = `
        position: fixed;
        ${getPositionStyle(labelPosition)}
        background-color: ${COLOR_MAP[labelColor] || COLOR_MAP.g1};
        color: rgba(15, 23, 42, 0.95);
        padding: 5px 10px;
        border-radius: 4px;
        font-weight: bold;
        z-index: 2147483647;
        font-size: 14px;
        box-shadow: 0 2px 4px rgba(0, 0, 0, 0.3);
        opacity: 0.9;
        pointer-events: none;
        font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
        max-width: 40vw;
        overflow: hidden;
        text-overflow: ellipsis;
        white-space: nowrap;
    `;
    return el;
}

// 挂到 documentElement 而非 body：document_start 时 body 尚未解析，
// fixed 定位不依赖父容器；SPA 替换 body 也不受影响。
function mount() {
    const root = document.documentElement;
    if (!root) return;
    if (labelEl && labelEl.isConnected) return;
    if (!labelEl) labelEl = createLabel();
    root.appendChild(labelEl);
    // 守护观察：页面脚本移除标签 / 替换 head / document.write 重写根节点时重新挂载。
    // 已知边界：document.open()「replace all」会把旧 documentElement 连同子树摘下，
    // 挂在旧根上的观察器不再回调——角标与前缀双双丢失且不自愈（极少见，接受）
    if (guardObserver) guardObserver.disconnect();
    guardObserver = new MutationObserver(() => {
        if (!labelEl || !labelEl.isConnected) mount();
        // head 被整体替换：标题观察器随旧 head 失效，重新挂到新 head 并补前缀
        if (titleTarget !== document.head && document.head) {
            observeTitle();
            applyTitlePrefix();
        }
    });
    guardObserver.observe(root, { childList: true });
    observeTitle();
}

/** 标题观察挂到 head 子树（页面骨架未解析出 head 时退化为 documentElement，head 出现后由守护观察器切回） */
function observeTitle() {
    const target = document.head || document.documentElement;
    if (!target) return;
    if (titleObserver) titleObserver.disconnect();
    titleTarget = target;
    titleObserver = new MutationObserver((records) => {
        if (touchesTitle(records)) applyTitlePrefix();
    });
    titleObserver.observe(target, { childList: true, subtree: true, characterData: true });
}

// 无标题文档（text/plain、JSON 响应、图片等）：Chrome 自己拿 URL 当标签标题但 document.title
// 为空、无 <title> 元素，观察器捕不到——load 后仍无标题就以 URL 兜底，前缀照样带上
// （页面之后再设真实标题会覆盖它，观察器重新加前缀）
function fallbackTitle() {
    if (!titlePrefix || window.top !== window || document.title) return;
    const u = location.host + location.pathname + location.search;
    document.title = titlePrefix + (u.length > 80 ? u.slice(0, 77) + '…' : u);
}
if (document.readyState === 'complete') fallbackTitle();
else window.addEventListener('load', fallbackTitle, true);

mount();
applyTitlePrefix();
// document_start 时 documentElement 可能尚未解析出来（mount 直接返回、也没挂观察器）：
// DOMContentLoaded 再兜一次，保证角标与前缀最终都在
document.addEventListener('DOMContentLoaded', () => { mount(); applyTitlePrefix(); }, true);
