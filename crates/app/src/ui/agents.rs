//! The Agent Activity window (⌘⇧M): the local MCP server's address and
//! switch, the agents connected, and what each is doing as it happens. A
//! change an agent wants to make waits here to be allowed or declined.

use std::time::{Duration, SystemTime};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        spinner::Spinner,
        switch::Switch,
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_mcp::Outcome;
use tm_store::{AgentChanges, AgentSettings};

use super::toast::{Toast, ToastExt as _};
use crate::{
    agents::{self, Activity, AgentEntry, CallEntry, CallState, Reply},
    state::AppState,
};

pub const WIDTH: f32 = 900.;
pub const HEIGHT: f32 = 620.;
/// The newest calls listed; older ones are kept but not drawn.
const SHOWN: usize = 200;
const CHANGES: [AgentChanges; 3] = [AgentChanges::Never, AgentChanges::Ask, AgentChanges::Allow];

pub struct AgentsView {
    activity: Entity<Activity>,
    /// The session whose calls show; every agent's when `None`.
    agent: Option<String>,
    /// The call whose details show.
    selected: Option<u64>,
    /// How to connect an agent, shown in place of the calls.
    help: bool,
    /// The agents on this Mac, for that page.
    setup: Entity<super::agent_setup::AgentSetup>,
    drag: super::chrome::WindowDrag,
    _observe: Subscription,
    _tick: Task<()>,
}

impl AgentsView {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let activity = agents::activity(cx);
        let observe = cx.observe(&activity, |_, _, cx| cx.notify());
        // "Running 4 s" and "3 min ago" move on: every second while a call
        // runs, else every half minute.
        let tick = cx.spawn(async move |this, cx| {
            let mut ticks = 0u64;
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                ticks += 1;
                let open = this.update(cx, |this, cx| {
                    if this.activity.read(cx).connected().1 || ticks % 30 == 0 {
                        cx.notify();
                    }
                });
                if open.is_err() {
                    break;
                }
            }
        });
        let setup = cx.new(super::agent_setup::AgentSetup::new);
        Self {
            activity,
            agent: None,
            selected: None,
            help: false,
            setup,
            drag: Default::default(),
            _observe: observe,
            _tick: tick,
        }
    }

    fn save(&mut self, change: impl FnOnce(&mut AgentSettings), window: &mut Window, cx: &mut Context<Self>) {
        let mut settings = AppState::settings(cx);
        change(&mut settings.agents);
        if let Err(err) = AppState::set_settings(settings, cx) {
            window.push_toast(Toast::error(format!("Could not save: {}", super::error_text(&err))), cx);
        }
        cx.notify();
    }

    fn copy(&self, text: String, what: &str, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_toast(Toast::success(format!("Copied {what}")), cx);
    }

    fn answer(&mut self, call: u64, reply: Reply, cx: &mut Context<Self>) {
        self.activity.update(cx, |activity, cx| {
            activity.answer(call, reply);
            cx.notify();
        });
    }
}

impl Render for AgentsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = AppState::settings(cx).agents;
        let buttons = super::chrome::window_buttons(None, window, cx);
        let theme = cx.theme();
        let title_bar = self.drag.area(
            h_flex()
                .id("agents-bar")
                .h(px(super::chrome::BAR_HEIGHT))
                .flex_shrink_0()
                .relative()
                .justify_center()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.title_bar)
                .text_sm()
                .font_semibold()
                .child("Agent Activity")
                .child(div().absolute().top_0().right_0().h_full().child(buttons)),
        );
        let activity = self.activity.read(cx);
        let body = if !settings.enabled {
            self.render_off(cx)
        } else {
            h_flex()
                .flex_1()
                .min_h_0()
                .items_stretch()
                .child(self.render_agents(activity, cx))
                .child(self.render_calls(activity, &settings, cx))
                .into_any_element()
        };
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .relative()
            .child(title_bar)
            .child(self.render_status(activity, &settings, cx))
            .child(body)
            .children(super::toast::layer(window, cx))
    }
}

