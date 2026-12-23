//! SQL text utilities: splitting a script into statements, finding the
//! statement under the cursor, formatting, and telling reads from writes.
//!
//! The lexer only understands what decides where a statement ends: string
//! and identifier quotes, comments, PostgreSQL dollar quotes, and the
//! `BEGIN … END` bodies of triggers and routines.

mod checks;
mod commands;
mod complete;
mod fixes;
mod filter;
mod keywords;
mod params;
mod source;
mod typing;

use std::ops::Range;

pub use checks::table_checks;
pub use commands::{MONGO_METHODS, MONGO_OPERATORS, REDIS_COMMANDS};
pub use complete::{
    Completions, Fit, SchemaTable, Suggestion, SuggestionKind, complete, complete_invoked, fit, opens_name,
    opens_on_space,
};
pub use filter::{Filter, Operator, where_clause};
pub use fixes::{missing_table, rename_table, similar_names};
pub use keywords::KEYWORDS;
pub use params::{Param, bind, params};
pub use source::{SourceTable, source_table};
pub use typing::keyword_before;
use tm_core::Dialect;

/// A stretch of the script between two statement separators.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Segment {
    /// From just after the previous `;` to just before this one.
    span: Range<usize>,
    /// True when the segment holds something other than whitespace and comments.
    has_code: bool,
}

/// The statements in `sql`, as byte ranges trimmed of surrounding whitespace
/// and without their `;`. Segments holding only comments are left out.
pub fn split(sql: &str, dialect: Dialect) -> Vec<Range<usize>> {
    segments(sql, dialect)
        .into_iter()
        .filter(|segment| segment.has_code)
        .map(|segment| trim(sql, segment.span))
        .collect()
}

