//! Pure request/response wire helpers: HTTP protocol inference, header
//! sanitisation, and upstream URL/target construction. These functions hold
//! no `ProxyEngine` state, so they live apart from the engine proper to keep
//! that module focused on request handling.

use crate::core::forward::{ApplicationProtocol, BodyMode};
use crate::middleware::{header_value, is_grpc, remove_header, split_origin};

pub fn is_binary_content_type(ct: &str) -> bool {
    let ct = ct.split(';').next().unwrap_or("").trim();
    ct.starts_with("image/")
        || ct.starts_with("audio/")
        || ct.starts_with("video/")
        || ct.starts_with("font/")
        || ct == "application/octet-stream"
        || ct == "application/pdf"
        || ct == "application/wasm"
        || ct == "application/zip"
        || ct == "application/gzip"
        || ct == "application/x-tar"
        || ct == "application/x-gzip"
        || ct == "application/msgpack"
        || ct == "application/x-msgpack"
        || ct == "application/cbor"
        || ct == "application/protobuf"
        || ct == "application/x-protobuf"
        || ct == "application/vnd.google.protobuf"
}

/// Human-readable label for an HTTP version, used for protocol observability.
pub fn protocol_label(v: axum::http::Version) -> &'static str {
    match v {
        axum::http::Version::HTTP_09 => "HTTP/0.9",
        axum::http::Version::HTTP_10 => "HTTP/1.0",
        axum::http::Version::HTTP_11 => "HTTP/1.1",
        axum::http::Version::HTTP_2 => "HTTP/2",
        axum::http::Version::HTTP_3 => "HTTP/3",
        _ => "HTTP/?",
    }
}

pub(super) fn infer_body_mode(
    method: &axum::http::Method,
    headers: &crate::middleware::HeaderMap,
    stream_threshold_bytes: u64,
) -> BodyMode {
    if header_value(headers, "upgrade")
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
    {
        return BodyMode::Frames;
    }
    if ApplicationProtocol::of(headers) == ApplicationProtocol::Grpc {
        return BodyMode::StreamMessages;
    }
    if (method == axum::http::Method::GET
        || method == axum::http::Method::HEAD
        || method == axum::http::Method::OPTIONS)
        && !headers.contains_key("content-length")
        && !headers.contains_key("transfer-encoding")
    {
        return BodyMode::Empty;
    }
    let chunked = header_value(headers, "transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    let large = header_value(headers, "content-length")
        .and_then(|v| v.parse::<u64>().ok())
        .map(|len| len > stream_threshold_bytes)
        .unwrap_or(false);
    if chunked || large {
        BodyMode::StreamBytes
    } else {
        BodyMode::Full
    }
}

/// Drops client-supplied `x-oproxy-*` headers (side-channel spoofing) and
/// hop-by-hop headers — illegal in HTTP/2 and never forwarded. Exception:
/// `te: trailers` is required by gRPC and explicitly allowed in HTTP/2 requests
/// (RFC 7540 §8.1.2.2), so `te` is stripped only for any other value.
/// Shared by the buffered and streaming forward paths.
pub(super) fn sanitize_forwarded_request_headers(headers: &mut crate::middleware::HeaderMap) {
    headers.retain(|name, _| !name.trim().to_ascii_lowercase().starts_with("x-oproxy-"));
    remove_connection_headers(headers);
    headers.retain(|name, value| name != "te" || value.trim().eq_ignore_ascii_case("trailers"));
}

/// A transfer coding besides `chunked`, such as `gzip`. The body still has it, but
/// the header that says so is about one connection and does not go further.
pub(super) fn unknown_transfer_coding(headers: &crate::middleware::HeaderMap) -> Option<&str> {
    headers
        .get_all("transfer-encoding")
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .find(|coding| !coding.is_empty() && !coding.eq_ignore_ascii_case("chunked"))
}

/// Whether a reply ends after its headers, whatever they say about a body.
pub(super) fn has_no_body(request_method: &str, status: u16) -> bool {
    request_method == "HEAD" || matches!(status, 204 | 304)
}

/// Strips hop-by-hop headers from an upstream response before it is replayed
/// to the downstream client. Shared by the buffered and streaming paths.
pub(super) fn strip_hop_by_hop_response_headers(headers: &mut crate::middleware::HeaderMap) {
    remove_connection_headers(headers);
    remove_header(headers, "te");
}

/// Removes what concerns a single connection: the standard headers, and those
/// that `Connection` names.
fn remove_connection_headers(headers: &mut crate::middleware::HeaderMap) {
    const STANDARD: [&str; 7] = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "trailer",
        "trailers",
        "upgrade",
    ];
    let named: Vec<String> = headers
        .get_all("connection")
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        // `TE` has a rule of its own.
        .filter(|name| name != "te")
        .collect();
    headers.retain(|name, _| !STANDARD.contains(&name) && !named.iter().any(|named| named == name));
}

pub(super) fn request_scheme(uri: &axum::http::Uri, mitm_destination: Option<&str>) -> String {
    if let Some(destination) = mitm_destination
        && let Some((scheme, _)) = destination.split_once("://")
    {
        return scheme.to_string();
    }
    uri.scheme_str().unwrap_or("http").to_string()
}

pub(super) fn display_request_uri(
    uri: &axum::http::Uri,
    mitm_destination: Option<&str>,
    host: &str,
) -> String {
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");

    if let Some(destination) = mitm_destination {
        let base = destination.trim_end_matches('/');
        return format!("{}{}", base, path_and_query);
    }

    if uri.scheme().is_some() && uri.authority().is_some() {
        return uri.to_string();
    }

    format!("http://{}{}", host, path_and_query)
}

