//! Google BigQuery driver, over the BigQuery REST API.
//!
//! Sign-in, in order: the service-account key file in the connection, the
//! key file named by `GOOGLE_APPLICATION_CREDENTIALS`, or the account the
//! `gcloud` CLI is signed in with (`gcloud auth print-access-token`).
//! Grid edits commit as one multi-statement transaction.

use std::{
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value as Json, json};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, ForeignKey, IndexInfo, ObjectInfo, ObjectKind, QueryResult,
    TableInfo, TableKind, TableStats, Value,
};
use tm_http::{Http, encode, truncate};

pub const API: &str = "https://bigquery.googleapis.com/bigquery/v2";
const SCOPE: &str = "https://www.googleapis.com/auth/bigquery";
/// Rows a statement returns at most.
const MAX_ROWS: usize = 5000;

pub enum Auth {
    ServiceAccount {
        email: String,
        private_key: String,
        token_uri: String,
    },
    Gcloud,
    /// A fixed token (tests).
    Token(String),
}

impl Auth {
    /// Read a service-account key file (the JSON Google Cloud downloads).
    pub fn from_key_file(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        let key: Json = serde_json::from_str(&text).context("the key file isn't JSON")?;
        if key["type"] != "service_account" {
            bail!("{path} isn't a service-account key (its type is {})", key["type"]);
        }
        let field = |name: &str| {
            key[name]
                .as_str()
                .map(String::from)
                .ok_or_else(|| anyhow!("the key file has no {name}"))
        };
        Ok(Auth::ServiceAccount {
            email: field("client_email")?,
            private_key: field("private_key")?,
            token_uri: field("token_uri").unwrap_or_else(|_| "https://oauth2.googleapis.com/token".into()),
        })
    }
}

pub struct BigQuery {
    http: Http,
    api: String,
    project: String,
    dataset: String,
    location: String,
    auth: Auth,
    token: Mutex<Option<(String, Instant)>>,
    running: Mutex<Option<String>>,
}