/// What the server takes in one request. T-SQL batches end at `GO` lines,
/// not at `;` (a variable lives for its batch), so for SQL Server these are
/// the batches, `;`s and all; for every other engine, the statements.
pub fn batches(sql: &str, dialect: Dialect) -> Vec<Range<usize>> {
    if dialect != Dialect::SqlServer {
        return split(sql, dialect);
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    for event in lex(sql, 0, dialect) {
        if let Event::Separator(at, len) = event
            && sql.as_bytes()[at] != b';'
        {
            ranges.push(start..at);
            start = at + len;
        }
    }
    ranges.push(start..sql.len());
    ranges
        .into_iter()
        .map(|range| trim(sql, range))
        .filter(|range| !split(&sql[range.clone()], dialect).is_empty())
        .map(|range| {
            // Drop a final `;`, as `split` does.
            let text = &sql[range.clone()];
            let end = range.start + text.trim_end_matches(';').trim_end().len();
            range.start..end
        })
        .collect()
}

/// The statement ⌘↩ should run for a cursor at byte `offset`.
///
/// A cursor right after a `;` (with nothing but spaces before it on that
/// line) belongs to the statement it ends, as in TablePlus. A cursor in an
/// empty stretch belongs to the closest statement before it, or after it
/// when there is none before.
pub fn statement_at(sql: &str, offset: usize, dialect: Dialect) -> Option<Range<usize>> {
    match dialect {
        Dialect::Redis | Dialect::Mongo => pick(&mut Vec::new(), &mut segments(sql, dialect).into_iter(), sql, offset),
        _ => pick(&mut Vec::new(), &mut Splitter::new(sql, 0, dialect), sql, offset),
    }
}

/// What `statement_at` learnt of a script being edited, kept from one call
/// to the next: a key typed then looks again only at the statements from the
/// edit to the cursor, not at the whole script.
#[derive(Debug, Default)]
pub struct Statements {
    dialect: Option<Dialect>,
    /// The script, up to `resume`.
    text: String,
    /// Its segments that end at a separator, in order.
    found: Vec<Segment>,
    /// Where the segment after the last of `found` starts.
    resume: usize,
}

impl Statements {
    /// `statement_at`, for `sql` as it is now.
    pub fn at(&mut self, sql: &str, offset: usize, dialect: Dialect) -> Option<Range<usize>> {
        if matches!(dialect, Dialect::Redis | Dialect::Mongo) {
            return statement_at(sql, offset, dialect);
        }
        if self.dialect != Some(dialect) {
            *self = Self {
                dialect: Some(dialect),
                ..Self::default()
            };
        }
        // A separator ends lexing's every state, so a segment ended before
        // the first byte that changed is still one, and lexing can start
        // again after it. All but the last of them: a `GO` or `/` line also
        // depends on the rest of its line.
        let same = common_prefix(&self.text, sql);
        let kept = self.found.partition_point(|segment| segment.span.end < same).saturating_sub(1);
        if kept < self.found.len() {
            self.resume = self.found[kept].span.start;
            self.found.truncate(kept);
        }
        let mut split = Splitter::new(sql, self.resume, dialect);
        let statement = pick(&mut self.found, &mut split, sql, offset);
        if split.ended {
            // The last segment can grow with the next key.
            self.found.pop();
        }
        self.resume = split.start;
        self.text.clear();
        self.text.push_str(&sql[..self.resume]);
        statement
    }
}

/// `statement_at` from the segments `found` so far, taking as many more
/// from `more` as it needs; those are added to `found`.
fn pick(
    found: &mut Vec<Segment>,
    more: &mut impl Iterator<Item = Segment>,
    sql: &str,
    offset: usize,
) -> Option<Range<usize>> {
    let offset = offset.min(sql.len());
    while found.last().is_none_or(|segment| segment.span.end < offset) {
        let Some(segment) = more.next() else { break };
        found.push(segment);
    }
    let ix = found.partition_point(|segment| segment.span.end < offset).min(found.len().saturating_sub(1));
    let segment = found.get(ix)?;

    // (Nothing when the cursor is inside a `GO`.)
    let before_cursor = sql.get(segment.span.start..offset).unwrap_or_default();
    let just_after_separator =
        ix > 0 && !before_cursor.contains('\n') && before_cursor.trim().is_empty();
    let chosen = if segment.has_code && !just_after_separator {
        Some(ix)
    } else if let Some(before) = (0..ix).rev().find(|&i| found[i].has_code) {
        Some(before)
    } else {
        let mut after = ix;
        loop {
            if found[after].has_code {
                break Some(after);
            }
            if after + 1 == found.len() {
                let Some(segment) = more.next() else { break None };
                found.push(segment);
            }
            after += 1;
        }
    }?;
    Some(trim(sql, found[chosen].span.clone()))
}

/// How many bytes `a` and `b` start with in common.
fn common_prefix(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let len = a.len().min(b.len());
    let mut at = 0;
    // A chunk at a time, compared as slices (memcmp).
    while at + 4096 <= len && a[at..at + 4096] == b[at..at + 4096] {
        at += 4096;
    }
    at + a[at..len].iter().zip(&b[at..len]).take_while(|(x, y)| x == y).count()
}

/// When a trigger fires, from its `CREATE TRIGGER` text: `BEFORE INSERT`,
/// `AFTER UPDATE OF name`, `INSTEAD OF DELETE`. SQLite's default timing is
/// BEFORE.
pub fn trigger_timing(definition: &str) -> String {
    let flat: String = definition.split_whitespace().collect::<Vec<_>>().join(" ");
    let upper = flat.to_ascii_uppercase();
    let start = [" BEFORE ", " AFTER ", " INSTEAD OF "]
        .iter()
        .filter_map(|word| upper.find(word))
        .min();
    let events = [" INSERT ", " UPDATE ", " DELETE "];
    let Some(start) = start.or_else(|| events.iter().filter_map(|w| upper.find(w)).min()) else {
        return String::new();
    };
    let end = upper[start..].find(" ON ").map(|e| start + e).unwrap_or(flat.len());
    let timing = flat[start..end].trim();
    if upper[start..].starts_with(" BEFORE") || upper[start..].starts_with(" AFTER") || upper[start..].starts_with(" INSTEAD") {
        timing.to_string()
    } else {
        format!("BEFORE {timing}")
    }
}

/// Pretty-print SQL with upper-case keywords.
pub fn format(sql: &str) -> String {
    format_indented(sql, false, 2)
}

/// [`format`], indenting with tabs or `width` spaces.
pub fn format_indented(sql: &str, tabs: bool, width: u8) -> String {
    let options = sqlformat::FormatOptions {
        indent: if tabs { sqlformat::Indent::Tabs } else { sqlformat::Indent::Spaces(width) },
        uppercase: Some(true),
        lines_between_queries: 2,
        ..Default::default()
    };
    sqlformat::format(sql, &sqlformat::QueryParams::None, &options)
}

/// The line comment `dialect` writes: `--`, or `//` in the MongoDB shell.
/// Redis commands have none.
pub fn line_comment(dialect: Dialect) -> Option<&'static str> {
    match dialect {
        Dialect::Mongo => Some("//"),
        Dialect::Redis => None,
        _ => Some("--"),
    }
}

