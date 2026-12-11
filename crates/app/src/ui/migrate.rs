//! Migrate to PostgreSQL: a MySQL or MariaDB database copied into a schema
//! of a saved PostgreSQL connection, after pgstream.
//!
//! Check is the dry run. It reads the schema, asks the data what the
//! schema can't say, and lists what each table becomes, what changes on
//! the way, and what stops the move. While the tab is open a table's data
//! is read once, and again only where the check found something (what a
//! fix in MySQL would change) or once its columns change: a new cast or
//! setting plans again without reading the database. Migrate makes the tables, copies the
//! rows from one snapshot, then adds indexes and keys. Stop keeps a
//! checkpoint, and Resume goes on from it, after a restart too.

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        menu::{DropdownMenu as _, PopupMenuItem},
        progress::Progress,
        spinner::Spinner,
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{ConnectionConfig, Database, Driver, TableInfo, TableKind};
use tm_migrate::{
    Checkpoint, Fix, Options, Outcome, Phase, Plan, Run, Scans, Status, TableState,
    run::{self, TableProgress},
};

use super::toast::{Toast, ToastExt as _};
use crate::state::AppState;

const PHASES: [Phase; 3] = [Phase::All, Phase::SchemaOnly, Phase::DataOnly];
const SETTINGS_WIDTH: f32 = 300.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Checking,
    Migrating,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Tables,
    Objects,
    Issues,
    Log,
    Manual,
}

/// How the last run ended.
enum Ended {
    Finished(Duration),
    Stopped,
    Failed(SharedString),
}

pub enum MigrateEvent {
    /// Open SQL to run on the source in a query tab.
    OpenQuery(String),
}

impl EventEmitter<MigrateEvent> for MigrateTab {}

pub struct MigrateTab {
    focus_handle: FocusHandle,
    /// The MySQL connection, at the database the window is on.
    source: ConnectionConfig,
    /// Saved PostgreSQL connections, passwords filled in.
    targets: Vec<ConnectionConfig>,
    target: Option<u64>,
    schema: Entity<InputState>,
    batch: Entity<InputState>,
    writers: Entity<InputState>,
    readers: Entity<InputState>,
    casts: Entity<TextareaState>,
    phase: Phase,
    /// Ask MySQL to compress what it sends.
    compress: bool,
    /// The database's tables, and those left out of the move.
    tables: Vec<String>,
    excluded: BTreeSet<String>,
    plan: Option<Arc<Plan>>,
    /// The target the plan was made for.
    planned_for: Option<u64>,
    busy: Option<Busy>,
    /// The table being checked, its place and the count.
    checking: Arc<Mutex<(String, usize, usize)>>,
    /// The scans of the database's tables so far.
    scans: Arc<Mutex<Scans>>,
    /// The MySQL connection while it checks the data, for Stop to cancel
    /// the statement under way: a scan of a big table is one long one.
    scanning: Arc<Mutex<Option<Arc<dyn Database>>>>,
    /// The plan of a run under way, as soon as it is made.
    planned: Arc<Mutex<Option<Arc<Plan>>>>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    /// When the run started, and the rows copied before it (a resume).
    started: Option<(Instant, u64)>,
    ended: Option<Ended>,
    /// Check failed: why.
    error: Option<SharedString>,
    /// What a stopped migration into this target and schema left.
    saved: Option<Checkpoint>,
    view: View,
    expanded: Option<String>,
    _subscriptions: Vec<Subscription>,
    _work: Task<()>,
    _progress: Task<()>,
}

impl Drop for MigrateTab {
    /// Closing the tab stops a run between batches, and a check at once;
    /// a run's checkpoint stays.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(source) = self.scanning.lock().unwrap().clone() {
            std::thread::spawn(move || source.cancel());
        }
    }
}

