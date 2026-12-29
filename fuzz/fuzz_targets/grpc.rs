//! gRPC messages, which either side may cut or damage.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oproxy::middleware::plugins::grpc_inspector::{GrpcFrameSplitter, GrpcInspectorMiddleware};

fuzz_target!(|input: (Vec<u8>, usize)| {
    let (data, cut) = input;
    GrpcInspectorMiddleware::decode_wire_format(&data);
    GrpcInspectorMiddleware::parse_uri(&String::from_utf8_lossy(&data));

    // The network may cut the stream anywhere, which must not change a message.
    let whole = GrpcFrameSplitter::new().push(&data);
    let (first, rest) = data.split_at(cut % (data.len() + 1));
    let mut splitter = GrpcFrameSplitter::new();
    let mut frames = splitter.push(first);
    frames.extend(splitter.push(rest));
    assert_eq!(frames, whole);

    let consumed: usize = whole.iter().map(|frame| 5 + frame.message.len()).sum();
    assert_eq!(splitter.is_between_messages(), consumed == data.len());
});
