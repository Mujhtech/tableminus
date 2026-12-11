//! The Structure side of a table tab: columns, indexes, foreign keys,
//! checks and triggers (their changes wait, with every other pending
//! change, for the toolbar's Commit), table info and the table's DDL.

use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, FocusableExt as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Editor, EditorState, Input, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        tab::{Tab, TabBar},
        table::{TableState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::actions::{DeleteRows, InsertRow};
use super::toast::{Toast, ToastExt as _};
use tm_core::{Database, Dialect, QueryResult, TableInfo, TableKind, TableStats, TableStructure, Value};
use tm_edit::{ChangeSet, Pending};

use super::{
    column_editor::ColumnEditor,
    grid::ResultGrid,
    changes::{Change, Item},
    inspector::{Inspector, Subject},
    sql_dialog::{Batch, Phase},
};

pub enum StructureEvent {
    /// The table's structure changed; reload it.
    Changed,
    /// Open `sql` in a query tab titled `title`, to edit, then run.
    OpenSql { title: String, sql: String },
}

impl EventEmitter<StructureEvent> for StructureView {}

/// A change to the table's indexes, keys, checks or triggers, waiting for
/// the toolbar's Commit.
#[derive(Clone)]
pub struct Queued {
    section: Section,
    drop: bool,
    statements: Vec<String>,
    /// SQLite makes the table again for it.
    rebuild: bool,
    /// The section's row it drops, by load position.
    row: Option<usize>,
    /// The row it adds to the section.
    adds: Option<Vec<Value>>,
}

impl Queued {
    fn drop(section: Section, row: Option<usize>, statements: Vec<String>, rebuild: bool) -> Self {
        Self { section, drop: true, statements, rebuild, row, adds: None }
    }

    fn add(section: Section, cells: Vec<Value>, statements: Vec<String>, rebuild: bool) -> Self {
        Self { section, drop: false, statements, rebuild, row: None, adds: Some(cells) }
    }
}

/// Pending structure changes dropped by Discard, which Undo puts back.
#[derive(Clone)]
pub struct TakenStructure {
    columns: Option<(u64, ChangeSet)>,
    queued: Vec<Queued>,
    /// The structure they were made on.
    seq: u64,
}

impl TakenStructure {
    pub fn len(&self) -> usize {
        self.columns.as_ref().map_or(0, |(_, c)| c.len()) + self.queued.len()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Columns,
    Indexes,
    ForeignKeys,
    Checks,
    Triggers,
    Info,
    Ddl,
}

const SECTIONS: [Section; 7] = [
    Section::Columns,
    Section::Indexes,
    Section::ForeignKeys,
    Section::Checks,
    Section::Triggers,
    Section::Info,
    Section::Ddl,
];

pub struct StructureView {
    db: Arc<dyn Database>,
    table: TableInfo,
    section: Section,
    structure: TableStructure,
    columns: Entity<ColumnEditor>,
    grid: Entity<TableState<ResultGrid>>,
    /// The grid drawn on its own (see [`super::grid::cached`]).
    grid_view: Entity<super::grid::GridView>,
    ddl: Entity<EditorState>,
    triggers: Entity<EditorState>,
    /// Text to put in the editors at the next render, which has a window.
    pending_text: Option<(String, String)>,
    stats: Option<Result<TableStats, String>>,
    /// Info's Refresh button, turning.
    stats_spin: super::Spin,
    /// Changes to indexes, keys, checks and triggers, in the order made.
    queued: Vec<Queued>,
    /// A commit runs the changes: none are made or left out till it ends.
    frozen: bool,
    /// The right panel's view of the selected column, index or key.
    inspector: Inspector,
    /// The structure is read when first shown, not with the table's rows,
    /// and again when shown after the table changed.
    stale: bool,
    /// Read at least once.
    loaded: bool,
    load_error: Option<SharedString>,
    /// Bumped by every read, so an older read can't overwrite a newer one.
    load_seq: u64,
    _subscriptions: Vec<Subscription>,
}

impl StructureView {
    /// Select `row` of the section shown (debug scripts).
    pub fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let grid = match self.section {
            Section::Columns => self.columns.read(cx).grid.clone(),
            _ => self.grid.clone(),
        };
        grid.update(cx, |state, cx| state.set_selected_row(row, cx));
    }

    /// The right panel: the selected column, index or foreign key.
    pub fn render_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let columns_grid = self.columns.read(cx).grid.clone();
        let (subject, empty) = match self.section {
            Section::Columns => (Some(Subject { kind: "Column", grid: &columns_grid, types: vec![] }), ""),
            Section::Indexes => (Some(Subject { kind: "Index", grid: &self.grid, types: vec![] }), ""),
            Section::ForeignKeys => (Some(Subject { kind: "Foreign key", grid: &self.grid, types: vec![] }), ""),
            Section::Checks => (Some(Subject { kind: "Check", grid: &self.grid, types: vec![] }), ""),
            Section::Triggers => (None, "Triggers show as SQL in the editor."),
            Section::Info => (None, "The table's size and counts are in the Info section."),
            Section::Ddl => (None, "The table's definition is in the editor."),
        };
        self.inspector.render(subject, empty, window, cx)
    }

    pub fn new(db: Arc<dyn Database>, table: TableInfo, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = cx.new(|cx| {
            TableState::new(ResultGrid::new(), window, cx)
                .col_movable(false)
                .cell_selectable(true)
        });
        let ddl = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true));
        let triggers = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true));
        let dialect = db.dialect();
        let columns = cx.new(|cx| ColumnEditor::new(dialect, window, cx));
        let subscriptions = vec![cx.observe(&columns, |_, _, cx| cx.notify())];
        Self {
            db,
            table,
            section: Section::Columns,
            structure: TableStructure::default(),
            columns,
            grid_view: super::grid::GridView::new(grid.clone(), window, cx),
            grid,
            ddl,
            triggers,
            pending_text: None,
            stats: None,
            stats_spin: Default::default(),
            queued: vec![],
            frozen: false,
            inspector: Inspector::default(),
            stale: true,
            loaded: false,
            load_error: None,
            load_seq: 0,
            _subscriptions: subscriptions,
        }
    }

    /// The table changed: read its structure again now if `shown`, else
    /// when it next is.
    pub fn invalidate(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.stale = true;
        if shown {
            self.ensure_loaded(cx);
        }
    }

    /// Read the structure (columns, indexes, keys, triggers, DDL), unless
    /// what's shown is current.
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if !self.stale {
            return;
        }
        self.stale = false;
        self.load_seq += 1;
        let seq = self.load_seq;
        let (db, table) = (self.db.clone(), self.table.clone());
        let task = cx.background_spawn(async move { db.structure(&table) });
        cx.spawn(async move |this, cx| {
            let read = task.await;
            this.update(cx, |this, cx| {
                if this.load_seq != seq {
                    return;
                }
                match read {
                    Ok(structure) => {
                        this.load_error = None;
                        this.loaded = true;
                        this.set_structure(structure, cx);
                    }
                    Err(err) => this.load_error = Some(super::error_text(&err).into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn editable(&self) -> bool {
        self.table.kind == TableKind::Table && self.db.can_edit()
    }

    fn set_structure(&mut self, structure: TableStructure, cx: &mut Context<Self>) {
        // SQLite keeps a table's SQL as it was typed, often on one line:
        // that is laid out one column per line. Other layouts stay as given.
        let ddl = match structure.ddl.clone() {
            Some(ddl) if !ddl.trim().contains('\n') => tm_sql::format(&ddl),
            Some(ddl) => ddl,
            None => "-- This server doesn't describe the table as SQL.".into(),
        };
        let triggers = if structure.triggers.is_empty() {
            "-- No triggers".to_string()
        } else {
            structure
                .triggers
                .iter()
                .map(|t| match &t.definition {
                    Some(definition) => format!("-- {} ({})\n{definition}\n", t.name, t.timing),
                    None => format!("-- {} ({})\n", t.name, t.timing),
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.pending_text = Some((ddl, triggers));
        let editable = self.editable();
        self.columns
            .update(cx, |editor, cx| editor.set_columns(&structure.columns, editable, cx));
        self.structure = structure;
        self.stats = None;
        // Info shown before the structure came: its figures again, for
        // the structure now shown.
        if self.section == Section::Info {
            self.load_stats(cx);
        }
        self.show(cx);
    }

    fn select(&mut self, section: Section, cx: &mut Context<Self>) {
        self.section = section;
        if section == Section::Info && self.stats.is_none() {
            self.load_stats(cx);
        }
        self.show(cx);
    }

    fn load_stats(&mut self, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let table = self.table.clone();
        let task = cx.background_spawn(async move { db.stats(&table).map_err(|e| super::error_text(&e)) });
        cx.spawn(async move |this, cx| {
            let stats = task.await;
            this.update(cx, |this, cx| {
                this.stats = Some(stats);
                this.show(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Fill the grid with the current section.
    fn show(&mut self, cx: &mut Context<Self>) {
        let text = |s: &str| Value::from(s);
        let list = |items: &[String]| Value::from(items.join(", "));
        let (columns, rows): (&[&str], Vec<Vec<Value>>) = match self.section {
            Section::Columns | Section::Ddl | Section::Triggers | Section::Info => (&[], vec![]),
            Section::Indexes => (
                &["name", "columns", "unique", "primary"],
                self.structure
                    .indexes
                    .iter()
                    .map(|i| {
                        vec![
                            text(&i.name),
                            list(&i.columns),
                            text(if i.unique { "YES" } else { "NO" }),
                            text(if i.primary { "YES" } else { "NO" }),
                        ]
                    })
                    .collect(),
            ),
            Section::ForeignKeys => (
                &["name", "columns", "references", "on update", "on delete"],
                self.structure
                    .foreign_keys
                    .iter()
                    .map(|fk| {
                        vec![
                            text(&fk.name),
                            list(&fk.columns),
                            Value::from(format!("{} ({})", fk.ref_table.display_name(), fk.ref_columns.join(", "))),
                            fk.on_update.clone().into(),
                            fk.on_delete.clone().into(),
                        ]
                    })
                    .collect(),
            ),
            Section::Checks => (
                &["name", "condition", "column"],
                self.structure
                    .checks
                    .iter()
                    .map(|check| vec![text(&check.name), text(&check.expression), check.column.clone().into()])
                    .collect(),
            ),
        };
        // The section's pending changes: its drops struck through, its
        // additions after its rows.
        let mut rows = rows;
        let loaded = rows.len();
        let section = self.section;
        let struck: Vec<usize> =
            self.queued.iter().filter(|q| q.section == section).filter_map(|q| q.row).collect();
        rows.extend(self.queued.iter().filter(|q| q.section == section).filter_map(|q| q.adds.clone()));
        let added = rows.len() > loaded;
        let result = QueryResult {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows,
            ..Default::default()
        };
        self.grid.update(cx, |state, cx| {
            let grid = state.delegate_mut();
            grid.set_result(result, false);
            grid.struck_rows = struck;
            grid.added_from = added.then_some(loaded);
            state.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    /// How many changes wait for the toolbar's Commit: column rows
    /// edited, and changes to indexes, keys, checks and triggers.
    pub fn change_count(&self, cx: &App) -> usize {
        self.column_changes(cx).len() + self.queued.len()
    }

    fn column_changes(&self, cx: &App) -> Vec<Pending> {
        let grid = self.columns.read(cx).grid.read(cx).delegate();
        grid.changes.as_ref().map_or_else(Vec::new, |changes| changes.pending())
    }

    pub fn table(&self) -> &TableInfo {
        &self.table
    }

    pub fn dialect(&self) -> Dialect {
        self.db.dialect()
    }

    /// Each pending change: what it does, and the statements it makes.
    pub fn items(&self, cx: &App) -> Vec<Item> {
        let dialect = self.db.dialect();
        let edits = self.columns.read(cx).current_edits(cx);
        let mut items: Vec<Item> = self
            .column_changes(cx)
            .into_iter()
            .map(|change| {
                let (Pending::Update(row) | Pending::Delete(row) | Pending::Insert(row)) = change;
                let statements = match edits.get(row) {
                    Some(edit) if edit.current.as_ref().is_some_and(|c| c.name.trim().is_empty()) => {
                        Err("a column needs a name".to_string())
                    }
                    Some(edit) => {
                        let changes = tm_schema::changes(std::slice::from_ref(edit));
                        tm_schema::alter_table(dialect, &self.table, &changes).map_err(|e| e.to_string())
                    }
                    None => Ok(vec![]),
                };
                let (word, danger) = match change {
                    Pending::Update(_) => ("edit", false),
                    Pending::Delete(_) => ("drop", true),
                    Pending::Insert(_) => ("add", false),
                };
                Item { change: Change::Row(change), word, danger, statements }
            })
            .collect();
        items.extend(self.queued.iter().enumerate().map(|(ix, q)| Item {
            change: Change::Op(ix),
            word: if q.drop { "drop" } else { "add" },
            danger: q.drop,
            statements: Ok(q.statements.clone()),
        }));
        items
    }

    /// The statements committing runs, each batch with when it runs.
    pub fn batches(&self, cx: &App) -> Result<Vec<Batch>, String> {
        let changes = tm_schema::changes(&self.columns.read(cx).current_edits(cx));
        if self.queued.iter().any(|q| q.rebuild) && (!changes.is_empty() || self.queued.len() > 1) {
            return Err("SQLite makes the table again for a change to its keys or checks: commit that one alone".into());
        }
        let mut batches = Vec::new();
        if !changes.is_empty() {
            let statements =
                tm_schema::alter_table(self.db.dialect(), &self.table, &changes).map_err(|e| e.to_string())?;
            batches.push(Batch { phase: Phase::Columns, statements, op: None });
        }
        batches.extend(self.queued.iter().enumerate().map(|(ix, q)| Batch {
            phase: match (q.rebuild, q.drop) {
                (true, _) => Phase::Rebuild,
                (false, true) => Phase::DropParts,
                (false, false) => Phase::AddParts,
            },
            statements: q.statements.clone(),
            op: Some(ix),
        }));
        Ok(batches)
    }

    /// Whether committing drops a column, index, key, check or trigger.
    pub fn drops_something(&self, cx: &App) -> bool {
        self.queued.iter().any(|q| q.drop)
            || self.column_changes(cx).iter().any(|c| matches!(c, Pending::Delete(_)))
    }

    /// End the cell being typed in, so what's typed counts.
    pub fn finish_edit(&mut self, cx: &mut Context<Self>) {
        self.columns.update(cx, |editor, cx| editor.finish_edit(cx));
    }

    /// Leave one change out of the commit.
    pub fn revert(&mut self, change: Change, cx: &mut Context<Self>) {
        if self.frozen {
            return;
        }
        match change {
            Change::Row(change) => self.columns.update(cx, |editor, cx| editor.revert(change, cx)),
            Change::Op(ix) if ix < self.queued.len() => {
                self.queued.remove(ix);
                self.show(cx);
            }
            Change::Op(_) => {}
        }
        cx.notify();
    }

    /// Hold the pending changes as they are while a commit runs them.
    pub fn freeze(&mut self, frozen: bool, cx: &mut Context<Self>) {
        self.frozen = frozen;
        self.columns.update(cx, |editor, cx| editor.freeze(frozen, cx));
    }

    /// Committed with the rest: read the structure again, as it now is.
    pub fn committed(&mut self, cx: &mut Context<Self>) {
        self.queued.clear();
        self.columns.update(cx, |editor, cx| editor.discard(cx));
        self.show(cx);
        cx.emit(StructureEvent::Changed);
    }

    /// Some of its changes went in before another failed: those (`None`
    /// for the columns') are no longer pending, the others still are. The
    /// structure is read again, unless column edits wait or a drop does,
    /// marked on the rows as they were read: then the rows dropped are
    /// taken off what's shown, and the marks moved up.
    pub fn went_in(&mut self, parts: &[Option<usize>], cx: &mut Context<Self>) {
        if parts.contains(&None) {
            self.columns.update(cx, |editor, cx| editor.discard(cx));
        }
        let mut ops: Vec<usize> = parts.iter().flatten().copied().collect();
        ops.sort_unstable_by(|a, b| b.cmp(a));
        let mut gone = Vec::new();
        for ix in ops {
            if ix < self.queued.len() {
                let q = self.queued.remove(ix);
                if let (true, Some(row)) = (q.drop, q.row) {
                    gone.push((q.section, row));
                }
            }
        }
        gone.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        for (section, row) in gone {
            let shown = &mut self.structure;
            match section {
                Section::Indexes if row < shown.indexes.len() => {
                    shown.indexes.remove(row);
                }
                Section::ForeignKeys if row < shown.foreign_keys.len() => {
                    shown.foreign_keys.remove(row);
                }
                Section::Checks if row < shown.checks.len() => {
                    shown.checks.remove(row);
                }
                _ => continue,
            }
            for q in self.queued.iter_mut().filter(|q| q.section == section) {
                if let Some(at) = q.row.as_mut().filter(|at| **at > row) {
                    *at -= 1;
                }
            }
        }
        self.show(cx);
        cx.notify();
        let marks_rows = self.queued.iter().any(|q| q.row.is_some());
        if !marks_rows && !self.columns.read(cx).has_changes(cx) {
            cx.emit(StructureEvent::Changed);
        }
    }

    /// Drop the pending changes, handing them back for Undo.
    pub fn take_changes(&mut self, cx: &mut Context<Self>) -> Option<TakenStructure> {
        let columns = self.columns.update(cx, |editor, cx| editor.take(cx));
        let queued = std::mem::take(&mut self.queued);
        if columns.is_none() && queued.is_empty() {
            return None;
        }
        self.show(cx);
        cx.notify();
        Some(TakenStructure { columns, queued, seq: self.load_seq })
    }

    /// Put back what [`Self::take_changes`] dropped; not once the structure
    /// was read again, or has changes again.
    pub fn restore_changes(&mut self, taken: TakenStructure, cx: &mut Context<Self>) -> bool {
        if taken.seq != self.load_seq || !self.queued.is_empty() {
            return false;
        }
        if let Some((rows, changes)) = taken.columns {
            if !self.columns.update(cx, |editor, cx| editor.restore(rows, changes, cx)) {
                return false;
            }
        }
        self.queued = taken.queued;
        self.show(cx);
        cx.notify();
        true
    }

    /// Hold a change for the toolbar's Commit. SQLite makes the table again
    /// for a change to its keys or checks, from the table as it is: that
    /// one waits alone.
    fn queue(&mut self, queued: Queued, window: &mut Window, cx: &mut Context<Self>) {
        if self.frozen || self.queued.iter().any(|q| q.statements == queued.statements) {
            return;
        }
        let others = !self.queued.is_empty() || self.columns.read(cx).has_changes(cx);
        if self.queued.iter().any(|q| q.rebuild) || (queued.rebuild && others) {
            let text = format!(
                "SQLite makes {} again for a change to its keys or checks: commit or discard its other changes first",
                self.table.name
            );
            window.push_toast(Toast::info(text), cx);
            return;
        }
        self.queued.push(queued);
        self.show(cx);
        cx.notify();
    }

    /// The section's selected row, by its place in the rows as loaded.
    fn selected(&self, cx: &App) -> Option<usize> {
        let state = self.grid.read(cx);
        let row = state.selected_row().or_else(|| state.selected_cell().map(|(r, _)| r))?;
        Some(state.delegate().load_index(row))
    }

    /// Row `at` of a section `loaded` rows long, when a change to it is
    /// pending: the change is undone (a drop kept, an addition left out)
    /// rather than another made. Whether there's nothing more to do: one
    /// was undone, or a commit runs and nothing changes till it ends.
    fn undo_pending(&mut self, at: usize, loaded: usize, cx: &mut Context<Self>) -> bool {
        if self.frozen {
            return true;
        }
        let section = self.section;
        let mine = self.queued.iter().enumerate().filter(|(_, q)| q.section == section);
        let found = match at.checked_sub(loaded) {
            None => mine.filter(|(_, q)| q.row == Some(at)).map(|(ix, _)| ix).next(),
            Some(added) => mine.filter(|(_, q)| q.adds.is_some()).map(|(ix, _)| ix).nth(added),
        };
        let Some(ix) = found else {
            return false;
        };
        self.queued.remove(ix);
        self.show(cx);
        cx.notify();
        true
    }

    pub fn insert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable() {
            return;
        }
        match self.section {
            Section::Columns => self.columns.update(cx, |editor, cx| editor.add_column(window, cx)),
            Section::Indexes => self.new_index(window, cx),
            Section::ForeignKeys => self.new_foreign_key(window, cx),
            Section::Checks => self.new_check(window, cx),
            _ => {}
        }
    }

    pub fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable() {
            return;
        }
        match self.section {
            Section::Columns => self.columns.update(cx, |editor, cx| editor.delete_selected(cx)),
            Section::Indexes => self.drop_index(window, cx),
            Section::ForeignKeys => self.drop_foreign_key(window, cx),
            Section::Checks => self.drop_check(window, cx),
            _ => {}
        }
    }

    /// Show the section whose name starts with `name`, any case (debug
    /// scripts: `structure:info`).
    pub fn show_section(&mut self, name: &str, cx: &mut Context<Self>) {
        let name = name.to_lowercase().replace(' ', "");
        if name.is_empty() {
            return;
        }
        let found = SECTIONS.into_iter().find(|section| {
            let label = match section {
                Section::Columns => "columns",
                Section::Indexes => "indexes",
                Section::ForeignKeys => "foreignkeys",
                Section::Checks => "checks",
                Section::Triggers => "triggers",
                Section::Info => "info",
                Section::Ddl => "ddl",
            };
            label.starts_with(&name)
        });
        if let Some(section) = found {
            self.select(section, cx);
        }
    }

    /// Type into a cell of the column editor (debug scripts).
    pub fn set_text(&mut self, row: usize, col: usize, text: String, cx: &mut Context<Self>) {
        self.columns.update(cx, |editor, cx| {
            editor.grid.update(cx, |state, cx| {
                if state.delegate_mut().set_text(row, col, text) {
                    state.refresh(cx);
                    cx.notify();
                }
            });
            cx.notify();
        });
        cx.notify();
    }

    fn new_index(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.table.clone();
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Index name")
                .default_value(format!("{}_idx", table.name))
        });
        let columns = cx.new(|cx| InputState::new(window, cx).placeholder("Columns, comma separated"));
        let unique = Rc::new(Cell::new(false));
        let weak = cx.entity().downgrade();
        let dialect = self.db.dialect();
        // The name comes filled in: typing starts in the columns.
        let focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if focus.replace(false) {
                columns.update(cx, |input, cx| input.focus(window, cx));
            }
            let (name, columns, unique, weak, table) =
                (name.clone(), columns.clone(), unique.clone(), weak.clone(), table.clone());
            let checked = unique.get();
            // Enter in either field reviews, as the Review button does.
            let review: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
                let (name, columns, unique, weak, table) =
                    (name.clone(), columns.clone(), unique.clone(), weak.clone(), table.clone());
                move |window, cx| {
                    let index = name.read(cx).value().trim().to_string();
                    let cols: Vec<String> = columns
                        .read(cx)
                        .value()
                        .split(',')
                        .map(|c| c.trim().to_string())
                        .filter(|c| !c.is_empty())
                        .collect();
                    match tm_schema::create_index(dialect, &table, &index, &cols, unique.get()) {
                        Ok(statement) => {
                            window.close_dialog(cx);
                            let yes = |on: bool| Value::from(if on { "YES" } else { "NO" });
                            let cells = vec![Value::from(index.as_str()), Value::from(cols.join(", ")), yes(unique.get()), yes(false)];
                            weak.update(cx, |this, cx| {
                                this.queue(Queued::add(Section::Indexes, cells, vec![statement], false), window, cx)
                            })
                            .ok();
                        }
                        Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
                    }
                }
            });
            dialog
                .title("New index")
                .w(px(420.))
                .child(
                    v_flex()
                        .gap_2()
                        .child(Input::new(&name))
                        .child(Input::new(&columns))
                        .child(Checkbox::new("unique").focus_ring(false).label("Unique").checked(checked).on_click({
                            let unique = unique.clone();
                            move |on: &bool, window, _| {
                                unique.set(*on);
                                window.refresh();
                            }
                        })),
                )
                .on_ok({
                    let review = review.clone();
                    move |_, window, cx| {
                        review(window, cx);
                        false
                    }
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("create-index-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("create-index")
                                .primary()
                                .label("Add")
                                .on_click(move |_, window, cx| review(window, cx)),
                        ),
                )
        });
    }

    fn drop_index(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected(cx) else {
            window.push_toast(Toast::info("Select an index first"), cx);
            return;
        };
        if self.undo_pending(row, self.structure.indexes.len(), cx) {
            return;
        }
        let Some(index) = self.structure.indexes.get(row).cloned() else {
            return;
        };
        let statement = if index.primary {
            Err(tm_schema::SchemaError("the primary key is part of the table; change it with ALTER TABLE".into()))
        } else {
            tm_schema::drop_index(self.db.dialect(), &self.table, &index.name)
        };
        match statement {
            Ok(statement) => self.queue(Queued::drop(Section::Indexes, Some(row), vec![statement], false), window, cx),
            Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
        }
    }

    /// What SQLite makes the table again from: its DDL, columns and triggers.
    fn rebuild_parts(&self) -> (Option<String>, Vec<String>, Vec<String>) {
        let s = &self.structure;
        let columns = s.columns.iter().map(|c| c.name.clone()).collect();
        let triggers = s.triggers.iter().filter_map(|t| t.definition.clone()).collect();
        (s.ddl.clone(), columns, triggers)
    }

    fn new_foreign_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.db.dialect();
        if !tm_schema::alters_foreign_keys(dialect) {
            let reason = match dialect {
                Dialect::DuckDb => "DuckDB sets foreign keys only as it creates a table",
                _ => "This database has no foreign keys",
            };
            window.push_toast(Toast::info(reason), cx);
            return;
        }
        let columns = self.structure.columns.iter().map(|c| c.name.clone()).collect();
        let keyed = self.structure.foreign_keys.iter().flat_map(|k| k.columns.clone()).collect();
        let (weak, table) = (cx.entity().downgrade(), self.table.clone());
        super::foreign_key::open(
            self.db.clone(),
            self.table.clone(),
            columns,
            keyed,
            move |key, window, cx| {
                weak.update(cx, |this, cx| {
                    let (ddl, columns, triggers) = this.rebuild_parts();
                    let rebuild = ddl.as_deref().map(|ddl| tm_schema::Rebuild { ddl, columns: &columns, triggers: &triggers });
                    match tm_schema::add_foreign_key(dialect, &table, &key, rebuild.as_ref()) {
                        Ok(statements) => {
                            let sqlite = dialect == Dialect::Sqlite;
                            let references = format!("{} ({})", key.ref_table.display_name(), key.ref_columns.join(", "));
                            let cells = vec![
                                Value::from(key.name.as_str()),
                                Value::from(key.columns.join(", ")),
                                Value::from(references),
                                key.on_update.clone().into(),
                                key.on_delete.clone().into(),
                            ];
                            this.queue(Queued::add(Section::ForeignKeys, cells, statements, sqlite), window, cx)
                        }
                        Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
                    }
                })
                .ok();
            },
            window,
            cx,
        );
    }

    fn drop_foreign_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected(cx) else {
            window.push_toast(Toast::info("Select a foreign key first"), cx);
            return;
        };
        if self.undo_pending(row, self.structure.foreign_keys.len(), cx) {
            return;
        }
        let Some(key) = self.structure.foreign_keys.get(row).cloned() else {
            return;
        };
        let dialect = self.db.dialect();
        let (ddl, columns, triggers) = self.rebuild_parts();
        let rebuild = ddl.as_deref().map(|ddl| tm_schema::Rebuild { ddl, columns: &columns, triggers: &triggers });
        match tm_schema::drop_foreign_key(dialect, &self.table, &key, rebuild.as_ref()) {
            Ok(statements) => {
                let sqlite = dialect == Dialect::Sqlite;
                self.queue(Queued::drop(Section::ForeignKeys, Some(row), statements, sqlite), window, cx)
            }
            Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
        }
    }

    fn new_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.db.dialect();
        if !tm_schema::alters_checks(dialect) {
            let reason = match dialect {
                Dialect::DuckDb => "DuckDB sets checks only as it creates a table",
                _ => "This database can't add checks to a table",
            };
            window.push_toast(Toast::info(reason), cx);
            return;
        }
        let table = self.table.clone();
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Name").default_value(format!("{}_check", table.name))
        });
        let condition = cx.new(|cx| InputState::new(window, cx).placeholder("Condition, such as price > 0"));
        let weak = cx.entity().downgrade();
        // The name comes filled in: typing starts in the condition.
        let focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if focus.replace(false) {
                condition.update(cx, |input, cx| input.focus(window, cx));
            }
            let review: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
                let (name, condition, weak, table) = (name.clone(), condition.clone(), weak.clone(), table.clone());
                move |window, cx| {
                    let (name, condition) = (name.read(cx).value().to_string(), condition.read(cx).value().to_string());
                    let added = weak.update(cx, |this, _| {
                        let (ddl, columns, triggers) = this.rebuild_parts();
                        let parts = tm_schema::Rebuild { ddl: "", columns: &columns, triggers: &triggers };
                        let rebuild = ddl.as_deref().map(|ddl| tm_schema::Rebuild { ddl, ..parts });
                        tm_schema::add_check(dialect, &table, &name, &condition, rebuild.as_ref())
                    });
                    match added {
                        Ok(Ok(statements)) => {
                            window.close_dialog(cx);
                            let cells = vec![Value::from(name.as_str()), Value::from(condition.as_str()), Value::Null];
                            weak.update(cx, |this, cx| {
                                let sqlite = dialect == Dialect::Sqlite;
                                this.queue(Queued::add(Section::Checks, cells, statements, sqlite), window, cx)
                            })
                            .ok();
                        }
                        Ok(Err(err)) => window.push_toast(Toast::error(err.to_string()), cx),
                        Err(_) => {}
                    }
                }
            });
            dialog
                .title("New check")
                .w(px(420.))
                .child(
                    v_flex()
                        .gap_2()
                        .child(Input::new(&name))
                        .child(Input::new(&condition))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("Rows must make the condition true, or NULL, to be written."),
                        ),
                )
                .on_ok({
                    let review = review.clone();
                    move |_, window, cx| {
                        review(window, cx);
                        false
                    }
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("create-check-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("create-check")
                                .primary()
                                .label("Add")
                                .on_click(move |_, window, cx| review(window, cx)),
                        ),
                )
        });
    }

    fn drop_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected(cx) else {
            window.push_toast(Toast::info("Select a check first"), cx);
            return;
        };
        if self.undo_pending(row, self.structure.checks.len(), cx) {
            return;
        }
        let Some(check) = self.structure.checks.get(row).cloned() else {
            return;
        };
        let dialect = self.db.dialect();
        let (ddl, columns, triggers) = self.rebuild_parts();
        let rebuild = ddl.as_deref().map(|ddl| tm_schema::Rebuild { ddl, columns: &columns, triggers: &triggers });
        match tm_schema::drop_check(dialect, &self.table, &check, rebuild.as_ref()) {
            Ok(statements) => {
                let sqlite = dialect == Dialect::Sqlite;
                self.queue(Queued::drop(Section::Checks, Some(row), statements, sqlite), window, cx)
            }
            Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
        }
    }

    /// A trigger on the table to start from, in a query tab.
    fn new_trigger(&mut self, cx: &mut Context<Self>) {
        if let Some(sql) = tm_schema::new_trigger(self.db.dialect(), &self.table) {
            cx.emit(StructureEvent::OpenSql { title: format!("New Trigger on {}", self.table.name), sql });
        }
    }

    /// Trigger `ix`'s definition in a query tab, as statements that replace it.
    fn edit_trigger(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(trigger) = self.structure.triggers.get(ix) else {
            return;
        };
        match tm_schema::edit_trigger(self.db.dialect(), &self.table, trigger) {
            Some(sql) => cx.emit(StructureEvent::OpenSql { title: trigger.name.clone(), sql }),
            None => {
                let message = format!("The server doesn't show the definition of {}", trigger.name);
                window.push_toast(Toast::info(message), cx)
            }
        }
    }

    fn drop_trigger(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(trigger) = self.structure.triggers.get(ix) else {
            return;
        };
        match tm_schema::drop_trigger(self.db.dialect(), &self.table, &trigger.name) {
            Ok(statements) => self.queue(Queued::drop(Section::Triggers, None, statements, false), window, cx),
            Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
        }
    }

    /// `button` as a menu of the table's triggers, each doing `action` to
    /// its own.
    fn trigger_menu(
        &self,
        button: Button,
        action: fn(&mut Self, usize, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let names: Vec<String> = self.structure.triggers.iter().map(|t| t.name.clone()).collect();
        let view = cx.entity().downgrade();
        button.ghost().xsmall().dropdown_caret(true).dropdown_menu(move |menu, _, _| {
            names.iter().enumerate().fold(menu, |menu, (ix, name)| {
                let view = view.clone();
                menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| action(this, ix, window, cx)).ok();
                }))
            })
        })
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editable = self.editable();
        match self.section {
            Section::Columns if editable => {
                Some(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            Button::new("add-column")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .label("Column")
                                .accessibility_label("Add column")
                                .tooltip_with_action("Add a column", &InsertRow, Some("TableTab"))
                                .on_click(cx.listener(|this, _, window, cx| this.insert(window, cx))),
                        )
                        .child(
                            Button::new("drop-column")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Minus)
                                .accessibility_label("Drop selected column")
                                .tooltip_with_action("Drop the selected column", &DeleteRows, Some("TableTab"))
                                .on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("Double-click a cell to edit it"),
                        )
                        .into_any_element(),
                )
            }
            Section::Indexes if editable => Some(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("add-index")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label("Index")
                            .accessibility_label("Add index")
                            .tooltip_with_action("Add an index", &InsertRow, Some("TableTab"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_index(window, cx))),
                    )
                    .child(
                        Button::new("drop-index")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Minus)
                            .accessibility_label("Drop selected index")
                            .tooltip_with_action("Drop the selected index", &DeleteRows, Some("TableTab"))
                            .disabled(self.structure.indexes.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.drop_index(window, cx))),
                    )
                    .into_any_element(),
            ),
            Section::ForeignKeys if editable && tm_schema::alters_foreign_keys(self.db.dialect()) => Some(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("add-foreign-key")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label("Foreign Key")
                            .accessibility_label("Add foreign key")
                            .tooltip_with_action("Add a foreign key", &InsertRow, Some("TableTab"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_foreign_key(window, cx))),
                    )
                    .child(
                        Button::new("drop-foreign-key")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Minus)
                            .accessibility_label("Drop selected foreign key")
                            .tooltip_with_action("Drop the selected foreign key", &DeleteRows, Some("TableTab"))
                            .disabled(self.structure.foreign_keys.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.drop_foreign_key(window, cx))),
                    )
                    .into_any_element(),
            ),
            Section::Checks if editable && tm_schema::alters_checks(self.db.dialect()) => Some(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("add-check")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label("Check")
                            .accessibility_label("Add check constraint")
                            .tooltip_with_action("Add a check", &InsertRow, Some("TableTab"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_check(window, cx))),
                    )
                    .child(
                        Button::new("drop-check")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Minus)
                            .accessibility_label("Drop selected check constraint")
                            .tooltip_with_action("Drop the selected check", &DeleteRows, Some("TableTab"))
                            .disabled(self.structure.checks.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.drop_check(window, cx))),
                    )
                    .into_any_element(),
            ),
            Section::Triggers if editable && tm_schema::makes_triggers(self.db.dialect()) => Some(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("add-trigger")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label("Trigger")
                            .accessibility_label("Add trigger")
                            .tooltip("Write a trigger in a query tab")
                            .on_click(cx.listener(|this, _, _, cx| this.new_trigger(cx))),
                    )
                    .when(!self.structure.triggers.is_empty(), |row| {
                        let edit = Button::new("edit-trigger")
                            .label("Edit")
                            .accessibility_label("Edit trigger")
                            .tooltip("Edit a trigger in a query tab");
                        let drop = Button::new("drop-trigger").label("Drop").accessibility_label("Drop trigger").tooltip("Drop a trigger");
                        row.child(self.trigger_menu(edit, Self::edit_trigger, cx))
                            .child(self.trigger_menu(drop, Self::drop_trigger, cx))
                    })
                    .into_any_element(),
            ),
            Section::Info => Some(
                Button::new("reload-stats")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .label("Refresh")
                    .loading(self.stats_spin.turning() || self.stats.is_none())
                    .loading_icon(IconName::RefreshCw)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stats_spin.start(cx);
                        this.stats = None;
                        this.load_stats(cx);
                        this.show(cx);
                    }))
                    .into_any_element(),
            ),
            _ => None,
        }
    }
}

