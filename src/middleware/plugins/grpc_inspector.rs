use async_trait::async_trait;
use bytes::Bytes;

use crate::core::forward::encode_grpc_frame;
use crate::middleware::plugins::breakpoints::{
    BreakpointContext, BreakpointManager, BreakpointResolution,
};
use crate::middleware::{
    BodyObserver, HeaderMap, Middleware, MiddlewareAction, RequestContext, ResponseContext,
    StreamEnd, is_grpc,
};
use crate::session::{GrpcField, GrpcInfo, GrpcMessage, SharedSessionManager};
use std::sync::Arc;

pub struct GrpcInspectorMiddleware {
    pub session_manager: SharedSessionManager,
    pub breakpoint_manager: Arc<BreakpointManager>,
}

impl GrpcInspectorMiddleware {
    pub fn is_grpc(ctx: &RequestContext) -> bool {
        is_grpc(&ctx.headers)
    }

    /// Parse service and method from URI pattern `/package.ServiceName/MethodName`.
    pub fn parse_uri(uri: &str) -> (Option<String>, Option<String>) {
        let path = uri
            .trim_start_matches("http://")
            .trim_start_matches("https://");
        let path = if let Some(slash) = path.find('/') {
            &path[slash..]
        } else {
            path
        };
        let parts: Vec<&str> = path.trim_start_matches('/').splitn(2, '/').collect();
        if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            (Some(parts[0].to_string()), Some(parts[1].to_string()))
        } else if parts.len() == 1 && !parts[0].is_empty() {
            (Some(parts[0].to_string()), None)
        } else {
            (None, None)
        }
    }

    /// Decode a gRPC framed message:
    /// [1 byte: compressed flag][4 bytes: big-endian message length][N bytes: protobuf]
    #[cfg(test)]
    pub fn decode_grpc_frame(data: &[u8]) -> Option<(bool, Vec<u8>)> {
        if data.len() < 5 {
            return None;
        }
        let compressed = data[0] != 0;
        let msg_len = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
        if data.len() < 5 + msg_len {
            return None;
        }
        Some((compressed, data[5..5 + msg_len].to_vec()))
    }

    /// Wire-format decode without schema — extracts field_number, wire_type, value.
    pub fn decode_wire_format(data: &[u8]) -> Vec<GrpcField> {
        let mut fields = Vec::new();
        let mut pos = 0;

        while pos < data.len() {
            // Read varint tag
            let (tag, n) = match read_varint(data, pos) {
                Some(v) => v,
                None => break,
            };
            pos += n;
            let field_number = (tag >> 3) as u32;
            let wire_type = (tag & 0x7) as u8;

            let value = match wire_type {
                0 => {
                    // Varint
                    match read_varint(data, pos) {
                        Some((v, n)) => {
                            pos += n;
                            serde_json::Value::Number(v.into())
                        }
                        None => break,
                    }
                }
                1 => {
                    // 64-bit
                    if pos + 8 > data.len() {
                        break;
                    }
                    let bytes = &data[pos..pos + 8];
                    pos += 8;
                    let hex = bytes
                        .iter()
                        .map(|b| format!("{:02x}", b))
                        .collect::<String>();
                    serde_json::Value::String(hex)
                }
                2 => {
                    // Length-delimited
                    match read_varint(data, pos) {
                        Some((len, n)) => {
                            pos += n;
                            // The peer picks this length, so it can overflow.
                            let Some(bytes) = usize::try_from(len)
                                .ok()
                                .and_then(|len| pos.checked_add(len))
                                .and_then(|end| data.get(pos..end))
                            else {
                                break;
                            };
                            pos += bytes.len();
                            // Try to decode as UTF-8 string, else hex
                            match std::str::from_utf8(bytes) {
                                Ok(s) => serde_json::Value::String(s.to_string()),
                                Err(_) => {
                                    let hex = bytes
                                        .iter()
                                        .map(|b| format!("{:02x}", b))
                                        .collect::<String>();
                                    serde_json::Value::String(hex)
                                }
                            }
                        }
                        None => break,
                    }
                }
                5 => {
                    // 32-bit
                    if pos + 4 > data.len() {
                        break;
                    }
                    let bytes = &data[pos..pos + 4];
                    pos += 4;
                    let hex = bytes
                        .iter()
                        .map(|b| format!("{:02x}", b))
                        .collect::<String>();
                    serde_json::Value::String(hex)
                }
                _ => {
                    // Unknown wire type — stop parsing
                    break;
                }
            };

            fields.push(GrpcField {
                field_number,
                wire_type,
                value,
            });
        }
        fields
    }
}

fn read_varint(data: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    let start = pos;
    loop {
        if pos >= data.len() || shift >= 64 {
            return None;
        }
        let byte = data[pos];
        pos += 1;
        result |= ((byte & 0x7f) as u64) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            break;
        }
    }
    Some((result, pos - start))
}

