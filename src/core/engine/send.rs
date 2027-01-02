//! Sends a request to its server.

use super::{
    Ended, InFlight, PreparedUpstream, ProxyEngine, RequestBody, SharedObservers,
    passing_body::PassingBody, passing_body::RequestStream, passing_body::body_without_length,
    wire::destination_origin, wire::has_no_body, wire::protocol_label,
    wire::strip_hop_by_hop_response_headers, wire::unknown_transfer_coding,
};
use crate::core::forward::BodyMode;
use crate::middleware::{HeaderMap, ResponseContext, header_value};
use crate::redaction::{loggable_error, loggable_url};
use crate::session::{BodySizes, FlowStage, RequestFlowEvent};
use bytes::Bytes;
use futures_util::Stream;
use http_body::Frame;
use http_body_util::StreamBody;
use std::time::Duration;
use sync_wrapper::SyncStream;
use tokio::time::Instant;
use tracing::debug;

/// How long a server has to answer [`ProxyEngine::probe`].
const PROBE_LIMIT: Duration = Duration::from_secs(5);

/// How long to wait for a server.
#[derive(Clone, Copy)]
pub(crate) enum Patience {
    /// As long as the client does: downloads and event streams may take hours.
    Unlimited,
    /// For requests that oproxy makes itself.
    Until(Instant),
}

/// A server's reply, of which only the head has arrived.
pub(crate) struct UpstreamReply {
    pub(super) status: u16,
    pub(super) headers: HeaderMap,
    pub(super) protocol: &'static str,
    pub(super) ttfb_ms: u64,
    pub(super) head_at: Instant,
    /// The length that the server announced.
    pub(super) length: Option<u64>,
    pub(super) chunked: bool,
    pub(super) body: PassingBody<reqwest::Body>,
}

impl UpstreamReply {
    pub(super) fn body_mode(&self) -> BodyMode {
        match self.length {
            Some(0) => BodyMode::Empty,
            Some(_) if !self.chunked => BodyMode::Full,
            _ => BodyMode::StreamBytes,
        }
    }
}

impl ProxyEngine {
    pub(crate) async fn send(
        &self,
        exchange: &mut InFlight,
        upstream: PreparedUpstream,
        body: RequestBody,
        observers: &SharedObservers,
        patience: Patience,
    ) -> Result<UpstreamReply, Ended> {
        debug!(url = %loggable_url(&upstream.url), "Forwarding request");
        let client = self.client_for(&upstream).await;
        let mut request = client
            .request(upstream.method, &upstream.url)
            .headers(upstream.headers);
        if let Patience::Until(deadline) = patience {
            request = request.timeout(deadline.saturating_duration_since(Instant::now()));
        }

        if matches!(body, RequestBody::Passing(_)) {
            for observer in observers.lock().await.iter_mut() {
                exchange.open_ended |= observer.may_resize_request().await;
            }
        }
        let held = &exchange.request.body;
        // The server gets the length if the client gave one, and else chunks. Hyper
        // would send no body at all if the method is GET or HEAD.
        let declared = header_value(&exchange.request.headers, "content-length");
        if exchange.open_ended {
            request = request.header("transfer-encoding", "chunked");
        } else if let Some(length) = &declared {
            request = match body {
                RequestBody::Held => request.header("content-length", held.len()),
                RequestBody::Passing(_) => request.header("content-length", length),
            };
        }
        request = match body {
            RequestBody::Held if exchange.open_ended => {
                request.body(body_without_length(held.clone(), &exchange.trailers))
            }
            // Any body, even an empty one, would add a length.
            RequestBody::Held if held.is_empty() => request,
            RequestBody::Held => request.body(held.clone()),
            RequestBody::Passing(body) => {
                let length = declared.and_then(|length| length.trim().parse().ok());
                let watched = SyncStream::new(watched(body, length, observers.clone()));
                request.body(reqwest::Body::wrap(StreamBody::new(watched)))
            }
        };

        let next = self.next_hop(upstream.instead.as_ref()).await;
        let sent_at = Instant::now();
        let reply = request.send().await;
        let ttfb_ms = sent_at.elapsed().as_millis() as u64;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                dismiss(observers);
                return Err(self.fail(exchange, explain(&error, next), ttfb_ms).await);
            }
        };
        let mut headers = HeaderMap::from(reply.headers());
        let chunked = header_value(&headers, "transfer-encoding")
            .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
        let status = reply.status().as_u16();
        if let Some(coding) = unknown_transfer_coding(&headers)
            && !has_no_body(&exchange.request.method, status)
        {
            let cause =
                format!("the reply has the transfer coding {coding}, which is not supported");
            dismiss(observers);
            return Err(self.fail(exchange, cause, ttfb_ms).await);
        }
        strip_hop_by_hop_response_headers(&mut headers);
        Ok(UpstreamReply {
            status,
            headers,
            protocol: protocol_label(reply.version()),
            ttfb_ms,
            head_at: Instant::now(),
            length: reply.content_length(),
            chunked,
            body: PassingBody::new(reply.into()),
        })
    }

    /// Asks a server that a rule names for anything, and returns the status of its
    /// reply or why there is none.
    pub(crate) async fn probe(&self, destination: &str) -> Result<u16, String> {
        let answer = tokio::time::timeout(PROBE_LIMIT, self.probe_without_limit(destination));
        answer.await.unwrap_or_else(|_| {
            let limit = PROBE_LIMIT.as_secs();
            Err(format!("there was no answer within {limit} seconds"))
        })
    }

    async fn probe_without_limit(&self, destination: &str) -> Result<u16, String> {
        let mut url = format!("{}/", destination_origin(destination));
        let mut headers = reqwest::header::HeaderMap::new();
        let instead = self.apply_dns_override(&mut url, &mut headers).await?;
        let next = self.next_hop(instead.as_ref()).await;
        let upstream = PreparedUpstream {
            url,
            headers,
            method: reqwest::Method::HEAD,
            instead,
        };
        let client = self.client_for(&upstream).await;
        let reply = client
            .request(upstream.method, &upstream.url)
            .headers(upstream.headers)
            .send()
            .await;
        reply
            .map(|reply| reply.status().as_u16())
            .map_err(|error| explain(&error, next))
    }

    /// Reports that the server could not be reached or broke off its reply.
    pub(super) async fn fail(&self, exchange: &mut InFlight, cause: String, ttfb_ms: u64) -> Ended {
        let message = format!("Proxy error: {cause}");
        let mut response = ResponseContext {
            body: Bytes::from(message.clone()),
            ttfb_ms,
            flow: exchange.request.take_flow(),
            terminal_recording_pending: self.records().await,
            ..exchange.reply(502)
        };
        response.push_flow(RequestFlowEvent::Failed {
            stage: FlowStage::Forwarding,
            message: cause,
        });
        response
            .headers
            .insert("content-type", "text/plain; charset=utf-8");
        let failure = (response.status, response.headers.clone(), message);
        if exchange.applies_rules {
            self.chain().await.execute_response(&mut response).await;
        }
        self.record(response.clone(), BodySizes::default()).await;
        if let Some(guard) = &mut exchange.guard {
            guard.disarm();
        }
        let (status, headers, message) = failure;
        if response.status == status && response.headers == headers && response.body == message {
            Ended::Failed(message)
        } else {
            Ended::Answered(Box::new(self.respond(response)))
        }
    }
}