/// `block`'s lines commented with `marker` (`--`), each after the indent
/// they share; or uncommented, when every line that isn't blank already is.
pub fn toggle_comments(block: &str, marker: &str) -> String {
    let lines: Vec<&str> = block.split('\n').collect();
    let written: Vec<&&str> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    let indent_of = |line: &str| line.len() - line.trim_start().len();
    let commented = !written.is_empty() && written.iter().all(|l| l.trim_start().starts_with(marker));
    let out: Vec<String> = if commented {
        lines
            .iter()
            .map(|line| {
                let at = indent_of(line);
                match line[at..].strip_prefix(marker) {
                    Some(rest) => format!("{}{}", &line[..at], rest.strip_prefix(' ').unwrap_or(rest)),
                    None => line.to_string(),
                }
            })
            .collect()
    } else {
        let at = written.iter().map(|l| indent_of(l)).min().unwrap_or(0);
        lines
            .iter()
            .map(|line| match line.trim().is_empty() {
                true => line.to_string(),
                false => format!("{}{marker} {}", &line[..at], &line[at..]),
            })
            .collect()
    };
    out.join("\n")
}

/// True when every statement only reads. Used by safe mode to decide whether
/// to ask before running on a production connection. Unknown statements
/// count as writes.
pub fn is_read_only(sql: &str, dialect: Dialect) -> bool {
    const READS: &[&str] = &[
        "SELECT", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "VALUES", "TABLE",
    ];
    const WRITES: &[&str] = &[
        "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "REPLACE", "INTO",
    ];
    match dialect {
        Dialect::Redis => {
            return split(sql, dialect)
                .into_iter()
                .all(|r| commands::redis_is_read_only(&sql[r]));
        }
        Dialect::Mongo => {
            return split(sql, dialect)
                .into_iter()
                .all(|r| commands::mongo_is_read_only(&sql[r]));
        }
        _ => {}
    }
    split(sql, dialect).into_iter().all(|range| {
        let words = words(&sql[range], dialect);
        let Some(first) = words.first() else {
            return true;
        };
        match first.as_str() {
            // `WITH` may wrap a write; `SELECT … INTO` creates a table.
            "WITH" | "SELECT" => !words.iter().any(|w| WRITES.contains(&w.as_str())),
            // `PRAGMA x = y` changes settings; `PRAGMA x` reads.
            "PRAGMA" => !sql_has_assignment(&words),
            word => READS.contains(&word),
        }
    })
}

/// True when `statement` makes, changes or drops something a database
/// lists (a table, view, function, schema…): `CREATE`, `ALTER`, `DROP` or
/// `RENAME`, so the list wants reading again after it runs.
pub fn changes_schema(statement: &str, dialect: Dialect) -> bool {
    dialect.is_sql() && matches!(words(statement, dialect).first().map(String::as_str), Some("CREATE" | "ALTER" | "DROP" | "RENAME"))
}

/// True when `statement` is one query that only reads rows: SELECT, VALUES,
/// TABLE, or a WITH of them, with no INSERT, UPDATE, DELETE, MERGE or INTO
/// in it (so not `SELECT … INTO` or `… FOR UPDATE` either). Its rows can be
/// stopped early, by a cursor or a row limit, without changing what it does.
pub fn is_plain_query(statement: &str, dialect: Dialect) -> bool {
    const WRITES: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE", "INTO"];
    let words = words(statement, dialect);
    matches!(words.first().map(String::as_str), Some("SELECT" | "WITH" | "VALUES" | "TABLE"))
        && !words.iter().any(|w| WRITES.contains(&w.as_str()))
}

/// True when a statement is an UPDATE or DELETE without WHERE, which
/// changes every row of its table. Safe mode points them out.
pub fn lacks_where(sql: &str, dialect: Dialect) -> bool {
    if matches!(dialect, Dialect::Redis | Dialect::Mongo) {
        return false;
    }
    split(sql, dialect).into_iter().any(|range| {
        let words = words(&sql[range], dialect);
        // After a `WITH`'s queries, or first.
        let changes = match words.first().map(String::as_str) {
            Some("UPDATE" | "DELETE") => true,
            Some("WITH") => words.iter().any(|w| w == "UPDATE" || w == "DELETE"),
            _ => false,
        };
        changes && !words.iter().any(|w| w == "WHERE")
    })
}

fn sql_has_assignment(words: &[String]) -> bool {
    words.iter().any(|w| w == "=")
}

/// Upper-cased words of a statement outside quotes and comments, with `=`
/// kept as its own word.
fn words(sql: &str, dialect: Dialect) -> Vec<String> {
    let mut words = Vec::new();
    for event in lex(sql, 0, dialect) {
        match event {
            Event::Word(word) => words.push(word.to_ascii_uppercase()),
            Event::Symbol(b'=') => words.push("=".into()),
            _ => {}
        }
    }
    words
}

