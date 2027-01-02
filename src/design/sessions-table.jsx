import React from 'react';
const { ContextMenu } = window;
/* Sessions list — table with column sorting, drag-to-resize columns, sticky header */

const fmtBytes = (n) => {
  if (n == null) return '—';
  if (n === 0) return '0';
  if (n < 1024) return n + ' B';
  if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
  return (n / 1024 / 1024).toFixed(2) + ' MB';
};
const fmtMs = (n) => {
  if (!n && n !== 0) return '—';
  if (n === 0) return '0 ms';
  if (n < 1000) return n + ' ms';
  return (n / 1000).toFixed(2) + ' s';
};
const fmtTime = (ts) => {
  const d = new Date(ts);
  return d.toTimeString().slice(0, 8) + '.' + String(d.getMilliseconds()).padStart(3, '0');
};
const statusBucket = (s) => {
  if (s === 0) return '-';
  return String(s)[0];
};
// Compact label for the negotiated wire protocol, e.g. "HTTP/2" → "H2".
const protoShort = (p) => {
  if (!p) return '—';
  if (p === 'HTTP/1.1') return '1.1';
  if (p === 'HTTP/1.0') return '1.0';
  if (p === 'HTTP/2') return 'H2';
  if (p === 'HTTP/3') return 'H3';
  if (p === 'SOCKS5') return 'SOCKS';
  if (p === 'WebSocket') return 'WS';
  return p.replace(/^HTTP\//, '');
};
// Stable bucket used for the badge colour/data attribute.
const protoBucket = (p) => {
  if (p === 'HTTP/2') return 'h2';
  if (p === 'HTTP/3') return 'h3';
  if (p === 'HTTP/1.1' || p === 'HTTP/1.0') return 'h1';
  if (p === 'SOCKS5') return 'socks';
  return 'other';
};

const appShort = (p) => {
  if (p === 'WebSocket') return 'WS';
  if (p === 'gRPC') return 'gRPC';
  if (p === 'Tunnel') return 'TUNNEL';
  return p || 'HTTP';
};
const appBucket = (p) => {
  if (p === 'WebSocket') return 'ws';
  if (p === 'gRPC') return 'grpc';
  if (p === 'Tunnel') return 'socks';
  return 'other';
};
const contentLabel = (type) => {
  const names = { ws: 'FRAMES', grpc: 'PROTO', tunnel: 'BYTES', none: '—', pending: '—' };
  return names[type] || type.toUpperCase();
};
/** What the status colours go by. */
const statusTone = (s) => (s.paused ? 'bp' : s.grpcFailure || s.brokeOff ? '5' : statusBucket(s.status));
const statusTitle = (s) => window.redactText(s.brokeOff || (s.grpcFailure && `gRPC ${s.grpcFailure}`) || '');
const statusLabel = (s) => (s.paused ? '⏸' : s.pending ? '···' : `${s.status || '—'}${s.brokeOff ? ' ✕' : ''}`);

window.fmtBytes = fmtBytes;
window.fmtMs = fmtMs;
window.fmtTime = fmtTime;
window.fmtDateTime = ts => `${new Date(ts).toLocaleDateString(undefined, { dateStyle: 'medium' })}, ${fmtTime(ts)}`;
window.statusBucket = statusBucket;
window.statusTone = statusTone;
window.protoShort = protoShort;

const PHASES = ['held', 'dns', 'tcp', 'tls', 'wait', 'body'];

function MiniWaterfall({ timing, max }) {
  // Times that were not measured are missing.
  const phases = PHASES.map(name => [name, timing[name] || 0]).filter(([, ms]) => ms > 0);
  const total = phases.reduce((sum, [, ms]) => sum + ms, 0);
  let start = 0;
  return (
    <div className="waterfall" style={{ width: `${Math.min(100, Math.max(2, (total / max) * 100))}%` }}>
      {phases.map(([name, ms]) => {
        const left = start;
        start += ms;
        return <span key={name} className={`seg ${name}`} style={{ left: pct(left, total), width: pct(ms, total) }} />;
      })}
    </div>
  );
}
function pct(n, total) { return ((n / total) * 100) + '%'; }

// ── Column definitions ─────────────────────────────────────────────────────
// key        → localStorage key + React key
// label      → header text
// sortKey    → sort.key value (matches SESSION_SORT_KEYS in app.jsx), null = not sortable
// defaultWidth → px (null = flex: takes remaining space)
// align      → text-align for header and cells
// tooltip    → extra hint shown in th title attribute
// leaves     → the order in which columns make room when the list is narrow
const COLUMN_DEFS = [
  { key: 'method',    label: 'METHOD',    sortKey: 'method',  defaultWidth: 78,  align: 'left'   },
  { key: 'status',    label: 'STATUS',    sortKey: 'status',  defaultWidth: 62,  align: 'left'   },
  { key: 'host',      label: 'HOST',      sortKey: 'host',    defaultWidth: 150, align: 'left'   },
  { key: 'path',      label: 'PATH',      sortKey: 'path',    defaultWidth: null, align: 'left'  }, // flex — gets remaining space
  { key: 'app',       label: 'APP',       sortKey: 'app',     defaultWidth: 72,  align: 'center', tooltip: 'Application family', leaves: 6 },
  { key: 'proto',     label: 'WIRE',      sortKey: 'protocol', defaultWidth: 68, align: 'center', tooltip: 'Downstream wire protocol', leaves: 7 },
  { key: 'type',      label: 'CONTENT',   sortKey: 'type',    defaultWidth: 72,  align: 'left', tooltip: 'Payload/content shape', leaves: 3 },
  { key: 'source',    label: 'SOURCE',    sortKey: 'source',  defaultWidth: 76,  align: 'left', tooltip: 'Capture source', leaves: 1 },
  { key: 'tls',       label: 'TLS',       sortKey: 'tls',     defaultWidth: 48,  align: 'center', tooltip: 'Transport security', leaves: 2 },
  { key: 'size',      label: 'SIZE',      sortKey: 'size',    defaultWidth: 84,  align: 'right', tooltip: 'Size of the reply, or of the request if there is none' },
  { key: 'time',      label: 'TIME',      sortKey: 'total',   defaultWidth: 72,  align: 'right'  },
  { key: 'waterfall', label: 'WATERFALL', sortKey: null,      defaultWidth: 170, align: 'left', leaves: 4 },
  { key: 'when',      label: 'WHEN',      sortKey: 'ts',      defaultWidth: 100,  align: 'right', leaves: 5 },
];

const COL_STORAGE_KEY = 'oproxy_col_widths_v3';
const COL_MIN_WIDTH = 36;

/** The newest sessions come first unless a column says otherwise. */
const DEFAULT_SORT = { key: 'ts', dir: 'desc' };
const isDefaultSort = ({ key, dir }) => key === DEFAULT_SORT.key && dir === DEFAULT_SORT.dir;

/** The order after a click on the header of `key`: up, down, then the default again. */
function nextSort(sort, key) {
  if (sort.key !== key) return { key, dir: 'asc' };
  if (sort.dir === 'asc') return { key, dir: 'desc' };
  return key === DEFAULT_SORT.key ? { key, dir: 'asc' } : DEFAULT_SORT;
}

const shownSize = s => s.resSize || s.reqSize || 0;

/** What each column shows, to sort by. */
const SORT_VALUES = {
  method: s => s.displayMethod,
  status: s => s.status,
  host: s => s.host,
  path: s => s.path,
  app: s => s.appProtocol,
  protocol: s => s.wireProtocol,
  type: s => contentLabel(s.type),
  source: s => s.sourceLabel,
  tls: s => (s.scheme === 'https' || s.scheme === 'wss' ? 0 : 1),
  size: shownSize,
  total: s => s.total,
  ts: s => s.ts,
};

function sortSessions(sessions, { key, dir }) {
  const value = SORT_VALUES[key];
  const compare = (a, b) => (typeof a === 'string' ? a.localeCompare(b) : a - b);
  const sign = dir === 'desc' ? -1 : 1;
  return [...sessions].sort((a, b) => sign * (compare(value(a), value(b)) || a.ts - b.ts));
}
const PATH_MIN_WIDTH = 120;
const PATH_GOOD_WIDTH = 260;
const CHECK_WIDTH = 28;

/** What the badges next to a path say, in the order they are shown. */
const BADGES = [
  { tag: 'replay', label: 'Replay' },
  { tag: 'mock', label: 'Mock' },
  { tag: 'rewrite', label: 'Rewrite' },
  { tag: 'map-remote', label: 'Map Remote', title: 'A Map Remote rule sent this to another server' },
  { tag: 'map-local', label: 'Map Local', title: 'Answered with a local file' },
  { tag: 'dns-override', label: 'DNS', title: 'A DNS override chose the address' },
  { tag: 'lua', label: 'Lua', title: 'A Lua script changed this' },
  { tag: 'edited', label: 'Edited', title: 'Changed by hand at a breakpoint' },
  { tag: 'access-blocked', label: 'Blocked', title: 'An access rule refused this' },
  { tag: 'bp', label: 'BP', title: 'Held at a breakpoint' },
  { tag: 'mitm', label: 'MITM', title: 'oproxy decrypted this connection' },
  { tag: 'socks5', label: 'SOCKS', title: 'Came through the SOCKS5 port' },
  { tag: 'ws', label: 'WS' },
  { tag: 'sse', label: 'SSE' },
  { tag: 'request-cut', label: 'Cut', title: 'Passed on as it came, but at most the beginning of a body is kept' },
  { tag: 'response-cut', label: 'Cut', title: 'Passed on as it came, but at most the beginning of a body is kept' },
  { tag: 'bodies-dropped', label: 'No body', title: 'Its bodies made room for those of newer sessions' },
];

function Badges({ tags }) {
  const shown = BADGES.filter(({ tag }) => tags.includes(tag));
  const distinct = shown.filter(({ label }, i) => shown.findIndex(badge => badge.label === label) === i);
  return distinct.map(({ tag, label, title }) => <span key={tag} className={`tag-badge ${tag}`} title={title}>{label}</span>);
}

const widthOfAll = (columns, widths, pathWidth) =>
  columns.reduce((sum, { key }) => sum + (widths[key] ?? pathWidth), CHECK_WIDTH);

/** The columns that fit into `width` beside a good part of the path. */
function columnsFor(width, widths) {
  let columns = COLUMN_DEFS;
  for (const leaving of COLUMN_DEFS.filter(column => column.leaves).sort((a, b) => a.leaves - b.leaves)) {
    if (widthOfAll(columns, widths, PATH_GOOD_WIDTH) <= width) break;
    columns = columns.filter(column => column !== leaving);
  }
  return columns;
}

function loadColWidths() {
  try {
    const raw = localStorage.getItem(COL_STORAGE_KEY);
    return raw ? JSON.parse(raw) : {};
  } catch { return {}; }
}
function saveColWidths(widths) {
  try { localStorage.setItem(COL_STORAGE_KEY, JSON.stringify(widths)); } catch {}
}

// ── Context menu for creating rules/mocks/breakpoints from sessions ───────────

function sessionMenuTitle(s) {
  return `${s.displayMethod || s.method} ${s.host || ''} ${s.shownPath || '/'}`.trim();
}

function buildSessionMenu(session, actions = {}) {
  const app = session.appBucket || (session.appProtocol === 'WebSocket' ? 'ws' : session.appProtocol === 'gRPC' ? 'grpc' : session.appProtocol === 'Tunnel' ? 'tunnel' : 'http');
  const replayable = session.canReplay !== false && app !== 'tunnel';
  const composable = session.canCompose !== false && app !== 'tunnel';
  const isGrpc = app === 'grpc';
  const isWs = app === 'ws';
  const isTunnel = app === 'tunnel';
  const hasSnippets = !isWs && !isGrpc && !isTunnel;

  return {
    title: sessionMenuTitle(session),
    subtitle: [session.appProtocol, session.wireProtocol].filter(Boolean).join(' · '),
    items: [
      { id: 'ask-assistant', label: 'Ask Assistant', icon: 'bolt', onSelect: () => actions.askAssistant?.(session) },
      { id: 'compose', label: isWs ? 'Open WS in Compose' : isGrpc ? 'Open gRPC in Compose' : 'Open in Compose', icon: 'open', hidden: !composable, onSelect: () => actions.openInCompose?.(session) },
      { id: 'replay', label: isWs ? 'Replay client frames' : isGrpc ? 'Replay gRPC request' : 'Replay', icon: 'replay', hidden: !replayable, onSelect: () => actions.replay?.(session) },
      { id: 'copy-command', label: isTunnel ? 'Copy destination' : isWs ? 'Copy as websocat' : 'Copy as cURL', icon: 'copy', onSelect: () => isTunnel ? actions.copyUrl?.(session) : actions.copyAs?.(session) },
      { id: 'copy-fetch', label: 'Copy as Fetch', icon: 'copy', hidden: !hasSnippets, onSelect: () => actions.copyAs?.(session, 'fetch') },
      { id: 'copy-python', label: 'Copy as Python', icon: 'copy', hidden: !hasSnippets, onSelect: () => actions.copyAs?.(session, 'python') },
    ],
  };
}
const tlsOf = s => (['https', 'wss'].includes(s.scheme) ? (s.method === 'CONNECT' ? 'tunnel' : 'ok') : 'plain');
const TLS_ICONS = { ok: '🔒', tunnel: '⇿', plain: '○' };

function ProtocolCell({ s, bucket, name, short }) {
  if (s.paused || s.pending) return <td><span className="dim">—</span></td>;
  return <td><span className="proto-badge" data-proto={bucket} title={name}>{short}</span></td>;
}

/** The cells of a row, by column. */
const CELLS = {
  method: s => <td><span className="cell-method" data-m={s.displayMethod}>{s.displayMethod}</span></td>,
  status: s => <td><span className="cell-status" data-c={statusTone(s)} title={statusTitle(s)}>{statusLabel(s)}</span></td>,
  host: s => <td className="cell-host" title={s.host}>{s.host}</td>,
  path: s => (
    <td className="cell-path" title={s.shownPath + s.shownQuery}>
      <div className="path-line">
        <span className="path-text">{s.shownPath}{s.shownQuery && <span className="dim">{s.shownQuery}</span>}</span>
        <Badges tags={s.tags} />
      </div>
    </td>
  ),
  app: s => <ProtocolCell s={s} bucket={appBucket(s.appProtocol)} name={s.appProtocol} short={appShort(s.appProtocol)} />,
  proto: s => <ProtocolCell s={s} bucket={protoBucket(s.wireProtocol)} name={s.wireProtocol} short={protoShort(s.wireProtocol)} />,
  type: s => <td className="cell-type" title={contentLabel(s.type)}>{contentLabel(s.type)}</td>,
  source: s => <td className="cell-type" title={s.sourceLabel}>{s.sourceLabel}</td>,
  tls: s => <td><span className={`tls-cell ${tlsOf(s)}`}>{TLS_ICONS[tlsOf(s)]}</span></td>,
  size: s => <td className="cell-num">{fmtBytes(shownSize(s))}</td>,
  time: s => <td className="cell-num">{s.unfinished ? '—' : fmtMs(s.total)}</td>,
  waterfall: (s, maxTotal) => <td>{!s.unfinished && <MiniWaterfall timing={s.timing} max={maxTotal} />}</td>,
  when: s => <td className="cell-num" style={{ fontSize: '10.5px' }}>{fmtTime(s.ts)}</td>,
};

function SessionsTable({ sessions, selectedId, onSelect, sort, onSort, bulkSel, onBulkToggle, onBulkToggleAll, emptyState, sessionActions }) {
  const maxTotal = Math.max(...sessions.map(s => s.total), 1);
  const hasBulk = !!onBulkToggle;
  const [contextMenu, setContextMenu] = React.useState(null);
  const allChecked = hasBulk && sessions.length > 0 && sessions.every(s => bulkSel?.has(s.id));

  // ── Column widths (localStorage-backed) ───────────────────────────────────
  const [colWidths, setColWidths] = React.useState(() => {
    const saved = loadColWidths();
    const result = {};
    COLUMN_DEFS.forEach(c => { result[c.key] = saved[c.key] ?? c.defaultWidth; });
    return result;
  });

  const wrapRef = React.useRef(null);
  const [room, setRoom] = React.useState(Infinity);
  React.useLayoutEffect(() => {
    const observer = new ResizeObserver(([entry]) => setRoom(entry.contentRect.width));
    observer.observe(wrapRef.current);
    return () => observer.disconnect();
  }, []);
  const columns = columnsFor(room, colWidths);
  // If even these do not fit, scroll sideways rather than squeeze the path.
  const minWidth = widthOfAll(columns, colWidths, PATH_MIN_WIDTH);

  // The arrow keys move the selection from wherever the focus is, so a focused row hands it on.
  React.useEffect(() => {
    const row = wrapRef.current.querySelector('tr.selected');
    if (!row) return;
    if (document.activeElement?.matches('.t tbody tr')) row.focus({ preventScroll: true });
    row.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }, [selectedId]);

  const resizeRef = React.useRef(null); // { key, startX, startWidth }

  const onResizeStart = React.useCallback((e, key) => {
    e.preventDefault();
    e.stopPropagation();
    const currentWidth = colWidths[key] ?? COLUMN_DEFS.find(c => c.key === key)?.defaultWidth ?? 100;
    resizeRef.current = { key, startX: e.clientX, startWidth: currentWidth };

    const onMove = (me) => {
      if (!resizeRef.current) return;
      const { key: k, startX, startWidth } = resizeRef.current;
      const newWidth = Math.max(COL_MIN_WIDTH, startWidth + (me.clientX - startX));
      setColWidths(prev => ({ ...prev, [k]: newWidth }));
    };

    const onUp = () => {
      document.removeEventListener('mousemove', onMove);
      document.removeEventListener('mouseup', onUp);
      document.body.classList.remove('col-resizing');
      setColWidths(prev => { saveColWidths(prev); return prev; });
      resizeRef.current = null;
    };

    document.body.classList.add('col-resizing');
    document.addEventListener('mousemove', onMove);
    document.addEventListener('mouseup', onUp);
  }, [colWidths]);

  // ── Column header renderer ─────────────────────────────────────────────────
  const colHead = (colDef) => {
    const { key, label, sortKey, align, tooltip } = colDef;
    const dir = (sortKey && sort.key === sortKey) ? sort.dir : null;
    const next = sortKey && nextSort(sort, sortKey);
    const sortHint = next && (next.key !== sortKey
      ? 'Click to show the newest first again'
      : `Click to sort ${next.dir === 'asc' ? 'up' : 'down'}`);
    const title = [tooltip, sortHint].filter(Boolean).join('. ');
    const width = colWidths[key];

    return (
      <th
        key={key}
        onClick={sortKey ? () => onSort(sortKey) : undefined}
        title={title}
        aria-sort={dir ? (dir === 'asc' ? 'ascending' : 'descending') : undefined}
        style={{
          textAlign: align || 'left',
          width: width != null ? width + 'px' : undefined,
          cursor: sortKey ? 'pointer' : 'default',
          position: 'relative',
          overflow: 'visible',
        }}
      >
        {label}
        {dir && <span className="sort">{dir === 'asc' ? '↑' : '↓'}</span>}
        <span
          className="col-resize-handle"
          onMouseDown={(e) => onResizeStart(e, key)}
          onClick={(e) => e.stopPropagation()}
          title="Drag to resize column"
        />
      </th>
    );
  };

  const openSessionMenu = (event, session, keyboard = false) => {
    event.preventDefault();
    event.stopPropagation();
    const rect = event.currentTarget.getBoundingClientRect();
    setContextMenu({
      x: keyboard ? rect.left + 22 : event.clientX,
      y: keyboard ? rect.top + 22 : event.clientY,
      ...buildSessionMenu(session, sessionActions),
    });
  };

  return (
    <div ref={wrapRef} className="table-wrap" role="grid" onClick={() => contextMenu && setContextMenu(null)}>
      <table className="t" style={{ minWidth }}>
        <colgroup>
          {hasBulk && <col style={{ width: CHECK_WIDTH }} />}
          {columns.map(c => (
            <col key={c.key} style={colWidths[c.key] != null ? { width: colWidths[c.key] + 'px' } : {}} />
          ))}
        </colgroup>
        <thead>
          <tr>
            {hasBulk && (
              <th className="cell-check" style={{ position: 'relative', overflow: 'visible', width: CHECK_WIDTH }}>
                <input type="checkbox"
                       aria-label="Select all visible sessions"
                       checked={allChecked}
                       onChange={(e) => onBulkToggleAll(e.target.checked)}
                       onClick={(e) => e.stopPropagation()} />
              </th>
            )}
            {columns.map(c => colHead(c))}
          </tr>
        </thead>
        <tbody>
          {sessions.map(s => {
            return (
              <tr key={s.id}
                  className={[
                    selectedId === s.id ? 'selected' : '',
                    s.paused  ? 'paused'  : '',
                    s.pending ? 'pending' : '',
                  ].filter(Boolean).join(' ')}
                  tabIndex={0}
                  onClick={() => onSelect(s.id)}
                  onContextMenu={e => openSessionMenu(e, s)}
                  onKeyDown={e => {
                    if (e.key === 'Enter' && e.target === e.currentTarget) onSelect(s.id);
                    if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) openSessionMenu(e, s, true);
                  }}>
                {hasBulk && (
                  <td className="cell-check" onClick={(e) => e.stopPropagation()}>
                    <input type="checkbox"
                           aria-label={`Select session ${s.displayMethod || s.method} ${s.pending ? 'pending' : s.status || 'no reply'} ${s.host}${s.shownPath}`}
                           checked={bulkSel?.has(s.id) || false}
                           onChange={() => onBulkToggle(s.id)} />
                  </td>
                )}
                {columns.map(({ key }) => <React.Fragment key={key}>{CELLS[key](s, maxTotal)}</React.Fragment>)}
              </tr>
            );
          })}
        </tbody>
      </table>
      {sessions.length === 0 && <EmptyList state={emptyState} />}
      {contextMenu && <ContextMenu menu={contextMenu} onClose={() => setContextMenu(null)} />}
    </div>
  );
}

