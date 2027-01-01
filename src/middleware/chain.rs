use std::sync::Arc;
use tracing::{debug, instrument};

use crate::middleware::{Middleware, MiddlewareAction, RequestContext, ResponseContext};

#[derive(Clone)]
pub struct MiddlewareChain {
    middlewares: Vec<Arc<dyn Middleware>>,
}

impl MiddlewareChain {
    pub fn new() -> Self {
        Self {
            middlewares: Vec::new(),
        }
    }

    pub fn add_middleware(&mut self, middleware: Arc<dyn Middleware>) {
        self.middlewares.push(middleware);
    }

    /// Returns the names of all registered middlewares in execution order.
    pub fn list_plugins(&self) -> Vec<String> {
        self.middlewares
            .iter()
            .map(|m| m.name().to_string())
            .collect()
    }

    /// Builds the protocol-aware execution plan from the body hints declared by
    /// the active plugins (see [`Middleware::body_hint`]). Computed from the
    /// request head only, before any body byte is forwarded, so the engine never
    /// buffers a stream by accident. Any plugin needing the full body forces the
    /// buffered class; see [`crate::core::forward::plan_execution`] for the rules.
    pub fn capability_plan(
        &self,
        head: &RequestContext,
        protocol: &crate::core::forward::ProtocolContext,
    ) -> crate::core::forward::CapabilityPlan {
        let received = head;
        let mut head = received.clone();
        let hints = self.middlewares.iter().map(|middleware| {
            let hint = middleware.body_hint(&head);
            middleware.preview(&mut head);
            // The body stays what the client called it.
            head.headers.clone_from(&received.headers);
            hint
        });
        crate::core::forward::plan_execution(protocol, hints)
    }

    #[instrument(skip(self, ctx))]
    pub async fn execute_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        for middleware in &self.middlewares {
            debug!("Executing middleware request step");
            let action = middleware.on_request(ctx).await;
            if action != MiddlewareAction::Continue {
                debug!("Middleware request step stopped chain");
                return action;
            }
        }
        MiddlewareAction::Continue
    }

    #[instrument(skip(self, ctx))]
    pub async fn execute_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction {
        // Reverse order preserves stack semantics around the upstream request.
        for middleware in self.middlewares.iter().rev() {
            debug!("Executing middleware response step");
            let action = middleware.on_response(ctx).await;
            if action != MiddlewareAction::Continue {
                debug!("Middleware response step stopped chain");
                return action;
            }
        }
        MiddlewareAction::Continue
    }

    /// Whether a rule needs the body of the reply with this head.
    pub async fn wants_response_body(&self, head: &ResponseContext) -> bool {
        for middleware in self.middlewares.iter() {
            if middleware.wants_response_body(head).await {
                return true;
            }
        }
        false
    }

    /// The observers of one exchange. Called after the request rules have run, so
    /// `req` has its final session ID. `body_limit` is how many bytes of a body
    /// an observer may keep.
    pub fn stream_observers(
        &self,
        req: &crate::middleware::RequestContext,
        body_limit: usize,
    ) -> Vec<Box<dyn crate::middleware::BodyObserver>> {
        self.middlewares
            .iter()
            .filter_map(|m| m.stream_observer(req, body_limit))
            .collect()
    }
}

impl Default for MiddlewareChain {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{Middleware, MiddlewareAction, RequestContext, ResponseContext};
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    /// Records which order middlewares fired by pushing a label into a shared vec.
    struct OrderMiddleware {
        label: &'static str,
        order: Arc<Mutex<Vec<&'static str>>>,
        req_action: MiddlewareAction,
        res_action: MiddlewareAction,
    }

    #[async_trait]
    impl Middleware for OrderMiddleware {
        fn name(&self) -> &str {
            self.label
        }
        async fn on_request(&self, _ctx: &mut RequestContext) -> MiddlewareAction {
            self.order.lock().unwrap().push(self.label);
            self.req_action
        }
        async fn on_response(&self, _ctx: &mut ResponseContext) -> MiddlewareAction {
            self.order.lock().unwrap().push(self.label);
            self.res_action
        }
    }

    fn req() -> RequestContext {
        RequestContext {
            method: "GET".to_string(),
            uri: "/".to_string(),
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::new(),
            host: "localhost".to_string(),
            ..Default::default()
        }
    }

    fn res() -> ResponseContext {
        ResponseContext {
            status: 200,
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::new(),
            request_uri: "/".to_string(),
            session_id: None,
            ttfb_ms: 0,
            body_ms: 0,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn empty_chain_returns_continue_for_request() {
        let chain = MiddlewareChain::new();
        assert_eq!(
            chain.execute_request(&mut req()).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn empty_chain_returns_continue_for_response() {
        let chain = MiddlewareChain::new();
        assert_eq!(
            chain.execute_response(&mut res()).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn request_middlewares_run_in_insertion_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "A",
            order: order.clone(),
            req_action: MiddlewareAction::Continue,
            res_action: MiddlewareAction::Continue,
        }));
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "B",
            order: order.clone(),
            req_action: MiddlewareAction::Continue,
            res_action: MiddlewareAction::Continue,
        }));
        chain.execute_request(&mut req()).await;
        assert_eq!(*order.lock().unwrap(), vec!["A", "B"]);
    }

    #[tokio::test]
    async fn response_middlewares_run_in_reverse_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "A",
            order: order.clone(),
            req_action: MiddlewareAction::Continue,
            res_action: MiddlewareAction::Continue,
        }));
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "B",
            order: order.clone(),
            req_action: MiddlewareAction::Continue,
            res_action: MiddlewareAction::Continue,
        }));
        chain.execute_response(&mut res()).await;
        assert_eq!(*order.lock().unwrap(), vec!["B", "A"]);
    }

    #[tokio::test]
    async fn stop_and_return_short_circuits_request_chain() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "A",
            order: order.clone(),
            req_action: MiddlewareAction::StopAndReturn,
            res_action: MiddlewareAction::Continue,
        }));
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "B",
            order: order.clone(),
            req_action: MiddlewareAction::Continue,
            res_action: MiddlewareAction::Continue,
        }));
        let action = chain.execute_request(&mut req()).await;
        assert_eq!(action, MiddlewareAction::StopAndReturn);
        assert_eq!(
            *order.lock().unwrap(),
            vec!["A"],
            "B must not run after StopAndReturn"
        );
    }

    #[tokio::test]
    async fn stop_and_return_short_circuits_response_chain() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut chain = MiddlewareChain::new();
        // B is added second → runs FIRST on response (reverse order)
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "A",
            order: order.clone(),
            req_action: MiddlewareAction::Continue,
            res_action: MiddlewareAction::Continue,
        }));
        chain.add_middleware(Arc::new(OrderMiddleware {
            label: "B",
            order: order.clone(),
            req_action: MiddlewareAction::Continue,
            res_action: MiddlewareAction::StopAndReturn,
        }));
        let action = chain.execute_response(&mut res()).await;
        assert_eq!(action, MiddlewareAction::StopAndReturn);
        assert_eq!(
            *order.lock().unwrap(),
            vec!["B"],
            "A must not run after B returns StopAndReturn"
        );
    }
}
