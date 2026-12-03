//! A SQL editor with its results underneath.
//!
//! ⌘↩ runs the statement under the cursor (or the selection), ⌘⇧↩ runs
//! everything. Each statement that returns rows gets its own result tab.

use std::{rc::Rc, sync::Arc, time::Instant};

use gpui_kit::{
    component::tooltip::Tooltip,
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Editor, EditorState, Input, InputEvent, InputState},
        resizable_panel,
        spinner::Spinner,
        tab::{Tab, TabBar},
        table::{TableState},
        v_flex, v_resizable,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{ConnectionConfig, Database, Dialect, QueryResult};
use tm_export::Format;
use tm_store::{Favorite, HistoryEntry};

use super::{
    actions::*,
    completion::{SharedSchema, SqlCompletions},
    export::{self, ExportSource},
    grid::ResultGrid,
    inspector::{Inspector, Subject},
};
use crate::state::AppState;

pub enum QueryTabEvent {
    /// History or favourites changed; the sidebar should reload them.
    Saved,
    /// Fix with AI, or Explain with AI.
    Ask(super::assistant::Ask),
}

impl EventEmitter<QueryTabEvent> for QueryTab {}

struct ResultView {
    title: SharedString,
    grid: Entity<TableState<ResultGrid>>,
}

pub struct QueryTab {
    db: Arc<dyn Database>,
    config: ConnectionConfig,
    pub title: SharedString,
    pub editor: Entity<EditorState>,
    focus_handle: FocusHandle,
    results: Vec<ResultView>,
    active_result: usize,
    /// The right panel's view of the selected result row.
    inspector: Inspector,
    running: bool,
    status: Option<(bool, SharedString)>,
    /// The statement that failed in the last run, and what the server said.
    failure: Option<(String, String)>,
    /// The last plan shown: its statement, and the plan as text.
    plan: Option<(String, String)>,
    _subscriptions: Vec<Subscription>,
}

