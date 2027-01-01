//! Hides credentials in exported sessions. The UI applies the same rules in
//! `src/design/redaction.jsx`; `tests/redaction-cases.json` keeps them in step.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::middleware::HeaderMap;
use crate::session::Exchange;

pub const REDACTED: &str = "[redacted]";

/// `key=value` or `key: value` in free text, for the keys `is_sensitive_key`
/// accepts. An unquoted value runs to the end of the line or form field, so it
/// may hide too much but not too little.
static SENSITIVE_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(",
        r"[\w.%\[\]-]*(?:password|passwd|passphrase|secret|api[_-]?key|private[_-]?key)[\w.%\[\]-]*",
        r"|[\w.%\[\]-]*(?:token|pwd)(?:%5D|\])?",
        r"|[\w-]*authorization|(?:set-)?cookie",
        r")",
        r#"(\\?["']?[ \t]*[:=][ \t]*)"#,
        r#"(\\"[^"\\]+|"(?:[^"\\]|\\.)+|'(?:[^'\\]|\\.)+|[^&\r\n"'<>\\]+)"#,
    ))
    .expect("valid regex")
});

/// `scheme://user:password@host`
static URL_PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\b[a-z][a-z0-9+.-]{0,20}://[^\s:/?#@]{0,256}:)[^\s/?#]+@")
        .expect("valid regex")
});

/// Login codes and signatures in a query string. These names are too common
/// elsewhere, such as `code` in JSON errors.
static URL_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)([?&](?:code|code_verifier|sig|[\w-]{0,64}signature)=)",
        r#"[^&#\s"'<>\\]+"#,
    ))
    .expect("valid regex")
});

/// A signed or encrypted JSON web token.
static JWT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\beyJ[\w-]{8,}(?:\.[\w-]*){2,4}").expect("valid regex"));

/// `<name attribute="…">value</`
static XML_ELEMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(<(?:[\w.-]+:)?([\w.-]+)(?:\s[^<>]*)?>)(?:<!\[CDATA\[[^\]]*\]\]>|[^<]+)</")
        .expect("valid regex")
});

/// A URL for the log: without its query, which often carries credentials.
pub fn loggable_url(url: &str) -> String {
    redact_text(url.split(['?', '#']).next().unwrap_or_default())
}

/// An error for the log. Those about a request quote its URL.
pub fn loggable_error(error: &str) -> String {
    static QUERY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(://[^\s?#)]*)[?#][^\s)]*").expect("valid regex"));
    redact_text(&QUERY.replace_all(error, "$1"))
}

pub fn is_sensitive_key(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    matches!(key.as_str(), "cookie" | "setcookie")
        || key.ends_with("authorization")
        || key.ends_with("token")
        || key.ends_with("pwd")
        || [
            "password",
            "passwd",
            "passphrase",
            "secret",
            "apikey",
            "privatekey",
        ]
        .iter()
        .any(|word| key.contains(word))
}

/// Hides credentials in text that has no structure to rely on: plain text,
/// URLs, form bodies and JSON cut short by the capture limit.
pub fn redact_text(text: &str) -> String {
    let text = redact_multipart(text);
    let text = URL_PASSWORD.replace_all(&text, format!("${{1}}{REDACTED}@"));
    let text = URL_SECRET.replace_all(&text, format!("${{1}}{REDACTED}"));
    let text = JWT.replace_all(&text, REDACTED);
    let text = XML_ELEMENT.replace_all(&text, |element: &Captures| {
        match is_sensitive_key(&element[2]) {
            true => format!("{}{REDACTED}</", &element[1]),
            false => element[0].to_string(),
        }
    });
    SENSITIVE_PAIR
        .replace_all(&text, |pair: &Captures| {
            let quote = opening_quote(&pair[3]);
            format!("{}{}{quote}{REDACTED}", &pair[1], &pair[2])
        })
        .into_owned()
}

/// Multipart forms put a field's name and value on separate lines.
fn redact_multipart(text: &str) -> Cow<'_, str> {
    if !text.starts_with("--") {
        return text.into();
    }
    let fields: Vec<_> = text.split("\n--").map(redact_multipart_field).collect();
    fields.join("\n--").into()
}