impl BigQuery {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let auth = match (config.path.trim(), std::env::var("GOOGLE_APPLICATION_CREDENTIALS")) {
            ("", Ok(path)) if !path.is_empty() => Auth::from_key_file(&path)?,
            ("", _) => Auth::Gcloud,
            (path, _) => Auth::from_key_file(path)?,
        };
        let project = match config.option("project").trim() {
            "" => match &auth {
                // A key file names its project.
                Auth::ServiceAccount { email, .. } => email
                    .split('@')
                    .nth(1)
                    .and_then(|domain| domain.strip_suffix(".iam.gserviceaccount.com"))
                    .map(String::from)
                    .ok_or_else(|| anyhow!("set the project ID"))?,
                _ => bail!("set the project ID"),
            },
            project => project.to_string(),
        };
        let db = Self::new(API, &project, &config.database, config.option("location"), auth);
        db.query("SELECT 1", 1)?;
        Ok(db)
    }

    pub fn new(api: &str, project: &str, dataset: &str, location: &str, auth: Auth) -> Self {
        Self {
            http: Http::new(),
            api: api.into(),
            project: project.trim().into(),
            dataset: dataset.trim().into(),
            location: location.trim().into(),
            auth,
            token: Mutex::new(None),
            running: Mutex::new(None),
        }
    }

    fn token(&self) -> Result<String> {
        let mut cached = self.token.lock().unwrap();
        if let Some((token, expires)) = &*cached
            && Instant::now() < *expires
        {
            return Ok(token.clone());
        }
        let (token, lifetime) = match &self.auth {
            Auth::Token(token) => (token.clone(), Duration::from_secs(3600)),
            Auth::Gcloud => {
                // A batch file on Windows, which needs its extension named.
                let gcloud = if cfg!(windows) { "gcloud.cmd" } else { "gcloud" };
                let output = tm_core::process::command(gcloud)
                    .args(["auth", "print-access-token"])
                    .output()
                    .context("no key file set, and the gcloud CLI isn't installed")?;
                if !output.status.success() {
                    bail!(
                        "gcloud auth print-access-token failed (run `gcloud auth login`): {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
                let token = String::from_utf8(output.stdout)?.trim().to_string();
                (token, Duration::from_secs(45 * 60))
            }
            Auth::ServiceAccount {
                email,
                private_key,
                token_uri,
            } => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
                let claims = json!({
                    "iss": email, "scope": SCOPE, "aud": token_uri, "iat": now, "exp": now + 3600,
                });
                let key = jsonwebtoken::EncodingKey::from_rsa_pem(private_key.as_bytes())
                    .context("reading the key file's private key")?;
                let assertion =
                    jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256), &claims, &key)?;
                let response = self.http.post_form(
                    token_uri,
                    &[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)],
                )?;
                let body = response.json()?;
                let token = body["access_token"].as_str().ok_or_else(|| {
                    anyhow!(
                        "signing in with the service account failed: {}",
                        body["error_description"].as_str().or(body["error"].as_str()).unwrap_or(&response.text)
                    )
                })?;
                let lifetime = body["expires_in"].as_u64().unwrap_or(3600).saturating_sub(300);
                (token.to_string(), Duration::from_secs(lifetime))
            }
        };
        *cached = Some((token.clone(), Instant::now() + lifetime));
        Ok(token)
    }

    fn call(&self, method: &str, path: &str, body: Option<&Json>) -> Result<Json> {
        let auth = format!("Bearer {}", self.token()?);
        let url = format!("{}{path}", self.api);
        let headers = [("Authorization", auth.as_str())];
        let response = match (method, body) {
            ("GET", _) => self.http.get(&url, &headers)?,
            (_, Some(body)) => self.http.post_json(&url, &headers, body)?,
            _ => self.http.post_json(&url, &headers, &json!({}))?,
        };
        let json = response.json().ok();
        if !response.ok() {
            let message = json
                .as_ref()
                .and_then(|j| j["error"]["message"].as_str().map(String::from))
                .unwrap_or_else(|| format!("HTTP {}: {}", response.status, truncate(&response.text, 500)));
            bail!("{message}");
        }
        json.ok_or_else(|| anyhow!("BigQuery sent a response that isn't JSON"))
    }

    fn location_query(&self) -> String {
        if self.location.is_empty() {
            String::new()
        } else {
            format!("&location={}", encode(&self.location))
        }
    }

    /// Run a query (or script), reading at most `max_rows` rows.
    fn query(&self, sql: &str, max_rows: usize) -> Result<QueryResult> {
        let started = Instant::now();
        let mut body = json!({
            "query": sql,
            "useLegacySql": false,
            "maxResults": max_rows.min(10_000),
            "timeoutMs": 60_000,
            "formatOptions": { "useInt64Timestamp": true },
        });
        if !self.location.is_empty() {
            body["location"] = json!(self.location);
        }
        if !self.dataset.is_empty() {
            body["defaultDataset"] = json!({ "projectId": self.project, "datasetId": self.dataset });
        }
        let project = encode(&self.project);
        let mut response = self.call("POST", &format!("/projects/{project}/queries"), Some(&body))?;
        let job = response["jobReference"]["jobId"].as_str().unwrap_or_default().to_string();
        let location = response["jobReference"]["location"]
            .as_str()
            .map(|l| format!("&location={}", encode(l)))
            .unwrap_or_else(|| self.location_query());
        *self.running.lock().unwrap() = Some(job.clone());
        let results = |page_token: Option<&str>| {
            let mut path = format!(
                "/projects/{project}/queries/{}?timeoutMs=60000&maxResults={}&formatOptions.useInt64Timestamp=true{location}",
                encode(&job),
                max_rows.min(10_000)
            );
            if let Some(token) = page_token {
                path.push_str(&format!("&pageToken={}", encode(token)));
            }
            self.call("GET", &path, None)
        };
        let outcome = (|| {
            while response["jobComplete"] != true {
                response = results(None)?;
            }
            let fields = response["schema"]["fields"].as_array().cloned().unwrap_or_default();
            let mut rows: Vec<Vec<Value>> = Vec::new();
            loop {
                for row in response["rows"].as_array().map(Vec::as_slice).unwrap_or_default() {
                    if rows.len() >= max_rows {
                        break;
                    }
                    let cells = row["f"].as_array().map(Vec::as_slice).unwrap_or_default();
                    rows.push(fields.iter().zip(cells).map(|(field, cell)| value(field, &cell["v"])).collect());
                }
                match response["pageToken"].as_str() {
                    Some(token) if rows.len() < max_rows => response = results(Some(token))?,
                    _ => break,
                }
            }
            let affected = response["numDmlAffectedRows"].as_str().and_then(|n| n.parse().ok());
            anyhow::Ok(if fields.is_empty() {
                QueryResult {
                    affected: Some(affected.unwrap_or(0)),
                    ..Default::default()
                }
            } else {
                QueryResult {
                    columns: fields.iter().map(|f| f["name"].as_str().unwrap_or_default().to_string()).collect(),
                    rows,
                    ..Default::default()
                }
            })
        })();
        *self.running.lock().unwrap() = None;
        let mut result = outcome?;
        result.elapsed = started.elapsed();
        Ok(result)
    }

    fn dataset_of<'a>(&'a self, table: &'a TableInfo) -> Result<&'a str> {
        match table.schema.as_deref().unwrap_or(&self.dataset) {
            "" => bail!("no dataset: set one in the connection"),
            dataset => Ok(dataset),
        }
    }

    fn table_resource(&self, table: &TableInfo) -> Result<Json> {
        self.call(
            "GET",
            &format!(
                "/projects/{}/datasets/{}/tables/{}",
                encode(&self.project),
                encode(self.dataset_of(table)?),
                encode(&table.name)
            ),
            None,
        )
    }

    /// Every page of a list call.
    fn list(&self, path: &str, key: &str) -> Result<Vec<Json>> {
        let mut items = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut url = format!("{path}?maxResults=1000");
            if let Some(token) = &token {
                url.push_str(&format!("&pageToken={}", encode(token)));
            }
            let page = self.call("GET", &url, None)?;
            items.extend(page[key].as_array().cloned().unwrap_or_default());
            match page["nextPageToken"].as_str() {
                Some(next) => token = Some(next.to_string()),
                None => return Ok(items),
            }
        }
    }
}

