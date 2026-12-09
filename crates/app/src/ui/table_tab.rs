//! A table opened from the sidebar: its rows page by page (editable), or
//! its structure.

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    component::tooltip::Tooltip,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        WindowExt as _,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
        tab::{Tab, TabBar},
        h_flex,
        table::{TableEvent, TableState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{Ask, ColumnInfo, Database, Dialect, ForeignKey, TableInfo, TableKind, Value};
use tm_schema::TypeKind;
use tm_edit::{Cell, ChangeSet, Pending, Target};
use tm_export::Format;
use tm_sql::Operator;

/// The table's foreign keys, shared with its grid's menus of values.
type Lookups = Rc<std::cell::RefCell<Vec<ForeignKey>>>;

use super::{
    actions::*,
    export::{self, ExportSource, WholeTable},
    filter_bar::{FilterBar, FilterBarEvent},
    grid::{Choice, ChoicesFn, DataCells as _, FollowHandler, MenuIn, NewRowHandler, ResultGrid, SortHandler},
    guard::{self, Guard},
    lookup::Lookup,
    inspector::{Inspector, Subject},
    import,
    structure_view::{StructureEvent, StructureView},
};
use crate::state::AppState;

pub enum TableTabEvent {
    /// Open `table` showing the rows matching `condition` (following a
    /// foreign key).
    OpenFiltered { table: TableInfo, condition: String },
    /// Ask the assistant about the table, shown where `condition`.
    Ask { table: TableInfo, condition: Option<String> },
    /// Open `sql` in a new query tab titled `title`, to edit, then run.
    OpenSql { title: String, sql: String },
}

impl EventEmitter<TableTabEvent> for TableTab {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Data,
    Structure,
}

pub struct TableTab {
    db: Arc<dyn Database>,
    /// The connection's safe mode, for imports.
    guard: Guard,
    pub table: TableInfo,
    focus_handle: FocusHandle,
    mode: Mode,
    data: Entity<TableState<ResultGrid>>,
    /// The grid drawn on its own, so typing a filter doesn't draw it.
    data_view: Entity<super::grid::GridView>,
    structure: Entity<StructureView>,
    columns: Vec<ColumnInfo>,
    foreign_keys: Vec<ForeignKey>,
    /// The foreign keys again, for the grid's menus of values.
    lookups: Lookups,
    filter: Entity<FilterBar>,
    applied_filter: Option<String>,
    order: Option<(String, bool)>,
    page: usize,
    total: Option<u64>,
    /// `total` is the engine's estimate (Preferences → Table), not a count.
    estimated: bool,
    /// Counting the rows after all, as asked.
    counting: bool,
    /// The filter `total` counts the rows under: counted once for it, not
    /// again for each page or sort.
    total_for: Option<Option<String>>,
    /// Count when the next rows show.
    count_pending: bool,
    /// Bumped by every count, so an older count can't overwrite a newer one.
    count_seq: u64,
    shown: usize,
    elapsed: Option<Duration>,
    error: Option<SharedString>,
    /// The footer's reload button, turning.
    reload_spin: super::Spin,
    /// The right panel's view of the selected row.
    inspector: Inspector,
    page_size: usize,
    /// Bumped by every load, so a slower, older load can't overwrite a newer one.
    load_seq: u64,
    /// Not read yet: it reads its first page when first shown.
    unloaded: bool,
    _subscriptions: Vec<Subscription>,
}

impl TableTab {
    /// A tab on `table`; it reads its first page now, or with `load_now`
    /// false when first shown (a tab reopened behind another).
    pub fn new(
        db: Arc<dyn Database>,
        guard: Guard,
        table: TableInfo,
        load_now: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.entity().downgrade();
        let sort: SortHandler = Rc::new(move |order, window, cx| {
            weak.update(cx, |tab, cx| tab.sort(order, window, cx)).ok();
        });
        let weak = cx.entity().downgrade();
        let follow: FollowHandler = Rc::new(move |row, col, window, cx| {
            weak.update(cx, |tab, cx| tab.follow(row, col, window, cx)).ok();
        });
        // Every field of the details panel has a menu of values; in the grid,
        // as in TablePlus, only booleans, dates and times show chevrons, and
        // foreign keys, whose menu picks a row of the table they reference.
        let dialect = db.dialect();
        let lookups: Lookups = Default::default();
        let menus: ChoicesFn = Rc::new({
            let (db, lookups) = (db.clone(), lookups.clone());
            move |grid: &ResultGrid, row, col, place| {
                let kind = super::grid::value_kind(dialect, grid.type_of(col), grid.original(row, col));
                let lookup = grid.columns.get(col).and_then(|name| {
                    let fk = lookups.borrow().iter().find(|fk| fk.columns.len() == 1 && fk.columns[0] == *name).cloned()?;
                    let lookup = Lookup { db: db.clone(), table: fk.ref_table, column: fk.ref_columns.first()?.clone() };
                    Some(vec![Choice::Lookup(Rc::new(lookup)), Choice::Separator])
                });
                match (place, kind, lookup) {
                    (_, _, Some(lookup)) => [lookup, super::grid::value_choices(dialect, kind)].concat(),
                    (MenuIn::Grid, None | Some(TypeKind::Text | TypeKind::Binary), None) => vec![],
                    _ => super::grid::value_choices(dialect, kind),
                }
            }
        });
        let weak = cx.entity().downgrade();
        let new_row: NewRowHandler = Rc::new(move |window, cx| {
            weak.update(cx, |tab, cx| tab.insert_row(window, cx)).ok();
        });
        let data = cx.new(|cx| {
            let state = TableState::new(
                ResultGrid::new()
                    .with_server_sort(sort)
                    .with_follow(follow)
                    .with_choices(menus)
                    .with_new_row(new_row),
                window,
                cx,
            )
            .col_movable(false)
            .cell_selectable(true);
            let state = super::grid::follow_row_numbers(state, cx);
            super::grid::pick_rows(state, cx)
        });
        let structure = cx.new(|cx| StructureView::new(db.clone(), table.clone(), window, cx));
        let dialect = db.dialect();
        let filter = cx.new(|cx| FilterBar::new(dialect, window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&filter, window, |this, _, event: &FilterBarEvent, window, cx| {
                match event {
                    FilterBarEvent::Apply => this.apply_filter(window, cx),
                }
            }),
            cx.subscribe_in(&data, window, |_, data, event: &TableEvent, window, cx| {
                match event {
                    TableEvent::DoubleClickedCell(row, col) => {
                        let (row, col) = (*row, *col);
                        data.update(cx, |state, cx| {
                            let col = state.delegate().data_col(col);
                            state.delegate_mut().begin_edit(row, col, window, cx)
                        });
                    }
                    // The right panel follows the selection.
                    TableEvent::SelectCell(..) | TableEvent::SelectRow(_) => cx.notify(),
                    _ => {}
                }
            }),
            // Pending changes live in the grid; redraw the footer with them.
            cx.observe(&data, |_, _, cx| cx.notify()),
            cx.subscribe(&structure, |this, _, event: &StructureEvent, cx| match event {
                StructureEvent::Changed => this.load(true, cx),
                StructureEvent::OpenSql { title, sql } => {
                    cx.emit(TableTabEvent::OpenSql { title: title.clone(), sql: sql.clone() })
                }
            }),
        ];
        let mut this = Self {
            db,
            guard,
            table,
            focus_handle: cx.focus_handle(),
            mode: Mode::Data,
            data_view: super::grid::GridView::new(data.clone(), window, cx),
            data,
            structure,
            columns: vec![],
            foreign_keys: vec![],
            lookups,
            filter,
            applied_filter: None,
            order: None,
            page: 0,
            total: None,
            estimated: false,
            counting: false,
            total_for: None,
            count_pending: false,
            count_seq: 0,
            shown: 0,
            elapsed: None,
            error: None,
            reload_spin: Default::default(),
            inspector: Inspector::default(),
            page_size: AppState::settings(cx).page_size,
            load_seq: 0,
            unloaded: !load_now,
            _subscriptions: subscriptions,
        };
        if load_now {
            this.load(true, cx);
        }
        this
    }

    fn editable(&self) -> bool {
        self.table.kind == TableKind::Table && self.db.can_edit()
    }

    pub(super) fn has_changes(&self, cx: &App) -> bool {
        self.data.read(cx).delegate().has_changes()
    }

    /// Run `then` now, or after the user agrees to drop pending changes.
    fn confirm_discard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if !self.has_changes(cx) {
            then(self, window, cx);
            return;
        }
        let count = self
            .data
            .read(cx)
            .delegate()
            .changes
            .as_ref()
            .map(|c| c.len())
            .unwrap_or(0);
        let weak = cx.entity().downgrade();
        let then = Rc::new(RefCell::new(Some(then)));
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            let then = then.clone();
            alert
                .confirm()
                .title("Discard changes?")
                .description(format!(
                    "{count} pending change{} will be lost.",
                    if count == 1 { "" } else { "s" }
                ))
                .ok_text("Discard")
                .on_ok(move |_, window, cx| {
                    if let Some(then) = then.borrow_mut().take() {
                        weak.update(cx, |tab, cx| then(tab, window, cx)).ok();
                    }
                    true
                })
        });
    }

    fn apply_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(window, cx, |this, _, cx| {
            this.applied_filter = this.filter.read(cx).condition(cx);
            this.page = 0;
            this.load(false, cx);
        });
    }

    pub(super) fn sort(&mut self, order: Option<(usize, bool)>, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(window, cx, move |this, _, cx| {
            let columns = &this.data.read(cx).delegate().columns;
            this.order = order.and_then(|(col, asc)| Some((columns.get(col)?.clone(), asc)));
            this.data.update(cx, |state, cx| {
                state.delegate_mut().sort = order;
                cx.notify();
            });
            this.page = 0;
            this.load(false, cx);
        });
    }

    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(window, cx, |this, _, cx| {
            this.reload_spin.start(cx);
            this.load(true, cx);
        });
    }

    fn go_to_page(&mut self, page: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(window, cx, move |this, _, cx| {
            this.page = page;
            this.load(false, cx);
        });
    }

    /// Hold `size` rows a page in this tab, from the page with the first
    /// row shown.
    fn set_page_size(&mut self, size: usize, window: &mut Window, cx: &mut Context<Self>) {
        if size == self.page_size {
            return;
        }
        self.confirm_discard(window, cx, move |this, _, cx| {
            let first = this.page * this.page_size;
            this.page_size = size;
            this.page = first / size;
            this.load(false, cx);
        });
    }

    /// How many rows a page holds, for this tab only: Preferences → Table
    /// sets the number a tab starts with.
    fn page_size_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let size = self.page_size;
        let default = AppState::settings(cx).page_size;
        let tab = cx.entity().downgrade();
        Button::new("page-size")
            .ghost()
            .xsmall()
            .label(format!("Limit {}", super::structure_view::grouped(size as u64)))
            .dropdown_caret(true)
            .tooltip("Rows a page holds, in this tab")
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let mut sizes = vec![50, 100, 300, 500, 1_000, 5_000, 10_000];
                for n in [default, size] {
                    if !sizes.contains(&n) {
                        sizes.push(n);
                    }
                }
                sizes.sort_unstable();
                let mut menu = menu.label("Rows per page");
                for n in sizes {
                    let mut label = super::structure_view::grouped(n as u64);
                    if n == default {
                        label.push_str(" (default)");
                    }
                    let tab = tab.clone();
                    let pick = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        tab.update(cx, |tab, cx| tab.set_page_size(n, window, cx)).ok();
                    };
                    menu = menu.item(PopupMenuItem::new(label).checked(n == size).on_click(pick));
                }
                menu
            })
    }

    /// Fetch a page (and the column definitions when `with_columns`).
    /// Read the page shown, with the columns when `with_columns` (or not
    /// read yet). The rows show as soon as they arrive: the count follows
    /// them, once for each filter, and the rest of the structure waits for
    /// Structure to be shown.
    fn load(&mut self, with_columns: bool, cx: &mut Context<Self>) {
        self.error = None;
        self.data.update(cx, |state, cx| {
            state.delegate_mut().loading = true;
            cx.notify();
        });
        let db = self.db.clone();
        let table = self.table.clone();
        let filter = self.applied_filter.clone();
        let order = self.order.clone();
        let page_size = self.page_size;
        let offset = self.page * page_size;
        let with_columns = with_columns || self.columns.is_empty();
        if with_columns {
            let shown = self.mode == Mode::Structure;
            self.structure.update(cx, |view, cx| view.invalidate(shown, cx));
        }
        // A reload, or rows under another filter: count them again.
        if with_columns || self.total_for.as_ref() != Some(&self.applied_filter) {
            self.total = None;
            self.estimated = false;
            self.counting = false;
            self.count_seq += 1;
            self.total_for = Some(self.applied_filter.clone());
            self.count_pending = true;
        }
        self.load_seq += 1;
        let seq = self.load_seq;
        let task = cx.background_spawn(async move {
            let columns = match with_columns {
                true => Some((db.columns(&table)?, db.foreign_keys(&table)?)),
                false => None,
            };
            let order = order.as_ref().map(|(c, asc)| (c.as_str(), *asc));
            let page = db.page(&table, filter.as_deref(), order, page_size, offset)?;
            anyhow::Ok((columns, page))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.load_seq != seq {
                    return;
                }
                match result {
                    Ok((columns, page)) => {
                        if let Some((columns, foreign_keys)) = columns {
                            this.columns = columns;
                            this.foreign_keys = foreign_keys.clone();
                            *this.lookups.borrow_mut() = foreign_keys;
                            let names = this.columns.iter().map(|c| c.name.clone()).collect();
                            this.filter.update(cx, |bar, cx| bar.set_columns(names, cx));
                        }
                        this.shown = page.rows.len();
                        this.elapsed = Some(page.elapsed);
                        let editable = this.editable();
                        this.data.update(cx, |state, cx| {
                            let grid = state.delegate_mut();
                            grid.column_types =
                                this.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect();
                            grid.set_result(page, editable);
                            // Numbered from the page's first row.
                            grid.first_row = this.page * this.page_size;
                            grid.empty = if this.applied_filter.is_some() {
                                "No rows match the filter"
                            } else {
                                "No rows"
                            };
                            // Mark the columns that hold a foreign key.
                            grid.foreign = grid
                                .columns
                                .iter()
                                .enumerate()
                                .filter(|(_, name)| {
                                    this.foreign_keys.iter().any(|fk| fk.columns.contains(name))
                                })
                                .map(|(ix, _)| ix)
                                .collect();
                            state.refresh(cx);
                            cx.notify();
                        });
                        if std::mem::take(&mut this.count_pending) {
                            this.count(cx);
                        }
                    }
                    Err(err) => {
                        this.error = Some(format!("{}", super::error_text(&err)).into());
                        this.data.update(cx, |state, cx| {
                            state.delegate_mut().loading = false;
                            cx.notify();
                        });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// How many rows the table holds under the filter: the engine's
    /// estimate for a big table (Preferences → Table; counting it reads
    /// every row), else a count.
    fn count(&mut self, cx: &mut Context<Self>) {
        let (db, table, filter) = (self.db.clone(), self.table.clone(), self.applied_filter.clone());
        let estimate_over = AppState::settings(cx).estimate_rows_over;
        let seq = self.count_seq;
        let task = cx.background_spawn(async move {
            let estimate = match (&filter, estimate_over) {
                (None, over) if over > 0 => db.estimated_rows(&table).ok().flatten().filter(|n| *n > over),
                _ => None,
            };
            match estimate {
                Some(rows) => Some((rows, true)),
                None => db.count(&table, filter.as_deref()).ok().map(|rows| (rows, false)),
            }
        });
        cx.spawn(async move |this, cx| {
            let total = task.await;
            this.update(cx, |this, cx| {
                if this.count_seq != seq {
                    return;
                }
                this.total = total.map(|(rows, _)| rows);
                this.estimated = total.is_some_and(|(_, estimated)| estimated);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Follow the foreign key in column `col` of `row` to the rows it
    /// references.
    pub(super) fn follow(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<Self>) {
        let grid = self.data.read(cx).delegate();
        let Some(name) = grid.columns.get(col) else {
            return;
        };
        let Some(fk) = self.foreign_keys.iter().find(|fk| fk.columns.contains(name)) else {
            return;
        };
        let dialect = self.db.dialect();
        let mut parts = Vec::new();
        for (column, ref_column) in fk.columns.iter().zip(&fk.ref_columns) {
            let Some(ix) = grid.columns.iter().position(|c| c == column) else {
                return;
            };
            match grid.current(row, ix) {
                Some(Value::Null) | None => return,
                Some(value) => parts.push(format!(
                    "{} = {}",
                    dialect.quote_ident(ref_column),
                    dialect.literal(&value)
                )),
            }
        }
        cx.emit(TableTabEvent::OpenFiltered {
            table: fk.ref_table.clone(),
            condition: parts.join(" AND "),
        });
    }

    /// A quick filter on the selected cell (a cell's menu selects it): rows
    /// with its value (`IS NULL` for NULL), without it, or containing it.
    fn quick_filter(&mut self, op: Operator, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.data.read(cx);
        let Some((row, col)) = state.data_cell() else {
            return;
        };
        let grid = state.delegate();
        let (Some(column), Some(value)) = (grid.columns.get(col).cloned(), grid.current(row, col)) else {
            return;
        };
        let (op, text) = match (op, &value) {
            (Operator::Eq, Value::Null) => (Operator::IsNull, String::new()),
            (_, Value::Null) => (Operator::IsNotNull, String::new()),
            (op, value) => (op, value.to_string()),
        };
        self.filter.update(cx, |bar, cx| bar.add_filter(&column, op, &text, window, cx));
        self.apply_filter(window, cx);
    }

    /// Show the rows matching `condition`, replacing the current filter.
    pub fn show_filtered(&mut self, condition: String, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(window, cx, move |this, window, cx| {
            this.filter
                .update(cx, |bar, cx| bar.set_raw(&condition, window, cx));
            this.applied_filter = Some(condition);
            this.mode = Mode::Data;
            this.page = 0;
            this.load(false, cx);
        });
    }

    pub fn show_structure(&mut self, cx: &mut Context<Self>) {
        self.mode = Mode::Structure;
        self.structure.update(cx, |view, cx| view.ensure_loaded(cx));
        cx.notify();
    }

    /// Structure, at the section named (debug scripts).
    pub(super) fn show_section(&mut self, name: &str, cx: &mut Context<Self>) {
        self.show_structure(cx);
        self.structure.update(cx, |view, cx| view.show_section(name, cx));
    }

    /// The export dialog (it offers every row of the table).
    pub fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        export::open_dialog(self.export_source(None, cx), window, cx);
    }

    pub fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.import_csv(window, cx);
    }

    fn add_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = Mode::Data;
        // Start on the column of the selected cell, as TablePlus does.
        let column = self
            .target_cell(cx)
            .and_then(|(_, col)| self.data.read(cx).delegate().columns.get(col).cloned());
        self.filter
            .update(cx, |bar, cx| bar.add_row(column.as_deref(), window, cx));
        cx.notify();
    }

    fn primary_key(&self) -> Vec<String> {
        self.columns
            .iter()
            .filter(|c| c.primary_key)
            .map(|c| c.name.clone())
            .collect()
    }

    /// The statements committing would run, or why it can't.
    pub(super) fn pending_statements(&self, cx: &App) -> Result<Vec<String>, String> {
        self.with_changes(cx, |changes, target| changes.statements(target).map_err(|e| e.to_string()))
            .unwrap_or(Ok(vec![]))
    }

    /// Each pending change to the data, with the statements it makes.
    pub(super) fn pending_changes(&self, cx: &App) -> Vec<(Pending, Result<Vec<String>, String>)> {
        self.with_changes(cx, |changes, target| {
            changes
                .pending()
                .into_iter()
                .map(|change| (change, changes.statements_for(change, target).map_err(|e| e.to_string())))
                .collect()
        })
        .unwrap_or_default()
    }

    /// How many rows have pending changes.
    pub(super) fn data_changes(&self, cx: &App) -> usize {
        self.data.read(cx).delegate().changes.as_ref().map_or(0, |c| c.len())
    }

    /// Leave one change out of the commit.
    pub(super) fn revert_change(&mut self, change: Pending, cx: &mut Context<Self>) {
        self.data.update(cx, |state, cx| {
            if let Some(changes) = &mut state.delegate_mut().changes {
                changes.revert(change);
            }
            state.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    /// End the cell being typed in, so what's typed counts.
    pub(super) fn finish_edit(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |state, cx| {
            state.delegate_mut().commit_edit(cx);
            cx.notify();
        });
    }

    /// Changes committed with others (the toolbar's Commit): drop them and
    /// show the table as it now is.
    pub(super) fn committed(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |state, cx| {
            if let Some(changes) = &mut state.delegate_mut().changes {
                changes.clear();
            }
            cx.notify();
        });
        self.error = None;
        self.total_for = None;
        self.load(false, cx);
    }

    pub(super) fn has_no_key(&self) -> bool {
        self.primary_key().is_empty()
    }

    pub(super) fn dialect(&self) -> Dialect {
        self.db.dialect()
    }

    /// Run `f` with the pending changes and what they apply to.
    fn with_changes<R>(&self, cx: &App, f: impl FnOnce(&ChangeSet, &Target) -> R) -> Option<R> {
        let grid = self.data.read(cx).delegate();
        let changes = grid.changes.as_ref()?;
        let primary_key = self.primary_key();
        let types: Vec<String> = grid
            .columns
            .iter()
            .map(|name| {
                self.columns
                    .iter()
                    .find(|c| &c.name == name)
                    .map(|c| c.data_type.clone())
                    .unwrap_or_default()
            })
            .collect();
        let target = Target {
            dialect: self.db.dialect(),
            table: &self.table,
            columns: &grid.columns,
            primary_key: &primary_key,
            rows: &grid.rows,
            types: &types,
        };
        Some(f(changes, &target))
    }

    /// ⌘S in the structure applies its changes. The data's go with every
    /// other open table's, from the toolbar: the workspace takes it.
    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Data => cx.propagate(),
            Mode::Structure => self.structure.update(cx, |view, cx| view.commit(window, cx)),
        }
    }

    /// As [`Self::commit`]: the structure's own, else every table's.
    fn discard(&mut self, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Data => cx.propagate(),
            Mode::Structure => self.structure.update(cx, |view, cx| view.discard(cx)),
        }
    }

    /// Drop the pending data changes, handing them back, with the page
    /// they were made on, so Undo can put them back.
    pub(super) fn take_changes(&mut self, cx: &mut Context<Self>) -> Option<(u64, ChangeSet)> {
        let taken = self.data.update(cx, |state, cx| {
            let grid = state.delegate_mut();
            grid.cancel_edit();
            let page = grid.generation;
            let changes = grid.changes.as_mut().filter(|c| !c.is_empty())?;
            let taken = changes.clone();
            changes.clear();
            state.refresh(cx);
            cx.notify();
            Some((page, taken))
        });
        cx.notify();
        taken
    }

    /// Put back changes [`Self::take_changes`] dropped; not once the table
    /// shows other rows, or has changes again.
    pub(super) fn restore_changes(&mut self, page: u64, changes: ChangeSet, cx: &mut Context<Self>) -> bool {
        let restored = self.data.update(cx, |state, cx| {
            let grid = state.delegate_mut();
            let fresh = grid.changes.as_ref().is_some_and(|c| c.is_empty());
            if grid.generation != page || !fresh {
                return false;
            }
            grid.changes = Some(changes);
            state.refresh(cx);
            cx.notify();
            true
        });
        cx.notify();
        restored
    }

    /// The cell an action applies to: the right-clicked one, else the selected one.
    fn target_cell(&self, cx: &App) -> Option<(usize, usize)> {
        self.data.read(cx).target_data_cell()
    }

    fn set_target(&mut self, cell: Cell, cx: &mut Context<Self>) {
        let Some((row, col)) = self.target_cell(cx) else {
            return;
        };
        self.data.update(cx, |state, cx| {
            state.delegate_mut().set_cell(row, col, cell);
            cx.notify();
        });
    }

    fn insert_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::Structure {
            self.structure.update(cx, |view, cx| view.insert(window, cx));
            return;
        }
        if !self.editable() {
            return;
        }
        // Start typing in the first column that isn't a key the database fills.
        let primary_key = self.primary_key();
        let col = self
            .data
            .read(cx)
            .delegate()
            .columns
            .iter()
            .position(|c| !primary_key.contains(c))
            .unwrap_or(0);
        let row = self.data.update(cx, |state, cx| {
            let row = state.delegate_mut().changes.as_mut()?.insert_row();
            state.refresh(cx);
            state.scroll_to_row(row, cx);
            state.select_data_cell(row, col, cx);
            Some(row)
        });
        let Some(row) = row else {
            return;
        };
        // After the table has taken focus for the new selection.
        let data = self.data.clone();
        window.defer(cx, move |window, cx| {
            data.update(cx, |state, cx| {
                state.delegate_mut().begin_edit(row, col, window, cx)
            });
        });
    }

    /// A copy of each row picked, or of the one row.
    fn duplicate_row(&mut self, cx: &mut Context<Self>) {
        let rows = self.data.read(cx).target_rows();
        let primary_key = self.primary_key();
        self.data.update(cx, |state, cx| {
            let grid = state.delegate_mut();
            let mut new_row = None;
            for row in rows {
                // Keys are left to their defaults so the copy gets a new one.
                let cells: Vec<Cell> = (0..grid.columns.len())
                    .map(|col| {
                        if primary_key.contains(&grid.columns[col]) {
                            Cell::Default
                        } else {
                            grid.current(row, col).map(Cell::Value).unwrap_or(Cell::Default)
                        }
                    })
                    .collect();
                let Some(changes) = &mut grid.changes else {
                    return;
                };
                new_row = Some(changes.insert_values(cells));
            }
            let Some(new_row) = new_row else {
                return;
            };
            grid.unpick();
            state.refresh(cx);
            state.scroll_to_row(new_row, cx);
            state.set_selected_row(new_row, cx);
        });
    }

    fn delete_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::Structure {
            self.structure.update(cx, |view, cx| view.delete(window, cx));
            return;
        }
        let rows = self.data.read(cx).target_rows();
        if rows.is_empty() {
            return;
        }
        self.data.update(cx, |state, cx| {
            let grid = state.delegate_mut();
            if let Some(changes) = &mut grid.changes {
                // From the last: a new row deleted takes its place away.
                for &row in rows.iter().rev() {
                    changes.delete(row);
                }
            }
            // Shown struck through, not picked.
            grid.unpick();
            state.refresh(cx);
            cx.notify();
        });
    }

    fn export_source(&self, rows: Option<Vec<usize>>, cx: &App) -> ExportSource {
        let grid = self.data.read(cx).delegate();
        let rows = rows.unwrap_or_else(|| (0..grid.rows.len()).collect());
        ExportSource {
            columns: grid.columns.clone(),
            rows: grid.current_rows(rows),
            table: Some(self.table.clone()),
            dialect: self.db.dialect(),
            name: self.table.name.clone(),
            whole: Some(WholeTable {
                db: self.db.clone(),
                table: self.table.clone(),
                filter: self.applied_filter.clone(),
                order: self.order.clone(),
                total: self.total.filter(|_| !self.estimated),
            }),
        }
    }

    /// ⌘V: the clipboard's text into the cell right-clicked or selected, or
    /// from it as a block (see [`ResultGrid::paste`]); into a selected row
    /// from its first cell.
    fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text, window, cx);
        }
    }

    /// Paste `text` as ⌘V does (debug scripts pass it straight in).
    pub(super) fn paste_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Data || !self.editable() {
            return;
        }
        let state = self.data.read(cx);
        let target = state
            .target_data_cell()
            .or_else(|| state.selected_row().map(|row| (row, state.delegate().data_col(0))));
        let Some((row, col)) = target else {
            return;
        };
        let changed = self.data.update(cx, |state, cx| {
            let changed = state.delegate_mut().paste(row, col, text);
            if changed > 0 {
                state.refresh(cx);
                cx.notify();
            }
            changed
        });
        // A block may reach past what shows; say how much it changed.
        if changed > 1 {
            window.push_toast(Toast::info(format!("Pasted into {changed} cells")), cx);
        }
    }

    fn copy_rows(&mut self, format: Format, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.data.read(cx).target_rows();
        if rows.is_empty() {
            return;
        }
        let source = self.export_source(Some(rows), cx);
        export::copy(&source, format, window, cx);
    }

    /// Which columns the grid shows: a menu of them, checked when shown.
    fn columns_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hidden = self.data.read(cx).delegate().hidden_count();
        let data = self.data.downgrade();
        Button::new("columns")
            .ghost()
            .small()
            .icon(IconName::EyeOff)
            .when(hidden > 0, |button| button.label(format!("{hidden} hidden")))
            .tooltip("Show or hide columns")
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let Some(state) = data.upgrade() else {
                    return menu;
                };
                let grid = state.read(cx).delegate();
                let columns: Vec<(String, bool)> =
                    grid.columns.iter().map(|name| (name.clone(), grid.is_hidden(name))).collect();
                let any_hidden = grid.hidden_count() > 0;
                let change = |change: Box<dyn Fn(&mut ResultGrid)>| {
                    let state = state.downgrade();
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        state
                            .update(cx, |state, cx| {
                                change(state.delegate_mut());
                                state.clear_selection(cx);
                                state.refresh(cx);
                            })
                            .ok();
                    }
                };
                let mut menu = menu.scrollable(true).max_h(px(420.)).min_w(px(200.));
                if any_hidden {
                    menu = menu
                        .item(PopupMenuItem::new("Show All Columns").on_click(change(Box::new(|grid| grid.show_all()))))
                        .separator();
                }
                for (name, hidden) in columns {
                    let toggle = {
                        let name = name.clone();
                        change(Box::new(move |grid| grid.set_hidden(&name, !hidden)))
                    };
                    menu = menu.item(PopupMenuItem::new(name).checked(!hidden).on_click(toggle));
                }
                menu
            })
    }

    /// Count every row of a table whose total is an estimate.
    fn count_rows(&mut self, cx: &mut Context<Self>) {
        let (db, table, filter) = (self.db.clone(), self.table.clone(), self.applied_filter.clone());
        self.count_seq += 1;
        let seq = self.count_seq;
        self.counting = true;
        cx.notify();
        let task = cx.background_spawn(async move { db.count(&table, filter.as_deref()) });
        cx.spawn(async move |this, cx| {
            let counted = task.await;
            this.update(cx, |this, cx| {
                // Filtered or reloaded meanwhile: that count says how many.
                if this.count_seq != seq {
                    return;
                }
                this.counting = false;
                match counted {
                    Ok(rows) => {
                        this.total = Some(rows);
                        this.estimated = false;
                    }
                    Err(err) => this.error = Some(format!("Counting failed: {}", super::error_text(&err)).into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let page_size = self.page_size;
        let first = self.page * page_size;
        // "Rows 1–300 of 5000"; "5 rows" when they all fit; never "of 0".
        let all = first == 0 && !self.estimated && self.total.is_some_and(|t| t as usize == self.shown);
        let range = match self.shown {
            0 => "No rows".to_string(),
            1 if all => "1 row".to_string(),
            n if all => format!("{n} rows"),
            n => format!("Rows {}–{}", first + 1, first + n),
        };
        let total = self
            .total
            .filter(|&t| t > 0 && !all)
            .map(|t| match (self.estimated, self.counting) {
                (true, true) => format!(" of about {t}, counting…"),
                (true, false) => format!(" of about {t}"),
                _ => format!(" of {t}"),
            })
            .unwrap_or_default();
        // An estimate can be off by a page or more.
        let page_count = self
            .total
            .filter(|_| !self.estimated)
            .map(|total| (total as usize).div_ceil(page_size).max(1));
        let has_prev = self.page > 0;
        let has_next = page_count
            .map(|count| self.page + 1 < count)
            .unwrap_or(self.shown == page_size);

        h_flex()
            .h(px(super::chrome::STRIP_HEIGHT))
            .flex_shrink_0()
            .px_2()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().title_bar)
            .child(
                TabBar::new("mode")
                    .segmented()
                    .small()
                    .child(Tab::new().label("Data"))
                    .child(Tab::new().label("Structure"))
                    .selected_index(if self.mode == Mode::Structure { 1 } else { 0 })
                    .on_click(cx.listener(|this, ix: &usize, _, cx| match ix {
                        1 => this.show_structure(cx),
                        _ => {
                            this.mode = Mode::Data;
                            cx.notify();
                        }
                    })),
            )
            .when(self.editable() && self.mode == Mode::Data, |d| {
                d.child(
                    Button::new("insert")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .tooltip_with_action("Insert row", &InsertRow, Some("TableTab"))
                        .on_click(cx.listener(|this, _, window, cx| this.insert_row(window, cx))),
                )
                .child(
                    Button::new("delete")
                        .ghost()
                        .small()
                        .icon(IconName::Minus)
                        .tooltip_with_action("Delete row", &DeleteRows, Some("TableTab"))
                        .on_click(cx.listener(|this, _, window, cx| this.delete_rows(window, cx))),
                )
            })
            .child(
                Button::new("refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .loading(self.reload_spin.turning() || self.data.read(cx).delegate().loading)
                    .loading_icon(IconName::RefreshCw)
                    .tooltip_with_action("Reload", &Reload, Some("Workspace"))
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .child(
                Button::new("export")
                    .ghost()
                    .small()
                    .icon(IconName::Download)
                    .tooltip_with_action("Export", &ExportData, Some("TableTab"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        export::open_dialog(this.export_source(None, cx), window, cx)
                    })),
            )
            .when(self.editable(), |d| {
                d.child(
                    Button::new("import")
                        .ghost()
                        .small()
                        .icon(IconName::Import)
                        .tooltip("Import CSV or JSON…")
                        .on_click(cx.listener(|this, _, window, cx| this.import_csv(window, cx))),
                )
            })
            .when(self.mode == Mode::Data, |d| d.child(self.columns_button(cx)))
            .child(
                Button::new("ask")
                    .ghost()
                    .small()
                    .icon(IconName::Sparkles)
                    .tooltip("Ask AI about this table")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let condition = this.condition(cx);
                        cx.emit(TableTabEvent::Ask { table: this.table.clone(), condition });
                    })),
            )
            .child(div().flex_1())
            .map(|d| match self.error.clone() {
                Some(error) => d.child(
                    div()
                        .id("error")
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .max_w(px(520.))
                        .tooltip(move |window, cx| Tooltip::new(error.clone()).build(window, cx))
                        .child(self.error.clone().unwrap_or_default()),
                ),
                None if self.mode == Mode::Structure => d,
                None => d.child(
                    div()
                        .id("rows")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .when(self.estimated && !self.counting, |d| {
                            d.cursor_pointer()
                                .tooltip(|window, cx| {
                                    Tooltip::new("Estimated from the table's statistics: click to count every row")
                                        .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.count_rows(cx)))
                        })
                        .child(format!(
                            "{range}{total}{}",
                            self.elapsed
                                .map(|e| format!(" · {} ms", e.as_millis()))
                                .unwrap_or_default()
                        )),
                ),
            })
            // Rows and pages are the data's: Structure shows neither.
            .when(self.mode == Mode::Data, |d| {
                d.child(self.page_size_button(cx))
                .child(
                    Button::new("prev")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronLeft)
                        .disabled(!has_prev)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let page = this.page.saturating_sub(1);
                            this.go_to_page(page, window, cx)
                        })),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(match page_count {
                            Some(count) => format!("{} / {count}", self.page + 1),
                            None => format!("{}", self.page + 1),
                        }),
                )
                .child(
                    Button::new("next")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronRight)
                        .disabled(!has_next)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let page = this.page + 1;
                            this.go_to_page(page, window, cx)
                        })),
                )
            })
    }

    /// Export to a file, skipping the dialogs (debug scripts).
    pub(super) fn export_to(&mut self, format: Format, all: bool, path: std::path::PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let source = Rc::new(self.export_source(None, cx));
        export::save_to(source, format, all, path, window, cx);
    }

    /// The filter shown, as a `WHERE` condition.
    pub fn condition(&self, cx: &App) -> Option<String> {
        self.filter.read(cx).condition(cx)
    }

    /// Imports write: what safe mode asks comes first. `go` gets whether
    /// to confirm the rows before they're written.
    fn guarded(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        go: impl Fn(&mut Self, bool, &mut Window, &mut Context<Self>) + 'static,
    ) {
        match self.guard.ask(true, cx) {
            Ask::Refuse => guard::refuse(window, cx),
            Ask::Password => {
                let weak = cx.entity().downgrade();
                self.guard.clone().unlock(None, "Continue", window, cx, move |window, cx| {
                    weak.update(cx, |tab, cx| go(tab, true, window, cx)).ok();
                });
            }
            ask => go(self, ask == Ask::Confirm, window, cx),
        }
    }

    /// The import dialog for a file, skipping the file prompt (debug scripts).
    pub(super) fn import_file(&mut self, path: std::path::PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.guarded(window, cx, move |tab, confirm, window, cx| tab.import_file_now(path.clone(), confirm, window, cx));
    }

    fn import_file_now(&mut self, path: std::path::PathBuf, confirm: bool, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let on_done: import::Done = Rc::new(move |_, cx| {
            weak.update(cx, |tab, cx| {
                tab.total_for = None;
                tab.load(false, cx)
            })
            .ok();
        });
        let (db, table) = (self.db.clone(), self.table.clone());
        import::open_file(db, table, self.columns.clone(), path, confirm, on_done, window, cx);
    }

    fn import_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.guarded(window, cx, |tab, confirm, window, cx| tab.import_csv_now(confirm, window, cx));
    }

    fn import_csv_now(&mut self, confirm: bool, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let on_done: import::Done = Rc::new(move |_, cx| {
            weak.update(cx, |tab, cx| {
                tab.total_for = None;
                tab.load(false, cx)
            })
            .ok();
        });
        let (db, table) = (self.db.clone(), self.table.clone());
        if !self.columns.is_empty() {
            import::open(db, table, self.columns.clone(), confirm, on_done, window, cx);
            return;
        }
        // Opened from the sidebar before the tab loaded: read the columns first.
        let task = cx.background_spawn({
            let (db, table) = (db.clone(), table.clone());
            async move { db.columns(&table) }
        });
        cx.spawn_in(window, async move |_, cx| {
            let columns = task.await;
            cx.update(|window, cx| match columns {
                Ok(columns) => import::open(db, table, columns, confirm, on_done, window, cx),
                Err(err) => window.push_toast(Toast::error(format!("{}", super::error_text(&err))), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Type `text` into a cell, as a pending edit (debug scripts).
    pub(super) fn set_text(&mut self, row: usize, col: usize, text: String, cx: &mut Context<Self>) {
        if self.mode == Mode::Structure {
            self.structure.update(cx, |view, cx| view.set_text(row, col, text, cx));
            return;
        }
        self.data.update(cx, |state, cx| {
            if state.delegate_mut().set_text(row, col, text) {
                state.refresh(cx);
                cx.notify();
            }
        });
    }

    /// Select `row` of the grid shown (debug scripts).
    pub(super) fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Data => self.data.update(cx, |state, cx| state.set_selected_row(row, cx)),
            Mode::Structure => self.structure.update(cx, |view, cx| view.select_row(row, cx)),
        }
    }

    /// The right panel: the selected row of data, or the selected column,
    /// index or foreign key of the structure.
    pub fn render_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.mode == Mode::Structure {
            return self.structure.update(cx, |view, cx| view.render_inspector(window, cx));
        }
        let types = self
            .data
            .read(cx)
            .delegate()
            .columns
            .iter()
            .map(|name| {
                let column = self.columns.iter().find(|c| &c.name == name);
                column.map(|c| c.data_type.clone()).unwrap_or_default()
            })
            .collect();
        let subject = Subject {
            kind: "Row",
            grid: &self.data,
            types,
        };
        self.inspector.render(Some(subject), "", window, cx)
    }
}

impl Focusable for TableTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TableTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.unloaded) {
            self.load(true, cx);
        }
        v_flex()
            .key_context("TableTab")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &Commit, window, cx| this.commit(window, cx)))
            .on_action(cx.listener(|this, _: &Discard, _, cx| this.discard(cx)))
            .on_action(cx.listener(|this, _: &InsertRow, window, cx| this.insert_row(window, cx)))
            .on_action(cx.listener(|this, _: &DuplicateRow, _, cx| this.duplicate_row(cx)))
            .on_action(cx.listener(|this, _: &DeleteRows, window, cx| this.delete_rows(window, cx)))
            .on_action(cx.listener(|this, _: &SetNull, _, cx| {
                this.set_target(Cell::Value(Value::Null), cx)
            }))
            .on_action(cx.listener(|this, _: &SetEmpty, _, cx| {
                this.set_target(Cell::Value(Value::from("")), cx)
            }))
            .on_action(cx.listener(|this, _: &SetDefault, _, cx| this.set_target(Cell::Default, cx)))
            .on_action(cx.listener(|this, _: &gpui_kit::component::input::Copy, window, cx| {
                if !super::grid::copy_cell(&this.data, cx) {
                    this.copy_rows(Format::Tsv, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &gpui_kit::component::input::Paste, window, cx| {
                this.paste(window, cx)
            }))
            .on_action(cx.listener(|this, _: &CopyRowsTsv, window, cx| {
                this.copy_rows(Format::Tsv, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CopyRowsJson, window, cx| {
                this.copy_rows(Format::Json, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CopyRowsSql, window, cx| {
                this.copy_rows(Format::SqlInsert, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExportData, window, cx| {
                export::open_dialog(this.export_source(None, cx), window, cx)
            }))
            .on_action(cx.listener(|this, _: &AddFilter, window, cx| this.add_filter(window, cx)))
            .on_action(cx.listener(|this, _: &FilterByValue, window, cx| this.quick_filter(Operator::Eq, window, cx)))
            .on_action(cx.listener(|this, _: &FilterExcludingValue, window, cx| {
                this.quick_filter(Operator::NotEq, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FilterContainingValue, window, cx| {
                this.quick_filter(Operator::Contains, window, cx)
            }))
            .when(self.mode == Mode::Data, |d| d.child(self.filter.clone()))
            .child(
                h_flex()
                    .flex_1()
                    .overflow_hidden()
                    .child(div().flex_1().h_full().overflow_hidden().map(|d| {
                        match self.mode {
                            Mode::Data => {
                                d.child(super::grid::cached(self.data_view.clone()))
                            }
                            Mode::Structure => d.child(self.structure.clone()),
                        }
                    })),
            )
            .child(self.render_footer(cx))
    }
}
