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
    let mut parts: Vec<String> = vec![format!(
        "curl -X {} {}",
        shell_quote(&req.method),
        shell_quote(&req.uri)
    )];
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
    ) || header.starts_with("x-oproxy-")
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

// ── Import (parse curl command) ───────────────────────────────────────────────

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ParsedCurl {
    pub method: String,
    pub url: String,
    pub headers: std::collections::HashMap<String, String>,
    pub body: String,
}

/// Parse a `curl` command string into a `ParsedCurl`.
/// Handles: `-X METHOD`, `-H 'Name: Value'`, `--data`/`-d`/`--data-raw`, URL.
/// Strips shell line continuations (`\` + newline) before parsing.
pub fn parse_curl(input: &str) -> Result<ParsedCurl, String> {
    // Normalise line continuations, then tokenise the full command so invalid
    // free-form text cannot be mistaken for a URL.
    let normalised = input.trim().replace("\\\n", " ").replace("\\\r\n", " ");

    let tokens = tokenise_shell(&normalised)?;
    if tokens.is_empty() {
        return Err("No curl command found".to_string());
    }
    let command = tokens[0].rsplit('/').next().unwrap_or(tokens[0].as_str());
    if command != "curl" {
        return Err("Input must start with curl".to_string());
    }

    let mut out = ParsedCurl {
        method: String::new(),
        url: String::new(),
        headers: std::collections::HashMap::new(),
        body: String::new(),
    };
    let mut i = 1usize;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "-X" | "--request" => {
                i += 1;
                if i < tokens.len() {
                    out.method = tokens[i].clone();
                }
            }
            "-H" | "--header" => {
                i += 1;
                if i < tokens.len()
                    && let Some((k, v)) = tokens[i].split_once(':')
                {
                    out.headers
                        .insert(k.trim().to_string(), v.trim().to_string());
                }
            }
            "-d" | "--data" | "--data-raw" | "--data-binary" | "--data-ascii" => {
                i += 1;
                if i < tokens.len() {
                    // Strip single @ (file reference prefix) if present
                    let val = tokens[i].trim_start_matches('@');
                    out.body = val.to_string();
                }
            }
            "-G" | "--get" => {
                out.method = "GET".to_string();
            }
            "-I" | "--head" => {
                out.method = "HEAD".to_string();
            }
            t if !t.starts_with('-') && out.url.is_empty() => {
                out.url = t.to_string();
            }
            _ => {}
        }
        i += 1;
    }

    if out.url.is_empty() {
        return Err("No URL found in curl command".to_string());
    }
    validate_http_url(&out.url)?;
    if out.method.is_empty() {
        out.method = if out.body.is_empty() { "GET" } else { "POST" }.to_string();
    }
    reqwest::Method::from_bytes(out.method.as_bytes())
        .map_err(|_| format!("Invalid HTTP method: {}", out.method))?;
    Ok(out)
}

fn validate_http_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("Invalid URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(()),
        scheme => Err(format!("Unsupported URL scheme: {scheme}")),
    }
}

/// Minimal POSIX-style shell tokeniser: handles single-quoted, double-quoted,
/// and unquoted tokens separated by whitespace. No variable expansion.
fn tokenise_shell(s: &str) -> Result<Vec<String>, String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        // skip whitespace
        while chars.peek().map(|c| c.is_whitespace()).unwrap_or(false) {
            chars.next();
        }
        match chars.peek() {
            None => break,
            Some('\'') => {
                chars.next();
                let mut tok = String::new();
                loop {
                    match chars.next() {
                        None => return Err("Unterminated single-quoted string".to_string()),
                        Some('\'') => break,
                        Some(c) => tok.push(c),
                    }
                }
                tokens.push(tok);
            }
            Some('"') => {
                chars.next();
                let mut tok = String::new();
                loop {
                    match chars.next() {
                        None => return Err("Unterminated double-quoted string".to_string()),
                        Some('"') => break,
                        Some('\\') => {
                            if let Some(next) = chars.next() {
                                tok.push(match next {
                                    '"' | '\\' | 'n' | 't' => match next {
                                        'n' => '\n',
                                        't' => '\t',
                                        c => c,
                                    },
                                    c => c,
                                });
                            }
                        }
                        Some(c) => tok.push(c),
                    }
                }
                tokens.push(tok);
            }
            _ => {
                let mut tok = String::new();
                loop {
                    match chars.peek() {
                        None | Some(' ') | Some('\t') => break,
                        _ => tok.push(chars.next().unwrap()),
                    }
                }
                tokens.push(tok);
            }
        }
    }
    Ok(tokens)
}

// ── Convert ParsedCurl → RequestContext ──────────────────────────────────────