impl AgentsView {
    /// Whether the server runs and where; what agents may change; the switch.
    fn render_status(&self, activity: &Activity, settings: &AgentSettings, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (dot, text): (Hsla, AnyElement) = match (&activity.url, &activity.error) {
            (Some(url), _) => (
                theme.green,
                h_flex()
                    .gap_1()
                    .child("Listening on")
                    .child(div().font_family(theme.mono_font_family.clone()).text_color(theme.foreground).child(url.clone()))
                    .into_any_element(),
            ),
            (None, Some(error)) => (theme.danger, div().text_color(theme.danger).child(format!("Not running: {error}")).into_any_element()),
            (None, None) => (theme.muted_foreground, div().child("Off: agents can't connect").into_any_element()),
        };
        let changes_ix = CHANGES.iter().position(|c| *c == settings.changes).unwrap_or(1);
        h_flex()
            .flex_shrink_0()
            .h(px(40.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(div().size(px(8.)).rounded_full().bg(dot))
            .child(text)
            .when_some(activity.url.clone(), |this, url| {
                this.child(
                    Button::new("agents-copy-url")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .accessibility_label("Copy local address")
                        .tooltip("Copy local address")
                        .on_click(cx.listener(move |this, _, window, cx| this.copy(url.clone(), "the address", window, cx))),
                )
                .when_some(activity.tailnet_url.clone(), |this, far| {
                    this.child(
                        Button::new("agents-copy-tailnet")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label("Tailnet")
                            .accessibility_label("Copy tailnet address")
                            .tooltip(format!("Agents on your other machines connect at {far}. Click to copy it."))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.copy(far.clone(), "the tailnet address", window, cx)
                            })),
                    )
                })
                .child(
                    Button::new("agents-help")
                        .ghost()
                        .xsmall()
                        .label("Connect an agent")
                        .selected(self.help)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.help = !this.help;
                            if this.help {
                                this.setup.update(cx, |setup, cx| setup.refresh(cx));
                            }
                            cx.notify();
                        })),
                )
            })
            .child(div().flex_1())
            .child(div().text_xs().child("Changes"))
            .child(
                TabBar::new("agents-changes")
                    .segmented()
                    .xsmall()
                    .child(Tab::new().label("Read only"))
                    .child(Tab::new().label("Ask"))
                    .child(Tab::new().label("Allow"))
                    .selected_index(changes_ix)
                    .on_click(cx.listener(|this, ix: &usize, window, cx| this.save(|s| s.changes = CHANGES[*ix], window, cx))),
            )
            .child(
                Switch::new("agents-on")
                    .small()
                    .checked(settings.enabled)
                    .tooltip(format!("Let agents on {} connect", super::system::this_machine()))
                    .on_click(cx.listener(|this, on: &bool, window, cx| this.save(|s| s.enabled = *on, window, cx))),
            )
    }

    /// The server is off: what turning it on does.
    fn render_off(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_3()
            .px(px(80.))
            .child(Icon::new(IconName::Bot).size(px(40.)).text_color(theme.muted_foreground))
            .child(div().text_lg().font_semibold().child("Let agents use your databases"))
            .child(
                div()
                    .max_w(px(460.))
                    .text_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Agents on {}, such as Claude Code and Cursor, connect to TableMinus over MCP to list \
                         your connections, read schemas, run SQL and put metrics on your boards. Passwords stay \
                         here, and you watch every call in this window.",
                        super::system::this_machine()
                    )),
            )
            .child(
                Button::new("agents-turn-on")
                    .primary()
                    .label("Turn On")
                    .on_click(cx.listener(|this, _, window, cx| this.save(|s| s.enabled = true, window, cx))),
            )
            .into_any_element()
    }

    /// The agents that connected: who, and what they are up to.
    fn render_agents(&self, activity: &Activity, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let row = |id: ElementId, selected: bool| {
            h_flex()
                .id(id)
                .mx_1p5()
                .px_2()
                .py_1p5()
                .gap_2()
                .rounded(px(6.))
                .when(selected, |this| this.bg(theme.secondary_active))
                .when(!selected, |this| this.hover(|this| this.bg(theme.secondary_hover)))
        };
        let all = row("agents-all".into(), self.agent.is_none())
            .child(Icon::new(IconName::Activity).small().text_color(theme.muted_foreground))
            .child(div().flex_1().text_sm().child("All activity"))
            .child(div().text_xs().text_color(theme.muted_foreground).child(activity.calls.len().to_string()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.agent = None;
                cx.notify();
            }));
        let agents = activity.agents.iter().enumerate().map(|(ix, entry)| {
            let session = entry.agent.session.clone();
            let selected = self.agent.as_deref() == Some(session.as_str());
            let (status, color) = agent_status(activity, entry, cx);
            row(("agent", ix).into(), selected)
                .items_start()
                .child(
                    div()
                        .mt_0p5()
                        .size(px(26.))
                        .flex_shrink_0()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(if entry.gone { theme.secondary } else { theme.primary.opacity(0.14) })
                        .child(
                            Icon::new(IconName::Bot)
                                .small()
                                .text_color(if entry.gone { theme.muted_foreground } else { theme.primary }),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            h_flex()
                                .gap_1()
                                .child(div().text_sm().truncate().when(entry.gone, |d| d.text_color(theme.muted_foreground)).child(entry.agent.label().to_string()))
                                .when(!entry.agent.version.is_empty(), |this| {
                                    this.child(div().text_xs().text_color(theme.muted_foreground).child(entry.agent.version.clone()))
                                }),
                        )
                        .child(div().text_xs().text_color(color).child(status))
                        .when(!entry.allowed.is_empty(), |this| {
                            let session = entry.agent.session.clone();
                            this.child(
                                h_flex()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .child(Icon::new(IconName::Pencil).xsmall())
                                    .child(div().truncate().child(format!("May change {}", entry.allowed.join(", "))))
                                    .child(
                                        Button::new(("agent-revoke", ix))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::X)
                                            .tooltip("Ask again before its changes")
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                agents::revoke(&session, cx);
                                            }),
                                    ),
                            )
                        }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.agent = if this.agent.as_deref() == Some(session.as_str()) { None } else { Some(session.clone()) };
                    cx.notify();
                }))
        });
        v_flex()
            .w(px(236.))
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(section("Agents", activity.connected().0, cx).px_3())
            .child(all)
            .child(
                v_flex()
                    .id("agents-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .gap_0p5()
                    .pb_2()
                    .children(agents)
                    .when(activity.agents.is_empty(), |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("None yet. An agent shows here once it connects."),
                        )
                    }),
            )
    }

    /// Changes waiting for an answer, then every call, newest first, and
    /// the selected one's details.
    fn render_calls(&self, activity: &Activity, settings: &AgentSettings, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let shown: Vec<&CallEntry> = activity
            .calls
            .iter()
            .rev()
            .filter(|c| self.agent.as_deref().is_none_or(|s| c.call.session == s))
            .take(SHOWN)
            .collect();
        let asking: Vec<&CallEntry> = shown.iter().copied().filter(|c| matches!(c.state, CallState::Asking { .. })).collect();
        let selected = self.selected.and_then(|id| activity.calls.iter().find(|c| c.call.id == id));
        let empty = activity.calls.is_empty();
        v_flex()
            .flex_1()
            .min_w_0()
            .child(
                section("Activity", shown.len(), cx)
                    .px_3()
                    .child(div().flex_1())
                    .when(!empty, |this| {
                        this.child(
                            Button::new("agents-clear")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Trash)
                                .tooltip("Clear finished calls")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected = None;
                                    this.activity.update(cx, |activity, cx| {
                                        activity.clear();
                                        cx.notify();
                                    });
                                })),
                        )
                    }),
            )
            .children(asking.into_iter().map(|entry| self.render_ask(entry, cx)))
            .map(|this| {
                if self.help || empty {
                    let far = activity.tailnet_url.as_deref();
                    this.child(render_help(activity.url.as_deref(), far, settings.port, &self.setup, cx))
                } else {
                    this.child(
                        v_flex()
                            .id("agents-calls")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .children(shown.iter().map(|entry| self.render_call(entry, cx))),
                    )
                }
            })
            .when_some(selected, |this, entry| this.child(self.render_details(entry, cx)))
            .when(!empty && !self.help && selected.is_none(), |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .px_3()
                        .py_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Select a call to see its SQL and the rows the agent got back."),
                )
            })
    }

    /// A change waiting for the user, with Decline and Allow.
    fn render_ask(&self, entry: &CallEntry, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let id = entry.call.id;
        let metric = matches!(entry.call.tool.as_str(), "add_metric" | "update_metric" | "remove_metric");
        let feedback = entry.call.tool == "send_feedback";
        // A metric only reads, Production or not, and feedback only opens
        // the browser.
        let production = entry.call.tag.is_guarded() && !metric && !feedback;
        let for_session = matches!(entry.state, CallState::Asking { for_session: true, .. });
        let connection = entry.call.connection.clone().unwrap_or_default();
        let (wants, place) = match entry.call.tool.as_str() {
            // The connection is the one its tables come from.
            "create_database" => ("wants a disposable database", "from"),
            "drop_database" => ("wants to remove a disposable database", ""),
            "add_metric" => ("wants to add to a metrics board", "of"),
            "update_metric" => ("wants to change a metric on the boards", "of"),
            "remove_metric" => ("wants to remove a metric from the boards", "of"),
            "send_feedback" => ("wants to send feedback", "about"),
            _ => ("wants to change data", "on"),
        };
        let session_tip = match metric {
            true => format!("Let {} change the boards of {connection} until it disconnects", entry.agent),
            false => format!("Allow {}'s changes on {connection} until it disconnects", entry.agent),
        };
        v_flex()
            .flex_shrink_0()
            .mx_3()
            .mb_2()
            .p_3()
            .gap_2()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.warning.opacity(0.5))
            .bg(theme.warning.opacity(0.08))
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(Icon::new(IconName::TriangleAlert).small().text_color(theme.warning))
                    .child(div().font_semibold().child(format!("{} {wants}", entry.agent)))
                    .when(entry.call.connection.is_some(), |this| {
                        let place = (!place.is_empty()).then(|| div().text_color(theme.muted_foreground).child(place));
                        this.children(place).child(connection_label(&entry.call, cx))
                    })
                    // Feedback doesn't touch the connection it's about.
                    .when_some(super::workspace::tag_color(entry.call.tag, cx).filter(|_| !feedback), |this, color| {
                        this.child(super::connections::tag_chip(entry.call.tag.label(), color))
                    }),
            )
            .child(
                div()
                    .id(("ask-sql", id as usize))
                    .max_h(px(120.))
                    .overflow_y_scroll()
                    .p_2()
                    .rounded(px(6.))
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .child(subject(entry, cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "Asked {}. {}",
                                ago(entry.started),
                                match entry.call.tool.as_str() {
                                    "add_metric" => "It's added only if you allow it.",
                                    "update_metric" => "It changes only if you allow it.",
                                    "remove_metric" => "It's removed only if you allow it.",
                                    "send_feedback" => "Nothing is sent until you submit it on GitHub.",
                                    _ => "It runs only if you allow it.",
                                }
                            )),
                    )
                    .child(
                        Button::new(("ask-decline", id as usize))
                            .small()
                            .outline()
                            .label("Decline")
                            .on_click(cx.listener(move |this, _, _, cx| this.answer(id, Reply::Decline, cx))),
                    )
                    .when(for_session, |this| {
                        this.child(
                            Button::new(("ask-session", id as usize))
                                .small()
                                .outline()
                                .label("Allow for Session")
                                .tooltip(session_tip.clone())
                                .on_click(cx.listener(move |this, _, _, cx| this.answer(id, Reply::ForSession, cx))),
                        )
                    })
                    .child(
                        Button::new(("ask-allow", id as usize))
                            .small()
                            .map(|b| if production { b.danger() } else { b.primary() })
                            .label(match (production, feedback) {
                                (true, _) => "Allow on Production",
                                (_, true) => "Open on GitHub",
                                _ => "Allow",
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.answer(id, Reply::Allow, cx))),
                    ),
            )
            .into_any_element()
    }

    /// One call: when, which agent, what, where, and how it went.
    fn render_call(&self, entry: &CallEntry, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let id = entry.call.id;
        let selected = self.selected == Some(id);
        let (tool, icon) = tool_name(&entry.call.tool);
        h_flex()
            .id(("call", id as usize))
            .flex_shrink_0()
            .h(px(34.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .text_sm()
            .when(selected, |this| this.bg(theme.secondary_active))
            .when(!selected, |this| this.hover(|this| this.bg(theme.secondary_hover)))
            .child(
                div()
                    .w(px(58.))
                    .flex_shrink_0()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(super::console::clock(entry.started)),
            )
            .when(self.agent.is_none(), |this| {
                this.child(div().w(px(96.)).flex_shrink_0().truncate().text_color(theme.muted_foreground).child(entry.agent.clone()))
            })
            .child(
                h_flex()
                    .w(px(116.))
                    .flex_shrink_0()
                    .gap_1p5()
                    .child(Icon::new(icon).small().text_color(if entry.call.changes { theme.warning } else { theme.muted_foreground }))
                    .child(div().truncate().child(tool)),
            )
            .when(entry.call.connection.is_some(), |this| this.child(div().max_w(px(150.)).flex_shrink_0().child(connection_label(&entry.call, cx))))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(one_line(entry.call.subject.as_deref().unwrap_or_default())),
            )
            .child(div().flex_shrink_0().child(call_status(entry, cx)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = if this.selected == Some(id) { None } else { Some(id) };
                cx.notify();
            }))
            .into_any_element()
    }

    /// The selected call in full: its SQL, and the rows or the error.
    fn render_details(&self, entry: &CallEntry, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (tool, _) = tool_name(&entry.call.tool);
        let subject = entry.call.subject.clone().unwrap_or_default();
        let copied = if entry.call.tool == "send_feedback" { "the issue" } else { "the SQL" };
        let outcome = match &entry.state {
            CallState::Done(outcome) => Some(outcome),
            _ => None,
        };
        let mono = theme.mono_font_family.clone();
        v_flex()
            .flex_shrink_0()
            .h(px(250.))
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .text_sm()
                    .child(div().font_semibold().child(tool))
                    .when(entry.call.connection.is_some(), |this| this.child(connection_label(&entry.call, cx)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} · {}", entry.agent, super::console::clock(entry.started))),
                    )
                    .child(div().flex_1())
                    .when(!subject.is_empty(), |this| {
                        let text = subject.clone();
                        this.child(
                            Button::new("details-copy")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .tooltip("Copy")
                                .on_click(cx.listener(move |this, _, window, cx| this.copy(text.clone(), copied, window, cx))),
                        )
                    })
                    .child(
                        Button::new("details-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected = None;
                                cx.notify();
                            })),
                    ),
            )
            .when(!subject.is_empty(), |this| {
                this.child(
                    div()
                        .id("details-subject")
                        .flex_shrink_0()
                        .max_h(px(72.))
                        .overflow_y_scroll()
                        .mx_3()
                        .p_2()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .font_family(mono.clone())
                        .text_xs()
                        .child(subject.clone()),
                )
            })
            .child(match outcome {
                None => div()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(if matches!(entry.state, CallState::Asking { .. }) { "Waiting for you to allow it." } else { "Running…" })
                    .into_any_element(),
                Some(outcome) if !outcome.ok => div()
                    .id("details-error")
                    .flex_1()
                    .overflow_y_scroll()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(outcome.summary.clone())
                    .into_any_element(),
                Some(outcome) => render_preview(outcome, cx),
            })
    }
}

