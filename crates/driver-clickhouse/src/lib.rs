//! ClickHouse driver, over ClickHouse's HTTP interface (port 8123, or 8443
//! with TLS). Results come back as `JSONCompact`.
//!
//! ClickHouse has no transactions. Grid edits become `ALTER TABLE … UPDATE`
//! and `… DELETE` mutations, run one by one with `mutations_sync=2` so each
//! has finished before the grid reloads; the app warns that they don't
//! apply all or nothing.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::{Result, bail};
use serde_json::Value as Json;
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, IndexInfo, ObjectInfo, ObjectKind, QueryResult, ServerError,
    TableInfo, TableKind, TableStats, Value,
};
use tm_http::{Http, encode, truncate};

pub struct ClickHouse {
    http: Http,
    base: String,
    user: String,
    password: String,
    database: String,
    /// The query now running, for [`Database::cancel`].
    running: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl ClickHouse {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let tls = config.flag("tls");
        let host = if config.host.is_empty() { "localhost" } else { &config.host };
        let port = match config.port {
            0 if tls => 8443,
            0 => 8123,
            port => port,
        };
        let scheme = if tls { "https" } else { "http" };
        let db = Self::new(
            format!("{scheme}://{host}:{port}"),
            if config.user.is_empty() { "default" } else { &config.user },
            &config.password,
            &config.database,
        );
        db.query("SELECT 1")?;
        Ok(db)
    }

    /// Without checking the connection (tests point this at a mock server).
    pub fn new(base: String, user: &str, password: &str, database: &str) -> Self {
        Self {
            http: Http::new(),
            base,
            user: user.into(),
            password: password.into(),
            database: database.into(),
            running: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }
    }

    fn url(&self, query_id: &str) -> String {
        self.url_with(query_id, "")
    }

    /// The query URL with extra settings (`&name=value`).
    fn url_with(&self, query_id: &str, settings: &str) -> String {
        let mut url = format!(
            "{}/?default_format=JSONCompact&output_format_json_quote_decimals=1\
             &output_format_json_quote_64bit_integers=1&query_id={}",
            self.base,
            encode(query_id)
        );
        if !self.database.is_empty() {
            url.push_str(&format!("&database={}", encode(&self.database)));
        }
        url.push_str(settings);
        url
    }

    /// Run one statement.
    fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_with(sql, "")
    }

    fn query_with(&self, sql: &str, settings: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let id = format!(
            "tableminus-{}-{}",
            std::process::id(),
            self.next_id.fetch_add(1, Ordering::Relaxed)
        );
        *self.running.lock().unwrap() = Some(id.clone());
        let response = self.http.post_text(
            &self.url_with(&id, settings),
            &[("X-ClickHouse-User", &self.user), ("X-ClickHouse-Key", &self.password)],
            sql,
        );
        *self.running.lock().unwrap() = None;
        let response = response?;
        if !response.ok() {
            return Err(ServerError::from_clickhouse(truncate(response.text.trim(), 2000)).into());
        }
        let mut result = parse(&response.text, response.header("x-clickhouse-summary"))?;
        result.elapsed = started.elapsed();
        Ok(result)
    }

    fn strings(&self, sql: &str) -> Result<Vec<Vec<String>>> {
        Ok(self
            .query(sql)?
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|v| if v.is_null() { String::new() } else { v.to_string() })
                    .collect()
            })
            .collect())
    }

    fn database_of(&self, table: &TableInfo) -> String {
        match &table.schema {
            Some(schema) => Dialect::ClickHouse.quote_str(schema),
            None => "currentDatabase()".into(),
        }
    }
}

