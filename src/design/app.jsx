import React from 'react';
const {
  useTweaks, TweaksPanel, TweakSection, TweakRadio, TweakSelect,
  Icon, SessionsTable, DetailPanel, RulesSurface, BreakpointsSurface,
  InspectorsSurface, CertSurface, ComposeSurface, MockSurface, LuaSurface,
  WebhooksSurface, DnsSurface, CaptureFilterSurface, SettingsSurface,
  grpcResult, isFrameCut, isReplayableHeader, curlCommand, websocatCommand, copyText, decodeTextCapture, openInCompose,
  SORT_COLUMNS, SORT_VALUES, DEFAULT_SORT, isDefaultSort, nextSort, sortSessions, ConnectionsSurface, ProtocolDashboard, AssistantSurface, ShortcutsModal, confirmAction, sendJson, plural, ContextMenu, SavedSessionsDialog, CompareDialog, headerEntries, headerValues } = window;
/* Main app shell — top bar, left rail, master/detail split, status bar, tweaks */

const TWEAK_DEFAULTS = /*EDITMODE-BEGIN*/{
  "theme": "dark",
  "density": "default",
  "accentHue": 215,
  "split": "vertical",
  "showWaterfall": true
}/*EDITMODE-END*/;

const ACCENT_OPTIONS = [
  { label: 'Cyan',     h: 215 },
  { label: 'Lime',     h: 145 },
  { label: 'Amber',    h: 78  },
  { label: 'Magenta',  h: 320 },
];

const METHODS = ['GET','POST','PUT','PATCH','DELETE','CONNECT','OPTIONS','HEAD','OTHER'];
const STATUS_BUCKETS = ['1','2','3','4','5','-'];
const WORKSPACE_SURFACES = new Set(['sessions','dashboard','connections','compose','rules','breakpoints','mock','lua','inspector','dns','capture','webhooks','ca','settings']);
const WIRE_BUCKETS = ['h1','h2','h3','socks'];
const PROTO_FILTERS = [
  { key: 'h1', label: '1.1', title: 'HTTP/1.1' },
  { key: 'h2', label: 'H2', title: 'HTTP/2' },
  { key: 'h3', label: 'H3', title: 'HTTP/3' },
  { key: 'socks', label: 'SOCKS', title: 'SOCKS5' },
];
const APP_BUCKETS = ['http','ws','grpc','tunnel'];
const APP_FILTERS = [
  { key: 'http', label: 'HTTP', title: 'HTTP requests' },
  { key: 'ws', label: 'WS', title: 'WebSocket' },
  { key: 'grpc', label: 'gRPC', title: 'gRPC' },
  { key: 'tunnel', label: 'Tunnel', title: 'CONNECT and SOCKS5 tunnels that are not read' },
];

function protocolToken(value) {
  return String(value || '').toLowerCase().replace(/[^a-z0-9]/g, '');
}

// Maps a session's protocol identity to a filter bucket.
const protoBucketOf = (p, session = null) => {
  const candidates = [
    p,
    session?.proto,
    session?.wireProtocol,
    session?.appProtocol,
    session?.protocolContext?.downstream,
    session?.protocolContext?.application,
    session?.protocol_context?.downstream,
    session?.protocol_context?.application,
    session?.type,
    session?.method,
  ].map(protocolToken);
  if (candidates.some(v => v === 'grpc')) return 'grpc';
  if (candidates.some(v => v === 'websocket' || v === 'ws')) return 'ws';
  if (candidates.some(v => v === 'socks5' || v === 'socks')) return 'socks';
  if (candidates.some(v => v === 'http3' || v === 'h3')) return 'h3';
  if (candidates.some(v => v === 'http2' || v === 'h2')) return 'h2';
  if (candidates.some(v => v === 'http11' || v === 'http10' || v === 'http1' || v === 'h1')) return 'h1';
  return 'h1';
};

const wireBucketOf = (p, session = null) => {
  const candidates = [
    p,
    session?.wireProtocol,
    session?.protocolContext?.downstream,
    session?.protocol_context?.downstream,
    session?.downstream_protocol,
  ].map(protocolToken);
  if (candidates.some(v => v === 'socks5' || v === 'socks')) return 'socks';
  if (candidates.some(v => v === 'http3' || v === 'h3')) return 'h3';
  if (candidates.some(v => v === 'http2' || v === 'h2')) return 'h2';
  return 'h1';
};

const appBucketOf = (p, session = null) => {
  const candidates = [
    p,
    session?.appProtocol,
    session?.protocolContext?.application,
    session?.protocolContext?.body_mode,
    session?.protocol_context?.application,
    session?.protocol_context?.body_mode,
    session?.type,
    session?.method,
  ].map(protocolToken);
  if (candidates.some(v => v === 'grpc')) return 'grpc';
  if (candidates.some(v => v === 'websocket' || v === 'ws' || v === 'frames')) return 'ws';
  if (candidates.some(v => v === 'tunnel' || v === 'socks5' || v === 'socks')) return 'tunnel';
  return 'http';
};

function protocolLabel(value) {
  const token = protocolToken(value);
  if (token === 'admin') return '';
  if (token === 'grpc') return 'gRPC';
  if (token === 'websocket' || token === 'ws') return 'WebSocket';
  if (token === 'socks5' || token === 'socks') return 'SOCKS5';
  if (token === 'http3' || token === 'h3') return 'HTTP/3';
  if (token === 'http2' || token === 'h2') return 'HTTP/2';
  if (token === 'http10') return 'HTTP/1.0';
  if (token === 'http11' || token === 'http1' || token === 'h1') return 'HTTP/1.1';
  return value || '';
}

function applicationLabel(value, fallback = 'HTTP') {
  const token = protocolToken(value);
  if (token === 'grpc') return 'gRPC';
  if (token === 'websocket' || token === 'ws' || token === 'frames') return 'WebSocket';
  if (token === 'tunnel' || token === 'socks5' || token === 'socks' || token === 'raw') return 'Tunnel';
  return fallback;
}

function sourceLabel(value) {
  const token = String(value || 'proxy').toLowerCase().replace(/[^a-z0-9]/g, '');
  if (token === 'adminforward') return 'Compose';
  if (token === 'playback') return 'Replay';
  if (token === 'imported') return 'Imported';
  return 'Proxy';
}

const SESSION_LIST_LIMIT = 10000;
const SESSION_RENDER_PAGE_SIZE = 250;

