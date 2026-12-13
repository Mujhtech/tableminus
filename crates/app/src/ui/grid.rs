//! The spreadsheet grid shared by table tabs and query results.
//!
//! A grid can be read-only (query results) or editable (table data). An
//! editable grid keeps a [`ChangeSet`] of pending edits and draws them like
//! TablePlus: changed cells tinted, new rows green, deleted rows red.

use std::{collections::HashMap, rc::Rc};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, FocusableExt as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputEvent, InputState},
        v_flex,
        menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
        table::{Column, DataTable, TableDelegate, TableEvent, TableState},
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Dialect, QueryResult, SortKey, Value};
use tm_edit::{Cell, ChangeSet};

use crate::state::AppState;
use tm_schema::TypeKind;

use super::actions::{
    CancelCellEdit, NextCell, PrevCell, CopyRowsJson, CopyRowsSql, CopyRowsTsv, DeleteRows, DuplicateRow, SetDefault, SetEmpty,
    SetNull, FilterByValue, FilterContainingValue, FilterExcludingValue, LoadCellFromFile, SaveCellToFile,
};

/// One entry in a cell's menu of values.
#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    /// This value, shown as the label.
    Value(SharedString, Value),
    /// TRUE or FALSE, held as the column holds them: 1 and 0 where its
    /// values are numbers.
    Bool(bool),
    Null,
    Default,
    /// The date, the time or both as they are now, on this computer's clock.
    Now(TypeKind),
    /// Pick a date (and time) from a calendar.
    Calendar(TypeKind),
    /// Type the value in the cell.
    Manual,
    /// A foreign key: pick a row of the table it references.
    Lookup(Rc<super::lookup::Lookup>),
    /// Binary columns: a file's bytes, or the value's saved to a file.
    LoadFile,
    SaveFile,
    Separator,
}

impl Choice {
    fn label(&self) -> SharedString {
        match self {
            Choice::Value(label, _) => label.clone(),
            Choice::Bool(true) => "TRUE".into(),
            Choice::Bool(false) => "FALSE".into(),
            Choice::Null => "NULL".into(),
            Choice::Default => "DEFAULT".into(),
            Choice::Now(_) => "NOW()".into(),
            Choice::Calendar(_) => "Date Picker…".into(),
            Choice::Manual => "Manual input…".into(),
            Choice::Lookup(lookup) => format!("Choose from {}…", lookup.table.display_name()).into(),
            Choice::LoadFile => "Load from File…".into(),
            Choice::SaveFile => "Save to File…".into(),
            Choice::Separator => "".into(),
        }
    }

    /// Whether the cell holds this choice now.
    fn holds(&self, current: Option<&Value>) -> bool {
        match (self, current) {
            (Choice::Value(_, value), Some(current)) => value == current,
            (Choice::Bool(b), Some(Value::Bool(v))) => b == v,
            (Choice::Bool(b), Some(Value::Int(n))) => (*n != 0) == *b,
            (Choice::Null, Some(Value::Null)) => true,
            (Choice::Default, None) => true,
            _ => false,
        }
    }
}

/// Where a menu of values opens: from chevrons in a grid cell, or from a
/// field of the details panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuIn {
    Grid,
    Panel,
}

/// The menu of values for a cell, given the grid, row, column and where it
/// opens; none when it has no menu. Grid cells with one show chevrons at
/// their right edge, as TablePlus's do.
pub type ChoicesFn = Rc<dyn Fn(&ResultGrid, usize, usize, MenuIn) -> Vec<Choice>>;

/// The date, the time or both, as they are now on this computer's clock,
/// written as databases read them.
pub fn now_text(kind: TypeKind) -> String {
    let format = match kind {
        TypeKind::Date => "%Y-%m-%d",
        TypeKind::Time => "%H:%M:%S",
        TypeKind::DateTime | TypeKind::Bool | TypeKind::Text | TypeKind::Binary => "%Y-%m-%d %H:%M:%S",
    };
    jiff::ZonedDateTime::now().strftime(format).to_string()
}

/// What kind of value a cell holds, for its menu: the column type's kind
/// when the type is known, else the kind of value it was loaded with.
pub fn value_kind(dialect: Dialect, data_type: Option<&str>, original: Option<&Value>) -> Option<TypeKind> {
    match data_type.filter(|t| !t.is_empty()) {
        Some(data_type) => tm_schema::type_kind(dialect, data_type),
        None => match original {
            Some(Value::Bool(_)) => Some(TypeKind::Bool),
            Some(Value::Text(_)) => Some(TypeKind::Text),
            Some(Value::Blob(_)) => Some(TypeKind::Binary),
            _ => None,
        },
    }
}

/// A data cell's menu, as TablePlus has it: NULL and DEFAULT for every
/// column, EMPTY for text, NOW() for dates and times, TRUE and FALSE for
/// booleans, and a file's bytes for binary columns. Engines without column
/// defaults leave DEFAULT out; Redis keys get no menu.
pub fn value_choices(dialect: Dialect, kind: Option<TypeKind>) -> Vec<Choice> {
    if dialect == Dialect::Redis {
        return vec![];
    }
    let mut common = vec![Choice::Null];
    if !matches!(dialect, Dialect::Mongo | Dialect::Cassandra) {
        common.push(Choice::Default);
    }
    match kind {
        Some(TypeKind::Bool) => [vec![Choice::Bool(true), Choice::Bool(false), Choice::Separator], common].concat(),
        Some(kind @ (TypeKind::Date | TypeKind::Time | TypeKind::DateTime)) => {
            let calendar = if kind == TypeKind::Time { vec![] } else { vec![Choice::Calendar(kind)] };
            [common, vec![Choice::Separator, Choice::Now(kind), Choice::Separator], calendar, vec![Choice::Manual]]
                .concat()
        }
        Some(TypeKind::Text) => [common, vec![Choice::Separator, Choice::Value("EMPTY".into(), Value::from(""))]].concat(),
        Some(TypeKind::Binary) => [common, vec![Choice::Separator, Choice::LoadFile, Choice::SaveFile]].concat(),
        None => common,
    }
}

/// A dropdown of `choices`, ticking the one `current` holds; `pick` runs
/// with the one clicked. The value is looked at now, not kept: it may be a
/// large document.
pub fn choices_menu(
    choices: Vec<Choice>,
    current: Option<&Value>,
    pick: impl Fn(&Choice, &mut Window, &mut App) + 'static,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    let pick = Rc::new(pick);
    let held: Vec<bool> = choices.iter().map(|choice| choice.holds(current)).collect();
    move |menu, _, _| {
        choices.iter().zip(&held).fold(menu, |menu, (choice, &held)| {
            if *choice == Choice::Separator {
                return menu.separator();
            }
            let (pick, choice_) = (pick.clone(), choice.clone());
            menu.item(
                PopupMenuItem::new(choice.label())
                    .checked(held)
                    .on_click(move |_, window, cx| pick(&choice_, window, cx)),
            )
        })
    }
}

/// Called when a column header asks for a sort the server should do.
/// `None` clears the sort.
pub type SortHandler = Rc<dyn Fn(Option<(usize, bool)>, &mut Window, &mut App)>;

struct EditingCell {
    row: usize,
    col: usize,
    input: Entity<InputState>,
    _subscription: Subscription,
}

