//! The local MCP server ([`tm_mcp`]) in the app: started and stopped with
//! the Agents preference, given the saved connections and those open in
//! windows, and reporting what agents do to [`Activity`], which the Agent
//! Activity window shows as it happens.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, SystemTime},
};

use anyhow::{Result, bail};
use gpui_kit::{App, AppContext as _, Entity, Global};
use tm_core::{ConnectionConfig, Database};
use tm_mcp::{Agent, Call, DatabaseRequest, Event, Metric, MetricChange, Outcome, Placed};
use tm_store::{AgentChanges, AgentSettings, Store};

use crate::{
    metrics::{self, Kind, Object, Refresh},
    state::AppState,
};

/// How long an agent waits for the user to allow a change.
const ASK_TIMEOUT: Duration = Duration::from_secs(120);
/// Why an agent may not change anything.
const READ_ONLY: &str = "TableMinus lets agents only read. The user can allow changes in Preferences → Agents.";
/// Calls kept in the activity list.
const KEEP_CALLS: usize = 500;

pub struct Agents {
    pub activity: Entity<Activity>,
    host: Arc<AppHost>,
    server: Option<tm_mcp::Server>,
    /// The preferences it was started with (what agents may change aside).
    listening: Option<AgentSettings>,
    /// Tokens of the sessions open in windows, for [`closed`].
    next_token: u64,
}

impl Global for Agents {}

/// What agents are doing, for the activity window.
#[derive(Default)]
pub struct Activity {
    /// Where agents connect, while the server runs.
    pub url: Option<String>,
    /// Why it isn't running, when it should be.
    pub error: Option<String>,
    /// Where agents on the user's other machines connect, while it listens
    /// on the tailnet.
    pub tailnet_url: Option<String>,
    /// Why it doesn't, when it should.
    pub tailnet_error: Option<String>,
    /// Newest first.
    pub agents: Vec<AgentEntry>,
    /// Oldest first.
    pub calls: VecDeque<CallEntry>,
}

pub struct AgentEntry {
    pub agent: Agent,
    pub since: SystemTime,
    pub last: SystemTime,
    pub calls: usize,
    /// It ended its session, or the server stopped.
    pub gone: bool,
    /// Connections it may change without asking, until it disconnects.
    pub allowed: Vec<String>,
}

pub struct CallEntry {
    pub call: Call,
    /// Its agent's name.
    pub agent: String,
    pub started: SystemTime,
    pub state: CallState,
}

pub enum CallState {
    Running,
    /// Waiting for the user to allow it; `for_session` when allowing its
    /// agent's changes for the rest of the session may be offered.
    Asking { reply: mpsc::Sender<Reply>, for_session: bool },
    Done(Outcome),
}

/// Agents with a call under way on one connection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Working {
    /// Names of agents waiting for approval, or otherwise working, first come first.
    pub agents: Vec<String>,
    /// These agents are waiting for the user to allow a change.
    pub asking: bool,
}

impl Working {
    /// As a sentence, for a tooltip or a menu.
    pub fn describe(&self) -> String {
        let who = match self.agents.as_slice() {
            [one] => format!("{one} is"),
            [one, two] => format!("{one} and {two} are"),
            many => format!("{} agents are", many.len()),
        };
        if self.asking {
            format!("{who} waiting for you to allow a change")
        } else {
            format!("{who} working on this connection")
        }
    }
}

/// The user's answer to a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Decline,
    Allow,
    /// This one, and the agent's next changes on the same connection
    /// until it disconnects.
    ForSession,
}

impl CallState {
    pub fn is_running(&self) -> bool {
        !matches!(self, CallState::Done(_))
    }
}

/// From the server's threads to the app's.
enum Message {
    Event(Event),
    Ask { call: u64, reply: mpsc::Sender<Reply>, for_session: bool },
    /// Work for the app's thread, as saving a connection the lists show.
    Run(Box<dyn FnOnce(&mut App) + Send>),
}

impl Activity {
    fn receive(&mut self, message: Message) {
        let now = SystemTime::now();
        match message {
            Message::Event(Event::Connected(agent)) => {
                self.agents.retain(|a| a.agent.session != agent.session);
                self.agents.insert(0, AgentEntry { agent, since: now, last: now, calls: 0, gone: false, allowed: Vec::new() });
            }
            Message::Event(Event::Disconnected { session }) => {
                if let Some(entry) = self.agents.iter_mut().find(|a| a.agent.session == session) {
                    entry.gone = true;
                    entry.allowed.clear();
                }
            }
            Message::Event(Event::Started(call)) => {
                let agent = match self.agents.iter_mut().find(|a| a.agent.session == call.session) {
                    Some(entry) => {
                        entry.last = now;
                        entry.calls += 1;
                        entry.agent.label().to_string()
                    }
                    None => "Agent".into(),
                };
                self.calls.push_back(CallEntry { call, agent, started: now, state: CallState::Running });
                while self.calls.len() > KEEP_CALLS {
                    self.calls.pop_front();
                }
            }
            Message::Event(Event::Finished { call, outcome }) => {
                if let Some(entry) = self.call_mut(call) {
                    entry.state = CallState::Done(outcome);
                }
            }
            Message::Ask { call, reply, for_session } => match self.call_mut(call) {
                Some(entry) => entry.state = CallState::Asking { reply, for_session },
                None => {
                    reply.send(Reply::Decline).ok();
                }
            },
            // Done by [`receive`].
            Message::Run(_) => {}
        }
    }