impl QueryTab {
    pub fn new(
        db: Arc<dyn Database>,
        config: ConnectionConfig,
        schema: SharedSchema,
        title: impl Into<SharedString>,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sql = sql.to_string();
        let dialect = db.dialect();
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language(editor_language(dialect))
                .line_number(true)
                .default_value(sql);
            editor.lsp_mut().completion_provider = Some(Rc::new(SqlCompletions { schema, dialect }));
            editor
        });
        let subscriptions = vec![cx.subscribe_in(
            &editor,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter {
                    secondary: true,
                    shift,
                } = event
                {
                    this.run(*shift, window, cx);
                }
            },
        )];
        Self {
            db,
            config,
            title: title.into(),
            editor,
            focus_handle: cx.focus_handle(),
            results: vec![],
            active_result: 0,
            inspector: Inspector::default(),
            running: false,
            status: None,
            failure: None,
            plan: None,
            _subscriptions: subscriptions,
        }
    }

    /// The selection, else the statement under the cursor.
    fn current_statement(&self, cx: &App) -> Option<String> {
        let editor = self.editor.read(cx);
        let text = editor.value().to_string();
        let selection = editor.selected_range();
        let sql = if !selection.is_empty() && text.get(selection.clone()).is_some() {
            text[selection].to_string()
        } else {
            text[tm_sql::statement_at(&text, editor.cursor(), self.db.dialect())?].to_string()
        };
        let sql = sql.trim().trim_end_matches(';').trim().to_string();
        (!sql.is_empty()).then_some(sql)
    }

    /// Fix with AI: the statement that failed, and the error.
    fn ask_fix(&mut self, cx: &mut Context<Self>) {
        if let Some((query, error)) = self.failure.clone() {
            cx.emit(QueryTabEvent::Ask(super::assistant::Ask::Fix { query, error }));
        }
    }

    /// Explain with AI: the statement under the cursor, with its plan when
    /// the plan shown is that statement's.
    fn ask_explain(&mut self, cx: &mut Context<Self>) {
        let Some(query) = self.current_statement(cx) else {
            return;
        };
        let plan = self.plan.as_ref().filter(|(sql, _)| *sql == query).map(|(_, plan)| plan.clone());
        cx.emit(QueryTabEvent::Ask(super::assistant::Ask::Explain { query, plan }));
    }

    /// Put `sql` in the editor: in place of `replaces` where that is still
    /// there, else after what is there. It can be undone.
    pub fn put_query(&mut self, sql: &str, replaces: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let sql = sql.trim_end();
        let text = self.editor.read(cx).value().to_string();
        let found = replaces
            .map(|old| old.trim().trim_end_matches(';').trim())
            .filter(|old| !old.is_empty())
            .and_then(|old| text.find(old).map(|start| start..start + old.len()));
        self.editor.update(cx, |editor, cx| match found {
            Some(range) => {
                // A `;` after the old statement stays; one in the new goes.
                let sql = if text[range.end..].trim_start().starts_with(';') { sql.trim_end_matches(';') } else { sql };
                editor.set_selected_range(range, cx);
                editor.replace(sql.to_string(), window, cx);
            }
            None if text.trim().is_empty() => editor.replace_all(sql.to_string(), window, cx),
            None => {
                let gap = if text.ends_with("\n\n") { "" } else if text.ends_with('\n') { "\n" } else { "\n\n" };
                editor.set_selected_range(text.len()..text.len(), cx);
                editor.replace(format!("{gap}{sql}"), window, cx);
            }
        });
        self.editor.update(cx, |editor, cx| editor.focus(window, cx));
        cx.notify();
    }

    /// Run the selection; else everything (`all`) or the statement under the cursor.
    pub fn run(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let editor = self.editor.read(cx);
        let text = editor.value().to_string();
        let selection = editor.selected_range();
        let dialect = self.db.dialect();
        let sql = if !selection.is_empty() && text.get(selection.clone()).is_some() {
            text[selection].to_string()
        } else if all {
            text.clone()
        } else {
            match tm_sql::statement_at(&text, editor.cursor(), dialect) {
                Some(range) => text[range].to_string(),
                None => return,
            }
        };
        if sql.trim().is_empty() {
            return;
        }

        let guarded = self.config.tag.is_guarded() || AppState::settings(cx).always_confirm;
        if guarded && !tm_sql::is_read_only(&sql, dialect) {
            let weak = cx.entity().downgrade();
            let sql = Rc::new(sql);
            let production = self.config.tag.is_guarded();
            window.open_alert_dialog(cx, move |alert, _, _| {
                let weak = weak.clone();
                let sql = sql.clone();
                alert
                    .confirm()
                    .title(if production { "Run on production?" } else { "Run this?" })
                    .description(format!(
                        "{}\n\n{}",
                        if production {
                            "This connection is tagged Production and the query changes data:"
                        } else {
                            "The query changes data:"
                        },
                        truncate(&sql, 600)
                    ))
                    .ok_text("Run")
                    .on_ok(move |_, window, cx| {
                        let sql = (*sql).clone();
                        weak.update(cx, |tab, cx| tab.execute(sql, window, cx)).ok();
                        true
                    })
            });
            return;
        }
        self.execute(sql, window, cx);
    }

    fn execute(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.running = true;
        self.status = Some((true, "Running…".into()));
        cx.notify();

        let db = self.db.clone();
        let store = AppState::store(cx);
        let record = AppState::settings(cx).record_history;
        let connection_id = self.config.id;
        let dialect = db.dialect();
        let task = cx.background_spawn(async move {
            let started = Instant::now();
            let mut outcomes: Vec<(String, Result<QueryResult, String>)> = Vec::new();
            let ranges = tm_sql::split(&sql, dialect);
            // A script with variables or control flow (BigQuery, T-SQL)
            // runs as one request; the driver splits T-SQL at `GO`.
            let ranges = if runs_as_script(dialect, &sql, &ranges) {
                vec![0..sql.len()]
            } else {
                ranges
            };
            for range in ranges {
                let statement = sql[range].to_string();
                let result = db.execute(&statement).map_err(|e| super::error_text(&e));
                let failed = result.is_err();
                outcomes.push((statement, result));
                // Stop at the first error, like TablePlus.
                if failed {
                    break;
                }
            }
            let elapsed = started.elapsed();
            let ok = outcomes.iter().all(|(_, r)| r.is_ok());
            if record {
                store
                    .record_history(&HistoryEntry::now(
                        connection_id,
                        sql.trim(),
                        elapsed.as_millis() as u64,
                        ok,
                    ))
                    .ok();
            }
            (outcomes, elapsed)
        });

        cx.spawn_in(window, async move |this, cx| {
            let (outcomes, elapsed) = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = false;
                this.show_outcomes(outcomes, elapsed, window, cx);
                cx.emit(QueryTabEvent::Saved);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn show_outcomes(
        &mut self,
        outcomes: Vec<(String, Result<QueryResult, String>)>,
        elapsed: std::time::Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let statements = outcomes.len();
        let mut affected = 0;
        let mut error = None;
        self.failure = None;
        let mut results = Vec::new();
        for (ix, (statement, outcome)) in outcomes.into_iter().enumerate() {
            match outcome {
                Ok(result) if result.has_rows() => {
                    let grid = cx.new(|cx| {
                        let mut grid = ResultGrid::new();
                        grid.set_result(&result, false);
                        TableState::new(grid, window, cx)
                            .col_movable(false)
                            .cell_selectable(true)
                    });
                    let rows = result.rows.len();
                    results.push(ResultView {
                        title: format!(
                            "{} · {rows} row{}",
                            first_words(&statement),
                            if rows == 1 { "" } else { "s" }
                        )
                        .into(),
                        grid,
                    });
                }
                Ok(result) => affected += result.affected.unwrap_or(0),
                Err(message) => {
                    self.failure = Some((statement.trim().to_string(), message.clone()));
                    error = Some(if statements > 1 {
                        format!("Statement {}: {message}", ix + 1)
                    } else {
                        message
                    })
                }
            }
        }
        let ms = elapsed.as_millis();
        self.status = Some(match error {
            Some(message) => (false, message.into()),
            None => {
                let mut parts = vec![];
                if statements > 1 {
                    parts.push(format!("{statements} statements"));
                }
                if results.len() == 1 {
                    // Rows are in the result tab title.
                } else if !results.is_empty() {
                    parts.push(format!("{} result sets", results.len()));
                }
                if results.is_empty() || affected > 0 {
                    parts.push(format!("{affected} row(s) affected"));
                }
                parts.push(format!("{ms} ms"));
                (true, parts.join(" · ").into())
            }
        });
        // Keep the previous results visible when the new run returned none.
        if !results.is_empty() {
            self.results = results;
            self.active_result = 0;
        }
    }

    /// The plan of the statement under the cursor (or the selection).
    fn explain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let Some(sql) = self.current_statement(cx) else {
            return;
        };
        self.running = true;
        self.status = Some((true, "Explaining…".into()));
        cx.notify();
        let db = self.db.clone();
        let task = cx.background_spawn(async move {
            let started = Instant::now();
            let result = db.explain(&sql).map_err(|e| super::error_text(&e));
            let plan = result.as_ref().ok().map(|result| (sql.clone(), plan_text(result)));
            (vec![(format!("EXPLAIN {sql}"), result)], started.elapsed(), plan)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (outcomes, elapsed, plan) = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = false;
                if plan.is_some() {
                    this.plan = plan;
                }
                this.show_outcomes(outcomes, elapsed, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.running {
            return;
        }
        self.status = Some((true, "Cancelling…".into()));
        cx.notify();
        let db = self.db.clone();
        cx.background_spawn(async move { db.cancel().ok() }).detach();
    }

    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The formatter knows SQL only.
        if !self.db.dialect().is_sql() {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        let formatted = tm_sql::format(&text);
        self.editor
            .update(cx, |editor, cx| editor.set_value(formatted, window, cx));
    }

    fn save_favorite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self.editor.read(cx).value().trim().to_string();
        if sql.is_empty() {
            return;
        }
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Name")
                .default_value(first_words(&sql))
        });
        let weak = cx.entity().downgrade();
        let connection_id = self.config.id;
        let focus = std::cell::Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if focus.replace(false) {
                name.update(cx, |input, cx| input.focus(window, cx));
            }
            // Enter in the name saves, as the Save button does.
            let save: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
                let (name, weak, sql) = (name.clone(), weak.clone(), sql.clone());
                move |window, cx| {
                    let title = name.read(cx).value().trim().to_string();
                    let favorite = Favorite {
                        id: tm_store::new_id(),
                        name: if title.is_empty() { "Untitled".into() } else { title },
                        sql: sql.clone(),
                        connection_id: Some(connection_id),
                    };
                    let saved = AppState::store(cx).save_favorite(favorite);
                    window.close_dialog(cx);
                    match saved {
                        Ok(()) => {
                            weak.update(cx, |_, cx| cx.emit(QueryTabEvent::Saved)).ok();
                            window.push_toast(Toast::success("Saved to favourites"), cx);
                        }
                        Err(err) => window.push_toast(Toast::error(format!("Could not save: {err}")), cx),
                    }
                }
            });
            dialog
                .title("Save favourite")
                .w(px(420.))
                .child(Input::new(&name))
                .on_ok({
                    let save = save.clone();
                    move |_, window, cx| {
                        save(window, cx);
                        false
                    }
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("save-favorite-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("save-favorite")
                                .primary()
                                .label("Save")
                                .on_click(move |_, window, cx| save(window, cx)),
                        ),
                )
        });
    }

    /// Select `row` of the result shown (debug scripts).
    pub(super) fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if let Some(grid) = self.active_grid().cloned() {
            grid.update(cx, |state, cx| state.set_selected_row(row, cx));
        }
    }

    /// The right panel: the selected row of the result shown.
    pub fn render_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let grid = self.active_grid().cloned();
        let subject = grid.as_ref().map(|grid| Subject { kind: "Row", grid, types: vec![] });
        self.inspector.render(subject, "Run a query to see a row's values here.", window, cx)
    }

    fn active_grid(&self) -> Option<&Entity<TableState<ResultGrid>>> {
        self.results.get(self.active_result).map(|r| &r.grid)
    }

    fn export_source(&self, rows: Option<Vec<usize>>, cx: &App) -> Option<ExportSource> {
        let grid = self.active_grid()?.read(cx).delegate();
        let rows = rows.unwrap_or_else(|| (0..grid.rows.len()).collect());
        Some(ExportSource {
            columns: grid.columns.clone(),
            rows: grid.current_rows(rows),
            table: None,
            dialect: self.db.dialect(),
            name: self.title.to_string(),
            whole: None,
        })
    }

    fn copy_rows(&mut self, format: Format, window: &mut Window, cx: &mut Context<Self>) {
        let Some(grid) = self.active_grid() else {
            return;
        };
        let state = grid.read(cx);
        let row = state
            .right_clicked_row()
            .or_else(|| state.selected_row())
            .or_else(|| state.right_clicked_cell().map(|(r, _)| r))
            .or_else(|| state.selected_cell().map(|(r, _)| r));
        let Some(row) = row else {
            return;
        };
        if let Some(source) = self.export_source(Some(vec![row]), cx) {
            export::copy(&source, format, window, cx);
        }
    }

    fn render_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // The assistant's buttons show once a provider is set.
        let ai = AppState::settings(cx).ai.provider.is_some();
        let tabs = self
            .results
            .iter()
            .map(|result| Tab::new().label(result.title.clone()));
        v_flex()
            .size_full()
            .when(self.results.len() > 1, |d| {
                d.child(
                    TabBar::new("results")
                        .underline()
                        .small()
                        .children(tabs)
                        .selected_index(self.active_result)
                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                            this.active_result = *ix;
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .when_some(self.active_grid(), |d, grid| {
                        d.child(super::grid::data_table(grid, cx))
                    }),
            )
            .child(
                h_flex()
                    .h(px(super::chrome::STRIP_HEIGHT))
                    .flex_shrink_0()
                    .px_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().title_bar)
                    .map(|d| {
                        if self.running {
                            d.child(
                                Button::new("stop")
                                    .danger()
                                    .small()
                                    .icon(IconName::Square)
                                    .label("Stop")
                                    .tooltip_with_action("Cancel the running query", &CancelQuery, Some("QueryTab"))
                                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                            )
                        } else {
                            d.child(
                                Button::new("run")
                                    .small()
                                    .icon(Icon::new(IconName::Play).text_color(cx.theme().success))
                                    .label("Run Current")
                                    .tooltip_with_action("Run the statement under the cursor", &RunCurrent, Some("QueryTab"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.run(false, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("run-all")
                                    .small()
                                    .label("Run All")
                                    .tooltip_with_action("Run every statement", &RunAll, Some("QueryTab"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.run(true, window, cx)
                                    })),
                            )
                        }
                    })
                    .when(!self.running, |d| {
                        d.child(
                            Button::new("explain")
                                .ghost()
                                .small()
                                .icon(IconName::Gauge)
                                .label("Explain")
                                .tooltip_with_action("Show the query plan", &Explain, Some("QueryTab"))
                                .on_click(cx.listener(|this, _, window, cx| this.explain(window, cx))),
                        )
                    })
                    .when(!self.running && ai, |d| {
                        d.child(
                            Button::new("explain-ai")
                                .ghost()
                                .small()
                                .icon(IconName::Sparkles)
                                .tooltip_with_action("Explain the query with AI", &ExplainWithAi, Some("QueryTab"))
                                .on_click(cx.listener(|this, _, _, cx| this.ask_explain(cx))),
                        )
                    })
                    .when(self.db.dialect().is_sql(), |d| {
                        d.child(
                            Button::new("format")
                                .ghost()
                                .small()
                                .icon(IconName::WandSparkles)
                                .tooltip_with_action("Format SQL", &FormatSql, Some("QueryTab"))
                                .on_click(cx.listener(|this, _, window, cx| this.format(window, cx))),
                        )
                    })
                    .child(
                        Button::new("favorite")
                            .ghost()
                            .small()
                            .icon(IconName::Star)
                            .tooltip_with_action("Save to favourites", &SaveFavorite, Some("QueryTab"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_favorite(window, cx)
                            })),
                    )
                    .when(!self.results.is_empty(), |d| {
                        d.child(
                            Button::new("export")
                                .ghost()
                                .small()
                                .icon(IconName::Download)
                                .tooltip_with_action("Export result", &ExportData, Some("QueryTab"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(source) = this.export_source(None, cx) {
                                        export::open_dialog(source, window, cx);
                                    }
                                })),
                        )
                    })
                    .child(div().flex_1())
                    // A long query is seen to be at work.
                    .when(self.running, |d| {
                        d.child(Spinner::new().xsmall().color(cx.theme().muted_foreground))
                    })
                    .when_some(self.status.clone(), |d, (ok, message)| {
                        d.child(
                            div()
                                .id("status")
                                .max_w(px(640.))
                                .text_xs()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_color(if ok {
                                    cx.theme().muted_foreground
                                } else {
                                    cx.theme().danger
                                })
                                .tooltip({
                                    let message = message.clone();
                                    move |window, cx| Tooltip::new(message.clone()).build(window, cx)
                                })
                                // One line: some servers' errors span several.
                                .child(message.split_whitespace().collect::<Vec<_>>().join(" ")),
                        )
                    })
                    .when(ai && !self.running && self.failure.is_some() && self.status.as_ref().is_some_and(|(ok, _)| !ok), |d| {
                        d.child(
                            Button::new("fix-ai")
                                .small()
                                .ghost()
                                .icon(IconName::Sparkles)
                                .label("Fix with AI")
                                .tooltip("Ask the assistant why it failed, and for a query that works")
                                .on_click(cx.listener(|this, _, _, cx| this.ask_fix(cx))),
                        )
                    }),
            )
    }
}