pub struct ResultGrid {
    pub columns: Vec<String>,
    /// Rows as loaded (and, for client-side sorting, in display order).
    pub rows: Vec<Vec<Value>>,
    /// Where each row was loaded, once a client-side sort has moved them,
    /// so the sort can be undone without keeping a second copy of the rows.
    load_order: Vec<usize>,
    widths: Vec<Pixels>,
    /// Columns the user hid, by name, so they stay hidden as the rows
    /// reload; the table counts only `shown` columns.
    hidden: std::collections::HashSet<String>,
    /// The columns drawn, as indexes into `columns`, in order.
    shown: Vec<usize>,
    pub loading: bool,
    /// `Some` when the grid is editable.
    pub changes: Option<ChangeSet>,
    editing: Option<EditingCell>,
    /// Set for table data: sorting runs `ORDER BY` on the server.
    server_sort: Option<SortHandler>,
    /// The column the rows are sorted by, ascending or not. The grid draws
    /// its own sort arrows, on that column only, as TablePlus does.
    pub sort: Option<(usize, bool)>,
    /// Counts the results shown, so a view of row 3 knows when row 3 is
    /// another row.
    pub generation: u64,
    /// Columns that hold a foreign key; their cells get a "follow" arrow.
    pub foreign: std::collections::HashSet<usize>,
    follow: Option<FollowHandler>,
    /// Said in place of rows when there are none.
    pub empty: &'static str,
    choices: Option<ChoicesFn>,
    /// Column types by column name, when known; menus of values follow them.
    pub column_types: HashMap<String, String>,
    /// New rows go untinted, where every row is new (the New Table dialog).
    pub quiet_inserts: bool,
    /// Rows of a grid that isn't edited drawn as pending: dropped (by load
    /// position) and, from `added_from` on, added. The structure's indexes,
    /// keys and checks wait so for the toolbar's Commit.
    pub struck_rows: Vec<usize>,
    pub added_from: Option<usize>,
    /// Rows changed in place (by load position), drawn as edited.
    pub edited_rows: Vec<usize>,
    /// Adds a row; double-clicking the empty space below the last row (or
    /// an empty grid) calls it, as in TablePlus.
    new_row: Option<NewRowHandler>,
    /// The row under the pointer. Only its cells build the buttons that
    /// open their menus of values (the chevrons show on that row alone);
    /// the other rows keep the room.
    hovered_row: Option<usize>,
    /// The cell whose menu of values opened last: its button stays built,
    /// so the menu stays open as the pointer leaves the row for it.
    menu_cell: Rc<std::cell::Cell<Option<(usize, usize)>>>,
    /// Rows are numbered in a column of their own, the table's first, in
    /// place of the row header (see [`follow_row_numbers`]).
    numbers: bool,
    /// The number before the first row's: a table page's offset.
    pub first_row: usize,
    /// Rows picked together by ⌘- and ⇧-clicks (see [`pick_rows`]); empty
    /// while one row or cell is selected the table's own way.
    picked: std::collections::BTreeSet<usize>,
    /// The picked row the table holds as its selected one, the row clicked
    /// last: the table moving its selection anywhere else ends the group.
    picked_at: Option<usize>,
    /// Where a ⇧-click's range starts: the row clicked last.
    anchor: Option<usize>,
}

/// Number a grid's rows while Preferences → Table say so, and follow them
/// as they change.
pub fn follow_row_numbers(
    mut state: TableState<ResultGrid>,
    cx: &mut Context<TableState<ResultGrid>>,
) -> TableState<ResultGrid> {
    fn apply(state: &mut TableState<ResultGrid>, cx: &mut Context<TableState<ResultGrid>>) {
        let on = AppState::settings(cx).row_numbers;
        if state.delegate().numbers != on {
            state.delegate_mut().numbers = on;
            // The numbers select rows, as the narrow header otherwise does.
            state.row_header = !on;
            state.clear_selection(cx);
            state.refresh(cx);
            cx.notify();
        }
    }
    apply(&mut state, cx);
    cx.observe_global::<AppState>(apply).detach();
    state
}

/// Let ⌘-clicks pick rows one by one and ⇧-clicks a run of them, as in
/// TablePlus. A plain click, or the keys moving the selection, starts again.
pub fn pick_rows(state: TableState<ResultGrid>, cx: &mut Context<TableState<ResultGrid>>) -> TableState<ResultGrid> {
    cx.subscribe_self(|state: &mut TableState<ResultGrid>, event: &TableEvent, cx| {
        let grid = state.delegate_mut();
        let ends = match event {
            TableEvent::SelectRow(row) => grid.picked_at != Some(*row),
            TableEvent::SelectCell(..) | TableEvent::SelectColumn(_) | TableEvent::ClearSelection => true,
            _ => false,
        };
        if ends && grid.unpick() {
            cx.notify();
        }
    })
    .detach();
    state
}

/// Called with `(row, col)` when the arrow on a foreign-key cell is clicked.
pub type FollowHandler = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;

/// Adds a row to an editable grid (see [`ResultGrid::with_new_row`]).
pub type NewRowHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Sort `rows` by a column, ascending or not, or with `None` put them back
/// in load order: each row carries its load position in `load_order`
/// (filled on the first sort), so no copy of the rows is kept. Each value
/// is read for sorting once (see [`SortKey`]), not at every comparison.
fn sort_rows(rows: &mut Vec<Vec<Value>>, load_order: &mut Vec<usize>, order: Option<(usize, bool)>) {
    if load_order.len() != rows.len() {
        *load_order = (0..rows.len()).collect();
    }
    // Where each row goes: the position of the row that takes each place.
    let mut moves: Vec<usize> = (0..rows.len()).collect();
    match order {
        Some((col, ascending)) => {
            let keys: Vec<SortKey> = rows.iter().map(|row| SortKey::new(&row[col])).collect();
            match ascending {
                true => moves.sort_by(|&a, &b| keys[a].cmp(&keys[b])),
                false => moves.sort_by(|&a, &b| keys[b].cmp(&keys[a])),
            }
        }
        None => moves.sort_by_key(|&at| load_order[at]),
    }
    let mut taken: Vec<Option<Vec<Value>>> = std::mem::take(rows).into_iter().map(Some).collect();
    *rows = moves.iter().map(|&at| taken[at].take().unwrap_or_default()).collect();
    *load_order = moves.iter().map(|&at| load_order[at]).collect();
}

impl ResultGrid {
    pub fn new() -> Self {
        Self {
            columns: vec![],
            rows: vec![],
            load_order: vec![],
            widths: vec![],
            hidden: Default::default(),
            shown: vec![],
            loading: false,
            changes: None,
            editing: None,
            server_sort: None,
            sort: None,
            generation: 0,
            foreign: Default::default(),
            follow: None,
            empty: "No rows",
            choices: None,
            column_types: HashMap::new(),
            quiet_inserts: false,
            struck_rows: vec![],
            edited_rows: vec![],
            added_from: None,
            new_row: None,
            hovered_row: None,
            menu_cell: Default::default(),
            numbers: false,
            first_row: 0,
            picked: Default::default(),
            picked_at: None,
            anchor: None,
        }
    }

    /// Where the data's columns start in the table: after the numbers.
    fn lead(&self) -> usize {
        self.numbers as usize
    }

    /// The rows picked by ⌘- and ⇧-clicks, in order; none unless two or
    /// more are.
    pub fn picked_rows(&self) -> Vec<usize> {
        if self.picked.len() > 1 { self.picked.iter().copied().collect() } else { Vec::new() }
    }

    pub fn is_picked(&self, row: usize) -> bool {
        self.picked.len() > 1 && self.picked.contains(&row)
    }

    /// Forget the rows picked; whether there were any.
    pub fn unpick(&mut self) -> bool {
        self.picked_at = None;
        let had = !self.picked.is_empty();
        self.picked.clear();
        had
    }

    /// The table's column of row numbers.
    fn is_numbers(&self, col: usize) -> bool {
        self.numbers && col == 0
    }

