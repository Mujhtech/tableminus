//! Show statements for review before they run, and run a batch of them.

use std::rc::Rc;

use anyhow::{Context as _, Result};
use gpui_kit::{
    component::{ActiveTheme as _, WindowExt as _, button::ButtonVariant, v_flex},
    *,
};
use tm_core::{Database, Dialect};

/// Lines of SQL a review shows before eliding the rest.
const PREVIEW_LINES: usize = 400;

/// Bytes of one line a review shows: a file loaded into a cell is a line
/// of hex, megabytes long.
const PREVIEW_LINE: usize = 2000;

/// The statements as a script, cut short when very long.
pub fn script(statements: &[String], dialect: Dialect) -> String {
    let end = match dialect {
        Dialect::Redis => "",
        Dialect::SqlServer => "\nGO",
        _ => ";",
    };
    let mut text: String = statements.iter().map(|s| format!("{s}{end}\n")).collect();
    if text.lines().any(|line| line.len() > PREVIEW_LINE) {
        text = text.lines().map(|line| format!("{}\n", short_line(line))).collect();
    }
    let lines = text.lines().count();
    if lines <= PREVIEW_LINES {
        return text;
    }
    let mut short: String = text.lines().take(PREVIEW_LINES).collect::<Vec<_>>().join("\n");
    short.push_str(&format!("\n-- … {} more lines", lines - PREVIEW_LINES));
    short
}

/// `line`, its end left out past [`PREVIEW_LINE`] bytes.
fn short_line(line: &str) -> std::borrow::Cow<'_, str> {
    if line.len() <= PREVIEW_LINE {
        return line.into();
    }
    let mut cut = PREVIEW_LINE;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    let more = super::structure_view::human_bytes((line.len() - cut) as u64);
    format!("{}… -- {more} more", &line[..cut]).into()
}

/// A scrolling block of monospaced SQL.
pub fn sql_block(id: &'static str, text: impl Into<SharedString>, cx: &App) -> Stateful<Div> {
    div()
        .id(id)
        .max_h(px(360.))
        .overflow_y_scroll()
        .p_2()
        .rounded(px(6.))
        .bg(cx.theme().muted)
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs()
        .child(text.into())
}

/// Ask before running `statements`, showing them; `on_ok` runs them.
pub fn confirm(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    note: Option<SharedString>,
    statements: &[String],
    dialect: Dialect,
    ok_text: &'static str,
    danger: bool,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let notes = note.map(|note| (note, danger)).into_iter().collect();
    confirm_noted(window, cx, title, notes, statements, dialect, ok_text, danger, on_ok);
}

/// [`confirm`] with notes above the SQL, each in red where it warns that
/// something is lost (`true`), otherwise in amber.
pub fn confirm_noted(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    notes: Vec<(SharedString, bool)>,
    statements: &[String],
    dialect: Dialect,
    ok_text: &'static str,
    danger: bool,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let title: SharedString = title.into();
    let text: SharedString = script(statements, dialect).into();
    let on_ok = Rc::new(on_ok);
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let on_ok = on_ok.clone();
        // Dropping and truncating say so in red, as macOS's destructive
        // buttons do.
        let alert = if danger { alert.ok_variant(ButtonVariant::Danger) } else { alert };
        let (red, amber) = (cx.theme().danger, cx.theme().warning);
        alert
            .confirm()
            .title(title.clone())
            .w(px(640.))
            .description(
                v_flex()
                    .gap_2()
                    .children(notes.iter().map(|(note, loses)| {
                        div().text_sm().text_color(if *loses { red } else { amber }).child(note.clone())
                    }))
                    .child(sql_block("review-sql", text.clone(), cx)),
            )
            .ok_text(ok_text)
            .on_ok(move |_, window, cx| {
                on_ok(window, cx);
                true
            })
    });
}

/// Whether the engine can roll back DDL along with everything else, so a
/// failed batch leaves nothing half done.
pub fn transactional_ddl(dialect: Dialect) -> bool {
    matches!(dialect, Dialect::Postgres | Dialect::Sqlite | Dialect::DuckDb | Dialect::SqlServer)
}

/// Run a batch of structure changes: in one transaction where DDL can be
/// rolled back, otherwise one at a time, saying how far it got on error.
/// One statement runs alone: some (`CREATE DATABASE`) refuse a transaction.
/// Blocking; call from a background task.
pub fn run_batch(db: &dyn Database, statements: &[String]) -> Result<u64> {
    if statements.len() > 1 && transactional_ddl(db.dialect()) {
        return db.execute_in_transaction(statements);
    }
    let mut affected = 0;
    for (ix, statement) in statements.iter().enumerate() {
        let result = db.execute(statement).with_context(|| {
            if ix == 0 {
                "nothing was changed".to_string()
            } else {
                format!("the first {ix} of {} statements were applied", statements.len())
            }
        })?;
        affected += result.affected.unwrap_or(0);
    }
    Ok(affected)
}

