use std::fmt::Write as _;

use crate::{TableInfo, Value};

/// How an engine spells identifiers and literals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dialect {
    Sqlite,
    Postgres,
    Mysql,
    DuckDb,
    ClickHouse,
    /// CQL.
    Cassandra,
    /// GoogleSQL.
    BigQuery,
    Snowflake,
    /// Redis commands, not SQL.
    Redis,
    /// MongoDB shell calls (`db.users.find({…})`), not SQL.
    Mongo,
    /// T-SQL.
    SqlServer,
    Oracle,
}

impl Dialect {
    /// Whether the editor holds SQL (or CQL) rather than commands.
    pub fn is_sql(self) -> bool {
        !matches!(self, Dialect::Redis | Dialect::Mongo)
    }

    /// Quote an identifier so any name (spaces, keywords, quotes) is safe.
    pub fn quote_ident(self, ident: &str) -> String {
        match self {
            Dialect::Mysql => format!("`{}`", ident.replace('`', "``")),
            // Backslash escapes inside backticks.
            Dialect::ClickHouse | Dialect::BigQuery => {
                format!("`{}`", ident.replace('\\', "\\\\").replace('`', "\\`"))
            }
            Dialect::Redis | Dialect::Mongo => ident.to_string(),
            Dialect::SqlServer => format!("[{}]", ident.replace(']', "]]")),
            _ => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }

    /// Fully qualified, quoted name of a table.
    pub fn qualified(self, table: &TableInfo) -> String {
        match &table.schema {
            Some(schema) => format!(
                "{}.{}",
                self.quote_ident(schema),
                self.quote_ident(&table.name)
            ),
            None => self.quote_ident(&table.name),
        }
    }

    /// A string literal, escaped for this engine.
    pub fn quote_str(self, text: &str) -> String {
        match self {
            // Backslash escapes; BigQuery has no doubled-quote form.
            Dialect::BigQuery => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
            Dialect::Mysql | Dialect::ClickHouse | Dialect::Snowflake => {
                format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
            }
            _ => format!("'{}'", text.replace('\'', "''")),
        }
    }

    /// A value written as an SQL literal.
    pub fn literal(self, value: &Value) -> String {
        match value {
            Value::Null => "NULL".into(),
            Value::Bool(v) => match self {
                Dialect::Sqlite | Dialect::SqlServer | Dialect::Oracle => if *v { "1" } else { "0" }.into(),
                Dialect::Cassandra | Dialect::Mongo | Dialect::Redis => if *v { "true" } else { "false" }.into(),
                _ => if *v { "TRUE" } else { "FALSE" }.into(),
            },
            Value::Int(v) => v.to_string(),
            Value::Float(v) if v.is_finite() => {
                let text = v.to_string();
                // Keep it a float literal so `1.0` doesn't become an integer.
                if text.contains(['.', 'e', 'E']) {
                    text
                } else {
                    format!("{text}.0")
                }
            }
            Value::Float(v) => self.quote_str(&v.to_string()),
            Value::Text(v) if self == Dialect::Mongo && is_shell_value(v) => v.clone(),
            Value::Text(v) if matches!(self, Dialect::Mongo | Dialect::Redis) => json_string(v),
            // N'…' keeps non-Latin text intact in NVARCHAR columns.
            Value::Text(v) if self == Dialect::SqlServer => format!("N{}", self.quote_str(v)),
            Value::Text(v) => self.quote_str(v),
            Value::Blob(bytes) => {
                let mut hex = String::with_capacity(bytes.len() * 2);
                for byte in bytes {
                    write!(hex, "{byte:02X}").unwrap();
                }
                match self {
                    Dialect::Mongo => format!("BinData(0, \"{}\")", base64(bytes)),
                    Dialect::Postgres => format!("'\\x{hex}'::bytea"),
                    Dialect::DuckDb => format!("from_hex('{hex}')"),
                    Dialect::ClickHouse => format!("unhex('{hex}')"),
                    Dialect::Cassandra => format!("0x{hex}"),
                    Dialect::BigQuery => format!("FROM_HEX('{hex}')"),
                    Dialect::Snowflake => format!("TO_BINARY('{hex}', 'HEX')"),
                    Dialect::SqlServer => format!("0x{hex}"),
                    Dialect::Oracle => format!("HEXTORAW('{hex}')"),
                    _ => format!("X'{hex}'"),
                }
            }
        }
    }

    /// The statement that shows how `statement` would run, when the engine
    /// has one.
    pub fn explain(self, statement: &str) -> Option<String> {
        let statement = statement.trim().trim_end_matches(';');
        match self {
            Dialect::Sqlite => Some(format!("EXPLAIN QUERY PLAN {statement}")),
            Dialect::Postgres
            | Dialect::Mysql
            | Dialect::DuckDb
            | Dialect::ClickHouse
            | Dialect::Snowflake => Some(format!("EXPLAIN {statement}")),
            // These need more than a prefix; their drivers override
            // `Database::explain`.
            Dialect::Cassandra
            | Dialect::BigQuery
            | Dialect::Redis
            | Dialect::Mongo
            | Dialect::SqlServer
            | Dialect::Oracle => None,
        }
    }

    /// `SELECT *` for one page of a table.
    pub fn select_page(
        self,
        table: &TableInfo,
        filter: Option<&str>,
        order_by: Option<(&str, bool)>,
        limit: usize,
        offset: usize,
    ) -> String {
        let mut sql = format!("SELECT * FROM {}", self.qualified(table));
        if let Some(filter) = filter.map(str::trim).filter(|f| !f.is_empty()) {
            write!(sql, " WHERE {filter}").unwrap();
        }
        if let Some((column, ascending)) = order_by {
            write!(
                sql,
                " ORDER BY {} {}",
                self.quote_ident(column),
                if ascending { "ASC" } else { "DESC" }
            )
            .unwrap();
        }
        match self {
            // CQL has no OFFSET; the driver skips rows itself.
            Dialect::Cassandra => write!(sql, " LIMIT {}", limit + offset).unwrap(),
            // OFFSET … FETCH; T-SQL wants an ORDER BY before it.
            Dialect::SqlServer | Dialect::Oracle => {
                if order_by.is_none() && self == Dialect::SqlServer {
                    sql.push_str(" ORDER BY (SELECT NULL)");
                }
                write!(sql, " OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY").unwrap()
            }
            _ => write!(sql, " LIMIT {limit} OFFSET {offset}").unwrap(),
        }
        if self == Dialect::Cassandra && filter.is_some_and(|f| !f.trim().is_empty()) {
            sql.push_str(" ALLOW FILTERING");
        }
        sql
    }
}

/// Text the Mongo grid shows for values that aren't plain strings: nested
/// documents and arrays as JSON, and shell helpers such as
/// `ObjectId("…")` and `ISODate("…")`. Written back as they are.
fn is_shell_value(text: &str) -> bool {
    let text = text.trim();
    let wrapped = |open, close| text.starts_with(open) && text.ends_with(close);
    if wrapped('{', '}') || wrapped('[', ']') {
        return true;
    }
    const HELPERS: [&str; 6] = ["ObjectId(", "ISODate(", "NumberLong(", "NumberInt(", "NumberDecimal(", "Timestamp("];
    HELPERS.iter().any(|h| text.starts_with(h)) && text.ends_with(')')
}

/// A double-quoted string with JSON escapes (also what Redis commands take).
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_identifiers_per_engine() {
        assert_eq!(Dialect::Postgres.quote_ident("my \"t\""), "\"my \"\"t\"\"\"");
        assert_eq!(Dialect::Mysql.quote_ident("a`b"), "`a``b`");
        assert_eq!(Dialect::BigQuery.quote_ident("a`b"), "`a\\`b`");
        assert_eq!(Dialect::ClickHouse.quote_ident("x"), "`x`");
        assert_eq!(Dialect::Snowflake.quote_ident("Mixed"), "\"Mixed\"");
        let table = TableInfo {
            schema: Some("sales".into()),
            ..TableInfo::new("orders")
        };
        assert_eq!(Dialect::Postgres.qualified(&table), "\"sales\".\"orders\"");
    }

