//! The assistant (⌘⇧A): a chat about the connection, in the right panel
//! beside Details, as Zed keeps its agent beside the editor. It knows the
//! schema (names and types, never rows). A query tab sends it a failed
//! query to fix or a query to explain, with its plan; a table tab, the
//! table's structure and filter. Queries in answers go into the editor
//! only when asked, through Insert or Replace, and run only when run.
//! Chats are kept for each connection, the latest reopened.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        menu::{DropdownMenu as _, PopupMenuItem},
        input::{InputEvent, Textarea, TextareaState},
        text::TextView,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_ai::{Client, Finish, Message, Provider, Role, prompt};
use tm_core::{Dialect, Driver, TableStructure};
use tm_store::{Chat, ChatTurn};

use super::{actions::OpenSettings, completion::SharedSchema, query_tab::QueryTab};
use crate::state::AppState;

/// What a query tab asks for.
#[derive(Clone)]
pub enum Ask {
    /// Why a query failed, and the query that works.
    Fix { query: String, error: String },
    /// What a query does; with its plan, how it runs.
    Explain { query: String, plan: Option<String> },
    /// About a table: its structure ([`describe`]) and the filter shown.
    Table { name: String, structure: String, filter: Option<String> },
}

/// A table's structure as the assistant reads it: columns, indexes and
/// foreign keys, no rows.
pub fn describe(structure: &TableStructure) -> String {
    let mut out = String::from("Columns:\n");
    for c in &structure.columns {
        let mut line = format!("  {} {}", c.name, c.data_type);
        if c.primary_key {
            line.push_str(", primary key");
        } else {
            line.push_str(if c.nullable { ", null" } else { ", not null" });
        }
        if let Some(default) = &c.default {
            line.push_str(&format!(", default {default}"));
        }
        if let Some(comment) = &c.comment {
            line.push_str(&format!(" -- {comment}"));
        }
        out.push_str(&line);
        out.push('\n');
    }
    let indexes: Vec<_> = structure.indexes.iter().filter(|i| !i.primary).collect();
    if !indexes.is_empty() {
        out.push_str("Indexes:\n");
        for index in indexes {
            let unique = if index.unique { " unique" } else { "" };
            out.push_str(&format!("  {} ({}){unique}\n", index.name, index.columns.join(", ")));
        }
    }
    if !structure.foreign_keys.is_empty() {
        out.push_str("Foreign keys:\n");
        for fk in &structure.foreign_keys {
            let on_delete = fk.on_delete.as_deref().map(|a| format!(" on delete {}", a.to_lowercase())).unwrap_or_default();
            out.push_str(&format!(
                "  ({}) references {}({}){on_delete}\n",
                fk.columns.join(", "),
                fk.ref_table.display_name(),
                fk.ref_columns.join(", ")
            ));
        }
    }
    out
}

/// Where the queries of an answer go: the tab the request came from, and
/// the query there they replace.
#[derive(Clone)]
pub struct Origin {
    pub tab: WeakEntity<QueryTab>,
    pub replaces: Option<String>,
}

pub enum AssistantEvent {
    /// Put `sql` into an editor: the origin's, else the open one, else a
    /// new one.
    UseQuery { sql: String, origin: Option<Origin> },
}

impl EventEmitter<AssistantEvent> for AssistantPanel {}

/// The connection the assistant is about.
pub struct Connection {
    /// As the connection is saved, or the file's name.
    pub name: String,
    /// Where its chats are kept ([`chat_key`]).
    pub key: String,
    pub driver: Driver,
    pub dialect: Dialect,
    pub database: String,
    pub schema: SharedSchema,
}

struct Turn {
    role: Role,
    /// What is sent, or what came back.
    text: String,
    /// What shows instead, for a prepared request.
    shown: Option<String>,
    origin: Option<Origin>,
    /// How an answer ended, when not plainly.
    note: Option<SharedString>,
}

/// An answer on its way: a background thread writes, the panel reads.
struct Live {
    text: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    _poll: Task<()>,
}

