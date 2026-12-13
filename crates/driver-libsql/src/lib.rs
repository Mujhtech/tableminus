//! libSQL driver: Turso databases, and `sqld` or `turso dev` servers, over
//! the Hrana protocol's HTTP pipeline (`POST /v2/pipeline`).
//!
//! libSQL is SQLite underneath, so the schema comes from `sqlite_master`
//! and PRAGMAs. Statements go out as one batch whose steps each run only
//! when the one before succeeded, so a request stops at its first error as
//! SQLite would; grid edits are a batch between BEGIN and COMMIT, rolled
//! back when a step fails.

use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use serde_json::{Value as Json, json};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, ForeignKey, IndexInfo, QueryResult, TableColumns, TableInfo,
    TableKind, TriggerInfo, Value,
};
use tm_http::{Http, truncate};

pub struct Libsql {
    http: Http,
    /// The pipeline endpoint.
    url: String,
    token: String,
}

/// The HTTP address of a database written as Turso gives it
/// (`libsql://db-org.turso.io`), as a WebSocket URL, or bare: Turso's
/// over HTTPS, a server on this machine over plain HTTP.
pub fn http_url(address: &str) -> Option<String> {
    let address = address.trim().trim_end_matches('/');
    let (scheme, rest) = match address.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => {
            let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
            let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]") || host.ends_with(".local");
            (if local { "http" } else { "https" }.to_string(), address)
        }
    };
    let scheme = match scheme.as_str() {
        "libsql" | "https" | "wss" => "https",
        "http" | "ws" => "http",
        _ => return None,
    };
    // The token some URLs carry goes in the header instead.
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    (!rest.is_empty()).then(|| format!("{scheme}://{rest}"))
}

impl Libsql {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let base = http_url(&config.host)
            .context("libSQL needs the database's URL, such as libsql://db-org.turso.io or http://127.0.0.1:8080")?;
        let db = Self::new(&base, &config.password);
        db.run(&["SELECT 1".into()]).context("connecting to libSQL")?;
        Ok(db)
    }

    pub fn new(base: &str, token: &str) -> Self {
        Self { http: Http::new(), url: format!("{}/v2/pipeline", base.trim_end_matches('/')), token: token.into() }
    }

    /// Run a batch of `steps` in a stream of its own: each step's result,
    /// or the error that stopped it (`None` for a step that didn't run).
    fn batch(&self, steps: Vec<Json>) -> Result<(Vec<Option<Json>>, Vec<Option<String>>)> {
        let body = json!({
            "baton": null,
            "requests": [{ "type": "batch", "batch": { "steps": steps } }, { "type": "close" }],
        });
        let auth = format!("Bearer {}", self.token);
        let headers: &[(&str, &str)] = if self.token.is_empty() { &[] } else { &[("Authorization", &auth)] };
        let response = self.http.post_json(&self.url, headers, &body)?;
        if !response.ok() {
            let said = response.json().ok().and_then(|body| body["error"].as_str().map(String::from));
            match (response.status, said) {
                (401 | 403, _) => bail!("libSQL refused the token (HTTP {}): check the auth token", response.status),
                (_, Some(said)) => bail!("{said}"),
                _ => bail!("HTTP {}: {}", response.status, truncate(&response.text, 500)),
            }
        }
        let body = response.json()?;
        let first = &body["results"][0];
        if first["type"] == "error" {
            bail!("{}", error_message(&first["error"]));
        }
        let result = &first["response"]["result"];
        let results = result["step_results"].as_array().cloned().unwrap_or_default();
        let errors = result["step_errors"].as_array().cloned().unwrap_or_default();
        Ok((
            results.into_iter().map(|r| (!r.is_null()).then_some(r)).collect(),
            errors.iter().map(|e| (!e.is_null()).then(|| error_message(e))).collect(),
        ))
    }

    /// Run `statements` in order, stopping at the first that fails: one
    /// result each.
    fn run(&self, statements: &[String]) -> Result<Vec<QueryResult>> {
        let started = Instant::now();
        let steps = statements
            .iter()
            .enumerate()
            .map(|(ix, sql)| step(sql, (ix > 0).then(|| json!({ "type": "ok", "step": ix - 1 }))))
            .collect();
        let (results, errors) = self.batch(steps)?;
        if let Some(error) = errors.into_iter().flatten().next() {
            bail!("{error}");
        }
        let elapsed = started.elapsed();
        Ok(results.iter().map(|result| read(result.as_ref(), elapsed)).collect())
    }

    /// Each query's rows as text (NULL as empty), all in one request.
    fn strings_each(&self, queries: &[String]) -> Result<Vec<Vec<Vec<String>>>> {
        let (results, errors) = self.batch(queries.iter().map(|sql| step(sql, None)).collect())?;
        if let Some(error) = errors.into_iter().flatten().next() {
            bail!("{error}");
        }
        Ok(results
            .iter()
            .map(|result| {
                read(result.as_ref(), Default::default())
                    .rows
                    .into_iter()
                    .map(|row| row.into_iter().map(|v| if v.is_null() { String::new() } else { v.to_string() }).collect())
                    .collect()
            })
            .collect())
    }

    fn strings(&self, sql: &str) -> Result<Vec<Vec<String>>> {
        Ok(self.strings_each(&[sql.to_string()])?.pop().unwrap_or_default())
    }
}

