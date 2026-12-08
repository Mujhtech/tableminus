//! What makes a connection a disposable database (see `tm-disposable`,
//! which runs them in Docker): options naming its container, when it
//! expires and, when it isn't this Mac, the Docker host it runs on.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{ConnectionConfig, Driver};

/// The connection option naming its container.
pub const CONTAINER: &str = "disposable";
/// The connection option saying when it expires, in Unix seconds.
pub const EXPIRES: &str = "expires";
/// The connection option naming the agent that asked for it, when one did.
pub const AGENT: &str = "agent";
/// The connection option naming the Docker host it runs on, as the
/// `docker` tool takes it: a context, or an `ssh://` or `tcp://` address.
/// None: this Mac.
pub const HOST: &str = "docker_host";
/// The options a disposable connection keeps however it is edited.
pub const OPTIONS: [&str; 4] = [CONTAINER, EXPIRES, AGENT, HOST];
/// The group disposable connections are listed in.
pub const GROUP: &str = "Disposable";

/// The container of a disposable connection.
pub fn container_of(config: &ConnectionConfig) -> Option<&str> {
    config.options.get(CONTAINER).map(String::as_str).filter(|name| !name.is_empty())
}

/// The Docker host a disposable connection runs on; None: this Mac.
pub fn host_of(config: &ConnectionConfig) -> Option<&str> {
    config.options.get(HOST).map(String::as_str).filter(|host| !host.is_empty())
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

/// Where a program reaches it, with its password when it has one:
/// `postgres://postgres@127.0.0.1:55432/app`.
pub fn url(config: &ConnectionConfig) -> String {
    let scheme = match config.driver {
        Driver::Postgres => "postgres",
        Driver::Mysql => "mysql",
        Driver::Redis | Driver::Valkey => "redis",
        _ => "db",
    };
    let who = match (escaped(&config.user), escaped(&config.password)) {
        (user, password) if password.is_empty() => user,
        (user, password) => format!("{user}:{password}"),
    };
    let at = if who.is_empty() { String::new() } else { format!("{who}@") };
    match config.database.as_str() {
        "" => format!("{scheme}://{at}{}:{}", config.host, config.port),
        database => format!("{scheme}://{at}{}:{}/{}", config.host, config.port, escaped(database)),
    }
}

/// `text` as a URL part: what isn't a letter, digit or `-._~` as `%XX`.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            byte => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn unix(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disposable(expires: u64) -> ConnectionConfig {
        let mut config = ConnectionConfig::new(Driver::Postgres);
        config.options.insert(CONTAINER.into(), "c".into());
        config.options.insert(EXPIRES.into(), expires.to_string());
        config
    }

    #[test]
    fn time_is_extended_and_told() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut config = disposable(1_000_000 + 600);
        assert_eq!(time_left(expires_of(&config).unwrap(), now), "10 min left");
        extend(&mut config, Duration::from_secs(24 * 3600), now);
        assert_eq!(time_left(expires_of(&config).unwrap(), now), "25 h left", "an hour is counted whole");
        assert_eq!(time_left(now + Duration::from_secs(3 * 24 * 3600 + 5), now), "3 days left");
        assert_eq!(time_left(now - Duration::from_secs(1), now), "expired");
        // Expired: counted from now.
        let mut late = disposable(10);
        extend(&mut late, Duration::from_secs(3600), now);
        assert_eq!(time_left(expires_of(&late).unwrap(), now), "1 h left");
    }

    #[test]
    fn urls() {
        let mut config = ConnectionConfig::new(Driver::Mysql);
        (config.user, config.port, config.database) = ("root".into(), 53306, "shop".into());
        assert_eq!(url(&config), "mysql://root@127.0.0.1:53306/shop");
        let redis = ConnectionConfig { user: String::new(), port: 56379, ..ConnectionConfig::new(Driver::Redis) };
        assert_eq!(url(&redis), "redis://127.0.0.1:56379");
        assert_eq!(container_of(&redis), None);
        let far = ConnectionConfig { host: "homebox".into(), password: "a/b c".into(), ..config };
        assert_eq!(url(&far), "mysql://root:a%2Fb%20c@homebox:53306/shop");
        let redis = ConnectionConfig { password: "pw".into(), ..redis };
        assert_eq!(url(&redis), "redis://:pw@127.0.0.1:56379");
    }
}
