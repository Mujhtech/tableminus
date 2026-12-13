//! The server over real HTTP, with a SQLite database behind it.

use std::{
    io::{Read as _, Write as _},
    net::{IpAddr, Ipv6Addr, TcpStream},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use serde_json::{Value, json};
use tm_core::{ConnectionConfig, Database, Driver, disposable};
use tm_mcp::{
    Board, Call, DatabaseRequest, Event, Feedback, FeedbackKind, Host, Metric, MetricChange, Placed, Server, Tailnet,
};

struct TestHost {
    db: Arc<dyn Database>,
    allow: bool,
    asked: Mutex<Vec<Call>>,
    events: Mutex<Vec<Event>>,
    /// Disposable databases asked for, made and removed.
    requests: Mutex<Vec<DatabaseRequest>>,
    made: Mutex<Vec<ConnectionConfig>>,
    dropped: Mutex<Vec<u64>>,
    /// Shop's metrics boards.
    boards: Mutex<Vec<Board>>,
    /// Issues drafted for TableMinus's developers.
    feedback: Mutex<Vec<Feedback>>,
}

impl Host for TestHost {
    fn connections(&self) -> Vec<ConnectionConfig> {
        let sqlite = ConnectionConfig::new(Driver::Sqlite);
        let shop = ConnectionConfig { id: 7, name: "Shop".into(), path: "shop.sqlite".into(), ..sqlite };
        std::iter::once(shop).chain(self.made.lock().unwrap().iter().cloned()).collect()
    }

    fn open(&self, _: &ConnectionConfig) -> Result<Arc<dyn Database>> {
        Ok(self.db.clone())
    }

    fn allow_change(&self, call: &Call, _: &ConnectionConfig) -> Result<(), String> {
        self.asked.lock().unwrap().push(call.clone());
        if self.allow { Ok(()) } else { Err("The user declined.".into()) }
    }

    fn event(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }

    fn create_database(&self, _: &Call, request: &DatabaseRequest) -> Result<ConnectionConfig, String> {
        self.requests.lock().unwrap().push(request.clone());
        let mut config = ConnectionConfig::new(request.engine);
        (config.id, config.port, config.database) = (8, 55432, "app".into());
        config.name = request.name.clone().unwrap_or_else(|| "scratch".into());
        config.options.insert(disposable::CONTAINER.into(), "tableminus-scratch-1".into());
        config.options.insert(disposable::EXPIRES.into(), "1796832177".into());
        // One on another machine has a password.
        if config.name == "far" {
            (config.host, config.password) = ("homebox".into(), "pw".into());
            config.options.insert(disposable::HOST.into(), "homebox".into());
        }
        self.made.lock().unwrap().push(config.clone());
        Ok(config)
    }

    fn drop_database(&self, _: &Call, config: &ConnectionConfig) -> Result<(), String> {
        self.made.lock().unwrap().retain(|c| c.id != config.id);
        self.dropped.lock().unwrap().push(config.id);
        Ok(())
    }

    fn boards(&self, _: &ConnectionConfig) -> Result<Vec<Board>, String> {
        Ok(self.boards.lock().unwrap().clone())
    }

    fn add_metric(&self, _: &Call, _: &ConnectionConfig, board: &str, metric: &Metric) -> Result<Placed, String> {
        if !self.allow {
            return Err("The user declined.".into());
        }
        let mut boards = self.boards.lock().unwrap();
        let ix = match boards.iter().position(|b| b.name == board || board.is_empty()) {
            Some(ix) => ix,
            None => {
                let name = if board.is_empty() { "Board 1".into() } else { board.into() };
                boards.push(Board { name, metrics: Vec::new() });
                boards.len() - 1
            }
        };
        let id = format!("{ix}-{}", boards[ix].metrics.len() + 1);
        boards[ix].metrics.push(Metric { id: id.clone(), added_by: "Claude Code".into(), ..metric.clone() });
        Ok(Placed { board: boards[ix].name.clone(), id })
    }

    fn update_metric(&self, _: &Call, _: &ConnectionConfig, id: &str, change: &MetricChange) -> Result<(), String> {
        let mut boards = self.boards.lock().unwrap();
        let metric = boards.iter_mut().flat_map(|b| &mut b.metrics).find(|m| m.id == id).ok_or("gone")?;
        if let Some(sql) = &change.sql {
            metric.sql = sql.clone();
        }
        if let Some(kind) = &change.kind {
            metric.kind = kind.clone();
        }
        // As the app does, an untitled metric is named for its kind.
        if let Some(title) = &change.title {
            metric.title = if title.is_empty() { format!("{} chart", metric.kind) } else { title.clone() };
        }
        if let Some(refresh) = change.refresh {
            metric.refresh = refresh;
        }
        Ok(())
    }

    fn remove_metric(&self, _: &Call, _: &ConnectionConfig, id: &str) -> Result<(), String> {
        for board in self.boards.lock().unwrap().iter_mut() {
            board.metrics.retain(|m| m.id != id);
        }
        Ok(())
    }

    fn send_feedback(&self, _: &Call, feedback: &Feedback) -> Result<String, String> {
        if !self.allow {
            return Err("The user declined.".into());
        }
        self.feedback.lock().unwrap().push(feedback.clone());
        Ok(feedback.issue_url("TableMinus 0.1.0"))
    }
}

fn start(allow: bool) -> (Server, Arc<TestHost>) {
    start_on(allow, None)
}

fn start_on(allow: bool, tailnet: Option<Tailnet>) -> (Server, Arc<TestHost>) {
    start_with(allow, tailnet, None)
}

fn start_with(allow: bool, tailnet: Option<Tailnet>, token: Option<&str>) -> (Server, Arc<TestHost>) {
    let db = tm_driver_sqlite::Sqlite::in_memory().unwrap();
    db.execute("CREATE TABLE orders (id INTEGER PRIMARY KEY, total REAL NOT NULL CHECK (total >= 0), note TEXT)").unwrap();
    db.execute("INSERT INTO orders (total, note) VALUES (9.5, 'gift'), (20, NULL), (3, 'express')").unwrap();
    let host = Arc::new(TestHost {
        db: Arc::new(db),
        allow,
        asked: Mutex::default(),
        events: Mutex::default(),
        requests: Mutex::default(),
        made: Mutex::default(),
        dropped: Mutex::default(),
        boards: Mutex::default(),
        feedback: Mutex::default(),
    });
    (Server::start_on(0, host.clone(), tailnet, token.map(String::from)).unwrap(), host)
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }
}