/// A cell as JSON, for nested values (arrays and structs).
fn json_value(field: &Json, v: &Json) -> Json {
    if field["mode"] == "REPEATED" {
        let item = json!({ "type": field["type"], "fields": field["fields"] });
        return Json::Array(
            v.as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|cell| json_value(&item, &cell["v"]))
                .collect(),
        );
    }
    match field["type"].as_str().unwrap_or_default() {
        "RECORD" | "STRUCT" => {
            let fields = field["fields"].as_array().map(Vec::as_slice).unwrap_or_default();
            let cells = v["f"].as_array().map(Vec::as_slice).unwrap_or_default();
            Json::Object(
                fields
                    .iter()
                    .zip(cells)
                    .map(|(f, cell)| (f["name"].as_str().unwrap_or_default().to_string(), json_value(f, &cell["v"])))
                    .collect(),
            )
        }
        _ => match value(field, v) {
            Value::Null => Json::Null,
            Value::Int(n) => json!(n),
            Value::Float(f) => json!(f),
            Value::Bool(b) => json!(b),
            other => json!(other.to_string()),
        },
    }
}

pub fn value(field: &Json, v: &Json) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    let kind = field["type"].as_str().unwrap_or_default();
    if field["mode"] == "REPEATED" || matches!(kind, "RECORD" | "STRUCT") {
        return Value::Text(json_value(field, v).to_string());
    }
    let Some(text) = v.as_str() else {
        return Value::Text(v.to_string());
    };
    let parsed = match kind {
        "INTEGER" | "INT64" => text.parse().ok().map(Value::Int),
        "FLOAT" | "FLOAT64" => text.parse().ok().map(Value::Float),
        "BOOLEAN" | "BOOL" => Some(Value::Bool(text == "true")),
        "BYTES" => base64::engine::general_purpose::STANDARD.decode(text).ok().map(Value::Blob),
        // Microseconds since the epoch (useInt64Timestamp).
        "TIMESTAMP" => text.parse::<i64>().ok().map(|us| {
            let nanos = (us.rem_euclid(1_000_000) * 1000) as u32;
            Value::Text(format!("{} UTC", tm_core::time::timestamp(us.div_euclid(1_000_000), nanos, 6)))
        }),
        _ => None,
    };
    parsed.unwrap_or_else(|| Value::Text(text.to_string()))
}

