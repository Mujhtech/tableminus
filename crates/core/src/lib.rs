//! Types shared by every TableMinus crate, and the [`Database`] trait that
//! each driver implements.
//!
//! Drivers are blocking. The application calls them from background threads,
//! so a slow query never stalls the window.

mod config;
mod dialect;
pub mod disposable;
mod logged;
mod param_style;
pub mod process;
mod safe_mode;
mod server_error;
mod swappable;
pub mod time;
mod value;

use std::time::Duration;

use anyhow::Result;

pub use config::{ConnectionConfig, Driver, Entry, Field, FieldSpec, SshConfig, Tag, split_uri_credentials};
pub use dialect::Dialect;
pub use logged::{Console, ConsoleEntry, Logged, redact_passwords};
pub use param_style::ParamStyle;
pub use safe_mode::{Ask, SafeMode};
pub use server_error::{ServerError, error_text, set_error_text};
pub use swappable::Swappable;
pub use value::{SortKey, Value};

/// The rows a statement returned, or how many rows it changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// Rows changed by a statement that returns no result set.
    pub affected: Option<u64>,
    pub elapsed: Duration,
}

impl QueryResult {
    /// True when the statement returned a result set (possibly empty).
    pub fn has_rows(&self) -> bool {
        !self.columns.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TableKind {
    #[default]
    Table,
    View,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TableInfo {
    /// Schema the table lives in, for databases that have schemas.
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
}

impl TableInfo {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema: None,
            name: name.into(),
            kind: TableKind::Table,
        }
    }

    /// The name shown to people: the schema is left out when it is the default.
    pub fn display_name(&self) -> String {
        match &self.schema {
            Some(schema) if schema != "public" && schema != "dbo" => format!("{schema}.{}", self.name),
            _ => self.name.clone(),
        }
    }
}

/// A table's columns by name and type, as autocomplete needs them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableColumns {
    pub schema: Option<String>,
    pub table: String,
    /// `(name, type)`, in table order.
    pub columns: Vec<(String, String)>,
}

/// One column of a table, as the Structure view and the editor need it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
    /// The column's comment (description), on engines that keep one.
    pub comment: Option<String>,
    /// The rest of its definition, as SQL written after the type: MySQL's
    /// `COLLATE` (where not the table's), `GENERATED ALWAYS AS (…) STORED`,
    /// `AUTO_INCREMENT`, `ON UPDATE CURRENT_TIMESTAMP`, `INVISIBLE`.
    pub extra: Option<String>,
}

/// `(schema, table, column, type)` rows, each table's in column order,
/// gathered into each table's columns.
pub fn group_columns(rows: impl IntoIterator<Item = (Option<String>, String, String, String)>) -> Vec<TableColumns> {
    let mut tables: Vec<TableColumns> = Vec::new();
    // Rows of two tables may come mixed: `Users` and `users` sort together
    // where names compare without case.
    let mut at: std::collections::HashMap<(Option<String>, String), usize> = std::collections::HashMap::new();
    for (schema, table, name, data_type) in rows {
        let ix = *at.entry((schema.clone(), table.clone())).or_insert_with(|| {
            tables.push(TableColumns { schema, table, columns: vec![] });
            tables.len() - 1
        });
        tables[ix].columns.push((name, data_type));
    }
    tables
}