fn trim(sql: &str, span: Range<usize>) -> Range<usize> {
    let text = &sql[span.clone()];
    let start = span.start + (text.len() - text.trim_start().len());
    let end = span.end - (text.len() - text.trim_end().len());
    start..end.max(start)
}

enum Event<'a> {
    /// A bare word (keyword or identifier) outside quotes and comments.
    Word(&'a str),
    /// Quoted text, a number or punctuation: code, but not a word.
    Code,
    Symbol(u8),
    /// A separator at a byte offset, with its length: `;`, or T-SQL's `GO`
    /// and Oracle's `/` on a line of their own.
    Separator(usize, usize),
}

fn segments(sql: &str, dialect: Dialect) -> Vec<Segment> {
    match dialect {
        Dialect::Redis => commands::redis_segments(sql),
        Dialect::Mongo => commands::mongo_segments(sql),
        _ => Splitter::new(sql, 0, dialect).collect(),
    }
}

/// The segments of `sql` from byte `from`: 0, or just past a separator. A
/// separator leaves nothing open (no quote, comment or block), so lexing can
/// start again after any of them.
struct Splitter<'a> {
    sql: &'a str,
    dialect: Dialect,
    events: Lexer<'a>,
    /// Where the next segment starts.
    start: usize,
    /// The last segment, which runs to the end of the script, has been given.
    ended: bool,
    first_words: Vec<&'a str>,
}

impl<'a> Splitter<'a> {
    fn new(sql: &'a str, from: usize, dialect: Dialect) -> Self {
        Self {
            sql,
            dialect,
            events: lex(sql, from, dialect),
            start: from,
            ended: false,
            first_words: Vec::new(),
        }
    }
}

impl Iterator for Splitter<'_> {
    type Item = Segment;

    fn next(&mut self) -> Option<Segment> {
        if self.ended {
            return None;
        }
        let dialect = self.dialect;
        let mut has_code = false;
        // Block tracking for `CREATE TRIGGER … BEGIN … END;` and routines.
        let first_words = &mut self.first_words;
        first_words.clear();
        let any_of = |word: &str, keywords: &[&str]| keywords.iter().any(|k| word.eq_ignore_ascii_case(k));
        // The statement creates a trigger or routine (from its first words).
        let mut routine = false;
        let mut depth: i32 = 0;
        let mut pending_end = false;
        // Oracle PL/SQL blocks hold `;`s and end at a `/` line instead.
        let mut plsql = false;

        for event in &mut self.events {
            match event {
                Event::Word(word) => {
                    has_code = true;
                    // Nothing is copied: this can run over a whole script.
                    let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
                    if pending_end {
                        pending_end = false;
                        if !(is("IF") || is("LOOP") || is("WHILE") || is("REPEAT")) {
                            depth -= 1;
                        }
                    }
                    if first_words.len() < 8 {
                        first_words.push(word);
                        let create = first_words[0].eq_ignore_ascii_case("CREATE");
                        routine = create
                            && first_words.iter().any(|w| any_of(w, &["TRIGGER", "PROCEDURE", "FUNCTION", "EVENT"]));
                        if dialect == Dialect::Oracle && !plsql {
                            plsql = any_of(first_words[0], &["BEGIN", "DECLARE"])
                                || (create
                                    && first_words
                                        .iter()
                                        .any(|w| any_of(w, &["PROCEDURE", "FUNCTION", "TRIGGER", "PACKAGE", "TYPE"])));
                        }
                    }
                    if routine {
                        if is("BEGIN") || is("CASE") {
                            depth += 1;
                        } else if is("END") {
                            pending_end = true;
                        }
                    }
                }
                Event::Code | Event::Symbol(_) => has_code = true,
                Event::Separator(at, len) => {
                    let is_semicolon = self.sql.as_bytes()[at] == b';';
                    if plsql && is_semicolon {
                        continue;
                    }
                    if pending_end {
                        pending_end = false;
                        depth -= 1;
                    }
                    // A `GO` or `/` line always ends the batch.
                    if depth > 0 && is_semicolon {
                        continue;
                    }
                    let segment = Segment {
                        span: self.start..at,
                        has_code,
                    };
                    self.start = at + len;
                    return Some(segment);
                }
            }
        }
        self.ended = true;
        Some(Segment {
            span: self.start..self.sql.len(),
            has_code,
        })
    }
}