fn redact_multipart_field(field: &str) -> Cow<'_, str> {
    let Some(headers_end) = field
        .find("\r\n\r\n")
        .map(|at| at + 4)
        .or_else(|| field.find("\n\n").map(|at| at + 2))
    else {
        return field.into();
    };
    let (headers, value) = field.split_at(headers_end);
    let name = headers
        .split_once(" name=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(name, _)| name);
    if !name.is_some_and(is_sensitive_key) {
        return field.into();
    }
    let line_end = if value.ends_with('\r') { "\r" } else { "" };
    format!("{headers}{REDACTED}{line_end}").into()
}

fn opening_quote(value: &str) -> &str {
    ["\\\"", "\"", "'"]
        .into_iter()
        .find(|quote| value.starts_with(quote))
        .unwrap_or_default()
}

/// Hides secrets in a session, including any the response repeats back. Bodies
/// must be text: binary ones cannot be checked.
pub(crate) fn redact_exchange(mut ex: Exchange) -> Exchange {
    let sensitive_values = sensitive_values(&ex.request.headers, &ex.request.body_text());
    ex.request.uri = redact_text(&ex.request.uri);
    ex.request.headers = redact_headers(&ex.request.headers);
    let body = redact_body_text(&ex.request.body_text());
    ex.request.set_body_text(body);
    if let Some(response) = &mut ex.response {
        response.headers = redact_headers(&response.headers);
        response.trailers = redact_headers(&response.trailers);
        let body = redact_body_text(&response.body_text());
        response.set_body_text(redact_known_values(&body, &sensitive_values));
    }
    for frame in &mut ex.ws_frames {
        frame.payload_text = frame
            .payload_text
            .as_deref()
            .map(|text| redact_known_values(&redact_body_text(text), &sensitive_values));
        // Secrets cannot be found in binary messages.
        frame.payload_hex = None;
    }
    ex
}

pub fn redact_headers(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .map(|(k, v)| {
            let value = if is_sensitive_key(k) {
                REDACTED.to_string()
            } else {
                redact_text(v)
            };
            (k.clone(), value)
        })
        .collect()
}

pub fn sensitive_values(headers: &HeaderMap, body: &str) -> Vec<String> {
    let mut values = Vec::new();
    for (key, value) in headers {
        if is_sensitive_key(key) {
            push_sensitive_value(&mut values, value);
            // Messages may repeat a token without `Bearer`, or a cookie without its name.
            // Short ones are more likely settings, such as `dark` or `true`.
            let bare = value
                .split("; ")
                .filter_map(|part| part.split_once([' ', '=']));
            for (_, secret) in bare.filter(|(_, secret)| secret.len() >= 8) {
                push_sensitive_value(&mut values, secret);
            }
        }
    }
    collect_sensitive_body_values(body, &mut values);
    values.sort();
    values.dedup();
    // One may be a part of another, which is then to go first.
    values.sort_by_key(|value| Reverse(value.len()));
    values
}

pub fn redact_known_values(text: &str, values: &[String]) -> String {
    values.iter().fold(text.to_string(), |acc, value| {
        if should_redact_literal(value) {
            acc.replace(value, REDACTED)
        } else {
            acc
        }
    })
}

pub fn redact_body_text(body: &str) -> String {
    if body.trim().is_empty() {
        return body.to_string();
    }

    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body) {
        redact_json_value(&mut value);
        return serde_json::to_string_pretty(&value).unwrap_or_else(|_| REDACTED.to_string());
    }

    redact_text(body)
}

fn collect_sensitive_body_values(body: &str, out: &mut Vec<String>) {
    if body.trim().is_empty() {
        return;
    }

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        collect_sensitive_json_values(&value, "", out);
        return;
    }

    for pair in SENSITIVE_PAIR.captures_iter(body) {
        push_sensitive_value(out, pair[3].trim_start_matches(opening_quote(&pair[3])));
    }
}

fn collect_sensitive_json_values(value: &serde_json::Value, key: &str, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (child_key, child) in map {
                collect_sensitive_json_values(child, child_key, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_sensitive_json_values(item, key, out);
            }
        }
        serde_json::Value::String(s) if is_sensitive_key(key) => push_sensitive_value(out, s),
        serde_json::Value::Number(n) if is_sensitive_key(key) => {
            push_sensitive_value(out, &n.to_string())
        }
        _ => {}
    }
}

