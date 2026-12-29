use crate::core::forward::BodyHint;
use crate::middleware::{
    BodyObserver, Middleware, MiddlewareAction, RequestContext, ResponseContext,
};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::{sync::RwLock, time::Instant};

pub struct ThrottlingMiddleware {
    pub config: Arc<RwLock<ThrottlingConfig>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ThrottlingConfig {
    pub latency_ms: u64,
    pub bandwidth_limit_kbps: u64,
    pub enabled: bool,
}

impl ThrottlingConfig {
    /// How long a body of this size takes, if the bandwidth is limited.
    fn transfer_time(&self, bytes: usize) -> Option<Duration> {
        let bytes_per_second = self.bandwidth_limit_kbps as f64 * 1024.0 / 8.0;
        (self.enabled && bytes_per_second > 0.0)
            .then(|| Duration::from_secs_f64(bytes as f64 / bytes_per_second))
    }
}

/// Slows a reply that passes as it arrives.
struct ThrottledReply {
    config: Arc<RwLock<ThrottlingConfig>>,
    size: usize,
    first_chunk_at: Option<Instant>,
}

#[async_trait]
impl BodyObserver for ThrottledReply {
    async fn on_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        // Counting from the start evens out sleeps that take too long.
        let started_at = *self.first_chunk_at.get_or_insert_with(Instant::now);
        self.size += chunk.len();
        let transfer_time = self.config.read().await.transfer_time(self.size);
        if let Some(time) = transfer_time {
            tokio::time::sleep_until(started_at + time).await;
        }
        Some(chunk)
    }
}

#[async_trait]
impl Middleware for ThrottlingMiddleware {
    fn name(&self) -> &str {
        "ThrottlingMiddleware"
    }

    fn body_hint(&self, _head: &RequestContext) -> BodyHint {
        BodyHint::PASSING
    }

    fn stream_observer(
        &self,
        _req: &RequestContext,
        _body_limit: usize,
    ) -> Option<Box<dyn BodyObserver>> {
        Some(Box::new(ThrottledReply {
            config: self.config.clone(),
            size: 0,
            first_chunk_at: None,
        }))
    }

    async fn on_request(&self, _ctx: &mut RequestContext) -> MiddlewareAction {
        let config = self.config.read().await;
        if config.enabled && config.latency_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(config.latency_ms)).await;
        }
        MiddlewareAction::Continue
    }

    async fn on_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction {
        let transfer_time = self.config.read().await.transfer_time(ctx.body.len());
        if let Some(time) = transfer_time {
            tokio::time::sleep(time).await;
        }
        MiddlewareAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{Middleware, MiddlewareAction, RequestContext, ResponseContext};
    use bytes::Bytes;

    fn req() -> RequestContext {
        RequestContext {
            method: "GET".to_string(),
            uri: "/".to_string(),
            headers: crate::middleware::HeaderMap::new(),
            body: Bytes::new(),
            host: "x".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn disabled_throttling_does_not_delay() {
        let mw = ThrottlingMiddleware {
            config: Arc::new(RwLock::new(ThrottlingConfig {
                latency_ms: 5000,
                bandwidth_limit_kbps: 0,
                enabled: false,
            })),
        };
        let start = std::time::Instant::now();
        mw.on_request(&mut req()).await;
        assert!(
            start.elapsed().as_millis() < 200,
            "disabled throttling must not delay"
        );
    }

    #[tokio::test]
    async fn enabled_throttling_applies_latency() {
        let mw = ThrottlingMiddleware {
            config: Arc::new(RwLock::new(ThrottlingConfig {
                latency_ms: 50,
                bandwidth_limit_kbps: 0,
                enabled: true,
            })),
        };
        let start = std::time::Instant::now();
        let action = mw.on_request(&mut req()).await;
        assert_eq!(action, MiddlewareAction::Continue);
        assert!(
            start.elapsed().as_millis() >= 50,
            "enabled throttling must delay >= latency_ms"
        );
    }

    #[tokio::test]
    async fn zero_latency_with_enabled_flag_does_not_delay() {
        let mw = ThrottlingMiddleware {
            config: Arc::new(RwLock::new(ThrottlingConfig {
                latency_ms: 0,
                bandwidth_limit_kbps: 0,
                enabled: true,
            })),
        };
        let start = std::time::Instant::now();
        mw.on_request(&mut req()).await;
        assert!(start.elapsed().as_millis() < 200);
    }

    #[tokio::test]
    async fn throttling_on_response_always_continues_when_disabled() {
        let mw = ThrottlingMiddleware {
            config: Arc::new(RwLock::new(ThrottlingConfig {
                latency_ms: 0,
                bandwidth_limit_kbps: 0,
                enabled: false,
            })),
        };
        let mut ctx = ResponseContext {
            status: 200,
            headers: crate::middleware::HeaderMap::new(),
            body: Bytes::new(),
            request_uri: "/".to_string(),
            ..Default::default()
        };
        assert_eq!(mw.on_response(&mut ctx).await, MiddlewareAction::Continue);
    }

    #[tokio::test]
    async fn bandwidth_limit_delays_proportional_to_body_size() {
        // 8 kbps = 1 KB/s; 1 KB body → ~1000 ms delay
        let mw = ThrottlingMiddleware {
            config: Arc::new(RwLock::new(ThrottlingConfig {
                latency_ms: 0,
                bandwidth_limit_kbps: 8,
                enabled: true,
            })),
        };
        // 1 KB body: expected transfer_ms = 1024 * 1000 / (8 * 1024 / 8) = 1000ms
        let mut ctx = ResponseContext {
            status: 200,
            headers: crate::middleware::HeaderMap::new(),
            body: Bytes::from("a".repeat(1024)),
            request_uri: "/".to_string(),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        mw.on_response(&mut ctx).await;
        let elapsed = start.elapsed().as_millis();
        assert!(
            elapsed >= 900,
            "bandwidth limit should delay ~1s for 1KB at 8kbps, got {}ms",
            elapsed
        );
    }

    #[tokio::test(start_paused = true)]
    async fn passing_replies_are_as_slow_as_held_ones() {
        let mw = ThrottlingMiddleware {
            config: Arc::new(RwLock::new(ThrottlingConfig {
                latency_ms: 0,
                bandwidth_limit_kbps: 8,
                enabled: true,
            })),
        };
        let mut observer = mw.stream_observer(&req(), 0).unwrap();
        let start = Instant::now();
        for _ in 0..4 {
            let chunk = Bytes::from(vec![b'a'; 512]);
            assert_eq!(observer.on_chunk(chunk.clone()).await, Some(chunk));
        }
        assert_eq!(start.elapsed().as_millis(), 2_000);
    }
}
