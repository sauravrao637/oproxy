//! Bodies on their way through oproxy, in either direction.
//!
//! A body passes on as it arrives, unless a rule needs it. Then as much of it is
//! held as `max_body_bytes` allows. Trailers, which follow the body, are kept: gRPC
//! puts the result of a call there.

use std::{
    collections::VecDeque,
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
};

use axum::body::Body;
use bytes::{Bytes, BytesMut};
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::{BodyExt as _, Full, StreamBody};

use crate::middleware::HeaderMap;

/// What became of the attempt to hold a body.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Hold {
    Complete,
    TooLarge,
    BrokenOff,
}

pub(crate) struct PassingBody<B: HttpBody> {
    body: B,
    /// Read ahead by [`hold`](Self::hold), to be handed out first.
    held: VecDeque<Bytes>,
    failure: Option<B::Error>,
    trailers: HeaderMap,
}

impl<B: HttpBody<Data = Bytes> + Unpin> PassingBody<B> {
    pub(crate) fn new(body: B) -> Self {
        Self {
            body,
            held: VecDeque::new(),
            failure: None,
            trailers: HeaderMap::new(),
        }
    }

    /// Whether the message ended with its headers. gRPC reports an immediate
    /// failure this way, and clients only accept it if nothing follows.
    pub(super) fn is_finished(&self) -> bool {
        self.held.is_empty() && self.failure.is_none() && self.body.is_end_stream()
    }

    /// Reads ahead until the body ends or exceeds `limit` bytes. Nothing is lost:
    /// the other methods still return the whole body, or the error that cut it
    /// short.
    pub(super) async fn hold(&mut self, limit: usize) -> Hold {
        let mut held = VecDeque::new();
        let mut length = 0;
        let outcome = loop {
            match self.chunk().await {
                Ok(Some(chunk)) => {
                    length += chunk.len();
                    held.push_back(chunk);
                    if length > limit {
                        break Hold::TooLarge;
                    }
                }
                Ok(None) => break Hold::Complete,
                Err(error) => {
                    self.failure = Some(error);
                    break Hold::BrokenOff;
                }
            }
        };
        self.held = held;
        outcome
    }

    /// The next piece of the body, or `None` once it is complete.
    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, B::Error> {
        if let Some(chunk) = self.held.pop_front() {
            return Ok(Some(chunk));
        }
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        while let Some(frame) = self.body.frame().await.transpose()? {
            match frame.into_data() {
                Ok(data) => return Ok(Some(data)),
                Err(frame) => {
                    if let Ok(trailers) = frame.into_trailers() {
                        self.trailers = HeaderMap::from(&trailers);
                    }
                }
            }
        }
        Ok(None)
    }

    /// The trailers, which are known once the body is complete.
    pub(super) fn into_trailers(self) -> HeaderMap {
        self.trailers
    }

    pub(crate) async fn collect(mut self) -> Result<(Bytes, HeaderMap), B::Error> {
        let mut body = BytesMut::new();
        while let Some(chunk) = self.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok((body.freeze(), self.trailers))
    }
}

/// The body of a client's request.
///
/// A server may answer, or be gone, before all of it has arrived. Closing the
/// connection then could destroy the answer before the client reads it, so the rest
/// is read and thrown away.
pub(crate) struct RequestStream(Body);

impl RequestStream {
    pub(super) fn new(body: Body) -> PassingBody<Self> {
        PassingBody::new(Self(body))
    }
}

impl HttpBody for RequestStream {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.0).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}

impl Drop for RequestStream {
    fn drop(&mut self) {
        if self.0.is_end_stream() {
            return;
        }
        let mut rest = std::mem::take(&mut self.0);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { while let Some(Ok(_)) = rest.frame().await {} });
        }
    }
}

pub(super) fn body_with_trailers(body: Bytes, trailers: &HeaderMap) -> Body {
    if trailers.is_empty() {
        return body.into();
    }
    let trailers = std::future::ready(Some(Ok::<_, Infallible>(trailers.to_http())));
    Body::new(Full::new(body).with_trailers(trailers))
}

/// A held body whose client did not say how long it is, so neither does this.
pub(super) fn body_without_length(body: Bytes, trailers: &HeaderMap) -> reqwest::Body {
    let trailers = (!trailers.is_empty()).then(|| Frame::trailers(trailers.to_http()));
    let data = (!body.is_empty()).then(|| Frame::data(body));
    let frames = data.into_iter().chain(trailers).map(Ok::<_, Infallible>);
    reqwest::Body::wrap(StreamBody::new(futures_util::stream::iter(
        frames.collect::<Vec<_>>(),
    )))
}
