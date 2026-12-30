//! How body bytes are written to JSON, for saved sessions, the API and HAR.
//!
//! Text stays readable. Anything that text would damage is base64, marked as
//! such, so every byte survives.

// This module reads bytes that others choose.
#![cfg_attr(
    not(test),
    warn(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;

use super::{HeaderMap, content_type_of, is_content_encoded, is_grpc};
use crate::core::engine::is_binary_content_type;

pub(crate) const BASE64: &str = "base64";

/// Whether the body is meant to be read as text. It may still use a charset
/// other than UTF-8, or be cut in the middle of a character.
pub(crate) fn is_text(body: &[u8], headers: &HeaderMap) -> bool {
    body.is_empty()
        || !(is_content_encoded(headers)
            || is_binary_content_type(&content_type_of(headers))
            || is_held_grpc_message(headers)
            || body.contains(&0))
}

/// A gRPC message held by a breakpoint comes without its frame and can look like
/// text, but it holds the lengths of its fields, so editing it as text breaks it.
fn is_held_grpc_message(headers: &HeaderMap) -> bool {
    is_grpc(headers)
        && headers.contains_key("x-oproxy-grpc-direction")
        && !content_type_of(headers).contains("json")
}

/// The body as text, if nothing is lost by treating it that way.
pub(crate) fn lossless_text<'a>(body: &'a [u8], headers: &HeaderMap) -> Option<&'a str> {
    is_text(body, headers)
        .then(|| std::str::from_utf8(body).ok())
        .flatten()
}

/// The body as a JSON string, and its encoding when that is not plain text.
pub(crate) fn encode(body: &[u8], headers: &HeaderMap) -> (String, Option<String>) {
    match lossless_text(body, headers) {
        Some(text) => (text.to_owned(), None),
        None => (STANDARD.encode(body), Some(BASE64.to_owned())),
    }
}

/// Inverse of [`encode`].
pub(crate) fn decode(body: String, encoding: Option<&str>) -> Result<Bytes, String> {
    match encoding {
        None => Ok(body.into()),
        Some(BASE64) => STANDARD
            .decode(body)
            .map(Bytes::from)
            .map_err(|error| format!("invalid base64 body: {error}")),
        Some(other) => Err(format!("unsupported body_encoding: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn every_byte_survives_json() {
        let every_byte: Vec<u8> = (0..=255).collect();
        for body in [&every_byte[..], b"text", b"nul \0 inside", b""] {
            for headers in [
                headers(&[]),
                headers(&[("content-type", "image/png")]),
                headers(&[("content-encoding", "gzip")]),
            ] {
                let (text, encoding) = encode(body, &headers);
                assert_eq!(decode(text, encoding.as_deref()).unwrap(), body);
            }
        }
    }

    #[test]
    fn ordinary_text_stays_readable() {
        let (text, encoding) = encode("h\u{e9}llo".as_bytes(), &headers(&[]));
        assert_eq!((text.as_str(), encoding), ("h\u{e9}llo", None));
    }

    #[test]
    fn held_grpc_messages_are_not_offered_as_text() {
        let held = |mime| {
            headers(&[
                ("content-type", mime),
                ("x-oproxy-grpc-direction", "request"),
            ])
        };
        let message = b"\x0a\x05third";
        assert_eq!(
            encode(message, &held("application/grpc")).1.as_deref(),
            Some(BASE64)
        );
        assert_eq!(encode(b"{}", &held("application/grpc+json")).1, None);
        // Clients can send this header as well.
        assert_eq!(encode(b"text", &held("text/plain")).1, None);
    }

    #[test]
    fn unknown_or_damaged_encodings_are_rejected() {
        assert!(decode("abc".into(), Some("rot13")).is_err());
        assert!(decode("not base64!".into(), Some(BASE64)).is_err());
    }
}