    fn call_mut(&mut self, id: u64) -> Option<&mut CallEntry> {
        self.calls.iter_mut().rev().find(|c| c.call.id == id)
    }

    /// Allow or decline a change an agent asked to make.
    pub fn answer(&mut self, call: u64, answer: Reply) {
        let Some(entry) = self.call_mut(call) else {
            return;
        };
        let CallState::Asking { reply, for_session } = &entry.state else {
            return;
        };
        reply.send(answer).ok();
        // What a board's allowance covers is told apart from data's.
        let covers = entry.call.connection.clone().map(|name| match entry.call.tool.as_str() {
            "add_metric" | "update_metric" | "remove_metric" => format!("boards of {name}"),
            _ => name,
        });
        let remembered = (answer == Reply::ForSession && *for_session).then(|| entry.call.session.clone()).zip(covers);
        entry.state = CallState::Running;
        if let Some((session, connection)) = remembered
            && let Some(agent) = self.agents.iter_mut().find(|a| a.agent.session == session)
            && !agent.allowed.contains(&connection)
        {
            agent.allowed.push(connection);
        }
    }

    /// Calls waiting for the user.
    pub fn asking(&self) -> usize {
        self.calls.iter().filter(|c| matches!(c.state, CallState::Asking { .. })).count()
    }

    /// Agents with a session, and whether any is busy.
    pub fn connected(&self) -> (usize, bool) {
        let count = self.agents.iter().filter(|a| !a.gone).count();
        (count, self.calls.iter().any(|c| c.state.is_running()))
    }

    /// Whether the agent with this session has a call under way.
    pub fn busy(&self, session: &str) -> bool {
        self.calls.iter().any(|c| c.call.session == session && c.state.is_running())
    }

    /// What agents are doing on the connection `config`, by the name they
    /// know it by (its path, for a file whose name another one has): none
    /// when nothing is under way there.
    pub fn working_on(&self, config: &ConnectionConfig) -> Option<Working> {
        let here = |name: &str| name == config.name || (!config.path.is_empty() && name == config.path);
        let mut running = Vec::new();
        let mut waiting = Vec::new();
        for entry in self.calls.iter().filter(|c| c.state.is_running() && c.call.connection.as_deref().is_some_and(here)) {
            let names = if matches!(entry.state, CallState::Asking { .. }) { &mut waiting } else { &mut running };
            if !names.contains(&entry.agent) {
                names.push(entry.agent.clone());
            }
        }
        let asking = !waiting.is_empty();
        let agents = if asking { waiting } else { running };
        (!agents.is_empty()).then_some(Working { agents, asking })
    }

    /// Forget finished calls and agents that left.
    pub fn clear(&mut self) {
        self.calls.retain(|c| c.state.is_running());
        self.agents.retain(|a| !a.gone);
    }
}

/// What the server reaches the app through.
struct AppHost {
    store: Arc<Store>,
    messages: async_channel::Sender<Message>,
    /// Connections open in windows, by token: agents use the same one.
    open: Mutex<HashMap<u64, (ConnectionConfig, Arc<dyn Database>)>>,
    /// Connections opened for agents, by connection id.
    own: Mutex<HashMap<u64, Arc<dyn Database>>>,
    changes: Mutex<AgentChanges>,
    /// Sessions and the connections they may change without asking.
    allowed: Mutex<HashSet<(String, String)>>,
    /// Sessions and the connections whose boards they may add to without
    /// asking.
    boards_allowed: Mutex<HashSet<(String, String)>>,
    /// The agents' names, by session.
    agents: Mutex<HashMap<String, String>>,
}

impl AppHost {
    /// Ask the user about `call` and wait: allowed once, or for the session
    /// when `for_session` offers that. `Err` says why it won't happen.
    fn ask_user(&self, call: &Call, for_session: bool) -> Result<Reply, String> {
        let (reply, answer) = mpsc::channel();
        self.messages
            .try_send(Message::Ask { call: call.id, reply, for_session })
            .map_err(|_| "TableMinus is closing.".to_string())?;
        match answer.recv_timeout(ASK_TIMEOUT) {
            Ok(Reply::Decline) => Err("The user declined.".into()),
            Ok(reply) => Ok(reply),
            Err(_) => Err("No one answered in TableMinus within two minutes.".into()),
        }
    }

