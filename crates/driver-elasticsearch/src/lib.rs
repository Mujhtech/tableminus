//! Elasticsearch driver (OpenSearch too), over the REST API.
//!
//! Indices, data streams and aliases are the tables, their mappings the
//! columns. Query tabs run SQL through the SQL API (`/_sql`, or OpenSearch's
//! `/_plugins/_sql`), reading results a page at a time by its cursor; or a
//! request written as in Kibana's Dev Tools, a method and a path with a
//! JSON body below:
//!
//! ```text
//! GET /orders/_search
//! { "query": { "match": { "note": "gift" } } }
//! ```
//!
//! A search's hits come back as rows. SQL here only reads, so grids are
//! read-only; requests change data.

use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use serde_json::{Map, Value as Json, json};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, QueryResult, TableColumns, TableInfo, TableKind, TableStats,
    Value,
};
use tm_http::{Http, Response, truncate};

/// Rows a SQL page asks for.
const PAGE: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flavor {
    Elastic,
    OpenSearch,
}

pub struct Elasticsearch {
    http: Http,
    /// `http(s)://host:port`, without a trailing slash.
    base: String,
    /// The `Authorization` header, when signing in.
    auth: Option<String>,
    flavor: Flavor,
}

/// The server's address: a URL as given, or the host and port with the
/// scheme `tls` asks for.
pub fn base_url(host: &str, port: u16, tls: bool) -> String {
    let host = host.trim().trim_end_matches('/');
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    if host.contains("://") {
        return host.to_string();
    }
    let port = if port == 0 { 9200 } else { port };
    format!("{}://{host}:{port}", if tls { "https" } else { "http" })
}

/// Basic sign-in with a user, or an API key (as Kibana gives it, base64)
/// without one.
fn authorization(user: &str, password: &str) -> Option<String> {
    match (user.is_empty(), password.is_empty()) {
        (true, true) => None,
        (true, false) => Some(format!("ApiKey {password}")),
        (false, _) => {
            let pair = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            Some(format!("Basic {pair}"))
        }
    }
}

