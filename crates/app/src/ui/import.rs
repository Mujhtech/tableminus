//! Import a CSV or JSON file into a table: pick the file, match its columns
//! (a JSON file's keys) to the table's, review, insert.

use std::{path::PathBuf, rc::Rc, sync::Arc};

use gpui_kit::{
    component::{
        ActiveTheme as _, FocusableExt as _, IndexPath, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        searchable_list::SearchableVec,
        select::{Select, SelectState},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{ColumnInfo, Database, TableInfo};
use tm_import::{Csv, Plan, ReadOptions};

use super::sql_dialog;

pub type Done = Rc<dyn Fn(&mut Window, &mut App)>;

type ColumnSelect = SelectState<SearchableVec<SharedString>>;
const SKIP: &str = "(skip)";

/// Ask for a CSV or JSON file, then show the import dialog for it.
pub fn open(
    db: Arc<dyn Database>,
    table: TableInfo,
    columns: Vec<ColumnInfo>,
    confirm: bool,
    on_done: Done,
    window: &mut Window,
    cx: &mut App,
) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Import".into()),
    });
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            cx.update(|window, cx| open_file(db, table, columns, path, confirm, on_done, window, cx)).ok();
        })
        .detach();
}

/// The import dialog for the CSV or JSON file at `path`.
#[allow(clippy::too_many_arguments)]
pub fn open_file(
    db: Arc<dyn Database>,
    table: TableInfo,
    columns: Vec<ColumnInfo>,
    path: PathBuf,
    confirm: bool,
    on_done: Done,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            let read = cx
                .background_spawn({
                    let path = path.clone();
                    async move { std::fs::read(&path) }
                })
                .await;
            cx.update(|window, cx| match read {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).into_owned();
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let json = tm_import::looks_like_json(&name, &text);
                    let view =
                        cx.new(|cx| ImportView::new(db, table, columns, path, text, json, confirm, on_done, window, cx));
                    let title = if json { "Import JSON" } else { "Import CSV" };
                    window.open_dialog(cx, move |dialog, _, _| {
                        // Enter imports, as the Import button does.
                        let on_enter = view.clone();
                        dialog.title(title).w(px(560.)).child(view.clone()).on_ok(move |_, window, cx| {
                            on_enter.update(cx, |this, cx| this.import(window, cx));
                            false
                        })
                    });
                }
                Err(err) => window.push_toast(Toast::error(format!("Could not read the file: {err}")), cx),
            })
            .ok();
        })
        .detach();
}

struct ImportView {
    db: Arc<dyn Database>,
    table: TableInfo,
    columns: Vec<ColumnInfo>,
    path: PathBuf,
    text: String,
    /// JSON (or NDJSON), not CSV.
    json: bool,
    csv: Result<Csv, String>,
    has_header: bool,
    empty_as_null: bool,
    /// One per CSV column: the table column it goes to.
    selects: Vec<Entity<ColumnSelect>>,
    confirm: bool,
    running: bool,
    on_done: Done,
}

