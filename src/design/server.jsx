import React from 'react';
/* Talking to oproxy: requests, what to say when they fail, and lists of rules that
   stay current while other tabs and scripts change them too. */

// ─── Messages ──────────────────────────────────────────────────────────
let hideMessage = () => {};

/** Shows a short message. There is one at a time, and a click puts it away. */
function showMessage(text, isError) {
  hideMessage();
  const el = document.createElement('button');
  el.className = 'ui-toast' + (isError ? ' error' : '');
  el.setAttribute('role', isError ? 'alert' : 'status');
  el.textContent = text;
  // Long ones take longer to read.
  const timer = setTimeout(() => hideMessage(), Math.max(4500, text.length * 70));
  hideMessage = () => { clearTimeout(timer); el.remove(); hideMessage = () => {}; };
  el.addEventListener('click', () => hideMessage());
  document.body.appendChild(el);
}

const notifyError = problem => showMessage(String(problem?.message || problem || 'That did not work'), true);
const notifyOk = text => showMessage(text, false);

// ─── Requests ──────────────────────────────────────────────────────────
/** Returns a function that shows what `load` answers, unless a later call already did. */
function inOrder(load, show) {
  let started = 0;
  let shown = 0;
  return async () => {
    const call = started += 1;
    const answer = await load();
    if (call < shown) return;
    shown = call;
    show(answer);
  };
}

/** Signs in, then comes back to this page. */
function redirectToLogin() {
  const next = encodeURIComponent(window.location.pathname + window.location.search + window.location.hash);
  window.location.href = `/login?next=${next}`;
}

/** Why oproxy did not answer the last requests for these addresses. */
const unanswered = new Map();
const unansweredListeners = new Set();
let unansweredReason = null;

/** Counts the pages that were opened, to tell late answers to an earlier one. */
let openedPages = 0;

function noteAnswer(url, error) {
  if (error) unanswered.set(url, error);
  else unanswered.delete(url);
  unansweredReason = [...unanswered.values()][0] || null;
  unansweredListeners.forEach(notify => notify());
}

const useUnanswered = () => React.useSyncExternalStore(
  notify => { unansweredListeners.add(notify); return () => unansweredListeners.delete(notify); },
  () => unansweredReason,
);

/** An earlier page may have left a failure or a message behind. */
function startPage() {
  openedPages += 1;
  hideMessage();
  [...unanswered.keys()].forEach(url => noteAnswer(url));
}

/** Most endpoints answer `{"error": "…"}`, some plain text, and some nothing. */
async function errorText(res) {
  const text = await res.text().catch(() => '');
  const unexplained = res.status === 404 ? 'This no longer exists' : `oproxy answered HTTP ${res.status}`;
  try { return JSON.parse(text).error || unexplained; } catch { return text || unexplained; }
}

/** `fetch`, which only says "Failed to fetch" when nothing answers. */
async function callApi(url, options) {
  // Without `no-store` the browser may show a list as it was before a change.
  const res = await fetch(url, { cache: 'no-store', ...options })
    .catch(() => { throw new Error('No connection to oproxy'); });
  if (res.status === 401) redirectToLogin();
  return res;
}

async function fetchJson(url, fallback) {
  const page = openedPages;
  try {
    const res = await callApi(url);
    if (res.status === 401) return fallback;
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const data = await res.json();
    noteAnswer(url);
    return data;
  } catch (error) {
    if (page === openedPages) noteAnswer(url, error.message);
    return fallback;
  }
}

/** Throws an error for people to read, with the `status`, unless oproxy did what was asked. */
async function checked(res) {
  if (!res.ok && res.status !== 401) {
    throw Object.assign(new Error(await errorText(res)), { status: res.status });
  }
  hideMessage();
  return res;
}

const sendJson = async (url, method, body) => checked(await callApi(url, {
  method,
  headers: { 'Content-Type': 'application/json' },
  body: body == null ? undefined : JSON.stringify(body),
}));

const sendFile = async (url, file) => (await checked(await callApi(url, { method: 'POST', body: file }))).json();

