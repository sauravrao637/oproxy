// This module reads bytes that others choose.
#![cfg_attr(
    not(test),
    warn(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use crate::core::engine::is_binary_content_type;
use crate::middleware::{HeaderMap, RequestContext, ResponseContext, body};

fn null_as_empty_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    use serde::Deserialize as _;
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}
/// HAR 1.2 (HTTP Archive) serialisation/deserialisation.
/// Spec: http://www.softwareishard.com/blog/har-12-spec/
///
/// oproxy-specific extension fields are prefixed with `_oproxy_` and are
/// preserved on import so sessions roundtrip without data loss.
use crate::core::forward::ProtocolContext;
use crate::session::{
    Exchange, InspectionMetrics, RESPONSE_CUT, SessionSource, WsDirection, WsFrame,
};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

const OMITTED: &str = "Body left out: it cannot be redacted. Use a raw export to include it.";

/// Exports from before 0.1.12 hold binary response bodies as base64 without
/// `encoding`, so those are recognised by content type.
fn har_response_bytes(content: &HarContent) -> Bytes {
    let text = content.text.clone().unwrap_or_default();
    let legacy = is_binary_content_type(&content.mime_type).then_some(body::BASE64);
    let encoding = content.encoding.as_deref().or(legacy);
    body::decode(text.clone(), encoding).unwrap_or_else(|_| text.into())
}

fn har_request_bytes(data: &HarPostData) -> Bytes {
    body::decode(data.text.clone(), data.encoding.as_deref())
        .unwrap_or_else(|_| data.text.clone().into())
}

// ── HAR types ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Har {
    pub log: HarLog,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarLog {
    pub version: String,
    pub creator: HarCreator,
    pub entries: Vec<HarEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarCreator {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarEntry {
    /// ISO 8601 timestamp.
    #[serde(rename = "startedDateTime")]
    pub started_date_time: String,
    /// Total time in ms.
    pub time: f64,
    pub request: HarRequest,
    pub response: HarResponse,
    pub timings: HarTimings,
    #[serde(
        rename = "serverIPAddress",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub server_ip_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    #[serde(rename = "cache")]
    pub cache: HarCache,
    // oproxy extensions ──────────────────────────────────────────────────────
    #[serde(
        rename = "_oproxy_id",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oproxy_id: Option<String>,
    #[serde(
        rename = "_oproxy_note",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oproxy_note: Option<String>,
    #[serde(
        rename = "_oproxy_tags",
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_empty_vec"
    )]
    pub oproxy_tags: Vec<String>,
    #[serde(
        rename = "_oproxy_updated_at",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oproxy_updated_at: Option<String>,
    #[serde(
        rename = "_oproxy_stream_id",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oproxy_stream_id: Option<u64>,
    #[serde(
        rename = "_oproxy_downstream_protocol",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oproxy_downstream_protocol: Option<String>,
    #[serde(
        rename = "_oproxy_protocol_context",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oproxy_protocol_context: Option<crate::core::forward::ProtocolContext>,
    // Extensions of browsers ────────────────────────────────────────────────
    #[serde(
        rename = "_webSocketMessages",
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_empty_vec"
    )]
    pub web_socket_messages: Vec<HarWebSocketMessage>,
    /// Why there is no response.
    #[serde(rename = "_error", default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarWebSocketMessage {
    /// `send` or `receive`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Seconds since 1970.
    pub time: f64,
    pub opcode: u8,
    /// Text, or Base64 for binary messages.
    pub data: String,
    /// The size of the whole message, if `data` is only its start.
    #[serde(
        rename = "_oproxy_length",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oproxy_length: Option<usize>,
}

impl HarWebSocketMessage {
    fn from_frame(frame: &WsFrame) -> Self {
        let bytes = frame.payload_hex.as_deref().map(from_hex);
        let text = frame.payload_text.as_deref().unwrap_or_default();
        let kept = bytes.as_ref().map_or(text.len(), Vec::len);
        Self {
            kind: match frame.direction {
                WsDirection::ClientToServer => "send",
                WsDirection::ServerToClient => "receive",
            }
            .to_string(),
            time: frame.timestamp.timestamp_micros() as f64 / 1e6,
            opcode: frame.opcode,
            data: match bytes {
                Some(bytes) => BASE64_STANDARD.encode(bytes),
                None => text.to_string(),
            },
            oproxy_length: (frame.payload_len != kept).then_some(frame.payload_len),
        }
    }

