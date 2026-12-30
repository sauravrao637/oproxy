# Compose

Compose is the UI surface for creating and replaying manual HTTP requests through `/admin/forward`.

## Creating Requests

Open Compose and create a new tab. A request can include:

- method: `GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `OPTIONS`
- absolute `http://` or `https://` URL
- enabled/disabled header rows
- enabled/disabled query parameter rows
- auth: none, bearer token, or basic auth
- raw body with content type `application/json`, `text/plain`, `text/html`, or `application/xml`

Compose refuses to send URLs that are empty, invalid, non-HTTP(S), or still contain unresolved `{{variables}}`.

Equivalent API call:

```bash
curl -X POST http://127.0.0.1:8080/admin/forward \
  -H 'content-type: application/json' \
  -d '{
    "method": "POST",
    "url": "https://example.com/api",
    "headers": {
      "content-type": "application/json"
    },
    "body": "{\"ok\":true}"
  }'
```

To send a header several times, give it a list of values: `"x-tag": ["a", "b"]`. Recorded
sessions and breakpoints show repeated headers, such as `set-cookie`, the same way.

## Proxy Rules

With **Apply proxy rules** on, which is the default, a request is treated like proxied
traffic: rules, scripts, breakpoints, mocks, throttling and DNS overrides apply to it and
to its response. Compose shows the response as they leave it. In the API, set
`"apply_proxy_rules": false` to send the request exactly as given.

## Binary Bodies

A captured request with a binary body, such as a file upload or a gRPC message,
opens as a read-only attachment. Compose sends it as it was captured, and says so if
oproxy kept only part of it. Use
**Replace with text** to type a new body instead.

In the API, send binary data as base64 and add `"body_encoding": "base64"`.

## Collections

Compose collections are saved in browser local storage under `oproxy.compose.workspace.v1`, which all tabs of the browser share. They are not written to the server `storage_path`.

What you enter under Auth is not saved, because the browser would store it unprotected. The values of headers and variables are, so keep secrets out of them or accept that.

Using UI one can:

- create collections
- rename collections
- save requests into collections
- open saved requests in tabs
- export the Compose workspace JSON as `oproxy-collections.json`


## Variables

Variables are also browser-local. Enabled variables replace `{{name}}` in URLs, headers, params, auth values, and bodies before sending.

Example URL:

```text
https://{{base}}/api/users
```

If `base` is unresolved or disabled, the request is not sent.

## cURL Import and Export

Compose has a cURL button that copies the current request as a cURL command.
Paste a `curl ...` command into the URL field to populate the active request tab.

The parser accepts HTTP and HTTPS URLs. It rejects input that does not start with `curl`.

## Limitations

- Compose sends through the admin API, not through a browser-configured proxy connection.
- Compose collections and variables are per browser profile and admin origin.
- Compose response timing is UI-measured elapsed time, not a full network phase waterfall.
- Admin egress restrictions can block `/admin/forward` when remote admin is enabled.
