//! New Foreign Key… and Edit Foreign Key…: the table it references, its
//! columns paired with the columns they reference (one pair, or more for a
//! key over several), and what happens to its rows when the row they
//! reference is deleted or updated. PostgreSQL's keys also say how they
//! match, whether they can wait for the end of the transaction, whether
//! the rows already there are checked, and a comment. What it makes waits,
//! with the structure's other changes, for the toolbar's Commit.

use std::{rc::Rc, sync::Arc};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, FocusableExt as _, Icon, IndexPath, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputState},
        searchable_list::SearchableVec,
        select::{Select, SelectEvent, SelectState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Database, ForeignKey, TableInfo, TableKind};
use tm_schema::KeyFeatures;

use super::toast::{Toast, ToastExt as _};

type Items = SearchableVec<SharedString>;
type Choices = SelectState<Items>;
/// Gets the key as filled in; an error keeps the form open, said.
type Done = Rc<dyn Fn(ForeignKey, &mut Window, &mut App) -> Result<(), String>>;

const MATCHES: [&str; 2] = ["SIMPLE", "FULL"];

/// A column of the key and the column it references.
struct Pair {
    id: usize,
    column: Entity<Choices>,
    ref_column: Entity<Choices>,
    /// The referenced column to choose once the table's columns are read.
    wanted: Option<String>,
}

struct KeyForm {
    db: Arc<dyn Database>,
    table: TableInfo,
    features: KeyFeatures,
    /// The table's columns.
    columns: Vec<String>,
    name: Entity<InputState>,
    pairs: Vec<Pair>,
    next_pair: usize,
    /// The tables a key can reference, in `ref_table`'s order.
    tables: Vec<TableInfo>,
    ref_table: Entity<Choices>,
    /// The referenced table's columns, once read.
    ref_columns: Vec<SharedString>,
    on_delete: Entity<Choices>,
    /// None where the engine has no `ON UPDATE`.
    on_update: Option<Entity<Choices>>,
    match_type: Entity<Choices>,
    deferrable: bool,
    initially_deferred: bool,
    /// Check the rows already there as it's added (else `NOT VALID`).
    check_rows: bool,
    comment: Entity<InputState>,
    /// The key changed, when one is.
    editing: Option<ForeignKey>,
    _subscriptions: Vec<Subscription>,
    _load: Task<()>,
}

/// The name a key on `column` gets until one is typed.
fn default_name(table: &TableInfo, column: &str) -> String {
    format!("fk_{}_{column}", table.name)
}

/// The table `column` likely references: `customer_id` → `customers`,
/// `shipping_address_id` → `shipping_addresses`, else `addresses`.
fn guess(column: &str, tables: &[TableInfo]) -> Option<usize> {
    let lower = column.to_ascii_lowercase();
    let base = lower.strip_suffix("_id").or_else(|| lower.strip_suffix("id")).filter(|b| !b.is_empty())?;
    let last = base.rsplit('_').next().filter(|last| *last != base);
    [Some(base), last].into_iter().flatten().find_map(|base| {
        let mut names = vec![base.to_string(), format!("{base}s"), format!("{base}es")];
        if let Some(stem) = base.strip_suffix('y') {
            names.push(format!("{stem}ies"));
        }
        tables.iter().position(|t| names.iter().any(|n| t.name.eq_ignore_ascii_case(n)))
    })
}

/// Where `table` is among `tables`: by schema and name, else by name.
fn find_table(table: &TableInfo, tables: &[TableInfo]) -> Option<usize> {
    tables
        .iter()
        .position(|t| t.name == table.name && t.schema == table.schema)
        .or_else(|| tables.iter().position(|t| t.name == table.name))
}

fn items(names: &[String]) -> Items {
    SearchableVec::new(names.iter().map(|n| SharedString::from(n.clone())).collect::<Vec<_>>())
}

fn row(i: usize) -> Option<IndexPath> {
    Some(IndexPath::default().row(i))
}

