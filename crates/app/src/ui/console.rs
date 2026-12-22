//! The console: every statement and metadata request the app sent to the
//! connection, newest last, with its time and any error (⌘⇧L).

use std::{
    collections::HashSet,
    ops::Range,
    rc::Rc,
    sync::{Arc, LazyLock},
    time::{Duration, UNIX_EPOCH},
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputEvent, InputState},
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Console, ConsoleEntry};

/// A signal at each change to `console` (see [`Console::watch`]); changes
/// made before it's read come as one.
pub(super) fn changes(console: &Console) -> async_channel::Receiver<()> {
    let (signal, changed) = async_channel::bounded(1);
    console.watch(move || !matches!(signal.try_send(()), Err(async_channel::TrySendError::Closed(_))));
    changed
}

/// Bytes of a statement shown; the copied log has all of it. A dump's
/// INSERTs can be megabytes, and laying text out takes time.
const SHOWN_BYTES: usize = 4 * 1024;

/// A request this long reads as slow: its time shows in the warning colour.
const SLOW: Duration = Duration::from_secs(1);

const ROW: &str = "console-entry";

/// Which entries the console lists.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Show {
    All,
    /// Statements, not the app's `-- …` metadata requests.
    Queries,
    Errors,
}

impl Show {
    fn includes(self, entry: &ConsoleEntry) -> bool {
        match self {
            Show::All => true,
            Show::Queries => !is_meta(entry),
            Show::Errors => entry.error.is_some(),
        }
    }
}

/// A metadata request the app made, named by a `-- comment`.
fn is_meta(entry: &ConsoleEntry) -> bool {
    entry.text.starts_with("-- ")
}

/// Open a statement from the console in a query tab of its own.
pub struct OpenStatement(pub String);

impl EventEmitter<OpenStatement> for ConsolePanel {}

pub struct ConsolePanel {
    console: Console,
    /// Colour statements as SQL: not a Redis or MongoDB connection's.
    sql: bool,
    show: Show,
    search: Entity<InputState>,
    /// The console's version when it was last read.
    seen: usize,
    /// Entries the console keeps, and how many of those failed.
    total: usize,
    errors: usize,
    /// The entries listed, oldest first.
    shown: Rc<Vec<Arc<ConsoleEntry>>>,
    /// Lays out only the entries in view, and follows new ones in while it
    /// shows the newest.
    list: ListState,
    _poll: Task<()>,
    _search: Subscription,
}

impl ConsolePanel {
    pub fn new(console: Console, sql: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // The console fills from background threads: show what's new when
        // it changes, at most ten times a second.
        let changed = changes(&console);
        let poll = cx.spawn(async move |this, cx| {
            while changed.recv().await.is_ok() {
                let Ok(()) = this.update(cx, |this, cx| {
                    if this.console.version() != this.seen {
                        this.reload(false, cx);
                        cx.notify();
                    }
                }) else {
                    break;
                };
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let searched = cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.reload(true, cx);
                cx.notify();
            }
        });
        let list = ListState::new(0, ListAlignment::Top, px(200.));
        list.set_follow_mode(FollowMode::Tail);
        let mut this = Self {
            console,
            sql,
            show: Show::All,
            search,
            seen: 0,
            total: 0,
            errors: 0,
            shown: Rc::default(),
            list,
            _poll: poll,
            _search: searched,
        };
        this.reload(true, cx);
        this
    }

    /// Read the console again. Entries only added at the end join the list
    /// as it is, so a reader scrolled up keeps their place; `refilter`
    /// lists them all again, from the newest.
    fn reload(&mut self, refilter: bool, cx: &App) {
        self.seen = self.console.version();
        let entries = self.console.entries();
        self.total = entries.len();
        self.errors = entries.iter().filter(|e| e.error.is_some()).count();
        let query = self.search.read(cx).value().to_lowercase();
        let show = self.show;
        let shown: Vec<Arc<ConsoleEntry>> =
            entries.into_iter().filter(|e| show.includes(e) && matches(e, &query)).collect();
        let old = &self.shown;
        let kept = |ix: usize| shown.get(ix).zip(old.get(ix)).is_some_and(|(a, b)| Arc::ptr_eq(a, b));
        let appended = !refilter && (old.is_empty() || (kept(0) && kept(old.len() - 1)));
        if appended {
            self.list.splice(old.len()..old.len(), shown.len() - old.len());
        } else {
            self.list.reset(shown.len());
            self.list.scroll_to_end();
        }
        self.shown = Rc::new(shown);
    }