/// Where a connection's chats are kept: its id, or a file's path.
pub fn chat_key(config: &tm_core::ConnectionConfig) -> String {
    if config.id != 0 { config.id.to_string() } else { format!("file:{}", config.path) }
}

pub struct AssistantPanel {
    connection: Connection,
    /// The chat shown, as it's kept.
    chat_id: u64,
    /// The connection's chats, the latest first.
    history: Vec<Chat>,
    turns: Vec<Turn>,
    live: Option<Live>,
    /// The last request failed: why, and whether Preferences can fix it.
    error: Option<(SharedString, bool)>,
    input: Entity<TextareaState>,
    scroll: ScrollHandle,
    /// Bumped by New Chat, so answers' ids (and their fade) start over.
    chat: usize,
    _subscriptions: Vec<Subscription>,
}

const SUGGESTIONS: [&str; 3] = [
    "What is in this database?",
    "How do the tables relate to each other?",
    "Which columns would be worth an index?",
];

impl AssistantPanel {
    pub fn new(connection: Connection, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("Ask about the schema or a query")
        });
        let subscriptions = vec![cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: false, shift: false } = event {
                this.send_input(window, cx);
            }
        })];
        // The latest chat comes back as it was left.
        let history = AppState::store(cx).chats(&connection.key);
        let (chat_id, turns) = match history.first() {
            Some(chat) => (chat.id, chat.turns.iter().map(Turn::from).collect()),
            None => (tm_store::new_id(), Vec::new()),
        };
        Self {
            connection,
            chat_id,
            history,
            turns,
            live: None,
            error: None,
            input,
            scroll: ScrollHandle::new(),
            chat: 0,
            _subscriptions: subscriptions,
        }
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn engine(&self) -> (String, &'static str) {
        let name = self.connection.driver.label();
        let language = match self.connection.dialect {
            Dialect::Mongo => "mongosh calls on `db`, such as db.users.find({ age: { $gt: 30 } })".to_string(),
            Dialect::Redis => "Redis commands, one per line, as redis-cli takes them".to_string(),
            Dialect::Cassandra => "CQL".to_string(),
            _ => format!("SQL in {name}'s dialect"),
        };
        let fence = match self.connection.dialect {
            Dialect::Mongo => "javascript",
            Dialect::Redis => "redis",
            _ => "sql",
        };
        (language, fence)
    }

    /// A tab's request, as the next message; answers' queries go back to
    /// `tab`, a query tab's.
    pub fn ask(&mut self, ask: Ask, tab: Option<WeakEntity<QueryTab>>, window: &mut Window, cx: &mut Context<Self>) {
        let (language, fence) = self.engine();
        let name = self.connection.driver.label();
        let engine = prompt::Engine { name, language: &language, fence };
        let (shown, text, replaces) = match ask {
            Ask::Fix { query, error } => (
                format!("**Fix this query**\n\n```{fence}\n{}\n```\n\n{}", query.trim(), quote(&error)),
                prompt::fix(&engine, &query, &error),
                Some(query),
            ),
            Ask::Explain { query, plan } => (
                format!(
                    "**Explain this query{}**\n\n```{fence}\n{}\n```",
                    if plan.is_some() { " and its plan" } else { "" },
                    query.trim()
                ),
                prompt::explain(&engine, &query, plan.as_deref()),
                None,
            ),
            Ask::Table { name, structure, filter } => (
                match &filter {
                    Some(filter) => format!("**About the table `{name}`**, where\n\n```{fence}\n{}\n```", filter.trim()),
                    None => format!("**About the table `{name}`**"),
                },
                prompt::table(&engine, &name, &structure, filter.as_deref(), None),
                None,
            ),
        };
        let origin = tab.map(|tab| Origin { tab, replaces });
        self.send(Turn { role: Role::User, text, shown: Some(shown), origin, note: None }, window, cx);
    }

    /// Send `text` as if typed (scripted runs).
    pub fn type_and_send(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_value(text.to_string(), window, cx));
        self.send_input(window, cx);
    }

    fn send_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() || self.live.is_some() {
            return;
        }
        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        self.send(Turn { role: Role::User, text, shown: None, origin: None, note: None }, window, cx);
    }

    fn send(&mut self, turn: Turn, window: &mut Window, cx: &mut Context<Self>) {
        self.stop(cx);
        self.turns.push(turn);
        self.save(cx);
        self.request(window, cx);
    }

    /// Keep the chat as it stands (an answer on its way, as far as it got).
    fn save(&mut self, cx: &mut Context<Self>) {
        let turns: Vec<ChatTurn> = self
            .turns
            .iter()
            .filter(|t| !(t.role == Role::Assistant && t.text.trim().is_empty()))
            .map(|t| ChatTurn {
                role: t.role,
                text: t.text.clone(),
                shown: t.shown.clone(),
                note: t.note.as_ref().map(|n| n.to_string()),
            })
            .collect();
        let updated = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let chat = Chat { id: self.chat_id, updated, turns };
        let store = AppState::store(cx);
        if let Err(err) = store.save_chat(&self.connection.key, &chat) {
            eprintln!("keeping the chat: {err:#}");
        }
        self.history = store.chats(&self.connection.key);
    }

    /// Show a kept chat in place of this one.
    fn open_chat(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.history.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        self.stop(cx);
        self.turns = chat.turns.iter().map(Turn::from).collect();
        self.chat_id = id;
        self.error = None;
        self.chat += 1;
        self.scroll.scroll_to_bottom();
        self.focus_input(window, cx);
        cx.notify();
    }

    /// Forget the chat shown, and start a new one.
    fn delete_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop(cx);
        let store = AppState::store(cx);
        if let Err(err) = store.delete_chat(&self.connection.key, self.chat_id) {
            eprintln!("deleting the chat: {err:#}");
        }
        self.history = store.chats(&self.connection.key);
        self.turns.clear();
        self.new_chat(window, cx);
    }

    /// Ask for an answer to the conversation as it stands.
    fn request(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let settings = AppState::settings(cx).ai;
        let Some(provider) = settings.provider else {
            cx.notify();
            return;
        };
        let key = provider.takes_key().then(|| AppState::store(cx).ai_key(provider)).flatten();
        let Some(client) = Client::from_settings(&settings, key) else {
            return;
        };
        if let Some(problem) = client.problem() {
            self.error = Some((problem.into(), true));
            cx.notify();
            return;
        }
        let system = self.system();
        let messages: Vec<Message> = self
            .turns
            .iter()
            .map(|turn| Message { role: turn.role, text: turn.text.clone() })
            .collect();
        let origin = self.turns.last().and_then(|turn| turn.origin.clone());
        self.turns.push(Turn { role: Role::Assistant, text: String::new(), shown: None, origin, note: None });

        let text = Arc::new(Mutex::new(String::new()));
        let end = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (text, end, stop) = (text.clone(), end.clone(), stop.clone());
            cx.background_spawn(async move {
                let result = client.chat(&system, &messages, &mut |chunk| {
                    if stop.load(Ordering::Relaxed) {
                        return false;
                    }
                    text.lock().unwrap().push_str(chunk);
                    true
                });
                *end.lock().unwrap() = Some(result.map_err(|err| super::error_text(&err)));
            })
            .detach();
        }
        let poll = {
            let (text, end) = (text.clone(), end.clone());
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(std::time::Duration::from_millis(40)).await;
                    let ended = end.lock().unwrap().take();
                    let so_far = text.lock().unwrap().clone();
                    let alive = this.update(cx, |this, cx| {
                        if this.live.is_none() {
                            return false;
                        }
                        let follow = this.at_bottom();
                        if let Some(turn) = this.turns.last_mut().filter(|t| t.role == Role::Assistant) {
                            if turn.text.len() != so_far.len() {
                                turn.text = so_far;
                                cx.notify();
                            }
                        }
                        if let Some(ended) = ended {
                            this.finish(ended, cx);
                        }
                        if follow {
                            this.scroll.scroll_to_bottom();
                        }
                        this.live.is_some()
                    });
                    if !matches!(alive, Ok(true)) {
                        return;
                    }
                }
            })
        };
        self.live = Some(Live { text, stop, _poll: poll });
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn finish(&mut self, ended: Result<Finish, String>, cx: &mut Context<Self>) {
        self.live = None;
        let Some(turn) = self.turns.last_mut().filter(|t| t.role == Role::Assistant) else {
            return;
        };
        match ended {
            Ok(finish) => {
                turn.note = match finish {
                    Finish::Done => None,
                    Finish::Truncated => Some("Cut off at the model's length limit.".into()),
                    Finish::Refused => Some("The model declined to answer this.".into()),
                    Finish::Stopped => Some("Stopped.".into()),
                };
            }
            Err(message) => {
                // What came before the error stays; an empty answer goes.
                if turn.text.trim().is_empty() {
                    self.turns.pop();
                } else {
                    turn.note = Some("Interrupted.".into());
                }
                self.error = Some((message.into(), false));
            }
        }
        self.save(cx);
        cx.notify();
    }

    /// Stop the answer on its way; what came so far stays.
    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(live) = self.live.take() else {
            return;
        };
        live.stop.store(true, Ordering::Relaxed);
        if let Some(turn) = self.turns.last_mut().filter(|t| t.role == Role::Assistant) {
            turn.text = live.text.lock().unwrap().clone();
            if turn.text.trim().is_empty() {
                self.turns.pop();
            } else {
                turn.note = Some("Stopped.".into());
            }
        }
        self.save(cx);
        cx.notify();
    }

    /// Ask again for the answer that failed.
    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.turns.last().is_some_and(|t| t.role == Role::Assistant) {
            self.turns.pop();
        }
        if !self.turns.is_empty() {
            self.request(window, cx);
        }
    }

    fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop(cx);
        self.turns.clear();
        self.chat_id = tm_store::new_id();
        self.error = None;
        self.chat += 1;
        self.focus_input(window, cx);
        cx.notify();
    }

    fn at_bottom(&self) -> bool {
        let offset = self.scroll.offset().y;
        let max = self.scroll.max_offset().y;
        max - (-offset) < px(32.)
    }

    /// The standing instructions, with the schema as it is now.
    fn system(&self) -> String {
        let (language, fence) = self.engine();
        let engine = prompt::Engine { name: self.connection.driver.label(), language: &language, fence };
        let tables = self.connection.schema.borrow().clone();
        let schema = prompt::schema(
            tables.iter().map(|t| (t.table.display_name(), t.columns.clone())),
            prompt::SCHEMA_BUDGET,
        );
        prompt::system(&engine, &self.connection.database, &schema)
    }

    fn render_setup(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_2()
            .px_6()
            .text_center()
            .child(Icon::new(IconName::MessageSquareText).size_6().text_color(cx.theme().muted_foreground))
            .child(div().text_sm().font_medium().child("The assistant is off"))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "Pick a provider in Preferences → AI: a cloud API with your key, or a model on {}.",
                        super::system::this_machine()
                    )),
            )
            .child(
                Button::new("assistant-setup")
                    .small()
                    .label("Open Preferences")
                    .mt_1()
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenSettings), cx)),
            )
            .into_any_element()
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let database = match self.connection.name.as_str() {
            "" => self.connection.driver.label(),
            name => name,
        };
        v_flex()
            .flex_1()
            .justify_end()
            .gap_1()
            .p_3()
            .child(
                div()
                    .pb_1()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("Ask about {database}. It knows the tables and columns, not the rows.")),
            )
            .children(SUGGESTIONS.iter().enumerate().map(|(ix, text)| {
                h_flex()
                    .id(("suggestion", ix))
                    .px_2()
                    .py_1()
                    .gap_2()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .cursor_pointer()
                    .hover(|this| this.bg(cx.theme().secondary_hover))
                    .child(Icon::new(IconName::ArrowUp).size_3().text_color(cx.theme().muted_foreground))
                    .child(div().flex_1().min_w_0().child(*text))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let turn = Turn { role: Role::User, text: text.to_string(), shown: None, origin: None, note: None };
                        this.send(turn, window, cx);
                    }))
            }))
            .into_any_element()
    }

    fn render_turn(&self, ix: usize, turn: &Turn, cx: &mut Context<Self>) -> AnyElement {
        match turn.role {
            Role::User => div()
                .mx_3()
                .px_3()
                .py_2()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().background)
                .text_sm()
                .child(
                    TextView::markdown(("ask", self.chat * 10_000 + ix), turn.shown.clone().unwrap_or_else(|| turn.text.clone()))
                        .selectable(true),
                )
                .into_any_element(),
            Role::Assistant => {
                let streaming = self.live.is_some() && ix + 1 == self.turns.len();
                let view = cx.entity().downgrade();
                let origin = turn.origin.clone();
                let replace = origin.as_ref().is_some_and(|o| o.replaces.is_some());
                let actions = move |block: &gpui_kit::base::text::CodeBlock, _: &mut Window, cx: &mut App| {
                    let code = block.code().to_string();
                    let id = hash(&code);
                    let copy = code.clone();
                    let (view, origin) = (view.clone(), origin.clone());
                    // A chip of its own, over the code it may cover.
                    h_flex()
                        .gap_0p5()
                        .p_0p5()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().background)
                        .font_family(cx.theme().font_family.clone())
                        .child(
                            Button::new(("copy-code", id))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .tooltip("Copy")
                                .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))),
                        )
                        .child(
                            Button::new(("use-code", id))
                                .ghost()
                                .xsmall()
                                .icon(if replace { IconName::Replace } else { IconName::TextCursorInput })
                                .label(if replace { "Replace" } else { "Insert" })
                                .tooltip(if replace {
                                    "Put it in place of the query in its editor"
                                } else {
                                    "Add it to the query editor"
                                })
                                .on_click(move |_, _, cx| {
                                    let (sql, origin) = (code.clone(), origin.clone());
                                    view.update(cx, |_, cx| cx.emit(AssistantEvent::UseQuery { sql, origin })).ok();
                                }),
                        )
                };
                v_flex()
                    .px_3()
                    .gap_1()
                    .text_sm()
                    .when(streaming && turn.text.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(gpui_kit::component::shimmer::ShimmerText::new("Thinking…")),
                        )
                    })
                    .child(
                        TextView::markdown(("answer", self.chat * 10_000 + ix), turn.text.clone())
                            .selectable(true)
                            .stream_fade(true)
                            .code_block_actions(actions),
                    )
                    .when_some(turn.note.clone(), |this, note| {
                        this.child(div().text_xs().text_color(cx.theme().muted_foreground).child(note))
                    })
                    .into_any_element()
            }
        }
    }

    fn render_error(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (message, settings) = self.error.clone()?;
        Some(
            v_flex()
                .mx_3()
                .p_2()
                .gap_1p5()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().danger.opacity(0.4))
                .bg(cx.theme().danger.opacity(0.08))
                .text_xs()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_start()
                        .text_color(cx.theme().danger)
                        .child(Icon::new(IconName::CircleX).size_3p5().mt(px(1.)))
                        .child(div().flex_1().min_w_0().child(message)),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .justify_end()
                        .child(
                            Button::new("assistant-prefs")
                                .xsmall()
                                .ghost()
                                .label("Preferences")
                                .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenSettings), cx)),
                        )
                        .when(!settings, |this| {
                            this.child(
                                Button::new("assistant-retry")
                                    .xsmall()
                                    .icon(IconName::RotateCcw)
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _, window, cx| this.retry(window, cx))),
                            )
                        }),
                )
                .into_any_element(),
        )
    }
}

