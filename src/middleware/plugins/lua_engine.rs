use async_trait::async_trait;
use axum::http::StatusCode;
use bytes::Bytes;
use mlua::{Lua, VmState};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::core::forward::BodyHint;
use crate::middleware::{
    HeaderMap, Middleware, MiddlewareAction, RequestContext, ResponseContext, apply_message_edits,
};
use crate::session::{FlowRuleKind, FlowShortCircuitReason, RequestFlowEvent};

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

/// How many lines of output are kept for each script.
const KEPT_LINES: usize = 200;

/// Longer lines are cut.
const LONGEST_LINE: usize = 2_000;

#[derive(Debug, Clone, Serialize)]
pub struct OutputLine {
    pub at: chrono::DateTime<chrono::Utc>,
    pub is_error: bool,
    pub text: String,
}

/// What each script printed lately and why it failed, oldest first.
#[derive(Debug, Clone, Default)]
pub struct ScriptOutput(Arc<Mutex<HashMap<String, VecDeque<OutputLine>>>>);

impl ScriptOutput {
    pub fn of(&self, script_id: &str) -> Vec<OutputLine> {
        let lines = self.lines();
        lines
            .get(script_id)
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }

    pub fn clear(&self, script_id: &str) {
        self.lines().remove(script_id);
    }

    fn add(&self, script_id: &str, is_error: bool, text: &str) {
        let mut lines = self.lines();
        let lines = lines.entry(script_id.to_string()).or_default();
        if lines.len() == KEPT_LINES {
            lines.pop_front();
        }
        lines.push_back(OutputLine {
            at: chrono::Utc::now(),
            is_error,
            text: text.chars().take(LONGEST_LINE).collect(),
        });
    }

    fn lines(&self) -> MutexGuard<'_, HashMap<String, VecDeque<OutputLine>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct LuaEngineMiddleware {
    pub scripts: SharedLuaScripts,
    runner: Runner,
}

impl LuaEngineMiddleware {
    pub fn new(scripts: SharedLuaScripts, output: ScriptOutput, limits: LuaLimits) -> Self {
        Self {
            scripts,
            runner: Runner { output, limits },
        }
    }
}

/// Why a script cannot run, with the line number.
pub fn check_syntax(code: &str) -> Result<(), String> {
    let lua = Lua::new();
    let compiled = lua.load(code).set_name(CHUNK_NAME).into_function();
    compiled.map(|_| ()).map_err(|error| in_words(&error))
}

/// Lua starts its messages with this name and the line number. The `=` keeps Lua
/// from adding anything to it.
const CHUNK_NAME: &str = "=line";

fn in_words(error: &mlua::Error) -> String {
    let text = error.to_string();
    let text = text.lines().next().unwrap_or_default();
    let text = ["runtime error: ", "syntax error: "]
        .iter()
        .find_map(|kind| text.strip_prefix(kind))
        .unwrap_or(text);
    text.replacen("line:", "line ", 1)
}

/// Which half of an exchange scripts are running for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Half {
    Request,
    Response,
}

impl Half {
    /// Scripts run for both halves, and many deal with only one of them. Those
    /// that do not check first fail at the other one, which is no mistake.
    fn explains(self, error: &str) -> bool {
        let missing = match self {
            Self::Request => "(global 'response')",
            Self::Response => "(global 'request')",
        };
        error.contains(missing)
    }
}

/// Why a script did not finish.
struct Failure {
    script_id: String,
    script_name: String,
    reason: String,
}

impl From<Failure> for RequestFlowEvent {
    fn from(failure: Failure) -> Self {
        Self::RuleApplied {
            rule_kind: FlowRuleKind::Lua,
            rule_id: failure.script_id,
            rule_name: failure.script_name,
            summary: format!("script failed: {}", failure.reason),
        }
    }
}

/// Runs scripts synchronously, so call it from `spawn_blocking`: the Lua VM must
/// never block a Tokio worker thread.
#[derive(Clone)]
struct Runner {
    output: ScriptOutput,
    limits: LuaLimits,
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
        return lua.load(code).set_name(CHUNK_NAME).exec();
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
    let res = lua.load(code).set_name(CHUNK_NAME).exec();
    lua.remove_hook();
    res
}

