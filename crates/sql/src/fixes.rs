//! Putting right a statement that named a table the database doesn't have:
//! which name it was, from the server's message; the tables it might have
//! meant; and the statement with that name changed.

use tm_core::Dialect;

use crate::complete::{Token, ident, spanned, wants_table};

/// The table a server's message says doesn't exist, without its schema.
///
/// - MySQL: `Table 'shop.user' doesn't exist`
/// - Postgres: `relation "user" does not exist`
/// - SQLite: `no such table: user`
/// - SQL Server: `Invalid object name 'user'.`
/// - ClickHouse: `Table default.user does not exist.`,
///   `Unknown table expression identifier 'user' …`
/// - DuckDB: `Catalog Error: Table with name user does not exist!`
pub fn missing_table(message: &str) -> Option<String> {
    let quoted = |after: &str, quote: char| -> Option<&str> {
        let rest = &message[message.find(after)? + after.len()..];
        Some(&rest[..rest.find(quote)?])
    };
    let word = |after: &str| -> Option<&str> {
        let rest = &message[message.find(after)? + after.len()..];
        let end = rest.find(|c: char| c.is_whitespace() || c == '!').unwrap_or(rest.len());
        Some(rest[..end].trim_end_matches('.'))
    };
    let name = if message.contains("doesn't exist") && message.contains("Table '") {
        quoted("Table '", '\'')
    } else if message.contains("does not exist") && message.contains("relation \"") {
        quoted("relation \"", '"')
    } else if message.contains("Invalid object name '") {
        quoted("Invalid object name '", '\'')
    } else if message.contains("Unknown table expression identifier '") {
        quoted("Unknown table expression identifier '", '\'')
    } else if message.contains("no such table: ") {
        word("no such table: ")
    } else if message.contains("Table with name ") {
        word("Table with name ")
    } else if message.contains("does not exist") && message.starts_with("Table ") {
        word("Table ")
    } else {
        None
    }?;
    let name = name.rsplit('.').next()?.trim_matches(['"', '`', '[', ']']);
    (!name.is_empty()).then(|| name.to_string())
}

/// Up to three of `names` close enough to `name` to be what was meant,
/// closest first: a letter or two out (`user` for `users`), two swapped,
/// or only the case different.
pub fn similar_names<'a>(name: &str, names: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let wanted: Vec<char> = name.to_lowercase().chars().collect();
    let mut close: Vec<(usize, &str)> = names
        .into_iter()
        .filter(|candidate| *candidate != name)
        .filter_map(|candidate| {
            let other: Vec<char> = candidate.to_lowercase().chars().collect();
            // A letter in four of the longer name, from one to three.
            let allowed = (wanted.len().max(other.len()) / 4).clamp(1, 3);
            let distance = distance(&wanted, &other);
            (distance <= allowed).then_some((distance, candidate))
        })
        .collect();
    close.sort();
    close.dedup_by_key(|(_, candidate)| *candidate);
    close.into_iter().take(3).map(|(_, candidate)| candidate).collect()
}

