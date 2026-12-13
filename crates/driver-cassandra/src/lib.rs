//! Cassandra and ScyllaDB driver (CQL).
//!
//! Tables come from `system_schema`. CQL has no OFFSET, so pages read
//! `LIMIT offset + limit` rows and skip the first `offset`. Grid edits commit
//! as one logged BATCH, which Cassandra applies all or nothing.

use std::{
    net::{SocketAddr, ToSocketAddrs as _},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use futures::StreamExt as _;
use scylla::{
    client::{session::Session, session_builder::SessionBuilder},
    errors::TranslationError,
    policies::address_translator::{AddressTranslator, UntranslatedPeer},
    value::{CqlValue, Row},
};
use tm_core::{
    ColumnInfo, ConnectionConfig, Database, Dialect, IndexInfo, ObjectInfo, ObjectKind, QueryResult, TableInfo,
    TableKind, TableStats, TriggerInfo, Value,
};
use tokio::runtime::Runtime;

/// Rows a statement returns at most when it sets no LIMIT of its own.
const MAX_ROWS: usize = 5000;
const PAGE_SIZE: i32 = 1000;

const SYSTEM_KEYSPACES: &str = "'system', 'system_auth', 'system_schema', 'system_distributed', \
    'system_traces', 'system_virtual_schema', 'system_views', 'system_distributed_everywhere', \
    'system_replicated_keys'";

/// Sends every node's traffic to the one address we can reach.
///
/// Nodes advertise their own addresses, which from here are often
/// unreachable: a container's internal IP behind a mapped port, or a server
/// behind an SSH tunnel. When the configured host is a loopback address the
/// cluster is only reachable through it, so every node maps to it.
struct ContactPointOnly(SocketAddr);

#[async_trait::async_trait]
impl AddressTranslator for ContactPointOnly {
    async fn translate_address(&self, _: &UntranslatedPeer) -> Result<SocketAddr, TranslationError> {
        Ok(self.0)
    }
}

/// TLS trusting `ca_file` when given, otherwise the system's certificates.
fn tls(ca_file: &str) -> Result<Arc<rustls::ClientConfig>> {
    use rustls_pki_types::{CertificateDer, pem::PemObject as _};
    let mut roots = rustls::RootCertStore::empty();
    if ca_file.trim().is_empty() {
        for cert in rustls_native_certs::load_native_certs().certs {
            roots.add(cert).ok();
        }
    } else {
        for cert in CertificateDer::pem_file_iter(ca_file.trim()).with_context(|| format!("reading {ca_file}"))? {
            roots.add(cert.with_context(|| format!("reading {ca_file}"))?)?;
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub struct Cassandra {
    runtime: Runtime,
    session: Session,
    keyspace: String,
}

impl Cassandra {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let host = if config.host.is_empty() { "127.0.0.1" } else { &config.host };
        let port = if config.port == 0 { 9042 } else { config.port };
        let mut builder = SessionBuilder::new()
            .known_node(format!("{host}:{port}"))
            .connection_timeout(Duration::from_secs(10));
        if is_loopback(host)
            && let Some(addr) = (host, port).to_socket_addrs()?.next()
        {
            builder = builder.address_translator(Arc::new(ContactPointOnly(addr)));
        }
        if !config.user.is_empty() {
            builder = builder.user(&config.user, &config.password);
        }
        if config.flag("tls") {
            builder = builder.tls_context(Some(tls(config.option("sslrootcert"))?));
        }
        let session = runtime.block_on(builder.build()).context("connecting")?;
        let keyspace = config.database.trim().to_string();
        if !keyspace.is_empty() {
            runtime
                .block_on(session.use_keyspace(&keyspace, false))
                .with_context(|| format!("using keyspace {keyspace}"))?;
        }
        Ok(Self {
            runtime,
            session,
            keyspace: keyspace.to_lowercase(),
        })
    }

    /// Run one statement, reading at most `max_rows` rows.
    fn query(&self, cql: &str, max_rows: usize) -> Result<QueryResult> {
        let started = Instant::now();
        let first = cql.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
        let mut result = self.runtime.block_on(async {
            if first == "SELECT" {
                let statement = scylla::statement::Statement::new(cql).with_page_size(PAGE_SIZE);
                let pager = self.session.query_iter(statement, ()).await?;
                let columns: Vec<String> = pager.column_specs().iter().map(|c| c.name().to_string()).collect();
                let mut stream = pager.rows_stream::<Row>()?;
                let mut rows = Vec::new();
                while rows.len() < max_rows
                    && let Some(row) = stream.next().await
                {
                    rows.push(row_values(row?));
                }
                // The column list arrives with the first page; read it again
                // for empty results.
                let columns = if columns.is_empty() {
                    stream.column_specs().iter().map(|c| c.name().to_string()).collect()
                } else {
                    columns
                };
                anyhow::Ok(QueryResult {
                    columns,
                    rows,
                    ..Default::default()
                })
            } else {
                let response = self.session.query_unpaged(cql, ()).await?;
                if !response.is_rows() {
                    return anyhow::Ok(QueryResult {
                        affected: Some(0),
                        ..Default::default()
                    });
                }
                let rows = response.into_rows_result()?;
                let columns = rows.column_specs().iter().map(|c| c.name().to_string()).collect();
                let rows = rows
                    .rows::<Row>()?
                    .take(max_rows)
                    .map(|row| Ok(row_values(row?)))
                    .collect::<Result<Vec<_>>>()?;
                anyhow::Ok(QueryResult {
                    columns,
                    rows,
                    ..Default::default()
                })
            }
        })?;
        result.elapsed = started.elapsed();
        Ok(result)
    }

    fn strings(&self, cql: &str) -> Result<Vec<Vec<String>>> {
        Ok(self
            .query(cql, usize::MAX)?
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|v| if v.is_null() { String::new() } else { v.to_string() })
                    .collect()
            })
            .collect())
    }

    fn keyspace_of(&self, table: &TableInfo) -> String {
        Dialect::Cassandra.quote_str(table.schema.as_deref().unwrap_or(&self.keyspace))
    }

    /// Columns with their kind (`partition_key`, `clustering`, `regular`,
    /// `static`) and clustering order, in primary-key order.
    fn schema_columns(&self, table: &TableInfo) -> Result<Vec<SchemaColumn>> {
        let mut columns: Vec<SchemaColumn> = self
            .strings(&format!(
                "SELECT column_name, type, kind, position, clustering_order FROM system_schema.columns \
                 WHERE keyspace_name = {} AND table_name = {}",
                self.keyspace_of(table),
                Dialect::Cassandra.quote_str(&table.name)
            ))?
            .into_iter()
            .map(|row| SchemaColumn {
                name: row[0].clone(),
                data_type: row[1].clone(),
                rank: match row[2].as_str() {
                    "partition_key" => 0,
                    "clustering" => 1,
                    "static" => 2,
                    _ => 3,
                },
                position: row[3].parse().unwrap_or(0),
                descending: row[4] == "desc",
            })
            .collect();
        columns.sort_by(|a, b| (a.rank, a.position, &a.name).cmp(&(b.rank, b.position, &b.name)));
        Ok(columns)
    }
}

