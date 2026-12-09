//! Disposable databases ([`tm_disposable`]) in the app: made from the
//! connection list or by an agent, on this Mac or the machine Preferences
//! name, saved among this Mac's connections, and swept when their time is
//! up, at launch and every few minutes after.

use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime},
};

use anyhow::{Context as _, Result};
use gpui_kit::App;
use tm_core::ConnectionConfig;
use tm_disposable::{Docker, Engine, Spec};
use tm_store::Store;

use crate::state::AppState;

/// How often expired databases are looked for.
const SWEEP_EVERY: Duration = Duration::from_secs(5 * 60);

/// What to make.
#[derive(Clone, Debug)]
pub struct Request {
    pub engine: Engine,
    /// Its name; empty: one made up from the engine, or the connection
    /// its tables come from.
    pub name: String,
    pub lifetime: Duration,
    /// The saved connection whose tables (no rows) it starts with.
    pub schema_from: Option<ConnectionConfig>,
    /// The agent that asked for it.
    pub agent: Option<String>,
    /// The Docker host it runs on ([`tm_store::Settings::disposable_host`]);
    /// empty: this Mac.
    pub host: String,
}

/// Sweep now, and every few minutes from now on.
pub fn init(cx: &mut App) {
    let store = AppState::store(cx);
    cx.spawn(async move |cx| {
        loop {
            let store = store.clone();
            let gone = cx.background_executor().spawn(async move { sweep(&store) }).await;
            if !gone.is_empty() {
                cx.update(|cx| forget(&gone, cx));
            }
            cx.background_executor().timer(SWEEP_EVERY).await;
        }
    })
    .detach();
}

/// Remove the containers whose time is up, on this Mac and each machine
/// they were made on, and return the saved connections that have lost
/// theirs. Nothing from a host that doesn't answer: its connections stay.
fn sweep(store: &Store) -> Vec<u64> {
    let mut hosts: BTreeMap<String, Vec<ConnectionConfig>> = BTreeMap::new();
    // The machine chosen now, for those made there by another Mac.
    hosts.entry(store.settings().disposable_host.trim().to_string()).or_default();
    for connection in store.connection_list() {
        if tm_disposable::container_of(&connection).is_some() {
            let host = tm_disposable::host_of(&connection).unwrap_or_default().to_string();
            hosts.entry(host).or_default().push(connection);
        }
    }
    let mut gone = Vec::new();
    for (host, connections) in hosts {
        let swept = Docker::on(&host).and_then(|docker| docker.sweep(&connections, SystemTime::now()));
        gone.extend(swept.map(|swept| swept.gone).unwrap_or_default());
    }
    gone
}

/// Make the database `request` asks for and return its connection, not
/// yet saved. Blocks: run it in the background. `progress` hears each step.
pub fn create(request: &Request, store: &Store, mut progress: impl FnMut(&str)) -> Result<ConnectionConfig> {
    let docker = Docker::on(&request.host)?;
    docker.check()?;
    let source = match &request.schema_from {
        Some(from) => {
            if Engine::of(from.driver) != Some(request.engine) || !request.engine.has_schema() {
                anyhow::bail!("the tables come from a {} connection", request.engine.driver().label());
            }
            Some(store.connection(from.id).unwrap_or_else(|| from.clone()))
        }
        None => None,
    };
    let name = match request.name.trim() {
        "" => match &source {
            Some(source) => format!("{} scratch", source.name),
            None => format!("{} scratch", request.engine.driver().label()),
        },
        name => name.to_string(),
    };
    let spec = Spec {
        engine: request.engine,
        name: tm_disposable::unique_name(&name, &store.connection_list()),
        // Named as the source's, so statements naming it still work.
        database: source.as_ref().map(|s| s.current_database().to_string()).unwrap_or_default(),
        lifetime: request.lifetime,
    };
    let mut config = docker.create(&spec, &mut progress)?;
    if let Some(agent) = &request.agent {
        config.options.insert(tm_disposable::AGENT.into(), agent.clone());
    }
    if let Some(source) = &source {
        let copied = (|| {
            progress(&format!("Reading the tables of {}…", source.name));
            let from = tm_connect::connect(source).with_context(|| format!("connecting to {}", source.name))?;
            let to = tm_connect::session(&config)?;
            tm_disposable::copy_schema(&*from, &*to, &mut progress)
        })();
        if let Err(err) = copied {
            docker.remove(tm_disposable::container_of(&config).unwrap_or_default()).ok();
            return Err(err.context(format!("copying the tables of {}", source.name)));
        }
    }
    Ok(config)
}

/// Save a new disposable database's connection, and list it.
pub fn save(config: &ConnectionConfig, cx: &mut App) -> Result<()> {
    AppState::store(cx).put_connection(config)?;
    AppState::connections_changed(cx);
    Ok(())
}

/// Remove `config`'s container and its data. Blocks: run it in the
/// background.
pub fn remove(config: &ConnectionConfig) -> Result<()> {
    match tm_disposable::container_of(config) {
        Some(container) => Docker::of(config)?.remove(container),
        None => Ok(()),
    }
}

/// Forget saved connections, and list the rest again. Windows that have
/// one open hear it is gone.
pub fn forget(ids: &[u64], cx: &mut App) {
    let store = AppState::store(cx);
    let gone: Vec<(u64, String)> =
        store.connection_list().into_iter().filter(|c| ids.contains(&c.id)).map(|c| (c.id, c.name)).collect();
    if store.remove_connections(ids).is_ok() {
        AppState::connections_changed(cx);
        crate::ui::databases_removed(&gone, cx);
    }
}

/// Start `config`'s container again if it stopped, as Docker restarting
/// stops them. Nothing for other connections. Blocks.
pub fn wake(config: &ConnectionConfig) -> Result<()> {
    if tm_disposable::container_of(config).is_none() {
        return Ok(());
    }
    Docker::of(config)?.wake(config)
}