/// Every row of `table` under `filter`, in `order`, `size` rows a page,
/// for `each`, which stops the read by returning false. The first page
/// comes even when empty, for its columns.
///
/// Where the table's primary key is one column and the order is by it (or
/// none is asked), the rows come in its order and each page starts after
/// the last key read, so the server goes straight there. `OFFSET` would
/// pass every row before it again, page after page: for a whole table,
/// work that grows with the square of its size. Other orders, keys of
/// several columns, and a key read as NULL (SQLite allows one) page by
/// `OFFSET`.
pub fn read_pages(
    db: &dyn Database,
    table: &TableInfo,
    filter: Option<&str>,
    order: Option<(&str, bool)>,
    size: usize,
    each: &mut dyn FnMut(QueryResult) -> Result<bool>,
) -> Result<()> {
    let dialect = db.dialect();
    // Redis, MongoDB and Cassandra page their own way, not in SQL.
    let key = match dialect {
        Dialect::Redis | Dialect::Mongo | Dialect::Cassandra => None,
        _ => {
            let columns = db.columns(table)?;
            let mut keys = columns.iter().filter(|c| c.primary_key);
            match (keys.next(), keys.next()) {
                (Some(key), None) => Some(key.name.clone()),
                _ => None,
            }
        }
    };
    let key = key.filter(|key| order.is_none_or(|(column, _)| column == key));
    let ascending = order.is_none_or(|(_, ascending)| ascending);
    let order = key.as_deref().map(|key| (key, ascending)).or(order);
    let (mut read, mut after) = (0, None::<Value>);
    loop {
        let condition = match (&key, &after) {
            (Some(key), Some(last)) => {
                let past =
                    format!("{} {} {}", dialect.quote_ident(key), if ascending { '>' } else { '<' }, dialect.literal(last));
                Some(match filter {
                    Some(filter) => format!("({filter}) AND {past}"),
                    None => past,
                })
            }
            _ => filter.map(str::to_string),
        };
        let offset = if after.is_some() { 0 } else { read };
        let page = db.page(table, condition.as_deref(), order, size, offset)?;
        let rows = page.rows.len();
        read += rows;
        after = key
            .as_ref()
            .and_then(|key| page.columns.iter().position(|c| c == key))
            .and_then(|ix| page.rows.last()?.get(ix).cloned())
            .filter(|value| !value.is_null());
        if !each(page)? || rows < size {
            return Ok(());
        }
    }
}

/// A comment as an engine reports it: none when blank.
pub fn comment(text: Option<String>) -> Option<String> {
    text.filter(|c| !c.trim().is_empty())
}

/// An index on a table. Expression indexes list their expression as a column.
/// What lies past the name, columns and uniqueness is read where the engine
/// tells it (PostgreSQL, MySQL, SQLite), and left empty elsewhere.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
    /// How each of `columns` is kept, in order. It may be shorter than
    /// `columns` (often empty): the rest are plain columns, ascending.
    pub keys: Vec<IndexKey>,
    /// The access method: `btree`, `gin`… (PostgreSQL), `BTREE`,
    /// `FULLTEXT`… (MySQL).
    pub method: Option<String>,
    /// Columns stored in the index without being keys (`INCLUDE`).
    pub include: Vec<String>,
    /// A partial index's condition, without `WHERE`.
    pub predicate: Option<String>,
    /// Storage parameters (`WITH (fillfactor = 70)`), each `name=value`.
    pub params: Vec<String>,
    /// NULLs count as equal, so a unique index takes only one (PostgreSQL
    /// 15 on).
    pub nulls_not_distinct: bool,
    pub comment: Option<String>,
    /// Made for a `UNIQUE` (or exclusion) constraint, which owns it: it goes
    /// when the constraint does, not by `DROP INDEX`.
    pub constraint: bool,
}

impl IndexInfo {
    /// How the `ix`th of `columns` is kept.
    pub fn key(&self, ix: usize) -> IndexKey {
        self.keys.get(ix).cloned().unwrap_or_default()
    }