    /// Whether `call` may change `config`'s boards: as other changes may,
    /// though as a board only reads, Production too may be allowed for the
    /// session. What the user made (`theirs`) changes only once they allow
    /// it, each time.
    fn allow_board_change(&self, call: &Call, config: &ConnectionConfig, theirs: bool) -> Result<(), String> {
        let changes = *self.changes.lock().unwrap();
        if changes == AgentChanges::Never {
            return Err(READ_ONLY.into());
        }
        if theirs {
            return self.ask_user(call, false).map(|_| ());
        }
        // An agent on another machine asks all the same.
        let key = (call.session.clone(), config.name.clone());
        match changes {
            AgentChanges::Allow if call.elsewhere.is_none() => {}
            _ if self.boards_allowed.lock().unwrap().contains(&key) => {}
            _ => {
                if self.ask_user(call, true)? == Reply::ForSession {
                    self.boards_allowed.lock().unwrap().insert(key);
                }
            }
        }
        Ok(())
    }

    /// Do `edit` to the object `id` names on `config`'s boards, once
    /// allowed.
    fn edit_metric(&self, call: &Call, config: &ConnectionConfig, id: &str, edit: metrics::Edit) -> Result<(), String> {
        let (looked, named) = (config.clone(), id.to_string());
        let theirs = self.on_app(move |cx| {
            let boards = crate::ui::metrics::boards_of(&looked, cx);
            let (ix, object) = metrics::find_object(&boards, &named)?;
            boards[ix].object(object).map(|object| object.agent.is_empty())
        })?;
        let theirs = theirs.ok_or_else(|| format!("No metric has the id \"{id}\"; list_boards gives them."))?;
        self.allow_board_change(call, config, theirs)?;
        let (config, id) = (config.clone(), id.to_string());
        self.on_app(move |cx| crate::ui::metrics::edit_for_agent(&config, &id, &edit, cx))?
    }

    /// Run `work` on the app's thread, where the connection lists are, and
    /// wait for its answer.
    fn on_app<R: Send + 'static>(&self, work: impl FnOnce(&mut App) -> R + Send + 'static) -> Result<R, String> {
        let (reply, answer) = mpsc::channel();
        let work = Box::new(move |cx: &mut App| {
            reply.send(work(cx)).ok();
        });
        self.messages.try_send(Message::Run(work)).map_err(|_| "TableMinus is closing.".to_string())?;
        answer.recv_timeout(Duration::from_secs(30)).map_err(|_| "TableMinus didn't answer.".to_string())
    }
}

impl tm_mcp::Host for AppHost {
    fn connections(&self) -> Vec<ConnectionConfig> {
        let mut list = self.store.connection_list();
        // Files opened without saving them, too; by their path when a saved
        // connection has the same name, so a name means one connection.
        for (config, _) in self.open.lock().unwrap().values() {
            if list.iter().any(|c| c.id == config.id) {
                continue;
            }
            let mut config = ConnectionConfig { password: String::new(), ..config.clone() };
            if list.iter().any(|c| c.name == config.name) {
                config.name = config.path.clone();
            }
            list.push(config);
        }
        list
    }

    fn open(&self, config: &ConnectionConfig) -> Result<Arc<dyn Database>> {
        let same = |c: &ConnectionConfig| c.id == config.id && c.database == config.database && c.path == config.path;
        if let Some((_, db)) = self.open.lock().unwrap().values().find(|(c, _)| same(c)) {
            return Ok(db.clone());
        }
        if let Some(db) = self.own.lock().unwrap().get(&config.id) {
            return Ok(db.clone());
        }
        let full = self.store.connection(config.id).unwrap_or_else(|| config.clone());
        // Opening a file that isn't there would make an empty database.
        if full.driver.is_file_based() && !full.path.is_empty() && !std::path::Path::new(&full.path).exists() {
            bail!("the file {} doesn't exist", full.path);
        }
        // A disposable database's container stops when Docker does.
        crate::disposable::wake(&full)?;
        let db = tm_connect::connect(&full)?;
        self.own.lock().unwrap().insert(config.id, db.clone());
        Ok(db)
    }

    fn allow_change(&self, call: &Call, config: &ConnectionConfig) -> Result<(), String> {
        // The connection's safe mode: read only refuses; one that asks
        // before writes has the user asked here too.
        let ask = tm_core::SafeMode::of(config).ask(config.tag, false, true);
        if ask == tm_core::Ask::Refuse {
            return Err("This connection is read only: its safe mode refuses statements that write.".into());
        }
        match *self.changes.lock().unwrap() {
            AgentChanges::Never => return Err(READ_ONLY.into()),
            // An agent on another machine asks even so.
            AgentChanges::Allow if ask == tm_core::Ask::Nothing && call.elsewhere.is_none() => return Ok(()),
            _ => {}
        }
        // A disposable database is there to be changed.
        if tm_core::disposable::container_of(config).is_some() && ask == tm_core::Ask::Nothing {
            return Ok(());
        }
        // Allowed for the session: not on Production, nor where safe mode
        // asks for the password.
        let key = (call.session.clone(), config.name.clone());
        let for_session = !config.tag.is_guarded() && ask != tm_core::Ask::Password;
        if for_session && self.allowed.lock().unwrap().contains(&key) {
            return Ok(());
        }
        let (reply, answer) = mpsc::channel();
        self.messages
            .try_send(Message::Ask { call: call.id, reply, for_session })
            .map_err(|_| "TableMinus is closing.".to_string())?;
        match answer.recv_timeout(ASK_TIMEOUT) {
            Ok(Reply::Allow) => Ok(()),
            Ok(Reply::ForSession) => {
                if for_session {
                    self.allowed.lock().unwrap().insert(key);
                }
                Ok(())
            }
            Ok(Reply::Decline) => Err("The user declined to run this statement.".into()),
            Err(_) => Err("No one answered in TableMinus within two minutes, so the statement didn't run.".into()),
        }
    }

