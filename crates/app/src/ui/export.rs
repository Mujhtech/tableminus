//! Copy rows to the clipboard or save them to a file, in any export format:
//! the rows on screen, or every row of the table, read page by page.

use std::{cell::Cell, path::PathBuf, rc::Rc, sync::Arc};

use anyhow::Result;
use gpui_kit::{
    component::{
        ActiveTheme as _, FocusableExt as _, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{Database, Dialect, TableInfo, Value};
use tm_export::{Format, Options, SqlTarget};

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
    pub fn render(&self, format: Format) -> String {
        render(self, &self.columns, &self.rows, format)
    }
}

fn render(source: &ExportSource, columns: &[String], rows: &[Vec<Value>], format: Format) -> String {
    let options = Options {
        include_header: true,
        sql: source.table.as_ref().map(|table| SqlTarget {
            dialect: source.dialect,
            table,
        }),
    };
    tm_export::export(format, columns, rows, &options)
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

pub fn copy(source: &ExportSource, format: Format, window: &mut Window, cx: &mut App) {
    // A TSV copy without a header pastes straight into a spreadsheet's cells.
    let text = if format == Format::Tsv {
        tm_export::export(format, &source.columns, &source.rows, &Options {
            include_header: false,
            sql: None,
        })
    } else {
        source.render(format)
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
    let task = cx.background_spawn(async move { whole.fetch() });
    window
        .spawn(cx, async move |cx| {
            let result = task.await;
            cx.update(|window, cx| match result {
                Ok((columns, rows)) => {
                    let text = render(&source, &columns, &rows, format);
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
    window
        .spawn(cx, async move |cx| {
            let whole = source.whole.clone().filter(|_| all);
            let page = (!all).then(|| (source.render(format), source.rows.len()));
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
                    (render(&render_source, &columns, &rows, format), rows.len(), path)
                }
                (Ok((None, path)), Some((text, rows))) => (text, rows, path),
                (Ok((None, path)), None) => (render_source.render(format), render_source.rows.len(), path),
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

/// A dialog listing every format, each with Copy and Save buttons.
pub fn open_dialog(source: ExportSource, window: &mut Window, cx: &mut App) {
    let source = Rc::new(source);
    let all = Rc::new(Cell::new(false));
    window.open_dialog(cx, move |dialog, _, cx| {
        let rows = source.rows.len();
        let whole_total = source.whole.as_ref().map(|w| w.total);
        let everything = all.get();
        let list = Format::ALL.into_iter().map(|format| {
            let copy_source = source.clone();
            let save_source = source.clone();
            h_flex()
                .py_1()
                .gap_2()
                .child(div().flex_1().child(format.label()))
                .child(
                    Button::new(SharedString::from(format!("copy-{}", format.extension())))
                        .small()
                        .ghost()
                        .label("Copy")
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
        dialog.title(title).w(px(400.)).child(
            v_flex()
                .gap_1()
                .map(|d| match whole_total {
                    Some(total) => {
                        let all = all.clone();
                        let label = match total {
                            Some(total) => format!("Every row of the table ({total}), not just this page"),
                            None => "Every row of the table, not just this page".to_string(),
                        };
                        d.child(Checkbox::new("export-all").focus_ring(false).label(label).checked(everything).on_click(
                            move |on: &bool, window, _| {
                                all.set(*on);
                                window.refresh();
                            },
                        ))
                    }
                    None => d.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Exports the rows loaded in the grid."),
                    ),
                })
                .children(list),
        )
    });
}
