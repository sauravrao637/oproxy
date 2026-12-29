# oproxy — Architecture

_Reflects oproxy v0.1.12._

---

## Overview

oproxy is a programmable HTTP/HTTPS proxy. Its design follows a strict separation between three concerns:

1. **Runtime/transport** — assemble services, accept connections, handle CONNECT/SOCKS5/WebSocket tunnels, forward bytes (`runtime/`, `transport/`, `core/engine/`)
2. **Traffic manipulation** — inspect, rewrite, throttle, pause (`middleware/`)
3. **Control plane** — management UI, REST API, persistence (`control_plane.rs`, `control_plane/`, `api/`, `storage.rs`)

New traffic features are added by implementing the `Middleware` trait, without touching the engine.

---

## Component map

```
src/
├── main.rs           — thin Tokio entry point
├── control_plane.rs  — axum router: UI, admin API, proxy dispatch middleware
├── storage.rs        — JSON read/write helpers for persistent state
│
├── runtime/
│   ├── app.rs        — startup orchestration, service assembly, listener loops
│   ├── error.rs      — startup error model
│   ├── listeners.rs  — HTTP/HTTPS listener binding
│   ├── logging.rs    — tracing/log file setup
│   └── shutdown.rs   — ctrl-c/SIGTERM signal handling
│
├── control_plane/
│   ├── auth.rs       — admin auth, CSRF/origin checks, proxy dispatch
│   ├── sessions.rs   — session listing/export/import handlers
│   ├── policy.rs     — routes, throttling, rewrites, capture filter, DNS, map-local
│   ├── breakpoints.rs
│   ├── extensions.rs — plugins, playback, mocks, Lua scripts
│   ├── webhooks.rs
│   ├── settings.rs
│   ├── forward.rs
│   └── metrics.rs
│
├── core/
│   ├── decompression.rs — decoded bodies for rules and people, original ones for clients
│   └── engine/       — ProxyEngine: the way of a request, one module per step
│       ├── mod.rs        — the whole way at a glance
│       ├── in_flight.rs  — InFlight, the exchange that moves through the steps
│       ├── receive.rs    — reads a client's request
│       ├── rules.rs      — runs the middleware chain, answers for rules
│       ├── target.rs     — picks the server and how to reach it
│       ├── send.rs       — sends the request, explains failures
│       ├── reply.rs      — holds or relays the server's reply
│       ├── recording.rs  — completes sessions, also when a client hangs up
│       ├── socks5_sessions.rs — sessions of SOCKS5 tunnels
│       ├── clients.rs    — reqwest clients, with and without DNS overrides
│       ├── upstream_body.rs — reply bodies and trailers
│       └── wire.rs       — header and URL rules of HTTP
│
├── transport/
│   ├── connect.rs    — HTTP CONNECT tunnel recording, DNS override, upstream dial
│   ├── http.rs       — shared HTTP/HTTPS connection service and upgrade dispatch
│   ├── lifecycle.rs  — connection limiting, shutdown watchers, graceful drain
│   ├── socks5.rs     — SOCKS5 handshake and TCP tunnel forwarding
│   ├── socks5_server.rs — SOCKS5 listener orchestration and MITM handoff
│   ├── tls.rs        — MITM TLS accept and per-host certificate serving
│   └── websocket.rs  — ws:// upgrade proxying and optional frame capture
│
├── middleware/
│   ├── mod.rs        — Middleware trait, MiddlewareAction enum, RequestContext/ResponseContext
│   ├── chain.rs      — MiddlewareChain: ordered execution, short-circuit on Stop/Pause
│   └── plugins/
│       ├── routing.rs      — host→destination remapping; artificial latency injection
│       ├── inspection.rs   — records every exchange into SessionManager
│       ├── rewrite.rs      — regex-based header/body rewrite rules
│       ├── modification.rs — static header injection/removal rules
│       └── breakpoints.rs  — pause-and-resume at request or response boundary
│
├── session/mod.rs    — SessionManager: in-memory HashMap, cap-based eviction, save/load
├── certs/mod.rs      — CertificateAuthority: root CA management, per-domain cert generation
├── config/mod.rs     — Config struct, YAML loading, env var overrides
└── api/mod.rs        — ApiHandler: session/rewrite/breakpoint CRUD used by the control plane
```

---

## Request lifecycle

