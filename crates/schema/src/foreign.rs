//! Foreign keys added to a table that exists, or dropped from it. Most
//! engines alter the constraint in place. SQLite can't: the table is made
//! again with the key in its `CREATE TABLE`, or out of it, as SQLite's
//! documentation describes: a new table, the rows copied into it, the old
//! one dropped, the new one renamed, its indexes and triggers made again.

use tm_core::{Dialect, ForeignKey, TableInfo};

use crate::{SchemaError, refuse};

/// What a key can do when the row it references is deleted or updated, on
/// `d`. The first, `NO ACTION`, is the default.
pub fn foreign_key_actions(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Oracle => &["NO ACTION", "CASCADE", "SET NULL"],
        Dialect::SqlServer => &["NO ACTION", "CASCADE", "SET NULL", "SET DEFAULT"],
        // InnoDB parses SET DEFAULT, then refuses the table.
        Dialect::Mysql => &["NO ACTION", "RESTRICT", "CASCADE", "SET NULL"],
        // Their keys are informational; nothing acts on them.
        Dialect::BigQuery | Dialect::Snowflake => &["NO ACTION"],
        _ => &["NO ACTION", "RESTRICT", "CASCADE", "SET NULL", "SET DEFAULT"],
    }
}

/// Whether `d` takes an `ON UPDATE` action (Oracle has `ON DELETE` only).
pub fn has_on_update(d: Dialect) -> bool {
    !matches!(d, Dialect::Oracle | Dialect::BigQuery | Dialect::Snowflake)
}

/// Whether keys can be added to, and dropped from, a table `d` has made.
pub fn alters_foreign_keys(d: Dialect) -> bool {
    matches!(
        d,
        Dialect::Sqlite
            | Dialect::Postgres
            | Dialect::Mysql
            | Dialect::SqlServer
            | Dialect::Oracle
            | Dialect::Snowflake
            | Dialect::BigQuery
    )
}

/// The table as it stands, which SQLite makes again: its DDL as the driver
/// gives it (the `CREATE TABLE`, then its indexes, each ending in `;`), the
/// columns its rows are copied by, and its triggers' `CREATE TRIGGER`s.
pub struct Rebuild<'a> {
    pub ddl: &'a str,
    pub columns: &'a [String],
    pub triggers: &'a [String],
}

/// The statements that add `fk` to `table`. SQLite needs `rebuild`.
pub fn add_foreign_key(
    d: Dialect,
    table: &TableInfo,
    fk: &ForeignKey,
    rebuild: Option<&Rebuild>,
) -> Result<Vec<String>, SchemaError> {
    let named = match fk.name.trim() {
        "" => String::new(),
        name => format!("CONSTRAINT {} ", d.quote_ident(name)),
    };
    let key = format!("{named}{}", references(d, fk)?);
    match d {
        Dialect::Sqlite => {
            let rebuild = rebuild.ok_or_else(no_ddl)?;
            let (create, indexes) = split_ddl(rebuild.ddl)?;
            sqlite_rebuild(table, &with_key(&create, &key)?, &indexes, rebuild)
        }
        _ if alters_foreign_keys(d) => Ok(vec![format!("ALTER TABLE {} ADD {key}", d.qualified(table))]),
        Dialect::DuckDb => refuse("DuckDB sets foreign keys only as it creates a table"),
        _ => refuse("this engine has no foreign keys"),
    }
}

/// The statements that drop `fk` from `table`. SQLite needs `rebuild`, and
/// finds the key by its columns and the table it references (SQLite keeps
/// no names for them).
pub fn drop_foreign_key(
    d: Dialect,
    table: &TableInfo,
    fk: &ForeignKey,
    rebuild: Option<&Rebuild>,
) -> Result<Vec<String>, SchemaError> {
    let t = d.qualified(table);
    let name = d.quote_ident(&fk.name);
    match d {
        Dialect::Sqlite => {
            let rebuild = rebuild.ok_or_else(no_ddl)?;
            let (create, indexes) = split_ddl(rebuild.ddl)?;
            sqlite_rebuild(table, &without_key(&create, fk)?, &indexes, rebuild)
        }
        Dialect::Mysql => Ok(vec![format!("ALTER TABLE {t} DROP FOREIGN KEY {name}")]),
        _ if alters_foreign_keys(d) => Ok(vec![format!("ALTER TABLE {t} DROP CONSTRAINT {name}")]),
        Dialect::DuckDb => refuse("DuckDB can't drop a foreign key from a table"),
        _ => refuse("this engine has no foreign keys"),
    }
}

