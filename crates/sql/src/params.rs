//! Query parameters: `:name` (or `$name`, `@name`) in a query, asked for
//! before it runs and written in its place.

use std::{collections::HashMap, ops::Range};

use tm_core::{Dialect, ParamStyle};

use super::{Event, lex};

/// One parameter where it appears: its name and the bytes of `:name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub range: Range<usize>,
}

/// The parameters of `sql`, in order, outside comments and (unless
/// `in_strings`) outside quoted text. `::type` casts and `@@globals` are
/// not parameters.
pub fn params(sql: &str, dialect: Dialect, style: ParamStyle, in_strings: bool) -> Vec<Param> {
    if matches!(dialect, Dialect::Redis | Dialect::Mongo) {
        return Vec::new();
    }
    let (bytes, sigil) = (sql.as_bytes(), style.sigil());
    let mut found = Vec::new();
    let mut lexer = lex(sql, 0, dialect);
    // The sigil just seen, as code.
    let mut pending: Option<usize> = None;
    while let Some(event) = lexer.next() {
        let (start, end) = (lexer.start, lexer.at);
        let sigil_here = end == start + 1 && bytes[start] == sigil;
        match event {
            Event::Word(word) if pending.is_some_and(|at| at + 1 == start) => {
                let at = pending.take().unwrap_or(start);
                found.push(Param { name: word.to_string(), range: at..end });
            }
            // Postgres reads a lone `$` as code: it is the sigil all the same.
            Event::Symbol(_) | Event::Code if sigil_here => {
                let doubled = start > 0 && bytes[start - 1] == sigil || bytes.get(end) == Some(&sigil);
                pending = (!doubled).then_some(start);
            }
            Event::Code if in_strings && end > start + 1 && matches!(bytes[start], b'\'' | b'"' | b'`') => {
                found.extend(in_text(sql, start + 1..end - 1, sigil));
                pending = None;
            }
            _ => pending = None,
        }
    }
    found
}

/// Parameters inside quoted text: the sigil and a name, not doubled.
fn in_text(sql: &str, range: Range<usize>, sigil: u8) -> Vec<Param> {
    let bytes = sql.as_bytes();
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut found = Vec::new();
    let mut i = range.start;
    while i < range.end {
        let starts = bytes[i] == sigil
            && (i == 0 || bytes[i - 1] != sigil)
            && bytes.get(i + 1).is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_');
        if starts {
            let end = (i + 1..range.end).find(|&j| !is_name(bytes[j])).unwrap_or(range.end);
            found.push(Param { name: sql[i + 1..end].to_string(), range: i..end });
            i = end;
        } else {
            i += 1;
        }
    }
    found
}

/// `sql` with each parameter replaced by its value, as typed.
pub fn bind(sql: &str, params: &[Param], values: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for param in params {
        out.push_str(&sql[at..param.range.start]);
        match values.get(&param.name) {
            Some(value) => out.push_str(value),
            None => out.push_str(&sql[param.range.clone()]),
        }
        at = param.range.end;
    }
    out.push_str(&sql[at..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(sql: &str, style: ParamStyle, in_strings: bool) -> Vec<String> {
        params(sql, Dialect::Postgres, style, in_strings).into_iter().map(|p| p.name).collect()
    }

    #[test]
    fn finds_parameters_in_code() {
        let colon = |sql| names(sql, ParamStyle::Colon, false);
        assert_eq!(colon("SELECT * FROM t WHERE id = :id AND a = :a_1"), ["id", "a_1"]);
        assert_eq!(colon("SELECT a::int, :x FROM t"), ["x"]);
        assert_eq!(colon("SELECT ':no' -- :none\n, :yes"), ["yes"]);
        assert_eq!(colon("SELECT : x"), Vec::<String>::new());
        assert_eq!(names("SELECT $1, $name, $$body$$", ParamStyle::Dollar, false), ["name"]);
        assert_eq!(names("SELECT @@version, @who", ParamStyle::At, false), ["who"]);
        assert_eq!(names("SELECT ':inside', :out", ParamStyle::Colon, true), ["inside", "out"]);
    }

    #[test]
    fn binds_values_as_typed() {
        let sql = "SELECT * FROM t WHERE id = :id OR parent = :id AND a = :a";
        let found = params(sql, Dialect::Postgres, ParamStyle::Colon, false);
        let values = HashMap::from([("id".to_string(), "42".to_string())]);
        assert_eq!(bind(sql, &found, &values), "SELECT * FROM t WHERE id = 42 OR parent = 42 AND a = :a");
    }
}
