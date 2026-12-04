//! Open a connection: start the SSH tunnel when one is configured, then
//! hand the (possibly rewritten) address to the right driver.

use std::sync::Arc;

use anyhow::{Result, bail};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, Driver, ForeignKey, IndexInfo, ObjectInfo, QueryResult,
    TableInfo, TableStats, TableStructure, TriggerInfo, Value,
};
use tm_ssh::Tunnel;

pub fn connect(config: &ConnectionConfig) -> Result<Arc<dyn Database>> {
    // Files and HTTPS APIs have no host of their own to tunnel to.
    let tunnels = !config.driver.is_file_based() && !config.driver.is_cloud_api();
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
    Ok(match tunnel {
        Some(tunnel) => Arc::new(Tunneled { db, _tunnel: tunnel }),
        None => db,
    })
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
        // CockroachDB speaks the Postgres protocol.
        Driver::Postgres | Driver::Cockroach => {
            driver!("postgres", tm_driver_postgres::Postgres::connect(config))
        }
        Driver::Mysql => driver!("mysql", tm_driver_mysql::Mysql::connect(config)),
        Driver::DuckDb => driver!("duckdb", tm_driver_duckdb::DuckDb::open(&config.path)),
        Driver::ClickHouse => driver!("clickhouse", tm_driver_clickhouse::ClickHouse::connect(config)),
        Driver::Cassandra => driver!("cassandra", tm_driver_cassandra::Cassandra::connect(config)),
        Driver::Redis | Driver::Valkey => driver!("redis", tm_driver_redis::Redis::connect(config)),
        Driver::Mongo => driver!("mongo", tm_driver_mongo::Mongo::connect(config)),
        Driver::D1 => driver!("d1", tm_driver_d1::D1::connect(config)),
        Driver::BigQuery => driver!("bigquery", tm_driver_bigquery::BigQuery::connect(config)),
        Driver::Snowflake => driver!("snowflake", tm_driver_snowflake::Snowflake::connect(config)),
        Driver::SqlServer => driver!("sqlserver", tm_driver_sqlserver::SqlServer::connect(config)),
        Driver::Oracle => driver!("oracle", tm_driver_oracle::Oracle::connect(config)),
    }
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

/// A connection that owns its tunnel, so the tunnel lives exactly as long.
struct Tunneled {
    db: Arc<dyn Database>,
    _tunnel: Tunnel,
}

impl Database for Tunneled {
    fn dialect(&self) -> Dialect {
        self.db.dialect()
    }
    fn tables(&self) -> Result<Vec<TableInfo>> {
        self.db.tables()
    }
    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        self.db.columns(table)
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
        self.db.can_edit()
    }
    fn cancel(&self) -> Result<()> {
        self.db.cancel()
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
