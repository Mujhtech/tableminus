//! Backup and restore: dump tables to an SQL file (through the driver, or
//! the engine's own `pg_dump` / `mysqldump` / `sqlite3` when installed) and
//! run an SQL file against the connection.

use std::{cell::Cell, io::BufWriter, path::PathBuf, rc::Rc, sync::Arc};

use anyhow::{Context as _, Result, bail};
use gpui_kit::{
    component::{
        ActiveTheme as _, FocusableExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use super::toast::{Toast, ToastExt as _};
use tm_core::{ConnectionConfig, Database, Dialect, TableInfo};
use tm_dump::DumpOptions;

use super::{export::dirs_downloads, sql_dialog};

#[derive(Clone, Copy)]
struct Choices {
    structure: bool,
    data: bool,
    drop_first: bool,
    native: bool,
}

/// What the backup dialog starts with: structure and data, through the
/// engine's own tool when there is one and the whole database is reached
/// directly.
fn default_choices(config: &ConnectionConfig, tables: &[TableInfo]) -> (Choices, Option<PathBuf>) {
    let native = tm_dump::native_tool(config.driver).filter(|_| tables.len() > 1 && config.ssh.is_none());
    let choices = Choices { structure: true, data: true, drop_first: false, native: native.is_some() };
    (choices, native)
}

/// Back `tables` up to `path` as the dialog would by default, without it
/// or the file prompt (debug scripts).
pub fn backup_to(
    config: ConnectionConfig,
    db: Arc<dyn Database>,
    tables: Vec<TableInfo>,
    path: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    let (choices, native) = default_choices(&config, &tables);
    save_to(config, db, tables, choices, native, path, window, cx);
}

/// The backup dialog for `tables` (every table when the whole database).
pub fn open_backup(
    config: ConnectionConfig,
    db: Arc<dyn Database>,
    tables: Vec<TableInfo>,
    window: &mut Window,
    cx: &mut App,
) {
    if let Err(err) = tm_dump::can_dump(db.dialect()) {
        window.push_toast(Toast::warning(format!("{err}")), cx);
        return;
    }
    let whole_database = tables.len() > 1;
    let (choices, native) = default_choices(&config, &tables);
    let choices = Rc::new(Cell::new(choices));
    let title = if whole_database {
        format!("Back up {}", if config.current_database().is_empty() { &config.name } else { config.current_database() })
    } else {
        format!("Back up {}", tables.first().map(|t| t.display_name()).unwrap_or_default())
    };
    window.open_dialog(cx, move |dialog, _, cx| {
        let c = choices.get();
        let toggle = |id: &'static str, label: &'static str, on: bool, set: fn(&mut Choices, bool)| {
            let choices = choices.clone();
            Checkbox::new(id).focus_ring(false).label(label).checked(on).on_click(move |value: &bool, window, _| {
                let mut c = choices.get();
                set(&mut c, *value);
                choices.set(c);
                window.refresh();
            })
        };
        let (config, db, tables, native) = (config.clone(), db.clone(), tables.clone(), native.clone());
        let choices_now = choices.clone();
        dialog
            .title(title.clone())
            .w(px(440.))
            .child(
                v_flex()
                    .gap_2()
                    .when_some(native.clone(), |d, tool| {
                        let name = tool.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        d.child(toggle("native", "Use the engine's own dump tool", c.native, |c, v| c.native = v))
                            .child(
                                div()
                                    .pl_6()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{name}: every object type, faster on big databases")),
                            )
                    })
                    .when(!c.native, |d| {
                        d.child(toggle("structure", "Structure (CREATE statements)", c.structure, |c, v| c.structure = v))
                            .child(toggle("data", "Data (INSERT statements)", c.data, |c, v| c.data = v))
                            .child(toggle("drop", "DROP each table before creating it", c.drop_first, |c, v| c.drop_first = v))
                    }),
            )
            .footer(
                h_flex().gap_2().justify_end().child(Button::new("backup-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx))).child(Button::new("backup-save").primary().label("Save…").on_click(
                    move |_, window, cx| {
                        window.close_dialog(cx);
                        save(config.clone(), db.clone(), tables.clone(), choices_now.get(), native.clone(), window, cx);
                    },
                )),
            )
    });
}

fn save(
    config: ConnectionConfig,
    db: Arc<dyn Database>,
    tables: Vec<TableInfo>,
    choices: Choices,
    native: Option<PathBuf>,
    window: &mut Window,
    cx: &mut App,
) {
    let base = if tables.len() == 1 {
        tables[0].name.clone()
    } else if config.current_database().is_empty() {
        config.name.clone()
    } else {
        config.current_database().to_string()
    };
    let path = cx.prompt_for_new_path(&dirs_downloads(), Some(&format!("{base}.sql")));
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = path.await else {
                return;
            };
            cx.update(|window, cx| save_to(config, db, tables, choices, native, path, window, cx)).ok();
        })
        .detach();
}