impl StructureView {
    /// Info: the table's figures as tiles, then what the engine says of it.
    fn render_info(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border, fill) = (theme.muted_foreground, theme.border, theme.foreground.opacity(0.025));
        let stats = self.stats.as_ref().and_then(|stats| stats.as_ref().ok());
        // "…" while it loads, "—" where the engine doesn't say.
        let unknown = if self.stats.is_none() { "…" } else { "—" };
        let rows = stats.and_then(|s| s.rows).map_or(unknown.to_string(), grouped);
        let estimated = stats.is_some_and(|s| s.estimated && s.rows.is_some());
        let size = stats.and_then(|s| s.size_bytes).map_or(unknown.to_string(), human_bytes);
        let tiles = [
            ("Rows", if estimated { format!("≈ {rows}") } else { rows }, estimated.then_some("An estimate")),
            ("Size", size, stats.and_then(|s| s.size_bytes).map(|_| "Indexes included")),
            ("Columns", self.structure.columns.len().to_string(), None),
            ("Indexes", self.structure.indexes.len().to_string(), None),
        ];
        let tile = |(label, value, note): (&'static str, String, Option<&'static str>)| {
            v_flex()
                .flex_1()
                .min_w_0()
                .px_3()
                .py_2p5()
                .gap_0p5()
                .rounded(px(8.))
                .border_1()
                .border_color(border)
                .bg(fill)
                .child(div().text_xs().text_color(muted).child(label))
                .child(div().text_xl().font_semibold().truncate().child(value))
                .child(div().text_xs().text_color(muted).child(note.unwrap_or(" ")))
        };
        let storage = stats.filter(|s| s.data_bytes.is_some() || s.index_bytes.is_some() || !s.more_sizes.is_empty());
        let mut details: Vec<(String, String)> = Vec::new();
        if let Some(comment) = stats.and_then(|s| s.comment.clone()) {
            details.push(("Comment".into(), comment));
        }
        details.extend(stats.map(|s| s.extra.clone()).unwrap_or_default());
        let view = self.table.kind == TableKind::View;
        v_flex()
            .id("info")
            .size_full()
            .overflow_y_scroll()
            .px_5()
            .py_4()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(if view { IconName::Eye } else { IconName::Table }).text_color(muted))
                    .child(div().text_base().font_semibold().child(self.table.display_name()))
                    .child(
                        div()
                            .px_1p5()
                            .rounded(px(4.))
                            .bg(theme.secondary)
                            .text_xs()
                            .text_color(muted)
                            .child(if view { "View" } else { "Table" }),
                    ),
            )
            .child(h_flex().max_w(px(820.)).gap_3().children(tiles.map(tile)))
            .when_some(storage, |this, stats| this.child(render_storage(stats, cx)))
            .when_some(self.stats.as_ref().and_then(|s| s.as_ref().err()), |this, err| {
                this.child(
                    div().text_xs().text_color(theme.danger).child(format!("Couldn't read its size and row count: {err}")),
                )
            })
            .when(!details.is_empty(), |this| {
                this.child(
                    v_flex()
                        .max_w(px(820.))
                        .gap_1p5()
                        .child(div().px_1().text_xs().font_semibold().text_color(muted).child("Details"))
                        .child(
                            v_flex()
                                .rounded(px(8.))
                                .border_1()
                                .border_color(border)
                                .bg(fill)
                                .children(details.into_iter().enumerate().map(|(ix, (key, value))| {
                                    h_flex()
                                        .px_3()
                                        .py_2()
                                        .gap_4()
                                        .items_start()
                                        .text_sm()
                                        .when(ix > 0, |this| this.border_t_1().border_color(border))
                                        .child(div().w(px(160.)).flex_shrink_0().text_color(muted).child(key))
                                        .child(div().flex_1().min_w_0().child(value))
                                })),
                        ),
                )
            })
            .into_any_element()
    }
}