/// Makes the observers record what passed of a request, which has to happen before its
/// session ends. One that still holds a message does so later: the client does not wait
/// for it.
fn dismiss(observers: &SharedObservers) {
    if let Ok(mut observers) = observers.try_lock() {
        observers.clear();
    }
}

/// Logs why a request failed, and says it in words for the client. `next` is who
/// oproxy connects to, as [`ProxyEngine::next_hop`] names it.
pub(crate) fn explain(error: &reqwest::Error, next: &str) -> String {
    let mut chain = error.to_string();
    let mut source = std::error::Error::source(error);
    let mut by_client = false;
    while let Some(next) = source {
        chain.push_str(&format!(": {next}"));
        by_client |= next.is::<axum::Error>();
        source = next.source();
    }
    if by_client {
        return "the client did not send all of the request body".to_string();
    }
    tracing::error!(error = %loggable_error(&chain), "Proxy error");
    classify_forward_error(error, &chain, next)
}

/// Shows each piece of a request body to the observers before it is sent.
fn watched(
    mut body: PassingBody<RequestStream>,
    length: Option<u64>,
    observers: SharedObservers,
) -> impl Stream<Item = Result<Frame<Bytes>, axum::Error>> {
    async_stream::try_stream! {
        let mut unread = length;
        while let Some(chunk) = body.chunk().await? {
            unread = unread.map(|unread| unread.saturating_sub(chunk.len() as u64));
            let mut next = Some(chunk);
            for observer in observers.lock().await.iter_mut() {
                let Some(chunk) = next.take() else { break };
                next = observer.on_request_chunk(chunk).await;
                // Once the server has the length it was promised, nobody asks for
                // the end of the body.
                if unread == Some(0) {
                    observer.on_request_end().await;
                }
            }
            if let Some(chunk) = next.filter(|chunk| !chunk.is_empty()) {
                yield Frame::data(chunk);
            }
        }
        if unread != Some(0) {
            for observer in observers.lock().await.iter_mut() {
                observer.on_request_end().await;
            }
        }
        let trailers = body.into_trailers();
        if !trailers.is_empty() {
            yield Frame::trailers(trailers.to_http());
        }
    }
}

