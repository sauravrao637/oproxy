use regex::{Captures, Regex};
use serde_json::Value;
use std::sync::LazyLock;

pub(crate) fn redact_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut redacted = serde_json::Map::new();
            for (key, value) in map {
                if is_sensitive_key(key) {
                    redacted.insert(key.clone(), Value::String("[REDACTED]".to_string()));
                } else {
                    redacted.insert(key.clone(), redact_value(value));
                }
            }
            Value::Object(redacted)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::String(text) => Value::String(redact_string(text)),
        _ => value.clone(),
    }
}

/// What stands in for a secret.
pub(crate) const REDACTED: &str = "[REDACTED]";

/// The parts of a sentence that hold secrets, each after what introduces it (`keep`).
static SECRETS_IN_TEXT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    const NAME: &str =
        r"[\w-]*(?:password|passwd|passphrase|secret|token|api[_ -]?key|credential)[\w-]*";
    // Quotes may be escaped, inside the value or around it, and may not be closed.
    const VALUE: &str =
        r#"(?:\\"[^"\n]*"?|"(?:\\.|[^"\\\n])*"?|'(?:\\.|[^'\\\n])*'?|[^\s&#,;<>"'}]+)"#;
    [
        r"(?P<keep>\b(?:proxy-)?authorization\s*[:=]\s*)[^\n]+".to_string(),
        r"(?P<keep>\b(?:set-)?cookie\s*[:=]\s*)[^\n]+".to_string(),
        // Short words after it are more likely a sentence.
        r"(?P<keep>\bbearer\s+)(?:[\w.~+/=-]{8,}|[\w.~+/=-]*\d[\w.~+/=-]*)".to_string(),
        r"(?P<keep>://)[^\s/?#]+@".to_string(),
        format!(r#"(?P<keep>{NAME}\\?["'`]?\s*(?:[:=>]|\bis\b)\s*){VALUE}"#),
        format!(r"(?P<keep>{NAME}\s+)[^\s?&]*\d[^\s&]*"),
        r"(?P<keep>)\bsk-[\w-]+".to_string(),
        r"(?P<keep>)\b[\w-]{8,}\.[\w-]{8,}\.[\w-]{8,}\b".to_string(),
    ]
    .iter()
    .map(|pattern| Regex::new(&format!("(?i){pattern}")).expect("valid pattern"))
    .collect()
});

/// Hides the secrets in something written to be read, such as a chat message, and keeps
/// the rest. Captured traffic goes through [`redact_string`], which rather hides too much.
pub(crate) fn redact_text(input: &str) -> String {
    let text = SECRETS_IN_TEXT
        .iter()
        .fold(input.to_string(), |text, secret| {
            let hide = |found: &Captures| {
                let end = if found[0].ends_with('@') { "@" } else { "" };
                format!("{}{REDACTED}{end}", &found["keep"])
            };
            secret.replace_all(&text, hide).into_owned()
        });
    shorten(text)
}

pub(crate) fn redact_string(input: &str) -> String {
    let mut out = redact_uri_query_secrets(input);
    let uri_was_redacted = out != input;
    for marker in [
        "sk-",
        "Bearer ",
        "authorization:",
        "cookie:",
        "api_key",
        "secret",
        "token",
    ] {
        if uri_was_redacted {
            break;
        }
        if out
            .to_ascii_lowercase()
            .contains(&marker.to_ascii_lowercase())
        {
            out = "[REDACTED]".to_string();
            break;
        }
    }
    if looks_like_jwt(&out) {
        out = "[REDACTED]".to_string();
    }
    shorten(hide_as_in_redacted_view(out))
}

fn hide_as_in_redacted_view(text: String) -> String {
    let hidden = crate::redaction::redact_body_text(&text);
    let parse = |json: &str| serde_json::from_str::<Value>(json).ok();
    // It lays out JSON anew, which would misquote a body that holds no secret.
    if parse(&text).is_some_and(|before| parse(&hidden) == Some(before)) {
        text
    } else {
        hidden
    }
}

fn shorten(mut text: String) -> String {
    if text.len() > 4_000 {
        text.truncate(text.floor_char_boundary(4_000));
        text.push_str("...[truncated]");
    }
    text
}

