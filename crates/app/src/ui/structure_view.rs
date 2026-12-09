//! The Structure side of a table tab: columns (editable, with the DDL shown
//! for review before it runs), indexes, foreign keys, triggers, table info
//! and the table's DDL.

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
use super::actions::{Commit, DeleteRows, InsertRow};
use super::toast::{Toast, ToastExt as _};
use tm_core::{Database, Dialect, QueryResult, TableInfo, TableKind, TableStats, TableStructure, Value};

use super::{
    column_editor::ColumnEditor,
    grid::ResultGrid,
    inspector::{Inspector, Subject},
    sql_dialog,
};

pub enum StructureEvent {
    /// The table's structure changed; reload it.
    Changed,
    /// Open `sql` in a query tab titled `title`, to edit, then run.
    OpenSql { title: String, sql: String },
}

impl EventEmitter<StructureEvent> for StructureView {}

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
    applying: bool,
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
            applying: false,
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
        let result = QueryResult {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows,
            ..Default::default()
        };
        self.grid.update(cx, |state, cx| {
            state.delegate_mut().set_result(result, false);
            state.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    /// ⌘S, Discard, ⌘I and ⌘⌫ in the Columns section, as on table data;
    /// in Indexes, ⌘I and ⌘⌫ add and drop an index. Elsewhere they do
    /// nothing.
    pub fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.section == Section::Columns && !self.applying {
            self.review_columns(window, cx);
        }
    }

    pub fn discard(&mut self, cx: &mut Context<Self>) {
        if self.section == Section::Columns {
            self.columns.update(cx, |editor, cx| editor.discard(cx));
        }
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

    /// Show the DDL the column edits make, and run it when confirmed.
    fn review_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let edits = self.columns.update(cx, |editor, cx| editor.edits(cx));
        let changes = tm_schema::changes(&edits);
        if changes.is_empty() {
            self.columns.update(cx, |editor, cx| editor.discard(cx));
            return;
        }
        let dialect = self.db.dialect();
        match tm_schema::alter_table(dialect, &self.table, &changes) {
            Ok(statements) => self.confirm_and_run("Apply structure changes?", statements, false, false, window, cx),
            Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
        }
    }

    /// `rebuild`: the statements make a SQLite table again, which runs with
    /// its foreign keys off.
    fn confirm_and_run(
        &mut self,
        title: &'static str,
        statements: Vec<String>,
        danger: bool,
        rebuild: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let note = if rebuild {
            let note = "SQLite can't change a table's constraints: it makes the table again, rows, indexes and \
                        triggers included.";
            Some(note.into())
        } else {
            (!statements.is_empty() && !self.db.edits_are_atomic())
                .then(|| "These run one at a time; if one fails, the ones before it stay applied.".into())
        };
        let to_run = statements.clone();
        // The dangerous changes here drop an index or a key: their buttons say so.
        let ok = if danger { "Drop" } else { "Apply" };
        sql_dialog::confirm(window, cx, title, note, &statements, self.db.dialect(), ok, danger, move |window, cx| {
            let statements = to_run.clone();
            weak.update(cx, |this, cx| this.run(statements, rebuild, window, cx)).ok();
        });
    }

    fn run(&mut self, statements: Vec<String>, rebuild: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.applying = true;
        cx.notify();
        let db = self.db.clone();
        let task = cx.background_spawn(async move {
            if rebuild {
                sql_dialog::run_rebuild(db.as_ref(), &statements)
            } else {
                sql_dialog::run_batch(db.as_ref(), &statements)
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.applying = false;
                match result {
                    Ok(_) => {
                        window.push_toast(Toast::success("Structure updated"), cx);
                        cx.emit(StructureEvent::Changed);
                    }
                    Err(err) => window.push_toast(Toast::error(format!("{}", super::error_text(&err))), cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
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
                            weak.update(cx, |this, cx| {
                                this.confirm_and_run("Create index?", vec![statement], false, false, window, cx)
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
                                .label("Review…")
                                .on_click(move |_, window, cx| review(window, cx)),
                        ),
                )
        });
    }

    fn drop_index(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.grid.read(cx);
        let Some(row) = state.selected_row().or_else(|| state.selected_cell().map(|(r, _)| r)) else {
            window.push_toast(Toast::info("Select an index first"), cx);
            return;
        };
        let Some(index) = self.structure.indexes.get(row).cloned() else {
            return;
        };
        let statement = if index.primary {
            Err(tm_schema::SchemaError("the primary key is part of the table; change it with ALTER TABLE".into()))
        } else {
            tm_schema::drop_index(self.db.dialect(), &self.table, &index.name)
        };
        match statement {
            Ok(statement) => self.confirm_and_run("Drop index?", vec![statement], true, false, window, cx),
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
                            this.confirm_and_run("Add foreign key?", statements, false, sqlite, window, cx)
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
        let state = self.grid.read(cx);
        let Some(row) = state.selected_row().or_else(|| state.selected_cell().map(|(r, _)| r)) else {
            window.push_toast(Toast::info("Select a foreign key first"), cx);
            return;
        };
        let Some(key) = self.structure.foreign_keys.get(row).cloned() else {
            return;
        };
        let dialect = self.db.dialect();
        let (ddl, columns, triggers) = self.rebuild_parts();
        let rebuild = ddl.as_deref().map(|ddl| tm_schema::Rebuild { ddl, columns: &columns, triggers: &triggers });
        match tm_schema::drop_foreign_key(dialect, &self.table, &key, rebuild.as_ref()) {
            Ok(statements) => {
                let sqlite = dialect == Dialect::Sqlite;
                self.confirm_and_run("Drop foreign key?", statements, true, sqlite, window, cx)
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
                            weak.update(cx, |this, cx| {
                                let sqlite = dialect == Dialect::Sqlite;
                                this.confirm_and_run("Add check?", statements, false, sqlite, window, cx)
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
                                .label("Review…")
                                .on_click(move |_, window, cx| review(window, cx)),
                        ),
                )
        });
    }

    fn drop_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.grid.read(cx);
        let Some(row) = state.selected_row().or_else(|| state.selected_cell().map(|(r, _)| r)) else {
            window.push_toast(Toast::info("Select a check first"), cx);
            return;
        };
        let Some(check) = self.structure.checks.get(row).cloned() else {
            return;
        };
        let dialect = self.db.dialect();
        let (ddl, columns, triggers) = self.rebuild_parts();
        let rebuild = ddl.as_deref().map(|ddl| tm_schema::Rebuild { ddl, columns: &columns, triggers: &triggers });
        match tm_schema::drop_check(dialect, &self.table, &check, rebuild.as_ref()) {
            Ok(statements) => {
                let sqlite = dialect == Dialect::Sqlite;
                self.confirm_and_run("Drop check?", statements, true, sqlite, window, cx)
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
            Ok(statements) => self.confirm_and_run("Drop trigger?", statements, true, false, window, cx),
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
                let changed = self.columns.read(cx).has_changes(cx);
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
                                .tooltip_with_action("Add a column", &InsertRow, Some("TableTab"))
                                .on_click(cx.listener(|this, _, window, cx| this.insert(window, cx))),
                        )
                        .child(
                            Button::new("drop-column")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Minus)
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
                        .when(changed, |d| {
                            d.child(
                                Button::new("discard-columns")
                                    .ghost()
                                    .xsmall()
                                    .label("Discard")
                                    .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
                            )
                            .child(
                                Button::new("review-columns")
                                    .primary()
                                    .xsmall()
                                    .label("Review & Apply…")
                                    .tooltip_with_action("Review the changes", &Commit, Some("TableTab"))
                                    .loading(self.applying)
                                    .on_click(cx.listener(|this, _, window, cx| this.review_columns(window, cx))),
                            )
                        })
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
                            .tooltip_with_action("Add an index", &InsertRow, Some("TableTab"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_index(window, cx))),
                    )
                    .child(
                        Button::new("drop-index")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Minus)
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
                            .tooltip_with_action("Add a foreign key", &InsertRow, Some("TableTab"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_foreign_key(window, cx))),
                    )
                    .child(
                        Button::new("drop-foreign-key")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Minus)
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
                            .tooltip_with_action("Add a check", &InsertRow, Some("TableTab"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_check(window, cx))),
                    )
                    .child(
                        Button::new("drop-check")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Minus)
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
                            .tooltip("Write a trigger in a query tab")
                            .on_click(cx.listener(|this, _, _, cx| this.new_trigger(cx))),
                    )
                    .when(!self.structure.triggers.is_empty(), |row| {
                        let edit = Button::new("edit-trigger").label("Edit").tooltip("Edit a trigger in a query tab");
                        let drop = Button::new("drop-trigger").label("Drop").tooltip("Drop a trigger");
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
