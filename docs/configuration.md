# Configuration

Configuration precedence is:

1. supported environment variables
2. YAML config file from `OPROXY_CONFIG`, or `./configs/default.yaml`
3. built-in defaults

## Supported Options

| YAML field | Environment variable | Built-in default | Checked-in config |
| --- | --- | --- | --- |
| `port` | `OPROXY_PORT` | `8080` | `8080` |
| `bind_host` | `OPROXY_BIND_HOST` | `127.0.0.1` | `127.0.0.1` |
| `mitm.enabled` | `OPROXY_MITM_ENABLED` | `false` | `true` |
| `mitm.root_ca_path` | none | `./certs` | `./certs` |
| `storage_path` | `OPROXY_STORAGE_PATH` | `./storage` | `./storage` |
| `log.level` | `OPROXY_LOG_LEVEL`, `RUST_LOG` | `info` | `info` |
| `log.dir` | `OPROXY_LOG_DIR` | `.` | `.` |
| `log.file` | none | `server.log` | `server.log` |
| `timeout_secs` | none | `30` | `30` |
| `connect_timeout_secs` | `OPROXY_CONNECT_TIMEOUT_SECS` | `0` (never) | `0` |
| `handshake_timeout_secs` | `OPROXY_HANDSHAKE_TIMEOUT_SECS` | `0` (never) | `0` |
| `idle_timeout_secs` | `OPROXY_IDLE_TIMEOUT_SECS` | `0` (never) | `0` |
| `shutdown_grace_secs` | `OPROXY_SHUTDOWN_GRACE_SECS` | `10` | `10` |
| `max_body_bytes` | `OPROXY_MAX_BODY_BYTES` | `10485760` | `10485760` |
| `stream_threshold_bytes` | `OPROXY_STREAM_THRESHOLD_BYTES` | `524288` | `524288` |
| `pool_max_idle_per_host` | none | `10` | `10` |
| `pool_idle_timeout_secs` | none | `30` | `30` |
| `max_sessions` | `OPROXY_MAX_SESSIONS` | `10000` | `10000` |
| `max_retained_body_bytes` | `OPROXY_MAX_RETAINED_BODY_BYTES` | `67108864` | `67108864` |
| `max_connections` | `OPROXY_MAX_CONNECTIONS` | `1024` | `1024` |
| `lua_timeout_ms` | `OPROXY_LUA_TIMEOUT_MS` | `500` | `500` |
| `lua_memory_limit_mb` | `OPROXY_LUA_MEMORY_LIMIT_MB` | `64` | `64` |
| `https_port` | `OPROXY_HTTPS_PORT` | unset | unset |
| `inspect_ws_frames` | `OPROXY_INSPECT_WS_FRAMES` | `true` | `true` by default |
| `allow_remote_admin` | `OPROXY_ALLOW_REMOTE_ADMIN` | `false` | `false` |
| `admin_token` | `OPROXY_ADMIN_TOKEN` | unset | unset |
| `allow_private_admin_egress` | `OPROXY_ALLOW_PRIVATE_ADMIN_EGRESS` | `false` | `false` |
| `upstream_proxy` | none | unset | unset |
| `socks5_port` | `OPROXY_SOCKS5_PORT` | unset | `1080` |
| `map_local_base_path` | `OPROXY_MAP_LOCAL_BASE_PATH` | unset | unset |
| `advertised_host` | `OPROXY_ADVERTISED_HOST` | unset (auto-detect) | unset |
| `http3_enabled` | `OPROXY_HTTP3_ENABLED` | `false` | unset (commented out) |
| `http3_port` | `OPROXY_HTTP3_PORT` | unset | unset (commented out) |
| `update_check` | `OPROXY_UPDATE_CHECK` | `true` | unset |
| none (env-only) | `OPROXY_INSECURE_UPSTREAM` | `0` (verification on) | unset |

Settings, Private addresses in the web UI changes `allow_private_admin_egress` while oproxy runs. The choice is kept in `hot_config.json` and wins over the file and the environment.

Settings in the YAML file that do not exist are named in a warning at startup.

`OPROXY_CONFIG` selects the YAML file itself.

