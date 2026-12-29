// This module reads bytes that others choose.
#![cfg_attr(
    not(test),
    warn(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::io::Read;

use bytes::Bytes;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use zstd::stream::read::Decoder as ZstdDecoder;

use crate::middleware::{HeaderMap, ResponseContext, header_value, remove_header};

/// `None` when the data is damaged or decodes to more than `limit` bytes.
fn read_decoder_to_bytes<R: Read>(reader: R, limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut out)
        .ok()?;
    (out.len() <= limit).then_some(out)
}

fn decode_deflate(bytes: &[u8], limit: usize) -> Option<Vec<u8>> {
    // HTTP "deflate" is zlib-wrapped deflate per RFC 9110. Some servers send
    // raw deflate, so keep that fallback for interoperability.
    read_decoder_to_bytes(ZlibDecoder::new(bytes), limit)
        .or_else(|| read_decoder_to_bytes(DeflateDecoder::new(bytes), limit))
}

fn looks_like_zstd_frame(bytes: &[u8]) -> bool {
    matches!(bytes.get(0..4), Some([0x28, 0xb5, 0x2f, 0xfd]))
        || matches!(
            bytes.get(0..4),
            Some([magic, 0x2a, 0x4d, 0x18]) if (0x50..=0x5f).contains(magic)
        )
}

/// Returns the canonical response body bytes, transparently decompressing
/// gzip/deflate/br/zstd. On success the `content-encoding`/`content-length` headers
/// are stripped so they match the decoded body.
///
/// A body that decodes to more than `limit` bytes is returned still compressed,
/// with its headers, so a small reply cannot exhaust memory.
pub fn decoded_response_body(
    res_headers: &mut HeaderMap,
    res_bytes: &Bytes,
    limit: usize,
) -> Bytes {
    // Replies to HEAD describe a body they do not carry.
    if res_bytes.is_empty() {
        return res_bytes.clone();
    }
    let encoding = header_value(res_headers, "content-encoding")
        .unwrap_or_default()
        .to_lowercase();

    let decoded = if encoding.contains("gzip") {
        read_decoder_to_bytes(GzDecoder::new(&res_bytes[..]), limit)
    } else if encoding.contains("deflate") {
        decode_deflate(res_bytes, limit)
    } else if encoding.contains("br") {
        read_decoder_to_bytes(brotli::Decompressor::new(&res_bytes[..], 4096), limit)
    } else if encoding.contains("zstd") {
        if looks_like_zstd_frame(res_bytes) {
            ZstdDecoder::new(&res_bytes[..])
                .ok()
                .and_then(|decoder| read_decoder_to_bytes(decoder, limit))
        } else {
            Some(res_bytes.to_vec())
        }
    } else {
        None
    };

    if let Some(out) = decoded {
        remove_header(res_headers, "content-encoding");
        remove_header(res_headers, "content-length");
        return Bytes::from(out);
    }

    res_bytes.clone()
}

/// A reply body as the server encoded it.
///
/// Rules and people work with the decoded body. The client gets this one,
/// unless something changed the reply.
pub(crate) struct SentBody {
    encoding: String,
    encoded: Bytes,
    decoded: Bytes,
}

impl SentBody {
    /// Decodes the body of `response`, and returns the original if it was encoded.
    pub(crate) fn decode(response: &mut ResponseContext, limit: usize) -> Option<Self> {
        let encoding = header_value(&response.headers, "content-encoding")?;
        let encoded = response.body.clone();
        response.body = decoded_response_body(&mut response.headers, &encoded, limit);
        if response.headers.contains_key("content-encoding") {
            return None;
        }
        response.decoded_from = Some((encoding.clone(), encoded.len()));
        Some(Self {
            encoding,
            encoded,
            decoded: response.body.clone(),
        })
    }

