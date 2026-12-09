use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Dialect;

/// The database engine a connection talks to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Driver {
    #[default]
    Sqlite,
    Postgres,
    Mysql,
    Cockroach,
    DuckDb,
    ClickHouse,
    Cassandra,
    BigQuery,
    Snowflake,
    D1,
    Redis,
    Valkey,
    Mongo,
    SqlServer,
    Oracle,
    /// Amazon Redshift, over the PostgreSQL protocol with a catalog of its
    /// own.
    Redshift,
    /// Greenplum (and Cloudberry), PostgreSQL underneath.
    Greenplum,
    /// SingleStore, over the MySQL protocol.
    SingleStore,
    /// libSQL: Turso, or a `sqld` server, over HTTP.
    Libsql,
    /// Elasticsearch or OpenSearch, over its REST API.
    Elasticsearch,
    /// InfluxDB 3, over its HTTP query API.
    InfluxDb,
    /// Amazon DynamoDB, over its JSON API with PartiQL.
    DynamoDb,
    /// Amazon Athena, over its JSON API.
    Athena,
    /// Vertica, over its client protocol.
    Vertica,
}

/// Where a connection setting is kept in [`ConnectionConfig`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// `path`: a database file, or a credentials file.
    File,
    Host,
    Port,
    User,
    /// `password`, kept in the keychain: a password or an API token.
    Password,
    Database,
    /// `options[key]`.
    Option(&'static str),
    /// `options[key]` as "true" / "false".
    Flag(&'static str),
}

/// How the connection form asks for a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Text,
    /// A path, typed or chosen in a file dialog: a folder's if `folder`.
    Path { folder: bool },
    /// One of these (value kept, name shown). The first is the engine's
    /// default, which no value means too.
    Choice(&'static [(&'static str, &'static str)]),
}

/// One input of the connection form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldSpec {
    pub field: Field,
    pub label: &'static str,
    pub placeholder: &'static str,
    pub entry: Entry,
    /// Rarely changed: the form tucks it under Advanced.
    pub advanced: bool,
}

const fn spec(field: Field, label: &'static str, placeholder: &'static str) -> FieldSpec {
    FieldSpec {
        field,
        label,
        placeholder,
        entry: Entry::Text,
        advanced: false,
    }
}

impl FieldSpec {
    const fn path(self) -> Self {
        FieldSpec { entry: Entry::Path { folder: false }, ..self }
    }

    const fn folder(self) -> Self {
        FieldSpec { entry: Entry::Path { folder: true }, ..self }
    }

    const fn choice(self, choices: &'static [(&'static str, &'static str)]) -> Self {
        FieldSpec { entry: Entry::Choice(choices), ..self }
    }

    const fn advanced(self) -> Self {
        FieldSpec { advanced: true, ..self }
    }

    /// Which of the choices `value` is, as the engine reads it: case,
    /// spaces, `-` and `_` aside.
    pub fn choice_of(&self, value: &str) -> Option<usize> {
        let Entry::Choice(choices) = self.entry else {
            return None;
        };
        let words = |text: &str| {
            let text = text.to_ascii_lowercase().replace(['-', '_'], " ");
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let value = words(value);
        if value.is_empty() {
            return Some(0);
        }
        choices.iter().position(|(choice, _)| words(choice) == value)
    }
}

/// `sslmode` as PostgreSQL and CockroachDB read it.
const PG_SSL: &[(&str, &str)] = &[("prefer", "Prefer"), ("require", "Require"), ("disable", "Disable")];
/// `sslmode` as MySQL reads it.
const MYSQL_SSL: &[(&str, &str)] =
    &[("disable", "Disable"), ("prefer", "Prefer"), ("require", "Require"), ("verify", "Require and verify")];
/// SQL Server's `encrypt`.
const ENCRYPT: &[(&str, &str)] = &[("on", "On"), ("off", "Off"), ("required", "Required")];

impl Driver {
    pub const ALL: [Driver; 24] = [
        Driver::Sqlite,
        Driver::Postgres,
        Driver::Mysql,
        Driver::Cockroach,
        Driver::Redshift,
        Driver::Greenplum,
        Driver::SingleStore,
        Driver::Vertica,
        Driver::DuckDb,
        Driver::ClickHouse,
        Driver::Cassandra,
        Driver::BigQuery,
        Driver::Snowflake,
        Driver::Athena,
        Driver::D1,
        Driver::Libsql,
        Driver::Redis,
        Driver::Valkey,
        Driver::Mongo,
        Driver::DynamoDb,
        Driver::Elasticsearch,
        Driver::InfluxDb,
        Driver::SqlServer,
        Driver::Oracle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Driver::Sqlite => "SQLite",
            Driver::Postgres => "PostgreSQL",
            Driver::Mysql => "MySQL",
            Driver::Cockroach => "CockroachDB",
            Driver::DuckDb => "DuckDB",
            Driver::ClickHouse => "ClickHouse",
            Driver::Cassandra => "Cassandra",
            Driver::BigQuery => "BigQuery",
            Driver::Snowflake => "Snowflake",
            Driver::D1 => "Cloudflare D1",
            Driver::Redis => "Redis",
            Driver::Valkey => "Valkey",
            Driver::Mongo => "MongoDB",
            Driver::SqlServer => "SQL Server",
            Driver::Oracle => "Oracle",
            Driver::Redshift => "Redshift",
            Driver::Greenplum => "Greenplum",
            Driver::SingleStore => "SingleStore",
            Driver::Libsql => "libSQL",
            Driver::Elasticsearch => "Elasticsearch",
            Driver::InfluxDb => "InfluxDB",
            Driver::DynamoDb => "DynamoDB",
            Driver::Athena => "Athena",
            Driver::Vertica => "Vertica",
        }
    }