struct SchemaColumn {
    name: String,
    data_type: String,
    /// 0 partition key, 1 clustering, 2 static, 3 regular.
    rank: u8,
    position: i64,
    descending: bool,
}

fn row_values(row: Row) -> Vec<Value> {
    row.columns
        .into_iter()
        .map(|v| v.map(|v| cql_value(&v)).unwrap_or(Value::Null))
        .collect()
}

fn cql_value(value: &CqlValue) -> Value {
    match value {
        CqlValue::Ascii(s) | CqlValue::Text(s) => Value::Text(s.clone()),
        CqlValue::Boolean(b) => Value::Bool(*b),
        CqlValue::Blob(b) => Value::Blob(b.clone()),
        CqlValue::Counter(c) => Value::Int(c.0),
        CqlValue::Double(f) => Value::Float(*f),
        CqlValue::Float(f) => Value::Float(*f as f64),
        CqlValue::Int(n) => Value::Int(*n as i64),
        CqlValue::BigInt(n) => Value::Int(*n),
        CqlValue::SmallInt(n) => Value::Int(*n as i64),
        CqlValue::TinyInt(n) => Value::Int(*n as i64),
        CqlValue::Empty => Value::Null,
        CqlValue::Timestamp(ms) => Value::Text(timestamp(ms.0)),
        CqlValue::Date(days) => Value::Text(tm_core::time::date(days.0 as i64 - (1 << 31))),
        CqlValue::Decimal(d) => {
            let (bytes, scale) = d.as_signed_be_bytes_slice_and_exponent();
            Value::Text(decimal(bytes, scale))
        }
        // Collections, UUIDs, durations…: their CQL form.
        other => Value::Text(other.to_string()),
    }
}