    fn event(&self, event: Event) {
        match &event {
            Event::Connected(agent) => {
                self.agents.lock().unwrap().insert(agent.session.clone(), agent.label().to_string());
            }
            Event::Disconnected { session } => {
                self.allowed.lock().unwrap().retain(|(s, _)| s != session);
                self.boards_allowed.lock().unwrap().retain(|(s, _)| s != session);
            }
            _ => {}
        }
        self.messages.try_send(Message::Event(event)).ok();
    }

    fn create_database(&self, call: &Call, request: &DatabaseRequest) -> Result<ConnectionConfig, String> {
        if matches!(*self.changes.lock().unwrap(), AgentChanges::Never) {
            return Err(READ_ONLY.into());
        }
        let engine =
            tm_disposable::Engine::of(request.engine).ok_or("TableMinus makes postgres, mysql or redis databases.")?;
        // Docker has to be there before the user is asked: on this Mac, or
        // the machine Preferences name.
        let host = self.store.settings().disposable_host.trim().to_string();
        tm_disposable::Docker::on(&host).and_then(|docker| docker.check()).map_err(|err| format!("{err:#}"))?;
        self.ask_user(call, false)?;
        let agent = self.agents.lock().unwrap().get(&call.session).cloned().unwrap_or_else(|| "Agent".into());
        let made = crate::disposable::Request {
            engine,
            name: request.name.clone().unwrap_or_default(),
            lifetime: request.lifetime,
            schema_from: request.schema_from.clone(),
            agent: Some(agent),
            host,
        };
        let config = crate::disposable::create(&made, &self.store, |_| {}).map_err(|err| format!("{err:#}"))?;
        let saved = config.clone();
        match self.on_app(move |cx| crate::disposable::save(&saved, cx).map_err(|err| format!("{err:#}"))) {
            Ok(Ok(())) => Ok(config),
            Ok(Err(err)) | Err(err) => {
                crate::disposable::remove(&config).ok();
                Err(format!("Couldn't save its connection: {err}"))
            }
        }
    }

    fn send_feedback(&self, call: &Call, feedback: &tm_mcp::Feedback) -> Result<String, String> {
        // What opens in the browser is the user's to look at first, each
        // time; nothing is sent until they submit it there.
        self.ask_user(call, false)?;
        let agent = self.agents.lock().unwrap().get(&call.session).cloned().unwrap_or_else(|| "an agent".into());
        let url = feedback.issue_url(&feedback_about(&agent, feedback.engine));
        let opened = url.clone();
        self.on_app(move |cx| cx.open_url(&opened))?;
        Ok(url)
    }

    fn drop_database(&self, call: &Call, config: &ConnectionConfig) -> Result<(), String> {
        if matches!(*self.changes.lock().unwrap(), AgentChanges::Never) {
            return Err(READ_ONLY.into());
        }
        // One the user made is theirs to let go.
        if config.option(tm_core::disposable::AGENT).is_empty() {
            self.ask_user(call, false)?;
        }
        crate::disposable::remove(config).map_err(|err| format!("{err:#}"))?;
        self.own.lock().unwrap().remove(&config.id);
        let id = config.id;
        self.on_app(move |cx| crate::disposable::forget(&[id], cx))
    }

    fn boards(&self, config: &ConnectionConfig) -> Result<Vec<tm_mcp::Board>, String> {
        let config = config.clone();
        let boards = self.on_app(move |cx| crate::ui::metrics::boards_of(&config, cx))?;
        let board = |board: &metrics::Board| tm_mcp::Board {
            name: board.name.clone(),
            metrics: board.objects.iter().map(|object| metric(board, object)).collect(),
        };
        Ok(boards.iter().map(board).collect())
    }