/// A batch step running `sql`, when `condition` holds.
fn step(sql: &str, condition: Option<Json>) -> Json {
    let mut step = json!({ "stmt": { "sql": sql, "want_rows": true } });
    if let Some(condition) = condition {
        step["condition"] = condition;
    }
    step
}

fn error_message(error: &Json) -> String {
    let message = error["message"].as_str().map(String::from).unwrap_or_else(|| error.to_string());
    // `SQLite error: no such table: x` as SQLite itself says it.
    message.strip_prefix("SQLite error: ").map(String::from).unwrap_or(message)
}

/// A statement's result: rows when it has columns, else what it changed.
fn read(result: Option<&Json>, elapsed: std::time::Duration) -> QueryResult {
    let Some(result) = result else {
        return QueryResult { affected: Some(0), elapsed, ..Default::default() };
    };
    let columns: Vec<String> = result["cols"]
        .as_array()
        .map(|cols| cols.iter().map(|c| c["name"].as_str().unwrap_or_default().to_string()).collect())
        .unwrap_or_default();
    if columns.is_empty() {
        let affected = result["affected_row_count"].as_u64().unwrap_or(0);
        return QueryResult { affected: Some(affected), elapsed, ..Default::default() };
    }
    let rows = result["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| row.as_array().map(Vec::as_slice).unwrap_or_default().iter().map(value).collect())
                .collect()
        })
        .unwrap_or_default();
    QueryResult { columns, rows, affected: None, elapsed }
}

/// A Hrana value: integers come as text (they may not fit a double), blobs
/// as base64.
fn value(json: &Json) -> Value {
    let typed = match json["type"].as_str().unwrap_or_default() {
        "integer" => json["value"].as_str().and_then(|n| n.parse().ok()).map(Value::Int),
        "float" => json["value"].as_f64().map(Value::Float),
        "text" => json["value"].as_str().map(Value::from),
        "blob" => json["base64"].as_str().and_then(|text| {
            let text = text.trim_end_matches('=');
            base64::engine::general_purpose::STANDARD_NO_PAD.decode(text).ok().map(Value::Blob)
        }),
        _ => None,
    };
    typed.unwrap_or(Value::Null)
}

fn quoted(name: &str) -> String {
    Dialect::Sqlite.quote_str(name)
}

/// Tables of SQLite's and libSQL's own.
const OWN: &str = "name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name NOT LIKE 'libsql\\_%' ESCAPE '\\' \
                   AND name NOT LIKE '\\_litestream%' ESCAPE '\\'";

