//! Amazon Redshift's catalog. Redshift answers on the PostgreSQL protocol
//! but forked from PostgreSQL 8.0: the catalog functions the driver uses
//! elsewhere (`format`, `regclass` casts, `WITH ORDINALITY`, table sizes)
//! aren't there. Its own `svv_*` views are, and they also see late-binding
//! views and external (Spectrum) tables. Redshift has no indexes or
//! triggers, and keeps keys only as declarations.
//!
//! Everything here goes over the simple query protocol, with names quoted
//! into the text: Redshift's leader-node views are happiest that way.

use anyhow::{Context as _, Result};
use postgres::{Client, SimpleQueryMessage};
use tm_core::{ColumnInfo, Dialect, ObjectInfo, ObjectKind, TableColumns, TableInfo, TableKind, TableStats};

/// Schemas of Redshift's own.
const SYSTEM: &str = "('pg_catalog', 'information_schema', 'pg_internal', 'pg_automv', 'catalog_history', \
                      'pg_auto_copy', 'pg_s3', 'pg_mv')";

/// Each row's values as text (NULL as `None`).
fn rows(client: &mut Client, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    Ok(client
        .simple_query(sql)?
        .into_iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::Row(row) => Some((0..row.len()).map(|ix| row.get(ix).map(str::to_string)).collect()),
            _ => None,
        })
        .collect())
}

/// `text` as a string literal.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}

fn text(row: &[Option<String>], ix: usize) -> String {
    row.get(ix).cloned().flatten().unwrap_or_default()
}

fn schema(table: &TableInfo) -> &str {
    table.schema.as_deref().unwrap_or("public")
}

/// `character varying` with its length, `numeric` with its precision and
/// scale: a column's type as written.
fn column_type(data_type: &str, length: Option<&str>, precision: Option<&str>, scale: Option<&str>) -> String {
    match (data_type, length, precision, scale) {
        ("character varying" | "character", Some(length), ..) => format!("{data_type}({length})"),
        ("numeric", _, Some(precision), Some(scale)) => format!("numeric({precision},{scale})"),
        _ => data_type.to_string(),
    }
}

pub(crate) fn tables(client: &mut Client) -> Result<Vec<TableInfo>> {
    let rows = rows(
        client,
        &format!(
            "SELECT table_schema, table_name, table_type FROM svv_tables \
             WHERE table_catalog = current_database() AND table_schema NOT IN {SYSTEM} \
               AND table_schema NOT LIKE 'pg_temp%' \
             ORDER BY table_schema = 'public' DESC, table_schema, table_type = 'VIEW', table_name"
        ),
    )?;
    Ok(rows
        .iter()
        .map(|row| TableInfo {
            schema: Some(text(row, 0)),
            name: text(row, 1),
            kind: if text(row, 2) == "VIEW" { TableKind::View } else { TableKind::Table },
        })
        .collect())
}

pub(crate) fn columns(client: &mut Client, table: &TableInfo) -> Result<Vec<ColumnInfo>> {
    let (schema, name) = (literal(schema(table)), literal(&table.name));
    let rows = rows(
        client,
        &format!(
            "SELECT column_name, data_type, character_maximum_length, numeric_precision, numeric_scale, \
                    is_nullable, column_default, remarks \
             FROM svv_columns \
             WHERE table_catalog = current_database() AND table_schema = {schema} AND table_name = {name} \
             ORDER BY ordinal_position"
        ),
    )?;
    // Declared, not enforced, and only for tables.
    let keys = self::rows(
        client,
        &format!(
            "SELECT k.column_name FROM information_schema.table_constraints c \
             JOIN information_schema.key_column_usage k \
               ON k.constraint_schema = c.constraint_schema AND k.constraint_name = c.constraint_name \
              AND k.table_name = c.table_name \
             WHERE c.constraint_type = 'PRIMARY KEY' AND c.table_schema = {schema} AND c.table_name = {name}"
        ),
    )
    .unwrap_or_default();
    Ok(rows
        .iter()
        .map(|row| {
            let name = text(row, 0);
            ColumnInfo {
                primary_key: keys.iter().any(|key| text(key, 0) == name),
                data_type: column_type(&text(row, 1), row[2].as_deref(), row[3].as_deref(), row[4].as_deref()),
                nullable: text(row, 5) != "NO",
                default: row[6].clone(),
                comment: tm_core::comment(row[7].clone()),
                name,
                ..Default::default()
            }
        })
        .collect())
}