impl KeyForm {
    #[allow(clippy::too_many_arguments)]
    fn new(
        db: Arc<dyn Database>,
        table: TableInfo,
        columns: Vec<String>,
        keyed: Vec<String>,
        tables: Vec<TableInfo>,
        editing: Option<ForeignKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dialect = db.dialect();
        let features = tm_schema::foreign_key_features(dialect);
        // A new key starts on the first column that looks like a reference
        // and has no key yet, else the first.
        let first = columns
            .iter()
            .position(|c| {
                c.to_ascii_lowercase().ends_with("_id")
                    && guess(c, &tables).is_some()
                    && !keyed.iter().any(|k| k.eq_ignore_ascii_case(c))
            })
            .unwrap_or(0);
        let start = editing.clone().unwrap_or_else(|| ForeignKey {
            name: columns.get(first).map(|c| default_name(&table, c)).unwrap_or_default(),
            columns: columns.get(first).cloned().into_iter().collect(),
            ..ForeignKey::default()
        });
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Constraint name").default_value(start.name.clone()));
        let target = match &editing {
            Some(key) => find_table(&key.ref_table, &tables),
            None => start.columns.first().and_then(|c| guess(c, &tables)),
        };
        let ref_table = cx.new(|cx| {
            let names: Vec<String> = tables.iter().map(|t| t.display_name()).collect();
            SelectState::new(items(&names), target.and_then(row), window, cx).searchable(true)
        });
        let actions = || items(&tm_schema::foreign_key_actions(dialect).iter().map(|a| a.to_string()).collect::<Vec<_>>());
        let action_at = |action: &Option<String>| {
            let action = action.as_deref().map(|a| a.to_ascii_uppercase());
            tm_schema::foreign_key_actions(dialect).iter().position(|a| Some(a.to_string()) == action).unwrap_or(0)
        };
        let on_delete = cx.new(|cx| SelectState::new(actions(), row(action_at(&start.on_delete)), window, cx));
        let on_update = tm_schema::has_on_update(dialect)
            .then(|| cx.new(|cx| SelectState::new(actions(), row(action_at(&start.on_update)), window, cx)));
        let full = start.match_type.as_deref().is_some_and(|m| m.eq_ignore_ascii_case("FULL"));
        let match_type = cx.new(|cx| {
            let matches: Vec<SharedString> = MATCHES.iter().map(|m| SharedString::from(*m)).collect();
            SelectState::new(SearchableVec::new(matches), row(full as usize), window, cx)
        });
        let comment = cx.new(|cx| {
            InputState::new(window, cx).placeholder("What it's for").default_value(start.comment.clone().unwrap_or_default())
        });
        let subscriptions = vec![cx.subscribe_in(
            &ref_table,
            window,
            |this, _, event: &SelectEvent<Items>, window, cx| {
                // By its name: a search narrows the menu's rows, not the tables.
                if let SelectEvent::Confirm(Some(name)) = event
                    && let Some(ix) = this.tables.iter().position(|t| t.display_name() == name.as_ref())
                {
                    for pair in &mut this.pairs {
                        pair.wanted = None;
                    }
                    this.load_columns(ix, window, cx);
                }
            },
        )];
        let mut this = Self {
            db,
            table,
            features,
            columns,
            name,
            pairs: Vec::new(),
            next_pair: 0,
            tables,
            ref_table,
            ref_columns: Vec::new(),
            on_delete,
            on_update,
            match_type,
            deferrable: start.deferrable,
            initially_deferred: start.initially_deferred,
            check_rows: !start.not_valid,
            comment,
            editing,
            _subscriptions: subscriptions,
            _load: Task::ready(()),
        };
        let wanted: Vec<Option<String>> = match this.editing.is_some() {
            true => start.ref_columns.iter().cloned().map(Some).collect(),
            false => vec![None; start.columns.len()],
        };
        for (column, wanted) in start.columns.iter().zip(wanted) {
            this.add_pair(Some(column), wanted, window, cx);
        }
        if this.pairs.is_empty() {
            this.add_pair(None, None, window, cx);
        }
        if let Some(ix) = target {
            this.load_columns(ix, window, cx);
        }
        this
    }

