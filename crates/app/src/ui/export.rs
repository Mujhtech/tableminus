//! Copy rows to the clipboard or save them to a file, in any export format:
//! the rows on screen, or every row of the table, read page by page; or
//! several tables at once, a file each, into a folder.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use anyhow::Result;
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, FocusableExt as _, Icon, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{Database, Dialect, TableInfo, Value};
use tm_export::{CsvStyle, Format, Options, Quoting, SqlTarget};
use tm_store::{CsvQuoting, DecimalMark};

use crate::state::AppState;

/// Rows read per request when exporting a whole table.
const EXPORT_PAGE: usize = 5000;

/// A table to read in full, with the tab's filter and order.
#[derive(Clone)]
pub struct WholeTable {
    pub db: Arc<dyn Database>,
    pub table: TableInfo,
    pub filter: Option<String>,
    pub order: Option<(String, bool)>,
    pub total: Option<u64>,
}

impl WholeTable {
    /// Every matching row. Blocking; call from a background task.
    fn fetch(&self) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let order = self.order.as_ref().map(|(c, asc)| (c.as_str(), *asc));
        let mut rows = Vec::new();
        loop {
            let page = self.db.page(&self.table, self.filter.as_deref(), order, EXPORT_PAGE, rows.len())?;
            let done = page.rows.len() < EXPORT_PAGE;
            rows.extend(page.rows);
            if done {
                return Ok((page.columns, rows));
            }
        }
    }
}

/// Rows to export, with what `INSERT` statements need to name the table.
pub struct ExportSource {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub table: Option<TableInfo>,
    pub dialect: Dialect,
    /// File name without extension.
    pub name: String,
    /// Set for a table tab: the whole table can be exported, not just the page.
    pub whole: Option<WholeTable>,
}

impl ExportSource {
    pub fn render(&self, format: Format, csv: CsvStyle) -> String {
        render(self, &self.columns, &self.rows, format, csv)
    }
}

fn render(source: &ExportSource, columns: &[String], rows: &[Vec<Value>], format: Format, csv: CsvStyle) -> String {
    let options = Options {
        include_header: true,
        sql: source.table.as_ref().map(|table| SqlTarget {
            dialect: source.dialect,
            table,
        }),
        csv,
    };
    tm_export::export(format, columns, rows, &options)
}

/// CSV as Preferences → Table spell it.
pub fn csv_style(cx: &App) -> CsvStyle {
    let csv = AppState::settings(cx).csv;
    CsvStyle {
        delimiter: csv.delimiter.char(),
        quoting: match csv.quoting {
            CsvQuoting::IfNeeded => Quoting::IfNeeded,
            CsvQuoting::Text => Quoting::Text,
            CsvQuoting::All => Quoting::All,
        },
        line_break: csv.line_break.text(),
        decimal_comma: csv.decimal == DecimalMark::Comma,
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

pub fn copy(source: &ExportSource, format: Format, window: &mut Window, cx: &mut App) {
    // A TSV copy without a header pastes straight into a spreadsheet's cells.
    let text = if format == Format::Tsv {
        tm_export::export(format, &source.columns, &source.rows, &Options {
            include_header: false,
            ..Options::default()
        })
    } else {
        source.render(format, csv_style(cx))
    };
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    let rows = source.rows.len();
    window.push_toast(
        Toast::success(format!("Copied {rows} row{} as {}", plural(rows), format.label())),
        cx,
    );
}

/// Read every row of the table in the background, then copy them.
fn copy_all(source: Rc<ExportSource>, format: Format, window: &mut Window, cx: &mut App) {
    let Some(whole) = source.whole.clone() else {
        return copy(&source, format, window, cx);
    };
    window.push_toast(Toast::info(format!("Reading {}…", whole.table.display_name())), cx);
    let csv = csv_style(cx);
    let task = cx.background_spawn(async move { whole.fetch() });
    window
        .spawn(cx, async move |cx| {
            let result = task.await;
            cx.update(|window, cx| match result {
                Ok((columns, rows)) => {
                    let text = render(&source, &columns, &rows, format, csv);
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    window.push_toast(
                        Toast::success(format!("Copied {} row{} as {}", rows.len(), plural(rows.len()), format.label())),
                        cx,
                    );
                }
                Err(err) => window.push_toast(Toast::error(format!("Export failed: {}", super::error_text(&err))), cx),
            })
            .ok();
        })
        .detach();
}

pub fn save(source: Rc<ExportSource>, format: Format, all: bool, window: &mut Window, cx: &mut App) {
    let directory = dirs_downloads();
    let suggested = format!("{}.{}", source.name, format.extension());
    let path = cx.prompt_for_new_path(&directory, Some(&suggested));
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = path.await else {
                return;
            };
            cx.update(|window, cx| save_to(source, format, all, path, window, cx)).ok();
        })
        .detach();
}