/// `STRING`, `ARRAY<INT64>`, `STRUCT<a STRING, b INT64>`.
fn type_name(field: &Json) -> String {
    let base = match field["type"].as_str().unwrap_or_default() {
        "RECORD" | "STRUCT" => format!(
            "STRUCT<{}>",
            field["fields"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|f| format!("{} {}", f["name"].as_str().unwrap_or_default(), type_name(f)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        "INTEGER" => "INT64".into(),
        "FLOAT" => "FLOAT64".into(),
        "BOOLEAN" => "BOOL".into(),
        other => other.to_string(),
    };
    if field["mode"] == "REPEATED" { format!("ARRAY<{base}>") } else { base }
}

fn strings(json: &Json) -> Vec<String> {
    json.as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

impl Database for BigQuery {
    fn dialect(&self) -> Dialect {
        Dialect::BigQuery
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let project = encode(&self.project);
        let datasets: Vec<String> = if self.dataset.is_empty() {
            self.list(&format!("/projects/{project}/datasets"), "datasets")?
                .iter()
                .filter_map(|d| d["datasetReference"]["datasetId"].as_str().map(String::from))
                .collect()
        } else {
            vec![self.dataset.clone()]
        };
        let mut tables = Vec::new();
        for dataset in datasets {
            let mut found: Vec<TableInfo> = self
                .list(&format!("/projects/{project}/datasets/{}/tables", encode(&dataset)), "tables")?
                .iter()
                .map(|t| TableInfo {
                    schema: (dataset != self.dataset).then(|| dataset.clone()),
                    name: t["tableReference"]["tableId"].as_str().unwrap_or_default().to_string(),
                    kind: if t["type"].as_str().is_some_and(|k| k.ends_with("VIEW")) {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                })
                .collect();
            found.sort_by(|a, b| (a.kind == TableKind::View, &a.name).cmp(&(b.kind == TableKind::View, &b.name)));
            tables.extend(found);
        }
        Ok(tables)
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let resource = self.table_resource(table)?;
        let primary = strings(&resource["tableConstraints"]["primaryKey"]["columns"]);
        Ok(resource["schema"]["fields"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|field| {
                let name = field["name"].as_str().unwrap_or_default().to_string();
                ColumnInfo {
                    primary_key: primary.contains(&name),
                    data_type: type_name(field),
                    nullable: field["mode"] != "REQUIRED",
                    default: field["defaultValueExpression"].as_str().map(String::from),
                    comment: tm_core::comment(field["description"].as_str().map(String::from)),
                    name,
                    ..Default::default()
                }
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let resource = self.table_resource(table)?;
        let primary = strings(&resource["tableConstraints"]["primaryKey"]["columns"]);
        let mut indexes = Vec::new();
        if !primary.is_empty() {
            indexes.push(IndexInfo {
                name: "PRIMARY KEY (not enforced)".into(),
                columns: primary,
                unique: true,
                primary: true,
                ..Default::default()
            });
        }
        let clustering = strings(&resource["clustering"]["fields"]);
        if !clustering.is_empty() {
            indexes.push(IndexInfo {
                name: "CLUSTER BY".into(),
                columns: clustering,
                unique: false,
                primary: false,
                ..Default::default()
            });
        }
        let partition = &resource["timePartitioning"];
        if partition.is_object() {
            indexes.push(IndexInfo {
                name: format!("PARTITION BY {}", partition["type"].as_str().unwrap_or("DAY")),
                columns: vec![partition["field"].as_str().unwrap_or("_PARTITIONTIME").to_string()],
                unique: false,
                primary: false,
                ..Default::default()
            });
        }
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let resource = self.table_resource(table)?;
        Ok(resource["tableConstraints"]["foreignKeys"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|key| {
                let referenced = &key["referencedTable"];
                let dataset = referenced["datasetId"].as_str().unwrap_or_default().to_string();
                let pairs = key["columnReferences"].as_array().map(Vec::as_slice).unwrap_or_default();
                ForeignKey {
                    name: key["name"].as_str().unwrap_or_default().to_string(),
                    columns: pairs.iter().filter_map(|p| p["referencingColumn"].as_str().map(String::from)).collect(),
                    ref_table: TableInfo {
                        schema: (dataset != self.dataset).then_some(dataset),
                        ..TableInfo::new(referenced["tableId"].as_str().unwrap_or_default())
                    },
                    ref_columns: pairs.iter().filter_map(|p| p["referencedColumn"].as_str().map(String::from)).collect(),
                    on_update: None,
                    on_delete: None,
                    ..Default::default()
                }
            })
            .collect())
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let dataset = self.dataset_of(table)?;
        let sql = format!(
            "SELECT ddl FROM {}.INFORMATION_SCHEMA.TABLES WHERE table_name = {}",
            Dialect::BigQuery.quote_ident(&format!("{}.{dataset}", self.project)),
            Dialect::BigQuery.quote_str(&table.name)
        );
        Ok(self.query(&sql, 1)?.rows.into_iter().next().and_then(|row| match row.into_iter().next() {
            Some(Value::Text(ddl)) => Some(ddl),
            _ => None,
        }))
    }

    /// The whole text runs as one query, so scripts (DECLARE, loops,
    /// transactions) work; the result is the last statement's.
    fn execute(&self, sql: &str) -> Result<QueryResult> {
        self.query(sql, MAX_ROWS)
    }

    fn databases(&self) -> Result<Vec<String>> {
        let mut datasets: Vec<String> = self
            .list(&format!("/projects/{}/datasets", encode(&self.project)), "datasets")?
            .iter()
            .filter_map(|d| d["datasetReference"]["datasetId"].as_str().map(String::from))
            .collect();
        datasets.sort();
        Ok(datasets)
    }

    /// From the table resource: free, unlike a COUNT(*) scan.
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let resource = self.table_resource(table)?;
        let number = |key: &str| resource[key].as_str().and_then(|n| n.parse().ok());
        let mut extra = vec![("Type".to_string(), resource["type"].as_str().unwrap_or_default().to_string())];
        if let Some(field) = resource["timePartitioning"]["field"].as_str() {
            extra.push(("Partitioned by".into(), field.to_string()));
        }
        if let Some(fields) = resource["clustering"]["fields"].as_array() {
            extra.push(("Clustered by".into(), strings(&Json::Array(fields.clone())).join(", ")));
        }
        Ok(TableStats {
            rows: number("numRows"),
            estimated: false,
            size_bytes: number("numBytes"),
            comment: resource["description"].as_str().map(String::from),
            extra,
            ..Default::default()
        })
    }

    /// Functions and procedures of the default dataset.
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        if self.dataset.is_empty() {
            return Ok(vec![]);
        }
        let routines = self.list(
            &format!("/projects/{}/datasets/{}/routines", encode(&self.project), encode(&self.dataset)),
            "routines",
        )?;
        let mut objects: Vec<ObjectInfo> = routines
            .iter()
            .map(|r| {
                let name = r["routineReference"]["routineId"].as_str().unwrap_or_default().to_string();
                let args: Vec<String> = r["arguments"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .map(|a| {
                        let ty = a["dataType"]["typeKind"].as_str().unwrap_or("ANY TYPE");
                        format!("{} {ty}", a["name"].as_str().unwrap_or_default())
                    })
                    .collect();
                ObjectInfo {
                    schema: None,
                    id: name.clone(),
                    name,
                    kind: if r["routineType"] == "PROCEDURE" { ObjectKind::Procedure } else { ObjectKind::Function },
                    signature: format!("({})", args.join(", ")),
                }
            })
            .collect();
        objects.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
        Ok(objects)
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let sql = format!(
            "SELECT ddl FROM {}.INFORMATION_SCHEMA.ROUTINES WHERE routine_name = {}",
            Dialect::BigQuery.quote_ident(&format!("{}.{}", self.project, self.dataset)),
            Dialect::BigQuery.quote_str(&object.id)
        );
        Ok(self.query(&sql, 1)?.rows.into_iter().next().and_then(|row| match row.into_iter().next() {
            Some(Value::Text(ddl)) => Some(ddl),
            _ => None,
        }))
    }

    /// BigQuery has no EXPLAIN; a dry run tells what the query would read
    /// (and so cost) without running it.
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut query = json!({ "query": statement, "useLegacySql": false });
        if !self.dataset.is_empty() {
            query["defaultDataset"] = json!({ "projectId": self.project, "datasetId": self.dataset });
        }
        let mut body = json!({ "configuration": { "query": query, "dryRun": true } });
        if !self.location.is_empty() {
            body["jobReference"] = json!({ "location": self.location });
        }
        let job = self.call("POST", &format!("/projects/{}/jobs", encode(&self.project)), Some(&body))?;
        let stats = &job["statistics"]["query"];
        let bytes: u64 = job["statistics"]["totalBytesProcessed"]
            .as_str()
            .or(stats["totalBytesProcessed"].as_str())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        let tables: Vec<String> = stats["referencedTables"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|t| {
                format!(
                    "{}.{}.{}",
                    t["projectId"].as_str().unwrap_or_default(),
                    t["datasetId"].as_str().unwrap_or_default(),
                    t["tableId"].as_str().unwrap_or_default()
                )
            })
            .collect();
        let row = |k: &str, v: String| vec![Value::from(k), Value::Text(v)];
        Ok(QueryResult {
            columns: vec!["dry run".into(), "".into()],
            rows: vec![
                row("Statement", stats["statementType"].as_str().unwrap_or_default().to_string()),
                row("Bytes processed", format!("{bytes} ({:.2} GiB)", bytes as f64 / (1u64 << 30) as f64)),
                row("Tables", tables.join(", ")),
            ],
            affected: None,
            elapsed: started.elapsed(),
        })
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        if statements.is_empty() {
            return Ok(0);
        }
        // A failed statement aborts the script and rolls the transaction back.
        let script = format!("BEGIN TRANSACTION;\n{};\nCOMMIT TRANSACTION;", statements.join(";\n"));
        self.query(&script, 0)?;
        Ok(statements.len() as u64)
    }

    fn cancel(&self) -> Result<()> {
        let Some(job) = self.running.lock().unwrap().clone() else {
            return Ok(());
        };
        let location = self.location_query().replacen('&', "?", 1);
        self.call(
            "POST",
            &format!("/projects/{}/jobs/{}/cancel{location}", encode(&self.project), encode(&job)),
            None,
        )?;
        Ok(())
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

    #[test]
    fn decodes_cells() {
        let field = |t: &str, mode: &str| json!({ "name": "x", "type": t, "mode": mode });
        assert_eq!(value(&field("INTEGER", "NULLABLE"), &json!("42")), Value::Int(42));
        assert_eq!(value(&field("FLOAT", "NULLABLE"), &json!("1.5")), Value::Float(1.5));
        assert_eq!(value(&field("BOOLEAN", "NULLABLE"), &json!("true")), Value::Bool(true));
        assert_eq!(value(&field("BYTES", "NULLABLE"), &json!("Af8=")), Value::Blob(vec![1, 255]));
        assert_eq!(
            value(&field("TIMESTAMP", "NULLABLE"), &json!("1767323045123456")),
            Value::from("2026-01-02 03:04:05.123456 UTC")
        );
        assert_eq!(value(&field("NUMERIC", "NULLABLE"), &json!("12.30")), Value::from("12.30"));
        assert_eq!(value(&field("STRING", "NULLABLE"), &Json::Null), Value::Null);
        assert_eq!(
            value(&field("INT64", "REPEATED"), &json!([{ "v": "1" }, { "v": "2" }])),
            Value::from("[1,2]")
        );
        let record = json!({ "name": "r", "type": "RECORD", "mode": "NULLABLE", "fields": [
            { "name": "a", "type": "STRING" }, { "name": "b", "type": "INT64", "mode": "REPEATED" } ] });
        assert_eq!(
            value(&record, &json!({ "f": [{ "v": "hi" }, { "v": [{ "v": "3" }] }] })),
            Value::from("{\"a\":\"hi\",\"b\":[3]}")
        );
        assert_eq!(type_name(&record), "STRUCT<a STRING, b ARRAY<INT64>>");
    }

    #[test]
    fn signs_in_with_a_service_account_and_polls_jobs() {
        let polls = Arc::new(AtomicUsize::new(0));
        let seen = polls.clone();
        let server = Server::start(move |request| {
            let path = request.url.split('?').next().unwrap().to_string();
            match (request.method.as_str(), path.as_str()) {
                ("POST", "/token") => {
                    assert!(request.body.starts_with("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer"));
                    let assertion = request.body.split("assertion=").nth(1).unwrap();
                    let public = include_bytes!("../tests/fixtures/test-key.pub.pem");
                    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
                    validation.set_audience(&[format!("{}/token", request.header("host").map(|h| format!("http://{h}")).unwrap())]);
                    let claims = jsonwebtoken::decode::<Json>(
                        assertion,
                        &jsonwebtoken::DecodingKey::from_rsa_pem(public).unwrap(),
                        &validation,
                    )
                    .expect("a valid RS256 assertion");
                    assert_eq!(claims.claims["iss"], "tm@proj.iam.gserviceaccount.com");
                    assert_eq!(claims.claims["scope"], SCOPE);
                    (200, json!({ "access_token": "ya29.test", "expires_in": 3599 }).to_string())
                }
                ("POST", "/projects/proj/queries") => {
                    assert_eq!(request.header("authorization"), Some("Bearer ya29.test"));
                    let body = request.json();
                    assert_eq!(body["useLegacySql"], false);
                    assert_eq!(body["defaultDataset"]["datasetId"], "shop");
                    (200, json!({ "jobComplete": false, "jobReference": { "jobId": "job_1", "location": "EU" } }).to_string())
                }
                ("GET", "/projects/proj/queries/job_1") => {
                    assert!(request.url.contains("location=EU"));
                    let schema = json!({ "fields": [{ "name": "id", "type": "INTEGER" }, { "name": "name", "type": "STRING" }] });
                    if request.url.contains("pageToken=p2") {
                        return (200, json!({ "jobComplete": true, "schema": schema, "rows": [{ "f": [{ "v": "3" }, { "v": "c" }] }] }).to_string());
                    }
                    if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (200, json!({ "jobComplete": false }).to_string());
                    }
                    (200, json!({ "jobComplete": true, "schema": schema, "pageToken": "p2",
                        "rows": [{ "f": [{ "v": "1" }, { "v": "a" }] }, { "f": [{ "v": "2" }, { "v": null }] }] }).to_string())
                }
                other => panic!("unexpected {other:?}"),
            }
        });
        let key = std::env::temp_dir().join(format!("tm-bq-key-{}.json", std::process::id()));
        std::fs::write(
            &key,
            json!({
                "type": "service_account",
                "client_email": "tm@proj.iam.gserviceaccount.com",
                "private_key": include_str!("../tests/fixtures/test-key.pem"),
                "token_uri": format!("{}/token", server.url()),
            })
            .to_string(),
        )
        .unwrap();
        let auth = Auth::from_key_file(key.to_str().unwrap()).unwrap();
        std::fs::remove_file(&key).ok();
        let db = BigQuery::new(server.url(), "proj", "shop", "", auth);
        let result = db.execute("SELECT id, name FROM t").unwrap();
        assert_eq!(result.columns, vec!["id", "name"]);
        assert_eq!(
            result.rows,
            vec![
                vec![Value::Int(1), Value::from("a")],
                vec![Value::Int(2), Value::Null],
                vec![Value::Int(3), Value::from("c")],
            ]
        );
        // The token is reused.
        db.execute("SELECT 1").ok();
        assert_eq!(server.requests().iter().filter(|r| r.url == "/token").count(), 1);
    }

    #[test]
    fn reports_errors_and_dml_counts() {
        let server = Server::start(|request| {
            if request.json()["query"].as_str().unwrap().contains("nope") {
                return (400, json!({ "error": { "code": 400, "message": "Unrecognized name: nope at [1:8]" } }).to_string());
            }
            (200, json!({ "jobComplete": true, "jobReference": { "jobId": "j" }, "numDmlAffectedRows": "4", "statementType": "UPDATE" }).to_string())
        });
        let db = BigQuery::new(server.url(), "p", "", "", Auth::Token("t".into()));
        let error = db.execute("SELECT nope").unwrap_err().to_string();
        assert_eq!(error, "Unrecognized name: nope at [1:8]");
        let result = db.execute("UPDATE t SET a = 1 WHERE true").unwrap();
        assert_eq!((result.has_rows(), result.affected), (false, Some(4)));
        db.execute_in_transaction(&["DELETE FROM t WHERE id = 1".into()]).unwrap();
        let script = server.requests().last().unwrap().json()["query"].as_str().unwrap().to_string();
        assert_eq!(script, "BEGIN TRANSACTION;\nDELETE FROM t WHERE id = 1;\nCOMMIT TRANSACTION;");
    }

    #[test]
    fn dry_runs_stats_and_routines() {
        let server = Server::start(|request| match request.url.as_str() {
            "/projects/p/jobs" => {
                assert_eq!(request.json()["configuration"]["dryRun"], true);
                (200, json!({ "statistics": { "totalBytesProcessed": "1073741824", "query": {
                    "statementType": "SELECT",
                    "referencedTables": [{ "projectId": "p", "datasetId": "d", "tableId": "t" }] } } }).to_string())
            }
            "/projects/p/datasets/d/tables/t" => (200, json!({ "type": "TABLE", "numRows": "42", "numBytes": "1024",
                "description": "facts", "timePartitioning": { "field": "day" } }).to_string()),
            url if url.starts_with("/projects/p/datasets/d/routines") => (200, json!({ "routines": [
                { "routineReference": { "routineId": "add" }, "routineType": "SCALAR_FUNCTION",
                  "arguments": [{ "name": "x", "dataType": { "typeKind": "INT64" } }] },
                { "routineReference": { "routineId": "load" }, "routineType": "PROCEDURE" }] }).to_string()),
            url if url.starts_with("/projects/p/datasets") => (200, json!({ "datasets": [
                { "datasetReference": { "datasetId": "zeta" } }, { "datasetReference": { "datasetId": "d" } }] }).to_string()),
            other => panic!("unexpected {other}"),
        });
        let db = BigQuery::new(server.url(), "p", "d", "", Auth::Token("t".into()));
        let plan = db.explain("SELECT * FROM t").unwrap();
        assert_eq!(plan.rows[1][1], Value::from("1073741824 (1.00 GiB)"));
        assert_eq!(plan.rows[2][1], Value::from("p.d.t"));
        let stats = db.stats(&TableInfo::new("t")).unwrap();
        assert_eq!((stats.rows, stats.size_bytes, stats.comment.as_deref()), (Some(42), Some(1024), Some("facts")));
        assert!(stats.extra.contains(&("Partitioned by".into(), "day".into())));
        assert_eq!(db.databases().unwrap(), vec!["d", "zeta"]);
        let objects = db.objects().unwrap();
        assert_eq!((objects[0].name.as_str(), objects[0].signature.as_str()), ("add", "(x INT64)"));
        assert_eq!(objects[1].kind, ObjectKind::Procedure);
    }
}
