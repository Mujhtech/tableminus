//! New Index… and Edit Index…: the index's name, method and uniqueness;
//! its keys, each a column or an expression with its order and, where the
//! engine has them, NULLs' place, collation and operator class (MySQL: a
//! prefix length); then what else the engine lets an index say: `INCLUDE`
//! columns, a condition, storage parameters, a comment. What it makes
//! waits, with the structure's other changes, for the toolbar's Commit.

use std::rc::Rc;

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, FocusableExt as _, IndexPath, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        select::{Select, SelectEvent, SelectState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Dialect, IndexInfo, IndexKey, TableInfo};
use tm_schema::IndexFeatures;

use super::toast::{Toast, ToastExt as _};

type Choices = SelectState<Vec<SharedString>>;
/// Gets the index as filled in; an error keeps the form open, said.
type Done = Rc<dyn Fn(IndexInfo, &mut Window, &mut App) -> Result<(), String>>;

const NULLS: [&str; 3] = ["NULLS default", "NULLS FIRST", "NULLS LAST"];
/// A key row's Move up and Remove buttons.
const KEY_BUTTONS: f32 = 56.;
/// The longest name PostgreSQL keeps (MySQL's is 64).
const NAME_LIMIT: usize = 63;

struct KeyRow {
    id: usize,
    text: Entity<InputState>,
    order: Entity<Choices>,
    nulls: Entity<Choices>,
    /// Collation and operator class, as `COLLATE "C" text_pattern_ops`;
    /// on MySQL the prefix length.
    extra: Entity<InputState>,
}

