# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project aims to
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- Compose, replays and webhooks may reach private addresses while remote admin is on, if you allow
  it under Settings, Private addresses. That takes effect at once, is remembered, and wins over
  `allow_private_admin_egress`. The error that refuses such an address says where to allow it.
- `POST /admin/config/reload` also takes `allow_private_admin_egress`, and remembers what it is given.
- Session details offer the raw view only where the redacted one hides something.
- Replays are sent like requests from Compose: they do not follow redirects, a failed one shows
  up as a failed session, and their method is no longer prefixed with `[REPLAY]`. The `replay`
  tag marks them.
- Rules, mocks, scripts and the upstream proxy are checked when they are saved. Those that
  cannot work are refused with the reason, unless they are off.
- A request for a bare path, as a server gets it, is answered by oproxy unless a rule or a DNS
  override says where to send it. It was sent to its `Host`.
- `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` no longer decide where traffic goes. Set
  `upstream_proxy` instead, which webhooks now use as well.
- Webhooks do not follow redirects, which could lead to addresses that are not allowed.
- New Lua scripts start disabled.
- `POST /admin/webhooks` answers 201 with the new webhook, as the other lists do.
- oproxy does not start with an `upstream_proxy` that it cannot use. It sent traffic directly
  instead, with no more than a line in the log.
- Resolving a breakpoint with an unknown action, or with `modify` and no `context`, is refused.
  It let the request go on unchanged.
- For programs that embed the engine: `ProxyEngineConfig` takes all ports as `bind_ports`, in place
  of `bind_port`.

### Added
- Live streams, such as server-sent events, show up in the session while they are open, and what
  arrived is kept when either side breaks off.
- `oproxy --help` and `oproxy --version`. Options that do not exist are refused, and settings in
  the YAML file that do not exist are named in a warning.
- The session list marks requests that came through the SOCKS5 port, and its SOCKS filter finds them.
- The flow of a session names the Lua scripts that changed it, and what they changed.
- Trailers of replies are part of sessions, and shown under Headers. Search, the comparison of two
  sessions, the Assistant and HAR files have them too.
- A body in Compose can come from a file, which also makes gRPC messages possible.
- The websocat command that Compose copies sends the messages too, if all are single lines of text.
- The session list marks requests that a Map Remote or Map Local rule, a DNS override, a Lua script,
  an access rule or an edit at a breakpoint changed. All of these are tags that you can search for.
- The menu counts the messages that breakpoints hold, and the status of a held reply can be edited.
- Pages are part of the address, so the browser's Back button and bookmarks work.
- The UI opens under `advertised_host`, if remote admin is on and a token is set.

### Removed
- The `otel` feature with `otel_enabled` and `otel_endpoint`. It never exported proxied traffic.

### Security
- Other machines could use the admin API without a token, through a `CONNECT` or SOCKS5 tunnel to
  oproxy's own address, when it listened on `0.0.0.0` or `::`. Such tunnels are refused.
- On Unix, only the user that runs oproxy can read the files that it writes to the storage directory.
  Files from older versions keep their permissions until oproxy writes them again.
- Links to the sign-in page could lead to another site after signing in, such as `/login?next=/\b.test`.
- Secrets of webhooks are hidden while you edit one.
- The Assistant's model could see credentials such as `x-api-key` headers and passwords in JSON
  bodies. Whatever the redacted view hides is now hidden from it too.

### Fixed
- oproxy no longer gets slower once the session list is full.
- Pages with rules follow changes made elsewhere, and a switch no longer undoes them. Edits at a
  breakpoint are kept when the request could not be resolved.
- A reply that breaks off halfway is shown as failed, with the reason, instead of as `200`.
- Bodies of several megabytes open at once. They froze the page for many seconds.
- Columns of the session list make room for the path and its badges instead of hiding them, and the
  arrow keys keep the selected session in view.
- Ctrl+F in the session details finds text there.
- WebSockets that a mock answers end with a closing message.
- The sign-in page no longer shows up for browsers that are signed in.
- Requests to a published port of a container, under a name that oproxy does not know, no longer go
  round in circles until nothing is left to answer others.
