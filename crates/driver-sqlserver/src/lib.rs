//! Microsoft SQL Server and Azure SQL driver (TDS, via tiberius).
//!
//! Tiberius is async; the driver owns a small Tokio runtime and blocks on
//! it. Scripts are split on `;` and `GO` lines and sent one batch at a time,
//! so `CREATE PROCEDURE` can sit in the middle of a script.

use std::{sync::Mutex, time::Instant};

use anyhow::{Context as _, Result, bail};
use futures::TryStreamExt as _;
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, FromSql, QueryItem, ToSql};
use tm_core::{
    CheckInfo, ColumnInfo, ConnectionConfig, Database, Dialect, ForeignKey, IndexInfo, ObjectInfo, ObjectKind,
    QueryResult, TableInfo, TableKind, TableStats, TriggerInfo, Value,
};
use tokio::{net::TcpStream, runtime::Runtime};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt as _};

/// Rows a statement returns at most.
const MAX_ROWS: usize = 50_000;

type Connection = Client<Compat<TcpStream>>;

pub struct SqlServer {
    runtime: Runtime,
    client: Mutex<Connection>,
}

fn config(config: &ConnectionConfig) -> Result<Config> {
    let mut tds = Config::new();
    tds.host(if config.host.is_empty() { "127.0.0.1" } else { &config.host });
    tds.port(if config.port == 0 { 1433 } else { config.port });
    tds.authentication(AuthMethod::sql_server(&config.user, &config.password));
    tds.application_name("TableMinus");
    if !config.database.trim().is_empty() {
        tds.database(config.database.trim());
    }
    tds.encryption(match config.option("encrypt") {
        "" | "on" | "true" => EncryptionLevel::On,
        "off" | "false" => EncryptionLevel::Off,
        "required" | "strict" => EncryptionLevel::Required,
        other => bail!("unknown encryption setting {other:?} (use on, off or required)"),
    });
    if config.flag("trust_cert") {
        tds.trust_cert();
    }
    Ok(tds)
}

async fn open(tds: Config) -> Result<Connection> {
    let tcp = TcpStream::connect(tds.get_addr()).await.context("connecting")?;
    tcp.set_nodelay(true)?;
    match Client::connect(tds.clone(), tcp.compat_write()).await {
        Ok(client) => Ok(client),
        // Azure SQL sends clients on to the node that holds the database.
        Err(tiberius::error::Error::Routing { host, port }) => {
            let mut tds = tds;
            tds.host(&host);
            tds.port(port);
            let tcp = TcpStream::connect(tds.get_addr()).await?;
            tcp.set_nodelay(true)?;
            Ok(Client::connect(tds, tcp.compat_write()).await?)
        }
        Err(e) => Err(e.into()),
    }
}

impl SqlServer {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let tds = self::config(config)?;
        let client = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(15), open(tds))
                .await
                .map_err(|_| anyhow::anyhow!("timed out connecting"))?
        })?;
        Ok(Self {
            runtime,
            client: Mutex::new(client),
        })
    }

    /// Run one batch; returns every result set it produced, or the rows it
    /// changed when it produced none.
    fn batch(&self, client: &mut Connection, sql: &str) -> Result<Vec<QueryResult>> {
        self.runtime.block_on(async {
            // Writes go through `execute` to learn how many rows changed.
            if is_plain_write(sql) {
                let done = client.execute(sql, &[]).await?;
                return Ok(vec![QueryResult {
                    affected: Some(done.total()),
                    ..Default::default()
                }]);
            }
            let mut stream = client.simple_query(sql).await?;
            collect(&mut stream).await
        })
    }

    /// A parameterized catalog query, as text cells (NULL as "").
    fn strings(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Vec<Vec<String>>> {
        let mut client = self.client.lock().unwrap();
        self.runtime.block_on(async {
            let mut stream = client.query(sql, params).await?;
            let results = collect(&mut stream).await?;
            Ok(results
                .into_iter()
                .next()
                .map(|r| {
                    r.rows
                        .into_iter()
                        .map(|row| row.into_iter().map(|v| if v.is_null() { String::new() } else { v.to_string() }).collect())
                        .collect()
                })
                .unwrap_or_default())
        })
    }
}

