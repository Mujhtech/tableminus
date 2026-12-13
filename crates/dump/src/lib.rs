//! Backups: dump a database to an SQL file and restore one.
//!
//! [`dump`] works through any SQL driver: sequences and routines, tables in
//! foreign-key order, their rows as batched INSERTs, then triggers and
//! views. [`native_dump`] / [`native_restore`] build the engine's own tool
//! invocation (`pg_dump`, `mysqldump`, `sqlite3`) when it's installed, which
//! is faster and knows every object type.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, bail};
use tm_core::{ConnectionConfig, Database, Dialect, Driver, ObjectKind, TableInfo, TableKind, Value};

/// Rows read per page and written per INSERT.
const PAGE: usize = 1000;
const ROWS_PER_INSERT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DumpOptions {
    pub structure: bool,
    pub data: bool,
    /// `DROP … IF EXISTS` before each `CREATE`.
    pub drop_first: bool,
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self {
            structure: true,
            data: true,
            drop_first: false,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub tables: usize,
    pub rows: u64,
    pub statements: usize,
}

/// Engines whose rows can't round-trip through the grid's values.
pub fn can_dump(dialect: Dialect) -> Result<()> {
    match dialect {
        Dialect::Mongo => bail!("use mongodump for MongoDB: documents don't survive as SQL"),
        Dialect::Redis => bail!("use redis-cli --rdb (or BGSAVE) for Redis"),
        Dialect::Cassandra => bail!("use cqlsh COPY or nodetool snapshot for Cassandra: collections don't survive as text"),
        _ => Ok(()),
    }
}

/// How a statement ends in the file, so [`restore`] (and the engine's own
/// client) splits it back correctly.
fn terminator(dialect: Dialect, statement: &str) -> &'static str {
    let upper = statement.trim_start().to_ascii_uppercase();
    let is_block = upper.starts_with("CREATE")
        && ["PROCEDURE", "FUNCTION", "TRIGGER", "PACKAGE", "TYPE BODY"]
            .iter()
            .any(|w| upper.split_whitespace().take(6).any(|word| word == *w));
    match dialect {
        Dialect::Oracle if is_block => "\n/\n",
        Dialect::SqlServer => "\nGO\n",
        _ => ";\n",
    }
}

struct Writer<'a, W: Write> {
    out: &'a mut W,
    dialect: Dialect,
    statements: usize,
}

impl<W: Write> Writer<'_, W> {
    fn statement(&mut self, text: &str) -> Result<()> {
        let mut text = text.trim().trim_end_matches(';').trim_end();
        if self.dialect == Dialect::Oracle && terminator(self.dialect, text) == "\n/\n" && !text.ends_with(';') {
            // PL/SQL keeps its final `;`.
            text = text.trim_end();
            write!(self.out, "{text};{}", terminator(self.dialect, text))?;
        } else {
            write!(self.out, "{text}{}", terminator(self.dialect, text))?;
        }
        self.statements += 1;
        Ok(())
    }

    fn comment(&mut self, text: &str) -> Result<()> {
        writeln!(self.out, "\n-- {text}")?;
        Ok(())
    }
}

