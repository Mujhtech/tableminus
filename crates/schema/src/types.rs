//! What the structure editor offers in its menus: each engine's common
//! column types, and defaults that suit a column's type.

use tm_core::Dialect;

/// Common column types, as TablePlus lists them for the engine; any other
/// can still be typed. Types that need a length carry a usual one.
pub fn column_types(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Postgres => &[
            "bool", "bytea", "char", "date", "float4", "float8", "int2", "int4", "int8", "interval", "json", "jsonb",
            "numeric", "serial", "bigserial", "text", "time", "timestamp", "timestamptz", "timetz", "uuid", "varchar",
            "xml",
        ],
        Dialect::Mysql => &[
            "bigint", "binary(16)", "bit", "blob", "char(1)", "date", "datetime", "decimal(10,2)", "double", "float",
            "int", "json", "longblob", "longtext", "mediumint", "mediumtext", "smallint", "text", "time", "timestamp",
            "tinyint", "tinyint(1)", "varbinary(255)", "varchar(255)", "year",
        ],
        Dialect::Sqlite => &["INTEGER", "REAL", "TEXT", "BLOB", "NUMERIC", "BOOLEAN", "DATE", "DATETIME", "VARCHAR(255)"],
        Dialect::DuckDb => &[
            "BIGINT", "BLOB", "BOOLEAN", "DATE", "DECIMAL(18,3)", "DOUBLE", "FLOAT", "HUGEINT", "INTEGER", "INTERVAL",
            "JSON", "SMALLINT", "TIME", "TIMESTAMP", "TIMESTAMPTZ", "TINYINT", "UBIGINT", "UINTEGER", "UUID", "VARCHAR",
        ],
        Dialect::SqlServer => &[
            "bigint", "bit", "char(1)", "date", "datetime", "datetime2", "datetimeoffset", "decimal(18,2)", "float",
            "int", "money", "nchar(1)", "nvarchar(255)", "nvarchar(max)", "real", "smallint", "time", "tinyint",
            "uniqueidentifier", "varbinary(max)", "varchar(255)", "varchar(max)", "xml",
        ],
        Dialect::ClickHouse => &[
            "Bool", "Date", "Date32", "DateTime", "DateTime64(3)", "Decimal(18,2)", "Float32", "Float64", "Int8",
            "Int16", "Int32", "Int64", "String", "UInt8", "UInt16", "UInt32", "UInt64", "UUID",
            "LowCardinality(String)",
        ],
        Dialect::Cassandra => &[
            "ascii", "bigint", "blob", "boolean", "date", "decimal", "double", "float", "int", "smallint", "text",
            "time", "timestamp", "timeuuid", "tinyint", "uuid", "varint",
        ],
        Dialect::BigQuery => &[
            "BIGNUMERIC", "BOOL", "BYTES", "DATE", "DATETIME", "FLOAT64", "GEOGRAPHY", "INT64", "JSON", "NUMERIC",
            "STRING", "TIME", "TIMESTAMP",
        ],
        Dialect::Snowflake => &[
            "ARRAY", "BINARY", "BOOLEAN", "DATE", "FLOAT", "NUMBER", "NUMBER(38,0)", "OBJECT", "TIME", "TIMESTAMP_LTZ",
            "TIMESTAMP_NTZ", "TIMESTAMP_TZ", "VARCHAR", "VARIANT",
        ],
        Dialect::Oracle => &[
            "BLOB", "CHAR(1)", "CLOB", "DATE", "FLOAT", "INTEGER", "NUMBER", "NUMBER(10,2)", "NVARCHAR2(255)", "RAW(16)",
            "TIMESTAMP", "TIMESTAMP WITH TIME ZONE", "VARCHAR2(255)",
        ],
        Dialect::Redis | Dialect::Mongo => &[],
    }
}

/// The kinds of column a value menu knows what to offer for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeKind {
    Bool,
    Date,
    Time,
    /// A date with a time of day: `timestamp`, `datetime` and the like.
    DateTime,
    /// Characters: `text`, `varchar(255)`, `String` and the like.
    Text,
    /// Bytes: `bytea`, `blob`, `varbinary(16)` and the like.
    Binary,
}

