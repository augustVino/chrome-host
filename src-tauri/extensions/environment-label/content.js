// 环境标签角标：document_start 立即渲染（不等 load——慢页面/白屏期间即可区分环境）。
// 配置由 chrome-host 物化管道写入同目录 config.js（先于本文件执行）：
//   { text: "环境名 · Chrome #N", titlePrefix: "[环境名 #N] ", position: "top-right", color: "red" }
// 已知边界（产品决策接受）：错误页/崩溃页/about:blank 不运行 content script，无标签。

// 标题前缀：窗口级的环境区分。角标只在页面内可见，多实例并行时窗口层（标签栏每个标签、
// Chrome「窗口」菜单、Mission Control 缩略图、Dock 图标右键的窗口列表）看到的仍是页面标题，
// 按颜色分不出环境；给标题加环境名前缀后这些地方都直接显示 `[Staging #1] 登录页`。
// 只在顶层框架生效（iframe 的 document.title 不进标签栏）。

const cfg = self.__CHROME_HOST_CONFIG__ || {};
const environmentName = cfg.text || '';
const titlePrefix = cfg.titlePrefix || '';
const labelPosition = cfg.position || 'bottom-left';
const labelColor = cfg.color || 'red';

/** 给当前标题加前缀；空标题（加载中）等有了再加，已带前缀不动（幂等，SPA 改标题后再触发） */
function applyTitlePrefix() {
    if (!titlePrefix || window.top !== window) return;
    const t = document.title;
    if (!t || t.startsWith(titlePrefix)) return;
    document.title = titlePrefix + t;
}

/** 本次 DOM 变更是否碰了 <title>（元素增删 / 文本改动） */
function touchesTitle(records) {
    return records.some((r) => {
        if (r.target.nodeName === 'TITLE' || (r.target.parentNode && r.target.parentNode.nodeName === 'TITLE')) return true;
        return [...r.addedNodes, ...r.removedNodes].some((n) => n.nodeName === 'TITLE');
    });
}

/** 'top-left' | 'top-right' | 'bottom-left' | 'bottom-right' → 定位样式 */
function getPositionStyle(pos) {
    const [v = 'bottom', h = 'left'] = pos.split('-');
    return `${v}: 10px; ${h}: 10px;`;
}

const COLOR_MAP = {
    red: 'rgb(239,68,68)',
    blue: 'rgb(37,99,235)',
    green: 'rgb(34,197,94)',
    purple: 'rgb(168,85,247)',
};

let labelEl = null;
let observer = null;

function createLabel() {
    const el = document.createElement('div');
    el.textContent = environmentName;
    el.setAttribute('data-environment-label', '');
    el.style.cssText = `
        position: fixed;
        ${getPositionStyle(labelPosition)}
        background-color: ${COLOR_MAP[labelColor] || COLOR_MAP.red};
        color: white;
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
    // 守护观察：页面脚本移除标签或替换根节点时重新挂载；顺带监听 <title> 变化维护标题前缀。
    // 重新 observe 以覆盖 documentElement 被整体替换（document.write）的场景。
    if (observer) observer.disconnect();
    observer = new MutationObserver((records) => {
        if (!labelEl || !labelEl.isConnected) mount();
        if (touchesTitle(records)) applyTitlePrefix();
    });
    observer.observe(root, { childList: true, subtree: true, characterData: true });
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