/// Info's Storage: what of the size is rows and what indexes, as a bar and
/// in figures, then the other sizes the engine keeps.
fn render_storage(stats: &TableStats, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (muted, border, fill) = (theme.muted_foreground, theme.border, theme.foreground.opacity(0.025));
    let parts: Vec<(&str, u64, Hsla)> = [("Data", stats.data_bytes, theme.chart_1), ("Indexes", stats.index_bytes, theme.chart_2)]
        .into_iter()
        .filter_map(|(label, bytes, color)| Some((label, bytes?, color)))
        .collect();
    let sum: u64 = parts.iter().map(|part| part.1).sum();
    let row = |ix: usize| h_flex().px_3().py_2().gap_3().text_sm().when(ix > 0, |d| d.border_t_1().border_color(border));
    let dot = |color: Option<Hsla>| {
        div().size(px(8.)).flex_shrink_0().rounded_full().when_some(color, |d, color| d.bg(color))
    };
    let mut rows = Vec::new();
    for (label, bytes, color) in &parts {
        let share = (sum > 0).then(|| format!("{:.0}%", *bytes as f64 * 100. / sum as f64));
        rows.push(
            row(rows.len())
                .child(dot(Some(*color)))
                .child(div().w(px(148.)).flex_shrink_0().text_color(muted).child(label.to_string()))
                .child(div().w(px(90.)).child(human_bytes(*bytes)))
                .child(div().text_color(muted).child(share.unwrap_or_default())),
        );
    }
    for (label, bytes) in &stats.more_sizes {
        rows.push(
            row(rows.len())
                .child(dot(None))
                .child(div().w(px(148.)).flex_shrink_0().text_color(muted).child(label.clone()))
                .child(div().child(human_bytes(*bytes))),
        );
    }
    v_flex()
        .max_w(px(820.))
        .gap_1p5()
        .child(div().px_1().text_xs().font_semibold().text_color(muted).child("Storage"))
        .child(
            v_flex()
                .rounded(px(8.))
                .border_1()
                .border_color(border)
                .bg(fill)
                .when(parts.len() > 1, |d| {
                    d.child(
                        div().px_3().pt_3().pb_1().child(
                            h_flex()
                                .h(px(8.))
                                .w_full()
                                .rounded_full()
                                .overflow_hidden()
                                .bg(theme.secondary)
                                .children(parts.iter().filter(|part| part.1 > 0).map(|(_, bytes, color)| {
                                    div().h_full().w(relative(*bytes as f32 / sum.max(1) as f32)).bg(*color)
                                })),
                        ),
                    )
                })
                .children(rows),
        )
}