    fn add_metric(&self, call: &Call, config: &ConnectionConfig, board: &str, metric: &Metric) -> Result<Placed, String> {
        let kind = Kind::named(&metric.kind).filter(|kind| kind.shows_rows()).ok_or("A metric is a table, scoreboard, bar, line or pie.")?;
        self.allow_board_change(call, config, false)?;
        let mut object = Object::new(0, kind, (0., 0.));
        if !metric.title.trim().is_empty() {
            object.label = metric.title.trim().to_string();
        }
        (object.query, object.x, object.y) = (metric.sql.clone(), metric.x.clone(), metric.y.clone());
        if let Some(seconds) = metric.refresh {
            object.refresh = Refresh::Every(seconds);
        }
        object.agent = self.agents.lock().unwrap().get(&call.session).cloned().unwrap_or_else(|| "Agent".into());
        let (config, board) = (config.clone(), board.to_string());
        let (board, id) = self.on_app(move |cx| crate::ui::metrics::add_for_agent(&config, &board, object, cx))??;
        Ok(Placed { board, id })
    }

    fn update_metric(&self, call: &Call, config: &ConnectionConfig, id: &str, change: &MetricChange) -> Result<(), String> {
        let kind = |name: &str| Kind::named(name).filter(|kind| kind.shows_rows()).ok_or("A metric is a table, scoreboard, bar, line or pie.");
        let change = metrics::Change {
            kind: change.kind.as_deref().map(kind).transpose()?,
            label: change.title.clone(),
            query: change.sql.clone(),
            x: change.x.clone(),
            y: change.y.clone(),
            refresh: change.refresh.map(|seconds| seconds.map_or(Refresh::Manual, Refresh::Every)),
        };
        self.edit_metric(call, config, id, metrics::Edit::Change(change))
    }

    fn remove_metric(&self, call: &Call, config: &ConnectionConfig, id: &str) -> Result<(), String> {
        self.edit_metric(call, config, id, metrics::Edit::Remove)
    }
}

/// An object on a board, as agents read it.
fn metric(board: &metrics::Board, object: &Object) -> Metric {
    Metric {
        id: metrics::agent_id(board, object),
        kind: object.kind.name().into(),
        title: object.label.clone(),
        sql: object.query.clone(),
        x: object.x.clone(),
        y: object.y.clone(),
        refresh: match object.refresh {
            Refresh::Every(seconds) => Some(seconds),
            Refresh::OnEvent | Refresh::Manual => None,
        },
        added_by: object.agent.clone(),
    }
}

/// Set up, and start the server if the preference says so.
pub fn init(cx: &mut App) {
    let (messages, inbox) = async_channel::unbounded();
    let host = Arc::new(AppHost {
        store: AppState::store(cx),
        messages,
        open: Mutex::default(),
        own: Mutex::default(),
        changes: Mutex::new(AppState::settings(cx).agents.changes),
        allowed: Mutex::default(),
        boards_allowed: Mutex::default(),
        agents: Mutex::default(),
    });
    let activity = cx.new(|_| Activity::default());
    cx.set_global(Agents { activity, host, server: None, listening: None, next_token: 1 });
    cx.spawn(async move |cx| {
        while let Ok(message) = inbox.recv().await {
            cx.update(|cx| receive(message, cx));
        }
    })
    .detach();
    apply_settings(cx);
}

fn receive(message: Message, cx: &mut App) {
    let message = match message {
        Message::Run(work) => return work(cx),
        message => message,
    };
    let ask = match &message {
        Message::Ask { call, .. } => Some(*call),
        _ => None,
    };
    let activity = cx.global::<Agents>().activity.clone();
    activity.update(cx, |activity, cx| {
        activity.receive(message);
        cx.notify();
    });
    // The user has to see it to answer it: told by macOS when TableMinus
    // is in the background.
    if let Some(id) = ask {
        let asked = activity.read(cx).calls.iter().rev().find(|c| c.call.id == id).map(|c| (c.call.clone(), c.agent.clone()));
        if let Some((call, agent)) = asked {
            crate::notify::agent_asks(&call, &agent, cx);
        }
        crate::open_agents(cx);
    }
}

/// Start, stop or move the server as the preferences now say.
pub fn apply_settings(cx: &mut App) {
    let settings = AppState::settings(cx).agents;
    let agents = cx.global_mut::<Agents>();
    *agents.host.changes.lock().unwrap() = settings.changes;
    let wanted = AgentSettings { changes: AgentChanges::default(), ..settings };
    if agents.server.is_some() && agents.listening.as_ref() == Some(&wanted) {
        return;
    }
    // Stopped before starting again: a new port, or off.
    agents.server = None;
    agents.listening = None;
    agents.host.own.lock().unwrap().clear();
    if !wanted.enabled {
        show(None, None, None, None, cx);
    } else if !wanted.tailnet {
        start(wanted, None, cx);
    } else {
        // Tailscale is asked off the main thread; it starts once it answers.
        let found = cx.background_spawn({
            let wanted = wanted.clone();
            async move { tailnet(&wanted) }
        });
        cx.spawn(async move |cx| {
            let found = found.await;
            cx.update(|cx| {
                // Changed again meanwhile: that change starts it.
                let now = AgentSettings { changes: AgentChanges::default(), ..AppState::settings(cx).agents };
                if now == wanted {
                    start(wanted, Some(found), cx);
                }
            });
        })
        .detach();
    }
}