/// A name as `cqlsh DESCRIBE` writes it: bare when it can be, quoted when
/// it has capitals or odd characters or is a reserved word.
fn ident(name: &str) -> String {
    const RESERVED: &[&str] = &[
        "add", "allow", "alter", "and", "apply", "asc", "authorize", "batch", "begin", "by", "columnfamily",
        "create", "delete", "desc", "describe", "drop", "entries", "execute", "from", "full", "grant", "if",
        "in", "index", "infinity", "insert", "into", "keyspace", "limit", "modify", "nan", "norecursive",
        "not", "null", "of", "on", "or", "order", "primary", "rename", "replace", "revoke", "schema",
        "select", "set", "table", "to", "token", "truncate", "unlogged", "update", "use", "using", "view",
        "where", "with",
    ];
    let plain = name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain && !RESERVED.contains(&name) {
        name.to_string()
    } else {
        Dialect::Cassandra.quote_ident(name)
    }
}

/// The value of `key` in a map's CQL text, `{'target': 'email'}`: the next
/// quoted string after the quoted key.
/// `['a', 'b']` (a CQL list as text) → `a`, `b`.
fn list_items(text: &str) -> Vec<String> {
    let inner = text.trim().trim_start_matches('[').trim_end_matches(']').trim();
    if inner.is_empty() {
        return vec![];
    }
    inner.split(',').map(|item| item.trim().trim_matches('\'').to_string()).collect()
}

fn map_entry(map: &str, key: &str) -> Option<String> {
    let after = &map[map.find(&format!("'{key}'"))? + key.len() + 2..];
    let start = after.find('\'')? + 1;
    let end = start + after[start..].find('\'')?;
    Some(after[start..end].to_string())
}

/// Milliseconds since the epoch → `YYYY-MM-DD HH:MM:SS.mmmZ`.
fn timestamp(ms: i64) -> String {
    let nanos = (ms.rem_euclid(1000) * 1_000_000) as u32;
    format!("{}Z", tm_core::time::timestamp(ms.div_euclid(1000), nanos, 3))
}

/// A two's-complement big-endian integer and a scale → decimal text.
fn decimal(bytes: &[u8], scale: i32) -> String {
    if bytes.len() > 16 {
        return format!("<{}-byte decimal>", bytes.len());
    }
    let mut n: i128 = if bytes.first().is_some_and(|b| b & 0x80 != 0) { -1 } else { 0 };
    for b in bytes {
        n = (n << 8) | *b as i128;
    }
    let digits = n.unsigned_abs().to_string();
    let sign = if n < 0 { "-" } else { "" };
    if scale <= 0 {
        return format!("{sign}{digits}{}", "0".repeat(scale.unsigned_abs() as usize));
    }
    let scale = scale as usize;
    let digits = format!("{digits:0>width$}", width = scale + 1);
    let (int, frac) = digits.split_at(digits.len() - scale);
    format!("{sign}{int}.{frac}")
}

