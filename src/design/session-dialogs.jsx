import React from 'react';
/* Dialogs that work on whole sessions: saved files and side-by-side comparison. */

const { Modal, confirmAction, sendJson, callApi, notifyError, fmtBytes, fmtMs, fmtTime, statusBucket } = window;

const plural = (count, noun) => `${count} ${noun}${count === 1 ? '' : 's'}`;

function defaultName(date = new Date()) {
  const pad = (n) => String(n).padStart(2, '0');
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}.${pad(date.getMinutes())}`;
}

/** Characters some file system rejects become dashes. */
const fileName = (name) => name.trim().replace(/[^\p{L}\p{N} ._-]+/gu, '-').replace(/^[.\s]+|[.\s]+$/g, '');

function SavedSessionsDialog({ count, onLoaded, onClose }) {
  const [files, setFiles] = React.useState(null);
  const [name, setName] = React.useState(() => defaultName());
  const [busy, setBusy] = React.useState(false);

  const refresh = React.useCallback(async () => {
    const res = await callApi('/admin/sessions/saved');
    if (!res.ok) throw new Error(await res.text());
    setFiles(await res.json());
  }, []);

  const run = async (action) => {
    setBusy(true);
    try { await action(); } catch (e) { notifyError(e); } finally { setBusy(false); }
  };

  React.useEffect(() => { run(refresh); }, [refresh]);

  const save = (event) => {
    event.preventDefault();
    const target = fileName(name);
    if (!target) return;
    run(async () => {
      const exists = files?.some(f => f.name.toLowerCase() === target.toLowerCase());
      if (exists && !await confirmAction(`Replace the saved file “${target}”?`, 'Replace', 'danger')) return;
      await sendJson('/admin/sessions/save', 'POST', { path: `sessions/${target}.json` });
      await refresh();
    });
  };

  const load = (file) => run(async () => {
    if (count > 0 && !await confirmAction(
      `Load “${file.name}”? It replaces the ${plural(count, 'session')} you have now.`, 'Load',
    )) return;
    await sendJson('/admin/sessions/load', 'POST', { path: `sessions/${file.name}.json` });
    await onLoaded(file.name);
  });

  const remove = (file) => run(async () => {
    if (!await confirmAction(`Delete the saved file “${file.name}”? This cannot be undone.`, 'Delete', 'danger')) return;
    await sendJson(`/admin/sessions/saved/${encodeURIComponent(file.name)}`, 'DELETE');
    await refresh();
  });

  return (
    <Modal title="Saved sessions" onClose={onClose}>
      <form className="saved-new" onSubmit={save}>
        <input className="cmp-input" aria-label="Name for the saved file" value={name} onChange={e => setName(e.target.value)} autoFocus />
        <button className="btn primary" disabled={busy || count === 0 || !fileName(name)}>
          Save {plural(count, 'session')}
        </button>
      </form>
      <p className="dialog-note">
        Files stay on the machine running oproxy and hold everything that oproxy has, including passwords and tokens.
        To share sessions, export a redacted HAR instead.
      </p>
      {files?.length === 0 && <p className="dialog-note">Nothing saved yet.</p>}
      <ul className="saved-list">
        {files?.map(file => (
          <li key={file.name}>
            <span className="name" title={file.name}>{file.name}</span>
            <span className="meta">{fmtBytes(file.size_bytes)} · {new Date(file.saved_at).toLocaleString()}</span>
            <button className="btn sm" disabled={busy} aria-label={`Load ${file.name}`} onClick={() => load(file)}>Load</button>
            <button className="btn sm ghost" disabled={busy} aria-label={`Delete ${file.name}`} onClick={() => remove(file)}>Delete</button>
          </li>
        ))}
      </ul>
    </Modal>
  );
}

// ── Comparison ─────────────────────────────────────────────────────────────

/** Rendering more lines than this makes the page slow. */
const MAX_LINES = 2000;

function DiffLines({ diff }) {
  const lines = diff.hunks.flatMap((hunk, i) => [...(i ? ['⋯'] : []), ...hunk.replace(/\n$/, '').split('\n')]);
  return (
    <pre className="diff-lines">
      {lines.slice(0, MAX_LINES).map((line, i) => (
        <span key={i} className={{ '+': 'added', '-': 'removed' }[line[0]]}>{line || ' '}{'\n'}</span>
      ))}
      {lines.length > MAX_LINES && `${lines.length - MAX_LINES} more lines not shown`}
    </pre>
  );
}

function headerDiff({ headers_added, headers_removed, headers_changed }) {
  const lines = [
    ...headers_removed.map(header => `-${header}`),
    ...headers_added.map(header => `+${header}`),
    ...headers_changed.flatMap(({ name, old_value, new_value }) => (
      old_value === new_value
        ? [` ${name}: ${new_value} (differs, hidden)`]
        : [`-${name}: ${old_value}`, `+${name}: ${new_value}`]
    )),
  ];
  return lines.length > 0 ? { hunks: [lines.join('\n')] } : null;
}

function DiffSection({ title, parts }) {
  const changed = parts.filter(([, diff]) => diff);
  return (
    <section className="diff-section">
      <h4>{title}</h4>
      {changed.length === 0 && <p className="dialog-note">No differences.</p>}
      {changed.map(([label, diff]) => (
        <div key={label}>
          <h5>{label}</h5>
          <DiffLines diff={diff} />
        </div>
      ))}
    </section>
  );
}

const line = (a, b) => (a === b ? null : { hunks: [`-${a}\n+${b}`] });
const signed = (n, format) => (n === 0 ? 'same' : `${n > 0 ? '+' : '−'}${format(Math.abs(n))}`);

function CompareDialog({ sessions, onClose }) {
  // Oldest first, so the result reads as what changed since.
  const [a, b] = [...sessions].sort((x, y) => new Date(x.ts) - new Date(y.ts));
  const [raw, setRaw] = React.useState(false);
  const [diff, setDiff] = React.useState(null);
  const [error, setError] = React.useState(null);

  React.useEffect(() => {
    let current = true;
    const params = new URLSearchParams({ a: a.id, b: b.id, raw: String(raw) });
    callApi(`/api/sessions/diff?${params}`)
      .then(async res => {
        if (!res.ok) throw new Error(await res.text());
        return res.json();
      })
      .then(result => current && setDiff(result))
      .catch(e => current && setError(e.message));
    return () => { current = false; };
  }, [a.id, b.id, raw]);

  const showRaw = async () => {
    if (await confirmAction('Show unredacted data from both sessions?', 'Show raw')) setRaw(true);
  };

  const { request_diff: request, response_diff: response, timing_delta: timing } = diff || {};
  return (
    <Modal title="Compare sessions" onClose={onClose} width={900}>
      <ol className="diff-sides">
        {[a, b].map((s, i) => (
          <li key={s.id}>
            <b className={i ? 'added' : 'removed'}>{i ? '+' : '−'}</b>
            <span className="cell-method" data-m={s.method}>{s.method}</span>
            <span className="cell-status" data-c={statusBucket(s.status)}>{s.status || '—'}</span>
            <span className="name" title={`${s.host}${s.shownPath}`}>{s.host}{s.shownPath}</span>
            <span className="meta">{fmtTime(s.ts)}</span>
          </li>
        ))}
      </ol>
      <div className="diff-bar">
        {timing && (
          <span className="meta">
            Time {signed(timing.latency_delta_ms, fmtMs)} · response size {signed(timing.size_delta_bytes, fmtBytes)}
          </span>
        )}
        <div className="segctl">
          <button className={raw ? '' : 'on'} aria-pressed={!raw} onClick={() => setRaw(false)}>Redacted</button>
          <button className={raw ? 'on' : ''} aria-pressed={raw} onClick={showRaw}>Raw</button>
        </div>
      </div>
      {error && <p role="alert">Could not compare these sessions: {error}</p>}
      {!diff && !error && <p className="dialog-note">Comparing…</p>}
      {diff && (
        <>
          <DiffSection title="Request" parts={[
            ['Method', line(a.method, b.method)],
            ['URL', request.uri_diff],
            ['Headers', headerDiff(request)],
            ['Body', request.body_diff],
          ]} />
          {response ? (
            <DiffSection title="Response" parts={[
              ['Status', response.status_changed && line(...response.status_changed)],
              ['Headers', headerDiff(response)],
              ['Body', response.body_diff],
            ]} />
          ) : (
            <section className="diff-section">
              <h4>Response</h4>
              <p className="dialog-note">At least one of these sessions has no response to compare.</p>
            </section>
          )}
        </>
      )}
    </Modal>
  );
}

Object.assign(window, { SavedSessionsDialog, CompareDialog });
