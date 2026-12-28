import React from 'react';
const { Icon, plural, statusTone, fmtBytes, fmtMs, statusBucket, REDACTED, redactText, redactBodyText, redactJsonValue, headerEntries, headerValues, copyText } = window;
/* Detail panel — tabs: Overview, Headers, Request, Response, Timing, Inspector, Cookies */

const STATUS_TEXT = {
  0: 'Pending',
  101: 'Switching Protocols',
  200: 'OK',
  201: 'Created',
  204: 'No Content',
  206: 'Partial Content',
  301: 'Moved Permanently',
  302: 'Found',
  304: 'Not Modified',
  400: 'Bad Request',
  401: 'Unauthorized',
  403: 'Forbidden',
  404: 'Not Found',
  408: 'Timeout',
  405: 'Method Not Allowed',
  409: 'Conflict',
  410: 'Gone',
  413: 'Payload Too Large',
  422: 'Unprocessable Content',
  429: 'Too Many Requests',
  500: 'Internal Server Error',
  502: 'Bad Gateway',
  503: 'Service Unavailable',
  504: 'Gateway Timeout',
};

function syntaxJson(value, indent = 0) {
  // Recursive JSON tokenizer rendering colored spans.
  if (value === null) return <span className="null">null</span>;
  if (typeof value === 'boolean') return <span className="bool">{String(value)}</span>;
  if (typeof value === 'number') return <span className="num">{value}</span>;
  if (typeof value === 'string') return <span className="str">"{value}"</span>;
  if (Array.isArray(value)) {
    if (value.length === 0) return <span className="punct">[]</span>;
    return (
      <>
        <span className="punct">[</span>
        {value.map((v, i) => (
          <span key={i}>
            {'\n' + '  '.repeat(indent + 1)}
            {syntaxJson(v, indent + 1)}
            {i < value.length - 1 ? <span className="punct">,</span> : null}
          </span>
        ))}
        {'\n' + '  '.repeat(indent)}<span className="punct">]</span>
      </>
    );
  }
  if (typeof value === 'object') {
    const keys = Object.keys(value);
    if (keys.length === 0) return <span className="punct">{'{}'}</span>;
    return (
      <>
        <span className="punct">{'{'}</span>
        {keys.map((k, i) => (
          <span key={k}>
            {'\n' + '  '.repeat(indent + 1)}
            <span className="key">"{k}"</span>
            <span className="punct">: </span>
            {syntaxJson(value[k], indent + 1)}
            {i < keys.length - 1 ? <span className="punct">,</span> : null}
          </span>
        ))}
        {'\n' + '  '.repeat(indent)}<span className="punct">{'}'}</span>
      </>
    );
  }
  return <span>{String(value)}</span>;
}

function CodeBlock({ title, lang, content }) {
  const isObj = content && typeof content === 'object';
  const text = isObj ? JSON.stringify(content, null, 2) : (content || '');
  const lines = text.split('\n');
  const copy = () => copyText(text);
  const download = () => downloadText(text, `${title.toLowerCase().replace(/[^a-z0-9]+/g, '-') || 'body'}.txt`, lang || 'text/plain');
  return (
    <div className="code">
      <div className="code-head">
        <div className="crumbs">
          <span className="hi">{title}</span>
          <span className="mute">{lang}</span>
          <span className="mute">{plural(lines.length, 'line')} · {plural(text.length, 'char')}</span>
        </div>
        <div className="actions">
          <button className="copy-btn" onClick={copy} aria-label={`Copy ${title}`}><Icon name="copy" size={11} stroke={1.8} /> Copy</button>
          <button className="copy-btn" onClick={download} aria-label={`Download ${title}`}><Icon name="download" size={11} stroke={1.8} /></button>
        </div>
      </div>
      <div className="code-body">
        <div className="ln">
          {lines.map((_, i) => <div key={i}>{i + 1}</div>)}
        </div>
        <div className="src">
          {isObj ? syntaxJson(content) : text}
        </div>
      </div>
    </div>
  );
}

/** Saves base64 content as the bytes it stands for. */
function downloadBytes(base64, filename) {
  const bytes = Uint8Array.from(atob(base64), c => c.charCodeAt(0));
  const url = URL.createObjectURL(new Blob([bytes], { type: 'application/octet-stream' }));
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}
window.downloadBytes = downloadBytes;

function downloadText(text, filename, type = 'text/plain') {
  const blob = new Blob([text], { type });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}

function HeaderList({ obj }) {
  const entries = headerEntries(obj);
  if (entries.length === 0) return <div className="mute" style={{ fontSize: 11.5, padding: '6px 0' }}>(no headers)</div>;
  return (
    <div className="kv">
      {entries.map(([k, v], i) => (
        <React.Fragment key={i}>
          <div className="k">{k}</div>
          <div className="v">{v}</div>
        </React.Fragment>
      ))}
    </div>
  );
}

function titleCase(value) {
  return String(value || '')
    .replace(/_/g, ' ')
    .replace(/\b\w/g, c => c.toUpperCase());
}

function ruleKindLabel(kind) {
  const labels = {
    map_remote: 'Map Remote',
    map_local: 'Map Local',
    rewrite: 'Rewrite',
    mock: 'Mock',
    breakpoint: 'Breakpoint',
    lua: 'Lua',
    access_control: 'Access Control',
    dns_override: 'DNS Override',
  };
  return labels[kind] || titleCase(kind);
}

