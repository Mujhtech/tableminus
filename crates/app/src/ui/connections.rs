//! The welcome screen: saved connections, grouped, and a form to add or edit
//! one. The form shows the inputs the engine needs (`Driver::fields`).

use std::{collections::BTreeMap, sync::Arc};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, FocusableExt as _, Icon, IndexPath, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        menu::{ContextMenuExt as _, PopupMenuItem},
        searchable_list::SearchableVec,
        select::{Select, SelectEvent, SelectItem, SelectState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{ConnectionConfig, Database, Driver, Entry, Field, FieldSpec, SshConfig, Tag};

use super::workspace::tag_color;
use crate::state::AppState;

pub enum ConnectionsEvent {
    Connected(ConnectionConfig, Arc<dyn Database>),
    /// Back to the connection open before this screen showed.
    Back,
}

impl EventEmitter<ConnectionsEvent> for ConnectionsView {}

/// FNV-1a of the path: the same file gets the same history every time.
fn path_id(path: &str) -> u64 {
    path.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ byte as u64).wrapping_mul(0x100000001b3)
    })
}

/// A connection's tag as a small tinted chip, the same in the list and in
/// the title bar's address.
pub fn tag_chip(label: &str, color: Hsla) -> Div {
    div()
        .flex_shrink_0()
        .px_1p5()
        .rounded(px(4.))
        .bg(color.opacity(0.18))
        .text_color(color)
        .text_size(px(10.5))
        .font_semibold()
        .child(label.to_uppercase())
}

fn driver_mark(driver: Driver) -> (&'static str, u32, u32) {
    match driver {
        Driver::Sqlite => ("icons/engines/sqlite.svg", 0x146190, 0x85caff),
        Driver::Postgres => ("icons/engines/postgres.svg", 0x345d84, 0x9bc8f3),
        Driver::Mysql => ("icons/engines/mysql.svg", 0x086477, 0x76d2e3),
        Driver::Cockroach => ("icons/engines/cockroach.svg", 0x6041a3, 0xbba1ff),
        Driver::DuckDb => ("icons/engines/duckdb.svg", 0x735600, 0xf4d64d),
        Driver::ClickHouse => ("icons/engines/clickhouse.svg", 0x7e5100, 0xffc952),
        Driver::Cassandra => ("icons/engines/cassandra.svg", 0x276075, 0x8fd2e5),
        Driver::Redis => ("icons/engines/redis.svg", 0xa52e26, 0xff9990),
        Driver::Valkey => ("icons/engines/valkey.svg", 0x364e9c, 0xa1b3ff),
        Driver::Mongo => ("icons/engines/mongo.svg", 0x19653c, 0x77d79a),
        Driver::BigQuery => ("icons/engines/bigquery.svg", 0x3056a8, 0x9cbfff),
        Driver::Snowflake => ("icons/engines/snowflake.svg", 0x11617c, 0x82d7f4),
        Driver::D1 => ("icons/engines/d1.svg", 0x914511, 0xffb473),
        Driver::SqlServer => ("icons/engines/sqlserver.svg", 0x95364a, 0xf49aaa),
        Driver::Oracle => ("icons/engines/oracle.svg", 0x9c3730, 0xffa393),
        Driver::Redshift => ("icons/engines/redshift.svg", 0x5b3fb8, 0xbaa7ff),
        Driver::Greenplum => ("icons/engines/greenplum.svg", 0x2c6e3a, 0x8fdc9e),
        Driver::SingleStore => ("icons/engines/singlestore.svg", 0x7b2aa8, 0xdca3ff),
        Driver::Libsql => ("icons/engines/libsql.svg", 0x17786c, 0x7fe3d4),
        Driver::Elasticsearch => ("icons/engines/elasticsearch.svg", 0x0b6e8a, 0x7fd6ef),
        Driver::InfluxDb => ("icons/engines/influxdb.svg", 0x4b3fb0, 0xb0a8ff),
        Driver::DynamoDb => ("icons/engines/dynamodb.svg", 0x3b48cc, 0x9aa5ff),
        Driver::Athena => ("icons/engines/athena.svg", 0x7b3fe4, 0xc4a6ff),
        Driver::Vertica => ("icons/engines/vertica.svg", 0x1f5fa8, 0x8fc0ff),
    }
}

fn driver_symbol(driver: Driver, cx: &App) -> (Icon, Hsla) {
    let (mark, light_ink, dark_ink) = driver_mark(driver);
    let ink: Hsla = rgb(if cx.theme().is_dark() { dark_ink } else { light_ink }).into();
    (Icon::empty().path(mark).text_color(ink), ink)
}

pub(super) fn driver_icon(driver: Driver, cx: &App) -> Icon {
    driver_symbol(driver, cx).0
}

/// The same engine mark appears in the picker, saved connections and compact session tabs.
pub fn driver_badge(driver: Driver, size: f32, cx: &App) -> Div {
    let (icon, ink) = driver_symbol(driver, cx);
    div()
        .size(px(size))
        .flex_shrink_0()
        .rounded(px((size * 0.24).round()))
        .bg(cx.theme().background.blend(ink.opacity(0.10)))
        .border_1()
        .border_color(ink.opacity(0.18))
        .flex()
        .items_center()
        .justify_center()
        .child(icon.size(px((size * 0.82).round())))
}

/// The default macOS appearance exported from the Icon Composer document.
pub(super) fn app_icon() -> Arc<Image> {
    static ICON: std::sync::OnceLock<Arc<Image>> = std::sync::OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../../../assets/icon-1024.png").to_vec(),
        ))
    })
    .clone()
}

/// Files the form opens with a file picker, by engine.
fn file_driver(path: &str) -> Driver {
    let lower = path.to_lowercase();
    if lower.ends_with(".duckdb") || lower.ends_with(".ddb") {
        Driver::DuckDb
    } else {
        Driver::Sqlite
    }
}

#[derive(Clone)]
struct EngineItem(Driver);

impl SelectItem for EngineItem {
    type Value = Driver;

    fn title(&self) -> SharedString {
        self.0.label().into()
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        h_flex().gap_2().child(driver_badge(self.0, 18., cx)).child(self.title())
    }

    fn value(&self) -> &Driver {
        &self.0
    }
}

/// A tag in the form's menu, beside the dot of its colour.
#[derive(Clone)]
struct TagItem {
    tag: Tag,
    color: Option<Hsla>,
}

impl TagItem {
    fn row(&self) -> Div {
        h_flex()
            .gap_2()
            .child(div().size(px(8.)).flex_shrink_0().rounded_full().when_some(self.color, |d, color| d.bg(color)))
            .child(self.tag.label())
    }
}

impl SelectItem for TagItem {
    type Value = Tag;

    fn title(&self) -> SharedString {
        self.tag.label().into()
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(self.row().into_any_element())
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.row()
    }

    fn value(&self) -> &Tag {
        &self.tag
    }
}

/// How the form takes one of the engine's settings.
enum Control {
    Text(Entity<InputState>),
    /// A menu of the spec's choices. `values` are theirs in its order, and
    /// last the value the form opened with when it is none of them.
    Choice(Entity<SelectState<Vec<SharedString>>>, Vec<String>),
}

struct Form {
    /// The saved connection being edited, or `None` for a new one.
    editing: Option<u64>,
    /// What the form was opened with; fields this engine doesn't show keep
    /// their values from here.
    base: ConnectionConfig,
    driver: Driver,
    engine: Entity<SelectState<SearchableVec<EngineItem>>>,
    tag: Entity<SelectState<Vec<TagItem>>>,
    use_ssh: bool,
    name: Entity<InputState>,
    group: Entity<InputState>,
    /// The engine's own inputs, in `Driver::fields` order.
    inputs: Vec<(FieldSpec, Control)>,
    /// Checkboxes (`Field::Flag`).
    flags: BTreeMap<&'static str, bool>,
    /// The Advanced settings show.
    advanced: bool,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_key: Entity<InputState>,
    ssh_password: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// The id of the connection a form edits (or will create).
fn config_id_of(form: &Option<Form>) -> u64 {
    form.as_ref().map(|f| f.editing.unwrap_or(f.base.id)).unwrap_or_default()
}

impl Form {
    fn input(&self, field: Field) -> Option<&Entity<InputState>> {
        self.inputs.iter().find_map(|(spec, control)| match control {
            Control::Text(input) if spec.field == field => Some(input),
            _ => None,
        })
    }

