//! Resources: what an agent can read without calling a tool, by
//! `tableminus://` URIs. The saved connections, each connection's schema
//! (a line per table), and a table's structure through a template. Reads
//! are reported to the app as calls.

use serde_json::{Value, json};

use crate::{http::State, tools};

const CONNECTIONS: &str = "tableminus://connections";
const PREFIX: &str = "tableminus://connection/";

/// What a URI names.
#[derive(Debug, PartialEq, Eq)]
enum Resource {
    Connections,
    Schema(String),
    Table(String, String),
}

/// `resources/list`: the connections, and each one's schema.
pub(crate) fn list(state: &State) -> Value {
    let mut resources = vec![json!({
        "uri": CONNECTIONS,
        "name": "connections",
        "title": "Connections",
        "description": "The database connections saved in TableMinus: name, engine, tag and where each points.",
        "mimeType": "application/json",
    })];
    for config in state.host.connections() {
        resources.push(json!({
            "uri": format!("{PREFIX}{}/schema", encode(&config.name)),
            "name": config.name,
            "title": format!("{} schema", config.name),
            "description": format!("Every table and view of {} ({}) with its columns, a line each.", config.name, config.driver.label()),
            "mimeType": "text/plain",
        }));
    }
    json!({ "resources": resources })
}

/// `resources/templates/list`: any connection's schema, a table's structure.
pub(crate) fn templates() -> Value {
    json!({ "resourceTemplates": [
        {
            "uriTemplate": format!("{PREFIX}{{connection}}/schema"),
            "name": "schema",
            "title": "A connection's schema",
            "description": "Every table and view of a saved connection with its columns, a line each.",
            "mimeType": "text/plain",
        },
        {
            "uriTemplate": format!("{PREFIX}{{connection}}/table/{{table}}"),
            "name": "table",
            "title": "A table's structure",
            "description": "A table's or view's columns, indexes, foreign keys and CREATE statement; schema.table works too.",
            "mimeType": "application/json",
        },
    ]})
}

/// `resources/read`.
pub(crate) fn read(state: &State, session: &str, params: &Value) -> Result<Value, (i64, String)> {
    let uri = params.get("uri").and_then(Value::as_str).ok_or((-32602, "Missing the resource's uri".to_string()))?;
    let not_found = || (-32002, format!("Resource not found: {uri}"));
    let resource = parse(uri).ok_or_else(not_found)?;
    let (tool, args, mime) = match &resource {
        Resource::Connections => ("list_connections", json!({}), "application/json"),
        Resource::Schema(connection) => ("read_schema", json!({ "connection": connection }), "text/plain"),
        Resource::Table(connection, table) => {
            ("describe_table", json!({ "connection": connection, "table": table }), "application/json")
        }
    };
    if let Some(name) = args.get("connection").and_then(Value::as_str) {
        let connections = state.host.connections();
        if tools::find_connection(&connections, name).is_none() {
            return Err((-32002, format!("No connection is named \"{name}\". Saved: {}.", tools::names(&connections))));
        }
    }
    let answer = tools::perform(state, session, tool, &args).map_err(|message| (-32603, message))?;
    let text = match answer.payload {
        Value::String(text) => text,
        payload => serde_json::to_string_pretty(&payload).unwrap_or_default(),
    };
    Ok(json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] }))
}

fn parse(uri: &str) -> Option<Resource> {
    if uri == CONNECTIONS {
        return Some(Resource::Connections);
    }
    let rest = uri.strip_prefix(PREFIX)?;
    let (connection, rest) = rest.split_once('/')?;
    let connection = decode(connection)?;
    match rest.split_once('/') {
        None if rest == "schema" => Some(Resource::Schema(connection)),
        Some(("table", table)) if !table.is_empty() => Some(Resource::Table(connection, decode(table)?)),
        _ => None,
    }
}

/// A name as one segment of a URI: all but the unreserved characters
/// percent-encoded.
pub(crate) fn encode(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_name_connections_and_tables() {
        assert_eq!(parse("tableminus://connections"), Some(Resource::Connections));
        let uri = format!("{PREFIX}{}/schema", encode("Shop (prod)/eu"));
        assert_eq!(uri, "tableminus://connection/Shop%20%28prod%29%2Feu/schema");
        assert_eq!(parse(&uri), Some(Resource::Schema("Shop (prod)/eu".into())));
        assert_eq!(
            parse("tableminus://connection/Shop/table/sales.orders"),
            Some(Resource::Table("Shop".into(), "sales.orders".into()))
        );
        assert_eq!(parse("tableminus://connection/Shop/table/"), None);
        assert_eq!(parse("tableminus://connection/Shop/rows"), None);
        assert_eq!(parse("tableminus://connection/Sh%zz/schema"), None);
    }
}
