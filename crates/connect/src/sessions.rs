//! A second session for the app's own reads, so that a long query doesn't
//! hold up the sidebar or a table's pages.

use std::{
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use anyhow::Result;
use tm_core::{
    ColumnInfo, Database, Dialect, ForeignKey, IndexInfo, ObjectInfo, QueryResult, TableColumns, TableInfo,
    TableStats, TableStructure, TriggerInfo, Value,
};

/// How long a read waits for a statement on the first session before it
/// takes the second: a quick statement finishes first, and none opens.
const PATIENCE: Duration = Duration::from_millis(200);

/// Two sessions with one server, for drivers that hold a single one.
///
/// The user's statements and edits keep to the first, with whatever state
/// they give it (a transaction, `SET`, temporary tables), and Stop cancels
/// them there. The app's own reads (the sidebar, a table's pages, its count
/// and structure) use it too while it's free. When a statement holds it
/// past [`PATIENCE`], they move to a second session, opened then and kept:
/// most connections never open one.
pub struct Sessions {
    main: Arc<dyn Database>,
    open: Box<dyn Fn() -> Result<Arc<dyn Database>> + Send + Sync>,
    /// Statements running on `main`; `idle` signals when none are.
    running: Mutex<usize>,
    idle: Condvar,
    spare: Mutex<Spare>,
}

enum Spare {
    Unopened,
    Open(Arc<dyn Database>),
    /// It couldn't be opened: reads wait for the first, as with one.
    Failed,
}

impl Sessions {
    /// Around `main`; `open` opens the second session when it's needed.
    pub fn new(main: Arc<dyn Database>, open: impl Fn() -> Result<Arc<dyn Database>> + Send + Sync + 'static) -> Self {
        Self {
            main,
            open: Box::new(open),
            running: Mutex::new(0),
            idle: Condvar::new(),
            spare: Mutex::new(Spare::Unopened),
        }
    }

    /// Run one of the user's statements, on the first session.
    fn run<T>(&self, f: impl FnOnce(&dyn Database) -> T) -> T {
        struct Done<'a>(&'a Sessions);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                let mut running = self.0.running.lock().unwrap();
                *running -= 1;
                if *running == 0 {
                    self.0.idle.notify_all();
                }
            }
        }
        *self.running.lock().unwrap() += 1;
        let _done = Done(self);
        f(&*self.main)
    }

    /// The session for a read: the second, once open; else the first,
    /// unless a statement holds it past `PATIENCE`.
    fn reader(&self) -> Arc<dyn Database> {
        if let Spare::Open(db) = &*self.spare.lock().unwrap() {
            return db.clone();
        }
        let running = self.running.lock().unwrap();
        let (running, _) = self.idle.wait_timeout_while(running, PATIENCE, |running| *running > 0).unwrap();
        if *running == 0 {
            return self.main.clone();
        }
        drop(running);
        let mut spare = self.spare.lock().unwrap();
        match &*spare {
            Spare::Open(db) => db.clone(),
            Spare::Failed => self.main.clone(),
            Spare::Unopened => match (self.open)() {
                Ok(db) => {
                    *spare = Spare::Open(db.clone());
                    db
                }
                Err(err) => {
                    eprintln!("second session: {err:#}");
                    *spare = Spare::Failed;
                    self.main.clone()
                }
            },
        }
    }
}

