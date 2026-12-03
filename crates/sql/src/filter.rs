//! The table filter bar: rows of `column operator value`, turned into a
//! `WHERE` clause.

use tm_core::Dialect;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operator {
    Eq,
    NotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
    Like,
    In,
    NotIn,
    Between,
    IsNull,
    IsNotNull,
    IsEmpty,
    IsNotEmpty,
}

impl Operator {
    pub const ALL: [Operator; 18] = [
        Operator::Eq,
        Operator::NotEq,
        Operator::Lt,
        Operator::Gt,
        Operator::LtEq,
        Operator::GtEq,
        Operator::Contains,
        Operator::NotContains,
        Operator::StartsWith,
        Operator::EndsWith,
        Operator::Like,
        Operator::In,
        Operator::NotIn,
        Operator::Between,
        Operator::IsNull,
        Operator::IsNotNull,
        Operator::IsEmpty,
        Operator::IsNotEmpty,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Operator::Eq => "=",
            Operator::NotEq => "≠",
            Operator::Lt => "<",
            Operator::Gt => ">",
            Operator::LtEq => "≤",
            Operator::GtEq => "≥",
            Operator::Contains => "contains",
            Operator::NotContains => "does not contain",
            Operator::StartsWith => "starts with",
            Operator::EndsWith => "ends with",
            Operator::Like => "LIKE",
            Operator::In => "IN",
            Operator::NotIn => "NOT IN",
            Operator::Between => "BETWEEN",
            Operator::IsNull => "IS NULL",
            Operator::IsNotNull => "IS NOT NULL",
            Operator::IsEmpty => "is empty",
            Operator::IsNotEmpty => "is not empty",
        }
    }

    /// Whether the operator takes a value from the user.
    pub fn takes_value(self) -> bool {
        !matches!(
            self,
            Operator::IsNull | Operator::IsNotNull | Operator::IsEmpty | Operator::IsNotEmpty
        )
    }

    /// A hint for the value box.
    pub fn placeholder(self) -> &'static str {
        match self {
            Operator::In | Operator::NotIn => "a, b, c",
            Operator::Between => "low, high",
            Operator::Like => "pattern with % and _",
            _ => "value",
        }
    }
}

/// One row of the filter bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    /// `None` searches every column.
    pub column: Option<String>,
    pub op: Operator,
    pub value: String,
}

/// The `WHERE` condition for `filters` (joined with AND), or `None` when no
/// filter applies. A filter that needs a value but has none is skipped.
/// `columns` are the table's columns, used by "any column" filters.
pub fn where_clause(filters: &[Filter], columns: &[String], dialect: Dialect) -> Option<String> {
    let parts: Vec<String> = filters
        .iter()
        .filter_map(|filter| condition(filter, columns, dialect))
        .collect();
    match parts.len() {
        0 => None,
        1 => parts.into_iter().next(),
        _ => Some(parts.iter().map(|p| format!("({p})")).collect::<Vec<_>>().join(" AND ")),
    }
}

fn condition(filter: &Filter, columns: &[String], dialect: Dialect) -> Option<String> {
    if filter.op.takes_value() && filter.value.trim().is_empty() {
        return None;
    }
    match &filter.column {
        Some(column) => Some(column_condition(&dialect.quote_ident(column), filter, dialect)),
        None => {
            // Any column: true when one of them matches.
            let parts: Vec<String> = columns
                .iter()
                .map(|c| column_condition(&dialect.quote_ident(c), filter, dialect))
                .collect();
            let joiner = if negative(filter.op) { " AND " } else { " OR " };
            (!parts.is_empty()).then(|| parts.join(joiner))
        }
    }
}

/// Operators whose "any column" form needs every column to agree.
fn negative(op: Operator) -> bool {
    matches!(op, Operator::NotEq | Operator::NotContains | Operator::NotIn | Operator::IsNotNull | Operator::IsNotEmpty)
}