    /// The keys as SQL shows them: `country COLLATE "C" text_pattern_ops,
    /// created_at DESC NULLS LAST`.
    pub fn keys_text(&self) -> String {
        self.columns
            .iter()
            .enumerate()
            .map(|(ix, column)| {
                let key = self.key(ix);
                let mut text = column.clone();
                if let Some(length) = key.length {
                    text.push_str(&format!("({length})"));
                }
                if let Some(collation) = &key.collation {
                    text.push_str(&format!(" COLLATE {collation}"));
                }
                if let Some(opclass) = &key.opclass {
                    text.push_str(&format!(" {opclass}"));
                }
                if key.descending {
                    text.push_str(" DESC");
                }
                if let Some(nulls) = &key.nulls {
                    text.push_str(&format!(" NULLS {nulls}"));
                }
                text
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// How one key of an index is kept, past its column.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexKey {
    /// The column is an expression, as `lower(email)`, not a column's name.
    pub expression: bool,
    pub descending: bool,
    /// `FIRST` or `LAST`, where it isn't the order's own.
    pub nulls: Option<String>,
    /// Where it isn't the column's own.
    pub collation: Option<String>,
    /// The operator class, where it isn't the type's default (PostgreSQL).
    pub opclass: Option<String>,
    /// How many leading characters are indexed (MySQL).
    pub length: Option<u32>,
}

/// A foreign key: `columns` of this table reference `ref_columns` of
/// `ref_table`. What lies past its actions is read where the engine tells
/// it (PostgreSQL), and left as the default elsewhere.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_table: TableInfo,
    pub ref_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
    /// `FULL` or `PARTIAL`, where it isn't the default, `MATCH SIMPLE`.
    pub match_type: Option<String>,
    /// Can be checked at the end of the transaction, not each statement.
    pub deferrable: bool,
    /// Checked at the end of the transaction unless told otherwise.
    pub initially_deferred: bool,
    /// Added `NOT VALID`: the rows there before it weren't checked.
    pub not_valid: bool,
    pub comment: Option<String>,
}

/// A trigger on a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerInfo {
    pub name: String,
    /// When it fires, such as `BEFORE INSERT` or `AFTER UPDATE`.
    pub timing: String,
    /// The `CREATE TRIGGER` statement, when the server can produce it.
    pub definition: Option<String>,
}

/// A CHECK constraint on a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckInfo {
    /// Empty where the engine keeps no name for it (SQLite).
    pub name: String,
    /// The condition, without `CHECK` and the parentheses around it.
    pub expression: String,
    /// The column it's written with, when it's a column's own.
    pub column: Option<String>,
}

/// The condition of a `CHECK (…)` definition, as engines print it:
/// `CHECK ((price > 0))` and `(price > 0)` both give `price > 0`.
pub fn check_condition(definition: &str) -> String {
    let mut text = definition.trim();
    if text.len() >= 5 && text[..5].eq_ignore_ascii_case("check") {
        text = text[5..].trim_start();
    }
    // Parentheses that hold the whole of it, as often as they're doubled.
    while let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        let mut depth = 0i32;
        let whole = inner.chars().all(|c| {
            depth += match c {
                '(' => 1,
                ')' => -1,
                _ => 0,
            };
            depth >= 0
        });
        if !whole || depth != 0 {
            break;
        }
        text = inner.trim();
    }
    text.to_string()
}

/// Size and row count of a table, as far as the engine knows them cheaply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableStats {
    /// Row count; an estimate on engines that only keep one.
    pub rows: Option<u64>,
    pub estimated: bool,
    /// Bytes on disk, indexes included.
    pub size_bytes: Option<u64>,
    /// Of that, the rows (with what the engine keeps beside them, such as
    /// PostgreSQL's TOAST).
    pub data_bytes: Option<u64>,
    /// Of that, the indexes.
    pub index_bytes: Option<u64>,
    /// More sizes the engine keeps, by name: TOAST, free space, an average
    /// row.
    pub more_sizes: Vec<(String, u64)>,
    pub comment: Option<String>,
    /// Anything else worth showing (engine, collation, partitioning, …).
    pub extra: Vec<(String, String)>,
}

/// Something in a database other than a table or view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKind {
    Function,
    Procedure,
    Sequence,
    /// A PostgreSQL enum type.
    Type,
}

impl ObjectKind {
    pub fn label(self) -> &'static str {
        match self {
            ObjectKind::Function => "Function",
            ObjectKind::Procedure => "Procedure",
            ObjectKind::Sequence => "Sequence",
            ObjectKind::Type => "Type",
        }
    }
}

