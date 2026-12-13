//! MySQL and MariaDB driver (pure Rust client, text protocol), also for
//! SingleStore, which speaks MySQL's protocol and has no foreign keys,
//! triggers or checks to ask about.

use std::{sync::Mutex, time::Instant};

use anyhow::{Context as _, Result};
use mysql::{
    Conn, Opts, OptsBuilder, SslOpts, TxOpts,
    consts::ColumnType,
    prelude::Queryable,
};
use tm_core::{
    CheckInfo, ColumnInfo, ConnectionConfig, Database, Dialect, Driver, ForeignKey, IndexInfo, IndexKey, ObjectInfo,
    ObjectKind, QueryResult, TableChoices, TableColumns, TableInfo, TableKind, TableOptions, TableStats, TriggerInfo, Value,
};

/// `character_set` of binary columns (BLOB, VARBINARY, BINARY).
const BINARY_CHARSET: u16 = 63;

pub struct Mysql {
    /// MySQL (MariaDB alike) or SingleStore.
    engine: Driver,
    conn: Mutex<Conn>,
    opts: Opts,
    connection_id: u32,
}

impl Mysql {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        let host = if config.host.is_empty() {
            "127.0.0.1"
        } else {
            &config.host
        };
        let builder = OptsBuilder::new()
            .ip_or_hostname(Some(host))
            .tcp_port(if config.port == 0 { 3306 } else { config.port })
            .user(Some(&config.user))
            .pass((!config.password.is_empty()).then_some(&config.password))
            .db_name((!config.database.is_empty()).then_some(&config.database))
            .socket((!config.option("socket").is_empty()).then(|| config.option("socket")))
            .tcp_connect_timeout(Some(std::time::Duration::from_secs(10)))
            // Compressed (zlib) where the server offers it, as a migration
            // asks: far fewer bytes over a slow link, for a little CPU.
            .compress(config.flag("compress").then(mysql::Compression::default));
        let ssl = ssl_opts(config)?;
        let (engine, connecting) = (config.driver, format!("connecting to {}", config.driver.label()));
        let opts: Opts = builder.clone().ssl_opts(ssl.clone()).into();
        let conn = match Conn::new(opts.clone()) {
            Ok(conn) => conn,
            // `prefer`: TLS when the server has it, as libmysqlclient does.
            Err(_) if config.option("sslmode") == "prefer" => {
                let plain: Opts = builder.ssl_opts(None::<SslOpts>).into();
                let conn = Conn::new(plain.clone()).context(connecting)?;
                return Ok(Self {
                    engine,
                    connection_id: conn.connection_id(),
                    conn: Mutex::new(conn),
                    opts: plain,
                });
            }
            Err(e) => return Err(anyhow::Error::new(e).context(connecting)),
        };
        Ok(Self {
            engine,
            connection_id: conn.connection_id(),
            conn: Mutex::new(conn),
            opts,
        })
    }
}

impl Mysql {
    fn singlestore(&self) -> bool {
        self.engine == Driver::SingleStore
    }
}

/// The next AUTO_INCREMENT value SHOW CREATE TABLE gives, from the table
/// options after its columns (`) ENGINE=InnoDB AUTO_INCREMENT=4 …`).
fn next_auto_increment(ddl: &str) -> Option<u64> {
    let options = &ddl[ddl.rfind("\n)")?..];
    let at = options.find(" AUTO_INCREMENT=")? + " AUTO_INCREMENT=".len();
    options[at..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Whether the server shows defaults as SQL: MariaDB from 10.2.7
/// (`'text'`, `NULL`, `current_timestamp()`); MySQL shows literals bare.
fn sql_defaults(version: &str) -> bool {
    if !version.to_ascii_lowercase().contains("mariadb") {
        return false;
    }
    let numbers: Vec<u32> =
        version.split(['.', '-']).take(3).map(|n| n.parse().unwrap_or(0)).collect();
    numbers >= vec![10, 2, 7]
}

/// The default as SQL, from what information_schema shows of it (`raw`,
/// with `extra`): MySQL shows a literal bare (`male`, `0`, `2024-01-01`)
/// and marks an expression `DEFAULT_GENERATED`, its quotes escaped.
fn default_sql(raw: Option<String>, extra: &str, data_type: &str, sql_defaults: bool) -> Option<String> {
    let raw = raw?;
    if sql_defaults {
        return (!raw.trim().eq_ignore_ascii_case("NULL")).then_some(raw);
    }
    let ty = data_type.trim().to_ascii_lowercase();
    if extra.to_ascii_lowercase().contains("default_generated") {
        let expression = shown_expression(raw);
        // `CURRENT_TIMESTAMP(3)` and its like are written bare, as ever.
        return Some(if is_now(&expression) { expression } else { format!("({expression})") });
    }
    let temporal = ["date", "time", "year"].iter().any(|t| ty.starts_with(t));
    let numeric = ["int", "tinyint", "smallint", "mediumint", "bigint", "dec", "numeric", "fixed", "float", "double", "real", "bool", "year"]
        .iter()
        .any(|t| ty.starts_with(t));
    let upper = raw.trim().to_ascii_uppercase();
    let bare = (temporal && is_now(&raw))
        || (numeric && is_number(raw.trim()))
        || (ty.starts_with("bit") && upper.starts_with("B'"))
        || ((ty.starts_with("binary") || ty.starts_with("varbinary")) && upper.starts_with("0X"));
    Some(if bare { raw.trim().to_string() } else { tm_core::Dialect::Mysql.quote_str(&raw) })
}

/// `CURRENT_TIMESTAMP`, `now()`, `CURRENT_TIMESTAMP(3)` and the like.
fn is_now(expression: &str) -> bool {
    let upper = expression.trim().to_ascii_uppercase();
    let name = match upper.strip_suffix(')').and_then(|e| e.split_once('(')) {
        Some((name, digits)) if digits.chars().all(|c| c.is_ascii_digit()) => name.trim_end(),
        Some(_) => return false,
        None => upper.as_str(),
    };
    ["CURRENT_TIMESTAMP", "NOW", "LOCALTIME", "LOCALTIMESTAMP", "CURRENT_DATE", "CURDATE", "CURRENT_TIME", "CURTIME", "UTC_TIMESTAMP"]
        .contains(&name)
}

fn is_number(text: &str) -> bool {
    let text = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (text, None),
    };
    let digits = mantissa.replacen('.', "", 1);
    !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
        && exponent.is_none_or(|e| {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())
        })
}

