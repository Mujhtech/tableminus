pub mod actions;
mod agent_setup;
mod appearance;
pub mod agents;
mod assistant;
mod backup;
mod binary;
mod changes;
pub mod chrome;
mod column_editor;
mod compare;
mod completion;
mod connections;
mod console;
mod date_dialog;
mod dev;
mod diagram;
mod disposable;
mod empty;
mod export;
mod filter_bar;
mod foreign_key;
mod grid;
mod guard;
mod import;
mod migrate;
mod name_dialog;
mod index_form;
mod table_options;
mod inspector;
mod json_text;
mod lookup;
pub mod metrics;
mod new_table;
mod params_dialog;
pub mod picker;
mod processes;
mod query_tab;
mod sessions;
pub mod settings;
mod sql_dialog;
pub mod system;
mod tip;
mod toast;
mod users;
mod structure_view;
mod table_tab;
mod workspace;

use gpui_kit::{
    component::{ActiveTheme as _, WindowExt as _, h_flex},
    prelude::FluentBuilder as _,
    *,
};
use toast::{Toast, ToastExt as _};

use connections::{ConnectionsEvent, ConnectionsView};
use workspace::{Workspace, WorkspaceEvent};

use crate::state::AppState;

/// A refresh button's turn: it spins from the click for at least one turn
/// of its icon, so even a quick reload is seen to happen; the caller keeps it
/// spinning while the work runs.
#[derive(Default)]
pub struct Spin(Option<std::time::Instant>);

impl Spin {
    /// The spinner's own speed: one turn.
    const TURN: std::time::Duration = std::time::Duration::from_millis(800);

    pub fn start<T: 'static>(&mut self, cx: &mut Context<T>) {
        self.0 = Some(std::time::Instant::now() + Self::TURN);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Self::TURN).await;
            this.update(cx, |_, cx| cx.notify()).ok();
        })
        .detach();
        cx.notify();
    }

    pub fn turning(&self) -> bool {
        self.0.is_some_and(|until| std::time::Instant::now() < until)
    }
}

/// The default schema's name, for tables that come without one.
pub fn default_schema(dialect: tm_core::Dialect) -> &'static str {
    match dialect {
        tm_core::Dialect::Postgres => "public",
        tm_core::Dialect::SqlServer => "dbo",
        _ => "main",
    }
}

/// "s" after a count other than one.
pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// An error and its causes on one line, as `{:#}` writes them, without a
/// cause whose message the error before it already includes (as many
/// drivers' errors do), which would read twice.
pub fn error_text(err: &anyhow::Error) -> String {
    ErrorReport::new(err).message
}

/// An error as shown: its text, and what the server said where one
/// refused the request.
#[derive(Clone, Debug, Default)]
pub struct ErrorReport {
    /// The error and its causes on one line, a server's part in its own
    /// words: "connecting to MySQL: Access denied for user …", not
    /// "MySqlError { ERROR 1045 (28000): Access denied … }".
    pub message: String,
    /// The server's error, for its codes, detail and hint.
    pub server: Option<tm_core::ServerError>,
}

impl ErrorReport {
    pub fn new(err: &anyhow::Error) -> Self {
        let mut parts: Vec<String> = Vec::new();
        let mut server = None;
        for cause in err.chain() {
            // It says all its causes would.
            if let Some(said) = tm_connect::server_error(cause) {
                parts.push(said.message.clone());
                server = Some(said);
                break;
            }
            // Some drivers write their own errors oddly: "DriverError { … }".
            let text = tm_connect::plain_error(cause).unwrap_or_else(|| cause.to_string());
            if !parts.last().is_some_and(|last| last.contains(&text)) {
                parts.push(text);
            }
        }
        Self { message: parts.join(": "), server }
    }

    /// The codes the server gave: "Error 1146 · SQLSTATE 42S02".
    pub fn codes(&self) -> Option<String> {
        self.server.as_ref()?.codes()
    }

    /// All of it, for copying or asking about: with the codes, detail and
    /// hint.
    pub fn full_text(&self) -> String {
        match &self.server {
            Some(server) => tm_core::ServerError { message: self.message.clone(), ..server.clone() }.full_text(),
            None => self.message.clone(),
        }
    }
}

/// An error for the console's list: all it says, on as few lines.
pub fn console_error_text(err: &anyhow::Error) -> String {
    ErrorReport::new(err).full_text()
}