/// A small heading with a count.
fn section(title: &str, count: usize, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_shrink_0()
        .h(px(32.))
        .gap_1p5()
        .text_xs()
        .font_semibold()
        .text_color(theme.muted_foreground)
        .child(title.to_uppercase())
        .child(div().font_normal().child(count.to_string()))
}

/// What an agent is up to, and in what colour.
fn agent_status(activity: &Activity, entry: &AgentEntry, cx: &App) -> (String, Hsla) {
    let theme = cx.theme();
    let session = entry.agent.session.as_str();
    if entry.gone {
        return ("Disconnected".into(), theme.muted_foreground);
    }
    if activity.calls.iter().any(|c| c.call.session == session && matches!(c.state, CallState::Asking { .. })) {
        return ("Waiting for you".into(), theme.warning);
    }
    if activity.busy(session) {
        return ("Working…".into(), theme.primary);
    }
    let text = match entry.calls {
        0 => format!("Connected {}", ago(entry.since)),
        1 => format!("{} · 1 call", capitalize(&ago(entry.last))),
        n => format!("{} · {n} calls", capitalize(&ago(entry.last))),
    };
    (text, theme.muted_foreground)
}

/// How a call is going: a spinner, waiting, or its result.
fn call_status(entry: &CallEntry, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let line = |icon: Option<Icon>, text: String, color: Hsla| {
        h_flex().gap_1().text_xs().text_color(color).children(icon).child(text).into_any_element()
    };
    match &entry.state {
        CallState::Running => h_flex()
            .gap_1p5()
            .text_xs()
            .text_color(theme.primary)
            .child(Spinner::new().xsmall().color(theme.primary))
            .child(format!("{} s", entry.started.elapsed().unwrap_or_default().as_secs()))
            .into_any_element(),
        CallState::Asking { .. } => line(Some(Icon::new(IconName::Hourglass).xsmall()), "Waiting for you".into(), theme.warning),
        CallState::Done(Outcome { ok: false, .. }) => {
            line(Some(Icon::new(IconName::CircleX).xsmall()), "Failed".into(), theme.danger)
        }
        CallState::Done(outcome) => {
            line(None, format!("{} · {}", outcome.summary, duration(outcome.elapsed)), theme.muted_foreground)
        }
    }
}