function EmptyList({ state }) {
  return (
    <div className="empty">
      <span>{state?.title}</span>
      <span className="mute">{state?.hint}</span>
      {state?.onReset && <button className="btn sm" onClick={state.onReset}>Clear filters</button>}
    </div>
  );
}

/** One row of the tree. The arrow keys move between rows, and open and close them. */
function TreeNode({ level, open, onToggle, selected, className = '', children, ...row }) {
  const onKeyDown = (event) => {
    const rows = [...event.currentTarget.closest('[role=tree]').querySelectorAll('[role=treeitem]')];
    const at = rows.indexOf(event.currentTarget);
    const focus = step => rows[at + step]?.focus();
    const focusParent = () => rows.slice(0, at).findLast(node => node.getAttribute('aria-level') < level)?.focus();
    const keys = {
      ArrowDown: () => focus(1),
      ArrowUp: () => focus(-1),
      ArrowRight: () => (open === false ? onToggle() : focus(1)),
      ArrowLeft: () => (open ? onToggle() : focusParent()),
      Enter: event.currentTarget.click.bind(event.currentTarget),
      ' ': event.currentTarget.click.bind(event.currentTarget),
    };
    if (!keys[event.key]) return row.onKeyDown?.(event);
    event.preventDefault();
    event.stopPropagation();
    keys[event.key]();
  };
  return (
    <div role="treeitem" tabIndex={0} aria-level={level} aria-expanded={open} aria-selected={!!selected}
         className={`tree-node ${className}${selected ? ' selected' : ''}`}
         style={{ paddingLeft: 14 + (level - 1) * 20 }}
         onClick={onToggle} {...row} onKeyDown={onKeyDown}>
      {open !== undefined && <span className="twig" aria-hidden="true">{open ? '▾' : '▸'}</span>}
      {children}
    </div>
  );
}

