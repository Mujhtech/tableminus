//! The table a query's rows come straight from, so they can be edited
//! there as a table's are.

use tm_core::Dialect;

/// A table named by a query: `schema.table` or `table`, as written,
/// without quotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceTable {
    pub schema: Option<String>,
    pub name: String,
    /// It was quoted, so its case is exact.
    pub quoted: bool,
}

/// The table `statement`'s rows come from, row for row, when it is
/// `SELECT columns | * FROM table [alias] [WHERE …] [ORDER BY …] [LIMIT …]`:
/// one table, no joins, grouping, DISTINCT, set operations, renamed or
/// computed columns. None for anything else, whose rows can't be written back.
pub fn source_table(statement: &str, dialect: Dialect) -> Option<SourceTable> {
    if !dialect.is_sql() {
        return None;
    }
    let tokens = tokens(statement, dialect)?;
    let mut at = Cursor { tokens: &tokens, ix: 0 };
    if !at.keyword("SELECT") {
        return None;
    }
    at.keyword("ALL");
    if at.keyword("TOP") {
        // T-SQL: TOP n or TOP (n).
        let parens = at.symbol('(');
        at.number()?;
        if parens && !at.symbol(')') {
            return None;
        }
    }
    // The columns: plain names (perhaps qualified) or a star, unrenamed.
    loop {
        if at.symbol('*') {
        } else {
            at.ident()?;
            while at.symbol('.') {
                if at.symbol('*') {
                    break;
                }
                at.ident()?;
            }
        }
        if !at.symbol(',') {
            break;
        }
    }
    if !at.keyword("FROM") {
        return None;
    }
    let mut parts = vec![at.ident_token()?];
    while at.symbol('.') {
        parts.push(at.ident_token()?);
    }
    let (schema, (name, quoted)) = match parts.as_slice() {
        [table] => (None, table.clone()),
        [schema, table] => (Some(schema.0.clone()), table.clone()),
        _ => return None,
    };
    // An alias.
    if at.keyword("AS") {
        at.ident()?;
    } else if at.peek_ident().is_some_and(|word| !is_clause(word)) {
        at.ident()?;
    }
    // Then only the clauses that keep rows as they are.
    match at.peek() {
        None => {}
        Some(Token::Symbol(';')) => {}
        Some(Token::Word(word)) if matches!(upper(word).as_str(), "WHERE" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH") => {}
        _ => return None,
    }
    let mut depth = 0usize;
    for token in &tokens[at.ix..] {
        match token {
            Token::Symbol('(') => depth += 1,
            Token::Symbol(')') => depth = depth.saturating_sub(1),
            Token::Symbol(';') if depth == 0 => break,
            Token::Word(word) if depth == 0 => {
                const CHANGES_ROWS: &[&str] = &[
                    "JOIN", "GROUP", "HAVING", "UNION", "INTERSECT", "EXCEPT", "MINUS", "INTO", "WINDOW", "QUALIFY",
                    "PIVOT", "UNPIVOT", "CONNECT", "START", "SAMPLE", "TABLESAMPLE",
                ];
                if CHANGES_ROWS.contains(&upper(word).as_str()) {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(SourceTable { schema, name, quoted })
}

fn upper(word: &str) -> String {
    word.to_ascii_uppercase()
}

/// Words that start a clause after `FROM table`, so aren't its alias.
fn is_clause(word: &str) -> bool {
    const CLAUSES: &[&str] = &[
        "WHERE", "ORDER", "LIMIT", "OFFSET", "FETCH", "GROUP", "HAVING", "UNION", "INTERSECT", "EXCEPT", "MINUS", "JOIN",
        "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "WINDOW", "FOR", "INTO", "QUALIFY", "SAMPLE", "WITH",
        "TABLESAMPLE", "STRAIGHT_JOIN", "USE", "FORCE", "IGNORE", "FINAL", "PREWHERE", "SETTINGS", "FORMAT", "ALLOW",
    ];
    CLAUSES.contains(&upper(word).as_str())
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    /// A bare word: keyword or identifier.
    Word(String),
    /// A quoted identifier, without its quotes.
    Quoted(String),
    /// A string, number or other value.
    Value,
    Number,
    Symbol(char),
}

struct Cursor<'a> {
    tokens: &'a [Token],
    ix: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.ix)
    }

    fn peek_ident(&self) -> Option<&str> {
        match self.peek()? {
            Token::Word(word) | Token::Quoted(word) => Some(word),
            _ => None,
        }
    }

    fn keyword(&mut self, keyword: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Word(word)) if word.eq_ignore_ascii_case(keyword));
        self.ix += found as usize;
        found
    }

    fn symbol(&mut self, symbol: char) -> bool {
        let found = self.peek() == Some(&Token::Symbol(symbol));
        self.ix += found as usize;
        found
    }

    fn number(&mut self) -> Option<()> {
        let found = self.peek() == Some(&Token::Number);
        self.ix += found as usize;
        found.then_some(())
    }

    /// A name, bare (not a keyword that ends the list) or quoted.
    fn ident(&mut self) -> Option<()> {
        self.ident_token().map(|_| ())
    }

    fn ident_token(&mut self) -> Option<(String, bool)> {
        let token = match self.peek()? {
            Token::Word(word) if !matches!(upper(word).as_str(), "FROM" | "DISTINCT" | "AS") && !is_clause(word) => {
                (word.clone(), false)
            }
            Token::Quoted(name) => (name.clone(), true),
            _ => return None,
        };
        self.ix += 1;
        Some(token)
    }
}

