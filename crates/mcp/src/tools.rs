//! The tools agents call: what is saved, what is in it, and running SQL.
//! Resource reads go through the same steps ([`perform`]), so the app
//! sees them as calls too.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tm_core::{ConnectionConfig, Database, Driver, TableInfo, TableKind, Tag, Value as Cell, disposable};

use crate::{Call, DatabaseRequest, Event, Host, Outcome, Preview, http::State};

const TOOLS: [&str; 6] =
    ["list_connections", "list_tables", "describe_table", "run_query", "create_database", "drop_database"];
/// Rows sent back when the agent doesn't say, and at most.
const DEFAULT_ROWS: usize = 100;
const MAX_ROWS: usize = 1000;
/// About this much JSON of rows in one answer, whatever `max_rows` says.
const ROWS_BUDGET: usize = 512 * 1024;
/// About this much text of schema in one read.
const SCHEMA_BUDGET: usize = 256 * 1024;
/// How long a disposable database is kept when the agent doesn't say, and
/// at most, in hours.
const DEFAULT_HOURS: u64 = 24;
const MAX_HOURS: u64 = 7 * 24;
/// Characters of one value sent back.
const CELL_LIMIT: usize = 10_000;
/// What the app keeps for a look: the first rows, values cut short.
const PREVIEW_ROWS: usize = 100;
const PREVIEW_CELL: usize = 200;

/// The tools, as `tools/list` gives them.
pub(crate) fn list() -> Value {
    let connection = json!({ "type": "string", "description": "A connection's name from list_connections (or its id)." });
    let reads = json!({ "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false });
    json!([
        {
            "name": "list_connections",
            "title": "List connections",
            "description": "The database connections saved in TableMinus: name, engine, tag (such as Production) and \
                where each points. Passwords stay in TableMinus.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": reads,
        },
        {
            "name": "list_tables",
            "title": "List tables",
            "description": "The tables and views of a connection, with their schemas.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "schema": { "type": "string", "description": "Only this schema's tables." },
                },
                "required": ["connection"],
            },
            "annotations": reads,
        },
        {
            "name": "describe_table",
            "title": "Describe a table",
            "description": "A table's or view's columns (type, nullable, default, primary key, comment), indexes, \
                foreign keys and CREATE statement.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "table": { "type": "string", "description": "The table's name; schema.table works too." },
                    "schema": { "type": "string", "description": "The table's schema, where there are several." },
                },
                "required": ["connection", "table"],
            },
            "annotations": reads,
        },
        {
            "name": "run_query",
            "title": "Run SQL",
            "description": "Run SQL on a connection, in its dialect. Returns the rows as JSON (up to max_rows) or how \
                many rows changed. Statements that change data run only if the user allows it in TableMinus.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": connection,
                    "sql": {
                        "type": "string",
                        "description": "One or more statements; the rows of the last one that returns rows come back.",
                    },
                    "max_rows": { "type": "integer", "minimum": 1, "maximum": MAX_ROWS, "default": DEFAULT_ROWS },
                },
                "required": ["connection", "sql"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false },
        },
        {
            "name": "create_database",
            "title": "Create a disposable database",
            "description": "Start a database of its own (PostgreSQL, MySQL or Redis, in Docker on this Mac or on \
                the machine the user chose) to try a migration, load test data or run tests against without \
                touching a real one. It starts empty, or \
                with the tables of a saved connection of the same engine: their columns, keys, indexes and views, \
                no rows. The user allows it in TableMinus first. It is saved as a connection tagged Testing, whose \
                changes run_query makes without asking, and it is removed with its data when its time is up. \
                Returns its connection's name and a URL for programs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "engine": { "type": "string", "enum": ["postgres", "mysql", "redis"] },
                    "schema_from": {
                        "type": "string",
                        "description": "A saved connection (from list_connections) of the same engine whose tables \
                            it starts with. No rows are copied.",
                    },
                    "name": { "type": "string", "description": "Its connection's name; one is made up if not given." },
                    "hours": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_HOURS,
                        "default": DEFAULT_HOURS,
                        "description": "How long to keep it.",
                    },
                },
                "required": ["engine"],
            },
            "annotations": {
                "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false,
            },
        },
        {
            "name": "drop_database",
            "title": "Remove a disposable database",
            "description": "Remove a disposable database (one create_database or the user made) with its data, and \
                its connection. No other connection is ever removed. One the user made is removed only if they \
                allow it.",
            "inputSchema": { "type": "object", "properties": { "connection": connection }, "required": ["connection"] },
            "annotations": {
                "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false,
            },
        },
    ])
}

