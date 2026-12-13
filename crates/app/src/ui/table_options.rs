//! A table's own settings, as a form: its comment; PostgreSQL's
//! tablespace, storage parameters and UNLOGGED; MySQL's engine, character
//! set, collation, row format and next AUTO_INCREMENT; SQLite's STRICT and
//! WITHOUT ROWID. New Table shows it under the columns; a table's Info
//! opens it to change them.

use std::{rc::Rc, sync::Arc};

use gpui_kit::{
    component::{
        ActiveTheme as _, FocusableExt as _, IndexPath, WindowExt as _,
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
use tm_core::{Database, Dialect, TableChoices, TableInfo, TableOptions};
use tm_schema::TableFeatures;

use super::toast::{Toast, ToastExt as _};

type Items = SearchableVec<SharedString>;
type Choices = SelectState<Items>;

/// The first item of a menu: the engine's own default, written as nothing.
const DEFAULT: &str = "Default";

pub struct OptionsForm {
    features: TableFeatures,
    choices: TableChoices,
    comment: Entity<InputState>,
    tablespace: Entity<Choices>,
    params: Entity<InputState>,
    unlogged: bool,
    engine: Entity<Choices>,
    charset: Entity<Choices>,
    collation: Entity<Choices>,
    row_format: Entity<Choices>,
    auto_increment: Entity<InputState>,
    strict: bool,
    without_rowid: bool,
    _subscriptions: Vec<Subscription>,
}

/// "Default", then `names`, with `wanted` among them; and where `wanted` is.
fn menu(names: impl IntoIterator<Item = String>, wanted: Option<&str>) -> (Vec<SharedString>, Option<IndexPath>) {
    let mut items: Vec<SharedString> = vec![DEFAULT.into()];
    items.extend(names.into_iter().map(SharedString::from));
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty());
    let mut at = wanted.and_then(|w| items.iter().position(|i| i.eq_ignore_ascii_case(w)));
    if let (None, Some(w)) = (at, wanted) {
        items.push(w.to_string().into());
        at = Some(items.len() - 1);
    }
    (items, Some(IndexPath::default().row(at.unwrap_or(0))))
}

fn chosen(select: &Entity<Choices>, cx: &App) -> Option<String> {
    select.read(cx).selected_value().map(|v| v.to_string()).filter(|v| v != DEFAULT)
}

impl OptionsForm {
    pub fn new(dialect: Dialect, start: &TableOptions, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let features = tm_schema::table_features(dialect);
        let input = |placeholder: &str, value: String, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
        };
        let select = |(items, at): (Vec<SharedString>, Option<IndexPath>), window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| SelectState::new(SearchableVec::new(items), at, window, cx).searchable(true))
        };
        let comment = input("What it holds", start.comment.clone().unwrap_or_default(), window, cx);
        let params = input("e.g. fillfactor=70, autovacuum_enabled=false", start.params.join(", "), window, cx);
        let auto_increment =
            input("The next id", start.auto_increment.map(|n| n.to_string()).unwrap_or_default(), window, cx);
        let tablespace = select(menu([], start.tablespace.as_deref()), window, cx);
        let engine = select(menu([], start.engine.as_deref()), window, cx);
        let charset = select(menu([], start.charset.as_deref()), window, cx);
        let collation = select(menu([], start.collation.as_deref()), window, cx);
        let formats = tm_schema::ROW_FORMATS.iter().map(|f| f.to_string());
        let row_format = select(menu(formats, start.row_format.as_deref()), window, cx);
        // A character set picked brings its collations, its default chosen.
        let subscriptions = vec![cx.subscribe_in(
            &charset,
            window,
            |this, _, event: &SelectEvent<Items>, window, cx| {
                let SelectEvent::Confirm(value) = event;
                let charset = value.as_ref().map(|v| v.to_string()).filter(|v| v != DEFAULT);
                let default = charset
                    .as_ref()
                    .and_then(|c| this.choices.charsets.iter().find(|(name, _)| name == c))
                    .map(|(_, collation)| collation.clone());
                this.fill_collations(charset.as_deref(), default.as_deref(), window, cx);
            },
        )];
        Self {
            features,
            choices: TableChoices::default(),
            comment,
            tablespace,
            params,
            unlogged: start.unlogged,
            engine,
            charset,
            collation,
            row_format,
            auto_increment,
            strict: start.strict,
            without_rowid: start.without_rowid,
            _subscriptions: subscriptions,
        }
    }

    /// What the server has to choose from, read: the menus filled, what
    /// each shows kept.
    pub fn set_choices(&mut self, choices: TableChoices, window: &mut Window, cx: &mut Context<Self>) {
        self.choices = choices;
        let refill = |select: &Entity<Choices>, names: Vec<String>, window: &mut Window, cx: &mut App| {
            let current = chosen(select, cx);
            let (items, at) = menu(names, current.as_deref());
            select.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(items), window, cx);
                select.set_selected_index(at, window, cx);
            });
        };
        refill(&self.tablespace, self.choices.tablespaces.clone(), window, cx);
        refill(&self.engine, self.choices.engines.clone(), window, cx);
        refill(&self.charset, self.choices.charsets.iter().map(|(name, _)| name.clone()).collect(), window, cx);
        let (charset, collation) = (chosen(&self.charset, cx), chosen(&self.collation, cx));
        self.fill_collations(charset.as_deref(), collation.as_deref(), window, cx);
        cx.notify();
    }

    /// The collations of `charset` (all, for none), `wanted` chosen.
    fn fill_collations(&mut self, charset: Option<&str>, wanted: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let names = (self.choices.collations.iter())
            .filter(|(_, of)| charset.is_none_or(|c| of == c))
            .map(|(name, _)| name.clone());
        let (items, at) = menu(names, wanted);
        self.collation.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(items), window, cx);
            select.set_selected_index(at, window, cx);
        });
        cx.notify();
    }

    /// The settings as filled in, or what's wrong.
    pub fn options(&self, cx: &App) -> Result<TableOptions, String> {
        let f = self.features;
        let text = |input: &Entity<InputState>| Some(input.read(cx).value().trim().to_string()).filter(|t| !t.is_empty());
        let auto_increment = match text(&self.auto_increment).filter(|_| f.auto_increment) {
            Some(next) => Some(next.parse::<u64>().map_err(|_| format!("The next AUTO_INCREMENT is a whole number, not {next}"))?),
            None => None,
        };
        Ok(TableOptions {
            comment: text(&self.comment).filter(|_| f.comment),
            unlogged: f.unlogged && self.unlogged,
            tablespace: chosen(&self.tablespace, cx).filter(|_| f.tablespace),
            params: text(&self.params).filter(|_| f.params).map(|p| tm_schema::parse_params(&p)).unwrap_or_default(),
            engine: chosen(&self.engine, cx).filter(|_| f.engine),
            charset: chosen(&self.charset, cx).filter(|_| f.charset),
            collation: chosen(&self.collation, cx).filter(|_| f.charset),
            row_format: chosen(&self.row_format, cx).filter(|_| f.row_format),
            auto_increment,
            strict: f.strict && self.strict,
            without_rowid: f.without_rowid && self.without_rowid,
        })
    }
}

