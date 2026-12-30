use crate::middleware::{RequestContext, body};
use crate::session::Exchange;

// ── Export ────────────────────────────────────────────────────────────────────

fn request_to_export(ex: &Exchange, redact: bool) -> RequestContext {
    let mut req = ex.request.clone();
    if redact {
        req.uri = crate::redaction::redact_text(&req.uri);
        req.headers = crate::redaction::redact_headers(&req.headers);
        let redacted =
            body::lossless_text(&req.body, &req.headers).map(crate::redaction::redact_body_text);
        if let Some(text) = redacted {
            req.set_body_text(text);
        }
    }
    req
}

/// Binary bodies do not fit in a text snippet, so snippets read them from this
/// file. The UI saves the body under the same name.
const BODY_FILE: &str = "body.bin";

enum SnippetBody<'a> {
    Empty,
    Text(&'a str),
    Binary,
}

fn snippet_body(req: &RequestContext) -> SnippetBody<'_> {
    match body::lossless_text(&req.body, &req.headers) {
        Some("") => SnippetBody::Empty,
        Some(text) => SnippetBody::Text(text),
        None => SnippetBody::Binary,
    }
}

pub fn export_as_curl(ex: &Exchange) -> String {
    export_as_curl_with_redaction(ex, true)
}

pub fn export_as_curl_raw(ex: &Exchange) -> String {
    export_as_curl_with_redaction(ex, false)
}

fn export_as_curl_with_redaction(ex: &Exchange, redact: bool) -> String {
    let req = request_to_export(ex, redact);
    let method = match req.method.as_str() {
        "HEAD" if req.body.is_empty() => "--head".to_string(),
        // `--head` allows no body, and `-X HEAD` waits for one in the reply unless
        // told that there is none.
        "HEAD" => "-X HEAD --ignore-content-length -H 'Connection: close'".to_string(),
        method => format!("-X {}", shell_quote(method)),
    };
    let mut parts: Vec<String> = vec![format!("curl {method} {}", shell_quote(&req.uri))];
    if req.headers.contains_key("accept-encoding") {
        parts.push("--compressed".to_string());
    }
    for (k, v) in &req.headers {
        if should_skip_replay_header(k) {
            continue;
        }
        parts.push(format!("-H {}", shell_quote(&format!("{k}: {v}"))));
    }

    match snippet_body(&req) {
        SnippetBody::Empty => {}
        SnippetBody::Text(text) => {
            // `--data` would read a file for a body that starts with `@`.
            parts.push(format!("--data-raw {}", shell_quote(text)));
        }
        SnippetBody::Binary => parts.push(format!("--data-binary '@{BODY_FILE}'")),
    }

    parts.join(" \\\n  ")
}

pub fn export_as_fetch(ex: &Exchange) -> String {
    export_as_fetch_with_redaction(ex, true)
}

pub fn export_as_fetch_raw(ex: &Exchange) -> String {
    export_as_fetch_with_redaction(ex, false)
}

fn export_as_fetch_with_redaction(ex: &Exchange, redact: bool) -> String {
    let req = request_to_export(ex, redact);
    let headers_obj: Vec<String> = req
        .headers
        .iter()
        .filter(|(k, _)| !should_skip_replay_header(k))
        .map(|(k, v)| format!("    {}: {}", js_string(k), js_string(v)))
        .collect();

    let mut opts_parts = vec![
        format!("  method: {}", js_string(&req.method)),
        format!("  headers: {{\n{}\n  }}", headers_obj.join(",\n")),
    ];

    match snippet_body(&req) {
        SnippetBody::Empty => {}
        SnippetBody::Text(text) => opts_parts.push(format!("  body: {}", js_string(text))),
        SnippetBody::Binary => opts_parts.push(format!(
            "  body: null, // binary: pass the contents of {BODY_FILE}"
        )),
    }

    format!(
        "fetch({}, {{\n{}\n}});",
        js_string(&req.uri),
        opts_parts.join(",\n")
    )
}

pub fn export_as_python(ex: &Exchange) -> String {
    export_as_python_with_redaction(ex, true)
}

pub fn export_as_python_raw(ex: &Exchange) -> String {
    export_as_python_with_redaction(ex, false)
}

