//! Grid edits for MongoDB (shell calls) and Redis (commands).

use serde_json::Value as Json;
use tm_core::{Dialect, Value};

use crate::{Cell, ChangeSet, EditError, Target};

fn unsupported(reason: impl Into<String>) -> EditError {
    EditError::Unsupported(reason.into())
}

fn is_object_id(text: &str) -> bool {
    text.len() == 24 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A double-quoted string with JSON escapes, which the shell and the Redis
/// command parser both read.
fn quoted(text: &str) -> String {
    Dialect::Redis.literal(&Value::Text(text.to_string()))
}

// MongoDB ---------------------------------------------------------------

/// A value for a field whose sampled type is `ty`: text typed into a date
/// or ObjectId field keeps that type.
fn mongo_literal(value: &Value, ty: &str) -> String {
    match value {
        Value::Text(text) if ty == "date" && !text.trim_end().ends_with(')') => {
            format!("ISODate({})", quoted(text.trim()))
        }
        Value::Text(text) if ty == "objectId" && is_object_id(text.trim()) => {
            format!("ObjectId({})", quoted(text.trim()))
        }
        other => Dialect::Mongo.literal(other),
    }
}

/// The filter that finds a loaded document again: by `_id`. The grid shows
/// ObjectIds as hex, so a hex `_id` matches either form.
fn id_filter(id: &Value) -> String {
    match id {
        Value::Text(text) if is_object_id(text) => {
            let text = quoted(text);
            format!("{{_id: {{$in: [ObjectId({text}), {text}]}}}}")
        }
        other => format!("{{_id: {}}}", Dialect::Mongo.literal(other)),
    }
}

pub(crate) fn mongo(changes: &ChangeSet, target: &Target) -> Result<Vec<String>, EditError> {
    let collection = format!("db.getCollection({})", quoted(&target.table.name));
    let ty = |col: usize| target.types.get(col).map(String::as_str).unwrap_or_default();
    let field = |col: usize| quoted(&target.columns[col]);
    let id_col = target
        .columns
        .iter()
        .position(|c| c == "_id")
        .ok_or_else(|| EditError::MissingKeyColumn("_id".into()))?;
    let mut out = Vec::new();

    for (row, cells) in changes.updates() {
        if cells.contains_key(&id_col) {
            return Err(unsupported("a document's _id can't change; insert a copy and delete the original"));
        }
        let mut set = Vec::new();
        let mut unset = Vec::new();
        for (&col, cell) in cells {
            match cell {
                Cell::Value(value) => set.push(format!("{}: {}", field(col), mongo_literal(value, ty(col)))),
                // DEFAULT means "no such field".
                Cell::Default => unset.push(format!("{}: \"\"", field(col))),
            }
        }
        let mut update = Vec::new();
        if !set.is_empty() {
            update.push(format!("$set: {{{}}}", set.join(", ")));
        }
        if !unset.is_empty() {
            update.push(format!("$unset: {{{}}}", unset.join(", ")));
        }
        out.push(format!(
            "{collection}.updateOne({}, {{{}}})",
            id_filter(&target.rows[row][id_col]),
            update.join(", ")
        ));
    }
    for row in changes.deleted() {
        out.push(format!("{collection}.deleteOne({})", id_filter(&target.rows[row][id_col])));
    }
    for cells in changes.inserted() {
        let fields: Vec<String> = cells
            .iter()
            .enumerate()
            .filter_map(|(col, cell)| match cell {
                Cell::Value(value) => Some(format!("{}: {}", field(col), mongo_literal(value, ty(col)))),
                Cell::Default => None,
            })
            .collect();
        out.push(format!("{collection}.insertOne({{{}}})", fields.join(", ")));
    }
    Ok(out)
}

// Redis -----------------------------------------------------------------

struct Columns {
    key: usize,
    kind: usize,
    ttl: usize,
    size: usize,
    value: usize,
}

fn redis_columns(target: &Target) -> Result<Columns, EditError> {
    let find = |name: &str| {
        target
            .columns
            .iter()
            .position(|c| c == name)
            .ok_or_else(|| EditError::MissingKeyColumn(name.into()))
    };
    Ok(Columns {
        key: find("key")?,
        kind: find("type")?,
        ttl: find("ttl")?,
        size: find("size")?,
        value: find("value")?,
    })
}

fn text_of(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The commands that give `key` the value `text`, for a key of `kind`.
/// Collections are rewritten from JSON: `{"field": "value"}` for hashes,
/// `["a", "b"]` for lists and sets, `{"member": score}` for sorted sets.
/// `existing`: the key is there already, so a collection is cleared first
/// and a string keeps its TTL.
fn write_value(key: &str, kind: &str, text: &str, existing: bool) -> Result<Vec<String>, EditError> {
    let key = quoted(key);
    let json = || -> Result<Json, EditError> {
        serde_json::from_str(text).map_err(|e| unsupported(format!("a {kind} value is JSON ({e})")))
    };
    let scalar = |v: &Json| match v {
        Json::String(s) => quoted(s),
        other => quoted(&other.to_string()),
    };
    let mut out = Vec::new();
    match kind {
        // NX for a new key: never replace one that is already there.
        "string" => out.push(format!("SET {key} {}{}", quoted(text), if existing { " KEEPTTL" } else { " NX" })),
        "hash" | "zset" => {
            let Json::Object(map) = json()? else {
                return Err(unsupported(format!("a {kind} value is a JSON object")));
            };
            if map.is_empty() {
                return Err(unsupported("an empty value would delete the key; delete the row instead"));
            }
            if existing {
                out.push(format!("DEL {key}"));
            }
            let args: Vec<String> = map
                .iter()
                .map(|(member, v)| match kind {
                    "hash" => format!("{} {}", quoted(member), scalar(v)),
                    _ => format!("{} {}", v.as_f64().map(|n| n.to_string()).unwrap_or_else(|| scalar(v)), quoted(member)),
                })
                .collect();
            out.push(format!("{} {key} {}", if kind == "hash" { "HSET" } else { "ZADD" }, args.join(" ")));
        }
        "list" | "set" => {
            let Json::Array(items) = json()? else {
                return Err(unsupported(format!("a {kind} value is a JSON array")));
            };
            if items.is_empty() {
                return Err(unsupported("an empty value would delete the key; delete the row instead"));
            }
            if existing {
                out.push(format!("DEL {key}"));
            }
            let args: Vec<String> = items.iter().map(scalar).collect();
            out.push(format!("{} {key} {}", if kind == "list" { "RPUSH" } else { "SADD" }, args.join(" ")));
        }
        other => return Err(unsupported(format!("{other} values can't be edited in the grid; use commands"))),
    }
    Ok(out)
}

/// `EXPIRE` / `PERSIST` for a TTL cell, in seconds.
fn write_ttl(key: &str, cell: &Cell) -> Result<String, EditError> {
    let key = quoted(key);
    let seconds = match cell {
        Cell::Default | Cell::Value(Value::Null) => return Ok(format!("PERSIST {key}")),
        Cell::Value(Value::Int(n)) => *n as f64,
        Cell::Value(Value::Float(n)) => *n,
        Cell::Value(Value::Text(t)) if t.trim().is_empty() => return Ok(format!("PERSIST {key}")),
        Cell::Value(Value::Text(t)) => t.trim().parse().map_err(|_| unsupported("the TTL is a number of seconds"))?,
        Cell::Value(_) => return Err(unsupported("the TTL is a number of seconds")),
    };
    if seconds <= 0.0 {
        return Err(unsupported("a TTL of 0 or less deletes the key; delete the row instead"));
    }
    Ok(format!("PEXPIRE {key} {}", (seconds * 1000.0).round() as i64))
}

/// A TTL the grid loaded, in seconds (`None`: the key doesn't expire).
fn seconds_of(ttl: &Value) -> Option<f64> {
    match ttl {
        Value::Int(n) if *n > 0 => Some(*n as f64),
        Value::Float(n) if *n > 0.0 => Some(*n),
        _ => None,
    }
}

/// Whether the grid shows the whole value, so writing it back loses nothing.
fn is_complete(kind: &str, size: &Value, preview: &Value) -> bool {
    let size = match size {
        Value::Int(n) => *n as usize,
        _ => return false,
    };
    let preview = text_of(preview);
    match kind {
        "string" => preview.len() >= size,
        "hash" | "zset" => serde_json::from_str::<serde_json::Map<String, Json>>(&preview).is_ok_and(|m| m.len() >= size),
        "list" | "set" => serde_json::from_str::<Vec<Json>>(&preview).is_ok_and(|v| v.len() >= size),
        _ => false,
    }
}

pub(crate) fn redis(changes: &ChangeSet, target: &Target) -> Result<Vec<String>, EditError> {
    let c = redis_columns(target)?;
    let mut out = Vec::new();

    for (row, cells) in changes.updates() {
        let loaded = &target.rows[row];
        let key = text_of(&loaded[c.key]);
        let kind = text_of(&loaded[c.kind]);
        if cells.contains_key(&c.kind) || cells.contains_key(&c.size) {
            return Err(unsupported("type and size come from the value; edit the value instead"));
        }
        // The value first: rewriting a collection drops its TTL.
        if let Some(cell) = cells.get(&c.value) {
            if !is_complete(&kind, &loaded[c.size], &loaded[c.value]) {
                return Err(unsupported(format!(
                    "`{key}` is longer than the preview, so saving it would cut it short; change it with commands"
                )));
            }
            let Cell::Value(value) = cell else {
                return Err(unsupported("a value can't be DEFAULT"));
            };
            out.extend(write_value(&key, &kind, &text_of(value), true)?);
            if kind != "string"
                && !cells.contains_key(&c.ttl)
                && let Some(seconds) = seconds_of(&loaded[c.ttl])
            {
                out.push(format!("PEXPIRE {} {}", quoted(&key), (seconds * 1000.0).round() as i64));
            }
        }
        if let Some(cell) = cells.get(&c.ttl) {
            out.push(write_ttl(&key, cell)?);
        }
        // Last, so the commands above still find the key. RENAMENX never
        // overwrites another key.
        if let Some(cell) = cells.get(&c.key) {
            match cell {
                Cell::Value(Value::Text(name)) if !name.is_empty() => {
                    out.push(format!("RENAMENX {} {}", quoted(&key), quoted(name)));
                }
                _ => return Err(unsupported("a key needs a name")),
            }
        }
    }
    for row in changes.deleted() {
        out.push(format!("DEL {}", quoted(&text_of(&target.rows[row][c.key]))));
    }
    for cells in changes.inserted() {
        let cell = |col: usize| match &cells[col] {
            Cell::Value(v) => Some(v.clone()),
            Cell::Default => None,
        };
        let key = cell(c.key).map(|v| text_of(&v)).filter(|k| !k.is_empty()).ok_or_else(|| unsupported("a new key needs a name"))?;
        let kind = cell(c.kind).map(|v| text_of(&v)).filter(|k| !k.is_empty()).unwrap_or_else(|| "string".into());
        let value = cell(c.value).map(|v| text_of(&v)).unwrap_or_default();
        if kind != "string" && value.is_empty() {
            return Err(unsupported(format!("a new {kind} needs a value")));
        }
        out.extend(write_value(&key, &kind, &value, false)?);
        if let Some(ttl) = cell(c.ttl).filter(|v| !v.is_null()) {
            out.push(write_ttl(&key, &Cell::Value(ttl))?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use tm_core::TableInfo;

    use super::*;

    fn mongo_target<'a>(table: &'a TableInfo, columns: &'a [String], rows: &'a [Vec<Value>], types: &'a [String]) -> Target<'a> {
        Target {
            dialect: Dialect::Mongo,
            table,
            columns,
            primary_key: &[],
            rows,
            types,
        }
    }

    #[test]
    fn mongo_updates_deletes_and_inserts() {
        let table = TableInfo::new("users");
        let columns: Vec<String> = ["_id", "name", "born", "tags"].map(String::from).to_vec();
        let types: Vec<String> = ["objectId", "string", "date", "array"].map(String::from).to_vec();
        let id = "64a1f0c2e4b0a1b2c3d4e5f6";
        let rows = vec![
            vec![Value::from(id), Value::from("Ada"), Value::from("1815-12-10T00:00:00Z"), Value::from("[\"x\"]")],
            vec![Value::Int(7), Value::from("Bob"), Value::Null, Value::Null],
        ];
        let mut changes = ChangeSet::new(2, 4);
        changes.set(0, 1, Cell::Value("Ada \"L\"".into()), Some(&rows[0][1]));
        changes.set(0, 2, Cell::Value("1815-12-11T00:00:00Z".into()), Some(&rows[0][2]));
        changes.set(0, 3, Cell::Default, Some(&rows[0][3]));
        changes.delete(1);
        let new = changes.insert_row().unwrap();
        changes.set(new, 1, Cell::Value("Cy".into()), None);
        changes.set(new, 3, Cell::Value("[1, 2]".into()), None);
        let statements = changes.statements(&mongo_target(&table, &columns, &rows, &types)).unwrap();
        assert_eq!(
            statements,
            vec![
                format!(
                    "db.getCollection(\"users\").updateOne({{_id: {{$in: [ObjectId(\"{id}\"), \"{id}\"]}}}}, \
                     {{$set: {{\"name\": \"Ada \\\"L\\\"\", \"born\": ISODate(\"1815-12-11T00:00:00Z\")}}, $unset: {{\"tags\": \"\"}}}})"
                ),
                "db.getCollection(\"users\").deleteOne({_id: 7})".to_string(),
                "db.getCollection(\"users\").insertOne({\"name\": \"Cy\", \"tags\": [1, 2]})".to_string(),
            ]
        );
        let mut changes = ChangeSet::new(2, 4);
        changes.set(0, 0, Cell::Value("x".into()), Some(&rows[0][0]));
        assert!(changes.statements(&mongo_target(&table, &columns, &rows, &types)).is_err());
    }

    fn redis_target<'a>(table: &'a TableInfo, columns: &'a [String], rows: &'a [Vec<Value>]) -> Target<'a> {
        Target {
            dialect: Dialect::Redis,
            table,
            columns,
            primary_key: &[],
            rows,
            types: &[],
        }
    }

    #[test]
    fn redis_commands_for_keys() {
        let table = TableInfo::new("keys");
        let columns: Vec<String> = ["key", "type", "ttl", "size", "value"].map(String::from).to_vec();
        let rows = vec![
            vec![Value::from("greeting"), Value::from("string"), Value::Null, Value::Int(5), Value::from("hello")],
            vec![Value::from("user:1"), Value::from("hash"), Value::Int(60), Value::Int(1), Value::from("{\"a\": \"1\"}")],
            vec![Value::from("big"), Value::from("list"), Value::Null, Value::Int(500), Value::from("[\"x\"]")],
        ];
        let mut changes = ChangeSet::new(3, 5);
        changes.set(0, 4, Cell::Value("hi there".into()), Some(&rows[0][4]));
        changes.set(0, 0, Cell::Value("greeting:2".into()), Some(&rows[0][0]));
        changes.set(0, 2, Cell::Value(Value::Int(30)), Some(&rows[0][2]));
        changes.set(1, 4, Cell::Value("{\"a\": \"2\", \"b\": 3}".into()), Some(&rows[1][4]));
        changes.delete(2);
        let new = changes.insert_row().unwrap();
        changes.set(new, 0, Cell::Value("fresh".into()), None);
        changes.set(new, 4, Cell::Value("v".into()), None);
        let statements = changes.statements(&redis_target(&table, &columns, &rows)).unwrap();
        assert_eq!(
            statements,
            vec![
                "SET \"greeting\" \"hi there\" KEEPTTL",
                "PEXPIRE \"greeting\" 30000",
                "RENAMENX \"greeting\" \"greeting:2\"",
                "DEL \"user:1\"",
                "HSET \"user:1\" \"a\" \"2\" \"b\" \"3\"",
                "PEXPIRE \"user:1\" 60000",
                "DEL \"big\"",
                "SET \"fresh\" \"v\" NX",
            ]
        );

        // A truncated preview can't be written back.
        let mut changes = ChangeSet::new(3, 5);
        changes.set(2, 4, Cell::Value("[\"y\"]".into()), Some(&rows[2][4]));
        let error = changes.statements(&redis_target(&table, &columns, &rows)).unwrap_err();
        assert!(error.to_string().contains("longer than the preview"), "{error}");
        let mut changes = ChangeSet::new(3, 5);
        changes.set(0, 1, Cell::Value("hash".into()), Some(&rows[0][1]));
        assert!(changes.statements(&redis_target(&table, &columns, &rows)).is_err());
    }
}