    fn to_frame(&self) -> WsFrame {
        let is_text = self.opcode == 1;
        let bytes = BASE64_STANDARD.decode(&self.data).ok().filter(|_| !is_text);
        WsFrame {
            timestamp: DateTime::from_timestamp_micros((self.time * 1e6).round() as i64)
                .unwrap_or_default(),
            direction: match self.kind.as_str() {
                "send" => WsDirection::ClientToServer,
                _ => WsDirection::ServerToClient,
            },
            opcode: self.opcode,
            payload_len: self
                .oproxy_length
                .unwrap_or_else(|| bytes.as_ref().map_or(self.data.len(), Vec::len)),
            payload_text: bytes.is_none().then(|| self.data.clone()),
            payload_hex: bytes.map(to_hex),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarRequest {
    pub method: String,
    pub url: String,
    #[serde(rename = "httpVersion")]
    pub http_version: String,
    pub cookies: Vec<HarCookie>,
    pub headers: Vec<HarNameValue>,
    #[serde(rename = "queryString")]
    pub query_string: Vec<HarNameValue>,
    #[serde(rename = "postData", default, skip_serializing_if = "Option::is_none")]
    pub post_data: Option<HarPostData>,
    #[serde(rename = "headersSize")]
    pub headers_size: i64,
    #[serde(rename = "bodySize")]
    pub body_size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarResponse {
    pub status: u16,
    #[serde(rename = "statusText")]
    pub status_text: String,
    #[serde(rename = "httpVersion")]
    pub http_version: String,
    pub cookies: Vec<HarCookie>,
    pub headers: Vec<HarNameValue>,
    pub content: HarContent,
    #[serde(
        rename = "_oproxy_trailers",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub oproxy_trailers: Vec<HarNameValue>,
    #[serde(rename = "redirectURL")]
    pub redirect_url: String,
    #[serde(rename = "headersSize")]
    pub headers_size: i64,
    #[serde(rename = "bodySize")]
    pub body_size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HarTimings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssl: Option<f64>,
    /// Time from connection established to first byte (HAR calls this "wait").
    #[serde(default)]
    pub wait: f64,
    /// Body download time.
    #[serde(default)]
    pub receive: f64,
    /// Time to send request (bytes already buffered, so typically 0 for proxies).
    #[serde(default)]
    pub send: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarPostData {
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    pub text: String,
    /// HAR has no standard way to mark binary uploads, unlike responses.
    #[serde(
        rename = "_oproxy_encoding",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub encoding: Option<String>,
    /// The size of the whole body, if `text` is not all of it.
    #[serde(
        rename = "_oproxy_length",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarContent {
    pub size: i64,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HarCache {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarNameValue {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarCookie {
    pub name: String,
    pub value: String,
}

// ── Conversion: Exchange → HarEntry ──────────────────────────────────────────

pub fn exchange_to_har_entry(ex: &Exchange) -> HarEntry {
    let request = exchange_request_to_har(ex);
    let (response, time, timings) = exchange_response_to_har(ex);

    HarEntry {
        started_date_time: ex.timestamp.to_rfc3339(),
        time,
        request,
        response,
        timings,
        server_ip_address: None,
        connection: ex.connection_id.clone(),
        cache: HarCache::default(),
        oproxy_id: Some(ex.id.clone()),
        oproxy_note: ex.note.clone(),
        oproxy_tags: ex.tags.clone(),
        oproxy_updated_at: ex.updated_at.map(|time| time.to_rfc3339()),
        oproxy_stream_id: ex.stream_id,
        oproxy_downstream_protocol: ex.downstream_protocol.clone(),
        oproxy_protocol_context: ex.protocol_context.clone(),
        web_socket_messages: ex
            .ws_frames
            .iter()
            .map(HarWebSocketMessage::from_frame)
            .collect(),
        error: None,
    }
}

/// Says that oproxy does not have all of a body, so nobody takes it for complete.
/// Not how much it has: redaction may have changed the length.
fn incomplete(size: usize) -> String {
    format!("oproxy did not keep all of the {size} bytes.")
}

/// The size of a request body, and a comment if oproxy does not have all of it.
fn request_extent(request: &RequestContext) -> (usize, Option<String>) {
    let size = request.full_size.unwrap_or(request.body.len());
    (size, request.full_size.map(incomplete))
}

/// The same for the reply.
fn response_extent(ex: &Exchange) -> (usize, Option<String>) {
    let kept = ex.response.as_ref().map_or(0, |reply| reply.body.len());
    let recorded = ex.metrics.as_ref().map_or(0, |m| m.response_size_bytes);
    let size = if recorded > 0 { recorded } else { kept };
    let is_cut = ex.tags.iter().any(|tag| tag == RESPONSE_CUT);
    (
        size,
        (is_cut || kept == 0 && size > 0).then(|| incomplete(size)),
    )
}

fn exchange_request_to_har(ex: &Exchange) -> HarRequest {
    let request = &ex.request;
    let (size, comment) = request_extent(request);
    let headers = request
        .headers
        .iter()
        .filter(|(k, _)| !should_skip_har_header(k))
        .map(|(k, v)| HarNameValue {
            name: k.clone(),
            value: v.clone(),
        })
        .collect();
    let post_data = if size == 0 {
        None
    } else {
        let mime_type = request
            .headers
            .get("content-type")
            .cloned()
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let (text, encoding) = body::encode(&request.body, &request.headers);
        Some(HarPostData {
            mime_type,
            text,
            encoding,
            length: comment.is_some().then_some(size),
            comment,
        })
    };
    HarRequest {
        method: request.method.clone(),
        url: request.uri.clone(),
        // HAR requires a version, also of a request whose version is not known.
        http_version: (ex.downstream_protocol.clone())
            .filter(|protocol| protocol.starts_with("HTTP/"))
            .unwrap_or_else(|| "HTTP/1.1".to_string()),
        cookies: extract_request_cookies(request),
        headers,
        query_string: parse_query_string(&request.uri),
        post_data,
        headers_size: -1,
        body_size: size as i64,
    }
}

fn exchange_response_to_har(ex: &Exchange) -> (HarResponse, f64, HarTimings) {
    let Some(response) = &ex.response else {
        return (empty_har_response(), 0.0, HarTimings::default());
    };
    let headers = response
        .headers
        .iter()
        .filter(|(k, _)| !should_skip_har_header(k))
        .map(|(k, v)| HarNameValue {
            name: k.clone(),
            value: v.clone(),
        })
        .collect();
    let trailers = response.trailers.iter().map(|(name, value)| HarNameValue {
        name: name.clone(),
        value: value.clone(),
    });
    let mime_type = response
        .headers
        .get("content-type")
        .cloned()
        .unwrap_or_else(|| "text/plain".to_string());
    let (text, encoding) = body::encode(&response.body, &response.headers);
    let (size, comment) = response_extent(ex);
    let har_response = HarResponse {
        status: response.status,
        status_text: http_status_text(response.status),
        http_version: ex
            .metrics
            .as_ref()
            .and_then(|m| m.protocol.clone())
            .unwrap_or_else(|| "HTTP/1.1".to_string()),
        cookies: extract_response_cookies(response),
        headers,
        content: HarContent {
            size: size as i64,
            mime_type,
            text: (!text.is_empty()).then_some(text),
            encoding,
            comment,
        },
        oproxy_trailers: trailers.collect(),
        redirect_url: response
            .headers
            .get("location")
            .cloned()
            .unwrap_or_default(),
        headers_size: -1,
        body_size: size as i64,
    };
    let (time, timings) = ex.metrics.as_ref().map_or_else(
        || (0.0, HarTimings::default()),
        |metrics| {
            let setup = [metrics.dns_ms, metrics.tcp_connect_ms, metrics.tls_ms]
                .into_iter()
                .flatten()
                .fold(0, u64::saturating_add);
            (
                metrics.latency_ms as f64,
                HarTimings {
                    dns: metrics.dns_ms.map(|value| value as f64),
                    connect: metrics.tcp_connect_ms.map(|value| value as f64),
                    ssl: metrics.tls_ms.map(|value| value as f64),
                    wait: metrics.ttfb_ms.saturating_sub(setup) as f64,
                    receive: metrics.body_ms as f64,
                    send: 0.0,
                },
            )
        },
    );
    (har_response, time, timings)
}

fn empty_har_response() -> HarResponse {
    HarResponse {
        status: 0,
        status_text: String::new(),
        http_version: "HTTP/1.1".to_string(),
        cookies: vec![],
        headers: vec![],
        content: HarContent {
            size: 0,
            mime_type: "application/octet-stream".to_string(),
            text: None,
            encoding: None,
            comment: None,
        },
        oproxy_trailers: vec![],
        redirect_url: String::new(),
        headers_size: -1,
        body_size: -1,
    }
}

// ── Conversion: HarEntry → Exchange ──────────────────────────────────────────

pub fn har_entry_to_exchange(entry: &HarEntry) -> Exchange {
    let headers: crate::middleware::HeaderMap = entry
        .request
        .headers
        .iter()
        .map(|nv| (nv.name.clone(), nv.value.clone()))
        .collect();

    let body = entry
        .request
        .post_data
        .as_ref()
        .map(har_request_bytes)
        .unwrap_or_default();

    let host = extract_host(&entry.request.url);

    let id = entry
        .oproxy_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let timestamp = entry
        .started_date_time
        .parse::<DateTime<Utc>>()
        .unwrap_or_else(|_| Utc::now());

    let updated_at = entry
        .oproxy_updated_at
        .as_deref()
        .and_then(|s| s.parse::<DateTime<Utc>>().ok());

    let response = har_response_to_context(entry, &id);
    let metrics = har_entry_metrics(entry);
    let ws_frames: Vec<_> = (entry.web_socket_messages.iter())
        .map(HarWebSocketMessage::to_frame)
        .collect();
    let scheme = entry.request.url.split(':').next().unwrap_or_default();
    let is_web_socket = matches!(scheme, "ws" | "wss") || !ws_frames.is_empty();
    let protocol_context = entry
        .oproxy_protocol_context
        .clone()
        .or_else(|| is_web_socket.then(|| ProtocolContext::websocket(scheme)));
    let not_answered = entry.error.as_ref().filter(|_| response.is_none());
    let not_answered = not_answered.map(|error| format!("Not answered: {error}"));
    let downstream_protocol = if is_ours(entry) {
        entry.oproxy_downstream_protocol.clone()
    } else {
        protocol_name(&entry.request.http_version)
    };

    Exchange {
        id,
        timestamp,
        updated_at,
        request: RequestContext {
            method: entry.request.method.clone(),
            uri: entry.request.url.clone(),
            headers,
            body,
            full_size: entry.request.post_data.as_ref().and_then(|p| p.length),
            host,
            ..Default::default()
        },
        response,
        metrics,
        source: SessionSource::Imported,
        ws_frames,
        events: vec![],
        flow: vec![],
        note: entry.oproxy_note.clone().or(not_answered),
        tags: entry.oproxy_tags.clone(),
        inspector_data: None,
        paused_at: None,
        connection_id: entry.connection.clone(),
        stream_id: entry.oproxy_stream_id,
        downstream_protocol,
        protocol_context,
    }
}

/// Whether oproxy wrote the entry, and not a browser or another tool.
fn is_ours(entry: &HarEntry) -> bool {
    entry.oproxy_id.is_some()
}

fn har_response_to_context(entry: &HarEntry, session_id: &str) -> Option<ResponseContext> {
    if entry.response.status == 0 {
        return None;
    }
    // HAR bodies are already decompressed; only our own exports keep the bytes
    // as captured. Other tools still list the original Content-Encoding.
    let is_ours = is_ours(entry);
    let headers = entry
        .response
        .headers
        .iter()
        .filter(|header| is_ours || !header.name.eq_ignore_ascii_case("content-encoding"))
        .map(|header| (header.name.clone(), header.value.clone()))
        .collect();
    let trailers = entry.response.oproxy_trailers.iter();
    Some(ResponseContext {
        status: entry.response.status,
        headers,
        body: har_response_bytes(&entry.response.content),
        trailers: trailers
            .map(|trailer| (trailer.name.clone(), trailer.value.clone()))
            .collect(),
        request_uri: entry.request.url.clone(),
        session_id: Some(session_id.to_string()),
        ttfb_ms: full_ttfb_ms(&entry.timings),
        body_ms: entry.timings.receive as u64,
        ..Default::default()
    })
}

fn har_entry_metrics(entry: &HarEntry) -> Option<InspectionMetrics> {
    if entry.time <= 0.0 && entry.response.status == 0 {
        return None;
    }
    Some(InspectionMetrics {
        latency_ms: entry.time as u64,
        request_size_bytes: match entry.request.body_size {
            // Browsers write -1 when they do not know.
            ..=0 => {
                (entry.request.post_data.as_ref()).map_or(0, |body| har_request_bytes(body).len())
            }
            size => size as usize,
        },
        // Sessions show the size of the body as people read it, not as it was sent.
        response_size_bytes: match entry.response.content.size {
            ..=0 => entry.response.body_size.max(0) as usize,
            size => size as usize,
        },
        status_code: entry.response.status,
        ttfb_ms: full_ttfb_ms(&entry.timings),
        body_ms: entry.timings.receive as u64,
        dns_ms: entry.timings.dns.map(|value| value as u64),
        tcp_connect_ms: entry.timings.connect.map(|value| value as u64),
        tls_ms: entry.timings.ssl.map(|value| value as u64),
        protocol: protocol_name(&entry.response.http_version),
        ..Default::default()
    })
}

fn to_hex(bytes: Vec<u8>) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(hex: &str) -> Vec<u8> {
    let (digits, _) = hex.as_bytes().as_chunks::<2>();
    let byte = |pair: &[u8; 2]| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok();
    digits.iter().map_while(byte).collect()
}

/// What oproxy calls the protocol that a HAR file names, such as `h2` or `http/2.0`.
fn protocol_name(version: &str) -> Option<String> {
    let version = version.trim();
    let name = match version.to_ascii_lowercase().as_str() {
        "" | "unknown" => return None,
        "http/1.0" => "HTTP/1.0",
        "http/1.1" => "HTTP/1.1",
        "h2" | "h2c" | "http/2" | "http/2.0" => "HTTP/2",
        "h3" | "http/3" | "http/3.0" => "HTTP/3",
        _ => version,
    };
    Some(name.to_string())
}

pub fn exchanges_to_har(exchanges: &IndexMap<String, Exchange>) -> Har {
    Har {
        log: HarLog {
            version: "1.2".to_string(),
            creator: HarCreator {
                name: "oproxy".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            entries: exchanges.values().map(exchange_to_har_entry).collect(),
        },
    }
}

pub fn exchanges_to_har_redacted(exchanges: &IndexMap<String, Exchange>) -> Har {
    let redacted = exchanges.values().map(redacted_har_entry).collect();

    Har {
        log: HarLog {
            version: "1.2".to_string(),
            creator: HarCreator {
                name: "oproxy".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            entries: redacted,
        },
    }
}

pub fn har_to_exchanges(har: &Har) -> Vec<Exchange> {
    har.log.entries.iter().map(har_entry_to_exchange).collect()
}

// ── Utilities ─────────────────────────────────────────────────────────────────

/// Credentials cannot be found in compressed or binary bodies, so those are
/// left out rather than exported unchecked.
fn redacted_har_entry(ex: &Exchange) -> HarEntry {
    // Redaction changes the length of what is there.
    let (request_size, request_comment) = request_extent(&ex.request);
    let (response_size, response_comment) = response_extent(ex);
    let mut ex = ex.clone();
    let request_omitted = take_unreadable(&mut ex.request.body, &ex.request.headers);
    let response_omitted = ex
        .response
        .as_mut()
        .is_some_and(|response| take_unreadable(&mut response.body, &response.headers));
    let mime_type = ex.request.headers.get("content-type").cloned();

    let mut ex = crate::redaction::redact_exchange(ex);
    strip_har_headers(&mut ex.request.headers);
    if let Some(response) = &mut ex.response {
        strip_har_headers(&mut response.headers);
    }
    let mut entry = exchange_to_har_entry(&ex);
    entry.request.body_size = request_size as i64;
    entry.response.body_size = response_size as i64;
    entry.response.content.size = response_size as i64;
    entry.response.content.comment = response_comment;
    if let Some(body) = &mut entry.request.post_data {
        body.length = request_comment.is_some().then_some(request_size);
        body.comment = request_comment;
    }
    if request_omitted {
        entry.request.post_data = Some(HarPostData {
            mime_type: mime_type.unwrap_or_default(),
            text: String::new(),
            encoding: None,
            length: Some(request_size),
            comment: Some(OMITTED.to_string()),
        });
    }
    if response_omitted {
        entry.response.content.comment = Some(OMITTED.to_string());
    }
    entry
}

/// Empties a body that is not text. Returns whether it did.
fn take_unreadable(bytes: &mut Bytes, headers: &HeaderMap) -> bool {
    let unreadable = !body::is_text(bytes, headers);
    if unreadable {
        bytes.clear();
    }
    unreadable
}

fn strip_har_headers(headers: &mut crate::middleware::HeaderMap) {
    headers.retain(|name, _| !should_skip_har_header(name));
}

fn full_ttfb_ms(timings: &HarTimings) -> u64 {
    let setup_ms =
        timings.dns.unwrap_or(0.0) + timings.connect.unwrap_or(0.0) + timings.ssl.unwrap_or(0.0);
    (setup_ms + timings.wait).max(0.0) as u64
}

fn should_skip_har_header(header: &str) -> bool {
    let header = header.trim().to_ascii_lowercase();
    matches!(
        header.as_str(),
        "connection"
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

fn parse_query_string(uri: &str) -> Vec<HarNameValue> {
    let query = uri.split_once('?').map_or("", |(_, query)| query);
    if query.is_empty() {
        return vec![];
    }
    query
        .split('&')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let name = parts.next()?;
            let value = parts.next().unwrap_or("");
            Some(HarNameValue {
                name: url_decode(name),
                value: url_decode(value),
            })
        })
        .collect()
}

fn url_decode(s: &str) -> String {
    s.replace('+', " ").replace("%20", " ")
}

fn extract_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .to_string()
}

fn extract_request_cookies(req: &RequestContext) -> Vec<HarCookie> {
    req.headers
        .get("cookie")
        .map(|v| parse_cookies(v))
        .unwrap_or_default()
}

fn extract_response_cookies(res: &ResponseContext) -> Vec<HarCookie> {
    res.headers
        .get_all("set-cookie")
        .filter_map(|v| v.split(';').next())
        .flat_map(parse_cookies)
        .collect()
}

fn parse_cookies(s: &str) -> Vec<HarCookie> {
    s.split(';')
        .filter_map(|pair| {
            let mut parts = pair.trim().splitn(2, '=');
            let name = parts.next()?.trim().to_string();
            let value = parts.next().unwrap_or("").trim().to_string();
            if name.is_empty() {
                None
            } else {
                Some(HarCookie { name, value })
            }
        })
        .collect()
}

fn http_status_text(status: u16) -> String {
    let status = axum::http::StatusCode::from_u16(status).ok();
    let reason = status.and_then(|status| status.canonical_reason());
    reason.unwrap_or_default().to_string()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::is_content_encoded;
    use crate::session::InspectionMetrics;
    use chrono::Utc;

    fn make_exchange(method: &str, uri: &str, status: u16, body: &str, req_body: &str) -> Exchange {
        let mut req_headers = HeaderMap::new();
        req_headers.insert("host".to_string(), "example.com".to_string());
        if !req_body.is_empty() {
            req_headers.insert("content-type".to_string(), "application/json".to_string());
        }
        let response = if status > 0 {
            let mut res_headers = HeaderMap::new();
            res_headers.insert("content-type".to_string(), "application/json".to_string());
            Some(ResponseContext {
                status,
                headers: res_headers,
                body: Bytes::from(body.to_string()),
                request_uri: uri.to_string(),
                session_id: Some("test-id".to_string()),
                ttfb_ms: 80,
                body_ms: 20,
                ..Default::default()
            })
        } else {
            None
        };
        let metrics = if status > 0 {
            Some(InspectionMetrics {
                latency_ms: 100,
                request_size_bytes: req_body.len(),
                response_size_bytes: body.len(),
                status_code: status,
                ttfb_ms: 80,
                body_ms: 20,
                ..Default::default()
            })
        } else {
            None
        };
        Exchange {
            id: "test-id".to_string(),
            timestamp: Utc::now(),
            updated_at: None,
            request: RequestContext {
                method: method.to_string(),
                uri: uri.to_string(),
                headers: req_headers,
                body: Bytes::from(req_body.to_string()),
                host: "example.com".to_string(),
                ..Default::default()
            },
            response,
            metrics,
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

    // ── exchange_to_har_entry ──────────────────────────────────────────────────

    #[test]
    fn har_entry_has_correct_method_and_url() {
        let ex = make_exchange("GET", "https://example.com/api", 200, "ok", "");
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.request.method, "GET");
        assert_eq!(entry.request.url, "https://example.com/api");
    }

    #[test]
    fn har_entry_response_status_and_body() {
        let ex = make_exchange(
            "POST",
            "https://example.com/submit",
            201,
            r#"{"id":1}"#,
            "{}",
        );
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.response.status, 201);
        assert_eq!(entry.response.content.text.as_deref(), Some(r#"{"id":1}"#));
    }

    #[test]
    fn har_entry_post_data_populated_for_request_body() {
        let ex = make_exchange(
            "POST",
            "https://api.example.com/",
            200,
            "",
            r#"{"data":"x"}"#,
        );
        let entry = exchange_to_har_entry(&ex);
        assert!(entry.request.post_data.is_some());
        assert!(entry.request.post_data.unwrap().text.contains("data"));
    }

    #[test]
    fn redacted_har_masks_sensitive_headers_and_body() {
        let mut ex = make_exchange(
            "POST",
            "https://api.example.com/",
            200,
            r#"{"access_token":"response-token"}"#,
            r#"{"password":"request-password"}"#,
        );
        ex.request.headers.insert(
            "authorization".to_string(),
            "Bearer request-token".to_string(),
        );
        let mut map = IndexMap::new();
        map.insert(ex.id.clone(), ex);

        let har = exchanges_to_har_redacted(&map);
        let json = serde_json::to_string(&har).unwrap();

        assert!(json.contains(crate::redaction::REDACTED));
        assert!(!json.contains("request-token"));
        assert!(!json.contains("request-password"));
        assert!(!json.contains("response-token"));
    }

    /// The start of a PNG file, which is not valid UTF-8.
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0xff, 0x00];

    fn exchange_with_response(headers: &[(&str, &str)], body: &'static [u8]) -> Exchange {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "", "");
        let response = ex.response.as_mut().unwrap();
        response.headers = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        response.body = Bytes::from_static(body);
        ex
    }

    #[test]
    fn raw_har_keeps_every_body_byte() {
        for headers in [
            &[("content-type", "image/png")][..],
            &[("content-type", "text/html; charset=iso-8859-1")],
            &[("content-type", "text/plain"), ("content-encoding", "gzip")],
            &[],
        ] {
            let ex = exchange_with_response(headers, PNG);
            let entry = exchange_to_har_entry(&ex);
            assert_eq!(entry.response.content.encoding.as_deref(), Some("base64"));

            let restored = har_entry_to_exchange(&entry).response.unwrap();
            assert_eq!(restored.body, PNG, "{headers:?}");
            assert_eq!(
                is_content_encoded(&restored.headers),
                is_content_encoded(&ex.response.unwrap().headers)
            );
        }
    }

    #[test]
    fn binary_uploads_survive_raw_har_and_are_left_out_of_redacted() {
        let mut ex = make_exchange("POST", "https://example.com/", 200, "", "");
        ex.request.body = Bytes::from_static(PNG);

        let entry = exchange_to_har_entry(&ex);
        assert_eq!(har_entry_to_exchange(&entry).request.body, PNG);

        let data = redacted_har_entry(&ex).request.post_data.unwrap();
        assert_eq!(data.text, "");
        assert!(data.comment.is_some());
    }

    #[test]
    fn redacted_har_leaves_out_bodies_it_cannot_check() {
        for headers in [
            &[("content-type", "image/png")][..],
            &[("content-type", "text/plain"), ("content-encoding", "gzip")],
        ] {
            let ex = exchange_with_response(headers, PNG);
            let content = redacted_har_entry(&ex).response.content;
            assert_eq!(content.text, None, "{headers:?}");
            assert_eq!(content.size, PNG.len() as i64);
            assert!(content.comment.is_some());
        }
    }

    #[test]
    fn redacted_har_masks_credentials_in_urls() {
        let ex = make_exchange(
            "GET",
            "https://example.com/?api_key=abc123&page=2",
            200,
            "",
            "",
        );
        let json = serde_json::to_string(&redacted_har_entry(&ex)).unwrap();
        assert!(!json.contains("abc123"));
        assert!(json.contains("page=2"));
    }

    #[test]
    fn imported_har_from_other_tools_is_already_decompressed() {
        let headers = &[("content-type", "text/plain"), ("content-encoding", "gzip")];
        let mut entry = exchange_to_har_entry(&exchange_with_response(headers, b"readable"));
        entry.oproxy_id = None;

        let response = har_entry_to_exchange(&entry).response.unwrap();
        assert_eq!(&response.body[..], b"readable");
        assert!(!is_content_encoded(&response.headers));
    }

    #[test]
    fn older_exports_without_an_encoding_still_load() {
        let headers = &[("content-type", "image/png")];
        let mut entry = exchange_to_har_entry(&exchange_with_response(headers, PNG));
        entry.response.content.encoding = None;

        assert_eq!(har_entry_to_exchange(&entry).response.unwrap().body, PNG);
    }

    #[test]
    fn har_export_omits_internal_proxy_headers_even_when_raw() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        ex.request
            .headers
            .insert("x-oproxy-admin-token".to_string(), "secret".to_string());
        ex.request
            .headers
            .insert("proxy-connection".to_string(), "Keep-Alive".to_string());
        ex.request
            .headers
            .insert("x-custom".to_string(), "yes".to_string());
        let mut map = IndexMap::new();
        map.insert(ex.id.clone(), ex);

        let har = exchanges_to_har(&map);
        let json = serde_json::to_string(&har).unwrap();

        assert!(!json.contains("x-oproxy-admin-token"));
        assert!(!json.contains("proxy-connection"));
        assert!(json.contains("x-custom"));
    }

    #[test]
    fn redacted_har_masks_request_secret_reflected_in_response_text() {
        let ex = make_exchange(
            "POST",
            "https://api.example.com/login",
            200,
            r#"hello {"token":"secret-value"}"#,
            r#"{"token":"secret-value","name":"dev"}"#,
        );
        let mut map = IndexMap::new();
        map.insert(ex.id.clone(), ex);

        let har = exchanges_to_har_redacted(&map);
        let json = serde_json::to_string(&har).unwrap();

        assert!(json.contains(crate::redaction::REDACTED));
        assert!(!json.contains("secret-value"));
        assert!(json.contains("dev"));
    }

    #[test]
    fn har_entry_get_has_no_post_data() {
        let ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        let entry = exchange_to_har_entry(&ex);
        assert!(entry.request.post_data.is_none());
    }

    #[test]
    fn har_entry_timings_derived_from_metrics() {
        let ex = make_exchange("GET", "https://example.com/", 200, "body", "");
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.timings.wait, 80.0);
        assert_eq!(entry.timings.receive, 20.0);
        assert_eq!(entry.time, 100.0);
    }

    #[test]
    fn har_entry_with_waterfall_timing_fields() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        if let Some(m) = &mut ex.metrics {
            m.dns_ms = Some(10);
            m.tcp_connect_ms = Some(15);
            m.tls_ms = Some(25);
        }
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.timings.dns, Some(10.0));
        assert_eq!(entry.timings.connect, Some(15.0));
        assert_eq!(entry.timings.ssl, Some(25.0));
    }

    /// HAR has -1 for what is not known.
    #[test]
    fn har_does_not_claim_to_know_the_size_of_headers() {
        let entry = exchange_to_har_entry(&make_exchange("GET", "https://a.test/", 200, "", ""));
        let sizes = [entry.request.headers_size, entry.response.headers_size];
        assert_eq!(sizes, [-1, -1]);
    }

    #[test]
    fn har_entry_preserves_oproxy_id() {
        let ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.oproxy_id.as_deref(), Some("test-id"));
    }

    #[test]
    fn har_entry_uses_captured_protocol_for_http_version() {
        // The negotiated upstream protocol is surfaced on export.
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        if let Some(m) = &mut ex.metrics {
            m.protocol = Some("HTTP/2".to_string());
        }
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.response.http_version, "HTTP/2");
    }

    #[test]
    fn har_says_which_bodies_are_incomplete() {
        let mut ex = make_exchange("POST", "https://example.com/", 200, "part", "");
        assert_eq!(exchange_to_har_entry(&ex).response.content.comment, None);
        assert!(exchange_to_har_entry(&ex).request.post_data.is_none());

        ex.metrics.as_mut().unwrap().response_size_bytes = 9;
        ex.tags.push(RESPONSE_CUT.to_string());
        ex.request.full_size = Some(7);
        let entry = exchange_to_har_entry(&ex);
        let comment = entry.response.content.comment.unwrap();
        assert_eq!(comment, "oproxy did not keep all of the 9 bytes.");
        assert_eq!(entry.response.content.size, 9);
        let comment = entry.request.post_data.unwrap().comment.unwrap();
        assert_eq!(comment, "oproxy did not keep all of the 7 bytes.");
    }

    /// Such as a download that broke off, which has no tag if it was small.
    #[test]
    fn har_tells_lost_replies_from_empty_ones() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "", "");
        for (size, comment) in [
            (0, None),
            (9, Some("oproxy did not keep all of the 9 bytes.")),
        ] {
            ex.metrics.as_mut().unwrap().response_size_bytes = size;
            let content = exchange_to_har_entry(&ex).response.content;
            assert_eq!(content.comment.as_deref(), comment);
        }
    }

    /// A replay has to warn about them, wherever the session comes from.
    #[test]
    fn incomplete_requests_stay_so_when_they_are_imported() {
        let mut ex = make_exchange("POST", "https://example.com/", 200, "ok", "part");
        for full_size in [Some(7), None] {
            ex.request.full_size = full_size;
            let har = serde_json::to_string(&exchange_to_har_entry(&ex)).unwrap();
            let imported = har_entry_to_exchange(&serde_json::from_str(&har).unwrap());
            assert_eq!(imported.request.full_size, full_size);
        }
    }

    /// Redaction makes text longer or shorter.
    #[test]
    fn redacted_har_tells_which_bodies_were_incomplete() {
        let secret = r#"{"token":"a"}"#;
        let long_secret = format!(r#"{{"token":"{}"}}"#, "a".repeat(100));
        for (body, lost) in [(secret, 3), (secret, 0), (&*long_secret, 0)] {
            let mut ex = make_exchange("POST", "https://example.com/", 200, body, body);
            let size = body.len() + lost;
            ex.request.full_size = (lost > 0).then_some(size);
            ex.metrics.as_mut().unwrap().response_size_bytes = size;
            if lost > 0 {
                ex.tags.push(RESPONSE_CUT.to_string());
            }
            let comment =
                (lost > 0).then(|| format!("oproxy did not keep all of the {size} bytes."));

            let entry = redacted_har_entry(&ex);
            assert_eq!(entry.response.content.size, size as i64);
            assert_eq!(entry.request.body_size, size as i64);
            let again = exchange_to_har_entry(&har_entry_to_exchange(&entry));
            assert_eq!(again.response.content.comment, comment);
            assert_eq!(again.request.post_data.unwrap().comment, comment);
            assert_eq!(entry.response.content.comment, comment);
            let sent = entry.request.post_data.unwrap();
            assert!(sent.text.contains("[redacted]"), "{}", sent.text);
            assert_eq!(sent.comment, comment);
            assert_eq!(sent.length, ex.request.full_size);
        }
    }

    /// Browsers write protocols and unknown sizes in their own way.
    #[test]
    fn browser_har_shows_protocols_and_sizes_as_oproxy_does() {
        for (written, shown) in [
            ("http/1.0", Some("HTTP/1.0")),
            ("http/1.1", Some("HTTP/1.1")),
            ("http/2.0", Some("HTTP/2")),
            ("h2", Some("HTTP/2")),
            ("h3", Some("HTTP/3")),
            ("", None),
            ("unknown", None),
        ] {
            let ex = make_exchange("POST", "https://example.com/", 200, "reply", "sent");
            let mut entry = exchange_to_har_entry(&ex);
            entry.request.http_version = written.to_string();
            entry.request.body_size = -1;
            entry.response.http_version = written.to_string();
            entry.response.body_size = -1;
            entry.oproxy_id = None;
            let imported = har_entry_to_exchange(&entry);
            assert_eq!(imported.downstream_protocol.as_deref(), shown);
            let exported = exchange_to_har_entry(&imported);
            assert_eq!(exported.request.http_version, shown.unwrap_or("HTTP/1.1"));
            let again = har_entry_to_exchange(&exported);
            assert_eq!(again.downstream_protocol.as_deref(), shown);
            let metrics = imported.metrics.unwrap();
            assert_eq!(metrics.protocol.as_deref(), shown);
            assert_eq!(metrics.request_size_bytes, 4);
            assert_eq!(metrics.response_size_bytes, 5);
        }
    }

    #[test]
    fn har_import_roundtrips_http_version_into_protocol_metric() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        if let Some(m) = &mut ex.metrics {
            m.protocol = Some("HTTP/3".to_string());
        }
        let entry = exchange_to_har_entry(&ex);
        let restored = har_entry_to_exchange(&entry);
        assert_eq!(
            restored.metrics.and_then(|m| m.protocol).as_deref(),
            Some("HTTP/3")
        );
    }

    #[test]
    fn har_roundtrip_preserves_connection_stream_identity() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        ex.connection_id = Some("conn-h2-1".to_string());
        ex.stream_id = Some(7);
        let trailers = &mut ex.response.as_mut().unwrap().trailers;
        trailers.insert("grpc-status", "0");
        trailers.insert("x-api-key", "secret");
        ex.downstream_protocol = Some("HTTP/2".to_string());
        ex.protocol_context = Some(
            crate::core::forward::ProtocolContext::http(
                axum::http::Version::HTTP_2,
                "https",
                crate::core::forward::ApplicationProtocol::Grpc,
                crate::core::forward::BodyMode::StreamMessages,
            )
            .with_identity(ex.connection_id.clone(), ex.stream_id),
        );

        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.connection.as_deref(), Some("conn-h2-1"));
        assert_eq!(entry.oproxy_stream_id, Some(7));
        assert_eq!(entry.oproxy_downstream_protocol.as_deref(), Some("HTTP/2"));

        let restored = har_entry_to_exchange(&entry);
        assert_eq!(restored.connection_id.as_deref(), Some("conn-h2-1"));
        assert_eq!(restored.stream_id, Some(7));
        let trailers = |exchange: &Exchange| exchange.response.as_ref().unwrap().trailers.clone();
        assert_eq!(trailers(&restored), trailers(&ex));
        let redacted = trailers(&har_entry_to_exchange(&redacted_har_entry(&ex)));
        assert_eq!(
            redacted.get("x-api-key").unwrap(),
            crate::redaction::REDACTED
        );
        assert_eq!(redacted.get("grpc-status").unwrap(), "0");
        assert_eq!(restored.downstream_protocol.as_deref(), Some("HTTP/2"));
        assert_eq!(
            restored.protocol_context.as_ref().map(|ctx| ctx.downstream),
            Some(crate::core::forward::WireProtocol::Http2)
        );
    }

    #[test]
    fn har_entry_preserves_notes_and_tags() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        ex.note = Some("important".to_string());
        ex.tags = vec!["prod".to_string(), "auth".to_string()];
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.oproxy_note.as_deref(), Some("important"));
        assert_eq!(entry.oproxy_tags, vec!["prod", "auth"]);
    }

    #[test]
    fn har_entry_version_is_1_2() {
        let map = indexmap::IndexMap::new();
        let har = exchanges_to_har(&map);
        assert_eq!(har.log.version, "1.2");
        assert_eq!(har.log.creator.name, "oproxy");
    }

    // ── har_entry_to_exchange ─────────────────────────────────────────────────

    #[test]
    fn har_roundtrip_preserves_method_url_status() {
        let ex = make_exchange(
            "PUT",
            "https://api.example.com/item/1",
            200,
            "updated",
            r#"{"name":"x"}"#,
        );
        let entry = exchange_to_har_entry(&ex);
        let ex2 = har_entry_to_exchange(&entry);
        assert_eq!(ex2.request.method, "PUT");
        assert_eq!(ex2.request.uri, "https://api.example.com/item/1");
        assert_eq!(ex2.response.as_ref().unwrap().status, 200);
    }

    #[test]
    fn har_roundtrip_preserves_note_and_tags() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        ex.note = Some("test note".to_string());
        ex.tags = vec!["staging".to_string()];
        let entry = exchange_to_har_entry(&ex);
        let ex2 = har_entry_to_exchange(&entry);
        assert_eq!(ex2.note.as_deref(), Some("test note"));
        assert_eq!(ex2.tags, vec!["staging"]);
    }

    #[test]
    fn har_roundtrip_preserves_request_body() {
        let ex = make_exchange("POST", "https://example.com/", 201, "", r#"{"k":"v"}"#);
        let entry = exchange_to_har_entry(&ex);
        let ex2 = har_entry_to_exchange(&entry);
        assert!(ex2.request.body_text().contains("k"));
    }

    #[test]
    fn har_roundtrip_preserves_waterfall_timing() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        if let Some(m) = &mut ex.metrics {
            m.dns_ms = Some(5);
            m.tcp_connect_ms = Some(10);
            m.tls_ms = Some(20);
        }
        let entry = exchange_to_har_entry(&ex);
        let ex2 = har_entry_to_exchange(&entry);
        let m = ex2.metrics.unwrap();
        assert_eq!(m.dns_ms, Some(5));
        assert_eq!(m.tcp_connect_ms, Some(10));
        assert_eq!(m.tls_ms, Some(20));
    }

    #[test]
    fn har_roundtrip_preserves_full_ttfb_with_setup_timing() {
        let mut ex = make_exchange("GET", "https://example.com/", 200, "ok", "");
        if let Some(m) = &mut ex.metrics {
            m.ttfb_ms = 95;
            m.dns_ms = Some(5);
            m.tcp_connect_ms = Some(10);
            m.tls_ms = Some(20);
        }
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.timings.wait, 60.0);

        let ex2 = har_entry_to_exchange(&entry);
        let response = ex2.response.unwrap();
        let metrics = ex2.metrics.unwrap();
        assert_eq!(response.ttfb_ms, 95);
        assert_eq!(metrics.ttfb_ms, 95);
    }

    #[test]
    fn har_entry_without_response_has_status_zero() {
        let ex = make_exchange("GET", "https://example.com/", 0, "", "");
        let entry = exchange_to_har_entry(&ex);
        assert_eq!(entry.response.status, 0);
    }

    // ── parse_query_string ────────────────────────────────────────────────────

    #[test]
    fn parse_query_string_extracts_params() {
        let qs = parse_query_string("https://example.com/search?q=hello&page=2");
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].name, "q");
        assert_eq!(qs[0].value, "hello");
        assert_eq!(qs[1].name, "page");
        assert_eq!(qs[1].value, "2");
    }

    #[test]
    fn parse_query_string_empty_for_no_query() {
        assert!(parse_query_string("https://example.com/path").is_empty());
    }

    // ── har serde roundtrip ───────────────────────────────────────────────────

    #[test]
    fn har_serialises_and_deserialises() {
        let ex = make_exchange("GET", "https://example.com/", 200, "hello", "");
        let mut map = indexmap::IndexMap::new();
        map.insert(ex.id.clone(), ex);
        let har = exchanges_to_har(&map);
        let json = serde_json::to_string(&har).unwrap();
        let har2: Har = serde_json::from_str(&json).unwrap();
        assert_eq!(har2.log.entries.len(), 1);
        assert_eq!(har2.log.entries[0].request.method, "GET");
    }

    #[test]
    fn har_full_import_roundtrip() {
        let mut map = indexmap::IndexMap::new();
        for i in 0..3 {
            let mut ex = make_exchange("GET", &format!("https://example.com/{}", i), 200, "ok", "");
            ex.id = format!("id-{}", i);
            map.insert(ex.id.clone(), ex);
        }
        let har = exchanges_to_har(&map);
        let imported = har_to_exchanges(&har);
        assert_eq!(imported.len(), 3);
    }

    /// A file can hold any timing, and what oproxy imports it must export again.
    #[test]
    fn extreme_timings_survive_a_round_trip() {
        let mut exchange = make_exchange("GET", "https://api.test/x", 200, "", "");
        exchange.metrics = Some(InspectionMetrics {
            dns_ms: Some(u64::MAX),
            tls_ms: Some(u64::MAX),
            ..Default::default()
        });
        let imported = har_entry_to_exchange(&exchange_to_har_entry(&exchange));
        assert_eq!(imported.metrics.unwrap().dns_ms, Some(u64::MAX));
    }

    #[test]
    fn browser_har_keeps_web_sockets_and_blocked_requests() {
        let entry = |url: &str, status: u16, extra: serde_json::Value| {
            let mut entry = serde_json::json!({
                "startedDateTime": "2026-01-01T00:00:00Z", "time": 5.0, "cache": {},
                "request": {
                    "method": "GET", "url": url, "httpVersion": "", "headers": [], "cookies": [],
                    "queryString": [], "headersSize": -1, "bodySize": 0,
                },
                "response": {
                    "status": status, "statusText": "", "httpVersion": "", "headers": [],
                    "cookies": [], "content": {"size": 0, "mimeType": "x-unknown"},
                    "redirectURL": "", "headersSize": -1, "bodySize": -1,
                },
                "timings": {"send": 0.0, "wait": 5.0, "receive": 0.0},
            });
            entry
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            har_entry_to_exchange(&serde_json::from_value(entry).unwrap())
        };
        let messages = serde_json::json!([
            {"type": "send", "time": 1767225600.5, "opcode": 1, "data": "hi"},
            {"type": "receive", "time": 1767225601.0, "opcode": 2, "data": "AAH/"},
        ]);
        let extra = serde_json::json!({"_webSocketMessages": messages});
        let socket = entry("wss://a.test/live", 101, extra);
        assert_eq!(socket.app_label(), "WebSocket");
        assert_eq!(socket.ws_frames[0].payload_text.as_deref(), Some("hi"));
        assert_eq!(socket.ws_frames[1].payload_hex.as_deref(), Some("0001ff"));
        assert_eq!(socket.ws_frames[1].payload_len, 3);
        let exported = exchange_to_har_entry(&socket).web_socket_messages;
        assert_eq!(serde_json::to_value(exported).unwrap(), messages);

        let error = serde_json::json!({"_error": "net::ERR_BLOCKED_BY_CLIENT"});
        let blocked = entry("https://ads.test/", 0, error);
        assert!(blocked.response.is_none());
        // It took time, so there is something to show.
        assert_eq!(blocked.metrics.unwrap().latency_ms, 5);
        let note = blocked.note.unwrap();
        assert!(note.contains("ERR_BLOCKED_BY_CLIENT"), "{note}");
    }

    #[test]
    fn frames_keep_their_length_and_time() {
        let frame = WsFrame {
            direction: WsDirection::ClientToServer,
            opcode: 1,
            payload_text: Some("start of it".into()),
            payload_hex: None,
            payload_len: 1000,
            timestamp: chrono::DateTime::from_timestamp_micros(1_767_225_600_000_249).unwrap(),
        };
        let json = serde_json::to_string(&HarWebSocketMessage::from_frame(&frame)).unwrap();
        let read: HarWebSocketMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(read.to_frame().payload_len, 1000);
        assert_eq!(read.to_frame().timestamp, frame.timestamp);
    }
}
