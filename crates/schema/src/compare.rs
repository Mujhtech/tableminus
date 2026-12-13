//! Two databases' structure compared: the tables and views that differ,
//! and the statements that make the target match the source, in an order
//! that runs: views and keys that may stand in the way dropped first,
//! tables made in the order their keys need, keys added once both ends
//! exist, views made last.

use std::collections::{HashMap, HashSet};

use tm_core::{CheckInfo, ColumnInfo, Dialect, ForeignKey, IndexInfo, TableInfo, TableKind, TableStructure};

use crate::{
    Change, ColumnDef, SchemaError, add_check, add_foreign_key, alter_foreign_key, alter_table, create_index, create_table, drop_check,
    drop_foreign_key, drop_index, drop_table, edit_view, foreign_key_features,
    ddl::{split_ddl, tokens},
    foreign::{Rebuild, sqlite_rebuild},
};

/// One database: its name (MySQL's views name theirs) and every table and
/// view in it, with its structure.
pub struct Side<'a> {
    pub database: &'a str,
    pub tables: &'a [(TableInfo, TableStructure)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Only in the source: made in the target.
    Create,
    Change,
    /// Only in the target: dropped from it.
    Drop,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Create => "Create",
            Status::Change => "Change",
            Status::Drop => "Drop",
        }
    }
}

/// When a statement runs, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    DropViews,
    DropKeys,
    CreateTables,
    AlterTables,
    AddKeys,
    DropTables,
    Views,
}

/// A table or view that differs.
#[derive(Clone, Debug)]
pub struct Difference {
    /// As the target names it.
    pub object: TableInfo,
    pub status: Status,
    /// What differs, a line each (`column email: varchar(100) → varchar(200)`).
    pub details: Vec<String>,
    /// What differs that no statement here changes, a line each.
    pub notes: Vec<String>,
    statements: Vec<(Step, String)>,
    /// A column retyped or dropped, which PostgreSQL refuses while a view
    /// reads the table.
    reshapes: bool,
}

impl Difference {
    fn new(object: TableInfo, status: Status) -> Self {
        Self { object, status, details: vec![], notes: vec![], statements: vec![], reshapes: false }
    }

    pub fn statements(&self) -> impl Iterator<Item = &str> {
        self.statements.iter().map(|(_, s)| s.as_str())
    }

    fn push(&mut self, step: Step, sql: impl AsRef<str>) {
        let sql = sql.as_ref().trim().trim_end_matches(';').trim_end();
        if !sql.is_empty() {
            self.statements.push((step, sql.to_string()));
        }
    }

    fn push_all(&mut self, step: Step, written: Result<Vec<String>, SchemaError>, what: &str) {
        match written {
            Ok(statements) => statements.iter().for_each(|sql| self.push(step, sql)),
            Err(err) => self.notes.push(format!("{what} isn't written: {err}")),
        }
    }
}

/// The differences that make `target` match `source`: tables (made in the
/// order their keys need, changed, dropped), then views.
pub fn compare(d: Dialect, source: &Side, target: &Side) -> Vec<Difference> {
    let schemas = |side: &Side| side.tables.iter().map(|(t, _)| t.schema.clone()).collect::<HashSet<_>>();
    let (ours, theirs) = (schemas(source), schemas(target));
    // A schema a side (`public` here, `shop` there): tables match by name.
    let by_name = ours.len() <= 1 && theirs.len() <= 1;
    let cx = Compare {
        d,
        from_db: source.database,
        to_db: target.database,
        to_schema: by_name.then(|| theirs.iter().next().cloned().flatten()),
        from_schema: ours.iter().next().cloned().flatten(),
    };
    let key = |t: &TableInfo| (if by_name { None } else { t.schema.clone() }, t.name.clone(), t.kind);
    let in_target: HashMap<_, _> = target.tables.iter().map(|entry| (key(&entry.0), entry)).collect();
    let in_source: HashSet<_> = source.tables.iter().map(|(t, _)| key(t)).collect();
    let tables = |side: &Side| -> Vec<(TableInfo, TableStructure)> {
        side.tables.iter().filter(|(t, _)| t.kind == TableKind::Table).cloned().collect()
    };

    let mut out = Vec::new();
    let created: Vec<_> = tables(source).into_iter().filter(|(t, _)| !in_target.contains_key(&key(t))).collect();
    for (table, structure) in in_key_order(created, false) {
        out.push(cx.create(&table, &structure));
    }
    let mut source_tables = tables(source);
    source_tables.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    for (table, structure) in &source_tables {
        if let Some((theirs, their_structure)) = in_target.get(&key(table)) {
            out.extend(cx.change(structure, theirs, their_structure));
        }
    }
    let dropped: Vec<_> = tables(target).into_iter().filter(|(t, _)| !in_source.contains(&key(t))).collect();
    for (table, _) in in_key_order(dropped, true) {
        let mut diff = Difference::new(table.clone(), Status::Drop);
        diff.push_all(Step::DropTables, drop_table(d, &table).map(|sql| vec![sql]), "Its drop");
        out.push(diff);
    }

    // PostgreSQL won't retype or drop a column a view reads: such views
    // are dropped first and made again last.
    let reshaped: HashSet<String> = match d {
        Dialect::Postgres => out.iter().filter(|diff| diff.reshapes).map(|diff| diff.object.name.clone()).collect(),
        _ => HashSet::new(),
    };
    let views = |side: &Side| -> Vec<(TableInfo, TableStructure)> {
        let mut views: Vec<_> = side.tables.iter().filter(|(t, _)| t.kind == TableKind::View).cloned().collect();
        views.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        views
    };
    for (view, structure) in views(source) {
        match in_target.get(&key(&view)) {
            None => out.push(cx.create_view(&view, &structure)),
            Some((theirs, their_structure)) => {
                let read = their_structure.ddl.as_deref().and_then(|ddl| reads(ddl, &reshaped));
                out.extend(cx.change_view(&structure, theirs, their_structure, read))
            }
        }
    }
    for (view, structure) in views(target).into_iter().filter(|(v, _)| !in_source.contains(&key(v))) {
        let mut diff = Difference::new(view.clone(), Status::Drop);
        diff.push_all(Step::DropViews, drop_table(d, &view).map(|sql| vec![sql]), "Its drop");
        if let Some(table) = structure.ddl.as_deref().and_then(|ddl| reads(ddl, &reshaped)) {
            diff.notes.push(format!("It reads {table}, whose columns change: PostgreSQL refuses while it stands."));
        }
        out.push(diff);
    }
    out
}

