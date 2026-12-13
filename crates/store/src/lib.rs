//! What TableMinus remembers between launches: saved connections, query
//! history and favourite queries, as JSON files in the config directory, and
//! connection passwords in the system keychain.

mod secrets;

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use tm_ai::{AiSettings, Provider, Role};
use tm_core::{ConnectionConfig, ParamStyle};

pub use secrets::{Keychain, MemorySecrets, Secrets};

const CONNECTIONS: &str = "connections.json";
const HISTORY: &str = "history.jsonl";
const FAVORITES: &str = "favorites.json";
const SETTINGS: &str = "settings.json";
const UI: &str = "ui.json";
/// A folder of migration checkpoints, one file each.
const MIGRATIONS: &str = "migrations";
const CHATS: &str = "chats";
const METRICS: &str = "metrics";
/// Chats kept for each connection.
pub const CHAT_LIMIT: usize = 20;
/// History is trimmed back to this many entries when it grows past twice that.
const HISTORY_LIMIT: usize = 5_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

/// How the interface was left: what is folded, where diagram cards were
/// moved. Not preferences, so not in the Settings window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    /// The sidebar tree's folds switched from how they start, per place
    /// (see [`UiState::place`]).
    pub sidebar_folds: BTreeMap<String, BTreeSet<String>>,
    /// Folded groups in the connection list.
    pub folded_groups: BTreeSet<String>,
    /// Where cards were dragged in the ER diagram, per place: table (with
    /// its schema) to its top left, in points.
    pub diagram_positions: BTreeMap<String, BTreeMap<String, (i32, i32)>>,
    /// The tabs left open, per place, opened again on connecting.
    pub open_tabs: BTreeMap<String, OpenTabs>,
    /// The connections each window had open when TableMinus quit, to open
    /// again at launch. Without passwords: those are in the keychain.
    pub reopen: Vec<Vec<ConnectionConfig>>,
}

/// One database's tabs, as they were left.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenTabs {
    pub tabs: Vec<SavedTab>,
    /// The one in front.
    pub active: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedTab {
    Table {
        schema: Option<String>,
        name: String,
        view: bool,
    },
    /// A query, unsaved text and all; with its file when it has one.
    Query {
        title: String,
        text: String,
        path: Option<std::path::PathBuf>,
        modified: bool,
    },
    Diagram,
}

impl UiState {
    /// The key for one database of one connection: schemas differ between
    /// databases.
    pub fn place(connection_id: u64, database: &str) -> String {
        format!("{connection_id}/{database}")
    }
}

/// Preferences (TableMinus → Settings…).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    /// The theme in light mode, by name (its light variant).
    pub theme: String,
    /// The theme in dark mode (its dark variant); empty: `theme`'s.
    pub dark_theme: String,
    /// The fonts of the interface, the grid and the SQL editor.
    pub fonts: Fonts,
    /// Colours changed in Preferences → Appearance: `#rrggbb` by role, by
    /// theme variant (`Name/light`, `Name/dark`).
    pub colors: BTreeMap<String, BTreeMap<String, String>>,
    /// Rows per page in table tabs.
    pub page_size: usize,
    /// The most rows of a result a query tab reads; 0 reads them all.
    pub query_rows: usize,
    /// Ask before committing grid edits or running writes on every
    /// connection, not only those tagged Production.
    pub always_confirm: bool,
    /// The safe mode a new connection starts with, as its
    /// `options["safe_mode"]` holds it; empty follows the tag.
    pub default_safe_mode: String,
    /// Confirm an UPDATE or DELETE without WHERE even where the
    /// connection's safe mode wouldn't ask.
    pub warn_without_where: bool,
    /// The grid's font size, in points (and the editor's, unless
    /// `fonts.editor_size` gives its own).
    pub font_size: u8,
    /// Save queries that are run to the History list.
    pub record_history: bool,
    /// Open the connections left open at quitting again at launch.
    pub reopen_at_startup: bool,
    /// Notify when a long query finishes while its window isn't in front.
    pub notify_queries: bool,
    /// Notify when an agent asks to change data while TableMinus is in the
    /// background.
    pub notify_agents: bool,
    /// Look for a newer TableMinus at launch and once a day.
    pub check_updates: bool,
    /// Seconds a query tab's run may take before it is cancelled; 0 lets
    /// it run.
    pub query_timeout: u64,
    /// Ping servers every 30 seconds, for connections that set no keep
    /// alive of their own.
    pub keep_alive: bool,
    /// How the SQL editor helps while typing.
    pub editor: EditorSettings,
    /// How rows copied or exported as CSV are written.
    pub csv: CsvSettings,
    /// Number rows down the left of tables and query results.
    pub row_numbers: bool,
    /// More folders of connections, each listed on its own on the
    /// connections screen (a team's, say, in a shared folder).
    pub connection_folders: Vec<String>,
    /// Where history and favorites are kept; empty: with the settings.
    pub queries_folder: String,
    /// Where connections, open tabs, migrations and chats are kept; empty:
    /// with the settings.
    pub data_folder: String,
    /// Shortcuts changed in Preferences → Keymap: keys (such as
    /// `cmd-shift-k`) by action name, empty for none.
    pub keymap: BTreeMap<String, String>,
    /// Tables the engine's statistics put above this many rows show that
    /// estimate rather than being counted; 0 counts every table.
    pub estimate_rows_over: u64,
    /// The assistant's provider and model; its key is in the keychain.
    pub ai: AiSettings,
    /// The local MCP server that lets agents use the connections.
    pub agents: AgentSettings,
    /// Where disposable databases run: a Docker context (or `ssh://`
    /// address) naming another machine; empty: this Mac.
    pub disposable_host: String,
}

/// The fonts of Preferences → Appearance. An empty family is the default
/// one: the system's for the interface, the interface's for the grid, the
/// system's monospaced one for the editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fonts {
    pub interface: String,
    /// The interface's body text, in points.
    pub interface_size: u8,
    pub grid: String,
    /// How much room a grid row gives its text.
    pub density: Density,
    pub editor: String,
    /// Points; 0: the grid's size.
    pub editor_size: u8,
    /// The editor's line height, in tenths of its font size.
    pub line_height: u8,
}

