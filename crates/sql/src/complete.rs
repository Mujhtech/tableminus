//! Autocomplete for the SQL editor: keywords, tables and columns, chosen by
//! where the cursor is.
//!
//! - after `alias.` or `table.`: that table's columns;
//! - after `FROM`, `JOIN`, `UPDATE`, `INTO`, `TABLE`: tables;
//! - after `JOIN table ON`: conditions joining it to the tables before it,
//!   from their foreign keys, or from names like `customer_id`;
//! - elsewhere: columns of the tables the statement uses, then tables and
//!   keywords.
//!
//! A name is offered when it starts with what was typed, then when a word in
//! it does (`cust` finds `order_customer_id`), then when it holds it
//! anywhere; keywords only by their start. Inside a string or a comment
//! nothing is offered. Inside a quoted name (`` `us ``, `"us`, `[us`) names
//! are, from the quote on, and come quoted the same way.

use std::ops::Range;

use tm_core::{Dialect, ForeignKey, TableInfo, TableKind};

use crate::{KEYWORDS, MONGO_METHODS, MONGO_OPERATORS, REDIS_COMMANDS, Splitter, Statements};

/// A table and its columns, as the editor knows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaTable {
    pub table: TableInfo,
    /// Column names with their types.
    pub columns: Vec<(String, String)>,
    /// Its foreign keys, for join conditions; none where the engine
    /// couldn't list them at once.
    pub foreign_keys: Vec<ForeignKey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    Column,
    Table,
    View,
    Keyword,
    /// A join condition: `c.id = o.customer_id`.
    Join,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    /// What the menu shows.
    pub label: String,
    /// What replaces the word being typed (quoted when it has to be, or
    /// when a quote was typed).
    pub insert: String,
    pub kind: SuggestionKind,
    /// The column type, or the table a column belongs to.
    pub detail: Option<String>,
}

/// Suggestions for the word ending at the cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Completions {
    /// The bytes the chosen suggestion replaces: the part of the word typed
    /// so far; of a quoted name, its quotes too.
    pub replace: Range<usize>,
    /// The part of the name typed so far, without its quote.
    pub typed: Range<usize>,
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

/// How a name matches what was typed, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fit {
    /// It starts with it: `cust` in `customers`.
    Prefix,
    /// A word in it does: `cust` in `order_customer_id` or `orderCustomerId`.
    Word,
    /// It holds it elsewhere: `stom` in `customers`. Two letters at least,
    /// or nearly every name would.
    Inside,
}

/// Whether `typed` matches `name`, ignoring case, and how well: the best fit
/// and the bytes of `name` it covers.
pub fn fit(name: &str, typed: &str) -> Option<(Fit, Range<usize>)> {
    let typed: Vec<char> = typed.chars().collect();
    if typed.is_empty() {
        return Some((Fit::Prefix, 0..0));
    }
    let chars: Vec<(usize, char)> = name.char_indices().collect();
    let mut best: Option<(Fit, Range<usize>)> = None;
    for start in 0..chars.len().saturating_sub(typed.len() - 1) {
        let same = typed.iter().zip(&chars[start..]).all(|(t, (_, c))| t.to_lowercase().eq(c.to_lowercase()));
        if !same {
            continue;
        }
        let fit = match start {
            0 => Fit::Prefix,
            _ if starts_word(&chars, start) => Fit::Word,
            _ if typed.len() >= 2 => Fit::Inside,
            _ => continue,
        };
        let end = chars.get(start + typed.len()).map_or(name.len(), |(i, _)| *i);
        if best.as_ref().is_none_or(|(better, _)| fit < *better) {
            best = Some((fit, chars[start].0..end));
        }
        if fit == Fit::Prefix {
            break;
        }
    }
    best
}

/// A word in a name starts at `at`: after `_`, a space or a dot, or at a
/// capital after a small letter.
fn starts_word(chars: &[(usize, char)], at: usize) -> bool {
    let (before, here) = (chars[at - 1].1, chars[at].1);
    (!before.is_alphanumeric() && here.is_alphanumeric()) || (before.is_lowercase() && here.is_uppercase())
}

/// Suggestions for a cursor at byte `offset`. `statements` holds what an
/// earlier call learnt of the script; keep one per editor.
pub fn complete(
    statements: &mut Statements,
    sql: &str,
    offset: usize,
    schema: &[SchemaTable],
    dialect: Dialect,
) -> Completions {
    suggest(statements, sql, offset, schema, dialect, false)
}