    /// The two-letter badge shown next to a connection.
    pub fn short(self) -> &'static str {
        match self {
            Driver::Sqlite => "SL",
            Driver::Postgres => "Pg",
            Driver::Mysql => "My",
            Driver::Cockroach => "CR",
            Driver::DuckDb => "DK",
            Driver::ClickHouse => "CH",
            Driver::Cassandra => "Ca",
            Driver::BigQuery => "BQ",
            Driver::Snowflake => "SF",
            Driver::D1 => "D1",
            Driver::Redis => "Rd",
            Driver::Valkey => "Vk",
            Driver::Mongo => "Mg",
            Driver::SqlServer => "MS",
            Driver::Oracle => "Or",
            Driver::Redshift => "RS",
            Driver::Greenplum => "GP",
            Driver::SingleStore => "S2",
            Driver::Libsql => "LS",
            Driver::Elasticsearch => "ES",
            Driver::InfluxDb => "IX",
            Driver::DynamoDb => "DY",
            Driver::Athena => "AT",
            Driver::Vertica => "VT",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Driver::Sqlite | Driver::DuckDb | Driver::BigQuery | Driver::D1 | Driver::Libsql | Driver::DynamoDb | Driver::Athena => 0,
            Driver::Snowflake => 443,
            Driver::Postgres | Driver::Greenplum => 5432,
            Driver::Redshift => 5439,
            Driver::Vertica => 5433,
            Driver::Mysql | Driver::SingleStore => 3306,
            Driver::Cockroach => 26257,
            Driver::ClickHouse => 8123,
            Driver::Cassandra => 9042,
            Driver::Redis | Driver::Valkey => 6379,
            Driver::Mongo => 27017,
            Driver::SqlServer => 1433,
            Driver::Oracle => 1521,
            Driver::Elasticsearch => 9200,
            Driver::InfluxDb => 8181,
        }
    }

    pub fn default_user(self) -> &'static str {
        match self {
            Driver::Postgres => "postgres",
            Driver::Mysql | Driver::Cockroach | Driver::SingleStore => "root",
            Driver::Redshift => "awsuser",
            Driver::Greenplum => "gpadmin",
            Driver::Vertica => "dbadmin",
            Driver::Elasticsearch => "elastic",
            Driver::ClickHouse => "default",
            Driver::SqlServer => "sa",
            Driver::Oracle => "system",
            _ => "",
        }
    }

    /// Engines that open a local file rather than a server.
    pub fn is_file_based(self) -> bool {
        matches!(self, Driver::Sqlite | Driver::DuckDb)
    }

    /// Engines whose tables reference each other by foreign keys, so an
    /// ER diagram has something to draw.
    pub fn has_foreign_keys(self) -> bool {
        // SingleStore takes no foreign keys; Redshift's are only declared,
        // and its catalog can't list their columns.
        !matches!(
            self,
            Driver::ClickHouse
                | Driver::Cassandra
                | Driver::Redis
                | Driver::Valkey
                | Driver::Mongo
                | Driver::Redshift
                | Driver::SingleStore
                | Driver::Elasticsearch
                | Driver::InfluxDb
                | Driver::DynamoDb
                | Driver::Athena
        )
    }

    /// Whether the server lists its sessions as its dialect's engine does,
    /// for the Processes tab: Redshift's catalog doesn't, nor do the SQL
    /// layers of Elasticsearch, InfluxDB, DynamoDB and Athena; Vertica
    /// keeps its own (v_monitor.sessions).
    pub fn lists_processes(self) -> bool {
        !matches!(
            self,
            Driver::Redshift
                | Driver::Elasticsearch
                | Driver::InfluxDb
                | Driver::DynamoDb
                | Driver::Athena
                | Driver::Vertica
        )
    }

    /// Whether a backup in SQL (and a restore from one) works here: not
    /// where SQL only reads.
    pub fn backs_up_in_sql(self) -> bool {
        !matches!(self, Driver::Elasticsearch | Driver::InfluxDb | Driver::DynamoDb | Driver::Athena)
    }

    /// Engines reached over HTTPS APIs rather than a host and port (so no
    /// SSH tunnel).
    pub fn is_cloud_api(self) -> bool {
        matches!(
            self,
            Driver::BigQuery | Driver::Snowflake | Driver::D1 | Driver::Libsql | Driver::DynamoDb | Driver::Athena
        )
    }

    pub fn dialect(self) -> Dialect {
        match self {
            Driver::Sqlite | Driver::D1 | Driver::Libsql => Dialect::Sqlite,
            // Elasticsearch's SQL quotes as PostgreSQL does.
            // And InfluxDB's (DataFusion's).
            Driver::Postgres
            | Driver::Cockroach
            | Driver::Redshift
            | Driver::Greenplum
            | Driver::Vertica
            | Driver::Elasticsearch
            | Driver::InfluxDb
            // And PartiQL, and Athena's (Trino's).
            | Driver::DynamoDb
            | Driver::Athena => Dialect::Postgres,
            Driver::Mysql | Driver::SingleStore => Dialect::Mysql,
            Driver::DuckDb => Dialect::DuckDb,
            Driver::ClickHouse => Dialect::ClickHouse,
            Driver::Cassandra => Dialect::Cassandra,
            Driver::BigQuery => Dialect::BigQuery,
            Driver::Snowflake => Dialect::Snowflake,
            Driver::Redis | Driver::Valkey => Dialect::Redis,
            Driver::Mongo => Dialect::Mongo,
            Driver::SqlServer => Dialect::SqlServer,
            Driver::Oracle => Dialect::Oracle,
        }
    }

    /// The inputs the connection form shows, in order: the engine's own,
    /// how much to ask before running statements, then for a server, what
    /// to run on connecting and how often to ping.
    pub fn fields(self) -> Vec<FieldSpec> {
        let mut fields = self.engine_fields();
        fields.push(spec(Field::Option("safe_mode"), "Safe mode", "").choice(&crate::SafeMode::CHOICES).advanced());
        if !self.is_file_based() && !self.is_cloud_api() {
            fields.push(
                spec(Field::Option("startup"), "Startup", "Statements run on connecting, as SET …; SET …").advanced(),
            );
            // MongoDB's driver keeps its own connections alive.
            if self != Driver::Mongo {
                fields.push(
                    spec(Field::Option("keepalive"), "Keep alive", "Seconds between pings; empty: as Preferences say")
                        .advanced(),
                );
            }
        }
        fields
    }

    fn engine_fields(self) -> Vec<FieldSpec> {
        use Field::*;
        let server = |db_label: &'static str, db_placeholder: &'static str| {
            vec![
                spec(Host, "Host", "127.0.0.1"),
                spec(Port, "Port", ""),
                spec(User, "User", ""),
                spec(Password, "Password", "Password"),
                spec(Database, db_label, db_placeholder),
            ]
        };
        // A root certificate to trust, beside the system's.
        let ca = |placeholder: &'static str| spec(Option("sslrootcert"), "CA file", placeholder).path().advanced();
        let socket = |placeholder: &'static str| spec(Option("socket"), "Socket", placeholder).advanced();
        match self {
            Driver::Sqlite => vec![spec(File, "File", "/path/to/database.sqlite").path()],
            Driver::DuckDb => vec![spec(File, "File", "/path/to/data.duckdb (empty: in memory)").path()],
            Driver::Postgres | Driver::Cockroach | Driver::Greenplum => {
                let mut fields = server("Database", "Database");
                fields.push(spec(Option("sslmode"), "SSL mode", "").choice(PG_SSL));
                fields.push(ca("Optional root certificate (.crt)"));
                fields.push(socket("/tmp or /var/run/postgresql (instead of the host)"));
                fields
            }
            Driver::Vertica => {
                let mut fields = server("Database", "Empty: the one the node serves");
                fields.push(spec(Option("sslmode"), "SSL mode", "").choice(PG_SSL));
                fields
            }
            Driver::Redshift => {
                let mut fields = server("Database", "dev");
                fields[0].placeholder = "name.account.region.redshift-serverless.amazonaws.com";
                fields.push(spec(Option("sslmode"), "SSL mode", "").choice(PG_SSL));
                fields.push(ca("Optional root certificate (.crt)"));
                fields
            }
            Driver::Mysql | Driver::SingleStore => {
                let mut fields = server("Database", "Database");
                fields.push(spec(Option("sslmode"), "SSL mode", "").choice(MYSQL_SSL));
                fields.push(ca("Optional root certificate (.pem)"));
                fields.push(socket("/tmp/mysql.sock (instead of host and port)"));
                fields
            }
            Driver::ClickHouse => {
                let mut fields = server("Database", "default");
                fields.push(spec(Flag("tls"), "Use HTTPS", ""));
                fields
            }
            Driver::Cassandra => {
                let mut fields = server("Keyspace", "Keyspace");
                fields.push(spec(Flag("tls"), "Use TLS", ""));
                fields.push(ca("Optional root certificate (.pem)"));
                fields
            }
            Driver::Redis | Driver::Valkey => {
                let mut fields = server("Database", "0");
                fields.push(spec(Flag("tls"), "Use TLS", ""));
                fields.push(socket("/tmp/redis.sock (instead of host and port)"));
                fields
            }
            Driver::SqlServer => {
                let mut fields = server("Database", "master");
                fields.push(spec(Option("encrypt"), "Encryption", "").choice(ENCRYPT));
                fields.push(spec(Flag("trust_cert"), "Trust server certificate", ""));
                fields
            }
            Driver::Oracle => {
                let mut fields = server("Service name", "FREEPDB1, ORCLPDB1, …");
                fields.push(
                    spec(Option("client_lib"), "Instant Client", "Folder with libclntsh (empty: system default)")
                        .folder()
                        .advanced(),
                );
                fields
            }
            Driver::Mongo => {
                let mut fields = server("Database", "Database");
                fields.push(spec(Option("uri"), "URI", "mongodb+srv://… (overrides the fields above)"));
                fields.push(spec(Flag("tls"), "Use TLS", ""));
                fields.push(spec(Option("auth_source"), "Auth database", "admin").advanced());
                fields.push(ca("Optional root certificate (.pem)"));
                fields
            }
            Driver::BigQuery => vec![
                spec(Option("project"), "Project", "my-gcp-project"),
                spec(Database, "Dataset", "Default dataset (optional)"),
                spec(Option("location"), "Location", "US, EU, … (optional)"),
                spec(File, "Key file", "Service account JSON (empty: gcloud login)").path(),
            ],
            Driver::Snowflake => vec![
                spec(Host, "Account", "orgname-account or xy12345.us-east-1"),
                spec(User, "User", ""),
                spec(Password, "Token", "Programmatic access token or OAuth token"),
                spec(Option("warehouse"), "Warehouse", "Optional"),
                spec(Option("role"), "Role", "Optional"),
                spec(Database, "Database", "Optional"),
                spec(Option("schema"), "Schema", "Optional"),
            ],
            Driver::D1 => vec![
                spec(Option("account_id"), "Account ID", "Cloudflare account ID"),
                spec(Database, "Database ID", "D1 database UUID"),
                spec(Password, "API token", "Token with D1 read/write permission"),
            ],
            Driver::Elasticsearch => vec![
                spec(Host, "Host", "127.0.0.1 or https://… (Elastic Cloud)"),
                spec(Port, "Port", ""),
                spec(User, "User", "elastic (empty: an API key below)"),
                spec(Password, "Password", "Password, or an API key"),
                spec(Flag("tls"), "Use HTTPS", ""),
                ca("Optional CA certificate (.crt), such as http_ca.crt"),
                spec(Flag("trust_cert"), "Trust server certificate", "").advanced(),
            ],
            Driver::DynamoDb => vec![
                spec(Option("region"), "Region", "us-east-1 (empty: the profile's)"),
                spec(User, "Access key ID", "Empty: a profile in ~/.aws, or the environment"),
                spec(Password, "Secret key", ""),
                spec(Option("profile"), "Profile", "default"),
                spec(Option("endpoint"), "Endpoint", "http://localhost:8000 for DynamoDB Local").advanced(),
            ],
            Driver::Athena => vec![
                spec(Option("region"), "Region", "us-east-1 (empty: the profile's)"),
                spec(User, "Access key ID", "Empty: a profile in ~/.aws, or the environment"),
                spec(Password, "Secret key", ""),
                spec(Option("profile"), "Profile", "default"),
                spec(Database, "Database", "default"),
                spec(Option("workgroup"), "Workgroup", "primary"),
                spec(Option("output_location"), "Results in", "s3://bucket/path/ (empty: the workgroup's)"),
                spec(Option("catalog"), "Catalog", "AwsDataCatalog").advanced(),
                spec(Option("endpoint"), "Endpoint", "A VPC endpoint's URL").advanced(),
            ],
            Driver::InfluxDb => vec![
                spec(Host, "Host", "127.0.0.1 or https://…"),
                spec(Port, "Port", ""),
                spec(Password, "Token", "apiv3_… (empty: none)"),
                spec(Database, "Database", "The first one when empty"),
                spec(Flag("tls"), "Use HTTPS", ""),
            ],
            Driver::Libsql => vec![
                spec(Host, "URL", "libsql://db-org.turso.io or http://127.0.0.1:8080"),
                spec(Password, "Auth token", "From `turso db tokens create` (empty: none)"),
            ],
        }
    }
}