- The Test button of Map Remote reaches servers as traffic does, also through DNS overrides.
- Errors name the upstream proxy when it is the one that fails, and say if it wants a password.
- A wrong setting stops oproxy with a plain message instead of a crash report, and a first start
  no longer warns about files that do not exist yet. A default config file that cannot be read stops
  it too, instead of being ignored, and an unknown `log.level` is named in the log.
- Images and other binary files that are uploaded as fixtures keep every byte.
- Deletions, uploads and other changes that fail say so in the UI, and webhooks show why a call
  failed.
- Importing rules leaves out those that are there already.
- Esc closes the Assistant while you type in it.
- The setup guide names the address it was opened at, which helps with containers and other devices.
- Requests that an access rule, a redirect or a block answers are recorded. The capture filter
  decides about them too.
- The session list no longer stands still while traffic is steady, shows new WebSocket messages, and
  drops sessions that are gone after a restart.
- JSON is shown, redacted, beautified and prettified without changing it. Large numbers were
  rounded, `1.0` became `1`, and repeated keys were lost.
- A body that only claims to be JSON, or is nested deeply, no longer stops the page. Secrets that
  sit very deep in JSON are redacted too.
- When a client leaves early, the session keeps the headers and the part of a live stream that
  arrived, and says how much arrived and whether that was more than oproxy keeps. One whose mocked
  reply was dropped at a breakpoint no longer waits forever.
- Redacted HAR files say correctly which bodies are incomplete, also after they were imported and
  exported again. HAR files name the protocol that the client used, instead of always `HTTP/1.1`.
- `abort` in a Lua script with a status that does not exist is recorded as the 403 that clients get.
- An advertised host such as `büro.test` no longer turns HTTPS off, and the certificate also covers
  one that is an IPv6 address in brackets.
- Webhooks are not sent again once private addresses are no longer allowed.
- Replays say why they failed. They ask first if oproxy has only part of the request, and
  Compose and copied commands point it out. A request that cannot be loaded is not sent or copied
  without its body. Binary WebSocket messages are replayed too.
- Sessions whose bodies made room for newer ones say so, also in HAR files, instead of looking empty.
- Replacing the tags of a session keeps those that say its bodies are incomplete.
- Browser tabs with Compose no longer overwrite each other's collections and variables. Compose says
  so when the browser cannot store them, that credentials are not saved, and asks before you leave
  the page with unsaved requests. Ctrl+Enter sends from any field.
- Resume in the breakpoint list sends your edits instead of discarding them.
- Delays of rules count as time in oproxy and not as download time.
- The HTTPS and HTTP/3 listeners have a certificate for their IP addresses.
- Imported requests that never got a reply are not called pending. The filter for them and for those
  that wait is now named `no reply`.
- HAR files of browsers show protocols and sizes as in oproxy's own sessions. Only requests that
  were read out of a TLS connection are marked MITM.
- The page and the startup message for other machines say what the web UI needs to open there.
- The setup guide sets `NODE_EXTRA_CA_CERTS` before Node starts, where it works.
- The docs name the addresses at which oproxy in Docker reaches the protocol fixtures.
- Mock call counts update while you look at them, and mock names have room in small windows.
- The list of shortcuts no longer names Ctrl+T and Ctrl+W, which browsers keep for themselves.
- Requests that lead back to oproxy are found by address, on all of its ports. Names such as
  `localhost.` or that of the machine sent them round in circles, and so did WebSockets.
- A Map Local directory answers 502 when it has no file for a request, as documented. The request
  went to the real server.
- Messages may have 1,024 headers. More than 100 gave a 502 or 431.
- Bodies with a transfer coding besides `chunked` are refused instead of arriving without the
  header that names it.
- Certificates have the key usages that Apple's systems require of servers.
- Access rules apply to SOCKS5 and `CONNECT` tunnels and to WebSockets. They could be bypassed.
- Plain HTTP and WebSockets inside tunnels are read, and TLS is found on any port. Tunnels that
  stay unread are recorded as such, for `CONNECT` as well as SOCKS5.
