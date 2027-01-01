//! The SOCKS5 handshake, which anyone who can connect may send.
#![no_main]

use futures_util::FutureExt;
use libfuzzer_sys::fuzz_target;
use oproxy::transport::socks5::handshake;
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    let mut stream = tokio::io::join(Cursor::new(data.to_vec()), tokio::io::sink());
    let result = handshake(&mut stream).now_or_never();
    // All input is there from the start, so nothing is left to wait for.
    if let Ok(target) = result.expect("the handshake ends") {
        assert!(target.host.len() <= 255);
    }
});
