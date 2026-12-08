//! Disposable databases: a Postgres, MySQL or Redis server of its own in a
//! Docker container, to try a migration or run tests against, and removed
//! when its time is up.
//!
//! Everything goes through the `docker` command-line tool, so Docker
//! Desktop, OrbStack and Colima all do. Each container carries the
//! [`LABEL`] label, and only a container with it is ever stopped or
//! removed here: never one TableMinus didn't make.
//!
//! A server listens on 127.0.0.1 alone, on a port picked when it is made,
//! and lets anyone on this Mac in without a password (Postgres's `trust`,
//! MySQL's empty root password): nothing else reaches it, and nothing in it
//! is worth a secret. It is saved as a connection tagged Testing whose
//! options name its container ([`CONTAINER`]) and when it expires
//! ([`EXPIRES`]).

use std::{
    io::Read as _,
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::Value;
use tm_core::{ConnectionConfig, Database, Dialect, Driver, TableKind, Tag};

/// The label every disposable container carries.
pub const LABEL: &str = "dev.tableminus.disposable";
/// Labels saying when it expires (Unix seconds) and its engine.
const EXPIRES_LABEL: &str = "dev.tableminus.expires";
const ENGINE_LABEL: &str = "dev.tableminus.engine";

/// The connection option naming its container.
pub const CONTAINER: &str = "disposable";
/// The connection option saying when it expires, in Unix seconds.
pub const EXPIRES: &str = "expires";
/// The connection option naming the agent that asked for it, when one did.
pub const AGENT: &str = "agent";
/// The options a disposable connection keeps however it is edited.
pub const OPTIONS: [&str; 3] = [CONTAINER, EXPIRES, AGENT];
/// The group disposable connections are listed in.
pub const GROUP: &str = "Disposable";

/// How long `docker` may take to answer a question.
const SHORT: Duration = Duration::from_secs(30);
/// …to download an image.
const PULL: Duration = Duration::from_secs(15 * 60);
/// …to create and start a container, or remove one and its data.
const LONG: Duration = Duration::from_secs(120);
/// How long a server may take to take connections: MySQL sets up its data
/// folder first.
const READY: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Postgres,
    Mysql,
    Redis,
}

impl Engine {
    pub const ALL: [Engine; 3] = [Engine::Postgres, Engine::Mysql, Engine::Redis];

    /// The engine a disposable database of `driver`'s would run.
    pub fn of(driver: Driver) -> Option<Engine> {
        match driver {
            Driver::Postgres => Some(Engine::Postgres),
            Driver::Mysql => Some(Engine::Mysql),
            Driver::Redis => Some(Engine::Redis),
            _ => None,
        }
    }

    /// By name, as an agent may write it: `postgres`, `PostgreSQL`, `pg`,
    /// `mysql`, `redis`.
    pub fn parse(name: &str) -> Option<Engine> {
        match name.trim().to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" | "pg" => Some(Engine::Postgres),
            "mysql" => Some(Engine::Mysql),
            "redis" => Some(Engine::Redis),
            _ => None,
        }
    }

    pub fn driver(self) -> Driver {
        match self {
            Engine::Postgres => Driver::Postgres,
            Engine::Mysql => Driver::Mysql,
            Engine::Redis => Driver::Redis,
        }
    }

    /// Its name in labels and URLs.
    pub fn name(self) -> &'static str {
        match self {
            Engine::Postgres => "postgres",
            Engine::Mysql => "mysql",
            Engine::Redis => "redis",
        }
    }

    /// The image it runs.
    pub fn image(self) -> &'static str {
        match self {
            Engine::Postgres => "postgres:17",
            Engine::Mysql => "mysql:8.4",
            Engine::Redis => "redis:8-alpine",
        }
    }

    /// Whether it has tables to copy, and a database to name.
    pub fn has_schema(self) -> bool {
        self != Engine::Redis
    }

    /// The port it listens on in the container.
    fn port(self) -> u16 {
        match self {
            Engine::Postgres => 5432,
            Engine::Mysql => 3306,
            Engine::Redis => 6379,
        }
    }

    fn user(self) -> &'static str {
        match self {
            Engine::Postgres => "postgres",
            Engine::Mysql => "root",
            Engine::Redis => "",
        }
    }

    /// What the image is told: no password, and the database to make.
    fn environment(self, database: &str) -> Vec<String> {
        match self {
            Engine::Postgres => vec!["POSTGRES_HOST_AUTH_METHOD=trust".into(), format!("POSTGRES_DB={database}")],
            Engine::Mysql => vec!["MYSQL_ALLOW_EMPTY_PASSWORD=yes".into(), format!("MYSQL_DATABASE={database}")],
            Engine::Redis => Vec::new(),
        }
    }

    /// The server's command, when the image's isn't right: Redis keeps
    /// nothing on disk.
    fn command(self) -> &'static [&'static str] {
        match self {
            Engine::Redis => &["redis-server", "--save", "", "--appendonly", "no"],
            _ => &[],
        }
    }

    /// A statement that answers once the server takes connections.
    fn ping(self) -> &'static str {
        match self {
            Engine::Redis => "PING",
            _ => "SELECT 1",
        }
    }
}