/// Start the server again, to try the tailnet again (Tailscale connected
/// since, say).
pub fn retry(cx: &mut App) {
    cx.global_mut::<Agents>().listening = None;
    apply_settings(cx);
}

/// Start the server as `wanted` says, on the tailnet too when `tailnet`
/// was found. Without it, this Mac's agents still connect.
fn start(wanted: AgentSettings, tailnet: Option<Result<tm_mcp::Tailnet, String>>, cx: &mut App) {
    let agents = cx.global_mut::<Agents>();
    if agents.server.is_some() && agents.listening.as_ref() == Some(&wanted) {
        return;
    }
    agents.server = None;
    let (port, host) = (wanted.port, agents.host.clone());
    let token = wanted.required_token().map(String::from);
    let (mut error, mut tailnet_error) = (None, None);
    let started = match tailnet {
        Some(Ok(tailnet)) => tm_mcp::Server::start_on(port, host.clone(), Some(tailnet), token.clone()).or_else(|err| {
            let fallback = tm_mcp::Server::start_on(port, host, None, token);
            if fallback.is_ok() {
                tailnet_error = Some(format!("{err:#}"));
            }
            fallback
        }),
        Some(Err(err)) => {
            tailnet_error = Some(err);
            tm_mcp::Server::start_on(port, host, None, token)
        }
        None => tm_mcp::Server::start_on(port, host, None, token),
    };
    match started {
        // Kept as asked only when all of it listens: the next change tries
        // the tailnet again.
        Ok(server) => {
            let listening = AgentSettings { tailnet: wanted.tailnet && tailnet_error.is_none(), ..wanted };
            (agents.server, agents.listening) = (Some(server), Some(listening));
        }
        Err(err) => error = Some(format!("{err:#}")),
    }
    let url = agents.server.as_ref().map(|server| server.url());
    let far = agents.server.as_ref().and_then(|server| server.tailnet_url());
    show(url, error, far, tailnet_error, cx);
}

fn show(url: Option<String>, error: Option<String>, far: Option<String>, far_error: Option<String>, cx: &mut App) {
    let activity = cx.global::<Agents>().activity.clone();
    activity.update(cx, |activity, cx| {
        (activity.url, activity.error) = (url, error);
        (activity.tailnet_url, activity.tailnet_error) = (far, far_error);
        cx.notify();
    });
}

/// The tailnet listener the preferences ask for: this Mac's address there,
/// and who may connect: the user's own machines, and the logins listed.
fn tailnet(settings: &AgentSettings) -> Result<tm_mcp::Tailnet, String> {
    let tailscale = tm_mcp::tailnet::Tailscale::find().ok_or("Tailscale isn't installed")?;
    let me = tailscale.me().map_err(|err| format!("{err:#}"))?;
    let (own, others) = (me.login, settings.tailnet_logins.clone());
    let who = move |address: std::net::IpAddr| {
        let peer = tailscale.whois(address).map_err(|err| format!("{err:#}"))?;
        let mine = peer.login.eq_ignore_ascii_case(&own);
        if !mine && !others.iter().any(|login| login.trim().eq_ignore_ascii_case(&peer.login)) {
            let (login, machine) = (&peer.login, &peer.machine);
            return Err(format!("{login} on {machine} isn't let in: TableMinus's Agents settings list who is"));
        }
        Ok(match mine {
            true => format!("on {}", peer.machine),
            false => format!("on {} ({})", peer.machine, peer.login),
        })
    };
    Ok(tm_mcp::Tailnet { address: me.address, names: me.names, who: Box::new(who) })
}

/// A window opened a connection: agents use it rather than open another.
/// Returns the token to give [`closed`].
pub fn opened(config: &ConnectionConfig, db: Arc<dyn Database>, cx: &mut App) -> u64 {
    let agents = cx.global_mut::<Agents>();
    let token = agents.next_token;
    agents.next_token += 1;
    agents.host.open.lock().unwrap().insert(token, (config.clone(), db));
    token
}

/// The connection `token` names goes by `config` now: edited, or on another
/// database.
pub fn moved(token: u64, config: &ConnectionConfig, cx: &mut App) {
    if let Some(open) = cx.global::<Agents>().host.open.lock().unwrap().get_mut(&token) {
        open.0 = config.clone();
    }
}

pub fn closed(token: u64, cx: &mut App) {
    cx.global::<Agents>().host.open.lock().unwrap().remove(&token);
}

/// Ask again before the session's changes: the agent's allowance ends.
pub fn revoke(session: &str, cx: &mut App) {
    let agents = cx.global::<Agents>();
    agents.host.allowed.lock().unwrap().retain(|(s, _)| s != session);
    agents.host.boards_allowed.lock().unwrap().retain(|(s, _)| s != session);
    agents.activity.clone().update(cx, |activity, cx| {
        if let Some(agent) = activity.agents.iter_mut().find(|a| a.agent.session == session) {
            agent.allowed.clear();
        }
        cx.notify();
    });
}

