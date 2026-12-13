//! A local [MCP](https://modelcontextprotocol.io) server: agents on this
//! machine (Claude Code, Cursor, Codex, …) list the user's connections,
//! read their schemas, run SQL and put metrics on their boards through
//! TableMinus, which keeps the passwords to itself. They can draft an issue
//! for TableMinus's developers too, which the user reads and submits.
//!
//! Beside its tools it offers resources (the connections, a connection's
//! schema, a table's structure), prompts (tasks such as exploring a
//! database) and completions of connection names.
//!
//! It speaks MCP's Streamable HTTP transport on 127.0.0.1 and answers each
//! request with one JSON response. Requests from web pages are turned away:
//! the `Host` must be the loopback address and an `Origin`, when there is
//! one, must be too. Each agent gets a session, and everything it does is
//! reported to the app as an [`Event`]. A token, when the app sets one,
//! keeps out every client it wasn't given to ([`new_token`]).
//!
//! It can listen on this machine's Tailscale address too ([`Tailnet`],
//! [`tailnet`]), for agents on the user's other machines: each request's
//! sender is looked up and let in only as the app says, and pages never.

pub mod clients;
mod feedback;
mod http;
pub mod tailnet;
mod prompts;
mod resources;
mod tools;

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use tm_core::{ConnectionConfig, Database, Driver, Tag};

pub use feedback::{Feedback, FeedbackKind, NEW_ISSUE};
pub use http::{Server, Tailnet, new_token};

/// The protocol versions the server speaks, newest first.
pub const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// What the server needs from the app. Called from the server's threads.
pub trait Host: Send + Sync + 'static {
    /// The connections agents may use.
    fn connections(&self) -> Vec<ConnectionConfig>;

    /// A connection to the database: one the app has open, or a new one.
    fn open(&self, config: &ConnectionConfig) -> Result<Arc<dyn Database>>;

    /// Whether a statement that changes data may run. May ask the user
    /// and wait for the answer. `Err` says why not, to the agent.
    fn allow_change(&self, call: &Call, config: &ConnectionConfig) -> Result<(), String>;

    /// Something happened, for the app to show.
    fn event(&self, event: Event);

    /// Make a disposable database as `request` asks, once the user allows
    /// it, and save its connection. May take a while. `Err` says why not.
    fn create_database(&self, call: &Call, request: &DatabaseRequest) -> Result<ConnectionConfig, String> {
        let _ = (call, request);
        Err("This TableMinus doesn't make databases.".into())
    }

    /// Remove a disposable database, its data and its connection.
    fn drop_database(&self, call: &Call, config: &ConnectionConfig) -> Result<(), String> {
        let _ = (call, config);
        Err("This TableMinus doesn't remove databases.".into())
    }

    /// The connection's metrics boards.
    fn boards(&self, config: &ConnectionConfig) -> Result<Vec<Board>, String> {
        let _ = config;
        Err("This TableMinus doesn't keep metrics boards.".into())
    }

    /// Put `metric` on the connection's board named `board` (the first
    /// when empty, a new one when no board has that name), once the user
    /// allows it.
    fn add_metric(&self, call: &Call, config: &ConnectionConfig, board: &str, metric: &Metric) -> Result<Placed, String> {
        let _ = (call, config, board, metric);
        Err("This TableMinus doesn't keep metrics boards.".into())
    }

    /// Change the metric `id` names as `change` says, once the user
    /// allows it.
    fn update_metric(&self, call: &Call, config: &ConnectionConfig, id: &str, change: &MetricChange) -> Result<(), String> {
        let _ = (call, config, id, change);
        Err("This TableMinus doesn't keep metrics boards.".into())
    }

    /// Take the metric `id` names off its board, once the user allows it.
    fn remove_metric(&self, call: &Call, config: &ConnectionConfig, id: &str) -> Result<(), String> {
        let _ = (call, config, id);
        Err("This TableMinus doesn't keep metrics boards.".into())
    }

    /// Show the user `feedback` for TableMinus's developers and, once they
    /// allow it, open it in their browser as a GitHub issue, filled in, for
    /// them to submit there. Gives the link opened.
    fn send_feedback(&self, call: &Call, feedback: &Feedback) -> Result<String, String> {
        let _ = (call, feedback);
        Err("This TableMinus doesn't send feedback.".into())
    }
}

