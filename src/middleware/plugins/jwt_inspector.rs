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
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;

use crate::middleware::{Middleware, MiddlewareAction, RequestContext};
use crate::session::JwtInfo;

pub struct JwtInspectorMiddleware;

impl JwtInspectorMiddleware {
    pub fn extract_jwt(headers: &crate::middleware::HeaderMap) -> Option<String> {
        // Authorization: Bearer <token>
        if let Some(auth) = headers.get("authorization")
            && let Some((scheme, token)) = auth.split_at_checked(7)
            && scheme.eq_ignore_ascii_case("bearer ")
            && !token.trim().is_empty()
        {
            return Some(token.trim().to_string());
        }
        // Cookie header — look for token=, jwt=, access_token=
        if let Some(cookie) = headers.get("cookie") {
            for part in cookie.split(';') {
                let part = part.trim();
                for name in &["token", "jwt", "access_token"] {
                    if let Some((key, value)) = part.split_once('=')
                        && key == *name
                        && !value.trim().is_empty()
                    {
                        return Some(value.trim().to_string());
                    }
                }
            }
        }
        None
    }

    pub fn decode_jwt(token: &str) -> Option<JwtInfo> {
        let (header, rest) = token.split_once('.')?;
        let (payload, _signature) = rest.split_once('.')?;
        let header_bytes = URL_SAFE_NO_PAD.decode(header).ok()?;
        let payload_bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;

        let header: serde_json::Value = serde_json::from_slice(&header_bytes).ok()?;
        let claims: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;

        let alg_none_warning = header
            .get("alg")
            .and_then(|a| a.as_str())
            .map(|a| a.eq_ignore_ascii_case("none"))
            .unwrap_or(false);

        let expired = claims
            .get("exp")
            .and_then(|e| e.as_i64())
            .map(|exp| exp < Utc::now().timestamp())
            .unwrap_or(false);

        Some(JwtInfo {
            header,
            claims,
            expired,
            alg_none_warning,
        })
    }
}

#[async_trait]
impl Middleware for JwtInspectorMiddleware {
    fn name(&self) -> &str {
        "JwtInspectorMiddleware"
    }

    fn body_hint(
        &self,
        _head: &crate::middleware::RequestContext,
    ) -> crate::core::forward::BodyHint {
        crate::core::forward::BodyHint::StreamingInspect {
            granularity: crate::core::forward::Granularity::Bytes,
        }
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        if let Some(token) = Self::extract_jwt(&ctx.headers)
            && let Some(info) = Self::decode_jwt(&token)
        {
            ctx.inspector.jwt = Some(info);
        }
        MiddlewareAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::HeaderMap;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn make_jwt(header: &str, payload: &str) -> String {
        let h = URL_SAFE_NO_PAD.encode(header.as_bytes());
        let p = URL_SAFE_NO_PAD.encode(payload.as_bytes());
        format!("{}.{}.fakesig", h, p)
    }

    #[test]
    fn extract_jwt_from_bearer_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization".to_string(),
            "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyIn0.sig".to_string(),
        );
        let token = JwtInspectorMiddleware::extract_jwt(&headers);
        assert!(token.is_some());
        assert!(token.unwrap().starts_with("eyJ"));
    }

    #[test]
    fn extract_jwt_from_cookie_token() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "cookie".to_string(),
            "session=abc; token=mytoken123; other=val".to_string(),
        );
        let token = JwtInspectorMiddleware::extract_jwt(&headers);
        assert_eq!(token.as_deref(), Some("mytoken123"));
    }

    #[test]
    fn extract_jwt_from_cookie_jwt_name() {
        let mut headers = HeaderMap::new();
        headers.insert("cookie".to_string(), "jwt=tok.en.val".to_string());
        let token = JwtInspectorMiddleware::extract_jwt(&headers);
        assert_eq!(token.as_deref(), Some("tok.en.val"));
    }

    #[test]
    fn extract_jwt_from_cookie_access_token() {
        let mut headers = HeaderMap::new();
        headers.insert("cookie".to_string(), "access_token=at.123.sig".to_string());
        let token = JwtInspectorMiddleware::extract_jwt(&headers);
        assert_eq!(token.as_deref(), Some("at.123.sig"));
    }

    #[test]
    fn no_jwt_returns_none() {
        let headers = HeaderMap::new();
        assert!(JwtInspectorMiddleware::extract_jwt(&headers).is_none());
    }

    #[test]
    fn decode_valid_jwt_parses_header_and_claims() {
        let token = make_jwt(
            r#"{"alg":"HS256","typ":"JWT"}"#,
            r#"{"sub":"user","iss":"test"}"#,
        );
        let info = JwtInspectorMiddleware::decode_jwt(&token).unwrap();
        assert_eq!(info.header["alg"], "HS256");
        assert_eq!(info.claims["sub"], "user");
        assert!(!info.alg_none_warning);
        assert!(!info.expired);
    }

    #[test]
    fn decode_jwt_detects_alg_none() {
        let token = make_jwt(r#"{"alg":"none"}"#, r#"{"sub":"x"}"#);
        let info = JwtInspectorMiddleware::decode_jwt(&token).unwrap();
        assert!(info.alg_none_warning);
    }

    #[test]
    fn decode_jwt_detects_expired() {
        // exp in the past
        let token = make_jwt(r#"{"alg":"HS256"}"#, r#"{"exp":1000000}"#);
        let info = JwtInspectorMiddleware::decode_jwt(&token).unwrap();
        assert!(info.expired);
    }

    #[test]
    fn decode_jwt_not_expired_for_future() {
        let token = make_jwt(r#"{"alg":"HS256"}"#, r#"{"exp":9999999999}"#);
        let info = JwtInspectorMiddleware::decode_jwt(&token).unwrap();
        assert!(!info.expired);
    }

    #[test]
    fn invalid_jwt_returns_none() {
        assert!(JwtInspectorMiddleware::decode_jwt("notajwt").is_none());
        assert!(JwtInspectorMiddleware::decode_jwt("a.b").is_none());
        assert!(JwtInspectorMiddleware::decode_jwt("!!!.!!!.!!!").is_none());
    }
}
