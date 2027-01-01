//! Takes a server's reply back to the client.

use super::{
    Ended, InFlight, ProxyEngine, SharedObservers, TerminalSessionGuard, UpstreamReply,
    passing_body::{Hold, body_with_trailers},
    send::explain,
    wire::{has_no_body, is_live_stream},
};
use crate::core::decompression::SentBody;
use crate::middleware::{HeaderMap, ResponseContext, StreamEnd, header_value, is_grpc};
use crate::redaction::loggable_url;
use crate::session::{BodySizes, RequestFlowEvent};
use axum::{
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use http_body::Frame;
use http_body_util::StreamBody;
use std::time::Instant;
use tracing::info;

/// Tags a session whose body rules could not run, because the body was too large
/// to hold or never ends.
const BODY_RULES_SKIPPED: &str = "body-rules-skipped";

/// How the body of a reply gets to the client.
pub(super) enum Delivery {
    /// Once all of it has arrived.
    Whole,
    /// As it arrives. `rules_skipped` tells whether a rule wanted the body.
    AsItArrives { rules_skipped: bool },
}

impl ProxyEngine {
    /// A reply is passed on as it arrives, unless a rule needs its body.
    pub(super) async fn choose_delivery(
        &self,
        exchange: &InFlight,
        reply: &mut UpstreamReply,
    ) -> Delivery {
        let head = exchange.reply_from(reply);
        if !self.chain().await.wants_response_body(&head).await {
            return Delivery::AsItArrives {
                rules_skipped: false,
            };
        }
        let mime = header_value(&reply.headers, "content-type").unwrap_or_default();
        let limit = self.max_body_bytes();
        let fits = reply.length.is_none_or(|length| length <= limit as u64);
        // The server of a call may wait for the client, which waits for its messages.
        let is_live = is_live_stream(&mime) || is_grpc(&reply.headers);
        // What a server sent before it broke off is still passed on.
        if !is_live && fits && reply.body.hold(limit).await == Hold::Complete {
            Delivery::Whole
        } else {
            Delivery::AsItArrives {
                rules_skipped: true,
            }
        }
    }

    /// Waits for the whole reply, then lets rules change it.
    ///
    /// Returns the reply as rules and people see it, and the body as the server
    /// encoded it.
    pub(crate) async fn receive_whole(
        &self,
        exchange: &mut InFlight,
        reply: UpstreamReply,
    ) -> Result<(ResponseContext, Option<SentBody>), Ended> {
        let mut response = self.begin_reply(exchange, &reply).await;
        let head_at = reply.head_at;
        (response.body, response.trailers) = match reply.body.collect().await {
            Ok(complete) => complete,
            Err(error) => {
                exchange.request.flow = response.flow;
                return Err(self
                    .fail(exchange, explain(&error, "upstream server"), reply.ttfb_ms)
                    .await);
            }
        };
        response.body_ms = head_at.elapsed().as_millis() as u64;
        let sent_body = SentBody::decode(&mut response, self.max_body_bytes());
        self.apply_response_rules(exchange, &mut response).await?;
        Ok((response, sent_body))
    }

    /// Passes the reply on as it arrives.
    pub(super) async fn relay(
        &self,
        mut exchange: InFlight,
        reply: UpstreamReply,
        observers: SharedObservers,
        rules_skipped: bool,
    ) -> Result<Response, Ended> {
        let mut response = self.begin_reply(&mut exchange, &reply).await;
        response.response_body_observer_pending = true;
        if rules_skipped {
            response.tags.push(BODY_RULES_SKIPPED.to_string());
        }
        self.apply_response_rules(&mut exchange, &mut response)
            .await?;
        if response.shows_body() {
            // Replaced without needing the original, whose encoding is gone with it.
            response.headers.remove("content-encoding");
            if response.headers.contains_key("content-length") {
                let length = response.body.len().to_string();
                response.headers.insert("content-length", length);
            }
            response.tags.retain(|tag| tag != BODY_RULES_SKIPPED);
            self.record_reply(&mut exchange, &mut response).await;
            return Ok(self.respond(response));
        }

        // A breakpoint may drop or change messages, which leaves the length open.
        let has_messages = is_grpc(&exchange.request.headers);
        // Nobody asks for a body that a rule took away with the status.
        let is_complete =
            reply.body.is_finished() || has_no_body(&response.request_method, response.status);
        let mut unread = reply.length.filter(|_| !has_messages);
        // HTTP/2 has trailers after any body, and its clients ask for the end of it.
        let may_have_trailers = reply.protocol == "HTTP/2"
            && !matches!(&exchange.request.downstream_protocol, Some(p) if p.starts_with("HTTP/1"));
        let lost_its_body = response.status == 204 && !reply.body.is_finished();
        if has_messages || lost_its_body {
            response.headers.remove("content-length");
        } else if !is_complete && response.headers.contains_key("content-length") {
            // A rule may have miscounted.
            match unread {
                Some(length) => response
                    .headers
                    .insert("content-length", length.to_string()),
                None => response.headers.remove("content-length"),
            };
        }
        for observer in observers.lock().await.iter_mut() {
            observer
                .on_response_head(&response, exchange.started_at)
                .await;
        }
        if let Some(guard) = &mut exchange.guard {
            guard.body_started_at = Some(Instant::now());
        }
        let mut end = ReplyEnd {
            observers,
            guard: exchange.guard,
            log: Some(CompletionLog::new(&response, exchange.started_at)),
        };
        let mut body = reply.body;
        if is_complete {
            end.record(&HeaderMap::new(), None).await;
            return Ok(self.respond(response));
        }
        let relayed = StreamBody::new(async_stream::stream! {
            let failure = loop {
                let chunk = match body.chunk().await {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => break None,
                    Err(error) => break Some(error),
                };
                if let Some(unread) = &mut unread {
                    *unread = unread.saturating_sub(chunk.len() as u64);
                }
                let chunk = end.show(chunk).await;
                // Once an HTTP/1 client has the length it was promised, nobody asks
                // for the end of the body.
                if unread == Some(0) && !may_have_trailers {
                    end.record(&HeaderMap::new(), None).await;
                }
                if let Some(chunk) = chunk.filter(|chunk| !chunk.is_empty()) {
                    yield Ok::<_, reqwest::Error>(Frame::data(chunk));
                }
            };
            let trailers = body.into_trailers();
            let error = failure.as_ref().map(ToString::to_string);
            end.record(&trailers, error).await;
            match failure {
                Some(error) => {
                    // The error makes hyper drop what it has not written yet. It
                    // writes when it has to wait.
                    tokio::task::yield_now().await;
                    yield Err(error);
                }
                None if !trailers.is_empty() => yield Ok(Frame::trailers(trailers.to_http())),
                None => {}
            }
        });
        let (head, _) = self.respond(response).into_parts();
        Ok(Response::from_parts(head, Body::new(relayed)))
    }

    async fn begin_reply(&self, exchange: &mut InFlight, reply: &UpstreamReply) -> ResponseContext {
        let mut response = exchange.reply_from(reply);
        response.terminal_recording_pending = self.records().await;
        response.flow = exchange.request.take_flow();
        response.push_flow(RequestFlowEvent::ResponseReceived {
            status: reply.status,
            ttfb_ms: reply.ttfb_ms,
        });
        if let Some(guard) = &mut exchange.guard {
            guard.follow(&response);
        }
        response
    }

    /// Records a reply that is complete.
    pub(crate) async fn record_reply(
        &self,
        exchange: &mut InFlight,
        response: &mut ResponseContext,
    ) {
        let latency_ms = exchange.started_at.elapsed().as_millis() as u64;
        CompletionLog::new(response, exchange.started_at).write();
        response.push_flow(RequestFlowEvent::Completed {
            status: response.status,
            latency_ms,
        });
        self.record(response.clone(), BodySizes::default()).await;
        if let Some(guard) = &mut exchange.guard {
            guard.disarm();
        }
    }

    /// Turns a finished reply into what the client gets.
    pub(super) fn respond(&self, mut response: ResponseContext) -> Response {
        if !response.body.is_empty() {
            // The server counted another body, and a rule may have miscounted.
            response.headers.remove("content-length");
        }
        let Ok(status) = StatusCode::from_u16(response.status) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let mut reply = Response::new(body_with_trailers(response.body, &response.trailers));
        *reply.status_mut() = status;
        *reply.headers_mut() = response.headers.to_http();
        reply
    }
}

/// What is left to do when the last of a passing reply has arrived.
///
/// If the client hangs up first, it is dropped, and the guard reports that.
struct ReplyEnd {
    /// Dropped first, because observers add to what it reports.
    guard: Option<TerminalSessionGuard>,
    observers: SharedObservers,
    /// Until it is written.
    log: Option<CompletionLog>,
}

impl ReplyEnd {
    /// Shows a piece of the body to the observers, which may change or drop it.
    async fn show(&self, chunk: Bytes) -> Option<Bytes> {
        // A breakpoint that holds a message keeps this lock, and so pauses both
        // directions of the call.
        let mut observers = self.observers.lock().await;
        let mut next = Some(chunk);
        for observer in observers.iter_mut() {
            next = observer.on_chunk(next?).await;
        }
        next
    }

    async fn record(&mut self, trailers: &HeaderMap, error: Option<String>) {
        // A request body that is still arriving finds no observers from now on.
        let observers = std::mem::take(&mut *self.observers.lock().await);
        let end = StreamEnd { trailers, error };
        for observer in observers {
            observer.finish(&end).await;
        }
        if let Some(guard) = &mut self.guard {
            guard.disarm();
        }
        if let Some(log) = self.log.take() {
            log.write();
        }
    }
}

struct CompletionLog {
    method: String,
    url: String,
    status: u16,
    started_at: Instant,
}

impl CompletionLog {
    fn new(response: &ResponseContext, started_at: Instant) -> Self {
        Self {
            method: response.request_method.clone(),
            url: response.request_uri.clone(),
            status: response.status,
            started_at,
        }
    }

    fn write(self) {
        info!(
            method = %self.method,
            uri = %loggable_url(&self.url),
            status = self.status,
            latency_ms = self.started_at.elapsed().as_millis() as u64,
            "Request completed"
        );
    }
}