/// Classify a failed upstream request into a short, actionable cause
/// for client-facing errors. `reqwest` and rustls
/// don't expose a single stable typed cause across DNS/connect/TLS failures,
/// so this is a best-effort match on well-known substrings in the error's
/// `Display` and its `source()` chain (already flattened into
/// `source_chain` by the caller) - falling back to the raw error text when
/// nothing recognisable matches.
fn classify_forward_error(error: &reqwest::Error, source_chain: &str, next: &str) -> String {
    if error.is_timeout() {
        return "the upstream connection timed out".to_string();
    }
    let haystack = source_chain.to_ascii_lowercase();
    if haystack.contains("proxy authorization required") {
        return "the upstream proxy asks for a username and password, or refused them. \
                Put them in its address: http://name:password@host:port"
            .to_string();
    }
    if haystack.contains("certificate")
        || haystack.contains("unknownissuer")
        || haystack.contains("invalid peer certificate")
        || haystack.contains("invalidcertificate")
    {
        return "TLS certificate verification failed for the upstream server \
                (it may be using a self-signed or otherwise untrusted \
                certificate). If this is expected, e.g. a dev/staging \
                upstream, set OPROXY_INSECURE_UPSTREAM=1 - see \
                docs/configuration.md for the tradeoffs."
            .to_string();
    }
    if haystack.contains("dns error")
        || haystack.contains("failed to lookup address")
        || haystack.contains("nodename nor servname")
        || haystack.contains("name or service not known")
        || haystack.contains("no such host")
    {
        return format!("DNS resolution failed for the {next}");
    }
    // "actively refused" covers Windows' WSAECONNREFUSED wording ("...the
    // target machine actively refused it"), which doesn't contain the
    // literal phrase "connection refused" the way Linux/macOS errors do.
    if haystack.contains("connection refused") || haystack.contains("actively refused") {
        return format!(
            "the {next} refused the connection (nothing appears to be listening on that host/port)"
        );
    }
    if haystack.contains("connection reset") {
        return format!("the {next} reset the connection");
    }
    if haystack.contains("no route to host") || haystack.contains("network is unreachable") {
        return format!("the {next} is unreachable");
    }
    if haystack.contains("tunnel error") {
        return "the upstream proxy did not open a connection to the server".to_string();
    }
    if error.is_connect() {
        return format!("failed to connect to the {next}: {error}");
    }
    format!("{error}")
}

#[cfg(test)]
mod tests {
    use super::classify_forward_error;

    // ── Upstream error classification ───────────────────────────────────────
    //
    // `classify_forward_error` only calls `error.is_timeout()`/`is_connect()`
    // before falling through to substring matching on the (separately
    // constructed) `source_chain` string, so any real, non-timeout
    // `reqwest::Error` is enough to drive every branch below - what matters
    // for these tests is the crafted `source_chain` text, not how the error
    // itself was produced. A connect-refused-on-loopback request is a cheap,
    // deterministic way to get a real `reqwest::Error` without any network
    // dependency (nothing external is contacted).
    async fn any_real_forward_error() -> reqwest::Error {
        reqwest::Client::new()
            .get("http://127.0.0.1:1/unreachable")
            .send()
            .await
            .expect_err("port 1 should refuse the connection")
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_tls_certificate_failures() {
        let error = any_real_forward_error().await;
        let msg = classify_forward_error(
            &error,
            "invalid peer certificate: UnknownIssuer",
            "upstream server",
        );
        assert!(msg.contains("TLS certificate verification failed"), "{msg}");
        assert!(
            msg.contains("OPROXY_INSECURE_UPSTREAM"),
            "must point at the escape hatch: {msg}"
        );
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_dns_failures() {
        let error = any_real_forward_error().await;
        let msg = classify_forward_error(
            &error,
            "dns error: failed to lookup address information: Name or service not known",
            "upstream server",
        );
        assert!(msg.contains("DNS resolution failed"), "{msg}");
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_connection_refused_both_platforms() {
        let error = any_real_forward_error().await;
        for text in [
            "Connection refused (os error 111)",
            "No connection could be made because the target machine actively refused it. (os error 10061)",
        ] {
            let msg = classify_forward_error(&error, text, "upstream server");
            assert!(msg.contains("refused the connection"), "{text} -> {msg}");
        }
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_connection_reset_and_unreachable() {
        let error = any_real_forward_error().await;
        assert!(
            classify_forward_error(
                &error,
                "Connection reset by peer (os error 104)",
                "upstream server"
            )
            .contains("reset the connection")
        );
        assert!(
            classify_forward_error(&error, "No route to host (os error 113)", "upstream server")
                .contains("unreachable")
        );
        assert!(
            classify_forward_error(
                &error,
                "Network is unreachable (os error 101)",
                "upstream server"
            )
            .contains("unreachable")
        );
    }

    #[tokio::test]
    async fn classify_forward_error_falls_back_for_connect_errors() {
        let error = any_real_forward_error().await;
        assert!(
            error.is_connect(),
            "test setup: connecting to port 1 should produce a connect-class error"
        );
        let msg = classify_forward_error(
            &error,
            "some totally unrecognised diagnostic text",
            "upstream server",
        );
        assert_eq!(
            msg,
            format!("failed to connect to the upstream server: {error}"),
            "an unrecognised connect-class cause must still say *something* \
             actionable, not swallow it"
        );
    }
}