- A client in a tunnel that never finishes its first request no longer fills the memory.
- An upstream proxy without a scheme, such as `proxy.test:3128`, is used as an HTTP proxy.
- Tunnel mocks apply to `CONNECT`, and tunnel breakpoints hold connections.
- WebSockets that do not open are recorded with the server's reply or the reason, and `wss://`
  servers are trusted like any other, which includes `OPROXY_INSECURE_UPSTREAM`.
- A client that says nothing hears when the server cannot be reached or hangs up. Slow clients
  no longer cause a second connection, and requests that arrive in pieces are read.
- A shutdown no longer waits for tunnels that are still opening.
- `Proxy-Authorization` no longer reaches servers, also when an imported session is replayed.
- A DNS override for an IP address keeps that address in the certificate check.
- A rule that sets a wrong `Content-Length` no longer breaks the request or the reply.
- When rules change the reply to a failed request, the client gets what the session shows.
- A client that rejects oproxy's certificate shows up as a failed session.
- Requests to `https://` servers over HTTP/3 reach them over TLS.
- New clients are no longer refused while idle connections could make room, which happened when
  many connected at once.
- A request whose client gives up at a breakpoint no longer stays on hold.
- gRPC clients accept mocked replies with messages. The status now follows them in the trailers.
- Editing a mock keeps all of its headers, frames, messages, delays and binary payloads. A header
  such as `Set-Cookie` may repeat, and messages may be large.
- Output and errors of Lua scripts show up below the script, and code that is not saved yet
  is kept while you look at another script or page.
- Dialogs ask before Esc or a click beside them discards what you typed, and stay open when
  saving fails.
- The scheme in a rule matches replies and WebSockets, host names match in any case, and a host
  in a rule may include a port.
- Session list
  - Every method is listed. The method filter has `Other` for the rare ones.
  - Rows leave the list when they stop matching a filter, and new ones arrive whatever the
    browser's clock says. Each browser tab keeps its own filters.
  - Counts include the Wire and App filters, and the status bar counts all sessions.
  - The search finds methods, statuses and tags, knows `status:4xx`, ignores case, and says
    when a regex is not valid. Regexes search everything that words do.
  - Columns sort by what they show, now also App, Source and TLS. The newest sessions come first.
  - Closed details stay closed, and open ones follow every change. The structure view works with
    the keyboard.
  - With more sessions than the list shows, sorting covers all of them.
- Compose
  - Open tabs stay open while you use other pages, and closing one with changes asks first.
    A request that is waiting can be cancelled, and collections can be imported.
  - Requests are sent as shown: repeated parameters are kept, a body typed for `POST` is not
    sent with `GET`, credentials may hold any character, and a header that is not valid is
    reported instead of left out.
  - Variables may have dashes in their names or be empty, and unknown ones are pointed out.
  - Replies show images and text in any charset, and their size in bytes. `POST /admin/forward`
    returns `body_encoding` and `size` in place of `is_binary`.
- Assistant
  - Claude models work. They refuse requests that set a `temperature`, which is no longer sent.
  - Closing the panel keeps the chat and the changes that wait for approval.
  - Errors of the provider show once and readable, and no longer cover the Send button. The API
    reports them with status 502.
  - The chat follows new messages. Enter sends, and Shift+Enter starts a new line.
  - A secret in a message is hidden without hiding the rest of the message, and a change that
    would save the hidden text in place of the secret is refused.
  - Asking for latency no longer switches on a saved bandwidth limit, and the reverse.
  - DNS overrides may point to host names, Map Remote rules need no source host, and header
    values may be numbers or `true`. Cards show the address of DNS overrides.
  - Providers at `[::1]` need no API key.
