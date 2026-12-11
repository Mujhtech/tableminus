//! Changes waiting to be committed, across every open table, query result
//! and structure, and the tables marked to empty or drop, as TablePlus
//! lists them: each change's SQL, grouped by where it is, with a way to
//! leave any of them out before committing.

use std::rc::Rc;

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex, v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{Dialect, TableInfo};
use tm_edit::{ChangeSet, Pending};

use super::{
    query_tab::QueryTab,
    sql_dialog::{Batch, Phase},
    structure_view::{StructureView, TakenStructure},
    table_tab::TableTab,
};

/// Where changes wait to be committed: an open table's rows, a query's
/// result that comes straight from one table, a table's structure, and the
/// tables to empty or drop. The toolbar's count, Preview, Discard and
/// Commit take them all together.
#[derive(Clone)]
pub enum Edits {
    Table(Entity<TableTab>),
    Query(Entity<QueryTab>),
    Structure(Entity<StructureView>),
    Tables(Entity<TableOps>),
}

/// [`Edits`] that don't keep a closed tab alive.
#[derive(Clone)]
pub enum WeakEdits {
    Table(WeakEntity<TableTab>),
    Query(WeakEntity<QueryTab>),
    Structure(WeakEntity<StructureView>),
    Tables(WeakEntity<TableOps>),
}

impl WeakEdits {
    pub fn upgrade(&self) -> Option<Edits> {
        match self {
            WeakEdits::Table(tab) => tab.upgrade().map(Edits::Table),
            WeakEdits::Query(tab) => tab.upgrade().map(Edits::Query),
            WeakEdits::Structure(view) => view.upgrade().map(Edits::Structure),
            WeakEdits::Tables(ops) => ops.upgrade().map(Edits::Tables),
        }
    }
}

/// One pending change, as the preview lists it.
pub struct Item {
    pub change: Change,
    /// What it does, in a word: edit, new, delete, add, drop, empty.
    pub word: &'static str,
    /// It loses something: a row, a column, an index, a table.
    pub danger: bool,
    pub statements: Result<Vec<String>, String>,
}

/// Which change of its place an [`Item`] is, to leave it out.
#[derive(Clone, Copy)]
pub enum Change {
    /// A row of a grid: a table's, a result's, or a column's.
    Row(Pending),
    /// The n-th change held in a list.
    Op(usize),
}

/// What Discard took from one place, for Undo to put back.
#[derive(Clone)]
pub enum Taken {
    Rows(u64, ChangeSet),
    Structure(TakenStructure),
    Tables(Vec<TableOp>),
}

impl Taken {
    pub fn len(&self) -> usize {
        match self {
            Taken::Rows(_, changes) => changes.len(),
            Taken::Structure(taken) => taken.len(),
            Taken::Tables(ops) => ops.len(),
        }
    }
}

/// A table to empty or drop when the toolbar commits.
#[derive(Clone)]
pub struct TableOp {
    pub table: TableInfo,
    pub drop: bool,
    pub statement: String,
}

/// The tables marked, from the sidebar, to empty or drop.
pub struct TableOps {
    dialect: Dialect,
    pub ops: Vec<TableOp>,
}

impl TableOps {
    pub fn new(dialect: Dialect) -> Self {
        Self { dialect, ops: vec![] }
    }

    /// Whether `table` is to be dropped (`Some(true)`) or emptied.
    pub fn pending(&self, table: &TableInfo) -> Option<bool> {
        self.ops.iter().find(|op| &op.table == table).map(|op| op.drop)
    }

    /// Mark a table; marked the same way already, it's unmarked. A drop
    /// takes the place of emptying it.
    pub fn toggle(&mut self, op: TableOp, cx: &mut Context<Self>) {
        match self.ops.iter().position(|o| o.table == op.table) {
            Some(ix) if self.ops[ix].drop == op.drop => {
                self.ops.remove(ix);
            }
            Some(ix) => self.ops[ix] = op,
            None => self.ops.push(op),
        }
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if !self.ops.is_empty() {
            self.ops.clear();
            cx.notify();
        }
    }

    fn items(&self) -> Vec<Item> {
        self.ops
            .iter()
            .enumerate()
            .map(|(ix, op)| Item {
                change: Change::Op(ix),
                word: if op.drop { "drop" } else { "empty" },
                danger: true,
                statements: Ok(vec![op.statement.clone()]),
            })
            .collect()
    }
}

