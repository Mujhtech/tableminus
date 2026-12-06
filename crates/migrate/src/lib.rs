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

pub use plan::{Issue, Manual, ObjectPlan, Options, Phase, Plan};
pub use run::{Checkpoint, Outcome, Run, Status, TableState};

use std::collections::BTreeSet;

use anyhow::Result;
use tm_core::Database;

/// Read the MySQL side, look at what the target schema holds, check the
/// data the schema can't vouch for, and plan. `progress` hears each table
/// checked, its place, and the count.
pub fn prepare(
    source: &dyn Database,
    target: &dyn Database,
    options: &Options,
    resuming: bool,
    progress: &mut dyn FnMut(&str, usize, usize),
) -> Result<Plan> {
    let catalog = mysql::read(source)?;
    let existing = plan::target(target, options.schema.trim())?;
    let casts = types::Casts::parse(&options.casts).unwrap_or_default();
    let chosen: BTreeSet<String> = catalog
        .tables
        .iter()
        .map(|t| t.name.clone())
        .filter(|name| options.tables.as_ref().is_none_or(|only| only.contains(name)))
        .collect();
    let checks = plan::check(source, &catalog, &chosen, &casts, progress)?;
    Ok(plan::build(&catalog, &checks, options, &existing, resuming))
}
