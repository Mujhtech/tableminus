//! MCP's Streamable HTTP transport: JSON-RPC messages POSTed to `/mcp`,
//! each answered with one JSON response. The server never starts streams
//! of its own (a GET is refused, as the transport allows).

use std::{
    collections::HashMap,
    io::Read as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::{Agent, Event, Host, PROTOCOL_VERSIONS, prompts, resources, tools};

/// The endpoint agents are given.
const PATH: &str = "/mcp";
/// Requests are SQL and small JSON; anything this big is a mistake.
const BODY_LIMIT: usize = 8 << 20;
/// The names this machine goes by, for the `Host` and `Origin` checks.
const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

const INSTRUCTIONS: &str = "TableMinus is a database client; these tools reach the databases saved in it. \
Call list_connections first, then list_tables and describe_table to learn a schema, then run_query to run \
SQL in that connection's dialect (add a LIMIT to big reads). A connection's whole schema, a line per table, \
is also the resource tableminus://connection/{name}/schema. The user sees each call in TableMinus. \
Statements that change data run only if the user allows it there; if one is declined, don't retry it.";

/// The server, listening until it is dropped.
pub struct Server {
    http: Arc<tiny_http::Server>,
    port: u16,
    thread: Option<JoinHandle<()>>,
}

pub(crate) struct State {
    pub(crate) host: Arc<dyn Host>,
    sessions: Mutex<HashMap<String, Agent>>,
    next_call: AtomicU64,
    port: u16,
}

impl State {
    pub(crate) fn next_call(&self) -> u64 {
        self.next_call.fetch_add(1, Ordering::Relaxed)
    }
}

impl Server {
    /// Listen on 127.0.0.1:`port` (0: any free port). Each request is
    /// answered on a thread of its own, so a slow query holds up no one.
    pub fn start(port: u16, host: Arc<dyn Host>) -> Result<Server> {
        let http = bind(port)?;
        let port = http.server_addr().to_ip().map(|addr| addr.port()).unwrap_or(port);
        let http = Arc::new(http);
        let state = Arc::new(State { host, sessions: Mutex::default(), next_call: AtomicU64::new(1), port });
        let thread = thread::Builder::new().name("mcp".into()).spawn({
            let http = http.clone();
            move || {
                for request in http.incoming_requests() {
                    let state = state.clone();
                    thread::spawn(move || answer(&state, request));
                }
                // Stopped: every agent is gone.
                let sessions: Vec<String> = state.sessions.lock().unwrap().drain().map(|(session, _)| session).collect();
                for session in sessions {
                    state.host.event(Event::Disconnected { session });
                }
            }
        })?;
        Ok(Server { http, port, thread: Some(thread) })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The address agents connect to.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}{PATH}", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.http.unblock();
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

struct Reply {
    status: u16,
    body: String,
    headers: Vec<(&'static str, String)>,
}

impl Reply {
    fn text(status: u16, text: &str) -> Reply {
        Reply { status, body: text.into(), headers: vec![] }
    }

    fn json(status: u16, body: Value) -> Reply {
        Reply { status, body: body.to_string(), headers: vec![("Content-Type", "application/json".into())] }
    }

    fn error(status: u16, code: i64, message: &str) -> Reply {
        Reply::json(status, json!({ "jsonrpc": "2.0", "id": null, "error": { "code": code, "message": message } }))
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Reply {
        self.headers.push((name, value.into()));
        self
    }
}

fn answer(state: &State, mut request: tiny_http::Request) {
    let reply = reply_to(state, &mut request);
    let mut response = tiny_http::Response::from_string(reply.body).with_status_code(reply.status);
    for (name, value) in reply.headers {
        if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response.add_header(header);
        }
    }
    request.respond(response).ok();
}

fn reply_to(state: &State, request: &mut tiny_http::Request) -> Reply {
    let headers: Vec<(String, String)> =
        request.headers().iter().map(|h| (h.field.to_string(), h.value.to_string())).collect();
    let header = |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    // A web page can reach a local port too; only local clients may.
    if !local_host(header("host"), state.port) || header("origin").is_some_and(|origin| !local_origin(origin)) {
        return Reply::text(403, "Forbidden: only clients on this machine may connect");
    }
    let path = request.url().split('?').next().unwrap_or_default();
    if path.trim_end_matches('/') != PATH {
        return Reply::text(404, "Not found: the MCP endpoint is /mcp");
    }
    let session = header("mcp-session-id").map(str::to_string);
    match request.method().as_str() {
        "POST" => {}
        "DELETE" => {
            let Some(session) = session else {
                return Reply::text(400, "Missing Mcp-Session-Id");
            };
            let ended = state.sessions.lock().unwrap().remove(&session).is_some();
            if !ended {
                return Reply::text(404, "No such session");
            }
            state.host.event(Event::Disconnected { session });
            return Reply::text(200, "");
        }
        _ => return Reply::text(405, "Method not allowed").header("Allow", "POST, DELETE"),
    }
    if !header("content-type").is_some_and(|t| t.trim().to_ascii_lowercase().starts_with("application/json")) {
        return Reply::text(415, "Send JSON-RPC as application/json");
    }
    if request.body_length().is_some_and(|length| length > BODY_LIMIT) {
        return Reply::text(413, "Request too large");
    }
    let mut body = String::new();
    if request.as_reader().take(BODY_LIMIT as u64 + 1).read_to_string(&mut body).is_err() || body.len() > BODY_LIMIT {
        return Reply::error(400, -32700, "Parse error: the body isn't UTF-8, or is too large");
    }
    let message: Value = match serde_json::from_str(&body) {
        Ok(message) => message,
        Err(err) => return Reply::error(400, -32700, &format!("Parse error: {err}")),
    };
    if let Some(version) = header("mcp-protocol-version")
        && !PROTOCOL_VERSIONS.contains(&version)
    {
        return Reply::error(400, -32600, &format!("Unsupported MCP-Protocol-Version: {version}"));
    }
    if message.get("method").and_then(Value::as_str) == Some("initialize") {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let (session, result) = initialize(state, message.get("params").unwrap_or(&Value::Null));
        return Reply::json(200, json!({ "jsonrpc": "2.0", "id": id, "result": result })).header("Mcp-Session-Id", session);
    }
    let Some(session) = session else {
        return Reply::error(400, -32600, "Missing Mcp-Session-Id header: initialize first");
    };
    if !state.sessions.lock().unwrap().contains_key(&session) {
        // The client starts a new session on a 404 (after a restart, say).
        return Reply::error(404, -32001, "Session not found: initialize again");
    }
    // Clients of the 2025-03-26 protocol may send several at once.
    let (messages, batch) = match message {
        Value::Array(messages) => (messages, true),
        message => (vec![message], false),
    };
    let mut responses: Vec<Value> = messages.iter().filter_map(|message| handle(state, &session, message)).collect();
    match responses.len() {
        0 => Reply::text(202, ""),
        1 if !batch => Reply::json(200, responses.remove(0)),
        _ => Reply::json(200, Value::Array(responses)),
    }
}

/// Answer one message; notifications and the client's responses get none.
fn handle(state: &State, session: &str, message: &Value) -> Option<Value> {
    let method = message.get("method").and_then(Value::as_str)?;
    let id = message.get("id").cloned()?;
    let params = message.get("params").unwrap_or(&Value::Null);
    let result = match method {
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools::list() })),
        "tools/call" => tools::call(state, session, params),
        "resources/list" => Ok(resources::list(state)),
        "resources/templates/list" => Ok(resources::templates()),
        "resources/read" => resources::read(state, session, params),
        "prompts/list" => Ok(prompts::list()),
        "prompts/get" => prompts::get(state, params),
        "completion/complete" => Ok(prompts::complete(state, params)),
        "initialize" => Err((-32600, "Already initialized".to_string())),
        _ => Err((-32601, format!("Method not found: {method}"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    })
}

/// Start a session: agree on a version, note who the agent is.
fn initialize(state: &State, params: &Value) -> (String, Value) {
    let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
    let protocol = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(PROTOCOL_VERSIONS[0]);
    let client = params.get("clientInfo").unwrap_or(&Value::Null);
    let text = |key: &str| client.get(key).and_then(Value::as_str).map(str::to_string);
    let session = session_id();
    let agent = Agent {
        session: session.clone(),
        name: text("name").filter(|n| !n.is_empty()).unwrap_or_else(|| "Unknown agent".into()),
        title: text("title"),
        version: text("version").unwrap_or_default(),
        protocol: protocol.to_string(),
    };
    state.sessions.lock().unwrap().insert(session.clone(), agent.clone());
    state.host.event(Event::Connected(agent));
    let result = json!({
        "protocolVersion": protocol,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
            "prompts": { "listChanged": false },
            "completions": {},
        },
        "serverInfo": { "name": "tableminus", "title": "TableMinus", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    });
    (session, result)
}

/// A server just stopped lets go of its port a moment later, from its
/// accept thread; so a port in use is tried again for a little while.
fn bind(port: u16) -> Result<tiny_http::Server> {
    let mut tries = 0;
    loop {
        match tiny_http::Server::http(("127.0.0.1", port)) {
            Ok(server) => return Ok(server),
            Err(err) => {
                let in_use = err.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse);
                if !in_use || tries == 20 {
                    return Err(anyhow!("can't listen on port {port}: {err}"));
                }
                tries += 1;
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

/// 128 random bits, as hex.
fn session_id() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        bytes = nanos.to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Split `name:port`, minding `[::1]:port`.
fn split_port(authority: &str) -> (&str, Option<&str>) {
    if authority.starts_with('[') {
        if let Some(end) = authority.find(']') {
            return (&authority[..=end], authority[end + 1..].strip_prefix(':'));
        }
    }
    match authority.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (authority, None),
    }
}

/// The `Host` header names this machine and this port. (A client without
/// one speaks HTTP/1.0 and isn't a browser.)
fn local_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return true;
    };
    let (name, at) = split_port(host.trim());
    LOOPBACK.contains(&name.to_ascii_lowercase().as_str()) && at.is_none_or(|at| at == port.to_string())
}

/// An `Origin` of a page served from this machine.
fn local_origin(origin: &str) -> bool {
    let Some((_, rest)) = origin.trim().split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    LOOPBACK.contains(&split_port(authority).0.to_ascii_lowercase().as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machine_is_let_in() {
        assert!(local_host(Some("127.0.0.1:7420"), 7420));
        assert!(local_host(Some("localhost:7420"), 7420));
        assert!(local_host(Some("[::1]:7420"), 7420));
        assert!(local_host(None, 7420));
        assert!(!local_host(Some("127.0.0.1:80"), 7420));
        assert!(!local_host(Some("evil.example:7420"), 7420));
        assert!(!local_host(Some("localhost:abc"), 7420));
        assert!(local_origin("http://localhost:3000"));
        assert!(local_origin("https://127.0.0.1"));
        assert!(!local_origin("null"));
        assert!(!local_origin("https://evil.example"));
        assert!(!local_origin("http://localhost.evil.example"));
    }
}
