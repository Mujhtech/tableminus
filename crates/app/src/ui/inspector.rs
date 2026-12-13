//! The right panel, as in TablePlus: the details of whatever is selected in
//! the active tab. A row of table data or of query results, or a column,
//! index or foreign key of a table's structure, shows as one field per
//! column. Fields can be edited where the grid they come from can, by
//! typing or from their menu of values (NULL, DEFAULT, NOW()…). JSON shows
//! indented, in the monospaced font; bytes as a picture when they are one,
//! else in hex, and they save to a file or load from one.

use std::{rc::Rc, sync::Arc};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        input::{InputEvent, Textarea, TextareaState},
        menu::DropdownMenu as _,
        table::TableState,
        v_flex, h_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::Value;

use super::grid::{Choice, MenuIn, ResultGrid};

/// Values longer than this (in bytes) are shown without wrapping their
/// lines where a field can be edited, and only in part where it can't:
/// wrapping takes the text system a while for a long value, and a field
/// drawn as plain text is wrapped again every frame.
const LONG: usize = 32 * 1024;

/// What a field shows for a value: its text, or a placeholder naming NULL
/// or DEFAULT.
fn field_text(value: &Option<Value>) -> (String, &'static str) {
    match value {
        None => (String::new(), "DEFAULT"),
        Some(Value::Null) => (String::new(), "NULL"),
        Some(value) => (value.to_string(), ""),
    }
}

/// A value's JSON, indented, when it holds an object or array.
fn json_of(value: &Option<Value>) -> Option<String> {
    match value {
        Some(Value::Text(text)) => super::json_text::pretty(text),
        _ => None,
    }
}

/// What a JSON field writes back: nothing when only its spacing changed,
/// and JSON kept on one line when it was stored on one.
fn json_edit(original: &str, text: String) -> Option<String> {
    use super::json_text::compact;
    if compact(&text) == compact(original) {
        return None;
    }
    let valid = serde_json::from_str::<serde_json::Value>(&text).is_ok();
    Some(if valid && !original.contains('\n') { compact(&text) } else { text })
}

/// What a field that can't be edited shows, made once for the row: the
/// value (JSON indented), or NULL or DEFAULT in italics; a long one in part,
/// with how much more there is.
#[derive(Clone)]
struct Shown {
    text: SharedString,
    muted: bool,
    json: bool,
    more: Option<SharedString>,
}

impl Shown {
    fn new(value: &Option<Value>) -> Self {
        let pretty = json_of(value);
        let json = pretty.is_some();
        let (text, muted) = match value {
            None => ("DEFAULT".to_string(), true),
            Some(Value::Null) => ("NULL".to_string(), true),
            Some(value) => (pretty.unwrap_or_else(|| value.to_string()), false),
        };
        let (text, left) = part(text);
        let more = left.map(|left| format!("{} more", super::structure_view::human_bytes(left as u64)).into());
        Self { text: text.into(), muted, json, more }
    }
}

/// At most [`LONG`] bytes of `text` (see [`head`]), and how many bytes
/// were left out.
fn part(mut text: String) -> (String, Option<usize>) {
    let cut = head(&text, LONG).len();
    if cut == text.len() {
        return (text, None);
    }
    let left = text.len() - cut;
    text.truncate(cut);
    (text, Some(left))
}

/// The start of `text`, at most `limit` bytes, ending at a line's end when
/// one is in the last half.
pub(super) fn head(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut cut = limit;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    if let Some(newline) = text[..cut].rfind('\n').filter(|&at| at > limit / 2) {
        cut = newline;
    }
    &text[..cut]
}