/// Whether a reply sends events as they happen, so that waiting for its end
/// would withhold them, perhaps forever.
pub(super) fn is_live_stream(content_type: &str) -> bool {
    const LIVE: [&str; 7] = [
        "text/event-stream",
        "application/x-ndjson",
        "application/ndjson",
        "application/jsonl",
        "application/stream+json",
        "application/json-seq",
        "multipart/x-mixed-replace",
    ];
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    LIVE.iter().any(|live| mime.eq_ignore_ascii_case(live))
}

/// The path and query to ask the upstream server for.
pub(super) fn upstream_path(uri: &str) -> String {
    let (_, target) = split_origin(uri);
    let target = target.split('#').next().unwrap_or(target);
    if target.starts_with('/') {
        target.to_string()
    } else {
        format!("/{target}")
    }
}

/// Makes a destination, which may be a bare host, the start of a URL.
pub(super) fn destination_origin(destination: &str) -> String {
    let destination = destination.trim_end_matches('/');
    if destination.starts_with("http://") || destination.starts_with("https://") {
        destination.to_string()
    } else {
        format!("http://{destination}")
    }
}

/// The host of a URL as a `Host` header names it.
pub(super) fn host_header(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// The headers for a request to `url`.
pub(super) fn upstream_headers(
    headers: &crate::middleware::HeaderMap,
    url: &str,
) -> reqwest::header::HeaderMap {
    let mut upstream = headers.to_http();
    upstream.remove(reqwest::header::CONTENT_LENGTH);
    // Keeps a `Host` only where it matters: see `PreparedUpstream::needs_http1`. gRPC
    // cannot do without HTTP/2.
    let is_implied = || {
        headers
            .get("host")
            .is_some_and(|host| names_server_of(host, url))
    };
    if url.starts_with("https://") && (is_grpc(headers) || is_implied()) {
        upstream.remove(reqwest::header::HOST);
    }
    upstream
}

fn names_server_of(host: &str, url: &str) -> bool {
    let server = |url: &str| {
        let url = reqwest::Url::parse(url).ok()?;
        Some((url.host_str()?.to_string(), url.port_or_known_default()))
    };
    server(&format!("https://{host}/")).is_some_and(|named| Some(named) == server(url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Uri;

    fn headers_with_content_length(len: u64) -> crate::middleware::HeaderMap {
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("content-length".to_string(), len.to_string());
        headers
    }

    /// The streaming threshold used by `infer_body_mode` must
    /// track the caller-supplied (i.e. configured) `stream_threshold_bytes`,
    /// not a hardcoded constant - otherwise raising `stream_threshold_bytes`
    /// in config wouldn't actually change this protocol-inference decision.
    #[test]
    fn infer_body_mode_respects_configured_threshold() {
        let headers = headers_with_content_length(2000);

        // Below a large configured threshold: full body, not streamed.
        assert_eq!(
            infer_body_mode(&axum::http::Method::POST, &headers, 10_000),
            BodyMode::Full
        );
        // Above a small configured threshold: streamed.
        assert_eq!(
            infer_body_mode(&axum::http::Method::POST, &headers, 1_000),
            BodyMode::StreamBytes
        );
    }

    #[test]
    fn infer_body_mode_chunked_streams_regardless_of_threshold() {
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("transfer-encoding".to_string(), "chunked".to_string());
        assert_eq!(
            infer_body_mode(&axum::http::Method::POST, &headers, u64::MAX),
            BodyMode::StreamBytes,
            "chunked requests must stream even with an enormous threshold"
        );
    }

    #[test]
    fn infer_body_mode_bodyless_get_is_empty() {
        let headers = crate::middleware::HeaderMap::new();
        assert_eq!(
            infer_body_mode(&axum::http::Method::GET, &headers, 512 * 1024),
            BodyMode::Empty
        );
    }

    #[test]
    fn display_request_uri_uses_mitm_destination_for_origin_form_requests() {
        let uri: Uri = "/login?next=1".parse().unwrap();

        assert_eq!(
            display_request_uri(&uri, Some("https://example.com"), "example.com"),
            "https://example.com/login?next=1"
        );
    }

    #[test]
    fn display_request_uri_preserves_absolute_forward_proxy_uri() {
        let uri: Uri = "http://api.example.test/v1?q=1".parse().unwrap();

        assert_eq!(
            display_request_uri(&uri, None, "api.example.test"),
            "http://api.example.test/v1?q=1"
        );
    }

    #[test]
    fn display_request_uri_keeps_root_path_for_mitm_requests() {
        let uri: Uri = "/".parse().unwrap();

        assert_eq!(
            display_request_uri(&uri, Some("https://example.com"), "example.com"),
            "https://example.com/"
        );
    }

    #[test]
    fn upstream_path_is_what_follows_the_host() {
        for (uri, path) in [
            ("http://h/a?b=1", "/a?b=1"),
            ("http://h", "/"),
            ("http://h?b=1", "/?b=1"),
            ("https://h:1/a?u=http://x/y", "/a?u=http://x/y"),
            ("/a?u=http://x/y", "/a?u=http://x/y"),
            ("http://h/a#part", "/a"),
        ] {
            assert_eq!(upstream_path(uri), path, "{uri}");
        }
    }
}
