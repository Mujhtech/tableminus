//! PostgreSQL driver.
//!
//! Queries run over the simple query protocol, so every value arrives as
//! text and any column type works. For a single statement the driver first
//! prepares it (without running it) to learn the column types, then decodes
//! integers, floats, booleans and bytea into typed values.
//!
//! The same driver serves engines built on PostgreSQL: CockroachDB and
//! Greenplum answer its catalog queries (older servers' gaps aside), and
//! Redshift has a catalog of its own ([`redshift`]).

mod redshift;

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Instant,
};

use anyhow::{Context as _, Result};
use postgres::{
    CancelToken, Client, Row, SimpleQueryMessage, Statement,
    config::SslMode,
    error::SqlState,
    types::{ToSql, Type},
};
use postgres_native_tls::MakeTlsConnector;
use tm_core::{
    CheckInfo, ColumnInfo, ConnectionConfig, Database, Dialect, Driver, ForeignKey, IndexInfo, IndexKey, ObjectInfo, ObjectKind,
    QueryResult, TableChoices, TableColumns, TableInfo, TableKind, TableOptions, TableStats, TableStructure, TriggerInfo, Value,
};

/// `format('%I.%I', schema, name)::regclass`, for catalog queries.
const REGCLASS: &str = "format('%I.%I', $1::text, $2::text)::regclass";

/// `(lower(x))` → `lower(x)`; CockroachDB wraps index expressions in
/// parentheses that Postgres leaves out. `(a) + (b)` stays as it is.
fn strip_outer_parens(text: &str) -> &str {
    let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else {
        return text;
    };
    let mut depth = 0i32;
    for c in inner.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return text;
        }
    }
    inner
}

/// `BEFORE INSERT OR UPDATE` from `CREATE TRIGGER name BEFORE INSERT OR
/// UPDATE ON table …`.
fn trigger_timing(definition: &str, name: &str) -> String {
    let after_name = definition
        .find(name)
        .map(|at| &definition[at + name.len()..])
        .unwrap_or(definition);
    let end = after_name.find(" ON ").unwrap_or(after_name.len());
    after_name[..end].trim().trim_matches('"').trim().to_string()
}

/// `pg_constraint` action codes as SQL; `None` for the default NO ACTION.
fn fk_action(code: &str) -> Option<String> {
    match code {
        "r" => Some("RESTRICT".into()),
        "c" => Some("CASCADE".into()),
        "n" => Some("SET NULL".into()),
        "d" => Some("SET DEFAULT".into()),
        _ => None,
    }
}

pub struct Postgres {
    /// Postgres, or an engine built on it.
    engine: Driver,
    /// `server_version_num`, learned the first time it's needed: 0 when
    /// the server doesn't say.
    version: OnceLock<u32>,
    client: Mutex<Client>,
    cancel: CancelToken,
    tls: MakeTlsConnector,
    /// Whether the server takes a cursor in a request of several
    /// statements, learned the first time it's needed.
    cursors: OnceLock<bool>,
    /// Catalog queries, prepared once: asked again (each table opened),
    /// one costs a round trip, not two. Their text is fixed, so these are few.
    prepared: Mutex<HashMap<String, Statement>>,
}

/// Whether a server whose `version()` says this runs a cursor declared in
/// a request of several statements: PostgreSQL 10 and later do. Redshift,
/// YugabyteDB and CockroachDB, which answer like PostgreSQL (or not), keep
/// to plain queries.
fn runs_cursors(version: &str) -> bool {
    let Some(rest) = version.strip_prefix("PostgreSQL ") else {
        return false;
    };
    let major: u32 = rest.split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok()).unwrap_or(0);
    major >= 10 && !version.contains("Redshift") && !version.contains("-YB-")
}

/// The column types of one statement, without running it; none where it
/// returns no rows, or doesn't prepare (running it reports why).
fn column_types(client: &mut Client, statement: &str) -> Vec<Type> {
    client
        .prepare(statement)
        .map(|s| s.columns().iter().map(|c| c.type_().clone()).collect())
        .unwrap_or_default()
}

/// The last result with rows among `messages`, or else how many rows they
/// changed.
fn read(messages: Vec<SimpleQueryMessage>, types: &[Type]) -> QueryResult {
    let mut result = QueryResult::default();
    let mut collecting = false;
    let mut affected = 0;
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(columns) => {
                result.columns = columns.iter().map(|c| c.name().to_string()).collect();
                result.rows.clear();
                collecting = true;
            }
            SimpleQueryMessage::Row(row) => {
                if !collecting {
                    result.columns = row.columns().iter().map(|c| c.name().to_string()).collect();
                    result.rows.clear();
                    collecting = true;
                }
                result.rows.push((0..row.len()).map(|ix| decode(row.get(ix), types.get(ix))).collect());
            }
            SimpleQueryMessage::CommandComplete(n) => {
                if !collecting {
                    affected += n;
                }
                collecting = false;
            }
            _ => {}
        }
    }
    if !result.has_rows() {
        result.affected = Some(affected);
    }
    result
}

/// TLS as `sslmode` asks: `disable`, `prefer` (the default: TLS when the
/// server offers it) or `require`. `sslrootcert` adds a CA, as CockroachDB
/// Cloud and some managed Postgres need.
fn tls(config: &ConnectionConfig) -> Result<(SslMode, MakeTlsConnector)> {
    let mode = match config.option("sslmode") {
        "" | "prefer" | "allow" => SslMode::Prefer,
        "disable" => SslMode::Disable,
        "require" | "verify-ca" | "verify-full" => SslMode::Require,
        other => anyhow::bail!("unknown sslmode {other:?} (use disable, prefer or require)"),
    };
    let mut builder = native_tls::TlsConnector::builder();
    let root = config.option("sslrootcert");
    if !root.is_empty() {
        let pem = std::fs::read(root).with_context(|| format!("reading {root}"))?;
        builder.add_root_certificate(native_tls::Certificate::from_pem(&pem)?);
    }
    // `require` (unlike verify-*) checks encryption, not the certificate.
    if config.option("sslmode") == "require" {
        builder.danger_accept_invalid_certs(true);
    }
    Ok((mode, MakeTlsConnector::new(builder.build()?)))
}