/// What a tool sends back, and what the app is told.
pub(crate) struct Answer {
    /// JSON, or text (a schema) as a JSON string.
    pub(crate) payload: Value,
    summary: String,
    preview: Option<Preview>,
}

/// Run a `tools/call`. A tool that fails says so in its result, for the
/// agent to read; only a malformed call is a protocol error.
pub(crate) fn call(state: &State, session: &str, params: &Value) -> Result<Value, (i64, String)> {
    let name = params.get("name").and_then(Value::as_str).ok_or((-32602, "Missing the tool's name".to_string()))?;
    if !TOOLS.contains(&name) {
        return Err((-32602, format!("Unknown tool: {name}")));
    }
    let empty = Value::Object(Map::new());
    let args = params.get("arguments").filter(|a| a.is_object()).unwrap_or(&empty);
    Ok(match perform(state, session, name, args) {
        Ok(answer) => json!({ "content": [{ "type": "text", "text": answer.payload.to_string() }] }),
        Err(message) => json!({ "content": [{ "type": "text", "text": message }], "isError": true }),
    })
}

/// Do what `name` (a tool, or `read_schema`) asks with `args`, telling
/// the app when it starts and how it ends.
pub(crate) fn perform(state: &State, session: &str, name: &str, args: &Value) -> Result<Answer, String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
    let host = &*state.host;
    let connections = host.connections();
    // A new database names the connection its tables come from.
    let named = if name == "create_database" { text("schema_from") } else { text("connection") };
    let config = named.as_deref().and_then(|name| find_connection(&connections, name));
    let sql = text("sql");
    let changes = match (name, config, &sql) {
        ("run_query", Some(config), Some(sql)) => !tm_sql::is_read_only(sql, config.driver.dialect()),
        _ => false,
    };
    let subject = match name {
        "run_query" => sql,
        "describe_table" => text("table").map(|table| match text("schema") {
            Some(schema) => format!("{schema}.{table}"),
            None => table,
        }),
        "list_tables" => text("schema"),
        "create_database" => Some(database_subject(args, config)),
        _ => None,
    };
    let call = Call {
        id: state.next_call(),
        session: session.into(),
        tool: name.into(),
        connection: config.map(|c| c.name.clone()).or(named),
        driver: config.map(|c| c.driver),
        tag: config.map(|c| c.tag).unwrap_or_default(),
        subject,
        changes,
        elsewhere: state.elsewhere(session),
    };
    host.event(Event::Started(call.clone()));
    let mut start = Instant::now();
    let result = run(host, &call, &connections, config, args, &mut start);
    let elapsed = start.elapsed();
    let outcome = match &result {
        Ok(answer) => Outcome { ok: true, summary: answer.summary.clone(), elapsed, preview: answer.preview.clone() },
        Err(message) => Outcome { ok: false, summary: message.clone(), elapsed, preview: None },
    };
    host.event(Event::Finished { call: call.id, outcome });
    result
}