fn request(port: u16, method: &str, headers: &[(&str, &str)], body: &str) -> Response {
    request_to("127.0.0.1".parse().unwrap(), port, method, headers, body)
}

fn request_to(address: IpAddr, port: u16, method: &str, headers: &[(&str, &str)], body: &str) -> Response {
    let mut stream = TcpStream::connect((address, port)).unwrap();
    let mut text = format!("{method} /mcp HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
        text.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str("\r\n");
    text.push_str(body);
    stream.write_all(text.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|l| l.split_once(": ")).map(|(n, v)| (n.to_string(), v.to_string())).collect();
    Response { status, headers, body: body.to_string() }
}

/// POST a JSON-RPC message, in a session when given one.
fn post(port: u16, session: Option<&str>, message: Value) -> Response {
    let mut headers = vec![("Content-Type", "application/json"), ("Accept", "application/json, text/event-stream")];
    if let Some(session) = session {
        headers.push(("Mcp-Session-Id", session));
        headers.push(("MCP-Protocol-Version", "2025-06-18"));
    }
    request(port, "POST", &headers, &message.to_string())
}

fn initialize(port: u16) -> String {
    let response = post(
        port,
        None,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "claude-code", "title": "Claude Code", "version": "2.1.0" },
            },
        }),
    );
    assert_eq!(response.status, 200, "{}", response.body);
    let result = &response.json()["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert_eq!(result["serverInfo"]["name"], "tableminus");
    assert!(result["capabilities"]["tools"].is_object());
    let session = response.header("Mcp-Session-Id").expect("a session id").to_string();
    let initialized = post(port, Some(&session), json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    assert_eq!(initialized.status, 202);
    session
}

/// Call a tool; the text it sent back, and whether it is an error.
fn call(port: u16, session: &str, tool: &str, arguments: Value) -> (String, bool) {
    let response = post(
        port,
        Some(session),
        json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": tool, "arguments": arguments } }),
    );
    assert_eq!(response.status, 200, "{}", response.body);
    let result = response.json()["result"].clone();
    (result["content"][0]["text"].as_str().unwrap().to_string(), result["isError"] == json!(true))
}

#[test]
fn an_agent_reads_a_database() {
    let (server, host) = start(false);
    let port = server.port();
    let session = initialize(port);
    // Cloned: holding the lock would stall the server's next event.
    let first = host.events.lock().unwrap()[0].clone();
    let Event::Connected(agent) = first else { panic!("no Connected event") };
    assert_eq!((agent.label(), agent.version.as_str()), ("Claude Code", "2.1.0"));

    let tools = post(port, Some(&session), json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).json();
    let names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, [
        "list_connections",
        "list_tables",
        "describe_table",
        "run_query",
        "create_database",
        "drop_database",
        "list_boards",
        "add_metric",
        "update_metric",
        "remove_metric",
        "send_feedback"
    ]);

    let (text, _) = call(port, &session, "list_connections", json!({}));
    let connections: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(connections[0]["name"], "Shop");
    assert_eq!(connections[0]["engine"], "SQLite");

    let (text, _) = call(port, &session, "list_tables", json!({ "connection": "shop" }));
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), json!([{ "name": "orders", "kind": "table" }]));

    let (text, _) = call(port, &session, "describe_table", json!({ "connection": "Shop", "table": "orders" }));
    let table: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(table["columns"][0], json!({ "name": "id", "type": "INTEGER", "nullable": true, "primary_key": true }));
    assert!(table["ddl"].as_str().unwrap().starts_with("CREATE TABLE orders"));
    assert_eq!(table["checks"], json!([{ "name": "", "condition": "total >= 0", "column": "total" }]));

    let (text, error) = call(port, &session, "run_query", json!({ "connection": "Shop", "sql": "SELECT id, note FROM orders ORDER BY id", "max_rows": 2 }));
    assert!(!error);
    let rows: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(rows["rows"], json!([[1, "gift"], [2, null]]));
    assert_eq!((rows["row_count"].clone(), rows["truncated"].clone()), (json!(3), json!(true)));

    let (text, error) = call(port, &session, "run_query", json!({ "connection": "Nope", "sql": "SELECT 1" }));
    assert!(error && text.contains("\"Shop\""), "{text}");

    // Each call is reported as it starts and as it ends.
    let events = host.events.lock().unwrap();
    let finished: Vec<(String, bool)> = events
        .iter()
        .filter_map(|e| match e {
            Event::Finished { outcome, .. } => Some((outcome.summary.clone(), outcome.ok)),
            _ => None,
        })
        .collect();
    assert_eq!(finished[..4], [
        ("1 connection".to_string(), true),
        ("1 table".to_string(), true),
        ("3 columns".to_string(), true),
        ("3 rows".to_string(), true),
    ]);
    let Some(Event::Finished { outcome, .. }) = events.iter().rev().find(|e| matches!(e, Event::Finished { .. })) else { unreachable!() };
    assert!(!outcome.ok);
    let preview = events.iter().find_map(|e| match e {
        Event::Finished { outcome, .. } => outcome.preview.clone(),
        _ => None,
    });
    assert_eq!(preview.unwrap().rows[1], ["2", "NULL"]);
}

