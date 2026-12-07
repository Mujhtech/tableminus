//! Autocomplete for the SQL editor: keywords, tables and columns, chosen by
//! where the cursor is.
//!
//! - after `alias.` or `table.`: that table's columns;
//! - after `FROM`, `JOIN`, `UPDATE`, `INTO`, `TABLE`: tables;
//! - elsewhere: columns of the tables the statement uses, then tables and
//!   keywords.
//!
//! Inside a string or a comment nothing is offered.

use std::ops::Range;

use tm_core::{Dialect, TableInfo, TableKind};

use crate::{KEYWORDS, MONGO_METHODS, MONGO_OPERATORS, REDIS_COMMANDS, Statements};

/// A table and its columns, as the editor knows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaTable {
    pub table: TableInfo,
    /// Column names with their types.
    pub columns: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    Column,
    Table,
    View,
    Keyword,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    /// What the menu shows.
    pub label: String,
    /// What replaces the word being typed (quoted when it has to be).
    pub insert: String,
    pub kind: SuggestionKind,
    /// The column type, or the table a column belongs to.
    pub detail: Option<String>,
}

/// Suggestions for the word ending at the cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Completions {
    /// The bytes the chosen suggestion replaces: the part of the word typed
    /// so far.
    pub replace: Range<usize>,
    pub items: Vec<Suggestion>,
}

/// Keywords after which a table name comes.
const TABLE_KEYWORDS: &[&str] = &["FROM", "JOIN", "UPDATE", "INTO", "TABLE", "DESCRIBE", "TRUNCATE"];

/// Words that can follow a table name and so are never its alias.
const NOT_ALIAS: &[&str] = &[
    "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "OUTER", "CROSS", "ON", "USING", "GROUP",
    "ORDER", "LIMIT", "OFFSET", "HAVING", "UNION", "EXCEPT", "INTERSECT", "SET", "VALUES", "AS",
    "NATURAL", "WINDOW", "RETURNING", "FOR", "LATERAL", "SELECT", "DEFAULT",
];

const MAX_ITEMS: usize = 100;

