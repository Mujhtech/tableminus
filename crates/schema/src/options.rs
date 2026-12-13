//! A table's own settings ([`TableOptions`]): written into its CREATE
//! TABLE, and changed. PostgreSQL's persistence, tablespace, storage
//! parameters and comment; MySQL's engine, character set and collation,
//! row format, next AUTO_INCREMENT and comment; SQLite's STRICT and
//! WITHOUT ROWID, by making the table again.

use tm_core::{Dialect, TableInfo, TableOptions, create_table_end};

use crate::{
    ColumnDef, SchemaError, create_table,
    ddl::split_ddl,
    foreign::{Rebuild, no_ddl, sqlite_rebuild},
    index::{param_name, params_sql},
    refuse,
};

/// What of [`TableOptions`] an engine has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableFeatures {
    pub comment: bool,
    pub unlogged: bool,
    pub tablespace: bool,
    pub params: bool,
    pub engine: bool,
    pub charset: bool,
    pub row_format: bool,
    pub auto_increment: bool,
    pub strict: bool,
    pub without_rowid: bool,
}

impl TableFeatures {
    /// Whether there's anything to set.
    pub fn any(&self) -> bool {
        *self != Self::default()
    }
}

/// MySQL's row formats.
pub const ROW_FORMATS: [&str; 4] = ["Dynamic", "Compact", "Compressed", "Redundant"];

pub fn table_features(d: Dialect) -> TableFeatures {
    match d {
        Dialect::Postgres => {
            TableFeatures { comment: true, unlogged: true, tablespace: true, params: true, ..Default::default() }
        }
        Dialect::Mysql => TableFeatures {
            comment: true,
            engine: true,
            charset: true,
            row_format: true,
            auto_increment: true,
            ..Default::default()
        },
        Dialect::Sqlite => TableFeatures { strict: true, without_rowid: true, ..Default::default() },
        _ => TableFeatures::default(),
    }
}

fn text(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

/// A MySQL name in a table option (`InnoDB`, `utf8mb4_0900_ai_ci`).
fn word(what: &str, value: &str) -> Result<String, SchemaError> {
    match value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        true => Ok(value.to_string()),
        false => refuse(format!("`{value}` isn't a {what}")),
    }
}

/// CREATE TABLE with `options`, then what sets the rest (a comment).
pub fn create_table_with(
    d: Dialect,
    table: &TableInfo,
    columns: &[ColumnDef],
    options: &TableOptions,
) -> Result<Vec<String>, SchemaError> {
    let mut create = create_table(d, table, columns)?;
    let mut after = Vec::new();
    let f = table_features(d);
    match d {
        Dialect::Postgres => {
            if options.unlogged {
                create = create.replacen("CREATE TABLE", "CREATE UNLOGGED TABLE", 1);
            }
            if !options.params.is_empty() {
                create.push_str(&format!("\nWITH ({})", params_sql(&options.params)?.join(", ")));
            }
            if let Some(tablespace) = text(&options.tablespace) {
                create.push_str(&format!("\nTABLESPACE {}", d.quote_ident(tablespace)));
            }
            if let Some(comment) = text(&options.comment) {
                after.push(format!("COMMENT ON TABLE {} IS {}", d.qualified(table), d.quote_str(comment)));
            }
        }
        Dialect::Mysql => {
            let set = mysql_options(d, &TableOptions::default(), options)?;
            if !set.is_empty() {
                create.push_str(&format!(" {}", set.join(" ")));
            }
        }
        Dialect::Sqlite if f.strict => {
            if options.without_rowid && !columns.iter().any(|c| c.primary_key) {
                return refuse("a table WITHOUT ROWID needs a primary key");
            }
            create.push_str(&sqlite_tail(options));
        }
        _ => {}
    }
    let mut statements = vec![create];
    statements.extend(after);
    Ok(statements)
}

