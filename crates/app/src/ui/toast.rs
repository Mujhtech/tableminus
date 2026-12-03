//! Toasts: short messages floating over the bottom centre of a window, as
//! Zed shows them. They slide in, stay a few seconds (errors longer) and go;
//! a click dismisses one early. One can offer a button, such as Undo.

use std::{rc::Rc, time::Duration};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex, v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};

/// What a toast's button does.
pub type ToastAction = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Info,
    Success,
    Warning,
    Error,
}

/// A message to show; see [`ToastExt::push_toast`].
#[derive(Clone)]
pub struct Toast {
    kind: Kind,
    message: SharedString,
    action: Option<(SharedString, ToastAction)>,
}

impl Toast {
    fn new(kind: Kind, message: impl Into<SharedString>) -> Self {
        Self { kind, message: sentence(message.into()), action: None }
    }

    /// A button after the message, such as Undo; clicking it also closes
    /// the toast.
    pub fn action(mut self, label: impl Into<SharedString>, action: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.action = Some((label.into(), Rc::new(action)));
        self
    }

    pub fn info(message: impl Into<SharedString>) -> Self {
        Self::new(Kind::Info, message)
    }

    pub fn success(message: impl Into<SharedString>) -> Self {
        Self::new(Kind::Success, message)
    }

    pub fn warning(message: impl Into<SharedString>) -> Self {
        Self::new(Kind::Warning, message)
    }

    pub fn error(message: impl Into<SharedString>) -> Self {
        Self::new(Kind::Error, message)
    }

    /// How long it stays: long enough to read, longer for trouble.
    fn duration(&self) -> Duration {
        let reading = Duration::from_millis(40 * self.message.len() as u64);
        let least = match self.kind {
            // Time to reach for its button.
            _ if self.action.is_some() => Duration::from_secs(8),
            Kind::Info | Kind::Success => Duration::from_secs(3),
            Kind::Warning => Duration::from_secs(5),
            Kind::Error => Duration::from_secs(7),
        };
        least.max(reading).min(Duration::from_secs(15))
    }
}

/// The most toasts on screen at once; older ones go first.
const MOST: usize = 3;

struct Shown {
    id: u64,
    window: WindowId,
    toast: Toast,
}

/// Every window's toasts.
#[derive(Default)]
struct Toasts {
    shown: Vec<Shown>,
    next_id: u64,
}

impl Global for Toasts {}

pub trait ToastExt {
    /// Show `toast` over this window.
    fn push_toast(&mut self, toast: Toast, cx: &mut App);
}

impl ToastExt for Window {
    fn push_toast(&mut self, toast: Toast, cx: &mut App) {
        let window = self.window_handle().window_id();
        let duration = toast.duration();
        let toasts = cx.default_global::<Toasts>();
        toasts.next_id += 1;
        let id = toasts.next_id;
        toasts.shown.push(Shown { id, window, toast });
        let mine: Vec<u64> = toasts.shown.iter().filter(|s| s.window == window).map(|s| s.id).collect();
        if mine.len() > MOST {
            let drop = &mine[..mine.len() - MOST];
            toasts.shown.retain(|s| !drop.contains(&s.id));
        }
        self.refresh();
        let handle = self.window_handle();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(duration).await;
            cx.update(|cx| dismiss(id, handle, cx));
        })
        .detach();
    }
}

fn dismiss(id: u64, window: AnyWindowHandle, cx: &mut App) {
    cx.default_global::<Toasts>().shown.retain(|s| s.id != id);
    window.update(cx, |_, window, _| window.refresh()).ok();
}

/// This window's toasts, to lay over its content; `None` when there are none.
pub fn layer(window: &Window, cx: &App) -> Option<AnyElement> {
    let toasts = cx.try_global::<Toasts>()?;
    let here = window.window_handle().window_id();
    let handle = window.window_handle();
    let shown: Vec<(u64, Toast)> = toasts
        .shown
        .iter()
        .filter(|s| s.window == here)
        .map(|s| (s.id, s.toast.clone()))
        .collect();
    if shown.is_empty() {
        return None;
    }
    let theme = cx.theme();
    Some(
        v_flex()
            .absolute()
            .left_0()
            .right_0()
            // Above the status bars at the foot of the window.
            .bottom(px(52.))
            .items_center()
            .gap_2()
            .children(shown.into_iter().map(|(id, toast)| {
                let (icon, color) = match toast.kind {
                    Kind::Info => (IconName::Info, theme.primary),
                    Kind::Success => (IconName::CircleCheck, theme.success),
                    Kind::Warning => (IconName::TriangleAlert, theme.warning),
                    Kind::Error => (IconName::CircleX, theme.danger),
                };
                h_flex()
                    .id(("toast", id))
                    .max_w(px(560.))
                    .gap_2()
                    .pl_3()
                    .pr_4()
                    .py_2()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .text_color(theme.popover_foreground)
                    .text_sm()
                    .shadow_lg()
                    .cursor_pointer()
                    // Long messages wrap inside the toast's width; the icon
                    // stays by the first line.
                    .items_start()
                    .child(div().h(px(20.)).flex().items_center().flex_shrink_0().child(Icon::new(icon).small().text_color(color)))
                    .child(div().min_w_0().line_height(px(20.)).child(toast.message.clone()))
                    .when_some(toast.action.clone(), |d, (label, action)| {
                        d.pr_2().child(
                            div().h(px(20.)).flex().items_center().flex_shrink_0().child(
                                Button::new(("toast-action", id))
                                    .ghost()
                                    .xsmall()
                                    .label(label)
                                    .text_color(theme.primary)
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        dismiss(id, handle, cx);
                                        action(window, cx);
                                    }),
                            ),
                        )
                    })
                    .on_click(move |_, _, cx| dismiss(id, handle, cx))
                    .with_animation(
                        ("toast-in", id),
                        Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
                        |toast, t| toast.opacity(t).mt(px(10. * (1. - t))),
                    )
            }))
            .into_any_element(),
    )
}

/// Errors arrive in lower case ("an index needs at least one column"); a
/// toast, or any status line, reads as a sentence. A first word that is a name, such as
/// `pg_dump` or `sqlite3`, keeps its case.
pub(super) fn sentence(message: SharedString) -> SharedString {
    let first = message.split_whitespace().next().unwrap_or("");
    let plain = !first.is_empty() && first.chars().all(|c| c.is_ascii_lowercase());
    if !plain {
        return message;
    }
    let mut chars = message.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()).into(),
        None => message,
    }
}

#[cfg(test)]
mod tests {
    // Only what's tested: the module's glob brings GPUI's own `test` macro.
    use super::sentence;

    #[test]
    fn messages_read_as_sentences() {
        assert_eq!(sentence("an index needs a column".into()), "An index needs a column");
        assert_eq!(sentence("Saved".into()), "Saved");
        assert_eq!(sentence("pg_dump was not found".into()), "pg_dump was not found");
        assert_eq!(sentence("sqlite3 failed".into()), "sqlite3 failed");
        assert_eq!(sentence("".into()), "");
    }
}
