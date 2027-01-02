import React from 'react';
const { Icon, inOrder, onSessionChanges, callApi, useRefresh, useServer, useRules, readNow, mayReplace, Toggle, SurfaceShell, fetchJson, sendJson, notifyError, oneAtATime, ask, formDialog, confirmAction, nonEmpty, MockModal, EMPTY_MOCK_LOC, mockType, textFromBase64, plural, protoShort } = window;
/* Additional surfaces: Mock / Lua / Webhooks / Settings / DNS / Capture / Shortcuts modal */

function mockSummary(rule) {
  const type = mockType(rule);
  const count = (list, noun) => `${list?.length || 0} ${noun}${list?.length === 1 ? '' : 's'}`;
  if (type === 'web_socket_script') return count(rule.behavior.frames, 'frame');
  if (type === 'grpc_script') return count(rule.behavior.messages, 'message');
  if (type === 'tunnel_decision') return rule.behavior.decision?.allow ? 'allow tunnel' : 'deny tunnel';
  return count(rule.behavior?.responses || rule.responses, 'response');
}

// ─── Mock Server ───────────────────────────────────────────────────────
const MOCK_COLUMNS = { gridTemplateColumns: '36px minmax(120px, 2fr) 80px minmax(70px, 2fr) minmax(90px, 1fr) 70px 120px' };