/// The rows an agent got back, as a small grid.
fn render_preview(outcome: &Outcome, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let Some(preview) = &outcome.preview else {
        return div()
            .px_3()
            .py_2()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(format!("{} in {}", outcome.summary, duration(outcome.elapsed)))
            .into_any_element();
    };
    // Each column as wide as its longest value in the first rows, within reason.
    let widths: Vec<Pixels> = preview
        .columns
        .iter()
        .enumerate()
        .map(|(ix, name)| {
            let longest = preview.rows.iter().take(30).filter_map(|r| r.get(ix)).map(|v| v.chars().count()).max().unwrap_or(0);
            px((longest.max(name.chars().count()) as f32 * 7. + 20.).clamp(60., 260.))
        })
        .collect();
    let mono = theme.mono_font_family.clone();
    let cell = |text: String, width: Pixels| div().w(width).flex_shrink_0().px_2().truncate().child(text);
    let header = h_flex()
        .h(px(24.))
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .font_semibold()
        .children(preview.columns.iter().zip(&widths).map(|(name, w)| cell(name.clone(), *w)));
    let rows = preview.rows.iter().enumerate().map(|(ix, row)| {
        h_flex()
            .h(px(22.))
            .text_xs()
            .when(ix % 2 == 1, |this| this.bg(theme.secondary.opacity(0.5)))
            .children(row.iter().zip(&widths).map(|(value, w)| {
                let null = value == "NULL";
                cell(value.clone(), *w).when(null, |d| d.italic().text_color(theme.muted_foreground))
            }))
    });
    v_flex()
        .flex_1()
        .min_h_0()
        .child(
            div()
                .px_3()
                .pt_1()
                .pb_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("{} in {} (the first {} shown)", outcome.summary, duration(outcome.elapsed), preview.rows.len())),
        )
        .child(
            div().id("details-rows").flex_1().min_h_0().mx_3().mb_2().overflow_scroll().rounded(px(6.)).border_1().border_color(theme.border).bg(theme.background).child(
                v_flex().font_family(mono).child(header).children(rows),
            ),
        )
        .into_any_element()
}

