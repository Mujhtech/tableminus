//! The console: every statement and metadata request the app sent to the
//! connection, newest last, with its time and any error (⌘⇧L).

use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, FocusableExt as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex, v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Console, ConsoleEntry};

/// Bytes of a statement shown; the copied log has all of it. A dump's
/// INSERTs can be megabytes, and laying text out takes time.
const SHOWN_BYTES: usize = 4 * 1024;

pub struct ConsolePanel {
    console: Console,
    /// Hide `-- …` metadata requests, showing only statements.
    statements_only: bool,
    /// The console's version when it was last read.
    seen: usize,
    /// Entries the console keeps.
    total: usize,
    /// The entries listed, oldest first.
    shown: Rc<Vec<Arc<ConsoleEntry>>>,
    /// Lays out only the entries in view.
    list: ListState,
    _poll: Task<()>,
}

impl ConsolePanel {
    pub fn new(console: Console, cx: &mut Context<Self>) -> Self {
        // The console fills from background threads; look for news twice a second.
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                let Ok(()) = this.update(cx, |this, cx| {
                    if this.console.version() != this.seen {
                        this.reload();
                        cx.notify();
                    }
                }) else {
                    break;
                };
            }
        });
        let mut this = Self {
            console,
            statements_only: false,
            seen: 0,
            total: 0,
            shown: Rc::default(),
            list: ListState::new(0, ListAlignment::Top, px(200.)),
            _poll: poll,
        };
        this.reload();
        this
    }

    /// Read the console again, and scroll to its newest entry.
    fn reload(&mut self) {
        self.seen = self.console.version();
        let entries = self.console.entries();
        self.total = entries.len();
        let statements_only = self.statements_only;
        let shown = entries.into_iter().filter(|e| !statements_only || !e.text.starts_with("-- "));
        self.shown = Rc::new(shown.collect());
        self.list.reset(self.shown.len());
        self.list.scroll_to_end();
    }
}

/// One entry: when it ran and for how long, the statement (the start of a
/// long one) and any error.
fn entry_row(entry: &ConsoleEntry, cx: &App) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let meta = entry.text.starts_with("-- ");
    let text = super::inspector::head(&entry.text, SHOWN_BYTES);
    let left = entry.text.len() - text.len();
    v_flex()
        .w_full()
        .py_0p5()
        .child(
            h_flex()
                .gap_2()
                .items_start()
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(muted)
                        .child(format!("{} {:>5} ms", clock(entry.at), entry.elapsed.as_millis())),
                )
                .child(div().flex_1().when(meta, |d| d.text_color(muted)).child(text.to_string())),
        )
        .when(left > 0, |d| {
            let more = format!("{} more", super::structure_view::human_bytes(left as u64));
            d.child(div().pl(px(96.)).italic().text_color(muted).child(more))
        })
        .when_some(entry.error.clone(), |d, error| {
            d.child(div().pl(px(96.)).text_color(cx.theme().danger).child(error))
        })
        .into_any_element()
}

/// `14:03:07`, local time.
pub(super) fn clock(at: std::time::SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let offset = local_offset_seconds();
    let day = (secs + offset).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", day / 3600, day % 3600 / 60, day % 60)
}

/// The local UTC offset, from `localtime_r`.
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
    0
}

impl Render for ConsolePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.total;
        let shown = self.shown.clone();
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .h(px(super::chrome::STRIP_HEIGHT))
                    .flex_shrink_0()
                    .px_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().title_bar)
                    .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).child("Console"))
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(format!("{total} entries")))
                    .child(div().flex_1())
                    .child(
                        Checkbox::new("console-statements-only").focus_ring(false)
                            .small()
                            .label("Statements only")
                            .checked(self.statements_only)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                this.statements_only = *on;
                                this.reload();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("console-copy")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .tooltip("Copy the log")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text: String = this
                                    .console
                                    .entries()
                                    .iter()
                                    .map(|e| format!("-- {} ({} ms)\n{}\n", clock(e.at), e.elapsed.as_millis(), e.text))
                                    .collect();
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            })),
                    )
                    .child(
                        Button::new("console-clear")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Trash)
                            .tooltip("Clear")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.console.clear();
                                this.reload();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .py_1()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .child(list(self.list.clone(), move |ix, _, cx| entry_row(&shown[ix], cx)).size_full()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::clock;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn clock_reads_hours_minutes_seconds() {
        let text = clock(UNIX_EPOCH + Duration::from_secs(3 * 3600 + 4 * 60 + 5));
        let parts: Vec<&str> = text.split(':').collect();
        assert_eq!(parts.len(), 3, "{text}");
        assert!(parts.iter().all(|p| p.len() == 2 && p.parse::<u8>().is_ok()), "{text}");
        assert_eq!(parts[2], "05", "time zones move hours and minutes, not seconds");
    }
}