/// ` STRICT, WITHOUT ROWID`, as far as they're set.
fn sqlite_tail(options: &TableOptions) -> String {
    let words: Vec<&str> =
        [(options.strict, "STRICT"), (options.without_rowid, "WITHOUT ROWID")].iter().filter(|(on, _)| *on).map(|(_, w)| *w).collect();
    match words.is_empty() {
        true => String::new(),
        false => format!(" {}", words.join(", ")),
    }
}

/// MySQL's table options that differ from `from`'s, as written after the
/// columns or in ALTER TABLE.
fn mysql_options(d: Dialect, from: &TableOptions, to: &TableOptions) -> Result<Vec<String>, SchemaError> {
    let mut set = Vec::new();
    if let Some(engine) = text(&to.engine).filter(|e| Some(*e) != text(&from.engine)) {
        set.push(format!("ENGINE={}", word("storage engine", engine)?));
    }
    let charset_changed = text(&to.charset) != text(&from.charset);
    let collation_changed = text(&to.collation) != text(&from.collation);
    if charset_changed || collation_changed {
        if let Some(charset) = text(&to.charset) {
            set.push(format!("DEFAULT CHARSET={}", word("character set", charset)?));
        }
        if let Some(collation) = text(&to.collation) {
            set.push(format!("COLLATE={}", word("collation", collation)?));
        }
    }
    if let Some(format) = text(&to.row_format).filter(|f| !f.eq_ignore_ascii_case(text(&from.row_format).unwrap_or(""))) {
        set.push(format!("ROW_FORMAT={}", word("row format", &format.to_ascii_uppercase())?));
    }
    if let Some(next) = to.auto_increment.filter(|n| Some(*n) != from.auto_increment) {
        set.push(format!("AUTO_INCREMENT={next}"));
    }
    if text(&to.comment) != text(&from.comment) {
        set.push(format!("COMMENT={}", d.quote_str(text(&to.comment).unwrap_or(""))));
    }
    Ok(set)
}