fn run(
    host: &dyn Host,
    call: &Call,
    connections: &[ConnectionConfig],
    config: Option<&ConnectionConfig>,
    args: &Value,
    start: &mut Instant,
) -> Result<Answer, String> {
    if call.tool == "list_connections" {
        let list: Vec<Value> = connections.iter().map(describe_connection).collect();
        return Ok(Answer { summary: plural(list.len(), "connection"), payload: Value::Array(list), preview: None });
    }
    if call.tool == "create_database" {
        return create_database(host, call, connections, config, args);
    }
    let config = match (&call.connection, config) {
        (None, _) => return Err("Name a connection; list_connections gives them.".into()),
        (Some(name), None) => {
            return Err(format!("No connection is named \"{name}\". Saved: {}.", names(connections)));
        }
        (Some(_), Some(config)) => config,
    };
    if call.tool == "run_query" && call.subject.as_deref().is_none_or(|sql| sql.trim().is_empty()) {
        return Err("Give the SQL to run.".into());
    }
    if call.tool == "drop_database" {
        if disposable::container_of(config).is_none() {
            return Err(format!(
                "\"{}\" isn't a disposable database: drop_database removes only those create_database or the user \
                 made, never another connection.",
                config.name
            ));
        }
        host.drop_database(call, config)?;
        let summary = format!("Removed {}", config.name);
        return Ok(Answer { payload: json!({ "removed": config.name }), summary, preview: None });
    }
    // Asked before connecting: a declined change needs no connection.
    // The time taken is the statement's, not the user's to answer.
    if call.changes {
        host.allow_change(call, config)?;
        *start = Instant::now();
    }
    let db = host.open(config).map_err(|err| format!("Couldn't connect to {}: {}", config.name, tm_core::error_text(&err)))?;
    match call.tool.as_str() {
        "list_tables" => list_tables(&*db, args),
        "describe_table" => describe_table(&*db, args),
        "read_schema" => read_schema(&*db, config),
        _ => run_query(&*db, call.subject.as_deref().unwrap_or_default(), args),
    }
}

/// Make a disposable database, starting with `from`'s tables when the
/// agent names a connection.
fn create_database(
    host: &dyn Host,
    call: &Call,
    connections: &[ConnectionConfig],
    from: Option<&ConnectionConfig>,
    args: &Value,
) -> Result<Answer, String> {
    let asked = args.get("engine").and_then(Value::as_str).unwrap_or_default();
    let engine = engine(asked).ok_or_else(|| match asked {
        "" => "Name the engine: postgres, mysql or redis.".to_string(),
        _ => format!("TableMinus makes postgres, mysql or redis databases, not \"{asked}\"."),
    })?;
    let schema_from = match (&call.connection, from) {
        (None, _) => None,
        (Some(name), None) => return Err(format!("No connection is named \"{name}\". Saved: {}.", names(connections))),
        (Some(_), Some(_)) if engine == Driver::Redis => {
            return Err("Redis has no tables: leave schema_from out.".into());
        }
        (Some(_), Some(from)) if from.driver != engine => {
            let (kind, wanted) = (from.driver.label(), engine.label());
            let name = &from.name;
            return Err(format!("{name} is a {kind} connection: a {wanted} database can't start with its tables."));
        }
        (Some(_), Some(from)) => Some(from.clone()),
    };
    let name = args.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(String::from);
    let request = DatabaseRequest { engine, name, lifetime: Duration::from_secs(hours(args) * 3600), schema_from };
    let config = host.create_database(call, &request)?;
    let mut payload = json!({
        "connection": config.name,
        "engine": config.driver.label(),
        "host": config.host,
        "port": config.port,
        "user": config.user,
        "password": config.password,
        "url": disposable::url(&config),
        "note": "Name this connection in run_query to use it: its changes run without asking. Programs reach it at \
            url, which carries its password if it has one. It is removed with its data at expires_at; \
            drop_database removes it sooner.",
    });
    if let Some(machine) = disposable::host_of(&config) {
        payload["docker_host"] = json!(machine);
    }
    if !config.database.is_empty() {
        payload["database"] = json!(config.database);
    }
    if let Some(at) = disposable::expires_of(&config) {
        payload["expires_at"] = json!(rfc3339(at));
    }
    Ok(Answer { payload, summary: format!("Made {}", config.name), preview: None })
}

/// What a `create_database` call asks for, for the user to allow.
fn database_subject(args: &Value, from: Option<&ConnectionConfig>) -> String {
    let asked = args.get("engine").and_then(Value::as_str).unwrap_or_default();
    let engine = engine(asked).map_or(asked, |driver| driver.label());
    let hours = match hours(args) {
        1 => "an hour".to_string(),
        hours if hours % 24 == 0 && hours > 24 => format!("{} days", hours / 24),
        24 => "a day".to_string(),
        hours => format!("{hours} hours"),
    };
    let start = match from {
        Some(from) => format!("with the tables of {} (no rows)", from.name),
        None => "empty".into(),
    };
    format!("A disposable {engine} database for {hours}, {start}")
}