    /// Puts the original body back if the reply still has the same content.
    pub(crate) fn restore(self, response: &mut ResponseContext) {
        if response.body == self.decoded && !response.headers.contains_key("content-encoding") {
            response.headers.insert("content-encoding", self.encoding);
            response.body = self.encoded;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn compress(encoding: &str, data: &[u8]) -> Bytes {
        let level = flate2::Compression::default();
        match encoding {
            "gzip" => {
                let mut encoder = flate2::write::GzEncoder::new(Vec::new(), level);
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            }
            "deflate" => {
                let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), level);
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            }
            "br" => {
                let mut out = Vec::new();
                brotli::CompressorWriter::new(&mut out, 4096, 5, 22)
                    .write_all(data)
                    .unwrap();
                out
            }
            _ => zstd::stream::encode_all(data, 0).unwrap(),
        }
        .into()
    }

    #[test]
    fn replies_that_decode_past_the_limit_stay_compressed() {
        const LIMIT: usize = 64 * 1024;
        for encoding in ["gzip", "deflate", "br", "zstd"] {
            for (size, decoded) in [(LIMIT, true), (LIMIT + 1, false)] {
                let plain = vec![b'x'; size];
                let sent = compress(encoding, &plain);
                let mut headers = HeaderMap::new();
                headers.insert("content-encoding", encoding);

                let body = decoded_response_body(&mut headers, &sent, LIMIT);

                let expected = if decoded { Bytes::from(plain) } else { sent };
                assert!(body == expected, "{encoding} {size}");
                assert_eq!(headers.contains_key("content-encoding"), !decoded);
            }
        }
    }

    #[test]
    fn replies_without_a_body_keep_their_encoding_headers() {
        for encoding in ["gzip", "deflate", "br", "zstd"] {
            let mut headers = HeaderMap::new();
            headers.insert("content-encoding", encoding);
            headers.insert("content-length", "42");
            decoded_response_body(&mut headers, &Bytes::new(), 1024);
            assert_eq!(headers.len(), 2, "{encoding}");
        }
    }

    #[test]
    fn decoded_response_body_decodes_zlib_wrapped_deflate() {
        let compressed = compress("deflate", b"hello-deflate-body");
        let mut headers = HeaderMap::new();
        headers.insert("Content-Encoding".to_string(), "deflate".to_string());
        headers.insert("Content-Length".to_string(), compressed.len().to_string());

        let bytes = decoded_response_body(&mut headers, &compressed, 1024);

        assert_eq!(&bytes[..], b"hello-deflate-body");
        assert!(!headers.contains_key("Content-Encoding"));
        assert!(!headers.contains_key("Content-Length"));
    }

    #[test]
    fn decoded_response_body_decodes_zstd() {
        let compressed = zstd::stream::encode_all(&b"hello-zstd-body"[..], 0).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("Content-Encoding".to_string(), "zstd".to_string());
        headers.insert("Content-Length".to_string(), compressed.len().to_string());

        let bytes = decoded_response_body(&mut headers, &Bytes::from(compressed), 1024);

        assert_eq!(&bytes[..], b"hello-zstd-body");
        assert!(!headers.contains_key("Content-Encoding"));
        assert!(!headers.contains_key("Content-Length"));
    }

    #[test]
    fn decoded_response_body_preserves_invalid_zstd_frames() {
        let complete = zstd::stream::encode_all(&b"complete decoded payload"[..], 0).unwrap();
        let malformed = vec![0x28, 0xb5, 0x2f, 0xfd, 0xff];
        for frame in [malformed, complete[..complete.len() - 1].to_vec()] {
            let mut headers = HeaderMap::new();
            headers.insert("Content-Encoding".to_string(), "zstd".to_string());
            headers.insert("Content-Length".to_string(), frame.len().to_string());
            let original_headers = headers.clone();
            let original = Bytes::from(frame);

            let decoded = decoded_response_body(&mut headers, &original, 1024);

            assert_eq!(
                decoded, original,
                "invalid frames must not return partial data"
            );
            assert_eq!(headers, original_headers);
        }
    }

    #[test]
    fn decoded_response_body_strips_stale_zstd_header_for_plain_body() {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Encoding".to_string(), "zstd".to_string());
        headers.insert("Content-Length".to_string(), "15".to_string());

        let bytes =
            decoded_response_body(&mut headers, &Bytes::from_static(b"already decoded"), 1024);

        assert_eq!(&bytes[..], b"already decoded");
        assert!(!headers.contains_key("Content-Encoding"));
        assert!(!headers.contains_key("Content-Length"));
    }
}