impl Default for Fonts {
    fn default() -> Self {
        Self {
            interface: String::new(),
            interface_size: 13,
            grid: String::new(),
            density: Density::Regular,
            editor: String::new(),
            editor_size: 0,
            line_height: 15,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    Compact,
    #[default]
    Regular,
    Spacious,
}

/// How the SQL editor helps while typing, indents and runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorSettings {
    /// Write keywords in capitals as a space or bracket follows them.
    pub uppercase_keywords: bool,
    /// Type the closing bracket or quote with the opening one.
    pub close_pairs: bool,
    /// The keys that take a completion.
    pub complete_with: CompleteKey,
    /// Indent with tabs rather than spaces.
    pub hard_tabs: bool,
    /// Spaces to an indent (and to a tab).
    pub indent_width: u8,
    /// Ask for `:name` parameters before a query runs.
    pub params: bool,
    /// Look for them inside quoted text too.
    pub params_in_strings: bool,
    pub param_style: ParamStyle,
    /// Write a query opened from a file back to it as it is edited.
    pub autosave_files: bool,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            uppercase_keywords: true,
            close_pairs: true,
            complete_with: CompleteKey::EnterOrTab,
            hard_tabs: false,
            indent_width: 2,
            params: false,
            params_in_strings: false,
            param_style: ParamStyle::Colon,
            autosave_files: false,
        }
    }
}

/// The keys that take the completion picked in the editor's list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompleteKey {
    #[default]
    EnterOrTab,
    Enter,
    Tab,
}

impl CompleteKey {
    pub const ALL: [CompleteKey; 3] = [CompleteKey::EnterOrTab, CompleteKey::Enter, CompleteKey::Tab];

    pub fn label(self) -> &'static str {
        match self {
            CompleteKey::EnterOrTab => "Enter or Tab",
            CompleteKey::Enter => "Enter",
            CompleteKey::Tab => "Tab",
        }
    }
}

/// How CSV is written, on copy and export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CsvSettings {
    pub delimiter: CsvDelimiter,
    pub quoting: CsvQuoting,
    pub line_break: LineBreak,
    pub decimal: DecimalMark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CsvDelimiter {
    #[default]
    Comma,
    Semicolon,
    Tab,
    Pipe,
}

impl CsvDelimiter {
    pub const ALL: [CsvDelimiter; 4] = [CsvDelimiter::Comma, CsvDelimiter::Semicolon, CsvDelimiter::Tab, CsvDelimiter::Pipe];

    pub fn char(self) -> char {
        match self {
            CsvDelimiter::Comma => ',',
            CsvDelimiter::Semicolon => ';',
            CsvDelimiter::Tab => '\t',
            CsvDelimiter::Pipe => '|',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CsvDelimiter::Comma => "Comma",
            CsvDelimiter::Semicolon => "Semicolon",
            CsvDelimiter::Tab => "Tab",
            CsvDelimiter::Pipe => "Pipe",
        }
    }
}

/// When a field is put in double quotes; ones holding the delimiter, a
/// quote or a line break always are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CsvQuoting {
    #[default]
    IfNeeded,
    Text,
    All,
}

impl CsvQuoting {
    pub const ALL: [CsvQuoting; 3] = [CsvQuoting::IfNeeded, CsvQuoting::Text, CsvQuoting::All];

    pub fn label(self) -> &'static str {
        match self {
            CsvQuoting::IfNeeded => "Quote if needed",
            CsvQuoting::Text => "Quote text",
            CsvQuoting::All => "Quote every field",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineBreak {
    /// `\r\n`, as RFC 4180 and Excel have it.
    #[default]
    Crlf,
    Lf,
    Cr,
}

impl LineBreak {
    pub const ALL: [LineBreak; 3] = [LineBreak::Crlf, LineBreak::Lf, LineBreak::Cr];

    pub fn text(self) -> &'static str {
        match self {
            LineBreak::Crlf => "\r\n",
            LineBreak::Lf => "\n",
            LineBreak::Cr => "\r",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineBreak::Crlf => "\\r\\n",
            LineBreak::Lf => "\\n",
            LineBreak::Cr => "\\r",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DecimalMark {
    #[default]
    Dot,
    Comma,
}

/// What agents may do through the MCP server, on this Mac and, when let
/// in, on the user's tailnet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSettings {
    /// Whether the server runs.
    pub enabled: bool,
    /// The port it listens on, on 127.0.0.1.
    pub port: u16,
    pub changes: AgentChanges,
    /// Listen on this Mac's Tailscale address too, on the same port, for
    /// agents on the user's other machines.
    pub tailnet: bool,
    /// Tailscale logins let in from the tailnet besides the user's own
    /// machines.
    pub tailnet_logins: Vec<String>,
    /// Whether agents must send [`token`](Self::token) with each request.
    pub require_token: bool,
    /// The token, kept while it isn't required so that turning it back on
    /// doesn't undo the agents set up with it. Agents keep it in their own
    /// settings files in the clear, so it is kept here too, not in the
    /// keychain.
    pub token: String,
}

impl AgentSettings {
    /// The token agents must send, when one is required.
    pub fn required_token(&self) -> Option<&str> {
        Some(self.token.trim()).filter(|token| self.require_token && !token.is_empty())
    }
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 7420,
            changes: AgentChanges::Ask,
            tailnet: false,
            tailnet_logins: Vec::new(),
            require_token: false,
            token: String::new(),
        }
    }
}

/// Whether an agent's statements that change data run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentChanges {
    /// Agents only read.
    Never,
    /// The user allows or declines each one.
    #[default]
    Ask,
    /// They run, except on connections tagged Production, which ask.
    Allow,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            theme: "TableMinus".into(),
            dark_theme: String::new(),
            fonts: Fonts::default(),
            colors: BTreeMap::new(),
            page_size: 300,
            query_rows: 1000,
            always_confirm: false,
            default_safe_mode: String::new(),
            warn_without_where: true,
            font_size: 13,
            record_history: true,
            reopen_at_startup: true,
            notify_queries: true,
            notify_agents: true,
            check_updates: true,
            query_timeout: 0,
            keep_alive: true,
            editor: EditorSettings::default(),
            csv: CsvSettings::default(),
            row_numbers: false,
            keymap: BTreeMap::new(),
            connection_folders: Vec::new(),
            queries_folder: String::new(),
            data_folder: String::new(),
            estimate_rows_over: 1_000_000,
            ai: AiSettings::default(),
            agents: AgentSettings::default(),
            disposable_host: String::new(),
        }
    }
}

impl Settings {
    /// Values within the ranges the app supports.
    pub fn clamped(mut self) -> Self {
        self.page_size = self.page_size.clamp(10, 100_000);
        if self.query_rows > 0 {
            self.query_rows = self.query_rows.clamp(10, 10_000_000);
        }
        self.font_size = self.font_size.clamp(9, 24);
        if self.fonts.editor_size > 0 {
            self.fonts.editor_size = self.fonts.editor_size.clamp(9, 24);
        }
        self.fonts.interface_size = self.fonts.interface_size.clamp(11, 16);
        self.fonts.line_height = self.fonts.line_height.clamp(10, 25);
        self.editor.indent_width = self.editor.indent_width.clamp(1, 8);
        self.query_timeout = self.query_timeout.min(24 * 60 * 60);
        if self.agents.port < 1024 {
            self.agents.port = AgentSettings::default().port;
        }
        self
    }
}

