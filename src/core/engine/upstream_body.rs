//! Reads an upstream response frame by frame, so that its trailers survive.
//!
//! Trailers follow the body. gRPC puts the result of a call there, so a proxy
//! that loses them turns failed calls into successful ones.

use std::{collections::VecDeque, convert::Infallible};

use axum::body::Body;
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};

use crate::middleware::HeaderMap;

pub(crate) struct UpstreamBody {
    body: reqwest::Body,
    /// Read ahead by [`hold`](Self::hold), to be handed out first.
    held: VecDeque<Bytes>,
    failure: Option<reqwest::Error>,
    trailers: HeaderMap,
}

impl UpstreamBody {
    pub(crate) fn new(response: reqwest::Response) -> Self {
        Self {
            body: response.into(),
            held: VecDeque::new(),
            failure: None,
            trailers: HeaderMap::new(),
        }
    }

    /// Whether the response ended with its headers. gRPC reports an immediate
    /// failure this way, and clients only accept it if nothing follows.
    pub(super) fn is_finished(&self) -> bool {
        self.held.is_empty() && http_body::Body::is_end_stream(&self.body)
    }

    /// Reads ahead until the body ends or exceeds `limit` bytes, and tells
    /// whether it ended. Nothing is lost: the other methods still return the
    /// whole body, or the error that cut it short.
    pub(super) async fn hold(&mut self, limit: usize) -> bool {
        let mut held = VecDeque::new();
        let mut length = 0;
        let ended = loop {
            match self.chunk().await {
                Ok(Some(chunk)) => {
                    length += chunk.len();
                    held.push_back(chunk);
                    if length > limit {
                        break false;
                    }
                }
                Ok(None) => break true,
                Err(error) => {
                    self.failure = Some(error);
                    break true;
                }
            }
        };
        self.held = held;
        ended
    }

    /// The next piece of the body, or `None` once it is complete.
    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, reqwest::Error> {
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
                        for (name, value) in &trailers {
                            let value = String::from_utf8_lossy(value.as_bytes());
                            self.trailers.append(name.as_str(), value);
                        }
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

    pub(crate) async fn collect(mut self) -> Result<(Bytes, HeaderMap), reqwest::Error> {
        let mut body = bytes::BytesMut::new();
        while let Some(chunk) = self.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok((body.freeze(), self.trailers))
    }
}

pub(super) fn to_http_trailers(trailers: &HeaderMap) -> axum::http::HeaderMap {
    trailers
        .iter()
        .filter_map(|(name, value)| Some((name.parse().ok()?, value.parse().ok()?)))
        .fold(axum::http::HeaderMap::new(), |mut map, (name, value)| {
            let name: axum::http::HeaderName = name;
            map.append(name, value);
            map
        })
}

pub(super) fn body_with_trailers(body: Bytes, trailers: &HeaderMap) -> Body {
    if trailers.is_empty() {
        return body.into();
    }
    let trailers = std::future::ready(Some(Ok::<_, Infallible>(to_http_trailers(trailers))));
    Body::new(Full::new(body).with_trailers(trailers))
}
