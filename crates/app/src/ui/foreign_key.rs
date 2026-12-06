//! New Foreign Key…: a column of the table, the table and column it
//! references, and what happens to its rows when that row is deleted or
//! updated. The statements are reviewed before they run.

use std::{rc::Rc, sync::Arc};

use gpui_kit::{
    component::{
        ActiveTheme as _, IndexPath, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputState},
        select::{Select, SelectEvent, SelectState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Database, ForeignKey, TableInfo, TableKind};

use super::toast::{Toast, ToastExt as _};

type Choices = SelectState<Vec<SharedString>>;
type Review = Rc<dyn Fn(ForeignKey, &mut Window, &mut App)>;

struct KeyForm {
    db: Arc<dyn Database>,
    table: TableInfo,
    name: Entity<InputState>,
    column: Entity<Choices>,
    /// The tables a key can reference, in `ref_table`'s order.
    tables: Vec<TableInfo>,
    ref_table: Entity<Choices>,
    ref_column: Entity<Choices>,
    on_delete: Entity<Choices>,
    /// None where the engine has no `ON UPDATE`.
    on_update: Option<Entity<Choices>>,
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

impl KeyForm {
    fn new(
        db: Arc<dyn Database>,
        table: TableInfo,
        columns: Vec<String>,
        keyed: Vec<String>,
        tables: Vec<TableInfo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dialect = db.dialect();
        // The first column that looks like a reference and has no key yet,
        // else the first.
        let first = columns
            .iter()
            .position(|c| {
                c.to_ascii_lowercase().ends_with("_id")
                    && guess(c, &tables).is_some()
                    && !keyed.iter().any(|k| k.eq_ignore_ascii_case(c))
            })
            .unwrap_or(0);
        let name = cx.new(|cx| {
            let name = columns.get(first).map(|c| default_name(&table, c)).unwrap_or_default();
            InputState::new(window, cx).placeholder("Constraint name").default_value(name)
        });
        let items = |names: Vec<String>| names.into_iter().map(SharedString::from).collect::<Vec<_>>();
        let target = columns.get(first).and_then(|c| guess(c, &tables));
        let column = cx.new(|cx| {
            SelectState::new(items(columns.clone()), Some(IndexPath::default().row(first)), window, cx).searchable(true)
        });
        let ref_table = cx.new(|cx| {
            let names = tables.iter().map(|t| t.display_name()).collect();
            SelectState::new(items(names), target.map(|ix| IndexPath::default().row(ix)), window, cx).searchable(true)
        });
        let ref_column = cx.new(|cx| SelectState::new(Vec::<SharedString>::new(), None, window, cx).searchable(true));
        let actions = || items(tm_schema::foreign_key_actions(dialect).iter().map(|a| a.to_string()).collect());
        let on_delete = cx.new(|cx| SelectState::new(actions(), Some(IndexPath::default()), window, cx));
        let on_update = tm_schema::has_on_update(dialect)
            .then(|| cx.new(|cx| SelectState::new(actions(), Some(IndexPath::default()), window, cx)));
        let subscriptions = vec![
            // A new column renames a key whose name wasn't typed, and
            // guesses the table it references.
            cx.subscribe_in(&column, window, |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(Some(column)) = event else {
                    return;
                };
                let typed = this.name.read(cx).value().to_string();
                let auto = typed.is_empty() || typed.starts_with(&format!("fk_{}_", this.table.name));
                if auto {
                    let name = default_name(&this.table, column);
                    this.name.update(cx, |input, cx| input.set_value(name, window, cx));
                }
                if let Some(ix) = guess(column, &this.tables) {
                    this.ref_table.update(cx, |select, cx| {
                        select.set_selected_index(Some(IndexPath::default().row(ix)), window, cx)
                    });
                    this.load_columns(ix, window, cx);
                }
            }),
            cx.subscribe_in(&ref_table, window, |this, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if let SelectEvent::Confirm(Some(_)) = event
                    && let Some(ix) = select.read(cx).selected_index(cx)
                {
                    this.load_columns(ix.row, window, cx);
                }
            }),
        ];
        let mut this = Self {
            db,
            table,
            name,
            column,
            tables,
            ref_table,
            ref_column,
            on_delete,
            on_update,
            _subscriptions: subscriptions,
            _load: Task::ready(()),
        };
        if let Some(ix) = target {
            this.load_columns(ix, window, cx);
        }
        this
    }

    /// The columns of the `ix`th table, its primary key chosen.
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
                let key = columns
                    .iter()
                    .position(|c| c.primary_key)
                    .or_else(|| columns.iter().position(|c| c.name.eq_ignore_ascii_case("id")))
                    .unwrap_or(0);
                let names: Vec<SharedString> = columns.into_iter().map(|c| SharedString::from(c.name)).collect();
                let any = !names.is_empty();
                this.ref_column.update(cx, |select, cx| {
                    select.set_items(names, window, cx);
                    select.set_selected_index(any.then(|| IndexPath::default().row(key)), window, cx);
                });
            })
            .ok();
        });
    }

    /// The key as chosen, or what's missing.
    fn key(&self, cx: &App) -> Result<ForeignKey, &'static str> {
        let column = self.column.read(cx).selected_value().ok_or("Choose a column")?.to_string();
        let ix = self.ref_table.read(cx).selected_index(cx).ok_or("Choose the table it references")?;
        let ref_table = self.tables.get(ix.row).cloned().ok_or("Choose the table it references")?;
        let ref_column = self.ref_column.read(cx).selected_value().ok_or("Choose the column it references")?.to_string();
        let action = |select: &Entity<Choices>| {
            select.read(cx).selected_value().map(|a| a.to_string()).filter(|a| a != "NO ACTION")
        };
        Ok(ForeignKey {
            name: self.name.read(cx).value().trim().to_string(),
            columns: vec![column],
            ref_table,
            ref_columns: vec![ref_column],
            on_update: self.on_update.as_ref().and_then(action),
            on_delete: action(&self.on_delete),
        })
    }
}