impl Database for Sessions {
    fn dialect(&self) -> Dialect {
        self.main.dialect()
    }
    fn tables(&self) -> Result<Vec<TableInfo>> {
        self.reader().tables()
    }
    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        self.reader().columns(table)
    }
    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        self.reader().all_columns()
    }
    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        self.reader().all_foreign_keys()
    }
    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        self.reader().indexes(table)
    }
    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        self.reader().foreign_keys(table)
    }
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        self.reader().ddl(table)
    }
    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        self.reader().triggers(table)
    }
    fn structure(&self, table: &TableInfo) -> Result<TableStructure> {
        self.reader().structure(table)
    }
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        self.reader().stats(table)
    }
    fn table_options(&self, table: &TableInfo) -> Result<tm_core::TableOptions> {
        self.reader().table_options(table)
    }
    fn table_choices(&self) -> Result<tm_core::TableChoices> {
        self.reader().table_choices()
    }
    fn databases(&self) -> Result<Vec<String>> {
        self.reader().databases()
    }
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        self.reader().objects()
    }
    fn schemas(&self) -> Result<Vec<String>> {
        self.reader().schemas()
    }
    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        self.reader().object_definition(object)
    }
    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        self.reader().estimated_rows(table)
    }
    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        self.reader().count(table, filter)
    }
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        self.reader().page(table, filter, order_by, limit, offset)
    }
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        self.run(|db| db.explain(statement))
    }
    fn execute(&self, sql: &str) -> Result<QueryResult> {
        self.run(|db| db.execute(sql))
    }
    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        self.run(|db| db.execute_limited(sql, limit))
    }
    fn stream(&self, sql: &str, size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        self.run(|db| db.stream(sql, size, batch))
    }
    fn copy_in(&self, statement: &str, data: &[u8]) -> Result<u64> {
        self.run(|db| db.copy_in(statement, data))
    }
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        self.run(|db| db.execute_in_transaction(statements))
    }
    fn can_edit(&self) -> bool {
        self.main.can_edit()
    }
    fn edits_are_atomic(&self) -> bool {
        self.main.edits_are_atomic()
    }
    fn cancel(&self) -> Result<()> {
        self.main.cancel()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::Instant,
    };

    use super::*;

    /// A session that runs one request at a time, as the drivers' do;
    /// `SLEEP n` takes n milliseconds.
    struct Fake {
        name: &'static str,
        lock: Mutex<()>,
    }

    impl Fake {
        fn new(name: &'static str) -> Arc<dyn Database> {
            Arc::new(Self { name, lock: Mutex::new(()) })
        }
    }

    impl Database for Fake {
        fn dialect(&self) -> Dialect {
            Dialect::Postgres
        }
        fn tables(&self) -> Result<Vec<TableInfo>> {
            let _held = self.lock.lock().unwrap();
            Ok(vec![TableInfo::new(self.name)])
        }
        fn columns(&self, _: &TableInfo) -> Result<Vec<ColumnInfo>> {
            Ok(vec![])
        }
        fn execute(&self, sql: &str) -> Result<QueryResult> {
            let _held = self.lock.lock().unwrap();
            let ms = sql.strip_prefix("SLEEP ").and_then(|ms| ms.parse().ok()).unwrap_or(0);
            thread::sleep(Duration::from_millis(ms));
            Ok(QueryResult::default())
        }
        fn execute_in_transaction(&self, _: &[String]) -> Result<u64> {
            Ok(0)
        }
    }

    fn sessions(opened: &Arc<AtomicUsize>) -> Arc<Sessions> {
        let opened = opened.clone();
        Arc::new(Sessions::new(Fake::new("main"), move || {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(Fake::new("spare"))
        }))
    }

    fn read(db: &Sessions) -> (String, Duration) {
        let started = Instant::now();
        let tables = db.tables().unwrap();
        (tables[0].name.clone(), started.elapsed())
    }

    #[test]
    fn reads_use_the_first_session_while_its_free() {
        let opened = Arc::new(AtomicUsize::new(0));
        let db = sessions(&opened);
        assert_eq!(read(&db).0, "main");
        db.execute("SLEEP 0").unwrap();
        assert_eq!(read(&db).0, "main");
        assert_eq!(opened.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_read_waits_out_a_quick_statement() {
        let opened = Arc::new(AtomicUsize::new(0));
        let db = sessions(&opened);
        let running = thread::spawn({
            let db = db.clone();
            move || db.execute("SLEEP 60")
        });
        thread::sleep(Duration::from_millis(10));
        assert_eq!(read(&db).0, "main");
        running.join().unwrap().unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reads_go_round_a_long_statement() {
        let opened = Arc::new(AtomicUsize::new(0));
        let db = sessions(&opened);
        let running = thread::spawn({
            let db = db.clone();
            move || db.execute("SLEEP 1500")
        });
        thread::sleep(Duration::from_millis(10));
        let (session, waited) = read(&db);
        assert_eq!(session, "spare");
        assert!(waited < Duration::from_millis(1000), "waited {waited:?}");
        // Opened once, and kept for later reads.
        assert_eq!(read(&db).0, "spare");
        running.join().unwrap().unwrap();
        assert_eq!(read(&db).0, "spare");
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        // The user's statements stay on the first.
        db.execute("SLEEP 0").unwrap();
    }

    #[test]
    fn without_a_second_session_reads_wait_as_before() {
        let db = Arc::new(Sessions::new(Fake::new("main"), || anyhow::bail!("too many connections")));
        let running = thread::spawn({
            let db = db.clone();
            move || db.execute("SLEEP 400")
        });
        thread::sleep(Duration::from_millis(10));
        assert_eq!(read(&db).0, "main");
        running.join().unwrap().unwrap();
    }
}
