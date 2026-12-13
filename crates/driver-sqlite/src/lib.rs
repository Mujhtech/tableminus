//! SQLite driver, with SQLite compiled in (no system library needed).

use std::{sync::Mutex, time::Instant};

use anyhow::{Context as _, Result};
use rusqlite::{Connection, types::ValueRef};
use tm_core::{
    CheckInfo, ColumnInfo, Database, Dialect, ForeignKey, IndexInfo, IndexKey, QueryResult, TableColumns, TableInfo, TableKind,
    TableStats, TriggerInfo, Value,
};

pub struct Sqlite {
    conn: Mutex<Connection>,
    interrupt: rusqlite::InterruptHandle,
}

impl Sqlite {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {path}"))?;
        Ok(Self::from_connection(conn))
    }

    pub fn in_memory() -> Result<Self> {
        Ok(Self::from_connection(Connection::open_in_memory()?))
    }

    fn from_connection(conn: Connection) -> Self {
        Self {
            interrupt: conn.get_interrupt_handle(),
            conn: Mutex::new(conn),
        }
    }
}

fn decode(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(v) => Value::Int(v),
        ValueRef::Real(v) => Value::Float(v),
        ValueRef::Text(v) => Value::Text(String::from_utf8_lossy(v).into_owned()),
        ValueRef::Blob(v) => Value::Blob(v.to_vec()),
    }
}

