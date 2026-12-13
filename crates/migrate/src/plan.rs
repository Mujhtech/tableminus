//! The plan: every table, column, enum, index and foreign key as
//! PostgreSQL will have them, decided from the schema and, where the
//! schema can't say, from the data, with what needs a human said up front.
//! Nothing is written until the plan has no blockers.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tm_core::{Database, Value};

use crate::{
    copy::Kind,
    mysql::{Catalog, Table},
    run::group,
    translate::{self, Names, Translated},
    types::{self, Casts, MAX_NAME, pg_literal, qualified, quote_my, quote_pg},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Tables, then rows, then indexes and foreign keys.
    #[default]
    All,
    /// Tables, indexes and foreign keys, without rows.
    SchemaOnly,
    /// Rows into tables made before.
    DataOnly,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// The PostgreSQL schema to make the tables in.
    pub schema: String,
    /// Rows read and written at a time.
    pub batch_size: usize,
    /// PostgreSQL sessions writing rows at once.
    pub writers: usize,
    /// Tables copied at once, each on a MySQL session of its own.
    pub readers: usize,
    /// Ask MySQL to compress what it sends.
    pub compress: bool,
    pub phase: Phase,
    /// Only these tables; `None` for all.
    pub tables: Option<BTreeSet<String>>,
    /// Type overrides ([`Casts`]), one per line.
    pub casts: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            schema: "public".into(),
            batch_size: 5000,
            writers: 4,
            readers: 4,
            compress: true,
            phase: Phase::All,
            tables: None,
            casts: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    /// Stops the migration until fixed; otherwise a warning.
    pub blocker: bool,
    pub table: Option<String>,
    pub text: String,
    /// What the text suggests doing about it, to do in a click.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
}

/// What an issue suggests doing about it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Fix {
    /// A line for the type overrides: `table.column=TYPE`.
    Cast(String),
    /// SQL to run in MySQL, to find the rows at fault.
    SourceSql(String),
    /// SQL to run in PostgreSQL, to clear the way.
    TargetSql(String),
}

/// SQL left for a person to review and run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manual {
    pub table: Option<String>,
    pub reason: String,
    pub sql: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColumnPlan {
    pub name: String,
    pub source_type: String,
    pub target_type: String,
    pub kind: Kind,
    /// How it was decided, when not by the plain mapping.
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TablePlan {
    pub name: String,
    /// The source's estimate.
    pub rows: u64,
    /// The source's estimate of its size.
    #[serde(default)]
    pub bytes: u64,
    pub columns: Vec<ColumnPlan>,
    /// The primary key's columns, by position in `columns`; empty when the
    /// table has none (it is copied in one pass and can't resume).
    pub key: Vec<usize>,
    /// Source types of the key columns, for reading on after a key.
    pub key_types: Vec<String>,
    pub create: String,
    pub indexes: Vec<String>,
    pub foreign_keys: Vec<ForeignKeyPlan>,
    /// Tables its foreign keys point to.
    pub parents: Vec<String>,
    pub comments: Vec<String>,
    /// Sets the identity's next value past the copied rows.
    pub sequence: Option<String>,
    /// The table is already in the target schema.
    pub exists: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForeignKeyPlan {
    pub name: String,
    pub sql: String,
    /// Finds the rows the key would reject, should it fail.
    pub orphans: String,
}

/// A view, function, procedure or trigger, translated: made after the
/// tables, indexes and keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObjectPlan {
    /// view, function, procedure or trigger.
    pub kind: String,
    pub name: String,
    /// A trigger's table.
    pub table: Option<String>,
    /// Run together: a trigger's function and the trigger.
    pub statements: Vec<String>,
}

impl ObjectPlan {
    /// Its statements as a script.
    pub fn script(&self) -> String {
        self.statements.iter().map(|s| format!("{s};\n")).collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub database: String,
    pub version: String,
    pub options: Options,
    pub tables: Vec<TablePlan>,
    /// `(name, CREATE TYPE …)`.
    pub enums: Vec<(String, String)>,
    pub issues: Vec<Issue>,
    pub manual: Vec<Manual>,
    /// Tables left out by the choice of tables.
    pub skipped: Vec<String>,
    /// Functions and procedures, then views, then triggers.
    #[serde(default)]
    pub objects: Vec<ObjectPlan>,
    /// The scans the plan was made from.
    #[serde(default)]
    pub scans: Scans,
}

impl Plan {
    pub fn blockers(&self) -> impl Iterator<Item = &Issue> {
        self.issues.iter().filter(|i| i.blocker)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &Issue> {
        self.issues.iter().filter(|i| !i.blocker)
    }

    pub fn rows(&self) -> u64 {
        self.tables.iter().map(|t| t.rows).sum()
    }
}

/// What a scan of a table found in one column.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColumnCheck {
    /// Dates with a zero year, month or day (see [`types::zero_in_date`]).
    pub zero_dates: u64,
    pub nul_bytes: u64,
    /// `TIME` values outside a day.
    pub long_times: u64,
    /// Enum values stored as MySQL's empty marker for an invalid value.
    pub enum_markers: u64,
    /// Values a UUID column can't take.
    pub not_uuids: u64,
    /// `tinyint(1)` values other than 0 and 1.
    pub not_booleans: u64,
    /// The largest `bigint unsigned` value.
    pub max: Option<u128>,
}

impl ColumnCheck {
    /// Found nothing that changes or stops the move.
    pub fn is_clean(&self) -> bool {
        let ColumnCheck { zero_dates, nul_bytes, long_times, enum_markers, not_uuids, not_booleans, max } = self;
        [zero_dates, nul_bytes, long_times, enum_markers, not_uuids, not_booleans].iter().all(|n| **n == 0)
            && max.is_none_or(|m| m <= i64::MAX as u128)
    }
}

/// Per `(table, column)`.
pub type Checks = BTreeMap<(String, String), ColumnCheck>;

/// A scan of a table's data: the statement, and what it found in each
/// column where it found anything.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Scan {
    /// Not saved: a saved scan stands for a table already copied.
    #[serde(skip)]
    pub sql: String,
    pub columns: BTreeMap<String, ColumnCheck>,
}

/// Scans by table, kept to skip reading a table again.
pub type Scans = BTreeMap<String, Scan>;

/// What the target schema already has.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Target {
    /// Table to whether it holds rows.
    pub tables: BTreeMap<String, bool>,
    pub enums: BTreeSet<String>,
}

const UUID_PATTERN: &str = "^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$";