    fn text_inputs(&self) -> impl Iterator<Item = &Entity<InputState>> {
        self.inputs.iter().filter_map(|(_, control)| match control {
            Control::Text(input) => Some(input),
            Control::Choice(..) => None,
        })
    }
}

/// A new connection with the safe mode Preferences give new ones, unless
/// its URL named one.
fn with_default_safe_mode(mut config: ConnectionConfig, cx: &App) -> ConnectionConfig {
    let mode = AppState::settings(cx).default_safe_mode;
    if !mode.is_empty() && config.option("safe_mode").is_empty() {
        config.options.insert("safe_mode".into(), mode);
    }
    config
}

/// Engines per row in the "Select a connection type" grid.
const PICKER_COLUMNS: usize = 5;
/// A tile of that grid: width and height.
const PICKER_TILE: (f32, f32) = (108., 84.);

/// Other names the picker finds an engine by: services that speak its
/// protocol, and its usual short names.
fn engine_aliases(driver: Driver) -> &'static str {
    match driver {
        Driver::Postgres => "pg supabase neon timescale",
        Driver::Mysql => "mariadb planetscale",
        Driver::Cockroach => "crdb",
        Driver::Redshift => "aws amazon",
        Driver::Greenplum => "gp cloudberry",
        Driver::SingleStore => "memsql",
        Driver::Libsql => "turso sqld",
        Driver::Elasticsearch => "opensearch elastic kibana search",
        Driver::InfluxDb => "influx time series metrics",
        Driver::DynamoDb => "aws amazon dynamo partiql nosql",
        Driver::Athena => "aws amazon presto trino glue s3 lake",
        Driver::Vertica => "opentext microfocus columnar analytics",
        Driver::SqlServer => "mssql azure",
        Driver::Mongo => "atlas",
        Driver::BigQuery => "google gcp",
        Driver::Redis => "upstash",
        _ => "",
    }
}

pub struct ConnectionsView {
    connections: Vec<ConnectionConfig>,
    /// The folder they were read from (Preferences → Connections), to read
    /// them again from another.
    data_folder: String,
    /// The folder of connections the list shows (see `render_sources`);
    /// None: this Mac's.
    source: Option<std::path::PathBuf>,
    search: Entity<InputState>,
    url: Entity<InputState>,
    form: Option<Form>,
    /// The "Select a connection type" sheet, with the engine picked in it.
    picker: Option<Driver>,
    /// The picker's search, which also takes its arrow keys and Enter.
    picker_search: Entity<InputState>,
    picker_scroll: ScrollHandle,
    /// The highlighted connection in the list.
    selected: Option<u64>,
    status: Option<(bool, SharedString)>,
    connecting: Option<u64>,
    /// The connection under way only tests the form's settings.
    testing: bool,
    /// Groups the user folded.
    folded: std::collections::HashSet<String>,
    /// The window has no title bar of its own: bare areas move it.
    drag: super::chrome::WindowDrag,
    /// The connection to go back to, when this screen opens another.
    back: Option<SharedString>,
    /// The changes made away from the list when it was read
    /// ([`AppState::connections`]).
    revision: u64,
    _subscriptions: Vec<Subscription>,
}

