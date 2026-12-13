//! Structure editing: the statements that add, rename, change and drop
//! columns, create, rename, copy and drop tables, indexes and foreign
//! keys, and empty tables, spelled for each engine.
//!
//! The Structure view keeps a [`ColumnEdit`] per row (what it was, what it
//! is now); [`changes`] turns those into [`Change`]s and [`alter_table`]
//! into statements the user reviews before they run.

use std::fmt;

use tm_core::{ColumnInfo, Dialect, TableInfo, TableKind};

mod checks;
mod compare;
mod databases;
mod ddl;
mod enums;
mod foreign;
mod index;
mod options;
mod processes;
mod routines;
mod users;
mod tables;
mod triggers;
mod types;
mod views;
pub use checks::{add_check, alters_checks, drop_check};
pub use compare::{Difference, Side, Status, compare, compare_script};
pub use databases::{
    create_database, create_schema, creates_databases, creates_schemas, drop_database, drop_schema, rename_schema,
    renames_schemas,
};
pub use users::{
    Account, Privileges, Scope, create_account, drop_account, grant_changes, list_accounts, manages_users, new_account,
    privileges_of, read_privileges, rename_account, scopes as privilege_scopes, set_password,
};
pub use processes::{cancels_queries, ends_sessions, kill_process, process_list};
pub use enums::enum_type_edits;
pub use foreign::{
    KeyFeatures, Rebuild, add_foreign_key, alter_foreign_key, alters_foreign_keys, drop_foreign_key, foreign_key_actions,
    foreign_key_features, has_on_update,
};
pub use index::{IndexFeatures, alter_index, index_features, make_index, parse_params, remove_index};
pub use options::{ROW_FORMATS, TableFeatures, alter_table_options, create_table_with, table_features};
pub use routines::{drop_object, makes_objects, new_object};
pub use tables::{duplicate_table, move_to_schema, moves_to_schema, rename_table};
pub use triggers::{drop_trigger, edit_trigger, makes_triggers, new_trigger};
pub use types::{TypeKind, column_types, default_suggestions, is_binary, type_kind};
pub use views::{edit_view, makes_views, new_view};

/// A column as the editor holds it. `default` is an SQL expression, written
/// as the engine wants it (`'draft'`, `now()`, `0`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
    /// Plain text, not SQL; `None` for no comment.
    pub comment: Option<String>,
    /// The rest of a MySQL column's definition, as read
    /// ([`ColumnInfo::extra`]): kept as the column changes.
    pub extra: Option<String>,
}

impl ColumnDef {
    fn comment(&self) -> Option<&str> {
        self.comment.as_deref().map(str::trim).filter(|c| !c.is_empty())
    }
}

impl From<&ColumnInfo> for ColumnDef {
    fn from(column: &ColumnInfo) -> Self {
        Self {
            name: column.name.clone(),
            data_type: column.data_type.clone(),
            nullable: column.nullable,
            default: column.default.clone(),
            primary_key: column.primary_key,
            comment: column.comment.clone(),
            extra: column.extra.clone(),
        }
    }
}

/// One row of the structure editor: a column as loaded (`None` for a new
/// one) and as edited (`None` once deleted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnEdit {
    pub original: Option<ColumnDef>,
    pub current: Option<ColumnDef>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Add(ColumnDef),
    Drop(String),
    Rename { from: String, to: String },
    /// Type, nullability, default or comment; `from` and `to` carry the
    /// same name (the new one, when renamed too).
    Alter { from: ColumnDef, to: ColumnDef },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaError(pub String);

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SchemaError {}

fn refuse<T>(reason: impl Into<String>) -> Result<T, SchemaError> {
    Err(SchemaError(reason.into()))
}

