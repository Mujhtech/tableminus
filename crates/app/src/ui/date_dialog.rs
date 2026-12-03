//! Date Picker…: a calendar, and the time of day where the column keeps
//! one, to set a date or time cell from.

use gpui_kit::{
    component::{
        ActiveTheme as _, WindowExt as _,
        calendar::{Calendar, CalendarState, Date},
        h_flex,
        time_field::{TimeField, TimeFieldState, TimePrecision},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use jiff::civil;
use tm_schema::TypeKind;

/// The date and the time in `text`, where they read as such:
/// `2026-12-03`, `14:05:09`, or both with a space or `T` between.
fn parse(text: &str) -> (Option<civil::Date>, Option<civil::Time>) {
    let text = text.trim();
    let date = text.get(..10).and_then(|d| d.parse().ok());
    let rest = if date.is_some() { text.get(11..).unwrap_or("") } else { text };
    let time = rest.get(..8).and_then(|t| t.parse().ok());
    (date, time)
}

/// The value written for `kind`, as databases read it.
fn format(kind: TypeKind, date: civil::Date, time: civil::Time) -> String {
    match kind {
        TypeKind::Date => date.strftime("%Y-%m-%d").to_string(),
        TypeKind::Time => time.strftime("%H:%M:%S").to_string(),
        _ => format!("{} {}", date.strftime("%Y-%m-%d"), time.strftime("%H:%M:%S")),
    }
}

struct DatePick {
    kind: TypeKind,
    calendar: Entity<CalendarState>,
    time: Entity<TimeFieldState>,
}

impl DatePick {
    fn value(&self, cx: &App) -> Option<String> {
        let date = match self.calendar.read(cx).date() {
            Date::Single(date) => date,
            Date::Range(start, _) => start,
        };
        let time = self.time.read(cx).time();
        match self.kind {
            TypeKind::Time => Some(format(self.kind, civil::Date::constant(2000, 1, 1), time)),
            kind => Some(format(kind, date?, time)),
        }
    }
}

impl Render for DatePick {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let with_date = self.kind != TypeKind::Time;
        let with_time = self.kind != TypeKind::Date;
        v_flex()
            .gap_3()
            .items_center()
            .when(with_date, |d| d.child(Calendar::new(&self.calendar)))
            .when(with_time, |d| {
                d.child(
                    h_flex()
                        .gap_2()
                        .child(div().text_sm().text_color(cx.theme().muted_foreground).child("Time"))
                        .child(TimeField::new(&self.time)),
                )
            })
    }
}

/// Open the picker on `current` (or now), for a column of `kind`; `on_pick`
/// gets the value chosen.
pub fn open(
    kind: TypeKind,
    current: Option<String>,
    on_pick: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let now = jiff::ZonedDateTime::now();
    let (date, time) = current.as_deref().map(parse).unwrap_or_default();
    let date = date.unwrap_or(now.date());
    let time = time.unwrap_or(now.time());
    let view = cx.new(|cx| {
        let calendar = cx.new(|cx| {
            let mut calendar = CalendarState::new(window, cx);
            calendar.set_date(Date::Single(Some(date)), window, cx);
            calendar
        });
        let time_field = cx.new(|cx| {
            let mut field = TimeFieldState::new(window, cx).precision(TimePrecision::Second);
            field.set_time(time, window, cx);
            field
        });
        DatePick { kind, calendar, time: time_field }
    });
    let title = match kind {
        TypeKind::Date => "Pick a date",
        TypeKind::Time => "Pick a time",
        _ => "Pick a date and time",
    };
    let on_pick = std::rc::Rc::new(on_pick);
    window.open_alert_dialog(cx, move |alert, _, _| {
        let (view, on_pick) = (view.clone(), on_pick.clone());
        alert
            .confirm()
            .title(title)
            .w(px(320.))
            .description(view.clone())
            .ok_text("Set")
            .on_ok(move |_, window, cx| {
                if let Some(value) = view.read(cx).value(cx) {
                    on_pick(value, window, cx);
                }
                true
            })
    });
}

#[cfg(test)]
mod tests {
    use super::{format, parse};
    use jiff::civil::{date, time};
    use tm_schema::TypeKind;

    #[test]
    fn reads_dates_and_times() {
        assert_eq!(parse("2026-12-03 14:05:09"), (Some(date(2026, 12, 3)), Some(time(14, 5, 9, 0))));
        assert_eq!(parse("2026-12-03T14:05:09.123+00"), (Some(date(2026, 12, 3)), Some(time(14, 5, 9, 0))));
        assert_eq!(parse("2026-12-03"), (Some(date(2026, 12, 3)), None));
        assert_eq!(parse("14:05:09"), (None, Some(time(14, 5, 9, 0))));
        assert_eq!(parse("soon"), (None, None));
    }

    #[test]
    fn writes_what_the_column_keeps() {
        let (d, t) = (date(2026, 12, 3), time(14, 5, 9, 500));
        assert_eq!(format(TypeKind::Date, d, t), "2026-12-03");
        assert_eq!(format(TypeKind::Time, d, t), "14:05:09");
        assert_eq!(format(TypeKind::DateTime, d, t), "2026-12-03 14:05:09");
    }
}