/// A disposable database to make.
#[derive(Clone, Debug)]
pub struct Spec {
    pub engine: Engine,
    /// The connection's name.
    pub name: String,
    /// The database to make; empty: `app`. Redis has none.
    pub database: String,
    pub lifetime: Duration,
}

/// A disposable container, running or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    /// Its name, as its connection's [`CONTAINER`] option has it.
    pub name: String,
    pub running: bool,
    /// When it expires by its label, in Unix seconds.
    pub expires: Option<u64>,
    pub engine: Option<Engine>,
}

/// What [`Docker::sweep`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// The containers removed, their time up.
    pub removed: Vec<String>,
    /// The connections whose container is gone, by id: their time was up,
    /// or the container was removed outside TableMinus.
    pub gone: Vec<u64>,
}

/// The `docker` command-line tool.
pub struct Docker {
    path: PathBuf,
}

impl Docker {
    /// The `docker` tool, wherever Docker Desktop, OrbStack or Homebrew put
    /// it (apps started from Finder don't get the shell's PATH).
    pub fn find() -> Result<Docker> {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let path = tm_dump::find_in_path("docker").or_else(|| {
            [
                home.join(".orbstack/bin/docker"),
                home.join(".docker/bin/docker"),
                PathBuf::from("/Applications/Docker.app/Contents/Resources/bin/docker"),
            ]
            .into_iter()
            .find(|path| path.is_file())
        });
        match path {
            Some(path) => Ok(Docker { path }),
            None => bail!("Docker isn't installed: disposable databases run in Docker Desktop, OrbStack or Colima"),
        }
    }

    /// Whether Docker is running: `docker info` answers.
    pub fn check(&self) -> Result<()> {
        match self.run(&["info", "--format", "{{.ServerVersion}}"], Duration::from_secs(15)) {
            Ok(_) => Ok(()),
            Err(err) => bail!("Docker isn't running ({err:#}): start Docker Desktop or OrbStack, then try again"),
        }
    }

