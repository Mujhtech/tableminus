//! Names, literals, and MySQL types and defaults as PostgreSQL has them.

use std::collections::BTreeMap;

/// PostgreSQL cuts longer identifiers short, which can make two names one.
pub const MAX_NAME: usize = 63;

/// `name` as a PostgreSQL identifier.
pub fn quote_pg(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `name` as a MySQL identifier.
pub fn quote_my(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// `text` as a PostgreSQL string literal (standard strings: backslashes are
/// plain characters).
pub fn pg_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `schema.name`, quoted.
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_pg(schema), quote_pg(name))
}

/// `candidate` when it fits PostgreSQL's limit; else cut short with a hash
/// of `identity`, so different long names stay different.
pub fn bounded_name(candidate: &str, identity: &str) -> String {
    if candidate.len() <= MAX_NAME {
        return candidate.to_string();
    }
    let suffix = format!("_{:016x}", fnv64(identity));
    let mut end = MAX_NAME - suffix.len();
    while !candidate.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &candidate[..end])
}

/// FNV-1a: stable across runs and Rust versions, unlike the std hasher.
fn fnv64(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3))
}

/// The enum type made for a column.
pub fn enum_name(table: &str, column: &str) -> String {
    bounded_name(&format!("{table}_{column}_enum"), &format!("{table}\0{column}\0enum"))
}

/// A MySQL index's name in PostgreSQL, where index names are per schema,
/// not per table.
pub fn index_name(table: &str, index: &str) -> String {
    bounded_name(&format!("{table}_{index}"), &format!("{table}\0{index}"))
}

/// User overrides of the type mapping, one per line, as pgloader's CAST:
/// `table.column=TYPE` for one column (first), `mysqltype=TYPE` for every
/// column whose MySQL type starts so.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Casts {
    columns: BTreeMap<(String, String), String>,
    types: Vec<(String, String)>,
}

impl Casts {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut casts = Casts::default();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let Some((left, target)) = line.split_once('=') else {
                return Err(format!("“{line}”: write column=TYPE or mysqltype=TYPE"));
            };
            let (left, target) = (left.trim().to_lowercase(), target.trim().to_string());
            let allowed = |c: char| c.is_ascii_alphanumeric() || " _(),[]".contains(c);
            if target.is_empty() || !target.chars().all(allowed) {
                return Err(format!("“{line}”: “{target}” is not a type name"));
            }
            match left.split_once('.') {
                Some((table, column)) if !table.is_empty() && !column.is_empty() => {
                    casts.columns.insert((table.to_string(), column.to_string()), target);
                }
                Some(_) => return Err(format!("“{line}”: write table.column=TYPE")),
                None if left.is_empty() => return Err(format!("“{line}”: what to cast is missing")),
                None => casts.types.push((left, target)),
            }
        }
        Ok(casts)
    }

    /// The type a cast gives this column, if any.
    pub fn lookup(&self, table: &str, column: &str, mysql_type: &str) -> Option<&str> {
        if let Some(target) = self.columns.get(&(table.to_lowercase(), column.to_lowercase())) {
            return Some(target);
        }
        let mysql_type = mysql_type.to_lowercase();
        self.types.iter().find(|(prefix, _)| mysql_type.starts_with(prefix.as_str())).map(|(_, t)| t.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.types.is_empty()
    }
}

/// `char(36)`, `varchar(36)`, `binary(16)`, `varbinary(16)`: shapes that
/// usually hold UUIDs.
pub fn is_uuid_shape(mysql_type: &str) -> bool {
    ["char(36)", "varchar(36)", "binary(16)", "varbinary(16)"].iter().any(|p| mysql_type.starts_with(p))
}

pub fn is_binary_uuid_shape(mysql_type: &str) -> bool {
    mysql_type.starts_with("binary(16)") || mysql_type.starts_with("varbinary(16)")
}

pub fn is_unsigned_bigint(mysql_type: &str) -> bool {
    mysql_type.starts_with("bigint") && mysql_type.contains("unsigned")
}