/// The chevron at a field's right edge that opens its menu of values.
fn field_menu(
    grid: &Entity<TableState<ResultGrid>>,
    input: &Entity<TextareaState>,
    row: usize,
    col: usize,
    cx: &App,
) -> Option<AnyElement> {
    let delegate = grid.read(cx).delegate();
    let mut choices = delegate.choices(row, col, MenuIn::Panel);
    // The field is already where a value is typed.
    choices.retain(|c| *c != Choice::Manual);
    while choices.last() == Some(&Choice::Separator) {
        choices.pop();
    }
    if choices.is_empty() {
        return None;
    }
    let (grid, input) = (grid.clone(), input.clone());
    // Show in the field what the grid now holds.
    let show = move |grid: &Entity<TableState<ResultGrid>>, input: &Entity<TextareaState>, window: &mut Window, cx: &mut App| {
        let (text, placeholder) = field_text(&grid.read(cx).delegate().current(row, col));
        input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx);
            input.set_value(text, window, cx);
        });
    };
    let menu = super::grid::choices_menu(choices, delegate.current_ref(row, col), move |choice, window, cx| {
        if let Choice::Lookup(lookup) = choice {
            let (grid, input) = (grid.clone(), input.clone());
            let pick = move |value: Value, window: &mut Window, cx: &mut App| {
                grid.update(cx, |state, cx| {
                    state.delegate_mut().set_cell(row, col, tm_edit::Cell::Value(value));
                    state.refresh(cx);
                    cx.notify();
                });
                show(&grid, &input, window, cx);
            };
            super::lookup::open(lookup.clone(), pick, window, cx);
            return;
        }
        if *choice == Choice::LoadFile {
            super::grid::load_file(grid.downgrade(), row, col, window, cx);
            return;
        }
        if *choice == Choice::SaveFile {
            super::grid::save_file(&grid, row, col, window, cx);
            return;
        }
        if let Choice::Calendar(kind) = *choice {
            let current = grid.read(cx).delegate().current(row, col).filter(|v| !v.is_null());
            let (grid, input) = (grid.clone(), input.clone());
            let pick = move |value: String, window: &mut Window, cx: &mut App| {
                grid.update(cx, |state, cx| {
                    state.delegate_mut().set_cell(row, col, tm_edit::Cell::Value(Value::Text(value)));
                    state.refresh(cx);
                    cx.notify();
                });
                show(&grid, &input, window, cx);
            };
            super::date_dialog::open(kind, current.map(|v| v.to_string()), pick, window, cx);
            return;
        }
        grid.update(cx, |state, cx| {
            state.delegate_mut().choose(row, col, choice);
            state.refresh(cx);
            cx.notify();
        });
        show(&grid, &input, window, cx);
    });
    Some(
        Button::new(("field-menu", col))
            .ghost()
            .xsmall()
            .compact()
            .tab_stop(false)
            .icon(Icon::new(IconName::ChevronDown).text_color(cx.theme().muted_foreground))
            .dropdown_menu_with_anchor(Anchor::TopRight, menu)
            .into_any_element(),
    )
}

/// Bytes of the hex dump a binary field shows.
const DUMP: usize = 256;

/// What a binary field shows, made once for the row: what the bytes are,
/// and a picture of them or their first bytes in hex.
struct Blob {
    bytes: Rc<Vec<u8>>,
    label: SharedString,
    image: Option<Arc<Image>>,
    dump: SharedString,
    /// How many bytes the dump leaves out.
    more: Option<SharedString>,
}

impl Blob {
    fn new(bytes: &[u8]) -> Self {
        let kind = super::binary::kind(bytes);
        let size = super::structure_view::human_bytes(bytes.len() as u64);
        let label = format!("{} · {size}", kind.map_or("Binary", |kind| kind.label)).into();
        let image = kind.and_then(|kind| kind.image).map(|format| Arc::new(Image::from_bytes(format, bytes.to_vec())));
        let (dump, more) = match image {
            Some(_) => (SharedString::default(), None),
            None => {
                let more = bytes.len().checked_sub(DUMP).filter(|&more| more > 0);
                let more = more.map(|more| format!("{} more", super::structure_view::human_bytes(more as u64)).into());
                (super::binary::hex_dump(bytes, DUMP).into(), more)
            }
        };
        Self { bytes: Rc::new(bytes.to_vec()), label, image, dump, more }
    }
}

/// What the panel shows: the selected row of `grid`.
pub struct Subject<'a> {
    /// What one row is, for the header: "Row", "Column", "Index"…
    pub kind: &'static str,
    pub grid: &'a Entity<TableState<ResultGrid>>,
    /// Each column's type, shown beside its name, where known.
    pub types: Vec<String>,
}

