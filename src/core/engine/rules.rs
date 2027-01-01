//! Runs the middleware chain: rules, scripts, breakpoints, mocks and inspectors.

use super::{Ended, InFlight, ProxyEngine, TerminalSessionGuard};
use crate::middleware::{
    InterceptedResponse, MiddlewareAction, RequestContext, ResponseContext, chain::MiddlewareChain,
};
use crate::security::ADMIN_TOKEN_HEADER;
use crate::session::{BodySizes, FlowStage, SessionEvent, SharedSessionManager};
use axum::http::StatusCode;
use tracing::info;

/// An exchange whose rules are running. A breakpoint or a delay can outlast the
/// client's patience, and then its session shows that.
struct Waiting<'a> {
    /// `None` once the rules are done.
    sessions: Option<SharedSessionManager>,
    exchange: &'a mut InFlight,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(sessions) = self.sessions.take() {
            drop(TerminalSessionGuard::new(
                Some(sessions),
                &self.exchange.request,
                self.exchange.started_at,
                "Client closed the connection while rules held the request.",
            ));
        }
    }
}

impl ProxyEngine {
    /// Lets rules change the request or answer it themselves.
    pub(crate) async fn apply_request_rules(&self, exchange: &mut InFlight) -> Result<(), Ended> {
        let mut stopped = false;
        if exchange.applies_rules {
            let received = exchange.request.clone();
            let chain = self.chain().await;
            let mut waiting = Waiting {
                sessions: self.sessions().await,
                exchange,
            };
            let action = chain.execute_request(&mut waiting.exchange.request).await;
            waiting.sessions = None;
            drop(waiting);
            correct_length(&mut exchange.request, &received);
            if !exchange.request.same_message(&received) {
                self.record_changed_request(&exchange.request).await;
            }
            stopped = action == MiddlewareAction::StopAndReturn;
            if stopped && let Some(sessions) = self.sessions().await {
                sessions.begin_exchange(&mut exchange.request);
            }
        }
        exchange.guard = TerminalSessionGuard::new(
            self.sessions().await,
            &exchange.request,
            exchange.started_at,
            "Client closed the connection before oproxy recorded the end of the reply.",
        );
        if stopped {
            let ended = self.answer(exchange).await;
            if let Some(guard) = &mut exchange.guard {
                guard.disarm();
            }
            return Err(ended);
        }
        Ok(())
    }

    /// Lets rules change the reply. A rule may also stop it.
    pub(super) async fn apply_response_rules(
        &self,
        exchange: &mut InFlight,
        response: &mut ResponseContext,
    ) -> Result<(), Ended> {
        if !exchange.applies_rules {
            return Ok(());
        }
        if exchange.request.rewritten {
            response.tags.push("rewrite".to_string());
        }
        if self.chain().await.execute_response(response).await == MiddlewareAction::Continue {
            return Ok(());
        }
        const STOPPED: &str = "Response stopped by middleware";
        info!("{STOPPED}");
        if let Some(guard) = &mut exchange.guard {
            guard.follow(response);
            guard.fail(
                StatusCode::FORBIDDEN,
                FlowStage::ResponseMiddleware,
                STOPPED,
            );
        }
        Err(Ended::with(StatusCode::FORBIDDEN, STOPPED))
    }

    /// Answers a request that a rule stopped.
    async fn answer(&self, exchange: &mut InFlight) -> Ended {
        let Some(intercepted) = exchange.request.mock_response.take() else {
            const STOPPED: &str = "Request stopped by middleware";
            info!("{STOPPED}");
            let mut response = ResponseContext {
                flow: exchange.request.take_flow(),
                ..exchange.reply(StatusCode::FORBIDDEN.as_u16())
            };
            response.set_body_text(STOPPED);
            self.record(response, BodySizes::default()).await;
            return Ended::with(StatusCode::FORBIDDEN, STOPPED);
        };
        let InterceptedResponse {
            status,
            headers,
            body,
            trailers,
            tags,
            served_mock,
        } = intercepted;
        let mut response = ResponseContext {
            headers,
            body,
            trailers,
            tags,
            flow: exchange.request.take_flow(),
            terminal_recording_pending: self.records().await,
            ..exchange.reply(status)
        };
        if let Err(ended) = self.apply_response_rules(exchange, &mut response).await {
            return ended;
        }
        self.record(response.clone(), BodySizes::default()).await;
        if let (Some(sessions), Some(id), Some(mock)) =
            (self.sessions().await, &response.session_id, served_mock)
        {
            let event = SessionEvent::MockServed {
                rule_id: mock.rule_id,
                behavior: mock.behavior,
            };
            sessions.append_event(id, event);
        }
        Ended::Answered(Box::new(self.respond(response)))
    }

    /// Makes the session show the request as it is sent, whatever changed it and
    /// whenever it was first recorded.
    async fn record_changed_request(&self, request: &RequestContext) {
        if let (Some(sessions), Some(id)) = (self.sessions().await, &request.session_id) {
            let mut request = request.clone();
            request.headers.remove(ADMIN_TOKEN_HEADER);
            sessions.record_changed_request(id, request);
        }
    }

    pub(super) async fn chain(&self) -> MiddlewareChain {
        self.middleware_chain.read().await.clone()
    }
}

/// Rules may miscount, but the server reads as much as `Content-Length` says.
fn correct_length(request: &mut RequestContext, received: &RequestContext) {
    let length_in = |request: &RequestContext| {
        let length = request.headers.get("content-length")?;
        length.trim().parse::<usize>().ok()
    };
    let length = if request.shows_body() {
        Some(request.body.len())
    } else {
        length_in(received)
    };
    if !request.headers.contains_key("content-length") || length_in(request) == length {
        return;
    }
    match length {
        Some(length) => request.headers.insert("content-length", length.to_string()),
        None => request.headers.remove("content-length"),
    };
}
