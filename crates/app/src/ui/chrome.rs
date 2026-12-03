//! Windows draw their own title bar, as TablePlus's do: the content runs up
//! under the traffic lights, the toolbar shares their row, and bare areas
//! at the top move the window. The top of the window then follows the
//! app's light or dark setting rather than the system's.

use std::{cell::Cell, rc::Rc};

use gpui_kit::*;

/// Room the traffic lights take at the left of a title bar.
pub const TRAFFIC_LIGHTS: Pixels = px(80.);

/// The height of every window's top bar, which the traffic lights share.
pub const BAR_HEIGHT: f32 = 40.;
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
            appears_transparent: true,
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
            let on_bare = !window.default_prevented();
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
                window.titlebar_double_click();
            }
        })
    }
}
