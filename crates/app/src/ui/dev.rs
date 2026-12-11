//! Debug builds: `TM_DEV` scripts a run, to reach a screen and take a
//! screenshot without a mouse. Steps are `;`-separated and run a moment
//! apart, on whichever screen the window shows:
//!
//! - anywhere: `wait` (draws a frame, so animations run, and does nothing
//!   else), `toast:[error |success ]MESSAGE`,
//!   `prefs` (opens Preferences), `action:NAMESPACE::NAME` (any action, from
//!   the open tab, e.g. `action:table::AddFilter`), and `shot:NAME`, which writes the
//!   window as `NAME.png` into `TM_SHOTS` (default: the current directory);
//!   `shot-other:NAME` writes the other windows as `NAME-1.png`…;
//!   `type:TEXT` types into what has focus, `key:KEYS` presses keys
//!   (`key:enter`, `key:cmd-enter`, `key:down down`), and `click:X,Y`
//!   clicks at a point of the window, in points from its top left
//!   (`dblclick:X,Y` double-clicks, `rclick:X,Y` right-clicks for a context
//!   menu, `cmd-click:X,Y` and `shift-click:X,Y` click holding ⌘ or ⇧;
//!   `click-other:X,Y` clicks in the first
//!   other window, such as Preferences, `rclick-other:X,Y` right-clicks
//!   there, `key-other:KEYS` presses keys, `type-other:TEXT` types and
//!   `scroll-other:X,Y,DX,DY` scrolls; `hover:X,Y` only moves
//!   there, for
//!   a tooltip; `drag:X,Y,X2,Y2` presses at one point and lets go at the
//!   other, and `timed-drag:X,Y,X2,Y2` does so drawing a frame per move
//!   and prints the frames' times (`timed-type:TEXT` types TEXT a key a
//!   frame, again and again for sixty frames, and prints theirs);
//!   `scroll:X,Y,DX,DY` scrolls by DX,DY
//!   points there, and
//!   `zoom:X,Y,DY` does so holding ⌘).
//!   Shots need the `shots` feature; they render the frame off screen, so the
//!   window need not be visible.
//! - connections screen: `picker`, `form`, `fold:GROUP`, `connect:NAME`,
//!   `file:PATH` (opens a database file), `export-connections:PATH`,
//!   `import-connections:PATH`, `source:NAME` (a folder of connections, or
//!   this Mac's) (see [`super::connections`]).
//! - any time: `another` shows the connections screen to open one more
//!   connection in the window, `session:N` switches to the Nth (from 0),
//!   `close-window` is the window's close button, and `gone` says the open
//!   connection's disposable database was removed.
//! - an open connection: `open:NAME` (a table or a routine),
//!   `structure[:SECTION]`, `query:SQL`, `sql:TEXT` (a query tab holding
//!   TEXT, `\n` for newlines, not run), `open-sql:PATH` (a `.sql` file in a
//!   query tab), `sort:COLUMN_INDEX`, `select:ROW`,
//!   `edit:ROW,COLUMN,TEXT`, `paste:TEXT` (⌘V of TEXT, `\t` and `\n` for
//!   tabs and newlines, without the clipboard), `panel`, `console`, `find` (⌘P),
//!   `use:NAME` (switch to the server's database NAME), `width:N` (the window
//!   N points wide),
//!   `fold:schema:NAME`, `follow:ROW,COLUMN` (a foreign key's arrow),
//!   `assistant` (its panel), `ask:TEXT` (a message to it),
//!   `ask-table[:TABLE]` (it asked about TABLE, or the table tab shown),
//!   `diagram[:TABLE]` (the ER diagram, at TABLE if given),
//!   `diagram-export:PATH` (it saved as PATH, .png or .svg),
//!   `migrate[:TARGET]` (Migrate to PostgreSQL, into the saved connection
//!   TARGET), `migrate-check`, `migrate-run`,
//!   `migrate-view:tables|objects|issues|log|sql`, `migrate-expand:TABLE`,
//!   `compare:NAME[/DATABASE]` (Compare Structure with the saved connection
//!   NAME, at DATABASE, compared right away),
//!   `drop:TABLE`, `truncate:TABLE`, `import:CSV_PATH` (the open table's import
//!   dialog), `export:EXTENSION,all|page,PATH` (its export dialog's Save),
//!   `backup`, `backup-to:PATH`, `restore:PATH`, `newtable` (see
//!   [`super::workspace`]).
//!
//! A step that holds a `;` writes it `\;`.