    /// A row's number. Clicking it selects the row.
    fn render_number(&self, row_ix: usize, cx: &mut Context<TableState<Self>>) -> AnyElement {
        // Not the rows drawn past the last, to fill the space.
        let row = row_ix < self.rows_count(cx);
        div()
            .id(("number", row_ix))
            .size_full()
            .px_2()
            .flex()
            .items_center()
            .justify_end()
            .bg(cx.theme().tokens.table_head)
            .border_r_1()
            .border_color(cx.theme().table_row_border)
            .text_color(cx.theme().table_head_foreground)
            .when(row, |d| {
                d.child((self.first_row + row_ix + 1).to_string())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |state, _, window, cx| {
                        cx.stop_propagation();
                        state.set_selected_row(row_ix, cx);
                        state.focus_handle(cx).focus(window, cx);
                    }))
            })
            .into_any_element()
    }

    /// The numbers' column, wide enough for the last one.
    fn numbers_column(&self, cx: &App) -> Column {
        let last = self.first_row + self.rows_count(cx).max(1);
        let digits = last.to_string().len() as f32;
        Column::new("#", "")
            .width(px(16. + 8. * digits.max(2.)))
            .fixed_left()
            .resizable(false)
            .movable(false)
            .selectable(false)
            .p_0()
    }

    pub fn with_new_row(mut self, new_row: NewRowHandler) -> Self {
        self.new_row = Some(new_row);
        self
    }

    /// The handler for a double-click on empty space, while the grid can
    /// be edited.
    fn adds_rows(&self) -> Option<NewRowHandler> {
        self.new_row.clone().filter(|_| self.is_editable())
    }

    /// The column of the data the table's `col` shows (the table counts
    /// only shown columns).
    /// The numbers' column (which a cell can still be selected in, by
    /// keys) gives the first shown.
    pub fn data_col(&self, col: usize) -> usize {
        let col = col.saturating_sub(self.lead());
        self.shown.get(col).copied().unwrap_or(col)
    }

    /// Where the data's column `col` is in the table, unless hidden.
    pub fn table_col(&self, col: usize) -> Option<usize> {
        self.shown.iter().position(|&c| c == col).map(|at| at + self.lead())
    }

    pub fn hidden_count(&self) -> usize {
        self.columns.len() - self.shown.len()
    }

    pub fn is_hidden(&self, name: &str) -> bool {
        self.hidden.contains(name)
    }

    /// Hide the column `name`, or show it again. One column always shows.
    pub fn set_hidden(&mut self, name: &str, hide: bool) {
        if hide && self.shown.len() <= 1 {
            return;
        }
        if hide {
            self.hidden.insert(name.to_string());
        } else {
            self.hidden.remove(name);
        }
        self.update_shown();
    }

    pub fn show_all(&mut self) {
        self.hidden.clear();
        self.update_shown();
    }

    fn update_shown(&mut self) {
        self.shown = (0..self.columns.len()).filter(|&c| !self.hidden.contains(&self.columns[c])).collect();
        // Hiding every column a table has leaves none to click: show them.
        if self.shown.is_empty() {
            self.hidden.clear();
            self.shown = (0..self.columns.len()).collect();
        }
        if let Some(editing) = &self.editing
            && self.hidden.contains(&self.columns[editing.col])
        {
            self.editing = None;
        }
    }

    /// Set the width of the column at `col`.
    pub fn set_width(&mut self, col: usize, width: f32) {
        if let Some(w) = self.widths.get_mut(col) {
            *w = px(width);
        }
    }

    /// Widen columns to at least these widths, in order.
    pub fn min_widths(&mut self, widths: &[f32]) {
        for (width, min) in self.widths.iter_mut().zip(widths) {
            *width = (*width).max(px(*min));
        }
    }

    pub fn with_choices(mut self, choices: ChoicesFn) -> Self {
        self.choices = Some(choices);
        self
    }

    /// A cell's menu of values, opening `place`; empty when it has none.
    pub fn choices(&self, row: usize, col: usize, place: MenuIn) -> Vec<Choice> {
        let mut choices = match &self.choices {
            Some(choices) if self.changes.as_ref().is_some_and(|c| !c.is_deleted(row)) => choices(self, row, col, place),
            _ => vec![],
        };
        // Only bytes save to a file.
        if !self.has_bytes(row, col) {
            choices.retain(|c| *c != Choice::SaveFile);
        }
        choices
    }

    /// Whether the cell holds bytes now.
    pub fn has_bytes(&self, row: usize, col: usize) -> bool {
        matches!(self.current_ref(row, col), Some(Value::Blob(_)))
    }

    /// Whether the cell's column holds bytes, by its type or its value.
    pub fn takes_bytes(&self, row: usize, col: usize) -> bool {
        self.has_bytes(row, col) || self.type_of(col).is_some_and(tm_schema::is_binary)
    }

    /// The cell a binary action is for: `col` when `test` says so, else
    /// the first of the row's that does.
    fn binary_cell(&self, row: usize, col: usize, test: impl Fn(&Self, usize, usize) -> bool) -> Option<usize> {
        if test(self, row, col) {
            return Some(col);
        }
        (0..self.columns.len()).find(|&col| test(self, row, col))
    }

    /// The type of the column at `col`, when known.
    pub fn type_of(&self, col: usize) -> Option<&str> {
        let name = self.columns.get(col)?;
        self.column_types.get(name).map(String::as_str)
    }

    /// The value a cell had when loaded; `None` for a new row.
    pub fn original(&self, row: usize, col: usize) -> Option<&Value> {
        self.rows.get(row).and_then(|r| r.get(col))
    }

    /// Set a cell from its menu of values.
    pub fn choose(&mut self, row: usize, col: usize, choice: &Choice) {
        let cell = match choice {
            Choice::Value(_, value) => Cell::Value(value.clone()),
            Choice::Bool(b) => match self.original(row, col) {
                Some(Value::Int(_)) => Cell::Value(Value::Int(*b as i64)),
                _ => Cell::Value(Value::Bool(*b)),
            },
            Choice::Null => Cell::Value(Value::Null),
            Choice::Default => Cell::Default,
            Choice::Now(kind) => Cell::Value(Value::Text(now_text(*kind))),
            Choice::Calendar(_)
            | Choice::Manual
            | Choice::Lookup(_)
            | Choice::LoadFile
            | Choice::SaveFile
            | Choice::Separator => return,
        };
        self.set_cell(row, col, cell);
    }

    /// The chevrons that open a cell's menu of values, when it has one.
    /// They show on the row under the pointer only, so the other rows get
    /// an empty space as wide, not a button each.
    fn choice_menu(&self, row: usize, col: usize, cx: &mut Context<TableState<Self>>) -> Option<AnyElement> {
        let choices = self.choices(row, col, MenuIn::Grid);
        if choices.is_empty() {
            return None;
        }
        if self.hovered_row != Some(row) && self.menu_cell.get() != Some((row, col)) {
            return Some(div().flex_shrink_0().size_5().into_any_element());
        }
        let grid = cx.entity().downgrade();
        let pick = choices_menu(choices, self.current_ref(row, col), move |choice, window, cx| {
            let Some(grid) = grid.upgrade() else {
                return;
            };
            if let Choice::Calendar(kind) = *choice {
                let current = grid.read(cx).delegate().current(row, col).filter(|v| !v.is_null());
                let grid = grid.downgrade();
                super::date_dialog::open(
                    kind,
                    current.map(|v| v.to_string()),
                    move |value, _, cx| {
                        grid.update(cx, |state, cx| {
                            state.select_data_cell(row, col, cx);
                            state.delegate_mut().set_cell(row, col, Cell::Value(Value::Text(value)));
                            cx.notify();
                        })
                        .ok();
                    },
                    window,
                    cx,
                );
                return;
            }
            if let Choice::Lookup(lookup) = choice {
                let grid = grid.downgrade();
                let pick = move |value: Value, _: &mut Window, cx: &mut App| {
                    grid.update(cx, |state, cx| {
                        state.select_data_cell(row, col, cx);
                        state.delegate_mut().set_cell(row, col, Cell::Value(value));
                        cx.notify();
                    })
                    .ok();
                };
                super::lookup::open(lookup.clone(), pick, window, cx);
                return;
            }
            if *choice == Choice::LoadFile {
                load_file(grid.downgrade(), row, col, window, cx);
                return;
            }
            if *choice == Choice::SaveFile {
                save_file(&grid, row, col, window, cx);
                return;
            }
            if *choice == Choice::Manual {
                // Once the menu has handed focus back.
                window.defer(cx, move |window, cx| {
                    grid.update(cx, |state, cx| {
                        state.select_data_cell(row, col, cx);
                        state.delegate_mut().begin_edit(row, col, window, cx);
                    })
                });
                return;
            }
            grid.update(cx, |state, cx| {
                state.select_data_cell(row, col, cx);
                state.delegate_mut().choose(row, col, choice);
                cx.notify();
            });
        });
        let menu_cell = self.menu_cell.clone();
        let menu = move |menu, window: &mut Window, cx: &mut Context<PopupMenu>| {
            menu_cell.set(Some((row, col)));
            pick(menu, window, cx)
        };
        let button = Button::new(("choices", row * 10_000 + col))
            .ghost()
            .xsmall()
            .compact()
            .tab_stop(false)
            .icon(Icon::new(IconName::ChevronsUpDown).text_color(cx.theme().muted_foreground))
            .dropdown_menu(menu);
        // Like the arrow: on the row under the pointer only. Its menu, once
        // open, draws apart and stays.
        let shown = div().flex_shrink_0().opacity(0.).group_hover(ROW_GROUP, |s| s.opacity(1.));
        Some(shown.child(button).into_any_element())
    }

    pub fn with_follow(mut self, handler: FollowHandler) -> Self {
        self.follow = Some(handler);
        self
    }

    pub fn with_server_sort(mut self, handler: SortHandler) -> Self {
        self.server_sort = Some(handler);
        self
    }

    /// Show a result. `editable` starts an empty change set for it.
    /// Show `result`, which the grid keeps: a large one isn't copied.
    pub fn set_result(&mut self, result: QueryResult, editable: bool) {
        // Rows from the server come back in the order asked for; anything
        // else arrives unsorted.
        if self.server_sort.is_none() || self.columns != result.columns {
            self.sort = None;
        }
        self.generation += 1;
        self.unpick();
        self.anchor = None;
        self.columns = result.columns;
        self.update_shown();
        self.rows = result.rows;
        self.load_order.clear();
        self.widths = self
            .columns
            .iter()
            .enumerate()
            .map(|(ix, name)| {
                // Size each column to its header and the first rows, within bounds.
                let longest = self
                    .rows
                    .iter()
                    .take(100)
                    .map(|row| shown_chars(&row[ix]))
                    .chain(std::iter::once(name.chars().count() + 3))
                    .max()
                    .unwrap_or(4);
                px((longest as f32 * 7.5 + 24.).clamp(64., 400.))
            })
            .collect();
        self.loading = false;
        self.editing = None;
        self.struck_rows.clear();
        self.edited_rows.clear();
        self.added_from = None;
        // Read again while a commit runs: still nothing changes till it ends.
        let frozen = self.changes.as_ref().is_some_and(ChangeSet::is_frozen);
        self.changes = editable.then(|| ChangeSet::new(self.rows.len(), self.columns.len()));
        if let Some(changes) = &mut self.changes {
            changes.freeze(frozen);
        }
        // Room for the chevrons of columns with a menu of values.
        if let Some(choices) = self.choices.clone().filter(|_| editable) {
            for col in 0..self.columns.len() {
                if !choices(self, 0, col, MenuIn::Grid).is_empty() {
                    self.widths[col] += px(22.);
                }
            }
        }
    }

    /// New rows under the same columns, read-only, for a list refreshed in
    /// place: each column keeps its width (and any the user dragged it to,
    /// as the table holds those) and the rows their sort.
    pub fn replace_rows(&mut self, rows: Vec<Vec<Value>>) {
        self.generation += 1;
        self.unpick();
        self.anchor = None;
        self.rows = rows;
        self.load_order.clear();
        self.editing = None;
        self.changes = None;
        if self.sort.is_some() {
            sort_rows(&mut self.rows, &mut self.load_order, self.sort);
        }
    }

    pub fn has_changes(&self) -> bool {
        self.changes.as_ref().is_some_and(|c| !c.is_empty())
    }

    pub fn is_editable(&self) -> bool {
        self.changes.is_some()
    }

    /// Where the row shown at `row` came in the rows as loaded, whatever
    /// they are sorted by.
    pub fn load_index(&self, row: usize) -> usize {
        self.load_order.get(row).copied().unwrap_or(row)
    }

    /// Whether clicking a header sorts. Pending edits are kept by row
    /// position, so an editable grid sorts only on the server, which
    /// reloads it.
    fn sortable(&self) -> bool {
        self.server_sort.is_some() || self.changes.is_none()
    }

    /// What a cell shows now, pending changes included. `None` is `DEFAULT`.
    pub fn current(&self, row: usize, col: usize) -> Option<Value> {
        self.current_ref(row, col).cloned()
    }

    /// [`Self::current`], not copied: cells are drawn every frame, and a
    /// value may be a large document.
    pub fn current_ref(&self, row: usize, col: usize) -> Option<&Value> {
        match self.changes.as_ref().and_then(|c| c.cell(row, col)) {
            Some(Cell::Value(value)) => Some(value),
            Some(Cell::Default) => None,
            None => self.rows.get(row).and_then(|r| r.get(col)),
        }
    }

    /// Rows as they read now, for copying. `DEFAULT` cells copy as NULL.
    pub fn current_rows(&self, rows: impl IntoIterator<Item = usize>) -> Vec<Vec<Value>> {
        rows.into_iter()
            .map(|row| {
                (0..self.columns.len())
                    .map(|col| self.current(row, col).unwrap_or(Value::Null))
                    .collect()
            })
            .collect()
    }

    /// Set a cell's pending value.
    pub fn set_cell(&mut self, row: usize, col: usize, cell: Cell) {
        let original = self.rows.get(row).and_then(|r| r.get(col)).cloned();
        if let Some(changes) = &mut self.changes {
            changes.set(row, col, cell, original.as_ref());
        }
    }

    /// Start editing a cell in place.
    pub fn begin_edit(
        &mut self,
        row: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(changes) = &self.changes else {
            return;
        };
        // Frozen while a commit runs: what's typed couldn't be kept.
        if changes.is_frozen() || changes.is_deleted(row) || col >= self.columns.len() {
            return;
        }
        let text = match self.current(row, col) {
            Some(Value::Null) | None => String::new(),
            Some(value @ Value::Blob(_)) => {
                // Binary values can't be edited as text.
                let _ = value;
                return;
            }
            Some(value) => value.to_string(),
        };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |state: &mut TableState<Self>, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    state.delegate_mut().commit_edit(cx);
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        state.focus_handle(cx).focus(window, cx);
                    }
                    cx.notify();
                }
                _ => {}
            },
        );
        self.editing = Some(EditingCell {
            row,
            col,
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Tab / Shift-Tab while editing: keep the value and edit the
    /// neighbouring cell, like a spreadsheet.
    fn move_edit(
        state: &mut TableState<Self>,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let grid = state.delegate_mut();
        let Some(editing) = grid.editing.as_ref() else {
            return;
        };
        let (row, col) = (editing.row, editing.col);
        grid.commit_edit(cx);
        // The next shown column, in the table's order.
        let at = grid.shown.iter().position(|&c| c == col).unwrap_or(0);
        let next = if forward { Some(at + 1) } else { at.checked_sub(1) };
        match next.and_then(|next| grid.shown.get(next).copied()) {
            Some(next) => {
                grid.begin_edit(row, next, window, cx);
                state.select_data_cell(row, next, cx);
            }
            None => state.focus_handle(cx).focus(window, cx),
        }
        cx.notify();
    }

    /// Keep what was typed in the cell.
    pub fn commit_edit(&mut self, cx: &mut App) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let text = editing.input.read(cx).value().to_string();
        self.set_text(editing.row, editing.col, text);
    }

    /// Set a cell from typed text; whether that changed it. Text that reads
    /// as a number stays a number when the column held numbers, so the SQL
    /// writes `42`, not `'42'`. Empty text keeps NULL as NULL and DEFAULT as
    /// DEFAULT, rather than turning either into ''.
    pub fn set_text(&mut self, row: usize, col: usize, text: String) -> bool {
        if self.changes.as_ref().is_some_and(ChangeSet::is_frozen) {
            return false;
        }
        let unchanged = match self.current(row, col) {
            None | Some(Value::Null) => text.is_empty(),
            Some(value) => value.to_string() == text,
        };
        if unchanged {
            return false;
        }
        let original = self.rows.get(row).and_then(|r| r.get(col));
        let value = match original {
            Some(Value::Int(_)) => text.trim().parse().map(Value::Int).unwrap_or(Value::Text(text)),
            Some(Value::Float(_)) => text
                .trim()
                .parse()
                .map(Value::Float)
                .unwrap_or(Value::Text(text)),
            Some(Value::Bool(_)) => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" => Value::Bool(true),
                "false" | "f" | "0" => Value::Bool(false),
                _ => Value::Text(text),
            },
            _ => Value::Text(text),
        };
        self.set_cell(row, col, Cell::Value(value));
        true
    }

    /// Paste `text` from the cell at `row`, `col`. Text with tabs fills a
    /// block from there, a line per row and a tab between cells, as a
    /// spreadsheet or Copy Row as TSV gives it; cells past the grid's edge
    /// are left out, as are deleted rows and binary values. Other text is
    /// one value, newlines and all. Returns how many cells changed.
    pub fn paste(&mut self, row: usize, col: usize, text: &str) -> usize {
        let Some(rows) = self.changes.as_ref().map(|c| c.row_count()) else {
            return 0;
        };
        let mut changed = 0;
        for (r, line) in paste_block(text).into_iter().enumerate() {
            let row = row + r;
            if row >= rows {
                break;
            }
            if self.changes.as_ref().is_some_and(|c| c.is_deleted(row)) {
                continue;
            }
            for (c, value) in line.into_iter().enumerate() {
                let col = col + c;
                if col >= self.columns.len() {
                    break;
                }
                if !matches!(self.current(row, col), Some(Value::Blob(_))) && self.set_text(row, col, value) {
                    changed += 1;
                }
            }
        }
        changed
    }

    pub fn cancel_edit(&mut self) {
        self.editing = None;
    }

    /// Sort by `col`: ascending, then descending, then back to load order.
    fn toggle_sort(state: &mut TableState<Self>, col: usize, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        let grid = state.delegate_mut();
        let order = match grid.sort {
            Some((c, true)) if c == col => Some((col, false)),
            Some((c, false)) if c == col => None,
            _ => Some((col, true)),
        };
        if let Some(handler) = grid.server_sort.clone() {
            // The owner reloads, and sets the arrow once it has (it may
            // first ask to discard pending edits).
            window.defer(cx, move |window, cx| handler(order, window, cx));
            return;
        }
        grid.sort = order;
        sort_rows(&mut grid.rows, &mut grid.load_order, order);
        // Row 3 is another row now.
        grid.generation += 1;
        grid.unpick();
        grid.anchor = None;
        cx.notify();
    }

    /// A cell's whole value as ⌘C copies it: NULL (or a pending DEFAULT)
    /// is empty, as in a TSV copy of the row.
    pub fn copy_text(&self, row: usize, col: usize) -> String {
        match self.current_ref(row, col) {
            None | Some(Value::Null) => String::new(),
            Some(value) => value.to_string(),
        }
    }

    fn cell_text(&self, row: usize, col: usize) -> (String, bool) {
        match self.current_ref(row, col) {
            None => ("DEFAULT".into(), true),
            Some(Value::Null) => ("NULL".into(), true),
            Some(Value::Text(text)) => (cell_preview(text), false),
            Some(Value::Blob(bytes)) => (super::binary::summary(bytes), false),
            Some(value) => (cell_preview(&value.to_string()), false),
        }
    }
}