/// INSERT, UPDATE, DELETE and MERGE without an OUTPUT clause return no rows.
fn is_plain_write(sql: &str) -> bool {
    let first = sql.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
    matches!(first.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE")
        && !sql.to_ascii_uppercase().split_whitespace().any(|w| w == "OUTPUT")
}

async fn collect(stream: &mut tiberius::QueryStream<'_>) -> Result<Vec<QueryResult>> {
    let mut results: Vec<QueryResult> = Vec::new();
    while let Some(item) = stream.try_next().await? {
        match item {
            QueryItem::Metadata(meta) => results.push(QueryResult {
                columns: meta.columns().iter().map(|c| c.name().to_string()).collect(),
                ..Default::default()
            }),
            QueryItem::Row(row) => {
                if let Some(result) = results.last_mut()
                    && result.rows.len() < MAX_ROWS
                {
                    result.rows.push(row.into_iter().map(|cell| value(&cell)).collect());
                }
            }
        }
    }
    Ok(results)
}

fn value(cell: &ColumnData<'static>) -> Value {
    fn or_null<T>(value: Option<T>, f: impl FnOnce(T) -> Value) -> Value {
        value.map(f).unwrap_or(Value::Null)
    }
    match cell {
        ColumnData::U8(v) => or_null(*v, |v| Value::Int(v as i64)),
        ColumnData::I16(v) => or_null(*v, |v| Value::Int(v as i64)),
        ColumnData::I32(v) => or_null(*v, |v| Value::Int(v as i64)),
        ColumnData::I64(v) => or_null(*v, Value::Int),
        ColumnData::F32(v) => or_null(*v, |v| Value::Float(v as f64)),
        ColumnData::F64(v) => or_null(*v, Value::Float),
        ColumnData::Bit(v) => or_null(*v, Value::Bool),
        ColumnData::String(v) => or_null(v.as_ref(), |v| Value::Text(v.to_string())),
        ColumnData::Guid(v) => or_null(*v, |v| Value::Text(v.to_string().to_uppercase())),
        ColumnData::Binary(v) => or_null(v.as_ref(), |v| Value::Blob(v.to_vec())),
        ColumnData::Numeric(v) => or_null(*v, |v| Value::Text(v.to_string())),
        ColumnData::Xml(v) => or_null(v.as_ref(), |v| Value::Text(v.to_string())),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            chrono::NaiveDateTime::from_sql(cell)
                .ok()
                .flatten()
                .map(|v| Value::Text(v.format("%Y-%m-%d %H:%M:%S%.f").to_string()))
                .unwrap_or(Value::Null)
        }
        ColumnData::Date(_) => chrono::NaiveDate::from_sql(cell)
            .ok()
            .flatten()
            .map(|v| Value::Text(v.to_string()))
            .unwrap_or(Value::Null),
        ColumnData::Time(_) => chrono::NaiveTime::from_sql(cell)
            .ok()
            .flatten()
            .map(|v| Value::Text(v.format("%H:%M:%S%.f").to_string()))
            .unwrap_or(Value::Null),
        ColumnData::DateTimeOffset(_) => chrono::DateTime::<chrono::FixedOffset>::from_sql(cell)
            .ok()
            .flatten()
            .map(|v| Value::Text(v.format("%Y-%m-%d %H:%M:%S%.f %:z").to_string()))
            .unwrap_or(Value::Null),
    }
}

/// `[schema].[name]`, for `OBJECT_ID`.
fn object_name(table: &TableInfo) -> String {
    Dialect::SqlServer.qualified(&TableInfo {
        schema: Some(table.schema.clone().unwrap_or_else(|| "dbo".into())),
        ..table.clone()
    })
}

/// `nvarchar(50)`, `decimal(10,2)`, `varbinary(max)` from sys.columns.
fn type_text(name: &str, max_length: i64, precision: i64, scale: i64) -> String {
    let length = |bytes: i64, per_char: i64| {
        if bytes == -1 {
            "max".to_string()
        } else {
            (bytes / per_char).to_string()
        }
    };
    match name {
        "nvarchar" | "nchar" => format!("{name}({})", length(max_length, 2)),
        "varchar" | "char" | "varbinary" | "binary" => format!("{name}({})", length(max_length, 1)),
        "decimal" | "numeric" => format!("{name}({precision},{scale})"),
        "datetime2" | "time" | "datetimeoffset" if scale != 7 => format!("{name}({scale})"),
        _ => name.to_string(),
    }
}

fn int(text: &str) -> i64 {
    text.parse().unwrap_or_default()
}