impl From<ParsedCurl> for RequestContext {
    fn from(p: ParsedCurl) -> Self {
        let host = extract_host(&p.url);
        RequestContext {
            method: p.method,
            uri: p.url,
            headers: p.headers.into(),
            body: bytes::Bytes::from(p.body.into_bytes()),
            host,
            ..Default::default()
        }
    }
}

fn extract_host(url: &str) -> String {
    // Strip scheme then take up to the first / or end.
    let rest = if let Some(r) = url.find("://").map(|i| &url[i + 3..]) {
        r
    } else {
        url
    };
    rest.split('/').next().unwrap_or("").to_string()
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
                ("x-oproxy-session-id", "sid"),
                ("connection", "close"),
                ("x-custom", "yes"),
            ],
            "body",
        );
        let out = export_as_curl(&ex);
        assert!(!out.contains("host:"));
        assert!(!out.contains("proxy-connection"));
        assert!(!out.contains("x-oproxy-session-id"));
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

        assert!(out.contains(r#"body: "{\n  \"name\": \"dev\",\n  \"token\": \"[redacted]\"\n}""#));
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

    // ── parse_curl ────────────────────────────────────────────────────────────

    #[test]
    fn parse_simple_get() {
        let c = parse_curl("curl https://example.com/api").unwrap();
        assert_eq!(c.method, "GET");
        assert_eq!(c.url, "https://example.com/api");
        assert!(c.body.is_empty());
    }

    #[test]
    fn parse_explicit_method() {
        let c = parse_curl("curl -X DELETE https://example.com/item/1").unwrap();
        assert_eq!(c.method, "DELETE");
        assert_eq!(c.url, "https://example.com/item/1");
    }

    #[test]
    fn parse_post_with_data() {
        let c = parse_curl(r#"curl -X POST https://api.example.com/create -H 'Content-Type: application/json' -d '{"name":"test"}'"#).unwrap();
        assert_eq!(c.method, "POST");
        assert_eq!(c.url, "https://api.example.com/create");
        assert_eq!(
            c.headers.get("Content-Type").map(String::as_str),
            Some("application/json")
        );
        assert!(c.body.contains("name"));
    }

    #[test]
    fn parse_multiline_curl() {
        let cmd = "curl -X POST \\\n  https://example.com/ \\\n  -H 'x-key: abc'";
        let c = parse_curl(cmd).unwrap();
        assert_eq!(c.method, "POST");
        assert_eq!(c.url, "https://example.com/");
        assert_eq!(c.headers.get("x-key").map(String::as_str), Some("abc"));
    }

    #[test]
    fn parse_infers_post_when_body_present() {
        let c = parse_curl(r#"curl https://x.com/ -d 'data'"#).unwrap();
        assert_eq!(c.method, "POST");
        assert_eq!(c.body, "data");
    }

    #[test]
    fn parse_infers_head_method() {
        let c = parse_curl("curl -I https://example.com/").unwrap();
        assert_eq!(c.method, "HEAD");
    }

    #[test]
    fn parse_missing_url_returns_error() {
        assert!(parse_curl("curl -X GET -H 'foo: bar'").is_err());
    }

    #[test]
    fn parse_rejects_text_that_is_not_curl() {
        let err = parse_curl("not curl").unwrap_err();
        assert!(err.contains("start with curl"));
    }

    #[test]
    fn parse_rejects_non_http_url() {
        let err = parse_curl("curl file:///tmp/data").unwrap_err();
        assert!(err.contains("Unsupported URL scheme"));
    }

    #[test]
    fn parse_rejects_invalid_method() {
        let err = parse_curl("curl -X 'BAD METHOD' https://example.com/").unwrap_err();
        assert!(err.contains("Invalid HTTP method"));
    }

    #[test]
    fn parse_multiple_headers() {
        let c = parse_curl(r#"curl https://x.com -H 'Accept: */*' -H 'Authorization: Bearer tok'"#)
            .unwrap();
        assert_eq!(c.headers.get("Accept").map(String::as_str), Some("*/*"));
        assert_eq!(
            c.headers.get("Authorization").map(String::as_str),
            Some("Bearer tok")
        );
    }

    #[test]
    fn tokenise_respects_quoted_whitespace() {
        let tokens = tokenise_shell(r#"-H 'X-Foo: a b c'"#).unwrap();
        assert_eq!(tokens, vec!["-H", "X-Foo: a b c"]);
    }

    // ── From<ParsedCurl> for RequestContext ───────────────────────────────────

    #[test]
    fn from_parsed_curl_extracts_host() {
        let p = ParsedCurl {
            method: "GET".to_string(),
            url: "https://api.example.com/v1/items".to_string(),
            headers: std::collections::HashMap::new(),
            body: String::new(),
        };
        let ctx: RequestContext = p.into();
        assert_eq!(ctx.host, "api.example.com");
        assert_eq!(ctx.method, "GET");
    }
}