impl Database for Libsql {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        Ok(self
            .strings(&format!(
                "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') AND {OWN} \
                 ORDER BY type = 'view', name"
            ))?
            .into_iter()
            .map(|row| TableInfo {
                kind: if row[1] == "view" { TableKind::View } else { TableKind::Table },
                ..TableInfo::new(row[0].clone())
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        // cid, name, type, notnull, dflt_value, pk
        Ok(self
            .strings(&format!("PRAGMA table_info({})", quoted(&table.name)))?
            .into_iter()
            .map(|row| ColumnInfo {
                name: row[1].clone(),
                data_type: row[2].clone(),
                nullable: row[3] == "0",
                default: (!row[4].is_empty()).then(|| row[4].clone()),
                primary_key: row[5] != "0",
                comment: None,
                ..Default::default()
            })
            .collect())
    }

    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let rows = self.strings(&format!(
            "SELECT m.name, p.name, p.type FROM sqlite_master m JOIN pragma_table_info(m.name) p \
             WHERE m.type IN ('table', 'view') AND m.{} ORDER BY m.name, p.cid",
            OWN.replace(" AND name", " AND m.name")
        ))?;
        Ok(Some(tm_core::group_columns(rows.into_iter().map(|row| (None, row[0].clone(), row[1].clone(), row[2].clone())))))
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        // seq, name, unique, origin, partial
        let list = self.strings(&format!("PRAGMA index_list({})", quoted(&table.name)))?;
        // Every index's columns in one request.
        let queries: Vec<String> = list.iter().map(|row| format!("PRAGMA index_info({})", quoted(&row[1]))).collect();
        let columns = if queries.is_empty() { Vec::new() } else { self.strings_each(&queries)? };
        Ok(list
            .into_iter()
            .zip(columns)
            .map(|(row, columns)| IndexInfo {
                name: row[1].clone(),
                columns: columns.into_iter().map(|c| c[2].clone()).collect(),
                unique: row[2] == "1",
                primary: row[3] == "pk",
                ..Default::default()
            })
            .collect())
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        // id, seq, table, from, to, on_update, on_delete, match
        let rows = self.strings(&format!("PRAGMA foreign_key_list({})", quoted(&table.name)))?;
        let mut keys: Vec<(String, ForeignKey)> = Vec::new();
        for row in rows {
            let ix = match keys.iter().position(|(id, _)| *id == row[0]) {
                Some(ix) => ix,
                None => {
                    keys.push((
                        row[0].clone(),
                        ForeignKey {
                            name: format!("fk_{}_{}", table.name, row[0]),
                            columns: vec![],
                            ref_table: TableInfo::new(row[2].clone()),
                            ref_columns: vec![],
                            on_update: (row[5] != "NO ACTION").then(|| row[5].clone()),
                            on_delete: (row[6] != "NO ACTION").then(|| row[6].clone()),
                            ..Default::default()
                        },
                    ));
                    keys.len() - 1
                }
            };
            keys[ix].1.columns.push(row[3].clone());
            keys[ix].1.ref_columns.push(row[4].clone());
        }
        Ok(keys.into_iter().map(|(_, key)| key).collect())
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let rows = self.strings(&format!(
            "SELECT sql FROM sqlite_master WHERE tbl_name = {} AND sql IS NOT NULL \
             ORDER BY type NOT IN ('table', 'view'), name",
            quoted(&table.name)
        ))?;
        let parts: Vec<String> = rows.into_iter().map(|r| format!("{};", r[0])).collect();
        Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
    }

    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        Ok(self
            .strings(&format!(
                "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = {} ORDER BY name",
                quoted(&table.name)
            ))?
            .into_iter()
            .map(|row| TriggerInfo {
                timing: tm_sql::trigger_timing(&row[1]),
                name: row[0].clone(),
                definition: Some(format!("{};", row[1])),
            })
            .collect())
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let statements: Vec<String> =
            tm_sql::split(sql, Dialect::Sqlite).into_iter().map(|range| sql[range].to_string()).collect();
        if statements.is_empty() {
            return Ok(QueryResult { affected: Some(0), ..Default::default() });
        }
        let results = self.run(&statements)?;
        let affected = results.iter().filter_map(|r| r.affected).sum();
        let mut last = results
            .into_iter()
            .rev()
            .find(QueryResult::has_rows)
            .unwrap_or(QueryResult { affected: Some(affected), ..Default::default() });
        last.elapsed = started.elapsed();
        Ok(last)
    }

