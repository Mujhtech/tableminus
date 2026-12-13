//! Oracle Database driver, through ODPI-C (the `oracle` crate).
//!
//! ODPI-C loads Oracle's client library at run time, so TableMinus builds
//! without Oracle software, but connecting needs Oracle Instant Client.
//! Its folder can be set per connection; otherwise the usual places
//! (`~/lib`, `/usr/local/lib`, `DYLD_LIBRARY_PATH`) are searched.
//!
//! Tables are those of the current schema. Switching schema (⌘K) sets
//! `CURRENT_SCHEMA` for the session. Writes from a query tab are committed
//! after each statement, as TablePlus does; grid edits commit together.

use std::{
    sync::{Mutex, OnceLock},
    time::Instant,
};

use anyhow::{Context as _, Result, anyhow};
use oracle::{Connection, sql_type::OracleType};
use tm_core::{
    CheckInfo, ColumnInfo, ConnectionConfig, Database, Dialect, ForeignKey, IndexInfo, ObjectInfo, ObjectKind,
    QueryResult, TableInfo, TableKind, TableStats, TriggerInfo, Value,
};

/// Rows a statement returns at most.
const MAX_ROWS: usize = 50_000;

pub struct Oracle {
    conn: Connection,
    /// One statement at a time; `cancel` works without it.
    busy: Mutex<()>,
}

/// ODPI-C is initialized once per process; the first connection's Instant
/// Client folder wins.
fn init(lib_dir: &str) -> Result<()> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| {
        let mut params = oracle::InitParams::new();
        if !lib_dir.trim().is_empty() {
            params.oracle_client_lib_dir(lib_dir.trim()).map_err(|e| e.to_string())?;
        }
        params.init().map(|_| ()).map_err(|e| e.to_string())
    })
    .clone()
    .map_err(|e| anyhow!("{e}"))
}

/// `host:port/service`, Oracle's easy-connect form.
fn connect_string(config: &ConnectionConfig) -> String {
    let host = if config.host.is_empty() { "127.0.0.1" } else { &config.host };
    let port = if config.port == 0 { 1521 } else { config.port };
    format!("{host}:{port}/{}", config.database.trim())
}

impl Oracle {
    pub fn connect(config: &ConnectionConfig) -> Result<Self> {
        init(config.option("client_lib"))?;
        let conn = Connection::connect(&config.user, &config.password, connect_string(config)).map_err(|e| {
            let text = e.to_string();
            if text.contains("DPI-1047") {
                anyhow!(
                    "Oracle Instant Client wasn't found. Install it (oracle.com/database/technologies/instant-client) \
                     and set its folder in the connection's Instant Client field.\n\n{text}"
                )
            } else {
                anyhow!(e).context("connecting")
            }
        })?;
        let schema = config.option("schema").trim();
        if !schema.is_empty() {
            conn.execute(&format!("ALTER SESSION SET CURRENT_SCHEMA = {}", Dialect::Oracle.quote_ident(schema)), &[])
                .with_context(|| format!("switching to schema {schema}"))?;
        }
        Ok(Self {
            conn,
            busy: Mutex::new(()),
        })
    }

    /// Run one statement. A query returns its rows; anything else is
    /// committed and returns the rows it changed.
    fn run(&self, sql: &str, commit: bool) -> Result<QueryResult> {
        let mut statement = self.conn.statement(sql).build()?;
        if statement.is_query() {
            let rows = statement.query(&[])?;
            let columns: Vec<String> = rows.column_info().iter().map(|c| c.name().to_string()).collect();
            let mut out = Vec::new();
            for row in rows.take(MAX_ROWS) {
                let row = row?;
                out.push(row.sql_values().iter().map(value).collect());
            }
            return Ok(QueryResult {
                columns,
                rows: out,
                ..Default::default()
            });
        }
        statement.execute(&[])?;
        let affected = statement.row_count().unwrap_or(0);
        if commit {
            self.conn.commit()?;
        }
        Ok(QueryResult {
            affected: Some(affected),
            ..Default::default()
        })
    }