impl Database for SqlServer {
    fn dialect(&self) -> Dialect {
        Dialect::SqlServer
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        Ok(self
            .strings(
                "SELECT s.name, o.name, RTRIM(o.type) FROM sys.objects o \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
                 ORDER BY CASE WHEN s.name = 'dbo' THEN 0 ELSE 1 END, s.name, \
                          CASE WHEN o.type = 'V' THEN 1 ELSE 0 END, o.name",
                &[],
            )?
            .into_iter()
            .map(|row| TableInfo {
                schema: Some(row[0].clone()),
                name: row[1].clone(),
                kind: if row[2] == "V" { TableKind::View } else { TableKind::Table },
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let name = object_name(table);
        Ok(self
            .strings(
                "SELECT c.name, TYPE_NAME(c.user_type_id), c.max_length, c.precision, c.scale, \
                        c.is_nullable, dc.definition, \
                        CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END, c.is_identity, \
                        CAST(ep.value AS nvarchar(max)) \
                 FROM sys.columns c \
                 LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id \
                 LEFT JOIN sys.extended_properties ep ON ep.class = 1 AND ep.major_id = c.object_id \
                        AND ep.minor_id = c.column_id AND ep.name = 'MS_Description' \
                 LEFT JOIN (SELECT ic.object_id, ic.column_id FROM sys.indexes i \
                            JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                            WHERE i.is_primary_key = 1) pk \
                        ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
                 WHERE c.object_id = OBJECT_ID(@P1) ORDER BY c.column_id",
                &[&name],
            )?
            .into_iter()
            .map(|row| {
                let mut data_type = type_text(&row[1], int(&row[2]), int(&row[3]), int(&row[4]));
                if row[8] == "true" {
                    data_type.push_str(" IDENTITY");
                }
                ColumnInfo {
                    name: row[0].clone(),
                    data_type,
                    nullable: row[5] == "true",
                    default: (!row[6].is_empty()).then(|| row[6].clone()),
                    primary_key: row[7] == "1",
                    comment: tm_core::comment(Some(row[9].clone())),
                    ..Default::default()
                }
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let rows = self.strings(
            "SELECT i.name, i.is_unique, i.is_primary_key, c.name FROM sys.indexes i \
             JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
             JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
             WHERE i.object_id = OBJECT_ID(@P1) AND i.type > 0 AND ic.is_included_column = 0 \
             ORDER BY i.is_primary_key DESC, i.name, ic.key_ordinal",
            &[&object_name(table)],
        )?;
        let mut indexes: Vec<IndexInfo> = Vec::new();
        for row in rows {
            match indexes.last_mut() {
                Some(index) if index.name == row[0] => index.columns.push(row[3].clone()),
                _ => indexes.push(IndexInfo {
                    name: row[0].clone(),
                    unique: row[1] == "true",
                    primary: row[2] == "true",
                    columns: vec![row[3].clone()],
                    ..Default::default()
                }),
            }
        }
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let rows = self.strings(
            "SELECT fk.name, pc.name, rs.name, rt.name, rc.name, \
                    fk.update_referential_action_desc, fk.delete_referential_action_desc \
             FROM sys.foreign_keys fk \
             JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
             JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
             JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id \
             JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
             JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
             WHERE fk.parent_object_id = OBJECT_ID(@P1) ORDER BY fk.name, fkc.constraint_column_id",
            &[&object_name(table)],
        )?;
        let action = |text: &str| (text != "NO_ACTION").then(|| text.replace('_', " "));
        let mut keys: Vec<ForeignKey> = Vec::new();
        for row in rows {
            match keys.last_mut() {
                Some(key) if key.name == row[0] => {
                    key.columns.push(row[1].clone());
                    key.ref_columns.push(row[4].clone());
                }
                _ => keys.push(ForeignKey {
                    name: row[0].clone(),
                    columns: vec![row[1].clone()],
                    ref_table: TableInfo {
                        schema: Some(row[2].clone()),
                        ..TableInfo::new(row[3].clone())
                    },
                    ref_columns: vec![row[4].clone()],
                    on_update: action(&row[5]),
                    on_delete: action(&row[6]),
                    ..Default::default()
                }),
            }
        }
        Ok(keys)
    }

    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        Ok(self
            .strings(
                "SELECT t.name, OBJECT_DEFINITION(t.object_id), t.is_instead_of_trigger, \
                        STUFF((SELECT ', ' + te.type_desc FROM sys.trigger_events te \
                               WHERE te.object_id = t.object_id FOR XML PATH('')), 1, 2, '') \
                 FROM sys.triggers t WHERE t.parent_id = OBJECT_ID(@P1) ORDER BY t.name",
                &[&object_name(table)],
            )?
            .into_iter()
            .map(|row| TriggerInfo {
                name: row[0].clone(),
                timing: format!("{} {}", if row[2] == "true" { "INSTEAD OF" } else { "AFTER" }, row[3]),
                definition: (!row[1].is_empty()).then(|| row[1].trim().to_string()),
            })
            .collect())
    }

    fn checks(&self, table: &TableInfo) -> Result<Vec<CheckInfo>> {
        Ok(self
            .strings(
                "SELECT k.name, k.definition, COALESCE(c.name, '') FROM sys.check_constraints k \
                 LEFT JOIN sys.columns c ON c.object_id = k.parent_object_id AND c.column_id = k.parent_column_id \
                 WHERE k.parent_object_id = OBJECT_ID(@P1) ORDER BY k.name",
                &[&object_name(table)],
            )?
            .into_iter()
            .map(|row| CheckInfo {
                name: row[0].clone(),
                expression: tm_core::check_condition(&row[1]),
                column: (!row[2].is_empty()).then(|| row[2].clone()),
            })
            .collect())
    }

    /// SQL Server has no `SHOW CREATE TABLE`; this builds one from the
    /// catalog. Views come straight from their definition.
    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let name = object_name(table);
        if table.kind == TableKind::View {
            let rows = self.strings("SELECT OBJECT_DEFINITION(OBJECT_ID(@P1))", &[&name])?;
            return Ok(rows.into_iter().next().map(|r| r[0].trim().to_string()));
        }
        let d = Dialect::SqlServer;
        let columns = self.columns(table)?;
        let mut lines: Vec<String> = columns
            .iter()
            .map(|c| {
                let data_type = c.data_type.replace(" IDENTITY", " IDENTITY(1,1)");
                let mut line = format!("  {} {data_type}", d.quote_ident(&c.name));
                if let Some(default) = &c.default {
                    line.push_str(&format!(" DEFAULT {default}"));
                }
                line.push_str(if c.nullable { " NULL" } else { " NOT NULL" });
                line
            })
            .collect();
        let indexes = self.indexes(table)?;
        let cols = |names: &[String]| names.iter().map(|n| d.quote_ident(n)).collect::<Vec<_>>().join(", ");
        for index in indexes.iter().filter(|i| i.primary) {
            lines.push(format!("  CONSTRAINT {} PRIMARY KEY ({})", d.quote_ident(&index.name), cols(&index.columns)));
        }
        for key in self.foreign_keys(table)? {
            let mut line = format!(
                "  CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                d.quote_ident(&key.name),
                cols(&key.columns),
                d.qualified(&key.ref_table),
                cols(&key.ref_columns)
            );
            if let Some(action) = &key.on_delete {
                line.push_str(&format!(" ON DELETE {action}"));
            }
            if let Some(action) = &key.on_update {
                line.push_str(&format!(" ON UPDATE {action}"));
            }
            lines.push(line);
        }
        let mut ddl = format!("CREATE TABLE {name} (\n{}\n);", lines.join(",\n"));
        for index in indexes.iter().filter(|i| !i.primary) {
            ddl.push_str(&format!(
                "\nCREATE {}INDEX {} ON {name} ({});",
                if index.unique { "UNIQUE " } else { "" },
                d.quote_ident(&index.name),
                cols(&index.columns)
            ));
        }
        Ok(Some(ddl))
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let name = object_name(table);
        let comment = self
            .strings(
                "SELECT CAST(value AS nvarchar(max)) FROM sys.extended_properties \
                 WHERE major_id = OBJECT_ID(@P1) AND minor_id = 0 AND name = 'MS_Description'",
                &[&name],
            )
            .ok()
            .and_then(|rows| rows.into_iter().next())
            .map(|r| r[0].clone());
        // Needs VIEW DATABASE STATE; fall back to counting.
        // Data as sp_spaceused counts it: the heap's or clustered index's
        // pages, and every index's large values; the rest is indexes.
        let sizes = self.strings(
            "SELECT SUM(CASE WHEN index_id IN (0, 1) THEN row_count ELSE 0 END), SUM(used_page_count) * 8192, \
                    SUM(CASE WHEN index_id IN (0, 1) \
                        THEN in_row_data_page_count + lob_used_page_count + row_overflow_used_page_count \
                        ELSE lob_used_page_count + row_overflow_used_page_count END) * 8192 \
             FROM sys.dm_db_partition_stats WHERE object_id = OBJECT_ID(@P1)",
            &[&name],
        );
        match sizes.ok().and_then(|rows| rows.into_iter().next()).filter(|r| !r[0].is_empty()) {
            Some(row) => {
                let used: Option<u64> = row[1].parse().ok();
                let data: Option<u64> = row[2].parse().ok();
                Ok(TableStats {
                    rows: row[0].parse().ok(),
                    estimated: false,
                    size_bytes: used,
                    data_bytes: data,
                    index_bytes: used.zip(data).map(|(used, data)| used.saturating_sub(data)),
                    comment,
                    ..Default::default()
                })
            }
            None => Ok(TableStats {
                rows: Some(self.count(table, None)?),
                comment,
                ..Default::default()
            }),
        }
    }

    fn databases(&self) -> Result<Vec<String>> {
        Ok(self
            .strings("SELECT name FROM sys.databases WHERE HAS_DBACCESS(name) = 1 ORDER BY name", &[])?
            .into_iter()
            .map(|r| r[0].clone())
            .collect())
    }

    fn schemas(&self) -> Result<Vec<String>> {
        // Ids from 16384 are the fixed database roles' schemas (db_owner…).
        Ok(self
            .strings(
                "SELECT name FROM sys.schemas \
                 WHERE schema_id < 16384 AND name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest') \
                 ORDER BY CASE WHEN name = 'dbo' THEN 0 ELSE 1 END, name",
                &[],
            )?
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .collect())
    }

    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        Ok(self
            .strings(
                "SELECT s.name, o.name, RTRIM(o.type), o.object_id, \
                        STUFF((SELECT ', ' + p.name + ' ' + TYPE_NAME(p.user_type_id) FROM sys.parameters p \
                               WHERE p.object_id = o.object_id AND p.parameter_id > 0 \
                               ORDER BY p.parameter_id FOR XML PATH('')), 1, 2, '') \
                 FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE o.type IN ('P', 'FN', 'IF', 'TF', 'SO') AND o.is_ms_shipped = 0 \
                 ORDER BY s.name, o.name",
                &[],
            )?
            .into_iter()
            .map(|row| ObjectInfo {
                schema: Some(row[0].clone()),
                name: row[1].clone(),
                kind: match row[2].as_str() {
                    "P" => ObjectKind::Procedure,
                    "SO" => ObjectKind::Sequence,
                    _ => ObjectKind::Function,
                },
                signature: if row[2] == "SO" { String::new() } else { format!("({})", row[4]) },
                id: row[3].clone(),
            })
            .collect())
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let id: i32 = object.id.parse().context("bad object id")?;
        if object.kind == ObjectKind::Sequence {
            let rows = self.strings(
                "SELECT TYPE_NAME(user_type_id), CAST(start_value AS nvarchar(40)), CAST(increment AS nvarchar(40)) \
                 FROM sys.sequences WHERE object_id = @P1",
                &[&id],
            )?;
            return Ok(rows.into_iter().next().map(|r| {
                format!(
                    "CREATE SEQUENCE {} AS {} START WITH {} INCREMENT BY {};",
                    Dialect::SqlServer.qualified(&TableInfo {
                        schema: object.schema.clone(),
                        ..TableInfo::new(object.name.clone())
                    }),
                    r[0],
                    r[1],
                    r[2]
                )
            }));
        }
        let rows = self.strings("SELECT OBJECT_DEFINITION(@P1)", &[&id])?;
        Ok(rows.into_iter().next().map(|r| r[0].trim().to_string()).filter(|d| !d.is_empty()))
    }

    /// The estimated plan, as text (`SET SHOWPLAN_TEXT`): the statement is
    /// compiled, not run.
    fn explain(&self, statement: &str) -> Result<QueryResult> {
        let mut client = self.client.lock().unwrap();
        self.batch(&mut client, "SET SHOWPLAN_TEXT ON")?;
        let plan = self.runtime.block_on(async {
            let mut stream = client.simple_query(statement).await?;
            collect(&mut stream).await
        });
        self.batch(&mut client, "SET SHOWPLAN_TEXT OFF")?;
        Ok(plan?.pop().unwrap_or_default())
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut client = self.client.lock().unwrap();
        let mut last = QueryResult::default();
        let mut affected = 0;
        // Whole batches: a `DECLARE` must reach the server with the
        // statements that use it.
        for range in tm_sql::batches(sql, Dialect::SqlServer) {
            for result in self.batch(&mut client, &sql[range])? {
                if result.has_rows() {
                    last = result;
                } else {
                    affected += result.affected.unwrap_or(0);
                }
            }
        }
        if !last.has_rows() {
            last.affected = Some(affected);
        }
        last.elapsed = started.elapsed();
        Ok(last)
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut client = self.client.lock().unwrap();
        self.batch(&mut client, "BEGIN TRANSACTION")?;
        let mut affected = 0;
        for statement in statements {
            match self.batch(&mut client, statement) {
                Ok(results) => affected += results.iter().filter_map(|r| r.affected).sum::<u64>(),
                Err(e) => {
                    self.batch(&mut client, "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION").ok();
                    return Err(e.context(format!("running {statement}")));
                }
            }
        }
        self.batch(&mut client, "COMMIT TRANSACTION")?;
        Ok(affected)
    }
}

/// What the server said, where `err` is a refusal from it: without the
/// driver's `Token error: '…' on server … (code: 208, state: 1, class: 16)`.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    let said = match err.downcast_ref::<tiberius::error::Error>() {
        Some(tiberius::error::Error::Server(said)) => said,
        _ => err.downcast_ref::<tiberius::error::TokenError>()?,
    };
    Some(tm_core::ServerError {
        message: said.message().to_string(),
        code: Some(said.code().to_string()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_types() {
        assert_eq!(type_text("nvarchar", 100, 0, 0), "nvarchar(50)");
        assert_eq!(type_text("varbinary", -1, 0, 0), "varbinary(max)");
        assert_eq!(type_text("decimal", 9, 10, 2), "decimal(10,2)");
        assert_eq!(type_text("datetime2", 8, 27, 7), "datetime2");
        assert_eq!(type_text("datetime2", 6, 19, 0), "datetime2(0)");
        assert_eq!(type_text("int", 4, 10, 0), "int");
    }

    #[test]
    fn tells_writes_from_queries() {
        assert!(is_plain_write("UPDATE t SET a = 1"));
        assert!(!is_plain_write("DELETE FROM t OUTPUT deleted.id"));
        assert!(!is_plain_write("SELECT 1"));
        assert!(!is_plain_write("EXEC sp_who"));
    }

    /// Checks listed, added and dropped as the Structure view does, against
    /// `TM_TEST_SQLSERVER`.
    #[test]
    fn checks_against_a_live_server() {
        let Ok(url) = std::env::var("TM_TEST_SQLSERVER") else {
            return;
        };
        let mut config = ConnectionConfig::from_url(&url).unwrap();
        config.options.insert("trust_cert".into(), "true".into());
        let db = SqlServer::connect(&config).unwrap();
        db.execute(
            "IF OBJECT_ID('tm_checks') IS NOT NULL DROP TABLE tm_checks;\n\
             CREATE TABLE tm_checks (price int CONSTRAINT price_ok CHECK (price > 0), qty int, \
               CONSTRAINT qty_ok CHECK (qty < price * 10))",
        )
        .unwrap();
        let table = TableInfo { schema: Some("dbo".into()), ..TableInfo::new("tm_checks") };
        let found = |db: &SqlServer| -> Vec<(String, String, Option<String>)> {
            db.checks(&table).unwrap().into_iter().map(|c| (c.name, c.expression, c.column)).collect()
        };
        assert_eq!(
            found(&db),
            [
                ("price_ok".into(), "[price]>(0)".into(), Some("price".into())),
                ("qty_ok".into(), "[qty]<[price]*(10)".into(), None),
            ]
        );
        db.execute("ALTER TABLE [dbo].[tm_checks] ADD CONSTRAINT [big] CHECK (qty < 50)").unwrap();
        assert_eq!(found(&db)[0].0, "big");
        db.execute("ALTER TABLE [dbo].[tm_checks] DROP CONSTRAINT [big]").unwrap();
        assert_eq!(found(&db).len(), 2);
        db.execute("DROP TABLE tm_checks").unwrap();
    }

    /// Runs against a real server when `TM_TEST_SQLSERVER` holds a URL such
    /// as `sqlserver://sa:Pass@localhost:1433/master`.
    #[test]
    fn round_trip_against_a_live_server() {
        let Ok(url) = std::env::var("TM_TEST_SQLSERVER") else {
            return;
        };
        let mut config = ConnectionConfig::from_url(&url).unwrap();
        config.options.insert("trust_cert".into(), "true".into());
        let db = SqlServer::connect(&config).unwrap();
        db.execute(
            "IF OBJECT_ID('tm_child') IS NOT NULL DROP TABLE tm_child;\n\
             IF OBJECT_ID('tm_test') IS NOT NULL DROP TABLE tm_test;\n\
             CREATE TABLE tm_test (id int IDENTITY PRIMARY KEY, name nvarchar(40) NOT NULL DEFAULT N'x', \
               score decimal(6,2), at datetime2, flag bit, data varbinary(10), uid uniqueidentifier);\n\
             CREATE TABLE tm_child (id int PRIMARY KEY, parent int REFERENCES tm_test (id) ON DELETE CASCADE);\n\
             CREATE INDEX tm_child_parent ON tm_child (parent)\n\
             GO\n\
             CREATE TRIGGER tm_trg ON tm_child AFTER INSERT, UPDATE AS BEGIN SET NOCOUNT ON; END",
        )
        .unwrap();
        let inserted = db
            .execute("INSERT INTO tm_test (name, score, at, flag, data) VALUES (N'Ada ✓', 1.5, '2026-01-02T03:04:05', 1, 0x01FF), (N'Bob', NULL, NULL, 0, NULL)")
            .unwrap();
        assert_eq!(inserted.affected, Some(2));
        let table = TableInfo {
            schema: Some("dbo".into()),
            ..TableInfo::new("tm_test")
        };
        let page = db.page(&table, None, Some(("id", true)), 10, 0).unwrap();
        assert_eq!(page.rows[0][..6], [
            Value::Int(1),
            Value::from("Ada ✓"),
            Value::from("1.50"),
            Value::from("2026-01-02 03:04:05"),
            Value::Bool(true),
            Value::Blob(vec![1, 255]),
        ]);
        assert_eq!(db.count(&table, Some("flag = 0")).unwrap(), 1);
        let columns = db.columns(&table).unwrap();
        assert_eq!(columns[0].data_type, "int IDENTITY");
        assert!(columns[0].primary_key && !columns[1].nullable);
        assert_eq!(columns[1].data_type, "nvarchar(40)");
        assert_eq!(columns[1].default.as_deref(), Some("(N'x')"));
        assert!(db.tables().unwrap().iter().any(|t| t.name == "tm_test"));
        let child = TableInfo { schema: Some("dbo".into()), ..TableInfo::new("tm_child") };
        assert_eq!(db.foreign_keys(&child).unwrap()[0].on_delete.as_deref(), Some("CASCADE"));
        assert!(db.indexes(&child).unwrap().iter().any(|i| i.name == "tm_child_parent" && i.columns == ["parent"]));
        let triggers = db.triggers(&child).unwrap();
        assert_eq!(triggers[0].timing, "AFTER INSERT, UPDATE");
        let ddl = db.ddl(&child).unwrap().unwrap();
        assert!(ddl.contains("FOREIGN KEY ([parent]) REFERENCES [dbo].[tm_test] ([id]) ON DELETE CASCADE"), "{ddl}");
        assert_eq!(db.stats(&table).unwrap().rows, Some(2));
        assert!(db.databases().unwrap().contains(&"master".to_string()));
        let plan = db.explain("SELECT * FROM tm_test WHERE id = 1").unwrap();
        assert!(!plan.rows.is_empty());

        let n = db.execute_in_transaction(&["UPDATE tm_test SET score = 2".into()]).unwrap();
        assert_eq!(n, 2);
        let err = db.execute_in_transaction(&["DELETE FROM tm_test".into(), "SELECT * FROM nope".into()]);
        assert!(err.is_err());
        assert_eq!(db.count(&table, None).unwrap(), 2, "rolled back");
        db.execute("DROP TABLE tm_child; DROP TABLE tm_test").unwrap();
    }
}