    /// One batch: BEGIN, each statement while the last succeeded, then
    /// COMMIT, or ROLLBACK when anything failed.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let ok = |step: usize| json!({ "type": "ok", "step": step });
        let mut steps = vec![step("BEGIN", None)];
        steps.extend(statements.iter().enumerate().map(|(ix, sql)| step(sql, Some(ok(ix)))));
        let commit = steps.len();
        steps.push(step("COMMIT", Some(ok(commit - 1))));
        steps.push(step("ROLLBACK", Some(json!({ "type": "not", "cond": ok(commit) }))));
        let (results, errors) = self.batch(steps)?;
        if let Some(error) = errors.into_iter().take(commit + 1).flatten().next() {
            bail!("{error}");
        }
        Ok(results[1..commit].iter().map(|result| read(result.as_ref(), Default::default()).affected.unwrap_or(0)).sum())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_http::mock::{Request, Server};

    /// A pipeline's reply to a batch of these step results and errors.
    fn reply(results: Vec<Json>, errors: Vec<Json>) -> (u16, String) {
        let batch = json!({ "type": "batch", "result": { "step_results": results, "step_errors": errors } });
        let body = json!({
            "baton": null, "base_url": null,
            "results": [{ "type": "ok", "response": batch }, { "type": "ok", "response": { "type": "close" } }],
        });
        (200, body.to_string())
    }

    fn rows(cols: &[&str], rows: Json) -> Json {
        let cols: Vec<Json> = cols.iter().map(|c| json!({ "name": c, "decltype": null })).collect();
        json!({ "cols": cols, "rows": rows, "affected_row_count": 0, "last_insert_rowid": null })
    }

    fn changed(n: u64) -> Json {
        json!({ "cols": [], "rows": [], "affected_row_count": n, "last_insert_rowid": null })
    }

