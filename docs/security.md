# Security

oproxy is a local developer proxy. It captures, stores, rewrites, and replays HTTP traffic, so treat its state as sensitive.

## Threat Model

Trust boundary:

- local users who can access the UI/API listener
- clients configured to use oproxy as a proxy
- anyone with access to `storage_path`, `mitm.root_ca_path`, Docker volumes, browser local storage, logs, or exported capture files

Primary risks:

- captured secrets in headers and bodies
- CA private key exposure
- remote administration of proxy controls
- admin-triggered requests to internal networks
- Lua scripts modifying traffic
- webhooks sending captured metadata to another service

## CA Handling

CA files live under `mitm.root_ca_path`, default `./certs`.

The private key is `root.key`. On Unix, oproxy writes it with mode `0600`.

Anyone with this key can create certificates trusted by clients that installed the oproxy CA. Protect:

- `certs/`
- Docker `oproxy-certs` volume
- backups
- copied CA material

If CA material changes, remove the old CA from trust stores and install the new one only where needed.

## Remote Administration Risks

Default built-in bind host is `127.0.0.1`, and `allow_remote_admin` defaults to `false`.

Binding to `0.0.0.0` exposes the proxy listener to the network. With `allow_remote_admin=false`, ordinary LAN Host headers are treated as proxy traffic rather than management traffic. Tunnels do not get around this: `CONNECT` and SOCKS5 clients on other machines are refused when the connection would reach oproxy as a local one.

Everyone who can reach the listener can still use the proxy, also to reach other services on this machine. Set a token as well: it protects the admin API whatever the network looks like.

If you intentionally enable remote admin:

```yaml
bind_host: "0.0.0.0"
allow_remote_admin: true
admin_token: "change-me"
allow_private_admin_egress: false
```

Set a token. The server warns if remote admin is enabled without one.

### Where the token goes

Once a token is set, the UI and API ask everyone for it, also on this machine. They take it as:

- the header `x-oproxy-admin-token: <token>`
- the header `Authorization: Bearer <token>`
- the query parameter `?token=<token>` or `?admin_token=<token>`, which also signs a browser in.
  URLs end up in histories and logs, so prefer a header in scripts.
- the cookie `oproxy_admin_token`, which the login page sets

When remote admin is enabled, `/admin/forward`, playback, and webhooks cannot target private, loopback, link-local, multicast, or unspecified IP ranges unless `allow_private_admin_egress` is true. The switch under Settings, Private addresses, changes this while oproxy runs, and `hot_config.json` in the storage directory remembers it over the config file and the environment.

With an `upstream_proxy`, that proxy looks up the names. oproxy still refuses those that it finds to be private itself, but cannot tell for names that only the proxy knows.

Allow it if you debug services on your own network. Everyone with the admin token can then reach all addresses that oproxy can, including metadata services of cloud providers such as `169.254.169.254`. Since they can also turn it on themselves, the setting guards against accidents and not against people who have the token.

### `allow_remote_admin` and containerized deployments

On bare metal, `Host: 127.0.0.1`/`localhost`/`::1`/`0.0.0.0` requests are only
treated as management traffic when the TCP peer is verifiably loopback - a
remote client cannot get in just by sending a spoofed Host header. Under
Docker's bridge networking with a published port, the container never
observes a genuinely loopback peer for that traffic, even when the request
really is coming from a browser on the same machine (Docker's port-publishing
NAT rewrites the source address). To make the Web UI reachable there anyway,
`allow_remote_admin=true` + a configured `admin_token` extends the same
trust-the-token-not-the-peer model already used for LAN-hostname admin access
to this loopback-family case too: once both are set, a loopback-family Host
header is accepted as management traffic regardless of peer address, and the
token is still required for anything beyond the small public-path allowlist
(`/`, `/login`, `/health`, `/admin/ca`, `/setup`, `/setup/mobile`,
`/admin/setup/network-info`, static assets). Don't enable `allow_remote_admin` without a strong `admin_token`, and
don't publish the port beyond host loopback (`-p 127.0.0.1:8080:8080`, not
`-p 8080:8080`) unless you intend the admin UI to be reachable from the LAN.

## Storage Considerations

Server-side `storage_path` persists rule and control-plane state. Live sessions are in memory unless explicitly saved or exported.

On Unix, only the user that runs oproxy can read the files that it writes there. Files from versions before 0.1.12 keep their permissions until they are written again, so check them with `ls -lR` after an upgrade. On Windows, files have the permissions of their folder.

Sensitive locations:

- `storage_path`
- `mitm.root_ca_path`
- Docker volumes
- browser local storage for Compose collections and variables
- HAR exports
- raw cURL/Fetch/Python exports
- saved session JSON files
- webhook destination logs

Default exports redact common credentials in URLs, headers and text bodies. Compressed and binary bodies cannot be checked, so a redacted HAR leaves them out and says so. Redaction is best effort: review an export before sharing it. Raw exports are intentionally unredacted.

`GET /api/sessions/{id}/export?format=<curl|fetch|python>&raw=true` requests the unredacted snippet, and `GET /admin/sessions/export/har?raw=true` the unredacted HAR; the intuitive `redact=false` is not accepted. `raw` defaults to `false` (redacted) when omitted.

## Lua Scripts

Lua scripts are stored in `lua_scripts.json` and run for each request/response while enabled. New ones start disabled in the UI. While a script that mentions `response` is on, replies are held until they are complete.

The Lua environment removes selected globals such as `io`, `os`, `package`, `require`, `load`, `loadfile`, `dofile`, `debug`, and `coroutine`. Scripts still can modify traffic and abort requests, so only enable scripts you trust.

For each message, a script may run for 500 ms and use 64 MB of memory, plus room for copies of the body. Change this with `lua_timeout_ms` and `lua_memory_limit_mb`, or set either to `0` for no limit.

`log(...)` and `print(...)` write to the output below the script in the UI, where its errors show up with their line. It keeps the last 200 lines of each script, in memory only. `GET /admin/scripts/{id}/output` returns them.

Bodies reach scripts as Lua strings holding the exact bytes, so binary traffic is safe to inspect and passes through unchanged. A body that is too large to hold, or a live stream, is `nil`.

## Webhooks

Webhooks can be configured for `request_captured` and `response_captured`. Payloads include event type, session id, timestamp, request method, URI, and response status if present.

The Webhooks page shows when each one was last called and what the receiver answered. Calls that do not get through are tried three times.

Calls take the upstream proxy if there is one, and do not follow redirects.

If a webhook secret is set, oproxy sends an `x-oproxy-signature` HMAC-SHA256 header over the JSON payload.