    fn add_pair(&mut self, column: Option<&String>, wanted: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let at = column.and_then(|c| self.columns.iter().position(|x| x == c));
        // A pair added later starts on a column not in the key yet.
        let at = at.or_else(|| {
            let taken: Vec<String> =
                self.pairs.iter().filter_map(|p| p.column.read(cx).selected_value().map(|v| v.to_string())).collect();
            self.columns.iter().position(|c| !taken.contains(c))
        });
        let first = self.pairs.is_empty();
        let column = cx.new(|cx| SelectState::new(items(&self.columns), at.and_then(row), window, cx).searchable(true));
        let ref_column =
            cx.new(|cx| SelectState::new(SearchableVec::new(self.ref_columns.clone()), None, window, cx).searchable(true));
        if first {
            // The key's first column renames a key whose name wasn't typed,
            // and guesses the table it references.
            self._subscriptions.push(cx.subscribe_in(
                &column,
                window,
                |this, _, event: &SelectEvent<Items>, window, cx| {
                    let SelectEvent::Confirm(Some(column)) = event else {
                        return;
                    };
                    if this.editing.is_some() {
                        return;
                    }
                    let typed = this.name.read(cx).value().to_string();
                    if typed.is_empty() || typed.starts_with(&format!("fk_{}_", this.table.name)) {
                        let name = default_name(&this.table, column);
                        this.name.update(cx, |input, cx| input.set_value(name, window, cx));
                    }
                    if let Some(ix) = guess(column, &this.tables) {
                        this.ref_table.update(cx, |select, cx| select.set_selected_index(row(ix), window, cx));
                        for pair in &mut this.pairs {
                            pair.wanted = None;
                        }
                        this.load_columns(ix, window, cx);
                    }
                },
            ));
        }
        self.pairs.push(Pair { id: self.next_pair, column, ref_column, wanted });
        self.next_pair += 1;
        if !self.ref_columns.is_empty() {
            self.fill_ref_columns(window, cx);
        }
        cx.notify();
    }

    fn remove_pair(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.pairs.len() > 1 && ix < self.pairs.len() {
            self.pairs.remove(ix);
            cx.notify();
        }
    }

    /// The columns of the `ix`th table, each pair given the column it wants,
    /// else (a new key) the primary key's, column for column.
    fn load_columns(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = self.tables.get(ix).cloned() else {
            return;
        };
        let db = self.db.clone();
        let task = cx.background_spawn(async move { db.columns(&table) });
        self._load = cx.spawn_in(window, async move |this, cx| {
            let Ok(columns) = task.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                let mut key: Vec<String> = columns.iter().filter(|c| c.primary_key).map(|c| c.name.clone()).collect();
                if key.is_empty() {
                    key = columns.iter().filter(|c| c.name.eq_ignore_ascii_case("id")).map(|c| c.name.clone()).take(1).collect();
                }
                this.ref_columns = columns.into_iter().map(|c| SharedString::from(c.name)).collect();
                for (pair, column) in this.pairs.iter_mut().zip(key) {
                    if pair.wanted.is_none() {
                        pair.wanted = Some(column);
                    }
                }
                this.fill_ref_columns(window, cx);
            })
            .ok();
        });
    }

    fn fill_ref_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for pair in &self.pairs {
            let names = self.ref_columns.clone();
            // A choice made stays, where the table still has it.
            let chosen = pair.ref_column.read(cx).selected_value().map(|v| v.to_string());
            let wanted = pair.wanted.clone().or(chosen);
            let at = wanted.and_then(|w| names.iter().position(|n| n.as_ref() == w.as_str()));
            pair.ref_column.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(names), window, cx);
                select.set_selected_index(at.and_then(row), window, cx);
            });
        }
        cx.notify();
    }

    /// The key as filled in, or what's missing.
    fn key(&self, cx: &App) -> Result<ForeignKey, &'static str> {
        let name = self.ref_table.read(cx).selected_value().ok_or("Choose the table it references")?;
        let ref_table = (self.tables.iter())
            .find(|t| t.display_name() == name.as_ref())
            .cloned()
            .ok_or("Choose the table it references")?;
        let mut columns = Vec::new();
        let mut ref_columns = Vec::new();
        for pair in &self.pairs {
            columns.push(pair.column.read(cx).selected_value().ok_or("Choose a column")?.to_string());
            ref_columns.push(pair.ref_column.read(cx).selected_value().ok_or("Choose the column it references")?.to_string());
        }
        let action = |select: &Entity<Choices>| {
            select.read(cx).selected_value().map(|a| a.to_string()).filter(|a| a != "NO ACTION")
        };
        let f = self.features;
        let full = self.match_type.read(cx).selected_value().is_some_and(|m| m.as_ref() == "FULL");
        let comment = self.comment.read(cx).value().trim().to_string();
        Ok(ForeignKey {
            name: self.name.read(cx).value().trim().to_string(),
            columns,
            ref_table,
            ref_columns,
            on_update: self.on_update.as_ref().and_then(action),
            on_delete: action(&self.on_delete),
            match_type: (f.match_type && full).then(|| "FULL".into()),
            deferrable: f.deferrable && self.deferrable,
            initially_deferred: f.deferrable && self.deferrable && self.initially_deferred,
            not_valid: f.not_valid && !self.check_rows,
            comment: (f.comment && !comment.is_empty()).then_some(comment),
        })
    }

    fn render_pair(&self, ix: usize, pair: &Pair, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        h_flex()
            .gap_1p5()
            .child(div().flex_1().min_w_0().child(Select::new(&pair.column).menu_max_h(px(280.))))
            .child(Icon::new(IconName::ArrowRight).small().text_color(muted))
            .child(div().flex_1().min_w_0().child(Select::new(&pair.ref_column).placeholder("Column").menu_max_h(px(280.))))
            .child(
                Button::new(("remove-pair", pair.id))
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .accessibility_label("Remove column")
                    .tooltip("Remove")
                    .disabled(self.pairs.len() == 1)
                    .on_click(cx.listener(move |this, _, _, cx| this.remove_pair(ix, cx))),
            )
    }
}

