//! macOS notifications for what happens while TableMinus is in the
//! background: a long query finishing, or an agent asking to change data.
//! (A build run outside the app bundle shows none: macOS allows them only
//! to bundled apps.)

use std::time::Duration;

use gpui_kit::{App, SystemNotification, SystemNotificationAction, Window};

use crate::{agents::Reply, state::AppState};

/// Queries that run this long are worth a notification.
pub const LONG_QUERY: Duration = Duration::from_secs(5);

/// Tags: what a notification is about, so its answer finds its way back.
const QUERY: &str = "query:";
const AGENT: &str = "agent-ask:";
const ALLOW: &str = "allow";
const DECLINE: &str = "decline";

/// Answer agents from their notifications' buttons, and bring the window a
/// notification is about forward when it is clicked.
pub fn init(cx: &mut App) {
    cx.on_system_notification_response(|response, cx| {
        if let Some(call) = response.tag.strip_prefix(AGENT).and_then(|id| id.parse::<u64>().ok()) {
            let reply = match response.action_id.as_deref() {
                Some(ALLOW) => Some(Reply::Allow),
                Some(DECLINE) => Some(Reply::Decline),
                _ => None,
            };
            if let Some(reply) = reply {
                crate::agents::activity(cx).update(cx, |activity, cx| {
                    activity.answer(call, reply);
                    cx.notify();
                });
                return;
            }
            cx.activate(true);
            crate::open_agents(cx);
            return;
        }
        cx.activate(true);
        if let Some(id) = response.tag.strip_prefix(QUERY).and_then(|id| id.parse::<u64>().ok()) {
            let window = cx.windows().into_iter().find(|w| w.window_id().as_u64() == id);
            if let Some(window) = window {
                window.update(cx, |_, window, _| window.activate_window()).ok();
            }
        }
    });
}

/// No window of TableMinus has the focus.
fn in_background(cx: &mut App) -> bool {
    !cx.windows().into_iter().any(|w| w.update(cx, |_, window, _| window.is_window_active()).unwrap_or(false))
}

/// A query that took `elapsed` in `window` on `connection` finished,
/// `summary` saying how: a notification when it was long and the window
/// isn't in front, as Preferences allow.
pub fn query_finished(connection: &str, ok: bool, summary: &str, elapsed: Duration, window: &Window, cx: &mut App) {
    if !AppState::settings(cx).notify_queries || elapsed < LONG_QUERY || window.is_window_active() {
        return;
    }
    let title = if ok { format!("Query finished on {connection}") } else { format!("Query failed on {connection}") };
    cx.show_system_notification(SystemNotification {
        tag: format!("{QUERY}{}", window.window_handle().window_id().as_u64()).into(),
        title: title.into(),
        body: summary.to_string().into(),
        actions: Vec::new(),
    });
}

/// An agent asks to make the change `call` would: a notification while
/// TableMinus is in the background, as Preferences allow, with Allow and
/// Decline (a change on Production, or anything from another machine, is
/// looked at in TableMinus). Before Agent Activity comes forward to ask.
pub fn agent_asks(call: &tm_mcp::Call, agent: &str, cx: &mut App) {
    if !AppState::settings(cx).notify_agents || !in_background(cx) {
        return;
    }
    let (title, body) = asked(call, agent);
    // A metric only reads, and feedback only opens the browser, Production
    // or not.
    let harmless = matches!(call.tool.as_str(), "add_metric" | "update_metric" | "remove_metric" | "send_feedback");
    let actions = if (call.tag.is_guarded() && !harmless) || call.elsewhere.is_some() {
        Vec::new()
    } else {
        vec![
            SystemNotificationAction { id: ALLOW.into(), label: "Allow".into() },
            SystemNotificationAction { id: DECLINE.into(), label: "Decline".into() },
        ]
    };
    cx.show_system_notification(SystemNotification {
        tag: format!("{AGENT}{}", call.id).into(),
        title: title.into(),
        body: body.into(),
        actions,
    });
}

/// What an agent's ask says: what it wants, and the SQL or what it would
/// make.
fn asked(call: &tm_mcp::Call, agent: &str) -> (String, String) {
    let connection = call.connection.as_deref().unwrap_or("a connection");
    let subject = call.subject.as_deref().unwrap_or(&call.tool);
    match call.tool.as_str() {
        // The connection is the one its tables come from, which stays as
        // it is.
        "create_database" => (format!("{agent} asks for a disposable database"), one_line(subject, 200)),
        "drop_database" => (format!("{agent} asks to remove {connection}"), "Its data goes with it".into()),
        // The issue's title; Allow opens it on GitHub, where it's submitted.
        "send_feedback" => {
            let title = subject.lines().next().unwrap_or_default();
            (format!("{agent} asks to send feedback to TableMinus's developers"), one_line(title, 200))
        }
        // What it is and where, then its SQL; for a change or removal,
        // what happens to which.
        "add_metric" | "update_metric" | "remove_metric" => {
            let (what, sql) = subject.split_once('\n').unwrap_or((subject, ""));
            let what = what.trim_start_matches("--").trim();
            match call.tool.as_str() {
                "add_metric" => {
                    (format!("{agent} asks to add to the boards of {connection}"), one_line(&format!("{what}: {sql}"), 200))
                }
                "update_metric" => (format!("{agent} asks to change a metric on the boards of {connection}"), one_line(what, 200)),
                _ => (format!("{agent} asks to remove a metric from the boards of {connection}"), one_line(what, 200)),
            }
        }
        _ => (format!("{agent} asks to change {connection}"), one_line(subject, 200)),
    }
}

/// `text` on one line, at most `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_say_what_they_are_for() {
        let call = |tool: &str, subject: &str| tm_mcp::Call {
            id: 1,
            session: "s".into(),
            tool: tool.into(),
            connection: Some("Shop".into()),
            driver: None,
            tag: tm_core::Tag::Production,
            subject: Some(subject.into()),
            changes: tool == "run_query",
            elsewhere: None,
        };
        let metric = call("add_metric", "-- Bar chart \"Sales\" on Board 1\nSELECT day, sum(total)\n  FROM orders");
        let told = ("Claude asks to add to the boards of Shop".into(), "Bar chart \"Sales\" on Board 1: SELECT day, sum(total) FROM orders".into());
        assert_eq!(asked(&metric, "Claude"), told);
        let database = call("create_database", "A disposable PostgreSQL database for a day, with the tables of Shop (no rows)");
        assert_eq!(asked(&database, "Claude").0, "Claude asks for a disposable database");
        assert_eq!(asked(&call("run_query", "DELETE FROM orders"), "Claude").0, "Claude asks to change Shop");
        let removal = call("remove_metric", "-- Remove your bar chart \"Sales\" from Board 1\nSELECT day, sum(total) FROM orders");
        let told = ("Claude asks to remove a metric from the boards of Shop".into(), "Remove your bar chart \"Sales\" from Board 1".into());
        assert_eq!(asked(&removal, "Claude"), told);
        let feedback = call("send_feedback", "Sorting by a date sorts as text\n\nIn a table tab, …");
        let told = ("Claude asks to send feedback to TableMinus's developers".into(), "Sorting by a date sorts as text".into());
        assert_eq!(asked(&feedback, "Claude"), told);
    }

    #[test]
    fn statements_fit_on_a_line() {
        assert_eq!(one_line("UPDATE users\n   SET name = 'x'\nWHERE id = 1", 200), "UPDATE users SET name = 'x' WHERE id = 1");
        assert_eq!(one_line("abcdef", 3), "abc…");
    }
}
