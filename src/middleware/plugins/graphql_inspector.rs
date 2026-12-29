// This module reads bytes that others choose.
#![cfg_attr(
    not(test),
    warn(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use async_trait::async_trait;
use graphql_parser::query::{Definition, OperationDefinition, parse_query};

use crate::core::forward::{ApplicationProtocol, BodyHint};
use crate::middleware::{HeaderMap, Middleware, MiddlewareAction, RequestContext};
use crate::session::GraphQLInfo;

pub struct GraphQLInspectorMiddleware;

impl GraphQLInspectorMiddleware {
    /// Describes a request whose whole body is known, if it is a GraphQL call.
    pub fn inspect(headers: &HeaderMap, body: &[u8]) -> Option<GraphQLInfo> {
        let announced = ApplicationProtocol::of_body(headers);
        matches!(
            announced,
            ApplicationProtocol::Json | ApplicationProtocol::Graphql
        )
        .then(|| Self::parse(&String::from_utf8_lossy(body)))
        .flatten()
    }

    /// Describes the operation in a request body, or all of them if it is a batch.
    pub fn parse(body: &str) -> Option<GraphQLInfo> {
        let batch = match serde_json::from_str(body).ok()? {
            serde_json::Value::Array(batch) => batch,
            single => return Self::parse_one(&single),
        };
        let operations: Vec<_> = batch.iter().map(Self::parse_one).collect::<Option<_>>()?;
        let mut types: Vec<_> = operations.iter().map(|o| &*o.operation_type).collect();
        types.dedup();
        let names: Vec<_> = operations
            .iter()
            .filter_map(|o| o.operation_name.as_deref())
            .collect();
        (!operations.is_empty()).then(|| GraphQLInfo {
            operation_type: types.join(", "),
            operation_name: (!names.is_empty()).then(|| names.join(", ")),
            variables: Some(operations.iter().map(|o| o.variables.clone()).collect()),
        })
    }

    fn parse_one(request: &serde_json::Value) -> Option<GraphQLInfo> {
        // A document may hold several operations, of which this one runs.
        let chosen = request.get("operationName").and_then(|name| name.as_str());
        let query = request.get("query")?.as_str()?;
        let (operation_type, name) = Self::parse_operation(query, chosen)?;
        Some(GraphQLInfo {
            operation_type,
            operation_name: chosen.map(str::to_string).or(name),
            variables: request.get("variables").cloned(),
        })
    }

    /// The type and name of the `chosen` operation, or else of the first.
    fn parse_operation(query_str: &str, chosen: Option<&str>) -> Option<(String, Option<String>)> {
        let document = parse_query::<String>(query_str);
        let definitions = document.as_ref().map_or(&[][..], |d| &d.definitions);
        let mut operations = definitions.iter().filter_map(|definition| {
            let Definition::Operation(operation) = definition else {
                return None;
            };
            Some(match operation {
                OperationDefinition::Query(q) => ("query", q.name.as_deref()),
                OperationDefinition::Mutation(m) => ("mutation", m.name.as_deref()),
                OperationDefinition::Subscription(s) => ("subscription", s.name.as_deref()),
                OperationDefinition::SelectionSet(_) => ("query", None),
            })
        });
        let first = operations.clone().next();
        if let Some((kind, name)) = operations
            .find(|o| chosen.is_some() && o.1 == chosen)
            .or(first)
        {
            return Some((kind.to_string(), name.map(str::to_string)));
        }
        // Newer syntax than the parser knows is still GraphQL, unlike the `query` of
        // a search.
        let document = query_str.trim_start().to_lowercase();
        ["query", "mutation", "subscription", "{"]
            .into_iter()
            .find(|start| document.starts_with(start))
            .map(|start| (start.replace('{', "query"), None))
    }
}

#[async_trait]
impl Middleware for GraphQLInspectorMiddleware {
    fn name(&self) -> &str {
        "GraphQLInspectorMiddleware"
    }

    /// The recorder inspects a body that passes once it has a copy of all of it.
    fn body_hint(&self, _head: &RequestContext) -> BodyHint {
        BodyHint::PASSING
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        if let Some(info) = Self::inspect(&ctx.headers, &ctx.body) {
            ctx.inspector.graphql = Some(info);
        }
        MiddlewareAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn make_ctx(content_type: &str, body: &str) -> RequestContext {
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("content-type", content_type.to_string());
        RequestContext {
            method: "POST".to_string(),
            uri: "/graphql".to_string(),
            headers,
            body: bytes::Bytes::from(body.to_string()),
            host: "api.example.com".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn query_detected_and_parsed() {
        let body = r#"{"query":"{ user { id name } }"}"#;
        let info = GraphQLInspectorMiddleware::parse(body).unwrap();
        assert_eq!(info.operation_type, "query");
        assert!(info.operation_name.is_none());
    }

    #[test]
    fn batches_name_every_operation() {
        let body =
            r#"[{"query":"query A { a }","variables":{"x":1}},{"query":"mutation B { b }"}]"#;
        let info = GraphQLInspectorMiddleware::parse(body).unwrap();
        assert_eq!(info.operation_type, "query, mutation");
        assert_eq!(info.operation_name.as_deref(), Some("A, B"));
        assert_eq!(info.variables, Some(serde_json::json!([{"x": 1}, null])));
        assert!(GraphQLInspectorMiddleware::parse("[]").is_none());
    }

    #[test]
    fn the_query_of_a_search_is_not_graphql() {
        assert!(GraphQLInspectorMiddleware::parse(r#"{"query":"red shoes"}"#).is_none());
    }

    #[test]
    fn named_query_extracts_name() {
        let body = r#"{"query":"query GetUser { user { id } }"}"#;
        let info = GraphQLInspectorMiddleware::parse(body).unwrap();
        assert_eq!(info.operation_type, "query");
        assert_eq!(info.operation_name.as_deref(), Some("GetUser"));
    }

    #[test]
    fn mutation_detected() {
        let body =
            r#"{"query":"mutation CreateUser($name: String!) { createUser(name: $name) { id } }"}"#;
        let info = GraphQLInspectorMiddleware::parse(body).unwrap();
        assert_eq!(info.operation_type, "mutation");
        assert_eq!(info.operation_name.as_deref(), Some("CreateUser"));
    }

    #[test]
    fn subscription_detected() {
        let body = r#"{"query":"subscription OnMessage { messageAdded { id text } }"}"#;
        let info = GraphQLInspectorMiddleware::parse(body).unwrap();
        assert_eq!(info.operation_type, "subscription");
    }

    #[test]
    fn variables_extracted() {
        let body = r#"{"query":"mutation M($x: Int!) { foo(x: $x) }","variables":{"x":42}}"#;
        let info = GraphQLInspectorMiddleware::parse(body).unwrap();
        let vars = info.variables.unwrap();
        assert_eq!(vars["x"], 42);
    }

    #[test]
    fn non_graphql_post_ignored() {
        let ctx = make_ctx("application/json", r#"{"name":"test"}"#);
        assert!(GraphQLInspectorMiddleware::inspect(&ctx.headers, &ctx.body).is_none());
    }

    #[test]
    fn non_json_content_type_ignored() {
        let ctx = make_ctx("text/plain", r#"{"query":"{ user { id } }"}"#);
        assert!(GraphQLInspectorMiddleware::inspect(&ctx.headers, &ctx.body).is_none());
    }

    #[test]
    fn graphql_content_type_with_query_field_detected() {
        let ctx = make_ctx("application/graphql", r#"{"query":"{ user { id } }"}"#);
        assert!(GraphQLInspectorMiddleware::inspect(&ctx.headers, &ctx.body).is_some());
    }

    #[test]
    fn application_json_with_query_field_detected() {
        let ctx = make_ctx("application/json", r#"{"query":"{ user { id } }"}"#);
        assert!(GraphQLInspectorMiddleware::inspect(&ctx.headers, &ctx.body).is_some());
    }

    /// The client picks the depth, and an overflowing stack ends the process.
    #[test]
    fn deeply_nested_queries_are_survived() {
        for (open, close) in [("{a", "}"), ("{a(b:[", "])}"), ("query($a:[", "]){a}")] {
            let query = open.repeat(100_000) + &close.repeat(100_000);
            let body = serde_json::json!({ "query": query }).to_string();
            let info = GraphQLInspectorMiddleware::parse(&body).unwrap();
            assert_eq!(info.operation_type, "query");
        }
    }

    #[test]
    fn the_chosen_operation_of_a_document_counts() {
        let body = r#"{"query":"query Read { a } mutation Write { b }","operationName":"Write"}"#;
        for (body, kind, name) in [
            (body.to_string(), "mutation", "Write"),
            (format!("[{body},{body}]"), "mutation", "Write, Write"),
            (body.replace(r#""Write""#, "null"), "query", "Read"),
        ] {
            let info = GraphQLInspectorMiddleware::parse(&body).unwrap();
            assert_eq!(info.operation_type, kind);
            assert_eq!(info.operation_name.as_deref(), Some(name));
        }
    }
}
