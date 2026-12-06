//! A type-to-filter list in a dialog: ⌘P (tables and routines) and ⌘K
//! (databases). Enter or a click picks; ↑ ↓ move.

use std::rc::Rc;

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _, WindowExt as _, h_flex,
        input::{Input, InputEvent, InputState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};

actions!(picker, [SelectNext, SelectPrev]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some("Picker")),
        KeyBinding::new("up", SelectPrev, Some("Picker")),
    ]);
}

#[derive(Clone)]
pub struct PickItem {
    pub label: String,
    /// Shown dimmed after the label (a signature).
    pub detail: Option<String>,
    /// Shown dimmed at the right (what kind of thing it is).
    pub hint: Option<String>,
    pub icon: IconName,
}

pub type OnPick = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub struct Picker {
    input: Entity<InputState>,
    items: Vec<PickItem>,
    selected: usize,
    on_pick: OnPick,
    /// Keeps the selected item in view as ↑ ↓ move it.
    scroll: ScrollHandle,
    _subscription: Subscription,
}

/// Show a picker over `items`; `on_pick` gets the chosen index. As Zed's
/// finder: no title, the query on top, near the top of the window.
pub fn open(
    placeholder: &'static str,
    items: Vec<PickItem>,
    on_pick: OnPick,
    window: &mut Window,
    cx: &mut App,
) {
    let picker = cx.new(|cx| Picker::new(placeholder, items, on_pick, window, cx));
    let focus = std::cell::Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus.replace(false) {
            let input = picker.read(cx).input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        dialog
            .w(px(540.))
            .p_0()
            .margin_top(px(72.))
            .close_button(false)
            .child(picker.clone())
    });
}

impl Picker {
    fn new(
        placeholder: &'static str,
        items: Vec<PickItem>,
        on_pick: OnPick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.pick(this.selected, window, cx),
            InputEvent::Change => {
                this.selected = 0;
                this.scroll.scroll_to_item(0);
                cx.notify();
            }
            _ => {}
        });
        Self {
            input,
            items,
            selected: 0,
            on_pick,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        }
    }

    /// Indexes of the items matching what's typed, best first.
    fn matches(&self, cx: &App) -> Vec<usize> {
        let query = self.input.read(cx).value().to_lowercase();
        let mut scored: Vec<(usize, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(ix, item)| {
                // The detail matches too, after any label that does.
                let detail = || item.detail.as_ref().and_then(|d| fuzzy_score(&d.to_lowercase(), &query)).map(|s| s + 1000);
                fuzzy_score(&item.label.to_lowercase(), &query).or_else(detail).map(|score| (score, ix))
            })
            .collect();
        scored.sort_by_key(|(score, ix)| (*score, self.items[*ix].label.len()));
        scored.into_iter().take(100).map(|(_, ix)| ix).collect()
    }

    fn pick(&mut self, position: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(&ix) = self.matches(cx).get(position) {
            window.close_dialog(cx);
            (self.on_pick)(ix, window, cx);
        }
    }
}

/// Where `query` (lower case) matches `name`, as byte ranges of `name`: the
/// substring when there is one, else each letter of the subsequence.
fn match_ranges(name: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let lower: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    let chars: Vec<(usize, char)> = name.char_indices().collect();
    // Letters whose lower case is longer than one char would misalign.
    if query.is_empty() || lower.len() != chars.len() {
        return Vec::new();
    }
    let query: Vec<char> = query.chars().collect();
    let range = |at: usize| chars[at].0..chars[at].0 + chars[at].1.len_utf8();
    if let Some(start) = lower.windows(query.len()).position(|w| w == query.as_slice()) {
        let end = chars.get(start + query.len()).map_or(name.len(), |(ix, _)| *ix);
        return vec![chars[start].0..end];
    }
    let mut ranges = Vec::new();
    let mut at = 0;
    for q in query {
        let Some(found) = (at..lower.len()).find(|&ix| lower[ix] == q) else {
            return Vec::new();
        };
        ranges.push(range(found));
        at = found + 1;
    }
    ranges
}