/// Ask for a file and put its bytes in the data's cell.
pub fn load_file(grid: WeakEntity<TableState<ResultGrid>>, row: usize, col: usize, window: &mut Window, cx: &mut App) {
    let done = move |bytes: Vec<u8>, _: &mut Window, cx: &mut App| {
        grid.update(cx, |state, cx| {
            state.select_data_cell(row, col, cx);
            state.delegate_mut().set_cell(row, col, Cell::Value(Value::Blob(bytes)));
            state.refresh(cx);
            cx.notify();
        })
        .ok();
    };
    super::binary::load(done, window, cx);
}

/// Ask where to save the bytes in the data's cell, named for its column.
pub fn save_file(grid: &Entity<TableState<ResultGrid>>, row: usize, col: usize, window: &mut Window, cx: &mut App) {
    let grid = grid.read(cx).delegate();
    let Some(Value::Blob(bytes)) = grid.current(row, col) else {
        return;
    };
    let name = grid.columns.get(col).cloned().unwrap_or_default();
    super::binary::save(bytes, &name, window, cx);
}

/// The most of a value a cell shows: its first line, up to 300 bytes, and
/// `…` when there is more (the whole value is in the row panel). Only that
/// much is copied, however long the value.
fn cell_preview(text: &str) -> String {
    // Look for the line's end in those 300 bytes only: a document may have
    // none in a megabyte.
    let mut cut = text.len().min(300);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let line = text[..cut].split('\n').next().unwrap_or_default();
    let mut preview = line.to_string();
    if line.len() < text.len() {
        preview.push('…');
    }
    preview
}

