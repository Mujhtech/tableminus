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
        ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Editor, EditorState, Input, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        spinner::Spinner,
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

/// The height of the differences and the script, and of what stands in
/// for them before and after.
const BODY_HEIGHT: f32 = 400.;
/// The status chip's column, so names line up.
const STATUS_WIDTH: f32 = 58.;
/// Where a difference's lines start: under its name, past the checkbox,
/// the chip and the kind's icon (16 + 8 + 58 + 8).
const DETAIL_INDENT: f32 = 90.;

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
    /// `same`: the source's tables and views that match the target's.
    Compared { diffs: Vec<Difference>, chosen: Vec<bool>, same: usize },
    Failed { title: SharedString, detail: SharedString },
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
    /// How many statements `sql` holds.
    statements: usize,
    /// The difference clicked, whose statements the script shows.
    selected: Option<usize>,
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
        // Read only: what runs is what the differences ticked make, so
        // changes go in a query tab (Open in Query Tab).
        let script = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx).language("sql").line_number(true);
            editor.set_readonly(true, cx);
            editor
        });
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
            statements: 0,
            selected: None,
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
            self.phase = Phase::Failed {
                title: "No connection chosen".into(),
                detail: "Choose a saved connection to compare with.".into(),
            };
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
        self.selected = None;
        cx.notify();
        let (db, progress, d) = (self.db.clone(), self.progress.clone(), self.db.dialect());
        let here = self.config.current_database().to_string();
        let task = cx.background_spawn(async move {
            let theirs = tm_connect::connect(&other)?;
            let source = read(&*theirs, &progress, &name)?;
            let target = read(&*db, &progress, "this database")?;
            let there = other.current_database().to_string();
            let diffs = tm_schema::compare(
                d,
                &Side { database: &there, tables: &source },
                &Side { database: &here, tables: &target },
            );
            // Each of the source's is made, changed, or the same.
            let differing = diffs.iter().filter(|d| d.status != Status::Drop).count();
            anyhow::Ok((diffs, source.len().saturating_sub(differing)))
        });
        cx.spawn_in(window, async move |this, cx| {
            let compared = task.await;
            this.update_in(cx, |this, window, cx| {
                this.phase = match compared {
                    // Drops wait to be ticked: they lose data.
                    Ok((diffs, same)) => {
                        let chosen = diffs.iter().map(|d| d.status != Status::Drop && d.statements().next().is_some());
                        Phase::Compared { chosen: chosen.collect(), diffs, same }
                    }
                    Err(err) => {
                        Phase::Failed { title: "Couldn't compare".into(), detail: super::error_text(&err).into() }
                    }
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
        // Ticked, it's shown where its statements went.
        if on {
            self.select(ix, window, cx);
        }
    }

    /// Tick every difference that has statements, or none.
    fn toggle_all(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Phase::Compared { diffs, chosen, .. } = &mut self.phase {
            for (slot, diff) in chosen.iter_mut().zip(diffs.iter()) {
                *slot = on && diff.statements().next().is_some();
            }
        }
        self.show_script(window, cx);
    }

    /// Mark the difference `ix` and bring its statements into view.
    fn select(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(ix);
        let Phase::Compared { diffs, .. } = &self.phase else {
            return;
        };
        if let Some(range) = diffs.get(ix).and_then(|diff| section(&self.sql, diff.status, &diff.object.display_name())) {
            // From its end to its start: the start shows, and as much after
            // it as fits.
            self.script.update(cx, |editor, cx| editor.set_selected_range_with_direction(range, true, cx));
        }
        cx.notify();
    }

    fn copy_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.sql.clone()));
        window.push_toast(Toast::success("Copied the SQL"), cx);
    }

    fn show_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sql = match &self.phase {
            Phase::Compared { diffs, chosen, .. } => {
                let picked: Vec<&Difference> =
                    diffs.iter().zip(chosen).filter(|(_, on)| **on).map(|(d, _)| d).collect();
                tm_schema::compare_script(&picked)
            }
            _ => String::new(),
        };
        self.statements = match self.sql.is_empty() {
            true => 0,
            false => tm_sql::split(&self.sql, self.db.dialect()).len(),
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
        // What differs goes with the SQL, as the list showed it.
        let differences = match &self.phase {
            Phase::Compared { diffs, chosen, .. } => {
                let (picked, left_out): (Vec<_>, Vec<_>) = diffs.iter().zip(chosen).partition(|(_, on)| **on);
                summary(
                    &picked.into_iter().map(|(d, _)| d).collect::<Vec<_>>(),
                    &left_out.into_iter().map(|(d, _)| d).collect::<Vec<_>>(),
                )
            }
            _ => String::new(),
        };
        let header = format!("-- Makes {here} match {}. Review, then run ({keys}).\n{differences}\n", self.against);
        window.close_dialog(cx);
        (self.on_open)(format!("{header}{}", self.sql), window, cx);
    }

    /// Run the chosen statements here, once confirmed: in one transaction
    /// where the engine can undo DDL.
    fn run_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Phase::Compared { diffs, chosen, .. } = &self.phase else {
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
                        this.phase = match together {
                            true => Phase::Failed { title: "Nothing changed".into(), detail: error.into() },
                            false => Phase::Failed {
                                title: "Some statements may have run".into(),
                                detail: format!("{error}. Compare again to see what still differs.").into(),
                            },
                        };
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
        let muted = theme.muted_foreground;
        let (kind, icon) = match diff.object.kind {
            TableKind::View => ("view", IconName::Eye),
            _ => ("table", IconName::Table),
        };
        let name = diff.object.display_name();
        let selected = self.selected == Some(ix);
        let line = |mark: &'static str, color: Hsla, text: SharedString| {
            h_flex()
                .items_start()
                .gap_1p5()
                .pl(px(DETAIL_INDENT))
                .text_xs()
                .child(div().w(px(14.)).flex_shrink_0().text_center().font_semibold().text_color(color).child(mark))
                .child(div().min_w_0().text_color(muted).child(text))
                .into_any_element()
        };
        let mut lines: Vec<AnyElement> = diff
            .details
            .iter()
            .map(|text| {
                let (mark, tone) = marker(text, diff.status);
                line(mark, status_color(tone, cx), text.clone().into())
            })
            .collect();
        if diff.status == Status::Drop && diff.object.kind != TableKind::View {
            lines.push(line("−", theme.danger, "its rows go with it".into()));
        }
        lines.extend(diff.notes.iter().map(|text| {
            h_flex()
                .items_start()
                .gap_1p5()
                .pl(px(DETAIL_INDENT))
                .text_xs()
                .text_color(theme.warning)
                .child(
                    div()
                        .w(px(14.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .pt(px(1.))
                        .child(Icon::new(IconName::TriangleAlert).xsmall()),
                )
                .child(div().min_w_0().child(text.clone()))
                .into_any_element()
        }));
        v_flex()
            .id(("compare-row", ix))
            .flex_shrink_0()
            .px_2()
            .py_2()
            .gap_1()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.secondary_active))
            .when(!selected, |this| this.hover(|this| this.bg(theme.secondary_hover)))
            .on_click(cx.listener(move |this, _, window, cx| this.select(ix, window, cx)))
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
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            // Left out, it's dimmed.
                            .when(!on, |this| this.opacity(0.55))
                            // Pills of one width, their word in the middle,
                            // so the names after them line up.
                            .child(
                                super::connections::tag_chip(diff.status.label(), status_color(diff.status, cx))
                                    .w(px(STATUS_WIDTH))
                                    .flex()
                                    .justify_center(),
                            )
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .child(div().w(px(14.)).flex_shrink_0().child(Icon::new(icon).small().text_color(muted)))
                                    .child(div().min_w_0().truncate().text_sm().font_medium().child(name)),
                            ),
                    ),
            )
            .child(v_flex().gap_0p5().when(!on, |this| this.opacity(0.55)).children(lines))
            .into_any_element()
    }

    /// Above the differences: tick all or none, and how many of each.
    fn render_list_header(&self, diffs: &[Difference], chosen: &[bool], same: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let possible = diffs.iter().filter(|d| d.statements().next().is_some()).count();
        let picked = chosen.iter().filter(|on| **on).count();
        let all = possible > 0 && picked == possible;
        let counts = [(Status::Create, "to create"), (Status::Change, "to change"), (Status::Drop, "to drop")]
            .into_iter()
            .filter_map(|(status, word)| {
                let n = diffs.iter().filter(|d| d.status == status).count();
                (n > 0).then(|| {
                    h_flex()
                        .gap_1()
                        .text_xs()
                        .child(div().size(px(7.)).rounded_full().bg(status_color(status, cx)))
                        .child(div().font_semibold().child(n.to_string()))
                        .child(div().text_color(theme.muted_foreground).child(word))
                })
            })
            .collect::<Vec<_>>();
        h_flex()
            .h(px(34.))
            .flex_shrink_0()
            .px_2()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Checkbox::new("compare-all")
                    .accessibility_label("Include every difference")
                    .checked(all)
                    .indeterminate(picked > 0 && !all)
                    .disabled(possible == 0)
                    .on_click(cx.listener(|this, on: &bool, window, cx| this.toggle_all(*on, window, cx))),
            )
            .children(counts)
            .child(div().flex_1())
            .when(same > 0, |this| this.child(div().text_xs().text_color(theme.muted_foreground).child(format!("{same} match"))))
            .into_any_element()
    }

    /// The script, under how many statements it holds and Copy.
    fn render_script(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let count = match self.statements {
            0 => "nothing to run".to_string(),
            n => format!("{n} statement{}", plural(n)),
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .overflow_hidden()
            .child(
                h_flex()
                    .h(px(34.))
                    .flex_shrink_0()
                    .pl_3()
                    .pr_1p5()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_xs()
                    .child(div().font_semibold().child("SQL"))
                    .child(div().text_color(theme.muted_foreground).child(count))
                    .child(div().flex_1())
                    .child(
                        Button::new("compare-copy")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .tooltip("Copy the SQL")
                            .disabled(self.sql.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.copy_script(window, cx))),
                    ),
            )
            .child(div().flex_1().min_h_0().child(Editor::new(&self.script).bordered(false).h_full()))
            .into_any_element()
    }
}