function ruleName(event) {
  return event?.rule_name || event?.rule_id || 'rule';
}

function shortCircuitLabel(reason) {
  const labels = {
    mock_response: 'Returned mock response',
    map_local_file: 'Served local file',
    map_local_error: 'Map Local returned an error',
    rewrite_redirect: 'Returned redirect',
    rewrite_block: 'Blocked request',
    access_denied: 'Denied by access rule',
    breakpoint_timeout: 'Breakpoint timed out',
    lua_abort: 'Stopped by Lua',
    middleware_stop: 'Stopped by middleware',
  };
  return labels[reason] || titleCase(reason);
}

function targetSelection(event) {
  const source = event?.source;
  const byRule = event?.rule_name || event?.rule_id;
  const labels = {
    original_host: ['globe', 'Using original destination'],
    map_remote: ['route', byRule ? `Routed by Map Remote "${ruleName(event)}"` : 'Routed by Map Remote'],
    dns_override: ['wifi', 'DNS override chose destination'],
    upstream_proxy: ['route', 'Using upstream proxy'],
    mitm_connect: ['shield', 'CONNECT tunnel destination chosen'],
  };
  const [icon, text] = labels[source] || ['route', 'Destination chosen'];
  return { icon, text, meta: event?.target || '' };
}

function ruleAppliedText(event, phase) {
  if (event?.rule_kind === 'breakpoint') {
    const action = event.summary || (phase === 'response' ? 'handled response' : 'handled request');
    return `Breakpoint ${action}`;
  }
  return `${ruleKindLabel(event.rule_kind)} "${ruleName(event)}" changed ${phase}`;
}

function formatFlowEvent(event) {
  switch (event?.type) {
    case 'request_received':
      return {
        icon: 'inbox',
        text: `Received ${event.method || 'request'}`,
        meta: event.path?.includes('://') ? event.path : [event.host, event.path].filter(Boolean).join(''),
      };
    case 'rule_matched':
      return {
        icon: 'shield',
        text: `${ruleKindLabel(event.rule_kind)} "${ruleName(event)}" matched`,
      };
    case 'rule_applied':
      return {
        icon: event.rule_kind === 'breakpoint' ? 'pauseRail' : 'rules',
        text: ruleAppliedText(event, 'request'),
        meta: event.rule_kind === 'breakpoint' ? '' : (event.summary || ''),
      };
    case 'target_selected':
      return targetSelection(event);
    case 'short_circuited':
      return {
        icon: 'shield',
        tone: 'warn',
        text: `${shortCircuitLabel(event.reason)}${event.rule_name ? ` via "${event.rule_name}"` : ''}`,
        meta: event.status ? `Returned ${event.status}` : '',
      };
    case 'forwarded':
      return {
        icon: 'send',
        text: 'Sent to upstream',
        meta: event.target || '',
      };
    case 'response_received':
      return {
        icon: 'inbox',
        text: event.status ? `Received upstream response ${event.status}` : 'Received upstream response',
        meta: event.ttfb_ms != null ? `${event.ttfb_ms} ms to first byte` : '',
      };
    case 'response_modified':
      return {
        icon: 'rules',
        text: ruleAppliedText(event, 'response'),
        meta: event.summary || '',
      };
    case 'completed':
      return {
        icon: 'checkCircle',
        text: event.status ? `Finished with ${event.status}` : 'Finished',
        meta: event.latency_ms != null ? `${event.latency_ms} ms total` : '',
      };
    case 'failed':
      return {
        icon: 'bolt',
        tone: 'bad',
        text: `${titleCase(event.stage)} failed`,
        meta: event.message || '',
      };
    default:
      return {
        icon: 'list',
        text: titleCase(event?.type || 'event'),
      };
  }
}