/// Columns whose type alone can't tell how they convert, as a scan of the
/// data must: one `SELECT` of aggregates per table.
///
/// A table scanned before (in `scans`) isn't read again while the
/// statement that would scan it is the same and it found nothing: a cast
/// or another setting changes the plan, not the data, and what a scan
/// found is what a fix in MySQL would change, so those tables are read
/// again. The `settled` tables (copied by a run being resumed) keep any
/// scan they have: the target's types were chosen from it. What this
/// reads is added to `scans`; `stop` ends it between tables with
/// [`Stopped`](crate::Stopped), or during one once the statement is
/// cancelled.
pub fn check(
    db: &dyn Database,
    catalog: &Catalog,
    chosen: &BTreeSet<String>,
    scans: &mut Scans,
    settled: &BTreeSet<String>,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(&str, usize, usize),
) -> Result<Checks> {
    let candidates = uuid_candidates(catalog, chosen);
    let tables: Vec<&Table> = catalog.tables.iter().filter(|t| chosen.contains(&t.name)).collect();
    for (n, table) in tables.iter().enumerate() {
        let parts = check_parts(table, &candidates);
        if parts.is_empty() {
            scans.remove(&table.name);
            continue;
        }
        let select: Vec<&str> = parts.iter().map(|(_, _, sql)| sql.as_str()).collect();
        let sql = format!("SELECT {} FROM {}", select.join(", "), quote_my(&table.name));
        let known = scans.get(&table.name).is_some_and(|scan| {
            settled.contains(&table.name) || (scan.sql == sql && scan.columns.values().all(ColumnCheck::is_clean))
        });
        if known {
            continue;
        }
        if stop.load(Ordering::SeqCst) {
            return Err(crate::Stopped.into());
        }
        progress(&table.name, n, tables.len());
        let result = match db.execute(&sql) {
            Err(_) if stop.load(Ordering::SeqCst) => return Err(crate::Stopped.into()),
            result => result?,
        };
        let mut scan = Scan { sql, columns: BTreeMap::new() };
        let Some(row) = result.rows.first() else {
            scans.insert(table.name.clone(), scan);
            continue;
        };
        for ((column, what, _), value) in parts.iter().zip(row) {
            let count = || match value {
                Value::Int(n) => *n as u64,
                Value::Float(f) => *f as u64,
                Value::Text(t) => t.parse().unwrap_or(0),
                _ => 0,
            };
            let check = scan.columns.entry(column.clone()).or_default();
            match *what {
                "zero" => check.zero_dates = count(),
                "nul" => check.nul_bytes = count(),
                "time" => check.long_times = count(),
                "enum" => check.enum_markers = count(),
                "uuid" => check.not_uuids = count(),
                "bool" => check.not_booleans = count(),
                _ => {
                    check.max = match value {
                        Value::Int(n) => Some(*n as u128),
                        Value::Text(t) => t.parse().ok(),
                        _ => None,
                    }
                }
            }
        }
        scan.columns.retain(|_, check| *check != ColumnCheck::default());
        scans.insert(table.name.clone(), scan);
    }
    // Stopped during the last scan: a cancel may yet reach the connection,
    // so nothing more goes on it.
    if stop.load(Ordering::SeqCst) {
        return Err(crate::Stopped.into());
    }
    progress("", tables.len(), tables.len());
    let mut checks = Checks::new();
    for table in &tables {
        for (column, check) in scans.get(&table.name).map(|scan| &scan.columns).into_iter().flatten() {
            checks.insert((table.name.clone(), column.clone()), check.clone());
        }
    }
    Ok(checks)
}

/// The aggregates a scan of `table` reads: `(column, what, SQL)`. They
/// don't depend on the casts, so a scan stands whatever casts are chosen
/// later; the plan ignores what a cast makes moot.
fn check_parts(table: &Table, candidates: &BTreeSet<(String, String)>) -> Vec<(String, &'static str, String)> {
    let mut parts = Vec::new();
    for c in &table.columns {
        let (q, t) = (quote_my(&c.name), c.column_type.as_str());
        let sum = |condition: String| format!("COALESCE(SUM({condition}), 0)");
        if types::is_temporal(t) {
            parts.push((c.name.clone(), "zero", sum(types::zero_in_date_sql(&q))));
        }
        if types::is_textual(t) {
            // In bytes: under MySQL 8's accent-blind collations NUL
            // matches other characters.
            parts.push((c.name.clone(), "nul", sum(format!("INSTR(CAST({q} AS BINARY), X'00') > 0"))));
        }
        if types::is_time(t) {
            parts.push((c.name.clone(), "time", sum(format!("{q} < '00:00:00' OR {q} > '23:59:59.999999'"))));
        }
        if t.starts_with("enum(") && !types::enum_values(t).iter().any(|v| v.is_empty()) {
            // The marker is the enum's index 0.
            parts.push((c.name.clone(), "enum", sum(format!("{q} + 0 = 0"))));
        }
        if candidates.contains(&(table.name.clone(), c.name.clone())) {
            let bad = if types::is_binary_uuid_shape(t) {
                format!("{q} IS NOT NULL AND LENGTH({q}) <> 16")
            } else {
                format!("{q} IS NOT NULL AND {q} NOT REGEXP '{UUID_PATTERN}'")
            };
            parts.push((c.name.clone(), "uuid", sum(bad)));
        }
        if types::is_boolean(t) && t.starts_with("tinyint") {
            parts.push((c.name.clone(), "bool", sum(format!("{q} NOT IN (0, 1)"))));
        }
        if types::is_unsigned_bigint(t) {
            parts.push((c.name.clone(), "max", format!("MAX({q})")));
        }
    }
    parts
}

/// What the target schema holds now.
pub fn target(db: &dyn Database, schema: &str) -> Result<Target> {
    let mut target = Target::default();
    let tables = db.execute(&format!(
        "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {} AND c.relkind IN ('r', 'p')",
        pg_literal(schema)
    ))?;
    for row in &tables.rows {
        let name = row[0].to_string();
        let rows = db.execute(&format!("SELECT EXISTS (SELECT 1 FROM {})", qualified(schema, &name)))?;
        let full = matches!(rows.rows.first().and_then(|r| r.first()), Some(Value::Bool(true)))
            || matches!(rows.rows.first().and_then(|r| r.first()), Some(Value::Text(t)) if t == "t" || t == "true");
        target.tables.insert(name, full);
    }
    let enums = db.execute(&format!(
        "SELECT t.typname FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE n.nspname = {} AND t.typtype = 'e'",
        pg_literal(schema)
    ))?;
    target.enums = enums.rows.iter().map(|r| r[0].to_string()).collect();
    Ok(target)
}

/// `char(36)`-like columns that are a primary key or reference one: the
/// columns that may become native UUIDs.
fn uuid_candidates(catalog: &Catalog, chosen: &BTreeSet<String>) -> BTreeSet<(String, String)> {
    let shape = |table: &str, column: &str| {
        catalog
            .tables
            .iter()
            .find(|t| t.name == table)
            .and_then(|t| t.column(column))
            .is_some_and(|c| types::is_uuid_shape(&c.column_type))
    };
    let mut candidates = BTreeSet::new();
    for table in catalog.tables.iter().filter(|t| chosen.contains(&t.name)) {
        for c in table.columns.iter().filter(|c| types::is_uuid_shape(&c.column_type)) {
            let referenced = table.foreign_keys.iter().any(|fk| {
                fk.columns.iter().zip(&fk.ref_columns).any(|(from, to)| from.eq_ignore_ascii_case(&c.name) && shape(&fk.ref_table, to))
            });
            if c.key == "PRI" || referenced {
                candidates.insert((table.name.clone(), c.name.clone()));
            }
        }
    }
    candidates
}

/// Groups of columns joined by foreign keys, so both ends of a key are
/// decided together.
#[derive(Default)]
struct Groups {
    parent: HashMap<(String, String), (String, String)>,
}

impl Groups {
    fn root(&mut self, node: &(String, String)) -> (String, String) {
        let mut at = node.clone();
        while let Some(up) = self.parent.get(&at).filter(|up| **up != at) {
            at = up.clone();
        }
        at
    }

    fn join(&mut self, a: (String, String), b: (String, String)) {
        let (ra, rb) = (self.root(&a), self.root(&b));
        if ra != rb {
            self.parent.insert(ra, rb);
        }
    }

    fn members(&mut self, nodes: impl Iterator<Item = (String, String)>) -> Vec<Vec<(String, String)>> {
        let mut groups: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
        for node in nodes {
            groups.entry(self.root(&node)).or_default().push(node);
        }
        groups.into_values().collect()
    }
}

fn key(table: &str, column: &str) -> (String, String) {
    (table.to_string(), column.to_lowercase())
}

