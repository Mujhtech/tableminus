//! A SQL editor with its results underneath.
//!
//! ⌘↩ runs the statement under the cursor (or the selection), ⌘⇧↩ runs
//! everything. Each statement that returns rows gets its own result tab.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Editor, EditorState, Enter, IndentInline, Input, InputEvent, InputState, TabSize},
        kbd::Kbd,
        resizable_panel,
        spinner::Spinner,
        tab::{Tab, TabBar},
        table::{TableEvent, TableState},
        v_flex, v_resizable,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{Ask, ConnectionConfig, Database, Dialect, QueryResult, TableInfo, TableKind};
use tm_edit::{ChangeSet, Pending, Target};
use tm_export::Format;
use tm_store::{CompleteKey, EditorSettings, Favorite, HistoryEntry};

use super::{
    ErrorReport,
    actions::*,
    completion::{SharedSchema, SqlCompletions},
    export::{self, ExportSource},
    grid::{DataCells as _, ResultGrid},
    guard::Guard,
    inspector::{Inspector, Subject},
};
use crate::state::AppState;

pub enum QueryTabEvent {
    /// History or favourites changed; the sidebar should reload them.
    Saved,
    /// Fix with AI, or Explain with AI.
    Ask(super::assistant::Ask),
    /// The text changed (the open tabs are remembered with it).
    Edited,
    /// A statement that ran made, changed or dropped something the
    /// sidebar lists.
    SchemaChanged,
}

impl EventEmitter<QueryTabEvent> for QueryTab {}

struct ResultView {
    title: SharedString,
    rows: usize,
    /// The statement had more rows than the limit let it keep.
    more: bool,
    grid: Entity<TableState<ResultGrid>>,
    /// The grid drawn on its own, so typing in the editor doesn't draw it.
    view: Entity<super::grid::GridView>,
    /// The statement whose rows these are.
    statement: String,
    /// Where edits to its rows go, when they come straight from one table.
    edit: Option<EditTarget>,
    /// How many rows have pending edits, as last seen.
    changes: usize,
    _subscriptions: [Subscription; 2],
}

/// The table a result's rows are written back to, as a table tab's are.
#[derive(Clone)]
struct EditTarget {
    table: TableInfo,
    primary_key: Vec<String>,
    /// The type of each of the result's columns, in its order.
    types: Vec<String>,
}

/// What a statement that returned no rows did.
struct Message {
    statement: String,
    affected: Option<u64>,
}

/// A statement of a run, and its result and whether rows past the limit
/// were left, or the error.
type Outcome = (String, Result<(QueryResult, bool), ErrorReport>);

/// The statement that failed in the last run, shown where results go.
#[derive(Clone)]
struct Failure {
    /// "Query failed", or "Statement 2 of 3 failed".
    title: SharedString,
    statement: String,
    error: ErrorReport,
    /// The table it named that the database doesn't have, and the ones
    /// with names close to it.
    meant: Option<(String, Vec<String>)>,
}