/// The environment a connection points at. TablePlus colours the window by
/// it, and production connections ask before writing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Tag {
    #[default]
    None,
    Local,
    Development,
    Testing,
    Staging,
    Production,
}

impl Tag {
    pub const ALL: [Tag; 6] = [
        Tag::None,
        Tag::Local,
        Tag::Development,
        Tag::Testing,
        Tag::Staging,
        Tag::Production,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tag::None => "None",
            Tag::Local => "Local",
            Tag::Development => "Development",
            Tag::Testing => "Testing",
            Tag::Staging => "Staging",
            Tag::Production => "Production",
        }
    }

    /// Whether writes should be confirmed before they run.
    pub fn is_guarded(self) -> bool {
        self == Tag::Production
    }
}

/// An SSH server to tunnel the database connection through.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshConfig {
    pub host: String,
    #[serde(default)]
    pub port: u16,
    pub user: String,
    /// Private key file; empty means the SSH agent and default keys.
    #[serde(default)]
    pub key_path: String,
    /// Password, or the key's passphrase. Kept in the keychain by
    /// `tm-store`, never in the JSON file.
    #[serde(default, skip_serializing)]
    pub password: String,
}

/// A saved connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: u64,
    pub name: String,
    pub driver: Driver,
    #[serde(default)]
    pub tag: Tag,
    #[serde(default)]
    pub group: String,
    /// SQLite: the database file.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    /// Kept in the system keychain by `tm-store`; empty in the JSON file.
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub ssh: Option<SshConfig>,
    /// Engine-specific settings (see [`Driver::fields`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
}