/// A response body as a grid: `JSONCompact` when the statement returns rows,
/// empty for writes (rows written come from the summary header), or plain
/// text when the query chose its own `FORMAT`.
pub fn parse(text: &str, summary: Option<&str>) -> Result<QueryResult> {
    if text.trim().is_empty() {
        let written = summary
            .and_then(|s| serde_json::from_str::<Json>(s).ok())
            .and_then(|s| s["written_rows"].as_str().and_then(|n| n.parse().ok()))
            .unwrap_or(0);
        return Ok(QueryResult {
            affected: Some(written),
            ..Default::default()
        });
    }
    let Ok(json) = serde_json::from_str::<Json>(text) else {
        return Ok(QueryResult {
            columns: vec!["result".into()],
            rows: text.lines().map(|line| vec![Value::Text(line.to_string())]).collect(),
            ..Default::default()
        });
    };
    let meta = json["meta"].as_array().cloned().unwrap_or_default();
    let types: Vec<String> = meta.iter().map(|m| m["type"].as_str().unwrap_or_default().to_string()).collect();
    let rows = json["data"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let cells = row.as_array().map(Vec::as_slice).unwrap_or_default();
                    cells.iter().zip(&types).map(|(cell, ty)| decode(cell, ty)).collect()
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(QueryResult {
        columns: meta.iter().map(|m| m["name"].as_str().unwrap_or_default().to_string()).collect(),
        rows,
        affected: None,
        elapsed: Default::default(),
    })
}

/// `Nullable(LowCardinality(String))` → `String`.
fn base_type(ty: &str) -> &str {
    let mut ty = ty;
    for wrapper in ["Nullable(", "LowCardinality("] {
        if let Some(inner) = ty.strip_prefix(wrapper).and_then(|t| t.strip_suffix(')')) {
            ty = inner;
        }
    }
    if let Some(inner) = ty.strip_prefix("Nullable(").and_then(|t| t.strip_suffix(')')) {
        ty = inner;
    }
    ty
}

fn decode(cell: &Json, ty: &str) -> Value {
    let ty = base_type(ty);
    match cell {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) if !ty.starts_with("Float") => Value::Int(i),
            _ => n.as_f64().map(Value::Float).unwrap_or_else(|| Value::Text(n.to_string())),
        },
        // 64-bit and wider integers come quoted.
        Json::String(s) if ty.starts_with("Int") || ty.starts_with("UInt") => {
            s.parse().map(Value::Int).unwrap_or_else(|_| Value::Text(s.clone()))
        }
        Json::String(s) if ty.starts_with("Float") => {
            s.parse().map(Value::Float).unwrap_or_else(|_| Value::Text(s.clone()))
        }
        Json::String(s) => Value::Text(s.clone()),
        other => Value::Text(other.to_string()),
    }
}

/// `a, b` (a sorting or primary key) → `a`, `b`, keeping `f(a, b)` whole.
fn key_columns(key: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0, 0);
    for (ix, c) in key.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(key[start..ix].trim().to_string());
                start = ix + 1;
            }
            _ => {}
        }
    }
    parts.push(key[start..].trim().to_string());
    parts.retain(|p| !p.is_empty());
    parts
}