    #[test]
    fn writes_literals() {
        assert_eq!(Dialect::Postgres.literal(&Value::from("it's")), "'it''s'");
        assert_eq!(Dialect::Mysql.literal(&Value::from("a\\b")), "'a\\\\b'");
        assert_eq!(Dialect::Sqlite.literal(&Value::Bool(true)), "1");
        assert_eq!(Dialect::BigQuery.literal(&Value::from("it's \\")), "'it\\'s \\\\'");
        assert_eq!(Dialect::Snowflake.literal(&Value::from("it's \\")), "'it''s \\\\'");
        assert_eq!(Dialect::DuckDb.literal(&Value::from("a\\b")), "'a\\b'");
        assert_eq!(Dialect::Cassandra.literal(&Value::Blob(vec![1, 255])), "0x01FF");
        assert_eq!(Dialect::Postgres.literal(&Value::Bool(false)), "FALSE");
        assert_eq!(Dialect::Sqlite.literal(&Value::Float(2.0)), "2.0");
        assert_eq!(Dialect::Sqlite.literal(&Value::Null), "NULL");
        assert_eq!(Dialect::Sqlite.literal(&Value::Blob(vec![0xde, 0xad])), "X'DEAD'");
        assert_eq!(
            Dialect::Postgres.literal(&Value::Blob(vec![0xbe, 0xef])),
            "'\\xBEEF'::bytea"
        );
    }