/// The file's name: its folder is where it was just chosen.
fn file_name(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

#[allow(clippy::too_many_arguments)]
fn save_to(
    config: ConnectionConfig,
    db: Arc<dyn Database>,
    tables: Vec<TableInfo>,
    choices: Choices,
    native: Option<PathBuf>,
    path: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            cx.update(|window, cx| window.push_toast(Toast::info(format!("Backing up to {}…", file_name(&path))), cx))
                .ok();
            let task = cx.background_spawn({
                let path = path.clone();
                async move {
                    match native.filter(|_| choices.native) {
                        Some(tool) => run_native(&config, &tool, &path).map(|()| "Backup saved".to_string()),
                        None => dump(db.as_ref(), &tables, choices, &path),
                    }
                }
            });
            let result = task.await;
            cx.update(|window, cx| {
                let note = match result {
                    Ok(message) => Toast::success(format!("{message} to {}", file_name(&path))),
                    Err(err) => Toast::error(format!("Backup failed: {}", super::error_text(&err))),
                };
                window.push_toast(note, cx);
            })
            .ok();
        })
        .detach();
}

fn dump(db: &dyn Database, tables: &[TableInfo], choices: Choices, path: &std::path::Path) -> Result<String> {
    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut out = BufWriter::new(file);
    let options = DumpOptions {
        structure: choices.structure,
        data: choices.data,
        drop_first: choices.drop_first,
    };
    let summary = tm_dump::dump(db, tables, options, &mut out, |_| {})?;
    Ok(format!("Backed up {} tables, {} rows", summary.tables.max(tables.len()), summary.rows))
}

fn run_native(config: &ConnectionConfig, tool: &std::path::Path, path: &std::path::Path) -> Result<()> {
    let output = tm_dump::native_dump(config, tool, path)?.output().context("starting the dump tool")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// Pick an SQL file and run it against the connection, after a review.
pub fn open_restore(
    db: Arc<dyn Database>,
    guarded: bool,
    on_done: Rc<dyn Fn(&mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Restore".into()),
    });
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            cx.update(|window, cx| restore_file(db, guarded, on_done, path, window, cx)).ok();
        })
        .detach();
}

/// Read the SQL file at `path` and offer to run it.
pub fn restore_file(
    db: Arc<dyn Database>,
    guarded: bool,
    on_done: Rc<dyn Fn(&mut Window, &mut App)>,
    path: PathBuf,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            let text = cx
                .background_spawn({
                    let path = path.clone();
                    async move { std::fs::read_to_string(&path) }
                })
                .await;
            cx.update(|window, cx| match text {
                Ok(sql) => confirm_restore(db, sql, path, guarded, on_done, window, cx),
                Err(err) => window.push_toast(Toast::error(format!("Could not read the file: {err}")), cx),
            })
            .ok();
        })
        .detach();
}

fn confirm_restore(
    db: Arc<dyn Database>,
    sql: String,
    path: PathBuf,
    guarded: bool,
    on_done: Rc<dyn Fn(&mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let dialect = db.dialect();
    // One transaction where DDL rolls back with the rest.
    let transaction = matches!(dialect, Dialect::Postgres | Dialect::Sqlite | Dialect::DuckDb | Dialect::SqlServer);
    // What will run, as `tm_dump::restore` splits it.
    let statements = tm_dump::restore_statements(&sql, dialect, transaction);
    if statements.is_empty() {
        window.push_toast(Toast::warning("The file has no statements"), cx);
        return;
    }
    let note = if transaction {
        "Runs in one transaction: if a statement fails, nothing is changed."
    } else {
        "Runs one statement at a time and stops at the first error; earlier statements stay applied."
    };
    let n = statements.len();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    sql_dialog::confirm(
        window,
        cx,
        format!("Run {n} statements from {name}?"),
        Some(note.into()),
        &statements,
        dialect,
        "Restore",
        guarded,
        move |window, cx| {
            let db = db.clone();
            let sql = sql.clone();
            let on_done = on_done.clone();
            let name = name.clone();
            window.push_toast(Toast::info(format!("Restoring {n} statements…")), cx);
            let task = cx.background_spawn(async move { tm_dump::restore(db.as_ref(), &sql, transaction, |_, _| {}) });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    cx.update(|window, cx| {
                        match result {
                            Ok(_) => window.push_toast(Toast::success(format!("Restored {name}")), cx),
                            Err(err) => {
                                window.push_toast(Toast::error(format!("Restore failed: {}", super::error_text(&err))), cx)
                            }
                        }
                        on_done(window, cx);
                    })
                    .ok();
                })
                .detach();
        },
    );
}
