//! Cloudflare D1 driver, over the Cloudflare API's `/raw` query endpoint.
//!
//! D1 is SQLite underneath, so the schema comes from `sqlite_master` and
//! PRAGMAs. Grid edits go out as one request; the HTTP API doesn't promise
//! that several statements apply all or nothing, so the app says so before
//! committing.

use std::time::Instant;

use anyhow::{Result, bail};
use serde_json::{Value as Json, json};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, ForeignKey, IndexInfo, QueryResult, TableInfo, TableKind,
    TriggerInfo, Value,
};
use tm_http::{Http, truncate};

pub const API: &str = "https://api.cloudflare.com/client/v4";

pub struct D1 {
    http: Http,
    url: String,
    token: String,
}

impl D1 {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let account = config.option("account_id").trim();
        let database = config.database.trim();
        if account.is_empty() || database.is_empty() {
            bail!("D1 needs an account ID and a database ID (from the Cloudflare dashboard or `wrangler d1 list`)");
        }
        if config.password.is_empty() {
            bail!("D1 needs an API token with D1 edit (or read) permission");
        }
        let db = Self::new(API, account, database, &config.password);
        db.query("SELECT 1")?;
        Ok(db)
    }

    pub fn new(api: &str, account: &str, database: &str, token: &str) -> Self {
        Self {
            http: Http::new(),
            url: format!(
                "{api}/accounts/{}/d1/database/{}/raw",
                tm_http::encode(account),
                tm_http::encode(database)
            ),
            token: token.into(),
        }
    }

    /// Run SQL (one or more statements); one result per statement.
    fn query_all(&self, sql: &str) -> Result<Vec<QueryResult>> {
        let started = Instant::now();
        let auth = format!("Bearer {}", self.token);
        let response = self
            .http
            .post_json(&self.url, &[("Authorization", &auth)], &json!({ "sql": sql }))?;
        let body = response.json().ok();
        let success = body.as_ref().is_some_and(|b| b["success"] == true);
        if !response.ok() || !success {
            let messages: Vec<String> = body
                .as_ref()
                .and_then(|b| b["errors"].as_array())
                .map(|errors| {
                    errors
                        .iter()
                        .map(|e| e["message"].as_str().map(String::from).unwrap_or_else(|| e.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if messages.is_empty() {
                bail!("HTTP {}: {}", response.status, truncate(&response.text, 500));
            }
            bail!("{}", messages.join("\n"));
        }
        let body = body.unwrap();
        let elapsed = started.elapsed();
        Ok(body["result"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|result| {
                let columns: Vec<String> = result["results"]["columns"]
                    .as_array()
                    .map(|c| c.iter().map(|c| c.as_str().unwrap_or_default().to_string()).collect())
                    .unwrap_or_default();
                if columns.is_empty() {
                    return QueryResult {
                        affected: Some(result["meta"]["changes"].as_u64().unwrap_or(0)),
                        elapsed,
                        ..Default::default()
                    };
                }
                let rows = result["results"]["rows"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .map(|row| row.as_array().map(Vec::as_slice).unwrap_or_default().iter().map(value).collect())
                            .collect()
                    })
                    .unwrap_or_default();
                QueryResult {
                    columns,
                    rows,
                    affected: None,
                    elapsed,
                }
            })
            .collect())
    }

    fn query(&self, sql: &str) -> Result<QueryResult> {
        Ok(self.query_all(sql)?.pop().unwrap_or_default())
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
}

fn value(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n.as_i64().map(Value::Int).unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN))),
        Json::String(s) => Value::Text(s.clone()),
        // BLOBs arrive as arrays of bytes.
        Json::Array(items) if items.iter().all(|i| i.as_u64().is_some_and(|b| b < 256)) => {
            Value::Blob(items.iter().map(|i| i.as_u64().unwrap() as u8).collect())
        }
        other => Value::Text(other.to_string()),
    }
}

fn quoted(name: &str) -> String {
    Dialect::Sqlite.quote_str(name)
}

