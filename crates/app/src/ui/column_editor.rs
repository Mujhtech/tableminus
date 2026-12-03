//! An editable grid of column definitions: name, type, NULL, default and
//! key. The Structure view edits a table's columns with it; the New Table
//! dialog starts it empty.

use std::rc::Rc;

use gpui_kit::{
    component::table::{TableEvent, TableState},
    *,
};
use tm_core::{ColumnInfo, Dialect, QueryResult, Value};
use tm_edit::Cell;
use tm_schema::{ColumnDef, ColumnEdit};

use super::grid::{Choice, ChoicesFn, ResultGrid};

const HEADERS: [&str; 5] = ["column", "type", "nullable", "default", "primary key"];
const NAME: usize = 0;
const TYPE: usize = 1;
const NULLABLE: usize = 2;
const DEFAULT: usize = 3;
const PRIMARY_KEY: usize = 4;

pub struct ColumnEditor {
    pub grid: Entity<TableState<ResultGrid>>,
    /// The columns as loaded, in grid order.
    original: Vec<ColumnDef>,
    _subscriptions: Vec<Subscription>,
}

/// What the type, nullable, default and key cells offer in their menus, as
/// TablePlus's structure editor does: the engine's common types, YES or
/// NO, and defaults that suit the column's type. Any of them can still be
/// typed.
fn menus(dialect: Dialect) -> ChoicesFn {
    Rc::new(move |grid: &ResultGrid, row, col, _| {
        let value = |text: &'static str| Choice::Value(text.into(), Value::from(text));
        match col {
            TYPE => {
                let types = tm_schema::column_types(dialect);
                if types.is_empty() {
                    return vec![];
                }
                let mut choices: Vec<_> = types.iter().map(|t| value(t)).collect();
                choices.extend([Choice::Separator, Choice::Manual]);
                choices
            }
            NULLABLE | PRIMARY_KEY => vec![value("YES"), value("NO")],
            DEFAULT => {
                let data_type = grid.current(row, TYPE).map(|v| v.to_string()).unwrap_or_default();
                // NULL is no default; EMPTY is the empty string.
                let mut choices = vec![Choice::Value("EMPTY".into(), Value::from("''")), Choice::Null];
                let suggestions = tm_schema::default_suggestions(dialect, &data_type);
                if !suggestions.is_empty() {
                    choices.push(Choice::Separator);
                    choices.extend(suggestions.into_iter().map(value));
                }
                choices.extend([Choice::Separator, Choice::Manual]);
                choices
            }
            _ => vec![],
        }
    })
}

fn yes(value: bool) -> Value {
    Value::from(if value { "YES" } else { "NO" })
}

fn is_yes(value: Option<Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => b,
        Some(Value::Int(n)) => n != 0,
        Some(Value::Text(t)) => matches!(t.trim().to_ascii_lowercase().as_str(), "yes" | "y" | "true" | "t" | "1"),
        _ => false,
    }
}

impl ColumnEditor {
    pub fn new(dialect: Dialect, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = cx.new(|cx| {
            TableState::new(ResultGrid::new().with_choices(menus(dialect)), window, cx)
                .col_movable(false)
                .cell_selectable(true)
        });
        let subscription = cx.subscribe_in(&grid, window, |_, grid, event: &TableEvent, window, cx| {
            if let TableEvent::DoubleClickedCell(row, col) = event {
                let (row, col) = (*row, *col);
                grid.update(cx, |state, cx| state.delegate_mut().begin_edit(row, col, window, cx));
            }
            cx.notify();
        });
        Self {
            // A value picked from a menu is a change the owner shows.
            _subscriptions: vec![subscription, cx.observe(&grid, |_, _, cx| cx.notify())],
            grid,
            original: vec![],
        }
    }

    /// Show `columns`, editable or not; pending edits are dropped.
    pub fn set_columns(&mut self, columns: &[ColumnInfo], editable: bool, cx: &mut Context<Self>) {
        self.original = columns.iter().map(ColumnDef::from).collect();
        let result = QueryResult {
            columns: HEADERS.iter().map(|h| h.to_string()).collect(),
            rows: self
                .original
                .iter()
                .map(|c| {
                    vec![
                        Value::from(c.name.as_str()),
                        Value::from(c.data_type.as_str()),
                        yes(c.nullable),
                        c.default.clone().into(),
                        yes(c.primary_key),
                    ]
                })
                .collect(),
            ..Default::default()
        };
        self.grid.update(cx, |state, cx| {
            let grid = state.delegate_mut();
            grid.set_result(&result, editable);
            // Room for a type such as varchar(255) and a default such as
            // CURRENT_TIMESTAMP beside their chevrons; YES and NO need little.
            grid.min_widths(&[140., 150., 0., 160.]);
            grid.set_width(NULLABLE, 96.);
            grid.set_width(PRIMARY_KEY, 112.);
            state.refresh(cx);
        });
        cx.notify();
    }

