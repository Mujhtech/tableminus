//! Moving a MySQL (or MariaDB) database into PostgreSQL, after pgstream:
//! read the schema, check the data where the schema can't tell how it
//! converts, plan every object, then copy the rows from one consistent
//! snapshot in key order, so a stopped run picks up where it was.

pub mod copy;
pub mod mysql;
pub mod plan;
pub mod run;
pub mod translate;
pub mod types;

pub use plan::{Fix, Issue, Manual, ObjectPlan, Options, Phase, Plan, Scans};
pub use run::{Checkpoint, Outcome, Run, Status, TableState};

use std::{collections::BTreeSet, sync::atomic::AtomicBool};

use anyhow::Result;
use tm_core::Database;

/// Stop was pressed while the data was being checked; nothing was written.
#[derive(Debug)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped while checking the data")
    }
}

impl std::error::Error for Stopped {}

/// Read the MySQL side, look at what the target schema holds, check the
/// data the schema can't vouch for, and plan. `resume` is the checkpoint
/// of a run being resumed. A table scanned before, in `scans`, may not be
/// read again (see [`plan::check`]); what is read is added. `stop` ends the
/// checks with [`Stopped`]. `progress` hears each table checked, its
/// place, and the count.
pub fn prepare(
    source: &dyn Database,
    target: &dyn Database,
    options: &Options,
    resume: Option<&Checkpoint>,
    scans: &mut Scans,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(&str, usize, usize),
) -> Result<Plan> {
    let catalog = mysql::read(source)?;
    let existing = plan::target(target, options.schema.trim())?;
    let chosen: BTreeSet<String> = catalog
        .tables
        .iter()
        .map(|t| t.name.clone())
        .filter(|name| options.tables.as_ref().is_none_or(|only| only.contains(name)))
        .collect();
    // The tables a resumed run copied keep the scans their types came from.
    let mut settled = BTreeSet::new();
    for (name, table) in resume.map(|c| &c.tables).into_iter().flatten() {
        if table.done {
            settled.insert(name.clone());
            if let Some(scan) = resume.and_then(|c| c.scans.get(name)) {
                scans.insert(name.clone(), scan.clone());
            }
        }
    }
    let checks = plan::check(source, &catalog, &chosen, scans, &settled, stop, progress)?;
    let mut plan = plan::build(&catalog, &checks, options, &existing, resume.is_some());
    plan.scans = scans.iter().filter(|(name, _)| chosen.contains(*name)).map(|(n, s)| (n.clone(), s.clone())).collect();
    Ok(plan)
}