`OPROXY_INSECURE_UPSTREAM` has no YAML field or `Config` struct entry - it's
read directly from the process environment (`1`/`true`/`yes` to disable
upstream TLS certificate verification), independent of the config-file/env
precedence used by everything else in this table. See "TLS verification" in
the [Docker Compose file](../docker-compose.yml) for the tradeoffs.

### Local HTTPS upstreams with untrusted certificates

Upstream certificate verification is enabled by default. An unset or empty value,
`0`, `false`, `no`, or any value other than `1`, `true`, or `yes` keeps verification enabled
(accepted values ignore case and surrounding whitespace). Ordinary HTTPS
upstreams with publicly trusted certificates do not need this option, even
when MITM interception is enabled.

For a local development upstream whose self-signed or private-CA certificate
is not trusted by Oproxy's upstream client, start a dedicated proxy process
from the repository root with this process-scoped override in a POSIX shell:

```sh
OPROXY_INSECURE_UPSTREAM=1 cargo run --release
```

This assumes the [getting-started prerequisites](getting-started.md) and a
local HTTPS server are already in place. With the checked-in default config,
the proxy listens on `127.0.0.1:8080` with MITM enabled. The override disables
upstream TLS certificate verification for both buffered and streaming HTTP
clients throughout that proxy process, not just for your local server.
TLS still encrypts the connection, but certificate verification no longer
authenticates the upstream server, allowing an attacker to impersonate it.
Use this only for controlled development or QA, never for routine or production
traffic. Stop the process when finished and restart with
`OPROXY_INSECURE_UPSTREAM` unset to restore verification, clearing any inherited
or previously exported value. The command above does not export the override
into subsequent commands, but it does not clear an existing exported value either.

Client trust is a separate step: your browser or HTTP client must still trust
Oproxy's MITM CA. Follow the [HTTPS MITM guide](https-mitm.md) to download that
CA and use it with `curl --cacert`; trusting Oproxy's CA on the client does not
make Oproxy trust your upstream's certificate.

The existing [`e2e` and `listeners` QA profiles](../tests/qa-matrix.yaml)
set this override because [`proxy_tester.py`](../tests/proxy_tester.py) creates
local HTTP/2/gRPC TLS fixtures with certificates from a temporary `trustme` CA.
Those fixture certificates are untrusted by the upstream client. These QA
settings are deliberate test exceptions, not production defaults.

`http3_enabled`/`http3_port` only take effect in binaries built with the `http3`
Cargo feature, such as the one in the Docker image.

### Timeouts and shutdown

- `timeout_secs` limits requests that oproxy makes for you, such as Compose and replays,
  from start to finish. `0` waits forever. Proxied traffic has no such limit, so long downloads
  and streams work.
- `connect_timeout_secs` limits connecting a tunnel or WebSocket to its server, and
  `handshake_timeout_secs` the TLS and SOCKS5 handshakes of clients. Both are off by default:
  the operating system gives up on a server that does not answer, and a client may take its
  time. A WebSocket has the sum of both limits to open, if both are set.
- `idle_timeout_secs` closes a client connection once no data has moved in either direction
  for that long. It is off by default: how long to wait is up to the client and the server.
  When you set it, it also applies to tunnels, WebSockets, event streams and requests held at
  a breakpoint. HTTP/3 has its own idle limit.
- When all `max_connections` are in use, the connection that has waited longest for a request
  or is still in its handshake makes room for a new client. Requests in progress are never
  closed for this, so set `idle_timeout_secs` if you share oproxy with clients that may get
  stuck in the middle of one.
- On shutdown, requests in progress get `shutdown_grace_secs` to finish. Live streams and
  tunnels that oproxy does not decrypt close at once. A second Ctrl+C stops without waiting.

### `max_body_bytes` and large bodies

Bodies pass on as they arrive, in both directions, and the session keeps a copy.
`max_body_bytes` limits that copy, never the traffic: a body of 18 MB reaches the other side in
full, and the session shows its first 10 MB. Such a session has a **CUT** badge and the tag
`request-cut` or `response-cut`.

oproxy waits for a complete body only if something you set up needs it:

- a matching rewrite rule replaces text in it;
- a matching breakpoint lets you edit it;
- a Lua script is enabled. Replies are held only if a script mentions `response`;
- a matching mock or Map Local rule answers instead of the server;
- a rule is for GraphQL and a JSON request may be a GraphQL call.

