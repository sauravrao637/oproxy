import React from 'react';
const {
  Icon, headersToText, headersFromText, fetchJson, sendJson, sendFile, callApi, checked, readNow, notifyError, notifyOk,
  startPage, useUnanswered, onSessionChanges, useRefresh, useServer, useRules, inOrder, decodeTextCapture,
} = window;
/* Surfaces — Rules / Breakpoints / Inspectors / Root CA
   Activated via the left rail; each renders inside <main> instead of the
   sessions list/detail split. */

// ─── small primitives ──────────────────────────────────────────────────
function Toggle({ on, onChange, label = 'Toggle' }) {
  return <button className={'toggle' + (on ? ' on' : '')} onClick={() => onChange && onChange(!on)} aria-pressed={on} aria-label={label} />;
}

const escapeHtml = (value) => String(value ?? '').replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`);

/** Tab moves around inside a dialog, never to the page behind it. */
function keepFocusInside(dialog, event) {
  if (event.key !== 'Tab') return;
  const items = [...dialog.querySelectorAll('a[href], button, input, select, textarea, summary')]
    .filter(item => !item.disabled && item.getClientRects().length > 0);
  const edge = event.shiftKey ? items[0] : items.at(-1);
  const atEdge = document.activeElement === edge || (event.shiftKey && document.activeElement === dialog);
  if (!atEdge) return;
  event.preventDefault();
  (event.shiftKey ? items.at(-1) : items[0])?.focus();
}

/** Leaves out calls while an earlier one runs, as a double click makes them. */
function oneAtATime(action) {
  let running = false;
  return async (...args) => {
    if (running) return;
    running = true;
    try { await action(...args); } finally { running = false; }
  };
}

/**
 * Shows a form over the page. Resolves to `read(form)` once submitted, or to
 * `dismissed`. `fields` is HTML, so callers escape what they put in it. The form
 * stays open when `save` fails or returns `false`.
 */
function showForm({ title, fields = '', submit = 'Save', tone = 'primary', role = 'dialog', className = '', dismissed = null, read, save }) {
  return new Promise(resolve => {
    const previous = document.activeElement;
    const overlay = document.createElement('div');
    overlay.className = 'ui-dialog-backdrop';
    overlay.innerHTML = `
      <form class="ui-dialog ${className}" role="${role}" aria-modal="true" aria-label="${escapeHtml(title)}">
        <h3>${escapeHtml(title)}</h3>
        ${fields}
        <div class="ui-dialog-actions">
          <button type="button" class="btn ghost" data-cancel>Cancel</button>
          <button type="submit" class="btn ${tone}">${escapeHtml(submit)}</button>
        </div>
      </form>`;
    document.body.appendChild(overlay);
    const form = overlay.querySelector('form');
    const close = (result) => { overlay.remove(); previous?.focus?.(); resolve(result); };
    let edited = false;
    form.addEventListener('input', () => { edited = true; });
    const leave = async () => { if (await mayDiscard(edited)) close(dismissed); };
    const submitForm = oneAtATime(async () => {
      const result = read(form);
      try {
        if (await save?.(result) !== false) close(result);
      } catch (error) { notifyError(error); }
    });
    form.addEventListener('submit', e => { e.preventDefault(); submitForm(); });
    overlay.querySelector('[data-cancel]').addEventListener('click', () => close(dismissed));
    overlay.addEventListener('click', e => { if (e.target === overlay) leave(); });
    overlay.addEventListener('keydown', e => {
      e.stopPropagation();
      if (e.key === 'Escape') leave();
      keepFocusInside(form, e);
    });
    const first = form.querySelector('input, textarea, select, [data-cancel]');
    first.focus();
    first.select?.();
  });
}

/** Esc and a click beside a dialog are easy to hit by mistake. */
const mayDiscard = async (edited) => !edited || confirmAction('Discard your changes?', 'Discard', 'danger');

function ask(label, value = '', save) {
  return showForm({
    title: label,
    save,
    fields: `<input class="cmp-input" aria-label="${escapeHtml(label)}" value="${escapeHtml(value)}" />`,
    read: form => form.querySelector('input').value.trim(),
  });
}

function formField(field) {
  const name = escapeHtml(field.name);
  const label = `<span>${escapeHtml(field.label || field.name)}</span>`;
  const options = (field.options || []).map(({ value, label: text }) => ({ value: escapeHtml(value), text: escapeHtml(text || value), raw: value }));
  switch (field.type) {
    case 'select': {
      const items = options.map(o => `<option value="${o.value}"${String(o.raw) === String(field.value || '') ? ' selected' : ''}>${o.text}</option>`);
      return `<label class="ui-field">${label}<select class="cmp-input" name="${name}">${items.join('')}</select></label>`;
    }
    case 'textarea':
      return `<label class="ui-field">${label}<textarea class="cmp-input" name="${name}" rows="${field.rows || 4}">\n${escapeHtml(field.value)}</textarea></label>`;
    case 'checkboxGroup': {
      const items = options.map(o => `<label class="ui-cb-row"><input type="checkbox" name="${name}" value="${o.value}"${(field.value || []).includes(o.raw) ? ' checked' : ''} />${o.text}</label>`);
      return `<div class="ui-field">${label}<div class="ui-cb-group">${items.join('')}</div></div>`;
    }
    default:
      return `<label class="ui-field">${label}<input class="cmp-input" type="${field.type || 'text'}" autocomplete="off" name="${name}" value="${escapeHtml(field.value)}" placeholder="${escapeHtml(field.placeholder)}" /></label>`;
  }
}

function formDialog(title, fields, save) {
  return showForm({
    title,
    save,
    className: 'ui-form-dialog',
    fields: fields.map(formField).join(''),
    read: form => {
      const data = new FormData(form);
      return Object.fromEntries(fields.map(({ name, type }) => [
        name, type === 'checkboxGroup' ? data.getAll(name) : String(data.get(name) ?? '').trim(),
      ]));
    },
  });
}

function confirmAction(message, confirmLabel = 'Confirm', tone = 'primary') {
  return showForm({
    title: message,
    submit: confirmLabel,
    tone: tone === 'danger' ? 'danger' : 'primary',
    role: 'alertdialog',
    dismissed: false,
    read: () => true,
  });
}

Object.assign(window, { Toggle, SurfaceShell, oneAtATime, ask, formDialog, confirmAction, nonEmpty, Modal, Field, LocationEditor, applyTrafficKind });

function nonEmpty(v) {
  return v != null && String(v).trim() !== '';
}

function SurfaceShell({ title, sub, tabs, activeTab, onTab, actions, children }) {
  const problem = useUnanswered();
  // This comes before any request of this page, which effects make.
  React.useLayoutEffect(startPage, []);
  return (
    <div className={'surface' + (problem ? ' unanswered' : '')}>
      <div className="surface-head">
        <div>
          <h2>{title}</h2>
          {sub && <div className="sub">{sub}</div>}
        </div>
        <div className="right">{actions}</div>
      </div>
      {tabs && (
        <div className="surface-tabs">
          {tabs.map(t => (
            <button key={t.key} className={'tab' + (activeTab === t.key ? ' on' : '')} aria-label={t.ariaLabel || t.label} onClick={() => onTab(t.key)}>
              {t.label}
              {!!t.count && <span className="pill">{t.count}</span>}
            </button>
          ))}
        </div>
      )}
      {problem && <div className="warn-strip" role="alert">oproxy did not answer ({problem}), so this page is incomplete.</div>}
      <div className="surface-body">{children}</div>
    </div>
  );
}

function RuleBadge({ kind, variant }) {
  return <span className={`rule-badge rb-${variant || 'match'}`}>{kind}</span>;
}

function RuleTable({ rows, onToggle, onEdit, onDelete, emptyTitle, emptyDesc }) {
  const columns = '36px 2.4fr 1.4fr 96px';
  return (
    <div className="rule-list">
      <div className="rule-head-rich" style={{ gridTemplateColumns: columns }}>
        <div></div>
        <div>Match</div>
        <div>Action</div>
        <div></div>
      </div>
      {rows.length === 0 && (
        <div className="empty" style={{ padding: '40px 24px', textAlign: 'left', maxWidth: 480 }}>
          <div style={{ fontWeight: 600, marginBottom: 6, color: 'var(--text)' }}>{emptyTitle || 'No rules yet'}</div>
          {emptyDesc && <div style={{ fontSize: 12, color: 'var(--text-mid)', lineHeight: 1.6 }}>{emptyDesc}</div>}
          <div style={{ marginTop: 10, fontSize: 12, color: 'var(--text-faint)' }}>Press <span className="key">+</span> to add one.</div>
        </div>
      )}
      {rows.map((r, i) => (
        <div key={i} className={'rule-row rule-row-rich' + (r.on ? '' : ' off')} style={{ gridTemplateColumns: columns }}>
          <div className="col-toggle">
            <Toggle label={`Toggle rule ${r.name || i + 1}`} on={r.on} onChange={enabled => onToggle(r, enabled)} />
          </div>
          <div className="col-match-rich col-match">
            {r.match
              ? <code className="rule-pattern" title={r.match}>{r.match}</code>
              : <span className="mute" style={{ fontSize: 11 }}>all requests</span>}
          </div>
          <div className="col-action-rich">
            {r.actionKind && <RuleBadge kind={r.actionKind} variant="action" />}
            <span className="rule-action-text" title={r.action}>{r.action}</span>
            {r.meta && <span className="meta">{r.meta}</span>}
          </div>
          <div className="col-act">
            {onEdit && <button className="copy-btn" onClick={() => onEdit(r)} aria-label={`Edit rule ${r.name || i + 1}`}>edit</button>}
            {onDelete && <button className="copy-btn" onClick={() => onDelete(r)} aria-label={`Delete rule ${r.name || i + 1}`}>×</button>}
          </div>
        </div>
      ))}
    </div>
  );
}

// ─── Rules surface ──────────────────────────────────────────────────────

const EMPTY_LOCATION = {
  host: null,
  path: null,
  port: null,
  protocol: null,
  query: null,
  methods: [],
  wire_protocol: null,
  application_protocol: null,
  body_mode: null,
  mode: 'glob',
};

function summarizeLocation(loc) {
  if (!loc) return null;
  const parts = [];
  if (loc.host) parts.push(loc.host);
  if (loc.path) parts.push(loc.path);
  if (loc.port) parts.push(`:${loc.port}`);
  if (loc.query) parts.push(`?${loc.query}`);
  if (loc.methods && loc.methods.length) parts.push(`method:${loc.methods.join(',')}`);
  if (loc.protocol) parts.push(`scheme:${loc.protocol}`);
  if (loc.wire_protocol) parts.push(`wire:${locationWireLabel(loc.wire_protocol)}`);
  if (loc.application_protocol) parts.push(`app:${locationAppLabel(loc.application_protocol)}`);
  if (loc.body_mode) parts.push(`body:${locationBodyLabel(loc.body_mode)}`);
  return parts.join(' · ') || null;
}

// ── React modal overlay ─────────────────────────────────────────────────

/** Without `onSave` the dialog only shows things, so its one button closes it. */
function Modal({ title, onClose, onSave, saveLabel = 'Save', width = 660, children }) {
  const [saveOnce] = React.useState(() => oneAtATime(async save => {
    try { await save(); } catch (error) { notifyError(error); }
  }));
  const ref = React.useRef(null);
  // Read before `autoFocus` moves it.
  const opener = React.useRef(document.activeElement);
  const edited = React.useRef(false);
  const leave = async () => { if (await mayDiscard(edited.current)) onClose(); };
  React.useEffect(() => {
    const h = (e) => { if (e.key === 'Escape') leave(); };
    document.addEventListener('keydown', h);
    return () => document.removeEventListener('keydown', h);
  }, [onClose]);

  // Take focus so the keyboard works on the dialog, and hand it back on close.
  React.useEffect(() => {
    const previous = opener.current;
    if (!ref.current.contains(document.activeElement)) ref.current.focus();
    return () => previous?.focus?.();
  }, []);

  return (
    <div className="ui-dialog-backdrop" onClick={e => { if (e.target === e.currentTarget) leave(); }}>
      <div ref={ref} tabIndex={-1} onKeyDown={event => keepFocusInside(ref.current, event)} onChange={() => { edited.current = !!onSave; }} className="ui-dialog ui-form-dialog" role="dialog" aria-modal="true" aria-label={title}
        style={{ maxWidth: width, width: '92vw', maxHeight: '92vh', outline: 'none', display: 'flex', flexDirection: 'column' }}
        onClick={e => e.stopPropagation()}>
        <h3 style={{ margin: '0 0 12px', flexShrink: 0 }}>{title}</h3>
        <div style={{ flex: '0 1 auto', minHeight: 0, overflowY: 'auto' }}>{children}</div>
        <div className="ui-dialog-actions" style={{ flexShrink: 0 }}>
          <button className="btn ghost" onClick={onClose}>{onSave ? 'Cancel' : 'Close'}</button>
          {onSave && <button className="btn primary" onClick={() => saveOnce(onSave)}>{saveLabel}</button>}
        </div>
      </div>
    </div>
  );
}

function Field({ label, hint, children, row }) {
  return (
    <label className="ui-field" style={row ? { flexDirection: 'row', alignItems: 'center', gap: 8 } : {}}>
      <span style={row ? { flexShrink: 0, minWidth: 80 } : {}}>{label}</span>
      {children}
      {hint && <span style={{ fontSize: 11, color: 'var(--text-faint)', marginTop: 2, gridColumn: '1 / -1' }}>{hint}</span>}
    </label>
  );
}

// ── Location editor ─────────────────────────────────────────────────────

const METHODS = ['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'CONNECT', 'OPTIONS', 'HEAD'];
const WIRE_PROTOCOLS = [
  ['http1', 'HTTP/1.1'],
  ['http2', 'HTTP/2'],
  ['http3', 'HTTP/3'],
  ['socks5', 'SOCKS5'],
  ['websocket', 'WebSocket upgrade'],
];
const APP_PROTOCOLS = [
  ['http', 'HTTP'],
  ['grpc', 'gRPC'],
  ['sse', 'SSE'],
  ['graphql', 'GraphQL'],
  ['json', 'JSON'],
  ['binary', 'Binary'],
];
const BODY_MODES = [
  ['empty', 'Empty'],
  ['full', 'Full'],
  ['stream_bytes', 'Stream bytes'],
  ['stream_messages', 'Stream messages'],
  ['frames', 'Frames'],
  ['tunnel', 'Tunnel'],
];
const TRAFFIC_KINDS = [
  ['any', 'Any'],
  ['http', 'HTTP'],
  ['websocket', 'WS'],
  ['grpc', 'gRPC'],
  ['tunnel', 'Tunnel'],
];

const locationLabel = (pairs, value, fallback = value || '') => pairs.find(([v]) => v === value)?.[1] || fallback;
const locationWireLabel = value => locationLabel(WIRE_PROTOCOLS, value);
const locationAppLabel = value => locationLabel(APP_PROTOCOLS, value);
const locationBodyLabel = value => locationLabel(BODY_MODES, value);

function locationTrafficKind(loc = {}) {
  if (loc.body_mode === 'tunnel' || loc.wire_protocol === 'socks5') return 'tunnel';
  if (loc.body_mode === 'frames' || loc.wire_protocol === 'websocket') return 'websocket';
  if (loc.application_protocol === 'grpc' || loc.body_mode === 'stream_messages') return 'grpc';
  if (loc.application_protocol === 'http' || ['http1', 'http2', 'http3'].includes(loc.wire_protocol) || loc.protocol) return 'http';
  return 'any';
}

function applyTrafficKind(loc, kind) {
  const next = { ...loc };
  if (kind === 'any') {
    next.protocol = null;
    next.wire_protocol = null;
    next.application_protocol = null;
    next.body_mode = null;
  } else if (kind === 'http') {
    next.application_protocol = next.application_protocol === 'grpc' ? null : (next.application_protocol || 'http');
    if (next.wire_protocol === 'websocket' || next.wire_protocol === 'socks5') next.wire_protocol = null;
    if (['frames', 'tunnel', 'stream_messages'].includes(next.body_mode)) next.body_mode = null;
  } else if (kind === 'websocket') {
    next.wire_protocol = 'websocket';
    next.application_protocol = null;
    next.body_mode = 'frames';
  } else if (kind === 'grpc') {
    next.wire_protocol = next.wire_protocol === 'websocket' || next.wire_protocol === 'socks5' ? 'http2' : (next.wire_protocol || 'http2');
    next.application_protocol = 'grpc';
    next.body_mode = 'stream_messages';
  } else if (kind === 'tunnel') {
    next.wire_protocol = null;
    next.application_protocol = null;
    next.body_mode = 'tunnel';
  }
  return next;
}

function locationHasAdvanced(loc) {
  return !!(loc.query || loc.port || loc.protocol || loc.wire_protocol || loc.application_protocol || loc.body_mode);
}

// Live example of what the pattern would match, used below the Path+Mode row
function patternExample(path, mode) {
  if (!path) return null;
  try {
    if (mode === 'regex') {
      // Browsers take flags such as `(?i)` separately, and do not know all of them.
      const [, flags = '', pattern] = path.match(/^(?:\(\?([imsUx]+)\))?(.*)$/s);
      if (/[Ux]/.test(flags)) return null;
      const re = new RegExp(pattern, [...new Set(flags)].join(''));
      const samples = ['/api/123', '/api/users/456', '/api/v2/items'];
      const matches = samples.filter(s => re.test(s));
      return matches.length ? `e.g. matches: ${matches.join(', ')}` : 'no sample matches — check pattern';
    } else {
      // glob: * matches segment chars, ** matches across /
      const escaped = path.replace(/[.+^${}()|[\]\\]/g, '\\$&').replace(/\*\*/g, '__DSTAR__').replace(/\*/g, '[^/]*').replace(/\?/g, '[^/]').replace(/__DSTAR__/g, '.*');
      const re = new RegExp(`^${escaped}$`);
      const samples = ['/api/users', '/api/v2/users', path.replace(/\*/g, 'foo')];
      const matches = [...new Set(samples)].filter(s => re.test(s));
      const example = matches.length ? `e.g. matches: ${matches.join(', ')}` : null;
      return path.includes('?') ? 'Here ? stands for any one character. To match the query, use Query under Advanced filters.' : example;
    }
  } catch (error) { return error.message; }
}

function LocationEditor({ loc, onChange }) {
  const set = (k, v) => onChange({ ...loc, [k]: v || null });
  const toggleMethod = (m) => {
    const cur = loc.methods || [];
    onChange({ ...loc, methods: cur.includes(m) ? cur.filter(x => x !== m) : [...cur, m] });
  };
  const [advOpen, setAdvOpen] = React.useState(() => locationHasAdvanced(loc));
  const lbl = { fontSize: 12, color: 'var(--text-faint)', whiteSpace: 'nowrap' };
  const example = patternExample(loc.path, loc.mode || 'glob');
  const queryHint = loc.mode === 'regex'
    ? { placeholder: 'key=value', title: 'Looked for anywhere in the query' }
    : { placeholder: '*key=value*', title: 'Compared with the whole query, so put * on both sides to find one parameter' };

  return (
    <div style={{ background: 'rgba(0,0,0,0.04)', borderRadius: 6, padding: '10px 12px', marginBottom: 10 }}>
      <div style={{ fontSize: 10.5, fontWeight: 600, textTransform: 'uppercase', letterSpacing: '0.07em', color: 'var(--text-faint)', marginBottom: 8 }}>
        Location — leave blank to match all
      </div>
      {/* Traffic kind chips */}
      <div style={{ display: 'flex', alignItems: 'center', gap: '6px 10px', flexWrap: 'wrap', marginBottom: 8 }}>
        <span style={lbl}>Kind</span>
        <div className="chip-group">
          {TRAFFIC_KINDS.map(([value, label]) => (
            <button key={value} type="button"
              className={'chip' + (locationTrafficKind(loc) === value ? ' on' : '')}
              aria-pressed={locationTrafficKind(loc) === value}
              onClick={() => onChange(applyTrafficKind(loc, value))}>
              {label}
            </button>
          ))}
        </div>
      </div>
      {/* Host + Path side by side */}
      <div style={{ display: 'grid', gridTemplateColumns: 'max-content 1fr max-content 1fr', gap: '5px 10px', alignItems: 'center', marginBottom: 4 }}>
        <span style={lbl}>Host</span>
        <input className="cmp-input" value={loc.host || ''} onChange={e => set('host', e.target.value)} placeholder="api.example.com" />
        <span style={lbl}>Path</span>
        {/* Path + mode selector inline */}
        <div style={{ display: 'flex', gap: 4 }}>
          <input className="cmp-input" style={{ flex: 1 }} value={loc.path || ''} onChange={e => set('path', e.target.value)} placeholder="/api/*" />
          <select className="cmp-input" style={{ flexShrink: 0, width: 90 }} value={loc.mode || 'glob'} onChange={e => onChange({ ...loc, mode: e.target.value })}>
            <option value="glob">Glob</option>
            <option value="regex">Regex</option>
          </select>
        </div>
      </div>
      {/* Live pattern example */}
      {example && <div style={{ fontSize: 11, color: 'var(--text-faint)', marginBottom: 6, paddingLeft: 2 }}>{example}</div>}
      {/* Methods row */}
      <div style={{ display: 'flex', alignItems: 'center', gap: '4px 10px', flexWrap: 'wrap', marginBottom: 6 }}>
        <span style={{ ...lbl, marginRight: 2 }}>Methods</span>
        {METHODS.map(m => (
          <label key={m} style={{ display: 'flex', alignItems: 'center', gap: 3, fontSize: 12, cursor: 'pointer', whiteSpace: 'nowrap' }}>
            <input type="checkbox" checked={(loc.methods || []).includes(m)} onChange={() => toggleMethod(m)} />
            {m}
          </label>
        ))}
        <span style={{ fontSize: 11, color: 'var(--text-faint)', marginLeft: 2 }}>(blank = any)</span>
      </div>
      {/* Advanced toggle */}
      <button type="button" onClick={() => setAdvOpen(o => !o)}
        style={{ background: 'none', border: 'none', cursor: 'pointer', fontSize: 11, color: 'var(--text-faint)', padding: '2px 0', display: 'flex', alignItems: 'center', gap: 4 }}>
        <span style={{ display: 'inline-block', transform: advOpen ? 'rotate(90deg)' : 'none', transition: 'transform 0.15s', fontSize: 10 }}>▶</span>
        Advanced filters {locationHasAdvanced(loc) ? <span style={{ color: 'var(--c-2xx)', fontSize: 10 }}>●</span> : null}
      </button>
      {advOpen && (
        <div style={{ display: 'grid', gridTemplateColumns: 'max-content 1fr max-content 1fr', gap: '5px 10px', alignItems: 'center', marginTop: 8 }}>
          <span style={lbl}>Query</span>
          <input className="cmp-input" value={loc.query || ''} onChange={e => set('query', e.target.value)} {...queryHint} />
          <span style={lbl}>Port</span>
          <input className="cmp-input" type="number" min="1" max="65535" value={loc.port || ''} onChange={e => set('port', e.target.value ? Number(e.target.value) : null)} placeholder="any" />

          <span style={lbl}>Scheme</span>
          <select className="cmp-input" value={loc.protocol || ''} onChange={e => set('protocol', e.target.value)}>
            <option value="">any</option>
            <option value="http">http</option>
            <option value="https">https</option>
          </select>
          <span style={lbl}>Wire</span>
          <select className="cmp-input" value={loc.wire_protocol || ''} onChange={e => set('wire_protocol', e.target.value)}>
            <option value="">any</option>
            {WIRE_PROTOCOLS.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
          </select>

          <span style={lbl}>App</span>
          <select className="cmp-input" value={loc.application_protocol || ''} onChange={e => set('application_protocol', e.target.value)}>
            <option value="">any</option>
            {APP_PROTOCOLS.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
          </select>
          <span style={lbl}>Body</span>
          <select className="cmp-input" value={loc.body_mode || ''} onChange={e => set('body_mode', e.target.value)}>
            <option value="">any</option>
            {BODY_MODES.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
          </select>
        </div>
      )}
    </div>
  );
}

// ── Actions editor (for RewriteRuleSet) ────────────────────────────────

const ACTION_TYPES = [
  { value: 'set_header', label: 'Set header' },
  { value: 'append_header', label: 'Append header' },
  { value: 'remove_header', label: 'Remove header' },
  { value: 'set_query_param', label: 'Set query param' },
  { value: 'remove_query_param', label: 'Remove query param' },
  { value: 'set_host', label: 'Set host' },
  { value: 'set_path', label: 'Set path' },
  { value: 'set_status', label: 'Set status code' },
  { value: 'replace_body', label: 'Replace body' },
  { value: 'redirect', label: 'Redirect' },
  { value: 'block', label: 'Block' },
];

function defaultAction(type) {
  switch (type) {
    case 'set_header': return { type, name: '', value: '' };
    case 'append_header': return { type, name: '', value: '' };
    case 'remove_header': return { type, name: '' };
    case 'set_query_param': return { type, name: '', value: '' };
    case 'remove_query_param': return { type, name: '' };
    case 'set_host': return { type, value: '' };
    case 'set_path': return { type, pattern: '', replacement: '' };
    case 'set_status': return { type, code: 200 };
    case 'replace_body': return { type, pattern: '', replacement: '' };
    case 'redirect': return { type, status: 302, location: '' };
    case 'block': return { type, status: 403 };
    default: return { type: 'set_header', name: '', value: '' };
  }
}

function summarizeActions(actions) {
  if (!actions || !actions.length) return 'no actions';
  return actions.map(a => {
    switch (a.type) {
      case 'set_header': return `set ${a.name}`;
      case 'append_header': return `append ${a.name}`;
      case 'remove_header': return `rm ${a.name}`;
      case 'set_query_param': return `?${a.name}=…`;
      case 'remove_query_param': return `rm ?${a.name}`;
      case 'set_host': return `host→${a.value}`;
      case 'set_path': return `path ${a.pattern}→${a.replacement}`;
      case 'set_status': return `${a.code}`;
      case 'replace_body': return `body ${a.pattern}→${a.replacement}`;
      case 'redirect': return `→${a.location || a.status}`;
      case 'block': return `block ${a.status}`;
      default: return a.type;
    }
  }).join(', ');
}

function ActionRow({ action, onChange, onRemove }) {
  const set = (k, v) => onChange({ ...action, [k]: v });
  const inp = (props) => <input className="cmp-input" style={{ flex: 1, minWidth: 60 }} {...props} />;
  return (
    <div style={{ display: 'flex', gap: 6, alignItems: 'center', marginBottom: 6 }}>
      <select className="cmp-input" style={{ flexShrink: 0, width: 160 }}
        value={action.type} onChange={e => onChange(defaultAction(e.target.value))}>
        {ACTION_TYPES.map(t => <option key={t.value} value={t.value}>{t.label}</option>)}
      </select>
      {(action.type === 'set_header' || action.type === 'append_header') && <>
        <div style={{ flex: 1, minWidth: 60, position: 'relative' }}>
          {inp({ value: action.name || '', onChange: e => set('name', e.target.value), placeholder: 'header-name', style: { width: '100%', boxSizing: 'border-box', ...(((action.name || '').toLowerCase() === 'x-oproxy-admin-token') ? { borderColor: 'var(--c-warn, #f5a623)' } : {}) } })}
          {((action.name || '').toLowerCase() === 'x-oproxy-admin-token') && (
            <span title="This header carries the admin token of oproxy, so it is never sent on or recorded." style={{ position: 'absolute', right: 6, top: '50%', transform: 'translateY(-50%)', color: 'var(--c-warn, #f5a623)', fontSize: 13, pointerEvents: 'none', userSelect: 'none' }}>⚠</span>
          )}
        </div>
        {inp({ value: action.value || '', onChange: e => set('value', e.target.value), placeholder: 'value' })}
      </>}
      {action.type === 'remove_header' && <>
        <div style={{ flex: 1, minWidth: 60, position: 'relative' }}>
          {inp({ value: action.name || '', onChange: e => set('name', e.target.value), placeholder: 'header-name', style: { width: '100%', boxSizing: 'border-box', ...(((action.name || '').toLowerCase() === 'x-oproxy-admin-token') ? { borderColor: 'var(--c-warn, #f5a623)' } : {}) } })}
          {((action.name || '').toLowerCase() === 'x-oproxy-admin-token') && (
            <span title="This header carries the admin token of oproxy, so it is never sent on or recorded." style={{ position: 'absolute', right: 6, top: '50%', transform: 'translateY(-50%)', color: 'var(--c-warn, #f5a623)', fontSize: 13, pointerEvents: 'none', userSelect: 'none' }}>⚠</span>
          )}
        </div>
      </>}
      {(action.type === 'set_query_param') && <>
        {inp({ value: action.name || '', onChange: e => set('name', e.target.value), placeholder: 'param' })}
        {inp({ value: action.value || '', onChange: e => set('value', e.target.value), placeholder: 'value' })}
      </>}
      {action.type === 'remove_query_param' &&
        inp({ value: action.name || '', onChange: e => set('name', e.target.value), placeholder: 'param' })}
      {action.type === 'set_host' &&
        inp({ value: action.value || '', onChange: e => set('value', e.target.value), placeholder: 'staging.example.com' })}
      {action.type === 'set_path' && <>
        {inp({ value: action.pattern || '', onChange: e => set('pattern', e.target.value), placeholder: '^/api/v1' })}
        {inp({ value: action.replacement || '', onChange: e => set('replacement', e.target.value), placeholder: '/api/v2' })}
      </>}
      {action.type === 'set_status' &&
        <input className="cmp-input" type="number" min="100" max="599" style={{ width: 80 }}
          value={action.code || 200} onChange={e => set('code', Number(e.target.value))} />}
      {action.type === 'replace_body' && <>
        {inp({ value: action.pattern || '', onChange: e => set('pattern', e.target.value), placeholder: 'find regex' })}
        <textarea className="cmp-input" rows={2} style={{ flex: 1, fontFamily: 'var(--font-mono)', fontSize: 12 }}
          value={action.replacement || ''} onChange={e => set('replacement', e.target.value)} placeholder="replacement" />
      </>}
      {action.type === 'redirect' && <>
        <input className="cmp-input" type="number" min="300" max="399" style={{ width: 70 }}
          value={action.status || 302} onChange={e => set('status', Number(e.target.value))} />
        {inp({ value: action.location || '', onChange: e => set('location', e.target.value), placeholder: 'https://…' })}
      </>}
      {action.type === 'block' &&
        <input className="cmp-input" type="number" min="400" max="599" style={{ width: 80 }}
          value={action.status || 403} onChange={e => set('status', Number(e.target.value))} />}
      <button className="copy-btn" onClick={onRemove} title="Remove action" style={{ flexShrink: 0 }}>×</button>
    </div>
  );
}

function ActionsEditor({ actions, onChange }) {
  const add = () => onChange([...actions, defaultAction('set_header')]);
  const update = (i, a) => onChange(actions.map((x, j) => j === i ? a : x));
  const remove = (i) => onChange(actions.filter((_, j) => j !== i));
  const dragIdx = React.useRef(null);
  const onDragStart = (i) => { dragIdx.current = i; };
  const onDragOver = (e, i) => {
    e.preventDefault();
    if (dragIdx.current === null || dragIdx.current === i) return;
    const next = [...actions];
    const [moved] = next.splice(dragIdx.current, 1);
    next.splice(i, 0, moved);
    dragIdx.current = i;
    onChange(next);
  };
  return (
    <div>
      <div style={{ fontSize: 10.5, fontWeight: 600, textTransform: 'uppercase', letterSpacing: '0.07em', color: 'var(--text-faint)', marginBottom: 8 }}>
        Actions  <span style={{ fontWeight: 400, textTransform: 'none', letterSpacing: 0, fontSize: 11 }}>— applied in order, drag to reorder</span>
      </div>
      {actions.map((a, i) => (
        <div key={i} draggable onDragStart={() => onDragStart(i)} onDragOver={e => onDragOver(e, i)} onDragEnd={() => { dragIdx.current = null; }}
          style={{ display: 'flex', alignItems: 'flex-start', gap: 6, marginBottom: 6 }}>
          <span style={{ color: 'var(--text-faint)', fontSize: 11, cursor: 'grab', padding: '6px 2px', userSelect: 'none', lineHeight: 1 }} title="Drag to reorder">⠿</span>
          <span style={{ fontSize: 10, color: 'var(--text-faint)', minWidth: 14, textAlign: 'right', paddingTop: 8, flexShrink: 0 }}>{i + 1}</span>
          <div style={{ flex: 1 }}>
            <ActionRow action={a} onChange={a2 => update(i, a2)} onRemove={() => remove(i)} />
          </div>
        </div>
      ))}
      {actions.length === 0 && (
        <div style={{ fontSize: 12, color: 'var(--text-faint)', marginBottom: 8 }}>No actions yet — add at least one.</div>
      )}
      <button className="btn ghost" style={{ fontSize: 12, marginTop: 4 }} onClick={add}>+ Add action</button>
    </div>
  );
}

// ── RuleSet modal ───────────────────────────────────────────────────────

function validateActions(actions) {
  for (let i = 0; i < actions.length; i++) {
    const a = actions[i];
    const idx = `Action ${i + 1} (${ACTION_TYPES.find(t => t.value === a.type)?.label || a.type})`;
    if (a.type === 'set_header' || a.type === 'append_header' || a.type === 'remove_header') {
      if (!a.name?.trim()) return `${idx}: header name is required`;
    }
    if (a.type === 'set_header' || a.type === 'append_header') {
      if (!a.value?.trim()) return `${idx}: header value is required`;
    }
    if (a.type === 'set_query_param' || a.type === 'remove_query_param') {
      if (!a.name?.trim()) return `${idx}: param name is required`;
    }
    if (a.type === 'set_query_param') {
      if (!a.value?.trim()) return `${idx}: param value is required`;
    }
    if (a.type === 'set_host') {
      if (!a.value?.trim()) return `${idx}: target host is required`;
    }
    if (a.type === 'set_path') {
      if (!a.pattern?.trim()) return `${idx}: path pattern is required`;
    }
    if (a.type === 'replace_body') {
      if (!a.pattern?.trim()) return `${idx}: body find pattern is required`;
    }
    if (a.type === 'redirect') {
      if (!a.location?.trim()) return `${idx}: redirect location is required`;
    }
  }
  return null;
}

function RuleSetModal({ rule, onClose, onSave }) {
  const isNew = !rule?.id;
  const [name, setName] = React.useState(rule?.name || '');
  const [enabled, setEnabled] = React.useState(rule ? rule.enabled : true);
  const [appliesTo, setAppliesTo] = React.useState((rule?.applies_to || 'both').toLowerCase());
  const [loc, setLoc] = React.useState(rule?.location ? { ...EMPTY_LOCATION, ...rule.location } : { ...EMPTY_LOCATION });
  const [actions, setActions] = React.useState(rule?.actions || []);

  const save = async () => {
    if (!name.trim()) { notifyError('Name is required'); return; }
    const actionError = validateActions(actions);
    if (actionError) { notifyError(actionError); return; }
    await onSave({ name: name.trim(), enabled, applies_to: appliesTo, location: loc, actions });
  };

  return (
    <Modal title={isNew ? 'New rule set' : `Edit — ${rule.name}`} onClose={onClose} onSave={save}>
      {/* Name + Applies-to + Enabled on one row */}
      <div style={{ display: 'flex', gap: 8, alignItems: 'center', marginBottom: 10 }}>
        <input className="cmp-input" style={{ flex: 1 }} value={name} onChange={e => setName(e.target.value)} placeholder="e.g. Add CORS headers" autoFocus />
        <select className="cmp-input" style={{ flexShrink: 0, width: 'auto' }} value={appliesTo} onChange={e => setAppliesTo(e.target.value)}>
          <option value="both">Req &amp; Resp</option>
          <option value="request">Request</option>
          <option value="response">Response</option>
        </select>
        <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 13, cursor: 'pointer', flexShrink: 0 }}>
          <Toggle on={enabled} onChange={setEnabled} label="Enabled" />
          Enabled
        </label>
      </div>
      <LocationEditor loc={loc} onChange={setLoc} />
      <ActionsEditor actions={actions} onChange={setActions} />
    </Modal>
  );
}

// ── Map Local path field: type a path, upload a file, or paste content ────
// Uploaded/pasted fixtures are stored server-side in storage/map-local/ and
// referenced by name — no restart needed, served on the next matching request.

const FIXTURES_URL = '/admin/map-local-rules/fixtures';
const fixtureUrl = name => `${FIXTURES_URL}/${encodeURIComponent(name)}`;

function MapLocalPathField({ value, onChange, onInline, inlineBody, hint, placeholder }) {
  const fileRef = React.useRef(null);
  const [busy, setBusy] = React.useState(false);
  const pasteOpen = inlineBody != null;

  // Binary/large files: upload to the managed fixtures dir and reference by name.
  const onFile = async (e) => {
    const f = e.target.files?.[0];
    if (!f) { return; }
    setBusy(true);
    try {
      const { name } = await sendFile(fixtureUrl(f.name), f);
      onChange(name);
      notifyOk(`Uploaded "${name}" — referenced by this rule.`);
    } catch (err) { notifyError(err); }
    finally { setBusy(false); e.target.value = ''; }
  };

  // Paste: stash the content on the rule as inline_body; it is written to
  // storage/map-local/ atomically when the rule is saved. No separate request.
  // When opening on an existing managed fixture, load its current content so
  // editing shows what was previously pasted/uploaded.
  const togglePaste = async () => {
    if (pasteOpen) { onInline(null); return; }
    const name = value.trim();
    const isManagedName = name && !name.startsWith('/') && !name.includes('/');
    if (!isManagedName) {
      onInline('');
      if (!name) { onChange('pasted.json'); }
      return;
    }
    setBusy(true);
    try {
      const res = await callApi(fixtureUrl(name));
      if (res.status === 404) { onInline(''); return; }
      const content = await (await checked(res)).arrayBuffer();
      try { onInline(new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(content)); }
      catch { notifyError(`${name} is not text, so it can only be replaced by an upload`); }
    } catch (err) { notifyError(err); }
    finally { setBusy(false); }
  };

  return (
    <div style={{ gridColumn: '2' }}>
      <div style={{ display: 'flex', gap: 6 }}>
        <input className="cmp-input" style={{ flex: 1 }} value={value} onChange={e => onChange(e.target.value)} placeholder={placeholder} />
        <button type="button" className="copy-btn" disabled={busy} onClick={() => fileRef.current?.click()}>{busy ? '…' : 'upload'}</button>
        <button type="button" className={'copy-btn' + (pasteOpen ? ' on' : '')} onClick={togglePaste}>paste</button>
        <input ref={fileRef} type="file" style={{ display: 'none' }} onChange={onFile} />
      </div>
      {pasteOpen && (
        <div style={{ marginTop: 6, display: 'grid', gap: 4 }}>
          <div style={{ fontSize: 11, color: 'var(--text-faint)' }}>
            Paste content below and set the file name above (e.g. <code>users.json</code>). It's saved to storage/map-local/ when you click Save.
          </div>
          <textarea className="cmp-input" rows={5} style={{ fontFamily: 'monospace', fontSize: 12 }} value={inlineBody} onChange={e => onInline(e.target.value)} placeholder="paste file content…" autoFocus />
        </div>
      )}
      {hint && <div style={{ fontSize: 11, color: 'var(--text-faint)', marginTop: 4, lineHeight: 1.5 }}>{hint}</div>}
    </div>
  );
}

// ── Generic simple rule modal (Map Remote / Map Local / Access) ──────────

function SimpleRuleModal({ title, rule, extraFields, onClose, onSave }) {
  const isNew = !rule;
  const [name, setName] = React.useState(rule?.name || '');
  // Show the required marker immediately and validate after blur or save.
  const [nameTouched, setNameTouched] = React.useState(false);
  const [enabled, setEnabled] = React.useState(rule ? rule.enabled : true);
  const [loc, setLoc] = React.useState(rule?.location ? { ...EMPTY_LOCATION, ...rule.location } : { ...EMPTY_LOCATION });
  const [extra, setExtra] = React.useState(() => {
    const init = {};
    (extraFields || []).forEach(f => { init[f.key] = rule?.[f.key] ?? f.default ?? ''; });
    return init;
  });
  const setE = (k, v) => setExtra(p => ({ ...p, [k]: v }));
  const nameMissing = nameTouched && !name.trim();

  const save = async () => {
    if (!name.trim()) { setNameTouched(true); notifyError('Name is required'); return; }
    await onSave({ name: name.trim(), enabled, location: loc, ...extra });
  };

  return (
    <Modal title={title} onClose={onClose} onSave={save}>
      {/* Name + Enabled on one row */}
      <div style={{ display: 'flex', gap: 10, alignItems: 'center', marginBottom: nameMissing ? 4 : 10 }}>
        <input className={'cmp-input' + (nameMissing ? ' invalid' : '')} style={{ flex: 1 }} value={name}
               onChange={e => setName(e.target.value)}
               onBlur={() => setNameTouched(true)}
               placeholder="Name *" aria-required="true" autoFocus />
        <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 13, cursor: 'pointer', flexShrink: 0 }}>
          <Toggle on={enabled} onChange={setEnabled} label="Enabled" />
          Enabled
        </label>
      </div>
      {nameMissing && (
        <div style={{ fontSize: 11, color: 'var(--c-5xx)', marginTop: -6, marginBottom: 10 }}>
          Name is required
        </div>
      )}
      <LocationEditor loc={loc} onChange={setLoc} />
      {(extraFields || []).map(f => (
        <div key={f.key} style={{ display: 'grid', gridTemplateColumns: 'max-content 1fr', gap: '5px 10px', alignItems: f.type === 'file' ? 'start' : 'center' }}>
          <span style={{ fontSize: 12, color: 'var(--text-faint)', whiteSpace: 'nowrap', marginTop: f.type === 'file' ? 7 : 0 }}>{f.label}</span>
          {f.type === 'file'
            ? <MapLocalPathField
              value={extra[f.key] ?? ''}
              onChange={v => setE(f.key, v)}
              onInline={b => setExtra(p => ({ ...p, inline_body: b == null ? undefined : b }))}
              inlineBody={extra.inline_body}
              hint={f.hint} placeholder={f.placeholder} />
            : f.type === 'select'
              ? <select className="cmp-input" value={extra[f.key] ?? ''} onChange={e => setE(f.key, e.target.value)}>
                {(f.options || []).map(o => <option key={o.value} value={o.value}>{o.label}</option>)}
              </select>
              : <input className="cmp-input" value={extra[f.key] ?? ''} onChange={e => setE(f.key, e.target.value)} placeholder={f.placeholder} />
          }
          {f.hint && f.type !== 'file' && <span style={{ fontSize: 11, color: 'var(--text-faint)', gridColumn: '2', marginTop: -2 }}>{f.hint}</span>}
        </div>
      ))}
    </Modal>
  );
}

// ── Generic rule list ───────────────────────────────────────────────────

function GenericRuleList({ store, showDisabled, renderExtra, onEdit, emptyTitle, emptyDesc }) {
  const { rules, change, remove } = store;
  const visible = showDisabled ? rules : rules.filter(r => r.enabled);
  return (
    <div className="rule-list">
      {rules.length === 0 && (
        <div className="empty" style={{ padding: '40px 24px', textAlign: 'left', maxWidth: 520 }}>
          <div style={{ fontWeight: 600, marginBottom: 6, color: 'var(--text)' }}>{emptyTitle || 'No rules yet'}</div>
          {emptyDesc && <div style={{ fontSize: 12, color: 'var(--text-mid)', lineHeight: 1.6 }}>{emptyDesc}</div>}
          <div style={{ marginTop: 10, fontSize: 12, color: 'var(--text-faint)' }}>Press <span className="key">+</span> to add one.</div>
        </div>
      )}
      {rules.length > 0 && visible.length === 0 && <div className="empty">All rules are disabled. Tick “Show disabled” to see them.</div>}
      {visible.map((r, i) => {
        const locStr = summarizeLocation(r.location);
        return (
          <div key={r.id || i} className={'rule-row rule-row-rich' + (r.enabled ? '' : ' off')}>
            <div className="col-toggle">
              <Toggle label={`Toggle ${r.name || i + 1}`} on={!!r.enabled} onChange={enabled => change(r.id, { enabled })} />
            </div>
            <div className="col-name" title={r.name}>{r.name || <span className="mute">—</span>}</div>
            <div className="col-match-rich col-match">
              {locStr
                ? <code className="rule-pattern" title={locStr}>{locStr}</code>
                : <span className="mute" style={{ fontSize: 11 }}>all requests</span>}
            </div>
            <div className="col-action-rich" style={{ fontSize: 12 }}>
              {renderExtra(r)}
            </div>
            <div className="col-act">
              <button className="copy-btn" onClick={() => onEdit(r)}>edit</button>
              <button className="copy-btn" onClick={() => remove(r.id, `Delete "${r.name}"?`)} aria-label={`Delete ${r.name}`}>×</button>
            </div>
          </div>
        );
      })}
    </div>
  );
}

const APPLIES_TO_LABEL = { request: '↑ Req', response: '↓ Resp', both: '↕ Both' };

// ── Rules tab (RewriteRuleSet) ──────────────────────────────────────────

function RuleSetTab({ store, editTarget, setEditTarget, showDisabled }) {
  const { rules, reload, change, save, remove } = store;
  const dragIdx = React.useRef(null);
  const [dragOver, setDragOver] = React.useState(null);

  const onDragStart = (i) => { dragIdx.current = i; };
  const onDragOver = (e, i) => {
    e.preventDefault();
    setDragOver(i);
  };
  const onDrop = async (i) => {
    setDragOver(null);
    if (dragIdx.current === null || dragIdx.current === i) { dragIdx.current = null; return; }
    const next = [...rules];
    const [moved] = next.splice(dragIdx.current, 1);
    next.splice(i, 0, moved);
    dragIdx.current = null;
    try { await sendJson('/admin/rule-sets/reorder', 'PATCH', { ids: next.map(r => r.id) }); await reload(); }
    catch (e) { notifyError(e); }
  };

  const visible = showDisabled ? rules : rules.filter(r => r.enabled);

  return (
    <>
      <div className="rule-list">
        {visible.length === 0 && (
          <div className="empty" style={{ padding: '40px 24px', textAlign: 'left', maxWidth: 520 }}>
            <div style={{ fontWeight: 600, marginBottom: 6, color: 'var(--text)' }}>{rules.length === 0 ? 'No rule sets' : 'All rules are disabled'}</div>
            <div style={{ fontSize: 12, color: 'var(--text-mid)', lineHeight: 1.6 }}>
              {rules.length === 0 ? 'Rule sets match by location and run an ordered list of actions — set headers, redirect, block, rewrite paths, and more.' : 'Toggle "Show disabled" to see them.'}
            </div>
            {rules.length === 0 && <div style={{ marginTop: 10, fontSize: 12, color: 'var(--text-faint)' }}>Press <span className="key">+</span> to add one.</div>}
          </div>
        )}
        {visible.map((r, i) => {
          const locStr = summarizeLocation(r.location);
          const actStr = summarizeActions(r.actions);
          const appLabel = APPLIES_TO_LABEL[(r.applies_to || 'both').toLowerCase()] || '↕ Both';
          return (
            <div key={r.id || i}
              draggable
              onDragStart={() => onDragStart(rules.indexOf(r))}
              onDragOver={e => onDragOver(e, rules.indexOf(r))}
              onDrop={() => onDrop(rules.indexOf(r))}
              onDragEnd={() => { dragIdx.current = null; setDragOver(null); }}
              className={'rule-row rule-row-rich' + (r.enabled ? '' : ' off') + (dragOver === rules.indexOf(r) ? ' drag-over' : '')}
              style={{ cursor: 'default' }}>
              <div className="col-toggle" style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                <span style={{ color: 'var(--text-faint)', cursor: 'grab', fontSize: 14, userSelect: 'none', lineHeight: 1 }} title="Drag to reorder">⠿</span>
                <Toggle label={`Toggle ${r.name}`} on={!!r.enabled} onChange={enabled => change(r.id, { enabled })} />
              </div>
              <div className="col-name" title={r.name}>{r.name || <span className="mute">—</span>}</div>
              <div className="col-match-rich col-match">
                {locStr
                  ? <code className="rule-pattern" title={locStr}>{locStr}</code>
                  : <span className="mute" style={{ fontSize: 11 }}>all requests</span>}
              </div>
              <div className="col-action-rich" style={{ fontSize: 12 }}>
                <RuleBadge kind={appLabel} variant="action" />
                <span className="rule-action-text" title={actStr}>{actStr}</span>
              </div>
              <div className="col-act">
                <button className="copy-btn" onClick={() => setEditTarget(r)}>edit</button>
                <button className="copy-btn" onClick={() => remove(r.id, `Delete "${r.name}"?`)} aria-label={`Delete ${r.name}`}>×</button>
              </div>
            </div>
          );
        })}
      </div>
      {(editTarget !== undefined) && (
        <RuleSetModal
          rule={editTarget}
          onClose={() => setEditTarget(undefined)}
          onSave={async rule => { if (await save(editTarget, rule)) setEditTarget(undefined); }}
        />
      )}
    </>
  );
}

// ── Map Remote tab ──────────────────────────────────────────────────────

function MapRemoteTab({ store, editTarget, setEditTarget, showDisabled }) {
  const [testResults, setTestResults] = React.useState({}); // id -> {loading, ok, status, error}

  const testConnection = async (r) => {
    setTestResults(prev => ({ ...prev, [r.id]: { loading: true } }));
    try {
      const res = await sendJson('/admin/map-remote-rules/test', 'POST', { destination: r.destination });
      const body = await res.json().catch(() => ({}));
      setTestResults(prev => ({ ...prev, [r.id]: { loading: false, ok: body.ok, status: body.status, error: body.error } }));
    } catch (e) {
      setTestResults(prev => ({ ...prev, [r.id]: { loading: false, ok: false, error: e.message || String(e) } }));
    }
    setTimeout(() => setTestResults(prev => { const n = { ...prev }; delete n[r.id]; return n; }), 6000);
  };

  const fields = [{ key: 'destination', label: 'Destination URL', placeholder: 'http://10.0.0.1:3000', hint: 'Origin is replaced; path and query are preserved.' }];

  return (
    <>
      <GenericRuleList
        store={store} showDisabled={showDisabled}
        renderExtra={r => {
          const tr = testResults[r.id];
          return (
            <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <code className="rule-pattern" style={{ color: 'var(--c-2xx)' }}>{r.destination}</code>
              <button className="copy-btn" onClick={e => { e.stopPropagation(); testConnection(r); }} disabled={tr?.loading} title="Test connection to destination">
                {tr?.loading ? '…' : 'Test'}
              </button>
              {tr && !tr.loading && (
                <span style={{ fontSize: 11, color: tr.ok ? 'var(--c-2xx)' : 'var(--c-5xx)', whiteSpace: 'nowrap' }}>
                  {tr.ok ? `✓ ${tr.status || 'ok'}` : `✗ ${tr.error || 'unreachable'}`}
                </span>
              )}
            </div>
          );
        }}
        onEdit={setEditTarget}
        emptyTitle="No Map Remote rules"
        emptyDesc="Map Remote routes matching requests to a different upstream origin. The path and query string are preserved — only the origin changes." />
      {editTarget !== undefined && (
        <SimpleRuleModal
          title={editTarget && editTarget.id ? `Edit — ${editTarget.name}` : 'New Map Remote rule'}
          rule={editTarget || null}
          extraFields={fields}
          onClose={() => setEditTarget(undefined)}
          onSave={async rule => { if (await store.save(editTarget, rule)) setEditTarget(undefined); }}
        />
      )}
    </>
  );
}

// ── Map Local tab ───────────────────────────────────────────────────────

function MapLocalTab({ store, editTarget, setEditTarget, showDisabled }) {
  const [preview, setPreview] = React.useState(null);

  const fields = [{ key: 'file_path', label: 'Local path', type: 'file', placeholder: 'users.json or /absolute/path/or/dir', hint: 'Upload or paste to store a fixture in storage/map-local/, or type any path. A file is returned for every matching request; a directory maps the whole request path to a file inside it, and answers 502 if there is none.' }];

  return (
    <>
      <GenericRuleList
        store={store} showDisabled={showDisabled}
        renderExtra={r => (
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <code className="rule-pattern" style={{ fontSize: 11, wordBreak: 'break-all' }}>{r.file_path}</code>
            {r.file_path && !r.file_path.endsWith('/') && (
              <button className="copy-btn" style={{ flexShrink: 0 }} onClick={() => setPreview(r.file_path.split(/[\\/]/).pop())} title="Preview fixture content">
                Preview
              </button>
            )}
          </div>
        )}
        onEdit={setEditTarget}
        emptyTitle="No Map Local rules"
        emptyDesc="Map Local serves a local file (or directory) as the response for matching requests, bypassing the upstream entirely. Great for mocking API endpoints from fixture files." />
      {editTarget !== undefined && (
        <SimpleRuleModal
          title={editTarget && editTarget.id ? `Edit — ${editTarget.name}` : 'New Map Local rule'}
          rule={editTarget || null}
          extraFields={fields}
          onClose={() => setEditTarget(undefined)}
          onSave={async rule => { if (await store.save(editTarget, rule)) setEditTarget(undefined); }}
        />
      )}
      {preview && <FixturePreview name={preview} onClose={() => setPreview(null)} />}
    </>
  );
}

// ── Fixtures browser tab ────────────────────────────────────────────────

/** Shows a fixture: pictures as pictures, text as text, and of anything else that it is neither. */
function FixturePreview({ name, onClose }) {
  const [shown, setShown] = React.useState(<p className="dialog-note">Loading…</p>);
  React.useEffect(() => {
    let picture = null;
    let open = true;
    const load = async () => {
      const file = await (await checked(await callApi(fixtureUrl(name)))).blob();
      const bytes = await file.arrayBuffer();
      if (!open) return;
      const type = pictureType(name);
      if (type) {
        picture = URL.createObjectURL(new Blob([bytes], { type }));
        setShown(<img className="fixture-picture" src={picture} alt={name} />);
        return;
      }
      try {
        setShown(<pre className="fixture-text">{new TextDecoder('utf-8', { fatal: true }).decode(bytes) || '(empty file)'}</pre>);
      } catch {
        setShown(<p className="dialog-note">{name} is not text ({window.fmtBytes(file.size)}), so there is nothing to show here. Clients get it as it is.</p>);
      }
    };
    load().catch(error => { if (open) { notifyError(error); onClose(); } });
    return () => { open = false; URL.revokeObjectURL(picture); };
  }, [name]);
  return <Modal title={`Preview — ${name}`} onClose={onClose}>{shown}</Modal>;
}

const PICTURES = { svg: 'svg+xml', jpg: 'jpeg', ico: 'x-icon' };
const pictureType = name => {
  const [, kind] = /\.(png|jpe?g|gif|webp|avif|svg|ico|bmp)$/i.exec(name) || [];
  return kind && `image/${PICTURES[kind.toLowerCase()] || kind.toLowerCase()}`;
};

function FixturesTab() {
  const [fixtures, load] = useServer(FIXTURES_URL, []);
  const [preview, setPreview] = React.useState(null);
  const [uploading, setUploading] = React.useState(false);

  const deleteFixture = async (name) => {
    if (!await confirmAction(`Delete fixture "${name}"?`, 'Delete', 'danger')) return;
    await sendJson(fixtureUrl(name), 'DELETE').catch(e => { if (e.status !== 404) notifyError(e); });
    await load();
  };

  const uploadFixture = async () => {
    const input = document.createElement('input');
    input.type = 'file';
    input.onchange = async (e) => {
      const file = e.target.files?.[0];
      if (!file) return;
      setUploading(true);
      try {
        if (file.name.endsWith('.json')) {
          try { JSON.parse(await file.text()); }
          catch (err) {
            if (!await confirmAction(`"${file.name}" is not valid JSON: ${err.message}\n\nUpload anyway?`, 'Upload', 'warn')) {
              setUploading(false); return;
            }
          }
        }
        await sendFile(fixtureUrl(file.name), file);
        await load();
      } catch (err) { notifyError(err); }
      setUploading(false);
    };
    input.click();
  };

  return (
    <div style={{ padding: '12px 16px' }}>
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', marginBottom: 12 }}>
        <div style={{ fontSize: 10.5, color: 'var(--text-faint)', textTransform: 'uppercase', letterSpacing: '0.08em' }}>
          {fixtures.length} fixture{fixtures.length !== 1 ? 's' : ''} in storage/map-local/
        </div>
        <button className="btn ghost" onClick={uploadFixture} disabled={uploading}>
          {uploading ? 'Uploading…' : '↑ Upload fixture'}
        </button>
      </div>
      {fixtures.length === 0 && (
        <div className="empty">No fixture files. Upload a file or use the Map Local inline editor to create one.</div>
      )}
      {fixtures.map(f => (
        <div key={f.name} style={{ display: 'flex', alignItems: 'center', gap: 10, padding: '7px 0', borderBottom: '1px solid var(--border-soft)' }}>
          <code style={{ flex: 1, fontSize: 12, color: 'var(--text)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
            {f.name}
          </code>
          <span style={{ fontSize: 11, color: 'var(--text-faint)', whiteSpace: 'nowrap' }}>
            {f.size != null ? (f.size < 1024 ? `${f.size} B` : `${(f.size / 1024).toFixed(1)} KB`) : ''}
          </span>
          <button className="copy-btn" onClick={() => setPreview(f.name)} aria-label={`Preview ${f.name}`}>Preview</button>
          <button className="copy-btn" onClick={() => deleteFixture(f.name)} style={{ color: 'var(--c-5xx)' }}>Delete</button>
        </div>
      ))}
      {preview && <FixturePreview name={preview} onClose={() => setPreview(null)} />}
    </div>
  );
}

// ── Access tab ──────────────────────────────────────────────────────────

function AccessTab({ store, editTarget, setEditTarget, showDisabled }) {

  const fields = [{
    key: 'action', label: 'Action', type: 'select', default: 'block',
    options: [{ value: 'block', label: 'Block — deny matching requests (403)' }, { value: 'allow', label: 'Allow — only allow matching (block everything else)' }],
  }];

  const accessBadge = (r) => (
    <RuleBadge
      kind={r.action === 'allow' ? 'ALLOW' : 'BLOCK'}
      variant={r.action === 'allow' ? 'any' : 'action'}
    />
  );

  return (
    <>
      <div style={{ padding: '10px 16px', fontSize: 12, color: 'var(--text-mid)', lineHeight: 1.6 }}>
        <strong>Block</strong> rules 403 matching requests. <strong>Allow</strong> rules create an allowlist — if any exist, only matching requests pass. Block takes priority over Allow.
      </div>
      <GenericRuleList
        store={store} showDisabled={showDisabled}
        renderExtra={accessBadge}
        onEdit={setEditTarget}
        emptyTitle="No access rules"
        emptyDesc="Block specific hosts or paths, or build an allowlist to restrict which requests the proxy forwards." />
      {editTarget !== undefined && (
        <SimpleRuleModal
          title={editTarget && editTarget.id ? `Edit — ${editTarget.name}` : 'New access rule'}
          rule={editTarget || null}
          extraFields={fields}
          onClose={() => setEditTarget(undefined)}
          onSave={async rule => { if (await store.save(editTarget, rule)) setEditTarget(undefined); }}
        />
      )}
    </>
  );
}

// ── Main RulesSurface ───────────────────────────────────────────────────

const ENDPOINTS = {
  rules: '/admin/rule-sets',
  mapremote: '/admin/map-remote-rules',
  maplocal: '/admin/map-local-rules',
  access: '/admin/access-rules',
};

/** Throttling that was chosen but not applied. It outlives a visit to another page. */
let keptThrottle = null;

function RulesSurface({ createFrom, target, onThrottled }) {
  const [tab, setTab] = React.useState(target?.tab || 'rules');

  // Apply assistant-driven tab navigation (workspace rules.open_tab action)
  React.useEffect(() => {
    if (target) setTab(target.tab);
  }, [target]);
  const stores = {
    rules: useRules(ENDPOINTS.rules),
    mapremote: useRules(ENDPOINTS.mapremote),
    maplocal: useRules(ENDPOINTS.maplocal),
    access: useRules(ENDPOINTS.access),
  };
  const store = stores[tab];
  const [{ enabled = false, latency_ms: latency = 0, bandwidth_limit_kbps: downKbps }, loadThrottle] = useServer('/admin/throttling', {});
  const throttle = { enabled, latency, downKbps: downKbps || 0 };
  const [throttleDraft, setThrottleDraft] = React.useState(keptThrottle);
  const draftThrottle = (cfg) => { keptThrottle = cfg; setThrottleDraft(cfg); };
  const [showDisabled, setShowDisabled] = React.useState(true);
  // editTarget: undefined = modal closed, null = new rule, object = editing that rule
  const [rsEdit, setRsEdit] = React.useState(undefined);
  const [mrEdit, setMrEdit] = React.useState(undefined);
  const [mlEdit, setMlEdit] = React.useState(undefined);
  const [acEdit, setAcEdit] = React.useState(undefined);

  // Pre-fill from create-from-session action
  React.useEffect(() => {
    if (!createFrom) return;
    if (createFrom._contextAction === 'mapremote') {
      setTab('mapremote');
      setMrEdit(createFrom);
    } else if (createFrom._contextAction === 'maplocal') {
      setTab('maplocal');
      setMlEdit(createFrom);
    } else if (createFrom._contextAction === 'access') {
      setTab('access');
      setAcEdit(createFrom);
    } else {
      setTab('rules');
      setRsEdit(createFrom);
    }
  }, [createFrom]);

  const saveThrottle = async (cfg) => {
    try {
      await sendJson('/admin/throttling', 'PUT', {
        enabled: !!cfg.enabled,
        latency_ms: Number(cfg.latency) || 0,
        bandwidth_limit_kbps: Number(cfg.downKbps) || 0,
      });
      draftThrottle(null);
      await loadThrottle();
      onThrottled();
    } catch (e) { notifyError(`Failed to save throttling: ${e.message || e}`); }
  };

  const openAdd = () => {
    if (tab === 'rules') setRsEdit(null);
    if (tab === 'mapremote') setMrEdit(null);
    if (tab === 'maplocal') setMlEdit(null);
    if (tab === 'access') setAcEdit(null);
    // 'fixtures' and 'throttle' have no add-rule action
  };

  // Export: download the current tab's rules as JSON
  const exportRules = () => {
    const filename = `oproxy-${tab}-${new Date().toISOString().slice(0, 10)}.json`;
    const blob = new Blob([JSON.stringify(store.rules, null, 2)], { type: 'application/json' });
    const a = document.createElement('a'); a.href = URL.createObjectURL(blob); a.download = filename; a.click();
  };

  // Import: upload JSON and POST each rule that is not here yet
  const importRules = async () => {
    const input = document.createElement('input'); input.type = 'file'; input.accept = '.json';
    input.onchange = async (e) => {
      const file = e.target.files?.[0]; if (!file) return;
      try {
        const data = JSON.parse(await file.text());
        const arr = Array.isArray(data) ? data : [data];
        const endpoint = ENDPOINTS[tab];
        const withoutId = rule => JSON.stringify({ ...rule, id: '' });
        // The page may show rules that someone else has deleted meanwhile.
        const present = new Set((await readNow(endpoint)).map(withoutId));
        const missing = arr.filter(rule => !present.has(withoutId(rule)));
        const known = arr.length - missing.length;
        const failures = [];
        for (const rule of missing) {
          await sendJson(endpoint, 'POST', { ...rule, id: '' })
            .catch(err => failures.push(`"${rule.name || '?'}": ${err.message}`));
        }
        const result = `Imported ${plural(missing.length - failures.length, 'rule')}${known ? `, left out ${known} already here` : ''}`;
        if (failures.length > 0) notifyError(`${result}. Not imported: ${failures.join('; ')}`);
        else notifyOk(result);
        await store.reload();
      } catch (err) { notifyError(`${file.name} cannot be imported: ${err.message}`); }
    };
    input.click();
  };

  const tabs = [
    { key: 'rules', label: 'Rules', ariaLabel: 'Rule sets', count: stores.rules.rules.length },
    { key: 'mapremote', label: 'Map Remote', count: stores.mapremote.rules.length },
    { key: 'maplocal', label: 'Map Local', count: stores.maplocal.rules.length },
    { key: 'fixtures', label: 'Fixtures' },
    { key: 'access', label: 'Access', count: stores.access.rules.length },
    { key: 'throttle', label: 'Throttling', count: throttle.enabled ? '●' : null },
  ];

  const actions = tab !== 'throttle' && tab !== 'fixtures' && (
    <div style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
      <label style={{ display: 'flex', alignItems: 'center', gap: 5, fontSize: 12, color: 'var(--text-faint)', cursor: 'pointer', userSelect: 'none' }}>
        <input type="checkbox" checked={showDisabled} onChange={e => setShowDisabled(e.target.checked)} style={{ cursor: 'pointer' }} />
        Show disabled
      </label>
      <button className="btn ghost" onClick={importRules} title="Import rules from JSON">Import</button>
      <button className="btn ghost" onClick={exportRules} title="Export rules as JSON">Export</button>
      <button className="btn primary" onClick={openAdd}>
        <span style={{ fontSize: 14, lineHeight: 0 }}>＋</span> Add rule
      </button>
    </div>
  );

  return (
    <SurfaceShell
      title="Rules"
      sub="location-based rules evaluated in order on every proxied request"
      tabs={tabs} activeTab={tab} onTab={setTab}
      actions={actions}>
      {tab === 'rules' && <RuleSetTab store={store} editTarget={rsEdit} setEditTarget={setRsEdit} showDisabled={showDisabled} />}
      {tab === 'mapremote' && <MapRemoteTab store={store} editTarget={mrEdit} setEditTarget={setMrEdit} showDisabled={showDisabled} />}
      {tab === 'maplocal' && <MapLocalTab store={store} editTarget={mlEdit} setEditTarget={setMlEdit} showDisabled={showDisabled} />}
      {tab === 'fixtures' && <FixturesTab />}
      {tab === 'access' && <AccessTab store={store} editTarget={acEdit} setEditTarget={setAcEdit} showDisabled={showDisabled} />}
      {tab === 'throttle' && <ThrottleControls cfg={throttleDraft || throttle} saved={throttle} onChange={draftThrottle} onSave={saveThrottle} />}
    </SurfaceShell>
  );
}

// ─── Throttle ───────────────────────────────────────────────────────────

const THROTTLE_PRESETS = [
  { name: 'Wifi', latency: 2, downKbps: 30000 },
  { name: '3G fast', latency: 80, downKbps: 1600 },
  { name: '3G slow', latency: 200, downKbps: 400 },
  { name: 'Edge / 2G', latency: 800, downKbps: 240 },
];
// The sliders go further when the API or a file has set more.
const MAX_LATENCY = 1000;
const MAX_KBPS = 30000;

function ThrottleControls({ cfg, saved, onChange, onSave }) {
  const changed = ['enabled', 'latency', 'downKbps'].some(key => cfg[key] !== saved[key]);
  const isChosen = p => cfg.enabled && cfg.latency === p.latency && cfg.downKbps === p.downKbps;
  return (
    <div className="throttle-card">
      <div className="head">
        <div className="row" style={{ alignItems: 'flex-start' }}>
          <div>
            <h3>Network throttling</h3>
            <div className="desc">Inject latency and clamp response bandwidth for proxied traffic.</div>
          </div>
          <div className="spacer" />
          <div className="row" style={{ gap: 8 }}>
            <span className="mute" style={{ fontSize: 11 }}>Enabled</span>
            <Toggle label="Enable network throttling" on={cfg.enabled} onChange={v => onChange({ ...cfg, enabled: v })} />
          </div>
        </div>
        <div className="preset-row">
          {THROTTLE_PRESETS.map(({ name, ...limits }) => (
            <button key={name} className={'preset' + (isChosen(limits) ? ' on' : '')} aria-pressed={isChosen(limits)}
              onClick={() => onChange({ enabled: true, ...limits })}>{name}</button>
          ))}
        </div>
      </div>
      <div className="body">
        <div className="throttle-row">
          <div className="label">latency</div>
          <input type="range" aria-label="Throttle latency milliseconds" min={0} max={Math.max(MAX_LATENCY, saved.latency)} value={cfg.latency} onChange={e => onChange({ ...cfg, latency: +e.target.value })} />
          <div className="val">{cfg.latency} ms</div>
        </div>
        <div className="throttle-row">
          <div className="label">download</div>
          <input type="range" aria-label="Throttle download kilobits per second" min={0} max={Math.max(MAX_KBPS, saved.downKbps)} value={cfg.downKbps} onChange={e => onChange({ ...cfg, downKbps: +e.target.value })} />
          <div className="val">{cfg.downKbps ? cfg.downKbps + ' kbps' : '∞'}</div>
        </div>
      </div>
      <div style={{ padding: '0 16px 12px', display: 'flex', justifyContent: 'flex-end', alignItems: 'center', gap: 10 }}>
        {changed && <span className="mute" style={{ fontSize: 11 }}>Not applied yet</span>}
        <button className="btn primary" disabled={!changed} onClick={() => onSave(cfg)}>Apply throttling</button>
      </div>
    </div>
  );
}

// ─── Breakpoints surface ───────────────────────────────────────────────
// ── Breakpoint modal ────────────────────────────────────────────────────

const EMPTY_BP_LOC = {
  host: null,
  path: null,
  port: null,
  protocol: null,
  query: null,
  methods: [],
  wire_protocol: null,
  application_protocol: null,
  body_mode: null,
  mode: 'glob',
};

const BREAKPOINT_TIERS = [
  { value: 'body', label: 'Body', hint: 'Waits for the whole body, then lets you change it and the headers.' },
  { value: 'head', label: 'Head', hint: 'Lets you change the headers. The body is not waited for, so this also works for streams.' },
  { value: 'frame', label: 'Frame', hint: 'Holds each WebSocket message or gRPC message by itself.' },
  { value: 'tunnel', label: 'Tunnel', hint: 'Holds a CONNECT or SOCKS5 tunnel before it opens.' },
];

function BreakpointModal({ rule, onClose, onSave }) {
  const isNew = !rule?.id;
  const [loc, setLoc] = React.useState(rule?.location || EMPTY_BP_LOC);
  const [bpType, setBpType] = React.useState(rule?.bp_type || 'Request');
  const [tier, setTier] = React.useState(rule?.tier || 'body');
  const lbl = { fontSize: 12, color: 'var(--text-faint)', whiteSpace: 'nowrap' };
  const save = () => onSave({ location: loc, bp_type: bpType, tier });
  return (
    <Modal title={isNew ? 'Add breakpoint' : 'Edit breakpoint'} onClose={onClose} onSave={save}>
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 10 }}>
        <span style={lbl}>Pause</span>
        <select className="cmp-input" style={{ width: 'auto' }} value={bpType} onChange={e => setBpType(e.target.value)} autoFocus>
          <option value="Request">Requests</option>
          <option value="Response">Responses</option>
        </select>
        <span style={{ ...lbl, marginLeft: 6 }}>to edit</span>
        <select className="cmp-input" style={{ width: 'auto' }} aria-label="What a breakpoint holds" value={tier} onChange={e => {
          const nextTier = e.target.value;
          setTier(nextTier);
          if (nextTier === 'frame') setLoc(prev => applyTrafficKind(prev, 'websocket'));
          if (nextTier === 'tunnel') setLoc(prev => applyTrafficKind(prev, 'tunnel'));
        }}>
          {BREAKPOINT_TIERS.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
        </select>
        <span style={{ ...lbl, marginLeft: 6 }}>matching</span>
      </div>
      <p className="dialog-note" style={{ margin: '0 0 10px' }}>{BREAKPOINT_TIERS.find(({ value }) => value === tier)?.hint}</p>
      <LocationEditor loc={loc} onChange={setLoc} />
    </Modal>
  );
}

/** Messages as they were changed here but not sent on yet, by id. They outlive a visit to another page. */
let keptEdits = {};

const PENDING_URL = '/admin/breakpoints/pending';

/** The held message as text, for people to change. */
const editable = ({ status, headers, body, body_encoding: encoding }) => ({
  status, headers: headersToText(headers), body: body || '', binary: !!encoding, edited: false,
});

function HeldMessage({ held, edit, onEdit, onResolve }) {
  const [open, setOpen] = React.useState(!!edit);
  const isRequest = !!held.context.Request;
  const message = held.context.Request || held.context.Response;
  const shown = edit || editable(message);
  const change = part => onEdit({ ...shown, ...part, edited: true });
  const address = message.uri || message.request_uri || '';
  const kind = isRequest ? message.method : 'RESP';
  return (
    <>
      <div className="qrow" style={{ cursor: 'pointer' }} onClick={() => setOpen(!open)}>
        <span className="cell-method" data-m={kind} style={{ fontSize: 11 }}>{kind}</span>
        <span className="tag-badge bp">BP</span>
        <div style={{ flex: 1, minWidth: 0 }}>
          <div className="url">
            {/* Proxied requests carry the full URL, others only the path. */}
            {!/^\w+:\/\//.test(address) && <span className="host">{message.host || ''}</span>}
            <span className="path">{window.redactText(address)}</span>
          </div>
          <div className="when">{isRequest ? 'Request' : `Response ${message.status}`}{shown.edited && ' · changed, not sent yet'}</div>
        </div>
        <div className="acts" onClick={e => e.stopPropagation()}>
          <button className="btn sm ghost" aria-expanded={open} onClick={() => setOpen(!open)}>{open ? 'Close' : 'View and edit'}</button>
          <button className="btn sm" onClick={() => onResolve('drop')}>Abort</button>
          <button className="btn sm primary" onClick={() => onResolve(shown.edited ? 'modify' : 'continue')}><Icon name="resume" size={10} /> {shown.edited ? 'Resume with changes' : 'Resume'}</button>
        </div>
      </div>
      {open && (
        <div className="held-editor">
          {!isRequest && (
            <label className="status-field">Status
              <input className="cmp-input" type="number" min="100" max="999" value={shown.status} onChange={e => change({ status: e.target.value })} />
            </label>
          )}
          <div className="held-fields">
            <label>
              <span>{isRequest ? 'Request Body' : 'Response Body'}{shown.binary && ' (binary, read-only)'}</span>
              <textarea className="cmp-input" rows={14}
                readOnly={shown.binary}
                title={shown.binary ? 'Binary body, shown as base64. It is passed on unchanged.' : undefined}
                value={shown.body}
                onChange={e => change({ body: e.target.value })}
                placeholder="(empty body)" />
            </label>
            <label>
              <span>Headers (Name: Value, one per line)</span>
              <textarea className="cmp-input" rows={14}
                value={shown.headers}
                onChange={e => change({ headers: e.target.value })}
                placeholder="Content-Type: application/json" />
            </label>
          </div>
          <div style={{ display: 'flex', gap: 8, marginTop: 10, justifyContent: 'flex-end' }}>
            <button className="btn sm" onClick={() => onResolve('drop')}>Abort</button>
            <button className="btn sm" onClick={() => onResolve('continue')}>Resume unchanged</button>
            <button className="btn sm primary" onClick={() => onResolve('modify')}>Modify &amp; Resume</button>
          </div>
        </div>
      )}
    </>
  );
}

/** What is sent on for a held message. Throws if the changes cannot be read. */
function resolution(held, action, edit) {
  if (action !== 'modify' || !edit) return { action: action === 'modify' ? 'continue' : action };
  const [[kind, message]] = Object.entries(held.context);
  const status = Number(edit.status);
  if (kind === 'Response' && !(Number.isInteger(status) && status >= 100 && status <= 999)) {
    throw new Error('The status has to be a number from 100 to 999');
  }
  return {
    action,
    context: { [kind]: { ...message, ...(kind === 'Response' && { status }), headers: headersFromText(edit.headers), body: edit.body } },
  };
}

function breakpointRow(rule) {
  const loc = rule.location || {};
  return {
    id: rule.id,
    name: [loc.host, loc.path, loc.query].filter(Boolean).join(' · ') || 'any',
    match: summarizeLocation(loc),
    action: rule.bp_type,
    meta: `${rule.tier || 'body'} · ${loc.mode || 'glob'}`,
    on: !!rule.enabled,
    rule,
  };
}

function BreakpointsSurface({ createFrom }) {
  const store = useRules('/admin/breakpoints');
  const bps = store.rules.map(breakpointRow);
  const active = bps.filter(row => row.on);
  const [paused, setPaused] = React.useState([]);
  const [diagnostics, setDiagnostics] = React.useState([]);
  const [bpEdit, setBpEdit] = React.useState(undefined); // undefined=closed, null=new, obj=editing
  const [edits, setEdits] = React.useState(keptEdits);
  React.useEffect(() => { keptEdits = edits; }, [edits]);
  const [diagOpen, setDiagOpen] = React.useState(false);

  const loadPending = React.useMemo(() => inOrder(() => Promise.all([
    fetchJson(PENDING_URL, null),
    fetchJson('/admin/breakpoints/diagnostics', null),
  ]), ([held, diag]) => {
    if (held) {
      setPaused(held);
      setEdits(all => Object.fromEntries(Object.entries(all).filter(([id]) => held.some(one => one.id === id))));
    }
    if (diag) setDiagnostics(diag.slice(-5).reverse());
  }), []);

  // Pre-fill from create-from-session action
  React.useEffect(() => { if (createFrom) setBpEdit(createFrom); }, [createFrom]);

  React.useEffect(() => {
    loadPending();
    return onSessionChanges(loadPending);
  }, [loadPending]);

  const saveBp = async (rule) => { if (await store.save(bpEdit, rule)) setBpEdit(undefined); };

  const sendOn = (held, action) => sendJson(`${PENDING_URL}/${encodeURIComponent(held.id)}/resolve`, 'POST', resolution(held, action, edits[held.id]));
  /** Changes stay on screen if they cannot be sent. */
  const resolve = async (held, action) => {
    try { await sendOn(held, action); } catch (error) { notifyError(error); }
    await loadPending();
  };
  const disableAll = async () => {
    const held = await fetchJson(PENDING_URL, paused);
    if (held.length > 0 && !await confirmAction(`Disable all breakpoints? This also sends on ${plural(held.length, 'held message')} unchanged.`, 'Disable all')) return;
    await Promise.all(active.map(({ id }) => store.change(id, { enabled: false })));
    await Promise.all((await fetchJson(PENDING_URL, held)).map(one => sendOn(one, 'continue').catch(notifyError)));
    await loadPending();
  };

  const actions = (
    <>
      <button className="btn ghost" disabled={active.length === 0} onClick={disableAll}>Disable all</button>
      <button className="btn primary" onClick={() => setBpEdit(null)}><span style={{ fontSize: 14, lineHeight: 0 }}>＋</span> Add breakpoint</button>
    </>
  );

  return (
    <SurfaceShell
      title="Breakpoints"
      sub={`${plural(paused.length, 'message')} held · ${active.length} of ${plural(bps.length, 'rule')} active`}
      actions={actions}>
      <div style={{ padding: '16px 16px 8px' }}>
        <div style={{ fontSize: 10.5, color: 'var(--text-faint)', textTransform: 'uppercase', letterSpacing: '0.08em', marginBottom: 8 }}>
          Held now
        </div>
      </div>
      <div className="queue">
        {paused.length === 0 && <div className="empty-q">Nothing is held. Requests and replies that match a rule below wait here.</div>}
        {paused.map(held => (
          <HeldMessage key={held.id} held={held} edit={edits[held.id]}
            onEdit={edit => setEdits(all => ({ ...all, [held.id]: edit }))}
            onResolve={action => resolve(held, action)} />
        ))}
      </div>
      {/* Diagnostics — collapsible, shown above rules */}
      {diagnostics.length > 0 && (
        <div style={{ padding: '12px 16px 0' }}>
          <button
            className="copy-btn"
            style={{ fontSize: 10.5, textTransform: 'uppercase', letterSpacing: '0.08em', color: 'var(--text-faint)', padding: '2px 0', marginBottom: diagOpen ? 8 : 0 }}
            onClick={() => setDiagOpen(o => !o)}
            aria-expanded={diagOpen}>
            {diagOpen ? '▾' : '▸'} Diagnostics ({diagnostics.length})
          </button>
          {diagOpen && (
            <div className="queue">
              {diagnostics.map((d, i) => (
                <div key={`${d.at || i}-${d.rule_id || i}`} className="qrow">
                  <span className="tag-badge bp">{d.tier || 'bp'}</span>
                  <div>
                    <div className="url">
                      <span className="host">{d.host || ''}</span><span className="path">{d.path || ''}</span>
                    </div>
                    <div className="when">{d.reason || 'Breakpoint rule skipped'} · {d.body_mode || 'unknown body mode'} · {d.wire_protocol || 'unknown protocol'}</div>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
      <div style={{ padding: '20px 16px 8px' }}>
        <div style={{ fontSize: 10.5, color: 'var(--text-faint)', textTransform: 'uppercase', letterSpacing: '0.08em', marginBottom: 8 }}>
          Breakpoint rules
        </div>
      </div>
      <RuleTable
        rows={bps}
        onToggle={({ id }, enabled) => store.change(id, { enabled })}
        onEdit={row => setBpEdit(row.rule)}
        onDelete={({ id }) => store.remove(id, 'Delete this breakpoint?')}
      />
      {bpEdit !== undefined && (
        <BreakpointModal
          rule={bpEdit}
          onClose={() => setBpEdit(undefined)}
          onSave={saveBp}
        />
      )}
    </SurfaceShell>
  );
}

// ─── Inspectors surface ────────────────────────────────────────────────
const PLUGIN_META = {
  AccessControlMiddleware: { icon: 'shield', label: 'Access Control', desc: 'Blocks or allows requests based on Location rules (host, path, method). Block rules 403 on match; Allow rules create an allowlist.', config: '/rules' },
  CaptureFilterMiddleware: { icon: 'filter', label: 'Capture Filter', desc: 'Controls which hosts are recorded into the session log. Configure in the Capture Filter surface.', config: '/capture-filter' },
  MapRemoteMiddleware: { icon: 'route', label: 'Map Remote', desc: 'Routes matching requests to a different upstream origin. Path and query string are preserved. Configure in Rules → Map Remote.', config: '/rules' },
  ThrottlingMiddleware: { icon: 'clock', label: 'Throttle', desc: 'Injects latency and clamps bandwidth on proxied responses. Configure in Rules → Throttling.', config: '/rules' },
  UnifiedRewriteMiddleware: { icon: 'rules', label: 'Rewrite Rules', desc: 'Applies Location-matched rule sets: set/remove headers, redirect, block, rewrite host/path/query, and more.', config: '/rules' },
  BreakpointMiddleware: { icon: 'pause', label: 'Breakpoints', desc: 'Pauses requests or responses matching a pattern, allowing manual inspection and editing before forwarding.', config: '/breakpoints' },
  JwtInspectorMiddleware: { icon: 'cert', label: 'JWT Inspector', desc: 'Decodes JWT tokens in Authorization and cookie headers. Decoded claims appear in the session detail panel.', config: null },
  GraphQLInspectorMiddleware: { icon: 'filter', label: 'GraphQL Inspector', desc: 'Parses GraphQL operations from request bodies. Operation name and type shown in the session detail panel.', config: null },
  GrpcInspectorMiddleware: { icon: 'list', label: 'gRPC Inspector', desc: 'Decodes gRPC frames (application/grpc). Frame type and message shown in the session detail panel.', config: null },
  InspectionMiddleware: { icon: 'inspector', label: 'Traffic Inspector', desc: 'Records request/response pairs to the session log and broadcasts change events via SSE.', config: null },
  MapLocalMiddleware: { icon: 'save', label: 'Map Local', desc: 'Serves local files as responses for matching requests, bypassing the upstream. Configure in Rules → Map Local.', config: '/rules' },
  MockMiddleware: { icon: 'shield', label: 'Mock Server', desc: 'Returns synthetic responses for matching path patterns, short-circuiting the real upstream.', config: '/mock' },
  'InspectionMiddleware:response-pass': { icon: 'inspector', label: 'Traffic Inspector (generated replies)', desc: 'Records replies that did not come from the server, such as those from Map Local, Mock and Lua.', config: null },
  LuaEngineMiddleware: { icon: 'bolt', label: 'Lua Engine', desc: 'Runs sandboxed Lua 5.4 scripts per-request. Scripts managed in the Lua Scripts surface.', config: '/lua' },
};

function InspectorsSurface() {
  const [plugins, setPlugins] = React.useState([]);
  React.useEffect(() => {
    fetchJson('/admin/plugins', { plugins: [] }).then(data => setPlugins(data.plugins || []));
  }, []);

  return (
    <SurfaceShell title="Inspectors" sub={`${plugins.length} middleware plugins active in proxy chain`}>
      {plugins.length === 0 && <div className="empty">No inspector plugins registered.</div>}
      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fill, minmax(min(340px, 100%), 1fr))', gap: 12, padding: 16 }}>
        {plugins.map(name => {
          const meta = PLUGIN_META[name] || { icon: 'inspector', label: name, desc: 'Active in the proxy middleware chain.', config: null };
          return (
            <div key={name} className="insp-card" style={{ margin: 0 }}>
              <div className="head">
                <Icon name={meta.icon} size={15} stroke={1.6} />
                <h3>{meta.label}</h3>
                <div className="right">
                  <span className="tag-badge" style={{ background: 'rgba(16,185,129,0.12)', color: 'var(--c-2xx)', border: '1px solid rgba(16,185,129,0.25)', fontFamily: 'var(--font-mono)', fontSize: 10 }}>active</span>
                </div>
              </div>
              <div className="body" style={{ paddingTop: 6 }}>
                <p style={{ margin: 0, color: 'var(--text-mid)', fontSize: 12, lineHeight: 1.6 }}>{meta.desc}</p>
                <p style={{ margin: '8px 0 0', color: 'var(--text-faint)', fontSize: 11 }}>managed by runtime configuration</p>
              </div>
            </div>
          );
        })}
      </div>
    </SurfaceShell>
  );
}

async function computeCertFingerprint(pemText) {
  try {
    const b64 = pemText.replace(/-----[^-]+-----/g, '').replace(/\s+/g, '');
    const der = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
    const hash = await crypto.subtle.digest('SHA-256', der);
    return Array.from(new Uint8Array(hash)).map(b => b.toString(16).padStart(2, '0').toUpperCase()).join(':');
  } catch { return null; }
}

// ─── Root CA surface ───────────────────────────────────────────────────
function CertSurface() {
  const [certInfo, setCertInfo] = React.useState({ loaded: false, bytes: 0, fingerprint: null });
  const [qrFailed, setQrFailed] = React.useState(false);
  const [net, setNet] = React.useState(null);
  React.useEffect(() => {
    fetch('/admin/ca')
      .then(r => r.ok ? r.text() : '')
      .then(async text => {
        const fingerprint = text ? await computeCertFingerprint(text) : null;
        setCertInfo({ loaded: !!text, bytes: text.length, fingerprint });
      })
      .catch(() => setCertInfo({ loaded: false, bytes: 0, fingerprint: null }));
    fetch('/admin/setup/network-info')
      .then(r => r.ok ? r.json() : null)
      .then(setNet)
      .catch(() => setNet(null));
  }, []);

  return (
    <SurfaceShell
      title="Root CA"
      sub="HTTPS interception relies on a CA your client trusts"
      actions={<a className="btn ghost" href="/setup" target="_blank" rel="noopener">Client setup guide</a>}>
      <div className="ca-grid">
        <div>
          <div className="ca-card">
            <h3>oproxy Root CA</h3>
            <div className="desc">Self-signed certificate authority used to mint per-domain leaf certs during MITM interception. Generated on first run.</div>
            <div className="kv" style={{ gridTemplateColumns: '140px 1fr', fontSize: 12 }}>
              <div className="k">Endpoint</div><div className="v"><code>/admin/ca</code></div>
              <div className="k">Certificate</div><div className="v">{certInfo.loaded ? `${certInfo.bytes.toLocaleString()} bytes loaded` : 'Unavailable'}</div>
              <div className="k">Leaf certs</div><div className="v">issued per-domain during MITM interception</div>
            </div>
            {certInfo.fingerprint && (
              <div style={{ marginTop: 14 }}>
                <div className="mute" style={{ fontSize: 10.5, textTransform: 'uppercase', letterSpacing: '0.08em', marginBottom: 6 }}>SHA-256 fingerprint</div>
                <div className="ca-fingerprint">{certInfo.fingerprint}</div>
              </div>
            )}
            <div className="row" style={{ marginTop: 14, gap: 6 }}>
              <a className="btn" href="/admin/ca" download="oproxy-root.crt"><Icon name="download" size={11} stroke={1.8} /> Download certificate</a>
              <a className="btn ghost" href="/setup/mobile" target="_blank" rel="noopener">Open install guide</a>
              <div className="spacer" />
            </div>
          </div>
        </div>

        <div>
          <div className="ca-card">
            <h3>Install on a phone</h3>
            <div className="desc">Scan with a phone on the same Wi-Fi to open the certificate download — no typing the address. The phone only needs to reach this machine; it doesn’t have to be set up to use the proxy yet. After downloading, open Settings to trust it.</div>
            {net?.lan_listening === false ? (
              <div className="mute" style={{ fontSize: 12, margin: '14px 0', lineHeight: 1.6 }}>
                oproxy only accepts connections from this computer, so a phone cannot reach it. Restart it
                with <code>OPROXY_BIND_HOST=0.0.0.0</code> and reload this page to get a QR code.
              </div>
            ) : !qrFailed ? (
              <div style={{ display: 'flex', justifyContent: 'center', margin: '14px 0' }}>
                <img
                  src="/admin/ca/qr"
                  alt="QR code linking to the oproxy Root CA download"
                  width={220}
                  height={220}
                  onError={() => setQrFailed(true)}
                  style={{ background: '#fff', padding: 12, borderRadius: 10, border: '1px solid var(--border, #2a2a2a)' }}
                />
              </div>
            ) : (
              <div className="mute" style={{ fontSize: 12, margin: '14px 0' }}>
                QR unavailable. Use the Download certificate button, or browse to the address below from your phone.
              </div>
            )}
            {net?.ca_url && net.lan_listening !== false && (
              <div className="kv" style={{ gridTemplateColumns: '90px 1fr', fontSize: 12 }}>
                <div className="k">Opens</div>
                <div className="v"><code style={{ wordBreak: 'break-all' }}>{net.ca_url}</code></div>
              </div>
            )}
            {net && net.lan_listening !== false && net.lan_ip_available === false && (
              <div className="mute" style={{ fontSize: 11, marginTop: 10 }}>
                No LAN address was detected, so the QR points at <code>{net.lan_ip || '127.0.0.1'}</code>, which a phone likely can’t reach. Publish the host’s LAN IP and reload to fix the QR.
              </div>
            )}
          </div>
        </div>
      </div>
    </SurfaceShell>
  );
}

window.RulesSurface = RulesSurface;
window.BreakpointsSurface = BreakpointsSurface;
window.InspectorsSurface = InspectorsSurface;
window.CertSurface = CertSurface;
window.Toggle = Toggle;