/// How to point agents at the server: those on this Mac with a click, any
/// other by hand.
fn render_help(
    url: Option<&str>,
    far: Option<&str>,
    port: u16,
    setup: &Entity<super::agent_setup::AgentSetup>,
    cx: &Context<AgentsView>,
) -> AnyElement {
    let theme = cx.theme();
    let url = url.map(str::to_string).unwrap_or_else(|| format!("http://127.0.0.1:{port}/mcp"));
    let mut snippets = vec![(
        "Other agents",
        "In their MCP settings:",
        format!("{{ \"mcpServers\": {{ \"tableminus\": {{ \"type\": \"http\", \"url\": \"{url}\" }} }} }}"),
    )];
    if let Some(far) = far {
        let hint = "Over Tailscale; for Claude Code, run this there:";
        snippets.push(("On your other machines", hint, format!("claude mcp add --transport http tableminus {far}")));
    }
    v_flex()
        .id("agents-help-page")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px_6()
        .py_4()
        .gap_4()
        .child(
            v_flex()
                .gap_1()
                .child(div().text_base().font_semibold().child("Connect an agent"))
                .child(div().text_sm().text_color(theme.muted_foreground).child(format!(
                    "TableMinus serves MCP over HTTP on {} only. Add it to an agent, then ask the agent about \
                     your data; its calls show here as they happen.",
                    super::system::this_machine()
                ))),
        )
        .child(setup.clone())
        .children(snippets.into_iter().enumerate().map(|(ix, (title, hint, text))| {
            let copy = text.clone();
            v_flex()
                .gap_1()
                .child(h_flex().gap_2().text_sm().child(div().font_semibold().child(title)).child(div().text_color(theme.muted_foreground).child(hint)))
                .child(
                    h_flex()
                        .gap_2()
                        .p_2()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary.opacity(0.5))
                        .child(div().flex_1().min_w_0().font_family(theme.mono_font_family.clone()).text_xs().child(text))
                        .child(
                            Button::new(("help-copy", ix))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .tooltip("Copy")
                                .on_click(cx.listener(move |this, _, window, cx| this.copy(copy.clone(), "it", window, cx))),
                        ),
                )
        }))
        .child(div().text_xs().text_color(theme.muted_foreground).child(
            "Agents see your saved connections (never their passwords) and the files open in TableMinus. \
             What they may change is set above and in Preferences → Agents.",
        ))
        .into_any_element()
}

