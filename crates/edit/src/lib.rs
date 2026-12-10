//! Pending changes to a page of table data, and the statements that commit
//! them: SQL for SQL engines, `ALTER TABLE … UPDATE` mutations for
//! ClickHouse, `updateOne`-style calls for MongoDB and commands for Redis.
//!
//! Like TablePlus, nothing is written while you edit: cells, new rows and
//! deletions collect in a [`ChangeSet`] until it is committed (⌘S) or
//! discarded. Rows are addressed by their index in the grid; the rows the
//! page loaded come first and inserted rows follow them.

use std::collections::{BTreeMap, BTreeSet};

mod nosql;

use tm_core::{Dialect, TableInfo, Value};

/// What a pending cell holds.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Value(Value),
    /// The column's default, written as `DEFAULT`.
    Default,
}

impl Cell {
    pub fn display(&self) -> String {
        match self {
            Cell::Value(value) => value.to_string(),
            Cell::Default => "DEFAULT".into(),
        }
    }
}

/// One pending change: a loaded row's edits, a loaded row's deletion, or
/// an added row, by its place among the added ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pending {
    Update(usize),
    Delete(usize),
    Insert(usize),
}

#[derive(Clone, Debug, Default)]
pub struct ChangeSet {
    /// How many rows the page loaded; grid rows at or past this are inserts.
    loaded_rows: usize,
    columns: usize,
    updates: BTreeMap<usize, BTreeMap<usize, Cell>>,
    deletes: BTreeSet<usize>,
    inserts: Vec<Vec<Cell>>,
    /// Held as they are while a commit runs them (see [`Self::freeze`]).
    frozen: bool,
}

/// The table the changes apply to and the rows they were made against.
pub struct Target<'a> {
    pub dialect: Dialect,
    pub table: &'a TableInfo,
    /// Column names of the loaded page, in grid order.
    pub columns: &'a [String],
    /// Primary-key column names; empty when the table has none.
    pub primary_key: &'a [String],
    /// The rows as loaded, before any change.
    pub rows: &'a [Vec<Value>],
    /// Column types, when known (aligned with `columns`, or empty). MongoDB
    /// uses them to keep dates and ObjectIds typed when text is edited.
    pub types: &'a [String],
}

