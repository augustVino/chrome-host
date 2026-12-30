import { useCallback, useEffect, useLayoutEffect, useRef, useState, type MouseEvent as RMouseEvent } from 'react';
import { createPortal } from 'react-dom';

export interface OverflowMenuItem {
  key: string;
  label: string;
  danger?: boolean;
  disabled?: boolean;
  onClick: () => void;
}

/**
 * 行内「⋯」溢出菜单：点外部 / Esc / 滚动关闭；固定定位到触发按钮下方，避免被卡片裁切。
 * 纯展示交互，不引入新依赖；颜色沿用现有语义 token（危险项走 coral）。
 */
export function OverflowMenu({ items, ariaLabel = '更多操作' }: { items: OverflowMenuItem[]; ariaLabel?: string }) {
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<{ top: number; right: number } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  const close = useCallback((refocus?: boolean) => {
    setOpen(false);
    if (refocus) triggerRef.current?.focus();
  }, []);

  const place = useCallback(() => {
    const r = triggerRef.current?.getBoundingClientRect();
    if (!r) return;
    setPos({ top: r.bottom + 6, right: Math.max(8, window.innerWidth - r.right) });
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
    if (open) place();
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
    const onScroll = () => close();
    const onResize = () => close();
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
  }, [open, close, focusItem]);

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
            style={{ top: pos.top, right: pos.right }}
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
