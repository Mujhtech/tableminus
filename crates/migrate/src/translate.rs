//! MySQL's SQL as PostgreSQL's, as far as it safely goes: a view's query,
//! and the bodies of functions, procedures and triggers as PL/pgSQL.
//!
//! Names take the case their tables were made with, the database's name
//! becomes the target schema's, and the functions, operators and
//! statements that differ are rewritten. What has no translation is
//! listed as a problem: such an object is left for a person, with the
//! draft, rather than made wrong.

use std::collections::{HashMap, HashSet};

use crate::{
    mysql::{Routine, Trigger},
    types::{bounded_name, pg_literal, pg_type, qualified, quote_pg},
};

/// An object translated: the statements that make it in PostgreSQL, and
/// what couldn't be translated (when not empty, it isn't made).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Translated {
    pub statements: Vec<String>,
    pub problems: Vec<String>,
}

/// What the names in MySQL's SQL refer to.
pub struct Names {
    database: String,
    schema: String,
    /// Tables' and columns' names, lower case, to their own case.
    known: HashMap<String, String>,
}

impl Names {
    /// `names` are the tables' and columns' names, as made in `schema`.
    pub fn new(database: &str, schema: &str, names: impl IntoIterator<Item = String>) -> Self {
        let mut known = HashMap::new();
        for name in names {
            known.entry(name.to_lowercase()).or_insert(name);
        }
        Self { database: database.to_string(), schema: schema.to_string(), known }
    }
}

/// A view's query as `CREATE OR REPLACE VIEW`.
pub fn view(names: &Names, name: &str, definition: &str) -> Translated {
    let mut t = Translator::new(names);
    let query = t.expression(&tokens(definition));
    Translated {
        statements: vec![format!("CREATE OR REPLACE VIEW {} AS\n{}", qualified(&names.schema, name), query.trim())],
        problems: t.problems(),
    }
}

/// A generated column's expression, or an expression default, as one
/// expression in PostgreSQL's SQL.
pub fn column_expression(names: &Names, expression: &str) -> Translated {
    let mut t = Translator::new(names);
    let translated = t.expression(&tokens(expression));
    Translated { statements: vec![translated.trim().to_string()], problems: t.problems() }
}

/// A function or procedure in PL/pgSQL.
pub fn routine(names: &Names, routine: &Routine) -> Translated {
    let mut t = Translator::new(names);
    let mut params = Vec::new();
    for p in &routine.params {
        t.locals.insert(p.name.to_lowercase());
        let mode = if routine.procedure && !p.mode.eq_ignore_ascii_case("IN") { format!("{} ", p.mode.to_uppercase()) } else { String::new() };
        let pg = t.data_type(&p.data_type);
        params.push(format!("{mode}{} {pg}", local_name(&p.name)));
    }
    let body = t.body(&routine.body);
    let name = qualified(&names.schema, &routine.name);
    let head = if routine.procedure {
        format!("CREATE OR REPLACE PROCEDURE {name}({})", params.join(", "))
    } else {
        let returns = t.data_type(&routine.returns);
        format!("CREATE OR REPLACE FUNCTION {name}({}) RETURNS {returns}", params.join(", "))
    };
    // Its names as in MySQL's database: the target schema's, whoever calls.
    let path = quote_pg(&names.schema);
    Translated {
        statements: vec![format!("{head}\nLANGUAGE plpgsql SET search_path = {path} AS $body$\n{}$body$", body.block(None))],
        problems: t.problems(),
    }
}

/// A trigger: its function, then the trigger calling it.
pub fn trigger(names: &Names, trigger: &Trigger) -> Translated {
    let mut t = Translator::new(names);
    let body = t.body(&trigger.body);
    let timing = trigger.timing.to_uppercase();
    let event = trigger.event.to_uppercase();
    let returns = match (timing.as_str(), event.as_str()) {
        ("BEFORE", "DELETE") => "OLD",
        ("BEFORE", _) => "NEW",
        _ => "NULL",
    };
    let function = qualified(
        &names.schema,
        &bounded_name(&format!("{}_trigger", trigger.name), &format!("{}\0trigger", trigger.name)),
    );
    let table = qualified(&names.schema, &trigger.table);
    let quoted = quote_pg(&trigger.name);
    Translated {
        statements: vec![
            format!(
                "CREATE OR REPLACE FUNCTION {function}() RETURNS trigger\nLANGUAGE plpgsql SET search_path = {} AS $body$\n{}$body$",
                quote_pg(&names.schema),
                body.block(Some(returns))
            ),
            format!("DROP TRIGGER IF EXISTS {quoted} ON {table}"),
            format!("CREATE TRIGGER {quoted} {timing} {event} ON {table} FOR EACH ROW EXECUTE FUNCTION {function}()"),
        ],
        problems: t.problems(),
    }
}

/// A parameter's or variable's name: bare when it can be (folding to lower
/// case, as its bare uses in the body do).
fn local_name(name: &str) -> String {
    if is_bare(name) && !RESERVED.contains(&name.to_lowercase().as_str()) { name.to_string() } else { quote_pg(name) }
}

fn is_bare(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Already lower case and needing no quotes.
fn is_plain(name: &str) -> bool {
    is_bare(name) && name.chars().all(|c| !c.is_ascii_uppercase()) && !RESERVED.contains(&name)
}

/// Keywords a parenthesis can follow without making them a call.
const NOT_CALLS: &[&str] = &[
    "ALL", "AND", "ANY", "AS", "BETWEEN", "BY", "CASE", "DISTINCT", "ELSE", "END", "EXISTS", "FROM", "HAVING", "IN",
    "INTERVAL", "INTO", "IS", "JOIN", "LIKE", "NOT", "ON", "OR", "OVER", "RETURN", "SELECT", "SET", "THEN", "UNION",
    "USING", "VALUES", "WHEN", "WHERE", "WITH",
];

/// Words never taken for a table's or column's name when bare.
const RESERVED: &[&str] = &[
    "all", "and", "any", "as", "asc", "begin", "between", "by", "call", "case", "cast", "check", "close", "collate", "constraint",
    "create", "cross", "current_date", "current_time", "current_timestamp", "declare", "default", "delete", "desc", "distinct",
    "do", "else", "elseif", "end", "exists", "exit", "false", "fetch", "for", "from", "full", "group", "having", "if", "in",
    "inner", "insert", "interval", "into", "is", "iterate", "join", "leave", "left", "like", "limit", "loop", "natural", "new",
    "not", "null", "offset", "old", "on", "open", "or", "order", "outer", "repeat", "return", "returns", "right", "select",
    "set", "signal", "table", "then", "true", "union", "until", "update", "using", "values", "when", "where", "while", "with",
];

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Space(String),
    Word(String),
    /// A `quoted` name.
    Name(String),
    /// A string, its escapes undone.
    Text(String),
    /// `X'…'`: its hex digits.
    Hex(String),
    Number(String),
    /// `@name` or `@@name`.
    Var(String),
    Punct(String),
}