/// How many characters of a value a column is sized for: at most 60.
fn shown_chars(value: &Value) -> usize {
    match value {
        Value::Text(text) => text.chars().take(60).count(),
        Value::Blob(bytes) => super::binary::summary(bytes).chars().count().min(60),
        value => value.to_string().chars().count().min(60),
    }
}

impl TableDelegate for ResultGrid {
    fn columns_count(&self, _: &App) -> usize {
        self.shown.len() + self.lead()
    }

    /// A quiet line of text, as Zed's empty lists have.
    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let add = self.adds_rows();
        v_flex()
            .id("empty")
            .size_full()
            .justify_center()
            .items_center()
            .gap_1()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .when(!self.loading, |d| {
                d.child(self.empty)
                    .when(add.is_some(), |d| d.child(div().text_xs().child("Double-click to add a row")))
            })
            .when_some(add, |d, add| {
                d.on_mouse_down(MouseButton::Left, move |event, window, cx| {
                    if event.click_count == 2 {
                        add(window, cx);
                    }
                })
            })
    }

    fn rows_count(&self, _: &App) -> usize {
        match &self.changes {
            Some(changes) => changes.row_count(),
            None => self.rows.len(),
        }
    }

    fn column(&self, col_ix: usize, cx: &App) -> Column {
        if self.is_numbers(col_ix) {
            return self.numbers_column(cx);
        }
        let col_ix = self.data_col(col_ix);
        Column::new(SharedString::from(col_ix.to_string()), self.columns[col_ix].clone())
            .width(self.widths.get(col_ix).copied().unwrap_or(px(120.)))
            .p_0()
    }

    /// The column's name, and an arrow when the rows are sorted by it.
    /// Clicking the header sorts: ascending, descending, then load order.
    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.is_numbers(col_ix) {
            return div().id("th-numbers").size_full().bg(cx.theme().tokens.table_head).into_any_element();
        }
        let col_ix = self.data_col(col_ix);
        let arrow = match self.sort {
            Some((col, true)) if col == col_ix => Some(IconName::SortAscending),
            Some((col, false)) if col == col_ix => Some(IconName::SortDescending),
            _ => None,
        };
        h_flex()
            .id(("th", col_ix))
            .size_full()
            .px_2()
            .gap_1()
            .justify_between()
            .child(div().overflow_hidden().text_ellipsis().child(self.columns[col_ix].clone()))
            .children(arrow.map(|icon| Icon::new(icon).xsmall().text_color(cx.theme().muted_foreground)))
            .when(self.sortable(), |th| {
                th.on_click(cx.listener(move |state, _, window, cx| {
                    // Sorting is not selecting the column.
                    cx.stop_propagation();
                    Self::toggle_sort(state, col_ix, window, cx);
                }))
            })
            .context_menu({
                let state = cx.entity().downgrade();
                let name = self.columns[col_ix].clone();
                let (any_hidden, last) = (self.hidden_count() > 0, self.shown.len() <= 1);
                move |menu, _, _| {
                    let change = |change: fn(&mut ResultGrid, &str)| {
                        let (state, name) = (state.clone(), name.clone());
                        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                            state
                                .update(cx, |state, cx| {
                                    change(state.delegate_mut(), &name);
                                    // Table columns count from the first shown.
                                    state.clear_selection(cx);
                                    state.refresh(cx);
                                })
                                .ok();
                        }
                    };
                    let copy = {
                        let name = name.clone();
                        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                            cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                        }
                    };
                    menu.item(
                        PopupMenuItem::new("Hide Column")
                            .disabled(last)
                            .on_click(change(|grid, name| grid.set_hidden(name, true))),
                    )
                    .when(any_hidden, |menu| {
                        menu.item(PopupMenuItem::new("Show All Columns").on_click(change(|grid, _| grid.show_all())))
                    })
                    .separator()
                    .item(PopupMenuItem::new("Copy Column Name").on_click(copy))
                }
            })
            .into_any_element()
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let (inserted, updated, deleted) = match &self.changes {
            Some(c) => (c.is_inserted(row_ix), c.is_updated(row_ix), c.is_deleted(row_ix)),
            None => {
                let at = self.load_index(row_ix);
                let added = self.added_from.is_some_and(|from| at >= from && row_ix < self.rows.len());
                (added, self.edited_rows.contains(&at), self.struck_rows.contains(&at))
            }
        };
        // The rows the grid draws past its last one, to fill the space.
        let filler = row_ix >= self.rows_count(cx);
        // Pending rows as Preferences colour them (yellow, as in
        // TablePlus): a new row all over, an edited one faintly (its changed
        // cells stronger), a deleted one struck through.
        let look = &crate::state::Look::get(cx).palette;
        let (inserted_bg, modified, deleted_bg) = (rgb(look.inserted), rgb(look.modified), rgb(look.deleted));
        // Picked rows look selected, as the table draws its own selected
        // one (the row clicked last); under the cells, over the stripes.
        let picked = self.is_picked(row_ix) && self.picked_at != Some(row_ix);
        let selected = if cx.theme().list.active_highlight {
            cx.theme().tokens.table_active
        } else {
            cx.theme().tokens.accent
        };
        div()
            .id(("row", row_ix))
            .group(ROW_GROUP)
            .when(!filler, |d| {
                d.capture_any_mouse_down(cx.listener(move |state, event: &MouseDownEvent, window, cx| {
                    if event.button != MouseButton::Left {
                        return;
                    }
                    let (toggle, range) = (event.modifiers.secondary(cx), event.modifiers.shift);
                    if !toggle && !range {
                        // A plain click: one row (or cell) again, and the
                        // start of the next ⇧-click's run.
                        let grid = state.delegate_mut();
                        grid.anchor = Some(row_ix);
                        if grid.unpick() {
                            cx.notify();
                        }
                        return;
                    }
                    // Neither the cell nor the row selects itself.
                    cx.stop_propagation();
                    state.pick_row(row_ix, range, cx);
                    state.focus_handle(cx).focus(window, cx);
                }))
            })
            .when(picked, |d| {
                // On the table's own background, so a striped or hovered
                // row looks like the rest.
                let tint = div().size_full().bg(selected);
                d.child(div().absolute().top_0().left_0().size_full().bg(cx.theme().table).child(tint))
            })
            // The row under the pointer shows its cells' menus of values
            // (see `choice_menu`); a grid without them needn't redraw.
            .when(self.choices.is_some(), |d| d.on_hover(cx.listener(move |state, hovered: &bool, _, cx| {
                let grid = state.delegate_mut();
                let was = grid.hovered_row;
                if *hovered {
                    grid.hovered_row = Some(row_ix);
                } else if was == Some(row_ix) {
                    grid.hovered_row = None;
                }
                if grid.hovered_row != was {
                    cx.notify();
                }
            })))
            .when(inserted && !self.quiet_inserts, |d| d.bg(inserted_bg.opacity(0.22)))
            .when(updated && !deleted, |d| d.bg(modified.opacity(0.08)))
            .when_some(self.adds_rows().filter(|_| filler), |d, add| {
                d.on_mouse_down(MouseButton::Left, move |event, window, cx| {
                    if event.click_count == 2 {
                        add(window, cx);
                    }
                })
            })
            .when(deleted, |d| {
                d.bg(deleted_bg.opacity(0.14))
                    .text_color(cx.theme().muted_foreground)
                    .line_through()
            })
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.is_numbers(col_ix) {
            return self.render_number(row_ix, cx);
        }
        let col_ix = self.data_col(col_ix);
        if let Some(editing) = &self.editing
            && editing.row == row_ix
            && editing.col == col_ix
        {
            return div()
                .size_full()
                .key_context("CellEditor")
                .on_action(cx.listener(|state, _: &CancelCellEdit, window, cx| {
                    state.delegate_mut().cancel_edit();
                    state.focus_handle(cx).focus(window, cx);
                    cx.notify();
                }))
                .on_action(cx.listener(|state, _: &NextCell, window, cx| {
                    Self::move_edit(state, true, window, cx)
                }))
                .on_action(cx.listener(|state, _: &PrevCell, window, cx| {
                    Self::move_edit(state, false, window, cx)
                }))
                .child(
                    Input::new(&editing.input)
                        .small()
                        .appearance(false)
                        .h_full(),
                )
                .into_any_element();
        }

        let (text, muted) = self.cell_text(row_ix, col_ix);
        let modified = self
            .changes
            .as_ref()
            .is_some_and(|c| c.is_modified(row_ix, col_ix));
        let numeric = self.current_ref(row_ix, col_ix).is_some_and(Value::is_numeric);
        let look = &crate::state::Look::get(cx).palette;
        let (null_text, number_text, changed) = (rgb(look.null_text), rgb(look.number_text), rgb(look.modified));
        div()
            .size_full()
            .px_2()
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .when(numeric, |d| d.justify_end().text_color(number_text))
            .when(muted, |d| d.italic().text_color(null_text))
            .when(modified, |d| d.bg(changed.opacity(0.25)))
            .child(div().flex_1().overflow_hidden().text_ellipsis().child(text))
            .when_some(
                self.follow
                    .clone()
                    .filter(|_| self.foreign.contains(&col_ix) && !muted),
                |d, follow| {
                    d.gap_1().child(
                        div()
                            .id(("follow", row_ix * 10_000 + col_ix))
                            .flex_shrink_0()
                            // Only on the row under the pointer, so the
                            // column stays quiet.
                            .opacity(0.)
                            .group_hover(ROW_GROUP, |s| s.opacity(1.))
                            .cursor_pointer()
                            .rounded(px(3.))
                            .text_color(cx.theme().muted_foreground)
                            .hover(|d| d.text_color(cx.theme().primary).bg(cx.theme().accent))
                            .child(Icon::new(IconName::ArrowRight).xsmall())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                follow(row_ix, col_ix, window, cx)
                            }),
                    )
                },
            )
            .when_some(self.choice_menu(row_ix, col_ix, cx), |d, menu| d.pr_0p5().gap_1().child(menu))
            .into_any_element()
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        // Opened on a picked row, the row actions are for every one picked.
        let rows = match self.is_picked(row_ix) {
            true => format!("{} Rows", self.picked.len()),
            false => "Row".to_string(),
        };
        let menu = if self.is_editable() {
            menu.menu("Set NULL", Box::new(SetNull))
                .menu("Set Empty String", Box::new(SetEmpty))
                .menu("Set DEFAULT", Box::new(SetDefault))
                .separator()
                .menu(format!("Duplicate {rows}"), Box::new(DuplicateRow))
                .menu(format!("Delete {rows}"), Box::new(DeleteRows))
                .separator()
        } else {
            menu
        };
        // Table data, which the server filters (its grid sorts there too).
        let menu = if self.server_sort.is_some() {
            menu.menu("Filter by This Value", Box::new(FilterByValue))
                .menu("Filter Excluding This Value", Box::new(FilterExcludingValue))
                .menu("Filter Containing This Value", Box::new(FilterContainingValue))
                .separator()
        } else {
            menu
        };
        // A row with bytes: they save to a file, and a file loads into it.
        let saves = (0..self.columns.len()).any(|col| self.has_bytes(row_ix, col));
        let loads = self.is_editable() && (0..self.columns.len()).any(|col| self.takes_bytes(row_ix, col));
        let menu = menu
            .when(saves, |menu| menu.menu("Save Value to File…", Box::new(SaveCellToFile)))
            .when(loads, |menu| menu.menu("Load Value from File…", Box::new(LoadCellFromFile)))
            .when(saves || loads, |menu| menu.separator());
        let editable = self.is_editable();
        menu.menu("Copy", Box::new(gpui_kit::component::input::Copy))
            .when(editable, |menu| menu.menu("Paste", Box::new(gpui_kit::component::input::Paste)))
            .menu(format!("Copy {rows} as TSV"), Box::new(CopyRowsTsv))
            .menu(format!("Copy {rows} as JSON"), Box::new(CopyRowsJson))
            .menu(format!("Copy {rows} as SQL INSERT"), Box::new(CopyRowsSql))
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        if self.is_numbers(col_ix) {
            return Some(format!("Row {}", self.first_row + row_ix + 1).into());
        }
        Some(self.cell_text(row_ix, self.data_col(col_ix)).0.into())
    }

    /// What a screen reader reads for a row: its first few values, not all
    /// of them as by default. A wide table's rows are long to hear whole,
    /// and the name is made again for each row in view at every frame.
    fn row_label(&self, row_ix: usize, cx: &App) -> Option<SharedString> {
        let texts = (0..self.columns_count(cx)).filter_map(|col| self.cell_label(row_ix, col, cx));
        row_label(texts)
    }

    fn loading(&self, _: &App) -> bool {
        self.loading
    }
}

