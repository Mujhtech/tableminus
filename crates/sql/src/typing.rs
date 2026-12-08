//! Help while typing SQL: keywords in capitals.

use std::ops::Range;

use tm_core::Dialect;

use super::{Event, lex};

/// Reserved words worth capitals as they are typed. Function names and
/// words often used for columns (`key`, `name`, `count`, `index`) stay as
/// typed.
const RESERVED: &[&str] = &[
    "ADD", "ALL", "ALTER", "AND", "ANY", "AS", "ASC", "BEGIN", "BETWEEN", "BY", "CASCADE", "CASE", "CAST", "CHECK",
    "COLUMN", "COMMIT", "CONSTRAINT", "CREATE", "CROSS", "DEFAULT", "DELETE", "DESC", "DESCRIBE", "DISTINCT",
    "DROP", "ELSE", "END", "EXCEPT", "EXISTS", "EXPLAIN", "FALSE", "FETCH", "FOREIGN", "FROM", "FULL", "GRANT",
    "GROUP", "HAVING", "ILIKE", "IN", "INNER", "INSERT", "INTERSECT", "INTO", "IS", "JOIN", "LATERAL", "LEFT",
    "LIKE", "LIMIT", "NATURAL", "NOT", "NULL", "OFFSET", "ON", "OR", "ORDER", "OUTER", "OVER", "PARTITION",
    "PRIMARY", "RECURSIVE", "REFERENCES", "RENAME", "RETURNING", "REVOKE", "RIGHT", "ROLLBACK", "SELECT", "SET",
    "SHOW", "TABLE", "THEN", "TRUE", "TRUNCATE", "UNION", "UNIQUE", "UPDATE", "USING", "VALUES", "VIEW", "WHEN",
    "WHERE", "WITH",
];

/// The keyword that ends at `offset`, when it is code (not in a string, a
/// comment or a quoted name, not after a `.`) and not yet in capitals:
/// what to write in capitals as a space or bracket follows it.
pub fn keyword_before(sql: &str, offset: usize, dialect: Dialect) -> Option<Range<usize>> {
    if matches!(dialect, Dialect::Redis | Dialect::Mongo) || !sql.is_char_boundary(offset) {
        return None;
    }
    // The last thing before `offset`: a word, or a string, comment or
    // symbol that holds it.
    let mut lexer = lex(&sql[..offset], 0, dialect);
    let mut last = None;
    while let Some(event) = lexer.next() {
        last = Some((matches!(event, Event::Word(_)), lexer.start..lexer.at));
    }
    let (true, range) = last? else {
        return None;
    };
    let word = &sql[range.clone()];
    // A column (`t.from`) or a variable (`@from`, `:from`).
    let qualified = range.start > 0 && matches!(sql.as_bytes()[range.start - 1], b'.' | b'@' | b':' | b'$');
    (range.end == offset
        && !qualified
        && word.bytes().any(|b| b.is_ascii_lowercase())
        && RESERVED.iter().any(|k| k.eq_ignore_ascii_case(word)))
    .then_some(range)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upper(sql: &str) -> Option<&str> {
        keyword_before(sql, sql.len(), Dialect::Postgres).map(|r| &sql[r])
    }

    #[test]
    fn capitals_for_keywords_typed_in_code() {
        assert_eq!(upper("select"), Some("select"));
        assert_eq!(upper("SELECT * from"), Some("from"));
        assert_eq!(upper("select a fRoM"), Some("fRoM"));
        assert_eq!(upper("SELECT"), None);
        assert_eq!(upper("select name"), None);
        assert_eq!(upper("select t.from"), None);
        assert_eq!(upper("select 'from"), None);
        assert_eq!(upper("-- select"), None);
        assert_eq!(upper("select \"from\""), None);
        assert_eq!(upper("selec"), None);
        assert_eq!(keyword_before("get from", 8, Dialect::Redis), None);
    }
}