impl Database for D1 {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        Ok(self
            .strings(
                "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') \
                 AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%' AND name <> 'd1_migrations' \
                 ORDER BY type = 'view', name",
            )?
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

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        // seq, name, unique, origin, partial
        let list = self.strings(&format!("PRAGMA index_list({})", quoted(&table.name)))?;
        let mut indexes = Vec::new();
        for row in list {
            let columns = self
                .strings(&format!("PRAGMA index_info({})", quoted(&row[1])))?
                .into_iter()
                .map(|c| c[2].clone())
                .collect();
            indexes.push(IndexInfo {
                name: row[1].clone(),
                columns,
                unique: row[2] == "1",
                primary: row[3] == "pk",
                ..Default::default()
            });
        }
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        // id, seq, table, from, to, on_update, on_delete, match
        let rows = self.strings(&format!("PRAGMA foreign_key_list({})", quoted(&table.name)))?;
        let mut keys: Vec<(String, ForeignKey)> = Vec::new();
        for row in rows {
            let key = match keys.iter_mut().find(|(id, _)| *id == row[0]) {
                Some((_, key)) => key,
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
                    &mut keys.last_mut().unwrap().1
                }
            };
            key.columns.push(row[3].clone());
            key.ref_columns.push(row[4].clone());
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

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let results = self.query_all(sql)?;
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

    /// One request with every statement.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let sql = statements.join(";\n");
        Ok(self.query_all(&sql)?.iter().filter_map(|r| r.affected).sum())
    }

    fn edits_are_atomic(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_http::mock::Server;

    fn reply(results: Json) -> (u16, String) {
        (200, json!({ "success": true, "errors": [], "messages": [], "result": results }).to_string())
    }

    #[test]
    fn runs_statements_and_reads_results() {
        let server = Server::start(|request| {
            let sql = request.json()["sql"].as_str().unwrap().to_string();
            if sql.contains("bad") {
                return (400, json!({ "success": false, "errors": [{ "code": 7500, "message": "near \"bad\": syntax error" }] }).to_string());
            }
            if sql.starts_with("PRAGMA table_info") {
                return reply(json!([{ "success": true, "meta": {}, "results": {
                    "columns": ["cid", "name", "type", "notnull", "dflt_value", "pk"],
                    "rows": [[0, "id", "INTEGER", 0, null, 1], [1, "name", "TEXT", 1, "'x'", 0]] } }]));
            }
            reply(json!([
                { "success": true, "meta": { "changes": 2 }, "results": { "columns": [], "rows": [] } },
                { "success": true, "meta": { "changes": 0 }, "results": {
                    "columns": ["id", "name", "score", "data"],
                    "rows": [[1, "Ada", 1.5, [1, 255]], [2, null, 2, []]] } },
            ]))
        });
        let db = D1::new(server.url(), "acc", "db-1", "tok");
        let result = db.execute("UPDATE t SET x = 1; SELECT * FROM t").unwrap();
        assert_eq!(result.columns, vec!["id", "name", "score", "data"]);
        assert_eq!(result.rows[0], vec![Value::Int(1), Value::from("Ada"), Value::Float(1.5), Value::Blob(vec![1, 255])]);
        assert_eq!(result.rows[1][1], Value::Null);

        let columns = db.columns(&TableInfo::new("t")).unwrap();
        assert!(columns[0].primary_key && columns[0].nullable && !columns[1].nullable);
        assert_eq!(columns[1].default.as_deref(), Some("'x'"));

        let error = db.execute("bad").unwrap_err().to_string();
        assert!(error.contains("syntax error"), "{error}");
        let request = &server.requests()[0];
        assert_eq!(request.url, "/accounts/acc/d1/database/db-1/raw");
        assert_eq!(request.header("authorization"), Some("Bearer tok"));
        assert!(db.can_edit() && !db.edits_are_atomic());
    }

    #[test]
    fn counts_writes() {
        let server = Server::start(|_| {
            reply(json!([{ "success": true, "meta": { "changes": 3 }, "results": { "columns": [], "rows": [] } }]))
        });
        let db = D1::new(server.url(), "a", "b", "c");
        let result = db.execute("DELETE FROM t").unwrap();
        assert_eq!((result.has_rows(), result.affected), (false, Some(3)));
        assert_eq!(db.execute_in_transaction(&["DELETE FROM t".into(), "DELETE FROM u".into()]).unwrap(), 3);
        assert_eq!(server.requests().last().unwrap().json()["sql"], "DELETE FROM t;\nDELETE FROM u");
    }
}
