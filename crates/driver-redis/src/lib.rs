//! Redis and Valkey driver (they speak the same protocol).
//!
//! The sidebar shows one table, `keys`: every key with its type, TTL, size
//! and a preview of its value. The filter box takes a key pattern such as
//! `user:*`. The editor runs Redis commands, one per line.

use std::{sync::Mutex, time::Duration, time::Instant};

use anyhow::{Context as _, Result, bail};
use redis::{Connection, Value as Reply};
use tm_core::{ColumnInfo, ConnectionConfig, Database, Dialect, QueryResult, TableInfo, Value};

/// SCAN stops after this many matching keys; pages are sorted within them.
const MAX_KEYS: usize = 100_000;
/// Members shown in the preview of a hash, list, set or sorted set.
const PREVIEW_ITEMS: isize = 20;
const PREVIEW_CHARS: usize = 500;

pub const KEYS_TABLE: &str = "keys";

pub struct Redis {
    conn: Mutex<Connection>,
}

impl Redis {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let scheme = if config.flag("tls") { "rediss" } else { "redis" };
        let auth = match (config.user.is_empty(), config.password.is_empty()) {
            (true, true) => String::new(),
            (true, false) => format!(":{}@", encode(&config.password)),
            (false, _) => format!("{}:{}@", encode(&config.user), encode(&config.password)),
        };
        let host = if config.host.is_empty() { "127.0.0.1" } else { &config.host };
        let port = if config.port == 0 { 6379 } else { config.port };
        let db: u32 = match config.database.trim() {
            "" => 0,
            db => db.parse().context("the database must be a number, such as 0")?,
        };
        let url = match config.option("socket") {
            "" => format!("{scheme}://{auth}{host}:{port}/{db}"),
            socket => {
                let mut url = format!("redis+unix://{socket}?db={db}");
                if !config.user.is_empty() {
                    url.push_str(&format!("&user={}", encode(&config.user)));
                }
                if !config.password.is_empty() {
                    url.push_str(&format!("&pass={}", encode(&config.password)));
                }
                url
            }
        };
        let client = redis::Client::open(url)?;
        let conn = client
            .get_connection_with_timeout(Duration::from_secs(10))
            .context("connecting")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Keys matching `pattern`, sorted, up to [`MAX_KEYS`].
    fn keys(&self, conn: &mut Connection, pattern: &str) -> Result<Vec<String>> {
        let mut cursor: u64 = 0;
        let mut keys = std::collections::BTreeSet::new();
        loop {
            let (next, batch): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(1000)
                .query(conn)?;
            keys.extend(batch);
            cursor = next;
            if cursor == 0 || keys.len() >= MAX_KEYS {
                break;
            }
        }
        Ok(keys.into_iter().take(MAX_KEYS).collect())
    }
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The key pattern from the filter box: empty means every key.
fn pattern(filter: Option<&str>) -> String {
    match filter.map(str::trim).filter(|f| !f.is_empty()) {
        Some(pattern) => pattern.trim_matches(['\'', '"']).to_string(),
        None => "*".into(),
    }
}

/// Split a command line like a shell: spaces separate, quotes group, and
/// inside double quotes `\n`, `\"`, `\\`, `\xHH` and `\uHHHH` escape.
pub fn parse_args(line: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut chars = line.trim().chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut arg = String::new();
        while let Some(&c) = chars.peek() {
            match c {
                c if c.is_whitespace() => break,
                '"' | '\'' => {
                    chars.next();
                    let quote = c;
                    loop {
                        match chars.next() {
                            None => bail!("unterminated {quote} quote"),
                            Some(c) if c == quote => break,
                            Some('\\') if quote == '"' => match chars.next() {
                                Some('n') => arg.push('\n'),
                                Some('t') => arg.push('\t'),
                                Some('r') => arg.push('\r'),
                                Some(escape @ ('x' | 'u')) => {
                                    let digits = if escape == 'x' { 2 } else { 4 };
                                    let hex: String = (0..digits).filter_map(|_| chars.next()).collect();
                                    let code = u32::from_str_radix(&hex, 16)
                                        .ok()
                                        .and_then(char::from_u32)
                                        .ok_or_else(|| anyhow::anyhow!("bad \\{escape} escape"))?;
                                    arg.push(code);
                                }
                                Some(other) => arg.push(other),
                                None => bail!("unterminated \" quote"),
                            },
                            Some(c) => arg.push(c),
                        }
                    }
                }
                c => {
                    arg.push(c);
                    chars.next();
                }
            }
        }
        args.push(arg);
    }
    Ok(args)
}

