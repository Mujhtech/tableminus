//! Snowflake driver, over the Snowflake SQL API (`/api/v2/statements`).
//!
//! Sign-in is with a token as the password: a programmatic access token
//! (Snowsight → your profile → Programmatic access tokens) or an OAuth token.
//! Grid edits commit as one BEGIN … COMMIT request.

use std::{
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value as Json, json};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, ForeignKey, IndexInfo, ObjectInfo, ObjectKind, QueryResult,
    TableInfo, TableKind, TableStats, Value,
};
use tm_http::{Http, encode, truncate};

/// Rows a statement returns at most.
const MAX_ROWS: usize = 5000;

pub struct Snowflake {
    http: Http,
    base: String,
    token: String,
    database: String,
    schema: String,
    warehouse: String,
    role: String,
    running: Mutex<Option<String>>,
}

/// `xy12345.us-east-1` or `myorg-myaccount` → its API host.
pub fn account_url(account: &str) -> String {
    let account = account.trim().trim_start_matches("https://").trim_end_matches('/');
    if account.ends_with(".snowflakecomputing.com") {
        return format!("https://{account}");
    }
    // Underscores in account names aren't valid in host names.
    format!("https://{}.snowflakecomputing.com", account.to_lowercase().replace('_', "-"))
}

impl Snowflake {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        if config.host.trim().is_empty() {
            bail!("set the account identifier, such as myorg-myaccount");
        }
        if config.password.is_empty() {
            bail!("set a programmatic access token or OAuth token as the token");
        }
        let db = Self::new(
            &account_url(&config.host),
            &config.password,
            &config.database,
            config.option("schema"),
            config.option("warehouse"),
            config.option("role"),
        );
        db.statement("SELECT 1", 1, MAX_ROWS)?;
        Ok(db)
    }

    pub fn new(base: &str, token: &str, database: &str, schema: &str, warehouse: &str, role: &str) -> Self {
        Self {
            http: Http::new(),
            base: base.trim_end_matches('/').into(),
            token: token.into(),
            database: database.trim().into(),
            schema: schema.trim().into(),
            warehouse: warehouse.trim().into(),
            role: role.trim().into(),
            running: Mutex::new(None),
        }
    }

    fn headers(&self) -> [(&'static str, String); 2] {
        [("Authorization", format!("Bearer {}", self.token)), ("Accept", "application/json".into())]
    }

    fn get(&self, path: &str) -> Result<tm_http::Response> {
        let headers = self.headers();
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.http.get(&format!("{}{path}", self.base), &headers)
    }

    /// Wait for a statement and return its finished response.
    fn finish(&self, mut response: tm_http::Response) -> Result<Json> {
        let mut wait = Duration::from_millis(200);
        loop {
            let body = response.json().ok();
            match response.status {
                200 => return body.ok_or_else(|| anyhow!("Snowflake sent a response that isn't JSON")),
                202 => {
                    let handle = body
                        .as_ref()
                        .and_then(|b| b["statementHandle"].as_str())
                        .ok_or_else(|| anyhow!("Snowflake accepted the statement without a handle"))?
                        .to_string();
                    *self.running.lock().unwrap() = Some(handle.clone());
                    thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_secs(2));
                    response = self.get(&format!("/api/v2/statements/{}", encode(&handle)))?;
                }
                429 => bail!("Snowflake is limiting requests; try again in a moment"),
                status => {
                    let message = body
                        .as_ref()
                        .and_then(|b| b["message"].as_str().map(String::from))
                        .unwrap_or_else(|| format!("HTTP {status}: {}", truncate(&response.text, 500)));
                    bail!("{message}");
                }
            }
        }
    }

    /// Run `count` statements sent as one request; one result each.
    fn statement(&self, sql: &str, count: usize, max_rows: usize) -> Result<Vec<QueryResult>> {
        let started = Instant::now();
        let mut body = json!({
            "statement": sql,
            "timeout": 3600,
            "parameters": { "MULTI_STATEMENT_COUNT": count.to_string() },
        });
        for (key, value) in [
            ("database", &self.database),
            ("schema", &self.schema),
            ("warehouse", &self.warehouse),
            ("role", &self.role),
        ] {
            if !value.is_empty() {
                body[key] = json!(value);
            }
        }
        let headers = self.headers();
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let response = self
            .http
            .post_json(&format!("{}/api/v2/statements", self.base), &headers, &body)?;
        let outcome = (|| {
            let first = self.finish(response)?;
            // Several statements: the response lists a handle for each.
            let handles: Vec<String> = first["statementHandles"]
                .as_array()
                .map(|h| h.iter().filter_map(|h| h.as_str().map(String::from)).collect())
                .unwrap_or_default();
            if handles.is_empty() {
                return Ok(vec![self.result(&first, max_rows)?]);
            }
            handles
                .iter()
                .map(|handle| {
                    let response = self.get(&format!("/api/v2/statements/{}", encode(handle)))?;
                    self.result(&self.finish(response)?, max_rows)
                })
                .collect::<Result<Vec<_>>>()
        })();
        *self.running.lock().unwrap() = None;
        let mut results = outcome?;
        for result in &mut results {
            result.elapsed = started.elapsed();
        }
        Ok(results)
    }

    /// A finished statement's rows, reading further partitions as needed.
    fn result(&self, body: &Json, max_rows: usize) -> Result<QueryResult> {
        let meta = &body["resultSetMetaData"];
        let types: Vec<Json> = meta["rowType"].as_array().cloned().unwrap_or_default();
        let stats = &body["stats"];
        if stats.is_object() {
            let affected = ["numRowsInserted", "numRowsUpdated", "numRowsDeleted"]
                .iter()
                .filter_map(|k| stats[*k].as_u64())
                .sum();
            return Ok(QueryResult {
                affected: Some(affected),
                ..Default::default()
            });
        }
        let mut rows = decode_rows(&body["data"], &types, max_rows);
        let partitions = meta["partitionInfo"].as_array().map(Vec::len).unwrap_or(1);
        let handle = body["statementHandle"].as_str().unwrap_or_default();
        for partition in 1..partitions {
            if rows.len() >= max_rows {
                break;
            }
            let response = self.get(&format!("/api/v2/statements/{}?partition={partition}", encode(handle)))?;
            let part = self.finish(response)?;
            rows.extend(decode_rows(&part["data"], &types, max_rows - rows.len()));
        }
        Ok(QueryResult {
            columns: types.iter().map(|t| t["name"].as_str().unwrap_or_default().to_string()).collect(),
            rows,
            ..Default::default()
        })
    }

    fn query(&self, sql: &str) -> Result<QueryResult> {
        Ok(self.statement(sql, 1, MAX_ROWS)?.pop().unwrap_or_default())
    }

    /// Rows as text, by column name (SHOW commands' columns vary by release).
    fn named_rows(&self, sql: &str) -> Result<Vec<std::collections::HashMap<String, String>>> {
        let result = self.query(sql)?;
        Ok(result
            .rows
            .into_iter()
            .map(|row| {
                result
                    .columns
                    .iter()
                    .map(|c| c.to_lowercase())
                    .zip(row.into_iter().map(|v| if v.is_null() { String::new() } else { v.to_string() }))
                    .collect()
            })
            .collect())
    }

    /// Whether `schema` is the one the connection uses (PUBLIC by default).
    fn is_default_schema(&self, schema: &str) -> bool {
        let default = if self.schema.is_empty() { "PUBLIC" } else { &self.schema };
        schema.eq_ignore_ascii_case(default)
    }

    fn schema_of(&self, table: &TableInfo) -> String {
        match &table.schema {
            Some(schema) => schema.clone(),
            None if self.schema.is_empty() => "PUBLIC".into(),
            None => self.schema.to_uppercase(),
        }
    }
}

