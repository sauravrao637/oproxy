use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::transport::slots::{ConnectionSlot, ConnectionSlots};

#[derive(Clone)]
pub struct ConnectionSupervisor {
    slots: ConnectionSlots,
    tracked_tasks: Arc<TrackedTasks>,
}

struct TrackedTasks {
    active: AtomicUsize,
    updates: watch::Sender<usize>,
    _anchor: watch::Receiver<usize>,
}

impl TrackedTasks {
    fn new() -> Self {
        let (updates, anchor) = watch::channel(0);
        Self {
            active: AtomicUsize::new(0),
            updates,
            _anchor: anchor,
        }
    }

    fn increment(&self) {
        let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.updates.send(active);
    }

    fn decrement(&self) {
        let active = self.active.fetch_sub(1, Ordering::AcqRel).saturating_sub(1);
        let _ = self.updates.send(active);
    }
}

struct TrackedTaskGuard {
    tasks: Arc<TrackedTasks>,
}

impl Drop for TrackedTaskGuard {
    fn drop(&mut self) {
        self.tasks.decrement();
    }
}

/// Runs the handshake of a client until it ends. Returns nothing if the time limit, a
/// shutdown, or a client that needs the place is first.
pub(crate) async fn complete_handshake<F: Future>(
    handshake: F,
    limit: Option<Duration>,
    slot: Option<&ConnectionSlot>,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<F::Output> {
    let bounded = async {
        tokio::select! {
            output = within(limit, handshake) => output,
            _ = wait_for_shutdown(shutdown) => None,
        }
    };
    match slot {
        Some(slot) => slot.serve(bounded).await.flatten(),
        None => bounded.await,
    }
}

/// Returns nothing if there is a limit and `future` takes longer.
pub(crate) async fn within<F: Future>(limit: Option<Duration>, future: F) -> Option<F::Output> {
    match limit {
        Some(limit) => timeout(limit, future).await.ok(),
        None => Some(future.await),
    }
}

impl ConnectionSupervisor {
    pub fn new(max_connections: usize) -> Self {
        Self {
            slots: ConnectionSlots::new(max_connections),
            tracked_tasks: Arc::new(TrackedTasks::new()),
        }
    }

    pub async fn admit(&self, listener: &'static str, peer: SocketAddr) -> Option<ConnectionSlot> {
        let slot = self.slots.take().await;
        if slot.is_none() {
            tracing::warn!(listener, %peer, "Connection limit reached; dropping connection");
        }
        slot
    }

    pub async fn wait_until_free(&self, count: u32) {
        self.slots.wait_until_free(count).await;
    }

    pub fn spawn_connection<F>(&self, listener: &'static str, peer: Option<SocketAddr>, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(async move {
            tracing::trace!(listener, peer = ?peer, "connection task started");
            future.await;
            tracing::trace!(listener, peer = ?peer, "connection task finished");
        });
    }

    pub fn spawn_tracked<F>(&self, task: &'static str, peer: Option<SocketAddr>, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.tracked_tasks.increment();
        let tasks = self.tracked_tasks.clone();
        tokio::spawn(async move {
            let _guard = TrackedTaskGuard { tasks };
            tracing::trace!(task, peer = ?peer, "transport task started");
            future.await;
            tracing::trace!(task, peer = ?peer, "transport task finished");
        });
    }

    pub async fn wait_for_tracked_tasks(&self) {
        let mut updates = self.tracked_tasks.updates.subscribe();
        loop {
            if *updates.borrow() == 0 {
                break;
            }
            if updates.changed().await.is_err() {
                break;
            }
        }
    }
}

/// Runs an HTTP connection to its end. A shutdown lets the requests in progress
/// finish; the caller's grace period bounds how long that takes.
pub async fn drive_connection<C: Future>(
    connection: C,
    finish_requests: fn(Pin<&mut C>),
    mut shutdown: watch::Receiver<bool>,
) -> C::Output {
    tokio::pin!(connection);
    tokio::select! {
        result = &mut connection => return result,
        _ = wait_for_shutdown(&mut shutdown) => finish_requests(connection.as_mut()),
    }
    connection.await
}

pub async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.changed().await;
}

pub async fn drain_runtime(
    listener_tasks: &mut JoinSet<()>,
    connections: ConnectionSupervisor,
    max_connections: usize,
    grace: Duration,
) {
    let permits_to_wait = u32::try_from(max_connections).unwrap_or(u32::MAX);
    let drain = async {
        while listener_tasks.join_next().await.is_some() {}
        connections.wait_until_free(permits_to_wait).await;
        connections.wait_for_tracked_tasks().await;
    };

    if timeout(grace, drain).await.is_err() {
        tracing::warn!(
            grace_secs = grace.as_secs(),
            "Timed out waiting for listener tasks, accepted connections, and tracked transport tasks to drain"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn tracked_task_waits_until_task_finishes() {
        let supervisor = ConnectionSupervisor::new(1);
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();

        supervisor.spawn_tracked("test-task", None, async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
        });

        started_rx.await.expect("tracked task should start");
        assert!(
            timeout(
                Duration::from_millis(20),
                supervisor.wait_for_tracked_tasks()
            )
            .await
            .is_err(),
            "tracked task drain should wait while task is active"
        );

        let _ = release_tx.send(());
        timeout(Duration::from_secs(1), supervisor.wait_for_tracked_tasks())
            .await
            .expect("tracked task drain should finish");
    }

    #[tokio::test(start_paused = true)]
    async fn handshakes_take_as_long_as_the_client_needs() {
        let (_running, mut shutdown) = watch::channel(false);
        let day = Duration::from_secs(24 * 60 * 60);
        let slow = || tokio::time::sleep(day);
        assert!(
            complete_handshake(slow(), None, None, &mut shutdown)
                .await
                .is_some()
        );
        let limit = Some(Duration::from_secs(1));
        assert!(
            complete_handshake(slow(), limit, None, &mut shutdown)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_unfinished_handshake_makes_room_and_does_not_delay_a_shutdown() {
        let slots = ConnectionSlots::new(1);
        let slot = slots.take().await.unwrap();
        let (stop, mut shutdown) = watch::channel(false);
        let handshake = async {
            let handshake = complete_handshake(pending::<()>(), None, Some(&slot), &mut shutdown);
            let ended = handshake.await;
            drop(slot);
            ended
        };
        let (ended, next) = tokio::join!(handshake, slots.take());
        assert!(ended.is_none() && next.is_some());

        stop.send(true).unwrap();
        let handshake = complete_handshake(pending::<()>(), None, None, &mut shutdown);
        assert!(handshake.await.is_none());
    }
}