fn rpc(port: u16, session: &str, method: &str, params: Value) -> Value {
    let response = post(port, Some(session), json!({ "jsonrpc": "2.0", "id": 5, "method": method, "params": params }));
    assert_eq!(response.status, 200, "{}", response.body);
    response.json()
}

#[test]
fn resources_prompts_and_completions() {
    let (server, host) = start(false);
    let port = server.port();
    let session = initialize(port);
    let list = rpc(port, &session, "resources/list", json!({}))["result"]["resources"].clone();
    let uris: Vec<&str> = list.as_array().unwrap().iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(uris, ["tableminus://connections", "tableminus://connection/Shop/schema"]);
    let templates = rpc(port, &session, "resources/templates/list", json!({}));
    assert_eq!(templates["result"]["resourceTemplates"].as_array().unwrap().len(), 2);

    // A schema is a line per table; a read is reported like a call.
    let read = |uri: &str| rpc(port, &session, "resources/read", json!({ "uri": uri }));
    let schema = read("tableminus://connection/Shop/schema");
    let content = &schema["result"]["contents"][0];
    assert_eq!(content["mimeType"], "text/plain");
    assert!(content["text"].as_str().unwrap().contains("orders(id INTEGER primary key, total REAL not null, note TEXT)"));
    assert!(host.events.lock().unwrap().iter().any(|e| matches!(e, Event::Started(call) if call.tool == "read_schema")));
    let table = read("tableminus://connection/shop/table/orders");
    let structure: Value = serde_json::from_str(table["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(structure["columns"].as_array().unwrap().len(), 3);
    assert_eq!(read("tableminus://connection/Nope/schema")["error"]["code"], -32002);
    assert_eq!(read("tableminus://connection/Shop/rows")["error"]["code"], -32002);
    let connections = read("tableminus://connections");
    assert!(connections["result"]["contents"][0]["text"].as_str().unwrap().contains("\"Shop\""));

    // Prompts name the connection as it's saved.
    let prompts = rpc(port, &session, "prompts/list", json!({}))["result"]["prompts"].clone();
    assert_eq!(prompts.as_array().unwrap().len(), 4);
    let board = rpc(port, &session, "prompts/get", json!({ "name": "build_dashboard", "arguments": { "connection": "Shop", "focus": "sales" } }));
    let text = board["result"]["messages"][0]["content"]["text"].as_str().unwrap().to_string();
    assert!(text.contains("\"Shop\" database (SQLite), about sales.") && text.contains("add_metric"), "{text}");
    let args = json!({ "connection": "shop", "question": "Which order is biggest?" });
    let prompt = rpc(port, &session, "prompts/get", json!({ "name": "answer_question", "arguments": args }));
    let text = prompt["result"]["messages"][0]["content"]["text"].as_str().unwrap().to_string();
    assert!(text.contains("\"Shop\" database (SQLite)") && text.contains("Which order is biggest?"), "{text}");
    let missing = rpc(port, &session, "prompts/get", json!({ "name": "answer_question", "arguments": { "connection": "Shop" } }));
    assert_eq!(missing["error"]["code"], -32602);

    let complete = rpc(
        port,
        &session,
        "completion/complete",
        json!({ "ref": { "type": "ref/prompt", "name": "explore_database" }, "argument": { "name": "connection", "value": "sh" } }),
    );
    assert_eq!(complete["result"]["completion"]["values"], json!(["Shop"]));
}

#[test]
fn agents_draft_feedback_for_the_user_to_submit() {
    let (server, host) = start(true);
    let port = server.port();
    let session = initialize(port);
    let issue = json!({ "title": " Dates sort as text\nmore ", "body": "Sorting by created_at puts 10 before 9.", "connection": "shop" });
    let (text, error) = call(port, &session, "send_feedback", issue);
    assert!(!error, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    let opened = answer["opened"].as_str().unwrap();
    assert!(opened.starts_with("https://github.com/Mujhtech/tableminus/issues/new?labels=bug&title=Dates%20sort%20as%20text&body="), "{opened}");
    // Of the connection, only its engine goes with it.
    let drafted = Feedback {
        kind: FeedbackKind::Bug,
        title: "Dates sort as text".into(),
        body: "Sorting by created_at puts 10 before 9.".into(),
        engine: Some(Driver::Sqlite),
    };
    assert_eq!(*host.feedback.lock().unwrap(), [drafted]);
    // The user is shown the title, then the issue.
    let events = host.events.lock().unwrap().clone();
    let started = events.iter().find_map(|e| match e {
        Event::Started(call) if call.tool == "send_feedback" => Some(call.clone()),
        _ => None,
    });
    let started = started.unwrap();
    assert_eq!(started.subject.as_deref(), Some("Dates sort as text\n\nSorting by created_at puts 10 before 9."));
    assert_eq!((started.connection.as_deref(), started.changes), (Some("Shop"), false));

    let feature = json!({ "kind": "feature", "title": "Export to Parquet", "body": "Please." });
    let (text, error) = call(port, &session, "send_feedback", feature);
    assert!(!error && text.contains("labels=enhancement"), "{text}");
    assert_eq!(host.feedback.lock().unwrap()[1].engine, None);

    for (args, said) in [
        (json!({ "title": "x", "body": " " }), "Give the issue a title and a body."),
        (json!({ "title": "x", "body": "y", "kind": "question" }), "kind is bug or feature, not \"question\"."),
        (json!({ "title": "x", "body": "y", "connection": "Nope" }), "No connection is named \"Nope\". Saved: \"Shop\"."),
    ] {
        assert_eq!(call(port, &session, "send_feedback", args), (said.to_string(), true));
    }
    assert_eq!(host.feedback.lock().unwrap().len(), 2);

    // Declined, nothing opens.
    let (server, host) = start(false);
    let session = initialize(server.port());
    let (text, error) = call(server.port(), &session, "send_feedback", json!({ "title": "x", "body": "y" }));
    assert_eq!((text.as_str(), error), ("The user declined.", true));
    assert!(host.feedback.lock().unwrap().is_empty());
}

#[test]
fn agents_make_and_remove_disposable_databases() {
    let (server, host) = start(true);
    let port = server.port();
    let session = initialize(port);
    let (text, error) = call(port, &session, "create_database", json!({ "engine": "oracle" }));
    assert!(error && text.contains("not \"oracle\""), "{text}");
    let (text, error) = call(port, &session, "create_database", json!({ "engine": "postgres", "schema_from": "Shop" }));
    assert!(error && text.contains("Shop is a SQLite connection"), "{text}");
    assert!(host.requests.lock().unwrap().is_empty(), "neither reached the app");

    let asked = json!({ "engine": "postgres", "name": "scratch", "hours": 2 });
    let (text, error) = call(port, &session, "create_database", asked);
    assert!(!error, "{text}");
    let made: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(made["connection"], "scratch");
    assert_eq!(made["url"], "postgres://postgres@127.0.0.1:55432/app");
    assert_eq!((&made["password"], made.get("docker_host")), (&json!(""), None));
    assert_eq!(made["expires_at"], "2026-12-09T16:02:57Z");
    let request = host.requests.lock().unwrap()[0].clone();
    assert_eq!((request.engine, request.name.as_deref()), (Driver::Postgres, Some("scratch")));
    assert_eq!((request.lifetime.as_secs(), request.schema_from), (7200, None));
    let told = host.events.lock().unwrap().iter().rev().find_map(|e| match e {
        Event::Started(call) if call.tool == "create_database" => call.subject.clone(),
        _ => None,
    });
    assert_eq!(told.as_deref(), Some("A disposable PostgreSQL database for 2 hours, empty"));

    // Listed as disposable.
    let (text, _) = call(port, &session, "list_connections", json!({}));
    let listed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(listed[1]["disposable"]["expires_at"], "2026-12-09T16:02:57Z");
    assert!(listed[0].get("disposable").is_none());

    // Only a disposable database is removed.
    let (text, error) = call(port, &session, "drop_database", json!({ "connection": "Shop" }));
    assert!(error && text.contains("isn't a disposable database"), "{text}");
    let (text, error) = call(port, &session, "drop_database", json!({ "connection": "scratch" }));
    assert!(!error, "{text}");
    assert_eq!(*host.dropped.lock().unwrap(), [8]);

    // One on another machine: the agent that asked is told its password.
    let (text, error) = call(port, &session, "create_database", json!({ "engine": "postgres", "name": "far" }));
    assert!(!error, "{text}");
    let made: Value = serde_json::from_str(&text).unwrap();
    assert_eq!((&made["host"], &made["password"]), (&json!("homebox"), &json!("pw")));
    assert_eq!(made["docker_host"], "homebox");
    assert_eq!(made["url"], "postgres://postgres:pw@homebox:55432/app");
}

#[test]
fn agents_put_metrics_on_boards() {
    let (server, host) = start(true);
    let port = server.port();
    let session = initialize(port);
    let (text, error) = call(port, &session, "list_boards", json!({ "connection": "Shop" }));
    assert_eq!((text.as_str(), error), ("[]", false));

    // Turned away before the app is asked.
    let metric = |extra: Value| {
        let mut args = json!({ "connection": "Shop", "kind": "bar", "sql": "SELECT note, total FROM orders ORDER BY id" });
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        args
    };
    for (extra, told) in [
        (json!({ "kind": "gauge" }), "not \"gauge\""),
        (json!({ "sql": "DELETE FROM orders" }), "may only read"),
        (json!({ "sql": "SELECT nope FROM nowhere" }), "Its query failed, so nothing was added"),
        (json!({ "sql": "SELECT total FROM orders" }), "needs a column of labels and one of values"),
        (json!({ "y": ["missing"] }), "no column \"missing\": it returns \"note\", \"total\""),
        (json!({ "x": "total", "y": "note" }), "column \"note\" holds no numbers to chart"),
        (json!({ "refresh_seconds": 7 }), "refresh_seconds is 1, 5"),
    ] {
        let (text, error) = call(port, &session, "add_metric", metric(extra));
        assert!(error && text.contains(told), "{text}");
    }
    assert!(host.boards.lock().unwrap().is_empty());
    let (text, error) = call(port, &session, "add_metric", metric(json!({ "kind": "scoreboard", "sql": "SELECT count(*) FROM orders" })));
    assert!(!error, "a scoreboard needs one column: {text}");

    let asked = metric(json!({ "title": "Totals", "board": "Sales", "y": "total", "refresh_seconds": 30 }));
    let (text, error) = call(port, &session, "add_metric", asked);
    assert!(!error, "{text}");
    let added: Value = serde_json::from_str(&text).unwrap();
    assert_eq!((&added["board"], &added["title"]), (&json!("Sales"), &json!("Totals")));
    assert_eq!(added["columns"], json!(["note", "total"]));
    assert_eq!(added["first_rows"][0], json!(["gift", 9.5]));
    let told = host.events.lock().unwrap().iter().rev().find_map(|e| match e {
        Event::Started(call) if call.tool == "add_metric" => call.subject.clone(),
        _ => None,
    });
    let told = told.unwrap();
    assert_eq!(told, "-- Bar chart \"Totals\" on Sales, every 30 seconds\nSELECT note, total FROM orders ORDER BY id");

    // Asked again: there already, and the app isn't asked.
    let asked = metric(json!({ "title": "Totals", "board": "sales", "y": "total", "refresh_seconds": 30 }));
    let (text, error) = call(port, &session, "add_metric", asked);
    assert!(!error && text.contains("\"already_there\":true"), "{text}");
    assert_eq!(host.boards.lock().unwrap()[1].metrics.len(), 1);

    let (text, _) = call(port, &session, "list_boards", json!({ "connection": "Shop" }));
    let boards: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(boards[1], json!({ "name": "Sales", "metrics": [{
        "id": "1-1",
        "added_by": "Claude Code",
        "kind": "bar",
        "title": "Totals",
        "sql": "SELECT note, total FROM orders ORDER BY id",
        "y": ["total"],
        "refresh_seconds": 30,
    }] }));

    // Declined: nothing is added.
    let (server, host) = start(false);
    let session = initialize(server.port());
    let (text, error) = call(server.port(), &session, "add_metric", metric(json!({})));
    assert!(error && text.contains("declined"), "{text}");
    assert!(host.boards.lock().unwrap().is_empty());
}

#[test]
fn agents_change_and_remove_metrics() {
    let (server, host) = start(true);
    let port = server.port();
    let session = initialize(port);
    let added = json!({ "connection": "Shop", "kind": "bar", "title": "Totals", "sql": "SELECT note, total FROM orders" });
    let (text, _) = call(port, &session, "add_metric", added);
    let id = serde_json::from_str::<Value>(&text).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(id, "0-1");
    // The user's own input field, which agents leave alone.
    host.boards.lock().unwrap()[0].metrics.push(Metric { id: "0-2".into(), kind: "input".into(), title: "Who".into(), ..Default::default() });

    let change = |extra: Value| {
        let mut args = json!({ "connection": "Shop", "id": id });
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        args
    };
    for (args, told) in [
        (change(json!({})), "Say what to change"),
        (change(json!({ "id": "9-9", "title": "x" })), "No metric has the id \"9-9\""),
        (change(json!({ "id": "0-2", "title": "x" })), "\"Who\" (input) isn't a table, scoreboard or chart"),
        (change(json!({ "sql": "UPDATE orders SET total = 0" })), "may only read"),
        (change(json!({ "sql": "SELECT note FROM orders" })), "needs a column of labels"),
        (change(json!({ "kind": "gauge" })), "not \"gauge\""),
        (change(json!({ "refresh_seconds": 7 })), "refresh_seconds is 0 (no timed refresh), 1"),
    ] {
        let (text, error) = call(port, &session, "update_metric", args);
        assert!(error && text.contains(told), "{text}");
    }
    assert_eq!(host.boards.lock().unwrap()[0].metrics[0].title, "Totals");

    let (text, error) = call(port, &session, "update_metric", change(json!({ "kind": "line", "title": "Totals by note", "refresh_seconds": 60 })));
    assert!(!error, "{text}");
    let changed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!((&changed["kind"], &changed["title"], &changed["columns"]), (&json!("line"), &json!("Totals by note"), &json!(["note", "total"])));
    let told = host.events.lock().unwrap().iter().rev().find_map(|e| match e {
        Event::Started(call) if call.tool == "update_metric" => call.subject.clone(),
        _ => None,
    });
    let want = "-- Change bar chart \"Totals\" on Board 1: into a line chart, titled \"Totals by note\", every minute\nSELECT note, total FROM orders";
    assert_eq!(told.as_deref(), Some(want));
    let metric = host.boards.lock().unwrap()[0].metrics[0].clone();
    assert_eq!((metric.kind.as_str(), metric.title.as_str(), metric.refresh), ("line", "Totals by note", Some(60)));
    // A query that reads a control's value isn't tried, as only its board
    // puts the value in.
    let (text, error) = call(port, &session, "update_metric", change(json!({ "sql": "SELECT note, total FROM orders WHERE note = '$who'" })));
    assert!(!error && text.contains("wasn't tried"), "{text}");
    // The title it tells is the one the app gave.
    let (text, error) = call(port, &session, "update_metric", change(json!({ "title": "" })));
    assert!(!error && text.contains("\"title\":\"line chart\""), "{text}");

    let (text, error) = call(port, &session, "remove_metric", json!({ "connection": "Shop", "id": "0-2" }));
    assert!(error && text.contains("(input) isn't"), "{text}");
    let (text, error) = call(port, &session, "remove_metric", json!({ "connection": "Shop", "id": id }));
    assert!(!error && text.contains("\"removed\":\"line chart\""), "{text}");
    assert_eq!(host.boards.lock().unwrap()[0].metrics.len(), 1);
}

#[test]
fn changes_wait_for_the_user() {
    let (server, host) = start(false);
    let session = initialize(server.port());
    let (text, error) = call(server.port(), &session, "run_query", json!({ "connection": "Shop", "sql": "DELETE FROM orders" }));
    assert!(error && text.contains("declined"), "{text}");
    let asked = host.asked.lock().unwrap().clone();
    assert_eq!((asked.len(), asked[0].changes), (1, true));
    // Nothing was deleted, and reads don't ask.
    let (text, _) = call(server.port(), &session, "run_query", json!({ "connection": "Shop", "sql": "SELECT count(*) AS n FROM orders" }));
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["rows"], json!([[3]]));
    assert_eq!(host.asked.lock().unwrap().len(), 1);

    let (server, host) = start(true);
    let session = initialize(server.port());
    let (text, error) = call(server.port(), &session, "run_query", json!({ "connection": "Shop", "sql": "UPDATE orders SET note = 'x'" }));
    assert!(!error, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["affected_rows"], json!(3));
    assert_eq!(host.asked.lock().unwrap().len(), 1);
}

#[test]
fn the_transport_turns_away_what_it_should() {
    let (server, host) = start(false);
    let port = server.port();
    let json = ("Content-Type", "application/json");
    let ping = json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }).to_string();
    // No session yet, or one that doesn't exist.
    assert_eq!(request(port, "POST", &[json], &ping).status, 400);
    assert_eq!(request(port, "POST", &[json, ("Mcp-Session-Id", "nope")], &ping).status, 404);
    // Web pages, and names that only point here.
    let session = initialize(port);
    let with = |extra: (&'static str, &'static str)| request(port, "POST", &[json, ("Mcp-Session-Id", session.as_str()), extra], &ping).status;
    assert_eq!(with(("Origin", "https://evil.example")), 403);
    assert_eq!(with(("Host", "evil.example")), 403);
    assert_eq!(with(("Origin", "http://localhost:3000")), 200);
    assert_eq!(with(("MCP-Protocol-Version", "1999-01-01")), 400);
    // No server-sent stream, and JSON only.
    assert_eq!(request(port, "GET", &[("Mcp-Session-Id", session.as_str())], "").status, 405);
    assert_eq!(request(port, "POST", &[("Content-Type", "text/plain"), ("Mcp-Session-Id", session.as_str())], &ping).status, 415);
    let parse = request(port, "POST", &[json, ("Mcp-Session-Id", session.as_str())], "{nope");
    assert_eq!((parse.status, parse.json()["error"]["code"].clone()), (400, json!(-32700)));
    let unknown = post(port, Some(&session), json!({ "jsonrpc": "2.0", "id": 4, "method": "sampling/createMessage" }));
    assert_eq!(unknown.json()["error"]["code"], -32601);
    // Ending the session.
    assert_eq!(request(port, "DELETE", &[("Mcp-Session-Id", session.as_str())], "").status, 200);
    assert_eq!(request(port, "POST", &[json, ("Mcp-Session-Id", session.as_str())], &ping).status, 404);
    assert!(host.events.lock().unwrap().iter().any(|e| matches!(e, Event::Disconnected { .. })));
}

