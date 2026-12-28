use async_trait::async_trait;
use bytes::Bytes;
use mlua::{Lua, VmState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::middleware::{
    HeaderMap, Middleware, MiddlewareAction, RequestContext, ResponseContext, apply_message_edits,
    full_body_if,
};

/// What one run of a script may use. `None` means no limit.
#[derive(Debug, Clone, Copy)]
pub struct LuaLimits {
    pub time: Option<Duration>,
    /// Bytes, on top of room for copies of the message body.
    pub memory: Option<usize>,
}

impl Default for LuaLimits {
    fn default() -> Self {
        Self {
            time: Some(Duration::from_millis(500)),
            memory: Some(64 * 1024 * 1024),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LuaScript {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub code: String,
    pub enabled: bool,
}

pub type SharedLuaScripts = Arc<RwLock<Vec<LuaScript>>>;

pub struct LuaEngineMiddleware {
    pub scripts: SharedLuaScripts,
    limits: LuaLimits,
}

impl LuaEngineMiddleware {
    pub fn new(scripts: SharedLuaScripts, limits: LuaLimits) -> Self {
        Self { scripts, limits }
    }
}

/// Create a sandboxed Lua state — remove dangerous globals.
fn make_sandbox() -> mlua::Result<Lua> {
    let lua = Lua::new();
    {
        let globals = lua.globals();
        for name in &[
            "io",
            "os",
            "package",
            "require",
            "load",
            "loadfile",
            "dofile",
            "debug",
            "coroutine",
        ] {
            globals.raw_remove(*name)?;
        }
        // Limit string.rep to prevent memory exhaustion (e.g. string.rep("x", 2^30)).
        let string_table: mlua::Table = globals.get("string")?;
        string_table.set(
            "rep",
            lua.create_function(
                |lua, (s, n, sep): (mlua::LuaString, i64, Option<mlua::LuaString>)| {
                    let mut unit = sep.map(|sep| sep.as_bytes().to_vec()).unwrap_or_default();
                    let sep_len = unit.len();
                    unit.extend_from_slice(&s.as_bytes());
                    // The timeout cannot stop native code, so an empty result
                    // must not loop `n` times.
                    if n <= 0 || unit.is_empty() {
                        return lua.create_string("");
                    }
                    let n = usize::try_from(n).unwrap_or(usize::MAX);
                    if unit.len().saturating_mul(n) - sep_len > 1_048_576 {
                        return Err(mlua::Error::RuntimeError(
                            "string.rep: output exceeds 1 MiB limit".into(),
                        ));
                    }
                    lua.create_string(&unit.repeat(n)[sep_len..])
                },
            )?,
        )?;
    }
    Ok(lua)
}

/// Execute Lua code with a time limit enforced via the debug hook.
fn exec_within(limit: Option<Duration>, lua: &Lua, code: &str) -> mlua::Result<()> {
    let Some(limit) = limit else {
        return lua.load(code).exec();
    };
    let started = Instant::now();
    let _ = lua.set_hook(
        mlua::HookTriggers::new().every_nth_instruction(1000),
        move |_lua, _debug| {
            if started.elapsed() >= limit {
                Err(mlua::Error::RuntimeError("script timeout".into()))
            } else {
                Ok(VmState::Continue)
            }
        },
    );
    let res = lua.load(code).exec();
    lua.remove_hook();
    res
}

/// Inject request data into Lua globals.
fn inject_request(
    lua: &Lua,
    method: &str,
    uri: &str,
    body: &[u8],
    headers: &HashMap<String, String>,
) -> mlua::Result<()> {
    let request = lua.create_table()?;
    request.set("method", method)?;
    request.set("uri", uri)?;
    // Lua strings hold any bytes, so scripts see the body exactly as sent.
    request.set("body", lua.create_string(body)?)?;

    let header_table = lua.create_table()?;
    for (k, v) in headers {
        header_table.set(k.clone(), v.clone())?;
    }
    request.set("headers", header_table)?;
    lua.globals().set("request", request)?;
    Ok(())
}

/// Extract modified request data from Lua globals.
fn extract_request(
    lua: &Lua,
    method: &mut String,
    uri: &mut String,
    body: &mut Vec<u8>,
    headers: &mut HashMap<String, String>,
) -> mlua::Result<()> {
    let request: mlua::Table = lua.globals().get("request")?;

    if let Ok(new_method) = request.get("method") {
        *method = new_method;
    }
    if let Ok(new_uri) = request.get("uri") {
        *uri = new_uri;
    }
    if let Ok(new_body) = request.get::<mlua::LuaString>("body") {
        *body = new_body.as_bytes().to_vec();
    }
    *headers = extract_headers(&request)?;
    Ok(())
}

/// Reads the headers a script left behind, without those it removed.
fn extract_headers(message: &mlua::Table) -> mlua::Result<HashMap<String, String>> {
    let headers: mlua::Table = message.get("headers")?;
    Ok(headers.pairs().flatten().collect())
}

/// Scripts see one value per header, the last. One they left alone stands for all
/// the values it had, such as several `Set-Cookie`.
fn with_repeated_values(scripted: HashMap<String, String>, original: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in scripted {
        if original.get_all(&name).last() == Some(&value) {
            let values = original.get_all(&name).cloned();
            headers.extend(values.map(|value| (name.clone(), value)));
        } else {
            headers.append(name, value);
        }
    }
    headers
}

/// Inject response data into Lua globals.
fn inject_response(
    lua: &Lua,
    status: u16,
    body: &[u8],
    headers: &HashMap<String, String>,
) -> mlua::Result<()> {
    let response = lua.create_table()?;
    response.set("status", status)?;
    response.set("body", lua.create_string(body)?)?;

    let header_table = lua.create_table()?;
    for (k, v) in headers {
        header_table.set(k.clone(), v.clone())?;
    }
    response.set("headers", header_table)?;
    lua.globals().set("response", response)?;
    Ok(())
}

/// Extract modified response data from Lua globals.
fn extract_response(
    lua: &Lua,
    status: &mut u16,
    body: &mut Vec<u8>,
    headers: &mut HashMap<String, String>,
) -> mlua::Result<()> {
    let response: mlua::Table = lua.globals().get("response")?;
    if let Ok(new_status) = response.get::<u16>("status") {
        *status = new_status;
    }
    if let Ok(new_body) = response.get::<mlua::LuaString>("body") {
        *body = new_body.as_bytes().to_vec();
    }
    *headers = extract_headers(&response)?;
    Ok(())
}

struct RequestScriptOutcome {
    method: String,
    uri: String,
    body: Vec<u8>,
    headers: HashMap<String, String>,
    abort: Option<(u16, Vec<u8>)>,
}

/// Runs the enabled request scripts synchronously. Intended to be called from
/// `spawn_blocking` so the Lua VM never blocks a Tokio worker thread.
fn run_request_scripts(
    scripts: Vec<LuaScript>,
    limits: LuaLimits,
    mut method: String,
    mut uri: String,
    mut body: Vec<u8>,
    mut headers: HashMap<String, String>,
) -> RequestScriptOutcome {
    for script in scripts {
        let Some(lua) = prepare_script_vm(true, body.len(), limits.memory) else {
            continue;
        };
        if let Err(e) = inject_request(&lua, &method, &uri, &body, &headers) {
            tracing::warn!("Lua inject failed: {e}");
            continue;
        }
        if !execute_script(&lua, &script, limits.time) {
            continue;
        }
        if let Some((status, abort_body)) = check_abort(&lua) {
            return RequestScriptOutcome {
                method,
                uri,
                body,
                headers,
                abort: Some((status, abort_body)),
            };
        }
        if let Err(e) = extract_request(&lua, &mut method, &mut uri, &mut body, &mut headers) {
            tracing::warn!("Lua extract failed: {e}");
        }
    }
    RequestScriptOutcome {
        method,
        uri,
        body,
        headers,
        abort: None,
    }
}

struct ResponseScriptOutcome {
    status: u16,
    body: Vec<u8>,
    headers: HashMap<String, String>,
}

/// Runs the enabled response scripts synchronously inside `spawn_blocking`.
fn run_response_scripts(
    scripts: Vec<LuaScript>,
    limits: LuaLimits,
    mut status: u16,
    mut body: Vec<u8>,
    mut headers: HashMap<String, String>,
) -> ResponseScriptOutcome {
    for script in scripts {
        let Some(lua) = prepare_script_vm(false, body.len(), limits.memory) else {
            continue;
        };
        if let Err(e) = inject_response(&lua, status, &body, &headers) {
            tracing::warn!("Lua inject resp failed: {e}");
            continue;
        }
        if !execute_script(&lua, &script, limits.time) {
            continue;
        }
        if let Err(e) = extract_response(&lua, &mut status, &mut body, &mut headers) {
            tracing::warn!("Lua extract resp failed: {e}");
        }
    }
    ResponseScriptOutcome {
        status,
        body,
        headers,
    }
}

fn prepare_script_vm(allow_abort: bool, body_len: usize, memory: Option<usize>) -> Option<Lua> {
    let lua = make_sandbox()
        .map_err(|error| tracing::warn!("Lua sandbox init failed: {error}"))
        .ok()?;
    setup_log(&lua)
        .map_err(|error| tracing::warn!("Lua log setup failed: {error}"))
        .ok()?;
    if allow_abort {
        setup_abort(&lua)
            .map_err(|error| tracing::warn!("Lua abort setup failed: {error}"))
            .ok()?;
    }
    if let Some(memory) = memory {
        lua.set_memory_limit(memory.saturating_add(body_len.saturating_mul(4)))
            .map_err(|error| tracing::warn!("Lua memory limit failed: {error}"))
            .ok()?;
    }
    Some(lua)
}

fn execute_script(lua: &Lua, script: &LuaScript, limit: Option<Duration>) -> bool {
    exec_within(limit, lua, &script.code)
        .map_err(|error| tracing::warn!(script = %script.name, "Lua exec error: {error}"))
        .is_ok()
}

fn setup_log(lua: &Lua) -> mlua::Result<()> {
    let log_fn = lua.create_function(|_, msg: String| {
        tracing::info!(lua = true, "{}", msg);
        Ok(())
    })?;
    lua.globals().set("log", log_fn)?;
    Ok(())
}

fn setup_abort(lua: &Lua) -> mlua::Result<()> {
    let abort_fn = lua.create_function(|lua, (status, body): (u16, mlua::LuaString)| {
        // Signal abort by setting a special global
        lua.globals().set("__abort_status__", status)?;
        lua.globals().set("__abort_body__", body)?;
        Ok(())
    })?;
    lua.globals().set("abort", abort_fn)?;
    Ok(())
}

fn check_abort(lua: &Lua) -> Option<(u16, Vec<u8>)> {
    let status: Option<u16> = lua.globals().get("__abort_status__").ok();
    let body: Option<mlua::LuaString> = lua.globals().get("__abort_body__").ok();
    match (status, body) {
        (Some(s), Some(b)) => Some((s, b.as_bytes().to_vec())),
        _ => None,
    }
}

#[async_trait]
impl Middleware for LuaEngineMiddleware {
    fn name(&self) -> &str {
        "LuaEngineMiddleware"
    }

    fn body_hint(&self, head: &RequestContext) -> crate::core::forward::BodyHint {
        // Scripts have no location, so any enabled one may want the body.
        full_body_if(head, |_| match self.scripts.try_read() {
            Ok(scripts) => scripts.iter().any(|script| script.enabled),
            Err(_) => true,
        })
    }

    async fn wants_response_body(&self, _head: &ResponseContext) -> bool {
        // Scripts have no location, but one that never names the reply cannot
        // change it.
        let scripts = self.scripts.read().await;
        scripts
            .iter()
            .any(|script| script.enabled && script.code.contains("response"))
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        let scripts: Vec<LuaScript> = self
            .scripts
            .read()
            .await
            .iter()
            .filter(|s| s.enabled)
            .cloned()
            .collect();
        if scripts.is_empty() {
            return MiddlewareAction::Continue;
        }

        let limits = self.limits;
        let method = ctx.method.clone();
        let uri = ctx.uri.clone();
        let body = ctx.body.to_vec();
        let headers: HashMap<String, String> = ctx.headers.clone().into();

        let outcome = match tokio::task::spawn_blocking(move || {
            run_request_scripts(scripts, limits, method, uri, body, headers)
        })
        .await
        {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(error = %e, "Lua request task failed to join");
                return MiddlewareAction::Continue;
            }
        };

        if let Some((status, body)) = outcome.abort {
            let sc = axum::http::StatusCode::from_u16(status)
                .unwrap_or(axum::http::StatusCode::FORBIDDEN);
            let mut headers = crate::middleware::HeaderMap::new();
            headers.insert("content-type".to_string(), "text/plain".to_string());
            ctx.mock_response = Some(crate::middleware::InterceptedResponse {
                status: sc.as_u16(),
                headers,
                body: Bytes::from(body),
                tags: Vec::new(),
                served_mock: None,
            });
            return MiddlewareAction::StopAndReturn;
        }

        ctx.apply_edits(RequestContext {
            method: outcome.method,
            uri: outcome.uri,
            host: ctx.host.clone(),
            headers: with_repeated_values(outcome.headers, &ctx.headers),
            body: outcome.body.into(),
            ..Default::default()
        });
        MiddlewareAction::Continue
    }

    async fn on_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction {
        let scripts: Vec<LuaScript> = self
            .scripts
            .read()
            .await
            .iter()
            .filter(|s| s.enabled)
            .cloned()
            .collect();
        if scripts.is_empty() {
            return MiddlewareAction::Continue;
        }

        let limits = self.limits;
        let status = ctx.status;
        let body = ctx.body.to_vec();
        let headers: HashMap<String, String> = ctx.headers.clone().into();

        let outcome = match tokio::task::spawn_blocking(move || {
            run_response_scripts(scripts, limits, status, body, headers)
        })
        .await
        {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(error = %e, "Lua response task failed to join");
                return MiddlewareAction::Continue;
            }
        };

        ctx.status = outcome.status;
        let headers = with_repeated_values(outcome.headers, &ctx.headers);
        apply_message_edits(
            &mut ctx.headers,
            &mut ctx.body,
            headers,
            outcome.body.into(),
        );
        MiddlewareAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_req(method: &str, uri: &str, body: &str) -> RequestContext {
        RequestContext {
            method: method.to_string(),
            uri: uri.to_string(),
            headers: HeaderMap::new(),
            body: Bytes::from(body.to_string()),
            host: "example.com".to_string(),
            ..Default::default()
        }
    }

    fn middleware(scripts: SharedLuaScripts) -> LuaEngineMiddleware {
        LuaEngineMiddleware::new(scripts, LuaLimits::default())
    }

    const BINARY: &[u8] = &[0x89, b'P', b'N', b'G', 0xff, 0x00];

    #[test]
    fn scripts_cannot_exhaust_memory_or_hang_in_string_rep() {
        let run = |code: &str| {
            let limits = LuaLimits::default();
            let lua = prepare_script_vm(true, 0, limits.memory).unwrap();
            let started = Instant::now();
            let result = exec_within(limits.time, &lua, code);
            assert!(started.elapsed() < Duration::from_secs(5), "{code}");
            result
        };
        for code in [
            r#"assert(string.rep("", 1 << 60) == "")"#,
            r#"assert(string.rep("ab", 3, "-") == "ab-ab-ab")"#,
            r#"assert(string.rep("ab", -1) == "")"#,
            r#"assert(#string.rep("\255", 1048576) == 1048576)"#,
        ] {
            run(code).unwrap();
        }
        for code in [
            r#"string.rep("xxxx", 1 << 62)"#,
            r#"string.rep("x", 1048577)"#,
            r#"local s = string.rep("x", 1048576) while true do s = s .. s end"#,
        ] {
            run(code).unwrap_err();
        }
    }

    #[test]
    fn limits_can_be_changed_or_lifted() {
        let run = |limits: LuaLimits, code: &str| {
            let lua = prepare_script_vm(true, 0, limits.memory).unwrap();
            exec_within(limits.time, &lua, code)
        };
        let unlimited = LuaLimits {
            time: None,
            memory: None,
        };
        let small = LuaLimits {
            time: Some(Duration::from_millis(1)),
            memory: Some(1024 * 1024),
        };
        let hungry = r#"local s = string.rep("x", 1048576) for _ = 1, 7 do s = s .. s end"#;
        let slow = "for _ = 1, 3000000 do end";
        for code in [hungry, slow] {
            run(small, code).unwrap_err();
            run(unlimited, code).unwrap();
        }
    }

    #[tokio::test]
    async fn untouched_messages_pass_through_exactly() {
        let mw = middleware(Arc::new(RwLock::new(vec![make_script("local seen = 1")])));
        let mut req = make_req("POST", "/upload", "");
        req.body = Bytes::from_static(BINARY);
        mw.on_request(&mut req).await;
        assert_eq!(req.body, BINARY);

        let mut res = ResponseContext {
            body: Bytes::from_static(BINARY),
            ..Default::default()
        };
        res.headers.insert("content-length", "6");
        res.headers.append("set-cookie", "a=1");
        res.headers.append("set-cookie", "b=2");
        mw.on_response(&mut res).await;
        assert_eq!(res.body, BINARY);
        assert_eq!(res.headers.get("content-length").unwrap(), "6");
        assert_eq!(res.headers.get_all("set-cookie").count(), 2);
    }

    #[tokio::test]
    async fn a_new_body_corrects_the_length() {
        let mw = middleware(Arc::new(RwLock::new(vec![make_script(
            r#"response.body = "longer than before""#,
        )])));
        let mut res = ResponseContext {
            body: Bytes::from_static(b"short"),
            ..Default::default()
        };
        res.headers.insert("content-length", "5");
        mw.on_response(&mut res).await;
        assert_eq!(&res.body[..], b"longer than before");
        assert_eq!(res.headers.get("content-length").unwrap(), "18");
    }

    fn make_script(code: &str) -> LuaScript {
        LuaScript {
            id: "test".to_string(),
            name: "test".to_string(),
            code: code.to_string(),
            enabled: true,
        }
    }

    #[tokio::test]
    async fn script_can_add_header() {
        let script = make_script(r#"request.headers["x-test"] = "hello""#);
        let scripts = Arc::new(RwLock::new(vec![script]));
        let mw = middleware(scripts);
        let mut ctx = make_req("GET", "/api", "");
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::Continue);
        assert_eq!(ctx.headers.get("x-test").map(|s| s.as_str()), Some("hello"));
    }

    #[tokio::test]
    async fn script_can_modify_body() {
        let script = make_script(r#"request.body = "modified""#);
        let scripts = Arc::new(RwLock::new(vec![script]));
        let mw = middleware(scripts);
        let mut ctx = make_req("POST", "/api", "original");
        mw.on_request(&mut ctx).await;
        assert_eq!(ctx.body_text(), "modified");
    }

    #[tokio::test]
    async fn disabled_script_is_skipped() {
        let mut script = make_script(r#"request.headers["x-test"] = "hello""#);
        script.enabled = false;
        let scripts = Arc::new(RwLock::new(vec![script]));
        let mw = middleware(scripts);
        let mut ctx = make_req("GET", "/api", "");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.headers.contains_key("x-test"));
    }

    #[tokio::test]
    async fn sandbox_prevents_io_access() {
        let script = make_script(r#"io.open("/etc/passwd", "r")"#);
        let scripts = Arc::new(RwLock::new(vec![script]));
        let mw = middleware(scripts);
        let mut ctx = make_req("GET", "/api", "");
        // Must not panic — sandbox should log error and continue
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::Continue);
    }

    #[tokio::test]
    async fn abort_returns_stop_and_return() {
        let script = make_script(r#"abort(403, "forbidden")"#);
        let scripts = Arc::new(RwLock::new(vec![script]));
        let mw = middleware(scripts);
        let mut ctx = make_req("GET", "/api", "");
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::StopAndReturn);
        let mock = ctx.mock_response.as_ref().unwrap();
        assert_eq!(mock.status, 403);
        assert_eq!(&mock.body[..], b"forbidden");
    }

    #[tokio::test]
    async fn syntax_error_handled_gracefully() {
        let script = make_script("this is not valid lua!!!!");
        let scripts = Arc::new(RwLock::new(vec![script]));
        let mw = middleware(scripts);
        let mut ctx = make_req("GET", "/api", "");
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::Continue);
    }
}
