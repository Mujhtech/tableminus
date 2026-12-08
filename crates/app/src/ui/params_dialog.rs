//! A query's parameters asked for before it runs: a field for each name,
//! filled with what was typed for it last time.

use std::{cell::Cell, collections::HashMap, rc::Rc};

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
use tm_core::ParamStyle;

type OnOk = Rc<dyn Fn(HashMap<String, String>, &mut Window, &mut App)>;

/// Ask for the values of `names`, written `style`'s way, starting from
/// `last`; `on_ok` gets them by name.
pub fn open(
    names: Vec<String>,
    style: ParamStyle,
    last: &HashMap<String, String>,
    on_ok: impl Fn(HashMap<String, String>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let on_ok: OnOk = Rc::new(on_ok);
    let fields: Rc<Vec<(String, Entity<InputState>)>> = Rc::new(
        names
            .into_iter()
            .map(|name| {
                let value = last.get(&name).cloned().unwrap_or_default();
                let input = cx.new(|cx| {
                    InputState::new(window, cx).placeholder("42, 'text' or NULL").default_value(value)
                });
                (name, input)
            })
            .collect(),
    );
    // A blank field would leave a hole in the query.
    let blank = Rc::new(Cell::new(false));
    let submit: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
        let (fields, blank) = (fields.clone(), blank.clone());
        move |window, cx| {
            let values: HashMap<String, String> =
                fields.iter().map(|(name, input)| (name.clone(), input.read(cx).value().to_string())).collect();
            if values.values().any(|value| value.trim().is_empty()) {
                blank.set(true);
                window.refresh();
                return;
            }
            window.close_dialog(cx);
            on_ok(values, window, cx);
        }
    });
    let sigil = style.sigil() as char;
    let focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus.replace(false) {
            if let Some((_, input)) = fields.first() {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
        }
        let theme = cx.theme();
        let (muted, danger, mono) = (theme.muted_foreground, theme.danger, theme.mono_font_family.clone());
        dialog
            .title("Query parameters")
            .w(px(440.))
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_sm().text_color(muted).child("Each value goes into the query as you type it: quote text."))
                    .children(fields.iter().map(|(name, input)| {
                        h_flex()
                            .gap_3()
                            .child(
                                div()
                                    .w(px(120.))
                                    .flex_shrink_0()
                                    .text_right()
                                    .truncate()
                                    .font_family(mono.clone())
                                    .text_sm()
                                    .child(format!("{sigil}{name}")),
                            )
                            .child(div().flex_1().min_w_0().child(Input::new(input)))
                    }))
                    .when(blank.get(), |d| {
                        d.child(div().text_xs().text_color(danger).child("Fill in each one: NULL for none, '' for empty text."))
                    }),
            )
            // Return in a field too.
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
                    .child(Button::new("params-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("params-run").primary().label("Run").on_click({
                        let submit = submit.clone();
                        move |_, window, cx| submit(window, cx)
                    })),
            )
    });
}
