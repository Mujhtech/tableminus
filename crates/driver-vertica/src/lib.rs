//! Vertica driver, over Vertica's client protocol (`wire`).
//!
//! The catalog is `v_catalog`'s: tables and views, their columns, primary
//! and foreign keys (declared; Vertica checks them only when told to).
//! Vertica has projections, not indexes, so a table's indexes are its
//! primary key. A session commits each statement as it runs; grid edits
//! commit together, or none of them do.

mod wire;

use std::{
    collections::HashSet,
    sync::{Mutex, MutexGuard},
    time::Instant,
};

use anyhow::Result;
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, ForeignKey, IndexInfo, QueryResult, TableColumns, TableInfo,
    TableKind, TableStats, Value,
};

pub use wire::Tls;

pub struct Vertica {
    connection: Mutex<wire::Connection>,
    cancel: wire::CancelKey,
}

/// Vertica's numbers for its types (not PostgreSQL's).
mod types {
    pub const BOOL: u32 = 5;
    pub const INT8: u32 = 6;
    pub const FLOAT8: u32 = 7;
    pub const VARBINARY: u32 = 17;
    pub const LONG_VARBINARY: u32 = 116;
    pub const BINARY: u32 = 117;
}

/// Binary as Vertica writes it in text: octal escapes for other bytes.
fn unescape_binary(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        match text[i] {
            b'\\' if text.get(i + 1) == Some(&b'\\') => {
                out.push(b'\\');
                i += 2;
            }
            b'\\' if text.get(i + 1..i + 4).is_some_and(|d| d.iter().all(|c| (b'0'..=b'7').contains(c))) => {
                let digits = &text[i + 1..i + 4];
                let n = digits.iter().fold(0u32, |n, d| n * 8 + (d - b'0') as u32);
                out.push(n as u8);
                i += 4;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

/// A cell as Vertica's text gives it, of the type its number says.
pub fn value(cell: Option<&[u8]>, type_oid: u32) -> Value {
    let Some(bytes) = cell else {
        return Value::Null;
    };
    let text = || String::from_utf8_lossy(bytes).into_owned();
    match type_oid {
        types::BOOL => match bytes {
            b"t" => Value::Bool(true),
            b"f" => Value::Bool(false),
            _ => Value::Text(text()),
        },
        types::INT8 => text().parse().map_or_else(|_| Value::Text(text()), Value::Int),
        types::FLOAT8 => text().parse().map_or_else(|_| Value::Text(text()), Value::Float),
        types::VARBINARY | types::LONG_VARBINARY | types::BINARY => Value::Blob(unescape_binary(bytes)),
        // Numeric keeps every digit; dates and times as Vertica writes them.
        _ => Value::Text(text()),
    }
}

fn result(reply: wire::Reply) -> QueryResult {
    let columns: Vec<String> = reply.columns.iter().map(|c| c.name.clone()).collect();
    let rows = reply
        .rows
        .iter()
        .map(|row| reply.columns.iter().enumerate().map(|(i, c)| value(row.get(i).and_then(|v| v.as_deref()), c.type_oid)).collect())
        .collect();
    QueryResult { columns, rows, ..Default::default() }
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// A name as `EXPORT_TABLES` reads it: plain where it can be.
fn export_name(name: &str) -> String {
    let plain = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if plain { name.to_string() } else { Dialect::Postgres.quote_ident(name) }
}

impl Vertica {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let host = if config.host.trim().is_empty() { "127.0.0.1" } else { config.host.trim() };
        let port = if config.port == 0 { 5433 } else { config.port };
        let mut connection = wire::Connection::connect(
            host,
            port,
            &config.user,
            &config.password,
            config.database.trim(),
            Tls::from_mode(config.option("sslmode")),
        )?;
        // As TablePlus and Vertica's own drivers do: each statement
        // commits as it runs.
        connection.query("SET SESSION AUTOCOMMIT TO ON")?;
        let cancel = connection.cancel_key();
        Ok(Self { connection: Mutex::new(connection), cancel })
    }

    fn session(&self) -> MutexGuard<'_, wire::Connection> {
        self.connection.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// One statement's result: rows, or the rows it changed.
    fn run(session: &mut wire::Connection, statement: &str) -> Result<QueryResult> {
        let replies = session.query(statement)?;
        let verb = statement.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
        let mut last = QueryResult { affected: Some(0), ..Default::default() };
        for reply in replies {
            // Vertica says what a change did as a row: OUTPUT, the count.
            let output = reply.columns.len() == 1
                && reply.columns[0].name == "OUTPUT"
                && matches!(verb.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY");
            let count = reply.tag.rsplit(' ').next().and_then(|n| n.parse().ok());
            let result = match output {
                true => {
                    let n = reply.rows.first().and_then(|r| r.first().cloned().flatten());
                    let n = n.and_then(|n| String::from_utf8_lossy(&n).parse().ok()).unwrap_or(0);
                    QueryResult { affected: Some(n), ..Default::default() }
                }
                false if reply.columns.is_empty() => QueryResult { affected: Some(count.unwrap_or(0)), ..Default::default() },
                false => result(reply),
            };
            if result.has_rows() || !last.has_rows() {
                last = result;
            }
        }
        Ok(last)
    }

    fn rows(&self, sql: &str) -> Result<Vec<Vec<Value>>> {
        Ok(Self::run(&mut self.session(), sql)?.rows)
    }

    fn quoted(text: &str) -> String {
        Dialect::Postgres.quote_str(text)
    }

    /// `table_schema = '…' AND table_name = '…'` for a table.
    fn where_table(table: &TableInfo, schema_column: &str, name_column: &str) -> String {
        format!(
            "{schema_column} = {} AND {name_column} = {}",
            Self::quoted(table.schema.as_deref().unwrap_or("public")),
            Self::quoted(&table.name)
        )
    }
}

impl Database for Vertica {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let rows = self.rows(
            "SELECT table_schema, table_name, 'TABLE' FROM v_catalog.tables WHERE NOT is_system_table \
             UNION ALL SELECT table_schema, table_name, 'VIEW' FROM v_catalog.views WHERE NOT is_system_view \
             ORDER BY 1, 3, 2",
        )?;
        Ok(rows
            .iter()
            .map(|row| TableInfo {
                schema: Some(text(&row[0])),
                name: text(&row[1]),
                kind: if text(&row[2]) == "VIEW" { TableKind::View } else { TableKind::Table },
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        if table.kind == TableKind::View {
            let rows = self.rows(&format!(
                "SELECT column_name, data_type FROM v_catalog.view_columns WHERE {} ORDER BY ordinal_position",
                Self::where_table(table, "table_schema", "table_name")
            ))?;
            return Ok(rows
                .iter()
                .map(|row| ColumnInfo {
                    name: text(&row[0]),
                    data_type: text(&row[1]),
                    nullable: true,
                    default: None,
                    primary_key: false,
                    comment: None,
                    ..Default::default()
                })
                .collect());
        }
        let keys: HashSet<String> = self
            .rows(&format!(
                "SELECT column_name FROM v_catalog.primary_keys WHERE {}",
                Self::where_table(table, "table_schema", "table_name")
            ))?
            .iter()
            .map(|row| text(&row[0]))
            .collect();
        let rows = self.rows(&format!(
            "SELECT column_name, data_type, is_nullable, column_default FROM v_catalog.columns \
             WHERE {} ORDER BY ordinal_position",
            Self::where_table(table, "table_schema", "table_name")
        ))?;
        Ok(rows
            .iter()
            .map(|row| {
                let name = text(&row[0]);
                ColumnInfo {
                    primary_key: keys.contains(&name),
                    name,
                    data_type: text(&row[1]),
                    nullable: !matches!(row[2], Value::Bool(false)),
                    default: Some(text(&row[3])).filter(|d| !d.is_empty()),
                    comment: None,
                    ..Default::default()
                }
            })
            .collect())
    }

    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let tables: HashSet<(String, String)> =
            self.tables()?.into_iter().map(|t| (t.schema.unwrap_or_default(), t.name)).collect();
        let rows = self.rows(
            "SELECT table_schema, table_name, column_name, data_type, ordinal_position FROM v_catalog.columns \
             UNION ALL SELECT table_schema, table_name, column_name, data_type, ordinal_position FROM v_catalog.view_columns \
             ORDER BY 1, 2, 5",
        )?;
        Ok(Some(tm_core::group_columns(
            rows.iter()
                .map(|row| (text(&row[0]), text(&row[1]), text(&row[2]), text(&row[3])))
                .filter(|(schema, table, _, _)| tables.contains(&(schema.clone(), table.clone())))
                .map(|(schema, table, column, data_type)| (Some(schema), table, column, data_type)),
        )))
    }

    /// The primary key: Vertica keeps projections, not indexes.
    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let rows = self.rows(&format!(
            "SELECT constraint_name, column_name FROM v_catalog.primary_keys WHERE {} ORDER BY ordinal_position",
            Self::where_table(table, "table_schema", "table_name")
        ))?;
        let Some(first) = rows.first() else {
            return Ok(vec![]);
        };
        Ok(vec![IndexInfo {
            name: text(&first[0]),
            columns: rows.iter().map(|row| text(&row[1])).collect(),
            unique: true,
            primary: true,
            ..Default::default()
        }])
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let rows = self.rows(&format!(
            "SELECT constraint_name, column_name, reference_table_schema, reference_table_name, reference_column_name \
             FROM v_catalog.foreign_keys WHERE {} ORDER BY constraint_name, ordinal_position",
            Self::where_table(table, "table_schema", "table_name")
        ))?;
        let mut keys: Vec<ForeignKey> = Vec::new();
        for row in &rows {
            let name = text(&row[0]);
            if keys.last().is_none_or(|k| k.name != name) {
                keys.push(ForeignKey {
                    name: name.clone(),
                    columns: vec![],
                    ref_table: TableInfo { schema: Some(text(&row[2])), ..TableInfo::new(text(&row[3])) },
                    ref_columns: vec![],
                    on_update: None,
                    on_delete: None,
                    ..Default::default()
                });
            }
            let key = keys.last_mut().expect("pushed above");
            key.columns.push(text(&row[1]));
            key.ref_columns.push(text(&row[4]));
        }
        Ok(keys)
    }

    /// `EXPORT_TABLES` for a table (its constraints too, no projections);
    /// a view's definition.
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        if table.kind == TableKind::View {
            let rows = self.rows(&format!(
                "SELECT view_definition FROM v_catalog.views WHERE {}",
                Self::where_table(table, "table_schema", "table_name")
            ))?;
            return Ok(rows.first().map(|row| {
                format!("CREATE VIEW {} AS\n{}", Dialect::Postgres.qualified(table), text(&row[0]).trim())
            }));
        }
        let name = format!("{}.{}", export_name(schema), export_name(&table.name));
        let rows = self.rows(&format!("SELECT EXPORT_TABLES('', {})", Self::quoted(&name)))?;
        Ok(rows.first().map(|row| text(&row[0]).trim().to_string()))
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let rows = Some(self.count(table, None)?);
        if table.kind == TableKind::View {
            return Ok(TableStats { rows, ..Default::default() });
        }
        // Monitoring tables can be closed to the user: then no size.
        let size = self
            .rows(&format!(
                "SELECT SUM(used_bytes) FROM v_monitor.projection_storage WHERE {}",
                Self::where_table(table, "anchor_table_schema", "anchor_table_name")
            ))
            .ok()
            .and_then(|rows| match rows.first()?.first()? {
                Value::Int(n) => Some(*n as u64),
                other => text(other).parse().ok(),
            });
        let mut extra = Vec::new();
        let about = self.rows(&format!(
            "SELECT owner_name, create_time, partition_expression FROM v_catalog.tables WHERE {}",
            Self::where_table(table, "table_schema", "table_name")
        ))?;
        if let Some(row) = about.first() {
            for (label, value) in [("Owner", &row[0]), ("Created", &row[1]), ("Partitioned by", &row[2])] {
                let value = text(value);
                if !value.is_empty() {
                    extra.push((label.to_string(), value));
                }
            }
        }
        Ok(TableStats { rows, size_bytes: size, extra, ..Default::default() })
    }

    fn schemas(&self) -> Result<Vec<String>> {
        let rows = self.rows(
            "SELECT schema_name FROM v_catalog.schemata WHERE NOT is_system_schema \
             ORDER BY CASE WHEN schema_name = 'public' THEN 0 ELSE 1 END, schema_name",
        )?;
        Ok(rows.iter().map(|row| text(&row[0])).collect())
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut session = self.session();
        let mut last = QueryResult::default();
        let mut affected = 0;
        for range in tm_sql::split(sql, Dialect::Postgres) {
            let statement = sql[range].trim().trim_end_matches(';').trim();
            if statement.is_empty() {
                continue;
            }
            let result = Self::run(&mut session, statement)?;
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

    /// With autocommit off for them, then a COMMIT, or a ROLLBACK when one
    /// fails.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut session = self.session();
        session.query("SET SESSION AUTOCOMMIT TO OFF")?;
        let mut changed = 0;
        let mut failure = None;
        for statement in statements {
            match Self::run(&mut session, statement) {
                Ok(result) => changed += result.affected.unwrap_or(0),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        let end = if failure.is_some() { "ROLLBACK" } else { "COMMIT" };
        let ended = session.query(end);
        session.query("SET SESSION AUTOCOMMIT TO ON")?;
        if let Some(error) = failure {
            return Err(error);
        }
        ended?;
        Ok(changed)
    }

    fn cancel(&self) -> Result<()> {
        self.cancel.cancel()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::fake::{self, Answer};

    fn connect(port: u16) -> Vertica {
        let mut config = ConnectionConfig::new(tm_core::Driver::Postgres);
        config.host = "127.0.0.1".into();
        config.port = port;
        config.user = "dbadmin".into();
        config.options.insert("sslmode".into(), "disable".into());
        Vertica::connect(&config).unwrap()
    }

    fn ok() -> Vec<u8> {
        0i32.to_be_bytes().to_vec()
    }

    #[test]
    fn cells_take_verticas_types() {
        let cell = |text: &'static [u8]| Some(text);
        assert_eq!(value(cell(b"t"), types::BOOL), Value::Bool(true));
        assert_eq!(value(cell(b"-42"), types::INT8), Value::Int(-42));
        assert_eq!(value(cell(b"Infinity"), types::FLOAT8), Value::Float(f64::INFINITY));
        assert_eq!(value(cell(br"\001\377a\\"), types::VARBINARY), Value::Blob(vec![1, 255, b'a', b'\\']));
        assert_eq!(value(cell(b"12345678901234567890.25"), 16), Value::from("12345678901234567890.25"));
        assert_eq!(value(None, types::INT8), Value::Null);
        assert_eq!(export_name("orders"), "orders");
        assert_eq!(export_name("Order Lines"), "\"Order Lines\"");
    }

    #[test]
    fn the_catalog_and_changes_read_as_vertica_gives_them() {
        let (port, seen) = fake::serve(ok(), None, |sql| {
            if sql.starts_with("SET SESSION") || sql == "COMMIT" || sql == "ROLLBACK" {
                return vec![Answer::Done("SET")];
            }
            if sql.contains("FROM v_catalog.tables WHERE NOT") {
                return vec![Answer::Rows(
                    vec![("table_schema", 9), ("table_name", 9), ("?column?", 9)],
                    vec![
                        vec![Some("public"), Some("orders"), Some("TABLE")],
                        vec![Some("public"), Some("paid"), Some("VIEW")],
                    ],
                    "SELECT",
                )];
            }
            if sql.starts_with("SELECT column_name FROM v_catalog.primary_keys") {
                return vec![Answer::Rows(vec![("column_name", 9)], vec![vec![Some("id")]], "SELECT")];
            }
            if sql.starts_with("SELECT column_name, data_type, is_nullable") {
                return vec![Answer::Rows(
                    vec![("column_name", 9), ("data_type", 9), ("is_nullable", 5), ("column_default", 9)],
                    vec![
                        vec![Some("id"), Some("int"), Some("f"), None],
                        vec![Some("total"), Some("numeric(10,2)"), Some("t"), Some("0")],
                    ],
                    "SELECT",
                )];
            }
            if sql.starts_with("SELECT constraint_name, column_name, reference") {
                return vec![Answer::Rows(
                    vec![("a", 9), ("b", 9), ("c", 9), ("d", 9), ("e", 9)],
                    vec![
                        vec![Some("fk_customer"), Some("customer_id"), Some("public"), Some("customers"), Some("id")],
                        vec![Some("fk_customer"), Some("region"), Some("public"), Some("customers"), Some("region")],
                    ],
                    "SELECT",
                )];
            }
            if sql.starts_with("SELECT EXPORT_TABLES") {
                return vec![Answer::Rows(
                    vec![("EXPORT_TABLES", 9)],
                    vec![vec![Some("\nCREATE TABLE public.orders\n(\n    id int NOT NULL\n);\n")]],
                    "SELECT",
                )];
            }
            if sql.starts_with("INSERT") {
                return vec![Answer::Rows(vec![("OUTPUT", 6)], vec![vec![Some("2")]], "INSERT")];
            }
            if sql.starts_with("UPDATE") && sql.contains("broken") {
                return vec![Answer::Error("Column \"broken\" does not exist")];
            }
            if sql.starts_with("UPDATE") {
                return vec![Answer::Rows(vec![("OUTPUT", 6)], vec![vec![Some("1")]], "UPDATE")];
            }
            vec![Answer::Rows(vec![("count", 6)], vec![vec![Some("3")]], "SELECT")]
        });
        let db = connect(port);
        assert_eq!(seen.recv().unwrap(), "user dbadmin");
        assert_eq!(seen.recv().unwrap(), "SET SESSION AUTOCOMMIT TO ON");

        let tables = db.tables().unwrap();
        assert_eq!((tables[0].name.as_str(), tables[1].kind), ("orders", TableKind::View));
        let orders = &tables[0];
        let columns = db.columns(orders).unwrap();
        let shown: Vec<(&str, bool, bool, Option<&str>)> =
            columns.iter().map(|c| (c.name.as_str(), c.primary_key, c.nullable, c.default.as_deref())).collect();
        assert_eq!(shown, [("id", true, false, None), ("total", false, true, Some("0"))]);
        let keys = db.foreign_keys(orders).unwrap();
        assert_eq!((keys.len(), keys[0].columns.clone(), keys[0].ref_table.name.as_str()), (1, vec!["customer_id".to_string(), "region".into()], "customers"));
        assert_eq!(db.ddl(orders).unwrap().unwrap(), "CREATE TABLE public.orders\n(\n    id int NOT NULL\n);");
        assert_eq!(db.count(orders, None).unwrap(), 3);

        assert_eq!(db.execute("INSERT INTO orders VALUES (1), (2)").unwrap().affected, Some(2));
        assert_eq!(db.execute_in_transaction(&["UPDATE a".into(), "UPDATE b".into()]).unwrap(), 2);
        let error = db.execute_in_transaction(&["UPDATE a".into(), "UPDATE broken".into()]).unwrap_err();
        assert_eq!(error.to_string(), "Column \"broken\" does not exist");
        let sent: Vec<String> = seen.try_iter().collect();
        let tail = &sent[sent.len() - 10..];
        assert_eq!(tail, [
            "SET SESSION AUTOCOMMIT TO OFF",
            "UPDATE a",
            "UPDATE b",
            "COMMIT",
            "SET SESSION AUTOCOMMIT TO ON",
            "SET SESSION AUTOCOMMIT TO OFF",
            "UPDATE a",
            "UPDATE broken",
            "ROLLBACK",
            "SET SESSION AUTOCOMMIT TO ON",
        ]);
    }
}
