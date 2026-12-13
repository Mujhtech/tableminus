//! The filter bar above a table: a raw `WHERE` box, and rows of
//! `column · operator · value` built with selects (⌘F adds one).

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, IndexPath, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputEvent, InputState},
        searchable_list::SearchableVec,
        select::{Select, SelectEvent, SelectState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::Dialect;
use super::actions::AddFilter;
use tm_sql::{Filter, Operator};

const ANY_COLUMN: &str = "Any column";

pub enum FilterBarEvent {
    /// The user asked to apply the filters (Enter or the Apply button).
    Apply,
}

impl EventEmitter<FilterBarEvent> for FilterBar {}

type Choices = SelectState<Vec<SharedString>>;
/// Columns, which a search narrows.
type ColumnChoices = SelectState<SearchableVec<SharedString>>;

struct FilterRow {
    column: Entity<ColumnChoices>,
    op: Entity<Choices>,
    value: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

pub struct FilterBar {
    raw: Entity<InputState>,
    rows: Vec<FilterRow>,
    columns: Vec<String>,
    /// The column selects need the new list (done at render, with a window).
    columns_changed: bool,
    dialect: Dialect,
    _subscription: Subscription,
}

impl FilterBar {
    pub fn new(dialect: Dialect, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = match dialect {
            Dialect::Redis => "Key pattern   e.g.  user:*   (Enter to apply)",
            Dialect::Mongo => "Query   e.g.  { age: { $gt: 30 }, name: /^a/i }   (Enter to apply)",
            Dialect::Cassandra => "WHERE …   e.g.  user_id = 1   (other columns filter with ALLOW FILTERING)",
            _ => "WHERE …   e.g.  id > 10 AND name LIKE 'a%'   (Enter to apply)",
        };
        let raw = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe(&raw, |_, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                cx.emit(FilterBarEvent::Apply);
            }
        });
        Self {
            raw,
            rows: vec![],
            columns: vec![],
            columns_changed: false,
            dialect,
            _subscription: subscription,
        }
    }

    /// The table's columns, offered by every row's column select.
    pub fn set_columns(&mut self, columns: Vec<String>, cx: &mut Context<Self>) {
        if self.columns != columns {
            self.columns = columns;
            self.columns_changed = true;
            cx.notify();
        }
    }

    fn refresh_column_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.columns_changed = false;
        let items = self.column_items();
        for row in &self.rows {
            row.column.update(cx, |select, cx| {
                let current = select.selected_value().cloned();
                select.set_items(SearchableVec::new(items.clone()), window, cx);
                if let Some(current) = current {
                    select.set_selected_value(&current, window, cx);
                }
            });
        }
    }

    /// Replace everything with a raw condition (used when following a
    /// foreign key).
    pub fn set_raw(&mut self, condition: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.rows.clear();
        let condition = condition.to_string();
        self.raw.update(cx, |input, cx| input.set_value(condition, window, cx));
        cx.notify();
    }

    /// The combined `WHERE` condition, or `None` when nothing filters.
    pub fn condition(&self, cx: &App) -> Option<String> {
        let raw = self.raw.read(cx).value().trim().to_string();
        let filters: Vec<Filter> = self.rows.iter().filter_map(|row| self.filter(row, cx)).collect();
        let built = tm_sql::where_clause(&filters, &self.columns, self.dialect);
        match (raw.is_empty(), built) {
            (true, built) => built,
            (false, None) => Some(raw),
            (false, Some(built)) => Some(format!("({raw}) AND ({built})")),
        }
    }

    fn filter(&self, row: &FilterRow, cx: &App) -> Option<Filter> {
        let column = row.column.read(cx).selected_value()?.to_string();
        let op_label = row.op.read(cx).selected_value()?.to_string();
        let op = Operator::ALL.into_iter().find(|op| op.label() == op_label)?;
        Some(Filter {
            column: (column != ANY_COLUMN).then_some(column),
            op,
            value: row.value.read(cx).value().to_string(),
        })
    }

    fn column_items(&self) -> Vec<SharedString> {
        std::iter::once(SharedString::from(ANY_COLUMN))
            .chain(self.columns.iter().map(|c| SharedString::from(c.clone())))
            .collect()
    }

    /// Add a filter row, on `column` when given, and focus its value.
    pub fn add_row(&mut self, column: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        // Column filters write SQL; key patterns and query documents don't.
        if !self.dialect.is_sql() {
            self.raw.update(cx, |input, cx| input.focus(window, cx));
            return;
        }
        let items = self.column_items();
        let column_ix = column
            .and_then(|c| items.iter().position(|item| item.as_ref() == c))
            .unwrap_or(if self.columns.is_empty() { 0 } else { 1 });
        let column = cx.new(|cx| {
            SelectState::new(SearchableVec::new(items), Some(IndexPath::default().row(column_ix)), window, cx)
                .searchable(true)
        });
        let ops: Vec<SharedString> = Operator::ALL.iter().map(|op| op.label().into()).collect();
        let op = cx.new(|cx| SelectState::new(ops, Some(IndexPath::default().row(0)), window, cx));
        let value = cx.new(|cx| InputState::new(window, cx).placeholder("value"));
        let subscriptions = vec![
            cx.subscribe(&value, |_, _, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    cx.emit(FilterBarEvent::Apply);
                }
            }),
            // Operators without a value apply at once; others update the hint.
            cx.subscribe_in(&op, window, {
                let value = value.clone();
                move |_, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                    let SelectEvent::Confirm(Some(label)) = event else {
                        return;
                    };
                    let Some(op) = Operator::ALL.into_iter().find(|op| op.label() == label.as_ref()) else {
                        return;
                    };
                    if op.takes_value() {
                        value.update(cx, |input, cx| {
                            input.set_placeholder(op.placeholder(), window, cx);
                            input.focus(window, cx);
                        });
                    } else {
                        cx.emit(FilterBarEvent::Apply);
                    }
                    cx.notify();
                }
            }),
        ];
        value.update(cx, |input, cx| input.focus(window, cx));
        self.rows.push(FilterRow {
            column,
            op,
            value,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    /// A filter row set to `column`, `op` and `value` (a cell's quick filter).
    pub fn add_filter(&mut self, column: &str, op: Operator, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.add_row(Some(column), window, cx);
        let Some(row) = self.rows.last() else {
            return;
        };
        let op_ix = Operator::ALL.iter().position(|o| *o == op).unwrap_or(0);
        row.op.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(op_ix)), window, cx));
        row.value.update(cx, |input, cx| input.set_value(value.to_string(), window, cx));
    }

    fn remove_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.rows.len() {
            self.rows.remove(ix);
            cx.emit(FilterBarEvent::Apply);
            cx.notify();
        }
    }
}