/// `text` as a Markdown quote, line by line.
fn quote(text: &str) -> String {
    text.trim().lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n")
}

fn hash(text: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

impl Render for AssistantPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = AppState::settings(cx).ai;
        let Some(provider) = settings.provider else {
            return v_flex().flex_1().min_h_0().w_full().child(self.render_setup(cx));
        };
        let model = settings.model(provider);
        let streaming = self.live.is_some();
        let header = h_flex()
            .h(px(30.))
            .flex_shrink_0()
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(match model.as_str() {
                        "" => provider.label().to_string(),
                        model => format!("{model} · {}", label(provider)),
                    }),
            )
            .child({
                let (view, current) = (cx.entity().downgrade(), self.chat_id);
                let chats: Vec<(u64, String)> = self.history.iter().map(|c| (c.id, c.title())).collect();
                Button::new("assistant-history")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ListClock)
                    .tooltip("Recent chats")
                    .disabled(self.history.is_empty())
                    .dropdown_menu(move |menu, _, _| {
                        let menu = chats.iter().fold(menu, |menu, (id, title)| {
                            let (view, id) = (view.clone(), *id);
                            menu.item(PopupMenuItem::new(title.clone()).checked(id == current).on_click(move |_, window, cx| {
                                view.update(cx, |this, cx| this.open_chat(id, window, cx)).ok();
                            }))
                        });
                        let view = view.clone();
                        menu.separator().item(PopupMenuItem::new("Delete This Chat").on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| this.delete_chat(window, cx)).ok();
                        }))
                    })
            })
            .child(
                Button::new("assistant-new")
                    .ghost()
                    .xsmall()
                    .icon(IconName::SquarePen)
                    .tooltip("New chat")
                    .disabled(self.turns.is_empty() && self.error.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.new_chat(window, cx))),
            );
        let body = if self.turns.is_empty() && self.error.is_none() {
            self.render_empty(cx)
        } else {
            let turns: Vec<AnyElement> =
                self.turns.iter().enumerate().map(|(ix, turn)| self.render_turn(ix, turn, cx)).collect();
            div()
                .id("assistant-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(
                    v_flex()
                        .py_3()
                        .gap_3()
                        .children(turns)
                        .children(self.render_error(cx)),
                )
                .into_any_element()
        };
        let composer = div().p_2().flex_shrink_0().child(
            v_flex()
                .rounded(cx.theme().radius_lg)
                .border_1()
                .border_color(cx.theme().input)
                .bg(cx.theme().background)
                .child(Textarea::new(&self.input).appearance(false).text_sm())
                .child(
                    h_flex()
                        .px_1p5()
                        .pb_1p5()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(if streaming { "Answering…" } else { super::system::pick("↩ to send, ⇧↩ for a new line", "Enter to send, Shift+Enter for a new line") }),
                        )
                        .child(if streaming {
                            Button::new("assistant-stop")
                                .xsmall()
                                .icon(IconName::Square)
                                .tooltip("Stop")
                                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                        } else {
                            Button::new("assistant-send")
                                .xsmall()
                                .primary()
                                .icon(IconName::ArrowUp)
                                .tooltip("Send")
                                .on_click(cx.listener(|this, _, window, cx| this.send_input(window, cx)))
                        }),
                ),
        );
        // A flex child of the panel, so the conversation scrolls in what is
        // left above the composer.
        v_flex().flex_1().min_h_0().w_full().child(header).child(body).child(composer)
    }
}

impl From<&ChatTurn> for Turn {
    fn from(turn: &ChatTurn) -> Self {
        Turn {
            role: turn.role,
            text: turn.text.clone(),
            shown: turn.shown.clone(),
            origin: None,
            note: turn.note.clone().map(SharedString::from),
        }
    }
}

/// The provider, briefly, beside its model.
fn label(provider: Provider) -> &'static str {
    match provider {
        Provider::Gemini => "Gemini",
        Provider::Compatible => "compatible server",
        other => other.label(),
    }
}