/// A plan as text for the assistant: one line per row, cells apart.
fn plan_text(result: &QueryResult) -> String {
    let mut lines = Vec::new();
    if result.columns.len() > 1 {
        lines.push(result.columns.join(" | "));
    }
    for row in &result.rows {
        lines.push(row.iter().map(|value| value.to_string()).collect::<Vec<_>>().join(" | "));
    }
    lines.join("\n")
}

/// Whether the text is a script that must reach the server whole: on
/// BigQuery and SQL Server, statements that declare or set variables, or
/// use blocks and loops, depend on each other.
fn runs_as_script(dialect: Dialect, sql: &str, ranges: &[std::ops::Range<usize>]) -> bool {
    matches!(dialect, Dialect::BigQuery | Dialect::SqlServer)
        && ranges.len() > 1
        && ranges.iter().any(|range| {
            let first = sql[range.clone()].split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
            matches!(
                first.as_str(),
                "DECLARE" | "SET" | "BEGIN" | "IF" | "LOOP" | "WHILE" | "REPEAT" | "FOR" | "CALL" | "EXECUTE" | "RAISE"
            )
        })
}

/// The first few words of a statement, for titles.
fn first_words(sql: &str) -> String {
    let words: Vec<&str> = sql.split_whitespace().take(4).collect();
    truncate(&words.join(" "), 32)
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

impl Focusable for QueryTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("QueryTab")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &RunCurrent, window, cx| this.run(false, window, cx)))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run(true, window, cx)))
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| this.format(window, cx)))
            .on_action(cx.listener(|this, _: &SaveFavorite, window, cx| {
                this.save_favorite(window, cx)
            }))
            .on_action(cx.listener(|this, _: &CancelQuery, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &Explain, window, cx| this.explain(window, cx)))
            .on_action(cx.listener(|this, _: &ExplainWithAi, _, cx| this.ask_explain(cx)))
            .on_action(cx.listener(|this, _: &gpui_kit::component::input::Copy, window, cx| {
                let copied = this.active_grid().is_some_and(|grid| super::grid::copy_cell(&grid, cx));
                if !copied {
                    this.copy_rows(Format::Tsv, window, cx);
                }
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
                if let Some(source) = this.export_source(None, cx) {
                    export::open_dialog(source, window, cx);
                }
            }))
            .child(
                v_resizable("query-split")
                    .child(
                        resizable_panel()
                            .size(px(240.))
                            .child(Editor::new(&self.editor).bordered(false).h_full()),
                    )
                    .child(resizable_panel().child(self.render_results(cx))),
            )
    }
}

/// Highlighting for the query editor: SQL, mongosh calls (JavaScript) or
/// Redis command lines (shell-like).
pub fn editor_language(dialect: tm_core::Dialect) -> &'static str {
    match dialect {
        tm_core::Dialect::Mongo => "javascript",
        tm_core::Dialect::Redis => "bash",
        _ => "sql",
    }
}

#[cfg(test)]
mod tests {
    use super::runs_as_script;
    use tm_core::Dialect;

    #[test]
    fn bigquery_scripts_run_whole() {
        let script = "DECLARE n INT64 DEFAULT 3;\nSELECT n;";
        let ranges = tm_sql::split(script, Dialect::BigQuery);
        assert!(runs_as_script(Dialect::BigQuery, script, &ranges));
        assert!(!runs_as_script(Dialect::Postgres, script, &ranges));
        let tsql = "DECLARE @n int = 3; SELECT @n";
        assert!(runs_as_script(Dialect::SqlServer, tsql, &tm_sql::split(tsql, Dialect::SqlServer)));
        let plain = "SELECT 1;\nSELECT 2;";
        assert!(!runs_as_script(Dialect::BigQuery, plain, &tm_sql::split(plain, Dialect::BigQuery)));
    }
}