    /// Start a server as `spec` says and wait until it takes connections.
    /// Returns its connection, not yet saved; `progress` hears each step.
    pub fn create(&self, spec: &Spec, mut progress: impl FnMut(&str)) -> Result<ConnectionConfig> {
        let engine = spec.engine;
        let image = engine.image();
        if self.run(&["image", "inspect", "--format", "{{.Id}}", image], SHORT).is_err() {
            progress(&format!("Downloading {image}…"));
            self.run(&["pull", "--quiet", image], PULL).with_context(|| format!("downloading {image}"))?;
        }
        let database = match spec.database.trim() {
            _ if !engine.has_schema() => "",
            "" => "app",
            name => name,
        };
        let expires = unix(SystemTime::now() + spec.lifetime);
        let name = container_name(&spec.name, salt());
        progress(&format!("Starting {}…", engine.driver().label()));
        let mut tries = 0;
        let port = loop {
            let port = free_port()?;
            let args = run_args(engine, &name, port, database, expires);
            match self.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), LONG) {
                Ok(_) => break port,
                Err(err) => {
                    // Created but not started: gone before trying again.
                    self.remove(&name).ok();
                    // Taken between picking it and Docker binding it.
                    let message = format!("{err:#}");
                    let taken = message.contains("already allocated") || message.contains("in use");
                    if !taken || tries == 2 {
                        return Err(err).with_context(|| format!("starting {image}"));
                    }
                    tries += 1;
                }
            }
        };
        let mut config = ConnectionConfig::new(engine.driver());
        config.id = new_id();
        config.name = spec.name.clone();
        config.tag = Tag::Testing;
        config.group = GROUP.into();
        config.host = "127.0.0.1".into();
        config.port = port;
        config.user = engine.user().into();
        config.database = database.into();
        config.options.insert(CONTAINER.into(), name.clone());
        config.options.insert(EXPIRES.into(), expires.to_string());
        progress(&format!("Waiting for {} to take connections…", engine.driver().label()));
        if let Err(err) = self.ready(&name, &config) {
            self.remove(&name).ok();
            return Err(err);
        }
        Ok(config)
    }

    /// Wait until the server in `container` answers on `config`.
    fn ready(&self, container: &str, config: &ConnectionConfig) -> Result<()> {
        let engine =
            Engine::of(config.driver).ok_or_else(|| anyhow!("{} isn't run in Docker here", config.driver.label()))?;
        let start = Instant::now();
        loop {
            let error = match tm_connect::session(config).and_then(|db| db.execute(engine.ping())) {
                Ok(_) => return Ok(()),
                Err(err) => err,
            };
            match self.find_one(container)? {
                Some(found) if found.running => {}
                Some(_) => {
                    let (_, out, err) = self.exec(&["logs", "--tail", "20", container], SHORT)?;
                    bail!("{} stopped while starting up:\n{}{}", engine.image(), out, err.trim_end());
                }
                None => bail!("its container, {container}, was removed while it started"),
            }
            if start.elapsed() > READY {
                return Err(error).context(format!("{} didn't take connections within three minutes", engine.image()));
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Start `config`'s container again, and wait for it, when it has
    /// stopped (as Docker restarting stops them). Nothing when it runs, or
    /// `config` isn't a disposable database.
    pub fn wake(&self, config: &ConnectionConfig) -> Result<()> {
        let Some(name) = container_of(config) else {
            return Ok(());
        };
        match self.find_one(name)? {
            Some(found) if found.running => Ok(()),
            Some(found) => {
                self.run(&["start", &found.id], LONG)?;
                self.ready(&found.id, config)
            }
            None => bail!("its Docker container, {name}, is gone: it was removed outside TableMinus"),
        }
    }

    /// The disposable containers, running or not.
    pub fn list(&self) -> Result<Vec<Container>> {
        let filter = format!("label={LABEL}");
        let ids = self.run(&["ps", "--all", "--quiet", "--no-trunc", "--filter", &filter], SHORT)?;
        let mut args = vec!["container", "inspect"];
        args.extend(ids.split_whitespace());
        if args.len() == 2 {
            return Ok(Vec::new());
        }
        // One removed since: what's left is still listed.
        let (_, json, _) = self.exec(&args, SHORT)?;
        Ok(containers(&serde_json::from_str(&json).context("reading docker inspect")?))
    }

    /// The disposable container by this name or id; None when there's no
    /// such container, and an error when the one there isn't TableMinus's.
    fn find_one(&self, container: &str) -> Result<Option<Container>> {
        let (ok, json, err) = self.exec(&["container", "inspect", container], SHORT)?;
        if !ok {
            if err.contains("No such container") || err.contains("No such object") {
                return Ok(None);
            }
            bail!("{}", first_line(&err, "docker container inspect failed"));
        }
        let inspected: Value = serde_json::from_str(&json).context("reading docker inspect")?;
        match containers(&inspected).into_iter().next() {
            Some(found) => Ok(Some(found)),
            None => bail!("the container {container} isn't one TableMinus made, so it is left alone"),
        }
    }

    /// Stop and remove a disposable container and its data, by name or id.
    /// One TableMinus didn't make is refused; one already gone is fine.
    pub fn remove(&self, container: &str) -> Result<()> {
        if let Some(found) = self.find_one(container)? {
            self.run(&["rm", "--force", "--volumes", &found.id], LONG)?;
        }
        Ok(())
    }

    /// Remove the containers whose time is up (by their connection's
    /// [`EXPIRES`], else their label) and say which of `connections` lost
    /// theirs. `connections` are this Mac's: another Mac's containers
    /// aren't here to find.
    pub fn sweep(&self, connections: &[ConnectionConfig], now: SystemTime) -> Result<Swept> {
        let containers = self.list()?;
        let (expired, mut gone) = plan_sweep(&containers, connections, unix(now));
        let mut removed = Vec::new();
        for name in expired {
            match self.remove(&name) {
                Ok(()) => removed.push(name),
                // Kept, with its connection, for the next sweep.
                Err(_) => {
                    let kept = |id: &u64| connections.iter().any(|c| c.id == *id && container_of(c) == Some(&name));
                    gone.retain(|id| !kept(id));
                }
            }
        }
        Ok(Swept { removed, gone })
    }

    /// Run `docker` and return what it wrote, or what went wrong.
    fn run(&self, args: &[&str], timeout: Duration) -> Result<String> {
        let (ok, out, err) = self.exec(args, timeout)?;
        if !ok {
            bail!("{}", first_line(&err, &format!("docker {} failed", args.first().unwrap_or(&""))));
        }
        Ok(out)
    }

    /// Run `docker`: whether it succeeded, and its output and errors. It is
    /// stopped after `timeout`.
    fn exec(&self, args: &[&str], timeout: Duration) -> Result<(bool, String, String)> {
        // Its credential helpers sit beside it.
        let mut dirs: Vec<PathBuf> = self.path.parent().map(PathBuf::from).into_iter().collect();
        if let Some(path) = std::env::var_os("PATH") {
            dirs.extend(std::env::split_paths(&path));
        }
        dirs.extend(["/usr/local/bin", "/opt/homebrew/bin"].map(PathBuf::from));
        let mut child = Command::new(&self.path)
            .args(args)
            .env("PATH", std::env::join_paths(dirs).unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.path.display()))?;
        let read = |mut pipe: Box<dyn std::io::Read + Send>| {
            thread::spawn(move || {
                let mut text = String::new();
                pipe.read_to_string(&mut text).ok();
                text
            })
        };
        let out = read(Box::new(child.stdout.take().expect("piped")));
        let err = read(Box::new(child.stderr.take().expect("piped")));
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if Instant::now() > deadline {
                child.kill().ok();
                child.wait().ok();
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
        match status {
            Some(status) => Ok((status.success(), out, err)),
            None => bail!("docker {} took longer than {} seconds", args.first().unwrap_or(&""), timeout.as_secs()),
        }
    }
}

/// Copy `source`'s structure without its rows into `target`, a database of
/// the same engine: tables with their keys and indexes, sequences,
/// routines, triggers and views, and on Postgres the schemas, enum types
/// and extensions they use. Returns how many tables there were.
pub fn copy_schema(source: &dyn Database, target: &dyn Database, mut progress: impl FnMut(&str)) -> Result<usize> {
    let dialect = source.dialect();
    if dialect != target.dialect() {
        bail!("the schema comes from a connection of the same engine");
    }
    let tables = source.tables()?;
    let mut sql = Vec::new();
    tm_dump::dump(
        source,
        &tables,
        tm_dump::DumpOptions { structure: true, data: false, drop_first: false },
        &mut sql,
        &mut progress,
    )?;
    let sql = String::from_utf8(sql).context("the schema isn't UTF-8")?;
    if dialect == Dialect::Postgres {
        for statement in postgres_prelude(source, &tables)? {
            target.execute(&statement).with_context(|| format!("running {statement}"))?;
        }
    }
    progress("Creating the tables…");
    // Without rows, sequences count from the start, not from where the
    // source's have got to.
    let statements: Vec<String> = tm_dump::restore_statements(&sql, dialect, false)
        .into_iter()
        .filter(|statement| !statement.trim_start().starts_with("SELECT setval("))
        .map(|statement| without_counter(&statement))
        .collect();
    for (ix, statement) in statements.iter().enumerate() {
        target.execute(statement).with_context(|| {
            let preview: String = statement.chars().take(200).collect();
            format!("statement {} of {}: {preview}", ix + 1, statements.len())
        })?;
    }
    Ok(tables.iter().filter(|t| t.kind == TableKind::Table).count())
}

/// A MySQL `CREATE TABLE` without its `AUTO_INCREMENT=` table option.
fn without_counter(statement: &str) -> String {
    const OPTION: &str = " AUTO_INCREMENT=";
    let mut out = String::with_capacity(statement.len());
    let mut rest = statement;
    while let Some(at) = rest.find(OPTION) {
        out.push_str(&rest[..at]);
        rest = rest[at + OPTION.len()..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out.push_str(rest);
    out
}

/// What a Postgres dump's tables take for granted: their schemas, the
/// extensions they use (those the image has) and enum types.
fn postgres_prelude(source: &dyn Database, tables: &[tm_core::TableInfo]) -> Result<Vec<String>> {
    let d = Dialect::Postgres;
    let mut statements = Vec::new();
    let mut schemas: Vec<&str> = tables.iter().filter_map(|t| t.schema.as_deref()).filter(|s| *s != "public").collect();
    schemas.sort();
    schemas.dedup();
    statements.extend(schemas.iter().map(|s| format!("CREATE SCHEMA IF NOT EXISTS {}", d.quote_ident(s))));
    let extensions = source.execute("SELECT extname FROM pg_extension WHERE extname <> 'plpgsql' ORDER BY extname")?;
    for row in &extensions.rows {
        statements.push(format!("CREATE EXTENSION IF NOT EXISTS {}", d.quote_ident(&row[0].to_string())));
    }
    let enums = source.execute(
        "SELECT n.nspname, t.typname, string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) \
         FROM pg_type t JOIN pg_enum e ON e.enumtypid = t.oid JOIN pg_namespace n ON n.oid = t.typnamespace \
         GROUP BY n.nspname, t.typname ORDER BY 1, 2",
    )?;
    for row in &enums.rows {
        let name = format!("{}.{}", d.quote_ident(&row[0].to_string()), d.quote_ident(&row[1].to_string()));
        statements.push(format!("CREATE TYPE {name} AS ENUM ({})", row[2]));
    }
    Ok(statements)
}

/// The container of a disposable connection.
pub fn container_of(config: &ConnectionConfig) -> Option<&str> {
    config.options.get(CONTAINER).map(String::as_str).filter(|name| !name.is_empty())
}

/// When a disposable connection expires.
pub fn expires_of(config: &ConnectionConfig) -> Option<SystemTime> {
    let seconds: u64 = config.option(EXPIRES).parse().ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(seconds))
}

/// Keep `config` `longer`, counted from now when its time is already up.
pub fn extend(config: &mut ConnectionConfig, longer: Duration, now: SystemTime) {
    let from = expires_of(config).filter(|at| *at > now).unwrap_or(now);
    config.options.insert(EXPIRES.into(), unix(from + longer).to_string());
}

/// The time left, to show: "40 min left", "23 h left", "3 days left",
/// "expired".
pub fn time_left(expires: SystemTime, now: SystemTime) -> String {
    let Ok(left) = expires.duration_since(now) else {
        return "expired".into();
    };
    match left.as_secs() {
        0 => "expired".into(),
        s if s < 3600 => format!("{} min left", s.div_ceil(60)),
        s if s < 48 * 3600 => format!("{} h left", s.div_ceil(3600)),
        s => format!("{} days left", s / (24 * 3600)),
    }
}

/// `base`, or `base 2`, `base 3`… whichever no saved connection is named.
pub fn unique_name(base: &str, connections: &[ConnectionConfig]) -> String {
    let taken = |name: &str| connections.iter().any(|c| c.name.eq_ignore_ascii_case(name));
    if !taken(base) {
        return base.to_string();
    }
    (2..).map(|n| format!("{base} {n}")).find(|name| !taken(name)).expect("a free name")
}

/// Where a program reaches it: `postgres://postgres@127.0.0.1:55432/app`.
pub fn url(config: &ConnectionConfig) -> String {
    let scheme = Engine::of(config.driver).map_or("", Engine::name);
    match (config.user.as_str(), config.database.as_str()) {
        ("", "") => format!("{scheme}://{}:{}", config.host, config.port),
        (user, "") => format!("{scheme}://{user}@{}:{}", config.host, config.port),
        (user, database) => format!("{scheme}://{user}@{}:{}/{database}", config.host, config.port),
    }
}

/// Which containers have expired, and which connections have lost theirs
/// or are losing them now.
fn plan_sweep(containers: &[Container], connections: &[ConnectionConfig], now: u64) -> (Vec<String>, Vec<u64>) {
    let expiry = |container: &Container| {
        let connection = connections.iter().find(|c| container_of(c) == Some(container.name.as_str()));
        connection.and_then(|c| c.option(EXPIRES).parse().ok()).or(container.expires)
    };
    let expired: Vec<String> =
        containers.iter().filter(|c| expiry(c).is_some_and(|at| at <= now)).map(|c| c.name.clone()).collect();
    let lost = |name: &str| expired.iter().any(|e| e == name) || !containers.iter().any(|c| c.name == name);
    let gone = connections.iter().filter(|c| container_of(c).is_some_and(lost)).map(|c| c.id).collect();
    (expired, gone)
}

/// Those of `docker inspect`'s containers that carry [`LABEL`].
fn containers(inspected: &Value) -> Vec<Container> {
    let list = inspected.as_array().map(Vec::as_slice).unwrap_or_default();
    list.iter()
        .filter_map(|c| {
            let labels = c.pointer("/Config/Labels")?.as_object()?;
            labels.get(LABEL)?;
            let label = |key: &str| labels.get(key).and_then(Value::as_str);
            Some(Container {
                id: c.get("Id")?.as_str()?.to_string(),
                name: c.get("Name")?.as_str()?.trim_start_matches('/').to_string(),
                running: c.pointer("/State/Running").and_then(Value::as_bool).unwrap_or(false),
                expires: label(EXPIRES_LABEL).and_then(|s| s.parse().ok()),
                engine: label(ENGINE_LABEL).and_then(Engine::parse),
            })
        })
        .collect()
}

/// `docker run` for a server on 127.0.0.1:`port`.
fn run_args(engine: Engine, name: &str, port: u16, database: &str, expires: u64) -> Vec<String> {
    let mut args: Vec<String> = ["run", "--detach", "--name", name].map(String::from).into();
    let engine_label = format!("{ENGINE_LABEL}={}", engine.name());
    let labels = [format!("{LABEL}=1"), format!("{EXPIRES_LABEL}={expires}"), engine_label];
    for label in labels {
        args.extend(["--label".into(), label]);
    }
    args.extend(["--publish".into(), format!("127.0.0.1:{port}:{}", engine.port())]);
    for variable in engine.environment(database) {
        args.extend(["--env".into(), variable]);
    }
    args.push(engine.image().into());
    args.extend(engine.command().iter().map(|arg| arg.to_string()));
    args
}

/// `tableminus-`, the name's letters and digits, and a few characters more
/// to tell two of the same name apart.
fn container_name(name: &str, salt: u32) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 20 {
            break;
        }
    }
    match slug.trim_end_matches('-') {
        "" => format!("tableminus-{:06x}", salt & 0xff_ffff),
        slug => format!("tableminus-{slug}-{:06x}", salt & 0xff_ffff),
    }
}

fn salt() -> u32 {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    nanos ^ std::process::id().rotate_left(12)
}

/// A port nothing on 127.0.0.1 listens on now.
fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("finding a free port")?;
    Ok(listener.local_addr()?.port())
}

