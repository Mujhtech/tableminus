//! Amazon DynamoDB driver, over its JSON API (signed by tm-aws).
//!
//! Tables come from ListTables, their keys and indexes from DescribeTable,
//! and their other attributes from the items a short scan reads: DynamoDB
//! keeps no schema beyond the keys. Pages and query tabs run PartiQL
//! (ExecuteStatement), whose SELECTs scan the table unless their WHERE
//! names its partition key. Grids are read-only, since an edited cell
//! can't say whether `5` is meant as a number or a string; PartiQL's
//! UPDATE, INSERT … VALUE and DELETE run from query tabs.

use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use serde_json::{Map, Value as Json, json};
use tm_aws::Aws;
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, IndexInfo, QueryResult, TableColumns, TableInfo, TableStats, Value,
};

/// Items a table's columns are read from, beyond its keys.
const SAMPLE: usize = 100;

pub struct DynamoDb {
    aws: Aws,
    /// Each table's key attributes, partition key first, as DescribeTable
    /// gave them.
    keys: Mutex<HashMap<String, Vec<String>>>,
    cancelled: AtomicBool,
}

type Item = Map<String, Json>;

/// An attribute value's type, as the console names it.
fn type_name(tag: &str) -> &str {
    match tag {
        "S" => "String",
        "N" => "Number",
        "B" => "Binary",
        "BOOL" => "Boolean",
        "NULL" => "Null",
        "M" => "Map",
        "L" => "List",
        "SS" => "String Set",
        "NS" => "Number Set",
        "BS" => "Binary Set",
        other => other,
    }
}

/// An attribute value (`{"N": "5"}`) as plain JSON (`5`), maps and lists
/// all the way down.
pub fn plain(value: &Json) -> Json {
    let Some((tag, inner)) = value.as_object().and_then(|o| o.iter().next()) else {
        return Json::Null;
    };
    let number = |n: &Json| {
        n.as_str()
            .and_then(|n| serde_json::from_str::<serde_json::Number>(n).ok())
            .map_or_else(|| n.clone(), Json::Number)
    };
    match tag.as_str() {
        "N" => number(inner),
        "NULL" => Json::Null,
        "M" => Json::Object(inner.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), plain(v))).collect()),
        "L" => Json::Array(inner.as_array().into_iter().flatten().map(plain).collect()),
        "NS" => Json::Array(inner.as_array().into_iter().flatten().map(number).collect()),
        _ => inner.clone(),
    }
}

/// An attribute value as a cell: numbers as numbers where they fit,
/// binary as bytes, maps, lists and sets as their plain JSON.
pub fn value(value: &Json) -> Value {
    let Some((tag, inner)) = value.as_object().and_then(|o| o.iter().next()) else {
        return Value::Null;
    };
    match (tag.as_str(), inner) {
        ("S", Json::String(s)) => Value::Text(s.clone()),
        ("N", Json::String(n)) => {
            if let Ok(int) = n.parse() {
                Value::Int(int)
            } else if n.contains(['.', 'e', 'E'])
                && let Ok(float) = n.parse::<f64>()
            {
                Value::Float(float)
            } else {
                // Past i64: kept whole.
                Value::Text(n.clone())
            }
        }
        ("B", Json::String(b)) => base64::engine::general_purpose::STANDARD
            .decode(b)
            .map_or_else(|_| Value::Text(b.clone()), Value::Blob),
        ("BOOL", Json::Bool(b)) => Value::Bool(*b),
        ("NULL", _) => Value::Null,
        _ => Value::Text(plain(value).to_string()),
    }
}

/// Items as a result: `order`'s columns first, then every other attribute
/// the items have, by name (each item has its own).
fn result(items: &[Item], order: &[String]) -> QueryResult {
    let mut rest: Vec<&String> = items.iter().flat_map(|item| item.keys()).filter(|k| !order.contains(k)).collect();
    rest.sort();
    rest.dedup();
    let columns: Vec<String> = order.iter().cloned().chain(rest.into_iter().cloned()).collect();
    let rows = items.iter().map(|item| columns.iter().map(|c| item.get(c).map_or(Value::Null, value)).collect()).collect();
    QueryResult { columns, rows, ..Default::default() }
}