/// The changes the editor's rows describe: renames first (so later
/// statements use the new names), then alterations, drops and additions.
pub fn changes(edits: &[ColumnEdit]) -> Vec<Change> {
    let (mut renames, mut alters, mut drops, mut adds) = (vec![], vec![], vec![], vec![]);
    for edit in edits {
        match (&edit.original, &edit.current) {
            (None, Some(new)) if !new.name.trim().is_empty() => adds.push(Change::Add(new.clone())),
            (Some(old), None) => drops.push(Change::Drop(old.name.clone())),
            (Some(old), Some(new)) => {
                if old.name != new.name {
                    renames.push(Change::Rename {
                        from: old.name.clone(),
                        to: new.name.clone(),
                    });
                }
                let renamed_old = ColumnDef {
                    name: new.name.clone(),
                    ..old.clone()
                };
                let differs = |a: &ColumnDef, b: &ColumnDef| {
                    !a.data_type.trim().eq_ignore_ascii_case(b.data_type.trim())
                        || a.nullable != b.nullable
                        || a.default.as_deref().map(str::trim).filter(|d| !d.is_empty())
                            != b.default.as_deref().map(str::trim).filter(|d| !d.is_empty())
                        || a.comment() != b.comment()
                };
                if differs(&renamed_old, new) {
                    alters.push(Change::Alter {
                        from: renamed_old,
                        to: new.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    renames.into_iter().chain(alters).chain(drops).chain(adds).collect()
}

/// Whether the engine keeps a comment on each column.
pub fn has_column_comments(d: Dialect) -> bool {
    matches!(
        d,
        Dialect::Postgres
            | Dialect::Mysql
            | Dialect::DuckDb
            | Dialect::ClickHouse
            | Dialect::SqlServer
            | Dialect::Oracle
            | Dialect::Snowflake
            | Dialect::BigQuery
    )
}

/// Whether a column's definition carries its comment; elsewhere the
/// comment takes a statement of its own ([`set_comment`]).
fn inline_comment(d: Dialect) -> bool {
    matches!(d, Dialect::Mysql | Dialect::ClickHouse)
}

/// The statement that sets a column's comment, or removes it (`None`).
/// SQL Server adds a description or updates the one it `had`.
fn set_comment(d: Dialect, table: &TableInfo, column: &str, comment: Option<&str>, had: bool) -> Option<String> {
    let t = d.qualified(table);
    let c = d.quote_ident(column);
    let text = comment.map(|text| d.quote_str(text));
    Some(match d {
        Dialect::Postgres | Dialect::DuckDb => {
            format!("COMMENT ON COLUMN {t}.{c} IS {}", text.as_deref().unwrap_or("NULL"))
        }
        Dialect::Oracle => format!("COMMENT ON COLUMN {t}.{c} IS {}", text.as_deref().unwrap_or("''")),
        Dialect::Snowflake => match text {
            Some(text) => format!("ALTER TABLE {t} ALTER COLUMN {c} COMMENT {text}"),
            None => format!("ALTER TABLE {t} ALTER COLUMN {c} UNSET COMMENT"),
        },
        Dialect::ClickHouse => format!("ALTER TABLE {t} COMMENT COLUMN {c} {}", text.as_deref().unwrap_or("''")),
        Dialect::BigQuery => format!(
            "ALTER TABLE {t} ALTER COLUMN {c} SET OPTIONS (description = {})",
            text.as_deref().unwrap_or("NULL")
        ),
        Dialect::SqlServer => {
            let n = |text: &str| format!("N{}", d.quote_str(text));
            let target = format!(
                "@level0type = N'SCHEMA', @level0name = {}, @level1type = N'TABLE', @level1name = {}, \
                 @level2type = N'COLUMN', @level2name = {}",
                n(table.schema.as_deref().unwrap_or("dbo")),
                n(&table.name),
                n(column)
            );
            match (comment, had) {
                (Some(text), true) => format!(
                    "EXEC sp_updateextendedproperty @name = N'MS_Description', @value = {}, {target}",
                    n(text)
                ),
                (Some(text), false) => format!(
                    "EXEC sp_addextendedproperty @name = N'MS_Description', @value = {}, {target}",
                    n(text)
                ),
                (None, true) => format!("EXEC sp_dropextendedproperty @name = N'MS_Description', {target}"),
                (None, false) => return None,
            }
        }
        _ => return None,
    })
}

/// The statements that give new `columns` of `table` their comments, after
/// CREATE TABLE, on engines whose definitions can't carry them.
pub fn column_comments(d: Dialect, table: &TableInfo, columns: &[ColumnDef]) -> Vec<String> {
    if !has_column_comments(d) || inline_comment(d) {
        return vec![];
    }
    columns
        .iter()
        .filter(|c| !c.name.trim().is_empty())
        .filter_map(|c| set_comment(d, table, &c.name, Some(c.comment()?), false))
        .collect()
}

/// `name type [NOT NULL] [DEFAULT x]` for CREATE TABLE and ADD COLUMN, and
/// ` COMMENT '…'` where the engine takes it there.
fn definition(d: Dialect, column: &ColumnDef) -> String {
    let comment = match column.comment() {
        Some(text) if inline_comment(d) => format!(" COMMENT {}", d.quote_str(text)),
        _ => String::new(),
    };
    format!("{}{comment}", bare_definition(d, column))
}

fn bare_definition(d: Dialect, column: &ColumnDef) -> String {
    let name = d.quote_ident(&column.name);
    let default = column
        .default
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(|x| format!(" DEFAULT {x}"))
        .unwrap_or_default();
    match d {
        // Cassandra: no NOT NULL, no defaults.
        Dialect::Cassandra => format!("{name} {}", column.data_type),
        // ClickHouse: nullability is part of the type.
        Dialect::ClickHouse => format!("{name} {}{default}", clickhouse_type(column)),
        // Oracle wants DEFAULT before NOT NULL.
        Dialect::Oracle => format!(
            "{name} {}{default}{}",
            column.data_type,
            if column.nullable { " NULL" } else { " NOT NULL" }
        ),
        // SQL Server: last, so `WITH VALUES` can follow the default.
        Dialect::SqlServer => format!(
            "{name} {}{}{default}",
            column.data_type,
            if column.nullable { " NULL" } else { " NOT NULL" }
        ),
        // MySQL: a generated column's expression comes before NOT NULL;
        // its other attributes go anywhere. A TIMESTAMP says NULL, which
        // it otherwise isn't where `explicit_defaults_for_timestamp` is off.
        Dialect::Mysql => format!(
            "{name} {}{}{}{default}",
            column.data_type,
            column.extra.as_deref().map(str::trim).filter(|x| !x.is_empty()).map(|x| format!(" {x}")).unwrap_or_default(),
            match column.nullable {
                false => " NOT NULL",
                true if column.data_type.trim().to_ascii_lowercase().starts_with("timestamp") => " NULL",
                true => "",
            }
        ),
        _ => format!(
            "{name} {}{}{default}",
            column.data_type,
            if column.nullable { "" } else { " NOT NULL" }
        ),
    }
}

/// `Nullable(T)` when the column takes NULL.
fn clickhouse_type(column: &ColumnDef) -> String {
    let ty = column.data_type.trim();
    let inner = ty.strip_prefix("Nullable(").and_then(|t| t.strip_suffix(')')).unwrap_or(ty);
    if column.nullable { format!("Nullable({inner})") } else { inner.to_string() }
}

fn mongo_collection(table: &TableInfo) -> String {
    format!("db.getCollection({})", Dialect::Redis.literal(&tm_core::Value::Text(table.name.clone())))
}

fn json_key(name: &str) -> String {
    Dialect::Redis.literal(&tm_core::Value::Text(name.to_string()))
}

/// The statements that apply `changes` to `table`, in order.
pub fn alter_table(d: Dialect, table: &TableInfo, changes: &[Change]) -> Result<Vec<String>, SchemaError> {
    let t = d.qualified(table);
    let q = |name: &str| d.quote_ident(name);
    let mut out = Vec::new();
    for change in changes {
        match (d, change) {
            (Dialect::Redis, _) => return refuse("Redis keys have no columns to change"),

            // MongoDB: fields across every document.
            (Dialect::Mongo, Change::Rename { from, to }) => out.push(format!(
                "{}.updateMany({{}}, {{$rename: {{{}: {}}}}})",
                mongo_collection(table),
                json_key(from),
                json_key(to)
            )),
            (Dialect::Mongo, Change::Drop(name)) => out.push(format!(
                "{}.updateMany({{}}, {{$unset: {{{}: \"\"}}}})",
                mongo_collection(table),
                json_key(name)
            )),
            (Dialect::Mongo, Change::Add(column)) => match column.default.as_deref().map(str::trim) {
                Some(value) if !value.is_empty() => out.push(format!(
                    "{}.updateMany({{{}: {{$exists: false}}}}, {{$set: {{{}: {value}}}}})",
                    mongo_collection(table),
                    json_key(&column.name),
                    json_key(&column.name)
                )),
                _ => return refuse("a new field needs a default value to set on every document"),
            },
            (Dialect::Mongo, Change::Alter { .. }) => {
                return refuse("MongoDB fields have no declared type; update the documents instead");
            }

            (_, Change::Add(column)) => {
                out.push(add_column(d, table, column)?);
                if let Some(comment) = column.comment().filter(|_| !inline_comment(d)) {
                    out.extend(set_comment(d, table, &column.name, Some(comment), false));
                }
            }

            (_, Change::Drop(name)) => match d {
                Dialect::Cassandra => out.push(format!("ALTER TABLE {t} DROP {}", q(name))),
                // A column with a default constraint can't be dropped.
                Dialect::SqlServer => {
                    out.push(sqlserver_drop_default(table, name));
                    out.push(format!("ALTER TABLE {t} DROP COLUMN {}", q(name)));
                }
                _ => out.push(format!("ALTER TABLE {t} DROP COLUMN {}", q(name))),
            },

            (_, Change::Rename { from, to }) => out.push(match d {
                Dialect::Cassandra => format!("ALTER TABLE {t} RENAME {} TO {}", q(from), q(to)),
                Dialect::SqlServer => format!(
                    "EXEC sp_rename {}, {}, 'COLUMN'",
                    d.quote_str(&format!("{t}.{}", q(from))),
                    d.quote_str(to)
                ),
                _ => format!("ALTER TABLE {t} RENAME COLUMN {} TO {}", q(from), q(to)),
            }),

            (_, Change::Alter { from, to }) => out.extend(alter_column(d, table, from, to)?),
        }
    }
    Ok(out)
}

/// `ALTER TABLE … ADD` for a new column.
fn add_column(d: Dialect, table: &TableInfo, column: &ColumnDef) -> Result<String, SchemaError> {
    let t = d.qualified(table);
    Ok(match d {
        Dialect::Cassandra => format!("ALTER TABLE {t} ADD {}", definition(d, column)),
        // WITH VALUES: existing rows get the default, as elsewhere.
        Dialect::SqlServer if column.default.as_deref().is_some_and(|x| !x.trim().is_empty()) => {
            format!("ALTER TABLE {t} ADD {} WITH VALUES", definition(d, column))
        }
        Dialect::SqlServer => format!("ALTER TABLE {t} ADD {}", definition(d, column)),
        Dialect::Oracle => format!("ALTER TABLE {t} ADD ({})", definition(d, column)),
        Dialect::Sqlite if !column.nullable && column.default.as_deref().is_none_or(|x| x.trim().is_empty()) => {
            return refuse(format!("SQLite can only add NOT NULL column `{}` with a default", column.name));
        }
        Dialect::BigQuery if !column.nullable => {
            return refuse(format!("BigQuery can't add a REQUIRED column (`{}`) to an existing table", column.name));
        }
        _ => format!("ALTER TABLE {t} ADD COLUMN {}", definition(d, column)),
    })
}

fn sqlserver_drop_default(table: &TableInfo, column: &str) -> String {
    let d = Dialect::SqlServer;
    format!(
        "DECLARE @default sysname = (SELECT dc.name FROM sys.default_constraints dc \
         JOIN sys.columns c ON c.default_object_id = dc.object_id \
         WHERE dc.parent_object_id = OBJECT_ID({}) AND c.name = {}); \
         IF @default IS NOT NULL BEGIN \
         DECLARE @drop nvarchar(max) = N'ALTER TABLE {} DROP CONSTRAINT ' + QUOTENAME(@default); \
         EXEC sp_executesql @drop; END",
        d.quote_str(&d.qualified(table)),
        d.quote_str(column),
        d.qualified(table).replace('\'', "''")
    )
}

fn alter_column(d: Dialect, table: &TableInfo, from: &ColumnDef, to: &ColumnDef) -> Result<Vec<String>, SchemaError> {
    let t = d.qualified(table);
    let c = d.quote_ident(&to.name);
    let type_changed = !from.data_type.trim().eq_ignore_ascii_case(to.data_type.trim());
    let null_changed = from.nullable != to.nullable;
    let default = to.default.as_deref().map(str::trim).filter(|x| !x.is_empty());
    let default_changed = from.default.as_deref().map(str::trim).filter(|x| !x.is_empty()) != default;
    let mut out = Vec::new();
    match d {
        Dialect::Postgres | Dialect::DuckDb => {
            if type_changed {
                let using = if d == Dialect::Postgres { format!(" USING {c}::{}", to.data_type) } else { String::new() };
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} TYPE {}{using}", to.data_type));
            }
            if null_changed {
                let action = if to.nullable { "DROP NOT NULL" } else { "SET NOT NULL" };
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} {action}"));
            }
            if default_changed {
                out.push(match default {
                    Some(x) => format!("ALTER TABLE {t} ALTER COLUMN {c} SET DEFAULT {x}"),
                    None => format!("ALTER TABLE {t} ALTER COLUMN {c} DROP DEFAULT"),
                });
            }
        }
        // The whole definition, restated.
        Dialect::Mysql => out.push(format!("ALTER TABLE {t} MODIFY COLUMN {}", definition(d, to))),
        Dialect::ClickHouse => {
            if type_changed || null_changed || default.is_some() {
                let default = default.map(|x| format!(" DEFAULT {x}")).unwrap_or_default();
                out.push(format!("ALTER TABLE {t} MODIFY COLUMN {c} {}{default}", clickhouse_type(to)));
            }
            if default_changed && default.is_none() {
                out.push(format!("ALTER TABLE {t} MODIFY COLUMN {c} REMOVE DEFAULT"));
            }
        }
        Dialect::BigQuery => {
            if type_changed {
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} SET DATA TYPE {}", to.data_type));
            }
            if null_changed {
                if !to.nullable {
                    return refuse("BigQuery can't make an existing column REQUIRED");
                }
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} DROP NOT NULL"));
            }
            if default_changed {
                out.push(match default {
                    Some(x) => format!("ALTER TABLE {t} ALTER COLUMN {c} SET DEFAULT {x}"),
                    None => format!("ALTER TABLE {t} ALTER COLUMN {c} DROP DEFAULT"),
                });
            }
        }
        Dialect::Snowflake => {
            if type_changed {
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} SET DATA TYPE {}", to.data_type));
            }
            if null_changed {
                let action = if to.nullable { "DROP NOT NULL" } else { "SET NOT NULL" };
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} {action}"));
            }
            if default_changed {
                match default {
                    None => out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} DROP DEFAULT")),
                    Some(_) => return refuse("Snowflake can only set a column's default to a sequence; recreate the column"),
                }
            }
        }
        Dialect::SqlServer => {
            if type_changed || null_changed {
                let null = if to.nullable { "NULL" } else { "NOT NULL" };
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {c} {} {null}", to.data_type));
            }
            if default_changed {
                out.push(sqlserver_drop_default(table, &to.name));
                if let Some(x) = default {
                    out.push(format!("ALTER TABLE {t} ADD DEFAULT {x} FOR {c}"));
                }
            }
        }
        Dialect::Oracle => {
            // Restating an unchanged NULL / NOT NULL is an error in Oracle.
            let mut parts = vec![c.clone()];
            if type_changed {
                parts.push(to.data_type.clone());
            }
            if default_changed {
                parts.push(format!("DEFAULT {}", default.unwrap_or("NULL")));
            }
            if null_changed {
                parts.push(if to.nullable { "NULL".into() } else { "NOT NULL".into() });
            }
            out.push(format!("ALTER TABLE {t} MODIFY ({})", parts.join(" ")));
        }
        Dialect::Sqlite => {
            return refuse(format!(
                "SQLite can't change the type, NULL or default of `{}` in place; create a new table and copy the rows",
                to.name
            ));
        }
        Dialect::Cassandra => return refuse("Cassandra can't change a column's type"),
        Dialect::Redis | Dialect::Mongo => return refuse("this engine has no column types"),
    }
    // MySQL's restated definition carries the comment.
    if from.comment() != to.comment() && d != Dialect::Mysql {
        out.extend(set_comment(d, table, &to.name, to.comment(), from.comment().is_some()));
    }
    Ok(out)
}

