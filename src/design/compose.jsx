import React from 'react';
const { Icon, SurfaceShell, notifyError, confirmAction, Toggle, headerEntries, headerValues, headersFromEntries } = window;
/* Compose workspace — Postman-like, multi-tab, collections + variables. */

const COMPOSE_INITIAL = {
  collections: [],
  variables: [],
};
const COMPOSE_STORAGE_KEY = 'oproxy.compose.workspace.v1';
const COMPOSE_KINDS = [
  { key: 'http', label: 'HTTP' },
  { key: 'websocket', label: 'WS' },
  { key: 'grpc', label: 'gRPC' },
];
const UNTITLED = 'Untitled';
const DEFAULT_WS_FRAMES = [{ id: 'wf_1', on: true, opcode: 'text', payload: 'hello' }];

function loadComposeState() {
  try {
    const raw = localStorage.getItem(COMPOSE_STORAGE_KEY);
    if (!raw) return COMPOSE_INITIAL;
    const parsed = JSON.parse(raw);
    const collections = Array.isArray(parsed?.collections) ? parsed.collections : [];
    return {
      collections: collections.map(c => ({
        ...c,
        requests: Array.isArray(c.requests) ? c.requests.map(normalizeComposeRequest) : [],
      })),
      variables: Array.isArray(parsed?.variables) ? parsed.variables : [],
    };
  } catch {
    return COMPOSE_INITIAL;
  }
}

function saveComposeState(state) {
  try {
    localStorage.setItem(COMPOSE_STORAGE_KEY, JSON.stringify({
      collections: (state.collections || []).map(c => ({
        ...c,
        requests: (c.requests || []).map(normalizeComposeRequest),
      })),
      variables: state.variables || [],
    }));
  } catch {
    // Browser storage can be disabled or full; Compose still works in-memory.
  }
}

const DEFAULT_HEADERS = [];

const DEFAULT_BODY = '';

function normalizeComposeKind(kind) {
  return COMPOSE_KINDS.some(k => k.key === kind) ? kind : 'http';
}

function normalizeRows(items) {
  if (!Array.isArray(items)) return [];
  return items.map(it => ({
    id: it.id || ('n' + Date.now() + Math.random()),
    on: it.on !== false,
    key: it.key ?? '',
    value: it.value ?? '',
  }));
}

function normalizeComposeRequest(req = {}) {
  const kind = normalizeComposeKind(req.kind);
  return {
    ...req,
    kind,
    method: req.method || (kind === 'grpc' ? 'POST' : 'GET'),
    headers: normalizeRows(req.headers),
    params: normalizeRows(req.params),
    body: req.body ?? DEFAULT_BODY,
    // Set when `body` is base64 from a captured binary request.
    bodyEncoding: req.bodyEncoding || null,
    bodyMode: req.bodyMode || (req.body ? 'raw' : 'none'),
    contentType: req.contentType || (kind === 'grpc' ? 'application/grpc+proto' : 'application/json'),
    authType: req.authType || 'none',
    authToken: req.authToken || '',
    authUser: req.authUser || '',
    authPass: req.authPass || '',
    applyProxyRules: req.applyProxyRules !== false,
    wsFrames: Array.isArray(req.wsFrames) && req.wsFrames.length ? req.wsFrames : DEFAULT_WS_FRAMES.map(f => ({ ...f, id: 'wf_' + Math.random().toString(36).slice(2, 8) })),
  };
}

/** What a collection keeps of an open tab. Credentials stay out of storage. */
function savedRequest(tab, id, name) {
  const { kind, method, url, headers, params, body, bodyEncoding, bodyMode, contentType, applyProxyRules, wsFrames } = tab;
  return normalizeComposeRequest({
    id, name, kind, method, url, headers, params, body, bodyEncoding, bodyMode, contentType, applyProxyRules, wsFrames,
  });
}

function makeTab(overrides = {}) {
  return normalizeComposeRequest({
    id: 't_' + Math.random().toString(36).slice(2, 8),
    name: UNTITLED,
    kind: 'http',
    method: 'GET',
    url: '',
    headers: [...DEFAULT_HEADERS],
    params: [],
    body: DEFAULT_BODY,
    bodyMode: 'raw',
    contentType: 'application/json',
    authType: 'none',
    authToken: '',
    authUser: '',
    authPass: '',
    response: null,
    dirty: false,
    ...overrides,
  });
}

/** The name to offer when saving. Lists show the method next to it. */
function suggestedName({ name, url }) {
  return name !== UNTITLED ? name : url.replace(/^\w+:\/\//, '') || UNTITLED;
}

function base64Size(text) {
  return Math.floor((text || '').replace(/=+$/, '').length * 3 / 4);
}

function enabledPairs(items) {
  return (items || []).filter(x => x.on !== false && x.key);
}

function enabledWsFrames(items) {
  return (items || []).filter(x => x.on !== false);
}

function buildComposeUrl(tab, resolveVars) {
  const base = resolveVars(tab.url || '');
  if (!base) return '';
  const params = enabledPairs(tab.params);
  if (params.length === 0) return base;
  try {
    const url = new URL(base);
    params.forEach(p => url.searchParams.set(p.key, resolveVars(p.value || '')));
    return url.toString();
  } catch {
    const qs = params.map(p => `${encodeURIComponent(p.key)}=${encodeURIComponent(resolveVars(p.value || ''))}`).join('&');
    return base + (base.includes('?') ? '&' : '?') + qs;
  }
}

function validateComposeTarget(url) {
  return validateComposeTargetForKind('http', url);
}

function validateComposeTargetForKind(kind, url) {
  if (!url) {
    return kind === 'websocket'
      ? 'Enter an absolute ws:// or wss:// URL.'
      : 'Enter an absolute http:// or https:// URL.';
  }
  if (url.includes('{{')) return 'Resolve all variables before sending.';
  try {
    const parsed = new URL(url);
    if (kind === 'websocket') {
      if (parsed.protocol !== 'ws:' && parsed.protocol !== 'wss:') {
        return 'Only ws:// and wss:// URLs can be sent.';
      }
    } else if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return 'Only http:// and https:// URLs can be sent.';
    }
    return '';
  } catch {
    return 'Enter a valid absolute URL.';
  }
}

