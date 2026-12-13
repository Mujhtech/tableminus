//! A record of everything the app asked a database to do, for the console.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::Result;

use crate::{
    ColumnInfo, Database, TableColumns, Dialect, ForeignKey, IndexInfo, ObjectInfo, QueryResult, TableInfo,
    TableStats, TableStructure, TriggerInfo, Value,
};

/// Entries kept; older ones fall off the front.
const KEEP: usize = 2_000;

#[derive(Clone, Debug)]
pub struct ConsoleEntry {
    pub at: SystemTime,
    /// The statement, or a `-- comment` naming a metadata request.
    pub text: String,
    pub elapsed: Duration,
    pub error: Option<String>,
}

/// A shared, bounded log, and counts of the requests started, still
/// running and failed. Cloning shares it.
#[derive(Clone, Default)]
pub struct Console {
    entries: Arc<Mutex<VecDeque<Arc<ConsoleEntry>>>>,
    /// Moves on at each entry added and at each clearing.
    version: Arc<AtomicUsize>,
    /// The requests running, and since when one has been.
    running: Arc<Mutex<(usize, Option<Instant>)>>,
    started: Arc<AtomicUsize>,
    failed: Arc<AtomicUsize>,
    /// Called at each change; see [`Console::watch`].
    watchers: Arc<Mutex<Vec<Box<dyn Fn() -> bool + Send + Sync>>>>,
}

/// Counts a request as running until dropped (on error and panic too).
struct Running<'a>(&'a Console);

impl<'a> Running<'a> {
    fn start(console: &'a Console) -> Self {
        console.started.fetch_add(1, Ordering::SeqCst);
        let mut running = console.running.lock().unwrap();
        running.0 += 1;
        running.1.get_or_insert_with(Instant::now);
        drop(running);
        console.changed();
        Self(console)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut running = self.0.running.lock().unwrap();
        running.0 -= 1;
        if running.0 == 0 {
            running.1 = None;
        }
        drop(running);
        self.0.changed();
    }
}

impl Console {
    /// Whether a request is running now, for a progress indicator.
    pub fn is_busy(&self) -> bool {
        self.running.lock().unwrap().0 > 0
    }

    /// How long requests have been running without a pause; None while
    /// none is.
    pub fn busy_for(&self) -> Option<Duration> {
        self.running.lock().unwrap().1.map(|since| since.elapsed())
    }

    /// How many requests have failed: a change since the last look means
    /// one did.
    pub fn failed(&self) -> usize {
        self.failed.load(Ordering::SeqCst)
    }

    /// How many requests have started: a change since the last look means
    /// one ran, even if it ended before anyone saw it busy.
    pub fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    pub fn push(&self, entry: ConsoleEntry) {
        if entry.error.is_some() {
            self.failed.fetch_add(1, Ordering::SeqCst);
        }
        let mut entries = self.entries.lock().unwrap();
        if entries.len() == KEEP {
            entries.pop_front();
        }
        entries.push_back(Arc::new(entry));
        self.version.fetch_add(1, Ordering::SeqCst);
        drop(entries);
        self.changed();
    }

    /// Call `watcher` at each change (an entry added, the log cleared, a
    /// request started or ended), on the thread that made it, so a view
    /// can wake then rather than look every so often. It's dropped once it
    /// returns false.
    pub fn watch(&self, watcher: impl Fn() -> bool + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(watcher));
    }

    fn changed(&self) {
        self.watchers.lock().unwrap().retain(|watcher| watcher());
    }

    /// Every entry, oldest first. Their text is shared, not copied: a
    /// statement can be megabytes.
    pub fn entries(&self) -> Vec<Arc<ConsoleEntry>> {
        self.entries.lock().unwrap().iter().cloned().collect()
    }

    /// Changes whenever an entry is added or the log cleared, even once it
    /// keeps no more entries: what a view of the log checks to be current.
    pub fn version(&self) -> usize {
        self.version.load(Ordering::SeqCst)
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
        self.version.fetch_add(1, Ordering::SeqCst);
        self.changed();
    }
}

