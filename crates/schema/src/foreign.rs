//! Foreign keys added to a table that exists, or dropped from it. Most
//! engines alter the constraint in place. SQLite can't: the table is made
//! again with the key in its `CREATE TABLE`, or out of it, as SQLite's
//! documentation describes: a new table, the rows copied into it, the old
//! one dropped, the new one renamed, its indexes and triggers made again.

use tm_core::{Dialect, ForeignKey, TableInfo};

use crate::{
    SchemaError,
    ddl::{Kind, Token, body, split_ddl, tokens},
    refuse,
};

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

/// What a key can say on an engine, past its columns and actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyFeatures {
    /// `MATCH FULL`.
    pub match_type: bool,
    /// `DEFERRABLE`, `INITIALLY DEFERRED`.
    pub deferrable: bool,
    /// Added `NOT VALID`, the rows there not checked, and validated later.
    pub not_valid: bool,
    pub comment: bool,
}

pub fn foreign_key_features(d: Dialect) -> KeyFeatures {
    match d {
        Dialect::Postgres => KeyFeatures { match_type: true, deferrable: true, not_valid: true, comment: true },
        _ => KeyFeatures::default(),
    }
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
        _ if alters_foreign_keys(d) => {
            let unchecked = if fk.not_valid { " NOT VALID" } else { "" };
            let mut statements = vec![format!("ALTER TABLE {} ADD {key}{unchecked}", d.qualified(table))];
            statements.extend(key_comment(d, table, fk, false)?);
            Ok(statements)
        }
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

pub(crate) fn no_ddl() -> SchemaError {
    SchemaError("SQLite makes the table again, from its CREATE TABLE, which wasn't read".into())
}

/// The statements that make the key `from` into `to`. PostgreSQL renames
/// a key, changes when it's checked, validates it and comments on it in
/// place; anything else is the key dropped and added again: on
/// PostgreSQL in one statement, on MySQL in one unless the name stays (it
/// refuses that), on SQLite by making the table again. None when nothing
/// changed.
pub fn alter_foreign_key(
    d: Dialect,
    table: &TableInfo,
    from: &ForeignKey,
    to: &ForeignKey,
    rebuild: Option<&Rebuild>,
) -> Result<Vec<String>, SchemaError> {
    let new_name = to.name.trim();
    // Checked again, rows that broke it would stop the change.
    let reshaped = shape(from) != shape(to) || (to.not_valid && !from.not_valid);
    let renamed = from.name != new_name;
    let t = d.qualified(table);
    let named = |name: &str| match name {
        "" => String::new(),
        name => format!("CONSTRAINT {} ", d.quote_ident(name)),
    };
    match d {
        Dialect::Postgres => {
            if new_name.is_empty() {
                return refuse("a foreign key needs a name");
            }
            if reshaped {
                let unchecked = if to.not_valid { " NOT VALID" } else { "" };
                let mut statements = vec![format!(
                    "ALTER TABLE {t} DROP CONSTRAINT {}, ADD {}{}{unchecked}",
                    d.quote_ident(&from.name),
                    named(new_name),
                    references(d, to)?
                )];
                statements.extend(key_comment(d, table, to, false)?);
                return Ok(statements);
            }
            let mut statements = Vec::new();
            if renamed {
                statements.push(format!(
                    "ALTER TABLE {t} RENAME CONSTRAINT {} TO {}",
                    d.quote_ident(&from.name),
                    d.quote_ident(new_name)
                ));
            }
            let key = d.quote_ident(new_name);
            if (from.deferrable, from.initially_deferred) != (to.deferrable, to.initially_deferred) {
                let when = match deferral(to)? {
                    Some(when) => when,
                    None => "NOT DEFERRABLE".into(),
                };
                statements.push(format!("ALTER TABLE {t} ALTER CONSTRAINT {key} {when}"));
            }
            if from.not_valid && !to.not_valid {
                statements.push(format!("ALTER TABLE {t} VALIDATE CONSTRAINT {key}"));
            }
            if comment(from) != comment(to) {
                statements.extend(key_comment(d, table, to, true)?);
            }
            Ok(statements)
        }
        _ if !reshaped && !renamed => Ok(vec![]),
        Dialect::Sqlite => {
            let rebuild = rebuild.ok_or_else(no_ddl)?;
            let (create, indexes) = split_ddl(rebuild.ddl)?;
            // SQLite reports no names: the one shown was made up, and stays
            // out of the table unless another is typed.
            let key = format!("{}{}", if renamed { named(new_name) } else { String::new() }, references(d, to)?);
            sqlite_rebuild(table, &with_key(&without_key(&create, from)?, &key)?, &indexes, rebuild)
        }
        Dialect::Mysql => {
            if new_name.is_empty() {
                return refuse("a foreign key needs a name");
            }
            let drop = format!("DROP FOREIGN KEY {}", d.quote_ident(&from.name));
            let add = format!("ADD {}{}", named(new_name), references(d, to)?);
            Ok(if renamed {
                vec![format!("ALTER TABLE {t} {drop}, {add}")]
            } else {
                vec![format!("ALTER TABLE {t} {drop}"), format!("ALTER TABLE {t} {add}")]
            })
        }
        _ => {
            let mut statements = drop_foreign_key(d, table, from, None)?;
            statements.extend(add_foreign_key(d, table, to, None)?);
            Ok(statements)
        }
    }
}

/// What makes a key what it is, past its name, when it's checked, and
/// its comment.
#[derive(PartialEq)]
struct Shape {
    columns: Vec<String>,
    ref_table: (Option<String>, String),
    ref_columns: Vec<String>,
    actions: [Option<String>; 2],
    match_type: Option<String>,
}

fn shape(fk: &ForeignKey) -> Shape {
    let action = |a: &Option<String>| {
        a.as_deref().map(|a| a.trim().to_ascii_uppercase()).filter(|a| !a.is_empty() && a != "NO ACTION")
    };
    Shape {
        columns: fk.columns.clone(),
        ref_table: (fk.ref_table.schema.clone(), fk.ref_table.name.clone()),
        ref_columns: fk.ref_columns.clone(),
        actions: [action(&fk.on_delete), action(&fk.on_update)],
        match_type: match_type(fk),
    }
}

fn match_type(fk: &ForeignKey) -> Option<String> {
    let m = fk.match_type.as_deref()?.trim().to_ascii_uppercase();
    (!m.is_empty() && m != "SIMPLE" && m != "NONE").then_some(m)
}

fn comment(fk: &ForeignKey) -> Option<&str> {
    fk.comment.as_deref().filter(|c| !c.trim().is_empty())
}

/// `DEFERRABLE INITIALLY DEFERRED`, `DEFERRABLE`, or nothing.
fn deferral(fk: &ForeignKey) -> Result<Option<String>, SchemaError> {
    match (fk.deferrable, fk.initially_deferred) {
        (false, true) => refuse("only a deferrable key can start deferred"),
        (false, false) => Ok(None),
        (true, deferred) => {
            let initially = if deferred { "INITIALLY DEFERRED" } else { "INITIALLY IMMEDIATE" };
            Ok(Some(format!("DEFERRABLE {initially}")))
        }
    }
}

/// `COMMENT ON CONSTRAINT`: the key's comment, or (`clearing`) none.
fn key_comment(d: Dialect, table: &TableInfo, fk: &ForeignKey, clearing: bool) -> Result<Vec<String>, SchemaError> {
    let text = match comment(fk) {
        Some(text) => d.quote_str(text),
        None if clearing => "NULL".into(),
        None => return Ok(vec![]),
    };
    if !foreign_key_features(d).comment {
        return refuse("this engine keeps no comments on keys");
    }
    if fk.name.trim().is_empty() {
        return refuse("name the key to comment on it");
    }
    Ok(vec![format!(
        "COMMENT ON CONSTRAINT {} ON {} IS {text}",
        d.quote_ident(fk.name.trim()),
        d.qualified(table)
    )])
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
    let f = foreign_key_features(d);
    if let Some(m) = match_type(fk) {
        if !f.match_type || m != "FULL" {
            return refuse(format!("this engine's keys have no MATCH {m}"));
        }
        key.push_str(" MATCH FULL");
    }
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
    if let Some(when) = deferral(fk)? {
        if !f.deferrable {
            return refuse("this engine's keys are checked at once, not deferred");
        }
        key.push_str(&format!(" {when}"));
    }
    if fk.not_valid && !f.not_valid {
        return refuse("this engine checks a key's rows as it's added");
    }
    if d == Dialect::BigQuery {
        key.push_str(" NOT ENFORCED");
    }
    Ok(key)
}

/// The rebuild: `create` (the edited `CREATE TABLE`) under a new name, the
/// rows copied, the old table dropped and the new one renamed, its indexes
/// and triggers made again (dropping a table drops them).
pub(crate) fn sqlite_rebuild(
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

/// `create` with `key` after its last column or constraint.
pub(crate) fn with_key(create: &str, key: &str) -> Result<String, SchemaError> {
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
            ..Default::default()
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

    #[test]
    fn postgres_keys_say_when_they_are_checked_and_change_in_place() {
        let orders = TableInfo { schema: Some("app".into()), ..TableInfo::new("orders") };
        let fk = ForeignKey {
            match_type: Some("full".into()),
            deferrable: true,
            initially_deferred: true,
            not_valid: true,
            comment: Some("Who ordered".into()),
            on_delete: Some("set null".into()),
            ..key(&["customer_id"], "customers", &["id"])
        };
        assert_eq!(
            add_foreign_key(Dialect::Postgres, &orders, &fk, None).unwrap(),
            [
                "ALTER TABLE \"app\".\"orders\" ADD CONSTRAINT \"fk_orders_customer\" FOREIGN KEY (\"customer_id\") \
                 REFERENCES \"customers\" (\"id\") MATCH FULL ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED NOT VALID",
                "COMMENT ON CONSTRAINT \"fk_orders_customer\" ON \"app\".\"orders\" IS 'Who ordered'",
            ]
        );
        // Renamed, checked at once, validated, its comment gone: in place.
        let to = ForeignKey {
            name: "orders_customer".into(),
            deferrable: false,
            initially_deferred: false,
            not_valid: false,
            comment: None,
            ..fk.clone()
        };
        assert_eq!(
            alter_foreign_key(Dialect::Postgres, &orders, &fk, &to, None).unwrap(),
            [
                "ALTER TABLE \"app\".\"orders\" RENAME CONSTRAINT \"fk_orders_customer\" TO \"orders_customer\"",
                "ALTER TABLE \"app\".\"orders\" ALTER CONSTRAINT \"orders_customer\" NOT DEFERRABLE",
                "ALTER TABLE \"app\".\"orders\" VALIDATE CONSTRAINT \"orders_customer\"",
                "COMMENT ON CONSTRAINT \"orders_customer\" ON \"app\".\"orders\" IS NULL",
            ]
        );
        assert!(alter_foreign_key(Dialect::Postgres, &orders, &fk, &fk, None).unwrap().is_empty());
        // Another action: dropped and added in one statement.
        let cascade = ForeignKey { on_delete: Some("CASCADE".into()), comment: None, ..to.clone() };
        assert_eq!(
            alter_foreign_key(Dialect::Postgres, &orders, &to, &cascade, None).unwrap(),
            ["ALTER TABLE \"app\".\"orders\" DROP CONSTRAINT \"orders_customer\", ADD CONSTRAINT \"orders_customer\" \
              FOREIGN KEY (\"customer_id\") REFERENCES \"customers\" (\"id\") MATCH FULL ON DELETE CASCADE"]
        );
        let loose = ForeignKey { initially_deferred: true, ..key(&["customer_id"], "customers", &["id"]) };
        assert!(add_foreign_key(Dialect::Postgres, &orders, &loose, None).is_err());
        assert!(add_foreign_key(Dialect::Mysql, &orders, &fk, None).is_err());
    }

    #[test]
    fn mysql_and_sqlite_keys_change_by_dropping_and_adding() {
        let orders = TableInfo::new("orders");
        let from = key(&["customer_id"], "customers", &["id"]);
        let to = ForeignKey { on_delete: Some("CASCADE".into()), ..from.clone() };
        // MySQL refuses one name dropped and added in one statement.
        assert_eq!(
            alter_foreign_key(Dialect::Mysql, &orders, &from, &to, None).unwrap(),
            [
                "ALTER TABLE `orders` DROP FOREIGN KEY `fk_orders_customer`",
                "ALTER TABLE `orders` ADD CONSTRAINT `fk_orders_customer` FOREIGN KEY (`customer_id`) REFERENCES \
                 `customers` (`id`) ON DELETE CASCADE",
            ]
        );
        let renamed = ForeignKey { name: "orders_customer".into(), ..to.clone() };
        assert_eq!(alter_foreign_key(Dialect::Mysql, &orders, &from, &renamed, None).unwrap().len(), 1);
        assert!(alter_foreign_key(Dialect::Mysql, &orders, &from, &from, None).unwrap().is_empty());

        let ddl = format!("{ORDERS};\nCREATE INDEX orders_by_customer ON orders (customer_id);");
        let columns = ["id".to_string(), "customer_id".into(), "total".into()];
        let rebuild = Rebuild { ddl: &ddl, columns: &columns, triggers: &[] };
        let from = ForeignKey { on_delete: Some("CASCADE".into()), ..key(&["customer_id"], "customers", &["id"]) };
        let to = ForeignKey { on_delete: Some("SET NULL".into()), ..from.clone() };
        let statements = alter_foreign_key(Dialect::Sqlite, &orders, &from, &to, Some(&rebuild)).unwrap();
        let create = &statements.iter().find(|s| s.starts_with("CREATE TABLE")).unwrap();
        assert!(create.contains("REFERENCES \"customers\" (\"id\") ON DELETE SET NULL"), "{create}");
        assert!(!create.contains("CASCADE") && !create.contains("fk_orders_customer"), "{create}");
    }

    /// Changed on a real server, when `TM_TEST_POSTGRES` holds its URL.
    #[test]
    fn keys_change_on_postgres() {
        let Ok(url) = std::env::var("TM_TEST_POSTGRES") else {
            return;
        };
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute("DROP TABLE IF EXISTS tm_fk_orders; DROP TABLE IF EXISTS tm_fk_people").unwrap();
        db.execute("CREATE TABLE tm_fk_people (id int PRIMARY KEY, code int, UNIQUE (id, code))").unwrap();
        db.execute("CREATE TABLE tm_fk_orders (id int PRIMARY KEY, person int, code int)").unwrap();
        let t = TableInfo { schema: Some("public".into()), ..TableInfo::new("tm_fk_orders") };
        let people = TableInfo { schema: Some("public".into()), ..TableInfo::new("tm_fk_people") };
        let fk = ForeignKey {
            name: "tm_fk".into(),
            columns: vec!["person".into(), "code".into()],
            ref_table: people,
            ref_columns: vec!["id".into(), "code".into()],
            match_type: Some("FULL".into()),
            deferrable: true,
            not_valid: true,
            comment: Some("Who".into()),
            ..Default::default()
        };
        db.execute_in_transaction(&add_foreign_key(Dialect::Postgres, &t, &fk, None).unwrap()).unwrap();
        let read = || db.foreign_keys(&t).unwrap().remove(0);
        let made = read();
        assert_eq!(made, fk, "read back as made");
        let to = ForeignKey { name: "tm_fk2".into(), initially_deferred: true, not_valid: false, ..made.clone() };
        let statements = alter_foreign_key(Dialect::Postgres, &t, &made, &to, None).unwrap();
        assert!(statements.iter().all(|s| !s.contains("DROP")), "{statements:?}");
        db.execute_in_transaction(&statements).unwrap();
        assert_eq!(read(), to);
        let to2 = ForeignKey { on_delete: Some("CASCADE".into()), match_type: None, ..to.clone() };
        db.execute_in_transaction(&alter_foreign_key(Dialect::Postgres, &t, &to, &to2, None).unwrap()).unwrap();
        assert_eq!(read(), to2);
        db.execute("DROP TABLE tm_fk_orders; DROP TABLE tm_fk_people").unwrap();
    }

    /// Changed on MySQL 8, when `TM_TEST_MYSQL` holds its URL.
    #[test]
    fn keys_change_on_mysql() {
        let Ok(url) = std::env::var("TM_TEST_MYSQL") else {
            return;
        };
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute("DROP TABLE IF EXISTS tm_fk_orders").unwrap();
        db.execute("DROP TABLE IF EXISTS tm_fk_people").unwrap();
        db.execute("CREATE TABLE tm_fk_people (id INT PRIMARY KEY, code INT, UNIQUE KEY (id, code))").unwrap();
        db.execute("CREATE TABLE tm_fk_orders (id INT PRIMARY KEY, person INT, code INT)").unwrap();
        let t = TableInfo::new("tm_fk_orders");
        let fk = ForeignKey { name: "tm_fk".into(), ..key(&["person"], "tm_fk_people", &["id"]) };
        db.execute(&add_foreign_key(Dialect::Mysql, &t, &fk, None).unwrap()[0]).unwrap();
        let made = db.foreign_keys(&t).unwrap().remove(0);
        let to = ForeignKey {
            columns: vec!["person".into(), "code".into()],
            ref_columns: vec!["id".into(), "code".into()],
            on_delete: Some("CASCADE".into()),
            ..made.clone()
        };
        for sql in alter_foreign_key(Dialect::Mysql, &t, &made, &to, None).unwrap() {
            db.execute(&sql).unwrap_or_else(|e| panic!("{e:#}\n{sql}"));
        }
        let now = db.foreign_keys(&t).unwrap().remove(0);
        assert_eq!((now.name.as_str(), now.columns.len(), now.on_delete.as_deref()), ("tm_fk", 2, Some("CASCADE")));
        db.execute("DROP TABLE tm_fk_orders").unwrap();
        db.execute("DROP TABLE tm_fk_people").unwrap();
    }
}