struct IndexForm {
    dialect: Dialect,
    features: IndexFeatures,
    table: TableInfo,
    /// The table's columns: a key named as one is that column, else an
    /// expression.
    columns: Vec<String>,
    name: Entity<InputState>,
    method: Option<Entity<Choices>>,
    unique: bool,
    nulls_not_distinct: bool,
    keys: Vec<KeyRow>,
    next_key: usize,
    include: Entity<InputState>,
    predicate: Entity<InputState>,
    params: Entity<InputState>,
    comment: Entity<InputState>,
    /// The index changed, when one is: what the form doesn't show of it
    /// stays as it is.
    editing: Option<IndexInfo>,
    /// The name last given from the keys: it follows them till one is typed.
    auto_name: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// A name for an index on `keys`: `orders_customer_id_created_at_idx`.
fn default_name(table: &TableInfo, keys: &[String], unique: bool) -> String {
    let mut words = vec![table.name.clone()];
    words.extend(keys.iter().filter(|k| !k.trim().is_empty()).map(|k| {
        let word: String = k.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
        word.split('_').filter(|w| !w.is_empty()).collect::<Vec<_>>().join("_")
    }));
    words.push(if unique { "key" } else { "idx" }.into());
    let mut name = words.into_iter().filter(|w| !w.is_empty()).collect::<Vec<_>>().join("_").to_lowercase();
    if name.len() > NAME_LIMIT {
        let mut cut = NAME_LIMIT;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        name.truncate(cut);
    }
    name
}

/// `COLLATE "C" text_pattern_ops` as its collation and operator class.
fn parse_options(text: &str) -> (Option<String>, Option<String>) {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for c in text.trim().chars() {
        match c {
            '"' => {
                quoted = !quoted;
                word.push(c);
            }
            c if c.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let unquote = |word: &str| match word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
        Some(inner) if !inner.contains('"') || inner.contains("\"\"") => inner.replace("\"\"", "\""),
        _ => word.to_string(),
    };
    let mut collation = None;
    let mut rest = Vec::new();
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case("COLLATE") {
            collation = words.next().map(|w| unquote(&w));
        } else {
            rest.push(word);
        }
    }
    (collation, (!rest.is_empty()).then(|| rest.join(" ")))
}

/// A key's collation and operator class as the form shows them.
fn options_text(dialect: Dialect, key: &IndexKey) -> String {
    let collation = key.collation.as_ref().map(|c| match dialect {
        Dialect::Postgres if !c.contains(['"', '.']) => format!("COLLATE \"{c}\""),
        _ => format!("COLLATE {c}"),
    });
    [collation, key.opclass.clone()].into_iter().flatten().collect::<Vec<_>>().join(" ")
}

fn row(i: usize) -> Option<IndexPath> {
    Some(IndexPath::default().row(i))
}

fn choices(items: &[&str]) -> Vec<SharedString> {
    items.iter().map(|i| SharedString::from(i.to_string())).collect()
}

impl IndexForm {
    fn new(
        dialect: Dialect,
        table: TableInfo,
        columns: Vec<String>,
        editing: Option<IndexInfo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let features = tm_schema::index_features(dialect);
        let start = editing.clone().unwrap_or_default();
        let input = |text: String, placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(text))
        };
        let name = input(start.name.clone(), "Index name", window, cx);
        // The engine's methods, the index's own among them where an
        // extension added it (pgvector's hnsw).
        let method = (!features.methods.is_empty()).then(|| {
            let mut methods: Vec<SharedString> = choices(features.methods);
            let current = start.method.clone().unwrap_or_else(|| features.methods[0].to_string());
            let at = match methods.iter().position(|m| m.eq_ignore_ascii_case(&current)) {
                Some(at) => at,
                None => {
                    methods.push(current.into());
                    methods.len() - 1
                }
            };
            cx.new(|cx| SelectState::new(methods, row(at), window, cx))
        });
        let include = input(start.include.join(", "), "Columns stored with the keys, as email, name", window, cx);
        let predicate = input(start.predicate.clone().unwrap_or_default(), "As deleted_at IS NULL", window, cx);
        let params = input(
            start.params.iter().map(|p| p.replacen('=', " = ", 1)).collect::<Vec<_>>().join(", "),
            "As fillfactor = 70",
            window,
            cx,
        );
        let comment = input(start.comment.clone().unwrap_or_default(), "What it's for", window, cx);
        let mut subscriptions = Vec::new();
        if let Some(method) = &method {
            subscriptions.push(cx.subscribe(method, |_, _, _: &SelectEvent<Vec<SharedString>>, cx| cx.notify()));
        }
        let mut this = Self {
            dialect,
            features,
            table,
            columns,
            name,
            method,
            unique: start.unique,
            nulls_not_distinct: start.nulls_not_distinct,
            keys: Vec::new(),
            next_key: 0,
            include,
            predicate,
            params,
            comment,
            editing,
            auto_name: None,
            _subscriptions: subscriptions,
        };
        for (ix, column) in start.columns.iter().enumerate() {
            this.add_key(column, &start.key(ix), window, cx);
        }
        if this.keys.is_empty() {
            this.add_key("", &IndexKey::default(), window, cx);
        }
        // A new index is named from its keys till a name is typed.
        if this.editing.is_none() {
            this.auto_name = Some(String::new());
            this.rename(window, cx);
        }
        this
    }

    fn add_key(&mut self, text: &str, key: &IndexKey, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.dialect;
        let text_state = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Column or expression").default_value(text.to_string())
        });
        let order = cx.new(|cx| SelectState::new(choices(&["ASC", "DESC"]), row(key.descending as usize), window, cx));
        let nulls_at = match key.nulls.as_deref() {
            Some(n) if n.eq_ignore_ascii_case("FIRST") => 1,
            Some(n) if n.eq_ignore_ascii_case("LAST") => 2,
            _ => 0,
        };
        let nulls = cx.new(|cx| SelectState::new(choices(&NULLS), row(nulls_at), window, cx));
        let (extra_text, extra_hint) = match dialect {
            Dialect::Mysql => (key.length.map(|n| n.to_string()).unwrap_or_default(), "Length"),
            Dialect::Postgres => (options_text(dialect, key), "COLLATE, class"),
            _ => (options_text(dialect, key), "COLLATE NOCASE"),
        };
        let extra = cx.new(|cx| InputState::new(window, cx).placeholder(extra_hint).default_value(extra_text));
        self._subscriptions.push(cx.subscribe_in(&text_state, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::Change = event {
                this.rename(window, cx);
                cx.notify();
            }
        }));
        self.keys.push(KeyRow { id: self.next_key, text: text_state, order, nulls, extra });
        self.next_key += 1;
        cx.notify();
    }

    /// Name the index from its keys, unless a name was typed.
    fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(last) = self.auto_name.clone() else {
            return;
        };
        let current = self.name.read(cx).value().to_string();
        if current != last {
            self.auto_name = None;
            return;
        }
        let keys: Vec<String> = self.keys.iter().map(|k| k.text.read(cx).value().to_string()).collect();
        let name = default_name(&self.table, &keys, self.unique);
        if name != current {
            self.name.update(cx, |input, cx| input.set_value(name.clone(), window, cx));
        }
        self.auto_name = Some(name);
    }

    fn remove_key(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.keys.len() {
            self.keys.remove(ix);
            self.rename(window, cx);
            cx.notify();
        }
    }

    fn raise_key(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix > 0 && ix < self.keys.len() {
            self.keys.swap(ix - 1, ix);
            self.rename(window, cx);
            cx.notify();
        }
    }

    /// The method chosen, as the engine names it.
    fn method(&self, cx: &App) -> Option<String> {
        let method = self.method.as_ref()?;
        method.read(cx).selected_value().map(|m| m.to_string())
    }

    /// Keys can be ordered: PostgreSQL's B-trees alone take an order.
    fn ordered(&self, cx: &App) -> bool {
        match self.dialect {
            Dialect::Postgres => self.method(cx).is_none_or(|m| m.eq_ignore_ascii_case("btree")),
            Dialect::Mysql => !self.method(cx).is_some_and(|m| matches!(m.as_str(), "FULLTEXT" | "SPATIAL")),
            _ => self.features.descending,
        }
    }

    /// The column `text` names, as the table spells it.
    fn column(&self, text: &str) -> Option<&String> {
        self.columns.iter().find(|c| c.as_str() == text).or_else(|| self.columns.iter().find(|c| c.eq_ignore_ascii_case(text)))
    }

    /// The index as filled in, or what's missing.
    fn index(&self, cx: &App) -> Result<IndexInfo, String> {
        let f = self.features;
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            return Err("Name the index".into());
        }
        let ordered = self.ordered(cx);
        let mut columns = Vec::new();
        let mut keys = Vec::new();
        for key in &self.keys {
            let text = key.text.read(cx).value().trim().to_string();
            if text.is_empty() {
                continue;
            }
            let column = self.column(&text).cloned();
            let extra = key.extra.read(cx).value().trim().to_string();
            let (collation, opclass) = if f.collation || f.opclass { parse_options(&extra) } else { (None, None) };
            let length = match (f.length, extra.as_str()) {
                (true, "") | (false, _) => None,
                (true, n) => Some(n.parse::<u32>().ok().filter(|n| *n > 0).ok_or("A prefix length is a number of characters")?),
            };
            let descending = ordered && key.order.read(cx).selected_index(cx).is_some_and(|ix| ix.row == 1);
            let nulls = match key.nulls.read(cx).selected_index(cx).map(|ix| ix.row) {
                Some(1) if ordered && f.nulls_order => Some("FIRST".to_string()),
                Some(2) if ordered && f.nulls_order => Some("LAST".to_string()),
                _ => None,
            };
            keys.push(IndexKey {
                expression: column.is_none(),
                descending,
                nulls,
                collation: collation.filter(|_| f.collation),
                opclass: opclass.filter(|_| f.opclass),
                length,
            });
            columns.push(column.unwrap_or(text));
        }
        if columns.is_empty() {
            return Err("Add a column to index".into());
        }
        while keys.last().is_some_and(|key| *key == IndexKey::default()) {
            keys.pop();
        }
        let text = |input: &Entity<InputState>| Some(input.read(cx).value().trim().to_string()).filter(|t| !t.is_empty());
        let include = match f.include {
            true => text(&self.include)
                .map(|t| t.split(',').map(|c| c.trim()).filter(|c| !c.is_empty()).map(|c| self.column(c).cloned().unwrap_or(c.into())).collect())
                .unwrap_or_default(),
            false => Vec::new(),
        };
        Ok(IndexInfo {
            name,
            columns,
            keys,
            unique: self.unique,
            method: self.method(cx),
            include,
            predicate: text(&self.predicate).filter(|_| f.predicate),
            params: text(&self.params).filter(|_| f.params).map(|t| tm_schema::parse_params(&t)).unwrap_or_default(),
            nulls_not_distinct: f.nulls_not_distinct && self.unique && self.nulls_not_distinct,
            comment: text(&self.comment).filter(|_| f.comment),
            ..self.editing.clone().unwrap_or_default()
        })
    }

    fn focus_first(&self, window: &mut Window, cx: &mut App) {
        let target = match &self.editing {
            Some(_) => &self.name,
            None => match self.keys.first() {
                Some(key) => &key.text,
                None => &self.name,
            },
        };
        target.update(cx, |input, cx| input.focus(window, cx));
    }

    fn render_key(&self, ix: usize, key: &KeyRow, ordered: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let f = self.features;
        let typed = key.text.read(cx).value().trim().to_string();
        // Not one of the table's columns: an expression (or a typo).
        let expression = !typed.is_empty() && self.column(&typed).is_none();
        let id = key.id;
        h_flex()
            .gap_1()
            .child(
                div().flex_1().min_w(px(150.)).child(Input::new(&key.text).when(expression, |input| {
                    input.suffix(div().text_xs().text_color(muted).child("expression"))
                })),
            )
            .when(ordered && f.descending, |row| row.child(div().w(px(80.)).flex_shrink_0().child(Select::new(&key.order))))
            .when(ordered && f.nulls_order, |row| {
                row.child(div().w(px(132.)).flex_shrink_0().child(Select::new(&key.nulls)))
            })
            .when(f.collation || f.opclass || f.length, |row| {
                let width = if f.length { 76. } else if f.opclass { 168. } else { 140. };
                row.child(div().w(px(width)).flex_shrink_0().child(Input::new(&key.extra)))
            })
            .child(h_flex().w(px(KEY_BUTTONS)).flex_shrink_0().justify_end().child(
                Button::new(("raise-key", id))
                    .ghost()
                    .small()
                    .icon(IconName::ArrowUp)
                    .accessibility_label("Move key up")
                    .tooltip("Move up")
                    .disabled(ix == 0)
                    .on_click(cx.listener(move |this, _, window, cx| this.raise_key(ix, window, cx))),
            ).child(
                Button::new(("remove-key", id))
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .accessibility_label("Remove key")
                    .tooltip("Remove")
                    .disabled(self.keys.len() == 1)
                    .on_click(cx.listener(move |this, _, window, cx| this.remove_key(ix, window, cx))),
            ))
    }
}