/// The engines a disposable database can run.
fn engine(name: &str) -> Option<Driver> {
    match name.trim().to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" | "pg" => Some(Driver::Postgres),
        "mysql" => Some(Driver::Mysql),
        "redis" => Some(Driver::Redis),
        _ => None,
    }
}

fn hours(args: &Value) -> u64 {
    args.get("hours").and_then(Value::as_u64).unwrap_or(DEFAULT_HOURS).clamp(1, MAX_HOURS)
}

/// `2026-12-09T15:04:05Z`.
fn rfc3339(at: SystemTime) -> String {
    let seconds = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    format!("{}Z", tm_core::time::timestamp(seconds, 0, 0).replacen(' ', "T", 1))
}

/// Every table and view with its columns, a line each, as far as
/// [`SCHEMA_BUDGET`] goes.
fn read_schema(db: &dyn Database, config: &ConnectionConfig) -> Result<Answer, String> {
    let tables = db.tables().map_err(|err| tm_core::error_text(&err))?;
    let mut text = format!("-- {} ({}): each line is a table or view and its columns.\n", config.name, config.driver.label());
    let mut shown = 0;
    for table in &tables {
        if text.len() > SCHEMA_BUDGET {
            break;
        }
        let columns: Vec<String> = match db.columns(table) {
            Ok(columns) => columns
                .iter()
                .map(|c| {
                    let mut column = c.name.clone();
                    if !c.data_type.is_empty() {
                        column = format!("{column} {}", c.data_type);
                    }
                    if c.primary_key {
                        column.push_str(" primary key");
                    } else if !c.nullable {
                        column.push_str(" not null");
                    }
                    column
                })
                .collect(),
            Err(err) => vec![format!("columns unreadable: {err}")],
        };
        let view = if table.kind == TableKind::View { " -- view" } else { "" };
        text.push_str(&format!("{}({}){view}\n", qualified(table), columns.join(", ")));
        shown += 1;
    }
    if shown < tables.len() {
        text.push_str(&format!("-- …and {} more; list_tables and describe_table give them.\n", tables.len() - shown));
    }
    Ok(Answer { payload: Value::String(text), summary: plural(tables.len(), "table"), preview: None })
}

fn list_tables(db: &dyn Database, args: &Value) -> Result<Answer, String> {
    let schema = args.get("schema").and_then(Value::as_str);
    let tables = db.tables().map_err(|err| tm_core::error_text(&err))?;
    let list: Vec<Value> = tables
        .iter()
        .filter(|t| schema.is_none_or(|s| t.schema.as_deref() == Some(s)))
        .map(|t| {
            let mut table = json!({ "name": t.name, "kind": kind(t.kind) });
            if let Some(schema) = &t.schema {
                table["schema"] = json!(schema);
            }
            table
        })
        .collect();
    Ok(Answer { summary: plural(list.len(), "table"), payload: Value::Array(list), preview: None })
}