```
Client
  │
  │  Plain HTTP or HTTPS CONNECT
  ▼
runtime::app — listener wiring and hyper accept loop
  │
  ├─ CONNECT? ──────────────────────────────────────────────────────────────────┐
  │                                                                             │
  │  plain HTTP/forward-proxy request                               mitm_enabled?
  ▼                                                                    │       │
proxy_dispatch_layer (axum middleware)                               yes      no
  │                                                                    │       │
  │  Host == localhost?                                       transport::tls  transport::connect
  ├─ no ──→ ProxyEngine::handle_request()                    (TLS accept,     (copy_bidirectional)
  │                                                           serve as HTTP)
  │  yes ──→ axum router (control-plane UI / API)
  │
  ▼
ProxyEngine::handle_request()
  │
  ├─ 1. receive_request        read the head; hold the body up to max_body_bytes
  ├─ 2. apply_request_rules    request middleware in insertion order; may answer itself
  ├─ 3. prepare_upstream       pick the server, apply DNS overrides, strip headers
  ├─ 4. send                   forward with reqwest
  ├─ 5. choose_delivery        hold the reply, or pass it on as it arrives
  ├─ 6. receive_whole / relay  response middleware in reverse order
  └─ 7. record_reply           complete the session
```

A step that ends the exchange early returns `Ended`: a rule answered, or the server could not
be reached. Compose and replay take the same steps, from `control_plane/forward.rs`.

Bodies travel in one of three ways:

- **Held**, up to `max_body_bytes`. Rules can change them.
- **As they arrive**, for live streams and for large or chunked replies that no rule wants.
  Observers keep a copy for the session.
- **Unread**, for uploads over the limit.

Compressed bodies are decoded for rules and for sessions. Unless something changed the reply,
the client gets the bytes that the server sent.

---

## Middleware trait

```rust
#[async_trait]
pub trait Middleware: Send + Sync {
    fn name(&self) -> &str;
    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction;
    async fn on_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction;
}

pub enum MiddlewareAction {
    Continue,       // proceed to next middleware
    StopAndReturn,  // stop chain, return 403 to client
    Pause,          // block until externally resolved (breakpoints)
}
```

`MiddlewareChain` runs `on_request` in insertion order and `on_response` in reverse order, short-circuiting on the first non-`Continue` action.

---

## MITM / TLS interception

```
Client                    oproxy                      Upstream
  │                          │                            │
  │── CONNECT host:443 ──→   │                            │
  │←─ 200 Connection Est. ── │                            │
  │                          │── gen cert for host ──     │
  │── TLS ClientHello ──→    │   (signed by root CA)      │
  │←─ TLS ServerHello ───────│                            │
  │   (oproxy cert)          │                            │
  │                          │                            │
  │── HTTP request ─────→    │── HTTPS request ──────→   │
  │                          │←─ HTTPS response ──────── │
  │←─ HTTP response ─────────│                            │
```

The root CA (`certs/root.crt`) must be trusted by the client. Download it from `GET /admin/ca`. Domain certificates are generated on first use and cached in memory.

---

## Persistence

Runtime state is persisted to JSON files in `storage_path` (default `./storage/`):

| File | Content |
|---|---|
| `rule_sets.json` | Rewrite rule sets |
| `map_remote_rules.json` | Remote mapping rules |
| `map_local_rules.json` | Local file mapping rules |
| `access_rules.json` | Access-control rules |
| `throttle.json` | Throttling configuration |
| `dns_overrides.json` | DNS overrides |
| `breakpoints.json` | Breakpoint rules |
| `capture_filter.json` | Capture-filter configuration |
| `upstream_proxy.json` | Upstream proxy configuration |
| `hot_config.json` | Runtime configuration overrides |
| `lua_scripts.json` | Lua scripts |
| `mock_rules.json` | Mock response rules |
| `webhooks.json` | Webhook configuration |

Save operations use asynchronous same-directory temporary writes followed by rename. The session log remains in memory unless it is explicitly saved.

---

## Configuration resolution order

Highest priority wins:

1. Environment variables (`OPROXY_PORT`, `OPROXY_BIND_HOST`, `OPROXY_MITM_ENABLED`, `OPROXY_STORAGE_PATH`, `OPROXY_LOG_LEVEL`, `OPROXY_LOG_DIR`, `OPROXY_MAX_CONNECTIONS`, `OPROXY_CONNECT_TIMEOUT_SECS`, `OPROXY_HANDSHAKE_TIMEOUT_SECS`, `OPROXY_SHUTDOWN_GRACE_SECS`, `OPROXY_ALLOW_REMOTE_ADMIN`, `OPROXY_ADMIN_TOKEN`, `OPROXY_ALLOW_PRIVATE_ADMIN_EGRESS`, `RUST_LOG`)
2. YAML config file (`OPROXY_CONFIG` env var → `./configs/default.yaml` → built-in defaults)
3. Built-in defaults

---

## Key design decisions