function buildComposeCurl(tab, resolveVars) {
  const url = buildComposeUrl(tab, resolveVars);
  if (tab.kind === 'websocket') return `websocat ${shellQuote(url)}`;
  const parts = ['curl'];
  const method = tab.kind === 'grpc' ? 'POST' : tab.method;
  if (method && method !== 'GET') parts.push('-X', shellQuote(method));
  enabledPairs(tab.headers).forEach(h => parts.push('-H', shellQuote(`${h.key}: ${resolveVars(h.value || '')}`)));
  const authHeader = authHeaderValue(tab, resolveVars);
  if (authHeader) parts.push('-H', shellQuote(`Authorization: ${authHeader}`));
  if (tab.kind === 'grpc' && !enabledPairs(tab.headers).some(h => h.key.toLowerCase() === 'content-type')) {
    parts.push('-H', shellQuote(`Content-Type: ${tab.contentType || 'application/grpc+proto'}`));
  }
  if (tab.bodyEncoding) parts.push('--data-binary', shellQuote('@body.bin'));
  else if (tab.body) parts.push('--data-raw', shellQuote(resolveVars(tab.body)));
  parts.push(shellQuote(url));
  return parts.join(' ');
}

function isCurlCommand(text) {
  return String(text || '').trim().split(/\s+/, 1)[0]?.split('/').pop() === 'curl';
}

function headerRowsFromObject(headers) {
  return headerEntries(headers).map(([key, value], idx) => ({
    id: `h${Date.now()}_${idx}`,
    on: true,
    key,
    value,
  }));
}

function contentTypeFromHeaders(headers) {
  return headerValues(headers, 'content-type')[0] || 'application/json';
}

async function importCurlCommand(curl) {
  const res = await fetch('/api/import/curl', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ curl }),
  });
  const text = await res.text();
  let data = {};
  try { data = text ? JSON.parse(text) : {}; } catch { data = { error: text }; }
  if (!res.ok) throw new Error(data.error || 'Unable to import cURL command.');
  return data;
}

function authHeaderValue(tab, resolveVars) {
  if (tab.authType === 'bearer' && tab.authToken) return `Bearer ${resolveVars(tab.authToken)}`;
  if (tab.authType === 'basic' && tab.authUser) {
    const raw = `${resolveVars(tab.authUser)}:${resolveVars(tab.authPass || '')}`;
    return `Basic ${btoa(raw)}`;
  }
  return '';
}

