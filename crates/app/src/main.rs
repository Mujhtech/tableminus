// A windowed app on Windows: no console window of its own beside it.
// Debug builds keep theirs, for what they print.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod agents;
mod assets;
mod disposable;
mod metrics;
mod notify;
mod state;
mod themes;
mod ui;
mod updates;

use gpui_kit::{component::input, *};
use ui::actions::*;

actions!(tableminus, [Quit, About]);

fn main() {
    // Crates that can't see the drivers word errors as the app does.
    tm_core::set_error_text(ui::error_text);
    gpui_kit::application()
        .with_assets(assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            state::AppState::init(cx);
            agents::init(cx);
            disposable::init(cx);
            notify::init(cx);
            updates::init(cx);
            state::apply_appearance(None, cx);
            ui::actions::bind_keys(cx);
            ui::picker::bind_keys(cx);
            cx.bind_keys(KeyBinding::load("secondary-q", Box::new(Quit), None, false, None, cx).ok());
            cx.on_action(|_: &Quit, cx| ui::quit(cx));
            cx.on_action(|_: &NewWindow, cx| open_main_window(false, Vec::new(), cx));
            // Once the key's window is no longer being updated: pressed in
            // the window itself, its handle couldn't reach it, which reads
            // as closed and would open a second.
            cx.on_action(|_: &OpenSettings, cx| cx.defer(open_settings));
            cx.on_action(|_: &About, cx| cx.defer(open_about));
            cx.on_action(|_: &ShowAgents, cx| cx.defer(open_agents));
            // Shortcuts changed in Preferences, and the menus naming them.
            ui::actions::apply_keymap(cx);
            set_menus(cx);
            cx.observe_global::<state::AppState>(|cx| {
                if ui::actions::apply_keymap(cx) {
                    set_menus(cx);
                }
            })
            .detach();
            // Linux and Windows quit with the last main window (see
            // `AppView::should_close`); should every window close some
            // other way, the app goes too, rather than run on unseen.
            if !ui::system::MAC {
                cx.on_window_closed(|cx, _| {
                    if cx.windows().is_empty() {
                        cx.quit();
                    }
                })
                .detach();
            }
            cx.on_app_quit(|cx| {
                ui::remember_open(cx);
                updates::on_quit(cx);
                async {}
            })
            .detach();
            // The windows left open at quitting, with their connections.
            let mut windows = ui::to_reopen(cx).into_iter();
            open_main_window(true, windows.next().unwrap_or_default(), cx);
            for sessions in windows {
                open_main_window(false, sessions, cx);
            }
            // Debug builds: `TM_DEV` scripts a run for screenshots without a
            // mouse (`settings` opens Preferences too). Such a run does not
            // push the frontmost app aside, so it takes no clicks meant for it.
            let dev = std::env::var("TM_DEV").ok().filter(|_| cfg!(debug_assertions));
            if dev.as_deref() == Some("settings") {
                open_settings(cx);
            }
            cx.activate(dev.is_none());
        });
}

/// A window starting on the connections screen. Each window holds its own
/// connection, so two databases can be open side by side. Only the `first`
/// opens the file named on the command line and runs a `TM_DEV` script;
/// `reopen` are connections to open in it again, as left at quitting.
fn open_main_window(first: bool, reopen: Vec<tm_core::ConnectionConfig>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
    let options = WindowOptions {
        window_min_size: Some(size(px(800.), px(500.))),
        show: !shots_only(),
        ..ui::chrome::window_options("TableMinus", bounds, ui::chrome::BAR_HEIGHT)
    };
    if let Err(err) = gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| ui::AppView::new(first, reopen, window, cx))) {
        eprintln!("could not open a window: {err:#}");
    }
}

/// A scripted debug run that only takes off-screen shots (`TM_DEV` with
/// `TM_SHOTS` set, built with the `shots` feature) never shows its windows,
/// so nothing appears on the screen of whoever is at the machine.
fn shots_only() -> bool {
    cfg!(all(debug_assertions, feature = "shots"))
        && std::env::var_os("TM_DEV").is_some()
        && std::env::var_os("TM_SHOTS").is_some()
}