// ─── Staying current ───────────────────────────────────────────────────
/** Calls `refresh` soon after sessions change. Returns what ends that. */
function onSessionChanges(refresh) {
  let es, refreshTimer, reconnectTimer;
  const refreshSoon = () => {
    refreshTimer ??= setTimeout(() => { refreshTimer = null; refresh(); }, 120);
  };
  const connect = () => {
    es = new EventSource('/api/sessions/stream');
    // Something may have changed between the first load and the stream opening.
    es.onopen = refreshSoon;
    es.onmessage = refreshSoon;
    es.onerror = () => { es.close(); clearTimeout(reconnectTimer); reconnectTimer = setTimeout(connect, 3000); };
  };
  connect();
  return () => { clearTimeout(refreshTimer); clearTimeout(reconnectTimer); es.close(); };
}

const REFRESH_MS = 3000;

/** Calls `load` now, every few seconds, and when someone comes back to the page. */
function useRefresh(load) {
  React.useEffect(() => {
    load();
    const refresh = () => { if (!document.hidden) load(); };
    const timer = setInterval(refresh, REFRESH_MS);
    document.addEventListener('visibilitychange', refresh);
    return () => { clearInterval(timer); document.removeEventListener('visibilitychange', refresh); };
  }, [load]);
}

/** What `url` holds, and a function that loads it again. Without an answer, the last one stays. */
function useServer(url, initial) {
  const [value, setValue] = React.useState(initial);
  const load = React.useMemo(
    () => inOrder(() => fetchJson(url, null), next => { if (next) setValue(next); }),
    [url],
  );
  useRefresh(load);
  return [value, load];
}

const readNow = async url => (await sendJson(url, 'GET')).json();

/** A rule without what oproxy counts in it. */
const settingsOf = ({ call_count, last_delivery, ...settings }) => JSON.stringify(settings);

/**
 * Whether to save over what is there `now`, when it was `before`, or null if it
 * did not exist. Asks if someone else changed it meanwhile.
 */
const mayReplace = async (before, now) => settingsOf(now) === settingsOf(before)
  || window.confirmAction('This was changed elsewhere since you opened it. Replace that with your version?', 'Replace', 'danger');

let lastChange = Promise.resolve();

/**
 * The rules at `url`, and how to change them. Other tabs may have changed a rule
 * since this one showed it, so every change starts from what oproxy has by then.
 */
function useRules(url) {
  const [rules, reload] = useServer(url, []);
  return React.useMemo(() => {
    const at = id => `${url}/${encodeURIComponent(id)}`;
    const current = async id => (await readNow(url)).find(rule => rule.id === id);
    /** Tells what went wrong, and shows what oproxy has afterwards. */
    const attempt = async action => {
      try { await action(); return true; } catch (error) { notifyError(error); return false; } finally { await reload(); }
    };
    return {
      rules,
      reload,
      /** Changes only these `parts` of a rule. One after another, as each starts from the last. */
      change: (id, parts) => lastChange = lastChange.then(() => attempt(async () => {
        const rule = await current(id);
        if (!rule) throw new Error('This was deleted elsewhere');
        await sendJson(at(id), 'PUT', { ...rule, ...parts });
      })),
      /** Saves what a dialog holds. `opened` is the rule it was opened for, if any. Returns whether it is saved. */
      save: async (opened, parts) => {
        const rule = opened?.id && await current(opened.id);
        if (rule && !await mayReplace(opened, rule)) return false;
        if (opened?.id && !rule && !await window.confirmAction('This was deleted elsewhere since you opened it. Add it again?', 'Add')) return false;
        if (rule) await sendJson(at(rule.id), 'PUT', { ...rule, ...parts });
        else await sendJson(url, 'POST', { enabled: true, ...parts, id: '' });
        await reload();
        return true;
      },
      remove: async (id, question) => {
        if (!await window.confirmAction(question, 'Delete', 'danger')) return false;
        return attempt(() => sendJson(at(id), 'DELETE').catch(error => { if (error.status !== 404) throw error; }));
      },
    };
  }, [url, rules, reload]);
}

Object.assign(window, {
  notifyError, notifyOk, inOrder, startPage, useUnanswered, redirectToLogin, callApi, fetchJson, sendJson, sendFile, checked,
  onSessionChanges, useRefresh, useServer, useRules, readNow, mayReplace,
});
