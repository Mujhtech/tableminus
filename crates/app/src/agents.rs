//! The local MCP server ([`tm_mcp`]) in the app: started and stopped with
//! the Agents preference, given the saved connections and those open in
//! windows, and reporting what agents do to [`Activity`], which the Agent
//! Activity window shows as it happens.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, SystemTime},
};

use anyhow::{Result, bail};
use gpui_kit::{App, AppContext as _, Entity, Global};
use tm_core::{ConnectionConfig, Database};
use tm_mcp::{Agent, Call, Event, Outcome};
use tm_store::{AgentChanges, Store};

use crate::state::AppState;

/// How long an agent waits for the user to allow a change.
const ASK_TIMEOUT: Duration = Duration::from_secs(120);
/// Calls kept in the activity list.
const KEEP_CALLS: usize = 500;

pub struct Agents {
    pub activity: Entity<Activity>,
    host: Arc<AppHost>,
    server: Option<tm_mcp::Server>,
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
    /// Waiting for the user to allow it.
    Asking(mpsc::Sender<bool>),
    Done(Outcome),
}

impl CallState {
    pub fn is_running(&self) -> bool {
        !matches!(self, CallState::Done(_))
    }
}

/// From the server's threads to the app's.
enum Message {
    Event(Event),
    Ask { call: u64, reply: mpsc::Sender<bool> },
}

impl Activity {
    fn receive(&mut self, message: Message) {
        let now = SystemTime::now();
        match message {
            Message::Event(Event::Connected(agent)) => {
                self.agents.retain(|a| a.agent.session != agent.session);
                self.agents.insert(0, AgentEntry { agent, since: now, last: now, calls: 0, gone: false });
            }
            Message::Event(Event::Disconnected { session }) => {
                if let Some(entry) = self.agents.iter_mut().find(|a| a.agent.session == session) {
                    entry.gone = true;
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
            Message::Ask { call, reply } => match self.call_mut(call) {
                Some(entry) => entry.state = CallState::Asking(reply),
                None => {
                    reply.send(false).ok();
                }
            },
        }
    }

    fn call_mut(&mut self, id: u64) -> Option<&mut CallEntry> {
        self.calls.iter_mut().rev().find(|c| c.call.id == id)
    }

    /// Allow or decline a change an agent asked to make.
    pub fn answer(&mut self, call: u64, allow: bool) {
        if let Some(entry) = self.call_mut(call)
            && let CallState::Asking(reply) = &entry.state
        {
            reply.send(allow).ok();
            entry.state = CallState::Running;
        }
    }

    /// Calls waiting for the user.
    pub fn asking(&self) -> usize {
        self.calls.iter().filter(|c| matches!(c.state, CallState::Asking(_))).count()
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
            AgentChanges::Never => {
                return Err("TableMinus lets agents only read. The user can allow changes in Preferences → Agents.".into());
            }
            AgentChanges::Allow if ask == tm_core::Ask::Nothing => return Ok(()),
            _ => {}
        }
        let (reply, answer) = mpsc::channel();
        self.messages.try_send(Message::Ask { call: call.id, reply }).map_err(|_| "TableMinus is closing.".to_string())?;
        match answer.recv_timeout(ASK_TIMEOUT) {
            Ok(true) => Ok(()),
            Ok(false) => Err("The user declined to run this statement.".into()),
            Err(_) => Err("No one answered in TableMinus within two minutes, so the statement didn't run.".into()),
        }
    }

    fn event(&self, event: Event) {
        self.messages.try_send(Message::Event(event)).ok();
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
    });
    let activity = cx.new(|_| Activity::default());
    cx.set_global(Agents { activity, host, server: None, next_token: 1 });
    cx.spawn(async move |cx| {
        while let Ok(message) = inbox.recv().await {
            cx.update(|cx| receive(message, cx));
        }
    })
    .detach();
    apply_settings(cx);
}

fn receive(message: Message, cx: &mut App) {
    let ask = matches!(message, Message::Ask { .. });
    let activity = cx.global::<Agents>().activity.clone();
    activity.update(cx, |activity, cx| {
        activity.receive(message);
        cx.notify();
    });
    // The user has to see it to answer it.
    if ask {
        crate::open_agents(cx);
    }
}

/// Start, stop or move the server as the preferences now say.
pub fn apply_settings(cx: &mut App) {
    let settings = AppState::settings(cx).agents;
    let agents = cx.global_mut::<Agents>();
    *agents.host.changes.lock().unwrap() = settings.changes;
    let port = agents.server.as_ref().map(|server| server.port());
    if settings.enabled && port == Some(settings.port) {
        return;
    }
    // Stopped before starting again: a new port, or off.
    agents.server = None;
    agents.host.own.lock().unwrap().clear();
    let mut error = None;
    if settings.enabled {
        match tm_mcp::Server::start(settings.port, agents.host.clone()) {
            Ok(server) => agents.server = Some(server),
            Err(err) => error = Some(format!("{err:#}")),
        }
    }
    let url = agents.server.as_ref().map(|server| server.url());
    let activity = agents.activity.clone();
    activity.update(cx, |activity, cx| {
        activity.url = url;
        activity.error = error;
        cx.notify();
    });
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

pub fn closed(token: u64, cx: &mut App) {
    cx.global::<Agents>().host.open.lock().unwrap().remove(&token);
}

pub fn activity(cx: &App) -> Entity<Activity> {
    cx.global::<Agents>().activity.clone()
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
        }
    }

    #[test]
    fn a_change_waits_for_an_answer() {
        let mut activity = Activity::default();
        let agent = Agent { session: "s1".into(), name: "claude-code".into(), title: None, version: "2".into(), protocol: "x".into() };
        activity.receive(Message::Event(Event::Connected(agent)));
        activity.receive(Message::Event(Event::Started(call(1, true))));
        assert_eq!((activity.connected(), activity.calls[0].agent.as_str()), ((1, true), "claude-code"));
        let (reply, answer) = mpsc::channel();
        activity.receive(Message::Ask { call: 1, reply });
        assert_eq!(activity.asking(), 1);
        activity.answer(1, false);
        assert_eq!((answer.recv().unwrap(), activity.asking()), (false, 0));
        // Asked about a call it doesn't know: declined at once.
        let (reply, answer) = mpsc::channel();
        activity.receive(Message::Ask { call: 9, reply });
        assert!(!answer.recv().unwrap());
        let outcome = Outcome { ok: false, summary: "declined".into(), elapsed: Duration::ZERO, preview: None };
        activity.receive(Message::Event(Event::Finished { call: 1, outcome }));
        assert!(!activity.busy("s1"));
        activity.receive(Message::Event(Event::Disconnected { session: "s1".into() }));
        activity.clear();
        assert!(activity.calls.is_empty() && activity.agents.is_empty());
    }
}