#[test]
fn stopping_frees_the_port() {
    let (server, _) = start(false);
    let port = server.port();
    drop(server);
    let host = Arc::new(TestHost {
        db: Arc::new(tm_driver_sqlite::Sqlite::in_memory().unwrap()),
        allow: false,
        asked: Mutex::default(),
        events: Mutex::default(),
        requests: Mutex::default(),
        made: Mutex::default(),
        dropped: Mutex::default(),
        boards: Mutex::default(),
        feedback: Mutex::default(),
    });
    let again = Server::start(port, host).expect("the port is free again");
    assert_eq!(again.port(), port);
}

/// A JSON-RPC message from another machine: to the tailnet address (here
/// IPv6's loopback stands in for it), naming this machine as there.
fn post_far(port: u16, session: Option<&str>, extra: &[(&str, &str)], message: Value) -> Response {
    let host = format!("mymac.tail1234.ts.net:{port}");
    let mut headers = vec![("Content-Type", "application/json"), ("Host", host.as_str())];
    if let Some(session) = session {
        headers.push(("Mcp-Session-Id", session));
    }
    headers.extend_from_slice(extra);
    request_to(Ipv6Addr::LOCALHOST.into(), port, "POST", &headers, &message.to_string())
}

fn tailnet(who: impl Fn(IpAddr) -> Result<String, String> + Send + Sync + 'static) -> Tailnet {
    Tailnet {
        address: Ipv6Addr::LOCALHOST.into(),
        names: vec!["mymac.tail1234.ts.net".into(), "mymac".into()],
        who: Box::new(who),
    }
}