/// Edits from `a` to `b`: a letter added, dropped, changed, or two side by
/// side swapped.
fn distance(a: &[char], b: &[char]) -> usize {
    let mut rows = vec![vec![0; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=b.len() {
        rows[0][j] = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let change = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1).min(rows[i][j - 1] + 1).min(rows[i - 1][j - 1] + change);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// `sql` with the table `from` named `to` wherever it's used as a table:
/// after FROM, JOIN and the like, and before `.` as a qualifier. Quoted as
/// it was, or as `to` needs. `None` when `sql` doesn't use it so.
pub fn rename_table(sql: &str, dialect: Dialect, from: &str, to: &str) -> Option<String> {
    let tokens = spanned(sql, dialect)?;
    let plain: Vec<Token> = tokens.iter().map(|(token, _)| token.clone()).collect();
    let mut out = String::new();
    let mut copied = 0;
    let mut renamed_any = false;
    for (ix, (token, span)) in tokens.iter().enumerate() {
        let Token::Ident(name, quoted) = token else {
            continue;
        };
        if !name.eq_ignore_ascii_case(from) {
            continue;
        }
        let dot_before = ix > 0 && plain[ix - 1] == Token::Symbol('.');
        let as_table = if dot_before {
            // `schema.name` after FROM.
            ix >= 2 && matches!(plain[ix - 2], Token::Ident(..)) && wants_table(&plain[..ix - 2])
        } else {
            wants_table(&plain[..ix]) || plain.get(ix + 1) == Some(&Token::Symbol('.'))
        };
        if !as_table {
            continue;
        }
        let renamed = if *quoted {
            super::complete::quoted(to, char::from(sql.as_bytes()[span.start]), dialect)
        } else {
            ident(to, dialect)
        };
        out.push_str(&sql[copied..span.start]);
        out.push_str(&renamed);
        copied = span.end;
        renamed_any = true;
    }
    if !renamed_any {
        return None;
    }
    out.push_str(&sql[copied..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_missing_table_is_read_from_each_servers_words() {
        let read = |message: &str| missing_table(message);
        assert_eq!(read("Table 'core_db.user' doesn't exist").as_deref(), Some("user"));
        assert_eq!(read("relation \"user\" does not exist").as_deref(), Some("user"));
        assert_eq!(read("relation \"sales.usr\" does not exist").as_deref(), Some("usr"));
        assert_eq!(read("no such table: main.nope").as_deref(), Some("nope"));
        assert_eq!(read("Invalid object name 'dbo.user'.").as_deref(), Some("user"));
        assert_eq!(read("Table default.user does not exist.").as_deref(), Some("user"));
        assert_eq!(
            read("Unknown table expression identifier 'user' in scope SELECT * FROM user.").as_deref(),
            Some("user")
        );
        assert_eq!(
            read("Catalog Error: Table with name user does not exist!\nDid you mean \"users\"?").as_deref(),
            Some("user")
        );
        assert_eq!(read("column \"nmae\" does not exist"), None);
        assert_eq!(read("syntax error at or near \"FORM\""), None);
    }

    #[test]
    fn similar_names_are_a_letter_or_two_out() {
        let names = ["users", "user_roles", "orders", "Users", "audit_log"];
        assert_eq!(similar_names("user", names), ["Users", "users"]);
        assert_eq!(similar_names("oders", names), ["orders"]);
        assert_eq!(similar_names("usres", names), ["Users", "users"]);
        assert_eq!(similar_names("sresu", names), Vec::<&str>::new());
        // Only the case: Postgres folds what isn't quoted.
        assert_eq!(similar_names("users", ["users", "Users"]), ["Users"]);
        assert_eq!(similar_names("custmers", ["customers", "costumes"]), ["customers"]);
    }

    #[test]
    fn renaming_changes_the_table_not_strings_or_columns() {
        let rename = |sql: &str, dialect| rename_table(sql, dialect, "user", "users");
        assert_eq!(rename("SELECT * FROM `user`", Dialect::Mysql).as_deref(), Some("SELECT * FROM `users`"));
        assert_eq!(
            rename("SELECT user.id, u.user FROM user u WHERE name = 'user'", Dialect::Mysql).as_deref(),
            Some("SELECT users.id, u.user FROM users u WHERE name = 'user'")
        );
        assert_eq!(
            rename("SELECT * FROM shop.user JOIN orders ON true", Dialect::Postgres).as_deref(),
            Some("SELECT * FROM shop.users JOIN orders ON true")
        );
        assert_eq!(
            rename_table("select * from Usr", Dialect::Postgres, "usr", "Users").as_deref(),
            Some("select * from \"Users\"")
        );
        assert_eq!(rename("SELECT user FROM accounts", Dialect::Mysql), None);
        assert_eq!(rename("SELECT * FROM [user]", Dialect::SqlServer).as_deref(), Some("SELECT * FROM [users]"));
    }
}