/// The group name rows carry, for styles that show on row hover.
const ROW_GROUP: &str = "grid-row";

/// Values a row's name for screen readers is made of, at most.
const ROW_LABEL_VALUES: usize = 8;

/// The first [`ROW_LABEL_VALUES`] of `texts` that aren't empty, joined with
/// commas; nothing when all are.
fn row_label(texts: impl Iterator<Item = SharedString>) -> Option<SharedString> {
    let texts: Vec<_> = texts.filter(|text| !text.is_empty()).take(ROW_LABEL_VALUES).collect();
    (!texts.is_empty()).then(|| texts.join(", ").into())
}

/// The data grid as every view shows it: compact 24-point rows, striped,
/// like TablePlus. Focus shows in the selected cell, not as a ring around
/// the whole grid.
pub fn data_table(state: &Entity<TableState<ResultGrid>>, cx: &App) -> impl IntoElement {
    // Text at the "Font size" preference, in the grid's font, and rows as
    // tall as the density asks: 24 points at the default 13, as compact as
    // TablePlus's.
    let text = crate::state::data_font_size(cx);
    let look = crate::state::Look::get(cx);
    let (font, padding, cell_text) = (look.grid_font.clone(), look.row_padding, rgb(look.palette.cell_text));
    // For the cell right-clicked or selected, or its row's first with bytes.
    let target = |state: &Entity<TableState<ResultGrid>>, test: fn(&ResultGrid, usize, usize) -> bool, cx: &App| {
        let state = state.read(cx);
        let (row, col) = state.target_data_cell()?;
        Some((row, state.delegate().binary_cell(row, col, test)?))
    };
    let (save, load) = (state.downgrade(), state.downgrade());
    div()
        .size_full()
        .font_family(font)
        .text_color(cell_text)
        .text_size(text)
        .on_action(move |_: &SaveCellToFile, window, cx| {
            let Some(state) = save.upgrade() else {
                return;
            };
            if let Some((row, col)) = target(&state, ResultGrid::has_bytes, cx) {
                save_file(&state, row, col, window, cx);
            }
        })
        .on_action(move |_: &LoadCellFromFile, window, cx| {
            let Some(state) = load.upgrade() else {
                return;
            };
            if !state.read(cx).delegate().is_editable() {
                return;
            }
            if let Some((row, col)) = target(&state, ResultGrid::takes_bytes, cx) {
                load_file(state.downgrade(), row, col, window, cx);
            }
        })
        .child(
        DataTable::new(state)
            .focus_ring(false)
            .stripe(true)
            .bordered(false)
            .with_size(gpui_kit::component::Size::Size(text + padding))
            .header_row_height(text + px(13.)),
    )
}