/// The statement's tokens, outside comments; None where it can't be read.
fn tokens(sql: &str, dialect: Dialect) -> Option<Vec<Token>> {
    let chars: Vec<char> = sql.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let quoted = |i: usize, close: char| -> Option<(String, usize)> {
        let mut text = String::new();
        let mut j = i + 1;
        loop {
            let c = *chars.get(j)?;
            if c == close {
                // A doubled quote stands for one.
                if chars.get(j + 1) == Some(&close) {
                    text.push(close);
                    j += 2;
                    continue;
                }
                return Some((text, j + 1));
            }
            if c == '\\' && close != ']' && matches!(dialect, Dialect::Mysql | Dialect::ClickHouse | Dialect::BigQuery) {
                text.extend(chars.get(j + 1));
                j += 2;
                continue;
            }
            text.push(c);
            j += 1;
        }
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && next == Some('-') || c == '#' && dialect == Dialect::Mysql {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '\'' {
            i = quoted(i, '\'')?.1;
            tokens.push(Token::Value);
        } else if c == '"' {
            let (text, end) = quoted(i, '"')?;
            // MySQL's double quotes are strings, unless ANSI_QUOTES.
            tokens.push(if dialect == Dialect::Mysql { Token::Value } else { Token::Quoted(text) });
            i = end;
        } else if c == '`' {
            let (text, end) = quoted(i, '`')?;
            tokens.push(Token::Quoted(text));
            i = end;
        } else if c == '[' && dialect == Dialect::SqlServer {
            let (text, end) = quoted(i, ']')?;
            tokens.push(Token::Quoted(text));
            i = end;
        } else if c.is_ascii_digit() {
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            tokens.push(Token::Number);
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            tokens.push(Token::Word(chars[start..i].iter().collect()));
        } else if c == '$' || c == '@' || c == ':' || c == '?' {
            // A parameter or a cast: a value either way.
            i += 1;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == ':') {
                i += 1;
            }
            tokens.push(Token::Value);
        } else {
            tokens.push(Token::Symbol(c));
            i += 1;
        }
    }
    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(sql: &str) -> Option<(Option<String>, String)> {
        source_table(sql, Dialect::Postgres).map(|t| (t.schema, t.name))
    }

    #[test]
    fn rows_straight_from_one_table() {
        let users = Some((None, "users".to_string()));
        assert_eq!(table("SELECT * FROM users"), users);
        assert_eq!(table("select id, name from users where id > 3 order by name limit 10;"), users);
        assert_eq!(table("SELECT u.* FROM users u WHERE u.id IN (SELECT user_id FROM orders)"), users);
        assert_eq!(table("SELECT * FROM users AS u -- mine\nLIMIT 5 OFFSET 10"), users);
        assert_eq!(table("SELECT * FROM public.users"), Some((Some("public".into()), "users".into())));
        let quoted = source_table(r#"SELECT "Id" FROM "Big Table""#, Dialect::Postgres).unwrap();
        assert_eq!((quoted.name.as_str(), quoted.quoted), ("Big Table", true));
        assert_eq!(
            source_table("SELECT TOP (50) * FROM [dbo].[orders]", Dialect::SqlServer).map(|t| t.name),
            Some("orders".into())
        );
        assert_eq!(source_table("SELECT * FROM `orders`", Dialect::Mysql).map(|t| t.name), Some("orders".into()));
    }

    #[test]
    fn rows_made_from_others_are_not() {
        for sql in [
            "SELECT count(*) FROM users",
            "SELECT DISTINCT name FROM users",
            "SELECT id AS key FROM users",
            "SELECT id, name || 'x' FROM users",
            "SELECT * FROM users JOIN orders ON orders.user_id = users.id",
            "SELECT * FROM users, orders",
            "SELECT * FROM users LEFT JOIN orders USING (id)",
            "SELECT name FROM users GROUP BY name",
            "SELECT * FROM users UNION SELECT * FROM admins",
            "SELECT * FROM (SELECT * FROM users) u",
            "SELECT * FROM generate_series(1, 3)",
            "WITH u AS (SELECT 1) SELECT * FROM u",
            "SELECT 1",
            "UPDATE users SET name = 'x'",
            "SELECT * INTO copy FROM users",
            "SELECT * FROM a.b.c",
        ] {
            assert_eq!(table(sql), None, "{sql}");
        }
        assert_eq!(source_table("db.users.find({})", Dialect::Mongo), None);
    }
}