#[test]
fn agents_elsewhere_are_let_in_only_as_the_app_says() {
    let hello = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "claude-code", "title": "Claude Code" } },
    });
    let (server, host) = start_on(false, Some(tailnet(|_| Ok("on homebox".into()))));
    let port = server.port();
    assert_eq!(server.tailnet_url().unwrap(), format!("http://mymac.tail1234.ts.net:{port}/mcp"));
    // This machine's own agents still come in on 127.0.0.1.
    initialize(port);

    let response = post_far(port, None, &[], hello.clone());
    assert_eq!(response.status, 200, "{}", response.body);
    let session = response.header("Mcp-Session-Id").unwrap().to_string();
    let named = host.events.lock().unwrap().iter().rev().find_map(|e| match e {
        Event::Connected(agent) => Some(agent.label().to_string()),
        _ => None,
    });
    assert_eq!(named.as_deref(), Some("Claude Code on homebox"));

    // Its changes say where they come from.
    let delete = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "run_query", "arguments": { "connection": "Shop", "sql": "DELETE FROM orders" } },
    });
    let response = post_far(port, Some(&session), &[], delete.clone());
    assert_eq!(response.status, 200, "{}", response.body);
    let asked = host.asked.lock().unwrap().last().cloned().expect("asked");
    assert_eq!(asked.elsewhere.as_deref(), Some("on homebox"));

    // One machine's session is no other's.
    let mine = post(port, Some(&session), delete);
    assert_eq!(mine.status, 404, "{}", mine.body);

    // Not for pages, nor names that aren't this machine's.
    let page = post_far(port, None, &[("Origin", "http://homebox:3000")], hello.clone());
    assert_eq!(page.status, 403);
    let headers = [("Host", "evil.example"), ("Content-Type", "application/json")];
    let rebound = request_to(Ipv6Addr::LOCALHOST.into(), port, "POST", &headers, &hello.to_string());
    assert_eq!(rebound.status, 403);

    // Someone the app doesn't let in.
    let (server, host) = start_on(false, Some(tailnet(|_| Err("alex@example.com on alex-laptop isn't let in".into()))));
    let refused = post_far(server.port(), None, &[], hello);
    let why = "Forbidden: alex@example.com on alex-laptop isn't let in";
    assert_eq!((refused.status, refused.body.as_str()), (403, why));
    assert!(host.events.lock().unwrap().is_empty());
}