impl Postgres {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let mut pg = postgres::Config::new();
        // A socket's folder, or the socket itself (`.s.PGSQL.5432`), whose
        // name holds the port; else the host.
        let socket = std::path::Path::new(config.option("socket"));
        let socket_port = socket.file_name().and_then(|n| n.to_str()?.strip_prefix(".s.PGSQL.")?.parse().ok());
        match (socket.as_os_str().is_empty(), socket_port) {
            (true, _) => pg.host(if config.host.is_empty() { "localhost" } else { &config.host }),
            #[cfg(unix)]
            (false, Some(_)) => pg.host_path(socket.parent().unwrap_or(socket)),
            #[cfg(unix)]
            (false, None) => pg.host_path(socket),
            #[cfg(not(unix))]
            (false, _) => anyhow::bail!("a socket file is for macOS and Linux: on Windows, connect by host and port"),
        };
        pg.port(socket_port.unwrap_or(if config.port == 0 { 5432 } else { config.port }))
        .user(&config.user)
        .application_name("TableMinus")
        .connect_timeout(std::time::Duration::from_secs(10));
        if !config.password.is_empty() {
            pg.password(&config.password);
        }
        if !config.database.is_empty() {
            pg.dbname(&config.database);
        }
        let (mode, tls) = tls(config)?;
        pg.ssl_mode(mode);
        let client = pg.connect(tls.clone()).context("connecting")?;
        Ok(Self {
            engine: config.driver,
            version: OnceLock::new(),
            cancel: client.cancel_token(),
            client: Mutex::new(client),
            tls,
            cursors: OnceLock::new(),
            prepared: Mutex::default(),
        })
    }
}

impl Postgres {
    fn redshift(&self) -> bool {
        self.engine == Driver::Redshift
    }

    /// The server's version as a number: 90424 for 9.4.24, 120012 for 12.12.
    fn version(&self, client: &mut Client) -> u32 {
        *self.version.get_or_init(|| {
            let shown = client.simple_query("SHOW server_version_num").ok().and_then(|messages| {
                messages.into_iter().find_map(|message| match message {
                    SimpleQueryMessage::Row(row) => row.get(0).and_then(|n| n.parse().ok()),
                    _ => None,
                })
            });
            shown.unwrap_or(0)
        })
    }