/// MySQL integer types other than `bigint unsigned`, which land in
/// PostgreSQL's integer family.
pub fn is_integer_family(mysql_type: &str) -> bool {
    is_integer(mysql_type) && !is_unsigned_bigint(mysql_type) && !is_boolean(mysql_type)
}

fn is_integer(mysql_type: &str) -> bool {
    ["tinyint", "smallint", "mediumint", "int", "integer", "bigint"]
        .iter()
        .any(|p| mysql_type.starts_with(p) && !mysql_type[p.len()..].starts_with(|c: char| c.is_ascii_alphabetic()))
}

pub fn is_boolean(mysql_type: &str) -> bool {
    mysql_type.starts_with("tinyint(1)") || mysql_type == "bool" || mysql_type == "boolean" || mysql_type == "bit(1)"
}

pub fn is_temporal(mysql_type: &str) -> bool {
    ["date", "datetime", "timestamp"].iter().any(|p| mysql_type.starts_with(p))
}

/// A MySQL date or timestamp, as text, with a zero year, month or day:
/// the zero date `0000-00-00`, and others MySQL takes without
/// `NO_ZERO_IN_DATE` (MariaDB's default), as `2024-03-00`. PostgreSQL has
/// none of them.
pub fn zero_in_date(text: &str) -> bool {
    text.get(..4) == Some("0000") || text.get(5..7) == Some("00") || text.get(8..10) == Some("00")
}

/// The MySQL condition true of the column `quoted` where [`zero_in_date`]
/// is.
pub fn zero_in_date_sql(quoted: &str) -> String {
    format!("YEAR({quoted}) = 0 OR MONTH({quoted}) = 0 OR DAYOFMONTH({quoted}) = 0")
}

/// MySQL `TIME`: a duration, wider than PostgreSQL's time of day.
pub fn is_time(mysql_type: &str) -> bool {
    mysql_type.starts_with("time") && !mysql_type.starts_with("timestamp")
}

/// Text PostgreSQL stores as text, where NUL bytes can't go.
pub fn is_textual(mysql_type: &str) -> bool {
    !mysql_type.contains("binary")
        && !mysql_type.contains("blob")
        && (mysql_type.contains("char") || mysql_type.contains("text") || mysql_type.starts_with("enum") || mysql_type.starts_with("set"))
}

pub fn is_numeric_type(mysql_type: &str) -> bool {
    is_integer(mysql_type)
        || ["decimal", "numeric", "float", "double", "real", "year"].iter().any(|p| mysql_type.starts_with(p))
}

