//! Tables renamed, moved to another schema, and copied under a new name,
//! with their rows or without.

use tm_core::{Dialect, TableInfo, TableKind};

use crate::{
    SchemaError,
    ddl::{Kind, split_ddl, tokens},
    mongo_collection, refuse,
};

/// The table `table` becomes, in the same schema.
fn sibling(table: &TableInfo, name: &str) -> TableInfo {
    TableInfo { schema: table.schema.clone(), name: name.to_string(), kind: TableKind::Table }
}

fn check_name(table: &TableInfo, name: &str) -> Result<(), SchemaError> {
    if name.trim().is_empty() {
        return refuse("the table needs a name");
    }
    if name == table.name {
        return refuse(format!("the table is already called {name}"));
    }
    Ok(())
}

/// The statement that renames `table` to `name`.
pub fn rename_table(d: Dialect, table: &TableInfo, name: &str) -> Result<String, SchemaError> {
    check_name(table, name)?;
    let t = d.qualified(table);
    let to = d.quote_ident(name);
    let view = table.kind == TableKind::View;
    Ok(match d {
        // MySQL renames views as it does tables.
        Dialect::Mysql => format!("RENAME TABLE {t} TO {}", d.qualified(&sibling(table, name))),
        _ if view => return refuse("a view is renamed by making it again under the new name"),
        Dialect::ClickHouse => format!("RENAME TABLE {t} TO {}", d.qualified(&sibling(table, name))),
        Dialect::SqlServer => format!("EXEC sp_rename {}, {}", d.quote_str(&t), d.quote_str(name)),
        Dialect::Mongo => format!("{}.renameCollection({})", mongo_collection(table), d.quote_str(name)),
        Dialect::Cassandra => return refuse("Cassandra can't rename a table"),
        Dialect::Redis => return refuse("Redis has no tables to rename"),
        _ => format!("ALTER TABLE {t} RENAME TO {to}"),
    })
}

/// Whether `d` moves a table or view to another schema of its database.
pub fn moves_to_schema(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::SqlServer | Dialect::Snowflake)
}

/// The statement that moves `table` (a table or a view) to `schema`, its
/// rows, indexes and keys with it.
pub fn move_to_schema(d: Dialect, table: &TableInfo, schema: &str) -> Result<String, SchemaError> {
    if schema.trim().is_empty() {
        return refuse("the schema needs a name");
    }
    if table.schema.as_deref() == Some(schema) {
        return refuse(format!("{} is in {schema} already", table.name));
    }
    let t = d.qualified(table);
    let to = TableInfo { schema: Some(schema.to_string()), ..table.clone() };
    let kind = if table.kind == TableKind::View { "VIEW" } else { "TABLE" };
    Ok(match d {
        // PostgreSQL's ALTER TABLE takes views and materialized views too.
        Dialect::Postgres => format!("ALTER TABLE {t} SET SCHEMA {}", d.quote_ident(schema)),
        Dialect::SqlServer => format!("ALTER SCHEMA {} TRANSFER {t}", d.quote_ident(schema)),
        // Snowflake moves by renaming into the other schema.
        Dialect::Snowflake => format!("ALTER {kind} {t} RENAME TO {}", d.qualified(&to)),
        _ => return refuse("this engine can't move a table to another schema"),
    })
}

/// The statements that copy `table` as `name`: its columns, and as much of
/// its keys, defaults and indexes as the engine copies, then its rows when
/// `rows`. SQLite copies from `ddl`, the table's DDL as its driver gives it.
pub fn duplicate_table(
    d: Dialect,
    table: &TableInfo,
    name: &str,
    rows: bool,
    ddl: Option<&str>,
) -> Result<Vec<String>, SchemaError> {
    check_name(table, name)?;
    if table.kind == TableKind::View {
        return refuse("a view has no rows of its own to copy; copy its definition instead");
    }
    let t = d.qualified(table);
    let copy = sibling(table, name);
    let n = d.qualified(&copy);
    let insert = format!("INSERT INTO {n} SELECT * FROM {t}");
    // Engines that copy a table's columns by selecting from it: the
    // columns, and the rows unless none match.
    let select_into = |create: String| if rows { create } else { format!("{create} WHERE 1 = 0") };
    Ok(match d {
        // Defaults, NOT NULLs, checks, indexes and comments; keys between
        // tables stay with the original.
        Dialect::Postgres => {
            let mut out = vec![format!("CREATE TABLE {n} (LIKE {t} INCLUDING ALL)")];
            if rows {
                out.push(format!("INSERT INTO {n} OVERRIDING SYSTEM VALUE SELECT * FROM {t}"));
            }
            out
        }
        Dialect::Mysql => [format!("CREATE TABLE {n} LIKE {t}")].into_iter().chain(rows.then_some(insert)).collect(),
        Dialect::Sqlite => {
            let ddl = ddl.ok_or_else(|| SchemaError("the table's CREATE TABLE wasn't read".into()))?;
            let (create, indexes) = split_ddl(ddl)?;
            let mut out = vec![renamed_create(&create, &n)?];
            out.extend(indexes.iter().filter_map(|index| renamed_index(index, &table.name, name)));
            out.extend(rows.then_some(insert));
            out
        }
        Dialect::DuckDb | Dialect::Oracle => vec![select_into(format!("CREATE TABLE {n} AS SELECT * FROM {t}"))],
        Dialect::SqlServer => vec![select_into(format!("SELECT * INTO {n} FROM {t}"))],
        Dialect::ClickHouse => [format!("CREATE TABLE {n} AS {t}")].into_iter().chain(rows.then_some(insert)).collect(),
        Dialect::Snowflake if rows => vec![format!("CREATE TABLE {n} CLONE {t}")],
        Dialect::BigQuery if rows => vec![format!("CREATE TABLE {n} COPY {t}")],
        Dialect::Snowflake | Dialect::BigQuery => vec![format!("CREATE TABLE {n} LIKE {t}")],
        Dialect::Mongo if rows => {
            vec![format!("{}.aggregate([{{$match: {{}}}}, {{$out: {}}}])", mongo_collection(table), d.quote_str(name))]
        }
        Dialect::Mongo => vec![format!("db.createCollection({})", d.quote_str(name))],
        Dialect::Cassandra => return refuse("Cassandra can't copy a table; create the new one and copy rows with COPY"),
        Dialect::Redis => return refuse("Redis has no tables to copy"),
    })
}

