//! InfluxDB 3 driver (Core and Enterprise), over its HTTP query API.
//!
//! A database's tables (measurements) and their columns come from its
//! `information_schema`; tags show as dictionary columns, `time` as a
//! timestamp. Query tabs run SQL (`/api/v3/query_sql`), or InfluxQL for
//! the `SHOW MEASUREMENTS`, `SHOW TAG KEYS`… statements only it has
//! (`/api/v3/query_influxql`). Data is written in line protocol, not SQL,
//! so grids are read-only.

use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value as Json, json};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, QueryResult, TableColumns, TableInfo, TableKind, Value,
};
use tm_http::{Http, Response, truncate};

pub struct InfluxDb {
    http: Http,
    /// `http(s)://host:port`.
    base: String,
    token: String,
    database: String,
}

/// The server's address: a URL as given, or the host and port with the
/// scheme `tls` asks for.
pub fn base_url(host: &str, port: u16, tls: bool) -> String {
    let host = host.trim().trim_end_matches('/');
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    if host.contains("://") {
        return host.to_string();
    }
    let port = if port == 0 { 8181 } else { port };
    format!("{}://{host}:{port}", if tls { "https" } else { "http" })
}

/// Whether a statement is InfluxQL: the `SHOW` statements SQL has no
/// counterpart of.
fn is_influxql(statement: &str) -> bool {
    let words: Vec<String> = statement.split_whitespace().take(3).map(|w| w.to_ascii_uppercase()).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(
        words.as_slice(),
        ["SHOW", "MEASUREMENTS", ..]
            | ["SHOW", "TAG", "KEYS" | "VALUES"]
            | ["SHOW", "FIELD", "KEYS"]
            | ["SHOW", "SERIES", ..]
            | ["SHOW", "RETENTION", "POLICIES"]
            | ["SHOW", "DATABASES", ..]
    )
}

impl InfluxDb {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let base = base_url(&config.host, config.port, config.flag("tls"));
        let mut db = Self::new(&base, &config.password, config.database.trim());
        let databases = db.databases().context("connecting to InfluxDB")?;
        // None chosen: the first of the user's.
        if db.database.is_empty() {
            db.database = databases.into_iter().next().context("InfluxDB has no database yet: write to one first")?;
        }
        Ok(db)
    }

    pub fn new(base: &str, token: &str, database: &str) -> Self {
        Self { http: Http::new(), base: base.trim_end_matches('/').into(), token: token.into(), database: database.into() }
    }

    fn headers(&self) -> Vec<(&str, String)> {
        match self.token.is_empty() {
            true => Vec::new(),
            false => vec![("Authorization", format!("Bearer {}", self.token))],
        }
    }

    fn checked(&self, response: Response) -> Result<Json> {
        if !response.ok() {
            let said = response.json().ok().and_then(|body| {
                body["error"].as_str().or(body["message"].as_str()).map(String::from)
            });
            match (response.status, said) {
                (401 | 403, _) => bail!("InfluxDB refused the token (HTTP {}): check it", response.status),
                (_, Some(said)) => bail!("{said}"),
                (status, None) => bail!("HTTP {status}: {}", truncate(response.text.trim(), 500)),
            }
        }
        if response.text.trim().is_empty() {
            return Ok(Json::Array(Vec::new()));
        }
        response.json()
    }

    /// One statement's rows as JSON objects, in the language it's written in.
    fn rows(&self, statement: &str) -> Result<Vec<Map<String, Json>>> {
        let path = if is_influxql(statement) { "query_influxql" } else { "query_sql" };
        let url = format!("{}/api/v3/{path}", self.base);
        let headers = self.headers();
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let body = json!({ "db": self.database, "q": statement, "format": "json" });
        let rows = self.checked(self.http.post_json(&url, &headers, &body)?)?;
        Ok(rows
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|row| row.as_object().cloned())
            .collect())
    }

    /// A statement's result: the columns are every key any row has, in the
    /// order first seen (a row leaves its NULLs out), or as `order` puts
    /// them.
    fn query(&self, statement: &str, order: Option<&[String]>) -> Result<QueryResult> {
        Ok(result(self.rows(statement)?, order))
    }

    fn strings(&self, sql: &str) -> Result<Vec<Vec<String>>> {
        let result = self.query(sql, None)?;
        Ok(result
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(|v| if v.is_null() { String::new() } else { v.to_string() }).collect())
            .collect())
    }

    fn quoted(text: &str) -> String {
        Dialect::Postgres.quote_str(text)
    }
}