    /// Leave new rows untinted, where every row is new.
    pub fn quiet_new_rows(&mut self, cx: &mut Context<Self>) {
        self.grid.update(cx, |state, _| state.delegate_mut().quiet_inserts = true);
    }

    pub fn has_changes(&self, cx: &App) -> bool {
        self.grid.read(cx).delegate().has_changes()
    }

    pub fn discard(&mut self, cx: &mut Context<Self>) {
        self.grid.update(cx, |state, cx| {
            let grid = state.delegate_mut();
            grid.cancel_edit();
            if let Some(changes) = &mut grid.changes {
                changes.clear();
            }
            state.refresh(cx);
        });
        cx.notify();
    }

    /// A new row, its name ready to type.
    pub fn add_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let row = self.grid.update(cx, |state, cx| {
            let changes = state.delegate_mut().changes.as_mut()?;
            let row = changes.insert_values(vec![
                Cell::Value(Value::from("")),
                Cell::Value(Value::from("")),
                Cell::Value(yes(true)),
                Cell::Value(Value::Null),
                Cell::Value(yes(false)),
            ]);
            state.refresh(cx);
            state.scroll_to_row(row, cx);
            state.set_selected_cell(row, NAME, cx);
            Some(row)
        });
        let Some(row) = row else {
            return;
        };
        let grid = self.grid.clone();
        window.defer(cx, move |window, cx| {
            grid.update(cx, |state, cx| state.delegate_mut().begin_edit(row, NAME, window, cx));
        });
        cx.notify();
    }

    /// Add `columns` as new rows (the New Table dialog's starting point).
    pub fn add_rows(&mut self, columns: &[ColumnInfo], cx: &mut Context<Self>) {
        self.grid.update(cx, |state, cx| {
            let Some(changes) = state.delegate_mut().changes.as_mut() else {
                return;
            };
            for c in columns {
                changes.insert_values(vec![
                    Cell::Value(Value::from(c.name.as_str())),
                    Cell::Value(Value::from(c.data_type.as_str())),
                    Cell::Value(yes(c.nullable)),
                    Cell::Value(c.default.clone().into()),
                    Cell::Value(yes(c.primary_key)),
                ]);
            }
            state.refresh(cx);
        });
        cx.notify();
    }

    /// Mark the selected column for dropping (a new one just goes away).
    pub fn delete_selected(&mut self, cx: &mut Context<Self>) {
        self.grid.update(cx, |state, cx| {
            let row = state.selected_row().or_else(|| state.selected_cell().map(|(r, _)| r));
            if let (Some(row), Some(changes)) = (row, &mut state.delegate_mut().changes) {
                changes.delete(row);
            }
            state.refresh(cx);
        });
        cx.notify();
    }

    /// Every row as it was and as it is now.
    pub fn edits(&self, cx: &mut Context<Self>) -> Vec<ColumnEdit> {
        // Keep what is being typed.
        self.grid.update(cx, |state, cx| state.delegate_mut().commit_edit(cx));
        let grid = self.grid.read(cx).delegate();
        let Some(changes) = &grid.changes else {
            return vec![];
        };
        (0..changes.row_count())
            .map(|row| {
                let text = |col| match grid.current(row, col) {
                    Some(Value::Null) | None => String::new(),
                    Some(value) => value.to_string().trim().to_string(),
                };
                let current = (!changes.is_deleted(row)).then(|| ColumnDef {
                    name: text(0),
                    data_type: text(1),
                    nullable: is_yes(grid.current(row, 2)),
                    default: Some(text(3)).filter(|d| !d.is_empty()),
                    primary_key: is_yes(grid.current(row, 4)),
                });
                ColumnEdit {
                    original: self.original.get(row).cloned(),
                    current,
                }
            })
            .collect()
    }

    /// The columns as they are now, for CREATE TABLE.
    pub fn definitions(&self, cx: &mut Context<Self>) -> Vec<ColumnDef> {
        self.edits(cx).into_iter().filter_map(|e| e.current).collect()
    }
}

impl Render for ColumnEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::grid::data_table(&self.grid, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::is_yes;
    use tm_core::Value;

    #[test]
    fn reads_yes_and_no_loosely() {
        assert!(is_yes(Some(Value::from(" yes "))));
        assert!(is_yes(Some(Value::Bool(true))));
        assert!(!is_yes(Some(Value::from("NO"))));
        assert!(!is_yes(None));
    }
}