/// The panel's state for one tab: the inputs of the row it shows, kept
/// while the row and its pending changes stay the same.
pub struct Inspector {
    fields: Option<Fields>,
    /// The header, then a field per column. Only those in view are laid
    /// out: a table can have hundreds of columns.
    list: ListState,
}

impl Default for Inspector {
    fn default() -> Self {
        Self {
            fields: None,
            list: ListState::new(0, ListAlignment::Top, px(300.)),
        }
    }
}

struct Fields {
    grid: EntityId,
    generation: u64,
    row: usize,
    /// Pending changes when the inputs were filled; refill when they move.
    version: usize,
    inputs: Rc<Vec<Entity<TextareaState>>>,
    /// Which inputs show JSON, indented.
    json: Rc<Vec<bool>>,
    /// What the fields show, where the row can't be edited.
    shown: Rc<Vec<Shown>>,
    /// The fields that hold bytes.
    blobs: Rc<Vec<Option<Blob>>>,
    _subscriptions: Vec<Subscription>,
}

/// What the panel's list draws its items from.
struct Items {
    kind: &'static str,
    grid: Entity<TableState<ResultGrid>>,
    row: usize,
    types: Vec<String>,
    inputs: Rc<Vec<Entity<TextareaState>>>,
    json: Rc<Vec<bool>>,
    shown: Rc<Vec<Shown>>,
    blobs: Rc<Vec<Option<Blob>>>,
}

impl Items {
    fn render(&self, ix: usize, window: &mut Window, cx: &mut App) -> AnyElement {
        let item = match ix.checked_sub(1) {
            None => h_flex()
                .justify_between()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(div().font_semibold().child(format!("{} {}", self.kind.to_uppercase(), self.row + 1)))
                .when(!self.inputs.is_empty(), |d| d.child(super::system::pick("Applies on leaving a field · ⌘↩", "Applies on leaving a field · Ctrl+Enter")))
                .into_any_element(),
            Some(col) => self.field(col, window, cx),
        };
        // The space between items.
        div().w_full().pb_3().child(item).into_any_element()
    }

    fn field(&self, col: usize, window: &mut Window, cx: &mut App) -> AnyElement {
        let (row, mono) = (self.row, cx.theme().mono_font_family.clone());
        let name = self.grid.read(cx).delegate().columns.get(col).cloned().unwrap_or_default();
        let data_type = self.types.get(col).cloned().unwrap_or_default();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .text_xs()
                    .child(div().font_medium().overflow_hidden().text_ellipsis().child(name))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(cx.theme().muted_foreground)
                            .child(data_type),
                    ),
            )
            .map(|d| match self.inputs.get(col) {
                _ if self.blobs.get(col).is_some_and(Option::is_some) => d.child(self.blob(col, window, cx)),
                Some(input) => {
                    let menu = field_menu(&self.grid, input, row, col, cx);
                    // The menu's chevron shows on the field under the
                    // pointer or being typed in, so the list stays quiet.
                    let group: SharedString = format!("field-{col}").into();
                    let focused = input.read(cx).focus_handle(cx).is_focused(window);
                    d.child(
                        div()
                            .relative()
                            .group(group.clone())
                            .child(
                                Textarea::new(input)
                                    .small()
                                    .when(self.json.get(col) == Some(&true), |t| t.font_family(mono.clone()))
                                    .when(menu.is_some(), |t| t.pr(px(26.))),
                            )
                            .children(menu.map(|menu| {
                                div()
                                    .absolute()
                                    .top(px(3.))
                                    .right(px(3.))
                                    .when(!focused, |this| this.opacity(0.).group_hover(group, |s| s.opacity(1.)))
                                    .child(menu)
                            })),
                    )
                }
                None => {
                    let Some(shown) = self.shown.get(col).cloned() else {
                        return d;
                    };
                    d.child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(5.))
                            .bg(cx.theme().secondary)
                            .text_sm()
                            .when(shown.json, |d| d.font_family(mono.clone()).text_xs())
                            .when(shown.muted, |d| d.italic().text_color(cx.theme().muted_foreground))
                            .child(shown.text),
                    )
                    .children(shown.more.map(|more| {
                        div().text_xs().italic().text_color(cx.theme().muted_foreground).child(more)
                    }))
                }
            })
            .into_any_element()
    }
}

