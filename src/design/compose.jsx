import React from 'react';
const {
  Icon, SurfaceShell, notifyError, callApi, sendJson, confirmAction, Toggle, headerEntries, headerValues, headersFromEntries,
  CodeBlock, plural, decodeTextCapture, curlCommand, websocatCommand, copyText, downloadBytes, fmtBytes, formatJson,
} = window;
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
const BODY_TYPES = [
  'application/json', 'application/x-www-form-urlencoded', 'text/plain', 'text/html', 'application/xml',
  'application/grpc+proto', 'application/grpc+json',
];
const METHODS_WITH_BODY = ['POST', 'PUT', 'PATCH'];

const newId = prefix => `${prefix}_${Math.random().toString(36).slice(2, 10)}`;
const helloFrame = () => ({ id: newId('wf'), on: true, opcode: 'text', payload: 'hello' });

/** Collections and variables from storage or from a file. */
function composeState(saved) {
  return {
    collections: objectsIn(saved?.collections).map(c => ({
      ...c,
      requests: objectsIn(c.requests).map(normalizeComposeRequest),
    })),
    variables: objectsIn(saved?.variables),
  };
}

function loadComposeState() {
  try {
    return composeState(JSON.parse(localStorage.getItem(COMPOSE_STORAGE_KEY)));
  } catch {
    return COMPOSE_INITIAL;
  }
}

/** The contents of an exported file, with ids that are new here. */
function readCollections(text) {
  const { collections, variables } = composeState(JSON.parse(text));
  if (collections.length + variables.length === 0) throw new Error('It holds no collections or variables.');
  return {
    collections: collections.map(c => ({
      id: newId('c'),
      name: String(c.name || 'Imported'),
      open: true,
      requests: c.requests.map(r => ({ ...r, id: newId('r') })),
    })),
    variables: variables.map(v => ({
      id: newId('v'), enabled: v.enabled !== false, key: String(v.key ?? ''), value: String(v.value ?? ''),
    })),
  };
}

const DEFAULT_BODY = '';

function normalizeComposeKind(kind) {
  return COMPOSE_KINDS.some(k => k.key === kind) ? kind : 'http';
}

/** Files may hold anything where a list of objects belongs. */
const objectsIn = value => (Array.isArray(value) ? value.filter(item => item && typeof item === 'object') : []);

function normalizeFrames(items) {
  const frames = objectsIn(items).map(({ id, on, opcode, payload }) => ({
    id: id || newId('wf'), on: on !== false, opcode: String(opcode ?? 'text'), payload: String(payload ?? ''),
  }));
  return frames.length ? frames : [helloFrame()];
}