/// One query that was run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub connection_id: u64,
    /// The database it ran in, on a server that has several. Older entries,
    /// and files, don't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub sql: String,
    /// Seconds since the Unix epoch.
    pub at: u64,
    pub elapsed_ms: u64,
    pub ok: bool,
}

impl HistoryEntry {
    pub fn now(connection_id: u64, sql: impl Into<String>, elapsed_ms: u64, ok: bool) -> Self {
        Self {
            connection_id,
            database: None,
            sql: sql.into(),
            at: unix_now(),
            elapsed_ms,
            ok,
        }
    }

    /// The same, run in `database` (none when empty).
    pub fn in_database(self, database: &str) -> Self {
        Self {
            database: Some(database.to_string()).filter(|name| !name.is_empty()),
            ..self
        }
    }
}

/// A saved query. `connection_id: None` makes it available everywhere.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Favorite {
    pub id: u64,
    pub name: String,
    pub sql: String,
    #[serde(default)]
    pub connection_id: Option<u64>,
}

pub struct Store {
    /// Where the settings are, and the rest unless they say otherwise.
    dir: PathBuf,
    secrets: Box<dyn Secrets>,
    /// Where the settings put the rest.
    folders: std::sync::RwLock<Folders>,
}

/// The folders data is kept in, as the settings name them.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Folders {
    queries: PathBuf,
    data: PathBuf,
}

/// The data a folder of Preferences → Connections holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataFolder {
    /// History and favorites.
    Queries,
    /// Connections, open tabs, migrations and chats.
    Data,
}

impl DataFolder {
    /// What it holds, by file or folder name.
    fn names(self) -> &'static [&'static str] {
        match self {
            DataFolder::Queries => &[HISTORY, FAVORITES],
            DataFolder::Data => &[CONNECTIONS, UI, MIGRATIONS, CHATS, METRICS],
        }
    }
}

/// What moving a kind of data to another folder did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// Files and folders copied there.
    pub copied: usize,
    /// Ones it had already, kept and used from now on.
    pub kept: usize,
}

impl Store {
    /// The platform config directory (`~/Library/Application Support` on
    /// macOS), with passwords in the system keychain.
    pub fn open_default() -> Self {
        let dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("tableminus");
        Self::at(dir, Box::new(Keychain::new("TableMinus")))
    }