/// Incremental gRPC frame splitter for the streaming forwarder.
///
/// gRPC length-prefixed framing is `[1B compressed flag][4B big-endian length]
/// [N bytes message]`. On an HTTP/2 (or h3) stream these frames arrive split
/// across, or coalesced within, arbitrary network chunks. `push` buffers bytes
/// and returns every *complete* message it can, leaving any partial trailing
/// frame buffered for the next chunk. This is what makes `needs_full_body` apply
/// **per message, not per stream** (`Granularity::Messages`): each
/// message is delivered whole to the inspector while the stream is never buffered.
#[derive(Debug, Default)]
pub struct GrpcFrameSplitter {
    buf: Vec<u8>,
    /// Rest of a message that is too large to keep.
    skip: usize,
    /// Larger messages are reported without their content.
    limit: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GrpcFrame {
    pub compressed: bool,
    pub length: u32,
    pub message: Vec<u8>,
}

impl GrpcFrameSplitter {
    const HEADER: usize = 5;

    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a chunk and returns every complete message now available. A partial
    /// trailing one stays buffered.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<GrpcFrame> {
        let skipped = self.skip.min(chunk.len());
        self.skip -= skipped;
        self.buf.extend_from_slice(&chunk[skipped..]);

        let mut frames = Vec::new();
        let mut start = 0;
        while let Some(&[flag, a, b, c, d]) = self.buf[start..].first_chunk() {
            let length = u32::from_be_bytes([a, b, c, d]);
            let end = start + Self::HEADER + length as usize;
            let kept = if self.limit.is_some_and(|limit| length as usize > limit) {
                self.skip = end.saturating_sub(self.buf.len());
                0
            } else if end > self.buf.len() {
                break;
            } else {
                length as usize
            };
            let message = start + Self::HEADER..start + Self::HEADER + kept;
            frames.push(GrpcFrame {
                compressed: flag != 0,
                length,
                message: self.buf[message].to_vec(),
            });
            start = end.min(self.buf.len());
        }
        self.buf.drain(..start);
        frames
    }

    pub fn is_between_messages(&self) -> bool {
        self.buf.is_empty() && self.skip == 0
    }

    /// Number of buffered bytes belonging to an as-yet-incomplete frame.
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

impl GrpcInspectorMiddleware {
    fn message_from_frame(direction: &str, frame: &GrpcFrame) -> GrpcMessage {
        GrpcMessage {
            direction: direction.to_string(),
            compressed: frame.compressed,
            length: frame.length,
            fields: Self::decode_wire_format(&frame.message),
        }
    }

    /// What is known of a call before it is answered.
    pub(crate) fn describe_call(uri: &str, body: &[u8]) -> GrpcInfo {
        let (service, method) = Self::parse_uri(uri);
        GrpcInfo {
            service,
            method,
            messages: Self::messages_in("request", body),
            grpc_status: None,
            grpc_status_message: None,
        }
    }

    /// Every complete message in a buffered body.
    pub(crate) fn messages_in(direction: &str, body: &[u8]) -> Vec<GrpcMessage> {
        GrpcFrameSplitter::new()
            .push(body)
            .iter()
            .map(|frame| Self::message_from_frame(direction, frame))
            .collect()
    }
}

#[async_trait]
impl Middleware for GrpcInspectorMiddleware {
    fn name(&self) -> &str {
        "GrpcInspectorMiddleware"
    }

    fn body_hint(&self, head: &RequestContext) -> crate::core::forward::BodyHint {
        if Self::is_grpc(head) {
            crate::core::forward::BodyHint::StreamingInspect {
                granularity: crate::core::forward::Granularity::Messages,
            }
        } else {
            crate::core::forward::BodyHint::FullBody
        }
    }

    fn stream_observer(
        &self,
        req: &RequestContext,
        _body_limit: usize,
    ) -> Option<Box<dyn BodyObserver>> {
        if !Self::is_grpc(req) {
            return None;
        }
        let session_id = req.session_id.clone()?;
        Some(Box::new(GrpcStreamObserver {
            session_manager: self.session_manager.clone(),
            breakpoint_manager: self.breakpoint_manager.clone(),
            session_id,
            request: req.clone(),
            response_head: None,
            sent: MessageStream::default(),
            received: MessageStream::default(),
        }))
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        if !Self::is_grpc(ctx) {
            return MiddlewareAction::Continue;
        }
        // On the streaming path the body is empty here, and the
        // GrpcStreamObserver decodes the messages as they pass.
        ctx.inspector.grpc = Some(Self::describe_call(&ctx.uri, &ctx.body));
        MiddlewareAction::Continue
    }