impl Items {
    /// A binary field: what it holds, a picture of it or its first bytes in
    /// hex; Save… and, where the grid is editable, Load… and the menu of
    /// values.
    fn blob(&self, col: usize, window: &mut Window, cx: &mut App) -> AnyElement {
        let Some(Some(blob)) = self.blobs.get(col) else {
            return div().into_any_element();
        };
        let (row, theme) = (self.row, cx.theme());
        let delegate = self.grid.read(cx).delegate();
        let name = delegate.columns.get(col).cloned().unwrap_or_default();
        let editable = self.inputs.get(col).is_some() && delegate.changes.as_ref().is_some_and(|c| !c.is_deleted(row));
        let input = self.inputs.get(col).filter(|_| editable);
        let menu = input.and_then(|input| field_menu(&self.grid, input, row, col, cx));
        let bytes = blob.bytes.clone();
        let save = Button::new(("blob-save", col))
            .ghost()
            .xsmall()
            .label("Save…")
            .tooltip("Save to a file")
            .on_click(move |_, window, cx| super::binary::save((*bytes).clone(), &name, window, cx));
        let grid = self.grid.downgrade();
        let load = Button::new(("blob-load", col))
            .ghost()
            .xsmall()
            .label("Load…")
            .tooltip("Put a file's bytes here instead")
            .on_click(move |_, window, cx| super::grid::load_file(grid.clone(), row, col, window, cx));
        let _ = window;
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(blob.label.clone()),
                    )
                    .child(save)
                    .when(editable, |d| d.child(load))
                    .children(menu),
            )
            .child(match &blob.image {
                Some(image) => div()
                    .flex()
                    .justify_center()
                    .p_1()
                    .rounded(px(5.))
                    .bg(theme.secondary)
                    .child(img(image.clone()).max_w_full().max_h(px(220.)).object_fit(ObjectFit::Contain))
                    .into_any_element(),
                None => div()
                    .px_2()
                    .py_1()
                    .rounded(px(5.))
                    .bg(theme.secondary)
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .whitespace_nowrap()
                    .overflow_x_hidden()
                    .child(blob.dump.clone())
                    .into_any_element(),
            })
            .children(blob.more.clone().map(|more| {
                div().text_xs().italic().text_color(theme.muted_foreground).child(more)
            }))
            .into_any_element()
    }
}

impl Inspector {
    /// The panel's content for `subject`, or `empty` when there is nothing
    /// to show.
    pub fn render<V: 'static>(
        &mut self,
        subject: Option<Subject>,
        empty: &str,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> AnyElement {
        let Some(subject) = subject else {
            self.fields = None;
            return message(empty, cx);
        };
        let state = subject.grid.read(cx);
        let row = state.selected_row().or_else(|| state.selected_cell().map(|(row, _)| row));
        let grid = state.delegate();
        let Some(row) = row.filter(|row| *row < grid_rows(grid)) else {
            self.fields = None;
            return message(&format!("Select a {} to see its details.", subject.kind.to_lowercase()), cx);
        };
        self.sync(subject.grid, row, window, cx);
        let Some(fields) = &self.fields else {
            return message(empty, cx);
        };
        let items = Items {
            kind: subject.kind,
            grid: subject.grid.clone(),
            row,
            types: subject.types,
            inputs: fields.inputs.clone(),
            json: fields.json.clone(),
            shown: fields.shown.clone(),
            blobs: fields.blobs.clone(),
        };
        list(self.list.clone(), move |ix, window, cx| items.render(ix, window, cx))
            .size_full()
            .into_any_element()
    }

