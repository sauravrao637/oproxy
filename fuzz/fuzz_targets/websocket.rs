//! WebSocket messages, which either side may send.
#![no_main]

use futures_util::{FutureExt, StreamExt};
use libfuzzer_sys::fuzz_target;
use oproxy::transport::websocket::map_tungstenite_message_to_record;
use std::io::Cursor;
use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

fuzz_target!(|input: (bool, Vec<u8>)| {
    let (from_client, data) = input;
    let role = if from_client { Role::Server } else { Role::Client };
    let stream = tokio::io::join(Cursor::new(data), tokio::io::sink());
    let messages = async {
        let mut socket = WebSocketStream::from_raw_socket(stream, role, None).await;
        while let Some(Ok(message)) = socket.next().await {
            map_tungstenite_message_to_record(&message);
        }
    };
    messages.now_or_never().expect("the stream ends");
});
