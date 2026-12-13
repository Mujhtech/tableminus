//! DuckDB driver (DuckDB compiled in).
//!
//! Results are read as Arrow batches, so every DuckDB type (lists, structs,
//! decimals, timestamps…) displays as text, while numbers, booleans and
//! blobs keep their type.

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context as _, Result};
use duckdb::{
    Connection, InterruptHandle,
    arrow::{
        array::{Array, AsArray},
        compute::cast,
        datatypes::{DataType, Float64Type, Int64Type, UInt64Type},
        record_batch::RecordBatch,
        util::display::array_value_to_string,
    },
};
use tm_core::{
    CheckInfo, ColumnInfo, Database, Dialect, ForeignKey, IndexInfo, ObjectInfo, ObjectKind, QueryResult, TableInfo,
    TableKind, TableStats, Value,
};

pub struct DuckDb {
    conn: Mutex<Connection>,
    interrupt: Arc<InterruptHandle>,
}

impl DuckDb {
    /// Open a database file; an empty path opens an in-memory database.
    pub fn open(path: &str) -> Result<Self> {
        let conn = if path.is_empty() {
            Connection::open_in_memory()?
        } else {
            Connection::open(path).with_context(|| format!("opening {path}"))?
        };
        Ok(Self {
            interrupt: conn.interrupt_handle(),
            conn: Mutex::new(conn),
        })
    }

    /// Rows of a catalog query as text (NULL as `None`).
    fn strings(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let conn = self.conn.lock().unwrap();
        let (result, _) = run(&conn, sql, usize::MAX)?;
        Ok(result
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|v| (!v.is_null()).then(|| v.to_string()))
                    .collect()
            })
            .collect())
    }
}

/// Statements that return rows (the rest report a count).
fn returns_rows(sql: &str) -> bool {
    let first = sql
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|w| !w.is_empty())
        .unwrap_or_default()
        .to_ascii_uppercase();
    matches!(
        first.as_str(),
        "SELECT" | "WITH" | "FROM" | "VALUES" | "SHOW" | "DESCRIBE" | "DESC" | "SUMMARIZE"
            | "PRAGMA" | "EXPLAIN" | "TABLE" | "PIVOT" | "UNPIVOT" | "CALL"
    ) || sql.to_ascii_uppercase().contains("RETURNING")
}

/// Runs one statement, keeping at most `limit` rows: the result, and whether
/// it had more. The batches past the limit aren't decoded.
fn run(conn: &Connection, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
    let started = Instant::now();
    let mut stmt = conn.prepare(sql)?;
    let arrow = stmt.query_arrow([])?;
    let schema = arrow.get_schema();
    let columns: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    let mut rows = Vec::new();
    for batch in arrow {
        rows.extend(decode_batch(&batch)?);
        if rows.len() > limit {
            break;
        }
    }
    if !returns_rows(sql) {
        // DML reports `Count`; DDL reports nothing.
        let affected = match (columns.as_slice(), rows.first().and_then(|r| r.first())) {
            ([name], Some(Value::Int(n))) if name == "Count" => *n as u64,
            _ => 0,
        };
        let result = QueryResult {
            affected: Some(affected),
            elapsed: started.elapsed(),
            ..Default::default()
        };
        return Ok((result, false));
    }
    let more = rows.len() > limit;
    rows.truncate(limit);
    let result = QueryResult {
        columns,
        rows,
        affected: None,
        elapsed: started.elapsed(),
    };
    Ok((result, more))
}

fn decode_batch(batch: &RecordBatch) -> Result<Vec<Vec<Value>>> {
    let decoded: Vec<Vec<Value>> = batch
        .columns()
        .iter()
        .map(|array| decode_column(array.as_ref()))
        .collect::<Result<_>>()?;
    Ok((0..batch.num_rows())
        .map(|row| decoded.iter().map(|column| column[row].clone()).collect())
        .collect())
}