/// `CREATE TABLE` with the given columns; the primary key is the columns
/// marked as such.
pub fn create_table(d: Dialect, table: &TableInfo, columns: &[ColumnDef]) -> Result<String, SchemaError> {
    if d == Dialect::Mongo {
        return Ok(format!("db.createCollection({})", json_key(&table.name)));
    }
    if d == Dialect::Redis {
        return refuse("Redis has no tables; add keys instead");
    }
    let columns: Vec<&ColumnDef> = columns.iter().filter(|c| !c.name.trim().is_empty()).collect();
    if columns.is_empty() {
        return refuse("a table needs at least one column");
    }
    if let Some(c) = columns.iter().find(|c| c.data_type.trim().is_empty()) {
        return refuse(format!("column `{}` needs a type", c.name));
    }
    let key: Vec<String> = columns.iter().filter(|c| c.primary_key).map(|c| d.quote_ident(&c.name)).collect();
    let mut lines: Vec<String> = columns.iter().map(|c| format!("  {}", definition(d, c))).collect();
    let t = d.qualified(table);
    match d {
        Dialect::Cassandra if key.is_empty() => return refuse("a Cassandra table needs a primary key"),
        Dialect::ClickHouse => {
            let order = if key.is_empty() { "tuple()".to_string() } else { format!("({})", key.join(", ")) };
            return Ok(format!("CREATE TABLE {t} (\n{}\n) ENGINE = MergeTree ORDER BY {order}", lines.join(",\n")));
        }
        _ => {}
    }
    if !key.is_empty() {
        let enforced = if d == Dialect::BigQuery { " NOT ENFORCED" } else { "" };
        lines.push(format!("  PRIMARY KEY ({}){enforced}", key.join(", ")));
    }
    Ok(format!("CREATE TABLE {t} (\n{}\n)", lines.join(",\n")))
}