impl ConnectionConfig {
    pub fn new(driver: Driver) -> Self {
        Self {
            driver,
            host: if driver.is_file_based() || driver.is_cloud_api() {
                String::new()
            } else {
                "127.0.0.1".into()
            },
            port: driver.default_port(),
            user: driver.default_user().into(),
            ..Default::default()
        }
    }

    /// An engine-specific setting, or "".
    pub fn option(&self, key: &str) -> &str {
        self.options.get(key).map(String::as_str).unwrap_or("")
    }

    pub fn flag(&self, key: &str) -> bool {
        self.option(key) == "true"
    }

    /// The connection pointed at another database from
    /// [`Database::databases`](crate::Database::databases): the database, or
    /// the schema on Oracle (one service, many schemas) and Snowflake.
    pub fn with_database(&self, name: &str) -> Self {
        let mut config = self.clone();
        match self.driver {
            Driver::Oracle => {
                config.options.insert("schema".into(), name.into());
            }
            Driver::Snowflake => {
                config.database = name.into();
                config.options.remove("schema");
            }
            Driver::Mongo if !self.option("uri").is_empty() => {
                // The URI's path names the database; the field overrides it.
                config.database = name.into();
            }
            _ => config.database = name.into(),
        }
        config
    }

    /// The database [`with_database`](Self::with_database) would change.
    pub fn current_database(&self) -> &str {
        match self.driver {
            Driver::Oracle => self.option("schema"),
            _ => &self.database,
        }
    }

