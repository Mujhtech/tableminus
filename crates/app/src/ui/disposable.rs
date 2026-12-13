//! The New Disposable Database dialog: an engine, a name, how long to keep
//! it, whether it starts empty or with a saved connection's tables, and,
//! where Docker contexts name other machines, which machine it runs on.

use std::{rc::Rc, time::Duration};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::ConnectionConfig;
use tm_disposable::{Docker, Engine, Reach};

use crate::{
    disposable::{self, Request},
    state::AppState,
};

const LIFETIMES: [(&str, u64); 4] = [("1 hour", 1), ("8 hours", 8), ("1 day", 24), ("1 week", 7 * 24)];
/// One day.
const DEFAULT_LIFETIME: usize = 2;

type Created = Rc<dyn Fn(ConnectionConfig, &mut Window, &mut App)>;

/// Open the dialog; `created` gets the new database's connection, saved.
pub fn open(created: impl Fn(ConnectionConfig, &mut Window, &mut App) + 'static, window: &mut Window, cx: &mut App) {
    let created: Created = Rc::new(created);
    let form = cx.new(|cx| DisposableForm::new(created, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title("New Disposable Database").w(px(460.)).child(form.clone())
    });
}

struct DisposableForm {
    engine: Engine,
    name: Entity<InputState>,
    lifetime: usize,
    /// The connection whose tables it starts with, by id.
    from: Option<u64>,
    /// Saved Postgres and MySQL connections.
    sources: Vec<ConnectionConfig>,
    /// The Docker host it runs on, as Preferences keep it; empty: this Mac.
    host: String,
    /// Docker contexts on other machines: names and addresses.
    hosts: Vec<(String, String)>,
    /// Where the host's servers are reached, once found.
    reach: Option<Reach>,
    /// Why Docker can't be used there, as found when it was chosen.
    docker: Option<SharedString>,
    /// The step under way while it's made.
    busy: Option<SharedString>,
    error: Option<SharedString>,
    created: Created,
}