impl Render for IndexForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let f = self.features;
        let ordered = self.ordered(cx);
        let label = |text: &'static str| div().w(px(84.)).flex_shrink_0().text_sm().text_color(muted).child(text);
        let field = |text: &'static str, control: AnyElement| {
            h_flex().gap_3().child(label(text)).child(div().flex_1().min_w_0().child(control))
        };
        let caption = |text: &'static str| div().text_xs().text_color(muted).child(text);
        let view = cx.entity().downgrade();
        let taken: Vec<String> = self.keys.iter().map(|k| k.text.read(cx).value().trim().to_string()).collect();
        let offered: Vec<String> =
            self.columns.iter().filter(|c| !taken.iter().any(|t| t.eq_ignore_ascii_case(c))).cloned().collect();
        let add = Button::new("add-key")
            .ghost()
            .small()
            .icon(IconName::Plus)
            .label("Add key")
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let menu = offered.iter().fold(menu.max_h(px(280.)).scrollable(true), |menu, column| {
                    let (view, column) = (view.clone(), column.clone());
                    menu.item(PopupMenuItem::new(column.clone()).on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.fill_key(&column, window, cx)).ok();
                    }))
                });
                let view = view.clone();
                menu.separator().item(PopupMenuItem::new("Expression").on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| {
                        this.add_key("", &IndexKey { expression: true, ..IndexKey::default() }, window, cx);
                        if let Some(key) = this.keys.last() {
                            key.text.update(cx, |input, cx| input.focus(window, cx));
                        }
                    })
                    .ok();
                }))
            });
        let keys: Vec<AnyElement> =
            self.keys.iter().enumerate().map(|(ix, key)| self.render_key(ix, key, ordered, cx).into_any_element()).collect();
        let unique = self.unique;
        v_flex()
            .gap_3()
            .child(field("Name", Input::new(&self.name).into_any_element()))
            .when_some(self.method.as_ref(), |form, method| {
                form.child(field("Method", Select::new(method).menu_max_h(px(280.)).into_any_element()))
            })
            .child(
                h_flex()
                    .gap_3()
                    .child(label(""))
                    .child(
                        Checkbox::new("index-unique")
                            .focus_ring(false)
                            .label("Unique")
                            .checked(unique)
                            .on_click(cx.listener(|this, on: &bool, window, cx| {
                                this.unique = *on;
                                this.rename(window, cx);
                                cx.notify();
                            })),
                    )
                    .when(f.nulls_not_distinct, |row| {
                        row.child(
                            Checkbox::new("index-nulls-not-distinct")
                                .focus_ring(false)
                                .label("NULLS NOT DISTINCT")
                                .checked(unique && self.nulls_not_distinct)
                                .disabled(!unique)
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    this.nulls_not_distinct = *on;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(div().flex_1().child(caption("Keys")))
                            .when(ordered && f.descending, |row| row.child(div().w(px(80.)).child(caption("Order"))))
                            .when(ordered && f.nulls_order, |row| row.child(div().w(px(132.)).child(caption("NULLs"))))
                            .when(f.collation || f.opclass || f.length, |row| {
                                let (width, text) = if f.length {
                                    (76., "Prefix")
                                } else if f.opclass {
                                    (168., "Collation, class")
                                } else {
                                    (140., "Collation")
                                };
                                row.child(div().w(px(width)).child(caption(text)))
                            })
                            .child(div().w(px(KEY_BUTTONS)).flex_shrink_0()),
                    )
                    .children(keys)
                    .child(h_flex().child(add)),
            )
            .when(f.include, |form| form.child(field("Include", Input::new(&self.include).into_any_element())))
            .when(f.predicate, |form| form.child(field("Where", Input::new(&self.predicate).into_any_element())))
            .when(f.params, |form| form.child(field("With", Input::new(&self.params).into_any_element())))
            .when(f.comment, |form| form.child(field("Comment", Input::new(&self.comment).into_any_element())))
    }
}

