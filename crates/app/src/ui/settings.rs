//! Preferences (⌘,), in three panes: General (appearance and theme, font
//! size, rows per page, safe mode, history), AI (the assistant's provider,
//! key, address and model) and Agents (the local MCP server). Changes apply
//! at once and are saved; API keys go to the keychain.

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, FocusableExt as _, Icon, Sizable as _, StyledExt as _,
        button::Button,
        checkbox::Checkbox,
        menu::{DropdownMenu as _, PopupMenuItem},
        h_flex,
        input::{Input, InputEvent, InputState},
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_ai::{Client, Provider};
use tm_store::{AgentChanges, Appearance, Settings};

use crate::{
    state::AppState,
    themes::{self, Palette},
};

/// A theme's colours in small squares: background, sidebar, accent and
/// two of its syntax colours.
fn swatches(p: &Palette, cx: &App) -> impl IntoElement {
    let mut colors = vec![p.background, p.raised, p.blue];
    if let Some(syntax) = &p.syntax {
        colors.extend([syntax.keyword, syntax.string]);
    } else {
        colors.extend([p.red, p.foreground]);
    }
    h_flex().gap_0p5().children(colors.into_iter().map(|c| {
        div()
            .size(px(12.))
            .rounded(px(3.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgb(c))
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    General,
    Ai,
    Agents,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Ai => "AI",
            Page::Agents => "Agents",
        }
    }

    /// The window's height for the pane.
    fn height(self) -> f32 {
        match self {
            Page::General => START_HEIGHT,
            Page::Ai => 450.,
            Page::Agents => 380.,
        }
    }
}

pub struct SettingsView {
    page: Page,
    page_size: Entity<InputState>,
    font_size: Entity<InputState>,
    agents_port: Entity<InputState>,
    ai_key: Entity<InputState>,
    ai_url: Entity<InputState>,
    ai_model: Entity<InputState>,
    /// The models the provider listed when last checked.
    ai_models: Vec<String>,
    /// What the last check found.
    ai_status: Option<(bool, SharedString)>,
    ai_checking: bool,
    drag: super::chrome::WindowDrag,
    _subscriptions: Vec<Subscription>,
}

/// The window's width, whichever pane shows.
pub const WIDTH: f32 = 560.;
/// Its height as it opens, on General.
pub const START_HEIGHT: f32 = 400.;

const APPEARANCES: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = AppState::settings(cx);
        let page_size = cx.new(|cx| InputState::new(window, cx).default_value(settings.page_size.to_string()));
        let font_size = cx.new(|cx| InputState::new(window, cx).default_value(settings.font_size.to_string()));
        let agents_port = cx.new(|cx| InputState::new(window, cx).default_value(settings.agents.port.to_string()));
        let commit = |field: fn(&mut Settings, &str)| {
            move |this: &mut Self, input: Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let text = input.read(cx).value().to_string();
                    let mut settings = AppState::settings(cx);
                    field(&mut settings, text.trim());
                    this.save(settings, window, cx);
                }
            }
        };
        let ai_key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let ai_url = cx.new(|cx| InputState::new(window, cx));
        let ai_model = cx.new(|cx| InputState::new(window, cx));
        let on_ai_field = |this: &mut Self, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                this.save_ai_fields(window, cx);
            }
        };
        let subscriptions = vec![
            cx.subscribe_in(&ai_key, window, move |this, _, event, window, cx| on_ai_field(this, event, window, cx)),
            cx.subscribe_in(&ai_url, window, move |this, _, event, window, cx| on_ai_field(this, event, window, cx)),
            cx.subscribe_in(&ai_model, window, move |this, _, event, window, cx| on_ai_field(this, event, window, cx)),
            cx.subscribe_in(&page_size, window, {
                let f = commit(|s, v| s.page_size = v.parse().unwrap_or(s.page_size));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            cx.subscribe_in(&font_size, window, {
                let f = commit(|s, v| s.font_size = v.parse().unwrap_or(s.font_size));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            cx.subscribe_in(&agents_port, window, {
                let f = commit(|s, v| s.agents.port = v.parse().unwrap_or(s.agents.port));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            // Whether the server started.
            cx.observe(&crate::agents::activity(cx), |_, _, cx| cx.notify()),
        ];
        let mut this = Self {
            page: Page::General,
            page_size,
            font_size,
            agents_port,
            ai_key,
            ai_url,
            ai_model,
            ai_models: Vec::new(),
            ai_status: None,
            ai_checking: false,
            drag: Default::default(),
            _subscriptions: subscriptions,
        };
        this.load_ai_fields(window, cx);
        this
    }

    fn show_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            window.resize(size(px(WIDTH), px(page.height())));
            cx.notify();
        }
    }

    /// Fill the AI fields from the provider's settings and key.
    fn load_ai_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ai = AppState::settings(cx).ai;
        self.ai_models.clear();
        self.ai_status = None;
        let Some(provider) = ai.provider else {
            return;
        };
        let key = if provider.takes_key() { AppState::store(cx).ai_key(provider).unwrap_or_default() } else { String::new() };
        let url = ai.base_urls.get(provider.id()).cloned().unwrap_or_default();
        let model = ai.models.get(provider.id()).cloned().unwrap_or_default();
        let key_hint = match provider {
            Provider::Anthropic => "sk-ant-…",
            Provider::Compatible => "If the server asks for one",
            _ => "Paste the key",
        };
        let url_hint = match provider.default_base_url() {
            "" => "https://host/v1",
            url => url,
        };
        let model_hint = match provider.default_model() {
            "" => "Check, then pick one",
            model => model,
        };
        self.ai_key.update(cx, |input, cx| {
            input.set_value(key, window, cx);
            input.set_placeholder(key_hint, window, cx);
        });
        self.ai_url.update(cx, |input, cx| {
            input.set_value(url, window, cx);
            input.set_placeholder(url_hint, window, cx);
        });
        self.ai_model.update(cx, |input, cx| {
            input.set_value(model, window, cx);
            input.set_placeholder(model_hint, window, cx);
        });
    }

    fn set_provider(&mut self, provider: Option<Provider>, window: &mut Window, cx: &mut Context<Self>) {
        let mut settings = AppState::settings(cx);
        settings.ai.provider = provider;
        self.save(settings, window, cx);
        self.load_ai_fields(window, cx);
    }

    /// Keep what the AI fields say: the key in the keychain, the rest in
    /// the settings.
    fn save_ai_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut settings = AppState::settings(cx);
        let Some(provider) = settings.ai.provider else {
            return;
        };
        let key = self.ai_key.read(cx).value().to_string();
        let store = AppState::store(cx);
        if provider.takes_key() && store.ai_key(provider).unwrap_or_default() != key.trim() {
            if let Err(err) = store.set_ai_key(provider, &key) {
                window.push_toast(Toast::error(format!("Could not keep the key in the Keychain: {err}")), cx);
            }
            self.ai_status = None;
        }
        settings.ai.set_base_url(provider, &self.ai_url.read(cx).value());
        settings.ai.set_model(provider, &self.ai_model.read(cx).value());
        if settings != AppState::settings(cx) {
            self.ai_status = None;
            self.save(settings, window, cx);
        }
        cx.notify();
    }

    /// Connect and list the provider's models.
    fn check_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_checking {
            return;
        }
        // A button takes no focus: what was typed hasn't been kept yet.
        self.save_ai_fields(window, cx);
        let ai = AppState::settings(cx).ai;
        let key = ai.provider.and_then(|p| AppState::store(cx).ai_key(p));
        let Some(client) = Client::from_settings(&ai, key) else {
            return;
        };
        self.ai_checking = true;
        self.ai_status = None;
        cx.notify();
        let model = client.model().to_string();
        let task = cx.background_spawn(async move { client.models() });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.ai_checking = false;
                this.ai_status = Some(match result {
                    Ok(models) => {
                        let count = models.len();
                        let note = if model.is_empty() && count > 0 {
                            ": pick one from the list".to_string()
                        } else if count > 0 && !models.contains(&model) {
                            format!(", but {model} isn't one of them")
                        } else {
                            String::new()
                        };
                        this.ai_models = models;
                        (note.is_empty() || note.starts_with(':'), format!("Connected · {count} model{}{note}", super::plural(count)).into())
                    }
                    Err(err) => (false, super::error_text(&err).into()),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn pick_model(&mut self, model: String, window: &mut Window, cx: &mut Context<Self>) {
        self.ai_model.update(cx, |input, cx| input.set_value(model, window, cx));
        self.save_ai_fields(window, cx);
        // It came from the list just checked.
        let count = self.ai_models.len();
        self.ai_status = Some((true, format!("Connected · {count} model{}", super::plural(count)).into()));
        cx.notify();
    }

    fn save(&mut self, settings: Settings, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(err) = AppState::set_settings(settings, cx) {
            window.push_toast(Toast::error(format!("Could not save preferences: {}", super::error_text(&err))), cx);
        }
        // Show the values as clamped.
        let saved = AppState::settings(cx);
        self.page_size.update(cx, |input, cx| input.set_value(saved.page_size.to_string(), window, cx));
        self.font_size.update(cx, |input, cx| input.set_value(saved.font_size.to_string(), window, cx));
        self.agents_port.update(cx, |input, cx| input.set_value(saved.agents.port.to_string(), window, cx));
        cx.notify();
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = AppState::settings(cx);
        // The window's title bar: the title centred, the bar moves the window.
        let title_bar = self.drag.area(
            h_flex()
                .id("preferences-bar")
                .h(px(super::chrome::BAR_HEIGHT))
                .flex_shrink_0()
                .justify_center()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().title_bar)
                .text_sm()
                .font_semibold()
                .child("Preferences"),
        );
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .relative()
            .child(title_bar)
            .child(self.render_panes(cx))
            .map(|this| match self.page {
                Page::General => this.child(self.render_fields(&settings, cx)),
                Page::Ai => this.child(self.render_ai(&settings, cx)),
                Page::Agents => this.child(self.render_agents(&settings, cx)),
            })
            .children(super::toast::layer(window, cx))
    }
}

impl SettingsView {
    /// The panes, as a Mac app's settings show them: an icon over a name.
    fn render_panes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = |page: Page, icon: IconName, cx: &mut Context<Self>| {
            let selected = self.page == page;
            v_flex()
                .id(page.title())
                .w(px(68.))
                .py_1()
                .gap_0p5()
                .items_center()
                .rounded(px(6.))
                .text_xs()
                .when(selected, |this| this.bg(cx.theme().secondary_active).text_color(cx.theme().foreground))
                .when(!selected, |this| {
                    this.text_color(cx.theme().muted_foreground).hover(|this| this.bg(cx.theme().secondary_hover))
                })
                .child(Icon::new(icon).size_5())
                .child(page.title())
                .on_click(cx.listener(move |this, _, window, cx| this.show_page(page, window, cx)))
        };
        h_flex()
            .flex_shrink_0()
            .justify_center()
            .gap_1()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(pane(Page::General, IconName::Settings, cx))
            .child(pane(Page::Ai, IconName::Sparkles, cx))
            .child(pane(Page::Agents, IconName::Bot, cx))
    }

    /// The local MCP server: on or off, its port, and what agents may change.
    fn render_agents(&self, settings: &Settings, cx: &mut Context<Self>) -> impl IntoElement {
        const CHANGES: [AgentChanges; 3] = [AgentChanges::Never, AgentChanges::Ask, AgentChanges::Allow];
        let label = |text: &'static str| {
            div().w(px(150.)).flex_shrink_0().text_right().text_sm().text_color(cx.theme().muted_foreground).child(text)
        };
        let hint = |text: SharedString, color: Hsla| div().pl(px(162.)).text_xs().text_color(color).child(text);
        let activity = crate::agents::activity(cx);
        let (url, error) = {
            let activity = activity.read(cx);
            (activity.url.clone(), activity.error.clone())
        };
        let muted = cx.theme().muted_foreground;
        let status: SharedString = match (&url, &error) {
            (Some(url), _) => format!("Agents connect to {url}").into(),
            (None, Some(error)) => format!("Not running: {error}").into(),
            (None, None) => "Agents such as Claude Code and Cursor connect over MCP. Passwords stay here.".into(),
        };
        let changes_ix = CHANGES.iter().position(|c| *c == settings.agents.changes).unwrap_or(1);
        let changes_hint: SharedString = match settings.agents.changes {
            AgentChanges::Never => "Agents only read; statements that change data are refused.",
            AgentChanges::Ask => "You allow or decline each change in Agent Activity.",
            AgentChanges::Allow => "Changes run without asking, except on connections tagged Production.",
        }
        .into();
        v_flex()
            .flex_1()
            .px_6()
            .py_5()
            .gap_3()
            .child(
                h_flex().gap_3().child(label("MCP server")).child(
                    Checkbox::new("agents-enabled")
                        .focus_ring(false)
                        .label("Let agents on this Mac use my connections")
                        .checked(settings.agents.enabled)
                        .on_click(cx.listener(|this, on: &bool, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.agents.enabled = *on;
                            this.save(settings, window, cx);
                        })),
                ),
            )
            .child(hint(status, if error.is_some() { cx.theme().danger } else { muted }))
            .child(
                h_flex()
                    .gap_3()
                    .child(label("Port"))
                    .child(div().w(px(90.)).child(Input::new(&self.agents_port).small()))
                    .child(div().text_xs().text_color(muted).child("on 127.0.0.1 only")),
            )
            .child(
                h_flex().gap_3().child(label("Changes to data")).child(
                    TabBar::new("agents-changes")
                        .segmented()
                        .small()
                        .child(Tab::new().label("Read only"))
                        .child(Tab::new().label("Ask"))
                        .child(Tab::new().label("Allow"))
                        .selected_index(changes_ix)
                        .on_click(cx.listener(|this, ix: &usize, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.agents.changes = CHANGES[*ix];
                            this.save(settings, window, cx);
                        })),
                ),
            )
            .child(hint(changes_hint, muted))
            .child(
                h_flex().gap_3().child(label("")).child(
                    Button::new("open-agents")
                        .small()
                        .label("Open Agent Activity")
                        .on_click(|_, window, cx| window.dispatch_action(Box::new(super::actions::ShowAgents), cx)),
                ),
            )
    }

    /// Who answers the assistant, with what key, at what address, and which
    /// model.
    fn render_ai(&self, settings: &Settings, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |text: &'static str| {
            div()
                .w(px(150.))
                .flex_shrink_0()
                .text_right()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let hint = |text: SharedString| {
            div()
                .pl(px(162.))
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let provider = settings.ai.provider;
        let view = cx.entity().downgrade();
        let provider_menu = Button::new("ai-provider")
            .outline()
            .small()
            .label(provider.map_or("Off", Provider::label))
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let item = |label: &'static str, choice: Option<Provider>| {
                    let view = view.clone();
                    PopupMenuItem::new(label).checked(provider == choice).on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.set_provider(choice, window, cx)).ok();
                    })
                };
                menu.item(item("Off", None))
                    .separator()
                    .label("In the cloud")
                    .item(item("Anthropic", Some(Provider::Anthropic)))
                    .item(item("OpenAI", Some(Provider::OpenAi)))
                    .item(item("Google Gemini", Some(Provider::Gemini)))
                    .item(item("OpenRouter", Some(Provider::OpenRouter)))
                    .separator()
                    .label("On this Mac")
                    .item(item("Ollama", Some(Provider::Ollama)))
                    .item(item("LM Studio", Some(Provider::LmStudio)))
                    .separator()
                    .item(item("OpenAI-compatible server", Some(Provider::Compatible)))
            });
        let mut page = v_flex().flex_1().px_6().py_5().gap_3().child(
            h_flex().gap_3().child(label("Provider")).child(provider_menu),
        );
        let Some(provider) = provider else {
            return page
                .child(hint("Pick a provider to ask about your schema, fix a failed query or explain a plan.".into()));
        };
        page = page.child(hint(
            match provider {
                Provider::Anthropic => "Claude Opus 5.5 unless you pick another model.",
                Provider::OpenRouter => "One key for many providers' models.",
                Provider::Ollama => "Start Ollama and pull a model first; nothing leaves this Mac.",
                Provider::LmStudio => "Start LM Studio's server and load a model first; nothing leaves this Mac.",
                Provider::Compatible => "vLLM, llama.cpp, LocalAI, a company gateway: any server with /v1/chat/completions.",
                Provider::OpenAi | Provider::Gemini => "",
            }
            .into(),
        ));
        if provider.takes_key() {
            page = page
                .child(
                    h_flex()
                        .gap_3()
                        .child(label("API key"))
                        .child(div().w(px(320.)).child(Input::new(&self.ai_key).small().mask_toggle())),
                )
                .child(hint("Kept in the macOS Keychain.".into()));
        }
        if provider.takes_base_url() {
            page = page.child(
                h_flex()
                    .gap_3()
                    .child(label("Address"))
                    .child(div().w(px(320.)).child(Input::new(&self.ai_url).small())),
            );
        }
        let models = self.ai_models.clone();
        let current = settings.ai.model(provider);
        let view = cx.entity().downgrade();
        let model_row = h_flex()
            .gap_3()
            .child(label("Model"))
            .child(div().w(px(220.)).child(Input::new(&self.ai_model).small()))
            .when(!models.is_empty(), |this| {
                this.child(
                    Button::new("ai-models")
                        .outline()
                        .small()
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |menu, _, _| {
                            models.iter().fold(menu.max_h(px(320.)).scrollable(true), |menu, model| {
                                let view = view.clone();
                                let model = model.clone();
                                menu.item(PopupMenuItem::new(model.clone()).checked(model == current).on_click(
                                    move |_, window, cx| {
                                        let model = model.clone();
                                        view.update(cx, |this, cx| this.pick_model(model, window, cx)).ok();
                                    },
                                ))
                            })
                        }),
                )
            })
            .child(
                Button::new("ai-check")
                    .outline()
                    .small()
                    .label("Check")
                    .loading(self.ai_checking)
                    .disabled(self.ai_checking)
                    .tooltip("Connect, and list the models it offers")
                    .on_click(cx.listener(|this, _, window, cx| this.check_ai(window, cx))),
            );
        page = page.child(model_row);
        if let Some((ok, message)) = &self.ai_status {
            let color = if *ok { cx.theme().success } else { cx.theme().danger };
            page = page.child(
                h_flex()
                    .pl(px(162.))
                    .gap_1p5()
                    .items_start()
                    .text_xs()
                    .text_color(color)
                    .child(
                        Icon::new(if *ok { IconName::CircleCheck } else { IconName::CircleX })
                            .size_3p5()
                            .mt(px(1.)),
                    )
                    .child(div().flex_1().min_w_0().child(message.clone())),
            );
        }
        let destination = if tm_ai::is_local_url(&settings.ai.base_url(provider)) {
            "It stays on this Mac".to_string()
        } else {
            format!("It goes to {}", provider.label())
        };
        page.child(div().flex_1()).child(
            h_flex()
                .gap_2()
                .items_start()
                .p_3()
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary)
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(IconName::Info).size_3p5().mt(px(1.)))
                .child(div().flex_1().min_w_0().child(format!(
                    "The assistant sends the connection's schema (table and column names and types) and \
                     what you write to it, never the rows. {destination}. Its queries run only when you run them."
                ))),
        )
    }

    /// The theme in use, and a menu of them all, each with its colours in
    /// the current appearance.
    fn theme_menu(&self, settings: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let dark = cx.theme().is_dark();
        let current = themes::find(&settings.theme).name;
        let view = cx.entity().downgrade();
        h_flex()
            .gap_2()
            .child(
                Button::new("theme")
                    .outline()
                    .small()
                    .label(current)
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, _| {
                        themes::THEMES.iter().fold(menu, |menu, theme| {
                            let view = view.clone();
                            let palette = theme.palette(dark);
                            menu.item(
                                PopupMenuItem::element(move |_, cx| {
                                    h_flex()
                                        .gap_3()
                                        .justify_between()
                                        .w(px(190.))
                                        .child(theme.name)
                                        .child(swatches(&palette, cx))
                                })
                                .checked(theme.name == current)
                                .on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| {
                                        let mut settings = AppState::settings(cx);
                                        settings.theme = theme.name.to_string();
                                        this.save(settings, window, cx);
                                    })
                                    .ok();
                                }),
                            )
                        })
                    }),
            )
            .child(swatches(&themes::find(current).palette(dark), cx))
            .into_any_element()
    }

    fn render_fields(&self, settings: &Settings, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_menu = self.theme_menu(settings, cx);
        let label = |text: &'static str| {
            div()
                .w(px(150.))
                .flex_shrink_0()
                .text_right()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let hint = |text: &'static str| {
            div()
                .pl(px(162.))
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let appearance_ix = APPEARANCES.iter().position(|a| *a == settings.appearance).unwrap_or(0);
        v_flex()
            .flex_1()
            .px_6()
            .py_5()
            .gap_3()
            .child(
                h_flex().gap_3().child(label("Appearance")).child(
                    TabBar::new("appearance")
                        .segmented()
                        .small()
                        .child(Tab::new().label("System"))
                        .child(Tab::new().label("Light"))
                        .child(Tab::new().label("Dark"))
                        .selected_index(appearance_ix)
                        .on_click(cx.listener(|this, ix: &usize, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.appearance = APPEARANCES[*ix];
                            this.save(settings, window, cx);
                        })),
                ),
            )
            .child(h_flex().gap_3().child(label("Theme")).child(theme_menu))
            .child(
                h_flex()
                    .gap_3()
                    .child(label("Font size"))
                    .child(div().w(px(80.)).child(Input::new(&self.font_size).small()))
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("points, for the grid and the SQL editor (9–24)")),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(label("Rows per page"))
                    .child(div().w(px(100.)).child(Input::new(&self.page_size).small())),
            )
            .child(hint("Applies to tables opened from now on."))
            .child(
                h_flex().gap_3().child(label("Safe mode")).child(
                    Checkbox::new("always-confirm").focus_ring(false)
                        .label("Ask before every change, on every connection")
                        .checked(settings.always_confirm)
                        .on_click(cx.listener(|this, on: &bool, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.always_confirm = *on;
                            this.save(settings, window, cx);
                        })),
                ),
            )
            .child(hint("Connections tagged Production always ask."))
            .child(
                h_flex().gap_3().child(label("History")).child(
                    Checkbox::new("record-history").focus_ring(false)
                        .label("Keep the queries I run")
                        .checked(settings.record_history)
                        .on_click(cx.listener(|this, on: &bool, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.record_history = *on;
                            this.save(settings, window, cx);
                        })),
                ),
            )
    }
}