function MockSurface({ createFrom }) {
  const { rules, reload, change, save, remove } = useRules('/admin/mock/rules');
  const [expanded, setExpanded] = React.useState(null);
  const [mockEdit, setMockEdit] = React.useState(undefined); // undefined=closed, null=new, obj=editing
  // Requests count as calls.
  React.useEffect(() => onSessionChanges(reload), [reload]);
  // Pre-fill from create-from-session action
  React.useEffect(() => { if (createFrom) setMockEdit(createFrom); }, [createFrom]);
  const saveMock = async (changes) => {
    const name = changes.name || mockEdit?.name || `Mock ${changes.location.path || '*'}`;
    if (await save(mockEdit, { ...changes, name })) setMockEdit(undefined);
  };
  const resetMock = async (rule) => {
    await sendJson(`/admin/mock/rules/${encodeURIComponent(rule.id)}/reset`, 'POST').catch(notifyError);
    await reload();
  };
  const totalCalls = rules.reduce((a, r) => a + (r.call_count || 0), 0);
  const maxCalls = Math.max(1, ...rules.map(r => r.call_count || 0));
  return (
    <SurfaceShell title="Mock Server"
                  sub={`${rules.filter(r => r.enabled).length} active · ${totalCalls} mock responses served`}
                  actions={<>
                    <button className="btn primary" onClick={() => setMockEdit(null)}>＋ Add mock</button>
                  </>}>
      <div className="rule-head" style={MOCK_COLUMNS}>
        <div></div><div>Name / scope</div><div>Methods</div><div>Path</div><div>Behavior</div><div style={{ textAlign: 'right' }}>Calls</div><div></div>
      </div>
      {rules.length === 0 && <div className="empty">No mock rules are configured.</div>}
      {rules.map(r => {
        const loc = r.location || {};
        const methods = loc.methods?.length ? loc.methods.join(', ') : '*';
        const firstMethod = loc.methods?.[0] || 'GET';
        return (
        <React.Fragment key={r.id}>
          <div className={'rule-row' + (r.enabled ? '' : ' off')} style={MOCK_COLUMNS}>
            <div className="col-toggle"><Toggle label={`Toggle mock rule ${r.name}`} on={r.enabled} onChange={enabled => change(r.id, { enabled })} /></div>
            <div className="col-match">
              <div style={{ color: 'var(--text-hi)', fontFamily: 'var(--font-sans)', fontSize: 12, fontWeight: 500 }}>{r.name}</div>
              <div className="dim" style={{ fontSize: 11 }}>{loc.host || 'any host'}</div>
            </div>
            <div><span className="cell-method" data-m={firstMethod}>{methods}</span></div>
            <div className="col-match" style={{ color: 'var(--c-3xx)' }}>{loc.path || '.*'}</div>
            <div className="col-meta">
              {mockSummary(r)}
              {mockType(r) !== 'http_response' && <span className="mute"> · {mockType(r).replace(/_/g, ' ')}</span>}
            </div>
            <div className="cell-num" style={{ fontFamily: 'var(--font-mono)', display: 'flex', flexDirection: 'column', alignItems: 'flex-end', gap: 2 }}>
              <span>{(r.call_count || 0).toLocaleString()} <button className="copy-btn" onClick={() => resetMock(r)} aria-label={`Reset mock call count for ${r.name}`}>↺</button></span>
              {(r.call_count || 0) > 0 && (
                <div style={{ width: '100%', height: 3, background: 'var(--border)', borderRadius: 2 }}>
                  <div style={{ height: '100%', width: `${Math.round((r.call_count || 0) / maxCalls * 100)}%`, background: 'var(--c-2xx, #30a14e)', borderRadius: 2, transition: 'width 0.3s' }} />
                </div>
              )}
            </div>
            <div className="col-act">
              <button className="copy-btn" onClick={() => setExpanded(expanded === r.id ? null : r.id)} aria-expanded={expanded === r.id} aria-label={`${expanded === r.id ? 'Hide' : 'Show'} mock responses for ${r.name}`}>
                {expanded === r.id ? 'hide' : 'show'}
              </button>
              <button className="copy-btn" onClick={() => setMockEdit(r)} aria-label={`Edit mock rule ${r.name}`}>edit</button>
              <button className="copy-btn" onClick={() => remove(r.id, 'Delete this mock rule?')} aria-label={`Delete mock rule ${r.name}`}>×</button>
            </div>
          </div>
          {expanded === r.id && (
            <div style={{ background: 'var(--surface-2)', padding: '12px 16px 14px', borderBottom: '1px solid var(--border)' }}>
              {mockType(r) === 'http_response' && ((r.responses || r.behavior?.responses || []).map((res, i) => (
                <div key={i} style={{ display: 'grid', gridTemplateColumns: '60px 80px 100px 1fr', alignItems: 'center', gap: 12, fontFamily: 'var(--font-mono)', fontSize: 11.5, padding: '6px 0' }}>
                  <span className="dim">variant {i + 1}</span>
                  <span className="cell-status" data-c={String(res.status)[0]}>{res.status}</span>
                  <span className="dim">+{res.delay_ms || 0} ms</span>
                  <code style={{ background: 'var(--bg-deep)', padding: '4px 8px', borderRadius: 4, color: 'var(--text)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{res.body}</code>
                </div>
              )))}
              {mockType(r) === 'web_socket_script' && (r.behavior?.frames || []).map((frame, i) => (
                <div key={i} style={{ display: 'grid', gridTemplateColumns: '60px 80px 100px 1fr', alignItems: 'center', gap: 12, fontFamily: 'var(--font-mono)', fontSize: 11.5, padding: '6px 0' }}>
                  <span className="dim">frame {i + 1}</span><span>op {frame.opcode}</span><span className="dim">+{frame.delay_ms || 0} ms</span><code style={{ background: 'var(--bg-deep)', padding: '4px 8px', borderRadius: 4 }}>{frame.payload}</code>
                </div>
              ))}
              {mockType(r) === 'grpc_script' && (r.behavior?.messages || []).map((msg, i) => (
                <div key={i} style={{ display: 'grid', gridTemplateColumns: '80px 100px 1fr', alignItems: 'center', gap: 12, fontFamily: 'var(--font-mono)', fontSize: 11.5, padding: '6px 0' }}>
                  <span className="dim">message {i + 1}</span><span className="dim">+{msg.delay_ms || 0} ms</span><code style={{ background: 'var(--bg-deep)', padding: '4px 8px', borderRadius: 4 }}>{textFromBase64(msg.payload_base64) ?? msg.payload_base64}</code>
                </div>
              ))}
              {mockType(r) === 'tunnel_decision' && (
                <div style={{ fontFamily: 'var(--font-mono)', fontSize: 11.5 }}>
                  {r.behavior?.decision?.allow ? 'allow' : 'deny'} · +{r.behavior?.decision?.delay_ms || 0} ms
                </div>
              )}
            </div>
          )}
        </React.Fragment>
      ); })}
      {mockEdit !== undefined && (
        <MockModal rule={mockEdit} onClose={() => setMockEdit(undefined)} onSave={saveMock} />
      )}
    </SurfaceShell>
  );
}

// ─── Lua scripts ───────────────────────────────────────────────────────

const NEW_SCRIPT = `-- Runs for every request, and again for its reply.
if request then
  -- request.headers["x-debug"] = "1"
  -- abort(403, "blocked")
end
if response then
  -- log(response.status)
end
`;

/** What the script printed and why it failed, newest last. */
function ScriptOutput({ id }) {
  const [lines, setLines] = React.useState([]);
  const end = React.useRef(null);
  React.useEffect(() => {
    let current = true;
    const load = () => fetchJson(`/admin/scripts/${encodeURIComponent(id)}/output`, null)
      .then(next => { if (current && next) setLines(next); });
    setLines([]);
    load();
    const timer = setInterval(load, 2000);
    return () => { current = false; clearInterval(timer); };
  }, [id]);
  const newest = lines.at(-1)?.at;
  React.useEffect(() => { end.current?.scrollIntoView({ block: 'nearest' }); }, [newest]);
  return (
    <div className="script-output" role="log" aria-label="Script output">
      {lines.length === 0 && <span className="mute">What the script prints with log() and its errors appear here.</span>}
      {lines.map((line, index) => (
        <div key={index} className={line.is_error ? 'error' : ''}>
          <time>{new Date(line.at).toLocaleTimeString()}</time>{line.text}
        </div>
      ))}
      <div ref={end} />
    </div>
  );
}

/** Code that is not saved yet, and what it was `basedOn`, by script. It outlives a visit to another page. */
let scriptDrafts = {};

function LuaSurface() {
  const { rules: scripts, change, save, remove } = useRules('/admin/scripts');
  const [activeId, setActiveId] = React.useState(null);
  const [drafts, setDrafts] = React.useState(scriptDrafts);
  React.useEffect(() => { scriptDrafts = drafts; }, [drafts]);
  const active = scripts.find(s => s.id === activeId) || scripts[0];
  const isChanged = script => script.id in drafts && drafts[script.id].code !== script.code;

  const edit = code => setDrafts(all => ({ ...all, [active.id]: { basedOn: active.code, ...all[active.id], code } }));
  const [saveOnce] = React.useState(() => oneAtATime(save => save()));
  const saveCode = () => saveOnce(async () => {
    const { id } = active;
    const { code, basedOn } = drafts[id];
    // Its name and its switch are not what is edited here.
    if (!await save({ ...active, code: basedOn }, { code }).catch(notifyError)) return;
    setDrafts(({ [id]: draft, ...others }) => (draft === undefined || draft.code === code ? others : { ...others, [id]: { ...draft, basedOn: code } }));
  });
  const newScript = async () => {
    const before = new Set(scripts.map(script => script.id));
    const name = await ask('Script name', `Script ${scripts.length + 1}`,
      name => nonEmpty(name) && save(null, { name, enabled: false, code: NEW_SCRIPT }));
    if (!nonEmpty(name)) return;
    setActiveId((await readNow('/admin/scripts')).findLast(script => !before.has(script.id))?.id);
  };
  const renameScript = async () => {
    const name = await ask('Rename script', active.name);
    if (nonEmpty(name) && name !== active.name) await change(active.id, { name });
  };

  return (
    <SurfaceShell title="Lua scripts"
                  sub="sandboxed Lua 5.4 · runs after rewrite middleware"
                  actions={<button className="btn primary" onClick={newScript}>＋ New script</button>}>
      <div style={{ display: 'grid', gridTemplateColumns: '260px 1fr', height: '100%' }}>
        <div style={{ borderRight: '1px solid var(--border)', overflow: 'auto' }}>
          {scripts.length === 0 && <div className="empty" style={{ minHeight: 160 }}>No Lua scripts are configured.</div>}
          {scripts.map(s => {
            const lines = s.code.split('\n').length;
            return (
              <div key={s.id} className={'script-item' + (active?.id === s.id ? ' on' : '')}>
                <Toggle on={s.enabled} onChange={enabled => change(s.id, { enabled })} label={`Toggle Lua script ${s.name}`} />
                <button onClick={() => setActiveId(s.id)} aria-current={active?.id === s.id}>
                  <span style={{ color: s.enabled ? 'var(--text-hi)' : 'var(--text-low)' }}>{s.name}{isChanged(s) && ' •'}</span>
                  <small>{lines} {lines === 1 ? 'line' : 'lines'}{isChanged(s) && ' · not saved'}</small>
                </button>
              </div>
            );
          })}
        </div>

        {!active ? (
          <div className="empty" style={{ flex: 1, display: 'flex', flexDirection: 'column', alignItems: 'center', justifyContent: 'center', gap: 8, color: 'var(--text-mid)' }}>
            <span style={{ fontSize: 13 }}>No script selected</span>
            <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>Create a script with + New script or select one from the list</span>
          </div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', minHeight: 0 }}>
            <div style={{ display: 'flex', alignItems: 'center', padding: '8px 14px', gap: 10, borderBottom: '1px solid var(--border)', background: 'var(--surface)' }}>
              <span style={{ fontFamily: 'var(--font-mono)', fontSize: 12, color: 'var(--text-hi)' }}>{active.name}</span>
              <span className="mute" style={{ fontSize: 11 }}>· Lua 5.4 · sandboxed</span>
              <div className="spacer" />
              <button className="btn sm ghost" onClick={renameScript} aria-label={`Rename Lua script ${active.name}`}>Rename</button>
              <button className="btn sm ghost" onClick={() => remove(active.id, 'Delete this Lua script?')} aria-label={`Delete Lua script ${active.name}`}>Delete</button>
              <button className="btn sm" disabled={!isChanged(active)} onClick={saveCode} aria-label={`Save Lua script ${active.name}`}>Save</button>
            </div>
            <div style={{ flex: 1, overflow: 'auto', background: 'var(--bg-deep)', padding: '12px 4px 12px 0' }}>
              <textarea
                className="cmp-textarea"
                aria-label="Lua script code"
                value={drafts[active.id]?.code ?? active.code}
                onChange={e => edit(e.target.value)}
                spellCheck="false"
                style={{ width: '100%', minHeight: '100%', border: 0, background: 'transparent', color: 'var(--text)', fontFamily: 'var(--font-mono)', fontSize: 12, lineHeight: 1.55, resize: 'none', outline: 'none', padding: '0 12px' }}
              />
            </div>
            <ScriptOutput id={active.id} />
          </div>
        )}
      </div>
    </SurfaceShell>
  );
}

// ─── Webhooks ──────────────────────────────────────────────────────────
const WEBHOOK_EVENTS = [
  { value: 'request_captured', label: 'Request captured' },
  { value: 'response_captured', label: 'Response captured' },
];

function DeliveryResult({ delivery }) {
  if (!delivery) return <span className="mute">Never</span>;
  const ok = delivery.status >= 200 && delivery.status < 300;
  return (
    <span title={delivery.error ? undefined : `The receiver answered ${delivery.status}`}>
      {new Date(delivery.at).toLocaleTimeString()}
      {' · '}<span style={{ color: ok ? 'var(--c-2xx)' : 'var(--c-5xx)' }}>{delivery.status || 'failed'}</span>
      {delivery.error && <div className="mute" style={{ fontSize: 11 }}>{delivery.error}</div>}
    </span>
  );
}

function WebhooksSurface() {
  const { rules: hooks, change, save, remove } = useRules('/admin/webhooks');
  const hookDialog = (title, hook) => formDialog(title, [
    { name: 'name', label: 'Name', value: hook.name, placeholder: 'optional' },
    { name: 'url', label: 'Webhook URL', value: hook.url, placeholder: 'https://example.com/hook' },
    { name: 'events', label: 'Events', type: 'checkboxGroup', value: hook.events, options: WEBHOOK_EVENTS },
    { name: 'secret', label: 'Secret', type: 'password', value: hook.secret, placeholder: 'optional' },
  ], ({ name, url, events, secret }) => {
    if (!url) throw new Error('Enter the address to call');
    if (!events.length) throw new Error('Select at least one event');
    return save(hook, { name: name || null, url, events, secret: secret || null });
  });
  const addWebhook = () => hookDialog('Add webhook', { events: WEBHOOK_EVENTS.map(event => event.value) });
  return (
    <SurfaceShell title="Webhooks"
                  sub="send an HTTP POST when a request or its reply is recorded"
                  actions={<button className="btn primary" onClick={addWebhook}>＋ Add webhook</button>}>
      <div className="rule-head" style={{ gridTemplateColumns: '36px 1.2fr 2fr 1fr 0.8fr 100px' }}>
        <div></div><div>Name</div><div>URL</div><div>Events</div><div>Last delivery</div><div></div>
      </div>
      {hooks.length === 0 && <div className="empty">No webhooks are configured.</div>}
      {hooks.map(h => (
        <div key={h.id} className={'rule-row' + (h.enabled ? '' : ' off')} style={{ gridTemplateColumns: '36px 1.2fr 2fr 1fr 0.8fr 100px' }}>
          <div className="col-toggle"><Toggle label={`Toggle webhook ${h.url}`} on={h.enabled} onChange={enabled => change(h.id, { enabled })} /></div>
          <div className="col-match" style={{ fontFamily: 'var(--font-sans)', color: 'var(--text-hi)', fontSize: 12, fontWeight: 500 }}>{h.name || <span className="mute" style={{ fontSize: 11 }}>{h.id}</span>}</div>
          <div className="col-match" style={{ color: 'var(--text-mid)' }}>{h.url}</div>
          <div className="col-meta">
            {h.events.map(e => <span key={e} className="tag-badge" style={{ marginLeft: 0, marginRight: 4 }}>{e}</span>)}
          </div>
          <div className="col-meta">
            <DeliveryResult delivery={h.last_delivery} />
          </div>
          <div className="col-act">
            <button className="copy-btn" onClick={() => hookDialog('Edit webhook', h)} aria-label={`Edit webhook ${h.url}`}>edit</button>
            <button className="copy-btn" onClick={() => remove(h.id, 'Delete this webhook?')} aria-label={`Delete webhook ${h.url}`}>×</button>
          </div>
        </div>
      ))}
    </SurfaceShell>
  );
}

// ─── DNS Override ──────────────────────────────────────────────────────
const DNS_URL = '/admin/dns';

/** oproxy writes an override that is on as just its address. */
const dnsEntry = entry => (typeof entry === 'string' ? { ip: entry, enabled: true } : { ip: entry.ip, enabled: entry.enabled !== false });

function DnsSurface() {
  const [overrides, load] = useServer(DNS_URL, {});
  const entries = Object.entries(overrides).map(([host, entry]) => ({ id: host, host, ...dnsEntry(entry) }));
  const put = (host, entry) => sendJson(`${DNS_URL}/${encodeURIComponent(host)}`, 'PUT', entry);
  const remove = (host) => sendJson(`${DNS_URL}/${encodeURIComponent(host)}`, 'DELETE')
    .catch(error => { if (error.status !== 404) throw error; });
  const toggleDns = async ({ host }, enabled) => {
    try {
      const known = await readNow(DNS_URL);
      if (!Object.hasOwn(known, host)) throw new Error('This was deleted elsewhere');
      await put(host, { ...dnsEntry(known[host]), enabled });
    } catch (error) { notifyError(error); }
    await load();
  };
  const dnsDialog = async (title, old) => {
    let added = null;
    await formDialog(title, [
      { name: 'host', label: 'Hostname', value: old?.host, placeholder: 'api.example.com' },
      { name: 'ip', label: 'Address to use', value: old?.ip, placeholder: '127.0.0.1' },
    ], async ({ host, ip }) => {
      if (!host || !ip) throw new Error('Enter a hostname and the address to use for it');
      const name = host.toLowerCase();
      const known = await readNow(DNS_URL);
      if (name !== old?.host && name !== added && Object.hasOwn(known, name)) throw new Error(`${name} already has an override`);
      const now = old && Object.hasOwn(known, old.host) ? dnsEntry(known[old.host]) : null;
      if (now && !added && !await mayReplace({ ip: old.ip, enabled: old.enabled }, now)) return false;
      await put(name, { ip, enabled: now?.enabled ?? true });
      // An earlier attempt may have added a name and then failed to remove the old one.
      const replaced = [old?.host, added].filter(host => host && host !== name && Object.hasOwn(known, host));
      added = name;
      for (const host of replaced) await remove(host);
      return true;
    });
    await load();
  };
  const deleteDns = async (d) => {
    await remove(d.host).catch(notifyError);
    await load();
  };
  return (
    <SurfaceShell title="DNS Override"
                  sub="connect to fixed addresses instead of asking DNS · CONNECT tunnels included"
                  actions={<button className="btn primary" onClick={() => dnsDialog('Add DNS override')}>＋ Add override</button>}>
      <div className="rule-head" style={{ gridTemplateColumns: '36px 1fr 160px 100px' }}>
        <div></div><div>Hostname</div><div>Address</div><div></div>
      </div>
      {entries.length === 0 && <div className="empty">No DNS overrides are configured.</div>}
      {entries.map(d => (
        <div key={d.id} className={'rule-row' + (d.enabled ? '' : ' off')} style={{ gridTemplateColumns: '36px 1fr 160px 100px' }}>
          <div className="col-toggle"><Toggle label={`Toggle DNS override ${d.host}`} on={d.enabled} onChange={enabled => toggleDns(d, enabled)} /></div>
          <div className="col-match">{d.host}</div>
          <div className="col-match" style={{ color: 'var(--c-3xx)' }}>{d.ip}</div>
          <div className="col-act">
            <button className="copy-btn" onClick={() => dnsDialog('Edit DNS override', d)} aria-label={`Edit DNS override ${d.host}`}>edit</button>
            <button className="copy-btn" onClick={() => deleteDns(d)} aria-label={`Delete DNS override ${d.host}`}>×</button>
          </div>
        </div>
      ))}
    </SurfaceShell>
  );
}

// ─── Capture Filter ────────────────────────────────────────────────────
const FILTER_URL = '/admin/capture-filter';

function CaptureFilterSurface() {
  const [filter, load] = useServer(FILTER_URL, null);
  const { mode = null, hosts = [] } = filter || {};
  const [input, setInput] = React.useState('');
  /** Saving sends the whole filter, so `next` changes what oproxy has by now. */
  const save = async (next) => {
    try {
      const now = await readNow(FILTER_URL);
      await sendJson(FILTER_URL, 'POST', { ...now, ...next(now) });
      return true;
    } catch (error) {
      notifyError(error);
      return false;
    } finally {
      await load();
    }
  };
  const setRemoteMode = mode => save(() => ({ mode }));
  const addHost = async () => {
    const value = input.trim();
    if (!value) return;
    const added = await save(({ hosts }) => {
      if (hosts.some(host => host.toLowerCase() === value.toLowerCase())) throw new Error(`${value} is in the list already`);
      return { hosts: [...hosts, value] };
    });
    if (added) setInput('');
  };
  const removeHost = host => save(({ hosts }) => ({ hosts: hosts.filter(one => one !== host) }));

  return (
    <SurfaceShell title="Capture Filter"
                  sub="control which hosts get recorded into the session log">
      <div style={{ padding: 16 }}>
        <div className="insp-card" style={{ margin: 0, marginBottom: 16 }}>
          <div className="head">
            <Icon name="filter" size={14} stroke={1.6} />
            <h3>Recording mode</h3>
            <div className="right">
              <fieldset className="segctl" disabled={mode === null}>
                <button className={mode === 'disabled' ? 'on' : ''} onClick={() => setRemoteMode('disabled')}>Record all</button>
                <button className={mode === 'allowlist' ? 'on' : ''} onClick={() => setRemoteMode('allowlist')}>Allowlist</button>
                <button className={mode === 'denylist' ? 'on' : ''} onClick={() => setRemoteMode('denylist')}>Denylist</button>
              </fieldset>
            </div>
          </div>
          <div className="body">
            <p>
              {mode === 'disabled' && 'Every proxied request is recorded into the session log.'}
              {mode === 'allowlist' && 'Only matching hosts are recorded. Non-matching traffic is still proxied.'}
              {mode === 'denylist' && 'Matching hosts are skipped from recording. Traffic is still proxied.'}
            </p>
          </div>
        </div>

        {mode === 'allowlist' && (
          <div className="warn-strip" style={{ marginBottom: 16 }}>
            {hosts.length === 0
              ? 'Nothing is recorded, because the list is empty.'
              : <>Only traffic to {hosts.map((host, i) => <React.Fragment key={host}>{i > 0 && ', '}<code>{host}</code></React.Fragment>)} is recorded.</>}
          </div>
        )}

        {mode !== null && mode !== 'disabled' && (
          <div className="insp-card" style={{ margin: 0 }}>
            <div className="head">
              <h3>Host patterns</h3>
              <span className="meta">{plural(hosts.length, 'pattern')} · part of a host name, or a glob for all of it</span>
              <div className="right">
                <input className="cmp-input" aria-label="Capture filter host pattern" value={input} onChange={e => setInput(e.target.value)}
                       onKeyDown={e => { if (e.key === 'Enter') addHost(); }}
                       placeholder="api.example.com or *.example.com"
                       style={{ width: 240 }} />
                <button className="btn primary sm" onClick={addHost}>Add</button>
              </div>
            </div>
            <div className="body" style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
              {hosts.map((h, i) => (
                <span key={i} className="pat" style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                  {h}
                  <button onClick={() => removeHost(h)}
                          aria-label={`Remove capture filter host ${h}`}
                          style={{ background: 'transparent', border: 0, color: 'var(--text-low)', cursor: 'pointer', padding: 0, lineHeight: 1 }}>×</button>
                </span>
              ))}
              {hosts.length === 0 && <span className="mute" style={{ fontSize: 11 }}>(no host patterns yet)</span>}
            </div>
          </div>
        )}
      </div>
    </SurfaceShell>
  );
}

// ─── Settings ──────────────────────────────────────────────────────────
const PROXY_PASSWORD = /^([^/]*\/\/[^:/]*:)([^/]*)(?=@)/;
const HIDDEN_PASSWORD = '•••';
const hidePassword = (url) => url?.replace(PROXY_PASSWORD, `$1${HIDDEN_PASSWORD}`);
/** The URL as edited, with the password that was hidden while editing. */
const keepPassword = (url, before) => url.replace(PROXY_PASSWORD, (all, start, password) =>
  password === HIDDEN_PASSWORD ? start + (PROXY_PASSWORD.exec(before)?.[2] ?? '') : all);

function SettingsSurface() {
  const [cfg, setCfg] = React.useState(null);
  const [upstream, setUpstream] = React.useState(null);
  const [socks5, setSocks5] = React.useState(null);
  const [upd, setUpd] = React.useState(null);
  const [errors, setErrors] = React.useState({});

  const load = React.useMemo(() => {
    const part = async (label, url) => {
      try {
        const res = await callApi(url);
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        return { label, value: await res.json() };
      } catch (error) {
        return { label, value: null, error: error.message };
      }
    };
    return inOrder(() => Promise.all([
      part('config', '/admin/config'),
      part('upstream proxy', '/admin/upstream-proxy'),
      part('socks5', '/admin/socks5/status'),
      part('update', '/admin/update'),
    ]), ([config, upstreamProxy, socksStatus, update]) => {
      setCfg(config.value);
      setUpstream(upstreamProxy.value);
      setSocks5(socksStatus.value);
      setUpd(update.value);
      setErrors(Object.fromEntries(
        [config, upstreamProxy, socksStatus]
          .filter(part => part.error)
          .map(part => [part.label, part.error]),
      ));
    });
  }, []);
  useRefresh(load);

  const editUpstream = async () => {
    const current = upstream?.upstream_proxy || '';
    const next = await ask('Upstream proxy URL, empty to disable', hidePassword(current), url =>
      sendJson('/admin/upstream-proxy', 'POST', { upstream_proxy: keepPassword(url, current) || null }));
    if (next != null) await load();
  };

  const allowPrivateTargets = async (allow) => {
    await sendJson('/admin/config/reload', 'POST', { allow_private_admin_egress: allow }).catch(notifyError);
    await load();
  };

  const isLatest = upd?.checked && !upd.error && upd.latest?.replace(/^v/, '') === upd.current;
  const value = (v) => v === undefined || v === null || v === '' ? '—' : String(v);
  const exposedBind = cfg?.bind_host && !['127.0.0.1', 'localhost', '::1'].includes(cfg.bind_host);
  const clientProxy = cfg && window.location?.hostname
    ? `${window.location.hostname}:${window.location.port || (window.location.protocol === 'https:' ? '443' : '80')}`
    : (cfg ? `127.0.0.1:${cfg.port || 8080}` : '—');

  return (
    <SurfaceShell title="Settings" sub="proxy runtime configuration">
      <div className="settings-grid">
        {Object.keys(errors).length > 0 && (
          <div className="warn-strip" style={{ gridColumn: '1 / -1' }}>
            Settings API degraded. {Object.entries(errors).map(([name, err]) => `${name}: ${err}`).join('; ')}
          </div>
        )}
        {exposedBind && (
          <div className="warn-strip" style={{ gridColumn: '1 / -1' }}>
            Admin UI and proxy are reachable outside localhost because bind host is {cfg.bind_host}. Use this only on trusted networks.
          </div>
        )}
        {socks5 && !socks5.enabled && socks5.port && (
          <div className="warn-strip" style={{ gridColumn: '1 / -1' }}>
            SOCKS5 is configured on port {socks5.port} but failed to bind at startup — the port may already be in use. Set <code>OPROXY_SOCKS5_PORT</code> to a free port and restart.
          </div>
        )}
        {upd?.update_available && (
          <div className="warn-strip" style={{ gridColumn: '1 / -1' }}>
            Update available: <b>{upd.latest}</b> (you’re on {upd.current}).{' '}
            {upd.release_url && <a href={upd.release_url} target="_blank" rel="noopener">View release notes</a>}
            {' '}— pull the latest Docker image or release binary to upgrade.
          </div>
        )}
        <div className="insp-card" style={{ margin: 0, gridColumn: '1 / -1' }}>
          <div className="head"><h3>About</h3></div>
          <div className="body">
            <div className="kv" style={{ gridTemplateColumns: '160px 1fr' }}>
              <div className="k">Version</div>
              <div className="v">
                {value(upd?.current)}
                {upd?.update_available && <span className="badge" style={{ marginLeft: 8, color: 'var(--warn, #b26a00)' }}>update available → {upd.latest}</span>}
                {isLatest && <span style={{ marginLeft: 8, color: 'var(--text-faint)' }}>up to date</span>}
              </div>
              <div className="k">Updates</div>
              <div className="v">
                {upd && upd.enabled === false
                  ? 'Checks disabled (OPROXY_UPDATE_CHECK)'
                  : !upd || !upd.checked
                    ? 'Checking…'
                    : upd.error
                      ? `Last check failed (${upd.error})`
                      : upd.update_available
                        ? <a href={upd.release_url || '#'} target="_blank" rel="noopener">{upd.latest} available</a>
                        : isLatest ? 'Running the latest release' : `Newer than the latest release, ${upd.latest}`}
              </div>
            </div>
          </div>
        </div>
        <div className="insp-card" style={{ margin: 0 }}>
          <div className="head"><h3>Listener</h3></div>
          <div className="body">
            <div className="kv" style={{ gridTemplateColumns: '140px 1fr' }}>
              <div className="k">HTTP port</div><div className="v">{value(cfg?.port)}</div>
              <div className="k">HTTPS port</div><div className="v">{cfg ? cfg.https_port || 'Off' : '—'}</div>
              <div className="k">HTTP/3 port</div><div className="v">{cfg ? cfg.http3_port || 'Off' : '—'}</div>
              <div className="k">Bind host</div><div className="v">{value(cfg?.bind_host)}</div>
              <div className="k">Client proxy</div><div className="v">{clientProxy}</div>
              <div className="k">SOCKS5</div><div className="v">{socks5 ? (socks5.enabled ? `Enabled on ${socks5.port} · ${socks5.mode || 'tunnel-only'}` : `Disabled · ${socks5.mode || 'tunnel-only'} when enabled`) : '—'}</div>
              <div className="k">Max body bytes</div><div className="v">{cfg?.max_body_bytes?.toLocaleString?.() || value(cfg?.max_body_bytes)}</div>
              <div className="k">Body retention</div><div className="v">{cfg?.max_retained_body_bytes?.toLocaleString?.() || value(cfg?.max_retained_body_bytes)}</div>
              <div className="k">Time limit</div><div className="v">{cfg?.timeout_secs ? `${cfg.timeout_secs}s for Compose and replays` : '—'}</div>
            </div>
          </div>
        </div>

        <div className="insp-card" style={{ margin: 0 }}>
          <div className="head"><h3>MITM / TLS</h3></div>
          <div className="body">
            <div className="kv" style={{ gridTemplateColumns: '160px 1fr' }}>
              <div className="k">MITM enabled</div><div className="v">{cfg ? (cfg.mitm_enabled ? 'Enabled' : 'Disabled') : '—'}</div>
              <div className="k">Root CA</div><div className="v"><a href="/admin/ca">/admin/ca</a></div>
              <div className="k">Inspect WS frames</div><div className="v">{cfg ? (cfg.inspect_ws_frames ? 'On' : 'Off') : '—'}</div>
            </div>
          </div>
        </div>

        <div className="insp-card" style={{ margin: 0 }}>
          <div className="head"><h3>Session log</h3></div>
          <div className="body">
            <div className="kv" style={{ gridTemplateColumns: '160px 1fr' }}>
              <div className="k">Max sessions</div><div className="v">{cfg?.max_sessions?.toLocaleString?.() || value(cfg?.max_sessions)}</div>
              <div className="k">Storage path</div><div className="v" style={{ fontFamily: 'var(--font-mono)' }}>{value(cfg?.storage_path)}</div>
              <div className="k">Uptime</div><div className="v">{cfg?.uptime_secs ? `${cfg.uptime_secs}s` : '—'}</div>
              <div className="k">SSE stream</div><div className="v"><code>/api/sessions/stream</code></div>
            </div>
          </div>
        </div>

        <div className="insp-card" style={{ margin: 0 }}>
          <div className="head"><h3>Upstream proxy</h3><div className="right"><button className="btn sm" onClick={editUpstream}>Edit</button></div></div>
          <div className="body">
            <div className="kv" style={{ gridTemplateColumns: '140px 1fr' }}>
              <div className="k">Use upstream</div><div className="v">{upstream?.upstream_proxy ? 'Enabled' : 'Disabled'}</div>
              <div className="k">URL</div><div className="v">{value(hidePassword(upstream?.upstream_proxy))}</div>
            </div>
          </div>
        </div>

        <div className="insp-card" style={{ margin: 0 }}>
          <div className="head"><h3>Private addresses</h3>
            {cfg?.allow_remote_admin && (
              <div className="right"><Toggle label="Allow private addresses" on={cfg.allow_private_admin_egress} onChange={allowPrivateTargets} /></div>
            )}
          </div>
          <div className="body">
            {!cfg ? '—' : cfg.allow_remote_admin
              ? 'Lets Compose, replays and webhooks reach localhost and your private network. Everyone who can sign in here can then reach those addresses through oproxy.'
              : 'Compose, replays and webhooks may reach localhost and your private network, because only this machine can open this page.'}
          </div>
        </div>

        <div className="insp-card" style={{ margin: 0, gridColumn: '1 / -1' }}>
          <div className="head"><h3>Logging</h3></div>
          <div className="body">
            <div className="kv" style={{ gridTemplateColumns: '140px 1fr' }}>
              <div className="k">Runtime source</div><div className="v">environment / process configuration</div>
              <div className="k">Editable here</div><div className="v">No</div>
            </div>
          </div>
        </div>
      </div>
    </SurfaceShell>
  );
}

// ─── Keyboard shortcuts modal ──────────────────────────────────────────
function ShortcutsModal({ onClose }) {
  const groups = [
    { title: 'Navigation', items: [
      ['↑ / ↓',         'Move between sessions'],
      ['Enter',         'Open in detail panel'],
      ['Esc',           'Close panel / clear selection'],
      ['⌘ / Ctrl + 1…9','Jump to rail surface'],
    ]},
    { title: 'Search & filter', items: [
      ['⌘ / Ctrl + F',  'Focus search'],
      ['⌘ / Ctrl + K',  'Focus search'],
      ['⌘ / Ctrl + /',  'Toggle regex search'],
    ]},
    { title: 'Actions', items: [
      ['Space',         'Pause / resume live refresh'],
    ]},
    { title: 'Compose', items: [
      ['⌘ / Ctrl + Enter', 'Send request'],
    ]},
    { title: 'View', items: [
      ['⌘ / Ctrl + D',  'Toggle theme'],
      ['⌘ / Ctrl + B',  'Open the Root CA page'],
      ['⌘ / Ctrl + J',  'Open or close the assistant'],
      ['?',             'Open this dialog'],
    ]},
  ];
  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div className="modal" onClick={e => e.stopPropagation()}>
        <div className="modal-head">
          <h3>Keyboard shortcuts</h3>
          <button className="icon-btn" onClick={onClose} aria-label="Close keyboard shortcuts"><Icon name="x" size={14} /></button>
        </div>
        <div className="modal-body">
          {groups.map(g => (
            <div key={g.title} className="sc-group">
              <h4>{g.title}</h4>
              {g.items.map(([k, label]) => (
                <div key={k} className="sc-row">
                  <span className="sc-label">{label}</span>
                  <span className="sc-keys">
                    {k.split(' + ').map((part, i) => (
                      <React.Fragment key={i}>
                        {i > 0 && <span className="sc-plus">+</span>}
                        <kbd>{part}</kbd>
                      </React.Fragment>
                    ))}
                  </span>
                </div>
              ))}
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}

// ─── Connections (HTTP/2·3 multiplexing view) ──────────────────────────
const protoBucketC = (p) => p === 'HTTP/2' ? 'h2' : p === 'HTTP/3' ? 'h3' : (p === 'HTTP/1.1' || p === 'HTTP/1.0') ? 'h1' : 'other';
const fmtClock = (iso) => { try { return new Date(iso).toTimeString().slice(0, 8); } catch { return '—'; } };

function ConnectionsSurface() {
  const [connections, setConnections] = React.useState([]);
  const [open, setOpen] = React.useState(() => new Set());
  const [loaded, setLoaded] = React.useState(false);
  const load = React.useCallback(async () => {
    const data = await fetchJson('/api/connections', {});
    setConnections((data && data.connections) || []);
    setLoaded(true);
  }, []);
  React.useEffect(() => {
    load();
    const t = setInterval(load, 4000); // live-ish refresh
    return () => clearInterval(t);
  }, [load]);
  const toggle = (id) => setOpen(p => { const n = new Set(p); n.has(id) ? n.delete(id) : n.add(id); return n; });

  return (
    <SurfaceShell title="Connections"
                  sub="downstream connections grouped by identity · HTTP/2 and HTTP/3 streams multiplexed on one connection"
                  actions={<button className="btn" onClick={load}>↻ Refresh</button>}>
      {loaded && connections.length === 0 && (
        <div className="empty">No connections recorded yet. Proxy some traffic to populate this view.</div>
      )}
      <div className="conn-list">
        {connections.map(c => {
          const isOpen = open.has(c.connection_id);
          const multiplexed = c.stream_count > 1 && (c.downstream_protocol === 'HTTP/2' || c.downstream_protocol === 'HTTP/3');
          return (
            <div key={c.connection_id} className="conn-card">
              <div className="conn-head" onClick={() => toggle(c.connection_id)}>
                <span className="conn-twig">{isOpen ? '▾' : '▸'}</span>
                <span className="proto-badge" data-proto={protoBucketC(c.downstream_protocol)} title={c.downstream_protocol || 'unknown'}>
                  {protoShort(c.downstream_protocol)}
                </span>
                <span className="conn-host" title={c.hosts.join(', ')}>{c.hosts[0] || '(unknown host)'}{c.hosts.length > 1 && <span className="dim"> +{c.hosts.length - 1}</span>}</span>
                {multiplexed && <span className="conn-mux" title="Multiplexed streams">⇄ {c.stream_count} streams</span>}
                {c.max_concurrency > 1 && <span className="conn-peak" title="Peak streams in flight at once">peak {c.max_concurrency}</span>}
                <span className="conn-meta">{c.exchange_count} exchange{c.exchange_count === 1 ? '' : 's'}</span>
                <span className="conn-meta dim">{fmtClock(c.first_seen)}–{fmtClock(c.last_seen)}</span>
                <span className="conn-id dim" title={c.connection_id}>{c.connection_id.slice(0, 8)}</span>
              </div>
              {isOpen && (
                <div className="conn-streams">
                  {c.streams.map(s => {
                    const span = Math.max(1, c.span_ms || 1);
                    const left = Math.max(0, Math.min(100, (s.start_offset_ms / span) * 100));
                    const width = Math.max(1.5, Math.min(100 - left, ((s.duration_ms || 0) / span) * 100));
                    return (
                      <div key={s.id} className="conn-stream">
                        <span className="conn-stream-id">#{s.stream_id ?? '–'}</span>
                        <span className="cell-method" data-m={s.method}>{s.method}</span>
                        <span className="conn-stream-path" title={s.host + window.redactText(s.path)}>{window.redactText(s.path)}</span>
                        <span className="conn-track" title={`+${s.start_offset_ms} ms · ${s.duration_ms} ms`}>
                          <span className={'conn-bar' + (s.status >= 400 ? ' err' : '')} style={{ left: left + '%', width: width + '%' }} />
                        </span>
                        <span className="cell-status" data-c={s.status ? String(s.status)[0] : '-'}>{s.status || '···'}</span>
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          );
        })}
      </div>
    </SurfaceShell>
  );
}

// ─── Protocol dashboard (live aggregates) ──────────────────────────────
const fmtBytesD = (n) => {
  if (n == null) return '—';
  if (n < 1024) return n + ' B';
  if (n < 1048576) return (n / 1024).toFixed(1) + ' KB';
  if (n < 1073741824) return (n / 1048576).toFixed(1) + ' MB';
  return (n / 1073741824).toFixed(2) + ' GB';
};
function StatCard({ label, value, sub }) {
  return (
    <div className="stat-card">
      <div className="stat-label">{label}</div>
      <div className="stat-value">{value}</div>
      {sub && <div className="stat-sub">{sub}</div>}
    </div>
  );
}
function DistBars({ title, rows, tone }) {
  const total = rows.reduce((a, r) => a + r.count, 0);
  return (
    <div className="dist">
      <div className="dist-title">{title}</div>
      {rows.length === 0 && <div className="mute" style={{ fontSize: 12 }}>(none)</div>}
      {rows.map(r => (
        <div key={r.label} className="dist-row">
          <span className="dist-key" title={r.label}>{r.label}</span>
          <span className="dist-track"><span className={'dist-bar ' + (tone ? tone(r.label) : '')} style={{ width: (total ? (r.count / total) * 100 : 0) + '%' }} /></span>
          <span className="dist-count">{r.count}</span>
        </div>
      ))}
    </div>
  );
}
function ProtocolDashboard() {
  const [m, setM] = React.useState(null);
  const load = React.useCallback(async () => {
    setM(await fetchJson('/api/metrics/protocol', {}));
  }, []);
  React.useEffect(() => {
    load();
    const t = setInterval(load, 3000);
    return () => clearInterval(t);
  }, [load]);
  const statusTone = (k) => k === '2xx' ? 'ok' : k === '3xx' ? 'redir' : k === '4xx' ? 'err' : k === '5xx' ? 'bad' : '';
  const protoTone = (k) => k === 'HTTP/2' ? 'h2' : k === 'HTTP/3' ? 'h3' : k === 'SOCKS5' ? 'socks' : 'h1';
  const appTone = (k) => k === 'WebSocket' ? 'ws' : k === 'gRPC' ? 'grpc' : k === 'Tunnel' ? 'socks' : 'h1';
  return (
    <SurfaceShell title="Protocol Dashboard"
                  sub="live aggregates across recorded sessions · refreshes every 3s"
                  actions={<button className="btn" onClick={load}>↻ Refresh</button>}>
      {!m ? <div className="empty">Loading metrics…</div> : (
        <div className="dash">
          <div className="stat-grid">
            <StatCard label="Exchanges" value={m.total_exchanges} />
            <StatCard label="Connections" value={m.connections} />
            <StatCard label="WebSockets" value={m.websockets} />
            <StatCard label="gRPC calls" value={m.grpc_calls} />
            <StatCard label="Latency p50 / p95" value={`${m.latency_p50_ms} / ${m.latency_p95_ms} ms`} sub={`max ${m.latency_max_ms} ms`} />
            <StatCard label="Traffic" value={fmtBytesD(m.total_bytes)} />
          </div>
          <div className="dash-cols">
            <DistBars title="Upstream protocol" rows={m.protocol_mix} tone={protoTone} />
            <DistBars title="Downstream protocol" rows={m.downstream_mix} tone={protoTone} />
            <DistBars title="Application" rows={m.application_mix || []} tone={appTone} />
            <DistBars title="Capture source" rows={m.source_mix || []} />
            <DistBars title="Status classes" rows={m.status_classes} tone={statusTone} />
            {m.grpc_status.length > 0 && <DistBars title="gRPC status" rows={m.grpc_status.map(({ label, count }) => ({ label: window.grpcStatusName(label), count }))} />}
          </div>
        </div>
      )}
    </SurfaceShell>
  );
}

window.MockSurface = MockSurface;
window.LuaSurface = LuaSurface;
window.WebhooksSurface = WebhooksSurface;
window.DnsSurface = DnsSurface;
window.CaptureFilterSurface = CaptureFilterSurface;
window.SettingsSurface = SettingsSurface;
window.ConnectionsSurface = ConnectionsSurface;
window.ProtocolDashboard = ProtocolDashboard;
window.ShortcutsModal = ShortcutsModal;