/// `5000` → `5,000`.
pub(super) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (ix, c) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `1536` → `1.5 KB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024. && unit < UNITS.len() - 1 {
        size /= 1024.;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{size:.1} {}", UNITS[unit]) }
}

impl Render for StructureView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some((ddl, triggers)) = self.pending_text.take() {
            self.ddl.update(cx, |editor, cx| editor.set_value(ddl, window, cx));
            self.triggers.update(cx, |editor, cx| editor.set_value(triggers, window, cx));
        }
        let s = &self.structure;
        let label = |section: Section| match section {
            Section::Columns => format!("Columns ({})", s.columns.len()),
            Section::Indexes => format!("Indexes ({})", s.indexes.len()),
            Section::ForeignKeys => format!("Foreign Keys ({})", s.foreign_keys.len()),
            Section::Checks => format!("Checks ({})", s.checks.len()),
            Section::Triggers => format!("Triggers ({})", s.triggers.len()),
            Section::Info => "Info".to_string(),
            Section::Ddl => "DDL".to_string(),
        };
        let selected = SECTIONS.iter().position(|x| *x == self.section).unwrap_or(0);
        let toolbar = self.render_toolbar(cx);
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .p_1()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        TabBar::new("structure-sections")
                            .segmented()
                            .small()
                            .children(SECTIONS.map(|section| Tab::new().label(label(section))))
                            .selected_index(selected)
                            .on_click(cx.listener(|this, ix: &usize, _, cx| this.select(SECTIONS[*ix], cx))),
                    )
                    .children(toolbar),
            )
            .child(div().flex_1().overflow_hidden().child(match self.section {
                _ if self.load_error.is_some() || !self.loaded => div()
                    .p_3()
                    .text_xs()
                    .text_color(match self.load_error {
                        Some(_) => cx.theme().danger,
                        None => cx.theme().muted_foreground,
                    })
                    .child(self.load_error.clone().unwrap_or_else(|| "Reading the structure…".into()))
                    .into_any_element(),
                Section::Columns => self.columns.clone().into_any_element(),
                Section::Ddl => Editor::new(&self.ddl).bordered(false).h_full().into_any_element(),
                Section::Triggers => Editor::new(&self.triggers).bordered(false).h_full().into_any_element(),
                Section::Info => self.render_info(cx),
                _ => super::grid::cached(self.grid_view.clone()),
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{grouped, human_bytes};

    #[test]
    fn counts_read_in_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(5000), "5,000");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn sizes_read_like_finder() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024 * 1024), "5.0 GB");
    }
}
