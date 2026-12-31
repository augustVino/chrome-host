import { useCallback, useEffect, useLayoutEffect, useRef, useState, type MouseEvent as RMouseEvent } from 'react';
import { createPortal } from 'react-dom';

export interface OverflowMenuItem {
  key: string;
  label: string;
  danger?: boolean;
  disabled?: boolean;
  onClick: () => void;
}

const VIEWPORT_MARGIN = 8;
const TRIGGER_GAP = 6;

/**
 * 行内「⋯」溢出菜单：点外部 / Esc 关闭；固定定位到触发按钮附近并做视口约束
 * （下方空间不足时向上翻转、宽度与高度 clamp 到视口），页面滚动时跟随触发按钮重算位置而不是关闭。
 * 纯展示交互，不引入新依赖；颜色沿用现有语义 token（危险项走 coral）。
 */
export function OverflowMenu({ items, ariaLabel = '更多操作' }: { items: OverflowMenuItem[]; ariaLabel?: string }) {
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<{ top: number; left: number; maxHeight: number; maxWidth: number } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  const close = useCallback((refocus?: boolean) => {
    setOpen(false);
    if (refocus) triggerRef.current?.focus();
  }, []);

  const place = useCallback(() => {
    const trigger = triggerRef.current;
    if (!trigger) return;
    const r = trigger.getBoundingClientRect();
    const menu = menuRef.current;
    // 用 scrollHeight 取自然高度：maxHeight 已钳制时 offsetHeight 只有可视高度，会误判无需翻转
    const menuH = menu ? menu.scrollHeight || menu.offsetHeight : 0;
    const maxWidth = Math.max(120, Math.min(window.innerWidth - VIEWPORT_MARGIN * 2, 320));
    const menuW = Math.min(menu?.offsetWidth ?? 168, maxWidth);
    const belowSpace = window.innerHeight - r.bottom - TRIGGER_GAP - VIEWPORT_MARGIN;
    const aboveSpace = r.top - TRIGGER_GAP - VIEWPORT_MARGIN;
    // 下方放不下且上方空间更大时向上翻转；两侧都不够时选空间较大的一侧并允许内部滚动
    const openUp = menuH > 0 && menuH > belowSpace && aboveSpace > belowSpace;
    const sideSpace = Math.max(0, openUp ? aboveSpace : belowSpace);
    const available = sideSpace > 0 ? sideSpace : window.innerHeight - VIEWPORT_MARGIN * 2;
    const maxHeight = Math.max(80, Math.min(menuH || available, available));
    const visibleH = Math.min(menuH || maxHeight, maxHeight);
    let top = openUp ? r.top - visibleH - TRIGGER_GAP : r.bottom + TRIGGER_GAP;
    top = Math.max(VIEWPORT_MARGIN, Math.min(top, window.innerHeight - visibleH - VIEWPORT_MARGIN));
    // 优先右缘对齐触发按钮；宽度钳制到视口内
    const left = Math.max(VIEWPORT_MARGIN, Math.min(r.right - menuW, window.innerWidth - menuW - VIEWPORT_MARGIN));
    setPos({ top, left, maxHeight, maxWidth });
  }, []);

  const toggle = (e: RMouseEvent) => {
    e.stopPropagation();
    if (open) {
      close();
      return;
    }
    place();
    setOpen(true);
  };

  useLayoutEffect(() => {
    if (!open) return;
    place();
    // 首次渲染后量到真实菜单高度，重新做一次翻转/钳制
    const id = requestAnimationFrame(place);
    return () => cancelAnimationFrame(id);
  }, [open, place]);

  const focusItem = useCallback((dir: 1 | -1) => {
    const btns = Array.from(menuRef.current?.querySelectorAll<HTMLButtonElement>('button:not(:disabled)') ?? []);
    if (!btns.length) return;
    const cur = document.activeElement as HTMLElement | null;
    const i = cur ? btns.indexOf(cur as HTMLButtonElement) : -1;
    const next = (i + dir + btns.length) % btns.length;
    btns[next].focus();
  }, []);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const t = e.target as Node;
      if (triggerRef.current?.contains(t) || menuRef.current?.contains(t)) return;
      close();
    };
    // 方向键在 document 层统一处理：焦点停在触发按钮上时也能直接进菜单（菜单通过 portal 挂在 body）
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        close(true);
      } else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault();
        focusItem(e.key === 'ArrowDown' ? 1 : -1);
      }
    };
    // 滚动不再关闭菜单：跟随触发按钮重算位置，保证底部菜单项可达（菜单内部滚动不触发重算）
    const onScroll = (e: Event) => {
      const t = e.target;
      if (t instanceof Node && menuRef.current?.contains(t)) return;
      place();
    };
    const onResize = () => place();
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('keydown', onKey);
    window.addEventListener('scroll', onScroll, true);
    window.addEventListener('resize', onResize);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('keydown', onKey);
      window.removeEventListener('scroll', onScroll, true);
      window.removeEventListener('resize', onResize);
    };
  }, [open, close, focusItem, place]);

  return (
    <>
      <button
        ref={triggerRef}
        type="button"
        className="ib om-trigger"
        aria-label={ariaLabel}
        aria-haspopup="menu"
        aria-expanded={open}
        title={ariaLabel}
        onClick={toggle}
      >
        ⋯
      </button>
      {open &&
        pos &&
        createPortal(
          <div
            ref={menuRef}
            className="om-menu"
            role="menu"
            aria-label={ariaLabel}
            style={{
              top: pos.top,
              left: pos.left,
              maxHeight: pos.maxHeight,
              maxWidth: pos.maxWidth,
              overflowY: 'auto',
            }}
            onClick={(e) => e.stopPropagation()}
          >
            {items.map((it) => (
              <button
                key={it.key}
                type="button"
                role="menuitem"
                className={`om-item ${it.danger ? 'danger' : ''}`}
                disabled={it.disabled}
                onClick={(e) => {
                  e.stopPropagation();
                  if (it.disabled) return;
                  // 点选后焦点回到触发按钮：菜单卸载后焦点不会掉到 body（键盘用户可继续操作该行）
                  close(true);
                  it.onClick();
                }}
              >
                {it.label}
              </button>
            ))}
          </div>,
          document.body,
        )}
    </>
  );
}
