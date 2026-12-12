//! Databases and schemas created and dropped, on the engines that have
//! them as things to create (a SQLite or DuckDB database is a file; Redis
//! has sixteen numbered ones; MongoDB makes one on its first write).

use tm_core::Dialect;

use crate::{SchemaError, refuse};

/// Whether `d` creates and drops databases with a statement.
pub fn creates_databases(d: Dialect) -> bool {
    matches!(
        d,
        Dialect::Postgres | Dialect::Mysql | Dialect::SqlServer | Dialect::ClickHouse | Dialect::Snowflake | Dialect::Cassandra
    )
}

/// Whether `d` creates and drops schemas within a database.
pub fn creates_schemas(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::SqlServer | Dialect::DuckDb | Dialect::Snowflake | Dialect::BigQuery)
}

fn check(name: &str) -> Result<(), SchemaError> {
    if name.trim().is_empty() { refuse("it needs a name") } else { Ok(()) }
}

pub fn create_database(d: Dialect, name: &str) -> Result<String, SchemaError> {
    check(name)?;
    let q = d.quote_ident(name);
    Ok(match d {
        // A keyspace, kept on one node: change its replication to suit.
        Dialect::Cassandra => {
            format!("CREATE KEYSPACE {q} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}")
        }
        _ if creates_databases(d) => format!("CREATE DATABASE {q}"),
        _ => return refuse("this engine's databases aren't created with a statement"),
    })
}

pub fn drop_database(d: Dialect, name: &str) -> Result<String, SchemaError> {
    check(name)?;
    let q = d.quote_ident(name);
    Ok(match d {
        Dialect::Cassandra => format!("DROP KEYSPACE {q}"),
        _ if creates_databases(d) => format!("DROP DATABASE {q}"),
        _ => return refuse("this engine's databases aren't dropped with a statement"),
    })
}

pub fn create_schema(d: Dialect, name: &str) -> Result<String, SchemaError> {
    check(name)?;
    match creates_schemas(d) {
        true => Ok(format!("CREATE SCHEMA {}", d.quote_ident(name))),
        false => refuse("this engine has no schemas to create"),
    }
}

/// Whether `d` renames a schema in place. SQL Server and DuckDB can't;
/// BigQuery's datasets keep their names.
pub fn renames_schemas(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::Snowflake)
}

/// The statement that renames schema `from` to `to`.
pub fn rename_schema(d: Dialect, from: &str, to: &str) -> Result<String, SchemaError> {
    check(to)?;
    if to == from {
        return refuse(format!("the schema is already called {to}"));
    }
    match renames_schemas(d) {
        true => Ok(format!("ALTER SCHEMA {} RENAME TO {}", d.quote_ident(from), d.quote_ident(to))),
        false => refuse("this engine can't rename a schema"),
    }
}

/// Dropping a schema that holds anything fails: its tables go first.
pub fn drop_schema(d: Dialect, name: &str) -> Result<String, SchemaError> {
    check(name)?;
    match creates_schemas(d) {
        true => Ok(format!("DROP SCHEMA {}", d.quote_ident(name))),
        false => refuse("this engine has no schemas to drop"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_create_and_drop_databases_and_schemas() {
        assert_eq!(create_database(Dialect::Postgres, "shop").unwrap(), "CREATE DATABASE \"shop\"");
        assert_eq!(drop_database(Dialect::Mysql, "shop").unwrap(), "DROP DATABASE `shop`");
        assert!(create_database(Dialect::Cassandra, "shop").unwrap().starts_with("CREATE KEYSPACE \"shop\""));
        assert!(create_database(Dialect::Sqlite, "shop").is_err());
        assert_eq!(create_schema(Dialect::SqlServer, "sales").unwrap(), "CREATE SCHEMA [sales]");
        assert_eq!(drop_schema(Dialect::Postgres, "sales").unwrap(), "DROP SCHEMA \"sales\"");
        assert!(create_schema(Dialect::Mysql, "sales").is_err());
        assert!(create_database(Dialect::Postgres, " ").is_err());
    }

    #[test]
    fn engines_rename_schemas() {
        assert_eq!(rename_schema(Dialect::Postgres, "sales", "crm").unwrap(), "ALTER SCHEMA \"sales\" RENAME TO \"crm\"");
        assert_eq!(rename_schema(Dialect::Snowflake, "SALES", "CRM").unwrap(), "ALTER SCHEMA \"SALES\" RENAME TO \"CRM\"");
        assert!(rename_schema(Dialect::SqlServer, "sales", "crm").is_err());
        assert!(rename_schema(Dialect::DuckDb, "sales", "crm").is_err());
        assert!(rename_schema(Dialect::Postgres, "sales", "sales").is_err());
        assert!(rename_schema(Dialect::Postgres, "sales", " ").is_err());
    }
}