impl Render for OptionsForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let f = self.features;
        let field = |text: &'static str, control: AnyElement| {
            h_flex()
                .gap_3()
                .child(div().w(px(150.)).flex_shrink_0().text_sm().text_color(muted).child(text))
                .child(div().flex_1().min_w_0().child(control))
        };
        // A box, with what it means under it.
        let flag = |id: &'static str, label: &'static str, note: &'static str, on: bool, set: fn(&mut Self, bool)| {
            field(
                "",
                v_flex()
                    .gap_0p5()
                    .child(
                        Checkbox::new(id)
                            .focus_ring(false)
                            .label(label)
                            .checked(on)
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                set(this, *on);
                                cx.notify();
                            })),
                    )
                    .child(div().pl(px(26.)).text_xs().text_color(muted).child(note))
                    .into_any_element(),
            )
        };
        let menu = |select: &Entity<Choices>| Select::new(select).menu_max_h(px(280.)).into_any_element();
        v_flex()
            .gap_3()
            .when(f.comment, |d| d.child(field("Comment", Input::new(&self.comment).into_any_element())))
            .when(f.engine, |d| d.child(field("Engine", menu(&self.engine))))
            .when(f.charset, |d| {
                d.child(field("Character set", menu(&self.charset))).child(field("Collation", menu(&self.collation)))
            })
            .when(f.row_format, |d| d.child(field("Row format", menu(&self.row_format))))
            .when(f.auto_increment, |d| {
                d.child(field("Next auto-increment", Input::new(&self.auto_increment).into_any_element()))
            })
            .when(f.tablespace, |d| d.child(field("Tablespace", menu(&self.tablespace))))
            .when(f.params, |d| d.child(field("Storage parameters", Input::new(&self.params).into_any_element())))
            .when(f.unlogged, |d| {
                d.child(flag(
                    "table-unlogged",
                    "Unlogged",
                    "Kept out of the write-ahead log: faster writes, but emptied after a crash and not replicated",
                    self.unlogged,
                    |this, on| this.unlogged = on,
                ))
            })
            .when(f.strict, |d| {
                d.child(flag(
                    "table-strict",
                    "Strict",
                    "Values must match their column's type (SQLite 3.37 and later)",
                    self.strict,
                    |this, on| this.strict = on,
                ))
            })
            .when(f.without_rowid, |d| {
                d.child(flag(
                    "table-without-rowid",
                    "Without rowid",
                    "Rows kept by their primary key, which the table then needs",
                    self.without_rowid,
                    |this, on| this.without_rowid = on,
                ))
            })
    }
}