/// Write the rows (`all`: every row of the table) to `path`, then say so.
pub fn save_to(source: Rc<ExportSource>, format: Format, all: bool, path: PathBuf, window: &mut Window, cx: &mut App) {
    let csv = csv_style(cx);
    window
        .spawn(cx, async move |cx| {
            let whole = source.whole.clone().filter(|_| all);
            let page = (!all).then(|| (source.render(format, csv), source.rows.len()));
            let render_source = source.clone();
            // Whole tables are read and rendered off the main thread.
            let fetched = cx
                .background_spawn(async move {
                    match whole {
                        Some(whole) => whole.fetch().map(|(columns, rows)| (Some((columns, rows)), path)),
                        None => Ok((None, path)),
                    }
                })
                .await;
            let (text, rows, path) = match (fetched, page) {
                (Ok((Some((columns, rows)), path)), _) => {
                    (render(&render_source, &columns, &rows, format, csv), rows.len(), path)
                }
                (Ok((None, path)), Some((text, rows))) => (text, rows, path),
                (Ok((None, path)), None) => (render_source.render(format, csv), render_source.rows.len(), path),
                (Err(err), _) => {
                    cx.update(|window, cx| {
                        window.push_toast(Toast::error(format!("Export failed: {}", super::error_text(&err))), cx)
                    })
                    .ok();
                    return;
                }
            };
            let result = cx
                .background_spawn({
                    let path = path.clone();
                    async move { std::fs::write(&path, text) }
                })
                .await;
            cx.update(|window, cx| {
                let note = match result {
                    // The file's name: its folder is where it was just chosen.
                    Ok(()) => Toast::success(format!(
                        "Exported {rows} row{} to {}",
                        plural(rows),
                        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
                    )),
                    Err(err) => Toast::error(format!("Export failed: {err}")),
                };
                window.push_toast(note, cx);
            })
            .ok();
        })
        .detach();
}

