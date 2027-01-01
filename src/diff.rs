use std::borrow::Cow;
use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};

use crate::middleware::{HeaderMap, RequestContext, ResponseContext, body};
use crate::redaction::redact_exchange;
use crate::session::Exchange;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDiff {
    pub request_diff: ContextDiff,
    pub response_diff: Option<ResponseDiff>,
    pub timing_delta: TimingDelta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextDiff {
    pub method_changed: bool,
    pub uri_diff: Option<LineDiff>,
    pub headers_added: Vec<String>,
    pub headers_removed: Vec<String>,
    pub headers_changed: Vec<HeaderChange>,
    pub body_diff: Option<LineDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseDiff {
    pub status_changed: Option<(u16, u16)>,
    pub headers_added: Vec<String>,
    pub headers_removed: Vec<String>,
    pub headers_changed: Vec<HeaderChange>,
    pub body_diff: Option<LineDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeaderChange {
    pub name: String,
    pub old_value: String,
    pub new_value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimingDelta {
    pub latency_delta_ms: i64,
    pub ttfb_delta_ms: i64,
    pub size_delta_bytes: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineDiff {
    pub hunks: Vec<String>,
}

/// Comparing huge bodies line by line can take minutes, so settle for a coarser
/// result after this long.
const TIME_LIMIT: Duration = Duration::from_secs(1);

/// Shown when two values differ but there is nothing to display.
const UNSEEN: &str = "Differs only in hidden values or formatting\n";

/// A request or response, both as captured and as it may be shown.
struct Side<'a> {
    headers: &'a HeaderMap,
    body: &'a [u8],
    shown_body: Cow<'a, str>,
}

impl<'a> Side<'a> {
    fn request(captured: &'a RequestContext, shown: &'a RequestContext) -> Self {
        Self {
            headers: &captured.headers,
            body: &captured.body,
            shown_body: shown.body_text(),
        }
    }

    fn response(captured: &'a ResponseContext, shown: &'a ResponseContext) -> Self {
        Self {
            headers: &captured.headers,
            body: &captured.body,
            shown_body: shown.body_text(),
        }
    }
}

fn line_diff(old: &str, new: &str) -> LineDiff {
    let diff = TextDiff::configure()
        .timeout(TIME_LIMIT)
        .diff_lines(old, new);
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(3) {
        let mut hunk = String::new();
        for op in group {
            for change in diff.iter_changes(&op) {
                let prefix = match change.tag() {
                    ChangeTag::Delete => "-",
                    ChangeTag::Insert => "+",
                    ChangeTag::Equal => " ",
                };
                hunk.push_str(prefix);
                hunk.push_str(change.value());
                if !change.value().ends_with('\n') {
                    hunk.push('\n');
                }
            }
        }
        hunks.push(hunk);
    }
    if hunks.is_empty() {
        hunks.push(UNSEEN.to_string());
    }
    LineDiff { hunks }
}

/// One JSON field per line, so a change points at the field.
fn one_field_per_line(body: &str) -> Cow<'_, str> {
    serde_json::from_str::<serde_json::Value>(body)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .map_or(Cow::Borrowed(body), Cow::Owned)
}

fn diff_bodies(a: &Side, b: &Side) -> Option<LineDiff> {
    if a.body == b.body {
        return None;
    }
    if !(body::is_text(a.body, a.headers) && body::is_text(b.body, b.headers)) {
        let summary = format!(
            "Binary bodies differ: {} and {} bytes\n",
            a.body.len(),
            b.body.len()
        );
        return Some(LineDiff {
            hunks: vec![summary],
        });
    }
    Some(line_diff(
        &one_field_per_line(&a.shown_body),
        &one_field_per_line(&b.shown_body),
    ))
}

/// All values of a header, because some, such as `Set-Cookie`, repeat.
fn joined(headers: &HeaderMap, name: &str) -> String {
    let values: Vec<_> = headers.get_all(name).map(String::as_str).collect();
    values.join(", ")
}

/// Each side is a pair: as captured, and as it may be shown.
fn diff_headers(
    (a, shown_a): (&HeaderMap, &HeaderMap),
    (b, shown_b): (&HeaderMap, &HeaderMap),
) -> (Vec<String>, Vec<String>, Vec<HeaderChange>) {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let names: BTreeSet<&String> = a.iter().chain(b).map(|(k, _)| k).collect();
    for name in names {
        let old_value = joined(shown_a, name);
        let new_value = joined(shown_b, name);
        match (a.contains_key(name), b.contains_key(name)) {
            (false, _) => added.push(format!("{name}: {new_value}")),
            (_, false) => removed.push(format!("{name}: {old_value}")),
            _ if joined(a, name) != joined(b, name) => changed.push(HeaderChange {
                name: name.clone(),
                old_value,
                new_value,
            }),
            _ => {}
        }
    }
    (added, removed, changed)
}

/// Compares two sessions. With `redact`, secrets are hidden in the result, but a
/// secret that differs still counts as a difference.
pub fn diff_exchanges(a: &Exchange, b: &Exchange, redact: bool) -> SessionDiff {
    let shown = |exchange: &Exchange| match redact {
        true => redact_exchange(exchange.clone()),
        false => exchange.clone(),
    };
    let (shown_a, shown_b) = (shown(a), shown(b));

    let side_a = Side::request(&a.request, &shown_a.request);
    let side_b = Side::request(&b.request, &shown_b.request);
    let (headers_added, headers_removed, headers_changed) = diff_headers(
        (&a.request.headers, &shown_a.request.headers),
        (&b.request.headers, &shown_b.request.headers),
    );
    let request_diff = ContextDiff {
        method_changed: a.request.method != b.request.method,
        uri_diff: (a.request.uri != b.request.uri)
            .then(|| line_diff(&shown_a.request.uri, &shown_b.request.uri)),
        headers_added,
        headers_removed,
        headers_changed,
        body_diff: diff_bodies(&side_a, &side_b),
    };

    let responses = a.response.as_ref().zip(shown_a.response.as_ref());
    let responses = responses.zip(b.response.as_ref().zip(shown_b.response.as_ref()));
    let response_diff = responses.map(|((a, shown_a), (b, shown_b))| {
        let side_a = Side::response(a, shown_a);
        let side_b = Side::response(b, shown_b);
        let (mut headers_added, mut headers_removed, mut headers_changed) = diff_headers(
            (&a.headers, &shown_a.headers),
            (&b.headers, &shown_b.headers),
        );
        let (added, removed, changed) = diff_headers(
            (&a.trailers, &shown_a.trailers),
            (&b.trailers, &shown_b.trailers),
        );
        headers_added.extend(added);
        headers_removed.extend(removed);
        headers_changed.extend(changed);
        ResponseDiff {
            status_changed: (a.status != b.status).then_some((a.status, b.status)),
            headers_added,
            headers_removed,
            headers_changed,
            body_diff: diff_bodies(&side_a, &side_b),
        }
    });

    let ma = a.metrics.as_ref();
    let mb = b.metrics.as_ref();
    let timing_delta = TimingDelta {
        latency_delta_ms: mb.map(|m| m.latency_ms as i64).unwrap_or(0)
            - ma.map(|m| m.latency_ms as i64).unwrap_or(0),
        ttfb_delta_ms: mb.map(|m| m.ttfb_ms as i64).unwrap_or(0)
            - ma.map(|m| m.ttfb_ms as i64).unwrap_or(0),
        size_delta_bytes: mb.map(|m| m.response_size_bytes as i64).unwrap_or(0)
            - ma.map(|m| m.response_size_bytes as i64).unwrap_or(0),
    };

    SessionDiff {
        request_diff,
        response_diff,
        timing_delta,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::HeaderMap;
    use crate::middleware::{RequestContext, ResponseContext};
    use crate::session::{Exchange, InspectionMetrics, SessionSource};
    use chrono::Utc;

    fn make_exchange(
        id: &str,
        method: &str,
        uri: &str,
        body: &str,
        status: u16,
        resp_body: &str,
    ) -> Exchange {
        let mut headers = HeaderMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert("content-type".to_string(), "application/json".to_string());
        Exchange {
            id: id.to_string(),
            timestamp: Utc::now(),
            updated_at: None,
            request: RequestContext {
                method: method.to_string(),
                uri: uri.to_string(),
                headers,
                body: bytes::Bytes::from(body.to_string()),
                host: "example.com".to_string(),
                ..Default::default()
            },
            response: Some(ResponseContext {
                request_uri: uri.to_string(),
                status,
                headers: resp_headers,
                body: bytes::Bytes::from(resp_body.to_string()),
                session_id: None,
                ttfb_ms: 10,
                body_ms: 5,
                ..Default::default()
            }),
            metrics: Some(InspectionMetrics {
                latency_ms: 100,
                ttfb_ms: 50,
                request_size_bytes: body.len(),
                response_size_bytes: resp_body.len(),
                status_code: status,
                ..Default::default()
            }),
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

    #[test]
    fn identical_sessions_produce_empty_diff() {
        let a = make_exchange("a", "GET", "/api/v1", "", 200, "ok");
        let b = make_exchange("b", "GET", "/api/v1", "", 200, "ok");
        let diff = diff_exchanges(&a, &b, false);
        assert!(!diff.request_diff.method_changed);
        assert!(diff.request_diff.uri_diff.is_none());
        assert!(diff.request_diff.body_diff.is_none());
        assert!(diff.request_diff.headers_added.is_empty());
        assert!(diff.request_diff.headers_removed.is_empty());
        assert!(diff.request_diff.headers_changed.is_empty());
        let rd = diff.response_diff.unwrap();
        assert!(rd.status_changed.is_none());
        assert!(rd.body_diff.is_none());
        assert_eq!(diff.timing_delta.latency_delta_ms, 0);
    }

    #[test]
    fn method_change_detected() {
        let a = make_exchange("a", "GET", "/api", "", 200, "");
        let b = make_exchange("b", "POST", "/api", "", 200, "");
        let diff = diff_exchanges(&a, &b, false);
        assert!(diff.request_diff.method_changed);
    }

    #[test]
    fn status_change_detected() {
        let a = make_exchange("a", "GET", "/api", "", 200, "");
        let b = make_exchange("b", "GET", "/api", "", 404, "not found");
        let diff = diff_exchanges(&a, &b, false);
        let rd = diff.response_diff.unwrap();
        assert_eq!(rd.status_changed, Some((200, 404)));
    }

    #[test]
    fn body_diff_has_hunks_when_different() {
        let a = make_exchange("a", "GET", "/api", "", 200, "hello world");
        let b = make_exchange("b", "GET", "/api", "", 200, "hello rust");
        let diff = diff_exchanges(&a, &b, false);
        let rd = diff.response_diff.unwrap();
        assert!(rd.body_diff.is_some());
        let hunks = &rd.body_diff.unwrap().hunks;
        assert!(!hunks.is_empty());
        assert!(hunks[0].contains("-hello world") || hunks[0].contains("+hello rust"));
    }

    #[test]
    fn request_body_diff_detected() {
        let a = make_exchange("a", "POST", "/api", r#"{"x":1}"#, 200, "");
        let b = make_exchange("b", "POST", "/api", r#"{"x":2}"#, 200, "");
        let diff = diff_exchanges(&a, &b, false);
        assert!(diff.request_diff.body_diff.is_some());
    }

    #[test]
    fn header_added_detected() {
        let a = make_exchange("a", "GET", "/api", "", 200, "");
        let mut b = make_exchange("b", "GET", "/api", "", 200, "");
        b.request
            .headers
            .insert("x-custom".to_string(), "value".to_string());
        let diff = diff_exchanges(&a, &b, false);
        assert!(
            diff.request_diff
                .headers_added
                .iter()
                .any(|h| h.contains("x-custom"))
        );
    }

    #[test]
    fn header_removed_detected() {
        let mut a = make_exchange("a", "GET", "/api", "", 200, "");
        a.request
            .headers
            .insert("x-custom".to_string(), "value".to_string());
        let b = make_exchange("b", "GET", "/api", "", 200, "");
        let diff = diff_exchanges(&a, &b, false);
        assert!(
            diff.request_diff
                .headers_removed
                .iter()
                .any(|h| h.contains("x-custom"))
        );
    }

    #[test]
    fn header_changed_detected() {
        let a = make_exchange("a", "GET", "/api", "", 200, "");
        let mut b = make_exchange("b", "GET", "/api", "", 200, "");
        b.request
            .headers
            .insert("content-type".to_string(), "text/plain".to_string());
        let diff = diff_exchanges(&a, &b, false);
        assert!(
            diff.request_diff
                .headers_changed
                .iter()
                .any(|c| c.name == "content-type")
        );
    }

    #[test]
    fn trailers_are_compared_like_headers() {
        let mut a = make_exchange("a", "GET", "/api", "", 200, "");
        let mut b = make_exchange("b", "GET", "/api", "", 200, "");
        let trailers = |exchange: &mut Exchange, status: &str| {
            let response = exchange.response.as_mut().unwrap();
            response.trailers.insert("grpc-status", status);
        };
        trailers(&mut a, "0");
        trailers(&mut b, "5");
        let changed = diff_exchanges(&a, &b, true).response_diff.unwrap();
        let [change] = &changed.headers_changed[..] else {
            panic!("{changed:?}");
        };
        assert_eq!((&*change.old_value, &*change.new_value), ("0", "5"));
    }

    #[test]
    fn timing_delta_calculated_correctly() {
        let mut a = make_exchange("a", "GET", "/api", "", 200, "hello");
        let mut b = make_exchange("b", "GET", "/api", "", 200, "hello");
        a.metrics.as_mut().unwrap().latency_ms = 100;
        b.metrics.as_mut().unwrap().latency_ms = 250;
        a.metrics.as_mut().unwrap().response_size_bytes = 10;
        b.metrics.as_mut().unwrap().response_size_bytes = 30;
        let diff = diff_exchanges(&a, &b, false);
        assert_eq!(diff.timing_delta.latency_delta_ms, 150);
        assert_eq!(diff.timing_delta.size_delta_bytes, 20);
    }

    #[test]
    fn no_response_produces_none_response_diff() {
        let mut a = make_exchange("a", "GET", "/api", "", 200, "");
        let mut b = make_exchange("b", "GET", "/api", "", 200, "");
        a.response = None;
        b.response = None;
        let diff = diff_exchanges(&a, &b, false);
        assert!(diff.response_diff.is_none());
    }

    #[test]
    fn changed_secrets_are_reported_but_not_shown() {
        let mut a = make_exchange("a", "GET", "/api?token=old-token", "", 200, "");
        let mut b = make_exchange("b", "GET", "/api?token=new-token", "", 200, "");
        a.request
            .headers
            .insert("authorization", "Bearer old-token");
        b.request
            .headers
            .insert("authorization", "Bearer new-token");
        a.request.body = r#"{"password":"old-token"}"#.into();
        b.request.body = r#"{"password":"new-token"}"#.into();

        let diff = diff_exchanges(&a, &b, true).request_diff;
        assert_eq!(diff.headers_changed.len(), 1);
        assert_eq!(diff.uri_diff.as_ref().unwrap().hunks, [UNSEEN]);
        assert_eq!(diff.body_diff.as_ref().unwrap().hunks, [UNSEEN]);
        let json = serde_json::to_string(&diff).unwrap();
        assert!(!json.contains("old-token") && !json.contains("new-token"));

        let raw = serde_json::to_string(&diff_exchanges(&a, &b, false)).unwrap();
        assert!(raw.contains("old-token") && raw.contains("new-token"));
    }

    #[test]
    fn json_changes_point_at_the_field() {
        let a = make_exchange("a", "GET", "/api", "", 200, r#"{"id":1,"name":"x"}"#);
        let b = make_exchange("b", "GET", "/api", "", 200, r#"{"id":2,"name":"x"}"#);
        let diff = diff_exchanges(&a, &b, false).response_diff.unwrap();
        let hunk = &diff.body_diff.unwrap().hunks[0];
        assert!(hunk.contains("-  \"id\": 1") && hunk.contains("+  \"id\": 2"));
        assert!(!hunk.contains("-  \"name\""));
    }

    #[test]
    fn binary_bodies_are_summarized() {
        let mut a = make_exchange("a", "POST", "/api", "", 200, "");
        let mut b = a.clone();
        a.request.body = vec![0, 1, 2].into();
        b.request.body = vec![0, 1, 2, 3].into();
        let diff = diff_exchanges(&a, &b, false)
            .request_diff
            .body_diff
            .unwrap();
        assert_eq!(diff.hunks, ["Binary bodies differ: 3 and 4 bytes\n"]);
    }

    #[test]
    fn repeated_headers_are_compared_whole() {
        let mut a = make_exchange("a", "GET", "/api", "", 200, "");
        a.request.headers.append("x-tag", "1");
        a.request.headers.append("x-tag", "2");
        let mut b = a.clone();
        assert!(
            diff_exchanges(&a, &b, false)
                .request_diff
                .headers_changed
                .is_empty()
        );
        b.request.headers.append("x-tag", "3");
        let changed = diff_exchanges(&a, &b, false).request_diff.headers_changed;
        assert_eq!(changed[0].new_value, "1, 2, 3");
    }
}