/// Read what the server has to choose from into `form`, in the background.
pub fn load_choices(db: Arc<dyn Database>, form: &Entity<OptionsForm>, window: &mut Window, cx: &mut App) {
    let task = cx.background_spawn(async move { db.table_choices() });
    let form = form.downgrade();
    window
        .spawn(cx, async move |cx| {
            // No menus to fill: the ones there stay.
            let Ok(choices) = task.await else {
                return;
            };
            form.update_in(cx, |form, window, cx| form.set_choices(choices, window, cx)).ok();
        })
        .detach();
}

/// Ask for `table`'s settings, from `start`; `done` gets them, and the
/// dialog stays open when it says why it can't take them.
pub fn open(
    db: Arc<dyn Database>,
    table: &TableInfo,
    start: &TableOptions,
    done: impl Fn(TableOptions, &mut Window, &mut App) -> Result<(), String> + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let dialect = db.dialect();
    let form = cx.new(|cx| OptionsForm::new(dialect, start, window, cx));
    load_choices(db, &form, window, cx);
    let done = Rc::new(done);
    let title = format!("Options of {}", table.display_name());
    window.open_dialog(cx, move |dialog, _, _| {
        let go: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new({
            let (form, done) = (form.clone(), done.clone());
            move |window, cx| match form.read(cx).options(cx) {
                Ok(options) => match done(options, window, cx) {
                    Ok(()) => window.close_dialog(cx),
                    Err(err) => window.push_toast(Toast::error(err), cx),
                },
                Err(err) => window.push_toast(Toast::info(err), cx),
            }
        });
        dialog
            .title(title.clone())
            .w(px(580.))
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
                    .child(Button::new("options-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("options-update").primary().label("Update").on_click(move |_, window, cx| go(window, cx))),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::menu;

    #[test]
    fn a_menu_starts_with_the_default_and_keeps_what_was_set() {
        let (items, at) = menu(["InnoDB".to_string(), "MyISAM".into()], Some("myisam"));
        assert_eq!(items, ["Default", "InnoDB", "MyISAM"]);
        assert_eq!(at.map(|at| at.row), Some(2));
        // Not among them (not read yet): added, chosen.
        let (items, at) = menu([], Some("fast"));
        assert_eq!((items.len(), at.map(|at| at.row)), (2, Some(1)));
        assert_eq!(menu([], None).1.map(|at| at.row), Some(0));
    }
}