fn result(rows: Vec<Map<String, Json>>, order: Option<&[String]>) -> QueryResult {
    let mut columns: Vec<String> = order.map(<[String]>::to_vec).unwrap_or_default();
    for row in &rows {
        for key in row.keys() {
            if !columns.contains(key) {
                columns.push(key.clone());
            }
        }
    }
    let rows = rows.iter().map(|row| columns.iter().map(|c| row.get(c).map_or(Value::Null, value)).collect()).collect();
    QueryResult { columns, rows, ..Default::default() }
}

fn value(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n.as_i64().map(Value::Int).unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN))),
        Json::String(s) => Value::Text(s.clone()),
        other => Value::Text(other.to_string()),
    }
}

impl Database for InfluxDb {
    fn dialect(&self) -> Dialect {
        // DataFusion's SQL quotes as PostgreSQL does.
        Dialect::Postgres
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let rows = self.strings(
            "SELECT table_name, table_type FROM information_schema.tables \
             WHERE table_schema = 'iox' ORDER BY table_type = 'VIEW', table_name",
        )?;
        Ok(rows
            .into_iter()
            .map(|row| TableInfo {
                kind: if row.get(1).is_some_and(|t| t == "VIEW") { TableKind::View } else { TableKind::Table },
                ..TableInfo::new(row[0].clone())
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let rows = self.strings(&format!(
            "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
             WHERE table_schema = 'iox' AND table_name = {} ORDER BY ordinal_position",
            Self::quoted(&table.name)
        ))?;
        Ok(rows
            .into_iter()
            .map(|row| ColumnInfo {
                // Tags are dictionaries of strings.
                comment: row[1].starts_with("Dictionary").then(|| "tag".to_string()),
                name: row[0].clone(),
                data_type: row[1].clone(),
                nullable: row.get(2).is_none_or(|n| n != "NO"),
                default: None,
                primary_key: false,
                ..Default::default()
            })
            .collect())
    }

    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let rows = self.strings(
            "SELECT table_name, column_name, data_type FROM information_schema.columns \
             WHERE table_schema = 'iox' ORDER BY table_name, ordinal_position",
        )?;
        Ok(Some(tm_core::group_columns(rows.into_iter().map(|row| (None, row[0].clone(), row[1].clone(), row[2].clone())))))
    }

    fn databases(&self) -> Result<Vec<String>> {
        let url = format!("{}/api/v3/configure/database?format=json", self.base);
        let headers = self.headers();
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let listed = self.checked(self.http.get(&url, &headers)?)?;
        let mut names: Vec<String> = listed
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|db| db["iox::database"].as_str().or(db["name"].as_str()))
            .filter(|name| !name.starts_with('_'))
            .map(String::from)
            .collect();
        names.sort();
        Ok(names)
    }

    /// A page in the table's column order, whichever columns its rows have.
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        let order: Vec<String> = self.columns(table)?.into_iter().map(|c| c.name).collect();
        let sql = Dialect::Postgres.select_page(table, filter, order_by, limit, offset);
        self.query(&sql, Some(&order))
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut last = QueryResult { affected: Some(0), ..Default::default() };
        for range in tm_sql::split(sql, Dialect::Postgres) {
            let statement = sql[range].trim().trim_end_matches(';');
            let mut result = self.query(statement, None)?;
            // No rows say nothing of their columns.
            if result.columns.is_empty() {
                result.affected = Some(0);
            }
            if result.has_rows() || !last.has_rows() {
                last = result;
            }
        }
        last.elapsed = started.elapsed();
        Ok(last)
    }

    fn execute_in_transaction(&self, _statements: &[String]) -> Result<u64> {
        bail!("InfluxDB takes data in line protocol, not SQL")
    }

    fn can_edit(&self) -> bool {
        false
    }