/// Suggestions asked for (Ctrl-Space), not prompted by typing: where no
/// word's begun, the statement's columns and the tables too.
pub fn complete_invoked(
    statements: &mut Statements,
    sql: &str,
    offset: usize,
    schema: &[SchemaTable],
    dialect: Dialect,
) -> Completions {
    suggest(statements, sql, offset, schema, dialect, true)
}

fn suggest(
    statements: &mut Statements,
    sql: &str,
    offset: usize,
    schema: &[SchemaTable],
    dialect: Dialect,
    invoked: bool,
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
    // Look only at the statement the cursor is in.
    let statement = statements
        .at(sql, offset, dialect)
        .filter(|range| range.start <= word_start && offset <= range.end + 1)
        .map(|range| range.start..range.end.max(offset))
        .unwrap_or_else(|| statement_start(sql, word_start)..offset);
    let Scan { tokens: before, open } = scan(&sql[statement.start..word_start], dialect);
    let before: Vec<Token> = before.into_iter().map(|(token, _)| token).collect();
    // The quote that opens the name being typed, and where it is.
    let quote = match open {
        None => None,
        Some(Open::Name(at)) => sql[statement.start + at..].chars().next().map(|quote| (statement.start + at, quote)),
        // The cursor is inside a string or a comment.
        Some(Open::Text) => return Completions { replace: offset..offset, typed: offset..offset, items: vec![] },
    };
    let (typed, replace) = match quote {
        None => (word_start..offset, word_start..offset),
        Some((at, quote)) => (at + 1..offset, at..name_end(sql, offset, quote)),
    };
    let prefix = &sql[typed.clone()];
    let found = |items| Completions { replace: replace.clone(), typed: typed.clone(), items };
    // A number; or a quote left open on a line above, no name's.
    if quote.is_none() && prefix.starts_with(|c: char| c.is_ascii_digit()) || prefix.contains('\n') {
        return found(vec![]);
    }
    let write = |name: &str| match quote {
        Some((_, quote)) => quoted(name, quote, dialect),
        None => ident(name, dialect),
    };
    let lower = prefix.to_lowercase();
    match dialect {
        Dialect::Redis => {
            // Command names, at the start of the line only.
            let items = if before.is_empty() && (invoked || !prefix.is_empty()) {
                words(REDIS_COMMANDS, prefix, SuggestionKind::Keyword)
            } else {
                vec![]
            };
            return found(truncate(items));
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
                    .map(|t| Suggestion {
                        detail: Some("collection".into()),
                        ..table_suggestion(&t.table, false, &write)
                    })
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
            return found(truncate(items));
        }
        _ => {}
    }
    let all = match quote {
        None => tokens(&sql[statement.clone()], dialect).unwrap_or_default(),
        // A quote still open would take in the rest of the script: read on
        // from the name's end as if it were closed.
        Some(_) => {
            let end = Splitter::new(sql, replace.end, dialect).next().map_or(sql.len(), |rest| rest.span.end);
            let after = scan(&sql[replace.end..end], dialect).tokens;
            let name = Token::Ident(prefix.to_string(), true);
            before.iter().cloned().chain([name]).chain(after.into_iter().map(|(token, _)| token)).collect()
        }
    };
    let referenced = referenced_tables(&all, schema);

    // `qualifier.` right before the word?
    let qualifier = match before.as_slice() {
        [.., Token::Ident(name, _), Token::Symbol('.')] => Some(name.clone()),
        _ => None,
    };
    let fits = |name: &str| fit(name, prefix).map(|(fit, _)| fit);
    let mut items: Vec<(Fit, Suggestion)> = Vec::new();

    if let Some(qualifier) = qualifier {
        let qualifier = qualifier.to_lowercase();
        // An alias or a table name: its columns.
        let table = referenced
            .iter()
            .find(|(alias, _)| alias.as_deref().map(str::to_lowercase) == Some(qualifier.clone()))
            .map(|(_, table)| *table)
            .or_else(|| schema.iter().find(|t| t.table.name.to_lowercase() == qualifier));
        if let Some(table) = table {
            push_columns(&mut items, table, false, &fits, &write);
        } else {
            // A schema name: its tables.
            for t in schema
                .iter()
                .filter(|t| t.table.schema.as_deref().map(str::to_lowercase) == Some(qualifier.clone()))
            {
                if let Some(fit) = fits(&t.table.name) {
                    items.push((fit, table_suggestion(&t.table, false, &write)));
                }
            }
        }
        return found(ranked(items));
    }

    if wants_table(&before) {
        for t in schema {
            if let Some(fit) = fits(&t.table.name) {
                items.push((fit, table_suggestion(&t.table, true, &write)));
            }
        }
        return found(ranked(items));
    }

    // After `JOIN table ON`: how it joins the tables before it, first (not
    // after a quote, which opens one name).
    if let Some((joined, others)) = joining(&before, schema).filter(|_| quote.is_none()) {
        for condition in join_conditions(joined, &others, dialect) {
            if let Some(fit) = fits(&condition.label) {
                items.push((fit, condition));
            }
        }
        if prefix.is_empty() {
            return found(ranked(items));
        }
    }

    // A quote asks for a name, except after AS, where a new one is made up.
    let after_as = matches!(before.last(), Some(Token::Ident(word, false)) if word.eq_ignore_ascii_case("AS"));
    if prefix.is_empty() && !invoked && (quote.is_none() || after_as) {
        return found(vec![]);
    }
    // Columns of the tables in this statement first, then tables, then
    // keywords (all of them would crowd out the rest).
    let several = referenced.len() > 1;
    let mut seen = std::collections::HashSet::new();
    for (_, table) in &referenced {
        if seen.insert(&table.table) {
            push_columns(&mut items, table, several, &fits, &write);
        }
    }
    for t in schema {
        if let Some(fit) = fits(&t.table.name) {
            items.push((fit, table_suggestion(&t.table, true, &write)));
        }
    }
    let lowercase = prefix.chars().any(|c| c.is_lowercase()) && !prefix.chars().any(|c| c.is_uppercase());
    // Typing a whole keyword shouldn't keep offering it.
    for keyword in KEYWORDS
        .iter()
        .filter(|_| !prefix.is_empty() && quote.is_none())
        .filter(|k| k.to_lowercase().starts_with(&lower) && !k.eq_ignore_ascii_case(prefix))
    {
        let text = if lowercase {
            keyword.to_lowercase()
        } else {
            keyword.to_string()
        };
        let keyword = Suggestion {
            label: text.clone(),
            insert: text,
            kind: SuggestionKind::Keyword,
            detail: None,
        };
        items.push((Fit::Prefix, keyword));
    }
    found(ranked(items))
}