/// The PostgreSQL type for a MySQL column type (`COLUMN_TYPE`, lower
/// case). `enum_type` names the enum type made for an enum column;
/// `unsigned_fits` says a `bigint unsigned` column's data fits `BIGINT`.
pub fn pg_type(mysql_type: &str, enum_type: &str, uuid: bool, unsigned_fits: bool) -> Result<String, String> {
    let t = mysql_type.trim();
    let size = |prefix: &str| t.strip_prefix(prefix).and_then(|rest| rest.split(')').next()).map(str::to_string);
    Ok(match t {
        _ if uuid => "UUID".into(),
        _ if t.starts_with("enum(") => enum_type.to_string(),
        _ if is_boolean(t) => "BOOLEAN".into(),
        _ if t.starts_with("bit(") => "BYTEA".into(),
        _ if t.starts_with("year") => "SMALLINT".into(),
        _ if ["geometry", "point", "linestring", "polygon", "multipoint", "multilinestring", "multipolygon", "geomcollection", "geometrycollection"]
            .iter()
            .any(|g| t.starts_with(g)) =>
        {
            "BYTEA".into()
        }
        _ if is_integer(t) => {
            let unsigned = t.contains("unsigned");
            match () {
                _ if t.starts_with("bigint") && unsigned => if unsigned_fits { "BIGINT" } else { "NUMERIC(20)" }.into(),
                _ if t.starts_with("bigint") => "BIGINT".into(),
                _ if t.starts_with("int") && unsigned => "BIGINT".into(),
                _ if t.starts_with("int") || t.starts_with("mediumint") => "INTEGER".into(),
                _ if t.starts_with("smallint") && unsigned => "INTEGER".into(),
                _ => "SMALLINT".into(),
            }
        }
        _ if t.starts_with("varchar(") => format!("VARCHAR({})", size("varchar(").unwrap_or_default()),
        _ if t.starts_with("char(") => format!("CHAR({})", size("char(").unwrap_or_default()),
        _ if t.ends_with("text") => "TEXT".into(),
        _ if t.starts_with("set(") => "TEXT".into(),
        _ if t.starts_with("datetime") || t.starts_with("timestamp") => match size("datetime(").or_else(|| size("timestamp(")) {
            Some(p) => format!("TIMESTAMP({p})"),
            None => "TIMESTAMP".into(),
        },
        _ if t.starts_with("date") => "DATE".into(),
        _ if t.starts_with("time") => match size("time(") {
            Some(p) => format!("TIME({p})"),
            None => "TIME".into(),
        },
        _ if t.starts_with("decimal") || t.starts_with("numeric") => {
            match size("decimal(").or_else(|| size("numeric(")) {
                Some(ps) => format!("NUMERIC({ps})"),
                None => "NUMERIC".into(),
            }
        }
        // FLOAT(p) above 24 bits of precision is a double.
        _ if t.starts_with("float") => match size("float(").and_then(|p| p.split(',').next()?.trim().parse::<u32>().ok()) {
            Some(p) if p > 24 && !t.contains(',') => "DOUBLE PRECISION".into(),
            _ => "REAL".into(),
        },
        _ if t.starts_with("double") || t.starts_with("real") => "DOUBLE PRECISION".into(),
        _ if t.ends_with("blob") || t.starts_with("binary") || t.starts_with("varbinary") => "BYTEA".into(),
        _ if t == "json" => "JSONB".into(),
        _ => return Err(format!("MySQL type {t} has no mapping; add a cast for it")),
    })
}

/// The values of `enum('a','b')` (or `set(…)`), unescaped.
pub fn enum_values(mysql_type: &str) -> Vec<String> {
    let Some(start) = mysql_type.find('(') else {
        return vec![];
    };
    let mut values = Vec::new();
    let mut chars = mysql_type[start + 1..].chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut value = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                '\'' => break,
                '\\' => {
                    if let Some(next) = chars.next() {
                        value.push(next);
                    }
                }
                c => value.push(c),
            }
        }
        values.push(value);
    }
    values
}