impl ImportView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        db: Arc<dyn Database>,
        table: TableInfo,
        columns: Vec<ColumnInfo>,
        path: PathBuf,
        text: String,
        json: bool,
        confirm: bool,
        on_done: Done,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            db,
            table,
            columns,
            path,
            text,
            json,
            csv: Err(String::new()),
            has_header: true,
            empty_as_null: true,
            selects: vec![],
            confirm,
            running: false,
            on_done,
        };
        this.parse(window, cx);
        this
    }

    /// Read the text again (the header setting changed) and match columns.
    fn parse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options = ReadOptions {
            delimiter: None,
            has_header: self.has_header,
        };
        let read = if self.json { tm_import::parse_json(&self.text) } else { tm_import::parse(&self.text, options) };
        self.csv = read.map_err(|e| super::error_text(&e));
        self.selects.clear();
        let Ok(csv) = &self.csv else {
            return;
        };
        // A JSON file's keys are its header.
        let mapping = tm_import::auto_map(csv, &self.columns, self.has_header || self.json);
        let mut labels: Vec<SharedString> = vec![SKIP.into()];
        labels.extend(self.columns.iter().map(|c| SharedString::from(c.name.clone())));
        for target in mapping {
            let selected = target.map(|ix| ix + 1).unwrap_or(0);
            let labels = labels.clone();
            self.selects.push(cx.new(|cx| {
                SelectState::new(SearchableVec::new(labels), Some(IndexPath::default().row(selected)), window, cx)
                    .searchable(true)
            }));
        }
        cx.notify();
    }

    fn mapping(&self, cx: &App) -> Vec<Option<usize>> {
        self.selects
            .iter()
            .map(|select| {
                let label = select.read(cx).selected_value()?.clone();
                self.columns.iter().position(|c| c.name == label.as_ref())
            })
            .collect()
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(csv) = &self.csv else {
            return;
        };
        let mapping = self.mapping(cx);
        let plan = Plan {
            dialect: self.db.dialect(),
            table: &self.table,
            columns: &self.columns,
            mapping: &mapping,
            // JSON says what's null; "" stays text.
            empty_as_null: self.empty_as_null && !self.json,
        };
        let statements = match tm_import::statements(csv, &plan) {
            Ok(statements) => statements,
            Err(err) => {
                window.push_toast(Toast::error(format!("{}", super::error_text(&err))), cx);
                return;
            }
        };
        let rows = csv.rows.len();
        if !self.confirm {
            self.run(statements, rows, window, cx);
            return;
        }
        let weak = cx.entity().downgrade();
        let to_run = statements.clone();
        sql_dialog::confirm(
            window,
            cx,
            format!("Insert {rows} rows into {}?", self.table.display_name()),
            None,
            &statements,
            self.db.dialect(),
            "Import",
            false,
            move |window, cx| {
                let statements = to_run.clone();
                weak.update(cx, |this, cx| this.run(statements, rows, window, cx)).ok();
            },
        );
    }

    fn run(&mut self, statements: Vec<String>, rows: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.running = true;
        cx.notify();
        let db = self.db.clone();
        let task = cx.background_spawn(async move { db.execute_in_transaction(&statements) });
        let on_done = self.on_done.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = false;
                match result {
                    Ok(_) => {
                        window.close_dialog(cx);
                        window.push_toast(Toast::success(format!("Imported {rows} rows")), cx);
                        on_done(window, cx);
                    }
                    Err(err) => window.push_toast(Toast::error(format!("Import failed: {}", super::error_text(&err))), cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for ImportView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let summary = match &self.csv {
            Ok(csv) => format!("{name} · {} rows · {} columns", csv.rows.len(), csv.headers.len()),
            Err(err) => format!("{name}: {err}"),
        };
        let headers: Vec<String> = self.csv.as_ref().map(|c| c.headers.clone()).unwrap_or_default();
        let samples: Vec<String> = self
            .csv
            .as_ref()
            .ok()
            .and_then(|c| {
                let row = c.rows.first()?;
                let sample = |(ix, s): (usize, &String)| if c.is_null(0, ix) { "NULL".into() } else { s.clone() };
                Some(row.iter().enumerate().map(sample).collect())
            })
            .unwrap_or_default();
        let muted = cx.theme().muted_foreground;
        let source = if self.json { "JSON key (first row)" } else { "CSV column (first row)" };
        v_flex()
            .gap_2()
            .child(div().text_sm().child(summary))
            .when(self.json, |this| {
                this.child(div().text_xs().text_color(muted).child(
                    "Each object is a row and its keys are columns. null and missing keys are NULL; nested objects \
                     and arrays go in as JSON text.",
                ))
            })
            .when(!self.json, |this| {
                this.child(
                    h_flex()
                        .gap_4()
                        .child(
                            Checkbox::new("has-header").focus_ring(false)
                                .label("First row is a header")
                                .checked(self.has_header)
                                .on_click(cx.listener(|this, on: &bool, window, cx| {
                                    this.has_header = *on;
                                    this.parse(window, cx);
                                })),
                        )
                        .child(
                            Checkbox::new("empty-null").focus_ring(false)
                                .label("Empty fields are NULL")
                                .checked(self.empty_as_null)
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    this.empty_as_null = *on;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(div().w(px(200.)).child(source))
                    .child("Table column"),
            )
            .child(
                v_flex()
                    .id("import-mapping")
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .gap_1()
                    .children(self.selects.iter().enumerate().map(|(ix, select)| {
                        let sample = samples.get(ix).cloned().unwrap_or_default();
                        h_flex()
                            .gap_2()
                            .child(
                                v_flex()
                                    .w(px(192.))
                                    .overflow_hidden()
                                    .child(div().text_sm().child(headers.get(ix).cloned().unwrap_or_default()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .child(sample),
                                    ),
                            )
                            .child(div().flex_1().child(Select::new(select).small()))
                    })),
            )
            .child(
                h_flex()
                    .mt_2()
                    .justify_end()
                    .gap_2()
                    .when(!self.db.edits_are_atomic(), |d| {
                        d.child(
                            div()
                                .flex_1()
                                .text_xs()
                                .text_color(cx.theme().warning)
                                .child("Rows are inserted in batches, not in one transaction."),
                        )
                    })
                    .child(Button::new("import-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("import-run")
                            .primary()
                            .label("Import")
                            .loading(self.running)
                            .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
                    ),
            )
    }
}