pub fn activity(cx: &App) -> Entity<Activity> {
    cx.global::<Agents>().activity.clone()
}

/// What an issue an agent drafts says under its body: this TableMinus, the
/// system, the engine it's about and who drafted it. Nothing of the
/// connection's but its engine.
fn feedback_about(agent: &str, engine: Option<tm_core::Driver>) -> String {
    let mut about = vec![format!("TableMinus {}", env!("CARGO_PKG_VERSION")), system()];
    about.extend(engine.map(|engine| engine.label().to_string()));
    format!("{}\nDrafted by {agent}, through TableMinus's agent tools.", about.join(" · "))
}

/// The system's name, version and processor, as `macOS 15.2 (aarch64)`.
/// The system TableMinus runs on, with its architecture: "macOS 15.2 (aarch64)".
pub(crate) fn system() -> String {
    #[cfg(target_os = "macos")]
    let name = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|version| format!("macOS {}", version.trim()))
        .unwrap_or_else(|| "macOS".into());
    #[cfg(target_os = "linux")]
    let name = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            let line = text.lines().find_map(|line| line.strip_prefix("PRETTY_NAME="))?;
            Some(line.trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "Linux".into());
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let name = match std::env::consts::OS {
        "windows" => "Windows".to_string(),
        os => os.to_string(),
    };
    format!("{name} ({})", std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: u64, changes: bool) -> Call {
        Call {
            id,
            session: "s1".into(),
            tool: "run_query".into(),
            connection: Some("Shop".into()),
            driver: None,
            tag: Default::default(),
            subject: Some("DELETE FROM orders".into()),
            changes,
            elsewhere: None,
        }
    }

    #[test]
    fn feedback_says_what_it_ran_on_and_who_drafted_it() {
        let about = feedback_about("Claude Code", Some(tm_core::Driver::Postgres));
        let (first, second) = about.split_once('\n').unwrap();
        assert!(first.starts_with(&format!("TableMinus {} · ", env!("CARGO_PKG_VERSION"))), "{first}");
        assert!(first.ends_with(&format!("({}) · PostgreSQL", std::env::consts::ARCH)), "{first}");
        #[cfg(target_os = "macos")]
        assert!(first.contains(" · macOS "), "{first}");
        assert_eq!(second, "Drafted by Claude Code, through TableMinus's agent tools.");
        assert!(!feedback_about("Cursor", None).contains("PostgreSQL"));
    }

    #[test]
    fn an_agent_elsewhere_asks_even_when_changes_are_allowed() {
        use tm_mcp::Host as _;
        let (messages, inbox) = async_channel::unbounded();
        let host = AppHost {
            store: Arc::new(Store::at("/nonexistent/tableminus", Box::new(tm_store::MemorySecrets::default()))),
            messages,
            open: Mutex::default(),
            own: Mutex::default(),
            changes: Mutex::new(AgentChanges::Allow),
            allowed: Mutex::default(),
            boards_allowed: Mutex::default(),
            agents: Mutex::default(),
        };
        let shop = ConnectionConfig { name: "Shop".into(), ..ConnectionConfig::new(tm_core::Driver::Sqlite) };
        assert_eq!(host.allow_change(&call(1, true), &shop), Ok(()));
        // Answered as the user would in Agent Activity.
        let user = std::thread::spawn(move || {
            let Ok(Message::Ask { call, reply, .. }) = inbox.recv_blocking() else { panic!("not asked") };
            reply.send(Reply::Decline).unwrap();
            call
        });
        let far = Call { elsewhere: Some("on homebox".into()), ..call(2, true) };
        assert_eq!(host.allow_change(&far, &shop), Err("The user declined to run this statement.".into()));
        assert_eq!(user.join().unwrap(), 2);
    }

    #[test]
    fn what_the_user_made_on_a_board_always_asks() {
        let (messages, inbox) = async_channel::unbounded();
        let host = AppHost {
            store: Arc::new(Store::at("/nonexistent/tableminus", Box::new(tm_store::MemorySecrets::default()))),
            messages,
            open: Mutex::default(),
            own: Mutex::default(),
            changes: Mutex::new(AgentChanges::Ask),
            allowed: Mutex::default(),
            boards_allowed: Mutex::default(),
            agents: Mutex::default(),
        };
        let shop = ConnectionConfig { name: "Shop".into(), ..ConnectionConfig::new(tm_core::Driver::Sqlite) };
        // Answered as the user would: each ask's id, and whether it offered
        // the session.
        let user = std::thread::spawn(move || {
            let mut asked = Vec::new();
            while let Ok(Message::Ask { call, reply, for_session }) = inbox.recv_blocking() {
                asked.push((call, for_session));
                reply.send(if for_session { Reply::ForSession } else { Reply::Allow }).unwrap();
            }
            asked
        });
        // Its own: asked once, then allowed for the session.
        assert_eq!(host.allow_board_change(&call(1, false), &shop, false), Ok(()));
        assert_eq!(host.allow_board_change(&call(2, false), &shop, false), Ok(()));
        // The user's: asked each time, with no session to allow, under Allow too.
        assert_eq!(host.allow_board_change(&call(3, false), &shop, true), Ok(()));
        *host.changes.lock().unwrap() = AgentChanges::Allow;
        assert_eq!(host.allow_board_change(&call(4, false), &shop, true), Ok(()));
        assert_eq!(host.allow_board_change(&call(5, false), &shop, false), Ok(()));
        *host.changes.lock().unwrap() = AgentChanges::Never;
        assert_eq!(host.allow_board_change(&call(6, false), &shop, false), Err(READ_ONLY.into()));
        drop(host);
        assert_eq!(user.join().unwrap(), [(1, true), (3, false), (4, false)]);
    }

    #[test]
    fn a_change_waits_for_an_answer() {
        let mut activity = Activity::default();
        let agent = Agent { session: "s1".into(), name: "claude-code".into(), title: None, version: "2".into(), protocol: "x".into() };
        activity.receive(Message::Event(Event::Connected(agent)));
        activity.receive(Message::Event(Event::Started(call(1, true))));
        assert_eq!((activity.connected(), activity.calls[0].agent.as_str()), ((1, true), "claude-code"));
        let (reply, answer) = mpsc::channel();
        activity.receive(Message::Ask { call: 1, reply, for_session: true });
        assert_eq!(activity.asking(), 1);
        activity.answer(1, Reply::Decline);
        assert_eq!((answer.recv().unwrap(), activity.asking()), (Reply::Decline, 0));
        // Asked about a call it doesn't know: declined at once.
        let (reply, answer) = mpsc::channel();
        activity.receive(Message::Ask { call: 9, reply, for_session: true });
        assert_eq!(answer.recv().unwrap(), Reply::Decline);
        // Allowed for the session: the agent may change that connection.
        activity.receive(Message::Event(Event::Started(call(2, true))));
        let (reply, answer) = mpsc::channel();
        activity.receive(Message::Ask { call: 2, reply, for_session: true });
        activity.answer(2, Reply::ForSession);
        assert_eq!((answer.recv().unwrap(), activity.agents[0].allowed.clone()), (Reply::ForSession, vec!["Shop".to_string()]));
        let outcome = Outcome { ok: true, summary: "1 row changed".into(), elapsed: Duration::ZERO, preview: None };
        activity.receive(Message::Event(Event::Finished { call: 2, outcome }));
        let outcome = Outcome { ok: false, summary: "declined".into(), elapsed: Duration::ZERO, preview: None };
        activity.receive(Message::Event(Event::Finished { call: 1, outcome }));
        assert!(!activity.busy("s1"));
        activity.receive(Message::Event(Event::Disconnected { session: "s1".into() }));
        activity.clear();
        assert!(activity.calls.is_empty() && activity.agents.is_empty());
    }

    #[test]
    fn says_who_works_on_a_connection() {
        let mut activity = Activity::default();
        for (session, name) in [("s1", "claude-code"), ("s2", "cursor")] {
            let agent = Agent { session: session.into(), name: name.into(), title: None, version: "1".into(), protocol: "x".into() };
            activity.receive(Message::Event(Event::Connected(agent)));
        }
        let shop = ConnectionConfig { name: "Shop".into(), ..ConnectionConfig::new(tm_core::Driver::Postgres) };
        let other = ConnectionConfig { name: "Other".into(), ..shop.clone() };
        assert_eq!(activity.working_on(&shop), None);
        activity.receive(Message::Event(Event::Started(call(1, true))));
        let working = activity.working_on(&shop).unwrap();
        assert_eq!(working.describe(), "claude-code is working on this connection");
        assert_eq!(activity.working_on(&other), None, "another connection");
        activity.receive(Message::Event(Event::Started(Call { session: "s2".into(), ..call(2, true) })));
        let (reply, _answer) = mpsc::channel();
        activity.receive(Message::Ask { call: 2, reply, for_session: false });
        assert_eq!(activity.working_on(&shop).unwrap().describe(), "cursor is waiting for you to allow a change");
        let (reply, _first_answer) = mpsc::channel();
        activity.receive(Message::Ask { call: 1, reply, for_session: false });
        assert_eq!(activity.working_on(&shop).unwrap().describe(), "claude-code and cursor are waiting for you to allow a change");
        activity.answer(2, Reply::Allow);
        assert_eq!(activity.working_on(&shop).unwrap().describe(), "claude-code is waiting for you to allow a change");
        activity.answer(1, Reply::Allow);
        assert_eq!(activity.working_on(&shop).unwrap().describe(), "claude-code and cursor are working on this connection");
        for id in [1, 2] {
            let outcome = Outcome { ok: true, summary: "done".into(), elapsed: Duration::ZERO, preview: None };
            activity.receive(Message::Event(Event::Finished { call: id, outcome }));
        }
        assert_eq!(activity.working_on(&shop), None, "finished");
    }
}