thread_local! {
    /// Every main window, with its view.
    static VIEWS: std::cell::RefCell<Vec<(AnyWindowHandle, WeakEntity<AppView>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The main windows open, each with its view. (A window's root is
/// gpui-kit's, around the view: it doesn't downcast to one.)
fn views() -> Vec<(AnyWindowHandle, Entity<AppView>)> {
    VIEWS.with(|views| {
        let mut views = views.borrow_mut();
        views.retain(|(_, view)| view.upgrade().is_some());
        views.iter().filter_map(|(window, view)| Some((*window, view.upgrade()?))).collect()
    })
}

/// Keep the connections open in each window, to open again at the next
/// launch (Preferences → General).
pub fn remember_open(cx: &mut App) {
    let windows: Vec<Vec<tm_core::ConnectionConfig>> = views()
        .into_iter()
        .map(|(_, view)| {
            view.read(cx)
                .sessions
                .iter()
                .map(|session| {
                    let mut config = session.workspace.read(cx).config().clone();
                    config.password.clear();
                    config
                })
                .collect::<Vec<_>>()
        })
        .filter(|sessions| !sessions.is_empty())
        .collect();
    let store = AppState::store(cx);
    let mut state = store.ui_state();
    if state.reopen != windows {
        state.reopen = windows;
        store.save_ui_state(&state).ok();
    }
}

/// The connections to open again at launch, a list per window: none when
/// Preferences say not to, or in a scripted debug run (unless `TM_RESTORE`).
pub fn to_reopen(cx: &App) -> Vec<Vec<tm_core::ConnectionConfig>> {
    let scripted = dev::script().is_some() && std::env::var_os("TM_RESTORE").is_none();
    if scripted || !AppState::settings(cx).reopen_at_startup {
        return Vec::new();
    }
    let mut reopen = AppState::store(cx).ui_state().reopen;
    // A disposable database removed since isn't there to open.
    let saved: std::collections::HashSet<u64> = AppState::store(cx).connection_list().iter().map(|c| c.id).collect();
    for window in &mut reopen {
        window.retain(|config| tm_disposable::container_of(config).is_none() || saved.contains(&config.id));
    }
    reopen.retain(|window| !window.is_empty());
    reopen
}

/// Tell each window showing one of `gone`, disposable databases (id, name)
/// whose containers were removed, that it's gone, with a way to close it.
pub fn databases_removed(gone: &[(u64, String)], cx: &mut App) {
    // Once no window is being updated, so every one can be.
    let gone = gone.to_vec();
    cx.defer(move |cx| {
        for (handle, view) in views() {
            handle.update(cx, |_, window, cx| view.update(cx, |view, cx| view.databases_removed(&gone, window, cx))).ok();
        }
    });
}

/// Quit, after asking when changes are pending: the first window with some
/// comes forward to ask, and says what every window would lose.
/// Say TableMinus `version` is out, in the main window in front (else the
/// first), with the way to Preferences → About to get it.
pub fn tell_update(version: &str, cx: &mut App) {
    let windows = views();
    let active = cx.active_window();
    let Some((handle, _)) = windows.iter().find(|(handle, _)| Some(*handle) == active).or(windows.first()).cloned() else {
        return;
    };
    let text = format!("TableMinus {version} is available");
    handle
        .update(cx, |_, window, cx| {
            let note = Toast::info(text).action("Update…", |window, cx| window.dispatch_action(Box::new(crate::About), cx));
            window.push_toast(note, cx);
        })
        .ok();
}

pub fn quit(cx: &mut App) {
    // Once no view is being updated, as every window's is read.
    cx.defer(ask_or_quit);
}

fn ask_or_quit(cx: &mut App) {
    let windows = views();
    if windows.iter().any(|(_, view)| view.read(cx).asking) {
        return;
    }
    let pending: Vec<(String, usize)> = windows.iter().flat_map(|(_, view)| view.read(cx).pending(cx)).collect();
    let Some((handle, view)) = windows.into_iter().find(|(_, view)| !view.read(cx).pending(cx).is_empty()) else {
        return cx.quit();
    };
    handle
        .update(cx, |_, window, cx| {
            window.activate_window();
            view.update(cx, |view, cx| {
                view.ask_to_lose(pending, "Quit TableMinus?", "Quit", window, cx, |_, cx| cx.quit());
            });
        })
        .ok();
}

/// What a dialog says is lost: the changes `pending`, by connection.
fn lost_text(pending: &[(String, usize)]) -> String {
    match pending {
        [(name, count)] => format!("{count} pending change{} in {name} will be lost.", plural(*count)),
        _ => {
            let total: usize = pending.iter().map(|(_, count)| count).sum();
            let each: Vec<String> = pending.iter().map(|(name, count)| format!("{count} in {name}")).collect();
            format!("{total} pending changes will be lost: {}.", each.join(", "))
        }
    }
}

/// One open connection: its workspace and what it reports.
struct Session {
    workspace: Entity<Workspace>,
    /// What agents know the connection by (see [`crate::agents::opened`]).
    agent_token: u64,
    _subscriptions: Vec<Subscription>,
}

/// The window's root: the connections open in it, a tab each, and the
/// connections screen, shown when none is open or while another is chosen.
pub struct AppView {
    sessions: Vec<Session>,
    active: usize,
    /// The connections screen, while it shows.
    connections: Option<Entity<ConnectionsView>>,
    _connections: Option<Subscription>,
    /// The open connection the connections screen edits: connecting from
    /// there goes on in it, with its tabs.
    editing: Option<WeakEntity<Workspace>>,
    /// The open connections as tabs, shown under each workspace's toolbar.
    tabs: Entity<sessions::SessionTabs>,
    _tabs: Subscription,
    /// Follow the system's light / dark setting.
    _appearance: Subscription,
    /// Asking whether to lose the changes pending in it, to close it or to
    /// quit: one question at a time.
    asking: bool,
    /// Told to close all the same: it does, without asking again.
    close_anyway: bool,
    /// The menus, in the window: on Linux and Windows, which have no menu
    /// bar of the system's to put them in.
    menu_bar: Option<Entity<gpui_kit::component::menu::AppMenuBar>>,
    /// The menu bar's bare part moves the window where the app draws its
    /// frame.
    drag: chrome::WindowDrag,
}

impl AppView {
    /// The `first` window takes the launch's arguments: `tableminus
    /// path/to/file.sqlite` opens the file straight away, and a debug
    /// script runs there. Later windows (⌘N) start on the connections.
    pub fn new(
        first: bool,
        reopen: Vec<tm_core::ConnectionConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        VIEWS.with(|views| views.borrow_mut().push((window.window_handle(), cx.weak_entity())));
        // Closing the window loses what's pending in its connections: it
        // asks first.
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.should_close(window, cx)).unwrap_or(true)
        });
        let tabs = cx.new(|_| sessions::SessionTabs::default());
        let tabs_events = cx.subscribe_in(&tabs, window, |this, _, event: &sessions::SessionTabsEvent, window, cx| {
            match event {
                sessions::SessionTabsEvent::Select(ix) => this.activate(*ix, window, cx),
                sessions::SessionTabsEvent::Close(ix) => this.close_session(*ix, window, cx),
                sessions::SessionTabsEvent::CloseOthers(ix) => this.close_sessions(Some(*ix), window, cx),
                sessions::SessionTabsEvent::CloseAll => this.close_sessions(None, window, cx),
                sessions::SessionTabsEvent::Add => this.open_another(window, cx),
            }
        });
        let mut this = Self {
            sessions: Vec::new(),
            active: 0,
            connections: None,
            _connections: None,
            editing: None,
            tabs,
            _tabs: tabs_events,
            _appearance: cx.observe_window_appearance(window, |_, window, cx| {
                crate::state::apply_appearance(Some(window), cx);
            }),
            asking: false,
            close_anyway: false,
            menu_bar: (!system::MAC).then(|| gpui_kit::component::menu::AppMenuBar::new(cx)),
            drag: chrome::WindowDrag::default(),
        };
        let view = this.show_connections(window, cx);
        if let Some(path) = std::env::args().nth(1).filter(|_| first) {
            view.update(cx, |view, cx| view.open_file(path, cx));
        }
        if let Some(steps) = dev::script().filter(|_| first) {
            this.run_dev_script(steps, window, cx);
        }
        this.reopen(reopen, window, cx);
        this
    }

    /// Connect to `configs` again, one after the other, a tab each: the
    /// connections this window had open when TableMinus last quit.
    fn reopen(&mut self, configs: Vec<tm_core::ConnectionConfig>, window: &mut Window, cx: &mut Context<Self>) {
        if configs.is_empty() {
            return;
        }
        let store = AppState::store(cx);
        // Saved ones as saved now, with their passwords, in the database
        // they were left in; files as they were.
        let configs: Vec<_> = configs
            .into_iter()
            .map(|left| match store.connection(left.id) {
                Some(saved) => saved.with_database(left.current_database()),
                None => left,
            })
            .collect();
        cx.spawn_in(window, async move |this, cx| {
            for config in configs {
                let connect = cx.background_spawn({
                    let config = config.clone();
                    async move { tm_connect::connect(&config).and_then(|db| db.tables().map(|_| db)) }
                });
                let connected = connect.await;
                let alive = this.update_in(cx, |this, window, cx| match connected {
                    Ok(db) => this.add_session(config, db, window, cx),
                    Err(err) => window.push_toast(
                        Toast::error(format!("Couldn't reopen {}: {}", config.name, error_text(&err))),
                        cx,
                    ),
                });
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// Run debug `TM_DEV` steps (see [`dev`]) a moment apart.
    fn run_dev_script(&mut self, steps: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            for step in steps {
                cx.background_executor().timer(dev::STEP).await;
                let pause = std::time::Duration::from_millis(400);
                let done = if let Some(name) = step.strip_prefix("shot:") {
                    // Drawn outside any view's update: drawing reads them all.
                    cx.update(|window, cx| dev::draw(window, cx)).ok();
                    cx.background_executor().timer(pause).await;
                    cx.update(|window, cx| dev::shot(name, window, cx)).is_ok()
                } else if let Some(name) = step.strip_prefix("shot-other:") {
                    // Every other window (Preferences), as NAME-1.png, NAME-2.png….
                    let here = cx.window_handle();
                    let others: Vec<AnyWindowHandle> =
                        cx.update(|_, cx| cx.windows()).unwrap_or_default().into_iter().filter(|h| *h != here).collect();
                    for (ix, handle) in others.into_iter().enumerate() {
                        let name = format!("{name}-{}", ix + 1);
                        cx.update_window(handle, |_, window, cx| dev::draw(window, cx)).ok();
                        cx.background_executor().timer(pause).await;
                        cx.update_window(handle, |_, window, cx| dev::shot(&name, window, cx)).ok();
                    }
                    true
                } else if let Some((act, arg)) =
                    step.split_once(':').and_then(|(kind, arg)| Some((kind.strip_suffix("-other")?, arg.to_string())))
                {
                    // In the first other window (Preferences).
                    let here = cx.window_handle();
                    let other = cx.update(|_, cx| cx.windows()).unwrap_or_default().into_iter().find(|h| *h != here);
                    if let Some(handle) = other {
                        cx.update_window(handle, |_, window, cx| {
                            dev::draw(window, cx);
                            match act {
                                "click" => dev::click(&arg, window, cx),
                                "rclick" => dev::right_click(&arg, window, cx),
                                "scroll" => dev::scroll(&arg, false, window, cx),
                                "key" => dev::press(&arg, window, cx),
                                "type" => dev::type_text(&arg, window, cx),
                                _ => eprintln!("dev: unknown step {act}-other"),
                            }
                        })
                        .ok();
                    }
                    true
                } else if let Some(text) = step.strip_prefix("type:") {
                    // Typing goes to the input the last frame registered.
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::type_text(text, window, cx);
                    })
                    .is_ok()
                } else if let Some(ms) = step.strip_prefix("sleep:") {
                    // Time for something outside the app, such as an agent's
                    // requests, while the window keeps drawing.
                    let ms = ms.parse().unwrap_or(1000);
                    cx.background_executor().timer(std::time::Duration::from_millis(ms)).await;
                    cx.update(|window, cx| dev::draw(window, cx)).is_ok()
                } else if step == "wait" {
                    // A hidden window draws only when asked: this lets an
                    // opening dialog's animation run its course before the
                    // next step clicks in it.
                    cx.update(|window, cx| dev::draw(window, cx)).is_ok()
                } else if let Some(at) = step.strip_prefix("click:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::click(at, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("timed-drag:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::timed_drag(at, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("timed-move:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::timed_move(at, window, cx);
                    })
                    .is_ok()
                } else if let Some(text) = step.strip_prefix("timed-type:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::timed_type(text, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("timed-scroll:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::timed_scroll(at, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("drag:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::drag(at, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("scroll:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::scroll(at, false, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("zoom:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::scroll(at, true, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("hover:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::hover(at, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("rclick:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::right_click(at, window, cx);
                    })
                    .is_ok()
                } else if let Some((held, at)) = step
                    .strip_prefix("cmd-click:")
                    .map(|at| (Modifiers::command(), at))
                    .or_else(|| step.strip_prefix("shift-click:").map(|at| (Modifiers::shift(), at)))
                {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::click_holding(at, held, window, cx);
                    })
                    .is_ok()
                } else if let Some(at) = step.strip_prefix("dblclick:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::double_click(at, window, cx);
                    })
                    .is_ok()
                } else if let Some(keys) = step.strip_prefix("key:") {
                    cx.update(|window, cx| {
                        dev::draw(window, cx);
                        dev::press(keys, window, cx);
                    })
                    .is_ok()
                } else {
                    if step.starts_with("action:") {
                        // Actions find their handlers in the last drawn frame,
                        // and a hidden window draws only when asked.
                        cx.update(|window, cx| dev::draw(window, cx)).ok();
                    }
                    this.update_in(cx, |this, window, cx| this.run_dev_step(&step, window, cx)).is_ok()
                };
                if !done {
                    return;
                }
            }
        })
        .detach();
    }

    fn run_dev_step(&mut self, step: &str, window: &mut Window, cx: &mut Context<Self>) {
        if step == "prefs" {
            window.dispatch_action(Box::new(actions::OpenSettings), cx);
            return;
        }
        if step == "agents" {
            window.dispatch_action(Box::new(actions::ShowAgents), cx);
            return;
        }
        // The check made at launch and once a day, which scripted runs skip.
        if step == "check-updates" {
            crate::updates::check(false, cx);
            return;
        }
        // Any action by name: `action:table::AddFilter`. In a workspace it
        // starts from the open tab, as if it had focus; elsewhere from the
        // focused view.
        if let Some(name) = step.strip_prefix("action:") {
            let workspace = self.connections.is_none().then(|| self.sessions.get(self.active)).flatten();
            match (cx.build_action(name, None), workspace) {
                (Ok(action), Some(session)) => {
                    let focus = session.workspace.read(cx).dev_focus(cx);
                    focus.dispatch_action(action.as_ref(), window, cx);
                }
                (Ok(action), None) => window.dispatch_action(action, cx),
                (Err(err), _) => eprintln!("action {name}: {err:#}"),
            }
            return;
        }
        if let Some(message) = step.strip_prefix("toast:") {
            let note = match message.split_once(' ') {
                Some(("error", rest)) => Toast::error(rest.to_string()),
                Some(("success", rest)) => Toast::success(rest.to_string()),
                _ => Toast::info(message.to_string()),
            };
            window.push_toast(note, cx);
            return;
        }
        // `width:N`: the window N points wide, as if its edge were dragged.
        if let Some(width) = step.strip_prefix("width:").and_then(|n| n.parse::<f32>().ok()) {
            window.resize(size(px(width), window.viewport_size().height));
            return;
        }
        // `another`: the connections screen, to open one more;
        // `session:N`: the Nth open connection, from 0.
        if step == "another" {
            self.open_another(window, cx);
            return;
        }
        if let Some(ix) = step.strip_prefix("session:").and_then(|n| n.parse().ok()) {
            self.activate(ix, window, cx);
            return;
        }
        // `close-window`: the window's close button; `gone`: the open
        // connection's disposable database was removed.
        if step == "close-window" {
            if self.should_close(window, cx) {
                window.remove_window();
            }
            return;
        }
        if step == "gone" {
            if let Some(session) = self.sessions.get(self.active) {
                let config = session.workspace.read(cx).config();
                databases_removed(&[(config.id, config.name.clone())], cx);
            }
            return;
        }
        if let Some(view) = self.connections.clone() {
            view.update(cx, |view, cx| view.run_dev_step(step, window, cx));
        } else if let Some(session) = self.sessions.get(self.active) {
            let workspace = session.workspace.clone();
            workspace.update(cx, |view, cx| view.run_dev_step(step, window, cx));
        }
    }

    /// Show the connections screen: on its own when nothing is open, or
    /// over the open connections, with a way back, to open another.
    fn show_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<ConnectionsView> {
        let back = self.sessions.get(self.active).map(|s| SharedString::from(s.workspace.read(cx).name()));
        let view = cx.new(|cx| ConnectionsView::new(window, cx).with_back(back));
        self.editing = None;
        self._connections = Some(cx.subscribe_in(&view, window, |this, _, event: &ConnectionsEvent, window, cx| {
            match event {
                ConnectionsEvent::Connected(config, db) => {
                    let edited = this.editing.take().and_then(|w| w.upgrade());
                    match edited.filter(|w| w.read(cx).config().id == config.id) {
                        Some(workspace) => {
                            workspace.update(cx, |w, cx| w.use_connection(config.clone(), db.clone(), window, cx));
                            if let Some(ix) = this.sessions.iter().position(|s| s.workspace == workspace) {
                                this.activate(ix, window, cx);
                            }
                        }
                        None => this.add_session(config.clone(), db.clone(), window, cx),
                    }
                }
                ConnectionsEvent::Back => this.hide_connections(window, cx),
            }
        }));
        self.connections = Some(view.clone());
        window.set_window_title("TableMinus");
        cx.notify();
        view
    }

    fn hide_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sessions.is_empty() {
            return;
        }
        self.connections = None;
        self._connections = None;
        self.editing = None;
        let ix = self.active;
        self.activate(ix, window, cx);
    }

    /// The connections screen with the form of the connection at `ix`;
    /// connecting from it goes on in the same session.
    fn edit_session(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get(ix) else {
            return;
        };
        let workspace = session.workspace.clone();
        let id = workspace.read(cx).config().id;
        let view = self.show_connections(window, cx);
        self.editing = Some(workspace.downgrade());
        view.update(cx, |view, cx| view.edit(id, window, cx));
    }

    fn open_another(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connections.is_none() {
            self.show_connections(window, cx);
        }
    }

    fn add_session(&mut self, config: tm_core::ConnectionConfig, db: std::sync::Arc<dyn tm_core::Database>, window: &mut Window, cx: &mut Context<Self>) {
        // Agents use this connection while it is open, not one of their own,
        // and the one it is replaced by when the window connects again.
        let link = std::sync::Arc::new(tm_core::Swappable::new(db));
        let token = crate::agents::opened(&config, link.clone(), cx);
        let workspace = cx.new(|cx| Workspace::new(config, link, window, cx));
        workspace.update(cx, |_, cx| cx.on_release(move |_, cx| crate::agents::closed(token, cx)).detach());
        workspace.update(cx, |workspace, _| workspace.set_sessions(self.tabs.clone()));
        let events = cx.subscribe_in(&workspace, window, |this, workspace, event: &WorkspaceEvent, window, cx| {
            let Some(ix) = this.sessions.iter().position(|s| &s.workspace == workspace) else {
                return;
            };
            match event {
                WorkspaceEvent::Disconnect => this.close_session(ix, window, cx),
                WorkspaceEvent::OpenAnother => this.open_another(window, cx),
                WorkspaceEvent::Edit => this.edit_session(ix, window, cx),
                WorkspaceEvent::Reconnected => {
                    let config = workspace.read(cx).config().clone();
                    crate::agents::moved(this.sessions[ix].agent_token, &config, cx);
                    this.sync_tabs(cx);
                }
            }
        });
        // Its pending changes show on its tab.
        let changes = cx.observe(&workspace, |this, _, cx| this.sync_tabs(cx));
        self.sessions.push(Session {
            workspace,
            agent_token: token,
            _subscriptions: vec![events, changes],
        });
        self.connections = None;
        self._connections = None;
        let ix = self.sessions.len() - 1;
        self.activate(ix, window, cx);
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get(ix) else {
            return;
        };
        let workspace = session.workspace.clone();
        self.active = ix;
        self.connections = None;
        self._connections = None;
        window.set_window_title(&format!("{} — TableMinus", workspace.read(cx).name()));
        workspace.read(cx).focus_handle(cx).focus(window, cx);
        self.sync_tabs(cx);
        cx.notify();
    }

    /// Disconnect the connection at `ix`, after asking if it has changes
    /// not yet committed.
    fn databases_removed(&mut self, gone: &[(u64, String)], window: &mut Window, cx: &mut Context<Self>) {
        for session in &self.sessions {
            let id = session.workspace.read(cx).config().id;
            let Some((_, name)) = gone.iter().find(|(gone, _)| *gone == id) else {
                continue;
            };
            let (view, workspace) = (cx.entity().downgrade(), session.workspace.downgrade());
            let note = Toast::warning(format!("{name} is gone: its disposable database was removed")).action(
                "Close",
                move |window, cx| {
                    view.update(cx, |this, cx| {
                        if let Some(ix) = this.sessions.iter().position(|s| s.workspace.downgrade() == workspace) {
                            this.close_session(ix, window, cx);
                        }
                    })
                    .ok();
                },
            );
            window.push_toast(note, cx);
        }
    }

    /// Each open connection with changes pending, by name, with how many.
    fn pending(&self, cx: &App) -> Vec<(String, usize)> {
        self.sessions
            .iter()
            .filter_map(|session| {
                let workspace = session.workspace.read(cx);
                let count = workspace.pending_changes(cx);
                (count > 0).then(|| (workspace.name().to_string(), count))
            })
            .collect()
    }

    /// Whether the window may close now: with changes pending, not before
    /// it has asked, and been told to.
    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // On Linux and Windows closing the last window quits, as apps do
        // there: as quitting, it keeps the window's connections to open
        // again, and asks about any changes pending.
        if !system::MAC && !self.close_anyway && views().len() <= 1 {
            quit(cx);
            return false;
        }
        let pending = self.pending(cx);
        if self.close_anyway || pending.is_empty() {
            return true;
        }
        if !self.asking {
            let weak = cx.entity().downgrade();
            self.ask_to_lose(pending, "Close this window?", "Close", window, cx, move |window, cx| {
                weak.update(cx, |this, _| this.close_anyway = true).ok();
                window.remove_window();
            });
        }
        false
    }

    /// Ask whether to lose the changes `pending` (see [`Self::pending`]);
    /// `then` runs if so.
    fn ask_to_lose(
        &mut self,
        pending: Vec<(String, usize)>,
        title: &'static str,
        ok: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Window, &mut App) + 'static,
    ) {
        self.asking = true;
        let then = std::rc::Rc::new(then);
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (then, weak) = (then.clone(), weak.clone());
            alert
                .confirm()
                .title(title)
                .description(lost_text(&pending))
                .ok_text(ok)
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    then(window, cx);
                    true
                })
                .on_close(move |_, _, cx| {
                    weak.update(cx, |this, _| this.asking = false).ok();
                })
        });
    }

    fn close_session(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get(ix) else {
            return;
        };
        let pending = session.workspace.read(cx).pending_changes(cx);
        if pending == 0 {
            self.remove_session(ix, window, cx);
            return;
        }
        let name = session.workspace.read(cx).name();
        let weak = cx.entity().downgrade();
        let workspace = session.workspace.downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, workspace) = (weak.clone(), workspace.clone());
            alert
                .confirm()
                .title(format!("Close {name}?"))
                .description(format!("{pending} pending change{} will be lost.", plural(pending)))
                .ok_text("Close")
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let workspace = workspace.clone();
                    weak.update(cx, |this, cx| {
                        if let Some(ix) = this.sessions.iter().position(|s| s.workspace.downgrade() == workspace) {
                            this.remove_session(ix, window, cx);
                        }
                    })
                    .ok();
                    true
                })
        });
    }

    /// Close every connection but `keep` (every one, given `None`), after
    /// asking if those have changes not yet committed.
    fn close_sessions(&mut self, keep: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let closing: Vec<usize> = (0..self.sessions.len()).filter(|&ix| Some(ix) != keep).collect();
        match closing.as_slice() {
            [] => return,
            // One: as its own close button does.
            [only] => return self.close_session(*only, window, cx),
            _ => {}
        }
        let count = closing.len();
        let pending: usize = closing.iter().map(|&ix| self.sessions[ix].workspace.read(cx).pending_changes(cx)).sum();
        let kept = keep.and_then(|ix| self.sessions.get(ix)).map(|s| s.workspace.downgrade());
        let closing: Vec<_> = closing.iter().map(|&ix| self.sessions[ix].workspace.downgrade()).collect();
        let close = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            for workspace in &closing {
                if let Some(ix) = this.sessions.iter().position(|s| s.workspace.downgrade() == *workspace) {
                    this.remove_session(ix, window, cx);
                }
            }
            if let Some(ix) = kept.as_ref().and_then(|kept| this.sessions.iter().position(|s| s.workspace.downgrade() == *kept)) {
                this.activate(ix, window, cx);
            }
        };
        if pending == 0 {
            close(self, window, cx);
            return;
        }
        let weak = cx.entity().downgrade();
        let close = std::rc::Rc::new(close);
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, close) = (weak.clone(), close.clone());
            alert
                .confirm()
                .title(format!("Close {count} connections?"))
                .description(format!("{pending} pending change{} will be lost.", plural(pending)))
                .ok_text("Close")
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    weak.update(cx, |this, cx| close(this, window, cx)).ok();
                    true
                })
        });
    }

    fn remove_session(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.sessions.len() {
            return;
        }
        self.sessions.remove(ix);
        if self.sessions.is_empty() {
            self.active = 0;
            self.sync_tabs(cx);
            self.show_connections(window, cx);
            return;
        }
        let next = if self.active > ix { self.active - 1 } else { self.active.min(self.sessions.len() - 1) };
        self.activate(next, window, cx);
    }

    /// Step through the open connections, wrapping round.
    fn cycle(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.sessions.len();
        if count < 2 || self.connections.is_some() {
            return;
        }
        let ix = (self.active as isize + step).rem_euclid(count as isize) as usize;
        self.activate(ix, window, cx);
    }

    fn sync_tabs(&mut self, cx: &mut Context<Self>) {
        let items: Vec<sessions::SessionItem> = self
            .sessions
            .iter()
            .map(|s| {
                let workspace = s.workspace.read(cx);
                let config = workspace.config();
                sessions::SessionItem {
                    name: workspace.name().into(),
                    driver: config.driver,
                    tag: config.tag,
                    pending: workspace.pending_changes(cx) > 0,
                }
            })
            .collect();
        let active = self.active;
        self.tabs.update(cx, |tabs, cx| tabs.set(items, active, cx));
    }
}

