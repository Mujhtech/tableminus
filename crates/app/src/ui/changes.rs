//! Changes waiting to be committed, in one table or across every open one,
//! as TablePlus lists them: each change's SQL, grouped by table, with a way
//! to leave any of them out before committing.

use std::rc::Rc;

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex, v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_edit::Pending;

use super::table_tab::TableTab;

/// Called by the preview's Commit button.
pub type CommitHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// The list in the Pending Changes dialog.
pub struct ChangesPreview {
    tabs: Vec<WeakEntity<TableTab>>,
}

impl ChangesPreview {
    fn tabs(&self) -> impl Iterator<Item = Entity<TableTab>> + '_ {
        self.tabs.iter().filter_map(WeakEntity::upgrade)
    }

    fn count(&self, cx: &App) -> usize {
        self.tabs().map(|tab| tab.read(cx).data_changes(cx)).sum()
    }
}

/// Show the changes pending in `tabs`; Commit closes the dialog and calls
/// `on_commit`.
pub fn open_preview(tabs: Vec<Entity<TableTab>>, on_commit: CommitHandler, window: &mut Window, cx: &mut App) {
    for tab in &tabs {
        tab.update(cx, |tab, cx| tab.finish_edit(cx));
    }
    let view = cx.new(|_| ChangesPreview {
        tabs: tabs.iter().map(Entity::downgrade).collect(),
    });
    window.open_dialog(cx, move |dialog, _, cx| {
        let on_commit = on_commit.clone();
        let none = view.read(cx).count(cx) == 0;
        dialog
            .title("Pending changes")
            .w(px(720.))
            .child(view.clone())
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("changes-close").label("Close").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("changes-commit")
                            .primary()
                            .label("Commit")
                            .disabled(none)
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                on_commit(window, cx);
                            }),
                    ),
            )
    });
}

/// What a change does, in a word.
fn kind(change: Pending) -> &'static str {
    match change {
        Pending::Update(_) => "edit",
        Pending::Delete(_) => "delete",
        Pending::Insert(_) => "new",
    }
}

impl Render for ChangesPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let groups: Vec<_> = self
            .tabs()
            .filter_map(|tab| {
                let t = tab.read(cx);
                let changes = t.pending_changes(cx);
                (!changes.is_empty()).then(|| (t.table.display_name(), t.has_no_key(), t.dialect(), changes, tab.clone()))
            })
            .collect();
        if groups.is_empty() {
            return div()
                .py_6()
                .text_sm()
                .text_center()
                .text_color(cx.theme().muted_foreground)
                .child("No pending changes")
                .into_any_element();
        }
        let theme = cx.theme();
        let (muted, border, mono) = (theme.muted_foreground, theme.border, theme.mono_font_family.clone());
        let (warning, danger, code_bg) = (theme.warning, theme.danger, theme.muted);
        div()
            .id("pending-changes")
            .max_h(px(440.))
            .overflow_y_scroll()
            .child(v_flex().gap_4().children(groups.into_iter().enumerate().map(
                |(group, (name, no_key, dialect, changes, tab))| {
                    let count = changes.len();
                    v_flex()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(div().font_medium().child(name))
                                .child(div().text_xs().text_color(muted).child(format!(
                                    "{count} change{}",
                                    if count == 1 { "" } else { "s" }
                                ))),
                        )
                        .when(no_key, |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(warning)
                                    .child("No primary key: rows are matched on every column."),
                            )
                        })
                        .child(
                            v_flex()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(border)
                                .bg(code_bg)
                                .overflow_hidden()
                                .children(changes.into_iter().enumerate().map(|(ix, (change, statements))| {
                                    let (text, failed) = match statements {
                                        Ok(statements) => (super::sql_dialog::script(&statements, dialect), false),
                                        Err(err) => (format!("-- {err}"), true),
                                    };
                                    let tab = tab.clone();
                                    h_flex()
                                        .items_start()
                                        .gap_2()
                                        .pl_2()
                                        .pr_1()
                                        .py_1()
                                        .when(ix > 0, |d| d.border_t_1().border_color(border))
                                        .child(
                                            div()
                                                .w(px(44.))
                                                .flex_shrink_0()
                                                .pt(px(3.))
                                                .text_xs()
                                                .text_color(if matches!(change, Pending::Delete(_)) { danger } else { muted })
                                                .child(kind(change)),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .pt(px(3.))
                                                .font_family(mono.clone())
                                                .text_xs()
                                                .when(failed, |d| d.text_color(danger))
                                                .child(text.trim_end().to_string()),
                                        )
                                        .child(
                                            Button::new(("leave-out", group * 100_000 + ix))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Close)
                                                // Focus starts on Commit, not on the first ×.
                                                .tab_stop(false)
                                                .tooltip("Leave out this change")
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    tab.update(cx, |tab, cx| tab.revert_change(change, cx));
                                                    cx.notify();
                                                })),
                                        )
                                })),
                        )
                },
            )))
            .into_any_element()
    }
}