/// Suggestions for a cursor at byte `offset`. `statements` holds what an
/// earlier call learnt of the script; keep one per editor.
pub fn complete(
    statements: &mut Statements,
    sql: &str,
    offset: usize,
    schema: &[SchemaTable],
    dialect: Dialect,
) -> Completions {
    let offset = floor_boundary(sql, offset.min(sql.len()));
    // The word being typed: identifier characters back from the cursor.
    let word_start = sql[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident_char(*c))
        .last()
        .map(|(i, _)| i)
        .unwrap_or(offset);
    let prefix = &sql[word_start..offset];
    let empty = Completions {
        replace: word_start..offset,
        items: vec![],
    };
    if prefix.starts_with(|c: char| c.is_ascii_digit()) {
        return empty;
    }

    // Look only at the statement the cursor is in.
    let statement = statements
        .at(sql, offset, dialect)
        .filter(|range| range.start <= word_start && offset <= range.end + 1)
        .map(|range| range.start..range.end.max(offset))
        .unwrap_or_else(|| statement_start(sql, word_start)..offset);
    let before = tokens(&sql[statement.start..word_start], dialect);
    let Some(before) = before else {
        // The cursor is inside a string or a comment.
        return empty;
    };
    let lower = prefix.to_lowercase();
    match dialect {
        Dialect::Redis => {
            // Command names, at the start of the line only.
            let items = if before.is_empty() && !prefix.is_empty() {
                words(REDIS_COMMANDS, prefix, SuggestionKind::Keyword)
            } else {
                vec![]
            };
            return Completions {
                replace: word_start..offset,
                items: truncate(items),
            };
        }
        Dialect::Mongo => {
            let items = match before.as_slice() {
                _ if prefix.starts_with('$') => {
                    MONGO_OPERATORS
                        .iter()
                        .filter(|op| op.to_lowercase().starts_with(&lower))
                        .map(|op| Suggestion {
                            label: op.to_string(),
                            insert: op.to_string(),
                            kind: SuggestionKind::Keyword,
                            detail: None,
                        })
                        .collect()
                }
                [.., Token::Ident(db, false), Token::Symbol('.')] if db == "db" => schema
                    .iter()
                    .filter(|t| t.table.name.to_lowercase().starts_with(&lower))
                    .map(|t| table_suggestion(&t.table, false, dialect))
                    .collect(),
                [.., Token::Ident(db, false), Token::Symbol('.'), Token::Ident(_, _), Token::Symbol('.')]
                    if db == "db" =>
                {
                    MONGO_METHODS
                        .iter()
                        .filter(|m| m.to_lowercase().starts_with(&lower))
                        .map(|m| Suggestion {
                            label: m.to_string(),
                            insert: m.to_string(),
                            kind: SuggestionKind::Keyword,
                            detail: None,
                        })
                        .collect()
                }
                _ => vec![],
            };
            return Completions {
                replace: word_start..offset,
                items: truncate(items),
            };
        }
        _ => {}
    }
    let all = tokens(&sql[statement.clone()], dialect).unwrap_or_default();
    let referenced = referenced_tables(&all, schema);

    // `qualifier.` right before the word?
    let qualifier = match before.as_slice() {
        [.., Token::Ident(name, _), Token::Symbol('.')] => Some(name.clone()),
        _ => None,
    };
    let matches = |label: &str| label.to_lowercase().starts_with(&lower);
    let mut items = Vec::new();

    if let Some(qualifier) = qualifier {
        let qualifier = qualifier.to_lowercase();
        // An alias or a table name: its columns.
        let table = referenced
            .iter()
            .find(|(alias, _)| alias.as_deref().map(str::to_lowercase) == Some(qualifier.clone()))
            .map(|(_, table)| *table)
            .or_else(|| schema.iter().find(|t| t.table.name.to_lowercase() == qualifier));
        if let Some(table) = table {
            push_columns(&mut items, table, false, &matches, dialect);
        } else {
            // A schema name: its tables.
            for t in schema
                .iter()
                .filter(|t| t.table.schema.as_deref().map(str::to_lowercase) == Some(qualifier.clone()))
            {
                if matches(&t.table.name) {
                    items.push(table_suggestion(&t.table, false, dialect));
                }
            }
        }
        return Completions {
            replace: word_start..offset,
            items: truncate(items),
        };
    }

    if wants_table(&before) {
        for t in schema.iter().filter(|t| matches(&t.table.name)) {
            items.push(table_suggestion(&t.table, true, dialect));
        }
        return Completions {
            replace: word_start..offset,
            items: truncate(items),
        };
    }

    if prefix.is_empty() {
        return empty;
    }
    // Columns of the tables in this statement first, then tables, then keywords.
    let several = referenced.len() > 1;
    let mut seen = std::collections::HashSet::new();
    for (_, table) in &referenced {
        if seen.insert(&table.table) {
            push_columns(&mut items, table, several, &matches, dialect);
        }
    }
    for t in schema.iter().filter(|t| matches(&t.table.name)) {
        items.push(table_suggestion(&t.table, true, dialect));
    }
    let lowercase = prefix.chars().any(|c| c.is_lowercase()) && !prefix.chars().any(|c| c.is_uppercase());
    for keyword in KEYWORDS.iter().filter(|k| matches(k)) {
        let text = if lowercase {
            keyword.to_lowercase()
        } else {
            keyword.to_string()
        };
        items.push(Suggestion {
            label: text.clone(),
            insert: text,
            kind: SuggestionKind::Keyword,
            detail: None,
        });
    }
    // Typing a whole keyword shouldn't keep offering it.
    items.retain(|item| !(item.kind == SuggestionKind::Keyword && item.label.eq_ignore_ascii_case(prefix)));
    Completions {
        replace: word_start..offset,
        items: truncate(items),
    }
}

/// Upper-case command names matching `prefix`, in the case it was typed.
fn words(list: &[&str], prefix: &str, kind: SuggestionKind) -> Vec<Suggestion> {
    let lowercase = prefix.chars().any(|c| c.is_lowercase());
    list.iter()
        .filter(|w| w.to_lowercase().starts_with(&prefix.to_lowercase()))
        .map(|w| {
            let text = if lowercase { w.to_lowercase() } else { w.to_string() };
            Suggestion {
                label: text.clone(),
                insert: text,
                kind,
                detail: None,
            }
        })
        .collect()
}