    /// The condition that leaves partitions out of the tables listed (their
    /// parent stands for them): `relispartition` from PostgreSQL 10, and
    /// before Greenplum 7, which partitioned its own way, its partition
    /// rules.
    fn not_partitions(&self, client: &mut Client) -> &'static str {
        let version = self.version(client);
        match (self.engine, version) {
            (_, 0) | (_, 100000..) => "AND c.relispartition IS NOT TRUE",
            (Driver::Greenplum, _) => {
                "AND NOT EXISTS (SELECT 1 FROM pg_partition_rule r WHERE r.parchildrelid = c.oid)"
            }
            _ => "",
        }
    }

    /// The table as `CREATE TABLE` (or its view's definition), from
    /// `columns` already read.
    fn ddl_with(&self, table: &TableInfo, columns: &[ColumnInfo]) -> Result<Option<String>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        let name = Dialect::Postgres.qualified(&TableInfo {
            schema: Some(schema.into()),
            ..table.clone()
        });
        let mut client = self.client.lock().unwrap();
        let kind: String = self
            .catalog_one(
                &mut client,
                &format!("SELECT relkind::text FROM pg_class WHERE oid = {REGCLASS}"),
                &[&schema, &table.name],
            )?
            .get(0);
        if kind == "v" || kind == "m" {
            let definition: String = self
                .catalog_one(
                    &mut client,
                    &format!("SELECT pg_get_viewdef({REGCLASS}, true)"),
                    &[&schema, &table.name],
                )?
                .get(0);
            let what = if kind == "m" { "MATERIALIZED VIEW" } else { "VIEW" };
            return Ok(Some(format!("CREATE {what} {name} AS\n{}", definition.trim())));
        }

        let mut lines: Vec<String> = columns
            .iter()
            .map(|c| {
                let mut line = format!("  {} {}", Dialect::Postgres.quote_ident(&c.name), c.data_type);
                if let Some(default) = &c.default {
                    line.push_str(&format!(" DEFAULT {default}"));
                }
                if !c.nullable {
                    line.push_str(" NOT NULL");
                }
                line
            })
            .collect();
        for row in self.catalog(
            &mut client,
            &format!(
                "SELECT conname::text, pg_get_constraintdef(oid, true) FROM pg_constraint \
                 WHERE conrelid = {REGCLASS} AND contype <> 'n' \
                 ORDER BY contype = 'p' DESC, contype, conname"
            ),
            &[&schema, &table.name],
        )? {
            let (constraint, definition): (String, String) = (row.get(0), row.get(1));
            lines.push(format!(
                "  CONSTRAINT {} {definition}",
                Dialect::Postgres.quote_ident(&constraint)
            ));
        }
        let options = self.options_with(&mut client, schema, &table.name)?;
        let unlogged = if options.unlogged { "UNLOGGED " } else { "" };
        let mut ddl = format!("CREATE {unlogged}TABLE {name} (\n{}\n)", lines.join(",\n"));
        if !options.params.is_empty() {
            ddl.push_str(&format!("\nWITH ({})", options.params.join(", ")));
        }
        if let Some(tablespace) = &options.tablespace {
            ddl.push_str(&format!("\nTABLESPACE {}", Dialect::Postgres.quote_ident(tablespace)));
        }
        // How Greenplum spreads the rows over its segments.
        if self.engine == Driver::Greenplum {
            let spread = self
                .catalog(&mut client, &format!("SELECT pg_get_table_distributedby({REGCLASS})"), &[&schema, &table.name])
                .ok()
                .and_then(|rows| rows.first().and_then(|row| row.try_get::<_, String>(0).ok()));
            if let Some(spread) = spread.filter(|s| !s.is_empty()) {
                ddl.push_str(&format!("\n{spread}"));
            }
        }
        ddl.push(';');
        for row in self.catalog(
            &mut client,
            &format!(
                "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i \
                 WHERE i.indrelid = {REGCLASS} \
                   AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid) \
                 ORDER BY 1"
            ),
            &[&schema, &table.name],
        )? {
            ddl.push_str(&format!("\n{};", row.get::<_, String>(0)));
        }
        if let Some(comment) = &options.comment {
            ddl.push_str(&format!("\nCOMMENT ON TABLE {name} IS {};", Dialect::Postgres.quote_str(comment)));
        }
        Ok(Some(ddl))
    }

    /// The table's persistence, tablespace, storage parameters and comment.
    fn options_with(&self, client: &mut Client, schema: &str, table: &str) -> Result<TableOptions> {
        if self.redshift() {
            return Ok(TableOptions::default());
        }
        let row = self.catalog_one(
            client,
            &format!(
                "SELECT c.relpersistence = 'u', t.spcname::text, coalesce(c.reloptions, '{{}}')::text[], \
                        obj_description(c.oid, 'pg_class') \
                 FROM pg_class c LEFT JOIN pg_tablespace t ON t.oid = c.reltablespace \
                 WHERE c.oid = {REGCLASS}"
            ),
            &[&schema, &table],
        )?;
        Ok(TableOptions {
            unlogged: row.get(0),
            tablespace: row.get(1),
            params: row.get(2),
            comment: tm_core::comment(row.get(3)),
            ..TableOptions::default()
        })
    }

    /// `sql`'s rows, prepared once for the connection (see `prepared`).
    fn catalog(
        &self,
        client: &mut Client,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, postgres::Error> {
        let prepare = |client: &mut Client| -> Result<Statement, postgres::Error> {
            let mut prepared = self.prepared.lock().unwrap();
            if let Some(statement) = prepared.get(sql) {
                return Ok(statement.clone());
            }
            let statement = client.prepare(sql)?;
            prepared.insert(sql.to_string(), statement.clone());
            Ok(statement)
        };
        let statement = prepare(client)?;
        match client.query(&statement, params) {
            // Dropped by the session (DISCARD ALL, or a pooler's other
            // server): prepare it again.
            Err(err) if err.code() == Some(&SqlState::INVALID_SQL_STATEMENT_NAME) => {
                self.prepared.lock().unwrap().remove(sql);
                let statement = prepare(client)?;
                client.query(&statement, params)
            }
            rows => rows,
        }
    }

    /// `catalog`'s first row.
    fn catalog_one(&self, client: &mut Client, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row> {
        self.catalog(client, sql, params)?.into_iter().next().context("the catalog has no such row")
    }
}

/// Decode one text value using the column's type, when known.
fn decode(text: Option<&str>, ty: Option<&Type>) -> Value {
    let Some(text) = text else {
        return Value::Null;
    };
    let typed = match ty {
        Some(t) if [Type::INT2, Type::INT4, Type::INT8, Type::OID].contains(t) => {
            text.parse().ok().map(Value::Int)
        }
        Some(t) if [Type::FLOAT4, Type::FLOAT8].contains(t) => {
            text.parse().ok().map(Value::Float)
        }
        Some(t) if *t == Type::BOOL => Some(Value::Bool(text == "t")),
        Some(t) if *t == Type::BYTEA => text.strip_prefix("\\x").and_then(decode_hex).map(Value::Blob),
        _ => None,
    };
    typed.unwrap_or_else(|| Value::Text(text.to_string()))
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

impl Database for Postgres {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return redshift::tables(&mut client);
        }
        let not_partitions = self.not_partitions(&mut client);
        let rows = client.query(
            &format!(
                "SELECT n.nspname::text, c.relname::text, c.relkind::text \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') {not_partitions} \
                   AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension', \
                                         'gp_toolkit', 'pg_aoseg', 'pg_bitmapindex') \
                   AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp%' \
                 ORDER BY n.nspname = 'public' DESC, n.nspname, c.relkind IN ('v', 'm'), c.relname"
            ),
            &[],
        )?;
        Ok(rows
            .iter()
            .map(|row| {
                let kind: String = row.get(2);
                TableInfo {
                    schema: Some(row.get(0)),
                    name: row.get(1),
                    kind: if kind == "v" || kind == "m" {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                }
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return redshift::columns(&mut client, table);
        }
        let rows = self.catalog(
            &mut client,
            "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull, \
                    pg_get_expr(d.adbin, d.adrelid), COALESCE(a.attnum = ANY(i.indkey), false), \
                    col_description(a.attrelid, a.attnum) \
             FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             LEFT JOIN pg_index i ON i.indrelid = c.oid AND i.indisprimary \
             WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
            &[&schema, &table.name],
        )?;
        Ok(rows
            .iter()
            .map(|row| ColumnInfo {
                name: row.get(0),
                data_type: row.get(1),
                nullable: row.get(2),
                default: row.get(3),
                primary_key: row.get(4),
                comment: tm_core::comment(row.get(5)),
                ..Default::default()
            })
            .collect())
    }

    /// The tables and views `tables` lists.
    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return redshift::all_columns(&mut client).map(Some);
        }
        let not_partitions = self.not_partitions(&mut client);
        let rows = self.catalog(
            &mut client,
            &format!(
                "SELECT n.nspname::text, c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod) \
                 FROM pg_attribute a \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') {not_partitions} \
                   AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension', \
                                         'gp_toolkit', 'pg_aoseg', 'pg_bitmapindex') \
                   AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp%' \
                   AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY n.nspname, c.relname, a.attnum"
            ),
            &[],
        )?;
        Ok(Some(tm_core::group_columns(rows.iter().map(|row| (Some(row.get(0)), row.get(1), row.get(2), row.get(3))))))
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        if self.redshift() {
            return Ok(Vec::new());
        }
        let mut client = self.client.lock().unwrap();
        let version = self.version(&mut client);
        // Before PostgreSQL 11 an index has no INCLUDE columns, so all its
        // columns are keys.
        let keys = if (1..110000).contains(&version) { "indnatts" } else { "indnkeyatts" };
        let nulls_not_distinct = if version >= 150000 { "i.indnullsnotdistinct" } else { "false" };
        // Each key's options: its order (bit 1 DESC, bit 2 NULLS FIRST),
        // whether it's an expression, its operator class where not the
        // type's default, its collation where not the column's.
        let each = |what: &str| format!("ARRAY(SELECT {what} FROM generate_series(1, i.{keys}) k ORDER BY k)");
        let rows = self.catalog(
            &mut client,
            &format!(
                "SELECT ic.relname::text, i.indisunique, i.indisprimary, \
                        ARRAY(SELECT pg_get_indexdef(i.indexrelid, k, true) \
                              FROM generate_series(1, i.indnatts) k ORDER BY k), \
                        i.{keys}::int, am.amname::text, {}, {}, {}, {}, \
                        pg_get_expr(i.indpred, i.indrelid, true), \
                        coalesce(ic.reloptions, '{{}}')::text[], \
                        obj_description(i.indexrelid, 'pg_class'), \
                        EXISTS (SELECT 1 FROM pg_constraint con \
                                WHERE con.conindid = i.indexrelid AND con.conrelid = i.indrelid \
                                  AND con.contype IN ('u', 'x')), \
                        {nulls_not_distinct} \
                 FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid \
                 JOIN pg_am am ON am.oid = ic.relam \
                 WHERE i.indrelid = {REGCLASS} \
                 ORDER BY i.indisprimary DESC, ic.relname",
                each("i.indoption[k - 1]::int"),
                each("i.indkey[k - 1] = 0"),
                each(
                    "(SELECT CASE WHEN opc.opcdefault THEN '' ELSE opc.opcname::text END \
                      FROM pg_opclass opc WHERE opc.oid = i.indclass[k - 1])"
                ),
                each(
                    "CASE WHEN i.indcollation[k - 1] IN (0, 100) \
                               OR i.indcollation[k - 1] = coalesce((SELECT a.attcollation FROM pg_attribute a \
                                   WHERE a.attrelid = i.indrelid AND a.attnum = i.indkey[k - 1]), 0) THEN '' \
                          ELSE (SELECT coll.collname::text FROM pg_collation coll \
                                WHERE coll.oid = i.indcollation[k - 1]) END"
                ),
            ),
            &[&schema, &table.name],
        )?;
        Ok(rows
            .iter()
            .map(|row| {
                let mut columns: Vec<String> = row
                    .get::<_, Vec<String>>(3)
                    .into_iter()
                    .map(|c| strip_outer_parens(&c).to_string())
                    .collect();
                let count = (row.get::<_, i32>(4).max(0) as usize).min(columns.len());
                let include = columns.split_off(count);
                let options: Vec<i32> = row.get(6);
                let expressions: Vec<bool> = row.get(7);
                let opclasses: Vec<Option<String>> = row.get(8);
                let collations: Vec<Option<String>> = row.get(9);
                let named = |list: &[Option<String>], ix: usize| list.get(ix).cloned().flatten().filter(|s| !s.is_empty());
                let mut keys: Vec<IndexKey> = (0..count)
                    .map(|ix| {
                        let option = options.get(ix).copied().unwrap_or(0);
                        let descending = option & 1 != 0;
                        let nulls_first = option & 2 != 0;
                        IndexKey {
                            expression: expressions.get(ix).copied().unwrap_or(false),
                            descending,
                            // Said only where it isn't the order's own:
                            // last ascending, first descending.
                            nulls: match (descending, nulls_first) {
                                (false, true) => Some("FIRST".into()),
                                (true, false) => Some("LAST".into()),
                                _ => None,
                            },
                            collation: named(&collations, ix),
                            opclass: named(&opclasses, ix),
                            length: None,
                        }
                    })
                    .collect();
                while keys.last().is_some_and(|key| *key == IndexKey::default()) {
                    keys.pop();
                }
                IndexInfo {
                    name: row.get(0),
                    unique: row.get(1),
                    primary: row.get(2),
                    columns,
                    keys,
                    method: Some(row.get(5)),
                    include,
                    predicate: row.get(10),
                    params: row.get(11),
                    comment: tm_core::comment(row.get(12)),
                    constraint: row.get(13),
                    nulls_not_distinct: row.get(14),
                }
            })
            .collect())
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        if self.redshift() {
            return Ok(Vec::new());
        }
        let mut client = self.client.lock().unwrap();
        let columns = |key: &str, rel: &str| {
            format!(
                "ARRAY(SELECT a.attname::text FROM unnest(con.{key}) WITH ORDINALITY k(n, o) \
                       JOIN pg_attribute a ON a.attrelid = con.{rel} AND a.attnum = k.n ORDER BY k.o)"
            )
        };
        let rows = self.catalog(
            &mut client,
            &format!(
                "SELECT con.conname::text, {}, rn.nspname::text, rc.relname::text, {}, \
                        con.confupdtype::text, con.confdeltype::text, con.confmatchtype::text, \
                        con.condeferrable, con.condeferred, con.convalidated, \
                        obj_description(con.oid, 'pg_constraint') \
                 FROM pg_constraint con \
                 JOIN pg_class rc ON rc.oid = con.confrelid \
                 JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
                 WHERE con.contype = 'f' AND con.conrelid = {REGCLASS} \
                 ORDER BY con.conname",
                columns("conkey", "conrelid"),
                columns("confkey", "confrelid"),
            ),
            &[&schema, &table.name],
        )?;
        Ok(rows
            .iter()
            .map(|row| ForeignKey {
                name: row.get(0),
                columns: row.get(1),
                ref_table: TableInfo {
                    schema: Some(row.get(2)),
                    ..TableInfo::new(row.get::<_, String>(3))
                },
                ref_columns: row.get(4),
                on_update: fk_action(row.get(5)),
                on_delete: fk_action(row.get(6)),
                match_type: match row.get::<_, String>(7).as_str() {
                    "f" => Some("FULL".into()),
                    "p" => Some("PARTIAL".into()),
                    _ => None,
                },
                deferrable: row.get(8),
                initially_deferred: row.get(9),
                not_valid: !row.get::<_, bool>(10),
                comment: tm_core::comment(row.get(11)),
            })
            .collect())
    }

    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        if self.redshift() {
            return Ok(Some(Vec::new()));
        }
        let mut client = self.client.lock().unwrap();
        let columns = |key: &str, rel: &str| {
            format!(
                "ARRAY(SELECT a.attname::text FROM unnest(con.{key}) WITH ORDINALITY k(n, o) \
                       JOIN pg_attribute a ON a.attrelid = con.{rel} AND a.attnum = k.n ORDER BY k.o)"
            )
        };
        let rows = self.catalog(
            &mut client,
            &format!(
                "SELECT n.nspname::text, c.relname::text, con.conname::text, {}, \
                        rn.nspname::text, rc.relname::text, {} \
                 FROM pg_constraint con \
                 JOIN pg_class c ON c.oid = con.conrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_class rc ON rc.oid = con.confrelid \
                 JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
                 WHERE con.contype = 'f' \
                   AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension') \
                 ORDER BY n.nspname, c.relname, con.conname",
                columns("conkey", "conrelid"),
                columns("confkey", "confrelid"),
            ),
            &[],
        )?;
        Ok(Some(
            rows.iter()
                .map(|row| {
                    let table = TableInfo { schema: Some(row.get(0)), ..TableInfo::new(row.get::<_, String>(1)) };
                    let key = ForeignKey {
                        name: row.get(2),
                        columns: row.get(3),
                        ref_table: TableInfo { schema: Some(row.get(4)), ..TableInfo::new(row.get::<_, String>(5)) },
                        ref_columns: row.get(6),
                        on_update: None,
                        on_delete: None,
                        ..Default::default()
                    };
                    (table, key)
                })
                .collect(),
        ))
    }

    /// Postgres has no `SHOW CREATE TABLE`; this rebuilds one from the
    /// catalog: columns, constraints, then the other indexes.
    /// Columns read once, for themselves and the DDL.
    fn structure(&self, table: &TableInfo) -> Result<TableStructure> {
        let columns = self.columns(table)?;
        if self.redshift() {
            let ddl = redshift::ddl(&mut self.client.lock().unwrap(), table, &columns)?;
            return Ok(TableStructure { ddl, columns, ..TableStructure::default() });
        }
        Ok(TableStructure {
            indexes: self.indexes(table)?,
            foreign_keys: self.foreign_keys(table)?,
            triggers: self.triggers(table)?,
            checks: self.checks(table)?,
            ddl: self.ddl_with(table, &columns)?,
            options: self.table_options(table)?,
            columns,
        })
    }

    fn table_options(&self, table: &TableInfo) -> Result<TableOptions> {
        let schema = table.schema.as_deref().unwrap_or("public");
        self.options_with(&mut self.client.lock().unwrap(), schema, &table.name)
    }

    fn table_choices(&self) -> Result<TableChoices> {
        if self.redshift() {
            return Ok(TableChoices::default());
        }
        let rows = self.catalog(
            &mut self.client.lock().unwrap(),
            "SELECT spcname::text FROM pg_tablespace WHERE spcname <> 'pg_global' ORDER BY 1",
            &[],
        )?;
        Ok(TableChoices { tablespaces: rows.iter().map(|row| row.get(0)).collect(), ..TableChoices::default() })
    }

    /// A check on one column names it, as a column's own check is kept.
    fn checks(&self, table: &TableInfo) -> Result<Vec<CheckInfo>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        if self.redshift() {
            return Ok(Vec::new());
        }
        let mut client = self.client.lock().unwrap();
        let rows = self.catalog(
            &mut client,
            &format!(
                "SELECT c.conname::text, pg_get_constraintdef(c.oid, true), \
                        (SELECT a.attname::text FROM pg_attribute a \
                         WHERE a.attrelid = c.conrelid AND a.attnum = c.conkey[1] AND cardinality(c.conkey) = 1) \
                 FROM pg_constraint c WHERE c.conrelid = {REGCLASS} AND c.contype = 'c' ORDER BY 1"
            ),
            &[&schema, &table.name],
        )?;
        Ok(rows
            .iter()
            .map(|row| CheckInfo {
                name: row.get(0),
                expression: tm_core::check_condition(&row.get::<_, String>(1)),
                column: row.get(2),
            })
            .collect())
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let columns = self.columns(table)?;
        if self.redshift() {
            return redshift::ddl(&mut self.client.lock().unwrap(), table, &columns);
        }
        self.ddl_with(table, &columns)
    }

    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        if self.redshift() {
            return Ok(Vec::new());
        }
        let mut client = self.client.lock().unwrap();
        // CockroachDB before v24.3 has no triggers (or no pg_trigger rows).
        let rows = self
            .catalog(
                &mut client,
                &format!(
                    "SELECT t.tgname::text, pg_get_triggerdef(t.oid, true) FROM pg_trigger t \
                     WHERE t.tgrelid = {REGCLASS} AND NOT t.tgisinternal ORDER BY 1"
                ),
                &[&schema, &table.name],
            )
            .unwrap_or_default();
        Ok(rows
            .iter()
            .map(|row| {
                let (name, definition): (String, String) = (row.get(0), row.get(1));
                TriggerInfo {
                    timing: trigger_timing(&definition, &name),
                    name,
                    definition: Some(format!("{definition};")),
                }
            })
            .collect())
    }

    /// The planner's estimate for big tables; an exact count below 10,000
    /// rows, or when the table was never analyzed.
    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        let schema = table.schema.as_deref().unwrap_or("public");
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return Ok(redshift::stats(&mut client, table)?.and_then(|stats| stats.rows));
        }
        let row = self.catalog_one(
            &mut client,
            &format!("SELECT c.reltuples::float8 FROM pg_class c WHERE c.oid = {REGCLASS}"),
            &[&schema, &table.name],
        )?;
        // -1 (or NULL, on CockroachDB): never analyzed.
        Ok(row.try_get::<_, Option<f64>>(0)?.filter(|n| *n >= 0.0).map(|n| n as u64))
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let schema = table.schema.as_deref().unwrap_or("public");
        if self.redshift() {
            let kept = redshift::stats(&mut self.client.lock().unwrap(), table)?;
            return match kept {
                Some(stats) => Ok(stats),
                None => Ok(TableStats { rows: Some(self.count(table, None)?), ..TableStats::default() }),
            };
        }
        let estimate = {
            let mut client = self.client.lock().unwrap();
            client
                .query_one(
                    &format!(
                        "SELECT c.reltuples::float8, pg_total_relation_size(c.oid)::int8, \
                                obj_description(c.oid, 'pg_class') \
                         FROM pg_class c WHERE c.oid = {REGCLASS}"
                    ),
                    &[&schema, &table.name],
                )
                .ok()
                // CockroachDB leaves some of these NULL.
                .map(|row| {
                    (
                        row.try_get::<_, Option<f64>>(0).ok().flatten().unwrap_or(-1.0),
                        row.try_get::<_, Option<i64>>(1).ok().flatten().map(|n| n as u64),
                        row.try_get::<_, Option<String>>(2).ok().flatten(),
                    )
                })
        };
        let (rows, estimated, size, comment) = match estimate {
            Some((tuples, size, comment)) if tuples >= 10_000.0 => (tuples as u64, true, size, comment),
            Some((_, size, comment)) => (self.count(table, None)?, false, size, comment),
            None => (self.count(table, None)?, false, None, None),
        };
        // The total's parts, and what autovacuum knows, each on its own: an
        // engine without them (CockroachDB) still shows the rest.
        let (parts, upkeep) = {
            let mut client = self.client.lock().unwrap();
            let number = |row: &postgres::Row, ix: usize| row.try_get::<_, Option<i64>>(ix).ok().flatten();
            let text = |row: &postgres::Row, ix: usize| row.try_get::<_, Option<String>>(ix).ok().flatten();
            let parts = client
                .query_one(
                    &format!(
                        "SELECT pg_table_size(c.oid)::int8, pg_indexes_size(c.oid)::int8, \
                                COALESCE(pg_total_relation_size(NULLIF(c.reltoastrelid, 0::oid)), 0)::int8 \
                         FROM pg_class c WHERE c.oid = {REGCLASS}"
                    ),
                    &[&schema, &table.name],
                )
                .ok()
                .map(|row| (number(&row, 0), number(&row, 1), number(&row, 2)));
            let upkeep = client
                .query_one(
                    &format!(
                        "SELECT n_dead_tup::int8, \
                                to_char(GREATEST(last_vacuum, last_autovacuum), 'YYYY-MM-DD HH24:MI'), \
                                to_char(GREATEST(last_analyze, last_autoanalyze), 'YYYY-MM-DD HH24:MI') \
                         FROM pg_stat_all_tables WHERE relid = {REGCLASS}"
                    ),
                    &[&schema, &table.name],
                )
                .ok()
                .map(|row| (number(&row, 0), text(&row, 1), text(&row, 2)));
            (parts, upkeep)
        };
        let (data, indexes, toast) = parts.unwrap_or_default();
        let more_sizes = match toast {
            Some(toast) if toast > 0 => vec![("TOAST, in the data".into(), toast as u64)],
            _ => vec![],
        };
        let mut extra = Vec::new();
        if let Some((dead, vacuumed, analyzed)) = upkeep {
            if let Some(dead) = dead {
                extra.push(("Dead rows (estimate)".into(), dead.to_string()));
            }
            extra.push(("Last vacuum".into(), vacuumed.unwrap_or_else(|| "Never".into())));
            extra.push(("Last analyze".into(), analyzed.unwrap_or_else(|| "Never".into())));
        }
        Ok(TableStats {
            rows: Some(rows),
            estimated,
            size_bytes: size,
            data_bytes: data.map(|n| n as u64),
            index_bytes: indexes.map(|n| n as u64),
            more_sizes,
            comment,
            extra,
        })
    }

    fn databases(&self) -> Result<Vec<String>> {
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return redshift::databases(&mut client);
        }
        Ok(client
            .query(
                "SELECT datname::text FROM pg_database WHERE NOT datistemplate AND datallowconn ORDER BY 1",
                &[],
            )?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }

    fn schemas(&self) -> Result<Vec<String>> {
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return redshift::schemas(&mut client);
        }
        // The schemas `tables` reads from, held or not.
        Ok(client
            .query(
                "SELECT nspname::text FROM pg_namespace \
                 WHERE nspname NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension', \
                                       'gp_toolkit', 'pg_aoseg', 'pg_bitmapindex') \
                   AND nspname NOT LIKE 'pg\\_toast%' AND nspname NOT LIKE 'pg\\_temp%' \
                 ORDER BY nspname = 'public' DESC, nspname",
                &[],
            )?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }

    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return redshift::objects(&mut client);
        }
        const USER_SCHEMAS: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', \
            'pg_extension') AND n.nspname NOT LIKE 'pg\\_%'";
        // Functions that belong to an extension are the extension's business.
        let routines = client
            .query(
                &format!(
                    "SELECT n.nspname::text, p.proname::text, p.prokind::text, \
                            pg_get_function_identity_arguments(p.oid), p.oid::int8::text \
                     FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                     WHERE {USER_SCHEMAS} AND p.prokind IN ('f', 'p') \
                       AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = p.oid AND d.deptype = 'e') \
                     ORDER BY 1, 2"
                ),
                &[],
            )
            .unwrap_or_default();
        let sequences = client
            .query(
                &format!(
                    "SELECT n.nspname::text, c.relname::text, c.oid::int8::text FROM pg_class c \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.relkind = 'S' AND {USER_SCHEMAS} ORDER BY 1, 2"
                ),
                &[],
            )
            .unwrap_or_default();
        let mut objects: Vec<ObjectInfo> = routines
            .iter()
            .map(|row| ObjectInfo {
                schema: Some(row.get(0)),
                name: row.get(1),
                kind: if row.get::<_, String>(2) == "p" { ObjectKind::Procedure } else { ObjectKind::Function },
                signature: format!("({})", row.get::<_, String>(3)),
                id: row.get(4),
            })
            .collect();
        objects.extend(sequences.iter().map(|row| ObjectInfo {
            schema: Some(row.get(0)),
            name: row.get(1),
            kind: ObjectKind::Sequence,
            signature: String::new(),
            id: row.get(2),
        }));
        let enums = client
            .query(
                &format!(
                    "SELECT n.nspname::text, t.typname::text, t.oid::int8::text, \
                     (SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) \
                      FROM pg_enum e WHERE e.enumtypid = t.oid) \
                     FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                     WHERE t.typtype = 'e' AND {USER_SCHEMAS} ORDER BY 1, 2"
                ),
                &[],
            )
            .unwrap_or_default();
        objects.extend(enums.iter().map(|row| ObjectInfo {
            schema: Some(row.get(0)),
            name: row.get(1),
            kind: ObjectKind::Type,
            signature: format!("({})", row.get::<_, Option<String>>(3).unwrap_or_default()),
            id: row.get(2),
        }));
        Ok(objects)
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let mut client = self.client.lock().unwrap();
        if self.redshift() {
            return redshift::object_definition(&mut client, object);
        }
        let oid: i64 = object.id.parse().context("bad object id")?;
        if object.kind == ObjectKind::Sequence {
            let row = client.query_opt(
                "SELECT s.seqstart, s.seqincrement, s.seqmin, s.seqmax, s.seqcycle, format_type(s.seqtypid, NULL) \
                 FROM pg_sequence s WHERE s.seqrelid = $1::int8::oid",
                &[&oid],
            )?;
            return Ok(row.map(|row| {
                let name = Dialect::Postgres.qualified(&TableInfo {
                    schema: object.schema.clone(),
                    ..TableInfo::new(object.name.clone())
                });
                format!(
                    "CREATE SEQUENCE {name} AS {} START {} INCREMENT {} MINVALUE {} MAXVALUE {}{};",
                    row.get::<_, String>(5),
                    row.get::<_, i64>(0),
                    row.get::<_, i64>(1),
                    row.get::<_, i64>(2),
                    row.get::<_, i64>(3),
                    if row.get::<_, bool>(4) { " CYCLE" } else { "" }
                )
            }));
        }
        if object.kind == ObjectKind::Type {
            let name = Dialect::Postgres.qualified(&TableInfo {
                schema: object.schema.clone(),
                ..TableInfo::new(object.name.clone())
            });
            let labels: Option<String> = client
                .query_one(
                    "SELECT string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder) \
                     FROM pg_enum WHERE enumtypid = $1::int8::oid",
                    &[&oid],
                )?
                .get(0);
            return Ok(Some(format!("CREATE TYPE {name} AS ENUM ({});", labels.unwrap_or_default())));
        }
        let row = client.query_opt("SELECT pg_get_functiondef($1::int8::oid)", &[&oid])?;
        Ok(row.map(|row| row.get::<_, String>(0).trim().to_string()))
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut client = self.client.lock().unwrap();
        // One statement: learn its column types first. Preparing doesn't run
        // anything; if it fails, the real error comes from running it below.
        let types = match tm_sql::split(sql, Dialect::Postgres).as_slice() {
            [single] => column_types(&mut client, &sql[single.clone()]),
            _ => Vec::new(),
        };
        let mut result = read(client.simple_query(sql)?, &types);
        result.elapsed = started.elapsed();
        Ok(result)
    }

    /// A query alone runs in a cursor, which fetches one row past `limit`:
    /// the server stops there, and the rest never crosses the wire. A
    /// cursor needs a transaction, and a request of several statements is
    /// one (or runs in the one already open), so nothing is committed.
    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let started = Instant::now();
        let mut client = self.client.lock().unwrap();
        let (types, cursor) = match tm_sql::split(sql, Dialect::Postgres).as_slice() {
            [single] => {
                let statement = &sql[single.clone()];
                let types = column_types(&mut client, statement);
                let query = !types.is_empty() && tm_sql::is_plain_query(statement, Dialect::Postgres);
                (types, query.then_some(statement))
            }
            _ => (Vec::new(), None),
        };
        let cursor = cursor.filter(|_| {
            *self.cursors.get_or_init(|| {
                let version = client.query_one("SELECT version()", &[]).ok().map(|row| row.get::<_, String>(0));
                version.is_some_and(|v| runs_cursors(&v))
            })
        });
        let messages = match cursor {
            // The `;` on a line of its own: a comment ending the statement
            // ends before it.
            Some(statement) => client.simple_query(&format!(
                "DECLARE tableminus_rows NO SCROLL CURSOR FOR {statement}\n;\
                 FETCH FORWARD {} FROM tableminus_rows; CLOSE tableminus_rows",
                limit.saturating_add(1)
            ))?,
            None => client.simple_query(sql)?,
        };
        let mut result = read(messages, &types);
        let more = result.rows.len() > limit;
        result.rows.truncate(limit);
        result.elapsed = started.elapsed();
        Ok((result, more))
    }

    fn copy_in(&self, statement: &str, data: &[u8]) -> Result<u64> {
        use std::io::Write as _;
        let mut client = self.client.lock().unwrap();
        let mut writer = client.copy_in(statement)?;
        writer.write_all(data)?;
        Ok(writer.finish()?)
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut client = self.client.lock().unwrap();
        let mut tx = client.transaction()?;
        let mut affected = 0;
        for statement in statements {
            for message in tx
                .simple_query(statement)
                .with_context(|| format!("running {statement}"))?
            {
                if let SimpleQueryMessage::CommandComplete(n) = message {
                    affected += n;
                }
            }
        }
        tx.commit()?;
        Ok(affected)
    }

    fn cancel(&self) -> Result<()> {
        self.cancel.cancel_query(self.tls.clone())?;
        Ok(())
    }
}

