//! Compare Structure: this database's tables and views against another's
//! (a saved connection of the same engine, at any of its databases), and
//! the statements that make this one match: opened in a query tab to
//! review and run, or run from the dialog once confirmed.

use std::{
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Editor, EditorState, Input, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{ConnectionConfig, Database, TableInfo, TableKind, TableStructure};
use tm_schema::{Difference, Side, Status};

use super::{
    plural, sql_dialog,
    toast::{Toast, ToastExt as _},
};
use crate::state::AppState;

/// What opens the script in a query tab on this connection.
pub type OnOpen = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// What's told once the script ran here, whether it all went in or not.
pub type OnChanged = Rc<dyn Fn(&mut Window, &mut App)>;

/// The dialog, for `db` (the database the statements change).
pub fn open(
    db: Arc<dyn Database>,
    config: ConnectionConfig,
    on_open: OnOpen,
    on_changed: OnChanged,
    window: &mut Window,
    cx: &mut App,
) -> Entity<CompareView> {
    let view = cx.new(|cx| CompareView::new(db, config, on_open, on_changed, window, cx));
    let content = view.clone();
    window.open_dialog(cx, move |dialog, _, _| dialog.title("Compare Structure").w(px(920.)).child(content.clone()));
    view
}

enum Phase {
    Ready,
    Reading,
    Compared { diffs: Vec<Difference>, chosen: Vec<bool> },
    Failed(SharedString),
}

pub struct CompareView {
    db: Arc<dyn Database>,
    config: ConnectionConfig,
    /// Saved connections of the same engine, passwords left out.
    others: Vec<ConnectionConfig>,
    other: Option<u64>,
    database: Entity<InputState>,
    phase: Phase,
    /// What it's reading, while it reads.
    progress: Arc<Mutex<String>>,
    script: Entity<EditorState>,
    /// The chosen differences' statements, as the editor shows them.
    sql: String,
    /// The database compared with, as `label` names it.
    against: String,
    on_open: OnOpen,
    on_changed: OnChanged,
}

impl CompareView {
    fn new(
        db: Arc<dyn Database>,
        config: ConnectionConfig,
        on_open: OnOpen,
        on_changed: OnChanged,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let others: Vec<ConnectionConfig> =
            AppState::store(cx).connection_list().into_iter().filter(|c| c.driver == config.driver).collect();
        // Another connection first; this one, at another database, when
        // there's no other.
        let other = others.iter().find(|c| c.id != config.id).or(others.first()).map(|c| c.id);
        let database = cx.new(|cx| InputState::new(window, cx).placeholder("Database"));
        let script = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true));
        let mut view = Self {
            db,
            config,
            others,
            other: None,
            database,
            phase: Phase::Ready,
            progress: Arc::default(),
            script,
            sql: String::new(),
            against: String::new(),
            on_open,
            on_changed,
        };
        view.choose(other, window, cx);
        view
    }

    fn chosen(&self) -> Option<&ConnectionConfig> {
        self.others.iter().find(|c| Some(c.id) == self.other)
    }

    /// Compare with the saved connection `id`, at its own database (none
    /// filled in when it's this connection: another one is wanted).
    fn choose(&mut self, id: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        self.other = id;
        let database = match self.chosen() {
            Some(c) if c.id == self.config.id => String::new(),
            Some(c) => c.current_database().to_string(),
            None => String::new(),
        };
        self.database.update(cx, |input, cx| input.set_value(database, window, cx));
        self.phase = Phase::Ready;
        cx.notify();
    }

    /// Scripted runs: the saved connection `name`, at `database` when given,
    /// compared right away.
    pub fn compare_with(&mut self, name: &str, database: &str, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.others.iter().find(|c| c.name == name).map(|c| c.id);
        self.choose(id, window, cx);
        if !database.is_empty() {
            self.database.update(cx, |input, cx| input.set_value(database.to_string(), window, cx));
        }
        self.start(window, cx);
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(base) = self.other.and_then(|id| AppState::store(cx).connection(id)) else {
            self.phase = Phase::Failed("Choose a saved connection to compare with.".into());
            cx.notify();
            return;
        };
        let database = self.database.read(cx).value().trim().to_string();
        let other = match base.driver.is_file_based() || database.is_empty() {
            true => base,
            false => base.with_database(&database),
        };
        let name = label(&other);
        self.against = name.clone();
        *self.progress.lock().unwrap() = format!("Connecting to {name}…");
        self.phase = Phase::Reading;
        cx.notify();
        let (db, progress, d) = (self.db.clone(), self.progress.clone(), self.db.dialect());
        let here = self.config.current_database().to_string();
        let task = cx.background_spawn(async move {
            let theirs = tm_connect::connect(&other)?;
            let source = read(&*theirs, &progress, &name)?;
            let target = read(&*db, &progress, "this database")?;
            let there = other.current_database().to_string();
            anyhow::Ok(tm_schema::compare(
                d,
                &Side { database: &there, tables: &source },
                &Side { database: &here, tables: &target },
            ))
        });
        cx.spawn_in(window, async move |this, cx| {
            let compared = task.await;
            this.update_in(cx, |this, window, cx| {
                this.phase = match compared {
                    // Drops wait to be ticked: they lose data.
                    Ok(diffs) => {
                        let chosen = diffs.iter().map(|d| d.status != Status::Drop && d.statements().next().is_some());
                        Phase::Compared { chosen: chosen.collect(), diffs }
                    }
                    Err(err) => Phase::Failed(super::error_text(&err).into()),
                };
                this.show_script(window, cx);
            })
            .ok();
        })
        .detach();
        // The progress line, redrawn while it reads.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let reading = this.update(cx, |this, cx| {
                    cx.notify();
                    matches!(this.phase, Phase::Reading)
                });
                if !matches!(reading, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn toggle(&mut self, ix: usize, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Phase::Compared { chosen, .. } = &mut self.phase
            && let Some(slot) = chosen.get_mut(ix)
        {
            *slot = on;
        }
        self.show_script(window, cx);
    }

    fn show_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sql = match &self.phase {
            Phase::Compared { diffs, chosen } => {
                let picked: Vec<&Difference> =
                    diffs.iter().zip(chosen).filter(|(_, on)| **on).map(|(d, _)| d).collect();
                tm_schema::compare_script(&picked)
            }
            _ => String::new(),
        };
        let shown = if self.sql.is_empty() { "-- Nothing chosen".to_string() } else { self.sql.clone() };
        self.script.update(cx, |editor, cx| editor.set_value(shown, window, cx));
        cx.notify();
    }

    fn open_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sql.is_empty() {
            return;
        }
        let here = label(&self.config);
        let keys = super::system::pick("⇧⌘↩", "Ctrl+Shift+Enter");
        let header = format!("-- Makes {here} match {}. Review, then run ({keys}).\n\n", self.against);
        window.close_dialog(cx);
        (self.on_open)(format!("{header}{}", self.sql), window, cx);
    }

    /// Run the chosen statements here, once confirmed: in one transaction
    /// where the engine can undo DDL.
    fn run_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Phase::Compared { diffs, chosen } = &self.phase else {
            return;
        };
        if self.sql.is_empty() {
            return;
        }
        let d = self.db.dialect();
        // As a query tab would run them: the SQLite view made again is two.
        let statements: Vec<String> = tm_sql::split(&self.sql, d).into_iter().map(|r| self.sql[r].to_string()).collect();
        let dropped: Vec<String> = diffs
            .iter()
            .zip(chosen)
            .filter(|(diff, on)| **on && diff.status == Status::Drop)
            .map(|(diff, _)| diff.object.display_name())
            .collect();
        let columns = statements.iter().any(|s| s.to_ascii_uppercase().contains("DROP COLUMN"));
        let mut notes: Vec<(SharedString, bool)> = Vec::new();
        if !dropped.is_empty() {
            notes.push((format!("Dropped with their rows: {}.", dropped.join(", ")).into(), true));
        }
        if columns {
            notes.push(("Columns dropped lose their values.".into(), true));
        }
        if !sql_dialog::transactional_ddl(d) {
            notes.push(("Should a statement fail, the ones before it stay applied.".into(), false));
        }
        let title = format!("Make {} match {}?", label(&self.config), self.against);
        let view = cx.entity().downgrade();
        let danger = !dropped.is_empty() || columns;
        let to_run = statements.clone();
        sql_dialog::confirm_noted(window, cx, title, notes, &statements, d, "Run", danger, move |window, cx| {
            let statements = to_run.clone();
            view.update(cx, |this, cx| this.run_confirmed(statements, window, cx)).ok();
        });
    }

    /// Run `statements`, then compare again: whatever still differs shows.
    fn run_confirmed(&mut self, statements: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let count = statements.len();
        // Undone whole when one fails (see `run_batch`).
        let together = count > 1 && sql_dialog::transactional_ddl(self.db.dialect());
        *self.progress.lock().unwrap() = format!("Running {count} statement{} on this database…", plural(count));
        self.phase = Phase::Reading;
        cx.notify();
        let db = self.db.clone();
        let task = cx.background_spawn(async move { sql_dialog::run_batch(db.as_ref(), &statements) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                (this.on_changed)(window, cx);
                match result {
                    Ok(_) => {
                        let message = format!("Ran {count} statement{} on {}", plural(count), label(&this.config));
                        window.push_toast(Toast::success(message), cx);
                        this.start(window, cx);
                    }
                    Err(err) => {
                        let error = super::error_text(&err);
                        let text = match together {
                            true => format!("Nothing changed: {error}"),
                            false => format!("{error}. Compare again to see what still differs."),
                        };
                        this.phase = Phase::Failed(text.into());
                        this.show_script(window, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_difference(&self, ix: usize, diff: &Difference, on: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let color = match diff.status {
            Status::Create => theme.success,
            Status::Change => theme.warning,
            Status::Drop => theme.danger,
        };
        let kind = if diff.object.kind == TableKind::View { "view" } else { "table" };
        let name = diff.object.display_name();
        v_flex()
            .px_2()
            .py_1p5()
            .gap_0p5()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Checkbox::new(("compare-pick", ix))
                            .accessibility_label(format!("Include SQL to {} {kind} {name}", diff.status.label().to_ascii_lowercase()))
                            .checked(on)
                            .disabled(diff.statements().next().is_none())
                            .on_click(cx.listener(move |this, on: &bool, window, cx| this.toggle(ix, *on, window, cx))),
                    )
                    .child(div().w(px(48.)).text_sm().text_color(color).child(diff.status.label()))
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(name))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(kind)),
            )
            .children(diff.details.iter().map(|line| {
                div().pl(px(80.)).text_xs().text_color(theme.muted_foreground).child(line.clone())
            }))
            .children(diff.notes.iter().map(|line| {
                div().pl(px(80.)).text_xs().text_color(theme.warning).child(line.clone())
            }))
            .into_any_element()
    }
}

impl Render for CompareView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reading = matches!(self.phase, Phase::Reading);
        let view = cx.entity().downgrade();
        let choices: Vec<(u64, String)> = self.others.iter().map(|c| (c.id, c.name.clone())).collect();
        let current = self.other;
        let chosen_name = self.chosen().map(|c| c.name.clone()).unwrap_or_else(|| "No saved connection".into());
        let menu = Button::new("compare-with")
            .outline()
            .small()
            .w(px(240.))
            .justify_start()
            .icon(IconName::Database)
            .label(chosen_name)
            .dropdown_caret(true)
            .disabled(reading || choices.is_empty())
            .dropdown_menu(move |menu, _, _| {
                choices.iter().fold(menu, |menu, (id, name)| {
                    let (view, id) = (view.clone(), *id);
                    let item = PopupMenuItem::new(name.clone()).checked(current == Some(id));
                    menu.item(item.on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.choose(Some(id), window, cx)).ok();
                    }))
                })
            });
        let header = h_flex()
            .gap_2()
            .child(div().text_sm().child("Compare with"))
            .child(menu)
            .when(!self.config.driver.is_file_based(), |row| {
                row.child(div().w(px(200.)).child(Input::new(&self.database).small().disabled(reading)))
            })
            .child(
                Button::new("compare-start")
                    .primary()
                    .small()
                    .label("Compare")
                    .loading(reading)
                    .disabled(reading || self.other.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
            );
        let about = format!(
            "The statements make this database ({}) match the other. Tables and views to drop are left out until \
             ticked.",
            label(&self.config)
        );
        let muted = cx.theme().muted_foreground;
        let message = |text: String, color: Hsla| {
            // Wrapped: a server's error can run long.
            let text = div().max_w(px(720.)).text_center().child(text);
            div().h(px(400.)).flex().items_center().justify_center().text_sm().text_color(color).child(text)
        };
        let body = match &self.phase {
            Phase::Ready => {
                message("Choose a connection and a database, then Compare.".into(), muted).into_any_element()
            }
            Phase::Reading => message(self.progress.lock().unwrap().clone(), muted).into_any_element(),
            Phase::Failed(err) => message(err.to_string(), cx.theme().danger).into_any_element(),
            Phase::Compared { diffs, .. } if diffs.is_empty() => {
                message("Their tables and views match.".into(), cx.theme().success).into_any_element()
            }
            Phase::Compared { diffs, chosen } => {
                let rows: Vec<AnyElement> = diffs
                    .iter()
                    .zip(chosen)
                    .enumerate()
                    .map(|(ix, (diff, on))| self.render_difference(ix, diff, *on, cx))
                    .collect();
                h_flex()
                    .h(px(400.))
                    .gap_3()
                    .items_start()
                    .child(
                        div()
                            .id("compare-differences")
                            .w(px(400.))
                            .h_full()
                            .overflow_y_scroll()
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded(cx.theme().radius)
                            .children(rows),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded(cx.theme().radius)
                            .child(Editor::new(&self.script).bordered(false).h_full()),
                    )
                    .into_any_element()
            }
        };
        v_flex()
            .gap_3()
            .child(header)
            .child(div().text_xs().text_color(muted).child(about))
            .child(body)
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("compare-close").label("Close").on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("compare-run")
                            .label("Run…")
                            .disabled(self.sql.is_empty() || !self.db.can_edit())
                            .on_click(cx.listener(|this, _, window, cx| this.run_script(window, cx))),
                    )
                    .child(
                        Button::new("compare-open")
                            .primary()
                            .label("Open in Query Tab")
                            .disabled(self.sql.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.open_script(window, cx))),
                    ),
            )
    }
}

/// A connection as the dialog names it: `Staging · shop`.
fn label(config: &ConnectionConfig) -> String {
    match config.current_database() {
        "" => config.name.clone(),
        database => format!("{} · {database}", config.name),
    }
}

/// Every table and view of `db` with its structure, saying which it reads.
fn read(db: &dyn Database, progress: &Mutex<String>, side: &str) -> anyhow::Result<Vec<(TableInfo, TableStructure)>> {
    let tables = db.tables()?;
    let count = tables.len();
    tables
        .into_iter()
        .enumerate()
        .map(|(ix, table)| {
            let name = table.display_name();
            *progress.lock().unwrap() = format!("Reading {name} in {side} ({} of {count})…", ix + 1);
            let structure = db.structure(&table)?;
            Ok((table, structure))
        })
        .collect()
}
