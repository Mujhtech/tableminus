//! Tooltips of text that may be long: a statement from History, an error, a
//! routine's arguments. A plain [`Tooltip`] is as wide and tall as its text,
//! so a script's covers the window and runs off its edges; these wrap, and
//! stop after a few lines.

use gpui_kit::{
    component::{ActiveTheme as _, tooltip::Tooltip, v_flex},
    prelude::FluentBuilder as _,
    *,
};

use super::{console, plural};

/// The widest a tooltip gets; longer lines wrap. The smallest window still
/// has room for it beside the pointer.
const WIDTH: f32 = 480.;

/// The most lines a tooltip shows.
const LINES: usize = 12;

/// About how many characters fit across [`WIDTH`]: a longer line counts as
/// the lines it wraps to.
const COLUMNS: usize = 64;

/// `text` in a tooltip, ending in "…" when there's more of it.
pub fn text(text: &str, window: &mut Window, cx: &mut App) -> AnyView {
    let mut start = Start::of(text, LINES, COLUMNS);
    if start.left > 0 && !start.cut {
        start.text.push_str("\n…");
    }
    Tooltip::new(start.text).max_w(px(WIDTH)).build(window, cx)
}

/// The start of a statement or script that a click opens, coloured when it's
/// `sql`, and below it how much more there is.
pub fn statement(text: &str, sql: bool, window: &mut Window, cx: &mut App) -> AnyView {
    let start = Start::of(text, LINES, COLUMNS);
    let more = start.more();
    let text = SharedString::from(start.text);
    Tooltip::element(move |_, cx| {
        let theme = cx.theme();
        let statement = StyledText::new(text.clone());
        let statement = match sql {
            true => statement.with_highlights(console::highlights(&text, cx)),
            false => statement,
        };
        v_flex()
            .gap_1()
            .py_0p5()
            .text_xs()
            .child(div().font_family(theme.mono_font_family.clone()).child(statement))
            .when_some(more.clone(), |d, more| d.child(div().text_color(theme.muted_foreground).child(more)))
    })
    .max_w(px(WIDTH))
    .build(window, cx)
}

/// The start of a text, as much as a tooltip has room for.
#[derive(Debug, PartialEq, Eq)]
struct Start {
    text: String,
    /// Whether the last line shown is only its beginning.
    cut: bool,
    /// Lines after the last one shown.
    left: usize,
}

impl Start {
    fn of(text: &str, lines: usize, columns: usize) -> Self {
        let text = text.trim();
        let mut shown = Vec::new();
        let mut cut = false;
        let mut room = lines;
        for line in text.lines() {
            if room == 0 {
                break;
            }
            // Looks no further than there's room for: one line can be a
            // dump's INSERT, of megabytes.
            if let Some((end, _)) = line.char_indices().nth(room * columns) {
                shown.push(format!("{}…", line[..end].trim_end()));
                cut = true;
                break;
            }
            shown.push(line.to_string());
            room -= line.chars().count().div_ceil(columns).max(1);
        }
        let left = text.lines().count() - shown.len();
        Self { text: shown.join("\n").trim_end().to_string(), cut, left }
    }

    /// What a statement's tooltip says of the rest, if any.
    fn more(&self) -> Option<SharedString> {
        match (self.left, self.cut) {
            (0, false) => None,
            (0, true) => Some("Click to open the whole query".into()),
            (left, _) => Some(format!("{left} more line{}: click to open the query", plural(left)).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: GPUI's own `test` would take the place of Rust's.
    use super::Start;

    fn start(text: &str) -> (String, bool, usize) {
        let Start { text, cut, left } = Start::of(text, 3, 10);
        (text, cut, left)
    }

    #[test]
    fn short_text_shows_whole() {
        assert_eq!(start("SELECT 1"), ("SELECT 1".into(), false, 0));
        assert_eq!(start("\na\r\n\nb\n\n"), ("a\n\nb".into(), false, 0));
        assert_eq!(start(""), ("".into(), false, 0));
        assert_eq!(Start::of("SELECT 1", 3, 10).more(), None);
    }

    #[test]
    fn a_script_stops_after_its_lines() {
        assert_eq!(start("a\nb\nc\nd\ne"), ("a\nb\nc".into(), false, 2));
        // A blank line isn't left at the end.
        assert_eq!(start("a\nb\n\nd"), ("a\nb".into(), false, 1));
        let more = |text| Start::of(text, 3, 10).more().unwrap();
        assert_eq!(more("a\nb\nc\nd"), "1 more line: click to open the query");
        assert_eq!(more("a\nb\nc\nd\ne"), "2 more lines: click to open the query");
    }

    #[test]
    fn a_long_line_counts_as_the_lines_it_wraps_to() {
        // Ten characters fill one line exactly; the eleventh wraps.
        assert_eq!(start("0123456789\nb\nc"), ("0123456789\nb\nc".into(), false, 0));
        assert_eq!(start("0123456789a\nb\nc"), ("0123456789a\nb".into(), false, 1));
        // One too long for the room left shows its beginning.
        let long = "é".repeat(31);
        assert_eq!(start(&long), (format!("{}…", "é".repeat(30)), true, 0));
        assert_eq!(start(&format!("a\n{long}\nc")), (format!("a\n{}…", "é".repeat(20)), true, 1));
        assert_eq!(Start::of(&long, 3, 10).more().unwrap(), "Click to open the whole query");
    }
}
