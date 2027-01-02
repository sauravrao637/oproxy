# Getting Started

oproxy runs a local proxy and management UI on the same listener. The default UI URL is `http://127.0.0.1:8080`.

## Installation

### Docker

```bash
docker build -t oproxy:latest .
docker run --rm \
  --name oproxy \
  -p 127.0.0.1:8080:8080 \
  -p 127.0.0.1:1080:1080 \
  -p 127.0.0.1:8443:8443/udp \
  -e OPROXY_BIND_HOST=0.0.0.0 \
  -e OPROXY_MITM_ENABLED=true \
  -e OPROXY_HTTP3_ENABLED=true \
  -e OPROXY_HTTP3_PORT=8443 \
  -e OPROXY_ALLOW_REMOTE_ADMIN=true \
  -e OPROXY_ADMIN_TOKEN=change-me-to-a-strong-secret \
  -v oproxy-certs:/app/certs \
  -v oproxy-storage:/app/storage \
  oproxy:latest
```

Open `http://127.0.0.1:8080` and sign in with the token. [Docker](docker.md) explains the
settings.

### Source

```bash
cargo run --release
```

This needs [rustup](https://rustup.rs) and Node.js 22.12+; the first build also builds the UI.
Add `--all-features` for [HTTP/3](docker.md#http3-quic).

If `configs/default.yaml` is present, the source run uses it by default. That checked-in file enables MITM and SOCKS5.

## First Request

Run this in another terminal:

```bash
curl -x http://127.0.0.1:8080 http://example.com
```

Open the Sessions view in the UI. You should see a `GET http://example.com/` capture.

## First HTTPS Capture

Download the generated CA certificate:

```bash
curl http://127.0.0.1:8080/admin/ca -o oproxy-ca.crt
```

Use it with curl:

```bash
curl --cacert oproxy-ca.crt -x http://127.0.0.1:8080 https://example.com
```

On Windows, `curl.exe` also needs `--ssl-revoke-best-effort`. [Why](troubleshooting.md)

For browsers, configure a manual HTTP and HTTPS proxy at `127.0.0.1:8080`, then import the CA from `/admin/ca` into the browser or OS trust store.

## Find Sessions

The search box takes words. A session has to contain all of them, in its address, headers,
trailers, bodies, tags or messages. These look in one place only:

| Search | Finds |
| --- | --- |
| `host:api` | hosts that contain `api` |
| `method:post` | `POST` requests |
| `status:404`, `status:4xx`, `status:pending` | one status, a class, or requests without a reply yet |
| `tag:mock` | tags that contain `mock`; also protocols and what the inspectors found, such as `tag:jwt` |

With `.*` beside the box turned on, it takes one regular expression instead.

Badges beside the path show what happened to a request. Each is a tag, so you can search for it:

| Tag | Meaning |
| --- | --- |
| `rewrite`, `lua`, `edited` | changed by a rule, by a script, or by hand at a breakpoint |
| `map-remote`, `dns-override` | sent to another server or address |
| `mock`, `map-local`, `access-blocked` | answered by oproxy |
| `mitm`, `socks5` | read from a decrypted connection, or came through the SOCKS5 port |
| `replay` | sent by you, again |
| `request-cut`, `response-cut`, `bodies-dropped` | oproxy kept only a part of a body, or none |

A status such as `200 ✕` means that the reply began well and then broke off.

## Export and Share

The download button in the toolbar exports every session as a HAR file. To
export only some, tick them in the list and use **Export HAR** there. Both offer:

- **Redacted**, for sharing. Passwords, tokens and cookies are hidden. Images and
  compressed bodies are left out, because they cannot be checked for secrets.
- **Raw**, for your own use. It holds every body byte for byte, and every secret.

Redaction is best effort, so look through a file before you share it. The upload
button next to it opens HAR files from oproxy, browsers and other tools.

From a script:

```bash
curl http://127.0.0.1:8080/admin/sessions/export/har -o session.har
curl "http://127.0.0.1:8080/admin/sessions/export/har?raw=true" -o session-raw.har
```

Add `&ids=<id>,<id>` to pick sessions, and your admin token if you set one.

To hand over a single request, right-click it and copy it as cURL, Fetch or
Python. Secrets are hidden; the detail panel also offers raw versions.

## Keep and Compare Sessions

Captured sessions live in memory and are gone after a restart. **Saved sessions**
in the toolbar writes them to a file on the machine running oproxy, and loads or
deletes those files. They hold everything, including secrets, so export a
redacted HAR when you want to share.

To see why one request worked and another did not, tick both in the list and
choose **Compare**. Secrets stay hidden until you choose **Raw**, but a token that
changed is still reported as a difference.

From a script, compare with `GET /api/sessions/diff?a=<id>&b=<id>`, adding
`&raw=true` to include secrets.