    fn set_show(&mut self, show: Show, cx: &mut Context<Self>) {
        self.show = show;
        self.reload(true, cx);
        cx.notify();
    }

    /// The entries listed, as text: each one's time and how long it took,
    /// then the whole statement and any error.
    fn log_text(&self) -> String {
        self.shown
            .iter()
            .map(|e| {
                let error = e.error.as_ref().map(|err| format!("-- Error: {err}\n")).unwrap_or_default();
                format!("-- {} ({})\n{}\n{error}", clock(e.at), duration(e.elapsed), e.text)
            })
            .collect()
    }

    /// One entry: when it ran and for how long, the statement (the start
    /// of a long one) coloured as SQL, and any error. Its buttons show on
    /// hover.
    fn render_entry(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(entry) = self.shown.get(ix).cloned() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let meta = is_meta(&entry);
        let failed = entry.error.is_some();
        // A transaction's statements end with a line break, which would
        // show as an empty line.
        let shown = entry.text.trim_end();
        let text = super::inspector::head(shown, SHOWN_BYTES);
        let left = shown.len() - text.len();
        let statement = match meta || !self.sql {
            true => StyledText::new(text.to_string()),
            false => StyledText::new(text.to_string()).with_highlights(highlights(text, cx)),
        };
        let open = (!meta).then(|| {
            let sql = entry.text.clone();
            Button::new(("console-open", ix))
                .ghost()
                .xsmall()
                .icon(IconName::SquareTerminal)
                .accessibility_label("Open statement in a query tab")
                .tooltip("Open in a query tab")
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(OpenStatement(sql.clone()))))
        });
        let copy = {
            let text = entry.text.clone();
            Button::new(("console-copy-entry", ix))
                .ghost()
                .xsmall()
                .icon(IconName::Copy)
                .accessibility_label("Copy console entry")
                .tooltip("Copy this entry")
                .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())))
        };
        h_flex()
            .id((ROW, ix))
            .group(ROW)
            .w_full()
            .items_start()
            .gap_2()
            .pl(px(6.))
            .pr_1()
            .py(px(3.))
            // Failures stand out with a bar at their edge.
            .border_l_2()
            .border_color(if failed { danger } else { transparent_black() })
            .when(failed, |d| d.bg(danger.opacity(0.05)))
            .hover(|d| d.bg(theme.list_hover))
            .child(div().w(px(56.)).flex_shrink_0().text_color(muted).child(clock(entry.at)))
            .child(
                div()
                    .w(px(52.))
                    .flex_shrink_0()
                    .text_right()
                    .text_color(if entry.elapsed >= SLOW { theme.warning } else { muted })
                    .child(duration(entry.elapsed)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().when(meta, |d| d.italic().text_color(muted)).child(statement))
                    .when(left > 0, |d| {
                        let more = format!("{} more", super::structure_view::human_bytes(left as u64));
                        d.child(div().italic().text_color(muted).child(more))
                    })
                    .when_some(entry.error.clone(), |d, error| {
                        d.child(
                            h_flex()
                                .gap_1()
                                .items_start()
                                .text_color(danger)
                                .child(Icon::new(IconName::CircleX).xsmall().mt(px(1.)).flex_shrink_0())
                                .child(div().flex_1().min_w_0().child(error)),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_0p5()
                    .opacity(0.)
                    .group_hover(ROW, |s| s.opacity(1.))
                    .children(open)
                    .child(copy),
            )
            .into_any_element()
    }
}

/// Whether `entry` holds `query` (lower case) in its text or error.
fn matches(entry: &ConsoleEntry, query: &str) -> bool {
    query.is_empty()
        || entry.text.to_lowercase().contains(query)
        || entry.error.as_ref().is_some_and(|e| e.to_lowercase().contains(query))
}

/// `<1 ms`, `14 ms`, `1.25 s`, `2 m 05 s`.
fn duration(elapsed: Duration) -> String {
    let ms = elapsed.as_secs_f64() * 1000.;
    match ms {
        ms if ms < 1. => "<1 ms".into(),
        ms if ms < 1000. => format!("{ms:.0} ms"),
        ms if ms < 60_000. => format!("{:.2} s", ms / 1000.),
        _ => format!("{} m {:02} s", elapsed.as_secs() / 60, elapsed.as_secs() % 60),
    }
}

/// SQL's words, upper case, as autocomplete offers them.
static KEYWORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| tm_sql::KEYWORDS.iter().flat_map(|k| k.split_whitespace()).collect());