/// Run one statement on an open connection.
/// Runs one statement, keeping at most `limit` rows: the result, and whether
/// it had more. The rest are never read. (A write's RETURNING rows are made
/// as it runs, at the first step, so stopping early leaves no change undone.)
fn run(conn: &Connection, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
    let started = Instant::now();
    let mut stmt = conn.prepare(sql)?;
    let columns: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
    if columns.is_empty() {
        let affected = stmt.execute([])?;
        let result = QueryResult {
            affected: Some(affected as u64),
            elapsed: started.elapsed(),
            ..Default::default()
        };
        return Ok((result, false));
    }
    let mut rows = Vec::new();
    let mut more = false;
    let mut cursor = stmt.query([])?;
    while let Some(row) = cursor.next()? {
        if rows.len() == limit {
            more = true;
            break;
        }
        rows.push(
            (0..columns.len())
                .map(|ix| row.get_ref(ix).map(decode))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    let result = QueryResult {
        columns,
        rows,
        affected: None,
        elapsed: started.elapsed(),
    };
    Ok((result, more))
}

impl Database for Sqlite {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name, type FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY type, name",
        )?;
        let tables = stmt
            .query_map([], |row| {
                let kind: String = row.get(1)?;
                Ok(TableInfo {
                    schema: None,
                    name: row.get(0)?,
                    kind: if kind == "view" {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(tables)
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?1)",
        )?;
        let columns = stmt
            .query_map([&table.name], |row| {
                Ok(ColumnInfo {
                    name: row.get(0)?,
                    data_type: row.get(1)?,
                    nullable: row.get::<_, i64>(2)? == 0,
                    default: row.get(3)?,
                    primary_key: row.get::<_, i64>(4)? > 0,
                    comment: None,
                    ..Default::default()
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(columns)
    }

    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT m.name, p.name, p.type FROM sqlite_master m JOIN pragma_table_info(m.name) p \
             WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite_%' \
             ORDER BY m.name, p.cid",
        )?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(tm_core::group_columns(rows.into_iter().map(|(table, name, data_type)| (None, table, name, data_type)))))
    }

    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        let conn = self.conn.lock().unwrap();
        let rows: Vec<(String, i64, String, String, Option<String>)> = conn
            .prepare(
                "SELECT m.name, p.id, p.\"table\", p.\"from\", p.\"to\" \
                 FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) p \
                 WHERE m.type = 'table' ORDER BY m.name, p.id, p.seq",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
            .collect::<Result<_, _>>()?;
        let mut keys: Vec<(TableInfo, i64, ForeignKey)> = Vec::new();
        for (table, id, ref_table, from, to) in rows {
            if !keys.last().is_some_and(|(last, last_id, _)| last.name == table && *last_id == id) {
                let key = ForeignKey {
                    name: format!("fk_{table}_{id}"),
                    columns: vec![],
                    ref_table: TableInfo::new(ref_table.clone()),
                    ref_columns: vec![],
                    on_update: None,
                    on_delete: None,
                    ..Default::default()
                };
                keys.push((TableInfo::new(table), id, key));
            }
            let key = &mut keys.last_mut().unwrap().2;
            key.columns.push(from);
            // No target column means the parent's primary key.
            let to = match to {
                Some(to) => to,
                None => conn
                    .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk = ?2")?
                    .query_row(rusqlite::params![ref_table, key.columns.len() as i64], |row| row.get(0))
                    .unwrap_or_default(),
            };
            key.ref_columns.push(to);
        }
        Ok(Some(keys.into_iter().map(|(table, _, key)| (table, key)).collect()))
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let conn = self.conn.lock().unwrap();
        let list: Vec<(String, bool, String, Option<String>)> = conn
            .prepare(
                "SELECT l.name, l.\"unique\", l.origin, m.sql FROM pragma_index_list(?1) l \
                 LEFT JOIN sqlite_master m ON m.type = 'index' AND m.name = l.name ORDER BY l.seq DESC",
            )?
            .query_map([&table.name], |row| {
                Ok((row.get(0)?, row.get::<_, i64>(1)? != 0, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut indexes = Vec::new();
        for (name, unique, origin, sql) in list {
            // The keys as written, for the expressions SQLite doesn't name.
            let (written, predicate) = sql.as_deref().and_then(index_parts).unwrap_or_default();
            let mut columns = Vec::new();
            let mut keys = Vec::new();
            let parts: Vec<(Option<String>, bool, Option<String>)> = conn
                .prepare("SELECT name, \"desc\", coll FROM pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno")?
                .query_map([&name], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0, row.get(2)?)))?
                .collect::<Result<_, _>>()?;
            for (ix, (column, descending, collation)) in parts.into_iter().enumerate() {
                let expression = column.is_none();
                columns.push(column.unwrap_or_else(|| {
                    written.get(ix).map(|key| key_expression(key).to_string()).unwrap_or_else(|| "<expression>".into())
                }));
                keys.push(IndexKey {
                    expression,
                    descending,
                    collation: collation.filter(|c| !c.eq_ignore_ascii_case("BINARY")),
                    ..IndexKey::default()
                });
            }
            while keys.last().is_some_and(|key| *key == IndexKey::default()) {
                keys.pop();
            }
            indexes.push(IndexInfo {
                name,
                columns,
                unique,
                primary: origin == "pk",
                keys,
                predicate,
                constraint: origin == "u",
                ..IndexInfo::default()
            });
        }
        // An INTEGER PRIMARY KEY is the rowid and has no index of its own.
        if !indexes.iter().any(|i| i.primary) {
            let pk: Vec<String> = conn
                .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")?
                .query_map([&table.name], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            if !pk.is_empty() {
                indexes.insert(
                    0,
                    IndexInfo {
                        name: "PRIMARY KEY".into(),
                        columns: pk,
                        unique: true,
                        primary: true,
                        ..IndexInfo::default()
                    },
                );
            }
        }
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let conn = self.conn.lock().unwrap();
        let rows: Vec<(i64, String, String, Option<String>, String, String)> = conn
            .prepare(
                "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete \
                 FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
            )?
            .query_map([&table.name], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut keys: Vec<(i64, ForeignKey)> = Vec::new();
        for (id, ref_table, from, to, on_update, on_delete) in rows {
            if keys.last().map(|(last, _)| *last) != Some(id) {
                let action = |a: String| (a != "NO ACTION").then_some(a);
                keys.push((
                    id,
                    ForeignKey {
                        name: format!("fk_{}_{id}", table.name),
                        columns: vec![],
                        ref_table: TableInfo::new(ref_table.clone()),
                        ref_columns: vec![],
                        on_update: action(on_update),
                        on_delete: action(on_delete),
                        ..Default::default()
                    },
                ));
            }
            let key = &mut keys.last_mut().unwrap().1;
            key.columns.push(from);
            // No target column means the parent's primary key.
            let to = match to {
                Some(to) => to,
                None => conn
                    .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk = ?2")?
                    .query_row(rusqlite::params![ref_table, key.columns.len() as i64], |row| {
                        row.get(0)
                    })
                    .unwrap_or_default(),
            };
            key.ref_columns.push(to);
        }
        Ok(keys.into_iter().map(|(_, key)| key).collect())
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let sql: Option<String> = conn
            .prepare("SELECT sql FROM sqlite_master WHERE name = ?1 AND type IN ('table', 'view')")?
            .query_row([&table.name], |row| row.get(0))
            .ok();
        let Some(sql) = sql else {
            return Ok(None);
        };
        // Explicit indexes follow the table (automatic ones have no SQL).
        let mut statement = conn.prepare(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY name",
        )?;
        let indexes = statement
            .query_map([&table.name], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut ddl = format!("{sql};");
        for index in indexes {
            ddl.push_str(&format!("\n{index};"));
        }
        Ok(Some(ddl))
    }

    /// SQLite keeps no list of them: they're read from the CREATE TABLE.
    fn checks(&self, table: &TableInfo) -> Result<Vec<CheckInfo>> {
        let conn = self.conn.lock().unwrap();
        let sql: Option<String> = conn
            .prepare("SELECT sql FROM sqlite_master WHERE name = ?1 AND type = 'table'")?
            .query_row([&table.name], |row| row.get(0))
            .ok();
        Ok(sql.map(|sql| tm_sql::table_checks(&sql)).unwrap_or_default())
    }

    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut statement =
            conn.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY name")?;
        let rows = statement.query_map([&table.name], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (name, sql) = row?;
            Ok(TriggerInfo {
                timing: tm_sql::trigger_timing(&sql),
                name,
                definition: Some(format!("{sql};")),
            })
        })
        .collect()
    }

    /// An exact count, and the bytes the table and its indexes use when
    /// SQLite was built with the `dbstat` table.
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let rows = self.count(table, None)?;
        let conn = self.conn.lock().unwrap();
        // The table's pages and its indexes', where SQLite was built with
        // the dbstat table.
        let sizes: Option<(Option<i64>, Option<i64>)> = conn
            .query_row(
                "SELECT SUM(CASE WHEN name = ?1 THEN pgsize END), SUM(CASE WHEN name = ?1 THEN 0 ELSE pgsize END) \
                 FROM dbstat WHERE name = ?1 \
                 OR name IN (SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = ?1)",
                [&table.name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        let (data, indexes) = match sizes {
            Some((data, indexes)) => (data.map(|n| n as u64), indexes.map(|n| n as u64)),
            None => (None, None),
        };
        Ok(TableStats {
            rows: Some(rows),
            size_bytes: data.map(|data| data + indexes.unwrap_or(0)),
            data_bytes: data,
            index_bytes: data.map(|_| indexes.unwrap_or(0)),
            ..Default::default()
        })
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        Ok(self.execute_limited(sql, usize::MAX)?.0)
    }

    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let conn = self.conn.lock().unwrap();
        let started = Instant::now();
        let statements = tm_sql::split(sql, Dialect::Sqlite);
        let (mut last, mut more) = (QueryResult::default(), false);
        let mut affected = 0;
        for range in statements {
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

/// What SQLite said, where `err` is its refusal: without the driver's
/// "Error code 1: SQL logic error" after it.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    let rusqlite::Error::SqliteFailure(code, Some(message)) = err.downcast_ref::<rusqlite::Error>()? else {
        return None;
    };
    Some(tm_core::ServerError {
        message: message.clone(),
        // Every mistake in a statement is 1 (SQLITE_ERROR); the others say
        // more, as 2067 (SQLITE_CONSTRAINT_UNIQUE).
        code: (code.extended_code != 1).then(|| code.extended_code.to_string()),
        ..Default::default()
    })
}

/// The keys and condition of a `CREATE INDEX`: each key as written (its
/// collation and order still on it), and what follows `WHERE`.
fn index_parts(sql: &str) -> Option<(Vec<String>, Option<String>)> {
    // The key list is the first parenthesis outside quotes: a name can't
    // hold one unquoted.
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    let (mut open, mut close) = (None, None);
    let mut commas = Vec::new();
    for (at, c) in sql.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
                continue;
            }
            None if matches!(c, '\'' | '"' | '`') => quote = Some(c),
            None if c == '[' => quote = Some(']'),
            None => {}
        }
        match c {
            '(' => {
                if depth == 0 && open.is_none() {
                    open = Some(at);
                }
                depth += 1;
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && close.is_none() {
                    close = Some(at);
                    break;
                }
            }
            ',' if depth == 1 => commas.push(at),
            _ => {}
        }
    }
    let (open, close) = (open?, close?);
    let mut keys = Vec::new();
    let mut start = open + 1;
    for comma in commas.into_iter().chain([close]) {
        keys.push(sql[start..comma].trim().to_string());
        start = comma + 1;
    }
    let rest = sql[close + 1..].trim().trim_end_matches(';').trim();
    let predicate = rest
        .get(..5)
        .filter(|word| word.eq_ignore_ascii_case("WHERE"))
        .map(|_| rest[5..].trim().to_string())
        .filter(|p| !p.is_empty());
    Some((keys, predicate))
}

/// A key as written, without its order and collation, nor the parentheses
/// around the whole of it: `lower(name) COLLATE NOCASE DESC` gives
/// `lower(name)`.
fn key_expression(key: &str) -> &str {
    let mut text = key.trim();
    for word in ["ASC", "DESC"] {
        if text.len() > word.len()
            && text[text.len() - word.len()..].eq_ignore_ascii_case(word)
            && text[..text.len() - word.len()].ends_with(char::is_whitespace)
        {
            text = text[..text.len() - word.len()].trim_end();
        }
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() > 2 && words[words.len() - 2].eq_ignore_ascii_case("COLLATE") {
        let cut = text.len() - words[words.len() - 1].len();
        text = text[..cut].trim_end();
        text = text[..text.len() - "COLLATE".len()].trim_end();
    }
    match text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        Some(inner) if balanced(inner) => inner,
        _ => text,
    }
}

/// Whether every parenthesis in `text` closes, none before it opens.
fn balanced(text: &str) -> bool {
    let mut depth = 0i32;
    for c in text.chars() {
        depth += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        if depth < 0 {
            return false;
        }
    }
    depth == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tables_columns_in_one_request() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE b (id INTEGER, label TEXT); CREATE TABLE a (x REAL); CREATE VIEW v AS SELECT label FROM b",
        )
        .unwrap();
        let interrupt = conn.get_interrupt_handle();
        let db = Sqlite { conn: Mutex::new(conn), interrupt };
        let lists = db.all_columns().unwrap().unwrap();
        let tables: Vec<(&str, &[(String, String)])> =
            lists.iter().map(|list| (list.table.as_str(), list.columns.as_slice())).collect();
        let col = |name: &str, data_type: &str| (name.to_string(), data_type.to_string());
        assert_eq!(
            tables,
            [
                ("a", &[col("x", "REAL")][..]),
                ("b", &[col("id", "INTEGER"), col("label", "TEXT")][..]),
                ("v", &[col("label", "TEXT")][..]),
            ]
        );
    }

    #[test]
    fn every_tables_foreign_keys_in_one_request() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE customers (id INTEGER PRIMARY KEY); \
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers); \
             CREATE TABLE lines (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES pairs (x, y))",
        )
        .unwrap();
        let interrupt = conn.get_interrupt_handle();
        let db = Sqlite { conn: Mutex::new(conn), interrupt };
        let keys = db.all_foreign_keys().unwrap().unwrap();
        fn names(list: &[String]) -> Vec<&str> {
            list.iter().map(String::as_str).collect()
        }
        let read: Vec<(&str, Vec<&str>, &str, Vec<&str>)> = keys
            .iter()
            .map(|(table, key)| {
                (table.name.as_str(), names(&key.columns), key.ref_table.name.as_str(), names(&key.ref_columns))
            })
            .collect();
        assert_eq!(
            read,
            [
                ("lines", vec!["a", "b"], "pairs", vec!["x", "y"]),
                // No target column: the parent's primary key.
                ("orders", vec!["customer_id"], "customers", vec!["id"]),
            ]
        );
    }

    /// Each page's rows' first values, reading `table` in pages of `size`.
    fn pages(db: &Sqlite, table: &str, filter: Option<&str>, order: Option<(&str, bool)>, size: usize) -> Vec<Vec<Value>> {
        let mut pages = Vec::new();
        tm_core::read_pages(db, &TableInfo::new(table), filter, order, size, &mut |page| {
            pages.push(page.rows.into_iter().map(|row| row[0].clone()).collect());
            Ok(true)
        })
        .unwrap();
        pages
    }

    #[test]
    fn checks_come_from_the_create_table() {
        let db = Sqlite::in_memory().unwrap();
        db.execute("CREATE TABLE t (n INTEGER CONSTRAINT positive CHECK (n > 0), m INTEGER, CHECK (m <> n))").unwrap();
        let checks = db.checks(&TableInfo::new("t")).unwrap();
        let found: Vec<(&str, &str, Option<&str>)> =
            checks.iter().map(|c| (c.name.as_str(), c.expression.as_str(), c.column.as_deref())).collect();
        assert_eq!(found, vec![("positive", "n > 0", Some("n")), ("", "m <> n", None)]);
        assert!(db.checks(&TableInfo::new("missing")).unwrap().is_empty());
    }

    #[test]
    fn reads_a_whole_table_page_by_page() {
        let db = Sqlite::in_memory().unwrap();
        db.execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER); \
             INSERT INTO t WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 2500) \
             SELECT i, i % 7 FROM s; \
             CREATE TABLE u (k TEXT PRIMARY KEY); \
             INSERT INTO u VALUES (NULL), ('c'), ('a'), (NULL), ('e'), ('b'), ('d')",
        )
        .unwrap();
        let ids = |pages: &[Vec<Value>]| pages.concat().iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let numbers = |range: Vec<i64>| range.iter().map(i64::to_string).collect::<Vec<_>>();

        // By the key, after the last one read.
        let read = pages(&db, "t", None, None, 1000);
        assert_eq!(read.iter().map(Vec::len).collect::<Vec<_>>(), [1000, 1000, 500]);
        assert_eq!(ids(&read), numbers((1..=2500).collect()));
        // Filtered, backwards.
        let read = pages(&db, "t", Some("n = 3"), Some(("id", false)), 100);
        assert_eq!(ids(&read), numbers((1..=2500).rev().filter(|i| i % 7 == 3).collect()));
        // By another column: by OFFSET, every row once.
        let mut read = ids(&pages(&db, "t", None, Some(("n", true)), 1000));
        read.sort_by_key(|id| id.parse::<i64>().unwrap());
        assert_eq!(read, numbers((1..=2500).collect()));
        // NULL keys first, where no key can follow them: by OFFSET until one does.
        let read = pages(&db, "u", None, None, 2);
        assert_eq!(ids(&read), ["NULL", "NULL", "a", "b", "c", "d", "e"]);
        // An empty table still reads one page, for its columns.
        db.execute("DELETE FROM u").unwrap();
        assert_eq!(pages(&db, "u", None, None, 2), [Vec::<Value>::new()]);
    }

    #[test]
    fn sqlites_refusals_read_as_it_said_them() {
        let conn = Connection::open_in_memory().unwrap();
        let err = anyhow::Error::new(conn.prepare("SELECT * FROM nope").unwrap_err());
        let said = err.chain().find_map(server_error).expect("SQLite's error");
        assert_eq!((said.message.as_str(), said.code), ("no such table: nope", None));

        conn.execute_batch("CREATE TABLE t (k TEXT UNIQUE); INSERT INTO t VALUES ('a')").unwrap();
        let err = anyhow::Error::new(conn.execute("INSERT INTO t VALUES ('a')", []).unwrap_err());
        let said = err.chain().find_map(server_error).expect("SQLite's error");
        assert_eq!((said.message.as_str(), said.code.as_deref()), ("UNIQUE constraint failed: t.k", Some("2067")));
    }

    fn db() -> Sqlite {
        let db = Sqlite::in_memory().unwrap();
        db.execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'x', data BLOB, score REAL);
             INSERT INTO t (name, data, score) VALUES ('a', X'0102', 1.5), ('b', NULL, NULL);
             CREATE VIEW v AS SELECT name FROM t;",
        )
        .unwrap();
        db
    }

    #[test]
    fn a_limited_run_keeps_the_first_rows_and_says_if_there_were_more() {
        let db = db();
        let (result, more) = db.execute_limited("SELECT name FROM t ORDER BY id", 1).unwrap();
        assert_eq!((result.rows, more), (vec![vec![Value::from("a")]], true));
        let (result, more) = db.execute_limited("SELECT name FROM t", 2).unwrap();
        assert_eq!((result.rows.len(), more), (2, false));
        // Every row of a write is changed, however few come back.
        let (result, more) = db.execute_limited("UPDATE t SET name = 'z' RETURNING id", 1).unwrap();
        assert_eq!((result.rows.len(), more), (1, true));
        assert_eq!(db.count(&TableInfo::new("t"), Some("name = 'z'")).unwrap(), 2);
        let (result, more) = db.execute_limited("DELETE FROM t WHERE id = 1", 1).unwrap();
        assert_eq!((result.affected, more), (Some(1), false));
    }

    #[test]
    fn lists_tables_and_views() {
        let tables = db().tables().unwrap();
        assert_eq!(
            tables.iter().map(|t| (t.name.as_str(), t.kind)).collect::<Vec<_>>(),
            vec![("t", TableKind::Table), ("v", TableKind::View)]
        );
    }

    #[test]
    fn describes_columns() {
        let columns = db().columns(&TableInfo::new("t")).unwrap();
        assert_eq!(columns.len(), 4);
        assert!(columns[0].primary_key);
        assert!(!columns[1].nullable);
        assert_eq!(columns[1].default.as_deref(), Some("'x'"));
        assert_eq!(columns[2].data_type, "BLOB");
    }

    #[test]
    fn decodes_values_and_pages() {
        let db = db();
        let page = db
            .page(&TableInfo::new("t"), None, Some(("id", false)), 10, 0)
            .unwrap();
        assert_eq!(page.columns, vec!["id", "name", "data", "score"]);
        assert_eq!(
            page.rows[1],
            vec![
                Value::Int(1),
                Value::from("a"),
                Value::Blob(vec![1, 2]),
                Value::Float(1.5)
            ]
        );
        assert_eq!(db.count(&TableInfo::new("t"), Some("score IS NULL")).unwrap(), 1);
    }

    #[test]
    fn multiple_statements_keep_the_last_result_set() {
        let db = db();
        let result = db.execute("SELECT 1 AS a; UPDATE t SET score = 2").unwrap();
        assert_eq!(result.columns, vec!["a"]);
        let result = db.execute("UPDATE t SET score = 3; DELETE FROM t WHERE id = 2").unwrap();
        assert_eq!(result.affected, Some(3));
    }

    #[test]
    fn transactions_roll_back_on_error() {
        let db = db();
        let err = db.execute_in_transaction(&[
            "UPDATE t SET name = 'changed'".into(),
            "INSERT INTO missing VALUES (1)".into(),
        ]);
        assert!(err.is_err());
        let names = db.execute("SELECT name FROM t ORDER BY id").unwrap();
        assert_eq!(names.rows[0][0], Value::from("a"));

        let n = db
            .execute_in_transaction(&["UPDATE t SET name = 'z' WHERE id = 1".into()])
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn describes_indexes_foreign_keys_and_ddl() {
        let db = db();
        db.execute(
            "CREATE TABLE child (
                id INTEGER PRIMARY KEY,
                parent_id INTEGER REFERENCES t ON DELETE CASCADE,
                code TEXT UNIQUE
             );
             CREATE INDEX child_parent ON child (parent_id, code);",
        )
        .unwrap();
        let child = TableInfo::new("child");

        let indexes = db.indexes(&child).unwrap();
        assert_eq!(indexes[0].name, "PRIMARY KEY");
        assert_eq!(indexes[0].columns, vec!["id"]);
        let named = indexes.iter().find(|i| i.name == "child_parent").unwrap();
        assert_eq!(named.columns, vec!["parent_id", "code"]);
        assert!(!named.unique);
        assert!(indexes.iter().any(|i| i.unique && !i.primary && i.columns == ["code"]));

        let keys = db.foreign_keys(&child).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].columns, vec!["parent_id"]);
        assert_eq!(keys[0].ref_table.name, "t");
        // REFERENCES t with no column means t's primary key.
        assert_eq!(keys[0].ref_columns, vec!["id"]);
        assert_eq!(keys[0].on_delete.as_deref(), Some("CASCADE"));
        assert_eq!(keys[0].on_update, None);

        let ddl = db.ddl(&child).unwrap().unwrap();
        assert!(ddl.starts_with("CREATE TABLE child"), "{ddl}");
        assert!(db.ddl(&TableInfo::new("v")).unwrap().unwrap().starts_with("CREATE VIEW"));
    }

    #[test]
    fn lists_triggers_and_counts_rows() {
        let db = db();
        db.execute("CREATE TRIGGER t_touch AFTER UPDATE OF name ON t BEGIN SELECT 1; END").unwrap();
        let triggers = db.triggers(&TableInfo::new("t")).unwrap();
        assert_eq!(triggers[0].name, "t_touch");
        assert_eq!(triggers[0].timing, "AFTER UPDATE OF name");
        let stats = db.stats(&TableInfo::new("t")).unwrap();
        assert_eq!((stats.rows, stats.estimated), (Some(2), false));
        assert_eq!(db.explain("SELECT * FROM t").unwrap().columns.len(), 4);
    }

    #[test]
    fn indexes_say_their_order_collation_expressions_and_condition() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, email TEXT UNIQUE, gone INT); \
             CREATE INDEX by_name ON people (name COLLATE NOCASE DESC, id); \
             CREATE UNIQUE INDEX live_email ON people (lower(email), (id + 1) DESC) WHERE gone IS NULL;",
        )
        .unwrap();
        let interrupt = conn.get_interrupt_handle();
        let db = Sqlite { conn: Mutex::new(conn), interrupt };
        let indexes = db.indexes(&TableInfo::new("people")).unwrap();
        let find = |name: &str| indexes.iter().find(|i| i.name == name).unwrap().clone();
        let by_name = find("by_name");
        assert_eq!(by_name.columns, ["name", "id"]);
        assert_eq!(by_name.keys_text(), "name COLLATE NOCASE DESC, id");
        assert_eq!(by_name.predicate, None);
        let live = find("live_email");
        assert_eq!(live.columns, ["lower(email)", "id + 1"]);
        assert!(live.unique && live.key(0).expression && live.key(1).expression && live.key(1).descending);
        assert_eq!(live.predicate.as_deref(), Some("gone IS NULL"));
        let constraint = indexes.iter().find(|i| i.name.starts_with("sqlite_autoindex")).unwrap();
        assert!(constraint.constraint && constraint.unique && constraint.columns == ["email"]);
        assert!(indexes[0].primary && indexes[0].columns == ["id"]);
    }

    #[test]
    fn a_create_index_splits_into_keys_and_condition() {
        let (keys, predicate) =
            index_parts("CREATE INDEX \"a(b\" ON t (x, substr(y, 1, 2) DESC, \"c,d\") where x > 0;").unwrap();
        assert_eq!(keys, ["x", "substr(y, 1, 2) DESC", "\"c,d\""]);
        assert_eq!(predicate.as_deref(), Some("x > 0"));
        assert_eq!(key_expression("(a + b) COLLATE nocase asc"), "a + b");
        assert_eq!(key_expression("(a) + (b)"), "(a) + (b)");
    }
}