impl Database for Cassandra {
    fn dialect(&self) -> Dialect {
        Dialect::Cassandra
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let filter = format!("keyspace_name NOT IN ({SYSTEM_KEYSPACES})");
        // `NOT IN` needs ALLOW FILTERING on system_schema.
        let mut tables: Vec<(String, String, TableKind)> = self
            .strings(&format!("SELECT keyspace_name, table_name FROM system_schema.tables"))?
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone(), TableKind::Table))
            .chain(
                self.strings("SELECT keyspace_name, view_name FROM system_schema.views")?
                    .into_iter()
                    .map(|r| (r[0].clone(), r[1].clone(), TableKind::View)),
            )
            .filter(|(ks, ..)| !filter.contains(&format!("'{ks}'")))
            .collect();
        tables.sort_by(|a, b| {
            (a.0 != self.keyspace, &a.0, a.2 == TableKind::View, &a.1)
                .cmp(&(b.0 != self.keyspace, &b.0, b.2 == TableKind::View, &b.1))
        });
        Ok(tables
            .into_iter()
            .map(|(ks, name, kind)| TableInfo {
                schema: (ks != self.keyspace).then_some(ks),
                name,
                kind,
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        Ok(self
            .schema_columns(table)?
            .into_iter()
            .map(|c| ColumnInfo {
                primary_key: c.rank < 2,
                nullable: c.rank >= 2,
                name: c.name,
                data_type: c.data_type,
                default: None,
                comment: None,
                ..Default::default()
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let columns = self.schema_columns(table)?;
        let partition: Vec<String> = columns.iter().filter(|c| c.rank == 0).map(|c| c.name.clone()).collect();
        let clustering: Vec<String> = columns
            .iter()
            .filter(|c| c.rank == 1)
            .map(|c| if c.descending { format!("{} DESC", c.name) } else { c.name.clone() })
            .collect();
        let mut indexes = vec![IndexInfo {
            name: "PRIMARY KEY".into(),
            columns: partition.iter().chain(&clustering).cloned().collect(),
            unique: true,
            primary: true,
            ..Default::default()
        }];
        if !clustering.is_empty() {
            indexes.push(IndexInfo {
                name: "partition key".into(),
                columns: partition,
                unique: false,
                primary: false,
                ..Default::default()
            });
        }
        indexes.extend(
            self.strings(&format!(
                "SELECT index_name, kind, options FROM system_schema.indexes \
                 WHERE keyspace_name = {} AND table_name = {}",
                self.keyspace_of(table),
                Dialect::Cassandra.quote_str(&table.name)
            ))?
            .into_iter()
            .map(|row| {
                // options is a map such as {'target': 'email'}.
                let target = map_entry(&row[2], "target").unwrap_or_default();
                IndexInfo {
                    name: format!("{} ({})", row[0], row[1].to_lowercase()),
                    columns: vec![target],
                    unique: false,
                    primary: false,
                    ..Default::default()
                }
            }),
        );
        Ok(indexes)
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let columns = self.schema_columns(table)?;
        if columns.is_empty() {
            return Ok(None);
        }
        let table_name = match &table.schema {
            Some(ks) => format!("{}.{}", ident(ks), ident(&table.name)),
            None => ident(&table.name),
        };
        let mut ddl = format!("CREATE TABLE {table_name} (\n");
        for c in &columns {
            let fixed = if c.rank == 2 { " static" } else { "" };
            ddl.push_str(&format!("    {} {}{fixed},\n", ident(&c.name), c.data_type));
        }
        let names = |rank: u8| -> Vec<String> {
            columns.iter().filter(|c| c.rank == rank).map(|c| ident(&c.name)).collect()
        };
        let (partition, clustering) = (names(0), names(1));
        let partition = if partition.len() == 1 {
            partition[0].clone()
        } else {
            format!("({})", partition.join(", "))
        };
        let key = std::iter::once(partition).chain(clustering.iter().cloned()).collect::<Vec<_>>();
        ddl.push_str(&format!("    PRIMARY KEY ({})\n)", key.join(", ")));
        if !clustering.is_empty() {
            let order: Vec<String> = columns
                .iter()
                .filter(|c| c.rank == 1)
                .map(|c| format!("{} {}", ident(&c.name), if c.descending { "DESC" } else { "ASC" }))
                .collect();
            ddl.push_str(&format!(" WITH CLUSTERING ORDER BY ({})", order.join(", ")));
        }
        ddl.push(';');
        Ok(Some(ddl))
    }

    fn databases(&self) -> Result<Vec<String>> {
        Ok(self
            .strings("SELECT keyspace_name FROM system_schema.keyspaces")?
            .into_iter()
            .map(|r| r[0].clone())
            .filter(|name| !name.starts_with("system"))
            .collect())
    }

    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        // ScyllaDB has no triggers table.
        let rows = self
            .strings(&format!(
                "SELECT trigger_name, options FROM system_schema.triggers WHERE keyspace_name = {} AND table_name = {}",
                self.keyspace_of(table),
                Dialect::Cassandra.quote_str(&table.name)
            ))
            .unwrap_or_default();
        Ok(rows
            .into_iter()
            .map(|row| {
                let class = map_entry(&row[1], "class").unwrap_or_default();
                TriggerInfo {
                    definition: Some(format!(
                        "CREATE TRIGGER {} ON {} USING '{class}';",
                        ident(&row[0]),
                        ident(&table.name)
                    )),
                    name: row[0].clone(),
                    timing: format!("class {class}"),
                }
            })
            .collect())
    }

    /// Counting a Cassandra table reads all of it, so only the partition
    /// estimate from `system.size_estimates` is shown.
    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let rows = self
            .strings(&format!(
                "SELECT partitions_count, mean_partition_size FROM system.size_estimates \
                 WHERE keyspace_name = {} AND table_name = {}",
                self.keyspace_of(table),
                Dialect::Cassandra.quote_str(&table.name)
            ))
            .unwrap_or_default();
        let (partitions, bytes) = rows.iter().fold((0u64, 0u64), |(p, b), row| {
            let count: u64 = row[0].parse().unwrap_or(0);
            let mean: u64 = row[1].parse().unwrap_or(0);
            (p + count, b + count * mean)
        });
        Ok(TableStats {
            rows: None,
            estimated: true,
            size_bytes: (bytes > 0).then_some(bytes),
            comment: None,
            extra: vec![("Partitions (estimate)".into(), partitions.to_string())],
            ..Default::default()
        })
    }

    /// User-defined functions of the keyspace.
    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        if self.keyspace.is_empty() {
            return Ok(vec![]);
        }
        Ok(self
            .strings(&format!(
                "SELECT function_name, argument_names, argument_types FROM system_schema.functions WHERE keyspace_name = {}",
                Dialect::Cassandra.quote_str(&self.keyspace)
            ))
            .unwrap_or_default()
            .into_iter()
            .map(|row| {
                let names = list_items(&row[1]);
                let types = list_items(&row[2]);
                let args: Vec<String> = names.iter().zip(&types).map(|(n, t)| format!("{n} {t}")).collect();
                ObjectInfo {
                    schema: None,
                    id: types.join(", "),
                    name: row[0].clone(),
                    kind: ObjectKind::Function,
                    signature: format!("({})", args.join(", ")),
                }
            })
            .collect())
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let rows = self.strings(&format!(
            "SELECT argument_names, argument_types, return_type, language, body, called_on_null_input \
             FROM system_schema.functions WHERE keyspace_name = {} AND function_name = {}",
            Dialect::Cassandra.quote_str(&self.keyspace),
            Dialect::Cassandra.quote_str(&object.name)
        ))?;
        Ok(rows
            .into_iter()
            .find(|row| list_items(&row[1]).join(", ") == object.id)
            .map(|row| {
                let args: Vec<String> = list_items(&row[0])
                    .iter()
                    .zip(list_items(&row[1]))
                    .map(|(n, t)| format!("{n} {t}"))
                    .collect();
                let body_quote = "$".repeat(2);
                format!(
                    "CREATE FUNCTION {}.{}({})\n  {} ON NULL INPUT\n  RETURNS {}\n  LANGUAGE {}\n  AS {body_quote}{}{body_quote};",
                    ident(&self.keyspace),
                    ident(&object.name),
                    args.join(", "),
                    if row[5] == "true" { "CALLED" } else { "RETURNS NULL" },
                    row[2],
                    row[3],
                    row[4]
                )
            }))
    }

    fn execute(&self, cql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut last = QueryResult::default();
        for range in tm_sql::split(cql, Dialect::Cassandra) {
            let result = self.query(&cql[range], MAX_ROWS)?;
            if result.has_rows() || !last.has_rows() {
                last = result;
            }
        }
        last.elapsed = started.elapsed();
        Ok(last)
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        if statements.is_empty() {
            return Ok(0);
        }
        let batch = format!("BEGIN BATCH\n{};\nAPPLY BATCH", statements.join(";\n"));
        self.runtime
            .block_on(self.session.query_unpaged(batch, ()))
            .context("running the batch")?;
        // Cassandra doesn't report rows changed.
        Ok(statements.len() as u64)
    }

    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        let mut cql = format!("SELECT COUNT(*) FROM {}", Dialect::Cassandra.qualified(table));
        if let Some(filter) = filter {
            cql.push_str(&format!(" WHERE {filter} ALLOW FILTERING"));
        }
        match self.query(&cql, 1)?.rows.first().and_then(|r| r.first()) {
            Some(Value::Int(n)) => Ok(*n as u64),
            other => bail!("COUNT returned {other:?}"),
        }
    }

    fn page(
        &self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryResult> {
        let cql = Dialect::Cassandra.select_page(table, filter, order_by, limit, offset);
        let mut result = self.query(&cql, offset + limit)?;
        result.rows.drain(..offset.min(result.rows.len()));
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_dates_and_decimals() {
        assert_eq!(map_entry("{'target':'k'}", "target").as_deref(), Some("k"));
        assert_eq!(map_entry("{'class_name': 'x', 'target': 'values(m)'}", "target").as_deref(), Some("values(m)"));
        assert_eq!((ident("user_id"), ident("Name"), ident("order")), ("user_id".into(), "\"Name\"".into(), "\"order\"".into()));
        assert_eq!(timestamp(1_767_323_045_123), "2026-01-02 03:04:05.123Z");
        assert_eq!(decimal(&[0x04, 0xD2], 2), "12.34");
        assert_eq!(decimal(&[0xFF, 0x85], 3), "-0.123");
        assert_eq!(decimal(&[0x05], -2), "500");
    }

    /// Runs when `TM_TEST_CASSANDRA` holds a URL such as
    /// `cassandra://127.0.0.1:9042/tm_test` (the keyspace is created).
    #[test]
    fn round_trip_against_a_live_server() {
        let Ok(url) = std::env::var("TM_TEST_CASSANDRA") else {
            return;
        };
        let mut config = ConnectionConfig::from_url(&url).unwrap();
        let keyspace = std::mem::take(&mut config.database);
        let setup = Cassandra::connect(&config).unwrap();
        setup
            .execute(&format!(
                "CREATE KEYSPACE IF NOT EXISTS {keyspace} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"
            ))
            .unwrap();
        config.database = keyspace.clone();
        let db = Cassandra::connect(&config).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS events;
             CREATE TABLE events (user_id int, at timestamp, kind text, amount decimal, tags set<text>, born date,
               PRIMARY KEY ((user_id), at)) WITH CLUSTERING ORDER BY (at DESC);
             CREATE INDEX IF NOT EXISTS events_kind ON events (kind);",
        )
        .unwrap();
        let table = TableInfo::new("events");
        db.execute_in_transaction(&[
            "INSERT INTO events (user_id, at, kind, amount, tags, born) VALUES (1, '2026-01-02 03:04:05.123+0000', 'click', 12.34, {'a', 'b'}, '1990-05-06')".into(),
            "INSERT INTO events (user_id, at, kind) VALUES (1, '2026-01-03 00:00:00+0000', 'view')".into(),
            "INSERT INTO events (user_id, at, kind) VALUES (2, '2026-01-01 00:00:00+0000', 'view')".into(),
        ])
        .unwrap();

        let tables = db.tables().unwrap();
        assert!(tables.iter().any(|t| t.name == "events" && t.schema.is_none()));
        assert!(!tables.iter().any(|t| t.schema.as_deref() == Some("system_schema")));
        let columns = db.columns(&table).unwrap();
        assert_eq!(
            columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["user_id", "at", "amount", "born", "kind", "tags"]
        );
        assert!(columns[0].primary_key && columns[1].primary_key && !columns[2].primary_key);
        let indexes = db.indexes(&table).unwrap();
        assert_eq!(indexes[0].columns, vec!["user_id", "at DESC"]);
        assert!(indexes.iter().any(|i| i.name.starts_with("events_kind") && i.columns == ["kind"]));
        let ddl = db.ddl(&table).unwrap().unwrap();
        assert!(ddl.contains("PRIMARY KEY (user_id, at)") && ddl.contains("at DESC"), "{ddl}");

        assert_eq!(db.count(&table, None).unwrap(), 3);
        assert_eq!(db.count(&table, Some("kind = 'view'")).unwrap(), 2);
        let all = db.page(&table, None, None, 10, 0).unwrap();
        let page = db.page(&table, None, None, 1, 1).unwrap();
        assert_eq!(page.rows, all.rows[1..2]);
        let row = all.rows.iter().find(|r| r[4] == Value::from("click")).unwrap();
        assert_eq!(row[1], Value::from("2026-01-02 03:04:05.123Z"));
        assert_eq!(row[2], Value::from("12.34"));
        assert_eq!(row[3], Value::from("1990-05-06"));
        assert_eq!(row[5], Value::from("{'a','b'}"));
        let filtered = db.page(&table, Some("user_id = 1"), None, 10, 0).unwrap();
        assert_eq!(filtered.rows.len(), 2);
        assert!(db.execute("SELEC 1").is_err());
        assert!(db.databases().unwrap().contains(&keyspace.to_string()));
        assert!(db.stats(&table).is_ok());
        assert!(db.triggers(&table).unwrap().is_empty());
        assert_eq!(list_items("['a', 'b']"), vec!["a", "b"]);
        db.execute(&format!("DROP KEYSPACE {keyspace}")).unwrap();
    }
}
