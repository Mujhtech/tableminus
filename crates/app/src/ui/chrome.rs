//! Windows draw their own title bar on macOS, as TablePlus's do: the content
//! runs up under the traffic lights, the toolbar shares their row, and bare
//! areas at the top move the window. The top of the window then follows the
//! app's light or dark setting rather than the system's.
//!
//! On Windows the system keeps its title bar, with its buttons and snap
//! layouts, and the app's bars sit under it. On Linux the desktop draws the
//! frame when it will (X11, KDE); where it leaves that to the app (GNOME on
//! Wayland), the app's top bars carry the window's buttons and move it;
//! gpui-kit's window root gives it edges to resize by, and a shadow.

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    assets::IconName,
    component::{ActiveTheme as _, Icon, Sizable as _, h_flex},
    prelude::FluentBuilder as _,
    *,
};

use super::system::MAC;

/// Room the traffic lights take at the left of a title bar.
pub const TRAFFIC_LIGHTS: Pixels = px(80.);

/// The left padding of a window's top bar: the traffic lights' room on
/// macOS (not in full screen, where they hide), the bar's margin elsewhere.
pub fn bar_start(window: &Window) -> Pixels {
    if MAC && !window.is_fullscreen() { TRAFFIC_LIGHTS } else { px(12.) }
}

/// Whether the app draws this window's frame: on Linux, when the desktop
/// leaves it to the app.
pub fn draws_frame(window: &Window) -> bool {
    cfg!(target_os = "linux") && matches!(window.window_decorations(), Decorations::Client { .. })
}

/// Whether the app's top bars move the window: they stand in for a title
/// bar on macOS and where the app draws the frame, not under a system one.
fn moves_window(window: &Window) -> bool {
    MAC || draws_frame(window)
}

/// The window's minimize, maximize and close buttons, where the app draws
/// the frame (nothing elsewhere), in the desktop's order and as many as it
/// allows. `close` runs for the close button; without it the window just
/// closes.
pub fn window_buttons(close: Option<Rc<dyn Fn(&mut Window, &mut App)>>, window: &Window, cx: &App) -> AnyElement {
    if !draws_frame(window) {
        return div().into_any_element();
    }
    let order: Vec<WindowButton> = match cx.button_layout() {
        Some(layout) => layout.left.into_iter().chain(layout.right).flatten().collect(),
        None => vec![WindowButton::Minimize, WindowButton::Maximize, WindowButton::Close],
    };
    let allowed = window.window_controls();
    let buttons = order.into_iter().filter(|button| match button {
        WindowButton::Minimize => allowed.minimize,
        WindowButton::Maximize => allowed.maximize && window.is_resizable(),
        WindowButton::Close => true,
    });
    let theme = cx.theme();
    let (hover, danger, danger_text) = (theme.secondary_hover, theme.danger, theme.danger_foreground);
    h_flex()
        .h_full()
        .flex_shrink_0()
        .children(buttons.map(|button| {
            let (id, icon) = match button {
                WindowButton::Minimize => ("window-minimize", IconName::WindowMinimize),
                WindowButton::Maximize if window.is_maximized() => ("window-maximize", IconName::WindowRestore),
                WindowButton::Maximize => ("window-maximize", IconName::WindowMaximize),
                WindowButton::Close => ("window-close", IconName::WindowClose),
            };
            let close = close.clone();
            div()
                .id(id)
                .flex()
                .w(px(36.))
                .h_full()
                .items_center()
                .justify_center()
                .map(|this| match button {
                    WindowButton::Close => this.hover(|style| style.bg(danger).text_color(danger_text)),
                    _ => this.hover(|style| style.bg(hover)),
                })
                // Not a press on the bar: the window stays where it is.
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    match button {
                        WindowButton::Minimize => window.minimize_window(),
                        WindowButton::Maximize => window.zoom_window(),
                        WindowButton::Close => match &close {
                            Some(close) => close(window, cx),
                            None => window.remove_window(),
                        },
                    }
                })
                .child(Icon::new(icon).small())
        }))
        .into_any_element()
}

/// The height of every window's top bar, which the traffic lights share.
pub const BAR_HEIGHT: f32 = 40.;
/// The menu bar's height, on Linux and Windows.
pub const MENU_BAR_HEIGHT: f32 = 30.;
/// Every bar inside the window (tabs, footers, panel headers): one height,
/// as in Zed, so their lines meet.
pub const STRIP_HEIGHT: f32 = 32.;

/// Options for a window whose own title bar is `bar_height` points high;
/// the traffic lights are centred in it.
pub fn window_options(title: &str, bounds: Bounds<Pixels>, bar_height: f32) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_string().into()),
            // Windows keeps its own title bar; elsewhere the app's top bar
            // is the title bar (unless the desktop draws one).
            appears_transparent: !cfg!(windows),
            // AppKit's buttons are 16 points high with their frames.
            traffic_light_position: Some(point(px(14.), px(((bar_height - 16.) / 2.).round()))),
        }),
        // The app moves the window itself (see [`WindowDrag`]), so AppKit
        // hands over clicks in the top strip at once.
        app_owns_titlebar_drag: true,
        ..Default::default()
    }
}

/// Lets bare areas of a view move the window, as a title bar does.
#[derive(Clone, Default)]
pub struct WindowDrag {
    /// A press on a bare area that has not moved yet.
    armed: Rc<Cell<bool>>,
    /// The last press landed on a bare area, not on a control.
    bare: Rc<Cell<bool>>,
}

impl WindowDrag {
    /// `area` moves the window when dragged and zooms it when
    /// double-clicked. Controls inside keep their presses: buttons and
    /// inputs mark their mouse-down as handled.
    pub fn area(&self, area: Stateful<Div>) -> Stateful<Div> {
        let (armed, bare) = (self.armed.clone(), self.bare.clone());
        let (up, moving, clicked) = (self.armed.clone(), self.armed.clone(), self.bare.clone());
        area.on_mouse_down(MouseButton::Left, move |_, window, _| {
            let on_bare = !window.default_prevented() && moves_window(window);
            armed.set(on_bare);
            bare.set(on_bare);
        })
        .on_mouse_up(MouseButton::Left, move |_, _, _| up.set(false))
        .on_mouse_move(move |event: &MouseMoveEvent, window, cx| {
            if event.pressed_button != Some(MouseButton::Left) {
                moving.set(false);
                return;
            }
            if moving.replace(false) {
                cx.stop_active_drag(window);
                window.start_window_move();
            }
        })
        .on_click(move |event, window, _| {
            if event.click_count() == 2 && clicked.get() {
                // macOS zooms or minimizes, as the user set it; GPUI does
                // nothing there elsewhere.
                if MAC { window.titlebar_double_click() } else { window.zoom_window() }
            }
        })
        // The desktop's window menu (move, resize, keep on top), as its own
        // title bars have.
        .on_mouse_down(MouseButton::Right, |event, window, _| {
            if draws_frame(window) && !window.default_prevented() {
                window.show_window_menu(event.position);
            }
        })
    }
}