/// A statement's first word, upper-cased.
fn verb(statement: &str) -> String {
    statement.split_whitespace().next().unwrap_or_default().to_ascii_uppercase()
}

impl DynamoDb {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let db = Self::new(Aws::dynamodb(config)?);
        db.aws.call("ListTables", &json!({ "Limit": 1 })).context("connecting to DynamoDB")?;
        Ok(db)
    }

    pub fn new(aws: Aws) -> Self {
        Self { aws, keys: Mutex::default(), cancelled: AtomicBool::new(false) }
    }

    fn check_cancelled(&self) -> Result<()> {
        if self.cancelled.swap(false, Ordering::Relaxed) {
            bail!("cancelled");
        }
        Ok(())
    }

    fn describe(&self, table: &str) -> Result<Json> {
        let described = self.aws.call("DescribeTable", &json!({ "TableName": table }))?;
        let table_json = described["Table"].clone();
        let keys = key_names(&table_json["KeySchema"]);
        self.keys.lock().unwrap().insert(table.to_string(), keys);
        Ok(table_json)
    }

    /// The table's key attributes, partition key first.
    fn keys(&self, table: &str) -> Result<Vec<String>> {
        if let Some(keys) = self.keys.lock().unwrap().get(table) {
            return Ok(keys.clone());
        }
        self.describe(table)?;
        Ok(self.keys.lock().unwrap().get(table).cloned().unwrap_or_default())
    }

    /// A statement's items, `each` page by page (it stops the read by
    /// returning false), following DynamoDB's pages until there are none.
    /// Returns whether pages were left unread.
    fn statement(&self, statement: &str, each: &mut dyn FnMut(Vec<Item>) -> Result<bool>) -> Result<bool> {
        self.cancelled.store(false, Ordering::Relaxed);
        let mut next: Option<String> = None;
        loop {
            let mut body = json!({ "Statement": statement });
            if let Some(token) = &next {
                body["NextToken"] = json!(token);
            }
            let page = self.aws.call("ExecuteStatement", &body)?;
            let items: Vec<Item> =
                page["Items"].as_array().into_iter().flatten().filter_map(|i| i.as_object().cloned()).collect();
            next = page["NextToken"].as_str().map(String::from);
            if next.is_none() {
                each(items)?;
                return Ok(false);
            }
            if !each(items)? {
                return Ok(true);
            }
            self.check_cancelled()?;
        }
    }

    /// At most `limit` of a statement's items, and whether it had more.
    fn items(&self, statement: &str, limit: usize) -> Result<(Vec<Item>, bool)> {
        let mut all = Vec::new();
        let mut more = false;
        let unread = self.statement(statement, &mut |items| {
            all.extend(items);
            if all.len() > limit {
                all.truncate(limit);
                more = true;
            }
            Ok(all.len() < limit)
        })?;
        Ok((all, more || unread))
    }

    /// One statement as a result: a SELECT's items, or a change's count.
    fn run(&self, statement: &str, limit: usize) -> Result<(QueryResult, bool)> {
        match verb(statement).as_str() {
            "SELECT" | "EXISTS" => {
                let (items, more) = self.items(statement, limit)?;
                let order = from_table(statement).map(|t| self.keys(&t).unwrap_or_default()).unwrap_or_default();
                Ok((result(&items, &order), more))
            }
            // Deleting an item that isn't there succeeds too: asked for
            // the item it deleted, DynamoDB says whether it did.
            "DELETE" if !statement.to_ascii_uppercase().contains("RETURNING") => {
                let (items, _) = self.items(&format!("{statement} RETURNING ALL OLD *"), usize::MAX)?;
                Ok((QueryResult { affected: Some(items.len() as u64), ..Default::default() }, false))
            }
            _ => {
                let (items, more) = self.items(statement, limit)?;
                if !items.is_empty() {
                    return Ok((result(&items, &[]), more));
                }
                // An INSERT or UPDATE fails unless it changes its item.
                Ok((QueryResult { affected: Some(1), ..Default::default() }, false))
            }
        }
    }
}

/// `KeySchema`'s attribute names, partition (HASH) key first.
fn key_names(schema: &Json) -> Vec<String> {
    let mut keys: Vec<(bool, String)> = schema
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|k| Some((k["KeyType"] != "HASH", k["AttributeName"].as_str()?.to_string())))
        .collect();
    keys.sort_by_key(|(range, _)| *range);
    keys.into_iter().map(|(_, name)| name).collect()
}

