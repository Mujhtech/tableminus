//! Carrying out a plan: the tables, then the rows from one MySQL snapshot,
//! read and written at once, then indexes, keys, comments and identities.
//! A checkpoint after every batch lets a stopped run pick up where it was.
//!
//! Nearby, writing is the slow half (PostgreSQL's COPY takes rows about a
//! third as fast as MySQL hands them over), so batches go to several
//! sessions at once ([`Run::writers`]). Over a slow link, reading is: the
//! MySQL sessions ask for compression, and several tables are copied at
//! once ([`Run::readers`]). Each table's log line says where its time went.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use tm_core::{Database, Value};

use crate::{
    copy::{self, Changed},
    mysql,
    plan::{Manual, Options, Phase, Plan, TablePlan},
    types::{pg_literal, qualified, quote_my, quote_pg},
};

/// How far a run got, saved after every step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Checkpoint {
    /// The run's options: a resumed run makes the same choices.
    pub options: Options,
    /// Tables and types were made.
    pub structure: bool,
    /// Tables started, by name.
    pub tables: BTreeMap<String, TableCheckpoint>,
    /// Every row was copied.
    pub data: bool,
    /// The scans the run's plan was made from: a resumed run keeps those of
    /// the tables it copied, as their types were chosen from them.
    pub scans: crate::Scans,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TableCheckpoint {
    /// Rows copied up to `after`.
    pub copied: u64,
    /// The key of the last row copied, with every row before it.
    pub after: Option<Vec<Key>>,
    /// The key of the last row sent to be written. Batches land in any
    /// order, so rows past `after` up to this one may be in the table too:
    /// a resumed run writes them again, skipping those there.
    pub sent: Option<Vec<Key>>,
    pub done: bool,
}

/// A key value, as saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Key {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<&Value> for Key {
    fn from(value: &Value) -> Self {
        match value {
            Value::Null => Key::Null,
            Value::Bool(b) => Key::Bool(*b),
            Value::Int(n) => Key::Int(*n),
            Value::Float(f) => Key::Float(*f),
            Value::Text(t) => Key::Text(t.clone()),
            Value::Blob(b) => Key::Blob(b.clone()),
        }
    }
}