/// Better fits first; within a fit, the order they were found in (the
/// statement's columns, then tables, then keywords).
fn ranked(mut items: Vec<(Fit, Suggestion)>) -> Vec<Suggestion> {
    items.sort_by_key(|(fit, _)| *fit);
    truncate(items.into_iter().map(|(_, item)| item).collect())
}

/// Whether a space typed before `offset` should open the menu: after FROM,
/// JOIN, UPDATE or INTO, or a comma in a FROM list, a table comes next;
/// after `JOIN table ON`, a condition. (Not after TABLE, where a new table
/// is as likely to be named.) A space inside a quoted name is part of it.
pub fn opens_on_space(sql: &str, offset: usize, dialect: Dialect) -> bool {
    let offset = floor_boundary(sql, offset.min(sql.len()));
    let Scan { tokens, open } = scan(&sql[statement_start(sql, offset)..offset], dialect);
    if let Some(open) = open {
        return matches!(open, Open::Name(_));
    }
    let before: Vec<Token> = tokens.into_iter().map(|(token, _)| token).collect();
    match before.last() {
        Some(Token::Ident(word, false)) if word.eq_ignore_ascii_case("ON") => join_on(&before).is_some(),
        Some(Token::Ident(word, false)) => ["FROM", "JOIN", "UPDATE", "INTO"].iter().any(|k| k.eq_ignore_ascii_case(word)),
        Some(Token::Symbol(',')) => wants_table(&before),
        _ => false,
    }
}