fn truncate(mut items: Vec<Suggestion>) -> Vec<Suggestion> {
    items.truncate(MAX_ITEMS);
    items
}

fn push_columns(
    items: &mut Vec<Suggestion>,
    table: &SchemaTable,
    show_table: bool,
    matches: &impl Fn(&str) -> bool,
    dialect: Dialect,
) {
    for (name, data_type) in table.columns.iter().filter(|(name, _)| matches(name)) {
        items.push(Suggestion {
            label: name.clone(),
            insert: ident(name, dialect),
            kind: SuggestionKind::Column,
            detail: Some(if show_table {
                format!("{} · {data_type}", table.table.name)
            } else {
                data_type.clone()
            }),
        });
    }
}

fn table_suggestion(table: &TableInfo, with_schema: bool, dialect: Dialect) -> Suggestion {
    let name = ident(&table.name, dialect);
    let insert = match &table.schema {
        Some(schema) if with_schema && schema != "public" => format!("{}.{name}", ident(schema, dialect)),
        _ => name,
    };
    Suggestion {
        label: table.display_name(),
        insert,
        kind: match table.kind {
            TableKind::Table => SuggestionKind::Table,
            TableKind::View => SuggestionKind::View,
        },
        detail: None,
    }
}

/// An identifier, quoted only when it has to be.
fn ident(name: &str, dialect: Dialect) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        // Postgres folds unquoted names to lower case.
        && !(dialect == Dialect::Postgres && name.chars().any(|c| c.is_ascii_uppercase()))
        && !KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(name));
    if plain || !dialect.is_sql() {
        name.to_string()
    } else {
        dialect.quote_ident(name)
    }
}

/// True when the token before the cursor asks for a table name.
fn wants_table(before: &[Token]) -> bool {
    match before.last() {
        Some(Token::Ident(word, false)) => TABLE_KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word)),
        // `FROM a, |`
        Some(Token::Symbol(',')) => {
            let mut depth = 0i32;
            for token in before.iter().rev() {
                match token {
                    Token::Symbol(')') => depth += 1,
                    Token::Symbol('(') => depth -= 1,
                    Token::Ident(word, false) if depth == 0 => {
                        let upper = word.to_uppercase();
                        if upper == "FROM" {
                            return true;
                        }
                        if ["SELECT", "WHERE", "SET", "BY", "VALUES", "ON", "HAVING"].contains(&upper.as_str()) {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
            false
        }
        _ => false,
    }
}

/// `(alias, table)` for every known table the statement names after FROM,
/// JOIN, UPDATE or INTO.
fn referenced_tables<'a>(tokens: &[Token], schema: &'a [SchemaTable]) -> Vec<(Option<String>, &'a SchemaTable)> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let Token::Ident(word, false) = &tokens[i] else {
            i += 1;
            continue;
        };
        let upper = word.to_uppercase();
        if !["FROM", "JOIN", "UPDATE", "INTO"].contains(&upper.as_str()) {
            i += 1;
            continue;
        }
        i += 1;
        // A FROM list may name several tables, separated by commas.
        loop {
            let Some((table, next)) = table_name(tokens, i) else {
                break;
            };
            i = next;
            let mut alias = None;
            if let Some(Token::Ident(word, quoted)) = tokens.get(i)
                && (word.eq_ignore_ascii_case("AS"))
                && !quoted
            {
                i += 1;
            }
            if let Some(Token::Ident(word, quoted)) = tokens.get(i)
                && (*quoted || !NOT_ALIAS.iter().any(|k| k.eq_ignore_ascii_case(word)))
            {
                alias = Some(word.clone());
                i += 1;
            }
            if let Some(known) = lookup(schema, &table) {
                found.push((alias.or_else(|| Some(table.1.clone())), known));
            }
            if upper == "FROM" && tokens.get(i) == Some(&Token::Symbol(',')) {
                i += 1;
                continue;
            }
            break;
        }
    }
    found
}