/** What the Content column calls a media type. The first match counts, as in `media_label` of the server. */
const CONTENT_TYPES = [
  [/json/, 'json'],
  [/html/, 'html'],
  [/javascript|ecmascript/, 'js'],
  [/css/, 'css'],
  [/^image\//, 'image'],
  [/font/, 'font'],
  [/^video\//, 'video'],
  [/^audio\//, 'audio'],
  [/event-stream/, 'sse'],
  [/xml/, 'xml'],
  [/protobuf/, 'protobuf'],
  [/form/, 'form'],
  [/zip|x-tar|compressed/, 'archive'],
  [/octet-stream/, 'binary'],
  [/^text\//, 'text'],
];

function inferType(exchange) {
  if (exchange.request?.method === 'WS') return 'ws';
  const proto = exchange.protocol_context || {};
  if (protocolToken(proto.downstream) === 'websocket') return 'ws';
  if (protocolToken(proto.downstream) === 'socks5' || protocolToken(proto.body_mode) === 'tunnel') return 'tunnel';
  if (protocolToken(proto.application) === 'grpc') return 'grpc';
  const headers = exchange.response?.headers || exchange.request?.headers || {};
  const mime = (headerValues(headers, 'content-type')[0] || '').split(';')[0].trim().toLowerCase();
  if (exchange.inspector_data?.graphql) return 'graphql';
  if (exchange.inspector_data?.grpc) return 'grpc';
  if (!mime) return exchange.response ? 'none' : 'pending';
  return CONTENT_TYPES.find(([pattern]) => pattern.test(mime))?.[1] || mime.split('/').pop().replace(/^x-/, '');
}

function protocolIdentity(exchange, inferredType, parts) {
  const ctx = exchange.protocol_context || null;
  const req = exchange.request || {};
  const metrics = exchange.metrics || {};
  const app = protocolToken(ctx?.application);
  const downstream = protocolToken(exchange.downstream_protocol) === 'admin' ? null : exchange.downstream_protocol;
  const wire = protocolToken(ctx?.downstream || downstream || metrics.protocol || req.version);
  const bodyMode = protocolToken(ctx?.body_mode);
  const method = String(req.method || '').toUpperCase();
  const type = protocolToken(inferredType);

  // The context does not tell the two versions of HTTP/1 apart.
  const version = protocolToken(downstream) === 'http10' ? downstream : ctx?.downstream;
  const wireProtocol = protocolLabel(version || downstream || metrics.protocol || req.version || 'HTTP/1.1') || 'HTTP/1.1';
  const appProtocol = app === 'grpc' || type === 'grpc'
    ? 'gRPC'
    : (wire === 'websocket' || bodyMode === 'frames' || method === 'WS')
      ? 'WebSocket'
      : (wire === 'socks5' || bodyMode === 'tunnel' || parts.scheme === 'socks5')
        ? 'Tunnel'
        : applicationLabel(ctx?.application, 'HTTP');

  const bucket = appBucketOf(appProtocol, {
    wireProtocol: ctx?.downstream,
    appProtocol: ctx?.application,
    protocolContext: ctx,
    type: inferredType,
    method,
  });

  return {
    protocolContext: ctx,
    proto: appProtocol,
    protoBucket: bucket,
    appBucket: bucket,
    wireBucket: wireBucketOf(wireProtocol, { protocolContext: ctx, downstream_protocol: downstream }),
    wireProtocol,
    appProtocol,
    bodyMode: ctx?.body_mode || null,
  };
}

function parseUrlParts(uri, host) {
  try {
    const isAbsolute = /^[a-z][a-z0-9+.-]*:\/\//i.test(uri || '');
    const url = new URL(isAbsolute ? uri : `https://${host || 'unknown'}${uri || '/'}`);
    return {
      scheme: url.protocol.replace(':', '') || 'https',
      host: url.host || host || '',
      path: url.pathname || '/',
      query: url.search || '',
      url: url.href,
    };
  } catch {
    return {
      scheme: 'https',
      host: host || '',
      path: uri || '/',
      query: '',
      url: uri || '/',
    };
  }
}

function normalizeInspectorData(data) {
  if (!data) return null;
  if (data.jwt) {
    return {
      kind: 'jwt',
      header: data.jwt.header || {},
      payload: data.jwt.claims || {},
      unsigned: !!data.jwt.alg_none_warning,
      expired: !!data.jwt.expired,
      expAt: data.jwt.expired ? null : (data.jwt.claims?.exp || null),
      expiresIn: (() => {
        if (data.jwt.expired) return 'expired';
        const exp = data.jwt.claims?.exp;
        if (!exp) return 'no expiry';
        const secsLeft = exp - Math.floor(Date.now() / 1000);
        if (secsLeft <= 0) return 'expired';
        if (secsLeft < 60) return `${secsLeft}s`;
        if (secsLeft < 3600) return `${Math.floor(secsLeft / 60)}m`;
        if (secsLeft < 86400) return `${Math.floor(secsLeft / 3600)}h`;
        return `${Math.floor(secsLeft / 86400)}d`;
      })(),
    };
  }
  if (data.graphql) {
    return {
      kind: 'graphql',
      type: data.graphql.operation_type || 'unknown',
      operation: data.graphql.operation_name || '(anonymous)',
      variables: data.graphql.variables || {},
    };
  }
  if (data.grpc) {
    const messages = data.grpc.messages || [];
    return {
      kind: 'grpc',
      service: data.grpc.service || '(unknown service)',
      rpc: data.grpc.method || '(unknown method)',
      status: data.grpc.grpc_status,
      statusMessage: data.grpc.grpc_status_message,
      // Full ordered, direction-aware message stream for the timeline view.
      messages,
      reqCount: messages.filter(m => m.direction === 'request').length,
      resCount: messages.filter(m => m.direction === 'response').length,
      requestMessage: JSON.stringify(messages.filter(m => m.direction === 'request'), null, 2),
      responseMessage: JSON.stringify(messages.filter(m => m.direction === 'response'), null, 2),
    };
  }
  return null;
}

/** How the time of an exchange was spent, in parts that add up to all of it. */
function phasesOf(metrics) {
  const { dns_ms: dns, tcp_connect_ms: tcp, tls_ms: tls, latency_ms: total = 0 } = metrics;
  const firstByte = metrics.ttfb_ms ?? total;
  const body = metrics.body_ms ?? Math.max(0, total - firstByte);
  const setup = (dns || 0) + (tcp || 0) + (tls || 0);
  return { held: Math.max(0, total - firstByte - body), dns, tcp, tls, wait: Math.max(0, firstByte - setup), body };
}

function adaptExchange(exchange, idx) {
  const req = exchange.request || {};
  const res = exchange.response || null;
  const metrics = exchange.metrics || {};
  const parts = parseUrlParts(req.uri || res?.request_uri || '/', req.host);
  const reqHeadersRaw = req.headers || {};
  const resHeadersRaw = res?.headers || {};
  const reqContentType = headerValues(reqHeadersRaw, 'content-type')[0] || '';
  const resContentType = headerValues(resHeadersRaw, 'content-type')[0] || '';
  const reqText = decodeTextCapture(req, reqContentType);
  const resText = decodeTextCapture(res, resContentType);
  const status = metrics.status_code || res?.status || 0;
  const inferredType = inferType(exchange);
  const protocol = protocolIdentity(exchange, inferredType, parts);
  const tags = [...new Set([
    ...(exchange.tags || []),
    exchange.inspector_data?.jwt ? 'jwt' : null,
    exchange.inspector_data?.graphql ? 'graphql' : null,
    (exchange.inspector_data?.grpc || protocol.protoBucket === 'grpc') ? 'grpc' : null,
    protocol.protoBucket === 'ws' ? 'ws' : null,
  ].filter(Boolean))];
  const ts = Date.parse(exchange.timestamp || exchange.updated_at || new Date().toISOString());
  const wsFrames = exchange.ws_frames || [];
  const isWs = protocol.appBucket === 'ws';
  const frameBytes = direction => wsFrames.reduce((sum, f) => sum + (f.direction === direction ? f.payload_len : 0), 0);
  // A socket is open for as long as its frames show.
  const total = Math.max(metrics.latency_ms || 0, isWs && wsFrames.length > 0 ? Date.parse(wsFrames.at(-1).timestamp) - ts : 0);
  const grpc = exchange.inspector_data?.grpc;
  const paused = !!exchange.paused_at;
  // Nothing more will arrive for an imported request.
  const isLive = exchange.source !== 'imported' && !exchange.metrics;
  const pending = isLive && !res && !paused && !isWs;
  const arriving = isLive && !!res;
  return {
    id: exchange.id || `live_${idx}`,
    idx: idx + 1,
    ts,
    scheme: parts.scheme,
    url: parts.url,
    method: (req.method || 'GET').toUpperCase(),
    displayMethod: isWs ? 'GET' : (req.method || 'GET').toUpperCase(),
    host: parts.host,
    path: parts.path,
    query: parts.query,
    // The address without its secrets, for display.
    shownUrl: redactText(parts.url),
    shownPath: redactText(parts.path),
    shownQuery: redactText(parts.query),
    status,
    // A failed call is a failure, although its HTTP status says 200.
    grpcFailure: !['0', '', null, undefined].includes(grpc?.grpc_status)
      ? grpcResult({ status: grpc.grpc_status, statusMessage: grpc.grpc_status_message })
      : null,
    type: inferredType,
    reqSize: isWs && wsFrames.length > 0 ? frameBytes('ClientToServer') : metrics.request_size_bytes || req.full_size || req.body_bytes || (req.body ? String(req.body).length : 0),
    resSize: isWs && wsFrames.length > 0 ? frameBytes('ServerToClient') : metrics.response_size_bytes || res?.body_bytes || (res?.body ? String(res.body).length : 0),
    // How the body came over the wire, if it was compressed.
    encoding: metrics.content_encoding,
    encodedSize: metrics.encoded_size_bytes,
    total,
    ttfb: metrics.ttfb_ms ?? metrics.latency_ms ?? 0,
    timing: phasesOf(metrics),
    upstreamProtocol: isWs ? null : metrics.protocol,
    tags,
    paused,
    pending,
    unfinished: paused || pending || arriving,
    note: exchange.note || '',
    // Captured WebSocket frames (empty for non-WS exchanges).
    wsFrames,
    protocolContext: protocol.protocolContext,
    wireProtocol: protocol.wireProtocol,
    appProtocol: protocol.appProtocol,
    bodyMode: protocol.bodyMode,
    appBucket: protocol.appBucket,
    wireBucket: protocol.wireBucket,
    protoBucket: protocol.protoBucket,
    proto: protocol.proto,
    sourceLabel: sourceLabel(exchange.source),
    canCompose: protocol.appBucket !== 'tunnel',
    canReplay: protocol.appBucket !== 'tunnel',
    commandLabel: protocol.appBucket === 'ws' ? 'websocat' : protocol.appBucket === 'tunnel' ? null : 'cURL',
    rawCommandLabel: protocol.appBucket === 'ws' ? 'raw websocat' : protocol.appBucket === 'tunnel' ? null : 'raw cURL',
    remote: req.remote_addr || '',
    reqHeadersRaw,
    resHeadersRaw,
    // The bodies exactly as recorded, for replaying and saving. The fields after
    // these are for display.
    reqCapture: { body: req.body || '', body_encoding: req.body_encoding },
    incomplete: isWs ? wsFrames.some(f => isClientMessage(f) && isFrameCut(f)) : req.full_size != null,
    resCapture: { body: res?.body || '', body_encoding: res?.body_encoding },
    reqBodyRaw: reqText ?? req.body,
    reqBodyEncoding: reqText === null ? 'base64' : null,
    resBodyRaw: resText ?? res.body,
    resBodyEncoding: resText === null ? 'base64' : null,
    reqHeaders: redactHeaders(reqHeadersRaw),
    resHeaders: redactHeaders(resHeadersRaw),
    resTrailersRaw: res?.trailers || {},
    resTrailers: redactHeaders(res?.trailers || {}),
    reqBody: reqText === null ? '' : redactBodyText(reqText, reqContentType),
    resBody: resText === null ? '' : redactBodyText(resText, resContentType),
    inspector: normalizeInspectorData(exchange.inspector_data),
    flow: exchange.flow || [],
    rewriteApplied: tags.includes('rewrite') ? 'rewrite applied' : '',
  };
}

function headerItems(headers) {
  return headerEntries(headers)
    .filter(([k]) => {
      const key = k.toLowerCase();
      return !['host', 'content-length', 'connection', 'proxy-connection'].includes(key) && key !== 'x-oproxy-admin-token';
    })
    .map(([key, value], i) => ({ id: `h_${Date.now()}_${i}`, on: true, key, value }));
}

function replayableHeaders(headers) {
  return Object.fromEntries(Object.entries(headers || {}).filter(([k]) => isReplayableHeader(k)));
}

function sessionToComposeRequest(s) {
  const bucket = s.appBucket || appBucketOf(s.appProtocol, s);
  if (bucket === 'tunnel') return null;
  const kind = bucket === 'ws' ? 'websocket' : bucket === 'grpc' ? 'grpc' : 'http';
  const headers = s.reqHeadersRaw ?? s.reqHeaders ?? {};
  const messages = kind === 'websocket' ? clientMessages(s) : [];
  return {
    name: `${s.host}${s.path || '/'}`,
    kind,
    method: kind === 'grpc' ? 'POST' : s.method,
    url: s.url,
    headers: headerItems(headers),
    params: [],
    body: s.reqCapture?.body || '',
    bodyEncoding: s.reqCapture?.body_encoding,
    bodyMode: 'raw',
    contentType: headerValues(headers, 'content-type')[0] || (kind === 'grpc' ? 'application/grpc+proto' : 'application/json'),
    wsFrames: messages.length > 0 ? messages : [{ opcode: 'text', payload: '' }],
    incomplete: s.incomplete,
  };
}

function buildCurlFromSession(s) {
  const bucket = s.appBucket || appBucketOf(s.appProtocol, s);
  if (bucket === 'ws') return buildWebsocketCommandFromSession(s, false);
  if (bucket === 'tunnel') return '';
  const headers = headerEntries(s.reqHeaders).filter(([name]) => isReplayableHeader(name));
  if (bucket === 'grpc' && !headers.some(([name]) => name.toLowerCase() === 'content-type')) {
    headers.push(['Content-Type', 'application/grpc+proto']);
  }
  const bodyEncoding = s.reqCapture?.body_encoding;
  return curlCommand({
    kind: bucket,
    method: bucket === 'grpc' ? 'POST' : s.method,
    url: s.shownUrl,
    headers,
    body: bodyEncoding ? s.reqCapture.body : s.reqBody,
    bodyEncoding,
  });
}

function buildRawCurlFromSession(s) {
  const bucket = s.appBucket || appBucketOf(s.appProtocol, s);
  if (bucket === 'ws') return buildWebsocketCommandFromSession(s, true);
  if (bucket === 'tunnel') return '';
  return buildCurlFromSession({
    ...s,
    shownUrl: s.url,
    reqHeaders: s.reqHeadersRaw ?? s.reqHeaders,
    reqBody: s.reqBodyRaw ?? s.reqBody,
  });
}

function buildWebsocketCommandFromSession(s, raw = false) {
  const headers = headerEntries(raw ? (s.reqHeadersRaw ?? s.reqHeaders) : s.reqHeaders);
  return websocatCommand({
    url: raw ? s.url : s.shownUrl,
    headers: headers.filter(([name]) => isReplayableHeader(name)),
  });
}

function isClientWsFrame(frame) {
  const dir = protocolToken(frame?.direction);
  return dir === 'client' || dir === 'request' || dir === 'clienttoserver' || dir === 'outbound';
}

const hexToBase64 = hex => btoa((hex.match(/../g) || []).map(byte => String.fromCharCode(parseInt(byte, 16))).join(''));

const WS_MESSAGES = { 1: 'text', 2: 'binary' };

/** Whether a client sent this as a message. Pings and the closing belong to its connection. */
const isClientMessage = frame => isClientWsFrame(frame) && frame.opcode in WS_MESSAGES;

function clientMessages(s) {
  return s.wsFrames.filter(isClientMessage).map(frame => ({
    opcode: WS_MESSAGES[frame.opcode],
    payload: frame.payload_text ?? hexToBase64(frame.payload_hex || ''),
  }));
}

async function downloadHar({ ids, name, raw }) {
  const params = new URLSearchParams();
  if (ids?.length) params.set('ids', ids.join(','));
  if (raw) params.set('raw', 'true');
  const suffix = params.toString() ? `?${params}` : '';
  const res = await fetch(`/admin/sessions/export/har${suffix}`);
  if (!res.ok) throw new Error(await res.text());
  const blob = await res.blob();
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = `${name}${raw ? '-raw' : ''}.har`;
  a.click();
  URL.revokeObjectURL(url);
}

/** Export button with a redacted (default) and a raw choice. */
function HarExportButton({ getIds, name, children, ...button }) {
  const [menu, setMenu] = React.useState(null);
  const save = async (raw) => {
    if (raw && !await confirmAction(
      'Export unredacted data? The file will contain any passwords, tokens and cookies in these sessions.',
      'Export raw', 'warn',
    )) return;
    downloadHar({ ids: getIds?.(), name, raw }).catch(showDownloadError);
  };
  const toggle = (event) => {
    const { left, bottom } = event.currentTarget.getBoundingClientRect();
    setMenu(menu ? null : {
      x: left,
      y: bottom + 4,
      title: 'Export as HAR',
      items: [
        { id: 'redacted', icon: 'shield', label: 'Redacted: hides secrets, leaves out images', onSelect: () => save(false) },
        { id: 'raw', icon: 'download', label: 'Raw: everything, including secrets', onSelect: () => save(true) },
      ],
    });
  };
  return (
    <>
      <button
        {...button}
        aria-haspopup="menu"
        aria-expanded={!!menu}
        // Keep the open menu's click-outside handler from closing it first,
        // so this click closes it instead of reopening it.
        onMouseDown={event => menu && event.stopPropagation()}
        onClick={toggle}
      >
        {children}
      </button>
      {menu && <ContextMenu menu={menu} onClose={() => setMenu(null)} />}
    </>
  );
}

const NARROW = window.matchMedia('(max-width: 980px)');
const useNarrowWindow = () => React.useSyncExternalStore(
  changed => { NARROW.addEventListener('change', changed); return () => NARROW.removeEventListener('change', changed); },
  () => NARROW.matches,
);

function clientProxyAddress(cfg) {
  if (!cfg) return '—';
  if (window.location?.hostname) {
    const port = window.location.port || (window.location.protocol === 'https:' ? '443' : '80');
    return `${window.location.hostname}:${port}`;
  }
  return `127.0.0.1:${cfg.port || 8080}`;
}

function showDownloadError(err) {
  const message = err?.message || String(err);
  if (window.notifyError) window.notifyError(message);
  else window.alert?.(`Export failed: ${message}`);
}

function showToast(message, error = false) {
  const el = document.createElement('div');
  el.className = 'ui-toast' + (error ? ' error' : '');
  el.textContent = String(message || '');
  document.body.appendChild(el);
  setTimeout(() => el.remove(), 4200);
}

async function importSessionsFile(file, merge = true) {
  const text = await file.text();
  const parsed = JSON.parse(text);
  const isHar = !!parsed?.log?.entries;
  const url = isHar
    ? `/admin/sessions/import/har?merge=${merge ? 'true' : 'false'}`
    : '/admin/sessions/import';
  const body = isHar
    ? parsed
    : {
        sessions: Array.isArray(parsed) ? parsed : parsed?.sessions,
        merge,
      };
  if (!isHar && !Array.isArray(body.sessions)) {
    throw new Error('expected a HAR file, a JSON session array, or {"sessions": [...]}');
  }
  const res = await fetch(url, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw new Error(await res.text());
  return res.json();
}

async function loadRuntimePart(label, url, parse) {
  try {
    const res = await fetch(url);
    if (res.status === 401) {
      // Admin token is required but not present — redirect to the login page.
      // Preserve the current URL so the user lands back here after signing in.
      const next = encodeURIComponent(window.location.pathname + window.location.search);
      window.location.href = `/login?next=${next}`;
      return { label, value: null, error: null };
    }
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const value = parse ? await parse(res) : await res.json();
    return { label, value, error: null };
  } catch (err) {
    return { label, value: null, error: err?.message || 'unavailable' };
  }
}

function normalizeWorkspaceMethods(methods) {
  const allowed = new Set(METHODS);
  const picked = new Set((methods || []).map(m => String(m).toUpperCase()).filter(m => allowed.has(m)));
  return METHODS.filter(m => picked.has(m));
}

function normalizeWorkspaceStatusBuckets(buckets) {
  const allowed = new Set(STATUS_BUCKETS);
  const picked = new Set((buckets || []).map(b => String(b)).filter(b => allowed.has(b)));
  return STATUS_BUCKETS.filter(b => picked.has(b));
}

function activeSelection(values, allValues) {
  return values.length > 0 && values.length < allValues.length ? values : [];
}

function normalizeWorkspaceSort(sort) {
  const key = sort?.key === 'reqSize' ? 'size' : sort?.key;
  return SORT_VALUES[key] ? { key, dir: sort.dir === 'asc' ? 'asc' : 'desc' } : DEFAULT_SORT;
}

function workspaceViewSnapshot({ activeRail, search, regexMode, methodFilter, statusFilter, wireFilter, appFilter, hostFocus, hostFilter, sort, viewMode, selectedId }) {
  return {
    active_surface: WORKSPACE_SURFACES.has(activeRail) ? activeRail : 'sessions',
    sessions_view: {
      query: search || '',
      regex: !!regexMode,
      methods: methodFilter.size === 0 ? METHODS : METHODS.filter(m => methodFilter.has(m)),
      status_buckets: statusFilter.size === 0 ? STATUS_BUCKETS : STATUS_BUCKETS.filter(b => statusFilter.has(b)),
      wire_filter: wireFilter ? [...wireFilter] : [],
      app_filter: appFilter ? [...appFilter] : [],
      host_focus: Array.isArray(hostFocus) ? hostFocus : [],
      host_filter: hostFilter || null,
      sort: normalizeWorkspaceSort(sort),
      view_mode: viewMode === 'structure' ? 'structure' : 'sequence',
      selected_session_id: selectedId || null,
    },
  };
}

function workspaceSnapshotFromState(workspace) {
  const view = workspace?.sessions_view || {};
  const methods = normalizeWorkspaceMethods(view.methods);
  const statusBuckets = normalizeWorkspaceStatusBuckets(view.status_buckets);
  return {
    active_surface: WORKSPACE_SURFACES.has(workspace?.active_surface) ? workspace.active_surface : 'sessions',
    sessions_view: {
      query: view.query || '',
      regex: !!view.regex,
      methods: activeSelection(methods, METHODS),
      status_buckets: activeSelection(statusBuckets, STATUS_BUCKETS),
      wire_filter: Array.isArray(view.wire_filter) ? view.wire_filter : [],
      app_filter: Array.isArray(view.app_filter) ? view.app_filter : [],
      host_focus: Array.isArray(view.host_focus) ? view.host_focus : [],
      host_filter: view.host_filter || null,
      sort: normalizeWorkspaceSort(view.sort),
      view_mode: view.view_mode === 'structure' ? 'structure' : 'sequence',
      selected_session_id: view.selected_session_id || null,
    },
  };
}

/**
 * The request for the sessions that match what the list is filtered by. The server
 * sorts too, as it holds more sessions than the list may show.
 */
function sessionListUrl({ search, regexMode, methodFilter, statusFilter, hostFocus, hostFilter, sort }, since) {
  const params = new URLSearchParams({ limit: String(SESSION_LIST_LIMIT), sort_key: sort.key, sort_dir: sort.dir });
  if (search.trim()) params.set('q', search);
  if (regexMode) params.set('regex', 'true');
  if (methodFilter.size > 0) params.set('methods', [...methodFilter].join(','));
  if (statusFilter.size > 0) params.set('status_buckets', [...statusFilter].join(','));
  if (hostFocus.length > 0) params.set('host_focus', hostFocus.join(','));
  if (hostFilter) params.set('host_filter', hostFilter);
  if (since) params.set('since', since);
  return `/api/sessions?${params}`;
}

/** The parts of `next` that differ from `prev`, which another tab may have changed since. */
function changedParts(prev, next) {
  const parts = Object.entries(next).filter(([key, value]) => JSON.stringify(value) !== JSON.stringify(prev[key]));
  return Object.fromEntries(parts);
}

const NO_SESSIONS = { total: 0, overview: { status_buckets: {}, hosts: {}, bytes: 0 }, queryError: null };

function App() {
  const [t, setTweak] = useTweaks(TWEAK_DEFAULTS);

  // Apply theme + density + accent at root
  React.useEffect(() => {
    const root = document.documentElement;
    root.dataset.theme = t.theme;
    root.dataset.density = t.density;
    root.style.setProperty('--accent-h', String(t.accentHue));
  }, [t.theme, t.density, t.accentHue]);

  const [sessions, setSessions] = React.useState([]);
  const [selectedId, setSelectedId] = React.useState(null);
  const [search, setSearch] = React.useState('');
  const [methodFilter, setMethodFilter] = React.useState(new Set());
  const [statusFilter, setStatusFilter] = React.useState(new Set());
  const [wireFilter, setWireFilter] = React.useState(new Set());
  const [appFilter, setAppFilter] = React.useState(new Set());
  const [hostFilter, setHostFilter] = React.useState(null);
  const [hostFocus, setHostFocus] = React.useState([]); // pinned hosts shown as chips
  const [liveRefresh, setLiveRefresh] = React.useState(true);
  const [sseConnected, setSseConnected] = React.useState(false);
  // proxyDown becomes true ~4 s after SSE goes offline, to avoid flicker on startup/reconnect.
  const [proxyDown, setProxyDown] = React.useState(false);
  const [sort, setSort] = React.useState(DEFAULT_SORT);
  const [activeRail, setActiveRail] = React.useState('sessions');
  // The tab of the Rules page to open. A new object asks for it again.
  const [rulesTab, setRulesTab] = React.useState(null);
  React.useEffect(() => { if (activeRail !== 'rules') setRulesTab(null); }, [activeRail]);
  const [assistantOpen, setAssistantOpen] = React.useState(false);
  // Once opened, the panel is only hidden, which keeps the chat and what waits for approval.
  const assistantUsed = React.useRef(false);
  assistantUsed.current ||= assistantOpen;
  const [assistantAttachment, setAssistantAttachment] = React.useState(null);
  const [regexMode, setRegexMode] = React.useState(false);
  const [showShortcuts, setShowShortcuts] = React.useState(false);
  const narrow = useNarrowWindow();
  // Two panels side by side need more room than a tablet has.
  const split = narrow ? 'horizontal' : t.split;
  const [tinyViewport, setTinyViewport] = React.useState(false);
  const [viewMode, setViewMode] = React.useState('sequence'); // sequence | structure
  const [bulkSel, setBulkSel] = React.useState(new Set());
  const [comparing, setComparing] = React.useState(null);
  const [showSaved, setShowSaved] = React.useState(false);
  const [createFromTarget, setCreateFromTarget] = React.useState(null); // { action, prefill }
  const [runtime, setRuntime] = React.useState({ config: null, throttle: null, capture: null, socks5: null, caBytes: 0, breakpointHeld: 0, errors: {} });
  const [sessionsError, setSessionsError] = React.useState(null);
  const [sessionMeta, setSessionMeta] = React.useState(NO_SESSIONS);
  const [renderLimit, setRenderLimit] = React.useState(SESSION_RENDER_PAGE_SIZE);
  const [detailById, setDetailById] = React.useState({});
  const [workspaceHydrated, setWorkspaceHydrated] = React.useState(false);
  const mainRef = React.useRef(null);
  const [splitSize, setSplitSize] = React.useState({ detailW: 560, detailH: 360 });
  const listTimeRef = React.useRef(null);     // the server's time of the last session list
  const listQueueRef = React.useRef({ last: Promise.resolve(), waiting: {} });
  const sessionsRef = React.useRef([]);        // always-current sessions array (no stale closure)
  const selectedIdRef = React.useRef(null);    // always-current selectedId
  const viewRef = React.useRef(null);          // always-current filters
  const renderWindowResetKeyRef = React.useRef(null);
  const workspaceSnapshotRef = React.useRef(null);
  const [detailVersion, setDetailVersion] = React.useState(0); // bumped to force detail re-fetch
  // Keep refs in sync on every render (standard "latest-value ref" pattern).
  sessionsRef.current = sessions;
  viewRef.current = { search, regexMode, methodFilter, statusFilter, hostFocus, hostFilter, sort };
  selectedIdRef.current = selectedId;

  const applyWorkspaceState = React.useCallback((workspace) => {
    const snapshot = workspaceSnapshotFromState(workspace);
    const { methods, status_buckets } = snapshot.sessions_view;
    workspaceSnapshotRef.current = {
      ...snapshot,
      sessions_view: {
        ...snapshot.sessions_view,
        methods: methods.length === 0 ? METHODS : methods,
        status_buckets: status_buckets.length === 0 ? STATUS_BUCKETS : status_buckets,
      },
    };
    setActiveRail(snapshot.active_surface);
    const rulesTabHint = workspace?.feature_views?.rules?.tab;
    if (rulesTabHint) setRulesTab({ tab: rulesTabHint });
    setSearch(snapshot.sessions_view.query);
    setRegexMode(snapshot.sessions_view.regex);
    setMethodFilter(new Set(snapshot.sessions_view.methods));
    setStatusFilter(new Set(snapshot.sessions_view.status_buckets));
    setHostFocus(snapshot.sessions_view.host_focus);
    setHostFilter(snapshot.sessions_view.host_filter);
    if (Array.isArray(snapshot.sessions_view.wire_filter)) setWireFilter(new Set(snapshot.sessions_view.wire_filter));
    if (Array.isArray(snapshot.sessions_view.app_filter)) setAppFilter(new Set(snapshot.sessions_view.app_filter));
    setSort(snapshot.sessions_view.sort);
    setViewMode(snapshot.sessions_view.view_mode);
    setSelectedId(snapshot.sessions_view.selected_session_id);
    setWorkspaceHydrated(true);
  }, []);

  const loadWorkspace = React.useCallback(async () => {
    try {
      const res = await fetch('/admin/workspace');
      if (res.status === 401) {
        const next = encodeURIComponent(window.location.pathname + window.location.search);
        window.location.href = `/login?next=${next}`;
        return;
      }
      if (!res.ok) throw new Error(await res.text());
      const data = await res.json();
      applyWorkspaceState(data.workspace);
    } catch (err) {
      console.warn('Failed to load workspace state', err);
      setWorkspaceHydrated(true);
    }
  }, [applyWorkspaceState]);

  React.useEffect(() => {
    loadWorkspace();
  }, [loadWorkspace]);

  const listSessions = React.useCallback(async (since) => {
    const res = await fetch(sessionListUrl(viewRef.current, since));
    if (!res.ok) throw new Error(await res.text());
    const data = await res.json();
    listTimeRef.current = data.as_of;
    setSessionsError(null);
    setSessionMeta({ total: data.total, overview: data.overview, queryError: data.query_error || null });
    return data;
  }, []);

  /**
   * Asks for the session list once at a time. A request that still waits will find
   * the latest changes, so there is never a second one of its kind behind it.
   */
  const queueList = React.useCallback((kind, ask) => {
    const queue = listQueueRef.current;
    return queue.waiting[kind] ??= queue.last = queue.last.then(() => {
      queue.waiting[kind] = null;
      return ask();
    });
  }, []);

  const loadSessions = React.useCallback(() => {
    const load = async () => {
      try {
        const live = (await listSessions()).sessions.map(adaptExchange);
        setSessions(live);
        setSelectedId(prev => live.some(s => s.id === prev) ? prev : null);
        setDetailVersion(v => v + 1);
      } catch (err) {
        console.warn('Failed to load live sessions', err);
        setSessionsError(err);
        setSessionMeta(NO_SESSIONS);
        setSessions([]);
        setSelectedId(null);
      }
    };
    return queueList('load', load);
  }, [listSessions, queueList]);

  const fetchIncremental = React.useCallback(() => {
    const update = async () => {
      // Changes reach the list a moment after they are made.
      const since = new Date(Date.parse(listTimeRef.current) - 2000).toISOString();
      const { sessions: updated, not_matching: hidden, total } = await listSessions(since);
      const rows = new Map(sessionsRef.current.map(s => [s.id, s]));
      hidden.forEach(id => rows.delete(id));
      for (const ex of updated) rows.set(ex.id, adaptExchange(ex, (rows.get(ex.id)?.idx || rows.size + 1) - 1));
      // The oldest sessions make room for new ones once oproxy holds enough, and
      // all are gone after a restart.
      if (rows.size > total) return void loadSessions();
      const changed = [...hidden, ...updated.map(ex => ex.id)];
      if (changed.length === 0) return;
      setDetailById(prev => Object.fromEntries(Object.entries(prev).filter(([id]) => id === selectedIdRef.current || !changed.includes(id))));
      if (changed.includes(selectedIdRef.current)) setDetailVersion(v => v + 1);
      const all = [...rows.values()];
      sessionsRef.current = all.length > SESSION_LIST_LIMIT
        ? sortSessions(all, viewRef.current.sort).slice(0, SESSION_LIST_LIMIT)
        : all;
      setSessions(sessionsRef.current);
    };
    return queueList('update', () => update().catch(err => {
      console.warn('Incremental fetch failed, falling back to full reload', err);
      loadSessions();
    }));
  }, [listSessions, loadSessions, queueList]);

  // A new filter needs a new list. Only typing is worth waiting for.
  const listKey = sessionListUrl(viewRef.current);
  React.useEffect(() => {
    if (!workspaceHydrated) return undefined;
    const timer = setTimeout(loadSessions, listTimeRef.current ? 150 : 0);
    return () => clearTimeout(timer);
  }, [workspaceHydrated, listKey, loadSessions]);

  React.useEffect(() => {
    if (!workspaceHydrated) return undefined;
    const patch = workspaceViewSnapshot({
      activeRail,
      search,
      regexMode,
      methodFilter,
      statusFilter,
      wireFilter,
      appFilter,
      hostFocus,
      hostFilter,
      sort,
      viewMode,
      selectedId,
    });
    const saved = workspaceSnapshotRef.current || { sessions_view: {} };
    const view = changedParts(saved.sessions_view, patch.sessions_view);
    const changes = {
      ...(saved.active_surface !== patch.active_surface && { active_surface: patch.active_surface }),
      ...(Object.keys(view).length > 0 && { sessions_view: view }),
    };
    if (Object.keys(changes).length === 0) return undefined;

    const timer = setTimeout(async () => {
      try {
        const res = await fetch('/admin/workspace', {
          method: 'PATCH',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ patch: changes }),
        });
        if (!res.ok) throw new Error(await res.text());
        workspaceSnapshotRef.current = patch;
      } catch (err) {
        console.warn('Failed to patch workspace state', err);
      }
    }, 250);

    return () => clearTimeout(timer);
  }, [workspaceHydrated, activeRail, search, regexMode, methodFilter, statusFilter, wireFilter, appFilter, hostFocus, hostFilter, sort, viewMode, selectedId]);

  React.useEffect(() => {
    if (!selectedId) return;
    let cancelled = false;
    let retryTimer;
    (async () => {
      try {
        const res = await fetch(`/api/sessions/${encodeURIComponent(selectedId)}`);
        if (!res.ok) throw new Error(await res.text());
        const data = await res.json();
        const summary = sessionsRef.current.find(s => s.id === selectedId);
        const detail = adaptExchange(data.exchange, Math.max(0, (summary?.idx || 1) - 1));
        if (!cancelled) {
          setDetailById(prev => ({
            ...prev,
            [selectedId]: { ...detail, idx: summary?.idx || detail.idx },
          }));
        }
      } catch (err) {
        console.warn('Failed to load session detail', err);
        if (!cancelled) retryTimer = setTimeout(() => setDetailVersion(v => v + 1), 3000);
      }
    })();
    return () => { cancelled = true; clearTimeout(retryTimer); };
  }, [selectedId, detailVersion]);

  const pausedCount = sessions.filter(s => s.paused).length;
  const loadRuntime = React.useCallback(async () => {
    const [config, throttle, capture, socks5, caText, pendingBreakpoints] = await Promise.all([
      loadRuntimePart('config', '/admin/config'),
      loadRuntimePart('throttling', '/admin/throttling'),
      loadRuntimePart('capture filter', '/admin/capture-filter'),
      loadRuntimePart('socks5', '/admin/socks5/status'),
      loadRuntimePart('ca', '/admin/ca', res => res.text()),
      loadRuntimePart('breakpoints_pending', '/admin/breakpoints/pending'),
    ]);
    setRuntime({
      config: config.value,
      throttle: throttle.value,
      capture: capture.value,
      socks5: socks5.value,
      caBytes: caText.value?.length || 0,
      breakpointHeld: Array.isArray(pendingBreakpoints.value) ? pendingBreakpoints.value.length : 0,
      errors: Object.fromEntries(
        [config, throttle, capture, socks5, caText, pendingBreakpoints]
          .filter(part => part.error)
          .map(part => [part.label, part.error]),
      ),
    });
  }, []);

  React.useEffect(() => {
    loadRuntime();
    const id = setInterval(loadRuntime, 5000);
    return () => clearInterval(id);
  }, [loadRuntime, pausedCount]);

  React.useEffect(() => {
    if (!liveRefresh) return;
    let es = null;
    let updateTimer = null;
    let watchdogTimer = null;

    // Waiting for a quiet moment would never show steady traffic.
    const scheduleIncremental = () => {
      updateTimer ??= setTimeout(() => {
        updateTimer = null;
        fetchIncremental();
      }, 150);
    };
    const cancelIncremental = () => {
      clearTimeout(updateTimer);
      updateTimer = null;
    };

    function connect() {
      if (es) { es.close(); es = null; }
      setSseConnected(false);
      es = new EventSource('/api/sessions/stream');
      clearTimeout(watchdogTimer);
      // Server sends keep-alive pings every 15 s; reconnect if silent for 35 s.
      watchdogTimer = setTimeout(() => { setSseConnected(false); connect(); }, 35000);

      es.onopen = () => {
        setSseConnected(true);
        // Whatever happened before the stream opened is not in it.
        if (listTimeRef.current) scheduleIncremental();
      };

      es.onmessage = (e) => {
        setSseConnected(true);
        clearTimeout(watchdogTimer);
        watchdogTimer = setTimeout(() => { setSseConnected(false); connect(); }, 35000);
        try {
          const ev = JSON.parse(e.data);
          if (ev.kind === 'sessions_cleared') {
            cancelIncremental();
            setSessions([]);
            setDetailById({});
            setSelectedId(null);
            setSessionMeta(NO_SESSIONS);
          } else if (ev.kind === 'sessions_imported' || ev.kind === 'reload') {
            cancelIncremental();
            loadSessions();
          } else {
            scheduleIncremental();
          }
        } catch {
          scheduleIncremental();
        }
      };

      es.onerror = () => {
        setSseConnected(false);
        clearTimeout(watchdogTimer);
        if (es) { es.close(); es = null; }
        watchdogTimer = setTimeout(connect, 3000);
      };
    }

    connect();

    return () => {
      cancelIncremental();
      clearTimeout(watchdogTimer);
      if (es) { es.close(); es = null; }
    };
  }, [liveRefresh, fetchIncremental, loadSessions]);

  // Delay showing the proxy-down banner to avoid flicker during startup / brief reconnect.
  React.useEffect(() => {
    if (sseConnected || !liveRefresh) {
      setProxyDown(false);
      return;
    }
    const t = setTimeout(() => setProxyDown(true), 4000);
    return () => clearTimeout(t);
  }, [sseConnected, liveRefresh]);

  const toggleFacet = (value, setter) => {
    setter(prev => {
      if (prev.size === 0) return new Set([value]);
      const next = new Set(prev);
      next.has(value) ? next.delete(value) : next.add(value);
      return next;
    });
  };
  const toggleMethod = (m) => toggleFacet(m, setMethodFilter);
  const toggleStatus = (s) => toggleFacet(s, setStatusFilter);
  const toggleWire = (p) => toggleFacet(p, setWireFilter);
  const toggleApp = (p) => toggleFacet(p, setAppFilter);
  const onSort = (key) => setSort(prev => nextSort(prev, key));

  // host counts (for filter chip)
  const hostCounts = React.useMemo(
    () => Object.entries(sessionMeta.overview.hosts).sort((a, b) => b[1] - a[1]),
    [sessionMeta],
  );

  // The server applies every filter but these two.
  const filtered = React.useMemo(() => {
    const shown = sessions.filter(s =>
      (wireFilter.size === 0 || wireFilter.has(s.wireBucket) || (wireFilter.has('socks') && s.tags.includes('socks5')))
      && (appFilter.size === 0 || appFilter.has(s.appBucket || appBucketOf(s.appProtocol, s)))
    );
    return sortSessions(shown, sort);
  }, [sessions, wireFilter, appFilter, sort]);

  // Value-based keys, not the Set objects themselves — those get rebuilt with
  // new references on every workspace sync even when unchanged, which used to
  // spuriously reset pagination below.
  const methodFilterKey = [...methodFilter].sort().join(',');
  const statusFilterKey = [...statusFilter].sort().join(',');
  const wireFilterKey = [...wireFilter].sort().join(',');
  const appFilterKey = [...appFilter].sort().join(',');
  const hostFocusKey = Array.isArray(hostFocus) ? hostFocus.join('\n') : '';
  const sortKey = `${sort.key}:${sort.dir}`;
  const renderWindowResetKey = JSON.stringify([
    search,
    methodFilterKey,
    statusFilterKey,
    wireFilterKey,
    appFilterKey,
    hostFilter || '',
    hostFocusKey,
    sortKey,
    !!regexMode,
    viewMode,
  ]);

  React.useEffect(() => {
    if (renderWindowResetKeyRef.current === null) {
      renderWindowResetKeyRef.current = renderWindowResetKey;
      return;
    }
    if (renderWindowResetKeyRef.current === renderWindowResetKey) return;
    renderWindowResetKeyRef.current = renderWindowResetKey;
    setRenderLimit(SESSION_RENDER_PAGE_SIZE);
  }, [renderWindowResetKey]);

  const renderedSessions = React.useMemo(
    () => filtered.slice(0, renderLimit),
    [filtered, renderLimit],
  );
  const hiddenSessionCount = Math.max(0, filtered.length - renderedSessions.length);

  const selected = selectedId ? (detailById[selectedId] || sessions.find(s => s.id === selectedId)) : null;
  const hasActiveFilter =
    search.trim().length > 0 ||
    !!hostFilter ||
    (Array.isArray(hostFocus) ? hostFocus.length > 0 : !!hostFocus) ||
    methodFilter.size > 0 ||
    statusFilter.size > 0 ||
    wireFilter.size > 0 ||
    appFilter.size > 0;
  const emptyState = sessionsError
    ? {
        title: 'Session API unavailable.',
        hint: 'Check that oproxy is running, then reload this page.',
      }
    : sessionMeta.queryError
      ? { title: 'The search is not a valid regex.', hint: sessionMeta.queryError.split('\n').at(-1) }
      : hasActiveFilter
        ? {
            title: 'No sessions match the search and filters.',
            hint: `${sessionMeta.total.toLocaleString()} captured in all.`,
            onReset: () => {
              setSearch('');
              setHostFilter(null);
              setHostFocus([]);
              for (const clear of [setMethodFilter, setStatusFilter, setWireFilter, setAppFilter]) clear(new Set());
            },
          }
        : {
            title: 'No sessions captured yet.',
            hint: runtime.capture?.mode === 'allowlist'
              ? 'The capture filter only records the hosts on its list.'
              : 'Send traffic through oproxy to populate this table.',
          };

  // keyboard nav
  React.useEffect(() => {
    const onKey = (e) => {
      const isField = e.target.tagName === 'INPUT' || e.target.tagName === 'TEXTAREA' || e.target.isContentEditable;
      const mod = e.metaKey || e.ctrlKey;

      if (mod && /^[1-9]$/.test(e.key)) {
        const target = RAIL_ITEMS[+e.key - 1]?.key;
        if (target) { e.preventDefault(); setActiveRail(target); return; }
      }
      if (mod && e.key.toLowerCase() === 'd') {
        e.preventDefault();
        setTweak('theme', t.theme === 'dark' ? 'light' : 'dark');
        return;
      }
      if (mod && (e.key.toLowerCase() === 'k' || e.key.toLowerCase() === 'f')) {
        e.preventDefault();
        document.querySelector('.tb-search input')?.focus();
        return;
      }
      if (mod && e.key.toLowerCase() === 'b') {
        e.preventDefault();
        setActiveRail('ca');
        return;
      }
      if (mod && e.key === '/') {
        e.preventDefault();
        setRegexMode(v => !v);
        return;
      }
      if (mod && e.key.toLowerCase() === 'j') {
        e.preventDefault();
        setAssistantOpen(v => !v);
        return;
      }

      // Keys belong to an open dialog or menu before they belong to the page. The
      // one that just closed itself is gone from the page but not from the event.
      const overlay = '.ui-dialog, .context-menu';
      if (isField || e.target.closest?.(overlay) || document.querySelector(overlay)) return;
      const idx = renderedSessions.findIndex(s => s.id === selectedId);
      if (e.key === 'ArrowDown' && idx < renderedSessions.length - 1) { e.preventDefault(); setSelectedId(renderedSessions[idx + 1].id); }
      if (e.key === 'ArrowUp' && idx > 0) { e.preventDefault(); setSelectedId(renderedSessions[idx - 1].id); }
      if (e.key === 'Escape') {
        if (assistantOpen) setAssistantOpen(false);
        else if (showShortcuts) setShowShortcuts(false);
        else setSelectedId(null);
      }
      if (e.key === ' ' && activeRail === 'sessions' && !e.target.closest?.('button, a')) {
        e.preventDefault();
        setLiveRefresh(v => !v);
      }
      if (e.key === '?' && !mod) {
        setShowShortcuts(v => !v);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [renderedSessions, selectedId, t.theme, showShortcuts, activeRail, assistantOpen]);

  const openCreateFrom = React.useCallback((action, prefill) => {
    setCreateFromTarget({ action, prefill });
    if (action === 'mock') {
      setActiveRail('mock');
    } else if (action === 'breakpoint') {
      setActiveRail('breakpoints');
    } else {
      setActiveRail('rules');
      if (action === 'mapremote') setRulesTab({ tab: 'mapremote' });
      else if (action === 'maplocal') setRulesTab({ tab: 'maplocal' });
      else if (action === 'access') setRulesTab({ tab: 'access' });
      else setRulesTab({ tab: 'rules' });
    }
    // Clear after a tick so surfaces see the update then reset.
    setTimeout(() => setCreateFromTarget(null), 500);
  }, []);

  const sessionLocation = React.useCallback((session) => ({
    host: session.host || '',
    path: session.path || '.*',
    methods: session.method && session.method !== '*' && !['CONNECT', 'WS'].includes(session.method)
      ? [session.method]
      : undefined,
    mode: 'glob',
  }), []);

  const createFromSession = React.useCallback((session, action) => {
    if (!session) return;
    const loc = sessionLocation(session);
    const nameBits = [session.displayMethod || session.method, session.host, session.path || '/'].filter(Boolean).join(' ');
    const base = { location: loc, name: `${nameBits}`.trim() };
    const prefix = {
      mock: 'Mock',
      rule: 'Rewrite',
      breakpoint: 'BP',
      mapremote: 'Map Remote',
      maplocal: 'Map Local',
      access: 'Block',
    }[action] || 'Rule';
    const prefill = {
      ...base,
      name: `${prefix} ${base.name}`.trim(),
      _contextAction: action,
    };
    if (action === 'mapremote') prefill.destination = '';
    if (action === 'maplocal') prefill.file_path = '';
    if (action === 'access') prefill.action = 'block';
    openCreateFrom(action, prefill);
  }, [openCreateFrom, sessionLocation]);

  // Create-from-session: keep the legacy event path for any older surface code.
  React.useEffect(() => {
    const handler = (e) => {
      const { action, prefill } = e.detail;
      openCreateFrom(action, prefill);
    };
    window.addEventListener('oproxy:create-from-session', handler);
    return () => window.removeEventListener('oproxy:create-from-session', handler);
  }, [openCreateFrom]);

  const resume = async (id) => {
    const targetId = id || selectedId;
    if (!targetId) return;
    // Optimistically clear paused state; server response will confirm or update.
    setSessions(prev => prev.map(s => s.id === targetId ? {
      ...s, paused: false, tags: s.tags ? s.tags.filter(t => t !== 'bp') : [],
    } : s));
    try {
      await fetch(`/admin/breakpoints/pending/${encodeURIComponent(targetId)}/resolve`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ action: 'resume' }),
      });
    } catch {}
  };
  const abort = async (id) => {
    const targetId = id || selectedId;
    if (!targetId) return;
    // Optimistically clear paused state; server response will confirm or update.
    setSessions(prev => prev.map(s => s.id === targetId ? {
      ...s, paused: false, tags: s.tags ? s.tags.filter(t => t !== 'bp') : [],
    } : s));
    try {
      await fetch(`/admin/breakpoints/pending/${encodeURIComponent(targetId)}/resolve`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ action: 'abort' }),
      });
    } catch {}
  };

  /** The session list leaves out bodies, so load them before using one. Says so and
   * returns nothing if that fails. */
  const loadFullSession = async (s) => {
    try {
      const res = await sendJson(`/api/sessions/${encodeURIComponent(s.id)}`, 'GET');
      return adaptExchange((await res.json()).exchange, Math.max(0, (s.idx || 1) - 1));
    } catch (error) {
      showToast(`The request could not be loaded: ${error.message}`, true);
      return null;
    }
  };

  /** Sends a recorded request again. Says why if that is not possible. */
  const replay = async (source) => {
    const bucket = source.appBucket;
    if (bucket === 'tunnel') throw new Error('Tunnel sessions are metadata-only and cannot be replayed from the session page.');
    const request = {
      url: source.url,
      headers: replayableHeaders(source.reqHeadersRaw),
      note: `Replay of ${source.id}`,
      tags: ['replay'],
    };
    if (bucket === 'ws') {
      await sendJson('/admin/forward/websocket', 'POST', { ...request, frames: clientMessages(source) });
    } else {
      await sendJson('/admin/forward', 'POST', {
        ...request,
        ...source.reqCapture,
        kind: bucket === 'grpc' ? 'grpc' : { h3: 'http3', h2: 'http2' }[source.wireBucket] || 'http',
        method: bucket === 'grpc' ? 'POST' : source.method,
      });
    }
  };

  const replaySessions = async (chosen) => {
    const sources = (await Promise.all(chosen.map(loadFullSession))).filter(Boolean);
    if (sources.length === 0) return;
    const incomplete = sources.filter(source => source.incomplete).length;
    if (incomplete > 0 && !await confirmAction(
      `oproxy does not have all of ${sources.length === 1 ? 'this request' : plural(incomplete, 'request')}, so the server would get less than before. Replay anyway?`,
      'Replay',
    )) return;
    const failures = [];
    for (const source of sources) await replay(source).catch(error => failures.push(error.message));
    if (failures.length > 0) {
      showToast(`${failures.length === 1 ? 'Replay failed' : `${failures.length} replays failed`}: ${[...new Set(failures)].join(' ')}`, true);
    }
    await loadSessions();
  };
  const replaySession = s => replaySessions([s]);

  const openSessionInCompose = async (s) => {
    const source = s && await loadFullSession(s);
    if (!source) return;
    const request = sessionToComposeRequest(source);
    if (!request) {
      showToast('Tunnel sessions are metadata-only and cannot be opened in Compose.', true);
      return;
    }
    openInCompose(request);
    setActiveRail('compose');
  };

  const sessionContextLabel = (s) => `${s.displayMethod || s.method} ${s.host || ''} ${s.shownPath || '/'}`.trim();

  const askAssistantAboutSession = (s) => {
    if (!s) return;
    setAssistantAttachment({
      kind: 'session',
      id: s.id,
      label: sessionContextLabel(s),
      surface: 'sessions',
      snapshot: {
        id: s.id,
        method: s.displayMethod || s.method,
        status: s.status || null,
        url: s.shownUrl,
        host: s.host,
        path: s.shownPath,
        query: s.shownQuery,
        app_protocol: s.appProtocol,
        wire_protocol: s.wireProtocol,
        type: s.type,
        tags: s.tags || [],
        paused: !!s.paused,
        pending: !!s.pending,
      },
    });
    setAssistantOpen(true);
  };

  /** Copies a session as `command` (cURL or websocat), `fetch` or `python`. */
  const copySessionAs = async (s, format = 'command', raw = false) => {
    if (raw && !await confirmAction('Copy unredacted request data to the clipboard?', 'Copy')) return;
    const source = await loadFullSession(s);
    if (!source) return;
    let text;
    if (format === 'command') {
      text = raw ? buildRawCurlFromSession(source) : buildCurlFromSession(source);
    } else {
      const res = await fetch(`/api/sessions/${encodeURIComponent(s.id)}/export?format=${format}&raw=${raw}`);
      if (res.ok) text = await res.text();
    }
    if (!text) {
      showToast('This session cannot be copied as code.', true);
      return;
    }
    copyText(text);
    if (source.incomplete) {
      showToast('Copied, but incomplete: oproxy does not have all of the body that was sent.', true);
    } else if (source.reqCapture?.body_encoding) {
      showToast('Copied. This request has a binary body: open Request, switch to Raw and download it as body.bin first.');
    }
  };

  const sessionActions = React.useMemo(() => ({
    askAssistant: askAssistantAboutSession,
    openInCompose: openSessionInCompose,
    replay: replaySession,
    copyAs: copySessionAs,
    copyUrl: (s) => copyText(s.url),
  }), [replaySession, openSessionInCompose]);

  const handleSavedLoaded = async (name) => {
    setDetailById({});
    setSelectedId(null);
    setBulkSel(new Set());
    await loadSessions();
    setActiveRail('sessions');
    setShowSaved(false);
    showToast(`Loaded “${name}”`);
  };

  const handleImportFile = async (file) => {
    if (!file) return;
    try {
      const result = await importSessionsFile(file, true);
      await loadSessions();
      setActiveRail('sessions');
      showToast(`Imported ${result.imported || 0} session${result.imported === 1 ? '' : 's'}`);
    } catch (err) {
      showToast(`Import failed: ${err?.message || err}`, true);
    }
  };

  // Ticked sessions can be cleared or replaced, so count only the ones still here.
  const ticked = sessions.filter(s => bulkSel.has(s.id));
  const replaySelected = async () => {
    await replaySessions(ticked);
    setBulkSel(new Set());
  };
  const startSplitResize = React.useCallback((event) => {
    if (!mainRef.current || activeRail !== 'sessions') return;
    event.preventDefault();
    const rect = mainRef.current.getBoundingClientRect();
    const mode = split;
    document.body.classList.add('resizing-split');
    const clamp = (value, min, max) => Math.min(Math.max(value, min), Math.max(min, max));
    const onMove = (moveEvent) => {
      if (mode === 'vertical') {
        const next = clamp(rect.right - moveEvent.clientX, 360, rect.width - 420);
        setSplitSize(prev => ({ ...prev, detailW: Math.round(next) }));
      } else {
        const next = clamp(rect.bottom - moveEvent.clientY, 260, rect.height - 240);
        setSplitSize(prev => ({ ...prev, detailH: Math.round(next) }));
      }
    };
    const onUp = () => {
      document.body.classList.remove('resizing-split');
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp, { once: true });
    onMove(event);
  }, [activeRail, split]);

  React.useEffect(() => {
    // Defer the initial height check until the viewport settles, debounce resize
    // events, and observe `visualViewport` so transient startup and mobile
    // viewport changes do not trigger the small-window warning.
    // the banner, just a little later.
    let raf1 = 0;
    let raf2 = 0;
    let debounceTimer;
    const measure = () => setTinyViewport(window.innerHeight < 420);
    const debouncedMeasure = () => {
      clearTimeout(debounceTimer);
      debounceTimer = setTimeout(measure, 150);
    };
    raf1 = requestAnimationFrame(() => {
      raf2 = requestAnimationFrame(measure);
    });
    window.addEventListener('resize', debouncedMeasure);
    window.visualViewport?.addEventListener('resize', debouncedMeasure);
    return () => {
      cancelAnimationFrame(raf1);
      cancelAnimationFrame(raf2);
      clearTimeout(debounceTimer);
      window.removeEventListener('resize', debouncedMeasure);
      window.visualViewport?.removeEventListener('resize', debouncedMeasure);
    };
  }, []);

  // The saved workspace replaces what is on screen, and with it anything done before.
  return (
    <div className="app" inert={!workspaceHydrated}>
      <TopBar
        assistantOpen={assistantOpen}
        onAssistant={() => { setAssistantAttachment(null); setAssistantOpen(true); }}
        liveRefresh={liveRefresh} setLiveRefresh={setLiveRefresh}
        search={search} setSearch={setSearch} searchError={sessionMeta.queryError}
        regexMode={regexMode} setRegexMode={setRegexMode}
        theme={t.theme} setTheme={(v) => setTweak('theme', v)}
        onClear={async () => {
          if (!await confirmAction('Clear all captured sessions?', 'Clear', 'danger')) return;
          try { await sendJson('/admin/sessions', 'DELETE'); }
          catch (e) { notifyError(e.message || e); return; }
          setSessions([]);
          setDetailById({});
          setSelectedId(null);
          setSessionMeta(NO_SESSIONS);
        }}
        onShortcuts={() => setShowShortcuts(true)}
        setActiveRail={setActiveRail}
        activeRail={activeRail}
        sessions={sessions}
        onImportFile={handleImportFile}
        onSaved={() => setShowSaved(true)}
      />

      <div className="body">
        {tinyViewport && (
          <div className="warn-strip" style={{ margin: 8, gridColumn: '1 / -1', alignSelf: 'start' }}>
            Window height is very small. Enlarge the app window and press <code>Ctrl+0</code> to reset zoom.
          </div>
        )}
        {proxyDown && (
          <div className="proxy-down-banner" style={{ gridColumn: '1 / -1', alignSelf: 'start' }}>
            <span className="dot" />
            Proxy unreachable — reconnecting…
          </div>
        )}
        <LeftRail active={activeRail} onChange={setActiveRail} />

        <div
          ref={mainRef}
          className="main"
          data-split={split}
          style={{
            '--detail-w': `${splitSize.detailW}px`,
            '--detail-h': `${splitSize.detailH}px`,
          }}
        >
          {activeRail === 'sessions' && (
            <>
              <div className="list-panel">
                <FilterBar
                  methodFilter={methodFilter} toggleMethod={toggleMethod}
                  statusFilter={statusFilter} toggleStatus={toggleStatus}
                  wireFilter={wireFilter} toggleWire={toggleWire}
                  appFilter={appFilter} toggleApp={toggleApp}
                  hostFilter={hostFilter} setHostFilter={setHostFilter}
                  hostFocus={hostFocus} setHostFocus={setHostFocus}
                  hostCounts={hostCounts}
                  shown={filtered.length} total={sessionMeta.total}
                  viewMode={viewMode} setViewMode={setViewMode}
                  sort={sort} onResetSort={() => setSort(DEFAULT_SORT)}
                />
                {ticked.length > 0 && (
                  <div className="bulk-bar">
                    <span><b>{ticked.length}</b> selected</span>
                    <HarExportButton className="btn sm" name="oproxy-selected" getIds={() => ticked.map(s => s.id)}>
                      Export HAR
                    </HarExportButton>
                    <button className="btn sm" onClick={replaySelected}>Replay all</button>
                    <button
                      className="btn sm"
                      disabled={ticked.length !== 2}
                      title={ticked.length === 2 ? 'Show what differs' : 'Select two sessions to compare them'}
                      onClick={() => setComparing(ticked)}
                    >
                      Compare
                    </button>
                    <button className="btn sm ghost" onClick={() => setBulkSel(new Set())}>Clear</button>
                  </div>
                )}
                {viewMode === 'sequence' ? (
                  <SessionsTable
                    sessions={renderedSessions}
                    selectedId={selectedId}
                    onSelect={setSelectedId}
                    sort={sort}
                    onSort={onSort}
                    bulkSel={bulkSel}
                    emptyState={emptyState}
                    sessionActions={sessionActions}
                    onBulkToggle={(id) => setBulkSel(prev => {
                      const n = new Set(prev);
                      n.has(id) ? n.delete(id) : n.add(id);
                      return n;
                    })}
                    onBulkToggleAll={(on) => setBulkSel(on ? new Set(renderedSessions.map(s => s.id)) : new Set())}
                  />
                ) : (
                  <StructureView
                    sessions={renderedSessions}
                    selectedId={selectedId}
                    onSelect={setSelectedId}
                    emptyState={emptyState}
                    sessionActions={sessionActions}
                  />
                )}
                {hiddenSessionCount > 0 && (
                  <div className="page-more">
                    <span>
                      Showing {renderedSessions.length.toLocaleString()} of {filtered.length.toLocaleString()} matching sessions
                    </span>
                    <button className="btn sm" onClick={() => setRenderLimit(v => v + SESSION_RENDER_PAGE_SIZE)}>
                      Show next {Math.min(SESSION_RENDER_PAGE_SIZE, hiddenSessionCount).toLocaleString()}
                    </button>
                  </div>
                )}
              </div>
              <div
                className="divider"
                role="separator"
                aria-orientation={split === 'vertical' ? 'vertical' : 'horizontal'}
                title="Drag to resize request details"
                onPointerDown={startSplitResize}
                onDoubleClick={() => setSplitSize({ detailW: 560, detailH: 360 })}
              />
              <DetailPanel
                session={selected}
                onClose={() => setSelectedId(null)}
                onResume={() => resume(selectedId)}
                onAbort={() => abort(selectedId)}
                onCopyAs={copySessionAs}
                onReplay={replaySession}
                onOpenInCompose={openSessionInCompose}
              />
            </>
          )}
          {activeRail === 'dashboard' && <ProtocolDashboard />}
          {activeRail === 'connections' && <ConnectionsSurface />}
          {activeRail === 'rules' && <RulesSurface createFrom={['rule', 'mapremote', 'maplocal', 'access'].includes(createFromTarget?.action) ? createFromTarget.prefill : null} target={rulesTab} onThrottled={loadRuntime} />}
          {activeRail === 'breakpoints' && (
            <BreakpointsSurface
              sessions={sessions}
              onResume={(id) => { setSelectedId(id); resume(id); }}
              onAbort={(id) => { setSelectedId(id); abort(id); }}
              createFrom={createFromTarget?.action === 'breakpoint' ? createFromTarget.prefill : null}
            />
          )}
          {activeRail === 'inspector' && <InspectorsSurface />}
          {activeRail === 'ca' && <CertSurface />}
          {activeRail === 'compose' && <ComposeSurface />}
          {activeRail === 'mock' && <MockSurface createFrom={createFromTarget?.action === 'mock' ? createFromTarget.prefill : null} />}
          {activeRail === 'lua' && <LuaSurface />}
          {activeRail === 'webhooks' && <WebhooksSurface />}
          {activeRail === 'dns' && <DnsSurface />}
          {activeRail === 'capture' && <CaptureFilterSurface />}
          {activeRail === 'settings' && <SettingsSurface />}
        </div>
      </div>

      <StatusBar overview={sessionMeta.overview} liveRefresh={liveRefresh} sseConnected={sseConnected} t={t} runtime={runtime} setActiveRail={setActiveRail} openThrottling={() => { setActiveRail('rules'); setRulesTab({ tab: 'throttle' }); }} />

      {assistantUsed.current && (
        <div className="assistant-drawer-backdrop" hidden={!assistantOpen} onMouseDown={() => setAssistantOpen(false)}>
          <div className="assistant-drawer" role="dialog" aria-label="Assistant" onMouseDown={e => e.stopPropagation()}
               onKeyDown={e => { if (e.key === 'Escape') setAssistantOpen(false); }}>
            <AssistantSurface
              mode="drawer"
              open={assistantOpen}
              attachment={assistantAttachment}
              onClose={() => setAssistantOpen(false)}
              onRefresh={() => loadSessions()}
              activeSurface={activeRail}
              uiState={{
                sessions_count: sessions.length,
                filtered_sessions_count: filtered.length,
                search,
                regex_mode: regexMode,
                method_filter: [...methodFilter],
                status_filter: [...statusFilter],
                wire_filter: [...wireFilter],
                app_filter: [...appFilter],
                host_focus: hostFocus,
                view_mode: viewMode,
                selected_session_id: assistantAttachment ? null : selectedId,
                selected_session_ignored: !!assistantAttachment,
              }}
              onClearAttachment={() => setAssistantAttachment(null)}
              onWorkspaceChanged={() => {
                loadWorkspace();
                loadSessions();
              }}
            />
          </div>
        </div>
      )}

      <TweaksPanel title="Tweaks">
        <TweakSection title="Appearance">
          <TweakRadio
            label="Theme" value={t.theme}
            options={[{label: 'Dark', value: 'dark'}, {label: 'Light', value: 'light'}]}
            onChange={v => setTweak('theme', v)}
          />
          <TweakRadio
            label="Density" value={t.density}
            options={[
              {label: 'Compact', value: 'compact'},
              {label: 'Default', value: 'default'},
              {label: 'Cozy',    value: 'comfortable'},
            ]}
            onChange={v => setTweak('density', v)}
          />
        </TweakSection>
        <TweakSection title="Accent">
          <div style={{ display: 'flex', gap: 6, padding: '4px 0' }}>
            {ACCENT_OPTIONS.map(a => (
              <button key={a.h}
                onClick={() => setTweak('accentHue', a.h)}
                title={a.label}
                style={{
                  width: 32, height: 32, borderRadius: 6,
                  border: t.accentHue === a.h ? '2px solid var(--text-hi)' : '1px solid var(--border)',
                  background: `oklch(0.78 0.13 ${a.h})`,
                  cursor: 'pointer'
                }}
              />
            ))}
          </div>
        </TweakSection>
        <TweakSection title="Layout">
          <TweakRadio
            label="Split" value={t.split}
            options={[
              {label: 'Side by side', value: 'vertical'},
              {label: 'Top/Bottom',   value: 'horizontal'},
            ]}
            onChange={v => setTweak('split', v)}
          />
        </TweakSection>
      </TweaksPanel>

      {showShortcuts && <ShortcutsModal onClose={() => setShowShortcuts(false)} />}
      {comparing?.length === 2 && <CompareDialog sessions={comparing} onClose={() => setComparing(null)} />}
      {showSaved && (
        <SavedSessionsDialog
          count={sessionMeta.total ?? sessions.length}
          onLoaded={handleSavedLoaded}
          onClose={() => setShowSaved(false)}
        />
      )}
    </div>
  );
}