/// Inject request data into Lua globals.
fn inject_request(
    lua: &Lua,
    method: &str,
    uri: &str,
    body: Option<&[u8]>,
    headers: &HashMap<String, String>,
) -> mlua::Result<()> {
    let request = lua.create_table()?;
    request.set("method", method)?;
    request.set("uri", uri)?;
    // Lua strings hold any bytes, so scripts see the body exactly as sent. One that
    // passes unseen is `nil`, so that adding to it fails instead of replacing it.
    let body = body.map(|body| lua.create_string(body)).transpose()?;
    request.set("body", body)?;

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
    body: &mut Option<Vec<u8>>,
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
        *body = Some(new_body.as_bytes().to_vec());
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
    body: Option<&[u8]>,
    headers: &HashMap<String, String>,
) -> mlua::Result<()> {
    let response = lua.create_table()?;
    response.set("status", status)?;
    let body = body.map(|body| lua.create_string(body)).transpose()?;
    response.set("body", body)?;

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
    body: &mut Option<Vec<u8>>,
    headers: &mut HashMap<String, String>,
) -> mlua::Result<()> {
    let response: mlua::Table = lua.globals().get("response")?;
    if let Ok(new_status) = response.get::<u16>("status") {
        *status = new_status;
    }
    if let Ok(new_body) = response.get::<mlua::LuaString>("body") {
        *body = Some(new_body.as_bytes().to_vec());
    }
    *headers = extract_headers(&response)?;
    Ok(())
}

#[derive(Clone)]
struct RequestScriptOutcome {
    method: String,
    uri: String,
    body: Option<Vec<u8>>,
    headers: HashMap<String, String>,
    abort: Option<(u16, Vec<u8>)>,
    flow: Vec<RequestFlowEvent>,
}

impl Runner {
    fn run_request_scripts(
        &self,
        scripts: Vec<LuaScript>,
        method: String,
        uri: String,
        body: Option<Vec<u8>>,
        headers: HashMap<String, String>,
    ) -> RequestScriptOutcome {
        let mut outcome = RequestScriptOutcome {
            method,
            uri,
            body,
            headers,
            abort: None,
            flow: Vec::new(),
        };
        for script in scripts {
            let size = outcome.body.as_ref().map_or(0, Vec::len);
            let before = outcome.clone();
            let run = self.run(&script, Half::Request, size, |lua| {
                let RequestScriptOutcome {
                    method,
                    uri,
                    body,
                    headers,
                    abort,
                    ..
                } = &mut outcome;
                inject_request(lua, method, uri, body.as_deref(), headers)?;
                exec_within(self.limits.time, lua, &script.code)?;
                *abort = check_abort(lua);
                if abort.is_none() {
                    extract_request(lua, method, uri, body, headers)?;
                }
                Ok(())
            });
            outcome.flow.extend(run.err().map(Into::into));
            if let Some((status, _)) = outcome.abort {
                outcome.flow.push(RequestFlowEvent::ShortCircuited {
                    reason: FlowShortCircuitReason::LuaAbort,
                    status,
                    rule_id: Some(script.id),
                    rule_name: Some(script.name),
                });
                break;
            }
            let changes = changed([
                ("method", before.method != outcome.method),
                ("URL", before.uri != outcome.uri),
                ("headers", before.headers != outcome.headers),
                ("body", before.body != outcome.body),
            ]);
            outcome
                .flow
                .extend(changes.map(|summary| RequestFlowEvent::RuleApplied {
                    rule_kind: FlowRuleKind::Lua,
                    rule_id: script.id,
                    rule_name: script.name,
                    summary,
                }));
        }
        outcome
    }

    fn run_response_scripts(
        &self,
        scripts: Vec<LuaScript>,
        status: u16,
        body: Option<Vec<u8>>,
        headers: HashMap<String, String>,
    ) -> ResponseScriptOutcome {
        let mut outcome = ResponseScriptOutcome {
            status,
            body,
            headers,
            flow: Vec::new(),
        };
        for script in scripts {
            let size = outcome.body.as_ref().map_or(0, Vec::len);
            let before = outcome.clone();
            let run = self.run(&script, Half::Response, size, |lua| {
                let ResponseScriptOutcome {
                    status,
                    body,
                    headers,
                    ..
                } = &mut outcome;
                inject_response(lua, *status, body.as_deref(), headers)?;
                exec_within(self.limits.time, lua, &script.code)?;
                extract_response(lua, status, body, headers)
            });
            outcome.flow.extend(run.err().map(Into::into));
            let changes = changed([
                ("status", before.status != outcome.status),
                ("headers", before.headers != outcome.headers),
                ("body", before.body != outcome.body),
            ]);
            outcome
                .flow
                .extend(changes.map(|summary| RequestFlowEvent::ResponseModified {
                    rule_kind: FlowRuleKind::Lua,
                    rule_id: script.id,
                    rule_name: script.name,
                    summary,
                }));
        }
        outcome
    }