impl IndexForm {
    /// A column chosen from the menu: into the empty key row, else a new one.
    fn fill_key(&mut self, column: &str, window: &mut Window, cx: &mut Context<Self>) {
        let empty = self.keys.iter().find(|k| k.text.read(cx).value().trim().is_empty()).map(|k| k.text.clone());
        match empty {
            Some(text) => text.update(cx, |input, cx| input.set_value(column.to_string(), window, cx)),
            None => self.add_key(column, &IndexKey::default(), window, cx),
        }
        self.rename(window, cx);
        cx.notify();
    }
}

/// Ask for an index on `table`, whose columns are `columns`: a new one, or
/// `editing` changed. `done` gets it; the form stays open when it says why
/// it can't take it.
pub fn open(
    dialect: Dialect,
    table: TableInfo,
    columns: Vec<String>,
    editing: Option<IndexInfo>,
    done: impl Fn(IndexInfo, &mut Window, &mut App) -> Result<(), String> + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let done: Done = Rc::new(done);
    let title = match &editing {
        Some(index) => format!("Edit index {}", index.name),
        None => format!("New index on {}", table.name),
    };
    let action = if editing.is_some() { "Update" } else { "Add" };
    let wide = matches!(dialect, Dialect::Postgres);
    let form = cx.new(|cx| IndexForm::new(dialect, table, columns, editing, window, cx));
    let focus = std::cell::Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus.replace(false) {
            form.update(cx, |form, cx| form.focus_first(window, cx));
        }
        let go: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
            let (form, done) = (form.clone(), done.clone());
            move |window, cx| match form.read(cx).index(cx) {
                Ok(index) => match done(index, window, cx) {
                    Ok(()) => window.close_dialog(cx),
                    Err(err) => window.push_toast(Toast::error(err), cx),
                },
                Err(missing) => window.push_toast(Toast::info(missing), cx),
            }
        });
        dialog
            .title(title.clone())
            .w(px(if wide { 680. } else { 560. }))
            .child(div().id("index-form").max_h(px(560.)).overflow_y_scroll().child(form.clone()))
            .on_ok({
                let go = go.clone();
                move |_, window, cx| {
                    go(window, cx);
                    false
                }
            })
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("index-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("index-ok").primary().label(action).on_click(move |_, window, cx| go(window, cx))),
            )
    });
}

