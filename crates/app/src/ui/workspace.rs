//! An open connection: toolbar, sidebar (tables, history, favourites) and
//! tabs.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use gpui_kit::{
    component::tooltip::Tooltip,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex, h_resizable,
        input::{Input, InputEvent, InputState},
        kbd::Kbd,
        menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
        popover::{Popover, PopoverState},
        resizable_panel,
        spinner::Spinner,
        tab::{Tab, TabBar},
        v_flex, v_resizable,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{
    Ask, Console, ConnectionConfig, Database, Driver, Logged, ObjectInfo, ObjectKind, Swappable, TableInfo,
    TableKind, Tag,
};
use tm_sql::SchemaTable;
use tm_store::{Favorite, HistoryEntry, OpenTabs, SavedTab, UiState};

use super::{
    actions::*,
    assistant::{AssistantEvent, AssistantPanel},
    backup,
    completion::SharedSchema,
    console::{ConsolePanel, OpenStatement},
    diagram::{DiagramEvent, DiagramTab},
    export,
    guard::{self, Guard},
    metrics::MetricsTab,
    migrate::{MigrateEvent, MigrateTab},
    processes::ProcessesTab,
    users::UsersTab,
    name_dialog,
    new_table,
    picker::{self, PickItem},
    query_tab::{QueryTab, QueryTabEvent},
    sql_dialog,
    table_tab::{TableTab, TableTabEvent},
};
use super::changes::{Edits, TableOp, TableOps};
use super::plural;
use super::sql_dialog::{Batch, Stopped};
use crate::{agents::Working, state::AppState};

pub enum WorkspaceEvent {
    Disconnect,
    /// Open another connection beside this one.
    OpenAnother,
    /// Change this connection's settings, to connect again with them.
    Edit,
    /// Connected anew (see `use_connection`), maybe with other settings.
    Reconnected,
}

impl EventEmitter<WorkspaceEvent> for Workspace {}

#[derive(Clone)]
enum TabItem {
    Table(Entity<TableTab>),
    Query(Entity<QueryTab>),
    Diagram(Entity<DiagramTab>),
    Migrate(Entity<MigrateTab>),
    Metrics(Entity<MetricsTab>),
    Processes(Entity<ProcessesTab>),
    Users(Entity<UsersTab>),
}

impl TabItem {
    /// Changes pending in the tab: a table's rows and structure, a
    /// query's result.
    fn changes(&self, cx: &App) -> usize {
        match self {
            TabItem::Table(tab) => {
                let tab = tab.read(cx);
                tab.data_changes(cx) + tab.structure_view().read(cx).change_count(cx)
            }
            TabItem::Query(tab) => tab.read(cx).data_changes(cx),
            _ => 0,
        }
    }