function shellQuote(value) {
  return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

function copyText(text) {
  if (navigator.clipboard?.writeText) navigator.clipboard.writeText(text).catch(() => fallbackCopy(text));
  else fallbackCopy(text);
}

function fallbackCopy(text) {
  const ta = document.createElement('textarea');
  ta.value = text;
  ta.style.position = 'fixed';
  ta.style.opacity = '0';
  document.body.appendChild(ta);
  ta.select();
  document.execCommand('copy');
  ta.remove();
}

function downloadText(text, filename, type = 'application/json') {
  const blob = new Blob([text], { type });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}

function beautifyBody(tab, updateActive) {
  if (!tab?.body) return;
  if ((tab.contentType || '').includes('json')) {
    try {
      updateActive({ body: JSON.stringify(JSON.parse(tab.body), null, 2) });
    } catch {
      notifyError('Body is not valid JSON.');
    }
  }
}

function ComposeSurface({ incomingRequest }) {
  const [state, setState] = React.useState(loadComposeState);
  const [tabs, setTabs] = React.useState([]);
  const [activeTabId, setActiveTabId] = React.useState(null);
  const active = tabs.find(t => t.id === activeTabId);

  // Inline rename state for collections and tabs
  const [editingCollId, setEditingCollId] = React.useState(null);
  const [editingCollName, setEditingCollName] = React.useState('');
  const [editingTabId, setEditingTabId] = React.useState(null);
  const [editingTabName, setEditingTabName] = React.useState('');

  // What the save bar holds, and the tab it was opened for.
  const [saving, setSaving] = React.useState(null);
  const savedIn = (id) => id && state.collections.find(c => c.requests.some(r => r.id === id));

  const commitCollRename = () => {
    if (editingCollName.trim()) {
      setState(prev => ({...prev, collections: prev.collections.map(c => c.id === editingCollId ? {...c, name: editingCollName.trim()} : c)}));
    }
    setEditingCollId(null);
  };

  const commitTabRename = () => {
    if (editingTabName.trim()) {
      setTabs(prev => prev.map(t => t.id === editingTabId ? {...t, name: editingTabName.trim(), dirty: true} : t));
    }
    setEditingTabId(null);
  };

  const openSaveBar = () => {
    const collection = savedIn(active.savedId) || state.collections[0];
    setSaving({ tabId: active.id, name: suggestedName(active), collectionId: collection?.id || '' });
  };

  /** Adds the open request to a collection, as a new entry. */
  const saveAs = () => {
    const collections = state.collections.length > 0
      ? state.collections
      : [{ id: 'c_' + Date.now(), name: 'Collection 1', open: true, requests: [] }];
    const target = collections.find(c => c.id === saving.collectionId) || collections[0];
    const name = saving.name.trim() || suggestedName(active);
    const savedId = 'r_' + Date.now();
    setState(prev => ({
      ...prev,
      collections: collections.map(c => c.id === target.id
        ? { ...c, open: true, requests: [...c.requests, savedRequest(active, savedId, name)] }
        : c),
    }));
    updateActive({ savedId, name, dirty: false });
    setSaving(null);
  };

  /** Updates the saved request that is open. */
  const save = () => {
    const request = savedRequest(active, active.savedId, active.name);
    setState(prev => ({
      ...prev,
      collections: prev.collections.map(c => ({
        ...c, requests: c.requests.map(r => r.id === request.id ? request : r),
      })),
    }));
    updateActive({ dirty: false });
  };

  const removeRequest = async (request) => {
    if (!await confirmAction(`Delete the saved request “${request.name}”?`, 'Delete', 'danger')) return;
    setState(prev => ({
      ...prev,
      collections: prev.collections.map(c => ({ ...c, requests: c.requests.filter(r => r.id !== request.id) })),
    }));
  };

  const removeCollection = async ({ id, name, requests }) => {
    const contents = requests.length ? ` and its ${requests.length} saved request${requests.length === 1 ? '' : 's'}` : '';
    if (!await confirmAction(`Delete “${name}”${contents}?`, 'Delete', 'danger')) return;
    setState(prev => ({ ...prev, collections: prev.collections.filter(c => c.id !== id) }));
  };

  React.useEffect(() => {
    saveComposeState(state);
  }, [state]);

  React.useEffect(() => {
    if (!incomingRequest) return;
    const t = makeTab({
      ...incomingRequest,
      initialBodyTab: incomingRequest.kind === 'websocket'
        ? 'frames'
        : incomingRequest.kind === 'grpc'
          ? 'message'
          : 'headers',
    });
    setTabs(prev => [...prev, t]);
    setActiveTabId(t.id);
  }, [incomingRequest?.importId]);

  const updateActive = (patch) => {
    setTabs(prev => prev.map(t => t.id === activeTabId ? { ...t, ...patch, dirty: patch.dirty ?? true } : t));
  };

  /** A response is not an edit, so it leaves the unsaved mark as it is. */
  const showResponse = (response) => {
    setTabs(prev => prev.map(t => t.id === activeTabId ? { ...t, response } : t));
  };

  const toggleCollection = (cid) => setState(prev => ({
    ...prev,
    collections: prev.collections.map(c => c.id === cid ? { ...c, open: !c.open } : c),
  }));

  const openRequestInTab = (req) => {
    const exists = tabs.find(t => t.savedId === req.id);
    if (exists) { setActiveTabId(exists.id); return; }
    const { id: savedId, ...request } = req;
    const t = makeTab({ ...request, savedId });
    setTabs(prev => [...prev, t]);
    setActiveTabId(t.id);
  };
  const newTab = () => {
    const t = makeTab();
    setTabs(prev => [...prev, t]);
    setActiveTabId(t.id);
  };
  const closeTab = (id, e) => {
    e?.stopPropagation();
    setTabs(prev => {
      const next = prev.filter(t => t.id !== id);
      if (id === activeTabId) setActiveTabId(next[next.length - 1]?.id || null);
      return next;
    });
  };

  const addCollection = () => {
    const id = 'c_' + Date.now();
    setState(prev => ({
      ...prev,
      collections: [...prev.collections, { id, name: `Collection ${prev.collections.length + 1}`, open: true, requests: [] }],
    }));
  };

  const addVariable = () => {
    const id = 'v_' + Date.now();
    setState(prev => ({
      ...prev,
      variables: [...prev.variables, { id, enabled: true, key: `var_${prev.variables.length + 1}`, value: '' }],
    }));
  };

  const send = async () => {
    if (!active) return;
    const started = performance.now();
    const url = buildComposeUrl(active, resolveVars);
    const validationError = validateComposeTargetForKind(active.kind, url);
    if (validationError) {
      showResponse({
        status: 0,
        statusText: 'Not sent',
        timeMs: 0,
        size: validationError.length,
        body: validationError,
        headers: {},
        when: Date.now(),
      });
      return;
    }
    const headers = headersFromEntries(enabledPairs(active.headers).map(h => [h.key, resolveVars(h.value || '')]));
    const authHeader = authHeaderValue(active, resolveVars);
    if (authHeader && !Object.keys(headers).some(k => k.toLowerCase() === 'authorization')) {
      headers.Authorization = authHeader;
    }
    if (active.body && !active.bodyEncoding && active.bodyMode === 'raw' && active.contentType && !Object.keys(headers).some(k => k.toLowerCase() === 'content-type')) {
      headers['content-type'] = active.contentType;
    }
    try {
      const isWs = active.kind === 'websocket';
      const endpoint = isWs ? '/admin/forward/websocket' : '/admin/forward';
      const payload = isWs
        ? {
            url,
            headers,
            frames: enabledWsFrames(active.wsFrames).map(f => ({
              opcode: f.opcode || 'text',
              payload: resolveVars(f.payload || ''),
            })),
          }
        : {
            kind: active.kind === 'grpc' ? 'grpc' : 'http',
            method: active.kind === 'grpc' ? 'POST' : active.method,
            url,
            headers,
            body: active.bodyMode === 'none' || !active.body ? null : active.bodyEncoding ? active.body : resolveVars(active.body),
            body_encoding: active.bodyEncoding,
            apply_proxy_rules: active.applyProxyRules !== false,
          };
      const res = await fetch(endpoint, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(payload),
      });
      const contentType = res.headers.get('content-type') || '';
      const text = await res.text();
      let data = {};
      if (contentType.includes('application/json') && text) {
        try { data = JSON.parse(text); } catch { data = { body: text }; }
      } else {
        data = { body: text };
      }
      showResponse({
        status: data.status || res.status,
        statusText: data.headers?.['grpc-status']
          ? `· gRPC ${window.grpcResult({ status: data.headers['grpc-status'], statusMessage: data.headers['grpc-message'] })}`
          : data.statusText || data.status_text || res.statusText || '',
        timeMs: Math.round(performance.now() - started),
        size: data.body ? String(data.body).length : JSON.stringify(data.frames || []).length,
        body: data.error || data.body || '',
        frames: data.frames || null,
        headers: data.headers || {},
        protocol: data.protocol || null,
        when: Date.now(),
      });
    } catch (err) {
      showResponse({
        status: 0,
        statusText: 'Failed',
        timeMs: Math.round(performance.now() - started),
        size: 0,
        body: String(err),
        headers: {},
        when: Date.now(),
      });
    }
  };

  const resolveVars = (str) => {
    if (!str) return '';
    const env = {};
    state.variables.filter(v => v.enabled).forEach(v => { env[v.key] = v.value; });
    return String(str).replace(/\{\{(\w+)\}\}/g, (_, k) => env[k] || `{{${k}}}`);
  };

  const actions = (
    <>
      <button className="btn" onClick={addCollection}><span style={{fontSize:14, lineHeight:0}}>＋</span> Collection</button>
      <button className="btn" onClick={() => downloadText(JSON.stringify(state, null, 2), 'oproxy-collections.json')}><Icon name="download" size={11} stroke={1.8} /> Export</button>
    </>
  );

  return (
    <SurfaceShell title="Compose" sub="craft, save, and replay requests with variables" actions={actions}>
      <div className="cmp">
        <div className="cmp-side">
          <div className="cmp-side-section">
            <div className="cmp-side-head">
              <span>Collections</span>
              <button className="copy-btn" title="New collection" aria-label="New collection" onClick={addCollection}>＋</button>
            </div>
            <div className="cmp-tree">
              {state.collections.map(c => (
                <div key={c.id}>
                  <div className="cmp-coll" onClick={() => editingCollId !== c.id && toggleCollection(c.id)}>
                    <Icon name={c.open ? 'chevronDown' : 'chevronRight'} size={11} stroke={2} />
                    {editingCollId === c.id ? (
                      <input
                        className="cmp-coll-name"
                        value={editingCollName}
                        onChange={e => setEditingCollName(e.target.value)}
                        onBlur={commitCollRename}
                        onKeyDown={e => { if (e.key === 'Enter') commitCollRename(); if (e.key === 'Escape') setEditingCollId(null); }}
                        onClick={e => e.stopPropagation()}
                        autoFocus
                      />
                    ) : (
                      <span className="cmp-coll-name" onDoubleClick={e => { e.stopPropagation(); setEditingCollId(c.id); setEditingCollName(c.name); }} title="Double-click to rename">{c.name}</span>
                    )}
                    <span className="cmp-coll-count">{c.requests.length}</span>
                    <RemoveButton label={`Delete collection ${c.name}`} onClick={() => removeCollection(c)} />
                  </div>
                  {c.open && c.requests.map(r => (
                    <div key={r.id}
                         className={'cmp-req' + (active?.savedId === r.id ? ' on' : '')}
                         onClick={() => openRequestInTab(r)}>
                      <span className="cell-method" data-m={r.kind === 'websocket' ? 'WS' : r.method}>{r.kind === 'websocket' ? 'WS' : r.method}</span>
                      <span className="cmp-req-name" title={r.name}>{r.name}</span>
                      <RemoveButton label={`Delete saved request ${r.name}`} onClick={() => removeRequest(r)} />
                    </div>
                  ))}
                </div>
              ))}
            </div>
          </div>

          <div className="cmp-side-section vars">
            <div className="cmp-side-head">
              <span>Variables · env</span>
              <button className="copy-btn" title="New variable" aria-label="New variable" onClick={addVariable}>＋</button>
            </div>
            <div className="cmp-vars">
              {state.variables.map(v => (
                <div key={v.id} className={'cmp-var' + (v.enabled ? '' : ' off')}>
                  <Toggle label={`Toggle variable ${v.key}`} on={v.enabled} onChange={(on) => setState(p => ({...p, variables: p.variables.map(x => x.id === v.id ? {...x, enabled: on} : x)}))} />
                  <div className="cmp-var-k"><input aria-label="Variable name" value={v.key} onChange={e => setState(p => ({...p, variables: p.variables.map(x => x.id === v.id ? {...x, key: e.target.value} : x)}))} /></div>
                  <div className="cmp-var-v"><input aria-label="Variable value" value={v.value} title={v.value} onChange={e => setState(p => ({...p, variables: p.variables.map(x => x.id === v.id ? {...x, value: e.target.value} : x)}))} placeholder="value" /></div>
                  <RemoveButton label={`Delete variable ${v.key}`} onClick={() => setState(p => ({...p, variables: p.variables.filter(x => x.id !== v.id)}))} />
                </div>
              ))}
            </div>
          </div>
        </div>

        <div className="cmp-editor">
          <div className="cmp-tabs">
            {tabs.map(t => (
              <div key={t.id}
                   className={'cmp-tab' + (t.id === activeTabId ? ' on' : '')}
                   onClick={() => { if (editingTabId !== t.id) setActiveTabId(t.id); }}>
                <span className="cell-method" data-m={t.kind === 'websocket' ? 'WS' : t.method} style={{ fontSize: 10 }}>{t.kind === 'websocket' ? 'WS' : t.method}</span>
                {editingTabId === t.id ? (
                  <input
                    className="cmp-tab-name"
                    value={editingTabName}
                    onChange={e => setEditingTabName(e.target.value)}
                    onBlur={commitTabRename}
                    onKeyDown={e => { if (e.key === 'Enter') commitTabRename(); if (e.key === 'Escape') setEditingTabId(null); }}
                    onClick={e => e.stopPropagation()}
                    autoFocus
                  />
                ) : (
                  <span className="cmp-tab-name" onDoubleClick={e => { e.stopPropagation(); setEditingTabId(t.id); setEditingTabName(t.name); }} title="Double-click to rename">{t.name}{t.dirty && <span className="cmp-dirty">●</span>}</span>
                )}
                <button className="cmp-tab-x" onClick={(e) => closeTab(t.id, e)} aria-label={`Close request tab ${t.name}`}>×</button>
              </div>
            ))}
            <button className="cmp-tab-new" onClick={newTab} title="New tab" aria-label="New request tab">＋</button>
          </div>

          {active && saving?.tabId === active.id && (
            <form className="cmp-save-bar"
                  onSubmit={e => { e.preventDefault(); saveAs(); }}
                  onKeyDown={e => { if (e.key === 'Escape') setSaving(null); }}>
              <span style={{ fontSize: 11, color: 'var(--text-mid)', whiteSpace: 'nowrap' }}>Save as</span>
              <input className="kvedit-i" value={saving.name} onChange={e => setSaving({ ...saving, name: e.target.value })} placeholder="Request name" style={{ flex: 1, minWidth: 0 }} aria-label="Save request name" autoFocus />
              <select className="kvedit-i" value={saving.collectionId} onChange={e => setSaving({ ...saving, collectionId: e.target.value })} style={{ width: 160 }} aria-label="Save to collection">
                {state.collections.map(c => <option key={c.id} value={c.id}>{c.name}</option>)}
                {state.collections.length === 0 && <option value="">New collection</option>}
              </select>
              <button className="btn primary sm" type="submit">Save</button>
              <button className="btn sm ghost" type="button" onClick={() => setSaving(null)}>Cancel</button>
            </form>
          )}

          {!active && (
            <div className="empty" style={{ flex: 1 }}>
              No request open. <button className="btn primary sm" onClick={newTab} style={{ marginLeft: 8 }}>+ New request</button>
            </div>
          )}

          {active && <ComposeEditor key={active.id} tab={active} updateActive={updateActive} showResponse={showResponse} send={send} save={savedIn(active.savedId) && save} openSaveBar={openSaveBar} resolveVars={resolveVars} />}
        </div>
      </div>
    </SurfaceShell>
  );
}