/// Lower is better; `None` when `query` isn't a subsequence of `name`.
pub fn fuzzy_score(name: &str, query: &str) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    if let Some(at) = name.find(query) {
        return Some(at);
    }
    let mut chars = name.char_indices();
    let mut gaps = 0;
    let mut last = 0;
    for q in query.chars() {
        let (ix, _) = chars.by_ref().find(|(_, c)| *c == q)?;
        gaps += ix - last;
        last = ix;
    }
    Some(100 + gaps)
}

impl Render for Picker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let matches = self.matches(cx);
        let query = self.input.read(cx).value().to_lowercase();
        let count = matches.len();
        let selected = self.selected.min(count.saturating_sub(1));
        v_flex()
            .key_context("Picker")
            .on_action(cx.listener(move |this, _: &SelectNext, _, cx| {
                this.selected = (selected + 1).min(count.saturating_sub(1));
                this.scroll.scroll_to_item(this.selected);
                cx.notify();
            }))
            .on_action(cx.listener(move |this, _: &SelectPrev, _, cx| {
                this.selected = selected.saturating_sub(1);
                this.scroll.scroll_to_item(this.selected);
                cx.notify();
            }))
            .child(
                h_flex()
                    .h(px(44.))
                    .px_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(Icon::new(IconName::Search).small().text_color(cx.theme().muted_foreground))
                    .child(div().flex_1().child(Input::new(&self.input).appearance(false).p_0())),
            )
            .child(
                v_flex()
                    .id("picker-list")
                    .max_h(px(360.))
                    .p_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .when(matches.is_empty(), |d| {
                        d.child(div().p_2().text_sm().text_color(cx.theme().muted_foreground).child("No matches"))
                    })
                    .children(matches.into_iter().enumerate().map(|(position, ix)| {
                        let item = &self.items[ix];
                        // The letters typed, in the accent colour, as in Zed.
                        let matched = HighlightStyle {
                            color: Some(cx.theme().primary),
                            font_weight: Some(FontWeight::SEMIBOLD),
                            ..Default::default()
                        };
                        let label = StyledText::new(item.label.clone())
                            .with_highlights(match_ranges(&item.label, &query).into_iter().map(|r| (r, matched)));
                        h_flex()
                            .id(("pick", position))
                            .px_2()
                            .h(px(30.))
                            .gap_2()
                            .rounded(px(5.))
                            .text_sm()
                            .cursor_pointer()
                            .when(position == selected, |d| d.bg(cx.theme().accent))
                            .hover(|d| d.bg(cx.theme().list_hover))
                            .child(Icon::new(item.icon).small().text_color(cx.theme().muted_foreground))
                            .child(div().flex_shrink_0().whitespace_nowrap().child(label))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .children(item.detail.clone()),
                            )
                            .when_some(item.hint.clone(), |d, hint| {
                                d.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(hint),
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| this.pick(position, window, cx)))
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{fuzzy_score, match_ranges};

    #[test]
    fn matches_are_marked_where_they_are() {
        assert_eq!(match_ranges("Order_Items", "items"), vec![6..11]);
        // The first letters that fit, as the score counts them.
        assert_eq!(match_ranges("customer_orders", "cor"), vec![0..1, 4..5, 7..8]);
        assert_eq!(match_ranges("café_menu", "é_m"), vec![3..7]);
        assert!(match_ranges("orders", "").is_empty());
        assert!(match_ranges("orders", "xyz").is_empty());
    }

    #[test]
    fn fuzzy_prefers_substrings_then_tight_matches() {
        assert_eq!(fuzzy_score("customers", ""), Some(0));
        assert_eq!(fuzzy_score("customers", "cust"), Some(0));
        assert_eq!(fuzzy_score("order_items", "items"), Some(6));
        assert!(fuzzy_score("customer_orders", "cor").unwrap() >= 100);
        assert_eq!(fuzzy_score("orders", "xyz"), None);
    }
}