fn decode_column(array: &dyn Array) -> Result<Vec<Value>> {
    let len = array.len();
    let null = |row: usize| array.is_null(row);
    Ok(match array.data_type() {
        DataType::Null => vec![Value::Null; len],
        DataType::Boolean => {
            let a = array.as_boolean();
            (0..len).map(|r| if null(r) { Value::Null } else { Value::Bool(a.value(r)) }).collect()
        }
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 | DataType::UInt8
        | DataType::UInt16 | DataType::UInt32 => {
            let cast = cast(array, &DataType::Int64)?;
            let a = cast.as_primitive::<Int64Type>();
            (0..len).map(|r| if null(r) { Value::Null } else { Value::Int(a.value(r)) }).collect()
        }
        DataType::UInt64 => {
            let a = array.as_primitive::<UInt64Type>();
            (0..len)
                .map(|r| match null(r) {
                    true => Value::Null,
                    false => match i64::try_from(a.value(r)) {
                        Ok(v) => Value::Int(v),
                        Err(_) => Value::Text(a.value(r).to_string()),
                    },
                })
                .collect()
        }
        DataType::Float16 | DataType::Float32 | DataType::Float64 => {
            let cast = cast(array, &DataType::Float64)?;
            let a = cast.as_primitive::<Float64Type>();
            (0..len).map(|r| if null(r) { Value::Null } else { Value::Float(a.value(r)) }).collect()
        }
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView | DataType::FixedSizeBinary(_) => {
            let cast = cast(array, &DataType::LargeBinary)?;
            let a = cast.as_binary::<i64>();
            (0..len)
                .map(|r| if null(r) { Value::Null } else { Value::Blob(a.value(r).to_vec()) })
                .collect()
        }
        _ => (0..len)
            .map(|r| {
                if null(r) {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Text(array_value_to_string(array, r)?))
                }
            })
            .collect::<Result<_, duckdb::arrow::error::ArrowError>>()?,
    })
}

/// `main` is DuckDB's default schema; like `public` in Postgres, leave it out.
/// `CREATE SEQUENCE` for `name`, naming only what differs from DuckDB's
/// defaults: counting up from 1 (down from -1) with no bound but `i64`'s.
fn sequence_ddl(name: &str, start: Option<i64>, min: Option<i64>, max: Option<i64>, increment: i64, cycle: bool) -> String {
    let (default_min, default_max) = if increment > 0 { (1, i64::MAX) } else { (i64::MIN, -1) };
    let min = min.unwrap_or(default_min);
    let max = max.unwrap_or(default_max);
    let default_start = if increment > 0 { min } else { max };
    let mut ddl = format!("CREATE SEQUENCE {name}");
    if increment != 1 {
        ddl.push_str(&format!(" INCREMENT BY {increment}"));
    }
    if min != default_min {
        ddl.push_str(&format!(" MINVALUE {min}"));
    }
    if max != default_max {
        ddl.push_str(&format!(" MAXVALUE {max}"));
    }
    if let Some(start) = start.filter(|&start| start != default_start) {
        ddl.push_str(&format!(" START WITH {start}"));
    }
    if cycle {
        ddl.push_str(" CYCLE");
    }
    ddl.push(';');
    ddl
}

fn schema_of(schema: String) -> Option<String> {
    (schema != "main").then_some(schema)
}

fn schema_name(table: &TableInfo) -> String {
    table.schema.clone().unwrap_or_else(|| "main".into())
}

/// `['a', 'b']` → `a`, `b`: DuckDB lists come back as their text form.
fn list(text: Option<&String>) -> Vec<String> {
    text.map(|t| t.trim_matches(['[', ']']))
        .filter(|t| !t.is_empty())
        .map(|t| t.split(", ").map(|s| s.trim_matches(['\'', '"']).to_string()).collect())
        .unwrap_or_default()
}