function RemoveButton({ label, onClick }) {
  return (
    <button className="kvedit-x cmp-remove" title={label} aria-label={label}
            onClick={e => { e.stopPropagation(); onClick(); }}>×</button>
  );
}

/** `save` is missing while the request is in no collection. */
function ComposeEditor({ tab, updateActive, showResponse, send, save, openSaveBar, resolveVars }) {
  const [bodyTab, setBodyTab] = React.useState(() => {
    // Default to 'body'/'message' sub-tab when the tab already has body content,
    // so reopening a saved request with a payload lands on the body immediately.
    if (tab.initialBodyTab) return tab.initialBodyTab;
    if (tab.body) {
      if (tab.kind === 'grpc') return 'message';
      if (tab.kind !== 'websocket') return 'body';
    }
    return 'headers';
  });
  const [resTab, setResTab] = React.useState('body');
  const resolved = resolveVars(tab.url);
  const showResolved = resolved !== tab.url && tab.url.includes('{{');
  const validationError = validateComposeTargetForKind(tab.kind, resolved);
  const requestTabs = tab.kind === 'websocket'
    ? ['headers','params','frames']
    : tab.kind === 'grpc'
      ? ['headers','params','auth','message']
      : ['headers','params','auth','body'];

  React.useEffect(() => {
    if (!requestTabs.includes(bodyTab)) setBodyTab(requestTabs[0]);
  }, [tab.kind, bodyTab]);

  React.useEffect(() => {
    if (tab.initialBodyTab && requestTabs.includes(tab.initialBodyTab)) {
      setBodyTab(tab.initialBodyTab);
    }
  }, [tab.id]);

  React.useEffect(() => {
    if (tab.response?.frames && resTab !== 'frames') setResTab('frames');
  }, [tab.response?.when]);

  const handleUrlPaste = async (event) => {
    if (tab.kind !== 'http') return;
    const text = event.clipboardData?.getData('text/plain') || '';
    if (!isCurlCommand(text)) return;
    event.preventDefault();
    try {
      const parsed = await importCurlCommand(text);
      updateActive({
        name: suggestedName({ name: UNTITLED, url: parsed.url || '' }),
        method: parsed.method || 'GET',
        url: parsed.url || '',
        headers: headerRowsFromObject(parsed.headers),
        params: [],
        body: parsed.body || '',
        bodyEncoding: null,
        bodyMode: parsed.body ? 'raw' : 'none',
        contentType: contentTypeFromHeaders(parsed.headers),
        response: null,
        dirty: true,
      });
      setBodyTab(parsed.body ? 'body' : 'headers');
    } catch (err) {
      notifyError(err.message || String(err));
    }
  };

  const switchKind = (kind) => {
    if (kind === tab.kind) return;
    const scheme = kind === 'websocket' ? 'ws' : 'http';
    const patch = { kind, response: null, url: tab.url.replace(/^(http|ws)(?=s?:\/\/)/i, scheme) };
    if (kind === 'websocket') {
      patch.method = 'GET';
      patch.bodyMode = 'none';
      patch.wsFrames = tab.wsFrames?.length ? tab.wsFrames : DEFAULT_WS_FRAMES.map(f => ({ ...f, id: 'wf_' + Math.random().toString(36).slice(2, 8) }));
      setBodyTab('frames');
    } else if (kind === 'grpc') {
      patch.method = 'POST';
      patch.bodyMode = 'raw';
      patch.contentType = tab.contentType?.startsWith('application/grpc') ? tab.contentType : 'application/grpc+proto';
      setBodyTab('message');
    } else {
      patch.method = tab.method === 'WS' ? 'GET' : (tab.method || 'GET');
      patch.bodyMode = tab.bodyMode === 'none' && tab.body ? 'raw' : tab.bodyMode;
      patch.contentType = tab.contentType?.startsWith('application/grpc') ? 'application/json' : tab.contentType;
      const hasBody = ['POST', 'PUT', 'PATCH'].includes((patch.method || '').toUpperCase());
      setBodyTab(hasBody ? 'body' : 'headers');
    }
    updateActive(patch);
  };

  return (
    <>
      <div className="cmp-req-line">
        <div className="segctl cmp-kind" role="tablist" aria-label="Compose protocol">
          {COMPOSE_KINDS.map(k => (
            <button key={k.key}
                    className={tab.kind === k.key ? 'on' : ''}
                    onClick={() => switchKind(k.key)}
                    type="button">
              {k.label}
            </button>
          ))}
        </div>
        {tab.kind !== 'websocket' && (
          <select className="cmp-method"
                  aria-label="Request method"
                  value={tab.kind === 'grpc' ? 'POST' : tab.method}
                  disabled={tab.kind === 'grpc'}
                  onChange={e => {
                    updateActive({ method: e.target.value });
                    if (['POST', 'PUT', 'PATCH'].includes(e.target.value)) setBodyTab('body');
                  }}
                  data-m={tab.kind === 'grpc' ? 'POST' : tab.method}>
            {['GET','POST','PUT','PATCH','DELETE','HEAD','OPTIONS'].map(m => <option key={m}>{m}</option>)}
          </select>
        )}
        <input className="cmp-url"
               aria-label="Request URL"
               placeholder={tab.kind === 'websocket' ? 'wss://{{base}}/socket' : tab.kind === 'grpc' ? 'https://{{base}}/pkg.Service/Method' : 'https://{{base}}/api/resource'}
               value={tab.url}
               onChange={e => updateActive({ url: e.target.value })}
               onPaste={handleUrlPaste} />
        <button className="btn primary" onClick={send} disabled={!!validationError}>
          <Icon name="resume" size={10} /> Send
        </button>
        <button className="btn" onClick={() => copyText(buildComposeCurl(tab, resolveVars))}>cURL</button>
        {tab.kind !== 'websocket' && (
          <label className="cmp-rules-toggle"
                 style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12, color: 'var(--text-faint)', flexShrink: 0, cursor: 'pointer' }}
                 title="When on, this request is routed through your proxy's rules (DNS override, Map Remote, Map Local, Mock, Access Control, Rewrite, Breakpoints) before sending - same as real proxied traffic. Turn off to send straight to the URL as typed, bypassing all of that.">
            <Toggle on={tab.applyProxyRules !== false} onChange={v => updateActive({ applyProxyRules: v })} label="Apply proxy rules" />
            Rules
          </label>
        )}
        {save
          ? <>
              <button className="btn" onClick={save} disabled={!tab.dirty} title={tab.dirty ? 'Update the saved request' : 'No changes to save'}>Save</button>
              <button className="btn" onClick={openSaveBar} title="Save a copy with another name or in another collection">Save as…</button>
            </>
          : <button className="btn" onClick={openSaveBar}>Save</button>
        }
      </div>
      {showResolved && (
        <div className="cmp-resolved">
          <span className="mute">→</span>
          <span>{resolved}</span>
        </div>
      )}
      {validationError && (
        <div className="cmp-error">
          {validationError}
        </div>
      )}

      <div className="cmp-body-tabs">
        {requestTabs.map(k => (
          <button key={k}
                  className={'tab' + (bodyTab === k ? ' on' : '')}
                  onClick={() => setBodyTab(k)}>
            {k.charAt(0).toUpperCase() + k.slice(1)}
            {k === 'headers' && <span className="count">{tab.headers.filter(h => h.on).length}</span>}
            {k === 'params' && <span className="count">{tab.params.filter(p => p.on).length}</span>}
            {k === 'auth' && tab.authType !== 'none' && <span className="count">1</span>}
            {(k === 'body' || k === 'message') && tab.body && <span className="count">1</span>}
            {k === 'frames' && <span className="count">{enabledWsFrames(tab.wsFrames).length}</span>}
          </button>
        ))}
      </div>

      <div className="cmp-pane">
        {bodyTab === 'headers' && (
          <KvEditor items={tab.headers} onChange={(headers) => updateActive({ headers })}
                    addLabel="+ Header" placeholderK="Header" placeholderV="Value" />
        )}
        {bodyTab === 'params' && (
          <KvEditor items={tab.params} onChange={(params) => updateActive({ params })}
                    addLabel="+ Param" placeholderK="Key" placeholderV="Value" />
        )}
        {bodyTab === 'auth' && (
          <div className="cmp-body" style={{ padding: 12, gap: 10 }}>
            <div className="kvedit-row" style={{ gridTemplateColumns: '120px 1fr' }}>
              <label className="mute" style={{ fontSize: 11 }}>Type</label>
              <select className="kvedit-i" aria-label="Authentication type" value={tab.authType || 'none'} onChange={e => updateActive({ authType: e.target.value })}>
                <option value="none">No auth</option>
                <option value="bearer">Bearer token</option>
                <option value="basic">Basic auth</option>
              </select>
            </div>
            {tab.authType === 'bearer' && (
              <div className="kvedit-row" style={{ gridTemplateColumns: '120px 1fr' }}>
                <label className="mute" style={{ fontSize: 11 }}>Token</label>
                <input className="kvedit-i" aria-label="Bearer token" value={tab.authToken || ''} onChange={e => updateActive({ authToken: e.target.value })} placeholder="{{token}} or token value" />
              </div>
            )}
            {tab.authType === 'basic' && (
              <>
                <div className="kvedit-row" style={{ gridTemplateColumns: '120px 1fr' }}>
                  <label className="mute" style={{ fontSize: 11 }}>Username</label>
                  <input className="kvedit-i" aria-label="Basic auth username" value={tab.authUser || ''} onChange={e => updateActive({ authUser: e.target.value })} placeholder="user" />
                </div>
                <div className="kvedit-row" style={{ gridTemplateColumns: '120px 1fr' }}>
                  <label className="mute" style={{ fontSize: 11 }}>Password</label>
                  <input className="kvedit-i" type="password" aria-label="Basic auth password" value={tab.authPass || ''} onChange={e => updateActive({ authPass: e.target.value })} placeholder="password" />
                </div>
              </>
            )}
          </div>
        )}
        {bodyTab === 'frames' && (
          <WsFramesEditor frames={tab.wsFrames || []} onChange={(wsFrames) => updateActive({ wsFrames })} />
        )}
        {(bodyTab === 'body' || bodyTab === 'message') && (
          <div className="cmp-body">
            <div className="cmp-body-bar">
              {tab.kind !== 'grpc' && (
                <div className="segctl">
                  <button className={tab.bodyMode === 'none' ? 'on' : ''} onClick={() => updateActive({ bodyMode: 'none' })}>none</button>
                  <button className={tab.bodyMode !== 'none' ? 'on' : ''} onClick={() => updateActive({ bodyMode: 'raw' })}>raw</button>
                </div>
              )}
              {tab.bodyMode !== 'none' && !tab.bodyEncoding && (
                <select className="cmp-ct" value={tab.contentType}
                        aria-label="Request body content type"
                        onChange={e => updateActive({ contentType: e.target.value })}>
                  <option>application/json</option>
                  <option>text/plain</option>
                  <option>text/html</option>
                  <option>application/xml</option>
                  <option>application/grpc+proto</option>
                  <option>application/grpc+json</option>
                </select>
              )}
              <div className="spacer" />
              {tab.bodyMode !== 'none' && !tab.bodyEncoding && <button className="copy-btn" onClick={() => beautifyBody(tab, updateActive)}>Beautify</button>}
            </div>
            {tab.bodyMode !== 'none' && tab.bodyEncoding && (
              <div className="mute" style={{ padding: 14 }}>
                <p>Binary body, {fmtBytes(base64Size(tab.body))}. It is sent exactly as captured and cannot be edited as text.</p>
                <button className="btn sm" onClick={() => window.downloadBytes(tab.body, 'body.bin')}>Download body</button>
                {' '}
                <button className="btn sm ghost" onClick={() => updateActive({ body: '', bodyEncoding: null })}>Replace with text</button>
              </div>
            )}
            {tab.bodyMode !== 'none' && !tab.bodyEncoding && (
              <textarea className="cmp-body-ta"
                        aria-label={tab.kind === 'grpc' ? 'gRPC unary message payload' : 'Request body'}
                        spellCheck={false}
                        value={tab.body || ''}
                        onChange={e => updateActive({ body: e.target.value })} />
            )}
          </div>
        )}
      </div>

      {tab.response && (
        <div className="cmp-response">
          <div className="cmp-res-bar">
            <span className="cell-status" data-c={String(tab.response.status)[0]} style={{ fontFamily: 'var(--font-mono)' }}>
              {tab.response.status} {tab.response.statusText}
            </span>
            <span className="mute" style={{ fontFamily: 'var(--font-mono)', fontSize: 11 }}>·</span>
            <span style={{ fontFamily: 'var(--font-mono)', fontSize: 11, color: 'var(--text)' }}>{tab.response.timeMs} ms</span>
            <span className="mute" style={{ fontFamily: 'var(--font-mono)', fontSize: 11 }}>·</span>
            <span style={{ fontFamily: 'var(--font-mono)', fontSize: 11, color: 'var(--text)' }}>{fmtBytes(tab.response.size)}</span>
            <div className="spacer" />
            <div className="cmp-body-tabs" style={{ margin: 0, border: 0 }}>
              {(tab.response.frames ? ['frames','body','headers','timing'] : ['body','headers','timing']).map(k => (
                <button key={k} className={'tab' + (resTab === k ? ' on' : '')} onClick={() => setResTab(k)} style={{ padding: '4px 10px' }}>
                  {k}
                </button>
              ))}
            </div>
            <button className="icon-btn" onClick={() => showResponse(null)} title="Close response" aria-label="Close response"><Icon name="x" size={12} /></button>
          </div>
          <div className="cmp-res-body">
            {resTab === 'frames' && <FrameList frames={tab.response.frames || []} />}
            {resTab === 'body' && (
              <pre className="cmp-json">{typeof tab.response.body === 'string' ? tab.response.body : JSON.stringify(tab.response.body, null, 2)}</pre>
            )}
            {resTab === 'headers' && <HeaderList obj={tab.response.headers} />}
            {resTab === 'timing' && (
              <div style={{ padding: 12, fontFamily: 'var(--font-mono)', fontSize: 11.5 }}>
                <div className="kv">
                  {tab.response.protocol && (
                    <>
                      <div className="k">Protocol</div><div className="v">{tab.response.protocol.downstream}{tab.response.protocol.upstream ? ` → ${tab.response.protocol.upstream}` : ''}</div>
                      <div className="k">Application</div><div className="v">{tab.response.protocol.application}</div>
                      <div className="k">Body mode</div><div className="v">{tab.response.protocol.body_mode}</div>
                    </>
                  )}
                  <div className="k">Request</div><div className="v">{tab.response.timeMs} ms</div>
                  <div className="k">Total</div><div className="v hi">{tab.response.timeMs} ms</div>
                </div>
              </div>
            )}
          </div>
        </div>
      )}
    </>
  );
}