/// A column default (`COLUMN_DEFAULT`, with `EXTRA`) as PostgreSQL SQL.
/// MariaDB writes defaults as SQL (`'text'`, `NULL`, `current_timestamp()`);
/// MySQL writes literals bare and marks expressions `DEFAULT_GENERATED`.
/// `Ok(None)`: no default. `Err`: one that can't be carried over.
pub fn pg_default(raw: &str, extra: &str, pg_type: &str, mariadb: bool) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    let upper = trimmed.to_uppercase();
    let temporal = pg_type.starts_with("TIMESTAMP") || pg_type.starts_with("DATE") || pg_type.starts_with("TIME");
    if temporal && (upper.starts_with("CURRENT_TIMESTAMP") || upper.starts_with("NOW(") || upper.starts_with("LOCALTIMESTAMP")) {
        return Ok(Some("CURRENT_TIMESTAMP".into()));
    }
    if temporal && (upper == "CURRENT_DATE" || upper == "CURDATE()" || upper == "CURRENT_DATE()") {
        return Ok(Some("CURRENT_DATE".into()));
    }
    // The literal itself, or an expression.
    let literal = if mariadb {
        if upper == "NULL" {
            return Ok(None);
        }
        match trimmed.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
            Some(text) => text.replace("''", "'").replace("\\\\", "\\"),
            None if is_number(trimmed) => trimmed.to_string(),
            None => return Err(format!("the expression default {trimmed} needs translating")),
        }
    } else {
        if extra.contains("default_generated") {
            return Err(format!("the expression default {trimmed} needs translating"));
        }
        raw.to_string()
    };
    if temporal && zero_in_date(&literal) {
        return Err(format!("the zero date default {literal} has no PostgreSQL equal"));
    }
    Ok(Some(match pg_type {
        "BOOLEAN" => match literal.trim().to_lowercase().as_str() {
            "1" | "true" | "b'1'" => "TRUE".into(),
            "0" | "false" | "b'0'" => "FALSE".into(),
            other => return Err(format!("the default {other} is not a boolean")),
        },
        "SMALLINT" | "INTEGER" | "BIGINT" | "REAL" | "DOUBLE PRECISION" => {
            if !is_number(literal.trim()) {
                return Err(format!("the default {literal} is not a number"));
            }
            literal.trim().to_string()
        }
        t if t.starts_with("NUMERIC") => {
            if !is_number(literal.trim()) {
                return Err(format!("the default {literal} is not a number"));
            }
            literal.trim().to_string()
        }
        "UUID" => format!("{}::uuid", pg_literal(&literal)),
        "JSONB" => format!("{}::jsonb", pg_literal(&literal)),
        "BYTEA" => return Err("binary defaults need converting by hand".into()),
        _ => pg_literal(&literal),
    }))
}