/// Where `before` ends `JOIN table [AS] [alias] ON`: the index of JOIN.
fn join_on(before: &[Token]) -> Option<usize> {
    let [rest @ .., Token::Ident(on, false)] = before else {
        return None;
    };
    if !on.eq_ignore_ascii_case("ON") {
        return None;
    }
    let join = rest
        .iter()
        .rposition(|token| matches!(token, Token::Ident(word, false) if word.eq_ignore_ascii_case("JOIN")))?;
    // Only the table's name, and its alias, between them.
    let between = &rest[join + 1..];
    let named = !between.is_empty()
        && between.len() <= 5
        && between.iter().all(|token| matches!(token, Token::Ident(..) | Token::Symbol('.')));
    named.then_some(join)
}

/// After `JOIN table ON`: that table and its alias, and the tables before
/// it with theirs.
#[allow(clippy::type_complexity)]
fn joining<'a>(before: &[Token], schema: &'a [SchemaTable]) -> Option<((String, &'a SchemaTable), Vec<(String, &'a SchemaTable)>)> {
    let join = join_on(before)?;
    let ((_, name), _) = table_name(before, join + 1)?;
    let mut tables = referenced_tables(before, schema);
    let (alias, joined) = tables.pop()?;
    // An unknown table leaves the last one before it last.
    if !joined.table.name.eq_ignore_ascii_case(&name) {
        return None;
    }
    let others = tables.into_iter().filter_map(|(alias, table)| Some((alias?, table))).collect();
    Some(((alias?, joined), others))
}

/// Conditions joining `joined` to each of `others`: their foreign keys
/// either way; where none, a column named for the other table (`customer_id`,
/// `order_customer_id`) to its `id`.
fn join_conditions(joined: (String, &SchemaTable), others: &[(String, &SchemaTable)], dialect: Dialect) -> Vec<Suggestion> {
    let (alias, table) = joined;
    let column = |alias: &str, name: &str| format!("{}.{}", ident(alias, dialect), ident(name, dialect));
    let condition = |ours: &[String], other: &str, theirs: &[String], detail: &str| {
        let text = ours
            .iter()
            .zip(theirs)
            .map(|(ours, theirs)| format!("{} = {}", column(&alias, ours), column(other, theirs)))
            .collect::<Vec<_>>()
            .join(" AND ");
        Suggestion {
            label: text.clone(),
            insert: text,
            kind: SuggestionKind::Join,
            detail: Some(detail.into()),
        }
    };
    let mut out: Vec<Suggestion> = Vec::new();
    for (other_alias, other) in others {
        let mut keyed = false;
        for key in table.foreign_keys.iter().filter(|key| same_table(&key.ref_table, &other.table)) {
            out.push(condition(&key.columns, other_alias, &key.ref_columns, "foreign key"));
            keyed = true;
        }
        for key in other.foreign_keys.iter().filter(|key| same_table(&key.ref_table, &table.table)) {
            out.push(condition(&key.ref_columns, other_alias, &key.columns, "foreign key"));
            keyed = true;
        }
        if keyed {
            continue;
        }
        if let (Some(ours), Some(id)) = (pointing_at(table, &other.table.name), id_column(other)) {
            out.push(condition(&[ours], other_alias, &[id], "by name"));
        }
        if let (Some(id), Some(theirs)) = (id_column(table), pointing_at(other, &table.table.name)) {
            out.push(condition(&[id], other_alias, &[theirs], "by name"));
        }
    }
    out.dedup_by(|a, b| a.label == b.label);
    out
}

/// The table a foreign key names is `table`: by name, and by schema where
/// both give one.
fn same_table(named: &TableInfo, table: &TableInfo) -> bool {
    named.name == table.name
        && match (&named.schema, &table.schema) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
}

/// A column of `table` named for `target`: `customer_id`, `customers_id`,
/// `customerId`, or ending `_customer_id`.
fn pointing_at(table: &SchemaTable, target: &str) -> Option<String> {
    let target = target.to_lowercase();
    let one = singular(&target);
    let names = [format!("{one}_id"), format!("{target}_id"), format!("{one}id")];
    let suffix = format!("_{one}_id");
    table
        .columns
        .iter()
        .map(|(name, _)| name)
        .find(|name| {
            let name = name.to_lowercase();
            names.contains(&name) || name.ends_with(&suffix)
        })
        .cloned()
}

/// `table`'s `id` column, as it's spelt.
fn id_column(table: &SchemaTable) -> Option<String> {
    table.columns.iter().map(|(name, _)| name).find(|name| name.eq_ignore_ascii_case("id")).cloned()
}