    async fn on_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction {
        // A streamed response has not arrived yet; its observer records it.
        if ctx.response_body_observer_pending || !is_grpc(&ctx.headers) {
            return MiddlewareAction::Continue;
        }
        if let Some(id) = &ctx.session_id {
            for message in Self::messages_in("response", &ctx.body) {
                self.session_manager.append_grpc_message(id, message);
            }
            let result = grpc_result(&ctx.headers, &ctx.trailers);
            self.session_manager.record_grpc_status(id, result);
        }
        MiddlewareAction::Continue
    }
}

/// Where a call reports its result: after the body, or in the headers if it
/// failed before sending one.
pub(crate) fn grpc_result<'a>(headers: &'a HeaderMap, trailers: &'a HeaderMap) -> &'a HeaderMap {
    if trailers.contains_key("grpc-status") {
        trailers
    } else {
        headers
    }
}

// ── GrpcStreamObserver ───────────────────────────────────────────────────────

/// Passing messages larger than this are listed without their content, so that
/// watching a call does not hold them in memory. gRPC has the same default limit.
const MAX_SHOWN_MESSAGE: usize = 4 * 1024 * 1024;

/// One direction of a call.
#[derive(Default)]
struct MessageStream {
    splitter: GrpcFrameSplitter,
    /// Whether messages wait to be complete, so that a breakpoint can stop them.
    holding: bool,
}

/// Per-stream observer for gRPC exchanges. Splits the bidirectional byte stream
/// into length-prefixed messages and records each one as it passes, so a call
/// that stays open can be followed. Created by
/// [`GrpcInspectorMiddleware::stream_observer`].
struct GrpcStreamObserver {
    session_manager: SharedSessionManager,
    breakpoint_manager: Arc<BreakpointManager>,
    session_id: String,
    request: RequestContext,
    response_head: Option<ResponseContext>,
    sent: MessageStream,
    received: MessageStream,
}

#[async_trait]
impl BodyObserver for GrpcStreamObserver {
    async fn on_request_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        self.handle_frames("request", chunk).await
    }

    async fn on_response_head(&mut self, res: &ResponseContext, _start: std::time::Instant) {
        self.response_head = Some(res.clone());
    }

    async fn on_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        self.handle_frames("response", chunk).await
    }

    async fn finish(self: Box<Self>, end: &StreamEnd<'_>) {
        if let Some(head) = &self.response_head {
            let result = grpc_result(&head.headers, end.trailers);
            self.session_manager
                .record_grpc_status(&self.session_id, result);
        }
    }
}

impl GrpcStreamObserver {
    async fn handle_frames(&mut self, direction: &str, chunk: Bytes) -> Option<Bytes> {
        let hold = self.breakpoint_manager.has_frame_rules().await;
        let stream = if direction == "request" {
            &mut self.sent
        } else {
            &mut self.received
        };
        // Switch only between messages: half of one may be on its way already.
        if stream.splitter.is_between_messages() {
            stream.holding = hold;
            stream.splitter.limit = (!hold).then_some(MAX_SHOWN_MESSAGE);
        }
        let holding = stream.holding;
        let messages = stream.splitter.push(&chunk);
        if !holding {
            for frame in &messages {
                self.record_message(direction, frame);
            }
            return Some(chunk);
        }

        let mut out = Vec::new();
        for mut frame in messages {
            match self
                .pause_message(direction, frame.compressed, &frame.message)
                .await
            {
                BreakpointResolution::Continue => {}
                BreakpointResolution::Drop => continue,
                BreakpointResolution::Modify(ctx) => {
                    frame.message = match *ctx {
                        BreakpointContext::Request(req) => req.body.to_vec(),
                        BreakpointContext::Response(res) => res.body.to_vec(),
                    };
                    frame.length = frame.message.len() as u32;
                }
            }
            self.record_message(direction, &frame);
            out.extend_from_slice(&encode_grpc_frame(frame.compressed, &frame.message));
        }
        Some(Bytes::from(out))
    }

    async fn pause_message(
        &self,
        direction: &str,
        compressed: bool,
        proto: &[u8],
    ) -> BreakpointResolution {
        let context = if direction == "request" {
            BreakpointContext::Request(Box::new(self.message_request_context(compressed, proto)))
        } else {
            BreakpointContext::Response(Box::new(self.message_response_context(compressed, proto)))
        };
        self.breakpoint_manager
            .pause_frame(&self.session_manager, &self.session_id, context)
            .await
    }

    fn record_message(&self, direction: &str, frame: &GrpcFrame) {
        self.session_manager.append_grpc_message(
            &self.session_id,
            GrpcInspectorMiddleware::message_from_frame(direction, frame),
        );
    }

    fn message_protocol_context(&self) -> crate::core::forward::ProtocolContext {
        let mut ctx = self.request.protocol_context.clone().unwrap_or_default();
        ctx.application = crate::core::forward::ApplicationProtocol::Grpc;
        ctx.body_mode = crate::core::forward::BodyMode::StreamMessages;
        ctx
    }