pub(crate) fn all_columns(client: &mut Client) -> Result<Vec<TableColumns>> {
    let rows = rows(
        client,
        &format!(
            "SELECT table_schema, table_name, column_name, data_type, character_maximum_length, \
                    numeric_precision, numeric_scale \
             FROM svv_columns \
             WHERE table_catalog = current_database() AND table_schema NOT IN {SYSTEM} \
               AND table_schema NOT LIKE 'pg_temp%' \
             ORDER BY table_schema, table_name, ordinal_position"
        ),
    )?;
    Ok(tm_core::group_columns(rows.iter().map(|row| {
        let data_type = column_type(&text(row, 3), row[4].as_deref(), row[5].as_deref(), row[6].as_deref());
        (Some(text(row, 0)), text(row, 1), text(row, 2), data_type)
    })))
}

/// `SHOW TABLE` and `SHOW VIEW` give the statement as Redshift keeps it,
/// with its distribution and sort keys. Without them (an external table,
/// or too few privileges), one from the columns.
pub(crate) fn ddl(client: &mut Client, table: &TableInfo, columns: &[ColumnInfo]) -> Result<Option<String>> {
    let name = Dialect::Postgres.qualified(&TableInfo { schema: Some(schema(table).into()), ..table.clone() });
    let what = if table.kind == TableKind::View { "VIEW" } else { "TABLE" };
    let shown = rows(client, &format!("SHOW {what} {name}")).ok();
    if let Some(ddl) = shown.as_ref().and_then(|rows| rows.first()).map(|row| text(row, 0)).filter(|ddl| !ddl.is_empty())
    {
        return Ok(Some(ddl.trim().to_string()));
    }
    if table.kind == TableKind::View {
        return Ok(None);
    }
    let lines: Vec<String> = columns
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
    Ok(Some(format!("CREATE TABLE {name} (\n{}\n);", lines.join(",\n"))))
}

/// `svv_table_info` keeps a count (deleted rows not yet vacuumed among
/// them), the size in 1 MB blocks and how the table is laid out. It has
/// no row for an empty table, which is counted.
pub(crate) fn stats(client: &mut Client, table: &TableInfo) -> Result<Option<TableStats>> {
    let found = rows(
        client,
        &format!(
            "SELECT tbl_rows, size, diststyle, sortkey1, unsorted, stats_off, skew_rows \
             FROM svv_table_info WHERE \"schema\" = {} AND \"table\" = {}",
            literal(schema(table)),
            literal(&table.name)
        ),
    )
    .ok()
    .and_then(|rows| rows.into_iter().next());
    let Some(row) = found else {
        return Ok(None);
    };
    let number = |ix: usize| text(&row, ix).parse::<f64>().ok();
    let mut extra = Vec::new();
    let mut note = |label: &str, value: Option<String>| {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            extra.push((label.to_string(), value));
        }
    };
    note("Distribution", row[2].clone());
    note("Sort key", row[3].clone());
    note("Unsorted", number(4).map(|n| format!("{n:.1}%")));
    note("Stats off", number(5).map(|n| format!("{n:.1}%")));
    note("Skew (rows)", number(6).map(|n| format!("{n:.2}")));
    Ok(Some(TableStats {
        rows: number(0).map(|n| n as u64),
        estimated: true,
        size_bytes: number(1).map(|mb| (mb * 1024.0 * 1024.0) as u64),
        extra,
        ..TableStats::default()
    }))
}