fn describe_table(db: &dyn Database, args: &Value) -> Result<Answer, String> {
    let name = args.get("table").and_then(Value::as_str).ok_or("Name the table to describe.")?;
    let schema = args.get("schema").and_then(Value::as_str);
    let tables = db.tables().map_err(|err| tm_core::error_text(&err))?;
    let table = find_table(&tables, name, schema).ok_or_else(|| {
        let place = schema.map(|s| format!(" in schema {s}")).unwrap_or_default();
        format!("No table is named \"{name}\"{place}; list_tables gives them.")
    })?;
    let structure = db.structure(table).map_err(|err| tm_core::error_text(&err))?;
    let columns: Vec<Value> = structure
        .columns
        .iter()
        .map(|c| {
            let mut column = json!({ "name": c.name, "type": c.data_type, "nullable": c.nullable });
            if let Some(default) = &c.default {
                column["default"] = json!(default);
            }
            if c.primary_key {
                column["primary_key"] = json!(true);
            }
            if let Some(comment) = &c.comment {
                column["comment"] = json!(comment);
            }
            column
        })
        .collect();
    let indexes: Vec<Value> = structure
        .indexes
        .iter()
        .map(|i| json!({ "name": i.name, "columns": i.columns, "unique": i.unique, "primary": i.primary }))
        .collect();
    let foreign_keys: Vec<Value> = structure
        .foreign_keys
        .iter()
        .map(|k| {
            let references = json!({ "table": qualified(&k.ref_table), "columns": k.ref_columns });
            let mut key = json!({ "name": k.name, "columns": k.columns, "references": references });
            if let Some(action) = &k.on_delete {
                key["on_delete"] = json!(action);
            }
            if let Some(action) = &k.on_update {
                key["on_update"] = json!(action);
            }
            key
        })
        .collect();
    let summary = plural(columns.len(), "column");
    let mut payload = json!({
        "table": qualified(table),
        "kind": kind(table.kind),
        "columns": columns,
        "indexes": indexes,
        "foreign_keys": foreign_keys,
    });
    if !structure.checks.is_empty() {
        let checks: Vec<Value> = structure
            .checks
            .iter()
            .map(|c| {
                let mut check = json!({ "name": c.name, "condition": c.expression });
                if let Some(column) = &c.column {
                    check["column"] = json!(column);
                }
                check
            })
            .collect();
        payload["checks"] = json!(checks);
    }
    if let Some(ddl) = &structure.ddl {
        payload["ddl"] = json!(ddl);
    }
    Ok(Answer { payload, summary, preview: None })
}

fn run_query(db: &dyn Database, sql: &str, args: &Value) -> Result<Answer, String> {
    let max_rows = args.get("max_rows").and_then(Value::as_u64).map_or(DEFAULT_ROWS, |n| n as usize).clamp(1, MAX_ROWS);
    let result = db.execute(sql).map_err(|err| tm_core::error_text(&err))?;
    let elapsed_ms = result.elapsed.as_millis() as u64;
    if !result.has_rows() {
        let summary = match result.affected {
            Some(n) => format!("{} changed", plural(n as usize, "row")),
            None => "Done".into(),
        };
        return Ok(Answer { payload: json!({ "affected_rows": result.affected, "elapsed_ms": elapsed_ms }), summary, preview: None });
    }
    let total = result.rows.len();
    let mut rows = Vec::new();
    let mut size = 0;
    for row in result.rows.iter().take(max_rows) {
        let row = Value::Array(row.iter().map(cell).collect());
        size += row.to_string().len();
        if size > ROWS_BUDGET && !rows.is_empty() {
            break;
        }
        rows.push(row);
    }
    let returned = rows.len();
    let preview = Preview {
        columns: result.columns.clone(),
        rows: result.rows.iter().take(PREVIEW_ROWS).map(|row| row.iter().map(|v| short(&v.to_string(), PREVIEW_CELL)).collect()).collect(),
    };
    let mut payload = json!({ "columns": result.columns, "rows": rows, "row_count": total, "elapsed_ms": elapsed_ms });
    if returned < total {
        payload["truncated"] = json!(true);
        payload["note"] =
            json!(format!("These are the first {returned} of {total} rows; add a LIMIT, or raise max_rows (up to {MAX_ROWS})."));
    }
    Ok(Answer { payload, summary: plural(total, "row"), preview: Some(preview) })
}

/// By name, then ignoring case, then by id.
pub(crate) fn find_connection<'a>(connections: &'a [ConnectionConfig], name: &str) -> Option<&'a ConnectionConfig> {
    let name = name.trim();
    connections
        .iter()
        .find(|c| c.name == name)
        .or_else(|| connections.iter().find(|c| c.name.eq_ignore_ascii_case(name)))
        .or_else(|| connections.iter().find(|c| c.id.to_string() == name))
}

/// By name, then ignoring case; `schema.table` when no schema is given.
fn find_table<'a>(tables: &'a [TableInfo], name: &str, schema: Option<&str>) -> Option<&'a TableInfo> {
    let in_schema = |t: &TableInfo| schema.is_none_or(|s| t.schema.as_deref() == Some(s));
    tables
        .iter()
        .find(|t| t.name == name && in_schema(t))
        .or_else(|| tables.iter().find(|t| t.name.eq_ignore_ascii_case(name) && in_schema(t)))
        .or_else(|| match (schema, name.split_once('.')) {
            (None, Some((schema, name))) => find_table(tables, name, Some(schema)),
            _ => None,
        })
}