fn decode_rows(data: &Json, types: &[Json], max: usize) -> Vec<Vec<Value>> {
    data.as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .take(max)
        .map(|row| {
            let cells = row.as_array().map(Vec::as_slice).unwrap_or_default();
            types.iter().zip(cells).map(|(ty, cell)| value(ty, cell)).collect()
        })
        .collect()
}

/// `"1767323045.123000000"` → seconds and nanoseconds.
fn seconds(text: &str) -> Option<(i64, u32)> {
    let (secs, frac) = text.split_once('.').unwrap_or((text, ""));
    let secs: i64 = secs.parse().ok()?;
    let nanos: u32 = format!("{frac:0<9}")[..9].parse().ok()?;
    // Negative times: "-1.5" means 1.5 seconds before.
    Some(if text.starts_with('-') && nanos > 0 { (secs - 1, 1_000_000_000 - nanos) } else { (secs, nanos) })
}

/// A cell of the `jsonv2` format, which sends every value as a string.
pub fn value(ty: &Json, cell: &Json) -> Value {
    let Some(text) = cell.as_str() else {
        return if cell.is_null() { Value::Null } else { Value::Text(cell.to_string()) };
    };
    let scale = ty["scale"].as_i64().unwrap_or(0) as usize;
    let parsed = match ty["type"].as_str().unwrap_or_default() {
        "fixed" if scale == 0 => text.parse().ok().map(Value::Int),
        "real" => text.parse().ok().map(Value::Float),
        "boolean" => Some(Value::Bool(text == "true" || text == "1")),
        "binary" => (0..text.len())
            .step_by(2)
            .map(|i| text.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()))
            .collect::<Option<Vec<u8>>>()
            .map(Value::Blob),
        // Days since the epoch.
        "date" => text.parse().ok().map(|days| Value::Text(tm_core::time::date(days))),
        // Seconds since midnight.
        "time" => seconds(text).map(|(s, n)| Value::Text(tm_core::time::time_of_day(s * 1_000_000_000 + n as i64, scale))),
        "timestamp_ntz" => seconds(text).map(|(s, n)| Value::Text(tm_core::time::timestamp(s, n, scale))),
        "timestamp_ltz" => seconds(text).map(|(s, n)| Value::Text(format!("{} UTC", tm_core::time::timestamp(s, n, scale)))),
        // "seconds offset", the offset in minutes plus 1440.
        "timestamp_tz" => text.split_once(' ').and_then(|(time, offset)| {
            let (s, n) = seconds(time)?;
            let minutes = offset.parse::<i64>().ok()? - 1440;
            let sign = if minutes < 0 { '-' } else { '+' };
            let local = tm_core::time::timestamp(s + minutes * 60, n, scale);
            Some(Value::Text(format!("{local} {sign}{:02}:{:02}", minutes.abs() / 60, minutes.abs() % 60)))
        }),
        _ => None,
    };
    parsed.unwrap_or_else(|| Value::Text(text.to_string()))
}