/// A grid's pending row changes as the preview lists them.
fn row_items(changes: Vec<(Pending, Result<Vec<String>, String>)>) -> Vec<Item> {
    changes
        .into_iter()
        .map(|(change, statements)| Item {
            change: Change::Row(change),
            word: kind(change),
            danger: matches!(change, Pending::Delete(_)),
            statements,
        })
        .collect()
}

impl Edits {
    pub fn downgrade(&self) -> WeakEdits {
        match self {
            Edits::Table(tab) => WeakEdits::Table(tab.downgrade()),
            Edits::Query(tab) => WeakEdits::Query(tab.downgrade()),
            Edits::Structure(view) => WeakEdits::Structure(view.downgrade()),
            Edits::Tables(ops) => WeakEdits::Tables(ops.downgrade()),
        }
    }

    /// How many changes wait here.
    pub fn count(&self, cx: &App) -> usize {
        match self {
            Edits::Table(tab) => tab.read(cx).data_changes(cx),
            Edits::Query(tab) => tab.read(cx).data_changes(cx),
            Edits::Structure(view) => view.read(cx).change_count(cx),
            Edits::Tables(ops) => ops.read(cx).ops.len(),
        }
    }

    /// Where the changes are, as the preview heads them.
    pub fn name(&self, cx: &App) -> String {
        match self {
            Edits::Table(tab) => tab.read(cx).table.display_name(),
            Edits::Query(tab) => {
                let tab = tab.read(cx);
                format!("{} (in {})", tab.edited_table().unwrap_or_default(), tab.title)
            }
            Edits::Structure(view) => format!("{} structure", view.read(cx).table().display_name()),
            Edits::Tables(_) => "Tables".to_string(),
        }
    }

    fn icon(&self) -> IconName {
        match self {
            Edits::Table(_) => IconName::Table,
            Edits::Query(_) => IconName::SquareTerminal,
            Edits::Structure(_) => IconName::TableProperties,
            Edits::Tables(_) => IconName::Database,
        }
    }

    /// Rows matched on every column: a query's result is only edited when
    /// it has the primary key.
    fn has_no_key(&self, cx: &App) -> bool {
        match self {
            Edits::Table(tab) => tab.read(cx).has_no_key(),
            _ => false,
        }
    }

    fn dialect(&self, cx: &App) -> Dialect {
        match self {
            Edits::Table(tab) => tab.read(cx).dialect(),
            Edits::Query(tab) => tab.read(cx).dialect(),
            Edits::Structure(view) => view.read(cx).dialect(),
            Edits::Tables(ops) => ops.read(cx).dialect,
        }
    }

    /// Each pending change, with the statements it makes.
    pub fn items(&self, cx: &App) -> Vec<Item> {
        match self {
            Edits::Table(tab) => row_items(tab.read(cx).pending_changes(cx)),
            Edits::Query(tab) => row_items(tab.read(cx).pending_changes(cx)),
            Edits::Structure(view) => view.read(cx).items(cx),
            Edits::Tables(ops) => ops.read(cx).items(),
        }
    }

    /// The statements committing runs, with when they run, or why it can't.
    pub fn batches(&self, cx: &App) -> Result<Vec<Batch>, String> {
        let rows = |statements: Vec<String>| vec![Batch { phase: Phase::Rows, statements, op: None }];
        match self {
            Edits::Table(tab) => tab.read(cx).pending_statements(cx).map(rows),
            Edits::Query(tab) => tab.read(cx).pending_statements(cx).map(rows),
            Edits::Structure(view) => view.read(cx).batches(cx),
            Edits::Tables(ops) => Ok(ops
                .read(cx)
                .ops
                .iter()
                .enumerate()
                .map(|(ix, op)| Batch {
                    phase: if op.drop { Phase::DropTables } else { Phase::Empty },
                    statements: vec![op.statement.clone()],
                    op: Some(ix),
                })
                .collect()),
        }
    }

    /// Whether committing loses more than rows: a table, its rows all at
    /// once, a column, an index, a key, a check or a trigger.
    pub fn drops_something(&self, cx: &App) -> bool {
        match self {
            Edits::Table(_) | Edits::Query(_) => false,
            Edits::Structure(view) => view.read(cx).drops_something(cx),
            Edits::Tables(ops) => !ops.read(cx).ops.is_empty(),
        }
    }

