//! The Metrics Board tab: a connection's boards, each a canvas of objects
//! fed by queries (tables, scoreboards, charts) and the controls that feed
//! them (inputs, dropdowns, buttons), wired by links dragged from a
//! control's green dot. See [`crate::metrics`] for the model.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Selectable as _, Side, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        chart::{BarChart, LineChart, PieChart},
        h_flex,
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
        table::TableState,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Ask, ConnectionConfig, Database, Dialect, QueryResult, TableInfo, TableKind, Value};
use tm_export::Format;

use super::{
    backup,
    connections::{driver_badge, driver_icon},
    export,
    grid::ResultGrid,
    guard::{self, Guard},
    import,
    toast::{Toast, ToastExt as _},
};
use crate::{
    metrics::{self, Board, Boards, Frame, Kind, Object, Refresh, Submit},
    state::AppState,
};

/// The most rows an object reads.
const ROW_LIMIT: usize = 1000;
/// Objects snap to this grid as they move and resize.
const SNAP: f32 = 10.;
const HEADER: f32 = 28.;
const SIDEBAR: f32 = 180.;
const SETTINGS: f32 = 300.;

impl Kind {
    fn icon(self) -> IconName {
        match self {
            Self::Table => IconName::Table,
            Self::Scoreboard => IconName::Hash,
            Self::Bar => IconName::ChartColumn,
            Self::Line => IconName::ChartLine,
            Self::Pie => IconName::ChartPie,
            Self::Input => IconName::TextCursorInput,
            Self::Dropdown => IconName::ChevronsUpDown,
            Self::Button => IconName::SquareMousePointer,
            Self::Exporter => IconName::FileDown,
            Self::Importer => IconName::FileUp,
            Self::Connection => IconName::Plug,
        }
    }
}

/// What an object has now, apart from what is saved.
#[derive(Default)]
struct Live {
    result: Option<Result<QueryResult, String>>,
    loading: bool,
    loaded: Option<Instant>,
    /// Counts loads, so an old one coming late is dropped.
    seq: u64,
    grid: Option<Entity<TableState<ResultGrid>>>,
    /// An input's text, before it is submitted.
    input: Option<Entity<InputState>>,
    /// A dropdown's pick, before it is submitted.
    picked: Option<String>,
    /// An importer's tables to choose from, once read.
    tables: Option<Result<Vec<TableInfo>, String>>,
    /// An exporter's or importer's last word, where it couldn't go on.
    note: Option<String>,
    _subscriptions: Vec<Subscription>,
}

enum Drag {
    Move { id: u64, from: Point<Pixels>, frame: Frame },
    Resize { id: u64, from: Point<Pixels>, frame: Frame },
    /// From a control's green dot, to the object let go on.
    Link { from: u64, at: Point<Pixels> },
}

/// The selected object's settings, as being edited.
struct Editing {
    id: u64,
    label: Entity<InputState>,
    query: Entity<TextareaState>,
    variable: Entity<InputState>,
    values: Entity<TextareaState>,
    database: Entity<InputState>,
}

/// A connection object's connection, opened for what it is linked to.
struct Remote {
    /// The saved connection and database it was opened for.
    key: (u64, String),
    config: ConnectionConfig,
    db: Option<Arc<dyn Database>>,
    error: Option<String>,
    /// Objects to run once it is open.
    waiting: Vec<u64>,
}

/// Why a board won't run a statement.
const WRITES: &str = "This statement writes: the connection's safe mode keeps boards to reading.";

pub struct MetricsTab {
    db: Arc<dyn Database>,
    config: ConnectionConfig,
    focus_handle: FocusHandle,
    boards: Vec<Board>,
    active: usize,
    selected: Option<u64>,
    editing: Option<Editing>,
    live: HashMap<u64, Live>,
    /// Connection objects' connections, by object.
    remotes: HashMap<u64, Remote>,
    /// Timed refreshes run (the toolbar's Status).
    running: bool,
    locked: bool,
    show_grid: bool,
    drag: Option<Drag>,
    /// Where the canvas is in the window, for links being dragged.
    canvas: Rc<Cell<Bounds<Pixels>>>,
    _ticker: Task<()>,
}

impl Focusable for MetricsTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

thread_local! {
    /// The Metrics tabs open, in their windows: what an agent adds goes
    /// through them.
    static OPEN: RefCell<Vec<(AnyWindowHandle, WeakEntity<MetricsTab>)>> = const { RefCell::new(Vec::new()) };
}

/// The Metrics tabs open on `config`'s boards.
fn open_on(config: &ConnectionConfig, cx: &App) -> Vec<(AnyWindowHandle, Entity<MetricsTab>)> {
    let key = super::assistant::chat_key(config);
    OPEN.with_borrow_mut(|open| {
        open.retain(|(_, tab)| tab.upgrade().is_some());
        open.iter()
            .filter_map(|(window, tab)| Some((*window, tab.upgrade()?)))
            .filter(|(_, tab)| super::assistant::chat_key(&tab.read(cx).config) == key)
            .collect()
    })
}

/// `config`'s boards: as a Metrics tab open on them has them, else as
/// saved.
pub fn boards_of(config: &ConnectionConfig, cx: &App) -> Vec<Board> {
    match open_on(config, cx).first() {
        Some((_, tab)) => tab.read(cx).boards.clone(),
        None => AppState::store(cx).metrics_boards::<Boards>(&super::assistant::chat_key(config)).boards,
    }
}

/// Put `object`, an agent's, on `config`'s board named `board` (see
/// [`Boards::add`]): through each Metrics tab open on them, so it shows at
/// once and their saves keep it; else into the saved boards. Returns the
/// board's name and the object's [`agent_id`](metrics::agent_id).
pub fn add_for_agent(config: &ConnectionConfig, board: &str, object: Object, cx: &mut App) -> Result<(String, String), String> {
    let tabs = open_on(config, cx);
    if tabs.is_empty() {
        let store = AppState::store(cx);
        let key = super::assistant::chat_key(config);
        let mut boards: Boards = store.metrics_boards(&key);
        let (ix, id) = boards.add(board, object, metrics::DEFAULT_WIDTH);
        store.save_metrics_boards(&key, &boards).map_err(|err| format!("Couldn't save the board: {err:#}"))?;
        return Ok(placed(&boards.boards[ix], id));
    }
    let mut name = None;
    for (window, tab) in tabs {
        let object = object.clone();
        let added = window.update(cx, |_, window, cx| tab.update(cx, |tab, cx| tab.add_for_agent(board, object, window, cx)));
        name = name.or(added.ok());
    }
    name.ok_or_else(|| "Couldn't reach the Metrics tab.".into())
}

/// A board's name, and the agent id of its object `id`.
fn placed(board: &Board, id: u64) -> (String, String) {
    (board.name.clone(), board.object(id).map(|object| metrics::agent_id(board, object)).unwrap_or_default())
}

/// Do an agent's `edit` to the object `id` names on `config`'s boards:
/// through each Metrics tab open on them, else in the saved boards.
pub fn edit_for_agent(config: &ConnectionConfig, id: &str, edit: &metrics::Edit, cx: &mut App) -> Result<(), String> {
    let gone = || format!("No metric has the id \"{id}\" now.");
    let tabs = open_on(config, cx);
    if tabs.is_empty() {
        let store = AppState::store(cx);
        let key = super::assistant::chat_key(config);
        let mut boards: Boards = store.metrics_boards(&key);
        let (ix, object) = metrics::find_object(&boards.boards, id).ok_or_else(gone)?;
        boards.boards[ix].edit(object, edit);
        return store.save_metrics_boards(&key, &boards).map_err(|err| format!("Couldn't save the board: {err:#}"));
    }
    let mut done = false;
    for (window, tab) in tabs {
        let edited = window.update(cx, |_, window, cx| tab.update(cx, |tab, cx| tab.edit_for_agent(id, edit, window, cx)));
        done |= edited.unwrap_or(false);
    }
    if done { Ok(()) } else { Err(gone()) }
}

/// What the user changes on an agent's object is theirs from then on, so
/// agents ask before changing it again.
fn yours_if_changed(object: &mut Object, was: &Object) {
    if *object != *was {
        object.agent.clear();
    }
}

