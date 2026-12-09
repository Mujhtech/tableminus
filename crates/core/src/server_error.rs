//! What a server said when it refused a request, apart from the way its
//! driver wraps it (`MySqlError { ERROR 1146 (42S02): … }`, `db error:
//! ERROR: …`), so it can be shown as the server put it.

use std::fmt;

/// A server's error: its message, and the codes it gave beside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerError {
    /// What went wrong, in the server's words.
    pub message: String,
    /// The engine's own code: MySQL's 1146, SQL Server's 208, ClickHouse's
    /// 60 UNKNOWN_TABLE.
    pub code: Option<String>,
    /// The SQLSTATE, where the engine gives one: 42S02, 42P01.
    pub state: Option<String>,
    /// More about it, and what might put it right (Postgres).
    pub detail: Option<String>,
    pub hint: Option<String>,
}

impl ServerError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), ..Self::default() }
    }

    /// Its message and any detail and hint without the spaces some servers
    /// leave around them.
    pub fn trimmed(mut self) -> Self {
        for text in [Some(&mut self.message), self.detail.as_mut(), self.hint.as_mut()].into_iter().flatten() {
            let trimmed = text.trim();
            if trimmed.len() != text.len() {
                *text = trimmed.to_string();
            }
        }
        self
    }

    /// Its codes, for a line of their own: "Error 1146 · SQLSTATE 42S02".
    pub fn codes(&self) -> Option<String> {
        let codes: Vec<String> = [
            self.code.as_ref().map(|code| format!("Error {code}")),
            self.state.as_ref().map(|state| format!("SQLSTATE {state}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!codes.is_empty()).then(|| codes.join(" · "))
    }

    /// All it says, for copying or asking about: the message, its codes,
    /// and the detail and hint on lines of their own.
    pub fn full_text(&self) -> String {
        let mut text = self.message.clone();
        if let Some(codes) = self.codes() {
            text.push_str(&format!(" ({codes})"));
        }
        for (label, line) in [("Detail", &self.detail), ("Hint", &self.hint)] {
            if let Some(line) = line {
                text.push_str(&format!("\n{label}: {line}"));
            }
        }
        text
    }

    /// ClickHouse's answer to a request it refused: `Code: 60. DB::Exception:
    /// Unknown table … (UNKNOWN_TABLE) (version 24.8.4.13 (official build))`.
    pub fn from_clickhouse(text: &str) -> Self {
        let text = text.trim();
        let Some((number, rest)) = text.strip_prefix("Code: ").and_then(|rest| rest.split_once(". ")) else {
            return Self::new(text);
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Self::new(text);
        }
        let mut message = rest.strip_prefix("DB::Exception: ").unwrap_or(rest).trim();
        if let Some(at) = message.rfind(" (version ") {
            message = message[..at].trim_end();
        }
        // The code's name closes the message, in capitals.
        let mut code = number.to_string();
        if let Some(open) = message.rfind(" (")
            && let Some(name) = message[open + 2..].strip_suffix(')')
            && !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            code = format!("{number} {name}");
            message = message[..open].trim_end();
        }
        Self { message: message.to_string(), code: Some(code), ..Self::default() }
    }
}

/// Just the message: whatever wraps it in a chain says the rest.
impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServerError {}

static ERROR_TEXT: std::sync::OnceLock<fn(&anyhow::Error) -> String> = std::sync::OnceLock::new();

/// How errors read to a person, as the app words them: [`error_text`]
/// uses it. Crates that can't see the drivers word errors through it.
pub fn set_error_text(describe: fn(&anyhow::Error) -> String) {
    ERROR_TEXT.set(describe).ok();
}

/// `err` and its causes on one line, as the app has them read (a driver's
/// "DriverError { … }" in plain words); as `{:#}` writes them until the
/// app says how.
pub fn error_text(err: &anyhow::Error) -> String {
    match ERROR_TEXT.get() {
        Some(describe) => describe(err),
        None => format!("{err:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_full_text_name_what_the_server_gave() {
        let error = ServerError {
            message: "Table 'shop.user' doesn't exist".into(),
            code: Some("1146".into()),
            state: Some("42S02".into()),
            ..Default::default()
        };
        assert_eq!(error.codes().as_deref(), Some("Error 1146 · SQLSTATE 42S02"));
        assert_eq!(error.to_string(), "Table 'shop.user' doesn't exist");
        assert_eq!(error.full_text(), "Table 'shop.user' doesn't exist (Error 1146 · SQLSTATE 42S02)");

        let error = ServerError {
            message: "relation \"user\" does not exist".into(),
            state: Some("42P01".into()),
            hint: Some("Perhaps you meant to reference the table \"users\".".into()),
            ..Default::default()
        };
        assert_eq!(
            error.full_text(),
            "relation \"user\" does not exist (SQLSTATE 42P01)\nHint: Perhaps you meant to reference the table \"users\"."
        );
        assert_eq!(ServerError::new("no such table").codes(), None);
        assert_eq!(ServerError::new(" unknown command 'FOO' ").trimmed().message, "unknown command 'FOO'");
    }

    #[test]
    fn clickhouse_errors_lose_their_frame() {
        let error = ServerError::from_clickhouse(
            "Code: 60. DB::Exception: Unknown table expression identifier 'user' in scope SELECT * FROM user. \
             (UNKNOWN_TABLE) (version 24.8.4.13 (official build))\n",
        );
        assert_eq!(error.message, "Unknown table expression identifier 'user' in scope SELECT * FROM user.");
        assert_eq!(error.code.as_deref(), Some("60 UNKNOWN_TABLE"));

        let error = ServerError::from_clickhouse("Code: 62. DB::Exception: Syntax error");
        assert_eq!((error.message.as_str(), error.code.as_deref()), ("Syntax error", Some("62")));

        let error = ServerError::from_clickhouse("Authentication failed");
        assert_eq!((error.message.as_str(), error.code), ("Authentication failed", None));
    }
}