    /// End the cell being typed in, so what's typed counts.
    pub fn finish_edit(&self, cx: &mut App) {
        match self {
            Edits::Table(tab) => tab.update(cx, |tab, cx| tab.finish_edit(cx)),
            Edits::Query(tab) => tab.update(cx, |tab, cx| tab.finish_edit(cx)),
            Edits::Structure(view) => view.update(cx, |view, cx| view.finish_edit(cx)),
            Edits::Tables(_) => {}
        }
    }

    /// Hold the changes as they are while a commit runs them: it clears
    /// them once done, and an edit made meanwhile would go with them.
    pub fn freeze(&self, frozen: bool, cx: &mut App) {
        match self {
            Edits::Table(tab) => tab.update(cx, |tab, cx| tab.freeze(frozen, cx)),
            Edits::Query(tab) => tab.update(cx, |tab, cx| tab.freeze(frozen, cx)),
            Edits::Structure(view) => view.update(cx, |view, cx| view.freeze(frozen, cx)),
            // Tables marked while it runs wait for the next commit.
            Edits::Tables(_) => {}
        }
    }

    /// Committed: drop the changes, and show what they changed as it now is.
    pub fn committed(&self, window: &mut Window, cx: &mut App) {
        match self {
            Edits::Table(tab) => tab.update(cx, |tab, cx| tab.committed(cx)),
            Edits::Query(tab) => tab.update(cx, |tab, cx| tab.committed(window, cx)),
            Edits::Structure(view) => view.update(cx, |view, cx| view.committed(cx)),
            Edits::Tables(ops) => ops.update(cx, |ops, cx| ops.clear(cx)),
        }
    }

    /// Leave one change out of the commit.
    pub fn revert(&self, change: Change, cx: &mut App) {
        match (self, change) {
            (Edits::Table(tab), Change::Row(change)) => tab.update(cx, |tab, cx| tab.revert_change(change, cx)),
            (Edits::Query(tab), Change::Row(change)) => tab.update(cx, |tab, cx| tab.revert_change(change, cx)),
            (Edits::Structure(view), change) => view.update(cx, |view, cx| view.revert(change, cx)),
            (Edits::Tables(ops), Change::Op(ix)) => ops.update(cx, |ops, cx| {
                if ix < ops.ops.len() {
                    ops.ops.remove(ix);
                    cx.notify();
                }
            }),
            _ => {}
        }
    }

    /// Drop the changes, handing them back for Undo.
    pub fn take(&self, cx: &mut App) -> Option<Taken> {
        match self {
            Edits::Table(tab) => tab.update(cx, |tab, cx| tab.take_changes(cx)).map(|(at, c)| Taken::Rows(at, c)),
            Edits::Query(tab) => tab.update(cx, |tab, cx| tab.take_changes(cx)).map(|(at, c)| Taken::Rows(at, c)),
            Edits::Structure(view) => view.update(cx, |view, cx| view.take_changes(cx)).map(Taken::Structure),
            Edits::Tables(ops) => ops.update(cx, |ops, cx| {
                let taken = std::mem::take(&mut ops.ops);
                cx.notify();
                (!taken.is_empty()).then_some(Taken::Tables(taken))
            }),
        }
    }

    /// Put back what [`Self::take`] dropped, unless what they were made on
    /// has moved on.
    pub fn restore(&self, taken: Taken, cx: &mut App) -> bool {
        match (self, taken) {
            (Edits::Table(tab), Taken::Rows(at, changes)) => {
                tab.update(cx, |tab, cx| tab.restore_changes(at, changes, cx))
            }
            (Edits::Query(tab), Taken::Rows(at, changes)) => {
                tab.update(cx, |tab, cx| tab.restore_changes(at, changes, cx))
            }
            (Edits::Structure(view), Taken::Structure(taken)) => {
                view.update(cx, |view, cx| view.restore_changes(taken, cx))
            }
            (Edits::Tables(ops), Taken::Tables(taken)) => ops.update(cx, |ops, cx| {
                for op in taken {
                    if ops.pending(&op.table).is_none() {
                        ops.ops.push(op);
                    }
                }
                cx.notify();
                true
            }),
            _ => false,
        }
    }
}

/// Called by the preview's Commit button.
pub type CommitHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// The list in the Pending Changes dialog.
pub struct ChangesPreview {
    sources: Vec<WeakEdits>,
}