/// `sql` with the passwords it sets (`IDENTIFIED BY '…'`, `PASSWORD '…'`)
/// starred out, for the console and for a statement shown before it runs.
pub fn redact_passwords(sql: &str) -> String {
    let lower = sql.to_ascii_lowercase();
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    loop {
        let next = ["identified by", "password"]
            .iter()
            .filter_map(|key| lower[at..].find(key).map(|ix| at + ix + key.len()))
            .min();
        let Some(after) = next else {
            break;
        };
        let open = after + (sql[after..].len() - sql[after..].trim_start().len());
        if !sql[open..].starts_with('\'') {
            out.push_str(&sql[at..after]);
            at = after;
            continue;
        }
        // The literal's end: `''` and a backslash escape a quote.
        let bytes = sql.as_bytes();
        let mut end = open + 1;
        while end < bytes.len() {
            match bytes[end] {
                b'\\' => end += 2,
                b'\'' if bytes.get(end + 1) == Some(&b'\'') => end += 2,
                b'\'' => break,
                _ => end += 1,
            }
        }
        out.push_str(&sql[at..=open]);
        out.push_str("********");
        at = end.min(sql.len());
    }
    out.push_str(&sql[at..]);
    out
}

/// A database that writes each request to a [`Console`] before returning.
pub struct Logged {
    db: Arc<dyn Database>,
    console: Console,
    describe: fn(&anyhow::Error) -> String,
}

impl Logged {
    pub fn new(db: Arc<dyn Database>, console: Console) -> Self {
        Self { db, console, describe: crate::error_text }
    }

    /// Errors logged as `describe` puts them, not as their chain's `{:#}`
    /// (which writes a driver's wrapping around what a server said).
    pub fn describe_errors(mut self, describe: fn(&anyhow::Error) -> String) -> Self {
        self.describe = describe;
        self
    }

    fn log<T>(&self, text: impl FnOnce() -> String, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let started = Instant::now();
        let result = {
            let _running = Running::start(&self.console);
            run()
        };
        self.console.push(ConsoleEntry {
            at: SystemTime::now(),
            text: text(),
            elapsed: started.elapsed(),
            error: result.as_ref().err().map(self.describe),
        });
        result
    }
}