#[cfg(test)]
mod tests {
    use tm_core::{Dialect, IndexKey, TableInfo};

    use super::{default_name, options_text, parse_options};

    #[test]
    fn an_index_is_named_for_its_keys() {
        let t = TableInfo::new("Orders");
        assert_eq!(default_name(&t, &["customer_id".into(), "created at".into()], false), "orders_customer_id_created_at_idx");
        assert_eq!(default_name(&t, &["lower(email)".into(), "".into()], true), "orders_lower_email_key");
        assert!(default_name(&t, &["x".repeat(80)], false).len() <= 63);
    }

    #[test]
    fn options_hold_a_collation_and_an_operator_class() {
        assert_eq!(parse_options("COLLATE \"C\" text_pattern_ops"), (Some("C".into()), Some("text_pattern_ops".into())));
        assert_eq!(parse_options(" collate NOCASE "), (Some("NOCASE".into()), None));
        assert_eq!(parse_options("gin_trgm_ops"), (None, Some("gin_trgm_ops".into())));
        assert_eq!(parse_options("COLLATE \"en US\""), (Some("en US".into()), None));
        assert_eq!(parse_options(""), (None, None));
        let key = IndexKey { collation: Some("C".into()), opclass: Some("text_pattern_ops".into()), ..Default::default() };
        assert_eq!(options_text(Dialect::Postgres, &key), "COLLATE \"C\" text_pattern_ops");
        assert_eq!(parse_options(&options_text(Dialect::Postgres, &key)), (key.collation, key.opclass));
        let nocase = IndexKey { collation: Some("NOCASE".into()), ..Default::default() };
        assert_eq!(options_text(Dialect::Sqlite, &nocase), "COLLATE NOCASE");
    }
}