    /// The host or file, as shown under the connection's name.
    pub fn subtitle(&self) -> String {
        match self.driver {
            Driver::Sqlite => return self.path.clone(),
            Driver::DuckDb if self.path.is_empty() => return "in memory".into(),
            Driver::DuckDb => return self.path.clone(),
            Driver::BigQuery => {
                let mut text = self.option("project").to_string();
                if !self.database.is_empty() {
                    text.push('.');
                    text.push_str(&self.database);
                }
                return text;
            }
            Driver::Snowflake => {
                return format!("{}@{}/{}", self.user, self.host, self.database);
            }
            Driver::D1 => return format!("D1 {}", self.database),
            Driver::Libsql => return self.host.clone(),
            Driver::DynamoDb => return aws_place(self),
            Driver::Athena => {
                let database = if self.database.is_empty() { "default" } else { &self.database };
                return format!("{database} in {}", aws_place(self));
            }
            Driver::Mongo if !self.option("uri").is_empty() => {
                return split_uri_credentials(self.option("uri")).0;
            }
            _ => {}
        }
        let mut text = format!("{}@{}:{}", self.user, self.host, self.port);
        if !self.database.is_empty() {
            text.push('/');
            text.push_str(&self.database);
        }
        if let Some(ssh) = &self.ssh {
            text.push_str(&format!(" via {}", ssh.host));
        }
        text
    }