impl Database for Snowflake {
    fn dialect(&self) -> Dialect {
        Dialect::Snowflake
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        if self.database.is_empty() {
            bail!("set a database to list its tables");
        }
        let rows = self.query(
            "SELECT table_schema, table_name, table_type FROM information_schema.tables \
             WHERE table_schema <> 'INFORMATION_SCHEMA' ORDER BY table_schema, table_type = 'VIEW', table_name",
        )?;
        let mut tables: Vec<TableInfo> = rows
            .rows
            .into_iter()
            .map(|row| {
                let text = |v: &Value| v.to_string();
                let schema = text(&row[0]);
                TableInfo {
                    schema: (!self.is_default_schema(&schema)).then_some(schema),
                    name: text(&row[1]),
                    kind: if text(&row[2]).contains("VIEW") { TableKind::View } else { TableKind::Table },
                }
            })
            .collect();
        // The connection's own schema first.
        tables.sort_by_key(|t| t.schema.is_some());
        Ok(tables)
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let d = Dialect::Snowflake;
        let primary: Vec<String> = self
            .named_rows(&format!("SHOW PRIMARY KEYS IN TABLE {}", self.qualified(table)))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| row.get("column_name").cloned())
            .collect();
        let rows = self.query(&format!(
            "SELECT column_name, data_type, is_nullable, column_default, numeric_precision, numeric_scale, \
               character_maximum_length, comment FROM information_schema.columns \
             WHERE table_schema = {} AND table_name = {} ORDER BY ordinal_position",
            d.quote_str(&self.schema_of(table)),
            d.quote_str(&table.name)
        ))?;
        Ok(rows
            .rows
            .into_iter()
            .map(|row| {
                let text = |ix: usize| if row[ix].is_null() { String::new() } else { row[ix].to_string() };
                let name = text(0);
                let data_type = match (text(1).as_str(), text(4), text(5), text(6)) {
                    ("NUMBER", p, s, _) if !p.is_empty() => format!("NUMBER({p},{s})"),
                    ("TEXT", _, _, len) if !len.is_empty() && len != "16777216" => format!("VARCHAR({len})"),
                    (kind, ..) => kind.to_string(),
                };
                ColumnInfo {
                    primary_key: primary.contains(&name),
                    data_type,
                    nullable: text(2) == "YES",
                    default: (!row[3].is_null()).then(|| text(3)),
                    comment: tm_core::comment(Some(text(7))),
                    name,
                    ..Default::default()
                }
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let mut indexes: Vec<IndexInfo> = Vec::new();
        for (command, primary) in [("PRIMARY KEYS", true), ("UNIQUE KEYS", false)] {
            let mut rows = self.named_rows(&format!("SHOW {command} IN TABLE {}", self.qualified(table)))?;
            rows.sort_by_key(|r| r.get("key_sequence").and_then(|s| s.parse::<i64>().ok()));
            for row in rows {
                let name = row.get("constraint_name").cloned().unwrap_or_default();
                let column = row.get("column_name").cloned().unwrap_or_default();
                match indexes.iter_mut().find(|i| i.name == name) {
                    Some(index) => index.columns.push(column),
                    None => indexes.push(IndexInfo {
                        name,
                        columns: vec![column],
                        unique: true,
                        primary,
                        ..Default::default()
                    }),
                }
            }
        }
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let mut rows = self.named_rows(&format!("SHOW IMPORTED KEYS IN TABLE {}", self.qualified(table)))?;
        rows.sort_by_key(|r| r.get("key_sequence").and_then(|s| s.parse::<i64>().ok()));
        let mut keys: Vec<ForeignKey> = Vec::new();
        for row in rows {
            let get = |k: &str| row.get(k).cloned().unwrap_or_default();
            let name = get("fk_name");
            let rule = |k: &str| Some(get(k)).filter(|r| !r.is_empty() && r != "NO ACTION");
            let key = match keys.iter().position(|k| k.name == name) {
                Some(ix) => &mut keys[ix],
                None => {
                    let schema = get("pk_schema_name");
                    keys.push(ForeignKey {
                        name,
                        columns: vec![],
                        ref_table: TableInfo {
                            schema: (!self.is_default_schema(&schema)).then_some(schema),
                            ..TableInfo::new(get("pk_table_name"))
                        },
                        ref_columns: vec![],
                        on_update: rule("update_rule"),
                        on_delete: rule("delete_rule"),
                        ..Default::default()
                    });
                    keys.last_mut().unwrap()
                }
            };
            key.columns.push(get("fk_column_name"));
            key.ref_columns.push(get("pk_column_name"));
        }
        Ok(keys)
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let kind = if table.kind == TableKind::View { "VIEW" } else { "TABLE" };
        let sql = format!(
            "SELECT GET_DDL('{kind}', {})",
            Dialect::Snowflake.quote_str(&self.qualified(table))
        );
        Ok(match self.query(&sql)?.rows.into_iter().next().and_then(|r| r.into_iter().next()) {
            Some(Value::Text(ddl)) => Some(ddl),
            _ => None,
        })
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let count = tm_sql::split(sql, Dialect::Snowflake).len().max(1);
        let results = self.statement(sql, count, MAX_ROWS)?;
        let affected = results.iter().filter_map(|r| r.affected).sum();
        let mut last = results
            .into_iter()
            .rev()
            .find(QueryResult::has_rows)
            .unwrap_or(QueryResult {
                affected: Some(affected),
                ..Default::default()
            });
        last.elapsed = started.elapsed();
        Ok(last)
    }

    /// One request: if a statement fails the rest don't run, and the session
    /// ends with the transaction open, which rolls it back.
    fn databases(&self) -> Result<Vec<String>> {
        Ok(self
            .named_rows("SHOW TERSE DATABASES")?
            .into_iter()
            .filter_map(|row| row.get("name").cloned())
            .collect())
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let d = Dialect::Snowflake;
        let rows = self.named_rows(&format!(
            "SELECT row_count, bytes, comment, clustering_key, table_type FROM information_schema.tables \
             WHERE table_schema = {} AND table_name = {}",
            d.quote_str(&self.schema_of(table)),
            d.quote_str(&table.name)
        ))?;
        let Some(row) = rows.into_iter().next() else {
            bail!("table {} not found", table.display_name());
        };
        let get = |key: &str| row.get(key).cloned().filter(|v| !v.is_empty());
        let mut extra = vec![("Type".to_string(), get("table_type").unwrap_or_default())];
        if let Some(key) = get("clustering_key") {
            extra.push(("Clustered by".into(), key));
        }
        Ok(TableStats {
            rows: match get("row_count").and_then(|n| n.parse().ok()) {
                Some(n) => Some(n),
                None => Some(self.count(table, None)?),
            },
            estimated: false,
            size_bytes: get("bytes").and_then(|n| n.parse().ok()),
            comment: get("comment"),
            extra,
            ..Default::default()
        })
    }

    /// Functions and procedures of the connection's schema.
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        if self.database.is_empty() {
            return Ok(vec![]);
        }
        let d = Dialect::Snowflake;
        let schema = d.quote_str(&self.schema_of(&TableInfo::new("")));
        let mut objects = Vec::new();
        for (view, name_column, kind) in [
            ("functions", "function_name", ObjectKind::Function),
            ("procedures", "procedure_name", ObjectKind::Procedure),
        ] {
            for row in self.named_rows(&format!(
                "SELECT {name_column} AS name, argument_signature FROM information_schema.{view} \
                 WHERE {}_schema = {schema} ORDER BY 1",
                view.trim_end_matches('s')
            ))? {
                let name = row.get("name").cloned().unwrap_or_default();
                let signature = row.get("argument_signature").cloned().unwrap_or_default();
                // GET_DDL wants the argument types alone: `add(NUMBER, VARCHAR)`.
                let types: Vec<&str> = signature
                    .trim_matches(['(', ')'])
                    .split(',')
                    .filter_map(|arg| arg.split_whitespace().nth(1))
                    .collect();
                objects.push(ObjectInfo {
                    schema: None,
                    id: format!("{}({})", d.quote_ident(&name), types.join(", ")),
                    name,
                    kind,
                    signature,
                });
            }
        }
        Ok(objects)
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let kind = if object.kind == ObjectKind::Procedure { "PROCEDURE" } else { "FUNCTION" };
        let sql = format!("SELECT GET_DDL('{kind}', {})", Dialect::Snowflake.quote_str(&object.id));
        Ok(match self.query(&sql)?.rows.into_iter().next().and_then(|r| r.into_iter().next()) {
            Some(Value::Text(ddl)) => Some(ddl),
            _ => None,
        })
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        if statements.is_empty() {
            return Ok(0);
        }
        let sql = format!("BEGIN;\n{};\nCOMMIT;", statements.join(";\n"));
        let results = self.statement(&sql, statements.len() + 2, 0)?;
        Ok(results.iter().filter_map(|r| r.affected).sum())
    }

    fn cancel(&self) -> Result<()> {
        let Some(handle) = self.running.lock().unwrap().clone() else {
            return Ok(());
        };
        let headers = self.headers();
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.http.post_json(
            &format!("{}/api/v2/statements/{}/cancel", self.base, encode(&handle)),
            &headers,
            &json!({}),
        )?;
        Ok(())
    }
}

impl Snowflake {
    fn qualified(&self, table: &TableInfo) -> String {
        let d = Dialect::Snowflake;
        format!("{}.{}", d.quote_ident(&self.schema_of(table)), d.quote_ident(&table.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tm_http::mock::Server;

    fn ty(kind: &str, scale: i64) -> Json {
        json!({ "name": "x", "type": kind, "scale": scale })
    }

    #[test]
    fn decodes_jsonv2_cells() {
        assert_eq!(value(&ty("fixed", 0), &json!("42")), Value::Int(42));
        assert_eq!(value(&ty("fixed", 2), &json!("12.30")), Value::from("12.30"));
        assert_eq!(value(&ty("real", 0), &json!("1.5")), Value::Float(1.5));
        assert_eq!(value(&ty("boolean", 0), &json!("false")), Value::Bool(false));
        assert_eq!(value(&ty("binary", 0), &json!("01FF")), Value::Blob(vec![1, 255]));
        assert_eq!(value(&ty("date", 0), &json!("20455")), Value::from("2026-01-02"));
        assert_eq!(value(&ty("time", 3), &json!("3723.500000000")), Value::from("01:02:03.500"));
        assert_eq!(
            value(&ty("timestamp_ntz", 3), &json!("1767323045.123000000")),
            Value::from("2026-01-02 03:04:05.123")
        );
        assert_eq!(
            value(&ty("timestamp_tz", 0), &json!("1767323045.000000000 1500")),
            Value::from("2026-01-02 04:04:05 +01:00")
        );
        assert_eq!(value(&ty("text", 0), &Json::Null), Value::Null);
        assert_eq!(value(&ty("variant", 0), &json!("{\n  \"a\": 1\n}")), Value::from("{\n  \"a\": 1\n}"));
        assert_eq!(account_url("MyOrg-My_Account"), "https://myorg-my-account.snowflakecomputing.com");
        assert_eq!(account_url("xy123.us-east-1.snowflakecomputing.com"), "https://xy123.us-east-1.snowflakecomputing.com");
    }

    #[test]
    fn polls_reads_partitions_and_runs_several_statements() {
        let polls = Arc::new(AtomicUsize::new(0));
        let seen = polls.clone();
        let server = Server::start(move |request| {
            assert_eq!(request.header("authorization"), Some("Bearer pat"));
            let meta = json!({ "numRows": 3, "format": "jsonv2",
                "rowType": [{ "name": "ID", "type": "fixed", "scale": 0 }, { "name": "NAME", "type": "text" }],
                "partitionInfo": [{ "rowCount": 2 }, { "rowCount": 1 }] });
            match (request.method.as_str(), request.url.as_str()) {
                ("POST", "/api/v2/statements") => {
                    let body = request.json();
                    assert_eq!(body["warehouse"], "WH");
                    assert!(body.get("role").is_none());
                    let statement = body["statement"].as_str().unwrap();
                    if statement.contains("oops") {
                        return (422, json!({ "code": "001003", "message": "SQL compilation error: syntax error" }).to_string());
                    }
                    if body["parameters"]["MULTI_STATEMENT_COUNT"] == "2" {
                        return (200, json!({ "statementHandles": ["h-a", "h-b"], "data": [["Multiple statements executed successfully."]] }).to_string());
                    }
                    (202, json!({ "statementHandle": "h-1", "message": "Asynchronous execution in progress." }).to_string())
                }
                ("GET", "/api/v2/statements/h-1") => {
                    if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (202, json!({ "statementHandle": "h-1" }).to_string());
                    }
                    (200, json!({ "statementHandle": "h-1", "resultSetMetaData": meta, "data": [["1", "a"], ["2", null]] }).to_string())
                }
                ("GET", "/api/v2/statements/h-1?partition=1") => (200, json!({ "data": [["3", "c"]] }).to_string()),
                ("GET", "/api/v2/statements/h-a") => (200, json!({ "statementHandle": "h-a",
                    "resultSetMetaData": { "rowType": [{ "name": "number of rows updated", "type": "fixed" }] },
                    "data": [["2"]], "stats": { "numRowsUpdated": 2 } }).to_string()),
                ("GET", "/api/v2/statements/h-b") => (200, json!({ "statementHandle": "h-b",
                    "resultSetMetaData": { "rowType": [{ "name": "N", "type": "fixed", "scale": 0 }], "partitionInfo": [{}] },
                    "data": [["7"]] }).to_string()),
                other => panic!("unexpected {other:?}"),
            }
        });
        let db = Snowflake::new(server.url(), "pat", "SHOP", "", "WH", "");
        let result = db.execute("SELECT id, name FROM t").unwrap();
        assert_eq!(result.columns, vec!["ID", "NAME"]);
        assert_eq!(
            result.rows,
            vec![
                vec![Value::Int(1), Value::from("a")],
                vec![Value::Int(2), Value::Null],
                vec![Value::Int(3), Value::from("c")],
            ]
        );
        let result = db.execute("UPDATE t SET a = 1; SELECT 7 AS n").unwrap();
        assert_eq!(result.rows, vec![vec![Value::Int(7)]]);
        let error = db.execute("oops").unwrap_err().to_string();
        assert_eq!(error, "SQL compilation error: syntax error");
    }

    #[test]
    fn commits_edits_in_one_transaction() {
        let server = Server::start(|request| {
            if request.method == "POST" {
                let body = request.json();
                assert_eq!(body["statement"], "BEGIN;\nDELETE FROM t WHERE id = 1;\nCOMMIT;");
                assert_eq!(body["parameters"]["MULTI_STATEMENT_COUNT"], "3");
                return (200, json!({ "statementHandles": ["b", "d", "c"] }).to_string());
            }
            let deleted = if request.url.ends_with("/d") { 1 } else { 0 };
            (200, json!({ "stats": { "numRowsDeleted": deleted }, "resultSetMetaData": { "rowType": [] } }).to_string())
        });
        let db = Snowflake::new(server.url(), "pat", "", "", "", "");
        assert_eq!(db.execute_in_transaction(&["DELETE FROM t WHERE id = 1".into()]).unwrap(), 1);
    }

    #[test]
    fn lists_databases_and_reads_sizes() {
        let server = Server::start(|request| {
            let sql = request.json()["statement"].as_str().unwrap_or_default().to_string();
            let (columns, data): (Vec<&str>, Json) = if sql.starts_with("SHOW TERSE DATABASES") {
                (vec!["created_on", "name"], json!([["x", "ANALYTICS"], ["y", "RAW"]]))
            } else if sql.contains("information_schema.tables") {
                (vec!["ROW_COUNT", "BYTES", "COMMENT", "CLUSTERING_KEY", "TABLE_TYPE"], json!([["10", "2048", "orders", null, "BASE TABLE"]]))
            } else {
                (vec!["NAME", "ARGUMENT_SIGNATURE"], json!([["ADD", "(X NUMBER, Y VARCHAR)"]]))
            };
            let row_type: Vec<Json> = columns.iter().map(|c| json!({ "name": c, "type": "text" })).collect();
            (200, json!({ "resultSetMetaData": { "rowType": row_type, "partitionInfo": [{}] }, "data": data }).to_string())
        });
        let db = Snowflake::new(server.url(), "pat", "DB", "", "", "");
        assert_eq!(db.databases().unwrap(), vec!["ANALYTICS", "RAW"]);
        let stats = db.stats(&TableInfo::new("ORDERS")).unwrap();
        assert_eq!((stats.rows, stats.size_bytes, stats.comment.as_deref()), (Some(10), Some(2048), Some("orders")));
        let objects = db.objects().unwrap();
        assert_eq!(objects[0].id, "\"ADD\"(NUMBER, VARCHAR)");
        assert_eq!(objects.len(), 2, "one function and one procedure from the stub");
    }
}