/* ===== Top bar ===== */
const MOD = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl+';
window.MOD = MOD;

function TopBar({ liveRefresh, setLiveRefresh, search, setSearch, searchError, regexMode, setRegexMode, theme, setTheme, onClear, onShortcuts, setActiveRail, activeRail, sessions, onImportFile, onSaved, assistantOpen, onAssistant }) {
  const importInputRef = React.useRef(null);
  return (
    <div className="topbar">
      <div className="brand">
        <img src="/icons/icon.svg" className="brand-mark" alt="oproxy" draggable="false" />
        <div className="brand-name">oproxy <span className="dim">/ traffic</span></div>
      </div>

      <div className="tb-controls">
        <button
          className={'icon-btn' + (liveRefresh ? ' live-refresh' : '')}
          onClick={() => setLiveRefresh(v => !v)}
          title={liveRefresh ? 'Live refresh on (click to pause) · Space' : 'Live refresh paused (click to resume) · Space'}
          aria-label={liveRefresh ? 'Pause live refresh' : 'Resume live refresh'}
          aria-pressed={liveRefresh}
          style={{ position: 'relative' }}>
          {liveRefresh ? <Icon name="replay" size={14} /> : <Icon name="pause" size={14} />}
        </button>
        <button className="icon-btn" onClick={onClear} title="Clear all sessions" aria-label="Clear all sessions"><Icon name="trash" size={14} /></button>
        <div className="sep" />
        <button
          className="icon-btn"
          onClick={() => importInputRef.current?.click()}
          title="Import HAR or JSON"
          aria-label="Import HAR or JSON"
        >
          <Icon name="upload" size={14} />
        </button>
        <input
          ref={importInputRef}
          type="file"
          accept=".har,.json,application/json"
          aria-label="Import HAR or JSON file"
          style={{ display: 'none' }}
          onChange={async (event) => {
            const file = event.currentTarget.files?.[0];
            event.currentTarget.value = '';
            await onImportFile?.(file);
          }}
        />
        <HarExportButton className="icon-btn" name="oproxy-session" title="Export as HAR" aria-label="Export as HAR">
          <Icon name="download" size={14} />
        </HarExportButton>
        <button className="icon-btn" onClick={onSaved} title="Saved sessions" aria-label="Saved sessions">
          <Icon name="save" size={14} />
        </button>
      </div>

      {activeRail === 'sessions' && (
        <div className="tb-search">
          <span className="ico-left"><Icon name="search" size={14} stroke={1.6} /></span>
          <input
            aria-label={regexMode ? 'Regex filter requests' : 'Filter requests'}
            placeholder={regexMode ? 'Regex filter' : 'Filter requests by method, host, path, status, or tag'}
            value={search}
            aria-invalid={!!searchError}
            title={searchError || 'Words that must all appear. Try host:api, method:post, status:4xx or tag:mock'}
            onChange={e => setSearch(e.target.value)}
          />
          <button className={'regex-toggle' + (regexMode ? ' on' : '')}
                  onClick={() => setRegexMode(v => !v)}
                  title={`Toggle regex search · ${MOD}/`}
                  aria-label="Toggle regex search"
                  aria-pressed={regexMode}>.*</button>
          <span className="ico-right">{MOD}F</span>
        </div>
      )}

      <div className="tb-right">
        <button className="assistant-open" type="button" aria-label="Open assistant" aria-expanded={assistantOpen} onClick={onAssistant}>
          <Icon name="bolt" size={13} stroke={1.8} />
          <span>Assistant</span>
        </button>
        <button className="icon-btn" onClick={() => setActiveRail('rules')} title={`Active rules${railShortcut('rules')}`} aria-label="Open active rules">
          <Icon name="rules" size={14} />
        </button>
        <button className="icon-btn" onClick={() => setActiveRail('breakpoints')} title={`Breakpoints${railShortcut('breakpoints')}`} aria-label="Open breakpoints">
          <Icon name="pauseRail" size={14} />
        </button>
        <button className="icon-btn" onClick={() => setActiveRail('ca')} title={`Root CA · ${MOD}B`} aria-label="Open Root CA">
          <Icon name="cert" size={14} />
        </button>
        <div className="sep" />
        <button className="icon-btn" onClick={onShortcuts} title="Keyboard shortcuts · ?" aria-label="Open keyboard shortcuts">
          <Icon name="layout" size={14} />
        </button>
        <button className="icon-btn" onClick={() => setTheme(theme === 'dark' ? 'light' : 'dark')} title={`Toggle theme · ${MOD}D`} aria-label="Toggle theme">
          {theme === 'dark' ? <Icon name="sun" size={14} /> : <Icon name="moon" size={14} />}
        </button>
      </div>
    </div>
  );
}

