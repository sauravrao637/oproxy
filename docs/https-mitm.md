# HTTPS MITM

oproxy can inspect HTTPS traffic by acting as a local certificate authority and generating per-domain certificates during CONNECT handling.

## How CA Generation Works

On startup, oproxy initializes a root CA at `mitm.root_ca_path`.

Default built-in path:

```yaml
mitm:
  enabled: false
  root_ca_path: ./certs
```

The checked-in `configs/default.yaml` sets `mitm.enabled: true`.

CA files:

- `root.crt`
- `root.key`

If both files exist, oproxy loads the existing key and reconstructs the CA certificate. If either is missing, it generates a new CA. On Unix systems, `root.key` is written with owner-only permissions.

Domain certificates are generated on demand and cached in memory, up to 1024 entries.

## Certificate Installation

Download the CA:

```bash
curl http://127.0.0.1:8080/admin/ca -o oproxy-ca.crt
```

Use it with curl:

```bash
curl --cacert oproxy-ca.crt -x http://127.0.0.1:8080 https://example.com
```

On Windows, `curl.exe` also needs `--ssl-revoke-best-effort`. [Why](troubleshooting.md)

Other clients need the proxy and the CA too. `tests/client_tests.py` tries these settings on
Linux with every client below:

| Client | Proxy | Trust |
|---|---|---|
| curl | `https_proxy` | `CURL_CA_BUNDLE` |
| Python Requests | `https_proxy` | `REQUESTS_CA_BUNDLE` |
| Python HTTPX, Go | `https_proxy` | `SSL_CERT_FILE` |
| Node.js 24+ `fetch` | `https_proxy` and `NODE_USE_ENV_PROXY=1` | `NODE_EXTRA_CA_CERTS` |
| Java | `-Dhttps.proxyHost`, `-Dhttps.proxyPort` | `-Djavax.net.ssl.trustStore` and `-Djavax.net.ssl.trustStorePassword` |

For Java, first make a trust store:

```bash
keytool -importcert -noprompt -alias oproxy -file oproxy-ca.crt -keystore oproxy.p12 -storepass changeit
```

Set `http_proxy`, or `-Dhttp.proxyHost` and `-Dhttp.proxyPort`, for `http://` URLs.

## What oproxy reads in a tunnel

Clients open a tunnel with `CONNECT` or through [SOCKS5](socks5.md). oproxy looks at what they
send first:

- TLS, on any port, and plain HTTP/1 are read. Every request has its own session, and all rules
  apply to it.
- Anything else passes through unread. The session shows how much went each way, and only access
  rules, tunnel mocks and tunnel breakpoints apply.

If a client ends the TLS handshake, for example because it does not trust the CA, its tunnel is
recorded with status `499` and the reason.

## Limitations

- HTTPS inspection requires `mitm.enabled: true` or `OPROXY_MITM_ENABLED=true`.
- The client must trust the oproxy CA.
- Certificate-pinned applications may reject the generated certificate.
- Deleting `root.key` or `root.crt` changes the CA and invalidates previously installed trust.
- The CA endpoint returns `404` only if CA initialization is unavailable; runtime initialization normally creates the CA even when MITM is disabled.
- Without MITM, tunnels pass through unread.

## Security Considerations

The CA private key can sign certificates trusted by any client that installed `root.crt`. Protect `root.key`, Docker CA volumes, backups, and exported files.

Remove the oproxy CA from trust stores when you no longer need it. Do not install the CA on devices you do not control.