pub(crate) fn redact_uri(input: &str) -> String {
    let redacted = redact_uri_query_secrets(input);
    if redacted == input {
        redact_string(input)
    } else {
        redacted
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    // A model of someone else reads it, so this hides more than the redacted view.
    ["authorization", "cookie", "token"]
        .iter()
        .any(|word| lower.contains(word))
        || crate::redaction::is_sensitive_key(key)
}

fn redact_uri_query_secrets(input: &str) -> String {
    let Some((before_query, after_query)) = input.split_once('?') else {
        return input.to_string();
    };
    let (query, fragment) = after_query
        .split_once('#')
        .map(|(query, fragment)| (query, Some(fragment)))
        .unwrap_or((after_query, None));
    let mut changed = false;
    let redacted_query = query
        .split('&')
        .map(|part| {
            let Some((key, value)) = part.split_once('=') else {
                if is_sensitive_key(part) {
                    changed = true;
                    return format!("{part}=[REDACTED]");
                }
                return part.to_string();
            };
            if is_sensitive_key(key) || looks_like_jwt(value) {
                changed = true;
                format!("{key}=[REDACTED]")
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&");

    if !changed {
        return input.to_string();
    }

    match fragment {
        Some(fragment) => format!("{before_query}?{redacted_query}#{fragment}"),
        None => format!("{before_query}?{redacted_query}"),
    }
}

fn looks_like_jwt(input: &str) -> bool {
    let token = input.trim();
    let parts: Vec<&str> = token.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            part.len() >= 8
                && part
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn long_text_is_cut_between_characters() {
        let cut = redact_string(&format!("a{}", "\u{e9}".repeat(3_000)));
        assert!(cut.ends_with("\u{e9}...[truncated]"));
    }

    #[test]
    fn sentences_lose_only_their_secrets() {
        for (text, redacted) in [
            (
                "why does http://a.test/in?password=hunter2&next=/ fail?",
                "why does http://a.test/in?password=[REDACTED]&next=/ fail?",
            ),
            (
                "open http://bob:hunter2@a.test/ for me",
                "open http://[REDACTED]@a.test/ for me",
            ),
            (
                "send Authorization: Basic Ym9iOmh1bnRlcg==\nto a.test",
                "send Authorization: [REDACTED]\nto a.test",
            ),
            (
                "my password is hunter2, mock /login",
                "my password is [REDACTED], mock /login",
            ),
            ("use token abc123 here", "use token [REDACTED] here"),
            (
                r#"mock {"api_key": "a b", "ok": 1}"#,
                r#"mock {"api_key": [REDACTED], "ok": 1}"#,
            ),
            (
                r#"{"api_key": "abc\"def", "ok": 1}"#,
                r#"{"api_key": [REDACTED], "ok": 1}"#,
            ),
            (
                r#"-d "{\"password\": \"hunter2\"}""#,
                r#"-d "{\"password\": [REDACTED]}""#,
            ),
            ("Bearer abc123 is refused", "Bearer [REDACTED] is refused"),
            ("the key sk-proj-a1 fails", "the key [REDACTED] fails"),
            (
                "decode eyJhbGciOi.eyJzdWIiOi.sflKxwRJSM please",
                "decode [REDACTED] please",
            ),
        ] {
            assert_eq!(redact_text(text), redacted);
        }
        for harmless in [
            "why was the token refused?",
            "a bearer header is missing",
            "block cookies on www.example-shop.com",
            "max_tokens may not be negative",
        ] {
            assert_eq!(redact_text(harmless), harmless);
        }
    }

    #[test]
    fn redacts_sensitive_keys_recursively() {
        let value = json!({
            "headers": {
                "authorization": "Bearer sk-test",
                "x-ok": "visible"
            },
            "nested": [{ "api_key": "sk-test", "x-api-key": "k", "private-key": "k" }],
            "body": r#"{"user":"ann","password":"hunter2"}"#
        });
        let redacted = redact_value(&value);
        assert_eq!(redacted["headers"]["authorization"], "[REDACTED]");
        assert_eq!(redacted["headers"]["x-ok"], "visible");
        for key in ["api_key", "x-api-key", "private-key"] {
            assert_eq!(redacted["nested"][0][key], "[REDACTED]", "{key}");
        }
        let harmless = r#"{"b": 1, "a": [2]}"#;
        assert_eq!(redact_string(harmless), harmless);
        let listed = redact_string(r#"{"user":"ann","password":["hunter2","hunter3"]}"#);
        assert!(
            listed.contains("ann") && !listed.contains("hunter"),
            "{listed}"
        );
        let body = redacted["body"].as_str().unwrap();
        assert!(body.contains("ann") && !body.contains("hunter2"), "{body}");
    }

    #[test]
    fn redacts_sensitive_query_values_without_dropping_path_context() {
        let value = redact_uri("/login?token=abc123&next=/home&api_key=secret#top");

        assert_eq!(
            value,
            "/login?token=[REDACTED]&next=/home&api_key=[REDACTED]#top"
        );
    }

    #[test]
    fn redacts_jwt_like_values() {
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";

        assert_eq!(redact_string(token), "[REDACTED]");
        assert_eq!(
            redact_uri(&format!("/callback?id_token={token}&state=ok")),
            "/callback?id_token=[REDACTED]&state=ok"
        );
    }
}
