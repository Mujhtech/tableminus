//! Open a connection: start the SSH tunnel when one is configured, then
//! hand the (possibly rewritten) address to the right driver; run the
//! connection's startup statements, and ping it to keep it alive.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, Driver, ForeignKey, IndexInfo, ObjectInfo, QueryResult,
    SafeMode, TableInfo, TableStats, TableStructure, TriggerInfo, Value,
};
use tm_ssh::Tunnel;

mod sessions;
use sessions::Sessions;

/// Seconds between pings for connections that set none of their own; 0
/// sends none.
static DEFAULT_KEEP_ALIVE: AtomicU64 = AtomicU64::new(0);

/// Ping connections opened from now on every `seconds` (0: never), unless
/// they set their own.
pub fn set_default_keep_alive(seconds: u64) {
    DEFAULT_KEEP_ALIVE.store(seconds, Ordering::Relaxed);
}

/// Connect as `config` says. Where the driver holds a single session, a
/// second one opens for the app's own reads when a long statement holds
/// the first (see [`Sessions`]).
pub fn connect(config: &ConnectionConfig) -> Result<Arc<dyn Database>> {
    let db = session(config)?;
    if !holds_one_session(config.driver) {
        return Ok(db);
    }
    let config = config.clone();
    Ok(Arc::new(Sessions::new(db, move || session(&config))))
}

/// Drivers whose connection is one session, which a statement holds until
/// it's done. Files, HTTPS APIs, MongoDB's pool and Cassandra's sessions
/// take requests side by side.
fn holds_one_session(driver: Driver) -> bool {
    matches!(
        driver,
        Driver::Postgres
            | Driver::Cockroach
            | Driver::Redshift
            | Driver::Greenplum
            | Driver::Mysql
            | Driver::SingleStore
            | Driver::ClickHouse
            | Driver::Redis
            | Driver::Valkey
            | Driver::SqlServer
            | Driver::Vertica
            | Driver::Oracle
    )
}

/// One session and never a second: the tunnel, the driver's connection,
/// its startup statements and keep-alive. For work whose statements must
/// all reach the same session, as a snapshot or a temporary table needs.
pub fn session(config: &ConnectionConfig) -> Result<Arc<dyn Database>> {
    // Files, HTTPS APIs and sockets have no host of their own to tunnel to.
    let tunnels = !config.driver.is_file_based() && !config.driver.is_cloud_api() && config.option("socket").is_empty();
    if config.ssh.is_some() && config.driver == Driver::Mongo && !config.option("uri").is_empty() {
        bail!("an SSH tunnel needs the host and port fields; clear the URI to use one");
    }
    let tunnel = match (&config.ssh, tunnels) {
        (Some(ssh), true) => Some(Tunnel::open(ssh, remote_host(config), port(config))?),
        _ => None,
    };
    let mut config = config.clone();
    if let Some(tunnel) = &tunnel {
        config.host = "127.0.0.1".into();
        config.port = tunnel.local_port();
    }
    let db = open(&config)?;
    for statement in statements(config.option("startup")) {
        db.execute(&statement).with_context(|| format!("running the startup statement {statement}"))?;
    }
    let seconds = match config.option("keepalive").trim() {
        "" => DEFAULT_KEEP_ALIVE.load(Ordering::Relaxed),
        seconds => seconds.parse().context("keep alive takes a number of seconds")?,
    };
    let keep_alive = match ping(db.dialect()) {
        Some(sql) if seconds > 0 => Some(KeepAlive::start(&db, sql, Duration::from_secs(seconds))),
        _ => None,
    };
    // Read only: nothing offers to edit (and the app refuses statements
    // that write).
    let read_only = SafeMode::of(&config) == SafeMode::ReadOnly;
    Ok(match (tunnel, keep_alive, read_only) {
        (None, None, false) => db,
        (tunnel, keep_alive, read_only) => Arc::new(Held { db, _tunnel: tunnel, _keep_alive: keep_alive, read_only }),
    })
}