function WsFramesEditor({ frames, onChange }) {
  const update = (id, patch) => onChange(frames.map(f => f.id === id ? { ...f, ...patch } : f));
  const remove = (id) => onChange(frames.filter(f => f.id !== id));
  const add = () => onChange([...frames, { id: 'wf_' + Date.now(), on: true, opcode: 'text', payload: '' }]);
  return (
    <div className="kvedit">
      <div className="kvedit-head ws">
        <div></div>
        <div>Opcode</div>
        <div>Payload</div>
        <div></div>
      </div>
      {frames.map(frame => (
        <div key={frame.id} className={'kvedit-row ws' + (frame.on ? '' : ' off')}>
          <Toggle label="Toggle WebSocket frame" on={frame.on !== false} onChange={(on) => update(frame.id, { on })} />
          <select className="kvedit-i" aria-label="WebSocket opcode" value={frame.opcode || 'text'} onChange={e => update(frame.id, { opcode: e.target.value })}>
            <option value="text">text</option>
            <option value="binary">binary</option>
            <option value="ping">ping</option>
            <option value="pong">pong</option>
            <option value="close">close</option>
          </select>
          <input className="kvedit-i" aria-label="WebSocket frame payload" placeholder={frame.opcode === 'binary' ? 'base64 or text fallback' : 'payload'} value={frame.payload || ''} onChange={e => update(frame.id, { payload: e.target.value })} />
          <button className="kvedit-x" onClick={() => remove(frame.id)} title="Remove" aria-label="Remove WebSocket frame">×</button>
        </div>
      ))}
      <button className="btn sm ghost" onClick={add} style={{ margin: '8px 12px' }}>+ Frame</button>
    </div>
  );
}