impl ConnectionsView {
    /// Offer a way back to `name`, an open connection, while another is
    /// chosen.
    pub fn with_back(mut self, name: Option<SharedString>) -> Self {
        self.back = name;
        self
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search for connection…"));
        let url = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Paste a URL: postgres://, mongodb+srv://, redis://…")
        });
        let picker_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let subscriptions = vec![
            cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify()),
            // The pick stays among the engines the search leaves.
            cx.subscribe(&picker_search, |this, _, event: &InputEvent, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                let engines = this.picker_engines(cx);
                if let Some(picked) = this.picker.filter(|picked| !engines.contains(picked)) {
                    this.picker = Some(engines.first().copied().unwrap_or(picked));
                }
                if let Some(index) = engines.iter().position(|driver| Some(*driver) == this.picker) {
                    this.picker_scroll.scroll_to_item(index / PICKER_COLUMNS);
                }
                cx.notify();
            }),
            cx.subscribe_in(&url, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.open_url(window, cx);
                }
            }),
            cx.observe_global::<AppState>(|this, cx| {
                let revision = cx.global::<AppState>().connections;
                if revision != this.revision {
                    this.revision = revision;
                    this.refresh(cx);
                }
                let settings = AppState::settings(cx);
                // A folder no longer listed: back to this Mac's.
                let gone = this.source.as_ref().is_some_and(|source| {
                    !settings.connection_folders.iter().any(|folder| std::path::Path::new(folder) == source)
                });
                if settings.data_folder != this.data_folder || gone {
                    this.data_folder = settings.data_folder;
                    if gone {
                        this.source = None;
                    }
                    this.reload(cx);
                }
                // The sources the sidebar lists.
                cx.notify();
            }),
        ];
        Self {
            back: None,
            connections: AppState::store(cx).connections(),
            data_folder: AppState::settings(cx).data_folder,
            source: None,
            search,
            url,
            form: None,
            picker: None,
            picker_search,
            picker_scroll: ScrollHandle::new(),
            selected: None,
            status: None,
            connecting: None,
            testing: false,
            folded: AppState::store(cx).ui_state().folded_groups.into_iter().collect(),
            drag: Default::default(),
            revision: cx.global::<AppState>().connections,
            _subscriptions: subscriptions,
        }
    }

    /// A debug `TM_DEV` step (see [`super::dev`]): `picker` opens the engine
    /// picker, `form` the first connection's form.
    /// Fold or unfold a group, and remember it.
    fn toggle_group(&mut self, group: &str, cx: &mut Context<Self>) {
        if !self.folded.remove(group) {
            self.folded.insert(group.to_string());
        }
        let store = AppState::store(cx);
        let mut state = store.ui_state();
        state.folded_groups = self.folded.iter().cloned().collect();
        if let Err(err) = store.save_ui_state(&state) {
            eprintln!("saving folds: {err:#}");
        }
        cx.notify();
    }

    pub(super) fn run_dev_step(&mut self, step: &str, window: &mut Window, cx: &mut Context<Self>) {
        match step {
            "picker" => self.open_picker(window, cx),
            "disposable" => self.new_disposable(window, cx),
            // `source:NAME`: the folder of connections named NAME, or
            // this Mac's for any other.
            _ if step.starts_with("source:") => {
                let name = &step["source:".len()..];
                let folders = AppState::settings(cx).connection_folders;
                let folder = folders.iter().map(std::path::PathBuf::from).find(|f| f.ends_with(name));
                self.show_source(folder, cx);
            }
            // `file:PATH`: open a database file, as from the command line.
            _ if step.starts_with("file:") => self.open_file(step["file:".len()..].to_string(), cx),
            _ if step.starts_with("fold:") => self.toggle_group(&step["fold:".len()..], cx),
            // `connect:NAME`: a saved connection, as a double-click.
            _ if step.starts_with("connect:") => {
                let name = &step["connect:".len()..];
                if let Some(config) = self.connections.iter().find(|c| c.name == name).cloned() {
                    self.selected = Some(config.id);
                    self.connect(config, false, cx);
                }
            }
            // Without the file prompts: `export-connections:PATH` writes every
            // connection, `import-connections:PATH` adds a file's.
            _ if step.starts_with("export-connections:") => {
                let connections = self.connections.clone();
                self.export_to(&connections, std::path::Path::new(&step["export-connections:".len()..]), cx);
            }
            _ if step.starts_with("import-connections:") => {
                self.import_from(std::path::Path::new(&step["import-connections:".len()..]), cx)
            }
            "form" => {
                if let Some(config) = self.connections.first().cloned() {
                    self.open_form(config, true, window, cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn open_form(
        &mut self,
        config: ConnectionConfig,
        existing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let field = |value: String, placeholder: &str, masked: bool, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
                    .default_value(value)
            })
        };
        let driver = config.driver;
        let mut inputs = Vec::new();
        let mut flags = BTreeMap::new();
        for spec in driver.fields() {
            if let (Entry::Choice(choices), Field::Option(key)) = (spec.entry, spec.field) {
                let value = config.option(key);
                let mut values: Vec<String> = choices.iter().map(|(value, _)| value.to_string()).collect();
                let mut names: Vec<SharedString> = choices.iter().map(|(_, name)| SharedString::from(*name)).collect();
                // A value the menu doesn't name stays as it is, at its end.
                let ix = spec.choice_of(value).unwrap_or_else(|| {
                    values.push(value.to_string());
                    names.push(value.to_string().into());
                    values.len() - 1
                });
                let menu = cx.new(|cx| SelectState::new(names, Some(IndexPath::default().row(ix)), window, cx));
                inputs.push((spec, Control::Choice(menu, values)));
                continue;
            }
            let (value, placeholder, masked) = match spec.field {
                Field::File => (config.path.clone(), spec.placeholder.to_string(), false),
                Field::Host => (config.host.clone(), spec.placeholder.to_string(), false),
                Field::Port => (
                    if config.port == 0 { String::new() } else { config.port.to_string() },
                    driver.default_port().to_string(),
                    false,
                ),
                Field::User => (
                    config.user.clone(),
                    match spec.placeholder {
                        "" => driver.default_user().to_string(),
                        p => p.to_string(),
                    },
                    false,
                ),
                Field::Password => (config.password.clone(), spec.placeholder.to_string(), true),
                Field::Database => (config.database.clone(), spec.placeholder.to_string(), false),
                Field::Option(key) => (config.option(key).to_string(), spec.placeholder.to_string(), false),
                Field::Flag(key) => {
                    flags.insert(key, config.flag(key));
                    continue;
                }
            };
            inputs.push((spec, Control::Text(field(value, &placeholder, masked, window, cx))));
        }
        let ssh = config.ssh.clone().unwrap_or_default();
        let selected = Driver::ALL.iter().position(|d| *d == driver).unwrap_or(0);
        let engine = cx.new(|cx| {
            let engines = SearchableVec::new(Driver::ALL.map(EngineItem).to_vec());
            SelectState::new(engines, Some(IndexPath::default().row(selected)), window, cx)
                .searchable(true)
        });
        let subscription = cx.subscribe_in(
            &engine,
            window,
            |this, _, event: &SelectEvent<SearchableVec<EngineItem>>, window, cx| {
                if let SelectEvent::Confirm(Some(driver)) = event {
                    this.set_driver(*driver, window, cx);
                }
            },
        );
        let tags: Vec<TagItem> = Tag::ALL.map(|tag| TagItem { tag, color: tag_color(tag, cx) }).into();
        let tag_ix = Tag::ALL.iter().position(|t| *t == config.tag).unwrap_or(0);
        let tag = cx.new(|cx| SelectState::new(tags, Some(IndexPath::default().row(tag_ix)), window, cx));
        let mut field = |value: String, placeholder: &str| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
        };
        self.form = Some(Form {
            editing: existing.then_some(config.id),
            driver,
            engine,
            tag,
            use_ssh: config.ssh.is_some(),
            // Open when one of them is set.
            advanced: driver.fields().iter().any(|spec| {
                spec.advanced && matches!(spec.field, Field::Option(key) if !config.option(key).is_empty())
            }),
            name: field(config.name.clone(), "My database"),
            group: field(config.group.clone(), "None"),
            inputs,
            flags,
            ssh_host: field(ssh.host, "bastion.example.com"),
            ssh_port: field(if ssh.port == 0 { String::new() } else { ssh.port.to_string() }, "22"),
            ssh_user: field(ssh.user, "ubuntu"),
            ssh_key: field(ssh.key_path, "~/.ssh/id_ed25519 (empty: agent)"),
            ssh_password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Only if the server asks for one")
                    .masked(true)
                    .default_value(ssh.password)
            }),
            base: config,
            _subscriptions: vec![subscription],
        });
        // Enter in any field connects, as the default button would; the
        // name is ready to type in.
        if let Some(form) = self.form.as_ref() {
            let fields: Vec<Entity<InputState>> = [&form.name, &form.group]
                .into_iter()
                .chain(form.text_inputs())
                .chain([&form.ssh_host, &form.ssh_port, &form.ssh_user, &form.ssh_key, &form.ssh_password])
                .cloned()
                .collect();
            let name = form.name.clone();
            let enter: Vec<Subscription> = fields
                .iter()
                .map(|field| {
                    cx.subscribe_in(field, window, |this, _, event: &InputEvent, _, cx| {
                        if let InputEvent::PressEnter { .. } = event {
                            this.connect_form(cx);
                        }
                    })
                })
                .collect();
            name.update(cx, |input, cx| input.focus(window, cx));
            if let Some(form) = self.form.as_mut() {
                form._subscriptions.extend(enter);
            }
        }
        self.status = None;
        self.picker = None;
        if existing {
            self.selected = Some(config_id_of(&self.form));
        }
        cx.notify();
    }

    /// The form's Connect: save it, then connect.
    fn connect_form(&mut self, cx: &mut Context<Self>) {
        if self.connecting.is_some() {
            return;
        }
        if let Some(config) = self.save_form(cx) {
            self.connect(config, false, cx);
        }
    }

    fn new_connection(&mut self, driver: Driver, window: &mut Window, cx: &mut Context<Self>) {
        self.open_form(with_default_safe_mode(ConnectionConfig::new(driver), cx), false, window, cx);
    }

    /// Switch the form's engine, keeping what was typed and moving default
    /// ports and users along.
    fn set_driver(&mut self, driver: Driver, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut config) = self.form_config(cx) else {
            return;
        };
        let previous = config.driver;
        if previous == driver {
            return;
        }
        config.driver = driver;
        if config.port == previous.default_port() {
            config.port = driver.default_port();
        }
        if config.user.is_empty() || config.user == previous.default_user() {
            config.user = driver.default_user().to_string();
        }
        let existing = self.form.as_ref().is_some_and(|f| f.editing.is_some());
        let name_typed = self
            .form
            .as_ref()
            .is_some_and(|f| !f.name.read(cx).value().trim().is_empty());
        if !name_typed {
            config.name.clear();
        }
        let advanced = self.form.as_ref().is_some_and(|f| f.advanced);
        self.open_form(config, existing, window, cx);
        if let Some(form) = &mut self.form {
            form.advanced |= advanced;
        }
    }

    fn form_config(&self, cx: &App) -> Option<ConnectionConfig> {
        let form = self.form.as_ref()?;
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let mut config = ConnectionConfig {
            id: form.editing.unwrap_or(form.base.id),
            driver: form.driver,
            tag: form.tag.read(cx).selected_value().copied().unwrap_or_default(),
            group: text(&form.group),
            // Options belong to an engine; keep only this one's.
            options: BTreeMap::new(),
            ..form.base.clone()
        };
        for (spec, control) in &form.inputs {
            let input = match control {
                Control::Text(input) => input,
                Control::Choice(menu, values) => {
                    // The first is the engine's default: kept as no value.
                    let row = menu.read(cx).selected_index(cx).map_or(0, |ix| ix.row);
                    if let (Field::Option(key), Some(value)) = (spec.field, values.get(row).filter(|_| row > 0)) {
                        config.options.insert(key.to_string(), value.clone());
                    }
                    continue;
                }
            };
            let value = text(input);
            match spec.field {
                Field::File => config.path = value,
                Field::Host => config.host = value,
                Field::Port => config.port = value.parse().unwrap_or(form.driver.default_port()),
                Field::User => config.user = value,
                // Spaces can belong to a password.
                Field::Password => config.password = input.read(cx).value().to_string(),
                Field::Database => config.database = value,
                Field::Option(key) => {
                    if !value.is_empty() {
                        config.options.insert(key.to_string(), value);
                    }
                }
                Field::Flag(_) => {}
            }
        }
        for (key, on) in &form.flags {
            if *on {
                config.options.insert(key.to_string(), "true".into());
            }
        }
        // A disposable database's container and expiry outlast any edit.
        for key in tm_disposable::OPTIONS {
            if let Some(value) = form.base.options.get(key).filter(|_| form.driver == form.base.driver) {
                config.options.insert(key.to_string(), value.clone());
            }
        }
        // A password inside a URI goes to the keychain like any other.
        config.secure_uri();
        let tunnels = !form.driver.is_file_based() && !form.driver.is_cloud_api();
        config.ssh = (form.use_ssh && tunnels).then(|| SshConfig {
            host: text(&form.ssh_host),
            port: text(&form.ssh_port).parse().unwrap_or(0),
            user: text(&form.ssh_user),
            key_path: text(&form.ssh_key),
            password: form.ssh_password.read(cx).value().to_string(),
        });
        config.name = match text(&form.name) {
            name if !name.is_empty() => name,
            _ if form.driver.is_file_based() => std::path::Path::new(&config.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| form.driver.label().to_string()),
            _ => {
                let place = match form.driver {
                    Driver::BigQuery => config.option("project").to_string(),
                    Driver::D1 => "D1".to_string(),
                    _ if !config.option("uri").is_empty() => config.subtitle(),
                    _ => config.host.clone(),
                };
                match (config.database.is_empty(), place.is_empty()) {
                    (_, true) if config.database.is_empty() => form.driver.label().to_string(),
                    (true, _) => place,
                    (false, true) => config.database.clone(),
                    (false, false) => format!("{}@{place}", config.database),
                }
            }
        };
        Some(config)
    }

    fn persist(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = AppState::store(cx).save_connections_in(self.source.as_deref(), &self.connections) {
            self.status = Some((false, format!("Could not save: {}", super::error_text(&err)).into()));
        }
    }

    fn save_form(&mut self, cx: &mut Context<Self>) -> Option<ConnectionConfig> {
        let mut config = self.form_config(cx)?;
        // A new connection: an id of its own, or it takes the place of the
        // last one saved without.
        if config.id == 0 {
            config.id = tm_store::new_id();
            while self.connections.iter().any(|c| c.id == config.id) {
                config.id += 1;
            }
        }
        match self.connections.iter_mut().find(|c| c.id == config.id) {
            Some(existing) => *existing = config.clone(),
            None => self.connections.push(config.clone()),
        }
        self.persist(cx);
        if let Some(form) = &mut self.form {
            form.editing = Some(config.id);
            form.base = config.clone();
        }
        cx.notify();
        Some(config)
    }

    /// Save every connection (or the filtered ones) to a JSON file, without
    /// passwords.
    fn export_connections(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().to_lowercase();
        let connections: Vec<ConnectionConfig> = self
            .connections
            .iter()
            .filter(|c| query.is_empty() || c.name.to_lowercase().contains(&query) || c.group.to_lowercase().contains(&query))
            .cloned()
            .collect();
        let home = std::env::home_dir().unwrap_or_default();
        let path = cx.prompt_for_new_path(&home.join("Downloads"), Some("tableminus-connections.json"));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = path.await else {
                return;
            };
            this.update(cx, |this, cx| this.export_to(&connections, &path, cx)).ok();
        })
        .detach();
    }

    fn export_to(&mut self, connections: &[ConnectionConfig], path: &std::path::Path, cx: &mut Context<Self>) {
        let n = connections.len();
        self.status = Some(match AppState::store(cx).export_connections(connections, path) {
            Ok(()) => (true, format!("Exported {n} connection{} (without passwords)", if n == 1 { "" } else { "s" }).into()),
            Err(err) => (false, format!("Export failed: {}", super::error_text(&err)).into()),
        });
        cx.notify();
    }

    fn import_connections(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| this.import_from(&path, cx)).ok();
        })
        .detach();
    }

    fn import_from(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        match tm_store::Store::read_exported(path) {
            Ok(imported) => {
                // A connection already here (all but its id and password
                // alike) isn't added twice.
                let same = |a: &ConnectionConfig, b: &ConnectionConfig| {
                    ConnectionConfig { id: 0, password: String::new(), ..a.clone() }
                        == ConnectionConfig { id: 0, password: String::new(), ..b.clone() }
                };
                let total = imported.len();
                let new: Vec<ConnectionConfig> = imported
                    .into_iter()
                    .filter(|c| !self.connections.iter().any(|existing| same(existing, c)))
                    .collect();
                let n = new.len();
                self.connections.extend(new);
                self.persist(cx);
                let plural = |n: usize| if n == 1 { "" } else { "s" };
                let message = match (n, total - n) {
                    (0, _) => "Every connection in the file is already here".to_string(),
                    (n, 0) => format!("Imported {n} connection{}; add their passwords", plural(n)),
                    (n, known) => format!("Imported {n} connection{}, {known} already here; add their passwords", plural(n)),
                };
                self.status = Some((true, message.into()));
            }
            Err(err) => self.status = Some((false, format!("{}", super::error_text(&err)).into())),
        }
        cx.notify();
    }

    fn delete(&mut self, id: u64, cx: &mut Context<Self>) {
        // A disposable database goes with its connection.
        if let Some(config) = self.connections.iter().find(|c| c.id == id && tm_disposable::container_of(c).is_some()) {
            let config = config.clone();
            cx.background_spawn(async move { crate::disposable::remove(&config) }).detach();
        }
        self.connections.retain(|c| c.id != id);
        if self.selected == Some(id) {
            self.selected = None;
        }
        self.persist(cx);
        if self.form.as_ref().and_then(|f| f.editing) == Some(id) {
            self.form = None;
        }
        cx.notify();
    }

    /// Keep a disposable database a day longer.
    fn keep_longer(&mut self, config: &ConnectionConfig, cx: &mut Context<Self>) {
        if let Some(saved) = self.connections.iter_mut().find(|c| c.id == config.id) {
            let day = std::time::Duration::from_secs(24 * 3600);
            tm_disposable::extend(saved, day, std::time::SystemTime::now());
            self.persist(cx);
            cx.notify();
        }
    }

    fn duplicate(&mut self, config: &ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        let mut copy = ConnectionConfig {
            id: tm_store::new_id(),
            name: format!("{} copy", config.name),
            ..config.clone()
        };
        // A disposable database's container stays the original's.
        for key in tm_disposable::OPTIONS {
            copy.options.remove(key);
        }
        self.connections.push(copy.clone());
        self.persist(cx);
        self.open_form(copy, true, window, cx);
    }

    /// Open a SQLite or DuckDB file without saving it as a connection.
    pub fn open_file(&mut self, path: String, cx: &mut Context<Self>) {
        let driver = file_driver(&path);
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        // A saved connection for this file keeps its id (and history);
        // otherwise derive a stable one from the path.
        let id = self
            .connections
            .iter()
            .find(|c| c.driver == driver && c.path == path)
            .map(|c| c.id)
            .unwrap_or_else(|| path_id(&path));
        let config = ConnectionConfig {
            id,
            name,
            path,
            ..ConnectionConfig::new(driver)
        };
        self.connect(config, false, cx);
    }

    /// Fill the form from a connection URL.
    fn open_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.url.read(cx).value().to_string();
        match ConnectionConfig::from_url(&url) {
            Some(config) => {
                self.open_form(with_default_safe_mode(config, cx), false, window, cx);
                self.url.update(cx, |i, cx| i.set_value("", window, cx));
            }
            None => {
                self.status = Some((
                    false,
                    "Not a connection URL. Try postgres://, mysql://, cockroachdb://, clickhouse://, \
                     cassandra://, redis://, valkey://, mongodb://, sqlite:// or duckdb://"
                        .into(),
                ));
                cx.notify();
            }
        }
    }

    /// Connect in the background; on success, hand the connection to the app.
    fn connect(&mut self, config: ConnectionConfig, test_only: bool, cx: &mut Context<Self>) {
        self.connecting = Some(config.id);
        self.testing = test_only;
        self.status = Some((true, format!("Connecting to {}…", config.name).into()));
        cx.notify();
        let task = cx.background_spawn({
            let config = config.clone();
            async move {
                // A disposable database's container stops when Docker does.
                crate::disposable::wake(&config)?;
                tm_connect::connect(&config).and_then(|db| db.tables().map(|_| db))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.connecting = None;
                match result {
                    Ok(db) if !test_only => {
                        this.status = None;
                        cx.emit(ConnectionsEvent::Connected(config, db));
                    }
                    Ok(_) => this.status = Some((true, "Connection is OK".into())),
                    Err(err) => this.status = Some((false, format!("{}", super::error_text(&err)).into())),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Pick a file: a database to open (`driver` None picks by extension), or
    /// the form's file field.
    fn browse_file(&mut self, driver: Option<Driver>, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let path = path.to_string_lossy().to_string();
            this.update_in(cx, |this, window, cx| {
                if this.form.is_none() {
                    let driver = driver.unwrap_or_else(|| file_driver(&path));
                    this.new_connection(driver, window, cx);
                }
                if let Some(input) = this.form.as_ref().and_then(|f| f.input(Field::File)) {
                    input.update(cx, |input, cx| input.set_value(path, window, cx));
                }
            })
            .ok();
        })
        .detach();
    }

    /// Choose a file (or a folder) for one of the form's paths.
    fn browse_into(&mut self, input: Entity<InputState>, folder: bool, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let path = path.to_string_lossy().to_string();
            this.update_in(cx, |_, window, cx| input.update(cx, |input, cx| input.set_value(path, window, cx)))
                .ok();
        })
        .detach();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let link = |id: &'static str, icon: IconName, label: SharedString, cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .w_full()
                .gap_2()
                .px_3()
                .py_1p5()
                .rounded(px(6.))
                .text_sm()
                .cursor_pointer()
                .hover(|d| d.bg(cx.theme().list_hover))
                // A link is a control: pressing it never moves the window.
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .child(Icon::new(icon).small().text_color(cx.theme().muted_foreground))
                .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(label))
        };
        let pane = v_flex()
            .id("welcome")
            .w(px(260.))
            .h_full()
            .flex_shrink_0()
            .px_4()
            // The traffic lights sit at the top of this pane.
            .pt(px(super::chrome::BAR_HEIGHT))
            .pb_6()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border);
        self.drag
            .area(pane)
            .child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(img(app_icon()).size(px(96.)).mb_2())
                    .child(div().text_xl().font_semibold().child("TableMinus"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(concat!("Version ", env!("CARGO_PKG_VERSION"))),
                    ),
            )
            .children(self.render_sources(cx))
            .child(
                v_flex()
                    .gap_0p5()
                    .when_some(self.back.clone(), |d, name| {
                        d.child(
                            link("back", IconName::ArrowLeft, format!("Back to {name}").into(), cx)
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(ConnectionsEvent::Back))),
                        )
                    })
                    .child(
                        link("create-connection", IconName::Plus, "Create a new connection…".into(), cx)
                            .on_click(cx.listener(|this, _, window, cx| this.open_picker(window, cx))),
                    )
                    .child(
                        link("create-disposable", IconName::Container, "New disposable database…".into(), cx)
                            .on_click(cx.listener(|this, _, window, cx| this.new_disposable(window, cx))),
                    )
                    .child(
                        link("open-file", IconName::FolderOpen, "Open a database file…".into(), cx)
                            .on_click(cx.listener(|this, _, window, cx| this.browse_file(None, window, cx))),
                    )
                    .child(
                        link("import-connections", IconName::Import, "Import connections…".into(), cx)
                            .on_click(cx.listener(|this, _, _, cx| this.import_connections(cx))),
                    )
                    .child(
                        link("export-connections", IconName::Upload, "Export connections…".into(), cx)
                            .on_click(cx.listener(|this, _, _, cx| this.export_connections(cx))),
                    )
                    .child(
                        link("agent-activity", IconName::Bot, "Agent Activity".into(), cx)
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(super::actions::ShowAgents), cx)),
                    ),
            )
    }

    /// The form of saved connection `id`, from whichever source keeps it.
    pub fn edit(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.connections.iter().any(|c| c.id == id) {
            let store = AppState::store(cx);
            let keeps = |folder: &std::path::PathBuf| store.connections_in(Some(folder)).iter().any(|c| c.id == id);
            if let Some(folder) = store.sources().into_iter().find(keeps) {
                self.show_source(Some(folder), cx);
            }
        }
        if let Some(config) = self.connections.iter().find(|c| c.id == id).cloned() {
            self.selected = Some(id);
            self.open_form(config, true, window, cx);
        }
    }

    /// Read the list again from where it is kept.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.connections = AppState::store(cx).connections_in(self.source.as_deref());
        self.selected = None;
        self.form = None;
        cx.notify();
    }

    /// Saved connections changed away from the list (a disposable database
    /// made or swept): read them again, keeping the form and the selection.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.connections = AppState::store(cx).connections_in(self.source.as_deref());
        if self.selected.is_some_and(|id| !self.connections.iter().any(|c| c.id == id)) {
            self.selected = None;
        }
        cx.notify();
    }

    /// The New Disposable Database dialog. The database made is listed,
    /// selected and opened.
    fn new_disposable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let created = move |config: ConnectionConfig, _: &mut Window, cx: &mut App| {
            view.update(cx, |this, cx| {
                if this.source.is_some() {
                    this.show_source(None, cx);
                } else {
                    this.refresh(cx);
                }
                this.revision = cx.global::<AppState>().connections;
                this.folded.remove(tm_disposable::GROUP);
                this.selected = Some(config.id);
                this.connect(config, false, cx);
            })
            .ok();
        };
        super::disposable::open(created, window, cx);
    }

    /// List the connections of `source` (None: this Mac's).
    fn show_source(&mut self, source: Option<std::path::PathBuf>, cx: &mut Context<Self>) {
        if self.source != source {
            self.source = source;
            self.reload(cx);
        }
    }

    /// This Mac's connections and each folder of them Preferences add, to
    /// pick which the list shows; nothing without such folders.
    fn render_sources(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let folders = AppState::settings(cx).connection_folders;
        if folders.is_empty() {
            return None;
        }
        let muted = cx.theme().muted_foreground;
        let item = |ix: usize, source: Option<std::path::PathBuf>, cx: &mut Context<Self>| {
            let label = match &source {
                Some(folder) => folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                None => super::system::this_machine_label().to_string(),
            };
            let icon = if source.is_some() { IconName::FolderSync } else { IconName::Laptop };
            h_flex()
                .id(("source", ix))
                .w_full()
                .gap_2()
                .px_3()
                .py_1()
                .rounded(px(6.))
                .text_sm()
                .cursor_pointer()
                .when(self.source == source, |d| d.bg(cx.theme().list_active))
                .hover(|d| d.bg(cx.theme().list_hover))
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .child(Icon::new(icon).small().text_color(muted))
                .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(label))
                .on_click(cx.listener(move |this, _, _, cx| this.show_source(source.clone(), cx)))
        };
        let mut list = v_flex()
            .gap_0p5()
            .pb_4()
            .child(div().px_3().pb_1().text_xs().font_semibold().text_color(muted).child("Sources"))
            .child(item(0, None, cx));
        for (ix, folder) in folders.into_iter().enumerate() {
            list = list.child(item(ix + 1, Some(folder.into()), cx));
        }
        Some(list.into_any_element())
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form = None;
        self.status = None;
        self.picker = Some(self.picker.unwrap_or(Driver::Postgres));
        self.picker_scroll.set_offset(Point::default());
        self.picker_search.update(cx, |search, cx| {
            search.set_value("", window, cx);
            search.focus(window, cx);
        });
        cx.notify();
    }

    /// The engines the picker's search finds, in the grid's order.
    fn picker_engines(&self, cx: &App) -> Vec<Driver> {
        let query = self.picker_search.read(cx).value().trim().to_lowercase();
        Driver::ALL
            .into_iter()
            .filter(|driver| {
                query.is_empty()
                    || driver.label().to_lowercase().contains(&query)
                    || engine_aliases(*driver).split(' ').any(|alias| alias.starts_with(&query))
            })
            .collect()
    }

    /// Arrow keys move through the picker's grid and Enter creates a
    /// connection of the engine picked, while typing searches; in the URL
    /// field they edit the URL.
    fn picker_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picked) = self.picker.filter(|_| !self.url.read(cx).focus_handle(cx).is_focused(window)) else {
            return;
        };
        // ⌘← and the like stay the search field's.
        if event.keystroke.modifiers.number_of_modifiers() > 0 {
            return;
        }
        let engines = self.picker_engines(cx);
        let Some(ix) = engines.iter().position(|d| *d == picked) else {
            return;
        };
        let next = match event.keystroke.key.as_str() {
            "left" => ix.checked_sub(1),
            "right" => Some(ix + 1),
            "up" => ix.checked_sub(PICKER_COLUMNS),
            "down" => Some(ix + PICKER_COLUMNS),
            "enter" => {
                cx.stop_propagation();
                self.new_connection(picked, window, cx);
                return;
            }
            _ => return,
        };
        cx.stop_propagation();
        if let Some(ix) = next.filter(|&ix| ix < engines.len()) {
            self.picker = Some(engines[ix]);
            self.picker_scroll.scroll_to_item(ix / PICKER_COLUMNS);
            cx.notify();
        }
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value().to_lowercase();
        let mut connections: Vec<ConnectionConfig> = self
            .connections
            .iter()
            .filter(|c| {
                query.is_empty()
                    || c.name.to_lowercase().contains(&query)
                    || c.group.to_lowercase().contains(&query)
                    || c.subtitle().to_lowercase().contains(&query)
            })
            .cloned()
            .collect();
        // Ungrouped first, then groups alphabetically; stable within a group.
        connections.sort_by(|a, b| {
            (!a.group.is_empty(), a.group.to_lowercase())
                .cmp(&(!b.group.is_empty(), b.group.to_lowercase()))
        });

        let mut items: Vec<AnyElement> = Vec::new();
        let mut last_group: Option<String> = None;
        let searching = !query.is_empty();
        for (ix, config) in connections.iter().cloned().enumerate() {
            let group = config.group.clone();
            // A group folds, as in the sidebar's tree; a search shows all
            // that matches.
            let open = group.is_empty() || searching || !self.folded.contains(&group);
            if !group.is_empty() && last_group.as_deref() != Some(group.as_str()) {
                let count = connections.iter().filter(|c| c.group == group).count();
                let key = group.clone();
                items.push(
                    h_flex()
                        .id(SharedString::from(format!("group-{group}")))
                        .mt_2()
                        .h(px(26.))
                        .gap_1p5()
                        .px_2()
                        .rounded(px(4.))
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().muted_foreground)
                        .cursor_pointer()
                        .hover(|d| d.bg(cx.theme().list_hover))
                        .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
                        .child(Icon::new(if open { IconName::FolderOpen } else { IconName::Folder }).small())
                        .child(div().flex_1().child(group.clone()))
                        .child(div().font_normal().child(count.to_string()))
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&key, cx)))
                        .into_any_element(),
                );
                last_group = Some(group.clone());
            }
            if open {
                items.push(self.render_item(ix, config, cx).into_any_element());
            }
        }

        let footer: SharedString = match (&self.status, &self.form, &self.picker) {
            (Some((_, message)), None, None) => super::toast::sentence(message.clone()),
            _ => "Double-click to connect, right-click for more".into(),
        };
        let footer_error = matches!(&self.status, Some((false, _))) && self.form.is_none();

        v_flex()
            .flex_1()
            .h_full()
            .overflow_hidden()
            .child(
                self.drag.area(
                    h_flex()
                        .id("list-bar")
                        .h(px(super::chrome::BAR_HEIGHT))
                        .flex_shrink_0()
                        .gap_2()
                        .px_3()
                        .border_b_1()
                        .border_color(cx.theme().border),
                )
                    .child(
                        div().flex_1().child(
                            Input::new(&self.search)
                                .small()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small().text_color(cx.theme().muted_foreground)),
                        ),
                    )
                    .child(
                        Button::new("new-connection")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("Create a new connection")
                            .on_click(cx.listener(|this, _, window, cx| this.open_picker(window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .id("connections")
                    .flex_1()
                    .px_2()
                    .py_1()
                    .overflow_y_scroll()
                    .children(items)
                    .when(self.connections.is_empty(), |d| {
                        d.child(
                            v_flex()
                                .flex_1()
                                .items_center()
                                .justify_center()
                                .gap_3()
                                .child(div().text_color(cx.theme().muted_foreground).child("No connections yet"))
                                .child(
                                    Button::new("empty-create")
                                        .small()
                                        .label("Create a new connection…")
                                        .on_click(cx.listener(|this, _, window, cx| this.open_picker(window, cx))),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_color(if footer_error { cx.theme().danger } else { cx.theme().muted_foreground })
                    .child(footer),
            )
    }

    fn render_item(&self, ix: usize, config: ConnectionConfig, cx: &mut Context<Self>) -> impl IntoElement {
        let id = config.id;
        let connecting = self.connecting == Some(id);
        let selected = self.selected == Some(id);
        let tag = tag_color(config.tag, cx);
        let weak = cx.entity().downgrade();
        let menu_config = config.clone();
        // A disposable database's time left.
        let disposable = tm_disposable::container_of(&config).is_some();
        let now = std::time::SystemTime::now();
        let left = tm_disposable::expires_of(&config).map(|at| tm_disposable::time_left(at, now));
        h_flex()
            .id(("connection", ix))
            .px_2()
            .py_1p5()
            .gap_2p5()
            .rounded(px(6.))
            .when(selected, |d| d.bg(cx.theme().list_active))
            .when(!selected, |d| d.hover(|d| d.bg(cx.theme().list_hover)))
            .child(driver_badge(config.driver, 32., cx))
            .child(
                v_flex()
                    .flex_1()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .text_sm()
                            .child(
                                div()
                                    .font_medium()
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(config.name.clone()),
                            )
                            .when_some(tag, |d, color| d.child(tag_chip(config.tag.label(), color))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .overflow_hidden()
                            .child(config.subtitle()),
                    ),
            )
            .when(connecting, |d| {
                d.child(div().text_xs().text_color(cx.theme().muted_foreground).child("Connecting…"))
            })
            .when_some(left.filter(|_| !connecting), |d, left| {
                d.child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(Icon::new(IconName::Timer).xsmall())
                        .child(left),
                )
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.selected = Some(id);
                if event.click_count() >= 2 {
                    this.connect(config.clone(), false, cx);
                }
                cx.notify();
            }))
            .context_menu(move |menu, _, _| {
                let item = |label: &'static str, action: fn(&mut Self, &ConnectionConfig, &mut Window, &mut Context<Self>)| {
                    let (weak, config) = (weak.clone(), menu_config.clone());
                    PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        weak.update(cx, |this, cx| action(this, &config, window, cx)).ok();
                    })
                };
                let menu = menu
                    .item(item("Connect", |this, config, _, cx| this.connect(config.clone(), false, cx)))
                    .item(item("Edit…", |this, config, window, cx| this.open_form(config.clone(), true, window, cx)))
                    .item(item("Duplicate", |this, config, window, cx| this.duplicate(config, window, cx)))
                    .item(item("Copy Address", |_, config, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(config.subtitle()))
                    }));
                let menu = if disposable {
                    menu.item(item("Copy URL", |_, config, _, cx| {
                        // With its password, which the list doesn't read.
                        let saved = AppState::store(cx).connection(config.id);
                        let url = tm_disposable::url(saved.as_ref().unwrap_or(config));
                        cx.write_to_clipboard(ClipboardItem::new_string(url))
                    }))
                    .item(item("Keep One More Day", |this, config, _, cx| this.keep_longer(config, cx)))
                } else {
                    menu
                };
                menu.separator().item(item("Delete", |this, config, _, cx| this.delete(config.id, cx)))
            })
    }

    /// A sheet over the window, like a macOS sheet: dimmed backdrop, card
    /// at the top centre. Escape closes it.
    fn sheet(&self, id: &'static str, width: f32, content: impl IntoElement, cx: &mut Context<Self>) -> AnyElement {
        let card = v_flex()
            .id(id)
            .w(px(width))
            .max_h(relative(0.88))
            // The content scrolls what it needs to: its buttons stay.
            .overflow_hidden()
            .rounded(px(10.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .shadow_lg()
            // Presses on the card stay on it.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.form = None;
                    this.picker = None;
                    this.status = None;
                    cx.notify();
                }
            }))
            .child(content);
        // It comes in as the app's dialogs do: fading in, the card easing
        // down a little; at once when the system asks for less motion.
        let motion = cx.theme().motion_tokens();
        let (duration, easing) = (motion.duration_normal, motion.easing_enter.clone());
        let animate = !cx.reduce_motion() && !duration.is_zero();
        let entrance = move || {
            let easing = easing.clone();
            Animation::new(duration).with_easing(move |t| easing.sample(t).clamp(0., 1.))
        };
        let card = if animate {
            card.with_animation(SharedString::from(format!("{id}-card")), entrance(), |card, t| card.mt(px(-8. * (1. - t))))
                .into_any_element()
        } else {
            card.into_any_element()
        };
        // The backdrop still moves the window, as a macOS sheet's does.
        let sheet = self
            .drag
            .area(
                div()
                    .id("sheet-backdrop")
                    .absolute()
                    .inset_0()
                    .flex()
                    .justify_center()
                    .items_start()
                    .pt(px(48.))
                    .bg(hsla(0., 0., 0., 0.4))
                    .occlude(),
            )
            .child(card);
        if animate {
            sheet.with_animation(SharedString::from(format!("{id}-in")), entrance(), |sheet, t| sheet.opacity(t)).into_any_element()
        } else {
            sheet.into_any_element()
        }
    }

    fn render_picker(&self, picked: Driver, cx: &mut Context<Self>) -> impl IntoElement {
        let tile = |driver: Driver, cx: &mut Context<Self>| {
            let on = driver == picked;
            v_flex()
                .id(SharedString::from(format!("pick-{}", driver.short())))
                .w(px(PICKER_TILE.0))
                .h(px(PICKER_TILE.1))
                .items_center()
                .justify_center()
                .gap_2()
                .rounded(px(8.))
                .border_1()
                .cursor_pointer()
                .border_color(if on { cx.theme().ring } else { transparent_black() })
                .when(on, |d| d.bg(cx.theme().list_active))
                .when(!on, |d| d.hover(|d| d.bg(cx.theme().list_hover)))
                .child(driver_badge(driver, 40., cx))
                .child(
                    div()
                        .max_w_full()
                        .px_1()
                        .text_xs()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(driver.label()),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.picker = Some(driver);
                    // The keys go on moving through the grid.
                    this.picker_search.update(cx, |search, cx| search.focus(window, cx));
                    if event.click_count() >= 2 {
                        this.new_connection(driver, window, cx);
                    }
                    cx.notify();
                }))
        };
        let engines = self.picker_engines(cx);
        let query = self.picker_search.read(cx).value().trim().to_string();
        let url_typed = !self.url.read(cx).value().trim().is_empty();
        let muted = cx.theme().muted_foreground;
        // Keep the search results on a stable grid. Short windows scroll the rows.
        let rows = Driver::ALL.len().div_ceil(PICKER_COLUMNS) as f32;
        let grid_height = rows * PICKER_TILE.1 + (rows - 1.) * 4.;
        v_flex()
            .min_h_0()
            .capture_key_down(cx.listener(Self::picker_key))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_5()
                    .pt_5()
                    .pb_4()
                    .gap_3()
                    .child(div().flex_1().text_base().font_semibold().child("Select a connection type"))
                    .child(
                        div().w(px(200.)).child(
                            Input::new(&self.picker_search)
                                .small()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small().text_color(muted)),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .id("picker-grid")
                    .px_5()
                    .h(px(grid_height))
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.picker_scroll)
                    .gap_1()
                    .when(engines.is_empty(), |d| {
                        let none = format!("No engine matches \u{201c}{query}\u{201d}");
                        d.items_center().justify_center().child(div().text_sm().text_color(muted).child(none))
                    })
                    .children(engines.chunks(PICKER_COLUMNS).map(|row| {
                        h_flex().flex_shrink_0().gap_1().children(row.iter().map(|driver| tile(*driver, cx)))
                    })),
            )
            .when_some(self.status.clone().filter(|(ok, _)| !ok), |d, (_, message)| {
                let message = super::toast::sentence(message);
                d.child(div().px_5().pt_3().text_xs().text_color(cx.theme().danger).child(message))
            })
            .child(
                h_flex()
                    .flex_shrink_0()
                    .mt_4()
                    .px_5()
                    .py_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div().flex_1().child(
                            Input::new(&self.url)
                                .small()
                                .prefix(Icon::new(IconName::Link).small().text_color(muted)),
                        ),
                    )
                    .child(Button::new("picker-cancel").ghost().label("Cancel").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.picker = None;
                            this.status = None;
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new("picker-create")
                            .primary()
                            .label("Create")
                            .disabled(engines.is_empty() && !url_typed)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.url.read(cx).value().trim().is_empty() {
                                    this.new_connection(picked, window, cx);
                                } else {
                                    this.open_url(window, cx);
                                }
                            })),
                    ),
            )
    }

    /// A path typed or chosen with Browse….
    fn path_input(
        &self,
        input: &Entity<InputState>,
        id: impl Into<ElementId>,
        folder: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target = input.clone();
        h_flex()
            .gap_2()
            .child(div().flex_1().child(Input::new(input).small()))
            .child(Button::new(id).small().label("Browse…").on_click(cx.listener(move |this, _, window, cx| {
                this.browse_into(target.clone(), folder, window, cx)
            })))
            .into_any_element()
    }

    /// The input for one of the engine's settings.
    fn control(&self, spec: &FieldSpec, control: &Control, cx: &mut Context<Self>) -> AnyElement {
        match (control, spec.entry) {
            (Control::Choice(menu, _), _) => div()
                .w(px(220.))
                .child(Select::new(menu).small().accessibility_label(spec.label))
                .into_any_element(),
            (Control::Text(input), Entry::Path { folder }) => {
                self.path_input(input, SharedString::from(format!("browse-{}", spec.label)), folder, cx)
            }
            (Control::Text(input), _) => Input::new(input).small().into_any_element(),
        }
    }

    fn render_form(&self, form: &Form, cx: &mut Context<Self>) -> impl IntoElement {
        // Wide enough for the longest label ("Instant Client", "Auth
        // database") on one line.
        const LABEL_WIDTH: f32 = 104.;
        let theme = cx.theme();
        let (muted, border, fill) = (theme.muted_foreground, theme.border, theme.foreground.opacity(0.025));
        let label = move |text: &'static str| {
            div()
                .w(px(LABEL_WIDTH))
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_right()
                .text_sm()
                .text_color(muted)
                .child(text)
        };
        let row = move |text: &'static str, control: AnyElement| {
            h_flex().gap_3().child(label(text)).child(div().flex_1().min_w_0().child(control)).into_any_element()
        };
        // Rows in a rounded group, as Preferences shows its settings.
        let group = move |rows: Vec<AnyElement>| {
            v_flex()
                .flex_shrink_0()
                .gap_2()
                .px_3()
                .py_2p5()
                .rounded(px(8.))
                .border_1()
                .border_color(border)
                .bg(fill)
                .children(rows)
        };
        let heading = move |text: &'static str| div().px_1().text_xs().font_semibold().text_color(muted).child(text);
        let caption = move |text: &'static str| div().px_1().text_xs().text_color(muted).child(text);
        let driver = form.driver;
        let tunnels = !driver.is_file_based() && !driver.is_cloud_api();

        // The engine's settings, the rarely changed ones apart. Host and
        // port share a line, as do user and password.
        let (mut main, mut advanced, mut tucked) = (Vec::new(), Vec::new(), Vec::new());
        let mut ix = 0;
        while ix < form.inputs.len() {
            let (spec, control) = &form.inputs[ix];
            let partner = form.inputs.get(ix + 1).filter(|(next, _)| {
                matches!((spec.field, next.field), (Field::Host, Field::Port) | (Field::User, Field::Password))
            });
            let element = match partner {
                Some((next, next_control)) => {
                    let width = if next.field == Field::Port { 88. } else { 170. };
                    h_flex()
                        .gap_3()
                        .child(label(spec.label))
                        .child(div().flex_1().min_w_0().child(self.control(spec, control, cx)))
                        .child(div().flex_shrink_0().text_sm().text_color(muted).child(next.label))
                        .child(div().w(px(width)).flex_shrink_0().child(self.control(next, next_control, cx)))
                        .into_any_element()
                }
                None => row(spec.label, self.control(spec, control, cx)),
            };
            if spec.advanced {
                advanced.push(element);
                tucked.push(spec.label);
            } else {
                main.push(element);
            }
            ix += if partner.is_some() { 2 } else { 1 };
        }
        for (key, on) in &form.flags {
            let key = *key;
            let text = driver
                .fields()
                .into_iter()
                .find(|s| s.field == Field::Flag(key))
                .map(|s| s.label)
                .unwrap_or(key);
            let checkbox = Checkbox::new(SharedString::from(format!("flag-{key}")))
                .label(text)
                .checked(*on)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if let Some(form) = &mut this.form {
                        form.flags.insert(key, *checked);
                    }
                    cx.notify();
                }));
            main.push(row("", checkbox.into_any_element()));
        }
        let hint = match driver {
            Driver::Redis | Driver::Valkey => {
                Some("Browse keys in the keys table; query tabs run Redis commands, one per line.")
            }
            Driver::Mongo => Some("Query tabs run shell calls such as db.users.find({ age: { $gt: 30 } })."),
            Driver::BigQuery => Some(
                "Without a key file, signs in as `gcloud auth login` did (or GOOGLE_APPLICATION_CREDENTIALS).",
            ),
            Driver::ClickHouse => Some("Connects over HTTP (port 8123, or 8443 with HTTPS)."),
            Driver::Oracle => Some(
                "Needs Oracle Instant Client (brew install instantclient-basic, or set its folder under Advanced).",
            ),
            Driver::SqlServer => Some("Azure SQL needs Encryption: Required."),
            Driver::Redshift => {
                Some("A cluster's or Serverless workgroup's endpoint, on port 5439, as a database user.")
            }
            Driver::Libsql => Some("Turso's database URL with a token, or a local `turso dev` (no token)."),
            Driver::Elasticsearch => Some(
                "Query tabs run SQL, or requests as in Dev Tools: GET /orders/_search, its JSON body below.",
            ),
            Driver::InfluxDb => Some("InfluxDB 3 Core or Enterprise, on port 8181; query tabs run SQL or InfluxQL."),
            Driver::DynamoDb => Some(
                "Query tabs run PartiQL. A SELECT whose WHERE names the partition key queries; any other scans the table.",
            ),
            Driver::Athena => Some(
                "Athena bills each query by the data it scans: a page of a table, its row count and each statement run.",
            ),
            _ => None,
        };

        let ssh = tunnels.then(|| {
            let toggle = Checkbox::new("use-ssh")
                .focus_ring(false)
                .label("Connect over SSH")
                .checked(form.use_ssh)
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    if let Some(form) = &mut this.form {
                        form.use_ssh = *checked;
                    }
                    cx.notify();
                }));
            let mut rows = Vec::new();
            if form.use_ssh {
                rows.push(
                    h_flex()
                        .gap_3()
                        .child(label("SSH host"))
                        .child(div().flex_1().min_w_0().child(Input::new(&form.ssh_host).small()))
                        .child(div().text_sm().text_color(muted).child("Port"))
                        .child(div().w(px(88.)).flex_shrink_0().child(Input::new(&form.ssh_port).small()))
                        .into_any_element(),
                );
                rows.push(row("SSH user", Input::new(&form.ssh_user).small().into_any_element()));
                rows.push(row("Key file", self.path_input(&form.ssh_key, "browse-ssh-key", false, cx)));
                rows.push(row("SSH password", Input::new(&form.ssh_password).small().into_any_element()));
            }
            v_flex().flex_shrink_0().gap_1p5().child(div().px_1().child(toggle)).when(form.use_ssh, |d| {
                d.child(group(rows)).child(caption(
                    "Uses your ssh config, agent and known hosts. Host and port above are as seen from the SSH \
                     server. The password is kept in the keychain.",
                ))
            })
        });

        let advanced = (!advanced.is_empty()).then(|| {
            let open = form.advanced;
            v_flex()
                .flex_shrink_0()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("advanced")
                                .ghost()
                                .xsmall()
                                .icon(if open { IconName::ChevronDown } else { IconName::ChevronRight })
                                .label("Advanced")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(form) = &mut this.form {
                                        form.advanced = !form.advanced;
                                    }
                                    cx.notify();
                                })),
                        )
                        // What it holds, while it is closed.
                        .when(!open, |d| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(muted)
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(tucked.join(", ")),
                            )
                        }),
                )
                .when(open, |d| d.child(group(advanced)))
        });

        let header = h_flex()
            .flex_shrink_0()
            .gap_2p5()
            .px_5()
            .pt_5()
            .pb_3()
            .child(driver_badge(driver, 28., cx))
            .child(
                div()
                    .flex_1()
                    .text_base()
                    .font_semibold()
                    .child(if form.editing.is_some() { "Edit connection" } else { "New connection" }),
            )
            .child(
                div()
                    .w(px(180.))
                    .child(Select::new(&form.engine).small().menu_max_h(px(380.)).accessibility_label("Engine")),
            );

        let body = v_flex()
            .id("form-body")
            .flex_shrink_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .px_5()
            .pb_4()
            .gap_4()
            .child(group(vec![
                row("Name", Input::new(&form.name).small().into_any_element()),
                // The tag in the colour the window and the list show it in.
                h_flex()
                    .gap_3()
                    .child(label("Tag"))
                    .child(
                        div()
                            .w(px(170.))
                            .flex_shrink_0()
                            .child(Select::new(&form.tag).small().accessibility_label("Tag")),
                    )
                    .child(div().flex_shrink_0().text_sm().text_color(muted).child("Group"))
                    .child(div().flex_1().min_w_0().child(Input::new(&form.group).small()))
                    .into_any_element(),
            ]))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .gap_1p5()
                    .child(heading("Connection"))
                    .child(group(main))
                    .when_some(hint, |d, hint| d.child(caption(hint))),
            )
            .children(ssh)
            .children(advanced);

        let status = self.status.clone().map(|(ok, message)| {
            let color = if ok { cx.theme().success } else { cx.theme().danger };
            div()
                .flex_shrink_0()
                .mx_5()
                .mb_3()
                .p_2()
                .rounded(px(6.))
                .text_sm()
                .bg(color.opacity(0.12))
                .text_color(color)
                .child(super::toast::sentence(message))
        });

        // Test stands apart from the buttons that finish the sheet.
        let footer = h_flex()
            .flex_shrink_0()
            .gap_2()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(border)
            .child(Button::new("test").label("Test").loading(self.connecting.is_some() && self.testing).on_click(
                cx.listener(|this, _, _, cx| {
                    if let Some(config) = this.form_config(cx) {
                        this.connect(config, true, cx);
                    }
                }),
            ))
            .child(div().flex_1())
            .child(Button::new("cancel").ghost().label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                this.form = None;
                this.status = None;
                cx.notify();
            })))
            .child(Button::new("save").label("Save").on_click(cx.listener(|this, _, _, cx| {
                this.save_form(cx);
            })))
            .child(
                Button::new("connect")
                    .primary()
                    .label("Connect")
                    .loading(self.connecting.is_some() && !self.testing)
                    .on_click(cx.listener(|this, _, _, cx| this.connect_form(cx))),
            );

        v_flex()
            .flex_shrink_1()
            .min_h(px(0.))
            .child(header)
            .child(body)
            .children(status)
            .child(footer)
    }
}

