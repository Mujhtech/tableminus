//! Debug builds: `TM_DEV` scripts a run, to reach a screen and take a
//! screenshot without a mouse. Steps are `;`-separated and run a moment
//! apart, on whichever screen the window shows:
//!
//! - anywhere: `wait` (does nothing), `toast:[error |success ]MESSAGE`,
//!   `prefs` (opens Preferences), `action:NAMESPACE::NAME` (any action, from
//!   the focused view, e.g. `action:table::AddFilter`), and `shot:NAME`, which writes the
//!   window as `NAME.png` into `TM_SHOTS` (default: the current directory);
//!   `shot-other:NAME` writes the other windows as `NAME-1.png`….
//!   Shots need the `shots` feature; they render the frame off screen, so the
//!   window need not be visible.
//! - connections screen: `picker`, `form`, `fold:GROUP` (see
//!   [`super::connections`]).
//! - an open connection: `open:TABLE`, `structure`, `query:SQL`,
//!   `sort:COLUMN_INDEX`, `select:ROW`, `edit:ROW,COLUMN,TEXT`, `panel`,
//!   `console`, `find` (⌘P), `fold:schema:NAME`, `backup`, `newtable` (see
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
