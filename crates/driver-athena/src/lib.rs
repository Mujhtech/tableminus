//! Amazon Athena driver, over its JSON API (signed by tm-aws).
//!
//! A database's tables and their columns come from the catalog (Glue by
//! default) through ListTableMetadata and GetTableMetadata, which cost
//! nothing. Statements start a query execution in the workgroup, are
//! polled until they finish, and their results read a thousand rows a
//! call. Athena bills each query by the data it scans, so a page of a
//! table, its count, and a query tab's statement each cost one; DDL
//! (`SHOW CREATE TABLE`) is free. Grids are read-only.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use serde_json::{Value as Json, json};
use tm_aws::Aws;
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, QueryResult, TableColumns, TableInfo, TableKind, TableStats, Value,
};

/// Rows a GetQueryResults call returns at most.
const PAGE: usize = 1000;

pub struct Athena {
    aws: Aws,
    catalog: String,
    database: String,
    workgroup: String,
    /// Where results go, when the workgroup doesn't say.
    output: String,
    /// The query execution running now, for `cancel`.
    running: Mutex<Option<String>>,
    cancelled: AtomicBool,
}

/// How a statement ended: its columns and their types, and how many rows
/// it changed where it says.
struct Finished {
    id: String,
    /// `DML`, `DDL` or `UTILITY`.
    kind: String,
    update_count: Option<u64>,
}

/// A cell of the type Athena names.
fn value(text: Option<&str>, data_type: &str) -> Value {
    let Some(text) = text else {
        return Value::Null;
    };
    match data_type {
        "tinyint" | "smallint" | "integer" | "int" | "bigint" => text.parse().map_or_else(|_| Value::Text(text.into()), Value::Int),
        "double" | "float" | "real" => text.parse().map_or_else(|_| Value::Text(text.into()), Value::Float),
        "boolean" => match text {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::Text(text.into()),
        },
        // Decimals keep every digit.
        _ => Value::Text(text.into()),
    }
}

