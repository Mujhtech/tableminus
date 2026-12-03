pub mod actions;
mod backup;
mod changes;
pub mod chrome;
mod column_editor;
mod completion;
mod connections;
mod console;
mod date_dialog;
mod dev;
mod empty;
mod export;
mod filter_bar;
mod grid;
mod import;
mod inspector;
mod new_table;
pub mod picker;
mod query_tab;
pub mod settings;
mod sql_dialog;
mod toast;
mod structure_view;
mod table_tab;
mod workspace;

use gpui_kit::{
    component::ActiveTheme as _,
    *,
};
use toast::{Toast, ToastExt as _};

use connections::{ConnectionsEvent, ConnectionsView};
use workspace::{Workspace, WorkspaceEvent};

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

/// "s" after a count other than one.
pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// An error and its causes on one line, as `{:#}` writes them, without a
/// cause whose message the error before it already includes (as many
/// drivers' errors do), which would read twice.
pub fn error_text(err: &anyhow::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cause in err.chain() {
        let text = cause.to_string();
        if !parts.last().is_some_and(|last| last.contains(&text)) {
            parts.push(text);
        }
    }
    parts.join(": ")
}

enum Screen {
    Connections(Entity<ConnectionsView>),
    Workspace(Entity<Workspace>),
}

/// The window's root: the connections screen, or an open workspace.
pub struct AppView {
    screen: Screen,
    _subscription: Option<Subscription>,
    /// Follow the system's light / dark setting.
    _appearance: Subscription,
}

impl AppView {
    /// The `first` window takes the launch's arguments: `tableminus
    /// path/to/file.sqlite` opens the file straight away, and a debug
    /// script runs there. Later windows (⌘N) start on the connections.
    pub fn new(first: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let view = cx.new(|cx| ConnectionsView::new(window, cx));
        if let Some(path) = std::env::args().nth(1).filter(|_| first) {
            view.update(cx, |view, cx| view.open_file(path, cx));
        }
        let mut this = Self {
            screen: Screen::Connections(view.clone()),
            _subscription: None,
            _appearance: cx.observe_window_appearance(window, |_, window, cx| {
                crate::state::apply_appearance(Some(window), cx);
            }),
        };
        this.watch_connections(&view, window, cx);
        if let Some(steps) = dev::script().filter(|_| first) {
            this.run_dev_script(steps, window, cx);
        }
        this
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
                } else if let Some(at) = step.strip_prefix("click-other:") {
                    // The first other window (Preferences).
                    let here = cx.window_handle();
                    let other = cx.update(|_, cx| cx.windows()).unwrap_or_default().into_iter().find(|h| *h != here);
                    if let Some(handle) = other {
                        cx.update_window(handle, |_, window, cx| {
                            dev::draw(window, cx);
                            dev::click(at, window, cx);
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
        // Any action by name: `action:table::AddFilter`. In a workspace it
        // starts from the open tab, as if it had focus; elsewhere from the
        // focused view.
        if let Some(name) = step.strip_prefix("action:") {
            match (cx.build_action(name, None), &self.screen) {
                (Ok(action), Screen::Workspace(view)) => {
                    let focus = view.read(cx).dev_focus(cx);
                    focus.dispatch_action(action.as_ref(), window, cx);
                }
                (Ok(action), _) => window.dispatch_action(action, cx),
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
        match &self.screen {
            Screen::Connections(view) => view.update(cx, |view, cx| view.run_dev_step(step, window, cx)),
            Screen::Workspace(view) => view.update(cx, |view, cx| view.run_dev_step(step, window, cx)),
        }
    }

    fn show_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| ConnectionsView::new(window, cx));
        self.watch_connections(&view, window, cx);
        self.screen = Screen::Connections(view);
        cx.notify();
    }

    fn watch_connections(
        &mut self,
        view: &Entity<ConnectionsView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._subscription = Some(cx.subscribe_in(
            view,
            window,
            |this, _, event: &ConnectionsEvent, window, cx| match event {
                ConnectionsEvent::Connected(config, db) => {
                    let workspace =
                        cx.new(|cx| Workspace::new(config.clone(), db.clone(), window, cx));
                    window.set_window_title(&format!("{} — TableMinus", config.name));
                    workspace.read(cx).focus_handle(cx).focus(window, cx);
                    this._subscription = Some(cx.subscribe_in(
                        &workspace,
                        window,
                        |this, _, event: &WorkspaceEvent, window, cx| match event {
                            WorkspaceEvent::Disconnect => {
                                window.set_window_title("TableMinus");
                                this.show_connections(window, cx)
                            }
                        },
                    ));
                    this.screen = Screen::Workspace(workspace);
                    cx.notify();
                }
            },
        ));
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(match &self.screen {
                Screen::Connections(view) => view.clone().into_any_element(),
                Screen::Workspace(view) => view.clone().into_any_element(),
            })
            .children(toast::layer(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::error_text;

    #[test]
    fn error_text_drops_repeated_causes() {
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused");
        let wrapped = anyhow::Error::new(io).context("Connection refused (os error 61)").context("connecting");
        assert_eq!(error_text(&wrapped), "connecting: Connection refused (os error 61)");
        let plain = anyhow::anyhow!("no such table").context("loading orders");
        assert_eq!(error_text(&plain), "loading orders: no such table");
    }
}