fn first_line(text: &str, otherwise: &str) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or(otherwise);
    line.trim_start_matches("Error response from daemon: ").trim_start_matches("Error: ").to_string()
}

fn unix(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// As `tm_store::new_id` makes them.
fn new_id() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disposable(id: u64, container: &str, expires: Option<u64>) -> ConnectionConfig {
        let mut config = ConnectionConfig { id, ..ConnectionConfig::new(Driver::Postgres) };
        config.options.insert(CONTAINER.into(), container.into());
        if let Some(at) = expires {
            config.options.insert(EXPIRES.into(), at.to_string());
        }
        config
    }

    fn container(name: &str, expires: Option<u64>) -> Container {
        let engine = Some(Engine::Postgres);
        Container { id: format!("{name}-id"), name: name.into(), running: true, expires, engine }
    }

    #[test]
    fn a_server_listens_on_this_mac_alone_and_says_whose_it_is() {
        let args = run_args(Engine::Postgres, "tableminus-shop-abc123", 55432, "shop", 1_800_000_000);
        let args = args.join(" ");
        assert!(args.starts_with("run --detach --name tableminus-shop-abc123 "), "{args}");
        assert!(args.contains("--label dev.tableminus.disposable=1"));
        assert!(args.contains("--label dev.tableminus.expires=1800000000"));
        assert!(args.contains("--publish 127.0.0.1:55432:5432"));
        assert!(args.contains("--env POSTGRES_DB=shop"));
        assert!(args.ends_with(" postgres:17"));
        let redis = run_args(Engine::Redis, "r", 56379, "", 1);
        assert_eq!(&redis[redis.len() - 6..], ["redis:8-alpine", "redis-server", "--save", "", "--appendonly", "no"]);
    }

    #[test]
    fn container_names_are_docker_safe() {
        assert_eq!(container_name("Shop (copy) 2", 0xabc), "tableminus-shop-copy-2-000abc");
        assert_eq!(container_name("Ünïcode!", 0x1234567), "tableminus-n-code-234567");
        assert_eq!(container_name("—", 1), "tableminus-000001");
        assert!(container_name(&"x".repeat(100), 1).len() < 40);
    }

    #[test]
    fn only_labelled_containers_are_ours() {
        let inspected = serde_json::json!([
            {
                "Id": "aaa",
                "Name": "/tableminus-shop-1",
                "State": { "Running": true },
                "Config": { "Labels": { LABEL: "1", EXPIRES_LABEL: "1700000000", ENGINE_LABEL: "mysql" } },
            },
            {
                "Id": "bbb",
                "Name": "/sure-db-1",
                "State": { "Running": true },
                "Config": { "Labels": { "com.docker.compose.project": "sure" } },
            },
            { "Id": "ccc", "Name": "/bare", "State": { "Running": false }, "Config": { "Labels": null } },
        ]);
        let found = containers(&inspected);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0], Container {
            id: "aaa".into(),
            name: "tableminus-shop-1".into(),
            running: true,
            expires: Some(1_700_000_000),
            engine: Some(Engine::Mysql),
        });
    }

    #[test]
    fn a_sweep_goes_by_the_connection_then_the_label() {
        let now = 1000;
        let containers = [
            container("old", Some(900)),
            container("kept-longer", Some(900)),
            container("orphan-old", Some(10)),
            container("orphan-new", Some(5000)),
            container("unlabelled-time", None),
        ];
        let connections = [
            disposable(1, "old", Some(900)),
            // Extended past its label's time.
            disposable(2, "kept-longer", Some(2000)),
            // Removed outside TableMinus.
            disposable(3, "vanished", Some(5000)),
            ConnectionConfig { id: 4, ..ConnectionConfig::new(Driver::Postgres) },
        ];
        let (expired, gone) = plan_sweep(&containers, &connections, now);
        assert_eq!(expired, ["old", "orphan-old"]);
        assert_eq!(gone, [1, 3]);
    }

    #[test]
    fn time_is_extended_and_told() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut config = disposable(1, "c", Some(1_000_000 + 600));
        assert_eq!(time_left(expires_of(&config).unwrap(), now), "10 min left");
        extend(&mut config, Duration::from_secs(24 * 3600), now);
        assert_eq!(time_left(expires_of(&config).unwrap(), now), "25 h left", "an hour is counted whole");
        assert_eq!(time_left(now + Duration::from_secs(3 * 24 * 3600 + 5), now), "3 days left");
        assert_eq!(time_left(now - Duration::from_secs(1), now), "expired");
        // Expired: counted from now.
        let mut late = disposable(1, "c", Some(10));
        extend(&mut late, Duration::from_secs(3600), now);
        assert_eq!(time_left(expires_of(&late).unwrap(), now), "1 h left");
    }

    #[test]
    fn a_copy_counts_from_the_start() {
        let table = "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  PRIMARY KEY (`id`)\n)";
        let ddl = format!("{table} ENGINE=InnoDB AUTO_INCREMENT=42 DEFAULT CHARSET=utf8mb4");
        assert_eq!(without_counter(&ddl), format!("{table} ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"));
    }

    #[test]
    fn names_and_urls() {
        let saved = [ConnectionConfig { name: "Scratch".into(), ..Default::default() }];
        assert_eq!(unique_name("scratch", &saved), "scratch 2");
        assert_eq!(unique_name("Other", &saved), "Other");
        let mut config = ConnectionConfig::new(Driver::Mysql);
        (config.user, config.port, config.database) = ("root".into(), 53306, "shop".into());
        assert_eq!(url(&config), "mysql://root@127.0.0.1:53306/shop");
        let redis = ConnectionConfig { user: String::new(), port: 56379, ..ConnectionConfig::new(Driver::Redis) };
        assert_eq!(url(&redis), "redis://127.0.0.1:56379");
        assert_eq!(Engine::parse(" PostgreSQL "), Some(Engine::Postgres));
        assert_eq!(Engine::parse("sqlite"), None);
    }
}
