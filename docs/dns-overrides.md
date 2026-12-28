# DNS Overrides

DNS overrides give chosen hostnames a fixed address, like entries in a hosts file.

## How It Applies

An override changes only the address that oproxy connects to. The URL, the `Host`
header and the TLS name stay the same, so the server answers as it does for the real
name, over HTTP and HTTPS. Sessions and rules show and match the name, not the address.

Overrides apply to proxied requests, WebSockets, CONNECT and SOCKS5 tunnels, and to
Compose. They apply to the final host, so they also cover a host that Map Remote or a
rewrite rule sends a request to.

A server at the new address needs a certificate for the hostname. For a self-signed one,
start oproxy with `OPROXY_INSECURE_UPSTREAM=true`.

## API

- `GET /admin/dns` — returns the current overrides as
  `{"<host>": "<ip>"}` for enabled entries, or
  `{"<host>": {"ip": "<ip>", "enabled": false}}` for disabled ones.
- `POST /admin/dns` — accepts either of two body shapes:
  - A single entry: `{"host": "<host>", "ip": "<ip>", "enabled": true}`
    (`enabled` optional, defaults to `true`). Applied *additively* — only
    that host's entry is added/updated, the rest of the table is untouched.
  - A whole-map replace: `{"<host>": {"ip": "<ip>", "enabled": true}, ...}`
    (or the legacy plain-string form `{"<host>": "<ip>"}`). This **replaces
    the entire table** with exactly what's provided.
- `PUT /admin/dns/{host}` — upserts a single entry for `{host}` from body
  `{"ip": "<ip>", "enabled": true}` (`enabled` optional, defaults to `true`).
  Additive, like the single-entry `POST` shape above.
- `DELETE /admin/dns/{host}` — removes the override for `{host}`.

## Caveats

- Matching is exact on the hostname and ignores case. Wildcards are not supported.
- The address is not checked when it is saved. If it is neither an IP address nor a name
  that resolves, matching requests fail with 502 and say why.
- Overridden hosts are connected to directly, even when an upstream proxy is set, because
  that proxy would look up the name itself.
- Compose skips overrides when **Apply proxy rules** is off.
- Overrides are persisted in `dns_overrides.json` under `storage_path`.
