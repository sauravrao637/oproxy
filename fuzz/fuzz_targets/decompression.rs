//! Reply bodies, whose encoding and content the server picks.
#![no_main]

use bytes::Bytes;
use flate2::{Compression, bufread::GzEncoder};
use libfuzzer_sys::fuzz_target;
use oproxy::{core::decompression::decoded_response_body, middleware::HeaderMap};
use std::io::Read;

const LIMIT: usize = 4096;

fn decode(encoding: &str, body: &Bytes) -> (Bytes, bool) {
    let mut headers = HeaderMap::new();
    headers.insert("content-encoding", encoding);
    let decoded = decoded_response_body(&mut headers, body, LIMIT);
    (decoded, !headers.contains_key("content-encoding"))
}

fuzz_target!(|data: &[u8]| {
    let body = Bytes::copy_from_slice(data);
    for encoding in ["gzip", "deflate", "br", "zstd", "unknown"] {
        let (decoded, changed) = decode(encoding, &body);
        if changed {
            assert!(decoded.len() <= LIMIT.max(body.len()), "{encoding} grew past the limit");
        } else {
            assert_eq!(decoded, body, "{encoding} was given up on, but the body changed");
        }
    }

    let mut gzip = Vec::new();
    let encoded = GzEncoder::new(data, Compression::fast()).read_to_end(&mut gzip);
    encoded.expect("writing to memory works");
    let zstd = zstd::encode_all(data, 1).expect("writing to memory works");
    for (encoding, encoded) in [("gzip", gzip), ("zstd", zstd)] {
        let (decoded, changed) = decode(encoding, &encoded.into());
        assert_eq!(changed, data.len() <= LIMIT, "{encoding} limit");
        assert!(!changed || decoded == body, "{encoding} round trip");
    }
});