/* Structure view — host/path tree */
function StructureView({ sessions, selectedId, onSelect, emptyState, sessionActions }) {
  const hosts = React.useMemo(() => {
    const hosts = new Map();
    for (const session of sessions) {
      const folder = '/' + (session.shownPath.split('/').find(Boolean) || '');
      if (!hosts.has(session.host)) hosts.set(session.host, new Map());
      const folders = hosts.get(session.host);
      if (folders.has(folder)) folders.get(folder).push(session);
      else folders.set(folder, [session]);
    }
    return hosts;
  }, [sessions]);
  // Hosts start open, and their folders closed.
  const [toggled, setToggled] = React.useState(() => new Set());
  const [contextMenu, setContextMenu] = React.useState(null);
  const toggle = key => setToggled(prev => {
    const next = new Set(prev);
    if (!next.delete(key)) next.add(key);
    return next;
  });
  const openSessionMenu = (event, session, keyboard = false) => {
    event.preventDefault();
    event.stopPropagation();
    const rect = event.currentTarget.getBoundingClientRect();
    setContextMenu({
      x: keyboard ? rect.left + 22 : event.clientX,
      y: keyboard ? rect.top + 22 : event.clientY,
      ...buildSessionMenu(session, sessionActions),
    });
  };

  return (
    <div className="table-wrap" onClick={() => contextMenu && setContextMenu(null)}>
      {hosts.size === 0 && <EmptyList state={emptyState} />}
      <div className="tree" role="tree" aria-label="Sessions by host and path">
        {[...hosts].map(([host, folders]) => {
          const hostOpen = !toggled.has(host);
          const count = [...folders.values()].reduce((sum, leaves) => sum + leaves.length, 0);
          return (
            <React.Fragment key={host}>
              <TreeNode level={1} open={hostOpen} onToggle={() => toggle(host)}>
                <span className="name">{host}</span>
                <span className="count">{count}</span>
              </TreeNode>
              {hostOpen && [...folders].map(([folder, leaves]) => {
                const key = host + folder;
                const open = toggled.has(key);
                return (
                  <React.Fragment key={key}>
                    <TreeNode level={2} open={open} onToggle={() => toggle(key)}>
                      <span className="name dim">{folder}</span>
                      <span className="count">{leaves.length}</span>
                    </TreeNode>
                    {open && leaves.map(s => (
                      <TreeNode key={s.id} level={3} className="tree-leaf" selected={selectedId === s.id}
                                title={s.shownPath + s.shownQuery}
                                onClick={() => onSelect(s.id)}
                                onContextMenu={e => openSessionMenu(e, s)}
                                onKeyDown={e => {
                                  if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) openSessionMenu(e, s, true);
                                }}>
                        <span className="cell-method" data-m={s.displayMethod}>{s.displayMethod}</span>
                        <span className="path">{s.shownPath}{s.shownQuery && <span className="dim">{s.shownQuery}</span>}</span>
                        <span className="status cell-status" data-c={statusTone(s)} title={statusTitle(s)}>{statusLabel(s)}</span>
                      </TreeNode>
                    ))}
                  </React.Fragment>
                );
              })}
            </React.Fragment>
          );
        })}
      </div>
      {contextMenu && <ContextMenu menu={contextMenu} onClose={() => setContextMenu(null)} />}
    </div>
  );
}

window.StructureView = StructureView;
window.SessionsTable = SessionsTable;
Object.assign(window, { SORT_COLUMNS: COLUMN_DEFS, DEFAULT_SORT, isDefaultSort, nextSort, sortSessions, SORT_VALUES });
window.MiniWaterfall = MiniWaterfall;