impl Database for Logged {
    fn dialect(&self) -> Dialect {
        self.db.dialect()
    }
    fn tables(&self) -> Result<Vec<TableInfo>> {
        self.log(|| "-- list tables".into(), || self.db.tables())
    }
    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        self.log(|| format!("-- columns of {}", table.display_name()), || self.db.columns(table))
    }
    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        self.log(|| "-- columns of every table".into(), || self.db.all_columns())
    }
    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        self.log(|| "-- foreign keys of every table".into(), || self.db.all_foreign_keys())
    }
    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        self.log(|| format!("-- indexes of {}", table.display_name()), || self.db.indexes(table))
    }
    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        self.log(
            || format!("-- foreign keys of {}", table.display_name()),
            || self.db.foreign_keys(table),
        )
    }
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        self.log(|| format!("-- DDL of {}", table.display_name()), || self.db.ddl(table))
    }
    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        self.log(|| format!("-- triggers of {}", table.display_name()), || self.db.triggers(table))
    }
    fn structure(&self, table: &TableInfo) -> Result<TableStructure> {
        self.log(
            || format!("-- structure of {}", table.display_name()),
            || self.db.structure(table),
        )
    }
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        self.log(|| format!("-- size of {}", table.display_name()), || self.db.stats(table))
    }
    fn table_options(&self, table: &TableInfo) -> Result<crate::TableOptions> {
        self.log(|| format!("-- settings of {}", table.display_name()), || self.db.table_options(table))
    }
    fn table_choices(&self) -> Result<crate::TableChoices> {
        self.log(|| "-- engines, character sets and tablespaces".into(), || self.db.table_choices())
    }
    fn databases(&self) -> Result<Vec<String>> {
        self.log(|| "-- list databases".into(), || self.db.databases())
    }
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        self.log(|| "-- list functions and procedures".into(), || self.db.objects())
    }
    fn schemas(&self) -> Result<Vec<String>> {
        self.log(|| "-- list schemas".into(), || self.db.schemas())
    }
    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        self.log(
            || format!("-- definition of {}", object.display_name()),
            || self.db.object_definition(object),
        )
    }
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        self.log(|| format!("-- explain\n{statement}"), || self.db.explain(statement))
    }
    fn execute(&self, sql: &str) -> Result<QueryResult> {
        self.log(|| redact_passwords(sql), || self.db.execute(sql))
    }
    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        self.log(|| redact_passwords(sql), || self.db.execute_limited(sql, limit))
    }
    fn stream(&self, sql: &str, size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        self.log(|| sql.to_string(), || self.db.stream(sql, size, batch))
    }
    fn copy_in(&self, statement: &str, data: &[u8]) -> Result<u64> {
        self.log(|| format!("{statement}\n-- {} bytes", data.len()), || self.db.copy_in(statement, data))
    }
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        self.log(
            || {
                let mut text = String::from("-- transaction\n");
                for statement in statements {
                    text.push_str(&redact_passwords(statement));
                    text.push_str(";\n");
                }
                text
            },
            || self.db.execute_in_transaction(statements),
        )
    }
    fn can_edit(&self) -> bool {
        self.db.can_edit()
    }
    fn edits_are_atomic(&self) -> bool {
        self.db.edits_are_atomic()
    }
    fn cancel(&self) -> Result<()> {
        self.db.cancel()
    }
    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        self.log(|| format!("-- estimate the rows of {}", table.display_name()), || self.db.estimated_rows(table))
    }
    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        self.log(
            || match filter {
                Some(filter) => format!("-- count {} where {filter}", table.display_name()),
                None => format!("-- count {}", table.display_name()),
            },
            || self.db.count(table, filter),
        )
    }
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        self.log(
            || {
                let dialect = self.db.dialect();
                if dialect.is_sql() {
                    dialect.select_page(table, filter, order_by, limit, offset)
                } else {
                    format!(
                        "-- page of {} (rows {}–{}){}",
                        table.display_name(),
                        offset + 1,
                        offset + limit,
                        filter.map(|f| format!(" where {f}")).unwrap_or_default()
                    )
                }
            },
            || self.db.page(table, filter, order_by, limit, offset),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_starred_out() {
        assert_eq!(
            redact_passwords("CREATE USER 'a'@'%' IDENTIFIED BY 'it''s \\'secret'"),
            "CREATE USER 'a'@'%' IDENTIFIED BY '********'"
        );
        assert_eq!(redact_passwords("ALTER ROLE \"a\" WITH LOGIN PASSWORD 'x'"), "ALTER ROLE \"a\" WITH LOGIN PASSWORD '********'");
        assert_eq!(redact_passwords("SELECT password FROM users"), "SELECT password FROM users");
    }

    struct Fake;
    impl Database for Fake {
        fn dialect(&self) -> Dialect {
            Dialect::Sqlite
        }
        fn tables(&self) -> Result<Vec<TableInfo>> {
            Ok(vec![])
        }
        fn columns(&self, _: &TableInfo) -> Result<Vec<ColumnInfo>> {
            Ok(vec![])
        }
        fn execute(&self, sql: &str) -> Result<QueryResult> {
            if sql == "bad" {
                anyhow::bail!("syntax error")
            }
            if sql == "slow" {
                std::thread::sleep(Duration::from_millis(200));
            }
            if sql == "five" {
                let rows = (0..5).map(|n| vec![Value::Int(n)]).collect();
                return Ok(QueryResult { columns: vec!["n".into()], rows, ..Default::default() });
            }
            Ok(QueryResult::default())
        }
        fn execute_in_transaction(&self, _: &[String]) -> Result<u64> {
            Ok(2)
        }
    }

    #[test]
    fn records_requests_and_errors() {
        let console = Console::default();
        let db = Logged::new(Arc::new(Fake), console.clone());
        db.execute("SELECT 1").unwrap();
        db.execute("bad").unwrap_err();
        db.execute_in_transaction(&["DELETE FROM t".into()]).unwrap();
        db.page(&TableInfo::new("t"), None, None, 10, 0).unwrap();
        let entries = console.entries();
        assert_eq!(entries[0].text, "SELECT 1");
        assert_eq!(entries[1].error.as_deref(), Some("syntax error"));
        assert_eq!(entries[2].text, "-- transaction\nDELETE FROM t;\n");
        assert_eq!(entries[3].text, "SELECT * FROM \"t\" LIMIT 10 OFFSET 0");
    }

    #[test]
    fn watchers_hear_each_change_until_they_stop() {
        let console = Console::default();
        let (heard, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        console.watch({
            let heard = heard.clone();
            move || heard.fetch_add(1, Ordering::SeqCst) < usize::MAX
        });
        console.watch({
            let stopped = stopped.clone();
            move || stopped.fetch_add(1, Ordering::SeqCst) == usize::MAX
        });
        let db = Logged::new(Arc::new(Fake), console.clone());
        db.execute("SELECT 1").unwrap();
        // Started, written down, ended.
        assert_eq!(heard.load(Ordering::SeqCst), 3);
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        console.clear();
        assert_eq!(heard.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn streams_in_parts_and_stops_when_asked() {
        let console = Console::default();
        let db = Logged::new(Arc::new(Fake), console.clone());
        let mut sizes = Vec::new();
        db.stream("five", 2, &mut |rows| {
            sizes.push(rows.len());
            Ok(true)
        })
        .unwrap();
        assert_eq!(sizes, [2, 2, 1]);
        let mut seen = 0;
        db.stream("five", 2, &mut |rows| {
            seen += rows.len();
            Ok(false)
        })
        .unwrap();
        assert_eq!(seen, 2);
        assert_eq!(console.entries()[0].text, "five");
        assert!(db.copy_in("COPY t FROM STDIN", b"1\n").is_err(), "no COPY but on PostgreSQL");
    }

    #[test]
    fn a_full_log_still_tells_of_new_entries() {
        let console = Console::default();
        let entry = |text: &str| ConsoleEntry {
            at: SystemTime::now(),
            text: text.into(),
            elapsed: Duration::ZERO,
            error: None,
        };
        for _ in 0..KEEP {
            console.push(entry("old"));
        }
        let version = console.version();
        console.push(entry("new"));
        assert_eq!(console.len(), KEEP);
        assert_ne!(console.version(), version);
        assert_eq!(console.entries().last().unwrap().text, "new");
        let version = console.version();
        console.clear();
        assert_ne!(console.version(), version);
    }

    #[test]
    fn counts_running_requests() {
        let console = Console::default();
        let db = Arc::new(Logged::new(Arc::new(Fake), console.clone()));
        assert!(!console.is_busy());
        assert_eq!(console.started(), 0);
        let worker = std::thread::spawn({
            let db = db.clone();
            move || db.execute("slow").map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(console.is_busy());
        assert!(console.busy_for().unwrap() >= Duration::from_millis(50));
        worker.join().unwrap().unwrap();
        assert_eq!(console.busy_for(), None);
        db.execute("bad").unwrap_err();
        assert!(!console.is_busy(), "a failed request stops counting too");
        assert_eq!(console.started(), 2);
        assert_eq!(console.failed(), 1);
    }
}