impl Focusable for MigrateTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MigrateTab {
    pub fn new(source: ConnectionConfig, tables: &[TableInfo], window: &mut Window, cx: &mut Context<Self>) -> Self {
        let targets: Vec<ConnectionConfig> =
            AppState::store(cx).connections().into_iter().filter(|c| c.driver == Driver::Postgres).collect();
        let schema_name = source.current_database().to_string();
        let schema = cx.new(|cx| InputState::new(window, cx).placeholder("public").default_value(schema_name));
        let batch = cx.new(|cx| InputState::new(window, cx).default_value(Options::default().batch_size.to_string()));
        let writers = cx.new(|cx| InputState::new(window, cx).default_value(Options::default().writers.to_string()));
        let readers = cx.new(|cx| InputState::new(window, cx).default_value(Options::default().readers.to_string()));
        let casts = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(3, 8).placeholder("tinyint(1)=smallint\norders.total=numeric(12,2)")
        });
        let subscriptions = vec![
            cx.subscribe(&schema, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.load_saved(cx);
                }
            }),
            cx.subscribe(&batch, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&writers, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&readers, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&casts, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        let mut tab = Self {
            focus_handle: cx.focus_handle(),
            target: targets.first().map(|t| t.id),
            targets,
            tables: tables.iter().filter(|t| t.kind == TableKind::Table).map(|t| t.name.clone()).collect(),
            source,
            schema,
            batch,
            writers,
            readers,
            casts,
            phase: Phase::All,
            compress: Options::default().compress,
            excluded: BTreeSet::new(),
            plan: None,
            planned_for: None,
            busy: None,
            checking: Arc::default(),
            scans: Arc::default(),
            scanning: Arc::default(),
            planned: Arc::default(),
            status: Arc::default(),
            stop: Arc::default(),
            started: None,
            ended: None,
            error: None,
            saved: None,
            view: View::Tables,
            expanded: None,
            _subscriptions: subscriptions,
            _work: Task::ready(()),
            _progress: Task::ready(()),
        };
        tab.load_saved(cx);
        tab
    }

    /// The database's tables changed (a reload).
    pub fn set_tables(&mut self, tables: &[TableInfo], cx: &mut Context<Self>) {
        self.tables = tables.iter().filter(|t| t.kind == TableKind::Table).map(|t| t.name.clone()).collect();
        cx.notify();
    }

    fn schema_name(&self, cx: &App) -> String {
        self.schema.read(cx).value().trim().to_string()
    }

    fn target_config(&self) -> Option<&ConnectionConfig> {
        self.targets.iter().find(|t| Some(t.id) == self.target)
    }

    /// Names the checkpoint of a move from this database into this
    /// connection's schema.
    fn key(&self, cx: &App) -> Option<String> {
        let target = self.target_config()?;
        Some(format!(
            "{}:{}>{}:{}:{}",
            self.source.id,
            self.source.current_database(),
            target.id,
            target.database,
            self.schema_name(cx)
        ))
    }

    fn load_saved(&mut self, cx: &mut Context<Self>) {
        self.saved = self
            .key(cx)
            .and_then(|key| AppState::store(cx).migration(&key))
            .and_then(|json| serde_json::from_value::<Checkpoint>(json).ok())
            .filter(|c| c.structure || !c.tables.is_empty());
        cx.notify();
    }

    fn options(&self, cx: &App) -> Options {
        let batch_size = self.batch.read(cx).value().trim().replace([',', '_'], "").parse().unwrap_or(0);
        let writers = self.writers.read(cx).value().trim().parse().unwrap_or(0);
        let readers = self.readers.read(cx).value().trim().parse().unwrap_or(0);
        Options {
            schema: self.schema_name(cx),
            batch_size: if batch_size == 0 { Options::default().batch_size } else { batch_size.min(1_000_000) },
            writers: if writers == 0 { Options::default().writers } else { writers.min(16) },
            readers: if readers == 0 { Options::default().readers } else { readers.min(16) },
            compress: self.compress,
            phase: self.phase,
            tables: (!self.excluded.is_empty())
                .then(|| self.tables.iter().filter(|t| !self.excluded.contains(*t)).cloned().collect()),
            casts: self.casts.read(cx).value().to_string(),
        }
    }

    /// The plan was made with other settings, or for another target.
    fn stale(&self, cx: &App) -> bool {
        self.plan.as_ref().is_some_and(|plan| plan.options != self.options(cx) || self.planned_for != self.target)
    }

    fn choose_target(&mut self, id: u64, cx: &mut Context<Self>) {
        self.target = Some(id);
        self.load_saved(cx);
    }

    fn set_phase(&mut self, phase: Phase, cx: &mut Context<Self>) {
        self.phase = phase;
        cx.notify();
    }

    fn toggle_table(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.excluded.remove(name) {
            self.excluded.insert(name.to_string());
        }
        cx.notify();
    }

    fn toggle_all(&mut self, cx: &mut Context<Self>) {
        if self.excluded.is_empty() {
            self.excluded = self.tables.iter().cloned().collect();
        } else {
            self.excluded.clear();
        }
        cx.notify();
    }

    /// Check (`migrate` false) or migrate; `resume` goes on from the saved
    /// checkpoint, with the settings it was made with.
    pub fn start(&mut self, migrate: bool, resume: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(target) = self.target_config().cloned() else {
            window.push_toast(Toast::warning("Choose a PostgreSQL connection to migrate into."), cx);
            return;
        };
        if self.schema_name(cx).is_empty() {
            window.push_toast(Toast::warning("Name the schema to make the tables in."), cx);
            return;
        }
        let Some(key) = self.key(cx) else { return };
        let checkpoint = match (resume, &self.saved) {
            (true, Some(saved)) => saved.clone(),
            (true, None) => return,
            (false, _) => Checkpoint::default(),
        };
        if resume {
            // The form shows the settings the run continues with.
            let options = checkpoint.options.clone();
            self.phase = options.phase;
            self.excluded = match &options.tables {
                Some(only) => self.tables.iter().filter(|t| !only.contains(*t)).cloned().collect(),
                None => BTreeSet::new(),
            };
            self.batch.update(cx, |input, cx| input.set_value(options.batch_size.to_string(), window, cx));
            self.writers.update(cx, |input, cx| input.set_value(options.writers.to_string(), window, cx));
            self.readers.update(cx, |input, cx| input.set_value(options.readers.to_string(), window, cx));
            self.compress = options.compress;
            self.casts.update(cx, |input, cx| input.set_value(options.casts.clone(), window, cx));
        }
        let options = if resume { checkpoint.options.clone() } else { self.options(cx) };
        // A plan just checked with these settings is used as it is.
        let reuse = (migrate && !resume && !self.stale(cx)).then(|| self.plan.clone()).flatten();
        let resuming = resume;

        self.busy = Some(if migrate { Busy::Migrating } else { Busy::Checking });
        self.error = None;
        self.ended = None;
        self.stop = Arc::new(AtomicBool::new(false));
        self.status = Arc::default();
        *self.checking.lock().unwrap() = (String::new(), 0, 0);
        self.started = migrate.then(|| (Instant::now(), checkpoint.tables.values().map(|t| t.copied).sum()));
        if migrate {
            self.view = View::Tables;
        }
        // Its sessions ask MySQL to compress what it sends: far fewer bytes
        // over a slow link.
        let mut source = self.source.clone();
        if options.compress {
            source.options.insert("compress".into(), "true".into());
        }
        let (stop, status, checking) = (self.stop.clone(), self.status.clone(), self.checking.clone());
        let (scans, scanning) = (self.scans.clone(), self.scanning.clone());
        let shared_plan = self.planned.clone();
        let store = AppState::store(cx);
        let work = cx.background_spawn(async move {
            let mut checkpoint = checkpoint;
            let mut planned: Option<Arc<Plan>> = reuse.clone();
            let result = (|| -> anyhow::Result<Option<Outcome>> {
                use anyhow::Context as _;
                // Each holds one session: the snapshot and the temporary
                // tables of a run live in it.
                let reading = source;
                let source = tm_connect::session(&reading).context("connecting to MySQL")?;
                let config = target;
                let target = tm_connect::session(&config).context("connecting to PostgreSQL")?;
                let plan = match reuse {
                    Some(plan) => plan,
                    None => {
                        let mut progress = |name: &str, n: usize, total: usize| {
                            *checking.lock().unwrap() = (name.to_string(), n, total);
                        };
                        let resume = resuming.then_some(&checkpoint);
                        let mut known = scans.lock().unwrap().clone();
                        *scanning.lock().unwrap() = Some(source.clone());
                        let plan = tm_migrate::prepare(
                            source.as_ref(),
                            target.as_ref(),
                            &options,
                            resume,
                            &mut known,
                            &stop,
                            &mut progress,
                        );
                        *scanning.lock().unwrap() = None;
                        // Kept when stopped too: the next check goes on from there.
                        *scans.lock().unwrap() = known;
                        Arc::new(plan?)
                    }
                };
                planned = Some(plan.clone());
                *shared_plan.lock().unwrap() = Some(plan.clone());
                if !migrate || plan.blockers().next().is_some() {
                    return Ok(None);
                }
                // More sessions writing rows, as many as the server lets open.
                let writers: Vec<_> = match plan.options.phase {
                    Phase::SchemaOnly => Vec::new(),
                    _ => (1..plan.options.writers).map_while(|_| tm_connect::session(&config).ok()).collect(),
                };
                // More MySQL sessions, copying other tables at once. A
                // rows-only run fills parents first, a table at a time.
                let readers: Vec<_> = match plan.options.phase {
                    Phase::All => (1..plan.options.readers).map_while(|_| tm_connect::session(&reading).ok()).collect(),
                    _ => Vec::new(),
                };
                let job = Run {
                    source: source.as_ref(),
                    readers: readers.iter().map(|r| r.as_ref()).collect(),
                    target: target.as_ref(),
                    writers: writers.iter().map(|w| w.as_ref()).collect(),
                    plan: &plan,
                    stop: &stop,
                    status: &status,
                };
                let mut save = |checkpoint: &Checkpoint| {
                    if let Ok(json) = serde_json::to_value(checkpoint) {
                        let _ = store.save_migration(&key, &json);
                    }
                };
                let outcome = run::run(&job, &mut checkpoint, &mut save)?;
                if outcome == Outcome::Finished {
                    let _ = store.clear_migration(&key);
                }
                Ok(Some(outcome))
            })();
            (planned, result)
        });
        let target_id = self.target;
        self._work = cx.spawn_in(window, async move |this, cx| {
            let (plan, result) = work.await;
            this.update_in(cx, |this, window, cx| this.finished(plan, result, target_id, migrate, window, cx)).ok();
        });
        // Redraw as the run goes.
        self._progress = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let going = this.update(cx, |this, cx| {
                    if let Some(plan) = this.planned.lock().unwrap().take() {
                        this.plan = Some(plan);
                        this.planned_for = target_id;
                    }
                    cx.notify();
                    this.busy.is_some()
                });
                if !matches!(going, Ok(true)) {
                    return;
                }
            }
        });
        cx.notify();
    }

    fn finished(
        &mut self,
        plan: Option<Arc<Plan>>,
        result: anyhow::Result<Option<Outcome>>,
        target: Option<u64>,
        migrate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = None;
        if plan.is_some() {
            self.plan = plan;
            self.planned_for = target;
        }
        let elapsed = self.started.map(|(at, _)| at.elapsed()).unwrap_or_default();
        match result {
            Ok(None) => {
                let blocked = self.plan.as_ref().is_some_and(|p| p.blockers().next().is_some());
                if blocked {
                    self.view = View::Issues;
                    if migrate {
                        window.push_toast(Toast::warning("Nothing was written: fix the problems first."), cx);
                    }
                }
            }
            Ok(Some(Outcome::Finished)) => {
                self.ended = Some(Ended::Finished(elapsed));
                self.view = View::Log;
                let into = self.target_config().map(|t| t.name.clone()).unwrap_or_default();
                window.push_toast(Toast::success(format!("Migrated into {into}, schema {}.", self.schema_name(cx))), cx);
            }
            Ok(Some(Outcome::Stopped)) => self.ended = Some(Ended::Stopped),
            Err(err) if err.is::<tm_migrate::Stopped>() => self.ended = Some(Ended::Stopped),
            Err(err) => {
                let text: SharedString = super::error_text(&err).into();
                if migrate && self.plan.is_some() {
                    self.ended = Some(Ended::Failed(text));
                    self.view = View::Log;
                } else {
                    self.error = Some(text);
                }
            }
        }
        self.load_saved(cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(source) = self.scanning.lock().unwrap().clone() {
            cx.background_spawn(async move { source.cancel() }).detach();
        }
        cx.notify();
    }

    /// Forget a stopped migration: the next one starts afresh.
    fn forget(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.key(cx) {
            let _ = AppState::store(cx).clear_migration(&key);
        }
        self.load_saved(cx);
    }

    fn manual_sql(&self) -> Option<(usize, String)> {
        let plan = self.plan.as_ref()?;
        let status = self.status.lock().unwrap();
        let count = plan.manual.len() + status.manual.len();
        (count > 0).then(|| (count, run::manual_sql(plan, &status)))
    }

    fn save_manual(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, sql)) = self.manual_sql() else { return };
        let name = format!("{}-manual.sql", self.source.current_database());
        let path = cx.prompt_for_new_path(&super::export::dirs_downloads(), Some(&name));
        window
            .spawn(cx, async move |cx| {
                let Ok(Ok(Some(path))) = path.await else { return };
                let saved = std::fs::write(&path, sql);
                cx.update(|window, cx| match saved {
                    Ok(()) => window.push_toast(Toast::success(format!("Saved {}.", path.display())), cx),
                    Err(err) => window.push_toast(Toast::error(format!("Couldn't save: {err}")), cx),
                })
                .ok();
            })
            .detach();
    }

    /// An issue's cast, added to the type overrides (once).
    fn add_cast(&mut self, line: &str, window: &mut Window, cx: &mut Context<Self>) {
        let casts = self.casts.read(cx).value().to_string();
        let place = line.split('=').next().unwrap_or(line).trim();
        if casts.lines().any(|l| l.split('=').next().unwrap_or("").trim() == place) {
            window.push_toast(Toast::info(format!("{place} already has an override.")), cx);
            return;
        }
        let text = match casts.trim_end() {
            "" => line.to_string(),
            casts => format!("{casts}\n{line}"),
        };
        self.casts.update(cx, |input, cx| input.set_value(text, window, cx));
        window.push_toast(Toast::success(format!("Added {line} to Type overrides: Check again.")), cx);
        cx.notify();
    }

    fn copy_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_toast(Toast::success("Copied."), cx);
    }

    fn copy_manual(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, sql)) = self.manual_sql() {
            cx.write_to_clipboard(ClipboardItem::new_string(sql));
            window.push_toast(Toast::success("Copied the SQL."), cx);
        }
    }

    /// For scripted runs: choose the target by name.
    pub fn choose_target_named(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(id) = self.targets.iter().find(|t| t.name == name).map(|t| t.id) {
            self.choose_target(id, cx);
        }
    }

    /// For scripted runs: show one of the result views by name.
    pub fn show_view(&mut self, name: &str, cx: &mut Context<Self>) {
        self.view = match name {
            "issues" => View::Issues,
            "objects" => View::Objects,
            "log" => View::Log,
            "sql" | "manual" => View::Manual,
            _ => View::Tables,
        };
        cx.notify();
    }

    /// For scripted runs: open a table's columns.
    pub fn expand(&mut self, table: &str, cx: &mut Context<Self>) {
        self.expanded = Some(table.to_string());
        cx.notify();
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let busy = self.busy.is_some();
        let section = |title: &'static str| {
            div().pt_4().pb_1p5().text_xs().font_semibold().text_color(muted).child(title.to_uppercase())
        };
        let hint = |text: &'static str| div().text_xs().text_color(muted).child(text);
        let view = cx.entity().downgrade();
        let targets: Vec<(u64, String)> = self.targets.iter().map(|t| (t.id, t.name.clone())).collect();
        let current = self.target;
        let target_label = self.target_config().map(|t| t.name.clone()).unwrap_or_else(|| "Choose a connection".into());
        let source_place = if self.source.host.is_empty() { String::new() } else { format!(" on {}", self.source.host) };
        let phase_ix = PHASES.iter().position(|p| *p == self.phase).unwrap_or(0);
        v_flex()
            .id("migrate-settings")
            .w(px(SETTINGS_WIDTH))
            .flex_shrink_0()
            .h_full()
            .overflow_y_scroll()
            .px_4()
            .pb_4()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(section("From"))
            .child(
                h_flex()
                    .gap_2()
                    .child(super::connections::driver_badge(self.source.driver, 26., cx))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text_sm().font_medium().truncate().child(self.source.current_database().to_string()))
                            .child(div().text_xs().text_color(muted).truncate().child(format!("{}{source_place}", self.source.name))),
                    ),
            )
            .child(section("Into"))
            .child(if targets.is_empty() {
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child("No PostgreSQL connection is saved."))
                    .child(hint("Add one in the connection list, then open this tab again."))
                    .into_any_element()
            } else {
                Button::new("migrate-target")
                    .outline()
                    .small()
                    .w_full()
                    .justify_start()
                    .icon(IconName::Database)
                    .label(target_label)
                    .dropdown_caret(true)
                    .disabled(busy)
                    .dropdown_menu(move |menu, _, _| {
                        targets.iter().fold(menu, |menu, (id, name)| {
                            let (view, id) = (view.clone(), *id);
                            menu.item(PopupMenuItem::new(name.clone()).checked(Some(id) == current).on_click(move |_, _, cx| {
                                view.update(cx, |this, cx| this.choose_target(id, cx)).ok();
                            }))
                        })
                    })
                    .into_any_element()
            })
            .child(
                v_flex()
                    .pt_2()
                    .gap_1()
                    .child(div().text_xs().child("Schema"))
                    .child(Input::new(&self.schema).small().disabled(busy)),
            )
            .child(section("Copy"))
            .child(
                TabBar::new("migrate-phase")
                    .segmented()
                    .small()
                    .child(Tab::new().label("Everything"))
                    .child(Tab::new().label("Tables only"))
                    .child(Tab::new().label("Rows only"))
                    .selected_index(phase_ix)
                    .when(!busy, |bar| {
                        bar.on_click(cx.listener(|this, ix: &usize, _, cx| this.set_phase(PHASES[*ix], cx)))
                    }),
            )
            .child(div().pt_1p5().child(hint(match self.phase {
                Phase::All => "Tables, then rows, then indexes and foreign keys.",
                Phase::SchemaOnly => "Tables, indexes and foreign keys, without rows.",
                Phase::DataOnly => "Rows into tables made before, parents first.",
            })))
            .child(
                v_flex()
                    .pt_3()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(110.)).text_xs().child("Rows per batch"))
                            .child(div().w(px(90.)).child(Input::new(&self.batch).small().disabled(busy))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(110.)).text_xs().child("Writing sessions"))
                            .child(div().w(px(90.)).child(Input::new(&self.writers).small().disabled(busy))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(110.)).text_xs().child("Tables at once"))
                            .child(div().w(px(90.)).child(Input::new(&self.readers).small().disabled(busy))),
                    )
                    .child(
                        Checkbox::new("migrate-compress")
                            .small()
                            .label("Compress MySQL's traffic")
                            .checked(self.compress)
                            .disabled(busy)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                this.compress = *on;
                                cx.notify();
                            })),
                    ),
            )
            .child(section("Type overrides"))
            .child(Textarea::new(&self.casts).small().disabled(busy))
            .child(div().pt_1p5().child(hint("One per line: table.column=TYPE, or a MySQL type for every column of it.")))
            .child(
                h_flex()
                    .pt_5()
                    .gap_2()
                    .child(
                        Button::new("migrate-check")
                            .outline()
                            .small()
                            .label("Check")
                            .loading(self.busy == Some(Busy::Checking))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.start(false, false, window, cx))),
                    )
                    .child(
                        Button::new("migrate-run")
                            .primary()
                            .small()
                            .icon(IconName::Play)
                            .label("Migrate")
                            .loading(self.busy == Some(Busy::Migrating))
                            .disabled(busy || self.targets.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.start(true, false, window, cx))),
                    ),
            )
    }

    /// The line above the results: what is happening, or what was found.
    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let row = || h_flex().w_full().min_h(px(40.)).gap_2().px_4().py_2();
        let note = |icon: IconName, color: Hsla, text: SharedString| {
            row()
                .child(Icon::new(icon).small().text_color(color))
                .child(div().flex_1().min_w_0().text_sm().child(text))
        };
        match self.busy {
            Some(Busy::Checking) => {
                let stopping = self.stop.load(Ordering::SeqCst);
                return row()
                    .child(Spinner::new().small().color(muted))
                    .child(div().flex_1().min_w_0().text_sm().child(if stopping {
                        "Stopping…".to_string()
                    } else {
                        self.checking_text()
                    }))
                    .child(
                        Button::new("migrate-stop-check")
                            .small()
                            .outline()
                            .icon(IconName::Square)
                            .label("Stop")
                            .disabled(stopping)
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                    )
                    .into_any_element();
            }
            Some(Busy::Migrating) => return self.render_running(cx).into_any_element(),
            None => {}
        }
        if let Some(error) = &self.error {
            return note(IconName::CircleX, theme.danger, error.clone()).into_any_element();
        }
        if let Some(saved) = &self.saved
            && !matches!(self.ended, Some(Ended::Failed(_)))
        {
            let copied: u64 = saved.tables.values().map(|t| t.copied).sum();
            let text = if saved.data {
                "A migration into this schema stopped after copying the rows.".to_string()
            } else {
                format!("A migration into this schema stopped after {} rows.", run::group(copied))
            };
            return row()
                .bg(theme.warning.opacity(0.08))
                .child(Icon::new(IconName::RotateCcw).small().text_color(theme.warning))
                .child(div().flex_1().min_w_0().text_sm().child(text))
                .child(
                    Button::new("migrate-forget")
                        .ghost()
                        .small()
                        .label("Forget")
                        .tooltip("Start afresh next time; the tables already made stay")
                        .on_click(cx.listener(|this, _, _, cx| this.forget(cx))),
                )
                .child(
                    Button::new("migrate-resume")
                        .primary()
                        .small()
                        .icon(IconName::Play)
                        .label("Resume")
                        .on_click(cx.listener(|this, _, window, cx| this.start(true, true, window, cx))),
                )
                .into_any_element();
        }
        match &self.ended {
            Some(Ended::Finished(elapsed)) => {
                let copied = self.status.lock().unwrap().copied();
                let text = format!("Migrated {} rows in {}.", run::group(copied), duration(*elapsed));
                return note(IconName::CircleCheck, theme.success, text.into()).into_any_element();
            }
            Some(Ended::Failed(error)) => return note(IconName::CircleX, theme.danger, error.clone()).into_any_element(),
            Some(Ended::Stopped) | None => {}
        }
        let Some(plan) = &self.plan else {
            let text = if matches!(self.ended, Some(Ended::Stopped)) {
                "Stopped before anything was written. Check again to go on: the tables already read aren't read again."
            } else {
                "Check reads the database and shows what each table becomes, before anything is written."
            };
            return note(IconName::Info, muted, text.into()).into_any_element();
        };
        let blockers = plan.blockers().count();
        let warnings = plan.warnings().count();
        let tables = plan.tables.len();
        let mut text = format!("{tables} table{} · ~{} rows", super::plural(tables), run::group(plan.rows()));
        if !plan.enums.is_empty() {
            text.push_str(&format!(" · {} enum type{}", plan.enums.len(), super::plural(plan.enums.len())));
        }
        let chip = |label: String, color: Hsla, view: View| {
            div()
                .id(SharedString::from(label.clone()))
                .px_2()
                .py_0p5()
                .rounded_md()
                .text_xs()
                .text_color(color)
                .bg(color.opacity(0.1))
                .cursor_pointer()
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.view = view;
                    cx.notify();
                }))
        };
        row()
            .child(div().text_sm().child(text))
            .when(blockers > 0, |row| {
                row.child(chip(format!("{blockers} problem{}", super::plural(blockers)), theme.danger, View::Issues))
            })
            .when(warnings > 0, |row| {
                row.child(chip(format!("{warnings} warning{}", super::plural(warnings)), theme.warning, View::Issues))
            })
            .when(blockers == 0, |row| row.child(chip("Ready".into(), theme.success, View::Tables)))
            .child(div().flex_1())
            .when(self.stale(cx), |row| row.child(div().text_xs().text_color(muted).child("Settings changed: Migrate checks again")))
            .when(matches!(self.ended, Some(Ended::Stopped)), |row| {
                row.child(div().text_xs().text_color(muted).child("Stopped"))
            })
            .into_any_element()
    }

    /// What Check is doing.
    fn checking_text(&self) -> String {
        let (name, n, total) = self.checking.lock().unwrap().clone();
        if total == 0 {
            "Reading the schema…".to_string()
        } else if n < total {
            format!("Checking the data of {name} ({} of {total})…", n + 1)
        } else {
            "Planning…".to_string()
        }
    }

    fn render_running(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let status = self.status.lock().unwrap();
        let copied = status.copied();
        let estimate: u64 = status.tables.iter().map(|t| t.rows.max(t.copied)).sum();
        let (elapsed, rate) = match self.started {
            Some((at, before)) => {
                let elapsed = at.elapsed();
                let seconds = elapsed.as_secs_f64().max(0.001);
                (elapsed, (copied.saturating_sub(before)) as f64 / seconds)
            }
            None => (Duration::ZERO, 0.),
        };
        let step = if self.stop.load(Ordering::SeqCst) && status.step.is_empty() {
            "Stopping…".to_string()
        } else if self.stop.load(Ordering::SeqCst) {
            "Stopping after this batch…".to_string()
        } else if status.step.is_empty() {
            self.checking_text()
        } else {
            format!("{}…", status.step)
        };
        let percent = if estimate == 0 { 0. } else { (copied as f64 / estimate as f64 * 100.) as f32 };
        h_flex()
            .w_full()
            .gap_3()
            .px_4()
            .py_2()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Spinner::new().xsmall().color(muted))
                            .child(div().text_sm().truncate().child(step))
                            .child(div().flex_1())
                            .child(div().text_xs().text_color(muted).flex_shrink_0().child(format!(
                                "{} of ~{} rows · {}/s · {}",
                                run::group(copied),
                                run::group(estimate),
                                run::group(rate as u64),
                                duration(elapsed)
                            ))),
                    )
                    .child(Progress::new("migrate-progress").value(percent).h(px(4.))),
            )
            .child(
                Button::new("migrate-stop")
                    .small()
                    .outline()
                    .icon(IconName::Square)
                    .label("Stop")
                    .disabled(self.stop.load(Ordering::SeqCst))
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
            )
    }

    fn render_tables(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let busy = self.busy.is_some();
        let status = self.status.lock().unwrap().clone();
        let plan = self.plan.as_ref().filter(|_| !self.stale(cx));
        if self.tables.is_empty() {
            return div().p_4().text_sm().text_color(muted).child("This database has no tables.").into_any_element();
        }
        let all = self.excluded.is_empty();
        let mut list = v_flex().w_full().pb_4().child(
            h_flex()
                .h(px(30.))
                .px_4()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(muted)
                .child(
                    Checkbox::new("migrate-all")
                        .checked(all)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _: &bool, _, cx| this.toggle_all(cx))),
                )
                .child(div().flex_1().child(format!(
                    "{} of {} table{}",
                    self.tables.len() - self.excluded.len(),
                    self.tables.len(),
                    super::plural(self.tables.len())
                )))
                .child(div().w(px(220.)).child(if plan.is_some() { "Rows" } else { "" })),
        );
        for (ix, name) in self.tables.iter().enumerate() {
            let included = !self.excluded.contains(name);
            let table = plan.and_then(|p| p.tables.iter().find(|t| &t.name == name));
            let progress = status.tables.iter().find(|t| &t.name == name);
            let open = self.expanded.as_deref() == Some(name.as_str()) && table.is_some();
            let toggle_name = name.clone();
            let expand_name = name.clone();
            let changes = table.map_or(0, |t| t.columns.iter().filter(|c| c.note.is_some()).count());
            let issues = plan.map_or(0, |p| p.issues.iter().filter(|i| i.table.as_deref() == Some(name.as_str())).count());
            let blocked = plan.is_some_and(|p| p.blockers().any(|i| i.table.as_deref() == Some(name.as_str())));
            list = list.child(
                h_flex()
                    .id(("migrate-table", ix))
                    .h(px(30.))
                    .px_4()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.5))
                    .when(!included, |row| row.opacity(0.5))
                    .when(table.is_some(), |row| {
                        row.cursor_pointer().hover(|s| s.bg(theme.list_hover)).on_click(cx.listener(move |this, _, _, cx| {
                            this.expanded = if this.expanded.as_ref() == Some(&expand_name) { None } else { Some(expand_name.clone()) };
                            cx.notify();
                        }))
                    })
                    .child(
                        Checkbox::new(("migrate-include", ix))
                            .checked(included)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _: &bool, _, cx| this.toggle_table(&toggle_name, cx))),
                    )
                    .child(
                        Icon::new(if table.is_none() {
                            IconName::Table
                        } else if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall()
                        .text_color(muted),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(div().text_sm().truncate().child(name.clone()))
                            .when(changes > 0, |row| {
                                row.child(div().text_xs().text_color(muted).flex_shrink_0().child(format!(
                                    "{changes} column{} decided by the data",
                                    super::plural(changes)
                                )))
                            })
                            .when(issues > 0, |row| {
                                row.child(
                                    Icon::new(if blocked { IconName::CircleX } else { IconName::TriangleAlert })
                                        .xsmall()
                                        .text_color(if blocked { theme.danger } else { theme.warning }),
                                )
                            }),
                    )
                    .child(div().w(px(220.)).flex_shrink_0().child(self.render_table_state(table.map(|t| t.rows), progress, cx))),
            );
            if open && let Some(table) = table {
                list = list.child(self.render_columns(table, cx));
            }
        }
        list.into_any_element()
    }

    fn render_table_state(&self, estimate: Option<u64>, progress: Option<&TableProgress>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let text = |text: String| div().text_xs().text_color(muted).child(text);
        let Some(progress) = progress.filter(|_| self.busy == Some(Busy::Migrating) || self.ended.is_some()) else {
            return match estimate {
                Some(rows) => text(format!("~{}", run::group(rows))).into_any_element(),
                None => div().into_any_element(),
            };
        };
        match progress.state {
            TableState::Done => h_flex()
                .gap_1p5()
                .child(Icon::new(IconName::CircleCheck).xsmall().text_color(theme.success))
                .child(text(run::group(progress.copied)))
                .into_any_element(),
            TableState::Failed => h_flex()
                .gap_1p5()
                .child(Icon::new(IconName::CircleX).xsmall().text_color(theme.danger))
                .child(text(format!("failed after {}", run::group(progress.copied))))
                .into_any_element(),
            TableState::Copying => {
                let total = progress.rows.max(progress.copied).max(1);
                h_flex()
                    .gap_2()
                    .child(Progress::new(SharedString::from(format!("p-{}", progress.name))).value(progress.copied as f32 / total as f32 * 100.).w(px(90.)).h(px(4.)))
                    .child(text(run::group(progress.copied)))
                    .into_any_element()
            }
            TableState::Waiting if progress.copied > 0 => text(format!("{} so far", run::group(progress.copied))).into_any_element(),
            TableState::Waiting => text(format!("~{}", run::group(progress.rows))).into_any_element(),
        }
    }

    fn render_columns(&self, table: &tm_migrate::plan::TablePlan, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();
        v_flex()
            .w_full()
            .pl(px(58.))
            .pr_4()
            .py_1p5()
            .bg(theme.muted.opacity(0.35))
            .border_b_1()
            .border_color(theme.border.opacity(0.5))
            .children(table.columns.iter().map(|c| {
                let key = table.key.iter().any(|&k| table.columns[k].name == c.name);
                h_flex()
                    .h(px(22.))
                    .gap_2()
                    .text_xs()
                    .child(
                        h_flex()
                            .w(px(150.))
                            .gap_1()
                            .child(div().truncate().font_family(mono.clone()).child(c.name.clone()))
                            .when(key, |d| d.child(Icon::new(IconName::KeyRound).xsmall().text_color(theme.warning))),
                    )
                    .child(div().w(px(165.)).truncate().font_family(mono.clone()).text_color(muted).child(c.source_type.clone()))
                    .child(Icon::new(IconName::ArrowRight).xsmall().text_color(muted))
                    .child(div().w(px(150.)).truncate().font_family(mono.clone()).child(type_name(&c.target_type)))
                    .child(div().flex_1().min_w_0().truncate().text_color(muted).children(c.note.clone()))
            }))
    }

    fn render_issues(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let Some(plan) = &self.plan else {
            return div().p_4().text_sm().text_color(muted).child("Check to find what needs attention.").into_any_element();
        };
        if plan.issues.is_empty() {
            return h_flex()
                .p_4()
                .gap_2()
                .child(Icon::new(IconName::CircleCheck).small().text_color(theme.success))
                .child(div().text_sm().child("Nothing needs attention."))
                .into_any_element();
        }
        let issues: Vec<_> = plan.blockers().chain(plan.warnings()).cloned().collect();
        let busy = self.busy.is_some();
        let mono = theme.mono_font_family.clone();
        let (border, code_bg) = (theme.border, theme.muted.opacity(0.35));
        v_flex()
            .w_full()
            .pb_4()
            .children(issues.into_iter().enumerate().map(|(ix, issue)| {
                // The suggestion, shown as code, with what can be done with it.
                let (code, actions): (Option<String>, Vec<AnyElement>) = match &issue.fix {
                    Some(Fix::Cast(line)) => {
                        let line = line.clone();
                        let add = Button::new(("issue-cast", ix))
                            .outline()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label("Add override")
                            .tooltip("Add it to Type overrides, then Check again")
                            .disabled(busy)
                            .on_click(cx.listener({
                                let line = line.clone();
                                move |this, _, window, cx| this.add_cast(&line, window, cx)
                            }));
                        (Some(line), vec![add.into_any_element()])
                    }
                    Some(Fix::SourceSql(sql)) => {
                        let open = Button::new(("issue-open", ix))
                            .outline()
                            .xsmall()
                            .icon(IconName::SquareTerminal)
                            .label("Open in Query")
                            .tooltip("Open it in a query tab on this database, to run")
                            .on_click(cx.listener({
                                let sql = sql.clone();
                                move |_, _, _, cx| cx.emit(MigrateEvent::OpenQuery(sql.clone()))
                            }));
                        (Some(sql.clone()), vec![open.into_any_element()])
                    }
                    Some(Fix::TargetSql(sql)) => (Some(sql.clone()), Vec::new()),
                    None => (None, Vec::new()),
                };
                let copied = code.clone().unwrap_or_else(|| issue.text.clone());
                let copy_label = match &issue.fix {
                    Some(Fix::Cast(_)) => "Copy type override",
                    Some(Fix::SourceSql(_) | Fix::TargetSql(_)) => "Copy suggested SQL",
                    None => "Copy issue text",
                };
                let copy = Button::new(("issue-copy", ix))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Copy)
                    .accessibility_label(copy_label)
                    .tooltip(copy_label)
                    .on_click(cx.listener(move |this, _, window, cx| this.copy_text(copied.clone(), window, cx)));
                let where_to_run = match &issue.fix {
                    Some(Fix::SourceSql(_)) => Some("Run in MySQL"),
                    Some(Fix::TargetSql(_)) => Some("Run in PostgreSQL"),
                    _ => None,
                };
                h_flex()
                    .items_start()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.5))
                    .child(
                        div().pt(px(2.)).child(
                            Icon::new(if issue.blocker { IconName::CircleX } else { IconName::TriangleAlert })
                                .small()
                                .text_color(if issue.blocker { theme.danger } else { theme.warning }),
                        ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .child(div().text_sm().child(issue.text.clone()))
                            .when_some(code, |d, code| {
                                d.child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .border_1()
                                                .border_color(border)
                                                .bg(code_bg)
                                                .font_family(mono.clone())
                                                .text_xs()
                                                .child(code),
                                        )
                                        .when_some(where_to_run, |d, place| {
                                            d.child(div().text_xs().text_color(muted).child(place))
                                        }),
                                )
                            }),
                    )
                    .child(h_flex().flex_shrink_0().gap_1().children(actions).child(copy))
            }))
            .into_any_element()
    }

    fn render_log(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let status = self.status.lock().unwrap();
        if status.log.is_empty() {
            return div().p_4().text_sm().text_color(muted).child("Migrate to see each step here.").into_any_element();
        }
        v_flex()
            .w_full()
            .px_4()
            .py_2()
            .gap_1()
            .children(status.log.iter().map(|line| {
                h_flex()
                    .items_start()
                    .gap_3()
                    .text_sm()
                    .child(div().flex_shrink_0().text_xs().pt(px(2.)).text_color(muted).font_family(theme.mono_font_family.clone()).child(super::console::clock(line.at)))
                    .child(div().flex_1().min_w_0().when(line.error, |d| d.text_color(theme.danger)).child(line.text.clone()))
            }))
            .into_any_element()
    }

    fn render_manual(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let Some((count, sql)) = self.manual_sql() else {
            let text = if self.plan.is_some() { "Nothing is left for a person to do." } else { "Check to see the SQL left for review." };
            return div().p_4().text_sm().text_color(muted).child(text).into_any_element();
        };
        v_flex()
            .w_full()
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .child(div().flex_1().text_sm().child(format!(
                        "{count} statement{} to review and run on PostgreSQL yourself.",
                        super::plural(count)
                    )))
                    .child(
                        Button::new("migrate-copy-sql")
                            .ghost()
                            .small()
                            .icon(IconName::Copy)
                            .label("Copy")
                            .on_click(cx.listener(|this, _, window, cx| this.copy_manual(window, cx))),
                    )
                    .child(
                        Button::new("migrate-save-sql")
                            .outline()
                            .small()
                            .icon(IconName::Download)
                            .label("Save…")
                            .on_click(cx.listener(|this, _, window, cx| this.save_manual(window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .mx_4()
                    .mb_4()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.35))
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .children(sql.lines().map(|line| {
                        let comment = line.starts_with("--");
                        div()
                            .min_h(px(16.))
                            .when(comment, |d| d.text_color(muted))
                            .child(line.to_string())
                    })),
            )
            .into_any_element()
    }

    /// The views, routines and triggers as translated, made after the
    /// tables: each with its SQL.
    fn render_objects(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let Some(plan) = &self.plan else {
            return div().p_4().text_sm().text_color(muted).child("Check to see the views, routines and triggers translated.").into_any_element();
        };
        if plan.objects.is_empty() {
            return div()
                .p_4()
                .text_sm()
                .text_color(muted)
                .child("No views, routines or triggers translate whole; any that don't are in Manual SQL.")
                .into_any_element();
        }
        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_3()
            .child(div().text_sm().text_color(muted).child(
                "Translated from MySQL and made after the rows, indexes and keys. Read them: they run as PostgreSQL does.",
            ))
            .children(plan.objects.iter().map(|object| {
                let kind = match object.kind.as_str() {
                    "view" => "View",
                    "function" => "Function",
                    "procedure" => "Procedure",
                    _ => "Trigger",
                };
                let title = match &object.table {
                    Some(table) => format!("{kind} {} on {table}", object.name),
                    None => format!("{kind} {}", object.name),
                };
                v_flex()
                    .gap_1()
                    .child(div().text_sm().font_medium().child(title))
                    .child(
                        v_flex()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.muted.opacity(0.35))
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .children(object.script().lines().map(|line| div().min_h(px(16.)).child(line.to_string()))),
                    )
            }))
            .into_any_element()
    }
}