/// What changes the table's settings from `from` to `to`; nothing when
/// they're the same. SQLite makes the table again, from `rebuild`.
pub fn alter_table_options(
    d: Dialect,
    table: &TableInfo,
    from: &TableOptions,
    to: &TableOptions,
    rebuild: Option<&Rebuild>,
) -> Result<Vec<String>, SchemaError> {
    let t = d.qualified(table);
    let mut out = Vec::new();
    match d {
        Dialect::Postgres => {
            if from.unlogged != to.unlogged {
                out.push(format!("ALTER TABLE {t} SET {}", if to.unlogged { "UNLOGGED" } else { "LOGGED" }));
            }
            if text(&from.tablespace) != text(&to.tablespace) {
                let place = text(&to.tablespace).unwrap_or("pg_default");
                out.push(format!("ALTER TABLE {t} SET TABLESPACE {}", d.quote_ident(place)));
            }
            let (before, after) = (params_sql(&from.params)?, params_sql(&to.params)?);
            let gone: Vec<&str> = (from.params.iter())
                .map(|p| param_name(p))
                .filter(|name| !to.params.iter().any(|p| param_name(p) == *name))
                .collect();
            if !gone.is_empty() {
                out.push(format!("ALTER TABLE {t} RESET ({})", gone.join(", ")));
            }
            let set: Vec<&str> = after.iter().filter(|p| !before.contains(p)).map(String::as_str).collect();
            if !set.is_empty() {
                out.push(format!("ALTER TABLE {t} SET ({})", set.join(", ")));
            }
            if text(&from.comment) != text(&to.comment) {
                let comment = text(&to.comment).map(|c| d.quote_str(c)).unwrap_or_else(|| "NULL".into());
                out.push(format!("COMMENT ON TABLE {t} IS {comment}"));
            }
        }
        Dialect::Mysql => {
            let set = mysql_options(d, from, to)?;
            if !set.is_empty() {
                out.push(format!("ALTER TABLE {t} {}", set.join(", ")));
            }
        }
        Dialect::Sqlite => {
            if (from.strict, from.without_rowid) == (to.strict, to.without_rowid) {
                return Ok(out);
            }
            let rebuild = rebuild.ok_or_else(no_ddl)?;
            let (create, indexes) = split_ddl(rebuild.ddl)?;
            let end = create_table_end(&create).ok_or_else(|| SchemaError("the CREATE TABLE has no columns".into()))?;
            let create = format!("{}{}", &create[..end], sqlite_tail(to));
            return sqlite_rebuild(table, &create, &indexes, rebuild);
        }
        _ if from == to => {}
        _ => return refuse("this engine's tables have no settings to change here"),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str, primary_key: bool) -> ColumnDef {
        ColumnDef { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() }
    }

    #[test]
    fn a_new_table_says_how_it_is_kept() {
        let table = TableInfo { schema: Some("app".into()), ..TableInfo::new("events") };
        let columns = [column("id", "bigint", true), column("body", "text", false)];
        let options = TableOptions {
            unlogged: true,
            params: vec!["fillfactor=70".into(), "autovacuum_enabled=false".into()],
            tablespace: Some("fast".into()),
            comment: Some("What happened".into()),
            ..Default::default()
        };
        let statements = create_table_with(Dialect::Postgres, &table, &columns, &options).unwrap();
        assert!(statements[0].starts_with("CREATE UNLOGGED TABLE \"app\".\"events\" (\n"), "{}", statements[0]);
        assert!(statements[0].ends_with(")\nWITH (fillfactor = 70, autovacuum_enabled = false)\nTABLESPACE \"fast\""));
        assert_eq!(statements[1], "COMMENT ON TABLE \"app\".\"events\" IS 'What happened'");

        let options = TableOptions {
            engine: Some("InnoDB".into()),
            charset: Some("utf8mb4".into()),
            collation: Some("utf8mb4_bin".into()),
            row_format: Some("Dynamic".into()),
            auto_increment: Some(1000),
            comment: Some("It's what happened".into()),
            ..Default::default()
        };
        let mysql = create_table_with(Dialect::Mysql, &TableInfo::new("events"), &columns, &options).unwrap();
        assert!(
            mysql[0].ends_with(
                ") ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC AUTO_INCREMENT=1000 \
                 COMMENT='It''s what happened'"
            ),
            "{}",
            mysql[0]
        );
        let bad = TableOptions { engine: Some("InnoDB; DROP".into()), ..Default::default() };
        assert!(create_table_with(Dialect::Mysql, &TableInfo::new("events"), &columns, &bad).is_err());

        let sqlite = TableOptions { strict: true, without_rowid: true, ..Default::default() };
        let made = create_table_with(Dialect::Sqlite, &TableInfo::new("events"), &columns, &sqlite).unwrap();
        assert!(made[0].ends_with(") STRICT, WITHOUT ROWID"), "{}", made[0]);
        let keyless = [column("body", "text", false)];
        assert!(create_table_with(Dialect::Sqlite, &TableInfo::new("events"), &keyless, &sqlite).is_err());
        // Nothing set: as before.
        let plain = create_table_with(Dialect::Postgres, &table, &columns, &TableOptions::default()).unwrap();
        assert_eq!(plain, [create_table(Dialect::Postgres, &table, &columns).unwrap()]);
    }

    #[test]
    fn settings_change_in_place() {
        let table = TableInfo { schema: Some("app".into()), ..TableInfo::new("events") };
        let from = TableOptions {
            params: vec!["fillfactor=70".into(), "autovacuum_enabled=false".into()],
            comment: Some("Old".into()),
            ..Default::default()
        };
        let to = TableOptions {
            unlogged: true,
            tablespace: Some("fast".into()),
            params: vec!["fillfactor=80".into()],
            ..Default::default()
        };
        assert_eq!(
            alter_table_options(Dialect::Postgres, &table, &from, &to, None).unwrap(),
            [
                "ALTER TABLE \"app\".\"events\" SET UNLOGGED",
                "ALTER TABLE \"app\".\"events\" SET TABLESPACE \"fast\"",
                "ALTER TABLE \"app\".\"events\" RESET (autovacuum_enabled)",
                "ALTER TABLE \"app\".\"events\" SET (fillfactor = 80)",
                "COMMENT ON TABLE \"app\".\"events\" IS NULL",
            ]
        );
        let back = TableOptions { tablespace: None, ..to.clone() };
        assert_eq!(
            alter_table_options(Dialect::Postgres, &table, &to, &back, None).unwrap(),
            ["ALTER TABLE \"app\".\"events\" SET TABLESPACE \"pg_default\""]
        );
        assert!(alter_table_options(Dialect::Postgres, &table, &to, &to, None).unwrap().is_empty());

        let read = TableOptions {
            engine: Some("InnoDB".into()),
            charset: Some("utf8mb4".into()),
            collation: Some("utf8mb4_0900_ai_ci".into()),
            row_format: Some("Dynamic".into()),
            auto_increment: Some(4),
            ..Default::default()
        };
        let mysql = TableInfo::new("events");
        let to = TableOptions { collation: Some("utf8mb4_bin".into()), comment: Some("Log".into()), ..read.clone() };
        assert_eq!(
            alter_table_options(Dialect::Mysql, &mysql, &read, &to, None).unwrap(),
            ["ALTER TABLE `events` DEFAULT CHARSET=utf8mb4, COLLATE=utf8mb4_bin, COMMENT='Log'"]
        );
        // The row format as written (DYNAMIC) is the one read (Dynamic).
        let same = TableOptions { row_format: Some("DYNAMIC".into()), ..read.clone() };
        assert!(alter_table_options(Dialect::Mysql, &mysql, &read, &same, None).unwrap().is_empty());
    }

    #[test]
    fn sqlite_makes_the_table_again_for_its_settings() {
        let ddl = "CREATE TABLE \"notes\" (id INTEGER PRIMARY KEY, body TEXT CHECK (length(body) > 0)) STRICT;\n\
                   CREATE INDEX notes_body ON notes (body);";
        let columns = ["id".to_string(), "body".into()];
        let rebuild = Rebuild { ddl, columns: &columns, triggers: &[] };
        let from = tm_core::sqlite_options(ddl);
        assert!(from.strict && !from.without_rowid);
        let to = TableOptions { strict: false, without_rowid: true, ..Default::default() };
        let statements =
            alter_table_options(Dialect::Sqlite, &TableInfo::new("notes"), &from, &to, Some(&rebuild)).unwrap();
        assert!(statements[0].ends_with("(id INTEGER PRIMARY KEY, body TEXT CHECK (length(body) > 0)) WITHOUT ROWID"), "{}", statements[0]);
        assert!(statements.iter().any(|s| s.starts_with("CREATE INDEX notes_body")));
        assert!(alter_table_options(Dialect::Sqlite, &TableInfo::new("notes"), &from, &from, None).unwrap().is_empty());
    }

    #[test]
    fn sqlite_tables_turn_strict_and_back() {
        let path = std::env::temp_dir().join(format!("tm-options-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&format!("sqlite://{}", path.display())).unwrap())
            .unwrap();
        db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT); CREATE INDEX notes_body ON notes (body)").unwrap();
        db.execute("INSERT INTO notes (body) VALUES ('a'), ('b')").unwrap();
        let table = TableInfo::new("notes");
        let change = |to: &TableOptions| {
            let ddl = db.ddl(&table).unwrap().unwrap();
            let columns: Vec<String> = db.columns(&table).unwrap().into_iter().map(|c| c.name).collect();
            let rebuild = Rebuild { ddl: &ddl, columns: &columns, triggers: &[] };
            let from = db.table_options(&table).unwrap();
            let statements = alter_table_options(Dialect::Sqlite, &table, &from, to, Some(&rebuild)).unwrap();
            db.execute_in_transaction(&statements).unwrap();
            assert_eq!(&db.table_options(&table).unwrap(), to);
            assert_eq!(db.count(&table, None).unwrap(), 2);
        };
        change(&TableOptions { strict: true, ..Default::default() });
        change(&TableOptions { strict: true, without_rowid: true, ..Default::default() });
        change(&TableOptions::default());
        assert!(db.ddl(&table).unwrap().unwrap().contains("CREATE INDEX notes_body"));
        drop(db);
        let _ = std::fs::remove_file(&path);
    }

    /// Set and changed on a real server, when `TM_TEST_POSTGRES` holds its URL.
    #[test]
    fn settings_on_postgres() {
        let Ok(url) = std::env::var("TM_TEST_POSTGRES") else {
            return;
        };
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute("DROP TABLE IF EXISTS tm_options").unwrap();
        let table = TableInfo { schema: Some("public".into()), ..TableInfo::new("tm_options") };
        let options = TableOptions {
            unlogged: true,
            params: vec!["fillfactor=70".into()],
            comment: Some("Scratch".into()),
            ..Default::default()
        };
        let columns = [column("id", "bigint", true)];
        db.execute_in_transaction(&create_table_with(Dialect::Postgres, &table, &columns, &options).unwrap()).unwrap();
        assert_eq!(db.table_options(&table).unwrap(), options);
        let ddl = db.ddl(&table).unwrap().unwrap();
        assert!(ddl.starts_with("CREATE UNLOGGED TABLE") && ddl.contains("WITH (fillfactor=70)"), "{ddl}");
        assert!(ddl.ends_with("COMMENT ON TABLE \"public\".\"tm_options\" IS 'Scratch';"), "{ddl}");
        let to = TableOptions { unlogged: false, params: vec!["autovacuum_enabled=false".into()], ..Default::default() };
        db.execute_in_transaction(&alter_table_options(Dialect::Postgres, &table, &options, &to, None).unwrap()).unwrap();
        assert_eq!(db.table_options(&table).unwrap(), to);
        db.execute("DROP TABLE tm_options").unwrap();
    }

    /// Set and changed on MySQL, when `TM_TEST_MYSQL` holds its URL.
    #[test]
    fn settings_on_mysql() {
        let Ok(url) = std::env::var("TM_TEST_MYSQL") else {
            return;
        };
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute("DROP TABLE IF EXISTS tm_options").unwrap();
        let table = TableInfo::new("tm_options");
        let options = TableOptions {
            engine: Some("InnoDB".into()),
            charset: Some("utf8mb4".into()),
            collation: Some("utf8mb4_bin".into()),
            auto_increment: Some(500),
            comment: Some("It's scratch".into()),
            ..Default::default()
        };
        let columns = [ColumnDef { extra: Some("AUTO_INCREMENT".into()), ..column("id", "bigint", true) }];
        for sql in create_table_with(Dialect::Mysql, &table, &columns, &options).unwrap() {
            db.execute(&sql).unwrap_or_else(|e| panic!("{e:#}\n{sql}"));
        }
        let read = db.table_options(&table).unwrap();
        assert_eq!(read, TableOptions { row_format: read.row_format.clone(), ..options.clone() });
        let choices = db.table_choices().unwrap();
        assert!(choices.engines.contains(&"InnoDB".to_string()) && choices.collations.len() > 50);
        let to = TableOptions { collation: Some("utf8mb4_0900_ai_ci".into()), auto_increment: Some(900), comment: None, ..read.clone() };
        for sql in alter_table_options(Dialect::Mysql, &table, &read, &to, None).unwrap() {
            db.execute(&sql).unwrap_or_else(|e| panic!("{e:#}\n{sql}"));
        }
        assert_eq!(db.table_options(&table).unwrap(), to);
        db.execute("DROP TABLE tm_options").unwrap();
    }
}