/// A function, procedure, sequence or enum type, for the sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectInfo {
    pub schema: Option<String>,
    pub name: String,
    pub kind: ObjectKind,
    /// The arguments, shown after the name (`(a integer, b text)`).
    pub signature: String,
    /// Whatever the driver needs to find it again (an OID, a full signature).
    pub id: String,
}

impl ObjectInfo {
    pub fn display_name(&self) -> String {
        match &self.schema {
            Some(schema) if schema != "public" && schema != "dbo" => format!("{schema}.{}", self.name),
            _ => self.name.clone(),
        }
    }
}

/// Everything the Structure view shows about a table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableStructure {
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKey>,
    pub triggers: Vec<TriggerInfo>,
    pub checks: Vec<CheckInfo>,
    /// `CREATE TABLE` / `CREATE VIEW` text, when the server can produce it.
    pub ddl: Option<String>,
    /// What the table itself is set to: comment, storage, engine…
    pub options: TableOptions,
}

/// A table's own settings, as far as its engine has them: PostgreSQL's
/// persistence, tablespace and storage parameters, MySQL's engine,
/// character set, collation, row format and next AUTO_INCREMENT,
/// SQLite's STRICT and WITHOUT ROWID; a comment on both of the first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableOptions {
    pub comment: Option<String>,
    /// PostgreSQL: `UNLOGGED`, kept out of the write-ahead log.
    pub unlogged: bool,
    /// PostgreSQL: none for the database's default.
    pub tablespace: Option<String>,
    /// PostgreSQL's storage parameters, `name=value` (`fillfactor=70`).
    pub params: Vec<String>,
    /// MySQL: `InnoDB`, `MyISAM`…
    pub engine: Option<String>,
    /// MySQL: the table's default character set and collation, which its
    /// new columns take.
    pub charset: Option<String>,
    pub collation: Option<String>,
    /// MySQL: `Dynamic`, `Compact`, `Compressed`, `Redundant`.
    pub row_format: Option<String>,
    /// MySQL: the next AUTO_INCREMENT value.
    pub auto_increment: Option<u64>,
    /// SQLite: values must match their column's type.
    pub strict: bool,
    /// SQLite: the rows kept by their primary key, without a rowid.
    pub without_rowid: bool,
}