use gpui_kit::*;

/// The time between two steps.
pub const STEP: std::time::Duration = std::time::Duration::from_millis(1200);

/// The steps of `TM_DEV`, in a debug build.
pub fn script() -> Option<Vec<String>> {
    let script = std::env::var("TM_DEV").ok().filter(|_| cfg!(debug_assertions))?;
    Some(steps(&script))
}

/// `;` parts steps; `\;` is a `;` within one (`query:A\;B` runs two).
fn steps(script: &str) -> Vec<String> {
    script
        .replace("\\;", "\u{0}")
        .split(';')
        .map(|s| s.replace('\u{0}', ";").trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn steps_keep_escaped_semicolons() {
        assert_eq!(super::steps("wait; query:A\\;B ;shot:x"), ["wait", "query:A;B", "shot:x"]);
    }
}

/// Draw a frame. A hidden window draws none by itself, so animations start
/// here: a shot a moment later shows them under way.
pub fn draw(window: &mut Window, cx: &mut App) {
    #[cfg(feature = "shots")]
    {
        window.refresh();
        window.draw(cx).clear(cx);
    }
    let _ = (window, cx);
}

/// Type `text` as keystrokes, into whatever has focus.
pub fn type_text(text: &str, window: &mut Window, cx: &mut App) {
    for ch in text.chars() {
        let key = if ch == ' ' { "space".to_string() } else { ch.to_lowercase().to_string() };
        let keystroke = Keystroke { modifiers: Modifiers::default(), key, key_char: Some(ch.to_string()) };
        window.dispatch_keystroke(keystroke, cx);
    }
}

/// Press keys such as `enter`, `cmd-enter` or `down`; several with spaces.
pub fn press(keys: &str, window: &mut Window, cx: &mut App) {
    for key in keys.split_whitespace() {
        // Scripts run a handful of steps: leaking each key's text is fine.
        match Keystroke::parse(Box::leak(key.to_string().into_boxed_str())) {
            Ok(keystroke) => {
                window.dispatch_keystroke(keystroke, cx);
            }
            Err(err) => eprintln!("key {key}: {err}"),
        }
    }
}

/// Click at `X,Y`, in points from the window's top left. Only the window
/// sees it: the pointer does not move.
pub fn click(at: &str, window: &mut Window, cx: &mut App) {
    click_times(at, 1, MouseButton::Left, window, cx);
}

/// A click holding `modifiers`: ⌘ or ⇧ to pick more than one thing.
pub fn click_holding(at: &str, modifiers: Modifiers, window: &mut Window, cx: &mut App) {
    press_times(at, 1, MouseButton::Left, modifiers, window, cx);
}

/// A right click at a point, for a context menu.
pub fn right_click(at: &str, window: &mut Window, cx: &mut App) {
    click_times(at, 1, MouseButton::Right, window, cx);
}

/// Two clicks at a point, the second counted as a double-click.
pub fn double_click(at: &str, window: &mut Window, cx: &mut App) {
    click_times(at, 2, MouseButton::Left, window, cx);
}

/// `X,Y` in points, from the window's top left.
fn position(at: &str) -> Option<Point<Pixels>> {
    let position = at
        .split_once(',')
        .and_then(|(x, y)| Some(point(px(x.trim().parse().ok()?), px(y.trim().parse().ok()?))));
    if position.is_none() {
        eprintln!("{at}: want X,Y");
    }
    position
}

/// Move the window's idea of the pointer to `X,Y`, as for a tooltip. The
/// real pointer stays put.
pub fn hover(at: &str, window: &mut Window, cx: &mut App) {
    let Some(position) = position(at) else {
        return;
    };
    let event = MouseMoveEvent { position, pressed_button: None, modifiers: Modifiers::default() };
    window.dispatch_event(PlatformInput::MouseMove(event), cx);
}

/// Press at `X,Y`, move in a few steps to `X2,Y2` and let go there.
pub fn drag(at: &str, window: &mut Window, cx: &mut App) {
    let parts: Vec<f32> = at.split(',').filter_map(|n| n.trim().parse().ok()).collect();
    let [x1, y1, x2, y2] = parts[..] else {
        eprintln!("{at}: want X,Y,X2,Y2");
        return;
    };
    let (from, to) = (point(px(x1), px(y1)), point(px(x2), px(y2)));
    let modifiers = Modifiers::default();
    let button = MouseButton::Left;
    window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position: from, pressed_button: None, modifiers }), cx);
    let down = MouseDownEvent { button, position: from, modifiers, click_count: 1, first_mouse: false };
    window.dispatch_event(PlatformInput::MouseDown(down), cx);
    for step in 1..=8 {
        let t = step as f32 / 8.;
        let position = point(px(x1 + (x2 - x1) * t), px(y1 + (y2 - y1) * t));
        window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: Some(button), modifiers }), cx);
    }
    window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent { button, position: to, modifiers, click_count: 1 }), cx);
}