    /// A catalog query with bind values, as text cells (NULL as "").
    fn strings(&self, sql: &str, params: &[&dyn oracle::sql_type::ToSql]) -> Result<Vec<Vec<String>>> {
        let _busy = self.busy.lock().unwrap();
        let rows = self.conn.query(sql, params)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(
                row?.sql_values()
                    .iter()
                    .map(|v| if v.is_null().unwrap_or(true) { String::new() } else { v.get::<String>().unwrap_or_default() })
                    .collect(),
            );
        }
        Ok(out)
    }

    /// The owner and name of a table, as the catalog spells them.
    fn owner_and_name(&self, table: &TableInfo) -> Result<(String, String)> {
        let owner = match &table.schema {
            Some(schema) => schema.clone(),
            None => self.current_schema()?,
        };
        Ok((owner, table.name.clone()))
    }

    fn current_schema(&self) -> Result<String> {
        Ok(self
            .strings("SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual", &[])?
            .into_iter()
            .next()
            .map(|r| r[0].clone())
            .unwrap_or_default())
    }

    fn metadata_ddl(&self, kind: &str, name: &str, owner: &str) -> Result<Option<String>> {
        let rows = self.strings("SELECT DBMS_METADATA.GET_DDL(:1, :2, :3) FROM dual", &[&kind, &name, &owner])?;
        Ok(rows.into_iter().next().map(|r| r[0].trim().to_string()))
    }
}

fn value(cell: &oracle::SqlValue) -> Value {
    if cell.is_null().unwrap_or(true) {
        return Value::Null;
    }
    let ty = cell.oracle_type().ok().cloned();
    let typed = match ty {
        Some(OracleType::Number(precision, 0)) if (1..=18).contains(&precision) => cell.get::<i64>().ok().map(Value::Int),
        Some(OracleType::Int64) => cell.get::<i64>().ok().map(Value::Int),
        Some(OracleType::BinaryFloat | OracleType::BinaryDouble) => cell.get::<f64>().ok().map(Value::Float),
        Some(OracleType::Boolean) => cell.get::<bool>().ok().map(Value::Bool),
        Some(OracleType::Raw(_) | OracleType::BLOB | OracleType::LongRaw) => cell.get::<Vec<u8>>().ok().map(Value::Blob),
        _ => None,
    };
    typed.unwrap_or_else(|| Value::Text(cell.get::<String>().unwrap_or_default()))
}

/// `VARCHAR2(40)`, `NUMBER(10,2)` from ALL_TAB_COLUMNS.
fn type_text(name: &str, char_length: &str, precision: &str, scale: &str) -> String {
    match name {
        "VARCHAR2" | "NVARCHAR2" | "CHAR" | "NCHAR" | "RAW" => format!("{name}({char_length})"),
        "NUMBER" if !precision.is_empty() && scale != "0" && !scale.is_empty() => format!("NUMBER({precision},{scale})"),
        "NUMBER" if !precision.is_empty() => format!("NUMBER({precision})"),
        _ => name.to_string(),
    }
}

impl Database for Oracle {
    fn dialect(&self) -> Dialect {
        Dialect::Oracle
    }

    fn tables(&self) -> Result<Vec<TableInfo>> {
        Ok(self
            .strings(
                "SELECT table_name, 'T' FROM user_tables WHERE nested = 'NO' AND secondary = 'N' \
                   AND table_name NOT LIKE 'BIN$%' AND SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') = USER \
                 UNION ALL SELECT view_name, 'V' FROM user_views WHERE SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') = USER \
                 UNION ALL SELECT table_name, 'T' FROM all_tables \
                   WHERE owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AND owner <> USER AND nested = 'NO' \
                 UNION ALL SELECT view_name, 'V' FROM all_views \
                   WHERE owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AND owner <> USER \
                 ORDER BY 2, 1",
                &[],
            )?
            .into_iter()
            .map(|row| TableInfo {
                schema: None,
                name: row[0].clone(),
                kind: if row[1] == "V" { TableKind::View } else { TableKind::Table },
            })
            .collect())
    }

    fn columns(&self, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
        let (owner, name) = self.owner_and_name(table)?;
        let primary: Vec<String> = self
            .strings(
                "SELECT cc.column_name FROM all_constraints c \
                 JOIN all_cons_columns cc ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name \
                 WHERE c.owner = :1 AND c.table_name = :2 AND c.constraint_type = 'P'",
                &[&owner, &name],
            )?
            .into_iter()
            .map(|r| r[0].clone())
            .collect();
        Ok(self
            .strings(
                "SELECT c.column_name, c.data_type, c.char_length, c.data_precision, c.data_scale, c.nullable, \
                        c.data_default, cc.comments \
                 FROM all_tab_columns c \
                 LEFT JOIN all_col_comments cc ON cc.owner = c.owner AND cc.table_name = c.table_name \
                        AND cc.column_name = c.column_name \
                 WHERE c.owner = :1 AND c.table_name = :2 ORDER BY c.column_id",
                &[&owner, &name],
            )?
            .into_iter()
            .map(|row| ColumnInfo {
                primary_key: primary.contains(&row[0]),
                name: row[0].clone(),
                data_type: type_text(&row[1], &row[2], &row[3], &row[4]),
                nullable: row[5] == "Y",
                default: Some(row[6].trim().to_string()).filter(|d| !d.is_empty()),
                comment: tm_core::comment(Some(row[7].clone())),
                ..Default::default()
            })
            .collect())
    }