impl Database for ClickHouse {
    fn dialect(&self) -> Dialect {
        Dialect::ClickHouse
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let rows = self.strings(
            "SELECT database, name, engine, database = currentDatabase() FROM system.tables \
             WHERE database NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema') \
               AND NOT is_temporary AND name NOT LIKE '.inner%' \
             ORDER BY database != currentDatabase(), database, engine LIKE '%View', name",
        )?;
        Ok(rows
            .into_iter()
            .map(|row| TableInfo {
                schema: (row[3] != "1" && row[3] != "true").then(|| row[0].clone()),
                name: row[1].clone(),
                kind: if row[2].ends_with("View") { TableKind::View } else { TableKind::Table },
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let rows = self.strings(&format!(
            "SELECT name, type, default_kind, default_expression, is_in_primary_key, comment FROM system.columns \
             WHERE database = {} AND table = {} ORDER BY position",
            self.database_of(table),
            Dialect::ClickHouse.quote_str(&table.name)
        ))?;
        Ok(rows
            .into_iter()
            .map(|row| ColumnInfo {
                nullable: row[1].starts_with("Nullable("),
                name: row[0].clone(),
                data_type: row[1].clone(),
                default: (!row[3].is_empty()).then(|| match row[2].as_str() {
                    "DEFAULT" | "" => row[3].clone(),
                    kind => format!("{kind} {}", row[3]),
                }),
                primary_key: row[4] == "1" || row[4] == "true",
                comment: tm_core::comment(Some(row[5].clone())),
                ..Default::default()
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let database = self.database_of(table);
        let name = Dialect::ClickHouse.quote_str(&table.name);
        let mut indexes = Vec::new();
        if let Some(row) = self
            .strings(&format!(
                "SELECT primary_key, sorting_key FROM system.tables WHERE database = {database} AND name = {name}"
            ))?
            .into_iter()
            .next()
        {
            if !row[0].is_empty() {
                indexes.push(IndexInfo {
                    name: "PRIMARY KEY".into(),
                    columns: key_columns(&row[0]),
                    unique: false,
                    primary: true,
                    ..Default::default()
                });
            }
            if !row[1].is_empty() && row[1] != row[0] {
                indexes.push(IndexInfo {
                    name: "ORDER BY".into(),
                    columns: key_columns(&row[1]),
                    unique: false,
                    primary: false,
                    ..Default::default()
                });
            }
        }
        indexes.extend(
            self.strings(&format!(
                "SELECT name, type_full, expr FROM system.data_skipping_indices \
                 WHERE database = {database} AND table = {name} ORDER BY name"
            ))?
            .into_iter()
            .map(|row| IndexInfo {
                name: format!("{} ({})", row[0], row[1]),
                columns: key_columns(&row[2]),
                unique: false,
                primary: false,
                ..Default::default()
            }),
        );
        Ok(indexes)
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let rows = self.strings(&format!(
            "SELECT create_table_query FROM system.tables WHERE database = {} AND name = {}",
            self.database_of(table),
            Dialect::ClickHouse.quote_str(&table.name)
        ))?;
        Ok(rows.into_iter().next().map(|row| row[0].clone()))
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut last = QueryResult::default();
        let mut affected = 0;
        for range in tm_sql::split(sql, Dialect::ClickHouse) {
            let result = self.query(&sql[range])?;
            affected += result.affected.unwrap_or(0);
            if result.has_rows() || !last.has_rows() {
                last = result;
            }
        }
        if !last.has_rows() {
            last.affected = Some(affected);
        }
        last.elapsed = started.elapsed();
        Ok(last)
    }

    /// One by one, each mutation waited for. Not atomic: what ran before a
    /// failure stays.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut affected = 0;
        for (ix, statement) in statements.iter().enumerate() {
            let result = self.query_with(statement, "&mutations_sync=2").map_err(|e| {
                e.context(format!(
                    "running {statement} ({ix} of {} statements had already been applied)",
                    statements.len()
                ))
            })?;
            affected += result.affected.unwrap_or(0);
        }
        Ok(affected)
    }

    fn edits_are_atomic(&self) -> bool {
        false
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let rows = self.strings(&format!(
            "SELECT total_rows, total_bytes, engine, comment FROM system.tables WHERE database = {} AND name = {}",
            self.database_of(table),
            Dialect::ClickHouse.quote_str(&table.name)
        ))?;
        let Some(row) = rows.into_iter().next() else {
            bail!("table {} not found", table.display_name());
        };
        Ok(TableStats {
            rows: Some(match row[0].parse() {
                Ok(n) => n,
                Err(_) => self.count(table, None)?,
            }),
            estimated: false,
            size_bytes: row[1].parse().ok(),
            comment: Some(row[3].clone()).filter(|c| !c.is_empty()),
            extra: vec![("Engine".into(), row[2].clone())],
            ..Default::default()
        })
    }

    fn databases(&self) -> Result<Vec<String>> {
        Ok(self
            .strings(
                "SELECT name FROM system.databases \
                 WHERE name NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema') ORDER BY name",
            )?
            .into_iter()
            .map(|r| r[0].clone())
            .collect())
    }

    /// User-defined SQL functions.
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        Ok(self
            .strings("SELECT name FROM system.functions WHERE origin = 'SQLUserDefined' ORDER BY name")?
            .into_iter()
            .map(|row| ObjectInfo {
                schema: None,
                id: row[0].clone(),
                name: row[0].clone(),
                kind: ObjectKind::Function,
                signature: String::new(),
            })
            .collect())
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let rows = self.strings(&format!(
            "SELECT create_query FROM system.functions WHERE name = {}",
            Dialect::ClickHouse.quote_str(&object.id)
        ))?;
        Ok(rows.into_iter().next().map(|r| format!("{};", r[0])))
    }

    fn cancel(&self) -> Result<()> {
        let Some(id) = self.running.lock().unwrap().clone() else {
            return Ok(());
        };
        // A second request; the running one is still waiting on its own.
        let response = self.http.post_text(
            &self.url(&format!("{id}-kill")),
            &[("X-ClickHouse-User", &self.user), ("X-ClickHouse-Key", &self.password)],
            &format!("KILL QUERY WHERE query_id = {} ASYNC", Dialect::ClickHouse.quote_str(&id)),
        )?;
        if !response.ok() {
            return Err(ServerError::from_clickhouse(truncate(response.text.trim(), 500)).into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_json_compact() {
        let body = r#"{"meta":[{"name":"n","type":"UInt64"},{"name":"f","type":"Nullable(Float64)"},
            {"name":"s","type":"LowCardinality(String)"},{"name":"a","type":"Array(Int32)"},
            {"name":"d","type":"Decimal(10, 2)"},{"name":"b","type":"Bool"},{"name":"h","type":"UInt64"}],
            "data":[["42", 1.5, "x", [1,2], "3.10", true, "18446744073709551615"],[ "0", null, "", [], "0.00", false, "1"]],
            "rows":2}"#;
        let result = parse(body, None).unwrap();
        assert_eq!(result.columns, vec!["n", "f", "s", "a", "d", "b", "h"]);
        assert_eq!(
            result.rows[0],
            vec![
                Value::Int(42),
                Value::Float(1.5),
                Value::from("x"),
                Value::from("[1,2]"),
                Value::from("3.10"),
                Value::Bool(true),
                Value::from("18446744073709551615"),
            ]
        );
        assert_eq!(result.rows[1][1], Value::Null);
        let written = parse("", Some(r#"{"read_rows":"0","written_rows":"3"}"#)).unwrap();
        assert_eq!((written.has_rows(), written.affected), (false, Some(3)));
        let csv = parse("1,a\n2,b\n", None).unwrap();
        assert_eq!(csv.rows.len(), 2);
        assert_eq!(key_columns("a, toDate(b, 'x'), c"), vec!["a", "toDate(b, 'x')", "c"]);
    }

    #[test]
    fn sends_credentials_and_reports_errors() {
        let server = tm_http::mock::Server::start(|request| {
            if request.body.contains("boom") {
                (400, "Code: 62. DB::Exception: Syntax error".into())
            } else {
                (200, r#"{"meta":[{"name":"1","type":"UInt8"}],"data":[[1]]}"#.into())
            }
        });
        let db = ClickHouse::new(server.url().to_string(), "default", "secret", "analytics");
        assert_eq!(db.execute("SELECT 1").unwrap().rows, vec![vec![Value::Int(1)]]);
        let error = db.execute("boom").unwrap_err().to_string();
        assert!(error.contains("Syntax error"), "{error}");
        let request = &server.requests()[0];
        assert_eq!(request.header("x-clickhouse-key"), Some("secret"));
        assert!(request.url.contains("database=analytics"));
        assert!(!request.url.contains("secret"));
    }

    /// Runs when `TM_TEST_CLICKHOUSE` holds a URL such as
    /// `clickhouse://default:password@127.0.0.1:8123/default`.
    #[test]
    fn round_trip_against_a_live_server() {
        let Ok(url) = std::env::var("TM_TEST_CLICKHOUSE") else {
            return;
        };
        let db = ClickHouse::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS tm_test; DROP VIEW IF EXISTS tm_view;
             CREATE TABLE tm_test (id UInt64, name LowCardinality(String), price Nullable(Decimal(10,2)),
               tags Array(String), seen DateTime DEFAULT now(), INDEX by_name name TYPE bloom_filter GRANULARITY 1)
               ENGINE = MergeTree ORDER BY (id, name) PRIMARY KEY id;
             CREATE VIEW tm_view AS SELECT name FROM tm_test",
        )
        .unwrap();
        let inserted = db
            .execute("INSERT INTO tm_test (id, name, price, tags) VALUES (1, 'a', 1.5, ['x']), (2, 'b', NULL, [])")
            .unwrap();
        assert_eq!(inserted.affected, Some(2));
        let table = TableInfo::new("tm_test");
        assert_eq!(db.count(&table, Some("price IS NOT NULL")).unwrap(), 1);
        let page = db.page(&table, None, Some(("id", false)), 1, 0).unwrap();
        assert_eq!(page.rows[0][..4], [Value::Int(2), Value::from("b"), Value::Null, Value::from("[]")]);

        let tables = db.tables().unwrap();
        assert!(tables.iter().any(|t| t.name == "tm_test" && t.kind == TableKind::Table && t.schema.is_none()));
        assert!(tables.iter().any(|t| t.name == "tm_view" && t.kind == TableKind::View));
        let columns = db.columns(&table).unwrap();
        assert!(columns[0].primary_key && !columns[1].primary_key);
        assert!(columns[2].nullable);
        assert_eq!(columns[4].default.as_deref(), Some("now()"));
        let indexes = db.indexes(&table).unwrap();
        assert_eq!(indexes[0].columns, vec!["id"]);
        assert_eq!(indexes[1].columns, vec!["id", "name"]);
        assert!(indexes[2].name.starts_with("by_name"));
        assert!(db.ddl(&table).unwrap().unwrap().contains("MergeTree"));
        assert!(db.execute("SELEC 1").is_err());

        // Edits are mutations, finished before the call returns.
        db.execute_in_transaction(&[
            "ALTER TABLE `tm_test` UPDATE `price` = 9.5 WHERE `id` = 2".into(),
            "ALTER TABLE `tm_test` DELETE WHERE `id` = 1".into(),
        ])
        .unwrap();
        let rows = db.execute("SELECT id, price FROM tm_test").unwrap().rows;
        assert_eq!(rows, vec![vec![Value::Int(2), Value::from("9.5")]]);
        assert!(!db.edits_are_atomic());
        let stats = db.stats(&table).unwrap();
        assert_eq!(stats.rows, Some(1));
        assert!(stats.extra.iter().any(|(_, v)| v == "MergeTree"));
        assert!(db.databases().unwrap().contains(&"default".to_string()));
        db.execute("DROP FUNCTION IF EXISTS tm_double; CREATE FUNCTION tm_double AS (x) -> x * 2").unwrap();
        let function = db.objects().unwrap().into_iter().find(|o| o.name == "tm_double").unwrap();
        assert!(db.object_definition(&function).unwrap().unwrap().contains("x * 2"));
        db.execute("DROP FUNCTION tm_double").unwrap();
        assert!(!db.explain("SELECT * FROM tm_test").unwrap().rows.is_empty());
        db.execute("DROP VIEW tm_view; DROP TABLE tm_test").unwrap();
    }
}