function RequestFlow({ flow, raw }) {
  const events = Array.isArray(flow) ? flow : [];
  return (
    <div className="section">
      <h4>Request Flow</h4>
      <div className="sec-body">
        {events.length === 0 ? (
          <span className="mute">No request flow recorded for this session.</span>
        ) : (
          <div className="request-flow">
            {events.map((event, i) => {
              const item = formatFlowEvent(event);
              return (
                <div className={'flow-row ' + (item.tone || '')} key={`${event.type || 'event'}_${i}`}>
                  <span className="flow-icon"><Icon name={item.icon} size={12} stroke={1.9} /></span>
                  <span className="flow-main">{item.text}</span>
                  {item.meta && <span className="flow-meta">{raw ? item.meta : redactText(String(item.meta))}</span>}
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}

const shownGrpcFailure = (s, raw) => (raw ? s.grpcFailure : redactText(s.grpcFailure));

function OverviewTab({ s, raw }) {
  const m = (label, value, tone, unit) => (
    <div className={'metric' + (tone ? ' ' + tone : '')}>
      <div className="label">{label}</div>
      <div className="value">{value}{unit && <span className="unit">{unit}</span>}</div>
    </div>
  );
  const tone = s.status >= 500 || s.grpcFailure ? 'bad' : s.status >= 400 ? 'warn' : s.status >= 200 ? 'ok' : '';
  const incomplete = s.paused || s.pending;
  return (
    <>
      <div className="overview-grid">
        {m('Status', s.paused ? 'PAUSED' : s.pending ? '···' : s.status, tone)}
        {m('Latency', incomplete ? '—' : (s.total < 1000 ? s.total : (s.total / 1000).toFixed(2)), '', s.total < 1000 ? ' ms' : ' s')}
        {m('TTFB', incomplete ? '—' : s.ttfb, '', ' ms')}
        {m('Request',  fmtBytes(s.reqSize), '')}
        {m('Response', fmtBytes(s.resSize), '')}
        {m('App', s.appProtocol || s.proto, '')}
        {m('Wire', s.wireProtocol || '—', '')}
      </div>

      <div className="section">
        <h4>General</h4>
        <div className="sec-body">
          <div className="kv" style={{ gridTemplateColumns: '140px 1fr' }}>
            <div className="k">Request URL</div><div className="v">{raw ? s.url : s.shownUrl}</div>
            <div className="k">Request Method</div><div className="v"><span className="cell-method" data-m={s.displayMethod || s.method}>{s.displayMethod || s.method}</span></div>
            <div className="k">Application</div><div className="v">{s.appProtocol || s.proto}</div>
            <div className="k">Wire Protocol</div><div className="v">{s.wireProtocol || '—'}</div>
            <div className="k">Capture Source</div><div className="v">{s.sourceLabel || 'Proxy'}</div>
            <div className="k">Status Code</div><div className="v"><span className="cell-status" data-c={statusTone(s)}>{s.status || '—'}</span> {STATUS_TEXT[s.status]}</div>
            {s.grpcFailure && <><div className="k">gRPC Result</div><div className="v grpc-failed">{shownGrpcFailure(s, raw)}</div></>}
            {s.encoding && <><div className="k">Compression</div><div className="v">{s.encoding}, {fmtBytes(s.encodedSize)} for {fmtBytes(s.resSize)}</div></>}
            {s.remote && <><div className="k">Client Address</div><div className="v">{s.remote}</div></>}
            <div className="k">Started</div><div className="v">{new Date(s.ts).toISOString()}</div>
            {s.note && <><div className="k">Note</div><div className="v" style={{ color: 'var(--c-paused)' }}>{s.note}</div></>}
            {s.rewriteApplied && <><div className="k">Rewrite</div><div className="v" style={{ color: 'var(--c-4xx)' }}>{s.rewriteApplied}</div></>}
          </div>
        </div>
      </div>

      <RequestFlow flow={s.flow} raw={raw} />

      <div className="section">
        <h4>Tags</h4>
        <div className="sec-body">
          {s.tags.length === 0 && <span className="mute">— no tags applied</span>}
          {s.tags.map(t => <span key={t} className={'tag-badge ' + t}>{t.toUpperCase()}</span>)}
        </div>
      </div>
    </>
  );
}

function HeadersTab({ s, raw, view }) {
  const reqHeaders = raw ? (s.reqHeadersRaw || s.reqHeaders) : s.reqHeaders;
  const resHeaders = raw ? (s.resHeadersRaw || s.resHeaders) : s.resHeaders;
  return (
    <>
      <div className="section">
        <h4>Request Headers <span className="meta">{plural(headerEntries(reqHeaders).length, 'entry', 'entries')}{view && ` · ${view}`}</span></h4>
        <div className="sec-body"><HeaderList obj={reqHeaders} /></div>
      </div>
      <div className="section">
        <h4>Response Headers <span className="meta">{plural(headerEntries(resHeaders).length, 'entry', 'entries')}{view && ` · ${view}`}</span></h4>
        <div className="sec-body"><HeaderList obj={resHeaders} /></div>
      </div>
    </>
  );
}

// Streamed exchanges may contain only a capped body copy. Use the `streamed`
// tag to distinguish incomplete capture from a genuinely empty body.
function NotCapturedNotice({ sizeBytes }) {
  return (
    <span className="mute">
      body not captured (streamed past the proxy{sizeBytes ? ` — ${fmtBytes(sizeBytes)} transferred` : ''})
    </span>
  );
}

function DownloadBody({ capture }) {
  return (
    <button className="copy-btn" onClick={() => downloadBytes(capture.body, 'body.bin')} title="Save the exact bytes as body.bin">
      <Icon name="download" size={11} stroke={1.8} /> Download body
    </button>
  );
}

function BinaryBody({ label, size, capture, raw, streamed }) {
  return (
    <div className="section">
      <h4>{label} <span className="meta">{fmtBytes(size)} &middot; binary/base64</span></h4>
      <div className="sec-body">
        {streamed && <p className="mute">streamed past the proxy &mdash; body shown may be truncated at the configured capture limit, not the full transfer</p>}
        {raw ? (
          <>
            <p><DownloadBody capture={capture} /></p>
            <CodeBlock title={`${label} (raw)`} lang="base64" content={capture.body} />
          </>
        ) : (
          <span className="mute">Encoded capture withheld in redacted view, because it cannot be checked for secrets. Use the raw view to inspect or download it.</span>
        )}
      </div>
    </div>
  );
}

function bodyMime(headers) {
  return (headerValues(headers, 'content-type')[0] || 'text/plain').split(';')[0].trim();
}

function RequestTab({ s, raw, view }) {
  if (s.reqBodyEncoding) {
    return <BinaryBody label="Request Body" size={s.reqSize} capture={s.reqCapture} raw={raw} streamed={s.tags.includes('streamed')} />;
  }
  const body = raw ? (s.reqBodyRaw || s.reqBody) : s.reqBody;
  if (!body) {
    if (s.tags.includes('streamed') && (s.reqSize > 0 || !['GET', 'HEAD'].includes(s.method))) {
      return <div style={{ padding: 14 }}><NotCapturedNotice sizeBytes={s.reqSize} /></div>;
    }
    return <div className="mute" style={{ padding: 14 }}>(no request body)</div>;
  }
  const lang = bodyMime(s.reqHeadersRaw);
  return (
    <>
      {view !== 'redacted' && s.reqCapture?.body_encoding && <p style={{ padding: '0 14px' }}><DownloadBody capture={s.reqCapture} /></p>}
      <CodeBlock title={view ? `Request Body (${view})` : 'Request Body'} lang={lang} content={body} />
    </>
  );
}

function ResponseTab({ s, raw, view }) {
  const body = raw ? (s.resBodyRaw || s.resBody) : s.resBody;
  if (s.resBodyEncoding) {
    return <BinaryBody label="Response Body" size={s.resSize} capture={s.resCapture} raw={raw} streamed={s.tags.includes('streamed')} />;
  }
  if (s.resSize === 0 || !body) {
    const streamed = s.tags.includes('streamed');
    return (
      <div className="section">
        <h4>Response Body <span className="meta">{fmtBytes(s.resSize)}</span></h4>
        <div className="sec-body">
          {streamed ? <NotCapturedNotice sizeBytes={s.resSize} /> : <span className="mute">
            {s.resSize ? `body not saved with this session (${fmtBytes(s.resSize)} reported)` : '(empty body)'}
          </span>}
        </div>
      </div>
    );
  }
  const lang = bodyMime(s.resHeadersRaw);
  const streamedNotice = s.tags.includes('streamed') && (
    <div className="mute" style={{ padding: '6px 14px 0' }}>
      streamed past the proxy — body shown may be truncated at the configured capture limit, not the full transfer
      {s.tags.includes('body-rules-skipped') && (
        <div style={{ color: 'var(--c-4xx)' }}>
          rules, scripts and breakpoints could not change this body: it is a live stream or larger than max_body_bytes
        </div>
      )}
    </div>
  );
  return (
    <>
      {streamedNotice}
      <CodeBlock title={view ? `Response Body (${view})` : 'Response Body'} lang={lang} content={body} />
    </>
  );
}

function TimingTab({ s }) {
  const t = s.timing;
  const max = Object.values(t).reduce((sum, ms) => sum + (ms || 0), 0) || 1;
  const rows = [
    ['Rules and waiting in oproxy', t.held, 'held', 'var(--text-faint)'],
    ['DNS lookup',       t.dns, 'dns',  'oklch(0.7 0.12 270)'],
    ['TCP handshake',    t.tcp, 'tcp',  'oklch(0.74 0.12 250)'],
    ['TLS negotiation',  t.tls, 'tls',  'oklch(0.74 0.12 220)'],
    [t.tcp == null ? 'Connecting and first byte' : 'Waiting for first byte', t.wait, 'wait', 'oklch(0.82 0.14 78)'],
    ['Content download', t.body,'body', 'oklch(0.78 0.15 148)'],
  ].filter(([, ms]) => ms != null);
  let offset = 0;
  return (
    <>
      <div className="section">
        <h4>Timing Breakdown <span className="meta">total {fmtMs(s.total)}</span></h4>
        <div className="sec-body">
          <div className="timing">
            {rows.map(([label, ms, _, color]) => {
              const left = offset / max * 100;
              const w = ms ? Math.max(1, ms / max * 100) : 0;
              offset += ms || 0;
              return (
                <div className="timing-row" key={label}>
                  <div className="label">{label}</div>
                  <div className="bar">
                    <span className="fill" style={{ left: left + '%', width: w + '%', background: color }} />
                  </div>
                  <div className="val">{ms} ms</div>
                </div>
              );
            })}
            <div className="timing-row" style={{ marginTop: 6, paddingTop: 6, borderTop: '1px solid var(--border-soft)' }}>
              <div className="label hi">Total</div>
              <div className="bar" style={{ background: 'transparent' }} />
              <div className="val hi">{fmtMs(s.total)}</div>
            </div>
          </div>
        </div>
      </div>

      <div className="section">
        <h4>Connection</h4>
        <div className="sec-body">
          <div className="kv">
            <div className="k">Client to oproxy</div><div className="v">{s.wireProtocol || '—'}</div>
            <div className="k">oproxy to server</div><div className="v">{s.upstreamProtocol || 'not known'}</div>
          </div>
        </div>
      </div>
    </>
  );
}

function fmtSecsLeft(secsLeft) {
  if (secsLeft <= 0) return 'expired';
  if (secsLeft < 60) return `${secsLeft}s`;
  if (secsLeft < 3600) return `${Math.floor(secsLeft / 60)}m ${secsLeft % 60}s`;
  if (secsLeft < 86400) return `${Math.floor(secsLeft / 3600)}h ${Math.floor((secsLeft % 3600) / 60)}m`;
  return `${Math.floor(secsLeft / 86400)}d`;
}

function JwtInspectorPanel({ i }) {
  const [liveCountdown, setLiveCountdown] = React.useState(() => {
    if (!i.expAt) return i.expiresIn;
    return fmtSecsLeft(i.expAt - Math.floor(Date.now() / 1000));
  });

  React.useEffect(() => {
    if (!i.expAt) return;
    const tick = () => setLiveCountdown(fmtSecsLeft(i.expAt - Math.floor(Date.now() / 1000)));
    const id = setInterval(tick, 1000);
    return () => clearInterval(id);
  }, [i.expAt]);

  return (
    <>
      <div className="section">
        <h4>Decoded JWT <span className="meta">{i.unsigned ? 'not signed' : 'signature not checked'} · {/^(expired|no expiry)$/.test(liveCountdown) ? liveCountdown : `expires in ${liveCountdown}`}</span></h4>
        <div className="sec-body">
          <div className="jwt-segments">
            <div className="jwt-seg" data-part="h">
              <h5>Header — alg</h5>
              <pre>{JSON.stringify(i.header, null, 2)}</pre>
            </div>
            <div className="jwt-seg" data-part="p">
              <h5>Payload — claims</h5>
              <pre>{JSON.stringify(i.payload, null, 2)}</pre>
            </div>
            <div className="jwt-seg" data-part="s">
              <h5>Signature</h5>
              <p className="jwt-note">
                {i.unsigned
                  ? 'This token has no signature (alg “none”), so anyone could have made it.'
                  : 'Not checked: oproxy does not have the key. Do not take these claims as proven.'}
              </p>
            </div>
          </div>
        </div>
      </div>
      <div className="section">
        <h4>Claim Details</h4>
        <div className="sec-body">
          <div className="kv">
            {Object.entries(i.payload).map(([k, v]) => (
              <React.Fragment key={k}>
                <div className="k">{k}</div>
                <div className="v">{typeof v === 'object' ? JSON.stringify(v) : String(v)}</div>
              </React.Fragment>
            ))}
          </div>
        </div>
      </div>
    </>
  );
}

const GRPC_STATUS = [
  'OK', 'CANCELLED', 'UNKNOWN', 'INVALID_ARGUMENT', 'DEADLINE_EXCEEDED', 'NOT_FOUND', 'ALREADY_EXISTS',
  'PERMISSION_DENIED', 'RESOURCE_EXHAUSTED', 'FAILED_PRECONDITION', 'ABORTED', 'OUT_OF_RANGE',
  'UNIMPLEMENTED', 'INTERNAL', 'UNAVAILABLE', 'DATA_LOSS', 'UNAUTHENTICATED',
];

/** A call can fail with HTTP 200, so its own status is what counts. */
function grpcResult({ status, statusMessage }) {
  if (status == null) return 'not reported';
  let message = statusMessage || '';
  try { message = decodeURIComponent(message); } catch { /* not percent-encoded */ }
  return `${GRPC_STATUS[status] || 'unknown code'} (${status})${message && `: ${message}`}`;
}

window.grpcResult = grpcResult;

/** One request may carry several operations. */
function graphqlOperations(body) {
  try {
    return [].concat(JSON.parse(body)).filter(operation => typeof operation?.query === 'string');
  } catch {
    return [];
  }
}

function InspectorTab({ s, raw }) {
  const i = raw ? s.inspector : redactJsonValue(s.inspector);
  if (!i) {
    return (
      <div className="empty" style={{ flexDirection: 'column', gap: 6, padding: 32 }}>
        <Icon name="inspector" size={28} stroke={1.2} />
        <div>No inspector data for this exchange.</div>
        <div className="mute" style={{ fontSize: 11 }}>JWT, GraphQL & gRPC plugins auto-populate this view when matching content is detected.</div>
      </div>
    );
  }
  if (i.kind === 'jwt') {
    return <JwtInspectorPanel i={i} />;
  }
  if (i.kind === 'graphql') {
    const operations = graphqlOperations(raw ? s.reqBodyRaw : s.reqBody);
    return (
      <>
        <div className="section">
          <h4>GraphQL Operation {operations.length > 1 && <span className="meta">batch of {operations.length}</span>}</h4>
          <div className="sec-body">
            <div className="kv" style={{ gridTemplateColumns: '120px 1fr' }}>
              <div className="k">Operation</div><div className="v">{i.operation}</div>
              <div className="k">Type</div><div className="v">{i.type}</div>
            </div>
          </div>
        </div>
        {operations.map(({ query, variables }, idx) => (
          <React.Fragment key={idx}>
            <CodeBlock title={operations.length > 1 ? `Query ${idx + 1}` : 'Query'} lang="graphql" content={query} />
            {variables && Object.keys(variables).length > 0 && <CodeBlock title="Variables" lang="json" content={variables} />}
          </React.Fragment>
        ))}
      </>
    );
  }
  if (i.kind === 'grpc') {
    const messages = i.messages || [];
    return (
      <>
        <div className="section">
          <h4>gRPC Call <span className="meta">{i.service} / {i.rpc}</span></h4>
          <div className="sec-body">
            <div className="kv" style={{ gridTemplateColumns: '120px 1fr' }}>
              <div className="k">Service</div><div className="v">{i.service}</div>
              <div className="k">Method</div><div className="v">{i.rpc}</div>
              <div className="k">Encoding</div><div className="v">application/grpc+proto</div>
              <div className="k">Messages</div>
              <div className="v">{i.reqCount} sent ↑ · {i.resCount} received ↓</div>
              <div className="k">Result</div>
              <div className={'v' + (i.status && i.status !== '0' ? ' grpc-failed' : '')}>{grpcResult(i)}</div>
            </div>
          </div>
        </div>
        <div className="section">
          <h4>Message timeline <span className="meta">{plural(messages.length, 'frame')}</span></h4>
          <div className="sec-body">
            {messages.length === 0 && <span className="mute">(no decoded messages)</span>}
            <GrpcMessageTimeline messages={messages} />
          </div>
        </div>
      </>
    );
  }
  return null;
}

/* Ordered, direction-aware gRPC message stream. Each frame is collapsible to its
   decoded protobuf fields. Works for unary and all three streaming call types. */
function GrpcMessageTimeline({ messages }) {
  const [open, setOpen] = React.useState(() => new Set([0]));
  const toggle = (idx) => setOpen(p => { const n = new Set(p); n.has(idx) ? n.delete(idx) : n.add(idx); return n; });
  return (
    <div className="grpc-timeline">
      {messages.map((m, idx) => {
        const sent = m.direction === 'request';
        const isOpen = open.has(idx);
        return (
          <div key={idx} className={'grpc-msg ' + (sent ? 'sent' : 'recv')}>
            <div className="grpc-msg-head" onClick={() => toggle(idx)}>
              <span className="grpc-dir">{sent ? '↑' : '↓'}</span>
              <span className="grpc-idx">#{idx + 1}</span>
              <span className="grpc-label">{sent ? 'client' : 'server'}</span>
              {m.compressed && <span className="grpc-flag">gzip</span>}
              <span className="grpc-len">{fmtBytes(m.length)}</span>
              <span className="grpc-twig">{isOpen ? '▾' : '▸'}</span>
            </div>
            {isOpen && (
              <pre className="grpc-fields">
                {JSON.stringify(m.fields || [], null, 2)}
              </pre>
            )}
          </div>
        );
      })}
    </div>
  );
}

const WS_OPCODES = { 0: 'cont', 1: 'text', 2: 'binary', 8: 'close', 9: 'ping', 10: 'pong' };

/** Whether the redacted view leaves out anything of a session. */
function hidesAnything(s) {
  const frames = s.wsFrames || [];
  if (s.reqBodyEncoding || s.resBodyEncoding || frames.some(f => f.payload_text == null)) return true;
  const hides = (text) => (text || '').includes(REDACTED);
  return [s.shownUrl, s.reqBody, s.resBody].some(hides)
    || [s.reqHeaders, s.resHeaders, redactJsonValue(s.inspector), redactJsonValue(s.flow)]
      .some(part => hides(JSON.stringify(part)))
    || frames.some(f => hides(redactBodyText(f.payload_text)));
}

function framePayload(frame, raw) {
  if (frame.payload_text == null) {
    return raw ? frame.payload_hex : 'Binary frame withheld in redacted view, because it cannot be checked for secrets.';
  }
  return raw ? frame.payload_text : redactBodyText(frame.payload_text);
}

/* WebSocket frame timeline — ordered, direction-aware, with opcode + payload. */
function FramesTab({ s, raw }) {
  const frames = s.wsFrames || [];
  const [open, setOpen] = React.useState(() => new Set());
  const toggle = (idx) => setOpen(p => { const n = new Set(p); n.has(idx) ? n.delete(idx) : n.add(idx); return n; });
  if (frames.length === 0) {
    return <div className="section"><div className="sec-body"><span className="mute">(no frames captured)</span></div></div>;
  }
  const sent = frames.filter(f => f.direction === 'ClientToServer').length;
  const recv = frames.length - sent;
  return (
    <div className="section">
      <h4>WebSocket Frames <span className="meta">{frames.length} · {sent} ↑ / {recv} ↓</span></h4>
      <div className="sec-body">
        <div className="grpc-timeline">
          {frames.map((f, idx) => {
            const out = f.direction === 'ClientToServer';
            const op = WS_OPCODES[f.opcode] ?? ('0x' + Number(f.opcode).toString(16));
            const ctrl = f.opcode === 8 || f.opcode === 9 || f.opcode === 10;
            const isOpen = open.has(idx);
            const hasPayload = f.payload_text != null || f.payload_hex != null;
            return (
              <div key={idx} className={'grpc-msg ' + (out ? 'sent' : 'recv')}>
                <div className="grpc-msg-head" onClick={() => hasPayload && toggle(idx)} style={{ cursor: hasPayload ? 'pointer' : 'default' }}>
                  <span className="grpc-dir">{out ? '↑' : '↓'}</span>
                  <span className="grpc-idx">#{idx + 1}</span>
                  <span className={'grpc-flag' + (ctrl ? ' ws-ctrl' : '')}>{op}</span>
                  <span className="grpc-len">{fmtBytes(f.payload_len)}</span>
                  <span className="grpc-len" title={f.timestamp}>+{fmtMs(Math.max(0, Date.parse(f.timestamp) - s.ts))}</span>
                  <span className="grpc-twig">{hasPayload ? (isOpen ? '▾' : '▸') : ''}</span>
                </div>
                {isOpen && hasPayload && (
                  <pre className="grpc-fields">
                    {framePayload(f, raw)}
                  </pre>
                )}
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
}

function CookiesTab({ s, raw }) {
  const splitCookiePair = (value) => {
    const text = String(value || '').trim();
    if (!text) return null;
    const idx = text.indexOf('=');
    if (idx < 0) return { name: text, value: '', malformed: true };
    return {
      name: text.slice(0, idx).trim() || '(unnamed)',
      value: text.slice(idx + 1).trim(),
      malformed: false,
    };
  };
  const headers = raw ? (s.reqHeadersRaw || s.reqHeaders) : s.reqHeaders;
  const resHeaders = raw ? (s.resHeadersRaw || s.resHeaders) : s.resHeaders;
  // HTTP/2 clients may send one header per cookie.
  const requestCookies = headerValues(headers, 'cookie');
  const cookieHeader = requestCookies.join('; ');
  const setCookies = headerValues(resHeaders, 'set-cookie');
  const redactedCookie = requestCookies.includes(REDACTED);
  const redactedSetCookie = setCookies.includes(REDACTED);
  return (
    <>
      <div className="section">
        <h4>Request Cookies</h4>
        <div className="sec-body">
          {!cookieHeader && <span className="mute">(no request cookies)</span>}
          {redactedCookie && <span className="mute">(request cookies redacted)</span>}
          <div className="kv">
            {cookieHeader && !redactedCookie && cookieHeader.split(';').map((c, i) => {
              const pair = splitCookiePair(c);
              if (!pair) return null;
              return (
                <React.Fragment key={i}>
                  <div className="k">{pair.name}</div>
                  <div className="v">
                    {pair.value || <span className="mute">{pair.malformed ? '(redacted or malformed)' : '(empty)'}</span>}
                  </div>
                </React.Fragment>
              );
            })}
          </div>
        </div>
      </div>
      <div className="section">
        <h4>Response Set-Cookie</h4>
        <div className="sec-body">
          {setCookies.length === 0 && <span className="mute">(no response cookies)</span>}
          {redactedSetCookie && <span className="mute">(response cookies redacted)</span>}
          <div className="kv">
            {!redactedSetCookie && setCookies.map((c, i) => {
              const [first, ...attrs] = c.split(';');
              const pair = splitCookiePair(first);
              if (!pair) return null;
              return (
                <React.Fragment key={i}>
                  <div className="k">{pair.name}</div>
                  <div className="v">
                    {pair.value || <span className="mute">{pair.malformed ? '(redacted or malformed)' : '(empty)'}</span>}
                    {attrs.length > 0 && <span className="mute"> · {attrs.join(';').trim()}</span>}
                  </div>
                </React.Fragment>
              );
            })}
          </div>
        </div>
      </div>
    </>
  );
}

/** The formats that do not get a button of their own. */
function SnippetMenu({ secrets, onCopy }) {
  const [menu, setMenu] = React.useState(null);
  const toggle = (event) => {
    const { left, bottom } = event.currentTarget.getBoundingClientRect();
    setMenu(menu ? null : {
      x: left,
      y: bottom + 4,
      title: 'Copy request as',
      items: [
        { id: 'fetch', icon: 'copy', label: 'Fetch', onSelect: () => onCopy('fetch') },
        { id: 'python', icon: 'copy', label: 'Python', onSelect: () => onCopy('python') },
        ...(secrets ? [
          { id: 'raw-fetch', icon: 'copy', label: 'Raw Fetch, including secrets', separatorBefore: true, onSelect: () => onCopy('fetch', true) },
          { id: 'raw-python', icon: 'copy', label: 'Raw Python, including secrets', onSelect: () => onCopy('python', true) },
        ] : []),
      ],
    });
  };
  return (
    <>
      <button
        className="copy-btn"
        title="Copy as Fetch or Python"
        aria-label="Copy as Fetch or Python"
        aria-haspopup="menu"
        aria-expanded={!!menu}
        onMouseDown={event => menu && event.stopPropagation()}
        onClick={toggle}
      >
        <Icon name="chevronDown" size={11} stroke={1.8} />
      </button>
      {menu && <window.ContextMenu menu={menu} onClose={() => setMenu(null)} />}
    </>
  );
}

function DetailPanel({ session: s, onClose, onResume, onAbort, onCopyAs, onReplay, onOpenInCompose }) {
  const [tab, setTab] = React.useState('overview');
  const [rawView, setRawView] = React.useState(false);
  const redactable = React.useMemo(() => !!s && hidesAnything(s), [s]);
  // Names the view where there are two of them.
  const view = redactable ? (rawView ? 'raw' : 'redacted') : '';
  // Showing the secrets of one session is no permission to show those of the next.
  React.useEffect(() => { setTab('overview'); setRawView(false); }, [s?.id]);

  if (!s) {
    return (
      <div className="detail-panel">
        <div className="empty">
          Select a session to inspect headers, body, timing, and decoded payloads.
          <br /><br />
          <span className="mute">
            Keys: <span className="key">↑↓</span> navigate · <span className="key">{window.MOD}F</span> / <span className="key">{window.MOD}K</span> search
          </span>
        </div>
      </div>
    );
  }

  const address = rawView
    ? { url: s.url, path: s.path, query: s.query }
    : { url: s.shownUrl, path: s.shownPath, query: s.shownQuery };

  const setBodyView = async (nextRaw) => {
    if (nextRaw && !rawView) {
      const ok = await window.confirmAction('Show unredacted local request and response data?', 'Show raw');
      if (!ok) return;
    }
    setRawView(nextRaw);
  };

  const wsFrames = s.wsFrames || [];
  const tabs = [
    { key: 'overview',  label: 'Overview' },
    { key: 'headers',   label: 'Headers',   count: headerEntries(s.reqHeaders).length + headerEntries(s.resHeaders).length },
    { key: 'request',   label: 'Request',   count: s.reqBody || s.reqBodyEncoding ? 1 : null },
    { key: 'response',  label: 'Response',  count: s.resBody || s.resBodyEncoding ? 1 : null },
    { key: 'timing',    label: 'Timing' },
    { key: 'inspector', label: 'Inspector', count: s.inspector ? 1 : null },
    { key: 'cookies',   label: 'Cookies' },
  ];
  // WebSocket sessions get a dedicated live frame timeline, placed up front.
  if (wsFrames.length > 0) {
    tabs.splice(1, 0, { key: 'frames', label: 'Frames', count: wsFrames.length });
  }

  return (
    <div className="detail-panel">
      <div className="detail-header">
        <div className="detail-title">
          <span className="cell-method" data-m={s.method} style={{ fontSize: 12, padding: '3px 7px', border: '1px solid currentColor', borderRadius: 4 }}>
            {s.method}
          </span>
          <span className="cell-status" data-c={statusTone(s)} title={s.grpcFailure && shownGrpcFailure(s, rawView)} style={{ fontSize: 12, fontFamily: 'var(--font-mono)' }}>
            {s.paused ? 'PAUSED' : s.pending ? '···' : (s.status || '—')} {STATUS_TEXT[s.status] && <span className="dim">{STATUS_TEXT[s.status]}</span>}
          </span>
          <span className="url" title={address.url}>
            <span className="scheme">{s.scheme}://</span>
            <span className="host">{s.host}</span>
            <span className="path">{address.path}</span>
            {address.query && <span className="query">{address.query}</span>}
          </span>
          <div className="actions">
            {s.commandLabel && (
              <button className="copy-btn" onClick={() => onCopyAs?.(s)} title={`Copy as ${s.commandLabel}`}>
                <Icon name="copy" size={11} stroke={1.8} /> {s.commandLabel}
              </button>
            )}
            {redactable && s.rawCommandLabel && (
              <button className="copy-btn" onClick={() => onCopyAs?.(s, 'command', true)} title={`Copy ${s.rawCommandLabel} with unredacted local data`}>
                {s.rawCommandLabel}
              </button>
            )}
            {s.commandLabel === 'cURL' && s.appBucket !== 'grpc' && <SnippetMenu secrets={redactable} onCopy={(format, raw) => onCopyAs?.(s, format, raw)} />}
            {s.canReplay !== false && (
              <button className="copy-btn" onClick={() => onReplay?.(s)} title="Replay this request">
                <Icon name="replay" size={11} stroke={1.8} /> Replay
              </button>
            )}
            {s.canCompose !== false && (
              <button className="copy-btn" onClick={() => onOpenInCompose?.(s)} title="Send to builder" aria-label="Send to builder">
                <Icon name="open" size={11} stroke={1.8} />
              </button>
            )}
            <button className="icon-btn" onClick={onClose} title="Close panel" aria-label="Close detail panel" style={{ marginLeft: 'auto' }}>
              <Icon name="x" size={14} stroke={1.6} />
            </button>
          </div>
        </div>
        <div className="detail-sub">
          <div className="item"><span className="k">ID</span><span className="v">{s.id}</span></div>
          <div className="item"><span className="k">APP</span><span className="v">{s.appProtocol || s.proto}</span></div>
          <div className="item"><span className="k">WIRE</span><span className="v">{s.wireProtocol || '—'}</span></div>
          <div className="item"><span className="k">SOURCE</span><span className="v">{s.sourceLabel || 'Proxy'}</span></div>
          {s.remote && <div className="item"><span className="k">CLIENT</span><span className="v">{s.remote}</span></div>}
          <div className="item"><span className="k">STARTED</span><span className="v">{fmtTime(s.ts)}</span></div>
          <div className="item"><span className="k">TOTAL</span><span className="v">{(s.paused || s.pending) ? '—' : fmtMs(s.total)}</span></div>
        </div>
        <div className="detail-tabs">
          {tabs.map(t => (
            <button key={t.key} className={'tab' + (tab === t.key ? ' on' : '')} onClick={() => setTab(t.key)}>
              {t.label}
              {t.count != null && t.count > 0 && <span className="count">{t.count}</span>}
            </button>
          ))}
          {redactable && (
            <div className="segctl" style={{ marginLeft: 'auto' }}>
              <button className={!rawView ? 'on' : ''} onClick={() => setBodyView(false)}>Redacted</button>
              <button className={rawView ? 'on' : ''} onClick={() => setBodyView(true)}>Raw</button>
            </div>
          )}
        </div>
      </div>

      {(s.paused || s.pending) && (
        <div className="paused-banner">
          <Icon name={s.paused ? 'pauseRail' : 'clock'} size={16} stroke={1.6} />
          <div>
            <div className="label">{s.paused ? 'Request paused at breakpoint' : 'Request in progress'}</div>
            <div className="mute" style={{ fontSize: 11 }}>
              {s.paused
                ? (s.note || 'Use the Breakpoints panel to resume or abort this request.')
                : 'Waiting for response — details will appear when the request completes.'}
            </div>
          </div>
        </div>
      )}

      <div className="detail-body">
        {tab === 'overview'  && <OverviewTab s={s} raw={rawView} />}
        {tab === 'headers'   && <HeadersTab s={s} raw={rawView} view={view} />}
        {tab === 'request'   && <RequestTab s={s} raw={rawView} view={view} />}
        {tab === 'response'  && <ResponseTab s={s} raw={rawView} view={view} />}
        {tab === 'timing'    && <TimingTab s={s} />}
        {tab === 'inspector' && <InspectorTab s={s} raw={rawView} />}
        {tab === 'frames'    && <FramesTab s={s} raw={rawView} />}
        {tab === 'cookies'   && <CookiesTab s={s} raw={rawView} />}
      </div>
    </div>
  );
}

window.DetailPanel = DetailPanel;
window.statusBucket = statusBucket;