function FrameList({ frames }) {
  if (!frames?.length) return <div className="empty">No frames</div>;
  return (
    <div className="kv">
      {frames.map((f, idx) => (
        <React.Fragment key={idx}>
          <div className="k">{f.direction} · {f.opcode}</div>
          <div className="v" title={f.payload || ''}>{f.payload || `${f.payload_len || 0} bytes`}</div>
        </React.Fragment>
      ))}
    </div>
  );
}

function HeaderList({ obj }) {
  const entries = headerEntries(obj);
  if (entries.length === 0) {
    return <div className="empty">No headers</div>;
  }
  return (
    <div className="kv">
      {entries.map(([k, v], idx) => (
        <React.Fragment key={`${k}-${idx}`}>
          <div className="k">{k}</div>
          <div className="v" title={String(v)}>{String(v)}</div>
        </React.Fragment>
      ))}
    </div>
  );
}

function KvEditor({ items, onChange, addLabel, placeholderK, placeholderV }) {
  const update = (id, patch) => onChange(items.map(it => it.id === id ? { ...it, ...patch } : it));
  const remove = (id) => onChange(items.filter(it => it.id !== id));
  const add = () => onChange([...items, { id: 'n' + Date.now(), on: true, key: '', value: '' }]);
  return (
    <div className="kvedit">
      <div className="kvedit-head">
        <div></div>
        <div>{placeholderK}</div>
        <div>{placeholderV}</div>
        <div></div>
      </div>
      {items.map(it => (
        <div key={it.id} className={'kvedit-row' + (it.on ? '' : ' off')}>
          <Toggle label={`Toggle ${placeholderK.toLowerCase()} row`} on={it.on} onChange={(on) => update(it.id, { on })} />
          <input className="kvedit-i" aria-label={placeholderK} placeholder={placeholderK} value={it.key} onChange={e => update(it.id, { key: e.target.value })} />
          <input className="kvedit-i" aria-label={placeholderV} placeholder={placeholderV} value={it.value} onChange={e => update(it.id, { value: e.target.value })} />
          <button className="kvedit-x" onClick={() => remove(it.id)} title="Remove" aria-label={`Remove ${placeholderK.toLowerCase()} row`}>×</button>
        </div>
      ))}
      <button className="btn sm ghost" onClick={add} style={{ margin: '8px 12px' }}>{addLabel}</button>
    </div>
  );
}

window.ComposeSurface = ComposeSurface;