fn describe_connection(config: &ConnectionConfig) -> Value {
    let mut connection = json!({
        "name": config.name,
        "id": config.id.to_string(),
        "engine": config.driver.label(),
        "location": config.subtitle(),
    });
    if config.tag != Tag::None {
        connection["tag"] = json!(config.tag.label());
    }
    if !config.database.is_empty() {
        connection["database"] = json!(config.database);
    }
    if disposable::container_of(config).is_some() {
        let mut about = json!({ "url": disposable::url(config) });
        if let Some(at) = disposable::expires_of(config) {
            about["expires_at"] = json!(rfc3339(at));
        }
        connection["disposable"] = about;
    }
    connection
}

pub(crate) fn names(connections: &[ConnectionConfig]) -> String {
    if connections.is_empty() {
        return "none".into();
    }
    connections.iter().map(|c| format!("\"{}\"", c.name)).collect::<Vec<_>>().join(", ")
}

fn qualified(table: &TableInfo) -> String {
    match &table.schema {
        Some(schema) => format!("{schema}.{}", table.name),
        None => table.name.clone(),
    }
}

fn kind(kind: TableKind) -> &'static str {
    match kind {
        TableKind::Table => "table",
        TableKind::View => "view",
    }
}

/// A value as JSON: numbers stay numbers, long text and blobs are cut.
fn cell(value: &Cell) -> Value {
    match value {
        Cell::Null => Value::Null,
        Cell::Bool(b) => json!(b),
        Cell::Int(n) => json!(n),
        Cell::Float(f) if f.is_finite() => json!(f),
        Cell::Float(f) => json!(f.to_string()),
        Cell::Text(text) => json!(short(text, CELL_LIMIT)),
        Cell::Blob(bytes) => {
            let hex: String = bytes.iter().take(64).map(|b| format!("{b:02x}")).collect();
            match bytes.len() {
                n if n > 64 => json!(format!("0x{hex}… ({n} bytes)")),
                _ => json!(format!("0x{hex}")),
            }
        }
    }
}

/// At most `limit` characters, with an ellipsis when cut.
fn short(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_become_json() {
        assert_eq!(cell(&Cell::Null), Value::Null);
        assert_eq!(cell(&Cell::Int(7)), json!(7));
        assert_eq!(cell(&Cell::Float(f64::NAN)), json!("NaN"));
        assert_eq!(cell(&Cell::Blob(vec![0xde, 0xad])), json!("0xdead"));
        assert_eq!(short("héllo", 2), "hé…");
        assert_eq!(short("hi", 2), "hi");
    }

    #[test]
    fn a_new_database_is_told_plainly() {
        let mut shop = ConnectionConfig::new(Driver::Postgres);
        shop.name = "Shop".into();
        let args = json!({ "engine": "pg", "hours": 72 });
        let told = "A disposable PostgreSQL database for 3 days, with the tables of Shop (no rows)";
        assert_eq!(database_subject(&args, Some(&shop)), told);
        let args = json!({ "engine": "redis", "hours": 9999 });
        assert_eq!(database_subject(&args, None), "A disposable Redis database for 7 days, empty");
        assert_eq!(rfc3339(UNIX_EPOCH + Duration::from_secs(1_796_832_177)), "2026-12-09T16:02:57Z");
    }

    #[test]
    fn tables_are_found_by_name_or_schema() {
        let mut orders = TableInfo::new("orders");
        orders.schema = Some("shop".into());
        let tables = [TableInfo::new("Users"), orders];
        assert_eq!(find_table(&tables, "users", None).map(|t| t.name.as_str()), Some("Users"));
        assert_eq!(find_table(&tables, "shop.orders", None).map(|t| t.name.as_str()), Some("orders"));
        assert!(find_table(&tables, "orders", Some("crm")).is_none());
    }
}