- Rules
  - Conditions on the protocol and the body look at replies as well, so `SSE`, `Binary` and `Stream`
    match. GraphQL calls sent as JSON count as GraphQL and as JSON, and `HTTP` covers all but gRPC.
    Requests from Compose are recognised the same way.
  - `Set query param` encodes `&`, `=`, `#`, `+` and spaces. `Replace body` works in texts with
    other charsets than UTF-8, leaves all other bytes alone, and may look for bytes.
  - `Show disabled` works on every tab. Throttling is marked on only when it is applied, and
    choices that are not applied yet are kept.
- Other pages
  - DNS overrides are checked: hosts are plain names, addresses are IP addresses or names. Adding
    a host twice no longer replaces the first entry, and a host can be renamed. Names may end in
    a dot.
  - Globs in the capture filter work. An allowlist says what it leaves out, on its page and in the
    status bar, and the example host is gone, which could hide all traffic by accident.
  - Webhooks show when they were last called and what the receiver answered.
  - Settings hide the password of the upstream proxy.
  - The setup guide no longer sends other devices to an address where oproxy does not listen.
  - Addresses that oproxy does not have answer with 404, not with a proxy loop error.
  - The theme and other display options are remembered.
  - Forms stay open when what they hold is refused, and a double click saves once.
  - The UI fits tablets and phones.
- Session details
  - Sizes are those of the body that is shown. Compression is listed with the size on the wire,
    and replies to `HEAD` count as empty.
  - Timings add up to the total. Time spent in rules and at breakpoints has its own bar.
  - gRPC calls that failed look failed, WebSockets show their size, duration and the time of each
    frame, and GraphQL batches and the text of each query are shown. The operation that
    `operationName` chooses is the one named.
  - `Show raw` applies to the open session only, and the redacted view writes `[redacted]` like
    exports do.
  - The client's address is no longer called the remote address.
- `alt-svc` is only sent to clients that use oproxy as a server. Browsers that use it as their
  proxy would have looked for HTTP/3 at the site itself.
- Pasted cURL commands keep `-u`, `-b`, `-G`, `--json`, `--url`, `--data-urlencode` and every
  `-d`. Commands copied from a browser for bash or the Windows prompt work too. What cannot be
  imported, such as files, is named. Headers given with `-H` win over those of other options.
- Copied cURL commands work for `HEAD`, also with a body, compressed replies and brackets in the address, and
  copied websocat commands run.
- Imported HAR files keep WebSocket messages, and requests a browser blocked are no longer
  shown as pending or found as such. HAR exports include WebSocket messages with their full size.
- Redacted exports also hide a token or cookie that is repeated without `Bearer` or its name.
- `Ctrl`+`1`–`9` opens the pages in the order of the menu.
- With no rule in the way, traffic passes through unchanged:
  - Compressed replies reach the client as the server sent them. Sessions still show them decoded.
  - Bodies of GET and HEAD requests are no longer lost, and uploads keep their `Content-Length`.
  - Replies no longer gain an `Allow` header.
  - Headers that `Connection` names stay between the two sides they are meant for.
- Compressed replies that unpack to more than `max_body_bytes` are passed on instead of
  answered with `413`.
- Sessions of uploads that are too large to hold show their size.
- Replays keep the headers of the reply.
- Compose
  - Saving a request opened from a collection updates it instead of adding a copy, and requests
    with the same name no longer open each other.
  - Saved requests, collections and variables can be deleted.
  - Save and the values of variables are no longer cut off in small windows.
  - Sending a request no longer hides that it has unsaved changes.
  - Switching between HTTP and WebSocket changes the address to match.
- Imports, replays, Compose requests and Map Local fixtures larger than 2 MB are accepted.
- The waterfall in the session list is drawn again, also when some times were not measured.
- Mock Server, Webhooks and DNS Override show their column headings as a row again.
- What you click or type while the UI is still loading is no longer undone.
- Extreme timings in an imported HAR file no longer break its export.

## [0.1.12] - 2026-12-28

### Upgrading
- Building from source needs Node.js 22.12+ with npm. Yarn is no longer used.
- In the API and saved sessions, a header sent several times is now a list of values, and a
  binary body is base64 with `body_encoding`. Files saved by older versions still load, but
  0.1.11 cannot read files that contain such lists.