/// `text`'s statements, split at semicolons outside quotes, `--` comments
/// and blank statements left out.
fn statements(text: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '\'' | '"' | '`') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (None, '-') if chars.peek() == Some(&'-') => {
                // To the end of the line.
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                current.push('\n');
                continue;
            }
            (None, ';') => {
                statements.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    statements.push(current);
    statements.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// Whether `db` still answers, by the request keep-alive sends. Files, HTTPS
/// APIs and MongoDB's pool hold no connection to lose: they always pass.
pub fn check(db: &dyn Database) -> Result<()> {
    match ping(db.dialect()) {
        Some(sql) => db.execute(sql).map(|_| ()),
        None => Ok(()),
    }
}

/// A cheap request to keep a connection busy, where one helps: HTTPS APIs
/// and MongoDB's own pool don't need it.
fn ping(dialect: Dialect) -> Option<&'static str> {
    match dialect {
        Dialect::Oracle => Some("SELECT 1 FROM DUAL"),
        Dialect::Redis => Some("PING"),
        Dialect::Cassandra => Some("SELECT release_version FROM system.local"),
        Dialect::Mongo | Dialect::BigQuery | Dialect::Snowflake | Dialect::Sqlite | Dialect::DuckDb => None,
        _ => Some("SELECT 1"),
    }
}

/// Pings a connection every so often, so that the server, or a firewall
/// on the way, doesn't drop it for being idle; stops when dropped.
struct KeepAlive(#[allow(dead_code)] mpsc::Sender<()>);

impl KeepAlive {
    fn start(db: &Arc<dyn Database>, sql: &'static str, every: Duration) -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let db = Arc::downgrade(db);
        let pinger = move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                let Some(db) = db.upgrade() else {
                    break;
                };
                if let Err(err) = db.execute(sql) {
                    eprintln!("keep alive: {err:#}");
                }
            }
        };
        if let Err(err) = std::thread::Builder::new().name("keep-alive".into()).spawn(pinger) {
            eprintln!("keep alive: {err}");
        }
        Self(stop)
    }
}

/// The driver for `config.driver`, or an error when this build left it out.
fn open(config: &ConnectionConfig) -> Result<Arc<dyn Database>> {
    macro_rules! driver {
        ($feature:literal, $make:expr) => {{
            #[cfg(feature = $feature)]
            {
                let db: Arc<dyn Database> = Arc::new($make?);
                Ok(db)
            }
            #[cfg(not(feature = $feature))]
            {
                bail!("this build of TableMinus doesn't include the {} driver", config.driver.label())
            }
        }};
    }
    match config.driver {
        Driver::Sqlite => driver!("sqlite", tm_driver_sqlite::Sqlite::open(&config.path)),
        // CockroachDB, Redshift and Greenplum speak the Postgres protocol,
        // SingleStore MySQL's.
        Driver::Postgres | Driver::Cockroach | Driver::Redshift | Driver::Greenplum => {
            driver!("postgres", tm_driver_postgres::Postgres::connect(config))
        }
        Driver::Mysql | Driver::SingleStore => driver!("mysql", tm_driver_mysql::Mysql::connect(config)),
        Driver::DuckDb => driver!("duckdb", tm_driver_duckdb::DuckDb::open(&config.path)),
        Driver::ClickHouse => driver!("clickhouse", tm_driver_clickhouse::ClickHouse::connect(config)),
        Driver::Cassandra => driver!("cassandra", tm_driver_cassandra::Cassandra::connect(config)),
        Driver::Redis | Driver::Valkey => driver!("redis", tm_driver_redis::Redis::connect(config)),
        Driver::Mongo => driver!("mongo", tm_driver_mongo::Mongo::connect(config)),
        Driver::D1 => driver!("d1", tm_driver_d1::D1::connect(config)),
        Driver::Libsql => driver!("libsql", tm_driver_libsql::Libsql::connect(config)),
        Driver::Elasticsearch => {
            driver!("elasticsearch", tm_driver_elasticsearch::Elasticsearch::connect(config))
        }
        Driver::InfluxDb => driver!("influxdb", tm_driver_influxdb::InfluxDb::connect(config)),
        Driver::DynamoDb => driver!("dynamodb", tm_driver_dynamodb::DynamoDb::connect(config)),
        Driver::Athena => driver!("athena", tm_driver_athena::Athena::connect(config)),
        Driver::Vertica => driver!("vertica", tm_driver_vertica::Vertica::connect(config)),
        Driver::BigQuery => driver!("bigquery", tm_driver_bigquery::BigQuery::connect(config)),
        Driver::Snowflake => driver!("snowflake", tm_driver_snowflake::Snowflake::connect(config)),
        Driver::SqlServer => driver!("sqlserver", tm_driver_sqlserver::SqlServer::connect(config)),
        Driver::Oracle => driver!("oracle", tm_driver_oracle::Oracle::connect(config)),
    }
}