/// Whether `data_type` holds bytes, on any engine.
pub fn is_binary(data_type: &str) -> bool {
    let ty = data_type.trim().to_ascii_lowercase();
    let base = ty.split(['(', ' ']).next().unwrap_or("");
    matches!(
        base,
        "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary" | "image" | "raw" | "bytes"
    ) || ty == "long raw"
        || ty.starts_with("binary varying")
}

/// What kind of column `data_type` makes, if it is one with menu choices.
/// ClickHouse's `Nullable(…)` and `LowCardinality(…)` wrappers are seen
/// through.
pub fn type_kind(d: Dialect, data_type: &str) -> Option<TypeKind> {
    let mut ty = data_type.trim().to_ascii_lowercase();
    for wrapper in ["nullable(", "lowcardinality("] {
        if let Some(inner) = ty.strip_prefix(wrapper).and_then(|t| t.strip_suffix(')')) {
            ty = inner.to_string();
        }
    }
    let base = ty.split(['(', ' ']).next().unwrap_or("");
    match base {
        "bool" | "boolean" => Some(TypeKind::Bool),
        "bit" if d == Dialect::SqlServer => Some(TypeKind::Bool),
        "tinyint" if ty == "tinyint(1)" => Some(TypeKind::Bool),
        "date" | "date32" => Some(TypeKind::Date),
        "time" | "timetz" => Some(TypeKind::Time),
        "datetime" | "datetime2" | "datetime64" | "datetimeoffset" | "smalldatetime" => Some(TypeKind::DateTime),
        _ if base.starts_with("timestamp") => Some(TypeKind::DateTime),
        "text" | "tinytext" | "mediumtext" | "longtext" | "varchar" | "char" | "character" | "nvarchar" | "nchar"
        | "varchar2" | "nvarchar2" | "bpchar" | "citext" | "string" | "fixedstring" | "clob" | "nclob" | "ascii"
        | "ntext" => Some(TypeKind::Text),
        _ if is_binary(&ty) => Some(TypeKind::Binary),
        _ => None,
    }
}