It then passes the body on once it is complete. That is impossible for bodies larger than
`max_body_bytes`, live streams such as `text/event-stream` and newline-delimited JSON, gRPC
replies, and replies that break off. They pass unchanged, and their session has the tag
`request-rules-skipped` or `body-rules-skipped`. Changes to headers and the status still apply.
Scripts find that such a `body` is `nil`: they can set another one, but adding to it fails.
A live upload that announces its length counts as an ordinary one. To change gRPC messages, use
a breakpoint for messages. If you add one during a call that announced its length, it holds the
messages of the next call.
Raise `max_body_bytes` to change larger bodies. A compressed reply counts by its unpacked size.

Breakpoints hold only the head of requests that are chunked or larger than
`stream_threshold_bytes`. Rules can match these by the body mode `stream_bytes`.

### `advertised_host` and the setup wizard in containers

The setup wizard (`/setup`, its QR code, `GET /admin/setup/network-info`)
needs a LAN address that a phone or another machine can actually reach. By
default it auto-detects one by asking the OS which local interface it would
use to reach the internet. Inside a container that reports the container's own
bridge/internal address (e.g. `172.17.0.2`), which nothing outside the
container can reach - there's no way to detect the real host-reachable address
from inside the container's network namespace. Set `advertised_host`
(`OPROXY_ADVERTISED_HOST`) to the address phones/browsers should actually use
(typically the Docker host's LAN IP) to fix this; native and host-networked
deployments don't need it, since auto-detection already returns a reachable
address there. With remote admin and a token, the UI also opens under this name.

### `upstream_proxy`

oproxy connects to servers directly unless you set `upstream_proxy`, in the file or
under Settings. Traffic, Compose, replays and webhooks then go through it, except:

- requests to hosts with a DNS override, which go to the address of the override. Webhooks,
  replays and Compose requests with **Rules** off ignore overrides, so they take the proxy
- tunnels that oproxy passes on without reading them (`CONNECT` and SOCKS5)

oproxy does not start with a value that it cannot use, as traffic would then go out
directly.

It does not follow `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY`, which are often set so that
other programs use oproxy. If one is set and `upstream_proxy` is not, the log says so. Only
the Assistant and the update check, which are not proxied traffic, follow them.

## Example Minimal Config

```yaml
port: 8080
bind_host: "127.0.0.1"
mitm:
  enabled: true
  root_ca_path: ./certs
storage_path: ./storage
```

## Example Full Config

```yaml
port: 8080
bind_host: "127.0.0.1"
allow_remote_admin: false
admin_token:
allow_private_admin_egress: false

mitm:
  enabled: true
  root_ca_path: ./certs

storage_path: ./storage

log:
  level: info
  dir: .
  file: server.log

timeout_secs: 30
connect_timeout_secs: 0
handshake_timeout_secs: 0
idle_timeout_secs: 0
shutdown_grace_secs: 10
max_body_bytes: 10485760
stream_threshold_bytes: 524288
pool_max_idle_per_host: 10
pool_idle_timeout_secs: 30
max_connections: 1024
lua_timeout_ms: 500
lua_memory_limit_mb: 64
https_port:
inspect_ws_frames: true
socks5_port: 1080
max_sessions: 10000
max_retained_body_bytes: 67108864
upstream_proxy:
map_local_base_path: /map-local
```


## Environment Variables

Invalid values for typed configuration environment variables are fatal by design:
with a malformed value (e.g. `OPROXY_PORT=notaport` or `OPROXY_MITM_ENABLED=maybe`),
oproxy says what is wrong and exits with status 1, rather than silently falling
back to a default. It does the same if the config file cannot be read. Only if
`OPROXY_CONFIG` is unset and `./configs/default.yaml` does not exist, it uses the
built-in defaults. In Docker/Compose
the container fails to start; its log then has a line like `oproxy could not
start: Environment variable OPROXY_PORT has invalid value 'notaport': invalid
digit found in string`.

The env-only `OPROXY_INSECURE_UPSTREAM` switch is an exception: values other
than trimmed, case-insensitive `1`, `true`, or `yes` keep verification enabled
without a startup error. See [local HTTPS upstreams](#local-https-upstreams-with-untrusted-certificates)
for its scope and security tradeoffs.