    fn indexes(&self, table: &TableInfo) -> Result<Vec<IndexInfo>> {
        let (owner, name) = self.owner_and_name(table)?;
        let rows = self.strings(
            "SELECT i.index_name, i.uniqueness, \
                    CASE WHEN c.constraint_type = 'P' THEN 'Y' ELSE 'N' END, ic.column_name \
             FROM all_indexes i \
             JOIN all_ind_columns ic ON ic.index_owner = i.owner AND ic.index_name = i.index_name \
             LEFT JOIN all_constraints c ON c.owner = i.table_owner AND c.index_name = i.index_name AND c.constraint_type = 'P' \
             WHERE i.table_owner = :1 AND i.table_name = :2 AND i.index_type <> 'LOB' \
             ORDER BY 3 DESC, i.index_name, ic.column_position",
            &[&owner, &name],
        )?;
        let mut indexes: Vec<IndexInfo> = Vec::new();
        for row in rows {
            match indexes.last_mut() {
                Some(index) if index.name == row[0] => index.columns.push(row[3].clone()),
                _ => indexes.push(IndexInfo {
                    name: row[0].clone(),
                    unique: row[1] == "UNIQUE",
                    primary: row[2] == "Y",
                    columns: vec![row[3].clone()],
                    ..Default::default()
                }),
            }
        }
        Ok(indexes)
    }