pub fn drop_table(d: Dialect, table: &TableInfo) -> Result<String, SchemaError> {
    Ok(match d {
        Dialect::Mongo => format!("{}.drop()", mongo_collection(table)),
        Dialect::Redis => return refuse("Redis has no tables to drop"),
        _ if table.kind == TableKind::View => format!("DROP VIEW {}", d.qualified(table)),
        _ => format!("DROP TABLE {}", d.qualified(table)),
    })
}

/// Delete every row, keeping the table.
pub fn truncate_table(d: Dialect, table: &TableInfo) -> Result<String, SchemaError> {
    let t = d.qualified(table);
    Ok(match d {
        _ if table.kind == TableKind::View => return refuse("a view has no rows of its own"),
        Dialect::Sqlite => format!("DELETE FROM {t}"),
        Dialect::Cassandra => format!("TRUNCATE {t}"),
        Dialect::Mongo => format!("{}.deleteMany({{}})", mongo_collection(table)),
        Dialect::Redis => return refuse("emptying every key is FLUSHDB; run it from a query tab if you mean it"),
        _ => format!("TRUNCATE TABLE {t}"),
    })
}

/// `CREATE INDEX` on plain columns (see [`make_index`] for the rest an
/// index can say).
pub fn create_index(d: Dialect, table: &TableInfo, name: &str, columns: &[String], unique: bool) -> Result<String, SchemaError> {
    let index = tm_core::IndexInfo { name: name.into(), columns: columns.to_vec(), unique, ..Default::default() };
    make_index(d, table, &index).map(|mut statements| statements.remove(0))
}