impl MetricsTab {
    pub fn new(db: Arc<dyn Database>, config: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved: Boards = AppState::store(cx).metrics_boards(&super::assistant::chat_key(&config));
        let boards = if saved.boards.is_empty() { vec![Board::new(tm_store::new_id(), "Board 1")] } else { saved.boards };
        // Each second, what is due.
        let ticker = cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        });
        let mut this = Self {
            db,
            config,
            focus_handle: cx.focus_handle(),
            boards,
            active: 0,
            selected: None,
            editing: None,
            live: HashMap::new(),
            remotes: HashMap::new(),
            running: true,
            locked: false,
            show_grid: true,
            drag: None,
            canvas: Rc::new(Cell::new(Bounds::default())),
            _ticker: ticker,
        };
        this.show_board(0, window, cx);
        OPEN.with_borrow_mut(|open| open.push((window.window_handle(), cx.weak_entity())));
        this
    }

    fn board(&self) -> &Board {
        &self.boards[self.active]
    }

    fn board_mut(&mut self) -> &mut Board {
        &mut self.boards[self.active]
    }

    fn save(&self, cx: &App) {
        let boards = Boards { boards: self.boards.clone() };
        if let Err(err) = AppState::store(cx).save_metrics_boards(&super::assistant::chat_key(&self.config), &boards) {
            eprintln!("could not save metrics boards: {err:#}");
        }
    }

    /// Show board `ix`, its objects loaded afresh.
    fn show_board(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = ix.min(self.boards.len().saturating_sub(1));
        self.selected = None;
        self.editing = None;
        self.live.clear();
        self.remotes.clear();
        let ids: Vec<u64> = self.board().objects.iter().map(|o| o.id).collect();
        for id in &ids {
            self.make_live(*id, window, cx);
        }
        for id in ids {
            self.refresh(id, cx);
        }
        cx.notify();
    }

    /// What an object needs to be shown: an input's field, a table's grid.
    fn make_live(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(object) = self.board().object(id).cloned() else { return };
        let mut live = Live::default();
        match object.kind {
            Kind::Input => {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("$".to_string() + &object.variable).default_value(object.value.clone()));
                live._subscriptions.push(cx.subscribe(&input, move |this, _, event: &InputEvent, cx| {
                    let submit = this.board().object(id).map(|o| o.submit);
                    match (event, submit) {
                        (InputEvent::PressEnter { .. }, Some(Submit::OnChange)) | (InputEvent::Blur, Some(Submit::EndEditing)) => {
                            this.submit(id, cx)
                        }
                        _ => {}
                    }
                }));
                live.input = Some(input);
            }
            Kind::Table => {
                live.grid = Some(cx.new(|cx| TableState::new(ResultGrid::new(), window, cx).col_movable(false).cell_selectable(true)));
            }
            _ => {}
        }
        self.live.insert(id, live);
    }

    /// Run the timed refreshes that are due.
    fn tick(&mut self, cx: &mut Context<Self>) {
        if !self.running {
            return;
        }
        let due: Vec<u64> = self
            .board()
            .objects
            .iter()
            .filter(|o| {
                let Refresh::Every(seconds) = o.refresh else { return false };
                let live = self.live.get(&o.id);
                !live.is_some_and(|l| l.loading)
                    && live.and_then(|l| l.loaded).is_none_or(|at| at.elapsed() >= Duration::from_secs(seconds as u64))
            })
            .map(|o| o.id)
            .collect();
        for id in due {
            self.refresh(id, cx);
        }
    }

    /// Run object `id`'s query, with the values linked to it; a
    /// connection object opens its connection.
    fn refresh(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(object) = self.board().object(id) else { return };
        if object.kind == Kind::Connection {
            let key = (object.connection, object.database.trim().to_string());
            if !self.remotes.get(&id).is_some_and(|r| r.key == key) {
                self.open_remote(id, cx);
            }
            return;
        }
        let wants_rows = object.kind.shows_rows() || (object.kind == Kind::Dropdown && !object.query.trim().is_empty());
        if !wants_rows {
            return;
        }
        let sql = metrics::bind(object.query.trim(), &self.board().values_for(id));
        if sql.is_empty() {
            if let Some(live) = self.live.get_mut(&id) {
                live.result = None;
            }
            cx.notify();
            return;
        }
        let found = self.db_for(id, cx);
        let Some(live) = self.live.get_mut(&id) else { return };
        let (db, config) = match found {
            Ok(Some(found)) => found,
            // It runs once its connection is open.
            Ok(None) => {
                live.loading = true;
                cx.notify();
                return;
            }
            Err(err) => {
                live.loading = false;
                live.result = Some(Err(err));
                cx.notify();
                return;
            }
        };
        // Boards read. A write runs only where the safe mode wouldn't ask.
        let dialect = db.dialect();
        if !reads_or_may_write(&sql, &config, dialect, cx) {
            live.result = Some(Err(WRITES.into()));
            cx.notify();
            return;
        }
        live.loading = true;
        live.seq += 1;
        let seq = live.seq;
        let task = cx.background_spawn(async move { db.execute_limited(&sql, ROW_LIMIT) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(live) = this.live.get_mut(&id).filter(|l| l.seq == seq) else { return };
                live.loading = false;
                live.loaded = Some(Instant::now());
                let result = result.map(|(rows, _)| rows).map_err(|err| super::error_text(&err));
                if let (Some(grid), Ok(rows)) = (&live.grid, &result) {
                    grid.update(cx, |state, cx| {
                        state.delegate_mut().set_result(rows.clone(), false);
                        state.refresh(cx);
                        cx.notify();
                    });
                }
                live.result = Some(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Where object `id` runs: the board's connection, or the one a
    /// connection object linked to it opens. `Ok(None)` while that one
    /// opens: `id` runs again once it is open.
    #[allow(clippy::type_complexity)]
    fn db_for(&mut self, id: u64, cx: &mut Context<Self>) -> Result<Option<(Arc<dyn Database>, ConnectionConfig)>, String> {
        let Some(source) = self.board().connection_of(id).cloned() else {
            return Ok(Some((self.db.clone(), self.config.clone())));
        };
        let key = (source.connection, source.database.trim().to_string());
        let Some(remote) = self.remotes.get_mut(&source.id).filter(|r| r.key == key) else {
            self.open_remote(source.id, cx);
            return self.db_for(id, cx);
        };
        if let Some(error) = &remote.error {
            return Err(format!("{}: {error}", name_of(&source)));
        }
        match &remote.db {
            Some(db) => Ok(Some((db.clone(), remote.config.clone()))),
            None => {
                if !remote.waiting.contains(&id) {
                    remote.waiting.push(id);
                }
                Ok(None)
            }
        }
    }

    /// Open connection object `id`'s connection, in the background; then
    /// run what waits on it.
    fn open_remote(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(object) = self.board().object(id).cloned() else { return };
        let database = object.database.trim().to_string();
        let key = (object.connection, database.clone());
        let saved = (object.connection != 0).then(|| AppState::store(cx).connection(object.connection)).flatten();
        let Some(base) = saved else {
            let error = match object.connection {
                0 => "Choose a saved connection in its settings.",
                _ => "Its saved connection is gone: choose another in its settings.",
            };
            let config = self.config.clone();
            self.remotes.insert(id, Remote { key, config, db: None, error: Some(error.into()), waiting: Vec::new() });
            cx.notify();
            return;
        };
        let config = if base.driver.is_file_based() || database.is_empty() { base } else { base.with_database(&database) };
        let remote = Remote { key: key.clone(), config: config.clone(), db: None, error: None, waiting: Vec::new() };
        self.remotes.insert(id, remote);
        let task = cx.background_spawn(async move { tm_connect::connect(&config) });
        cx.spawn(async move |this, cx| {
            let opened = task.await;
            this.update(cx, |this, cx| {
                let Some(remote) = this.remotes.get_mut(&id).filter(|r| r.key == key) else { return };
                match opened {
                    Ok(db) => remote.db = Some(db),
                    Err(err) => remote.error = Some(super::error_text(&err)),
                }
                for target in std::mem::take(&mut remote.waiting) {
                    this.refresh(target, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Open connection object `id`'s connection again, and run what it is
    /// linked to there.
    fn reconnect(&mut self, id: u64, cx: &mut Context<Self>) {
        self.remotes.remove(&id);
        self.open_remote(id, cx);
        for target in self.board().using(id) {
            self.refresh(target, cx);
        }
    }

    fn note(&mut self, id: u64, note: Option<String>, cx: &mut Context<Self>) {
        if let Some(live) = self.live.get_mut(&id) {
            live.loading = false;
            live.note = note;
        }
        cx.notify();
    }

    /// Exporter `id`: run its query, every row, then save them where asked
    /// (or at `path`, in a scripted run, as its extension says).
    fn export(&mut self, id: u64, path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(object) = self.board().object(id).cloned() else { return };
        let sql = metrics::bind(object.query.trim(), &self.board().values_for(id));
        if sql.is_empty() {
            return self.note(id, Some("Write its query in the panel on the right first.".into()), cx);
        }
        let (db, config) = match self.db_for(id, cx) {
            Ok(Some(found)) => found,
            Ok(None) => return self.note(id, Some("Its connection is still opening: try again in a moment.".into()), cx),
            Err(err) => return self.note(id, Some(err), cx),
        };
        let dialect = db.dialect();
        if !reads_or_may_write(&sql, &config, dialect, cx) {
            return self.note(id, Some(WRITES.into()), cx);
        }
        let extension = path.as_ref().and_then(|p| p.extension()).map(|e| e.to_string_lossy().to_lowercase());
        let format = format_of(extension.as_deref().unwrap_or(&object.format));
        if let Some(live) = self.live.get_mut(&id) {
            live.loading = true;
            live.note = None;
        }
        cx.notify();
        let name = name_of(&object);
        let task = cx.background_spawn(async move { db.execute(&sql).map(|rows| (rows, sql)) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok((rows, sql)) => {
                    this.note(id, None, cx);
                    let table = tm_sql::source_table(&sql, dialect)
                        .map(|t| TableInfo { schema: t.schema, ..TableInfo::new(t.name) });
                    let source = export::ExportSource {
                        columns: rows.columns,
                        rows: rows.rows,
                        table,
                        dialect,
                        name,
                        whole: None,
                    };
                    match path {
                        Some(path) => export::save_to(Rc::new(source), format, false, path, window, cx),
                        None => export::save(Rc::new(source), format, false, window, cx),
                    }
                }
                Err(err) => this.note(id, Some(super::error_text(&err)), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Importer `id`: a CSV or JSON file into its table, through the
    /// import dialog, or an SQL file run after a review (`path` in a
    /// scripted run; else one asked for); then what it links to runs again.
    fn import(&mut self, id: u64, path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(object) = self.board().object(id).cloned() else { return };
        if object.table.is_empty() {
            return self.note(id, Some("Choose its table in the panel on the right first.".into()), cx);
        }
        let (db, config) = match self.db_for(id, cx) {
            Ok(Some(found)) => found,
            Ok(None) => return self.note(id, Some("Its connection is still opening: try again in a moment.".into()), cx),
            Err(err) => return self.note(id, Some(err), cx),
        };
        self.note(id, None, cx);
        let table = TableInfo {
            schema: (!object.schema.is_empty()).then(|| object.schema.clone()),
            ..TableInfo::new(object.table.clone())
        };
        let weak = cx.entity().downgrade();
        // As a table tab's import: the safe mode asks first, or refuses.
        let go = move |confirm: bool, window: &mut Window, cx: &mut App| {
            let (weak, db, table) = (weak.clone(), db.clone(), table.clone());
            let Some(path) = path.clone() else {
                let paths = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("Import".into()),
                });
                window
                    .spawn(cx, async move |cx| {
                        let Ok(Ok(Some(paths))) = paths.await else { return };
                        let Some(path) = paths.into_iter().next() else { return };
                        cx.update(|window, cx| import_file(weak, id, db, table, path, confirm, window, cx)).ok();
                    })
                    .detach();
                return;
            };
            import_file(weak, id, db, table, path, confirm, window, cx);
        };
        let guard = Guard::new(&config);
        match guard.ask(true, cx) {
            Ask::Refuse => guard::refuse(window, cx),
            Ask::Password => guard.unlock(None, "Continue", window, cx, move |window, cx| go(true, window, cx)),
            ask => go(ask == Ask::Confirm, window, cx),
        }
    }

    /// Importer `id`'s tables, for its settings.
    fn load_tables(&mut self, id: u64, cx: &mut Context<Self>) {
        let db = match self.db_for(id, cx) {
            Ok(Some((db, _))) => db,
            Ok(None) => return,
            Err(err) => {
                if let Some(live) = self.live.get_mut(&id) {
                    live.tables = Some(Err(err));
                }
                return;
            }
        };
        let task = cx.background_spawn(async move { db.tables() });
        cx.spawn(async move |this, cx| {
            let tables = task.await;
            this.update(cx, |this, cx| {
                if let Some(live) = this.live.get_mut(&id) {
                    let tables = tables.map_err(|err| super::error_text(&err));
                    live.tables = Some(tables.map(|t| t.into_iter().filter(|t| t.kind == TableKind::Table).collect()));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// An input or dropdown passes its value on, or a button is pressed:
    /// what is linked to it, and on, runs again.
    fn submit(&mut self, id: u64, cx: &mut Context<Self>) {
        self.take_value(id, cx);
        let fired = self.board().fire(id);
        for control in &fired.submit {
            self.take_value(*control, cx);
        }
        self.save(cx);
        for target in fired.refresh {
            self.refresh(target, cx);
        }
        cx.notify();
    }

    /// An input's text or a dropdown's pick, as its value.
    fn take_value(&mut self, id: u64, cx: &App) {
        let Some(live) = self.live.get(&id) else { return };
        let value = match (&live.input, &live.picked) {
            (Some(input), _) => Some(input.read(cx).value().to_string()),
            (None, Some(picked)) => Some(picked.clone()),
            _ => None,
        };
        if let (Some(value), Some(object)) = (value, self.board_mut().object_mut(id)) {
            object.value = value;
        }
    }

    fn pick(&mut self, id: u64, value: String, cx: &mut Context<Self>) {
        if let Some(live) = self.live.get_mut(&id) {
            live.picked = Some(value);
        }
        let submit = self.board().object(id).map(|o| o.submit);
        if submit != Some(Submit::OnEvent) {
            self.submit(id, cx);
        }
        cx.notify();
    }

    /// Put an agent's object on the board named `board`, running it when
    /// that board is the one shown. Returns the board's name and the
    /// object's agent id.
    fn add_for_agent(&mut self, board: &str, object: Object, window: &mut Window, cx: &mut Context<Self>) -> (String, String) {
        // As wide as the canvas shows, once it has been drawn.
        let width = f32::from(self.canvas.get().size.width);
        let width = if width > 0. { width } else { metrics::DEFAULT_WIDTH };
        let mut boards = Boards { boards: std::mem::take(&mut self.boards) };
        let (ix, id) = boards.add(board, object, width);
        self.boards = boards.boards;
        if ix == self.active {
            self.make_live(id, window, cx);
            self.refresh(id, cx);
        }
        self.save(cx);
        cx.notify();
        placed(&self.boards[ix], id)
    }

    /// Do an agent's `edit` to the object `id` names, running it again
    /// when it is on the board shown. Whether it was there.
    fn edit_for_agent(&mut self, id: &str, edit: &metrics::Edit, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((ix, object)) = metrics::find_object(&self.boards, id) else { return false };
        self.boards[ix].edit(object, edit);
        match edit {
            metrics::Edit::Remove => {
                self.live.remove(&object);
                if self.selected == Some(object) {
                    self.select(None, window, cx);
                }
            }
            metrics::Edit::Change(_) => {
                if ix == self.active {
                    self.make_live(object, window, cx);
                    self.refresh(object, cx);
                }
                // Its settings show what it was: shown afresh.
                if self.selected == Some(object) {
                    self.selected = None;
                    self.select(Some(object), window, cx);
                }
            }
        }
        self.save(cx);
        cx.notify();
        true
    }

    fn add(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        // Below what is there, at the left.
        let y = self.board().objects.iter().map(|o| o.frame.y + o.frame.h).fold(0., f32::max);
        let id = self.board().next_id();
        let object = Object::new(id, kind, (20., (y + 20.).max(20.)));
        self.board_mut().objects.push(object);
        self.make_live(id, window, cx);
        self.refresh(id, cx);
        self.save(cx);
        self.select(Some(id), window, cx);
    }

    fn select(&mut self, id: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected == id {
            return;
        }
        self.selected = id;
        self.editing = id.and_then(|id| self.board().object(id).cloned()).map(|object| {
            let line = |text: &str, placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
                let placeholder = placeholder.to_string();
                cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(text.to_string()))
            };
            let label = line(&object.label, "Label", window, cx);
            let variable = line(&object.variable, "input", window, cx);
            let query = cx.new(|cx| {
                TextareaState::new(window, cx).auto_grow(4, 14).placeholder("SELECT …").default_value(object.query.clone())
            });
            let values =
                cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 8).placeholder("One per line").default_value(object.values.join("\n")));
            let database = line(&object.database, "The saved connection's own", window, cx);
            Editing { id: object.id, label, query, variable, values, database }
        });
        if let Some(id) = id.filter(|id| self.board().object(*id).is_some_and(|o| o.kind == Kind::Importer)) {
            self.load_tables(id, cx);
        }
        cx.notify();
    }

    /// The settings panel's text, into the object; then it runs again.
    fn apply(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else { return };
        let id = editing.id;
        let label = editing.label.read(cx).value().trim().to_string();
        let query = editing.query.read(cx).value().to_string();
        let variable = editing.variable.read(cx).value().trim().trim_start_matches('$').to_string();
        let values: Vec<String> =
            editing.values.read(cx).value().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        let database = editing.database.read(cx).value().trim().to_string();
        if let Some(object) = self.board_mut().object_mut(id)
            && object.kind == Kind::Connection
            && object.database != database
        {
            object.database = database;
            self.save(cx);
            self.reconnect(id, cx);
        }
        if let Some(object) = self.board_mut().object_mut(id) {
            let was = object.clone();
            object.label = label;
            object.query = query;
            if object.kind.holds_value() {
                object.variable = if variable.is_empty() { "input".into() } else { variable };
            }
            object.values = values;
            yours_if_changed(object, &was);
        }
        self.save(cx);
        self.refresh(id, cx);
        cx.notify();
    }

    fn change(&mut self, id: u64, change: impl FnOnce(&mut Object), cx: &mut Context<Self>) {
        if let Some(object) = self.board_mut().object_mut(id) {
            let was = object.clone();
            change(object);
            yours_if_changed(object, &was);
        }
        self.save(cx);
        cx.notify();
    }

    fn delete(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let users = self.board().using(id);
        let connection = self.board().object(id).is_some_and(|o| o.kind == Kind::Connection);
        self.board_mut().remove(id);
        self.live.remove(&id);
        self.remotes.remove(&id);
        if connection {
            for target in users {
                self.refresh(target, cx);
            }
        }
        self.select(None, window, cx);
        self.save(cx);
        cx.notify();
    }

    fn new_board(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = format!("Board {}", self.boards.len() + 1);
        self.boards.push(Board::new(tm_store::new_id(), name));
        self.save(cx);
        self.show_board(self.boards.len() - 1, window, cx);
    }

    fn duplicate_board(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mut copy = self.boards[ix].clone();
        copy.id = tm_store::new_id();
        copy.name = format!("{} copy", copy.name);
        copy.yours();
        self.boards.insert(ix + 1, copy);
        self.save(cx);
        self.show_board(ix + 1, window, cx);
    }

    fn delete_board(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.boards.remove(ix);
        if self.boards.is_empty() {
            self.boards.push(Board::new(tm_store::new_id(), "Board 1"));
        }
        self.save(cx);
        let active = if ix < self.active || self.active >= self.boards.len() { self.active.saturating_sub(1) } else { self.active };
        self.show_board(active, window, cx);
    }

    fn rename_board(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let name = self.boards[ix].name.clone();
        super::name_dialog::open("Rename Board", name, "Rename", None, move |name, _, _, cx| {
            weak.update(cx, |this, cx| {
                if let Some(board) = this.boards.get_mut(ix) {
                    board.name = name;
                }
                this.save(cx);
                cx.notify();
            })
            .ok();
        }, window, cx);
    }

    /// Save board `ix` to a JSON file, to import on another connection or
    /// Mac.
    fn export_board(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let board = self.boards[ix].clone();
        let name = format!("{}.json", board.name);
        let path = cx.prompt_for_new_path(&super::export::dirs_downloads(), Some(&name));
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = path.await else { return };
            let written = serde_json::to_string_pretty(&board)
                .map_err(|err| err.to_string())
                .and_then(|text| std::fs::write(&path, text).map_err(|err| err.to_string()));
            cx.update(|window, cx| match written {
                Ok(()) => window.push_toast(Toast::success(format!("Exported {}", path.display())), cx),
                Err(err) => window.push_toast(Toast::error(format!("Couldn't export the board: {err}")), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Add a board from a file [`Self::export_board`] wrote.
    fn import_board(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| this.import_from(&path, window, cx)).ok();
        })
        .detach();
    }

    pub fn import_from(&mut self, path: &std::path::Path, window: &mut Window, cx: &mut Context<Self>) {
        let read = std::fs::read_to_string(path)
            .map_err(|err| err.to_string())
            .and_then(|text| serde_json::from_str::<Board>(&text).map_err(|err| err.to_string()));
        match read {
            Ok(mut board) => {
                board.id = tm_store::new_id();
                board.yours();
                self.boards.push(board);
                self.save(cx);
                self.show_board(self.boards.len() - 1, window, cx);
            }
            Err(err) => window.push_toast(Toast::error(format!("Couldn't import the board: {err}")), cx),
        }
    }

    /// Lay the objects out in a row or a column, in their order.
    fn arrange(&mut self, across: bool, cx: &mut Context<Self>) {
        let mut at = 20.;
        for object in &mut self.board_mut().objects {
            if across {
                (object.frame.x, object.frame.y) = (at, 20.);
                at += object.frame.w + 20.;
            } else {
                (object.frame.x, object.frame.y) = (20., at);
                at += object.frame.h + 20.;
            }
        }
        self.save(cx);
        cx.notify();
    }

    /// Every object's query, again (the toolbar's Reload).
    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<u64> = self.board().objects.iter().map(|o| o.id).collect();
        for id in ids {
            self.refresh(id, cx);
        }
    }

    /// For scripted runs: add an object and set its query (an importer:
    /// its table; a connection object: a saved connection's NAME[/DATABASE]).
    pub fn dev_add(&mut self, kind: &str, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = Kind::ALL.into_iter().find(|k| k.label().to_lowercase().contains(&kind.to_lowercase())) else { return };
        self.add(kind, window, cx);
        if let Some(id) = self.selected {
            let arg = sql.to_string();
            let saved = AppState::store(cx).connection_list();
            self.change(
                id,
                move |o| match kind {
                    Kind::Importer => o.table = arg,
                    Kind::Connection => {
                        let (name, database) = arg.split_once('/').unwrap_or((&arg, ""));
                        o.connection = saved.iter().find(|c| c.name == name).map_or(0, |c| c.id);
                        o.database = database.to_string();
                    }
                    _ => o.query = arg,
                },
                cx,
            );
            self.select(None, window, cx);
            self.refresh(id, cx);
        }
    }

    /// For scripted runs: exporter `id` saves to `path`; importer `id`
    /// loads the file at `path`.
    pub fn dev_run(&mut self, id: u64, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match self.board().object(id).map(|o| o.kind) {
            Some(Kind::Exporter) => self.export(id, Some(path), window, cx),
            Some(Kind::Importer) => self.import(id, Some(path), window, cx),
            _ => {}
        }
    }

    /// For scripted runs: link the last two objects added.
    pub fn dev_link(&mut self, from: u64, to: u64, cx: &mut Context<Self>) {
        if self.board_mut().link(from, to) {
            self.save(cx);
            self.refresh(to, cx);
        }
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.drag else { return };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            cx.notify();
            return;
        }
        let snap = |v: f32| (v / SNAP).round() * SNAP;
        match *drag {
            Drag::Move { id, from, frame } => {
                let delta = event.position - from;
                let (x, y) = (snap(frame.x + f32::from(delta.x)).max(0.), snap(frame.y + f32::from(delta.y)).max(0.));
                if let Some(object) = self.board_mut().object_mut(id) {
                    (object.frame.x, object.frame.y) = (x, y);
                }
            }
            Drag::Resize { id, from, frame } => {
                let delta = event.position - from;
                let (w, h) = (snap(frame.w + f32::from(delta.x)).max(120.), snap(frame.h + f32::from(delta.y)).max(56.));
                if let Some(object) = self.board_mut().object_mut(id) {
                    (object.frame.w, object.frame.h) = (w, h);
                }
            }
            Drag::Link { ref mut at, .. } => *at = event.position,
        }
        cx.notify();
    }

    fn end_drag(&mut self, cx: &mut Context<Self>) {
        if let Some(Drag::Move { .. } | Drag::Resize { .. }) = self.drag.take() {
            self.save(cx);
        }
        cx.notify();
    }

    /// A link dragged here ends on `to`.
    fn drop_on(&mut self, to: u64, cx: &mut Context<Self>) {
        if let Some(Drag::Link { from, .. }) = self.drag {
            self.drag = None;
            if self.board_mut().link(from, to) {
                self.save(cx);
                // It reads the value from now on.
                self.refresh(to, cx);
            }
            cx.notify();
        }
    }
}

/// Whether a board may run `sql` on `config`'s connection: reads, and
/// writes only where its safe mode wouldn't ask.
fn reads_or_may_write(sql: &str, config: &ConnectionConfig, dialect: Dialect, cx: &App) -> bool {
    tm_sql::is_read_only(sql, dialect) || Guard::new(config).ask_for(&[sql.to_string()], dialect, true, cx) == Ask::Nothing
}

/// An exporter's file type, from its extension.
fn format_of(extension: &str) -> Format {
    Format::ALL.into_iter().find(|f| f.extension() == extension).unwrap_or(Format::Csv)
}

/// An object as named: its label, else its kind.
fn name_of(object: &Object) -> String {
    if object.label.trim().is_empty() { object.kind.label().to_string() } else { object.label.clone() }
}

fn qualified(schema: &str, name: &str) -> String {
    if schema.is_empty() { name.to_string() } else { format!("{schema}.{name}") }
}

/// The file at `path` into `table`: CSV or JSON through the import dialog,
/// SQL run after a review. Importer `id` then sets off what it links to.
#[allow(clippy::too_many_arguments)]
fn import_file(
    weak: WeakEntity<MetricsTab>,
    id: u64,
    db: Arc<dyn Database>,
    table: TableInfo,
    path: PathBuf,
    confirm: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let on_done: import::Done = Rc::new({
        let weak = weak.clone();
        move |_, cx| {
            weak.update(cx, |this, cx| this.submit(id, cx)).ok();
        }
    });
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("sql")) {
        backup::restore_file(db, confirm, on_done, path, window, cx);
        return;
    }
    let task = cx.background_spawn({
        let (db, table) = (db.clone(), table.clone());
        async move { db.columns(&table) }
    });
    window
        .spawn(cx, async move |cx| {
            let columns = task.await;
            cx.update(|window, cx| match columns {
                Ok(columns) => import::open_file(db, table, columns, path, confirm, on_done, window, cx),
                Err(err) => {
                    weak.update(cx, |this, cx| this.note(id, Some(super::error_text(&err)), cx)).ok();
                }
            })
            .ok();
        })
        .detach();
}

/// A link's curve in canvas points (from, its pulls, to): side to side
/// when `to` is to the right of `from`, else top to bottom or up.
fn route(from: Frame, to: Frame) -> [Point<Pixels>; 4] {
    let p = |x: f32, y: f32| point(px(x), px(y));
    let curve = |a: Point<Pixels>, b: Point<Pixels>, across: bool| {
        if across {
            let pull = ((b.x - a.x).abs() / 2.).max(px(40.));
            [a, point(a.x + pull, a.y), point(b.x - pull, b.y), b]
        } else {
            let pull = ((b.y - a.y) / 2.).max(px(30.)).min((b.y - a.y).abs().max(px(30.)));
            let pull = if b.y >= a.y { pull } else { -((a.y - b.y) / 2.).max(px(30.)) };
            [a, point(a.x, a.y + pull), point(b.x, b.y - pull), b]
        }
    };
    if to.x >= from.x + from.w + 20. {
        curve(p(from.x + from.w, from.y + from.h / 2.), p(to.x, to.y + to.h / 2.), true)
    } else if to.y >= from.y + from.h {
        curve(p(from.x + from.w / 2., from.y + from.h), p(to.x + to.w / 2., to.y), false)
    } else if to.y + to.h <= from.y {
        curve(p(from.x + from.w / 2., from.y), p(to.x + to.w / 2., to.y + to.h), false)
    } else {
        curve(p(from.x + from.w, from.y + from.h / 2.), p(to.x, to.y + to.h / 2.), true)
    }
}

/// The columns an object reads: those named, else the first ones.
fn columns(result: &QueryResult, x: &str, y: &[String]) -> Option<(usize, Vec<usize>)> {
    let find = |name: &str| result.columns.iter().position(|c| c == name);
    let x = if x.is_empty() { 0 } else { find(x)? };
    let y: Vec<usize> = if y.is_empty() {
        (0..result.columns.len()).filter(|ix| *ix != x).take(1).collect()
    } else {
        y.iter().filter_map(|name| find(name)).collect()
    };
    Some((x, y))
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        value => value.to_string(),
    }
}

impl MetricsTab {
    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let theme = cx.theme();
        let refresh_action = if self.running { "Pause automatic refresh" } else { "Resume automatic refresh" };
        let lock_action = if self.locked { "Unlock board layout" } else { "Lock board layout" };
        h_flex()
            .h(px(40.))
            .flex_shrink_0()
            .px_3()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .child(div().font_medium().text_sm().mr_2().child(self.board().name.clone()))
            .child(
                Button::new("metrics-status")
                    .ghost()
                    .small()
                    .icon(if self.running { IconName::CirclePause } else { IconName::CirclePlay })
                    .label(if self.running { "Refreshing" } else { "Paused" })
                    .accessibility_label(refresh_action)
                    .tooltip(refresh_action)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.running = !this.running;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("metrics-add")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .label("Add")
                    .dropdown_caret(true)
                    .dropdown_menu({
                        let view = view.clone();
                        move |menu, _, _| {
                            Kind::ALL.into_iter().fold(menu, |menu, kind| {
                                let view = view.clone();
                                menu.item(
                                    PopupMenuItem::new(kind.label()).icon(kind.icon()).on_click(move |_, window, cx| {
                                        view.update(cx, |this, cx| this.add(kind, window, cx)).ok();
                                    }),
                                )
                            })
                        }
                    }),
            )
            .child(
                Button::new("metrics-lock")
                    .ghost()
                    .small()
                    .selected(self.locked)
                    .icon(if self.locked { IconName::Lock } else { IconName::LockOpen })
                    .accessibility_label(lock_action)
                    .tooltip(lock_action)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.locked = !this.locked;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("metrics-grid")
                    .ghost()
                    .small()
                    .w_10()
                    .selected(self.show_grid)
                    .icon(IconName::LayoutGrid)
                    .dropdown_caret(true)
                    .accessibility_label("Grid and link options")
                    .tooltip("Grid and link options")
                    .dropdown_menu(move |menu, _, _| {
                        let item = |label: &'static str, act: fn(&mut MetricsTab, &mut Context<MetricsTab>)| {
                            let view = view.clone();
                            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                                view.update(cx, |this, cx| act(this, cx)).ok();
                            })
                        };
                        menu.item(item("Show Grid and Links", |this, cx| {
                            this.show_grid = !this.show_grid;
                            cx.notify();
                        }))
                        .separator()
                        .item(item("Arrange Left to Right", |this, cx| this.arrange(true, cx)))
                        .item(item("Arrange Top to Bottom", |this, cx| this.arrange(false, cx)))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_right()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Use $name in a query for a linked control's value"),
            )
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let weak = cx.entity().downgrade();
        v_flex()
            .w(px(SIDEBAR))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .h(px(40.))
                    .px_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().flex_1().text_xs().font_semibold().text_color(theme.muted_foreground).child("BOARDS"))
                    .child(
                        Button::new("metrics-new-board")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .accessibility_label("New board")
                            .tooltip("New board")
                            .on_click(cx.listener(|this, _, window, cx| this.new_board(window, cx))),
                    ),
            )
            .children(self.boards.iter().enumerate().map(|(ix, board)| {
                let weak = weak.clone();
                h_flex()
                    .id(("board", ix))
                    .mx_1()
                    .mt_1()
                    .px_2()
                    .h(px(28.))
                    .rounded_md()
                    .text_sm()
                    .gap_2()
                    .when(ix == self.active, |d| d.bg(theme.list_active).text_color(theme.foreground))
                    .hover(|d| d.bg(theme.list_hover))
                    .child(Icon::new(IconName::LayoutDashboard).size(px(14.)).text_color(theme.muted_foreground))
                    .child(div().flex_1().overflow_hidden().whitespace_nowrap().text_ellipsis().child(board.name.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.active != ix {
                            this.show_board(ix, window, cx);
                        }
                    }))
                    .context_menu(move |menu, _, _| {
                        let item = |label: &'static str, act: fn(&mut MetricsTab, usize, &mut Window, &mut Context<MetricsTab>)| {
                            let weak = weak.clone();
                            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                weak.update(cx, |this, cx| act(this, ix, window, cx)).ok();
                            })
                        };
                        menu.item(item("New…", |this, _, window, cx| this.new_board(window, cx)))
                            .item(item("Rename…", |this, ix, window, cx| this.rename_board(ix, window, cx)))
                            .item(item("Duplicate", |this, ix, window, cx| this.duplicate_board(ix, window, cx)))
                            .separator()
                            .item(item("Import Metrics Board…", |this, _, window, cx| this.import_board(window, cx)))
                            .item(item("Export Metrics Board…", |this, ix, window, cx| this.export_board(ix, window, cx)))
                            .separator()
                            .item(item("Delete", |this, ix, window, cx| this.delete_board(ix, window, cx)))
                    })
            }))
    }

    fn render_canvas(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let board = self.board();
        let width = board.objects.iter().map(|o| o.frame.x + o.frame.w).fold(0., f32::max) + 400.;
        let height = board.objects.iter().map(|o| o.frame.y + o.frame.h).fold(0., f32::max) + 400.;
        // The links, from a control's right edge to the left of what it feeds.
        let mut links: Vec<[Point<Pixels>; 4]> = board
            .links
            .iter()
            .filter_map(|link| Some(route(board.object(link.from)?.frame, board.object(link.to)?.frame)))
            .collect();
        let bounds = self.canvas.clone();
        if let Some(Drag::Link { from, at }) = &self.drag
            && let Some(source) = board.object(*from)
        {
            let start = point(px(source.frame.x + source.frame.w), px(source.frame.y + source.frame.h / 2.));
            let end = *at - bounds.get().origin;
            let pull = ((end.x - start.x).abs() / 2.).max(px(40.));
            links.push([start, point(start.x + pull, start.y), point(end.x - pull, end.y), end]);
        }
        let show_grid = self.show_grid;
        let (dot, line) = (theme.border, theme.chart_2);
        let empty = board.objects.is_empty();
        div()
            .id("metrics-canvas")
            .flex_1()
            .h_full()
            .overflow_scroll()
            .bg(theme.background)
            .on_mouse_move(cx.listener(|this, event, _, cx| this.mouse_move(event, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_drag(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_drag(cx)))
            .child(
                div()
                    .relative()
                    .w(px(width))
                    .h(px(height))
                    .min_w_full()
                    .min_h_full()
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.select(None, window, cx)))
                    .child(
                        canvas(
                            move |b, _, _| bounds.set(b),
                            move |b, _, window, _| {
                                if show_grid {
                                    let mut y = 0.;
                                    while y < f32::from(b.size.height) {
                                        let mut x = 0.;
                                        while x < f32::from(b.size.width) {
                                            window.paint_quad(fill(Bounds::new(b.origin + point(px(x), px(y)), size(px(1.5), px(1.5))), dot));
                                            x += SNAP * 2.;
                                        }
                                        y += SNAP * 2.;
                                    }
                                }
                                if !show_grid && links.is_empty() {
                                    return;
                                }
                                let mut path = PathBuilder::stroke(px(1.5));
                                for [from, pull_out, pull_in, to] in &links {
                                    let o = b.origin;
                                    path.move_to(o + *from);
                                    path.cubic_bezier_to(o + *to, o + *pull_out, o + *pull_in);
                                    // An arrowhead, along the curve's last pull.
                                    let (dx, dy) = (f32::from(to.x - pull_in.x), f32::from(to.y - pull_in.y));
                                    let len = (dx * dx + dy * dy).sqrt().max(1.);
                                    let (ux, uy) = (dx / len, dy / len);
                                    let tip = o + *to;
                                    for side in [-1., 1.] {
                                        path.move_to(tip);
                                        path.line_to(tip - point(px(ux * 8. - side * uy * 4.), px(uy * 8. + side * ux * 4.)));
                                    }
                                }
                                if let Ok(path) = path.build() {
                                    window.paint_path(path, line);
                                }
                            },
                        )
                        .absolute()
                        .size_full(),
                    )
                    .when(empty, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(40.))
                                .left(px(40.))
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Add a table, a chart or a control from Add in the toolbar."),
                        )
                    })
                    .children(board.objects.iter().map(|object| self.render_object(object, cx))),
            )
    }

    fn render_object(&self, object: &Object, cx: &mut Context<Self>) -> AnyElement {
        let body = div().flex_1().min_h_0().overflow_hidden().child(self.render_body(object, cx));
        let theme = cx.theme();
        let id = object.id;
        let frame = object.frame;
        let selected = self.selected == Some(id);
        let live = self.live.get(&id);
        let loading = live.is_some_and(|l| l.loading);
        let locked = self.locked;
        let header = h_flex()
            .id(("object-head", id as usize))
            .h(px(HEADER))
            .flex_shrink_0()
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .when(!locked, |d| d.cursor_grab())
            .child(Icon::new(object.kind.icon()).size(px(14.)).text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().text_xs().font_semibold().overflow_hidden().whitespace_nowrap().text_ellipsis().child(object.label.clone()))
            .when(object.kind.shows_rows(), |d| {
                let name = if object.label.is_empty() { object.kind.label() } else { &object.label };
                d.child(
                    Button::new(("object-refresh", id as usize))
                        .ghost()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .loading(loading)
                        .accessibility_label(format!("Refresh {name}"))
                        .tooltip("Refresh")
                        .on_click(cx.listener(move |this, _, _, cx| this.refresh(id, cx))),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.select(Some(id), window, cx);
                    if !this.locked {
                        this.drag = Some(Drag::Move { id, from: event.position, frame });
                    }
                }),
            );
        let sends = object.kind.sends();
        div()
            .id(("object", id as usize))
            .absolute()
            .left(px(frame.x))
            .top(px(frame.y))
            .w(px(frame.w))
            .h(px(frame.h))
            .child(
                v_flex()
                    .size_full()
                    .rounded_lg()
                    .border_1()
                    .border_color(if selected { theme.ring } else { theme.border })
                    .when(selected, |d| d.border_2())
                    .bg(theme.background)
                    .shadow_sm()
                    .overflow_hidden()
                    .child(header)
                    .child(body),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.select(Some(id), window, cx);
                }),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(move |this, _, _, cx| this.drop_on(id, cx)))
            // The green dot: drag from it to what this feeds.
            .when(sends && !locked, |d| {
                d.child(
                    div()
                        .id(("object-dot", id as usize))
                        .absolute()
                        .right(px(-6.))
                        .top(px(frame.h / 2. - 6.))
                        .size(px(12.))
                        .rounded_full()
                        .border_2()
                        .border_color(theme.background)
                        .bg(theme.success)
                        .cursor_crosshair()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.drag = Some(Drag::Link { from: id, at: event.position });
                                cx.notify();
                            }),
                        ),
                )
            })
            .when(!locked, |d| {
                d.child(
                    div()
                        .id(("object-size", id as usize))
                        .absolute()
                        .right_0()
                        .bottom_0()
                        .size(px(12.))
                        .cursor_nwse_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.drag = Some(Drag::Resize { id, from: event.position, frame });
                                cx.notify();
                            }),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_body(&self, object: &Object, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let id = object.id;
        let live = self.live.get(&id);
        let note = |text: String, color: Hsla| div().p_3().text_xs().text_color(color).child(text).into_any_element();
        match object.kind {
            Kind::Input => match live.and_then(|l| l.input.clone()) {
                Some(input) => v_flex()
                    .p_2()
                    .gap_1()
                    .child(Input::new(&input).small())
                    .child(div().text_xs().text_color(muted).child(format!("${}", object.variable)))
                    .into_any_element(),
                None => div().into_any_element(),
            },
            Kind::Dropdown => {
                let mut choices = object.values.clone();
                if let Some(Ok(rows)) = live.and_then(|l| l.result.as_ref()) {
                    choices.extend(rows.rows.iter().filter_map(|r| r.first()).map(text));
                }
                let current = live.and_then(|l| l.picked.clone()).unwrap_or_else(|| object.value.clone());
                let weak = cx.entity().downgrade();
                v_flex()
                    .p_2()
                    .gap_1()
                    .child(
                        Button::new(("dropdown", id as usize))
                            .outline()
                            .small()
                            .w_full()
                            .justify_start()
                            .label(if current.is_empty() { "Choose…".to_string() } else { current.clone() })
                            .dropdown_caret(true)
                            .dropdown_menu(move |menu, _, _| {
                                choices.iter().fold(menu, |menu, choice| {
                                    let (weak, choice) = (weak.clone(), choice.clone());
                                    menu.item(PopupMenuItem::new(choice.clone()).checked(choice == current).on_click(move |_, _, cx| {
                                        weak.update(cx, |this, cx| this.pick(id, choice.clone(), cx)).ok();
                                    }))
                                })
                            }),
                    )
                    .child(div().text_xs().text_color(muted).child(format!("${}", object.variable)))
                    .into_any_element()
            }
            Kind::Button => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Button::new(("button", id as usize))
                        .primary()
                        .small()
                        .label(object.label.clone())
                        .on_click(cx.listener(move |this, _, _, cx| this.submit(id, cx))),
                )
                .into_any_element(),
            Kind::Exporter | Kind::Importer => {
                let exporter = object.kind == Kind::Exporter;
                let (label, about) = if exporter {
                    (format!("Export {}…", format_of(&object.format).label()), "Saves its query's rows to a file".to_string())
                } else if object.table.is_empty() {
                    ("Import…".to_string(), "Choose its table in its settings".to_string())
                } else {
                    ("Import…".to_string(), format!("CSV, JSON or SQL into {}", qualified(&object.schema, &object.table)))
                };
                let note = live.and_then(|l| l.note.clone());
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .px_2()
                    .child(
                        Button::new(("transfer", id as usize))
                            .primary()
                            .small()
                            .icon(object.kind.icon())
                            .loading(live.is_some_and(|l| l.loading))
                            .label(label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if exporter {
                                    this.export(id, None, window, cx);
                                } else {
                                    this.import(id, None, window, cx);
                                }
                            })),
                    )
                    .child(match note {
                        Some(note) => div().text_xs().text_color(theme.danger).line_clamp(2).child(note),
                        None => div().text_xs().text_color(muted).overflow_hidden().whitespace_nowrap().text_ellipsis().child(about),
                    })
                    .into_any_element()
            }
            Kind::Connection => {
                let saved = (object.connection != 0).then(|| AppState::store(cx).connection_list()).unwrap_or_default();
                let connection = saved.iter().find(|c| c.id == object.connection);
                let remote = self.remotes.get(&id);
                let (dot, status) = match remote {
                    Some(Remote { error: Some(error), .. }) => (theme.danger, error.clone()),
                    Some(Remote { db: Some(_), .. }) => {
                        let n = self.board().using(id).len();
                        (theme.success, format!("Open · {n} object{} {}", super::plural(n), if n == 1 { "uses it" } else { "use it" }))
                    }
                    Some(_) => (theme.warning, "Opening…".to_string()),
                    None => (muted, "Not open".to_string()),
                };
                let failed = remote.is_some_and(|r| r.error.is_some());
                v_flex()
                    .p_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .when_some(connection, |d, c| d.child(driver_badge(c.driver, 18., cx)))
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(connection.map_or_else(|| "No connection chosen".into(), |c| c.name.clone())),
                            )
                            .when(!object.database.is_empty(), |d| {
                                d.child(div().text_xs().text_color(muted).child(format!("/ {}", object.database)))
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(div().size(px(7.)).rounded_full().bg(dot).flex_shrink_0())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(if failed { theme.danger } else { muted })
                                    .line_clamp(2)
                                    .child(status),
                            )
                            .when(failed && object.connection != 0, |d| {
                                d.child(
                                    Button::new(("reconnect", id as usize))
                                        .ghost()
                                        .xsmall()
                                        .label("Try again")
                                        .on_click(cx.listener(move |this, _, _, cx| this.reconnect(id, cx))),
                                )
                            }),
                    )
                    .into_any_element()
            }
            _ => {
                let Some(live) = live else { return div().into_any_element() };
                let rows = match &live.result {
                    None if object.query.trim().is_empty() => {
                        return note("Click the object, then write its query in the panel on the right.".into(), muted);
                    }
                    None => return note("Loading…".into(), muted),
                    Some(Err(err)) => return note(err.clone(), theme.danger),
                    Some(Ok(rows)) => rows,
                };
                match object.kind {
                    Kind::Table => match &live.grid {
                        Some(grid) => super::grid::data_table(grid, cx).into_any_element(),
                        None => div().into_any_element(),
                    },
                    Kind::Scoreboard => {
                        let find = |name: &str, fallback: usize| {
                            if name.is_empty() { Some(fallback) } else { rows.columns.iter().position(|c| c == name) }
                        };
                        let first = rows.rows.first();
                        let score = find(&object.x, 0).and_then(|ix| first?.get(ix)).map(text).unwrap_or_else(|| "–".into());
                        let detail = object
                            .y
                            .first()
                            .map(String::as_str)
                            .and_then(|name| find(name, 1))
                            .or((rows.columns.len() > 1 && object.y.is_empty()).then_some(1))
                            .and_then(|ix| first?.get(ix))
                            .map(text);
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .child(div().text_3xl().font_semibold().child(score))
                            .when_some(detail, |d, detail| d.child(div().text_sm().text_color(muted).child(detail)))
                            .into_any_element()
                    }
                    kind => self.render_chart(kind, object, rows, cx),
                }
            }
        }
    }

    fn render_chart(&self, kind: Kind, object: &Object, rows: &QueryResult, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let Some((x, ys)) = columns(rows, &object.x, &object.y).filter(|(_, ys)| !ys.is_empty()) else {
            return div().p_3().text_xs().text_color(theme.muted_foreground).child("Choose its columns in the panel on the right.").into_any_element();
        };
        let palette = [theme.chart_1, theme.chart_2, theme.chart_3, theme.chart_4, theme.chart_5];
        let series = |y: usize| -> Vec<(SharedString, f64)> {
            rows.rows.iter().map(|r| (SharedString::from(r.get(x).map(text).unwrap_or_default()), r.get(y).and_then(Value::as_f64).unwrap_or(0.))).collect()
        };
        let chart: AnyElement = match kind {
            Kind::Pie => {
                let data: Vec<(SharedString, f64, Hsla)> =
                    series(ys[0]).into_iter().enumerate().map(|(ix, (label, v))| (label, v, palette[ix % palette.len()])).collect();
                PieChart::new(data)
                    .value(|d| d.1 as f32)
                    .color(|d| d.2)
                    .label(|d| d.0.clone())
                    .outer_radius(110.)
                    .inner_radius(50.)
                    .into_any_element()
            }
            Kind::Line => {
                let all: Vec<Vec<(SharedString, f64)>> = ys.iter().map(|y| series(*y)).collect();
                let (low, high) = all.iter().flatten().fold((0f64, 0f64), |(lo, hi), (_, v)| (lo.min(*v), hi.max(*v)));
                // One line per y column, over the same scale.
                div()
                    .relative()
                    .size_full()
                    .children(all.into_iter().enumerate().map(|(ix, data)| {
                        div()
                            .absolute()
                            .inset_0()
                            .child(
                                LineChart::new(data)
                                    .x(|d| d.0.clone())
                                    .y(|d| d.1)
                                    .stroke(palette[ix % palette.len()])
                                    .y_domain(low, high.max(low + 1.))
                                    .x_axis(ix == 0)
                                    .grid(ix == 0)
                                    .dot(),
                            )
                    }))
                    .into_any_element()
            }
            _ => v_flex()
                .size_full()
                .children(ys.iter().enumerate().map(|(ix, y)| {
                    let color = palette[ix % palette.len()];
                    div().flex_1().min_h_0().child(BarChart::new(series(*y)).band(|d| d.0.clone()).value(|d| d.1).fill(move |_, _, _, _| color))
                }))
                .into_any_element(),
        };
        let legend = (ys.len() > 1).then(|| {
            h_flex().gap_3().px_2().children(ys.iter().enumerate().map(|(ix, y)| {
                h_flex()
                    .gap_1()
                    .text_xs()
                    .child(div().size(px(8.)).rounded_full().bg(palette[ix % palette.len()]))
                    .child(rows.columns[*y].clone())
            }))
        });
        v_flex().size_full().p_2().children(legend).child(div().flex_1().min_h_0().child(chart)).into_any_element()
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editing = self.editing.as_ref()?;
        let object = self.board().object(editing.id)?.clone();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let id = object.id;
        let columns: Vec<String> = match self.live.get(&id).and_then(|l| l.result.as_ref()) {
            Some(Ok(rows)) => rows.columns.clone(),
            _ => Vec::new(),
        };
        let heading = |text: &'static str| div().pt_3().pb_1().text_xs().font_semibold().text_color(muted).child(text);
        let weak = cx.entity().downgrade();
        // A column menu: one column, or (`many`) a set of them.
        let column_menu = |name: &'static str, chosen: Vec<String>, many: bool, set: fn(&mut Object, String, bool)| {
            let (weak, columns) = (weak.clone(), columns.clone());
            let label = if chosen.is_empty() { "Automatic".to_string() } else { chosen.join(", ") };
            Button::new(name)
                .outline()
                .small()
                .w_full()
                .justify_start()
                .label(label)
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    columns.iter().fold(menu, |menu, column| {
                        let (weak, column) = (weak.clone(), column.clone());
                        let on = chosen.contains(&column);
                        menu.item(PopupMenuItem::new(column.clone()).checked(on).on_click(move |_, _, cx| {
                            let column = column.clone();
                            weak.update(cx, |this, cx| this.change(id, |o| set(o, column, many), cx)).ok();
                        }))
                    })
                })
        };
        let (x_name, y_name) = match object.kind {
            Kind::Scoreboard => ("Score", "Detail"),
            Kind::Pie => ("Label", "Value"),
            _ => ("X axis", "Y axis"),
        };
        let refresh_menu = {
            let weak = weak.clone();
            let current = object.refresh;
            Button::new("object-refresh-rate")
                .outline()
                .small()
                .w_full()
                .justify_start()
                .label(current.label())
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    Refresh::CHOICES.into_iter().fold(menu, |menu, choice| {
                        let weak = weak.clone();
                        menu.item(PopupMenuItem::new(choice.label()).checked(choice == current).on_click(move |_, _, cx| {
                            weak.update(cx, |this, cx| this.change(id, |o| o.refresh = choice, cx)).ok();
                        }))
                    })
                })
        };
        let submit_menu = {
            let weak = weak.clone();
            let (current, kind) = (object.submit, object.kind);
            let choices: &[Submit] = if kind == Kind::Dropdown { &[Submit::OnChange, Submit::OnEvent] } else { &[Submit::OnChange, Submit::EndEditing, Submit::OnEvent] };
            Button::new("object-submit")
                .outline()
                .small()
                .w_full()
                .justify_start()
                .label(current.label(kind))
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    choices.iter().fold(menu, |menu, choice| {
                        let (weak, choice) = (weak.clone(), *choice);
                        menu.item(PopupMenuItem::new(choice.label(kind)).checked(choice == current).on_click(move |_, _, cx| {
                            weak.update(cx, |this, cx| this.change(id, |o| o.submit = choice, cx)).ok();
                        }))
                    })
                })
        };
        let runs_query = object.kind.shows_rows() || matches!(object.kind, Kind::Dropdown | Kind::Exporter);
        // A menu of choices, the one picked ticked.
        let menu = |name: &'static str, label: String, choices: Vec<(String, bool, Rc<dyn Fn(&mut Object)>)>| {
            let weak = weak.clone();
            Button::new(name).outline().small().w_full().justify_start().label(label).dropdown_caret(true).dropdown_menu(
                move |menu, _, _| {
                    choices.iter().fold(menu, |menu, (label, on, set)| {
                        let (weak, set) = (weak.clone(), set.clone());
                        menu.item(PopupMenuItem::new(label.clone()).checked(*on).on_click(move |_, _, cx| {
                            let set = set.clone();
                            weak.update(cx, |this, cx| this.change(id, move |o| set(o), cx)).ok();
                        }))
                    })
                },
            )
        };
        let format_menu = {
            let current = format_of(&object.format);
            let choices = Format::ALL
                .into_iter()
                .map(|f| (f.label().to_string(), f == current, Rc::new(move |o: &mut Object| o.format = f.extension().into()) as Rc<dyn Fn(&mut Object)>))
                .collect();
            menu("object-format", current.label().to_string(), choices)
        };
        let table_menu = {
            let tables = match self.live.get(&id).and_then(|l| l.tables.as_ref()) {
                Some(Ok(tables)) => tables.clone(),
                _ => Vec::new(),
            };
            let label =
                if object.table.is_empty() { "Choose a table".to_string() } else { qualified(&object.schema, &object.table) };
            let choices = tables
                .into_iter()
                .map(|t| {
                    let on = t.name == object.table && t.schema.as_deref().unwrap_or("") == object.schema;
                    let label = qualified(t.schema.as_deref().unwrap_or(""), &t.name);
                    let set = Rc::new(move |o: &mut Object| {
                        o.table = t.name.clone();
                        o.schema = t.schema.clone().unwrap_or_default();
                    }) as Rc<dyn Fn(&mut Object)>;
                    (label, on, set)
                })
                .collect();
            menu("object-table", label, choices)
        };
        let tables_note = match self.live.get(&id).and_then(|l| l.tables.as_ref()) {
            None => Some("Reading its tables…".to_string()),
            Some(Err(err)) => Some(err.clone()),
            Some(Ok(_)) => None,
        };
        let connection_menu = {
            let saved = AppState::store(cx).connection_list();
            let selected = saved.iter().find(|c| c.id == object.connection);
            let label = selected.map_or_else(|| "Choose a connection".into(), |c| c.name.clone());
            let weak = weak.clone();
            Button::new("object-connection")
                .outline()
                .small()
                .w_full()
                .justify_start()
                .accessibility_label(label.clone())
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1p5()
                        .when_some(selected, |d, c| d.child(driver_icon(c.driver, cx).size(px(14.)).flex_shrink_0()))
                        .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(label)),
                )
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, cx| {
                    saved.iter().fold(menu.check_side(Side::Right), |menu, c| {
                        let (weak, chosen) = (weak.clone(), c.id);
                        menu.item(
                            PopupMenuItem::new(c.name.clone())
                                .icon(driver_icon(c.driver, cx))
                                .checked(c.id == object.connection)
                                .on_click(move |_, _, cx| {
                                    weak.update(cx, |this, cx| {
                                        this.change(id, |o| o.connection = chosen, cx);
                                        this.reconnect(id, cx);
                                    })
                                    .ok();
                                }),
                        )
                    })
                })
        };
        let charted = matches!(object.kind, Kind::Scoreboard | Kind::Bar | Kind::Line | Kind::Pie);
        let names = metrics::names(&object.query);
        Some(
            v_flex()
                .id("metrics-settings")
                .w(px(SETTINGS))
                .flex_shrink_0()
                .h_full()
                .overflow_y_scroll()
                .p_3()
                .border_l_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .child(
                    h_flex()
                        .gap_1p5()
                        .text_sm()
                        .font_semibold()
                        .child(Icon::new(object.kind.icon()).size(px(14.)).text_color(muted))
                        .child(object.kind.label()),
                )
                .child(heading("Label"))
                .child(Input::new(&editing.label).small())
                .when(runs_query, |d| {
                    d.child(heading(if object.kind == Kind::Dropdown { "Query (its first column; or list values below)" } else { "Query" }))
                        .child(Textarea::new(&editing.query).small())
                        .when(!names.is_empty(), |d| {
                            d.child(div().pt_1().text_xs().text_color(muted).child(format!(
                                "Reads {} from linked controls",
                                names.iter().map(|n| format!("${n}")).collect::<Vec<_>>().join(", ")
                            )))
                        })
                })
                .when(charted, |d| {
                    let x = (!object.x.is_empty()).then(|| object.x.clone()).into_iter().collect();
                    d.child(heading(x_name))
                        .child(column_menu("object-x", x, false, |o, c, _| o.x = if o.x == c { String::new() } else { c }))
                        .child(heading(y_name))
                        .child(column_menu("object-y", object.y.clone(), matches!(object.kind, Kind::Bar | Kind::Line), |o, c, many| {
                            if o.y.contains(&c) {
                                o.y.retain(|y| *y != c);
                            } else if many {
                                o.y.push(c);
                            } else {
                                o.y = vec![c];
                            }
                        }))
                        .when(columns.is_empty(), |d| d.child(div().pt_1().text_xs().text_color(muted).child("Columns show once the query has run.")))
                })
                .when(object.kind.shows_rows(), |d| d.child(heading("Refresh")).child(refresh_menu))
                .when(object.kind.holds_value(), |d| {
                    d.child(heading("Variable name")).child(Input::new(&editing.variable).small()).child(heading("Submit")).child(submit_menu)
                })
                .when(object.kind == Kind::Dropdown, |d| d.child(heading("Values")).child(Textarea::new(&editing.values).small()))
                .when(object.kind == Kind::Exporter, |d| d.child(heading("Format")).child(format_menu))
                .when(object.kind == Kind::Importer, |d| {
                    d.child(heading("Table"))
                        .child(table_menu)
                        .when_some(tables_note, |d, note| d.child(div().pt_1().text_xs().text_color(muted).child(note)))
                        .child(div().pt_1().text_xs().text_color(muted).child(
                            "A CSV or JSON file goes in through the import dialog; an SQL file runs as it is, after a look.",
                        ))
                })
                .when(object.kind == Kind::Connection, |d| {
                    d.child(heading("Connection"))
                        .child(connection_menu)
                        .child(heading("Database"))
                        .child(Input::new(&editing.database).small())
                        .child(div().pt_1().text_xs().text_color(muted).child(
                            "Link it to the objects that should run there: its safe mode applies to them.",
                        ))
                })
                .child(
                    h_flex()
                        .pt_4()
                        .gap_2()
                        .child(
                            Button::new("object-apply")
                                .primary()
                                .small()
                                .label("OK")
                                .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("object-delete")
                                .ghost()
                                .small()
                                .icon(IconName::Trash)
                                .label("Delete")
                                .on_click(cx.listener(move |this, _, window, cx| this.delete(id, window, cx))),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for MetricsTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = self.render_settings(cx);
        h_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .child(self.render_sidebar(cx))
            .child(v_flex().flex_1().min_w_0().h_full().child(self.render_toolbar(cx)).child(self.render_canvas(cx)))
            .children(settings)
    }
}