/// Walk `sql` from byte `from`, reporting words, code and separators;
/// quotes and comments are skipped as a whole. Only ASCII bytes are
/// compared, so slicing stays on UTF-8 boundaries.
fn lex(sql: &str, from: usize, dialect: Dialect) -> Lexer<'_> {
    Lexer { sql, dialect, at: from, start: from }
}

struct Lexer<'a> {
    sql: &'a str,
    dialect: Dialect,
    /// The next byte to look at.
    at: usize,
    /// Where the event last returned starts (it ends at `at`).
    start: usize,
}

impl<'a> Iterator for Lexer<'a> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        let (sql, dialect) = (self.sql, self.dialect);
        let bytes = sql.as_bytes();
        let len = bytes.len();
        let is_word_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;

        while self.at < len {
            let i = self.at;
            let b = bytes[i];
            let (next, event) = match b {
                b';' => (i + 1, Some(Event::Separator(i, 1))),
                b'/' if dialect == Dialect::Oracle && alone_on_line(bytes, i, 1) => {
                    (i + 1, Some(Event::Separator(i, 1)))
                }
                b'G' | b'g'
                    if dialect == Dialect::SqlServer
                        && bytes.get(i + 1).is_some_and(|b| b.eq_ignore_ascii_case(&b'o'))
                        && alone_on_line(bytes, i, 2) =>
                {
                    (i + 2, Some(Event::Separator(i, 2)))
                }
                b'[' if dialect == Dialect::SqlServer => (skip_quoted(bytes, i, b']', false), Some(Event::Code)),
                b'-' if bytes.get(i + 1) == Some(&b'-') => (skip_line(bytes, i), None),
                b'#' if dialect == Dialect::Mysql => (skip_line(bytes, i), None),
                b'/' if bytes.get(i + 1) == Some(&b'*') => match sql[i + 2..].find("*/") {
                    Some(end) => (i + 2 + end + 2, None),
                    None => (len, None),
                },
                b'\'' | b'"' | b'`' => {
                    let backslash = dialect == Dialect::Mysql && b != b'`';
                    (skip_quoted(bytes, i, b, backslash), Some(Event::Code))
                }
                b'$' if dialect == Dialect::Postgres => match dollar_tag(sql, i) {
                    Some(tag) => {
                        let body = i + tag.len();
                        match sql[body..].find(tag) {
                            Some(end) => (body + end + tag.len(), Some(Event::Code)),
                            None => (len, Some(Event::Code)),
                        }
                    }
                    None => (i + 1, Some(Event::Code)),
                },
                b if b.is_ascii_whitespace() => (i + 1, None),
                b if is_word_byte(b) => {
                    let end = bytes[i..].iter().position(|&b| !is_word_byte(b)).map_or(len, |n| i + n);
                    let event = if b.is_ascii_digit() { Event::Code } else { Event::Word(&sql[i..end]) };
                    (end, Some(event))
                }
                _ => (i + 1, Some(Event::Symbol(b))),
            };
            self.at = next;
            if event.is_some() {
                self.start = i;
                return event;
            }
        }
        None
    }
}

/// Whether the `len` bytes at `at` are the only thing on their line.
fn alone_on_line(bytes: &[u8], at: usize, len: usize) -> bool {
    let before = bytes[..at].iter().rev().take_while(|&&b| b != b'\n');
    let after = bytes[at + len..].iter().take_while(|&&b| b != b'\n');
    before.chain(after).all(|b| b.is_ascii_whitespace())
}

fn skip_line(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| from + p + 1)
        .unwrap_or(bytes.len())
}

/// Index just past the closing quote; a doubled quote stays inside.
fn skip_quoted(bytes: &[u8], from: usize, quote: u8, backslash: bool) -> usize {
    let mut i = from + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if backslash => i += 2,
            b if b == quote => {
                if bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                } else {
                    return i + 1;
                }
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

/// `$tag$` or `$$` starting at `at`, if there is one (`$1` is a parameter).
fn dollar_tag(sql: &str, at: usize) -> Option<&str> {
    let rest = &sql.as_bytes()[at + 1..];
    let end = rest
        .iter()
        .position(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))?;
    if rest[end] != b'$' || rest.first().is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(&sql[at..at + end + 2])
}

#[cfg(test)]
mod tests {
    #[test]
    fn comments_toggle_by_the_lines_shared_indent() {
        use super::toggle_comments;
        let sql = "  SELECT *\n\n    FROM t";
        let commented = toggle_comments(sql, "--");
        assert_eq!(commented, "  -- SELECT *\n\n  --   FROM t");
        assert_eq!(toggle_comments(&commented, "--"), sql);
        // Some lines commented: comment them all.
        assert_eq!(toggle_comments("-- a\nb", "--"), "-- -- a\n-- b");
        assert_eq!(toggle_comments("--a", "--"), "a");
    }