- On shutdown, requests in progress now get `shutdown_grace_secs` (10 by default) to finish.
- Python 3.13+ and other strict clients accept oproxy's certificates only with a newly created
  root CA. See `docs/troubleshooting.md`. Other clients can keep the one they trust.

### Added
- Compare two sessions, manage saved sessions, and copy a request as Fetch or Python from the UI.
- Raw exports, next to the default ones that hide secrets.
- gRPC results: how a call ended, and each message as it passes.
- `idle_timeout_secs` closes client connections that carry no data. It is off by default.
- `lua_timeout_ms` and `lua_memory_limit_mb` change or lift the limits of Lua scripts.
- `OPROXY_INSECURE_UPSTREAM` guidance for local servers with self-signed certificates.

### Security
- Crafted gRPC frames and compressed replies can no longer crash oproxy or exhaust memory,
  and Lua scripts have a memory limit, 64 MB unless you change it.
- Requests made for a remote admin can no longer reach private addresses written as IPv6.
- Copied cURL, Fetch and Python commands quote everything that came from traffic.
- Secrets are hidden in more places: addresses, WebSocket frames, GraphQL variables, JWT
  claims, XML, private keys, login codes and signed URLs. The log leaves out query strings.
- Sessions can no longer be saved over oproxy's own settings files.
- Vulnerable Rust and UI build dependencies are updated.

### Fixed
- oproxy no longer gets slower once the session list is full.
- Pages with rules follow changes made elsewhere, and a switch no longer undoes them. Edits at a
  breakpoint are kept when the request could not be resolved.
- A reply that breaks off halfway is shown as failed, with the reason, instead of as `200`.
- Bodies of several megabytes open at once. They froze the page for many seconds.
- Columns of the session list make room for the path and its badges instead of hiding them, and the
  arrow keys keep the selected session in view.
- Ctrl+F in the session details finds text there.
- WebSockets that a mock answers end with a closing message.
- The sign-in page no longer shows up for browsers that are signed in.
- Traffic
  - Binary bodies, repeated headers such as `Set-Cookie`, header values that are not UTF-8,
    and gRPC trailers pass through rules, scripts, breakpoints and replays unchanged.
  - Rules that change the method, path, query or body reach the server, also from Compose
    and for chunked and large replies.
  - A server that breaks off mid-reply is reported instead of passed on as complete.
  - DNS overrides keep the host name for TLS and the `Host` header.
- Connections
  - Idle clients can no longer use up all connections and lock everyone else out.
  - Strict clients such as Python 3.13+ accept HTTPS sites opened through oproxy.
  - Slow TLS handshakes no longer hold up other clients of the HTTPS listener.
- Recording
  - Sessions show requests as they were sent, and keep metrics and tags of fast replies.
  - HTTPS sessions show the client address.
- UI
  - Text is readable in both themes, multi-line fields keep their height, and the app fits
    a 1024px window.
  - Timing shows only what was measured, breakpoints show what they match, and the
    Assistant button no longer covers content.
  - The UI opens when Docker publishes it on another port.

## [0.1.11] - 2026-09-17

### Added
- Request flow timelines now capture the proxy lifecycle across network receipt,
  middleware decisions, generated responses, streamed responses, and terminal
  completion status.
- Assistant session context now includes richer provider metadata, markdown
  rendering, and protocol-aware session actions from both the session table and
  structure view.

### Fixed
- oproxy no longer gets slower once the session list is full.
- Pages with rules follow changes made elsewhere, and a switch no longer undoes them. Edits at a
  breakpoint are kept when the request could not be resolved.
- A reply that breaks off halfway is shown as failed, with the reason, instead of as `200`.
- Bodies of several megabytes open at once. They froze the page for many seconds.
- Columns of the session list make room for the path and its badges instead of hiding them, and the
  arrow keys keep the selected session in view.
