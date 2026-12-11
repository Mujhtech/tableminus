//! The connections open in a window, as tabs under the toolbar: TablePlus
//! opens each connection in a window tab, so several databases, from any
//! source, sit side by side and are a click apart. Shown once there are two.

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        menu::{ContextMenuExt as _, PopupMenuItem},
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Driver, Tag};

/// One open connection, as its tab shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionItem {
    pub name: SharedString,
    pub driver: Driver,
    pub tag: Tag,
    /// It has changes not yet committed.
    pub pending: bool,
}

pub enum SessionTabsEvent {
    Select(usize),
    Close(usize),
    /// Close every connection but this one.
    CloseOthers(usize),
    CloseAll,
    /// Open another connection.
    Add,
}

#[derive(Default)]
pub struct SessionTabs {
    items: Vec<SessionItem>,
    active: usize,
}

impl EventEmitter<SessionTabsEvent> for SessionTabs {}

impl SessionTabs {
    pub fn set(&mut self, items: Vec<SessionItem>, active: usize, cx: &mut Context<Self>) {
        if self.items != items || self.active != active {
            self.items = items;
            self.active = active;
            cx.notify();
        }
    }
}

impl Render for SessionTabs {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.items.len() < 2 {
            return div().into_any_element();
        }
        let theme = cx.theme();
        let (border, muted, hover) = (theme.border, theme.muted_foreground, theme.list_hover);
        let (bar, active_bg) = (theme.title_bar, theme.background);
        let count = self.items.len();
        let weak = cx.entity().downgrade();
        // Like macOS's own window tabs, and unlike the table tabs below:
        // the tabs share the width, their titles centred, a close button
        // at the left on hover.
        let tabs = self.items.iter().enumerate().map(|(ix, item)| {
            let active = ix == self.active;
            let group = SharedString::from(format!("session-{ix}"));
            let tag = super::workspace::tag_color(item.tag, cx);
            h_flex()
                .id(("session", ix))
                .group(group.clone())
                .relative()
                .flex_1()
                .min_w_0()
                .h_full()
                .px_7()
                .gap_1p5()
                .justify_center()
                .text_xs()
                .when(ix > 0, |d| d.border_l_1().border_color(border))
                .map(|d| {
                    if active {
                        d.bg(active_bg).font_medium()
                    } else {
                        d.text_color(muted).hover(|d| d.bg(hover))
                    }
                })
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(SessionTabsEvent::Select(ix))))
                .child(
                    div()
                        .absolute()
                        .left(px(6.))
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .invisible()
                        .group_hover(group, |s| s.visible())
                        .child(
                            Button::new(("close-session", ix))
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip("Close this connection")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(SessionTabsEvent::Close(ix));
                                })),
                        ),
                )
                .child(super::connections::driver_badge(item.driver, 14., cx).flex_shrink_0())
                .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(item.name.clone()))
                // Production and the like keep their colour here too.
                .when_some(tag, |d, color| d.child(div().flex_shrink_0().size(px(6.)).rounded_full().bg(color)))
                .context_menu({
                    let weak = weak.clone();
                    move |menu, _, _| {
                        let item = |label: &'static str, event: fn(usize) -> SessionTabsEvent| {
                            let weak = weak.clone();
                            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                                weak.update(cx, |_, cx| cx.emit(event(ix))).ok();
                            })
                        };
                        menu.item(item("Close", SessionTabsEvent::Close))
                            .item(item("Close Others", SessionTabsEvent::CloseOthers).disabled(count < 2))
                            .item(item("Close All", |_| SessionTabsEvent::CloseAll))
                    }
                })
                .when(item.pending, |d| {
                    d.child(
                        div()
                            .flex_shrink_0()
                            .size(px(6.))
                            .rounded_full()
                            .bg(cx.theme().warning)
                            .id(("pending", ix))
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new("Changes not committed").build(window, cx)
                            }),
                    )
                })
        });
        h_flex()
            .h(px(28.))
            .flex_shrink_0()
            .bg(bar)
            .border_b_1()
            .border_color(border)
            .children(tabs)
            .child(
                div().h_full().flex().items_center().px_1().border_l_1().border_color(border).child(
                    Button::new("add-session")
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(IconName::Plus))
                        .tooltip_with_action("Open another connection", &super::actions::OpenConnection, None)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SessionTabsEvent::Add))),
                ),
            )
            .into_any_element()
    }
}