/// A type as the column list shows it: an enum type by its own name, not
/// quoted and qualified as the DDL has it.
fn type_name(target_type: &str) -> String {
    match target_type.rsplit_once("\".\"") {
        Some((_, name)) if target_type.starts_with('"') => name.trim_end_matches('"').replace("\"\"", "\""),
        _ => target_type.to_string(),
    }
}

/// `2m 05s`, `12.3s`.
fn duration(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();
    if seconds < 60. {
        format!("{seconds:.1}s")
    } else {
        let whole = elapsed.as_secs();
        format!("{}m {:02}s", whole / 60, whole % 60)
    }
}

impl Render for MigrateTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let issues = self.plan.as_ref().map_or(0, |p| p.issues.len());
        let objects = self.plan.as_ref().map_or(0, |p| p.objects.len());
        let manual = self.manual_sql().map_or(0, |(n, _)| n);
        let count = |label: &str, n: usize| if n > 0 { format!("{label} ({n})") } else { label.to_string() };
        let view_ix = match self.view {
            View::Tables => 0,
            View::Objects => 1,
            View::Issues => 2,
            View::Log => 3,
            View::Manual => 4,
        };
        let body = match self.view {
            View::Tables => self.render_tables(cx),
            View::Objects => self.render_objects(cx),
            View::Issues => self.render_issues(cx),
            View::Log => self.render_log(cx),
            View::Manual => self.render_manual(cx),
        };
        h_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .bg(cx.theme().background)
            .child(self.render_settings(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(div().border_b_1().border_color(cx.theme().border).child(self.render_header(cx)))
                    .child(
                        TabBar::new("migrate-views")
                            .child(Tab::new().label("Tables"))
                            .child(Tab::new().label(count("Objects", objects)))
                            .child(Tab::new().label(count("Issues", issues)))
                            .child(Tab::new().label("Log"))
                            .child(Tab::new().label(count("Manual SQL", manual)))
                            .selected_index(view_ix)
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                this.view = [View::Tables, View::Objects, View::Issues, View::Log, View::Manual][*ix];
                                cx.notify();
                            })),
                    )
                    .child(div().id("migrate-body").flex_1().min_h_0().overflow_y_scroll().child(body)),
            )
    }
}