/// The plan for `catalog`'s chosen tables, given what the data checks
/// found and what the target already has.
/// An enum column's default as its label is spelled: MySQL matches one
/// whatever its case, PostgreSQL only as the label is. MariaDB quotes it.
fn enum_label(raw: &str, column_type: &str, mariadb: bool) -> String {
    if !column_type.starts_with("enum(") {
        return raw.to_string();
    }
    let quoted = raw.trim().strip_prefix('\'').and_then(|r| r.strip_suffix('\'')).filter(|_| mariadb);
    let wanted = quoted.unwrap_or(raw.trim());
    match types::enum_values(column_type).into_iter().find(|v| v != wanted && v.eq_ignore_ascii_case(wanted)) {
        Some(label) if quoted.is_some() => format!("'{}'", label.replace('\'', "''")),
        Some(label) => label,
        None => raw.to_string(),
    }
}

pub fn build(catalog: &Catalog, checks: &Checks, options: &Options, target: &Target, resuming: bool) -> Plan {
    let mut plan = Plan {
        database: catalog.database.clone(),
        version: catalog.version.clone(),
        options: options.clone(),
        ..Default::default()
    };
    let schema = options.schema.trim();
    let warn = |plan: &mut Plan, table: Option<&str>, text: String| {
        plan.issues.push(Issue { blocker: false, table: table.map(str::to_string), text, fix: None })
    };
    let block = |plan: &mut Plan, table: Option<&str>, text: String| {
        plan.issues.push(Issue { blocker: true, table: table.map(str::to_string), text, fix: None })
    };
    // The fix the issue just raised suggests.
    let fix = |plan: &mut Plan, fix: Fix| {
        if let Some(issue) = plan.issues.last_mut() {
            issue.fix = Some(fix);
        }
    };
    if schema.is_empty() || schema.len() > MAX_NAME {
        block(&mut plan, None, format!("The target schema needs a name of 1 to {MAX_NAME} bytes."));
    }
    let casts = Casts::parse(&options.casts).unwrap_or_else(|err| {
        block(&mut plan, None, format!("Type override {err}"));
        Casts::default()
    });
    let chosen: BTreeSet<String> = catalog
        .tables
        .iter()
        .map(|t| t.name.clone())
        .filter(|name| options.tables.as_ref().is_none_or(|only| only.contains(name)))
        .collect();
    plan.skipped = catalog.tables.iter().map(|t| t.name.clone()).filter(|n| !chosen.contains(n)).collect();
    let tables: Vec<&Table> = catalog.tables.iter().filter(|t| chosen.contains(&t.name)).collect();
    let names = names(catalog, schema);
    let check = |table: &str, column: &str| checks.get(&(table.to_string(), column.to_string())).cloned().unwrap_or_default();
    let cast_of = |table: &Table, column: &str| {
        table.column(column).and_then(|c| casts.lookup(&table.name, &c.name, &c.column_type)).map(str::to_string)
    };

    // Foreign keys between chosen tables join columns into groups.
    let mut groups = Groups::default();
    for table in &tables {
        for fk in &table.foreign_keys {
            if fk.ref_schema == catalog.database && chosen.contains(&fk.ref_table) {
                for (from, to) in fk.columns.iter().zip(&fk.ref_columns) {
                    groups.join(key(&table.name, from), key(&fk.ref_table, to));
                }
            }
        }
    }
    let column_of = |node: &(String, String)| {
        tables.iter().find(|t| t.name == node.0).and_then(|t| t.column(&node.1).map(|c| (*t, c)))
    };
    let all_nodes: Vec<(String, String)> =
        tables.iter().flat_map(|t| t.columns.iter().map(|c| key(&t.name, &c.name))).collect();
    let grouped = groups.members(all_nodes.into_iter());

    // UUIDs: a group converts when every member is a candidate of one shape
    // and no value in any of them fails to convert.
    let candidates: BTreeSet<(String, String)> =
        uuid_candidates(catalog, &chosen).into_iter().map(|(t, c)| key(&t, &c)).collect();
    let mut uuid: BTreeSet<(String, String)> = BTreeSet::new();
    let mut uuid_kept: BTreeMap<(String, String), String> = BTreeMap::new();
    // Unsigned bigints: BIGINT when the data fits.
    let mut unsigned_fits: BTreeSet<(String, String)> = BTreeSet::new();
    for nodes in &grouped {
        let members: Vec<_> = nodes.iter().filter_map(|n| column_of(n).map(|(t, c)| (n, t, c))).collect();
        let casted = |t: &Table, c: &str| cast_of(t, c).is_some();
        if members.iter().any(|(n, t, c)| candidates.contains(*n) && !casted(t, &c.name)) {
            let binary = members.iter().filter(|(_, _, c)| types::is_binary_uuid_shape(&c.column_type)).count();
            let all_candidates = members.iter().all(|(n, t, c)| candidates.contains(*n) && !casted(t, &c.name));
            let bad: u64 = members.iter().map(|(_, t, c)| check(&t.name, &c.name).not_uuids).sum();
            let reason = if !all_candidates {
                Some("a foreign key joins it to a column that isn't UUID-shaped".to_string())
            } else if binary != 0 && binary != members.len() {
                Some("its foreign keys mix text and binary UUIDs".to_string())
            } else if bad > 0 {
                Some(format!("{} value{} in its key group aren't UUIDs", group(bad), if bad == 1 { "" } else { "s" }))
            } else {
                None
            };
            for (n, t, c) in &members {
                if !candidates.contains(*n) || casted(t, &c.name) {
                    continue;
                }
                match &reason {
                    None => {
                        uuid.insert((*n).clone());
                    }
                    Some(why) => {
                        uuid_kept.insert((*n).clone(), why.clone());
                    }
                }
            }
        }
        let unsigned: Vec<_> = members
            .iter()
            .filter(|(_, t, c)| types::is_unsigned_bigint(&c.column_type) && !casted(t, &c.name))
            .collect();
        if unsigned.is_empty() {
            continue;
        }
        let fits = unsigned.iter().all(|(_, t, c)| check(&t.name, &c.name).max.is_none_or(|m| m <= i64::MAX as u128));
        let anchored = members.iter().any(|(_, _, c)| types::is_integer_family(&c.column_type));
        if fits {
            unsigned_fits.extend(unsigned.iter().map(|(n, _, _)| (*n).clone()));
        } else {
            let (_, t, c) = unsigned[0];
            let place = format!("{}.{}", t.name, c.name);
            if anchored {
                block(&mut plan, Some(&t.name), format!("{place} holds values past BIGINT, but a foreign key joins it to an integer column. Cast the group to numeric(20) (e.g. {place}=numeric(20)) on both ends."));
                fix(&mut plan, Fix::Cast(format!("{place}=numeric(20)")));
            } else if unsigned.iter().any(|(_, _, c)| c.is_auto_increment()) {
                block(&mut plan, Some(&t.name), format!("{place} is AUTO_INCREMENT with values past BIGINT; an identity can't be NUMERIC."));
            } else {
                warn(&mut plan, Some(&t.name), format!("{place} holds values past BIGINT; it becomes NUMERIC(20)."));
            }
        }
    }

    for table in &tables {
        let name = &table.name;
        if name.len() > MAX_NAME || name.contains('\0') {
            block(&mut plan, Some(name), format!("The table name {name} is longer than PostgreSQL's {MAX_NAME} bytes."));
        }
        if !table.engine.eq_ignore_ascii_case("innodb") && !table.engine.is_empty() {
            warn(&mut plan, Some(name), format!("{name} uses {}, which can't be read from one snapshot: stop writes to it while it copies.", table.engine));
        }
        let exists = target.tables.get(name);
        match (options.phase, exists) {
            (Phase::DataOnly, None) => block(&mut plan, Some(name), format!("{name} isn't in the schema {schema}; a data-only run copies into tables made before.")),
            (Phase::DataOnly, Some(true)) if !resuming => block(&mut plan, Some(name), format!("{name} in {schema} already has rows.")),
            (Phase::All | Phase::SchemaOnly, Some(_)) if !resuming => {
                block(&mut plan, Some(name), format!("{name} is already in the schema {schema}: pick another schema, or drop it first."));
                fix(&mut plan, Fix::TargetSql(format!("DROP TABLE {};", qualified(schema, name))));
            }
            _ => {}
        }
        let mut columns = Vec::new();
        let mut definitions = Vec::new();
        let mut comments = Vec::new();
        let mut sequence = None;
        // Generated columns, made computed again by Manual SQL; and what
        // dropping a column takes with it (its comment, its indexes).
        let mut generated = Vec::new();
        let mut undone: Vec<(&str, String)> = Vec::new();
        let q_table = qualified(schema, name);
        for c in &table.columns {
            let node = key(name, &c.name);
            let checked = check(name, &c.name);
            let place = format!("{name}.{}", c.name);
            if c.name.len() > MAX_NAME || c.name.contains('\0') {
                block(&mut plan, Some(name), format!("The column name {place} is longer than PostgreSQL's {MAX_NAME} bytes."));
            }
            let cast = cast_of(table, &c.name);
            let mut note = None;
            let target_type = match &cast {
                Some(t) => {
                    note = Some("your override".into());
                    Ok(t.to_uppercase())
                }
                None => {
                    let enum_type = if c.column_type.starts_with("enum(") {
                        let type_name = types::enum_name(name, &c.name);
                        let mut values = types::enum_values(&c.column_type);
                        if checked.enum_markers > 0 && !values.iter().any(|v| v.is_empty()) {
                            values.push(String::new());
                            warn(&mut plan, Some(name), format!(
                                "{place}: {} row{} hold MySQL's empty marker for an invalid value; '' joins the enum so they copy. Find them with SELECT * FROM {} WHERE {} = ''.",
                                group(checked.enum_markers), if checked.enum_markers == 1 { "" } else { "s" }, quote_my(name), quote_my(&c.name)
                            ));
                            fix(&mut plan, Fix::SourceSql(format!("SELECT * FROM {} WHERE {} = '';", quote_my(name), quote_my(&c.name))));
                        }
                        if target.enums.contains(&type_name) && !resuming && options.phase != Phase::DataOnly {
                            block(&mut plan, Some(name), format!("The type {type_name} is already in {schema}."));
                            fix(&mut plan, Fix::TargetSql(format!("DROP TYPE {};", qualified(schema, &type_name))));
                        }
                        let values: Vec<String> = values.iter().map(|v| pg_literal(v)).collect();
                        plan.enums.push((
                            type_name.clone(),
                            format!("CREATE TYPE {} AS ENUM ({})", qualified(schema, &type_name), values.join(", ")),
                        ));
                        qualified(schema, &type_name)
                    } else {
                        String::new()
                    };
                    let is_uuid = uuid.contains(&node);
                    if is_uuid {
                        note = Some("every value is a UUID".into());
                    } else if let Some(why) = uuid_kept.get(&node) {
                        note = Some("not every value is a UUID".into());
                        warn(&mut plan, Some(name), format!("{place} looks like a UUID but stays {}: {why}.", c.column_type));
                    }
                    let fits = unsigned_fits.contains(&node);
                    if fits {
                        note = Some("every value fits".into());
                    }
                    types::pg_type(&c.column_type, &enum_type, is_uuid, fits)
                }
            };
            let target_type = match target_type {
                Ok(t) => t,
                Err(err) => {
                    block(&mut plan, Some(name), format!("{place}: {err} (e.g. {place}=text)."));
                    fix(&mut plan, Fix::Cast(format!("{place}=text")));
                    continue;
                }
            };
            let upper = target_type.to_uppercase();
            let kind = if upper.starts_with("BOOL") {
                Kind::Bool
            } else if upper == "UUID" {
                Kind::Uuid
            } else if upper == "BYTEA" {
                Kind::Bytea
            } else if types::is_temporal(&c.column_type) {
                Kind::Temporal
            } else if types::is_textual(&c.column_type) {
                Kind::Text
            } else {
                Kind::Plain
            };
            // What the data says about the copy.
            if checked.zero_dates > 0 {
                let rows = format!("{} row{}", group(checked.zero_dates), if checked.zero_dates == 1 { "" } else { "s" });
                if c.nullable {
                    warn(&mut plan, Some(name), format!("{place}: {rows} hold a zero date (a zero year, month or day, as in 0000-00-00 or 2024-03-00), which becomes NULL."));
                } else {
                    block(&mut plan, Some(name), format!(
                        "{place} is NOT NULL but {rows} hold a zero date (a zero year, month or day, as in 0000-00-00 or 2024-03-00), which PostgreSQL can't store. Fix them in MySQL (SELECT * FROM {} WHERE {}), or make the column nullable.",
                        quote_my(name), types::zero_in_date_sql(&quote_my(&c.name))
                    ));
                    let find = format!("SELECT * FROM {} WHERE {};", quote_my(name), types::zero_in_date_sql(&quote_my(&c.name)));
                    fix(&mut plan, Fix::SourceSql(find));
                }
            }
            if checked.nul_bytes > 0 && kind == Kind::Text {
                warn(&mut plan, Some(name), format!("{place}: {} value{} hold NUL bytes, which PostgreSQL text can't; they're dropped.", group(checked.nul_bytes), if checked.nul_bytes == 1 { "" } else { "s" }));
            }
            // A cast says what the values become; the scan reads them anyway.
            if checked.long_times > 0 && cast.is_none() {
                block(&mut plan, Some(name), format!("{place}: {} TIME value{} lie outside a day (MySQL TIME is a duration). Cast it to interval: {place}=interval.", group(checked.long_times), if checked.long_times == 1 { "" } else { "s" }));
                fix(&mut plan, Fix::Cast(format!("{place}=interval")));
            }
            if checked.not_booleans > 0 && kind == Kind::Bool {
                block(&mut plan, Some(name), format!("{place} is tinyint(1) but {} value{} aren't 0 or 1. Cast it: {place}=smallint.", group(checked.not_booleans), if checked.not_booleans == 1 { "" } else { "s" }));
                fix(&mut plan, Fix::Cast(format!("{place}=smallint")));
            }

            let mut definition = format!("{} {target_type}", quote_pg(&c.name));
            if !c.nullable {
                definition.push_str(" NOT NULL");
            }
            if c.is_generated() {
                warn(&mut plan, Some(name), format!("{place} is a generated column; it copies as a plain column holding MySQL's values, and Manual SQL makes it computed again."));
                generated.push((c, target_type.clone()));
            } else if c.is_auto_increment() {
                if ["SMALLINT", "INTEGER", "BIGINT"].contains(&upper.as_str()) {
                    definition.push_str(" GENERATED BY DEFAULT AS IDENTITY");
                    sequence = Some(format!(
                        "SELECT setval(pg_get_serial_sequence({}, {}), GREATEST(n - 1, 1), n > 1) FROM (SELECT GREATEST(COALESCE(MAX({col}), 0) + 1, {}) AS n FROM {q_table}) AS next",
                        pg_literal(&q_table),
                        pg_literal(&c.name),
                        table.auto_increment.unwrap_or(1),
                        col = quote_pg(&c.name)
                    ));
                } else {
                    block(&mut plan, Some(name), format!("{place} is AUTO_INCREMENT but becomes {target_type}, which can't hold an identity."));
                }
            } else if let Some(raw) = &c.default {
                let raw = enum_label(raw, &c.column_type, catalog.mariadb);
                match types::pg_default(&raw, &c.extra, &upper, catalog.mariadb) {
                    Ok(Some(default)) => definition.push_str(&format!(" DEFAULT {default}")),
                    Ok(None) => {}
                    Err(why) => {
                        let col = quote_pg(&c.name);
                        let manual = match types::default_expression(&raw, &c.extra, catalog.mariadb) {
                            Some(expression) => {
                                warn(&mut plan, Some(name), format!("{place}'s default is an expression, {expression}; the column has none until Manual SQL sets it, translated."));
                                let translated = translate::column_expression(&names, expression);
                                Manual {
                                    table: Some(name.clone()),
                                    reason: match translated.problems.as_slice() {
                                        [] => format!("{place}'s default is the expression {expression} in MySQL; this is it translated: check it."),
                                        problems => format!("{place}'s default is the expression {expression} in MySQL; the translation needs finishing by hand: {}.", problems.join("; ")),
                                    },
                                    sql: format!("ALTER TABLE {q_table} ALTER COLUMN {col} SET DEFAULT CAST({} AS {target_type});", translated.statements[0]),
                                }
                            }
                            None => {
                                warn(&mut plan, Some(name), format!("{place}: {why}; the column has no default for now."));
                                Manual {
                                    table: Some(name.clone()),
                                    reason: format!("{place}: {why}."),
                                    sql: format!("ALTER TABLE {q_table} ALTER COLUMN {col} SET DEFAULT /* translate: {} */;", raw.replace("*/", "* /")),
                                }
                            }
                        };
                        plan.manual.push(manual);
                    }
                }
            }
            if c.updates_on_change() {
                if c.extra.contains("current_timestamp") {
                    warn(&mut plan, Some(name), format!("{place} is ON UPDATE CURRENT_TIMESTAMP; PostgreSQL needs a trigger for that, written for you to review."));
                    plan.manual.push(Manual {
                        table: Some(name.clone()),
                        reason: format!("{place} refreshes on every UPDATE in MySQL; this trigger does the same."),
                        sql: update_trigger(schema, name, &c.name),
                    });
                } else {
                    block(&mut plan, Some(name), format!("{place} has ON UPDATE {}, which has no PostgreSQL equal.", c.extra));
                }
            }
            if !c.comment.is_empty() {
                let comment = format!("COMMENT ON COLUMN {q_table}.{} IS {}", quote_pg(&c.name), pg_literal(&c.comment));
                undone.push((&c.name, comment.clone()));
                comments.push(comment);
            }
            definitions.push(definition);
            columns.push(ColumnPlan {
                name: c.name.clone(),
                source_type: c.column_type.clone(),
                target_type,
                kind,
                note,
            });
        }
        let key: Vec<usize> = table
            .primary_key
            .iter()
            .filter_map(|k| columns.iter().position(|c| c.name.eq_ignore_ascii_case(k)))
            .collect();
        if table.primary_key.is_empty() {
            warn(&mut plan, Some(name), format!("{name} has no primary key: it copies in one pass, and a stopped run copies it again from the start."));
        } else {
            let pkey = types::bounded_name(&format!("{name}_pkey"), &format!("{name}\0pkey"));
            let key_columns: Vec<String> = table.primary_key.iter().map(|k| quote_pg(k)).collect();
            definitions.push(format!("CONSTRAINT {} PRIMARY KEY ({})", quote_pg(&pkey), key_columns.join(", ")));
        }
        if !table.comment.is_empty() {
            comments.insert(0, format!("COMMENT ON TABLE {q_table} IS {}", pg_literal(&table.comment)));
        }

        let mut indexes = Vec::new();
        for index in &table.indexes {
            let label = format!("{name}.{}", index.name);
            if index.kind == "FULLTEXT" || index.kind == "SPATIAL" {
                warn(&mut plan, Some(name), format!("The {} index {label} isn't carried over.", index.kind.to_lowercase()));
                if index.kind == "FULLTEXT" {
                    let text: Vec<String> = index
                        .columns
                        .iter()
                        .filter_map(|c| c.name.as_ref())
                        .map(|c| format!("coalesce({}, '')", quote_pg(c)))
                        .collect();
                    plan.manual.push(Manual {
                        table: Some(name.clone()),
                        reason: format!("{label} is a FULLTEXT index; PostgreSQL searches text with tsvector and a GIN index."),
                        sql: format!(
                            "CREATE INDEX {} ON {q_table} USING gin (to_tsvector('simple', {}));",
                            quote_pg(&types::index_name(name, &index.name)),
                            text.join(" || ' ' || ")
                        ),
                    });
                }
                continue;
            }
            if index.columns.iter().any(|c| c.name.is_none()) {
                warn(&mut plan, Some(name), format!("The index {label} uses an expression and isn't carried over."));
                continue;
            }
            let parts: Vec<String> = index
                .columns
                .iter()
                .map(|c| {
                    let column = quote_pg(c.name.as_deref().unwrap_or_default());
                    let part = match c.prefix {
                        Some(n) => format!("(substring({column} from 1 for {n}))"),
                        None => column,
                    };
                    if c.descending { format!("{part} DESC") } else { part }
                })
                .collect();
            let create = format!(
                "CREATE {}INDEX IF NOT EXISTS {} ON {q_table} ({})",
                if index.unique { "UNIQUE " } else { "" },
                quote_pg(&types::index_name(name, &index.name)),
                parts.join(", ")
            );
            let comment = (!index.comment.is_empty()).then(|| {
                format!("COMMENT ON INDEX {} IS {}", qualified(schema, &types::index_name(name, &index.name)), pg_literal(&index.comment))
            });
            for column in index.columns.iter().filter_map(|c| c.name.as_deref()) {
                undone.push((column, create.clone()));
                undone.extend(comment.clone().map(|comment| (column, comment)));
            }
            indexes.push(create);
            comments.extend(comment);
        }

        // Dropped and added again, computed: the copy filled it with
        // MySQL's values, and PostgreSQL can't make a column generated.
        for (c, target_type) in generated {
            let place = format!("{name}.{}", c.name);
            let col = quote_pg(&c.name);
            let translated = translate::column_expression(&names, &c.generation);
            let mut sql = format!(
                "ALTER TABLE {q_table} DROP COLUMN IF EXISTS {col},\n  ADD COLUMN {col} {target_type} GENERATED ALWAYS AS (CAST({} AS {target_type})) STORED;",
                translated.statements[0]
            );
            for (_, statement) in undone.iter().filter(|(column, _)| column.eq_ignore_ascii_case(&c.name)) {
                sql.push_str(&format!("\n{statement};"));
            }
            plan.manual.push(Manual {
                table: Some(name.clone()),
                reason: match translated.problems.as_slice() {
                    [] => format!(
                        "{place} is generated in MySQL as {}. This computes it in PostgreSQL too, translated: check it. It becomes the table's last column.",
                        c.generation
                    ),
                    problems => format!(
                        "{place} is generated in MySQL as {}; the translation needs finishing by hand: {}.",
                        c.generation,
                        problems.join("; ")
                    ),
                },
                sql,
            });
        }

        let mut foreign_keys = Vec::new();
        for fk in &table.foreign_keys {
            let constraint = types::bounded_name(&fk.name, &format!("{name}\0{}", fk.name));
            let columns: Vec<String> = fk.columns.iter().map(|c| quote_pg(c)).collect();
            let referenced: Vec<String> = fk.ref_columns.iter().map(|c| quote_pg(c)).collect();
            let mut sql = format!(
                "ALTER TABLE {q_table} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                quote_pg(&constraint),
                columns.join(", "),
                qualified(schema, &fk.ref_table),
                referenced.join(", ")
            );
            for (event, rule) in [("DELETE", &fk.on_delete), ("UPDATE", &fk.on_update)] {
                if matches!(rule.as_str(), "CASCADE" | "SET NULL" | "SET DEFAULT" | "RESTRICT") {
                    sql.push_str(&format!(" ON {event} {rule}"));
                }
            }
            if fk.ref_schema != catalog.database {
                warn(&mut plan, Some(name), format!("The foreign key {name}.{} points into the database {}; it isn't carried over.", fk.name, fk.ref_schema));
            } else if !chosen.contains(&fk.ref_table) {
                warn(&mut plan, Some(name), format!("The foreign key {name}.{} points to {}, which isn't being migrated; its SQL is saved for later.", fk.name, fk.ref_table));
                plan.manual.push(Manual {
                    table: Some(name.clone()),
                    reason: format!("{} wasn't migrated; run this once it is.", fk.ref_table),
                    sql: format!("{sql};"),
                });
            } else {
                let joined: Vec<String> = fk
                    .columns
                    .iter()
                    .zip(&fk.ref_columns)
                    .map(|(from, to)| format!("p.{} = c.{}", quote_pg(to), quote_pg(from)))
                    .collect();
                let present: Vec<String> = fk.columns.iter().map(|c| format!("c.{} IS NOT NULL", quote_pg(c))).collect();
                let orphans = format!(
                    "SELECT c.* FROM {q_table} c WHERE {} AND NOT EXISTS (SELECT 1 FROM {} p WHERE {})",
                    present.join(" AND "),
                    qualified(schema, &fk.ref_table),
                    joined.join(" AND ")
                );
                foreign_keys.push(ForeignKeyPlan { name: constraint, sql, orphans });
            }
        }

        plan.tables.push(TablePlan {
            name: name.clone(),
            rows: table.rows,
            bytes: table.bytes,
            key_types: key.iter().map(|&k| columns[k].source_type.clone()).collect(),
            key,
            columns,
            create: format!("CREATE TABLE {q_table} (\n  {}\n)", definitions.join(",\n  ")),
            indexes,
            parents: table
                .foreign_keys
                .iter()
                .filter(|fk| fk.ref_schema == catalog.database && chosen.contains(&fk.ref_table))
                .map(|fk| fk.ref_table.clone())
                .collect(),
            foreign_keys,
            comments,
            sequence,
            exists: exists.is_some(),
        });
    }

    objects(&mut plan, catalog, schema, &chosen);
    plan
}