/// What the server said, where `err` is a refusal from it: without the
/// driver's `db error: ERROR:` before it.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    let said = match err.downcast_ref::<postgres::Error>() {
        Some(err) => err.as_db_error()?,
        None => err.downcast_ref::<postgres::error::DbError>()?,
    };
    Some(tm_core::ServerError {
        message: said.message().to_string(),
        code: None,
        state: Some(said.code().code().to_string()),
        detail: said.detail().map(str::to_string),
        hint: said.hint().map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_where_the_server_runs_them() {
        assert!(runs_cursors("PostgreSQL 16.4 on aarch64-apple-darwin23.4.0, compiled by Apple clang"));
        assert!(runs_cursors("PostgreSQL 10.23"));
        assert!(!runs_cursors("PostgreSQL 9.6.24 on x86_64-pc-linux-gnu"));
        assert!(!runs_cursors("PostgreSQL 8.0.2 on i686-pc-linux-gnu, Redshift 1.0.77467"));
        assert!(!runs_cursors("PostgreSQL 11.2-YB-2.20.1.0-b0 on x86_64-pc-linux-gnu"));
        assert!(!runs_cursors("CockroachDB CCL v23.2.4 (aarch64-apple-darwin21.2)"));
    }

    #[test]
    fn strips_only_enclosing_parens() {
        assert_eq!(strip_outer_parens("(lower(code))"), "lower(code)");
        assert_eq!(strip_outer_parens("(a) + (b)"), "(a) + (b)");
        assert_eq!(strip_outer_parens("name"), "name");
    }

    #[test]
    fn reads_trigger_timing() {
        assert_eq!(
            trigger_timing("CREATE TRIGGER trg AFTER INSERT OR DELETE ON public.t FOR EACH ROW EXECUTE FUNCTION f()", "trg"),
            "AFTER INSERT OR DELETE"
        );
    }

    #[test]
    fn decodes_text_by_type() {
        assert_eq!(decode(Some("42"), Some(&Type::INT8)), Value::Int(42));
        assert_eq!(decode(Some("1.5"), Some(&Type::FLOAT8)), Value::Float(1.5));
        assert_eq!(decode(Some("t"), Some(&Type::BOOL)), Value::Bool(true));
        assert_eq!(
            decode(Some("\\xdead"), Some(&Type::BYTEA)),
            Value::Blob(vec![0xde, 0xad])
        );
        assert_eq!(decode(Some("12.50"), Some(&Type::NUMERIC)), Value::from("12.50"));
        assert_eq!(decode(Some("x"), None), Value::from("x"));
        assert_eq!(decode(None, Some(&Type::INT4)), Value::Null);
    }

    /// Enum types listed with their labels in order, and defined again,
    /// against `TM_TEST_POSTGRES`.
    #[test]
    fn enum_types_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_POSTGRES").ok() else {
            return;
        };
        let db = Postgres::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute(
            "DROP TYPE IF EXISTS tm_mood; CREATE TYPE tm_mood AS ENUM ('sad', 'ok'); \
             ALTER TYPE tm_mood ADD VALUE 'it''s fine' BEFORE 'ok'",
        )
        .unwrap();
        let objects = db.objects().unwrap();
        let mood = objects.iter().find(|o| o.kind == ObjectKind::Type && o.name == "tm_mood").unwrap();
        assert_eq!(mood.signature, "('sad', 'it''s fine', 'ok')");
        let definition = db.object_definition(mood).unwrap().unwrap();
        assert_eq!(definition, "CREATE TYPE \"public\".\"tm_mood\" AS ENUM ('sad', 'it''s fine', 'ok');");
        db.execute(&format!("DROP TYPE tm_mood; {definition} DROP TYPE tm_mood")).unwrap();
    }

    /// Indexes read with their method, keys' order, operator classes and
    /// collations, INCLUDE columns, condition, storage parameters and
    /// comment, against `TM_TEST_POSTGRES`.
    #[test]
    fn indexes_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_POSTGRES").ok() else {
            return;
        };
        let db = Postgres::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS tm_test_indexes; \
             CREATE TABLE tm_test_indexes (id bigserial PRIMARY KEY, email text UNIQUE, name text, \
               country text, created_at timestamptz, tags text[], gone timestamptz); \
             CREATE UNIQUE INDEX tm_live_email ON tm_test_indexes (lower(email)) WHERE gone IS NULL; \
             CREATE INDEX tm_country ON tm_test_indexes (country COLLATE \"C\" text_pattern_ops, created_at DESC NULLS LAST, \
               name NULLS FIRST) INCLUDE (email) WITH (fillfactor = 70); \
             CREATE INDEX tm_tags ON tm_test_indexes USING gin (tags); \
             COMMENT ON INDEX tm_tags IS 'Tag search'",
        )
        .unwrap();
        let table = TableInfo { schema: Some("public".into()), ..TableInfo::new("tm_test_indexes") };
        let indexes = db.indexes(&table).unwrap();
        let find = |name: &str| indexes.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("{name}")).clone();
        let pkey = &indexes[0];
        assert!(pkey.primary && pkey.keys.is_empty() && pkey.method.as_deref() == Some("btree"));
        let email = find("tm_test_indexes_email_key");
        assert!(email.constraint && email.unique);
        let live = find("tm_live_email");
        assert_eq!(live.columns, ["lower(email)"]);
        assert!(live.key(0).expression && !live.constraint);
        assert_eq!(live.predicate.as_deref(), Some("gone IS NULL"));
        let country = find("tm_country");
        assert_eq!(country.keys_text(), "country COLLATE C text_pattern_ops, created_at DESC NULLS LAST, name NULLS FIRST");
        assert_eq!(country.include, ["email"]);
        assert_eq!(country.params, ["fillfactor=70"]);
        let tags = find("tm_tags");
        assert_eq!((tags.method.as_deref(), tags.comment.as_deref()), (Some("gin"), Some("Tag search")));
        assert!(tags.keys.is_empty() && tags.include.is_empty() && tags.predicate.is_none());
        db.execute("DROP TABLE tm_test_indexes").unwrap();
    }

    /// Checks listed, added and dropped as the Structure view does, against
    /// `TM_TEST_POSTGRES`.
    #[test]
    fn checks_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_POSTGRES").ok() else {
            return;
        };
        let db = Postgres::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS tm_test_checks; \
             CREATE TABLE tm_test_checks (price numeric CHECK (price > 0), qty int, \
               CONSTRAINT qty_sane CHECK (qty BETWEEN 0 AND 100 AND qty <> price))",
        )
        .unwrap();
        let table = TableInfo { schema: Some("public".into()), ..TableInfo::new("tm_test_checks") };
        let names = |db: &Postgres| -> Vec<(String, Option<String>)> {
            db.checks(&table).unwrap().into_iter().map(|c| (c.name, c.column)).collect()
        };
        assert_eq!(names(&db), [("qty_sane".into(), None), ("tm_test_checks_price_check".into(), Some("price".into()))]);
        let checks = db.checks(&table).unwrap();
        assert!(checks[1].expression.starts_with("price > "), "{}", checks[1].expression);
        db.execute("ALTER TABLE \"public\".\"tm_test_checks\" ADD CONSTRAINT \"big\" CHECK (qty < 50)").unwrap();
        assert_eq!(names(&db)[0], ("big".into(), Some("qty".into())));
        db.execute("ALTER TABLE \"public\".\"tm_test_checks\" DROP CONSTRAINT \"big\"").unwrap();
        assert_eq!(names(&db).len(), 2);
        db.execute("DROP TABLE tm_test_checks").unwrap();
    }

    /// Runs against a real server when `TM_TEST_POSTGRES` holds a URL such as
    /// `postgres://postgres@localhost/postgres`.
    #[test]
    fn round_trip_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_POSTGRES").ok() else {
            return;
        };
        let config = ConnectionConfig::from_url(&url).unwrap();
        let db = Postgres::connect(&config).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS tm_test_child; DROP TABLE IF EXISTS tm_test; \
             CREATE TABLE tm_test (id int PRIMARY KEY, name text NOT NULL, n int, b bytea); \
             INSERT INTO tm_test (id, name, n, b) VALUES (1, 'a', 1, '\\x0102'), (2, 'b', NULL, NULL)",
        )
        .unwrap();
        let table = TableInfo {
            schema: Some("public".into()),
            ..TableInfo::new("tm_test")
        };
        let page = db.page(&table, None, Some(("id", true)), 10, 0).unwrap();
        assert_eq!(page.rows[0][0], Value::Int(1));
        assert_eq!(page.rows[0][3], Value::Blob(vec![1, 2]));
        let columns = db.columns(&table).unwrap();
        assert!(columns[0].primary_key && !columns[1].nullable);
        assert!(db.tables().unwrap().iter().any(|t| t.name == "tm_test"));
        let n = db
            .execute_in_transaction(&["UPDATE tm_test SET n = 5".into()])
            .unwrap();
        assert_eq!(n, 2);

        db.execute(
            "DROP TABLE IF EXISTS tm_test_child; \
             CREATE TABLE tm_test_child (id int PRIMARY KEY, \
               parent int REFERENCES tm_test (id) ON DELETE CASCADE, code text UNIQUE); \
             CREATE INDEX tm_test_child_lower ON tm_test_child (lower(code), parent)",
        )
        .unwrap();
        let child = TableInfo {
            schema: Some("public".into()),
            ..TableInfo::new("tm_test_child")
        };
        let indexes = db.indexes(&child).unwrap();
        assert!(indexes[0].primary && indexes[0].columns == ["id"]);
        let lower = indexes.iter().find(|i| i.name == "tm_test_child_lower").unwrap();
        assert_eq!(lower.columns, vec!["lower(code)", "parent"]);
        let keys = db.foreign_keys(&child).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!((keys[0].columns.as_slice(), keys[0].ref_columns.as_slice()), (&["parent".to_string()][..], &["id".to_string()][..]));
        assert_eq!(keys[0].ref_table.name, "tm_test");
        assert_eq!(keys[0].on_delete.as_deref(), Some("CASCADE"));
        let ddl = db.ddl(&child).unwrap().unwrap();
        assert!(ddl.starts_with("CREATE TABLE \"public\".\"tm_test_child\" ("), "{ddl}");
        let stats = db.stats(&table).unwrap();
        assert_eq!((stats.rows, stats.estimated), (Some(2), false));
        assert!(!db.databases().unwrap().is_empty());
        // Triggers and functions need PL/pgSQL, which CockroachDB lacks
        // before v24.
        if db.execute("CREATE OR REPLACE FUNCTION tm_touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$").is_ok() {
            db.execute("CREATE OR REPLACE TRIGGER tm_trg BEFORE INSERT OR UPDATE ON tm_test_child FOR EACH ROW EXECUTE FUNCTION tm_touch()").unwrap();
            let triggers = db.triggers(&child).unwrap();
            assert_eq!(triggers[0].timing, "BEFORE INSERT OR UPDATE");
            let objects = db.objects().unwrap();
            let function = objects.iter().find(|o| o.name == "tm_touch").unwrap();
            assert!(db.object_definition(function).unwrap().unwrap().to_uppercase().contains("RETURN NEW"));
            db.execute("DROP TRIGGER tm_trg ON tm_test_child").unwrap();
            db.execute("DROP FUNCTION tm_touch()").unwrap();
        }
        let plan = db.explain("SELECT * FROM tm_test WHERE id = 1").unwrap();
        assert!(!plan.rows.is_empty());
        assert!(ddl.contains("FOREIGN KEY (parent) REFERENCES tm_test(id) ON DELETE CASCADE"), "{ddl}");
        assert!(ddl.contains("CREATE INDEX tm_test_child_lower"), "{ddl}");
        db.execute("DROP TABLE tm_test_child; DROP TABLE tm_test").unwrap();
    }
}
