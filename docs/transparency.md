# What oproxy changes

With no rules, scripts or breakpoints, both sides should see what they would see without oproxy.
`tests/test_transparency.rs` checks this: it sends random exchanges directly and through oproxy,
and compares what arrives. This page lists all known differences.

## Because it is a proxy

- Headers about one connection are not passed on: `Connection` and what it lists, `Keep-Alive`,
  `Proxy-Authorization`, `Proxy-Connection`, `Upgrade` outside WebSockets.
- Each side has its own connection, so the HTTP version may differ. Connections to servers are
  shared between clients, which breaks logins that belong to a connection, such as NTLM.
- Clients see a certificate from oproxy's own authority when it decrypts HTTPS. Servers with an
  untrusted certificate get a `502`, unless `OPROXY_INSECURE_UPSTREAM` is set.
- A tunnel is confirmed before oproxy has connected to the server. In a tunnel whose server
  speaks first, that takes 0.3 seconds longer.
- The admin token, `x-oproxy-admin-token`, stays here.
- Clients of a proxy ask for full URLs. A request for a bare path, as a server gets it, is taken
  to be for oproxy itself and gets a `404` if there is nothing. It is passed on only if a Map
  Remote rule, a rewrite of the host or a DNS override says where to.

## Because of the libraries

- Requests without `Accept` get `accept: */*`, and replies without `Date` get one.
- Header names become lower case, and their order may change.
- URLs are normalised: `/a/../b` becomes `/b` and `\` becomes `/`. In a path, characters such as
  `{`, `}` and `^` are escaped, and in a query `'` is. URLs that contain a raw `<`, `>`, `"` or a
  byte that is not UTF-8 get a `400`, and those over 64 KB a `414`.
- The text after a status code is the standard one. `103 Early Hints` is dropped, and a `304`
  loses its `Content-Length`.
- oproxy answers `Expect: 100-continue` itself.
- Trailers of an HTTP/1 request pass only if the `Trailer` header announces them, and those of a
  reply only if the client sent `TE: trailers`, as the standard asks.
- Replies with a folded header or a space before its colon, both forbidden today, become a `502`.
- Upgrades to other protocols than WebSocket do not work.
- WebSocket messages pass without compression, and fragments are joined.

## Limits

| What | Limit |
|---|---|
| Headers of a message | 1,024 |
| Size of HTTP/1 headers | about 450 KB for requests, 1 MB for replies |
| Size of HTTP/2 headers | 1 MB |
| WebSocket message | 256 MB |
| Transfer codings | `chunked` only. Others are refused, as nothing would tell the receiver about them |

Bodies have no limit. [`max_body_bytes`](configuration.md#max_body_bytes-and-large-bodies) only
decides how much of them you can see and change.