/// The statements of `differences`, in the order they run, each object's
/// under a comment naming it.
pub fn compare_script(differences: &[&Difference]) -> String {
    let mut all: Vec<(Step, usize, &str)> = differences
        .iter()
        .enumerate()
        .flat_map(|(ix, diff)| diff.statements.iter().map(move |(step, sql)| (*step, ix, sql.as_str())))
        .collect();
    all.sort_by_key(|(step, ..)| *step);
    let mut out = String::new();
    let mut last = None;
    for (step, ix, sql) in all {
        if last != Some((step, ix)) {
            let diff = differences[ix];
            if last.is_some() {
                out.push('\n');
            }
            out.push_str(&format!("-- {} {}\n", diff.status.label(), diff.object.display_name()));
            last = Some((step, ix));
        }
        out.push_str(sql);
        out.push_str(";\n");
    }
    out
}

struct Compare<'a> {
    d: Dialect,
    from_db: &'a str,
    to_db: &'a str,
    /// The target's schema, when tables match by name.
    to_schema: Option<Option<String>>,
    from_schema: Option<String>,
}

impl Compare<'_> {
    /// `table` (the source's) as the target names it.
    fn target_of(&self, table: &TableInfo) -> TableInfo {
        match &self.to_schema {
            Some(schema) => TableInfo { schema: schema.clone(), ..table.clone() },
            None => table.clone(),
        }
    }

    /// The source's DDL, naming the target's database where MySQL names its
    /// own (`shop_dev`.`orders` in a view).
    fn retarget(&self, ddl: &str) -> String {
        let ddl = ddl.trim().trim_end_matches(';').trim_end();
        if self.d != Dialect::Mysql || self.from_db.is_empty() || self.to_db.is_empty() || self.from_db == self.to_db {
            return ddl.to_string();
        }
        let (from, to) = (self.d.quote_ident(self.from_db), self.d.quote_ident(self.to_db));
        ddl.replace(&format!("{from}."), &format!("{to}."))
    }

    /// The note when the source's DDL names a schema the target doesn't have.
    fn schema_note(&self, diff: &mut Difference) {
        if let Some(Some(to)) = &self.to_schema
            && let Some(from) = &self.from_schema
            && from != to
        {
            diff.notes.push(format!("Its definition names the schema {from}, not {to}: check the statements."));
        }
    }

    fn create(&self, table: &TableInfo, s: &TableStructure) -> Difference {
        let object = self.target_of(table);
        let mut diff = Difference::new(object.clone(), Status::Create);
        diff.details.push(plural(s.columns.len(), "column"));
        for sequence in sequences(self.d, s.columns.iter().map(|c| c.default.as_deref())) {
            diff.push(Step::CreateTables, format!("CREATE SEQUENCE IF NOT EXISTS {sequence}"));
        }
        match &s.ddl {
            Some(ddl) => {
                diff.push(Step::CreateTables, self.retarget(ddl));
                self.schema_note(&mut diff);
                if let Some(space) = &s.options.tablespace {
                    diff.notes.push(format!("It's kept in the tablespace {space}, which the target needs too."));
                }
            }
            None => {
                let columns: Vec<ColumnDef> = s.columns.iter().map(ColumnDef::from).collect();
                diff.push_all(Step::CreateTables, create_table(self.d, &object, &columns).map(|sql| vec![sql]), "It");
                for index in s.indexes.iter().filter(|i| !i.primary) {
                    let written = create_index(self.d, &object, &index.name, &index.columns, index.unique);
                    diff.push_all(Step::CreateTables, written.map(|sql| vec![sql]), &format!("Index {}", index.name));
                }
                for check in &s.checks {
                    let written = add_check(self.d, &object, &check.name, &check.expression, None);
                    diff.push_all(Step::AlterTables, written, &format!("Check {}", check.expression));
                }
                for fk in &s.foreign_keys {
                    let fk = self.target_key(fk);
                    diff.push_all(Step::AddKeys, add_foreign_key(self.d, &object, &fk, None), &key_label(&fk));
                }
            }
        }
        for trigger in &s.triggers {
            diff.notes.push(format!("Trigger {} isn't made: open it from the source's Structure view.", trigger.name));
        }
        diff
    }

    /// `fk` (the source's) referencing the target's table.
    /// The source's key as the target writes it: what the engine can't
    /// say left out.
    fn target_key(&self, fk: &ForeignKey) -> ForeignKey {
        let f = foreign_key_features(self.d);
        ForeignKey {
            ref_table: self.target_of(&fk.ref_table),
            match_type: fk.match_type.clone().filter(|_| f.match_type),
            deferrable: fk.deferrable && f.deferrable,
            initially_deferred: fk.initially_deferred && f.deferrable,
            not_valid: fk.not_valid && f.not_valid,
            comment: fk.comment.clone().filter(|_| f.comment),
            ..fk.clone()
        }
    }

    fn change(&self, s: &TableStructure, table: &TableInfo, t: &TableStructure) -> Option<Difference> {
        let d = self.d;
        let mut diff = Difference::new(table.clone(), Status::Change);

        // Columns, by name.
        let theirs: HashMap<&str, &ColumnInfo> = t.columns.iter().map(|c| (c.name.as_str(), c)).collect();
        let mine: HashSet<&str> = s.columns.iter().map(|c| c.name.as_str()).collect();
        let mut changes = Vec::new();
        for column in &s.columns {
            match theirs.get(column.name.as_str()) {
                None => {
                    diff.details.push(format!("column {} added ({})", column.name, column.data_type));
                    changes.push(Change::Add(column.into()));
                }
                Some(their) => {
                    let (from, to) = (ColumnDef::from(*their), ColumnDef::from(column));
                    let lines = column_changes(&from, &to);
                    if !lines.is_empty() {
                        diff.details.extend(lines.into_iter().map(|l| format!("column {}: {l}", column.name)));
                        changes.push(Change::Alter { from, to });
                    }
                }
            }
        }
        for column in t.columns.iter().filter(|c| !mine.contains(c.name.as_str())) {
            diff.details.push(format!("column {} dropped", column.name));
            changes.push(Change::Drop(column.name.clone()));
        }
        let key_of = |columns: &[ColumnInfo]| -> Vec<String> {
            columns.iter().filter(|c| c.primary_key).map(|c| c.name.clone()).collect()
        };
        let (their_key, my_key) = (key_of(&t.columns), key_of(&s.columns));
        if their_key != my_key {
            diff.notes.push(format!(
                "The primary key is ({}) here and ({}) in the source; change it by hand.",
                their_key.join(", "),
                my_key.join(", ")
            ));
        }

        // Indexes, by name; keys and checks, by what they say.
        let indexes = |s: &TableStructure| -> HashMap<String, IndexInfo> {
            s.indexes.iter().filter(|i| !i.primary).map(|i| (i.name.clone(), i.clone())).collect()
        };
        let (their_indexes, my_indexes) = (indexes(t), indexes(s));
        let mut index_names: Vec<&String> = my_indexes.keys().chain(their_indexes.keys()).collect();
        index_names.sort();
        index_names.dedup();
        let mut drop_indexes = Vec::new();
        let mut make_indexes = Vec::new();
        for name in index_names {
            match (my_indexes.get(name), their_indexes.get(name)) {
                (Some(mine), None) => {
                    diff.details.push(format!("index {name} added"));
                    make_indexes.push(mine);
                }
                (None, Some(_)) => {
                    diff.details.push(format!("index {name} dropped"));
                    drop_indexes.push(name.clone());
                }
                (Some(mine), Some(their)) if mine.columns != their.columns || mine.unique != their.unique => {
                    let (from, to) = (their.columns.join(", "), mine.columns.join(", "));
                    diff.details.push(format!("index {name}: ({from}) → ({to})"));
                    drop_indexes.push(name.clone());
                    make_indexes.push(mine);
                }
                _ => {}
            }
        }
        let their_keys: Vec<&ForeignKey> = t.foreign_keys.iter().collect();
        let my_keys: Vec<ForeignKey> = s.foreign_keys.iter().map(|fk| self.target_key(fk)).collect();
        let same_key = |a: &ForeignKey, b: &ForeignKey| {
            let action = |a: &Option<String>| a.clone().filter(|a| a != "NO ACTION").unwrap_or_default();
            a.columns == b.columns
                && a.ref_table.name == b.ref_table.name
                && (self.to_schema.is_some() || a.ref_table.schema == b.ref_table.schema)
                && a.ref_columns == b.ref_columns
                && action(&a.on_delete) == action(&b.on_delete)
                && action(&a.on_update) == action(&b.on_update)
        };
        let add_keys: Vec<&ForeignKey> =
            my_keys.iter().filter(|k| !their_keys.iter().any(|t| same_key(k, t))).collect();
        let drop_keys: Vec<&ForeignKey> =
            their_keys.iter().copied().filter(|t| !my_keys.iter().any(|k| same_key(k, t))).collect();
        diff.details.extend(add_keys.iter().map(|k| format!("{} added", key_label(k))));
        diff.details.extend(drop_keys.iter().map(|k| format!("{} dropped", key_label(k))));
        // A key on both sides that matches differently, waits for the commit
        // or has another comment: changed in place where it can be. Its name,
        // and whether the rows already there were checked, are left as they are.
        let mut alter_keys = Vec::new();
        for mine in &my_keys {
            let Some(their) = their_keys.iter().find(|t| same_key(mine, t)) else {
                continue;
            };
            let to = ForeignKey { name: their.name.clone(), not_valid: their.not_valid, ..mine.clone() };
            let statements = alter_foreign_key(d, table, their, &to, None);
            if statements.as_ref().is_ok_and(|s| s.is_empty()) {
                continue;
            }
            let mut what = Vec::new();
            if their.match_type != to.match_type {
                what.push(format!("MATCH {}", to.match_type.as_deref().unwrap_or("SIMPLE")));
            }
            if (their.deferrable, their.initially_deferred) != (to.deferrable, to.initially_deferred) {
                what.push(
                    match (to.deferrable, to.initially_deferred) {
                        (true, true) => "INITIALLY DEFERRED",
                        (true, false) => "DEFERRABLE",
                        _ => "NOT DEFERRABLE",
                    }
                    .into(),
                );
            }
            if their.comment != to.comment {
                what.push("comment".into());
            }
            diff.details.push(format!("{}: {}", key_label(mine), what.join(", ")));
            alter_keys.push((key_label(mine), statements));
        }
        let same_check = |a: &CheckInfo, b: &CheckInfo| a.expression == b.expression;
        let add_checks: Vec<&CheckInfo> =
            s.checks.iter().filter(|c| !t.checks.iter().any(|t| same_check(c, t))).collect();
        let drop_checks: Vec<&CheckInfo> =
            t.checks.iter().filter(|t| !s.checks.iter().any(|c| same_check(c, t))).collect();
        diff.details.extend(add_checks.iter().map(|c| format!("check {} added", c.expression)));
        diff.details.extend(drop_checks.iter().map(|c| format!("check {} dropped", c.expression)));

        let triggers = |s: &TableStructure| -> HashMap<String, Option<String>> {
            s.triggers.iter().map(|t| (t.name.clone(), t.definition.clone())).collect()
        };
        let (their_triggers, my_triggers) = (triggers(t), triggers(s));
        for (name, definition) in &my_triggers {
            match their_triggers.get(name) {
                None => diff.notes.push(format!("Trigger {name} is only in the source; it isn't made here.")),
                Some(theirs) if theirs != definition => {
                    diff.notes.push(format!("Trigger {name} differs; it isn't changed here."))
                }
                _ => {}
            }
        }
        for name in their_triggers.keys().filter(|name| !my_triggers.contains_key(*name)) {
            diff.notes.push(format!("Trigger {name} is only here; it isn't dropped."));
        }
        diff.notes.sort();
        if diff.details.is_empty() && diff.notes.is_empty() {
            return None;
        }

        let index_sql = |index: &IndexInfo| -> Result<String, SchemaError> {
            if let Some(sql) = s.ddl.as_deref().and_then(|ddl| index_statement(ddl, &index.name)) {
                return Ok(self.retarget(&sql));
            }
            if index.columns.iter().any(|c| c.contains(['(', ' '])) {
                return Err(SchemaError("an expression index: copy it from the source".into()));
            }
            create_index(d, table, &index.name, &index.columns, index.unique)
        };
        diff.reshapes = changes.iter().any(|change| match change {
            Change::Drop(_) => true,
            Change::Alter { from, to } => from.data_type != to.data_type,
            _ => false,
        });
        let rebuilt = d == Dialect::Sqlite && (!changes.is_empty() || !add_keys.is_empty() || !drop_keys.is_empty()
            || !add_checks.is_empty() || !drop_checks.is_empty());
        if rebuilt {
            // SQLite makes the table again from the source's CREATE TABLE,
            // its indexes with it.
            let rebuild = || -> Result<Vec<String>, SchemaError> {
                let ddl = s.ddl.as_deref().ok_or_else(|| SchemaError("the source shows no CREATE TABLE".into()))?;
                let (create, indexes) = split_ddl(ddl)?;
                let columns: Vec<String> =
                    t.columns.iter().filter(|c| mine.contains(c.name.as_str())).map(|c| c.name.clone()).collect();
                let triggers: Vec<String> = t.triggers.iter().filter_map(|t| t.definition.clone()).collect();
                sqlite_rebuild(table, &create, &indexes, &Rebuild { ddl: "", columns: &columns, triggers: &triggers })
            };
            diff.push_all(Step::AlterTables, rebuild(), "The rebuild");
            return Some(diff);
        }
        for fk in &drop_keys {
            diff.push_all(Step::DropKeys, drop_foreign_key(d, table, fk, None), &key_label(fk));
        }
        for check in &drop_checks {
            diff.push_all(Step::DropKeys, drop_check(d, table, check, None), &format!("Check {}", check.expression));
        }
        for name in &drop_indexes {
            diff.push_all(Step::DropKeys, drop_index(d, table, name).map(|sql| vec![sql]), &format!("Index {name}"));
        }
        let added = changes.iter().filter_map(|c| match c {
            Change::Add(column) => Some(column.default.as_deref()),
            _ => None,
        });
        for sequence in sequences(d, added) {
            diff.push(Step::AlterTables, format!("CREATE SEQUENCE IF NOT EXISTS {sequence}"));
        }
        if !changes.is_empty() {
            diff.push_all(Step::AlterTables, alter_table(d, table, &changes), "The column changes");
        }
        for index in make_indexes {
            diff.push_all(Step::AlterTables, index_sql(index).map(|sql| vec![sql]), &format!("Index {}", index.name));
        }
        for check in &add_checks {
            let written = add_check(d, table, &check.name, &check.expression, None);
            diff.push_all(Step::AlterTables, written, &format!("Check {}", check.expression));
        }
        for fk in &add_keys {
            diff.push_all(Step::AddKeys, add_foreign_key(d, table, fk, None), &key_label(fk));
        }
        for (label, statements) in alter_keys {
            diff.push_all(Step::AddKeys, statements, &label);
        }
        Some(diff)
    }

    fn create_view(&self, view: &TableInfo, s: &TableStructure) -> Difference {
        let mut diff = Difference::new(self.target_of(view), Status::Create);
        match &s.ddl {
            Some(ddl) => {
                diff.push(Step::Views, self.retarget(ddl));
                self.schema_note(&mut diff);
            }
            None => diff.notes.push("The source shows no definition to make it from.".into()),
        }
        diff
    }

    /// The view as the source defines it, when that differs, or when it
    /// `reads` a table whose columns change (then dropped first and made
    /// again last).
    fn change_view(
        &self,
        s: &TableStructure,
        view: &TableInfo,
        t: &TableStructure,
        reads: Option<String>,
    ) -> Option<Difference> {
        let mine = self.retarget(s.ddl.as_deref()?);
        let same = same_view(self.d, &mine, t.ddl.as_deref().unwrap_or_default());
        if same && reads.is_none() {
            return None;
        }
        let mut diff = Difference::new(view.clone(), Status::Change);
        if !same {
            diff.details.push("its definition differs".into());
        }
        match reads {
            Some(table) => {
                diff.details.push(format!("made again: it reads {table}, whose columns change"));
                diff.push_all(Step::DropViews, drop_table(self.d, view).map(|sql| vec![sql]), "Its drop");
                diff.push(Step::Views, &mine);
            }
            None => diff.push(Step::Views, edit_view(self.d, view, &mine)),
        }
        Some(diff)
    }
}