/// What the names in MySQL's SQL refer to, as made in `schema`.
fn names(catalog: &Catalog, schema: &str) -> Names {
    Names::new(
        &catalog.database,
        schema,
        catalog.tables.iter().flat_map(|t| std::iter::once(t.name.clone()).chain(t.columns.iter().map(|c| c.name.clone()))),
    )
}

/// Views, routines and triggers (on the tables chosen), translated: those
/// that translate whole are made; the rest go to Manual SQL with their
/// draft.
fn objects(plan: &mut Plan, catalog: &Catalog, schema: &str, chosen: &BTreeSet<String>) {
    let names = names(catalog, schema);
    let unread = || vec!["its definition couldn't be read: only its definer, or a user with SHOW_ROUTINE or SHOW VIEW, can".to_string()];
    let mut all: Vec<(&str, &str, Option<&str>, &str, Translated)> = Vec::new();
    for routine in &catalog.routines {
        let kind = if routine.procedure { "procedure" } else { "function" };
        let mut translated = translate::routine(&names, routine);
        if routine.body.trim().is_empty() {
            translated.problems = unread();
        }
        all.push((kind, &routine.name, None, &routine.body, translated));
    }
    for view in &catalog.views {
        let mut translated = translate::view(&names, &view.name, &view.definition);
        if view.definition.trim().is_empty() {
            translated.problems = unread();
        }
        all.push(("view", &view.name, None, &view.definition, translated));
    }
    for trigger in catalog.triggers.iter().filter(|t| chosen.contains(&t.table)) {
        all.push(("trigger", &trigger.name, Some(&trigger.table), &trigger.body, translate::trigger(&names, trigger)));
    }
    let (mut made, mut left) = (0, 0);
    for (kind, name, table, source, translated) in all {
        if translated.problems.is_empty() {
            made += 1;
            plan.objects.push(ObjectPlan {
                kind: kind.into(),
                name: name.into(),
                table: table.map(str::to_string),
                statements: translated.statements,
            });
            continue;
        }
        left += 1;
        let mut reason = format!("The {kind} {name} needs finishing by hand: {}.", translated.problems.join("; "));
        if !source.trim().is_empty() {
            reason.push_str("\nIn MySQL:");
            for line in source.trim().lines() {
                reason.push_str(&format!("\n  {line}"));
            }
        }
        let sql = translated.statements.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n");
        plan.manual.push(Manual { table: table.map(str::to_string), reason, sql });
    }
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    if made > 0 {
        plan.issues.push(Issue {
            blocker: false,
            table: None,
            fix: None,
            text: format!(
                "{made} view{}, function{0} and trigger{0} in all are translated to PostgreSQL and made last: \
                 check they behave as they did.",
                plural(made)
            ),
        });
    }
    if left > 0 {
        plan.issues.push(Issue {
            blocker: false,
            table: None,
            fix: None,
            text: format!("{left} view{}, function{0} or trigger{0} can't be translated whole: see Manual SQL.", plural(left)),
        });
    }
}

