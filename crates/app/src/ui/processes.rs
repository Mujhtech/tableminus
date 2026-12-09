//! The Process List tab, as TablePlus's: the server's sessions, who holds
//! each and what it runs, refreshed every two seconds while the tab shows.
//! The selected session's query can be cancelled, or the session killed.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        table::TableState,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Database, Dialect, QueryResult, Value};

use super::{
    grid::{DataCells as _, ResultGrid},
    sql_dialog,
    toast::{Toast, ToastExt as _},
};

pub struct ProcessesTab {
    focus_handle: FocusHandle,
    db: Arc<dyn Database>,
    grid: Entity<TableState<ResultGrid>>,
    /// The grid drawn on its own (see [`super::grid::cached`]).
    view: Entity<super::grid::GridView>,
    sessions: usize,
    error: Option<String>,
    loading: bool,
    /// Refresh every two seconds.
    auto: bool,
    /// When the tab last drew: while hidden it doesn't refresh.
    drawn: Instant,
    _poll: Task<()>,
}

impl Focusable for ProcessesTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// A session's id as the kill statements take it.
fn id_text(value: &Value) -> Option<String> {
    match value {
        Value::Int(id) => Some(id.to_string()),
        Value::Text(id) => Some(id.clone()),
        Value::Float(id) => Some((*id as i64).to_string()),
        _ => None,
    }
}

impl ProcessesTab {
    pub fn new(db: Arc<dyn Database>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = cx.new(|cx| {
            let mut grid = ResultGrid::new();
            grid.empty = "No other sessions";
            TableState::new(grid, window, cx).col_movable(false).cell_selectable(true)
        });
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let Ok(()) = this.update(cx, |this, cx| {
                    if this.auto && !this.loading && this.drawn.elapsed() < Duration::from_secs(5) {
                        this.load(cx);
                    }
                }) else {
                    break;
                };
            }
        });
        let mut tab = Self {
            focus_handle: cx.focus_handle(),
            db,
            view: super::grid::GridView::new(grid.clone(), window, cx),
            grid,
            sessions: 0,
            error: None,
            loading: false,
            auto: true,
            drawn: Instant::now(),
            _poll: poll,
        };
        tab.load(cx);
        tab
    }

    pub fn load(&mut self, cx: &mut Context<Self>) {
        let Some(sql) = tm_schema::process_list(self.db.dialect()) else {
            return;
        };
        self.loading = true;
        let db = self.db.clone();
        let task = cx.background_spawn(async move { db.execute(sql) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(result) => this.show(result, cx),
                    Err(err) => this.error = Some(super::error_text(&err)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The new list, keeping the same session selected.
    fn show(&mut self, result: QueryResult, cx: &mut Context<Self>) {
        self.error = None;
        self.sessions = result.rows.len();
        let selected = self.selected(cx);
        self.grid.update(cx, |state, cx| {
            let cell = state.data_cell();
            if state.delegate().columns == result.columns {
                state.delegate_mut().replace_rows(result.rows);
                cx.notify();
            } else {
                state.delegate_mut().set_result(result, false);
                state.refresh(cx);
                cx.notify();
            }
            let row = selected.and_then(|id| {
                state.delegate().rows.iter().position(|row| row.first().and_then(id_text).as_ref() == Some(&id))
            });
            match (row, cell) {
                (Some(row), Some((_, col))) => state.select_data_cell(row, col, cx),
                _ => state.clear_selection(cx),
            }
        });
    }

    /// The id of the session selected.
    fn selected(&self, cx: &App) -> Option<String> {
        let state = self.grid.read(cx);
        let (row, _) = state.data_cell()?;
        state.delegate().rows.get(row)?.first().and_then(id_text)
    }

    /// Cancel the selected session's query (`end` false), or kill the
    /// session, after showing the statement.
    fn kill(&mut self, end: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected(cx) else {
            return;
        };
        let dialect = self.db.dialect();
        let statement = match tm_schema::kill_process(dialect, &id, end) {
            Ok(statement) => statement,
            Err(err) => return window.push_toast(Toast::error(err.to_string()), cx),
        };
        // ClickHouse lists queries, not sessions.
        let (title, note, ok) = match (end, dialect) {
            (true, _) => (format!("Kill process {id}?"), Some("Its connection closes, and what it ran rolls back."), "Kill"),
            (false, Dialect::ClickHouse) => (format!("Cancel query {id}?"), None, "Cancel Query"),
            (false, _) => (format!("Cancel the query of process {id}?"), Some("The session stays connected."), "Cancel Query"),
        };
        let (db, weak) = (self.db.clone(), cx.entity().downgrade());
        let statements = vec![statement];
        let to_run = statements.clone();
        let note = note.map(SharedString::from);
        sql_dialog::confirm(window, cx, title, note, &statements, dialect, ok, end, move |window, cx| {
            let (db, statement, weak, id) = (db.clone(), to_run[0].clone(), weak.clone(), id.clone());
            let task = cx.background_spawn(async move { db.execute(&statement) });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    weak.update_in(cx, |this, window, cx| {
                        match result {
                            Ok(_) if end => window.push_toast(Toast::success(format!("Killed process {id}")), cx),
                            Ok(_) => window.push_toast(Toast::success(format!("Cancelled query {id}")), cx),
                            Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
                        }
                        this.load(cx);
                    })
                    .ok();
                })
                .detach();
        });
    }
}

impl Render for ProcessesTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn = Instant::now();
        let dialect = self.db.dialect();
        let chosen = self.selected(cx).is_some();
        // Read only (safe mode): the list, without its buttons.
        let writable = self.db.can_edit();
        let status = match &self.error {
            Some(error) => error.clone(),
            None => {
                let (one, many) = match dialect {
                    Dialect::ClickHouse => ("query", "queries"),
                    _ => ("session", "sessions"),
                };
                format!("{} {}", self.sessions, if self.sessions == 1 { one } else { many })
            }
        };
        v_flex()
            .id("processes")
            .track_focus(&self.focus_handle)
            .size_full()
            .child(div().flex_1().overflow_hidden().child(super::grid::cached(self.view.clone())))
            .child(
                h_flex()
                    .h(px(super::chrome::STRIP_HEIGHT))
                    .flex_shrink_0()
                    .px_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().title_bar)
                    .child(
                        Button::new("refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh")
                            .loading(self.loading)
                            .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                    )
                    .child(
                        Checkbox::new("auto-refresh")
                            .small()
                            .label("Every 2 seconds")
                            .checked(self.auto)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.auto = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_center()
                            .text_color(match self.error {
                                Some(_) => cx.theme().danger,
                                None => cx.theme().muted_foreground,
                            })
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(status),
                    )
                    .when(writable && tm_schema::cancels_queries(dialect), |d| {
                        d.child(
                            Button::new("cancel-query")
                                .small()
                                .label("Cancel Query")
                                .disabled(!chosen)
                                .on_click(cx.listener(|this, _, window, cx| this.kill(false, window, cx))),
                        )
                    })
                    .when(writable && tm_schema::ends_sessions(dialect), |d| {
                        d.child(
                            Button::new("kill-process")
                                .small()
                                .danger()
                                .label("Kill Process")
                                .disabled(!chosen)
                                .on_click(cx.listener(|this, _, window, cx| this.kill(true, window, cx))),
                        )
                    }),
            )
    }
}
