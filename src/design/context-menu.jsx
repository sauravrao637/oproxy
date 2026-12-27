import React from 'react';

const { Icon } = window;

function clamp(value, min, max) {
  return Math.min(Math.max(value, min), max);
}

function normalizeItems(items = []) {
  return items.filter(item => item && !item.hidden);
}

function menuItems(node) {
  return [...(node?.querySelectorAll('[role="menuitem"]:enabled') || [])];
}

function ContextMenu({ menu, onClose }) {
  const ref = React.useRef(null);
  const items = normalizeItems(menu?.items);
  const [pos, setPos] = React.useState(() => ({ left: menu?.x || 0, top: menu?.y || 0 }));

  React.useLayoutEffect(() => {
    const node = ref.current;
    if (!node) return;
    const rect = node.getBoundingClientRect();
    setPos({
      left: clamp(menu.x, 8, Math.max(8, window.innerWidth - rect.width - 8)),
      top: clamp(menu.y, 8, Math.max(8, window.innerHeight - rect.height - 8)),
    });
  }, [menu?.x, menu?.y, items.length]);

  // Take focus so the menu works from the keyboard, and hand it back on close
  // unless the chosen item moved it elsewhere, such as to a dialog.
  React.useEffect(() => {
    const previous = document.activeElement;
    menuItems(ref.current)[0]?.focus({ preventScroll: true });
    return () => {
      if (document.activeElement === document.body) previous?.focus?.({ preventScroll: true });
    };
  }, []);

  React.useEffect(() => {
    const dismiss = (event) => {
      if (ref.current && !ref.current.contains(event.target)) onClose?.();
    };
    const onKey = (event) => {
      if (event.key === 'Escape') onClose?.();
    };
    document.addEventListener('mousedown', dismiss);
    document.addEventListener('contextmenu', dismiss);
    document.addEventListener('scroll', onClose, true);
    document.addEventListener('keydown', onKey);
    window.addEventListener('resize', onClose);
    return () => {
      document.removeEventListener('mousedown', dismiss);
      document.removeEventListener('contextmenu', dismiss);
      document.removeEventListener('scroll', onClose, true);
      document.removeEventListener('keydown', onKey);
      window.removeEventListener('resize', onClose);
    };
  }, [onClose]);

  if (!menu || items.length === 0) return null;

  const select = (item) => {
    if (item.disabled) return;
    item.onSelect?.();
    onClose?.();
  };

  const onKeyDown = (event) => {
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    if (!step) return;
    event.preventDefault();
    event.stopPropagation();
    const enabled = menuItems(ref.current);
    const next = enabled.indexOf(document.activeElement) + step;
    enabled[(next + enabled.length) % enabled.length]?.focus();
  };

  return (
    <div
      ref={ref}
      className="context-menu"
      role="menu"
      style={{ left: pos.left, top: pos.top }}
      onClick={event => event.stopPropagation()}
      onKeyDown={onKeyDown}
      onContextMenu={event => event.preventDefault()}
    >
      {(menu.title || menu.subtitle) && (
        <div className="context-menu-head">
          {menu.title && <div className="context-menu-title">{menu.title}</div>}
          {menu.subtitle && <div className="context-menu-subtitle">{menu.subtitle}</div>}
        </div>
      )}
      {items.map(item => item.type === 'separator' ? (
        <div key={item.id || Math.random()} className="context-menu-sep" role="separator" />
      ) : (
        <button
          key={item.id}
          type="button"
          role="menuitem"
          className={[
            'context-menu-item',
            item.danger ? 'danger' : '',
            item.disabled ? 'disabled' : '',
            item.separatorBefore ? 'sep-before' : '',
          ].filter(Boolean).join(' ')}
          disabled={!!item.disabled}
          title={item.disabledReason || item.title || item.label}
          onClick={() => select(item)}
        >
          {item.icon && <Icon name={item.icon} size={13} stroke={1.8} />}
          <span className="context-menu-label">{item.label}</span>
          {item.shortcut && <span className="context-menu-shortcut">{item.shortcut}</span>}
        </button>
      ))}
    </div>
  );
}

window.ContextMenu = ContextMenu;