- Ctrl+F in the session details finds text there.
- WebSockets that a mock answers end with a closing message.
- The sign-in page no longer shows up for browsers that are signed in.
- Response recording now reflects the actual terminal response status after
  response middleware, generated proxy responses, and encoded-response size
  failures instead of preserving stale upstream-only statuses.
- Oversized encoded responses that fail normalization are recorded as terminal
  `413 Payload Too Large` exchanges while still showing the upstream network
  response in the request flow.

## [0.1.10] - 2026-07-15

### Added
- Tags for mocked/replayed/rewritten sessions and actionable upstream-error response bodies.
- Configurable large-response streaming threshold (`OPROXY_STREAM_THRESHOLD_BYTES`) and a
  consolidated startup security posture banner.
- `OPROXY_ADVERTISED_HOST` override for the setup wizard behind reverse proxies/containers.
- Soak/load test harness (`make soak-test`) and a `cargo xtask` crate for repo automation
  (setup, UI build, release-version and dist checks).

### Fixed
- oproxy no longer gets slower once the session list is full.
- Pages with rules follow changes made elsewhere, and a switch no longer undoes them. Edits at a
  breakpoint are kept when the request could not be resolved.
- A reply that breaks off halfway is shown as failed, with the reason, instead of as `200`.
- Bodies of several megabytes open at once. They froze the page for many seconds.
- Columns of the session list make room for the path and its badges instead of hiding them, and the
  arrow keys keep the selected session in view.
- Ctrl+F in the session details finds text there.
- WebSockets that a mock answers end with a closing message.
- The sign-in page no longer shows up for browsers that are signed in.
- Streamed responses are now recorded, and oversized uploads are streamed instead of
  rejected with 413.
- MITM'd WebSocket upgrades route through the upgrade-aware handler; MITM cert validity
  windows are capped, and the persisted root CA is reused instead of regenerated on restart.
- Map Local, DNS override, and several other API/config validation papercuts.
- Docker Compose defaults to bridge networking with a healthcheck; loopback Host headers are
  trusted correctly under opt-in remote-admin auth.
- UI: streamed exchanges show a "body not captured" indicator, tiny-viewport detection is
  debounced, and session tag naming matches the UI ("replay"/"rewrite").

## [0.1.9] - 2026-06-15

### Added
- `examples/custom_middleware.rs` and `examples/embed_proxy.rs` showing how to
  write a middleware plugin and embed the proxy engine.
- Doctests on the marquee public APIs (`Middleware`, `HeaderMap`,
  `ProxyEngineConfig`).
- `[lints]` table in `Cargo.toml` so the warning policy is reproducible locally,
  not only in CI.
- Unified `ApiError` type for control-plane handlers.
- Field-scoped session search supporting `tag:`, `host:`, `method:`, and
  `status:` filters.

### Changed
- `ProxyEngine::new` now takes a `ProxyEngineConfig` struct instead of a long
  positional argument list.
- Split `core/engine.rs` into `core/engine/{mod,wire}.rs` and extracted the
  session search grammar into `session/search.rs`.
- Refactored config env-var tests onto an RAII `EnvGuard`, centralising `unsafe`.
- Configuration loading now fails fast when the config file is missing,
  malformed, or contains invalid environment overrides.
- Refactored proxy forwarding, transport lifecycles, runtime construction,
  assistant actions, HAR conversion, Lua execution, and session storage into
  smaller typed components.
- Standardized comments and removed stale implementation-phase wording.

### Removed
- Dead `MiddlewareAction::Pause` variant, the redundant `forward_class`/
  `select_class` helpers, and an unused WebSocket-over-h2 stub.

[Unreleased]: https://github.com/sauravrao637/oproxy/compare/v0.1.12...HEAD
[0.1.12]: https://github.com/sauravrao637/oproxy/compare/v0.1.11...v0.1.12
[0.1.11]: https://github.com/sauravrao637/oproxy/compare/v0.1.10...v0.1.11
[0.1.10]: https://github.com/sauravrao637/oproxy/compare/v0.1.9...v0.1.10
[0.1.9]: https://github.com/sauravrao637/oproxy/compare/v0.1.8...v0.1.9