/// Colour runs for a statement, in the editor's colours: keywords, quoted
/// strings, numbers and comments.
pub(super) fn highlights(text: &str, cx: &App) -> Vec<(Range<usize>, HighlightStyle)> {
    let theme = &cx.theme().highlight_theme;
    let styles = ["keyword", "string", "number", "comment"].map(|name| theme.style(name));
    sql_runs(text)
        .into_iter()
        .filter_map(|(range, kind)| Some((range, styles[kind as usize]?)))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Run {
    Keyword,
    String,
    Number,
    Comment,
}

/// Where `text`'s keywords, strings, numbers and comments are. Every range
/// starts and ends at ASCII, so on characters' edges.
fn sql_runs(text: &str) -> Vec<(Range<usize>, Run)> {
    let bytes = text.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    // To the closing `quote` (doubled, it is one inside), or the end.
    let closing = |from: usize, quote: u8| {
        let mut i = from + 1;
        while i < bytes.len() {
            if bytes[i] == quote {
                if bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                    continue;
                }
                return i + 1;
            }
            i += 1;
        }
        bytes.len()
    };
    let mut runs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let b = bytes[i];
        let run = if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i = text[i..].find('\n').map_or(bytes.len(), |n| i + n);
            Some(Run::Comment)
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = text[i + 2..].find("*/").map_or(bytes.len(), |n| i + 2 + n + 2);
            Some(Run::Comment)
        } else if b == b'\'' {
            i = closing(i, b);
            Some(Run::String)
        } else if b == b'"' || b == b'`' || b == b'[' {
            // A quoted name: not coloured, and no keyword inside.
            i = if b == b'[' { closing(i, b']') } else { closing(i, b) };
            None
        } else if b.is_ascii_digit() {
            while i < bytes.len() && (word(bytes[i]) || bytes[i] == b'.') {
                i += 1;
            }
            Some(Run::Number)
        } else if word(b) {
            while i < bytes.len() && word(bytes[i]) {
                i += 1;
            }
            KEYWORDS.contains(text[start..i].to_ascii_uppercase().as_str()).then_some(Run::Keyword)
        } else {
            i += 1;
            None
        };
        if let Some(run) = run {
            runs.push((start..i, run));
        }
    }
    runs
}

/// `14:03:07`, local time.
pub(super) fn clock(at: std::time::SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let offset = local_offset_seconds();
    let day = (secs + offset).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", day / 3600, day % 3600 / 60, day % 60)
}

