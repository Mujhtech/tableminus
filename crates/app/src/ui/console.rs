//! The console: every statement and metadata request the app sent to the
//! connection, newest last, with its time and any error (⌘⇧L).

use std::time::{Duration, UNIX_EPOCH};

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
use tm_core::Console;

/// Entries drawn at most; the console keeps more.
const SHOWN: usize = 500;

pub struct ConsolePanel {
    console: Console,
    /// Hide `-- …` metadata requests, showing only statements.
    statements_only: bool,
    seen: usize,
    scroll: ScrollHandle,
    _poll: Task<()>,
}

impl ConsolePanel {
    pub fn new(console: Console, cx: &mut Context<Self>) -> Self {
        // The console fills from background threads; look for news twice a second.
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                let Ok(()) = this.update(cx, |this, cx| {
                    let len = this.console.len();
                    if len != this.seen {
                        this.seen = len;
                        this.scroll.scroll_to_bottom();
                        cx.notify();
                    }
                }) else {
                    break;
                };
            }
        });
        Self {
            console,
            statements_only: false,
            seen: 0,
            scroll: ScrollHandle::new(),
            _poll: poll,
        }
    }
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
        let entries = self.console.entries();
        let total = entries.len();
        let shown: Vec<_> = entries
            .into_iter()
            .filter(|e| !self.statements_only || !e.text.starts_with("-- "))
            .collect();
        let skip = shown.len().saturating_sub(SHOWN);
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
                                this.seen = 0;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .id("console-entries")
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .px_2()
                    .py_1()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .children(shown.into_iter().skip(skip).map(|entry| {
                        let meta = entry.text.starts_with("-- ");
                        v_flex()
                            .py_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_start()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!("{} {:>5} ms", clock(entry.at), entry.elapsed.as_millis())),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .when(meta, |d| d.text_color(cx.theme().muted_foreground))
                                            .child(entry.text.clone()),
                                    ),
                            )
                            .when_some(entry.error.clone(), |d, error| {
                                d.child(div().pl(px(96.)).text_color(cx.theme().danger).child(error))
                            })
                    })),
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