impl Athena {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let mut athena = Self::new(
            Aws::athena(config)?,
            config.option("catalog"),
            config.database.trim(),
            config.option("workgroup"),
            config.option("output_location"),
        );
        let databases = athena.databases().context("connecting to Athena")?;
        if athena.database.is_empty() {
            athena.database = match databases.iter().any(|d| d == "default") {
                true => "default".into(),
                false => databases.into_iter().next().context("the catalog has no database")?,
            };
        }
        Ok(athena)
    }

    pub fn new(aws: Aws, catalog: &str, database: &str, workgroup: &str, output: &str) -> Self {
        let or = |value: &str, default: &str| if value.trim().is_empty() { default.to_string() } else { value.trim().to_string() };
        Self {
            aws,
            catalog: or(catalog, "AwsDataCatalog"),
            database: database.to_string(),
            workgroup: or(workgroup, "primary"),
            output: output.trim().to_string(),
            running: Mutex::new(None),
            cancelled: AtomicBool::new(false),
        }
    }

    /// Every page of a paged call, `NextToken` to `NextToken`.
    fn paged(&self, action: &str, body: Json, each: &mut dyn FnMut(&Json)) -> Result<()> {
        let mut next: Option<String> = None;
        loop {
            let mut body = body.clone();
            if let Some(token) = &next {
                body["NextToken"] = json!(token);
            }
            let page = self.aws.call(action, &body)?;
            each(&page);
            next = page["NextToken"].as_str().map(String::from);
            if next.is_none() {
                return Ok(());
            }
        }
    }

    fn metadata(&self, table: &str) -> Result<Json> {
        let got = self.aws.call(
            "GetTableMetadata",
            &json!({ "CatalogName": self.catalog, "DatabaseName": self.database, "TableName": table }),
        )?;
        Ok(got["TableMetadata"].clone())
    }

    /// Start a statement and wait for it to finish.
    fn run(&self, statement: &str) -> Result<Finished> {
        self.cancelled.store(false, Ordering::Relaxed);
        let mut start = json!({
            "QueryString": statement,
            "QueryExecutionContext": { "Catalog": self.catalog, "Database": self.database },
            "WorkGroup": self.workgroup,
        });
        if !self.output.is_empty() {
            start["ResultConfiguration"] = json!({ "OutputLocation": self.output });
        }
        let started = self.aws.call("StartQueryExecution", &start)?;
        let id = started["QueryExecutionId"].as_str().context("Athena started no query")?.to_string();
        *self.running.lock().unwrap() = Some(id.clone());
        let finished = self.wait(&id);
        *self.running.lock().unwrap() = None;
        finished
    }

    fn wait(&self, id: &str) -> Result<Finished> {
        let mut pause = Duration::from_millis(100);
        loop {
            let got = self.aws.call("GetQueryExecution", &json!({ "QueryExecutionId": id }))?;
            let execution = &got["QueryExecution"];
            match execution["Status"]["State"].as_str().unwrap_or_default() {
                "SUCCEEDED" => {
                    return Ok(Finished {
                        id: id.to_string(),
                        kind: execution["StatementType"].as_str().unwrap_or_default().to_string(),
                        update_count: None,
                    });
                }
                "FAILED" => {
                    let status = &execution["Status"];
                    let reason = status["AthenaError"]["ErrorMessage"].as_str().or(status["StateChangeReason"].as_str());
                    bail!("{}", reason.unwrap_or("the query failed"));
                }
                "CANCELLED" => bail!("cancelled"),
                _ => {}
            }
            if self.cancelled.load(Ordering::Relaxed) {
                self.aws.call("StopQueryExecution", &json!({ "QueryExecutionId": id }))?;
                bail!("cancelled");
            }
            thread::sleep(pause);
            pause = (pause * 3 / 2).min(Duration::from_secs(1));
        }
    }

    /// A finished statement's rows, page by page to `each` (which stops
    /// the read by returning false); its columns are set before the
    /// first. Returns whether rows were left unread.
    fn results(
        &self,
        finished: &mut Finished,
        columns: &mut Vec<(String, String)>,
        each: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>,
    ) -> Result<bool> {
        let mut next: Option<String> = None;
        let mut first = true;
        loop {
            let mut body = json!({ "QueryExecutionId": finished.id, "MaxResults": PAGE });
            if let Some(token) = &next {
                body["NextToken"] = json!(token);
            }
            let page = self.aws.call("GetQueryResults", &body)?;
            if first {
                *columns = page["ResultSet"]["ResultSetMetadata"]["ColumnInfo"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        let name = c["Label"].as_str().or(c["Name"].as_str()).unwrap_or_default();
                        (name.to_string(), c["Type"].as_str().unwrap_or_default().to_string())
                    })
                    .collect();
                finished.update_count = page["UpdateCount"].as_u64();
            }
            let mut rows: Vec<Vec<Value>> = Vec::new();
            for (at, row) in page["ResultSet"]["Rows"].as_array().into_iter().flatten().enumerate() {
                let cells: Vec<Option<&str>> =
                    row["Data"].as_array().into_iter().flatten().map(|d| d["VarCharValue"].as_str()).collect();
                // A query's results start with a row of its column names.
                let header = first
                    && at == 0
                    && finished.kind == "DML"
                    && cells.len() == columns.len()
                    && cells.iter().zip(columns.iter()).all(|(cell, (name, _))| *cell == Some(name.as_str()));
                if !header {
                    rows.push(columns.iter().enumerate().map(|(i, (_, t))| value(cells.get(i).copied().flatten(), t)).collect());
                }
            }
            first = false;
            next = page["NextToken"].as_str().map(String::from);
            if next.is_none() {
                each(rows)?;
                return Ok(false);
            }
            if !each(rows)? {
                return Ok(true);
            }
        }
    }

    /// One statement's result, at most `limit` rows of it, and whether it
    /// had more.
    fn statement(&self, statement: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let mut finished = self.run(statement)?;
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        let mut more = false;
        let unread = self.results(&mut finished, &mut columns, &mut |page| {
            rows.extend(page);
            if rows.len() > limit {
                rows.truncate(limit);
                more = true;
            }
            Ok(rows.len() < limit)
        })?;
        // An INSERT, CTAS or UPDATE says how many rows it wrote.
        let upper = statement.trim_start().to_ascii_uppercase();
        let reads = ["SELECT", "WITH", "VALUES", "TABLE", "SHOW", "DESCRIBE", "EXPLAIN"].iter().any(|w| upper.starts_with(w));
        if let Some(count) = finished.update_count.filter(|_| !reads) {
            return Ok((QueryResult { affected: Some(count), ..Default::default() }, false));
        }
        let affected = columns.is_empty().then_some(0);
        let columns = columns.into_iter().map(|(name, _)| name).collect();
        Ok((QueryResult { columns, rows, affected, ..Default::default() }, more || unread))
    }

    /// A statement's rows, one column, as lines.
    fn lines(&self, statement: &str) -> Result<String> {
        let (result, _) = self.statement(statement, usize::MAX)?;
        Ok(result
            .rows
            .iter()
            .map(|row| row.first().map(|v| if v.is_null() { String::new() } else { v.to_string() }).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n"))
    }

    fn columns_of(metadata: &Json) -> Vec<ColumnInfo> {
        let column = |c: &Json, partition: bool| {
            let comment = c["Comment"].as_str().filter(|c| !c.is_empty());
            ColumnInfo {
                name: c["Name"].as_str().unwrap_or_default().to_string(),
                data_type: c["Type"].as_str().unwrap_or_default().to_string(),
                nullable: true,
                default: None,
                primary_key: false,
                comment: match (partition, comment) {
                    (true, Some(comment)) => Some(format!("partition key: {comment}")),
                    (true, None) => Some("partition key".into()),
                    (false, comment) => comment.map(String::from),
                },
                ..Default::default()
            }
        };
        let columns = metadata["Columns"].as_array().into_iter().flatten().map(|c| column(c, false));
        let partitions = metadata["PartitionKeys"].as_array().into_iter().flatten().map(|c| column(c, true));
        columns.chain(partitions).collect()
    }

    /// The row count the catalog keeps (a crawler's or ANALYZE's).
    fn catalog_rows(metadata: &Json) -> Option<u64> {
        let parameters = &metadata["Parameters"];
        ["numRows", "recordCount"]
            .iter()
            .find_map(|key| parameters[key].as_str()?.parse::<f64>().ok())
            .filter(|n| *n >= 0.0)
            .map(|n| n as u64)
    }

    fn quoted(name: &str) -> String {
        Dialect::Postgres.quote_ident(name)
    }
}

impl Database for Athena {
    fn dialect(&self) -> Dialect {
        // Athena's SQL (Trino's) quotes names and strings as PostgreSQL does.
        Dialect::Postgres
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let mut tables = Vec::new();
        self.paged(
            "ListTableMetadata",
            json!({ "CatalogName": self.catalog, "DatabaseName": self.database, "MaxResults": 50 }),
            &mut |page| {
                for table in page["TableMetadataList"].as_array().into_iter().flatten() {
                    let view = table["TableType"] == "VIRTUAL_VIEW";
                    tables.push(TableInfo {
                        kind: if view { TableKind::View } else { TableKind::Table },
                        ..TableInfo::new(table["Name"].as_str().unwrap_or_default())
                    });
                }
            },
        )?;
        tables.sort_by(|a, b| (a.kind == TableKind::View, &a.name).cmp(&(b.kind == TableKind::View, &b.name)));
        Ok(tables)
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        Ok(Self::columns_of(&self.metadata(&table.name)?))
    }

    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let mut rows = Vec::new();
        self.paged(
            "ListTableMetadata",
            json!({ "CatalogName": self.catalog, "DatabaseName": self.database, "MaxResults": 50 }),
            &mut |page| {
                for table in page["TableMetadataList"].as_array().into_iter().flatten() {
                    let name = table["Name"].as_str().unwrap_or_default();
                    for column in Self::columns_of(table) {
                        rows.push((None, name.to_string(), column.name, column.data_type));
                    }
                }
            },
        )?;
        Ok(Some(tm_core::group_columns(rows)))
    }

    fn databases(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        self.paged("ListDatabases", json!({ "CatalogName": self.catalog }), &mut |page| {
            names.extend(page["DatabaseList"].as_array().into_iter().flatten().filter_map(|d| d["Name"].as_str().map(String::from)));
        })?;
        names.sort();
        Ok(names)
    }

    /// `SHOW CREATE TABLE` or `VIEW`: DDL, which Athena doesn't bill.
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let statement = match table.kind {
            TableKind::View => format!("SHOW CREATE VIEW {}.{}", Self::quoted(&self.database), Self::quoted(&table.name)),
            // Hive's DDL quotes with backticks.
            _ => format!("SHOW CREATE TABLE `{}`.`{}`", self.database.replace('`', "``"), table.name.replace('`', "``")),
        };
        Ok(Some(self.lines(&statement)?))
    }

    /// The catalog's statistics: no query, so no cost.
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let metadata = self.metadata(&table.name)?;
        let parameters = &metadata["Parameters"];
        let mut extra = Vec::new();
        let mut add = |name: &str, value: Option<String>| {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                extra.push((name.to_string(), value));
            }
        };
        add(
            "Type",
            metadata["TableType"].as_str().map(|t| match t {
                "EXTERNAL_TABLE" => "External table".to_string(),
                "VIRTUAL_VIEW" => "View".to_string(),
                other => other.to_lowercase().replace('_', " "),
            }),
        );
        add("Location", parameters["location"].as_str().map(String::from));
        add(
            "Format",
            parameters["classification"]
                .as_str()
                .or(parameters["table_type"].as_str())
                .or_else(|| parameters["inputformat"].as_str()?.rsplit('.').next())
                .map(String::from),
        );
        let partitions: Vec<&str> =
            metadata["PartitionKeys"].as_array().into_iter().flatten().filter_map(|k| k["Name"].as_str()).collect();
        add("Partitioned by", Some(partitions.join(", ")));
        add(
            "Created",
            metadata["CreateTime"]
                .as_f64()
                .and_then(|s| jiff::Timestamp::from_second(s as i64).ok())
                .map(|at| at.strftime("%Y-%m-%d %H:%M:%S UTC").to_string()),
        );
        let size = parameters["totalSize"].as_str().and_then(|s| s.parse().ok());
        Ok(TableStats { rows: Self::catalog_rows(&metadata), estimated: true, size_bytes: size, extra, ..Default::default() })
    }

    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        Ok(Self::catalog_rows(&self.metadata(&table.name)?))
    }

    /// OFFSET comes before LIMIT in Athena's SQL.
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        let mut sql = format!("SELECT * FROM {}", Self::quoted(&table.name));
        if let Some(filter) = filter {
            sql.push_str(&format!(" WHERE {filter}"));
        }
        if let Some((column, ascending)) = order_by {
            sql.push_str(&format!(" ORDER BY {} {}", Self::quoted(column), if ascending { "ASC" } else { "DESC" }));
        }
        if offset > 0 {
            sql.push_str(&format!(" OFFSET {offset}"));
        }
        sql.push_str(&format!(" LIMIT {limit}"));
        Ok(self.statement(&sql, limit)?.0)
    }

    fn explain(&self, statement: &str) -> Result<QueryResult> {
        self.execute(&format!("EXPLAIN {}", statement.trim().trim_end_matches(';')))
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        Ok(self.execute_limited(sql, usize::MAX)?.0)
    }

    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let started = Instant::now();
        let mut last = (QueryResult::default(), false);
        for range in tm_sql::split(sql, Dialect::Postgres) {
            let statement = sql[range].trim().trim_end_matches(';').trim();
            if statement.is_empty() {
                continue;
            }
            let result = self.statement(statement, limit)?;
            if result.0.has_rows() || !last.0.has_rows() {
                last = result;
            }
        }
        last.0.elapsed = started.elapsed();
        Ok(last)
    }

    fn stream(&self, sql: &str, _size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        let mut finished = self.run(sql.trim().trim_end_matches(';'))?;
        self.results(&mut finished, &mut Vec::new(), batch)?;
        Ok(())
    }

    fn execute_in_transaction(&self, _statements: &[String]) -> Result<u64> {
        bail!("Athena has no transactions")
    }

    fn can_edit(&self) -> bool {
        false
    }

    fn edits_are_atomic(&self) -> bool {
        false
    }

    fn cancel(&self) -> Result<()> {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(id) = self.running.lock().unwrap().clone() {
            self.aws.call("StopQueryExecution", &json!({ "QueryExecutionId": id }))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tm_aws::Credentials;
    use tm_http::mock::Server;

    fn athena(server: &Server) -> Athena {
        let credentials = Credentials { access_key: "AKIA".into(), secret_key: "s".into(), session_token: None };
        let aws = Aws::new("athena", "eu-west-1", server.url(), credentials, "1.1", "AmazonAthena");
        Athena::new(aws, "", "sales", "", "s3://results/")
    }

    fn cell(text: &str) -> Json {
        json!({ "VarCharValue": text })
    }

    #[test]
    fn queries_are_polled_and_their_header_row_dropped() {
        let polls = std::sync::Arc::new(AtomicUsize::new(0));
        let polled = polls.clone();
        let server = Server::start(move |request| {
            let body = request.json();
            match request.header("x-amz-target").unwrap_or_default() {
                "AmazonAthena.StartQueryExecution" if body["QueryString"].as_str().unwrap_or_default().contains("nope") => {
                    (200, json!({ "QueryExecutionId": "q-bad" }).to_string())
                }
                "AmazonAthena.StartQueryExecution" => (200, json!({ "QueryExecutionId": "q1" }).to_string()),
                "AmazonAthena.GetQueryExecution" if body["QueryExecutionId"] == "q-bad" => (
                    200,
                    json!({ "QueryExecution": { "Status": { "State": "FAILED", "AthenaError": { "ErrorMessage": "TABLE_NOT_FOUND: line 1:15: Table 'awsdatacatalog.sales.nope' does not exist" } } } })
                        .to_string(),
                ),
                "AmazonAthena.GetQueryExecution" => {
                    let state = if polled.fetch_add(1, Ordering::Relaxed) < 2 { "RUNNING" } else { "SUCCEEDED" };
                    (200, json!({ "QueryExecution": { "StatementType": "DML", "Status": { "State": state } } }).to_string())
                }
                "AmazonAthena.GetQueryResults" if body.get("NextToken").is_none() => (
                    200,
                    json!({ "NextToken": "r2", "ResultSet": {
                        "ResultSetMetadata": { "ColumnInfo": [
                            { "Name": "id", "Label": "id", "Type": "bigint" },
                            { "Name": "price", "Label": "price", "Type": "decimal" },
                            { "Name": "paid", "Label": "paid", "Type": "boolean" },
                        ]},
                        "Rows": [
                            { "Data": [cell("id"), cell("price"), cell("paid")] },
                            { "Data": [cell("1"), cell("9.990"), cell("true")] },
                        ],
                    }})
                    .to_string(),
                ),
                "AmazonAthena.GetQueryResults" => (
                    200,
                    json!({ "ResultSet": { "Rows": [{ "Data": [cell("2"), {}, cell("false")] }] } }).to_string(),
                ),
                _ => (400, json!({ "__type": "InvalidRequestException", "Message": "no" }).to_string()),
            }
        });
        let athena = athena(&server);
        let page = athena.page(&TableInfo::new("orders"), Some("paid"), Some(("id", true)), 50, 100).unwrap();
        assert_eq!(page.columns, ["id", "price", "paid"]);
        assert_eq!(page.rows, vec![
            vec![Value::Int(1), Value::from("9.990"), Value::Bool(true)],
            vec![Value::Int(2), Value::Null, Value::Bool(false)],
        ]);
        let start = server.requests().iter().find(|r| r.json()["QueryString"].is_string()).unwrap().json();
        assert_eq!(start["QueryString"], "SELECT * FROM \"orders\" WHERE paid ORDER BY \"id\" ASC OFFSET 100 LIMIT 50");
        assert_eq!(start["QueryExecutionContext"], json!({ "Catalog": "AwsDataCatalog", "Database": "sales" }));
        assert_eq!((start["WorkGroup"].as_str(), start["ResultConfiguration"]["OutputLocation"].as_str()), (Some("primary"), Some("s3://results/")));
        assert_eq!(polls.load(Ordering::Relaxed), 3, "polled until it succeeded");

        let (first, more) = athena.execute_limited("SELECT * FROM orders", 1).unwrap();
        assert_eq!((first.rows.len(), more), (1, true));
        let error = athena.execute("SELECT * FROM nope").unwrap_err().to_string();
        assert!(error.starts_with("TABLE_NOT_FOUND"), "{error}");
    }

    #[test]
    fn the_catalog_gives_tables_columns_and_statistics() {
        let orders = json!({
            "Name": "orders", "TableType": "EXTERNAL_TABLE", "CreateTime": 1765256400.0,
            "Columns": [{ "Name": "id", "Type": "bigint" }, { "Name": "note", "Type": "string", "Comment": "free text" }],
            "PartitionKeys": [{ "Name": "dt", "Type": "string" }],
            "Parameters": { "location": "s3://lake/orders/", "classification": "parquet", "numRows": "1200" },
        });
        let tables = json!([orders.clone(), { "Name": "big_orders", "TableType": "VIRTUAL_VIEW", "Columns": [{ "Name": "id", "Type": "bigint" }] }]);
        let server = Server::start(move |request| {
            let body = request.json();
            match request.header("x-amz-target").unwrap_or_default() {
                "AmazonAthena.ListTableMetadata" if body.get("NextToken").is_none() => {
                    (200, json!({ "TableMetadataList": [tables[0]], "NextToken": "t2" }).to_string())
                }
                "AmazonAthena.ListTableMetadata" => (200, json!({ "TableMetadataList": [tables[1]] }).to_string()),
                "AmazonAthena.GetTableMetadata" => (200, json!({ "TableMetadata": orders }).to_string()),
                "AmazonAthena.ListDatabases" => (200, json!({ "DatabaseList": [{ "Name": "sales" }, { "Name": "default" }] }).to_string()),
                _ => (400, "{}".into()),
            }
        });
        let athena = athena(&server);
        let tables = athena.tables().unwrap();
        assert_eq!(tables.iter().map(|t| (t.name.as_str(), t.kind)).collect::<Vec<_>>(), [
            ("orders", TableKind::Table),
            ("big_orders", TableKind::View),
        ]);
        let columns = athena.columns(&TableInfo::new("orders")).unwrap();
        let shown: Vec<(&str, Option<&str>)> = columns.iter().map(|c| (c.name.as_str(), c.comment.as_deref())).collect();
        assert_eq!(shown, [("id", None), ("note", Some("free text")), ("dt", Some("partition key"))]);
        let all = athena.all_columns().unwrap().unwrap();
        assert_eq!((all.len(), all[0].columns.len()), (2, 3));
        let stats = athena.stats(&TableInfo::new("orders")).unwrap();
        assert_eq!((stats.rows, stats.estimated), (Some(1200), true));
        assert!(stats.extra.contains(&("Format".into(), "parquet".into())), "{:?}", stats.extra);
        assert!(stats.extra.contains(&("Partitioned by".into(), "dt".into())));
        assert_eq!(athena.databases().unwrap(), ["default", "sales"]);
        assert!(!athena.can_edit());
    }

    #[test]
    fn cells_take_athenas_types() {
        assert_eq!(value(Some("42"), "integer"), Value::Int(42));
        assert_eq!(value(Some("0.5"), "double"), Value::Float(0.5));
        assert_eq!(value(Some("12345678901234567890.5"), "decimal(30,1)"), Value::from("12345678901234567890.5"));
        assert_eq!(value(Some("2026-12-09 05:00:00.000"), "timestamp"), Value::from("2026-12-09 05:00:00.000"));
        assert_eq!(value(None, "varchar"), Value::Null);
    }
}