pub fn drop_index(d: Dialect, table: &TableInfo, name: &str) -> Result<String, SchemaError> {
    let index = d.quote_ident(name);
    Ok(match d {
        Dialect::Mysql | Dialect::SqlServer => format!("DROP INDEX {index} ON {}", d.qualified(table)),
        // Postgres indexes live in the table's schema.
        Dialect::Postgres | Dialect::DuckDb => match &table.schema {
            Some(schema) => format!("DROP INDEX {}.{index}", d.quote_ident(schema)),
            None => format!("DROP INDEX {index}"),
        },
        Dialect::Mongo => format!("{}.dropIndex({})", mongo_collection(table), json_key(name)),
        Dialect::ClickHouse | Dialect::BigQuery | Dialect::Snowflake | Dialect::Redis => {
            return refuse("this engine has no DROP INDEX");
        }
        _ => format!("DROP INDEX {index}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            data_type: ty.into(),
            nullable,
            default: default.map(String::from),
            primary_key: false,
            comment: None,
            ..Default::default()
        }
    }

    fn noted(column: ColumnDef, comment: &str) -> ColumnDef {
        ColumnDef { comment: Some(comment.into()), ..column }
    }

    fn table() -> TableInfo {
        TableInfo::new("users")
    }

    #[test]
    fn diffs_editor_rows() {
        let edits = vec![
            ColumnEdit { original: Some(col("id", "int", false, None)), current: Some(col("id", "int", false, None)) },
            ColumnEdit {
                original: Some(col("name", "text", true, None)),
                current: Some(col("full_name", "varchar(80)", false, None)),
            },
            ColumnEdit { original: Some(col("old", "text", true, None)), current: None },
            ColumnEdit { original: None, current: Some(col("age", "int", true, Some("0"))) },
            ColumnEdit { original: None, current: Some(col("", "int", true, None)) },
        ];
        assert_eq!(
            changes(&edits),
            vec![
                Change::Rename { from: "name".into(), to: "full_name".into() },
                Change::Alter { from: col("full_name", "text", true, None), to: col("full_name", "varchar(80)", false, None) },
                Change::Drop("old".into()),
                Change::Add(col("age", "int", true, Some("0"))),
            ]
        );
    }

    #[test]
    fn postgres_statements() {
        let changes = vec![
            Change::Rename { from: "name".into(), to: "full_name".into() },
            Change::Alter { from: col("full_name", "text", true, Some("''")), to: col("full_name", "varchar(80)", false, None) },
            Change::Drop("old".into()),
            Change::Add(col("age", "integer", false, Some("0"))),
        ];
        assert_eq!(
            alter_table(Dialect::Postgres, &table(), &changes).unwrap(),
            vec![
                r#"ALTER TABLE "users" RENAME COLUMN "name" TO "full_name""#,
                r#"ALTER TABLE "users" ALTER COLUMN "full_name" TYPE varchar(80) USING "full_name"::varchar(80)"#,
                r#"ALTER TABLE "users" ALTER COLUMN "full_name" SET NOT NULL"#,
                r#"ALTER TABLE "users" ALTER COLUMN "full_name" DROP DEFAULT"#,
                r#"ALTER TABLE "users" DROP COLUMN "old""#,
                r#"ALTER TABLE "users" ADD COLUMN "age" integer NOT NULL DEFAULT 0"#,
            ]
        );
    }

    #[test]
    fn other_engines() {
        let alter = Change::Alter { from: col("n", "int", true, None), to: col("n", "bigint", false, Some("1")) };
        assert_eq!(
            alter_table(Dialect::Mysql, &table(), std::slice::from_ref(&alter)).unwrap(),
            vec!["ALTER TABLE `users` MODIFY COLUMN `n` bigint NOT NULL DEFAULT 1"]
        );
        assert_eq!(
            alter_table(Dialect::ClickHouse, &table(), std::slice::from_ref(&alter)).unwrap(),
            vec!["ALTER TABLE `users` MODIFY COLUMN `n` bigint DEFAULT 1"]
        );
        let sqlserver = alter_table(Dialect::SqlServer, &table(), std::slice::from_ref(&alter)).unwrap();
        assert_eq!(sqlserver[0], "ALTER TABLE [users] ALTER COLUMN [n] bigint NOT NULL");
        assert!(sqlserver[1].starts_with("DECLARE @default sysname"));
        assert_eq!(sqlserver[2], "ALTER TABLE [users] ADD DEFAULT 1 FOR [n]");
        assert_eq!(
            alter_table(Dialect::Oracle, &table(), std::slice::from_ref(&alter)).unwrap(),
            vec![r#"ALTER TABLE "users" MODIFY ("n" bigint DEFAULT 1 NOT NULL)"#]
        );
        assert!(alter_table(Dialect::Sqlite, &table(), std::slice::from_ref(&alter)).is_err());
        assert!(alter_table(Dialect::BigQuery, &table(), std::slice::from_ref(&alter)).is_err());
        assert_eq!(
            alter_table(Dialect::SqlServer, &table(), &[Change::Rename { from: "a".into(), to: "b".into() }]).unwrap(),
            vec!["EXEC sp_rename '[users].[a]', 'b', 'COLUMN'"]
        );
        assert_eq!(
            alter_table(Dialect::Mongo, &table(), &[Change::Rename { from: "a".into(), to: "b".into() }]).unwrap(),
            vec![r#"db.getCollection("users").updateMany({}, {$rename: {"a": "b"}})"#]
        );
        assert!(alter_table(Dialect::Sqlite, &table(), &[Change::Add(col("x", "int", false, None))]).is_err());
        assert_eq!(
            alter_table(Dialect::Sqlite, &table(), &[Change::Add(col("x", "int", false, Some("0")))]).unwrap(),
            vec![r#"ALTER TABLE "users" ADD COLUMN "x" int NOT NULL DEFAULT 0"#]
        );
    }

    #[test]
    fn creates_drops_and_truncates() {
        let mut id = col("id", "Int64", false, None);
        id.primary_key = true;
        let columns = vec![id, col("note", "String", true, None)];
        assert_eq!(
            create_table(Dialect::ClickHouse, &table(), &columns).unwrap(),
            "CREATE TABLE `users` (\n  `id` Int64,\n  `note` Nullable(String)\n) ENGINE = MergeTree ORDER BY (`id`)"
        );
        assert_eq!(
            create_table(Dialect::Postgres, &table(), &columns).unwrap(),
            "CREATE TABLE \"users\" (\n  \"id\" Int64 NOT NULL,\n  \"note\" String,\n  PRIMARY KEY (\"id\")\n)"
        );
        assert!(create_table(Dialect::Postgres, &table(), &[col("x", "", true, None)]).is_err());
        let view = TableInfo { kind: TableKind::View, ..TableInfo::new("v") };
        assert_eq!(drop_table(Dialect::Mysql, &view).unwrap(), "DROP VIEW `v`");
        assert_eq!(truncate_table(Dialect::Sqlite, &table()).unwrap(), "DELETE FROM \"users\"");
        assert_eq!(truncate_table(Dialect::Postgres, &table()).unwrap(), "TRUNCATE TABLE \"users\"");
        assert!(truncate_table(Dialect::Postgres, &view).is_err());
        assert_eq!(
            create_index(Dialect::Postgres, &table(), "by_name", &["name".into()], true).unwrap(),
            "CREATE UNIQUE INDEX \"by_name\" ON \"users\" (\"name\")"
        );
        let scoped = TableInfo { schema: Some("app".into()), ..table() };
        assert_eq!(drop_index(Dialect::Postgres, &scoped, "by_name").unwrap(), "DROP INDEX \"app\".\"by_name\"");
        assert_eq!(drop_index(Dialect::Mysql, &table(), "by_name").unwrap(), "DROP INDEX `by_name` ON `users`");
    }

    /// Every kind of change on live servers: `TM_TEST_POSTGRES`,
    /// `TM_TEST_MYSQL`, `TM_TEST_SQLSERVER`, `TM_TEST_CLICKHOUSE`.
    #[test]
    fn alters_tables_on_live_servers() {
        for var in ["TM_TEST_POSTGRES", "TM_TEST_MYSQL", "TM_TEST_SQLSERVER", "TM_TEST_CLICKHOUSE"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
            let d = db.dialect();
            let table = TableInfo::new("tm_schema_test");
            db.execute(&format!("DROP TABLE IF EXISTS {}", d.qualified(&table))).unwrap();
            let (int, text, big) = match d {
                Dialect::ClickHouse => ("Int32", "String", "Int64"),
                Dialect::SqlServer => ("int", "nvarchar(100)", "bigint"),
                _ => ("int", "varchar(100)", "bigint"),
            };
            let mut id = col("id", int, false, None);
            id.primary_key = true;
            let create = create_table(d, &table, &[id, col("name", text, true, None), col("old", text, true, None), col("n", int, true, None)]).unwrap();
            db.execute(&create).unwrap_or_else(|e| panic!("{var}: {e:#}\n{create}"));
            db.execute(&format!("INSERT INTO {} (id, name, old, n) VALUES (1, 'a', 'x', 5)", d.qualified(&table))).unwrap();

            let changes = vec![
                Change::Rename { from: "name".into(), to: "full_name".into() },
                Change::Alter { from: col("n", int, true, None), to: col("n", big, false, Some("7")) },
                Change::Drop("old".into()),
                Change::Add(col("age", int, true, Some("0"))),
            ];
            for statement in alter_table(d, &table, &changes).unwrap() {
                db.execute(&statement).unwrap_or_else(|e| panic!("{var}: {e:#}\n{statement}"));
            }
            let columns = db.columns(&table).unwrap();
            let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, ["id", "full_name", "n", "age"], "{var}");
            let n = &columns[2];
            assert!(n.data_type.to_lowercase().contains(&big.to_lowercase()), "{var}: {}", n.data_type);
            assert!(!n.nullable, "{var}");
            assert!(n.default.as_deref().is_some_and(|d| d.contains('7')), "{var}: {:?}", n.default);
            let row = db.execute(&format!("SELECT full_name, n, age FROM {}", d.qualified(&table))).unwrap().rows;
            assert_eq!(row[0].iter().map(|v| v.to_string()).collect::<Vec<_>>(), ["a", "5", "0"], "{var}");

            db.execute(&truncate_table(d, &table).unwrap()).unwrap();
            assert_eq!(db.count(&table, None).unwrap(), 0, "{var}");
            if d != Dialect::ClickHouse {
                let index = create_index(d, &table, "tm_schema_idx", &["full_name".into()], false).unwrap();
                db.execute(&index).unwrap();
                db.execute(&drop_index(d, &table, "tm_schema_idx").unwrap()).unwrap_or_else(|e| panic!("{var}: {e:#}"));
            }
            db.execute(&drop_table(d, &table).unwrap()).unwrap();
        }
    }

    #[test]
    fn comments_alone_are_changes() {
        let edits = vec![ColumnEdit {
            original: Some(col("email", "text", true, None)),
            current: Some(noted(col("email", "text", true, None), "Where receipts go")),
        }];
        assert_eq!(
            changes(&edits),
            vec![Change::Alter {
                from: col("email", "text", true, None),
                to: noted(col("email", "text", true, None), "Where receipts go"),
            }]
        );
        // A blank comment is no comment.
        let blank = vec![ColumnEdit {
            original: Some(col("email", "text", true, None)),
            current: Some(noted(col("email", "text", true, None), "  ")),
        }];
        assert!(changes(&blank).is_empty());
    }

    #[test]
    fn comment_statements() {
        let t = TableInfo { schema: Some("app".into()), ..table() };
        let plain = col("email", "text", true, None);
        let noted_ = noted(plain.clone(), "It's the login");
        let set = |d: Dialect, from: &ColumnDef, to: &ColumnDef| {
            alter_table(d, &t, &[Change::Alter { from: from.clone(), to: to.clone() }]).unwrap()
        };
        assert_eq!(set(Dialect::Postgres, &plain, &noted_), vec![r#"COMMENT ON COLUMN "app"."users"."email" IS 'It''s the login'"#]);
        assert_eq!(set(Dialect::Postgres, &noted_, &plain), vec![r#"COMMENT ON COLUMN "app"."users"."email" IS NULL"#]);
        assert_eq!(set(Dialect::Mysql, &plain, &noted_), vec!["ALTER TABLE `app`.`users` MODIFY COLUMN `email` text COMMENT 'It''s the login'"]);
        assert_eq!(set(Dialect::ClickHouse, &noted_, &plain), vec!["ALTER TABLE `app`.`users` COMMENT COLUMN `email` ''"]);
        assert_eq!(set(Dialect::Snowflake, &noted_, &plain), vec![r#"ALTER TABLE "app"."users" ALTER COLUMN "email" UNSET COMMENT"#]);
        assert_eq!(
            set(Dialect::BigQuery, &plain, &noted_),
            vec![r"ALTER TABLE `app`.`users` ALTER COLUMN `email` SET OPTIONS (description = 'It\'s the login')"]
        );
        let sqlserver = set(Dialect::SqlServer, &plain, &noted_);
        assert!(sqlserver[0].starts_with("EXEC sp_addextendedproperty @name = N'MS_Description', @value = N'It''s the login'"));
        assert!(sqlserver[0].ends_with("@level2type = N'COLUMN', @level2name = N'email'"));
        let renoted = noted(plain.clone(), "Login");
        assert!(set(Dialect::SqlServer, &noted_, &renoted)[0].starts_with("EXEC sp_updateextendedproperty"));
        assert!(set(Dialect::SqlServer, &noted_, &plain)[0].starts_with("EXEC sp_dropextendedproperty"));
        // A type change and a comment together.
        let retyped = noted(col("email", "varchar(200)", true, None), "Login");
        assert_eq!(
            set(Dialect::Postgres, &plain, &retyped),
            vec![
                r#"ALTER TABLE "app"."users" ALTER COLUMN "email" TYPE varchar(200) USING "email"::varchar(200)"#,
                r#"COMMENT ON COLUMN "app"."users"."email" IS 'Login'"#,
            ]
        );
    }

    #[test]
    fn new_columns_keep_their_comments() {
        let id = ColumnDef { primary_key: true, ..col("id", "int", false, None) };
        let columns = vec![id, noted(col("email", "text", true, None), "Login")];
        assert_eq!(
            create_table(Dialect::Mysql, &table(), &columns).unwrap(),
            "CREATE TABLE `users` (\n  `id` int NOT NULL,\n  `email` text COMMENT 'Login',\n  PRIMARY KEY (`id`)\n)"
        );
        assert!(column_comments(Dialect::Mysql, &table(), &columns).is_empty());
        assert_eq!(column_comments(Dialect::Postgres, &table(), &columns), vec![r#"COMMENT ON COLUMN "users"."email" IS 'Login'"#]);
        assert_eq!(
            alter_table(Dialect::Postgres, &table(), &[Change::Add(columns[1].clone())]).unwrap(),
            vec![r#"ALTER TABLE "users" ADD COLUMN "email" text"#, r#"COMMENT ON COLUMN "users"."email" IS 'Login'"#]
        );
        assert_eq!(
            alter_table(Dialect::ClickHouse, &table(), &[Change::Add(columns[1].clone())]).unwrap(),
            vec!["ALTER TABLE `users` ADD COLUMN `email` Nullable(text) COMMENT 'Login'"]
        );
    }
}