    /// Move a user and password written into the `uri` option into `user` and
    /// `password`, so the password goes to the keychain rather than the
    /// connections file. Drivers put them back when they connect.
    pub fn secure_uri(&mut self) {
        let Some(uri) = self.options.get("uri").filter(|u| !u.is_empty()) else {
            return;
        };
        let (bare, credentials) = split_uri_credentials(uri);
        if let Some(credentials) = credentials {
            let (user, password) = credentials.split_once(':').unwrap_or((&credentials, ""));
            self.user = percent_decode(user);
            if !password.is_empty() {
                self.password = percent_decode(password);
            }
            self.options.insert("uri".into(), bare);
        }
    }

    /// Parse a connection URL such as `postgres://user:pass@host:5432/db`,
    /// `mysql://root@localhost/app` or `sqlite:///path/to/file.db`.
    pub fn from_url(url: &str) -> Option<Self> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        let driver = match scheme.as_str() {
            "postgres" | "postgresql" if is_redshift_host(rest) => Driver::Redshift,
            "postgres" | "postgresql" => Driver::Postgres,
            "cockroachdb" | "cockroach" | "crdb" => Driver::Cockroach,
            "redshift" | "jdbc:redshift" => Driver::Redshift,
            "greenplum" | "cloudberry" => Driver::Greenplum,
            "vertica" => Driver::Vertica,
            "mysql" | "mariadb" => Driver::Mysql,
            "singlestore" | "memsql" => Driver::SingleStore,
            "libsql" => Driver::Libsql,
            "elasticsearch" | "opensearch" | "es" => Driver::Elasticsearch,
            "influxdb" | "influx" | "influxdb3" => Driver::InfluxDb,
            "sqlite" | "sqlite3" | "file" => Driver::Sqlite,
            "duckdb" => Driver::DuckDb,
            "clickhouse" | "clickhouses" => Driver::ClickHouse,
            "cassandra" | "scylla" => Driver::Cassandra,
            "redis" | "rediss" => Driver::Redis,
            "valkey" | "valkeys" => Driver::Valkey,
            "mongodb" | "mongodb+srv" => Driver::Mongo,
            "sqlserver" | "mssql" => Driver::SqlServer,
            "oracle" => Driver::Oracle,
            _ => return None,
        };
        let mut config = ConnectionConfig::new(driver);
        if driver.is_file_based() {
            config.path = percent_decode(rest);
            config.name = config
                .path
                .rsplit('/')
                .next()
                .unwrap_or(driver.label())
                .to_string();
            return Some(config);
        }
        if driver == Driver::Libsql {
            // The URL is the address; a token in it goes to the keychain.
            let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
            let address = address.trim_end_matches('/');
            config.host = format!("libsql://{address}");
            config.name = address.split(['.', ':']).next().unwrap_or(address).to_string();
            let token = query.split('&').find_map(|pair| pair.strip_prefix("authToken="));
            config.password = token.map(percent_decode).unwrap_or_default();
            return Some(config);
        }
        if matches!(scheme.as_str(), "rediss" | "valkeys" | "clickhouses") {
            config.options.insert("tls".into(), "true".into());
        }
        if driver == Driver::Mongo {
            // Keep the whole URI: SRV records and options matter to Mongo.
            config.options.insert("uri".into(), url.trim().to_string());
            config.secure_uri();
        }
        // `?sslmode=require` and friends.
        if let Some((_, query)) = rest.split_once('?') {
            for pair in query.split('&') {
                let Some((key, value)) = pair.split_once('=') else {
                    continue;
                };
                let value = percent_decode(value);
                let on = matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "1");
                match key.to_ascii_lowercase().as_str() {
                    "sslmode" | "sslrootcert" => {
                        config.options.insert(key.to_ascii_lowercase(), value);
                    }
                    // SQL Server's spellings, as in its connection strings.
                    "trust_cert" | "trustservercertificate" if on => {
                        config.options.insert("trust_cert".into(), "true".into());
                    }
                    "encrypt" => {
                        let mode = match value.to_ascii_lowercase().as_str() {
                            "true" | "yes" | "mandatory" | "required" => "required",
                            "false" | "no" | "optional" | "off" => "off",
                            _ => "on",
                        };
                        config.options.insert("encrypt".into(), mode.into());
                    }
                    "authsource" => {
                        config.options.insert("auth_source".into(), value);
                    }
                    _ => {}
                }
            }
        }

        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
        let (credentials, host_port) = match authority.rsplit_once('@') {
            Some((credentials, host)) => (Some(credentials), host),
            None => (None, authority),
        };
        if let Some(credentials) = credentials {
            let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
            config.user = percent_decode(user);
            config.password = percent_decode(password);
        }
        // A bare IPv6 address has colons of its own; it needs brackets for a port.
        let (host, port) = match host_port.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') || host.ends_with(']') => {
                (host, port.parse().ok()?)
            }
            _ => (host_port, driver.default_port()),
        };
        config.host = host.trim_matches(['[', ']']).to_string();
        config.port = port;
        config.database = percent_decode(database);
        config.name = if config.database.is_empty() {
            config.host.clone()
        } else {
            format!("{}@{}", config.database, config.host)
        };
        Some(config)
    }
}