pub fn dirs_downloads() -> PathBuf {
    std::env::var("HOME")
        .map(|home| PathBuf::from(home).join("Downloads"))
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Where `.sql` files are suggested to go.
pub fn dirs_documents() -> PathBuf {
    std::env::var("HOME")
        .map(|home| PathBuf::from(home).join("Documents"))
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// What each format is for, under its name.
fn format_about(format: Format) -> (IconName, &'static str) {
    match format {
        Format::Csv => (IconName::FileSpreadsheet, "Comma-separated, for spreadsheets and imports"),
        Format::Tsv => (IconName::Sheet, "Tab-separated: pastes into a spreadsheet as cells"),
        Format::Json => (IconName::Braces, "An array of objects, one per row"),
        Format::SqlInsert => (IconName::FileCode, "INSERT statements, to load the rows elsewhere"),
        Format::Markdown => (IconName::Hash, "A table for docs, issues and pull requests"),
    }
}

/// A dialog listing every format, each with Copy and Save buttons.
pub fn open_dialog(source: ExportSource, window: &mut Window, cx: &mut App) {
    let source = Rc::new(source);
    let all = Rc::new(Cell::new(false));
    // Focus starts on the dialog, not ringed on its first Copy button; Tab
    // still reaches every button.
    let body = cx.focus_handle();
    let focus = body.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let rows = source.rows.len();
        let whole_total = source.whole.as_ref().map(|w| w.total);
        let everything = all.get();
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let list = Format::ALL.into_iter().enumerate().map(|(ix, format)| {
            let copy_source = source.clone();
            let save_source = source.clone();
            let (icon, about) = format_about(format);
            h_flex()
                .px_3()
                .py_2()
                .gap_3()
                .when(ix > 0, |this| this.border_t_1().border_color(border))
                .child(Icon::new(icon).text_color(muted))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().child(format.label()))
                        .child(div().text_xs().text_color(muted).child(about)),
                )
                .child(
                    Button::new(SharedString::from(format!("copy-{}", format.extension())))
                        .small()
                        .ghost()
                        .icon(IconName::Copy)
                        .tooltip(format!("Copy as {}", format.label()))
                        .on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            if everything {
                                copy_all(copy_source.clone(), format, window, cx);
                            } else {
                                copy(&copy_source, format, window, cx);
                            }
                        }),
                )
                .child(
                    Button::new(SharedString::from(format!("save-{}", format.extension())))
                        .small()
                        .outline()
                        .label("Save…")
                        .on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            save(save_source.clone(), format, everything, window, cx);
                        }),
                )
        });
        let title = if everything {
            match whole_total.flatten() {
                Some(total) => format!("Export {total} row{}", plural(total as usize)),
                None => "Export every row".to_string(),
            }
        } else {
            format!("Export {rows} row{}", plural(rows))
        };
        // Which rows: this page, or the whole table read page by page.
        let scope = match whole_total {
            Some(total) => {
                let all = all.clone();
                let whole = match total {
                    Some(total) => format!("Whole table ({total})"),
                    None => "Whole table".to_string(),
                };
                TabBar::new("export-scope")
                    .segmented()
                    .small()
                    .child(Tab::new().label(format!("This page ({rows})")))
                    .child(Tab::new().label(whole))
                    .selected_index(usize::from(everything))
                    .on_click(move |ix: &usize, window, _| {
                        all.set(*ix == 1);
                        window.refresh();
                    })
                    .into_any_element()
            }
            None => div().text_xs().text_color(muted).child("The rows loaded in the grid.").into_any_element(),
        };
        dialog.title(title).w(px(460.)).child(
            v_flex()
                .track_focus(&body)
                .gap_3()
                .child(scope)
                .child(
                    v_flex()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(border)
                        .bg(theme.foreground.opacity(0.025))
                        .children(list),
                ),
        )
    });
    focus.focus(window, cx);
}