#[derive(Debug, PartialEq, Eq)]
pub enum EditError {
    /// A primary-key column isn't part of the loaded columns.
    MissingKeyColumn(String),
    /// A change this engine can't make from the grid, with the reason.
    Unsupported(String),
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditError::MissingKeyColumn(name) => {
                write!(f, "primary key column `{name}` is not in the loaded rows")
            }
            EditError::Unsupported(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for EditError {}

impl ChangeSet {
    pub fn new(loaded_rows: usize, columns: usize) -> Self {
        Self {
            loaded_rows,
            columns,
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.deletes.is_empty() && self.inserts.is_empty()
    }

    /// Rows touched: edited, deleted or inserted.
    pub fn len(&self) -> usize {
        self.updates.len() + self.deletes.len() + self.inserts.len()
    }

    /// Total rows the grid shows, inserted rows included.
    pub fn row_count(&self) -> usize {
        self.loaded_rows + self.inserts.len()
    }

    /// Whether `row` is a row added since loading (not yet in the database).
    pub fn is_inserted(&self, row: usize) -> bool {
        row >= self.loaded_rows && row < self.row_count()
    }

    pub fn is_deleted(&self, row: usize) -> bool {
        self.deletes.contains(&row)
    }

    /// The pending value of a cell, if it has one.
    pub fn cell(&self, row: usize, col: usize) -> Option<&Cell> {
        if self.is_inserted(row) {
            self.inserts.get(row - self.loaded_rows)?.get(col)
        } else {
            self.updates.get(&row)?.get(&col)
        }
    }

    /// Whether a loaded row has a changed cell.
    pub fn is_updated(&self, row: usize) -> bool {
        self.updates.get(&row).is_some_and(|cells| !cells.is_empty())
    }

    pub fn is_modified(&self, row: usize, col: usize) -> bool {
        !self.is_inserted(row) && self.cell(row, col).is_some()
    }

    /// Change a cell. Setting a loaded cell back to its original value drops
    /// the pending change.
    pub fn set(&mut self, row: usize, col: usize, cell: Cell, original: Option<&Value>) {
        if self.frozen {
            return;
        }
        // Past the grid's edge there is nothing to change: an update there
        // would point at a row the page never had.
        if row >= self.row_count() || col >= self.columns {
            return;
        }
        if self.is_inserted(row) {
            if let Some(cells) = self.inserts.get_mut(row - self.loaded_rows) {
                cells[col] = cell;
            }
            return;
        }
        if self.deletes.contains(&row) {
            return;
        }
        let unchanged = matches!((&cell, original), (Cell::Value(v), Some(o)) if v == o);
        let row_updates = self.updates.entry(row).or_default();
        if unchanged {
            row_updates.remove(&col);
        } else {
            row_updates.insert(col, cell);
        }
        if row_updates.is_empty() {
            self.updates.remove(&row);
        }
    }

    /// Add an empty row (every column `DEFAULT`); returns its grid index,
    /// or `None` while frozen.
    pub fn insert_row(&mut self) -> Option<usize> {
        self.insert_values(vec![Cell::Default; self.columns])
    }

    /// Add a row with the given values; returns its grid index, or `None`
    /// while frozen.
    pub fn insert_values(&mut self, values: Vec<Cell>) -> Option<usize> {
        debug_assert_eq!(values.len(), self.columns);
        if self.frozen {
            return None;
        }
        self.inserts.push(values);
        Some(self.row_count() - 1)
    }

    /// Delete a row. A loaded row is marked (its edits are dropped); an
    /// inserted row simply goes away, moving later inserted rows up by one.
    pub fn delete(&mut self, row: usize) {
        if self.frozen {
            return;
        }
        if self.is_inserted(row) {
            let ix = row - self.loaded_rows;
            if ix < self.inserts.len() {
                self.inserts.remove(ix);
            }
        } else {
            self.updates.remove(&row);
            self.deletes.insert(row);
        }
    }

    pub fn undelete(&mut self, row: usize) {
        if !self.frozen {
            self.deletes.remove(&row);
        }
    }

    pub fn clear(&mut self) {
        self.updates.clear();
        self.deletes.clear();
        self.inserts.clear();
    }

    /// Hold the changes as they are, or let them change again. A commit
    /// running them clears them once it's done, and an edit made meanwhile
    /// would go with them: while frozen, nothing is set, added, deleted or
    /// reverted. Clearing still works.
    pub fn freeze(&mut self, frozen: bool) {
        self.frozen = frozen;
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Every pending change, in the order [`Self::statements`] runs them.
    pub fn pending(&self) -> Vec<Pending> {
        let updates = self.updates.iter().filter(|(_, cells)| !cells.is_empty()).map(|(row, _)| Pending::Update(*row));
        let deletes = self.deletes.iter().map(|row| Pending::Delete(*row));
        let inserts = (0..self.inserts.len()).map(Pending::Insert);
        updates.chain(deletes).chain(inserts).collect()
    }

    /// The statements for one change alone.
    pub fn statements_for(&self, change: Pending, target: &Target) -> Result<Vec<String>, EditError> {
        let mut one = ChangeSet::new(self.loaded_rows, self.columns);
        match change {
            Pending::Update(row) => {
                if let Some(cells) = self.updates.get(&row) {
                    one.updates.insert(row, cells.clone());
                }
            }
            Pending::Delete(row) if self.deletes.contains(&row) => {
                one.deletes.insert(row);
            }
            Pending::Insert(ix) => one.inserts.extend(self.inserts.get(ix).cloned()),
            Pending::Delete(_) => {}
        }
        one.statements(target)
    }

    /// Leave a change out: a row's edits are undone, a deleted row comes
    /// back, an added row goes away (moving later added rows up by one).
    pub fn revert(&mut self, change: Pending) {
        if self.frozen {
            return;
        }
        match change {
            Pending::Update(row) => {
                self.updates.remove(&row);
            }
            Pending::Delete(row) => {
                self.deletes.remove(&row);
            }
            Pending::Insert(ix) if ix < self.inserts.len() => {
                self.inserts.remove(ix);
            }
            Pending::Insert(_) => {}
        }
    }

    /// The statements that apply every change, in order: updates, deletes,
    /// then inserts. Run them in one transaction.
    /// Edits to loaded rows, by grid row: `(row, [(column, cell)])`.
    pub(crate) fn updates(&self) -> impl Iterator<Item = (usize, &BTreeMap<usize, Cell>)> {
        self.updates.iter().map(|(row, cells)| (*row, cells))
    }

    pub(crate) fn deleted(&self) -> impl Iterator<Item = usize> + '_ {
        self.deletes.iter().copied()
    }

    pub(crate) fn inserted(&self) -> &[Vec<Cell>] {
        &self.inserts
    }

    pub fn statements(&self, target: &Target) -> Result<Vec<String>, EditError> {
        match target.dialect {
            Dialect::Mongo => return nosql::mongo(self, target),
            Dialect::Redis => return nosql::redis(self, target),
            _ => {}
        }
        let d = target.dialect;
        let table = d.qualified(target.table);
        let key = key_columns(target)?;
        let mut out = Vec::new();

        for (&row, cells) in &self.updates {
            let set = cells
                .iter()
                .map(|(&col, cell)| {
                    format!(
                        "{} = {}",
                        d.quote_ident(&target.columns[col]),
                        literal(d, cell)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            out.push(match d {
                // UPDATE and DELETE are mutations in ClickHouse.
                Dialect::ClickHouse => format!("ALTER TABLE {table} UPDATE {set} WHERE {}", where_row(target, &key, row)),
                _ => format!(
                    "UPDATE {table} SET {set} WHERE {}{}",
                    where_row(target, &key, row),
                    limit_one(target)
                ),
            });
        }

        for &row in &self.deletes {
            out.push(match d {
                Dialect::ClickHouse => format!("ALTER TABLE {table} DELETE WHERE {}", where_row(target, &key, row)),
                _ => format!(
                    "DELETE FROM {table} WHERE {}{}",
                    where_row(target, &key, row),
                    limit_one(target)
                ),
            });
        }

        for cells in &self.inserts {
            let given: Vec<(usize, &Cell)> = cells
                .iter()
                .enumerate()
                .filter(|(_, cell)| !matches!(cell, Cell::Default))
                .collect();
            if given.is_empty() {
                out.push(match d {
                    Dialect::Mysql => format!("INSERT INTO {table} () VALUES ()"),
                    _ => format!("INSERT INTO {table} DEFAULT VALUES"),
                });
                continue;
            }
            let names = given
                .iter()
                .map(|(col, _)| d.quote_ident(&target.columns[*col]))
                .collect::<Vec<_>>()
                .join(", ");
            let values = given
                .iter()
                .map(|(_, cell)| literal(d, cell))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(format!("INSERT INTO {table} ({names}) VALUES ({values})"));
        }
        Ok(out)
    }
}

/// Whether changes can be matched to rows by primary key. Without one, rows
/// are matched on every column, which can touch duplicate rows.
pub fn has_reliable_key(target: &Target) -> bool {
    !target.primary_key.is_empty()
}

fn key_columns(target: &Target) -> Result<Vec<usize>, EditError> {
    if target.primary_key.is_empty() {
        return Ok((0..target.columns.len()).collect());
    }
    target
        .primary_key
        .iter()
        .map(|name| {
            target
                .columns
                .iter()
                .position(|c| c == name)
                .ok_or_else(|| EditError::MissingKeyColumn(name.clone()))
        })
        .collect()
}

fn where_row(target: &Target, key: &[usize], row: usize) -> String {
    let d = target.dialect;
    key.iter()
        .map(|&col| {
            let name = d.quote_ident(&target.columns[col]);
            match &target.rows[row][col] {
                Value::Null => format!("{name} IS NULL"),
                value => format!("{name} = {}", d.literal(value)),
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Without a key, MySQL can at least limit the damage to one row.
fn limit_one(target: &Target) -> &'static str {
    if target.primary_key.is_empty() && target.dialect == Dialect::Mysql {
        " LIMIT 1"
    } else {
        ""
    }
}

fn literal(dialect: Dialect, cell: &Cell) -> String {
    match cell {
        Cell::Value(value) => dialect.literal(value),
        Cell::Default => "DEFAULT".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_changes_stay_as_they_are() {
        let mut changes = ChangeSet::new(2, 2);
        changes.set(0, 1, Cell::Value(Value::from("pear")), None);
        changes.delete(1);
        changes.freeze(true);
        changes.set(0, 1, Cell::Value(Value::from("kiwi")), None);
        changes.set(0, 0, Cell::Value(Value::Int(9)), None);
        changes.delete(0);
        changes.undelete(1);
        changes.revert(Pending::Update(0));
        assert_eq!(changes.insert_row(), None);
        assert_eq!(changes.cell(0, 1), Some(&Cell::Value(Value::from("pear"))));
        assert_eq!(changes.pending(), vec![Pending::Update(0), Pending::Delete(1)]);

        changes.freeze(false);
        assert_eq!(changes.insert_row(), Some(2));
        changes.clear();
        assert!(changes.is_empty());
    }

    #[test]
    fn edits_past_the_grid_change_nothing() {
        let mut empty = ChangeSet::new(0, 2);
        empty.set(0, 1, Cell::Value(Value::from("urgent")), None);
        assert!(empty.is_empty());

        let mut changes = ChangeSet::new(1, 2);
        changes.set(1, 0, Cell::Value(Value::from("x")), None);
        changes.set(0, 2, Cell::Value(Value::from("x")), None);
        assert!(changes.is_empty());
        changes.set(0, 1, Cell::Value(Value::from("x")), None);
        assert_eq!(changes.len(), 1);
    }

    fn fixture() -> (TableInfo, Vec<String>, Vec<Vec<Value>>) {
        (
            TableInfo::new("users"),
            vec!["id".into(), "name".into(), "email".into()],
            vec![
                vec![Value::Int(1), Value::from("Ada"), Value::Null],
                vec![Value::Int(2), Value::from("Grace"), Value::from("g@x.io")],
            ],
        )
    }

    #[test]
    fn updates_by_primary_key() {
        let (table, columns, rows) = fixture();
        let pk = vec!["id".to_string()];
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.set(0, 1, Cell::Value("Ada L.".into()), Some(&rows[0][1]));
        changes.set(0, 2, Cell::Value(Value::Null), Some(&rows[0][2])); // unchanged
        changes.set(1, 2, Cell::Value(Value::Null), Some(&rows[1][2]));
        let target = Target {
            dialect: Dialect::Postgres,
            table: &table,
            columns: &columns,
            primary_key: &pk,
            rows: &rows,
            types: &[],
        };
        assert_eq!(
            changes.statements(&target).unwrap(),
            vec![
                r#"UPDATE "users" SET "name" = 'Ada L.' WHERE "id" = 1"#,
                r#"UPDATE "users" SET "email" = NULL WHERE "id" = 2"#,
            ]
        );
        assert!(changes.is_modified(0, 1));
        assert!(!changes.is_modified(0, 2));
    }

    #[test]
    fn reverting_a_cell_drops_the_change() {
        let (_, columns, rows) = fixture();
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.set(0, 1, Cell::Value("x".into()), Some(&rows[0][1]));
        assert!(!changes.is_empty());
        changes.set(0, 1, Cell::Value("Ada".into()), Some(&rows[0][1]));
        assert!(changes.is_empty());
    }

    #[test]
    fn deletes_and_inserts() {
        let (table, columns, rows) = fixture();
        let pk = vec!["id".to_string()];
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.set(1, 1, Cell::Value("ignored".into()), Some(&rows[1][1]));
        changes.delete(1);
        let new_row = changes.insert_row().unwrap();
        assert_eq!(new_row, 2);
        changes.set(new_row, 1, Cell::Value("Linus".into()), None);
        changes.insert_row();
        let target = Target {
            dialect: Dialect::Sqlite,
            table: &table,
            columns: &columns,
            primary_key: &pk,
            rows: &rows,
            types: &[],
        };
        assert_eq!(
            changes.statements(&target).unwrap(),
            vec![
                r#"DELETE FROM "users" WHERE "id" = 2"#,
                r#"INSERT INTO "users" ("name") VALUES ('Linus')"#,
                r#"INSERT INTO "users" DEFAULT VALUES"#,
            ]
        );
        assert_eq!(changes.len(), 3);
        assert_eq!(changes.row_count(), 4);
    }

    #[test]
    fn deleting_an_inserted_row_removes_it() {
        let mut changes = ChangeSet::new(2, 3);
        let a = changes.insert_row().unwrap();
        let b = changes.insert_row().unwrap();
        changes.set(b, 0, Cell::Value(Value::Int(9)), None);
        changes.delete(a);
        assert_eq!(changes.row_count(), 3);
        assert_eq!(changes.cell(2, 0), Some(&Cell::Value(Value::Int(9))));
    }

    #[test]
    fn without_a_key_matches_every_column() {
        let (table, columns, rows) = fixture();
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.delete(0);
        let target = Target {
            dialect: Dialect::Mysql,
            table: &table,
            columns: &columns,
            primary_key: &[],
            rows: &rows,
            types: &[],
        };
        assert!(!has_reliable_key(&target));
        assert_eq!(
            changes.statements(&target).unwrap(),
            vec!["DELETE FROM `users` WHERE `id` = 1 AND `name` = 'Ada' AND `email` IS NULL LIMIT 1"]
        );
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.insert_row();
        assert_eq!(
            changes.statements(&target).unwrap(),
            vec!["INSERT INTO `users` () VALUES ()"]
        );
    }

    #[test]
    fn missing_key_column_is_an_error() {
        let (table, columns, rows) = fixture();
        let pk = vec!["uuid".to_string()];
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.delete(0);
        let target = Target {
            dialect: Dialect::Postgres,
            table: &table,
            columns: &columns,
            primary_key: &pk,
            rows: &rows,
            types: &[],
        };
        assert_eq!(
            changes.statements(&target),
            Err(EditError::MissingKeyColumn("uuid".into()))
        );
    }

    #[test]
    fn set_default_on_existing_row() {
        let (table, columns, rows) = fixture();
        let pk = vec!["id".to_string()];
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.set(0, 2, Cell::Default, Some(&rows[0][2]));
        let target = Target {
            dialect: Dialect::Postgres,
            table: &table,
            columns: &columns,
            primary_key: &pk,
            rows: &rows,
            types: &[],
        };
        assert_eq!(
            changes.statements(&target).unwrap(),
            vec![r#"UPDATE "users" SET "email" = DEFAULT WHERE "id" = 1"#]
        );
    }

    #[test]
    fn clickhouse_edits_are_mutations() {
        let (table, columns, rows) = fixture();
        let pk = vec!["id".to_string()];
        let mut changes = ChangeSet::new(rows.len(), columns.len());
        changes.set(0, 1, Cell::Value("Ada L.".into()), Some(&rows[0][1]));
        changes.delete(1);
        let target = Target {
            dialect: Dialect::ClickHouse,
            table: &table,
            columns: &columns,
            primary_key: &pk,
            rows: &rows,
            types: &[],
        };
        assert_eq!(
            changes.statements(&target).unwrap(),
            vec![
                "ALTER TABLE `users` UPDATE `name` = 'Ada L.' WHERE `id` = 1",
                "ALTER TABLE `users` DELETE WHERE `id` = 2",
            ]
        );
    }

    #[test]
    fn rows_past_the_end_are_not_inserted() {
        let mut changes = ChangeSet::new(2, 1);
        assert!(!changes.is_inserted(2));
        let row = changes.insert_row().unwrap();
        assert_eq!(row, 2);
        assert!(changes.is_inserted(2));
        // Grid filler rows below the data must not look inserted.
        assert!(!changes.is_inserted(3));
    }

    #[test]
    fn lists_reverts_and_writes_changes_one_by_one() {
        let (table, columns, rows) = fixture();
        let key = vec!["id".to_string()];
        let target = Target {
            dialect: Dialect::Postgres,
            table: &table,
            columns: &columns,
            primary_key: &key,
            rows: &rows,
            types: &[],
        };
        let mut c = ChangeSet::new(2, 3);
        c.set(0, 1, Cell::Value(Value::from("Ann")), rows[0].get(1));
        c.delete(1);
        c.insert_values(vec![Cell::Default, Cell::Value(Value::from("Cy")), Cell::Default]);
        c.insert_values(vec![Cell::Default, Cell::Value(Value::from("Di")), Cell::Default]);
        assert_eq!(c.pending(), vec![Pending::Update(0), Pending::Delete(1), Pending::Insert(0), Pending::Insert(1)]);
        let each: Vec<Vec<String>> = c.pending().into_iter().map(|p| c.statements_for(p, &target).unwrap()).collect();
        assert_eq!(each.concat(), c.statements(&target).unwrap());
        assert_eq!(each[3], vec![r#"INSERT INTO "users" ("name") VALUES ('Di')"#]);
        c.revert(Pending::Insert(0));
        c.revert(Pending::Delete(1));
        assert_eq!(c.pending(), vec![Pending::Update(0), Pending::Insert(0)]);
        assert!(!c.is_deleted(1));
        assert_eq!(c.statements_for(Pending::Insert(0), &target).unwrap(), each[3]);
        c.revert(Pending::Update(0));
        assert_eq!(c.len(), 1);
    }
}