/// `name` or `schema.name` at `i`: `((schema, name), index after it)`.
fn table_name(tokens: &[Token], i: usize) -> Option<((Option<String>, String), usize)> {
    let Token::Ident(first, quoted) = tokens.get(i)? else {
        return None;
    };
    if !quoted && (first.eq_ignore_ascii_case("SELECT") || first.eq_ignore_ascii_case("LATERAL")) {
        return None;
    }
    if tokens.get(i + 1) == Some(&Token::Symbol('.'))
        && let Some(Token::Ident(second, _)) = tokens.get(i + 2)
    {
        return Some(((Some(first.clone()), second.clone()), i + 3));
    }
    Some(((None, first.clone()), i + 1))
}

fn lookup<'a>(schema: &'a [SchemaTable], (in_schema, name): &(Option<String>, String)) -> Option<&'a SchemaTable> {
    let name = name.to_lowercase();
    schema.iter().find(|t| {
        t.table.name.to_lowercase() == name
            && match in_schema {
                Some(s) => t.table.schema.as_deref().map(str::to_lowercase) == Some(s.to_lowercase()),
                None => true,
            }
    })
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    /// An identifier or keyword; `true` when it was quoted.
    Ident(String, bool),
    Symbol(char),
    /// A string, number or anything else that doesn't matter here.
    Other,
}