fn column_condition(column: &str, filter: &Filter, dialect: Dialect) -> String {
    let value = filter.value.trim();
    let lit = |v: &str| dialect.quote_str(v);
    // Text comparisons work on any column type.
    let text = match dialect {
        Dialect::Postgres => format!("CAST({column} AS TEXT)"),
        Dialect::DuckDb | Dialect::Snowflake => format!("CAST({column} AS VARCHAR)"),
        Dialect::BigQuery => format!("CAST({column} AS STRING)"),
        Dialect::ClickHouse => format!("toString({column})"),
        _ => column.to_string(),
    };
    let escape = format!(" ESCAPE {}", lit("\\"));
    let like = |pattern: String, negate: bool| {
        let not = if negate { "NOT " } else { "" };
        let pattern = lit(&pattern);
        match dialect {
            // Case-insensitive everywhere, as LIKE already is in MySQL and SQLite.
            Dialect::Postgres | Dialect::DuckDb | Dialect::Snowflake => {
                format!("{text} {not}ILIKE {pattern}{escape}")
            }
            Dialect::ClickHouse => format!("{text} {not}ILIKE {pattern}"),
            Dialect::BigQuery => format!("LOWER({text}) {not}LIKE LOWER({pattern})"),
            Dialect::Sqlite => format!("{text} {not}LIKE {pattern}{escape}"),
            _ => format!("{text} {not}LIKE {pattern}"),
        }
    };
    let list = |v: &str| {
        v.split(',')
            .map(|item| lit(item.trim()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match filter.op {
        Operator::Eq => format!("{column} = {}", lit(value)),
        Operator::NotEq => format!("{column} <> {}", lit(value)),
        Operator::Lt => format!("{column} < {}", lit(value)),
        Operator::Gt => format!("{column} > {}", lit(value)),
        Operator::LtEq => format!("{column} <= {}", lit(value)),
        Operator::GtEq => format!("{column} >= {}", lit(value)),
        Operator::Contains => like(format!("%{}%", escape_like(value)), false),
        Operator::NotContains => like(format!("%{}%", escape_like(value)), true),
        Operator::StartsWith => like(format!("{}%", escape_like(value)), false),
        Operator::EndsWith => like(format!("%{}", escape_like(value)), false),
        Operator::Like => format!("{text} LIKE {}", lit(value)),
        Operator::In => format!("{column} IN ({})", list(value)),
        Operator::NotIn => format!("{column} NOT IN ({})", list(value)),
        Operator::Between => {
            let (low, high) = value
                .split_once(',')
                .or_else(|| split_and(value))
                .unwrap_or((value, value));
            format!("{column} BETWEEN {} AND {}", lit(low.trim()), lit(high.trim()))
        }
        Operator::IsNull => format!("{column} IS NULL"),
        Operator::IsNotNull => format!("{column} IS NOT NULL"),
        Operator::IsEmpty => format!("{text} = ''"),
        Operator::IsNotEmpty => format!("{text} <> ''"),
    }
}

/// `low AND high`, any case.
fn split_and(value: &str) -> Option<(&str, &str)> {
    let at = value.to_ascii_lowercase().find(" and ")?;
    Some((&value[..at], &value[at + 5..]))
}

/// Make `%`, `_` and `\` match themselves inside a LIKE pattern.
fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(column: &str, op: Operator, value: &str) -> Filter {
        Filter {
            column: Some(column.into()),
            op,
            value: value.into(),
        }
    }

    #[test]
    fn single_conditions() {
        let pg = |f: Filter| where_clause(&[f], &[], Dialect::Postgres).unwrap();
        assert_eq!(pg(filter("id", Operator::Eq, "42")), "\"id\" = '42'");
        assert_eq!(pg(filter("id", Operator::GtEq, " 7 ")), "\"id\" >= '7'");
        assert_eq!(
            pg(filter("name", Operator::Contains, "50%_off")),
            "CAST(\"name\" AS TEXT) ILIKE '%50\\%\\_off%' ESCAPE '\\'"
        );
        assert_eq!(pg(filter("id", Operator::In, "1, 2,3")), "\"id\" IN ('1', '2', '3')");
        assert_eq!(pg(filter("n", Operator::Between, "1 and 5")), "\"n\" BETWEEN '1' AND '5'");
        assert_eq!(pg(filter("n", Operator::Between, "1,5")), "\"n\" BETWEEN '1' AND '5'");
        assert_eq!(pg(filter("n", Operator::IsNull, "")), "\"n\" IS NULL");
        assert_eq!(pg(filter("s", Operator::Eq, "it's")), "\"s\" = 'it''s'");
    }

    #[test]
    fn dialects_quote_and_match_differently() {
        let f = filter("name", Operator::StartsWith, "a");
        assert_eq!(
            where_clause(&[f.clone()], &[], Dialect::Mysql).unwrap(),
            "`name` LIKE 'a%'"
        );
        assert_eq!(
            where_clause(&[f], &[], Dialect::Sqlite).unwrap(),
            "\"name\" LIKE 'a%' ESCAPE '\\'"
        );
    }

    #[test]
    fn several_filters_and_empty_values() {
        let filters = [
            filter("a", Operator::Eq, "1"),
            filter("b", Operator::Eq, "  "),
            filter("c", Operator::IsNotNull, ""),
        ];
        assert_eq!(
            where_clause(&filters, &[], Dialect::Sqlite).unwrap(),
            "(\"a\" = '1') AND (\"c\" IS NOT NULL)"
        );
        assert_eq!(where_clause(&filters[1..2], &[], Dialect::Sqlite), None);
    }

    #[test]
    fn any_column() {
        let columns = ["a".to_string(), "b".to_string()];
        let any = |op| Filter {
            column: None,
            op,
            value: "x".into(),
        };
        assert_eq!(
            where_clause(&[any(Operator::Eq)], &columns, Dialect::Mysql).unwrap(),
            "`a` = 'x' OR `b` = 'x'"
        );
        assert_eq!(
            where_clause(&[any(Operator::NotEq)], &columns, Dialect::Mysql).unwrap(),
            "`a` <> 'x' AND `b` <> 'x'"
        );
    }
}