fn no_ddl() -> SchemaError {
    SchemaError("SQLite makes the table again, from its CREATE TABLE, which wasn't read".into())
}

/// `FOREIGN KEY (…) REFERENCES … (…)`, with its actions.
fn references(d: Dialect, fk: &ForeignKey) -> Result<String, SchemaError> {
    if fk.columns.is_empty() || fk.columns.len() != fk.ref_columns.len() {
        return refuse("a foreign key needs a referenced column for each of its columns");
    }
    let list = |columns: &[String]| columns.iter().map(|c| d.quote_ident(c)).collect::<Vec<_>>().join(", ");
    // SQLite's keys reference a table of their own database, unqualified.
    let target = if d == Dialect::Sqlite { d.quote_ident(&fk.ref_table.name) } else { d.qualified(&fk.ref_table) };
    let mut key = format!("FOREIGN KEY ({}) REFERENCES {target} ({})", list(&fk.columns), list(&fk.ref_columns));
    for (on, action) in [("DELETE", &fk.on_delete), ("UPDATE", &fk.on_update)] {
        let Some(action) = action
            .as_deref()
            .map(|a| a.trim().to_ascii_uppercase())
            .filter(|a| !a.is_empty() && a != "NO ACTION")
        else {
            continue;
        };
        if !foreign_key_actions(d).contains(&action.as_str()) || (on == "UPDATE" && !has_on_update(d)) {
            return refuse(format!("this engine has no ON {on} {action}"));
        }
        key.push_str(&format!(" ON {on} {action}"));
    }
    if d == Dialect::BigQuery {
        key.push_str(" NOT ENFORCED");
    }
    Ok(key)
}

/// The rebuild: `create` (the edited `CREATE TABLE`) under a new name, the
/// rows copied, the old table dropped and the new one renamed, its indexes
/// and triggers made again (dropping a table drops them).
fn sqlite_rebuild(
    table: &TableInfo,
    create: &str,
    indexes: &[String],
    rebuild: &Rebuild,
) -> Result<Vec<String>, SchemaError> {
    let d = Dialect::Sqlite;
    let open = tokens(create)
        .into_iter()
        .find(|t| t.is(create, "("))
        .ok_or_else(|| SchemaError("the CREATE TABLE has no columns".into()))?;
    let temp = TableInfo { name: format!("{}__rebuilt", table.name), ..table.clone() };
    let (t, tmp) = (d.qualified(table), d.qualified(&temp));
    let columns = rebuild.columns.iter().map(|c| d.quote_ident(c)).collect::<Vec<_>>().join(", ");
    let mut out = vec![
        format!("CREATE TABLE {tmp} {}", &create[open.start..]),
        format!("INSERT INTO {tmp} ({columns}) SELECT {columns} FROM {t}"),
        format!("DROP TABLE {t}"),
        // Views and triggers elsewhere that name the table would otherwise
        // stop the rename, the table being gone for a moment.
        "PRAGMA legacy_alter_table = ON".into(),
        format!("ALTER TABLE {tmp} RENAME TO {}", d.quote_ident(&table.name)),
        "PRAGMA legacy_alter_table = OFF".into(),
    ];
    out.extend(indexes.iter().cloned());
    out.extend(rebuild.triggers.iter().map(|t| t.trim().trim_end_matches(';').to_string()));
    Ok(out)
}

/// The DDL's `CREATE TABLE`, and the statements after it (its indexes).
fn split_ddl(ddl: &str) -> Result<(String, Vec<String>), SchemaError> {
    let mut statements = Vec::new();
    let mut start = 0;
    for token in tokens(ddl) {
        if token.is(ddl, ";") {
            statements.push(ddl[start..token.start].trim().to_string());
            start = token.end;
        }
    }
    statements.push(ddl[start..].trim().to_string());
    statements.retain(|s| !s.is_empty());
    let mut statements = statements.into_iter();
    match statements.next() {
        Some(create) if create.to_ascii_uppercase().starts_with("CREATE") => Ok((create, statements.collect())),
        _ => refuse("the table's DDL doesn't start with its CREATE TABLE"),
    }
}