/* ===== Left rail ===== */
const RAIL_ITEMS = [
    { key: 'sessions',    icon: 'list',       label: 'Sessions' },
    { key: 'dashboard',   icon: 'chart',     label: 'Dashboard' },
    { key: 'connections', icon: 'layout',     label: 'Connections' },
    { key: 'compose',     icon: 'open',       label: 'Compose' },
    { key: 'rules',       icon: 'rules',      label: 'Rules' },
    { key: 'breakpoints', icon: 'pauseRail',  label: 'Breakpoints' },
    { key: 'mock',        icon: 'shield',     label: 'Mock Server' },
    { key: 'lua',         icon: 'bolt',       label: 'Lua Scripts' },
    { key: 'inspector',   icon: 'inspector',  label: 'Inspectors' },
    { key: 'dns',         icon: 'wifi',       label: 'DNS Override' },
    { key: 'capture',     icon: 'filter',     label: 'Capture Filter' },
    { key: 'webhooks',    icon: 'replay',     label: 'Webhooks' },
    { key: 'ca',          icon: 'cert',       label: 'Root CA' },
];

function railShortcut(key) {
  const place = RAIL_ITEMS.findIndex(item => item.key === key) + 1;
  return place > 0 && place < 10 ? ` · ${MOD}${place}` : '';
}