impl Render for KeyForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let row = |label: &'static str, control: AnyElement| {
            h_flex()
                .gap_3()
                .child(div().w(px(116.)).flex_shrink_0().text_sm().text_color(muted).child(label))
                .child(div().flex_1().min_w_0().child(control))
        };
        v_flex()
            .gap_2()
            .child(row("Name", Input::new(&self.name).into_any_element()))
            .child(row("Column", Select::new(&self.column).menu_max_h(px(280.)).into_any_element()))
            .child(row(
                "References",
                Select::new(&self.ref_table)
                    .placeholder("Table")
                    .menu_max_h(px(280.))
                    .into_any_element(),
            ))
            .child(row(
                "Column",
                Select::new(&self.ref_column)
                    .placeholder("Column")
                    .menu_max_h(px(280.))
                    .into_any_element(),
            ))
            .child(row("On delete", Select::new(&self.on_delete).into_any_element()))
            .when_some(self.on_update.as_ref(), |d, on_update| {
                d.child(row("On update", Select::new(on_update).into_any_element()))
            })
    }
}

/// Read the database's tables, then ask for a key on one of `columns`
/// (`keyed` ones have one already); `review` gets it.
pub fn open(
    db: Arc<dyn Database>,
    table: TableInfo,
    columns: Vec<String>,
    keyed: Vec<String>,
    review: impl Fn(ForeignKey, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let review: Review = Rc::new(review);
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
                    show(db, table, columns, keyed, tables, review, window, cx)
                }
                Err(err) => window.push_toast(Toast::error(super::error_text(&err)), cx),
            })
            .ok();
        })
        .detach();
}

fn show(
    db: Arc<dyn Database>,
    table: TableInfo,
    columns: Vec<String>,
    keyed: Vec<String>,
    tables: Vec<TableInfo>,
    review: Review,
    window: &mut Window,
    cx: &mut App,
) {
    let form = cx.new(|cx| KeyForm::new(db, table, columns, keyed, tables, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let go: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
            let (form, review) = (form.clone(), review.clone());
            move |window, cx| match form.read(cx).key(cx) {
                Ok(key) => {
                    window.close_dialog(cx);
                    review(key, window, cx);
                }
                Err(missing) => window.push_toast(Toast::info(missing), cx),
            }
        });
        dialog
            .title("New foreign key")
            .w(px(460.))
            .child(form.clone())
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
                    .child(
                        Button::new("fk-review")
                            .primary()
                            .label("Review…")
                            .on_click(move |_, window, cx| go(window, cx)),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::guess;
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
}