    fn message_request_context(&self, compressed: bool, proto: &[u8]) -> RequestContext {
        let mut ctx = self.request.clone();
        ctx.session_id = Some(self.session_id.clone());
        ctx.body = Bytes::copy_from_slice(proto);
        ctx.protocol_context = Some(self.message_protocol_context());
        ctx.headers
            .insert("x-oproxy-grpc-direction".to_string(), "request".to_string());
        ctx.headers.insert(
            "x-oproxy-grpc-compressed".to_string(),
            compressed.to_string(),
        );
        ctx
    }

    fn message_response_context(&self, compressed: bool, proto: &[u8]) -> ResponseContext {
        let mut ctx = self
            .response_head
            .clone()
            .unwrap_or_else(|| ResponseContext {
                status: 200,
                request_uri: self.request.uri.clone(),
                session_id: Some(self.session_id.clone()),
                request_host: self.request.host.clone(),
                request_method: self.request.method.clone(),
                protocol_context: Some(self.message_protocol_context()),
                ..Default::default()
            });
        if ctx.request_uri.is_empty() {
            ctx.request_uri = self.request.uri.clone();
        }
        if ctx.request_host.is_empty() {
            ctx.request_host = self.request.host.clone();
        }
        if ctx.request_method.is_empty() {
            ctx.request_method = self.request.method.clone();
        }
        ctx.session_id = Some(self.session_id.clone());
        ctx.body = Bytes::copy_from_slice(proto);
        ctx.protocol_context = Some(self.message_protocol_context());
        ctx.headers.insert(
            "x-oproxy-grpc-direction".to_string(),
            "response".to_string(),
        );
        ctx.headers.insert(
            "x-oproxy-grpc-compressed".to_string(),
            compressed.to_string(),
        );
        ctx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::plugins::breakpoints::{BreakpointTier, BreakpointType};
    fn make_ctx(content_type: &str, uri: &str) -> RequestContext {
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("content-type", content_type.to_string());
        RequestContext {
            method: "POST".to_string(),
            uri: uri.to_string(),
            headers,
            body: bytes::Bytes::new(),
            host: "api.example.com".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn buffered_messages_are_decoded_in_both_directions() {
        let sm = make_sm();
        let mw = make_mw(sm.clone());
        let mut req = make_ctx("application/grpc", "/echo.Echo/Unary");
        req.body = encode_grpc_frame(false, b"\x0a\x02hi").into();
        mw.on_request(&mut req).await;
        let inspector = req.inspector.clone();
        sm.record_request("call".into(), req);
        sm.update_inspector_data("call", inspector);

        let mut res = ResponseContext {
            session_id: Some("call".into()),
            headers: grpc_ctx("/").headers,
            body: [
                encode_grpc_frame(false, b"\x0a\x03one"),
                encode_grpc_frame(false, b"\x0a\x03two"),
            ]
            .concat()
            .into(),
            ..Default::default()
        };
        mw.on_response(&mut res).await;
        sm.flush().await;

        let data = sm.get_session("call").unwrap().inspector_data.unwrap();
        let shown: Vec<_> = (data.grpc.unwrap().messages.iter())
            .map(|m| (m.direction.clone(), m.fields[0].value.clone()))
            .collect();
        assert_eq!(
            shown,
            [("request", "hi"), ("response", "one"), ("response", "two")]
                .map(|(direction, text)| (direction.to_string(), text.into()))
        );
    }

    #[test]
    fn grpc_content_type_detected() {
        let ctx = make_ctx("application/grpc", "/pkg.Service/Method");
        assert!(GrpcInspectorMiddleware::is_grpc(&ctx));
    }

    #[test]
    fn grpc_proto_content_type_detected() {
        let ctx = make_ctx("application/grpc+proto", "/pkg.Service/Method");
        assert!(GrpcInspectorMiddleware::is_grpc(&ctx));
    }

    #[test]
    fn non_grpc_not_detected() {
        let ctx = make_ctx("application/json", "/api");
        assert!(!GrpcInspectorMiddleware::is_grpc(&ctx));
    }

    #[test]
    fn service_and_method_extracted_from_uri() {
        let (svc, method) = GrpcInspectorMiddleware::parse_uri("/pkg.UserService/GetUser");
        assert_eq!(svc.as_deref(), Some("pkg.UserService"));
        assert_eq!(method.as_deref(), Some("GetUser"));
    }

    #[test]
    fn uri_with_host_prefix_parsed() {
        let (svc, method) =
            GrpcInspectorMiddleware::parse_uri("http://api.example.com/pkg.Service/Method");
        assert_eq!(svc.as_deref(), Some("pkg.Service"));
        assert_eq!(method.as_deref(), Some("Method"));
    }

    #[test]
    fn empty_uri_returns_none() {
        let (svc, method) = GrpcInspectorMiddleware::parse_uri("/");
        assert!(svc.is_none());
        assert!(method.is_none());
    }

    #[test]
    fn grpc_frame_parsed_correctly() {
        // Build a valid gRPC frame: [0x00][0x00 0x00 0x00 0x05][proto bytes]
        let proto = b"\x0a\x03foo"; // field 1, wire type 2, "foo"
        let mut frame = vec![0u8, 0, 0, 0, proto.len() as u8];
        frame.extend_from_slice(proto);
        let (compressed, data) = GrpcInspectorMiddleware::decode_grpc_frame(&frame).unwrap();
        assert!(!compressed);
        assert_eq!(data, proto);
    }

    #[test]
    fn compressed_frame_flag_set() {
        let proto = b"\x0a\x03foo";
        let mut frame = vec![0x01u8, 0, 0, 0, proto.len() as u8]; // compressed flag = 1
        frame.extend_from_slice(proto);
        let (compressed, _) = GrpcInspectorMiddleware::decode_grpc_frame(&frame).unwrap();
        assert!(compressed);
    }

    #[test]
    fn short_frame_returns_none() {
        assert!(GrpcInspectorMiddleware::decode_grpc_frame(&[0x00, 0x00]).is_none());
    }

    #[test]
    fn wire_format_varint_field_extracted() {
        // field 1, wire type 0 (varint), value 42
        // tag = (1 << 3) | 0 = 0x08, value = 42
        let data = vec![0x08u8, 0x2a];
        let fields = GrpcInspectorMiddleware::decode_wire_format(&data);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_number, 1);
        assert_eq!(fields[0].wire_type, 0);
        assert_eq!(fields[0].value, serde_json::json!(42));
    }

    #[test]
    fn wire_format_stops_at_a_length_that_overflows() {
        let mut data = vec![0x08, 0x01, 0x12];
        data.extend([0xff; 9]);
        data.push(0x01);
        assert_eq!(GrpcInspectorMiddleware::decode_wire_format(&data).len(), 1);
    }

    #[test]
    fn wire_format_string_field_extracted() {
        // field 1, wire type 2 (length-delimited), value "hi"
        // tag = 0x0a, length = 2, "hi"
        let data = vec![0x0au8, 0x02, b'h', b'i'];
        let fields = GrpcInspectorMiddleware::decode_wire_format(&data);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].value, serde_json::json!("hi"));
    }