function normalizeRows(items) {
  return objectsIn(items).map(it => ({
    id: it.id || newId('n'),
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
    name: String(req.name || UNTITLED),
    url: String(req.url ?? ''),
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
    wsFrames: normalizeFrames(req.wsFrames),
  };
}

/** What a collection keeps of an open tab. Credentials stay out of storage. */
function savedRequest(tab, id, name) {
  const { kind, method, url, headers, params, body, bodyEncoding, bodyMode, contentType, applyProxyRules, wsFrames, incomplete } = tab;
  return normalizeComposeRequest({
    id, name, kind, method, url, headers, params, body, bodyEncoding, bodyMode, contentType, applyProxyRules, wsFrames, incomplete,
  });
}

function makeTab(overrides = {}) {
  return normalizeComposeRequest({
    id: newId('t'),
    name: UNTITLED,
    kind: 'http',
    method: 'GET',
    url: '',
    headers: [],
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

/**
 * Collections and variables. Other browser tabs change them too, so every change
 * starts from what is stored.
 */
const library = {
  state: loadComposeState(),
  isStored: true,
  listeners: new Set(),
  subscribe(listener) {
    library.listeners.add(listener);
    return () => library.listeners.delete(listener);
  },
  show(state) {
    library.state = state;
    library.listeners.forEach(listener => listener());
  },
  change(apply) {
    const state = apply(library.isStored ? loadComposeState() : library.state);
    try {
      localStorage.setItem(COMPOSE_STORAGE_KEY, JSON.stringify(state));
      library.isStored = true;
    } catch (error) {
      if (library.isStored) {
        notifyError(`Your browser cannot store this, so it is gone once you close this tab. Export your collections to keep them. (${error.message})`);
      }
      library.isStored = false;
    }
    library.show(state);
  },
};

window.addEventListener('storage', ({ key }) => {
  // What this tab could not store is only here.
  if (!library.isStored) return;
  // It is null if everything was removed.
  if (key === COMPOSE_STORAGE_KEY || key === null) library.show(loadComposeState());
});

/**
 * The open tabs. They outlive the page, so leaving it loses nothing and a reply
 * finds its tab again.
 */
const openTabs = {
  state: { tabs: [], activeId: null },
  listeners: new Set(),
  subscribe(listener) {
    openTabs.listeners.add(listener);
    return () => openTabs.listeners.delete(listener);
  },
  set(state) {
    openTabs.state = state;
    openTabs.listeners.forEach(listener => listener());
  },
  show(activeId) {
    openTabs.set({ ...openTabs.state, activeId });
  },
  add(request) {
    const tab = makeTab(request);
    openTabs.set({ tabs: [...openTabs.state.tabs, tab], activeId: tab.id });
  },
  patch(id, patch) {
    const tabs = openTabs.state.tabs.map(tab => (tab.id === id ? { ...tab, ...patch } : tab));
    openTabs.set({ ...openTabs.state, tabs });
  },
  /** Shows the neighbour of a closed tab. */
  close(id) {
    const { tabs, activeId } = openTabs.state;
    const at = tabs.findIndex(tab => tab.id === id);
    tabs[at]?.sending?.abort();
    const left = tabs.filter(tab => tab.id !== id);
    const next = id === activeId ? left[Math.min(at, left.length - 1)]?.id ?? null : activeId;
    openTabs.set({ tabs: left, activeId: next });
  },
};

/** Whether closing a tab would lose something that was typed. */
const losesWork = ({ dirty, url, body }) => dirty && !!(url || body);

window.addEventListener('beforeunload', (event) => {
  if (openTabs.state.tabs.some(losesWork)) event.preventDefault();
});

function openInCompose(request) {
  const initialBodyTab = { websocket: 'frames', grpc: 'message' }[request.kind] || 'headers';
  openTabs.add({ ...request, initialBodyTab });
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

/** Names in double braces, such as `{{base-url}}`. */
const VARIABLE = /\{\{([^{}"]+)\}\}/g;

/** Fills in variables. Unknown names stay as they are. */
function variableResolver(variables) {
  const values = new Map(variables.filter(v => v.enabled).map(v => [v.key.trim(), v.value]));
  return text => String(text ?? '').replace(VARIABLE, (whole, name) => values.get(name.trim()) ?? whole);
}

function unknownVariables(text) {
  return [...new Set([...text.matchAll(VARIABLE)].map(match => match[0]))];
}

function buildComposeUrl(tab, resolveVars) {
  const [, address, fragment] = /^([^#]*)(.*)$/s.exec(resolveVars(tab.url).trim());
  const query = enabledPairs(tab.params)
    .map(p => `${encodeURIComponent(resolveVars(p.key))}=${encodeURIComponent(resolveVars(p.value))}`)
    .join('&');
  if (!address || !query) return address + fragment;
  const separator = /[?&]$/.test(address) ? '' : address.includes('?') ? '&' : '?';
  return address + separator + query + fragment;
}

/** What a tab sends, with its variables filled in. */
function composedRequest(tab, resolveVars) {
  const headers = enabledPairs(tab.headers).map(h => [resolveVars(h.key).trim(), resolveVars(h.value)]);
  const has = name => headers.some(([key]) => key.toLowerCase() === name);
  const authorization = authHeaderValue(tab, resolveVars);
  if (authorization && !has('authorization')) headers.push(['Authorization', authorization]);
  const sendsBody = tab.kind !== 'websocket' && tab.bodyMode !== 'none' && !!tab.body;
  if (((sendsBody && !tab.bodyEncoding) || tab.kind === 'grpc') && tab.contentType && !has('content-type')) {
    headers.push(['content-type', tab.contentType]);
  }
  return {
    kind: tab.kind,
    method: tab.kind === 'grpc' ? 'POST' : tab.method,
    url: buildComposeUrl(tab, resolveVars),
    headers,
    body: !sendsBody ? null : tab.bodyEncoding ? tab.body : resolveVars(tab.body),
    bodyEncoding: sendsBody ? tab.bodyEncoding : null,
    frames: enabledWsFrames(tab.wsFrames).map(f => ({ opcode: f.opcode || 'text', payload: resolveVars(f.payload) })),
  };
}

function validateComposeTargetForKind(kind, url) {
  if (!url) {
    return kind === 'websocket'
      ? 'Enter an absolute ws:// or wss:// URL.'
      : 'Enter an absolute http:// or https:// URL.';
  }
  const unknown = unknownVariables(url);
  if (unknown.length > 0) return `There is no variable for ${unknown.join(', ')}.`;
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

function buildComposeCommand(tab, resolveVars) {
  const request = composedRequest(tab, resolveVars);
  return tab.kind === 'websocket' ? websocatCommand(request) : curlCommand(request);
}

function isCurlCommand(text) {
  return /^\s*(\S*\/)?curl(\.exe)?\s/.test(text);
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

const importCurlCommand = async curl => (await sendJson('/api/import/curl', 'POST', { curl })).json();

function authHeaderValue(tab, resolveVars) {
  if (tab.authType === 'bearer' && tab.authToken) return `Bearer ${resolveVars(tab.authToken)}`;
  if (tab.authType === 'basic' && tab.authUser) {
    const credentials = new TextEncoder().encode(`${resolveVars(tab.authUser)}:${resolveVars(tab.authPass)}`);
    return `Basic ${btoa(String.fromCharCode(...credentials))}`;
  }
  return '';
}

/** Sends a request through oproxy and describes the reply, or why there is none. */
async function forward(tab, request, signal) {
  const { url, body, bodyEncoding } = request;
  const headers = headersFromEntries(request.headers);
  const isWs = tab.kind === 'websocket';
  const payload = isWs
    ? { url, headers, frames: request.frames }
    : {
        kind: tab.kind,
        method: request.method,
        url,
        headers,
        body,
        body_encoding: bodyEncoding,
        apply_proxy_rules: tab.applyProxyRules !== false,
      };
  const started = performance.now();
  const res = await callApi(isWs ? '/admin/forward/websocket' : '/admin/forward', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(payload),
    signal,
  });
  const text = await res.text();
  const timeMs = Math.round(performance.now() - started);
  let data;
  try { data = JSON.parse(text); } catch { data = { error: text }; }
  if (!res.ok) return noReply(data.error || res.statusText, timeMs);
  const grpcStatus = data.headers?.['grpc-status'];
  return {
    status: data.status,
    statusText: grpcStatus
      ? `· gRPC ${window.grpcResult({ status: grpcStatus, statusMessage: data.headers['grpc-message'] })}`
      : data.status_text || '',
    timeMs,
    size: data.size ?? (data.frames || []).reduce((sum, frame) => sum + frame.payload_len, 0),
    body: data.body || '',
    body_encoding: data.body_encoding,
    frames: data.frames || null,
    headers: data.headers || {},
    protocol: data.protocol || null,
    when: Date.now(),
  };
}

function noReply(error, timeMs) {
  return { status: 0, statusText: 'No reply', error, timeMs, size: 0, body: '', headers: {}, when: Date.now() };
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
  if (tab.body) {
    try {
      updateActive({ body: formatJson(tab.body) });
    } catch {
      notifyError('Body is not valid JSON.');
    }
  }
}

function ComposeSurface() {
  const state = React.useSyncExternalStore(library.subscribe, () => library.state);
  const { tabs, activeId } = React.useSyncExternalStore(openTabs.subscribe, () => openTabs.state);
  const active = tabs.find(t => t.id === activeId);
  const importInput = React.useRef(null);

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
      library.change(prev => ({...prev, collections: prev.collections.map(c => c.id === editingCollId ? {...c, name: editingCollName.trim()} : c)}));
    }
    setEditingCollId(null);
  };

  const commitTabRename = () => {
    if (editingTabName.trim()) {
      openTabs.patch(editingTabId, { name: editingTabName.trim(), dirty: true });
    }
    setEditingTabId(null);
  };

  const openSaveBar = () => {
    const collection = savedIn(active.savedId) || state.collections[0];
    setSaving({ tabId: active.id, name: suggestedName(active), collectionId: collection?.id || '' });
  };

  /** Adds the open request to a collection, as a new entry. */
  const saveAs = () => {
    const name = saving.name.trim() || suggestedName(active);
    const savedId = newId('r');
    library.change(prev => {
      const collections = prev.collections.length > 0
        ? prev.collections
        : [{ id: newId('c'), name: 'Collection 1', open: true, requests: [] }];
      const target = collections.find(c => c.id === saving.collectionId) || collections[0];
      return {
        ...prev,
        collections: collections.map(c => c.id === target.id
          ? { ...c, open: true, requests: [...c.requests, savedRequest(active, savedId, name)] }
          : c),
      };
    });
    updateActive({ savedId, name, dirty: false });
    setSaving(null);
  };

  /** Updates the saved request that is open. */
  const save = () => {
    const request = savedRequest(active, active.savedId, active.name);
    library.change(prev => ({
      ...prev,
      collections: prev.collections.map(c => ({
        ...c, requests: c.requests.map(r => r.id === request.id ? request : r),
      })),
    }));
    updateActive({ dirty: false });
  };

  const removeRequest = async (request) => {
    if (!await confirmAction(`Delete the saved request “${request.name}”?`, 'Delete', 'danger')) return;
    library.change(prev => ({
      ...prev,
      collections: prev.collections.map(c => ({ ...c, requests: c.requests.filter(r => r.id !== request.id) })),
    }));
  };

  const removeCollection = async ({ id, name, requests }) => {
    const contents = requests.length ? ` and its ${requests.length} saved request${requests.length === 1 ? '' : 's'}` : '';
    if (!await confirmAction(`Delete “${name}”${contents}?`, 'Delete', 'danger')) return;
    library.change(prev => ({ ...prev, collections: prev.collections.filter(c => c.id !== id) }));
  };

  const updateActive = (patch) => {
    const replaced = 'body' in patch || 'wsFrames' in patch;
    openTabs.patch(activeId, { dirty: true, ...(replaced && { incomplete: false }), ...patch });
  };

  const toggleCollection = (cid) => library.change(prev => ({
    ...prev,
    collections: prev.collections.map(c => c.id === cid ? { ...c, open: !c.open } : c),
  }));

  const openRequestInTab = ({ id: savedId, ...request }) => {
    const open = tabs.find(t => t.savedId === savedId);
    if (open) openTabs.show(open.id);
    else openTabs.add({ ...request, savedId });
  };
  const newTab = () => openTabs.add();
  const closeTab = async (tab, e) => {
    e.stopPropagation();
    if (losesWork(tab) && !await confirmAction(`Close “${tab.name}” without saving it?`, 'Close', 'danger')) return;
    openTabs.close(tab.id);
  };

  const importCollections = async (e) => {
    const [file] = e.target.files;
    e.target.value = '';
    try {
      const added = readCollections(await file.text());
      library.change(prev => {
        const known = new Set(prev.variables.map(v => v.key));
        return {
          collections: [...prev.collections, ...added.collections],
          variables: [...prev.variables, ...added.variables.filter(v => !known.has(v.key))],
        };
      });
    } catch (err) {
      notifyError(`${file.name} cannot be imported. ${err.message}`);
    }
  };

  const addCollection = () => {
    library.change(prev => ({
      ...prev,
      collections: [...prev.collections, { id: newId('c'), name: `Collection ${prev.collections.length + 1}`, open: true, requests: [] }],
    }));
  };

  const addVariable = () => {
    library.change(prev => ({
      ...prev,
      variables: [...prev.variables, { id: newId('v'), enabled: true, key: `var_${prev.variables.length + 1}`, value: '' }],
    }));
  };

  const resolveVars = React.useMemo(() => variableResolver(state.variables), [state.variables]);

  const send = async () => {
    const { id, response } = active;
    const cancel = new AbortController();
    openTabs.patch(id, { sending: cancel });
    const reply = await forward(active, composedRequest(active, resolveVars), cancel.signal)
      .catch(err => (cancel.signal.aborted ? response : noReply(err.message, 0)));
    openTabs.patch(id, { sending: null, response: reply });
  };

  const actions = (
    <>
      <button className="btn" onClick={addCollection}><span style={{fontSize:14, lineHeight:0}}>＋</span> Collection</button>
      <button className="btn" onClick={() => downloadText(JSON.stringify(state, null, 2), 'oproxy-collections.json')}><Icon name="download" size={11} stroke={1.8} /> Export</button>
      <button className="btn" onClick={() => importInput.current.click()}><Icon name="upload" size={11} stroke={1.8} /> Import</button>
      <input ref={importInput} type="file" accept=".json,application/json" hidden aria-label="Collections file" onChange={importCollections} />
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
                  <Toggle label={`Toggle variable ${v.key}`} on={v.enabled} onChange={(on) => library.change(p => ({...p, variables: p.variables.map(x => x.id === v.id ? {...x, enabled: on} : x)}))} />
                  <div className="cmp-var-k"><input aria-label="Variable name" value={v.key} onChange={e => library.change(p => ({...p, variables: p.variables.map(x => x.id === v.id ? {...x, key: e.target.value} : x)}))} /></div>
                  <div className="cmp-var-v"><input aria-label="Variable value" value={v.value} title={v.value} onChange={e => library.change(p => ({...p, variables: p.variables.map(x => x.id === v.id ? {...x, value: e.target.value} : x)}))} placeholder="value" /></div>
                  <RemoveButton label={`Delete variable ${v.key}`} onClick={() => library.change(p => ({...p, variables: p.variables.filter(x => x.id !== v.id)}))} />
                </div>
              ))}
            </div>
          </div>
        </div>

        <div className="cmp-editor">
          <div className="cmp-tabs">
            {tabs.map(t => (
              <div key={t.id}
                   className={'cmp-tab' + (t.id === activeId ? ' on' : '')}
                   onClick={() => { if (editingTabId !== t.id) openTabs.show(t.id); }}>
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
                <button className="cmp-tab-x" onClick={(e) => closeTab(t, e)} aria-label={`Close request tab ${t.name}`}>×</button>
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

          {active && <ComposeEditor key={active.id} tab={active} updateActive={updateActive} send={send} save={savedIn(active.savedId) && save} openSaveBar={openSaveBar} resolveVars={resolveVars} />}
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
function ComposeEditor({ tab, updateActive, send, save, openSaveBar, resolveVars }) {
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
  const request = composedRequest(tab, resolveVars);
  const showResolved = tab.url.includes('{{');
  const validationError = validateComposeTargetForKind(tab.kind, request.url);
  const inUrl = (/\?([^#]*)/.exec(tab.url)?.[1] || '').split('&').filter(Boolean).length;
  const unknown = unknownVariables([
    ...request.headers.flat(), ...(request.bodyEncoding ? [] : [request.body || '']),
    ...(tab.kind === 'websocket' ? request.frames.map(f => f.payload) : []),
  ].join('\n'));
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
        authType: 'none',
        contentType: contentTypeFromHeaders(parsed.headers),
        response: null,
        dirty: true,
      });
      setBodyTab(parsed.body ? 'body' : 'headers');
    } catch (err) {
      notifyError(err);
    }
  };

  const switchKind = (kind) => {
    if (kind === tab.kind) return;
    const scheme = kind === 'websocket' ? 'ws' : 'http';
    const patch = { kind, response: null, url: tab.url.replace(/^(http|ws)(?=s?:\/\/)/i, scheme) };
    if (kind === 'websocket') {
      patch.method = 'GET';
      patch.bodyMode = 'none';
      patch.wsFrames = tab.wsFrames?.length ? tab.wsFrames : [helloFrame()];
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
      setBodyTab(METHODS_WITH_BODY.includes(patch.method) ? 'body' : 'headers');
    }
    updateActive(patch);
  };

  const bodyFromFile = () => {
    const input = document.createElement('input');
    input.type = 'file';
    input.onchange = async () => {
      const [file] = input.files;
      // The reader writes `data:<type>;base64,<content>`.
      const reader = new FileReader();
      reader.onload = () => {
        // It may have been edited while the file was read.
        const { headers, kind } = openTabs.state.tabs.find(t => t.id === tab.id) || tab;
        const isNamed = enabledPairs(headers).some(h => resolveVars(h.key).trim().toLowerCase() === 'content-type');
        const type = { id: newId('n'), on: true, key: 'content-type', value: file.type };
        openTabs.patch(tab.id, {
          dirty: true,
          incomplete: false,
          body: reader.result.split(',')[1] || '',
          bodyEncoding: 'base64',
          ...(kind === 'http' && file.type && !isNamed && { headers: [...headers, type] }),
        });
      };
      reader.onerror = () => notifyError(reader.error.message);
      reader.readAsDataURL(file);
    };
    input.click();
  };

  /** A body that was typed for another method stays here, but is not sent. */
  const switchMethod = (method) => {
    if (METHODS_WITH_BODY.includes(method)) {
      updateActive({ method, bodyMode: 'raw' });
      setBodyTab('body');
    } else {
      updateActive({ method, bodyMode: ['GET', 'HEAD'].includes(method) ? 'none' : tab.bodyMode });
    }
  };

  const sendWithKeys = (event) => {
    const asks = event.target.matches('.cmp-url') || event.ctrlKey || event.metaKey;
    if (event.key !== 'Enter' || !asks || validationError || tab.sending) return;
    event.preventDefault();
    send();
  };

  return (
    <div style={{ display: 'contents' }} onKeyDown={sendWithKeys}>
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
                  onChange={e => switchMethod(e.target.value)}
                  data-m={tab.kind === 'grpc' ? 'POST' : tab.method}>
            {[...new Set(['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD', 'OPTIONS', tab.method])].map(m => <option key={m}>{m}</option>)}
          </select>
        )}
        <input className="cmp-url"
               aria-label="Request URL"
               placeholder={tab.kind === 'websocket' ? 'wss://{{base}}/socket' : tab.kind === 'grpc' ? 'https://{{base}}/pkg.Service/Method' : 'https://{{base}}/api/resource'}
               value={tab.url}
               onChange={e => updateActive({ url: e.target.value })}
               onPaste={handleUrlPaste} />
        {tab.sending
          ? <button className="btn" onClick={() => tab.sending.abort()} title="Stop waiting for the reply">Cancel</button>
          : <button className="btn primary" onClick={send} disabled={!!validationError}><Icon name="resume" size={10} /> Send</button>}
        <button className="btn" title={tab.kind === 'websocket' ? 'Copy as a websocat command' : 'Copy as a cURL command'}
                onClick={() => copyText(buildComposeCommand(tab, resolveVars))}>
          {tab.kind === 'websocket' ? 'websocat' : 'cURL'}
        </button>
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
          <span>{request.url}</span>
        </div>
      )}
      {validationError && (
        <div className="cmp-error">
          {validationError}
        </div>
      )}
      {tab.incomplete && (
        <div className="cmp-error">
          oproxy kept only part of what was sent, so this request is incomplete. Complete its {tab.kind === 'websocket' ? 'frames' : 'body'} before you send it.
        </div>
      )}
      {unknown.length > 0 && (
        <div className="cmp-error">There is no variable for {unknown.join(', ')}. It is sent as it is.</div>
      )}

      <div className="cmp-body-tabs">
        {requestTabs.map(k => (
          <button key={k}
                  className={'tab' + (bodyTab === k ? ' on' : '')}
                  onClick={() => setBodyTab(k)}>
            {k.charAt(0).toUpperCase() + k.slice(1)}
            {k === 'headers' && <span className="count">{tab.headers.filter(h => h.on).length}</span>}
            {k === 'params' && <span className="count">{tab.params.filter(p => p.on).length + inUrl}</span>}
            {k === 'auth' && tab.authType !== 'none' && <span className="count">1</span>}
            {(k === 'body' || k === 'message') && request.body && <span className="count">1</span>}
            {k === 'frames' && <span className="count">{enabledWsFrames(tab.wsFrames).length}</span>}
          </button>
        ))}
      </div>

      <div className="cmp-pane">
        {bodyTab === 'headers' && (
          <KvEditor items={tab.headers} onChange={(headers) => updateActive({ headers })}
                    addLabel="+ Header" placeholderK="Header" placeholderV="Value" />
        )}
        {bodyTab === 'params' && inUrl > 0 && (
          <p className="body-notice">The URL has {plural(inUrl, 'parameter')} of its own. Those below are added to {inUrl === 1 ? 'it' : 'them'}.</p>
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
            {tab.authType !== 'none' && (
              <p className="mute" style={{ fontSize: 11 }}>
                Saving the request leaves these out, because the browser would store them unprotected.
              </p>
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
                  {[...new Set([...BODY_TYPES, tab.contentType])].map(type => <option key={type}>{type}</option>)}
                </select>
              )}
              <div className="spacer" />
              {tab.bodyMode !== 'none' && <button className="copy-btn" onClick={bodyFromFile} title="Send the exact bytes of a file, such as an encoded protobuf message">From file</button>}
              {tab.bodyMode !== 'none' && !tab.bodyEncoding && tab.contentType.includes('json') && <button className="copy-btn" onClick={() => beautifyBody(tab, updateActive)}>Beautify</button>}
            </div>
            {tab.bodyMode !== 'none' && tab.bodyEncoding && (
              <div className="mute" style={{ padding: 14 }}>
                <p>Binary body, {fmtBytes(base64Size(tab.body))}. It is sent as it is here and cannot be edited as text.</p>
                <button className="btn sm" onClick={() => downloadBytes(tab.body, 'body.bin')}>Download body</button>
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

      {tab.sending && <div className="cmp-sending" role="status">Waiting for the whole reply… Sessions shows a live stream while it runs.</div>}
      {tab.response && !tab.sending && (
        <ResponsePane key={tab.response.when} response={tab.response} onClose={() => openTabs.patch(tab.id, { response: null })} />
      )}
    </div>
  );
}

function ResponsePane({ response, onClose }) {
  const { status, statusText, error, frames, timeMs, size, headers, protocol } = response;
  const views = error ? [] : frames ? ['frames', 'timing'] : ['body', 'headers', 'timing'];
  const [view, setView] = React.useState(views[0]);
  return (
    <div className="cmp-response">
      <div className="cmp-res-bar">
        <span className="cell-status" data-c={status ? String(status)[0] : '5'}>{status || ''} {statusText}</span>
        <span className="mute">·</span>
        <span>{timeMs} ms</span>
        {!error && <><span className="mute">·</span><span>{fmtBytes(size)}</span></>}
        <div className="spacer" />
        <div className="cmp-body-tabs">
          {views.map(k => (
            <button key={k} className={'tab' + (view === k ? ' on' : '')} onClick={() => setView(k)}>{k}</button>
          ))}
        </div>
        <button className="icon-btn" onClick={onClose} title="Close response" aria-label="Close response"><Icon name="x" size={12} /></button>
      </div>
      <div className="cmp-res-body">
        {error && <div className="cmp-no-reply" role="alert">{error}</div>}
        {view === 'frames' && <FrameList frames={frames} />}
        {view === 'body' && <ResponseBody response={response} />}
        {view === 'headers' && <HeaderList obj={headers} />}
        {view === 'timing' && (
          <div className="kv" style={{ padding: 12 }}>
            {protocol && (
              <>
                <div className="k">Protocol</div><div className="v">{protocol.downstream}{protocol.upstream ? ` → ${protocol.upstream}` : ''}</div>
                <div className="k">Application</div><div className="v">{protocol.application}</div>
                <div className="k">Body mode</div><div className="v">{protocol.body_mode}</div>
              </>
            )}
            <div className="k">Total</div><div className="v hi">{timeMs} ms</div>
          </div>
        )}
      </div>
    </div>
  );
}

const indented = text => { try { return formatJson(text); } catch { return text; } };

function ResponseBody({ response }) {
  const contentType = headerValues(response.headers, 'content-type')[0] || '';
  const text = decodeTextCapture(response, contentType);
  const mime = contentType.split(';')[0].trim();
  if (text) return <CodeBlock title="Reply" lang={mime} content={mime.endsWith('json') ? indented(text) : text} />;
  if (response.size === 0) return <div className="empty">The reply has no body.</div>;
  return (
    <div className="cmp-binary">
      {mime.startsWith('image/') && <img src={`data:${mime};base64,${response.body}`} alt="The image in the reply" />}
      <span className="mute">{mime || 'Binary data'}, {fmtBytes(response.size)}</span>
      <button className="btn sm" onClick={() => downloadBytes(response.body, 'body.bin')}>Download body</button>
    </div>
  );
}

function WsFramesEditor({ frames, onChange }) {
  const update = (id, patch) => onChange(frames.map(f => f.id === id ? { ...f, ...patch } : f));
  const remove = (id) => onChange(frames.filter(f => f.id !== id));
  const add = () => onChange([...frames, { ...helloFrame(), payload: '' }]);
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
          <div className="v" title={f.payload || ''}>{f.payload || (f.payload_len ? fmtBytes(f.payload_len) : 'empty')}</div>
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
  const add = () => onChange([...items, { id: newId('n'), on: true, key: '', value: '' }]);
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

Object.assign(window, { ComposeSurface, openInCompose });