fn export_as_python_with_redaction(ex: &Exchange, redact: bool) -> String {
    let req = request_to_export(ex, redact);
    let headers_entries: Vec<String> = req
        .headers
        .iter()
        .filter(|(k, _)| !should_skip_replay_header(k))
        .map(|(k, v)| format!("    {}: {}", python_string(k), python_string(v)))
        .collect();

    let headers_str = format!("{{\n{}\n}}", headers_entries.join(",\n"));

    let body_line = match snippet_body(&req) {
        SnippetBody::Empty => String::new(),
        SnippetBody::Text(text) => format!("\ndata = {}\n", python_string(text)),
        SnippetBody::Binary => format!("\ndata = open(\"{BODY_FILE}\", \"rb\").read()\n"),
    };

    let data_arg = if req.body.is_empty() {
        ""
    } else {
        ", data=data"
    };

    format!(
        "import requests\n\nurl = {}\nheaders = {}{}\nresponse = requests.request({}, url, headers=headers{})\nprint(response.text)",
        python_string(&req.uri),
        headers_str,
        body_line,
        python_string(&req.method),
        data_arg
    )
}

fn should_skip_replay_header(header: &str) -> bool {
    let header = header.trim().to_ascii_lowercase();
    matches!(
        header.as_str(),
        "host"
            | "content-length"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    ) || header == crate::security::ADMIN_TOKEN_HEADER
}

fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// Every JSON string literal is also a Python one.
fn python_string(value: &str) -> String {
    js_string(value)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::RequestContext;
    use crate::session::{Exchange, SessionSource};
    use chrono::Utc;

    fn make_exchange(method: &str, uri: &str, headers: Vec<(&str, &str)>, body: &str) -> Exchange {
        let mut hmap = crate::middleware::HeaderMap::new();
        for (k, v) in headers {
            hmap.insert(k.to_string(), v.to_string());
        }
        Exchange {
            id: "test-id".to_string(),
            timestamp: Utc::now(),
            updated_at: None,
            request: RequestContext {
                method: method.to_string(),
                uri: uri.to_string(),
                headers: hmap,
                body: bytes::Bytes::from(body.to_string()),
                host: "example.com".to_string(),
                ..Default::default()
            },
            response: None,
            metrics: None,
            source: SessionSource::Proxy,
            ws_frames: vec![],
            events: vec![],
            flow: vec![],
            note: None,
            tags: vec![],
            inspector_data: None,
            paused_at: None,
            connection_id: None,
            stream_id: None,
            downstream_protocol: None,
            protocol_context: None,
        }
    }

    // ── export_as_curl ────────────────────────────────────────────────────────

    #[test]
    fn curl_get_no_body() {
        let ex = make_exchange(
            "GET",
            "https://example.com/api",
            vec![("accept", "application/json")],
            "",
        );
        let out = export_as_curl(&ex);
        assert!(out.contains("curl -X 'GET' 'https://example.com/api'"));
        assert!(out.contains("-H 'accept: application/json'"));
        assert!(!out.contains("--data"));
    }

    #[test]
    fn curl_post_with_body() {
        let ex = make_exchange(
            "POST",
            "https://example.com/api",
            vec![("content-type", "application/json")],
            r#"{"key":"val"}"#,
        );
        let out = export_as_curl(&ex);
        assert!(out.contains("curl -X 'POST'"));
        assert!(out.contains("--data"));
        assert!(out.contains("key"));
    }

    #[test]
    fn curl_strips_content_length_header() {
        let ex = make_exchange(
            "POST",
            "https://example.com/",
            vec![("content-length", "42"), ("x-custom", "yes")],
            "body",
        );
        let out = export_as_curl(&ex);
        assert!(!out.contains("content-length"));
        assert!(out.contains("x-custom"));
    }

    #[test]
    fn curl_strips_internal_and_hop_by_hop_headers() {
        let ex = make_exchange(
            "POST",
            "https://example.com/",
            vec![
                ("host", "example.com"),
                ("proxy-connection", "Keep-Alive"),
                ("x-oproxy-admin-token", "secret"),
                ("connection", "close"),
                ("x-custom", "yes"),
            ],
            "body",
        );
        let out = export_as_curl(&ex);
        assert!(!out.contains("host:"));
        assert!(!out.contains("proxy-connection"));
        assert!(!out.contains("x-oproxy-admin-token"));
        assert!(!out.contains("connection:"));
        assert!(out.contains("x-custom"));
    }

    #[test]
    fn curl_escapes_single_quotes_in_header() {
        let ex = make_exchange("GET", "https://x.com/", vec![("x-val", "it's here")], "");
        let out = export_as_curl(&ex);
        assert!(out.contains("it'\\''s here"));
    }

    #[test]
    fn snippets_quote_every_part_of_a_hostile_request() {
        let ex = make_exchange(
            "GET';id;'",
            "http://h/a';id;'\";evil();\"",
            vec![("x'k", "v'\"")],
            "@/etc/passwd",
        );
        let curl = tokenise_quoted(&export_as_curl_raw(&ex));
        assert_eq!(
            curl,
            [
                "curl",
                "-X",
                "GET';id;'",
                "http://h/a';id;'\";evil();\"",
                "-H",
                "x'k: v'\"",
                "--data-raw",
                "@/etc/passwd",
            ]
        );
        for snippet in [export_as_fetch_raw(&ex), export_as_python_raw(&ex)] {
            assert!(snippet.contains(&js_string(&ex.request.uri)), "{snippet}");
            assert!(!snippet.contains("';id;'\";"), "{snippet}");
        }
    }

    /// Splits a command the way a POSIX shell does, joining `'a'\''b'`.
    fn tokenise_quoted(command: &str) -> Vec<String> {
        let (mut words, mut word, mut quoted) = (vec![], String::new(), false);
        let mut chars = command.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' => quoted = !quoted,
                _ if quoted => word.push(c),
                '\\' => word.extend(chars.next().filter(|c| *c != '\n')),
                c if c.is_whitespace() => {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                }
                _ => word.push(c),
            }
        }
        words.push(word);
        words
    }

    #[test]
    fn snippets_read_binary_bodies_from_a_file() {
        let mut ex = make_exchange("POST", "https://example.com/", vec![], "");
        ex.request.body = bytes::Bytes::from_static(&[0x89, 0xff, 0x00]);
        assert!(export_as_curl(&ex).contains("--data-binary '@body.bin'"));
        assert!(export_as_fetch(&ex).contains("contents of body.bin"));
        assert!(export_as_python(&ex).contains(r#"open("body.bin", "rb")"#));
    }

    #[test]
    fn snippets_redact_credentials_in_the_url() {
        let ex = make_exchange("GET", "https://example.com/?token=abc123", vec![], "");
        for redacted in [
            export_as_curl(&ex),
            export_as_fetch(&ex),
            export_as_python(&ex),
        ] {
            assert!(!redacted.contains("abc123"), "{redacted}");
        }
        assert!(export_as_curl_raw(&ex).contains("abc123"));
    }

    #[test]
    fn curl_redacts_sensitive_headers_and_body_by_default() {
        let ex = make_exchange(
            "POST",
            "https://example.com/",
            vec![("authorization", "Bearer raw-token")],
            r#"{"password":"raw-password","name":"dev"}"#,
        );
        let out = export_as_curl(&ex);

        assert!(out.contains(crate::redaction::REDACTED));
        assert!(!out.contains("raw-token"));
        assert!(!out.contains("raw-password"));
    }

    #[test]
    fn raw_curl_preserves_sensitive_values_for_explicit_use() {
        let ex = make_exchange(
            "POST",
            "https://example.com/",
            vec![("authorization", "Bearer raw-token")],
            r#"{"password":"raw-password"}"#,
        );
        let out = export_as_curl_raw(&ex);

        assert!(out.contains("raw-token"));
        assert!(out.contains("raw-password"));
    }

    // ── export_as_fetch ───────────────────────────────────────────────────────

    #[test]
    fn fetch_get_no_body() {
        let ex = make_exchange("GET", "https://example.com/", vec![], "");
        let out = export_as_fetch(&ex);
        assert!(out.contains("fetch(\"https://example.com/\""));
        assert!(out.contains("\"GET\""));
        assert!(!out.contains("body:"));
    }

    #[test]
    fn fetch_post_with_body() {
        let ex = make_exchange("POST", "https://example.com/", vec![], "hello");
        let out = export_as_fetch(&ex);
        assert!(out.contains("\"POST\""));
        assert!(out.contains("body:"));
    }

    #[test]
    fn fetch_uses_valid_json_string_for_multiline_redacted_body() {
        let ex = make_exchange(
            "POST",
            "https://example.com/",
            vec![("content-type", "application/json")],
            r#"{"token":"raw-token","name":"dev"}"#,
        );
        let out = export_as_fetch(&ex);

        assert!(out.contains(r#"body: "{\n  \"token\": \"[redacted]\",\n  \"name\": \"dev\"\n}""#));
        assert!(!out.contains("body: \"{\n"));
        assert!(!out.contains("raw-token"));
    }

    // ── export_as_python ──────────────────────────────────────────────────────

    #[test]
    fn python_get_contains_requests_import() {
        let ex = make_exchange("GET", "https://example.com/", vec![], "");
        let out = export_as_python(&ex);
        assert!(out.contains("import requests"));
        assert!(out.contains("requests.request(\"GET\""));
        assert!(!out.contains("data=data"));
    }

    #[test]
    fn python_post_includes_data() {
        let ex = make_exchange("POST", "https://example.com/", vec![], "payload");
        let out = export_as_python(&ex);
        assert!(out.contains("data = "));
        assert!(out.contains("data=data"));
    }
}
