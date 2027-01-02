use base64::Engine as _;
use bytes::Bytes;
use oproxy::middleware::{HeaderMap, ResponseContext};
use serde_json::{Value, json};
use std::io::Write;

fn response(body: &[u8], mime: Option<&str>, coding: Option<&str>) -> ResponseContext {
    let mut headers = HeaderMap::new();
    if let Some(mime) = mime {
        headers.insert("Content-Type", mime);
    }
    if let Some(coding) = coding {
        headers.insert("CONTENT-Encoding", coding);
    }
    headers.insert("x-original", "unchanged");
    ResponseContext {
        status: 206,
        headers,
        body: Bytes::copy_from_slice(body),
        request_uri: "/capture?q=1".into(),
        session_id: Some("capture".into()),
        ttfb_ms: 17,
        body_ms: 23,
        ..Default::default()
    }
}

fn roundtrip(original: ResponseContext, marked: bool) {
    let value = serde_json::to_value(&original).unwrap();
    assert_eq!(
        value.get("body_encoding"),
        marked.then_some(&json!("base64"))
    );
    if !marked {
        assert_eq!(value["body"], std::str::from_utf8(&original.body).unwrap());
    }
    let decoded: ResponseContext = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(decoded.body, original.body);
    assert_eq!(
        serde_json::to_value(&decoded.headers).unwrap(),
        serde_json::to_value(&original.headers).unwrap()
    );
    assert_eq!(decoded.status, original.status);
    assert_eq!(decoded.request_uri, original.request_uri);
    assert_eq!(decoded.session_id, original.session_id);
    assert_eq!(decoded.ttfb_ms, original.ttfb_ms);
    assert_eq!(decoded.body_ms, original.body_ms);
    assert_eq!(serde_json::to_value(decoded).unwrap(), value);
}

#[test]
fn encoded_and_truncated_captures_roundtrip_without_header_changes() {
    let payload = b"token=private-value; retained bytes";
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(payload).unwrap();
    let gzip = gzip.finish().unwrap();
    let zstd = zstd::stream::encode_all(payload.as_slice(), 0).unwrap();
    for (coding, bytes) in [("gzip", gzip), ("zstd", zstd)] {
        for mime in [None, Some("text/plain"), Some("application/json")] {
            for length in [0, bytes.len() - 1, bytes.len()] {
                roundtrip(response(&bytes[..length], mime, Some(coding)), length > 0);
            }
        }
    }
    for bytes in [b"\xff\x00".as_slice(), &"€".as_bytes()[..2]] {
        roundtrip(response(bytes, None, None), true);
    }
    roundtrip(response(b"", Some("application/octet-stream"), None), false);
    roundtrip(response(b"abc", Some("image/png"), None), true);
    for coding in ["GZip", " identity , ZSTD ", "custom"] {
        roundtrip(
            response(b"valid text", Some("text/plain"), Some(coding)),
            true,
        );
    }
    for body in ["", "Hello 世界", "YWJj", "<script>alert(1)</script>"] {
        for coding in [None, Some(" identity , IDENTITY ")] {
            roundtrip(response(body.as_bytes(), Some("text/plain"), coding), false);
        }
    }
}

fn legacy(body: &str, mime: &str) -> Value {
    json!({"status":200,"headers":{"content-type":mime,"content-encoding":"gzip"},
        "body":body,"request_uri":"/legacy"})
}

#[test]
fn historical_records_keep_their_original_decoding_rules() {
    for (body, mime, expected) in [
        ("Hello 世界", "text/plain", "Hello 世界".as_bytes()),
        ("YWJj", "application/json", b"YWJj".as_slice()),
        ("YWJj", "application/octet-stream", b"abc".as_slice()),
        ("invalid!", "image/png", b"invalid!".as_slice()),
        ("�lost", "text/plain", "�lost".as_bytes()),
    ] {
        for null_marker in [false, true] {
            let mut value = legacy(body, mime);
            if null_marker {
                value["body_encoding"] = Value::Null;
            }
            let decoded: ResponseContext = serde_json::from_value(value).unwrap();
            assert_eq!(decoded.body.as_ref(), expected);
            assert_eq!(decoded.ttfb_ms, 0);
            assert_eq!(decoded.body_ms, 0);
            assert_eq!(decoded.session_id, None);
        }
    }
}

#[test]
fn explicit_encoding_is_strict_and_decodes_exactly_once() {
    for marker in [
        json!("gzip"),
        json!("BASE64"),
        json!(false),
        json!(7),
        json!({}),
    ] {
        let mut value = legacy("YWJj", "text/plain");
        value["body_encoding"] = marker;
        assert!(serde_json::from_value::<ResponseContext>(value).is_err());
    }
    let mut value = legacy("invalid!", "application/octet-stream");
    value["body_encoding"] = json!("base64");
    assert!(serde_json::from_value::<ResponseContext>(value.clone()).is_err());
    value["body"] = json!(base64::engine::general_purpose::STANDARD.encode(b"YWJj"));
    let decoded: ResponseContext = serde_json::from_value(value).unwrap();
    assert_eq!(decoded.body.as_ref(), b"YWJj");
}

#[tokio::test]
async fn mixed_session_storage_uses_decoded_budget_and_rejects_corruption_atomically() {
    use oproxy::{middleware::RequestContext, session::SessionManager};
    let source = SessionManager::with_body_budget(10, usize::MAX);
    for id in ["legacy", "marked"] {
        source.record_request(
            id.into(),
            RequestContext {
                method: "GET".into(),
                uri: format!("/{id}"),
                ..Default::default()
            },
        );
        source.record_response(
            id.into(),
            response(
                b"abc",
                Some("text/plain"),
                (id == "marked").then_some("gzip"),
            ),
            Default::default(),
        );
    }
    let path = std::env::temp_dir().join(format!("capture-{}.json", uuid::Uuid::new_v4()));
    source.save_to_file(&path).await.unwrap();
    let mut records: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    // Hand-authored legacy wire record shares a file with a newly marked record.
    records["legacy"]["response"] = legacy("abc", "text/plain");
    std::fs::write(&path, serde_json::to_vec(&records).unwrap()).unwrap();
    let target = SessionManager::with_body_budget(10, 6);
    target.load_from_file(&path).await.unwrap();
    assert_eq!(target.get_all_sessions().len(), 2);
    for exchange in target.get_all_sessions() {
        assert_eq!(exchange.response.as_ref().unwrap().body.as_ref(), b"abc");
    }
    target.save_to_file(&path).await.unwrap();
    let saved = std::fs::read(&path).unwrap();
    let snapshot: Value = serde_json::from_slice(&saved).unwrap();
    for (marker, body) in [
        (json!("base64"), "!"),
        (json!("unknown"), "YWJj"),
        (json!(1), "YWJj"),
    ] {
        let mut corrupt = snapshot.clone();
        corrupt["marked"]["response"]["body_encoding"] = marker;
        corrupt["marked"]["response"]["body"] = json!(body);
        std::fs::write(&path, serde_json::to_vec(&corrupt).unwrap()).unwrap();
        assert_eq!(
            target.load_from_file(&path).await.unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        target.save_to_file(&path).await.unwrap();
        let after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after, snapshot);
    }
    let restored = SessionManager::with_body_budget(10, 6);
    restored.load_from_file(&path).await.unwrap();
    assert_eq!(restored.get_all_sessions().len(), 2);
    std::fs::remove_file(path).unwrap();
}