**Host-based proxy dispatch, not path-based**
A forward proxy receives absolute-URI requests (`GET http://api.example.com/ HTTP/1.1`). Axum's router would match `/` and serve the management UI for every proxied request. An axum middleware layer (`proxy_dispatch_layer`) inspects the `Host` header before route matching and short-circuits non-localhost requests directly to `ProxyEngine::handle_request`.
When the listener binds to `0.0.0.0`, remote management UI/API access is still disabled unless `allow_remote_admin` is enabled. This keeps LAN proxy exposure separate from LAN control-plane exposure.
Because this remains a single-port design and Host headers are client-controlled, remote management also requires `admin_token`. Localhost-style management hosts are accepted only for loopback downstream peers.

**Admin egress policy**
When remote management is enabled, admin-initiated outbound requests from `/admin/forward`, replay, and webhooks are blocked from private, loopback, link-local, multicast, and unspecified IP ranges unless `allow_private_admin_egress` is explicitly enabled. This keeps remote admin convenience from becoming a default SSRF primitive.

**Raw hyper accept loop**
CONNECT handling requires access to the raw TCP socket via `hyper::upgrade::on`. Axum's `with_upgrades()` severs the link between the 200-response task and the upgraded socket when routed through middleware. The solution is to bypass axum for upgrade traffic at the connection-service layer: `transport::http::ProxyHttpService` routes CONNECT to `transport::connect::handle_connect`, WebSocket upgrades to `transport::websocket::handle_websocket`, and ordinary requests to the axum app via `.oneshot()`.

**CA always initialised regardless of `mitm_enabled`**
`mitm_enabled` controls only whether CONNECT requests are intercepted. The CA is always started so `GET /admin/ca` works for certificate download even when MITM is off. Users can trust the cert in advance and flip the flag later without restarting.

**Session ID correlation**
`InspectionMiddleware::on_request` assigns `RequestContext.session_id`. The engine passes this in-memory value to the response context so `on_response` can update the exact session under concurrent same-URI traffic.

**Binary body forwarding**
`RequestContext.body` stores the original bytes. Text-oriented middleware uses `body_text` and `set_body_text`, which read and update the same byte buffer. Unmodified binary bodies therefore remain intact.

---

## Current limitations

| Area | Status |
|---|---|
| WebSocket proxying | **Implemented** — plain `ws://` proxied via TCP tunnel in `transport::websocket::handle_websocket()`; `wss://` works via CONNECT tunnel |
| Brotli decompression | **Implemented** — `Content-Encoding: br` decoded using `brotli` crate alongside gzip/deflate |
| Response streaming | **Implemented** — live, chunked and large (`stream_threshold_bytes`) responses pass as they arrive, unless a rule needs the whole body |
| Exact pass-through | Partial — reqwest adds `accept: */*` when a request has none, and normalises URLs (`'` in a query, dot segments). The client hears `100 Continue` from oproxy, not from the server. HTTP/1 messages may have 1,024 headers. Bodies with a transfer coding besides `chunked` are refused, as nothing would tell the receiver about it. `tests/test_transparency.rs` holds everything else |
| Plain HTTP inside CONNECT | **Implemented** — read like any other request while MITM is on, and passed on unread while it is off. Node.js `fetch` sends `http://` URLs this way when it uses a proxy |
| Binary body in middleware | **Implemented** — rewrite rules and Lua scripts work on the bytes, so the rest of a binary body stays as it is |
| Async file I/O | **Implemented** — `save_to_file` / `load_from_file` use `tokio::fs` |
| Session pagination | **Implemented** — `GET /api/sessions?limit=N&offset=M&since=<timestamp>` |
| HTTPS listener | **Implemented** — `https_port` config field (or `OPROXY_HTTPS_PORT` env var); when set, a second TLS listener accepts HTTPS proxy connections; client must trust the CA |
| HTTP/2 downstream | Partial — listener uses hyper's auto builder; HTTP/2 CONNECT and gRPC are covered by `tests/e2e_protocol_test.py`, but extended CONNECT behavior still needs protocol compliance tests |
| Config hot reload | Config is read once at startup; changing the YAML file requires a restart |
| Metrics endpoint | **Implemented** — `GET /admin/metrics` returns aggregate latency/size stats |
| SSE polling | **Implemented** — `GET /api/sessions/stream` (SSE); UI subscribes once and refreshes on each event |
| Session save/load | **Implemented** — `POST /admin/sessions/save` and `POST /admin/sessions/load` |
| Playback | **Implemented** — `POST /admin/playback` sends all recorded requests again, as they were sent; replays are tagged `replay` |
| Map local | **Implemented** — set `map_local` table in `RoutingMiddleware`; serves files from disk instead of forwarding |
| Bandwidth limiting | **Implemented** — `bandwidth_limit_kbps` in throttle config; simulates transfer time via proportional sleep on response body |