pub(crate) fn schemas(client: &mut Client) -> Result<Vec<String>> {
    let rows = rows(
        client,
        &format!(
            "SELECT nspname FROM pg_namespace \
             WHERE nspname NOT IN {SYSTEM} AND nspname NOT LIKE 'pg_temp%' AND nspname NOT LIKE 'pg_toast%' \
             ORDER BY nspname = 'public' DESC, nspname"
        ),
    )?;
    Ok(rows.iter().map(|row| text(row, 0)).collect())
}

/// The cluster's databases; datashares' and the system's aside.
pub(crate) fn databases(client: &mut Client) -> Result<Vec<String>> {
    let rows = rows(
        client,
        "SELECT database_name FROM svv_redshift_databases WHERE database_type = 'local' ORDER BY 1",
    )
    .or_else(|_| {
        rows(
            client,
            "SELECT datname FROM pg_database \
             WHERE datname NOT IN ('template0', 'template1', 'padb_harvest') ORDER BY 1",
        )
    })?;
    Ok(rows.iter().map(|row| text(row, 0)).collect())
}

/// Stored procedures and user-defined functions.
pub(crate) fn objects(client: &mut Client) -> Result<Vec<ObjectInfo>> {
    let rows = rows(
        client,
        &format!(
            "SELECT n.nspname, p.proname, p.prokind, oidvectortypes(p.proargtypes), p.prooid \
             FROM pg_proc_info p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname NOT IN {SYSTEM} AND n.nspname NOT LIKE 'pg_%' AND p.prokind IN ('f', 'p') \
             ORDER BY 1, 2"
        ),
    )
    .unwrap_or_default();
    Ok(rows
        .iter()
        .map(|row| ObjectInfo {
            schema: Some(text(row, 0)),
            name: text(row, 1),
            kind: if text(row, 2) == "p" { ObjectKind::Procedure } else { ObjectKind::Function },
            signature: format!("({})", text(row, 3)),
            id: text(row, 4),
        })
        .collect())
}

/// A procedure as `SHOW PROCEDURE` gives it; a function put back together
/// from its parts, Redshift having no `pg_get_functiondef`.
pub(crate) fn object_definition(client: &mut Client, object: &ObjectInfo) -> Result<Option<String>> {
    let name = Dialect::Postgres.qualified(&TableInfo {
        schema: object.schema.clone(),
        ..TableInfo::new(object.name.clone())
    });
    if object.kind == ObjectKind::Procedure {
        let shown = rows(client, &format!("SHOW PROCEDURE {name}{}", object.signature))?;
        return Ok(shown.first().map(|row| text(row, 0).trim().to_string()));
    }
    let oid: u32 = object.id.parse().context("bad object id")?;
    let row = rows(
        client,
        &format!(
            "SELECT format_type(p.prorettype, NULL), p.provolatile, l.lanname, p.prosrc \
             FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang WHERE p.oid = {oid}"
        ),
    )?;
    Ok(row.first().map(|row| {
        let volatility = match text(row, 1).as_str() {
            "i" => "IMMUTABLE",
            "s" => "STABLE",
            _ => "VOLATILE",
        };
        format!(
            "CREATE OR REPLACE FUNCTION {name}{} RETURNS {} {volatility} AS $$\n{}\n$$ LANGUAGE {};",
            object.signature,
            text(row, 0),
            text(row, 3).trim(),
            text(row, 2)
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_are_written_with_their_sizes() {
        assert_eq!(column_type("character varying", Some("256"), None, None), "character varying(256)");
        assert_eq!(column_type("character", Some("2"), None, None), "character(2)");
        assert_eq!(column_type("numeric", None, Some("18"), Some("2")), "numeric(18,2)");
        assert_eq!(column_type("integer", None, Some("32"), Some("0")), "integer");
        assert_eq!(column_type("super", None, None, None), "super");
    }

    #[test]
    fn names_are_quoted_into_literals() {
        assert_eq!(literal("o'brien"), "'o''brien'");
        assert_eq!(literal(r"a\b"), r"'a\\b'");
    }
}