/// The expression a default computes (`DEFAULT (uuid())`), when it is one
/// rather than a literal: MySQL marks it `DEFAULT_GENERATED`; MariaDB's
/// defaults are SQL, and a literal is a string, a number or NULL.
pub fn default_expression<'a>(raw: &'a str, extra: &str, mariadb: bool) -> Option<&'a str> {
    let trimmed = raw.trim();
    let expression = if mariadb {
        !trimmed.eq_ignore_ascii_case("NULL")
            && trimmed.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')).is_none()
            && !is_number(trimmed)
    } else {
        extra.contains("default_generated")
    };
    (expression && !trimmed.is_empty()).then_some(trimmed)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_types() {
        let map = |t: &str| pg_type(t, "\"s\".\"e\"", false, false).unwrap();
        assert_eq!(map("tinyint(1)"), "BOOLEAN");
        assert_eq!(map("tinyint(4)"), "SMALLINT");
        assert_eq!(map("tinyint unsigned"), "SMALLINT");
        assert_eq!(map("smallint unsigned"), "INTEGER");
        assert_eq!(map("mediumint(9)"), "INTEGER");
        assert_eq!(map("int(11)"), "INTEGER");
        assert_eq!(map("int unsigned"), "BIGINT");
        assert_eq!(map("bigint(20)"), "BIGINT");
        assert_eq!(map("bigint(20) unsigned"), "NUMERIC(20)");
        assert_eq!(pg_type("bigint unsigned", "", false, true).unwrap(), "BIGINT");
        assert_eq!(map("decimal(10,2) unsigned"), "NUMERIC(10,2)");
        assert_eq!(map("float"), "REAL");
        assert_eq!(map("float(53)"), "DOUBLE PRECISION");
        assert_eq!(map("double"), "DOUBLE PRECISION");
        assert_eq!(map("varchar(255)"), "VARCHAR(255)");
        assert_eq!(map("char(2)"), "CHAR(2)");
        assert_eq!(map("longtext"), "TEXT");
        assert_eq!(map("set('a','b')"), "TEXT");
        assert_eq!(map("enum('a','b')"), "\"s\".\"e\"");
        assert_eq!(map("datetime(3)"), "TIMESTAMP(3)");
        assert_eq!(map("timestamp"), "TIMESTAMP");
        assert_eq!(map("date"), "DATE");
        assert_eq!(map("time"), "TIME");
        assert_eq!(map("year(4)"), "SMALLINT");
        assert_eq!(map("bit(8)"), "BYTEA");
        assert_eq!(map("bit(1)"), "BOOLEAN");
        assert_eq!(map("point"), "BYTEA", "not an int");
        assert_eq!(map("longblob"), "BYTEA");
        assert_eq!(map("varbinary(16)"), "BYTEA");
        assert_eq!(map("json"), "JSONB");
        assert_eq!(pg_type("char(36)", "", true, false).unwrap(), "UUID");
        assert!(pg_type("vector(3)", "", false, false).is_err());
    }

    #[test]
    fn defaults_follow_the_server() {
        let mysql = |raw: &str, extra: &str, t: &str| pg_default(raw, extra, t, false);
        assert_eq!(mysql("CURRENT_TIMESTAMP", "default_generated", "TIMESTAMP"), Ok(Some("CURRENT_TIMESTAMP".into())));
        assert_eq!(mysql("1", "", "BOOLEAN"), Ok(Some("TRUE".into())));
        assert_eq!(mysql("it's", "", "VARCHAR(10)"), Ok(Some("'it''s'".into())));
        assert_eq!(mysql("2.50", "", "NUMERIC(5,2)"), Ok(Some("2.50".into())));
        assert!(mysql("(uuid())", "default_generated", "CHAR(36)").is_err());
        assert!(mysql("0000-00-00 00:00:00", "", "TIMESTAMP").is_err());
        assert!(mysql("2024-03-00", "", "DATE").is_err());
        let maria = |raw: &str, t: &str| pg_default(raw, "", t, true);
        assert_eq!(maria("NULL", "TEXT"), Ok(None));
        assert_eq!(maria("'it''s'", "TEXT"), Ok(Some("'it''s'".into())));
        assert_eq!(maria("current_timestamp()", "TIMESTAMP"), Ok(Some("CURRENT_TIMESTAMP".into())));
        assert_eq!(maria("-1.5e3", "DOUBLE PRECISION"), Ok(Some("-1.5e3".into())));
        assert!(maria("uuid()", "TEXT").is_err());
        // Which of those are expressions to translate.
        assert_eq!(default_expression("uuid()", "default_generated", false), Some("uuid()"));
        assert_eq!(default_expression("0000-00-00", "", false), None, "a literal");
        assert_eq!(default_expression(" uuid() ", "", true), Some("uuid()"));
        assert_eq!(default_expression("'2024-03-00'", "", true), None);
        assert_eq!(default_expression("-1.5e3", "", true), None);
        assert_eq!(default_expression("NULL", "", true), None);
    }

    #[test]
    fn enums_casts_and_names() {
        assert_eq!(enum_values("enum('a','it''s','b\\\\c','')"), ["a", "it's", "b\\c", ""]);
        let casts = Casts::parse("tinyint(1)=smallint\n# note\nJobs.Id = text\ndatetime=timestamptz").unwrap();
        assert_eq!(casts.lookup("jobs", "id", "char(36)"), Some("text"));
        assert_eq!(casts.lookup("t", "flag", "tinyint(1) unsigned"), Some("smallint"));
        assert_eq!(casts.lookup("t", "at", "datetime(6)"), Some("timestamptz"));
        assert_eq!(casts.lookup("t", "n", "int"), None);
        assert!(Casts::parse("a.b=int; DROP TABLE x").is_err());
        assert!(Casts::parse("nothing").is_err());
        let long = "x".repeat(80);
        let name = bounded_name(&long, "a");
        assert_eq!(name.len(), MAX_NAME);
        assert_ne!(name, bounded_name(&long, "b"));
        assert_eq!(index_name("users", "email"), "users_email");
        assert!(is_integer_family("int(11) unsigned") && !is_integer_family("bigint unsigned") && !is_integer_family("tinyint(1)"));
        assert!(is_textual("enum('a')") && !is_textual("varbinary(3)") && !is_textual("int"));
        assert!(is_time("time(3)") && !is_time("timestamp"));
    }
}