/// The connection a call named: its engine's badge and name (a file's
/// name, when it goes by its path).
/// What an ask is for: for a new database, with the machine it runs on
/// when it isn't this Mac.
fn subject(entry: &CallEntry, cx: &App) -> String {
    let subject = entry.call.subject.clone().unwrap_or_default();
    let host = AppState::settings(cx).disposable_host;
    match host.trim() {
        host if entry.call.tool == "create_database" && !host.is_empty() => format!("{subject}, on {host}"),
        _ => subject,
    }
}

fn connection_label(call: &tm_mcp::Call, cx: &App) -> AnyElement {
    let name = call.connection.clone().unwrap_or_default();
    let name = match std::path::Path::new(&name).file_name() {
        Some(file) if name.contains('/') => file.to_string_lossy().into_owned(),
        _ => name,
    };
    h_flex()
        .gap_1()
        .min_w_0()
        .text_sm()
        .when_some(call.driver, |this, driver| {
            this.child(super::connections::driver_badge(driver, 14., cx))
        })
        .child(div().truncate().child(name))
        .into_any_element()
}

fn tool_name(tool: &str) -> (&'static str, IconName) {
    match tool {
        "list_connections" => ("Connections", IconName::Database),
        "list_tables" => ("List tables", IconName::LayoutGrid),
        "describe_table" => ("Describe", IconName::Table),
        "run_query" => ("Run SQL", IconName::SquareTerminal),
        "read_schema" => ("Read schema", IconName::Network),
        "create_database" => ("New database", IconName::Container),
        "drop_database" => ("Remove", IconName::Trash),
        "list_boards" => ("List boards", IconName::LayoutDashboard),
        "add_metric" => ("Add metric", IconName::ChartColumn),
        "update_metric" => ("Change metric", IconName::Pencil),
        "remove_metric" => ("Remove metric", IconName::Trash),
        "send_feedback" => ("Feedback", IconName::Send),
        _ => ("Tool", IconName::Bot),
    }
}