impl Render for KeyForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let f = self.features;
        let label = |text: &'static str| div().w(px(96.)).flex_shrink_0().text_sm().text_color(muted).child(text);
        let field = |text: &'static str, control: AnyElement| {
            h_flex().gap_3().child(label(text)).child(div().flex_1().min_w_0().child(control))
        };
        let pairs: Vec<AnyElement> =
            self.pairs.iter().enumerate().map(|(ix, pair)| self.render_pair(ix, pair, cx).into_any_element()).collect();
        let more = self.pairs.len() < self.columns.len();
        // A key already checked can't be unchecked in place.
        let checked_already = self.editing.as_ref().is_some_and(|k| !k.not_valid);
        let deferrable = self.deferrable;
        v_flex()
            .gap_3()
            .child(field("Name", Input::new(&self.name).into_any_element()))
            .child(field(
                "References",
                Select::new(&self.ref_table).placeholder("Table").menu_max_h(px(280.)).into_any_element(),
            ))
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(label("Columns").pt_1p5())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .children(pairs)
                            .when(more, |list| {
                                list.child(
                                    h_flex().child(
                                        Button::new("add-pair")
                                            .ghost()
                                            .small()
                                            .icon(IconName::Plus)
                                            .label("Add column")
                                            .on_click(cx.listener(|this, _, window, cx| this.add_pair(None, None, window, cx))),
                                    ),
                                )
                            }),
                    ),
            )
            .child(field("On delete", Select::new(&self.on_delete).into_any_element()))
            .when_some(self.on_update.as_ref(), |d, on_update| {
                d.child(field("On update", Select::new(on_update).into_any_element()))
            })
            .when(f.match_type, |d| d.child(field("Match", Select::new(&self.match_type).into_any_element())))
            .when(f.deferrable, |d| {
                d.child(field(
                    "",
                    h_flex()
                        .gap_4()
                        .child(
                            Checkbox::new("fk-deferrable")
                                .focus_ring(false)
                                .label("Deferrable")
                                .checked(deferrable)
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    this.deferrable = *on;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Checkbox::new("fk-initially-deferred")
                                .focus_ring(false)
                                .label("Initially deferred")
                                .checked(deferrable && self.initially_deferred)
                                .disabled(!deferrable)
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    this.initially_deferred = *on;
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                ))
            })
            .when(f.not_valid, |d| {
                d.child(field(
                    "",
                    Checkbox::new("fk-check-rows")
                        .focus_ring(false)
                        .label("Check the rows already there (else NOT VALID)")
                        .checked(self.check_rows)
                        .disabled(checked_already)
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            this.check_rows = *on;
                            cx.notify();
                        }))
                        .into_any_element(),
                ))
            })
            .when(f.comment, |d| d.child(field("Comment", Input::new(&self.comment).into_any_element())))
    }
}