/// Where a CREATE TABLE's column list ends: the byte just past its `)`,
/// before the table's options (`STRICT`, `WITHOUT ROWID`, `ENGINE=…`).
/// Quotes and nested parentheses are stepped over.
pub fn create_table_end(sql: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (at, c) in sql.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q || (q == '[' && c == ']') => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`' | '[') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') if depth == 1 => return Some(at + 1),
            (None, ')') => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// SQLite's STRICT and WITHOUT ROWID, from the table's CREATE TABLE.
pub fn sqlite_options(ddl: &str) -> TableOptions {
    let Some(end) = create_table_end(ddl) else {
        return TableOptions::default();
    };
    let tail = ddl[end..].split(';').next().unwrap_or_default().to_ascii_uppercase();
    let words: Vec<&str> = tail.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()).collect();
    TableOptions {
        strict: words.contains(&"STRICT"),
        without_rowid: words.windows(2).any(|w| w == ["WITHOUT", "ROWID"]),
        ..TableOptions::default()
    }
}

/// What a table's settings can be set to on a server, for choosing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableChoices {
    /// MySQL's storage engines, the default first.
    pub engines: Vec<String>,
    /// MySQL's character sets, each with its default collation.
    pub charsets: Vec<(String, String)>,
    /// MySQL's collations, each with its character set.
    pub collations: Vec<(String, String)>,
    /// PostgreSQL's tablespaces.
    pub tablespaces: Vec<String>,
}

/// What every driver provides. Implementations must be safe to call from any
/// thread; they serialize access to their connection internally.
pub trait Database: Send + Sync {
    fn dialect(&self) -> Dialect;

    /// Tables and views, in the order the sidebar shows them.
    fn tables(&self) -> Result<Vec<TableInfo>>;

    /// Column definitions, in table order.
    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>>;

    /// Every table's columns in one request, for autocomplete, where the
    /// engine can give them so; `None` where the caller should ask table
    /// by table.
    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        Ok(None)
    }

    /// Every table's foreign keys in one request, for autocomplete's join
    /// conditions; `None` where the engine can't give them so.
    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        Ok(None)
    }

    /// Indexes, primary key included.
    fn indexes(&self, _table: &TableInfo) -> Result<Vec<IndexInfo>> {
        Ok(vec![])
    }

    /// Foreign keys this table declares.
    fn foreign_keys(&self, _table: &TableInfo) -> Result<Vec<ForeignKey>> {
        Ok(vec![])
    }

    /// The statement that creates the table or view.
    fn ddl(&self, _table: &TableInfo) -> Result<Option<String>> {
        Ok(None)
    }

    /// Triggers on the table.
    fn triggers(&self, _table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        Ok(vec![])
    }

    /// CHECK constraints on the table.
    fn checks(&self, _table: &TableInfo) -> Result<Vec<CheckInfo>> {
        Ok(vec![])
    }

    /// The table's own settings. SQLite's (and libSQL's, D1's) are read
    /// from its CREATE TABLE.
    fn table_options(&self, table: &TableInfo) -> Result<TableOptions> {
        if self.dialect() == Dialect::Sqlite && table.kind == TableKind::Table {
            return Ok(self.ddl(table)?.map(|ddl| sqlite_options(&ddl)).unwrap_or_default());
        }
        Ok(TableOptions::default())
    }

    /// What tables' settings can be set to here.
    fn table_choices(&self) -> Result<TableChoices> {
        Ok(TableChoices::default())
    }

    /// Columns, indexes, foreign keys, triggers, checks, DDL and the
    /// table's settings together.
    fn structure(&self, table: &TableInfo) -> Result<TableStructure> {
        Ok(TableStructure {
            columns: self.columns(table)?,
            indexes: self.indexes(table)?,
            foreign_keys: self.foreign_keys(table)?,
            triggers: self.triggers(table)?,
            checks: self.checks(table)?,
            ddl: self.ddl(table)?,
            options: self.table_options(table)?,
        })
    }

    /// Row count, size and comment. The default counts rows, which is exact
    /// but can be slow on big tables; drivers with statistics override it.
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        Ok(TableStats {
            rows: Some(self.count(table, None)?),
            ..Default::default()
        })
    }

    /// The other databases on the server, to switch to (⌘K). Switching
    /// reconnects with [`ConnectionConfig::database`] set to the name.
    fn databases(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    /// Functions, procedures and sequences.
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        Ok(vec![])
    }

    /// Every schema of the database, empty ones too, the default first; none
    /// for engines without schemas. [`tables`](Self::tables) only shows
    /// schemas that hold something.
    fn schemas(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    /// The statement that creates an object from [`objects`](Self::objects).
    fn object_definition(&self, _object: &ObjectInfo) -> Result<Option<String>> {
        Ok(None)
    }

    /// The plan the engine would use for a statement, without running it.
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        match self.dialect().explain(statement) {
            Some(sql) => self.execute(&sql),
            None => anyhow::bail!("this engine has no EXPLAIN"),
        }
    }

    /// Run SQL text. With several statements, the result of the last one that
    /// returned rows is kept (or the last row count when none did).
    fn execute(&self, sql: &str) -> Result<QueryResult>;

    /// [`execute`](Self::execute), keeping at most `limit` rows of the
    /// result: returns it and whether the statement had more rows. The
    /// default reads them all and drops the rest; drivers that read rows as
    /// they come stop after the limit.
    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let mut result = self.execute(sql)?;
        let more = result.rows.len() > limit;
        result.rows.truncate(limit);
        Ok((result, more))
    }

    /// The rows of one query, `size` at a time, without holding them all:
    /// `batch` gets each part and stops the read by returning false. The
    /// default runs the query whole and hands it over in parts; drivers
    /// that can read as they go override it.
    fn stream(&self, sql: &str, size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        let mut rows = self.execute(sql)?.rows;
        while !rows.is_empty() {
            let rest = rows.split_off(size.max(1).min(rows.len()));
            if !batch(std::mem::replace(&mut rows, rest))? {
                break;
            }
        }
        Ok(())
    }

    /// Load rows in bulk: `statement` is a `COPY … FROM STDIN` and `data` its
    /// rows in PostgreSQL's text format. Returns the rows loaded. Only
    /// engines that speak COPY have it.
    fn copy_in(&self, _statement: &str, _data: &[u8]) -> Result<u64> {
        anyhow::bail!("this engine has no COPY")
    }

    /// Run statements in one transaction: all of them apply, or none do.
    /// Returns the total number of rows changed.
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64>;

    /// Whether grid edits can be committed through
    /// [`execute_in_transaction`](Self::execute_in_transaction). Engines
    /// without atomic multi-statement writes say no, and their grids are
    /// read-only (SQL can still change data).
    fn can_edit(&self) -> bool {
        true
    }

    /// Whether [`execute_in_transaction`](Self::execute_in_transaction)
    /// really is all or nothing. Engines without transactions (ClickHouse,
    /// MongoDB without a replica set, Redis, D1's HTTP API) apply edits one
    /// by one; the app says so before committing.
    fn edits_are_atomic(&self) -> bool {
        true
    }

    /// Ask the server to stop the statement that is running now, from
    /// another thread. The interrupted call returns an error.
    fn cancel(&self) -> Result<()> {
        anyhow::bail!("cancelling queries is not supported by this driver")
    }

    /// The row count the engine keeps in its statistics, quick where
    /// [`count`](Self::count) reads the whole table; None where it keeps
    /// none.
    fn estimated_rows(&self, _table: &TableInfo) -> Result<Option<u64>> {
        Ok(None)
    }

    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        let dialect = self.dialect();
        let mut sql = format!("SELECT COUNT(*) FROM {}", dialect.qualified(table));
        if let Some(filter) = filter {
            sql.push_str(&format!(" WHERE {filter}"));
        }
        let result = self.execute(&sql)?;
        match result.rows.first().and_then(|row| row.first()) {
            Some(Value::Int(n)) => Ok(*n as u64),
            Some(other) => other
                .to_string()
                .parse()
                .map_err(|_| anyhow::anyhow!("COUNT returned {other}")),
            None => anyhow::bail!("COUNT returned no rows"),
        }
    }

    /// One page of a table, optionally filtered and ordered on the server.
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        self.execute(&self.dialect().select_page(table, filter, order_by, limit, offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_lose_their_keyword_and_outer_parentheses() {
        assert_eq!(check_condition("CHECK ((price > (0)::numeric))"), "price > (0)::numeric");
        assert_eq!(check_condition("(`qty` >= 0)"), "`qty` >= 0");
        assert_eq!(check_condition("check(a > 0)"), "a > 0");
        // Not one pair around it all: kept.
        assert_eq!(check_condition("(a > 0) AND (b > 0)"), "(a > 0) AND (b > 0)");
        assert_eq!(check_condition("CHECK (a > 0) NOT VALID"), "(a > 0) NOT VALID");
    }

    #[test]
    fn columns_gather_by_table_in_their_order() {
        let row = |table: &str, name: &str| (None, table.to_string(), name.to_string(), "int".to_string());
        let tables = group_columns([row("Users", "id"), row("users", "id"), row("Users", "name"), row("users", "email")]);
        let names: Vec<(&str, Vec<&str>)> = tables
            .iter()
            .map(|t| (t.table.as_str(), t.columns.iter().map(|(name, _)| name.as_str()).collect()))
            .collect();
        assert_eq!(names, [("Users", vec!["id", "name"]), ("users", vec!["id", "email"])]);
    }
}