fn bytes_value(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => Value::Text(text.to_string()),
        Err(_) => Value::Blob(bytes.to_vec()),
    }
}

/// A reply as one cell.
fn scalar(reply: &Reply) -> Value {
    match reply {
        Reply::Nil => Value::Null,
        Reply::Int(n) => Value::Int(*n),
        Reply::BulkString(bytes) => bytes_value(bytes),
        Reply::SimpleString(text) => Value::Text(text.clone()),
        Reply::Okay => Value::from("OK"),
        Reply::Double(f) => Value::Float(*f),
        Reply::Boolean(b) => Value::Bool(*b),
        Reply::VerbatimString { text, .. } => Value::Text(text.clone()),
        Reply::Attribute { data, .. } => scalar(data),
        other => Value::Text(text(other)),
    }
}

/// A reply as JSON-like text, for nested values.
fn text(reply: &Reply) -> String {
    match reply {
        Reply::Array(items) | Reply::Set(items) => {
            format!("[{}]", items.iter().map(text).collect::<Vec<_>>().join(", "))
        }
        Reply::Map(pairs) => format!(
            "{{{}}}",
            pairs
                .iter()
                .map(|(k, v)| format!("{}: {}", text(k), text(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Reply::BulkString(bytes) => match std::str::from_utf8(bytes) {
            Ok(s) => format!("{s:?}"),
            Err(_) => format!("<{} bytes>", bytes.len()),
        },
        Reply::Nil => "nil".into(),
        other => scalar(other).to_string(),
    }
}

/// Commands whose flat array replies are field / value pairs.
fn pairs_columns(command: &str) -> Option<[&'static str; 2]> {
    match command {
        "HGETALL" | "HRANDFIELD" => Some(["field", "value"]),
        "CONFIG" => Some(["parameter", "value"]),
        "ZRANGE" | "ZREVRANGE" | "ZRANGEBYSCORE" | "ZREVRANGEBYSCORE" | "ZPOPMIN" | "ZPOPMAX" => {
            Some(["member", "score"])
        }
        _ => None,
    }
}

/// Lay a reply out as a grid.
pub fn reply_to_result(args: &[String], reply: &Reply) -> QueryResult {
    let command = args.first().map(|c| c.to_ascii_uppercase()).unwrap_or_default();
    let with_scores = args.iter().any(|a| a.eq_ignore_ascii_case("WITHSCORES"));
    let table = |columns: &[&str], rows: Vec<Vec<Value>>| QueryResult {
        columns: columns.iter().map(|c| c.to_string()).collect(),
        rows,
        ..Default::default()
    };
    match reply {
        Reply::Map(pairs) => table(&["key", "value"], pairs.iter().map(|(k, v)| vec![scalar(k), scalar(v)]).collect()),
        Reply::Array(items) | Reply::Set(items) => {
            // SCAN-style replies: a cursor, then the items.
            if command.ends_with("SCAN")
                && let [cursor, Reply::Array(found)] = items.as_slice()
            {
                let mut result = if command == "SCAN" || command == "SSCAN" {
                    table(&["item"], found.iter().map(|v| vec![scalar(v)]).collect())
                } else {
                    let columns = if command == "ZSCAN" { ["member", "score"] } else { ["field", "value"] };
                    table(&columns, found.chunks(2).map(|p| p.iter().map(scalar).collect()).collect())
                };
                result.columns.push(format!("next cursor: {}", text(cursor).trim_matches('"')));
                for row in &mut result.rows {
                    row.push(Value::Null);
                }
                return result;
            }
            let paired = pairs_columns(&command).filter(|_| {
                (command.starts_with('Z') && with_scores) || (!command.starts_with('Z') && command != "HRANDFIELD")
                    || (command == "HRANDFIELD" && args.iter().any(|a| a.eq_ignore_ascii_case("WITHVALUES")))
            });
            if let Some(columns) = paired
                && items.len() % 2 == 0
            {
                return table(&columns, items.chunks(2).map(|p| p.iter().map(scalar).collect()).collect());
            }
            table(
                &["#", "value"],
                items
                    .iter()
                    .enumerate()
                    .map(|(ix, v)| vec![Value::Int(ix as i64 + 1), scalar(v)])
                    .collect(),
            )
        }
        Reply::ServerError(_) => unreachable!("errors are returned as Err"),
        other => table(&["value"], vec![vec![scalar(other)]]),
    }
}

impl Database for Redis {
    fn dialect(&self) -> Dialect {
        Dialect::Redis
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        Ok(vec![TableInfo::new(KEYS_TABLE)])
    }

    fn columns(&self, _: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let column = |name: &str, data_type: &str| ColumnInfo {
            name: name.into(),
            data_type: data_type.into(),
            nullable: name == "ttl",
            default: None,
            primary_key: name == "key",
            comment: None,
            ..Default::default()
        };
        Ok(vec![
            column("key", "string"),
            column("type", "string"),
            column("ttl", "seconds"),
            column("size", "integer"),
            column("value", "preview"),
        ])
    }

    fn execute(&self, text: &str) -> Result<QueryResult> {
        let mut conn = self.conn.lock().unwrap();
        let started = Instant::now();
        let mut last = QueryResult::default();
        for range in tm_sql::split(text, Dialect::Redis) {
            let args = parse_args(&text[range])?;
            let Some((name, rest)) = args.split_first() else {
                continue;
            };
            let reply: Reply = redis::cmd(name).arg(rest).query(&mut *conn)?;
            last = reply_to_result(&args, &reply);
        }
        last.elapsed = started.elapsed();
        Ok(last)
    }

    /// The grid's commands, one by one; the first failure stops the rest.
    /// `SET … NX` and `RENAMENX` that find the name taken count as failures.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut conn = self.conn.lock().unwrap();
        let mut changed = 0;
        for (ix, statement) in statements.iter().enumerate() {
            let args = parse_args(statement)?;
            let Some((name, rest)) = args.split_first() else {
                continue;
            };
            let done = |reason: String| {
                anyhow::anyhow!("{statement}: {reason} ({ix} of {} commands had already run)", statements.len())
            };
            // As redis-cli puts it: `WRONGTYPE Operation against a key …`.
            let reply: Reply = redis::cmd(name).arg(rest).query(&mut *conn).map_err(|e| match server_error(&e) {
                Some(said) => done(format!("{} {said}", said.code.as_deref().unwrap_or_default())),
                None => done(e.to_string()),
            })?;
            match (name.to_ascii_uppercase().as_str(), &reply) {
                ("SET", Reply::Nil) => return Err(done(format!("key {} already exists", rest[0]))),
                ("RENAMENX", Reply::Int(0)) => return Err(done(format!("key {} already exists", rest[1]))),
                _ => {}
            }
            if matches!(name.to_ascii_uppercase().as_str(), "SET" | "DEL" | "RENAMENX") {
                changed += 1;
            }
        }
        Ok(changed)
    }

    fn edits_are_atomic(&self) -> bool {
        false
    }

    fn databases(&self) -> Result<Vec<String>> {
        let mut conn = self.conn.lock().unwrap();
        // Managed services often hide CONFIG; 16 is the default.
        let count: usize = redis::cmd("CONFIG")
            .arg("GET")
            .arg("databases")
            .query::<Vec<String>>(&mut *conn)
            .ok()
            .and_then(|pair| pair.get(1).and_then(|n| n.parse().ok()))
            .unwrap_or(16);
        Ok((0..count).map(|n| n.to_string()).collect())
    }

    fn stats(&self, table: &TableInfo) -> Result<tm_core::TableStats> {
        Ok(tm_core::TableStats {
            rows: Some(self.count(table, None)?),
            ..Default::default()
        })
    }

    fn count(&self, _: &TableInfo, filter: Option<&str>) -> Result<u64> {
        let mut conn = self.conn.lock().unwrap();
        let pattern = pattern(filter);
        if pattern == "*" {
            return Ok(redis::cmd("DBSIZE").query(&mut *conn)?);
        }
        Ok(self.keys(&mut conn, &pattern)?.len() as u64)
    }

    fn page(
        &self,
        _: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        let started = Instant::now();
        let mut conn = self.conn.lock().unwrap();
        let mut keys = self.keys(&mut conn, &pattern(filter))?;
        if order_by.is_some_and(|(column, ascending)| column == "key" && !ascending) {
            keys.reverse();
        }
        let keys: Vec<String> = keys.into_iter().skip(offset).take(limit).collect();

        // Types and TTLs in one round trip, then values by type in another.
        let mut pipe = redis::pipe();
        for key in &keys {
            pipe.cmd("TYPE").arg(key).cmd("PTTL").arg(key);
        }
        let meta: Vec<Reply> = pipe.query(&mut *conn)?;
        let mut pipe = redis::pipe();
        let types: Vec<String> = meta
            .chunks(2)
            .map(|pair| match &pair[0] {
                Reply::SimpleString(t) => t.clone(),
                Reply::Okay => "ok".into(),
                other => scalar(other).to_string(),
            })
            .collect();
        for (key, kind) in keys.iter().zip(&types) {
            match kind.as_str() {
                "string" => pipe.cmd("STRLEN").arg(key).cmd("GETRANGE").arg(key).arg(0).arg(PREVIEW_CHARS as i64),
                "hash" => pipe.cmd("HLEN").arg(key).cmd("HSCAN").arg(key).arg(0).arg("COUNT").arg(PREVIEW_ITEMS),
                "list" => pipe.cmd("LLEN").arg(key).cmd("LRANGE").arg(key).arg(0).arg(PREVIEW_ITEMS - 1),
                "set" => pipe.cmd("SCARD").arg(key).cmd("SSCAN").arg(key).arg(0).arg("COUNT").arg(PREVIEW_ITEMS),
                "zset" => pipe
                    .cmd("ZCARD")
                    .arg(key)
                    .cmd("ZRANGE")
                    .arg(key)
                    .arg(0)
                    .arg(PREVIEW_ITEMS - 1)
                    .arg("WITHSCORES"),
                "stream" => pipe.cmd("XLEN").arg(key).cmd("XREVRANGE").arg(key).arg("+").arg("-").arg("COUNT").arg(5),
                // Modules (ReJSON, time series…): no preview.
                _ => pipe.cmd("MEMORY").arg("USAGE").arg(key).cmd("ECHO").arg(""),
            };
        }
        let values: Vec<Reply> = if keys.is_empty() { vec![] } else { pipe.query(&mut *conn)? };

        let rows = keys
            .iter()
            .enumerate()
            .map(|(ix, key)| {
                // Whole seconds, as `TTL` shows them; rounded up, so a key
                // about to expire doesn't read 0.
                let ttl = match &meta[ix * 2 + 1] {
                    Reply::Int(ms) if *ms >= 0 => Value::Int((*ms + 999) / 1000),
                    _ => Value::Null,
                };
                let size = scalar(&values[ix * 2]);
                let preview = match (types[ix].as_str(), &values[ix * 2 + 1]) {
                    ("string", reply) => scalar(reply),
                    ("hash" | "set", Reply::Array(scan)) if scan.len() == 2 => {
                        let items = match &scan[1] {
                            Reply::Array(items) => items.as_slice(),
                            _ => &[],
                        };
                        Value::Text(if types[ix] == "hash" {
                            text(&Reply::Map(
                                items.chunks(2).filter(|p| p.len() == 2).map(|p| (p[0].clone(), p[1].clone())).collect(),
                            ))
                        } else {
                            text(&Reply::Array(items.to_vec()))
                        })
                    }
                    ("zset", Reply::Array(items)) => Value::Text(text(&Reply::Map(
                        items.chunks(2).filter(|p| p.len() == 2).map(|p| (p[0].clone(), p[1].clone())).collect(),
                    ))),
                    (_, Reply::BulkString(b)) if b.is_empty() => Value::Null,
                    (_, reply) => Value::Text(text(reply)),
                };
                vec![Value::Text(key.clone()), Value::Text(types[ix].clone()), ttl, size, preview]
            })
            .collect();
        Ok(QueryResult {
            columns: ["key", "type", "ttl", "size", "value"].map(String::from).to_vec(),
            rows,
            affected: None,
            elapsed: started.elapsed(),
        })
    }
}

/// What the server said, where `err` is a refusal from it: `ERR unknown
/// command 'FOO'` as its code and message, not the driver's
/// `ResponseError: unknown command 'FOO'`.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    let err = err.downcast_ref::<redis::RedisError>()?;
    if !matches!(err.kind(), redis::ErrorKind::Server(_) | redis::ErrorKind::Extension) {
        return None;
    }
    let code = err.code()?;
    Some(tm_core::ServerError {
        message: err.detail().unwrap_or(code).to_string(),
        code: Some(code.to_string()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_error_reads_as_it_said_it() {
        let said = redis::make_extension_error("WRONGTYPE".into(), Some("Operation against a key".into()));
        let err = anyhow::Error::new(said);
        let said = err.chain().find_map(server_error).expect("a server's error");
        assert_eq!((said.message.as_str(), said.code.as_deref()), ("Operation against a key", Some("WRONGTYPE")));
        assert!(server_error(&*anyhow::anyhow!("not one")).is_none());
    }

    #[test]
    fn parses_command_lines() {
        assert_eq!(parse_args(r#"SET "my key" 'it''s' "a\"b\n""#).unwrap(), vec!["SET", "my key", "its", "a\"b\n"]);
        assert_eq!(parse_args("  GET   a  ").unwrap(), vec!["GET", "a"]);
        assert!(parse_args("GET \"open").is_err());
    }

    #[test]
    fn lays_out_replies() {
        let args = |line: &str| parse_args(line).unwrap();
        let bulk = |s: &str| Reply::BulkString(s.as_bytes().to_vec());
        let result = reply_to_result(&args("HGETALL h"), &Reply::Array(vec![bulk("a"), bulk("1"), bulk("b"), bulk("2")]));
        assert_eq!(result.columns, vec!["field", "value"]);
        assert_eq!(result.rows[1], vec![Value::from("b"), Value::from("2")]);
        let result = reply_to_result(&args("LRANGE l 0 -1"), &Reply::Array(vec![bulk("x"), bulk("y")]));
        assert_eq!(result.rows[1], vec![Value::Int(2), Value::from("y")]);
        let result = reply_to_result(&args("ZRANGE z 0 -1"), &Reply::Array(vec![bulk("x"), bulk("y")]));
        assert_eq!(result.columns, vec!["#", "value"], "no WITHSCORES: plain members");
        let result = reply_to_result(&args("GET missing"), &Reply::Nil);
        assert_eq!(result.rows, vec![vec![Value::Null]]);
        let result = reply_to_result(&args("SCAN 0"), &Reply::Array(vec![bulk("17"), Reply::Array(vec![bulk("k1")])]));
        assert_eq!(result.columns, vec!["item", "next cursor: 17"]);
    }

    /// Runs against a server when `TM_TEST_REDIS` holds a URL such as
    /// `redis://127.0.0.1:6379/0` (Redis or Valkey).
    #[test]
    fn round_trip_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_REDIS").ok() else {
            return;
        };
        for url in url.split(',') {
            let config = ConnectionConfig::from_url(url).unwrap();
            let db = Redis::connect(&config).unwrap();
            db.execute(
                "FLUSHDB\nSET tm:str \"hello world\"\nEXPIRE tm:str 100\nHSET tm:hash a 1 b 2\n\
                 RPUSH tm:list x y z\nSADD tm:set m\nZADD tm:zset 1 one 2 two\nXADD tm:stream * f v\nSET other 1",
            )
            .unwrap();
            let table = TableInfo::new(KEYS_TABLE);
            assert_eq!(db.count(&table, None).unwrap(), 7);
            assert_eq!(db.count(&table, Some("tm:*")).unwrap(), 6);
            let page = db.page(&table, Some("tm:*"), None, 10, 0).unwrap();
            let row = |key: &str| page.rows.iter().find(|r| r[0] == Value::from(key)).unwrap().clone();
            assert_eq!(row("tm:str")[1], Value::from("string"));
            assert!(matches!(row("tm:str")[2], Value::Int(t) if t > 90 && t <= 100), "{:?}", row("tm:str")[2]);
            assert_eq!(row("tm:str")[4], Value::from("hello world"));
            assert_eq!(row("tm:hash")[3], Value::Int(2));
            assert_eq!(row("tm:hash")[4], Value::from("{\"a\": \"1\", \"b\": \"2\"}"));
            assert_eq!(row("tm:list")[4], Value::from("[\"x\", \"y\", \"z\"]"));
            assert_eq!(row("tm:zset")[4], Value::from("{\"one\": \"1\", \"two\": \"2\"}"));
            assert_eq!(row("tm:stream")[1], Value::from("stream"));
            assert_eq!(row("tm:list")[2], Value::Null);
            // Paging is stable: keys are sorted.
            let second = db.page(&table, Some("tm:*"), None, 2, 2).unwrap();
            assert_eq!(second.rows[0][0], page.rows[2][0]);

            let result = db.execute("HGETALL tm:hash").unwrap();
            assert_eq!(result.columns, vec!["field", "value"]);
            assert!(db.execute("NOSUCHCOMMAND").is_err());

            // Grid edits: commands with escapes, stopping at a taken name.
            db.execute_in_transaction(&[
                "SET \"tm:str\" \"tab\\there \\u00e9\" KEEPTTL".into(),
                "RENAMENX \"tm:str\" \"tm:renamed\"".into(),
            ])
            .unwrap();
            assert_eq!(db.execute("GET tm:renamed").unwrap().rows[0][0], Value::from("tab\there é"));
            let taken = db.execute_in_transaction(&["SET \"other\" \"x\" NX".into(), "DEL \"tm:set\"".into()]);
            assert!(taken.unwrap_err().to_string().contains("already exists"));
            assert_eq!(db.count(&table, Some("tm:set")).unwrap(), 1, "stopped before DEL");
            assert!(db.databases().unwrap().len() >= 16);
            db.execute("FLUSHDB").unwrap();
        }
    }
}