/// A dialog to export several tables, each to its own file in a folder:
/// the tables checked (`checked` at first), in one format.
pub fn open_tables_dialog(
    db: Arc<dyn Database>,
    tables: Vec<TableInfo>,
    checked: BTreeSet<usize>,
    window: &mut Window,
    cx: &mut App,
) {
    let checked = Rc::new(RefCell::new(checked));
    let format = Rc::new(Cell::new(0usize));
    let tables = Rc::new(tables);
    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let count = checked.borrow().len();
        let all = count == tables.len();
        let list = tables.iter().enumerate().map(|(ix, table)| {
            let checked = checked.clone();
            let on = checked.borrow().contains(&ix);
            div().px_3().py_1().child(
                Checkbox::new(("export-table", ix))
                    .focus_ring(false)
                    .label(table.display_name())
                    .checked(on)
                    .on_click(move |value: &bool, window, _| {
                        if *value {
                            checked.borrow_mut().insert(ix);
                        } else {
                            checked.borrow_mut().remove(&ix);
                        }
                        window.refresh();
                    }),
            )
        });
        let toggle_all = {
            let (checked, count) = (checked.clone(), tables.len());
            Checkbox::new("export-all").focus_ring(false).label("All tables").checked(all).on_click(
                move |value: &bool, window, _| {
                    *checked.borrow_mut() = if *value { (0..count).collect() } else { BTreeSet::new() };
                    window.refresh();
                },
            )
        };
        let formats = {
            let format = format.clone();
            TabBar::new("export-format")
                .segmented()
                .small()
                .children(Format::ALL.into_iter().map(|f| Tab::new().label(f.label())))
                .selected_index(format.get())
                .on_click(move |ix: &usize, window, _| {
                    format.set(*ix);
                    window.refresh();
                })
        };
        let start = {
            let (db, tables, checked, format) = (db.clone(), tables.clone(), checked.clone(), format.clone());
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let chosen: Vec<TableInfo> = checked.borrow().iter().map(|&ix| tables[ix].clone()).collect();
                window.close_dialog(cx);
                save_tables(db.clone(), chosen, Format::ALL[format.get()], window, cx);
            }
        };
        let label = match count {
            1 => "Export 1 Table…".to_string(),
            n => format!("Export {n} Tables…"),
        };
        dialog
            .title("Export Tables")
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(formats)
                    .child(div().text_xs().text_color(muted).child("Every row of each table, a file each, into a folder."))
                    .child(toggle_all)
                    .child(
                        v_flex()
                            .id("export-tables")
                            .max_h(px(260.))
                            .overflow_y_scroll()
                            .py_1()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(border)
                            .bg(theme.foreground.opacity(0.025))
                            .children(list),
                    ),
            )
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("export-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("export-start").primary().label(label).disabled(count == 0).on_click(start)),
            )
    });
}

/// A file name for `table`: its name, with any schema, and nothing a path
/// would read as a folder.
fn file_name(table: &TableInfo, format: Format) -> String {
    let name: String = table.display_name().chars().map(|c| if matches!(c, '/' | '\\' | ':') { '_' } else { c }).collect();
    format!("{name}.{}", format.extension())
}

/// Ask for a folder, then write each table's rows into it, a file each.
fn save_tables(db: Arc<dyn Database>, tables: Vec<TableInfo>, format: Format, window: &mut Window, cx: &mut App) {
    let folder = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Export Here".into()),
    });
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(paths))) = folder.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            cx.update(|window, cx| export_tables_to(db, tables, format, folder, window, cx)).ok();
        })
        .detach();
}

/// Write each table's rows to `folder`, then say how it went.
pub fn export_tables_to(
    db: Arc<dyn Database>,
    tables: Vec<TableInfo>,
    format: Format,
    folder: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    let n = tables.len();
    window.push_toast(Toast::info(format!("Exporting {n} table{}…", plural(n))), cx);
    let csv = csv_style(cx);
    let task =
        cx.background_spawn(async move { write_tables(db, &tables, format, csv, &folder).map(|rows| (rows, folder)) });
    window
        .spawn(cx, async move |cx| {
            let result = task.await;
            cx.update(|window, cx| {
                let note = match result {
                    Ok((rows, folder)) => Toast::success(format!(
                        "Exported {n} table{} ({rows} row{}) to {}",
                        plural(n),
                        plural(rows),
                        folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                    )),
                    Err(err) => Toast::error(format!("Export failed: {}", super::error_text(&err))),
                };
                window.push_toast(note, cx);
            })
            .ok();
        })
        .detach();
}

/// Every row of each table, rendered and written. Blocking. The rows
/// written, or the first table that failed.
fn write_tables(
    db: Arc<dyn Database>,
    tables: &[TableInfo],
    format: Format,
    csv: CsvStyle,
    folder: &Path,
) -> Result<usize> {
    use anyhow::Context as _;
    let dialect = db.dialect();
    let mut written = 0;
    for table in tables {
        let whole = WholeTable { db: db.clone(), table: table.clone(), filter: None, order: None, total: None };
        let (columns, rows) = whole.fetch().with_context(|| format!("reading {}", table.display_name()))?;
        let options = Options { include_header: true, sql: Some(SqlTarget { dialect, table }), csv };
        let text = tm_export::export(format, &columns, &rows, &options);
        let path = folder.join(file_name(table, format));
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        written += rows.len();
    }
    Ok(written)
}