    pub fn at(dir: impl Into<PathBuf>, secrets: Box<dyn Secrets>) -> Self {
        let dir = dir.into();
        let folders = Folders { queries: dir.clone(), data: dir.clone() };
        let this = Self {
            dir,
            secrets,
            folders: std::sync::RwLock::new(folders),
        };
        this.locate(&this.settings());
        this
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The folder `settings` keep `kind` in.
    pub fn folder(&self, kind: DataFolder, settings: &Settings) -> PathBuf {
        let named = match kind {
            DataFolder::Queries => &settings.queries_folder,
            DataFolder::Data => &settings.data_folder,
        };
        match named.trim() {
            "" => self.dir.clone(),
            named => PathBuf::from(named),
        }
    }

    /// Read and write data where `settings` say.
    fn locate(&self, settings: &Settings) {
        let folders = Folders {
            queries: self.folder(DataFolder::Queries, settings),
            data: self.folder(DataFolder::Data, settings),
        };
        *self.folders.write().unwrap() = folders;
    }

    fn path(&self, name: &str) -> PathBuf {
        let folders = self.folders.read().unwrap();
        // `migrations/…` and `chats/…` are in the folder of their kind.
        let top = name.split('/').next().unwrap_or(name);
        let folder = match top {
            SETTINGS => &self.dir,
            _ if DataFolder::Queries.names().contains(&top) => &folders.queries,
            _ => &folders.data,
        };
        folder.join(name)
    }

    /// Copy `kind`'s data to `to`, before the settings name it: what `to`
    /// lacks is copied from where it is now; what it has already (another
    /// Mac's, say) is kept, and used. Nothing is removed. Blocking.
    pub fn copy_data(&self, kind: DataFolder, to: &Path) -> Result<Moved> {
        fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
        let mut moved = Moved::default();
        for name in kind.names() {
            let (from, there) = (self.path(name), to.join(name));
            if from == there || !from.exists() {
                continue;
            }
            if there.exists() {
                moved.kept += 1;
                continue;
            }
            copy_all(&from, &there).with_context(|| format!("copying {}", from.display()))?;
            moved.copied += 1;
        }
        Ok(moved)
    }

    fn read_json<T: for<'de> Deserialize<'de> + Default>(&self, name: &str) -> T {
        read_json_at(&self.path(name))
    }

    fn write_json<T: Serialize>(&self, name: &str, value: &T) -> Result<()> {
        write_json_at(&self.path(name), value)
    }

    /// The folders of connections Preferences add (see
    /// [`Settings::connection_folders`]).
    pub fn sources(&self) -> Vec<PathBuf> {
        self.settings().connection_folders.into_iter().map(PathBuf::from).collect()
    }

    /// The connections file of `source`, a folder of them, or this Mac's.
    fn connections_file(&self, source: Option<&Path>) -> PathBuf {
        match source {
            Some(folder) => folder.join(CONNECTIONS),
            None => self.path(CONNECTIONS),
        }
    }

    /// Fill in `connection`'s passwords from the keychain. A password still
    /// in the file predates the keychain; it stays, and the next save moves
    /// it.
    fn fill_secrets(&self, connection: &mut ConnectionConfig) {
        if connection.password.is_empty() {
            connection.password = self.secrets.get(&account(connection.id)).unwrap_or_default();
        }
        if let Some(ssh) = &mut connection.ssh {
            ssh.password = self.secrets.get(&ssh_account(connection.id)).unwrap_or_default();
        }
    }

    pub fn settings(&self) -> Settings {
        self.read_json::<Settings>(SETTINGS).clamped()
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        self.write_json(SETTINGS, &settings.clone().clamped())?;
        self.locate(settings);
        Ok(())
    }

    /// The API key kept for `provider`, if any.
    pub fn ai_key(&self, provider: Provider) -> Option<String> {
        self.secrets.get(&provider.key_account()).filter(|key| !key.trim().is_empty())
    }

    /// Keep `key` for `provider` in the keychain; an empty one is removed.
    pub fn set_ai_key(&self, provider: Provider, key: &str) -> Result<()> {
        let key = key.trim();
        if key.is_empty() {
            self.secrets.delete(&provider.key_account());
            Ok(())
        } else {
            self.secrets.set(&provider.key_account(), key)
        }
    }

    pub fn ui_state(&self) -> UiState {
        self.read_json(UI)
    }

    pub fn save_ui_state(&self, state: &UiState) -> Result<()> {
        self.write_json(UI, state)
    }

    /// Saved connections, this Mac's and then each folder's (see
    /// [`sources`](Self::sources)), without reading the keychain: passwords
    /// are empty (unless one still sits in the file).
    pub fn connection_list(&self) -> Vec<ConnectionConfig> {
        let mut list = self.connections_except(None);
        list.splice(0..0, read_json_at::<Vec<ConnectionConfig>>(&self.path(CONNECTIONS)));
        let mut seen = HashSet::new();
        list.retain(|c| seen.insert(c.id));
        list
    }

    /// The connections of every source but `source` (None: this Mac's,
    /// leaving only the folders'), without passwords.
    fn connections_except(&self, source: Option<&Path>) -> Vec<ConnectionConfig> {
        let folders = self.sources();
        let others = std::iter::once(None)
            .chain(folders.iter().map(|folder| Some(folder.as_path())))
            .filter(|other| *other != source);
        others.flat_map(|other| read_json_at::<Vec<ConnectionConfig>>(&self.connections_file(other))).collect()
    }

    /// One saved connection with its passwords filled in, this Mac's or a
    /// folder's.
    pub fn connection(&self, id: u64) -> Option<ConnectionConfig> {
        let mut connection = self.connection_list().into_iter().find(|c| c.id == id)?;
        self.fill_secrets(&mut connection);
        Some(connection)
    }

    /// This Mac's saved connections with their passwords filled in.
    pub fn connections(&self) -> Vec<ConnectionConfig> {
        self.connections_in(None)
    }

    /// The connections of `source` (a folder of them, or None: this Mac's),
    /// with this Mac's passwords for them.
    pub fn connections_in(&self, source: Option<&Path>) -> Vec<ConnectionConfig> {
        let mut connections: Vec<ConnectionConfig> = read_json_at(&self.connections_file(source));
        for connection in &mut connections {
            self.fill_secrets(connection);
        }
        connections
    }

    /// Save connections. Passwords go to the keychain; if that fails, a
    /// password stays in the file so it isn't lost.
    pub fn save_connections(&self, connections: &[ConnectionConfig]) -> Result<()> {
        self.save_connections_in(None, connections)
    }

    /// Keep `connections` as `source`'s (None: this Mac's), their passwords
    /// in this Mac's keychain, never in the file.
    pub fn save_connections_in(&self, source: Option<&Path>, connections: &[ConnectionConfig]) -> Result<()> {
        let file = self.connections_file(source);
        let previous: HashSet<u64> = read_json_at::<Vec<ConnectionConfig>>(&file)
            .iter()
            .map(|c| c.id)
            .collect();
        let on_disk: Vec<ConnectionConfig> = connections.iter().map(|c| self.keep_secrets(c)).collect();
        let current: HashSet<u64> = connections.iter().map(|c| c.id).collect();
        self.forget_secrets(source, previous.difference(&current).copied());
        write_json_at(&file, &on_disk)
    }

    /// Save one connection among this Mac's, new or in place of the one
    /// with its id, leaving the others and their passwords be. For
    /// connections made away from the connection list (a disposable
    /// database).
    pub fn put_connection(&self, connection: &ConnectionConfig) -> Result<()> {
        let file = self.connections_file(None);
        let mut on_disk: Vec<ConnectionConfig> = read_json_at(&file);
        let stored = self.keep_secrets(connection);
        match on_disk.iter_mut().find(|c| c.id == connection.id) {
            Some(existing) => *existing = stored,
            None => on_disk.push(stored),
        }
        write_json_at(&file, &on_disk)
    }

    /// Give each of this Mac's connections an id of its own. The connection
    /// form once saved new ones without an id (0), so a second new one took
    /// the first's place, and lists keep one connection per id. Their
    /// passwords move to their new ids. Returns how many got one.
    pub fn repair_connection_ids(&self) -> Result<usize> {
        let mut seen = HashSet::new();
        let on_disk: Vec<ConnectionConfig> = read_json_at(&self.connections_file(None));
        if on_disk.iter().all(|c| c.id != 0 && seen.insert(c.id)) {
            return Ok(0);
        }
        let mut connections = self.connections_in(None);
        let mut taken: HashSet<u64> = self.connection_list().iter().map(|c| c.id).collect();
        let mut seen = HashSet::new();
        let mut repaired = 0;
        // Where the one connection without an id had its history, its
        // favorites and its chats: they're its own.
        let without: Vec<String> = connections.iter().filter(|c| c.id == 0).map(|c| format!("file:{}", c.path)).collect();
        let mut moved_to = None;
        for connection in &mut connections {
            if connection.id != 0 && seen.insert(connection.id) {
                continue;
            }
            let was_without = connection.id == 0;
            let mut id = new_id();
            while taken.contains(&id) || id == 0 {
                id += 1;
            }
            taken.insert(id);
            seen.insert(id);
            connection.id = id;
            repaired += 1;
            if was_without && without.len() == 1 {
                moved_to = Some(id);
            }
        }
        self.save_connections_in(None, &connections)?;
        if let (Some(id), Some(chat_key)) = (moved_to, without.first()) {
            self.move_connection_data(0, chat_key, id)?;
        }
        Ok(repaired)
    }

    /// Move the history, favorites and chats kept for connection `from`
    /// (its chats under `from_chat_key`) to connection `to`.
    fn move_connection_data(&self, from: u64, from_chat_key: &str, to: u64) -> Result<()> {
        let mut history = self.all_history();
        if history.iter().any(|entry| entry.connection_id == from) {
            for entry in history.iter_mut().filter(|entry| entry.connection_id == from) {
                entry.connection_id = to;
            }
            self.rewrite_history(&history)?;
        }
        let mut favorites: Vec<Favorite> = self.read_json(FAVORITES);
        if favorites.iter().any(|f| f.connection_id == Some(from)) {
            for favorite in favorites.iter_mut().filter(|f| f.connection_id == Some(from)) {
                favorite.connection_id = Some(to);
            }
            self.write_json(FAVORITES, &favorites)?;
        }
        let chats = self.chats(from_chat_key);
        if !chats.is_empty() {
            self.write_chats(&to.to_string(), chats)?;
            fs::remove_file(self.path(&keyed_file(CHATS, from_chat_key))).ok();
        }
        Ok(())
    }

    /// Forget this Mac's saved connections `ids`, and their passwords.
    pub fn remove_connections(&self, ids: &[u64]) -> Result<()> {
        let file = self.connections_file(None);
        let mut on_disk: Vec<ConnectionConfig> = read_json_at(&file);
        let before = on_disk.len();
        on_disk.retain(|c| !ids.contains(&c.id));
        if on_disk.len() == before {
            return Ok(());
        }
        self.forget_secrets(None, ids.iter().copied());
        write_json_at(&file, &on_disk)
    }

    /// `connection` as the file keeps it: its passwords go to the keychain
    /// (the database's stays in the file if that fails, so it isn't lost).
    fn keep_secrets(&self, connection: &ConnectionConfig) -> ConnectionConfig {
        let mut stored = connection.clone();
        let saved = if connection.password.is_empty() {
            self.secrets.delete(&account(connection.id));
            true
        } else {
            self.secrets.set(&account(connection.id), &connection.password).is_ok()
        };
        if saved {
            stored.password.clear();
        }
        // The SSH password is never written to the file (serde skips it);
        // without a keychain it is asked for again.
        match connection.ssh.as_ref().map(|s| s.password.as_str()) {
            Some(password) if !password.is_empty() => {
                self.secrets.set(&ssh_account(connection.id), password).ok();
            }
            _ => self.secrets.delete(&ssh_account(connection.id)),
        }
        stored
    }

    /// Delete the passwords of connections `source` no longer has, but for
    /// those another source has too.
    fn forget_secrets(&self, source: Option<&Path>, removed: impl Iterator<Item = u64>) {
        let elsewhere: HashSet<u64> = self.connections_except(source).iter().map(|c| c.id).collect();
        for id in removed.filter(|id| !elsewhere.contains(id)) {
            self.secrets.delete(&account(id));
            self.secrets.delete(&ssh_account(id));
        }
    }

    /// Write connections to a file to move them to another Mac. Passwords
    /// stay behind in the keychain.
    pub fn export_connections(&self, connections: &[ConnectionConfig], path: &Path) -> Result<()> {
        let bare: Vec<ConnectionConfig> = connections
            .iter()
            .map(|c| ConnectionConfig {
                password: String::new(),
                ..c.clone()
            })
            .collect();
        fs::write(path, serde_json::to_string_pretty(&ExportFile { tableminus: 1, connections: bare })?)
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Read connections exported by [`export_connections`](Self::export_connections)
    /// (or a bare JSON array of them), with fresh ids so they never replace
    /// existing ones.
    pub fn read_exported(path: &Path) -> Result<Vec<ConnectionConfig>> {
        let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut connections = match serde_json::from_str::<ExportFile>(&text) {
            Ok(file) => file.connections,
            Err(_) => serde_json::from_str::<Vec<ConnectionConfig>>(&text)
                .context("not a TableMinus connections file")?,
        };
        let base = new_id();
        for (ix, connection) in connections.iter_mut().enumerate() {
            connection.id = base + ix as u64;
            connection.password.clear();
        }
        Ok(connections)
    }

    pub fn record_history(&self, entry: &HistoryEntry) -> Result<()> {
        let path = self.path(HISTORY);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        writeln!(file, "{}", serde_json::to_string(entry)?)?;
        drop(file);

        let entries = self.all_history();
        if entries.len() > HISTORY_LIMIT * 2 {
            self.rewrite_history(&entries[entries.len() - HISTORY_LIMIT..])?;
        }
        Ok(())
    }

    fn all_history(&self) -> Vec<HistoryEntry> {
        let Ok(file) = fs::File::open(self.path(HISTORY)) else {
            return Vec::new();
        };
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str(&line).ok())
            .collect()
    }

    fn rewrite_history(&self, entries: &[HistoryEntry]) -> Result<()> {
        let path = self.path(HISTORY);
        let temp = path.with_extension("tmp");
        let mut text = String::new();
        for entry in entries {
            text.push_str(&serde_json::to_string(entry)?);
            text.push('\n');
        }
        fs::write(&temp, text)?;
        fs::rename(temp, path)?;
        Ok(())
    }

    /// A connection's history, newest first.
    pub fn history(&self, connection_id: u64, limit: usize) -> Vec<HistoryEntry> {
        let mut entries: Vec<HistoryEntry> = self
            .all_history()
            .into_iter()
            .filter(|e| e.connection_id == connection_id)
            .collect();
        entries.reverse();
        entries.truncate(limit);
        entries
    }

    pub fn clear_history(&self, connection_id: u64) -> Result<()> {
        let keep: Vec<HistoryEntry> = self
            .all_history()
            .into_iter()
            .filter(|e| e.connection_id != connection_id)
            .collect();
        self.rewrite_history(&keep)
    }

    /// Favourites for a connection: its own plus the global ones.
    pub fn favorites(&self, connection_id: u64) -> Vec<Favorite> {
        self.read_json::<Vec<Favorite>>(FAVORITES)
            .into_iter()
            .filter(|f| f.connection_id.is_none_or(|id| id == connection_id))
            .collect()
    }

    /// Add a favourite, or replace the one with the same id.
    pub fn save_favorite(&self, favorite: Favorite) -> Result<()> {
        let mut all: Vec<Favorite> = self.read_json(FAVORITES);
        match all.iter_mut().find(|f| f.id == favorite.id) {
            Some(existing) => *existing = favorite,
            None => all.push(favorite),
        }
        self.write_json(FAVORITES, &all)
    }

    pub fn delete_favorite(&self, id: u64) -> Result<()> {
        let mut all: Vec<Favorite> = self.read_json(FAVORITES);
        all.retain(|f| f.id != id);
        self.write_json(FAVORITES, &all)
    }

    /// The checkpoint a stopped migration left under `key`, as saved.
    pub fn migration(&self, key: &str) -> Option<serde_json::Value> {
        self.read_json::<Option<serde_json::Value>>(&migration_file(key))
    }

    /// Keep a running migration's checkpoint, so it can resume after a stop
    /// or a crash.
    pub fn save_migration(&self, key: &str, checkpoint: &serde_json::Value) -> Result<()> {
        fs::create_dir_all(self.path(MIGRATIONS))?;
        self.write_json(&migration_file(key), checkpoint)
    }

    /// Forget a migration that finished, or one that won't be resumed.
    pub fn clear_migration(&self, key: &str) -> Result<()> {
        match fs::remove_file(self.path(&migration_file(key))) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    /// The assistant's chats about the connection `key`, the latest first.
    pub fn chats(&self, key: &str) -> Vec<Chat> {
        self.read_json(&keyed_file(CHATS, key))
    }

    /// Keep `chat` (an empty one goes), the latest [`CHAT_LIMIT`].
    pub fn save_chat(&self, key: &str, chat: &Chat) -> Result<()> {
        let mut chats: Vec<Chat> = self.chats(key).into_iter().filter(|c| c.id != chat.id).collect();
        if !chat.turns.is_empty() {
            chats.push(chat.clone());
        }
        self.write_chats(key, chats)
    }

    pub fn delete_chat(&self, key: &str, id: u64) -> Result<()> {
        let chats = self.chats(key).into_iter().filter(|c| c.id != id).collect();
        self.write_chats(key, chats)
    }

    /// A connection's metrics boards (by its [`chat`](Self::chats) key), in
    /// whatever shape the app gives them; empty when there are none.
    pub fn metrics_boards<T: for<'de> Deserialize<'de> + Default>(&self, key: &str) -> T {
        self.read_json(&keyed_file(METRICS, key))
    }

    pub fn save_metrics_boards<T: Serialize>(&self, key: &str, boards: &T) -> Result<()> {
        fs::create_dir_all(self.path(METRICS))?;
        self.write_json(&keyed_file(METRICS, key), boards)
    }

    fn write_chats(&self, key: &str, mut chats: Vec<Chat>) -> Result<()> {
        chats.sort_by(|a, b| b.updated.cmp(&a.updated));
        chats.truncate(CHAT_LIMIT);
        fs::create_dir_all(self.path(CHATS))?;
        self.write_json(&keyed_file(CHATS, key), &chats)
    }
}

fn read_json_at<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

/// Write via a temporary file and rename, so a crash never leaves half a file.
fn write_json_at<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    }
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_string_pretty(value)?)?;
    fs::rename(&temp, path)?;
    Ok(())
}

