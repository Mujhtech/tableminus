//! The right panel, as in TablePlus: the details of whatever is selected in
//! the active tab. A row of table data or of query results, or a column,
//! index or foreign key of a table's structure, shows as one field per
//! column. Fields can be edited where the grid they come from can.

use gpui_kit::{
    component::{
        ActiveTheme as _, Sizable as _, StyledExt as _,
        input::{InputEvent, Textarea, TextareaState},
        table::TableState,
        v_flex, h_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::Value;

use super::grid::ResultGrid;

/// What the panel shows: the selected row of `grid`.
pub struct Subject<'a> {
    /// What one row is, for the header: "Row", "Column", "Index"…
    pub kind: &'static str,
    pub grid: &'a Entity<TableState<ResultGrid>>,
    /// Each column's type, shown beside its name, where known.
    pub types: Vec<String>,
}

/// The panel's state for one tab: the inputs of the row it shows, kept
/// while the row and its pending changes stay the same.
#[derive(Default)]
pub struct Inspector {
    fields: Option<Fields>,
}

struct Fields {
    grid: EntityId,
    generation: u64,
    row: usize,
    /// Pending changes when the inputs were filled; refill when they move.
    version: usize,
    inputs: Vec<Entity<TextareaState>>,
    _subscriptions: Vec<Subscription>,
}

impl Inspector {
    /// The panel's content for `subject`, or `empty` when there is nothing
    /// to show.
    pub fn render<V: 'static>(
        &mut self,
        subject: Option<Subject>,
        empty: &str,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> AnyElement {
        let Some(subject) = subject else {
            self.fields = None;
            return message(empty, cx);
        };
        let state = subject.grid.read(cx);
        let row = state.selected_row().or_else(|| state.selected_cell().map(|(row, _)| row));
        let grid = state.delegate();
        let Some(row) = row.filter(|row| *row < grid_rows(grid)) else {
            self.fields = None;
            return message(&format!("Select a {} to see its details.", subject.kind.to_lowercase()), cx);
        };
        self.sync(subject.grid, row, window, cx);
        let grid = subject.grid.read(cx).delegate();
        let inputs = self.fields.as_ref().map(|f| f.inputs.clone()).unwrap_or_default();
        let fields = grid.columns.iter().enumerate().map(|(col, name)| {
            let data_type = subject.types.get(col).cloned().unwrap_or_default();
            let (text, muted) = match grid.current(row, col) {
                None => ("DEFAULT".to_string(), true),
                Some(Value::Null) => ("NULL".to_string(), true),
                Some(value) => (value.to_string(), false),
            };
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .text_xs()
                        .child(div().font_medium().overflow_hidden().text_ellipsis().child(name.clone()))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(cx.theme().muted_foreground)
                                .child(data_type),
                        ),
                )
                .map(|d| match inputs.get(col) {
                    Some(input) => d.child(Textarea::new(input).small()),
                    None => d.child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(5.))
                            .bg(cx.theme().secondary)
                            .text_sm()
                            .when(muted, |d| d.italic().text_color(cx.theme().muted_foreground))
                            .child(text),
                    ),
                })
        });
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(div().font_semibold().child(format!("{} {}", subject.kind.to_uppercase(), row + 1)))
                    .when(!inputs.is_empty(), |d| d.child("Applies on leaving a field · ⌘↩")),
            )
            .children(fields)
            .into_any_element()
    }

    /// Fill the inputs for `row` of an editable grid, unless they show it.
    fn sync<V: 'static>(
        &mut self,
        grid: &Entity<TableState<ResultGrid>>,
        row: usize,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let delegate = grid.read(cx).delegate();
        let version = delegate.changes.as_ref().map(|c| c.len()).unwrap_or(0);
        let generation = delegate.generation;
        if self.fields.as_ref().is_some_and(|f| {
            f.grid == grid.entity_id() && f.generation == generation && f.row == row && f.version == version
        }) {
            return;
        }
        let mut inputs = Vec::new();
        let mut subscriptions = Vec::new();
        if delegate.is_editable() {
            let values: Vec<Option<Value>> = (0..delegate.columns.len()).map(|col| delegate.current(row, col)).collect();
            for (col, value) in values.into_iter().enumerate() {
                let (text, placeholder) = match &value {
                    None => (String::new(), "DEFAULT"),
                    Some(Value::Null) => (String::new(), "NULL"),
                    Some(value) => (value.to_string(), ""),
                };
                let blob = matches!(value, Some(Value::Blob(_)));
                let input = cx.new(|cx| {
                    let mut input = TextareaState::new(window, cx)
                        .auto_grow(1, 10)
                        .placeholder(placeholder)
                        .default_value(text);
                    input.set_disabled(blob, cx);
                    input
                });
                let grid = grid.clone();
                subscriptions.push(cx.subscribe(&input, move |_, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { secondary: true, .. }) {
                        let text = input.read(cx).value().to_string();
                        grid.update(cx, |state, cx| {
                            if state.delegate_mut().set_text(row, col, text) {
                                state.refresh(cx);
                                cx.notify();
                            }
                        });
                    }
                }));
                inputs.push(input);
            }
        }
        self.fields = Some(Fields {
            grid: grid.entity_id(),
            generation,
            row,
            version,
            inputs,
            _subscriptions: subscriptions,
        });
    }
}

fn grid_rows(grid: &ResultGrid) -> usize {
    match &grid.changes {
        Some(changes) => changes.row_count(),
        None => grid.rows.len(),
    }
}

/// A quiet line in the middle of the panel.
fn message(text: &str, cx: &App) -> AnyElement {
    div()
        .pt_8()
        .px_2()
        .text_sm()
        .text_center()
        .text_color(cx.theme().muted_foreground)
        .child(text.to_string())
        .into_any_element()
}