impl Tok {
    fn is_word(&self, word: &str) -> bool {
        matches!(self, Tok::Word(w) if w.eq_ignore_ascii_case(word))
    }

    fn is_punct(&self, p: &str) -> bool {
        matches!(self, Tok::Punct(q) if q == p)
    }
}

/// MySQL's SQL in tokens: comments dropped, but a versioned comment's
/// contents (`/*!50001 … */`) kept, as MySQL runs them.
fn tokens(sql: &str) -> Vec<Tok> {
    let chars: Vec<char> = sql.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let mut out = Vec::new();
    let (mut i, mut versioned) = (0, 0);
    while let Some(c) = at(i) {
        let next = at(i + 1);
        let start = i;
        if c.is_whitespace() {
            while at(i).is_some_and(char::is_whitespace) {
                i += 1;
            }
            out.push(Tok::Space(chars[start..i].iter().collect()));
        } else if c == '#' || (c == '-' && next == Some('-') && at(i + 2).is_none_or(char::is_whitespace)) {
            while at(i).is_some_and(|c| c != '\n') {
                i += 1;
            }
            out.push(Tok::Space(" ".into()));
        } else if c == '/' && next == Some('*') && at(i + 2) == Some('!') {
            i += 3;
            while at(i).is_some_and(|c| c.is_ascii_digit()) {
                i += 1;
            }
            versioned += 1;
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(at(i) == Some('*') && at(i + 1) == Some('/')) {
                i += 1;
            }
            i += 2;
            out.push(Tok::Space(" ".into()));
        } else if c == '*' && next == Some('/') && versioned > 0 {
            versioned -= 1;
            i += 2;
        } else if c == '\'' || c == '"' {
            let mut text = String::new();
            i += 1;
            while let Some(d) = at(i) {
                if d == '\\' {
                    match at(i + 1) {
                        Some('n') => text.push('\n'),
                        Some('t') => text.push('\t'),
                        Some('r') => text.push('\r'),
                        Some('b') => text.push('\u{8}'),
                        Some('Z') => text.push('\u{1a}'),
                        Some('0') => text.push('\0'),
                        // Kept for LIKE, as MySQL keeps them.
                        Some(e @ ('%' | '_')) => {
                            text.push('\\');
                            text.push(e);
                        }
                        Some(e) => text.push(e),
                        None => {}
                    }
                    i += 2;
                } else if d == c && at(i + 1) == Some(c) {
                    text.push(c);
                    i += 2;
                } else if d == c {
                    i += 1;
                    break;
                } else {
                    text.push(d);
                    i += 1;
                }
            }
            out.push(Tok::Text(text));
        } else if c == '`' {
            let mut name = String::new();
            i += 1;
            while let Some(d) = at(i) {
                if d == '`' && at(i + 1) == Some('`') {
                    name.push('`');
                    i += 2;
                } else if d == '`' {
                    i += 1;
                    break;
                } else {
                    name.push(d);
                    i += 1;
                }
            }
            out.push(Tok::Name(name));
        } else if matches!(c, 'x' | 'X') && next == Some('\'') {
            i += 2;
            while at(i).is_some_and(|d| d != '\'') {
                i += 1;
            }
            out.push(Tok::Hex(chars[start + 2..i].iter().collect()));
            i += 1;
        } else if matches!(c, 'b' | 'B') && next == Some('\'') {
            i += 2;
            while at(i).is_some_and(|d| d != '\'') {
                i += 1;
            }
            i += 1;
            out.push(Tok::Number(format!("B'{}'", chars[start + 2..i - 1].iter().collect::<String>())));
        } else if matches!(c, 'n' | 'N') && next == Some('\'') {
            // N'…': a string like any other.
            i += 1;
        } else if c.is_ascii_digit() || (c == '.' && next.is_some_and(|d| d.is_ascii_digit())) {
            while at(i).is_some_and(|d| d.is_ascii_alphanumeric() || d == '.')
                || (at(i).is_some_and(|d| d == '+' || d == '-') && matches!(at(i - 1), Some('e' | 'E')))
            {
                i += 1;
            }
            out.push(Tok::Number(chars[start..i].iter().collect()));
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            while at(i).is_some_and(|d| d.is_alphanumeric() || d == '_' || d == '$') {
                i += 1;
            }
            // `_utf8mb4'…'`: the character set goes; the string stays.
            if c == '_' && at(i) == Some('\'') {
                continue;
            }
            out.push(Tok::Word(chars[start..i].iter().collect()));
        } else if c == '@' {
            i += 1;
            if at(i) == Some('@') {
                i += 1;
            }
            while at(i).is_some_and(|d| d.is_alphanumeric() || d == '_' || d == '$' || d == '.') {
                i += 1;
            }
            out.push(Tok::Var(chars[start..i].iter().collect()));
        } else {
            let rest: String = chars[i..(i + 3).min(chars.len())].iter().collect();
            let len = ["<=>", "->>"]
                .iter()
                .find(|p| rest.starts_with(**p))
                .map(|_| 3)
                .or_else(|| ["<>", "!=", "<=", ">=", ":=", "||", "&&", "->", "<<", ">>"].iter().find(|p| rest.starts_with(**p)).map(|_| 2))
                .unwrap_or(1);
            out.push(Tok::Punct(chars[i..i + len].iter().collect()));
            i += len;
        }
    }
    out
}