    #[test]
    fn empty_proto_gives_no_fields() {
        let fields = GrpcInspectorMiddleware::decode_wire_format(&[]);
        assert!(fields.is_empty());
    }

    fn grpc_frame(compressed: bool, proto: &[u8]) -> Vec<u8> {
        let mut f = vec![if compressed { 1 } else { 0 }];
        f.extend_from_slice(&(proto.len() as u32).to_be_bytes());
        f.extend_from_slice(proto);
        f
    }

    #[test]
    fn splitter_emits_single_complete_frame() {
        let mut s = GrpcFrameSplitter::new();
        let out = s.push(&grpc_frame(false, b"\x0a\x03foo"));
        assert_eq!(out.len(), 1);
        assert!(!out[0].compressed);
        assert_eq!(out[0].message, b"\x0a\x03foo");
        assert_eq!(s.pending(), 0);
    }

    #[test]
    fn splitter_emits_multiple_frames_in_one_chunk() {
        let mut s = GrpcFrameSplitter::new();
        let mut chunk = grpc_frame(false, b"aa");
        chunk.extend_from_slice(&grpc_frame(true, b"bbbb"));
        let out = s.push(&chunk);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].message, b"aa");
        assert!(
            out[1].compressed,
            "second frame's compressed flag must be set"
        );
        assert_eq!(out[1].message, b"bbbb");
        assert_eq!(s.pending(), 0);
    }

    #[test]
    fn splitter_reassembles_frame_split_across_chunks() {
        let mut s = GrpcFrameSplitter::new();
        let frame = grpc_frame(false, b"hello-message");
        let (a, b) = frame.split_at(4); // split mid-header
        assert!(s.push(a).is_empty(), "partial header yields nothing yet");
        assert!(s.pending() > 0);
        let out = s.push(b);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message, b"hello-message");
        assert_eq!(s.pending(), 0);
    }

    #[test]
    fn splitter_keeps_trailing_partial_frame_buffered() {
        let mut s = GrpcFrameSplitter::new();
        let mut chunk = grpc_frame(false, b"complete");
        chunk.extend_from_slice(&[0, 0, 0, 0, 10, b'p']); // header claims 10, only 1 byte
        let out = s.push(&chunk);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message, b"complete");
        assert_eq!(
            s.pending(),
            6,
            "the incomplete trailing frame stays buffered"
        );
    }

    #[test]
    fn splitter_lists_large_messages_without_keeping_them() {
        let mut s = GrpcFrameSplitter {
            limit: Some(3),
            ..Default::default()
        };
        let bytes = [
            grpc_frame(false, b"ok"),
            grpc_frame(true, b"too large"),
            grpc_frame(false, b"yes"),
        ]
        .concat();
        let mut frames = Vec::new();
        for byte in bytes {
            frames.extend(s.push(&[byte]));
            assert!(s.pending() < 5 + 3);
        }
        let shown: Vec<_> = frames
            .iter()
            .map(|f| (f.length, f.message.as_slice()))
            .collect();
        assert_eq!(shown, [(2, &b"ok"[..]), (9, b""), (3, b"yes")]);
        assert!(s.is_between_messages());
    }

    #[test]
    fn message_from_frame_decodes_fields_and_direction() {
        // field 1, wire type 2, "hi"
        let msg = GrpcInspectorMiddleware::message_from_frame(
            "response",
            &GrpcFrame {
                compressed: true,
                length: 4,
                message: vec![0x0a, 0x02, b'h', b'i'],
            },
        );
        assert_eq!(msg.direction, "response");
        assert!(msg.compressed);
        assert_eq!(msg.length, 4);
        assert_eq!(msg.fields.len(), 1);
        assert_eq!(msg.fields[0].value, serde_json::json!("hi"));
    }

    // ── GrpcStreamObserver tests ──────────────────────────────────────────────

    fn make_sm() -> crate::session::SharedSessionManager {
        std::sync::Arc::new(crate::session::SessionManager::new(10_000))
    }

    fn make_mw(sm: crate::session::SharedSessionManager) -> GrpcInspectorMiddleware {
        make_mw_with_breakpoints(sm, std::sync::Arc::new(BreakpointManager::new()))
    }

    fn make_mw_with_breakpoints(
        sm: crate::session::SharedSessionManager,
        breakpoint_manager: std::sync::Arc<BreakpointManager>,
    ) -> GrpcInspectorMiddleware {
        GrpcInspectorMiddleware {
            session_manager: sm,
            breakpoint_manager,
        }
    }

    fn grpc_ctx(uri: &str) -> RequestContext {
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("content-type", "application/grpc+proto".to_string());
        RequestContext {
            method: "POST".to_string(),
            uri: uri.to_string(),
            headers,
            host: "grpc.example.com".to_string(),
            session_id: Some("sess-1".to_string()),
            protocol_context: Some(crate::core::forward::ProtocolContext {
                downstream: crate::core::forward::WireProtocol::Http2,
                upstream: None,
                application: crate::core::forward::ApplicationProtocol::Grpc,
                body_mode: crate::core::forward::BodyMode::StreamMessages,
                scheme: "https".to_string(),
                connection_id: None,
                stream_id: None,
            }),
            ..Default::default()
        }
    }

    fn frame_breakpoint_rule(
        path: &str,
        bp_type: BreakpointType,
    ) -> crate::middleware::plugins::breakpoints::BreakpointRule {
        crate::middleware::plugins::breakpoints::BreakpointRule {
            id: "grpc-frame-bp".to_string(),
            location: crate::middleware::matcher::Location {
                path: Some(path.to_string()),
                mode: crate::middleware::matcher::MatchMode::Regex,
                ..Default::default()
            },
            bp_type,
            tier: BreakpointTier::Frame,
            enabled: true,
        }
    }

    async fn auto_resolve(
        manager: std::sync::Arc<BreakpointManager>,
        resolution: BreakpointResolution,
    ) {
        tokio::spawn(async move {
            loop {
                let pending = manager.pending.read().await;
                if let Some(id) = pending.keys().next().cloned() {
                    drop(pending);
                    let _ = manager.resolve_breakpoint(&id, resolution).await;
                    return;
                }
                drop(pending);
                tokio::time::sleep(tokio::time::Duration::from_millis(2)).await;
            }
        });
    }

    /// Records a call the way the request chain does.
    async fn record_call(sm: &crate::session::SharedSessionManager, mut ctx: RequestContext) {
        make_mw(sm.clone()).on_request(&mut ctx).await;
        let inspector = ctx.inspector.clone();
        sm.record_request("sess-1".to_string(), ctx);
        sm.update_inspector_data("sess-1", inspector);
        sm.flush().await;
    }

    static NO_TRAILERS: std::sync::LazyLock<HeaderMap> = std::sync::LazyLock::new(HeaderMap::new);

    fn end() -> StreamEnd<'static> {
        StreamEnd {
            trailers: &NO_TRAILERS,
            error: None,
        }
    }

    fn empty_res() -> crate::middleware::ResponseContext {
        crate::middleware::ResponseContext {
            status: 200,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn observer_decodes_request_and_response_messages_in_order() {
        let sm = make_sm();
        record_call(&sm, grpc_ctx("/pkg.Svc/Method")).await;
        let mw = make_mw(sm.clone());
        let req = grpc_ctx("/pkg.Svc/Method");
        let mut obs = mw.stream_observer(&req, usize::MAX).unwrap();

        let req_frame = grpc_frame(false, &[0x0a, 0x03, b'r', b'e', b'q']); // "req"
        let forwarded_req = obs.on_request_chunk(Bytes::from(req_frame.clone())).await;
        assert_eq!(forwarded_req.as_deref(), Some(req_frame.as_slice()));

        obs.on_response_head(&empty_res(), std::time::Instant::now())
            .await;

        let res_frame = grpc_frame(false, &[0x0a, 0x03, b'r', b'e', b's']); // "res"
        let forwarded_res = obs.on_chunk(Bytes::from(res_frame.clone())).await;
        assert_eq!(forwarded_res.as_deref(), Some(res_frame.as_slice()));

        obs.finish(&end()).await;
        sm.flush().await;

        // update_inspector_data is queued; peek via get_session
        let ex = sm.get_session("sess-1").unwrap();
        let grpc = ex.inspector_data.as_ref().unwrap().grpc.as_ref().unwrap();
        assert_eq!(grpc.service.as_deref(), Some("pkg.Svc"));
        assert_eq!(grpc.method.as_deref(), Some("Method"));
        assert_eq!(grpc.messages.len(), 2);
        assert_eq!(grpc.messages[0].direction, "request");
        assert_eq!(grpc.messages[1].direction, "response");
    }

    #[tokio::test]
    async fn observer_reassembles_frame_split_across_chunks() {
        let sm = make_sm();
        record_call(&sm, grpc_ctx("/pkg.Svc/Bidi")).await;
        let mw = make_mw(sm.clone());
        let req = grpc_ctx("/pkg.Svc/Bidi");
        let mut obs = mw.stream_observer(&req, usize::MAX).unwrap();
        obs.on_response_head(&empty_res(), std::time::Instant::now())
            .await;

        let frame = grpc_frame(false, b"split-message");
        let (a, b) = frame.split_at(4);
        // Watching a call does not delay it.
        for part in [a, b] {
            let forwarded = obs.on_chunk(Bytes::copy_from_slice(part)).await;
            assert_eq!(forwarded.as_deref(), Some(part));
        }
        obs.finish(&end()).await;
        sm.flush().await;

        let ex = sm.get_session("sess-1").unwrap();
        let msgs = &ex
            .inspector_data
            .as_ref()
            .unwrap()
            .grpc
            .as_ref()
            .unwrap()
            .messages;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].direction, "response");
        assert_eq!(msgs[0].length as usize, b"split-message".len());
    }

    #[tokio::test]
    async fn observer_captures_grpc_status_from_response_headers() {
        let sm = make_sm();
        record_call(&sm, grpc_ctx("/pkg.Svc/Unary")).await;
        let mw = make_mw(sm.clone());
        let req = grpc_ctx("/pkg.Svc/Unary");
        let mut obs = mw.stream_observer(&req, usize::MAX).unwrap();

        let mut res = empty_res();
        res.headers
            .insert("grpc-status".to_string(), "0".to_string());
        res.headers
            .insert("grpc-message".to_string(), "OK".to_string());
        obs.on_response_head(&res, std::time::Instant::now()).await;
        obs.finish(&end()).await;
        sm.flush().await;

        let ex = sm.get_session("sess-1").unwrap();
        let grpc = ex.inspector_data.as_ref().unwrap().grpc.as_ref().unwrap();
        assert_eq!(grpc.grpc_status.as_deref(), Some("0"));
        assert_eq!(grpc.grpc_status_message.as_deref(), Some("OK"));
    }

    #[tokio::test]
    async fn trailers_decide_the_result_of_a_call() {
        let sm = make_sm();
        record_call(&sm, grpc_ctx("/pkg.Svc/Unary")).await;
        let mw = make_mw(sm.clone());
        let mut obs = mw
            .stream_observer(&grpc_ctx("/pkg.Svc/Unary"), usize::MAX)
            .unwrap();
        obs.on_response_head(&empty_res(), std::time::Instant::now())
            .await;
        let mut trailers = HeaderMap::new();
        trailers.insert("grpc-status", "5");
        trailers.insert("grpc-message", "missing");
        obs.finish(&StreamEnd {
            trailers: &trailers,
            error: None,
        })
        .await;
        sm.flush().await;

        let ex = sm.get_session("sess-1").unwrap();
        let grpc = ex.inspector_data.unwrap().grpc.unwrap();
        assert_eq!(grpc.grpc_status.as_deref(), Some("5"));
        assert_eq!(grpc.grpc_status_message.as_deref(), Some("missing"));
    }

    #[tokio::test]
    async fn breakpoints_take_over_only_between_messages() {
        let sm = make_sm();
        record_call(&sm, grpc_ctx("/pkg.Svc/Bidi")).await;
        let manager = std::sync::Arc::new(BreakpointManager::new());
        let mw = make_mw_with_breakpoints(sm.clone(), manager.clone());
        let mut obs = mw
            .stream_observer(&grpc_ctx("/pkg.Svc/Bidi"), usize::MAX)
            .unwrap();
        let frame = grpc_frame(false, b"message");
        let (a, b) = frame.split_at(6);

        // Half a message is on its way when a rule appears: let it finish.
        obs.on_request_chunk(Bytes::copy_from_slice(a)).await;
        manager
            .add_rule(frame_breakpoint_rule("/elsewhere", BreakpointType::Request))
            .await;
        let rest = obs.on_request_chunk(Bytes::copy_from_slice(b)).await;
        assert_eq!(rest.as_deref(), Some(b));

        // From the next one on, wait for whole messages.
        let first = obs.on_request_chunk(Bytes::copy_from_slice(a)).await;
        assert_eq!(first.as_deref(), Some(&[][..]));
        let whole = obs.on_request_chunk(Bytes::copy_from_slice(b)).await;
        assert_eq!(whole.as_deref(), Some(frame.as_slice()));
    }

    #[tokio::test]
    async fn frame_breakpoint_can_drop_request_message() {
        let sm = make_sm();
        record_call(&sm, grpc_ctx("/pkg.Svc/Drop")).await;
        let manager = std::sync::Arc::new(BreakpointManager::new());
        manager
            .add_rule(frame_breakpoint_rule(
                r"/pkg\.Svc/Drop",
                BreakpointType::Request,
            ))
            .await;
        auto_resolve(manager.clone(), BreakpointResolution::Drop).await;
        let mw = make_mw_with_breakpoints(sm.clone(), manager);
        let req = grpc_ctx("/pkg.Svc/Drop");
        let mut obs = mw.stream_observer(&req, usize::MAX).unwrap();

        let frame = grpc_frame(false, &[0x0a, 0x03, b'd', b'r', b'p']);
        assert_eq!(
            obs.on_request_chunk(Bytes::from(frame)).await,
            Some(Bytes::new())
        );
        obs.finish(&end()).await;
        sm.flush().await;

        let ex = sm.get_session("sess-1").unwrap();
        let grpc = ex.inspector_data.as_ref().unwrap().grpc.as_ref().unwrap();
        assert!(grpc.messages.is_empty());
    }

    #[tokio::test]
    async fn frame_breakpoint_can_modify_response_message() {
        let sm = make_sm();
        record_call(&sm, grpc_ctx("/pkg.Svc/Modify")).await;
        let manager = std::sync::Arc::new(BreakpointManager::new());
        manager
            .add_rule(frame_breakpoint_rule(
                r"/pkg\.Svc/Modify",
                BreakpointType::Response,
            ))
            .await;

        let modified_proto = Bytes::from_static(b"\x0a\x03new");
        let manager_for_task = manager.clone();
        tokio::spawn(async move {
            loop {
                let pending = manager_for_task.pending.read().await;
                if let Some((id, bp)) = pending.iter().next() {
                    let mut context = bp.context.clone();
                    let id = id.clone();
                    drop(pending);
                    if let BreakpointContext::Response(res) = &mut context {
                        res.body = modified_proto.clone();
                    }
                    let _ = manager_for_task
                        .resolve_breakpoint(&id, BreakpointResolution::Modify(Box::new(context)))
                        .await;
                    return;
                }
                drop(pending);
                tokio::time::sleep(tokio::time::Duration::from_millis(2)).await;
            }
        });

        let mw = make_mw_with_breakpoints(sm.clone(), manager);
        let req = grpc_ctx("/pkg.Svc/Modify");
        let mut obs = mw.stream_observer(&req, usize::MAX).unwrap();
        obs.on_response_head(&empty_res(), std::time::Instant::now())
            .await;

        let frame = grpc_frame(false, &[0x0a, 0x03, b'o', b'l', b'd']);
        let forwarded = obs.on_chunk(Bytes::from(frame)).await.unwrap();
        assert_eq!(
            forwarded.as_ref(),
            grpc_frame(false, b"\x0a\x03new").as_slice()
        );
        obs.finish(&end()).await;
        sm.flush().await;

        let ex = sm.get_session("sess-1").unwrap();
        let grpc = ex.inspector_data.as_ref().unwrap().grpc.as_ref().unwrap();
        assert_eq!(grpc.messages.len(), 1);
        assert_eq!(grpc.messages[0].fields[0].value, serde_json::json!("new"));
    }

    #[tokio::test]
    async fn body_hint_is_streaming_for_grpc_non_grpc_stays_full() {
        use crate::core::forward::{BodyHint, Granularity};
        let sm = make_sm();
        let mw = make_mw(sm.clone());
        let grpc = grpc_ctx("/pkg.Svc/M");
        assert_eq!(
            mw.body_hint(&grpc),
            BodyHint::StreamingInspect {
                granularity: Granularity::Messages
            }
        );
        let non_grpc = make_ctx("application/json", "/api");
        assert_eq!(mw.body_hint(&non_grpc), BodyHint::FullBody);
    }
}