impl ChangesPreview {
    fn sources(&self) -> impl Iterator<Item = Edits> + '_ {
        self.sources.iter().filter_map(WeakEdits::upgrade)
    }

    fn count(&self, cx: &App) -> usize {
        self.sources().map(|source| source.count(cx)).sum()
    }
}

/// Show the changes pending in `sources` (rows, results, structure and
/// tables);
/// Commit closes the dialog and calls `on_commit`.
pub fn open_preview(sources: Vec<Edits>, on_commit: CommitHandler, window: &mut Window, cx: &mut App) {
    for source in &sources {
        source.finish_edit(cx);
    }
    let view = cx.new(|_| ChangesPreview {
        sources: sources.iter().map(Edits::downgrade).collect(),
    });
    window.open_dialog(cx, move |dialog, _, cx| {
        let on_commit = on_commit.clone();
        let none = view.read(cx).count(cx) == 0;
        dialog
            .title("Pending changes")
            .w(px(720.))
            .child(view.clone())
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("changes-close").label("Close").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("changes-commit")
                            .primary()
                            .label("Commit")
                            .disabled(none)
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                on_commit(window, cx);
                            }),
                    ),
            )
    });
}

/// What a change does, in a word.
fn kind(change: Pending) -> &'static str {
    match change {
        Pending::Update(_) => "edit",
        Pending::Delete(_) => "delete",
        Pending::Insert(_) => "new",
    }
}

impl Render for ChangesPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let groups: Vec<_> = self
            .sources()
            .filter_map(|tab| {
                let changes = tab.items(cx);
                (!changes.is_empty()).then(|| (tab.name(cx), tab.has_no_key(cx), tab.dialect(cx), changes, tab.clone()))
            })
            .collect();
        if groups.is_empty() {
            return div()
                .py_6()
                .text_sm()
                .text_center()
                .text_color(cx.theme().muted_foreground)
                .child("No pending changes")
                .into_any_element();
        }
        let theme = cx.theme();
        let (muted, border, mono) = (theme.muted_foreground, theme.border, theme.mono_font_family.clone());
        let (warning, danger, code_bg) = (theme.warning, theme.danger, theme.muted);
        div()
            .id("pending-changes")
            .max_h(px(440.))
            .overflow_y_scroll()
            .child(v_flex().gap_4().children(groups.into_iter().enumerate().map(
                |(group, (name, no_key, dialect, changes, tab))| {
                    let count = changes.len();
                    v_flex()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(Icon::new(tab.icon()).size(px(14.)).flex_shrink_0().text_color(muted))
                                .child(div().font_medium().child(name.clone()))
                                .child(div().text_xs().text_color(muted).child(format!(
                                    "{count} change{}",
                                    if count == 1 { "" } else { "s" }
                                ))),
                        )
                        .when(no_key, |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(warning)
                                    .child("No primary key: rows are matched on every column."),
                            )
                        })
                        .child(
                            v_flex()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(border)
                                .bg(code_bg)
                                .overflow_hidden()
                                .children(changes.into_iter().enumerate().map(|(ix, item)| {
                                    let Item { change, word, danger: loses, statements } = item;
                                    let (text, failed) = match statements {
                                        Ok(statements) => (super::sql_dialog::script(&statements, dialect), false),
                                        Err(err) => (format!("-- {err}"), true),
                                    };
                                    let tab = tab.clone();
                                    h_flex()
                                        .items_start()
                                        .gap_2()
                                        .pl_2()
                                        .pr_1()
                                        .py_1()
                                        .when(ix > 0, |d| d.border_t_1().border_color(border))
                                        .child(
                                            div()
                                                .w(px(44.))
                                                .flex_shrink_0()
                                                .pt(px(3.))
                                                .text_xs()
                                                .text_color(if loses { danger } else { muted })
                                                .child(word),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .pt(px(3.))
                                                .font_family(mono.clone())
                                                .text_xs()
                                                .when(failed, |d| d.text_color(danger))
                                                .child(text.trim_end().to_string()),
                                        )
                                        .child(
                                            Button::new(("leave-out", group * 100_000 + ix))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Undo2)
                                                // Focus starts on Commit.
                                                .tab_stop(false)
                                                .accessibility_label(format!("Revert change {} in {name}", ix + 1))
                                                .tooltip("Revert this change")
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    tab.revert(change, cx);
                                                    cx.notify();
                                                })),
                                        )
                                })),
                        )
                },
            )))
            .into_any_element()
    }
}
