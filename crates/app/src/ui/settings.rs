//! Preferences (⌘,): appearance and theme, font size, rows per page, safe
//! mode and history. Changes apply at once and are saved.

use gpui_kit::{
    component::{
        ActiveTheme as _, FocusableExt as _, Sizable as _, StyledExt as _,
        button::Button,
        checkbox::Checkbox,
        menu::{DropdownMenu as _, PopupMenuItem},
        h_flex,
        input::{Input, InputEvent, InputState},
        tab::{Tab, TabBar},
        v_flex,
    },
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_store::{Appearance, Settings};

use crate::{
    state::AppState,
    themes::{self, Palette},
};

/// A theme's colours in small squares: background, sidebar, accent and
/// two of its syntax colours.
fn swatches(p: &Palette, cx: &App) -> impl IntoElement {
    let mut colors = vec![p.background, p.raised, p.blue];
    if let Some(syntax) = &p.syntax {
        colors.extend([syntax.keyword, syntax.string]);
    } else {
        colors.extend([p.red, p.foreground]);
    }
    h_flex().gap_0p5().children(colors.into_iter().map(|c| {
        div()
            .size(px(12.))
            .rounded(px(3.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgb(c))
    }))
}

pub struct SettingsView {
    page_size: Entity<InputState>,
    font_size: Entity<InputState>,
    drag: super::chrome::WindowDrag,
    _subscriptions: Vec<Subscription>,
}

const APPEARANCES: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = AppState::settings(cx);
        let page_size = cx.new(|cx| InputState::new(window, cx).default_value(settings.page_size.to_string()));
        let font_size = cx.new(|cx| InputState::new(window, cx).default_value(settings.font_size.to_string()));
        let commit = |field: fn(&mut Settings, &str)| {
            move |this: &mut Self, input: Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let text = input.read(cx).value().to_string();
                    let mut settings = AppState::settings(cx);
                    field(&mut settings, text.trim());
                    this.save(settings, window, cx);
                }
            }
        };
        let subscriptions = vec![
            cx.subscribe_in(&page_size, window, {
                let f = commit(|s, v| s.page_size = v.parse().unwrap_or(s.page_size));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
            cx.subscribe_in(&font_size, window, {
                let f = commit(|s, v| s.font_size = v.parse().unwrap_or(s.font_size));
                move |this, input, event, window, cx| f(this, input.clone(), event, window, cx)
            }),
        ];
        Self {
            page_size,
            font_size,
            drag: Default::default(),
            _subscriptions: subscriptions,
        }
    }

    fn save(&mut self, settings: Settings, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(err) = AppState::set_settings(settings, cx) {
            window.push_toast(Toast::error(format!("Could not save preferences: {}", super::error_text(&err))), cx);
        }
        // Show the values as clamped.
        let saved = AppState::settings(cx);
        self.page_size.update(cx, |input, cx| input.set_value(saved.page_size.to_string(), window, cx));
        self.font_size.update(cx, |input, cx| input.set_value(saved.font_size.to_string(), window, cx));
        cx.notify();
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = AppState::settings(cx);
        // The window's title bar: the title centred, the bar moves the window.
        let title_bar = self.drag.area(
            h_flex()
                .id("preferences-bar")
                .h(px(super::chrome::BAR_HEIGHT))
                .flex_shrink_0()
                .justify_center()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().title_bar)
                .text_sm()
                .font_semibold()
                .child("Preferences"),
        );
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .relative()
            .child(title_bar)
            .child(self.render_fields(&settings, cx))
            .children(super::toast::layer(window, cx))
    }
}

impl SettingsView {
    /// The theme in use, and a menu of them all, each with its colours in
    /// the current appearance.
    fn theme_menu(&self, settings: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let dark = cx.theme().is_dark();
        let current = themes::find(&settings.theme).name;
        let view = cx.entity().downgrade();
        h_flex()
            .gap_2()
            .child(
                Button::new("theme")
                    .outline()
                    .small()
                    .label(current)
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, _| {
                        themes::THEMES.iter().fold(menu, |menu, theme| {
                            let view = view.clone();
                            let palette = theme.palette(dark);
                            menu.item(
                                PopupMenuItem::element(move |_, cx| {
                                    h_flex()
                                        .gap_3()
                                        .justify_between()
                                        .w(px(190.))
                                        .child(theme.name)
                                        .child(swatches(&palette, cx))
                                })
                                .checked(theme.name == current)
                                .on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| {
                                        let mut settings = AppState::settings(cx);
                                        settings.theme = theme.name.to_string();
                                        this.save(settings, window, cx);
                                    })
                                    .ok();
                                }),
                            )
                        })
                    }),
            )
            .child(swatches(&themes::find(current).palette(dark), cx))
            .into_any_element()
    }

    fn render_fields(&self, settings: &Settings, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_menu = self.theme_menu(settings, cx);
        let label = |text: &'static str| {
            div()
                .w(px(150.))
                .flex_shrink_0()
                .text_right()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let hint = |text: &'static str| {
            div()
                .pl(px(162.))
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let appearance_ix = APPEARANCES.iter().position(|a| *a == settings.appearance).unwrap_or(0);
        v_flex()
            .flex_1()
            .px_6()
            .py_5()
            .gap_3()
            .child(
                h_flex().gap_3().child(label("Appearance")).child(
                    TabBar::new("appearance")
                        .segmented()
                        .small()
                        .child(Tab::new().label("System"))
                        .child(Tab::new().label("Light"))
                        .child(Tab::new().label("Dark"))
                        .selected_index(appearance_ix)
                        .on_click(cx.listener(|this, ix: &usize, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.appearance = APPEARANCES[*ix];
                            this.save(settings, window, cx);
                        })),
                ),
            )
            .child(h_flex().gap_3().child(label("Theme")).child(theme_menu))
            .child(
                h_flex()
                    .gap_3()
                    .child(label("Font size"))
                    .child(div().w(px(80.)).child(Input::new(&self.font_size).small()))
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("points, for the grid and the SQL editor (9–24)")),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(label("Rows per page"))
                    .child(div().w(px(100.)).child(Input::new(&self.page_size).small())),
            )
            .child(hint("Applies to tables opened from now on."))
            .child(
                h_flex().gap_3().child(label("Safe mode")).child(
                    Checkbox::new("always-confirm").focus_ring(false)
                        .label("Ask before every change, on every connection")
                        .checked(settings.always_confirm)
                        .on_click(cx.listener(|this, on: &bool, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.always_confirm = *on;
                            this.save(settings, window, cx);
                        })),
                ),
            )
            .child(hint("Connections tagged Production always ask."))
            .child(
                h_flex().gap_3().child(label("History")).child(
                    Checkbox::new("record-history").focus_ring(false)
                        .label("Keep the queries I run")
                        .checked(settings.record_history)
                        .on_click(cx.listener(|this, on: &bool, window, cx| {
                            let mut settings = AppState::settings(cx);
                            settings.record_history = *on;
                            this.save(settings, window, cx);
                        })),
                ),
            )
    }
}