/// Whether a URL's `user@host:port/db` names a Redshift endpoint, which
/// `postgres://` URLs from the AWS console do.
fn is_redshift_host(rest: &str) -> bool {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host).to_ascii_lowercase();
    host.ends_with(".redshift.amazonaws.com") || host.ends_with(".redshift-serverless.amazonaws.com")
}

/// Where an AWS connection goes, its endpoint or region, and the profile
/// it signs in with when it's given no key.
fn aws_place(config: &ConnectionConfig) -> String {
    let place = [config.option("endpoint"), config.option("region")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or(config.driver.label());
    match config.user.is_empty() {
        true => format!("{place}, profile {}", Some(config.option("profile")).filter(|p| !p.is_empty()).unwrap_or("default")),
        false => place.to_string(),
    }
}

/// `scheme://user:pw@hosts/db?x` → (`scheme://hosts/db?x`, `Some("user:pw")`).
pub fn split_uri_credentials(uri: &str) -> (String, Option<String>) {
    let Some(scheme_end) = uri.find("://").map(|i| i + 3) else {
        return (uri.to_string(), None);
    };
    let authority_end = uri[scheme_end..]
        .find(['/', '?', '#'])
        .map(|i| scheme_end + i)
        .unwrap_or(uri.len());
    match uri[scheme_end..authority_end].rfind('@') {
        Some(at) => (
            format!("{}{}", &uri[..scheme_end], &uri[scheme_end + at + 1..]),
            Some(uri[scheme_end..scheme_end + at].to_string()),
        ),
        None => (uri.to_string(), None),
    }
}

fn percent_decode(text: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        (byte as char).to_digit(16).map(|d| d as u8)
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| Some(hex(bytes[i + 1])? << 4 | hex(bytes[i + 2])?))
            .flatten();
        match decoded {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_postgres_url() {
        let config = ConnectionConfig::from_url("postgres://me:p%40ss@db.example.com:6543/app?sslmode=require").unwrap();
        assert_eq!(config.driver, Driver::Postgres);
        assert_eq!(config.user, "me");
        assert_eq!(config.password, "p@ss");
        assert_eq!(config.host, "db.example.com");
        assert_eq!(config.port, 6543);
        assert_eq!(config.database, "app");
        assert_eq!(config.name, "app@db.example.com");
    }

    #[test]
    fn parses_mysql_url_with_default_port() {
        let config = ConnectionConfig::from_url("mysql://root@localhost/shop").unwrap();
        assert_eq!(config.driver, Driver::Mysql);
        assert_eq!(config.port, 3306);
        assert_eq!(config.password, "");
        assert_eq!(config.database, "shop");
    }

    #[test]
    fn parses_sqlite_url() {
        let config = ConnectionConfig::from_url("sqlite:///tmp/my%20db.sqlite").unwrap();
        assert_eq!(config.driver, Driver::Sqlite);
        assert_eq!(config.path, "/tmp/my db.sqlite");
        assert_eq!(config.name, "my db.sqlite");
    }

    #[test]
    fn leaves_broken_escapes_alone() {
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("caf%C3%A9"), "café");
    }

    #[test]
    fn rejects_unknown_schemes() {
        assert!(ConnectionConfig::from_url("ftp://localhost").is_none());
        assert!(ConnectionConfig::from_url("not a url").is_none());
    }

    #[test]
    fn reads_sql_server_connection_options() {
        let config =
            ConnectionConfig::from_url("sqlserver://sa:pw@db:1433/app?TrustServerCertificate=true&encrypt=false").unwrap();
        assert!(config.flag("trust_cert"));
        assert_eq!(config.option("encrypt"), "off");
        let config = ConnectionConfig::from_url("mssql://sa@db/app?trustServerCertificate=false").unwrap();
        assert!(!config.flag("trust_cert"));
    }

    #[test]
    fn parses_urls_of_other_engines() {
        let redis = ConnectionConfig::from_url("rediss://:secret@cache.example.com/2").unwrap();
        assert_eq!(redis.driver, Driver::Redis);
        assert_eq!((redis.port, redis.password.as_str(), redis.database.as_str()), (6379, "secret", "2"));
        assert!(redis.flag("tls"));

        let crdb = ConnectionConfig::from_url("cockroachdb://root@localhost/defaultdb?sslmode=disable").unwrap();
        assert_eq!((crdb.driver, crdb.port), (Driver::Cockroach, 26257));
        assert_eq!(crdb.option("sslmode"), "disable");

        let mongo = ConnectionConfig::from_url("mongodb+srv://me:p%40ss@cluster0.abc.mongodb.net/app").unwrap();
        assert_eq!(mongo.driver, Driver::Mongo);
        assert_eq!(mongo.subtitle(), "mongodb+srv://cluster0.abc.mongodb.net/app");
        // The password goes to `password` (the keychain), not the saved URI.
        assert_eq!(mongo.option("uri"), "mongodb+srv://cluster0.abc.mongodb.net/app");
        assert_eq!((mongo.user.as_str(), mongo.password.as_str()), ("me", "p@ss"));
        assert!(!serde_json::to_string(&mongo).unwrap().contains("p%40ss"));

        let duck = ConnectionConfig::from_url("duckdb:///data/x.duckdb").unwrap();
        assert_eq!((duck.driver, duck.path.as_str()), (Driver::DuckDb, "/data/x.duckdb"));

        let ch = ConnectionConfig::from_url("clickhouse://default@localhost/logs").unwrap();
        assert_eq!((ch.port, ch.database.as_str()), (8123, "logs"));
    }

    #[test]
    fn engines_on_another_ones_protocol_have_their_own_urls() {
        let console = "postgres://awsuser:pw@wg.123456789012.us-east-1.redshift-serverless.amazonaws.com:5439/dev";
        let redshift = ConnectionConfig::from_url(console).unwrap();
        assert_eq!((redshift.driver, redshift.port, redshift.database.as_str()), (Driver::Redshift, 5439, "dev"));
        let redshift = ConnectionConfig::from_url("redshift://awsuser@examplecluster.abc.us-west-2.redshift.amazonaws.com/dev").unwrap();
        assert_eq!((redshift.driver, redshift.port), (Driver::Redshift, 5439));
        let plain = ConnectionConfig::from_url("postgres://me@redshift.example.com/app").unwrap();
        assert_eq!(plain.driver, Driver::Postgres);

        let gp = ConnectionConfig::from_url("greenplum://gpadmin@mdw/warehouse").unwrap();
        assert_eq!((gp.driver, gp.port, gp.driver.dialect()), (Driver::Greenplum, 5432, Dialect::Postgres));
        let turso = ConnectionConfig::from_url("libsql://shop-acme.turso.io?authToken=ey.J9").unwrap();
        assert_eq!((turso.driver, turso.host.as_str(), turso.name.as_str()), (Driver::Libsql, "libsql://shop-acme.turso.io", "shop-acme"));
        assert_eq!((turso.password.as_str(), turso.subtitle()), ("ey.J9", "libsql://shop-acme.turso.io".to_string()));

        let s2 = ConnectionConfig::from_url("singlestore://admin:pw@svc-1.aws-virginia-6.svc.singlestore.com/db").unwrap();
        assert_eq!((s2.driver, s2.port, s2.driver.dialect()), (Driver::SingleStore, 3306, Dialect::Mysql));
    }

    #[test]
    fn every_driver_has_a_form() {
        for driver in Driver::ALL {
            assert!(!driver.fields().is_empty(), "{driver:?}");
            // Round-trips through JSON by name.
            let json = serde_json::to_string(&driver).unwrap();
            assert_eq!(serde_json::from_str::<Driver>(&json).unwrap(), driver);
        }
    }

    #[test]
    fn a_choice_reads_as_its_engine_does() {
        let field = |driver: Driver, key| driver.fields().into_iter().find(|s| s.field == Field::Option(key)).unwrap();
        let safe = field(Driver::Postgres, "safe_mode");
        assert_eq!(safe.choice_of(""), Some(0));
        assert_eq!(safe.choice_of(" Password-Writes "), safe.choice_of("password writes"));
        assert_eq!(safe.choice_of("read_only").map(|ix| crate::SafeMode::CHOICES[ix].0), Some("read only"));
        let ssl = field(Driver::Postgres, "sslmode");
        assert_eq!((ssl.choice_of(""), ssl.choice_of("prefer")), (Some(0), Some(0)));
        assert_eq!(ssl.choice_of("REQUIRE"), Some(1));
        // A value the menu doesn't name (the engine may still take it).
        assert_eq!(ssl.choice_of("verify-full"), None);
        assert_eq!(field(Driver::Mysql, "socket").choice_of("x"), None);
    }

    #[test]
    fn old_files_without_new_fields_still_load() {
        let json = r#"{"id":1,"name":"x","driver":"Sqlite","path":"/a.db"}"#;
        let config: ConnectionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.tag, Tag::None);
        assert_eq!(config.ssh, None);
    }
}