/// A grid as a view of its own, drawn with [`cached`]: typing in the
/// editor or filter above it, or anything else around it, then redraws
/// without its cells, and scrolling it without what is around it.
///
/// It holds the cells' menu too: one menu for the grid, opened where the
/// cell was right-clicked, rather than one waiting in every cell drawn.
pub struct GridView {
    state: Entity<TableState<ResultGrid>>,
    /// Where the last right click went down, for the menu it opens.
    right_click: Option<Point<Pixels>>,
    /// The cell menu open, and where.
    menu: Option<(Entity<PopupMenu>, Point<Pixels>)>,
    _subscriptions: Vec<Subscription>,
}

impl GridView {
    pub fn new(state: Entity<TableState<ResultGrid>>, window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            // The table says which cell a right click landed on once it
            // has taken the click; the menu opens then.
            let right_clicked = cx.subscribe_in(&state, window, |this: &mut Self, _, event: &TableEvent, window, cx| {
                if let TableEvent::RightClickedCell(row, col) = *event {
                    this.open_menu(row, col, window, cx);
                }
            });
            Self { state, right_click: None, menu: None, _subscriptions: vec![right_clicked] }
        })
    }

    /// The menu of the cell at `row`, `col` (the table's column, counting
    /// the row numbers): for every picked row when the cell is on one, else
    /// for the cell, which it selects.
    fn open_menu(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(position) = self.right_click.take() else {
            return;
        };
        if self.state.read(cx).delegate().is_numbers(col) {
            return;
        }
        let state = self.state.clone();
        let menu = PopupMenu::build(window, cx, |menu, window, cx| {
            state.update(cx, |state, cx| {
                let col = state.delegate().data_col(col);
                if !state.delegate().is_picked(row) {
                    state.select_data_cell(row, col, cx);
                }
                // Its actions go to the grid, wherever focus was, and
                // focus goes back there when it closes.
                let menu = menu.action_context(state.focus_handle(cx));
                state.delegate_mut().context_menu(row, menu, window, cx)
            })
        });
        if menu.read(cx).is_empty() {
            return;
        }
        menu.focus_handle(cx).focus(window, cx);
        let dismissed = cx.subscribe_in(&menu, window, |this, menu, _: &DismissEvent, _, cx| {
            if this.menu.as_ref().is_some_and(|(open, _)| open == menu) {
                this.menu = None;
                cx.notify();
            }
        });
        self._subscriptions.truncate(1);
        self._subscriptions.push(dismissed);
        self.menu = Some((menu, position));
        cx.notify();
    }
}

impl Render for GridView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        div()
            .size_full()
            // Before the cell takes the click, which goes no further.
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, _| {
                if event.button == MouseButton::Right {
                    this.right_click = Some(event.position);
                }
            }))
            .child(data_table(&self.state, cx))
            .when_some(self.menu.clone(), |d, (menu, position)| {
                d.child(
                    deferred(
                        anchored().child(
                            // Over the whole window, so nothing scrolls
                            // under the open menu.
                            div()
                                .w(viewport.width)
                                .h(viewport.height)
                                .on_scroll(|_, _, cx| cx.stop_propagation())
                                .child(
                                    anchored()
                                        .position(position)
                                        .snap_to_window_with_margin(px(8.))
                                        .child(menu),
                                ),
                        ),
                    )
                    .with_priority(gpui_kit::base::POPUP_PRIORITY),
                )
            })
    }
}

/// `view`, filling its parent, drawn again only when it or a view inside
/// it says it changed (or Preferences change, which redraw everything):
/// otherwise GPUI reuses what it drew last frame. A cached view that does
/// redraw draws everything inside it, caches too, so cache what is costly
/// to draw (a grid, the console), never a view holding one.
pub fn cached(view: impl Into<AnyView>) -> AnyElement {
    view.into().cached(StyleRefinement::default().size_full()).into_any_element()
}

