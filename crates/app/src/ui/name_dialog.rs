//! A name asked for in a dialog: a table's new one, or its copy's, with
//! the choice of copying its rows.

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    component::{
        FocusableExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};

type OnOk = Rc<dyn Fn(String, bool, &mut Window, &mut App)>;

/// Ask for a name, starting from `initial`. `rows` shows the "Copy rows"
/// box, checked or not; `on_ok` gets the name and the box.
pub fn open(
    title: &'static str,
    initial: String,
    ok: &'static str,
    rows: Option<bool>,
    on_ok: impl Fn(String, bool, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let on_ok: OnOk = Rc::new(on_ok);
    let input = cx.new(|cx| InputState::new(window, cx).placeholder("Name").default_value(initial));
    let copy_rows = Rc::new(Cell::new(rows.unwrap_or(false)));
    let submit: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
        let (input, copy_rows) = (input.clone(), copy_rows.clone());
        move |window, cx| {
            let name = input.read(cx).value().trim().to_string();
            if name.is_empty() {
                return;
            }
            window.close_dialog(cx);
            on_ok(name, copy_rows.get(), window, cx);
        }
    });
    let focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus.replace(false) {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        let checked = copy_rows.get();
        dialog
            .title(title)
            .w(px(380.))
            .child(
                v_flex().gap_3().child(Input::new(&input)).when(rows.is_some(), |d| {
                    d.child(Checkbox::new("copy-rows").focus_ring(false).label("Copy rows").checked(checked).on_click({
                        let copy_rows = copy_rows.clone();
                        move |on: &bool, window, _| {
                            copy_rows.set(*on);
                            window.refresh();
                        }
                    }))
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
                    .child(Button::new("name-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("name-ok").primary().label(ok).on_click({
                        let submit = submit.clone();
                        move |_, window, cx| submit(window, cx)
                    })),
            )
    });
}