impl From<&Key> for Value {
    fn from(key: &Key) -> Self {
        match key {
            Key::Null => Value::Null,
            Key::Bool(b) => Value::Bool(*b),
            Key::Int(n) => Value::Int(*n),
            Key::Float(f) => Value::Float(*f),
            Key::Text(t) => Value::Text(t.clone()),
            Key::Blob(b) => Value::Blob(b.clone()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableState {
    #[default]
    Waiting,
    Copying,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableProgress {
    pub name: String,
    /// MySQL's estimate.
    pub rows: u64,
    pub copied: u64,
    pub state: TableState,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LogLine {
    pub at: SystemTime,
    pub text: String,
    pub error: bool,
}

/// What a run is doing, for the window to show as it goes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub step: String,
    pub tables: Vec<TableProgress>,
    pub log: Vec<LogLine>,
    /// Statements that failed, left for a person.
    pub manual: Vec<Manual>,
}

impl Status {
    pub fn copied(&self) -> u64 {
        self.tables.iter().map(|t| t.copied).sum()
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.log.push(LogLine { at: SystemTime::now(), text: text.into(), error });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Stopped,
}

/// The connections and the plan, shared by every step.
pub struct Run<'a> {
    /// The MySQL database, on a connection of its own: it holds the
    /// snapshot for the whole copy.
    pub source: &'a dyn Database,
    /// More sessions on the MySQL database, copying other tables at once
    /// with `source`, each from a snapshot that sees the same moment as its
    /// (see [`snapshots`]). None: one table at a time.
    pub readers: Vec<&'a dyn Database>,
    /// The PostgreSQL database, on a connection of its own.
    pub target: &'a dyn Database,
    /// More sessions on the PostgreSQL database, writing batches at once
    /// with `target`. None: `target` writes them all.
    pub writers: Vec<&'a dyn Database>,
    pub plan: &'a Plan,
    pub stop: &'a AtomicBool,
    pub status: &'a Mutex<Status>,
}

impl Run<'_> {
    fn say(&self, text: impl Into<String>) {
        self.status.lock().unwrap().say(text, false);
    }

    fn fail(&self, text: impl Into<String>) {
        self.status.lock().unwrap().say(text, true);
    }

    fn step(&self, text: &str) {
        self.status.lock().unwrap().step = text.to_string();
    }

    fn table(&self, name: &str, update: impl FnOnce(&mut TableProgress)) {
        if let Some(table) = self.status.lock().unwrap().tables.iter_mut().find(|t| t.name == name) {
            update(table);
        }
    }

    /// The step, while rows are copied: the tables being copied.
    fn show_copying(&self) {
        let mut status = self.status.lock().unwrap();
        let names: Vec<&str> =
            status.tables.iter().filter(|t| t.state == TableState::Copying).map(|t| t.name.as_str()).collect();
        let step = match names.as_slice() {
            [] => return,
            [one] => format!("Copying {one}"),
            many => format!("Copying {} tables: {}", many.len(), many.join(", ")),
        };
        status.step = step;
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn schema(&self) -> &str {
        self.plan.options.schema.trim()
    }
}

/// Run `plan` from `checkpoint` (empty for a fresh run), calling `save`
/// after every step that a resumed run shouldn't repeat.
pub fn run(run: &Run, checkpoint: &mut Checkpoint, save: &mut (dyn FnMut(&Checkpoint) + Send)) -> Result<Outcome> {
    let plan = run.plan;
    if let Some(blocker) = plan.blockers().next() {
        anyhow::bail!("fix this first: {}", blocker.text);
    }
    let resuming = checkpoint.structure || !checkpoint.tables.is_empty();
    checkpoint.options = plan.options.clone();
    if !resuming {
        checkpoint.scans = plan.scans.clone();
    }
    {
        let mut status = run.status.lock().unwrap();
        status.tables = plan
            .tables
            .iter()
            .map(|t| {
                let saved = checkpoint.tables.get(&t.name);
                TableProgress {
                    name: t.name.clone(),
                    rows: t.rows,
                    copied: saved.map_or(0, |s| s.copied),
                    state: if saved.is_some_and(|s| s.done) { TableState::Done } else { TableState::Waiting },
                }
            })
            .collect();
        if resuming {
            status.say("Resuming from the last checkpoint.", false);
        }
    }
    let phase = plan.options.phase;

    if phase != Phase::DataOnly && !checkpoint.structure {
        make_structure(run)?;
        checkpoint.structure = true;
        save(checkpoint);
    }

    if phase != Phase::SchemaOnly && !checkpoint.data {
        if resuming {
            run.say("Rows read now come from a new snapshot: changes made in MySQL since the last run reach only the tables not yet copied.");
        }
        let outcome = copy_data(run, checkpoint, save)?;
        if outcome == Outcome::Stopped {
            run.step("Stopped");
            run.say("Stopped. Resume to carry on from here.");
            return Ok(Outcome::Stopped);
        }
        checkpoint.data = true;
        save(checkpoint);
    }

    if phase != Phase::DataOnly {
        finish_structure(run)?;
        make_objects(run);
    }
    if phase != Phase::SchemaOnly {
        run.step("Setting identities");
        for table in &plan.tables {
            if let Some(sql) = &table.sequence
                && let Err(err) = run.target.execute(sql)
            {
                run.fail(format!("The identity of {} wasn't moved past the copied rows: {err}", table.name, err = tm_core::error_text(&err)));
                run.status.lock().unwrap().manual.push(Manual {
                    table: Some(table.name.clone()),
                    reason: format!("{}'s identity must start past the copied rows.", table.name),
                    sql: format!("{sql};"),
                });
            }
        }
    }
    run.step("Done");
    let status = run.status.lock().unwrap().clone();
    let manual = plan.manual.len() + status.manual.len();
    run.say(match manual {
        0 => "Done.".to_string(),
        n => format!("Done. {n} statement{} need a look in Manual SQL.", if n == 1 { "" } else { "s" }),
    });
    Ok(Outcome::Finished)
}

/// The schema, the enum types and the tables, in one transaction.
fn make_structure(run: &Run) -> Result<()> {
    run.step("Making tables");
    let schema = run.schema();
    let mut statements = Vec::new();
    let exists = run.target.execute(&format!("SELECT 1 FROM pg_namespace WHERE nspname = {}", pg_literal(schema)))?;
    if exists.rows.is_empty() {
        statements.push(format!("CREATE SCHEMA {}", quote_pg(schema)));
    }
    statements.extend(run.plan.enums.iter().map(|(_, sql)| sql.clone()));
    let tables: Vec<&TablePlan> = run.plan.tables.iter().filter(|t| !t.exists).collect();
    statements.extend(tables.iter().map(|t| t.create.clone()));
    run.target.execute_in_transaction(&statements).context("making the tables")?;
    let enums = run.plan.enums.len();
    run.say(format!(
        "Made {} table{}{} in {schema}.",
        tables.len(),
        if tables.len() == 1 { "" } else { "s" },
        match enums {
            0 => String::new(),
            n => format!(" and {n} enum type{}", if n == 1 { "" } else { "s" }),
        }
    ));
    Ok(())
}

/// Tables in the order to fill them: when the keys are already there (a
/// data-only run), parents before the tables that point to them.
fn copy_order(plan: &Plan) -> Vec<&TablePlan> {
    if plan.options.phase != Phase::DataOnly {
        return plan.tables.iter().collect();
    }
    let names: BTreeSet<&str> = plan.tables.iter().map(|t| t.name.as_str()).collect();
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    let mut order = Vec::new();
    while order.len() < plan.tables.len() {
        let ready = plan.tables.iter().find(|t| {
            !placed.contains(t.name.as_str())
                && t.parents.iter().all(|p| p == &t.name || placed.contains(p.as_str()) || !names.contains(p.as_str()))
        });
        // A cycle: take the first left, its keys may refuse rows.
        let next = ready.unwrap_or_else(|| plan.tables.iter().find(|t| !placed.contains(t.name.as_str())).unwrap());
        placed.insert(&next.name);
        order.push(next);
    }
    order
}

/// Literals escape backslashes, so they must mean escapes.
const SQL_MODE: &str =
    "SET SESSION sql_mode = TRIM(BOTH ',' FROM REPLACE(REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', ''), ',,', ','))";

/// How long the binary log must stand still before the snapshots open: a
/// commit written to it just before is in the tables by then.
const SETTLE: Duration = Duration::from_millis(25);

fn copy_data(run: &Run, checkpoint: &mut Checkpoint, save: &mut (dyn FnMut(&Checkpoint) + Send)) -> Result<Outcome> {
    let sources = snapshots(run)?;
    if !run.writers.is_empty() {
        run.say(format!("Writing rows from {} PostgreSQL sessions at once.", run.writers.len() + 1));
    }
    let mut waiting: Vec<&TablePlan> = copy_order(run.plan)
        .into_iter()
        .filter(|t| !checkpoint.tables.get(&t.name).is_some_and(|t| t.done))
        .collect();
    if sources.len() > 1 {
        // The most bytes left first, so the last to finish isn't a big
        // one started late: a table of long text can hold most of the
        // data in a few rows.
        let left = |t: &TablePlan| {
            let copied = checkpoint.tables.get(&t.name).map_or(0, |c| c.copied);
            let rows = t.rows.max(copied).max(1);
            t.bytes.max(1) as u128 * (rows - copied.min(rows)) as u128 / rows as u128
        };
        waiting.sort_by_key(|t| std::cmp::Reverse(left(t)));
    }
    let waiting = Mutex::new(VecDeque::from(waiting));
    let book = Book { inner: Mutex::new((checkpoint, save)) };
    let halt = AtomicBool::new(false);
    let mut sessions = vec![run.target];
    sessions.extend(run.writers.iter().copied());
    let (jobs, queue) = mpsc::channel::<Job>();
    let (queue, pool) = (Mutex::new(queue), Pool { jobs: Mutex::new(Some(jobs)), size: sessions.len() });
    let outcome = std::thread::scope(|scope| {
        for &db in &sessions {
            let queue = &queue;
            scope.spawn(move || write_jobs(db, queue));
        }
        let lanes: Vec<_> = sources
            .iter()
            .map(|&source| {
                let lane = Lane { run, source, pool: &pool, book: &book, halt: &halt };
                let waiting = &waiting;
                scope.spawn(move || -> Result<Outcome> {
                    loop {
                        if lane.stopped() {
                            return Ok(Outcome::Stopped);
                        }
                        let Some(table) = waiting.lock().unwrap().pop_front() else {
                            return Ok(Outcome::Finished);
                        };
                        match copy_table(&lane, table) {
                            Ok(Outcome::Finished) => {}
                            Ok(Outcome::Stopped) => return Ok(Outcome::Stopped),
                            Err(err) => {
                                // The others stop after their batches.
                                lane.halt.store(true, Ordering::SeqCst);
                                return Err(err);
                            }
                        }
                    }
                })
            })
            .collect();
        let ended: Vec<Result<Outcome>> =
            lanes.into_iter().map(|lane| lane.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect();
        // The writers finish.
        pool.close();
        let mut outcome = Ok(Outcome::Finished);
        for ended in ended {
            match ended {
                Err(err) if outcome.is_ok() => outcome = Err(err),
                Ok(Outcome::Stopped) if outcome.is_ok() => outcome = Ok(Outcome::Stopped),
                _ => {}
            }
        }
        outcome
    });
    for source in &sources {
        let _ = source.execute("ROLLBACK");
    }
    outcome
}

/// The MySQL sessions that copy, each with its snapshot open: `source`,
/// with the readers when their snapshots can be made to see the same
/// moment as its (see [`align`]); otherwise `source` alone.
fn snapshots<'a>(run: &Run<'a>) -> Result<Vec<&'a dyn Database>> {
    let mut sessions = vec![run.source];
    // Where the keys are made before the rows, parents are filled first,
    // one table at a time.
    if run.plan.options.phase != Phase::DataOnly {
        sessions.extend(run.readers.iter().copied());
    }
    for session in &sessions {
        session.execute(SQL_MODE)?;
        session.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    }
    if sessions.len() > 1 {
        match align(&sessions) {
            Ok(how) => {
                run.say(format!("Copying {} tables at once from MySQL snapshots of one moment: {how}.", sessions.len()));
                return Ok(sessions);
            }
            Err(why) => run.say(format!("Copying one table at a time: {why}.")),
        }
    }
    begin(run.source)?;
    Ok(vec![run.source])
}

/// One consistent snapshot, read only where the server can say so.
fn begin(source: &dyn Database) -> Result<()> {
    if source.execute("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY").is_err() {
        source.execute("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;
    }
    Ok(())
}

/// Open a snapshot on every session so that each sees the same moment, and
/// say how that's known; or why it couldn't be, with none left open.
///
/// No transaction committed while they opened if the binary log stood
/// still from a moment before the first opened to after the last (as on
/// RDS, which allows no global lock). Otherwise every write waits under a
/// global read lock while they open, for a second at most.
fn align(sessions: &[&dyn Database]) -> std::result::Result<&'static str, String> {
    let first = sessions[0];
    let open = || -> Result<()> {
        // All at once, so the moment they open in is short.
        std::thread::scope(|scope| {
            let opening: Vec<_> = sessions.iter().map(|&session| scope.spawn(move || begin(session))).collect();
            opening.into_iter().try_for_each(|opened| opened.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        })
    };
    let close = || {
        for session in sessions {
            let _ = session.execute("ROLLBACK");
        }
    };
    let opened = |result: Result<()>| result.map_err(|err| format!("a snapshot didn't open: {}", tm_core::error_text(&err)));
    // MySQL 8.2 on, then MariaDB and older MySQL.
    let show = ["SHOW BINARY LOG STATUS", "SHOW MASTER STATUS"].into_iter().find(|sql| first.execute(sql).is_ok());
    let position = || show.and_then(|sql| first.execute(sql).ok()).and_then(|result| result.rows.into_iter().next());
    let mut why = "MySQL wouldn't show where its binary log is (that needs a binary log and the REPLICATION CLIENT privilege)";
    if position().is_some() {
        for attempt in 1..=10u64 {
            let before = position();
            std::thread::sleep(SETTLE);
            let settled = position();
            if before.is_some() && before == settled {
                if let Err(err) = opened(open()) {
                    close();
                    return Err(err);
                }
                if position() == settled {
                    return Ok("the binary log stood still while they opened");
                }
                close();
            }
            std::thread::sleep(Duration::from_millis(100 * attempt));
        }
        why = "MySQL kept committing writes while the snapshots opened";
    }
    let timeout = first
        .execute("SELECT @@SESSION.lock_wait_timeout")
        .ok()
        .and_then(|result| result.rows.into_iter().next()?.into_iter().next())
        .and_then(|value| match value {
            Value::Int(n) => Some(n.to_string()),
            Value::Text(text) => Some(text),
            _ => None,
        });
    let _ = first.execute("SET SESSION lock_wait_timeout = 1");
    let locked = first.execute("FLUSH TABLES WITH READ LOCK").is_ok();
    let result = locked.then(|| opened(open()));
    if locked {
        let _ = first.execute("UNLOCK TABLES");
    }
    if let Some(timeout) = timeout {
        let _ = first.execute(&format!("SET SESSION lock_wait_timeout = {timeout}"));
    }
    match result {
        Some(Ok(())) => Ok("a global read lock held every write back while they opened"),
        Some(Err(err)) => {
            close();
            Err(err)
        }
        None => Err(format!("{why}, and a global read lock wasn't allowed (that needs RELOAD)")),
    }
}

/// The checkpoint, shared by the tables copied at once, and saving it.
struct Book<'a> {
    inner: Mutex<(&'a mut Checkpoint, &'a mut (dyn FnMut(&Checkpoint) + Send))>,
}

impl Book<'_> {
    fn with<R>(&self, f: impl FnOnce(&mut Checkpoint) -> R) -> R {
        let mut inner = self.inner.lock().unwrap();
        f(&mut *inner.0)
    }

    /// Change the checkpoint, then save it.
    fn save(&self, f: impl FnOnce(&mut Checkpoint)) {
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        f(&mut *inner.0);
        (inner.1)(&*inner.0);
    }
}

/// The PostgreSQL sessions, writing batches for every table being copied.
struct Pool {
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
    size: usize,
}

impl Pool {
    fn send(&self, job: Job) {
        if let Some(jobs) = &*self.jobs.lock().unwrap() {
            jobs.send(job).expect("the writers wait for batches");
        }
    }

    fn close(&self) {
        self.jobs.lock().unwrap().take();
    }
}

/// A MySQL session copying tables, one after another.
struct Lane<'a, 'b> {
    run: &'a Run<'a>,
    source: &'a dyn Database,
    pool: &'a Pool,
    book: &'a Book<'b>,
    /// Another table failed: the rest stop.
    halt: &'a AtomicBool,
}

impl Lane<'_, '_> {
    fn stopped(&self) -> bool {
        self.run.stopped() || self.halt.load(Ordering::SeqCst)
    }
}

/// Write batches as they come, from any table, until the pool closes.
fn write_jobs(db: &dyn Database, queue: &Mutex<mpsc::Receiver<Job>>) {
    loop {
        let Ok(job) = queue.lock().unwrap().recv() else { return };
        let began = Instant::now();
        let to = &job.to;
        let written = if job.replay {
            write_replayed(db, &to.target, &to.columns, &job.data)
        } else {
            db.copy_in(&to.copy_sql, &job.data).map(|_| ())
        };
        let written = written.with_context(|| format!("writing {}", to.name));
        // Unheard only once the table's copy has ended.
        let _ = job.answer.send(Answer { seq: job.seq, written, took: began.elapsed() });
    }
}

fn copy_table(lane: &Lane, table: &TablePlan) -> Result<Outcome> {
    let run = lane.run;
    let name = table.name.as_str();
    let target = qualified(run.schema(), name);
    run.table(name, |t| t.state = TableState::Copying);
    run.show_copying();
    let started = lane.book.with(|c| c.tables.contains_key(name));
    let keyless = table.key.is_empty();
    if started && keyless {
        // A table with no key can't continue part way: copy it again.
        run.target.execute(&format!("TRUNCATE {target}")).with_context(|| format!("emptying {name} to copy it again"))?;
        lane.book.with(|c| c.tables.insert(name.to_string(), TableCheckpoint::default()));
        run.table(name, |t| t.copied = 0);
    } else if !started {
        lane.book.with(|c| c.tables.insert(name.to_string(), TableCheckpoint::default()));
    }
    lane.book.save(|_| {});

    let select: Vec<String> = table.columns.iter().map(|c| quote_my(&c.name)).collect();
    let select = select.join(", ");
    let columns: Vec<String> = table.columns.iter().map(|c| quote_pg(&c.name)).collect();
    let columns = columns.join(", ");
    let kinds: Vec<copy::Kind> = table.columns.iter().map(|c| c.kind).collect();
    let key: Vec<(String, String)> =
        table.key.iter().zip(&table.key_types).map(|(&ix, t)| (table.columns[ix].name.clone(), t.clone())).collect();
    let batch_size = run.plan.options.batch_size.max(1);
    let copy_sql = format!("COPY {target} ({columns}) FROM STDIN");
    // Where the keys are made before the rows (a data-only run), a table
    // whose rows point at one another is written in order, a batch at a
    // time.
    let in_order = run.plan.options.phase == Phase::DataOnly && table.parents.contains(&table.name);
    let capacity = if in_order { 1 } else { lane.pool.size };
    let to = Arc::new(Writes { name: name.to_string(), target: target.clone(), columns: columns.clone(), copy_sql });
    let saved = lane.book.with(|c| c.tables[name].clone());
    let after: Option<Vec<Value>> = saved.after.as_ref().map(|keys| keys.iter().map(Value::from).collect());
    // Rows a stopped run may have written past its checkpoint are written
    // again skipping those there: up to the last row it sent, or, from a
    // run that didn't say, the first batch.
    let until: Option<Vec<Value>> =
        saved.sent.as_ref().filter(|_| started).map(|keys| keys.iter().map(Value::from).collect());
    let replay_first = started && !keyless && until.is_none();
    let began = Instant::now();
    let mut copied_now = 0u64;
    let mut changed = Changed::default();
    let mut written = Duration::ZERO;

    // The reader encodes as it goes, and the writers do nothing but write.
    let outcome = std::thread::scope(|scope| -> Result<(Outcome, Times)> {
        let (tx, rx) = mpsc::sync_channel::<Result<Batch>>(2);
        let source = lane.source;
        let (select, key, kinds) = (&select, &key, &kinds);
        let reader = scope.spawn(move || -> Times {
            let mut times = Times::default();
            let encode = |rows: &[Vec<Value>], replay: bool, times: &mut Times| -> Result<Batch> {
                let began = Instant::now();
                let mut batch = Batch { rows: rows.len() as u64, replay, ..Default::default() };
                copy::encode(rows, kinds, &mut batch.data, &mut batch.changed)
                    .with_context(|| format!("converting a row of {name}"))?;
                if let Some(last) = rows.last().filter(|_| !keyless) {
                    batch.last = Some(table.key.iter().map(|&ix| Key::from(&last[ix])).collect());
                }
                times.convert += began.elapsed();
                Ok(batch)
            };
            // False once nothing more is wanted.
            let send = |batch: Result<Batch>, times: &mut Times| -> bool {
                let began = Instant::now();
                let sent = tx.send(batch).is_ok();
                times.waiting += began.elapsed();
                sent
            };
            if keyless {
                let sql = format!("SELECT {select} FROM {}", quote_my(name));
                let mut mark = Instant::now();
                let read = source.stream(&sql, batch_size, &mut |rows| {
                    times.read += mark.elapsed();
                    let batch = encode(&rows, false, &mut times);
                    let more = !lane.stopped() && send(batch, &mut times);
                    mark = Instant::now();
                    Ok(more)
                });
                if let Err(err) = read {
                    send(Err(err.context(format!("reading {name}"))), &mut times);
                }
                return times;
            }
            let (mut after, mut until, mut replay_first) = (after, until, replay_first);
            while !lane.stopped() {
                let sql = mysql::batch_sql(name, select, key, after.as_deref(), until.as_deref(), batch_size);
                let reading = Instant::now();
                let rows = match source.execute(&sql) {
                    Ok(result) => result.rows,
                    Err(err) => {
                        send(Err(err.context(format!("reading {name}"))), &mut times);
                        return times;
                    }
                };
                times.read += reading.elapsed();
                let replay = until.is_some() || std::mem::take(&mut replay_first);
                let full = rows.len() == batch_size;
                if let Some(last) = rows.last() {
                    after = Some(table.key.iter().map(|&ix| last[ix].clone()).collect());
                    if !send(encode(&rows, replay, &mut times), &mut times) {
                        return times;
                    }
                }
                if !full {
                    // Past the rows to write again, on to the rest.
                    if until.take().is_none() {
                        return times;
                    }
                }
            }
            times
        });

        let (answer, answers) = mpsc::channel::<Answer>();
        let mut flight = InFlight::default();
        let mut failed: Option<anyhow::Error> = None;
        let (mut stopped, mut read_all) = (false, false);
        loop {
            // Answers: one while every writer is busy, all of them once
            // nothing more is to be sent.
            while flight.writing() > 0 && (read_all || stopped || failed.is_some() || flight.writing() >= capacity) {
                let Answer { seq, written: result, took } = answers.recv().expect("each writer answers for its batch");
                written += took;
                if let Err(err) = result {
                    flight.fail(seq);
                    failed.get_or_insert(err);
                    continue;
                }
                let (n, rows, last) = flight.land(seq);
                copied_now += n;
                run.table(name, |t| t.copied += n);
                lane.book.with(|c| {
                    let saved = c.tables.get_mut(name).unwrap();
                    saved.copied += rows;
                    if last.is_some() {
                        saved.after = last;
                    }
                });
            }
            if read_all || stopped || failed.is_some() {
                break;
            }
            if lane.stopped() {
                stopped = true;
                continue;
            }
            let batch = match rx.recv() {
                Ok(Ok(batch)) => batch,
                // Stop may have cancelled the read.
                Ok(Err(_)) if lane.stopped() => {
                    stopped = true;
                    continue;
                }
                Ok(Err(err)) => {
                    failed = Some(err);
                    continue;
                }
                Err(_) => {
                    read_all = true;
                    continue;
                }
            };
            changed.add(&batch.changed);
            let seq = flight.send(batch.rows, batch.last.clone());
            // Saved before it's written, so a run that ends meanwhile knows
            // it may be there. A keyless table starts again when resumed:
            // its count is all a checkpoint would add.
            if !keyless {
                lane.book.save(|c| c.tables.get_mut(name).unwrap().sent = batch.last);
            }
            lane.pool.send(Job { seq, data: batch.data, replay: batch.replay, to: to.clone(), answer: answer.clone() });
        }
        // A reader waiting to hand over a batch hears that none is wanted.
        drop(rx);
        let times = reader.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        if !keyless {
            lane.book.save(|_| {});
        }
        match failed {
            Some(err) => Err(err),
            None => Ok((if stopped || lane.stopped() { Outcome::Stopped } else { Outcome::Finished }, times)),
        }
    });
    let (outcome, times) = match outcome {
        Ok(ended) => ended,
        Err(err) => {
            run.table(name, |t| t.state = TableState::Failed);
            run.fail(tm_core::error_text(&err));
            run.show_copying();
            return Err(err);
        }
    };
    for (column, count) in table.columns.iter().zip(&changed.nul_bytes).filter(|(_, n)| **n > 0) {
        run.say(format!("{name}.{}: dropped NUL bytes from {} value{}.", column.name, group(*count), if *count == 1 { "" } else { "s" }));
    }
    for (column, count) in table.columns.iter().zip(&changed.zero_dates).filter(|(_, n)| **n > 0) {
        run.say(format!("{name}.{}: {} zero date{} became NULL.", column.name, group(*count), if *count == 1 { "" } else { "s" }));
    }
    if outcome == Outcome::Stopped {
        run.table(name, |t| t.state = TableState::Waiting);
        run.show_copying();
        lane.book.save(|_| {});
        return Ok(Outcome::Stopped);
    }
    lane.book.save(|c| c.tables.get_mut(name).unwrap().done = true);
    run.say(copied_line(name, copied_now, began.elapsed(), &times, written, lane.pool.size));
    // Statistics now rather than when autovacuum comes round, so the
    // foreign keys checked later, and the first queries, plan with them.
    // It reads a sample, so a big table takes seconds at most.
    if let Err(err) = run.target.execute(&format!("ANALYZE {target}")) {
        run.fail(format!("{name} wasn't analyzed: {err}", err = tm_core::error_text(&err)));
    }
    run.table(name, |t| t.state = TableState::Done);
    run.show_copying();
    Ok(Outcome::Finished)
}

/// Where a table's reading thread spent its time.
#[derive(Debug, Default)]
struct Times {
    /// Waiting for MySQL's rows.
    read: Duration,
    /// Encoding them for COPY.
    convert: Duration,
    /// Waiting for PostgreSQL's sessions to take a batch.
    waiting: Duration,
}

/// What copying a table took, and where the time went: on reading MySQL,
/// converting rows, or waiting for PostgreSQL to take them.
fn copied_line(name: &str, rows: u64, wall: Duration, times: &Times, written: Duration, sessions: usize) -> String {
    let mut line = format!("Copied {name}: {} row{} in {}", group(rows), if rows == 1 { "" } else { "s" }, span(wall));
    if wall < Duration::from_secs(1) {
        line.push('.');
        return line;
    }
    let share = |part: Duration| (part.as_secs_f64() / wall.as_secs_f64() * 100.).round() as u64;
    line.push_str(&format!(
        ", {} rows/s. Reading MySQL took {}% of that, converting rows {}%, waiting for PostgreSQL {}%; PostgreSQL wrote for {}{}.",
        group((rows as f64 / wall.as_secs_f64()) as u64),
        share(times.read),
        share(times.convert),
        share(times.waiting),
        span(written),
        if sessions > 1 { format!(" across {sessions} sessions") } else { String::new() },
    ));
    line
}

/// `420 ms`, `12.5s`, `5m47s`, `1h02m`.
fn span(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0 => format!("{} ms", d.as_millis()),
        1..=59 => format!("{:.1}s", d.as_secs_f64()),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// A table's statements, for whichever writer takes its batches.
struct Writes {
    name: String,
    target: String,
    columns: String,
    copy_sql: String,
}

/// A batch for a writer.
struct Job {
    seq: u64,
    data: Vec<u8>,
    /// It may be in the table already: rows there are skipped.
    replay: bool,
    to: Arc<Writes>,
    answer: mpsc::Sender<Answer>,
}

/// How writing a batch went, and how long it took.
struct Answer {
    seq: u64,
    written: Result<()>,
    took: Duration,
}

/// Batches sent to the writers, landing in any order. The checkpoint moves
/// past a batch once it and every batch before it have landed.
#[derive(Default)]
struct InFlight {
    /// By the order sent: its rows, the key of its last, how it went.
    sent: BTreeMap<u64, (u64, Option<Vec<Key>>, Flight)>,
    next: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Flight {
    Writing,
    Landed,
    Failed,
}

impl InFlight {
    fn send(&mut self, rows: u64, last: Option<Vec<Key>>) -> u64 {
        let seq = self.next;
        self.next += 1;
        self.sent.insert(seq, (rows, last, Flight::Writing));
        seq
    }

    /// Batch `seq` landed: its rows, then the rows and last key the
    /// checkpoint moves past.
    fn land(&mut self, seq: u64) -> (u64, u64, Option<Vec<Key>>) {
        let own = self.sent.get_mut(&seq).map_or(0, |batch| {
            batch.2 = Flight::Landed;
            batch.0
        });
        let (mut rows, mut last) = (0, None);
        while let Some(first) = self.sent.first_entry() {
            if first.get().2 != Flight::Landed {
                break;
            }
            let (n, key, _) = first.remove();
            rows += n;
            if key.is_some() {
                last = key;
            }
        }
        (own, rows, last)
    }

    /// Batch `seq` wasn't written: the checkpoint stays before it.
    fn fail(&mut self, seq: u64) {
        if let Some(batch) = self.sent.get_mut(&seq) {
            batch.2 = Flight::Failed;
        }
    }

    /// Batches a writer has yet to answer for.
    fn writing(&self) -> usize {
        self.sent.values().filter(|batch| batch.2 == Flight::Writing).count()
    }
}

/// Rows read and encoded for `COPY`, on their way to be written.
#[derive(Default)]
struct Batch {
    data: Vec<u8>,
    rows: u64,
    /// It may be in the table already.
    replay: bool,
    /// The key of the last row, for the checkpoint; none without a key.
    last: Option<Vec<Key>>,
    changed: Changed,
}

/// A batch that may be partly in the table already: staged in a temporary
/// table, then inserted skipping rows whose key is there.
fn write_replayed(target: &dyn Database, table: &str, columns: &str, data: &[u8]) -> Result<()> {
    target.execute(&format!(
        "DROP TABLE IF EXISTS pg_temp._tm_replay; CREATE TEMP TABLE _tm_replay AS SELECT {columns} FROM {table} WITH NO DATA"
    ))?;
    target.copy_in(&format!("COPY pg_temp._tm_replay ({columns}) FROM STDIN"), data)?;
    target.execute(&format!(
        "INSERT INTO {table} ({columns}) SELECT {columns} FROM pg_temp._tm_replay ON CONFLICT DO NOTHING; DROP TABLE pg_temp._tm_replay"
    ))?;
    Ok(())
}

/// Indexes, foreign keys and comments, each on its own: one that fails is
/// set aside for a person, with why.
fn finish_structure(run: &Run) -> Result<()> {
    let plan = run.plan;
    let set_aside = |table: &str, reason: String, sql: String| {
        run.status.lock().unwrap().manual.push(Manual { table: Some(table.to_string()), reason, sql });
    };
    run.step("Making indexes");
    let mut made = 0;
    for table in &plan.tables {
        for sql in &table.indexes {
            match run.target.execute(sql) {
                Ok(_) => made += 1,
                Err(err) => {
                    run.fail(format!("An index on {} failed: {err}", table.name, err = tm_core::error_text(&err)));
                    set_aside(&table.name, format!("This index on {} failed: {err}", table.name, err = tm_core::error_text(&err)), format!("{sql};"));
                }
            }
        }
    }
    if made > 0 {
        run.say(format!("Made {made} index{}.", if made == 1 { "" } else { "es" }));
    }

    run.step("Adding foreign keys");
    let mut added = 0;
    for table in &plan.tables {
        for fk in &table.foreign_keys {
            let exists = run.target.execute(&format!(
                "SELECT 1 FROM pg_constraint WHERE conrelid = to_regclass({}) AND conname = {}",
                pg_literal(&qualified(run.schema(), &table.name)),
                pg_literal(&fk.name)
            ))?;
            if !exists.rows.is_empty() {
                continue;
            }
            match run.target.execute(&fk.sql) {
                Ok(_) => added += 1,
                Err(err) => {
                    run.fail(format!("The foreign key {}.{} failed: {err}", table.name, fk.name, err = tm_core::error_text(&err)));
                    set_aside(
                        &table.name,
                        format!("The foreign key {} failed: {err}. Rows it would refuse: {};", fk.name, fk.orphans, err = tm_core::error_text(&err)),
                        format!("{};", fk.sql),
                    );
                }
            }
        }
    }
    if added > 0 {
        run.say(format!("Added {added} foreign key{}.", if added == 1 { "" } else { "s" }));
    }

    run.step("Adding comments");
    for table in &plan.tables {
        for sql in &table.comments {
            if let Err(err) = run.target.execute(sql) {
                run.fail(format!("A comment on {} failed: {err}", table.name, err = tm_core::error_text(&err)));
            }
        }
    }
    Ok(())
}

/// The views, routines and triggers, each in a transaction of its own. A
/// view on a view made later fails at first: they go round again while
/// any more succeed. What still fails goes to Manual SQL.
fn make_objects(run: &Run) {
    let plan = run.plan;
    if plan.objects.is_empty() {
        return;
    }
    run.step("Making views, routines and triggers");
    let mut waiting: Vec<&crate::ObjectPlan> = plan.objects.iter().collect();
    let mut made = 0;
    loop {
        let before = waiting.len();
        let mut failed = Vec::new();
        for object in waiting {
            match run.target.execute_in_transaction(&object.statements) {
                Ok(_) => made += 1,
                Err(err) => failed.push((object, err)),
            }
        }
        if failed.is_empty() || failed.len() == before || run.stopped() {
            for (object, err) in failed {
                run.fail(format!("The {} {} failed: {err}", object.kind, object.name, err = tm_core::error_text(&err)));
                run.status.lock().unwrap().manual.push(Manual {
                    table: object.table.clone(),
                    reason: format!("The {} {} was translated, but PostgreSQL refused it: {err}", object.kind, object.name, err = tm_core::error_text(&err)),
                    sql: object.script().trim_end().to_string(),
                });
            }
            break;
        }
        waiting = failed.into_iter().map(|(object, _)| object).collect();
    }
    if made > 0 {
        run.say(format!("Made {made} view{}, routine{0} and trigger{0} in all.", if made == 1 { "" } else { "s" }));
    }
}

/// `1234567` as `1,234,567`.
pub fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Every statement a person should look at, as one SQL file.
pub fn manual_sql(plan: &Plan, status: &Status) -> String {
    let mut out = format!(
        "-- Left for review after migrating MySQL {} to PostgreSQL schema {}.\n-- Read each statement before running it.\n",
        plan.database,
        plan.options.schema.trim()
    );
    for manual in plan.manual.iter().chain(&status.manual) {
        out.push('\n');
        for line in manual.reason.lines() {
            out.push_str(&format!("-- {line}\n"));
        }
        out.push_str(&manual.sql);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::ColumnPlan;
    use tm_core::{ColumnInfo, QueryResult, TableInfo};

    /// MySQL and PostgreSQL in one: answers the reads, records the writes.
    #[derive(Default)]
    struct Fake {
        rows: Vec<Vec<Value>>,
        log: Mutex<Vec<String>>,
        copied: Mutex<Vec<String>>,
        fail_copy_after: Option<usize>,
        /// Statements it refuses, by how they start.
        refuse: Vec<&'static str>,
        /// Where its binary log is, call after call (staying at the last);
        /// none for a server without one.
        binlog: Mutex<VecDeque<i64>>,
    }

    impl Database for Fake {
        fn dialect(&self) -> tm_core::Dialect {
            tm_core::Dialect::Mysql
        }
        fn tables(&self) -> Result<Vec<TableInfo>> {
            Ok(vec![])
        }
        fn columns(&self, _: &TableInfo) -> Result<Vec<ColumnInfo>> {
            Ok(vec![])
        }
        fn execute(&self, sql: &str) -> Result<QueryResult> {
            self.log.lock().unwrap().push(sql.to_string());
            if self.refuse.iter().any(|refused| sql.starts_with(refused)) {
                anyhow::bail!("refused");
            }
            let mut result = QueryResult::default();
            if sql == "SHOW BINARY LOG STATUS" {
                let mut binlog = self.binlog.lock().unwrap();
                let at = if binlog.len() > 1 { binlog.pop_front() } else { binlog.front().copied() };
                result.rows = at.map(|at| vec![Value::from("binlog.000001"), Value::Int(at)]).into_iter().collect();
            }
            if sql.starts_with("SELECT `id`") {
                // Keyset reads over ids 1..=rows, up to one at most.
                let bound = |op: &str| {
                    let after = sql.split(&format!("`id` {op} ")).nth(1)?;
                    Some(after.split(')').next().unwrap().parse::<i64>().unwrap())
                };
                let (after, until) = (bound(">").unwrap_or(0), bound("<").unwrap_or(i64::MAX));
                let limit: usize = sql.rsplit("LIMIT ").next().unwrap().parse().unwrap();
                let wanted = |r: &&Vec<Value>| matches!(r[0], Value::Int(n) if n > after && n <= until);
                result.rows = self.rows.iter().filter(wanted).take(limit).cloned().collect();
            }
            Ok(result)
        }
        fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
            self.log.lock().unwrap().extend(statements.iter().cloned());
            Ok(0)
        }
        fn copy_in(&self, statement: &str, data: &[u8]) -> Result<u64> {
            let mut copied = self.copied.lock().unwrap();
            if self.fail_copy_after == Some(copied.len()) {
                anyhow::bail!("connection lost");
            }
            copied.push(format!("{statement}\n{}", String::from_utf8_lossy(data)));
            Ok(0)
        }
    }

    fn plan() -> Plan {
        let column = |name: &str, kind| ColumnPlan {
            name: name.into(),
            source_type: "int".into(),
            target_type: "INTEGER".into(),
            kind,
            note: None,
        };
        Plan {
            database: "shop".into(),
            options: Options { batch_size: 2, ..Default::default() },
            tables: vec![TablePlan {
                name: "t".into(),
                rows: 5,
                bytes: 0,
                columns: vec![column("id", copy::Kind::Plain), column("ok", copy::Kind::Bool)],
                key: vec![0],
                key_types: vec!["int".into()],
                create: "CREATE TABLE t".into(),
                indexes: vec!["CREATE INDEX i".into()],
                foreign_keys: vec![],
                parents: vec![],
                comments: vec![],
                sequence: Some("SELECT setval".into()),
                exists: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn copies_in_batches_and_resumes() {
        let rows: Vec<Vec<Value>> = (1..=5).map(|n| vec![Value::Int(n), Value::Int(n % 2)]).collect();
        let plan = plan();
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        // The third batch fails to write.
        let db = Fake { rows: rows.clone(), fail_copy_after: Some(2), ..Default::default() };
        let run_ = Run { source: &db, readers: vec![], target: &db, writers: vec![], plan: &plan, stop: &stop, status: &status };
        let mut checkpoint = Checkpoint::default();
        let mut saves = 0;
        assert!(run(&run_, &mut checkpoint, &mut |_| saves += 1).is_err());
        assert!(checkpoint.structure);
        assert_eq!(checkpoint.tables["t"].copied, 4);
        assert_eq!(checkpoint.tables["t"].after, Some(vec![Key::Int(4)]));
        assert_eq!(checkpoint.tables["t"].sent, Some(vec![Key::Int(5)]));
        assert_eq!(status.lock().unwrap().tables[0].state, TableState::Failed);
        assert_eq!(db.copied.lock().unwrap()[0], "COPY \"public\".\"t\" (\"id\", \"ok\") FROM STDIN\n1\tt\n2\tf\n");
        let log = db.log.lock().unwrap().clone();
        assert!(log.iter().any(|l| l.starts_with("START TRANSACTION WITH CONSISTENT SNAPSHOT")));
        assert_eq!(log.last().unwrap(), "ROLLBACK", "the snapshot ends");

        // Resume: reads after id 4, writes that batch skipping what's there.
        let db = Fake { rows, ..Default::default() };
        let run_ = Run { source: &db, readers: vec![], target: &db, writers: vec![], plan: &plan, stop: &stop, status: &status };
        assert_eq!(run(&run_, &mut checkpoint, &mut |_| {}).unwrap(), Outcome::Finished);
        let log = db.log.lock().unwrap().clone();
        assert!(!log.iter().any(|l| l == "CREATE TABLE t"), "made before");
        assert!(log.iter().any(|l| l.contains("WHERE ((`id` > 4)) AND ((`id` < 5) OR (`id` = 5))")), "{log:#?}");
        assert!(log.iter().any(|l| l.contains("WHERE (`id` > 5)")));
        assert!(log.iter().any(|l| l.contains("ON CONFLICT DO NOTHING")));
        assert_eq!(db.copied.lock().unwrap()[0], "COPY pg_temp._tm_replay (\"id\", \"ok\") FROM STDIN\n5\tt\n");
        assert!(log.iter().any(|l| l == "CREATE INDEX i") && log.iter().any(|l| l == "SELECT setval"));
        assert!(checkpoint.data && checkpoint.tables["t"].done);
        assert_eq!(checkpoint.tables["t"].copied, 5);
    }

    #[test]
    fn stops_between_batches() {
        let rows: Vec<Vec<Value>> = (1..=5).map(|n| vec![Value::Int(n), Value::Int(0)]).collect();
        let plan = plan();
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        let db = Fake { rows, ..Default::default() };
        let run_ = Run { source: &db, readers: vec![], target: &db, writers: vec![], plan: &plan, stop: &stop, status: &status };
        let mut checkpoint = Checkpoint::default();
        let outcome = run(&run_, &mut checkpoint, &mut |c| {
            if c.tables.get("t").is_some_and(|t| t.copied >= 2) {
                stop.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
        assert_eq!(outcome, Outcome::Stopped);
        // The batch sent before Stop is written: none is left half done.
        assert_eq!(checkpoint.tables["t"].copied, 4);
        assert!(!checkpoint.data && !checkpoint.tables["t"].done);
        assert!(!db.log.lock().unwrap().iter().any(|l| l == "CREATE INDEX i"), "indexes wait for the rows");
    }

    #[test]
    fn the_checkpoint_waits_for_the_batches_before() {
        let key = |n| Some(vec![Key::Int(n)]);
        let mut flight = InFlight::default();
        let (a, b, c) = (flight.send(2, key(2)), flight.send(2, key(4)), flight.send(1, key(5)));
        assert_eq!(flight.writing(), 3);
        assert_eq!(flight.land(b), (2, 0, None), "the one before it is still being written");
        assert_eq!(flight.land(a), (2, 4, key(4)));
        assert_eq!(flight.land(c), (1, 1, key(5)));
        assert_eq!(flight.writing(), 0);

        // One that fails holds the checkpoint before it, whatever lands after.
        let (d, e) = (flight.send(2, key(7)), flight.send(2, key(9)));
        flight.fail(d);
        assert_eq!(flight.land(e), (2, 0, None));
        assert_eq!(flight.writing(), 0);
    }

    #[test]
    fn several_sessions_write_every_batch_once() {
        let rows: Vec<Vec<Value>> = (1..=9).map(|n| vec![Value::Int(n), Value::Int(0)]).collect();
        let plan = plan();
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        let (db, one, two) = (Fake { rows, ..Default::default() }, Fake::default(), Fake::default());
        let writers: Vec<&dyn Database> = vec![&one, &two];
        let run_ = Run { source: &db, readers: vec![], target: &db, writers, plan: &plan, stop: &stop, status: &status };
        let mut checkpoint = Checkpoint::default();
        assert_eq!(run(&run_, &mut checkpoint, &mut |_| {}).unwrap(), Outcome::Finished);
        let mut written: Vec<String> =
            [&db, &one, &two].iter().flat_map(|db| db.copied.lock().unwrap().clone()).collect();
        written.sort();
        let rows: Vec<&str> = written.iter().flat_map(|copy| copy.lines().skip(1)).collect();
        assert_eq!(rows, ["1\tf", "2\tf", "3\tf", "4\tf", "5\tf", "6\tf", "7\tf", "8\tf", "9\tf"]);
        let saved = &checkpoint.tables["t"];
        assert_eq!(saved.copied, 9);
        assert_eq!((saved.after.clone(), saved.sent.clone()), (Some(vec![Key::Int(9)]), Some(vec![Key::Int(9)])));
        let said = |l: &LogLine| l.text == "Writing rows from 3 PostgreSQL sessions at once.";
        assert!(status.lock().unwrap().log.iter().any(said));
    }

    #[test]
    fn a_resumed_run_writes_again_what_may_have_landed() {
        let rows: Vec<Vec<Value>> = (1..=9).map(|n| vec![Value::Int(n), Value::Int(0)]).collect();
        let plan = plan();
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        let db = Fake { rows, ..Default::default() };
        let run_ = Run { source: &db, readers: vec![], target: &db, writers: vec![], plan: &plan, stop: &stop, status: &status };
        // Rows up to 2 landed, and batches were sent up to 6.
        let started =
            TableCheckpoint { copied: 2, after: Some(vec![Key::Int(2)]), sent: Some(vec![Key::Int(6)]), done: false };
        let mut checkpoint = Checkpoint { structure: true, ..Default::default() };
        checkpoint.tables.insert("t".into(), started);
        assert_eq!(run(&run_, &mut checkpoint, &mut |_| {}).unwrap(), Outcome::Finished);
        let log = db.log.lock().unwrap().clone();
        assert!(log.iter().any(|l| l.contains("WHERE ((`id` > 2)) AND ((`id` < 6) OR (`id` = 6))")), "{log:#?}");
        let copied = db.copied.lock().unwrap().clone();
        assert_eq!(
            copied,
            [
                "COPY pg_temp._tm_replay (\"id\", \"ok\") FROM STDIN\n3\tf\n4\tf\n",
                "COPY pg_temp._tm_replay (\"id\", \"ok\") FROM STDIN\n5\tf\n6\tf\n",
                "COPY \"public\".\"t\" (\"id\", \"ok\") FROM STDIN\n7\tf\n8\tf\n",
                "COPY \"public\".\"t\" (\"id\", \"ok\") FROM STDIN\n9\tf\n",
            ]
        );
        assert_eq!(checkpoint.tables["t"].copied, 9);
    }

    #[test]
    fn copies_tables_at_once_from_snapshots_of_one_moment() {
        let rows: Vec<Vec<Value>> = (1..=5).map(|n| vec![Value::Int(n), Value::Int(1)]).collect();
        let mut plan = plan();
        let table = plan.tables[0].clone();
        plan.tables = ["a", "b", "c"]
            .iter()
            .zip([(500, 1_000), (5, 9_000), (50, 2_000)])
            .map(|(name, (rows, bytes))| TablePlan { name: name.to_string(), rows, bytes, ..table.clone() })
            .collect();
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        // A commit landed while the first try's snapshots opened; the
        // second's saw the log stand still.
        let binlog = Mutex::new(VecDeque::from([1, 1, 1, 1, 2]));
        let source = Fake { rows: rows.clone(), binlog, ..Default::default() };
        let (one, two) = (Fake { rows: rows.clone(), ..Default::default() }, Fake { rows, ..Default::default() });
        let (target, writer) = (Fake::default(), Fake::default());
        let run_ = Run {
            source: &source,
            readers: vec![&one, &two],
            target: &target,
            writers: vec![&writer],
            plan: &plan,
            stop: &stop,
            status: &status,
        };
        let mut checkpoint = Checkpoint::default();
        assert_eq!(run(&run_, &mut checkpoint, &mut |_| {}).unwrap(), Outcome::Finished);
        let said: Vec<String> = status.lock().unwrap().log.iter().map(|l| l.text.clone()).collect();
        assert!(
            said.contains(&"Copying 3 tables at once from MySQL snapshots of one moment: the binary log stood still while they opened.".to_string()),
            "{said:#?}"
        );
        for session in [&source, &one, &two] {
            let log = session.log.lock().unwrap();
            assert_eq!(log.iter().filter(|l| l.starts_with("START TRANSACTION WITH CONSISTENT SNAPSHOT")).count(), 2, "{log:#?}");
            assert!(!log.iter().any(|l| l.starts_with("FLUSH TABLES")), "no lock was needed");
            // The first try's snapshots closed, the second's when the copy ended.
            assert_eq!(log.iter().filter(|l| *l == "ROLLBACK").count(), 2, "{log:#?}");
        }
        // Every row of every table, written once, by either session.
        let mut written: Vec<String> = [&target, &writer]
            .iter()
            .flat_map(|db| db.copied.lock().unwrap().clone())
            .flat_map(|copy| {
                let (statement, rows) = copy.split_once('\n').unwrap();
                let table = statement.split('"').nth(3).unwrap().to_string();
                rows.lines().map(move |row| format!("{table} {row}")).collect::<Vec<_>>()
            })
            .collect();
        written.sort();
        assert_eq!(written.len(), 15);
        written.dedup();
        assert_eq!(written.len(), 15);
        assert!(["a", "b", "c"].iter().all(|t| checkpoint.tables[*t].done && checkpoint.tables[*t].copied == 5));
        // The biggest went first: b, fewer rows but more bytes.
        let first = |db: &Fake| db.log.lock().unwrap().iter().find(|l| l.starts_with("SELECT `id`")).cloned();
        assert!(first(&source).is_some_and(|sql| sql.contains("FROM `b`")), "{:?}", first(&source));
    }

    #[test]
    fn copies_one_table_at_a_time_when_the_moment_cant_be_shared() {
        let rows: Vec<Vec<Value>> = (1..=3).map(|n| vec![Value::Int(n), Value::Int(0)]).collect();
        let plan = plan();
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        // No binary log, and no global lock allowed.
        let source = Fake { rows, refuse: vec!["FLUSH TABLES"], ..Default::default() };
        let reader = Fake::default();
        let run_ =
            Run { source: &source, readers: vec![&reader], target: &source, writers: vec![], plan: &plan, stop: &stop, status: &status };
        let mut checkpoint = Checkpoint::default();
        assert_eq!(run(&run_, &mut checkpoint, &mut |_| {}).unwrap(), Outcome::Finished);
        let said: Vec<String> = status.lock().unwrap().log.iter().map(|l| l.text.clone()).collect();
        let why = "Copying one table at a time: MySQL wouldn't show where its binary log is (that needs a binary log and \
                   the REPLICATION CLIENT privilege), and a global read lock wasn't allowed (that needs RELOAD).";
        assert!(said.iter().any(|l| l == why), "{said:#?}");
        assert_eq!(checkpoint.tables["t"].copied, 3);
        let log = reader.log.lock().unwrap();
        assert!(!log.iter().any(|l| l.starts_with("SELECT `id`")), "the reader read nothing: {log:#?}");
        assert_eq!(log.iter().filter(|l| l.starts_with("START TRANSACTION")).count(), 0, "{log:#?}");
        assert!(!source.log.lock().unwrap().iter().any(|l| l == "UNLOCK TABLES"), "no lock was taken");
    }

    #[test]
    fn says_where_a_tables_time_went() {
        let times = Times { read: Duration::from_secs(330), convert: Duration::from_secs(7), waiting: Duration::from_secs(10) };
        assert_eq!(
            copied_line("logs", 2_081_212, Duration::from_secs(347), &times, Duration::from_secs(70), 4),
            "Copied logs: 2,081,212 rows in 5m47s, 5,997 rows/s. Reading MySQL took 95% of that, converting rows 2%, \
             waiting for PostgreSQL 3%; PostgreSQL wrote for 1m10s across 4 sessions."
        );
        assert_eq!(copied_line("t", 1, Duration::from_millis(12), &Times::default(), Duration::ZERO, 1), "Copied t: 1 row in 12 ms.");
        assert_eq!(span(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(span(Duration::from_secs(3_720)), "1h02m");
    }

    #[test]
    fn writes_the_manual_file_and_numbers() {
        let mut plan = plan();
        plan.manual.push(Manual { table: None, reason: "Two\nlines".into(), sql: "SELECT 1;".into() });
        let sql = manual_sql(&plan, &Status::default());
        assert!(sql.ends_with("\n-- Two\n-- lines\nSELECT 1;\n"), "{sql}");
        assert_eq!(group(1_234_567), "1,234,567");
        assert_eq!(group(12), "12");
    }

    #[test]
    fn data_only_fills_parents_first() {
        let mut plan = plan();
        let table = plan.tables[0].clone();
        plan.options.phase = Phase::DataOnly;
        plan.tables = vec![
            TablePlan { name: "a".into(), parents: vec!["b".into(), "a".into()], ..table.clone() },
            TablePlan { name: "b".into(), parents: vec!["c".into()], ..table.clone() },
            TablePlan { name: "c".into(), ..table },
        ];
        let order: Vec<&str> = copy_order(&plan).iter().map(|t| t.name.as_str()).collect();
        assert_eq!(order, ["c", "b", "a"]);
    }
}