/// The index of the `)` closing the `(` at `open`.
fn closing(toks: &[Tok], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, tok) in toks.iter().enumerate().skip(open) {
        if tok.is_punct("(") {
            depth += 1;
        } else if tok.is_punct(")") {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// The next token that isn't space, from `i`.
fn next_solid(toks: &[Tok], i: usize) -> Option<usize> {
    (i..toks.len()).find(|&j| !matches!(toks[j], Tok::Space(_)))
}

/// `toks` split at the commas outside parentheses.
fn split_commas(toks: &[Tok]) -> Vec<&[Tok]> {
    let (mut parts, mut depth, mut start) = (Vec::new(), 0, 0);
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            Tok::Punct(p) if p == "(" => depth += 1,
            Tok::Punct(p) if p == ")" => depth -= 1,
            Tok::Punct(p) if p == "," && depth == 0 => {
                parts.push(&toks[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < toks.len() || !parts.is_empty() {
        parts.push(&toks[start..]);
    }
    parts
}

/// The first word `word` outside parentheses.
fn find_word(toks: &[Tok], word: &str) -> Option<usize> {
    let mut depth = 0;
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            Tok::Punct(p) if p == "(" => depth += 1,
            Tok::Punct(p) if p == ")" => depth -= 1,
            t if depth == 0 && t.is_word(word) => return Some(i),
            _ => {}
        }
    }
    None
}

fn trimmed(toks: &[Tok]) -> &[Tok] {
    let start = toks.iter().position(|t| !matches!(t, Tok::Space(_))).unwrap_or(toks.len());
    let end = toks.iter().rposition(|t| !matches!(t, Tok::Space(_))).map_or(start, |e| e + 1);
    &toks[start..end]
}

/// A body in PL/pgSQL: its variables, and its statements.
struct Body {
    declarations: Vec<String>,
    statements: String,
}

impl Body {
    /// As a block, `RETURN returns` last when given.
    fn block(&self, returns: Option<&str>) -> String {
        let mut out = String::new();
        if !self.declarations.is_empty() {
            out.push_str("DECLARE\n");
            for d in &self.declarations {
                out.push_str(&format!("  {d};\n"));
            }
        }
        out.push_str("BEGIN\n");
        // The first line lost its indent to the trim: the others lose as
        // much as they share.
        let lines: Vec<&str> = self.statements.trim().lines().collect();
        let indent = |line: &str| line.len() - line.trim_start().len();
        let shared = lines.iter().skip(1).filter(|l| !l.trim().is_empty()).map(|l| indent(l)).min().unwrap_or(0);
        for (ix, line) in lines.iter().enumerate() {
            let line = if ix == 0 { line } else { &line[shared.min(indent(line))..] };
            out.push_str(&format!("  {}\n", line.trim_end()));
        }
        if let Some(value) = returns {
            out.push_str(&format!("  RETURN {value};\n"));
        }
        out.push_str("END\n");
        out
    }
}

struct Translator<'a> {
    names: &'a Names,
    /// Parameters and variables, lower case: never a column's name.
    locals: HashSet<String>,
    problems: Vec<String>,
}

impl<'a> Translator<'a> {
    fn new(names: &'a Names) -> Self {
        Self { names, locals: HashSet::new(), problems: Vec::new() }
    }

    fn problem(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.problems.contains(&text) {
            self.problems.push(text);
        }
    }

    fn problems(&self) -> Vec<String> {
        self.problems.clone()
    }

    /// A name: a table's or column's in its own case; the database's,
    /// before a dot, the target schema's.
    fn name(&self, name: &str, quoted: bool, qualifies: bool) -> String {
        if qualifies && name.eq_ignore_ascii_case(&self.names.database) {
            return quote_pg(&self.names.schema);
        }
        let lower = name.to_lowercase();
        if !quoted && (self.locals.contains(&lower) || RESERVED.contains(&lower.as_str())) {
            return name.to_string();
        }
        match self.names.known.get(&lower) {
            Some(exact) if quoted || !is_plain(exact) => quote_pg(exact),
            Some(_) => name.to_string(),
            None if quoted => quote_pg(name),
            None => name.to_string(),
        }
    }

    /// A MySQL type, as a variable's, parameter's or result's.
    fn data_type(&mut self, mysql: &str) -> String {
        let lower = mysql.trim().to_lowercase();
        let plain = lower
            .split(" charset ")
            .next()
            .unwrap_or_default()
            .split(" character set ")
            .next()
            .unwrap_or_default()
            .split(" collate ")
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        let plain = match plain.as_str() {
            "int" | "integer" | "signed" | "signed integer" => "int".to_string(),
            "bool" | "boolean" => "tinyint(1)".to_string(),
            "char" => "char(1)".to_string(),
            other => other.replace("integer", "int"),
        };
        if plain.starts_with("enum(") || plain.starts_with("set(") {
            self.problem(format!("the type {plain}: make it an enum type, or TEXT"));
            return "TEXT".into();
        }
        pg_type(&plain, "", false, true).unwrap_or_else(|err| {
            self.problem(err);
            "TEXT".into()
        })
    }

    /// A CAST's or CONVERT's type.
    fn cast_type(&mut self, toks: &[Tok]) -> String {
        let text: String = toks.iter().map(raw).collect::<String>().trim().to_lowercase();
        let text = text.split(" charset").next().unwrap_or_default().split(" character set").next().unwrap_or_default().trim();
        match text {
            "signed" | "signed integer" | "signed int" | "unsigned" | "unsigned integer" | "unsigned int" => "BIGINT".into(),
            "char" | "nchar" => "TEXT".into(),
            t if t.starts_with("char(") || t.starts_with("nchar(") => format!("VARCHAR({}", t.split('(').nth(1).unwrap_or(")")),
            t if t.starts_with("binary") => "BYTEA".into(),
            "double" | "real" => "DOUBLE PRECISION".into(),
            "float" => "REAL".into(),
            t => self.data_type(t),
        }
    }

    /// An expression, a query, or a statement that isn't procedural.
    fn expression(&mut self, toks: &[Tok]) -> String {
        let mut out = String::new();
        let mut i = 0;
        while i < toks.len() {
            let solid = next_solid(toks, i + 1);
            let follows = |p: &str| solid.is_some_and(|j| toks[j].is_punct(p));
            match &toks[i] {
                Tok::Space(s) => out.push_str(s),
                Tok::Word(w) if follows("(") && !NOT_CALLS.contains(&w.to_uppercase().as_str()) => {
                    let open = solid.unwrap();
                    let Some(close) = closing(toks, open) else {
                        out.push_str(w);
                        i += 1;
                        continue;
                    };
                    out.push_str(&self.call(w, &toks[open + 1..close]));
                    i = close + 1;
                    continue;
                }
                Tok::Word(w) => {
                    let upper = w.to_uppercase();
                    match upper.as_str() {
                        "INTERVAL" => {
                            let (text, end) = self.interval(toks, i + 1);
                            out.push_str(&text);
                            i = end;
                            continue;
                        }
                        "NOT" if solid.is_some_and(|j| toks[j].is_word("REGEXP") || toks[j].is_word("RLIKE")) => {
                            out.push_str("!~*");
                            i = solid.unwrap() + 1;
                            continue;
                        }
                        "REGEXP" | "RLIKE" => out.push_str("~*"),
                        "DIV" => {
                            self.problem("integer division (DIV)");
                            out.push('/');
                        }
                        "XOR" => {
                            self.problem("XOR");
                            out.push_str(w);
                        }
                        "STRAIGHT_JOIN" => out.push_str("JOIN"),
                        "SQL_CALC_FOUND_ROWS" => self.problem("SQL_CALC_FOUND_ROWS"),
                        "SQL_NO_CACHE" | "SQL_CACHE" | "HIGH_PRIORITY" | "SQL_SMALL_RESULT" | "SQL_BIG_RESULT" => {}
                        // Collations go: PostgreSQL's columns keep their own.
                        "COLLATE" => {
                            i = solid.map_or(toks.len(), |j| j + 1);
                            continue;
                        }
                        "ROLLUP" => {
                            self.problem("WITH ROLLUP");
                            out.push_str(w);
                        }
                        "LIMIT" => {
                            // LIMIT offset, count.
                            let parts: Vec<usize> = (i + 1..toks.len()).filter(|&j| !matches!(toks[j], Tok::Space(_))).take(3).collect();
                            if let [a, comma, b] = parts[..]
                                && matches!(toks[a], Tok::Number(_) | Tok::Word(_))
                                && toks[comma].is_punct(",")
                                && matches!(toks[b], Tok::Number(_) | Tok::Word(_))
                            {
                                out.push_str(&format!("LIMIT {} OFFSET {}", raw(&toks[b]), raw(&toks[a])));
                                i = b + 1;
                                continue;
                            }
                            out.push_str(w);
                        }
                        _ => out.push_str(&self.name(w, false, follows("."))),
                    }
                }
                Tok::Name(n) => out.push_str(&self.name(n, true, follows("."))),
                Tok::Text(t) => out.push_str(&pg_literal(t)),
                Tok::Hex(h) => out.push_str(&format!("'\\x{h}'::bytea")),
                Tok::Number(n) => {
                    if n.starts_with("0x") || n.starts_with("0X") {
                        out.push_str(&format!("'\\x{}'::bytea", &n[2..]));
                    } else {
                        out.push_str(n);
                    }
                }
                Tok::Var(v) => {
                    self.problem(format!("the variable {v} (MySQL's session variables have no counterpart)"));
                    out.push_str(v);
                }
                Tok::Punct(p) => match p.as_str() {
                    "<=>" => out.push_str(" IS NOT DISTINCT FROM "),
                    // MySQL divides as decimals; PostgreSQL's integers
                    // truncate. Times 1.0 first (same precedence, from the
                    // left) makes the left side a decimal.
                    "/" => out.push_str("* 1.0 /"),
                    "&&" => out.push_str(" AND "),
                    "||" => out.push_str(" OR "),
                    "!" => out.push_str("NOT "),
                    ":=" => {
                        self.problem("assignment inside a query (:=)");
                        out.push_str(p);
                    }
                    "->" | "->>" => {
                        self.problem(format!("the JSON operator {p}: use JSON_EXTRACT"));
                        out.push_str(p);
                    }
                    _ => out.push_str(p),
                },
            }
            i += 1;
        }
        out
    }

    /// `INTERVAL n UNIT` from `i`: the text, and where it ends.
    fn interval(&mut self, toks: &[Tok], i: usize) -> (String, usize) {
        let Some(value) = next_solid(toks, i) else { return ("INTERVAL".into(), i) };
        let (amount, after) = if toks[value].is_punct("(") {
            let close = closing(toks, value).unwrap_or(toks.len() - 1);
            (format!("({})", self.expression(&toks[value + 1..close])), close + 1)
        } else if let Tok::Text(t) = &toks[value] {
            (t.clone(), value + 1)
        } else {
            (self.expression(&toks[value..value + 1]), value + 1)
        };
        let Some(unit_at) = next_solid(toks, after) else { return (format!("INTERVAL {amount}"), after) };
        let unit = raw(&toks[unit_at]).to_lowercase();
        let unit = match unit.as_str() {
            "quarter" => "3 month",
            "microsecond" | "second" | "minute" | "hour" | "day" | "week" | "month" | "year" => unit.as_str(),
            _ => {
                self.problem(format!("INTERVAL … {}", unit.to_uppercase()));
                "day"
            }
        };
        let text = match amount.parse::<f64>() {
            Ok(_) => format!("INTERVAL '{amount} {unit}'"),
            Err(_) => format!("({amount} * INTERVAL '1 {unit}')"),
        };
        (text, unit_at + 1)
    }

    /// A call of `name` with the tokens between its parentheses.
    fn call(&mut self, name: &str, inner: &[Tok]) -> String {
        let upper = name.to_uppercase();
        let args: Vec<&[Tok]> = split_commas(inner).into_iter().map(trimmed).collect();
        let n = if trimmed(inner).is_empty() { 0 } else { args.len() };
        let a = |ix: usize, this: &mut Self| this.expression(args[ix]);
        let text = |toks: &[Tok]| match trimmed(toks) {
            [Tok::Text(t)] => Some(t.clone()),
            _ => None,
        };
        match (upper.as_str(), n) {
            ("IFNULL", 2) => format!("COALESCE({}, {})", a(0, self), a(1, self)),
            ("IF", 3) => format!("(CASE WHEN {} THEN {} ELSE {} END)", a(0, self), a(1, self), a(2, self)),
            ("ISNULL", 1) => format!("({} IS NULL)", a(0, self)),
            ("NOW" | "SYSDATE" | "CURRENT_TIMESTAMP" | "LOCALTIMESTAMP" | "LOCALTIME", 0) => "LOCALTIMESTAMP".into(),
            ("NOW" | "SYSDATE" | "CURRENT_TIMESTAMP", 1) => format!("LOCALTIMESTAMP({})", a(0, self)),
            ("CURDATE" | "CURRENT_DATE", 0) => "CURRENT_DATE".into(),
            ("CURTIME" | "CURRENT_TIME", 0) => "LOCALTIME".into(),
            ("UTC_TIMESTAMP", 0) => "(now() AT TIME ZONE 'UTC')".into(),
            ("UTC_DATE", 0) => "(now() AT TIME ZONE 'UTC')::date".into(),
            ("UNIX_TIMESTAMP", 0) => "extract(epoch FROM now())::bigint".into(),
            ("UNIX_TIMESTAMP", 1) => format!("extract(epoch FROM {})::bigint", a(0, self)),
            ("FROM_UNIXTIME", 1) => format!("to_timestamp({})::timestamp", a(0, self)),
            ("RAND", 0) => "random()".into(),
            ("LCASE", 1) => format!("lower({})", a(0, self)),
            ("UCASE", 1) => format!("upper({})", a(0, self)),
            ("LENGTH", 1) => format!("octet_length({})", a(0, self)),
            ("LOCATE", 2) => format!("strpos({}, {})", a(1, self), a(0, self)),
            ("INSTR", 2) => format!("strpos({}, {})", a(0, self), a(1, self)),
            ("MID", 3) => format!("substr({}, {}, {})", a(0, self), a(1, self), a(2, self)),
            ("SPACE", 1) => format!("repeat(' ', {})", a(0, self)),
            ("CHAR", 1) => format!("chr({})", a(0, self)),
            ("TRUNCATE", 2) => format!("trunc({}, {})", a(0, self), a(1, self)),
            ("POW", 2) => format!("power({}, {})", a(0, self), a(1, self)),
            ("LOG", 1) => format!("ln({})", a(0, self)),
            ("LOG10", 1) => format!("log({})", a(0, self)),
            ("LOG2", 1) => format!("log(2, {})", a(0, self)),
            ("LAST_INSERT_ID", 0) => "lastval()".into(),
            ("UUID", 0) => "gen_random_uuid()::text".into(),
            ("DATE", 1) => format!("({})::date", a(0, self)),
            ("TIME", 1) => format!("({})::time", a(0, self)),
            ("YEAR" | "MONTH" | "DAY" | "DAYOFMONTH" | "HOUR" | "MINUTE" | "SECOND" | "QUARTER" | "DAYOFYEAR", 1) => {
                let field = match upper.as_str() {
                    "DAYOFMONTH" => "day".to_string(),
                    "DAYOFYEAR" => "doy".to_string(),
                    other => other.to_lowercase(),
                };
                format!("extract({field} FROM {})::integer", a(0, self))
            }
            ("DAYOFWEEK", 1) => format!("(extract(dow FROM {})::integer + 1)", a(0, self)),
            ("WEEKDAY", 1) => format!("(extract(isodow FROM {})::integer - 1)", a(0, self)),
            ("DATEDIFF", 2) => format!("(({})::date - ({})::date)", a(0, self), a(1, self)),
            ("DATE_ADD" | "ADDDATE" | "DATE_SUB" | "SUBDATE", 2) => {
                let sign = if upper.contains("ADD") { "+" } else { "-" };
                let interval = if args[1].first().is_some_and(|t| t.is_word("INTERVAL")) {
                    a(1, self)
                } else {
                    format!("({} * INTERVAL '1 day')", a(1, self))
                };
                format!("({} {sign} {interval})", a(0, self))
            }
            ("TIMESTAMPDIFF", 3) => {
                let unit = raw(args[0].first().unwrap_or(&Tok::Word(String::new()))).to_uppercase();
                let (from, to) = (a(1, self), a(2, self));
                let seconds = format!("extract(epoch FROM ({to})::timestamp - ({from})::timestamp)");
                match unit.as_str() {
                    "SECOND" => format!("trunc({seconds})::bigint"),
                    "MINUTE" => format!("trunc({seconds} / 60)::bigint"),
                    "HOUR" => format!("trunc({seconds} / 3600)::bigint"),
                    "DAY" => format!("trunc({seconds} / 86400)::bigint"),
                    "WEEK" => format!("trunc({seconds} / 604800)::bigint"),
                    "MONTH" => format!(
                        "(extract(year FROM age(({to})::timestamp, ({from})::timestamp)) * 12 + extract(month FROM age(({to})::timestamp, ({from})::timestamp)))::bigint"
                    ),
                    "YEAR" => format!("extract(year FROM age(({to})::timestamp, ({from})::timestamp))::bigint"),
                    other => {
                        self.problem(format!("TIMESTAMPDIFF({other}, …)"));
                        format!("{name}({})", self.expression(inner))
                    }
                }
            }
            ("DATE_FORMAT", 2) => match text(args[1]) {
                Some(format) => format!("to_char({}, {})", a(0, self), pg_literal(&date_format(&format))),
                None => {
                    self.problem("DATE_FORMAT with a format that isn't a string");
                    format!("{name}({})", self.expression(inner))
                }
            },
            ("STR_TO_DATE", 2) => match text(args[1]) {
                Some(format) => format!("to_timestamp({}, {})::timestamp", a(0, self), pg_literal(&date_format(&format))),
                None => {
                    self.problem("STR_TO_DATE with a format that isn't a string");
                    format!("{name}({})", self.expression(inner))
                }
            },
            // NULL in, NULL out, as MySQL's CONCAT.
            ("CONCAT", n) if n > 0 => {
                let parts: Vec<String> = (0..n).map(|ix| format!("({})::text", a(ix, self))).collect();
                format!("({})", parts.join(" || "))
            }
            ("FIND_IN_SET", 2) => format!("COALESCE(array_position(string_to_array({}, ','), {}), 0)", a(1, self), a(0, self)),
            ("SUBSTRING_INDEX", 3) => match trimmed(args[2]) {
                [Tok::Number(count)] if count.parse::<u32>().is_ok_and(|c| c > 0) => {
                    let (s, d) = (a(0, self), a(1, self));
                    format!("array_to_string((string_to_array({s}, {d}))[1:{count}], {d})")
                }
                _ => {
                    self.problem("SUBSTRING_INDEX counting from the end");
                    format!("{name}({})", self.expression(inner))
                }
            },
            ("JSON_EXTRACT", 2) => format!("jsonb_path_query_first(({})::jsonb, ({})::jsonpath)", a(0, self), a(1, self)),
            ("JSON_UNQUOTE", 1) => format!("(({}) #>> '{{}}')", a(0, self)),
            ("JSON_OBJECT", _) => format!("jsonb_build_object({})", self.expression(inner)),
            ("JSON_ARRAY", _) => format!("jsonb_build_array({})", self.expression(inner)),
            ("GROUP_CONCAT", _) => self.group_concat(inner),
            ("CAST", _) => match find_word(inner, "AS") {
                Some(at) => format!("CAST({} AS {})", self.expression(trimmed(&inner[..at])), self.cast_type(&inner[at + 1..])),
                None => format!("{name}({})", self.expression(inner)),
            },
            ("CONVERT", _) if find_word(inner, "USING").is_some() => {
                let at = find_word(inner, "USING").unwrap();
                self.expression(trimmed(&inner[..at]))
            }
            ("CONVERT", 2) => format!("CAST({} AS {})", a(0, self), self.cast_type(args[1])),
            _ => format!("{name}({})", self.expression(inner)),
        }
    }

    /// `GROUP_CONCAT([DISTINCT] x [ORDER BY …] [SEPARATOR 's'])` as
    /// `string_agg`.
    fn group_concat(&mut self, inner: &[Tok]) -> String {
        let mut toks = trimmed(inner);
        let distinct = toks.first().is_some_and(|t| t.is_word("DISTINCT"));
        if distinct {
            toks = trimmed(&toks[1..]);
        }
        let separator_at = find_word(toks, "SEPARATOR");
        let separator = separator_at
            .and_then(|at| next_solid(toks, at + 1))
            .map(|at| self.expression(&toks[at..at + 1]))
            .unwrap_or_else(|| "','".into());
        let toks = &toks[..separator_at.unwrap_or(toks.len())];
        let order_at = find_word(toks, "ORDER");
        let values: Vec<String> =
            split_commas(&toks[..order_at.unwrap_or(toks.len())]).into_iter().map(|part| self.expression(trimmed(part))).collect();
        // Ordered by a value aggregated, as text: PostgreSQL wants DISTINCT's
        // ORDER BY to repeat the argument.
        let order = order_at
            .and_then(|at| find_word(&toks[at..], "BY").map(|by| at + by + 1))
            .map(|from| {
                let items: Vec<String> = split_commas(&toks[from..])
                    .into_iter()
                    .map(|item| {
                        let item = trimmed(item);
                        let direction = item.last().filter(|t| t.is_word("ASC") || t.is_word("DESC"));
                        let expression = self.expression(trimmed(&item[..item.len() - usize::from(direction.is_some())]));
                        let expression =
                            if values.contains(&expression) { format!("({expression})::text") } else { expression };
                        match direction {
                            Some(d) => format!("{expression} {}", raw(d).to_uppercase()),
                            None => expression,
                        }
                    })
                    .collect();
                format!(" ORDER BY {}", items.join(", "))
            })
            .unwrap_or_default();
        let values: Vec<String> = values.iter().map(|v| format!("({v})::text")).collect();
        format!("string_agg({}{}, {separator}{order})", if distinct { "DISTINCT " } else { "" }, values.join(" || "))
    }

    /// A routine's or trigger's body as PL/pgSQL.
    fn body(&mut self, sql: &str) -> Body {
        let mut toks = tokens(sql);
        // The outer BEGIN … END becomes the function's own block.
        let solid: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i], Tok::Space(_))).collect();
        if let (Some(&first), Some(&last)) = (solid.first(), solid.last())
            && toks[first].is_word("BEGIN")
        {
            let end = if toks[last].is_word("END") {
                last
            } else if toks[last].is_punct(";") && solid.len() > 1 && toks[solid[solid.len() - 2]].is_word("END") {
                solid[solid.len() - 2]
            } else {
                toks.len()
            };
            toks = toks[first + 1..end].to_vec();
        }
        let mut body = Body { declarations: Vec::new(), statements: String::new() };
        let mut out = String::new();
        self.statements(&toks, &mut body, &mut out);
        let mut statements = out.trim().to_string();
        if !statements.is_empty() && !statements.ends_with(';') {
            statements.push(';');
        }
        body.statements = statements;
        body
    }

    /// Procedural statements, rewritten: control flow, variables,
    /// assignments and errors.
    fn statements(&mut self, toks: &[Tok], body: &mut Body, out: &mut String) {
        let mut i = 0;
        let mut start = true;
        while i < toks.len() {
            let tok = &toks[i];
            if let Tok::Space(s) = tok {
                out.push_str(s);
                i += 1;
                continue;
            }
            if !start {
                // Within a statement: to its end, or a block keyword.
                let end = self.span_end(toks, i, &[";"]);
                out.push_str(&self.expression(&toks[i..end]));
                i = end;
                start = true;
                continue;
            }
            let word = match tok {
                Tok::Word(w) => w.to_uppercase(),
                Tok::Punct(p) if p == ";" => {
                    out.push(';');
                    i += 1;
                    continue;
                }
                _ => String::new(),
            };
            let solid = next_solid(toks, i + 1);
            // `label:` before a loop or block.
            if matches!(tok, Tok::Word(_) | Tok::Name(_)) && solid.is_some_and(|j| toks[j].is_punct(":")) {
                out.push_str(&format!("<<{}>>", raw(tok)));
                i = solid.unwrap() + 1;
                continue;
            }
            match word.as_str() {
                "DECLARE" => {
                    let end = self.span_end(toks, i + 1, &[";"]);
                    self.declare(trimmed(&toks[i + 1..end]), body);
                    i = (end + 1).min(toks.len());
                    // The declaration's line goes with it.
                    if let Some(Tok::Space(_)) = toks.get(i) {
                        i += 1;
                    }
                    continue;
                }
                "SET" => {
                    let end = self.span_end(toks, i + 1, &[";"]);
                    let assignments: Vec<String> = split_commas(&toks[i + 1..end])
                        .into_iter()
                        .map(|part| self.assignment(trimmed(part)))
                        .collect();
                    out.push_str(&assignments.join("; "));
                    i = end;
                    start = true;
                    continue;
                }
                "IF" | "ELSEIF" | "WHILE" | "WHEN" => {
                    let until = if word == "WHILE" { "DO" } else { "THEN" };
                    let end = self.span_end(toks, i + 1, &[until]);
                    let keyword = match word.as_str() {
                        "ELSEIF" => "ELSIF",
                        _ => &word,
                    };
                    let condition = self.expression(trimmed(&toks[i + 1..end]));
                    out.push_str(&format!("{keyword} {condition} {}", if until == "DO" { "LOOP" } else { "THEN" }));
                    i = end + 1;
                    continue;
                }
                "CASE" => {
                    // CASE x WHEN …: the value, to the first WHEN.
                    let end = self.span_end(toks, i + 1, &["WHEN"]);
                    out.push_str(&format!("CASE {}", self.expression(trimmed(&toks[i + 1..end]))).trim_end().to_string());
                    out.push(' ');
                    i = end;
                    continue;
                }
                "ELSE" | "BEGIN" | "LOOP" => {
                    out.push_str(&word);
                    i += 1;
                    continue;
                }
                "REPEAT" if !solid.is_some_and(|j| toks[j].is_punct("(")) => {
                    out.push_str("LOOP");
                    i += 1;
                    continue;
                }
                "UNTIL" => {
                    let end = self.span_end(toks, i + 1, &["END"]);
                    out.push_str(&format!("EXIT WHEN {};\n", self.expression(trimmed(&toks[i + 1..end]))));
                    i = end;
                    continue;
                }
                "END" => {
                    let what = solid.map(|j| raw(&toks[j]).to_uppercase());
                    match what.as_deref() {
                        Some("WHILE" | "REPEAT" | "LOOP") => {
                            out.push_str("END LOOP");
                            i = solid.unwrap() + 1;
                        }
                        Some("IF" | "CASE") => {
                            out.push_str(&format!("END {}", what.unwrap()));
                            i = solid.unwrap() + 1;
                        }
                        _ => {
                            out.push_str("END");
                            i += 1;
                        }
                    }
                    // A label after END LOOP stays; the statement's `;` follows.
                    start = false;
                    if let Some(j) = next_solid(toks, i)
                        && matches!(toks[j], Tok::Word(_) | Tok::Name(_))
                    {
                        out.push_str(&format!(" {}", raw(&toks[j])));
                        i = j + 1;
                    }
                    continue;
                }
                "LEAVE" | "ITERATE" => {
                    let keyword = if word == "LEAVE" { "EXIT" } else { "CONTINUE" };
                    let label = solid.map(|j| raw(&toks[j])).unwrap_or_default();
                    out.push_str(&format!("{keyword} {label}"));
                    i = solid.map_or(i + 1, |j| j + 1);
                    start = false;
                    continue;
                }
                "SIGNAL" | "RESIGNAL" => {
                    let end = self.span_end(toks, i + 1, &[";"]);
                    out.push_str(&self.signal(&word, &toks[i + 1..end]));
                    i = end;
                    continue;
                }
                "SELECT" if find_word(&toks[i..self.span_end(toks, i + 1, &[";"])], "INTO").is_none() => {
                    self.problem("a SELECT that returns rows to the caller (PostgreSQL procedures return them as OUT parameters or a function's set)");
                }
                "INSERT" | "REPLACE" | "UPDATE" | "DELETE" => {
                    let end = self.span_end(toks, i + 1, &[";"]);
                    let statement = &toks[i..end];
                    if word == "REPLACE" {
                        self.problem("REPLACE INTO: use INSERT … ON CONFLICT");
                    }
                    if statement.iter().any(|t| t.is_word("IGNORE")) {
                        self.problem("INSERT IGNORE: use ON CONFLICT DO NOTHING");
                    }
                    if find_word(statement, "DUPLICATE").is_some() {
                        self.problem("ON DUPLICATE KEY UPDATE: use ON CONFLICT (…) DO UPDATE");
                    }
                }
                "OPEN" | "FETCH" | "CLOSE" => self.problem("cursors"),
                "PREPARE" | "EXECUTE" | "DEALLOCATE" => self.problem("prepared statements: use EXECUTE format(…)"),
                "START" | "COMMIT" | "ROLLBACK" => self.problem("transaction control inside a routine"),
                _ => {}
            }
            start = false;
        }
    }

    /// Where the statement or clause from `i` ends: at `;` or one of
    /// `words`, outside parentheses and CASE … END.
    fn span_end(&self, toks: &[Tok], i: usize, words: &[&str]) -> usize {
        let (mut depth, mut cases) = (0i32, 0i32);
        for (j, tok) in toks.iter().enumerate().skip(i) {
            match tok {
                Tok::Punct(p) if p == "(" => depth += 1,
                Tok::Punct(p) if p == ")" => depth -= 1,
                Tok::Punct(p) if depth == 0 && cases == 0 && (p == ";" || words.contains(&p.as_str())) => return j,
                t if depth == 0 && t.is_word("CASE") && !words.contains(&"WHEN") => cases += 1,
                t if depth == 0 && cases > 0 && t.is_word("END") => cases -= 1,
                Tok::Word(w) if depth == 0 && cases == 0 && words.iter().any(|x| w.eq_ignore_ascii_case(x)) => return j,
                _ => {}
            }
        }
        toks.len()
    }

    /// `DECLARE a, b INT DEFAULT 0` as variables.
    fn declare(&mut self, toks: &[Tok], body: &mut Body) {
        if toks.iter().any(|t| t.is_word("HANDLER")) {
            self.problem("DECLARE … HANDLER: use an EXCEPTION block");
            return;
        }
        if toks.iter().any(|t| t.is_word("CURSOR")) {
            self.problem("cursors");
            return;
        }
        if toks.iter().any(|t| t.is_word("CONDITION")) {
            self.problem("DECLARE … CONDITION");
            return;
        }
        let default_at = find_word(toks, "DEFAULT");
        let head = &toks[..default_at.unwrap_or(toks.len())];
        let default = default_at.map(|at| self.expression(trimmed(&toks[at + 1..])));
        // Names, then the type from the first word after the last comma's name.
        let parts = split_commas(head);
        let Some(last) = parts.last().map(|p| trimmed(p)) else { return };
        let Some(type_at) = last.iter().position(|t| !matches!(t, Tok::Space(_))).map(|p| p + 1) else { return };
        let data_type: String = last[type_at..].iter().map(raw).collect();
        let data_type = self.data_type(&data_type);
        let mut names: Vec<String> = parts[..parts.len() - 1].iter().map(|p| trimmed(p).iter().map(raw).collect()).collect();
        names.push(raw(&last[type_at - 1]));
        for name in names {
            self.locals.insert(name.to_lowercase());
            let default = default.as_ref().map(|d| format!(" := {d}")).unwrap_or_default();
            body.declarations.push(format!("{} {data_type}{default}", local_name(&name)));
        }
    }

    /// `x = value` (or `NEW.x = value`) as `x := value`.
    fn assignment(&mut self, toks: &[Tok]) -> String {
        let at = toks.iter().position(|t| t.is_punct("=") || t.is_punct(":=")).unwrap_or(toks.len());
        let target = trimmed(&toks[..at]);
        if target.iter().any(|t| matches!(t, Tok::Var(_))) {
            self.problem(format!("the variable {} (MySQL's session variables have no counterpart)", target.iter().map(raw).collect::<String>()));
        }
        if at == toks.len() {
            return self.expression(toks);
        }
        format!("{} := {}", self.expression(target), self.expression(trimmed(&toks[at + 1..])))
    }

    /// `SIGNAL SQLSTATE 'xxxxx' SET MESSAGE_TEXT = '…'` as RAISE.
    fn signal(&mut self, word: &str, toks: &[Tok]) -> String {
        if word == "RESIGNAL" {
            return "RAISE".into();
        }
        let state = toks.iter().find_map(|t| match t {
            Tok::Text(s) => Some(s.clone()),
            _ => None,
        });
        let message = find_word(toks, "MESSAGE_TEXT").and_then(|at| {
            let eq = (at..toks.len()).find(|&j| toks[j].is_punct("="))?;
            let end = split_commas(&toks[eq + 1..]).first().map(|p| p.len())?;
            Some(self.expression(trimmed(&toks[eq + 1..eq + 1 + end])))
        });
        let mut using = Vec::new();
        if let Some(state) = state.filter(|s| s.len() == 5) {
            using.push(format!("ERRCODE = {}", pg_literal(&state)));
        }
        if let Some(message) = message {
            using.push(format!("MESSAGE = {message}"));
        }
        if using.is_empty() { "RAISE EXCEPTION 'Error'".into() } else { format!("RAISE EXCEPTION USING {}", using.join(", ")) }
    }
}