    fn foreign_keys(&self, table: &TableInfo) -> Result<Vec<ForeignKey>> {
        let (owner, name) = self.owner_and_name(table)?;
        let rows = self.strings(
            "SELECT c.constraint_name, cc.column_name, r.owner, r.table_name, rc.column_name, c.delete_rule \
             FROM all_constraints c \
             JOIN all_cons_columns cc ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name \
             JOIN all_constraints r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
             JOIN all_cons_columns rc ON rc.owner = r.owner AND rc.constraint_name = r.constraint_name \
                                     AND rc.position = cc.position \
             WHERE c.owner = :1 AND c.table_name = :2 AND c.constraint_type = 'R' \
             ORDER BY c.constraint_name, cc.position",
            &[&owner, &name],
        )?;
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
                        schema: (row[2] != owner).then(|| row[2].clone()),
                        ..TableInfo::new(row[3].clone())
                    },
                    ref_columns: vec![row[4].clone()],
                    on_update: None,
                    on_delete: (row[5] != "NO ACTION").then(|| row[5].clone()),
                    ..Default::default()
                }),
            }
        }
        Ok(keys)
    }

    fn triggers(&self, table: &TableInfo) -> Result<Vec<TriggerInfo>> {
        let (owner, name) = self.owner_and_name(table)?;
        let rows = self.strings(
            "SELECT trigger_name, trigger_type, triggering_event FROM all_triggers \
             WHERE table_owner = :1 AND table_name = :2 ORDER BY trigger_name",
            &[&owner, &name],
        )?;
        let mut triggers = Vec::new();
        for row in rows {
            let timing = row[1].replace(" EACH ROW", "").replace(" STATEMENT", "");
            triggers.push(TriggerInfo {
                definition: self.metadata_ddl("TRIGGER", &row[0], &owner).ok().flatten(),
                name: row[0].clone(),
                timing: format!("{timing} {}", row[2]),
            });
        }
        Ok(triggers)
    }

    /// Oracle keeps NOT NULL as a check too: those named by the system,
    /// `"COLUMN" IS NOT NULL`, are left out.
    fn checks(&self, table: &TableInfo) -> Result<Vec<CheckInfo>> {
        let (owner, name) = self.owner_and_name(table)?;
        let rows = self.strings(
            "SELECT constraint_name, search_condition_vc, generated FROM all_constraints \
             WHERE owner = :1 AND table_name = :2 AND constraint_type = 'C' ORDER BY constraint_name",
            &[&owner, &name],
        )?;
        let not_null = |row: &[String]| {
            let condition = row[1].trim();
            row[2] == "GENERATED NAME"
                && condition.strip_suffix(" IS NOT NULL").is_some_and(|c| c.starts_with('"') && c.ends_with('"'))
        };
        Ok(rows
            .into_iter()
            .filter(|row| !not_null(row))
            .map(|row| CheckInfo { name: row[0].clone(), expression: tm_core::check_condition(&row[1]), column: None })
            .collect())
    }

    fn ddl(&self, table: &TableInfo) -> Result<Option<String>> {
        let (owner, name) = self.owner_and_name(table)?;
        let kind = if table.kind == TableKind::View { "VIEW" } else { "TABLE" };
        self.metadata_ddl(kind, &name, &owner)
    }

    fn stats(&self, table: &TableInfo) -> Result<TableStats> {
        let (owner, name) = self.owner_and_name(table)?;
        let comment = self
            .strings("SELECT comments FROM all_tab_comments WHERE owner = :1 AND table_name = :2", &[&owner, &name])?
            .into_iter()
            .next()
            .map(|r| r[0].clone())
            .filter(|c| !c.is_empty());
        let size = self
            .strings(
                "SELECT SUM(bytes) FROM user_segments WHERE segment_name = :1 \
                 OR segment_name IN (SELECT index_name FROM user_indexes WHERE table_name = :1)",
                &[&name],
            )
            .ok()
            .and_then(|rows| rows.into_iter().next())
            .and_then(|r| r[0].parse().ok());
        Ok(TableStats {
            rows: Some(self.count(table, None)?),
            estimated: false,
            size_bytes: size,
            comment,
            extra: vec![],
            ..Default::default()
        })
    }

    /// Schemas, rather than databases: one Oracle service holds many.
    fn databases(&self) -> Result<Vec<String>> {
        Ok(self
            .strings(
                "SELECT username FROM all_users WHERE oracle_maintained = 'N' \
                 OR username = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') ORDER BY username",
                &[],
            )?
            .into_iter()
            .map(|r| r[0].clone())
            .collect())
    }

    fn objects(&self) -> Result<Vec<ObjectInfo>> {
        Ok(self
            .strings(
                "SELECT object_name, object_type FROM all_objects \
                 WHERE owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') \
                   AND object_type IN ('FUNCTION', 'PROCEDURE', 'SEQUENCE') ORDER BY object_type, object_name",
                &[],
            )?
            .into_iter()
            .map(|row| ObjectInfo {
                schema: None,
                name: row[0].clone(),
                kind: match row[1].as_str() {
                    "FUNCTION" => ObjectKind::Function,
                    "PROCEDURE" => ObjectKind::Procedure,
                    _ => ObjectKind::Sequence,
                },
                signature: String::new(),
                id: row[1].clone(),
            })
            .collect())
    }

    fn object_definition(&self, object: &ObjectInfo) -> Result<Option<String>> {
        let owner = self.current_schema()?;
        self.metadata_ddl(&object.id, &object.name, &owner)
    }

    fn explain(&self, statement: &str) -> Result<QueryResult> {
        let _busy = self.busy.lock().unwrap();
        let statement = statement.trim().trim_end_matches(';');
        self.conn.execute(&format!("EXPLAIN PLAN FOR {statement}"), &[])?;
        self.run("SELECT plan_table_output FROM TABLE(DBMS_XPLAN.DISPLAY())", false)
    }

    fn execute(&self, sql: &str) -> Result<QueryResult> {
        let started = Instant::now();
        let _busy = self.busy.lock().unwrap();
        let mut last = QueryResult::default();
        let mut affected = 0;
        for range in tm_sql::split(sql, Dialect::Oracle) {
            let result = self.run(&sql[range], true)?;
            if result.has_rows() {
                last = result;
            } else {
                affected += result.affected.unwrap_or(0);
            }
        }
        if !last.has_rows() {
            last.affected = Some(affected);
        }
        last.elapsed = started.elapsed();
        Ok(last)
    }

    fn execute_in_transaction(&self, statements: &[String]) -> Result<u64> {
        let _busy = self.busy.lock().unwrap();
        let mut affected = 0;
        for statement in statements {
            match self.run(statement, false) {
                Ok(result) => affected += result.affected.unwrap_or(0),
                Err(e) => {
                    self.conn.rollback().ok();
                    return Err(e.context(format!("running {statement}")));
                }
            }
        }
        self.conn.commit()?;
        Ok(affected)
    }

    fn cancel(&self) -> Result<()> {
        self.conn.break_execution()?;
        Ok(())
    }

    fn count(&self, table: &TableInfo, filter: Option<&str>) -> Result<u64> {
        let mut sql = format!("SELECT COUNT(*) FROM {}", Dialect::Oracle.qualified(table));
        if let Some(filter) = filter.map(str::trim).filter(|f| !f.is_empty()) {
            sql.push_str(&format!(" WHERE {filter}"));
        }
        let rows = self.strings(&sql, &[])?;
        rows.first()
            .and_then(|r| r[0].parse().ok())
            .ok_or_else(|| anyhow!("COUNT returned nothing"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_connect_strings_and_types() {
        let config = ConnectionConfig {
            host: "db.example.com".into(),
            port: 1522,
            database: "FREEPDB1".into(),
            ..ConnectionConfig::new(tm_core::Driver::Oracle)
        };
        assert_eq!(connect_string(&config), "db.example.com:1522/FREEPDB1");
        assert_eq!(type_text("VARCHAR2", "40", "", ""), "VARCHAR2(40)");
        assert_eq!(type_text("NUMBER", "", "10", "2"), "NUMBER(10,2)");
        assert_eq!(type_text("NUMBER", "", "10", "0"), "NUMBER(10)");
        assert_eq!(type_text("NUMBER", "", "", ""), "NUMBER");
        assert_eq!(type_text("DATE", "", "", ""), "DATE");
    }

    /// Runs against a real server when `TM_TEST_ORACLE` holds a URL such as
    /// `oracle://system:pass@localhost:1521/FREEPDB1` and Instant Client is
    /// installed (or `TM_TEST_ORACLE_CLIENT` names its folder).
    #[test]
    fn round_trip_against_a_live_server() {
        let Ok(url) = std::env::var("TM_TEST_ORACLE") else {
            return;
        };
        let mut config = ConnectionConfig::from_url(&url).unwrap();
        if let Ok(dir) = std::env::var("TM_TEST_ORACLE_CLIENT") {
            config.options.insert("client_lib".into(), dir);
        }
        let db = Oracle::connect(&config).unwrap();
        db.execute(
            "BEGIN EXECUTE IMMEDIATE 'DROP TABLE tm_child'; EXCEPTION WHEN OTHERS THEN NULL; END;\n/\n\
             BEGIN EXECUTE IMMEDIATE 'DROP TABLE tm_test'; EXCEPTION WHEN OTHERS THEN NULL; END;\n/\n\
             CREATE TABLE tm_test (id NUMBER(10) PRIMARY KEY, name VARCHAR2(40) DEFAULT 'x' NOT NULL, \
               score NUMBER(6,2), data RAW(10), at DATE);\n\
             CREATE TABLE tm_child (id NUMBER(10) PRIMARY KEY, parent NUMBER(10) REFERENCES tm_test (id) ON DELETE CASCADE);\n\
             CREATE OR REPLACE TRIGGER tm_trg BEFORE INSERT ON tm_child FOR EACH ROW\nBEGIN\n  NULL;\nEND;\n/",
        )
        .unwrap();
        let inserted = db
            .execute("INSERT INTO tm_test (id, name, score, data) VALUES (1, 'Ada', 1.5, HEXTORAW('01FF'));\nINSERT INTO tm_test (id, name) VALUES (2, 'Bob')")
            .unwrap();
        assert_eq!(inserted.affected, Some(2));
        let table = TableInfo::new("TM_TEST");
        let page = db.page(&table, None, Some(("ID", true)), 10, 0).unwrap();
        assert_eq!(page.rows[0][..4], [Value::Int(1), Value::from("Ada"), Value::from("1.5"), Value::Blob(vec![1, 255])]);
        let columns = db.columns(&table).unwrap();
        assert!(columns[0].primary_key && !columns[1].nullable);
        assert_eq!(columns[1].data_type, "VARCHAR2(40)");
        assert!(db.tables().unwrap().iter().any(|t| t.name == "TM_TEST"));
        let child = TableInfo::new("TM_CHILD");
        assert_eq!(db.foreign_keys(&child).unwrap()[0].on_delete.as_deref(), Some("CASCADE"));
        assert_eq!(db.triggers(&child).unwrap()[0].timing, "BEFORE INSERT");
        assert!(db.ddl(&table).unwrap().unwrap().contains("CREATE TABLE"));
        assert!(!db.explain("SELECT * FROM tm_test WHERE id = 1").unwrap().rows.is_empty());
        assert_eq!(db.execute_in_transaction(&["UPDATE tm_test SET score = 2".into()]).unwrap(), 2);
        assert!(db.execute_in_transaction(&["DELETE FROM tm_test".into(), "SELECT * FROM nope".into()]).is_err());
        assert_eq!(db.count(&table, None).unwrap(), 2, "rolled back");
        db.execute("DROP TABLE tm_child; DROP TABLE tm_test").unwrap();
    }
}
