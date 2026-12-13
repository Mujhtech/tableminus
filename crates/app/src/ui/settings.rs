//! Preferences (⌘,), in panes: General (startup, notifications, rows per
//! page, history), Appearance (themes, fonts and colours; see
//! [`super::appearance`]), Editor (how the SQL editor helps while
//! typing), Security (safe mode), AI (the assistant's
//! provider, key, address and model), Agents (the local MCP server) and
//! About (the version, links and feedback).
//! Changes apply at once and are saved; API keys go to the keychain.

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        kbd::Kbd,
        menu::{DropdownMenu as _, PopupMenuItem},
        h_flex,
        input::{Input, InputEvent, InputState, NumberInput, NumberInputEvent, StepAction},
        switch::Switch,
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_ai::{Client, Provider};
use tm_core::{ParamStyle, SafeMode};
use tm_store::{
    AgentChanges, CompleteKey, CsvDelimiter, CsvQuoting, DataFolder, DecimalMark, LineBreak, Moved, Settings,
};

use super::actions::{self, SHORTCUTS, Shortcut, same_keys};
use super::system;
use crate::state::AppState;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    General,
    Appearance,
    Connections,
    Editor,
    Table,
    Keymap,
    Security,
    Ai,
    Agents,
    About,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Appearance => "Appearance",
            Page::Connections => "Connections",
            Page::Editor => "Editor",
            Page::Table => "Table",
            Page::Keymap => "Keymap",
            Page::Security => "Security",
            Page::Ai => "AI",
            Page::Agents => "Agents",
            Page::About => "About",
        }
    }
}