    /// Runs `script` in a new sandbox, and shows why it failed if it did.
    fn run(
        &self,
        script: &LuaScript,
        half: Half,
        body_len: usize,
        run: impl FnOnce(&Lua) -> mlua::Result<()>,
    ) -> Result<(), Failure> {
        let lua = self.prepare(&script.id, half, body_len);
        let Err(error) = lua.and_then(|lua| run(&lua)) else {
            return Ok(());
        };
        let reason = in_words(&error);
        if half.explains(&reason) {
            return Ok(());
        }
        tracing::warn!(script = %script.name, "Lua script failed: {reason}");
        self.output.add(&script.id, true, &reason);
        Err(Failure {
            script_id: script.id.clone(),
            script_name: script.name.clone(),
            reason,
        })
    }

    fn prepare(&self, script_id: &str, half: Half, body_len: usize) -> mlua::Result<Lua> {
        let lua = make_sandbox()?;
        setup_log(&lua, script_id, &self.output)?;
        if half == Half::Request {
            setup_abort(&lua)?;
        }
        if let Some(memory) = self.limits.memory {
            lua.set_memory_limit(memory.saturating_add(body_len.saturating_mul(4)))?;
        }
        Ok(lua)
    }
}

/// Says which parts of a message a script changed, if any.
fn changed<const N: usize>(parts: [(&str, bool); N]) -> Option<String> {
    let changed: Vec<_> = (parts.into_iter())
        .filter_map(|(part, changed)| changed.then_some(part))
        .collect();
    (!changed.is_empty()).then(|| changed.join(", "))
}

#[derive(Clone)]
struct ResponseScriptOutcome {
    status: u16,
    body: Option<Vec<u8>>,
    headers: HashMap<String, String>,
    flow: Vec<RequestFlowEvent>,
}

/// `log` and `print` take any values, as `print` does in Lua.
fn setup_log(lua: &Lua, script_id: &str, output: &ScriptOutput) -> mlua::Result<()> {
    let (script_id, output) = (script_id.to_string(), output.clone());
    let log = lua.create_function(move |_, values: mlua::MultiValue| {
        let values: mlua::Result<Vec<_>> = values.iter().map(mlua::Value::to_string).collect();
        let line = values?.join("\t");
        tracing::info!(lua = true, "{line}");
        output.add(&script_id, false, &line);
        Ok(())
    })?;
    lua.globals().set("print", &log)?;
    lua.globals().set("log", log)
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
        (Some(status), Some(body)) => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
            Some((status.as_u16(), body.as_bytes().to_vec()))
        }
        _ => None,
    }
}

#[async_trait]
impl Middleware for LuaEngineMiddleware {
    fn name(&self) -> &str {
        "LuaEngineMiddleware"
    }

    fn body_hint(&self, _head: &RequestContext) -> BodyHint {
        // Scripts have no location, so any enabled one may want the body.
        match self.scripts.try_read() {
            Ok(scripts) if !scripts.iter().any(|script| script.enabled) => BodyHint::PASSING,
            _ => BodyHint::FullBody,
        }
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

        let runner = self.runner.clone();
        let method = ctx.method.clone();
        let uri = ctx.uri.clone();
        let body = ctx.shows_body().then(|| ctx.body.to_vec());
        let headers: HashMap<String, String> = ctx.headers.clone().into();

        let outcome = match tokio::task::spawn_blocking(move || {
            runner.run_request_scripts(scripts, method, uri, body, headers)
        })
        .await
        {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(error = %e, "Lua request task failed to join");
                return MiddlewareAction::Continue;
            }
        };

        for event in outcome.flow {
            ctx.push_flow(event);
        }
        if let Some((status, body)) = outcome.abort {
            let mut headers = crate::middleware::HeaderMap::new();
            headers.insert("content-type".to_string(), "text/plain".to_string());
            ctx.mock_response = Some(crate::middleware::InterceptedResponse {
                status,
                headers,
                body: Bytes::from(body),
                ..Default::default()
            });
            return MiddlewareAction::StopAndReturn;
        }