impl Render for CompareView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reading = matches!(self.phase, Phase::Reading);
        let theme = cx.theme();
        let (muted, primary, success, danger) = (theme.muted_foreground, theme.primary, theme.success, theme.danger);
        let (border, fill, radius) = (theme.border, theme.secondary, theme.radius);
        let view = cx.entity().downgrade();
        let choices: Vec<(u64, String)> = self.others.iter().map(|c| (c.id, c.name.clone())).collect();
        let current = self.other;
        let chosen_name = self.chosen().map(|c| c.name.clone()).unwrap_or_else(|| "No saved connection".into());
        let driver = self.config.driver;
        // Its name at the left, as in the target's box beside it.
        let menu = Button::new("compare-with")
            .outline()
            .small()
            .w(px(240.))
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1p5()
                    .child(super::connections::driver_badge(driver, 14., cx))
                    .child(div().min_w_0().truncate().child(chosen_name)),
            )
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
        let caption = |text: &'static str| div().text_xs().font_medium().text_color(muted).child(text);
        // This database, what the statements change: filled, as it's
        // fixed.
        let target = h_flex()
            .h_6()
            .min_w(px(180.))
            .max_w(px(280.))
            .px_2()
            .gap_1p5()
            .border_1()
            .border_color(border)
            .rounded(radius)
            .bg(fill)
            .text_sm()
            .child(super::connections::driver_badge(driver, 14., cx))
            .child(div().min_w_0().truncate().child(label(&self.config)));
        let header = h_flex()
            .items_end()
            .gap_2()
            .child(
                v_flex().gap_1().child(caption("Source")).child(
                    h_flex().gap_2().child(menu).when(!driver.is_file_based(), |row| {
                        row.child(div().w(px(180.)).child(Input::new(&self.database).small().disabled(reading)))
                    }),
                ),
            )
            .child(div().h_6().flex().items_center().child(Icon::new(IconName::ArrowRight).small().text_color(muted)))
            .child(v_flex().gap_1().child(caption("Target")).child(target))
            .child(div().flex_1())
            .child(
                Button::new("compare-start")
                    .primary()
                    .small()
                    .label("Compare")
                    .loading(reading)
                    .disabled(reading || self.other.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
            );
        let body = match &self.phase {
            Phase::Ready => placeholder(
                Icon::new(IconName::GitCompareArrows).size_5().text_color(primary).into_any_element(),
                primary,
                "Ready to compare",
                "Tables and views are compared: their columns, keys, indexes, checks and definitions.",
                cx,
            ),
            Phase::Reading => placeholder(
                Spinner::new().color(primary).into_any_element(),
                primary,
                "Comparing…",
                self.progress.lock().unwrap().clone(),
                cx,
            ),
            Phase::Failed { title, detail } => placeholder(
                Icon::new(IconName::CircleX).size_5().text_color(danger).into_any_element(),
                danger,
                title.clone(),
                detail.clone(),
                cx,
            ),
            Phase::Compared { diffs, same, .. } if diffs.is_empty() => placeholder(
                Icon::new(IconName::CircleCheck).size_5().text_color(success).into_any_element(),
                success,
                "The structures match",
                match same {
                    0 => "Neither has tables or views.".to_string(),
                    n => format!("{n} table{} and view{} compared, all the same.", plural(*n), plural(*n)),
                },
                cx,
            ),
            Phase::Compared { diffs, chosen, same } => {
                let rows: Vec<AnyElement> = diffs
                    .iter()
                    .zip(chosen)
                    .enumerate()
                    .map(|(ix, (diff, on))| self.render_difference(ix, diff, *on, cx))
                    .collect();
                let list_header = self.render_list_header(diffs, chosen, *same, cx);
                h_flex()
                    .h(px(BODY_HEIGHT))
                    .gap_3()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(400.))
                            .h_full()
                            .border_1()
                            .border_color(border)
                            .rounded(radius)
                            .overflow_hidden()
                            .child(list_header)
                            .child(div().id("compare-differences").flex_1().min_h_0().overflow_y_scroll().children(rows)),
                    )
                    .child(self.render_script(cx))
                    .into_any_element()
            }
        };
        let summary = match &self.phase {
            Phase::Compared { diffs, chosen, .. } if !diffs.is_empty() => {
                let picked = chosen.iter().filter(|on| **on).count();
                let waiting = diffs.iter().zip(chosen).any(|(d, on)| d.status == Status::Drop && !on);
                let mut text = format!("{picked} of {} included.", diffs.len());
                if waiting {
                    text.push_str(" Drops are left out until ticked.");
                }
                text
            }
            _ => String::new(),
        };
        v_flex()
            .gap_3()
            .child(header)
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("The SQL makes the target match the source. Nothing changes until you run it."),
            )
            .child(body)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().text_xs().text_color(muted).child(summary))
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

