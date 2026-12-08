//! The CHECK constraints a `CREATE TABLE` declares, for engines that keep
//! no catalog of them (SQLite).

use std::ops::Range;

use tm_core::{CheckInfo, check_condition};

#[derive(Debug, PartialEq)]
enum Tok {
    Word,
    /// A quoted identifier, unquoted.
    Name(String),
    Open,
    Close,
    Comma,
    Other,
}

struct Token {
    tok: Tok,
    span: Range<usize>,
}

impl Token {
    fn word(&self, sql: &str, keyword: &str) -> bool {
        self.tok == Tok::Word && sql[self.span.clone()].eq_ignore_ascii_case(keyword)
    }

    /// The name it gives, unquoted.
    fn name(&self, sql: &str) -> String {
        match &self.tok {
            Tok::Name(name) => name.clone(),
            _ => sql[self.span.clone()].to_string(),
        }
    }
}

fn lex(sql: &str) -> Vec<Token> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let tok = match b[i] {
            c if c.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                continue;
            }
            quote @ (b'\'' | b'"' | b'`' | b'[') => {
                let close = if quote == b'[' { b']' } else { quote };
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        // A doubled quote is one inside the text.
                        if quote != b'[' && b.get(i + 1) == Some(&close) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i = (i + 1).min(b.len());
                match quote {
                    b'\'' => Tok::Other,
                    _ => {
                        let inner = &sql[start + 1..i.saturating_sub(1).max(start + 1)];
                        let doubled = (close as char).to_string().repeat(2);
                        Tok::Name(inner.replace(&doubled, &(close as char).to_string()))
                    }
                }
            }
            b'(' => {
                i += 1;
                Tok::Open
            }
            b')' => {
                i += 1;
                Tok::Close
            }
            b',' => {
                i += 1;
                Tok::Comma
            }
            c if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                    i += 1;
                }
                Tok::Word
            }
            _ => {
                i += 1;
                Tok::Other
            }
        };
        out.push(Token { tok, span: start..i });
    }
    out
}

/// Keywords that start a table constraint rather than a column.
const TABLE_CONSTRAINTS: [&str; 5] = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"];

/// The checks `create` declares, on the table or on one of its columns.
pub fn table_checks(create: &str) -> Vec<CheckInfo> {
    let ts = lex(create);
    let Some(open) = ts.iter().position(|t| t.tok == Tok::Open) else {
        return vec![];
    };
    // The columns and constraints: the body's parts between its commas.
    let mut items = Vec::new();
    let (mut depth, mut from) = (0, open + 1);
    for (ix, t) in ts.iter().enumerate().skip(open) {
        match t.tok {
            Tok::Open => depth += 1,
            Tok::Close => {
                depth -= 1;
                if depth == 0 {
                    items.push(from..ix);
                    break;
                }
            }
            Tok::Comma if depth == 1 => {
                items.push(from..ix);
                from = ix + 1;
            }
            _ => {}
        }
    }
    let mut checks = Vec::new();
    for item in items {
        let ts = &ts[item];
        let column = ts.first().filter(|t| !TABLE_CONSTRAINTS.iter().any(|k| t.word(create, k))).map(|t| t.name(create));
        let mut depth = 0;
        for (k, t) in ts.iter().enumerate() {
            match t.tok {
                Tok::Open => depth += 1,
                Tok::Close => depth -= 1,
                _ if depth == 0 && t.word(create, "CHECK") && ts.get(k + 1).is_some_and(|t| t.tok == Tok::Open) => {
                    let mut inner = 0;
                    let close = ts[k + 1..].iter().position(|t| {
                        inner += match t.tok {
                            Tok::Open => 1,
                            Tok::Close => -1,
                            _ => 0,
                        };
                        inner == 0
                    });
                    let Some(close) = close.map(|c| c + k + 1) else {
                        continue;
                    };
                    let named = k >= 2 && ts[k - 2].word(create, "CONSTRAINT");
                    checks.push(CheckInfo {
                        name: if named { ts[k - 1].name(create) } else { String::new() },
                        expression: check_condition(&create[ts[k + 1].span.start..ts[close].span.end]),
                        column: column.clone(),
                    });
                }
                _ => {}
            }
        }
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_on_the_table_and_its_columns() {
        let create = "CREATE TABLE \"order (x)\" (\n  id INTEGER PRIMARY KEY,\n  \
                      price REAL NOT NULL CHECK (price > 0), -- (a comment)\n  \
                      \"q,ty\" INT CONSTRAINT qty_ok CHECK(\"q,ty\" BETWEEN 1 AND (10)),\n  \
                      note TEXT DEFAULT 'check (me)',\n  \
                      CONSTRAINT [cheap or rare] CHECK ((price < 100) OR \"q,ty\" = 1),\n  \
                      CHECK (note <> '')\n)";
        let found: Vec<(String, String, Option<String>)> =
            table_checks(create).into_iter().map(|c| (c.name, c.expression, c.column)).collect();
        assert_eq!(
            found,
            vec![
                (String::new(), "price > 0".into(), Some("price".into())),
                ("qty_ok".into(), "\"q,ty\" BETWEEN 1 AND (10)".into(), Some("q,ty".into())),
                ("cheap or rare".into(), "(price < 100) OR \"q,ty\" = 1".into(), None),
                (String::new(), "note <> ''".into(), None),
            ]
        );
        assert!(table_checks("CREATE TABLE t (id INTEGER)").is_empty());
    }
}
