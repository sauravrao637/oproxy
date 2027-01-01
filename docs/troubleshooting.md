# Troubleshooting

## UI Is Blank

Rebuild the UI, then run from source again:

```bash
cargo xtask build-ui
cargo run --release
```

The first build creates the UI for you. After that, rebuild it when you change
or pull UI sources; `cargo build` warns when the built UI is out of date.

## Browser Traffic Does Not Appear

Check the browser proxy settings:

- HTTP proxy: `127.0.0.1`, port `8080`
- HTTPS proxy: `127.0.0.1`, port `8080`

Try a non-local target:

```bash
curl -x http://127.0.0.1:8080 http://example.com
curl 'http://127.0.0.1:8080/api/sessions?limit=5'
```

Check capture filter:

```bash
curl http://127.0.0.1:8080/admin/capture-filter
```

Allowlist mode records only matching hosts. Denylist mode proxies matching hosts but skips recording.

## HTTPS Fails

Check:

```bash
curl http://127.0.0.1:8080/admin/config
curl http://127.0.0.1:8080/admin/ca -o oproxy-ca.crt
curl --cacert oproxy-ca.crt -x http://127.0.0.1:8080 https://example.com
```

Common causes:

- MITM is disabled.
- The client does not trust the CA from `/admin/ca`.
- The CA volume or `certs` directory changed, so the client trusts an old CA.
- The target app uses certificate pinning.

## HTTPS Fails On Windows With `CERT_TRUST_REVOCATION_STATUS_UNKNOWN`

Windows/Schannel-based clients (`curl.exe`, .NET `HttpClient`, and some other
system components) validate certificate revocation status by default.
oproxy's generated MITM certificates don't carry a CRL Distribution Point or
OCSP URL, so Schannel treats revocation as "required but unavailable" and
rejects the connection with an error like:

```text
schannel: CertGetCertificateChain trust error CERT_TRUST_REVOCATION_STATUS_UNKNOWN
```

This doesn't affect OpenSSL-based clients (curl on Linux/macOS, most
browsers), only Schannel-based ones. Workarounds:

- `curl.exe --ssl-revoke-best-effort --cacert oproxy-ca.crt -x http://127.0.0.1:8080 https://example.com`
- In .NET, disable revocation checking on the `HttpClientHandler`/`SslOptions`
  used for the request (e.g. `CertificateRevocationCheckMode.NoCheck`).

Generated certificates already omit CRL Distribution Points and Authority Information Access extensions. `rcgen` provides no additional flag to declare the absence of revocation information.
Fabricating a CRL/AIA extension that points nowhere would require
hand-built ASN.1/DER (rcgen has no typed API for it) and there's no
evidence it changes Schannel's behavior - Schannel treats "cannot
determine revocation status" as a failure when
`CheckCertificateRevocationList`/equivalent is on, regardless of
whether that's because no extension is present or because an extension
points at an unreachable responder. Other MITM tools (mitmproxy,
Charles) rely on the same absence-based default and document the same
client-side workarounds above rather than adding cert extensions.

## HTTPS Fails With `Missing Authority Key Identifier` Or `does not include key usage`

Strict clients, such as Python 3.13 and later, need fields that oproxy 0.1.11 and older left
out of their certificates. oproxy keeps using the root CA it finds, so create a new one:

1. Stop oproxy, then move `root.crt` and `root.key` out of the `mitm.root_ca_path` folder.
2. Start oproxy. It creates a new root CA.
3. Install the new certificate wherever you trusted the old one, and remove the old one.

Other clients accept the old root CA, so you can skip this if you don't use strict ones.

## Docker UI Is Unreachable

When using `docker run` with port publishing, the process inside the container must bind to `0.0.0.0`:

```bash
docker run --rm \
  -p 127.0.0.1:8080:8080 \
  -e OPROXY_BIND_HOST=0.0.0.0 \
  -e OPROXY_ALLOW_REMOTE_ADMIN=true \
  -e OPROXY_ADMIN_TOKEN=change-me-to-a-strong-secret \
  oproxy:latest
```

The last two settings let the UI open through a published port. Sign in with the token;
[Docker](docker.md) explains why they are needed.

The checked-in Compose file publishes the ports in the same way and has these settings.

## SOCKS5 Is Not Listening

Check:

```bash
curl http://127.0.0.1:8080/admin/socks5/status
```

SOCKS5 is enabled only when `socks5_port` is set (via YAML or the `OPROXY_SOCKS5_PORT` env var, which overrides YAML). The built-in default is disabled; `configs/default.yaml` sets `socks5_port: 1080`.

## Requests Through An Upstream Proxy Fail

- A message about a username and password means that the upstream proxy answered `407`. Put them
  into its address: `http://user:password@proxy.example:3128`.
- oproxy does not follow `HTTP_PROXY` and its like. Set the proxy under
  [`upstream_proxy`](configuration.md#upstream_proxy).

## Compose, Replays Or Webhooks Return 403

When remote admin is enabled, admin-initiated egress to private, loopback, link-local, multicast, and unspecified IP ranges is blocked unless `allow_private_admin_egress` is true.

Turn on Settings, Private addresses. That takes effect at once and stays on after a
restart. See [Security](security.md) for what it opens up.

## Diagnostic Commands

If you set an admin token, all but the first need it, as do the other commands on this page
that read `/admin` or `/api`, except `/admin/ca`. Leave out the header otherwise.

```bash
curl http://127.0.0.1:8080/health
curl -H 'x-oproxy-admin-token: <token>' http://127.0.0.1:8080/admin/config
curl -H 'x-oproxy-admin-token: <token>' http://127.0.0.1:8080/admin/metrics
curl -H 'x-oproxy-admin-token: <token>' http://127.0.0.1:8080/admin/plugins
curl -H 'x-oproxy-admin-token: <token>' http://127.0.0.1:8080/admin/socks5/status
```

`/admin/metrics` has counts and timings of the sessions in memory, and `/admin/plugins` names the
built-in traffic features. Both are for scripts; the UI has no page for them.

Run tests:

```bash
RUSTFLAGS="-D warnings" cargo test
cargo xtask build-ui
```

## A gRPC Conversation Hangs

oproxy passes gRPC messages on as they arrive, except when something may need the
whole request: an enabled Lua script, or a mock, Map Local or replace-body rule
that matches the call. The server then sees nothing until the client has finished
sending, so calls in which both sides take turns time out. Turn off the script or
rule, or narrow its location. Frame breakpoints do not have this effect.