/// Defaults that suit a column of `data_type`: the time now for time types,
/// true and false for booleans, a fresh id for UUIDs, zero for numbers.
pub fn default_suggestions(d: Dialect, data_type: &str) -> Vec<&'static str> {
    match type_kind(d, data_type) {
        Some(TypeKind::DateTime) => {
            return match d {
                Dialect::Postgres | Dialect::DuckDb => vec!["now()", "CURRENT_TIMESTAMP"],
                Dialect::SqlServer => vec!["GETDATE()", "SYSDATETIME()"],
                Dialect::ClickHouse => vec!["now()"],
                Dialect::Oracle => vec!["SYSTIMESTAMP", "CURRENT_TIMESTAMP"],
                _ => vec!["CURRENT_TIMESTAMP"],
            };
        }
        Some(TypeKind::Date) => {
            return match d {
                Dialect::SqlServer => vec!["CAST(GETDATE() AS date)"],
                Dialect::ClickHouse => vec!["today()"],
                Dialect::Oracle => vec!["SYSDATE"],
                _ => vec!["CURRENT_DATE"],
            };
        }
        Some(TypeKind::Time) => {
            return match d {
                Dialect::SqlServer => vec!["CAST(GETDATE() AS time)"],
                _ => vec!["CURRENT_TIME"],
            };
        }
        Some(TypeKind::Bool) if d == Dialect::SqlServer => return vec!["1", "0"],
        Some(TypeKind::Bool) => return vec!["true", "false"],
        Some(TypeKind::Text | TypeKind::Binary) | None => {}
    }
    let ty = data_type.trim().to_ascii_lowercase();
    let base = ty.split(['(', ' ']).next().unwrap_or("");
    match base {
        "uuid" | "uniqueidentifier" => match d {
            Dialect::Postgres => vec!["gen_random_uuid()"],
            Dialect::DuckDb => vec!["uuid()"],
            Dialect::SqlServer => vec!["NEWID()"],
            Dialect::ClickHouse => vec!["generateUUIDv4()"],
            _ => vec![],
        },
        "json" | "jsonb" => vec!["'{}'", "'[]'"],
        "int" | "integer" | "int2" | "int4" | "int8" | "smallint" | "bigint" | "tinyint" | "mediumint" | "hugeint"
        | "ubigint" | "uinteger" | "numeric" | "decimal" | "number" | "real" | "float" | "float4" | "float8"
        | "double" | "int64" | "float32" | "float64" | "money" | "int16" | "int32" | "uint8" | "uint16"
        | "uint32" | "uint64" => vec!["0"],
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sql_engine_lists_types() {
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::DuckDb, Dialect::SqlServer] {
            assert!(column_types(d).len() > 5, "{d:?}");
        }
        assert!(column_types(Dialect::Redis).is_empty());
        assert!(column_types(Dialect::Postgres).contains(&"timestamptz"));
    }

    #[test]
    fn defaults_suit_the_type() {
        assert_eq!(default_suggestions(Dialect::Postgres, "timestamp"), ["now()", "CURRENT_TIMESTAMP"]);
        assert_eq!(default_suggestions(Dialect::Postgres, "timestamp without time zone"), ["now()", "CURRENT_TIMESTAMP"]);
        assert_eq!(default_suggestions(Dialect::Mysql, "DATETIME"), ["CURRENT_TIMESTAMP"]);
        assert_eq!(default_suggestions(Dialect::SqlServer, "datetime2"), ["GETDATE()", "SYSDATETIME()"]);
        assert_eq!(default_suggestions(Dialect::Postgres, "bool"), ["true", "false"]);
        assert_eq!(default_suggestions(Dialect::Mysql, "tinyint(1)"), ["true", "false"]);
        assert_eq!(default_suggestions(Dialect::Postgres, "uuid"), ["gen_random_uuid()"]);
        assert_eq!(default_suggestions(Dialect::Mysql, "decimal(10,2)"), ["0"]);
        assert_eq!(default_suggestions(Dialect::Postgres, "date"), ["CURRENT_DATE"]);
        assert!(default_suggestions(Dialect::Postgres, "varchar(255)").is_empty());
        assert_eq!(default_suggestions(Dialect::SqlServer, "bit"), ["1", "0"]);
    }

    #[test]
    fn kinds_of_column() {
        assert_eq!(type_kind(Dialect::Postgres, "timestamp with time zone"), Some(TypeKind::DateTime));
        assert_eq!(type_kind(Dialect::Postgres, "time without time zone"), Some(TypeKind::Time));
        assert_eq!(type_kind(Dialect::ClickHouse, "Nullable(DateTime64(3))"), Some(TypeKind::DateTime));
        assert_eq!(type_kind(Dialect::Mysql, "tinyint(1)"), Some(TypeKind::Bool));
        assert_eq!(type_kind(Dialect::Mysql, "tinyint(4)"), None);
        assert_eq!(type_kind(Dialect::SqlServer, "bit"), Some(TypeKind::Bool));
        assert_eq!(type_kind(Dialect::Postgres, "bit(8)"), None);
        assert_eq!(type_kind(Dialect::Sqlite, "DATE"), Some(TypeKind::Date));
        assert_eq!(type_kind(Dialect::Postgres, "text"), Some(TypeKind::Text));
        assert_eq!(type_kind(Dialect::Postgres, "character varying(40)"), Some(TypeKind::Text));
        assert_eq!(type_kind(Dialect::ClickHouse, "LowCardinality(String)"), Some(TypeKind::Text));
        assert_eq!(type_kind(Dialect::Postgres, "uuid"), None);
        for binary in ["bytea", "BLOB", "longblob", "varbinary(16)", "binary(16)", "image", "RAW(2000)", "BYTES"] {
            assert_eq!(type_kind(Dialect::Mysql, binary), Some(TypeKind::Binary), "{binary}");
        }
        assert_eq!(type_kind(Dialect::Oracle, "LONG RAW"), Some(TypeKind::Binary));
        assert!(!is_binary("bit(8)") && !is_binary("binarytext"));
    }
}