    fn entity_id(&self) -> EntityId {
        match self {
            TabItem::Table(tab) => tab.entity_id(),
            TabItem::Query(tab) => tab.entity_id(),
            TabItem::Diagram(tab) => tab.entity_id(),
            TabItem::Migrate(tab) => tab.entity_id(),
            TabItem::Metrics(tab) => tab.entity_id(),
            TabItem::Processes(tab) => tab.entity_id(),
            TabItem::Users(tab) => tab.entity_id(),
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        match self {
            TabItem::Table(tab) => tab.read(cx).table.display_name().into(),
            TabItem::Query(tab) => tab.read(cx).title.clone(),
            TabItem::Diagram(_) => "ER Diagram".into(),
            TabItem::Migrate(_) => "Migrate to PostgreSQL".into(),
            TabItem::Metrics(_) => "Metrics".into(),
            TabItem::Processes(_) => "Process List".into(),
            TabItem::Users(_) => "Users".into(),
        }
    }

    fn icon(&self, cx: &App) -> IconName {
        match self {
            TabItem::Table(tab) if tab.read(cx).table.kind == TableKind::View => IconName::Eye,
            TabItem::Table(_) => IconName::Table,
            TabItem::Query(tab) if tab.read(cx).path.is_some() => IconName::FileCode,
            TabItem::Query(_) => IconName::SquareTerminal,
            TabItem::Diagram(_) => IconName::Network,
            TabItem::Migrate(_) => IconName::ArrowRightLeft,
            TabItem::Metrics(_) => IconName::LayoutDashboard,
            TabItem::Processes(_) => IconName::Activity,
            TabItem::Users(_) => IconName::Users,
        }
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            TabItem::Table(tab) => tab.read(cx).focus_handle(cx),
            TabItem::Query(tab) => tab.read(cx).editor.read(cx).focus_handle(cx),
            TabItem::Diagram(tab) => tab.read(cx).focus_handle(cx),
            TabItem::Migrate(tab) => tab.read(cx).focus_handle(cx),
            TabItem::Metrics(tab) => tab.read(cx).focus_handle(cx),
            TabItem::Processes(tab) => tab.read(cx).focus_handle(cx),
            TabItem::Users(tab) => tab.read(cx).focus_handle(cx),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarMode {
    Items,
    History,
    Favorites,
}

/// What the toolbar's Commit runs: the places with changes, and their
/// statements in the order they run.
#[derive(Clone)]
struct CommitPlan {
    sources: Vec<Edits>,
    batches: Vec<Batch>,
    /// Each batch's place in `sources`.
    from: Vec<usize>,
    /// It runs as one transaction.
    together: bool,
}

/// The toolbar count's tooltip: the changes per table, and how they'll go.
fn pending_summary(tables: &[(String, usize)], how: Option<&'static str>, keys: Option<Kbd>, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let (muted, warning) = (theme.muted_foreground, theme.warning);
    v_flex()
        .gap_0p5()
        .py_0p5()
        .text_xs()
        .children(tables.iter().map(|(name, count)| {
            h_flex()
                .gap_6()
                .justify_between()
                .child(name.clone())
                .child(div().text_color(muted).child(format!("{count} change{}", plural(*count))))
        }))
        .when_some(how, |d, how| d.child(div().mt_1().text_color(warning).child(how)))
        .child(
            h_flex()
                .mt_1()
                .gap_3()
                .justify_between()
                .text_color(muted)
                .child("Click to preview the SQL")
                .children(keys),
        )
}

/// The room kept at each end of the address for its status.
const ADDRESS_SLOT: f32 = 34.;

/// The address's width where there's room, and its narrowest: the badge,
/// tag and a few letters of the name.
const ADDRESS_WIDE: f32 = 360.;
const ADDRESS_NARROWEST: f32 = 220.;

/// The toolbar's gaps either side of the address (`gap_1`).
const ADDRESS_GAPS: f32 = 8.;

/// The toolbar's button groups as last laid out. The address gives way to
/// them, down to its narrowest; past that the database and SQL buttons
/// drop their names, and take them back once there's room.
#[derive(Default)]
struct ToolbarFit {
    /// The left buttons' width as drawn, and with their names (and the
    /// database name they were measured with).
    left: Cell<f32>,
    left_full: Cell<f32>,
    measured_with: RefCell<String>,
    right: Cell<f32>,
    /// Whether the last frame drew the buttons without their names.
    compact: Cell<bool>,
}

impl ToolbarFit {
    /// Whether the buttons with their names leave the address less than
    /// its narrowest of `room`.
    fn too_narrow(&self, room: f32) -> bool {
        let full = self.left_full.get();
        full > 0. && full + self.right.get() + ADDRESS_NARROWEST + ADDRESS_GAPS > room
    }

    /// The address's least width: what the buttons leave, from its
    /// narrowest to the width it has where there's room.
    fn address_min(&self, room: f32) -> f32 {
        match self.left.get() {
            0. => ADDRESS_WIDE,
            left => (room - left - self.right.get() - ADDRESS_GAPS).clamp(ADDRESS_NARROWEST, ADDRESS_WIDE),
        }
    }

    /// A group's buttons laid out: its width from its first to its last.
    /// A change draws the toolbar again, to fit them.
    fn laid_out(&self, left: bool, children: &[Bounds<Pixels>], window: &mut Window) {
        let (Some(first), Some(last)) = (children.first(), children.last()) else {
            return;
        };
        let width = f32::from(last.right() - first.left());
        let cell = if left { &self.left } else { &self.right };
        let mut changed = (cell.get() - width).abs() > 0.5;
        cell.set(width);
        if left && !self.compact.get() {
            changed |= (self.left_full.get() - width).abs() > 0.5;
            self.left_full.set(width);
        }
        if changed {
            window.refresh();
        }
    }
}

/// The address as the trigger of its menu, outlined while that is open.
#[derive(IntoElement)]
struct AddressTrigger {
    pill: Stateful<Div>,
    open: bool,
}

impl gpui_kit::component::Selectable for AddressTrigger {
    fn selected(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    fn is_selected(&self) -> bool {
        self.open
    }
}

impl RenderOnce for AddressTrigger {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        self.pill.when(self.open, |d| d.border_color(cx.theme().ring))
    }
}

/// How the connection is doing, at the head of the address's menu.
#[derive(Clone)]
enum MenuStatus {
    Fine,
    Working(SharedString),
    /// It didn't answer, with what went wrong.
    Failing(SharedString),
}

const AGENT_PULSE_MIN: f32 = 0.9;

fn agent_status_icon(working: &Working, background: Hsla, min_opacity: f32, cx: &App) -> Icon {
    let theme = cx.theme();
    let (glyph, mut ink) = if working.asking {
        (IconName::Hourglass, theme.warning)
    } else {
        (IconName::Bot, theme.primary)
    };
    // Keep the small glyph legible on the address tint and the muted menu row.
    let luminance = |color: Hsla| {
        let rgb = color.to_rgb();
        let linear = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
    };
    let backdrop = luminance(background);
    let stroke = luminance(background.blend(ink.opacity(min_opacity)));
    if (stroke.max(backdrop) + 0.05) / (stroke.min(backdrop) + 0.05) < 3.0 {
        let shade = if theme.is_dark() { white() } else { black() };
        ink = ink.blend(shade.opacity(0.32));
    }
    Icon::new(glyph).size(px(16.)).text_color(ink)
}

/// The address's menu, as the workspace last saw things.
#[derive(Clone)]
struct AddressMenu {
    name: SharedString,
    subtitle: SharedString,
    driver: Driver,
    id: u64,
    status: MenuStatus,
    agent: Option<Working>,
    /// A request runs, which Stop asks the server to end.
    running: bool,
    reconnecting: bool,
}

impl AddressMenu {
    fn render(&self, view: WeakEntity<Workspace>, cx: &mut Context<PopoverState>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let popover = cx.entity();
        let status = match &self.status {
            MenuStatus::Fine => h_flex()
                .gap_2()
                .child(div().size(px(8.)).mx(px(4.)).rounded_full().bg(theme.green))
                .child("Connected"),
            MenuStatus::Working(text) => h_flex()
                .gap_2()
                .child(Spinner::new().with_size(px(16.)).color(muted))
                .child(text.clone()),
            MenuStatus::Failing(_) => h_flex()
                .gap_2()
                .text_color(theme.danger)
                .child(Icon::new(IconName::TriangleAlert).size(px(16.)))
                .child("Not answering"),
        };
        let error = match &self.status {
            MenuStatus::Failing(error) => Some(error.clone()),
            _ => None,
        };
        // Edit needs the connection saved; a file opened as it is isn't.
        let saved = AppState::store(cx).connection_list().iter().any(|c| c.id == self.id);
        let item = |id: &'static str, icon: IconName, label: &'static str, enabled: bool| {
            let (view, popover) = (view.clone(), popover.clone());
            move |run: fn(&mut Workspace, &mut Window, &mut Context<Workspace>), cx: &App| {
                h_flex()
                    .id(id)
                    .gap_2()
                    .px_2()
                    .py(px(5.))
                    .rounded(px(5.))
                    .child(Icon::new(icon).small().text_color(muted))
                    .child(label)
                    .when(!enabled, |d| d.opacity(0.5))
                    .when(enabled, |d| {
                        d.cursor_pointer().hover(|d| d.bg(cx.theme().list_hover)).on_click(move |_, window, cx| {
                            popover.update(cx, |popover, cx| popover.dismiss(window, cx));
                            view.update(cx, |this, cx| {
                                run(this, window, cx);
                                cx.notify();
                            })
                            .ok();
                        })
                    })
            }
        };
        v_flex()
            .w(px(300.))
            .gap_2()
            .text_sm()
            .child(
                h_flex()
                    .gap_2()
                    .child(super::connections::driver_badge(self.driver, 28., cx))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().font_semibold().child(self.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(self.subtitle.clone()),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .px_2()
                    .py(px(6.))
                    .rounded(px(6.))
                    .bg(theme.muted)
                    .child(status)
                    .when_some(error, |d, error| {
                        d.child(div().text_xs().text_color(muted).line_clamp(4).child(error))
                    })
                    .when_some(self.agent.as_ref(), |d, agent| {
                        d.child(
                            h_flex()
                                .gap_2()
                                .child(agent_status_icon(agent, theme.muted, 1., cx).flex_shrink_0())
                                .child(div().flex_1().min_w_0().child(agent.describe())),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_px()
                    .when(self.running, |d| {
                        d.child(item("stop", IconName::CircleStop, "Stop Running Request", true)(
                            Workspace::stop_request,
                            cx,
                        ))
                    })
                    .child(item("reconnect", IconName::RotateCw, "Reconnect", !self.reconnecting)(
                        Workspace::reconnect,
                        cx,
                    ))
                    .when(saved, |d| {
                        d.child(item("edit", IconName::Pencil, "Edit Connection…", true)(
                            |_, _, cx| cx.emit(WorkspaceEvent::Edit),
                            cx,
                        ))
                    })
                    .child(div().h(px(1.)).my_1().bg(theme.border))
                    .child(item("close", IconName::Unplug, "Disconnect", true)(
                        |_, _, cx| cx.emit(WorkspaceEvent::Disconnect),
                        cx,
                    )),
            )
            .into_any_element()
    }
}

/// `seconds` as the menu counts them: 12 s, 3 min 5 s.
fn running_text(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        _ => format!("{} min {} s", seconds / 60, seconds % 60),
    }
}

/// The colour TablePlus gives a connection's environment.
pub fn tag_color(tag: Tag, cx: &App) -> Option<Hsla> {
    let theme = cx.theme();
    match tag {
        Tag::None => None,
        Tag::Local => Some(theme.muted_foreground),
        Tag::Development => Some(theme.green),
        Tag::Testing => Some(theme.blue),
        Tag::Staging => Some(theme.yellow),
        Tag::Production => Some(theme.red),
    }
}

pub struct Workspace {
    focus_handle: FocusHandle,
    /// The connection, logging to `console`.
    db: Arc<dyn Database>,
    config: ConnectionConfig,
    console: Console,
    console_panel: Entity<ConsolePanel>,
    show_console: bool,
    /// The right panel, with the details of the active tab's selection.
    show_inspector: bool,
    /// The right panel shows the assistant rather than Details.
    show_assistant: bool,
    assistant: Entity<AssistantPanel>,
    /// Reconnecting to another database.
    switching: bool,
    tables: Vec<TableInfo>,
    /// The tables' names in lowercase, for the sidebar's search.
    table_keys: Vec<String>,
    /// Folds of the sidebar's tree switched from how they start.
    toggled: std::collections::HashSet<String>,
    tables_error: Option<SharedString>,
    /// The table list is being read; the reload button spins meanwhile.
    tables_loading: bool,
    reload_spin: super::Spin,
    /// Functions, procedures and sequences.
    objects: Vec<ObjectInfo>,
    /// Their names in lowercase, for the sidebar's search.
    object_keys: Vec<String>,
    /// Every schema, empty ones too (engines with schemas).
    schemas: Vec<String>,
    /// Tables with their columns, for SQL autocomplete.
    schema: SharedSchema,
    search: Entity<InputState>,
    sidebar_mode: SidebarMode,
    sidebar_visible: bool,
    /// Bare toolbar areas move the window.
    drag: super::chrome::WindowDrag,
    history: Vec<HistoryEntry>,
    /// History lists the queries of every database on the server, not
    /// only the one open.
    history_everywhere: bool,
    favorites: Vec<Favorite>,
    tabs: Vec<TabItem>,
    /// Tabs closed with changes still pending, kept so those stay pending:
    /// counted, previewed, committed or discarded with the rest. Opening
    /// the table again brings its tab back, changes and all.
    closed: Vec<TabItem>,
    active: usize,
    query_counter: usize,
    /// A request to the database is running: the address shows progress.
    busy: bool,
    /// The connection under `db`, replaced when connecting again.
    link: Arc<Swappable>,
    /// Moves on with each connection, so a check of an old one is ignored.
    generation: u64,
    /// What went wrong when the connection last didn't answer.
    failure: Option<SharedString>,
    /// Asking the connection whether it answers (see `check_connection`).
    checking: bool,
    /// Connecting again from the address's menu.
    reconnecting: bool,
    /// The address's menu is open: it counts the seconds a request runs.
    menu_open: bool,
    menu_seconds: u64,
    /// What the toolbar's button groups took last frame.
    toolbar_fit: Rc<ToolbarFit>,
    /// Failed requests seen: the connection is checked after one.
    failed_seen: usize,
    /// The toolbar's Commit is running every pending change.
    committing: bool,
    /// Tables marked, from the sidebar, to empty or drop at the next Commit.
    table_ops: Entity<TableOps>,
    /// The window's open connections, as tabs under the toolbar.
    sessions: Option<Entity<super::sessions::SessionTabs>>,
    /// Writes the open tabs a moment after they last changed.
    _save_tabs: Task<()>,
    /// The table a single click in the sidebar opened, its title in
    /// italics: the next single click shows another table in its place,
    /// unless it was kept (a double click, or a change made in it).
    preview: Option<Entity<TableTab>>,
    _watch_busy: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    /// `link` is shared with agents, so connecting again reaches them too.
    pub fn new(
        config: ConnectionConfig,
        link: Arc<Swappable>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Filter"));
        let mut subscriptions = vec![cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify())];
        let console = Console::default();
        let db: Arc<dyn Database> =
            Arc::new(Logged::new(link.clone(), console.clone()).describe_errors(super::console_error_text));
        // Redis commands and MongoDB calls aren't coloured as SQL.
        let sql = !matches!(config.driver.dialect(), tm_core::Dialect::Redis | tm_core::Dialect::Mongo);
        let console_panel = cx.new(|cx| ConsolePanel::new(console.clone(), sql, window, cx));
        subscriptions.push(cx.subscribe_in(&console_panel, window, |this, _, open: &OpenStatement, window, cx| {
            this.new_query(&open.0, window, cx)
        }));
        let toggled = folds(&config, cx);
        let schema: SharedSchema = Default::default();
        let assistant = cx.new(|cx| {
            let connection = super::assistant::Connection {
                name: config.name.clone(),
                key: super::assistant::chat_key(&config),
                driver: config.driver,
                dialect: db.dialect(),
                database: config.current_database().to_string(),
                schema: schema.clone(),
            };
            AssistantPanel::new(connection, window, cx)
        });
        let mut subscriptions = subscriptions;
        // The toolbar shows whether agents are connected and busy.
        subscriptions.push(cx.observe(&crate::agents::activity(cx), |_, _, cx| cx.notify()));
        subscriptions.push(cx.subscribe_in(&assistant, window, |this, _, event, window, cx| match event {
            AssistantEvent::UseQuery { sql, origin } => this.use_query(sql, origin.clone(), window, cx),
        }));
        // The sidebar marks the tables to empty or drop.
        let table_ops = cx.new(|_| TableOps::new(db.dialect()));
        subscriptions.push(cx.observe(&table_ops, |_, _, cx| cx.notify()));
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            db,
            config,
            console,
            console_panel,
            show_console: false,
            show_inspector: false,
            show_assistant: false,
            assistant,
            switching: false,
            tables: vec![],
            table_keys: vec![],
            toggled,
            tables_error: None,
            tables_loading: false,
            reload_spin: Default::default(),
            objects: vec![],
            object_keys: vec![],
            schemas: vec![],
            schema,
            search,
            sidebar_mode: SidebarMode::Items,
            sidebar_visible: true,
            history: vec![],
            history_everywhere: false,
            favorites: vec![],
            tabs: vec![],
            closed: vec![],
            active: 0,
            query_counter: 0,
            drag: Default::default(),
            busy: false,
            link,
            generation: 0,
            failure: None,
            checking: false,
            reconnecting: false,
            menu_open: false,
            toolbar_fit: Default::default(),
            menu_seconds: 0,
            failed_seen: 0,
            committing: false,
            table_ops,
            sessions: None,
            _save_tabs: Task::ready(()),
            preview: None,
            _watch_busy: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this._watch_busy = this.watch_busy(cx);
        this.load_tables(cx);
        this.load_saved(cx);
        this.restore_tabs(window, cx);
        // The tabs are remembered as they're left, when the connection
        // closes or the app quits.
        this._subscriptions.push(cx.on_release(|this, cx| this.save_tabs(cx)));
        this._subscriptions.push(cx.on_app_quit(|this, cx| {
            this.save_tabs(cx);
            async {}
        }));
        this
    }

    /// Where this database's tabs are remembered.
    fn place(&self) -> String {
        UiState::place(self.config.id, self.config.current_database())
    }

    /// The open tabs, to remember (the migration's isn't).
    fn saved_tabs(&self, cx: &App) -> OpenTabs {
        let mut active = 0;
        let mut tabs = Vec::new();
        for (ix, tab) in self.tabs.iter().enumerate() {
            let saved = match tab {
                TabItem::Table(tab) => {
                    let table = &tab.read(cx).table;
                    SavedTab::Table {
                        schema: table.schema.clone(),
                        name: table.name.clone(),
                        view: table.kind == TableKind::View,
                    }
                }
                TabItem::Query(tab) => {
                    let tab = tab.read(cx);
                    SavedTab::Query {
                        title: tab.title.to_string(),
                        text: tab.editor.read(cx).value().to_string(),
                        path: tab.path.clone(),
                        modified: tab.modified,
                    }
                }
                TabItem::Diagram(_) => SavedTab::Diagram,
                TabItem::Migrate(_) | TabItem::Metrics(_) | TabItem::Processes(_) | TabItem::Users(_) => continue,
            };
            if ix <= self.active {
                active = tabs.len();
            }
            tabs.push(saved);
        }
        OpenTabs { tabs, active }
    }

    fn save_tabs(&self, cx: &App) {
        let store = AppState::store(cx);
        let mut state = store.ui_state();
        let tabs = self.saved_tabs(cx);
        let place = self.place();
        if tabs.tabs.is_empty() {
            state.open_tabs.remove(&place);
        } else {
            state.open_tabs.insert(place, tabs);
        }
        store.save_ui_state(&state).ok();
    }

    /// Remember the tabs shortly: typing in a query doesn't write each key.
    fn tabs_changed(&mut self, cx: &mut Context<Self>) {
        self._save_tabs = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(600)).await;
            this.update(cx, |this, cx| this.save_tabs(cx)).ok();
        });
    }

    /// Open the tabs this database had when last left, the one in front
    /// read now, the others when first shown. Scripted debug runs start
    /// without them unless `TM_RESTORE` is set.
    fn restore_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if super::dev::script().is_some() && std::env::var_os("TM_RESTORE").is_none() {
            return;
        }
        let Some(saved) = AppState::store(cx).ui_state().open_tabs.remove(&self.place()) else {
            return;
        };
        for (ix, tab) in saved.tabs.into_iter().enumerate() {
            match tab {
                SavedTab::Table { schema, name, view } => {
                    let kind = if view { TableKind::View } else { TableKind::Table };
                    self.add_table_tab(TableInfo { schema, name, kind }, ix == saved.active, window, cx);
                }
                SavedTab::Query { title, text, path, modified } => {
                    // An unchanged file is read again: it may have changed.
                    let path = path.filter(|path| path.exists());
                    let text = match &path {
                        Some(path) if !modified => std::fs::read_to_string(path).unwrap_or(text),
                        _ => text,
                    };
                    if let Some(n) = title.strip_prefix("Query ").and_then(|n| n.parse::<usize>().ok()) {
                        self.query_counter = self.query_counter.max(n);
                    }
                    let tab = self.open_query(title, &text, window, cx);
                    if let Some(path) = path {
                        tab.update(cx, |tab, cx| {
                            tab.set_file(path, cx);
                            tab.modified = modified;
                        });
                    }
                }
                SavedTab::Diagram => self.open_diagram(None, window, cx),
            }
        }
        let active = saved.active.min(self.tabs.len().saturating_sub(1));
        self.activate(active, window, cx);
    }

    /// Keep `busy` in step with the console, which every request goes
    /// through (tabs, dialogs, the sidebar) on background threads. Every
    /// request shows for at least [`MIN_BUSY`], so even a fast one is seen
    /// to happen: while one runs or shows, look a few times a second; else
    /// sleep until the console changes.
    fn watch_busy(&self, cx: &mut Context<Self>) -> Task<()> {
        let mut seen = self.console.started();
        let mut until = std::time::Instant::now();
        let changed = super::console::changes(&self.console);
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(quiet) = this.update(cx, |this, _| !this.busy && !this.console.is_busy()) else {
                    return;
                };
                if !quiet {
                    cx.background_executor().timer(std::time::Duration::from_millis(60)).await;
                } else if changed.recv().await.is_err() {
                    return;
                }
                let alive = this.update(cx, |this, cx| {
                    let now = std::time::Instant::now();
                    let started = this.console.started();
                    if started != seen || this.console.is_busy() {
                        seen = started;
                        until = now + MIN_BUSY;
                    }
                    let busy = now < until;
                    if busy != this.busy {
                        this.busy = busy;
                        cx.notify();
                    }
                    // A failed request may mean the connection is gone.
                    let failed = this.console.failed();
                    if failed != this.failed_seen {
                        this.failed_seen = failed;
                        this.check_connection(cx);
                    }
                    let seconds = this.console.busy_for().map_or(0, |running| running.as_secs());
                    if this.menu_open && seconds != this.menu_seconds {
                        this.menu_seconds = seconds;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        })
    }

    fn load_tables(&mut self, cx: &mut Context<Self>) {
        self.load_objects(cx);
        self.tables_loading = true;
        let db = self.db.clone();
        let task = cx.background_spawn(async move {
            let tables = db.tables()?;
            // Without them the sidebar still shows every schema that holds
            // something.
            let schemas = db.schemas().unwrap_or_default();
            anyhow::Ok((tables, schemas))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((tables, schemas)) => {
                        this.tables_loading = false;
                        this.table_keys = tables.iter().map(|t| t.display_name().to_lowercase()).collect();
                        this.tables = tables;
                        this.schemas = schemas;
                        this.tables_error = None;
                        this.load_schema(cx);
                    }
                    Err(err) => {
                        this.tables_loading = false;
                        this.tables_error = Some(format!("{}", super::error_text(&err)).into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_objects(&mut self, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let task = cx.background_spawn(async move { db.objects().unwrap_or_default() });
        cx.spawn(async move |this, cx| {
            let objects = task.await;
            this.update(cx, |this, cx| {
                this.object_keys = objects.iter().map(|o| o.display_name().to_lowercase()).collect();
                this.objects = objects;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Open a routine's, sequence's or type's definition in a query tab.
    fn open_object(&mut self, object: ObjectInfo, window: &mut Window, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let task = cx.background_spawn({
            let object = object.clone();
            async move { db.object_definition(&object) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let definition = task.await;
            this.update_in(cx, |this, window, cx| match definition {
                Ok(definition) => {
                    let mut sql = definition.unwrap_or_else(|| {
                        format!("-- The server doesn't show the definition of {}", object.display_name())
                    });
                    if object.kind == ObjectKind::Type {
                        sql.push_str(&tm_schema::enum_type_edits(object.schema.as_deref(), &object.name));
                    }
                    this.open_query(object.display_name(), &sql, window, cx);
                }
                Err(err) => window.push_toast(Toast::error(format!("{}", super::error_text(&err))), cx),
            })
            .ok();
        })
        .detach();
    }

    /// A function, procedure, sequence or type to write in a query tab, in
    /// `schema` (the connection's own when `None`).
    fn new_object(&mut self, kind: ObjectKind, schema: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        match tm_schema::new_object(self.db.dialect(), kind, schema.as_deref()) {
            Some(sql) => {
                self.open_query(format!("New {}", kind.label()), &sql, window, cx);
            }
            None => {
                let message = format!("This engine has no {}s to create", kind.label().to_lowercase());
                window.push_toast(Toast::info(message), cx)
            }
        }
    }

    /// The File menu's New Function…, New Procedure… and New Sequence…: in
    /// the active table's schema, as New Table… does.
    fn new_object_here(&mut self, kind: ObjectKind, window: &mut Window, cx: &mut Context<Self>) {
        let schema = match self.tabs.get(self.active) {
            Some(TabItem::Table(tab)) => tab.read(cx).table.schema.clone(),
            _ => None,
        };
        self.new_object(kind, schema, window, cx);
    }

    /// Drop `object`, after showing the statement.
    fn drop_object(&mut self, object: ObjectInfo, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.db.dialect();
        let statement = match tm_schema::drop_object(dialect, &object) {
            Ok(statement) => statement,
            Err(err) => return window.push_toast(Toast::error(err.to_string()), cx),
        };
        let (weak, db, name) = (cx.entity().downgrade(), self.db.clone(), object.display_name());
        let statements = vec![statement];
        let to_run = statements.clone();
        let title = format!("Drop the {} {name}?", object.kind.label().to_lowercase());
        sql_dialog::confirm(window, cx, title, None, &statements, dialect, "Drop", true, move |window, cx| {
            let (db, statements, weak, name) = (db.clone(), to_run.clone(), weak.clone(), name.clone());
            let task = cx.background_spawn(async move { sql_dialog::run_batch(db.as_ref(), &statements) });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    weak.update_in(cx, |this, window, cx| {
                        match result {
                            Ok(_) => window.push_toast(Toast::success(format!("Dropped {name}")), cx),
                            Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
                        }
                        this.load_objects(cx);
                    })
                    .ok();
                })
                .detach();
        });
    }

    /// ⌘K: list the server's databases and reconnect to the one picked.
    fn database_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let dialect = db.dialect();
        let task = cx.background_spawn(async move { db.databases() });
        cx.spawn_in(window, async move |this, cx| {
            let databases = task.await;
            this.update_in(cx, |this, window, cx| match databases {
                Ok(databases) if !databases.is_empty() || tm_schema::creates_schemas(dialect) => {
                    let current = this.config.current_database().to_string();
                    let items = databases
                        .iter()
                        .map(|name| PickItem {
                            label: name.clone(),
                            detail: None,
                            hint: (name == &current).then(|| "Current".to_string()),
                            icon: IconName::Database,
                        })
                        .collect();
                    let weak = cx.entity().downgrade();
                    let options = this.database_options(databases.clone(), cx);
                    let placeholder = if databases.is_empty() { "New schema…" } else { "Switch to database…" };
                    picker::open_with(
                        placeholder,
                        items,
                        Rc::new(move |ix, window, cx| {
                            let name = databases[ix].clone();
                            weak.update(cx, |this, cx| this.switch_database(name, window, cx)).ok();
                        }),
                        options,
                        window,
                        cx,
                    );
                }
                Ok(_) => window.push_toast(
                    Toast::info(format!("{} has one database per connection", this.config.driver.label())),
                    cx,
                ),
                Err(err) => window.push_toast(Toast::error(format!("{}", super::error_text(&err))), cx),
            })
            .ok();
        })
        .detach();
    }

    /// ⌘K's extras: a name typed makes a database or a schema, and a
    /// database other than this one can be dropped.
    fn database_options(&self, databases: Vec<String>, cx: &mut Context<Self>) -> picker::Options {
        // A read-only connection creates and drops nothing.
        if !self.db.can_edit() {
            return picker::Options::default();
        }
        let dialect = self.db.dialect();
        let weak = cx.entity().downgrade();
        let mut creates = Vec::new();
        if tm_schema::creates_databases(dialect) {
            let weak = weak.clone();
            creates.push(picker::Create {
                label: "New database",
                icon: IconName::Database,
                on_create: Rc::new(move |name, window, cx| {
                    weak.update(cx, |this, cx| this.create_database(name, false, window, cx)).ok();
                }),
            });
        }
        if tm_schema::creates_schemas(dialect) {
            let weak = weak.clone();
            creates.push(picker::Create {
                label: "New schema",
                icon: IconName::Folder,
                on_create: Rc::new(move |name, window, cx| {
                    weak.update(cx, |this, cx| this.create_database(name, true, window, cx)).ok();
                }),
            });
        }
        let on_drop: picker::OnPick = Rc::new(move |ix, window, cx| {
            let name = databases[ix].clone();
            weak.update(cx, |this, cx| this.drop_database(name, false, window, cx)).ok();
        });
        picker::Options {
            creates,
            on_drop: tm_schema::creates_databases(dialect).then_some(("Drop database…", on_drop)),
        }
    }

    /// Create the database (or schema) `name`, after showing the statement;
    /// a new database opens, a new schema shows in the sidebar.
    fn create_database(&mut self, name: String, schema: bool, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.db.dialect();
        let statement = match schema {
            true => tm_schema::create_schema(dialect, &name),
            false => tm_schema::create_database(dialect, &name),
        };
        let statement = match statement {
            Ok(statement) => statement,
            Err(err) => return window.push_toast(Toast::error(err.to_string()), cx),
        };
        let kind = if schema { "schema" } else { "database" };
        let title = format!("Create the {kind} {name}?");
        let done = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            window.push_toast(Toast::success(format!("Created {name}")), cx);
            if !schema {
                this.switch_database(name.clone(), window, cx);
            }
        };
        self.run_table_change(title, "Create", vec![statement], done, window, cx);
    }

    /// Drop the database (or schema) `name`, after showing the statement.
    /// Not the database this window is in: its connection holds it.
    fn drop_database(&mut self, name: String, schema: bool, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.db.dialect();
        if !schema && name == self.config.current_database() {
            window.push_toast(Toast::info("Switch to another database before dropping this one"), cx);
            return;
        }
        let statement = match schema {
            true => tm_schema::drop_schema(dialect, &name),
            false => tm_schema::drop_database(dialect, &name),
        };
        let statement = match statement {
            Ok(statement) => statement,
            Err(err) => return window.push_toast(Toast::error(err.to_string()), cx),
        };
        let (weak, db) = (cx.entity().downgrade(), self.db.clone());
        let note = if schema {
            "It has to be empty: drop its tables first."
        } else {
            "Every table in it, and every row, will be gone."
        };
        let statements = vec![statement];
        let to_run = statements.clone();
        let title = format!("Drop {name}?");
        sql_dialog::confirm(window, cx, title, Some(note.into()), &statements, dialect, "Drop", true, move |window, cx| {
            let (db, statements, weak, name) = (db.clone(), to_run.clone(), weak.clone(), name.clone());
            let task = cx.background_spawn(async move { sql_dialog::run_batch(db.as_ref(), &statements) });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    weak.update_in(cx, |this, window, cx| {
                        match result {
                            Ok(_) => window.push_toast(Toast::success(format!("Dropped {name}")), cx),
                            Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
                        }
                        this.load_tables(cx);
                    })
                    .ok();
                })
                .detach();
        });
    }

    /// Show database `name`, after asking when changes are pending: its
    /// tabs take the place of these.
    fn switch_database(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if name == self.config.current_database() || self.switching {
            return;
        }
        let pending = self.pending_changes(cx);
        if pending == 0 {
            return self.connect_database(name, window, cx);
        }
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, to) = (weak.clone(), name.clone());
            alert
                .confirm()
                .title(format!("Switch to {name}?"))
                .description(format!("{pending} pending change{} will be lost.", plural(pending)))
                .ok_text("Switch")
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let to = to.clone();
                    weak.update(cx, |this, cx| this.connect_database(to, window, cx)).ok();
                    true
                })
        });
    }

    fn connect_database(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.switching {
            return;
        }
        let config = self.config.with_database(&name);
        self.switching = true;
        cx.notify();
        let task = cx.background_spawn({
            let config = config.clone();
            async move { tm_connect::connect(&config) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.switching = false;
                match result {
                    Ok(db) => this.use_connection(config, db, window, cx),
                    Err(err) => window.push_toast(Toast::error(format!("{}", super::error_text(&err))), cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Go on with `db`, a new connection made with `config`. Open tabs
    /// stay on the same database; another one brings back its own.
    pub fn use_connection(
        &mut self,
        config: ConnectionConfig,
        db: Arc<dyn Database>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let same = config.current_database() == self.config.current_database();
        if !same {
            // Each database keeps its own tabs.
            self.save_tabs(cx);
        }
        self.link.replace(db);
        self.generation += 1;
        self.failure = None;
        self.checking = false;
        if same {
            self.config = config;
            self.load_tables(cx);
        } else {
            self.toggled = folds(&config, cx);
            self.config = config;
            self.tabs.clear();
            self.closed.clear();
            // Tables marked in the other database stay unmarked.
            self.table_ops.update(cx, |ops, cx| ops.clear(cx));
            self.active = 0;
            self.tables.clear();
            self.table_keys.clear();
            self.objects.clear();
            self.object_keys.clear();
            self.load_tables(cx);
            self.focus_handle.focus(window, cx);
            self.restore_tabs(window, cx);
            let database = self.config.current_database().to_string();
            window.set_window_title(&format!("{} — {} — TableMinus", database, self.config.name));
        }
        cx.emit(WorkspaceEvent::Reconnected);
        cx.notify();
    }

    /// Connect again with the same settings, keeping the tabs.
    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reconnecting {
            return;
        }
        // A disposable database whose time ran out: removed, not down.
        let id = self.config.id;
        if tm_disposable::container_of(&self.config).is_some()
            && !AppState::store(cx).connection_list().iter().any(|c| c.id == id)
        {
            let this = cx.entity().downgrade();
            let text = format!("{} is gone: its disposable database expired and was removed", self.config.name);
            window.push_toast(
                Toast::warning(text).action("Close", move |_, cx| {
                    this.update(cx, |_, cx| cx.emit(WorkspaceEvent::Disconnect)).ok();
                }),
                cx,
            );
            return;
        }
        self.reconnecting = true;
        cx.notify();
        let task = cx.background_spawn({
            let config = self.config.clone();
            async move { tm_connect::connect(&config) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.reconnecting = false;
                match result {
                    Ok(db) => {
                        let config = this.config.clone();
                        this.use_connection(config, db, window, cx);
                        window.push_toast(Toast::success(format!("Connected to {} again", this.config.name)), cx);
                    }
                    Err(err) => {
                        let text = super::error_text(&err);
                        window.push_toast(Toast::error(format!("Couldn't connect again: {text}")), cx);
                        this.failure = Some(text.into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Ask the connection whether it still answers, without a line in the
    /// console, for the address to show.
    fn check_connection(&mut self, cx: &mut Context<Self>) {
        if self.checking || self.reconnecting {
            return;
        }
        self.checking = true;
        cx.notify();
        let (link, generation) = (self.link.clone(), self.generation);
        let check = cx.background_spawn(async move { tm_connect::check(&*link.current()) });
        cx.spawn(async move |this, cx| {
            let answer = check.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.checking = false;
                this.failure = answer.err().map(|err| super::error_text(&err).into());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Ask the server to stop the request running now.
    fn stop_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let stop = cx.background_spawn(async move { db.cancel() });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(err) = stop.await {
                let note = Toast::error(format!("Couldn't stop it: {}", super::error_text(&err)));
                cx.update(|window, cx| window.push_toast(note, cx)).ok();
            }
        })
        .detach();
    }

    fn menu_toggled(&mut self, open: bool, cx: &mut Context<Self>) {
        self.menu_open = open;
        // Fresh news of the connection, unless a request holds it.
        if open && !self.console.is_busy() {
            self.check_connection(cx);
        }
        cx.notify();
    }

    /// Where this window is connected, as TablePlus shows it: engine, name,
    /// then the database (a file's name is enough). A click opens what can
    /// be done about the connection: stop, connect again, edit, close.
    /// The address, at least `min_width` wide: its name and database give
    /// way when the toolbar is short of room.
    fn render_address(&self, min_width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let driver = self.config.driver;
        let tag = self.config.tag;
        let tag_color = tag_color(tag, cx);
        let working = crate::agents::activity(cx).read(cx).working_on(&self.config);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let place = if driver.is_file_based() {
            String::new()
        } else {
            match self.config.current_database() {
                "" => self.config.host.clone(),
                db => db.to_string(),
            }
        };
        // Working, or not answering: at the pill's end, in a slot kept at
        // both ends so the address stays centred and nothing covers it.
        let status = if self.busy || self.reconnecting {
            Some(Spinner::new().with_size(px(16.)).color(muted).into_any_element())
        } else if self.failure.is_some() {
            Some(Icon::new(IconName::TriangleAlert).size(px(16.)).text_color(theme.danger).into_any_element())
        } else {
            None
        };
        let tooltip = match (&self.failure, &working) {
            (Some(_), _) => "The connection isn't answering. Click for what to do".to_string(),
            (None, Some(working)) => working.describe(),
            (None, None) => self.config.subtitle(),
        };
        let pill = h_flex()
            .id("address")
            .relative()
            .min_w(px(min_width))
            .max_w(px(640.))
            .h(px(32.))
            .px(px(ADDRESS_SLOT))
            .gap_2()
            .justify_center()
            .rounded(px(7.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            // The environment tints the address, as TablePlus does.
            .when_some(tag_color, |d, color| d.border_color(color.opacity(0.55)).bg(color.opacity(0.08)))
            .cursor_pointer()
            .text_sm()
            .child(div().flex_shrink_0().child(super::connections::driver_badge(driver, 20., cx)))
            // Short of room, the database gives way first, then the name.
            .child(
                div()
                    .min_w(px(24.))
                    .font_medium()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(self.config.name.clone()),
            )
            .when(!place.is_empty() && place != self.config.name, |d| {
                d.child(div().flex_shrink_0().text_color(muted).child("·")).child(
                    div()
                        .min_w(px(24.))
                        .flex_shrink(4.)
                        .text_color(muted)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(place),
                )
            })
            .when_some(tag_color, |d, color| {
                d.child(div().flex_shrink_0().child(super::connections::tag_chip(tag.label(), color)))
            })
            .when_some(status, |d, status| {
                d.child(div().absolute().right(px(9.)).top_0().bottom_0().flex().items_center().child(status))
            })
            // An agent at work here, in the other slot: agents share the
            // window's connection, so a statement of yours may wait for
            // one of theirs. The hourglass matches Agent Activity's
            // “Waiting for you” status.
            .when_some(working.as_ref(), |d, working| {
                let animate = !working.asking && !cx.reduce_motion();
                let background = tag_color.map_or(theme.background, |tint| theme.title_bar.blend(tint.opacity(0.08)));
                let icon = agent_status_icon(working, background, if animate { AGENT_PULSE_MIN } else { 1. }, cx);
                let icon = if animate {
                    let pulse = Animation::new(std::time::Duration::from_millis(1600))
                        .repeat()
                        .with_easing(pulsating_between(AGENT_PULSE_MIN, 1.));
                    icon.with_animation("address-agent", pulse, |icon, t| icon.opacity(t)).into_any_element()
                } else {
                    icon.into_any_element()
                };
                d.child(div().absolute().left(px(9.)).top_0().bottom_0().flex().items_center().child(icon))
            })
            // Not over the open menu.
            .when(!self.menu_open, |d| d.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx)))
            // While a request runs, a bar slides along the bottom edge, as
            // in Safari's address field.
            .when(self.busy, |d| {
                d.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left(px(6.))
                        .right(px(6.))
                        .h(px(2.))
                        .overflow_hidden()
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .h_full()
                                .w(relative(0.3))
                                .rounded_full()
                                .bg(theme.primary)
                                .with_animation(
                                    "address-progress",
                                    Animation::new(std::time::Duration::from_millis(1100))
                                        .repeat()
                                        .with_easing(ease_in_out),
                                    |bar, t| bar.left(relative(-0.3 + 1.3 * t)),
                                ),
                        ),
                )
            });
        let menu = AddressMenu {
            name: self.config.name.clone().into(),
            subtitle: self.config.subtitle().into(),
            driver,
            id: self.config.id,
            status: if self.reconnecting {
                MenuStatus::Working("Connecting again…".into())
            } else if self.console.is_busy() {
                MenuStatus::Working(match self.console.busy_for().map(|running| running.as_secs()) {
                    Some(seconds) if seconds > 0 => format!("Working for {}", running_text(seconds)).into(),
                    _ => "Working…".into(),
                })
            } else if let Some(failure) = &self.failure {
                MenuStatus::Failing(failure.clone())
            } else if self.checking {
                MenuStatus::Working("Checking the connection…".into())
            } else {
                MenuStatus::Fine
            },
            agent: working,
            running: self.console.is_busy(),
            reconnecting: self.reconnecting,
        };
        let view = cx.entity().downgrade();
        let on_open = view.clone();
        Popover::new("address-menu")
            .anchor(Anchor::TopCenter)
            .trigger(AddressTrigger { pill, open: false })
            // The toolbar lays out the popover's box: it may narrow to the
            // address's least width, not only to all of its text.
            .trigger_style(StyleRefinement::default().min_w(px(min_width)))
            .on_open_change(move |open, _, cx| {
                on_open.update(cx, |this, cx| this.menu_toggled(*open, cx)).ok();
            })
            .content(move |_, _, cx| menu.render(view.clone(), cx))
    }

    fn new_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.db.dialect().is_sql() && self.db.dialect() != tm_core::Dialect::Mongo {
            window.push_toast(Toast::info("This engine has no tables to create"), cx);
            return;
        }
        // The schema of the selected table, if it isn't the default one.
        let schema = match self.tabs.get(self.active) {
            Some(TabItem::Table(tab)) => tab.read(cx).table.schema.clone(),
            _ => None,
        };
        let weak = cx.entity().downgrade();
        new_table::open(
            self.db.clone(),
            schema,
            Rc::new(move |table, window, cx| {
                weak.update(cx, |this, cx| {
                    this.load_tables(cx);
                    this.open_table(table, window, cx);
                })
                .ok();
            }),
            window,
            cx,
        );
    }

    /// Mark `table` to empty or drop at the toolbar's next Commit, as
    /// TablePlus does; marked so already, the mark comes off.
    fn destroy(&mut self, table: TableInfo, drop: bool, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.db.dialect();
        let statement = if drop {
            tm_schema::drop_table(dialect, &table)
        } else {
            tm_schema::truncate_table(dialect, &table)
        };
        match statement {
            Ok(statement) => self.table_ops.update(cx, |ops, cx| ops.toggle(TableOp { table, drop, statement }, cx)),
            Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
        }
    }

    /// Rename `table`, after showing the statement; a tab on it follows.
    fn rename_table(&mut self, table: TableInfo, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_on(|t| *t == table, cx) > 0 {
            let message = format!("Commit or discard the changes pending in {} before renaming it", table.display_name());
            return window.push_toast(Toast::info(message), cx);
        }
        let (weak, dialect) = (cx.entity().downgrade(), self.db.dialect());
        let initial = table.name.clone();
        let on_name = move |name: String, _, window: &mut Window, cx: &mut App| {
            match tm_schema::rename_table(dialect, &table, &name) {
                Ok(statement) => {
                    let (old, renamed) = (table.clone(), TableInfo { name, ..table.clone() });
                    let title = format!("Rename {}?", old.display_name());
                    let done = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                        let open = this.tabs.iter().position(|t| matches!(t, TabItem::Table(tab) if tab.read(cx).table == old));
                        if let Some(ix) = open {
                            this.close_tab(ix, window, cx);
                            this.open_table(renamed.clone(), window, cx);
                        }
                    };
                    weak.update(cx, |this, cx| this.run_table_change(title, "Rename", vec![statement], done, window, cx))
                        .ok();
                }
                Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
            }
        };
        name_dialog::open("Rename table", initial, "Rename…", None, on_name, window, cx);
    }

    /// Move `table` (or a view) to `schema`, after showing the statement;
    /// a tab on it follows.
    fn move_to_schema(&mut self, table: TableInfo, schema: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_on(|t| *t == table, cx) > 0 {
            let message = format!("Commit or discard the changes pending in {} before moving it", table.display_name());
            return window.push_toast(Toast::info(message), cx);
        }
        match tm_schema::move_to_schema(self.db.dialect(), &table, &schema) {
            Ok(statement) => {
                let title = format!("Move {} to {schema}?", table.display_name());
                let moved = TableInfo { schema: Some(schema), ..table.clone() };
                let done = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                    this.retarget_tabs(|t| (*t == table).then(|| moved.clone()), window, cx);
                };
                self.run_table_change(title, "Move", vec![statement], done, window, cx);
            }
            Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
        }
    }

    /// Rename the schema `schema`, after showing the statement; tabs on
    /// its tables follow, and so does how it's folded in the sidebar.
    fn rename_schema(&mut self, schema: String, window: &mut Window, cx: &mut Context<Self>) {
        let unnamed = super::default_schema(self.db.dialect());
        if self.pending_on(|t| t.schema.as_deref().unwrap_or(unnamed) == schema, cx) > 0 {
            let message = format!("Commit or discard the changes pending in {schema} before renaming it");
            return window.push_toast(Toast::info(message), cx);
        }
        let (weak, dialect) = (cx.entity().downgrade(), self.db.dialect());
        let initial = schema.clone();
        let on_name = move |name: String, _, window: &mut Window, cx: &mut App| {
            match tm_schema::rename_schema(dialect, &schema, &name) {
                Ok(statement) => {
                    let (old, new) = (schema.clone(), name);
                    let title = format!("Rename the schema {old}?");
                    let done = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                        let inside = |t: &TableInfo| t.schema.as_deref().unwrap_or(unnamed) == old;
                        let moved = |t: &TableInfo| inside(t).then(|| TableInfo { schema: Some(new.clone()), ..t.clone() });
                        this.retarget_tabs(moved, window, cx);
                        this.rename_folds(&old, &new, cx);
                    };
                    weak.update(cx, |this, cx| this.run_table_change(title, "Rename", vec![statement], done, window, cx))
                        .ok();
                }
                Err(err) => window.push_toast(Toast::error(err.to_string()), cx),
            }
        };
        name_dialog::open("Rename Schema", initial, "Rename…", None, on_name, window, cx);
    }

    /// How many changes wait on tables `touched` picks: rows and structure
    /// in their tabs (closed ones too), a query result's edits to them, and
    /// marks to empty or drop them. Renamed or moved, a table would leave
    /// them pointing at nothing.
    fn pending_on(&self, touched: impl Fn(&TableInfo) -> bool, cx: &App) -> usize {
        let in_tabs: usize = self
            .tabs
            .iter()
            .chain(&self.closed)
            .filter(|tab| match tab {
                TabItem::Table(t) => touched(&t.read(cx).table),
                TabItem::Query(q) => q.read(cx).edited_info().is_some_and(|t| touched(t)),
                _ => false,
            })
            .map(|tab| tab.changes(cx))
            .sum();
        in_tabs + self.table_ops.read(cx).ops.iter().filter(|op| touched(&op.table)).count()
    }

    /// Tabs on tables now named otherwise (moved to another schema, or
    /// their schema renamed) follow them, each where it was.
    fn retarget_tabs(
        &mut self,
        moved: impl Fn(&TableInfo) -> Option<TableInfo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<(usize, TableInfo)> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(ix, tab)| match tab {
                TabItem::Table(t) => moved(&t.read(cx).table).map(|to| (ix, to)),
                _ => None,
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        for (ix, table) in targets {
            let preview = matches!(&self.tabs[ix], TabItem::Table(t) if self.preview.as_ref() == Some(t));
            let at = self.add_table_tab(table, ix == self.active, window, cx);
            let tab = self.tabs.remove(at);
            if let (true, TabItem::Table(t)) = (preview, &tab) {
                self.preview = Some(t.clone());
            }
            self.tabs[ix] = tab;
        }
        self.activate(self.active, window, cx);
    }

    /// Copy `table` under a new name, its rows too if asked, then open it.
    fn duplicate_table(&mut self, table: TableInfo, window: &mut Window, cx: &mut Context<Self>) {
        let (weak, db) = (cx.entity().downgrade(), self.db.clone());
        let initial = format!("{}_copy", table.name);
        let on_name = move |name: String, rows: bool, window: &mut Window, cx: &mut App| {
            let (db, table, weak) = (db.clone(), table.clone(), weak.clone());
            let dialect = db.dialect();
            let task = cx.background_spawn({
                let (table, name) = (table.clone(), name.clone());
                async move {
                    // SQLite copies its CREATE TABLE.
                    let ddl = if dialect == tm_core::Dialect::Sqlite { db.ddl(&table)? } else { None };
                    anyhow::Ok(tm_schema::duplicate_table(dialect, &table, &name, rows, ddl.as_deref())?)
                }
            });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    weak.update_in(cx, |this, window, cx| match result {
                        Ok(statements) => {
                            let copy = TableInfo { schema: table.schema.clone(), name, kind: TableKind::Table };
                            let title = format!("Duplicate {}?", table.display_name());
                            let done = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                                this.open_table(copy.clone(), window, cx)
                            };
                            this.run_table_change(title, "Duplicate", statements, done, window, cx)
                        }
                        Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
                    })
                    .ok();
                })
                .detach();
        };
        name_dialog::open("Duplicate table", initial, "Duplicate…", Some(true), on_name, window, cx);
    }

    /// Show `statements`, run them once confirmed, then reload the sidebar
    /// and call `done`.
    fn run_table_change(
        &mut self,
        title: String,
        ok: &'static str,
        statements: Vec<String>,
        done: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (weak, db, dialect) = (cx.entity().downgrade(), self.db.clone(), self.db.dialect());
        let done = Rc::new(done);
        let to_run = statements.clone();
        sql_dialog::confirm(window, cx, title, None, &statements, dialect, ok, false, move |window, cx| {
            let (db, statements, weak, done) = (db.clone(), to_run.clone(), weak.clone(), done.clone());
            let task = cx.background_spawn(async move { sql_dialog::run_batch(db.as_ref(), &statements) });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    weak.update_in(cx, |this, window, cx| {
                        match result {
                            Ok(_) => done(this, window, cx),
                            Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
                        }
                        this.load_tables(cx);
                    })
                    .ok();
                })
                .detach();
        });
    }

    /// Several tables to files: `table` checked at first, else the active
    /// tab's, else every table.
    fn export_tables(&mut self, table: Option<TableInfo>, window: &mut Window, cx: &mut Context<Self>) {
        if self.tables.is_empty() {
            window.push_toast(Toast::info("There are no tables to export"), cx);
            return;
        }
        let table = table.or_else(|| match self.tabs.get(self.active) {
            Some(TabItem::Table(tab)) => Some(tab.read(cx).table.clone()),
            _ => None,
        });
        let checked = match table.and_then(|table| self.tables.iter().position(|t| *t == table)) {
            Some(ix) => [ix].into(),
            None => (0..self.tables.len()).collect(),
        };
        export::open_tables_dialog(self.db.clone(), self.tables.clone(), checked, window, cx);
    }

    fn backup(&mut self, tables: Option<Vec<TableInfo>>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.config.driver.backs_up_in_sql() {
            let name = self.config.driver.label();
            window.push_toast(Toast::info(format!("{name} isn't backed up as SQL: use its own snapshots")), cx);
            return;
        }
        let tables = tables.unwrap_or_else(|| self.tables.clone());
        backup::open_backup(self.config.clone(), self.db.clone(), tables, window, cx);
    }

    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_from(None, window, cx);
    }

    /// Restore from `path`, or from a file the user picks.
    fn restore_from(&mut self, path: Option<std::path::PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.config.driver.backs_up_in_sql() {
            let name = self.config.driver.label();
            window.push_toast(Toast::info(format!("{name} isn't restored from SQL: use its own snapshots")), cx);
            return;
        }
        // A restore writes: safe mode's password comes before it.
        let guard = Guard::new(&self.config);
        match guard.ask(true, cx) {
            Ask::Refuse => return guard::refuse(window, cx),
            Ask::Password => {
                let weak = cx.entity().downgrade();
                guard.unlock(None, "Continue", window, cx, move |window, cx| {
                    let path = path.clone();
                    weak.update(cx, |this, cx| this.restore_unlocked(path, true, window, cx)).ok();
                });
            }
            ask => self.restore_unlocked(path, ask == Ask::Confirm, window, cx),
        }
    }

    fn restore_unlocked(
        &mut self,
        path: Option<std::path::PathBuf>,
        guarded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let on_done: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(move |_, cx| {
            weak.update(cx, |this, cx| this.load_tables(cx)).ok();
        });
        match path {
            Some(path) => backup::restore_file(self.db.clone(), guarded, on_done, path, window, cx),
            None => backup::open_restore(self.db.clone(), guarded, on_done, window, cx),
        }
    }

    /// The right-click menu of a table in the sidebar.
    fn table_menu(
        weak: WeakEntity<Self>,
        table: TableInfo,
        editable: bool,
        writable: bool,
        diagram: bool,
        views: bool,
        marked: Option<bool>,
        moves: Vec<String>,
        menu: gpui_kit::component::menu::PopupMenu,
        window: &mut Window,
        cx: &mut Context<gpui_kit::component::menu::PopupMenu>,
    ) -> gpui_kit::component::menu::PopupMenu {
        let item = |label: &'static str, action: fn(&mut Self, TableInfo, &mut Window, &mut Context<Self>)| {
            let (weak, table) = (weak.clone(), table.clone());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let table = table.clone();
                weak.update(cx, |this, cx| action(this, table, window, cx)).ok();
            })
        };
        let mut menu = menu
            .item(item("Open", |this, table, window, cx| this.open_table(table, window, cx)))
            .item(item("Open in New Tab", |this, table, window, cx| this.open_table_in_new_tab(table, window, cx)))
            .item(item("Open Structure", |this, table, window, cx| {
                this.open_table(table, window, cx);
                if let Some(TabItem::Table(tab)) = this.tabs.get(this.active) {
                    tab.update(cx, |tab, cx| tab.show_structure(cx));
                }
            }))
            .when(diagram, |menu| {
                menu.item(item("Show in Diagram", |this, table, window, cx| {
                    this.open_diagram(Some(table), window, cx)
                }))
            })
            .item(item("Copy Name", |_, table, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(table.name.clone()))
            }))
            .item(item("Ask AI About Table", |this, table, window, cx| this.ask_about_table(table, None, window, cx)))
            .separator()
            .item(item("Export…", |this, table, window, cx| {
                this.open_table(table, window, cx);
                if let Some(TabItem::Table(tab)) = this.tabs.get(this.active) {
                    tab.update(cx, |tab, cx| tab.export(window, cx));
                }
            }))
            .item(item("Export Tables…", |this, table, window, cx| this.export_tables(Some(table), window, cx)))
            .item(item("Back Up…", |this, table, window, cx| this.backup(Some(vec![table]), window, cx)));
        if editable {
            menu = menu
                .item(item("Import CSV or JSON…", |this, table, window, cx| {
                    this.open_table(table, window, cx);
                    if let Some(TabItem::Table(tab)) = this.tabs.get(this.active) {
                        tab.update(cx, |tab, cx| tab.import(window, cx));
                    }
                }))
                .separator()
                .item(item("New Table…", |this, _, window, cx| this.new_table(window, cx)))
                .when(views, |menu| menu.item(item("New View…", |this, table, window, cx| this.new_view(table, window, cx))))
                .when(table.kind == TableKind::Table, |menu| {
                    menu.item(item("Rename…", |this, table, window, cx| this.rename_table(table, window, cx)))
                        .item(item("Duplicate…", |this, table, window, cx| this.duplicate_table(table, window, cx)))
                })
                .item(item(if marked == Some(false) { "Don't Truncate" } else { "Truncate" }, |this, table, window, cx| {
                    this.destroy(table, false, window, cx)
                }));
        }
        if views && table.kind == TableKind::View {
            menu = menu
                .separator()
                .item(item("Edit View…", |this, table, window, cx| this.edit_view(table, window, cx)))
                .item(item("New View…", |this, table, window, cx| this.new_view(table, window, cx)));
        }
        // The database's other schemas.
        if !moves.is_empty() {
            let (weak, table) = (weak.clone(), table.clone());
            menu = menu.submenu("Move to Schema", window, cx, move |menu, _, _| {
                moves.iter().fold(menu, |menu, schema| {
                    let (weak, table, schema) = (weak.clone(), table.clone(), schema.clone());
                    menu.item(PopupMenuItem::new(schema.clone()).on_click(move |_, window, cx| {
                        let (table, schema) = (table.clone(), schema.clone());
                        weak.update(cx, |this, cx| this.move_to_schema(table, schema, window, cx)).ok();
                    }))
                })
            });
        }
        menu.when(writable, |menu| {
            let label = match (marked, table.kind) {
                (Some(true), _) => "Don't Drop",
                (_, TableKind::View) => "Drop View",
                (_, TableKind::Table) => "Drop Table",
            };
            menu.item(item(label, |this, table, window, cx| {
                this.destroy(table, true, window, cx)
            }))
        })
    }

    /// A view reading `table`, to write in a query tab.
    fn new_view(&mut self, table: TableInfo, window: &mut Window, cx: &mut Context<Self>) {
        let sql = tm_schema::new_view(self.db.dialect(), &table);
        self.open_query("New View".into(), &sql, window, cx);
    }

    /// A view's definition in a query tab, as a statement that replaces it.
    fn edit_view(&mut self, view: TableInfo, window: &mut Window, cx: &mut Context<Self>) {
        let db = self.db.clone();
        let task = cx.background_spawn({
            let view = view.clone();
            async move { db.ddl(&view) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let ddl = task.await;
            this.update_in(cx, |this, window, cx| match ddl {
                Ok(Some(ddl)) => {
                    let sql = tm_schema::edit_view(this.db.dialect(), &view, &ddl);
                    this.open_query(view.display_name(), &sql, window, cx);
                }
                Ok(None) => {
                    let message = format!("The server doesn't show the definition of {}", view.display_name());
                    window.push_toast(Toast::error(message), cx)
                }
                Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Fetch every table's columns in the background, for autocomplete.
    /// Tables are offered right away; columns arrive when this finishes.
    fn load_schema(&mut self, cx: &mut Context<Self>) {
        const MAX_TABLES: usize = 2000;
        let tables_only: Vec<SchemaTable> = self
            .tables
            .iter()
            .map(|table| SchemaTable {
                table: table.clone(),
                columns: vec![],
                foreign_keys: vec![],
            })
            .collect();
        *self.schema.borrow_mut() = Arc::new(tables_only);

        let db = self.db.clone();
        let tables = self.tables.clone();
        let task = cx.background_spawn(async move {
            // Foreign keys, for join conditions, only where they come at
            // once: a request a table would be too many.
            let mut keys: std::collections::HashMap<_, Vec<_>> = std::collections::HashMap::new();
            for (table, key) in db.all_foreign_keys().ok().flatten().unwrap_or_default() {
                keys.entry((table.schema, table.name)).or_default().push(key);
            }
            let mut keys_of = |table: &TableInfo| keys.remove(&(table.schema.clone(), table.name.clone())).unwrap_or_default();
            // In one request where the engine answers so, else table by table.
            if let Ok(Some(lists)) = db.all_columns() {
                let mut columns: std::collections::HashMap<_, _> =
                    lists.into_iter().map(|list| ((list.schema, list.table), list.columns)).collect();
                return tables
                    .into_iter()
                    .map(|table| {
                        let columns = columns.remove(&(table.schema.clone(), table.name.clone())).unwrap_or_default();
                        let foreign_keys = keys_of(&table);
                        SchemaTable { table, columns, foreign_keys }
                    })
                    .collect();
            }
            tables
                .into_iter()
                .take(MAX_TABLES)
                .map(|table| {
                    let columns = db
                        .columns(&table)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|c| (c.name, c.data_type))
                        .collect();
                    let foreign_keys = keys_of(&table);
                    SchemaTable { table, columns, foreign_keys }
                })
                .collect::<Vec<_>>()
        });
        let schema = self.schema.clone();
        cx.spawn(async move |_, _| {
            *schema.borrow_mut() = Arc::new(task.await);
        })
        .detach();
    }

    /// Reload history and favourites from disk.
    fn load_saved(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let id = self.config.id;
        let task =
            cx.background_spawn(async move { (store.history(id, 500), store.favorites(id)) });
        cx.spawn(async move |this, cx| {
            let (history, favorites) = task.await;
            this.update(cx, |this, cx| {
                this.history = history;
                this.favorites = favorites;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(ix) {
            self.active = ix;
            tab.focus_handle(cx).focus(window, cx);
            self.tabs_changed(cx);
            cx.notify();
        }
    }

    pub fn open_table(&mut self, table: TableInfo, window: &mut Window, cx: &mut Context<Self>) {
        let existing = self.tabs.iter().position(|tab| match tab {
            TabItem::Table(t) => t.read(cx).table == table,
            _ => false,
        });
        let existing = existing.or_else(|| self.reopen_closed(&table, cx));
        let ix = existing.unwrap_or_else(|| self.add_table_tab(table, true, window, cx));
        // Opened on purpose (⌘P, a foreign key, the diagram): kept.
        if self.preview_ix(cx) == Some(ix) {
            self.keep_preview(cx);
        }
        self.activate(ix, window, cx);
    }

    /// `table` in a tab of its own, even beside one that shows it already:
    /// two places in it at once (⌘-click in the sidebar, or its menu).
    fn open_table_in_new_tab(&mut self, table: TableInfo, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.add_table_tab(table, true, window, cx);
        self.activate(ix, window, cx);
    }

    /// A single click in the sidebar: `table` in the preview tab, in place
    /// of the table it showed (unless that one has changes), as in Zed.
    fn preview_table(&mut self, table: TableInfo, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.tabs.iter().position(|tab| matches!(tab, TabItem::Table(t) if t.read(cx).table == table));
        if let Some(ix) = open.or_else(|| self.reopen_closed(&table, cx)) {
            self.activate(ix, window, cx);
            return;
        }
        let replace = self.preview_ix(cx).filter(|&ix| match &self.tabs[ix] {
            tab @ TabItem::Table(_) => tab.changes(cx) == 0,
            _ => false,
        });
        let ix = self.add_table_tab(table, true, window, cx);
        let ix = match replace {
            Some(old) => {
                let tab = self.tabs.remove(ix);
                self.tabs[old] = tab;
                old
            }
            None => ix,
        };
        self.preview = match &self.tabs[ix] {
            TabItem::Table(tab) => Some(tab.clone()),
            _ => None,
        };
        self.activate(ix, window, cx);
    }

    /// Where the preview tab is, if one is open and still a preview.
    fn preview_ix(&self, cx: &App) -> Option<usize> {
        let preview = self.preview.as_ref()?;
        self.tabs.iter().position(|item| match item {
            TabItem::Table(tab) => tab == preview && item.changes(cx) == 0,
            _ => false,
        })
    }

    /// `table`'s tab, closed with changes pending, back at the end of the
    /// tabs; its place, if there was one.
    fn reopen_closed(&mut self, table: &TableInfo, cx: &mut Context<Self>) -> Option<usize> {
        let at = self.closed.iter().position(|tab| matches!(tab, TabItem::Table(t) if t.read(cx).table == *table))?;
        self.tabs.push(self.closed.remove(at));
        self.tabs_changed(cx);
        Some(self.tabs.len() - 1)
    }

    /// The preview tab, kept: a double click, or anything that opens a
    /// table on purpose.
    fn keep_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview.take().is_some() {
            cx.notify();
        }
    }

    /// A new tab on `table`, at the end; returns where.
    fn add_table_tab(
        &mut self,
        table: TableInfo,
        load_now: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let db = self.db.clone();
        let guard = Guard::new(&self.config);
        let tab = cx.new(|cx| TableTab::new(db, guard, table, load_now, window, cx));
        // The toolbar counts every table's pending changes; a preview with
        // changes is kept.
        self._subscriptions.push(cx.observe(&tab, |this, tab, cx| {
            if this.preview.as_ref() == Some(&tab) && tab.read(cx).has_changes(cx) {
                this.preview = None;
            }
            cx.notify()
        }));
        self._subscriptions.push(cx.subscribe_in(&tab, window, |this, _, event: &TableTabEvent, window, cx| match event {
            TableTabEvent::OpenFiltered { table, condition } => {
                this.open_filtered(table.clone(), condition.clone(), window, cx)
            }
            TableTabEvent::Ask { table, condition } => this.ask_about_table(table.clone(), condition.clone(), window, cx),
            TableTabEvent::OpenSql { title, sql } => {
                this.open_query(title.clone(), sql, window, cx);
            }
        }));
        self.tabs.push(TabItem::Table(tab));
        self.tabs.len() - 1
    }

    /// Ask the assistant about `table`, shown where `condition`: its
    /// structure is read, then sent (never its rows).
    fn ask_about_table(&mut self, table: TableInfo, condition: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.show_inspector = true;
        self.show_assistant = true;
        cx.notify();
        let task = cx.background_spawn({
            let (db, table) = (self.db.clone(), table.clone());
            async move { db.structure(&table) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let structure = task.await;
            this.update_in(cx, |this, window, cx| match structure {
                Ok(structure) => {
                    let ask = super::assistant::Ask::Table {
                        name: table.display_name(),
                        structure: super::assistant::describe(&structure),
                        filter: condition,
                    };
                    this.assistant.update(cx, |assistant, cx| assistant.ask(ask, None, window, cx));
                }
                Err(err) => window.push_toast(Toast::error(format!("Couldn't read {}: {}", table.name, super::error_text(&err))), cx),
            })
            .ok();
        })
        .detach();
    }

    /// The ER diagram's tab, opened once; with `table`, that table shown.
    /// It shows one schema at a time: the table's, else that of the table
    /// open, else the default.
    fn open_diagram(&mut self, table: Option<TableInfo>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.config.driver.has_foreign_keys() {
            let name = self.config.driver.label();
            window.push_toast(Toast::info(format!("{name} has no foreign keys to draw.")), cx);
            return;
        }
        let existing = self.tabs.iter().position(|tab| matches!(tab, TabItem::Diagram(_)));
        let ix = match existing {
            Some(ix) => ix,
            None => {
                let place = super::diagram::place(&self.config);
                let (db, tables) = (self.db.clone(), self.tables.clone());
                let schema = match (&table, self.tabs.get(self.active)) {
                    (Some(table), _) => table.schema.clone(),
                    (None, Some(TabItem::Table(tab))) => tab.read(cx).table.schema.clone(),
                    _ => None,
                };
                let tab = cx.new(|cx| DiagramTab::new(db, place, tables, schema, cx));
                self._subscriptions.push(cx.subscribe_in(
                    &tab,
                    window,
                    |this, _, event: &DiagramEvent, window, cx| match event {
                        DiagramEvent::OpenTable(table) => this.open_table(table.clone(), window, cx),
                        DiagramEvent::Selected => cx.notify(),
                    },
                ));
                self.tabs.push(TabItem::Diagram(tab));
                self.tabs.len() - 1
            }
        };
        self.activate(ix, window, cx);
        if let (Some(table), Some(TabItem::Diagram(tab))) = (table, self.tabs.get(ix)) {
            tab.update(cx, |tab, cx| tab.show_table(&table, cx));
        }
    }

    /// The server's users and their privileges, in one tab.
    fn open_users(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.db.can_edit() {
            window.push_toast(Toast::info("This connection is read only: its safe mode leaves users as they are"), cx);
            return;
        }
        if !tm_schema::manages_users(self.db.dialect()) {
            let name = self.config.driver.label();
            window.push_toast(Toast::info(format!("Users are managed here on PostgreSQL and MySQL, not {name}")), cx);
            return;
        }
        let ix = match self.tabs.iter().position(|tab| matches!(tab, TabItem::Users(_))) {
            Some(ix) => ix,
            None => {
                let db = self.db.clone();
                let tab = cx.new(|cx| UsersTab::new(db, window, cx));
                self.tabs.push(TabItem::Users(tab));
                self.tabs.len() - 1
            }
        };
        self.activate(ix, window, cx);
    }

    /// The server's process list, in one tab.
    fn open_processes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if tm_schema::process_list(self.db.dialect()).is_none() || !self.config.driver.lists_processes() {
            let name = self.config.driver.label();
            window.push_toast(Toast::info(format!("{name} has no process list to show")), cx);
            return;
        }
        let ix = match self.tabs.iter().position(|tab| matches!(tab, TabItem::Processes(_))) {
            Some(ix) => ix,
            None => {
                let db = self.db.clone();
                let tab = cx.new(|cx| ProcessesTab::new(db, window, cx));
                self.tabs.push(TabItem::Processes(tab));
                self.tabs.len() - 1
            }
        };
        self.activate(ix, window, cx);
    }

    /// The tab that copies this MySQL database into PostgreSQL.
    /// The Metrics Board: this connection's boards, in a tab of their own.
    fn open_metrics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ix = match self.tabs.iter().position(|tab| matches!(tab, TabItem::Metrics(_))) {
            Some(ix) => ix,
            None => {
                let (db, config) = (self.db.clone(), self.config.clone());
                let tab = cx.new(|cx| MetricsTab::new(db, config, window, cx));
                self.tabs.push(TabItem::Metrics(tab));
                self.tabs.len() - 1
            }
        };
        self.activate(ix, window, cx);
    }

    fn open_migrate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.config.driver != Driver::Mysql {
            let name = self.config.driver.label();
            window.push_toast(Toast::info(format!("Migrating to PostgreSQL starts from MySQL or MariaDB, not {name}.")), cx);
            return;
        }
        if self.config.current_database().is_empty() {
            window.push_toast(Toast::info("Open a database first: the migration copies one database."), cx);
            return;
        }
        let ix = match self.tabs.iter().position(|tab| matches!(tab, TabItem::Migrate(_))) {
            Some(ix) => ix,
            None => {
                let (config, tables) = (self.config.clone(), self.tables.clone());
                let tab = cx.new(|cx| MigrateTab::new(config, &tables, window, cx));
                // An issue's SQL, to run on this database.
                self._subscriptions.push(cx.subscribe_in(&tab, window, |this, _, event: &MigrateEvent, window, cx| {
                    match event {
                        MigrateEvent::OpenQuery(sql) => {
                            this.open_query("Migration check".into(), sql, window, cx);
                        }
                    }
                }));
                self.tabs.push(TabItem::Migrate(tab));
                self.tabs.len() - 1
            }
        };
        self.activate(ix, window, cx);
    }

    /// Compare Structure: this database against another, and the statements
    /// that make it match, which open in a query tab here or run from the
    /// dialog.
    fn compare_structure(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<super::compare::CompareView> {
        let weak = cx.entity().downgrade();
        let on_open = Rc::new(move |sql: String, window: &mut Window, cx: &mut App| {
            weak.update(cx, |this, cx| {
                this.open_query("Structure Changes".into(), &sql, window, cx);
            })
            .ok();
        });
        let weak = cx.entity().downgrade();
        let on_changed = Rc::new(move |window: &mut Window, cx: &mut App| {
            weak.update(cx, |this, cx| this.reload(window, cx)).ok();
        });
        super::compare::open(self.db.clone(), self.config.clone(), on_open, on_changed, window, cx)
    }

    /// Open `table` (from a foreign key) showing only the rows matching
    /// `condition`.
    fn open_filtered(
        &mut self,
        table: TableInfo,
        condition: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Use the sidebar's entry, which carries the kind and schema.
        let table = self
            .tables
            .iter()
            .find(|t| {
                t.name == table.name
                    && (t.schema == table.schema
                        || table.schema.is_none()
                        || t.schema.is_none())
            })
            .cloned()
            .unwrap_or(table);
        self.open_table(table, window, cx);
        if let Some(TabItem::Table(tab)) = self.tabs.get(self.active) {
            tab.update(cx, |tab, cx| tab.show_filtered(condition, window, cx));
        }
    }

    fn new_query(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.query_counter += 1;
        let title = format!("Query {}", self.query_counter);
        self.open_query(title, sql, window, cx);
    }

    /// The connection's name, as its tab and the window title show it.
    pub fn name(&self) -> String {
        self.config.name.clone()
    }

    pub fn config(&self) -> &ConnectionConfig {
        &self.config
    }

    /// Show the window's open connections under the toolbar.
    pub fn set_sessions(&mut self, sessions: Entity<super::sessions::SessionTabs>) {
        self.sessions = Some(sessions);
    }

    /// Where changes wait: every open table's rows and structure, every
    /// query tab's result, and the tables marked to empty or drop.
    fn edits(&self, cx: &App) -> Vec<Edits> {
        let mut edits = Vec::new();
        for tab in self.tabs.iter().chain(&self.closed) {
            match tab {
                TabItem::Table(tab) => {
                    edits.push(Edits::Table(tab.clone()));
                    edits.push(Edits::Structure(tab.read(cx).structure_view()));
                }
                TabItem::Query(tab) => edits.push(Edits::Query(tab.clone())),
                _ => {}
            }
        }
        edits.push(Edits::Tables(self.table_ops.clone()));
        edits
    }

    /// Changes pending anywhere: rows, query results, structure, and the
    /// tables marked to empty or drop.
    pub fn pending_changes(&self, cx: &App) -> usize {
        self.edits(cx).iter().map(|source| source.count(cx)).sum()
    }

    /// Every pending change, each of which can be left out.
    fn preview_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.committing {
            return;
        }
        let weak = cx.entity().downgrade();
        let on_commit: super::changes::CommitHandler = Rc::new(move |window, cx| {
            weak.update(cx, |this, cx| this.commit_all(window, cx)).ok();
        });
        super::changes::open_preview(self.edits(cx), on_commit, window, cx);
    }

    /// Drop every pending change at once rather than after a question:
    /// the toast offers them back.
    fn discard_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.committing {
            return;
        }
        let taken: Vec<_> = self
            .edits(cx)
            .into_iter()
            .filter_map(|source| {
                let taken = source.take(cx)?;
                Some((source.downgrade(), taken))
            })
            .collect();
        let count: usize = taken.iter().map(|(_, taken)| taken.len()).sum();
        if count == 0 {
            return;
        }
        let undo = move |window: &mut Window, cx: &mut App| {
            let mut lost = 0;
            for (source, taken) in &taken {
                let restored = source.upgrade().is_some_and(|source| source.restore(taken.clone(), cx));
                if !restored {
                    lost += taken.len();
                }
            }
            if lost > 0 {
                let message = format!("{lost} change{} could not come back: the table has moved on", plural(lost));
                window.push_toast(Toast::warning(message), cx);
            }
        };
        let message = format!("Discarded {count} change{}", plural(count));
        window.push_toast(Toast::info(message).action("Undo", undo), cx);
    }

    /// Commit every pending change together, as TablePlus's toolbar does:
    /// rows, then structure, then the tables marked, in one transaction
    /// where the engine can roll it all back. It asks first where the
    /// connection is guarded, the engine can't roll back, or something is
    /// dropped.
    fn commit_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.committing {
            return;
        }
        let mut sources = Vec::new();
        let mut batches = Vec::new();
        let mut drops = false;
        for source in self.edits(cx) {
            source.finish_edit(cx);
            if source.count(cx) == 0 {
                continue;
            }
            match source.batches(cx) {
                Ok(more) => batches.extend(more.into_iter().map(|batch| (sources.len(), batch))),
                Err(err) => {
                    let name = source.name(cx);
                    window.push_toast(Toast::error(format!("{name}: {err}")), cx);
                    return;
                }
            }
            drops |= source.drops_something(cx);
            sources.push(source);
        }
        batches.retain(|(_, batch)| !batch.statements.is_empty());
        if batches.is_empty() {
            return;
        }
        batches.sort_by_key(|(_, batch)| batch.phase);
        let (from, batches): (Vec<usize>, Vec<Batch>) = batches.into_iter().unzip();
        let statements: Vec<String> = batches.iter().flat_map(|batch| batch.statements.clone()).collect();
        let dialect = self.db.dialect();
        let atomic = self.db.edits_are_atomic();
        let together = atomic && sql_dialog::runs_together(dialect, &batches);
        let plan = CommitPlan { sources, batches, from, together };
        let guard = Guard::new(&self.config);
        match guard.ask(true, cx) {
            Ask::Refuse => return guard::refuse(window, cx),
            Ask::Password => {
                let weak = cx.entity().downgrade();
                guard.unlock(Some((&statements, dialect)), "Commit", window, cx, move |window, cx| {
                    let plan = plan.clone();
                    weak.update(cx, |this, cx| this.run_commit_all(plan, window, cx)).ok();
                });
                return;
            }
            Ask::Nothing if together && !drops => return self.run_commit_all(plan, window, cx),
            _ => {}
        }
        let guarded = self.config.tag.is_guarded();
        let title = if guarded { "Commit to production?" } else { "Commit changes?" };
        // What's lost in red; how it runs in amber.
        let mut notes: Vec<(SharedString, bool)> = Vec::new();
        if drops {
            notes.push(("Some of these drop or empty what can't be brought back.".into(), true));
        }
        if !atomic {
            let note = "This engine applies these one at a time, not as a transaction: \
                        if one fails, the ones before it stay applied.";
            notes.push((note.into(), false));
        } else if !together {
            let note = "Changes to structure run one at a time, after the rows' changes commit together: \
                        if one fails, the ones before it stay applied.";
            notes.push((note.into(), false));
        }
        let weak = cx.entity().downgrade();
        sql_dialog::confirm_noted(
            window,
            cx,
            title,
            notes,
            &statements,
            dialect,
            "Commit",
            guarded || drops,
            move |window, cx| {
                let plan = plan.clone();
                weak.update(cx, |this, cx| this.run_commit_all(plan, window, cx)).ok();
            },
        );
    }

    fn run_commit_all(&mut self, plan: CommitPlan, window: &mut Window, cx: &mut Context<Self>) {
        self.committing = true;
        for source in &plan.sources {
            source.freeze(true, cx);
        }
        cx.notify();
        let db = self.db.clone();
        let mut plan = plan;
        let batches = std::mem::take(&mut plan.batches);
        let parts: Vec<Option<usize>> = batches.iter().map(|batch| batch.op).collect();
        let count: usize = plan.sources.iter().map(|source| source.count(cx)).sum();
        // The tables marked as it started: any marked while it runs wait.
        let marked = match plan.sources.iter().any(|source| matches!(source, Edits::Tables(_))) {
            true => self.table_ops.read(cx).ops.clone(),
            false => vec![],
        };
        let structure =
            plan.sources.iter().any(|source| matches!(source, Edits::Structure(_) | Edits::Tables(_)));
        let task = cx.background_spawn(async move { sql_dialog::run_all(db.as_ref(), &batches) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.committing = false;
                for source in &plan.sources {
                    source.freeze(false, cx);
                }
                match result {
                    Ok(_) => {
                        for source in &plan.sources {
                            source.committed(window, cx);
                        }
                        this.tables_committed(&marked, window, cx);
                        if structure {
                            this.load_tables(cx);
                        }
                        window.push_toast(Toast::success(format!("Committed {count} change{}", plural(count))), cx);
                    }
                    Err(Stopped { applied, error }) => {
                        let error = super::error_text(&error);
                        let message = if applied > 0 {
                            this.went_in(&plan, &parts[..applied], &marked, window, cx);
                            if structure {
                                this.load_tables(cx);
                            }
                            let left: usize = plan.sources.iter().map(|source| source.count(cx)).sum();
                            let done = count.saturating_sub(left);
                            format!("Commit stopped after {done} of {count} change{}: {error}", plural(count))
                        } else if plan.together {
                            format!("Commit failed, nothing changed: {error}")
                        } else {
                            format!("Commit failed: {error}")
                        };
                        window.push_toast(Toast::error(message), cx);
                    }
                }
                // Closed tabs whose changes all went in have nothing to keep.
                this.closed.retain(|tab| tab.changes(cx) > 0);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A commit that stopped partway: the changes its first batches made
    /// (`went`, their parts) are no longer pending; the rest still are.
    /// `marked` are the tables marked as it started.
    fn went_in(
        &mut self,
        plan: &CommitPlan,
        went: &[Option<usize>],
        marked: &[TableOp],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for (ix, source) in plan.sources.iter().enumerate() {
            let parts: Vec<Option<usize>> =
                plan.from.iter().zip(went).filter(|(f, _)| **f == ix).map(|(_, part)| *part).collect();
            if parts.is_empty() {
                continue;
            }
            match source {
                Edits::Tables(_) => {
                    let ops: Vec<TableOp> = parts.iter().flatten().filter_map(|&op| marked.get(op).cloned()).collect();
                    self.tables_committed(&ops, window, cx);
                }
                // Part of a table's structure: the rest stays pending.
                Edits::Structure(view) if parts.len() < plan.from.iter().filter(|f| **f == ix).count() => {
                    view.update(cx, |view, cx| view.went_in(&parts, cx));
                }
                _ => source.committed(window, cx),
            }
        }
    }

    /// Tables a commit emptied or dropped: their tabs loaded again or
    /// closed, and their marks gone.
    fn tables_committed(&mut self, ops: &[TableOp], window: &mut Window, cx: &mut Context<Self>) {
        for op in ops {
            let open = self.tabs.iter().position(|t| matches!(t, TabItem::Table(tab) if tab.read(cx).table == op.table));
            match (open, op.drop) {
                (Some(ix), true) => self.close_tab(ix, window, cx),
                (Some(ix), false) => {
                    if let Some(TabItem::Table(tab)) = self.tabs.get(ix) {
                        tab.update(cx, |tab, cx| tab.reload(window, cx));
                    }
                }
                (None, _) => {}
            }
        }
        self.table_ops.update(cx, |marked, cx| {
            marked.ops.retain(|o| !ops.iter().any(|op| op.table == o.table && op.drop == o.drop));
            cx.notify();
        });
    }

    fn open_query(
        &mut self,
        title: String,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<QueryTab> {
        let db = self.db.clone();
        let config = self.config.clone();
        let schema = self.schema.clone();
        let tab = cx.new(|cx| QueryTab::new(db, config, schema, title, sql, window, cx));
        // The tab strip shows a file's name and whether it's saved.
        self._subscriptions.push(cx.observe(&tab, |_, _, cx| cx.notify()));
        self._subscriptions.push(cx.subscribe_in(&tab, window, |this, tab, event, window, cx| match event {
            QueryTabEvent::Saved => this.load_saved(cx),
            QueryTabEvent::Edited => this.tabs_changed(cx),
            QueryTabEvent::SchemaChanged => this.load_tables(cx),
            QueryTabEvent::Ask(ask) => {
                let ask = ask.clone();
                this.show_inspector = true;
                this.show_assistant = true;
                let tab = tab.downgrade();
                this.assistant.update(cx, |assistant, cx| assistant.ask(ask, Some(tab), window, cx));
                cx.notify();
            }
        }));
        self.tabs.push(TabItem::Query(tab.clone()));
        let ix = self.tabs.len() - 1;
        self.activate(ix, window, cx);
        tab
    }

    /// ⌘O: `.sql` files, each in a query tab (or the tab already showing it).
    fn open_sql_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                for path in paths {
                    this.open_sql_file(path, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_sql_file(&mut self, path: std::path::PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.tabs.iter().position(|tab| matches!(tab, TabItem::Query(q) if q.read(cx).path.as_ref() == Some(&path)));
        if let Some(ix) = open {
            self.activate(ix, window, cx);
            return;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let tab = self.open_query(String::new(), &text, window, cx);
                tab.update(cx, |tab, cx| tab.set_file(path, cx));
            }
            Err(err) => window.push_toast(Toast::error(format!("Couldn't open {}: {err}", path.display())), cx),
        }
    }

    /// Closing a query tab with unsaved changes to its file: Save, Don't
    /// Save or Cancel, as an editor asks.
    fn ask_to_save(&mut self, tab: Entity<QueryTab>, window: &mut Window, cx: &mut Context<Self>) {
        let name = tab.read(cx).title.clone();
        let this = cx.entity().downgrade();
        // Save is the default, as in a Mac app: ↩ presses it.
        let default = cx.focus_handle();
        let focus = default.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let close = {
                let (this, tab) = (this.clone(), tab.clone());
                move |save: bool, window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    if save {
                        tab.update(cx, |tab, cx| tab.save(window, cx));
                        if tab.read(cx).unsaved() {
                            return;
                        }
                    }
                    this.update(cx, |this, cx| {
                        if let Some(ix) = this.tabs.iter().position(|t| matches!(t, TabItem::Query(q) if *q == tab)) {
                            this.drop_tab(ix, window, cx);
                        }
                    })
                    .ok();
                }
            };
            let close = Rc::new(close);
            let (save, discard, enter) = (close.clone(), close.clone(), close);
            alert
                // ↩ confirms the alert: it saves, as the default button.
                .on_ok(move |_, window, cx| {
                    enter(true, window, cx);
                    false
                })
                .title(format!("Save the changes to {name}?"))
                .description("They're lost if you close the tab without saving them.")
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            Button::new("dont-save")
                                .label("Don't Save")
                                .on_click(move |_, window, cx| discard(false, window, cx)),
                        )
                        .child(div().flex_1())
                        .child(Button::new("cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(
                            Button::new("save")
                                .primary()
                                .label("Save")
                                .track_focus(&default)
                                .on_click(move |_, window, cx| save(true, window, cx)),
                        ),
                )
        });
        focus.focus(window, cx);
    }

    /// Show Details, or hide the panel when Details shows.
    fn toggle_details(&mut self, cx: &mut Context<Self>) {
        if self.show_inspector && !self.show_assistant {
            self.show_inspector = false;
        } else {
            self.show_inspector = true;
            self.show_assistant = false;
        }
        cx.notify();
    }

    /// Show the assistant, or hide it when it shows.
    fn toggle_assistant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_inspector && self.show_assistant {
            self.show_inspector = false;
        } else {
            self.show_inspector = true;
            self.show_assistant = true;
            self.assistant.update(cx, |assistant, cx| assistant.focus_input(window, cx));
        }
        cx.notify();
    }

    /// A query from the assistant, into the tab it came from, else the
    /// open query tab, else a new one.
    fn use_query(
        &mut self,
        sql: &str,
        origin: Option<super::assistant::Origin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let from = origin.as_ref().and_then(|origin| {
            let tab = origin.tab.upgrade()?;
            let ix = self.tabs.iter().position(|t| matches!(t, TabItem::Query(q) if *q == tab))?;
            Some((ix, tab, origin.replaces.clone()))
        });
        let target = from.or_else(|| match self.tabs.get(self.active) {
            Some(TabItem::Query(tab)) => Some((self.active, tab.clone(), None)),
            _ => None,
        });
        match target {
            Some((ix, tab, replaces)) => {
                self.activate(ix, window, cx);
                tab.update(cx, |tab, cx| tab.put_query(sql, replaces.as_deref(), window, cx));
            }
            None => self.new_query(sql, window, cx),
        }
    }

    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(TabItem::Query(tab)) = self.tabs.get(ix)
            && tab.read(cx).unsaved()
        {
            let tab = tab.clone();
            self.ask_to_save(tab, window, cx);
            return;
        }
        self.drop_tab(ix, window, cx);
    }

    /// Close tab `ix`. Its pending changes stay pending.
    fn drop_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.tabs.get(ix).cloned() else {
            return;
        };
        self.remove_tab(ix, window, cx);
        self.keep_closed(vec![item], window, cx);
    }

    /// Of tabs just closed, keep those with changes pending, and say so:
    /// closing a tab doesn't discard its changes.
    fn keep_closed(&mut self, closed: Vec<TabItem>, window: &mut Window, cx: &mut Context<Self>) {
        let kept: Vec<TabItem> = closed.into_iter().filter(|tab| tab.changes(cx) > 0).collect();
        let pending: usize = kept.iter().map(|tab| tab.changes(cx)).sum();
        let changes = format!("{pending} change{} {} still pending", plural(pending), if pending == 1 { "is" } else { "are" });
        let message = match kept.as_slice() {
            [] => return,
            [tab] => format!("Closed {}: its {changes}", tab.title(cx)),
            _ => format!("Closed {} tabs: their {changes}", kept.len()),
        };
        self.closed.extend(kept);
        window.push_toast(Toast::info(message), cx);
        cx.notify();
    }

    /// Close every tab but `keep` (every one, given `None`): a tab's menu's
    /// Close Others and Close All. As with one tab, their pending changes
    /// stay pending. A query with unsaved edits to its file stays open:
    /// closing it asks, one tab at a time.
    fn close_tabs(&mut self, keep: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let kept = keep.and_then(|ix| self.tabs.get(ix)).map(TabItem::entity_id);
        let mut closed = Vec::new();
        let mut unsaved = Vec::new();
        for tab in &self.tabs {
            if Some(tab.entity_id()) == kept {
                continue;
            }
            if matches!(tab, TabItem::Query(q) if q.read(cx).unsaved()) {
                unsaved.push(tab.title(cx));
            } else {
                closed.push(tab.clone());
            }
        }
        if !closed.is_empty() {
            let ids: Vec<_> = closed.iter().map(TabItem::entity_id).collect();
            let front = self.tabs.get(self.active).map(TabItem::entity_id);
            self.tabs.retain(|tab| !ids.contains(&tab.entity_id()));
            self.tabs_changed(cx);
            // The tab kept in front, else the one in front if it stayed.
            let front = kept.or(front.filter(|id| !ids.contains(id)));
            self.active = front.and_then(|id| self.tabs.iter().position(|t| t.entity_id() == id)).unwrap_or(0);
            if self.tabs.is_empty() {
                self.focus_handle.focus(window, cx);
            } else {
                self.activate(self.active, window, cx);
            }
            cx.notify();
            self.keep_closed(closed, window, cx);
        }
        match unsaved.as_slice() {
            [] => {}
            [name] => window.push_toast(Toast::info(format!("{name} stays open: its changes aren't saved")), cx),
            _ => window.push_toast(Toast::info(format!("{} queries stay open: their changes aren't saved", unsaved.len())), cx),
        }
    }

    /// A query tab's title, from its menu. A query kept in a file is named
    /// after the file, so only the others are renamed this way.
    fn rename_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(TabItem::Query(tab)) = self.tabs.get(ix).cloned() else {
            return;
        };
        if tab.read(cx).path.is_some() {
            return;
        }
        let initial = tab.read(cx).title.to_string();
        let weak = cx.entity().downgrade();
        let on_name = move |name: String, _, _: &mut Window, cx: &mut App| {
            tab.update(cx, |tab, cx| {
                tab.title = name.into();
                cx.notify();
            });
            weak.update(cx, |this, cx| {
                this.tabs_changed(cx);
                cx.notify();
            })
            .ok();
        };
        name_dialog::open("Rename Query", initial, "Rename", None, on_name, window, cx);
    }

    fn remove_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        self.tabs.remove(ix);
        self.tabs_changed(cx);
        if self.active > ix || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        if self.tabs.is_empty() {
            self.focus_handle.focus(window, cx);
        } else {
            self.activate(self.active, window, cx);
        }
        cx.notify();
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_spin.start(cx);
        self.load_tables(cx);
        self.load_saved(cx);
        match self.tabs.get(self.active) {
            Some(TabItem::Table(tab)) => tab.update(cx, |tab, cx| tab.reload(window, cx)),
            Some(TabItem::Diagram(tab)) => {
                let tables = self.tables.clone();
                tab.update(cx, |tab, cx| tab.set_tables(tables, cx));
            }
            Some(TabItem::Migrate(tab)) => {
                let tables = self.tables.clone();
                tab.update(cx, |tab, cx| tab.set_tables(&tables, cx));
            }
            Some(TabItem::Processes(tab)) => tab.update(cx, |tab, cx| tab.load(cx)),
            Some(TabItem::Users(tab)) => tab.update(cx, |tab, cx| tab.load(None, window, cx)),
            Some(TabItem::Metrics(tab)) => tab.update(cx, |tab, cx| tab.refresh_all(cx)),
            _ => {}
        }
    }

    /// ⌘P: tables, views, routines and sequences by name.
    fn quick_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tables = self.tables.clone();
        let objects = self.objects.clone();
        let mut items: Vec<PickItem> = tables
            .iter()
            .map(|t| PickItem {
                label: t.display_name(),
                detail: None,
                hint: Some(if t.kind == TableKind::View { "View" } else { "Table" }.to_string()),
                icon: if t.kind == TableKind::View { IconName::Eye } else { IconName::Table },
            })
            .collect();
        items.extend(objects.iter().map(|o| PickItem {
            label: o.display_name(),
            detail: (!o.signature.is_empty()).then(|| o.signature.clone()),
            hint: Some(o.kind.label().to_string()),
            icon: object_icon(o.kind),
        }));
        let weak = cx.entity().downgrade();
        picker::open(
            "Open a table, view or function…",
            items,
            Rc::new(move |ix, window, cx| {
                weak.update(cx, |this, cx| match tables.get(ix) {
                    Some(table) => this.open_table(table.clone(), window, cx),
                    None => {
                        if let Some(object) = objects.get(ix - tables.len()) {
                            this.open_object(object.clone(), window, cx);
                        }
                    }
                })
                .ok();
            }),
            window,
            cx,
        );
    }

    /// The toolbar, which is also the window's title bar: it shares its row
    /// with the traffic lights and moves the window from its bare areas.
    /// Every open table's pending changes, with Discard and Commit for them
    /// all. The count says where they are, and opens the preview (⌘⇧P).
    fn render_pending(&self, pending: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let committing = self.committing;
        let tables: Vec<(String, usize)> = self
            .edits(cx)
            .iter()
            .filter_map(|source| {
                let count = source.count(cx);
                (count > 0).then(|| (source.name(cx), count))
            })
            .collect();
        let one_by_one = !self.db.edits_are_atomic();
        // Structure the engine can't roll back commits after the rows. Rows
        // always commit together, so only the rest is asked about.
        let rest: Vec<Batch> = self
            .edits(cx)
            .iter()
            .filter(|source| matches!(source, Edits::Structure(_) | Edits::Tables(_)) && source.count(cx) > 0)
            .filter_map(|source| source.batches(cx).ok())
            .flatten()
            .collect();
        let mixed = !sql_dialog::runs_together(self.db.dialect(), &rest);
        let how = match () {
            _ if one_by_one => Some("This engine applies them one at a time"),
            _ if mixed => Some("Changes to structure run one at a time, after the rows"),
            _ => None,
        };
        let warning = cx.theme().warning;
        let count = h_flex()
            .id("pending-count")
            .role(Role::Button)
            .aria_label(format!("Preview {pending} pending change{}", plural(pending)))
            .h(px(24.))
            .px_2p5()
            .gap_1p5()
            .rounded_full()
            .bg(warning.opacity(0.14))
            // Like the buttons beside it, it rests while a commit runs.
            .when(!committing, |d| d.hover(|d| d.bg(warning.opacity(0.24))).cursor_pointer())
            .text_xs()
            .font_medium()
            .whitespace_nowrap()
            .child(Icon::new(IconName::ClipboardList).size(px(14.)).flex_shrink_0().text_color(warning))
            .child(format!("{pending} change{}", plural(pending)))
            .tooltip(move |window, cx| {
                let tables = tables.clone();
                Tooltip::element(move |window, cx| {
                    let keys = Kbd::binding_for_action(&PreviewChanges, Some("Workspace"), window);
                    pending_summary(&tables, how, keys, cx)
                })
                .build(window, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| this.preview_all(window, cx)));
        let commit_tip = if self.config.tag.is_guarded() {
            "Commit to production, after a look at the SQL"
        } else if one_by_one {
            "Commit every change, one at a time"
        } else if mixed {
            "Commit the rows' changes in one transaction, then the rest one at a time"
        } else {
            "Commit every change, in one transaction"
        };
        h_flex()
            .gap_1()
            .child(count)
            .child(div().w(px(2.)))
            .child(
                Button::new("discard-all")
                    .ghost()
                    .small()
                    .label("Discard")
                    .disabled(committing)
                    .tooltip("Discard every change (Undo brings them back)")
                    .on_click(cx.listener(|this, _, window, cx| this.discard_all(window, cx))),
            )
            .child(
                Button::new("commit-all")
                    .primary()
                    .small()
                    .label("Commit")
                    .loading(committing)
                    .tooltip_with_action(commit_tip, &Commit, Some("Workspace"))
                    .on_click(cx.listener(|this, _, window, cx| this.commit_all(window, cx))),
            )
    }

    fn render_toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pending = self.pending_changes(cx);
        let driver = self.config.driver;
        let left_pad = super::chrome::bar_start(window);
        // The room between the paddings (`pr_3`).
        let room = f32::from(window.viewport_size().width - left_pad) - 12.;
        let database = match self.config.current_database() {
            "" => "Database".to_string(),
            name => database_label(name),
        };
        let fit = self.toolbar_fit.clone();
        // Another database name is another width.
        if *fit.measured_with.borrow() != database {
            fit.left_full.set(0.);
            *fit.measured_with.borrow_mut() = database.clone();
        }
        let compact = fit.too_narrow(room);
        fit.compact.set(compact);
        let address_min = fit.address_min(room);
        let laid_out = |left: bool| {
            let fit = fit.clone();
            move |children: Vec<Bounds<Pixels>>, window: &mut Window, _: &mut App| fit.laid_out(left, &children, window)
        };
        let bar = h_flex()
            .id("toolbar")
            .h(px(super::chrome::BAR_HEIGHT))
            .flex_shrink_0()
            .pl(left_pad)
            .pr_3()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().title_bar);
        self.drag
            .area(bar)
            // Left, centre and right: the address stays centred while the
            // two sides leave it room, and gives way to their buttons.
            .child(
                h_flex()
                    .flex_1()
                    .gap_1()
                    .on_children_prepainted(laid_out(true))
                    .child(
                        Button::new("disconnect")
                            .ghost()
                            .icon(IconName::Unplug)
                            .tooltip("Close this connection")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceEvent::Disconnect))),
                    )
                    .child(
                        Button::new("another")
                            .ghost()
                            .icon(IconName::Plug)
                            .tooltip_with_action("Open another connection", &OpenConnection, None)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceEvent::OpenAnother))),
                    )
                    .child(
                        Button::new("new-query")
                            .ghost()
                            .icon(IconName::SquareTerminal)
                            .accessibility_label("New SQL query")
                            .when(!compact, |button| button.label("SQL"))
                            .tooltip_with_action("New query", &NewQuery, Some("Workspace"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_query("", window, cx))),
                    )
                    .child(
                        Button::new("open")
                            .ghost()
                            .icon(IconName::Search)
                            .tooltip_with_action("Find a database object", &QuickOpen, Some("Workspace"))
                            .on_click(cx.listener(|this, _, window, cx| this.quick_open(window, cx))),
                    )
                    .when(driver.has_foreign_keys(), |bar| {
                        bar.child(
                            Button::new("diagram")
                                .ghost()
                                .icon(IconName::Network)
                                .tooltip_with_action("ER diagram", &ShowDiagram, Some("Workspace"))
                                .on_click(cx.listener(|this, _, window, cx| this.open_diagram(None, window, cx))),
                        )
                    })
                    .child(
                        Button::new("metrics")
                            .ghost()
                            .icon(IconName::LayoutDashboard)
                            .accessibility_label("Metrics board")
                            .tooltip_with_action("Metrics board", &ShowMetrics, Some("Workspace"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_metrics(window, cx))),
                    )
                    .child(
                        Button::new("reload")
                            .ghost()
                            .icon(IconName::RefreshCw)
                            // The icon itself turns while the list reloads.
                            .loading(self.reload_spin.turning() || self.tables_loading)
                            .loading_icon(IconName::RefreshCw)
                            .tooltip_with_action("Reload", &Reload, Some("Workspace"))
                            .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                    )
                    // A file holds one database: nothing to switch to.
                    .when(!driver.is_file_based(), |bar| {
                        bar.child(
                            Button::new("database")
                                .ghost()
                                .icon(IconName::Database)
                                // The address names it too.
                            .when_else(
                                compact,
                                |button| button.accessibility_label("Switch database"),
                                |button| button.label(database),
                            )
                                .loading(self.switching)
                                .tooltip_with_action("Switch database", &SwitchDatabase, Some("Workspace"))
                                .on_click(cx.listener(|this, _, window, cx| this.database_picker(window, cx))),
                        )
                    })
            )
            .child(self.render_address(address_min, cx))
            .child(
                h_flex()
                    .flex_1()
                    .gap_1()
                    .justify_end()
                    .on_children_prepainted(laid_out(false))
                    // Pending changes take the place of backup and restore
                    // (both in the File menu too), so the bar keeps its room.
                    .when(pending > 0, |bar| bar.child(self.render_pending(pending, cx)))
                    .when(pending == 0, |bar| {
                        bar.child(
                            Button::new("backup")
                                .ghost()
                                .icon(IconName::HardDriveDownload)
                                .tooltip("Back up database…")
                                .on_click(cx.listener(|this, _, window, cx| this.backup(None, window, cx))),
                        )
                        .child(
                            Button::new("restore")
                                .ghost()
                                .icon(IconName::HardDriveUpload)
                                .tooltip("Restore from SQL file…")
                                .on_click(cx.listener(|this, _, window, cx| this.restore(window, cx))),
                        )
                    })
                    .child(self.render_agents_button(cx))
                    // The three panels, as in TablePlus and Zed.
                    .child(div().w(px(1.)).h(px(16.)).mx_1().bg(cx.theme().border))
                    .child(
                        Button::new("sidebar")
                            .ghost()
                            .icon(IconName::PanelLeft)
                            .selected(self.sidebar_visible)
                            .tooltip_with_action("Sidebar", &ToggleSidebar, Some("Workspace"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sidebar_visible = !this.sidebar_visible;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("console")
                            .ghost()
                            .icon(IconName::PanelBottom)
                            .selected(self.show_console)
                            .tooltip_with_action("Console", &ToggleConsole, Some("Workspace"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_console = !this.show_console;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("inspector")
                            .ghost()
                            .icon(IconName::PanelRight)
                            .selected(self.show_inspector && !self.show_assistant)
                            .tooltip_with_action("Details", &ToggleInspector, Some("Workspace"))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_details(cx))),
                    )
                    .child(
                        Button::new("assistant")
                            .ghost()
                            .icon(IconName::MessageSquareText)
                            .selected(self.show_inspector && self.show_assistant)
                            .tooltip_with_action("Assistant", &ToggleAssistant, Some("Workspace"))
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_assistant(window, cx))),
                    ),
            )
    }

    /// Agent Activity stays accessible while MCP is off so it can be enabled there.
    fn render_agents_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let activity = crate::agents::activity(cx);
        let activity = activity.read(cx);
        let ((connected, busy), asking) = (activity.connected(), activity.asking());
        let theme = cx.theme();
        let (dot, tooltip) = match (&activity.url, &activity.error) {
            (None, Some(_)) => (Some(theme.danger), "Agent Activity — MCP server failed to start"),
            (None, None) => (None, "Open Agent Activity to turn on MCP"),
            _ if asking > 0 => (Some(theme.warning), "An agent is waiting for you"),
            _ if busy => (Some(theme.primary), "Agents are working"),
            _ if connected > 0 => (Some(theme.green), "Agents are connected"),
            _ => (None, "Agent Activity"),
        };
        div()
            .relative()
            .child(
                Button::new("agents")
                    .ghost()
                    .icon(IconName::Bot)
                    .accessibility_label("Agent Activity")
                    .tooltip_with_action(tooltip, &ShowAgents, None)
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(ShowAgents), cx)),
            )
            .when_some(dot, |this, color| {
                this.child(
                    div()
                        .absolute()
                        .top(px(4.))
                        .right(px(4.))
                        .size(px(7.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.title_bar)
                        .bg(color),
                )
            })
    }

    /// Whether a fold of the sidebar's tree is open: `open` unless the user
    /// switched it.
    fn is_open(&self, key: &str, open: bool) -> bool {
        open != self.toggled.contains(key)
    }

    /// Fold or unfold, and remember it for this database.
    fn toggle_fold(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.toggled.remove(key) {
            self.toggled.insert(key.to_string());
        }
        self.save_folds(cx);
    }

    /// A renamed schema keeps its folds: open or folded as it was, and so
    /// are its sections.
    fn rename_folds(&mut self, old: &str, new: &str, cx: &mut Context<Self>) {
        let (schema, sections) = (format!("schema:{old}"), format!("kind:{old}:"));
        let renamed: Vec<String> = self
            .toggled
            .iter()
            .filter(|key| **key == schema || key.starts_with(&sections))
            .cloned()
            .collect();
        if renamed.is_empty() {
            return;
        }
        for key in renamed {
            self.toggled.remove(&key);
            let key = match key.strip_prefix(&sections) {
                Some(label) => format!("kind:{new}:{label}"),
                None => format!("schema:{new}"),
            };
            self.toggled.insert(key);
        }
        self.save_folds(cx);
    }

    /// Remember the sidebar's folds for this database.
    fn save_folds(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let place = UiState::place(self.config.id, self.config.current_database());
        let mut state = store.ui_state();
        if self.toggled.is_empty() {
            state.sidebar_folds.remove(&place);
        } else {
            state.sidebar_folds.insert(place, self.toggled.iter().cloned().collect());
        }
        if let Err(err) = store.save_ui_state(&state) {
            eprintln!("saving folds: {err:#}");
        }
        cx.notify();
    }

    /// A fold's row: a chevron, then `content`.
    fn fold_row(&self, key: String, level: usize, open: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let id = SharedString::from(format!("fold-{key}"));
        h_flex()
            .id(id)
            .w_full()
            .h(px(26.))
            .pl(px(6. + INDENT * level as f32))
            .pr_2()
            .gap_0p5()
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|d| d.bg(cx.theme().list_hover))
            .child(
                Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight })
                    .xsmall()
                    .text_color(cx.theme().muted_foreground),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&key, cx)))
    }

    /// The sidebar's tree as lines (see [`item_rows`]), the tables and
    /// objects a search keeps among them.
    fn item_rows(&self, query: &str) -> Vec<ItemRow> {
        let keep = |keys: &[String], ix: usize| query.is_empty() || keys.get(ix).is_some_and(|k| k.contains(query));
        let tables: Vec<(usize, &TableInfo)> =
            self.tables.iter().enumerate().filter(|(ix, _)| keep(&self.table_keys, *ix)).collect();
        let objects: Vec<(usize, &ObjectInfo)> =
            self.objects.iter().enumerate().filter(|(ix, _)| keep(&self.object_keys, *ix)).collect();
        let unnamed = super::default_schema(self.db.dialect());
        item_rows(&tables, &objects, &self.schemas, unnamed, !query.is_empty(), |key, open| self.is_open(key, open))
    }

    /// One line of the sidebar's tree.
    fn render_item_row(&self, row: &ItemRow, active: Option<&TableInfo>, cx: &mut Context<Self>) -> AnyElement {
        match row {
            ItemRow::Schema { name, count, open } => {
                let schemas_menu = tm_schema::creates_schemas(self.db.dialect()) && self.db.can_edit();
                let row = self
                    .fold_row(format!("schema:{name}"), 0, *open, cx)
                    .text_sm()
                    .child(
                        Icon::new(if *open { IconName::FolderOpen } else { IconName::Folder })
                            .small()
                            .ml_1()
                            .mr_1()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(div().flex_1().overflow_hidden().whitespace_nowrap().text_ellipsis().child(name.clone()))
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(count.to_string()));
                // New schemas are named in ⌘K's picker.
                if !schemas_menu {
                    return row.into_any_element();
                }
                let (weak, schema) = (cx.entity().downgrade(), name.clone());
                let renames = tm_schema::renames_schemas(self.db.dialect());
                row.context_menu(move |menu, _, _| {
                    let (new, rename, drop) = (weak.clone(), weak.clone(), weak.clone());
                    let (renamed, schema) = (schema.clone(), schema.clone());
                    menu.item(PopupMenuItem::new("New Schema…").on_click(move |_, window, cx| {
                        new.update(cx, |this, cx| this.database_picker(window, cx)).ok();
                    }))
                    .when(renames, |menu| {
                        menu.item(PopupMenuItem::new("Rename Schema…").on_click(move |_, window, cx| {
                            let schema = renamed.clone();
                            rename.update(cx, |this, cx| this.rename_schema(schema, window, cx)).ok();
                        }))
                    })
                    .item(PopupMenuItem::new("Drop Schema…").on_click(move |_, window, cx| {
                        let schema = schema.clone();
                        drop.update(cx, |this, cx| this.drop_database(schema, true, window, cx)).ok();
                    }))
                })
                .into_any_element()
            }
            ItemRow::EmptySchema => div()
                .w_full()
                .h(px(26.))
                .flex()
                .items_center()
                .pl(px(6. + INDENT + 18.))
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Empty schema")
                .into_any_element(),
            ItemRow::Section { key, label, count, level, open } => {
                self.section_row(key.clone(), label, *count, *level, *open, cx)
            }
            ItemRow::Table { ix, level } => match self.tables.get(*ix) {
                Some(table) => self.table_row(*ix, table.clone(), active, *level, cx),
                None => div().into_any_element(),
            },
            ItemRow::Object { ix, level } => match self.objects.get(*ix) {
                Some(object) => self.object_row(*ix, object.clone(), *level, cx),
                None => div().into_any_element(),
            },
        }
    }

    /// A section's header (Tables, Views…), with how many it holds.
    fn section_row(
        &self,
        key: String,
        label: &str,
        count: usize,
        level: usize,
        open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let kind = match label {
            "Functions" => Some(ObjectKind::Function),
            "Procedures" => Some(ObjectKind::Procedure),
            "Sequences" => Some(ObjectKind::Sequence),
            "Types" => Some(ObjectKind::Type),
            _ => None,
        };
        let makes = kind.filter(|kind| self.db.can_edit() && tm_schema::makes_objects(self.db.dialect(), *kind));
        // Its key is `kind:SCHEMA:LABEL`; a schema the server has, else
        // the connection's own.
        let schema = key.strip_prefix("kind:").and_then(|k| k.rsplit_once(':')).map(|(schema, _)| schema.to_string());
        let schema = schema.filter(|schema| self.schemas.contains(schema));
        let row = self
            .fold_row(key, level, open, cx)
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child(div().ml_1().flex_1().child(label.to_uppercase()))
            .child(div().font_normal().child(count.to_string()));
        let Some(kind) = makes else {
            return row.into_any_element();
        };
        let weak = cx.entity().downgrade();
        row.context_menu(move |menu, _, _| {
            let (weak, schema) = (weak.clone(), schema.clone());
            menu.item(PopupMenuItem::new(format!("New {}…", kind.label())).on_click(move |_, window, cx| {
                let schema = schema.clone();
                weak.update(cx, |this, cx| this.new_object(kind, schema, window, cx)).ok();
            }))
        })
        .into_any_element()
    }

    fn table_row(
        &self,
        ix: usize,
        table: TableInfo,
        active: Option<&TableInfo>,
        level: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = active == Some(&table);
        let menu_table = table.clone();
        let weak = cx.entity().downgrade();
        let editable = table.kind == TableKind::Table && self.db.can_edit();
        // Read only (safe mode): nothing to drop either.
        let writable = self.db.can_edit();
        let diagram = table.kind == TableKind::Table && self.config.driver.has_foreign_keys();
        let views = writable && tm_schema::makes_views(self.db.dialect());
        let marked = self.table_ops.read(cx).pending(&table);
        let moves: Vec<String> = match writable && tm_schema::moves_to_schema(self.db.dialect()) {
            true => self.schemas.iter().filter(|s| table.schema.as_ref() != Some(*s)).cloned().collect(),
            false => vec![],
        };
        let (danger, warning) = (cx.theme().danger, cx.theme().warning);
        h_flex()
            .id(("table", ix))
            .w_full()
            .h(px(26.))
            .pl(px(6. + INDENT * level as f32))
            .pr_2()
            .gap_2()
            .rounded(px(4.))
            .text_sm()
            .cursor_pointer()
            .when(selected, |d| {
                d.bg(cx.theme().list_active)
                    .text_color(cx.theme().sidebar_accent_foreground)
            })
            .when(!selected, |d| d.hover(|d| d.bg(cx.theme().list_hover)))
            .child(
                Icon::new(match table.kind {
                    TableKind::Table => IconName::Table,
                    TableKind::View => IconName::Eye,
                })
                .small()
                .flex_shrink_0()
                .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .when(marked == Some(true), |d| d.line_through().text_color(danger))
                    .when(marked == Some(false), |d| d.text_color(warning))
                    .child(table.name.clone()),
            )
            .when_some(marked, |row, drop| {
                let (icon, color, status) = if drop {
                    (IconName::Trash, danger, "Marked to drop on commit")
                } else {
                    (IconName::ListMinus, warning, "Marked to empty on commit")
                };
                row.child(Icon::new(icon).size(px(14.)).flex_shrink_0().text_color(color))
                    .aria_description(status)
                    .tooltip(move |window, cx| Tooltip::new(status).build(window, cx))
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.modifiers().secondary(cx) {
                    this.open_table_in_new_tab(table.clone(), window, cx);
                } else if event.click_count() >= 2 {
                    this.open_table(table.clone(), window, cx);
                    this.keep_preview(cx);
                } else {
                    this.preview_table(table.clone(), window, cx);
                }
            }))
            .context_menu(move |menu, window, cx| {
                let (table, moves) = (menu_table.clone(), moves.clone());
                Self::table_menu(weak.clone(), table, editable, writable, diagram, views, marked, moves, menu, window, cx)
            })
            .into_any_element()
    }

    fn object_row(&self, ix: usize, object: ObjectInfo, level: usize, cx: &mut Context<Self>) -> AnyElement {
        let signature: SharedString = format!("{} {}", object.display_name(), object.signature).into();
        let writable = self.db.can_edit();
        let makes = writable && tm_schema::makes_objects(self.db.dialect(), object.kind);
        let (weak, menu_object) = (cx.entity().downgrade(), object.clone());
        h_flex()
            .id(("object", ix))
            .w_full()
            .h(px(26.))
            .pl(px(6. + INDENT * level as f32))
            .pr_2()
            .gap_2()
            .rounded(px(4.))
            .text_sm()
            .cursor_pointer()
            .hover(|d| d.bg(cx.theme().list_hover))
            .child(
                Icon::new(object_icon(object.kind))
                    .small()
                    .flex_shrink_0()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(object.name.clone()),
            )
            .tooltip(move |window, cx| Tooltip::new(signature.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, window, cx| this.open_object(object.clone(), window, cx)))
            .context_menu(move |menu, _, _| Self::object_menu(weak.clone(), menu_object.clone(), writable, makes, menu))
            .into_any_element()
    }

    /// The right-click menu of a function, procedure, sequence or type.
    fn object_menu(
        weak: WeakEntity<Self>,
        object: ObjectInfo,
        writable: bool,
        makes: bool,
        menu: gpui_kit::component::menu::PopupMenu,
    ) -> gpui_kit::component::menu::PopupMenu {
        let item = |label: String, action: fn(&mut Self, ObjectInfo, &mut Window, &mut Context<Self>)| {
            let (weak, object) = (weak.clone(), object.clone());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let object = object.clone();
                weak.update(cx, |this, cx| action(this, object, window, cx)).ok();
            })
        };
        let kind = object.kind.label();
        menu.item(item("Open".into(), |this, object, window, cx| this.open_object(object, window, cx)))
            .item(item("Copy Name".into(), |_, object, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(object.name.clone()))
            }))
            .when(writable, |menu| menu.separator())
            .when(makes, |menu| {
                menu.item(item(format!("New {kind}…"), |this, object, window, cx| {
                    this.new_object(object.kind, object.schema.clone(), window, cx)
                }))
            })
            .when(writable, |menu| {
                menu.item(item(format!("Drop {kind}…"), |this, object, window, cx| this.drop_object(object, window, cx)))
            })
    }

    fn render_history(&self, query: &str, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let everywhere = self.history_everywhere;
        self.history
            .iter()
            .filter(|e| everywhere || self.history_here(e))
            .filter(|e| query.is_empty() || e.sql.to_lowercase().contains(query))
            .take(200)
            .enumerate()
            .map(|(ix, entry)| {
                let sql = entry.sql.clone();
                // Listing every database's, each says which it ran in.
                let database = entry.database.as_deref().filter(|_| everywhere);
                let database = database.map(|db| format!("{} · ", database_label(db)));
                let first_line = sql.lines().next().unwrap_or_default().to_string();
                v_flex()
                    .id(("history", ix))
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|d| d.bg(cx.theme().list_hover))
                    .child(
                        div()
                            .text_xs()
                            .font_family("Menlo")
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .when(!entry.ok, |d| d.text_color(cx.theme().danger))
                            .child(first_line),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "{}{} · {} ms",
                                database.unwrap_or_default(),
                                ago(now.saturating_sub(entry.at)),
                                entry.elapsed_ms
                            )),
                    )
                    .tooltip({
                        let sql: SharedString = sql.clone().into();
                        move |window, cx| Tooltip::new(sql.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.new_query(&sql, window, cx)
                    }))
                    .into_any_element()
            })
            .collect()
    }

    /// Whether `entry` ran in the database open. One that doesn't say (an
    /// older entry, or a file's) is everywhere.
    fn history_here(&self, entry: &HistoryEntry) -> bool {
        entry.database.as_deref().is_none_or(|db| db == self.config.current_database())
    }

    /// Above History, while it holds queries of other databases on the
    /// server: this database's, or all of them.
    fn render_history_scope(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.sidebar_mode != SidebarMode::History || self.history.iter().all(|e| self.history_here(e)) {
            return None;
        }
        Some(
            div().px_2().pb_1().child(
                TabBar::new("history-scope")
                    .segmented()
                    .xsmall()
                    .w_full()
                    .child(Tab::new().flex_1().label("This Database"))
                    .child(Tab::new().flex_1().label("All Databases"))
                    .selected_index(self.history_everywhere as usize)
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        this.history_everywhere = *ix == 1;
                        cx.notify();
                    })),
            ),
        )
    }

    fn render_favorites(&self, query: &str, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.favorites
            .iter()
            .filter(|f| {
                query.is_empty()
                    || f.name.to_lowercase().contains(query)
                    || f.sql.to_lowercase().contains(query)
            })
            .cloned()
            .enumerate()
            .map(|(ix, favorite)| {
                let id = favorite.id;
                let sql = favorite.sql.clone();
                h_flex()
                    .id(("favorite", ix))
                    .px_2()
                    .h(px(28.))
                    .gap_2()
                    .rounded(px(4.))
                    .text_sm()
                    .cursor_pointer()
                    .hover(|d| d.bg(cx.theme().list_hover))
                    .child(
                        Icon::new(IconName::StarFill)
                            .small()
                            .text_color(cx.theme().yellow),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(favorite.name.clone()),
                    )
                    .child(
                        Button::new(("delete-favorite", ix))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Trash)
                            .tooltip("Delete saved query")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                AppState::store(cx).delete_favorite(id).ok();
                                this.load_saved(cx);
                            })),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.new_query(&sql, window, cx)
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value().to_lowercase();
        // The tree of items draws only the lines in view (see
        // `render_tree`); history and favorites are short lists.
        let items = match self.sidebar_mode {
            SidebarMode::Items => None,
            SidebarMode::History => Some(self.render_history(&query, cx)),
            SidebarMode::Favorites => Some(self.render_favorites(&query, cx)),
        };
        let empty = items.as_ref().is_some_and(Vec::is_empty).then(|| match self.sidebar_mode {
            SidebarMode::History if !query.is_empty() => "No queries match",
            SidebarMode::History if !self.history.is_empty() => "No queries run in this database yet",
            SidebarMode::History => "Queries you run appear here",
            _ => super::system::pick("Save a query with ⌘⇧S", "Save a query with Ctrl+D"),
        });
        let mode_ix = match self.sidebar_mode {
            SidebarMode::Items => 0,
            SidebarMode::History => 1,
            SidebarMode::Favorites => 2,
        };

        v_flex()
            .size_full()
            .bg(cx.theme().sidebar)
            .child(
                div().p_2().pb_1().child(
                    TabBar::new("sidebar-mode")
                        .segmented()
                        .small()
                        // The three share the sidebar's width, labels centred.
                        .w_full()
                        .child(Tab::new().flex_1().label("Items"))
                        .child(Tab::new().flex_1().label("History"))
                        .child(Tab::new().flex_1().label("Favorites"))
                        .selected_index(mode_ix)
                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                            this.sidebar_mode = match ix {
                                1 => SidebarMode::History,
                                2 => SidebarMode::Favorites,
                                _ => SidebarMode::Items,
                            };
                            cx.notify();
                        })),
                ),
            )
            .child(
                h_flex()
                    .px_2()
                    .pb_1()
                    .gap_1()
                    .child(
                        div().flex_1().child(
                            Input::new(&self.search)
                                .small()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small().text_color(cx.theme().muted_foreground)),
                        ),
                    )
                    .child(
                        Button::new("new-table")
                            .ghost()
                            .small()
                            .icon(IconName::Grid2x2Plus)
                            .tooltip_with_action("New table", &NewTable, Some("Workspace"))
                            .on_click(cx.listener(|this, _, window, cx| this.new_table(window, cx))),
                    ),
            )
            .children(self.render_history_scope(cx))
            .child(match items {
                None => self.render_tree(self.item_rows(&query), cx),
                Some(items) => v_flex()
                    .id("sidebar-items")
                    .flex_1()
                    .px_1()
                    .pb_2()
                    .overflow_y_scroll()
                    .children(items)
                    .when_some(empty, |d, text| d.child(quiet_note(text, cx)))
                    .into_any_element(),
            })
    }

    /// The tree of items, as lines. Only those in view are drawn, so a
    /// database with thousands of tables scrolls and repaints as fast as
    /// one with ten.
    fn render_tree(&self, rows: Vec<ItemRow>, cx: &mut Context<Self>) -> AnyElement {
        let error = self.tables_error.clone().map(|err| div().p_2().text_xs().text_color(cx.theme().danger).child(err));
        if rows.is_empty() {
            let empty = error.is_none().then(|| quiet_note("No tables", cx));
            return v_flex().flex_1().px_1().children(error).children(empty).into_any_element();
        }
        let count = rows.len();
        let lines = cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
            let active = match this.tabs.get(this.active) {
                Some(TabItem::Table(tab)) => Some(tab.read(cx).table.clone()),
                _ => None,
            };
            rows[range].iter().map(|row| this.render_item_row(row, active.as_ref(), cx)).collect::<Vec<_>>()
        });
        v_flex()
            .flex_1()
            .min_h_0()
            .child(uniform_list("sidebar-items", count, lines).flex_1().px_1().pb_2())
            .children(error)
            .into_any_element()
    }

    /// The right panel: what the active tab has selected, field by field.
    fn render_inspector(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let body = match self.tabs.get(self.active) {
            Some(TabItem::Table(tab)) => tab.update(cx, |tab, cx| tab.render_inspector(window, cx)),
            Some(TabItem::Query(tab)) => tab.update(cx, |tab, cx| tab.render_inspector(window, cx)),
            Some(TabItem::Diagram(tab)) => tab.read(cx).render_inspector(cx),
            Some(TabItem::Migrate(_)) | Some(TabItem::Metrics(_)) | Some(TabItem::Processes(_)) | Some(TabItem::Users(_)) | None => div()
                .pt_8()
                .text_sm()
                .text_center()
                .text_color(cx.theme().muted_foreground)
                .child("Open a table to see its details.")
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .bg(cx.theme().sidebar)
            .child(
                TabBar::new("inspector-tabs")
                    .child(Tab::new().label("Details"))
                    .child(Tab::new().label("Assistant"))
                    .selected_index(if self.show_assistant { 1 } else { 0 })
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        this.show_assistant = *ix == 1;
                        if this.show_assistant {
                            this.assistant.update(cx, |assistant, cx| assistant.focus_input(window, cx));
                        }
                        cx.notify();
                    })),
            )
            .map(|panel| {
                if self.show_assistant {
                    panel.child(self.assistant.clone())
                } else {
                    panel.child(div().id("inspector-body").flex_1().overflow_y_scroll().p_3().child(body))
                }
            })
            .into_any_element()
    }

    fn render_main(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        if self.tabs.is_empty() {
            let databases = !self.config.driver.is_file_based();
            let diagram = self.config.driver.has_foreign_keys();
            return super::empty::render(&self.focus_handle, databases, diagram, window, cx);
        }

        // As in Zed: a tab shows its close button when active or hovered;
        // a table with uncommitted edits shows a dot there instead, and the
        // preview tab's title is in italics.
        let preview = self.preview_ix(cx);
        let tabs = self.tabs.iter().enumerate().map(|(ix, tab)| {
            let group = SharedString::from(format!("tab-{ix}"));
            let dirty = tab.changes(cx) > 0 || matches!(tab, TabItem::Query(q) if q.read(cx).unsaved());
            let shown = ix == self.active && !dirty;
            let close = Button::new(("close-tab", ix))
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .tooltip("Close tab")
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_tab(ix, window, cx);
                }));
            // A short line parts two inactive tabs; the active one has its
            // own borders. The tab styles its own (transparent) border and
            // clips what passes it, so the line is drawn on that border, from
            // the suffix, which sits flush against it.
            let parted = ix != self.active && ix + 1 != self.active && ix + 1 < self.tabs.len();
            Tab::new()
                .group(group.clone())
                .when(preview == Some(ix), |tab| tab.italic())
                .label(tab.title(cx))
                .prefix(Icon::new(tab.icon(cx)).small().ml_2())
                .suffix(
                    div()
                        .relative()
                        .size(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(dirty, |d| {
                            d.child(
                                div()
                                    .absolute()
                                    .size(px(7.))
                                    .rounded_full()
                                    .bg(cx.theme().muted_foreground)
                                    .group_hover(group.clone(), |s| s.invisible()),
                            )
                        })
                        .child(
                            div()
                                .when(!shown, |d| d.invisible())
                                .group_hover(group, |s| s.visible())
                                .child(close),
                        )
                        .when(parted, |d| {
                            d.child(
                                div()
                                    .absolute()
                                    .top(px(2.))
                                    .right(px(-1.))
                                    .w(px(1.))
                                    .h(px(16.))
                                    .bg(cx.theme().border),
                            )
                        }),
                )
        });

        let content: AnyElement = match &self.tabs[self.active] {
            TabItem::Table(tab) => tab.clone().into_any_element(),
            TabItem::Query(tab) => tab.clone().into_any_element(),
            TabItem::Diagram(tab) => tab.clone().into_any_element(),
            TabItem::Migrate(tab) => tab.clone().into_any_element(),
            TabItem::Metrics(tab) => tab.clone().into_any_element(),
            TabItem::Processes(tab) => tab.clone().into_any_element(),
            TabItem::Users(tab) => tab.clone().into_any_element(),
        };

        // A right-clicked tab's menu, as in editors and browsers.
        let renames: Vec<bool> =
            self.tabs.iter().map(|tab| matches!(tab, TabItem::Query(q) if q.read(cx).path.is_none())).collect();
        let weak = cx.entity().downgrade();
        let tab_menu = move |ix: usize, menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            let item = |label: &'static str, act: fn(&mut Self, usize, &mut Window, &mut Context<Self>)| {
                let weak = weak.clone();
                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    weak.update(cx, |this, cx| act(this, ix, window, cx)).ok();
                })
            };
            menu.when(renames.get(ix) == Some(&true), |menu| {
                menu.item(item("Rename…", |this, ix, window, cx| this.rename_tab(ix, window, cx))).separator()
            })
            .item(item("Close", |this, ix, window, cx| this.close_tab(ix, window, cx)))
            .item(
                item("Close Others", |this, ix, window, cx| this.close_tabs(Some(ix), window, cx))
                    .disabled(renames.len() < 2),
            )
            .item(item("Close All", |this, _, window, cx| this.close_tabs(None, window, cx)))
        };

        v_flex()
            .size_full()
            .child(
                TabBar::new("tabs")
                    .children(tabs)
                    .selected_index(self.active)
                    .context_menu(tab_menu)
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        this.activate(*ix, window, cx)
                    })),
            )
            .child(div().flex_1().overflow_hidden().child(content))
            .into_any_element()
    }
}

