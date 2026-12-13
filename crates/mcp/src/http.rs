//! MCP's Streamable HTTP transport: JSON-RPC messages POSTed to `/mcp`,
//! each answered with one JSON response. The server never starts streams
//! of its own (a GET is refused, as the transport allows).
//!
//! It listens on 127.0.0.1, and, when asked, on this machine's tailnet
//! address too ([`Tailnet`]), where each request's sender is looked up and
//! turned away unless the app lets them in. With a token, every request on
//! either must carry it as `Authorization: Bearer TOKEN`.

use std::{
    collections::HashMap,
    io::Read as _,
    net::{IpAddr, SocketAddr, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
is also the resource tableminus://connection/{name}/schema. add_metric puts a query on one of the connection's \
metrics boards, as a table, a figure or a chart, for the user to watch; update_metric and remove_metric change \
or remove one by its id. To report a bug in TableMinus or ask for a feature, send_feedback drafts an issue \
for its developers, which the user reads and submits. The user sees each call in TableMinus. \
Statements that change data run only if the user allows it there; if one is declined, don't retry it.";

/// How long who is at a tailnet address is remembered: let in, and not.
const KNOWN_FOR: Duration = Duration::from_secs(60);
const REFUSED_FOR: Duration = Duration::from_secs(10);

/// The server, listening until it is dropped.
pub struct Server {
    http: Arc<tiny_http::Server>,
    port: u16,
    thread: Option<JoinHandle<()>>,
    /// The tailnet listener, when there is one.
    far: Option<(Arc<tiny_http::Server>, JoinHandle<()>)>,
    /// The name agents elsewhere reach it by.
    far_name: Option<String>,
}

/// Agents on the user's other machines, reached over Tailscale.
pub struct Tailnet {
    /// This machine's tailnet address, listened on beside 127.0.0.1.
    pub address: IpAddr,
    /// The names it goes by there (its MagicDNS name, its host name), for
    /// the `Host` check; its address goes too.
    pub names: Vec<String>,
    /// Whether whoever is at an address may connect: `Ok` with how they're
    /// shown after an agent's name ("on homebox"), or `Err` with why not.
    pub who: Box<dyn Fn(IpAddr) -> Result<String, String> + Send + Sync>,
}

/// Where an agent's session came from.
struct Session {
    /// The tailnet address of an agent on another machine.
    from: Option<IpAddr>,
    /// That machine, as shown.
    elsewhere: Option<String>,
}

pub(crate) struct State {
    pub(crate) host: Arc<dyn Host>,
    sessions: Mutex<HashMap<String, Session>>,
    next_call: AtomicU64,
    port: u16,
    /// Who was at each tailnet address, and when that was asked.
    seen: Mutex<HashMap<IpAddr, (Instant, Result<String, String>)>>,
    /// The token every request must carry, when there is one.
    token: Option<String>,
}

impl State {
    pub(crate) fn next_call(&self) -> u64 {
        self.next_call.fetch_add(1, Ordering::Relaxed)
    }

    /// The machine a session's agent is on, when it isn't this one.
    pub(crate) fn elsewhere(&self, session: &str) -> Option<String> {
        self.sessions.lock().unwrap().get(session).and_then(|s| s.elsewhere.clone())
    }

    /// Who is at `address`, asked at most once a minute.
    fn who(&self, tailnet: &Tailnet, address: IpAddr) -> Result<String, String> {
        if let Some((at, known)) = self.seen.lock().unwrap().get(&address)
            && at.elapsed() < if known.is_ok() { KNOWN_FOR } else { REFUSED_FOR }
        {
            return known.clone();
        }
        let known = (tailnet.who)(address);
        self.seen.lock().unwrap().insert(address, (Instant::now(), known.clone()));
        known
    }
}

/// The way a request came in.
enum Door<'a> {
    /// On 127.0.0.1, from this machine.
    Here,
    /// On the tailnet address, from the machine at `from`.
    Far { tailnet: &'a Tailnet, from: IpAddr },
}

impl Server {
    /// Listen on 127.0.0.1:`port` (0: any free port). Each request is
    /// answered on a thread of its own, so a slow query holds up no one.
    pub fn start(port: u16, host: Arc<dyn Host>) -> Result<Server> {
        Server::start_on(port, host, None, None)
    }

    /// [`start`](Self::start), and listen on `tailnet`'s address too, on
    /// the same port, for agents on the user's other machines. With a
    /// `token` (see [`new_token`]), a request without it is turned away
    /// (401), on either address.
    pub fn start_on(port: u16, host: Arc<dyn Host>, tailnet: Option<Tailnet>, token: Option<String>) -> Result<Server> {
        let http = bind("127.0.0.1".parse().expect("an address"), port)?;
        let port = http.server_addr().to_ip().map(|addr| addr.port()).unwrap_or(port);
        let far = match &tailnet {
            Some(tailnet) => Some(Arc::new(bind(tailnet.address, port)?)),
            None => None,
        };
        let http = Arc::new(http);
        let state = Arc::new(State {
            host,
            sessions: Mutex::default(),
            next_call: AtomicU64::new(1),
            port,
            seen: Mutex::default(),
            token: token.filter(|token| !token.is_empty()),
        });
        let far_name = tailnet.as_ref().map(|t| t.names.first().cloned().unwrap_or_else(|| t.address.to_string()));
        let far = match (far, tailnet) {
            (Some(listener), Some(tailnet)) => {
                let (state, tailnet) = (state.clone(), Arc::new(tailnet));
                let listening = listener.clone();
                let thread = thread::Builder::new().name("mcp-tailnet".into()).spawn(move || {
                    for request in listening.incoming_requests() {
                        let (state, tailnet) = (state.clone(), tailnet.clone());
                        thread::spawn(move || {
                            let Some(from) = request.remote_addr().map(|at| at.ip()) else {
                                return;
                            };
                            answer(&state, request, &Door::Far { tailnet: &tailnet, from });
                        });
                    }
                })?;
                Some((listener, thread))
            }
            _ => None,
        };
        let thread = thread::Builder::new().name("mcp".into()).spawn({
            let http = http.clone();
            move || {
                for request in http.incoming_requests() {
                    let state = state.clone();
                    thread::spawn(move || answer(&state, request, &Door::Here));
                }
                // Stopped: every agent is gone.
                let sessions: Vec<String> = state.sessions.lock().unwrap().drain().map(|(session, _)| session).collect();
                for session in sessions {
                    state.host.event(Event::Disconnected { session });
                }
            }
        })?;
        Ok(Server { http, port, thread: Some(thread), far, far_name })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The address agents connect to.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}{PATH}", self.port)
    }

    /// The address agents on the user's other machines connect to, when
    /// it listens on the tailnet.
    pub fn tailnet_url(&self) -> Option<String> {
        let name = self.far_name.as_ref()?;
        let name = if name.contains(':') { format!("[{name}]") } else { name.clone() };
        Some(format!("http://{name}:{}{PATH}", self.port))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // The tailnet's first: its sessions end with the server's.
        if let Some((far, thread)) = self.far.take() {
            far.unblock();
            thread.join().ok();
            // tiny_http lets go of its port by connecting to its own
            // address. With Tailscale turned off that address is gone,
            // and the connection waits out TCP's timeout, over a minute:
            // on a thread of its own, not on whoever stops the server (the
            // app's main thread). `bind` wakes what it leaves listening.
            // (Without a thread, it's dropped here, as before.)
            thread::Builder::new().name("mcp-tailnet-stop".into()).spawn(move || drop(far)).ok();
        }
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

fn answer(state: &State, mut request: tiny_http::Request, door: &Door) {
    let reply = reply_to(state, &mut request, door);
    let mut response = tiny_http::Response::from_string(reply.body).with_status_code(reply.status);
    for (name, value) in reply.headers {
        if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response.add_header(header);
        }
    }
    request.respond(response).ok();
}

fn reply_to(state: &State, request: &mut tiny_http::Request, door: &Door) -> Reply {
    let headers: Vec<(String, String)> =
        request.headers().iter().map(|h| (h.field.to_string(), h.value.to_string())).collect();
    let header = |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let (from, elsewhere) = match door {
        // A web page can reach a local port too; only local clients may.
        Door::Here => {
            if !local_host(header("host"), state.port) || header("origin").is_some_and(|origin| !local_origin(origin))
            {
                return Reply::text(403, "Forbidden: only clients on this machine may connect");
            }
            (None, None)
        }
        // Agents only: a page, even one served on the tailnet, never.
        Door::Far { tailnet, from } => {
            if !tailnet_host(header("host"), tailnet, state.port) || header("origin").is_some() {
                return Reply::text(403, "Forbidden: only agents may connect");
            }
            match state.who(tailnet, *from) {
                Ok(shown) => (Some(*from), Some(shown)),
                Err(why) => return Reply::text(403, &format!("Forbidden: {why}")),
            }
        }
    };
    // Whoever may connect, with a token only the agents given it may.
    if let Some(token) = &state.token
        && !header("authorization").and_then(bearer).is_some_and(|given| same(given, token))
    {
        return Reply::text(401, "Unauthorized: send TableMinus's token as Authorization: Bearer TOKEN")
            .header("WWW-Authenticate", "Bearer realm=\"TableMinus\"");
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
            let mut sessions = state.sessions.lock().unwrap();
            let ended = sessions.get(&session).is_some_and(|s| s.from == from) && sessions.remove(&session).is_some();
            drop(sessions);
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
        let (session, result) = initialize(state, message.get("params").unwrap_or(&Value::Null), from, elsewhere);
        return Reply::json(200, json!({ "jsonrpc": "2.0", "id": id, "result": result })).header("Mcp-Session-Id", session);
    }
    let Some(session) = session else {
        return Reply::error(400, -32600, "Missing Mcp-Session-Id header: initialize first");
    };
    // One machine's session is no other's.
    if !state.sessions.lock().unwrap().get(&session).is_some_and(|s| s.from == from) {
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

/// Start a session: agree on a version, note who the agent is and, for one
/// on another machine, where (`elsewhere`, "on homebox").
fn initialize(state: &State, params: &Value, from: Option<IpAddr>, elsewhere: Option<String>) -> (String, Value) {
    let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
    let protocol = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(PROTOCOL_VERSIONS[0]);
    let client = params.get("clientInfo").unwrap_or(&Value::Null);
    let text = |key: &str| client.get(key).and_then(Value::as_str).map(str::to_string);
    let session = session_id();
    let mut agent = Agent {
        session: session.clone(),
        name: text("name").filter(|n| !n.is_empty()).unwrap_or_else(|| "Unknown agent".into()),
        title: text("title"),
        version: text("version").unwrap_or_default(),
        protocol: protocol.to_string(),
    };
    // Shown wherever the app names it.
    if let Some(elsewhere) = &elsewhere {
        agent.title = Some(format!("{} {elsewhere}", agent.label()));
    }
    let kept = Session { from, elsewhere };
    state.sessions.lock().unwrap().insert(session.clone(), kept);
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
fn bind(address: IpAddr, port: u16) -> Result<tiny_http::Server> {
    let mut tries = 0;
    loop {
        match tiny_http::Server::http((address, port)) {
            Ok(server) => return Ok(server),
            Err(err) => {
                let in_use = err.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse);
                if !in_use || tries == 20 {
                    return Err(anyhow!("can't listen on {address} port {port}: {err}"));
                }
                // A server stopped while its address was gone (Tailscale
                // off) still listens there, its accept thread waiting for
                // one more connection before it lets go: this is it.
                if tries == 0 && port != 0 {
                    TcpStream::connect_timeout(&SocketAddr::new(address, port), Duration::from_millis(200)).ok();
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

/// A token for [`Server::start_on`]: `tm_` and 256 random bits as hex.
/// `None` when the system has no randomness to give.
pub fn new_token() -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    Some(format!("tm_{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

/// The credentials of an `Authorization: Bearer …` header.
fn bearer(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.trim().split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Whether two tokens are the same, taking as long whichever byte differs.
fn same(given: &str, token: &str) -> bool {
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0, |differ, (a, b)| differ | (a ^ b)) == 0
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

/// The `Host` header names this machine's tailnet address or one of its
/// names there, and this port: a page can't rebind a name of its own to
/// the address.
fn tailnet_host(host: Option<&str>, tailnet: &Tailnet, port: u16) -> bool {
    let Some(host) = host else {
        return true;
    };
    let (name, at) = split_port(host.trim());
    let name = name.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    let known = name.parse::<IpAddr>().is_ok_and(|address| address == tailnet.address)
        || tailnet.names.iter().any(|n| n.eq_ignore_ascii_case(&name));
    known && at.is_none_or(|at| at == port.to_string())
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

    #[test]
    fn a_token_is_read_from_a_bearer_header() {
        assert_eq!(bearer("Bearer tm_abc"), Some("tm_abc"));
        assert_eq!(bearer("bearer  tm_abc "), Some("tm_abc"));
        assert_eq!(bearer("Basic dXNlcjpwdw=="), None);
        assert_eq!(bearer("tm_abc"), None);
        assert!(same("tm_abc", "tm_abc"));
        assert!(!same("tm_abd", "tm_abc"));
        assert!(!same("tm_ab", "tm_abc"));
        let token = new_token().unwrap();
        assert!(token.starts_with("tm_") && token.len() == 67);
        assert_ne!(new_token().unwrap(), token);
    }

    #[test]
    fn on_the_tailnet_only_its_names_are_let_in() {
        let tailnet = Tailnet {
            address: "100.101.102.103".parse().unwrap(),
            names: vec!["mymac.tail1234.ts.net".into(), "mymac".into()],
            who: Box::new(|_| Ok(String::new())),
        };
        assert!(tailnet_host(Some("100.101.102.103:7420"), &tailnet, 7420));
        assert!(tailnet_host(Some("MyMac.tail1234.ts.net.:7420"), &tailnet, 7420));
        assert!(tailnet_host(Some("mymac"), &tailnet, 7420));
        assert!(!tailnet_host(Some("mymac:80"), &tailnet, 7420));
        assert!(!tailnet_host(Some("evil.example:7420"), &tailnet, 7420));
        assert!(!tailnet_host(Some("127.0.0.1:7420"), &tailnet, 7420));
    }
}