function LeftRail({ active, onChange }) {
  return (
    <div className="rail">
      {RAIL_ITEMS.map(it => (
        <button key={it.key}
                className={'rail-btn' + (active === it.key ? ' active' : '')}
                onClick={() => onChange(it.key)}
                title={it.label + railShortcut(it.key)}
                aria-label={it.label}>
          <Icon name={it.icon} size={18} stroke={1.5} />
          <span className="label">{it.label}</span>
        </button>
      ))}
      <div className="rail-spacer" />
      <button className={'rail-btn' + (active === 'settings' ? ' active' : '')}
              onClick={() => onChange('settings')}
              title="Settings"
              aria-label="Settings">
        <Icon name="cog" size={18} stroke={1.5} />
        <span className="label">Settings</span>
      </button>
    </div>
  );
}

/* ===== Filter bar ===== */
function FilterBar({ methodFilter, toggleMethod, statusFilter, toggleStatus, wireFilter, toggleWire, appFilter, toggleApp, hostFilter, setHostFilter, hostFocus, setHostFocus, hostCounts, shown, total, viewMode, setViewMode, sort, onResetSort }) {
  const [hostMenuOpen, setHostMenuOpen] = React.useState(false);
  const [hostMenuPos, setHostMenuPos] = React.useState({ top: 0, left: 0 });
  const hostButtonRef = React.useRef(null);
  const addFocus = (h) => setHostFocus(prev => prev.includes(h) ? prev : [...prev, h]);
  const removeFocus = (h) => setHostFocus(prev => prev.filter(x => x !== h));
  const openHostMenu = (event) => {
    event.stopPropagation();
    const rect = hostButtonRef.current?.getBoundingClientRect();
    if (rect) {
      const width = Math.min(360, Math.max(260, window.innerWidth - 24));
      setHostMenuPos({
        top: Math.min(rect.bottom + 6, window.innerHeight - 320),
        left: Math.min(rect.left, window.innerWidth - width - 12),
        width,
      });
    }
    setHostMenuOpen(v => !v);
  };
  React.useEffect(() => {
    if (!hostMenuOpen) return undefined;
    const close = () => setHostMenuOpen(false);
    const onKey = (event) => {
      if (event.key === 'Escape') close();
    };
    window.addEventListener('click', close);
    window.addEventListener('resize', close);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('click', close);
      window.removeEventListener('resize', close);
      window.removeEventListener('keydown', onKey);
    };
  }, [hostMenuOpen]);
  const sortedBy = !isDefaultSort(sort) && SORT_COLUMNS.find(column => column.sortKey === sort.key);
  return (
    <div className="filter-bar">
      <div className="filter-group"><span className="filter-label">Method</span>
      <div className="chip-group">
        {METHODS.map(m => (
          <button key={m} className={'chip' + (methodFilter.has(m) ? ' on' : '')} onClick={() => toggleMethod(m)} aria-pressed={methodFilter.has(m)}>
            {m === 'OTHER' ? 'Other' : m}
          </button>
        ))}
      </div></div>
      <div className="filter-group"><span className="filter-label">Status</span>
      <div className="chip-group">
        <button className={'chip' + (statusFilter.has('1') ? ' on' : '')} data-tone="1xx" onClick={() => toggleStatus('1')} aria-pressed={statusFilter.has('1')}>1xx</button>
        <button className={'chip' + (statusFilter.has('2') ? ' on' : '')} data-tone="2xx" onClick={() => toggleStatus('2')} aria-pressed={statusFilter.has('2')}>2xx</button>
        <button className={'chip' + (statusFilter.has('3') ? ' on' : '')} data-tone="3xx" onClick={() => toggleStatus('3')} aria-pressed={statusFilter.has('3')}>3xx</button>
        <button className={'chip' + (statusFilter.has('4') ? ' on' : '')} data-tone="4xx" onClick={() => toggleStatus('4')} aria-pressed={statusFilter.has('4')}>4xx</button>
        <button className={'chip' + (statusFilter.has('5') ? ' on' : '')} data-tone="5xx" onClick={() => toggleStatus('5')} aria-pressed={statusFilter.has('5')}>5xx</button>
        <button className={'chip' + (statusFilter.has('-') ? ' on' : '')} onClick={() => toggleStatus('-')} aria-pressed={statusFilter.has('-')}>no reply</button>
      </div></div>
      <div className="filter-group"><span className="filter-label">Wire</span>
      <div className="chip-group">
        {PROTO_FILTERS.map(p => (
          <button
            key={p.key}
            className={'chip' + (wireFilter.has(p.key) ? ' on' : '')}
            onClick={() => toggleWire(p.key)}
            aria-pressed={wireFilter.has(p.key)}
            title={p.title}
          >
            {p.label}
          </button>
        ))}
      </div></div>
      <div className="filter-group"><span className="filter-label">App</span>
      <div className="chip-group">
        {APP_FILTERS.map(p => (
          <button
            key={p.key}
            className={'chip' + (appFilter.has(p.key) ? ' on' : '')}
            onClick={() => toggleApp(p.key)}
            aria-pressed={appFilter.has(p.key)}
            title={p.title}
          >
            {p.label}
          </button>
        ))}
      </div></div>

      <div className="host-filter">
        <button ref={hostButtonRef} onClick={openHostMenu} aria-expanded={hostMenuOpen} aria-label="Open focus host menu">
          <Icon name="filter" size={11} stroke={1.8} />
          <span>focus host</span>
          {hostFocus && hostFocus.length > 0 && <span className="count">{hostFocus.length}</span>}
        </button>
        {hostMenuOpen && (
          <div
            className="menu host-menu"
            onClick={(event) => event.stopPropagation()}
            style={{ top: hostMenuPos.top, left: hostMenuPos.left, width: hostMenuPos.width }}
          >
            <div className="item" onClick={() => { setHostFocus([]); setHostFilter(null); setHostMenuOpen(false); }}>
              <span className="menu-label">Show all hosts</span><span className="shortcut">{total}</span>
            </div>
            {hostCounts.length > 0 && <hr />}
            {hostCounts.length === 0 && (
              <div className="item disabled">
                <span className="menu-label">No hosts captured</span>
              </div>
            )}
            {hostCounts.map(([h, n]) => (
              <div key={h} className="item" onClick={() => { addFocus(h); setHostFilter(null); setHostMenuOpen(false); }}>
                <span className="menu-label">{h}</span><span className="shortcut">{n}</span>
              </div>
            ))}
          </div>
        )}
      </div>

      {hostFocus && hostFocus.length > 0 && (
        <div style={{ display: 'inline-flex', gap: 4, marginLeft: 4, flexWrap: 'wrap' }}>
          {hostFocus.map(h => (
            <span key={h} className="focus-chip">
              <span style={{ color: 'var(--text-faint)', marginRight: 2 }}>host:</span>{h}
              <button onClick={() => removeFocus(h)} aria-label={`Remove focus host ${h}`}>×</button>
            </span>
          ))}
        </div>
      )}

      <div className="spacer" />
      {sortedBy && (
        <button onClick={onResetSort}
                title="Show the newest first again"
                aria-label="Show the newest first again"
                style={{ fontFamily: 'var(--font-mono)', fontSize: 11, color: 'var(--accent)', padding: '2px 8px', borderRadius: 4 }}>
          by {sortedBy.label.toLowerCase()} {sort.dir === 'asc' ? '↑' : '↓'} ✕
        </button>
      )}
      {viewMode && (
        <div className="segctl" style={{ marginRight: 8 }}>
          <button className={viewMode === 'sequence' ? 'on' : ''} onClick={() => setViewMode('sequence')}>Sequence</button>
          <button className={viewMode === 'structure' ? 'on' : ''} onClick={() => setViewMode('structure')}>Structure</button>
        </div>
      )}
      <span className="filter-label" style={{ fontFamily: 'var(--font-mono)', textTransform: 'none', letterSpacing: 0, color: 'var(--text-mid)' }}>
        {shown} / {total}
      </span>
    </div>
  );
}