/// A token as written.
fn raw(tok: &Tok) -> String {
    match tok {
        Tok::Space(s) | Tok::Word(s) | Tok::Name(s) | Tok::Number(s) | Tok::Var(s) | Tok::Punct(s) => s.clone(),
        Tok::Text(t) => pg_literal(t),
        Tok::Hex(h) => format!("X'{h}'"),
    }
}

/// A MySQL date format (`%Y-%m-%d`) as PostgreSQL's (`YYYY-MM-DD`).
fn date_format(mysql: &str) -> String {
    let mut out = String::new();
    let mut literal = String::new();
    let flush = |literal: &mut String, out: &mut String| {
        if !literal.is_empty() {
            if literal.chars().any(|c| c.is_alphabetic()) {
                out.push_str(&format!("\"{}\"", literal.replace('"', "")));
            } else {
                out.push_str(literal);
            }
            literal.clear();
        }
    };
    let mut chars = mysql.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            literal.push(c);
            continue;
        }
        let Some(spec) = chars.next() else { break };
        let pattern = match spec {
            'Y' => "YYYY",
            'y' => "YY",
            'm' => "MM",
            'c' => "FMMM",
            'd' => "DD",
            'e' => "FMDD",
            'D' => "FMDDth",
            'H' => "HH24",
            'k' => "FMHH24",
            'h' | 'I' => "HH12",
            'l' => "FMHH12",
            'i' => "MI",
            's' | 'S' => "SS",
            'f' => "US",
            'p' => "AM",
            'M' => "FMMonth",
            'b' => "Mon",
            'W' => "FMDay",
            'a' => "Dy",
            'j' => "DDD",
            'T' => "HH24:MI:SS",
            'r' => "HH12:MI:SS AM",
            'U' | 'u' => "WW",
            'V' | 'v' => "IW",
            'x' => "IYYY",
            'X' => "YYYY",
            other => {
                literal.push(other);
                continue;
            }
        };
        flush(&mut literal, &mut out);
        out.push_str(pattern);
    }
    flush(&mut literal, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mysql::Param;

    fn names() -> Names {
        Names::new("shop", "public", ["orders", "Customers", "id", "customer_id", "total_cents", "FullName", "status"].map(String::from))
    }

    #[test]
    fn views_take_the_schema_and_rewrite_functions() {
        let definition = "select `shop`.`o`.`id` AS `id`,ifnull(`c`.`FullName`,_utf8mb4'none') AS `who`,\
            if((`o`.`total_cents` > 100),'big','small') AS `size`,concat(`c`.`FullName`,' #',`o`.`id`) AS `label`,\
            group_concat(distinct `o`.`status` order by `o`.`status` ASC separator '; ') AS `states`,\
            date_format(`o`.`placed_at`,'%Y-%m-%d at %H:%i') AS `day` \
            from (`shop`.`orders` `o` join `shop`.`Customers` `c` on((`c`.`id` = `o`.`customer_id`))) \
            where (`o`.`placed_at` > (now() - interval 7 day)) limit 10, 20";
        let t = view(&names(), "recent", definition);
        assert!(t.problems.is_empty(), "{:?}", t.problems);
        let sql = &t.statements[0];
        assert!(sql.starts_with("CREATE OR REPLACE VIEW \"public\".\"recent\" AS\nselect \"public\".\"o\".\"id\""), "{sql}");
        assert!(sql.contains("COALESCE(\"c\".\"FullName\", 'none') AS \"who\""), "{sql}");
        assert!(sql.contains("(CASE WHEN (\"o\".\"total_cents\" > 100) THEN 'big' ELSE 'small' END)"), "{sql}");
        assert!(sql.contains("((\"c\".\"FullName\")::text || (' #')::text || (\"o\".\"id\")::text)"), "{sql}");
        assert!(sql.contains("string_agg(DISTINCT (\"o\".\"status\")::text, '; ' ORDER BY (\"o\".\"status\")::text ASC)"), "{sql}");
        assert!(sql.contains("to_char(\"o\".\"placed_at\", 'YYYY-MM-DD\" at \"HH24:MI')"), "{sql}");
        assert!(sql.contains("join \"public\".\"Customers\" \"c\""), "{sql}");
        assert!(sql.contains("(LOCALTIMESTAMP - INTERVAL '7 day')"), "{sql}");
        assert!(sql.ends_with("LIMIT 20 OFFSET 10"), "{sql}");
    }

    #[test]
    fn routines_become_plpgsql() {
        let routine = Routine {
            name: "order_total".into(),
            procedure: false,
            returns: "decimal(10,2)".into(),
            params: vec![Param { mode: "IN".into(), name: "p_id".into(), data_type: "int".into() }],
            body: "BEGIN\n  DECLARE total, extra INT DEFAULT 0;\n  SELECT SUM(total_cents) INTO total FROM orders WHERE customer_id = p_id;\n  \
                   IF total IS NULL THEN\n    SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'no orders';\n  ELSEIF total > 1000 THEN\n    \
                   SET extra = 5;\n  END IF;\n  WHILE extra > 0 DO\n    SET extra = extra - 1, total = total + 1;\n  END WHILE;\n  \
                   RETURN total / 100;\nEND"
                .into(),
        };
        let t = super::routine(&names(), &routine);
        assert!(t.problems.is_empty(), "{:?}", t.problems);
        let sql = &t.statements[0];
        assert!(sql.starts_with("CREATE OR REPLACE FUNCTION \"public\".\"order_total\"(p_id INTEGER) RETURNS NUMERIC(10,2)\nLANGUAGE plpgsql SET search_path = \"public\" AS $body$\nDECLARE\n  total INTEGER := 0;\n  extra INTEGER := 0;\nBEGIN\n"), "{sql}");
        assert!(sql.contains("RAISE EXCEPTION USING ERRCODE = '45000', MESSAGE = 'no orders';"), "{sql}");
        assert!(sql.contains("ELSIF total > 1000 THEN"), "{sql}");
        assert!(sql.contains("extra := 5;"), "{sql}");
        assert!(sql.contains("WHILE extra > 0 LOOP"), "{sql}");
        assert!(sql.contains("extra := extra - 1; total := total + 1;"), "{sql}");
        assert!(sql.contains("END LOOP;"), "{sql}");
        assert!(sql.ends_with("RETURN total * 1.0 / 100;\nEND\n$body$"), "{sql}");
    }

    #[test]
    fn triggers_get_a_function_and_unknowns_are_problems() {
        let trigger = Trigger {
            name: "orders_stamp".into(),
            table: "orders".into(),
            timing: "BEFORE".into(),
            event: "UPDATE".into(),
            body: "SET NEW.status = UCASE(NEW.status)".into(),
        };
        let t = super::trigger(&names(), &trigger);
        assert!(t.problems.is_empty(), "{:?}", t.problems);
        assert!(t.statements[0].contains("NEW.status := upper(NEW.status);\n  RETURN NEW;\nEND"), "{}", t.statements[0]);
        assert_eq!(
            t.statements[2],
            "CREATE TRIGGER \"orders_stamp\" BEFORE UPDATE ON \"public\".\"orders\" FOR EACH ROW EXECUTE FUNCTION \"public\".\"orders_stamp_trigger\"()"
        );
        let trigger = Trigger { body: "BEGIN\n  SET @count = @count + 1;\n  REPLACE INTO log VALUES (NEW.id);\nEND".into(), ..trigger };
        let t = super::trigger(&names(), &trigger);
        assert_eq!(t.problems.len(), 2, "{:?}", t.problems);
    }

    #[test]
    fn column_expressions_translate_alone() {
        let names = Names::new("shop", "public", ["metadata", "Price", "qty"].map(String::from));
        let t = column_expression(&names, "(json_unquote(json_extract(`metadata`,_utf8mb4'$.flag')) = _utf8mb4'true')");
        assert!(t.problems.is_empty(), "{:?}", t.problems);
        assert_eq!(
            t.statements,
            ["(((jsonb_path_query_first((\"metadata\")::jsonb, ('$.flag')::jsonpath)) #>> '{}') = 'true')"]
        );
        let t = column_expression(&names, "(`Price` * `qty`)");
        assert_eq!(t.statements, ["(\"Price\" * \"qty\")"]);
        assert_eq!(column_expression(&names, "uuid()").statements, ["gen_random_uuid()::text"]);
        assert_eq!(column_expression(&names, "(`qty` div 2)").problems, ["integer division (DIV)"]);
    }

    #[test]
    fn date_formats_map() {
        assert_eq!(date_format("%d/%m/%Y %H:%i:%s"), "DD/MM/YYYY HH24:MI:SS");
        assert_eq!(date_format("%M %e, %Y"), "FMMonth FMDD, YYYY");
    }
}
