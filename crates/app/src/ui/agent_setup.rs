//! The agents on this Mac and whether TableMinus is among their MCP
//! servers, each with a button that adds it to the agent's own settings,
//! points it at the current address and token, or takes it out again.
//! Shown in Agent Activity and in Preferences → Agents.

use std::path::PathBuf;

use gpui_kit::{
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        h_flex, v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_mcp::clients::{Client, Status};

use super::toast::{Toast, ToastExt as _};
use crate::state::AppState;

pub struct AgentSetup {
    home: PathBuf,
    /// Each agent and where it stands; `None` while the settings are read.
    statuses: Option<Vec<(Client, Status)>>,
    /// The agent whose settings are being written.
    busy: Option<Client>,
    _read: Option<Task<()>>,
}

enum Change {
    Add,
    /// Point its entry at the current address, with the current token.
    Update,
    Remove,
}

impl AgentSetup {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let home = std::env::home_dir().unwrap_or_default();
        let mut this = Self { home, statuses: None, busy: None, _read: None };
        this.refresh(cx);
        this
    }

    /// Read the agents' settings again (in the background: Claude Code's
    /// can run to megabytes).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let home = self.home.clone();
        let read = cx.background_spawn(async move {
            let mut statuses: Vec<(Client, Status)> =
                Client::ALL.into_iter().map(|client| (client, client.status(&home))).collect();
            // Those on this Mac first.
            statuses.sort_by_key(|(_, status)| *status == Status::NotInstalled);
            statuses
        });
        self._read = Some(cx.spawn(async move |this, cx| {
            let statuses = read.await;
            this.update(cx, |this, cx| {
                this.statuses = Some(statuses);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Where the server is (or will be, once it is on).
    fn url(cx: &App) -> String {
        let activity = crate::agents::activity(cx).read(cx).url.clone();
        activity.unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", AppState::settings(cx).agents.port))
    }

    /// The token agents must send, when the server asks for one.
    fn token(cx: &App) -> Option<String> {
        AppState::settings(cx).agents.required_token().map(String::from)
    }

    fn change(&mut self, client: Client, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        let (home, url, token) = (self.home.clone(), Self::url(cx), Self::token(cx));
        self.busy = Some(client);
        cx.notify();
        let done = match change {
            Change::Add => format!("Added to {}. {}.", client.label(), client.takes_effect()),
            Change::Update => format!("Updated {}. {}.", client.label(), client.takes_effect()),
            Change::Remove => format!("Removed from {}", client.label()),
        };
        let write = cx.background_spawn(async move {
            match change {
                Change::Add | Change::Update => client.add(&home, &url, token.as_deref()),
                Change::Remove => client.remove(&home),
            }
            .map(|_| client.status(&home))
        });
        cx.spawn_in(window, async move |this, cx| {
            let written = write.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match written {
                    Ok(status) => {
                        if let Some(entry) = this.statuses.iter_mut().flatten().find(|(c, _)| *c == client) {
                            entry.1 = status;
                        }
                        window.push_toast(Toast::success(done), cx);
                    }
                    Err(err) => window.push_toast(
                        Toast::error(format!("{}: {}", client.label(), super::error_text(&err))),
                        cx,
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// A file's path with the home folder as `~`.
fn tilde(path: &std::path::Path, home: &std::path::Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn logo_path(client: Client) -> &'static str {
    match client {
        Client::ClaudeCode => "icons/clients/claude-code.svg",
        Client::Codex => "icons/clients/codex.svg",
        Client::Cursor => "icons/clients/cursor.svg",
        Client::Windsurf => "icons/clients/windsurf.svg",
        Client::Copilot => "icons/clients/copilot.svg",
        Client::Gemini => "icons/clients/gemini-cli.svg",
    }
}

impl Render for AgentSetup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (url, token) = (Self::url(cx), Self::token(cx));
        // Where an entry stands: at this address, and sending the token
        // when one is asked for (one it sends without being asked is
        // harmless).
        let current = |added: &str, sent: &Option<String>| added == url && (token.is_none() || *sent == token);
        let theme = cx.theme();
        let (muted, border, fill) = (theme.muted_foreground, theme.border, theme.foreground.opacity(0.025));
        let (success, warning, danger) = (theme.success, theme.warning, theme.danger);
        let statuses = self.statuses.clone().unwrap_or_default();
        let rows: Vec<AnyElement> = statuses.into_iter().enumerate().map(|(ix, (client, status))| {
            let busy = self.busy == Some(client);
            let path = tilde(&client.config_path(&self.home), &self.home);
            let (text, color): (SharedString, Hsla) = match &status {
                Status::NotInstalled => (format!("Not on {}", super::system::this_machine()).into(), muted),
                Status::Missing => (path.clone().into(), muted),
                Status::Added { url: added, token: sent } if current(added, sent) => {
                    (format!("Added · {path}").into(), success)
                }
                // At this address, so the token is what's off.
                Status::Added { url: added, .. } if *added == url => {
                    ("Added without the current token: update it".into(), warning)
                }
                Status::Added { .. } => ("Added for another address: update it".into(), warning),
                Status::Unreadable(why) => (why.clone().into(), danger),
            };
            let button = |id: &'static str, label: &'static str| {
                Button::new((id, ix)).small().label(label).loading(busy).disabled(self.busy.is_some())
            };
            let action = match &status {
                Status::NotInstalled => None,
                Status::Missing => Some(button("agent-add", "Add").on_click(
                    cx.listener(move |this, _, window, cx| this.change(client, Change::Add, window, cx)),
                )),
                Status::Added { url: added, token: sent } if current(added, sent) => Some(button("agent-remove", "Remove").ghost().on_click(
                    cx.listener(move |this, _, window, cx| this.change(client, Change::Remove, window, cx)),
                )),
                Status::Added { .. } => Some(button("agent-update", "Update").on_click(
                    cx.listener(move |this, _, window, cx| this.change(client, Change::Update, window, cx)),
                )),
                // Its file stays as it is: the lines to add by hand.
                Status::Unreadable(_) => {
                    let snippet = client.snippet(&url, token.as_deref());
                    Some(button("agent-copy", "Copy Settings").on_click(move |_, window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(snippet.clone()));
                        window.push_toast(Toast::success("Copied: add it to the agent's settings"), cx);
                    }))
                }
            };
            let installed = status != Status::NotInstalled;
            h_flex()
                .min_h(px(46.))
                .px_3()
                .py_2()
                .gap_3()
                .when(ix > 0, |this| this.border_t_1().border_color(border))
                .child(
                    div()
                        .size(px(24.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(white())
                        .border_1()
                        .border_color(black().opacity(0.10))
                        .child(img(logo_path(client)).size(px(18.)).object_fit(ObjectFit::Contain)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(div().text_sm().when(!installed, |d| d.text_color(muted)).child(client.label()))
                        .child(div().text_xs().text_color(color).truncate().child(text)),
                )
                .children(action)
                .into_any_element()
        }).collect();
        v_flex()
            .flex_shrink_0()
            .gap_1p5()
            .child(div().px_1().text_xs().font_semibold().text_color(muted).child(format!("Agents on {}", super::system::this_machine())))
            .child(
                v_flex()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .bg(fill)
                    .children(rows)
                    .when(self.statuses.is_none(), |this| {
                        this.child(div().px_3().py_3().text_xs().text_color(muted).child("Looking for agents…"))
                    }),
            )
            .child(div().px_1().text_xs().text_color(muted).child(
                "Add writes TableMinus into the agent's own MCP settings; everything else in them stays as it was.",
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::{Client, logo_path};
    use crate::assets::Assets;
    use gpui_kit::AssetSource;
    use std::collections::HashSet;

    #[test]
    fn every_client_has_a_distinct_bundled_logo() {
        let paths = Client::ALL.map(logo_path);
        assert_eq!(paths.iter().collect::<HashSet<_>>().len(), paths.len());
        for path in paths {
            assert!(Assets.load(path).unwrap().is_some(), "missing client logo {path}");
        }
    }
}