/// `create` with `key` after its last column or constraint.
fn with_key(create: &str, key: &str) -> Result<String, SchemaError> {
    let body = body(create)?;
    let last = body.items.last().ok_or_else(|| SchemaError("the CREATE TABLE has no columns".into()))?;
    let at = last.end;
    let gap = if create[body.open..body.close].contains('\n') { ",\n  " } else { ", " };
    Ok(format!("{}{gap}{key}{}", &create[..at], &create[at..]))
}

/// `create` without the key `fk`: a table constraint (`FOREIGN KEY (…)
/// REFERENCES …`) or a column's `REFERENCES …`, with its actions.
fn without_key(create: &str, fk: &ForeignKey) -> Result<String, SchemaError> {
    let body = body(create)?;
    let all = tokens(create);
    for (ix, item) in body.items.iter().enumerate() {
        let ts: Vec<&Token> = all.iter().filter(|t| t.start >= item.start && t.end <= item.end).collect();
        let Some(first) = ts.first() else {
            continue;
        };
        if first.word(create, "CONSTRAINT") || first.word(create, "FOREIGN") {
            // A table constraint: FOREIGN KEY (columns) REFERENCES table.
            let Some(f) = ts.iter().position(|t| t.word(create, "FOREIGN")) else {
                continue;
            };
            let Some(close) = ts.iter().skip(f).position(|t| t.is(create, ")")).map(|p| p + f) else {
                continue;
            };
            let columns: Vec<String> =
                ts[f..close].iter().filter(|t| t.kind != Kind::Punct).skip(2).map(|t| t.name(create)).collect();
            let target = ts.get(close + 2).map(|t| t.name(create));
            if ts.get(close + 1).is_some_and(|t| t.word(create, "REFERENCES"))
                && same(&columns, &fk.columns)
                && target.is_some_and(|t| t.eq_ignore_ascii_case(&fk.ref_table.name))
            {
                // With the comma before it (or, first, the one after).
                let (from, to) = match ix {
                    0 => (item.start, body.items.get(1).map_or(item.end, |next| next.start)),
                    _ => (body.items[ix - 1].end, item.end),
                };
                return Ok(format!("{}{}", &create[..from], &create[to..]));
            }
            continue;
        }
        // A column: name type … [CONSTRAINT name] REFERENCES table [(column)] [actions].
        if fk.columns.len() != 1 || !first.name(create).eq_ignore_ascii_case(&fk.columns[0]) {
            continue;
        }
        let Some(r) = ts.iter().position(|t| t.word(create, "REFERENCES")) else {
            continue;
        };
        if !ts.get(r + 1).is_some_and(|t| t.name(create).eq_ignore_ascii_case(&fk.ref_table.name)) {
            continue;
        }
        let start = if r >= 2 && ts[r - 2].word(create, "CONSTRAINT") { r - 2 } else { r };
        let mut j = r + 2;
        if ts.get(j).is_some_and(|t| t.is(create, "(")) {
            while ts.get(j).is_some_and(|t| !t.is(create, ")")) {
                j += 1;
            }
            j += 1;
        }
        // Its actions, deferral and MATCH; the next constraint starts after.
        loop {
            let word = |k: usize, w: &str| ts.get(k).is_some_and(|t| t.word(create, w));
            j += if word(j, "ON") {
                if word(j + 2, "SET") || word(j + 2, "NO") { 4 } else { 3 }
            } else if word(j, "MATCH") || word(j, "INITIALLY") || (word(j, "NOT") && word(j + 1, "DEFERRABLE")) {
                2
            } else if word(j, "DEFERRABLE") {
                1
            } else {
                break;
            };
        }
        let end = ts[j.min(ts.len()) - 1].end;
        let from = if start > 0 { ts[start - 1].end } else { ts[start].start };
        return Ok(format!("{}{}", &create[..from], &create[end..]));
    }
    refuse(format!(
        "the key on {} wasn't found in the table's CREATE TABLE",
        fk.columns.join(", ")
    ))
}