thread_local! {
    static SETTINGS_WINDOW: std::cell::RefCell<Option<(AnyWindowHandle, WeakEntity<ui::settings::SettingsView>)>> =
        const { std::cell::RefCell::new(None) };
}

/// The preferences window; brought forward when already open.
fn open_settings(cx: &mut App) {
    settings_view(cx);
}

/// Preferences, on its About pane.
fn open_about(cx: &mut App) {
    if let Some((handle, view)) = settings_view(cx) {
        handle.update(cx, |_, window, cx| view.update(cx, |view, cx| view.show_about(window, cx))).ok();
    }
}

/// The preferences window, opened or brought forward, and its view.
fn settings_view(cx: &mut App) -> Option<(AnyWindowHandle, Entity<ui::settings::SettingsView>)> {
    if let Some((handle, view)) = SETTINGS_WINDOW.with(|w| w.borrow().clone())
        && let Some(view) = view.upgrade()
        && handle.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        return Some((handle, view));
    }
    let bounds = Bounds::centered(None, size(px(ui::settings::WIDTH), px(ui::settings::START_HEIGHT)), cx);
    let options = WindowOptions {
        is_resizable: false,
        show: !shots_only(),
        ..ui::chrome::window_options("Preferences", bounds, ui::chrome::BAR_HEIGHT)
    };
    match gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| ui::settings::SettingsView::new(window, cx))) {
        Ok((handle, view)) => {
            SETTINGS_WINDOW.with(|w| *w.borrow_mut() = Some((handle, view.downgrade())));
            Some((handle, view))
        }
        Err(err) => {
            eprintln!("could not open preferences: {err:#}");
            None
        }
    }
}

thread_local! {
    static AGENTS_WINDOW: std::cell::RefCell<Option<AnyWindowHandle>> = const { std::cell::RefCell::new(None) };
}

/// The agent activity window; brought forward when already open (an agent
/// asking to change data opens it, to be answered).
pub fn open_agents(cx: &mut App) {
    if let Some(handle) = AGENTS_WINDOW.with(|w| *w.borrow()) {
        if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
            return;
        }
    }
    let bounds = Bounds::centered(None, size(px(ui::agents::WIDTH), px(ui::agents::HEIGHT)), cx);
    let options = WindowOptions {
        window_min_size: Some(size(px(620.), px(420.))),
        show: !shots_only(),
        ..ui::chrome::window_options("Agent Activity", bounds, ui::chrome::BAR_HEIGHT)
    };
    match gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| ui::agents::AgentsView::new(window, cx))) {
        Ok((handle, _)) => AGENTS_WINDOW.with(|w| *w.borrow_mut() = Some(handle)),
        Err(err) => eprintln!("could not open agent activity: {err:#}"),
    }
}

/// The menus: macOS's menu bar; on Linux and Windows, the one each main
/// window shows (`ui::AppView`), which reads them from gpui-kit.
fn set_menus(cx: &mut App) {
    cx.set_menus(menus());
    if !ui::system::MAC {
        let menus = cx.get_menus().unwrap_or_default();
        gpui_kit::component::GlobalState::global_mut(cx).set_app_menus(menus);
        ui::reload_menus(cx);
    }
}