#[test]
fn with_a_token_only_requests_carrying_it_get_in() {
    let hello = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "cursor" } },
    });
    let token = "tm_0123456789abcdef";
    let (server, host) = start_with(false, Some(tailnet(|_| Ok("on homebox".into()))), Some(token));
    let port = server.port();
    let json = ("Content-Type", "application/json");
    let send = |extra: &[(&str, &str)], message: &Value| {
        let mut headers = vec![json];
        headers.extend_from_slice(extra);
        request(port, "POST", &headers, &message.to_string())
    };

    // Without it, or with another, nothing happens.
    for refused in [
        send(&[], &hello),
        send(&[("Authorization", "Bearer tm_wrong")], &hello),
        send(&[("Authorization", "Basic dG06dG0=")], &hello),
        post_far(port, None, &[], hello.clone()),
    ] {
        assert_eq!(refused.status, 401, "{}", refused.body);
        assert_eq!(refused.header("WWW-Authenticate"), Some("Bearer realm=\"TableMinus\""));
    }
    assert!(host.events.lock().unwrap().is_empty());

    // With it, here and from the tailnet.
    let bearer = format!("Bearer {token}");
    let auth = ("Authorization", bearer.as_str());
    let response = send(&[auth], &hello);
    assert_eq!(response.status, 200, "{}", response.body);
    let session = response.header("Mcp-Session-Id").unwrap().to_string();
    let far = post_far(port, None, &[auth], hello.clone());
    assert_eq!(far.status, 200, "{}", far.body);

    // A session is no way around it.
    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let without = send(&[("Mcp-Session-Id", &session)], &list);
    assert_eq!(without.status, 401);
    let with = send(&[("Mcp-Session-Id", &session), auth], &list);
    assert_eq!(with.status, 200, "{}", with.body);
    assert!(with.json()["result"]["tools"].is_array());

    // Without a token, as before, none is asked for.
    let (open, _) = start(false);
    initialize(open.port());
}