        ctx.body_passes &= outcome.body.is_none();
        ctx.apply_edits(RequestContext {
            method: outcome.method,
            uri: outcome.uri,
            host: ctx.host.clone(),
            headers: with_repeated_values(outcome.headers, &ctx.headers),
            body: outcome.body.map_or_else(Bytes::new, Bytes::from),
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

        let runner = self.runner.clone();
        let status = ctx.status;
        let body = ctx.shows_body().then(|| ctx.body.to_vec());
        let headers: HashMap<String, String> = ctx.headers.clone().into();

        let outcome = match tokio::task::spawn_blocking(move || {
            runner.run_response_scripts(scripts, status, body, headers)
        })
        .await
        {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(error = %e, "Lua response task failed to join");
                return MiddlewareAction::Continue;
            }
        };

        for event in outcome.flow {
            ctx.push_flow(event);
        }
        ctx.status = outcome.status;
        ctx.response_body_observer_pending &= outcome.body.is_none();
        let headers = with_repeated_values(outcome.headers, &ctx.headers);
        let body = outcome.body.map_or_else(Bytes::new, Bytes::from);
        apply_message_edits(&mut ctx.headers, &mut ctx.body, headers, body);
        MiddlewareAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        LuaEngineMiddleware::new(scripts, ScriptOutput::default(), LuaLimits::default())
    }

    fn runner(limits: LuaLimits) -> Runner {
        let output = ScriptOutput::default();
        Runner { output, limits }
    }

    #[tokio::test]
    async fn output_and_errors_are_shown() {
        let script = |id: &str, code: &str| LuaScript {
            id: id.into(),
            name: id.into(),
            code: code.into(),
            enabled: true,
        };
        let scripts = Arc::new(RwLock::new(vec![
            script("prints", "print('saw', request.method, nil)"),
            script("broken", "local x = 1\nx.y.z = 2"),
            script("replies", "response.status = 418"),
        ]));
        let output = ScriptOutput::default();
        let lua = LuaEngineMiddleware::new(scripts, output.clone(), LuaLimits::default());
        let mut request = make_req("GET", "/", "");
        lua.on_request(&mut request).await;

        let said = |id: &str| -> Vec<_> {
            let lines = output.of(id).into_iter();
            lines.map(|line| (line.is_error, line.text)).collect()
        };
        assert_eq!(said("prints"), [(false, "saw\tGET\tnil".to_string())]);
        let [(true, reason)] = &said("broken")[..] else {
            panic!("{:?}", said("broken"));
        };
        assert!(reason.starts_with("line 2: "), "{reason}");
        // It is only about replies, so failing at the request is no mistake.
        assert_eq!(said("replies"), []);
        assert_eq!(request.flow.len(), 1, "{:?}", request.flow);

        for _ in 0..2 * KEPT_LINES {
            lua.on_request(&mut request).await;
        }
        assert_eq!(output.of("prints").len(), KEPT_LINES);
    }

    /// Without this, nobody could tell that a script made the change.
    #[tokio::test]
    async fn the_flow_says_what_scripts_did() {
        let flow_of = |code: &'static str| async move {
            let script = LuaScript {
                id: "s".into(),
                name: "script".into(),
                code: code.into(),
                enabled: true,
            };
            let lua = middleware(Arc::new(RwLock::new(vec![script])));
            let mut request = make_req("GET", "/", "");
            lua.on_request(&mut request).await;
            let mut response = ResponseContext {
                status: 200,
                ..Default::default()
            };
            lua.on_response(&mut response).await;
            [request.flow, response.flow].map(|flow| serde_json::to_value(flow).unwrap())
        };
        let [request, response] = flow_of("local seen = request").await;
        assert_eq!([&request, &response], [&json!([]), &json!([])]);

        let code = "if request then request.method = 'PUT'; request.body = 'new' end";
        let [request, _] = flow_of(code).await;
        assert_eq!(request[0]["type"], "rule_applied");
        assert_eq!(request[0]["summary"], "method, body");

        let [_, response] = flow_of("if response then response.status = 418 end").await;
        assert_eq!(response[0]["type"], "response_modified");
        assert_eq!(response[0]["summary"], "status");

        let [request, _] = flow_of("if request then abort(451, 'no') end").await;
        assert_eq!(request[0]["type"], "short_circuited");
        assert_eq!(request[0]["reason"], "lua_abort");
        assert_eq!(request[0]["status"], 451);

        // No client could be told this, so it gets a 403.
        let [request, _] = flow_of("if request then abort(0, 'no') end").await;
        assert_eq!(request[0]["status"], 403);
    }

    const BINARY: &[u8] = &[0x89, b'P', b'N', b'G', 0xff, 0x00];

    #[test]
    fn scripts_cannot_exhaust_memory_or_hang_in_string_rep() {
        let run = |code: &str| {
            let limits = LuaLimits::default();
            let lua = runner(limits).prepare("s", Half::Request, 0).unwrap();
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
            let lua = runner(limits).prepare("s", Half::Request, 0).unwrap();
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