/// Every action with its shortcut, as on a native Mac app. Off macOS there
/// is no app menu: Preferences and Quit end the File menu, as apps there
/// have them.
fn menus() -> Vec<Menu> {
    let app_menu = Menu {
        name: "TableMinus".into(),
        items: vec![
            MenuItem::action("About TableMinus", About),
            MenuItem::separator(),
            MenuItem::action("Preferences…", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Quit TableMinus", Quit),
        ],
        disabled: false,
    };
    let file_end = match ui::system::MAC {
        true => vec![],
        false => vec![
            MenuItem::separator(),
            MenuItem::action("Preferences…", OpenSettings),
            MenuItem::separator(),
            MenuItem::action(if ui::system::WINDOWS { "Exit" } else { "Quit" }, Quit),
        ],
    };
    let menus = vec![
        Menu {
            name: "File".into(),
            items: vec![
                MenuItem::action("New Window", NewWindow),
                MenuItem::action("Open Another Connection…", OpenConnection),
                MenuItem::action("New Query", NewQuery),
                MenuItem::action("New Table…", NewTable),
                MenuItem::action("New Function…", NewFunction),
                MenuItem::action("New Procedure…", NewProcedure),
                MenuItem::action("New Sequence…", NewSequence),
                MenuItem::action("Open…", QuickOpen),
                MenuItem::action("Open SQL File…", OpenSqlFile),
                MenuItem::action("Switch Database…", SwitchDatabase),
                MenuItem::action("Process List", ShowProcesses),
                MenuItem::action("Users and Privileges", ShowUsers),
                MenuItem::separator(),
                MenuItem::action("Export…", ExportData),
                MenuItem::action("Export Tables…", ExportTables),
                MenuItem::action("Back Up Database…", BackupDatabase),
                MenuItem::action("Restore from SQL File…", RestoreDatabase),
                MenuItem::action("Migrate to PostgreSQL…", MigrateToPostgres),
                MenuItem::action("Compare Structure…", CompareStructure),
                MenuItem::separator(),
                MenuItem::action("Save", SaveQuery),
                MenuItem::action("Save As…", SaveQueryAs),
                MenuItem::action("Close Tab", CloseTab),
            ]
            .into_iter()
            .chain(file_end)
            .collect(),
            disabled: false,
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                // The text field's own actions: available wherever one has
                // focus, and Copy in the grids too.
                MenuItem::action("Undo", input::Undo),
                MenuItem::action("Redo", input::Redo),
                MenuItem::separator(),
                MenuItem::action("Cut", input::Cut),
                MenuItem::action("Copy", input::Copy),
                MenuItem::action("Paste", input::Paste),
                MenuItem::action("Select All", input::SelectAll),
                MenuItem::separator(),
                MenuItem::action("Insert Row", InsertRow),
                MenuItem::action("Duplicate Row", DuplicateRow),
                MenuItem::action("Delete Row", DeleteRows),
                MenuItem::separator(),
                MenuItem::action("Set NULL", SetNull),
                MenuItem::action("Set Empty String", SetEmpty),
                MenuItem::action("Set DEFAULT", SetDefault),
                MenuItem::separator(),
                MenuItem::action("Copy Row as TSV", CopyRowsTsv),
                MenuItem::action("Copy Row as JSON", CopyRowsJson),
                MenuItem::action("Copy Row as SQL", CopyRowsSql),
            ],
            disabled: false,
        },
        Menu {
            name: "Query".into(),
            items: vec![
                MenuItem::action("Run All", RunAll),
                MenuItem::action("Explain", Explain),
                MenuItem::action("Explain with AI", ExplainWithAi),
                MenuItem::action("Stop", CancelQuery),
                MenuItem::action("Format SQL", FormatSql),
                MenuItem::action("Toggle Comment", ToggleComment),
                MenuItem::action("Save to Favorites", SaveFavorite),
            ],
            disabled: false,
        },
        Menu {
            name: "Data".into(),
            items: vec![
                MenuItem::action("Commit Changes", Commit),
                MenuItem::action("Preview Changes", PreviewChanges),
                MenuItem::action("Discard Changes", Discard),
                MenuItem::separator(),
                MenuItem::action("Reload", Reload),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Sidebar", ToggleSidebar),
                MenuItem::action("Toggle Details Panel", ToggleInspector),
                MenuItem::action("Toggle Assistant", ToggleAssistant),
                MenuItem::action("ER Diagram", ShowDiagram),
                MenuItem::action("Metrics Board", ShowMetrics),
                MenuItem::action("Toggle Console", ToggleConsole),
                MenuItem::action("Agent Activity", ShowAgents),
                MenuItem::separator(),
                MenuItem::action("Next Tab", NextTab),
                MenuItem::action("Previous Tab", PrevTab),
                MenuItem::separator(),
                MenuItem::action("Next Connection", NextConnection),
                MenuItem::action("Previous Connection", PrevConnection),
            ],
            disabled: false,
        },
    ];
    // Off macOS, About ends the bar in a Help menu, as apps there have it.
    let help = Menu {
        name: "Help".into(),
        items: vec![MenuItem::action("About TableMinus", About)],
        disabled: false,
    };
    match ui::system::MAC {
        true => std::iter::once(app_menu).chain(menus).collect(),
        false => menus.into_iter().chain(std::iter::once(help)).collect(),
    }
}