impl AppView {
    /// The menus, on Linux and Windows; where the app draws the window's
    /// frame, its buttons too, and a bare stretch to move it by.
    fn render_menu_bar(
        &self,
        menu_bar: Entity<gpui_kit::component::menu::AppMenuBar>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // The close button asks as the desktop's would.
        let weak = cx.weak_entity();
        let close: std::rc::Rc<dyn Fn(&mut Window, &mut App)> = std::rc::Rc::new(move |window, cx| {
            weak.update(cx, |this, cx| {
                if this.should_close(window, cx) {
                    window.remove_window();
                }
            })
            .ok();
        });
        self.drag
            .area(
                h_flex()
                    .id("menu-bar")
                    .h(px(chrome::MENU_BAR_HEIGHT))
                    .flex_shrink_0()
                    .pl_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().title_bar),
            )
            .child(div().flex_1().min_w_0().h_full().child(menu_bar))
            .child(chrome::window_buttons(Some(close), window, cx))
    }
}

/// The menus changed (a shortcut in them, say): each window's menu bar
/// shows them again.
pub fn reload_menus(cx: &mut App) {
    for (_, view) in views() {
        if let Some(bar) = view.read(cx).menu_bar.clone() {
            bar.update(cx, |bar, cx| bar.reload(cx));
        }
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = div()
            .relative()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(|this, _: &actions::OpenConnection, window, cx| this.open_another(window, cx)))
            .on_action(cx.listener(|this, _: &actions::NextConnection, window, cx| this.cycle(1, window, cx)))
            .on_action(cx.listener(|this, _: &actions::PrevConnection, window, cx| this.cycle(-1, window, cx)))
            .map(|d| match (&self.connections, self.sessions.get(self.active)) {
                (Some(view), _) => d.child(view.clone()),
                (None, Some(session)) => d.child(session.workspace.clone()),
                (None, None) => d,
            })
            .children(toast::layer(window, cx));
        match self.menu_bar.clone() {
            None => body.size_full().into_any_element(),
            Some(bar) => div()
                .flex()
                .flex_col()
                .size_full()
                .child(self.render_menu_bar(bar, window, cx))
                .child(body.w_full().flex_1().min_h_0())
                .into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ErrorReport, error_text, lost_text};

    #[test]
    fn says_what_closing_loses() {
        assert_eq!(lost_text(&[("shop".into(), 1)]), "1 pending change in shop will be lost.");
        assert_eq!(
            lost_text(&[("shop".into(), 2), ("analytics".into(), 1)]),
            "3 pending changes will be lost: 2 in shop, 1 in analytics."
        );
    }

    #[test]
    fn error_text_drops_repeated_causes() {
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused");
        let wrapped = anyhow::Error::new(io).context("Connection refused (os error 61)").context("connecting");
        assert_eq!(error_text(&wrapped), "connecting: Connection refused (os error 61)");
        let plain = anyhow::anyhow!("no such table").context("loading orders");
        assert_eq!(error_text(&plain), "loading orders: no such table");
    }

    /// A driver's own error reads plainly: MySQL's crate would say
    /// "DriverError { Could not connect to address `127.0.0.1:1': … }".
    #[test]
    fn a_drivers_wrapping_is_left_out() {
        let config = tm_core::ConnectionConfig {
            driver: tm_core::Driver::Mysql,
            host: "127.0.0.1".into(),
            port: 1,
            ..Default::default()
        };
        let Err(err) = tm_connect::connect(&config) else { panic!("nothing listens on port 1") };
        let text = error_text(&err);
        assert!(text.starts_with("connecting to MySQL: Couldn't reach 127.0.0.1:1: "), "{text}");
        assert!(!text.contains("DriverError") && !text.contains('{'), "{text}");
    }

    #[test]
    fn a_servers_error_shows_its_words_and_codes_apart() {
        let said = tm_core::ServerError {
            message: "Table 'shop.user' doesn't exist".into(),
            code: Some("1146".into()),
            state: Some("42S02".into()),
            ..Default::default()
        };
        let report = ErrorReport::new(&anyhow::Error::new(said).context("loading rows"));
        assert_eq!(report.message, "loading rows: Table 'shop.user' doesn't exist");
        assert_eq!(report.codes().as_deref(), Some("Error 1146 · SQLSTATE 42S02"));
        assert_eq!(report.full_text(), "loading rows: Table 'shop.user' doesn't exist (Error 1146 · SQLSTATE 42S02)");
        let plain = ErrorReport::new(&anyhow::anyhow!("no such table: user"));
        assert_eq!((plain.message.as_str(), plain.codes()), ("no such table: user", None));
        assert_eq!(plain.full_text(), "no such table: user");
    }
}