    #[test]
    fn writes_document_and_command_literals() {
        assert_eq!(Dialect::Mongo.literal(&Value::from("say \"hi\"\n")), "\"say \\\"hi\\\"\\n\"");
        assert_eq!(Dialect::Mongo.literal(&Value::from("ObjectId(\"64a\")")), "ObjectId(\"64a\")");
        assert_eq!(Dialect::Mongo.literal(&Value::from("{\"a\": 1}")), "{\"a\": 1}");
        assert_eq!(Dialect::Mongo.literal(&Value::Bool(true)), "true");
        assert_eq!(Dialect::Mongo.literal(&Value::Blob(b"hello".to_vec())), "BinData(0, \"aGVsbG8=\")");
        assert_eq!(Dialect::Redis.literal(&Value::from("a b")), "\"a b\"");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
    }

    #[test]
    fn explains_per_engine() {
        assert_eq!(Dialect::Sqlite.explain("SELECT 1;").unwrap(), "EXPLAIN QUERY PLAN SELECT 1");
        assert_eq!(Dialect::Postgres.explain(" SELECT 1 ").unwrap(), "EXPLAIN SELECT 1");
        assert!(Dialect::Cassandra.explain("SELECT 1").is_none());
    }

    #[test]
    fn builds_page_queries() {
        let sql = Dialect::Mysql.select_page(
            &TableInfo::new("users"),
            Some(" id > 3 "),
            Some(("name", false)),
            50,
            100,
        );
        assert_eq!(
            sql,
            "SELECT * FROM `users` WHERE id > 3 ORDER BY `name` DESC LIMIT 50 OFFSET 100"
        );
        let sql = Dialect::SqlServer.select_page(&TableInfo::new("t"), None, None, 10, 20);
        assert_eq!(sql, "SELECT * FROM [t] ORDER BY (SELECT NULL) OFFSET 20 ROWS FETCH NEXT 10 ROWS ONLY");
        let sql = Dialect::Oracle.select_page(&TableInfo::new("t"), None, Some(("a", true)), 5, 0);
        assert_eq!(sql, "SELECT * FROM \"t\" ORDER BY \"a\" ASC OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY");
        let sql = Dialect::Sqlite.select_page(&TableInfo::new("t"), Some("  "), None, 10, 0);
        assert_eq!(sql, "SELECT * FROM \"t\" LIMIT 10 OFFSET 0");
        let sql = Dialect::Cassandra.select_page(&TableInfo::new("t"), Some("a = 1"), None, 10, 20);
        assert_eq!(sql, "SELECT * FROM \"t\" WHERE a = 1 LIMIT 30 ALLOW FILTERING");
    }
}