impl Elasticsearch {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let root = config.option("sslrootcert");
        let pem = (!root.is_empty()).then(|| std::fs::read(root).with_context(|| format!("reading {root}"))).transpose()?;
        let http = Http::with_tls(pem.as_deref(), !config.flag("trust_cert"))?;
        let base = base_url(&config.host, config.port, config.flag("tls"));
        let mut db = Self { http, base, auth: authorization(&config.user, &config.password), flavor: Flavor::Elastic };
        let about = db.call("GET", "/", None).context("connecting to Elasticsearch")?;
        if about["version"]["distribution"] == "opensearch" {
            db.flavor = Flavor::OpenSearch;
        }
        Ok(db)
    }

    pub fn new(base: &str, auth: Option<String>, opensearch: bool) -> Self {
        let flavor = if opensearch { Flavor::OpenSearch } else { Flavor::Elastic };
        Self { http: Http::new(), base: base.trim_end_matches('/').into(), auth, flavor }
    }

    fn request(&self, method: &str, path: &str, body: Option<&str>) -> Result<Response> {
        let url = format!("{}/{}", self.base, path.trim_start_matches('/'));
        let mut headers = Vec::new();
        if let Some(auth) = &self.auth {
            headers.push(("Authorization", auth.as_str()));
        }
        // Bulk bodies are lines of JSON.
        if path.contains("_bulk") || path.contains("_msearch") {
            headers.push(("Content-Type", "application/x-ndjson"));
        }
        self.http.send(method, &url, &headers, body)
    }

    /// A request's JSON, or the error the server gave.
    fn call(&self, method: &str, path: &str, body: Option<&Json>) -> Result<Json> {
        let body = body.map(Json::to_string);
        let response = self.request(method, path, body.as_deref())?;
        if !response.ok() {
            bail!("{}", failure(&response));
        }
        if response.text.trim().is_empty() {
            return Ok(Json::Null);
        }
        response.json()
    }

    fn sql_path(&self) -> &'static str {
        match self.flavor {
            Flavor::Elastic => "/_sql?format=json",
            Flavor::OpenSearch => "/_plugins/_sql?format=jdbc",
        }
    }

    /// One SQL statement's rows, page by page: `each` takes the columns and
    /// a page, and returns false to stop (the cursor is then closed).
    fn sql_pages(&self, sql: &str, each: &mut dyn FnMut(&[String], Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        let mut body = json!({ "query": sql, "fetch_size": PAGE });
        if self.flavor == Flavor::Elastic {
            // A field holding several values reads as its first, not an error.
            body["field_multi_value_leniency"] = json!(true);
        }
        let mut page = self.call("POST", self.sql_path(), Some(&body))?;
        let (columns_key, rows_key) = match self.flavor {
            Flavor::Elastic => ("columns", "rows"),
            Flavor::OpenSearch => ("schema", "datarows"),
        };
        let columns: Vec<String> = page[columns_key]
            .as_array()
            .map(|columns| {
                columns
                    .iter()
                    .map(|c| c["alias"].as_str().or(c["name"].as_str()).unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        loop {
            let rows = page[rows_key]
                .as_array()
                .map(|rows| rows.iter().map(|row| row.as_array().map(Vec::as_slice).unwrap_or_default().iter().map(value).collect()).collect())
                .unwrap_or_default();
            let cursor = page["cursor"].as_str().filter(|c| !c.is_empty()).map(String::from);
            let more = each(&columns, rows)?;
            let Some(cursor) = cursor else {
                return Ok(());
            };
            if !more {
                let close = match self.flavor {
                    Flavor::Elastic => "/_sql/close",
                    Flavor::OpenSearch => "/_plugins/_sql/close",
                };
                self.call("POST", close, Some(&json!({ "cursor": cursor }))).ok();
                return Ok(());
            }
            let next = json!({ "cursor": cursor });
            page = self.call("POST", self.sql_path(), Some(&next))?;
        }
    }

    /// A SQL statement's result, at most `limit` rows of it, and whether
    /// there were more.
    fn sql(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let mut result = QueryResult::default();
        let mut more = false;
        self.sql_pages(sql, &mut |columns, rows| {
            if result.columns.is_empty() {
                result.columns = columns.to_vec();
            }
            result.rows.extend(rows);
            if result.rows.len() > limit {
                result.rows.truncate(limit);
                more = true;
            }
            Ok(!more)
        })?;
        if result.columns.is_empty() {
            result.affected = Some(0);
        }
        Ok((result, more))
    }

    /// A request written as in Dev Tools: its rows when it has hits or is a
    /// list (`_cat` APIs with `format=json`), else the response as text.
    fn rest(&self, method: &str, path: &str, body: Option<&str>) -> Result<QueryResult> {
        let response = self.request(method, path, body.filter(|b| !b.trim().is_empty()))?;
        if !response.ok() {
            bail!("{}", failure(&response));
        }
        let parsed: Option<Json> = serde_json::from_str(&response.text).ok();
        Ok(match parsed {
            Some(Json::Object(body)) if body.get("hits").and_then(|h| h["hits"].as_array()).is_some() => {
                let hits = body["hits"]["hits"].as_array().unwrap();
                objects(hits.iter().map(|hit| {
                    let mut row = Map::new();
                    for key in ["_index", "_id", "_score"] {
                        row.insert(key.into(), hit[key].clone());
                    }
                    if let Some(source) = hit["_source"].as_object() {
                        row.extend(source.clone());
                    }
                    row
                }))
            }
            Some(Json::Array(items)) if items.iter().all(Json::is_object) && !items.is_empty() => {
                objects(items.into_iter().filter_map(|item| match item {
                    Json::Object(item) => Some(item),
                    _ => None,
                }))
            }
            Some(other) => text_result(serde_json::to_string_pretty(&other).unwrap_or_default()),
            None => text_result(response.text),
        })
    }

    /// Every field of an index's mapping, objects' fields by their paths.
    fn fields(&self, index: &str) -> Result<Vec<(String, String)>> {
        let mappings = self.call("GET", &format!("/{}/_mapping", tm_http::encode(index)), None)?;
        let mut fields: Vec<(String, String)> = Vec::new();
        // An alias or a data stream maps to several indices: their fields
        // together, each once.
        for mapping in mappings.as_object().map(|m| m.values().collect::<Vec<_>>()).unwrap_or_default() {
            flatten(&mapping["mappings"]["properties"], "", &mut fields);
        }
        let mut seen = std::collections::HashSet::new();
        fields.retain(|(name, _)| seen.insert(name.clone()));
        Ok(fields)
    }
}

/// `properties` as `(path, type)`: an object's fields under its name.
fn flatten(properties: &Json, prefix: &str, out: &mut Vec<(String, String)>) {
    let Some(properties) = properties.as_object() else {
        return;
    };
    for (name, field) in properties {
        let path = format!("{prefix}{name}");
        match field["type"].as_str() {
            Some(kind) if kind != "object" && kind != "nested" => out.push((path, kind.to_string())),
            kind => {
                if kind == Some("nested") {
                    out.push((path.clone(), "nested".into()));
                }
                flatten(&field["properties"], &format!("{path}."), out);
            }
        }
    }
}

/// Rows of JSON objects, with every key any of them has, in the order
/// first seen; nested objects and arrays as JSON text.
fn objects(items: impl Iterator<Item = Map<String, Json>>) -> QueryResult {
    let items: Vec<Map<String, Json>> = items.collect();
    let mut columns: Vec<String> = Vec::new();
    for item in &items {
        for key in item.keys() {
            if !columns.contains(key) {
                columns.push(key.clone());
            }
        }
    }
    let rows = items.iter().map(|item| columns.iter().map(|c| item.get(c).map_or(Value::Null, value)).collect()).collect();
    QueryResult { columns, rows, ..Default::default() }
}

fn text_result(text: String) -> QueryResult {
    QueryResult { columns: vec!["response".into()], rows: vec![vec![Value::Text(text)]], ..Default::default() }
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

/// What a failed response says: the reason Elasticsearch gives, else its
/// text.
fn failure(response: &Response) -> String {
    let body: Option<Json> = serde_json::from_str(&response.text).ok();
    let error = body.as_ref().map(|b| &b["error"]);
    let reason = error.and_then(|e| {
        e["reason"].as_str().map(String::from).or_else(|| e.as_str().map(String::from)).map(|reason| {
            // OpenSearch puts the useful part in `details`.
            match e["details"].as_str().filter(|d| !d.is_empty()) {
                Some(details) => format!("{reason}: {details}"),
                None => reason,
            }
        })
    });
    match (response.status, reason) {
        (401, _) => "Elasticsearch refused the sign-in (HTTP 401): check the user and password, or the API key".into(),
        (_, Some(reason)) => reason,
        (status, None) => format!("HTTP {status}: {}", truncate(&response.text, 500)),
    }
}

/// `GET /path` and its body, when `text` is a request rather than SQL.
fn as_request(text: &str) -> Option<(&str, &str, Option<&str>)> {
    let text = text.trim();
    let (first, body) = text.split_once('\n').map_or((text, None), |(first, body)| (first, Some(body.trim())));
    let (method, path) = first.trim().split_once(char::is_whitespace)?;
    let method = ["GET", "POST", "PUT", "DELETE", "HEAD", "PATCH"].into_iter().find(|m| m.eq_ignore_ascii_case(method))?;
    let path = path.trim();
    (!path.contains(char::is_whitespace)).then_some((method, path, body.filter(|b| !b.is_empty())))
}

/// Indices the user made: not hidden or system ones (`.kibana`, `.ds-…`).
fn shown(name: &str) -> bool {
    !name.starts_with('.') && !name.is_empty()
}

impl Database for Elasticsearch {
    fn dialect(&self) -> Dialect {
        // Its SQL quotes names and strings as PostgreSQL does.
        Dialect::Postgres
    }

    /// Indices and data streams, then aliases (as views).
    fn tables(&self) -> Result<Vec<TableInfo>> {
        let indices = self.call("GET", "/_cat/indices?format=json&h=index&s=index", None)?;
        let mut tables: Vec<TableInfo> = indices
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|i| i["index"].as_str())
            .filter(|name| shown(name))
            .map(TableInfo::new)
            .collect();
        // A data stream's indices are hidden; the stream is what's queried.
        if let Ok(streams) = self.call("GET", "/_data_stream", None) {
            for stream in streams["data_streams"].as_array().map(Vec::as_slice).unwrap_or_default() {
                if let Some(name) = stream["name"].as_str().filter(|name| shown(name)) {
                    tables.push(TableInfo::new(name));
                }
            }
        }
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        let aliases = self.call("GET", "/_cat/aliases?format=json&h=alias", None).unwrap_or_default();
        let mut views: Vec<String> = aliases
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|a| a["alias"].as_str())
            .filter(|name| shown(name))
            .map(String::from)
            .collect();
        views.sort();
        views.dedup();
        tables.extend(views.into_iter().map(|name| TableInfo { kind: TableKind::View, ..TableInfo::new(name) }));
        Ok(tables)
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        Ok(self
            .fields(&table.name)?
            .into_iter()
            .map(|(name, data_type)| ColumnInfo {
                name,
                data_type,
                nullable: true,
                default: None,
                primary_key: false,
                comment: None,
                ..Default::default()
            })
            .collect())
    }

    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let mappings = self.call("GET", "/_mapping", None)?;
        let mut rows = Vec::new();
        for (index, mapping) in mappings.as_object().into_iter().flatten().filter(|(index, _)| shown(index)) {
            let mut fields = Vec::new();
            flatten(&mapping["mappings"]["properties"], "", &mut fields);
            rows.extend(fields.into_iter().map(|(name, kind)| (None, index.clone(), name, kind)));
        }
        Ok(Some(tm_core::group_columns(rows)))
    }

    /// The index as the request that would make it again: its mappings.
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let mappings = self.call("GET", &format!("/{}/_mapping", tm_http::encode(&table.name)), None)?;
        let mapping = mappings.as_object().and_then(|m| m.values().next()).cloned().unwrap_or_default();
        let body = serde_json::to_string_pretty(&json!({ "mappings": mapping["mappings"] }))?;
        Ok(Some(format!("PUT /{}\n{body}", table.name)))
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let index = tm_http::encode(&table.name);
        let count = self.call("GET", &format!("/{index}/_count"), None)?;
        let stats = self.call("GET", &format!("/{index}/_stats/store,docs"), None).unwrap_or_default();
        let total = &stats["_all"]["total"];
        let primaries = &stats["_all"]["primaries"];
        let mut extra = Vec::new();
        if let Some(docs) = primaries["docs"]["count"].as_u64() {
            extra.push(("Documents with nested ones".into(), docs.to_string()));
        }
        if let Some(deleted) = primaries["docs"]["deleted"].as_u64() {
            extra.push(("Deleted, not yet merged away".into(), deleted.to_string()));
        }
        let cat = self.call("GET", &format!("/_cat/indices/{index}?format=json&h=health,pri,rep"), None).unwrap_or_default();
        if let Some(index) = cat.as_array().and_then(|i| i.first()) {
            if let Some(health) = index["health"].as_str() {
                extra.push(("Health".into(), health.into()));
            }
            if let (Some(pri), Some(rep)) = (index["pri"].as_str(), index["rep"].as_str()) {
                extra.push(("Shards".into(), format!("{pri} primary, {rep} replica each")));
            }
        }
        Ok(TableStats {
            rows: count["count"].as_u64(),
            estimated: false,
            size_bytes: total["store"]["size_in_bytes"].as_u64(),
            data_bytes: primaries["store"]["size_in_bytes"].as_u64(),
            extra,
            ..TableStats::default()
        })
    }

    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        match filter.map(str::trim).filter(|f| !f.is_empty()) {
            None => {
                let count = self.call("GET", &format!("/{}/_count", tm_http::encode(&table.name)), None)?;
                count["count"].as_u64().context("no count in the response")
            }
            Some(filter) => {
                let sql = format!("SELECT COUNT(*) FROM {} WHERE {filter}", Dialect::Postgres.qualified(table));
                match self.sql(&sql, 1)?.0.rows.first().and_then(|row| row.first()) {
                    Some(Value::Int(n)) => Ok(*n as u64),
                    other => bail!("COUNT returned {other:?}"),
                }
            }
        }
    }

    /// Its SQL has no OFFSET: the rows before the page are read and dropped.
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        let paged = Dialect::Postgres.select_page(table, filter, order_by, limit + offset, 0);
        let sql = paged.strip_suffix(" OFFSET 0").unwrap_or(&paged);
        let mut result = self.sql(sql, limit + offset)?.0;
        result.rows.drain(..offset.min(result.rows.len()));
        Ok(result)
    }

    /// The search the SQL becomes (`/_sql/translate`), or OpenSearch's plan.
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        let path = match self.flavor {
            Flavor::Elastic => "/_sql/translate",
            Flavor::OpenSearch => "/_plugins/_sql/_explain",
        };
        let plan = self.call("POST", path, Some(&json!({ "query": statement.trim().trim_end_matches(';') })))?;
        Ok(text_result(serde_json::to_string_pretty(&plan)?))
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        Ok(self.execute_limited(sql, usize::MAX)?.0)
    }

    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let started = Instant::now();
        if let Some((method, path, body)) = as_request(sql) {
            let mut result = self.rest(method, path, body)?;
            let more = result.rows.len() > limit;
            result.rows.truncate(limit);
            result.elapsed = started.elapsed();
            return Ok((result, more));
        }
        let mut last = (QueryResult { affected: Some(0), ..Default::default() }, false);
        for range in tm_sql::split(sql, Dialect::Postgres) {
            let statement = sql[range].trim().trim_end_matches(';');
            let result = self.sql(statement, limit)?;
            if result.0.has_rows() || !last.0.has_rows() {
                last = result;
            }
        }
        last.0.elapsed = started.elapsed();
        Ok(last)
    }

    fn stream(&self, sql: &str, size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        let size = size.max(1);
        let mut held: Vec<Vec<Value>> = Vec::new();
        let mut going = true;
        self.sql_pages(sql.trim().trim_end_matches(';'), &mut |_, rows| {
            held.extend(rows);
            while going && held.len() >= size {
                let rest = held.split_off(size);
                going = batch(std::mem::replace(&mut held, rest))?;
            }
            Ok(going)
        })?;
        if going && !held.is_empty() {
            batch(held)?;
        }
        Ok(())
    }

    fn execute_in_transaction(&self, _statements: &[String]) -> Result<u64> {
        bail!("Elasticsearch's SQL only reads: change documents with requests such as POST /index/_update/ID")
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

    fn elastic(server: &Server) -> Elasticsearch {
        Elasticsearch::new(server.url(), authorization("elastic", "pw"), false)
    }

    #[test]
    fn addresses_and_sign_ins() {
        assert_eq!(base_url("", 0, false), "http://127.0.0.1:9200");
        assert_eq!(base_url("es.local", 9243, true), "https://es.local:9243");
        assert_eq!(base_url("https://x.es.io:443/", 9200, false), "https://x.es.io:443");
        assert_eq!(authorization("elastic", "pw").as_deref(), Some("Basic ZWxhc3RpYzpwdw=="));
        assert_eq!(authorization("", "a2V5").as_deref(), Some("ApiKey a2V5"));
        assert_eq!(authorization("", ""), None);
    }

    #[test]
    fn requests_are_told_from_sql() {
        assert_eq!(as_request("GET /_cat/indices"), Some(("GET", "/_cat/indices", None)));
        let search = "get orders/_search\n{ \"size\": 1 }\n";
        assert_eq!(as_request(search), Some(("GET", "orders/_search", Some("{ \"size\": 1 }"))));
        assert_eq!(as_request("SELECT * FROM orders"), None);
        assert_eq!(as_request("DELETE FROM orders WHERE x"), None, "SQL, not a request");
    }

    #[test]
    fn sql_reads_page_by_page_and_closes_its_cursor() {
        let server = Server::start(|request| {
            let body = request.json();
            match (request.url.as_str(), body["cursor"].as_str()) {
                ("/_sql/close", _) => (200, "{\"succeeded\": true}".into()),
                (_, Some("c1")) => (200, json!({ "rows": [[3, "Linus", null]], "cursor": "c2" }).to_string()),
                (_, Some("c2")) => (200, json!({ "rows": [[4, "Ken", 2.5]] }).to_string()),
                _ if body["query"].as_str().unwrap().contains("nope") => (
                    400,
                    json!({ "error": { "type": "verification_exception", "reason": "Found 1 problem\nline 1:15: Unknown index [nope]" }, "status": 400 }).to_string(),
                ),
                _ => (
                    200,
                    json!({
                        "columns": [{ "name": "id", "type": "long" }, { "name": "name", "type": "text" }, { "name": "score", "type": "float" }],
                        "rows": [[1, "Ada", 1.5], [2, "Grace", null]],
                        "cursor": "c1",
                    })
                    .to_string(),
                ),
            }
        });
        let db = elastic(&server);
        let all = db.execute("SELECT * FROM people").unwrap();
        assert_eq!(all.columns, ["id", "name", "score"]);
        assert_eq!(all.rows.len(), 4);
        assert_eq!(all.rows[3], vec![Value::Int(4), Value::from("Ken"), Value::Float(2.5)]);
        let first = &server.requests()[0];
        assert_eq!((first.url.as_str(), first.header("authorization")), ("/_sql?format=json", Some("Basic ZWxhc3RpYzpwdw==")));
        assert_eq!(first.json()["field_multi_value_leniency"], true);

        // Stopping early closes the cursor.
        let (some, more) = db.execute_limited("SELECT * FROM people", 2).unwrap();
        assert_eq!((some.rows.len(), more), (2, true));
        assert_eq!(server.requests().last().unwrap().url, "/_sql/close");

        let error = db.execute("SELECT * FROM nope").unwrap_err().to_string();
        assert_eq!(error, "Found 1 problem\nline 1:15: Unknown index [nope]");
        assert!(!db.can_edit());
    }

    #[test]
    fn a_page_reads_past_the_rows_before_it() {
        let server = Server::start(|_| {
            let rows: Vec<Json> = (1..=5).map(|n| json!([n])).collect();
            (200, json!({ "columns": [{ "name": "n", "type": "long" }], "rows": rows }).to_string())
        });
        let db = elastic(&server);
        let page = db.page(&TableInfo::new("logs-2026"), Some("n > 0"), Some(("n", true)), 2, 3).unwrap();
        assert_eq!(page.rows, vec![vec![Value::Int(4)], vec![Value::Int(5)]]);
        let sent = server.requests()[0].json()["query"].as_str().unwrap().to_string();
        assert_eq!(sent, "SELECT * FROM \"logs-2026\" WHERE n > 0 ORDER BY \"n\" ASC LIMIT 5");
    }

    #[test]
    fn indices_streams_and_aliases_are_tables_and_views() {
        let server = Server::start(|request| match request.url.split('?').next().unwrap() {
            "/_cat/indices" => (200, json!([{ "index": "orders" }, { "index": ".kibana_1" }, { "index": ".ds-logs-000001" }]).to_string()),
            "/_data_stream" => (200, json!({ "data_streams": [{ "name": "logs" }] }).to_string()),
            "/_cat/aliases" => (200, json!([{ "alias": "recent" }, { "alias": "recent" }, { "alias": ".security" }]).to_string()),
            "/orders/_mapping" => (
                200,
                json!({ "orders": { "mappings": { "properties": {
                    "total": { "type": "double" },
                    "note": { "type": "text", "fields": { "keyword": { "type": "keyword" } } },
                    "customer": { "properties": { "name": { "type": "keyword" }, "address": { "properties": { "city": { "type": "keyword" } } } } },
                    "lines": { "type": "nested", "properties": { "sku": { "type": "keyword" } } },
                } } } })
                .to_string(),
            ),
            other => panic!("{other}"),
        });
        let db = elastic(&server);
        let tables = db.tables().unwrap();
        let names: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        assert_eq!(names, [("logs", TableKind::Table), ("orders", TableKind::Table), ("recent", TableKind::View)]);
        let columns: Vec<_> = db.columns(&TableInfo::new("orders")).unwrap().into_iter().map(|c| (c.name, c.data_type)).collect();
        let expected = [
            ("total", "double"),
            ("note", "text"),
            ("customer.name", "keyword"),
            ("customer.address.city", "keyword"),
            ("lines", "nested"),
            ("lines.sku", "keyword"),
        ];
        assert_eq!(columns, expected.map(|(n, t)| (n.to_string(), t.to_string())));
        let ddl = db.ddl(&TableInfo::new("orders")).unwrap().unwrap();
        assert!(ddl.starts_with("PUT /orders\n{\n  \"mappings\""), "{ddl}");
    }

    #[test]
    fn a_search_request_gives_its_hits_as_rows() {
        let server = Server::start(|request| match request.method.as_str() {
            "GET" => (
                200,
                json!({ "took": 3, "hits": { "total": { "value": 2 }, "hits": [
                    { "_index": "orders", "_id": "a1", "_score": 1.2, "_source": { "total": 9.5, "tags": ["gift"] } },
                    { "_index": "orders", "_id": "a2", "_score": 0.7, "_source": { "note": "x" } },
                ] } })
                .to_string(),
            ),
            _ => (404, json!({ "error": { "type": "index_not_found_exception", "reason": "no such index [nope]" }, "status": 404 }).to_string()),
        });
        let db = elastic(&server);
        let hits = db.execute("GET /orders/_search\n{\"query\": {\"match_all\": {}}}").unwrap();
        assert_eq!(hits.columns, ["_index", "_id", "_score", "total", "tags", "note"]);
        assert_eq!(hits.rows[0][4], Value::from("[\"gift\"]"));
        assert_eq!(hits.rows[1][5], Value::from("x"));
        let sent = &server.requests()[0];
        assert_eq!((sent.url.as_str(), sent.body.as_str()), ("/orders/_search", "{\"query\": {\"match_all\": {}}}"));

        let error = db.execute("DELETE /nope").unwrap_err().to_string();
        assert_eq!(error, "no such index [nope]");
    }

    #[test]
    fn opensearch_has_its_own_sql_endpoint() {
        let server = Server::start(|_| {
            (200, json!({ "schema": [{ "name": "n", "type": "long" }], "datarows": [[1], [2]], "total": 2, "size": 2, "status": 200 }).to_string())
        });
        let db = Elasticsearch::new(server.url(), None, true);
        let result = db.execute("SELECT n FROM t").unwrap();
        assert_eq!((result.columns.clone(), result.rows.len()), (vec!["n".to_string()], 2));
        let sent = &server.requests()[0];
        assert_eq!((sent.url.as_str(), sent.header("authorization")), ("/_plugins/_sql?format=jdbc", None));
    }
}