/// A column for an attribute of type `tag`, as `key` says it's keyed.
fn column(name: &str, tag: &str, key: Option<&str>) -> ColumnInfo {
    ColumnInfo {
        name: name.to_string(),
        data_type: type_name(tag).to_string(),
        nullable: key.is_none_or(|k| k == "index key"),
        default: None,
        primary_key: key.is_some_and(|k| k != "index key"),
        comment: key.map(String::from),
        ..Default::default()
    }
}

/// The attributes a table declares: its keys, then its indexes' others.
fn defined_columns(described: &Json) -> Vec<ColumnInfo> {
    let types: HashMap<&str, &str> = described["AttributeDefinitions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| Some((a["AttributeName"].as_str()?, a["AttributeType"].as_str()?)))
        .collect();
    let keys = key_names(&described["KeySchema"]);
    let mut columns: Vec<ColumnInfo> = keys
        .iter()
        .enumerate()
        .map(|(i, name)| column(name, types.get(name.as_str()).unwrap_or(&""), Some(if i == 0 { "partition key" } else { "sort key" })))
        .collect();
    let mut index_keys: Vec<&str> = types.keys().copied().filter(|name| !keys.iter().any(|k| k == name)).collect();
    index_keys.sort();
    columns.extend(index_keys.into_iter().map(|name| column(name, types[name], Some("index key"))));
    columns
}

/// The table a SELECT reads: `FROM "Orders"`, `FROM Orders` or an index's
/// `FROM "Orders"."ByDate"`.
fn from_table(statement: &str) -> Option<String> {
    let upper = statement.to_ascii_uppercase();
    let at = upper.find(" FROM ")? + " FROM ".len();
    let rest = statement[at..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        return Some(quoted[..end].to_string());
    }
    let end = rest.find(|c: char| c.is_whitespace() || c == '.' || c == ';').unwrap_or(rest.len());
    Some(rest[..end].to_string()).filter(|t| !t.is_empty())
}

fn quoted(name: &str) -> String {
    Dialect::Postgres.quote_ident(name)
}

impl Database for DynamoDb {
    fn dialect(&self) -> Dialect {
        // PartiQL quotes names and strings as PostgreSQL does.
        Dialect::Postgres
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let mut names = Vec::new();
        let mut start: Option<String> = None;
        loop {
            let mut body = json!({});
            if let Some(start) = &start {
                body["ExclusiveStartTableName"] = json!(start);
            }
            let listed = self.aws.call("ListTables", &body)?;
            names.extend(listed["TableNames"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(String::from)));
            start = listed["LastEvaluatedTableName"].as_str().map(String::from);
            if start.is_none() {
                break;
            }
        }
        Ok(names.into_iter().map(TableInfo::new).collect())
    }

    /// The keys, then other attributes an index keys on, then those the
    /// first items read have.
    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let mut columns = defined_columns(&self.describe(&table.name)?);
        let (sample, _) = self.items(&format!("SELECT * FROM {}", quoted(&table.name)), SAMPLE)?;
        let mut seen: Vec<(&String, &str)> = Vec::new();
        for item in &sample {
            for (name, value) in item {
                if columns.iter().all(|c| &c.name != name) && seen.iter().all(|(n, _)| *n != name) {
                    seen.push((name, value.as_object().and_then(|o| o.keys().next()).map_or("", String::as_str)));
                }
            }
        }
        seen.sort();
        columns.extend(seen.into_iter().map(|(name, tag)| column(name, tag, None)));
        Ok(columns)
    }

    /// Each table's keys and the attributes its indexes key on: reading
    /// items for the rest would scan every table.
    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let mut rows = Vec::new();
        for table in self.tables()? {
            for column in defined_columns(&self.describe(&table.name)?) {
                rows.push((None, table.name.clone(), column.name, column.data_type));
            }
        }
        Ok(Some(tm_core::group_columns(rows)))
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let described = self.describe(&table.name)?;
        let mut indexes = vec![IndexInfo {
            name: "PRIMARY".into(),
            columns: key_names(&described["KeySchema"]),
            unique: true,
            primary: true,
            ..Default::default()
        }];
        for kind in ["GlobalSecondaryIndexes", "LocalSecondaryIndexes"] {
            for index in described[kind].as_array().into_iter().flatten() {
                indexes.push(IndexInfo {
                    name: index["IndexName"].as_str().unwrap_or_default().to_string(),
                    columns: key_names(&index["KeySchema"]),
                    unique: false,
                    primary: false,
                    ..Default::default()
                });
            }
        }
        Ok(indexes)
    }

    /// What `aws dynamodb create-table --cli-input-json` takes to make the
    /// table again.
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let t = self.describe(&table.name)?;
        let billing = t["BillingModeSummary"]["BillingMode"].as_str().unwrap_or("PROVISIONED");
        let throughput = |p: &Json| json!({ "ReadCapacityUnits": p["ReadCapacityUnits"], "WriteCapacityUnits": p["WriteCapacityUnits"] });
        let mut input = json!({
            "TableName": t["TableName"],
            "AttributeDefinitions": t["AttributeDefinitions"],
            "KeySchema": t["KeySchema"],
            "BillingMode": billing,
        });
        if billing == "PROVISIONED" {
            input["ProvisionedThroughput"] = throughput(&t["ProvisionedThroughput"]);
        }
        for kind in ["GlobalSecondaryIndexes", "LocalSecondaryIndexes"] {
            let Some(indexes) = t[kind].as_array() else { continue };
            input[kind] = indexes
                .iter()
                .map(|index| {
                    let mut made = json!({ "IndexName": index["IndexName"], "KeySchema": index["KeySchema"], "Projection": index["Projection"] });
                    if kind == "GlobalSecondaryIndexes" && billing == "PROVISIONED" {
                        made["ProvisionedThroughput"] = throughput(&index["ProvisionedThroughput"]);
                    }
                    made
                })
                .collect();
        }
        if t["StreamSpecification"].is_object() {
            input["StreamSpecification"] = t["StreamSpecification"].clone();
        }
        if let Some(class) = t["TableClassSummary"]["TableClass"].as_str() {
            input["TableClass"] = json!(class);
        }
        if t["DeletionProtectionEnabled"] == true {
            input["DeletionProtectionEnabled"] = json!(true);
        }
        Ok(Some(serde_json::to_string_pretty(&input)?))
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let t = self.describe(&table.name)?;
        let mut extra = Vec::new();
        let mut add = |name: &str, value: Option<String>| {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                extra.push((name.to_string(), value));
            }
        };
        add("Status", t["TableStatus"].as_str().map(String::from));
        let billing = t["BillingModeSummary"]["BillingMode"].as_str().unwrap_or("PROVISIONED");
        add("Capacity", Some(if billing == "PAY_PER_REQUEST" { "On demand".into() } else { "Provisioned".into() }));
        if billing == "PROVISIONED" {
            let p = &t["ProvisionedThroughput"];
            add("Read / write units", Some(format!("{} / {}", p["ReadCapacityUnits"], p["WriteCapacityUnits"])));
        }
        add("Table class", t["TableClassSummary"]["TableClass"].as_str().map(String::from));
        add(
            "Stream",
            t["StreamSpecification"]["StreamEnabled"]
                .as_bool()
                .map(|on| if on { t["StreamSpecification"]["StreamViewType"].as_str().unwrap_or("on").into() } else { "Off".into() }),
        );
        add(
            "Created",
            t["CreationDateTime"]
                .as_f64()
                .and_then(|s| jiff::Timestamp::from_second(s as i64).ok())
                .map(|at| at.strftime("%Y-%m-%d %H:%M:%S UTC").to_string()),
        );
        add("ARN", t["TableArn"].as_str().map(String::from));
        Ok(TableStats {
            // DynamoDB updates both about every six hours.
            rows: t["ItemCount"].as_u64(),
            estimated: true,
            size_bytes: t["TableSizeBytes"].as_u64(),
            extra,
            ..Default::default()
        })
    }

    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        Ok(self.describe(&table.name)?["ItemCount"].as_u64())
    }

    /// A scan that only counts. PartiQL has no COUNT, so a filtered table
    /// isn't counted.
    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        if filter.is_some() {
            bail!("DynamoDB's PartiQL doesn't count");
        }
        self.cancelled.store(false, Ordering::Relaxed);
        let mut total = 0;
        let mut start: Option<Json> = None;
        loop {
            let mut body = json!({ "TableName": table.name, "Select": "COUNT" });
            if let Some(start) = start.take() {
                body["ExclusiveStartKey"] = start;
            }
            let page = self.aws.call("Scan", &body)?;
            total += page["Count"].as_u64().unwrap_or(0);
            match &page["LastEvaluatedKey"] {
                Json::Object(_) => start = Some(page["LastEvaluatedKey"].clone()),
                _ => return Ok(total),
            }
            self.check_cancelled()?;
        }
    }

    /// PartiQL has no LIMIT or OFFSET: the page reads the rows before it
    /// too. An order needs a WHERE on the partition key, as DynamoDB says
    /// when there's none.
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        let mut sql = format!("SELECT * FROM {}", quoted(&table.name));
        if let Some(filter) = filter {
            sql.push_str(&format!(" WHERE {filter}"));
        }
        if let Some((column, ascending)) = order_by {
            sql.push_str(&format!(" ORDER BY {} {}", quoted(column), if ascending { "ASC" } else { "DESC" }));
        }
        let (mut items, _) = self.items(&sql, offset + limit)?;
        items.drain(..offset.min(items.len()));
        Ok(result(&items, &self.keys(&table.name)?))
    }

    fn explain(&self, _statement: &str) -> Result<QueryResult> {
        bail!("DynamoDB has no EXPLAIN: a SELECT queries when its WHERE names the partition key, and scans otherwise")
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        Ok(self.execute_limited(sql, usize::MAX)?.0)
    }

    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let started = Instant::now();
        let mut last = (QueryResult::default(), false);
        let mut affected = 0;
        for range in tm_sql::split(sql, Dialect::Postgres) {
            let statement = sql[range].trim().trim_end_matches(';').trim();
            if statement.is_empty() {
                continue;
            }
            let (result, more) = self.run(statement, limit)?;
            affected += result.affected.unwrap_or(0);
            if result.has_rows() || !last.0.has_rows() {
                last = (result, more);
            }
        }
        if !last.0.has_rows() {
            last.0.affected = Some(affected);
        }
        last.0.elapsed = started.elapsed();
        Ok(last)
    }

    fn stream(&self, sql: &str, _size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        let statement = sql.trim().trim_end_matches(';');
        // Each page's columns are the first page's: an attribute it
        // lacked comes as NULL, one only later items have is left out.
        let mut columns: Option<Vec<String>> = None;
        let order = from_table(statement).map(|t| self.keys(&t).unwrap_or_default()).unwrap_or_default();
        self.statement(statement, &mut |items| {
            let columns = columns.get_or_insert_with(|| result(&items, &order).columns);
            let rows = items.iter().map(|item| columns.iter().map(|c| item.get(c).map_or(Value::Null, value)).collect());
            batch(rows.collect())
        })?;
        Ok(())
    }

    /// ExecuteTransaction: all of them or none, 100 at most.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        if statements.len() > 100 {
            bail!("DynamoDB runs at most 100 statements in a transaction");
        }
        let statements: Vec<Json> = statements.iter().map(|s| json!({ "Statement": s })).collect();
        self.aws.call("ExecuteTransaction", &json!({ "TransactStatements": statements }))?;
        Ok(statements.len() as u64)
    }

    fn can_edit(&self) -> bool {
        false
    }

    fn cancel(&self) -> Result<()> {
        self.cancelled.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_aws::Credentials;
    use tm_http::mock::Server;

    fn db(server: &Server) -> DynamoDb {
        let credentials = Credentials { access_key: "AKIA".into(), secret_key: "s".into(), session_token: None };
        DynamoDb::new(Aws::new("dynamodb", "us-east-1", server.url(), credentials, "1.0", "DynamoDB_20120810"))
    }

    fn orders() -> Json {
        json!({ "Table": {
            "TableName": "Orders",
            "KeySchema": [{ "AttributeName": "placed", "KeyType": "RANGE" }, { "AttributeName": "customer", "KeyType": "HASH" }],
            "AttributeDefinitions": [
                { "AttributeName": "customer", "AttributeType": "S" },
                { "AttributeName": "placed", "AttributeType": "N" },
                { "AttributeName": "status", "AttributeType": "S" },
            ],
            "GlobalSecondaryIndexes": [{
                "IndexName": "ByStatus", "KeySchema": [{ "AttributeName": "status", "KeyType": "HASH" }],
                "Projection": { "ProjectionType": "ALL" }, "IndexStatus": "ACTIVE", "ItemCount": 3,
            }],
            "BillingModeSummary": { "BillingMode": "PAY_PER_REQUEST" },
            "ItemCount": 3, "TableSizeBytes": 420, "TableStatus": "ACTIVE", "CreationDateTime": 1765256400.5,
        }})
    }

    #[test]
    fn attribute_values_become_cells() {
        assert_eq!(value(&json!({ "S": "hi" })), Value::from("hi"));
        assert_eq!(value(&json!({ "N": "42" })), Value::Int(42));
        assert_eq!(value(&json!({ "N": "4.5" })), Value::Float(4.5));
        assert_eq!(value(&json!({ "N": "123456789012345678901234567890" })), Value::from("123456789012345678901234567890"));
        assert_eq!(value(&json!({ "B": "Af8=" })), Value::Blob(vec![1, 255]));
        assert_eq!(value(&json!({ "NULL": true })), Value::Null);
        assert_eq!(
            value(&json!({ "M": { "tags": { "SS": ["a", "b"] }, "n": { "N": "1.50" }, "l": { "L": [{ "BOOL": true }] } } })),
            Value::from(r#"{"tags":["a","b"],"n":1.5,"l":[true]}"#)
        );
        assert_eq!(from_table(r#"SELECT * FROM "Orders"."ByStatus" WHERE x = 1"#).as_deref(), Some("Orders"));
        assert_eq!(from_table("select a from Orders;").as_deref(), Some("Orders"));
    }

    #[test]
    fn pages_put_the_keys_first_and_read_dynamodbs_pages() {
        let server = Server::start(|request| {
            let body = request.json();
            match (request.header("x-amz-target").unwrap_or_default(), body["NextToken"].as_str()) {
                ("DynamoDB_20120810.DescribeTable", _) => (200, orders().to_string()),
                ("DynamoDB_20120810.ListTables", _) => (200, json!({ "TableNames": ["Orders"] }).to_string()),
                ("DynamoDB_20120810.ExecuteStatement", None) => (
                    200,
                    json!({ "NextToken": "p2", "Items": [
                        { "total": { "N": "10" }, "customer": { "S": "ada" }, "placed": { "N": "1" } },
                    ]})
                    .to_string(),
                ),
                ("DynamoDB_20120810.ExecuteStatement", Some("p2")) => (
                    200,
                    json!({ "Items": [
                        { "customer": { "S": "bob" }, "placed": { "N": "2" }, "note": { "S": "gift" } },
                        { "customer": { "S": "cy" }, "placed": { "N": "3" } },
                    ]})
                    .to_string(),
                ),
                _ => (400, json!({ "__type": "x#ValidationException", "message": "no" }).to_string()),
            }
        });
        let db = db(&server);
        let page = db.page(&TableInfo::new("Orders"), Some("\"placed\" > 0"), None, 2, 1).unwrap();
        assert_eq!(page.columns, ["customer", "placed", "note"]);
        assert_eq!(page.rows, vec![
            vec![Value::from("bob"), Value::Int(2), Value::from("gift")],
            vec![Value::from("cy"), Value::Int(3), Value::Null],
        ]);
        let sent: Vec<Json> = server.requests().iter().filter(|r| r.json()["Statement"].is_string()).map(|r| r.json()).collect();
        assert_eq!(sent[0]["Statement"], "SELECT * FROM \"Orders\" WHERE \"placed\" > 0");
        assert_eq!(sent[1]["NextToken"], "p2");

        let (first, more) = db.execute_limited("SELECT * FROM Orders", 1).unwrap();
        assert_eq!((first.rows.len(), more), (1, true));

        let columns = db.columns(&TableInfo::new("Orders")).unwrap();
        let shown: Vec<(&str, &str, bool, Option<&str>)> =
            columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.primary_key, c.comment.as_deref())).collect();
        assert_eq!(shown, [
            ("customer", "String", true, Some("partition key")),
            ("placed", "Number", true, Some("sort key")),
            ("status", "String", false, Some("index key")),
            ("note", "String", false, None),
            ("total", "Number", false, None),
        ]);
        // Autocomplete reads no items.
        let statements = server.requests().iter().filter(|r| r.json()["Statement"].is_string()).count();
        let all = db.all_columns().unwrap().unwrap();
        let names: Vec<&str> = all[0].columns.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["customer", "placed", "status"]);
        assert_eq!(server.requests().iter().filter(|r| r.json()["Statement"].is_string()).count(), statements);

        let indexes = db.indexes(&TableInfo::new("Orders")).unwrap();
        assert_eq!((indexes[0].columns.clone(), indexes[1].name.as_str()), (vec!["customer".to_string(), "placed".into()], "ByStatus"));

        let ddl: Json = serde_json::from_str(&db.ddl(&TableInfo::new("Orders")).unwrap().unwrap()).unwrap();
        assert_eq!(ddl["BillingMode"], "PAY_PER_REQUEST");
        assert_eq!(ddl["GlobalSecondaryIndexes"][0], json!({ "IndexName": "ByStatus", "KeySchema": [{ "AttributeName": "status", "KeyType": "HASH" }], "Projection": { "ProjectionType": "ALL" } }));
        assert!(ddl.get("ProvisionedThroughput").is_none());
        let stats = db.stats(&TableInfo::new("Orders")).unwrap();
        assert_eq!((stats.rows, stats.estimated, stats.size_bytes), (Some(3), true, Some(420)));
        assert!(stats.extra.contains(&("Created".into(), "2025-12-09 05:00:00 UTC".into())), "{:?}", stats.extra);
        assert!(!db.can_edit());
    }

    #[test]
    fn changes_count_and_errors_read_as_aws_says() {
        let server = Server::start(|request| {
            let body = request.json();
            let statement = body["Statement"].as_str().unwrap_or_default();
            match request.header("x-amz-target").unwrap_or_default() {
                "DynamoDB_20120810.Scan" if body.get("ExclusiveStartKey").is_none() => {
                    (200, json!({ "Count": 2, "LastEvaluatedKey": { "customer": { "S": "b" } } }).to_string())
                }
                "DynamoDB_20120810.Scan" => (200, json!({ "Count": 1 }).to_string()),
                _ if statement.starts_with("DELETE") && statement.contains("'gone'") => (200, json!({ "Items": [] }).to_string()),
                _ if statement.starts_with("DELETE") => (200, json!({ "Items": [{ "customer": { "S": "a" } }] }).to_string()),
                _ if statement.starts_with("UPDATE") => (200, "{}".into()),
                "DynamoDB_20120810.ExecuteTransaction" => (200, "{}".into()),
                _ => (
                    400,
                    json!({ "__type": "com.amazonaws.dynamodb.v20120810#ValidationException", "message": "Statement wasn't well formed" })
                        .to_string(),
                ),
            }
        });
        let db = db(&server);
        assert_eq!(db.count(&TableInfo::new("Orders"), None).unwrap(), 3);
        let deleted = db.execute("DELETE FROM Orders WHERE customer = 'a' AND placed = 1").unwrap();
        assert_eq!(deleted.affected, Some(1));
        let last = server.requests().last().unwrap().json();
        assert_eq!(last["Statement"], "DELETE FROM Orders WHERE customer = 'a' AND placed = 1 RETURNING ALL OLD *");
        assert_eq!(db.execute("DELETE FROM Orders WHERE customer = 'gone' AND placed = 1").unwrap().affected, Some(0));
        let both = db.execute("UPDATE Orders SET n = 1 WHERE customer = 'a' AND placed = 1; UPDATE Orders SET n = 2 WHERE customer = 'b' AND placed = 1").unwrap();
        assert_eq!(both.affected, Some(2));
        assert_eq!(db.execute_in_transaction(&["UPDATE a".into(), "UPDATE b".into()]).unwrap(), 2);
        assert_eq!(db.execute("SELEC nope").unwrap_err().to_string(), "Statement wasn't well formed (ValidationException)");
    }
}