/// Tokens of `sql`, or `None` when it ends inside a string or comment.
fn tokens(sql: &str, dialect: Dialect) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let mut chars = sql.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '-' if sql[i..].starts_with("--") => {
                sql[i..].find('\n')?;
                while chars.next_if(|(_, c)| *c != '\n').is_some() {}
            }
            '#' if dialect == Dialect::Mysql => {
                sql[i..].find('\n')?;
                while chars.next_if(|(_, c)| *c != '\n').is_some() {}
            }
            '/' if sql[i..].starts_with("/*") => {
                let end = sql[i + 2..].find("*/")? + i + 4;
                while chars.next_if(|(j, _)| *j < end).is_some() {}
            }
            '\'' | '"' | '`' => {
                let backslash = dialect == Dialect::Mysql && c != '`';
                let mut text = String::new();
                let mut closed = false;
                while let Some((_, d)) = chars.next() {
                    if backslash && d == '\\' {
                        chars.next();
                    } else if d == c {
                        if chars.next_if(|(_, e)| *e == c).is_some() {
                            text.push(c);
                        } else {
                            closed = true;
                            break;
                        }
                    } else {
                        text.push(d);
                    }
                }
                if !closed {
                    return None;
                }
                let is_ident = c == '`' || (c == '"' && dialect != Dialect::Mysql);
                out.push(if is_ident { Token::Ident(text, true) } else { Token::Other });
            }
            c if is_ident_char(c) => {
                let mut end = i + c.len_utf8();
                while let Some((j, d)) = chars.next_if(|(_, d)| is_ident_char(*d)) {
                    end = j + d.len_utf8();
                }
                let word = &sql[i..end];
                out.push(if c.is_ascii_digit() {
                    Token::Other
                } else {
                    Token::Ident(word.to_string(), false)
                });
            }
            c => out.push(Token::Symbol(c)),
        }
    }
    Some(out)
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Just after the last `;` before `at`, for a cursor statement_at can't place.
fn statement_start(sql: &str, at: usize) -> usize {
    sql[..at].rfind(';').map(|i| i + 1).unwrap_or(0)
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Vec<SchemaTable> {
        let table = |name: &str, columns: &[&str]| SchemaTable {
            table: TableInfo::new(name),
            columns: columns.iter().map(|c| (c.to_string(), "int".to_string())).collect(),
        };
        vec![
            table("customers", &["id", "name", "country"]),
            table("orders", &["id", "customer_id", "total", "created_at"]),
            table("Order Items", &["order_id", "qty"]),
        ]
    }

    /// Labels offered with the cursor at `|`.
    fn labels(sql_with_cursor: &str) -> Vec<String> {
        let offset = sql_with_cursor.find('|').unwrap();
        let sql = sql_with_cursor.replace('|', "");
        complete(&mut Statements::default(), &sql, offset, &schema(), Dialect::Postgres)
            .items
            .into_iter()
            .map(|s| s.label)
            .collect()
    }

    #[test]
    fn tables_after_from_and_join() {
        assert_eq!(labels("SELECT * FROM |"), vec!["customers", "orders", "Order Items"]);
        assert_eq!(labels("select * from cu|"), vec!["customers"]);
        assert_eq!(labels("SELECT * FROM customers c JOIN o|"), vec!["orders", "Order Items"]);
        assert_eq!(labels("SELECT * FROM customers, o|"), vec!["orders", "Order Items"]);
        assert_eq!(labels("UPDATE |"), vec!["customers", "orders", "Order Items"]);
    }

    #[test]
    fn columns_after_alias_or_table_dot() {
        assert_eq!(labels("SELECT c.| FROM customers c"), vec!["id", "name", "country"]);
        assert_eq!(labels("SELECT o.c| FROM orders AS o"), vec!["customer_id", "created_at"]);
        assert_eq!(labels("SELECT orders.t| FROM orders"), vec!["total"]);
        assert_eq!(labels("SELECT oi.q| FROM \"Order Items\" oi"), vec!["qty"]);
        // A table that isn't in the FROM still works by its own name.
        assert_eq!(labels("SELECT customers.co|"), vec!["country"]);
    }

    #[test]
    fn columns_of_the_statement_come_before_keywords() {
        let offered = labels("SELECT c| FROM customers JOIN orders ON true");
        assert_eq!(&offered[..3], ["country", "customer_id", "created_at"]);
        assert!(offered.contains(&"customers".to_string()));
        assert!(offered.contains(&"case".to_string()), "{offered:?}");
        // Only the current statement counts.
        let offered = labels("SELECT * FROM orders; SELECT t| FROM customers");
        assert!(!offered.contains(&"total".to_string()), "{offered:?}");
    }

    #[test]
    fn keywords_follow_the_typed_case() {
        assert!(labels("SEL|").contains(&"SELECT".to_string()));
        assert!(labels("sel|").contains(&"select".to_string()));
        // A finished keyword isn't offered again.
        assert!(!labels("select|").contains(&"select".to_string()));
    }

    #[test]
    fn nothing_inside_strings_comments_or_numbers() {
        assert!(labels("SELECT 'cu|").is_empty());
        assert!(labels("SELECT 1 -- cu|").is_empty());
        assert!(labels("SELECT /* cu|").is_empty());
        assert!(labels("SELECT 12|").is_empty());
        assert!(labels("SELECT |").is_empty());
        // After a closed string, completion works again.
        assert_eq!(labels("SELECT 'x' FROM cu|"), vec!["customers"]);
    }

    #[test]
    fn inserts_quoted_identifiers_when_needed() {
        let sql = "SELECT * FROM Or";
        let items = complete(&mut Statements::default(), sql, sql.len(), &schema(), Dialect::Postgres).items;
        assert_eq!(items[0].insert, "orders");
        assert_eq!(items[1].insert, "\"Order Items\"");
        let items = complete(&mut Statements::default(), sql, sql.len(), &schema(), Dialect::Mysql).items;
        assert_eq!(items[1].insert, "`Order Items`");
        assert_eq!(complete(&mut Statements::default(), sql, sql.len(), &schema(), Dialect::Mysql).replace, 14..16);
    }

    #[test]
    fn redis_commands_and_mongo_calls() {
        let at = |text: &str, dialect| {
            let offset = text.find('|').unwrap();
            let text = text.replace('|', "");
            complete(&mut Statements::default(), &text, offset, &schema(), dialect)
                .items
                .into_iter()
                .map(|s| s.label)
                .collect::<Vec<_>>()
        };
        assert_eq!(at("SET a 1\nHG|", Dialect::Redis), vec!["HGET", "HGETALL"]);
        assert_eq!(at("hgeta|", Dialect::Redis), vec!["hgetall"]);
        assert!(at("GET hg|", Dialect::Redis).is_empty());
        assert_eq!(at("db.ord|", Dialect::Mongo), vec!["orders", "Order Items"]);
        assert_eq!(at("db.orders.fin|", Dialect::Mongo), vec!["find", "findOne"]);
        assert_eq!(at("db.orders.find({ age: { $gt|", Dialect::Mongo), vec!["$gt", "$gte"]);
    }
}