/// MySQL's ON UPDATE CURRENT_TIMESTAMP as a trigger: the column is
/// refreshed when an UPDATE leaves it as it was.
fn update_trigger(schema: &str, table: &str, column: &str) -> String {
    let function = types::bounded_name(&format!("{table}_{column}_on_update"), &format!("{table}\0{column}\0fn"));
    let col = quote_pg(column);
    format!(
        "CREATE OR REPLACE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS $$\nBEGIN\n  IF NEW.{col} IS NOT DISTINCT FROM OLD.{col} THEN\n    NEW.{col} := CURRENT_TIMESTAMP;\n  END IF;\n  RETURN NEW;\nEND\n$$;\nCREATE TRIGGER {t} BEFORE UPDATE ON {table} FOR EACH ROW EXECUTE FUNCTION {f}();",
        f = qualified(schema, &function),
        t = quote_pg(&function),
        table = qualified(schema, table),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mysql::{Column, ForeignKey, Index, IndexColumn};

    fn column(name: &str, column_type: &str) -> Column {
        Column { name: name.into(), column_type: column_type.into(), nullable: false, ..Default::default() }
    }

    fn catalog() -> Catalog {
        let users = Table {
            name: "users".into(),
            engine: "InnoDB".into(),
            rows: 10,
            auto_increment: None,
            columns: vec![
                Column { key: "PRI".into(), ..column("id", "char(36)") },
                column("email", "varchar(255)"),
                column("active", "tinyint(1)"),
                Column { default: Some("CURRENT_TIMESTAMP".into()), extra: "default_generated on update current_timestamp".into(), ..column("updated_at", "timestamp") },
                column("role", "enum('admin','user')"),
            ],
            primary_key: vec!["id".into()],
            indexes: vec![Index {
                name: "email".into(),
                unique: true,
                kind: "BTREE".into(),
                columns: vec![IndexColumn { name: Some("email".into()), prefix: Some(20), descending: false }],
                comment: String::new(),
            }],
            ..Default::default()
        };
        let orders = Table {
            name: "orders".into(),
            engine: "InnoDB".into(),
            rows: 100,
            auto_increment: Some(101),
            columns: vec![
                Column { key: "PRI".into(), extra: "auto_increment".into(), ..column("id", "bigint unsigned") },
                column("user_id", "char(36)"),
                Column { nullable: true, ..column("shipped", "datetime") },
                column("total", "decimal(10,2)"),
            ],
            primary_key: vec!["id".into()],
            foreign_keys: vec![ForeignKey {
                name: "orders_user".into(),
                columns: vec!["user_id".into()],
                ref_schema: "shop".into(),
                ref_table: "users".into(),
                ref_columns: vec!["id".into()],
                on_update: "NO ACTION".into(),
                on_delete: "CASCADE".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let log = Table { name: "log".into(), engine: "MyISAM".into(), columns: vec![column("line", "text")], ..Default::default() };
        Catalog {
            database: "shop".into(),
            version: "8.0.36".into(),
            tables: vec![log, orders, users],
            views: vec![crate::mysql::View {
                name: "totals".into(),
                definition: "select `shop`.`orders`.`user_id` AS `user_id`,count(0) AS `orders` from `shop`.`orders` \
                             group by `shop`.`orders`.`user_id`"
                    .into(),
            }],
            triggers: vec![crate::mysql::Trigger {
                name: "users_lower".into(),
                table: "users".into(),
                timing: "BEFORE".into(),
                event: "INSERT".into(),
                body: "SET NEW.email = LOWER(NEW.email)".into(),
            }],
            ..Default::default()
        }
    }

    /// Labels keep their case: TypeORM's enums are upper case, and their
    /// defaults name them.
    #[test]
    fn enum_labels_keep_their_case() {
        let mut catalog = catalog();
        let users = catalog.tables.iter_mut().find(|t| t.name == "users").unwrap();
        users.columns.push(Column {
            default: Some("active".into()),
            ..column("status", "enum('ACTIVE','INACTIVE')")
        });
        let plan = build(&catalog, &Checks::new(), &Options::default(), &Target::default(), false);
        let status = plan.enums.iter().find(|(name, _)| name == "users_status_enum").unwrap();
        assert_eq!(status.1, "CREATE TYPE \"public\".\"users_status_enum\" AS ENUM ('ACTIVE', 'INACTIVE')");
        let users = plan.tables.iter().find(|t| t.name == "users").unwrap();
        assert!(users.create.contains("\"status\" \"public\".\"users_status_enum\" NOT NULL DEFAULT 'ACTIVE'"), "{}", users.create);
        assert_eq!(enum_label("'inactive'", "enum('ACTIVE','INACTIVE')", true), "'INACTIVE'");
        assert_eq!(enum_label("other", "enum('ACTIVE')", false), "other");
        assert_eq!(enum_label("x", "varchar(9)", false), "x");
    }

    #[test]
    fn plans_types_keys_and_objects() {
        let plan = build(&catalog(), &Checks::new(), &Options::default(), &Target::default(), false);
        assert_eq!(plan.blockers().count(), 0, "{:?}", plan.issues);
        let users = plan.tables.iter().find(|t| t.name == "users").unwrap();
        assert_eq!(
            users.create,
            "CREATE TABLE \"public\".\"users\" (\n  \"id\" UUID NOT NULL,\n  \"email\" VARCHAR(255) NOT NULL,\n  \"active\" BOOLEAN NOT NULL,\n  \
             \"updated_at\" TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,\n  \"role\" \"public\".\"users_role_enum\" NOT NULL,\n  \
             CONSTRAINT \"users_pkey\" PRIMARY KEY (\"id\")\n)"
        );
        assert_eq!(users.indexes, ["CREATE UNIQUE INDEX IF NOT EXISTS \"users_email\" ON \"public\".\"users\" ((substring(\"email\" from 1 for 20)))"]);
        assert_eq!(plan.enums[0].1, "CREATE TYPE \"public\".\"users_role_enum\" AS ENUM ('admin', 'user')");
        let orders = plan.tables.iter().find(|t| t.name == "orders").unwrap();
        assert!(orders.create.contains("\"id\" BIGINT NOT NULL GENERATED BY DEFAULT AS IDENTITY"), "no data says it fits: {}", orders.create);
        assert!(orders.create.contains("\"user_id\" UUID NOT NULL"), "follows the key it references");
        assert_eq!(orders.columns[2].kind, Kind::Temporal);
        assert!(orders.sequence.as_ref().unwrap().contains("101"));
        assert_eq!(
            orders.foreign_keys[0].sql,
            "ALTER TABLE \"public\".\"orders\" ADD CONSTRAINT \"orders_user\" FOREIGN KEY (\"user_id\") REFERENCES \"public\".\"users\" (\"id\") ON DELETE CASCADE"
        );
        assert_eq!(
            orders.foreign_keys[0].orphans,
            "SELECT c.* FROM \"public\".\"orders\" c WHERE c.\"user_id\" IS NOT NULL AND NOT EXISTS \
             (SELECT 1 FROM \"public\".\"users\" p WHERE p.\"id\" = c.\"user_id\")"
        );
        assert_eq!(orders.key, [0]);
        let log = plan.tables.iter().find(|t| t.name == "log").unwrap();
        assert!(log.key.is_empty());
        let warnings: Vec<&str> = plan.warnings().map(|w| w.text.as_str()).collect();
        assert!(warnings.iter().any(|w| w.contains("MyISAM")));
        assert!(warnings.iter().any(|w| w.contains("no primary key")));
        assert!(warnings.iter().any(|w| w.contains("translated to PostgreSQL")));
        assert_eq!(plan.objects.len(), 2, "{:?}", plan.objects);
        assert_eq!(
            plan.objects[0].statements[0],
            "CREATE OR REPLACE VIEW \"public\".\"totals\" AS\nselect \"public\".\"orders\".\"user_id\" AS \"user_id\",count(0) AS \"orders\" \
             from \"public\".\"orders\" group by \"public\".\"orders\".\"user_id\""
        );
        assert_eq!(plan.objects[1].kind, "trigger");
        assert!(plan.manual.iter().any(|m| m.sql.contains("CREATE TRIGGER")));
    }

    /// Their expressions are translated into Manual SQL that runs, and
    /// what dropping the column takes with it is made again.
    #[test]
    fn generated_columns_and_expression_defaults_translate() {
        let mut catalog = catalog();
        let orders = catalog.tables.iter_mut().find(|t| t.name == "orders").unwrap();
        orders.columns.push(Column { nullable: true, ..column("meta", "json") });
        orders.columns.push(Column {
            extra: "stored generated".into(),
            generation: "(json_unquote(json_extract(`meta`,_utf8mb4'$.gift')) = _utf8mb4'true')".into(),
            comment: "From meta".into(),
            nullable: true,
            ..column("is_gift", "tinyint(1)")
        });
        orders.columns.push(Column { default: Some("uuid()".into()), extra: "default_generated".into(), ..column("ref", "char(36)") });
        orders.indexes.push(Index {
            name: "gift_total".into(),
            kind: "BTREE".into(),
            columns: vec![
                IndexColumn { name: Some("is_gift".into()), prefix: None, descending: false },
                IndexColumn { name: Some("total".into()), prefix: None, descending: false },
            ],
            comment: "Gifts".into(),
            ..Default::default()
        });
        let plan = build(&catalog, &Checks::new(), &Options::default(), &Target::default(), false);
        let gift = plan.manual.iter().find(|m| m.sql.contains("\"is_gift\"")).unwrap();
        assert_eq!(
            gift.sql,
            "ALTER TABLE \"public\".\"orders\" DROP COLUMN IF EXISTS \"is_gift\",\n  ADD COLUMN \"is_gift\" BOOLEAN GENERATED ALWAYS AS \
             (CAST((((jsonb_path_query_first((\"meta\")::jsonb, ('$.gift')::jsonpath)) #>> '{}') = 'true') AS BOOLEAN)) STORED;\n\
             COMMENT ON COLUMN \"public\".\"orders\".\"is_gift\" IS 'From meta';\n\
             CREATE INDEX IF NOT EXISTS \"orders_gift_total\" ON \"public\".\"orders\" (\"is_gift\", \"total\");\n\
             COMMENT ON INDEX \"public\".\"orders_gift_total\" IS 'Gifts';"
        );
        assert!(gift.reason.contains("check it"), "{}", gift.reason);
        let orders = plan.tables.iter().find(|t| t.name == "orders").unwrap();
        assert!(orders.create.contains("\"is_gift\" BOOLEAN,"), "copied as a plain column: {}", orders.create);
        assert!(orders.create.contains("\"ref\" CHAR(36) NOT NULL,"), "no default until Manual SQL: {}", orders.create);
        let reference = plan.manual.iter().find(|m| m.sql.contains("\"ref\"")).unwrap();
        assert_eq!(reference.sql, "ALTER TABLE \"public\".\"orders\" ALTER COLUMN \"ref\" SET DEFAULT CAST(gen_random_uuid()::text AS CHAR(36));");
        assert!(plan.warnings().any(|w| w.text.contains("orders.ref's default is an expression")));

        // What can't be translated says so.
        let orders = catalog.tables.iter_mut().find(|t| t.name == "orders").unwrap();
        orders.columns.iter_mut().find(|c| c.name == "is_gift").unwrap().generation = "(`total` div 2)".into();
        let plan = build(&catalog, &Checks::new(), &Options::default(), &Target::default(), false);
        let gift = plan.manual.iter().find(|m| m.sql.contains("\"is_gift\"")).unwrap();
        assert!(gift.reason.ends_with("needs finishing by hand: integer division (DIV)."), "{}", gift.reason);
    }

    #[test]
    fn the_data_decides() {
        let mut checks = Checks::new();
        checks.insert(("users".into(), "id".into()), ColumnCheck { not_uuids: 2, ..Default::default() });
        checks.insert(("orders".into(), "id".into()), ColumnCheck { max: Some(u64::MAX as u128), ..Default::default() });
        checks.insert(("orders".into(), "shipped".into()), ColumnCheck { zero_dates: 3, ..Default::default() });
        checks.insert(("users".into(), "active".into()), ColumnCheck { not_booleans: 1, ..Default::default() });
        checks.insert(("users".into(), "role".into()), ColumnCheck { enum_markers: 4, ..Default::default() });
        let plan = build(&catalog(), &checks, &Options::default(), &Target::default(), false);
        let users = plan.tables.iter().find(|t| t.name == "users").unwrap();
        let orders = plan.tables.iter().find(|t| t.name == "orders").unwrap();
        assert!(users.create.contains("\"id\" CHAR(36)") && orders.create.contains("\"user_id\" CHAR(36)"), "both ends stay text");
        assert!(plan.enums[0].1.ends_with("'user', '')"));
        let blockers: Vec<&str> = plan.blockers().map(|b| b.text.as_str()).collect();
        assert!(blockers.iter().any(|b| b.contains("AUTO_INCREMENT with values past BIGINT")), "{blockers:?}");
        assert!(blockers.iter().any(|b| b.contains("aren't 0 or 1")));
        assert!(plan.warnings().any(|w| w.text.contains("zero date") && w.text.contains("NULL")), "nullable: a warning");
        // Each suggestion, to take in a click.
        let fixes: Vec<&Fix> = plan.issues.iter().filter_map(|i| i.fix.as_ref()).collect();
        assert!(fixes.contains(&&Fix::Cast("users.active=smallint".into())), "{fixes:?}");
        assert!(fixes.contains(&&Fix::SourceSql("SELECT * FROM `users` WHERE `role` = '';".into())), "{fixes:?}");
        // A cast settles both.
        let options = Options { casts: "users.active=smallint\norders.id=numeric(20)".into(), ..Default::default() };
        let plan = build(&catalog(), &checks, &options, &Target::default(), false);
        let blockers: Vec<&str> = plan.blockers().map(|b| b.text.as_str()).collect();
        assert!(blockers.iter().any(|b| b.contains("can't hold an identity")), "a numeric identity still can't be: {blockers:?}");
        assert!(!blockers.iter().any(|b| b.contains("0 or 1")));
    }

    #[test]
    fn the_target_and_the_choice() {
        let target = Target { tables: [("users".to_string(), false)].into(), enums: BTreeSet::new() };
        let plan = build(&catalog(), &Checks::new(), &Options::default(), &target, false);
        let taken = plan.blockers().find(|b| b.text.contains("already in the schema")).unwrap();
        assert_eq!(taken.fix, Some(Fix::TargetSql("DROP TABLE \"public\".\"users\";".into())));
        assert_eq!(build(&catalog(), &Checks::new(), &Options::default(), &target, true).blockers().count(), 0, "resuming");
        let options = Options { tables: Some(["orders".to_string()].into()), ..Default::default() };
        let plan = build(&catalog(), &Checks::new(), &options, &Target::default(), false);
        assert_eq!(plan.skipped, ["log", "users"]);
        assert!(plan.tables[0].foreign_keys.is_empty());
        assert!(plan.manual.iter().any(|m| m.sql.contains("REFERENCES \"public\".\"users\"")));
        assert!(plan.tables[0].create.contains("\"user_id\" UUID"), "matches users.id when users moves later");
        let data_only = Options { phase: Phase::DataOnly, ..Default::default() };
        assert!(build(&catalog(), &Checks::new(), &data_only, &Target::default(), false).blockers().any(|b| b.text.contains("data-only")));
    }

    /// Answers every scan; orders has a zero date in each of its columns.
    #[derive(Default)]
    struct Scanned(std::sync::Mutex<Vec<String>>);

    impl Database for Scanned {
        fn dialect(&self) -> tm_core::Dialect {
            tm_core::Dialect::Mysql
        }
        fn tables(&self) -> Result<Vec<tm_core::TableInfo>> {
            Ok(vec![])
        }
        fn columns(&self, _: &tm_core::TableInfo) -> Result<Vec<tm_core::ColumnInfo>> {
            Ok(vec![])
        }
        fn execute(&self, sql: &str) -> Result<tm_core::QueryResult> {
            let table = sql.rsplit("FROM ").next().unwrap().trim_matches('`').to_string();
            self.0.lock().unwrap().push(table.clone());
            let found = Value::Int(if table == "orders" { 1 } else { 0 });
            Ok(tm_core::QueryResult { rows: vec![vec![found; 16]], ..Default::default() })
        }
        fn execute_in_transaction(&self, _: &[String]) -> Result<u64> {
            Ok(0)
        }
    }

    #[test]
    fn scans_are_kept_until_they_find_something() {
        let (db, mut catalog) = (Scanned::default(), catalog());
        let chosen: BTreeSet<String> = catalog.tables.iter().map(|t| t.name.clone()).collect();
        let (mut scans, none, go) = (Scans::new(), BTreeSet::new(), AtomicBool::new(false));
        let read = |catalog: &Catalog, scans: &mut Scans, settled: &BTreeSet<String>| {
            check(&db, catalog, &chosen, scans, settled, &go, &mut |_, _, _| {}).unwrap();
            std::mem::take(&mut *db.0.lock().unwrap())
        };
        assert_eq!(read(&catalog, &mut scans, &none), ["log", "orders", "users"]);
        // What found nothing stands; orders' zero dates may have been fixed.
        assert_eq!(read(&catalog, &mut scans, &none), ["orders"]);
        // A table copied by the run being resumed keeps its scan.
        assert!(read(&catalog, &mut scans, &BTreeSet::from(["orders".to_string()])).is_empty());
        // A table whose columns changed is read again.
        catalog.tables[2].columns.push(column("born", "date"));
        assert_eq!(read(&catalog, &mut scans, &none), ["orders", "users"]);
        assert_eq!(scans["orders"].columns["shipped"].zero_dates, 1);
        assert!(!scans["users"].columns.values().any(|c| !c.is_clean()), "only what was found is kept");

        let stop = AtomicBool::new(true);
        let stopped = check(&db, &catalog, &chosen, &mut Scans::new(), &none, &stop, &mut |_, _, _| {}).unwrap_err();
        assert!(stopped.is::<crate::Stopped>());
        assert!(db.0.lock().unwrap().is_empty(), "nothing read once stopped");
    }
}