/// What stands in for the differences: before, while and after comparing.
fn placeholder(
    icon: AnyElement,
    tint: Hsla,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .h(px(BODY_HEIGHT))
        .px_8()
        .gap_2()
        .items_center()
        .justify_center()
        .border_1()
        .border_color(theme.border)
        .rounded(theme.radius)
        .child(div().size(px(44.)).mb_1().rounded_full().bg(tint.opacity(0.12)).flex().items_center().justify_center().child(icon))
        .child(div().text_sm().font_semibold().child(title.into()))
        // Wrapped: a server's error can run long.
        .child(div().max_w(px(600.)).text_center().text_xs().text_color(theme.muted_foreground).child(detail.into()))
        .into_any_element()
}

fn status_color(status: Status, cx: &App) -> Hsla {
    let theme = cx.theme();
    match status {
        Status::Create => theme.success,
        Status::Change => theme.warning,
        Status::Drop => theme.danger,
    }
}

/// A line of a difference marked as a diff marks it, `+` added, `−`
/// dropped, `~` changed (else as the difference itself), and the status
/// whose colour it takes.
fn marker(line: &str, status: Status) -> (&'static str, Status) {
    // Before `→`: a foreign key added reads `(a) → b (id) added`.
    if line.ends_with(" added") || line.contains(" added (") {
        ("+", Status::Create)
    } else if line.ends_with(" dropped") {
        ("−", Status::Drop)
    } else if line.contains('→') || line.ends_with(" changed") || line.ends_with(" differs") {
        ("~", Status::Change)
    } else {
        match status {
            Status::Create => ("+", status),
            Status::Change => ("~", status),
            Status::Drop => ("−", status),
        }
    }
}