impl Database for DuckDb {
    fn dialect(&self) -> Dialect {
        Dialect::DuckDb
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let rows = self.strings(
            "SELECT table_schema, table_name, table_type FROM information_schema.tables \
             WHERE table_catalog = current_database() \
             ORDER BY table_schema <> 'main', table_schema, table_type = 'VIEW', table_name",
        )?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let mut row = row.into_iter().map(Option::unwrap_or_default);
                let (schema, name, kind) = (row.next().unwrap(), row.next().unwrap(), row.next().unwrap());
                TableInfo {
                    schema: schema_of(schema),
                    name,
                    kind: if kind == "VIEW" { TableKind::View } else { TableKind::Table },
                }
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let schema = Dialect::DuckDb.quote_str(&schema_name(table));
        let name = Dialect::DuckDb.quote_str(&table.name);
        let pk: Vec<String> = self
            .strings(&format!(
                "SELECT unnest(constraint_column_names) FROM duckdb_constraints() \
                 WHERE schema_name = {schema} AND table_name = {name} AND constraint_type = 'PRIMARY KEY'"
            ))?
            .into_iter()
            .filter_map(|row| row.into_iter().next().flatten())
            .collect();
        let rows = self.strings(&format!(
            "SELECT column_name, data_type, is_nullable, column_default, column_comment FROM information_schema.columns \
             WHERE table_schema = {schema} AND table_name = {name} ORDER BY ordinal_position"
        ))?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let name = row[0].clone().unwrap_or_default();
                ColumnInfo {
                    primary_key: pk.contains(&name),
                    name,
                    data_type: row[1].clone().unwrap_or_default(),
                    nullable: row[2].as_deref() == Some("YES"),
                    default: row[3].clone(),
                    comment: tm_core::comment(row[4].clone()),
                    ..Default::default()
                }
            })
            .collect())
    }

    fn checks(&self, table: &TableInfo) -> Result<Vec<CheckInfo>> {
        let schema = Dialect::DuckDb.quote_str(&schema_name(table));
        let name = Dialect::DuckDb.quote_str(&table.name);
        Ok(self
            .strings(&format!(
                "SELECT constraint_name, constraint_text, constraint_column_names FROM duckdb_constraints() \
                 WHERE schema_name = {schema} AND table_name = {name} AND constraint_type = 'CHECK' \
                 ORDER BY constraint_index"
            ))?
            .into_iter()
            .map(|row| {
                let columns = list(row[2].as_ref());
                CheckInfo {
                    name: row[0].clone().unwrap_or_default(),
                    expression: tm_core::check_condition(row[1].as_deref().unwrap_or_default()),
                    column: (columns.len() == 1).then(|| columns[0].clone()),
                }
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let schema = Dialect::DuckDb.quote_str(&schema_name(table));
        let name = Dialect::DuckDb.quote_str(&table.name);
        // Primary keys and UNIQUE constraints are constraints, not indexes.
        let mut indexes: Vec<IndexInfo> = self
            .strings(&format!(
                "SELECT constraint_type, constraint_name, constraint_column_names FROM duckdb_constraints() \
                 WHERE schema_name = {schema} AND table_name = {name} \
                   AND constraint_type IN ('PRIMARY KEY', 'UNIQUE') \
                 ORDER BY constraint_type = 'UNIQUE', constraint_index"
            ))?
            .into_iter()
            .map(|row| IndexInfo {
                primary: row[0].as_deref() == Some("PRIMARY KEY"),
                name: row[1].clone().unwrap_or_default(),
                columns: list(row[2].as_ref()),
                unique: true,
                ..Default::default()
            })
            .collect();
        indexes.extend(
            self.strings(&format!(
                "SELECT index_name, is_unique, expressions FROM duckdb_indexes() \
                 WHERE schema_name = {schema} AND table_name = {name} ORDER BY index_name"
            ))?
            .into_iter()
            .map(|row| IndexInfo {
                name: row[0].clone().unwrap_or_default(),
                unique: row[1].as_deref() == Some("true"),
                primary: false,
                columns: list(row[2].as_ref()),
                ..Default::default()
            }),
        );
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let schema = Dialect::DuckDb.quote_str(&schema_name(table));
        let name = Dialect::DuckDb.quote_str(&table.name);
        let rows = self.strings(&format!(
            "SELECT constraint_name, constraint_column_names, referenced_table, referenced_column_names \
             FROM duckdb_constraints() \
             WHERE schema_name = {schema} AND table_name = {name} AND constraint_type = 'FOREIGN KEY' \
             ORDER BY constraint_index"
        ))?;
        Ok(rows
            .into_iter()
            .map(|row| ForeignKey {
                name: row[0].clone().unwrap_or_default(),
                columns: list(row[1].as_ref()),
                ref_table: TableInfo {
                    schema: table.schema.clone(),
                    ..TableInfo::new(row[2].clone().unwrap_or_default())
                },
                ref_columns: list(row[3].as_ref()),
                on_update: None,
                on_delete: None,
                ..Default::default()
            })
            .collect())
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let schema = Dialect::DuckDb.quote_str(&schema_name(table));
        let name = Dialect::DuckDb.quote_str(&table.name);
        let rows = self.strings(&format!(
            "SELECT sql FROM duckdb_tables() WHERE schema_name = {schema} AND table_name = {name} \
             UNION ALL \
             SELECT sql FROM duckdb_views() WHERE schema_name = {schema} AND view_name = {name}"
        ))?;
        Ok(rows.into_iter().next().and_then(|row| row.into_iter().next().flatten()))
    }

    /// DuckDB counts fast, so the count is exact.
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let comment = self
            .strings(&format!(
                "SELECT comment FROM duckdb_tables() WHERE schema_name = {} AND table_name = {}",
                Dialect::DuckDb.quote_str(&schema_name(table)),
                Dialect::DuckDb.quote_str(&table.name)
            ))
            .ok()
            .and_then(|rows| rows.into_iter().next())
            .and_then(|row| row.into_iter().next().flatten());
        Ok(TableStats {
            rows: Some(self.count(table, None)?),
            comment,
            ..Default::default()
        })
    }

    /// Macros (DuckDB's user functions) and sequences.
    fn schemas(&self) -> Result<Vec<String>> {
        // `main` counts as internal, so the system schemas go by name.
        Ok(self
            .strings(
                "SELECT schema_name FROM duckdb_schemas() \
                 WHERE database_name = current_database() \
                   AND schema_name NOT IN ('information_schema', 'pg_catalog') \
                 ORDER BY schema_name = 'main' DESC, schema_name",
            )?
            .into_iter()
            .filter_map(|row| row.into_iter().next().flatten())
            .collect())
    }

    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        let mut objects: Vec<ObjectInfo> = self
            .strings(
                "SELECT DISTINCT schema_name, function_name, array_to_string(parameters, ', ') \
                 FROM duckdb_functions() WHERE NOT internal AND function_type IN ('macro', 'table_macro') \
                 ORDER BY 1, 2",
            )?
            .into_iter()
            .map(|row| {
                let mut row = row.into_iter().map(Option::unwrap_or_default);
                let (schema, name, args) = (row.next().unwrap(), row.next().unwrap(), row.next().unwrap());
                ObjectInfo {
                    id: format!("{schema}.{name}"),
                    schema: schema_of(schema),
                    name,
                    kind: ObjectKind::Function,
                    signature: format!("({args})"),
                }
            })
            .collect();
        objects.extend(
            self.strings("SELECT schema_name, sequence_name FROM duckdb_sequences() WHERE NOT temporary ORDER BY 1, 2")?
                .into_iter()
                .map(|row| {
                    let mut row = row.into_iter().map(Option::unwrap_or_default);
                    let (schema, name) = (row.next().unwrap(), row.next().unwrap());
                    ObjectInfo {
                        id: format!("{schema}.{name}"),
                        schema: schema_of(schema),
                        name,
                        kind: ObjectKind::Sequence,
                        signature: String::new(),
                    }
                }),
        );
        Ok(objects)
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let schema = Dialect::DuckDb.quote_str(object.schema.as_deref().unwrap_or("main"));
        let name = Dialect::DuckDb.quote_str(&object.name);
        // Outside `main` the name carries its schema, so the statement
        // recreates the object where it was.
        let qualified = match &object.schema {
            Some(schema) => format!("{}.{}", Dialect::DuckDb.quote_ident(schema), Dialect::DuckDb.quote_ident(&object.name)),
            None => Dialect::DuckDb.quote_ident(&object.name),
        };
        if object.kind == ObjectKind::Sequence {
            // `duckdb_sequences().sql` names it without its schema.
            let rows = self.strings(&format!(
                "SELECT start_value, min_value, max_value, increment_by, cycle FROM duckdb_sequences() \
                 WHERE schema_name = {schema} AND sequence_name = {name}"
            ))?;
            return Ok(rows.into_iter().next().map(|row| {
                let number = |ix: usize| row.get(ix).cloned().flatten().and_then(|v| v.parse::<i64>().ok());
                let cycle = row.get(4).cloned().flatten().is_some_and(|v| v == "true");
                sequence_ddl(&qualified, number(0), number(1), number(2), number(3).unwrap_or(1), cycle)
            }));
        }
        let rows = self.strings(&format!(
            "SELECT function_type, array_to_string(parameters, ', '), macro_definition FROM duckdb_functions() \
             WHERE schema_name = {schema} AND function_name = {name} AND NOT internal"
        ))?;
        Ok(rows.into_iter().next().map(|row| {
            let mut row = row.into_iter().map(Option::unwrap_or_default);
            let (kind, args, body) = (row.next().unwrap(), row.next().unwrap(), row.next().unwrap());
            let table = if kind == "table_macro" { "TABLE " } else { "" };
            format!("CREATE MACRO {qualified}({args}) AS {table}{body};")
        }))
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        Ok(self.execute_limited(sql, usize::MAX)?.0)
    }

    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let conn = self.conn.lock().unwrap();
        let started = Instant::now();
        let (mut last, mut more) = (QueryResult::default(), false);
        let mut affected = 0;
        for range in tm_sql::split(sql, Dialect::DuckDb) {
            let (result, cut) = run(&conn, &sql[range], limit)?;
            affected += result.affected.unwrap_or(0);
            if result.has_rows() || !last.has_rows() {
                (last, more) = (result, cut);
            }
        }
        if !last.has_rows() {
            last.affected = Some(affected);
        }
        last.elapsed = started.elapsed();
        Ok((last, more))
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut affected = 0;
        for statement in statements {
            affected += tx
                .execute(statement, [])
                .with_context(|| format!("running {statement}"))? as u64;
        }
        tx.commit()?;
        Ok(affected)
    }

    fn cancel(&self) -> Result<()> {
        self.interrupt.interrupt();
        Ok(())
    }
}

