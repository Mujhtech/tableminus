//! A connection's safe mode, applied: before statements run, nothing, a
//! confirmation that shows them, the connection's password, or a refusal.

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    component::{
        ActiveTheme as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Ask, ConnectionConfig, Dialect, SafeMode, Tag};

use super::{
    sql_dialog,
    toast::{Toast, ToastExt as _},
};
use crate::state::AppState;

type Then = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Clone)]
pub struct Guard {
    pub mode: SafeMode,
    pub tag: Tag,
    /// What the password levels want typed: the connection's password, or
    /// its name when it has none.
    secret: String,
    by_name: bool,
}

impl Guard {
    pub fn new(config: &ConnectionConfig) -> Self {
        let by_name = config.password.is_empty();
        Self {
            mode: SafeMode::of(config),
            tag: config.tag,
            secret: if by_name { config.name.clone() } else { config.password.clone() },
            by_name,
        }
    }

    pub fn ask(&self, writes: bool, cx: &App) -> Ask {
        self.mode.ask(self.tag, AppState::settings(cx).always_confirm, writes)
    }

    /// What to do before `statements`, which `writes` or only read: as the
    /// safe mode says, but an UPDATE or DELETE without WHERE is confirmed
    /// even where it would run at once, unless Preferences say not to.
    pub fn ask_for(&self, statements: &[String], dialect: Dialect, writes: bool, cx: &App) -> Ask {
        match self.ask(writes, cx) {
            Ask::Nothing if AppState::settings(cx).warn_without_where && every_row(statements, dialect) => Ask::Confirm,
            ask => ask,
        }
    }

    /// Call `then` as the safe mode allows `statements`, which `writes` or
    /// only read: at once, once they're confirmed, once the password is
    /// typed, or not at all (saying why).
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &self,
        statements: &[String],
        dialect: Dialect,
        writes: bool,
        ok: &'static str,
        window: &mut Window,
        cx: &mut App,
        then: impl Fn(&mut Window, &mut App) + 'static,
    ) {
        match self.ask_for(statements, dialect, writes, cx) {
            Ask::Nothing => then(window, cx),
            Ask::Confirm => {
                let production = writes && self.tag.is_guarded();
                let every_row = every_row(statements, dialect);
                let title = if production { "Run on production?" } else { "Run this?" };
                let note = match (production, every_row) {
                    (true, true) => Some(format!("This connection is tagged Production and, {EVERY_ROW}")),
                    (true, false) => Some("This connection is tagged Production, and this changes data.".into()),
                    (false, true) => Some(format!("Careful: {EVERY_ROW}")),
                    (false, false) => writes.then(|| "This changes data.".into()),
                };
                let note = note.map(SharedString::from);
                sql_dialog::confirm(window, cx, title, note, statements, dialect, ok, production || every_row, then);
            }
            Ask::Password => self.unlock(Some((statements, dialect)), ok, window, cx, then),
            Ask::Refuse => refuse(window, cx),
        }
    }

    /// Ask for the password (over `statements`, when given), then `then`.
    pub fn unlock(
        &self,
        statements: Option<(&[String], Dialect)>,
        ok: &'static str,
        window: &mut Window,
        cx: &mut App,
        then: impl Fn(&mut Window, &mut App) + 'static,
    ) {
        let then: Then = Rc::new(then);
        let script: Option<SharedString> = statements.map(|(s, dialect)| sql_dialog::script(s, dialect).into());
        let every_row = statements.is_some_and(|(s, dialect)| every_row(s, dialect));
        let (placeholder, about) = match self.by_name {
            true => ("Connection name", "Type this connection's name to go on (it has no password)."),
            false => ("Password", "Type this connection's password to go on."),
        };
        let input = cx.new(|cx| InputState::new(window, cx).masked(!self.by_name).placeholder(placeholder));
        let wrong = Rc::new(Cell::new(false));
        let submit: Then = Rc::new({
            let (input, wrong, secret, then) = (input.clone(), wrong.clone(), self.secret.clone(), then.clone());
            move |window, cx| {
                if input.read(cx).value() == secret.as_str() {
                    window.close_dialog(cx);
                    then(window, cx);
                } else {
                    wrong.set(true);
                    window.refresh();
                }
            }
        });
        let focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if focus.replace(false) {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            let theme = cx.theme();
            dialog
                .title("Safe mode")
                .w(px(560.))
                .child(
                    v_flex()
                        .gap_3()
                        .child(div().text_sm().text_color(theme.muted_foreground).child(about))
                        .when(every_row, |d| {
                            d.child(div().text_sm().text_color(cx.theme().danger).child(format!("Careful: {EVERY_ROW}")))
                        })
                        .when_some(script.clone(), |d, script| d.child(sql_dialog::sql_block("unlock-sql", script, cx)))
                        .child(Input::new(&input))
                        .when(wrong.get(), |d| {
                            let what = if placeholder == "Password" { "the password" } else { "the name" };
                            d.child(div().text_xs().text_color(cx.theme().danger).child(format!("That isn't {what}.")))
                        }),
                )
                // Return in the field too.
                .on_ok({
                    let submit = submit.clone();
                    move |_, window, cx| {
                        submit(window, cx);
                        false
                    }
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("unlock-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("unlock-ok").primary().label(ok).on_click({
                            let submit = submit.clone();
                            move |_, window, cx| submit(window, cx)
                        })),
                )
        });
    }
}

/// How a confirmation points out an UPDATE or DELETE without WHERE.
const EVERY_ROW: &str = "with no WHERE, this changes every row of its table.";

/// Whether any of `statements` is an UPDATE or DELETE without WHERE.
fn every_row(statements: &[String], dialect: Dialect) -> bool {
    statements.iter().any(|sql| tm_sql::lacks_where(sql, dialect))
}

/// Say that a read-only connection won't write.
pub fn refuse(window: &mut Window, cx: &mut App) {
    window.push_toast(Toast::warning("This connection is read only: its safe mode refuses statements that write"), cx);
}
