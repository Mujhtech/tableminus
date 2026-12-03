//! The workspace with no tab open: as Zed's empty pane, the few things to
//! do next, each with its key.

use gpui_kit::{
    component::{ActiveTheme as _, h_flex, kbd::Kbd, v_flex},
    *,
};

use super::actions::*;

/// What to do next, as clickable rows with their keys; a click sends the
/// action from `focus` (the workspace's), where its handlers are. A file
/// holds one database: `databases` is false for one, leaving out the switch;
/// `diagram` is false where tables have no foreign keys.
pub fn render(focus: &FocusHandle, databases: bool, diagram: bool, window: &Window, cx: &App) -> AnyElement {
    let mut entries: Vec<(&str, Box<dyn Action>)> = vec![
        ("Open a table", Box::new(QuickOpen)),
        ("New SQL query", Box::new(NewQuery)),
    ];
    if diagram {
        entries.push(("Show the ER diagram", Box::new(ShowDiagram)));
    }
    if databases {
        entries.push(("Switch database", Box::new(SwitchDatabase)));
    }
    entries.push(("Toggle the console", Box::new(ToggleConsole)));
    entries.push(("Toggle the sidebar", Box::new(ToggleSidebar)));
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .child(
            v_flex()
                .w(px(300.))
                .gap_0p5()
                .children(entries.into_iter().enumerate().map(|(ix, (label, action))| {
                    let key = Kbd::binding_for_action(action.as_ref(), Some("Workspace"), window);
                    let focus = focus.clone();
                    h_flex()
                        .id(("empty-action", ix))
                        .h(px(30.))
                        .px_2()
                        .justify_between()
                        .rounded(px(6.))
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|d| d.bg(theme.list_hover).text_color(theme.foreground))
                        .child(label)
                        .children(key)
                        .on_click(move |_, window, cx| focus.dispatch_action(action.as_ref(), window, cx))
                })),
        )
        .into_any_element()
}