/// Tables so that each comes after the tables its foreign keys reference
/// (cycles keep their original order).
fn foreign_key_order(db: &dyn Database, tables: &[TableInfo]) -> Vec<TableInfo> {
    let deps: Vec<Vec<usize>> = tables
        .iter()
        .map(|table| {
            db.foreign_keys(table)
                .unwrap_or_default()
                .iter()
                .filter_map(|key| {
                    tables
                        .iter()
                        .position(|t| t.name == key.ref_table.name && (key.ref_table.schema.is_none() || t.schema == key.ref_table.schema))
                })
                .collect()
        })
        .collect();
    let mut done = vec![false; tables.len()];
    let mut order = Vec::new();
    for _ in 0..tables.len() {
        let mut progressed = false;
        for ix in 0..tables.len() {
            if !done[ix] && deps[ix].iter().all(|&d| done[d] || d == ix) {
                done[ix] = true;
                order.push(tables[ix].clone());
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    order.extend(tables.iter().zip(&done).filter(|(_, d)| !**d).map(|(t, _)| t.clone()));
    order
}

/// Write `tables` (and the database's routines, sequences, triggers and
/// views when `structure` is on) to `out`. `progress` hears each step.
pub fn dump(
    db: &dyn Database,
    tables: &[TableInfo],
    options: DumpOptions,
    out: &mut impl Write,
    mut progress: impl FnMut(&str),
) -> Result<Summary> {
    let d = db.dialect();
    can_dump(d)?;
    let mut w = Writer {
        out,
        dialect: d,
        statements: 0,
    };
    let mut summary = Summary::default();
    writeln!(w.out, "-- TableMinus dump ({d:?})")?;

    let (views, base): (Vec<TableInfo>, Vec<TableInfo>) =
        tables.iter().cloned().partition(|t| t.kind == TableKind::View);
    let base = foreign_key_order(db, &base);

    if options.structure {
        let objects = db.objects().unwrap_or_default();
        // Types first: tables' columns may be of them.
        for kind in [ObjectKind::Type, ObjectKind::Sequence, ObjectKind::Function, ObjectKind::Procedure] {
            for object in objects.iter().filter(|o| o.kind == kind) {
                progress(&format!("{} {}", kind.label(), object.display_name()));
                if let Some(definition) = db.object_definition(object)? {
                    w.comment(&format!("{} {}", kind.label(), object.display_name()))?;
                    w.statement(&definition)?;
                    if kind == ObjectKind::Sequence && d == Dialect::Postgres {
                        sequence_position(db, object, &mut w)?;
                    }
                }
            }
        }
        for table in &base {
            progress(&format!("Structure of {}", table.display_name()));
            let Some(ddl) = db.ddl(table)? else {
                continue;
            };
            w.comment(&format!("Table {}", table.display_name()))?;
            if options.drop_first {
                w.statement(&format!("DROP TABLE IF EXISTS {}", d.qualified(table)))?;
            }
            for statement in split_ddl(d, &ddl) {
                w.statement(&statement)?;
            }
        }
    }

    if options.data {
        for table in &base {
            progress(&format!("Rows of {}", table.display_name()));
            summary.rows += dump_rows(db, table, &mut w)?;
            summary.tables += 1;
        }
    }

    if options.structure {
        for table in &base {
            for trigger in db.triggers(table).unwrap_or_default() {
                if let Some(definition) = trigger.definition {
                    w.comment(&format!("Trigger {} on {}", trigger.name, table.display_name()))?;
                    w.statement(&definition)?;
                }
            }
        }
        for view in &views {
            progress(&format!("View {}", view.display_name()));
            if let Some(ddl) = db.ddl(view)? {
                w.comment(&format!("View {}", view.display_name()))?;
                if options.drop_first {
                    w.statement(&format!("DROP VIEW IF EXISTS {}", d.qualified(view)))?;
                }
                w.statement(&ddl)?;
            }
        }
    }
    summary.statements = w.statements;
    w.out.flush()?;
    Ok(summary)
}

/// A DDL string can hold several statements (a table and its indexes).
fn split_ddl(dialect: Dialect, ddl: &str) -> Vec<String> {
    tm_sql::split(ddl, dialect).into_iter().map(|r| ddl[r].to_string()).collect()
}

/// Postgres sequences: carry on from where the source was.
fn sequence_position<W: Write>(db: &dyn Database, object: &tm_core::ObjectInfo, w: &mut Writer<W>) -> Result<()> {
    let name = Dialect::Postgres.qualified(&TableInfo {
        schema: object.schema.clone(),
        ..TableInfo::new(object.name.clone())
    });
    let result = db.execute(&format!("SELECT last_value, is_called FROM {name}"))?;
    if let Some(row) = result.rows.first() {
        let called = matches!(row.get(1), Some(Value::Bool(true)) | Some(Value::Text(_)) if row[1].to_string() != "f");
        w.statement(&format!(
            "SELECT setval({}, {}, {called})",
            Dialect::Postgres.quote_str(&name),
            row[0]
        ))?;
    }
    Ok(())
}

fn dump_rows<W: Write>(db: &dyn Database, table: &TableInfo, w: &mut Writer<W>) -> Result<u64> {
    let d = w.dialect;
    let columns = db.columns(table)?;
    let order = columns.iter().find(|c| c.primary_key).map(|c| (c.name.as_str(), true));
    let identity = d == Dialect::SqlServer && columns.iter().any(|c| c.data_type.contains("IDENTITY"));
    let qualified = d.qualified(table);
    let mut written = 0u64;
    let mut header_done = false;
    tm_core::read_pages(db, table, None, order, PAGE, &mut |page| {
        if page.rows.is_empty() {
            return Ok(false);
        }
        if !header_done {
            w.comment(&format!("Rows of {}", table.display_name()))?;
            if identity {
                w.statement(&format!("SET IDENTITY_INSERT {qualified} ON"))?;
            }
            header_done = true;
        }
        let names = page.columns.iter().map(|c| d.quote_ident(c)).collect::<Vec<_>>().join(", ");
        let per_insert = if matches!(d, Dialect::Oracle) { 1 } else { ROWS_PER_INSERT };
        for chunk in page.rows.chunks(per_insert) {
            let tuples: Vec<String> = chunk
                .iter()
                .map(|row| format!("({})", row.iter().map(|v| d.literal(v)).collect::<Vec<_>>().join(", ")))
                .collect();
            w.statement(&format!("INSERT INTO {qualified} ({names}) VALUES {}", tuples.join(",\n  ")))?;
        }
        written += page.rows.len() as u64;
        Ok(true)
    })?;
    if identity && header_done {
        w.statement(&format!("SET IDENTITY_INSERT {qualified} OFF"))?;
    }
    Ok(written)
}

/// Run every statement of an SQL file, in order, stopping at the first
/// error. With `transaction`, all of them apply or none do (DDL commits on
/// its own in MySQL and Oracle, so there it only covers the data).
pub fn restore(db: &dyn Database, sql: &str, transaction: bool, mut progress: impl FnMut(usize, usize)) -> Result<u64> {
    let statements = restore_statements(sql, db.dialect(), transaction);
    if transaction {
        progress(0, statements.len());
        let n = db.execute_in_transaction(&statements)?;
        progress(statements.len(), statements.len());
        return Ok(n);
    }
    let mut affected = 0;
    for (ix, statement) in statements.iter().enumerate() {
        progress(ix, statements.len());
        let result = db.execute(statement).with_context(|| {
            let preview: String = statement.chars().take(200).collect();
            format!("statement {} of {}: {preview}", ix + 1, statements.len())
        })?;
        affected += result.affected.unwrap_or(0);
    }
    progress(statements.len(), statements.len());
    Ok(affected)
}

/// The statements [`restore`] runs from `sql`. In a `transaction` of its
/// own, the file's transaction statements (`BEGIN TRANSACTION;`, `COMMIT;`,
/// as `sqlite3 .dump` writes) go: the engine would refuse them nested. A
/// `BEGIN … END` inside a trigger or function is part of a longer
/// statement and stays.
pub fn restore_statements(sql: &str, dialect: Dialect, transaction: bool) -> Vec<String> {
    fn controls(statement: &str) -> bool {
        let text = statement.trim().trim_end_matches(';').to_ascii_uppercase();
        let words: Vec<&str> = text.split_whitespace().collect();
        let tail_ok = |rest: &[&str]| match rest {
            [] => true,
            [word] => matches!(*word, "TRANSACTION" | "WORK" | "TRAN"),
            _ => false,
        };
        match words.as_slice() {
            ["BEGIN", "DEFERRED" | "IMMEDIATE" | "EXCLUSIVE", rest @ ..] => tail_ok(rest),
            ["BEGIN" | "COMMIT" | "END", rest @ ..] => tail_ok(rest),
            ["START", "TRANSACTION"] => true,
            _ => false,
        }
    }
    tm_sql::batches(sql, dialect)
        .into_iter()
        .map(|r| sql[r].to_string())
        .filter(|statement| !(transaction && controls(statement)))
        .collect()
}

/// The engine's own dump tool, if it is installed.
pub fn native_tool(driver: Driver) -> Option<PathBuf> {
    let name = match driver {
        Driver::Postgres | Driver::Cockroach => "pg_dump",
        Driver::Mysql => "mysqldump",
        Driver::Sqlite => "sqlite3",
        _ => return None,
    };
    find_in_path(name)
}

/// Searches PATH, then where each system's installers put the tools (apps
/// started from Finder or a desktop launcher don't get the shell's PATH).
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    tm_core::process::find_program(name, tool_dirs())
}

/// Homebrew's and Postgres.app's folders on macOS; PostgreSQL's and MySQL's
/// own on Windows and Linux, the newest version first (a newer `pg_dump`
/// reads an older server, not the reverse).
fn tool_dirs() -> Vec<PathBuf> {
    use tm_core::process::{program_files, versioned_dirs};
    let bin = |dirs: Vec<PathBuf>| dirs.into_iter().map(|dir| dir.join("bin"));
    if cfg!(target_os = "macos") {
        [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/opt/homebrew/opt/libpq/bin",
            "/opt/homebrew/opt/mysql-client/bin",
            "/Applications/Postgres.app/Contents/Versions/latest/bin",
        ]
        .map(PathBuf::from)
        .into()
    } else if cfg!(windows) {
        let programs = program_files();
        let mut dirs: Vec<PathBuf> = bin(versioned_dirs(&programs.join("PostgreSQL"), "")).collect();
        dirs.extend(bin(versioned_dirs(&programs.join("MySQL"), "MySQL Server ")));
        dirs
    } else {
        let mut dirs: Vec<PathBuf> = ["/usr/local/bin", "/snap/bin"].map(PathBuf::from).into();
        // Debian and Ubuntu, then Fedora and Red Hat (PostgreSQL's own packages).
        dirs.extend(bin(versioned_dirs(Path::new("/usr/lib/postgresql"), "")));
        dirs.extend(bin(versioned_dirs(Path::new("/usr"), "pgsql-")));
        dirs
    }
}

/// `pg_dump` / `mysqldump` / `sqlite3 .dump` writing to `file`. Passwords go
/// through the environment, never the command line.
pub fn native_dump(config: &ConnectionConfig, tool: &Path, file: &Path) -> Result<Command> {
    let mut command = tm_core::process::command(tool);
    match config.driver {
        Driver::Postgres | Driver::Cockroach => {
            command
                .args(["--no-owner", "--no-privileges", "--format=plain", "--file"])
                .arg(file)
                .args(["--host", host(config), "--port", &port(config).to_string()]);
            if !config.user.is_empty() {
                command.args(["--username", &config.user]);
            }
            if !config.password.is_empty() {
                command.env("PGPASSWORD", &config.password);
            }
            if !config.option("sslmode").is_empty() {
                command.env("PGSSLMODE", config.option("sslmode"));
            }
            command.arg(&config.database);
        }
        Driver::Mysql => {
            command
                .args(["--single-transaction", "--routines", "--triggers", "--result-file"])
                .arg(file)
                .args(["--host", host(config), "--port", &port(config).to_string()]);
            if !config.user.is_empty() {
                command.args(["--user", &config.user]);
            }
            if !config.password.is_empty() {
                command.env("MYSQL_PWD", &config.password);
            }
            command.arg(&config.database);
        }
        Driver::Sqlite => {
            command.arg(&config.path).arg(format!(".output {}", file.display())).arg(".dump");
        }
        other => bail!("{} has no native dump tool here", other.label()),
    }
    Ok(command)
}

/// `psql -f` / `mysql < file` / `sqlite3 .read`.
pub fn native_restore(config: &ConnectionConfig, file: &Path) -> Result<Command> {
    let tool = |name: &str| find_in_path(name).with_context(|| format!("{name} isn't installed"));
    let mut command;
    match config.driver {
        Driver::Postgres | Driver::Cockroach => {
            command = tm_core::process::command(tool("psql")?);
            command
                .args(["--set", "ON_ERROR_STOP=1", "--single-transaction", "--file"])
                .arg(file)
                .args(["--host", host(config), "--port", &port(config).to_string()]);
            if !config.user.is_empty() {
                command.args(["--username", &config.user]);
            }
            if !config.password.is_empty() {
                command.env("PGPASSWORD", &config.password);
            }
            command.args(["--dbname", &config.database]);
        }
        Driver::Mysql => {
            command = tm_core::process::command(tool("mysql")?);
            command.args(["--host", host(config), "--port", &port(config).to_string()]);
            if !config.user.is_empty() {
                command.args(["--user", &config.user]);
            }
            if !config.password.is_empty() {
                command.env("MYSQL_PWD", &config.password);
            }
            command.arg(&config.database).arg("-e").arg(format!("source {}", file.display()));
        }
        Driver::Sqlite => {
            command = tm_core::process::command(tool("sqlite3")?);
            command.arg(&config.path).arg(format!(".read {}", file.display()));
        }
        other => bail!("{} has no native restore tool here", other.label()),
    }
    Ok(command)
}

fn host(config: &ConnectionConfig) -> &str {
    if config.host.is_empty() { "127.0.0.1" } else { &config.host }
}

fn port(config: &ConnectionConfig) -> u16 {
    if config.port == 0 { config.driver.default_port() } else { config.port }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_driver_sqlite::Sqlite;

    fn source() -> Sqlite {
        let db = Sqlite::in_memory().unwrap();
        db.execute(
            "CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id), note TEXT);
             CREATE TABLE parent (id INTEGER PRIMARY KEY, name TEXT NOT NULL, data BLOB);
             CREATE INDEX child_parent ON child (parent_id);
             CREATE VIEW names AS SELECT name FROM parent;
             CREATE TRIGGER parent_touch AFTER UPDATE ON parent BEGIN SELECT 1; END;
             INSERT INTO parent VALUES (1, 'it''s', X'00FF'), (2, 'b', NULL);
             INSERT INTO child VALUES (1, 1, NULL), (2, 2, 'x;y');",
        )
        .unwrap();
        db
    }

    #[test]
    fn dumps_and_restores_through_the_driver() {
        let db = source();
        let tables = db.tables().unwrap();
        let mut out = Vec::new();
        let mut steps = Vec::new();
        let summary = dump(&db, &tables, DumpOptions::default(), &mut out, |s| steps.push(s.to_string())).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!((summary.tables, summary.rows), (2, 4));
        // The referenced table is created first.
        assert!(text.find("CREATE TABLE parent").unwrap() < text.find("CREATE TABLE child").unwrap(), "{text}");
        // Triggers after the rows, views last.
        assert!(text.find("INSERT INTO \"parent\"").unwrap() < text.find("CREATE TRIGGER").unwrap());
        assert!(text.find("CREATE VIEW").unwrap() > text.find("CREATE TRIGGER").unwrap());

        let copy = Sqlite::in_memory().unwrap();
        restore(&copy, &text, true, |_, _| {}).unwrap();
        let rows = copy.execute("SELECT name, hex(data) FROM parent ORDER BY id").unwrap().rows;
        assert_eq!(rows[0], vec![Value::from("it's"), Value::from("00FF")]);
        assert_eq!(copy.execute("SELECT note FROM child WHERE id = 2").unwrap().rows[0][0], Value::from("x;y"));
        assert_eq!(copy.tables().unwrap().len(), 3);
        assert_eq!(copy.triggers(&TableInfo::new("parent")).unwrap().len(), 1);
        assert!(copy.indexes(&TableInfo::new("child")).unwrap().iter().any(|i| i.name == "child_parent"));
    }

    #[test]
    fn restores_a_dump_that_brings_its_own_transaction() {
        // As `sqlite3 .dump` writes it.
        let text = "PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT);
INSERT INTO t VALUES(1,'a');
CREATE TRIGGER t_touch AFTER UPDATE ON t BEGIN SELECT 1; END;
COMMIT;";
        let statements = restore_statements(text, Dialect::Sqlite, true);
        assert_eq!(statements.len(), 4, "{statements:#?}");
        assert!(statements.iter().any(|s| s.contains("CREATE TRIGGER")));
        // One at a time, the file's own transaction is kept.
        assert_eq!(restore_statements(text, Dialect::Sqlite, false).len(), 6);
        let db = Sqlite::in_memory().unwrap();
        restore(&db, text, true, |_, _| {}).unwrap();
        assert_eq!(db.execute("SELECT note FROM t").unwrap().rows.len(), 1);
    }

    #[test]
    fn restore_stops_at_the_first_error() {
        let db = Sqlite::in_memory().unwrap();
        let error = restore(&db, "CREATE TABLE a (x);\nINSERT INTO nope VALUES (1);\nCREATE TABLE b (y);", false, |_, _| {})
            .unwrap_err();
        assert!(format!("{error:#}").contains("statement 2 of 3"), "{error:#}");
        assert_eq!(db.tables().unwrap().len(), 1);
    }

    #[test]
    fn terminators_suit_each_client() {
        assert_eq!(terminator(Dialect::Oracle, "CREATE OR REPLACE PROCEDURE p IS BEGIN NULL; END"), "\n/\n");
        assert_eq!(terminator(Dialect::Oracle, "CREATE TABLE t (x INT)"), ";\n");
        assert_eq!(terminator(Dialect::SqlServer, "CREATE TABLE t (x INT)"), "\nGO\n");
        assert!(can_dump(Dialect::Mongo).is_err());
    }

    /// Every row of every table, as text, for comparing two databases.
    fn snapshot(db: &dyn Database) -> Vec<(String, Vec<Vec<String>>)> {
        let mut tables: Vec<TableInfo> = db.tables().unwrap();
        tables.sort_by_key(|t| t.name.clone());
        tables
            .into_iter()
            .map(|t| {
                let rows = db
                    .page(&t, None, Some((&db.columns(&t).unwrap()[0].name, true)), 10_000, 0)
                    .unwrap()
                    .rows
                    .into_iter()
                    .map(|r| r.into_iter().map(|v| v.to_string()).collect())
                    .collect();
                (t.name, rows)
            })
            .collect()
    }

    /// Dump a fresh database on a live server and restore it into another:
    /// `TM_TEST_POSTGRES` / `TM_TEST_MYSQL` (an admin URL).
    #[test]
    fn round_trips_on_live_servers() {
        let cases = [
            (
                "TM_TEST_POSTGRES",
                "CREATE TABLE parent (id serial PRIMARY KEY, name text NOT NULL, data bytea, meta jsonb, tags text[], at timestamptz DEFAULT now(), price numeric(8,2), ok boolean);
                 CREATE TABLE child (id serial PRIMARY KEY, parent_id int REFERENCES parent(id), note text);
                 CREATE INDEX child_parent ON child (parent_id);
                 CREATE VIEW names AS SELECT name FROM parent;
                 CREATE FUNCTION double_it(x int) RETURNS int LANGUAGE sql AS 'SELECT x * 2';
                 INSERT INTO parent (name, data, meta, tags, price, ok) VALUES ('it''s', '\\x00ff', '{\"a\": [1, 2]}', '{x,\"y z\"}', 9.5, true), ('b', NULL, NULL, NULL, NULL, NULL);
                 INSERT INTO child (parent_id, note) VALUES (1, NULL), (2, 'x;y');",
            ),
            (
                "TM_TEST_MYSQL",
                "CREATE TABLE parent (id int AUTO_INCREMENT PRIMARY KEY, name varchar(50) NOT NULL, data blob, meta json, at datetime(3) DEFAULT CURRENT_TIMESTAMP(3), price decimal(8,2), ok tinyint(1));
                 CREATE TABLE child (id int AUTO_INCREMENT PRIMARY KEY, parent_id int, note text, FOREIGN KEY (parent_id) REFERENCES parent(id), KEY child_parent (parent_id));
                 CREATE VIEW names AS SELECT name FROM parent;
                 INSERT INTO parent (name, data, meta, price, ok) VALUES ('it''s', X'00FF', '{\"a\": [1, 2]}', 9.5, 1), ('b', NULL, NULL, NULL, NULL);
                 INSERT INTO child (parent_id, note) VALUES (1, NULL), (2, 'x;y');",
            ),
        ];
        for (var, setup) in cases {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let admin_config = ConnectionConfig::from_url(&url).unwrap();
            let admin = tm_connect::connect(&admin_config).unwrap();
            for name in ["tm_dump_a", "tm_dump_b"] {
                admin.execute(&format!("DROP DATABASE IF EXISTS {name}")).unwrap();
                admin.execute(&format!("CREATE DATABASE {name}")).unwrap();
            }
            let source = tm_connect::connect(&admin_config.with_database("tm_dump_a")).unwrap();
            for statement in tm_sql::split(setup, source.dialect()) {
                source.execute(&setup[statement]).unwrap();
            }
            let mut out = Vec::new();
            let tables = source.tables().unwrap();
            let summary = dump(source.as_ref(), &tables, DumpOptions::default(), &mut out, |_| {}).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert_eq!(summary.rows, 4, "{var}");

            let target = tm_connect::connect(&admin_config.with_database("tm_dump_b")).unwrap();
            let transaction = target.dialect() == Dialect::Postgres;
            restore(target.as_ref(), &text, transaction, |_, _| {}).unwrap_or_else(|e| panic!("{var}: {e:#}\n{text}"));
            assert_eq!(snapshot(source.as_ref()), snapshot(target.as_ref()), "{var}\n{text}");
            // Keys carry on from where the source was.
            target.execute("INSERT INTO parent (name) VALUES ('new')").unwrap();
            let max = target.execute("SELECT max(id) FROM parent").unwrap().rows[0][0].to_string();
            assert_eq!(max, "3", "{var}");
            if transaction {
                let doubled = target.execute("SELECT double_it(21)").unwrap().rows[0][0].to_string();
                assert_eq!(doubled, "42");
            }
            drop((source, target));
            for name in ["tm_dump_a", "tm_dump_b"] {
                admin.execute(&format!("DROP DATABASE IF EXISTS {name}")).ok();
            }
        }
    }

    #[test]
    fn builds_native_commands_without_passwords_in_arguments() {
        let mut config = ConnectionConfig::from_url("postgres://me:secret@db.example.com:6543/app").unwrap();
        config.id = 1;
        let command = native_dump(&config, Path::new("/usr/bin/pg_dump"), Path::new("/tmp/out.sql")).unwrap();
        let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!args.iter().any(|a| a.contains("secret")));
        assert!(args.windows(2).any(|w| w == ["--port", "6543"]));
        assert_eq!(args.last().unwrap(), "app");
        assert!(command.get_envs().any(|(k, v)| k == "PGPASSWORD" && v.is_some_and(|v| v == "secret")));
    }
}