    fn sqls(request: &Request) -> Vec<String> {
        let steps = request.json()["requests"][0]["batch"]["steps"].as_array().unwrap().clone();
        steps.iter().map(|s| s["stmt"]["sql"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn database_urls_become_http_addresses() {
        assert_eq!(http_url("libsql://shop-acme.turso.io").as_deref(), Some("https://shop-acme.turso.io"));
        assert_eq!(http_url("libsql://shop-acme.turso.io?authToken=x").as_deref(), Some("https://shop-acme.turso.io"));
        assert_eq!(http_url("wss://shop-acme.turso.io/").as_deref(), Some("https://shop-acme.turso.io"));
        assert_eq!(http_url("http://127.0.0.1:8080").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(http_url("127.0.0.1:8080").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(http_url("shop-acme.turso.io").as_deref(), Some("https://shop-acme.turso.io"));
        assert_eq!(http_url(""), None);
        assert_eq!(http_url("postgres://x"), None);
    }

    #[test]
    fn statements_run_in_order_and_stop_at_an_error() {
        let server = Server::start(|request| {
            let sqls = sqls(request);
            if sqls.iter().any(|s| s.contains("nope")) {
                let error = json!({ "message": "SQLite error: no such table: nope", "code": "SQLITE_ERROR" });
                return reply(vec![changed(1), Json::Null, Json::Null], vec![Json::Null, error, Json::Null]);
            }
            reply(
                vec![
                    changed(2),
                    rows(
                        &["id", "name", "score", "data", "big"],
                        json!([
                            [{ "type": "integer", "value": "1" }, { "type": "text", "value": "Ada" },
                             { "type": "float", "value": 1.5 }, { "type": "blob", "base64": "Af8" },
                             { "type": "integer", "value": "9007199254740993" }],
                            [{ "type": "integer", "value": "2" }, { "type": "null" },
                             { "type": "float", "value": 2.0 }, { "type": "null" }, { "type": "null" }],
                        ]),
                    ),
                ],
                vec![Json::Null, Json::Null],
            )
        });
        let db = Libsql::new(server.url(), "tok");
        let result = db.execute("UPDATE t SET x = 1; SELECT * FROM t").unwrap();
        assert_eq!(result.columns, vec!["id", "name", "score", "data", "big"]);
        let first = vec![
            Value::Int(1),
            Value::from("Ada"),
            Value::Float(1.5),
            Value::Blob(vec![1, 255]),
            Value::Int(9007199254740993),
        ];
        assert_eq!(result.rows[0], first);
        assert_eq!(result.rows[1][1], Value::Null);

        let request = &server.requests()[0];
        assert_eq!((request.url.as_str(), request.header("authorization")), ("/v2/pipeline", Some("Bearer tok")));
        let steps = request.json()["requests"][0]["batch"]["steps"].clone();
        assert_eq!(sqls(request), ["UPDATE t SET x = 1", "SELECT * FROM t"]);
        assert!(steps[0].get("condition").is_none());
        assert_eq!(steps[1]["condition"], json!({ "type": "ok", "step": 0 }));

        let error = db.execute("DELETE FROM t; SELECT * FROM nope; SELECT 1").unwrap_err().to_string();
        assert_eq!(error, "no such table: nope");
    }

    #[test]
    fn edits_commit_together_or_roll_back() {
        let server = Server::start(|request| {
            let n = sqls(request).len();
            if sqls(request).iter().any(|s| s.contains("bad")) {
                let mut errors = vec![Json::Null; n];
                errors[2] = json!({ "message": "UNIQUE constraint failed: t.id" });
                let mut results = vec![Json::Null; n];
                (results[0], results[1], results[n - 1]) = (changed(0), changed(1), changed(0));
                return reply(results, errors);
            }
            reply(vec![changed(0), changed(1), changed(2), changed(0), Json::Null], vec![Json::Null; n])
        });
        let db = Libsql::new(server.url(), "");
        let statements = ["UPDATE t SET x = 1".to_string(), "DELETE FROM t WHERE id > 3".to_string()];
        assert_eq!(db.execute_in_transaction(&statements).unwrap(), 3);
        let request = &server.requests()[0];
        assert_eq!(request.header("authorization"), None, "no token, no header");
        assert_eq!(sqls(request), ["BEGIN", &statements[0], &statements[1], "COMMIT", "ROLLBACK"]);
        let steps = request.json()["requests"][0]["batch"]["steps"].clone();
        assert_eq!(steps[3]["condition"], json!({ "type": "ok", "step": 2 }));
        assert_eq!(steps[4]["condition"], json!({ "type": "not", "cond": { "type": "ok", "step": 3 } }));

        let failing = ["UPDATE t SET x = 1".to_string(), "INSERT bad".to_string()];
        let error = db.execute_in_transaction(&failing).unwrap_err().to_string();
        assert_eq!(error, "UNIQUE constraint failed: t.id");
        assert!(db.can_edit() && db.edits_are_atomic());
    }

    #[test]
    fn a_refused_token_says_so() {
        let server = Server::start(|_| (401, "{\"error\":\"Unauthorized\"}".into()));
        let error = Libsql::new(server.url(), "old").execute("SELECT 1").unwrap_err().to_string();
        assert!(error.contains("refused the token"), "{error}");
    }

    #[test]
    fn an_index_reads_its_columns_in_the_same_request() {
        let server = Server::start(|request| {
            let sqls = sqls(request);
            if sqls[0].starts_with("PRAGMA index_list") {
                let list = rows(
                    &["seq", "name", "unique", "origin", "partial"],
                    json!([[{ "type": "integer", "value": "0" }, { "type": "text", "value": "by_email" },
                            { "type": "integer", "value": "1" }, { "type": "text", "value": "c" },
                            { "type": "integer", "value": "0" }]]),
                );
                return reply(vec![list], vec![Json::Null]);
            }
            let info = rows(
                &["seqno", "cid", "name"],
                json!([[{ "type": "integer", "value": "0" }, { "type": "integer", "value": "2" },
                        { "type": "text", "value": "email" }]]),
            );
            reply(vec![info], vec![Json::Null])
        });
        let indexes = Libsql::new(server.url(), "t").indexes(&TableInfo::new("users")).unwrap();
        assert_eq!(indexes[0].name, "by_email");
        assert_eq!((indexes[0].unique, indexes[0].columns.clone()), (true, vec!["email".to_string()]));
        assert_eq!(server.requests().len(), 2);
    }
}