fn same(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// The parenthesized list of a `CREATE TABLE`: where it opens and closes,
/// and its items (columns and constraints) as byte ranges, commas outside.
struct Body {
    open: usize,
    close: usize,
    items: Vec<Item>,
}

struct Item {
    start: usize,
    end: usize,
}

fn body(create: &str) -> Result<Body, SchemaError> {
    let tokens = tokens(create);
    let open = tokens
        .iter()
        .position(|t| t.is(create, "("))
        .ok_or_else(|| SchemaError("the CREATE TABLE has no columns".into()))?;
    let mut depth = 0;
    let mut items = Vec::new();
    let mut first: Option<usize> = None;
    let mut last = 0;
    for (ix, token) in tokens.iter().enumerate().skip(open + 1) {
        if token.is(create, "(") {
            depth += 1;
        } else if token.is(create, ")") && depth > 0 {
            depth -= 1;
        } else if depth == 0 && (token.is(create, ",") || token.is(create, ")")) {
            if let Some(start) = first.take() {
                items.push(Item { start, end: last });
            }
            if token.is(create, ")") {
                return Ok(Body { open: tokens[open].start, close: tokens[ix].start, items });
            }
            continue;
        }
        first.get_or_insert(token.start);
        last = token.end;
    }
    refuse("the CREATE TABLE's columns don't end")
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Word,
    Quoted,
    Str,
    Punct,
}

/// A word, quoted name, string or punctuation character of SQL text, as a
/// byte range; whitespace and comments fall between.
#[derive(Debug)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
}

impl Token {
    fn is(&self, sql: &str, punct: &str) -> bool {
        self.kind == Kind::Punct && &sql[self.start..self.end] == punct
    }

    fn word(&self, sql: &str, keyword: &str) -> bool {
        self.kind == Kind::Word && sql[self.start..self.end].eq_ignore_ascii_case(keyword)
    }

    /// The name it spells, quotes taken off.
    fn name(&self, sql: &str) -> String {
        let text = &sql[self.start..self.end];
        match self.kind {
            Kind::Quoted if text.len() >= 2 => {
                let quote = &text[..1];
                text[1..text.len() - 1].replace(&format!("{quote}{quote}"), quote)
            }
            _ => text.to_string(),
        }
    }
}