impl DisposableForm {
    fn new(created: Created, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let engine = Engine::Postgres;
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(default_name(engine, None)));
        let sources = AppState::store(cx)
            .connection_list()
            .into_iter()
            .filter(|c| Engine::of(c.driver).is_some_and(Engine::has_schema))
            .collect();
        let mut form = Self {
            engine,
            name,
            lifetime: DEFAULT_LIFETIME,
            from: None,
            sources,
            host: AppState::settings(cx).disposable_host.trim().to_string(),
            hosts: Vec::new(),
            reach: None,
            docker: None,
            busy: None,
            error: None,
            created,
        };
        form.look(cx);
        form
    }

    /// Check Docker where it would run, and find how that's reached: told
    /// now, not after filling it in.
    fn look(&mut self, cx: &mut Context<Self>) {
        let host = self.host.clone();
        (self.reach, self.docker) = (None, None);
        let found = cx.background_spawn({
            let host = host.clone();
            async move {
                let docker = Docker::on(&host)?;
                let hosts = docker.contexts().unwrap_or_default();
                anyhow::Ok((hosts, docker.check().and_then(|_| docker.reach())))
            }
        });
        cx.spawn(async move |this, cx| {
            let found = found.await;
            this.update(cx, |this, cx| {
                // Another was chosen meanwhile.
                if this.host != host {
                    return;
                }
                match found {
                    Ok((hosts, reach)) => {
                        this.hosts = hosts;
                        match reach {
                            Ok(reach) => this.reach = Some(reach),
                            Err(err) => this.docker = Some(format!("{err:#}").into()),
                        }
                    }
                    Err(err) => this.docker = Some(format!("{err:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Run it on `host` from now on, agents' ones too.
    fn set_host(&mut self, host: String, cx: &mut Context<Self>) {
        if host == self.host {
            return;
        }
        self.host = host.clone();
        let mut settings = AppState::settings(cx);
        settings.disposable_host = host;
        if let Err(err) = AppState::set_settings(settings, cx) {
            self.error = Some(format!("The choice wasn't saved: {err:#}").into());
        }
        self.look(cx);
        cx.notify();
    }

    fn source(&self) -> Option<&ConnectionConfig> {
        let id = self.from?;
        self.sources.iter().find(|c| c.id == id && Engine::of(c.driver) == Some(self.engine))
    }

    fn set_engine(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        self.engine = engine;
        if self.source().is_none() {
            self.from = None;
        }
        self.update_placeholder(window, cx);
    }

    fn set_from(&mut self, from: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        self.from = from;
        self.update_placeholder(window, cx);
    }

    fn update_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = default_name(self.engine, self.source().map(|s| s.name.as_str()));
        self.name.update(cx, |input, cx| input.set_placeholder(placeholder, window, cx));
        cx.notify();
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let request = Request {
            engine: self.engine,
            name: self.name.read(cx).value().to_string(),
            lifetime: Duration::from_secs(LIFETIMES[self.lifetime].1 * 3600),
            schema_from: self.source().cloned(),
            agent: None,
            host: self.host.clone(),
        };
        self.busy = Some("Starting…".into());
        self.error = None;
        cx.notify();
        let store = AppState::store(cx);
        let (steps, inbox) = async_channel::unbounded::<String>();
        let task = cx.background_spawn(async move {
            disposable::create(&request, &store, |step| {
                steps.try_send(step.to_string()).ok();
            })
        });
        // Each step, as it's reached.
        cx.spawn(async move |this, cx| {
            while let Ok(step) = inbox.recv().await {
                let shown = this.update(cx, |this, cx| {
                    this.busy = Some(step.into());
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
        let created = self.created.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            // Saved even when the dialog was closed meanwhile.
            let saved = match result {
                Ok(config) => cx.update(|_, cx| disposable::save(&config, cx).map(|_| config)).unwrap_or_else(Err),
                Err(err) => Err(err),
            };
            this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match saved {
                    Ok(config) => {
                        window.close_dialog(cx);
                        created(config, window, cx);
                    }
                    Err(err) => this.error = Some(super::error_text(&err).to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// The name a new one gets when none is given.
fn default_name(engine: Engine, from: Option<&str>) -> String {
    match from {
        Some(name) => format!("{name} scratch"),
        None => format!("{} scratch", engine.driver().label()),
    }
}

impl Render for DisposableForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let busy = self.busy.is_some();
        let label = |text: &'static str| div().text_xs().font_medium().text_color(theme.muted_foreground).child(text);
        let engines = TabBar::new("disposable-engine")
            .segmented()
            .small()
            .children(Engine::ALL.map(|engine| {
                let driver = engine.driver();
                Tab::new().aria_label(driver.label()).child(
                    h_flex()
                        .gap_1p5()
                        .child(super::connections::driver_badge(driver, 16., cx))
                        .child(driver.label()),
                )
            }))
            .selected_index(Engine::ALL.iter().position(|e| *e == self.engine).unwrap_or(0))
            .when(!busy, |bar| {
                bar.on_click(cx.listener(|this, ix: &usize, window, cx| this.set_engine(Engine::ALL[*ix], window, cx)))
            });
        let lifetimes = TabBar::new("disposable-lifetime")
            .segmented()
            .small()
            .children(LIFETIMES.map(|(label, _)| Tab::new().label(label)))
            .selected_index(self.lifetime)
            .when(!busy, |bar| {
                bar.on_click(cx.listener(|this, ix: &usize, _, cx| {
                    this.lifetime = *ix;
                    cx.notify();
                }))
            });
        let sources: Vec<(u64, String)> = self
            .sources
            .iter()
            .filter(|c| Engine::of(c.driver) == Some(self.engine))
            .map(|c| (c.id, c.name.clone()))
            .collect();
        let start = match self.source() {
            Some(source) => format!("The tables of {}", source.name),
            None => "An empty database".into(),
        };
        let (view, current) = (cx.entity().downgrade(), self.from);
        let start_menu = Button::new("disposable-from")
            .outline()
            .small()
            .w_full()
            .justify_start()
            .icon(IconName::Database)
            .label(start)
            .dropdown_caret(true)
            .disabled(busy || sources.is_empty())
            .dropdown_menu(move |menu, _, _| {
                let choose = |from: Option<u64>| {
                    let view = view.clone();
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        view.update(cx, |this, cx| this.set_from(from, window, cx)).ok();
                    }
                };
                let empty = PopupMenuItem::new("An empty database").checked(current.is_none());
                let menu = menu.item(empty.on_click(choose(None)));
                sources.iter().fold(menu.separator(), |menu, (id, name)| {
                    let item = PopupMenuItem::new(format!("The tables of {name}")).checked(current == Some(*id));
                    menu.item(item.on_click(choose(Some(*id))))
                })
            });
        let (view, current) = (cx.entity().downgrade(), self.host.clone());
        let hosts = self.hosts.clone();
        let host_menu = Button::new("disposable-host")
            .outline()
            .small()
            .w_full()
            .justify_start()
            .icon(if self.host.is_empty() { IconName::Laptop } else { IconName::Network })
            .label(if self.host.is_empty() { super::system::this_machine_label().to_string() } else { self.host.clone() })
            .dropdown_caret(true)
            .disabled(busy)
            .dropdown_menu(move |menu, _, _| {
                let choose = |host: String| {
                    let view = view.clone();
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        view.update(cx, |this, cx| this.set_host(host.clone(), cx)).ok();
                    }
                };
                let here = PopupMenuItem::new(super::system::this_machine_label()).checked(current.is_empty());
                let menu = menu.item(here.on_click(choose(String::new())));
                hosts.iter().fold(menu.separator(), |menu, (name, address)| {
                    let item = PopupMenuItem::new(format!("{name} · {address}")).checked(current == *name);
                    menu.item(item.on_click(choose(name.clone())))
                })
            });
        let image = self.engine.image();
        let here = super::system::this_machine();
        let store = super::system::pick("your Keychain", super::system::password_store());
        let (about, caution): (String, Option<String>) = match &self.reach {
            None if self.host.is_empty() => (format!("Runs {image} in Docker on {here}."), None),
            None => (format!("Runs {image} in Docker on {}.", self.host), None),
            Some(reach) if reach.local => (
                format!(
                    "Runs {image} in Docker on {here}, on 127.0.0.1 and without a password. It's removed with its \
                     data when its time is up."
                ),
                None,
            ),
            Some(reach) if reach.tailnet => (
                format!(
                    "Runs {image} in Docker on {}, on its Tailscale address ({}), so only your tailnet reaches it, \
                     with a password kept in {store}. It's removed with its data when its time is up.",
                    reach.host, reach.address
                ),
                None,
            ),
            Some(reach) => (
                format!(
                    "Runs {image} in Docker on {}, at {}, with a password kept in {store}. It's removed with \
                     its data when its time is up.",
                    reach.host, reach.address
                ),
                Some(format!(
                    "{} isn't a Tailscale address: anyone who reaches it can try the password.",
                    reach.address
                )),
            ),
        };
        let note = |icon: IconName, color: Hsla, text: SharedString| {
            h_flex()
                .gap_2()
                .items_start()
                .text_xs()
                .child(Icon::new(icon).xsmall().mt_0p5().text_color(color))
                .child(div().flex_1().min_w_0().text_color(color).child(text))
        };
        v_flex()
            .gap_3()
            .child(v_flex().gap_1p5().child(label("Engine")).child(engines))
            .child(v_flex().gap_1p5().child(label("Name")).child(Input::new(&self.name).small().disabled(busy)))
            .child(v_flex().gap_1p5().child(label("Keep it for")).child(lifetimes))
            .when(self.engine.has_schema(), |d| {
                d.child(
                    v_flex()
                        .gap_1p5()
                        .child(label("Start with"))
                        .child(start_menu)
                        .when(self.from.is_some(), |d| {
                            d.child(div().text_xs().text_color(theme.muted_foreground).child(
                                "Its tables, keys, indexes, views and routines: no rows. Nothing is written to it.",
                            ))
                        }),
                )
            })
            .when(!self.hosts.is_empty() || !self.host.is_empty(), |d| {
                d.child(
                    v_flex().gap_1p5().child(label("Run on")).child(host_menu).child(
                        div().text_xs().text_color(theme.muted_foreground).child("Agents' databases run there too."),
                    ),
                )
            })
            .child(note(IconName::Info, theme.muted_foreground, about.into()))
            .when_some(caution, |d, caution| d.child(note(IconName::TriangleAlert, theme.warning, caution.into())))
            .when_some(self.docker.clone().filter(|_| self.error.is_none()), |d, problem| {
                d.child(note(IconName::TriangleAlert, theme.warning, problem))
            })
            .when_some(self.error.clone(), |d, error| d.child(note(IconName::CircleX, theme.danger, error)))
            .child(
                h_flex()
                    .pt_1()
                    .gap_2()
                    .child(div().flex_1().text_xs().text_color(theme.muted_foreground).children(self.busy.clone()))
                    .child(
                        Button::new("disposable-cancel")
                            .label("Cancel")
                            .disabled(busy)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("disposable-create")
                            .primary()
                            .label("Create")
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                    ),
            )
    }
}