pub struct SettingsView {
    page: Page,
    page_size: Entity<InputState>,
    query_rows: Entity<InputState>,
    query_timeout: Entity<InputState>,
    estimate_over: Entity<InputState>,
    agents_port: Entity<InputState>,
    /// Tailscale logins let in besides the user's own machines.
    agents_logins: Entity<InputState>,
    /// The agents on this Mac, on the Agents pane.
    agent_setup: Entity<super::agent_setup::AgentSetup>,
    /// The Appearance pane, once shown.
    appearance: Option<Entity<super::appearance::AppearancePane>>,
    ai_key: Entity<InputState>,
    ai_url: Entity<InputState>,
    ai_model: Entity<InputState>,
    /// The models the provider listed when last checked.
    ai_models: Vec<String>,
    /// What the last check found.
    ai_status: Option<(bool, SharedString)>,
    ai_checking: bool,
    drag: super::chrome::WindowDrag,
    /// The window height last asked for, to fit the page.
    fitted: Rc<Cell<Option<Pixels>>>,
    /// The page, when taller than the window may be.
    scroll: ScrollHandle,
    /// The shortcut (by id) the next keys pressed go to, on Keymap.
    recording: Option<&'static str>,
    _recorder: Option<Subscription>,
    /// Why the keys just pressed weren't taken.
    key_note: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

/// The window's width, whichever pane shows: wider off macOS, whose
/// system fonts are wider, so every pane's name fits in a row.
pub const WIDTH: f32 = if super::system::MAC { 750. } else { 820. };
/// Its height as it opens, on General (each page then fits its own).
pub const START_HEIGHT: f32 = 561.;

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = AppState::settings(cx);
        // Their − and + step here, so a click is saved at once.
        let number = |value: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).default_value(value);
                input.set_step(None, window, cx);
                input
            })
        };
        let page_size = number(settings.page_size.to_string(), window, cx);
        let query_rows = number(settings.query_rows.to_string(), window, cx);
        let query_timeout = number(settings.query_timeout.to_string(), window, cx);
        let estimate_over = number(settings.estimate_rows_over.to_string(), window, cx);
        let agents_port = cx.new(|cx| InputState::new(window, cx).default_value(settings.agents.port.to_string()));
        let logins = settings.agents.tailnet_logins.join(", ");
        let agents_logins =
            cx.new(|cx| InputState::new(window, cx).placeholder("alex@example.com").default_value(logins));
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
            cx.subscribe_in(&query_rows, window, {
                let f = commit(|s, v| s.query_rows = v.parse().unwrap_or(s.query_rows));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            cx.subscribe_in(&query_timeout, window, {
                let f = commit(|s, v| s.query_timeout = v.parse().unwrap_or(s.query_timeout));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            cx.subscribe_in(&estimate_over, window, {
                let f = commit(|s, v| s.estimate_rows_over = v.parse().unwrap_or(s.estimate_rows_over));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            cx.subscribe_in(&estimate_over, window, |this, _, event: &NumberInputEvent, window, cx| {
                let NumberInputEvent::Step(action) = event;
                // By tenfolds: 100,000, 1,000,000, 10,000,000…; down from
                // 1,000 counts every table.
                let step = |n: u64| match *action == StepAction::Increment {
                    true => (n.max(100) * 10).min(1_000_000_000_000),
                    false if n <= 1_000 => 0,
                    false => n / 10,
                };
                this.change(|s| s.estimate_rows_over = step(s.estimate_rows_over), window, cx);
            }),
            cx.subscribe_in(&query_timeout, window, |this, _, event: &NumberInputEvent, window, cx| {
                let NumberInputEvent::Step(action) = event;
                let up = *action == StepAction::Increment;
                // In half minutes, from a round number; down from the first
                // is no limit.
                let step = |s: u64| if up { (s / 30 + 1) * 30 } else { s.saturating_sub(1) / 30 * 30 };
                this.change(|s| s.query_timeout = step(s.query_timeout), window, cx);
            }),
            cx.subscribe_in(&page_size, window, |this, _, event: &NumberInputEvent, window, cx| {
                let NumberInputEvent::Step(action) = event;
                let up = *action == StepAction::Increment;
                // In hundreds, from a round number.
                this.change(
                    |s| s.page_size = if up { (s.page_size / 100 + 1) * 100 } else { s.page_size.saturating_sub(1) / 100 * 100 },
                    window,
                    cx,
                );
            }),
            cx.subscribe_in(&query_rows, window, |this, _, event: &NumberInputEvent, window, cx| {
                let NumberInputEvent::Step(action) = event;
                let up = *action == StepAction::Increment;
                // In thousands, from a round number; down from the first
                // thousand is no limit.
                let step = |rows: usize| if up { (rows / 1000 + 1) * 1000 } else { rows.saturating_sub(1) / 1000 * 1000 };
                this.change(|s| s.query_rows = step(s.query_rows), window, cx);
            }),
            cx.subscribe_in(&agents_port, window, {
                let f = commit(|s, v| s.agents.port = v.parse().unwrap_or(s.agents.port));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            cx.subscribe_in(&agents_logins, window, {
                let f = commit(|s, v| {
                    let logins = v.split(',').map(str::trim).filter(|l| !l.is_empty());
                    s.agents.tailnet_logins = logins.map(String::from).collect();
                });
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            // Whether the server started.
            cx.observe(&crate::agents::activity(cx), |_, _, cx| cx.notify()),
            // How a check or a download goes, on About.
            cx.observe(&crate::updates::state(cx), |_, _, cx| cx.notify()),
        ];
        let mut this = Self {
            page: Page::General,
            page_size,
            query_rows,
            query_timeout,
            estimate_over,
            agents_port,
            agents_logins,
            agent_setup: cx.new(super::agent_setup::AgentSetup::new),
            appearance: None,
            ai_key,
            ai_url,
            ai_model,
            ai_models: Vec::new(),
            ai_status: None,
            ai_checking: false,
            drag: Default::default(),
            fitted: Rc::default(),
            scroll: ScrollHandle::new(),
            recording: None,
            _recorder: None,
            key_note: None,
            _subscriptions: subscriptions,
        };
        this.load_ai_fields(window, cx);
        this
    }

    /// The About pane, as the app menu's About TableMinus opens it.
    pub fn show_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_page(Page::About, window, cx);
    }

    fn show_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != page {
            // The window fits the new page as it draws.
            self.page = page;
            self.scroll.set_offset(point(px(0.), px(0.)));
            self.stop_recording(cx);
            if page == Page::Agents {
                self.agent_setup.update(cx, |setup, cx| setup.refresh(cx));
            }
            window.blur(cx);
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
                window.push_toast(Toast::error(format!("Could not keep the key in {}: {err}", system::pick("the Keychain", system::password_store()))), cx);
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

    /// Change one setting and save.
    fn change(&mut self, f: impl FnOnce(&mut Settings), window: &mut Window, cx: &mut Context<Self>) {
        let mut settings = AppState::settings(cx);
        f(&mut settings);
        self.save(settings, window, cx);
    }

    fn save(&mut self, settings: Settings, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(err) = AppState::set_settings(settings, cx) {
            window.push_toast(Toast::error(format!("Could not save preferences: {}", super::error_text(&err))), cx);
        }
        // Show the values as clamped.
        let saved = AppState::settings(cx);
        self.page_size.update(cx, |input, cx| input.set_value(saved.page_size.to_string(), window, cx));
        self.query_rows.update(cx, |input, cx| input.set_value(saved.query_rows.to_string(), window, cx));
        self.query_timeout.update(cx, |input, cx| input.set_value(saved.query_timeout.to_string(), window, cx));
        self.estimate_over.update(cx, |input, cx| input.set_value(saved.estimate_rows_over.to_string(), window, cx));
        self.agents_port.update(cx, |input, cx| input.set_value(saved.agents.port.to_string(), window, cx));
        let logins = saved.agents.tailnet_logins.join(", ");
        self.agents_logins.update(cx, |input, cx| input.set_value(logins, window, cx));
        cx.notify();
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = AppState::settings(cx);
        let sections = match self.page {
            Page::General => self.general(&settings, cx),
            Page::Appearance => {
                // Made as it is first shown: it measures every font.
                let pane = self.appearance.get_or_insert_with(|| cx.new(|cx| super::appearance::AppearancePane::new(window, cx)));
                vec![pane.clone().into_any_element()]
            }
            Page::Connections => self.connections(&settings, cx),
            Page::Editor => self.editor(&settings, cx),
            Page::Table => self.table(&settings, cx),
            Page::Keymap => self.keymap(&settings, cx),
            Page::Security => self.security(&settings, cx),
            Page::Ai => self.ai(&settings, cx),
            Page::Agents => self.agents(&settings, cx),
            Page::About => self.about(&settings, cx),
        };
        // The window takes the height of what the page shows.
        let fitted = self.fitted.clone();
        let scroll = self.scroll.clone();
        let content = v_flex()
            .px_5()
            .pt_4()
            .pb(px(PAD_BOTTOM))
            .gap_5()
            .children(sections)
            .on_children_prepainted(move |bounds, window, cx| {
                let Some(last) = bounds.last() else {
                    return;
                };
                // Where the page ends unscrolled; a long one scrolls.
                let bottom = last.bottom() - scroll.offset().y;
                let height = (bottom + px(PAD_BOTTOM)).ceil().clamp(px(MIN_HEIGHT), px(MAX_HEIGHT));
                if fitted.get() == Some(height) || (window.viewport_size().height - height).abs() < px(1.) {
                    return;
                }
                fitted.set(Some(height));
                window.defer(cx, move |window, _| window.resize(size(px(WIDTH), height)));
            });
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .relative()
            .child(self.render_chrome(window, cx))
            .child(div().id("page").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).child(content))
            .children(super::toast::layer(window, cx))
    }
}

/// A few words under the group before, as macOS puts them.
fn note(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div()
        .flex_shrink_0()
        .mt(px(-12.))
        .px_1()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
        .into_any_element()
}

/// Space under the last group.
const PAD_BOTTOM: f32 = 20.;
/// `path` with the home folder as `~` (on Windows, which has no `~`, as it
/// is).
fn tilde(path: &Path) -> String {
    let home = std::env::home_dir().filter(|_| !cfg!(windows));
    match home.and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// What moving `kind`'s data to `folder` did, in a line.
fn moved_note(kind: DataFolder, moved: &Moved, folder: &Path) -> String {
    let what = match kind {
        DataFolder::Queries => "History and favorites",
        DataFolder::Data => "Connections and the rest",
    };
    let name = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| tilde(folder));
    match moved.kept {
        0 => format!("{what} are kept in {name} now"),
        _ => format!("{what} are kept in {name} now, as it had them already"),
    }
}

/// The tallest the window grows to fit a page; longer ones scroll.
const MAX_HEIGHT: f32 = 760.;
/// The least it shrinks to for a short page: room for the tallest of its
/// menus (the AI provider's) to open below its button, not cut off.
const MIN_HEIGHT: f32 = 500.;

/// A setting: its name and what it does on the left, its control on the
/// right, as the Mac's own settings show them.
pub(super) struct Row {
    title: SharedString,
    description: Option<(SharedString, Option<Hsla>)>,
    /// Shown in place of a description.
    detail: Option<AnyElement>,
    control: Option<AnyElement>,
}

impl Row {
    pub(super) fn new(title: impl Into<SharedString>) -> Self {
        Self { title: title.into(), description: None, detail: None, control: None }
    }

    pub(super) fn description(mut self, text: impl Into<SharedString>) -> Self {
        self.description = Some((text.into(), None));
        self
    }

    /// A description in a colour of its own: an error, a success.
    fn status(mut self, text: impl Into<SharedString>, color: Hsla) -> Self {
        self.description = Some((text.into(), Some(color)));
        self
    }

    /// Something other than words under the title.
    fn detail(mut self, detail: impl IntoElement) -> Self {
        self.detail = Some(detail.into_any_element());
        self
    }

    pub(super) fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());
        self
    }
}

/// Rows in a rounded group, a hairline apart, under an optional heading.
/// A token as shown: its prefix and last four characters, enough to tell
/// it from another without showing it.
/// How long ago `at` was, in words: "just now", "5 minutes ago".
fn ago(at: jiff::Timestamp) -> String {
    let seconds = (jiff::Timestamp::now().as_second() - at.as_second()).max(0);
    let (count, unit) = match seconds {
        ..60 => return "just now".into(),
        ..3600 => (seconds / 60, "minute"),
        ..86_400 => (seconds / 3600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

/// The system TableMinus runs on, read once.
fn running_on() -> &'static str {
    static SYSTEM: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SYSTEM.get_or_init(crate::agents::system)
}

fn masked(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    match chars.len() > 10 {
        true => format!("{}…{}", chars[..3].iter().collect::<String>(), chars[chars.len() - 4..].iter().collect::<String>()),
        false => "…".into(),
    }
}

pub(super) fn section(heading: Option<&'static str>, rows: Vec<Row>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (muted, border) = (theme.muted_foreground, theme.border);
    v_flex()
        .flex_shrink_0()
        .gap_1p5()
        .when_some(heading, |this, heading| {
            this.child(div().px_1().text_xs().font_semibold().text_color(muted).child(heading))
        })
        .child(
            v_flex()
                .rounded(px(8.))
                .border_1()
                .border_color(border)
                .bg(theme.foreground.opacity(0.025))
                .children(rows.into_iter().enumerate().map(|(ix, row)| {
                    h_flex()
                        .min_h(px(46.))
                        .px_3()
                        .py_2()
                        .gap_4()
                        .when(ix > 0, |this| this.border_t_1().border_color(border))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(div().text_sm().child(row.title))
                                .when_some(row.description, |this, (text, color)| {
                                    this.child(div().text_xs().text_color(color.unwrap_or(muted)).child(text))
                                })
                                .when_some(row.detail, |this, detail| {
                                    this.child(div().text_xs().text_color(muted).child(detail))
                                }),
                        )
                        .children(row.control.map(|control| h_flex().flex_shrink_0().gap_2().child(control)))
                })),
        )
        .into_any_element()
}

impl SettingsView {
    /// The title bar and the panes under it, in one bar as on the Mac: the
    /// title names the pane shown.
    fn render_chrome(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = |page: Page, icon: IconName, cx: &mut Context<Self>| {
            let selected = self.page == page;
            v_flex()
                .id(page.title())
                // Wider where the system's font is (Linux's, say), not wrapped.
                .min_w(px(68.))
                .when(!super::system::MAC, |this| this.px_1p5())
                .pt_1()
                .pb_1()
                .gap_0p5()
                .items_center()
                .rounded(px(7.))
                .text_xs()
                .when(selected, |this| this.bg(cx.theme().secondary_active).text_color(cx.theme().foreground))
                .when(!selected, |this| {
                    this.text_color(cx.theme().muted_foreground)
                        .hover(|this| this.bg(cx.theme().secondary_hover).text_color(cx.theme().foreground))
                })
                .child(Icon::new(icon).size_5())
                .child(div().whitespace_nowrap().child(page.title()))
                // A pane, not a bare area: a press here doesn't move the window.
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .on_click(cx.listener(move |this, _, window, cx| this.show_page(page, window, cx)))
        };
        self.drag.area(
            v_flex()
                .id("preferences-bar")
                .flex_shrink_0()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().title_bar)
                .child(
                    h_flex()
                        // Level with the traffic lights, which centre in the bar.
                        .h(px(super::chrome::BAR_HEIGHT))
                        .relative()
                        .justify_center()
                        .text_sm()
                        .font_semibold()
                        .child(self.page.title())
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .right_0()
                                .h_full()
                                .child(super::chrome::window_buttons(None, window, cx)),
                        ),
                )
                .child(
                    h_flex()
                        .justify_center()
                        .gap_1()
                        .pb_2()
                        .child(pane(Page::General, IconName::Settings, cx))
                        .child(pane(Page::Appearance, IconName::Palette, cx))
                        .child(pane(Page::Connections, IconName::Database, cx))
                        .child(pane(Page::Editor, IconName::SquareCode, cx))
                        .child(pane(Page::Table, IconName::Table, cx))
                        .child(pane(Page::Keymap, IconName::Keyboard, cx))
                        .child(pane(Page::Security, IconName::ShieldCheck, cx))
                        .child(pane(Page::Ai, IconName::MessageSquareText, cx))
                        .child(pane(Page::Agents, IconName::Bot, cx))
                        .child(pane(Page::About, IconName::Info, cx)),
                ),
        )
    }

    /// What TableMinus is, which version, and where to read more or say
    /// what's wrong.
    fn about(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let muted = cx.theme().muted_foreground;
        let version = env!("CARGO_PKG_VERSION");
        let line = format!("TableMinus {version} · {}", running_on());
        let open = |id: &'static str, url: String| {
            Button::new(id).outline().small().label("Open").on_click(move |_, _, cx| cx.open_url(&url))
        };
        // A new issue with the version and system already written under it.
        let report = |id: &'static str, label: &'static str, kind: tm_mcp::FeedbackKind| {
            let line = line.clone();
            Button::new(id).outline().small().label(label).on_click(move |_, _, cx| {
                let issue = tm_mcp::Feedback { kind, title: String::new(), body: String::new(), engine: None };
                cx.open_url(&issue.issue_url(&line));
            })
        };
        let repository = env!("CARGO_PKG_REPOSITORY");
        let homepage = env!("CARGO_PKG_HOMEPAGE");
        let bare = |url: &'static str| url.trim_start_matches("https://");
        vec![
            v_flex()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .pt_2()
                .child(img(super::connections::app_icon()).size(px(96.)).mb_1())
                .child(div().text_xl().font_semibold().child("TableMinus"))
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(muted)
                        .child(format!("Version {version} on {}", running_on()))
                        .child(Button::new("about-copy").xsmall().link().label("Copy").on_click({
                            let line = line.clone();
                            move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(line.clone()));
                                window.push_toast(Toast::success("Copied the version"), cx);
                            }
                        })),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("A native, keyboard-driven database client written in Rust with GPUI"),
                )
                .into_any_element(),
            section(
                Some("Updates"),
                vec![
                    self.update_row(cx),
                    Row::new("Check automatically")
                        .description("At launch and once a day, from the releases on GitHub")
                        .control(Self::switch("check-updates", settings.check_updates, |s, on| s.check_updates = on, cx)),
                ],
                cx,
            ),
            section(
                None,
                vec![
                    Row::new("What's new")
                        .description(format!("The notes of version {version}"))
                        .control(open("about-notes", format!("{repository}/releases/tag/v{version}"))),
                    Row::new("Website").description(bare(homepage)).control(open("about-website", homepage.into())),
                    Row::new("Source code").description(bare(repository)).control(open("about-source", repository.into())),
                    Row::new("Feedback")
                        .description("A GitHub issue to fill in, with your version and system noted")
                        .control(
                            h_flex()
                                .gap_2()
                                .child(report("about-bug", "Report a Bug", tm_mcp::FeedbackKind::Bug))
                                .child(report("about-feature", "Request a Feature", tm_mcp::FeedbackKind::Feature)),
                        ),
                ],
                cx,
            ),
            div()
                .flex_shrink_0()
                .w_full()
                .text_center()
                .text_xs()
                .text_color(muted)
                .child("MIT License · © 2026 Muhideen Mujeeb Adeoye")
                .into_any_element(),
        ]
    }

    /// Where updating stands, and the next step.
    fn update_row(&self, cx: &mut Context<Self>) -> Row {
        use crate::updates::{self, Status};
        let state = updates::state(cx).read(cx);
        let current = updates::current();
        let checked = state.checked.map(ago).unwrap_or_default();
        let button = |id: &'static str, label: &'static str, primary: bool, act: fn(&mut App)| {
            let button = Button::new(id).small().label(label).on_click(move |_, _, cx| act(cx));
            if primary { button.primary() } else { button.outline() }
        };
        let check = || button("update-check", "Check Now", false, |cx| updates::check(true, cx));
        let page = |release: &updates::Release, label: &'static str| {
            let url = release.page.clone();
            Button::new("update-page").small().outline().label(label).on_click(move |_, _, cx| cx.open_url(&url))
        };
        match &state.status {
            Status::Idle => Row::new(format!("Version {current}"))
                .description("Not checked for a newer one since TableMinus opened")
                .control(check()),
            Status::Checking => Row::new("Checking for updates…")
                .description("Asking GitHub for the newest release")
                .control(Button::new("update-check").small().outline().label("Check Now").disabled(true)),
            Status::UpToDate => Row::new("TableMinus is up to date")
                .description(format!("Version {current} is the newest, checked {checked}"))
                .control(check()),
            Status::Available(release) => {
                let get = match updates::installs(release) {
                    true => button("update-download", "Download", true, updates::download),
                    false => button("update-download", "Download from GitHub", true, updates::download),
                };
                Row::new(format!("TableMinus {} is available", release.version))
                    .description(format!("You have version {current}"))
                    .control(h_flex().gap_2().child(page(release, "Release Notes")).child(get))
            }
            Status::Downloading { release, done, total } => {
                let mb = |bytes: u64| bytes as f64 / 1_000_000.;
                let so_far = match total {
                    Some(total) if *total > 0 => format!("{:.1} of {:.1} MB", mb(*done), mb(*total)),
                    _ => format!("{:.1} MB", mb(*done)),
                };
                Row::new(format!("Downloading TableMinus {}…", release.version)).description(so_far)
            }
            Status::Ready(release, _) => Row::new(format!("TableMinus {} is ready", release.version))
                .description("Downloaded and checked: TableMinus quits and opens the new version")
                .control(button("update-install", "Install and Relaunch", true, updates::install_and_relaunch)),
            Status::Installed(release) => Row::new(format!("TableMinus {} is installed", release.version))
                .description("It opens when TableMinus quits")
                .control(button("update-install", "Relaunch", true, updates::install_and_relaunch)),
            Status::Failed { release: None, message } => Row::new("Couldn't check for updates")
                .status(message.clone(), cx.theme().danger)
                .control(check()),
            Status::Failed { release: Some(release), message } => {
                Row::new(format!("TableMinus {} didn't install", release.version))
                    .status(message.clone(), cx.theme().danger)
                    .control(
                        h_flex()
                            .gap_2()
                            .child(page(release, "Download from GitHub"))
                            .child(button("update-download", "Try Again", true, updates::download)),
                    )
            }
        }
    }

    /// A number with − and + beside it.
    fn number(input: &Entity<InputState>, width: f32) -> impl IntoElement {
        div().w(px(width)).child(NumberInput::new(input).small())
    }

    fn general(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let switch = Self::switch;
        vec![
            section(
                Some("Startup"),
                vec![Row::new("Reopen connections at startup")
                    .description("Those open when TableMinus quit, each in its window, with its tabs")
                    .control(switch("reopen-at-startup", settings.reopen_at_startup, |s, on| s.reopen_at_startup = on, cx))],
                cx,
            ),
            section(
                Some("Notifications"),
                vec![
                    Row::new("When a query finishes")
                        .description(format!(
                            "If it took {} seconds or more and its window isn't in front",
                            crate::notify::LONG_QUERY.as_secs()
                        ))
                        .control(switch("notify-queries", settings.notify_queries, |s, on| s.notify_queries = on, cx)),
                    Row::new("When an agent asks to change data")
                        .description("If TableMinus is in the background; Allow and Decline from the notification")
                        .control(switch("notify-agents", settings.notify_agents, |s, on| s.notify_agents = on, cx)),
                ],
                cx,
            ),
            section(
                Some("Connections"),
                vec![
                    Row::new("Query timeout")
                        .description("Seconds a query tab may run before it is cancelled; 0 for no limit")
                        .control(Self::number(&self.query_timeout, 120.)),
                    Row::new("Keep connections alive")
                        .description(format!(
                            "Ping servers every {} seconds so idle connections stay open, unless a connection sets its own",
                            crate::state::KEEP_ALIVE_SECONDS
                        ))
                        .control(switch("keep-alive", settings.keep_alive, |s, on| s.keep_alive = on, cx)),
                ],
                cx,
            ),
            section(
                Some("Data"),
                vec![
                    Row::new("Rows per page")
                        .description("For tables opened from now on")
                        .control(Self::number(&self.page_size, 120.)),
                    Row::new("Query rows")
                        .description("The most rows a query shows; 0 shows them all")
                        .control(Self::number(&self.query_rows, 120.)),
                    Row::new("Query history")
                        .description("Keep the queries you run, to find them again in History")
                        .control(switch("record-history", settings.record_history, |s, on| s.record_history = on, cx)),
                ],
                cx,
            ),
        ]
    }

    /// A switch that sets one setting.
    fn switch(id: &'static str, on: bool, set: fn(&mut Settings, bool), cx: &mut Context<Self>) -> Switch {
        Switch::new(id)
            .checked(on)
            .on_click(cx.listener(move |this, on: &bool, window, cx| this.change(|s| set(s, *on), window, cx)))
    }

    /// How the SQL editor helps while typing, and how it indents.
    fn editor(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let typing = &settings.editor;
        let complete_ix = CompleteKey::ALL.iter().position(|k| *k == typing.complete_with).unwrap_or(0);
        let complete = CompleteKey::ALL.iter().fold(TabBar::new("complete-with").segmented().small(), |bar, key| {
            bar.child(Tab::new().label(key.label()))
        });
        let complete = complete.selected_index(complete_ix).on_click(cx.listener(|this, ix: &usize, window, cx| {
            this.change(|s| s.editor.complete_with = CompleteKey::ALL[*ix], window, cx)
        }));
        let indent_with = TabBar::new("indent-with")
            .segmented()
            .small()
            .child(Tab::new().label("Spaces"))
            .child(Tab::new().label("Tabs"))
            .selected_index(typing.hard_tabs as usize)
            .on_click(cx.listener(|this, ix: &usize, window, cx| this.change(|s| s.editor.hard_tabs = *ix == 1, window, cx)));
        let width = typing.indent_width;
        let view = cx.entity().downgrade();
        let widths = Button::new("indent-width")
            .outline()
            .small()
            .label(format!("{width} spaces"))
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                [2u8, 4, 8].into_iter().fold(menu, |menu, n| {
                    let view = view.clone();
                    menu.item(PopupMenuItem::new(format!("{n} spaces")).checked(n == width).on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.change(|s| s.editor.indent_width = n, window, cx)).ok();
                    }))
                })
            });
        let style = typing.param_style;
        let view = cx.entity().downgrade();
        let styles = Button::new("param-style")
            .outline()
            .small()
            .label(style.label())
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                ParamStyle::ALL.into_iter().fold(menu, |menu, choice| {
                    let view = view.clone();
                    menu.item(PopupMenuItem::new(choice.label()).checked(choice == style).on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.change(|s| s.editor.param_style = choice, window, cx)).ok();
                    }))
                })
            });
        let sigil = style.sigil() as char;
        let example = div()
            .font_family(cx.theme().mono_font_family.clone())
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(format!("SELECT * FROM users WHERE id = {sigil}id"));
        let tab_says = if typing.hard_tabs {
            format!("Tab types a tab, {width} spaces wide; Format SQL indents with them too")
        } else {
            format!("Tab types {width} spaces; Format SQL indents by as many")
        };
        vec![
            section(
                Some("SQL editor"),
                vec![
                    Row::new("Save query files as you type")
                        .description(system::pick(
                            "A query opened from or saved to a .sql file writes back to it; ⌘S does otherwise",
                            "A query opened from or saved to a .sql file writes back to it; Ctrl+S does otherwise",
                        ))
                        .control(Self::switch("autosave-files", typing.autosave_files, |s, on| {
                            s.editor.autosave_files = on
                        }, cx)),
                    Row::new("Keywords in capitals")
                        .description("SELECT, FROM, WHERE… as a space or bracket follows them")
                        .control(Self::switch("uppercase-keywords", typing.uppercase_keywords, |s, on| {
                            s.editor.uppercase_keywords = on
                        }, cx)),
                    Row::new("Close brackets and quotes")
                        .description("Typing ( or ' types its closing one too")
                        .control(Self::switch("close-pairs", typing.close_pairs, |s, on| s.editor.close_pairs = on, cx)),
                    Row::new("Complete with").description("The keys that take a suggestion").control(complete),
                ],
                cx,
            ),
            section(
                Some("Indentation"),
                vec![Row::new("Indent with").description(tab_says).control(h_flex().gap_2().child(indent_with).child(widths))],
                cx,
            ),
            section(
                Some("Query parameters"),
                vec![
                    Row::new("Ask for parameters")
                        .description(format!("Before a query runs, a field for each {sigil}name in it"))
                        .control(Self::switch("query-params", typing.params, |s, on| s.editor.params = on, cx)),
                    Row::new("Look in quoted text too")
                        .description(format!("'{sigil}name' inside a string counts as one"))
                        .control(Self::switch("params-in-strings", typing.params_in_strings, |s, on| {
                            s.editor.params_in_strings = on
                        }, cx)),
                    Row::new("Parameters look like").control(styles),
                    Row::new("Example").control(example),
                ],
                cx,
            ),
        ]
    }

    /// Rows as tables show them and CSV writes them.
    fn table(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let csv = settings.csv;
        let delimiters = CsvDelimiter::ALL
            .iter()
            .fold(TabBar::new("csv-delimiter").segmented().small(), |bar, d| bar.child(Tab::new().label(d.label())))
            .selected_index(CsvDelimiter::ALL.iter().position(|d| *d == csv.delimiter).unwrap_or(0))
            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                this.change(|s| s.csv.delimiter = CsvDelimiter::ALL[*ix], window, cx)
            }));
        let view = cx.entity().downgrade();
        let quoting = Button::new("csv-quoting")
            .outline()
            .small()
            .label(csv.quoting.label())
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                CsvQuoting::ALL.into_iter().fold(menu, |menu, choice| {
                    let view = view.clone();
                    menu.item(PopupMenuItem::new(choice.label()).checked(choice == csv.quoting).on_click(
                        move |_, window, cx| {
                            view.update(cx, |this, cx| this.change(|s| s.csv.quoting = choice, window, cx)).ok();
                        },
                    ))
                })
            });
        let line_breaks = LineBreak::ALL
            .iter()
            .fold(TabBar::new("csv-line-break").segmented().small(), |bar, b| bar.child(Tab::new().label(b.label())))
            .selected_index(LineBreak::ALL.iter().position(|b| *b == csv.line_break).unwrap_or(0))
            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                this.change(|s| s.csv.line_break = LineBreak::ALL[*ix], window, cx)
            }));
        let decimals = TabBar::new("csv-decimal")
            .segmented()
            .small()
            .child(Tab::new().label("1.5"))
            .child(Tab::new().label("1,5"))
            .selected_index((csv.decimal == DecimalMark::Comma) as usize)
            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                let mark = if *ix == 1 { DecimalMark::Comma } else { DecimalMark::Dot };
                this.change(|s| s.csv.decimal = mark, window, cx)
            }));
        // A row as it would be written, tabs shown as arrows.
        let sample = tm_export::export(
            tm_export::Format::Csv,
            &["id".into(), "name".into(), "price".into()],
            &[vec![tm_core::Value::Int(1), tm_core::Value::from("Lovelace, Ada"), tm_core::Value::Float(9.5)]],
            &tm_export::Options { csv: super::export::csv_style(cx), ..Default::default() },
        );
        let example = v_flex()
            .items_end()
            .font_family(cx.theme().mono_font_family.clone())
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .children(
                sample
                    .split(csv.line_break.text())
                    .filter(|line| !line.is_empty())
                    .map(|line| line.replace('\t', "→").to_string()),
            );
        vec![
            section(
                Some("Rows"),
                vec![
                    Row::new("Row numbers")
                        .description("Down the left of tables and query results; clicking one selects its row")
                        .control(Self::switch("row-numbers", settings.row_numbers, |s, on| s.row_numbers = on, cx)),
                    Row::new("Estimate the count above")
                        .description("Rows, by PostgreSQL's or MySQL's statistics; 0 always counts")
                        .control(Self::number(&self.estimate_over, 140.)),
                ],
                cx,
            ),
            section(
                Some("CSV"),
                vec![
                    Row::new("Delimiter").control(delimiters),
                    Row::new("Quotes")
                        .description("Those holding the delimiter, a quote or a line break always are")
                        .control(quoting),
                    Row::new("Line breaks").description("\\r\\n is what Excel and RFC 4180 expect").control(line_breaks),
                    Row::new("Decimal mark").control(decimals),
                    Row::new("Example").description("For Copy as CSV and CSV exports").control(example),
                ],
                cx,
            ),
        ]
    }

    /// Where data is kept.
    fn connections(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let store = AppState::store(cx);
        let folder_row = |kind: DataFolder, label: &'static str, holds: &str, cx: &mut Context<Self>| {
            let at = tilde(&store.folder(kind, settings));
            Row::new(label).description(format!("{holds} · {at}")).control(
                Button::new(match kind {
                    DataFolder::Queries => "choose-queries-folder",
                    DataFolder::Data => "choose-data-folder",
                })
                .outline()
                .small()
                .label("Choose…")
                .on_click(cx.listener(move |this, _, window, cx| this.choose_folder(kind, window, cx))),
            )
        };
        let custom = !settings.queries_folder.is_empty() || !settings.data_folder.is_empty();
        let mut rows = vec![
            folder_row(DataFolder::Queries, "Queries and history", "History and favorites", cx),
            folder_row(DataFolder::Data, "Everything else", "Connections, open tabs, migrations and chats", cx),
        ];
        if custom {
            rows.push(
                Row::new("Back with the settings").description(tilde(store.dir())).control(
                    Button::new("restore-folders").outline().small().label("Restore Defaults").on_click(cx.listener(
                        |this, _, window, cx| {
                            let settings = AppState::settings(cx);
                            if !settings.queries_folder.is_empty() {
                                this.move_data(DataFolder::Queries, None, window, cx);
                            }
                            if !settings.data_folder.is_empty() {
                                this.move_data(DataFolder::Data, None, window, cx);
                            }
                        },
                    )),
                ),
            );
        }
        let mut sources = vec![Row::new(system::this_machine_label()).description("The connections kept in the data folder above")];
        for (ix, folder) in settings.connection_folders.iter().enumerate() {
            let path = PathBuf::from(folder);
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| folder.clone());
            let folder = folder.clone();
            sources.push(Row::new(name).description(tilde(&path)).control(
                Button::new(("remove-source", ix)).outline().small().label("Remove").on_click(cx.listener(
                    move |this, _, window, cx| {
                        let folder = folder.clone();
                        this.change(|s| s.connection_folders.retain(|f| *f != folder), window, cx);
                    },
                )),
            ));
        }
        sources.push(
            Row::new("Add a folder")
                .description("Its connections are listed apart; a folder without any starts empty")
                .control(
                    Button::new("add-source")
                        .outline()
                        .small()
                        .label("Choose…")
                        .on_click(cx.listener(|this, _, window, cx| this.add_source(window, cx))),
                ),
        );
        vec![
            section(Some("Data folders"), rows, cx),
            note(
                system::pick(
                    "A folder in Dropbox or iCloud Drive shares them between Macs. Moving copies over what the folder \
                     lacks and uses what it has; settings and passwords stay on this Mac.",
                    "A folder in Dropbox or OneDrive shares them between computers. Moving copies over what the \
                     folder lacks and uses what it has; settings and passwords stay on this computer.",
                ),
                cx,
            ),
            section(Some("Connection sources"), sources, cx),
            note(
                system::pick(
                    "Each folder shows under Sources on the connections screen: a team's shared connections, say. \
                     Passwords stay in each Mac's keychain.",
                    "Each folder shows under Sources on the connections screen: a team's shared connections, say. \
                     Passwords stay on each computer.",
                ),
                cx,
            ),
        ]
    }

    /// Ask for a folder of connections to list beside this Mac's.
    fn add_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let folder = folder.to_string_lossy().into_owned();
            this.update_in(cx, |this, window, cx| {
                this.change(
                    |s| {
                        if !s.connection_folders.contains(&folder) {
                            s.connection_folders.push(folder)
                        }
                    },
                    window,
                    cx,
                )
            })
            .ok();
        })
        .detach();
    }

    fn choose_folder(&mut self, kind: DataFolder, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Use".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.move_data(kind, Some(folder), window, cx)).ok();
        })
        .detach();
    }

    /// Keep `kind`'s data in `to` (None: with the settings) from now on,
    /// after copying over what it lacks.
    fn move_data(&mut self, kind: DataFolder, to: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let target = to.clone().unwrap_or_else(|| store.dir().to_path_buf());
        let copy = cx.background_spawn({
            let target = target.clone();
            async move { store.copy_data(kind, &target) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let copied = copy.await;
            this.update_in(cx, |this, window, cx| match copied {
                Ok(moved) => {
                    let named = to.map(|folder| folder.to_string_lossy().into_owned()).unwrap_or_default();
                    this.change(
                        |s| match kind {
                            DataFolder::Queries => s.queries_folder = named,
                            DataFolder::Data => s.data_folder = named,
                        },
                        window,
                        cx,
                    );
                    window.push_toast(Toast::success(moved_note(kind, &moved, &target)), cx);
                }
                Err(err) => window.push_toast(
                    Toast::error(format!("Couldn't use that folder: {}", super::error_text(&err))),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    /// The shortcuts that can be changed, by group.
    fn keymap(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let hint = self
            .key_note
            .clone()
            .unwrap_or_else(|| "Click a shortcut, then press the new keys. Delete clears it, Escape cancels.".into());
        let warn = self.key_note.is_some();
        let mut out = vec![
            div()
                .text_sm()
                .text_color(if warn { cx.theme().danger } else { cx.theme().muted_foreground })
                .child(hint)
                .into_any_element(),
        ];
        for group in [actions::NAVIGATE, actions::TABLE_GRID, actions::SQL_EDITOR] {
            let rows = SHORTCUTS
                .iter()
                .enumerate()
                .filter(|(_, shortcut)| shortcut.group == group)
                .map(|(ix, shortcut)| self.shortcut_row(ix, shortcut, settings, cx))
                .collect();
            out.push(section(Some(group), rows, cx));
        }
        out
    }

    /// A shortcut's keys, as a button that records new ones, and a way
    /// back to its own when changed.
    fn shortcut_row(&self, ix: usize, shortcut: &'static Shortcut, settings: &Settings, cx: &mut Context<Self>) -> Row {
        let id = shortcut.id();
        let keys = shortcut.keys_in(&settings.keymap);
        let os = cx.platform_info().os;
        let shown = |keys: &[String]| match keys {
            [] => "None".to_string(),
            keys => keys
                .iter()
                .filter_map(|k| Keystroke::parse_with_os(k, os).ok())
                .map(|k| Kbd::format(&k))
                .collect::<Vec<_>>()
                .join("  "),
        };
        let recording = self.recording == Some(id);
        let keys_button = Button::new(("keys", ix))
            .outline()
            .small()
            .min_w(px(110.))
            .label(if recording { "Press keys…".to_string() } else { shown(&keys) })
            .selected(recording)
            .on_click(cx.listener(move |this, _, window, cx| match this.recording == Some(id) {
                true => this.stop_recording(cx),
                false => this.record(id, window, cx),
            }));
        let own: Vec<String> = shortcut.keys.iter().map(|k| k.to_string()).collect();
        let reset = settings.keymap.contains_key(id).then(|| {
            Button::new(("reset-keys", ix))
                .ghost()
                .xsmall()
                .icon(IconName::RotateCcw)
                .tooltip(format!("Back to {}", shown(&own)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.change(|s| _ = s.keymap.remove(id), window, cx);
                }))
        });
        // Another shortcut on the same keys where this one works too.
        let clash = SHORTCUTS.iter().find(|other| {
            other.id() != id
                && shortcut.shares_context(other)
                && other.keys_in(&settings.keymap).iter().any(|k| keys.iter().any(|mine| same_keys(k, mine, os)))
        });
        let row = Row::new(shortcut.label);
        let row = match clash {
            Some(other) => row.description(format!("{} has these keys too", other.label)),
            None => row,
        };
        row.control(h_flex().gap_1().children(reset).child(keys_button))
    }

    /// Take the next keys pressed in this window as shortcut `id`'s, before
    /// they do what they do now.
    fn record(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let here = window.window_handle();
        let view = cx.entity().downgrade();
        self.recording = Some(id);
        self.key_note = None;
        self._recorder = Some(cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() != here {
                return;
            }
            cx.stop_propagation();
            let keystroke = event.keystroke.clone();
            view.update(cx, |this, cx| this.take_keys(keystroke, window, cx)).ok();
        }));
        cx.notify();
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording.take().is_some() {
            self._recorder = None;
            cx.notify();
        }
    }

    /// Keys pressed while recording: the shortcut's new keys, none
    /// (Delete), or no change (Escape).
    fn take_keys(&mut self, keystroke: Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.recording else {
            return;
        };
        let held = keystroke.modifiers;
        let bare = !(held.platform || held.control || held.alt);
        let key = keystroke.key.as_str();
        let function_key = key.len() > 1 && key.starts_with('f') && key[1..].parse::<u8>().is_ok();
        match key {
            "escape" if bare => {}
            "backspace" | "delete" if bare => self.change(|s| _ = s.keymap.insert(id.into(), String::new()), window, cx),
            // A bare key would be typed rather than typing in the editor.
            _ if bare && !function_key => {
                self.key_note = Some(
                    system::pick(
                        "Hold ⌘, ⌃ or ⌥ with the key (F-keys need none), or press Escape",
                        "Hold Ctrl or Alt with the key (F-keys need none), or press Escape",
                    )
                    .into(),
                );
                cx.notify();
                return;
            }
            _ => {
                let os = cx.platform_info().os;
                let keys = keystroke.unparse(os);
                let own = SHORTCUTS
                    .iter()
                    .find(|s| s.id() == id)
                    .is_some_and(|s| matches!(s.keys, [own] if same_keys(own, &keys, os)));
                self.change(
                    |s| match own {
                        true => _ = s.keymap.remove(id),
                        false => _ = s.keymap.insert(id.into(), keys),
                    },
                    window,
                    cx,
                );
            }
        }
        self.key_note = None;
        self.stop_recording(cx);
    }

    /// Safe mode: the level new connections start with, and when to ask
    /// regardless.
    fn security(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let current = SafeMode::named(&settings.default_safe_mode);
        let muted = cx.theme().muted_foreground;
        let view = cx.entity().downgrade();
        let levels = Button::new("default-safe-mode")
            .outline()
            .small()
            .label(current.label())
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                SafeMode::CHOICES.iter().fold(menu, |menu, (word, _)| {
                    let (view, mode) = (view.clone(), SafeMode::named(word));
                    menu.item(
                        PopupMenuItem::element(move |_, _| {
                            v_flex()
                                .py_0p5()
                                .child(mode.label())
                                .child(div().text_xs().text_color(muted).child(mode.about()))
                        })
                        .checked(mode == current)
                        .on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| this.change(|s| s.default_safe_mode = word.to_string(), window, cx))
                                .ok();
                        }),
                    )
                })
            });
        vec![
            section(
                Some("Safe mode"),
                vec![
                    Row::new("Safe mode for new connections").description(current.about()).control(levels),
                    Row::new("Warn before UPDATE or DELETE without WHERE")
                        .description("Where the safe mode would run it at once. Alert and password levels always point them out.")
                        .control(Self::switch("warn-without-where", settings.warn_without_where, |s, on| {
                            s.warn_without_where = on
                        }, cx)),
                    Row::new("Confirm changes on every connection")
                        .description("On connections whose safe mode is By tag, not only those tagged Production")
                        .control(Self::switch("always-confirm", settings.always_confirm, |s, on| s.always_confirm = on, cx)),
                ],
                cx,
            ),
            note(
                "Each connection keeps its own safe mode, under Advanced in its settings. Changing this one \
                 changes only the connections you add from now on.",
                cx,
            ),
        ]
    }

    /// The local MCP server: on or off, its port, and what agents may change.
    fn agents(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        const CHANGES: [AgentChanges; 3] = [AgentChanges::Never, AgentChanges::Ask, AgentChanges::Allow];
        let (url, error, far, far_error) = {
            let activity = crate::agents::activity(cx);
            let activity = activity.read(cx);
            (activity.url.clone(), activity.error.clone(), activity.tailnet_url.clone(), activity.tailnet_error.clone())
        };
        let server = Row::new("Let agents use your connections").control(
            Switch::new("agents-enabled")
                .checked(settings.agents.enabled)
                .on_click(cx.listener(|this, on: &bool, window, cx| this.change(|s| s.agents.enabled = *on, window, cx))),
        );
        let server = match (url, error) {
            (Some(url), _) => server.detail(
                h_flex()
                    .gap_1p5()
                    .child(div().size(px(6.)).rounded_full().bg(cx.theme().success))
                    .child("Listening on")
                    .child(div().font_family(cx.theme().mono_font_family.clone()).child(url)),
            ),
            (None, Some(error)) => server.status(format!("Not running: {error}"), cx.theme().danger),
            (None, None) => server.description(format!(
                "Claude Code, Cursor and other agents on {} connect over MCP. Passwords stay here.",
                system::this_machine()
            )),
        };
        let token = Row::new("Require a token").control(
            Switch::new("agents-token")
                .checked(settings.agents.require_token)
                .disabled(!settings.agents.enabled)
                .on_click(cx.listener(|this, on: &bool, window, cx| {
                    let on = *on;
                    // Made the first time, and kept: agents set up with it
                    // go on working when it is turned on again.
                    let token = AppState::settings(cx).agents.token;
                    let token = match token.trim().is_empty() && on {
                        true => match tm_mcp::new_token() {
                            Some(token) => token,
                            None => {
                                window.push_toast(Toast::error("Could not make a token: no randomness to make it from"), cx);
                                return;
                            }
                        },
                        false => token,
                    };
                    this.change(|s| (s.agents.require_token, s.agents.token) = (on, token), window, cx);
                })),
        );
        let token = match settings.agents.required_token() {
            Some(required) => {
                let copied = required.to_string();
                token.detail(
                    h_flex()
                        .gap_2()
                        .child(div().font_family(cx.theme().mono_font_family.clone()).child(masked(required)))
                        .child(Button::new("agents-token-copy").xsmall().link().label("Copy").on_click(
                            move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                                window.push_toast(Toast::success("Copied the token"), cx);
                            },
                        ))
                        .child(Button::new("agents-token-new").xsmall().link().label("New Token").on_click(
                            cx.listener(|this, _, window, cx| {
                                let Some(token) = tm_mcp::new_token() else {
                                    return;
                                };
                                this.change(|s| s.agents.token = token, window, cx);
                                window.push_toast(
                                    Toast::success("New token: update the agents below, or they can't connect"),
                                    cx,
                                );
                            }),
                        )),
                )
            }
            None => token.description(
                "Agents send it with each request, and are turned away without it. Add, below, gives it to them.",
            ),
        };
        let tailnet = Row::new("Let agents on your tailnet in").control(
            Switch::new("agents-tailnet")
                .checked(settings.agents.tailnet)
                .disabled(!settings.agents.enabled)
                .on_click(cx.listener(|this, on: &bool, window, cx| this.change(|s| s.agents.tailnet = *on, window, cx))),
        );
        let mono = cx.theme().mono_font_family.clone();
        let tailnet = match (settings.agents.enabled && settings.agents.tailnet, far, far_error) {
            (true, Some(far), _) => tailnet.detail(
                h_flex()
                    .gap_1p5()
                    .child(div().size(px(6.)).rounded_full().bg(cx.theme().success))
                    .child("Listening on")
                    .child(div().font_family(mono).child(far)),
            ),
            (true, None, Some(why)) => tailnet.detail(
                h_flex()
                    .gap_2()
                    .child(div().text_color(cx.theme().warning).child(format!("Not on the tailnet: {why}")))
                    .child(
                        Button::new("agents-tailnet-retry")
                            .xsmall()
                            .link()
                            .label("Try Again")
                            .on_click(|_, _, cx| crate::agents::retry(cx)),
                    ),
            ),
            _ => tailnet.description(
                "Agents on your other machines connect through Tailscale, on the same port. Their changes always ask.",
            ),
        };
        let logins = Row::new("Also let in")
            .description("Tailscale logins besides yours, separated by commas: your own machines always may")
            .control(div().w(px(220.)).child(Input::new(&self.agents_logins).small()));
        let changes_ix = CHANGES.iter().position(|c| *c == settings.agents.changes).unwrap_or(1);
        let changes = TabBar::new("agents-changes")
            .segmented()
            .small()
            .child(Tab::new().label("Read only"))
            .child(Tab::new().label("Ask"))
            .child(Tab::new().label("Allow"))
            .selected_index(changes_ix)
            .on_click(cx.listener(|this, ix: &usize, window, cx| this.change(|s| s.agents.changes = CHANGES[*ix], window, cx)));
        let changes_hint = match settings.agents.changes {
            AgentChanges::Never => "Agents only read: changes to data and to your metrics boards are refused",
            AgentChanges::Ask => "You allow or decline each one in Agent Activity",
            AgentChanges::Allow if settings.agents.tailnet => {
                "They run without asking, except on connections tagged Production and from other machines"
            }
            AgentChanges::Allow => "They run without asking, except on connections tagged Production",
        };
        vec![
            section(
                Some("MCP server"),
                vec![
                    server,
                    Row::new("Port")
                        .description(match settings.agents.tailnet {
                            false => system::pick(
                                "On 127.0.0.1, so only this Mac can connect",
                                "On 127.0.0.1, so only this computer can connect",
                            ),
                            true => system::pick(
                                "On 127.0.0.1, and on this Mac's tailnet address for the machines let in below",
                                "On 127.0.0.1, and on this computer's tailnet address for the machines let in below",
                            ),
                        })
                        .control(div().w(px(96.)).child(Input::new(&self.agents_port).small())),
                    token,
                ],
                cx,
            ),
            self.agent_setup.clone().into_any_element(),
            section(Some("Other machines"), vec![tailnet, logins], cx),
            section(
                Some("Permissions"),
                vec![Row::new("Changes to data").description(changes_hint).control(changes)],
                cx,
            ),
            section(
                None,
                vec![Row::new("Agent Activity").description("Who is connected, and every call as it happens").control(
                    Button::new("open-agents")
                        .small()
                        .label("Open")
                        .tooltip_with_action("Open Agent Activity", &super::actions::ShowAgents, None)
                        .on_click(|_, window, cx| window.dispatch_action(Box::new(super::actions::ShowAgents), cx)),
                )],
                cx,
            ),
        ]
    }

    /// Who answers the assistant, with what key, at what address, and which
    /// model.
    fn ai(&self, settings: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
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
                    .label(system::pick("On this Mac", "On this computer"))
                    .item(item("Ollama", Some(Provider::Ollama)))
                    .item(item("LM Studio", Some(Provider::LmStudio)))
                    .separator()
                    .item(item("OpenAI-compatible server", Some(Provider::Compatible)))
            });
        let about = match provider {
            None => "Ask about your schema, fix a failed query or explain a plan",
            Some(Provider::Anthropic) => "Claude Opus 5.5 unless you pick another model",
            Some(Provider::OpenAi) => "OpenAI's models, with your OpenAI key",
            Some(Provider::Gemini) => "Google's Gemini models, with a key from AI Studio",
            Some(Provider::OpenRouter) => "One key for many providers' models",
            Some(Provider::Ollama) => system::pick(
                "Start Ollama and pull a model first; nothing leaves this Mac",
                "Start Ollama and pull a model first; nothing leaves this computer",
            ),
            Some(Provider::LmStudio) => system::pick(
                "Start LM Studio's server and load a model first; nothing leaves this Mac",
                "Start LM Studio's server and load a model first; nothing leaves this computer",
            ),
            Some(Provider::Compatible) => "vLLM, llama.cpp, LocalAI or a company gateway: any server that speaks OpenAI's API",
        };
        let mut sections =
            vec![section(Some("Assistant"), vec![Row::new("Provider").description(about).control(provider_menu)], cx)];
        let Some(provider) = provider else {
            return sections;
        };
        let mut rows = Vec::new();
        if provider.takes_key() {
            rows.push(
                Row::new("API key")
                    .description(format!("Kept in {}", system::password_store()))
                    .control(div().w(px(260.)).child(Input::new(&self.ai_key).small().mask_toggle())),
            );
        }
        if provider.takes_base_url() {
            rows.push(
                Row::new("Address")
                    .description("Where its API answers")
                    .control(div().w(px(260.)).child(Input::new(&self.ai_url).small())),
            );
        }
        let models = self.ai_models.clone();
        let current = settings.ai.model(provider);
        let view = cx.entity().downgrade();
        let model = h_flex()
            .gap_1p5()
            .child(div().w(px(176.)).child(Input::new(&self.ai_model).small()))
            .when(!models.is_empty(), |this| {
                this.child(
                    Button::new("ai-models")
                        .outline()
                        .small()
                        .icon(IconName::ChevronDown)
                        .tooltip("The models it offers")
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
        let model = Row::new("Model").control(model);
        rows.push(match &self.ai_status {
            Some((true, message)) => model.status(message.clone(), cx.theme().success),
            Some((false, message)) => model.status(message.clone(), cx.theme().danger),
            None => model.description("Check connects and lists the models it offers"),
        });
        sections.push(section(Some("Connection"), rows, cx));
        let destination = if tm_ai::is_local_url(&settings.ai.base_url(provider)) {
            format!("It stays on {}", system::this_machine())
        } else {
            format!("It goes to {}", provider.label())
        };
        sections.push(
            h_flex()
                .flex_shrink_0()
                .gap_2()
                .items_start()
                .px_1()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(IconName::Info).size_3p5().mt(px(1.)))
                .child(div().flex_1().min_w_0().child(format!(
                    "The assistant sends the connection's schema (table and column names and types) and \
                     what you write to it, never the rows. {destination}. Its queries run only when you run them."
                )))
                .into_any_element(),
        );
        sections
    }
}
