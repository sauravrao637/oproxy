//! Closes connections that have gone quiet, if the user asks for it.
//!
//! oproxy does not decide how long a client or server may stay silent. With
//! `idle_timeout_secs` set, a client connection ends once no byte has moved in
//! either direction for that long. The limit wraps the connection itself, so it
//! covers everything carried on it: requests, replies, tunnels and WebSockets.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

pub struct IdleTimeout<S> {
    stream: S,
    clock: Option<Clock>,
}

impl<S> IdleTimeout<S> {
    /// Without a limit, this is the stream itself.
    pub fn new(stream: S, limit: Option<Duration>) -> Self {
        Self {
            stream,
            clock: limit.map(Clock::new),
        }
    }

    /// Notes progress, or fails a stream that has made none for too long.
    fn watch<T>(
        &mut self,
        cx: &mut Context<'_>,
        direction: Direction,
        progress: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let Some(clock) = &mut self.clock else {
            return progress;
        };
        if progress.is_ready() {
            clock.last_progress = Instant::now();
            return progress;
        }
        ready!(clock.poll_expired(cx, direction));
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the connection was idle for too long",
        )))
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Read,
    Write,
}

struct Clock {
    limit: Duration,
    last_progress: Instant,
    /// One alarm per direction, because each may be awaited by another task.
    alarms: [Pin<Box<Sleep>>; 2],
}

impl Clock {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            last_progress: Instant::now(),
            alarms: [0, 1].map(|_| Box::pin(tokio::time::sleep(limit))),
        }
    }

    /// An alarm that rings early, because of progress since it was set, is set
    /// again. That spares a timer update for every read and write.
    fn poll_expired(&mut self, cx: &mut Context<'_>, direction: Direction) -> Poll<()> {
        let alarm = &mut self.alarms[direction as usize];
        loop {
            ready!(alarm.as_mut().poll(cx));
            let deadline = self.last_progress + self.limit;
            if Instant::now() >= deadline {
                return Poll::Ready(());
            }
            alarm.as_mut().reset(deadline);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for IdleTimeout<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let progress = Pin::new(&mut self.stream).poll_read(cx, buf);
        self.watch(cx, Direction::Read, progress)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for IdleTimeout<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let progress = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.watch(cx, Direction::Write, progress)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let progress = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.watch(cx, Direction::Write, progress)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    const LIMIT: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn silence_ends_a_connection_only_with_a_limit() {
        let (_client, server) = duplex(16);
        let mut stream = IdleTimeout::new(server, Some(LIMIT));
        let started = Instant::now();
        let error = stream.read_u8().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < LIMIT * 2);

        let (_client, server) = duplex(16);
        let mut stream = IdleTimeout::new(server, None);
        let waiting = tokio::time::timeout(LIMIT * 1000, stream.read_u8()).await;
        assert!(waiting.is_err(), "nothing may end it");
    }

    #[tokio::test(start_paused = true)]
    async fn traffic_in_one_direction_keeps_the_other_open() {
        let (mut client, server) = duplex(16);
        let (mut reader, mut writer) = tokio::io::split(IdleTimeout::new(server, Some(LIMIT)));
        let reading = tokio::spawn(async move { reader.read_u8().await });
        for _ in 0..5 {
            tokio::time::sleep(LIMIT / 2).await;
            writer.write_all(b"x").await.unwrap();
        }
        tokio::time::sleep(LIMIT / 2).await;
        client.write_all(b"y").await.unwrap();
        assert_eq!(reading.await.unwrap().unwrap(), b'y');
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_is_idle_too() {
        let (_client, server) = duplex(1);
        let mut stream = IdleTimeout::new(server, Some(LIMIT));
        let error = stream.write_all(b"more than fits").await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