/// Drag from `X,Y` to `X2,Y2` in 60 moves, drawing a frame after each, and
/// print how long the frames took: what a hand on the mouse waits for.
/// Needs the `shots` feature, without which nothing is drawn.
pub fn timed_drag(at: &str, window: &mut Window, cx: &mut App) {
    let parts: Vec<f32> = at.split(',').filter_map(|n| n.trim().parse().ok()).collect();
    let [x1, y1, x2, y2] = parts[..] else {
        eprintln!("{at}: want X,Y,X2,Y2");
        return;
    };
    let modifiers = Modifiers::default();
    let button = MouseButton::Left;
    let from = point(px(x1), px(y1));
    window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position: from, pressed_button: None, modifiers }), cx);
    let down = MouseDownEvent { button, position: from, modifiers, click_count: 1, first_mouse: false };
    window.dispatch_event(PlatformInput::MouseDown(down), cx);
    draw(window, cx);
    timed("timed-drag", window, cx, |t, window, cx| {
        let position = point(px(x1 + (x2 - x1) * t), px(y1 + (y2 - y1) * t));
        window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: Some(button), modifiers }), cx);
    });
    let to = point(px(x2), px(y2));
    window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent { button, position: to, modifiers, click_count: 1 }), cx);
}

/// Move the pointer from `X,Y` to `X2,Y2`, no button held, drawing a
/// frame each move; prints how long the frames took.
pub fn timed_move(at: &str, window: &mut Window, cx: &mut App) {
    let parts: Vec<f32> = at.split(',').filter_map(|n| n.trim().parse().ok()).collect();
    let [x1, y1, x2, y2] = parts[..] else {
        eprintln!("{at}: want X,Y,X2,Y2");
        return;
    };
    let modifiers = Modifiers::default();
    timed("timed-move", window, cx, |t, window, cx| {
        let position = point(px(x1 + (x2 - x1) * t), px(y1 + (y2 - y1) * t));
        window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers }), cx);
    });
}

/// Scroll at `X,Y` by `DY` points sixty times, drawing a frame each time;
/// prints how long the frames took.
pub fn timed_scroll(at: &str, window: &mut Window, cx: &mut App) {
    let parts: Vec<f32> = at.split(',').filter_map(|n| n.trim().parse().ok()).collect();
    let [x, y, dy] = parts[..] else {
        eprintln!("{at}: want X,Y,DY");
        return;
    };
    let position = point(px(x), px(y));
    let modifiers = Modifiers::default();
    window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers }), cx);
    draw(window, cx);
    timed("timed-scroll", window, cx, |_, window, cx| {
        let delta = ScrollDelta::Pixels(point(px(0.), px(dy)));
        window.dispatch_event(PlatformInput::Scroll(ScrollEvent { position, delta, modifiers, ..Default::default() }), cx);
    });
}