impl Render for ConnectionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sheet = if let Some(form) = self.form.as_ref() {
            let content = self.render_form(form, cx).into_any_element();
            Some(self.sheet("form-sheet", 560., content, cx).into_any_element())
        } else if let Some(picked) = self.picker {
            let content = self.render_picker(picked, cx).into_any_element();
            // Five tiles a row, and the sheet's padding.
            let width = PICKER_COLUMNS as f32 * PICKER_TILE.0 + (PICKER_COLUMNS - 1) as f32 * 4. + 40.;
            Some(self.sheet("picker-sheet", width, content, cx).into_any_element())
        } else {
            None
        };
        h_flex()
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .child(self.render_sidebar(cx))
            .child(self.render_list(cx))
            .children(sheet)
    }
}

#[cfg(test)]
mod tests {
    use super::{Driver, driver_mark};
    use crate::assets::Assets;
    use gpui_kit::AssetSource;
    use std::collections::HashSet;

    #[test]
    fn every_engine_has_a_distinct_bundled_mark() {
        let mut paths = HashSet::new();
        for driver in Driver::ALL {
            let (path, _, _) = driver_mark(driver);
            assert!(paths.insert(path), "shared engine mark {path}");
            assert!(Assets.load(path).unwrap().is_some(), "missing engine mark {path}");
        }
    }
}
