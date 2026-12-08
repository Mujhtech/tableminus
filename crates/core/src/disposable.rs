//! What makes a connection a disposable database (see `tm-disposable`,
//! which runs them in Docker): options naming its container and when it
//! expires.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{ConnectionConfig, Driver};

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

/// Where a program reaches it: `postgres://postgres@127.0.0.1:55432/app`.
pub fn url(config: &ConnectionConfig) -> String {
    let scheme = match config.driver {
        Driver::Postgres => "postgres",
        Driver::Mysql => "mysql",
        Driver::Redis | Driver::Valkey => "redis",
        _ => "db",
    };
    match (config.user.as_str(), config.database.as_str()) {
        ("", "") => format!("{scheme}://{}:{}", config.host, config.port),
        (user, "") => format!("{scheme}://{user}@{}:{}", config.host, config.port),
        (user, database) => format!("{scheme}://{user}@{}:{}/{database}", config.host, config.port),
    }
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
    }
}