/// Tables in the order their keys need: each after those it references
/// (or, `reverse`, before them, for dropping). A cycle keeps its order.
fn in_key_order(mut tables: Vec<(TableInfo, TableStructure)>, reverse: bool) -> Vec<(TableInfo, TableStructure)> {
    tables.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let names: HashSet<String> = tables.iter().map(|(t, _)| t.name.clone()).collect();
    let mut placed: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    while !tables.is_empty() {
        let ready = tables.iter().position(|(t, s)| {
            s.foreign_keys.iter().all(|fk| {
                let to = &fk.ref_table.name;
                to == &t.name || !names.contains(to) || placed.contains(to)
            })
        });
        let (table, structure) = tables.remove(ready.unwrap_or(0));
        placed.insert(table.name.clone());
        out.push((table, structure));
    }
    if reverse {
        out.reverse();
    }
    out
}

/// What changed between two definitions of a column, a line each.
fn column_changes(from: &ColumnDef, to: &ColumnDef) -> Vec<String> {
    let mut out = Vec::new();
    if from.data_type != to.data_type {
        out.push(format!("{} → {}", from.data_type, to.data_type));
    }
    if from.nullable != to.nullable {
        out.push(if to.nullable { "NOT NULL → NULL" } else { "NULL → NOT NULL" }.into());
    }
    if from.default != to.default {
        let show = |d: &Option<String>| d.clone().unwrap_or_else(|| "none".into());
        out.push(format!("default {} → {}", show(&from.default), show(&to.default)));
    }
    let comment = |c: &ColumnDef| c.comment.clone().filter(|c| !c.trim().is_empty());
    if comment(from) != comment(to) {
        out.push("comment changed".into());
    }
    let extra = |c: &ColumnDef| c.extra.clone().filter(|x| !x.trim().is_empty());
    if extra(from) != extra(to) {
        let show = |x: Option<String>| x.unwrap_or_else(|| "none".into());
        out.push(format!("{} → {}", show(extra(from)), show(extra(to))));
    }
    out
}