/// SQL on one line, its whitespace runs made single spaces.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn duration(elapsed: Duration) -> String {
    match elapsed.as_millis() {
        0 => "<1 ms".into(),
        ms if ms < 1000 => format!("{ms} ms"),
        ms => format!("{:.1} s", ms as f64 / 1000.),
    }
}

/// "just now", "4 min ago".
fn ago(at: SystemTime) -> String {
    match at.elapsed().unwrap_or_default().as_secs() {
        0..10 => "just now".into(),
        s @ 10..60 => format!("{s} s ago"),
        s @ 60..3600 => format!("{} min ago", s / 60),
        s => format!("{} h ago", s / 3600),
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    // Not a glob: gpui's prelude has a `test` macro of its own.
    use super::{ago, capitalize, duration, one_line};
    use std::time::{Duration, SystemTime};

    #[test]
    fn times_read_naturally() {
        assert_eq!(duration(Duration::from_micros(300)), "<1 ms");
        assert_eq!(duration(Duration::from_millis(42)), "42 ms");
        assert_eq!(duration(Duration::from_millis(1500)), "1.5 s");
        assert_eq!(ago(SystemTime::now()), "just now");
        assert_eq!(ago(SystemTime::now() - Duration::from_secs(150)), "2 min ago");
        assert_eq!(one_line("SELECT *\n  FROM orders"), "SELECT * FROM orders");
        assert_eq!(capitalize("just now"), "Just now");
    }
}