/// Copy the file or folder `from` to `to`, folders whole.
fn copy_all(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_all(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(from, to).map(|_| ())
    }
}

/// `key` as a file name: anything but letters, digits, `-` and `_`
/// percent-encoded, so different keys never share a file.
fn migration_file(key: &str) -> String {
    keyed_file(MIGRATIONS, key)
}

/// `key`'s file in the folder `dir`.
fn keyed_file(dir: &str, key: &str) -> String {
    let mut name = String::from(dir);
    name.push('/');
    for byte in key.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' => name.push(byte as char),
            other => name.push_str(&format!("%{other:02X}")),
        }
    }
    name.push_str(".json");
    name
}

/// A chat with the assistant, kept between launches.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Chat {
    pub id: u64,
    /// When its last message was, in seconds since the epoch.
    pub updated: u64,
    pub turns: Vec<ChatTurn>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatTurn {
    pub role: Role,
    /// What was sent, or what came back.
    pub text: String,
    /// What showed instead, for a prepared request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<String>,
    /// How an answer ended, when not plainly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Chat {
    /// Its first request, in a line.
    pub fn title(&self) -> String {
        let first = self.turns.iter().find(|t| t.role == Role::User);
        let text = first.map(|t| t.shown.as_deref().unwrap_or(&t.text)).unwrap_or_default();
        let line = text.lines().map(|l| l.replace(['*', '`'], "").trim().to_string()).find(|l| !l.is_empty());
        let line = line.as_deref().unwrap_or("New chat");
        match line.char_indices().nth(60) {
            Some((at, _)) => format!("{}…", line[..at].trim_end()),
            None => line.to_string(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct ExportFile {
    /// Format version.
    tableminus: u32,
    connections: Vec<ConnectionConfig>,
}

fn account(id: u64) -> String {
    format!("connection-{id}")
}

fn ssh_account(id: u64) -> String {
    format!("connection-{id}-ssh")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// A fresh id for a connection or favourite: milliseconds since the epoch.
pub fn new_id() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use tm_core::Driver;

    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path(), Box::new(MemorySecrets::default()));
        (dir, store)
    }

    #[test]
    fn connections_saved_without_an_id_of_their_own_get_one() {
        let (dir, store) = store();
        let saved = |id, name: &str, password: &str| ConnectionConfig {
            id,
            name: name.into(),
            password: password.into(),
            ..Default::default()
        };
        store.save_connections(&[saved(7, "staging", "s1"), saved(0, "prod", "p1")]).unwrap();
        // Written as the old form did: a second id 0, and a shared id.
        let mut file: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(CONNECTIONS)).unwrap()).unwrap();
        file.push(serde_json::json!({ "id": 0, "name": "sandbox", "driver": "Postgres" }));
        file.push(serde_json::json!({ "id": 7, "name": "staging copy", "driver": "Postgres" }));
        std::fs::write(dir.path().join(CONNECTIONS), serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(store.connection_list().len(), 2, "one per id");

        assert_eq!(store.repair_connection_ids().unwrap(), 3);
        let list = store.connection_list();
        let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["staging", "prod", "sandbox", "staging copy"]);
        assert!(list.iter().all(|c| c.id != 0));
        let prod = list.iter().find(|c| c.name == "prod").unwrap().id;
        assert_eq!(store.connection(prod).unwrap().password, "p1", "the password moved with it");
        assert_eq!(store.connection(7).unwrap().password, "s1", "the first of an id keeps it");
        assert_eq!(store.repair_connection_ids().unwrap(), 0, "nothing left to repair");
    }

    #[test]
    fn the_one_connection_without_an_id_keeps_its_history_and_favorites() {
        let (_dir, store) = store();
        store.save_connections(&[ConnectionConfig { id: 0, name: "prod".into(), ..Default::default() }]).unwrap();
        store.record_history(&HistoryEntry::now(0, "SELECT 1", 3, true)).unwrap();
        store.record_history(&HistoryEntry::now(5, "SELECT 2", 3, true)).unwrap();
        let favorite = |id, connection_id| Favorite { id, name: "f".into(), sql: "SELECT 3".into(), connection_id };
        store.save_favorite(favorite(1, Some(0))).unwrap();
        store.save_favorite(favorite(2, None)).unwrap();

        assert_eq!(store.repair_connection_ids().unwrap(), 1);
        let id = store.connection_list()[0].id;
        let history: Vec<String> = store.history(id, 10).into_iter().map(|h| h.sql).collect();
        assert_eq!(history, ["SELECT 1"]);
        assert_eq!(store.history(0, 10).len(), 0);
        assert_eq!(store.favorites(id).len(), 2, "its own and the global one");
    }

    #[test]
    fn folders_of_connections_keep_their_own() {
        let (_dir, store) = store();
        let team = tempfile::tempdir().unwrap();
        store.save_connections(&[ConnectionConfig { id: 1, name: "mine".into(), ..Default::default() }]).unwrap();
        let shared = ConnectionConfig { id: 2, name: "team".into(), password: "s3cret".into(), ..Default::default() };
        store.save_connections_in(Some(team.path()), &[shared.clone()]).unwrap();

        let file = std::fs::read_to_string(team.path().join(CONNECTIONS)).unwrap();
        assert!(file.contains("team") && !file.contains("s3cret"), "the password stays in the keychain");
        assert_eq!(store.connections_in(Some(team.path())), vec![shared.clone()]);
        assert_eq!(store.connections().len(), 1, "this Mac's are apart");

        assert_eq!(store.connection(2), None, "a folder not added isn't looked in");
        let mut settings = store.settings();
        settings.connection_folders = vec![team.path().to_string_lossy().into()];
        store.save_settings(&settings).unwrap();
        assert_eq!(store.connection(2), Some(shared.clone()), "found with its password");
        assert_eq!(store.connection_list().len(), 2, "agents see both");

        // A copy of it in this Mac's list keeps the password when the
        // folder's goes.
        store.save_connections(&[shared.clone()]).unwrap();
        store.save_connections_in(Some(team.path()), &[]).unwrap();
        assert_eq!(store.connection(2).unwrap().password, "s3cret");
    }

    #[test]
    fn one_connection_is_added_or_removed_alone() {
        let (_dir, store) = store();
        let kept = ConnectionConfig { id: 1, name: "kept".into(), password: "pw1".into(), ..Default::default() };
        store.save_connections(&[kept.clone()]).unwrap();
        let mut made = ConnectionConfig { id: 2, name: "made".into(), password: "pw2".into(), ..Default::default() };
        store.put_connection(&made).unwrap();
        assert_eq!(store.connections(), vec![kept.clone(), made.clone()]);
        made.name = "renamed".into();
        store.put_connection(&made).unwrap();
        assert_eq!(store.connections(), vec![kept.clone(), made.clone()], "in place");
        store.remove_connections(&[2, 99]).unwrap();
        assert_eq!(store.connections(), vec![kept.clone()]);
        assert_eq!(store.secrets.get("connection-2"), None, "its password went too");
        assert_eq!(store.secrets.get("connection-1").as_deref(), Some("pw1"));
    }

    #[test]
    fn data_goes_to_the_folders_the_settings_name() {
        let (dir, store) = store();
        let elsewhere = tempfile::tempdir().unwrap();
        store.save_favorite(Favorite { id: 1, name: "one".into(), sql: "SELECT 1".into(), connection_id: None }).unwrap();
        store.save_migration("m", &serde_json::json!({ "step": 1 })).unwrap();
        // Another Mac's connections are there already.
        std::fs::write(elsewhere.path().join(CONNECTIONS), "[]").unwrap();
        store.save_connections(&[ConnectionConfig { id: 7, name: "here".into(), ..Default::default() }]).unwrap();

        let moved = store.copy_data(DataFolder::Data, elsewhere.path()).unwrap();
        assert_eq!(moved, Moved { copied: 1, kept: 1 }, "migrations copied, connections kept");
        let mut settings = store.settings();
        settings.data_folder = elsewhere.path().to_string_lossy().into();
        store.save_settings(&settings).unwrap();
        assert!(store.connection_list().is_empty(), "the folder's own connections");
        assert!(store.migration("m").is_some());
        assert_eq!(store.favorites(0).len(), 1, "favorites stay with the queries");

        // Opened again, the store reads where the settings say.
        let again = Store::at(dir.path(), Box::new(MemorySecrets::default()));
        assert!(again.connection_list().is_empty());
        let turn = ChatTurn { role: Role::User, text: "hi".into(), shown: None, note: None };
        store.save_chat("k", &Chat { id: 1, updated: 1, turns: vec![turn] }).unwrap();
        assert!(elsewhere.path().join(CHATS).exists());
        assert!(!dir.path().join(CHATS).exists());
    }

    #[test]
    fn keeps_migration_checkpoints() {
        let (_dir, store) = store();
        assert_eq!(store.migration("1/shop"), None);
        let checkpoint = serde_json::json!({ "structure": true });
        store.save_migration("1/shop", &checkpoint).unwrap();
        store.save_migration("1_shop", &serde_json::json!({})).unwrap();
        assert_eq!(store.migration("1/shop"), Some(checkpoint), "keys that differ keep apart");
        store.clear_migration("1/shop").unwrap();
        store.clear_migration("1/shop").unwrap();
        assert_eq!(store.migration("1/shop"), None);
        assert_eq!(migration_file("a b/é"), "migrations/a%20b%2F%C3%A9.json");
    }

    #[test]
    fn keeps_the_latest_chats() {
        let (_dir, store) = store();
        let turn = |role, text: &str| ChatTurn { role, text: text.into(), shown: None, note: None };
        let chat = |id: u64| Chat { id, updated: id, turns: vec![turn(Role::User, &format!("question {id}")), turn(Role::Assistant, "answer")] };
        for id in 1..=CHAT_LIMIT as u64 + 2 {
            store.save_chat("7", &chat(id)).unwrap();
        }
        let chats = store.chats("7");
        assert_eq!(chats.len(), CHAT_LIMIT);
        assert_eq!((chats[0].id, chats[0].title()), (CHAT_LIMIT as u64 + 2, "question 22".to_string()), "the latest first");
        assert!(store.chats("8").is_empty(), "each connection its own");
        store.save_chat("7", &Chat { id: 22, ..Chat::default() }).unwrap();
        store.delete_chat("7", 21).unwrap();
        assert_eq!(store.chats("7")[0].id, 20, "an emptied chat goes, as does a deleted one");
        let shown = Chat { turns: vec![ChatTurn { shown: Some("**Fix this query**\n\nSELECT".into()), ..turn(Role::User, "…") }], ..Chat::default() };
        assert_eq!(shown.title(), "Fix this query");
    }

    #[test]
    fn settings_round_trip_and_fill_in_defaults() {
        let (dir, store) = store();
        assert_eq!(store.settings(), Settings::default());
        let settings = Settings { page_size: 5, appearance: Appearance::Dark, ..Settings::default() };
        store.save_settings(&settings).unwrap();
        assert_eq!(store.settings().page_size, 10, "clamped");
        assert_eq!(store.settings().appearance, Appearance::Dark);
        for (rows, kept) in [(0, 0), (3, 10), (5000, 5000)] {
            store.save_settings(&Settings { query_rows: rows, ..Settings::default() }).unwrap();
            assert_eq!(store.settings().query_rows, kept, "0 is no limit");
        }
        // A file from an older version, missing fields.
        std::fs::write(dir.path().join(SETTINGS), r#"{"page_size": 50}"#).unwrap();
        assert_eq!(store.settings(), Settings { page_size: 50, ..Settings::default() });
        // Its font size stays the grid's and the editor's.
        std::fs::write(dir.path().join(SETTINGS), r#"{"font_size": 16, "theme": "Gruvbox"}"#).unwrap();
        let old = store.settings();
        assert_eq!((old.font_size, old.fonts.editor_size, old.dark_theme.as_str()), (16, 0, ""));
    }

    #[test]
    fn an_agents_token_counts_only_while_required() {
        let mut agents = AgentSettings { token: " tm_1 ".into(), ..AgentSettings::default() };
        assert_eq!(agents.required_token(), None, "kept, not asked for");
        agents.require_token = true;
        assert_eq!(agents.required_token(), Some("tm_1"));
        agents.token.clear();
        assert_eq!(agents.required_token(), None);
    }

    #[test]
    fn ai_keys_live_in_secrets_and_settings_keep_the_rest() {
        let (dir, store) = store();
        assert_eq!(store.ai_key(Provider::Anthropic), None);
        store.set_ai_key(Provider::Anthropic, " sk-ant-1 ").unwrap();
        store.set_ai_key(Provider::OpenAi, "sk-o").unwrap();
        assert_eq!(store.ai_key(Provider::Anthropic).as_deref(), Some("sk-ant-1"));
        store.set_ai_key(Provider::OpenAi, "").unwrap();
        assert_eq!(store.ai_key(Provider::OpenAi), None);

        let mut settings = Settings::default();
        settings.ai.provider = Some(Provider::Ollama);
        settings.ai.set_model(Provider::Ollama, "llama4");
        store.save_settings(&settings).unwrap();
        assert_eq!(store.settings().ai, settings.ai);
        let file = std::fs::read_to_string(dir.path().join(SETTINGS)).unwrap();
        assert!(file.contains("\"provider\": \"ollama\"") && !file.contains("sk-ant"));
    }

    #[test]
    fn ui_state_round_trips() {
        let (dir, store) = store();
        assert_eq!(store.ui_state(), UiState::default());
        let mut state = UiState::default();
        state.sidebar_folds.insert(UiState::place(7, "app"), ["schema:auth".to_string()].into());
        state.folded_groups.insert("Shop".into());
        state.diagram_positions.insert(UiState::place(7, "app"), [("public.orders".to_string(), (120, -40))].into());
        store.save_ui_state(&state).unwrap();
        assert_eq!(store.ui_state(), state);
        // Unreadable or partial files fall back to the defaults.
        std::fs::write(dir.path().join(UI), r#"{"folded_groups": ["A"]}"#).unwrap();
        assert_eq!(store.ui_state().folded_groups.len(), 1);
        std::fs::write(dir.path().join(UI), "not json").unwrap();
        assert_eq!(store.ui_state(), UiState::default());
    }

    fn connection(id: u64, password: &str) -> ConnectionConfig {
        ConnectionConfig {
            id,
            name: format!("db{id}"),
            password: password.into(),
            ..ConnectionConfig::new(Driver::Postgres)
        }
    }

    #[test]
    fn passwords_live_in_secrets_not_the_file() {
        let (_dir, store) = store();
        store
            .save_connections(&[connection(1, "hunter2"), connection(2, "")])
            .unwrap();
        let file = fs::read_to_string(store.path(CONNECTIONS)).unwrap();
        assert!(!file.contains("hunter2"));
        let loaded = store.connections();
        assert_eq!(loaded[0].password, "hunter2");
        assert_eq!(loaded[1].password, "");
    }

    #[test]
    fn removing_a_connection_forgets_its_password() {
        let (_dir, store) = store();
        store.save_connections(&[connection(1, "a"), connection(2, "b")]).unwrap();
        store.save_connections(&[connection(2, "b")]).unwrap();
        assert_eq!(store.secrets.get("connection-1"), None);
        assert_eq!(store.secrets.get("connection-2").as_deref(), Some("b"));
    }

    #[test]
    fn ssh_passwords_live_in_secrets_too() {
        let (_dir, store) = store();
        let mut c = connection(3, "db");
        c.ssh = Some(tm_core::SshConfig {
            host: "bastion".into(),
            password: "tunnelpw".into(),
            ..Default::default()
        });
        store.save_connections(&[c.clone()]).unwrap();
        let file = fs::read_to_string(store.path(CONNECTIONS)).unwrap();
        assert!(!file.contains("tunnelpw"), "{file}");
        assert_eq!(store.connections()[0].ssh.as_ref().unwrap().password, "tunnelpw");
        store.save_connections(&[]).unwrap();
        assert_eq!(store.secrets.get("connection-3-ssh"), None);
    }

    #[test]
    fn exports_connections_without_passwords() {
        let (dir, store) = store();
        let path = dir.path().join("export.json");
        store.export_connections(&[connection(1, "secret")], &path).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("secret"));
        let imported = Store::read_exported(&path).unwrap();
        assert_eq!(imported[0].name, "db1");
        assert_ne!(imported[0].id, 1);
        assert!(Store::read_exported(&dir.path().join("missing.json")).is_err());
    }

    #[test]
    fn plaintext_passwords_from_old_files_migrate() {
        let (_dir, store) = store();
        store
            .write_json(CONNECTIONS, &vec![connection(7, "old")])
            .unwrap();
        let loaded = store.connections();
        assert_eq!(loaded[0].password, "old");
        store.save_connections(&loaded).unwrap();
        let file = fs::read_to_string(store.path(CONNECTIONS)).unwrap();
        assert!(!file.contains("old\""));
        assert_eq!(store.connections()[0].password, "old");
    }

    #[test]
    fn history_is_per_connection_newest_first() {
        let (_dir, store) = store();
        store.record_history(&HistoryEntry::now(1, "SELECT 1", 3, true)).unwrap();
        store.record_history(&HistoryEntry::now(2, "SELECT 2", 3, true)).unwrap();
        store.record_history(&HistoryEntry::now(1, "SELECT 3", 3, false)).unwrap();
        let history = store.history(1, 10);
        assert_eq!(
            history.iter().map(|e| e.sql.as_str()).collect::<Vec<_>>(),
            vec!["SELECT 3", "SELECT 1"]
        );
        store.clear_history(1).unwrap();
        assert!(store.history(1, 10).is_empty());
        assert_eq!(store.history(2, 10).len(), 1);
    }

    #[test]
    fn history_says_which_database_and_reads_older_entries() {
        let (_dir, store) = store();
        store.record_history(&HistoryEntry::now(1, "SELECT 1", 3, true).in_database("shop")).unwrap();
        store.record_history(&HistoryEntry::now(1, "SELECT 2", 3, true).in_database("")).unwrap();
        // A line written before entries named their database.
        let mut file = OpenOptions::new().append(true).open(store.path(HISTORY)).unwrap();
        writeln!(file, r#"{{"connection_id":1,"sql":"SELECT 3","at":1,"elapsed_ms":2,"ok":true}}"#).unwrap();
        let history = store.history(1, 10);
        let databases: Vec<Option<&str>> = history.iter().map(|e| e.database.as_deref()).collect();
        assert_eq!(databases, vec![None, None, Some("shop")]);
    }

    #[test]
    fn favorites_global_and_per_connection() {
        let (_dir, store) = store();
        let favorite = |id, connection_id| Favorite {
            id,
            name: format!("q{id}"),
            sql: "SELECT 1".into(),
            connection_id,
        };
        store.save_favorite(favorite(1, None)).unwrap();
        store.save_favorite(favorite(2, Some(10))).unwrap();
        store.save_favorite(favorite(3, Some(11))).unwrap();
        let ids = |list: Vec<Favorite>| list.into_iter().map(|f| f.id).collect::<Vec<_>>();
        assert_eq!(ids(store.favorites(10)), vec![1, 2]);
        store.delete_favorite(1).unwrap();
        assert_eq!(ids(store.favorites(11)), vec![3]);
    }
}