/// PostgreSQL's sequences that columns' `defaults` draw from
/// (`nextval('orders_id_seq'::regclass)`), which a table made elsewhere
/// needs first.
fn sequences<'a>(d: Dialect, defaults: impl Iterator<Item = Option<&'a str>>) -> Vec<String> {
    if d != Dialect::Postgres {
        return vec![];
    }
    defaults
        .filter_map(|default| {
            let default = default?;
            let rest = &default[default.find("nextval('")? + "nextval('".len()..];
            Some(rest[..rest.find('\'')?].to_string())
        })
        .collect()
}

/// The statement in `ddl` that makes the index `name`, when the DDL has
/// one (PostgreSQL's and SQLite's do).
fn index_statement(ddl: &str, name: &str) -> Option<String> {
    let (_, statements) = split_ddl(ddl).ok()?;
    statements.into_iter().find(|sql| {
        let ts = tokens(sql);
        let Some(at) = ts.iter().position(|t| t.word(sql, "INDEX")) else {
            return false;
        };
        let mut words = ts[at + 1..].iter().skip_while(|t| {
            t.word(sql, "CONCURRENTLY") || t.word(sql, "IF") || t.word(sql, "NOT") || t.word(sql, "EXISTS")
        });
        ts.first().is_some_and(|t| t.word(sql, "CREATE")) && words.next().is_some_and(|t| t.name(sql) == name)
    })
}