/// The rest of a column's definition, as SQL after its type: `COLLATE`
/// (passed only where not the table's), the generated column's
/// expression, `AUTO_INCREMENT`, `ON UPDATE …`, `INVISIBLE`, from
/// information_schema's `EXTRA` and `GENERATION_EXPRESSION`.
fn extra_sql(extra: &str, generation: Option<&str>, collation: Option<&str>) -> Option<String> {
    let lower = extra.to_ascii_lowercase();
    let words: Vec<&str> = extra.split_whitespace().collect();
    let mut parts = Vec::new();
    if let Some(collation) = collation {
        parts.push(format!("COLLATE {collation}"));
    }
    let stored = lower.contains("stored generated") || lower.contains("persistent generated");
    if let Some(expression) = generation.map(str::trim).filter(|e| !e.is_empty())
        && (stored || lower.contains("virtual generated"))
    {
        let kind = if stored { "STORED" } else { "VIRTUAL" };
        parts.push(format!("GENERATED ALWAYS AS ({}) {kind}", shown_expression(expression.to_string())));
    }
    if lower.contains("auto_increment") {
        parts.push("AUTO_INCREMENT".into());
    }
    if let Some(at) = words.windows(3).position(|w| w[0].eq_ignore_ascii_case("on") && w[1].eq_ignore_ascii_case("update")) {
        parts.push(format!("ON UPDATE {}", words[at + 2]));
    }
    if words.iter().any(|w| w.eq_ignore_ascii_case("invisible")) {
        parts.push("INVISIBLE".into());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// An expression as information_schema shows it. MySQL 8 shows a
/// generated column's, and an expression default's, with every quote
/// escaped (`_utf8mb4\'x\'`); then one level of escapes comes off.
/// MariaDB's, and expressions without strings, are as written.
fn shown_expression(shown: String) -> String {
    let chars: Vec<char> = shown.chars().collect();
    let escaped =
        chars.contains(&'\'') && chars.iter().enumerate().all(|(i, &c)| c != '\'' || (i > 0 && chars[i - 1] == '\\'));
    if !escaped {
        return shown;
    }
    let mut out = String::with_capacity(shown.len());
    let mut chars = chars.into_iter().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('\'' | '\\')) {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

/// TLS as `sslmode` asks: off unless set; `prefer` and `require` encrypt
/// without checking the certificate, `verify` checks it (against
/// `sslrootcert` when given).
fn ssl_opts(config: &ConnectionConfig) -> Result<Option<SslOpts>> {
    let root = config.option("sslrootcert");
    let opts = |verify: bool| {
        let mut opts = SslOpts::default()
            .with_danger_accept_invalid_certs(!verify)
            .with_danger_skip_domain_validation(!verify);
        if !root.is_empty() {
            opts = opts.with_root_cert_path(Some(std::path::PathBuf::from(root)));
        }
        opts
    };
    Ok(match config.option("sslmode") {
        "" | "disable" | "disabled" => None,
        "prefer" | "preferred" | "require" | "required" => Some(opts(false)),
        "verify" | "verify-ca" | "verify-full" | "verify_identity" => Some(opts(true)),
        other => anyhow::bail!("unknown sslmode {other:?} (use disable, prefer, require or verify)"),
    })
}

/// What a run of statements left: the last result with rows, and how many
/// rows the statements changed.
#[derive(Default)]
struct Ran {
    last: QueryResult,
    affected: u64,
}

impl Ran {
    /// Run one statement, keeping at most `keep` rows of each result: the
    /// rest are read off the wire and let go.
    fn run(&mut self, conn: &mut Conn, statement: &str, keep: usize) -> Result<()> {
        let mut result = conn.query_iter(statement)?;
        while let Some(set) = result.iter() {
            let columns: Vec<mysql::Column> = set.columns().as_ref().to_vec();
            self.affected += set.affected_rows();
            let mut rows = Vec::new();
            for row in set {
                let row = row?;
                if rows.len() < keep {
                    rows.push(row.unwrap().into_iter().zip(&columns).map(|(value, column)| decode(value, column)).collect());
                }
            }
            if !columns.is_empty() {
                self.last = QueryResult {
                    columns: columns.iter().map(|c| c.name_str().into_owned()).collect(),
                    rows,
                    affected: None,
                    elapsed: Default::default(),
                };
            }
        }
        Ok(())
    }

    fn finish(mut self, started: Instant) -> QueryResult {
        if !self.last.has_rows() {
            self.last.affected = Some(self.affected);
        }
        self.last.elapsed = started.elapsed();
        self.last
    }
}

fn decode(value: mysql::Value, column: &mysql::Column) -> Value {
    use ColumnType::*;
    match value {
        mysql::Value::NULL => Value::Null,
        mysql::Value::Bytes(bytes) => match column.column_type() {
            MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_YEAR => std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| text.parse().ok())
                .map(Value::Int)
                // UNSIGNED BIGINT past i64::MAX stays exact as text.
                .unwrap_or_else(|| Value::Text(String::from_utf8_lossy(&bytes).into_owned())),
            MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| text.parse().ok())
                .map(Value::Float)
                .unwrap_or_else(|| Value::Text(String::from_utf8_lossy(&bytes).into_owned())),
            MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB
            | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_STRING
            | MYSQL_TYPE_VARCHAR | MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_BIT
                if column.character_set() == BINARY_CHARSET =>
            {
                Value::Blob(bytes)
            }
            _ => Value::Text(String::from_utf8_lossy(&bytes).into_owned()),
        },
        mysql::Value::Int(v) => Value::Int(v),
        mysql::Value::UInt(v) => i64::try_from(v)
            .map(Value::Int)
            .unwrap_or_else(|_| Value::Text(v.to_string())),
        mysql::Value::Float(v) => Value::Float(v as f64),
        mysql::Value::Double(v) => Value::Float(v),
        other => Value::Text(other.as_sql(true).trim_matches('\'').to_string()),
    }
}

impl Database for Mysql {
    fn dialect(&self) -> Dialect {
        Dialect::Mysql
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        let mut conn = self.conn.lock().unwrap();
        let rows: Vec<(String, String)> = conn.query(
            "SELECT CAST(TABLE_NAME AS CHAR), CAST(TABLE_TYPE AS CHAR) \
             FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() \
             ORDER BY TABLE_TYPE = 'VIEW', TABLE_NAME",
        )?;
        Ok(rows
            .into_iter()
            .map(|(name, kind)| TableInfo {
                schema: None,
                name,
                kind: if kind == "VIEW" {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let mut conn = self.conn.lock().unwrap();
        let params = (table.schema.clone(), table.name.clone());
        type Row = (
            String,
            String,
            String,
            Option<String>,
            String,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        );
        // GENERATION_EXPRESSION: MySQL 5.7 and MariaDB 10.2 on.
        let full: std::result::Result<Vec<Row>, _> = conn.exec(
            "SELECT CAST(c.COLUMN_NAME AS CHAR), CAST(c.COLUMN_TYPE AS CHAR), CAST(c.IS_NULLABLE AS CHAR), \
                    CAST(c.COLUMN_DEFAULT AS CHAR), CAST(c.COLUMN_KEY AS CHAR), CAST(c.COLUMN_COMMENT AS CHAR), \
                    CAST(c.EXTRA AS CHAR), CAST(c.GENERATION_EXPRESSION AS CHAR), CAST(c.COLLATION_NAME AS CHAR), \
                    CAST(t.TABLE_COLLATION AS CHAR), CAST(VERSION() AS CHAR) \
             FROM information_schema.COLUMNS c \
             LEFT JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
             WHERE c.TABLE_SCHEMA = COALESCE(?, DATABASE()) AND c.TABLE_NAME = ? \
             ORDER BY c.ORDINAL_POSITION",
            params.clone(),
        );
        let rows = match full {
            Ok(rows) => rows,
            Err(_) => {
                let rows: Vec<(String, String, String, Option<String>, String, Option<String>, String)> = conn.exec(
                    "SELECT CAST(COLUMN_NAME AS CHAR), CAST(COLUMN_TYPE AS CHAR), CAST(IS_NULLABLE AS CHAR), \
                            CAST(COLUMN_DEFAULT AS CHAR), CAST(COLUMN_KEY AS CHAR), CAST(COLUMN_COMMENT AS CHAR), \
                            CAST(EXTRA AS CHAR) \
                     FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ? \
                     ORDER BY ORDINAL_POSITION",
                    params,
                )?;
                rows.into_iter()
                    .map(|(a, b, c, d, e, f, g)| (a, b, c, d, e, f, g, None, None, None, String::new()))
                    .collect()
            }
        };
        Ok(rows
            .into_iter()
            .map(|(name, data_type, nullable, default, key, comment, extra, generation, collation, table_collation, version)| {
                let default = default_sql(default, &extra, &data_type, sql_defaults(&version));
                let collation = collation.filter(|c| table_collation.as_ref().is_some_and(|t| t != c));
                ColumnInfo {
                    name,
                    nullable: nullable == "YES",
                    default,
                    primary_key: key == "PRI",
                    comment: tm_core::comment(comment),
                    extra: extra_sql(&extra, generation.as_deref(), collation.as_deref()),
                    data_type,
                }
            })
            .collect())
    }

    /// The current database's, as `tables` lists them.
    fn all_columns(&self) -> Result<Option<Vec<TableColumns>>> {
        let mut conn = self.conn.lock().unwrap();
        let rows: Vec<(String, String, String)> = conn.query(
            "SELECT CAST(TABLE_NAME AS CHAR), CAST(COLUMN_NAME AS CHAR), CAST(COLUMN_TYPE AS CHAR) \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() \
             ORDER BY TABLE_NAME, ORDINAL_POSITION",
        )?;
        Ok(Some(tm_core::group_columns(rows.into_iter().map(|(table, name, data_type)| (None, table, name, data_type)))))
    }

    /// The current database's tables', as `tables` lists them.
    fn all_foreign_keys(&self) -> Result<Option<Vec<(TableInfo, ForeignKey)>>> {
        if self.singlestore() {
            return Ok(Some(Vec::new()));
        }
        let mut conn = self.conn.lock().unwrap();
        let rows: Vec<(String, String, String, Option<String>, String, String)> = conn.query(
            "SELECT CAST(TABLE_NAME AS CHAR), CAST(CONSTRAINT_NAME AS CHAR), CAST(COLUMN_NAME AS CHAR), \
                    CAST(IF(REFERENCED_TABLE_SCHEMA = DATABASE(), NULL, REFERENCED_TABLE_SCHEMA) AS CHAR), \
                    CAST(REFERENCED_TABLE_NAME AS CHAR), CAST(REFERENCED_COLUMN_NAME AS CHAR) \
             FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION",
        )?;
        let mut keys: Vec<(TableInfo, ForeignKey)> = Vec::new();
        // A key's columns, wherever its rows came (names may sort without case).
        let mut at: std::collections::HashMap<(String, String), usize> = std::collections::HashMap::new();
        for (table, name, column, ref_schema, ref_table, ref_column) in rows {
            let ix = *at.entry((table.clone(), name.clone())).or_insert_with(|| {
                let key = ForeignKey {
                    name,
                    columns: vec![],
                    ref_table: TableInfo { schema: ref_schema, ..TableInfo::new(ref_table) },
                    ref_columns: vec![],
                    on_update: None,
                    on_delete: None,
                    ..Default::default()
                };
                keys.push((TableInfo::new(table), key));
                keys.len() - 1
            });
            keys[ix].1.columns.push(column);
            keys[ix].1.ref_columns.push(ref_column);
        }
        Ok(Some(keys))
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let mut conn = self.conn.lock().unwrap();
        // A functional key part's expression is read from MySQL 8.0.13 on;
        // before that (and on MariaDB) it shows as `<expression>`.
        let query = |expression: &str| {
            format!(
                "SELECT CAST(INDEX_NAME AS CHAR), NON_UNIQUE, CAST(COLUMN_NAME AS CHAR), \
                        CAST(COLLATION AS CHAR), SUB_PART, CAST(INDEX_TYPE AS CHAR), \
                        CAST(INDEX_COMMENT AS CHAR), {expression} \
                 FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ? \
                 ORDER BY INDEX_NAME = 'PRIMARY' DESC, INDEX_NAME, SEQ_IN_INDEX"
            )
        };
        type Row = (String, i64, Option<String>, Option<String>, Option<u64>, String, Option<String>, Option<String>);
        let params = (table.schema.clone(), table.name.clone());
        let rows: Vec<Row> = match conn.exec(query("CAST(EXPRESSION AS CHAR)"), params.clone()) {
            Ok(rows) => rows,
            Err(_) => conn.exec(query("CAST(NULL AS CHAR)"), params)?,
        };
        let mut indexes: Vec<IndexInfo> = Vec::new();
        for (name, non_unique, column, collation, length, method, comment, expression) in rows {
            let key = IndexKey {
                expression: column.is_none(),
                descending: collation.as_deref() == Some("D"),
                length: length.and_then(|n| u32::try_from(n).ok()),
                ..IndexKey::default()
            };
            let column = column.or(expression).unwrap_or_else(|| "<expression>".into());
            let index = match indexes.last_mut() {
                Some(index) if index.name == name => index,
                _ => {
                    indexes.push(IndexInfo {
                        primary: name == "PRIMARY",
                        name,
                        unique: non_unique == 0,
                        method: Some(method),
                        comment: tm_core::comment(comment),
                        ..IndexInfo::default()
                    });
                    indexes.last_mut().unwrap()
                }
            };
            index.keys.push(key);
            index.columns.push(column);
        }
        for index in &mut indexes {
            while index.keys.last().is_some_and(|key| *key == IndexKey::default()) {
                index.keys.pop();
            }
        }
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        if self.singlestore() {
            return Ok(Vec::new());
        }
        let mut conn = self.conn.lock().unwrap();
        let rows: Vec<(String, String, String, String, String, String, String)> = conn.exec(
            "SELECT CAST(k.CONSTRAINT_NAME AS CHAR), CAST(k.COLUMN_NAME AS CHAR), \
                    CAST(k.REFERENCED_TABLE_SCHEMA AS CHAR), CAST(k.REFERENCED_TABLE_NAME AS CHAR), \
                    CAST(k.REFERENCED_COLUMN_NAME AS CHAR), \
                    CAST(r.UPDATE_RULE AS CHAR), CAST(r.DELETE_RULE AS CHAR) \
             FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
               ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
              AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.TABLE_SCHEMA = COALESCE(?, DATABASE()) AND k.TABLE_NAME = ? \
               AND k.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
            (table.schema.clone(), table.name.clone()),
        )?;
        let current = conn.query_first::<Option<String>, _>("SELECT DATABASE()")?.flatten();
        let mut keys: Vec<ForeignKey> = Vec::new();
        for (name, column, ref_schema, ref_table, ref_column, on_update, on_delete) in rows {
            match keys.last_mut() {
                Some(key) if key.name == name => {
                    key.columns.push(column);
                    key.ref_columns.push(ref_column);
                }
                _ => {
                    let action = |rule: String| {
                        (rule != "NO ACTION" && rule != "RESTRICT").then_some(rule)
                    };
                    keys.push(ForeignKey {
                        name,
                        columns: vec![column],
                        ref_table: TableInfo {
                            // Same database: leave the schema out, as tables() does.
                            schema: (Some(&ref_schema) != current.as_ref()).then_some(ref_schema),
                            ..TableInfo::new(ref_table)
                        },
                        ref_columns: vec![ref_column],
                        on_update: action(on_update),
                        on_delete: action(on_delete),
                        ..Default::default()
                    })
                }
            }
        }
        Ok(keys)
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let mut conn = self.conn.lock().unwrap();
        let sql = format!("SHOW CREATE TABLE {}", Dialect::Mysql.qualified(table));
        // Tables answer (name, ddl); views (name, ddl, charset, collation).
        let row: Option<mysql::Row> = conn.query_first(sql)?;
        Ok(row
            .and_then(|row| row.get_opt::<String, _>(1).and_then(|v| v.ok()))
            .map(|ddl| format!("{ddl};")))
    }

    fn table_options(&self, table: &TableInfo) -> Result<TableOptions> {
        if table.kind != TableKind::Table {
            return Ok(TableOptions::default());
        }
        type Row = (Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);
        let read: Option<Row> = {
            let mut conn = self.conn.lock().unwrap();
            conn.exec_first(
                "SELECT CAST(t.ENGINE AS CHAR), CAST(t.TABLE_COLLATION AS CHAR), CAST(c.CHARACTER_SET_NAME AS CHAR), \
                        CAST(t.ROW_FORMAT AS CHAR), CAST(t.TABLE_COMMENT AS CHAR) \
                 FROM information_schema.TABLES t \
                 LEFT JOIN information_schema.COLLATIONS c ON c.COLLATION_NAME = t.TABLE_COLLATION \
                 WHERE t.TABLE_SCHEMA = COALESCE(?, DATABASE()) AND t.TABLE_NAME = ?",
                (table.schema.clone(), table.name.clone()),
            )?
        };
        let Some((engine, collation, charset, row_format, comment)) = read else {
            return Ok(TableOptions::default());
        };
        // information_schema keeps AUTO_INCREMENT for a while (MySQL 8);
        // SHOW CREATE TABLE has it as it is.
        let auto_increment = self.ddl(table).ok().flatten().and_then(|ddl| next_auto_increment(&ddl));
        Ok(TableOptions {
            engine,
            charset,
            collation,
            row_format,
            auto_increment,
            comment: tm_core::comment(comment),
            ..TableOptions::default()
        })
    }

    fn table_choices(&self) -> Result<TableChoices> {
        let mut conn = self.conn.lock().unwrap();
        let engines: Vec<String> = conn.query(
            "SELECT CAST(ENGINE AS CHAR) FROM information_schema.ENGINES WHERE SUPPORT IN ('YES', 'DEFAULT') \
             ORDER BY SUPPORT = 'DEFAULT' DESC, ENGINE",
        )?;
        let charsets: Vec<(String, String)> = conn.query(
            "SELECT CAST(CHARACTER_SET_NAME AS CHAR), CAST(DEFAULT_COLLATE_NAME AS CHAR) \
             FROM information_schema.CHARACTER_SETS ORDER BY 1",
        )?;
        let collations: Vec<(String, Option<String>)> = conn.query(
            "SELECT CAST(COLLATION_NAME AS CHAR), CAST(CHARACTER_SET_NAME AS CHAR) FROM information_schema.COLLATIONS ORDER BY 1",
        )?;
        let collations = collations.into_iter().filter_map(|(name, charset)| Some((name, charset?))).collect();
        Ok(TableChoices { engines, charsets, collations, ..TableChoices::default() })
    }

    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        if self.singlestore() {
            return Ok(Vec::new());
        }
        let mut conn = self.conn.lock().unwrap();
        let rows: Vec<(String, String, String)> = conn.exec(
            "SELECT CAST(TRIGGER_NAME AS CHAR), CAST(ACTION_TIMING AS CHAR), CAST(EVENT_MANIPULATION AS CHAR) \
             FROM information_schema.TRIGGERS \
             WHERE EVENT_OBJECT_SCHEMA = COALESCE(?, DATABASE()) AND EVENT_OBJECT_TABLE = ? \
             ORDER BY ACTION_ORDER",
            (table.schema.clone(), table.name.clone()),
        )?;
        let mut triggers = Vec::new();
        for (name, timing, event) in rows {
            let qualified = Dialect::Mysql.qualified(&TableInfo {
                schema: table.schema.clone(),
                ..TableInfo::new(name.clone())
            });
            // (Trigger, sql_mode, SQL Original Statement, …)
            let row: Option<mysql::Row> = conn.query_first(format!("SHOW CREATE TRIGGER {qualified}")).ok().flatten();
            triggers.push(TriggerInfo {
                definition: row.and_then(|r| r.get_opt::<String, _>(2).and_then(|v| v.ok())).map(|d| format!("{d};")),
                name,
                timing: format!("{timing} {event}"),
            });
        }
        Ok(triggers)
    }

    /// MariaDB lists a table's checks by its name; MySQL (8.0.16 and later)
    /// by the constraints of the table. Older servers have none.
    fn checks(&self, table: &TableInfo) -> Result<Vec<CheckInfo>> {
        if self.singlestore() {
            return Ok(Vec::new());
        }
        let mut conn = self.conn.lock().unwrap();
        let params = (table.schema.clone(), table.name.clone());
        let mariadb = "SELECT CAST(CONSTRAINT_NAME AS CHAR), CAST(CHECK_CLAUSE AS CHAR) \
                       FROM information_schema.CHECK_CONSTRAINTS \
                       WHERE CONSTRAINT_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ? ORDER BY 1";
        let mysql = "SELECT CAST(c.CONSTRAINT_NAME AS CHAR), CAST(c.CHECK_CLAUSE AS CHAR) \
                     FROM information_schema.TABLE_CONSTRAINTS t \
                     JOIN information_schema.CHECK_CONSTRAINTS c \
                       ON c.CONSTRAINT_SCHEMA = t.CONSTRAINT_SCHEMA AND c.CONSTRAINT_NAME = t.CONSTRAINT_NAME \
                     WHERE t.TABLE_SCHEMA = COALESCE(?, DATABASE()) AND t.TABLE_NAME = ? \
                       AND t.CONSTRAINT_TYPE = 'CHECK' ORDER BY 1";
        let rows: Vec<(String, String)> = match conn.exec(mariadb, params.clone()) {
            Ok(rows) => rows,
            Err(_) => conn.exec(mysql, params).unwrap_or_default(),
        };
        Ok(rows
            .into_iter()
            .map(|(name, clause)| CheckInfo { name, expression: tm_core::check_condition(&clause), column: None })
            .collect())
    }

    /// InnoDB's row count is an estimate; small tables are counted exactly.
    fn estimated_rows(&self, table: &TableInfo) -> Result<Option<u64>> {
        let mut conn = self.conn.lock().unwrap();
        let rows: Option<Option<u64>> = conn.exec_first(
            "SELECT TABLE_ROWS FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ?",
            (table.schema.clone(), table.name.clone()),
        )?;
        Ok(rows.flatten())
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        type Text = Option<String>;
        type Row = (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>, Text, Text, Text, Text, Text, Text);
        let row: Option<Row> = {
            let mut conn = self.conn.lock().unwrap();
            conn.exec_first(
                "SELECT TABLE_ROWS, DATA_LENGTH, INDEX_LENGTH, DATA_FREE, AVG_ROW_LENGTH, AUTO_INCREMENT, \
                        CAST(TABLE_COMMENT AS CHAR), CAST(ENGINE AS CHAR), CAST(TABLE_COLLATION AS CHAR), \
                        CAST(ROW_FORMAT AS CHAR), CAST(CREATE_TIME AS CHAR), CAST(UPDATE_TIME AS CHAR) \
                 FROM information_schema.TABLES WHERE TABLE_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ?",
                (table.schema.clone(), table.name.clone()),
            )?
        };
        let Some((rows, data, indexes, free, average, next_id, comment, engine, collation, format, created, updated)) =
            row
        else {
            anyhow::bail!("table {} not found", table.display_name());
        };
        let size = data.zip(indexes).map(|(data, indexes)| data + indexes);
        let mut more_sizes = Vec::new();
        if let Some(free) = free.filter(|&n| n > 0) {
            more_sizes.push(("Free (allocated, unused)".into(), free));
        }
        if let Some(average) = average.filter(|&n| n > 0) {
            more_sizes.push(("Average row".into(), average));
        }
        let (rows, estimated) = match rows {
            Some(n) if n >= 10_000 => (n, true),
            _ => (self.count(table, None)?, false),
        };
        let mut extra = Vec::new();
        if let Some(engine) = engine {
            extra.push(("Engine".into(), engine));
        }
        if let Some(format) = format {
            extra.push(("Row format".into(), format));
        }
        if let Some(collation) = collation {
            extra.push(("Collation".into(), collation));
        }
        if let Some(next_id) = next_id {
            extra.push(("Next auto-increment".into(), next_id.to_string()));
        }
        if let Some(created) = created {
            extra.push(("Created".into(), created));
        }
        if let Some(updated) = updated {
            extra.push(("Updated".into(), updated));
        }
        Ok(TableStats {
            rows: Some(rows),
            estimated,
            size_bytes: size,
            data_bytes: data,
            index_bytes: indexes,
            more_sizes,
            comment: comment.filter(|c| !c.is_empty() && c != "VIEW"),
            extra,
        })
    }

    fn databases(&self) -> Result<Vec<String>> {
        let mut conn = self.conn.lock().unwrap();
        Ok(conn
            .query::<String, _>("SELECT CAST(SCHEMA_NAME AS CHAR) FROM information_schema.SCHEMATA ORDER BY 1")?
            .into_iter()
            .filter(|name| !matches!(name.as_str(), "information_schema" | "performance_schema" | "sys" | "mysql"))
            .collect())
    }

    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        let mut conn = self.conn.lock().unwrap();
        let rows: Vec<(String, String, String)> = conn.query(
            "SELECT CAST(r.ROUTINE_NAME AS CHAR), CAST(r.ROUTINE_TYPE AS CHAR), \
                    COALESCE((SELECT CAST(GROUP_CONCAT(CONCAT(p.PARAMETER_NAME, ' ', p.DTD_IDENTIFIER) \
                                          ORDER BY p.ORDINAL_POSITION SEPARATOR ', ') AS CHAR) \
                              FROM information_schema.PARAMETERS p \
                              WHERE p.SPECIFIC_SCHEMA = r.ROUTINE_SCHEMA AND p.SPECIFIC_NAME = r.SPECIFIC_NAME \
                                AND p.ORDINAL_POSITION > 0), '') \
             FROM information_schema.ROUTINES r WHERE r.ROUTINE_SCHEMA = DATABASE() ORDER BY 1",
        )?;
        Ok(rows
            .into_iter()
            .map(|(name, kind, args)| ObjectInfo {
                schema: None,
                kind: if kind == "PROCEDURE" { ObjectKind::Procedure } else { ObjectKind::Function },
                id: kind,
                name,
                signature: format!("({args})"),
            })
            .collect())
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let mut conn = self.conn.lock().unwrap();
        let sql = format!("SHOW CREATE {} {}", object.id, Dialect::Mysql.quote_ident(&object.name));
        // (name, sql_mode, Create Function, …)
        let row: Option<mysql::Row> = conn.query_first(sql)?;
        Ok(row
            .and_then(|r| r.get_opt::<Option<String>, _>(2).and_then(|v| v.ok()).flatten())
            .map(|d| format!("{d};")))
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let mut conn = self.conn.lock().unwrap();
        let mut ran = Ran::default();
        // MySQL takes one statement per query unless multi-statements is
        // negotiated, so run them one at a time.
        for range in tm_sql::split(sql, Dialect::Mysql) {
            ran.run(&mut conn, &sql[range], usize::MAX)?;
        }
        Ok(ran.finish(started))
    }

    /// A query that only reads runs under `sql_select_limit`, one row past
    /// `limit`, so the server stops there; the session's own limit is put
    /// back before anything else runs. That setting leaves subqueries,
    /// `INSERT … SELECT` and procedures alone: what those return past the
    /// limit is read and let go.
    fn execute_limited(&self, sql: &str, limit: usize) -> Result<(QueryResult, bool)> {
        let started = Instant::now();
        let keep = limit.saturating_add(1);
        let mut conn = self.conn.lock().unwrap();
        let mut ran = Ran::default();
        // The session's limit while ours is set, to put back.
        let mut theirs: Option<u64> = None;
        let outcome = (|| -> Result<()> {
            for range in tm_sql::split(sql, Dialect::Mysql) {
                let statement = &sql[range];
                let query = tm_sql::is_plain_query(statement, Dialect::Mysql);
                if query && theirs.is_none() {
                    // A server without the setting runs the query whole.
                    let own = conn.query_first::<u64, _>("SELECT @@SESSION.sql_select_limit").ok().flatten();
                    if let Some(own) = own {
                        conn.query_drop(format!("SET SESSION sql_select_limit = {}", own.min(keep as u64)))?;
                        theirs = Some(own);
                    }
                } else if let Some(own) = theirs.filter(|_| !query) {
                    conn.query_drop(format!("SET SESSION sql_select_limit = {own}"))?;
                    theirs = None;
                }
                ran.run(&mut conn, statement, keep)?;
            }
            Ok(())
        })();
        let restored = match theirs {
            Some(own) => conn.query_drop(format!("SET SESSION sql_select_limit = {own}")),
            None => Ok(()),
        };
        // The query's own error first.
        outcome?;
        restored?;
        let mut result = ran.finish(started);
        let more = result.rows.len() > limit;
        result.rows.truncate(limit);
        Ok((result, more))
    }

    /// Rows as the server sends them: a table of any size in bounded
    /// memory.
    fn stream(&self, sql: &str, size: usize, batch: &mut dyn FnMut(Vec<Vec<Value>>) -> Result<bool>) -> Result<()> {
        let size = size.max(1);
        let mut conn = self.conn.lock().unwrap();
        let mut result = conn.query_iter(sql)?;
        let Some(set) = result.iter() else {
            return Ok(());
        };
        let columns: Vec<mysql::Column> = set.columns().as_ref().to_vec();
        let mut rows = Vec::with_capacity(size);
        for row in set {
            rows.push(row?.unwrap().into_iter().zip(&columns).map(|(value, column)| decode(value, column)).collect());
            if rows.len() == size && !batch(std::mem::replace(&mut rows, Vec::with_capacity(size)))? {
                // The rest is still read off the wire; a stop that can't
                // wait for it cancels the query.
                return Ok(());
            }
        }
        if !rows.is_empty() {
            batch(rows)?;
        }
        Ok(())
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let mut conn = self.conn.lock().unwrap();
        let mut tx = conn.start_transaction(TxOpts::default())?;
        let mut affected = 0;
        for statement in statements {
            tx.query_drop(statement)
                .with_context(|| format!("running {statement}"))?;
            affected += tx.affected_rows();
        }
        tx.commit()?;
        Ok(affected)
    }

    /// `KILL QUERY` from a second connection, the only way MySQL offers.
    fn cancel(&self) -> Result<()> {
        let mut killer = Conn::new(self.opts.clone())?;
        killer.query_drop(format!("KILL QUERY {}", self.connection_id))?;
        Ok(())
    }
}

/// What the server said, where `err` is a refusal from it: without the
/// driver's `MySqlError { ERROR 1146 (42S02): … }` around it.
pub fn server_error(err: &(dyn std::error::Error + 'static)) -> Option<tm_core::ServerError> {
    let said = match err.downcast_ref::<mysql::Error>() {
        Some(mysql::Error::MySqlError(said)) => said,
        _ => err.downcast_ref::<mysql::MySqlError>()?,
    };
    Some(tm_core::ServerError {
        message: said.message.clone(),
        code: Some(said.code.to_string()),
        state: Some(said.state.clone()),
        ..Default::default()
    })
}

/// What went wrong, in plain words, where `err` is the driver's own error
/// and not a refusal from the server: "Couldn't reach db:3306: Connection
/// refused", not "DriverError { Could not connect to address `db:3306': … }".
pub fn plain_error(err: &(dyn std::error::Error + 'static)) -> Option<String> {
    use mysql::{DriverError, Error};
    fn driver(err: &DriverError) -> String {
        match err {
            DriverError::ConnectTimeout | DriverError::Timeout => "The server didn't answer in time".into(),
            DriverError::CouldNotConnect(Some((address, said, _))) => format!("Couldn't reach {address}: {said}"),
            DriverError::CouldNotConnect(None) => "There's no address to connect to".into(),
            DriverError::TlsNotSupported => "The server doesn't offer TLS (SSL), which this connection requires".into(),
            DriverError::PacketOutOfSync | DriverError::UnexpectedPacket => {
                format!("The connection to the server broke off ({})", err.to_string().to_lowercase())
            }
            other => other.to_string(),
        }
    }
    if let Some(err) = err.downcast_ref::<DriverError>() {
        return Some(driver(err));
    }
    Some(match err.downcast_ref::<Error>()? {
        Error::IoError(err) => err.to_string(),
        Error::CodecError(err) => err.to_string(),
        Error::MySqlError(said) => said.message.clone(),
        Error::DriverError(err) => driver(err),
        Error::UrlError(err) => err.to_string(),
        Error::TlsError(err) => format!("TLS: {err}"),
        Error::FromValueError(_) | Error::FromRowError(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drivers_own_errors_lose_their_wrapping() {
        let refused = mysql::Error::DriverError(mysql::DriverError::CouldNotConnect(Some((
            "db:3306".into(),
            "Connection refused (os error 61)".into(),
            std::io::ErrorKind::ConnectionRefused,
        ))));
        assert_eq!(refused.to_string(), "DriverError { Could not connect to address `db:3306': Connection refused (os error 61) }");
        assert_eq!(plain_error(&refused).as_deref(), Some("Couldn't reach db:3306: Connection refused (os error 61)"));
        let gone = mysql::Error::IoError(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "server disconnected"));
        assert_eq!(plain_error(&gone).as_deref(), Some("server disconnected"));
        let timeout = mysql::DriverError::ConnectTimeout;
        assert_eq!(plain_error(&timeout).as_deref(), Some("The server didn't answer in time"));
        assert_eq!(plain_error(&std::io::Error::other("other")), None);
    }

    #[test]
    fn a_servers_error_loses_the_drivers_wrapping() {
        let said = mysql::MySqlError {
            state: "42S02".into(),
            message: "Table 'shop.user' doesn't exist".into(),
            code: 1146,
        };
        let err = anyhow::Error::new(mysql::Error::MySqlError(said)).context("loading rows");
        let said = err.chain().find_map(server_error).expect("a server's error");
        assert_eq!(said.message, "Table 'shop.user' doesn't exist");
        assert_eq!(said.codes().as_deref(), Some("Error 1146 · SQLSTATE 42S02"));
        assert!(err.chain().next().and_then(server_error).is_none());
    }

    #[test]
    fn defaults_read_as_sql() {
        let mysql = |raw: &str, extra: &str, ty: &str| default_sql(Some(raw.into()), extra, ty, false);
        assert_eq!(mysql("male_avatar", "", "varchar(255)").as_deref(), Some("'male_avatar'"));
        assert_eq!(mysql("it's \\ here", "", "varchar(50)").as_deref(), Some("'it''s \\\\ here'"));
        assert_eq!(mysql("", "", "varchar(10)").as_deref(), Some("''"));
        assert_eq!(mysql("NULL", "", "varchar(10)").as_deref(), Some("'NULL'"), "the word, not no default");
        assert_eq!(mysql("0", "", "int").as_deref(), Some("0"));
        assert_eq!(mysql("9.50", "", "decimal(8,2)").as_deref(), Some("9.50"));
        assert_eq!(mysql("-3", "", "int").as_deref(), Some("-3"));
        assert_eq!(mysql("b'101'", "", "bit(3)").as_deref(), Some("b'101'"));
        assert_eq!(mysql("0x6162", "", "binary(2)").as_deref(), Some("0x6162"));
        assert_eq!(mysql("a", "", "enum('a','b')").as_deref(), Some("'a'"));
        assert_eq!(mysql("2024-01-01", "", "date").as_deref(), Some("'2024-01-01'"));
        assert_eq!(mysql("2024", "", "year").as_deref(), Some("2024"));
        assert_eq!(mysql("CURRENT_TIMESTAMP", "DEFAULT_GENERATED", "timestamp").as_deref(), Some("CURRENT_TIMESTAMP"));
        assert_eq!(mysql("CURRENT_TIMESTAMP", "", "timestamp").as_deref(), Some("CURRENT_TIMESTAMP"), "MySQL 5.7");
        assert_eq!(
            mysql("CURRENT_TIMESTAMP(3)", "DEFAULT_GENERATED on update CURRENT_TIMESTAMP(3)", "datetime(3)").as_deref(),
            Some("CURRENT_TIMESTAMP(3)")
        );
        assert_eq!(mysql("uuid()", "DEFAULT_GENERATED", "char(36)").as_deref(), Some("(uuid())"));
        assert_eq!(mysql("now() + interval 1 day", "DEFAULT_GENERATED", "datetime").as_deref(), Some("(now() + interval 1 day)"));
        assert_eq!(
            mysql("concat(_latin1\\'a\\',_latin1\\'b\\')", "DEFAULT_GENERATED", "varchar(20)").as_deref(),
            Some("(concat(_latin1'a',_latin1'b'))")
        );
        // MariaDB shows SQL already.
        assert!(sql_defaults("10.11.6-MariaDB-1:10.11.6+maria~ubu2204") && !sql_defaults("10.2.6-MariaDB"));
        assert!(!sql_defaults("8.4.3"));
        assert_eq!(default_sql(Some("'male'".into()), "", "varchar(9)", true).as_deref(), Some("'male'"));
        assert_eq!(default_sql(Some("NULL".into()), "", "varchar(9)", true), None);
        assert_eq!(default_sql(None, "", "int", false), None);
    }

    #[test]
    fn the_rest_of_a_definition_reads_as_sql() {
        assert_eq!(extra_sql("auto_increment", None, None).as_deref(), Some("AUTO_INCREMENT"));
        assert_eq!(
            extra_sql("DEFAULT_GENERATED on update CURRENT_TIMESTAMP(3)", None, None).as_deref(),
            Some("ON UPDATE CURRENT_TIMESTAMP(3)")
        );
        assert_eq!(
            extra_sql("STORED GENERATED", Some("(`neg` + 1)"), Some("utf8mb4_bin")).as_deref(),
            Some("COLLATE utf8mb4_bin GENERATED ALWAYS AS ((`neg` + 1)) STORED")
        );
        assert_eq!(
            extra_sql("VIRTUAL GENERATED INVISIBLE", Some("concat(`a`,_utf8mb4\\'x\\')"), None).as_deref(),
            Some("GENERATED ALWAYS AS (concat(`a`,_utf8mb4'x')) VIRTUAL INVISIBLE")
        );
        assert_eq!(extra_sql("DEFAULT_GENERATED", None, None), None);
        assert_eq!(extra_sql("", Some(""), None), None);
    }

    /// Indexes read with their type, key order, prefix lengths and comment,
    /// against `TM_TEST_MYSQL`.
    #[test]
    fn indexes_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_MYSQL").ok() else {
            return;
        };
        let db = Mysql::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS tm_test_indexes; \
             CREATE TABLE tm_test_indexes (id INT PRIMARY KEY, name VARCHAR(200), bio TEXT, born DATE, \
               INDEX by_name (name(10), born DESC) COMMENT 'Lookups', FULLTEXT INDEX words (bio))",
        )
        .unwrap();
        let table = TableInfo::new("tm_test_indexes");
        let indexes = db.indexes(&table).unwrap();
        let find = |indexes: &[IndexInfo], name: &str| indexes.iter().find(|i| i.name == name).cloned().unwrap();
        assert!(indexes.iter().all(|i| !i.constraint));
        assert!(indexes[0].primary && indexes[0].keys.is_empty());
        let by_name = find(&indexes, "by_name");
        assert_eq!(by_name.keys_text(), "name(10), born DESC");
        assert_eq!((by_name.method.as_deref(), by_name.comment.as_deref()), (Some("BTREE"), Some("Lookups")));
        assert_eq!(find(&indexes, "words").method.as_deref(), Some("FULLTEXT"));
        db.execute("DROP TABLE tm_test_indexes").unwrap();
    }

    /// Checks listed, added and dropped as the Structure view does, against
    /// `TM_TEST_MYSQL`: MySQL 8.0.16 and later, or MariaDB.
    #[test]
    fn checks_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_MYSQL").ok() else {
            return;
        };
        let db = Mysql::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS tm_test_checks; \
             CREATE TABLE tm_test_checks (price INT CHECK (price > 0), qty INT, CHECK (qty < 100))",
        )
        .unwrap();
        let table = TableInfo::new("tm_test_checks");
        let checks = db.checks(&table).unwrap();
        let conditions: Vec<&str> = checks.iter().map(|c| c.expression.as_str()).collect();
        assert_eq!(conditions.len(), 2, "{conditions:?}");
        assert!(conditions.contains(&"`price` > 0") && conditions.contains(&"`qty` < 100"), "{conditions:?}");
        db.execute("ALTER TABLE `tm_test_checks` ADD CONSTRAINT `big` CHECK (qty < 50)").unwrap();
        assert!(db.checks(&table).unwrap().iter().any(|c| c.name == "big" && c.expression == "`qty` < 50"));
        db.execute("ALTER TABLE `tm_test_checks` DROP CONSTRAINT `big`").unwrap();
        assert_eq!(db.checks(&table).unwrap().len(), 2);
        db.execute("DROP TABLE tm_test_checks").unwrap();
    }

    /// Runs against a real server when `TM_TEST_MYSQL` holds a URL such as
    /// `mysql://root:secret@127.0.0.1:3306/test`.
    #[test]
    fn round_trip_against_a_live_server() {
        let Some(url) = std::env::var("TM_TEST_MYSQL").ok() else {
            return;
        };
        let config = ConnectionConfig::from_url(&url).unwrap();
        let db = Mysql::connect(&config).unwrap();
        db.execute(
            "DROP TABLE IF EXISTS tm_test; \
             CREATE TABLE tm_test (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20) NOT NULL, \
               price DECIMAL(8,2), ratio DOUBLE, data VARBINARY(8), big BIGINT UNSIGNED); \
             INSERT INTO tm_test (name, price, ratio, data, big) VALUES \
               ('a', 12.50, 0.5, X'0102', 18446744073709551615), ('b', NULL, NULL, NULL, 1)",
        )
        .unwrap();
        let table = TableInfo::new("tm_test");
        let page = db.page(&table, None, Some(("id", true)), 10, 0).unwrap();
        assert_eq!(
            page.rows[0],
            vec![
                Value::Int(1),
                Value::from("a"),
                Value::from("12.50"),
                Value::Float(0.5),
                Value::Blob(vec![1, 2]),
                Value::from("18446744073709551615"),
            ]
        );
        assert_eq!(db.count(&table, Some("price IS NULL")).unwrap(), 1);
        let columns = db.columns(&table).unwrap();
        assert!(columns[0].primary_key && !columns[1].nullable);
        assert_eq!(columns[2].data_type, "decimal(8,2)");
        assert!(db.tables().unwrap().iter().any(|t| t.name == "tm_test"));
        assert!(
            db.execute_in_transaction(&[
                "UPDATE tm_test SET name = 'z'".into(),
                "INSERT INTO missing VALUES (1)".into()
            ])
            .is_err()
        );
        let names = db.execute("SELECT name FROM tm_test ORDER BY id").unwrap();
        assert_eq!(names.rows[0][0], Value::from("a"));
        let result = db.execute("UPDATE tm_test SET ratio = 1").unwrap();
        assert_eq!(result.affected, Some(2));

        db.execute(
            "DROP TABLE IF EXISTS tm_test_child; \
             CREATE TABLE tm_test_child (id INT PRIMARY KEY, parent INT, code VARCHAR(10) UNIQUE, \
               KEY parent_code (parent, code), \
               CONSTRAINT child_parent FOREIGN KEY (parent) REFERENCES tm_test (id) ON DELETE CASCADE)",
        )
        .unwrap();
        let child = TableInfo::new("tm_test_child");
        let indexes = db.indexes(&child).unwrap();
        assert!(indexes[0].primary && indexes[0].columns == ["id"]);
        let named = indexes.iter().find(|i| i.name == "parent_code").unwrap();
        assert_eq!(named.columns, vec!["parent", "code"]);
        assert!(indexes.iter().any(|i| i.unique && i.columns == ["code"]));
        let keys = db.foreign_keys(&child).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].ref_table, TableInfo::new("tm_test"));
        assert_eq!(keys[0].ref_columns, vec!["id"]);
        assert_eq!(keys[0].on_delete.as_deref(), Some("CASCADE"));
        let ddl = db.ddl(&child).unwrap().unwrap();
        assert!(ddl.starts_with("CREATE TABLE `tm_test_child`"), "{ddl}");

        db.execute("DROP TRIGGER IF EXISTS tm_trg; CREATE TRIGGER tm_trg BEFORE INSERT ON tm_test_child FOR EACH ROW SET NEW.code = UPPER(NEW.code)").unwrap();
        let triggers = db.triggers(&child).unwrap();
        assert_eq!(triggers[0].timing, "BEFORE INSERT");
        assert!(triggers[0].definition.as_deref().unwrap().contains("UPPER(NEW.code)"));
        db.execute("DROP FUNCTION IF EXISTS tm_add; CREATE FUNCTION tm_add(a INT, b INT) RETURNS INT DETERMINISTIC RETURN a + b").unwrap();
        let objects = db.objects().unwrap();
        let add = objects.iter().find(|o| o.name == "tm_add").unwrap();
        assert_eq!((add.kind, add.signature.as_str()), (ObjectKind::Function, "(a int, b int)"));
        assert!(db.object_definition(add).unwrap().unwrap().contains("RETURN a + b"));
        db.execute("DROP FUNCTION tm_add").unwrap();
        let stats = db.stats(&table).unwrap();
        assert_eq!(stats.rows, Some(2));
        assert!(stats.extra.iter().any(|(k, v)| k == "Engine" && v == "InnoDB"));
        assert!(db.databases().unwrap().contains(&config.database));
        assert!(!db.explain("SELECT * FROM tm_test WHERE id = 1").unwrap().rows.is_empty());
        db.execute("DROP TABLE tm_test_child; DROP TABLE tm_test").unwrap();

        // MySQL 8 makes a self-signed certificate: `require` encrypts.
        let mut tls = config.clone();
        tls.options.insert("sslmode".into(), "require".into());
        let secure = Mysql::connect(&tls).unwrap();
        let cipher = secure.execute("SHOW STATUS LIKE 'Ssl_cipher'").unwrap();
        assert!(!cipher.rows[0][1].to_string().is_empty(), "not encrypted");
        tls.options.insert("sslmode".into(), "verify".into());
        assert!(Mysql::connect(&tls).is_err(), "self-signed must fail verification");
    }
}