/// `customers` → `customer`, `categories` → `category`, `boxes` → `box`.
fn singular(name: &str) -> String {
    if let Some(stem) = name.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = name.strip_suffix("xes").or_else(|| name.strip_suffix("sses")) {
        format!("{stem}{}", if name.ends_with("xes") { "x" } else { "ss" })
    } else if name.ends_with('s') && !name.ends_with("ss") {
        name[..name.len() - 1].to_string()
    } else {
        name.to_string()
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
    items: &mut Vec<(Fit, Suggestion)>,
    table: &SchemaTable,
    show_table: bool,
    fits: &impl Fn(&str) -> Option<Fit>,
    write: &impl Fn(&str) -> String,
) {
    for (name, data_type) in &table.columns {
        let Some(fit) = fits(name) else {
            continue;
        };
        let column = Suggestion {
            label: name.clone(),
            insert: write(name),
            kind: SuggestionKind::Column,
            detail: Some(if show_table {
                format!("{} · {data_type}", table.table.name)
            } else {
                data_type.clone()
            }),
        };
        items.push((fit, column));
    }
}

fn table_suggestion(table: &TableInfo, with_schema: bool, write: &impl Fn(&str) -> String) -> Suggestion {
    let name = write(&table.name);
    let insert = match &table.schema {
        Some(schema) if with_schema && schema != "public" => format!("{}.{name}", write(schema)),
        _ => name,
    };
    Suggestion {
        label: table.display_name(),
        insert,
        kind: match table.kind {
            TableKind::Table => SuggestionKind::Table,
            TableKind::View => SuggestionKind::View,
        },
        // The menu has no icons: say what it is.
        detail: Some(match table.kind {
            TableKind::Table => "table".into(),
            TableKind::View => "view".into(),
        }),
    }
}

/// An identifier, quoted only when it has to be.
pub(crate) fn ident(name: &str, dialect: Dialect) -> String {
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

/// Whether `c` opens a quoted name in `dialect`. A backtick does in every
/// SQL, though not all engines take one: typed out of habit it still means a
/// name, and a suggestion puts it right (see [`quoted`]).
pub fn opens_name(c: char, dialect: Dialect) -> bool {
    match c {
        '`' => dialect.is_sql(),
        // Strings in MySQL and BigQuery.
        '"' => dialect.is_sql() && !matches!(dialect, Dialect::Mysql | Dialect::BigQuery),
        '[' => dialect == Dialect::SqlServer,
        _ => false,
    }
}

/// What closes a name or string opened with `quote`.
fn closing(quote: char) -> char {
    if quote == '[' { ']' } else { quote }
}

/// `name` in the quotes that open with `quote`; in the engine's own where it
/// doesn't take those, or where the name holds one.
pub(crate) fn quoted(name: &str, quote: char, dialect: Dialect) -> String {
    let taken = match quote {
        '`' => matches!(dialect, Dialect::Mysql | Dialect::Sqlite | Dialect::ClickHouse | Dialect::BigQuery),
        _ => opens_name(quote, dialect),
    };
    let close = closing(quote);
    if taken && !name.contains([close, '\\']) {
        format!("{quote}{name}{close}")
    } else {
        dialect.quote_ident(name)
    }
}

/// Where the quoted name with the cursor at `offset` ends: after its closing
/// quote, when only the rest of a word comes before it (the editor may have
/// added it, or the cursor is in a name already written); else the cursor.
fn name_end(sql: &str, offset: usize, quote: char) -> usize {
    let rest = &sql[offset..];
    let word = rest.find(|c| !is_ident_char(c)).unwrap_or(rest.len());
    if rest[word..].starts_with(closing(quote)) { offset + word + 1 } else { offset }
}

/// True when the token before the cursor asks for a table name.
pub(crate) fn wants_table(before: &[Token]) -> bool {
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
pub(crate) enum Token {
    /// An identifier or keyword; `true` when it was quoted.
    Ident(String, bool),
    Symbol(char),
    /// A string, number or anything else that doesn't matter here.
    Other,
}

/// Tokens of `sql`, or `None` when it ends inside a string or comment.
pub(crate) fn tokens(sql: &str, dialect: Dialect) -> Option<Vec<Token>> {
    Some(spanned(sql, dialect)?.into_iter().map(|(token, _)| token).collect())
}

/// Tokens of `sql` and the bytes each takes, or `None` when it ends inside
/// a string or comment.
pub(crate) fn spanned(sql: &str, dialect: Dialect) -> Option<Vec<(Token, Range<usize>)>> {
    let Scan { tokens, open } = scan(sql, dialect);
    open.is_none().then_some(tokens)
}

/// What some SQL ends inside of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    /// A quoted name, whose quote is at this byte.
    Name(usize),
    /// A string or a comment.
    Text,
}

struct Scan {
    /// The tokens, and the bytes each takes, up to what's open.
    tokens: Vec<(Token, Range<usize>)>,
    open: Option<Open>,
}

fn scan(sql: &str, dialect: Dialect) -> Scan {
    let mut out = Vec::new();
    let mut open = None;
    let mut chars = sql.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '-' if sql[i..].starts_with("--") => {
                if !sql[i..].contains('\n') {
                    open = Some(Open::Text);
                    break;
                }
                while chars.next_if(|(_, c)| *c != '\n').is_some() {}
            }
            '#' if dialect == Dialect::Mysql => {
                if !sql[i..].contains('\n') {
                    open = Some(Open::Text);
                    break;
                }
                while chars.next_if(|(_, c)| *c != '\n').is_some() {}
            }
            '/' if sql[i..].starts_with("/*") => {
                let Some(length) = sql[i + 2..].find("*/") else {
                    open = Some(Open::Text);
                    break;
                };
                let end = length + i + 4;
                while chars.next_if(|(j, _)| *j < end).is_some() {}
            }
            c if matches!(c, '\'' | '"' | '`') || opens_name(c, dialect) => {
                let is_name = opens_name(c, dialect);
                let close = closing(c);
                let backslash = dialect == Dialect::Mysql && c != '`';
                let mut text = String::new();
                let mut closed = None;
                while let Some((j, d)) = chars.next() {
                    if backslash && d == '\\' {
                        chars.next();
                    } else if d == close {
                        if chars.next_if(|(_, e)| *e == close).is_some() {
                            text.push(close);
                        } else {
                            closed = Some(j + 1);
                            break;
                        }
                    } else {
                        text.push(d);
                    }
                }
                let Some(end) = closed else {
                    open = Some(if is_name { Open::Name(i) } else { Open::Text });
                    break;
                };
                out.push((if is_name { Token::Ident(text, true) } else { Token::Other }, i..end));
            }
            c if is_ident_char(c) => {
                let mut end = i + c.len_utf8();
                while let Some((j, d)) = chars.next_if(|(_, d)| is_ident_char(*d)) {
                    end = j + d.len_utf8();
                }
                let word = &sql[i..end];
                let token = if c.is_ascii_digit() {
                    Token::Other
                } else {
                    Token::Ident(word.to_string(), false)
                };
                out.push((token, i..end));
            }
            c => out.push((Token::Symbol(c), i..i + c.len_utf8())),
        }
    }
    Scan { tokens: out, open }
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
            foreign_keys: vec![],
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
    fn names_match_by_their_start_then_a_word_in_them_then_anywhere() {
        assert_eq!(fit("customers", "Cust"), Some((Fit::Prefix, 0..4)));
        assert_eq!(fit("order_customer_id", "cust"), Some((Fit::Word, 6..10)));
        assert_eq!(fit("orderCustomerId", "cust"), Some((Fit::Word, 5..9)));
        assert_eq!(fit("Order Items", "it"), Some((Fit::Word, 6..8)));
        assert_eq!(fit("customers", "stom"), Some((Fit::Inside, 2..6)));
        // One letter matches only a start.
        assert_eq!(fit("customers", "s"), None);
        assert_eq!(fit("id", "idx"), None);

        // The start first, then a word in it.
        assert_eq!(labels("SELECT o.i| FROM orders o"), vec!["id", "customer_id"]);
        assert_eq!(labels("SELECT o.at| FROM orders o"), vec!["created_at"]);
        assert_eq!(labels("SELECT * FROM it|"), vec!["Order Items"]);
        assert_eq!(labels("SELECT * FROM ers|"), vec!["customers", "orders"]);
        // Keywords only by their start.
        assert!(!labels("SELECT * FROM orders WHERE lec|").iter().any(|label| label == "SELECT"));
    }

    #[test]
    fn tables_and_views_say_which_they_are() {
        let sql = "SELECT * FROM cu";
        let items = complete(&mut Statements::default(), sql, sql.len(), &schema(), Dialect::Postgres).items;
        assert_eq!(items[0].detail.as_deref(), Some("table"));
    }

    #[test]
    fn after_join_on_the_ways_the_tables_join() {
        let mut schema = schema();
        // orders.customer_id → customers.id, declared.
        schema[1].foreign_keys.push(ForeignKey {
            name: "fk".into(),
            columns: vec!["customer_id".into()],
            ref_table: TableInfo::new("customers"),
            ref_columns: vec!["id".into()],
            on_update: None,
            on_delete: None,
            ..Default::default()
        });
        let at = |sql_with_cursor: &str| {
            let offset = sql_with_cursor.find('|').unwrap();
            let sql = sql_with_cursor.replace('|', "");
            complete(&mut Statements::default(), &sql, offset, &schema, Dialect::Postgres).items
        };
        let items = at("SELECT * FROM orders o JOIN customers c ON |");
        assert_eq!(items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(), ["c.id = o.customer_id"]);
        assert_eq!((items[0].kind, items[0].detail.as_deref()), (SuggestionKind::Join, Some("foreign key")));
        // Without aliases, by the tables' names; the other way, too.
        let items = at("SELECT * FROM customers JOIN orders ON |");
        assert_eq!(items[0].label, "orders.customer_id = customers.id");
        // No key: by name, order_id to orders.id.
        let items = at("SELECT * FROM orders o JOIN \"Order Items\" AS oi ON |");
        assert_eq!((items[0].label.as_str(), items[0].detail.as_deref()), ("oi.order_id = o.id", Some("by name")));
        // Typing narrows them, and columns follow.
        let labels: Vec<String> = at("SELECT * FROM orders o JOIN customers c ON cu|").into_iter().map(|i| i.label).collect();
        assert_eq!(&labels[..2], ["customer_id", "customers"]);
        assert!(labels.contains(&"c.id = o.customer_id".to_string()), "{labels:?}");
        assert_eq!(singular("categories"), "category");
        assert_eq!(singular("boxes"), "box");
    }

    #[test]
    fn asked_for_with_nothing_typed_the_statements_columns_then_tables() {
        let sql = "SELECT * FROM orders WHERE ";
        let items = complete_invoked(&mut Statements::default(), sql, sql.len(), &schema(), Dialect::Postgres).items;
        let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, ["id", "customer_id", "total", "created_at", "customers", "orders", "Order Items"]);
        assert!(complete(&mut Statements::default(), sql, sql.len(), &schema(), Dialect::Postgres).items.is_empty());
    }

    #[test]
    fn a_space_after_from_or_join_asks_for_a_table() {
        let at = |sql: &str| opens_on_space(sql, sql.len(), Dialect::Postgres);
        assert!(at("SELECT * FROM orders o JOIN customers c ON "));
        assert!(!at("SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id AND x ON "));
        assert!(at("SELECT * FROM "));
        assert!(at("select * from orders o left join "));
        assert!(at("SELECT * FROM a, "));
        assert!(at("SELECT 1; DELETE FROM "));
        assert!(!at("SELECT "));
        assert!(!at("SELECT a, "));
        assert!(!at("CREATE TABLE "));
        assert!(!at("SELECT 'FROM "));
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

    /// The labels offered with the cursor at `|`, and the script after the
    /// first is chosen.
    fn choose(sql_with_cursor: &str, dialect: Dialect) -> (Vec<String>, String) {
        let offset = sql_with_cursor.find('|').unwrap();
        let mut sql = sql_with_cursor.replace('|', "");
        let found = complete(&mut Statements::default(), &sql, offset, &schema(), dialect);
        if let Some(first) = found.items.first() {
            sql.replace_range(found.replace, &first.insert);
        }
        (found.items.into_iter().map(|item| item.label).collect(), sql)
    }

    #[test]
    fn a_quote_asks_for_a_name_and_the_name_comes_quoted() {
        let mysql = |sql: &str| choose(sql, Dialect::Mysql);
        // Tables, from the quote on.
        assert_eq!(mysql("SELECT * FROM `|").0, ["customers", "orders", "Order Items"]);
        assert_eq!(mysql("SELECT * FROM `cu|"), (vec!["customers".into()], "SELECT * FROM `customers`".into()));
        assert_eq!(mysql("SELECT * FROM customers c JOIN `o|").0, ["orders", "Order Items"]);
        // A space is part of the name.
        assert_eq!(mysql("SELECT * FROM `Order I|").1, "SELECT * FROM `Order Items`");
        // Columns: selected, compared, and after a qualifier.
        assert_eq!(mysql("SELECT `| FROM orders").0[..4], ["id", "customer_id", "total", "created_at"]);
        assert_eq!(mysql("SELECT `to| FROM orders").1, "SELECT `total` FROM orders");
        assert_eq!(mysql("SELECT `id`, `to| FROM `orders`").1, "SELECT `id`, `total` FROM `orders`");
        assert_eq!(mysql("SELECT * FROM `orders` WHERE `to|").1, "SELECT * FROM `orders` WHERE `total`");
        assert_eq!(mysql("SELECT o.`to| FROM `orders` o").1, "SELECT o.`total` FROM `orders` o");
        assert_eq!(mysql("SELECT `orders`.`to| FROM `orders`").1, "SELECT `orders`.`total` FROM `orders`");
        assert_eq!(mysql("SELECT * FROM orders o JOIN customers c ON `|").0[0], "id");
        // No keywords, which would come unquoted.
        assert!(mysql("SELECT * FROM orders WHERE `sel|").0.is_empty());
        // A new name is made up after AS, and a closed one is done.
        assert!(mysql("SELECT total AS `| FROM orders").0.is_empty());
        assert!(mysql("SELECT * FROM `orders`|").0.is_empty());
    }

    #[test]
    fn a_quoted_name_is_replaced_with_its_closing_quote() {
        let sqlite = |sql: &str| choose(sql, Dialect::Sqlite).1;
        // One the editor added, and a name already written.
        assert_eq!(sqlite("SELECT * FROM \"|\""), "SELECT * FROM \"customers\"");
        assert_eq!(sqlite("SELECT * FROM \"cu|\" WHERE 1"), "SELECT * FROM \"customers\" WHERE 1");
        assert_eq!(sqlite("SELECT * FROM `cu|st` c"), "SELECT * FROM `customers` c");
        // Not another name's quote.
        assert_eq!(sqlite("SELECT `cou|, `name` FROM `customers`"), "SELECT `country`, `name` FROM `customers`");
        // The statements after it stay out of it.
        assert_eq!(
            sqlite("SELECT `to| FROM orders; SELECT `name` FROM customers"),
            "SELECT `total` FROM orders; SELECT `name` FROM customers"
        );
        assert_eq!(choose("SELECT `co| ; SELECT * FROM `customers`", Dialect::Sqlite).0, Vec::<String>::new());
    }

    #[test]
    fn names_come_in_the_quotes_the_engine_takes() {
        // Postgres has no backticks.
        assert_eq!(choose("SELECT * FROM `cu|", Dialect::Postgres).1, "SELECT * FROM \"customers\"");
        assert_eq!(choose("SELECT * FROM \"cu|\"", Dialect::Postgres).1, "SELECT * FROM \"customers\"");
        assert_eq!(choose("SELECT * FROM [cu|]", Dialect::SqlServer).1, "SELECT * FROM [customers]");
        assert_eq!(choose("SELECT [to| FROM [orders]", Dialect::SqlServer).1, "SELECT [total] FROM [orders]");
        // Strings: MySQL's double quotes, and an array's bracket is neither.
        assert!(choose("SELECT * FROM \"cu|", Dialect::Mysql).0.is_empty());
        assert!(choose("SELECT a[|", Dialect::Postgres).0.is_empty());
        // One in the name is escaped as the engine does.
        assert_eq!(quoted("a`b", '`', Dialect::Mysql), "`a``b`");
        assert_eq!(quoted("a]b", '[', Dialect::SqlServer), "[a]]b]");
        assert_eq!(quoted("a`b", '"', Dialect::Sqlite), "\"a`b\"");
        // What's typed leaves the quote out, for the menu to mark.
        let sql = "SELECT * FROM `cu";
        let found = complete(&mut Statements::default(), sql, sql.len(), &schema(), Dialect::Mysql);
        assert_eq!((found.replace, found.typed), (14..17, 15..17));
        // A quote left open on a line above opens no name here.
        assert!(choose("SELECT `\nFROM cu|", Dialect::Mysql).0.is_empty());
        assert!(opens_on_space("SELECT * FROM `Order ", 21, Dialect::Mysql));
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