/// Pasted text as rows of cells (see [`ResultGrid::paste`]). The line
/// ending a copy closes with is not an empty last row.
fn paste_block(text: &str) -> Vec<Vec<String>> {
    let text = text.strip_suffix('\n').map(|t| t.strip_suffix('\r').unwrap_or(t)).unwrap_or(text);
    if !text.contains('\t') {
        return vec![vec![text.to_string()]];
    }
    // Quoted the way spreadsheets and the TSV copy quote fields that hold
    // tabs, quotes or newlines.
    let options = tm_import::ReadOptions {
        delimiter: Some(b'\t'),
        has_header: false,
    };
    match tm_import::parse(text, options) {
        Ok(csv) => csv.rows,
        Err(_) => text.lines().map(|line| line.split('\t').map(String::from).collect()).collect(),
    }
}

/// A grid's table counts only the columns shown; these read and set its
/// cells by the columns of the data, hidden ones included.
pub trait DataCells {
    /// The selected cell.
    fn data_cell(&self) -> Option<(usize, usize)>;
    /// The cell right-clicked, else the one selected.
    fn target_data_cell(&self) -> Option<(usize, usize)>;
    /// Select the data's cell, when its column shows.
    fn select_data_cell(&mut self, row: usize, col: usize, cx: &mut Context<TableState<ResultGrid>>);
    /// Pick `row` with the others (a ⌘-click), or the run of rows from the
    /// last one clicked to it (`range`, a ⇧-click).
    fn pick_row(&mut self, row: usize, range: bool, cx: &mut Context<TableState<ResultGrid>>);
    /// The rows an action on rows is for: those picked, unless its menu
    /// opened on a row apart from them; else the row right-clicked or
    /// selected, or the one holding the cell right-clicked or selected.
    fn target_rows(&self) -> Vec<usize>;
}

impl DataCells for TableState<ResultGrid> {
    fn data_cell(&self) -> Option<(usize, usize)> {
        self.selected_cell().map(|(row, col)| (row, self.delegate().data_col(col)))
    }

    fn target_data_cell(&self) -> Option<(usize, usize)> {
        let cell = self.right_clicked_cell().or_else(|| self.selected_cell());
        cell.map(|(row, col)| (row, self.delegate().data_col(col)))
    }

    fn select_data_cell(&mut self, row: usize, col: usize, cx: &mut Context<TableState<ResultGrid>>) {
        if let Some(col) = self.delegate().table_col(col) {
            self.set_selected_cell(row, col, cx);
        }
    }

    fn pick_row(&mut self, row: usize, range: bool, cx: &mut Context<TableState<ResultGrid>>) {
        // The row selected, or holding the selected cell, is the first.
        let current = self.selected_row().or_else(|| self.selected_cell().map(|(row, _)| row));
        let grid = self.delegate_mut();
        if range {
            let anchor = grid.anchor.or(current).unwrap_or(row);
            grid.anchor = Some(anchor);
            grid.picked = (anchor.min(row)..=anchor.max(row)).collect();
        } else {
            if grid.picked.is_empty() {
                grid.picked.extend(current);
            }
            if !grid.picked.remove(&row) {
                grid.picked.insert(row);
            }
            grid.anchor = Some(row);
        }
        // The table's own selection stays on the row clicked, or on one
        // still picked.
        let keep = match grid.picked.contains(&row) {
            true => Some(row),
            false => grid.picked.last().copied(),
        };
        grid.picked_at = keep;
        match keep {
            Some(keep) => self.set_selected_row(keep, cx),
            None => self.clear_selection(cx),
        }
        cx.notify();
    }

    fn target_rows(&self) -> Vec<usize> {
        let picked = self.delegate().picked_rows();
        match self.right_clicked_row() {
            Some(row) if !picked.contains(&row) => vec![row],
            _ if !picked.is_empty() => picked,
            _ => {
                let cell = self.target_data_cell().map(|(row, _)| row);
                self.selected_row().or(cell).into_iter().collect()
            }
        }
    }
}

/// ⌘C in `grid`: the cell right-clicked or selected, as its whole value.
/// Returns false when no cell is, or rows are picked, so the caller can
/// copy the rows.
pub fn copy_cell(grid: &Entity<TableState<ResultGrid>>, cx: &mut App) -> bool {
    let state = grid.read(cx);
    // Rows picked are copied whole.
    if !state.delegate().picked_rows().is_empty() {
        return false;
    }
    let Some((row, col)) = state.target_data_cell() else {
        return false;
    };
    let text = state.delegate().copy_text(row, col);
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    true
}

#[cfg(test)]
mod tests {
    use super::{SharedString, cell_preview, paste_block, sort_rows};
    use tm_core::Value;

    #[test]
    fn a_row_reads_as_its_first_values() {
        let texts = |n: usize| (0..n).map(|i| SharedString::from(if i == 1 { String::new() } else { format!("v{i}") }));
        assert_eq!(super::row_label(texts(4)).as_deref(), Some("v0, v2, v3"));
        assert_eq!(super::row_label(texts(300)).as_deref(), Some("v0, v2, v3, v4, v5, v6, v7, v8"));
        assert_eq!(super::row_label(texts(0)), None);
    }

    #[test]
    fn a_cell_shows_the_first_line_up_to_300_bytes() {
        assert_eq!(cell_preview("short"), "short");
        assert_eq!(cell_preview("two\nlines"), "two…");
        assert_eq!(cell_preview(&"x".repeat(300)), "x".repeat(300));
        assert_eq!(cell_preview(&"x".repeat(301)), format!("{}…", "x".repeat(300)));
        assert_eq!(cell_preview(&format!("{}\nmore", "x".repeat(300))), format!("{}…", "x".repeat(300)));
        // Never inside a character: é is two bytes, the 300th byte its first.
        assert_eq!(cell_preview(&format!("{}é", "x".repeat(299))), format!("{}…", "x".repeat(299)));
        assert_eq!(cell_preview("ends with a newline\n"), "ends with a newline…");
    }

    #[test]
    fn a_third_sort_puts_rows_back_in_load_order() {
        let loaded: Vec<Vec<Value>> = ["b", "c", "a", "b"].map(|s| vec![Value::from(s)]).to_vec();
        let (mut rows, mut order) = (loaded.clone(), Vec::new());
        let firsts = |rows: &[Vec<Value>]| rows.iter().map(|r| r[0].to_string()).collect::<Vec<_>>().join("");
        sort_rows(&mut rows, &mut order, Some((0, true)));
        assert_eq!(firsts(&rows), "abbc");
        sort_rows(&mut rows, &mut order, Some((0, false)));
        assert_eq!(firsts(&rows), "cbba");
        sort_rows(&mut rows, &mut order, None);
        assert_eq!(rows, loaded);
        // New rows: their load order starts again.
        let mut fresh: Vec<Vec<Value>> = ["z", "y"].map(|s| vec![Value::from(s)]).to_vec();
        sort_rows(&mut fresh, &mut order, None);
        assert_eq!(firsts(&fresh), "zy");
    }

    fn block(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter().map(|row| row.iter().map(|c| c.to_string()).collect()).collect()
    }

    #[test]
    fn pastes_one_value_whole() {
        assert_eq!(paste_block("hello"), block(&[&["hello"]]));
        assert_eq!(paste_block("two\nlines\n"), block(&[&["two\nlines"]]));
        assert_eq!(paste_block(""), block(&[&[""]]));
    }

    #[test]
    fn pastes_tab_separated_text_as_a_block() {
        assert_eq!(paste_block("1\tShip\t\r\n2\tPlan\t0\r\n"), block(&[&["1", "Ship", ""], &["2", "Plan", "0"]]));
        assert_eq!(paste_block("a\t\"x\ty\"\t\"say \"\"hi\"\"\"\n"), block(&[&["a", "x\ty", "say \"hi\""]]));
        assert_eq!(paste_block("a\t\"two\nlines\""), block(&[&["a", "two\nlines"]]));
    }
}