fn hello() -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "claude-code" } },
    })
}

fn empty_host() -> Arc<TestHost> {
    Arc::new(TestHost {
        db: Arc::new(tm_driver_sqlite::Sqlite::in_memory().unwrap()),
        allow: false,
        asked: Mutex::default(),
        events: Mutex::default(),
        requests: Mutex::default(),
        made: Mutex::default(),
        dropped: Mutex::default(),
        boards: Mutex::default(),
        feedback: Mutex::default(),
    })
}

/// Stopped, the tailnet listener lets go on a thread of its own (with
/// Tailscale off, its address is gone and that takes a minute), yet a
/// server started at once on the same port listens there again.
#[test]
fn a_tailnet_server_starts_again_on_its_port_at_once() {
    let (server, _) = start_on(false, Some(tailnet(|_| Ok("on homebox".into()))));
    let port = server.port();
    drop(server);
    let again = Server::start_on(port, empty_host(), Some(tailnet(|_| Ok("on homebox".into()))), None)
        .expect("both addresses free again");
    assert_eq!(again.port(), port);
    assert_eq!(post_far(port, None, &[], hello()).status, 200);
    initialize(port);
}

/// A listener left on the tailnet address (its server stopped while
/// Tailscale was off) lets go of the port only after one more connection:
/// starting again makes that connection.
#[test]
fn a_listener_left_behind_is_woken_to_let_go() {
    let left = std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = left.local_addr().unwrap().port();
    let waiting = std::thread::spawn(move || {
        left.accept().ok();
    });
    let server = Server::start_on(port, empty_host(), Some(tailnet(|_| Ok("on homebox".into()))), None)
        .expect("the port is let go");
    waiting.join().unwrap();
    assert_eq!(server.port(), port);
    assert_eq!(post_far(port, None, &[], hello()).status, 200);
}
