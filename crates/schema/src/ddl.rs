//! Just enough of SQL to edit a SQLite `CREATE TABLE` as text: its tokens
//! (quotes, brackets and comments kept whole), the list of its columns and
//! constraints, and a DDL split into its statements.

use crate::{SchemaError, refuse};

/// The DDL's `CREATE TABLE`, and the statements after it (its indexes).
pub(crate) fn split_ddl(ddl: &str) -> Result<(String, Vec<String>), SchemaError> {
    let mut statements = Vec::new();
    let mut start = 0;
    for token in tokens(ddl) {
        if token.is(ddl, ";") {
            statements.push(ddl[start..token.start].trim().to_string());
            start = token.end;
        }
    }
    statements.push(ddl[start..].trim().to_string());
    statements.retain(|s| !s.is_empty());
    let mut statements = statements.into_iter();
    match statements.next() {
        Some(create) if create.to_ascii_uppercase().starts_with("CREATE") => Ok((create, statements.collect())),
        _ => refuse("the table's DDL doesn't start with its CREATE TABLE"),
    }
}

/// The parenthesized list of a `CREATE TABLE`: where it opens and closes,
/// and its items (columns and constraints) as byte ranges, commas outside.
pub(crate) struct Body {
    pub(crate) open: usize,
    pub(crate) close: usize,
    pub(crate) items: Vec<Item>,
}

pub(crate) struct Item {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

pub(crate) fn body(create: &str) -> Result<Body, SchemaError> {
    let tokens = tokens(create);
    let open = tokens
        .iter()
        .position(|t| t.is(create, "("))
        .ok_or_else(|| SchemaError("the CREATE TABLE has no columns".into()))?;
    let mut depth = 0;
    let mut items = Vec::new();
    let mut first: Option<usize> = None;
    let mut last = 0;
    for (ix, token) in tokens.iter().enumerate().skip(open + 1) {
        if token.is(create, "(") {
            depth += 1;
        } else if token.is(create, ")") && depth > 0 {
            depth -= 1;
        } else if depth == 0 && (token.is(create, ",") || token.is(create, ")")) {
            if let Some(start) = first.take() {
                items.push(Item { start, end: last });
            }
            if token.is(create, ")") {
                return Ok(Body { open: tokens[open].start, close: tokens[ix].start, items });
            }
            continue;
        }
        first.get_or_insert(token.start);
        last = token.end;
    }
    refuse("the CREATE TABLE's columns don't end")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    Word,
    Quoted,
    Str,
    Punct,
}

/// A word, quoted name, string or punctuation character of SQL text, as a
/// byte range; whitespace and comments fall between.
#[derive(Debug)]
pub(crate) struct Token {
    pub(crate) kind: Kind,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl Token {
    pub(crate) fn is(&self, sql: &str, punct: &str) -> bool {
        self.kind == Kind::Punct && &sql[self.start..self.end] == punct
    }

    pub(crate) fn word(&self, sql: &str, keyword: &str) -> bool {
        self.kind == Kind::Word && sql[self.start..self.end].eq_ignore_ascii_case(keyword)
    }

    /// The name it spells, quotes taken off.
    pub(crate) fn name(&self, sql: &str) -> String {
        let text = &sql[self.start..self.end];
        match self.kind {
            Kind::Quoted if text.len() >= 2 => {
                let quote = &text[..1];
                text[1..text.len() - 1].replace(&format!("{quote}{quote}"), quote)
            }
            _ => text.to_string(),
        }
    }
}

pub(crate) fn tokens(sql: &str) -> Vec<Token> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..].find("*/").map_or(b.len(), |end| i + 2 + end + 2);
            }
            b'\'' | b'"' | b'`' | b'[' => {
                let close = if c == b'[' { b']' } else { c };
                let start = i;
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        // A doubled quote stands for one.
                        if close != b']' && b.get(i + 1) == Some(&close) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let kind = if c == b'\'' { Kind::Str } else { Kind::Quoted };
                out.push(Token { kind, start, end: i });
            }
            c if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                    i += 1;
                }
                out.push(Token { kind: Kind::Word, start, end: i });
            }
            _ => {
                out.push(Token { kind: Kind::Punct, start: i, end: i + 1 });
                i += 1;
            }
        }
    }
    out
}

