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
/// Decline (on Production, or from another machine, it is looked at in
/// TableMinus). Before Agent Activity comes forward to ask.
pub fn agent_asks(call: &tm_mcp::Call, agent: &str, cx: &mut App) {
    if !AppState::settings(cx).notify_agents || !in_background(cx) {
        return;
    }
    let connection = call.connection.as_deref().unwrap_or("a connection");
    let body = match &call.subject {
        Some(sql) => one_line(sql, 200),
        None => call.tool.clone(),
    };
    let actions = if call.tag.is_guarded() || call.elsewhere.is_some() {
        Vec::new()
    } else {
        vec![
            SystemNotificationAction { id: ALLOW.into(), label: "Allow".into() },
            SystemNotificationAction { id: DECLINE.into(), label: "Decline".into() },
        ]
    };
    cx.show_system_notification(SystemNotification {
        tag: format!("{AGENT}{}", call.id).into(),
        title: format!("{agent} asks to change {connection}").into(),
        body: body.into(),
        actions,
    });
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
    fn statements_fit_on_a_line() {
        assert_eq!(one_line("UPDATE users\n   SET name = 'x'\nWHERE id = 1", 200), "UPDATE users SET name = 'x' WHERE id = 1");
        assert_eq!(one_line("abcdef", 3), "abc…");
    }
}
