//! Shares out the `max_connections` places among clients.
//!
//! A client may keep its connection open between requests for as long as it
//! likes. Only when every place is taken does the connection that has waited
//! longest for a request make room for a new client. A connection with a request
//! in progress is never closed for this.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::body::Body;
use http_body_util::BodyExt as _;
use hyper::Response;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

#[derive(Clone)]
pub struct ConnectionSlots {
    free: Arc<Semaphore>,
    /// The connections that serve requests, and so may have to make room.
    serving: Arc<Mutex<Vec<Arc<Connection>>>>,
}

impl ConnectionSlots {
    pub fn new(count: usize) -> Self {
        Self {
            free: Arc::new(Semaphore::new(count)),
            serving: Arc::default(),
        }
    }

    /// Returns `None` if all places are taken and no connection can make room.
    pub async fn take(&self) -> Option<ConnectionSlot> {
        let permit = match self.free.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                self.dismiss_longest_waiting()?;
                self.free.clone().acquire_owned().await.ok()?
            }
        };
        Some(ConnectionSlot {
            connection: Arc::default(),
            serving: self.serving.clone(),
            _permit: permit,
        })
    }

    pub async fn wait_until_free(&self, count: u32) {
        let _ = self.free.acquire_many(count).await;
    }

    fn dismiss_longest_waiting(&self) -> Option<()> {
        let mut serving = lock(&self.serving);
        let (_, longest) = serving
            .iter()
            .enumerate()
            .filter_map(|(index, connection)| Some((connection.waiting_since()?, index)))
            .min()?;
        serving.swap_remove(longest).make_room.notify_one();
        Some(())
    }
}

/// The place of one connection, given back on drop.
pub struct ConnectionSlot {
    connection: Arc<Connection>,
    serving: Arc<Mutex<Vec<Arc<Connection>>>>,
    _permit: OwnedSemaphorePermit,
}

impl ConnectionSlot {
    /// Runs a connection, or a part of it, until that ends. Returns nothing if it has
    /// to make room first.
    ///
    /// It counts as waiting from this call on, not from the first poll: in a burst
    /// of clients, the next one may arrive before the task of this one runs.
    pub fn serve<F>(&self, connection: F) -> impl Future<Output = Option<F::Output>> + use<F>
    where
        F: Future,
    {
        lock(&self.serving).push(self.connection.clone());
        let listed = Listed {
            connection: self.connection.clone(),
            serving: self.serving.clone(),
        };
        async move {
            tokio::select! {
                output = connection => Some(output),
                _ = listed.connection.make_room.notified() => {
                    tracing::debug!("Closed an idle connection to make room for a new client");
                    None
                }
            }
        }
    }

    /// Runs a request, which stays in progress until its reply has been sent.
    pub fn track<F, E>(
        &self,
        request: F,
    ) -> impl Future<Output = Result<Response<Body>, E>> + use<F, E>
    where
        F: Future<Output = Result<Response<Body>, E>>,
    {
        let in_progress = RequestInProgress::start(self.connection.clone());
        async move {
            let response = request.await?;
            Ok(response.map(|body| {
                Body::new(body.inspect_frame(move |_| {
                    let _held_with_the_body = &in_progress;
                }))
            }))
        }
    }
}

/// A connection that can be asked to make room, as long as this exists.
struct Listed {
    connection: Arc<Connection>,
    serving: Arc<Mutex<Vec<Arc<Connection>>>>,
}

impl Drop for Listed {
    fn drop(&mut self) {
        lock(&self.serving).retain(|other| !Arc::ptr_eq(other, &self.connection));
    }
}

struct Connection {
    usage: Mutex<Usage>,
    make_room: Notify,
}

struct Usage {
    requests: usize,
    last_change: Instant,
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            usage: Mutex::new(Usage {
                requests: 0,
                last_change: Instant::now(),
            }),
            make_room: Notify::new(),
        }
    }
}

impl Connection {
    fn waiting_since(&self) -> Option<Instant> {
        let usage = lock(&self.usage);
        (usage.requests == 0).then_some(usage.last_change)
    }
}

struct RequestInProgress(Arc<Connection>);

impl RequestInProgress {
    fn start(connection: Arc<Connection>) -> Self {
        lock(&connection.usage).requests += 1;
        Self(connection)
    }
}

impl Drop for RequestInProgress {
    fn drop(&mut self) {
        let mut usage = lock(&self.0.usage);
        usage.requests -= 1;
        usage.last_change = Instant::now();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::time::Duration;
    use tokio::task::JoinHandle;

    async fn open(slots: &ConnectionSlots) -> (Arc<ConnectionSlot>, JoinHandle<()>) {
        let slot = Arc::new(slots.take().await.expect("a free place"));
        let serving = slot.clone();
        let task = tokio::spawn(async move {
            serving.serve(std::future::pending::<()>()).await;
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        (slot, task)
    }

    #[tokio::test(start_paused = true)]
    async fn the_longest_waiting_connection_makes_room() {
        let slots = ConnectionSlots::new(2);
        let (first, first_task) = open(&slots).await;
        let (second, second_task) = open(&slots).await;

        // A finished request puts the first connection behind the second.
        let reply = first.track(async { Ok::<_, Infallible>(Response::new(Body::from("ok"))) });
        drop(reply.await);

        drop(second);
        let third = slots.take().await.expect("the second makes room");
        second_task.await.unwrap();
        assert!(!first_task.is_finished());
        drop(third);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_in_progress_keeps_its_place_until_the_reply_is_sent() {
        let slots = ConnectionSlots::new(1);
        let (slot, task) = open(&slots).await;
        let request = slot.track(async { Ok::<_, Infallible>(Response::new(Body::from("ok"))) });
        assert!(slots.take().await.is_none(), "the request is being handled");
        let reply = request.await.unwrap();
        assert!(slots.take().await.is_none(), "the reply is being sent");
        drop((reply, slot));
        assert!(slots.take().await.is_some());
        task.await.unwrap();
    }
}