/// Read the database's tables, then ask for a key on `table`, whose
/// columns are `columns` (`keyed` ones have one already): a new one, or
/// `editing` changed. `done` gets it; the form stays open when it says why
/// it can't take it.
#[allow(clippy::too_many_arguments)]
pub fn open(
    db: Arc<dyn Database>,
    table: TableInfo,
    columns: Vec<String>,
    keyed: Vec<String>,
    editing: Option<ForeignKey>,
    done: impl Fn(ForeignKey, &mut Window, &mut App) -> Result<(), String> + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let done: Done = Rc::new(done);
    let task = cx.background_spawn({
        let db = db.clone();
        async move { db.tables() }
    });
    window
        .spawn(cx, async move |cx| {
            let tables = task.await;
            cx.update(|window, cx| match tables {
                Ok(tables) => {
                    let tables = tables.into_iter().filter(|t| t.kind == TableKind::Table).collect();
                    show(db, table, columns, keyed, tables, editing, done, window, cx)
                }
                Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
            })
            .ok();
        })
        .detach();
}

#[allow(clippy::too_many_arguments)]
fn show(
    db: Arc<dyn Database>,
    table: TableInfo,
    columns: Vec<String>,
    keyed: Vec<String>,
    tables: Vec<TableInfo>,
    editing: Option<ForeignKey>,
    done: Done,
    window: &mut Window,
    cx: &mut App,
) {
    let title = match &editing {
        Some(key) => format!("Edit foreign key {}", key.name),
        None => format!("New foreign key on {}", table.name),
    };
    let action = if editing.is_some() { "Update" } else { "Add" };
    let form = cx.new(|cx| KeyForm::new(db, table, columns, keyed, tables, editing, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let go: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
            let (form, done) = (form.clone(), done.clone());
            move |window, cx| match form.read(cx).key(cx) {
                Ok(key) => match done(key, window, cx) {
                    Ok(()) => window.close_dialog(cx),
                    Err(err) => window.push_toast(Toast::error(err), cx),
                },
                Err(missing) => window.push_toast(Toast::info(missing), cx),
            }
        });
        dialog
            .title(title.clone())
            .w(px(560.))
            .child(div().id("key-form").max_h(px(560.)).overflow_y_scroll().child(form.clone()))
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
                    .child(Button::new("fk-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("fk-review").primary().label(action).on_click(move |_, window, cx| go(window, cx))),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::{find_table, guess};
    use tm_core::TableInfo;

    #[test]
    fn a_column_names_the_table_it_likely_references() {
        let tables: Vec<TableInfo> = ["customers", "categories", "boxes", "user", "addresses"].map(TableInfo::new).into();
        assert_eq!(guess("customer_id", &tables), Some(0));
        assert_eq!(guess("category_id", &tables), Some(1));
        assert_eq!(guess("box_id", &tables), Some(2));
        assert_eq!(guess("userId", &tables), Some(3));
        assert_eq!(guess("shipping_address_id", &tables), Some(4));
        assert_eq!(guess("total", &tables), None);
    }

    #[test]
    fn a_key_finds_the_table_it_references() {
        let tables = vec![
            TableInfo { schema: Some("audit".into()), ..TableInfo::new("people") },
            TableInfo { schema: Some("public".into()), ..TableInfo::new("people") },
        ];
        let public = TableInfo { schema: Some("public".into()), ..TableInfo::new("people") };
        assert_eq!(find_table(&public, &tables), Some(1));
        assert_eq!(find_table(&TableInfo::new("people"), &tables), Some(0));
        assert_eq!(find_table(&TableInfo::new("pets"), &tables), None);
    }
}