/// When a pending change runs, in the order the toolbar's Commit runs them:
/// rows first, then each table's structure (drops before the columns
/// change, additions after), then whole tables emptied, then dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    Rows,
    DropParts,
    Columns,
    AddParts,
    /// SQLite making a table again, which runs on its own.
    Rebuild,
    Empty,
    DropTables,
}

/// Statements of one pending change, and when they run.
#[derive(Clone, Debug)]
pub struct Batch {
    pub phase: Phase,
    pub statements: Vec<String>,
    /// Which change of its place's list it is (an index added, a table
    /// dropped); `None` for all of a place's rows, or of its columns.
    pub op: Option<usize>,
}

/// A commit that stopped partway: how many of its batches, in [`Phase`]
/// order, went in before one failed, and why that one failed.
#[derive(Debug)]
pub struct Stopped {
    pub applied: usize,
    pub error: anyhow::Error,
}

/// Whether `batches` run as one transaction: rows always can; structure
/// only where the engine rolls DDL back; a SQLite rebuild never does (it
/// turns foreign keys off around itself).
pub fn runs_together(dialect: Dialect, batches: &[Batch]) -> bool {
    batches.iter().all(|batch| match batch.phase {
        Phase::Rows => true,
        Phase::Rebuild => false,
        _ => transactional_ddl(dialect),
    })
}

/// Commit pending changes of every kind, in their [`Phase`] order: in one
/// transaction where [`runs_together`] says so, otherwise the rows in one,
/// then the structure one batch at a time. `batches` come in that order
/// already, which [`Stopped::applied`] counts in. Blocking; call from a
/// background task.
pub fn run_all(db: &dyn Database, batches: &[Batch]) -> Result<u64, Stopped> {
    debug_assert!(batches.is_sorted_by_key(|batch| batch.phase));
    let stopped = |applied| move |error| Stopped { applied, error };
    if runs_together(db.dialect(), batches) {
        let all: Vec<String> = batches.iter().flat_map(|batch| batch.statements.clone()).collect();
        return db.execute_in_transaction(&all).map_err(stopped(0));
    }
    let rows = batches.iter().take_while(|batch| batch.phase == Phase::Rows).count();
    let statements: Vec<String> = batches[..rows].iter().flat_map(|batch| batch.statements.clone()).collect();
    let mut affected = match statements.is_empty() {
        true => 0,
        false => db.execute_in_transaction(&statements).map_err(stopped(0))?,
    };
    for (ix, batch) in batches.iter().enumerate().skip(rows) {
        affected += match batch.phase {
            Phase::Rebuild => run_rebuild(db, &batch.statements),
            _ => run_statements(db, &batch.statements),
        }
        .map_err(stopped(ix))?;
    }
    Ok(affected)
}

/// One change's statements: together where the engine rolls DDL back,
/// otherwise one at a time, saying which one failed and how far it got.
fn run_statements(db: &dyn Database, statements: &[String]) -> Result<u64> {
    if statements.len() > 1 && transactional_ddl(db.dialect()) {
        return db.execute_in_transaction(statements);
    }
    let mut affected = 0;
    for (ix, statement) in statements.iter().enumerate() {
        let result = db.execute(statement).with_context(|| match ix {
            0 => format!("running {statement}"),
            _ => format!("running {statement} ({ix} of {} statements had already been applied)", statements.len()),
        })?;
        affected += result.affected.unwrap_or(0);
    }
    Ok(affected)
}