    /// Fill the inputs for `row` of an editable grid, or what the fields of
    /// a read-only one show, unless they show it already.
    fn sync<V: 'static>(
        &mut self,
        grid: &Entity<TableState<ResultGrid>>,
        row: usize,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let delegate = grid.read(cx).delegate();
        let version = delegate.changes.as_ref().map(|c| c.len()).unwrap_or(0);
        let generation = delegate.generation;
        if self.fields.as_ref().is_some_and(|f| {
            f.grid == grid.entity_id() && f.generation == generation && f.row == row && f.version == version
        }) {
            return;
        }
        let blobs: Vec<Option<Blob>> = (0..delegate.columns.len())
            .map(|col| match delegate.current_ref(row, col) {
                Some(Value::Blob(bytes)) => Some(Blob::new(bytes)),
                _ => None,
            })
            .collect();
        let mut inputs = Vec::new();
        let mut json = Vec::new();
        let mut shown = Vec::new();
        let mut subscriptions = Vec::new();
        if !delegate.is_editable() {
            shown = (0..delegate.columns.len()).map(|col| Shown::new(&delegate.current(row, col))).collect();
        } else {
            let values: Vec<Option<Value>> = (0..delegate.columns.len()).map(|col| delegate.current(row, col)).collect();
            for (col, value) in values.into_iter().enumerate() {
                let (original, placeholder) = field_text(&value);
                let pretty = json_of(&value);
                json.push(pretty.is_some());
                let blob = matches!(value, Some(Value::Blob(_)));
                let input = cx.new(|cx| {
                    let rows = if pretty.is_some() { 16 } else { 10 };
                    let text = pretty.clone().unwrap_or_else(|| original.clone());
                    let mut input = TextareaState::new(window, cx)
                        .auto_grow(1, rows)
                        .soft_wrap(text.len() <= LONG)
                        .placeholder(placeholder)
                        .default_value(text);
                    input.set_disabled(blob, cx);
                    input
                });
                let grid = grid.clone();
                subscriptions.push(cx.subscribe(&input, move |_, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { secondary: true, .. }) {
                        let text = input.read(cx).value().to_string();
                        let text = match pretty {
                            Some(_) => match json_edit(&original, text) {
                                Some(text) => text,
                                None => return,
                            },
                            None => text,
                        };
                        grid.update(cx, |state, cx| {
                            if state.delegate_mut().set_text(row, col, text) {
                                state.refresh(cx);
                                cx.notify();
                            }
                        });
                    }
                }));
                inputs.push(input);
            }
        }
        // The header, then a field per column; the list keeps drawing a field
        // being typed in after it's scrolled away.
        let count = 1 + grid.read(cx).delegate().columns.len();
        let handles: Vec<Option<FocusHandle>> = std::iter::once(None)
            .chain((1..count).map(|ix| inputs.get(ix - 1).map(|input| input.read(cx).focus_handle(cx))))
            .collect();
        let same_grid = self.fields.as_ref().is_some_and(|f| f.grid == grid.entity_id());
        if same_grid && self.list.item_count() == count {
            // Another row of the same grid: stay at the field in view.
            for (ix, handle) in handles.into_iter().enumerate() {
                self.list.splice_focusable(ix..ix + 1, [handle]);
            }
        } else {
            self.list.reset(0);
            self.list.splice_focusable(0..0, handles);
        }
        self.fields = Some(Fields {
            grid: grid.entity_id(),
            generation,
            row,
            version,
            inputs: Rc::new(inputs),
            json: Rc::new(json),
            shown: Rc::new(shown),
            blobs: Rc::new(blobs),
            _subscriptions: subscriptions,
        });
    }
}

fn grid_rows(grid: &ResultGrid) -> usize {
    match &grid.changes {
        Some(changes) => changes.row_count(),
        None => grid.rows.len(),
    }
}

/// A quiet line in the middle of the panel.
fn message(text: &str, cx: &App) -> AnyElement {
    div()
        .pt_8()
        .px_2()
        .text_sm()
        .text_center()
        .text_color(cx.theme().muted_foreground)
        .child(text.to_string())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{LONG, part};

    #[test]
    fn a_long_value_shows_in_part() {
        assert_eq!(part("short".into()), ("short".to_string(), None));
        // Cut at the limit, never inside a character (é is two bytes).
        let text = format!("{}é{}", "x".repeat(LONG - 1), "y".repeat(10));
        let (shown, left) = part(text.clone());
        assert_eq!(shown, "x".repeat(LONG - 1));
        assert_eq!(left, Some(text.len() - (LONG - 1)));
        // At a line's end, when one is in the last half.
        let lines = "line of text\n".repeat(LONG / 13 + 100);
        let (shown, left) = part(lines.clone());
        assert!(shown.ends_with("line of text") && shown.len() <= LONG && shown.len() > LONG - 13);
        assert_eq!(shown.len() + left.unwrap(), lines.len());
    }
}