/// A SQLite `CREATE TABLE` made under the name `to` (already quoted).
fn renamed_create(create: &str, to: &str) -> Result<String, SchemaError> {
    let open = tokens(create)
        .into_iter()
        .find(|t| t.is(create, "("))
        .ok_or_else(|| SchemaError("the CREATE TABLE has no columns".into()))?;
    Ok(format!("CREATE TABLE {to} {}", &create[open.start..]))
}

/// A SQLite `CREATE [UNIQUE] INDEX name ON table (…)` for the copy: on it,
/// and named for it (`orders_by_day` → `archive_by_day`, else
/// `archive_orders_by_day`), as index names are the database's.
fn renamed_index(index: &str, from: &str, to: &str) -> Option<String> {
    let d = Dialect::Sqlite;
    let ts = tokens(index);
    let on = ts.iter().position(|t| t.word(index, "ON"))?;
    let (name, table) = (ts.get(on.checked_sub(1)?)?, ts.get(on + 1)?);
    if table.kind == Kind::Punct {
        return None;
    }
    let old = name.name(index);
    let new = match old.strip_prefix(from) {
        Some(rest) => format!("{to}{rest}"),
        None => format!("{to}_{old}"),
    };
    Some(format!(
        "{}{}{}{}{}",
        &index[..name.start],
        d.quote_ident(&new),
        &index[name.end..table.start],
        d.quote_ident(to),
        &index[table.end..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_rename_tables() {
        let orders = TableInfo::new("orders");
        assert_eq!(rename_table(Dialect::Postgres, &orders, "sales").unwrap(), "ALTER TABLE \"orders\" RENAME TO \"sales\"");
        assert_eq!(rename_table(Dialect::Mysql, &orders, "sales").unwrap(), "RENAME TABLE `orders` TO `sales`");
        assert_eq!(rename_table(Dialect::SqlServer, &orders, "sales").unwrap(), "EXEC sp_rename '[orders]', 'sales'");
        assert!(rename_table(Dialect::Postgres, &orders, "orders").is_err());
        assert!(rename_table(Dialect::Cassandra, &orders, "sales").is_err());
    }

    #[test]
    fn engines_move_tables_and_views_to_another_schema() {
        let orders = TableInfo { schema: Some("public".into()), ..TableInfo::new("orders") };
        let totals = TableInfo { schema: Some("dbo".into()), kind: TableKind::View, ..TableInfo::new("totals") };
        assert_eq!(
            move_to_schema(Dialect::Postgres, &orders, "sales").unwrap(),
            "ALTER TABLE \"public\".\"orders\" SET SCHEMA \"sales\""
        );
        assert_eq!(
            move_to_schema(Dialect::SqlServer, &totals, "sales").unwrap(),
            "ALTER SCHEMA [sales] TRANSFER [dbo].[totals]"
        );
        let snow = TableInfo { schema: Some("PUBLIC".into()), kind: TableKind::View, ..TableInfo::new("TOTALS") };
        assert_eq!(
            move_to_schema(Dialect::Snowflake, &snow, "SALES").unwrap(),
            "ALTER VIEW \"PUBLIC\".\"TOTALS\" RENAME TO \"SALES\".\"TOTALS\""
        );
        assert!(move_to_schema(Dialect::Postgres, &orders, "public").is_err());
        assert!(move_to_schema(Dialect::DuckDb, &orders, "sales").is_err());
        assert!(move_to_schema(Dialect::Mysql, &orders, "sales").is_err());
    }

    #[test]
    fn engines_copy_tables() {
        let orders = TableInfo::new("orders");
        assert_eq!(
            duplicate_table(Dialect::Mysql, &orders, "orders_copy", true, None).unwrap(),
            ["CREATE TABLE `orders_copy` LIKE `orders`", "INSERT INTO `orders_copy` SELECT * FROM `orders`"]
        );
        assert_eq!(
            duplicate_table(Dialect::SqlServer, &orders, "orders_copy", false, None).unwrap(),
            ["SELECT * INTO [orders_copy] FROM [orders] WHERE 1 = 0"]
        );
        let ddl = "CREATE TABLE orders (id INTEGER PRIMARY KEY, day TEXT);\n\
                   CREATE INDEX orders_by_day ON orders (day);\n\
                   CREATE UNIQUE INDEX \"lookup\" ON \"orders\" (\"id\", day);";
        assert_eq!(
            duplicate_table(Dialect::Sqlite, &orders, "archive", false, Some(ddl)).unwrap(),
            [
                "CREATE TABLE \"archive\" (id INTEGER PRIMARY KEY, day TEXT)",
                "CREATE INDEX \"archive_by_day\" ON \"archive\" (day)",
                "CREATE UNIQUE INDEX \"archive_lookup\" ON \"archive\" (\"id\", day)",
            ]
        );
    }
}
