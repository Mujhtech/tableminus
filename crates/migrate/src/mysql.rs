//! The source: what a MySQL (or MariaDB) database holds, read from
//! `information_schema` in a few queries for the whole database, and the
//! SQL that reads its rows.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use tm_core::{Database, Value};

use crate::types::quote_my;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Catalog {
    pub database: String,
    pub version: String,
    pub mariadb: bool,
    pub tables: Vec<Table>,
    pub views: Vec<View>,
    /// Functions and procedures.
    pub routines: Vec<Routine>,
    pub triggers: Vec<Trigger>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub name: String,
    /// Its query; empty when it couldn't be read.
    pub definition: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Routine {
    pub name: String,
    pub procedure: bool,
    /// A function's result type.
    pub returns: String,
    pub params: Vec<Param>,
    /// From BEGIN to END, or the one statement; empty when it couldn't be
    /// read (the routine's definer, or SHOW_ROUTINE, can).
    pub body: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Param {
    /// IN, OUT or INOUT.
    pub mode: String,
    pub name: String,
    pub data_type: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trigger {
    pub name: String,
    pub table: String,
    /// BEFORE or AFTER.
    pub timing: String,
    /// INSERT, UPDATE or DELETE.
    pub event: String,
    pub body: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    pub name: String,
    pub engine: String,
    pub comment: String,
    /// The server's estimate (exact for MyISAM, a guess for InnoDB).
    pub rows: u64,
    /// The size of its rows, as the server keeps them (long text stored
    /// apart included), an estimate too.
    pub bytes: u64,
    /// The next `AUTO_INCREMENT` value.
    pub auto_increment: Option<u64>,
    pub columns: Vec<Column>,
    pub primary_key: Vec<String>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    /// `COLUMN_TYPE`, lower case: `int(11) unsigned`, `enum('a','b')`.
    pub column_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    /// `EXTRA`, lower case: `auto_increment`, `on update current_timestamp`,
    /// `stored generated`.
    pub extra: String,
    pub key: String,
    /// A generated column's expression.
    pub generation: String,
    pub comment: String,
}

impl Column {
    pub fn is_generated(&self) -> bool {
        self.extra.contains("virtual generated") || self.extra.contains("stored generated")
    }
    pub fn is_auto_increment(&self) -> bool {
        self.extra.contains("auto_increment")
    }
    pub fn updates_on_change(&self) -> bool {
        self.extra.contains("on update")
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Index {
    pub name: String,
    pub unique: bool,
    /// `BTREE`, `HASH`, `FULLTEXT`, `SPATIAL`.
    pub kind: String,
    pub columns: Vec<IndexColumn>,
    pub comment: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexColumn {
    /// None for an expression (a functional key part).
    pub name: Option<String>,
    /// Only the first characters (a prefix index).
    pub prefix: Option<u64>,
    pub descending: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Text(t) => t.clone(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
        other => other.to_string(),
    }
}

/// A column type in lower case for matching, `enum('ACTIVE','Blocked')`'s
/// values as they are: they are the labels the enum type gets, and what
/// the rows hold.
fn lowercase_type(column_type: &str) -> String {
    let mut out = String::with_capacity(column_type.len());
    let (mut quoted, mut chars) = (false, column_type.chars());
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                quoted = !quoted;
                out.push(c);
            }
            '\\' if quoted => {
                out.push(c);
                out.extend(chars.next());
            }
            c if quoted => out.push(c),
            c => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// An expression as information_schema shows it. MySQL 8 shows a
/// generated column's, and an expression default's, with every quote
/// escaped (`_utf8mb4\'x\'`); then one level of escapes comes off.
/// MariaDB's, and expressions without strings, are as written.
fn shown_expression(shown: String) -> String {
    let chars: Vec<char> = shown.chars().collect();
    let escaped = chars.contains(&'\'') && chars.iter().enumerate().all(|(i, &c)| c != '\'' || (i > 0 && chars[i - 1] == '\\'));
    if !escaped {
        return shown;
    }
    let mut out = String::with_capacity(shown.len());
    let mut chars = chars.into_iter().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('\'' | '\\')) {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

fn optional(value: &Value) -> Option<String> {
    (!value.is_null()).then(|| text(value))
}

fn number(value: &Value) -> Option<u64> {
    match value {
        Value::Int(n) => u64::try_from(*n).ok(),
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    }
}

/// Everything about the connection's current database.
pub fn read(db: &dyn Database) -> Result<Catalog> {
    // MySQL 8 caches table statistics (row counts, the next
    // AUTO_INCREMENT) for a day unless told not to; older servers have no
    // such setting.
    let _ = db.execute("SET SESSION information_schema_stats_expiry = 0");
    let head = db.execute("SELECT DATABASE(), VERSION()")?;
    let row = head.rows.first().context("the server sent no database name")?;
    let database = text(&row[0]);
    anyhow::ensure!(!database.is_empty(), "pick a database on the MySQL connection first");
    let version = text(&row[1]);
    let mut catalog = Catalog { mariadb: version.to_lowercase().contains("mariadb"), database, version, ..Default::default() };

    let tables = db.execute(
        "SELECT TABLE_NAME, TABLE_TYPE, ENGINE, TABLE_ROWS, AUTO_INCREMENT, TABLE_COMMENT, DATA_LENGTH \
         FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME",
    )?;
    let mut index_of = BTreeMap::new();
    for row in &tables.rows {
        let name = text(&row[0]);
        if text(&row[1]).contains("VIEW") {
            catalog.views.push(View { name, definition: String::new() });
            continue;
        }
        index_of.insert(name.clone(), catalog.tables.len());
        catalog.tables.push(Table {
            name,
            engine: text(&row[2]),
            rows: number(&row[3]).unwrap_or(0),
            auto_increment: number(&row[4]),
            comment: text(&row[5]),
            bytes: number(&row[6]).unwrap_or(0),
            ..Default::default()
        });
    }

    // GENERATION_EXPRESSION is from MySQL 5.7 and MariaDB 10.2.
    let columns_sql = |generation: &str| {
        format!(
            "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA, COLUMN_KEY, {generation}, COLUMN_COMMENT \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME, ORDINAL_POSITION"
        )
    };
    let columns = db
        .execute(&columns_sql("GENERATION_EXPRESSION"))
        .or_else(|_| db.execute(&columns_sql("''")))?;
    for row in &columns.rows {
        let Some(&ix) = index_of.get(&text(&row[0])) else { continue };
        let extra = text(&row[5]).to_lowercase();
        // A literal default is the value itself; an expression is SQL.
        let default = optional(&row[4]).map(|d| if extra.contains("default_generated") { shown_expression(d) } else { d });
        catalog.tables[ix].columns.push(Column {
            name: text(&row[1]),
            column_type: lowercase_type(&text(&row[2])),
            nullable: text(&row[3]) == "YES",
            default,
            extra,
            key: text(&row[6]),
            generation: shown_expression(text(&row[7])),
            comment: text(&row[8]),
        });
    }

    // MariaDB's JSON is LONGTEXT checked with json_valid(): JSON all the
    // same.
    if catalog.mariadb
        && let Ok(checks) = db.execute(
            "SELECT TABLE_NAME, CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE()",
        )
    {
        for row in &checks.rows {
            let Some(&ix) = index_of.get(&text(&row[0])) else { continue };
            let clause = text(&row[1]).replace(' ', "").to_lowercase();
            for column in &mut catalog.tables[ix].columns {
                let quoted = quote_my(&column.name).to_lowercase();
                if column.column_type == "longtext" && clause == format!("json_valid({quoted})") {
                    column.column_type = "json".into();
                }
            }
        }
    }

    let statistics = db.execute(
        "SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE, COLUMN_NAME, SUB_PART, COLLATION, INDEX_TYPE, INDEX_COMMENT \
         FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX",
    )?;
    for row in &statistics.rows {
        let Some(&ix) = index_of.get(&text(&row[0])) else { continue };
        let table = &mut catalog.tables[ix];
        let name = text(&row[1]);
        let column = IndexColumn {
            name: optional(&row[3]).filter(|c| !c.is_empty()),
            prefix: number(&row[4]),
            descending: text(&row[5]) == "D",
        };
        if name == "PRIMARY" {
            table.primary_key.extend(column.name);
            continue;
        }
        match table.indexes.iter_mut().find(|i| i.name == name) {
            Some(index) => index.columns.push(column),
            None => table.indexes.push(Index {
                unique: number(&row[2]) == Some(0),
                kind: text(&row[6]).to_uppercase(),
                comment: text(&row[7]),
                columns: vec![column],
                name,
            }),
        }
    }

    let keys = db.execute(
        "SELECT k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, \
         k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE \
         FROM information_schema.KEY_COLUMN_USAGE k \
         JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
           ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
         WHERE k.TABLE_SCHEMA = DATABASE() AND k.REFERENCED_TABLE_NAME IS NOT NULL \
         ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
    )?;
    for row in &keys.rows {
        let Some(&ix) = index_of.get(&text(&row[0])) else { continue };
        let table = &mut catalog.tables[ix];
        let name = text(&row[1]);
        let fk = match table.foreign_keys.iter().position(|f| f.name == name) {
            Some(at) => &mut table.foreign_keys[at],
            None => {
                table.foreign_keys.push(ForeignKey {
                    name,
                    ref_schema: text(&row[3]),
                    ref_table: text(&row[4]),
                    on_update: text(&row[6]),
                    on_delete: text(&row[7]),
                    ..Default::default()
                });
                table.foreign_keys.last_mut().unwrap()
            }
        };
        fk.columns.push(text(&row[2]));
        fk.ref_columns.push(text(&row[5]));
    }

    // Views', routines' and triggers' definitions: one that can't be read
    // (privileges) is left empty, to be made by hand.
    if let Ok(views) =
        db.execute("SELECT TABLE_NAME, VIEW_DEFINITION FROM information_schema.VIEWS WHERE TABLE_SCHEMA = DATABASE()")
    {
        for row in &views.rows {
            let name = text(&row[0]);
            if let Some(view) = catalog.views.iter_mut().find(|v| v.name == name) {
                view.definition = text(&row[1]);
            }
        }
    }
    if let Ok(routines) = db.execute(
        "SELECT ROUTINE_NAME, ROUTINE_TYPE, DTD_IDENTIFIER, ROUTINE_DEFINITION FROM information_schema.ROUTINES \
         WHERE ROUTINE_SCHEMA = DATABASE() ORDER BY ROUTINE_NAME",
    ) {
        catalog.routines = routines
            .rows
            .iter()
            .map(|r| Routine {
                name: text(&r[0]),
                procedure: text(&r[1]).eq_ignore_ascii_case("PROCEDURE"),
                returns: text(&r[2]),
                params: Vec::new(),
                body: text(&r[3]),
            })
            .collect();
        if let Ok(params) = db.execute(
            "SELECT SPECIFIC_NAME, ROUTINE_TYPE, PARAMETER_MODE, PARAMETER_NAME, DTD_IDENTIFIER FROM information_schema.PARAMETERS \
             WHERE SPECIFIC_SCHEMA = DATABASE() AND ORDINAL_POSITION > 0 ORDER BY SPECIFIC_NAME, ORDINAL_POSITION",
        ) {
            for row in &params.rows {
                let (name, procedure) = (text(&row[0]), text(&row[1]).eq_ignore_ascii_case("PROCEDURE"));
                if let Some(routine) = catalog.routines.iter_mut().find(|r| r.name == name && r.procedure == procedure) {
                    routine.params.push(Param {
                        mode: optional(&row[2]).unwrap_or_else(|| "IN".into()),
                        name: text(&row[3]),
                        data_type: text(&row[4]),
                    });
                }
            }
        }
    }
    if let Ok(triggers) = db.execute(
        "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT \
         FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() \
         ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
    ) {
        catalog.triggers = triggers
            .rows
            .iter()
            .map(|r| Trigger { name: text(&r[0]), table: text(&r[1]), timing: text(&r[2]), event: text(&r[3]), body: text(&r[4]) })
            .collect();
    }
    Ok(catalog)
}

/// A value as a MySQL literal of a column of `column_type`, to continue
/// reading after it. Numbers stay numbers (a quoted decimal would compare
/// as a float); strings take the column's collation, as the ORDER BY does.
pub fn literal(value: &Value, column_type: &str) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(b) => (*b as u8).to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => format!("{f:?}"),
        Value::Blob(bytes) => format!("X'{}'", hex(bytes)),
        Value::Text(text)
            if crate::types::is_numeric_type(column_type)
                && !text.is_empty()
                && text.chars().all(|c| c.is_ascii_digit() || "+-.eE".contains(c)) =>
        {
            text.clone()
        }
        Value::Text(text) => {
            let mut out = String::with_capacity(text.len() + 2);
            out.push('\'');
            for c in text.chars() {
                match c {
                    '\'' => out.push_str("''"),
                    '\\' => out.push_str("\\\\"),
                    '\0' => out.push_str("\\0"),
                    c => out.push(c),
                }
            }
            out.push('\'');
            out
        }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The next `limit` rows of `table` after `after` (the key of the last row
/// read) and up to `until`, in key order: `(a > x) OR (a = x AND b > y)`,
/// which every version's optimizer turns into an index range. `key` holds
/// each key column's name and type.
pub fn batch_sql(
    table: &str,
    columns: &str,
    key: &[(String, String)],
    after: Option<&[Value]>,
    until: Option<&[Value]>,
    limit: usize,
) -> String {
    let names: Vec<String> = key.iter().map(|(name, _)| quote_my(name)).collect();
    // The key past (or before) `bound`: one branch per key column.
    let beyond = |bound: &[Value], than: &str, or_equal: bool| {
        let mut branches: Vec<String> = (0..key.len())
            .map(|i| {
                let mut parts: Vec<String> =
                    (0..i).map(|j| format!("{} = {}", names[j], literal(&bound[j], &key[j].1))).collect();
                parts.push(format!("{} {than} {}", names[i], literal(&bound[i], &key[i].1)));
                format!("({})", parts.join(" AND "))
            })
            .collect();
        if or_equal {
            let parts: Vec<String> =
                (0..key.len()).map(|j| format!("{} = {}", names[j], literal(&bound[j], &key[j].1))).collect();
            branches.push(format!("({})", parts.join(" AND ")));
        }
        branches.join(" OR ")
    };
    let mut sql = format!("SELECT {columns} FROM {}", quote_my(table));
    let conditions: Vec<String> =
        [after.map(|after| beyond(after, ">", false)), until.map(|until| beyond(until, "<", true))]
            .into_iter()
            .flatten()
            .collect();
    match conditions.as_slice() {
        [] => {}
        [one] => sql.push_str(&format!(" WHERE {one}")),
        both => sql.push_str(&format!(" WHERE ({})", both.join(") AND ("))),
    }
    sql.push_str(&format!(" ORDER BY {} LIMIT {limit}", names.join(", ")));
    sql
}

#[cfg(test)]
mod tests {

    #[test]
    fn types_lower_their_case_but_not_their_values() {
        assert_eq!(lowercase_type("ENUM('ACTIVE','Blocked','it''s')"), "enum('ACTIVE','Blocked','it''s')");
        assert_eq!(lowercase_type("SET('A\\'B','c')"), "set('A\\'B','c')");
        assert_eq!(lowercase_type("INT UNSIGNED"), "int unsigned");
        assert_eq!(crate::types::enum_values(&lowercase_type("enum('ACTIVE','INACTIVE')")), ["ACTIVE", "INACTIVE"]);
    }

    use super::*;

    #[test]
    fn expressions_lose_the_escapes_information_schema_adds() {
        assert_eq!(
            shown_expression("(json_unquote(json_extract(`metadata`,_utf8mb4\\'$.flag\\')) = _utf8mb4\\'true\\')".into()),
            "(json_unquote(json_extract(`metadata`,_utf8mb4'$.flag')) = _utf8mb4'true')"
        );
        assert_eq!(shown_expression("concat(_utf8mb4\\'it\\\\\\'s\\')".into()), "concat(_utf8mb4'it\\'s')", "a quote in the string");
        assert_eq!(shown_expression("concat('it\\'s', `a`)".into()), "concat('it\\'s', `a`)", "as written: MariaDB's");
        assert_eq!(shown_expression("(`price` * `qty`)".into()), "(`price` * `qty`)");
    }

    #[test]
    fn literals_keep_their_kind() {
        assert_eq!(literal(&Value::Int(-3), "int"), "-3");
        assert_eq!(literal(&Value::from("12.50"), "decimal(5,2)"), "12.50");
        assert_eq!(literal(&Value::from("O'Brien \\ x"), "varchar(20)"), "'O''Brien \\\\ x'");
        assert_eq!(literal(&Value::from("12"), "varchar(20)"), "'12'", "text keys stay text");
        assert_eq!(literal(&Value::Blob(vec![0, 255]), "binary(16)"), "X'00ff'");
    }

    #[test]
    fn batches_continue_after_the_last_key() {
        let key = [("order_id".to_string(), "int".to_string()), ("sku".to_string(), "varchar(9)".to_string())];
        assert_eq!(
            batch_sql("items", "*", &key, None, None, 100),
            "SELECT * FROM `items` ORDER BY `order_id`, `sku` LIMIT 100"
        );
        assert_eq!(
            batch_sql("items", "*", &key, Some(&[Value::Int(7), Value::from("a'b")]), None, 100),
            "SELECT * FROM `items` WHERE (`order_id` > 7) OR (`order_id` = 7 AND `sku` > 'a''b') \
             ORDER BY `order_id`, `sku` LIMIT 100"
        );
        let id = [("id".to_string(), "int".to_string())];
        assert_eq!(
            batch_sql("t", "*", &id, Some(&[Value::Int(4)]), Some(&[Value::Int(9)]), 10),
            "SELECT * FROM `t` WHERE ((`id` > 4)) AND ((`id` < 9) OR (`id` = 9)) ORDER BY `id` LIMIT 10"
        );
        assert_eq!(
            batch_sql("items", "*", &key, None, Some(&[Value::Int(7), Value::from("x")]), 10),
            "SELECT * FROM `items` WHERE (`order_id` < 7) OR (`order_id` = 7 AND `sku` < 'x') \
             OR (`order_id` = 7 AND `sku` = 'x') ORDER BY `order_id`, `sku` LIMIT 10"
        );
    }
}