    use super::*;

    fn texts(sql: &str, dialect: Dialect) -> Vec<&str> {
        split(sql, dialect).into_iter().map(|r| &sql[r]).collect()
    }

    #[test]
    fn splits_on_semicolons() {
        assert_eq!(
            texts("SELECT 1;  SELECT 2 ;\n\nSELECT 3", Dialect::Sqlite),
            vec!["SELECT 1", "SELECT 2", "SELECT 3"]
        );
    }

    #[test]
    fn ignores_semicolons_in_strings_identifiers_and_comments() {
        let sql = "SELECT ';', \"a;b\" FROM t; -- not; here\nSELECT 2 /* ; */;";
        assert_eq!(
            texts(sql, Dialect::Postgres),
            vec!["SELECT ';', \"a;b\" FROM t", "-- not; here\nSELECT 2 /* ; */"]
        );
    }

    #[test]
    fn handles_doubled_quotes_and_mysql_backslashes() {
        assert_eq!(
            texts("SELECT 'it''s;'; SELECT 2", Dialect::Sqlite),
            vec!["SELECT 'it''s;'", "SELECT 2"]
        );
        assert_eq!(
            texts(r"SELECT 'a\';b'; SELECT `x;y`; # c;", Dialect::Mysql),
            vec![r"SELECT 'a\';b'", "SELECT `x;y`"]
        );
    }

    #[test]
    fn tells_statements_that_change_what_a_database_lists() {
        let d = Dialect::Postgres;
        assert!(changes_schema("-- A view\ncreate view v as select 1", d));
        assert!(changes_schema("ALTER TABLE t ADD c int", d));
        assert!(changes_schema("DROP FUNCTION f(int)", d));
        assert!(changes_schema("RENAME TABLE a TO b", Dialect::Mysql));
        assert!(!changes_schema("SELECT 'CREATE'", d));
        assert!(!changes_schema("INSERT INTO t VALUES (1)", d));
        assert!(!changes_schema("db.users.drop()", Dialect::Mongo));
    }