/// What the server said, where `err` (one link of an error's chain) is a
/// driver's report of a server refusing a request.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    if let Some(said) = err.downcast_ref::<tm_core::ServerError>() {
        return Some(said.clone().trimmed());
    }
    let readers: &[fn(&(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError>] = &[
        #[cfg(feature = "sqlite")]
        tm_driver_sqlite::server_error,
        #[cfg(feature = "duckdb")]
        tm_driver_duckdb::server_error,
        #[cfg(feature = "mysql")]
        tm_driver_mysql::server_error,
        #[cfg(feature = "postgres")]
        tm_driver_postgres::server_error,
        #[cfg(feature = "sqlserver")]
        tm_driver_sqlserver::server_error,
        #[cfg(feature = "redis")]
        tm_driver_redis::server_error,
        #[cfg(feature = "mongo")]
        tm_driver_mongo::server_error,
    ];
    readers.iter().find_map(|read| read(err)).map(tm_core::ServerError::trimmed)
}

/// What went wrong, in plain words, where `err` is a driver's own error
/// that writes itself oddly: MySQL's "DriverError { … }", MongoDB's
/// "Kind: …, labels: {}". `None` for any other error, which says itself.
pub fn plain_error(err: &(dyn std::error::Error + 'static)) -> Option<String> {
    let readers: &[fn(&(dyn std::error::Error + 'static)) -> Option<String>] = &[
        #[cfg(feature = "mysql")]
        tm_driver_mysql::plain_error,
        #[cfg(feature = "mongo")]
        tm_driver_mongo::plain_error,
    ];
    readers.iter().find_map(|read| read(err))
}

fn remote_host(config: &ConnectionConfig) -> &str {
    if config.host.is_empty() {
        "127.0.0.1"
    } else {
        &config.host
    }
}

fn port(config: &ConnectionConfig) -> u16 {
    if config.port == 0 {
        config.driver.default_port()
    } else {
        config.port
    }
}

/// A connection that owns its tunnel and its pinger, so they live exactly
/// as long.
struct Held {
    db: Arc<dyn Database>,
    _tunnel: Option<Tunnel>,
    _keep_alive: Option<KeepAlive>,
    read_only: bool,
}

impl Database for Held {
    fn dialect(&self) -> Dialect {
        self.db.dialect()
    }
    fn tables(&self) -> Result<Vec<TableInfo>> {
        self.db.tables()
    }
    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        self.db.columns(table)
    }
    fn all_columns(&self) -> Result<Option<Vec<tm_core::TableColumns>>> {
        self.db.all_columns()
    }
    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        self.db.all_foreign_keys()
    }
    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        self.db.indexes(table)
    }
    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        self.db.foreign_keys(table)
    }
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        self.db.ddl(table)
    }
    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        self.db.triggers(table)
    }
    fn structure(&self, table: &TableInfo) -> Result<TableStructure> {
        self.db.structure(table)
    }
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        self.db.stats(table)
    }
    fn table_options(&self, table: &TableInfo) -> Result<tm_core::TableOptions> {
        self.db.table_options(table)
    }
    fn table_choices(&self) -> Result<tm_core::TableChoices> {
        self.db.table_choices()
    }
    fn databases(&self) -> Result<Vec<String>> {
        self.db.databases()
    }
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        self.db.objects()
    }
    fn schemas(&self) -> Result<Vec<String>> {
        self.db.schemas()
    }
    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        self.db.object_definition(object)
    }
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        self.db.explain(statement)
    }
    fn edits_are_atomic(&self) -> bool {
        self.db.edits_are_atomic()
    }
    fn execute(&self, sql: &str) -> Result<QueryResult> {
        self.db.execute(sql)
    }
    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        self.db.execute_limited(sql, limit)
    }
    fn stream(&self, sql: &str, size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        self.db.stream(sql, size, batch)
    }
    fn copy_in(&self, statement: &str, data: &[u8]) -> Result<u64> {
        self.db.copy_in(statement, data)
    }
    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        self.db.execute_in_transaction(statements)
    }
    fn can_edit(&self) -> bool {
        !self.read_only && self.db.can_edit()
    }
    fn cancel(&self) -> Result<()> {
        self.db.cancel()
    }
    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        self.db.estimated_rows(table)
    }
    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        self.db.count(table, filter)
    }
    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        self.db.page(table, filter, order_by, limit, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_text_splits_into_statements() {
        assert_eq!(
            statements("SET a = 'x;y'; -- why\nSET b = 1;\n\n  ;SELECT \"c;\""),
            ["SET a = 'x;y'", "SET b = 1", "SELECT \"c;\""]
        );
        assert!(statements("  ").is_empty());
    }

    /// Through the sockets `TM_TEST_POSTGRES_SOCKET` (its folder) and
    /// `TM_TEST_MYSQL_SOCKET` name: the startup statements set the session
    /// up, and a one-second keep-alive keeps it from sitting idle.
    #[test]
    fn sockets_startup_and_keep_alive_on_live_servers() {
        for (var, driver, user, own_id, idle) in [
            (
                "TM_TEST_POSTGRES_SOCKET",
                Driver::Postgres,
                "postgres",
                "SELECT pg_backend_pid()",
                "SELECT EXTRACT(EPOCH FROM now() - state_change)::int FROM pg_stat_activity WHERE pid = ",
            ),
            (
                "TM_TEST_MYSQL_SOCKET",
                Driver::Mysql,
                "root",
                "SELECT CONNECTION_ID()",
                "SELECT TIME FROM information_schema.PROCESSLIST WHERE ID = ",
            ),
        ] {
            let Ok(socket) = std::env::var(var) else {
                continue;
            };
            let mut config = ConnectionConfig::default();
            config.driver = driver;
            config.user = user.into();
            config.host = "nowhere.invalid".into();
            config.options.insert("socket".into(), socket);
            let plain = connect(&config).unwrap();
            config.options.insert("startup".into(), "SET @tm_x = 1; -- MySQL's\nSELECT 1".into());
            if driver == Driver::Postgres {
                config.options.insert("startup".into(), "SET application_name = 'tm startup'".into());
            }
            config.options.insert("keepalive".into(), "1".into());
            let db = connect(&config).unwrap();
            let check = match driver {
                Driver::Postgres => "SELECT current_setting('application_name')",
                _ => "SELECT @tm_x",
            };
            let set = db.execute(check).unwrap().rows[0][0].to_string();
            assert!(set == "tm startup" || set == "1", "{var}: {set}");
            // Redis: a name set on connecting, through the socket.
            if let Some(socket) = std::env::var("TM_TEST_REDIS_SOCKET").ok().filter(|_| driver == Driver::Postgres) {
                let mut config = ConnectionConfig::default();
                config.driver = Driver::Redis;
                config.host = "nowhere.invalid".into();
                config.options.insert("socket".into(), socket);
                config.options.insert("startup".into(), "CLIENT SETNAME tm_startup".into());
                let redis = connect(&config).unwrap();
                let name = redis.execute("CLIENT GETNAME").unwrap();
                assert!(format!("{:?}", name.rows).contains("tm_startup"), "{:?}", name.rows);
            }
            let id = db.execute(own_id).unwrap().rows[0][0].to_string();
            std::thread::sleep(Duration::from_millis(3500));
            let idle = plain.execute(&format!("{idle}{id}")).unwrap().rows[0][0].to_string();
            assert!(idle.parse::<i64>().unwrap() < 2, "{var}: idle for {idle}s");
        }
    }

    /// Startup statements run on the connection opened.
    #[test]
    fn startup_statements_run_on_connecting() {
        let path = std::env::temp_dir().join(format!("tm-startup-{}.sqlite", std::process::id()));
        let mut config = ConnectionConfig::default();
        config.driver = Driver::Sqlite;
        config.path = path.display().to_string();
        config.options.insert("startup".into(), "CREATE TABLE IF NOT EXISTS t(a); INSERT INTO t VALUES (1)".into());
        let db = connect(&config).unwrap();
        let rows = db.execute("SELECT count(*) FROM t").unwrap().rows;
        assert_eq!(rows[0][0], Value::Int(1));
        drop(db);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn opens_sqlite_without_a_tunnel() {
        let config = ConnectionConfig {
            path: ":memory:".into(),
            // Ignored for file databases.
            ssh: Some(Default::default()),
            ..ConnectionConfig::new(Driver::Sqlite)
        };
        let db = connect(&config).unwrap();
        assert_eq!(db.execute("SELECT 1").unwrap().rows.len(), 1);
    }

    #[test]
    fn opens_duckdb_in_memory() {
        let db = connect(&ConnectionConfig::new(Driver::DuckDb)).unwrap();
        assert_eq!(db.dialect(), Dialect::DuckDb);
        assert_eq!(db.execute("SELECT 42 AS n").unwrap().rows[0][0], tm_core::Value::Int(42));
    }

    /// Through a real SSH server when `TM_TEST_SSH` is `user:password@host:port`
    /// and `TM_TEST_SSH_POSTGRES` is a Postgres URL as the SSH server sees it
    /// (`postgres://postgres:pw@host.docker.internal:5432/postgres`). Like any
    /// tunnel, it adds the SSH server to `~/.ssh/known_hosts`.
    #[test]
    fn connects_through_an_ssh_tunnel() {
        let (Ok(ssh), Ok(url)) = (std::env::var("TM_TEST_SSH"), std::env::var("TM_TEST_SSH_POSTGRES")) else {
            return;
        };
        let (credentials, address) = ssh.rsplit_once('@').unwrap();
        let (user, password) = credentials.split_once(':').unwrap();
        let (host, port) = address.rsplit_once(':').unwrap();
        let mut config = ConnectionConfig::from_url(&url).unwrap();
        config.options.insert("sslmode".into(), "disable".into());
        config.ssh = Some(tm_core::SshConfig {
            host: host.into(),
            port: port.parse().unwrap(),
            user: user.into(),
            password: password.into(),
            ..Default::default()
        });
        let db = connect(&config).unwrap();
        assert_eq!(db.execute("SELECT 1").unwrap().rows.len(), 1);
        assert!(!db.databases().unwrap().is_empty());
    }

    #[test]
    fn explains_missing_cloud_settings() {
        let error = |driver| connect(&ConnectionConfig::new(driver)).err().unwrap().to_string();
        assert!(error(Driver::D1).contains("account ID"));
        assert!(error(Driver::Snowflake).contains("account identifier"));
    }
}