/// The differences as comments over the SQL in a query tab: each one
/// chosen, with what differs marked as the list marks it, then any left
/// out.
fn summary(picked: &[&Difference], left_out: &[&Difference]) -> String {
    let mut out = String::from("--\n");
    for diff in picked {
        out.push_str(&format!("-- {} {}\n", diff.status.label(), diff.object.display_name()));
        for line in &diff.details {
            out.push_str(&format!("--   {} {line}\n", marker(line, diff.status).0));
        }
        if diff.status == Status::Drop && diff.object.kind != TableKind::View {
            out.push_str("--   − its rows go with it\n");
        }
        for note in &diff.notes {
            out.push_str(&format!("--   ! {note}\n"));
        }
    }
    if !left_out.is_empty() {
        let names: Vec<String> =
            left_out.iter().map(|d| format!("{} {}", d.status.label(), d.object.display_name())).collect();
        out.push_str(&format!("--\n-- Left out (not ticked): {}\n", names.join(", ")));
    }
    out
}

/// Where the statements of the difference to `status` `name` start in
/// `script` (`compare_script`'s), to the blank line after.
fn section(script: &str, status: Status, name: &str) -> Option<std::ops::Range<usize>> {
    let header = format!("-- {} {name}\n", status.label());
    let start = match script.starts_with(&header) {
        true => 0,
        false => script.find(&format!("\n{header}"))? + 1,
    };
    let end = script[start..].find("\n\n").map_or(script.len(), |at| start + at);
    Some(start..end)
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

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would come with it.
    use super::{Status, marker, section, summary};
    use tm_core::{ColumnInfo, Dialect, TableInfo, TableStructure};
    use tm_schema::{Side, compare};

    #[test]
    fn the_query_tab_says_what_differs() {
        let column = |name: &str| ColumnInfo {
            name: name.into(),
            data_type: "TEXT".into(),
            nullable: true,
            default: None,
            primary_key: false,
            comment: None,
            ..Default::default()
        };
        let table = |name: &str, columns: &[&str]| {
            let columns = columns.iter().map(|c| column(c)).collect();
            (TableInfo::new(name), TableStructure { columns, ..Default::default() })
        };
        let source = [table("people", &["name", "phone"]), table("orders", &["total"])];
        let target = [table("people", &["name"]), table("old", &["x"])];
        let diffs = compare(
            Dialect::Postgres,
            &Side { database: "", tables: &source },
            &Side { database: "", tables: &target },
        );
        let find = |status: Status| diffs.iter().find(|d| d.status == status).unwrap();
        let text = summary(&[find(Status::Change), find(Status::Create)], &[find(Status::Drop)]);
        assert_eq!(
            text,
            "--\n-- Change people\n--   + column phone added (TEXT)\n-- Create orders\n--   + 1 column\n\
             --\n-- Left out (not ticked): Drop old\n"
        );
        assert!(summary(&[find(Status::Drop)], &[]).contains("--   − its rows go with it\n"));
    }

    #[test]
    fn lines_are_marked_as_a_diff_marks_them() {
        assert_eq!(marker("column country added (TEXT)", Status::Change), ("+", Status::Create));
        assert_eq!(marker("foreign key (customer) → customers (id) added", Status::Change), ("+", Status::Create));
        assert_eq!(marker("foreign key (customer) → customers (id) dropped", Status::Change), ("−", Status::Drop));
        assert_eq!(marker("column legacy dropped", Status::Change), ("−", Status::Drop));
        assert_eq!(marker("column total: REAL → NUMERIC", Status::Change), ("~", Status::Change));
        assert_eq!(marker("its definition differs", Status::Change), ("~", Status::Change));
        assert_eq!(marker("4 columns", Status::Create), ("+", Status::Create));
    }

    #[test]
    fn a_difference_finds_its_statements() {
        let script = "-- Create refunds\nCREATE TABLE refunds (id INTEGER);\n\n-- Change orders_archive\nA;\n\n\
                      -- Change orders\nB;\nC;\n";
        assert_eq!(section(script, Status::Create, "refunds").map(|r| &script[r]), Some("-- Create refunds\nCREATE TABLE refunds (id INTEGER);"));
        // Not the table whose name starts the same.
        assert_eq!(section(script, Status::Change, "orders").map(|r| &script[r]), Some("-- Change orders\nB;\nC;\n"));
        assert_eq!(section(script, Status::Drop, "orders"), None);
    }
}