/// A database's name as shown: Redis numbers its databases, `DB 1`.
fn database_label(name: &str) -> String {
    match name.parse::<u32>() {
        Ok(n) => format!("DB {n}"),
        Err(_) => name.to_string(),
    }
}

fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86400 => format!("{} h ago", seconds / 3600),
        _ => format!("{} d ago", seconds / 86400),
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Workspace {
    /// A debug `TM_DEV` step (see [`super::dev`]): `open:TABLE`, `structure`,
    /// `query:SQL`, `console`, `sort:COLUMN_INDEX`, `backup`, `newtable`.
    /// Where a scripted action starts: the open tab, else the workspace.
    pub(super) fn dev_focus(&self, cx: &App) -> FocusHandle {
        match self.tabs.get(self.active) {
            Some(tab) => tab.focus_handle(cx),
            None => self.focus_handle.clone(),
        }
    }

    pub(super) fn run_dev_step(&mut self, step: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (verb, arg) = step.split_once(':').unwrap_or((step, ""));
        match verb {
            // `open:NAME`: a table or view, else a function, procedure or
            // sequence (by name or `schema.name`), as a click in the sidebar.
            "open" => {
                if let Some(table) = self.tables.iter().find(|t| t.name == arg).cloned() {
                    self.open_table(table, window, cx);
                } else if let Some(object) =
                    self.objects.iter().find(|o| o.name == arg || o.display_name() == arg).cloned()
                {
                    self.open_object(object, window, cx);
                }
            }
            // `structure`, or `structure:SECTION` (`info`, `ddl`, `indexes`…).
            "structure" => {
                if let Some(TabItem::Table(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| tab.show_section(arg, cx));
                }
            }
            "query" => {
                self.new_query(arg, window, cx);
                if let Some(TabItem::Query(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| tab.run(true, window, cx));
                }
            }
            // `sql:TEXT`: a query tab holding TEXT (`\n` for newlines), not run.
            "sql" => self.new_query(&arg.replace("\\n", "\n"), window, cx),
            // `open-sql:PATH`: a `.sql` file in a query tab, without the panel.
            "open-sql" => self.open_sql_file(arg.into(), window, cx),
            "console" => self.show_console = true,
            // `use:NAME`: switch to the server's database NAME, as ⌘K does.
            "use" => self.switch_database(arg.to_string(), window, cx),
            "panel" => self.show_inspector = true,
            "assistant" => self.toggle_assistant(window, cx),
            // `diagram`, or `diagram:TABLE` to show one table in it.
            // `migrate[:TARGET]`: the migration tab, into the saved
            // PostgreSQL connection named TARGET; then `migrate-check`,
            // `migrate-run`, `migrate-view:tables|issues|log|sql` and
            // `migrate-expand:TABLE`.
            "processes" => self.open_processes(window, cx),
            "users" => self.open_users(window, cx),
            "export-tables" => self.export_tables(None, window, cx),
            // `export-tables-to:FOLDER`: every table, as CSV, without the
            // dialog or the folder prompt.
            "export-tables-to" => {
                let tables = self.tables.clone();
                export::export_tables_to(self.db.clone(), tables, tm_export::Format::Csv, arg.into(), window, cx);
            }
            // `metrics`; `metrics-add:KIND|SQL` adds an object (KIND as
            // Add names it: table, scoreboard, bar, line, pie, input…);
            // `metrics-link:FROM,TO` links two by id; `metrics-import:PATH`
            // adds the board in the file; `metrics-run:ID,PATH` has exporter
            // ID save to PATH, or importer ID load it.
            "metrics" => self.open_metrics(window, cx),
            "metrics-add" | "metrics-link" | "metrics-import" | "metrics-run" => {
                if let Some(TabItem::Metrics(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| match verb {
                        "metrics-add" => {
                            let (kind, sql) = arg.split_once('|').unwrap_or((arg, ""));
                            tab.dev_add(kind, sql, window, cx);
                        }
                        "metrics-import" => tab.import_from(std::path::Path::new(arg), window, cx),
                        "metrics-run" => {
                            if let Some((id, path)) = arg.split_once(',')
                                && let Ok(id) = id.trim().parse()
                            {
                                tab.dev_run(id, path.into(), window, cx);
                            }
                        }
                        _ => {
                            let mut ids = arg.split(',').filter_map(|n| n.trim().parse().ok());
                            if let (Some(from), Some(to)) = (ids.next(), ids.next()) {
                                tab.dev_link(from, to, cx);
                            }
                        }
                    });
                }
            }
            "migrate" => {
                self.open_migrate(window, cx);
                if let Some(TabItem::Migrate(tab)) = self.tabs.get(self.active).filter(|_| !arg.is_empty()) {
                    tab.update(cx, |tab, cx| tab.choose_target_named(arg, cx));
                }
            }
            // `compare:NAME[/DATABASE]`: Compare Structure with the saved
            // connection NAME, at DATABASE, compared right away.
            "compare" => {
                let view = self.compare_structure(window, cx);
                if !arg.is_empty() {
                    let (name, database) = arg.split_once('/').unwrap_or((arg, ""));
                    view.update(cx, |view, cx| view.compare_with(name, database, window, cx));
                }
            }
            "migrate-check" | "migrate-run" | "migrate-view" | "migrate-expand" => {
                if let Some(TabItem::Migrate(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| match verb {
                        "migrate-check" => tab.start(false, false, window, cx),
                        "migrate-run" => tab.start(true, false, window, cx),
                        "migrate-view" => tab.show_view(arg, cx),
                        _ => tab.expand(arg, cx),
                    });
                }
            }
            // `ask-table[:TABLE]`: the assistant asked about TABLE, or the
            // table tab shown with its filter.
            "ask-table" => match (arg.is_empty(), self.tabs.get(self.active)) {
                (true, Some(TabItem::Table(tab))) => {
                    let (table, condition) = {
                        let tab = tab.read(cx);
                        (tab.table.clone(), tab.condition(cx))
                    };
                    self.ask_about_table(table, condition, window, cx);
                }
                _ => {
                    if let Some(table) = self.tables.iter().find(|t| t.name == arg || t.display_name() == arg).cloned() {
                        self.ask_about_table(table, None, window, cx);
                    }
                }
            },
            // `diagram-export:PATH`: the diagram shown, saved as .png or .svg.
            "diagram-export" => {
                if let Some(TabItem::Diagram(tab)) = self.tabs.get(self.active) {
                    let path = std::path::PathBuf::from(arg);
                    let picture = super::diagram::Picture::of(&path);
                    tab.update(cx, |tab, cx| tab.export_to(picture, path, window, cx));
                }
            }
            "diagram" => {
                let table = (!arg.is_empty())
                    .then(|| self.tables.iter().find(|t| t.name == arg || t.display_name() == arg).cloned())
                    .flatten();
                self.open_diagram(table, window, cx);
            }
            // `ask:TEXT`: a message to the assistant, as typed.
            "ask" => {
                self.show_inspector = true;
                self.show_assistant = true;
                self.assistant.update(cx, |assistant, cx| assistant.type_and_send(arg, window, cx));
            }
            "find" => self.quick_open(window, cx),
            // `fold:schema:NAME` or `fold:kind:SCHEMA:Tables`.
            "fold" => self.toggle_fold(arg, cx),
            // `edit:ROW,COLUMN,TEXT`: a pending edit in the table shown.
            "edit" => {
                let mut parts = arg.splitn(3, ',');
                let (Some(Ok(row)), Some(Ok(col)), Some(text)) =
                    (parts.next().map(str::parse), parts.next().map(str::parse), parts.next())
                else {
                    return;
                };
                match self.tabs.get(self.active) {
                    Some(TabItem::Table(tab)) => tab.update(cx, |tab, cx| tab.set_text(row, col, text.to_string(), cx)),
                    Some(TabItem::Query(tab)) => tab.update(cx, |tab, cx| tab.set_text(row, col, text.to_string(), cx)),
                    _ => {}
                }
            }
            // `paste:TEXT`: ⌘V of TEXT, with `\t` and `\n` for tabs and
            // newlines, without the clipboard.
            "paste" => {
                let text = arg.replace("\\t", "\t").replace("\\n", "\n");
                if let Some(TabItem::Table(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| tab.paste_text(&text, window, cx));
                }
            }
            // `export:EXTENSION,all|page,PATH`: the export dialog's Save,
            // without the dialogs.
            "export" => {
                let mut parts = arg.splitn(3, ',');
                let (Some(extension), Some(scope), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
                    return;
                };
                let Some(format) = tm_export::Format::ALL.into_iter().find(|f| f.extension() == extension) else {
                    return;
                };
                if let Some(TabItem::Table(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| tab.export_to(format, scope == "all", path.into(), window, cx));
                }
            }
            // `import:PATH`: the CSV import dialog for a file, without the
            // file prompt.
            "import" => {
                if let Some(TabItem::Table(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| tab.import_file(arg.into(), window, cx));
                }
            }
            // `drop:TABLE` and `truncate:TABLE`, from the sidebar's menu.
            "drop" | "truncate" => {
                if let Some(table) = self.tables.iter().find(|t| t.name == arg).cloned() {
                    self.destroy(table, verb == "drop", window, cx);
                }
            }
            // `follow:ROW,COLUMN`: the arrow in a foreign-key cell.
            "follow" => {
                let Some((Ok(row), Ok(col))) = arg.split_once(',').map(|(r, c)| (r.parse(), c.parse())) else {
                    return;
                };
                if let Some(TabItem::Table(tab)) = self.tabs.get(self.active) {
                    tab.update(cx, |tab, cx| tab.follow(row, col, window, cx));
                }
            }
            "select" => {
                let Ok(row) = arg.parse() else { return };
                match self.tabs.get(self.active) {
                    Some(TabItem::Table(tab)) => tab.update(cx, |tab, cx| tab.select_row(row, cx)),
                    Some(TabItem::Query(tab)) => tab.update(cx, |tab, cx| tab.select_row(row, cx)),
                    _ => {}
                }
            }
            "backup" => self.backup(None, window, cx),
            // `backup-to:PATH` and `restore:PATH`: the whole database, with
            // the backup dialog's defaults, and without the file prompts.
            "backup-to" => {
                backup::backup_to(self.config.clone(), self.db.clone(), self.tables.clone(), arg.into(), window, cx)
            }
            "restore" => self.restore_from(Some(arg.into()), window, cx),
            "newtable" => self.new_table(window, cx),
            // `mark:drop,NAME` or `mark:empty,NAME`: the sidebar's Drop
            // Table or Truncate on table NAME.
            "mark" => {
                let (how, name) = arg.split_once(',').unwrap_or(("", arg));
                if let Some(table) = self.tables.iter().find(|t| t.name == name).cloned() {
                    self.destroy(table, how == "drop", window, cx);
                }
            }
            // The toolbar's Preview, Discard and Commit.
            "preview-all" => self.preview_all(window, cx),
            "discard-all" => self.discard_all(window, cx),
            "commit-all" => self.commit_all(window, cx),
            "sort" => {
                if let (Some(TabItem::Table(tab)), Ok(col)) = (self.tabs.get(self.active), arg.parse()) {
                    tab.update(cx, |tab, cx| tab.sort(Some((col, false)), window, cx));
                }
            }
            _ => {}
        }
        cx.notify();
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &NewQuery, window, cx| this.new_query("", window, cx)))
            .on_action(cx.listener(|this, _: &OpenSqlFile, window, cx| this.open_sql_files(window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                let ix = this.active;
                this.close_tab(ix, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Reload, window, cx| this.reload(window, cx)))
            .on_action(cx.listener(|this, _: &QuickOpen, window, cx| this.quick_open(window, cx)))
            .on_action(cx.listener(|this, _: &SwitchDatabase, window, cx| this.database_picker(window, cx)))
            .on_action(cx.listener(|this, _: &NewTable, window, cx| this.new_table(window, cx)))
            .on_action(cx.listener(|this, _: &NewFunction, window, cx| {
                this.new_object_here(ObjectKind::Function, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NewProcedure, window, cx| {
                this.new_object_here(ObjectKind::Procedure, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NewSequence, window, cx| {
                this.new_object_here(ObjectKind::Sequence, window, cx)
            }))
            .on_action(cx.listener(|this, _: &BackupDatabase, window, cx| this.backup(None, window, cx)))
            .on_action(cx.listener(|this, _: &RestoreDatabase, window, cx| this.restore(window, cx)))
            // Every pending change, together: rows, results, structure and
            // the tables marked.
            .on_action(cx.listener(|this, _: &Commit, window, cx| this.commit_all(window, cx)))
            .on_action(cx.listener(|this, _: &Discard, window, cx| this.discard_all(window, cx)))
            .on_action(cx.listener(|this, _: &PreviewChanges, window, cx| this.preview_all(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleConsole, _, cx| {
                this.show_console = !this.show_console;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleInspector, _, cx| this.toggle_details(cx)))
            .on_action(cx.listener(|this, _: &ToggleAssistant, window, cx| this.toggle_assistant(window, cx)))
            .on_action(cx.listener(|this, _: &ShowDiagram, window, cx| this.open_diagram(None, window, cx)))
            .on_action(cx.listener(|this, _: &ShowMetrics, window, cx| this.open_metrics(window, cx)))
            .on_action(cx.listener(|this, _: &MigrateToPostgres, window, cx| this.open_migrate(window, cx)))
            .on_action(cx.listener(|this, _: &CompareStructure, window, cx| {
                this.compare_structure(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowProcesses, window, cx| this.open_processes(window, cx)))
            .on_action(cx.listener(|this, _: &ShowUsers, window, cx| this.open_users(window, cx)))
            .on_action(cx.listener(|this, _: &ExportTables, window, cx| this.export_tables(None, window, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar_visible = !this.sidebar_visible;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                if !this.tabs.is_empty() {
                    let ix = (this.active + 1) % this.tabs.len();
                    this.activate(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                if !this.tabs.is_empty() {
                    let ix = (this.active + this.tabs.len() - 1) % this.tabs.len();
                    this.activate(ix, window, cx);
                }
            }))
            .child(self.render_toolbar(window, cx))
            .children(self.sessions.clone())
            .child(
                div().flex_1().overflow_hidden().child(
                    // The sidebar, console and right panel keep their size:
                    // opening one takes room from the middle, not the others.
                    h_resizable("workspace-split")
                        .child(
                            resizable_panel()
                                .size(px(250.))
                                .size_range(px(160.)..px(480.))
                                .fixed()
                                .visible(self.sidebar_visible)
                                .child(self.render_sidebar(cx)),
                        )
                        .child(resizable_panel().child(
                            v_resizable("main-console")
                                .child(resizable_panel().child(self.render_main(window, cx)))
                                .child(
                                    resizable_panel()
                                        .size(px(200.))
                                        .size_range(px(80.)..px(600.))
                                        .fixed()
                                        .visible(self.show_console)
                                        .child(super::grid::cached(self.console_panel.clone())),
                                ),
                        ))
                        .child(
                            resizable_panel()
                                .size(px(300.))
                                .size_range(px(220.)..px(600.))
                                .fixed()
                                .visible(self.show_inspector)
                                .child(match self.show_inspector {
                                    true => self.render_inspector(window, cx),
                                    false => div().into_any_element(),
                                }),
                        ),
                ),
            )
    }
}

/// The sidebar folds remembered for `config`'s database.
fn folds(config: &ConnectionConfig, cx: &App) -> std::collections::HashSet<String> {
    let place = UiState::place(config.id, config.current_database());
    let state = AppState::store(cx).ui_state();
    state.sidebar_folds.get(&place).map(|keys| keys.iter().cloned().collect()).unwrap_or_default()
}

/// The least time the busy indicator shows for one request.
const MIN_BUSY: std::time::Duration = std::time::Duration::from_millis(450);

/// How far each level of the sidebar's tree sits in.
const INDENT: f32 = 14.;

/// A line of quiet text, where a sidebar list is empty.
fn quiet_note(text: &'static str, cx: &App) -> Div {
    div().p_3().text_xs().text_color(cx.theme().muted_foreground).child(text)
}

/// One line of the sidebar's tree. All are as tall, so the tree draws only
/// the lines in view, however many tables the database has.
#[derive(Clone, Debug, PartialEq)]
enum ItemRow {
    /// A schema, when there are several, with how many tables it holds.
    Schema { name: String, count: usize, open: bool },
    /// Said under an open schema that holds nothing.
    EmptySchema,
    /// Tables, Views, Functions… with how many.
    Section { key: String, label: &'static str, count: usize, level: usize, open: bool },
    /// A table or view, by its index in the workspace's list.
    Table { ix: usize, level: usize },
    /// A function, procedure or sequence, by its index.
    Object { ix: usize, level: usize },
}

/// The sidebar's tree as lines: each schema (when there are several), then
/// its tables, views, functions, procedures and sequences. Every level
/// folds (`is_open` says whether a fold is open, given how it starts); a
/// search shows all it kept, folded or not. `tables` and `objects` are
/// those a search kept, with their indexes. One pass over them, however
/// many schemas there are.
fn item_rows<'a>(
    tables: &[(usize, &'a TableInfo)],
    objects: &[(usize, &'a ObjectInfo)],
    schemas: &'a [String],
    unnamed: &'a str,
    searching: bool,
    is_open: impl Fn(&str, bool) -> bool,
) -> Vec<ItemRow> {
    // What a schema holds, as positions in `tables` and `objects`.
    #[derive(Default)]
    struct Held {
        tables: Vec<usize>,
        objects: Vec<usize>,
    }
    // Tables in the default schema may come without its name.
    let schema_of = |schema: &'a Option<String>| schema.as_deref().unwrap_or(unnamed);
    // Every schema the database has, empty ones too, as TablePlus lists
    // them (a search shows only those with a match); then any only seen on
    // what they hold.
    let mut order: Vec<&str> = Vec::new();
    let mut held: std::collections::HashMap<&str, Held> = std::collections::HashMap::new();
    for name in schemas.iter().filter(|_| !searching) {
        held.entry(name.as_str()).or_insert_with(|| {
            order.push(name);
            Held::default()
        });
    }
    for (at, (_, table)) in tables.iter().enumerate() {
        let name = schema_of(&table.schema);
        held.entry(name).or_insert_with(|| {
            order.push(name);
            Held::default()
        })
        .tables
        .push(at);
    }
    for (at, (_, object)) in objects.iter().enumerate() {
        let name = schema_of(&object.schema);
        held.entry(name).or_insert_with(|| {
            order.push(name);
            Held::default()
        })
        .objects
        .push(at);
    }
    let holds = |name: &&str| held.get(name).is_some_and(|h| !h.tables.is_empty() || !h.objects.is_empty());
    // The schema open at first: `public` unless it's empty, else the first
    // that holds something.
    let main = order
        .iter()
        .find(|s| **s == "public" && holds(s))
        .or_else(|| order.iter().find(|s| holds(s)))
        .or(order.first())
        .copied();
    let nested = order.len() > 1;
    // A section's header, then (when open) its lines.
    let section = |rows: &mut Vec<ItemRow>, ixs: Vec<usize>, schema: &str, label: &'static str, level: usize,
                   starts_open: bool, line: fn(usize, usize) -> ItemRow| {
        if ixs.is_empty() {
            return;
        }
        let key = format!("kind:{schema}:{label}");
        let open = searching || is_open(&key, starts_open);
        rows.push(ItemRow::Section { key, label, count: ixs.len(), level, open });
        if open {
            rows.extend(ixs.into_iter().map(|ix| line(ix, level + 1)));
        }
    };
    let mut rows = Vec::new();
    for &name in &order {
        let held = &held[name];
        if nested {
            let open = searching || is_open(&format!("schema:{name}"), main == Some(name));
            rows.push(ItemRow::Schema { name: name.to_string(), count: held.tables.len(), open });
            if !open {
                continue;
            }
            if held.tables.is_empty() && held.objects.is_empty() {
                rows.push(ItemRow::EmptySchema);
                continue;
            }
        }
        let level = nested as usize;
        for (kind, label) in [(TableKind::Table, "Tables"), (TableKind::View, "Views")] {
            let ixs = held.tables.iter().map(|&at| tables[at]).filter(|(_, t)| t.kind == kind).map(|(ix, _)| ix);
            section(&mut rows, ixs.collect(), name, label, level, true, |ix, level| ItemRow::Table { ix, level });
        }
        // Routines are many and rarely wanted: folded at first.
        let kinds = [
            (ObjectKind::Function, "Functions"),
            (ObjectKind::Procedure, "Procedures"),
            (ObjectKind::Sequence, "Sequences"),
            (ObjectKind::Type, "Types"),
        ];
        for (kind, label) in kinds {
            let ixs = held.objects.iter().map(|&at| objects[at]).filter(|(_, o)| o.kind == kind).map(|(ix, _)| ix);
            section(&mut rows, ixs.collect(), name, label, level, false, |ix, level| ItemRow::Object { ix, level });
        }
    }
    rows
}

fn object_icon(kind: ObjectKind) -> IconName {
    match kind {
        ObjectKind::Function => IconName::SquareFunction,
        ObjectKind::Procedure => IconName::Workflow,
        ObjectKind::Sequence => IconName::ListOrdered,
        ObjectKind::Type => IconName::Braces,
    }
}

#[cfg(test)]
mod tests {
    use super::{ItemRow, item_rows};
    use tm_core::{ObjectInfo, ObjectKind, TableInfo, TableKind};

    fn table(schema: Option<&str>, name: &str, kind: TableKind) -> TableInfo {
        TableInfo { schema: schema.map(String::from), name: name.into(), kind }
    }

    /// The rows as short text, one line each, indented by level.
    fn outline(rows: &[ItemRow], tables: &[TableInfo], objects: &[ObjectInfo]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                ItemRow::Schema { name, count, open } => format!("{} {name} {count}", if *open { "v" } else { ">" }),
                ItemRow::EmptySchema => "  (empty)".into(),
                ItemRow::Section { label, count, level, open, .. } => {
                    format!("{}{} {label} {count}", "  ".repeat(*level), if *open { "v" } else { ">" })
                }
                ItemRow::Table { ix, level } => format!("{}{}", "  ".repeat(*level), tables[*ix].name),
                ItemRow::Object { ix, level } => format!("{}{}", "  ".repeat(*level), objects[*ix].name),
            })
            .collect()
    }

    #[test]
    fn groups_by_schema_in_one_tree() {
        let tables = vec![
            table(Some("public"), "users", TableKind::Table),
            table(Some("audit"), "log", TableKind::Table),
            table(Some("public"), "active_users", TableKind::View),
            table(Some("public"), "orders", TableKind::Table),
        ];
        let objects = vec![ObjectInfo {
            schema: Some("public".into()),
            name: "touch".into(),
            kind: ObjectKind::Function,
            signature: "()".into(),
            id: "1".into(),
        }];
        let schemas = vec!["audit".to_string(), "empty".into(), "public".into()];
        let kept: Vec<_> = tables.iter().enumerate().collect();
        let objects_kept: Vec<_> = objects.iter().enumerate().collect();
        // `public` starts open, the rest folded; routines folded.
        let rows = item_rows(&kept, &objects_kept, &schemas, "public", false, |_, open| open);
        assert_eq!(
            outline(&rows, &tables, &objects),
            ["> audit 1", "> empty 0", "v public 3", "  v Tables 2", "    users", "    orders", "  v Views 1",
                "    active_users", "  > Functions 1"]
        );
        // Every fold open: an empty schema says so.
        let rows = item_rows(&kept, &objects_kept, &schemas, "public", false, |_, _| true);
        let first = ["v audit 1", "  v Tables 1", "    log", "v empty 0", "  (empty)"];
        assert_eq!(outline(&rows, &tables, &objects)[..5], first);
        // A search shows only the schemas with a match, all open.
        let found: Vec<_> = tables.iter().enumerate().filter(|(_, t)| t.name.contains("users")).collect();
        let rows = item_rows(&found, &[], &schemas, "public", true, |_, _| false);
        assert_eq!(outline(&rows, &tables, &objects), ["v Tables 1", "  users", "v Views 1", "  active_users"]);
    }

    #[test]
    fn one_schema_is_not_nested() {
        let tables = vec![table(None, "a", TableKind::Table), table(None, "b", TableKind::Table)];
        let kept: Vec<_> = tables.iter().enumerate().collect();
        let rows = item_rows(&kept, &[], &[], "main", false, |_, open| open);
        assert_eq!(outline(&rows, &tables, &[]), ["v Tables 2", "  a", "  b"]);
    }
}