fn tokens(sql: &str) -> Vec<Token> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..].find("*/").map_or(b.len(), |end| i + 2 + end + 2);
            }
            b'\'' | b'"' | b'`' | b'[' => {
                let close = if c == b'[' { b']' } else { c };
                let start = i;
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        // A doubled quote stands for one.
                        if close != b']' && b.get(i + 1) == Some(&close) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let kind = if c == b'\'' { Kind::Str } else { Kind::Quoted };
                out.push(Token { kind, start, end: i });
            }
            c if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                    i += 1;
                }
                out.push(Token { kind: Kind::Word, start, end: i });
            }
            _ => {
                out.push(Token { kind: Kind::Punct, start: i, end: i + 1 });
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(columns: &[&str], table: &str, refs: &[&str]) -> ForeignKey {
        ForeignKey {
            name: "fk_orders_customer".into(),
            columns: columns.iter().map(|s| s.to_string()).collect(),
            ref_table: TableInfo::new(table),
            ref_columns: refs.iter().map(|s| s.to_string()).collect(),
            on_update: None,
            on_delete: None,
        }
    }

    #[test]
    fn engines_alter_their_keys() {
        let orders = TableInfo::new("orders");
        let mut fk = key(&["customer_id"], "customers", &["id"]);
        fk.on_delete = Some("CASCADE".into());
        assert_eq!(
            add_foreign_key(Dialect::Postgres, &orders, &fk, None).unwrap(),
            ["ALTER TABLE \"orders\" ADD CONSTRAINT \"fk_orders_customer\" FOREIGN KEY (\"customer_id\") \
              REFERENCES \"customers\" (\"id\") ON DELETE CASCADE"]
        );
        assert_eq!(
            drop_foreign_key(Dialect::Mysql, &orders, &fk, None).unwrap(),
            ["ALTER TABLE `orders` DROP FOREIGN KEY `fk_orders_customer`"]
        );
        assert_eq!(
            drop_foreign_key(Dialect::SqlServer, &orders, &fk, None).unwrap(),
            ["ALTER TABLE [orders] DROP CONSTRAINT [fk_orders_customer]"]
        );
        fk.on_update = Some("CASCADE".into());
        assert!(add_foreign_key(Dialect::Oracle, &orders, &fk, None).is_err());
        assert!(add_foreign_key(Dialect::DuckDb, &orders, &fk, None).is_err());
        assert!(add_foreign_key(Dialect::Sqlite, &orders, &fk, None).is_err());
        let plain = key(&["customer_id"], "customers", &["id"]);
        assert!(add_foreign_key(Dialect::BigQuery, &orders, &plain, None).unwrap()[0].ends_with("NOT ENFORCED"));
    }

    const ORDERS: &str = "CREATE TABLE orders (id INTEGER PRIMARY KEY, \
        customer_id INTEGER NOT NULL REFERENCES customers(id) ON DELETE CASCADE NOT NULL, \
        note TEXT DEFAULT 'a, (b)', \
        CONSTRAINT by_item FOREIGN KEY (item_id, \"kind\") REFERENCES items (id, kind));\n\
        CREATE INDEX orders_by_customer ON orders (customer_id);";

    #[test]
    fn sqlite_keys_come_out_of_the_create_table() {
        let (create, indexes) = split_ddl(ORDERS).unwrap();
        assert_eq!(indexes, ["CREATE INDEX orders_by_customer ON orders (customer_id)"]);
        assert_eq!(
            without_key(&create, &key(&["customer_id"], "customers", &["id"])).unwrap(),
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL NOT NULL, \
             note TEXT DEFAULT 'a, (b)', \
             CONSTRAINT by_item FOREIGN KEY (item_id, \"kind\") REFERENCES items (id, kind))"
        );
        assert_eq!(
            without_key(&create, &key(&["item_id", "kind"], "items", &["id", "kind"])).unwrap(),
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, \
             customer_id INTEGER NOT NULL REFERENCES customers(id) ON DELETE CASCADE NOT NULL, \
             note TEXT DEFAULT 'a, (b)')"
        );
        assert!(without_key(&create, &key(&["note"], "notes", &["id"])).is_err());
        assert_eq!(
            with_key("CREATE TABLE t (\n  a INT\n)", "FOREIGN KEY (a) REFERENCES u (id)").unwrap(),
            "CREATE TABLE t (\n  a INT,\n  FOREIGN KEY (a) REFERENCES u (id)\n)"
        );
    }

    /// The rebuild on a real SQLite database: rows, indexes and triggers
    /// survive, and the key is there, then gone.
    #[test]
    fn sqlite_rebuilds_tables_with_and_without_a_key() {
        let path = std::env::temp_dir().join(format!("tm-fk-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let url = format!("sqlite://{}", path.display());
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
        for sql in [
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)",
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, total INT)",
            "CREATE INDEX orders_by_customer ON orders (customer_id)",
            "CREATE TRIGGER orders_total BEFORE INSERT ON orders BEGIN SELECT 1; END",
            "CREATE VIEW totals AS SELECT customer_id, SUM(total) AS spent FROM orders GROUP BY customer_id",
            "INSERT INTO customers VALUES (1, 'Ada')",
            "INSERT INTO orders VALUES (1, 1, 10), (2, 1, 20)",
        ] {
            db.execute(sql).unwrap();
        }
        let orders = TableInfo::new("orders");
        let mut fk = key(&["customer_id"], "customers", &["id"]);
        fk.on_delete = Some("SET NULL".into());
        let columns = ["id".to_string(), "customer_id".into(), "total".into()];
        let apply = |add: bool| {
            let structure = db.structure(&orders).unwrap();
            let triggers: Vec<String> = structure.triggers.iter().filter_map(|t| t.definition.clone()).collect();
            let ddl = structure.ddl.unwrap();
            let rebuild = Rebuild { ddl: &ddl, columns: &columns, triggers: &triggers };
            let statements = if add {
                add_foreign_key(Dialect::Sqlite, &orders, &fk, Some(&rebuild))
            } else {
                drop_foreign_key(Dialect::Sqlite, &orders, &fk, Some(&rebuild))
            };
            db.execute_in_transaction(&statements.unwrap()).unwrap();
        };
        apply(true);
        let keys = db.foreign_keys(&orders).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!((keys[0].ref_table.name.as_str(), keys[0].on_delete.as_deref()), ("customers", Some("SET NULL")));
        apply(false);
        assert!(db.foreign_keys(&orders).unwrap().is_empty());
        let structure = db.structure(&orders).unwrap();
        assert_eq!(structure.indexes.iter().filter(|i| i.name == "orders_by_customer").count(), 1);
        assert_eq!(structure.triggers.len(), 1);
        let spent = db.execute("SELECT spent FROM totals").unwrap();
        assert_eq!(spent.rows, vec![vec![tm_core::Value::Int(30)]]);
        let _ = std::fs::remove_file(&path);
    }
}