/// A connection's metrics board, as `list_boards` gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Board {
    pub name: String,
    pub metrics: Vec<Metric>,
}

/// What a board shows: a query's rows as a table, one figure (a
/// scoreboard) or a chart. Read from a board, it may be one of the
/// controls too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metric {
    /// What `update_metric` and `remove_metric` know it by; empty in one
    /// being added.
    pub id: String,
    /// `table`, `scoreboard`, `bar`, `line` or `pie`; on a board also
    /// `input`, `dropdown`, `button`, `exporter`, `importer` or
    /// `connection`.
    pub kind: String,
    /// Shown above it; its kind's name when empty.
    pub title: String,
    pub sql: String,
    /// The column for a chart's x axis, a pie's labels or a scoreboard's
    /// figure: the first when empty.
    pub x: String,
    /// The columns charted (a pie's value is the first), or a
    /// scoreboard's line under the figure: the next column when empty.
    pub y: Vec<String>,
    /// Seconds between runs; `None` runs it only when the board opens and
    /// by its refresh button.
    pub refresh: Option<u32>,
    /// The agent that added it; empty when the user did.
    pub added_by: String,
}

/// Where `add_metric` put a metric.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Placed {
    /// Its board's name.
    pub board: String,
    pub id: String,
}

/// What `update_metric` changes in a metric: each field that is `Some`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetricChange {
    pub kind: Option<String>,
    pub title: Option<String>,
    pub sql: Option<String>,
    /// Empty: the first column again.
    pub x: Option<String>,
    /// Empty: the next column again.
    pub y: Option<Vec<String>>,
    /// `Some(None)` stops its timed refresh.
    pub refresh: Option<Option<u32>>,
}

/// A disposable database an agent asks for (`create_database`).
#[derive(Clone, Debug, PartialEq)]
pub struct DatabaseRequest {
    /// PostgreSQL, MySQL or Redis.
    pub engine: Driver,
    /// Its connection's name, when the agent gives one.
    pub name: Option<String>,
    /// How long to keep it.
    pub lifetime: Duration,
    /// The saved connection whose tables (no rows) it starts with.
    pub schema_from: Option<ConnectionConfig>,
}

/// An agent that started a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub session: String,
    /// The client's name, e.g. `claude-code`.
    pub name: String,
    /// The name it is shown by, when it gives one.
    pub title: Option<String>,
    pub version: String,
    /// The protocol version agreed on.
    pub protocol: String,
}

impl Agent {
    /// The name to show.
    pub fn label(&self) -> &str {
        self.title.as_deref().filter(|t| !t.is_empty()).unwrap_or(&self.name)
    }
}

/// A tool an agent called.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub id: u64,
    pub session: String,
    pub tool: String,
    /// The connection it names: the saved name when there is one by that
    /// name, else as the agent wrote it.
    pub connection: Option<String>,
    /// The engine and tag of that connection, when it was found.
    pub driver: Option<Driver>,
    pub tag: Tag,
    /// The SQL run, or the table described.
    pub subject: Option<String>,
    /// Whether it changes data.
    pub changes: bool,
    /// The machine the agent is on (as "on homebox"), when it isn't this
    /// one.
    pub elsewhere: Option<String>,
}

/// How a call ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    /// One line: "12 rows", "3 rows changed", or the error.
    pub summary: String,
    pub elapsed: Duration,
    /// The start of the rows the agent got back.
    pub preview: Option<Preview>,
}

/// Rows as text, for a look at what an agent saw.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preview {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// An agent started a session.
    Connected(Agent),
    /// It ended it, or the server stopped.
    Disconnected { session: String },
    Started(Call),
    Finished { call: u64, outcome: Outcome },
}