fn push_sensitive_value(out: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if should_redact_literal(value) {
        out.push(value.to_string());
    }
}

fn should_redact_literal(value: &str) -> bool {
    value.len() >= 4 && value != REDACTED
}

fn redact_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *child = serde_json::Value::String(REDACTED.to_string());
                } else {
                    redact_json_value(child);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        serde_json::Value::String(text) => *text = redact_text(text),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_headers_case_insensitively() {
        let mut headers = HeaderMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret".to_string());
        headers.insert("content-type".to_string(), "application/json".to_string());

        let redacted = redact_headers(&headers);

        assert_eq!(
            redacted.get("Authorization").map(String::as_str),
            Some(REDACTED)
        );
        assert_eq!(
            redacted.get("content-type").map(String::as_str),
            Some("application/json")
        );
    }

    #[test]
    fn matches_the_cases_shared_with_the_ui() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/redaction-cases.json")).unwrap();
        for case in cases {
            assert_eq!(
                redact_body_text(case["input"].as_str().unwrap()),
                case["expected"].as_str().unwrap(),
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn redacts_credentials_inside_ordinary_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "location".to_string(),
            "https://x.test/cb?access_token=abc123&state=1".to_string(),
        );

        assert_eq!(
            redact_headers(&headers).get("location").unwrap(),
            "https://x.test/cb?access_token=[redacted]&state=1"
        );
    }

    #[test]
    fn logs_leave_out_queries_and_passwords() {
        assert_eq!(
            loggable_url("http://u:pw@h.test/a?token=abc#x"),
            "http://u:[redacted]@h.test/a"
        );
        assert_eq!(
            loggable_error("error sending request for url (http://h.test/a?k=abc): refused"),
            "error sending request for url (http://h.test/a): refused"
        );
    }

    #[test]
    fn redacts_nested_json_body_fields() {
        let out = redact_body_text(r#"{"user":"a","auth":{"refresh_token":"rt","password":"pw"}}"#);

        assert!(out.contains(REDACTED));
        assert!(!out.contains("refresh_token\": \"rt"));
        assert!(!out.contains("password\": \"pw"));
    }

    #[test]
    fn redacts_form_fields() {
        let out = redact_body_text("api_key=abc&name=dev");

        assert_eq!(out, "api_key=[redacted]&name=dev");
    }

    #[test]
    fn collects_sensitive_values_for_reflected_response_redaction() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization".to_string(),
            "Bearer request-token".to_string(),
        );

        let values = sensitive_values(
            &headers,
            r#"{"token":"body-token","name":"dev","password":true}"#,
        );
        let redacted = redact_known_values(
            "echo Bearer request-token and body-token but keep dev and true",
            &values,
        );

        assert!(redacted.contains(REDACTED));
        assert!(!redacted.contains("request-token"));
        assert!(!redacted.contains("body-token"));
        assert!(redacted.contains("dev and true"));
    }

    #[test]
    fn frames_and_trailers_hide_secrets() {
        let mut exchange: Exchange = serde_json::from_value(serde_json::json!({
            "id": "a", "timestamp": "2026-01-01T00:00:00Z",
            "request": {
                "method": "GET", "uri": "ws://a.test/", "host": "a.test", "body": "",
                "headers": {
                    "authorization": "Bearer abc123xyz",
                    "cookie": "theme=dark; sid=s3cr3tcookie",
                },
            },
            "ws_frames": [{
                "direction": "ClientToServer", "opcode": 1, "payload_len": 21,
                "payload_text": "dark Bearer abc123xyz, abc123xyz, s3cr3tcookie", "timestamp": "2026-01-01T00:00:00Z",
            }],
        }))
        .unwrap();
        exchange.response = serde_json::from_value(serde_json::json!({
            "status": 200, "headers": {}, "body": "", "request_uri": "",
            "trailers": { "x-api-key": "abc", "grpc-status": "0" },
        }))
        .unwrap();
        exchange = redact_exchange(exchange);
        let trailers = exchange.response.unwrap().trailers;
        assert_eq!(trailers.get("x-api-key").unwrap(), REDACTED);
        assert_eq!(trailers.get("grpc-status").unwrap(), "0");
        let shown = exchange.ws_frames[0].payload_text.as_deref().unwrap();
        assert_eq!(shown, "dark [redacted], [redacted], [redacted]");
    }
}