    fn edits_are_atomic(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_http::mock::Server;

    #[test]
    fn influxql_is_told_from_sql() {
        assert!(is_influxql("SHOW MEASUREMENTS"));
        assert!(is_influxql("show tag keys from cpu"));
        assert!(is_influxql("SHOW FIELD KEYS"));
        assert!(!is_influxql("SHOW TABLES"), "DataFusion's");
        assert!(!is_influxql("SELECT * FROM cpu"));
        assert_eq!(base_url("", 0, false), "http://127.0.0.1:8181");
        assert_eq!(base_url("https://eu.cloud.example/", 0, false), "https://eu.cloud.example");
    }

    #[test]
    fn rows_keep_their_columns_when_some_leave_nulls_out() {
        let server = Server::start(|request| {
            let body = request.json();
            match (request.url.as_str(), body["q"].as_str().unwrap_or_default()) {
                (_, q) if q.contains("information_schema.columns") => (
                    200,
                    json!([
                        { "column_name": "host", "data_type": "Dictionary(Int32, Utf8)", "is_nullable": "YES" },
                        { "column_name": "time", "data_type": "Timestamp(Nanosecond, None)", "is_nullable": "NO" },
                        { "column_name": "usage", "data_type": "Float64", "is_nullable": "YES" },
                    ])
                    .to_string(),
                ),
                (_, q) if q.contains("nope") => (400, "{\"error\": \"Error during planning: table 'nope' not found\"}".into()),
                ("/api/v3/query_influxql", _) => (200, json!([{ "iox::measurement": "cpu" }]).to_string()),
                _ => (
                    200,
                    json!([
                        { "time": "2026-12-01T10:00:00", "usage": 0.5 },
                        { "host": "a", "time": "2026-12-01T10:01:00", "usage": 3 },
                    ])
                    .to_string(),
                ),
            }
        });
        let db = InfluxDb::new(server.url(), "apiv3_tok", "metrics");
        let page = db.page(&TableInfo::new("cpu"), None, Some(("time", false)), 50, 0).unwrap();
        assert_eq!(page.columns, ["host", "time", "usage"]);
        assert_eq!(page.rows[0], vec![Value::Null, Value::from("2026-12-01T10:00:00"), Value::Float(0.5)]);
        assert_eq!(page.rows[1][2], Value::Int(3));
        let sent = server.requests().last().unwrap().clone();
        assert_eq!(sent.header("authorization"), Some("Bearer apiv3_tok"));
        assert_eq!(sent.json()["db"], "metrics");
        assert_eq!(sent.json()["q"], "SELECT * FROM \"cpu\" ORDER BY \"time\" DESC LIMIT 50 OFFSET 0");

        // Without an order, as first seen.
        let any = db.execute("SELECT * FROM cpu").unwrap();
        assert_eq!(any.columns, ["time", "usage", "host"]);

        let columns = db.columns(&TableInfo::new("cpu")).unwrap();
        assert_eq!((columns[0].comment.as_deref(), columns[1].nullable), (Some("tag"), false));

        let shown = db.execute("SHOW MEASUREMENTS").unwrap();
        assert_eq!((shown.columns.clone(), server.requests().last().unwrap().url.clone()), (vec!["iox::measurement".to_string()], "/api/v3/query_influxql".to_string()));

        let error = db.execute("SELECT * FROM nope").unwrap_err().to_string();
        assert_eq!(error, "Error during planning: table 'nope' not found");
        assert!(!db.can_edit());
    }

    #[test]
    fn databases_are_listed_and_the_first_is_used_when_none_is_chosen() {
        let server = Server::start(|request| match request.url.as_str() {
            "/api/v3/configure/database?format=json" => {
                (200, json!([{ "iox::database": "weather" }, { "iox::database": "_internal" }, { "iox::database": "metrics" }]).to_string())
            }
            _ => (200, "[]".into()),
        });
        let mut config = ConnectionConfig::new(tm_core::Driver::Postgres);
        config.host = server.url().to_string();
        let db = InfluxDb::connect(&config).unwrap();
        assert_eq!(db.database, "metrics");
        assert_eq!(db.databases().unwrap(), ["metrics", "weather"]);
        assert_eq!(server.requests()[0].header("authorization"), None);
    }

    #[test]
    fn a_refused_token_says_so() {
        let server = Server::start(|_| (401, String::new()));
        let error = InfluxDb::new(server.url(), "old", "x").execute("SELECT 1").unwrap_err().to_string();
        assert!(error.contains("refused the token"), "{error}");
    }
}