pub struct QueryTab {
    db: Arc<dyn Database>,
    /// The connection's tables, for autocomplete and for "Did you mean".
    schema: SharedSchema,
    config: ConnectionConfig,
    pub title: SharedString,
    pub editor: Entity<EditorState>,
    focus_handle: FocusHandle,
    results: Vec<ResultView>,
    /// Which result shows; one past the last, this run's messages or error
    /// beside a result kept for its edits.
    active_result: usize,
    /// The first result was kept from an earlier run: its edits wait to be
    /// committed or discarded.
    kept: bool,
    /// The right panel's view of the selected result row.
    inspector: Inspector,
    running: bool,
    status: Option<(bool, SharedString)>,
    /// The statement that failed in the last run, and what the server said.
    failure: Option<Failure>,
    /// The last plan shown: its statement, and the plan as text.
    plan: Option<(String, String)>,
    /// The SQL of the results shown when the row limit cut one of them and
    /// it only reads, to run again in full.
    cut: Option<String>,
    /// The `.sql` file the query was opened from or saved to.
    pub path: Option<PathBuf>,
    /// Edited since it was opened or saved.
    pub modified: bool,
    /// Tab took the completion: the Enter it sends is the editor's.
    taking_completion: bool,
    /// What was typed for each query parameter, offered again next run.
    param_values: HashMap<String, String>,
    /// Writes the file a moment after the last edit, when Preferences say.
    _autosave: Task<()>,
    /// Counts runs, so a run's timeout leaves later ones alone.
    runs: u64,
    /// The run in progress went past Preferences' query timeout and was
    /// cancelled.
    timed_out: bool,
    _timeout: Task<()>,
    /// What each statement of the last run did, when none returned rows.
    messages: Vec<Message>,
    /// The row limit of the last run, to load a result again after a commit.
    limit: Option<usize>,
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
        let typing = AppState::settings(cx).editor;
        let tables = schema.clone();
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language(editor_language(dialect))
                .line_number(true)
                .tab_size(tab_size(&typing))
                .auto_close(typing.close_pairs)
                .default_value(sql);
            editor.lsp_mut().completion_provider = Some(Rc::new(SqlCompletions {
                schema,
                dialect,
                statements: Default::default(),
            }));
            editor.lsp_mut().set_completion_highlighter(Rc::new(super::completion::highlight));
            editor
        });
        let subscriptions = vec![
            // Preferences → Editor, as they change.
            cx.observe_global_in::<AppState>(window, |this, window, cx| this.follow_settings(window, cx)),
            cx.subscribe_in(
                &editor,
                window,
                // ⌘↩ and ⇧⌘↩ come as RunCurrent and RunAll: the editor passes
                // them on as well as saying PressEnter, which would run twice.
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        if !this.modified {
                            this.modified = true;
                            cx.notify();
                        }
                        cx.emit(QueryTabEvent::Edited);
                        this.autosave(window, cx);
                    }
                    _ => {}
                },
            ),
        ];
        Self {
            db,
            schema: tables,
            config,
            title: title.into(),
            editor,
            focus_handle: cx.focus_handle(),
            results: vec![],
            active_result: 0,
            kept: false,
            inspector: Inspector::default(),
            running: false,
            status: None,
            failure: None,
            plan: None,
            cut: None,
            path: None,
            modified: false,
            taking_completion: false,
            param_values: HashMap::new(),
            _autosave: Task::ready(()),
            runs: 0,
            timed_out: false,
            _timeout: Task::ready(()),
            messages: Vec::new(),
            limit: None,
            _subscriptions: subscriptions,
        }
    }

    /// Indent and close pairs as Preferences say.
    fn follow_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typing = AppState::settings(cx).editor;
        self.editor.update(cx, |editor, cx| {
            editor.set_tab_size(tab_size(&typing), cx);
            editor.set_auto_close(typing.close_pairs, window, cx);
        });
    }

    /// Whether the editor's list of completions is open.
    fn completing(&self, cx: &App) -> bool {
        self.editor.read(cx).completion_menu_state().open
    }

    /// A key about to type into the editor: a space, bracket or comma ends
    /// a word, which goes into capitals if it is a keyword; a closing quote
    /// or bracket ends a name, and its completions.
    fn before_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.function {
            return;
        }
        let typed = keystroke.key_char.as_deref();
        // Typed over the one the editor added, a closing quote or bracket
        // only moves the cursor, which leaves the list open past the name.
        if typed.is_some_and(|c| matches!(c, "\"" | "'" | "`" | ")" | "]" | "}")) {
            self.editor.update(cx, |editor, cx| editor.dismiss_completion_overlay(cx));
        }
        let ends_word =
            keystroke.key == "space" || typed.is_some_and(|c| matches!(c, "(" | ")" | "," | ";"));
        if ends_word {
            self.capitalize_keyword(window, cx);
        }
    }

    /// Tab takes the completion picked, unless only Enter does; else it
    /// ends a word as it indents.
    fn before_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.completing(cx) {
            return self.capitalize_keyword(window, cx);
        }
        if AppState::settings(cx).editor.complete_with != CompleteKey::Enter {
            cx.stop_propagation();
            self.taking_completion = true;
            window.dispatch_action(Box::new(Enter { secondary: false, shift: false }), cx);
        }
    }

    /// Enter takes the completion picked, unless only Tab does: then it
    /// closes the list and starts a new line.
    fn before_enter(&mut self, enter: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.taking_completion) || enter.secondary {
            return;
        }
        if self.completing(cx) {
            if AppState::settings(cx).editor.complete_with != CompleteKey::Tab {
                return;
            }
            self.editor.update(cx, |editor, cx| editor.dismiss_completion_overlay(cx));
        }
        self.capitalize_keyword(window, cx);
    }

    /// The keyword just typed, in capitals (Preferences → Editor).
    fn capitalize_keyword(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !AppState::settings(cx).editor.uppercase_keywords {
            return;
        }
        let dialect = self.db.dialect();
        self.editor.update(cx, |editor, cx| {
            let caret = editor.selected_range();
            if !caret.is_empty() {
                return;
            }
            let text = editor.text().to_string();
            let Some(word) = tm_sql::keyword_before(&text, caret.start, dialect) else {
                return;
            };
            editor.set_selected_range(word.clone(), cx);
            editor.replace(text[word].to_ascii_uppercase(), window, cx);
            editor.set_selected_range(caret, cx);
        });
    }

    /// The tab shows `path`, whose text it holds.
    pub fn set_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.title = file_title(&path).into();
        self.path = Some(path);
        self.modified = false;
        cx.notify();
    }

    /// ⌘S: write the query to its file, asking where the first time.
    /// ⌘/: comment the lines the selection touches (the cursor's line when
    /// none), or uncomment them, as one edit to undo.
    fn toggle_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(marker) = tm_sql::line_comment(self.db.dialect()) else {
            return;
        };
        self.editor.update(cx, |editor, cx| {
            let text = editor.text().to_string();
            let selected = editor.selected_range();
            let start = text[..selected.start].rfind('\n').map_or(0, |at| at + 1);
            // A selection ending at a line's start leaves that line out.
            let mut end = selected.end;
            if end > selected.start && text[..end].ends_with('\n') {
                end -= 1;
            }
            let end = text[end..].find('\n').map_or(text.len(), |at| end + at);
            let lines = tm_sql::toggle_comments(&text[start..end], marker);
            let grown = lines.len() as isize - (end - start) as isize;
            editor.set_selected_range(start..end, cx);
            editor.replace(lines.clone(), window, cx);
            if selected.is_empty() {
                let caret = (selected.start as isize + grown).max(start as isize) as usize;
                editor.set_selected_range(caret..caret, cx);
            } else {
                editor.set_selected_range(start..start + lines.len(), cx);
            }
        });
    }

    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.path.clone() {
            Some(path) => self.write_to(path, window, cx),
            None => self.save_as(window, cx),
        }
    }

    pub fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let directory = match &self.path {
            Some(path) => path.parent().map(Path::to_path_buf).unwrap_or_default(),
            None => super::export::dirs_documents(),
        };
        let suggested = match &self.path {
            Some(path) => file_title(path),
            None => format!("{}.sql", self.title),
        };
        let path = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = path.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.write_to(path, window, cx)).ok();
        })
        .detach();
    }

    /// Write the query back to its file shortly, if it has one and
    /// Preferences → Editor say so; typing on puts it off.
    fn autosave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.path.is_none() || !AppState::settings(cx).editor.autosave_files {
            return;
        }
        self._autosave = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(800)).await;
            this.update_in(cx, |this, window, cx| {
                if let Some(path) = this.path.clone().filter(|_| this.modified) {
                    this.write_to(path, window, cx);
                }
            })
            .ok();
        });
    }

    fn write_to(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        match std::fs::write(&path, text) {
            Ok(()) => self.set_file(path, cx),
            Err(err) => window.push_toast(Toast::error(format!("Couldn't save {}: {err}", path.display())), cx),
        }
    }

    /// Unsaved edits to a file: closing the tab should ask.
    pub fn unsaved(&self) -> bool {
        self.modified && self.path.is_some()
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

    /// The table a server said doesn't exist, and those of the connection's
    /// that might have been meant.
    fn tables_meant(&self, message: &str) -> Option<(String, Vec<String>)> {
        let missing = tm_sql::missing_table(message)?;
        let schema = self.schema.borrow().clone();
        let names: Vec<String> = tm_sql::similar_names(&missing, schema.iter().map(|t| t.table.name.as_str()))
            .into_iter()
            .map(str::to_string)
            .collect();
        (!names.is_empty()).then_some((missing, names))
    }

    /// Did you mean: the statement that failed, with `name` for the table
    /// it named, in its place in the editor, to run again.
    fn use_table(&mut self, missing: &str, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(failure) = self.failure.as_mut() else {
            return;
        };
        let Some(fixed) = tm_sql::rename_table(&failure.statement, self.db.dialect(), missing, name) else {
            return;
        };
        let old = std::mem::replace(&mut failure.statement, fixed.clone());
        failure.meant = None;
        self.put_query(&fixed, Some(&old), window, cx);
    }

    /// Fix with AI: the statement that failed, and the error.
    fn ask_fix(&mut self, cx: &mut Context<Self>) {
        if let Some(Failure { statement: query, error, .. }) = self.failure.clone() {
            cx.emit(QueryTabEvent::Ask(super::assistant::Ask::Fix { query, error: error.full_text() }));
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
        let limit = Some(AppState::settings(cx).query_rows).filter(|&rows| rows > 0);
        let typing = AppState::settings(cx).editor;
        let found = match typing.params {
            true => tm_sql::params(&sql, dialect, typing.param_style, typing.params_in_strings),
            false => Vec::new(),
        };
        if found.is_empty() {
            return self.run_sql(sql, limit, window, cx);
        }
        // Ask for each name once, in the order they first appear.
        let mut names: Vec<String> = Vec::new();
        for param in &found {
            if !names.contains(&param.name) {
                names.push(param.name.clone());
            }
        }
        let weak = cx.entity().downgrade();
        let on_ok = move |values: HashMap<String, String>, window: &mut Window, cx: &mut App| {
            let bound = tm_sql::bind(&sql, &found, &values);
            weak.update(cx, |tab, cx| {
                tab.param_values.extend(values);
                tab.run_sql(bound, limit, window, cx);
            })
            .ok();
        };
        super::params_dialog::open(names, typing.param_style, &self.param_values, on_ok, window, cx);
    }

    /// Run `sql`, keeping at most `limit` rows of each result, once the
    /// connection's safe mode allows: at once, after a confirmation or its
    /// password, or (read only) not at all for statements that write.
    fn run_sql(&mut self, sql: String, limit: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.db.dialect();
        let guard = Guard::new(&self.config);
        let writes = !tm_sql::is_read_only(&sql, dialect);
        let statements = vec![sql.clone()];
        if guard.ask_for(&statements, dialect, writes, cx) == Ask::Nothing {
            return self.execute(sql, limit, window, cx);
        }
        let weak = cx.entity().downgrade();
        let to_run = sql;
        guard.run(&statements, dialect, writes, "Run", window, cx, move |window, cx| {
            let sql = to_run.clone();
            weak.update(cx, |tab, cx| tab.execute(sql, limit, window, cx)).ok();
        });
    }

    fn execute(&mut self, sql: String, limit: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.limit = limit;
        self.running = true;
        self.status = Some((true, "Running…".into()));
        self.runs += 1;
        self.timed_out = false;
        let timeout = AppState::settings(cx).query_timeout;
        self._timeout = match timeout {
            0 => Task::ready(()),
            seconds => {
                let run = self.runs;
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(std::time::Duration::from_secs(seconds)).await;
                    this.update(cx, |this, cx| {
                        if this.running && this.runs == run {
                            this.timed_out = true;
                            this.cancel(cx);
                        }
                    })
                    .ok();
                })
            }
        };
        cx.notify();

        let db = self.db.clone();
        let store = AppState::store(cx);
        let record = AppState::settings(cx).record_history;
        let connection_id = self.config.id;
        // Which database, where a server has several to switch between.
        let database = match self.config.driver.is_file_based() {
            true => String::new(),
            false => self.config.current_database().to_string(),
        };
        let dialect = db.dialect();
        let run = sql.clone();
        let task = cx.background_spawn(async move {
            let started = Instant::now();
            let mut outcomes: Vec<Outcome> = Vec::new();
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
                let result = match limit {
                    Some(limit) => db.execute_limited(&statement, limit),
                    None => db.execute(&statement).map(|result| (result, false)),
                };
                let result = result.map_err(|e| ErrorReport::new(&e));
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
                    .record_history(
                        &HistoryEntry::now(connection_id, sql.trim(), elapsed.as_millis() as u64, ok)
                            .in_database(&database),
                    )
                    .ok();
            }
            (outcomes, elapsed)
        });

        cx.spawn_in(window, async move |this, cx| {
            let (mut outcomes, elapsed) = task.await;
            let changed = outcomes.iter().any(|(sql, result)| result.is_ok() && tm_sql::changes_schema(sql, dialect));
            this.update_in(cx, |this, window, cx| {
                this.running = false;
                this._timeout = Task::ready(());
                // Say why it stopped, before what the server said.
                if std::mem::take(&mut this.timed_out) {
                    if let Some((_, Err(err))) = outcomes.last_mut() {
                        err.message =
                            format!("Stopped after {timeout} seconds, the query timeout in Preferences. {}", err.message);
                    }
                }
                this.show_outcomes(outcomes, elapsed, Some(run), window, cx);
                if let Some((ok, summary)) = this.status.clone() {
                    crate::notify::query_finished(&this.config.name, ok, &summary, elapsed, window, cx);
                }
                cx.emit(QueryTabEvent::Saved);
                if changed {
                    cx.emit(QueryTabEvent::SchemaChanged);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Show what a run of `sql` (none for a plan) did.
    fn show_outcomes(
        &mut self,
        outcomes: Vec<Outcome>,
        elapsed: std::time::Duration,
        sql: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let statements = outcomes.len();
        let mut affected = 0;
        self.failure = None;
        let mut results = Vec::new();
        let mut messages = Vec::new();
        for (ix, (statement, outcome)) in outcomes.into_iter().enumerate() {
            match outcome {
                Ok((result, more)) if result.has_rows() => {
                    let rows = result.rows.len();
                    let grid = cx.new(|cx| {
                        let mut grid = ResultGrid::new();
                        grid.set_result(result, false);
                        let state = TableState::new(grid, window, cx).col_movable(false).cell_selectable(true);
                        let state = super::grid::follow_row_numbers(state, cx);
                        super::grid::pick_rows(state, cx)
                    });
                    let view = super::grid::GridView::new(grid.clone(), window, cx);
                    // The toolbar's count of changes follows the grid's edits.
                    let changes = cx.observe(&grid, |this, grid, cx| {
                        let n = grid.read(cx).delegate().changes.as_ref().map_or(0, |c| c.len());
                        if let Some(result) = this.results.iter_mut().find(|r| r.grid == grid) {
                            if result.changes != n {
                                result.changes = n;
                                cx.notify();
                            }
                        }
                    });
                    // A double-click edits a cell, once the rows can be.
                    let edits = cx.subscribe_in(&grid, window, |_, grid, event: &TableEvent, window, cx| {
                        if let TableEvent::DoubleClickedCell(row, col) = event {
                            let (row, col) = (*row, *col);
                            grid.update(cx, |state, cx| {
                                let col = state.delegate().data_col(col);
                                state.delegate_mut().begin_edit(row, col, window, cx)
                            });
                        }
                    });
                    results.push(ResultView {
                        title: format!("{} · {}", first_words(&statement), rows_text(rows, more)).into(),
                        rows,
                        more,
                        grid,
                        view,
                        statement: statement.clone(),
                        edit: None,
                        changes: 0,
                        _subscriptions: [changes, edits],
                    });
                }
                Ok((result, _)) => {
                    affected += result.affected.unwrap_or(0);
                    messages.push(Message { statement: statement.trim().to_string(), affected: result.affected });
                }
                Err(error) => {
                    let title = match statements {
                        1 => "Query failed".to_string(),
                        n => format!("Statement {} of {n} failed", ix + 1),
                    };
                    let meant = self.tables_meant(&error.message);
                    let statement = statement.trim().to_string();
                    self.failure = Some(Failure { title: title.into(), statement, error, meant });
                }
            }
        }
        let ms = elapsed.as_millis();
        self.status = Some(match &self.failure {
            Some(failure) => (false, format!("{} · {ms} ms", failure.title).into()),
            None => {
                let mut parts = vec![];
                if statements > 1 {
                    parts.push(format!("{statements} statements"));
                }
                match results.as_slice() {
                    [] => {}
                    [result] => parts.push(rows_text(result.rows, result.more)),
                    _ => parts.push(format!("{} result sets", results.len())),
                }
                if results.is_empty() || affected > 0 {
                    parts.push(format!("{} affected", count(affected as usize, "row")));
                }
                parts.push(format!("{ms} ms"));
                (true, parts.join(" · ").into())
            }
        });
        // A run that returned no rows says what each statement did in
        // their place (a plan, which has neither, leaves them be).
        if !results.is_empty() || self.failure.is_some() || !messages.is_empty() {
            let dialect = self.db.dialect();
            let cut = results.iter().any(|result| result.more);
            self.cut = sql.filter(|sql| cut && tm_sql::is_read_only(sql, dialect));
            self.messages = if results.is_empty() && self.failure.is_none() { messages } else { Vec::new() };
            // A result with edits not yet committed stays, first, until
            // they're committed or discarded: other queries can check them
            // meanwhile. One result's edits at a time, so the new ones are
            // read only till then.
            let kept = match self.data_changes(cx) {
                0 => None,
                _ => self.results.iter().position(|r| r.edit.is_some()).map(|ix| self.results.remove(ix)),
            };
            self.kept = kept.is_some();
            self.results = kept.into_iter().chain(results).collect();
            // This run's first result; else (past the kept one) its
            // messages or error.
            self.active_result = self.kept as usize;
            if !self.kept && self.results.len() == 1 {
                self.find_editable(0, cx);
            }
        }
    }

    /// Let the result at `ix` be edited, as a table is, when its rows come
    /// straight from one table with a primary key, every column of which
    /// it has.
    fn find_editable(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(result) = self.results.get(ix) else {
            return;
        };
        if !self.db.can_edit() {
            return;
        }
        let Some(table) = tm_sql::source_table(&result.statement, self.db.dialect()).and_then(|s| self.table_named(&s))
        else {
            return;
        };
        let grid = result.grid.clone();
        let db = self.db.clone();
        let task = cx.background_spawn({
            let table = table.clone();
            async move { db.columns(&table) }
        });
        cx.spawn(async move |this, cx| {
            let Ok(columns) = task.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(result) = this.results.iter_mut().find(|r| r.grid == grid) else {
                    return;
                };
                let primary_key: Vec<String> = columns.iter().filter(|c| c.primary_key).map(|c| c.name.clone()).collect();
                if primary_key.is_empty() {
                    return;
                }
                result.edit = result.grid.update(cx, |state, cx| {
                    let grid = state.delegate_mut();
                    let once = |name: &String| grid.columns.iter().filter(|c| *c == name).count() == 1;
                    let known = |name: &String| columns.iter().any(|c| &c.name == name);
                    if !primary_key.iter().all(once) || !grid.columns.iter().all(known) {
                        return None;
                    }
                    let types = grid
                        .columns
                        .iter()
                        .map(|name| columns.iter().find(|c| &c.name == name).map(|c| c.data_type.clone()).unwrap_or_default())
                        .collect();
                    grid.column_types = columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect();
                    grid.changes = Some(ChangeSet::new(grid.rows.len(), grid.columns.len()));
                    state.refresh(cx);
                    cx.notify();
                    Some(EditTarget { table, primary_key, types })
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The table `source` names among the connection's: a table, not a
    /// view, and only one by that name.
    fn table_named(&self, source: &tm_sql::SourceTable) -> Option<TableInfo> {
        let same = |a: &str, b: &str| if source.quoted { a == b } else { a.eq_ignore_ascii_case(b) };
        let schema = self.schema.borrow();
        let found: Vec<&TableInfo> = schema
            .iter()
            .map(|t| &t.table)
            .filter(|t| same(&t.name, &source.name))
            .filter(|t| match (&source.schema, &t.schema) {
                (Some(wanted), Some(schema)) => wanted.eq_ignore_ascii_case(schema),
                (Some(_), None) => false,
                (None, _) => true,
            })
            .collect();
        match found.as_slice() {
            [table] if table.kind == TableKind::Table => Some((*table).clone()),
            [_] => None,
            // Not listed yet: as the statement names it.
            [] if schema.is_empty() => Some(TableInfo {
                schema: source.schema.clone(),
                name: source.name.clone(),
                kind: TableKind::Table,
            }),
            _ => None,
        }
    }

    /// The result whose rows can be edited: one straight from a table.
    fn edited(&self) -> Option<&ResultView> {
        self.results.iter().find(|r| r.edit.is_some())
    }

    /// How many rows of its result have pending edits. They wait with every
    /// open table's: the toolbar commits, previews and discards them all.
    pub(super) fn data_changes(&self, cx: &App) -> usize {
        self.edited().map_or(0, |r| r.grid.read(cx).delegate().changes.as_ref().map_or(0, |c| c.len()))
    }

    /// The table its result's edits go to.
    pub(super) fn edited_table(&self) -> Option<String> {
        self.edited_info().map(TableInfo::display_name)
    }

    /// The table its result's edits go to, as the sidebar lists it.
    pub(super) fn edited_info(&self) -> Option<&TableInfo> {
        self.edited().and_then(|r| r.edit.as_ref()).map(|edit| &edit.table)
    }

    pub(super) fn dialect(&self) -> Dialect {
        self.db.dialect()
    }

    /// Run `f` with the pending edits and what they apply to.
    fn with_changes<R>(&self, cx: &App, f: impl FnOnce(&ChangeSet, &Target) -> R) -> Option<R> {
        let result = self.edited()?;
        let edit = result.edit.as_ref()?;
        let delegate = result.grid.read(cx).delegate();
        let changes = delegate.changes.as_ref()?;
        let target = Target {
            dialect: self.db.dialect(),
            table: &edit.table,
            columns: &delegate.columns,
            primary_key: &edit.primary_key,
            rows: &delegate.rows,
            types: &edit.types,
        };
        Some(f(changes, &target))
    }

    /// The statements committing would run, or why it can't.
    pub(super) fn pending_statements(&self, cx: &App) -> Result<Vec<String>, String> {
        self.with_changes(cx, |changes, target| changes.statements(target).map_err(|e| e.to_string()))
            .unwrap_or(Ok(vec![]))
    }

    /// Each pending edit, with the statements it makes.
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

    /// Run `f` on the edited result's grid.
    fn update_edited<R>(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut ResultGrid) -> R) -> Option<R> {
        let grid = self.edited()?.grid.clone();
        let out = grid.update(cx, |state, cx| {
            let out = f(state.delegate_mut());
            state.refresh(cx);
            cx.notify();
            out
        });
        cx.notify();
        Some(out)
    }

    /// For scripted runs: type `text` into a cell of the editable result.
    pub(super) fn set_text(&mut self, row: usize, col: usize, text: String, cx: &mut Context<Self>) {
        self.update_edited(cx, |grid| grid.set_text(row, col, text));
    }

    /// Leave one edit out of the commit.
    pub(super) fn revert_change(&mut self, change: Pending, cx: &mut Context<Self>) {
        self.update_edited(cx, |grid| {
            if let Some(changes) = &mut grid.changes {
                changes.revert(change);
            }
        });
    }

    /// End the cell being typed in, so what's typed counts.
    pub(super) fn finish_edit(&mut self, cx: &mut Context<Self>) {
        let Some(grid) = self.edited().map(|r| r.grid.clone()) else {
            return;
        };
        grid.update(cx, |state, cx| {
            state.delegate_mut().commit_edit(cx);
            cx.notify();
        });
    }

    /// Hold the pending edits as they are while a commit runs them.
    pub(super) fn freeze(&mut self, frozen: bool, cx: &mut Context<Self>) {
        self.update_edited(cx, |grid| {
            if let Some(changes) = &mut grid.changes {
                changes.freeze(frozen);
            }
        });
    }

    /// Committed with the rest (the toolbar's Commit): drop the edits and
    /// load the rows again, as they now are.
    pub(super) fn committed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_edited(cx, |grid| {
            if let Some(changes) = &mut grid.changes {
                changes.clear();
            }
        });
        if let Some(grid) = self.edited().map(|r| r.grid.clone()) {
            self.reload_result(grid, window, cx);
        }
    }

    /// Drop the pending edits, handing them back with the rows they were
    /// made on, so Undo can put them back.
    pub(super) fn take_changes(&mut self, cx: &mut Context<Self>) -> Option<(u64, ChangeSet)> {
        self.update_edited(cx, |grid| {
            grid.cancel_edit();
            let rows = grid.generation;
            let changes = grid.changes.as_mut().filter(|c| !c.is_empty())?;
            let taken = changes.clone();
            changes.clear();
            Some((rows, taken))
        })
        .flatten()
    }

    /// Put back what [`Self::take_changes`] dropped; not once the result
    /// holds other rows, or has edits again.
    pub(super) fn restore_changes(&mut self, rows: u64, changes: ChangeSet, cx: &mut Context<Self>) -> bool {
        self.update_edited(cx, |grid| {
            let fresh = grid.changes.as_ref().is_some_and(|c| c.is_empty());
            if grid.generation != rows || !fresh {
                return false;
            }
            grid.changes = Some(changes);
            true
        })
        .unwrap_or(false)
    }

    /// Run a result's statement again, for its rows as they now are.
    fn reload_result(&mut self, grid: Entity<TableState<ResultGrid>>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(result) = self.results.iter().find(|r| r.grid == grid) else {
            return;
        };
        let (db, statement, limit) = (self.db.clone(), result.statement.clone(), self.limit);
        let task = cx.background_spawn(async move {
            match limit {
                Some(limit) => db.execute_limited(&statement, limit),
                None => db.execute(&statement).map(|result| (result, false)),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let loaded = task.await;
            this.update_in(cx, |this, window, cx| {
                let Some(result) = this.results.iter_mut().find(|r| r.grid == grid) else {
                    return;
                };
                match loaded {
                    Ok((rows, more)) => {
                        result.rows = rows.rows.len();
                        result.more = more;
                        result.title =
                            format!("{} · {}", first_words(&result.statement), rows_text(result.rows, more)).into();
                        grid.update(cx, |state, cx| {
                            state.delegate_mut().set_result(rows, true);
                            state.refresh(cx);
                            cx.notify();
                        });
                    }
                    Err(err) => {
                        let text = format!("Couldn't load the rows again: {}", super::error_text(&err));
                        window.push_toast(Toast::error(text), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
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
            let result = db.explain(&sql).map_err(|e| ErrorReport::new(&e));
            let plan = result.as_ref().ok().map(|result| (sql.clone(), plan_text(result)));
            let outcome = (format!("EXPLAIN {sql}"), result.map(|result| (result, false)));
            (vec![outcome], started.elapsed(), plan)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (outcomes, elapsed, plan) = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = false;
                if plan.is_some() {
                    this.plan = plan;
                }
                this.show_outcomes(outcomes, elapsed, None, window, cx);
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
        let indent = AppState::settings(cx).editor;
        let formatted = tm_sql::format_indented(&text, indent.hard_tabs, indent.indent_width);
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
        let rows = grid.read(cx).target_rows();
        if rows.is_empty() {
            return;
        }
        if let Some(source) = self.export_source(Some(rows), cx) {
            export::copy(&source, format, window, cx);
        }
    }

    /// Where the results would be: the error in full, or, above results of
    /// the statements before it, in a line.
    fn render_failure(&self, failure: &Failure, ai: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (danger, muted, mono) = (theme.danger, theme.muted_foreground, theme.mono_font_family.clone());
        let fix = ai.then(|| {
            Button::new("fix-ai")
                .small()
                .icon(IconName::MessageSquareText)
                .label("Fix with AI")
                .tooltip("Ask the assistant why it failed, and for a query that works")
                .on_click(cx.listener(|this, _, _, cx| this.ask_fix(cx)))
        });
        let error = &failure.error;
        let codes = error.codes();
        if self.active_grid().is_some() {
            let message: SharedString = error.message.split_whitespace().collect::<Vec<_>>().join(" ").into();
            let full = error.full_text();
            return h_flex()
                .id("failure")
                .flex_shrink_0()
                .px_3()
                .py_1()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .bg(danger.opacity(0.06))
                .text_xs()
                .child(Icon::new(IconName::CircleX).xsmall().text_color(danger))
                .child(div().flex_shrink_0().font_semibold().text_color(danger).child(failure.title.clone()))
                .child(div().flex_1().min_w_0().truncate().child(message))
                .when_some(codes, |d, codes| {
                    d.child(div().flex_shrink_0().font_family(mono.clone()).text_color(muted).child(codes))
                })
                .tooltip(move |window, cx| super::tip::text(&full, window, cx))
                .children(fix.map(|button| button.ghost().xsmall()))
                .into_any_element();
        }
        let copied = error.full_text();
        let server = error.server.clone().unwrap_or_default();
        // A message of several lines may point at its statement with a
        // caret (DuckDB's), which lines up only in a fixed width.
        let fixed = error.message.contains('\n');
        // Detail and Hint, as Postgres gives them.
        let note = |label: &'static str, text: String| {
            h_flex()
                .items_start()
                .gap_2()
                .text_sm()
                .child(div().w(px(44.)).flex_shrink_0().text_color(muted).child(label))
                .child(div().flex_1().min_w_0().child(text))
        };
        v_flex()
            .id("failure")
            .size_full()
            .overflow_y_scroll()
            .px_4()
            .py_3()
            .gap_2p5()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::CircleX).small().text_color(danger))
                    .child(div().text_sm().font_semibold().child(failure.title.clone())),
            )
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(danger.opacity(0.3))
                    .bg(danger.opacity(0.06))
                    .child(div().text_sm().when(fixed, |d| d.font_family(mono.clone())).child(error.message.clone()))
                    .when_some(codes, |d, codes| {
                        d.child(div().text_xs().font_family(mono.clone()).text_color(muted).child(codes))
                    }),
            )
            .when_some(server.detail, |d, detail| d.child(note("Detail", detail)))
            .when_some(server.hint, |d, hint| d.child(note("Hint", hint)))
            .when_some(failure.meant.clone(), |d, (missing, names)| {
                d.child(
                    h_flex()
                        .gap_1p5()
                        .text_sm()
                        .child(div().text_color(muted).child("Did you mean"))
                        .children(names.into_iter().enumerate().map(|(ix, name)| {
                            let missing = missing.clone();
                            Button::new(("meant", ix))
                                .xsmall()
                                .outline()
                                .label(name.clone())
                                .tooltip(format!("Use {name} in place of {missing}"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.use_table(&missing, &name, window, cx)
                                }))
                        }))
                        .child(div().ml(px(-3.)).text_color(muted).child("?")),
                )
            })
            .child(
                h_flex()
                    .gap_1p5()
                    .text_xs()
                    .text_color(muted)
                    .child(div().flex_shrink_0().child("In"))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(mono)
                            .child(failure.statement.split_whitespace().collect::<Vec<_>>().join(" ")),
                    ),
            )
            .child(
                h_flex()
                    .pt_1()
                    .gap_2()
                    .children(fix)
                    .child(
                        Button::new("copy-error")
                            .small()
                            .ghost()
                            .icon(IconName::Copy)
                            .label("Copy Error")
                            .on_click(cx.listener(move |_, _, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                                window.push_toast(Toast::success("Copied the error"), cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Before anything has run: how to run it.
    /// What each statement of a run that returned no rows did, as
    /// TablePlus lists it: "Query 1 OK", the statement, and the rows it
    /// changed.
    fn render_messages(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, success, mono) = (theme.muted_foreground, theme.success, theme.mono_font_family.clone());
        let lines = self.messages.iter().enumerate().map(|(ix, message)| {
            let did = match message.affected {
                Some(n) => format!("{} affected", count(n as usize, "row")),
                None => "Done".to_string(),
            };
            let statement = message.statement.split_whitespace().collect::<Vec<_>>().join(" ");
            h_flex()
                .id(("message", ix))
                .w_full()
                .gap_2()
                .py_1()
                .child(Icon::new(IconName::CircleCheck).size(px(14.)).text_color(success))
                .child(div().flex_shrink_0().text_sm().font_medium().child(format!("Query {} OK", ix + 1)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_xs()
                        .font_family(mono.clone())
                        .text_color(muted)
                        .child(statement),
                )
                .child(div().flex_shrink_0().text_sm().child(did))
        });
        v_flex()
            .id("messages")
            .size_full()
            .overflow_y_scroll()
            .px_4()
            .py_3()
            .gap_1()
            .children(lines)
    }

    fn render_hint(&self, cx: &App) -> impl IntoElement {
        // Keys in a column of their own, so the words line up: ⌘ on macOS,
        // Ctrl elsewhere (`secondary-`).
        let os = cx.platform_info().os;
        let line = |keys: &'static str, text: &'static str| {
            h_flex()
                .gap_2()
                .child(
                    h_flex()
                        .w(px(48.))
                        .justify_end()
                        .child(Kbd::new(Keystroke::parse_with_os(keys, os).expect("a keystroke"))),
                )
                .child(text)
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(
                v_flex()
                    .gap_2()
                    .child(line("secondary-enter", "runs the statement under the cursor"))
                    .child(line("secondary-shift-enter", "runs every statement")),
            )
    }

    fn render_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // The assistant's buttons show once a provider is set.
        let ai = AppState::settings(cx).ai.provider.is_some();
        let failure = self.failure.as_ref().map(|failure| self.render_failure(failure, ai, cx));
        let hint = (self.failure.is_none() && self.results.is_empty() && self.messages.is_empty() && !self.running)
            .then(|| self.render_hint(cx));
        let messages = (self.failure.is_none() && self.active_grid().is_none() && !self.messages.is_empty())
            .then(|| self.render_messages(cx));
        // Beside a result kept for its edits, a run that returned no rows
        // has a tab of its own for what it said.
        let said = match &self.failure {
            Some(failure) => Some(failure.title.clone()),
            None => (!self.messages.is_empty()).then(|| "Messages".into()),
        };
        let said = said.filter(|_| self.kept && self.results.len() == 1);
        let tabs = self
            .results
            .iter()
            .map(|result| match result.changes {
                0 => result.title.clone(),
                n => format!("{} · {} pending", result.title, count(n, "change")).into(),
            })
            .chain(said)
            .map(|label| Tab::new().label(label))
            .collect::<Vec<_>>();
        v_flex()
            .size_full()
            .when(tabs.len() > 1, |d| {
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
                v_flex()
                    .flex_1()
                    .overflow_hidden()
                    .children(failure)
                    .children(hint)
                    .children(messages)
                    .when_some(self.results.get(self.active_result), |d, result| {
                        d.child(div().flex_1().overflow_hidden().child(super::grid::cached(result.view.clone())))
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
                                .icon(IconName::MessageSquareText)
                                .tooltip_with_action("Explain the query with AI", &ExplainWithAi, Some("QueryTab"))
                                .on_click(cx.listener(|this, _, _, cx| this.ask_explain(cx))),
                        )
                    })
                    .when(self.db.dialect().is_sql(), |d| {
                        d.child(
                            Button::new("format")
                                .ghost()
                                .small()
                                .icon(IconName::ListIndentIncrease)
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
                                .icon(IconName::Upload)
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
                    .when_some(self.cut.clone().filter(|_| !self.running), |d, sql| {
                        d.child(
                            Button::new("show-all-rows")
                                .ghost()
                                .xsmall()
                                .label("Show All Rows")
                                .tooltip("Run the query again without the row limit (set in Settings)")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.run_sql(sql.clone(), None, window, cx)
                                })),
                        )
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
                                    move |window, cx| super::tip::text(&message, window, cx)
                                })
                                // One line: some servers' errors span several.
                                .child(message.split_whitespace().collect::<Vec<_>>().join(" ")),
                        )
                    })
            )
    }
}

/// "1 row", "3 rows".
fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// "3 rows", or "first 1000 rows" when the statement had `more`.
fn rows_text(rows: usize, more: bool) -> String {
    let rows = count(rows, "row");
    if more { format!("first {rows}") } else { rows }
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

/// A file's name, as its tab shows it.
fn file_title(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("QueryTab")
            .track_focus(&self.focus_handle)
            .size_full()
            // Enter accepts a suggestion, but the completion menu lets the key
            // go on and the editor would add a line after it too: hand Enter
            // to the menu here, and stop it where the menu took it.
            .capture_action(cx.listener(|this, enter: &gpui_kit::component::input::Enter, window, cx| {
                let taken = this.editor.update(cx, |editor, cx| {
                    editor.route_overlay_action(Box::new(enter.clone()), window, cx)
                });
                if taken {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &RunCurrent, window, cx| this.run(false, window, cx)))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run(true, window, cx)))
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| this.format(window, cx)))
            .on_action(cx.listener(|this, _: &SaveFavorite, window, cx| {
                this.save_favorite(window, cx)
            }))
            // ⌘S commits pending edits, as in a table: with every open
            // table's, through the toolbar's Commit. Else it saves.
            .on_action(cx.listener(|this, _: &SaveQuery, window, cx| {
                if this.data_changes(cx) > 0 {
                    window.dispatch_action(Box::new(Commit), cx);
                } else {
                    this.save(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SaveQueryAs, window, cx| this.save_as(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleComment, window, cx| this.toggle_comment(window, cx)))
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
                        resizable_panel().size(px(240.)).child(
                            div()
                                .size_full()
                                .capture_key_down(cx.listener(|this, event, window, cx| this.before_key(event, window, cx)))
                                .capture_action(cx.listener(|this, _: &IndentInline, window, cx| this.before_tab(window, cx)))
                                .capture_action(cx.listener(|this, enter: &Enter, window, cx| {
                                    this.before_enter(enter, window, cx)
                                }))
                                .child(
                                    Editor::new(&self.editor)
                                        .bordered(false)
                                        .h_full()
                                        .line_height(relative(crate::state::Look::get(cx).line_height)),
                                ),
                        ),
                    )
                    .child(resizable_panel().child(self.render_results(cx))),
            )
    }
}

/// The editor's indent, as Preferences → Editor say.
fn tab_size(editor: &EditorSettings) -> TabSize {
    TabSize { tab_size: editor.indent_width as usize, hard_tabs: editor.hard_tabs }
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