    #[test]
    fn keeps_postgres_dollar_quoted_bodies_whole() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $body$ BEGIN RETURN 1; END; $body$ LANGUAGE plpgsql; SELECT $1";
        assert_eq!(
            texts(sql, Dialect::Postgres),
            vec![
                "CREATE FUNCTION f() RETURNS int AS $body$ BEGIN RETURN 1; END; $body$ LANGUAGE plpgsql",
                "SELECT $1"
            ]
        );
    }

    #[test]
    fn keeps_trigger_bodies_whole() {
        let sql = "CREATE TRIGGER t AFTER INSERT ON a BEGIN\n  UPDATE b SET n = CASE WHEN 1 THEN 2 END;\n  DELETE FROM c;\nEND;\nSELECT 1;";
        let parts = texts(sql, Dialect::Sqlite);
        assert_eq!(parts.len(), 2);
        assert!(parts[0].ends_with("END"));
        assert_eq!(parts[1], "SELECT 1");
    }

    #[test]
    fn mysql_procedure_with_end_if() {
        let sql = "CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; END IF; SELECT 2; END; SELECT 3;";
        assert_eq!(texts(sql, Dialect::Mysql).len(), 2);
        // Keywords in any case.
        let sql = "create trigger t after insert on a begin\n  update b set n = case when 1 then 2 end;\nend;\nselect 1;";
        assert_eq!(texts(sql, Dialect::Sqlite).len(), 2);
    }

    #[test]
    fn transaction_begin_still_splits() {
        assert_eq!(
            texts("BEGIN; UPDATE t SET a = 1; COMMIT;", Dialect::Sqlite),
            vec!["BEGIN", "UPDATE t SET a = 1", "COMMIT"]
        );
    }

    #[test]
    fn keeps_tsql_batches_whole() {
        let sql = "DECLARE @n int = 1; SELECT @n;\nGO\n-- only a comment\nGO\nSELECT 2";
        let batches: Vec<&str> = batches(sql, Dialect::SqlServer).into_iter().map(|r| &sql[r]).collect();
        assert_eq!(batches, ["DECLARE @n int = 1; SELECT @n", "SELECT 2"]);
        assert_eq!(batches_of("SELECT 1; SELECT 2", Dialect::Postgres), ["SELECT 1", "SELECT 2"]);
    }

    fn batches_of(sql: &str, dialect: Dialect) -> Vec<&str> {
        batches(sql, dialect).into_iter().map(|r| &sql[r]).collect()
    }

    #[test]
    fn splits_tsql_batches_on_go() {
        let sql = "CREATE PROCEDURE p AS\nBEGIN\n  SELECT 1;\n  SELECT 2;\nEND\nGO\nEXEC p\ngo\nSELECT [a;b], category FROM t";
        assert_eq!(
            texts(sql, Dialect::SqlServer),
            vec!["CREATE PROCEDURE p AS\nBEGIN\n  SELECT 1;\n  SELECT 2;\nEND", "EXEC p", "SELECT [a;b], category FROM t"]
        );
    }

    #[test]
    fn keeps_plsql_blocks_until_the_slash() {
        let sql = "CREATE OR REPLACE PROCEDURE p IS\n  n NUMBER;\nBEGIN\n  n := 1 / 2;\nEND;\n/\nSELECT 1 FROM dual;\nBEGIN p; END;\n/";
        assert_eq!(
            texts(sql, Dialect::Oracle),
            vec![
                "CREATE OR REPLACE PROCEDURE p IS\n  n NUMBER;\nBEGIN\n  n := 1 / 2;\nEND;",
                "SELECT 1 FROM dual",
                "BEGIN p; END;",
            ]
        );
    }

    #[test]
    fn reads_trigger_timing() {
        assert_eq!(trigger_timing("CREATE TRIGGER t AFTER UPDATE OF name ON users BEGIN SELECT 1; END"), "AFTER UPDATE OF name");
        assert_eq!(trigger_timing("CREATE TRIGGER IF NOT EXISTS t\n  DELETE ON users BEGIN SELECT 1; END"), "BEFORE DELETE");
        assert_eq!(trigger_timing("CREATE TRIGGER v INSTEAD OF INSERT ON v BEGIN SELECT 1; END"), "INSTEAD OF INSERT");
    }

    #[test]
    fn drops_comment_only_segments() {
        assert_eq!(texts("-- just a note\n;;", Dialect::Sqlite), Vec::<&str>::new());
    }

    #[test]
    fn finds_the_statement_under_the_cursor() {
        let sql = "SELECT 1;\nSELECT 2;\n\nSELECT 3";
        let at = |offset| statement_at(sql, offset, Dialect::Sqlite).map(|r| &sql[r]);
        assert_eq!(at(0), Some("SELECT 1"));
        assert_eq!(at(4), Some("SELECT 1"));
        // Right after the first `;` on the same line: still the first.
        assert_eq!(at(9), Some("SELECT 1"));
        // Start of the second line.
        assert_eq!(at(10), Some("SELECT 2"));
        // The blank line between statements 2 and 3 belongs to statement 3.
        assert_eq!(at(20), Some("SELECT 3"));
        assert_eq!(at(sql.len()), Some("SELECT 3"));
    }

    #[test]
    fn cursor_after_last_semicolon_picks_last_statement() {
        let sql = "SELECT 1;\nSELECT 2;\n";
        assert_eq!(
            statement_at(sql, sql.len(), Dialect::Sqlite).map(|r| &sql[r]),
            Some("SELECT 2")
        );
        assert_eq!(statement_at("  ", 1, Dialect::Sqlite), None);
    }

    #[test]
    fn statements_kept_between_keys_match_a_fresh_look() {
        // Every segment at once, as `statement_at` used to.
        let fresh =
            |sql: &str, offset, dialect| pick(&mut segments(sql, dialect), &mut std::iter::empty(), sql, offset);
        let scripts = [
            (
                Dialect::Sqlite,
                "SELECT 1;\nSELECT 'a;é';\n-- note;\n\n\
                 CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1; END;\nSELECT 3",
            ),
            (Dialect::SqlServer, "SELECT 1\nGO\nSELECT [a;b];\nSELECT 3\ngo\n"),
            (Dialect::Oracle, "BEGIN\n  x := 1;\nEND;\n/\nSELECT 1 FROM dual;\n"),
            (Dialect::Postgres, "SELECT $$a;b$$;\nSELECT 2; /* c; */ SELECT 3;"),
            (Dialect::Mysql, "SELECT 'a\\';b'; # c;\nSELECT 2;"),
        ];
        let inserts = ["x", ";", "'", "\nGO\n", "--", "/", "\n", " END;", "O", "BEGIN ", "*/"];
        let mut seed = 7u64;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % below
        };
        for (dialect, script) in scripts {
            let mut kept = Statements::default();
            let mut text = script.to_string();
            for step in 0..400 {
                let mut at = random(text.len() + 1);
                while !text.is_char_boundary(at) {
                    at -= 1;
                }
                if step % 3 == 2 && at < text.len() {
                    text.remove(at);
                } else {
                    text.insert_str(at, inserts[random(inserts.len())]);
                }
                for offset in [at, at + 1, 0, text.len(), random(text.len() + 1)] {
                    if offset > text.len() || !text.is_char_boundary(offset) {
                        continue;
                    }
                    let expected = fresh(&text, offset, dialect);
                    assert_eq!(kept.at(&text, offset, dialect), expected, "{dialect:?} {text:?} at {offset}");
                    assert_eq!(statement_at(&text, offset, dialect), expected, "{dialect:?} {text:?} at {offset}");
                }
            }
        }
        // A `GO` stops being one when its line gets more.
        let mut kept = Statements::default();
        let sql = "SELECT 1\nGO\nSELECT 2";
        assert_eq!(kept.at(sql, sql.len(), Dialect::SqlServer).map(|r| &sql[r]), Some("SELECT 2"));
        let sql = "SELECT 1\nGO x\nSELECT 2";
        assert_eq!(kept.at(sql, sql.len(), Dialect::SqlServer).map(|r| &sql[r]), Some(sql));
        // A cursor inside a `GO` is no trouble.
        assert_eq!(statement_at("SELECT 1\nGO\n", 10, Dialect::SqlServer), Some(0..8));
    }

    #[test]
    fn utf8_is_safe() {
        let sql = "SELECT 'café;'; SELECT 'ü'";
        assert_eq!(texts(sql, Dialect::Sqlite), vec!["SELECT 'café;'", "SELECT 'ü'"]);
        for offset in 0..=sql.len() {
            if sql.is_char_boundary(offset) {
                statement_at(sql, offset, Dialect::Sqlite);
            }
        }
    }

    #[test]
    fn tells_reads_from_writes() {
        let ro = |sql| is_read_only(sql, Dialect::Postgres);
        assert!(ro("SELECT * FROM t; SHOW search_path; EXPLAIN SELECT 1"));
        assert!(ro("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(ro("  -- comment\n select 1"));
        assert!(!ro("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"));
        assert!(!ro("SELECT 1; DELETE FROM t"));
        assert!(!ro("SELECT * INTO backup FROM t"));
        assert!(!ro("UPDATE t SET a = 1"));
        assert!(!ro("TRUNCATE t"));
        assert!(is_read_only("PRAGMA table_info(t)", Dialect::Sqlite));
        assert!(!is_read_only("PRAGMA journal_mode = WAL", Dialect::Sqlite));
    }

    #[test]
    fn plain_queries_only_read_rows() {
        let plain = |sql| is_plain_query(sql, Dialect::Postgres);
        assert!(plain("SELECT * FROM t"));
        assert!(plain("(SELECT 1) UNION (SELECT 2)"));
        assert!(plain("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(plain("VALUES (1), (2)"));
        assert!(plain("TABLE t"));
        assert!(plain("SELECT replace(name, 'a', 'b'), 'insert into' FROM t -- update"));
        assert!(!plain("WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone"));
        assert!(!plain("SELECT * INTO t2 FROM t"));
        assert!(!plain("SELECT * FROM t FOR UPDATE"));
        assert!(!plain("INSERT INTO t SELECT 1"));
        assert!(!plain("SHOW search_path"));
        assert!(!plain("EXPLAIN SELECT 1"));
    }

    #[test]
    fn finds_updates_and_deletes_without_where() {
        let bare = |sql| lacks_where(sql, Dialect::Postgres);
        assert!(bare("update t set a = 1"));
        assert!(bare("SELECT 1; DELETE FROM t"));
        assert!(bare("WITH x AS (SELECT 1) DELETE FROM t"));
        assert!(bare("UPDATE t SET note = 'where'"));
        assert!(bare("DELETE FROM t -- WHERE id = 1"));
        assert!(!bare("UPDATE t SET a = 1 WHERE id = 2"));
        assert!(!bare("delete from t where id in (select id from u)"));
        assert!(!bare("SELECT * FROM t"));
        assert!(!bare("INSERT INTO t VALUES (1)"));
        assert!(!lacks_where("DEL key", Dialect::Redis));
    }

    #[test]
    fn formats_sql() {
        let formatted = format("select a,b from t where a=1");
        assert!(formatted.starts_with("SELECT"));
        assert!(formatted.contains("\nFROM"));
    }
}