impl Render for FilterBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.columns_changed {
            self.refresh_column_selects(window, cx);
        }
        let rows = self.rows.iter().enumerate().map(|(ix, row)| {
            let takes_value = row
                .op
                .read(cx)
                .selected_value()
                .and_then(|label| Operator::ALL.into_iter().find(|op| op.label() == label.as_ref()))
                .is_none_or(|op| op.takes_value());
            h_flex()
                .gap_1()
                .child(div().w(px(200.)).child(Select::new(&row.column).small().menu_width(px(260.))))
                .child(div().w(px(160.)).child(Select::new(&row.op).small().menu_max_h(px(360.))))
                .child(
                    div()
                        .flex_1()
                        .when(takes_value, |d| d.child(Input::new(&row.value).small().cleanable(true))),
                )
                .child(
                    Button::new(("remove-filter", ix))
                        .ghost()
                        .small()
                        .icon(IconName::Minus)
                        .tooltip("Remove filter")
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_row(ix, cx))),
                )
        });
        v_flex()
            .p_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_1()
                    .child(div().flex_1().child(Input::new(&self.raw).small().cleanable(true)))
                    .when(self.dialect.is_sql(), |d| d.child(
                        Button::new("add-filter")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .label("Filter")
                            .tooltip_with_action("Add a column filter", &AddFilter, Some("TableTab"))
                            .on_click(cx.listener(|this, _, window, cx| this.add_row(None, window, cx))),
                    ))
                    .child(
                        Button::new("apply-filter")
                            .small()
                            .label("Apply")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FilterBarEvent::Apply))),
                    ),
            )
            .children(rows)
    }
}