/// A SQLite table made again: its `DROP TABLE` mustn't act on the rows that
/// reference it, so foreign keys are off while it runs (a pragma a
/// transaction ignores), then as they were.
pub fn run_rebuild(db: &dyn Database, statements: &[String]) -> Result<u64> {
    let enforced = db
        .execute("PRAGMA foreign_keys")
        .is_ok_and(|result| result.rows.first().and_then(|row| row.first()) == Some(&tm_core::Value::Int(1)));
    if enforced {
        db.execute("PRAGMA foreign_keys = OFF")?;
    }
    let result = run_batch(db, statements);
    if enforced {
        let restored = db.execute("PRAGMA foreign_keys = ON");
        return result.and_then(|n| restored.map(|_| n));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::script;
    use tm_core::Dialect;

    #[test]
    fn every_kind_of_change_commits_in_its_order() {
        use super::{Batch, Phase, run_all, runs_together};
        let dir = std::env::temp_dir().join(format!("tm-run-all-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shop.db");
        let _ = std::fs::remove_file(&path);
        let config = tm_core::ConnectionConfig {
            path: path.to_string_lossy().into_owned(),
            ..tm_core::ConnectionConfig::new(tm_core::Driver::Sqlite)
        };
        let db = tm_connect::connect(&config).unwrap();
        for sql in [
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)",
            "CREATE INDEX items_name ON items (name)",
            "CREATE TABLE old (id INTEGER)",
            "INSERT INTO items VALUES (1, 'a')",
        ] {
            db.execute(sql).unwrap();
        }
        let batch = |phase, sql: &str| Batch { phase, statements: vec![sql.to_string()], op: None };
        // Given out of order: the drop of a column's index must run first.
        let mut batches = vec![
            batch(Phase::DropTables, "DROP TABLE old"),
            batch(Phase::Columns, "ALTER TABLE items DROP COLUMN name"),
            batch(Phase::Rows, "UPDATE items SET name = 'b' WHERE id = 1"),
            batch(Phase::DropParts, "DROP INDEX items_name"),
        ];
        batches.sort_by_key(|batch| batch.phase);
        assert!(runs_together(Dialect::Sqlite, &batches));
        assert!(!runs_together(Dialect::Mysql, &batches));
        run_all(db.as_ref(), &batches).unwrap();
        let tables = db.execute("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").unwrap();
        assert_eq!(tables.rows.len(), 1, "old is dropped");
        let columns = db.execute("SELECT * FROM items").unwrap();
        assert_eq!(columns.columns, vec!["id".to_string()]);

        // One failing: nothing of a transaction is left applied.
        let failing = vec![
            batch(Phase::Rows, "INSERT INTO items VALUES (2)"),
            batch(Phase::DropTables, "DROP TABLE missing"),
        ];
        let stopped = run_all(db.as_ref(), &failing).unwrap_err();
        assert_eq!(stopped.applied, 0);
        let rows = db.execute("SELECT * FROM items").unwrap();
        assert_eq!(rows.rows.len(), 1);

        // A table made again runs on its own: what went in before it
        // stays, and says how much did.
        for sql in ["CREATE TABLE old (id INTEGER)", "CREATE INDEX items_id ON items (id)"] {
            db.execute(sql).unwrap();
        }
        let partly = vec![
            batch(Phase::Rows, "INSERT INTO items VALUES (2)"),
            batch(Phase::DropParts, "DROP INDEX items_id"),
            Batch { phase: Phase::Rebuild, statements: vec!["DROP TABLE missing".into(), "SELECT 1".into()], op: None },
            batch(Phase::DropTables, "DROP TABLE old"),
        ];
        assert!(!runs_together(Dialect::Sqlite, &partly));
        let stopped = run_all(db.as_ref(), &partly).unwrap_err();
        assert_eq!(stopped.applied, 2, "the rows and the index went in");
        assert!(format!("{:#}", stopped.error).contains("DROP TABLE missing"), "{:#}", stopped.error);
        let rows = db.execute("SELECT * FROM items").unwrap();
        assert_eq!(rows.rows.len(), 2);
        let left = db.execute("SELECT name FROM sqlite_master WHERE name IN ('items_id', 'old')").unwrap();
        assert_eq!(left.rows.len(), 1, "the index is gone, old isn't");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scripts_end_statements_for_the_engine() {
        let statements = vec!["SELECT 1".to_string(), "SELECT 2".to_string()];
        assert_eq!(script(&statements, Dialect::Postgres), "SELECT 1;\nSELECT 2;\n");
        assert_eq!(script(&statements, Dialect::SqlServer), "SELECT 1\nGO\nSELECT 2\nGO\n");
        assert_eq!(script(&statements, Dialect::Redis), "SELECT 1\nSELECT 2\n");
        let many: Vec<String> = (0..500).map(|n| format!("SELECT {n}")).collect();
        assert!(script(&many, Dialect::Mysql).ends_with("-- … 100 more lines"));
        let blob = vec![format!("UPDATE files SET data = X'{}' WHERE id = 1", "AB".repeat(5000))];
        let shown = script(&blob, Dialect::Sqlite);
        assert!(shown.len() < 2100 && shown.ends_with("… -- 7.9 KB more\n"), "{}", &shown[shown.len() - 40..]);
    }
}