/* ===== Status bar ===== */
function StatusBar({ overview, liveRefresh, sseConnected, t, runtime, setActiveRail, openThrottling }) {
  const cfg = runtime?.config;
  const throttle = runtime?.throttle;
  const runtimeErrors = Object.entries(runtime?.errors || {});
  const bind = cfg ? `${cfg.bind_host || '127.0.0.1'}:${cfg.port || 8080}` : '—';
  const clientProxy = clientProxyAddress(cfg);
  const mitm = cfg ? (cfg.mitm_enabled ? 'on' : 'off') : '—';
  const ca = runtime?.caBytes ? 'ready' : 'unavailable';
  const answered = bucket => overview.status_buckets[bucket] || 0;
  const throttleText = throttle?.enabled
    ? `${throttle.latency_ms || 0} ms · ${throttle.bandwidth_limit_kbps || '∞'} kbps`
    : 'off';
  const copyProxy = () => {
    if (clientProxy !== '—') copyText(clientProxy);
  };
  return (
    <div className="statusbar">
      <div className="group">
        <span className={'dot ' + (!liveRefresh ? 'warn' : sseConnected ? 'ok' : 'err')} />
        <span className="k">LIVE</span>
        <span className="v">{!liveRefresh ? 'paused' : sseConnected ? 'live' : 'offline'}</span>
      </div>
      <button className="group status-action" onClick={copyProxy} title={`Copy client proxy address. Listener bind: ${bind}`}>
        <span className="k">PROXY</span><span className="v">{clientProxy}</span>
      </button>
      <button className="group status-action" onClick={() => setActiveRail?.('ca')} title="Open Root CA">
        <span className="k">MITM</span><span className="v" style={{ color: mitm === 'on' ? 'var(--c-2xx)' : 'var(--text-mid)' }}>{mitm}</span>
      </button>
      <button className="group status-action" onClick={() => setActiveRail?.('ca')} title="Open Root CA">
        <span className="k">CA</span><span className="v">{ca}</span>
      </button>
      <button className="group status-action" onClick={openThrottling} title="Open throttling">
        <span className="k">THROTTLE</span><span className="v">{throttleText}</span>
      </button>
      {['allowlist', 'denylist'].includes(runtime?.capture?.mode) && (
        <button className="group status-action" onClick={() => setActiveRail?.('capture')} title="Some hosts are not recorded. Open Capture Filter">
          <span className="k">CAPTURE</span><span className="v" style={{ color: 'var(--c-4xx)' }}>{runtime.capture.mode}</span>
        </button>
      )}
      {runtimeErrors.length > 0 && (
        <button
          className="group status-action"
          onClick={() => setActiveRail?.('settings')}
          title={`Runtime API degraded: ${runtimeErrors.map(([name, err]) => `${name}: ${err}`).join('; ')}`}
        >
          <span className="k">RUNTIME</span>
          <span className="v" style={{ color: 'var(--c-4xx)' }}>degraded</span>
        </button>
      )}

      <div className="right">
        <div className="group"><span className="k">2xx</span><span className="v" style={{ color: 'var(--c-2xx)' }}>{answered('2')}</span></div>
        <div className="group"><span className="k">3xx</span><span className="v" style={{ color: 'var(--c-3xx)' }}>{answered('3')}</span></div>
        <div className="group"><span className="k">4xx</span><span className="v" style={{ color: 'var(--c-4xx)' }}>{answered('4')}</span></div>
        <div className="group"><span className="k">5xx</span><span className="v" style={{ color: 'var(--c-5xx)' }}>{answered('5')}</span></div>
        <div className="group"><span className="k">HELD</span><span className="v" style={{ color: 'var(--c-paused)' }}>{runtime?.breakpointHeld || 0}</span></div>
        {answered('-') > 0 && <div className="group"><span className="k">NO REPLY</span><span className="v" style={{ color: 'var(--text-low)' }}>{answered('-')}</span></div>}
        <div className="group"><span className="k">BYTES</span><span className="v">{fmtBytes(overview.bytes)}</span></div>
      </div>
    </div>
  );
}

window.App = App;
