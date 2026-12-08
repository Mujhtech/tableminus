//! Carrying out a plan: the tables, then the rows from one MySQL snapshot,
//! read and written at once, then indexes, keys, comments and identities.
//! A checkpoint after every batch lets a stopped run pick up where it was.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Instant, SystemTime},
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
    pub copied: u64,
    /// The key of the last row copied.
    pub after: Option<Vec<Key>>,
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
    /// The PostgreSQL database, on a connection of its own.
    pub target: &'a dyn Database,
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

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn schema(&self) -> &str {
        self.plan.options.schema.trim()
    }
}

/// Run `plan` from `checkpoint` (empty for a fresh run), calling `save`
/// after every step that a resumed run shouldn't repeat.
pub fn run(run: &Run, checkpoint: &mut Checkpoint, save: &mut dyn FnMut(&Checkpoint)) -> Result<Outcome> {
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
                run.fail(format!("The identity of {} wasn't moved past the copied rows: {err:#}", table.name));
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

fn copy_data(run: &Run, checkpoint: &mut Checkpoint, save: &mut dyn FnMut(&Checkpoint)) -> Result<Outcome> {
    let source = run.source;
    // Literals escape backslashes, so they must mean escapes; then one
    // snapshot for every table.
    source.execute(
        "SET SESSION sql_mode = TRIM(BOTH ',' FROM REPLACE(REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', ''), ',,', ','))",
    )?;
    source.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    if source.execute("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY").is_err() {
        source.execute("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;
    }
    let result = (|| {
        for table in copy_order(run.plan) {
            if checkpoint.tables.get(&table.name).is_some_and(|t| t.done) {
                continue;
            }
            if run.stopped() {
                return Ok(Outcome::Stopped);
            }
            if copy_table(run, table, checkpoint, save)? == Outcome::Stopped {
                return Ok(Outcome::Stopped);
            }
        }
        Ok(Outcome::Finished)
    })();
    let _ = source.execute("ROLLBACK");
    result
}

fn copy_table(run: &Run, table: &TablePlan, checkpoint: &mut Checkpoint, save: &mut dyn FnMut(&Checkpoint)) -> Result<Outcome> {
    let name = table.name.as_str();
    let target = qualified(run.schema(), name);
    run.step(&format!("Copying {name}"));
    run.table(name, |t| t.state = TableState::Copying);
    let started = checkpoint.tables.contains_key(name);
    let keyless = table.key.is_empty();
    if started && keyless {
        // A table with no key can't continue part way: copy it again.
        run.target.execute(&format!("TRUNCATE {target}")).with_context(|| format!("emptying {name} to copy it again"))?;
        checkpoint.tables.insert(name.to_string(), TableCheckpoint::default());
        run.table(name, |t| t.copied = 0);
    } else if !started {
        checkpoint.tables.insert(name.to_string(), TableCheckpoint::default());
    }
    save(checkpoint);

    let select: Vec<String> = table.columns.iter().map(|c| quote_my(&c.name)).collect();
    let select = select.join(", ");
    let columns: Vec<String> = table.columns.iter().map(|c| quote_pg(&c.name)).collect();
    let columns = columns.join(", ");
    let kinds: Vec<copy::Kind> = table.columns.iter().map(|c| c.kind).collect();
    let key: Vec<(String, String)> =
        table.key.iter().zip(&table.key_types).map(|(&ix, t)| (table.columns[ix].name.clone(), t.clone())).collect();
    let batch_size = run.plan.options.batch_size.max(1);
    let copy_sql = format!("COPY {target} ({columns}) FROM STDIN");
    // The first batch after a stop may have been written before its
    // checkpoint was: write it so rows already there are skipped.
    let mut replay = started && !keyless;
    let after: Option<Vec<Value>> =
        checkpoint.tables[name].after.as_ref().map(|keys| keys.iter().map(Value::from).collect());
    let began = Instant::now();
    let mut copied_now = 0u64;
    let mut changed = Changed::default();

    // The reader encodes as it goes: writing is the slow half (PostgreSQL's
    // COPY takes rows about a third as fast as MySQL hands them over), so
    // it does nothing else.
    let outcome = std::thread::scope(|scope| -> Result<Outcome> {
        let (tx, rx) = mpsc::sync_channel::<Result<Batch>>(2);
        let (source, stop) = (run.source, run.stop);
        let (select, key, kinds) = (&select, &key, &kinds);
        scope.spawn(move || {
            let encode = |rows: &[Vec<Value>]| -> Result<Batch> {
                let mut batch = Batch { rows: rows.len() as u64, ..Default::default() };
                copy::encode(rows, kinds, &mut batch.data, &mut batch.changed)
                    .with_context(|| format!("converting a row of {name}"))?;
                if let Some(last) = rows.last().filter(|_| !keyless) {
                    batch.last = Some(table.key.iter().map(|&ix| Key::from(&last[ix])).collect());
                }
                Ok(batch)
            };
            if keyless {
                let sql = format!("SELECT {select} FROM {}", quote_my(name));
                let read = source.stream(&sql, batch_size, &mut |rows| {
                    Ok(!stop.load(Ordering::SeqCst) && tx.send(encode(&rows)).is_ok())
                });
                if let Err(err) = read {
                    let _ = tx.send(Err(err.context(format!("reading {name}"))));
                }
                return;
            }
            let mut after = after;
            while !stop.load(Ordering::SeqCst) {
                let sql = mysql::batch_sql(name, select, key, after.as_deref(), batch_size);
                let rows = match source.execute(&sql) {
                    Ok(result) => result.rows,
                    Err(err) => {
                        let _ = tx.send(Err(err.context(format!("reading {name}"))));
                        return;
                    }
                };
                let Some(last) = rows.last() else { return };
                let full = rows.len() == batch_size;
                after = Some(table.key.iter().map(|&ix| last[ix].clone()).collect());
                if tx.send(encode(&rows)).is_err() || !full {
                    return;
                }
            }
        });
        for batch in rx {
            let batch = match batch {
                // Stop may have cancelled the read.
                Err(_) if run.stopped() => return Ok(Outcome::Stopped),
                batch => batch?,
            };
            if replay {
                write_replayed(run.target, &target, &columns, &batch.data).with_context(|| format!("writing {name}"))?;
                replay = false;
            } else {
                run.target.copy_in(&copy_sql, &batch.data).with_context(|| format!("writing {name}"))?;
            }
            changed.add(&batch.changed);
            let n = batch.rows;
            copied_now += n;
            let saved = checkpoint.tables.get_mut(name).unwrap();
            saved.copied += n;
            if batch.last.is_some() {
                saved.after = batch.last;
            }
            // A keyless table resumes from the start: its count is all a
            // checkpoint would add.
            if !keyless {
                save(checkpoint);
            }
            run.table(name, |t| t.copied += n);
            if run.stopped() {
                return Ok(Outcome::Stopped);
            }
        }
        Ok(if run.stopped() { Outcome::Stopped } else { Outcome::Finished })
    });
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            run.table(name, |t| t.state = TableState::Failed);
            run.fail(format!("{err:#}"));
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
        save(checkpoint);
        return Ok(Outcome::Stopped);
    }
    checkpoint.tables.get_mut(name).unwrap().done = true;
    save(checkpoint);
    run.table(name, |t| t.state = TableState::Done);
    let elapsed = began.elapsed();
    let took = if elapsed.as_secs() == 0 {
        format!("{} ms", elapsed.as_millis())
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    };
    run.say(format!("Copied {name}: {} row{} in {took}.", group(copied_now), if copied_now == 1 { "" } else { "s" }));
    // Statistics now rather than when autovacuum comes round, so the
    // foreign keys checked later, and the first queries, plan with them.
    // It reads a sample, so a big table takes seconds at most.
    run.step(&format!("Analyzing {name}"));
    if let Err(err) = run.target.execute(&format!("ANALYZE {target}")) {
        run.fail(format!("{name} wasn't analyzed: {err:#}"));
    }
    Ok(Outcome::Finished)
}

/// Rows read and encoded for `COPY`, on their way to be written.
#[derive(Default)]
struct Batch {
    data: Vec<u8>,
    rows: u64,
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
                    run.fail(format!("An index on {} failed: {err:#}", table.name));
                    set_aside(&table.name, format!("This index on {} failed: {err:#}", table.name), format!("{sql};"));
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
                    run.fail(format!("The foreign key {}.{} failed: {err:#}", table.name, fk.name));
                    set_aside(
                        &table.name,
                        format!("The foreign key {} failed: {err:#}. Rows it would refuse: {};", fk.name, fk.orphans),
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
                run.fail(format!("A comment on {} failed: {err:#}", table.name));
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
                run.fail(format!("The {} {} failed: {err:#}", object.kind, object.name));
                run.status.lock().unwrap().manual.push(Manual {
                    table: object.table.clone(),
                    reason: format!("The {} {} was translated, but PostgreSQL refused it: {err:#}", object.kind, object.name),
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
            let mut result = QueryResult::default();
            if sql.starts_with("SELECT `id`") {
                // Keyset reads over ids 1..=rows.
                let after = sql.split("`id` > ").nth(1).map(|r| r.split(')').next().unwrap().parse::<i64>().unwrap()).unwrap_or(0);
                let limit: usize = sql.rsplit("LIMIT ").next().unwrap().parse().unwrap();
                result.rows = self.rows.iter().filter(|r| matches!(r[0], Value::Int(n) if n > after)).take(limit).cloned().collect();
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
        let run_ = Run { source: &db, target: &db, plan: &plan, stop: &stop, status: &status };
        let mut checkpoint = Checkpoint::default();
        let mut saves = 0;
        assert!(run(&run_, &mut checkpoint, &mut |_| saves += 1).is_err());
        assert!(checkpoint.structure);
        assert_eq!(checkpoint.tables["t"].copied, 4);
        assert_eq!(checkpoint.tables["t"].after, Some(vec![Key::Int(4)]));
        assert_eq!(status.lock().unwrap().tables[0].state, TableState::Failed);
        assert_eq!(db.copied.lock().unwrap()[0], "COPY \"public\".\"t\" (\"id\", \"ok\") FROM STDIN\n1\tt\n2\tf\n");
        let log = db.log.lock().unwrap().clone();
        assert!(log.iter().any(|l| l.starts_with("START TRANSACTION WITH CONSISTENT SNAPSHOT")));
        assert_eq!(log.last().unwrap(), "ROLLBACK", "the snapshot ends");

        // Resume: reads after id 4, writes that batch skipping what's there.
        let db = Fake { rows, ..Default::default() };
        let run_ = Run { source: &db, target: &db, plan: &plan, stop: &stop, status: &status };
        assert_eq!(run(&run_, &mut checkpoint, &mut |_| {}).unwrap(), Outcome::Finished);
        let log = db.log.lock().unwrap().clone();
        assert!(!log.iter().any(|l| l == "CREATE TABLE t"), "made before");
        assert!(log.iter().any(|l| l.contains("WHERE (`id` > 4)")));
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
        let run_ = Run { source: &db, target: &db, plan: &plan, stop: &stop, status: &status };
        let mut checkpoint = Checkpoint::default();
        let outcome = run(&run_, &mut checkpoint, &mut |c| {
            if c.tables.get("t").is_some_and(|t| t.copied >= 2) {
                stop.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
        assert_eq!(outcome, Outcome::Stopped);
        assert_eq!(checkpoint.tables["t"].copied, 2);
        assert!(!checkpoint.data && !checkpoint.tables["t"].done);
        assert!(!db.log.lock().unwrap().iter().any(|l| l == "CREATE INDEX i"), "indexes wait for the rows");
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