/// The local UTC offset, from `localtime_r` (on Windows, which lacks it,
/// from the system's time zone).
fn local_offset_seconds() -> i64 {
    #[cfg(unix)]
    unsafe {
        unsafe extern "C" {
            fn time(t: *mut i64) -> i64;
            fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
        }
        #[repr(C)]
        struct Tm {
            sec: i32,
            min: i32,
            hour: i32,
            mday: i32,
            mon: i32,
            year: i32,
            wday: i32,
            yday: i32,
            isdst: i32,
            gmtoff: std::ffi::c_long,
            zone: *const std::ffi::c_char,
        }
        let now = time(std::ptr::null_mut());
        let mut tm = std::mem::zeroed::<Tm>();
        if localtime_r(&now, &mut tm).is_null() {
            return 0;
        }
        tm.gmtoff as i64
    }
    #[cfg(not(unix))]
    i64::from(jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::now()).seconds())
}

impl Render for ConsolePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let (shown, total) = (self.shown.len(), self.total);
        let count = match shown == total {
            true => format!("{total} entries"),
            false => format!("{shown} of {total}"),
        };
        let errors = match self.errors {
            0 => "Errors".to_string(),
            n => format!("Errors ({n})"),
        };
        let empty = (shown == 0).then(|| match total {
            0 => "Statements sent to the database appear here",
            _ => "No entries match",
        });
        v_flex()
            .size_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .h(px(super::chrome::STRIP_HEIGHT))
                    .flex_shrink_0()
                    .px_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.title_bar)
                    .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).child("Console"))
                    .child(div().text_xs().text_color(muted).child(count))
                    .child(
                        TabBar::new("console-show")
                            .segmented()
                            .xsmall()
                            .child(Tab::new().label("All"))
                            .child(Tab::new().label("Queries"))
                            .child(Tab::new().label(errors))
                            .selected_index(self.show as usize)
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                let show = match ix {
                                    1 => Show::Queries,
                                    2 => Show::Errors,
                                    _ => Show::All,
                                };
                                this.set_show(show, cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        div().w(px(200.)).child(
                            Input::new(&self.search)
                                .xsmall()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).xsmall().text_color(muted)),
                        ),
                    )
                    .child(
                        Button::new("console-copy")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .tooltip("Copy the entries listed")
                            .disabled(shown == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(this.log_text()));
                            })),
                    )
                    .child(
                        Button::new("console-clear")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Trash)
                            .tooltip("Clear")
                            .disabled(total == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.console.clear();
                                this.reload(true, cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .py_1()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .map(|d| match empty {
                        Some(text) => d
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family(theme.font_family.clone())
                            .text_color(muted)
                            .child(text),
                        None => d.child(
                            list(self.list.clone(), cx.processor(|this, ix: usize, _, cx| this.render_entry(ix, cx)))
                                .size_full(),
                        ),
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Run, clock, duration, sql_runs};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn durations_read_in_their_unit() {
        assert_eq!(duration(Duration::from_micros(300)), "<1 ms");
        assert_eq!(duration(Duration::from_millis(14)), "14 ms");
        assert_eq!(duration(Duration::from_millis(1250)), "1.25 s");
        assert_eq!(duration(Duration::from_secs(125)), "2 m 05 s");
    }

    #[test]
    fn statements_colour_keywords_strings_numbers_and_comments() {
        let text = "select \"from\", 'it''s', 42 FROM t_1 -- note\nwhere é = 1.5";
        let runs: Vec<(&str, Run)> = sql_runs(text).into_iter().map(|(r, kind)| (&text[r], kind)).collect();
        assert_eq!(
            runs,
            vec![
                ("select", Run::Keyword),
                ("'it''s'", Run::String),
                ("42", Run::Number),
                ("FROM", Run::Keyword),
                ("-- note", Run::Comment),
                ("where", Run::Keyword),
                ("1.5", Run::Number),
            ]
        );
    }

    #[test]
    fn clock_reads_hours_minutes_seconds() {
        let text = clock(UNIX_EPOCH + Duration::from_secs(3 * 3600 + 4 * 60 + 5));
        let parts: Vec<&str> = text.split(':').collect();
        assert_eq!(parts.len(), 3, "{text}");
        assert!(parts.iter().all(|p| p.len() == 2 && p.parse::<u8>().is_ok()), "{text}");
        assert_eq!(parts[2], "05", "time zones move hours and minutes, not seconds");
    }
}