/// The first of `tables` that `ddl` names.
fn reads(ddl: &str, tables: &HashSet<String>) -> Option<String> {
    if tables.is_empty() {
        return None;
    }
    tokens(ddl).iter().map(|t| t.name(ddl)).find(|name| tables.contains(name))
}

/// Whether two views' definitions say the same, spacing and (MySQL) the
/// definer aside.
fn same_view(d: Dialect, a: &str, b: &str) -> bool {
    let plain = |ddl: &str| -> String {
        let mut words: Vec<&str> = ddl.trim().trim_end_matches(';').split_whitespace().collect();
        if d == Dialect::Mysql {
            words.retain(|w| !w.to_ascii_uppercase().starts_with("DEFINER="));
        }
        words.join(" ")
    };
    plain(a) == plain(b)
}

fn key_label(fk: &ForeignKey) -> String {
    format!("foreign key ({}) → {} ({})", fk.columns.join(", "), fk.ref_table.name, fk.ref_columns.join(", "))
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str, nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: data_type.into(),
            nullable,
            default: None,
            primary_key: name == "id",
            comment: None,
            ..Default::default()
        }
    }

    type Tables = [(TableInfo, TableStructure)];

    /// What makes `target` (database, tables) match `source`.
    fn diff(d: Dialect, source: (&str, &Tables), target: (&str, &Tables)) -> Vec<Difference> {
        compare(d, &Side { database: source.0, tables: source.1 }, &Side { database: target.0, tables: target.1 })
    }

    fn index(name: &str, column: &str) -> IndexInfo {
        IndexInfo { name: name.into(), columns: vec![column.into()], ..Default::default() }
    }

    fn table(name: &str, columns: Vec<ColumnInfo>, ddl: Option<&str>) -> (TableInfo, TableStructure) {
        let info = TableInfo { schema: Some("public".into()), ..TableInfo::new(name) };
        (info, TableStructure { columns, ddl: ddl.map(str::to_string), ..Default::default() })
    }

    #[test]
    fn a_key_that_waits_or_says_otherwise_changes_in_place() {
        let key = |name: &str| ForeignKey {
            name: name.into(),
            columns: vec!["customer".into()],
            ref_table: TableInfo { schema: Some("public".into()), ..TableInfo::new("customers") },
            ref_columns: vec!["id".into()],
            ..Default::default()
        };
        let columns = || vec![column("id", "integer", false), column("customer", "integer", true)];
        let (orders, mut s) = table("orders", columns(), None);
        s.foreign_keys.push(ForeignKey { deferrable: true, not_valid: true, comment: Some("Who".into()), ..key("a") });
        let (_, mut t) = table("orders", columns(), None);
        t.foreign_keys.push(key("b"));
        let source = vec![(orders.clone(), s.clone())];
        let target = vec![(orders.clone(), t.clone())];
        let diffs = diff(Dialect::Postgres, ("a", &source), ("b", &target));
        assert_eq!(diffs[0].details, ["foreign key (customer) → customers (id): DEFERRABLE, comment"]);
        let sql: Vec<&str> = diffs[0].statements.iter().map(|(_, sql)| sql.as_str()).collect();
        // Its name, and the rows' check, stay the target's.
        assert_eq!(
            sql,
            [
                "ALTER TABLE \"public\".\"orders\" ALTER CONSTRAINT \"b\" DEFERRABLE INITIALLY IMMEDIATE",
                "COMMENT ON CONSTRAINT \"b\" ON \"public\".\"orders\" IS 'Who'",
            ]
        );
        // Matching otherwise: dropped and added.
        s.foreign_keys[0].match_type = Some("FULL".into());
        let diffs = diff(Dialect::Postgres, ("a", &[(orders.clone(), s.clone())]), ("b", &target));
        assert!(diffs[0].statements[0].1.contains("DROP CONSTRAINT \"b\", ADD CONSTRAINT \"b\""), "{:?}", diffs[0].statements);
        // MySQL can't say it: the keys are the same.
        assert!(diff(Dialect::Mysql, ("a", &[(orders.clone(), s)]), ("b", &target)).is_empty());
    }

    #[test]
    fn a_new_table_says_where_it_was_kept() {
        let ddl = "CREATE TABLE \"public\".\"logs\" (\n  \"id\" integer NOT NULL\n)\nTABLESPACE \"fast\";";
        let mut logs = table("logs", vec![column("id", "integer", false)], Some(ddl));
        let diffs = diff(Dialect::Postgres, ("a", std::slice::from_ref(&logs)), ("b", &[]));
        assert!(diffs[0].notes.is_empty(), "{:?}", diffs[0].notes);
        logs.1.options.tablespace = Some("fast".into());
        let diffs = diff(Dialect::Postgres, ("a", &[logs]), ("b", &[]));
        assert_eq!(diffs[0].notes, ["It's kept in the tablespace fast, which the target needs too."]);
    }

    #[test]
    fn postgres_statements_run_in_order() {
        let (orders, mut s) = table(
            "orders",
            vec![column("id", "integer", false), column("total", "numeric(12,2)", false), column("note", "text", true)],
            None,
        );
        s.indexes.push(index("orders_total", "total"));
        s.foreign_keys.push(ForeignKey {
            name: "orders_customer_fkey".into(),
            columns: vec!["customer".into()],
            ref_table: TableInfo { schema: Some("public".into()), ..TableInfo::new("customers") },
            ref_columns: vec!["id".into()],
            on_update: None,
            on_delete: Some("CASCADE".into()),
            ..Default::default()
        });
        s.columns.push(column("customer", "integer", true));
        let ddl = "CREATE TABLE \"public\".\"customers\" (\n  \"id\" integer NOT NULL\n);";
        let mut customers = table("customers", vec![column("id", "integer", false)], Some(ddl));
        customers.1.columns[0].default = Some("nextval('customers_id_seq'::regclass)".into());
        let source = vec![(orders.clone(), s), customers];
        let old_total = column("total", "numeric(10,2)", true);
        let columns = vec![column("id", "integer", false), old_total, column("legacy", "int", true)];
        let (_, mut t) = table("orders", columns, None);
        t.checks.push(CheckInfo { name: "orders_total_check".into(), expression: "total > 0".into(), column: None });
        let target = vec![(orders, t), table("old", vec![column("id", "integer", false)], None)];

        let diffs = diff(Dialect::Postgres, ("a", &source), ("b", &target));
        let summary: Vec<(&str, Status)> = diffs.iter().map(|d| (d.object.name.as_str(), d.status)).collect();
        assert_eq!(summary, [("customers", Status::Create), ("orders", Status::Change), ("old", Status::Drop)]);
        assert_eq!(
            diffs[1].details,
            [
                "column total: numeric(10,2) → numeric(12,2)",
                "column total: NULL → NOT NULL",
                "column note added (text)",
                "column customer added (integer)",
                "column legacy dropped",
                "index orders_total added",
                "foreign key (customer) → customers (id) added",
                "check total > 0 dropped",
            ]
        );
        let all: Vec<&Difference> = diffs.iter().collect();
        let script = compare_script(&all);
        let at = |needle: &str| script.find(needle).unwrap_or_else(|| panic!("{needle} in\n{script}"));
        assert!(at("DROP CONSTRAINT \"orders_total_check\"") < at("CREATE SEQUENCE IF NOT EXISTS customers_id_seq"));
        assert!(at("CREATE SEQUENCE") < at("CREATE TABLE \"public\".\"customers\""));
        let add_column = at("ALTER TABLE \"public\".\"orders\" ADD COLUMN \"customer\"");
        assert!(at("CREATE TABLE \"public\".\"customers\"") < add_column);
        assert!(at("CREATE INDEX") < at("ADD CONSTRAINT \"orders_customer_fkey\""));
        assert!(at("ADD CONSTRAINT \"orders_customer_fkey\"") < at("DROP TABLE \"public\".\"old\""));
        assert!(script.starts_with("-- Change orders\n"), "{script}");
    }

    #[test]
    fn sqlite_makes_a_changed_table_again() {
        let create = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INT NOT NULL DEFAULT 0, m TEXT)";
        let mine = format!("{create};\nCREATE INDEX t_n ON t (n);");
        let theirs = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INT);";
        let source = [(TableInfo::new("t"), TableStructure {
            columns: vec![column("id", "INTEGER", false), column("n", "INT", false), column("m", "TEXT", true)],
            indexes: vec![index("t_n", "n")],
            ddl: Some(mine),
            ..Default::default()
        })];
        let target = [(TableInfo::new("t"), TableStructure {
            columns: vec![column("id", "INTEGER", false), column("n", "INT", true)],
            ddl: Some(theirs.into()),
            ..Default::default()
        })];
        let diffs = diff(Dialect::Sqlite, ("", &source), ("", &target));
        let statements: Vec<&str> = diffs[0].statements().collect();
        assert_eq!(statements[0], create.replace("TABLE t", "TABLE \"t__rebuilt\""));
        assert_eq!(statements[1], "INSERT INTO \"t__rebuilt\" (\"id\", \"n\") SELECT \"id\", \"n\" FROM \"t\"");
        assert_eq!(statements.last().unwrap(), &"CREATE INDEX t_n ON t (n)");
        // The same structure on both sides: nothing to do.
        assert!(diff(Dialect::Sqlite, ("", &source), ("", &source)).is_empty());
    }

    /// Two databases made to differ, compared, the script run on the second,
    /// then compared again: nothing differs. On SQLite files always, and on
    /// the servers `TM_TEST_POSTGRES` and `TM_TEST_MYSQL` name.
    #[test]
    fn the_script_makes_the_target_match() {
        use std::sync::Arc;
        use tm_core::{ConnectionConfig, Database};

        let dir = std::env::temp_dir().join(format!("tm-compare-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            let path = dir.join(name);
            let _ = std::fs::remove_file(&path);
            ConnectionConfig::from_url(&format!("sqlite://{}", path.display())).unwrap()
        };
        let mut pairs: Vec<(ConnectionConfig, ConnectionConfig)> = vec![(file("source.sqlite"), file("target.sqlite"))];
        for var in ["TM_TEST_POSTGRES", "TM_TEST_MYSQL"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let server = ConnectionConfig::from_url(&url).unwrap();
            let db = tm_connect::connect(&server).unwrap();
            for name in ["tm_cmp_source", "tm_cmp_target"] {
                db.execute(&format!("DROP DATABASE IF EXISTS {name}")).unwrap();
                db.execute(&format!("CREATE DATABASE {name}")).unwrap();
            }
            pairs.push((server.with_database("tm_cmp_source"), server.with_database("tm_cmp_target")));
        }
        for (source, target) in pairs {
            let (from, to) = (tm_connect::connect(&source).unwrap(), tm_connect::connect(&target).unwrap());
            let d = from.dialect();
            let (int, money, text, auto) = match d {
                Dialect::Postgres => ("int", "numeric(12,2)", "text", "serial PRIMARY KEY"),
                Dialect::Mysql => ("INT", "DECIMAL(12,2)", "TEXT", "INT AUTO_INCREMENT PRIMARY KEY"),
                _ => ("INTEGER", "REAL", "TEXT", "INTEGER PRIMARY KEY"),
            };
            let old_money = money.replace("12", "10");
            from.execute(&format!(
                "CREATE TABLE customers (id {auto}, email varchar(200) NOT NULL); \
                 CREATE TABLE orders (id {auto}, customer {int}, total {money} NOT NULL, note {text}, \
                   CONSTRAINT orders_customer FOREIGN KEY (customer) REFERENCES customers (id) ON DELETE CASCADE, \
                   CONSTRAINT total_ok CHECK (total >= 0)); \
                 CREATE INDEX orders_total ON orders (total); \
                 CREATE VIEW big_orders AS SELECT id, total FROM orders WHERE total > 100; \
                 CREATE VIEW totals AS SELECT sum(total) AS sum FROM orders"
            ))
            .unwrap();
            to.execute(&format!(
                "CREATE TABLE orders (id {auto}, total {old_money}, legacy {int}); \
                 CREATE TABLE old_stuff (id {int} PRIMARY KEY); \
                 CREATE VIEW big_orders AS SELECT id, total FROM orders; \
                 CREATE VIEW totals AS SELECT sum(total) AS sum FROM orders; \
                 CREATE VIEW stale AS SELECT 1 AS one; \
                 INSERT INTO orders (total, legacy) VALUES (5, 1)"
            ))
            .unwrap();
            let read = |db: &Arc<dyn Database>| -> Vec<(TableInfo, TableStructure)> {
                db.tables().unwrap().into_iter().map(|t| (t.clone(), db.structure(&t).unwrap())).collect()
            };
            let (database, other) = (source.current_database().to_string(), target.current_database().to_string());
            let (ours, theirs) = (read(&from), read(&to));
            let diffs =
                compare(d, &Side { database: &database, tables: &ours }, &Side { database: &other, tables: &theirs });
            let summary: Vec<(&str, Status)> = diffs.iter().map(|d| (d.object.name.as_str(), d.status)).collect();
            let mut expected = vec![
                ("customers", Status::Create),
                ("orders", Status::Change),
                ("old_stuff", Status::Drop),
                ("big_orders", Status::Change),
                ("stale", Status::Drop),
            ];
            // `totals` reads the retyped column: made again.
            if d == Dialect::Postgres {
                expected.insert(4, ("totals", Status::Change));
            }
            assert_eq!(summary, expected, "{d:?}");
            let script = compare_script(&diffs.iter().collect::<Vec<_>>());
            to.execute(&script).unwrap_or_else(|err| panic!("{d:?}: {err}\n{script}"));
            let again = compare(
                d,
                &Side { database: &database, tables: &ours },
                &Side { database: &other, tables: &read(&to) },
            );
            assert!(again.is_empty(), "{d:?}: {again:#?}\n{script}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mysql_views_name_the_target_database() {
        let view = |ddl: &str| {
            let info = TableInfo { kind: TableKind::View, ..TableInfo::new("v") };
            (info, TableStructure { ddl: Some(ddl.into()), ..Default::default() })
        };
        let head = |definer: &str| format!("CREATE ALGORITHM=UNDEFINED DEFINER=`{definer}`@`%` SQL SECURITY DEFINER");
        let select = |db: &str| format!("VIEW `v` AS select `{db}`.`orders`.`id` AS `id` from `{db}`.`orders`");
        let dev = [view(&format!("{} {}", head("dev"), select("shop_dev")))];
        let prod = [view(&format!("{} {}", head("root"), select("shop")))];
        let same = diff(Dialect::Mysql, ("shop_dev", &dev), ("shop", &prod));
        assert!(same.is_empty(), "{same:?}");
        let changed = [view(&format!("{} VIEW `v` AS select 1 AS `one` from `shop_dev`.`orders`", head("dev")))];
        let diffs = diff(Dialect::Mysql, ("shop_dev", &changed), ("shop", &prod));
        let sql: Vec<&str> = diffs[0].statements().collect();
        let replaced = head("dev").replacen("CREATE", "CREATE OR REPLACE", 1);
        assert_eq!(sql, [format!("{replaced} VIEW `v` AS select 1 AS `one` from `shop`.`orders`")]);
    }

    /// Compare's statements, run on a MySQL server (`TM_TEST_MYSQL`), leave
    /// nothing to compare: defaults quoted, expressions in parentheses,
    /// AUTO_INCREMENT, ON UPDATE, generated columns and collations kept.
    #[test]
    fn a_mysql_target_ends_up_matching() {
        let Ok(url) = std::env::var("TM_TEST_MYSQL") else {
            return;
        };
        let config = tm_core::ConnectionConfig::from_url(&url).unwrap();
        let root = tm_connect::connect(&config).unwrap();
        // Not the_script_makes_the_target_match's databases: the tests run at once.
        for name in ["tm_cmp_my_source", "tm_cmp_my_target"] {
            root.execute(&format!("DROP DATABASE IF EXISTS {name}")).unwrap();
            root.execute(&format!("CREATE DATABASE {name} CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci")).unwrap();
        }
        let source = tm_connect::connect(&config.with_database("tm_cmp_my_source")).unwrap();
        let target = tm_connect::connect(&config.with_database("tm_cmp_my_target")).unwrap();
        source
            .execute(
                "CREATE TABLE users (
                   id int unsigned NOT NULL AUTO_INCREMENT PRIMARY KEY,
                   avatar varchar(255) DEFAULT 'male_avatar',
                   quoted varchar(50) DEFAULT 'it''s \\\\ here',
                   email varchar(100) COLLATE utf8mb4_bin NOT NULL DEFAULT '',
                   word varchar(10) DEFAULT 'NULL',
                   price decimal(8,2) DEFAULT '9.50',
                   flag tinyint(1) NOT NULL DEFAULT 1,
                   bits bit(3) DEFAULT b'101',
                   kind enum('a','b') NOT NULL DEFAULT 'a',
                   made timestamp NULL DEFAULT CURRENT_TIMESTAMP,
                   touched datetime(3) DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3),
                   day date DEFAULT '2024-01-01',
                   code int DEFAULT (abs(-7) + 1),
                   label varchar(20) DEFAULT (concat('a','b')),
                   total decimal(10,2) GENERATED ALWAYS AS (price * 2) VIRTUAL,
                   secret int DEFAULT 4 INVISIBLE
                 )",
            )
            .unwrap();
        source.execute("CREATE TABLE orders (id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY, note varchar(20) DEFAULT 'none')").unwrap();
        target
            .execute(
                "CREATE TABLE users (
                   id int unsigned NOT NULL PRIMARY KEY,
                   avatar varchar(100) DEFAULT 'female',
                   email varchar(100) NOT NULL,
                   price decimal(8,2),
                   kind enum('a','b') NOT NULL DEFAULT 'b',
                   made timestamp NULL,
                   legacy int
                 )",
            )
            .unwrap();
        target.execute("INSERT INTO users (id, email) VALUES (1, 'a@b.c')").unwrap();
        target.execute("CREATE TABLE old (id int)").unwrap();
        let read = |db: &dyn tm_core::Database| -> Vec<(TableInfo, TableStructure)> {
            db.tables().unwrap().into_iter().map(|t| (t.clone(), db.structure(&t).unwrap())).collect()
        };
        let differences = |source: &[(TableInfo, TableStructure)], target: &[(TableInfo, TableStructure)]| {
            compare(
                Dialect::Mysql,
                &Side { database: "tm_cmp_my_source", tables: source },
                &Side { database: "tm_cmp_my_target", tables: target },
            )
        };
        let diffs = differences(&read(&*source), &read(&*target));
        let users = diffs.iter().find(|d| d.object.name == "users").unwrap();
        assert!(users.details.contains(&"column avatar: default 'female' → 'male_avatar'".to_string()), "{:#?}", users.details);
        assert!(users.details.contains(&"column id: none → AUTO_INCREMENT".to_string()), "{:#?}", users.details);
        let mut statements: Vec<&(Step, String)> = diffs.iter().flat_map(|d| d.statements.iter()).collect();
        statements.sort_by_key(|(step, _)| *step);
        for (_, sql) in statements {
            target.execute(sql).unwrap_or_else(|e| panic!("{e:#}\n{sql}"));
        }
        let left: Vec<_> = differences(&read(&*source), &read(&*target))
            .into_iter()
            .map(|d| (d.object.name, d.details, d.notes))
            .collect();
        assert!(left.is_empty(), "{left:#?}");
        for name in ["tm_cmp_my_source", "tm_cmp_my_target"] {
            root.execute(&format!("DROP DATABASE {name}")).unwrap();
        }
    }
}
