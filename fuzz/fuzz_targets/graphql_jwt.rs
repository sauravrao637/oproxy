//! Queries and tokens, which clients write.
#![no_main]

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use libfuzzer_sys::fuzz_target;
use oproxy::middleware::{
    HeaderMap,
    plugins::{graphql_inspector::GraphQLInspectorMiddleware, jwt_inspector::JwtInspectorMiddleware},
};
use serde_json::json;

fuzz_target!(|text: &str| {
    GraphQLInspectorMiddleware::parse(text);
    // Wrapped in valid JSON, every input reaches the query parser.
    let parse = |query| GraphQLInspectorMiddleware::parse(&json!({ "query": query }).to_string());
    parse(text.to_string());
    // Counts as GraphQL even where the parser gives up.
    assert!(parse(format!("{{{text}")).is_some());

    for name in ["authorization", "cookie"] {
        let mut headers = HeaderMap::new();
        headers.insert(name, text);
        if let Some(token) = JwtInspectorMiddleware::extract_jwt(&headers) {
            JwtInspectorMiddleware::decode_jwt(&token);
        }
    }
    let part = URL_SAFE_NO_PAD.encode(text);
    JwtInspectorMiddleware::decode_jwt(&format!("{part}.{part}."));
});