/// What DuckDB said, where `err` is its refusal: without the driver's
/// "Error code 1: …" after it.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    let duckdb::Error::DuckDBFailure(_, Some(message)) = err.downcast_ref::<duckdb::Error>()? else {
        return None;
    };
    Some(tm_core::ServerError::new(message.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> DuckDb {
        let db = DuckDb::open("").unwrap();
        db.execute(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL DEFAULT 'x');
             CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id),
               tags VARCHAR[], data BLOB, seen TIMESTAMP, price DECIMAL(8,2), big UBIGINT, ok BOOLEAN);
             CREATE INDEX child_parent ON child (parent_id);
             CREATE VIEW v AS SELECT name FROM parent;
             INSERT INTO parent VALUES (1, 'a'), (2, 'b');
             INSERT INTO child VALUES (1, 1, ['x', 'y'], '\\x01\\xFF'::BLOB, TIMESTAMP '2026-01-02 03:04:05',
               12.5, 18446744073709551615, true);",
        )
        .unwrap();
        db
    }

    /// `COMMENT ON COLUMN`, as tm-schema writes it for DuckDB.
    fn tm_schema_comment(table: &TableInfo, column: &str, text: &str) -> String {
        let d = Dialect::DuckDb;
        format!("COMMENT ON COLUMN {}.{} IS {}", d.qualified(table), d.quote_ident(column), d.quote_str(text))
    }

    #[test]
    fn a_limited_run_keeps_the_first_rows_and_says_if_there_were_more() {
        let db = db();
        let sql = "SELECT * FROM range(5000)";
        let (result, more) = db.execute_limited(sql, 3000).unwrap();
        assert_eq!((result.rows.len(), more), (3000, true));
        assert_eq!(result.rows[2999], vec![Value::Int(2999)]);
        let (result, more) = db.execute_limited(sql, 5000).unwrap();
        assert_eq!((result.rows.len(), more), (5000, false));
        let (result, more) = db.execute_limited("UPDATE parent SET name = 'z'", 1).unwrap();
        assert_eq!((result.affected, more), (Some(2), false));
    }

    #[test]
    fn decodes_values() {
        let result = db().execute("SELECT * FROM child").unwrap();
        assert_eq!(result.columns.len(), 8);
        let row = &result.rows[0];
        assert_eq!(row[0], Value::Int(1));
        assert_eq!(row[2], Value::from("[x, y]"));
        assert_eq!(row[3], Value::Blob(vec![1, 255]));
        assert_eq!(row[4], Value::from("2026-01-02T03:04:05"));
        assert_eq!(row[5], Value::from("12.50"));
        assert_eq!(row[6], Value::from("18446744073709551615"));
        assert_eq!(row[7], Value::Bool(true));
    }

    #[test]
    fn counts_writes_and_pages() {
        let db = db();
        let result = db.execute("UPDATE parent SET name = 'z'").unwrap();
        assert_eq!(result.affected, Some(2));
        let page = db.page(&TableInfo::new("parent"), Some("id > 1"), Some(("id", true)), 10, 0).unwrap();
        assert_eq!(page.rows, vec![vec![Value::Int(2), Value::from("z")]]);
        assert_eq!(db.count(&TableInfo::new("parent"), None).unwrap(), 2);
        assert!(
            db.execute_in_transaction(&["DELETE FROM parent WHERE id = 2".into(), "INSERT INTO nope VALUES (1)".into()])
                .is_err()
        );
        assert_eq!(db.count(&TableInfo::new("parent"), None).unwrap(), 2);
    }

    #[test]
    fn lists_a_tables_checks() {
        let db = db();
        db.execute("CREATE TABLE priced (price INTEGER CHECK (price > 0), qty INTEGER, CHECK (qty < price * 10))")
            .unwrap();
        let checks = db.checks(&TableInfo::new("priced")).unwrap();
        let found: Vec<(&str, Option<&str>)> =
            checks.iter().map(|c| (c.expression.as_str(), c.column.as_deref())).collect();
        assert_eq!(found, vec![("price > 0", Some("price")), ("qty < (price * 10)", None)]);
    }

    #[test]
    fn describes_the_schema() {
        let db = db();
        let tables = db.tables().unwrap();
        assert_eq!(
            tables.iter().map(|t| (t.name.as_str(), t.kind)).collect::<Vec<_>>(),
            vec![("child", TableKind::Table), ("parent", TableKind::Table), ("v", TableKind::View)]
        );
        let child = TableInfo::new("child");
        let columns = db.columns(&child).unwrap();
        assert!(columns[0].primary_key && !columns[1].primary_key);
        assert_eq!(columns[2].data_type, "VARCHAR[]");
        assert_eq!(columns[2].comment, None);
        // Comments as the Structure view sets them.
        let parent = TableInfo::new("parent");
        let edit = tm_schema_comment(&parent, "name", "Shown on invoices");
        db.execute(&edit).unwrap();
        assert_eq!(db.columns(&parent).unwrap()[1].comment.as_deref(), Some("Shown on invoices"));
        let indexes = db.indexes(&child).unwrap();
        assert!(indexes[0].primary && indexes[0].columns == ["id"]);
        assert!(indexes.iter().any(|i| i.name == "child_parent"));
        let keys = db.foreign_keys(&child).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!((keys[0].columns.clone(), keys[0].ref_table.name.as_str()), (vec!["parent_id".to_string()], "parent"));
        assert_eq!(keys[0].ref_columns, vec!["id"]);
        assert!(db.ddl(&child).unwrap().unwrap().starts_with("CREATE TABLE child"));
        assert!(db.ddl(&TableInfo::new("v")).unwrap().unwrap().starts_with("CREATE VIEW v"));
    }

    #[test]
    fn lists_macros_sequences_and_sizes() {
        let db = db();
        db.execute("CREATE MACRO add_one(x) AS x + 1; CREATE SEQUENCE ids START 5").unwrap();
        let objects = db.objects().unwrap();
        let add = objects.iter().find(|o| o.name == "add_one").unwrap();
        assert_eq!(add.signature, "(x)");
        assert!(db.object_definition(add).unwrap().unwrap().contains("(x + 1)"));
        let ids = objects.iter().find(|o| o.kind == ObjectKind::Sequence).unwrap();
        assert_eq!(db.object_definition(ids).unwrap().unwrap(), "CREATE SEQUENCE \"ids\" START WITH 5;");
        assert_eq!(db.schemas().unwrap(), ["main"]);
        // Outside `main`, names carry their schema.
        db.execute("CREATE SCHEMA billing; CREATE MACRO billing.net(a, b) AS a - b; CREATE SEQUENCE billing.n INCREMENT BY 2 MAXVALUE 100 CYCLE")
            .unwrap();
        // Listed whether they hold anything or not; `main` first.
        db.execute("CREATE SCHEMA archive").unwrap();
        assert_eq!(db.schemas().unwrap(), ["main", "archive", "billing"]);
        let objects = db.objects().unwrap();
        let net = objects.iter().find(|o| o.name == "net").unwrap();
        assert_eq!(db.object_definition(net).unwrap().unwrap(), "CREATE MACRO \"billing\".\"net\"(a, b) AS (a - b);");
        let n = objects.iter().find(|o| o.name == "n").unwrap();
        let ddl = db.object_definition(n).unwrap().unwrap();
        assert_eq!(ddl, "CREATE SEQUENCE \"billing\".\"n\" INCREMENT BY 2 MAXVALUE 100 CYCLE;");
        // The statement recreates the sequence as it was.
        db.execute("DROP SEQUENCE billing.n").unwrap();
        db.execute(&ddl).unwrap();
        assert_eq!(db.object_definition(n).unwrap().unwrap(), ddl);
        assert_eq!(db.stats(&TableInfo::new("parent")).unwrap().rows, Some(2));
        assert!(!db.explain("SELECT * FROM parent").unwrap().rows.is_empty());
    }
}