/// Type `text` a key a frame, over and over for sixty frames.
pub fn timed_type(text: &str, window: &mut Window, cx: &mut App) {
    let keys: Vec<String> = text.chars().map(String::from).collect();
    if keys.is_empty() {
        return;
    }
    timed("timed-type", window, cx, |t, window, cx| {
        let frame = (t * 60.).round() as usize - 1;
        type_text(&keys[frame % keys.len()], window, cx);
    });
}

/// Sixty frames, each after `step` (given how far along, 0 to 1), drawn
/// as the platform would: only what the step invalidated, cached views
/// reused (`draw` refreshes everything, for animations). Prints the
/// frames' mean and worst times.
fn timed(name: &str, window: &mut Window, cx: &mut App, mut step: impl FnMut(f32, &mut Window, &mut App)) {
    let mut frames = Vec::new();
    for i in 1..=60 {
        let start = std::time::Instant::now();
        step(i as f32 / 60., window, cx);
        #[cfg(feature = "shots")]
        window.draw(cx).clear(cx);
        frames.push(start.elapsed().as_secs_f64() * 1000.);
    }
    let mean = frames.iter().sum::<f64>() / frames.len() as f64;
    let (at, worst) = frames.iter().copied().enumerate().fold((0, 0.), |w, (i, t)| if t > w.1 { (i + 1, t) } else { w });
    eprintln!("{name}: {} frames, mean {mean:.1} ms, worst {worst:.1} ms (frame {at})", frames.len());
}

/// Scroll by `DX,DY` points at `X,Y`; with `platform`, as with ⌘ held.
pub fn scroll(at: &str, platform: bool, window: &mut Window, cx: &mut App) {
    let parts: Vec<f32> = at.split(',').filter_map(|n| n.trim().parse().ok()).collect();
    let (x, y, dx, dy) = match parts[..] {
        [x, y, dx, dy] => (x, y, dx, dy),
        [x, y, dy] if platform => (x, y, 0., dy),
        _ => {
            eprintln!("{at}: want X,Y,DX,DY (or X,Y,DY to zoom)");
            return;
        }
    };
    let position = point(px(x), px(y));
    let modifiers = Modifiers { platform, ..Default::default() };
    window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers }), cx);
    let event = ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers,
        ..Default::default()
    };
    window.dispatch_event(PlatformInput::Scroll(event), cx);
}

fn click_times(at: &str, times: usize, button: MouseButton, window: &mut Window, cx: &mut App) {
    press_times(at, times, button, Modifiers::default(), window, cx);
}

fn press_times(at: &str, times: usize, button: MouseButton, modifiers: Modifiers, window: &mut Window, cx: &mut App) {
    let Some(position) = position(at) else {
        return;
    };
    window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers }), cx);
    for click_count in 1..=times {
        let events = [
            PlatformInput::MouseDown(MouseDownEvent {
                button,
                position,
                modifiers,
                click_count,
                first_mouse: false,
            }),
            PlatformInput::MouseUp(MouseUpEvent { button, position, modifiers, click_count }),
        ];
        for event in events {
            window.dispatch_event(event, cx);
        }
    }
}

/// Write the window, as it renders now, to `TM_SHOTS/NAME.png`.
#[cfg(feature = "shots")]
pub fn shot(name: &str, window: &mut Window, cx: &mut App) {
    draw(window, cx);
    let dir = std::env::var_os("TM_SHOTS").map(std::path::PathBuf::from).unwrap_or_default();
    let path = dir.join(format!("{name}.png"));
    match window.render_to_image() {
        Ok(image) => match image.save(&path) {
            Ok(()) => eprintln!("shot: {}", path.display()),
            Err(err) => eprintln!("shot {name}: {err}"),
        },
        Err(err) => eprintln!("shot {name}: {err:#}"),
    }
}

#[cfg(not(feature = "shots"))]
pub fn shot(name: &str, _: &mut Window, _: &mut App) {
    eprintln!("shot {name}: build with `--features shots`");
}
